//! GOP-aligned in-memory replay ring buffer and pure-Rust ISO BMFF multi-track MP4 muxer.
//!
//! Guarantees zero disk writes during continuous replay buffering; disk I/O occurs only
//! on an asynchronous background thread (`cliprs-muxer`) when the user saves a clip.

pub mod bitstream;
pub mod exporter;
pub mod mp4_muxer;
pub mod ring;
pub mod storage;
pub mod webm_muxer;

pub use cliprs_common::{
    AudioCodec, AudioTrackInfo, AudioTrackKind, BufferConfig, ClipError, ClipMetadata,
    EncodedAudioPacket, EncodedVideoPacket, MediaPacket, Result, VideoCodec,
};

pub use exporter::{
    build_clip_metadata, ClipExporter, ExportJob, ExportReport, DEFAULT_EXPORT_MAX_INFLIGHT_BYTES,
    DEFAULT_EXPORT_QUEUE_CAPACITY,
};
pub use mp4_muxer::{
    audio_handler_name, write_mp4_to_file, write_mp4_to_writer, MuxStats, MOVIE_TIMESCALE,
    VIDEO_TIMESCALE,
};
pub use ring::{
    AudioTrackSnapshot, BufferStats, ClipSnapshot, GopBucket, PushOutcome, ReplayRingBuffer,
    TimestampPolicy,
};
pub use storage::{
    clip_paths_oldest_first, is_counted_clip_file, measure_library_bytes, StorageDecision,
    StorageEnforcement, StorageManager, StorageReservation,
};
pub use webm_muxer::write_webm_to_file;

#[cfg(test)]
mod tests;
