//! Smooth continuous video preview decoding and real-time multi-track audio mixing
//! for the built-in `cliprs` clip editor.
//!
//! - [`ContinuousVideoDecoder`]: keeps a single persistent decode pipeline open across
//!   consecutive playback frames instead of spawning a fresh decoder per frame:
//!   - On Windows (`#[cfg(target_os = "windows")]`): persistent Media Foundation
//!     `IMFSourceReader` (`MFVideoFormat_RGB32`) seeking once via `SetCurrentPosition` and
//!     streaming sequential frames with RAII `Lock2DGuard` and target-FPS decimation.
//!     When MF has no decoder for the codec (`0xC00D5212` / `0xC00D36B4`) and an
//!     FFmpeg sidecar/PATH binary is available, decoding falls back to the persistent
//!     FFmpeg CLI decoder below.
//!   - On macOS/Linux (`#[cfg(not(target_os = "windows"))]`) : persistent `ffmpeg` process
//!     streaming tightly packed RGBA8 frames over stdout with a background stderr drainer
//!     and deterministic `kill()`/`wait()` cleanup on `Drop`.
//! - [`decode_clip_audio_tracks`] & [`AudioPreviewMixer`]: decodes every audio track in an
//!   `.mp4` clip to bounded 48 kHz stereo `f32` PCM (native Media Foundation on Windows,
//!   `ffmpeg` on macOS/Linux and as a Windows fallback when MF audio decode fails) and mixes
//!   unmuted tracks at live slider gains with transparent soft clipping, zero allocations,
//!   instant timestamp seek, and seamless trim-loop wrap.

use std::path::Path;
#[cfg(target_os = "windows")]
use std::path::PathBuf;

#[cfg(target_os = "windows")]
use cliprs_common::FfmpegBinary;
use cliprs_common::{ClipError, Result};

#[cfg(target_os = "windows")]
use crate::demux::ClipProbe;
use crate::demux::{parse_mp4, probe_clip};
use crate::thumbnail::PreviewFrame;

/// Standard output sample rate (Hz) for preview audio decoding and real-time mixing.
pub const PREVIEW_AUDIO_SAMPLE_RATE: u32 = 48_000;

/// Standard output channel count (interleaved stereo) for preview audio decoding and mixing.
pub const PREVIEW_AUDIO_CHANNELS: u16 = 2;

/// Maximum duration (seconds) decoded per audio track for in-memory preview playback
/// (5 minutes ≈ 115 MiB of 48 kHz stereo `f32` PCM per track).
pub const MAX_PREVIEW_AUDIO_SECS: usize = 300;

/// Maximum stereo sample frames decoded per audio track.
const MAX_PREVIEW_AUDIO_FRAMES: usize = PREVIEW_AUDIO_SAMPLE_RATE as usize * MAX_PREVIEW_AUDIO_SECS;

/// Maximum interleaved `f32` samples decoded per audio track (`frames * channels`).
const MAX_PREVIEW_AUDIO_SAMPLES: usize = MAX_PREVIEW_AUDIO_FRAMES * PREVIEW_AUDIO_CHANNELS as usize;

/// Transparent linear headroom threshold for [`soft_clip`] before smooth `tanh` limiting.
const SOFT_CLIP_KNEE: f32 = 0.8;

/// Maximum linear track gain accepted by [`AudioPreviewMixer`].
const MAX_TRACK_GAIN: f32 = 2.0;

// ============================================================================
// Continuous Video Preview Decoder
// ============================================================================

/// Single decoded RGBA8 preview frame paired with its timeline presentation timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct TimedPreviewFrame {
    /// Presentation timestamp on the clip timeline in seconds (`>= 0.0`).
    pub timestamp_secs: f64,
    /// Tightly packed RGBA8 pixel buffer ready for `egui::ColorImage`.
    pub frame: PreviewFrame,
}

/// Persistent sequential video preview decoder for smooth 30+ FPS playback inside the editor.
///
/// Seek once via [`ContinuousVideoDecoder::open`] and pull consecutive frames with
/// [`ContinuousVideoDecoder::next_frame`] without per-frame startup or seek overhead.
#[cfg(target_os = "windows")]
enum VideoDecoderInner {
    WindowsMf(windows_impl::WindowsVideoDecoder),
    Ffmpeg(ffmpeg_impl::FfmpegVideoDecoder),
}

/// Inputs needed to retry a Media Foundation decode through FFmpeg after a
/// missing-decoder (`MF_E_TOPO_CODEC_NOT_FOUND`) failure.
#[cfg(target_os = "windows")]
struct FfmpegFallbackPlan {
    path: PathBuf,
    probe: ClipProbe,
    start_secs: f64,
    max_width: u32,
    effective_fps: f64,
}

pub struct ContinuousVideoDecoder {
    #[cfg(target_os = "windows")]
    inner: VideoDecoderInner,
    /// Retry context while `inner` is Media Foundation; `None` once FFmpeg is active.
    #[cfg(target_os = "windows")]
    ffmpeg_fallback: Option<FfmpegFallbackPlan>,
    /// Number of frames emitted by the active Media Foundation decoder.
    #[cfg(target_os = "windows")]
    mf_frames_emitted: u64,
    #[cfg(not(target_os = "windows"))]
    inner: ffmpeg_impl::FfmpegVideoDecoder,
}

/// Log the selected FFmpeg backend at info level, including its discovery source.
#[cfg(target_os = "windows")]
fn log_ffmpeg_backend(
    codec: cliprs_common::VideoCodec,
    ffmpeg: Option<&FfmpegBinary>,
    reason: &'static str,
) {
    if let Some(ffmpeg) = ffmpeg {
        tracing::info!(
            target: "cliprs::media",
            backend = "ffmpeg-sidecar",
            codec = %codec,
            ffmpeg = %ffmpeg.path.display(),
            ffmpeg_source = ffmpeg.source.label(),
            reason,
            "video decode backend selected"
        );
    }
}

/// Open the existing persistent FFmpeg CLI decoder as a fallback for `plan`.
#[cfg(target_os = "windows")]
fn open_ffmpeg_fallback(
    plan: &FfmpegFallbackPlan,
    ffmpeg: &FfmpegBinary,
    mf_error: &ClipError,
) -> Result<ffmpeg_impl::FfmpegVideoDecoder> {
    let (out_width, out_height) =
        compute_preview_dimensions(plan.probe.width, plan.probe.height, plan.max_width)?;
    let decoder = ffmpeg_impl::FfmpegVideoDecoder::open(
        &plan.path,
        plan.start_secs,
        out_width,
        out_height,
        plan.effective_fps,
    )
    .map_err(|ffmpeg_error| {
        crate::codec_support::ffmpeg_fallback_failure(
            plan.probe.video_codec,
            mf_error,
            ffmpeg,
            &ffmpeg_error,
        )
    })?;

    tracing::info!(
        target: "cliprs::media",
        backend = "ffmpeg-sidecar",
        codec = %plan.probe.video_codec,
        ffmpeg = %ffmpeg.path.display(),
        ffmpeg_source = ffmpeg.source.label(),
        mf_error = %mf_error,
        "video decode backend selected (Media Foundation could not decode)"
    );
    Ok(decoder)
}

