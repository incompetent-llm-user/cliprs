//! Built-in clip preview player, custom-painted timeline trimmer with keyframe snapping,
//! compact multi-track audio mixer, and one-click export / Discord compression bar.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use chrono::Local;
use cliprs_common::{AudioTrackInfo, AudioTrackKind, Result, VideoCodec};
use cliprs_editor::{
    calculate_compression_plan, compress_for_target, decode_clip_audio_tracks,
    extract_preview_frame_rgba, playback_support_for, trim_clip, CompressOptions, CompressReport,
    CompressionPlan, CompressionTarget, ContinuousVideoDecoder, DecodedAudioTracks, TrimOptions,
    TrimReport, DISCORD_FREE_TARGET_MB, DISCORD_NITRO_BASIC_TARGET_MB,
};
use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use egui::{
    Align, Align2, Color32, ColorImage, Context, CursorIcon, Frame, Image, Key, Label, Layout,
    Margin, Pos2, Rect, RichText, ScrollArea, Sense, Shadow, Stroke, StrokeKind, TextureHandle,
    TextureOptions, Ui, UiBuilder, Vec2,
};
use parking_lot::{Condvar, Mutex};

use crate::audio_playback::LiveAudioPreview;
use crate::platform::{copy_file_to_clipboard, open_folder_selecting};
use crate::ui::components::{self, Icon, TimelineDragMode, TimelineState};
use crate::ui::library::LibraryClip;
use crate::ui::theme::{
    font_medium, font_mono, font_regular, font_semibold, format_bitrate_bps, format_bytes,
    format_timestamp_precise, text_mono, ACCENT, ACCENT_BORDER, ACCENT_HOVER, ACCENT_SOFT,
    BG_CANVAS, BG_CONTROL, BG_INPUT, BG_LETTERBOX, BG_SURFACE, BORDER_DIVIDER, BORDER_HOVER,
    BORDER_SUBTLE, CORNER_CARD, CORNER_CONTROL, CORNER_PANEL, CORNER_PILL, CORNER_SM, DESTRUCTIVE,
    DESTRUCTIVE_BORDER, OVERLAY_PILL_BG, SPACE_1, SPACE_2, SPACE_3, SPACE_4, SPACE_5, SPACE_6,
    STATUS_LIVE, STATUS_WARNING, STATUS_WARNING_BORDER, STATUS_WARNING_SOFT, TEXT_MUTED,
    TEXT_PRIMARY, TEXT_SECONDARY,
};

/// Minimum allowed selection length on the trim timeline (seconds).
pub const MIN_TRIM_SPAN_SECS: f64 = 0.2;

/// Fixed height of the unified top contextual header bar.
const TOP_BAR_HEIGHT: f32 = 56.0;

/// Target width for interactive player preview frames (crisp 16:9 preview, fast seek decode).
const PREVIEW_MAX_WIDTH: u32 = 960;

/// Target frame rate for smooth sequential playback via [`ContinuousVideoDecoder`]
/// (automatically clamped to the clip's native fps inside `ContinuousVideoDecoder::open`).
const PLAYBACK_STREAM_FPS: f32 = 60.0;

/// Bounded lookahead frame queue depth for the continuous video playback thread (~100ms at 60fps).
const PLAYBACK_STREAM_BUFFER_FRAMES: usize = 6;

/// Fallback timestamp delta between single-frame preview decodes if continuous streaming fails.
const PLAYBACK_DECODE_STEP_SECS: f64 = 0.08;

/// Minimum timestamp delta when scrubbing manually so dragging feels immediate without thrashing.
const SCRUB_DECODE_STEP_SECS: f64 = 0.03;

/// Target size in MiB for the middle compression preset (25 MB).
const DISCORD_MID_TARGET_MB: f64 = 25.0;

/// Per-track audio mixing control state for the currently opened clip.
#[derive(Debug, Clone)]
pub struct TrackMixerState {
    pub info: AudioTrackInfo,
    pub muted: bool,
    /// Relative volume percentage (`0.0..=200.0`, default `100.0`).
    pub volume_pct: f32,
}

impl TrackMixerState {
    pub fn from_info(info: AudioTrackInfo) -> Self {
        Self {
            info,
            muted: false,
            volume_pct: 100.0,
        }
    }

    pub fn is_active(&self) -> bool {
        !self.muted && self.volume_pct > 0.5
    }
}

/// Target-size presets exposed in the inline compression options strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompressPreset {
    DiscordFree,
    Target25Mb,
    DiscordNitro,
}

impl CompressPreset {
    fn target_mb(self) -> f64 {
        match self {
            Self::DiscordFree => DISCORD_FREE_TARGET_MB,
            Self::Target25Mb => DISCORD_MID_TARGET_MB,
            Self::DiscordNitro => DISCORD_NITRO_BASIC_TARGET_MB,
        }
    }

    fn button_label(self) -> &'static str {
        match self {
            Self::DiscordFree => "Compress <10 MB",
            Self::Target25Mb => "Compress 25 MB",
            Self::DiscordNitro => "Compress 48 MB",
        }
    }

    fn compact_button_label(self) -> &'static str {
        match self {
            Self::DiscordFree => "<10 MB",
            Self::Target25Mb => "25 MB",
            Self::DiscordNitro => "48 MB",
        }
    }
}

/// Events emitted by [`ClipEditor`] back to the main app shell (toasts, library refresh, tab nav).
#[derive(Debug, Clone)]
pub enum EditorEvent {
    ToastInfo(String),
    ToastSuccess(String),
    ToastError(String),
    ClipExported(PathBuf),
    UploadToNestrip(PathBuf),
    RenameClip { old_path: PathBuf, new_stem: String },
    GoToLibrary,
    OpenLatestClip,
}

struct DecodeRequest {
    request_id: u64,
    clip_path: PathBuf,
    timestamp_secs: f64,
    max_width: u32,
    ctx: Context,
}

struct DecodedPreview {
    request_id: u64,
    clip_path: PathBuf,
    timestamp_secs: f64,
    image: Result<ColorImage>,
}

/// Single-slot latest-request coalescing frame decoder worker.
///
/// Overwriting `pending` ensures scrubbing the timeline never builds a decode backlog.
struct PreviewDecoderWorker {
    pending: Arc<(Mutex<Option<DecodeRequest>>, Condvar)>,
    shutdown: Arc<AtomicBool>,
    result_rx: Receiver<DecodedPreview>,
    next_id: AtomicU64,
    handle: Option<JoinHandle<()>>,
}

