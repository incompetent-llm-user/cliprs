use std::time::Duration;

use bytes::Bytes;

use crate::config::{AudioTrackSettings, CaptureConfig, EncoderConfig};
use crate::error::Result;
use crate::frame::CapturedFrame;
use crate::media::{
    AudioCodec, AudioPcmFrame, AudioTrackKind, EncodedAudioPacket, EncodedVideoPacket, VideoCodec,
};

/// Platform-agnostic video capture source (e.g. Windows Graphics Capture, synthetic test pattern,
/// or future macOS ScreenCaptureKit / Linux PipeWire backends).
pub trait CaptureBackend: Send {
    /// Human-readable backend identifier (e.g. `"wgc-d3d11"`, `"test-pattern"`).
    fn name(&self) -> &str;

    /// Initialize capture resources and begin producing frames.
    fn start(&mut self, config: &CaptureConfig) -> Result<()>;

    /// Pull the next captured video frame, waiting up to `timeout`.
    /// Returns `Ok(None)` when no new frame arrived before `timeout`.
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>>;

    /// Stop capture and release OS/GPU resources.
    fn stop(&mut self) -> Result<()>;

    /// Whether the backend is currently actively capturing.
    fn is_running(&self) -> bool;

    /// Optional name of the currently captured game/window for clip tagging.
    fn current_target_name(&self) -> Option<String> {
        None
    }
}

/// Platform-agnostic video encoder (e.g. Media Foundation hardware MFT for NVENC/AMF/QuickSync,
/// or cross-platform software/test encoder).
pub trait VideoEncoder: Send {
    /// Human-readable encoder identifier (e.g. `"mf-h264-nvenc"`, `"software-h264"`).
    fn name(&self) -> &str;

    /// Output video codec.
    fn codec(&self) -> VideoCodec;

    /// `true` when backed by dedicated GPU/ASIC hardware encoding.
    fn is_hardware(&self) -> bool;

    /// Configure the encoder for the given stream geometry, frame rate, and bitrate parameters.
    fn init(&mut self, width: u32, height: u32, fps: u32, config: &EncoderConfig) -> Result<()>;

    /// Encode a single captured video frame, returning zero or more completed compressed packets.
    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedVideoPacket>>;

    /// Drain all buffered frames from the encoder pipeline at stream end.
    fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>>;

    /// Hint the encoder to emit an IDR keyframe on the next encoded frame.
    fn request_keyframe(&mut self) -> Result<()> {
        Ok(())
    }

    /// Optional codec parameter sets (e.g. SPS/PPS or avcC/hvcC) once initialized.
    fn codec_config(&self) -> Option<Bytes> {
        None
    }

    /// User-facing notice when the encoder fell back to a lower tier than the
    /// configuration requested (e.g. software encoding because no hardware encoder
    /// supports the selected codec on this system).
    ///
    /// Populated during [`VideoEncoder::init`]; `None` when the requested tier was
    /// honored. Intended for log warnings and UI toast notifications.
    fn fallback_notice(&self) -> Option<&str> {
        None
    }
}

/// Platform-agnostic audio capture source (e.g. WASAPI loopback, WASAPI process loopback,
/// WASAPI microphone capture, or synthetic test audio).
pub trait AudioCaptureBackend: Send {
    /// Human-readable backend identifier (e.g. `"wasapi-loopback"`, `"wasapi-mic"`).
    fn name(&self) -> &str;

    /// Logical track kind captured by this source.
    fn track_kind(&self) -> AudioTrackKind;

    /// 1-based track ID assigned to emitted [`AudioPcmFrame`]s.
    fn track_id(&self) -> u8;

    /// Open the audio device/session and start streaming PCM frames.
    fn start(
        &mut self,
        sample_rate: u32,
        channels: u16,
        settings: &AudioTrackSettings,
    ) -> Result<()>;

    /// Pull the next interleaved float32 PCM frame, waiting up to `timeout`.
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<AudioPcmFrame>>;

    /// Stop streaming and release the audio session.
    fn stop(&mut self) -> Result<()>;

    /// Whether capture is currently active.
    fn is_running(&self) -> bool;
}

/// Platform-agnostic audio encoder (e.g. Media Foundation AAC-LC MFT or cross-platform AAC/PCM).
pub trait AudioEncoder: Send {
    /// Human-readable encoder identifier.
    fn name(&self) -> &str;

    /// Output audio codec.
    fn codec(&self) -> AudioCodec;

    /// Initialize encoder state for a specific track format and target bitrate.
    fn init(
        &mut self,
        track_id: u8,
        kind: AudioTrackKind,
        sample_rate: u32,
        channels: u16,
        bitrate_kbps: u32,
    ) -> Result<()>;

    /// Encode an incoming PCM frame, returning zero or more completed audio packets.
    fn encode(&mut self, frame: &AudioPcmFrame) -> Result<Vec<EncodedAudioPacket>>;

    /// Drain remaining buffered PCM samples at stream end.
    fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>>;

    /// Optional ISO 14496-3 `AudioSpecificConfig` bytes once initialized.
    fn audio_specific_config(&self) -> Option<Bytes> {
        None
    }
}
