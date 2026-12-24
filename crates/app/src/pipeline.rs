//! Core live recording pipeline orchestrating capture, video encoding, in-memory GOP ring
//! buffering, and asynchronous MP4 export.
//!
//! Designed for zero disk writes during continuous replay buffering and clean extension by
//! Phase 2 (multi-track WASAPI audio + global hotkeys/tray) and Phase 3 (`egui` UI).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chrono::Local;
use cliprs_audio::{AudioEngineOptions, MultiTrackAudioEngine, SharedMediaClock};
use cliprs_buffer::{
    BufferStats, ClipExporter, ExportReport, PushOutcome, ReplayRingBuffer, StorageEnforcement,
    StorageManager, StorageReservation,
};
use cliprs_capture::{create_capture_context, sanitize_tag_for_filename};
use cliprs_common::{
    AppConfig, AudioCodec, AudioTrackKind, CaptureBackend, CaptureTarget, ClipError,
    EncodedAudioPacket, EncodedVideoPacket, Result, StorageConfig,
};
use cliprs_encoder::create_video_encoder_with_preset;
use crossbeam_channel::{bounded, Receiver};
use parking_lot::Mutex;

/// Snapshot of live runtime metrics from [`RecordingPipeline`].
#[derive(Debug, Clone, Default)]
pub struct PipelineStats {
    pub is_running: bool,
    pub waiting_for_game: bool,
    pub capture_backend: String,
    pub capture_fallback_reason: Option<String>,
    pub encoder_backend: String,
    pub encoder_is_hardware: bool,
    /// User-facing warning when the encoder fell back to a lower tier than requested
    /// (e.g. software AV1 because no hardware AV1 encoder exists on this system).
    pub encoder_fallback_reason: Option<String>,
    pub captured_frames: u64,
    pub encoded_packets: u64,
    pub keyframes_encoded: u64,
    pub audio_packets_encoded: u64,
    pub active_audio_tracks: Vec<AudioTrackKind>,
    pub peak_buffer_bytes: usize,
    pub current_target_name: Option<String>,
    pub last_error: Option<String>,
    pub buffer: BufferStats,
}

#[derive(Debug, Default)]
struct SharedPipelineMetrics {
    capture_backend: String,
    capture_fallback_reason: Option<String>,
    encoder_backend: String,
    encoder_is_hardware: bool,
    encoder_fallback_reason: Option<String>,
    captured_frames: u64,
    encoded_packets: u64,
    keyframes_encoded: u64,
    audio_packets_encoded: u64,
    active_audio_tracks: Vec<AudioTrackKind>,
    peak_buffer_bytes: usize,
    active_game_tag: Option<String>,
    capture_target_name: Option<String>,
    last_error: Option<String>,
}

impl SharedPipelineMetrics {
    fn effective_target_name(&self) -> Option<String> {
        self.active_game_tag
            .clone()
            .or_else(|| self.capture_target_name.clone())
    }
}

/// Handle for an asynchronously dispatched clip save.
///
/// Keeps the storage-cap byte reservation alive until the caller drops the handle (normally
/// after receiving the export result), so a concurrent save cannot pass the same cap check.
#[derive(Debug)]
pub struct ClipSaveHandle {
    path: PathBuf,
    rx: Receiver<Result<ExportReport>>,
    _reservation: Option<StorageReservation>,
}

impl ClipSaveHandle {
    /// Final output path of the pending clip.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// One-shot receiver that yields the [`ExportReport`] when muxing finishes.
    pub fn receiver(&self) -> &Receiver<Result<ExportReport>> {
        &self.rx
    }
}

/// Reusable live replay recording engine shared by CLI, tray/hotkeys, and GUI.
///
/// Runs video capture and encoding on a dedicated `cliprs-pipeline` worker thread alongside
/// [`MultiTrackAudioEngine`] synchronized via a shared [`SharedMediaClock`], feeds compressed
/// video and multi-track audio packets into a strictly in-memory [`ReplayRingBuffer`] (0 B/s
/// disk I/O), and exports snapshots asynchronously on the background `cliprs-muxer` thread
/// inside [`ClipExporter`].
pub struct RecordingPipeline {
    config: AppConfig,
    ring_buffer: Arc<ReplayRingBuffer>,
    exporter: Arc<ClipExporter>,
    running: Arc<AtomicBool>,
    stop_requested: Arc<AtomicBool>,
    keyframe_requested: Arc<AtomicBool>,
    metrics: Arc<Mutex<SharedPipelineMetrics>>,
    filename_counters: Mutex<HashMap<String, u32>>,
    game_in_focus: bool,
    target_game_pid: Option<u32>,
    target_game_hwnd: Option<isize>,
    audio_engine: Arc<Mutex<Option<MultiTrackAudioEngine>>>,
    worker: Option<JoinHandle<()>>,
    /// Clip library storage cap enforcer for saves into `config.output_dir`.
    storage: StorageManager,
}

impl RecordingPipeline {
    /// Construct a new idle recording pipeline from validated configuration.
    ///
    /// Allocates only in-memory ring buffer state and spawns the idle `cliprs-muxer` worker
    /// thread; performs zero disk I/O.
    pub fn new(config: AppConfig) -> Result<Self> {
        config.validate()?;
        let ring_buffer = Arc::new(ReplayRingBuffer::new(config.buffer.clone()));
        // Bound snapshot-pinned export memory to one ring-buffer cap so rapid save presses
        // cannot pin unbounded evicted payload via in-flight export snapshots.
        let exporter = Arc::new(ClipExporter::with_limits(
            cliprs_buffer::DEFAULT_EXPORT_QUEUE_CAPACITY,
            config.buffer.max_memory_bytes(),
        )?);
        let storage = StorageManager::new(config.storage.max_total_bytes(), config.storage.on_cap);

        Ok(Self {
            config,
            ring_buffer,
            exporter,
            running: Arc::new(AtomicBool::new(false)),
            stop_requested: Arc::new(AtomicBool::new(false)),
            keyframe_requested: Arc::new(AtomicBool::new(false)),
            metrics: Arc::new(Mutex::new(SharedPipelineMetrics::default())),
            filename_counters: Mutex::new(HashMap::new()),
            game_in_focus: false,
            target_game_pid: None,
            target_game_hwnd: None,
            audio_engine: Arc::new(Mutex::new(None)),
            worker: None,
            storage,
        })
    }