impl PreviewDecoderWorker {
    fn new() -> Self {
        let pending = Arc::new((Mutex::new(None::<DecodeRequest>), Condvar::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (result_tx, result_rx) = unbounded::<DecodedPreview>();

        let worker_pending = Arc::clone(&pending);
        let worker_shutdown = Arc::clone(&shutdown);

        let handle = thread::Builder::new()
            .name("cliprs-preview".to_string())
            .spawn(move || {
                run_preview_decoder_loop(worker_pending, worker_shutdown, result_tx);
            })
            .ok();

        Self {
            pending,
            shutdown,
            result_rx,
            next_id: AtomicU64::new(1),
            handle,
        }
    }

    fn request(&self, clip_path: PathBuf, timestamp_secs: f64, ctx: Context) -> u64 {
        let request_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (lock, cvar) = &*self.pending;
        let mut slot = lock.lock();
        *slot = Some(DecodeRequest {
            request_id,
            clip_path,
            timestamp_secs,
            max_width: PREVIEW_MAX_WIDTH,
            ctx,
        });
        cvar.notify_one();
        request_id
    }

    fn try_recv(&self) -> Option<DecodedPreview> {
        self.result_rx.try_recv().ok()
    }
}

impl Drop for PreviewDecoderWorker {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let (lock, cvar) = &*self.pending;
        let _guard = lock.lock();
        cvar.notify_all();
        drop(_guard);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_preview_decoder_loop(
    pending: Arc<(Mutex<Option<DecodeRequest>>, Condvar)>,
    shutdown: Arc<AtomicBool>,
    result_tx: Sender<DecodedPreview>,
) {
    let (lock, cvar) = &*pending;
    loop {
        let req = {
            let mut slot = lock.lock();
            while slot.is_none() && !shutdown.load(Ordering::Acquire) {
                cvar.wait(&mut slot);
            }
            if shutdown.load(Ordering::Acquire) {
                return;
            }
            slot.take()
        };

        let Some(req) = req else {
            continue;
        };

        let image = extract_preview_frame_rgba(&req.clip_path, req.timestamp_secs, req.max_width)
            .map(|frame| {
                ColorImage::from_rgba_unmultiplied(
                    [frame.width as usize, frame.height as usize],
                    &frame.rgba,
                )
            });

        let _ = result_tx.send(DecodedPreview {
            request_id: req.request_id,
            clip_path: req.clip_path,
            timestamp_secs: req.timestamp_secs,
            image,
        });
        req.ctx.request_repaint();
    }
}

struct ActiveCompressJob {
    output_path: PathBuf,
    progress_bits: Arc<AtomicU32>,
    rx: Receiver<Result<CompressReport>>,
}

struct ActiveTrimJob {
    output_path: PathBuf,
    rx: Receiver<Result<TrimReport>>,
}

struct AudioDecodeResult {
    generation: u64,
    clip_path: PathBuf,
    result: Result<DecodedAudioTracks>,
}

enum StreamedVideoFrame {
    Frame {
        timestamp_secs: f64,
        image: ColorImage,
    },
    Eof,
    Error(String),
}

/// Shared atomic playback window parameters updated live while streaming video.
struct PlaybackStreamParams {
    trim_in_us: AtomicU64,
    trim_out_us: AtomicU64,
    loop_selection: AtomicBool,
}

impl PlaybackStreamParams {
    fn new(trim_in_secs: f64, trim_out_secs: f64, loop_selection: bool) -> Self {
        Self {
            trim_in_us: AtomicU64::new(secs_to_micros(trim_in_secs)),
            trim_out_us: AtomicU64::new(secs_to_micros(trim_out_secs)),
            loop_selection: AtomicBool::new(loop_selection),
        }
    }

    fn update(&self, trim_in_secs: f64, trim_out_secs: f64, loop_selection: bool) {
        self.trim_in_us
            .store(secs_to_micros(trim_in_secs), Ordering::Release);
        self.trim_out_us
            .store(secs_to_micros(trim_out_secs), Ordering::Release);
        self.loop_selection.store(loop_selection, Ordering::Release);
    }

    fn trim_in_secs(&self) -> f64 {
        self.trim_in_us.load(Ordering::Acquire) as f64 / 1_000_000.0
    }

    fn trim_out_secs(&self) -> f64 {
        self.trim_out_us.load(Ordering::Acquire) as f64 / 1_000_000.0
    }

    fn loop_selection(&self) -> bool {
        self.loop_selection.load(Ordering::Acquire)
    }
}

fn secs_to_micros(secs: f64) -> u64 {
    if secs.is_finite() && secs > 0.0 {
        (secs * 1_000_000.0).round() as u64
    } else {
        0
    }
}

/// Dedicated background streaming video worker backed by [`ContinuousVideoDecoder`].
///
/// Drops its bounded receiver BEFORE joining the worker thread so shutdown never blocks even
/// when the lookahead queue is full.
struct ContinuousPlaybackWorker {
    stop: Arc<AtomicBool>,
    params: Arc<PlaybackStreamParams>,
    rx: Option<Receiver<StreamedVideoFrame>>,
    queued: Option<(f64, ColorImage)>,
    awaiting_loop_wrap: bool,
    failed: bool,
    eof: bool,
    handle: Option<JoinHandle<()>>,
}

impl ContinuousPlaybackWorker {
    fn start(
        clip_path: PathBuf,
        start_secs: f64,
        trim_in_secs: f64,
        trim_out_secs: f64,
        loop_selection: bool,
        ctx: Context,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let params = Arc::new(PlaybackStreamParams::new(
            trim_in_secs,
            trim_out_secs,
            loop_selection,
        ));
        let (tx, rx) = bounded::<StreamedVideoFrame>(PLAYBACK_STREAM_BUFFER_FRAMES);

        let worker_stop = Arc::clone(&stop);
        let worker_params = Arc::clone(&params);
        let handle = thread::Builder::new()
            .name("cliprs-playback".to_string())
            .spawn(move || {
                run_continuous_playback_loop(
                    clip_path,
                    start_secs.max(0.0),
                    worker_stop,
                    worker_params,
                    tx,
                    ctx,
                );
            })
            .ok();

        Self {
            stop,
            params,
            rx: Some(rx),
            queued: None,
            awaiting_loop_wrap: false,
            failed: handle.is_none(),
            eof: false,
            handle,
        }
    }

    fn update_params(&self, trim_in_secs: f64, trim_out_secs: f64, loop_selection: bool) {
        self.params
            .update(trim_in_secs, trim_out_secs, loop_selection);
    }

    /// Pop the latest decoded frame whose presentation timestamp is due at `target_ts`.
    fn poll_frame_for_timestamp(
        &mut self,
        target_ts: f64,
        wrapped_backward: bool,
    ) -> Option<(f64, ColorImage)> {
        if self.failed {
            return None;
        }

        if wrapped_backward {
            self.awaiting_loop_wrap = true;
            self.queued = None;
        }

        // Presentation lead tolerance (~half a 60fps frame) keeps 1080p60 playback silky smooth.
        const PRESENT_TOLERANCE_SECS: f64 = 0.009;

        let mut best: Option<(f64, ColorImage)> = None;

        // First inspect any buffered lookahead frame.
        if let Some((q_ts, _)) = self.queued.as_ref() {
            if self.awaiting_loop_wrap && *q_ts > target_ts + 0.35 {
                self.queued = None;
            } else if *q_ts <= target_ts + PRESENT_TOLERANCE_SECS {
                self.awaiting_loop_wrap = false;
                best = self.queued.take();
            } else {
                // Future frame isn't due yet — wait until playhead reaches it.
                return None;
            }
        }

        let Some(ref rx) = self.rx else {
            return best;
        };

        loop {
            match rx.try_recv() {
                Ok(StreamedVideoFrame::Frame {
                    timestamp_secs,
                    image,
                }) => {
                    // After a loop wrap, discard any trailing pre-wrap frames still in the pipe.
                    if self.awaiting_loop_wrap {
                        if timestamp_secs > target_ts + 0.35 {
                            continue;
                        }
                        self.awaiting_loop_wrap = false;
                    }
                    if timestamp_secs <= target_ts + PRESENT_TOLERANCE_SECS {
                        best = Some((timestamp_secs, image));
                    } else {
                        self.queued = Some((timestamp_secs, image));
                        break;
                    }
                }
                Ok(StreamedVideoFrame::Eof) => {
                    self.eof = true;
                    break;
                }
                Ok(StreamedVideoFrame::Error(err)) => {
                    tracing::debug!(
                        error = %err,
                        "continuous video decoder failed; falling back to single-frame preview"
                    );
                    self.failed = true;
                    break;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.eof = true;
                    break;
                }
            }
        }

        best
    }
}

impl Drop for ContinuousPlaybackWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Dropping `rx` before joining immediately unblocks any blocked `tx.send(...)`.
        self.rx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_continuous_playback_loop(
    clip_path: PathBuf,
    initial_start_secs: f64,
    stop: Arc<AtomicBool>,
    params: Arc<PlaybackStreamParams>,
    tx: Sender<StreamedVideoFrame>,
    ctx: Context,
) {
    let mut current_start = initial_start_secs;

    'stream_pass: loop {
        if stop.load(Ordering::Acquire) {
            return;
        }

        let mut decoder = match ContinuousVideoDecoder::open(
            &clip_path,
            current_start,
            PREVIEW_MAX_WIDTH,
            PLAYBACK_STREAM_FPS,
        ) {
            Ok(dec) => dec,
            Err(err) => {
                let _ = tx.send(StreamedVideoFrame::Error(err.to_string()));
                ctx.request_repaint();
                return;
            }
        };

        let mut emitted_in_pass = 0usize;
        while !stop.load(Ordering::Acquire) {
            match decoder.next_frame() {
                Ok(Some(timed)) => {
                    let trim_out = params.trim_out_secs();
                    if trim_out > 0.0 && timed.timestamp_secs > trim_out + 0.035 {
                        if params.loop_selection() && emitted_in_pass > 0 {
                            current_start = params.trim_in_secs();
                            continue 'stream_pass;
                        }
                        let _ = tx.send(StreamedVideoFrame::Eof);
                        ctx.request_repaint();
                        return;
                    }

                    let img = ColorImage::from_rgba_unmultiplied(
                        [timed.frame.width as usize, timed.frame.height as usize],
                        &timed.frame.rgba,
                    );
                    emitted_in_pass += 1;
                    if tx
                        .send(StreamedVideoFrame::Frame {
                            timestamp_secs: timed.timestamp_secs,
                            image: img,
                        })
                        .is_err()
                    {
                        return;
                    }
                    ctx.request_repaint();
                }
                Ok(None) => {
                    if params.loop_selection() && emitted_in_pass > 0 {
                        current_start = params.trim_in_secs();
                        continue 'stream_pass;
                    }
                    let _ = tx.send(StreamedVideoFrame::Eof);
                    ctx.request_repaint();
                    return;
                }
                Err(err) => {
                    let _ = tx.send(StreamedVideoFrame::Error(err.to_string()));
                    ctx.request_repaint();
                    return;
                }
            }
        }
        return;
    }
}

/// Interactive clip player, trimmer, audio mixer, and export controller.
pub struct ClipEditor {
    clip: Option<LibraryClip>,
    preview_texture: Option<TextureHandle>,
    preview_timestamp_secs: f64,
    preview_error: Option<String>,
    /// Persistent warning when the clip's codec cannot be decoded on this system
    /// (e.g. HEVC without HEVC Video Extensions); shown as a banner over the viewport.
    codec_warning: Option<String>,
    last_requested_ts: Option<f64>,
    last_request_id: u64,
    min_valid_request_id: u64,
    is_playing: bool,
    resume_playback_after_scrub: bool,
    last_play_tick: Option<Instant>,
    playhead_secs: f64,
    trim_in_secs: f64,
    trim_out_secs: f64,
    snap_in_to_keyframe: bool,
    loop_selection: bool,
    drag_mode: TimelineDragMode,
    tracks: Vec<TrackMixerState>,
    compress_preset: CompressPreset,
    target_mb: f64,
    compress_use_trim: bool,
    compress_mix_audio: bool,
    show_compress_options: bool,
    pending_rename: Option<(PathBuf, String)>,
    decoder: PreviewDecoderWorker,
    playback_stream: Option<ContinuousPlaybackWorker>,
    audio_preview: LiveAudioPreview,
    audio_decode_gen: u64,
    /// `true` once a background decode of the open clip's audio tracks has been requested.
    /// Decoding is lazy (started on first playback) so merely opening a clip in the editor
    /// does not pin up to hundreds of MB of decoded PCM at idle.
    audio_decode_requested: bool,
    audio_decode_tx: Sender<AudioDecodeResult>,
    audio_decode_rx: Receiver<AudioDecodeResult>,
    active_compress: Option<ActiveCompressJob>,
    active_trim: Option<ActiveTrimJob>,
}

impl ClipEditor {
    pub fn new() -> Self {
        let (audio_decode_tx, audio_decode_rx) = unbounded();
        Self {
            clip: None,
            preview_texture: None,
            preview_timestamp_secs: 0.0,
            preview_error: None,
            codec_warning: None,
            last_requested_ts: None,
            last_request_id: 0,
            min_valid_request_id: 0,
            is_playing: false,
            resume_playback_after_scrub: false,
            last_play_tick: None,
            playhead_secs: 0.0,
            trim_in_secs: 0.0,
            trim_out_secs: 0.0,
            snap_in_to_keyframe: true,
            loop_selection: false,
            drag_mode: TimelineDragMode::None,
            tracks: Vec::new(),
            compress_preset: CompressPreset::DiscordFree,
            target_mb: DISCORD_FREE_TARGET_MB,
            compress_use_trim: true,
            compress_mix_audio: true,
            show_compress_options: false,
            pending_rename: None,
            decoder: PreviewDecoderWorker::new(),
            playback_stream: None,
            audio_preview: LiveAudioPreview::new(),
            audio_decode_gen: 0,
            audio_decode_requested: false,
            audio_decode_tx,
            audio_decode_rx,
            active_compress: None,
            active_trim: None,
        }
    }

    /// Returns `true` when clip preview playback is actively running.
    pub fn is_playing(&self) -> bool {
        self.is_playing && self.clip.is_some()
    }

    /// Returns `true` when an editor modal dialog (e.g. rename clip) is currently open.
    pub fn has_modal_open(&self) -> bool {
        self.pending_rename.is_some()
    }

    /// Stop active video/audio preview playback immediately (e.g. when hiding to tray or renaming).
    pub fn stop_playback(&mut self) {
        self.is_playing = false;
        self.last_play_tick = None;
        self.playback_stream = None;
        self.audio_preview.pause();
    }

    /// Returns `true` when an async trim or compression export is currently in flight.
    pub fn has_active_job(&self) -> bool {
        self.active_compress.is_some() || self.active_trim.is_some()
    }

    /// Returns `true` when a clip is currently loaded in the editor.
    pub fn has_open_clip(&self) -> bool {
        self.clip.is_some()
    }

    /// Filesystem path of the clip currently loaded in the editor, if any.
    pub fn current_clip_path(&self) -> Option<&Path> {
        self.clip.as_ref().map(|c| c.metadata.path.as_path())
    }

    /// Returns `true` once at least one preview video frame texture has been decoded and uploaded.
    pub fn has_preview_frame(&self) -> bool {
        self.preview_texture.is_some()
    }

    /// Timestamp (in seconds) of the currently displayed preview frame texture.
    pub fn preview_timestamp_secs(&self) -> f64 {
        self.preview_timestamp_secs
    }

    /// Programmatically set the active `[In, Out]` trim window, clamped to the loaded clip duration.
    pub fn set_trim_range(&mut self, in_secs: f64, out_secs: f64) {
        if let Some(clip) = self.clip.as_ref() {
            let (ti, to) = clamp_trim_range(in_secs, out_secs, clip.probe.duration_secs);
            self.trim_in_secs = ti;
            self.trim_out_secs = to;
        }
    }

    /// Seek the playhead to `secs` and force an immediate preview frame decode.
    pub fn seek_to_timestamp(&mut self, secs: f64, ctx: &Context) {
        self.seek_to(secs, ctx, true);
    }

    /// Load a clip from the library into the editor and decode its opening frame.
    /// Audio tracks are decoded lazily on first playback (see
    /// [`Self::ensure_audio_decode_started`]) to keep idle memory lean.
    pub fn open_clip(&mut self, clip: LibraryClip, ctx: &Context) {
        self.stop_playback();
        self.resume_playback_after_scrub = false;
        self.audio_preview.clear();
        self.audio_decode_gen = self.audio_decode_gen.wrapping_add(1);
        self.audio_decode_requested = false;

        let duration = clip.probe.duration_secs.max(0.0);
        self.tracks = clip
            .probe
            .audio_tracks
            .iter()
            .cloned()
            .map(TrackMixerState::from_info)
            .collect();
        self.trim_in_secs = 0.0;
        self.trim_out_secs = duration;
        self.playhead_secs = 0.0;
        self.drag_mode = TimelineDragMode::None;
        self.preview_texture = None;
        self.preview_error = None;
        self.last_requested_ts = None;
        self.preview_timestamp_secs = 0.0;
        self.show_compress_options = false;
        self.pending_rename = None;

        let path = clip.metadata.path.clone();

        // Warn up front when this system cannot decode the clip's codec (e.g. HEVC
        // without HEVC Video Extensions) instead of failing later with a decode error.
        let support = playback_support_for(&path, &clip.probe);
        self.codec_warning = if support.can_decode {
            None
        } else {
            tracing::warn!(
                codec = %support.codec,
                backend = support.decoder_backend.label(),
                detail = %support.detail,
                "clip codec is not decodable on this system"
            );
            Some(format!(
                "{} playback unsupported ({}): {}",
                support.codec.display_label(),
                support.decoder_backend.label(),
                support.detail
            ))
        };

        self.clip = Some(clip);
        self.min_valid_request_id = self.last_request_id.saturating_add(1);
        self.sync_audio_params();
        self.request_frame_at(path.clone(), 0.0, ctx);
        // Audio tracks are decoded lazily on first playback (see
        // `ensure_audio_decode_started`) so an opened-but-idle clip pins no decoded PCM.
    }

    /// Lazily start the background decode of the open clip's audio tracks on first use.
    ///
    /// Decoding the full clip to `f32` PCM can pin ~115 MiB per track (48 kHz stereo,
    /// 5-minute cap), so it is deliberately deferred until the user actually plays the clip
    /// instead of running eagerly when the clip is opened.
    fn ensure_audio_decode_started(&mut self, ctx: &Context) {
        if self.audio_decode_requested {
            return;
        }
        let Some(path) = self.clip.as_ref().map(|c| c.metadata.path.clone()) else {
            return;
        };
        let has_audio = self
            .clip
            .as_ref()
            .is_some_and(|c| !c.probe.audio_tracks.is_empty());
        if !has_audio {
            return;
        }
        self.audio_decode_requested = true;

        let gen = self.audio_decode_gen;
        let tx = self.audio_decode_tx.clone();
        let worker_ctx = ctx.clone();
        let _ = thread::Builder::new()
            .name("cliprs-audio-decode".to_string())
            .spawn(move || {
                let result = decode_clip_audio_tracks(&path);
                let _ = tx.send(AudioDecodeResult {
                    generation: gen,
                    clip_path: path,
                    result,
                });
                worker_ctx.request_repaint();
            });
    }

    /// Release the decoded preview audio (hundreds of MB for long multi-track clips) while
    /// keeping the clip open. The next playback re-decodes lazily via
    /// [`Self::ensure_audio_decode_started`]. Called when the editor tab is left so idle
    /// memory stays lean.
    pub fn release_decoded_audio(&mut self) {
        if !self.audio_decode_requested && !self.audio_preview.has_audio() {
            return;
        }
        self.audio_preview.clear();
        self.audio_decode_requested = false;
        // Invalidate any in-flight decode so its result is discarded on arrival.
        self.audio_decode_gen = self.audio_decode_gen.wrapping_add(1);
    }

    /// Update the open clip's path and metadata in place after a safe on-disk rename without
    /// discarding the loaded preview texture, trim handles, or decoded audio tracks.
    pub fn update_open_clip_after_rename(&mut self, old_path: &Path, updated_clip: LibraryClip) {
        let matches = self
            .clip
            .as_ref()
            .is_some_and(|c| c.metadata.path == old_path);
        if !matches {
            return;
        }
        self.stop_playback();
        self.clip = Some(updated_clip);
        if self
            .pending_rename
            .as_ref()
            .is_some_and(|(p, _)| p == old_path)
        {
            self.pending_rename = None;
        }
    }

    /// Close the currently loaded clip if its path matches `path` (e.g. after library deletion).
    ///
    /// Stops playback, clears cached preview state, invalidates pending frame decodes,
    /// and resets trim boundaries cleanly.
    pub fn close_if_path(&mut self, path: &Path) {
        let matches = self.clip.as_ref().is_some_and(|c| c.metadata.path == path);
        if !matches {
            return;
        }
        self.stop_playback();
        self.resume_playback_after_scrub = false;
        self.audio_preview.clear();
        self.audio_decode_gen = self.audio_decode_gen.wrapping_add(1);
        self.audio_decode_requested = false;
        self.clip = None;
        self.preview_texture = None;
        self.preview_timestamp_secs = 0.0;
        self.preview_error = None;
        self.codec_warning = None;
        self.last_requested_ts = None;
        self.min_valid_request_id = self.last_request_id.saturating_add(1);
        self.playhead_secs = 0.0;
        self.trim_in_secs = 0.0;
        self.trim_out_secs = 0.0;
        self.drag_mode = TimelineDragMode::None;
        self.tracks.clear();
        self.show_compress_options = false;
        self.pending_rename = None;
    }

    /// Push current per-track gains, mute flags, and trim/loop bounds to the live audio player
    /// and active continuous video stream worker.
    fn sync_audio_params(&self) {
        let gains: Vec<f32> = self
            .tracks
            .iter()
            .map(|t| (t.volume_pct / 100.0).clamp(0.0, 2.0))
            .collect();
        let muted: Vec<bool> = self.tracks.iter().map(|t| t.muted).collect();
        self.audio_preview.set_track_levels(&gains, &muted);

        // Only let the audio callback self-loop when decoded audio covers the full trim window;
        // if audio ends early before a silent video tail, let the wall-clock loop wrap re-sync it.
        let audio_dur = self.audio_preview.duration_secs();
        let audio_loop = self.loop_selection
            && (!self.audio_preview.has_audio()
                || audio_dur >= (self.trim_out_secs - 0.15).max(0.0));
        self.audio_preview
            .set_trim_loop(self.trim_in_secs, self.trim_out_secs, audio_loop);
        if let Some(ref stream) = self.playback_stream {
            stream.update_params(self.trim_in_secs, self.trim_out_secs, self.loop_selection);
        }
    }

    fn upload_preview_image(&mut self, timestamp_secs: f64, img: ColorImage, ctx: &Context) {
        self.preview_timestamp_secs = timestamp_secs;
        self.preview_error = None;
        match self.preview_texture.as_mut() {
            Some(tex) => tex.set(img, TextureOptions::LINEAR),
            None => {
                self.preview_texture =
                    Some(ctx.load_texture("cliprs-editor-preview", img, TextureOptions::LINEAR));
            }
        }
    }

    fn start_continuous_video_stream(&mut self, start_secs: f64, ctx: &Context) {
        let Some(clip_path) = self.clip.as_ref().map(|c| c.metadata.path.clone()) else {
            return;
        };
        self.playback_stream = Some(ContinuousPlaybackWorker::start(
            clip_path,
            start_secs,
            self.trim_in_secs,
            self.trim_out_secs,
            self.loop_selection,
            ctx.clone(),
        ));
    }

    /// Advance wall-clock playback by `dt_secs`.
    ///
    /// When `loop_selection` is enabled, wraps `playhead_secs` seamlessly back to `trim_in_secs`
    /// upon reaching `trim_out_secs`; otherwise stops cleanly at `trim_out_secs`.
    /// Returns `true` if playback wrapped back to the start of the trim selection.
    fn tick_playback(&mut self, dt_secs: f64) -> bool {
        if !self.is_playing || self.clip.is_none() {
            self.is_playing = false;
            self.last_play_tick = None;
            return false;
        }

        let start = self.trim_in_secs.max(0.0);
        let limit = self.trim_out_secs.max(start);
        let span = limit - start;
        self.playhead_secs += dt_secs.max(0.0);

        if self.playhead_secs >= limit {
            if self.loop_selection {
                if span > 1e-6 {
                    let overshoot = self.playhead_secs - limit;
                    self.playhead_secs = (start + (overshoot % span)).clamp(start, limit);
                } else {
                    self.playhead_secs = start;
                }
                return true;
            }
            self.playhead_secs = limit;
            self.is_playing = false;
            self.last_play_tick = None;
        }
        false
    }

    /// Poll background preview decoder, audio decode worker, continuous playback stream, and
    /// export jobs while synchronizing playhead with live audio or monotonic wall clock.
    pub fn poll_background(&mut self, ctx: &Context) -> Vec<EditorEvent> {
        let mut events = Vec::new();

        // 0. Poll completed background multi-track audio decoding for the active clip.
        while let Ok(decoded_audio) = self.audio_decode_rx.try_recv() {
            let is_current = decoded_audio.generation == self.audio_decode_gen
                && self
                    .clip
                    .as_ref()
                    .is_some_and(|c| c.metadata.path == decoded_audio.clip_path);
            if !is_current {
                continue;
            }
            match decoded_audio.result {
                Ok(tracks) => {
                    let mixer = Arc::new(tracks.into_mixer());
                    self.audio_preview.load(mixer);
                    self.sync_audio_params();
                    self.audio_preview.seek_secs(self.playhead_secs);
                    if self.is_playing {
                        self.audio_preview.play();
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed to decode clip audio tracks; previewing silently"
                    );
                }
            }
        }

        // 1. Drain single-frame scrub preview results, keeping only the newest matching clip.
        let mut newest_preview: Option<DecodedPreview> = None;
        while let Some(decoded) = self.decoder.try_recv() {
            if decoded.request_id >= self.min_valid_request_id
                && self
                    .clip
                    .as_ref()
                    .is_some_and(|c| c.metadata.path == decoded.clip_path)
                && newest_preview
                    .as_ref()
                    .is_none_or(|prev| decoded.request_id >= prev.request_id)
            {
                newest_preview = Some(decoded);
            }
        }

        if let Some(decoded) = newest_preview {
            match decoded.image {
                Ok(img) => {
                    self.upload_preview_image(decoded.timestamp_secs, img, ctx);
                }
                Err(err) => {
                    self.preview_error = Some(err.to_string());
                }
            }
        }

        // 2. Synchronize active playback with live audio clock (or monotonic wall clock fallback)
        //    and present ~30fps frames from `ContinuousVideoDecoder`.
        if self.is_playing {
            if let Some((clip_path, clip_duration)) = self
                .clip
                .as_ref()
                .map(|c| (c.metadata.path.clone(), c.probe.duration_secs.max(0.0)))
            {
                self.sync_audio_params();

                let prev_playhead = self.playhead_secs;
                let audio_dur = self.audio_preview.duration_secs();
                let use_audio_clock = self.audio_preview.is_output_available()
                    && self.audio_preview.has_audio()
                    && (audio_dur >= (self.trim_out_secs - 0.15).max(0.0)
                        || self.playhead_secs < (audio_dur - 0.05).max(0.0));

                let mut wrapped = false;
                let mut wall_clock_wrapped = false;
                if use_audio_clock {
                    if !self.audio_preview.is_playing() {
                        if !self.loop_selection && self.trim_out_secs <= audio_dur + 0.15 {
                            self.playhead_secs = self.trim_out_secs.clamp(0.0, clip_duration);
                            self.stop_playback();
                            let ts = self.playhead_secs;
                            self.request_frame_at(clip_path.clone(), ts, ctx);
                        } else {
                            // Audio track ended early before trim_out; continue silent video via wall clock.
                            let now = Instant::now();
                            let dt = self
                                .last_play_tick
                                .map(|prev| now.saturating_duration_since(prev).as_secs_f64())
                                .unwrap_or(0.0)
                                .min(0.1);
                            self.last_play_tick = Some(now);
                            wrapped = self.tick_playback(dt);
                            wall_clock_wrapped = wrapped;
                        }
                    } else if let Some(audio_ts) = self.audio_preview.current_timestamp_secs() {
                        let clamped = audio_ts.clamp(0.0, clip_duration);
                        if self.loop_selection && clamped + 0.25 < prev_playhead {
                            wrapped = true;
                        }
                        self.playhead_secs = clamped;
                        self.last_play_tick = Some(Instant::now());
                    }
                } else {
                    let now = Instant::now();
                    let dt = self
                        .last_play_tick
                        .map(|prev| now.saturating_duration_since(prev).as_secs_f64())
                        .unwrap_or(0.0)
                        .min(0.1);
                    self.last_play_tick = Some(now);
                    wrapped = self.tick_playback(dt);
                    wall_clock_wrapped = wrapped;
                }

                if wall_clock_wrapped && self.is_playing && self.audio_preview.has_audio() {
                    self.audio_preview.seek_secs(self.playhead_secs);
                    if !self.audio_preview.is_playing() {
                        self.audio_preview.play();
                    }
                }

                if !self.is_playing {
                    // Playback reached trim_out cleanly under wall clock.
                    self.stop_playback();
                    let ts = self.playhead_secs;
                    self.request_frame_at(clip_path, ts, ctx);
                } else {
                    let needs_restart = self
                        .playback_stream
                        .as_ref()
                        .is_none_or(|s| s.eof && self.loop_selection);
                    if needs_restart {
                        self.start_continuous_video_stream(self.playhead_secs, ctx);
                    }

                    let mut stream_failed = false;
                    let mut streamed_frame: Option<(f64, ColorImage)> = None;
                    if let Some(ref mut stream) = self.playback_stream {
                        streamed_frame =
                            stream.poll_frame_for_timestamp(self.playhead_secs, wrapped);
                        stream_failed = stream.failed;
                    }

                    if let Some((frame_ts, img)) = streamed_frame {
                        self.upload_preview_image(frame_ts, img, ctx);
                    } else if stream_failed {
                        // Graceful fallback to single-frame preview decoder if continuous decoder
                        // failed (e.g. missing ffmpeg on a non-Windows headless test host).
                        let should_decode = wrapped
                            || self.last_requested_ts.is_none_or(|ts| {
                                (self.playhead_secs - ts).abs() >= PLAYBACK_DECODE_STEP_SECS
                            });
                        if should_decode {
                            let ts = self.playhead_secs;
                            self.request_frame_at(clip_path, ts, ctx);
                        }
                    }
                }
            } else {
                self.stop_playback();
            }
        }

        // 3. Poll active lossless/precise trim job.
        if let Some(job) = self.active_trim.as_ref() {
            match job.rx.try_recv() {
                Ok(Ok(report)) => {
                    let mode = if report.lossless {
                        "lossless"
                    } else {
                        "precise"
                    };
                    let name = report
                        .output_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| report.output_path.display().to_string());
                    events.push(EditorEvent::ToastSuccess(format!(
                        "Exported {mode} trim '{name}' ({}) in {} ms",
                        format_bytes(report.output_size_bytes),
                        report.elapsed.as_millis()
                    )));
                    events.push(EditorEvent::ClipExported(report.output_path));
                    self.active_trim = None;
                }
                Ok(Err(err)) => {
                    events.push(EditorEvent::ToastError(format!("Trim failed: {err}")));
                    self.active_trim = None;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    events.push(EditorEvent::ToastError(
                        "Trim worker disconnected unexpectedly".to_string(),
                    ));
                    self.active_trim = None;
                }
            }
        }

        // 4. Poll active Discord / target-MB compression job.
        if let Some(job) = self.active_compress.as_ref() {
            match job.rx.try_recv() {
                Ok(Ok(report)) => {
                    let name = report
                        .output_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| report.output_path.display().to_string());
                    events.push(EditorEvent::ToastSuccess(format!(
                        "Compressed '{name}' to {} in {:.1}s",
                        format_bytes(report.output_size_bytes),
                        report.elapsed.as_secs_f64()
                    )));
                    events.push(EditorEvent::ClipExported(report.output_path));
                    self.active_compress = None;
                }
                Ok(Err(err)) => {
                    events.push(EditorEvent::ToastError(format!(
                        "Compression failed: {err}"
                    )));
                    self.active_compress = None;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    events.push(EditorEvent::ToastError(
                        "Compression worker disconnected unexpectedly".to_string(),
                    ));
                    self.active_compress = None;
                }
            }
        }

        events
    }