impl ContinuousVideoDecoder {
    /// Open a continuous video decode stream starting at `start_secs`, scaled proportionally
    /// so `width <= max_width` (never upscaling), paced to at most `target_fps`.
    pub fn open(path: &Path, start_secs: f64, max_width: u32, target_fps: f32) -> Result<Self> {
        if !start_secs.is_finite() || start_secs < 0.0 {
            return Err(ClipError::InvalidArgument(format!(
                "playback start_secs must be finite and >= 0.0, got {start_secs}"
            )));
        }
        if max_width < 2 {
            return Err(ClipError::InvalidArgument(format!(
                "playback max_width must be >= 2, got {max_width}"
            )));
        }
        if !target_fps.is_finite() || target_fps <= 0.0 {
            return Err(ClipError::InvalidArgument(format!(
                "playback target_fps must be finite and > 0.0, got {target_fps}"
            )));
        }
        if !path.exists() {
            return Err(ClipError::Editor(format!(
                "video file '{}' does not exist",
                path.display()
            )));
        }

        let probe = probe_clip(path)?;
        let clamped_target = f64::from(target_fps).clamp(0.5, 240.0);
        let effective_fps = if probe.fps.is_finite() && probe.fps >= 0.5 {
            clamped_target.min(probe.fps)
        } else {
            clamped_target
        };

        #[cfg(target_os = "windows")]
        {
            if crate::webm_probe::is_webm_path(path) {
                let (out_width, out_height) =
                    compute_preview_dimensions(probe.width, probe.height, max_width)?;
                let ffmpeg = cliprs_common::locate_ffmpeg();
                let inner = ffmpeg_impl::FfmpegVideoDecoder::open(
                    path,
                    start_secs,
                    out_width,
                    out_height,
                    effective_fps,
                )
                .map_err(|err| {
                    crate::codec_support::explain_decode_error_with_probe(path, &probe, err)
                })?;
                log_ffmpeg_backend(probe.video_codec, ffmpeg.as_ref(), "webm");
                Ok(Self {
                    inner: VideoDecoderInner::Ffmpeg(inner),
                    ffmpeg_fallback: None,
                    mf_frames_emitted: 0,
                })
            } else {
                let fallback_plan = FfmpegFallbackPlan {
                    path: path.to_path_buf(),
                    probe: probe.clone(),
                    start_secs,
                    max_width,
                    effective_fps,
                };

                match windows_impl::WindowsVideoDecoder::open(
                    path,
                    start_secs,
                    max_width,
                    effective_fps,
                ) {
                    Ok(inner) => {
                        tracing::info!(
                            target: "cliprs::media",
                            backend = "mf",
                            codec = %probe.video_codec,
                            backend_source = "system Media Foundation",
                            "video decode backend selected"
                        );
                        Ok(Self {
                            inner: VideoDecoderInner::WindowsMf(inner),
                            ffmpeg_fallback: Some(fallback_plan),
                            mf_frames_emitted: 0,
                        })
                    }
                    Err(mf_error) => {
                        let ffmpeg = cliprs_common::locate_ffmpeg();
                        let support = crate::codec_support::playback_support_for(path, &probe);
                        if crate::codec_support::should_fallback_to_ffmpeg(
                            &mf_error,
                            Some(&support),
                            ffmpeg.as_ref(),
                        ) {
                            let ffmpeg = ffmpeg.as_ref().expect("fallback requires ffmpeg");
                            let inner = open_ffmpeg_fallback(&fallback_plan, ffmpeg, &mf_error)?;
                            Ok(Self {
                                inner: VideoDecoderInner::Ffmpeg(inner),
                                ffmpeg_fallback: None,
                                mf_frames_emitted: 0,
                            })
                        } else {
                            tracing::warn!(
                                target: "cliprs::media",
                                backend = "none",
                                codec = %probe.video_codec,
                                mf_error = %mf_error,
                                ffmpeg_available = ffmpeg.is_some(),
                                "Media Foundation failed and no FFmpeg fallback was selected"
                            );
                            Err(crate::codec_support::explain_decode_error_with_probe(
                                path, &probe, mf_error,
                            ))
                        }
                    }
                }
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
            let (out_width, out_height) =
                compute_preview_dimensions(probe.width, probe.height, max_width)?;
            let inner = ffmpeg_impl::FfmpegVideoDecoder::open(
                path,
                start_secs,
                out_width,
                out_height,
                effective_fps,
            )
            .map_err(|err| {
                crate::codec_support::explain_decode_error_with_probe(path, &probe, err)
            })?;
            Ok(Self { inner })
        }
    }

    /// Decode and return the next sequential preview frame, or `Ok(None)` upon reaching EOF.
    pub fn next_frame(&mut self) -> Result<Option<TimedPreviewFrame>> {
        #[cfg(target_os = "windows")]
        {
            let result = match &mut self.inner {
                VideoDecoderInner::WindowsMf(decoder) => decoder.next_frame(),
                VideoDecoderInner::Ffmpeg(decoder) => return decoder.next_frame(),
            };
            match result {
                Ok(Some(frame)) => {
                    self.mf_frames_emitted += 1;
                    Ok(Some(frame))
                }
                Ok(None) if self.mf_frames_emitted == 0 => {
                    // Some broken MF decoder registrations open successfully but yield no
                    // frames instead of returning MF_E_TOPO_CODEC_NOT_FOUND. Retry through
                    // FFmpeg when preflight says no decoder exists, instead of showing a
                    // silently blank preview.
                    if let Some(plan) = self.ffmpeg_fallback.as_ref() {
                        let support =
                            crate::codec_support::playback_support_for(&plan.path, &plan.probe);
                        if !support.can_decode && cliprs_common::locate_ffmpeg().is_some() {
                            return self.try_ffmpeg_fallback(ClipError::Editor(
                                "Media Foundation produced no frames for this codec".to_string(),
                            ));
                        }
                    }
                    Ok(None)
                }
                Ok(None) => Ok(None),
                Err(mf_error) => self.try_ffmpeg_fallback(mf_error),
            }
        }
        #[cfg(not(target_os = "windows"))]
        self.inner.next_frame()
    }

    /// Retry a failed Media Foundation decode through FFmpeg when the failure is a
    /// missing-decoder HRESULT and a sidecar/PATH ffmpeg is available.
    #[cfg(target_os = "windows")]
    fn try_ffmpeg_fallback(&mut self, mf_error: ClipError) -> Result<Option<TimedPreviewFrame>> {
        // A missing-decoder HRESULT is conclusive. For any other MF failure, only
        // retry when preflight says this system has no decoder for the codec.
        if !crate::codec_support::is_missing_decoder_error(&mf_error) {
            let Some(plan) = self.ffmpeg_fallback.as_ref() else {
                return Err(mf_error);
            };
            let support = crate::codec_support::playback_support_for(&plan.path, &plan.probe);
            if support.can_decode {
                return Err(mf_error);
            }
        }

        let Some(plan) = self.ffmpeg_fallback.take() else {
            return Err(mf_error);
        };
        let Some(ffmpeg) = cliprs_common::locate_ffmpeg() else {
            tracing::warn!(
                target: "cliprs::media",
                backend = "none",
                codec = %plan.probe.video_codec,
                mf_error = %mf_error,
                "Media Foundation decode failed and no FFmpeg fallback is available"
            );
            return Err(crate::codec_support::explain_decode_error_with_probe(
                &plan.path,
                &plan.probe,
                mf_error,
            ));
        };

        let decoder = open_ffmpeg_fallback(&plan, &ffmpeg, &mf_error)?;
        self.inner = VideoDecoderInner::Ffmpeg(decoder);
        self.next_frame()
    }

    /// Output pixel dimensions `(width, height)` of frames yielded by this decoder.
    pub fn dimensions(&self) -> (u32, u32) {
        #[cfg(target_os = "windows")]
        match &self.inner {
            VideoDecoderInner::WindowsMf(d) => d.dimensions(),
            VideoDecoderInner::Ffmpeg(d) => d.dimensions(),
        }
        #[cfg(not(target_os = "windows"))]
        self.inner.dimensions()
    }

    /// Effective output frame rate (frames per second) negotiated for this stream.
    pub fn effective_fps(&self) -> f64 {
        #[cfg(target_os = "windows")]
        match &self.inner {
            VideoDecoderInner::WindowsMf(d) => d.effective_fps(),
            VideoDecoderInner::Ffmpeg(d) => d.effective_fps(),
        }
        #[cfg(not(target_os = "windows"))]
        self.inner.effective_fps()
    }

    /// Requested playback start offset on the clip timeline (seconds).
    pub fn start_secs(&self) -> f64 {
        #[cfg(target_os = "windows")]
        match &self.inner {
            VideoDecoderInner::WindowsMf(d) => d.start_secs(),
            VideoDecoderInner::Ffmpeg(d) => d.start_secs(),
        }
        #[cfg(not(target_os = "windows"))]
        self.inner.start_secs()
    }
}

/// Compute proportional output dimensions fitting `width <= max_width` without upscaling.
///
/// Scaled dimensions are always even and `>= 2`. Validates that `width * height * 4` fits
/// safely in `usize`.
pub(crate) fn compute_preview_dimensions(
    src_w: u32,
    src_h: u32,
    max_width: u32,
) -> Result<(u32, u32)> {
    if src_w < 2 || src_h < 2 {
        return Err(ClipError::Editor(format!(
            "invalid source video dimensions {src_w}x{src_h}"
        )));
    }

    let (out_w, out_h) = if src_w <= max_width {
        (src_w, src_h)
    } else {
        let target_w = max_width.max(2) & !1;
        let target_h =
            (((f64::from(src_h) * f64::from(target_w)) / f64::from(src_w)).round() as u32).max(2)
                & !1;
        (target_w, target_h)
    };

    let _ = (out_w as usize)
        .checked_mul(out_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| ClipError::Editor(format!("preview frame size overflow {out_w}x{out_h}")))?;

    Ok((out_w, out_h))
}

/// Streaming channel converter and linear resampler normalizing arbitrary native decoded PCM
/// (mono, stereo, or multichannel at any sample rate such as 44.1 kHz, 48 kHz, or 96 kHz)
/// to 48 kHz interleaved stereo `f32`, capped safely at `max_out_samples`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) struct StereoResampler48k {
    src_sample_rate: u32,
    src_channels: usize,
    pos: f64,
    prev_frame: Option<[f32; 2]>,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl StereoResampler48k {
    pub(crate) fn new(src_sample_rate: u32, src_channels: usize) -> Self {
        Self {
            src_sample_rate: src_sample_rate.max(1),
            src_channels: src_channels.max(1),
            pos: 0.0,
            prev_frame: None,
        }
    }

    pub(crate) fn reconfigure(&mut self, src_sample_rate: u32, src_channels: usize) {
        let rate = src_sample_rate.max(1);
        let ch = src_channels.max(1);
        if self.src_sample_rate != rate || self.src_channels != ch {
            self.src_sample_rate = rate;
            self.src_channels = ch;
            self.pos = 0.0;
            self.prev_frame = None;
        }
    }

    #[inline]
    fn extract_stereo_frame(interleaved: &[f32], channels: usize, frame_idx: usize) -> [f32; 2] {
        let base = frame_idx * channels;
        if channels == 1 {
            let mono = interleaved[base];
            [mono, mono]
        } else {
            [interleaved[base], interleaved[base + 1]]
        }
    }

    /// Convert and linearly resample `interleaved` input samples into `out` (48 kHz stereo `f32`),
    /// returning `true` if `max_out_samples` was reached and input was truncated.
    pub(crate) fn push_interleaved(
        &mut self,
        interleaved: &[f32],
        out: &mut Vec<f32>,
        max_out_samples: usize,
    ) -> bool {
        let ch = self.src_channels;
        let in_frames = interleaved.len() / ch;
        if in_frames == 0 {
            return false;
        }

        // Fast exact pass-through when already at 48 kHz (only channel-convert if needed).
        if self.src_sample_rate == PREVIEW_AUDIO_SAMPLE_RATE {
            let max_frames = max_out_samples.saturating_sub(out.len()) / 2;
            let take = in_frames.min(max_frames);
            out.reserve(take * 2);
            for idx in 0..take {
                let [l, r] = Self::extract_stereo_frame(interleaved, ch, idx);
                out.push(l);
                out.push(r);
            }
            return in_frames > max_frames;
        }

        let step = f64::from(self.src_sample_rate) / f64::from(PREVIEW_AUDIO_SAMPLE_RATE);

        if let Some(prev) = self.prev_frame {
            // Virtual window has `1 + in_frames` frames: index 0 is `prev`, 1..=in_frames is chunk.
            let last_idx = in_frames;
            let limit = last_idx as f64;
            while self.pos < limit {
                if out.len().saturating_add(2) > max_out_samples {
                    return true;
                }
                let i0 = self.pos.floor() as usize;
                let frac = (self.pos - i0 as f64) as f32;
                let f0 = if i0 == 0 {
                    prev
                } else {
                    Self::extract_stereo_frame(interleaved, ch, i0 - 1)
                };
                let f1 = Self::extract_stereo_frame(interleaved, ch, i0);
                out.push(f0[0] + (f1[0] - f0[0]) * frac);
                out.push(f0[1] + (f1[1] - f0[1]) * frac);
                self.pos += step;
            }
            self.prev_frame = Some(Self::extract_stereo_frame(interleaved, ch, in_frames - 1));
            self.pos -= limit;
        } else {
            // First chunk: index 0..in_frames directly.
            let last_idx = in_frames - 1;
            let limit = last_idx as f64;
            while self.pos < limit {
                if out.len().saturating_add(2) > max_out_samples {
                    return true;
                }
                let i0 = self.pos.floor() as usize;
                let frac = (self.pos - i0 as f64) as f32;
                let f0 = Self::extract_stereo_frame(interleaved, ch, i0);
                let f1 = Self::extract_stereo_frame(interleaved, ch, i0 + 1);
                out.push(f0[0] + (f1[0] - f0[0]) * frac);
                out.push(f0[1] + (f1[1] - f0[1]) * frac);
                self.pos += step;
            }
            self.prev_frame = Some(Self::extract_stereo_frame(interleaved, ch, last_idx));
            self.pos -= limit;
        }

        false
    }

    /// Emit the final held boundary sample at end-of-stream when resampling.
    pub(crate) fn finish(&mut self, out: &mut Vec<f32>, max_out_samples: usize) {
        if self.src_sample_rate != PREVIEW_AUDIO_SAMPLE_RATE {
            if let Some(last) = self.prev_frame.take() {
                if self.pos < 1.0 && out.len().saturating_add(2) <= max_out_samples {
                    out.push(last[0]);
                    out.push(last[1]);
                }
            }
        }
    }
}

// ============================================================================
// Decoded Multi-Track Audio & Real-Time Lock-Free Preview Mixer
// ============================================================================

/// Single decoded 48 kHz stereo `f32` PCM audio track ready for real-time editor mixing.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedAudioTrack {
    /// 0-based audio track index matching `ClipProbe::audio_tracks` order.
    pub track_index: usize,
    /// Output sample rate in Hz (always [`PREVIEW_AUDIO_SAMPLE_RATE`] = `48_000`).
    pub sample_rate: u32,
    /// Output channel count (always [`PREVIEW_AUDIO_CHANNELS`] = `2`, stereo interleaved).
    pub channels: u16,
    /// Interleaved stereo `f32` PCM samples (`[L0, R0, L1, R1, ...]`), capped to
    /// [`MAX_PREVIEW_AUDIO_SECS`] so preview memory stays strictly bounded.
    pub samples: Vec<f32>,
    /// `true` when the source audio exceeded [`MAX_PREVIEW_AUDIO_SECS`] and was safely capped.
    pub truncated: bool,
}

impl DecodedAudioTrack {
    /// Number of stereo sample frames (`samples.len() / channels`).
    pub fn frame_count(&self) -> usize {
        let ch = usize::from(self.channels.max(1));
        self.samples.len() / ch
    }

    /// Decoded duration in seconds.
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.frame_count() as f64 / f64::from(self.sample_rate)
        }
    }
}

/// Collection of all decoded preview audio tracks for a clip.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedAudioTracks {
    /// Output sample rate in Hz ([`PREVIEW_AUDIO_SAMPLE_RATE`] = `48_000`).
    pub sample_rate: u32,
    /// Output channel count ([`PREVIEW_AUDIO_CHANNELS`] = `2`).
    pub channels: u16,
    /// Decoded tracks ordered by 0-based `track_index`.
    pub tracks: Vec<DecodedAudioTrack>,
}

impl DecodedAudioTracks {
    /// Construct an empty `DecodedAudioTracks` container (e.g. for silent clips).
    pub fn empty() -> Self {
        Self {
            sample_rate: PREVIEW_AUDIO_SAMPLE_RATE,
            channels: PREVIEW_AUDIO_CHANNELS,
            tracks: Vec::new(),
        }
    }

    /// Construct a `DecodedAudioTracks` container from decoded 48 kHz stereo tracks.
    pub fn new(tracks: Vec<DecodedAudioTrack>) -> Self {
        let sample_rate = tracks
            .first()
            .map(|t| t.sample_rate)
            .unwrap_or(PREVIEW_AUDIO_SAMPLE_RATE);
        let channels = tracks
            .first()
            .map(|t| t.channels)
            .unwrap_or(PREVIEW_AUDIO_CHANNELS);
        Self {
            sample_rate,
            channels,
            tracks,
        }
    }

    /// Returns `true` if no audio tracks are present.
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    /// Number of decoded audio tracks.
    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    /// Maximum stereo frame count across all decoded tracks.
    pub fn total_frames(&self) -> usize {
        self.tracks
            .iter()
            .map(DecodedAudioTrack::frame_count)
            .max()
            .unwrap_or(0)
    }