    fn any_audio_track_enabled(&self) -> bool {
        self.config.audio.game_system.enabled
            || self.config.audio.microphone.enabled
            || self.config.audio.voice_chat.enabled
    }

    pub fn waiting_for_game(&self) -> bool {
        self.config.games_only() && !self.game_in_focus && !self.config.uses_portal()
    }

    pub fn update_game(
        &mut self,
        event: crate::autodetect::AutoDetectEvent,
        paused: bool,
    ) -> Result<()> {
        use crate::autodetect::AutoDetectEvent::*;
        let game = match event {
            GameStarted(win) | GameChanged { current: win, .. } => Some(win),
            GameStopped(_) => None,
        };
        let incoming_pid = game.as_ref().map(|win| win.pid).filter(|pid| *pid != 0);
        let incoming_hwnd = game.as_ref().map(|win| win.hwnd).filter(|hwnd| *hwnd != 0);
        let same_running_game = self.is_running()
            && incoming_pid.is_some()
            && incoming_pid == self.target_game_pid
            && (incoming_hwnd.is_none() || incoming_hwnd == self.target_game_hwnd);
        self.game_in_focus = game.is_some();
        if self.config.games_only() {
            // Freeze the last replay so Save still works after switching to Cliprs.
            if self.waiting_for_game() {
                self.set_target_game_pid(None);
                self.target_game_hwnd = None;
                let result = self.stop();
                let mut metrics = self.metrics.lock();
                if metrics.capture_fallback_reason.is_some() {
                    self.ring_buffer.clear();
                    *metrics = SharedPipelineMetrics::default();
                }
                return result;
            }
            if !same_running_game {
                // A new foreground session must never inherit another game's frames or audio.
                let stopped = self.stop();
                self.ring_buffer.clear();
                *self.metrics.lock() = SharedPipelineMetrics::default();
                stopped?;
            }
        }
        self.set_target_game_pid(incoming_pid);
        self.target_game_hwnd = incoming_hwnd;
        self.set_active_game_tag(game.map(|win| win.game_tag));
        if !paused && !self.is_running() {
            self.start()?;
        }
        Ok(())
    }