    fn request_frame_at(&mut self, clip_path: PathBuf, timestamp_secs: f64, ctx: &Context) {
        let clamped = timestamp_secs.max(0.0);
        self.last_requested_ts = Some(clamped);
        self.last_request_id = self.decoder.request(clip_path, clamped, ctx.clone());
    }

    fn seek_to(&mut self, ts: f64, ctx: &Context, force_decode: bool) {
        let Some(clip) = self.clip.as_ref() else {
            return;
        };
        let duration = clip.probe.duration_secs.max(0.0);
        let clamped = ts.clamp(0.0, duration);
        let path = clip.metadata.path.clone();
        self.playhead_secs = clamped;
        self.audio_preview.seek_secs(clamped);

        if self.is_playing {
            self.last_play_tick = Some(Instant::now());
            self.sync_audio_params();
            if self.audio_preview.has_audio() && !self.audio_preview.is_playing() {
                self.audio_preview.play();
            }
            self.start_continuous_video_stream(clamped, ctx);
        }

        let should_decode = force_decode
            || self
                .last_requested_ts
                .is_none_or(|prev| (clamped - prev).abs() >= SCRUB_DECODE_STEP_SECS);
        if should_decode {
            self.request_frame_at(path, clamped, ctx);
        }
    }

    fn toggle_play_pause(&mut self, ctx: &Context) {
        if self.clip.is_none() {
            return;
        }
        self.resume_playback_after_scrub = false;
        if self.is_playing {
            self.stop_playback();
        } else {
            // If playhead is outside or at the end of the trim window, restart from `trim_in`.
            if self.playhead_secs < self.trim_in_secs
                || self.playhead_secs >= (self.trim_out_secs - 0.05).max(self.trim_in_secs)
            {
                let start = self.trim_in_secs;
                self.seek_to(start, ctx, true);
            }
            self.is_playing = true;
            self.last_play_tick = Some(Instant::now());
            // Kick off the lazy audio decode on first playback; the result handler in
            // `poll_background` starts audio seamlessly once decoding finishes.
            self.ensure_audio_decode_started(ctx);
            self.sync_audio_params();
            self.audio_preview.seek_secs(self.playhead_secs);
            self.audio_preview.play();
            let start = self.playhead_secs;
            self.start_continuous_video_stream(start, ctx);
        }
    }

    fn set_trim_in_at_playhead(&mut self, clip: &LibraryClip) {
        let raw_in = if self.snap_in_to_keyframe {
            snap_to_keyframe_before(self.playhead_secs, &clip.probe.keyframe_timestamps_secs)
        } else {
            self.playhead_secs
        };
        let (ti, to) = clamp_trim_range(raw_in, self.trim_out_secs, clip.probe.duration_secs);
        self.trim_in_secs = ti;
        self.trim_out_secs = to;
        self.sync_audio_params();
    }

    fn set_trim_out_at_playhead(&mut self, clip: &LibraryClip) {
        let (ti, to) = clamp_trim_range(
            self.trim_in_secs,
            self.playhead_secs,
            clip.probe.duration_secs,
        );
        self.trim_in_secs = ti;
        self.trim_out_secs = to;
        self.sync_audio_params();
    }

