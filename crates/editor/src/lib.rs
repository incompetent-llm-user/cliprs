//! Non-destructive clip editor for `cliprs`:
//! - [`demux`]: Pure-Rust ISO BMFF MP4 demuxer and clip prober (zero FFmpeg dependency).
//! - [`trim`]: Instant lossless keyframe-aligned trimmer (`< 100 ms`) and optional precise-boundary trimmer.
//! - [`compress`]: Target-size Discord bitrate calculator (`calculate_compression_plan`) and
//!   native Windows Media Foundation / cross-platform two-pass VBR transcoding engine.
//! - [`thumbnail`]: Thumbnail PNG and scrubbable `egui` RGBA preview frame extraction.
//! - [`playback`]: Persistent continuous video preview decoding and real-time multi-track
//!   audio preview mixing.
//! - [`codec_support`]: Playback codec compatibility checks that warn when a clip uses a
//!   codec the current system cannot decode (e.g. HEVC without HEVC Video Extensions).

pub mod codec_support;
pub mod compress;
pub mod demux;
pub mod playback;
pub mod thumbnail;
pub mod trim;
pub mod webm_probe;

#[cfg(target_os = "windows")]
mod windows_mf;

#[cfg(test)]
mod tests;

pub use cliprs_common::{AudioTrackInfo, ClipError, ClipMetadata, Result, VideoCodec};

pub use codec_support::{
    check_clip_playback_compatibility, explain_decode_error, explain_decode_error_with_probe,
    media_decode_report, playback_support_for, CodecPlaybackSupport, DecoderBackend,
    MediaDecodeReport,
};
pub use compress::{
    calculate_compression_plan, compress_for_target, CompressOptions, CompressReport,
    CompressionPlan, CompressionTarget, BYTES_PER_MB, DISCORD_FREE_TARGET_MB,
    DISCORD_NITRO_BASIC_TARGET_MB,
};
pub use demux::{
    parse_mp4, parse_mp4_reader, probe_clip, ClipProbe, DemuxedAudioTrack, DemuxedMp4,
    DemuxedSample, DemuxedVideoTrack, EditListEntry,
};
pub use playback::{
    decode_clip_audio_tracks, soft_clip, AudioPreviewMixer, ContinuousVideoDecoder,
    DecodedAudioTrack, DecodedAudioTracks, TimedPreviewFrame, MAX_PREVIEW_AUDIO_SECS,
    PREVIEW_AUDIO_CHANNELS, PREVIEW_AUDIO_SAMPLE_RATE,
};
pub use thumbnail::{extract_preview_frame_rgba, extract_thumbnail, PreviewFrame};
pub use trim::{trim_clip, trim_clip_lossless, trim_clip_precise, TrimOptions, TrimReport};