    /// Maximum decoded audio duration in seconds across all tracks.
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.total_frames() as f64 / f64::from(self.sample_rate)
        }
    }

    /// Convert a clip timeline timestamp (seconds) into a stereo frame index clamped to
    /// `0..=total_frames()`.
    pub fn secs_to_frame(&self, timestamp_secs: f64) -> usize {
        if !timestamp_secs.is_finite() || timestamp_secs <= 0.0 || self.sample_rate == 0 {
            return 0;
        }
        let raw = (timestamp_secs * f64::from(self.sample_rate)).round();
        if !raw.is_finite() || raw <= 0.0 {
            return 0;
        }
        let max_frames = self.total_frames();
        (raw as usize).min(max_frames)
    }

    /// Convert a stereo frame index back into clip timeline seconds.
    pub fn frame_to_secs(&self, frame_index: usize) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            frame_index as f64 / f64::from(self.sample_rate)
        }
    }

    /// Wrap these decoded tracks in a real-time [`AudioPreviewMixer`].
    pub fn into_mixer(self) -> AudioPreviewMixer {
        AudioPreviewMixer::new(self)
    }
}

/// Decode all audio tracks in the `.mp4` at `path` into 48 kHz interleaved stereo `f32` PCM
/// (capped to [`MAX_PREVIEW_AUDIO_SECS`] per track) for real-time multi-track editor playback.
///
/// - On Windows (`#[cfg(target_os = "windows")]`): native Media Foundation `IMFSourceReader`
///   (`MFAudioFormat_Float`, 48 kHz stereo; zero FFmpeg dependency).
/// - On macOS/Linux (`#[cfg(not(target_os = "windows"))]`) : `ffmpeg` decoding each stream
///   `-map 0:a:<idx> -ar 48000 -ac 2 -f f32le pipe:1`.
///
/// Clips containing zero audio tracks return `Ok(DecodedAudioTracks::empty())`.
pub fn decode_clip_audio_tracks(path: &Path) -> Result<DecodedAudioTracks> {
    if !path.exists() {
        return Err(ClipError::Editor(format!(
            "audio clip '{}' does not exist",
            path.display()
        )));
    }

    if crate::webm_probe::is_webm_path(path) {
        let probe = probe_clip(path)?;
        if probe.audio_tracks.is_empty() {
            return Ok(DecodedAudioTracks::empty());
        }
        let leading_delays_us = vec![0i64; probe.audio_tracks.len()];
        return ffmpeg_impl::decode_audio_tracks_ffmpeg(path, &leading_delays_us);
    }

    let demuxed = parse_mp4(path)?;
    if demuxed.audio_tracks.is_empty() {
        return Ok(DecodedAudioTracks::empty());
    }

    #[cfg(target_os = "windows")]
    {
        match windows_impl::decode_audio_tracks_mf(path) {
            Ok(tracks) => Ok(tracks),
            Err(mf_error) => {
                let Some(ffmpeg) = cliprs_common::locate_ffmpeg() else {
                    return Err(mf_error);
                };
                tracing::info!(
                    target: "cliprs::media",
                    backend = "ffmpeg-sidecar",
                    ffmpeg = %ffmpeg.path.display(),
                    ffmpeg_source = ffmpeg.source.label(),
                    mf_error = %mf_error,
                    "audio decode backend selected (Media Foundation could not decode)"
                );
                let leading_delays_us: Vec<i64> = demuxed
                    .audio_tracks
                    .iter()
                    .map(|t| t.samples.first().map(|s| s.pts_us).unwrap_or(0))
                    .collect();
                ffmpeg_impl::decode_audio_tracks_ffmpeg(path, &leading_delays_us).map_err(
                    |ffmpeg_error| {
                        ClipError::Editor(format!(
                            "Media Foundation audio decode failed ({mf_error}). \
                             FFmpeg fallback via {} ({}) failed: {ffmpeg_error}",
                            ffmpeg.path.display(),
                            ffmpeg.source.label()
                        ))
                    },
                )
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let leading_delays_us: Vec<i64> = demuxed
            .audio_tracks
            .iter()
            .map(|t| t.samples.first().map(|s| s.pts_us).unwrap_or(0))
            .collect();
        ffmpeg_impl::decode_audio_tracks_ffmpeg(path, &leading_delays_us)
    }
}

/// Smooth, $C^2$-continuous transparent-knee soft clipper.
///
/// - Passes signals with `|sample| <= 0.8` untouched (zero distortion at normal levels).
/// - Smoothly compresses peaks above `0.8` via `tanh` into `(-1.0, 1.0)` so summed
///   multi-track audio boosted up to 200% gain never harshly clips.
#[inline]
pub fn soft_clip(sample: f32) -> f32 {
    if !sample.is_finite() {
        return if sample.is_nan() {
            0.0
        } else {
            sample.signum()
        };
    }
    let abs = sample.abs();
    if abs <= SOFT_CLIP_KNEE {
        sample
    } else {
        let headroom = 1.0 - SOFT_CLIP_KNEE;
        let compressed = SOFT_CLIP_KNEE + headroom * ((abs - SOFT_CLIP_KNEE) / headroom).tanh();
        compressed.copysign(sample)
    }
}

/// Real-time, lock-free-friendly multi-track audio mixer intended for direct use inside
/// audio output callbacks (e.g. `cpal`).
///
/// All mixing methods operate on `&self` with zero heap allocations, zero locks, and zero
/// syscalls. Wrap in `Arc<AudioPreviewMixer>` and pair with atomic playhead/gain/mute state
/// for glitch-free interactive playback, instant seeking, and seamless trim-loop wrapping.
#[derive(Debug, Clone)]
pub struct AudioPreviewMixer {
    decoded: DecodedAudioTracks,
}

impl AudioPreviewMixer {
    /// Create a real-time preview mixer backed by `decoded` audio tracks.
    pub fn new(decoded: DecodedAudioTracks) -> Self {
        Self { decoded }
    }

    /// Borrow the underlying decoded audio tracks.
    pub fn tracks(&self) -> &DecodedAudioTracks {
        &self.decoded
    }

    /// Output sample rate in Hz (`48_000`).
    pub fn sample_rate(&self) -> u32 {
        self.decoded.sample_rate
    }

    /// Output channel count (`2`, stereo interleaved).
    pub fn channels(&self) -> u16 {
        self.decoded.channels
    }

    /// Number of decoded audio tracks.
    pub fn track_count(&self) -> usize {
        self.decoded.track_count()
    }

    /// Maximum stereo frame count across all tracks.
    pub fn total_frames(&self) -> usize {
        self.decoded.total_frames()
    }

    /// Maximum audio duration in seconds across all tracks.
    pub fn duration_secs(&self) -> f64 {
        self.decoded.duration_secs()
    }

    /// Convert a clip timestamp in seconds to a clamped stereo frame index for instant seeking.
    pub fn frame_for_timestamp(&self, timestamp_secs: f64) -> usize {
        self.decoded.secs_to_frame(timestamp_secs)
    }

    /// Convert a stereo frame index back to timeline seconds.
    pub fn timestamp_for_frame(&self, frame_index: usize) -> f64 {
        self.decoded.frame_to_secs(frame_index)
    }

    /// Mix all unmuted tracks starting at `start_frame` into `out_interleaved` at each track's
    /// live slider gain (`0.0..=2.0`) with soft clipping, returning the number of stereo sample
    /// frames mixed from the clip (`0..=out_interleaved.len() / channels`).
    ///
    /// Any remaining samples past clip end (or trailing partial channel samples) are zero-filled
    /// with silence. Tracks omitted from `track_gains` default to `1.0`; tracks omitted from
    /// `track_muted` default to `false` (unmuted).
    pub fn mix_window(
        &self,
        start_frame: usize,
        out_interleaved: &mut [f32],
        track_gains: &[f32],
        track_muted: &[bool],
    ) -> usize {
        out_interleaved.fill(0.0);

        let channels = usize::from(self.decoded.channels.max(1));
        let frames_requested = out_interleaved.len() / channels;
        if frames_requested == 0 || self.decoded.tracks.is_empty() {
            return 0;
        }

        let total_frames = self.total_frames();
        if start_frame >= total_frames {
            return 0;
        }

        let frames_to_mix = frames_requested.min(total_frames - start_frame);
        self.mix_contiguous_frames(
            start_frame,
            frames_to_mix,
            &mut out_interleaved[..frames_to_mix * channels],
            track_gains,
            track_muted,
        );
        frames_to_mix
    }

    /// Mix a window constrained to the stereo frame interval `[range_start_frame, range_end_frame)`,
    /// seamlessly wrapping back to `range_start_frame` mid-buffer when `loop_range` is `true`.
    ///
    /// Returns `(frames_written, next_frame_cursor)` so an audio callback can advance its
    /// playhead cursor atomically with sample-accurate loop boundaries and zero allocations.
    #[allow(clippy::too_many_arguments)]
    pub fn mix_window_in_range(
        &self,
        start_frame: usize,
        out_interleaved: &mut [f32],
        track_gains: &[f32],
        track_muted: &[bool],
        range_start_frame: usize,
        range_end_frame: usize,
        loop_range: bool,
    ) -> (usize, usize) {
        out_interleaved.fill(0.0);

        let channels = usize::from(self.decoded.channels.max(1));
        let frames_requested = out_interleaved.len() / channels;
        let total_frames = self.total_frames();
        if frames_requested == 0 || self.decoded.tracks.is_empty() || total_frames == 0 {
            return (0, start_frame.min(total_frames));
        }

        let lo = range_start_frame.min(total_frames);
        let hi = range_end_frame.min(total_frames);
        if hi <= lo {
            return (0, lo);
        }

        let mut cursor = if start_frame < lo {
            lo
        } else if start_frame >= hi {
            if loop_range {
                lo
            } else {
                return (0, hi);
            }
        } else {
            start_frame
        };

        let mut written = 0usize;
        while written < frames_requested {
            if cursor >= hi {
                if loop_range {
                    cursor = lo;
                } else {
                    break;
                }
            }

            let chunk_frames = (frames_requested - written).min(hi - cursor);
            let out_start = written * channels;
            let out_end = (written + chunk_frames) * channels;
            self.mix_contiguous_frames(
                cursor,
                chunk_frames,
                &mut out_interleaved[out_start..out_end],
                track_gains,
                track_muted,
            );

            written += chunk_frames;
            cursor += chunk_frames;
            if cursor >= hi && loop_range {
                cursor = lo;
            }
        }

        (written, cursor)
    }

    /// Seconds-based convenience wrapper around [`Self::mix_window_in_range`] for seamless
    /// playback and looping within `[trim_in_secs, trim_out_secs]`.
    ///
    /// Returns `(frames_written, next_frame_cursor)`.
    #[allow(clippy::too_many_arguments)]
    pub fn mix_window_looped(
        &self,
        start_frame: usize,
        out_interleaved: &mut [f32],
        track_gains: &[f32],
        track_muted: &[bool],
        trim_in_secs: f64,
        trim_out_secs: f64,
        loop_selection: bool,
    ) -> (usize, usize) {
        let range_start = self.frame_for_timestamp(trim_in_secs);
        let range_end = if trim_out_secs.is_finite() && trim_out_secs > 0.0 {
            self.frame_for_timestamp(trim_out_secs)
        } else {
            self.total_frames()
        };
        self.mix_window_in_range(
            start_frame,
            out_interleaved,
            track_gains,
            track_muted,
            range_start,
            range_end,
            loop_selection,
        )
    }

    #[inline]
    fn mix_contiguous_frames(
        &self,
        start_frame: usize,
        frame_count: usize,
        out_slice: &mut [f32],
        track_gains: &[f32],
        track_muted: &[bool],
    ) {
        let channels = usize::from(self.decoded.channels.max(1));
        let start_sample = start_frame * channels;
        let sample_count = frame_count * channels;

        // First accumulate all active unmuted tracks directly into `out_slice` (already zeroed),
        // then apply soft clipping in a tight final pass. Zero heap allocations.
        for (idx, track) in self.decoded.tracks.iter().enumerate() {
            if track_muted.get(idx).copied().unwrap_or(false) {
                continue;
            }
            let raw_gain = track_gains.get(idx).copied().unwrap_or(1.0);
            if !raw_gain.is_finite() || raw_gain <= 0.0 {
                continue;
            }
            let gain = raw_gain.clamp(0.0, MAX_TRACK_GAIN);

            if start_sample >= track.samples.len() {
                continue;
            }
            let available = (track.samples.len() - start_sample).min(sample_count);
            let src = &track.samples[start_sample..start_sample + available];
            for (dst, &s) in out_slice[..available].iter_mut().zip(src.iter()) {
                *dst += s * gain;
            }
        }

        for sample in out_slice.iter_mut() {
            *sample = soft_clip(*sample);
        }
    }
}

// ============================================================================
// Windows Native Media Foundation Implementation (Zero FFmpeg)
// ============================================================================

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    use cliprs_common::{ClipError, Result};
    use image::imageops::{resize, FilterType};
    use image::RgbaImage;
    use windows::Win32::Media::MediaFoundation::{
        IMF2DBuffer, IMFAttributes, IMFMediaBuffer, IMFMediaType, IMFSample, IMFSourceReader,
        MFAudioFormat_Float, MFAudioFormat_PCM, MFCreateAttributes, MFCreateMediaType,
        MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video, MFVideoFormat_RGB32,
        MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
        MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
        MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ANY_STREAM,
        MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    };
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{
        CoDecrementMTAUsage, CoIncrementMTAUsage, CO_MTA_USAGE_COOKIE,
    };
    use windows_core::{Interface, GUID, PCWSTR};

    use super::{
        compute_preview_dimensions, DecodedAudioTrack, DecodedAudioTracks, StereoResampler48k,
        TimedPreviewFrame, MAX_PREVIEW_AUDIO_FRAMES, MAX_PREVIEW_AUDIO_SAMPLES,
        PREVIEW_AUDIO_CHANNELS, PREVIEW_AUDIO_SAMPLE_RATE,
    };
    use crate::thumbnail::{bgrx_to_rgba_top_down, PreviewFrame};
    use crate::windows_mf::{
        hns_to_secs, path_to_wide_null, query_mf_video_crop, secs_to_hns, unpack_u64, ComGuard,
        MfSessionGuard, MfVideoCrop,
    };

    /// Thread-agnostic process-wide COM MTA guard backed by `CoIncrementMTAUsage` /
    /// `CoDecrementMTAUsage`, safe to store inside `Send` structs that may cross threads.
    struct MtaUsageGuard(CO_MTA_USAGE_COOKIE);

    impl MtaUsageGuard {
        fn new() -> Result<Self> {
            // SAFETY: Increments process-wide MTA usage count; paired 1-to-1 with
            // `CoDecrementMTAUsage` in `Drop`.
            let cookie = unsafe { CoIncrementMTAUsage() }
                .map_err(|e| ClipError::Editor(format!("CoIncrementMTAUsage failed: {e}")))?;
            Ok(Self(cookie))
        }
    }

    impl Drop for MtaUsageGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `CoDecrementMTAUsage` is explicitly documented as thread-agnostic.
                let _ = unsafe { CoDecrementMTAUsage(self.0) };
            }
        }
    }

    struct Lock2DGuard<'a>(&'a IMF2DBuffer);
    impl Drop for Lock2DGuard<'_> {
        fn drop(&mut self) {
            // SAFETY: Paired 1-to-1 with a successful `IMF2DBuffer::Lock2D`.
            let _ = unsafe { self.0.Unlock2D() };
        }
    }

    struct BufferLockGuard<'a>(&'a IMFMediaBuffer);
    impl Drop for BufferLockGuard<'_> {
        fn drop(&mut self) {
            // SAFETY: Paired 1-to-1 with a successful `IMFMediaBuffer::Lock`.
            let _ = unsafe { self.0.Unlock() };
        }
    }

    pub(super) struct WindowsVideoDecoder {
        reader: IMFSourceReader,
        video_stream: u32,
        coded_width: u32,
        coded_height: u32,
        crop: MfVideoCrop,
        out_width: u32,
        out_height: u32,
        max_width: u32,
        default_stride: i32,
        start_secs: f64,
        start_hns: i64,
        effective_fps: f64,
        min_frame_step_hns: i64,
        last_emitted_hns: Option<i64>,
        eof: bool,
        // Drop order: release `reader` BEFORE `MFShutdown` BEFORE `CoDecrementMTAUsage`.
        _mf: MfSessionGuard,
        _mta: MtaUsageGuard,
    }

    // SAFETY: `WindowsVideoDecoder` holds exclusive ownership of an MTA-agile `IMFSourceReader`,
    // `MfSessionGuard` (process-refcounted), and `MtaUsageGuard` (thread-agnostic cookie).
    // All decoding methods require `&mut self`, guaranteeing single-owner access across threads.
    unsafe impl Send for WindowsVideoDecoder {}

    impl WindowsVideoDecoder {
        pub(super) fn open(
            path: &Path,
            start_secs: f64,
            max_width: u32,
            effective_fps: f64,
        ) -> Result<Self> {
            let mta = MtaUsageGuard::new()?;
            let mf = MfSessionGuard::new()?;

            let mut attrs: Option<IMFAttributes> = None;
            // SAFETY: Standard Media Foundation attribute store creation.
            unsafe { MFCreateAttributes(&mut attrs, 2) }
                .map_err(|e| ClipError::Editor(format!("MFCreateAttributes failed: {e}")))?;
            let attrs = attrs
                .ok_or_else(|| ClipError::Editor("MFCreateAttributes returned null".to_string()))?;
            unsafe {
                attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
                attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            }

            let wide = path_to_wide_null(path);
            let reader: IMFSourceReader =
                unsafe { MFCreateSourceReaderFromURL(PCWSTR::from_raw(wide.as_ptr()), &attrs) }
                    .map_err(|e| {
                        ClipError::Editor(format!(
                            "MFCreateSourceReaderFromURL('{}') failed: {e}",
                            path.display()
                        ))
                    })?;

            let video_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            unsafe {
                reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
                reader.SetStreamSelection(video_stream, true)?;
            }

            let rgb_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
            unsafe {
                rgb_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                rgb_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
                reader.SetCurrentMediaType(video_stream, None, &rgb_type)?;
            }

            let cur_type = unsafe { reader.GetCurrentMediaType(video_stream) }?;
            let (coded_width, coded_height) =
                unpack_u64(unsafe { cur_type.GetUINT64(&MF_MT_FRAME_SIZE) }?);
            let crop = query_mf_video_crop(&cur_type, coded_width, coded_height);
            let default_stride = unsafe { cur_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                .map(|v| v as i32)
                .unwrap_or((coded_width * 4) as i32);
            let (out_width, out_height) =
                compute_preview_dimensions(crop.width, crop.height, max_width)?;

            let start_hns = secs_to_hns(start_secs);
            if start_hns > 0 {
                let seek_pos = PROPVARIANT::from(start_hns);
                // SAFETY: Seeking once via `GUID_NULL` (100-nanosecond time units).
                let _ = unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &seek_pos) };
            }

            // Use a 90% step floor so minor frame-duration jitter at native FPS never drops frames.
            let min_frame_step_hns =
                ((10_000_000.0 / effective_fps.max(0.5)) * 0.90).round() as i64;

            Ok(Self {
                reader,
                video_stream,
                coded_width,
                coded_height,
                crop,
                out_width,
                out_height,
                max_width,
                default_stride,
                start_secs,
                start_hns,
                effective_fps,
                min_frame_step_hns,
                last_emitted_hns: None,
                eof: false,
                _mf: mf,
                _mta: mta,
            })
        }

        pub(super) fn dimensions(&self) -> (u32, u32) {
            (self.out_width, self.out_height)
        }

        pub(super) fn effective_fps(&self) -> f64 {
            self.effective_fps
        }

        pub(super) fn start_secs(&self) -> f64 {
            self.start_secs
        }

        pub(super) fn next_frame(&mut self) -> Result<Option<TimedPreviewFrame>> {
            if self.eof {
                return Ok(None);
            }

            let mut last_pre_start: Option<(IMFSample, i64)> = None;

            loop {
                let mut flags = 0u32;
                let mut sample_ts_hns = 0i64;
                let mut sample: Option<IMFSample> = None;

                unsafe {
                    self.reader.ReadSample(
                        self.video_stream,
                        0,
                        None,
                        Some(&mut flags),
                        Some(&mut sample_ts_hns),
                        Some(&mut sample),
                    )
                }
                .map_err(|e| {
                    ClipError::Editor(format!("IMFSourceReader::ReadSample failed: {e}"))
                })?;

                if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
                    let cur_type = unsafe { self.reader.GetCurrentMediaType(self.video_stream) }?;
                    let (w, h) = unpack_u64(unsafe { cur_type.GetUINT64(&MF_MT_FRAME_SIZE) }?);
                    self.coded_width = w;
                    self.coded_height = h;
                    self.crop = query_mf_video_crop(&cur_type, w, h);
                    self.default_stride = unsafe { cur_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                        .map(|v| v as i32)
                        .unwrap_or((w * 4) as i32);
                    let (ow, oh) = compute_preview_dimensions(
                        self.crop.width,
                        self.crop.height,
                        self.max_width,
                    )?;
                    self.out_width = ow;
                    self.out_height = oh;
                }

                if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                    self.eof = true;
                    // If `start_secs` was slightly past the final frame's PTS, emit that final
                    // frame once instead of returning empty playback.
                    if self.last_emitted_hns.is_none() {
                        if let Some((fallback_sample, fallback_ts)) = last_pre_start.take() {
                            self.last_emitted_hns = Some(fallback_ts);
                            return self
                                .build_timed_frame(&fallback_sample, fallback_ts)
                                .map(Some);
                        }
                    }
                    return Ok(None);
                }

                let Some(sample) = sample else {
                    continue;
                };

                if self.last_emitted_hns.is_none() && sample_ts_hns < self.start_hns {
                    last_pre_start = Some((sample, sample_ts_hns));
                    continue;
                }

                if let Some(prev_hns) = self.last_emitted_hns {
                    if sample_ts_hns.saturating_sub(prev_hns) < self.min_frame_step_hns {
                        continue;
                    }
                }

                self.last_emitted_hns = Some(sample_ts_hns);
                return self.build_timed_frame(&sample, sample_ts_hns).map(Some);
            }
        }

        fn build_timed_frame(
            &self,
            sample: &IMFSample,
            sample_ts_hns: i64,
        ) -> Result<TimedPreviewFrame> {
            let rgba = decode_mf_sample_rgba(
                sample,
                self.coded_width,
                self.coded_height,
                self.crop,
                self.default_stride,
            )?;

            let frame = if self.crop.width == self.out_width && self.crop.height == self.out_height
            {
                PreviewFrame {
                    width: self.out_width,
                    height: self.out_height,
                    rgba,
                }
            } else {
                let img = RgbaImage::from_raw(self.crop.width, self.crop.height, rgba).ok_or_else(
                    || {
                        ClipError::Editor(
                            "failed to wrap decoded MF RGBA frame for resize".to_string(),
                        )
                    },
                )?;
                let resized = resize(&img, self.out_width, self.out_height, FilterType::Triangle);
                PreviewFrame {
                    width: resized.width(),
                    height: resized.height(),
                    rgba: resized.into_raw(),
                }
            };

            Ok(TimedPreviewFrame {
                timestamp_secs: hns_to_secs(sample_ts_hns).max(0.0),
                frame,
            })
        }
    }

    fn decode_mf_sample_rgba(
        sample: &IMFSample,
        coded_width: u32,
        coded_height: u32,
        crop: MfVideoCrop,
        default_stride: i32,
    ) -> Result<Vec<u8>> {
        if coded_width == 0 || coded_height == 0 || crop.width == 0 || crop.height == 0 {
            return Err(ClipError::Editor(format!(
                "decoded MF video frame has zero dimensions (coded {coded_width}x{coded_height}, crop {}x{})",
                crop.width, crop.height
            )));
        }

        let buffer: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer() }?;

        if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
            let mut scanline0: *mut u8 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }?;
            let _unlock = Lock2DGuard(&buf2d);

            if scanline0.is_null() {
                return Err(ClipError::Editor(
                    "IMF2DBuffer::Lock2D returned null scanline pointer".to_string(),
                ));
            }
            let min_coded_row_bytes = (coded_width as usize)
                .checked_mul(4)
                .ok_or_else(|| ClipError::Editor("frame width overflow".to_string()))?;
            if (pitch.unsigned_abs() as usize) < min_coded_row_bytes {
                return Err(ClipError::Editor(format!(
                    "IMF2DBuffer::Lock2D pitch {pitch} smaller than coded row width {min_coded_row_bytes}"
                )));
            }

            let w = crop.width as usize;
            let h = crop.height as usize;
            let row_bytes = w
                .checked_mul(4)
                .ok_or_else(|| ClipError::Editor("crop width overflow".to_string()))?;
            let x_byte_off = (crop.offset_x as usize)
                .checked_mul(4)
                .ok_or_else(|| ClipError::Editor("crop offset overflow".to_string()))?;

            let total_bytes = row_bytes
                .checked_mul(h)
                .ok_or_else(|| ClipError::Editor("frame buffer size overflow".to_string()))?;
            let mut out = vec![0u8; total_bytes];
            for y in 0..h {
                // SAFETY: `IMF2DBuffer::Lock2D` succeeded, `scanline0` is non-null,
                // `|pitch| >= coded_width * 4`, and `crop` is clamped within `(coded_width, coded_height)`.
                let row_ptr = unsafe {
                    scanline0
                        .offset(((crop.offset_y as usize + y) as isize) * (pitch as isize))
                        .add(x_byte_off)
                };
                let src_row = unsafe { std::slice::from_raw_parts(row_ptr, row_bytes) };
                let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
            Ok(out)
        } else {
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut current_len: u32 = 0;
            unsafe { buffer.Lock(&mut ptr, None, Some(&mut current_len)) }?;
            let _unlock = BufferLockGuard(&buffer);

            if ptr.is_null() {
                return Err(ClipError::Editor(
                    "IMFMediaBuffer::Lock returned null pointer".to_string(),
                ));
            }
            // SAFETY: `IMFMediaBuffer::Lock` succeeded with non-null `ptr` and `current_len` bytes.
            let slice = unsafe { std::slice::from_raw_parts(ptr, current_len as usize) };
            let full = bgrx_to_rgba_top_down(slice, coded_width, coded_height, default_stride)?;
            if crop.offset_x == 0
                && crop.offset_y == 0
                && crop.width == coded_width
                && crop.height == coded_height
            {
                return Ok(full);
            }
            let src_row_bytes = coded_width as usize * 4;
            let dst_row_bytes = crop.width as usize * 4;
            let x_off = crop.offset_x as usize * 4;
            let mut out = vec![0u8; dst_row_bytes * crop.height as usize];
            for y in 0..crop.height as usize {
                let src_start = (crop.offset_y as usize + y) * src_row_bytes + x_off;
                out[y * dst_row_bytes..(y + 1) * dst_row_bytes]
                    .copy_from_slice(&full[src_start..src_start + dst_row_bytes]);
            }
            Ok(out)
        }
    }

    #[derive(Clone, Copy)]
    enum AudioSampleEncoding {
        Float32,
        PcmInt { bits_per_sample: u32 },
    }

    struct NegotiatedAudioFormat {
        encoding: AudioSampleEncoding,
        sample_rate: u32,
        channels: usize,
    }

    fn inspect_negotiated_audio_type(
        mt: &IMFMediaType,
        fallback_encoding: AudioSampleEncoding,
    ) -> NegotiatedAudioFormat {
        let subtype = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }.ok();
        let bits = unsafe { mt.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE) }.ok();
        let encoding = match subtype {
            Some(s) if s == MFAudioFormat_Float => AudioSampleEncoding::Float32,
            Some(s) if s == MFAudioFormat_PCM => AudioSampleEncoding::PcmInt {
                bits_per_sample: bits.unwrap_or(16),
            },
            _ => fallback_encoding,
        };
        let sample_rate = unsafe { mt.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) }
            .unwrap_or(PREVIEW_AUDIO_SAMPLE_RATE)
            .max(1);
        let channels = unsafe { mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) }
            .unwrap_or(u32::from(PREVIEW_AUDIO_CHANNELS))
            .max(1) as usize;

        NegotiatedAudioFormat {
            encoding,
            sample_rate,
            channels,
        }
    }

    fn decode_mf_pcm_bytes_to_f32(
        bytes: &[u8],
        encoding: AudioSampleEncoding,
        scratch: &mut Vec<f32>,
    ) {
        scratch.clear();
        match encoding {
            AudioSampleEncoding::Float32 => {
                let chunks = bytes.as_chunks::<4>().0;
                scratch.reserve(chunks.len());
                for raw in chunks {
                    scratch.push(f32::from_le_bytes(*raw));
                }
            }
            AudioSampleEncoding::PcmInt { bits_per_sample } => match bits_per_sample {
                8 => {
                    scratch.reserve(bytes.len());
                    for &b in bytes {
                        scratch.push((f32::from(b) - 128.0) / 128.0);
                    }
                }
                24 => {
                    let chunks = bytes.as_chunks::<3>().0;
                    scratch.reserve(chunks.len());
                    for raw in chunks {
                        let sign_ext = if (raw[2] & 0x80) != 0 { 0xFF } else { 0x00 };
                        let v = i32::from_le_bytes([raw[0], raw[1], raw[2], sign_ext]);
                        scratch.push((v as f32) / 8_388_608.0);
                    }
                }
                32 => {
                    let chunks = bytes.as_chunks::<4>().0;
                    scratch.reserve(chunks.len());
                    for raw in chunks {
                        scratch.push((i32::from_le_bytes(*raw) as f32) / 2_147_483_648.0);
                    }
                }
                _ => {
                    let chunks = bytes.as_chunks::<2>().0;
                    scratch.reserve(chunks.len());
                    for raw in chunks {
                        scratch.push(f32::from(i16::from_le_bytes(*raw)) / 32_768.0);
                    }
                }
            },
        }
    }

    struct AudioTrackAccumulator {
        track_index: usize,
        encoding: AudioSampleEncoding,
        resampler: StereoResampler48k,
        scratch: Vec<f32>,
        /// Minimum start delay from MP4 `elst` edit list (microseconds). Windows MF Source Reader
        /// drops empty-edit start offsets on audio tracks, so we preserve them explicitly.
        min_start_delay_us: i64,
        started: bool,
        truncated: bool,
        samples: Vec<f32>,
    }

    pub(super) fn decode_audio_tracks_mf(path: &Path) -> Result<DecodedAudioTracks> {
        let _com = ComGuard::init_mta()?;
        let _mf = MfSessionGuard::new()?;

        let elst_delays_us: Vec<i64> = crate::demux::parse_mp4(path)
            .map(|m| {
                m.audio_tracks
                    .iter()
                    .map(|t| t.samples.first().map_or(0, |s| s.pts_us.max(0)))
                    .collect()
            })
            .unwrap_or_default();

        let mut attrs: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut attrs, 1) }
            .map_err(|e| ClipError::Editor(format!("MFCreateAttributes(audio) failed: {e}")))?;
        let attrs = attrs
            .ok_or_else(|| ClipError::Editor("MFCreateAttributes returned null".to_string()))?;
        unsafe {
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        }

        let wide = path_to_wide_null(path);
        let reader: IMFSourceReader =
            unsafe { MFCreateSourceReaderFromURL(PCWSTR::from_raw(wide.as_ptr()), &attrs) }
                .map_err(|e| {
                    ClipError::Editor(format!(
                        "MFCreateSourceReaderFromURL('{}') failed: {e}",
                        path.display()
                    ))
                })?;

        let mut audio_stream_indices = Vec::new();
        for idx in 0..32u32 {
            let Ok(mt) = (unsafe { reader.GetNativeMediaType(idx, 0) }) else {
                break;
            };
            if let Ok(major) = unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) } {
                if major == MFMediaType_Audio {
                    audio_stream_indices.push(idx);
                }
            }
        }

        if audio_stream_indices.is_empty() {
            return Ok(DecodedAudioTracks::empty());
        }

        unsafe {
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        }

        let mut pending_streams: HashSet<u32> = HashSet::new();
        let mut accumulators: HashMap<u32, AudioTrackAccumulator> = HashMap::new();

        for (logical_idx, &stream_idx) in audio_stream_indices.iter().enumerate() {
            unsafe {
                reader.SetStreamSelection(stream_idx, true)?;
            }

            // Request only major type + uncompressed subtype so `IMFSourceReader` decodes at the
            // stream's native sample rate and channel layout (44.1 kHz, mono, 5.1, etc.); we
            // normalize channel count and resample to 48 kHz stereo in Rust via `StereoResampler48k`.
            let float_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
            unsafe {
                float_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                float_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
            }

            let fallback_encoding =
                if unsafe { reader.SetCurrentMediaType(stream_idx, None, &float_type) }.is_ok() {
                    Some(AudioSampleEncoding::Float32)
                } else {
                    let pcm_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
                    unsafe {
                        pcm_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                        pcm_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                    }
                    if unsafe { reader.SetCurrentMediaType(stream_idx, None, &pcm_type) }.is_ok() {
                        Some(AudioSampleEncoding::PcmInt {
                            bits_per_sample: 16,
                        })
                    } else {
                        None
                    }
                };

            if let Some(fallback_enc) = fallback_encoding {
                let negotiated = unsafe { reader.GetCurrentMediaType(stream_idx) }
                    .map(|mt| inspect_negotiated_audio_type(&mt, fallback_enc))
                    .unwrap_or(NegotiatedAudioFormat {
                        encoding: fallback_enc,
                        sample_rate: PREVIEW_AUDIO_SAMPLE_RATE,
                        channels: usize::from(PREVIEW_AUDIO_CHANNELS),
                    });

                pending_streams.insert(stream_idx);
                accumulators.insert(
                    stream_idx,
                    AudioTrackAccumulator {
                        track_index: logical_idx,
                        encoding: negotiated.encoding,
                        resampler: StereoResampler48k::new(
                            negotiated.sample_rate,
                            negotiated.channels,
                        ),
                        scratch: Vec::new(),
                        min_start_delay_us: elst_delays_us.get(logical_idx).copied().unwrap_or(0),
                        started: false,
                        truncated: false,
                        samples: Vec::new(),
                    },
                );
            } else {
                let _ = unsafe { reader.SetStreamSelection(stream_idx, false) };
                tracing::warn!(
                    stream_idx,
                    track_index = logical_idx,
                    "failed to negotiate uncompressed PCM/float preview audio on MF stream; skipping"
                );
            }
        }

        while !pending_streams.is_empty() {
            let mut stream_index = 0u32;
            let mut flags = 0u32;
            let mut timestamp_hns = 0i64;
            let mut sample: Option<IMFSample> = None;

            unsafe {
                reader.ReadSample(
                    MF_SOURCE_READER_ANY_STREAM.0 as u32,
                    0,
                    Some(&mut stream_index),
                    Some(&mut flags),
                    Some(&mut timestamp_hns),
                    Some(&mut sample),
                )
            }
            .map_err(|e| {
                ClipError::Editor(format!("IMFSourceReader::ReadSample(audio) failed: {e}"))
            })?;

            if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
                if let Some(acc) = accumulators.get_mut(&stream_index) {
                    if let Ok(mt) = unsafe { reader.GetCurrentMediaType(stream_index) } {
                        let updated = inspect_negotiated_audio_type(&mt, acc.encoding);
                        acc.encoding = updated.encoding;
                        acc.resampler
                            .reconfigure(updated.sample_rate, updated.channels);
                    }
                }
            }

            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                if let Some(acc) = accumulators.get_mut(&stream_index) {
                    acc.resampler
                        .finish(&mut acc.samples, MAX_PREVIEW_AUDIO_SAMPLES);
                }
                pending_streams.remove(&stream_index);
                let _ = unsafe { reader.SetStreamSelection(stream_index, false) };
                continue;
            }

            let Some(sample) = sample else {
                continue;
            };
            let Some(acc) = accumulators.get_mut(&stream_index) else {
                continue;
            };

            if !acc.started {
                acc.started = true;
                let mf_delay_us = (timestamp_hns / 10).max(0);
                let effective_delay_us = mf_delay_us.max(acc.min_start_delay_us);
                if effective_delay_us > 0 {
                    let delay_frames =
                        ((effective_delay_us as u128 * u128::from(PREVIEW_AUDIO_SAMPLE_RATE)
                            + 500_000)
                            / 1_000_000)
                            .min(MAX_PREVIEW_AUDIO_FRAMES as u128) as usize;
                    acc.samples
                        .resize(delay_frames * usize::from(PREVIEW_AUDIO_CHANNELS), 0.0);
                }
            }

            let buffer: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer() }?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut current_len: u32 = 0;
            unsafe { buffer.Lock(&mut ptr, None, Some(&mut current_len)) }?;
            let _unlock = BufferLockGuard(&buffer);

            if !ptr.is_null() && current_len > 0 {
                // SAFETY: `IMFMediaBuffer::Lock` succeeded with non-null `ptr` and `current_len` bytes.
                let bytes = unsafe { std::slice::from_raw_parts(ptr, current_len as usize) };
                decode_mf_pcm_bytes_to_f32(bytes, acc.encoding, &mut acc.scratch);
                if acc.resampler.push_interleaved(
                    &acc.scratch,
                    &mut acc.samples,
                    MAX_PREVIEW_AUDIO_SAMPLES,
                ) {
                    acc.truncated = true;
                }
            }

            if acc.truncated || acc.samples.len() >= MAX_PREVIEW_AUDIO_SAMPLES {
                pending_streams.remove(&stream_index);
                let _ = unsafe { reader.SetStreamSelection(stream_index, false) };
            }
        }

        let mut tracks: Vec<DecodedAudioTrack> = accumulators
            .into_values()
            .map(|mut acc| {
                // Guarantee stereo frame alignment.
                let aligned = acc.samples.len() & !1;
                acc.samples.truncate(aligned);
                DecodedAudioTrack {
                    track_index: acc.track_index,
                    sample_rate: PREVIEW_AUDIO_SAMPLE_RATE,
                    channels: PREVIEW_AUDIO_CHANNELS,
                    samples: acc.samples,
                    truncated: acc.truncated,
                }
            })
            .collect();
        tracks.sort_by_key(|t| t.track_index);

        Ok(DecodedAudioTracks::new(tracks))
    }
}