    fn handle_editor_shortcuts(
        &mut self,
        clip: &LibraryClip,
        ctx: &Context,
        events: &mut Vec<EditorEvent>,
    ) {
        if ctx.egui_wants_keyboard_input()
            || self.pending_rename.is_some()
            || components::is_recording_hotkey(ctx)
        {
            return;
        }

        // Inspect per-keystroke modifiers directly from `Event::Key` so Shift/modifier state
        // matches the exact keypress frame reliably across all platforms and headless tests.
        let mut space = false;
        let mut step_delta_secs: Option<f64> = None;
        let mut key_i = false;
        let mut key_o = false;
        let mut key_l = false;
        let mut esc = false;

        ctx.input(|i| {
            for ev in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat,
                    modifiers,
                    ..
                } = ev
                {
                    let no_mods = !modifiers.command && !modifiers.ctrl && !modifiers.alt;
                    if !no_mods {
                        continue;
                    }
                    match key {
                        Key::Escape if !*repeat => esc = true,
                        Key::Space if !*repeat => space = true,
                        Key::ArrowLeft => {
                            let step = if modifiers.shift { 1.0 } else { 0.1 };
                            step_delta_secs = Some(step_delta_secs.unwrap_or(0.0) - step);
                        }
                        Key::ArrowRight => {
                            let step = if modifiers.shift { 1.0 } else { 0.1 };
                            step_delta_secs = Some(step_delta_secs.unwrap_or(0.0) + step);
                        }
                        Key::I if !*repeat && !modifiers.shift => key_i = true,
                        Key::O if !*repeat && !modifiers.shift => key_o = true,
                        Key::L if !*repeat && !modifiers.shift => key_l = true,
                        _ => {}
                    }
                }
            }
        });

        let duration = clip.probe.duration_secs.max(0.0);
        if esc {
            self.stop_playback();
            events.push(EditorEvent::GoToLibrary);
        } else if space {
            self.toggle_play_pause(ctx);
        } else if let Some(delta) = step_delta_secs {
            self.stop_playback();
            let target = (self.playhead_secs + delta).clamp(0.0, duration);
            self.seek_to(target, ctx, true);
        } else if key_i {
            self.set_trim_in_at_playhead(clip);
        } else if key_o {
            self.set_trim_out_at_playhead(clip);
        } else if key_l {
            self.loop_selection = !self.loop_selection;
            self.sync_audio_params();
        }
    }

    /// Render the clip editor (56px top bar, cinema viewport, timeline scrubber, audio mixer,
    /// and unified bottom transport/export action bar).
    pub fn show(
        &mut self,
        ui: &mut Ui,
        has_library_clips: bool,
        upload_progress: Option<f32>,
    ) -> Vec<EditorEvent> {
        let mut events = Vec::new();
        let ctx = ui.ctx().clone();

        ui.spacing_mut().item_spacing.y = 0.0;

        let Some(clip) = self.clip.clone() else {
            if !ctx.egui_wants_keyboard_input()
                && !components::is_recording_hotkey(&ctx)
                && ctx.input(|i| i.key_pressed(Key::Escape))
            {
                events.push(EditorEvent::GoToLibrary);
            }
            render_empty_editor_state(ui, has_library_clips, &mut events);
            return events;
        };

        // Handle editor keyboard shortcuts when no text input or modal owns focus.
        self.handle_editor_shortcuts(&clip, &ctx, &mut events);

        // 1. Unified 56px Top Contextual Bar
        self.render_top_bar(ui, &clip);

        // 2. Remaining Workspace Body
        let body_avail_w = ui.available_width().max(320.0);
        let body_avail_h = ui.available_height().max(260.0);

        let outer_pad_x = if body_avail_w >= 960.0 {
            SPACE_5
        } else {
            SPACE_4
        };
        let outer_pad_y = if body_avail_h >= 700.0 {
            SPACE_4
        } else {
            SPACE_3
        };
        let section_gap = 10.0;
        let content_w = (body_avail_w - outer_pad_x * 2.0).max(280.0);

        // Compute exact vertical budget so the entire editor fits cleanly above the fold at
        // both 1280×800 and 1024×700 without clipping or vertical scrollbars.
        let timeline_h = 118.0;
        let mixer_h = if self.tracks.is_empty() {
            0.0
        } else {
            self.estimated_audio_mixer_height(content_w) + section_gap
        };
        let compress_opts_h = if self.show_compress_options {
            78.0 + section_gap
        } else {
            0.0
        };
        let action_bar_h = if (content_w - 26.0) < 660.0 {
            94.0
        } else {
            54.0
        };
        let fixed_chrome_h = outer_pad_y * 2.0
            + timeline_h
            + mixer_h
            + compress_opts_h
            + action_bar_h
            + section_gap * 2.0
            + 4.0;

        let min_viewport_h = 176.0;
        let viewport_h = (body_avail_h - fixed_chrome_h).max(min_viewport_h);
        let needs_scroll = fixed_chrome_h + min_viewport_h > body_avail_h + 1.0;

        let mut render_workspace = |ui: &mut Ui| {
            Frame::NONE
                .fill(BG_CANVAS)
                .inner_margin(Margin::symmetric(outer_pad_x as i8, outer_pad_y as i8))
                .show(ui, |ui| {
                    ui.set_width(content_w);
                    ui.spacing_mut().item_spacing.y = 0.0;

                    // 3. Large Centered Cinema Video Viewport
                    self.render_video_viewport(ui, &clip, &ctx, content_w, viewport_h);

                    ui.add_space(section_gap);

                    // 4. Custom-Painted Timeline Scrubber Strip
                    self.render_timeline_strip(ui, &clip, &ctx);

                    if !self.tracks.is_empty() {
                        ui.add_space(section_gap);
                        self.render_audio_mixer_panel(ui);
                    }

                    // Optional Inline Compression Options Strip (anchored directly above Action Bar)
                    if self.show_compress_options {
                        ui.add_space(section_gap);
                        self.render_compress_options_strip(ui, &clip);
                    }

                    ui.add_space(section_gap);

                    // 6. Unified Bottom Action Bar
                    self.render_bottom_action_bar(ui, &clip, &ctx, upload_progress, &mut events);
                });
        };

        if needs_scroll {
            ScrollArea::vertical()
                .id_salt("clip_editor_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| render_workspace(ui));
        } else {
            render_workspace(ui);
        }

        // Push any slider, mute, trim, or loop edits live to the real-time audio engine.
        self.sync_audio_params();

        // Inline Rename Clip modal
        if let Some((old_path, mut stem)) = self.pending_rename.take() {
            let validation_err = crate::ui::sanitize_clip_rename_stem(&stem).err();
            match components::rename_clip_modal(&ctx, &mut stem, validation_err.as_deref()) {
                Some(true) => {
                    events.push(EditorEvent::RenameClip {
                        old_path,
                        new_stem: stem,
                    });
                }
                Some(false) => {}
                None => {
                    self.pending_rename = Some((old_path, stem));
                }
            }
        }

        events
    }

    fn estimated_audio_mixer_height(&self, content_w: f32) -> f32 {
        let inner_w = (content_w - 26.0).max(200.0);
        if inner_w >= 720.0 {
            let rows = self.tracks.len().div_ceil(3) as f32;
            26.0 + 18.0 + 8.0 + rows * 76.0 + (rows - 1.0).max(0.0) * SPACE_2
        } else {
            let rows = self.tracks.len() as f32;
            26.0 + 18.0 + 8.0 + rows * 76.0 + (rows - 1.0).max(0.0) * SPACE_2
        }
    }

    fn render_top_bar(&mut self, ui: &mut Ui, clip: &LibraryClip) {
        let bar_w = ui.available_width().max(320.0);
        let (bar_rect, _) =
            ui.allocate_exact_size(Vec2::new(bar_w, TOP_BAR_HEIGHT), Sense::hover());

        let painter = ui.painter();
        painter.rect_filled(bar_rect, egui::CornerRadius::ZERO, BG_CANVAS);
        painter.hline(
            bar_rect.left()..=bar_rect.right(),
            bar_rect.bottom() - 0.5,
            Stroke::new(1.0, BORDER_DIVIDER),
        );

        let inner_rect = Rect::from_min_max(
            Pos2::new(bar_rect.left() + SPACE_6, bar_rect.top()),
            Pos2::new(
                (bar_rect.right() - SPACE_6).max(bar_rect.left() + SPACE_6 + 80.0),
                bar_rect.bottom(),
            ),
        );

        let spec_text = format_clip_spec_readout(clip);
        let spec_w = ui
            .painter()
            .layout_no_wrap(spec_text.clone(), font_mono(11.5), TEXT_SECONDARY)
            .size()
            .x;

        let mut bar_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(inner_rect)
                .layout(Layout::left_to_right(Align::Center)),
        );
        {
            let ui = &mut bar_ui;
            ui.spacing_mut().item_spacing.x = SPACE_2;

            let title = format_editor_clip_title(clip);
            let title_max_w = (inner_rect.right() - ui.cursor().left() - spec_w - 66.0).max(80.0);
            let title_resp = ui
                .scope(|ui| {
                    ui.set_max_width(title_max_w);
                    ui.add(
                        Label::new(
                            RichText::new(&title)
                                .font(font_semibold(17.0))
                                .color(TEXT_PRIMARY),
                        )
                        .truncate(),
                    )
                })
                .inner;
            title_resp.on_hover_text(&clip.metadata.filename);

            if components::icon_button(ui, Icon::Pencil, "Rename clip", false, false).clicked() {
                let current_stem = clip
                    .metadata
                    .path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.pending_rename = Some((clip.metadata.path.clone(), current_stem));
            }

            // Right-aligned tabular monospace video/file spec readout.
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(text_mono(spec_text, 11.5, TEXT_SECONDARY));
            });
        }
    }

    fn render_video_viewport(
        &mut self,
        ui: &mut Ui,
        clip: &LibraryClip,
        ctx: &Context,
        avail_w: f32,
        viewport_h: f32,
    ) {
        let (stage_rect, stage_resp) =
            ui.allocate_exact_size(Vec2::new(avail_w, viewport_h), Sense::click());
        if stage_resp.hovered() {
            ctx.set_cursor_icon(CursorIcon::PointingHand);
        }

        let painter = ui.painter_at(stage_rect);
        painter.rect(
            stage_rect,
            CORNER_CARD,
            BG_LETTERBOX,
            Stroke::new(1.0, BORDER_SUBTLE),
            StrokeKind::Inside,
        );

        let aspect = if clip.probe.height > 0 {
            (clip.probe.width as f32 / clip.probe.height as f32).clamp(0.5, 3.0)
        } else {
            16.0 / 9.0
        };

        // Concentric 4px inner matte so 8px frame corners nest harmoniously inside 12px card.
        let inner_stage = stage_rect.shrink(4.0);
        let max_w = inner_stage.width().max(1.0);
        let max_h = inner_stage.height().max(1.0);
        let (frame_w, frame_h) = if max_w / max_h > aspect {
            (max_h * aspect, max_h)
        } else {
            (max_w, max_w / aspect)
        };
        let frame_rect = Rect::from_center_size(inner_stage.center(), Vec2::new(frame_w, frame_h));

        if let Some(ref tex) = self.preview_texture {
            Image::from_texture((tex.id(), tex.resolution_vec2()))
                .corner_radius(CORNER_CONTROL)
                .paint_at(ui, frame_rect);
            components::paint_image_outline(&painter, frame_rect, CORNER_CONTROL);

            // Subtle centered Play overlay badge when paused so clicking anywhere to play is obvious.
            if !self.is_playing {
                let hover_t = ctx
                    .animate_bool_responsive(stage_resp.id.with("play_cue"), stage_resp.hovered());
                let radius = egui::lerp(22.0..=25.0, hover_t);
                let bg = OVERLAY_PILL_BG.gamma_multiply(egui::lerp(0.82..=1.0, hover_t));
                let border = BORDER_SUBTLE.lerp_to_gamma(BORDER_HOVER, hover_t);
                let center = frame_rect.center();
                painter.circle(center, radius, bg, Stroke::new(1.0, border));
                let icon_rect =
                    Rect::from_center_size(Pos2::new(center.x + 1.5, center.y), Vec2::splat(18.0));
                components::paint_icon(&painter, icon_rect, Icon::Play, TEXT_PRIMARY, 1.8);
            }
        } else if let Some(ref err) = self.preview_error {
            let center = stage_rect.center();
            let badge_rect =
                Rect::from_center_size(Pos2::new(center.x, center.y - 22.0), Vec2::splat(36.0));
            painter.rect(
                badge_rect,
                CORNER_CONTROL,
                BG_SURFACE,
                Stroke::new(1.0, BORDER_SUBTLE),
                StrokeKind::Inside,
            );
            components::paint_icon(
                &painter,
                Rect::from_center_size(badge_rect.center(), Vec2::splat(18.0)),
                Icon::AlertCircle,
                DESTRUCTIVE,
                1.65,
            );
            painter.text(
                Pos2::new(center.x, center.y + 12.0),
                Align2::CENTER_CENTER,
                "Preview unavailable",
                font_medium(13.0),
                TEXT_PRIMARY,
            );
            painter.text(
                Pos2::new(center.x, center.y + 30.0),
                Align2::CENTER_CENTER,
                if self.codec_warning.is_some() {
                    "See the codec warning above for next steps."
                } else {
                    err.as_str()
                },
                font_regular(11.5),
                TEXT_MUTED,
            );
        } else {
            let center = stage_rect.center();
            let tile_rect =
                Rect::from_center_size(Pos2::new(center.x, center.y - 14.0), Vec2::splat(40.0));
            painter.rect(
                tile_rect,
                CORNER_CONTROL,
                BG_SURFACE,
                Stroke::new(1.0, BORDER_SUBTLE),
                StrokeKind::Inside,
            );
            components::paint_icon(
                &painter,
                Rect::from_center_size(tile_rect.center(), Vec2::splat(18.0)),
                Icon::Film,
                TEXT_MUTED,
                1.55,
            );
            painter.text(
                Pos2::new(center.x, center.y + 20.0),
                Align2::CENTER_CENTER,
                "Decoding preview…",
                font_regular(12.5),
                TEXT_MUTED,
            );
        }

        // Persistent codec compatibility warning banner overlaid at the top of the stage
        // when this system cannot decode the clip's codec.
        if let Some(ref warning) = self.codec_warning {
            let banner_rect = Rect::from_min_max(
                stage_rect.min + Vec2::new(SPACE_3, SPACE_3),
                Pos2::new(stage_rect.max.x - SPACE_3, stage_rect.min.y + 160.0),
            );
            let mut banner_ui = ui.new_child(
                UiBuilder::new()
                    .max_rect(banner_rect)
                    .layout(Layout::top_down(Align::Center)),
            );
            Frame::NONE
                .fill(STATUS_WARNING_SOFT)
                .stroke(Stroke::new(1.0, STATUS_WARNING_BORDER))
                .corner_radius(CORNER_CONTROL)
                .inner_margin(Margin::symmetric(SPACE_3 as i8, SPACE_2 as i8))
                .shadow(Shadow::NONE)
                .show(&mut banner_ui, |ui| {
                    ui.set_width((banner_rect.width() - SPACE_3 * 2.0).max(120.0));
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        components::icon_widget(ui, Icon::AlertCircle, 15.0, STATUS_WARNING);
                        ui.add(
                            egui::Label::new(
                                RichText::new(warning.as_str())
                                    .font(font_medium(12.0))
                                    .color(TEXT_PRIMARY),
                            )
                            .wrap(),
                        );
                    });
                });
        }

        let clicked_viewport = stage_resp.clicked_by(egui::PointerButton::Primary);
        let _ = stage_resp.on_hover_text("Click or press Space to play or pause");
        if clicked_viewport {
            self.toggle_play_pause(ctx);
        }
    }

    fn render_timeline_strip(&mut self, ui: &mut Ui, clip: &LibraryClip, ctx: &Context) {
        let duration = clip.probe.duration_secs.max(0.0);
        let selected_span = (self.trim_out_secs - self.trim_in_secs).max(0.0);

        Frame::NONE
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CORNER_PANEL)
            .inner_margin(Margin::same(SPACE_3 as i8))
            .shadow(Shadow::NONE)
            .show(ui, |ui| {
                let inner_w = ui.available_width().max(240.0);
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 0.0;

                // Top metadata row: Left live timestamp | Center In/Out/Selected | Right snap + reset
                let (meta_rect, _) =
                    ui.allocate_exact_size(Vec2::new(inner_w, 30.0), Sense::hover());

                // 1. Left: Live tabular timestamp readout (`00:12.4 / 00:30.0`)
                let left_end_x = {
                    let mut left_ui = ui.new_child(
                        UiBuilder::new()
                            .max_rect(meta_rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    left_ui.spacing_mut().item_spacing.x = 5.0;
                    left_ui.label(text_mono(
                        format_timestamp_tenths(self.playhead_secs),
                        13.0,
                        TEXT_PRIMARY,
                    ));
                    left_ui.label(text_mono(
                        format!("/ {}", format_timestamp_tenths(duration)),
                        12.5,
                        TEXT_MUTED,
                    ));
                    left_ui.cursor().left()
                };

                // 2. Right: Snap keyframes toggle + Reset trim button
                let mut snap_changed = false;
                let mut reset_clicked = false;
                let right_start_x = {
                    let mut right_ui = ui.new_child(
                        UiBuilder::new()
                            .max_rect(meta_rect)
                            .layout(Layout::right_to_left(Align::Center)),
                    );
                    right_ui.spacing_mut().item_spacing.x = SPACE_2;
                    if components::icon_button(
                        &mut right_ui,
                        Icon::RotateCcw,
                        "Reset trim range",
                        false,
                        false,
                    )
                    .clicked()
                    {
                        reset_clicked = true;
                    }
                    if components::toggle_switch(&mut right_ui, &mut self.snap_in_to_keyframe)
                        .on_hover_text(
                            "Snap trim In handle to IDR keyframes for instant lossless export",
                        )
                        .changed()
                    {
                        snap_changed = true;
                    }
                    right_ui.label(
                        RichText::new("Snap keyframes")
                            .font(font_medium(12.0))
                            .color(TEXT_SECONDARY),
                    );
                    right_ui.cursor().right()
                };

                if reset_clicked {
                    self.trim_in_secs = 0.0;
                    self.trim_out_secs = duration;
                }
                if snap_changed && self.snap_in_to_keyframe {
                    let aligned_in = snap_to_keyframe_before(
                        self.trim_in_secs,
                        &clip.probe.keyframe_timestamps_secs,
                    );
                    let (ti, to) = clamp_trim_range(aligned_in, self.trim_out_secs, duration);
                    self.trim_in_secs = ti;
                    self.trim_out_secs = to;
                }

                // 3. Center: In, Out, and Selected tabular mono badges
                let center_zone = Rect::from_min_max(
                    Pos2::new((left_end_x + 12.0).min(meta_rect.right()), meta_rect.top()),
                    Pos2::new(
                        (right_start_x - 12.0).max(left_end_x + 12.0),
                        meta_rect.bottom(),
                    ),
                );
                if center_zone.width() >= 210.0 {
                    let in_val = format_timestamp_precise(self.trim_in_secs);
                    let out_val = format_timestamp_precise(self.trim_out_secs);
                    let sel_val = format_timestamp_precise(selected_span);

                    let in_w = measure_trim_badge_w(ui, "In", &in_val);
                    let out_w = measure_trim_badge_w(ui, "Out", &out_val);
                    let sel_w = measure_trim_badge_w(ui, "Selected", &sel_val);
                    let badges_w = in_w + out_w + sel_w + SPACE_2 * 2.0;
                    let start_x = (meta_rect.center().x - badges_w * 0.5).clamp(
                        center_zone.left(),
                        (center_zone.right() - badges_w).max(center_zone.left()),
                    );
                    let badge_rect = Rect::from_min_max(
                        Pos2::new(start_x, center_zone.top()),
                        Pos2::new(
                            (start_x + badges_w).min(center_zone.right()),
                            center_zone.bottom(),
                        ),
                    );

                    let mut center_ui = ui.new_child(
                        UiBuilder::new()
                            .max_rect(badge_rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    center_ui.spacing_mut().item_spacing.x = SPACE_2;
                    render_trim_badge(&mut center_ui, "In", &in_val, TEXT_PRIMARY, false);
                    render_trim_badge(&mut center_ui, "Out", &out_val, TEXT_PRIMARY, false);
                    render_trim_badge(&mut center_ui, "Selected", &sel_val, ACCENT_HOVER, true);
                }

                ui.add_space(SPACE_1);

                // Full-width custom-painted interactive timeline scrubber
                let tl_out = components::timeline_scrubber(
                    ui,
                    TimelineState {
                        id_salt: "clip_editor_timeline",
                        duration_secs: duration,
                        playhead_secs: &mut self.playhead_secs,
                        trim_in_secs: &mut self.trim_in_secs,
                        trim_out_secs: &mut self.trim_out_secs,
                        keyframes_secs: &clip.probe.keyframe_timestamps_secs,
                        snap_in_to_keyframe: self.snap_in_to_keyframe,
                        min_span_secs: MIN_TRIM_SPAN_SECS,
                        drag_mode: &mut self.drag_mode,
                    },
                );

                if tl_out.interaction_started {
                    self.resume_playback_after_scrub = self.is_playing;
                    self.stop_playback();
                }
                if tl_out.interaction_ended {
                    let final_ts = self.playhead_secs;
                    let should_resume = self.resume_playback_after_scrub;
                    self.resume_playback_after_scrub = false;
                    self.seek_to(final_ts, ctx, true);
                    let can_continue = self.loop_selection
                        || final_ts < (self.trim_out_secs - 0.05).max(self.trim_in_secs);
                    if should_resume && can_continue {
                        self.is_playing = true;
                        self.last_play_tick = Some(Instant::now());
                        self.ensure_audio_decode_started(ctx);
                        self.sync_audio_params();
                        self.audio_preview.seek_secs(final_ts);
                        self.audio_preview.play();
                        self.start_continuous_video_stream(final_ts, ctx);
                    }
                } else if tl_out.playhead_changed {
                    let target_ts = self.playhead_secs;
                    self.seek_to(target_ts, ctx, false);
                }
            });
    }

    fn render_audio_mixer_panel(&mut self, ui: &mut Ui) {
        components::inset_card(ui, SPACE_3, |ui| {
            let inner_w = ui.available_width().max(200.0);
            ui.set_width(inner_w);
            ui.spacing_mut().item_spacing.y = 0.0;

            let enabled_count = self.tracks.iter().filter(|t| t.is_active()).count();
            let (caption, caption_color) = if enabled_count == 0 {
                ("All tracks muted — video-only export", STATUS_WARNING)
            } else {
                ("Preserved separately on lossless export", TEXT_MUTED)
            };

            // Compact 18px header row (avoids 28px interact_size inflation)
            let (header_rect, _) = ui.allocate_exact_size(Vec2::new(inner_w, 18.0), Sense::hover());
            let mut header_ui = ui.new_child(
                UiBuilder::new()
                    .max_rect(header_rect)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            header_ui.label(
                RichText::new("Audio tracks")
                    .font(font_semibold(13.0))
                    .color(TEXT_PRIMARY),
            );
            header_ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(caption)
                        .font(font_regular(11.5))
                        .color(caption_color),
                );
            });

            ui.add_space(SPACE_2);

            // Horizontal 3-column strip when width >= 720px; stacked cleanly when narrow.
            let horizontal_strip = inner_w >= 720.0;
            if horizontal_strip {
                let gap = SPACE_2;
                let total_tracks = self.tracks.len();
                let mut row_start = 0;
                while row_start < total_tracks {
                    if row_start > 0 {
                        ui.add_space(SPACE_2);
                    }
                    let row_end = (row_start + 3).min(total_tracks);
                    let cols = row_end - row_start;
                    let col_w = ((inner_w - gap * (cols as f32 - 1.0)) / cols as f32)
                        .floor()
                        .max(180.0);

                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for track in &mut self.tracks[row_start..row_end] {
                            ui.allocate_ui_with_layout(
                                Vec2::new(col_w, 0.0),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_width(col_w);
                                    render_audio_track_cell(ui, track, col_w);
                                },
                            );
                        }
                    });
                    row_start = row_end;
                }
            } else {
                for (idx, track) in self.tracks.iter_mut().enumerate() {
                    if idx > 0 {
                        ui.add_space(SPACE_2);
                    }
                    render_audio_track_cell(ui, track, inner_w);
                }
            }
        });
    }

    fn render_compress_options_strip(&mut self, ui: &mut Ui, clip: &LibraryClip) {
        Frame::NONE
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CORNER_PANEL)
            .inner_margin(Margin::symmetric(SPACE_3 as i8, 10))
            .shadow(Shadow::NONE)
            .show(ui, |ui| {
                let inner_w = ui.available_width().max(240.0);
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 0.0;

                // Row 1: Target size segmented presets (left) + Use trim / Mix audio toggles (right)
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    ui.label(
                        RichText::new("Target size")
                            .font(font_medium(12.0))
                            .color(TEXT_SECONDARY),
                    );
                    if components::segmented_control(
                        ui,
                        "editor_compress_preset",
                        &mut self.compress_preset,
                        &[
                            (CompressPreset::DiscordFree, "9.5 MB"),
                            (CompressPreset::Target25Mb, "25 MB"),
                            (CompressPreset::DiscordNitro, "48 MB"),
                        ],
                    ) {
                        self.target_mb = self.compress_preset.target_mb();
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        let _ = components::toggle_switch(ui, &mut self.compress_mix_audio)
                            .on_hover_text(
                                "Mix all active audio tracks into a single stereo track for higher video bitrate",
                            );
                        ui.label(
                            RichText::new("Mix audio")
                                .font(font_medium(12.0))
                                .color(TEXT_SECONDARY),
                        );

                        ui.add_space(SPACE_2);

                        let _ = components::toggle_switch(ui, &mut self.compress_use_trim)
                            .on_hover_text("Compress only the active [In, Out] trim selection");
                        ui.label(
                            RichText::new("Use trim")
                                .font(font_medium(12.0))
                                .color(TEXT_SECONDARY),
                        );
                    });
                });

                ui.add_space(6.0);

                // Row 2: Live `calculate_compression_plan` monospace preview
                match self.compute_live_compression_plan(clip) {
                    Ok(plan) => {
                        let audio_desc = if plan.output_audio_tracks == 0 {
                            "Muted".to_string()
                        } else {
                            format!(
                                "{} ({} trk)",
                                format_bitrate_bps(plan.audio_bitrate_bps),
                                plan.output_audio_tracks
                            )
                        };
                        let preview_line = format!(
                            "Plan: {}×{}  {:.0} fps  ·  Video {}  ·  Audio {}  ·  Est. {}",
                            plan.output_width,
                            plan.output_height,
                            plan.output_fps,
                            format_bitrate_bps(plan.video_bitrate_bps),
                            audio_desc,
                            format_bytes(plan.estimated_total_bytes)
                        );
                        ui.add(Label::new(text_mono(preview_line, 11.5, TEXT_MUTED)).truncate());
                    }
                    Err(err) => {
                        ui.label(
                            RichText::new(format!("Plan unavailable: {err}"))
                                .font(font_regular(11.5))
                                .color(DESTRUCTIVE),
                        );
                    }
                }
            });
    }

    fn render_bottom_action_bar(
        &mut self,
        ui: &mut Ui,
        clip: &LibraryClip,
        ctx: &Context,
        upload_progress: Option<f32>,
        events: &mut Vec<EditorEvent>,
    ) {
        Frame::NONE
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CORNER_CARD)
            .inner_margin(Margin::symmetric(SPACE_3 as i8, 10))
            .shadow(Shadow::NONE)
            .show(ui, |ui| {
                let bar_w = ui.available_width().max(240.0);
                ui.set_width(bar_w);

                let compact_copy = bar_w < 920.0;
                let compact_upload = bar_w < 860.0;
                let compact_compress = bar_w < 800.0;
                let stacked_bar = bar_w < 660.0;

                if stacked_bar {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = SPACE_2;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = SPACE_1;
                            self.render_transport_cluster(ui, clip, ctx);
                        });
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = SPACE_1;
                            self.render_export_cluster_ltr(
                                ui,
                                clip,
                                ctx,
                                upload_progress,
                                events,
                                true,
                                true,
                                compact_compress,
                            );
                        });
                    });
                } else {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_1;
                        self.render_transport_cluster(ui, clip, ctx);

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = SPACE_1;
                            self.render_export_cluster_rtl(
                                ui,
                                clip,
                                ctx,
                                upload_progress,
                                events,
                                compact_copy,
                                compact_upload,
                                compact_compress,
                            );
                        });
                    });
                }
            });
    }

    fn render_transport_cluster(&mut self, ui: &mut Ui, clip: &LibraryClip, ctx: &Context) {
        let (play_icon, play_label) = if self.is_playing {
            (Icon::Pause, "Pause")
        } else {
            (Icon::Play, "Play")
        };
        if components::secondary_button(ui, Some(play_icon), play_label)
            .on_hover_text("Play or pause preview (Space)")
            .clicked()
        {
            self.toggle_play_pause(ctx);
        }

        if components::icon_button(
            ui,
            Icon::Repeat,
            "Loop trim selection (L)",
            self.loop_selection,
            false,
        )
        .clicked()
        {
            self.loop_selection = !self.loop_selection;
            self.sync_audio_params();
        }

        if components::icon_button(ui, Icon::SkipBack, "Previous keyframe", false, false).clicked()
        {
            self.stop_playback();
            let target = prev_keyframe(self.playhead_secs, &clip.probe.keyframe_timestamps_secs);
            self.seek_to(target, ctx, true);
        }

        if components::icon_button(ui, Icon::SkipForward, "Next keyframe", false, false).clicked() {
            self.stop_playback();
            let target = next_keyframe(
                self.playhead_secs,
                &clip.probe.keyframe_timestamps_secs,
                clip.probe.duration_secs,
            );
            self.seek_to(target, ctx, true);
        }

        // Subtle vertical divider separating transport from quick trim markers.
        let (div_rect, _) = ui.allocate_exact_size(Vec2::new(1.0, 18.0), Sense::hover());
        ui.painter().vline(
            div_rect.center().x,
            div_rect.top()..=div_rect.bottom(),
            Stroke::new(1.0, BORDER_DIVIDER),
        );

        if components::ghost_button(ui, None, "Set In")
            .on_hover_text("Set trim In point to current playhead (I)")
            .clicked()
        {
            self.set_trim_in_at_playhead(clip);
        }

        if components::ghost_button(ui, None, "Set Out")
            .on_hover_text("Set trim Out point to current playhead (O)")
            .clicked()
        {
            self.set_trim_out_at_playhead(clip);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_export_cluster_rtl(
        &mut self,
        ui: &mut Ui,
        clip: &LibraryClip,
        ctx: &Context,
        upload_progress: Option<f32>,
        events: &mut Vec<EditorEvent>,
        compact_copy: bool,
        compact_upload: bool,
        compact_compress: bool,
    ) {
        // Rightmost-to-leftmost order for right-to-left layout.
        self.render_trim_export_cta(ui, clip, ctx);
        self.render_compress_options_toggle(ui);
        self.render_compress_action(ui, clip, ctx, compact_compress);
        self.render_folder_action(ui, clip, events);
        self.render_upload_action(ui, clip, upload_progress, events, compact_upload);
        self.render_copy_action(ui, clip, events, compact_copy);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_export_cluster_ltr(
        &mut self,
        ui: &mut Ui,
        clip: &LibraryClip,
        ctx: &Context,
        upload_progress: Option<f32>,
        events: &mut Vec<EditorEvent>,
        compact_copy: bool,
        compact_upload: bool,
        compact_compress: bool,
    ) {
        self.render_copy_action(ui, clip, events, compact_copy);
        self.render_upload_action(ui, clip, upload_progress, events, compact_upload);
        self.render_folder_action(ui, clip, events);
        self.render_compress_action(ui, clip, ctx, compact_compress);
        self.render_compress_options_toggle(ui);
        self.render_trim_export_cta(ui, clip, ctx);
    }

    fn render_upload_action(
        &self,
        ui: &mut Ui,
        clip: &LibraryClip,
        upload_progress: Option<f32>,
        events: &mut Vec<EditorEvent>,
        compact_upload: bool,
    ) {
        if let Some(progress) = upload_progress {
            render_inline_upload_progress(ui, progress, compact_upload);
            return;
        }
        let upload_clicked = if compact_upload {
            components::icon_button(ui, Icon::Upload, "Upload clip to nest.rip", false, false)
                .clicked()
        } else {
            components::secondary_button(ui, Some(Icon::Upload), "Upload")
                .on_hover_text("Upload clip to nest.rip and copy shareable link")
                .clicked()
        };
        if upload_clicked {
            events.push(EditorEvent::UploadToNestrip(clip.metadata.path.clone()));
        }
    }

    fn render_copy_action(
        &self,
        ui: &mut Ui,
        clip: &LibraryClip,
        events: &mut Vec<EditorEvent>,
        compact_copy: bool,
    ) {
        let copy_clicked = if compact_copy {
            components::icon_button(ui, Icon::Copy, "Copy file to clipboard", false, false)
                .clicked()
        } else {
            components::secondary_button(ui, Some(Icon::Copy), "Copy file")
                .on_hover_text("Copy clip file to clipboard (ready to paste into Discord)")
                .clicked()
        };
        if copy_clicked {
            match copy_file_to_clipboard(&clip.metadata.path) {
                Ok(()) => events.push(EditorEvent::ToastSuccess(
                    "Copied clip file to clipboard (ready to paste)".to_string(),
                )),
                Err(err) => events.push(EditorEvent::ToastError(format!(
                    "Clipboard copy failed: {err}"
                ))),
            }
        }
    }

    fn render_folder_action(&self, ui: &mut Ui, clip: &LibraryClip, events: &mut Vec<EditorEvent>) {
        if components::icon_button(ui, Icon::Folder, "Reveal in folder", false, false).clicked() {
            if let Err(err) = open_folder_selecting(&clip.metadata.path) {
                events.push(EditorEvent::ToastError(format!(
                    "Failed to open folder: {err}"
                )));
            }
        }
    }

    fn render_compress_action(
        &mut self,
        ui: &mut Ui,
        clip: &LibraryClip,
        ctx: &Context,
        compact_compress: bool,
    ) {
        if let Some(ref job) = self.active_compress {
            let prog = f32::from_bits(job.progress_bits.load(Ordering::Acquire)).clamp(0.0, 1.0);
            let out_name = job
                .output_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            render_inline_compress_progress(ui, prog, &out_name);
        } else {
            let comp_label = if compact_compress {
                self.compress_preset.compact_button_label()
            } else {
                self.compress_preset.button_label()
            };
            if components::secondary_button(ui, Some(Icon::Sparkles), comp_label)
                .on_hover_text(format!(
                    "Compress clip under {:.1} MB for Discord with optimal resolution and bitrate",
                    self.target_mb
                ))
                .clicked()
            {
                self.start_compress_export(clip, ctx);
            }
        }
    }

    fn render_compress_options_toggle(&mut self, ui: &mut Ui) {
        if components::icon_button(
            ui,
            Icon::SlidersHorizontal,
            "Compression options",
            self.show_compress_options,
            false,
        )
        .clicked()
        {
            self.show_compress_options = !self.show_compress_options;
        }
    }

    fn render_trim_export_cta(&mut self, ui: &mut Ui, clip: &LibraryClip, ctx: &Context) {
        let busy_trim = self.active_trim.is_some();
        let trim_label = if busy_trim { "Exporting…" } else { "Export" };
        let trim_tip = if let Some(ref job) = self.active_trim {
            let out_name = job
                .output_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            format!("Exporting '{out_name}'…")
        } else if self.snap_in_to_keyframe {
            "Export lossless keyframe-aligned [In, Out] trim with enabled audio tracks".to_string()
        } else {
            "Export precise [In, Out] trim with enabled audio tracks".to_string()
        };
        let trim_clicked = ui
            .add_enabled_ui(!busy_trim, |ui| {
                components::primary_button(ui, Some(Icon::Download), trim_label)
                    .on_hover_text(trim_tip)
                    .clicked()
            })
            .inner;
        if trim_clicked {
            self.start_trim_export(clip, ctx);
        }
    }

    fn compute_live_compression_plan(&self, clip: &LibraryClip) -> Result<CompressionPlan> {
        let effective_duration = if self.compress_use_trim {
            (self.trim_out_secs - self.trim_in_secs).max(0.1)
        } else {
            clip.probe.duration_secs.max(0.1)
        };
        let active_audio_count = self.tracks.iter().filter(|t| t.is_active()).count() as u32;
        let target = CompressionTarget {
            duration_secs: effective_duration,
            target_size_mb: self.target_mb,
            source_width: clip.probe.width.max(2),
            source_height: clip.probe.height.max(2),
            source_fps: clip.probe.fps.clamp(1.0, 240.0) as f32,
            audio_tracks: active_audio_count,
            mix_audio_to_single_track: self.compress_mix_audio,
        };
        calculate_compression_plan(&target)
    }

    fn start_trim_export(&mut self, clip: &LibraryClip, ctx: &Context) {
        let input = clip.metadata.path.clone();
        let output = unique_derived_clip_path(&input, "trim");
        let enabled_audio_tracks = enabled_audio_track_ids(&self.tracks);

        let options = TrimOptions {
            start_secs: self.trim_in_secs,
            end_secs: self.trim_out_secs,
            enabled_audio_tracks,
            align_to_keyframe: self.snap_in_to_keyframe,
        };

        let (tx, rx) = bounded::<Result<TrimReport>>(1);
        let worker_out = output.clone();
        let worker_ctx = ctx.clone();

        let _ = thread::Builder::new()
            .name("cliprs-trim".to_string())
            .spawn(move || {
                let res = trim_clip(&input, &worker_out, &options);
                let _ = tx.send(res);
                worker_ctx.request_repaint();
            });

        self.active_trim = Some(ActiveTrimJob {
            output_path: output,
            rx,
        });
    }

    fn start_compress_export(&mut self, clip: &LibraryClip, ctx: &Context) {
        let input = clip.metadata.path.clone();
        let suffix = if (self.target_mb - DISCORD_FREE_TARGET_MB).abs() < 0.6 {
            "discord".to_string()
        } else {
            format!("{}mb", self.target_mb.round() as u32)
        };
        let output = unique_derived_clip_path(&input, &suffix);

        let trim_range = if self.compress_use_trim
            && (self.trim_in_secs > 0.05 || (clip.probe.duration_secs - self.trim_out_secs) > 0.05)
        {
            Some((self.trim_in_secs, self.trim_out_secs))
        } else {
            None
        };

        let options = CompressOptions {
            target_size_mb: self.target_mb,
            mix_audio_to_single_track: self.compress_mix_audio,
            enabled_audio_tracks: enabled_audio_track_ids(&self.tracks),
            trim_range,
        };

        let progress_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let worker_progress = Arc::clone(&progress_bits);
        let (tx, rx) = bounded::<Result<CompressReport>>(1);
        let worker_out = output.clone();
        let worker_ctx = ctx.clone();

        let _ = thread::Builder::new()
            .name("cliprs-compress".to_string())
            .spawn(move || {
                let res = compress_for_target(&input, &worker_out, &options, |p| {
                    worker_progress.store(p.clamp(0.0, 1.0).to_bits(), Ordering::Release);
                    worker_ctx.request_repaint();
                });
                let _ = tx.send(res);
                worker_ctx.request_repaint();
            });

        self.active_compress = Some(ActiveCompressJob {
            output_path: output,
            progress_bits,
            rx,
        });
    }
}

impl Default for ClipEditor {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Private Visual Subcomponents (Zero Stock `egui` Boilerplate)
// ============================================================================

fn render_empty_editor_state(ui: &mut Ui, has_library_clips: bool, events: &mut Vec<EditorEvent>) {
    let avail = ui.available_size();
    let (full_rect, _) = ui.allocate_exact_size(
        Vec2::new(avail.x.max(280.0), avail.y.max(240.0)),
        Sense::hover(),
    );

    let block_w = 380.0f32.min(full_rect.width() - SPACE_6 * 2.0).max(240.0);
    let block_h = 200.0;
    let block_rect = Rect::from_center_size(full_rect.center(), Vec2::new(block_w, block_h));

    let mut child_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(block_rect)
            .layout(Layout::top_down(Align::Center)),
    );
    {
        let ui = &mut child_ui;
        ui.spacing_mut().item_spacing.y = 0.0;

        components::icon_widget(ui, Icon::Scissors, 36.0, ACCENT);
        ui.add_space(SPACE_4);

        ui.label(
            RichText::new("Choose a clip to edit")
                .font(font_semibold(22.0))
                .color(TEXT_PRIMARY),
        );

        ui.add_space(6.0);

        ui.label(
            RichText::new("Open a saved replay to trim it or adjust the audio.")
                .font(font_regular(13.0))
                .color(TEXT_SECONDARY),
        );

        ui.add_space(SPACE_5);

        if has_library_clips {
            let open_lbl_w = ui
                .painter()
                .layout_no_wrap(
                    "Open latest clip".to_owned(),
                    font_medium(12.5),
                    TEXT_PRIMARY,
                )
                .size()
                .x;
            let back_lbl_w = ui
                .painter()
                .layout_no_wrap(
                    "Back to library".to_owned(),
                    font_medium(12.5),
                    TEXT_PRIMARY,
                )
                .size()
                .x;
            let open_btn_w = 10.0 + 14.5 + 6.0 + open_lbl_w + 13.0;
            let back_btn_w = 13.0 + back_lbl_w + 13.0;
            let total_btns_w = open_btn_w + SPACE_2 + back_btn_w;

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = SPACE_2;
                let pad = ((ui.available_width() - total_btns_w) * 0.5).max(0.0);
                ui.add_space(pad);
                if components::primary_button(ui, Some(Icon::Film), "Open latest clip").clicked() {
                    events.push(EditorEvent::OpenLatestClip);
                }
                if components::ghost_button(ui, None, "Back to library").clicked() {
                    events.push(EditorEvent::GoToLibrary);
                }
            });
        } else if components::primary_button(ui, Some(Icon::ChevronLeft), "Back to library")
            .clicked()
        {
            events.push(EditorEvent::GoToLibrary);
        }
    }
}