    /// Start live capture, video encoding, and enabled multi-track audio capture synchronized
    /// on one [`SharedMediaClock`] into the in-memory ring buffer.
    ///
    /// Clears any stale GOPs left in the ring buffer from a prior session (post-stop saves
    /// remain available until the next `start()` call). Capture and encoder setup runs on the
    /// dedicated `cliprs-pipeline` thread (keeping Windows WinRT/COM/Media Foundation thread
    /// affinity clean) and reports startup success or failure synchronously before returning.
    pub fn start(&mut self) -> Result<()> {
        if self.waiting_for_game() {
            return Ok(());
        }
        if self.worker.is_some() {
            if self.is_running() {
                return Err(ClipError::Capture(
                    "recording pipeline is already running".to_string(),
                ));
            }
            // Worker already exited (e.g., locked game window closed); reap it before restarting.
            if let Some(exited) = self.worker.take() {
                let _ = exited.join();
            }
        }
        if let Some(mut old_audio) = self.audio_engine.lock().take() {
            let _ = old_audio.stop();
        }

        self.ring_buffer.clear();
        self.stop_requested.store(false, Ordering::SeqCst);
        self.keyframe_requested.store(true, Ordering::SeqCst);
        {
            let mut m = self.metrics.lock();
            let saved_game_tag = m.active_game_tag.take();
            *m = SharedPipelineMetrics {
                active_game_tag: saved_game_tag,
                ..SharedPipelineMetrics::default()
            };
        }

        let shared_clock = SharedMediaClock::now();
        let (init_tx, init_rx) = bounded::<Result<()>>(1);
        let mut config = self.config.clone();
        if config.uses_portal() {
            config.capture.target = if config.clip_everything {
                CaptureTarget::PrimaryMonitor
            } else {
                CaptureTarget::AutoGame
            };
        }
        #[cfg(target_os = "windows")]
        if config.games_only() && config.capture.target == CaptureTarget::AutoGame {
            if let Some(hwnd) = self.target_game_hwnd {
                config.capture.target = CaptureTarget::WindowHwnd(hwnd);
            }
        }
        // Encode once at the storage rate. Saving only muxes the existing packets.
        // Auto-compress (when enabled) applies its effective bitrate here, plus codec /
        // resolution / fps overrides in Advanced mode.
        self.config.apply_auto_compress_to(&mut config);
        let ring_buffer = Arc::clone(&self.ring_buffer);
        let running = Arc::clone(&self.running);
        let stop_requested = Arc::clone(&self.stop_requested);
        let keyframe_requested = Arc::clone(&self.keyframe_requested);
        let metrics = Arc::clone(&self.metrics);
        let audio_engine = Arc::clone(&self.audio_engine);
        let video_clock = shared_clock.clone();

        let handle = thread::Builder::new()
            .name("cliprs-pipeline".to_string())
            .spawn(move || {
                run_pipeline_worker(
                    config,
                    video_clock,
                    ring_buffer,
                    running,
                    stop_requested,
                    keyframe_requested,
                    metrics,
                    audio_engine,
                    init_tx,
                );
            })
            .map_err(|err| {
                ClipError::Capture(format!("failed to spawn cliprs-pipeline thread: {err}"))
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => {
                self.worker = Some(handle);
            }
            Ok(Err(err)) => {
                let _ = handle.join();
                return Err(err);
            }
            Err(_) => {
                let _ = handle.join();
                return Err(ClipError::Capture(
                    "cliprs-pipeline thread exited unexpectedly during startup".to_string(),
                ));
            }
        }

        // A failed display capture must never pair a placeholder video with a live microphone.
        if !self.config.uses_portal()
            && self.any_audio_track_enabled()
            && self.metrics.lock().capture_fallback_reason.is_none()
        {
            start_audio(
                &self.config,
                self.target_game_pid,
                &shared_clock,
                &self.ring_buffer,
                &self.metrics,
                &self.running,
                &self.audio_engine,
            );
        }

        Ok(())
    }

    /// Stop live capture and audio engines, flush buffered encoder packets into the ring
    /// buffer, and join all worker threads cleanly.
    pub fn stop(&mut self) -> Result<()> {
        // Signal video worker first so video and audio engines flush/join concurrently.
        self.stop_requested.store(true, Ordering::SeqCst);
        if let Some(mut audio) = self.audio_engine.lock().take() {
            if let Err(err) = audio.stop() {
                tracing::warn!(error = %err, "error stopping multi-track audio engine");
            }
        }
        if let Some(handle) = self.worker.take() {
            handle.join().map_err(|_| {
                ClipError::Capture("cliprs-pipeline worker thread panicked".to_string())
            })?;
        }
        self.running.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Returns `true` while the capture/encode worker thread is actively running.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Return the active [`AppConfig`].
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// Clone a shared handle to the underlying [`ReplayRingBuffer`] so independent audio
    /// encoder threads (Phase 2) can ingest synchronized [`EncodedAudioPacket`]s directly.
    pub fn ring_buffer(&self) -> Arc<ReplayRingBuffer> {
        Arc::clone(&self.ring_buffer)
    }

    /// Push an encoded audio packet directly into the shared replay ring buffer.
    pub fn push_audio_packet(&self, packet: EncodedAudioPacket) -> PushOutcome {
        let outcome = self.ring_buffer.push_audio(packet);
        let retained = self.ring_buffer.stats().retained_bytes;
        let mut m = self.metrics.lock();
        m.audio_packets_encoded = m.audio_packets_encoded.saturating_add(1);
        if retained > m.peak_buffer_bytes {
            m.peak_buffer_bytes = retained;
        }
        outcome
    }

    /// Live-toggle mute for an audio track without restarting capture.
    pub fn set_track_muted(&mut self, kind: AudioTrackKind, muted: bool) {
        match kind {
            AudioTrackKind::GameSystem => self.config.audio.game_system.muted = muted,
            AudioTrackKind::Microphone => self.config.audio.microphone.muted = muted,
            AudioTrackKind::VoiceChat => self.config.audio.voice_chat.muted = muted,
        }
        if let Some(ref audio) = *self.audio_engine.lock() {
            audio.set_track_muted(kind, muted);
        }
    }

    /// Live-update gain in dB (clamped to `-60.0..=24.0`) for an audio track.
    pub fn set_track_gain(&mut self, kind: AudioTrackKind, gain_db: f32) {
        if !gain_db.is_finite() {
            return;
        }
        let clamped = gain_db.clamp(-60.0, 24.0);
        match kind {
            AudioTrackKind::GameSystem => self.config.audio.game_system.gain_db = clamped,
            AudioTrackKind::Microphone => self.config.audio.microphone.gain_db = clamped,
            AudioTrackKind::VoiceChat => self.config.audio.voice_chat.gain_db = clamped,
        }
        if let Some(ref audio) = *self.audio_engine.lock() {
            audio.set_track_gain_db(kind, clamped);
        }
    }

    /// Live-toggle pure-Rust RNNoise noise suppression on the microphone track.
    pub fn set_mic_rnnoise(&mut self, enabled: bool) {
        self.config.audio.microphone.noise_suppression = enabled;
        if let Some(ref audio) = *self.audio_engine.lock() {
            audio.set_track_noise_suppression(AudioTrackKind::Microphone, enabled);
        }
    }

    /// Set the active game PID used on Windows when `config.audio.game_only_loopback == true`.
    pub fn set_target_game_pid(&mut self, pid: Option<u32>) {
        self.target_game_pid = pid;
    }

    /// Request an IDR keyframe from the active video encoder on the next captured frame.
    pub fn request_keyframe(&self) {
        self.keyframe_requested.store(true, Ordering::SeqCst);
    }

    /// Update the active game/application tag used for clip filenames and metadata.
    pub fn set_active_game_tag(&self, tag: Option<String>) {
        self.metrics.lock().active_game_tag = tag;
    }

    /// Update the configured [`CaptureTarget`] without immediately starting or stopping capture.
    pub fn set_capture_target(&mut self, target: CaptureTarget) {
        self.config.capture.target = target;
    }

    /// Switch the active [`CaptureTarget`], cleanly restarting capture when currently running
    /// so Windows WGC re-attaches immediately to the new window or monitor.
    pub fn switch_capture_target(&mut self, target: CaptureTarget) -> Result<()> {
        let was_running = self.is_running();
        if self.config.capture.target == target && was_running {
            return Ok(());
        }
        self.config.capture.target = target;
        if self.worker.is_some() {
            self.stop()?;
        }
        if was_running {
            self.start()?;
        }
        Ok(())
    }

    /// Snapshot live pipeline and ring buffer metrics without blocking capture.
    pub fn stats(&self) -> PipelineStats {
        let buffer = self.ring_buffer.stats();
        let m = self.metrics.lock();
        PipelineStats {
            waiting_for_game: self.waiting_for_game(),
            is_running: self.running.load(Ordering::Acquire),
            capture_backend: m.capture_backend.clone(),
            capture_fallback_reason: m.capture_fallback_reason.clone(),
            encoder_backend: m.encoder_backend.clone(),
            encoder_is_hardware: m.encoder_is_hardware,
            encoder_fallback_reason: m.encoder_fallback_reason.clone(),
            captured_frames: m.captured_frames,
            encoded_packets: m.encoded_packets,
            keyframes_encoded: m.keyframes_encoded,
            audio_packets_encoded: m.audio_packets_encoded,
            active_audio_tracks: m.active_audio_tracks.clone(),
            peak_buffer_bytes: m.peak_buffer_bytes.max(buffer.retained_bytes),
            current_target_name: m.effective_target_name(),
            last_error: m.last_error.clone(),
            buffer,
        }
    }

    /// Take a non-blocking keyframe-aligned snapshot from the in-memory ring buffer and
    /// dispatch it asynchronously to the `cliprs-muxer` thread for `.mp4` export.
    ///
    /// Pass `duration_secs: None` to save the configured `config.buffer.duration_secs` window.
    /// This low-level API writes exactly `output_path` and does **not** enforce the clip storage
    /// cap; use [`RecordingPipeline::save_clip_to_output_dir`] for managed replay saves.
    pub fn save_clip_async(
        &self,
        output_path: PathBuf,
        duration_secs: Option<u32>,
    ) -> Result<Receiver<Result<ExportReport>>> {
        self.ensure_save_available()?;
        let game_tag = self.metrics.lock().effective_target_name();
        let snapshot = self
            .ring_buffer
            .snapshot_with_tag(duration_secs, game_tag)?;
        self.exporter.export_async(snapshot, output_path)
    }

    /// Reject saves that have no usable replay data (capture fallback or no game focused yet).
    ///
    /// Checked before the storage cap so a doomed save never discards existing clips.
    fn ensure_save_available(&self) -> Result<()> {
        let metrics = self.metrics.lock();
        if let Some(reason) = &metrics.capture_fallback_reason {
            return Err(ClipError::Capture(reason.clone()));
        }
        if self.waiting_for_game() && self.ring_buffer.stats().retained_bytes == 0 {
            return Err(ClipError::Capture(
                "Waiting for a game. To record the desktop, select Clip everything in General."
                    .into(),
            ));
        }
        Ok(())
    }

    /// Save the last `duration_secs` (or configured default window) to an auto-named `.mp4`
    /// file inside `config.output_dir`.
    ///
    /// Enforces the configured clip-storage cap ([`StorageConfig`]) before dispatching the
    /// export: depending on `storage.on_cap` this either allows the save, discards the oldest
    /// clips to make room, or fails with [`ClipError::StorageCapReached`] so the caller can
    /// prompt the user (ask policy) or surface a blocked save (block policy).
    ///
    /// The returned handle holds a byte reservation until it is dropped, preventing a
    /// concurrent save from passing the same cap check.
    pub fn save_clip_to_output_dir(&self, duration_secs: Option<u32>) -> Result<ClipSaveHandle> {
        self.ensure_save_available()?;
        let game_tag = self.metrics.lock().effective_target_name();
        // Snapshot before enforcing the cap so a failed snapshot never discards existing clips.
        let snapshot = self
            .ring_buffer
            .snapshot_with_tag(duration_secs, game_tag.clone())?;
        let output_path = self.generate_clip_path(game_tag.as_deref());
        let reservation = self.enforce_storage_cap(duration_secs, Some(&output_path))?;
        let rx = self.exporter.export_async(snapshot, output_path.clone())?;
        Ok(ClipSaveHandle {
            path: output_path,
            rx,
            _reservation: reservation,
        })
    }

    /// Estimated byte size of a clip save of `duration_secs` (default: configured window),
    /// derived from the effective video + audio bitrates.
    ///
    /// Uses [`AppConfig::video_bitrate_kbps`], so auto-compress target size / advanced bitrate
    /// overrides are reflected in the estimate used for the storage cap.
    pub fn estimated_save_bytes(&self, duration_secs: Option<u32>) -> u64 {
        let secs = duration_secs.unwrap_or(self.config.buffer.duration_secs);
        let total_kbps = self
            .config
            .video_bitrate_kbps()
            .saturating_add(self.config.active_audio_bitrate_kbps());
        // kbps * secs = kilobits; / 8 = kilobytes; * 1000 = bytes.
        (u64::from(total_kbps) * u64::from(secs) * 1000) / 8
    }

    /// Enforce the configured clip-storage cap for a save into the output directory.
    fn enforce_storage_cap(
        &self,
        duration_secs: Option<u32>,
        output_path: Option<&std::path::Path>,
    ) -> Result<Option<StorageReservation>> {
        let incoming = self.estimated_save_bytes(duration_secs);
        let decision = self.storage.enforce_before_save_for_path(
            &self.config.output_dir,
            incoming,
            output_path,
        );
        match decision.enforcement {
            StorageEnforcement::Allowed => Ok(decision.reservation),
            StorageEnforcement::DiscardedOldest {
                deleted,
                freed_bytes,
            } => {
                tracing::info!(
                    discarded = deleted.len(),
                    freed_bytes,
                    "storage cap reached; discarded oldest clips before save"
                );
                Ok(decision.reservation)
            }
            StorageEnforcement::CapReached {
                usage_bytes,
                cap_bytes,
            } => {
                tracing::warn!(
                    usage_bytes,
                    cap_bytes,
                    incoming_bytes = incoming,
                    "clip save blocked by storage cap"
                );
                Err(ClipError::StorageCapReached {
                    usage_bytes,
                    cap_bytes,
                })
            }
        }
    }

    /// Apply updated storage cap settings to the live manager without restarting capture.
    ///
    /// A changed cap/policy clears any session-scoped temporary override so the new limit takes
    /// effect immediately. Returns `true` when the configuration changed.
    pub fn apply_storage_config(&self, storage: &StorageConfig) -> bool {
        let changed = self
            .storage
            .apply_config(storage.max_total_bytes(), storage.on_cap);
        if changed {
            tracing::info!(
                cap_gb = storage.max_total_gb,
                policy = ?storage.on_cap,
                "applied updated clip storage cap settings"
            );
        }
        changed
    }

    /// Current `(usage_bytes, cap_bytes)` of the clip library in the output directory.
    pub fn storage_usage(&self) -> (u64, u64) {
        (
            self.storage.measure_usage(&self.config.output_dir),
            self.storage.cap_bytes(),
        )
    }

    /// Grant a session-scoped temporary override of the storage cap (the user chose
    /// "override the limit" at the ask-on-cap prompt). Not persisted across restarts.
    pub fn grant_storage_override(&self) {
        self.storage.grant_temporary_override();
        tracing::info!("storage cap temporarily overridden for this session");
    }

    /// Delete oldest clips until a save of `incoming_bytes` fits within the cap, returning
    /// the deleted paths. Used when the user chooses "discard oldest clips" at the prompt.
    pub fn discard_oldest_for_storage_cap(&self, incoming_bytes: u64) -> Vec<PathBuf> {
        self.storage
            .discard_oldest_to_fit(&self.config.output_dir, incoming_bytes)
            .0
    }

    /// Build a unique, timestamped clip output path inside `config.output_dir`.
    ///
    /// Prevents same-second rapid-save collisions (both in-memory for concurrent async exports
    /// and against existing `.mp4` / in-flight `.mp4.part` files on disk) by appending `-2`,
    /// `-3`, ... whenever needed.
    pub fn generate_clip_path(&self, game_tag: Option<&str>) -> PathBuf {
        let stamp = Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
        self.generate_clip_path_with_stamp(&stamp, game_tag)
    }

    fn generate_clip_path_with_stamp(&self, stamp: &str, game_tag: Option<&str>) -> PathBuf {
        let sanitized = game_tag
            .map(sanitize_tag_for_filename)
            .filter(|s| !s.is_empty());

        let base_stem = match sanitized {
            Some(tag) => format!("{stamp}_{tag}"),
            None => format!("{stamp}_cliprs"),
        };

        let mut counters = self.filename_counters.lock();
        // Bound map memory in long-running sessions by pruning older timestamp keys once
        // the map grows beyond a handful of recent stems.
        if counters.len() > 64 {
            counters.retain(|k, _| k.starts_with(stamp));
        }

        let ext = self.config.encoder.codec.container_ext();
        let mut seq = counters.get(&base_stem).copied().unwrap_or(0);
        loop {
            seq = seq.saturating_add(1);
            let filename = if seq == 1 {
                format!("{base_stem}.{ext}")
            } else {
                format!("{base_stem}-{seq}.{ext}")
            };
            let candidate = self.config.output_dir.join(&filename);
            let part_candidate = self.config.output_dir.join(format!("{filename}.part"));
            if !candidate.exists() && !part_candidate.exists() {
                counters.insert(base_stem, seq);
                return candidate;
            }
        }
    }
}

impl Drop for RecordingPipeline {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn start_audio(
    config: &AppConfig,
    target_game_pid: Option<u32>,
    shared_clock: &SharedMediaClock,
    ring_buffer: &Arc<ReplayRingBuffer>,
    metrics: &Arc<Mutex<SharedPipelineMetrics>>,
    running: &AtomicBool,
    audio_engine: &Mutex<Option<MultiTrackAudioEngine>>,
) {
    let mut audio_config = config.audio.clone();
    if config.encoder.codec.is_webm() && audio_config.codec != AudioCodec::Opus {
        tracing::info!(
            video_codec = %config.encoder.codec,
            "switching effective audio codec to Opus for WebM export"
        );
        audio_config.codec = AudioCodec::Opus;
    }
    let mut audio_opts = AudioEngineOptions::new(audio_config, shared_clock.clone());
    audio_opts.target_game_pid = target_game_pid;
    audio_opts.force_synthetic = config.capture.target == CaptureTarget::TestPattern;

    let audio_ring = Arc::clone(ring_buffer);
    let audio_metrics = Arc::clone(metrics);
    let callback = Arc::new(move |packet: EncodedAudioPacket| {
        audio_ring.push_audio(packet);
        let retained = audio_ring.stats().retained_bytes;
        let mut m = audio_metrics.lock();
        m.audio_packets_encoded = m.audio_packets_encoded.saturating_add(1);
        if retained > m.peak_buffer_bytes {
            m.peak_buffer_bytes = retained;
        }
    });

    match MultiTrackAudioEngine::start_with_options(audio_opts, Some(callback)) {
        Ok(mut engine) => {
            if !running.load(Ordering::SeqCst) {
                // Video worker already exited during audio startup; do not orphan audio.
                let _ = engine.stop();
            } else {
                let tracks = engine.active_tracks();
                metrics.lock().active_audio_tracks = tracks;
                *audio_engine.lock() = Some(engine);
                // Re-check with SeqCst after publishing so a concurrent worker exit cannot miss it.
                if !running.load(Ordering::SeqCst) {
                    if let Some(mut late) = audio_engine.lock().take() {
                        let _ = late.stop();
                    }
                }
            }
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "multi-track audio engine failed to start; continuing video-only recording"
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_pipeline_worker(
    config: AppConfig,
    shared_clock: SharedMediaClock,
    ring_buffer: Arc<ReplayRingBuffer>,
    running: Arc<AtomicBool>,
    stop_requested: Arc<AtomicBool>,
    keyframe_requested: Arc<AtomicBool>,
    metrics: Arc<Mutex<SharedPipelineMetrics>>,
    audio_engine: Arc<Mutex<Option<MultiTrackAudioEngine>>>,
    init_tx: crossbeam_channel::Sender<Result<()>>,
) {
    let mut capture_ctx = match create_capture_context(&config.capture) {
        Ok(ctx) => ctx,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    #[cfg(target_os = "windows")]
    let shared_device = capture_ctx.d3d11_device();
    #[cfg(not(target_os = "windows"))]
    let shared_device = None;

    let mut encoder = match create_video_encoder_with_preset(
        &config.encoder,
        config.capture.resolution,
        shared_device,
    ) {
        Ok(enc) => enc,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    if let Err(err) = capture_ctx.start(&config.capture) {
        let _ = init_tx.send(Err(err));
        return;
    }

    {
        let mut m = metrics.lock();
        m.capture_backend = capture_ctx.name().to_string();
        m.capture_fallback_reason = capture_ctx.fallback_reason().map(str::to_owned);
        m.encoder_backend = encoder.name().to_string();
        m.encoder_is_hardware = encoder.is_hardware();
        m.capture_target_name = capture_ctx.current_target_name();
    }

    running.store(true, Ordering::Release);
    let _ = init_tx.send(Ok(()));

    tracing::info!(
        capture = capture_ctx.name(),
        encoder = encoder.name(),
        fps = config.capture.fps,
        bitrate_kbps = config.encoder.bitrate_kbps,
        window_secs = config.buffer.duration_secs,
        "cliprs recording pipeline started"
    );

    let poll_timeout = Duration::from_millis(50);
    let mut encoder_initialized = false;
    let mut video_clock_offset_us: Option<i64> = None;

    while !stop_requested.load(Ordering::Acquire) {
        let mut frame = match capture_ctx.next_frame(poll_timeout) {
            Ok(Some(frame)) => frame,
            Ok(None) => continue,
            Err(err) => {
                tracing::error!(error = %err, "capture backend returned error; stopping pipeline");
                metrics.lock().last_error = Some(err.to_string());
                break;
            }
        };

        // Anchor the video backend's capture clock onto the shared A/V monotonic timeline on
        // the first frame while preserving the capture source's exact frame-to-frame cadence.
        let offset = *video_clock_offset_us
            .get_or_insert_with(|| shared_clock.now_us().saturating_sub(frame.timestamp_us));
        frame.timestamp_us = frame.timestamp_us.saturating_add(offset).max(0);

        if !encoder_initialized {
            if let Err(err) = encoder.init(
                frame.width,
                frame.height,
                config.capture.fps,
                &config.encoder,
            ) {
                tracing::error!(
                    error = %err,
                    width = frame.width,
                    height = frame.height,
                    "failed to initialize video encoder; stopping pipeline"
                );
                metrics.lock().last_error = Some(err.to_string());
                break;
            }
            // Portal denial or cancellation must never activate a microphone.
            if config.uses_portal()
                && !stop_requested.load(Ordering::Acquire)
                && (config.audio.game_system.enabled || config.audio.microphone.enabled)
            {
                start_audio(
                    &config,
                    None,
                    &shared_clock,
                    &ring_buffer,
                    &metrics,
                    &running,
                    &audio_engine,
                );
            }
            encoder_initialized = true;
            let mut m = metrics.lock();
            m.encoder_backend = encoder.name().to_string();
            m.encoder_is_hardware = encoder.is_hardware();
            m.encoder_fallback_reason = encoder.fallback_notice().map(str::to_owned);
            tracing::info!(
                encoder = encoder.name(),
                hardware = encoder.is_hardware(),
                width = frame.width,
                height = frame.height,
                fps = config.capture.fps,
                "video encoder initialized"
            );
        }

        if keyframe_requested.swap(false, Ordering::AcqRel) {
            if let Err(err) = encoder.request_keyframe() {
                tracing::warn!(error = %err, "failed to request forced keyframe");
            }
        }

        let target_name = capture_ctx.current_target_name();
        {
            let mut m = metrics.lock();
            m.captured_frames = m.captured_frames.saturating_add(1);
            if target_name.is_some() {
                m.capture_target_name = target_name;
            }
        }

        match encoder.encode(&frame) {
            Ok(packets) => {
                ingest_video_packets(&ring_buffer, &metrics, packets);
            }
            Err(err) => {
                tracing::error!(error = %err, "video encoder returned error; stopping pipeline");
                metrics.lock().last_error = Some(err.to_string());
                break;
            }
        }
    }

    if encoder_initialized {
        match encoder.flush() {
            Ok(packets) => ingest_video_packets(&ring_buffer, &metrics, packets),
            Err(err) => {
                tracing::warn!(error = %err, "error flushing video encoder on shutdown");
            }
        }
    }

    if let Err(err) = capture_ctx.stop() {
        tracing::warn!(error = %err, "error stopping capture backend");
    }

    running.store(false, Ordering::SeqCst);
    // Stop any attached multi-track audio engine when the video worker exits unexpectedly
    // so audio threads never keep running orphaned in the background.
    if let Some(mut audio) = audio_engine.lock().take() {
        if let Err(err) = audio.stop() {
            tracing::warn!(error = %err, "error stopping audio engine on video worker exit");
        }
    }
    tracing::info!("cliprs recording pipeline stopped");
}

fn ingest_video_packets(
    ring_buffer: &ReplayRingBuffer,
    metrics: &Mutex<SharedPipelineMetrics>,
    packets: Vec<EncodedVideoPacket>,
) {
    if packets.is_empty() {
        return;
    }

    let mut packet_count = 0u64;
    let mut keyframe_count = 0u64;

    for packet in packets {
        if packet.is_keyframe {
            keyframe_count = keyframe_count.saturating_add(1);
        }
        ring_buffer.push_video(packet);
        packet_count = packet_count.saturating_add(1);
    }

    let retained_bytes = ring_buffer.stats().retained_bytes;
    let mut m = metrics.lock();
    m.encoded_packets = m.encoded_packets.saturating_add(packet_count);
    m.keyframes_encoded = m.keyframes_encoded.saturating_add(keyframe_count);
    if retained_bytes > m.peak_buffer_bytes {
        m.peak_buffer_bytes = retained_bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cliprs_common::{CaptureTarget, ResolutionPreset, StorageCapPolicy, VideoCodec};
    use tempfile::tempdir;

    #[test]
    fn game_mode_blocks_start_and_recovery_while_idle_and_respects_pause() {
        use crate::autodetect::AutoDetectEvent::*;
        let mut pipeline = RecordingPipeline::new(AppConfig::default()).unwrap();
        let game = cliprs_capture::CapturedWindowInfo {
            hwnd: 0,
            pid: 123,
            title: "Sample".into(),
            class_name: String::new(),
            process_name: "Sample".into(),
            game_tag: "Sample".into(),
            rect: Default::default(),
            is_fullscreen: false,
            is_borderless: false,
            is_allowlisted: true,
        };
        pipeline.start().unwrap();
        assert!(pipeline.stats().waiting_for_game);
        assert!(pipeline.worker.is_none());
        assert!(pipeline.save_clip_to_output_dir(None).is_err());
        pipeline
            .update_game(GameStarted(game.clone()), true)
            .unwrap();
        assert!(!pipeline.waiting_for_game());
        assert!(pipeline.worker.is_none());
        pipeline.update_game(GameStopped(game), false).unwrap();
        pipeline.start().unwrap();
        assert!(pipeline.waiting_for_game());
        assert!(pipeline.worker.is_none());
        assert!(pipeline.audio_engine.lock().is_none());
        let always = RecordingPipeline::new(AppConfig {
            clip_everything: true,
            ..Default::default()
        })
        .unwrap();
        assert!(!always.waiting_for_game());
    }

    #[test]
    fn automatic_fallback_cannot_be_exported() {
        let pipeline = RecordingPipeline::new(AppConfig::default()).unwrap();
        pipeline.metrics.lock().capture_fallback_reason = Some("No screen access".into());
        assert!(
            matches!(pipeline.save_clip_to_output_dir(None),Err(ClipError::Capture(reason)) if reason=="No screen access")
        );
    }

    #[test]
    fn generate_clip_path_sanitizes_game_tag() {
        let cfg = AppConfig {
            output_dir: PathBuf::from("/tmp/cliprs-unit-test"),
            ..AppConfig::default()
        };
        let pipeline = RecordingPipeline::new(cfg).expect("create pipeline");

        let tagged = pipeline.generate_clip_path(Some("Counter-Strike 2: Match/Demo"));
        let name = tagged
            .file_name()
            .expect("filename")
            .to_string_lossy()
            .into_owned();
        assert!(name.ends_with(".mp4"));
        assert!(!name.contains('/'));
        assert!(!name.contains(':'));
        assert!(name.contains("Counter-Strike"));

        let untagged = pipeline.generate_clip_path(None);
        let fallback_name = untagged
            .file_name()
            .expect("filename")
            .to_string_lossy()
            .into_owned();
        assert!(fallback_name.ends_with("_cliprs.mp4"));
    }

    #[test]
    fn generate_clip_path_disambiguates_same_second_and_existing_files() {
        let dir = tempdir().expect("create tempdir");
        let cfg = AppConfig {
            output_dir: dir.path().to_path_buf(),
            ..AppConfig::default()
        };
        let pipeline = RecordingPipeline::new(cfg).expect("create pipeline");

        // Pre-create an existing .mp4 and an in-flight .mp4.part for -2 on disk.
        std::fs::write(dir.path().join("2026-12-15_22-00-00_Valorant.mp4"), b"old")
            .expect("write existing mp4");
        std::fs::write(
            dir.path().join("2026-12-15_22-00-00_Valorant-2.mp4.part"),
            b"part",
        )
        .expect("write existing part");

        let p1 = pipeline.generate_clip_path_with_stamp("2026-12-15_22-00-00", Some("Valorant"));
        let p2 = pipeline.generate_clip_path_with_stamp("2026-12-15_22-00-00", Some("Valorant"));
        let p3 = pipeline.generate_clip_path_with_stamp("2026-12-15_22-00-00", Some("Valorant"));

        assert_eq!(
            p1.file_name().unwrap().to_string_lossy(),
            "2026-12-15_22-00-00_Valorant-3.mp4"
        );
        assert_eq!(
            p2.file_name().unwrap().to_string_lossy(),
            "2026-12-15_22-00-00_Valorant-4.mp4"
        );
        assert_eq!(
            p3.file_name().unwrap().to_string_lossy(),
            "2026-12-15_22-00-00_Valorant-5.mp4"
        );
    }

    #[test]
    fn storage_cap_rejects_save_when_library_already_exceeds_limit() {
        let dir = tempdir().expect("create tempdir");
        let big_clip = dir.path().join("old.mp4");
        let file = std::fs::File::create(&big_clip).expect("create fake clip");
        // Sparse-length file: metadata size exceeds the 1 GB cap without writing 1.2 GB.
        file.set_len(1_200_000_000).expect("extend fake clip");
        drop(file);

        let cfg = AppConfig {
            output_dir: dir.path().to_path_buf(),
            storage: StorageConfig {
                max_total_gb: 1,
                on_cap: StorageCapPolicy::Block,
            },
            ..AppConfig::default()
        };
        let pipeline = RecordingPipeline::new(cfg).expect("create pipeline");

        match pipeline.enforce_storage_cap(Some(5), None) {
            Err(ClipError::StorageCapReached {
                usage_bytes,
                cap_bytes,
            }) => {
                assert_eq!(usage_bytes, 1_200_000_000);
                assert_eq!(cap_bytes, 1024 * 1024 * 1024);
            }
            other => panic!("expected StorageCapReached, got {other:?}"),
        }
        assert!(big_clip.exists(), "blocked saves must not discard clips");
        assert_eq!(
            pipeline.storage_usage(),
            (1_200_000_000, 1024 * 1024 * 1024)
        );
    }

    #[test]
    fn applying_storage_config_rearms_cap_and_clears_session_override() {
        let pipeline = RecordingPipeline::new(AppConfig::default()).expect("create pipeline");
        pipeline.grant_storage_override();
        assert!(pipeline.storage.override_active());

        let updated = StorageConfig {
            max_total_gb: 25,
            on_cap: StorageCapPolicy::DiscardOldest,
        };
        assert!(pipeline.apply_storage_config(&updated));
        assert_eq!(pipeline.storage.cap_bytes(), 25 * 1024 * 1024 * 1024);
        assert_eq!(pipeline.storage.policy(), StorageCapPolicy::DiscardOldest);
        assert!(
            !pipeline.storage.override_active(),
            "changing storage settings must clear a temporary session override"
        );
        assert!(!pipeline.apply_storage_config(&updated));
    }

    #[test]
    fn estimated_save_bytes_uses_auto_compress_target_size() {
        let mut cfg = AppConfig::default();
        cfg.buffer.duration_secs = 30;
        cfg.auto_compress = true;
        cfg.auto_compress_options.mode = cliprs_common::AutoCompressMode::Basic;
        cfg.auto_compress_options.target_size_mb = 25.0;
        let expected_kbps = cfg
            .video_bitrate_kbps()
            .saturating_add(cfg.active_audio_bitrate_kbps());
        let expected_bytes = u64::from(expected_kbps) * 30 * 1000 / 8;

        let pipeline = RecordingPipeline::new(cfg).expect("create pipeline");
        assert_eq!(pipeline.estimated_save_bytes(None), expected_bytes);
        assert!(
            expected_bytes < 25 * 1024 * 1024,
            "basic auto-compress target must cap the estimated clip bytes"
        );
    }

    #[test]
    fn pipeline_restart_clears_stale_ring_buffer_gops() {
        let dir = tempdir().expect("create tempdir");
        let post_stop_path = dir.path().join("post_stop.mp4");

        let mut cfg = AppConfig::default();
        cfg.capture.target = CaptureTarget::TestPattern;
        cfg.capture.fps = 30;
        cfg.capture.resolution = ResolutionPreset::Custom {
            width: 320,
            height: 180,
        };
        cfg.encoder.codec = VideoCodec::H264;
        cfg.encoder.bitrate_kbps = 2_000;
        cfg.encoder.keyframe_interval_secs = 1;
        cfg.buffer.duration_secs = 5;
        cfg.buffer.max_memory_mb = 32;
        cfg.output_dir = dir.path().to_path_buf();

        let mut pipeline = RecordingPipeline::new(cfg).expect("new pipeline");

        // Session 1: buffer briefly and stop; confirm post-stop save still works.
        pipeline.start().expect("start session 1");
        thread::sleep(Duration::from_millis(1200));
        pipeline.stop().expect("stop session 1");
        assert!(pipeline.stats().buffer.gop_count >= 1);

        let rx = pipeline
            .save_clip_async(post_stop_path.clone(), Some(5))
            .expect("post-stop save should still succeed");
        let report = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("receive post-stop report")
            .expect("post-stop export ok");
        assert!(post_stop_path.is_file());
        assert!(report.mux_stats.video_samples > 0);

        // Session 2: restart clears stale GOPs so timestamps begin cleanly with zero clamping.
        pipeline.start().expect("start session 2");
        thread::sleep(Duration::from_millis(1200));
        pipeline.stop().expect("stop session 2");

        let s2 = pipeline.stats();
        assert!(s2.buffer.gop_count >= 1);
        assert_eq!(
            s2.buffer.non_monotonic_video_packets, 0,
            "restarted session must not splice onto stale GOPs from session 1"
        );
        assert!(s2.last_error.is_none());
    }

    #[test]
    fn pipeline_start_recovers_after_unexpected_worker_exit() {
        let dir = tempdir().expect("create tempdir");
        let mut cfg = AppConfig::default();
        cfg.capture.target = CaptureTarget::TestPattern;
        cfg.capture.fps = 30;
        cfg.capture.resolution = ResolutionPreset::Custom {
            width: 320,
            height: 180,
        };
        cfg.buffer.duration_secs = 5;
        cfg.output_dir = dir.path().to_path_buf();

        let mut pipeline = RecordingPipeline::new(cfg).expect("new pipeline");

        // Simulate a capture worker that exited on its own (e.g., locked game HWND closed)
        // leaving `worker = Some(finished_handle)` while `running == false`.
        pipeline.running.store(false, Ordering::SeqCst);
        pipeline.worker = Some(thread::spawn(|| {}));
        // Give the dummy thread a moment to finish cleanly.
        thread::sleep(Duration::from_millis(20));

        // `start()` must reap the exited handle and recover cleanly without returning an error.
        pipeline
            .start()
            .expect("start must recover after exited worker handle");
        assert!(pipeline.is_running());
        // Hardware MFT init on Windows can take ~750 ms on a cold start; poll generously.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while pipeline.stats().captured_frames == 0 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(pipeline.stats().captured_frames > 0);
        pipeline.stop().expect("stop recovered pipeline");
        assert!(!pipeline.is_running());
    }

    #[test]
    fn pipeline_buffers_in_memory_and_exports_playable_mp4() {
        let dir = tempdir().expect("create tempdir");
        let out_path = dir.path().join("pipeline_test.mp4");

        let mut cfg = AppConfig::default();
        cfg.capture.target = CaptureTarget::TestPattern;
        cfg.capture.fps = 30;
        cfg.capture.resolution = ResolutionPreset::Custom {
            width: 320,
            height: 180,
        };
        cfg.encoder.codec = VideoCodec::H264;
        cfg.encoder.bitrate_kbps = 2_000;
        cfg.encoder.keyframe_interval_secs = 1;
        cfg.buffer.duration_secs = 5;
        cfg.buffer.max_memory_mb = 32;
        cfg.output_dir = dir.path().to_path_buf();

        let mut pipeline = RecordingPipeline::new(cfg).expect("new pipeline");
        pipeline.start().expect("start pipeline");
        assert!(pipeline.is_running());

        // Buffer for ~2.5 seconds; verify strictly zero disk writes to out_path while running.
        let deadline = std::time::Instant::now() + Duration::from_millis(2500);
        while std::time::Instant::now() < deadline {
            assert!(
                !out_path.exists(),
                "output file must not exist during in-memory buffering"
            );
            thread::sleep(Duration::from_millis(50));
        }

        let live_stats = pipeline.stats();
        assert!(live_stats.captured_frames >= 30);
        assert!(live_stats.buffer.gop_count >= 1);
        assert!(live_stats.peak_buffer_bytes > 0);
        assert!(live_stats.last_error.is_none());
        assert!(live_stats.audio_packets_encoded > 0);
        assert!(live_stats
            .active_audio_tracks
            .contains(&AudioTrackKind::GameSystem));
        assert!(live_stats
            .active_audio_tracks
            .contains(&AudioTrackKind::Microphone));

        // Exercise live audio controls while recording without stalling.
        pipeline.set_track_muted(AudioTrackKind::Microphone, true);
        pipeline.set_track_gain(AudioTrackKind::GameSystem, -3.0);
        pipeline.set_mic_rnnoise(false);

        let rx = pipeline
            .save_clip_async(out_path.clone(), Some(5))
            .expect("dispatch async clip save");
        let report = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("receive export report")
            .expect("export should succeed");

        pipeline.stop().expect("stop pipeline");
        assert!(!pipeline.is_running());

        assert!(out_path.is_file());
        assert!(report.mux_stats.bytes_written > 0);
        assert!(report.mux_stats.video_samples >= 15);
        assert!(report.mux_stats.video_keyframes >= 1);
        assert!(report.mux_stats.audio_tracks >= 2);
        assert!(report.mux_stats.audio_samples > 0);
    }

    #[test]
    fn active_game_tag_persists_across_captured_frames_and_tags_saved_clip() {
        let dir = tempdir().expect("create tempdir");
        let mut cfg = AppConfig::default();
        cfg.capture.target = CaptureTarget::TestPattern;
        cfg.capture.fps = 30;
        cfg.capture.resolution = ResolutionPreset::Custom {
            width: 320,
            height: 180,
        };
        cfg.encoder.keyframe_interval_secs = 1;
        cfg.buffer.duration_secs = 5;
        cfg.output_dir = dir.path().to_path_buf();
        cfg.auto_compress = true;

        let mut pipeline = RecordingPipeline::new(cfg).expect("new pipeline");
        pipeline.start().expect("start pipeline");
        pipeline.set_active_game_tag(Some("Roblox".to_string()));

        // Wait for actual encoder output, including under parallel test load.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while (pipeline.stats().captured_frames < 10 || pipeline.stats().buffer.gop_count == 0)
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(30));
        }
        let stats = pipeline.stats();
        assert!(stats.captured_frames >= 10);
        assert_eq!(stats.current_target_name.as_deref(), Some("Roblox"));
        assert!(stats.capture_fallback_reason.is_none());

        let save = pipeline
            .save_clip_to_output_dir(Some(5))
            .expect("save clip to output dir");
        let path = save.path().to_path_buf();
        let report = save
            .receiver()
            .recv_timeout(Duration::from_secs(10))
            .expect("receive export report")
            .expect("export ok");

        pipeline.stop().expect("stop pipeline");
        assert!(path.is_file());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let filename = path.file_name().unwrap().to_string_lossy();
        assert!(
            filename.contains("Roblox"),
            "expected saved filename to contain 'Roblox', got {filename}"
        );
        assert_eq!(report.metadata.game_tag.as_deref(), Some("Roblox"));
    }
}