// ============================================================================
// Persistent FFmpeg CLI Implementation (macOS/Linux, WebM, Windows fallback)
// ============================================================================

mod ffmpeg_impl {
    use std::io::{ErrorKind, Read};
    use std::path::Path;
    use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
    use std::thread::{self, JoinHandle};

    use cliprs_common::{ClipError, Result};

    use super::{
        DecodedAudioTrack, DecodedAudioTracks, TimedPreviewFrame, MAX_PREVIEW_AUDIO_FRAMES,
        MAX_PREVIEW_AUDIO_SAMPLES, MAX_PREVIEW_AUDIO_SECS, PREVIEW_AUDIO_CHANNELS,
        PREVIEW_AUDIO_SAMPLE_RATE,
    };
    use crate::thumbnail::PreviewFrame;

    /// Maximum stderr bytes buffered per ffmpeg subprocess for error diagnostics.
    const MAX_STDERR_BYTES: usize = 8 * 1024;

    /// Spawn a background helper thread draining `stderr` so FFmpeg can never block on a full
    /// OS pipe buffer while stdout streams raw video/audio frames.
    fn spawn_stderr_drainer(stderr: Option<ChildStderr>) -> Option<JoinHandle<Vec<u8>>> {
        stderr.map(|mut pipe| {
            thread::spawn(move || {
                let mut collected = Vec::new();
                let mut scratch = [0u8; 2048];
                loop {
                    match pipe.read(&mut scratch) {
                        Ok(0) => break,
                        Ok(n) => {
                            if collected.len() < MAX_STDERR_BYTES {
                                let room = MAX_STDERR_BYTES - collected.len();
                                collected.extend_from_slice(&scratch[..n.min(room)]);
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                collected
            })
        })
    }

    pub(super) struct FfmpegVideoDecoder {
        child: Option<Child>,
        stdout: Option<ChildStdout>,
        stderr_handle: Option<JoinHandle<Vec<u8>>>,
        out_width: u32,
        out_height: u32,
        frame_bytes: usize,
        start_secs: f64,
        effective_fps: f64,
        frames_emitted: u64,
        eof: bool,
    }

    impl FfmpegVideoDecoder {
        pub(super) fn open(
            path: &Path,
            start_secs: f64,
            out_width: u32,
            out_height: u32,
            effective_fps: f64,
        ) -> Result<Self> {
            let frame_bytes = (out_width as usize)
                .checked_mul(out_height as usize)
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| {
                    ClipError::Editor(format!(
                        "preview frame buffer overflow for {out_width}x{out_height}"
                    ))
                })?;

            let vf = format!(
                "fps={effective_fps:.6},scale={out_width}:{out_height}:flags=fast_bilinear"
            );

            let ffmpeg = cliprs_common::find_ffmpeg().ok_or_else(|| {
                ClipError::Editor(
                    "ffmpeg not found in CLIPRS_FFMPEG, app bundle, PATH, or Homebrew directories"
                        .to_string(),
                )
            })?;

            let mut cmd = Command::new(&ffmpeg);
            cliprs_common::force_english_locale(&mut cmd);
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            cmd.args(["-nostdin", "-v", "error"]);
            if start_secs > 0.0 {
                cmd.arg("-ss").arg(format!("{start_secs:.6}"));
            }
            cmd.arg("-i")
                .arg(path)
                .args(["-map", "0:v:0", "-an", "-sn", "-dn", "-vf"])
                .arg(&vf)
                .args(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            let mut child = cmd.spawn().map_err(|e| {
                ClipError::Editor(format!(
                    "failed to spawn persistent ffmpeg playback decoder: {e}"
                ))
            })?;

            let stdout = child.stdout.take().ok_or_else(|| {
                let _ = child.kill();
                let _ = child.wait();
                ClipError::Editor("ffmpeg playback decoder missing stdout pipe".to_string())
            })?;
            let stderr_handle = spawn_stderr_drainer(child.stderr.take());

            Ok(Self {
                child: Some(child),
                stdout: Some(stdout),
                stderr_handle,
                out_width,
                out_height,
                frame_bytes,
                start_secs,
                effective_fps,
                frames_emitted: 0,
                eof: false,
            })
        }

        pub(super) fn dimensions(&self) -> (u32, u32) {
            (self.out_width, self.out_height)
        }

        pub(super) fn effective_fps(&self) -> f64 {
            self.effective_fps
        }

        pub(super) fn start_secs(&self) -> f64 {
            self.start_secs
        }

        pub(super) fn next_frame(&mut self) -> Result<Option<TimedPreviewFrame>> {
            if self.eof {
                return Ok(None);
            }
            let Some(stdout) = self.stdout.as_mut() else {
                self.eof = true;
                return Ok(None);
            };

            let mut buf = vec![0u8; self.frame_bytes];
            let mut filled = 0usize;
            while filled < self.frame_bytes {
                match stdout.read(&mut buf[filled..]) {
                    Ok(0) => {
                        self.eof = true;
                        let exit_err = self.finish_and_check_error();
                        if let Some(err) = exit_err {
                            if self.frames_emitted == 0 || filled > 0 {
                                return Err(err);
                            }
                        }
                        return Ok(None);
                    }
                    Ok(n) => {
                        filled += n;
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) => {
                        self.eof = true;
                        self.shutdown_child();
                        return Err(ClipError::Editor(format!(
                            "error reading preview video frame from ffmpeg: {err}"
                        )));
                    }
                }
            }

            let timestamp_secs =
                self.start_secs + (self.frames_emitted as f64) / self.effective_fps;
            self.frames_emitted = self.frames_emitted.saturating_add(1);

            Ok(Some(TimedPreviewFrame {
                timestamp_secs,
                frame: PreviewFrame {
                    width: self.out_width,
                    height: self.out_height,
                    rgba: buf,
                },
            }))
        }

        fn finish_and_check_error(&mut self) -> Option<ClipError> {
            self.stdout.take();
            let status = self.child.take().and_then(|mut c| c.wait().ok());
            let stderr_bytes = self
                .stderr_handle
                .take()
                .and_then(|h| h.join().ok())
                .unwrap_or_default();

            if let Some(st) = status {
                if !st.success() {
                    let msg = String::from_utf8_lossy(&stderr_bytes);
                    return Some(ClipError::Editor(format!(
                        "ffmpeg playback decoder exited with {st}: {}",
                        msg.trim()
                    )));
                }
            }
            None
        }

        fn shutdown_child(&mut self) {
            // Drop stdout before killing so ffmpeg receives SIGPIPE/kill cleanly and stderr closes.
            self.stdout.take();
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if let Some(handle) = self.stderr_handle.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for FfmpegVideoDecoder {
        fn drop(&mut self) {
            self.shutdown_child();
        }
    }

    pub(super) fn decode_audio_tracks_ffmpeg(
        path: &Path,
        leading_delays_us: &[i64],
    ) -> Result<DecodedAudioTracks> {
        let mut tracks = Vec::with_capacity(leading_delays_us.len());

        for (track_index, &leading_delay_us) in leading_delays_us.iter().enumerate() {
            let track = decode_single_audio_track_ffmpeg(path, track_index, leading_delay_us)?;
            tracks.push(track);
        }

        Ok(DecodedAudioTracks::new(tracks))
    }

    fn decode_single_audio_track_ffmpeg(
        path: &Path,
        track_index: usize,
        leading_delay_us: i64,
    ) -> Result<DecodedAudioTrack> {
        let map_spec = format!("0:a:{track_index}");
        let max_decode_secs = (MAX_PREVIEW_AUDIO_SECS + 1).to_string();
        let rate_str = PREVIEW_AUDIO_SAMPLE_RATE.to_string();
        let channels_str = PREVIEW_AUDIO_CHANNELS.to_string();

        let ffmpeg = cliprs_common::find_ffmpeg().ok_or_else(|| {
            ClipError::Editor(
                "ffmpeg not found in CLIPRS_FFMPEG, app bundle, PATH, or Homebrew directories"
                    .to_string(),
            )
        })?;

        let mut cmd = Command::new(&ffmpeg);
        cliprs_common::force_english_locale(&mut cmd);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.args(["-nostdin", "-v", "error", "-i"])
            .arg(path)
            .args([
                "-map",
                &map_spec,
                "-vn",
                "-sn",
                "-dn",
                "-ar",
                &rate_str,
                "-ac",
                &channels_str,
                "-t",
                &max_decode_secs,
                "-f",
                "f32le",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| {
            ClipError::Editor(format!(
                "failed to spawn ffmpeg for audio track {track_index} decode: {e}"
            ))
        })?;

        let mut stdout = child.stdout.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            ClipError::Editor("ffmpeg audio decoder missing stdout pipe".to_string())
        })?;
        let stderr_handle = spawn_stderr_drainer(child.stderr.take());

        let mut samples: Vec<f32> = Vec::new();
        // Preserve MP4 edit-list (`elst`) start delay so delayed tracks (e.g. VoiceChat) stay
        // phase-aligned with track 0 and video frames.
        if leading_delay_us > 0 {
            let delay_frames = ((leading_delay_us as u128 * u128::from(PREVIEW_AUDIO_SAMPLE_RATE)
                + 500_000)
                / 1_000_000)
                .min(MAX_PREVIEW_AUDIO_FRAMES as u128) as usize;
            samples.resize(delay_frames * usize::from(PREVIEW_AUDIO_CHANNELS), 0.0);
        }

        let mut truncated = false;
        let mut raw_buf = [0u8; 64 * 1024];
        let mut leftover = [0u8; 4];
        let mut leftover_len = 0usize;

        let read_result: Result<()> = (|| {
            loop {
                let n = match stdout.read(&mut raw_buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) => {
                        return Err(ClipError::Editor(format!(
                            "error reading decoded PCM for audio track {track_index}: {err}"
                        )));
                    }
                };

                let mut offset = 0usize;
                if leftover_len > 0 {
                    let needed = 4 - leftover_len;
                    let take = needed.min(n);
                    leftover[leftover_len..leftover_len + take].copy_from_slice(&raw_buf[..take]);
                    leftover_len += take;
                    offset += take;
                    if leftover_len == 4 {
                        if samples.len() < MAX_PREVIEW_AUDIO_SAMPLES {
                            samples.push(f32::from_le_bytes(leftover));
                        } else {
                            truncated = true;
                            break;
                        }
                        leftover_len = 0;
                    }
                }

                let body = &raw_buf[offset..n];
                let (chunks, rem) = body.as_chunks::<4>();
                let remaining = MAX_PREVIEW_AUDIO_SAMPLES.saturating_sub(samples.len());
                let take = chunks.len().min(remaining);
                samples.reserve(take);
                for bytes in &chunks[..take] {
                    samples.push(f32::from_le_bytes(*bytes));
                }
                if chunks.len() > remaining {
                    truncated = true;
                    break;
                }

                if !rem.is_empty() {
                    if samples.len() >= MAX_PREVIEW_AUDIO_SAMPLES {
                        truncated = true;
                        break;
                    }
                    leftover[..rem.len()].copy_from_slice(rem);
                    leftover_len = rem.len();
                }
            }
            Ok(())
        })();

        drop(stdout);
        if truncated || read_result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait();
        let stderr_bytes = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        read_result?;

        if !truncated {
            let st = status.map_err(|e| {
                ClipError::Editor(format!(
                    "failed waiting on ffmpeg audio track {track_index}: {e}"
                ))
            })?;
            if !st.success() {
                let stderr = String::from_utf8_lossy(&stderr_bytes);
                return Err(ClipError::Editor(format!(
                    "ffmpeg audio track {track_index} decode failed ({st}): {}",
                    stderr.trim()
                )));
            }
        }

        // Guarantee stereo frame alignment.
        let aligned = samples.len() & !1;
        samples.truncate(aligned);

        Ok(DecodedAudioTrack {
            track_index,
            sample_rate: PREVIEW_AUDIO_SAMPLE_RATE,
            channels: PREVIEW_AUDIO_CHANNELS,
            samples,
            truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}
    fn assert_send_sync<T: Send + Sync>() {}

    fn synthetic_track(track_index: usize, frames: &[(f32, f32)]) -> DecodedAudioTrack {
        let mut samples = Vec::with_capacity(frames.len() * 2);
        for &(l, r) in frames {
            samples.push(l);
            samples.push(r);
        }
        DecodedAudioTrack {
            track_index,
            sample_rate: PREVIEW_AUDIO_SAMPLE_RATE,
            channels: PREVIEW_AUDIO_CHANNELS,
            samples,
            truncated: false,
        }
    }

    #[test]
    fn playback_types_satisfy_thread_safety_bounds() {
        assert_send::<ContinuousVideoDecoder>();
        assert_send_sync::<TimedPreviewFrame>();
        assert_send_sync::<DecodedAudioTrack>();
        assert_send_sync::<DecodedAudioTracks>();
        assert_send_sync::<AudioPreviewMixer>();
    }

    #[test]
    fn soft_clip_is_transparent_below_knee_and_strictly_bounded() {
        for &v in &[-0.8, -0.5, -0.1, 0.0, 0.25, 0.799, 0.8] {
            assert!(
                (soft_clip(v) - v).abs() < 1e-6,
                "soft_clip({v}) should be identity inside linear knee"
            );
        }

        // Strict monotonicity in the compression region, and non-decreasing saturation in [-1.0, 1.0]
        // under extreme multi-track overdrive.
        let mut prev = soft_clip(0.8);
        for &overdrive in &[0.9, 1.0, 1.2, 1.5, 2.0] {
            let pos = soft_clip(overdrive);
            let neg = soft_clip(-overdrive);
            assert!(
                pos > prev,
                "soft_clip must strictly increase in compression region ({overdrive}: {pos} <= {prev})"
            );
            assert!(pos <= 1.0, "soft_clip({overdrive}) exceeded +1.0: {pos}");
            assert!(
                (pos + neg).abs() < 1e-6,
                "soft_clip must be odd-symmetric around 0"
            );
            prev = pos;
        }
        for &extreme in &[6.0, 50.0] {
            let pos = soft_clip(extreme);
            let neg = soft_clip(-extreme);
            assert!(pos >= prev && pos <= 1.0);
            assert!((pos + neg).abs() < 1e-6);
            prev = pos;
        }

        assert_eq!(soft_clip(f32::NAN), 0.0);
        assert_eq!(soft_clip(f32::INFINITY), 1.0);
        assert_eq!(soft_clip(f32::NEG_INFINITY), -1.0);
    }

    #[test]
    fn mixer_sums_multiple_tracks_with_gain_mute_and_soft_clipping() {
        // Track 0: 4 frames of (0.20, -0.10)
        // Track 1: 4 frames of (0.15,  0.30)
        // Track 2: 2 frames of (0.60, -0.60) (shorter track tests graceful zero-padding)
        let decoded = DecodedAudioTracks::new(vec![
            synthetic_track(0, &[(0.20, -0.10); 4]),
            synthetic_track(1, &[(0.15, 0.30); 4]),
            synthetic_track(2, &[(0.60, -0.60); 2]),
        ]);
        let mixer = AudioPreviewMixer::new(decoded);
        assert_eq!(mixer.track_count(), 3);
        assert_eq!(mixer.total_frames(), 4);

        // 1. Gain scaling across all 3 tracks (gains: 1.5, 0.5, 0.25 -> inside linear knee):
        // Frame 0..2: L = 0.20*1.5 + 0.15*0.5 + 0.60*0.25 = 0.30 + 0.075 + 0.15 = 0.525
        //             R = -0.10*1.5 + 0.30*0.5 - 0.60*0.25 = -0.15 + 0.15 - 0.15 = -0.15
        // Frame 2..4 (track 2 ended):
        //             L = 0.30 + 0.075 = 0.375
        //             R = -0.15 + 0.15 = 0.0
        let mut out = vec![99.0f32; 5 * 2]; // 5 frames requested > 4 available -> frame 4 silent
        let mixed = mixer.mix_window(0, &mut out, &[1.5, 0.5, 0.25], &[false, false, false]);
        assert_eq!(mixed, 4);
        for f in 0..2 {
            assert!((out[f * 2] - 0.525).abs() < 1e-5);
            assert!((out[f * 2 + 1] - (-0.15)).abs() < 1e-5);
        }
        for f in 2..4 {
            assert!((out[f * 2] - 0.375).abs() < 1e-5);
            assert!(out[f * 2 + 1].abs() < 1e-5);
        }
        // Past clip EOF must be clean silence (0.0), not stale buffer contents.
        assert_eq!(out[8], 0.0);
        assert_eq!(out[9], 0.0);

        // 2. Per-track muting: mute track 0 and track 2 -> only track 1 at gain 2.0 remains.
        let mut muted_out = vec![0.0f32; 4 * 2];
        let mixed = mixer.mix_window(0, &mut muted_out, &[2.0, 2.0, 2.0], &[true, false, true]);
        assert_eq!(mixed, 4);
        for f in 0..4 {
            assert!((muted_out[f * 2] - 0.30).abs() < 1e-5);
            assert!((muted_out[f * 2 + 1] - 0.60).abs() < 1e-5);
        }

        // 3. Soft clipping under 200% multi-track overdrive (sum = 0.20*2 + 0.15*2 + 0.60*2 = 1.90).
        // Gains above 2.0 are also safely clamped to 2.0.
        let mut hot_out = vec![0.0f32; 2 * 2];
        let mixed = mixer.mix_window(0, &mut hot_out, &[5.0, 2.0, 2.0], &[false, false, false]);
        assert_eq!(mixed, 2);
        let expected_hot_l = soft_clip(0.20 * 2.0 + 0.15 * 2.0 + 0.60 * 2.0);
        assert!(expected_hot_l > SOFT_CLIP_KNEE && expected_hot_l < 1.0);
        assert!((hot_out[0] - expected_hot_l).abs() < 1e-5);
        assert!(hot_out[1].abs() <= 1.0);

        // 4. All tracks muted -> clean silence.
        let mut silent_out = vec![1.0f32; 4 * 2];
        let mixed = mixer.mix_window(0, &mut silent_out, &[1.0, 1.0, 1.0], &[true, true, true]);
        assert_eq!(mixed, 4);
        assert!(silent_out.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn mixer_supports_instant_seek_and_seamless_trim_loop_wrap() {
        // 10 frames where frame `i` has distinct L = (i + 1) * 0.05, R = -(i + 1) * 0.05.
        let frames: Vec<(f32, f32)> = (0..10)
            .map(|i| {
                let v = (i as f32 + 1.0) * 0.05;
                (v, -v)
            })
            .collect();
        let mixer =
            AudioPreviewMixer::new(DecodedAudioTracks::new(vec![synthetic_track(0, &frames)]));

        // Instant seek via timestamp conversion (10 frames at 48 kHz -> frame 5 = 5/48000 s).
        let seek_frame = mixer.frame_for_timestamp(5.0 / f64::from(PREVIEW_AUDIO_SAMPLE_RATE));
        assert_eq!(seek_frame, 5);
        let mut seek_out = vec![0.0f32; 2 * 2];
        assert_eq!(
            mixer.mix_window(seek_frame, &mut seek_out, &[1.0], &[false]),
            2
        );
        assert!((seek_out[0] - 0.30).abs() < 1e-5); // frame 5 -> 6 * 0.05 = 0.30
        assert!((seek_out[2] - 0.35).abs() < 1e-5); // frame 6 -> 7 * 0.05 = 0.35

        // Seamless loop wrap over trim range [frame 2, frame 6) starting at frame 4 for 7 frames:
        // Expected frame sequence: 4, 5, 2, 3, 4, 5, 2 -> next cursor = 3!
        let mut loop_out = vec![0.0f32; 7 * 2];
        let (written, next_cursor) =
            mixer.mix_window_in_range(4, &mut loop_out, &[1.0], &[false], 2, 6, true);
        assert_eq!(written, 7);
        assert_eq!(next_cursor, 3);
        let expected_seq = [4usize, 5, 2, 3, 4, 5, 2];
        for (slot, &frame_idx) in expected_seq.iter().enumerate() {
            let expected_l = (frame_idx as f32 + 1.0) * 0.05;
            assert!(
                (loop_out[slot * 2] - expected_l).abs() < 1e-5,
                "slot {slot}: got {}, expected {expected_l}",
                loop_out[slot * 2]
            );
            assert!((loop_out[slot * 2 + 1] + expected_l).abs() < 1e-5);
        }

        // Seconds-based `mix_window_looped` matches exact frame range behavior.
        let sr = f64::from(PREVIEW_AUDIO_SAMPLE_RATE);
        let mut sec_out = vec![0.0f32; 7 * 2];
        let (sec_written, sec_next) =
            mixer.mix_window_looped(4, &mut sec_out, &[1.0], &[false], 2.0 / sr, 6.0 / sr, true);
        assert_eq!(sec_written, 7);
        assert_eq!(sec_next, 3);
        assert_eq!(sec_out, loop_out);

        // Non-looping trim range stops cleanly at range_end and pads tail with silence.
        let mut once_out = vec![1.0f32; 5 * 2];
        let (once_written, once_next) =
            mixer.mix_window_in_range(4, &mut once_out, &[1.0], &[false], 2, 6, false);
        assert_eq!(once_written, 2);
        assert_eq!(once_next, 6);
        assert!((once_out[0] - 0.25).abs() < 1e-5); // frame 4
        assert!((once_out[2] - 0.30).abs() < 1e-5); // frame 5
        assert!(once_out[4..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn decoder_validates_arguments_and_missing_paths() {
        let missing = Path::new("/nonexistent/cliprs_missing_playback_test.mp4");
        assert!(ContinuousVideoDecoder::open(missing, -1.0, 960, 30.0).is_err());
        assert!(ContinuousVideoDecoder::open(missing, f64::NAN, 960, 30.0).is_err());
        assert!(ContinuousVideoDecoder::open(missing, 0.0, 1, 30.0).is_err());
        assert!(ContinuousVideoDecoder::open(missing, 0.0, 960, 0.0).is_err());
        assert!(ContinuousVideoDecoder::open(missing, 0.0, 960, f32::INFINITY).is_err());
        assert!(ContinuousVideoDecoder::open(missing, 0.0, 960, 30.0).is_err());
        assert!(decode_clip_audio_tracks(missing).is_err());
    }

    #[test]
    fn compute_preview_dimensions_preserves_aspect_without_upscaling() {
        assert_eq!(
            compute_preview_dimensions(1920, 1080, 960).unwrap(),
            (960, 540)
        );
        assert_eq!(
            compute_preview_dimensions(640, 360, 960).unwrap(),
            (640, 360)
        );
        assert_eq!(
            compute_preview_dimensions(2560, 1440, 961).unwrap(),
            (960, 540)
        );
        assert!(compute_preview_dimensions(1, 1080, 960).is_err());
    }

    #[test]
    fn stereo_resampler_normalizes_44_1khz_mono_chunked_and_caps_cleanly() {
        // 1. 44.1 kHz mono linear ramp (1.0s = 44_100 samples), pushed in arbitrary small chunks,
        //    must match single-shot resampling seamlessly and produce ~48_000 stereo frames with L == R.
        let mono_44k: Vec<f32> = (0..44_100).map(|i| (i as f32) / 44_100.0).collect();

        let mut single_shot = StereoResampler48k::new(44_100, 1);
        let mut out_single = Vec::new();
        assert!(!single_shot.push_interleaved(
            &mono_44k,
            &mut out_single,
            MAX_PREVIEW_AUDIO_SAMPLES
        ));
        single_shot.finish(&mut out_single, MAX_PREVIEW_AUDIO_SAMPLES);

        let mut chunked = StereoResampler48k::new(44_100, 1);
        let mut out_chunked = Vec::new();
        for chunk in mono_44k.chunks(1_024) {
            assert!(!chunked.push_interleaved(chunk, &mut out_chunked, MAX_PREVIEW_AUDIO_SAMPLES));
        }
        chunked.finish(&mut out_chunked, MAX_PREVIEW_AUDIO_SAMPLES);

        assert_eq!(out_single.len(), out_chunked.len());
        let out_frames = out_chunked.len() / 2;
        assert!(
            (47_998..=48_002).contains(&out_frames),
            "expected ~48000 stereo frames, got {out_frames}"
        );
        for (a, b) in out_single.iter().zip(out_chunked.iter()) {
            assert!((a - b).abs() < 1e-5, "chunk boundary mismatch: {a} vs {b}");
        }
        for pair in out_chunked.as_chunks::<2>().0 {
            assert_eq!(
                pair[0], pair[1],
                "mono input must duplicate identically to L and R"
            );
        }
        // Midpoint at frame 24_000 (~0.5s) should interpolate closely to 0.5.
        assert!((out_chunked[24_000 * 2] - 0.5).abs() < 1e-3);

        // 2. 48 kHz stereo pass-through is bit-exact.
        let stereo_48k = vec![0.1, -0.2, 0.3, -0.4, 0.5, -0.6];
        let mut passthrough = StereoResampler48k::new(48_000, 2);
        let mut out_pt = Vec::new();
        assert!(!passthrough.push_interleaved(&stereo_48k, &mut out_pt, MAX_PREVIEW_AUDIO_SAMPLES));
        passthrough.finish(&mut out_pt, MAX_PREVIEW_AUDIO_SAMPLES);
        assert_eq!(out_pt, stereo_48k);

        // 3. 96 kHz 6-channel input downsamples to 48 kHz front-L/R stereo and honors sample cap.
        let mut surround_96k = Vec::new();
        for i in 0..200 {
            let v = i as f32 * 0.001;
            surround_96k.extend_from_slice(&[v, -v, 0.99, 0.99, 0.99, 0.99]);
        }
        let mut capped = StereoResampler48k::new(96_000, 6);
        let mut out_capped = Vec::new();
        assert!(capped.push_interleaved(&surround_96k, &mut out_capped, 20));
        assert_eq!(out_capped.len(), 20);
        for pair in out_capped.as_chunks::<2>().0 {
            assert!((pair[0] + pair[1]).abs() < 1e-6);
        }
    }

    fn ffmpeg_available() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn split_adts_frames_test(stream: &[u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        let mut pos = 0usize;
        while pos + 7 <= stream.len() {
            if stream[pos] != 0xFF || (stream[pos + 1] & 0xF6) != 0xF0 {
                pos += 1;
                continue;
            }
            let frame_len = ((usize::from(stream[pos + 3] & 0x03)) << 11)
                | (usize::from(stream[pos + 4]) << 3)
                | (usize::from(stream[pos + 5] & 0xE0) >> 5);
            if frame_len < 7 || pos + frame_len > stream.len() {
                break;
            }
            frames.push(stream[pos..pos + frame_len].to_vec());
            pos += frame_len;
        }
        frames
    }

    fn group_h264_aus_test(bitstream: &[u8]) -> Vec<(bool, Vec<u8>)> {
        let nals = cliprs_buffer::bitstream::split_annex_b_nals(bitstream);
        let mut aus = Vec::new();
        let mut current = Vec::new();
        for nal in nals {
            let nal_type = nal[0] & 0x1F;
            current.extend_from_slice(&[0, 0, 0, 1]);
            current.extend_from_slice(nal);
            if (1..=5).contains(&nal_type) {
                aus.push((nal_type == 5, std::mem::take(&mut current)));
            }
        }
        aus
    }

    fn generate_test_multitrack_mp4(path: &Path, include_audio: bool) {
        use bytes::Bytes;
        use cliprs_buffer::{write_mp4_to_file, ReplayRingBuffer};
        use cliprs_common::{
            AudioCodec, AudioTrackKind, BufferConfig, EncodedAudioPacket, EncodedVideoPacket,
            VideoCodec,
        };
        use std::process::Command;

        let duration_secs = 2u32;
        let width = 640u32;
        let height = 360u32;
        let fps = 30u32;

        let vid_out = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=duration=2:size=640x360:rate=30",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "30",
                "-keyint_min",
                "30",
                "-sc_threshold",
                "0",
                "-bf",
                "0",
                "-f",
                "h264",
                "pipe:1",
            ])
            .output()
            .expect("generate H.264 stream");
        assert!(
            vid_out.status.success(),
            "ffmpeg video failed: {}",
            String::from_utf8_lossy(&vid_out.stderr)
        );
        let video_aus = group_h264_aus_test(&vid_out.stdout);
        assert_eq!(video_aus.len(), (duration_secs * fps) as usize);

        let ring = ReplayRingBuffer::new(BufferConfig {
            duration_secs: 10,
            max_memory_mb: 64,
            pre_roll_margin_secs: 0,
        });

        for (idx, (is_keyframe, au_bytes)) in video_aus.into_iter().enumerate() {
            let pts = (idx as i64 * 1_000_000) / i64::from(fps);
            let next_pts = ((idx as i64 + 1) * 1_000_000) / i64::from(fps);
            ring.push_video(EncodedVideoPacket {
                pts_us: pts,
                dts_us: pts,
                duration_us: (next_pts - pts) as u64,
                is_keyframe,
                codec: VideoCodec::H264,
                width,
                height,
                data: Bytes::from(au_bytes),
                codec_config: None,
            });
        }

        if include_audio {
            let gen_aac = |freq: u32| -> Vec<Vec<u8>> {
                let src = format!("sine=frequency={freq}:sample_rate=48000:duration=2");
                let out = Command::new("ffmpeg")
                    .args([
                        "-v", "error", "-f", "lavfi", "-i", &src, "-ac", "2", "-c:a", "aac",
                        "-b:a", "128k", "-f", "adts", "pipe:1",
                    ])
                    .output()
                    .expect("generate AAC stream");
                assert!(out.status.success(), "ffmpeg AAC failed");
                split_adts_frames_test(&out.stdout)
            };

            let tracks = [
                (1u8, AudioTrackKind::GameSystem, 440u32, 0i64),
                (2u8, AudioTrackKind::Microphone, 660u32, 0i64),
                (3u8, AudioTrackKind::VoiceChat, 880u32, 200_000i64),
            ];
            for (track_id, kind, freq, delay_us) in tracks {
                for (idx, frame) in gen_aac(freq).into_iter().enumerate() {
                    let pts = delay_us + (idx as i64 * 1_024 * 1_000_000) / 48_000;
                    if pts >= i64::from(duration_secs) * 1_000_000 {
                        break;
                    }
                    ring.push_audio(EncodedAudioPacket {
                        track_id,
                        kind,
                        pts_us: pts,
                        duration_us: 21_333,
                        sample_rate: 48_000,
                        channels: 2,
                        codec: AudioCodec::Aac,
                        data: Bytes::from(frame),
                        audio_specific_config: None,
                    });
                }
            }
        }

        let snap = ring
            .snapshot_with_tag(None, Some("PlaybackTest".to_string()))
            .expect("snapshot playback test clip");
        write_mp4_to_file(&snap, path).expect("mux playback test MP4");
    }

    fn rms_window_secs(track: &DecodedAudioTrack, start_secs: f64, end_secs: f64) -> f32 {
        let sr = f64::from(track.sample_rate);
        let ch = usize::from(track.channels);
        let start_idx = ((start_secs * sr).round() as usize * ch).min(track.samples.len());
        let end_idx = ((end_secs * sr).round() as usize * ch).min(track.samples.len());
        if end_idx <= start_idx {
            return 0.0;
        }
        let slice = &track.samples[start_idx..end_idx];
        let sum_sq: f64 = slice.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum_sq / slice.len() as f64).sqrt() as f32
    }

    #[test]
    fn live_continuous_video_and_multitrack_audio_decode_on_real_mp4() {
        if !ffmpeg_available() {
            return;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let clip_path = dir.path().join("live_multitrack.mp4");
        generate_test_multitrack_mp4(&clip_path, true);

        // 1. ContinuousVideoDecoder from 0.0s at 15fps downscaled to 320px width.
        let mut decoder = ContinuousVideoDecoder::open(&clip_path, 0.0, 320, 15.0)
            .expect("open continuous decoder");
        assert_eq!(decoder.dimensions(), (320, 180));
        assert!((decoder.effective_fps() - 15.0).abs() < 0.25);

        let mut frames = Vec::new();
        while let Some(timed) = decoder.next_frame().expect("decode next frame") {
            assert_eq!(timed.frame.width, 320);
            assert_eq!(timed.frame.height, 180);
            assert_eq!(timed.frame.rgba.len(), 320 * 180 * 4);
            if let Some(prev) = frames.last() {
                let prev: &TimedPreviewFrame = prev;
                assert!(
                    timed.timestamp_secs > prev.timestamp_secs,
                    "timestamps must strictly advance ({} <= {})",
                    timed.timestamp_secs,
                    prev.timestamp_secs
                );
            }
            frames.push(timed);
        }
        // Subsequent calls after EOF stay cleanly `Ok(None)`.
        assert!(decoder.next_frame().expect("post-eof").is_none());
        assert!(
            (24..=34).contains(&frames.len()),
            "expected ~30 frames for 2s @ 15fps, got {}",
            frames.len()
        );
        assert_ne!(
            frames[0].frame.rgba,
            frames[frames.len() / 2].frame.rgba,
            "sequential frames must show distinct video content"
        );

        // 2. ContinuousVideoDecoder seeking mid-clip (0.5s @ 30fps) + early Drop cleanup.
        {
            let mut mid_dec = ContinuousVideoDecoder::open(&clip_path, 0.5, 320, 30.0)
                .expect("open mid-clip decoder");
            assert_eq!(mid_dec.dimensions(), (320, 180));
            let first = mid_dec
                .next_frame()
                .expect("first mid frame")
                .expect("expected mid-clip frame");
            assert!(
                first.timestamp_secs >= 0.45,
                "mid-clip timestamp should start near 0.5s, got {}",
                first.timestamp_secs
            );
            let second = mid_dec
                .next_frame()
                .expect("second mid frame")
                .expect("expected second mid-clip frame");
            assert!(second.timestamp_secs > first.timestamp_secs);
            // Drop `mid_dec` early while stream still has remaining frames (verifies clean kill/wait).
        }

        // 3. Multi-track 48 kHz stereo PCM audio decode + live mixing.
        let decoded_audio = decode_clip_audio_tracks(&clip_path).expect("decode multi-track audio");
        assert_eq!(decoded_audio.sample_rate, PREVIEW_AUDIO_SAMPLE_RATE);
        assert_eq!(decoded_audio.channels, PREVIEW_AUDIO_CHANNELS);
        assert_eq!(decoded_audio.track_count(), 3);

        for (idx, track) in decoded_audio.tracks.iter().enumerate() {
            assert_eq!(track.track_index, idx);
            assert_eq!(track.sample_rate, 48_000);
            assert_eq!(track.channels, 2);
            assert!(!track.truncated);
            assert_eq!(track.samples.len() % 2, 0);
            assert!(
                (1.7..=2.3).contains(&track.duration_secs()),
                "track {idx} unexpected duration: {}s",
                track.duration_secs()
            );
            let mid_rms = rms_window_secs(track, 0.5, 1.0);
            assert!(
                mid_rms > 0.05,
                "track {idx} should contain audible tone at 0.5..1.0s (rms={mid_rms})"
            );
        }

        // Track 2 (VoiceChat) has a 200ms MP4 edit-list start delay -> silent at 0.0..0.15s,
        // active by 0.4..0.8s.
        let delayed_lead_rms = rms_window_secs(&decoded_audio.tracks[2], 0.0, 0.15);
        assert!(
            delayed_lead_rms < 0.01,
            "delayed track 2 should be silent during 200ms edit-list lead-in (rms={delayed_lead_rms})"
        );

        let mixer = decoded_audio.into_mixer();
        let seek_frame = mixer.frame_for_timestamp(0.99);
        let mut loop_buf = vec![0.0f32; 2048 * 2];
        let (written, next_frame) = mixer.mix_window_looped(
            seek_frame,
            &mut loop_buf,
            &[1.0, 1.25, 0.8],
            &[false, false, false],
            0.5,
            1.0,
            true,
        );
        assert_eq!(written, 2048);
        assert!(next_frame >= mixer.frame_for_timestamp(0.5));
        assert!(next_frame < mixer.frame_for_timestamp(1.0));
        assert!(loop_buf.iter().all(|&s| s.is_finite() && s.abs() <= 1.0));
        assert!(
            loop_buf.iter().any(|&s| s.abs() > 0.05),
            "mixed audio buffer should contain active audio signal"
        );

        // 4. Silent video-only MP4 decodes cleanly to zero audio tracks.
        let silent_path = dir.path().join("silent_only.mp4");
        generate_test_multitrack_mp4(&silent_path, false);
        let silent_audio = decode_clip_audio_tracks(&silent_path).expect("decode silent clip");
        assert!(silent_audio.is_empty());
        assert_eq!(silent_audio.total_frames(), 0);
    }
}