fn measure_trim_badge_w(ui: &Ui, label: &str, value: &str) -> f32 {
    let lbl_w = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font_medium(11.0), TEXT_SECONDARY)
        .size()
        .x;
    let val_w = ui
        .painter()
        .layout_no_wrap(value.to_owned(), font_mono(11.5), TEXT_PRIMARY)
        .size()
        .x;
    // 8px left + 8px right padding + 6px inner gap
    16.0 + lbl_w + 6.0 + val_w
}

fn render_trim_badge(ui: &mut Ui, label: &str, value: &str, value_color: Color32, accent: bool) {
    let lbl_galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), font_medium(11.0), TEXT_SECONDARY);
    let val_galley = ui
        .painter()
        .layout_no_wrap(value.to_owned(), font_mono(11.5), value_color);
    let pad_x = 8.0;
    let gap = 6.0;
    let total_w = pad_x * 2.0 + lbl_galley.size().x + gap + val_galley.size().x;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total_w, 24.0), Sense::hover());

    if ui.is_rect_visible(rect) {
        let (fill, border) = if accent {
            (ACCENT_SOFT, ACCENT_BORDER)
        } else {
            (BG_INPUT, BORDER_SUBTLE)
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_SM,
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        let lbl_w = lbl_galley.size().x;
        let lbl_h = lbl_galley.size().y;
        let val_h = val_galley.size().y;
        painter.galley(
            Pos2::new(rect.left() + pad_x, rect.center().y - lbl_h * 0.5),
            lbl_galley,
            TEXT_SECONDARY,
        );
        painter.galley(
            Pos2::new(
                rect.left() + pad_x + lbl_w + gap,
                rect.center().y - val_h * 0.5,
            ),
            val_galley,
            value_color,
        );
    }
}

fn render_audio_track_cell(ui: &mut Ui, track: &mut TrackMixerState, cell_w: f32) {
    let (active_icon, muted_icon) = track_semantic_icons(track.info.kind);
    let is_active = track.is_active();
    let display_icon = if track.muted { muted_icon } else { active_icon };
    let mute_btn_icon = match (track.info.kind, track.muted) {
        (AudioTrackKind::Microphone, true) => Icon::MicMuted,
        (AudioTrackKind::Microphone, false) => Icon::Mic,
        (_, true) => Icon::VolumeMuted,
        (_, false) => Icon::Volume,
    };
    let icon_color = if track.muted {
        DESTRUCTIVE
    } else if !is_active {
        TEXT_MUTED
    } else {
        TEXT_SECONDARY
    };
    let label_color = if is_active { TEXT_PRIMARY } else { TEXT_MUTED };
    let pct_text = if track.muted {
        "Muted".to_string()
    } else {
        format!("{:.0}%", track.volume_pct)
    };
    let pct_color = if track.muted {
        DESTRUCTIVE
    } else if !is_active {
        TEXT_MUTED
    } else if track.volume_pct > 100.5 {
        STATUS_WARNING
    } else {
        TEXT_PRIMARY
    };
    let mute_tooltip = if track.muted {
        "Unmute track"
    } else {
        "Mute track"
    };
    let codec_tooltip = format!(
        "Track #{} · {} · {} kHz · {}ch",
        track.info.track_id,
        track.info.codec.as_str().to_ascii_uppercase(),
        track.info.sample_rate / 1000,
        track.info.channels
    );
    let display_name = track_display_label(&track.info).to_owned();
    let (card_fill, card_border) = if track.muted {
        (BG_INPUT, DESTRUCTIVE_BORDER.gamma_multiply(0.55))
    } else if !is_active {
        (BG_INPUT, BORDER_SUBTLE)
    } else {
        (BG_CONTROL, BORDER_SUBTLE)
    };

    Frame::NONE
        .fill(card_fill)
        .stroke(Stroke::new(1.0, card_border))
        .corner_radius(CORNER_CONTROL)
        .inner_margin(Margin::same(10))
        .shadow(Shadow::NONE)
        .show(ui, |ui| {
            // Subtract 20px inner margin + 2px stroke so cell never expands past `cell_w`.
            let inner_w = (cell_w - 22.0).max(120.0);
            ui.set_width(inner_w);
            ui.spacing_mut().item_spacing.y = 0.0;

            let (top_rect, _) = ui.allocate_exact_size(Vec2::new(inner_w, 30.0), Sense::hover());

            // Right side first: mute toggle icon button + tabular mono percentage (`100%`/`Muted`).
            let right_start_x = {
                let mut right_ui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(top_rect)
                        .layout(Layout::right_to_left(Align::Center)),
                );
                right_ui.spacing_mut().item_spacing.x = 6.0;
                if components::icon_button(
                    &mut right_ui,
                    mute_btn_icon,
                    mute_tooltip,
                    track.muted,
                    !track.muted,
                )
                .clicked()
                {
                    track.muted = !track.muted;
                }
                right_ui.label(text_mono(pct_text, 11.5, pct_color));
                right_ui.cursor().right()
            };

            // Left side: live status dot + semantic vector icon + truncated track label.
            let left_max_x = (right_start_x - 8.0).max(top_rect.left() + 40.0);
            let left_rect =
                Rect::from_min_max(top_rect.min, Pos2::new(left_max_x, top_rect.bottom()));
            {
                let mut left_ui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(left_rect)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                left_ui.spacing_mut().item_spacing.x = 6.0;
                let (dot_rect, _) =
                    left_ui.allocate_exact_size(Vec2::new(7.0, 14.0), Sense::hover());
                let dot_col = if track.muted {
                    DESTRUCTIVE
                } else if is_active {
                    STATUS_LIVE
                } else {
                    TEXT_MUTED
                };
                left_ui
                    .painter()
                    .circle_filled(dot_rect.center(), 3.0, dot_col);
                components::icon_widget(&mut left_ui, display_icon, 14.5, icon_color);
                left_ui
                    .add(
                        Label::new(
                            RichText::new(display_name)
                                .font(font_medium(12.5))
                                .color(label_color),
                        )
                        .truncate(),
                    )
                    .on_hover_text(codec_tooltip);
            }

            let slider_w = inner_w.max(80.0);
            ui.add_enabled_ui(!track.muted, |ui| {
                let resp = components::sleek_slider(
                    ui,
                    ("clip_editor_track_vol", track.info.track_id),
                    &mut track.volume_pct,
                    0.0..=200.0,
                    slider_w,
                );
                if resp.changed() {
                    track.volume_pct = track.volume_pct.round();
                }
                if resp.double_clicked() {
                    track.volume_pct = 100.0;
                }
            });
        });
}

fn render_inline_compress_progress(ui: &mut Ui, progress: f32, output_filename: &str) {
    let clamped = progress.clamp(0.0, 1.0);
    let label = format!("Compressing {:>3.0}%", clamped * 100.0);
    let desired = Vec2::new(152.0, 32.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::hover());

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_CONTROL,
            BG_INPUT,
            Stroke::new(1.0, ACCENT_BORDER),
            StrokeKind::Inside,
        );

        // Soft progress fill sweep + crisp 2px bottom progress bar
        let fill_w = (rect.width() * clamped).clamp(0.0, rect.width());
        if fill_w > 1.0 {
            let sweep_rect =
                Rect::from_min_max(rect.min, Pos2::new(rect.left() + fill_w, rect.bottom()));
            painter.rect_filled(sweep_rect, CORNER_CONTROL, ACCENT_SOFT);

            let bar_rect = Rect::from_min_max(
                Pos2::new(rect.left() + 2.0, rect.bottom() - 3.0),
                Pos2::new(
                    (rect.left() + fill_w - 2.0).max(rect.left() + 2.0),
                    rect.bottom() - 1.0,
                ),
            );
            painter.rect_filled(bar_rect, CORNER_PILL, ACCENT);
        }

        let icon_rect = Rect::from_center_size(
            Pos2::new(rect.left() + 17.0, rect.center().y),
            Vec2::splat(14.0),
        );
        components::paint_icon(painter, icon_rect, Icon::Sparkles, ACCENT_HOVER, 1.6);

        let galley = painter.layout_no_wrap(label, font_mono(11.5), TEXT_PRIMARY);
        painter.galley(
            Pos2::new(rect.left() + 30.0, rect.center().y - galley.size().y * 0.5),
            galley,
            TEXT_PRIMARY,
        );
    }

    if !output_filename.is_empty() {
        response.on_hover_text(format!("Writing '{output_filename}'…"));
    }
}

fn render_inline_upload_progress(ui: &mut Ui, progress: f32, compact: bool) {
    let clamped = progress.clamp(0.0, 1.0);
    let pct = (clamped * 100.0).round() as u32;
    let (label, desired_w) = if compact {
        (format!("{pct:>3}%"), 72.0)
    } else {
        (format!("Uploading {pct}%"), 132.0)
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(desired_w, 32.0), Sense::hover());

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_CONTROL,
            BG_INPUT,
            Stroke::new(1.0, ACCENT_BORDER),
            StrokeKind::Inside,
        );

        let fill_w = (rect.width() * clamped).clamp(0.0, rect.width());
        if fill_w > 1.0 {
            let sweep_rect =
                Rect::from_min_max(rect.min, Pos2::new(rect.left() + fill_w, rect.bottom()));
            painter.rect_filled(sweep_rect, CORNER_CONTROL, ACCENT_SOFT);

            let bar_rect = Rect::from_min_max(
                Pos2::new(rect.left() + 2.0, rect.bottom() - 3.0),
                Pos2::new(
                    (rect.left() + fill_w - 2.0).max(rect.left() + 2.0),
                    rect.bottom() - 1.0,
                ),
            );
            painter.rect_filled(bar_rect, CORNER_PILL, ACCENT);
        }

        let icon_rect = Rect::from_center_size(
            Pos2::new(rect.left() + 16.0, rect.center().y),
            Vec2::splat(14.0),
        );
        components::paint_icon(painter, icon_rect, Icon::Upload, ACCENT_HOVER, 1.6);

        let galley = painter.layout_no_wrap(label, font_mono(11.5), TEXT_PRIMARY);
        painter.galley(
            Pos2::new(rect.left() + 28.0, rect.center().y - galley.size().y * 0.5),
            galley,
            TEXT_PRIMARY,
        );
    }

    let _ = response.on_hover_text(format!("Uploading clip to nest.rip ({pct}%)…"));
}

fn track_semantic_icons(kind: AudioTrackKind) -> (Icon, Icon) {
    match kind {
        AudioTrackKind::GameSystem => (Icon::Headphones, Icon::VolumeMuted),
        AudioTrackKind::Microphone => (Icon::Mic, Icon::MicMuted),
        AudioTrackKind::VoiceChat => (Icon::Volume, Icon::VolumeMuted),
    }
}

fn track_display_label(info: &AudioTrackInfo) -> &str {
    if !info.label.is_empty() && info.label != "Game / System" {
        &info.label
    } else {
        match info.kind {
            AudioTrackKind::GameSystem => "Game Audio",
            AudioTrackKind::Microphone => "Microphone",
            AudioTrackKind::VoiceChat => "Voice Chat",
        }
    }
}

fn format_video_codec(codec: VideoCodec) -> &'static str {
    codec.display_label()
}

fn format_clip_spec_readout(clip: &LibraryClip) -> String {
    format!(
        "{}×{}   {:.0} fps   {}   {}",
        clip.probe.width,
        clip.probe.height,
        clip.probe.fps,
        format_video_codec(clip.probe.video_codec),
        format_bytes(clip.metadata.size_bytes)
    )
}

fn format_timestamp_tenths(secs: f64) -> String {
    let clamped = if secs.is_finite() && secs > 0.0 {
        secs
    } else {
        0.0
    };
    let total_tenths = (clamped * 10.0).round() as u64;
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let mins = total_secs / 60;
    let rem_secs = total_secs % 60;
    format!("{mins:02}:{rem_secs:02}.{tenths}")
}

fn format_editor_clip_title(clip: &LibraryClip) -> String {
    let title = crate::ui::library::format_clip_title(clip);
    let date = clip
        .metadata
        .created_at_utc
        .with_timezone(&Local)
        .format("%b %d, %H:%M")
        .to_string();
    if title.starts_with(&date) {
        title
    } else {
        format!("{title}  ·  {date}")
    }
}

// ============================================================================
// Pure Timeline, Keyframe Snap, Track Mask & Output Path Helpers (Unit-Tested)
// ============================================================================

/// Clamp `[in_secs, out_secs]` cleanly inside `[0.0, duration]` while maintaining a
/// minimum selection span (`MIN_TRIM_SPAN_SECS`, or `duration` for ultra-short clips).
pub fn clamp_trim_range(in_secs: f64, out_secs: f64, duration: f64) -> (f64, f64) {
    let dur = if duration.is_finite() && duration > 0.0 {
        duration
    } else {
        return (0.0, 0.0);
    };
    let min_span = MIN_TRIM_SPAN_SECS.min(dur);

    let mut start = if in_secs.is_finite() {
        in_secs.clamp(0.0, dur)
    } else {
        0.0
    };
    let mut end = if out_secs.is_finite() {
        out_secs.clamp(0.0, dur)
    } else {
        dur
    };

    if end < start + min_span {
        if start + min_span <= dur {
            end = start + min_span;
        } else {
            end = dur;
            start = (dur - min_span).max(0.0);
        }
    }

    (start, end)
}

/// Snap `timestamp_secs` to the IDR keyframe at or immediately before it (matching
/// `cliprs_editor::trim_clip_lossless` semantics).
pub fn snap_to_keyframe_before(timestamp_secs: f64, keyframes: &[f64]) -> f64 {
    if keyframes.is_empty() || !timestamp_secs.is_finite() {
        return timestamp_secs.max(0.0);
    }
    let target = timestamp_secs + 0.001;
    let mut best: Option<f64> = None;
    for &kf in keyframes {
        if kf <= target {
            best = Some(kf);
        } else {
            break;
        }
    }
    best.unwrap_or(keyframes[0]).max(0.0)
}

/// Return the IDR keyframe strictly before `timestamp_secs` (with 50 ms step-back tolerance).
pub fn prev_keyframe(timestamp_secs: f64, keyframes: &[f64]) -> f64 {
    if keyframes.is_empty() {
        return 0.0;
    }
    let threshold = timestamp_secs - 0.05;
    for &kf in keyframes.iter().rev() {
        if kf < threshold {
            return kf.max(0.0);
        }
    }
    keyframes[0].max(0.0)
}

/// Return the IDR keyframe strictly after `timestamp_secs` (or `duration` if past the last).
pub fn next_keyframe(timestamp_secs: f64, keyframes: &[f64], duration: f64) -> f64 {
    let threshold = timestamp_secs + 0.05;
    for &kf in keyframes {
        if kf > threshold {
            return kf.min(duration.max(0.0));
        }
    }
    duration.max(0.0)
}

/// Build `enabled_audio_tracks` option from per-track UI mixer controls:
/// - `None` when all tracks are active (preserves every track cleanly)
/// - `Some(ids)` when one or more tracks are muted or set to `0%` volume (empty `Vec` = muted video).
pub fn enabled_audio_track_ids(tracks: &[TrackMixerState]) -> Option<Vec<u8>> {
    if tracks.is_empty() {
        return None;
    }
    let active: Vec<u8> = tracks
        .iter()
        .filter(|t| t.is_active())
        .map(|t| t.info.track_id)
        .collect();
    if active.len() == tracks.len() {
        None
    } else {
        Some(active)
    }
}

/// Generate a non-clobbering sibling `.mp4` path with `suffix` (e.g. `clip_trim.mp4`, `clip_trim-2.mp4`).
pub fn unique_derived_clip_path(input: &Path, suffix: &str) -> PathBuf {
    let parent = input.parent().unwrap_or_else(|| Path::new("."));
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".to_string());

    let first = parent.join(format!("{stem}_{suffix}.mp4"));
    if !first.exists() {
        return first;
    }
    for n in 2..=9999u32 {
        let candidate = parent.join(format!("{stem}_{suffix}-{n}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use cliprs_common::{AudioCodec, AudioTrackKind, ClipMetadata};
    use cliprs_editor::ClipProbe;
    use tempfile::tempdir;

    use super::*;
    use crate::ui::library::ThumbnailState;

    fn make_test_clip(path: PathBuf, duration_secs: f64) -> LibraryClip {
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "test.mp4".to_string());
        let audio_tracks = vec![
            AudioTrackInfo {
                track_id: 1,
                kind: AudioTrackKind::GameSystem,
                codec: AudioCodec::Aac,
                sample_rate: 48_000,
                channels: 2,
                label: AudioTrackKind::GameSystem.label().to_string(),
            },
            AudioTrackInfo {
                track_id: 2,
                kind: AudioTrackKind::Microphone,
                codec: AudioCodec::Aac,
                sample_rate: 48_000,
                channels: 2,
                label: AudioTrackKind::Microphone.label().to_string(),
            },
            AudioTrackInfo {
                track_id: 3,
                kind: AudioTrackKind::VoiceChat,
                codec: AudioCodec::Aac,
                sample_rate: 48_000,
                channels: 2,
                label: AudioTrackKind::VoiceChat.label().to_string(),
            },
        ];

        LibraryClip {
            metadata: ClipMetadata {
                id: "clip-test-1".to_string(),
                path,
                filename,
                created_at_utc: Utc::now(),
                duration_secs,
                width: 1280,
                height: 720,
                size_bytes: 1_677_721,
                game_tag: Some("Valorant".to_string()),
                audio_tracks: audio_tracks.clone(),
                thumbnail_path: None,
            },
            probe: ClipProbe {
                duration_secs,
                width: 1280,
                height: 720,
                fps: 30.0,
                video_codec: VideoCodec::H264,
                keyframe_timestamps_secs: vec![0.0, 2.0, 4.0, 6.0, 8.0, 10.0],
                audio_tracks,
                size_bytes: 1_677_721,
                fast_start: true,
                video_sample_count: (duration_secs * 30.0) as usize,
            },
            cache_key: "test-key".to_string(),
            thumbnail_path: PathBuf::from("thumb.png"),
            thumbnail_state: ThumbnailState::Pending,
        }
    }

    #[test]
    fn clamps_trim_range_within_duration_and_min_span() {
        assert_eq!(clamp_trim_range(-5.0, 40.0, 30.0), (0.0, 30.0));
        assert_eq!(clamp_trim_range(10.0, 20.0, 30.0), (10.0, 20.0));

        // End dragged at or before start keeps minimum span cleanly.
        let (s, e) = clamp_trim_range(10.0, 10.0, 30.0);
        assert!((s - 10.0).abs() < 1e-6);
        assert!((e - (10.0 + MIN_TRIM_SPAN_SECS)).abs() < 1e-6);

        // Near EOF start clamps back so span fits inside duration.
        let (s2, e2) = clamp_trim_range(29.95, 30.0, 30.0);
        assert!((e2 - 30.0).abs() < 1e-6);
        assert!((s2 - (30.0 - MIN_TRIM_SPAN_SECS)).abs() < 1e-6);

        // Zero duration returns (0, 0).
        assert_eq!(clamp_trim_range(1.0, 2.0, 0.0), (0.0, 0.0));
    }

    #[test]
    fn snaps_and_steps_keyframes_accurately() {
        let kfs = [0.0, 2.0, 4.0, 6.0, 8.0];
        assert_eq!(snap_to_keyframe_before(0.0, &kfs), 0.0);
        assert_eq!(snap_to_keyframe_before(1.9, &kfs), 0.0);
        assert_eq!(snap_to_keyframe_before(2.0, &kfs), 2.0);
        assert_eq!(snap_to_keyframe_before(5.5, &kfs), 4.0);
        assert_eq!(snap_to_keyframe_before(12.0, &kfs), 8.0);

        assert_eq!(prev_keyframe(4.0, &kfs), 2.0);
        assert_eq!(prev_keyframe(4.02, &kfs), 2.0);
        assert_eq!(prev_keyframe(0.0, &kfs), 0.0);

        assert_eq!(next_keyframe(2.0, &kfs, 10.0), 4.0);
        assert_eq!(next_keyframe(8.0, &kfs, 10.0), 10.0);
    }

    #[test]
    fn computes_enabled_audio_track_mask_from_mixer_state() {
        let make = |id: u8, kind: AudioTrackKind| {
            TrackMixerState::from_info(AudioTrackInfo {
                track_id: id,
                kind,
                codec: AudioCodec::Aac,
                sample_rate: 48_000,
                channels: 2,
                label: kind.label().to_string(),
            })
        };

        let mut tracks = vec![
            make(1, AudioTrackKind::GameSystem),
            make(2, AudioTrackKind::Microphone),
            make(3, AudioTrackKind::VoiceChat),
        ];
        assert_eq!(enabled_audio_track_ids(&tracks), None);

        tracks[1].muted = true;
        assert_eq!(enabled_audio_track_ids(&tracks), Some(vec![1, 3]));

        tracks[2].volume_pct = 0.0;
        assert_eq!(enabled_audio_track_ids(&tracks), Some(vec![1]));

        tracks[0].muted = true;
        assert_eq!(enabled_audio_track_ids(&tracks), Some(vec![]));
    }

    #[test]
    fn derived_clip_path_avoids_overwriting_existing_exports() {
        let dir = tempdir().expect("tempdir");
        let src = dir.path().join("2026-12-15_22-00-00_Valorant.mp4");
        let first = unique_derived_clip_path(&src, "trim");
        assert_eq!(
            first.file_name().unwrap().to_string_lossy(),
            "2026-12-15_22-00-00_Valorant_trim.mp4"
        );
        std::fs::write(&first, b"stub").expect("write");

        let second = unique_derived_clip_path(&src, "trim");
        assert_eq!(
            second.file_name().unwrap().to_string_lossy(),
            "2026-12-15_22-00-00_Valorant_trim-2.mp4"
        );
    }

    #[test]
    fn loop_selection_wraps_playhead_back_to_trim_in() {
        let mut editor = ClipEditor::new();
        editor.clip = Some(make_test_clip(PathBuf::from("sample.mp4"), 12.0));
        editor.trim_in_secs = 2.0;
        editor.trim_out_secs = 6.0;
        editor.playhead_secs = 5.95;
        editor.is_playing = true;
        editor.loop_selection = true;

        // Advancing past trim_out wraps cleanly back to trim_in + overshoot while staying playing.
        let wrapped = editor.tick_playback(0.10);
        assert!(wrapped);
        assert!(editor.is_playing());
        assert!((editor.playhead_secs - 2.05).abs() < 1e-6);

        // Mid-selection advance does not wrap.
        let wrapped_mid = editor.tick_playback(0.50);
        assert!(!wrapped_mid);
        assert!(editor.is_playing());
        assert!((editor.playhead_secs - 2.55).abs() < 1e-6);

        // Disabling loop stops playback cleanly at trim_out.
        editor.loop_selection = false;
        editor.playhead_secs = 5.95;
        let wrapped_off = editor.tick_playback(0.10);
        assert!(!wrapped_off);
        assert!(!editor.is_playing());
        assert!((editor.playhead_secs - 6.0).abs() < 1e-6);
    }

    #[test]
    fn close_if_path_clears_matching_clip_and_preserves_non_matching() {
        let mut editor = ClipEditor::new();
        let opened = PathBuf::from("/tmp/2026-12-15_22-00-00_Valorant.mp4");
        let other = PathBuf::from("/tmp/2026-12-15_22-05-00_CounterStrike.mp4");

        let clip = make_test_clip(opened.clone(), 12.0);
        editor.tracks = clip
            .probe
            .audio_tracks
            .iter()
            .cloned()
            .map(TrackMixerState::from_info)
            .collect();
        editor.clip = Some(clip);
        editor.trim_in_secs = 2.0;
        editor.trim_out_secs = 9.0;
        editor.playhead_secs = 4.5;
        editor.is_playing = true;
        editor.show_compress_options = true;

        // Non-matching path leaves active editor state untouched.
        editor.close_if_path(&other);
        assert!(editor.has_open_clip());
        assert!(editor.is_playing());
        assert_eq!(editor.tracks.len(), 3);
        assert!((editor.trim_out_secs - 9.0).abs() < 1e-6);

        // Matching path stops playback, drops clip & tracks, and resets trim state cleanly.
        editor.close_if_path(&opened);
        assert!(!editor.has_open_clip());
        assert!(!editor.is_playing());
        assert!(editor.preview_texture.is_none());
        assert!(editor.tracks.is_empty());
        assert_eq!(editor.playhead_secs, 0.0);
        assert_eq!(editor.trim_in_secs, 0.0);
        assert_eq!(editor.trim_out_secs, 0.0);
        assert!(!editor.show_compress_options);
    }

    #[test]
    fn headless_editor_fits_above_the_fold_at_1280x800_and_1024x700() {
        use crate::ui::theme::apply_cliprs_theme;

        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        // 1. Empty state renders cleanly without panicking.
        let mut empty_editor = ClipEditor::new();
        for has_clips in [false, true] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 800.0))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        let _ = empty_editor.show(ui, has_clips, None);
                    });
            });
            out.textures_delta.clear();
            assert!(!out.shapes.is_empty());
        }

        // 2. Loaded 3-track clip fits cleanly above the fold at both 1280×800 and 1024×700
        let mut editor = ClipEditor::new();
        let clip = make_test_clip(PathBuf::from("2026-12-15_22-10-00_Valorant.mp4"), 30.0);
        editor.tracks = clip
            .probe
            .audio_tracks
            .iter()
            .cloned()
            .map(TrackMixerState::from_info)
            .collect();
        editor.trim_out_secs = 30.0;
        editor.clip = Some(clip);

        for (w, h, show_opts, upload_prog) in [
            (940.0, 620.0 - crate::ui::header::HEIGHT, false, None),
            (1280.0, 800.0 - crate::ui::header::HEIGHT, false, None),
            (1080.0, 800.0, true, None),
            (1080.0, 800.0, false, Some(0.48)),
            (824.0, 700.0, false, None),
            (824.0, 700.0, true, None),
            (824.0, 700.0, false, Some(0.48)),
        ] {
            editor.show_compress_options = show_opts;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                ..Default::default()
            };
            let mut used_rect = Rect::NOTHING;
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        let _ = editor.show(ui, true, upload_prog);
                        used_rect = ui.min_rect();
                    });
            });
            out.textures_delta.clear();
            assert!(
                used_rect.bottom() <= h + 2.0,
                "editor overflowed vertically at {w}x{h} (opts={show_opts}, upload={upload_prog:?}): bottom={} > {h}",
                used_rect.bottom()
            );
            assert!(
                used_rect.right() <= w + 2.0,
                "editor overflowed horizontally at {w}x{h} (opts={show_opts}, upload={upload_prog:?}): right={} > {w}",
                used_rect.right()
            );
        }
    }

    #[test]
    fn editor_keyboard_shortcuts_and_rename_update_work_headlessly() {
        use crate::ui::theme::apply_cliprs_theme;

        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        let mut editor = ClipEditor::new();
        let old_path = PathBuf::from("/tmp/2026-12-15_22-10-00_Valorant.mp4");
        let clip = make_test_clip(old_path.clone(), 20.0);
        editor.tracks = clip
            .probe
            .audio_tracks
            .iter()
            .cloned()
            .map(TrackMixerState::from_info)
            .collect();
        editor.trim_out_secs = 20.0;
        editor.playhead_secs = 5.0;
        editor.snap_in_to_keyframe = false;
        editor.clip = Some(clip);

        let run_key = |editor: &mut ClipEditor, key: Key, shift: bool| -> Vec<EditorEvent> {
            let mods = egui::Modifiers {
                shift,
                ..egui::Modifiers::NONE
            };
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 800.0))),
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: mods,
                }],
                ..Default::default()
            };
            let mut emitted = Vec::new();
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        emitted = editor.show(ui, true, None);
                    });
            });
            out.textures_delta.clear();
            emitted
        };

        // ArrowRight steps +0.1s; Shift+ArrowRight steps +1.0s; ArrowLeft steps -0.1s
        let _ = run_key(&mut editor, Key::ArrowRight, false);
        assert!((editor.playhead_secs - 5.1).abs() < 1e-6);
        let _ = run_key(&mut editor, Key::ArrowRight, true);
        assert!((editor.playhead_secs - 6.1).abs() < 1e-6);
        let _ = run_key(&mut editor, Key::ArrowLeft, false);
        assert!((editor.playhead_secs - 6.0).abs() < 1e-6);

        // `I` sets trim_in at playhead (6.0s); step to 12.0s and `O` sets trim_out
        let _ = run_key(&mut editor, Key::I, false);
        assert!((editor.trim_in_secs - 6.0).abs() < 1e-6);
        editor.playhead_secs = 12.0;
        let _ = run_key(&mut editor, Key::O, false);
        assert!((editor.trim_out_secs - 12.0).abs() < 1e-6);

        // `L` toggles loop_selection
        assert!(!editor.loop_selection);
        let _ = run_key(&mut editor, Key::L, false);
        assert!(editor.loop_selection);

        // `Escape` emits GoToLibrary
        let esc_events = run_key(&mut editor, Key::Escape, false);
        assert!(esc_events
            .iter()
            .any(|e| matches!(e, EditorEvent::GoToLibrary)));

        // In-place rename updates open clip path without dropping trim range.
        let new_path = PathBuf::from("/tmp/renamed_clutch.mp4");
        let updated = make_test_clip(new_path.clone(), 20.0);
        editor.update_open_clip_after_rename(&old_path, updated);
        assert_eq!(editor.current_clip_path(), Some(new_path.as_path()));
        assert!((editor.trim_in_secs - 6.0).abs() < 1e-6);
        assert!((editor.trim_out_secs - 12.0).abs() < 1e-6);
    }

    #[test]
    fn clicking_video_viewport_toggles_playback_and_seek_restarts_stream_while_playing() {
        use crate::ui::theme::apply_cliprs_theme;

        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        let mut editor = ClipEditor::new();
        let clip = make_test_clip(PathBuf::from("2026-12-16_12-00-00_Roblox.mp4"), 20.0);
        editor.tracks = clip
            .probe
            .audio_tracks
            .iter()
            .cloned()
            .map(TrackMixerState::from_info)
            .collect();
        editor.trim_out_secs = 20.0;
        editor.clip = Some(clip);

        // Initial render; click center of video viewport region (top ~56px is header bar).
        let click_pos = Pos2::new(540.0, 220.0);
        let run = |editor: &mut ClipEditor, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 800.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        let _ = editor.show(ui, true, None);
                    });
            });
            out.textures_delta.clear();
        };

        run(&mut editor, vec![]);
        assert!(!editor.is_playing());

        // Click video viewport -> starts playback and continuous video stream.
        run(
            &mut editor,
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        run(
            &mut editor,
            vec![egui::Event::PointerButton {
                pos: click_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(editor.is_playing());
        assert!(editor.playback_stream.is_some());

        // Seeking while playing updates playhead, restarts stream cleanly, and remains playing.
        editor.seek_to_timestamp(7.5, &ctx);
        assert!(editor.is_playing());
        assert!((editor.playhead_secs - 7.5).abs() < 1e-6);
        assert!(editor.playback_stream.is_some());

        // Clicking video viewport again pauses playback cleanly.
        run(
            &mut editor,
            vec![egui::Event::PointerButton {
                pos: click_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        run(
            &mut editor,
            vec![egui::Event::PointerButton {
                pos: click_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(!editor.is_playing());
        assert!(editor.playback_stream.is_none());
    }
}
