use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread;

use bytes::Bytes;
use cliprs_common::{
    AudioCodec, AudioTrackKind, BufferConfig, EncodedAudioPacket, EncodedVideoPacket, MediaPacket,
    VideoCodec,
};
use tempfile::tempdir;

use crate::bitstream::{
    build_opus_dops, split_annex_b_nals, strip_adts_header, synthesize_aac_lc_asc,
    H264ConfigCollector, HevcConfigCollector,
};
use crate::exporter::ClipExporter;
use crate::mp4_muxer::{
    audio_handler_name, write_mp4_internal, write_mp4_to_file, write_mp4_to_writer,
    MOVIE_TIMESCALE, VIDEO_TIMESCALE,
};
use crate::ring::{PushOutcome, ReplayRingBuffer, TimestampPolicy};

// Minimal synthetic Annex-B H.264 parameter sets (Baseline profile 0x42, compat 0xC0, level 3.1 0x1F)
const TEST_H264_SPS: &[u8] = &[0x67, 0x42, 0xC0, 0x1F, 0xD9, 0x00, 0xA0, 0x47, 0xFE, 0x88];
const TEST_H264_PPS: &[u8] = &[0x68, 0xCE, 0x38, 0x80];

// Minimal synthetic HEVC parameter sets (VPS=32, SPS=33, PPS=34)
const TEST_HEVC_VPS: &[u8] = &[0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0x00, 0x00];
const TEST_HEVC_SPS: &[u8] = &[
    0x42, 0x01, // NAL header (type = 33)
    0x01, // vps_id=0, max_sub_layers_minus1=0, temporal_id_nesting=1
    0x01, // profile_space=0, tier=0, profile_idc=1 (Main)
    0x60, 0x00, 0x00, 0x00, // profile_compatibility_flags
    0x90, 0x00, 0x00, 0x00, 0x00, 0x00, // constraint_indicator_flags
    0x78, // level_idc = 120 (4.0)
    0xA0, 0x02, 0x80, 0x80, // remaining stub RBSP
];
const TEST_HEVC_PPS: &[u8] = &[0x44, 0x01, 0xC1, 0x73, 0xD1, 0x89];

fn annex_b_h264_keyframe(payload_len: usize, inline_params: bool) -> Bytes {
    let mut buf = Vec::with_capacity(payload_len + 64);
    if inline_params {
        buf.extend_from_slice(&[0, 0, 0, 1]);
        buf.extend_from_slice(TEST_H264_SPS);
        buf.extend_from_slice(&[0, 0, 1]); // mix 3-byte start code intentionally
        buf.extend_from_slice(TEST_H264_PPS);
    }
    buf.extend_from_slice(&[0, 0, 0, 1, 0x65]); // IDR slice
    buf.resize(buf.len() + payload_len.max(8), 0xAB);
    Bytes::from(buf)
}

fn annex_b_h264_pframe(payload_len: usize, marker: u8) -> Bytes {
    let mut buf = Vec::with_capacity(payload_len + 8);
    buf.extend_from_slice(&[0, 0, 0, 1, 0x41]); // non-IDR slice
    buf.resize(buf.len() + payload_len.max(8), marker);
    Bytes::from(buf)
}

fn annex_b_h264_config() -> Bytes {
    let mut buf = Vec::new();
    buf.extend_from_slice(&[0, 0, 0, 1]);
    buf.extend_from_slice(TEST_H264_SPS);
    buf.extend_from_slice(&[0, 0, 0, 1]);
    buf.extend_from_slice(TEST_H264_PPS);
    Bytes::from(buf)
}

fn make_video_pkt(
    pts_us: i64,
    dts_us: i64,
    duration_us: u64,
    is_keyframe: bool,
    payload_len: usize,
    inline_params: bool,
    codec_config: Option<Bytes>,
) -> EncodedVideoPacket {
    EncodedVideoPacket {
        pts_us,
        dts_us,
        duration_us,
        is_keyframe,
        codec: VideoCodec::H264,
        width: 1920,
        height: 1080,
        data: if is_keyframe {
            annex_b_h264_keyframe(payload_len, inline_params)
        } else {
            annex_b_h264_pframe(payload_len, (pts_us as u8).wrapping_add(1))
        },
        codec_config,
    }
}

fn make_aac_pkt(
    track_id: u8,
    kind: AudioTrackKind,
    pts_us: i64,
    duration_us: u64,
    payload: Vec<u8>,
    asc: Option<Bytes>,
) -> EncodedAudioPacket {
    EncodedAudioPacket {
        track_id,
        kind,
        pts_us,
        duration_us,
        sample_rate: 48_000,
        channels: 2,
        codec: AudioCodec::Aac,
        data: Bytes::from(payload),
        audio_specific_config: asc,
    }
}

fn wrap_with_adts(raw_aac: &[u8]) -> Vec<u8> {
    let frame_len = raw_aac.len() + 7;
    // MPEG-4 (ID=0), Layer=0, protection_absent=1, profile=1 (AAC-LC - 1),
    // sampling_freq_idx=3 (48kHz), channel_cfg=2 (stereo)
    let mut out = Vec::with_capacity(frame_len);
    out.push(0xFF);
    out.push(0xF1);
    out.push((1u8 << 6) | (3u8 << 2));
    out.push((2u8 << 6) | (((frame_len >> 11) & 0x03) as u8));
    out.push(((frame_len >> 3) & 0xFF) as u8);
    out.push((((frame_len & 0x07) as u8) << 5) | 0x1F);
    out.push(0xFC);
    out.extend_from_slice(raw_aac);
    out
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn public_types_are_send_and_sync() {
    assert_send_sync::<ReplayRingBuffer>();
    assert_send_sync::<crate::ClipSnapshot>();
    assert_send_sync::<crate::BufferStats>();
    assert_send_sync::<crate::MuxStats>();
    assert_send_sync::<crate::ExportReport>();
    assert_send_sync::<ClipExporter>();
}

// ============================================================================
// 1. GOP Alignment Tests
// ============================================================================

#[test]
fn gop_alignment_drops_leading_pframes_and_slices_on_exact_idr() {
    let cfg = BufferConfig {
        duration_secs: 30,
        max_memory_mb: 64,
        pre_roll_margin_secs: 0,
    };
    let ring = ReplayRingBuffer::new(cfg);

    // Leading P-frames before the very first IDR must be discarded cleanly.
    for i in 0..5 {
        let ts = i * 33_333;
        let outcome = ring.push_video(make_video_pkt(ts, ts, 33_333, false, 64, false, None));
        assert_eq!(outcome, PushOutcome::DroppedPreKeyframe);
    }
    let stats = ring.stats();
    assert_eq!(stats.dropped_pre_keyframe, 5);
    assert_eq!(stats.gop_count, 0);
    assert_eq!(stats.video_packets, 0);
    assert!(ring.snapshot(None).is_err());

    // Push 6 GOPs of 2 seconds each (0s, 2s, 4s, 6s, 8s, 10s), 10 frames/sec (100ms per frame).
    // Attach codec_config ONLY to the first keyframe so we verify caching too.
    let frame_dur_us = 100_000i64;
    for gop in 0..6i64 {
        for f in 0..20i64 {
            let pts = (gop * 20 + f) * frame_dur_us;
            let is_idr = f == 0;
            let codec_cfg = if gop == 0 && f == 0 {
                Some(annex_b_h264_config())
            } else {
                None
            };
            let outcome = ring.push_video(make_video_pkt(
                pts,
                pts,
                frame_dur_us as u64,
                is_idr,
                128,
                false,
                codec_cfg,
            ));
            assert_eq!(outcome, PushOutcome::Accepted);
        }
    }

    let stats = ring.stats();
    assert_eq!(stats.gop_count, 6);
    assert_eq!(stats.video_packets, 120);
    assert_eq!(stats.buffered_duration_us, 12_000_000);

    // Request last 5 seconds -> latest_end = 12s, target = 7s -> latest IDR <= 7s is 6s!
    let snap_5s = ring.snapshot(Some(5)).expect("5s snapshot");
    assert!(snap_5s.video_packets[0].is_keyframe);
    assert_eq!(snap_5s.start_pts_us, 6_000_000);
    assert_eq!(snap_5s.video_packets[0].pts_us, 0);
    assert_eq!(snap_5s.video_packets[0].dts_us, 0);
    assert_eq!(snap_5s.duration_us, 6_000_000);
    assert_eq!(snap_5s.gop_count(), 3); // 6s, 8s, 10s
    assert!(
        snap_5s.video_codec_config.is_some(),
        "cached codec_config must carry over onto later GOP slices"
    );

    // Request exact 6 seconds -> target = 6s -> exact IDR at 6s!
    let snap_6s = ring.snapshot(Some(6)).expect("6s snapshot");
    assert_eq!(snap_6s.start_pts_us, 6_000_000);
    assert_eq!(snap_6s.duration_us, 6_000_000);

    // Request 20 seconds (longer than buffered 12s) -> starts from earliest IDR (0s).
    let snap_20s = ring.snapshot(Some(20)).expect("20s snapshot");
    assert_eq!(snap_20s.start_pts_us, 0);
    assert_eq!(snap_20s.duration_us, 12_000_000);
    assert_eq!(snap_20s.gop_count(), 6);
}

// ============================================================================
// 2. Wrap-Around & Rolling Window Tests
// ============================================================================

#[test]
fn rolling_window_100_plus_seconds_into_15s_buffer_stays_strictly_bounded() {
    let cfg = BufferConfig {
        duration_secs: 15,
        max_memory_mb: 64,
        pre_roll_margin_secs: 0,
    };
    let ring = ReplayRingBuffer::new(cfg);

    // Push 120 seconds (60 GOPs of 2 seconds each at 30fps) + 2 audio tracks.
    let fps = 30i64;
    let total_secs = 120i64;
    let total_frames = total_secs * fps;
    let frame_step_us = 1_000_000 / fps; // 33_333 us (exact grid: i * 1_000_000 / 30)

    let mut next_audio_pts = 0i64;
    let audio_step_us = 20_000i64; // 50 packets/sec

    for frame_idx in 0..total_frames {
        let pts = (frame_idx * 1_000_000) / fps;
        let next_pts = ((frame_idx + 1) * 1_000_000) / fps;
        let dur = (next_pts - pts) as u64;
        let is_idr = frame_idx % (fps * 2) == 0; // 2s GOP

        ring.push(MediaPacket::Video(make_video_pkt(
            pts,
            pts,
            dur,
            is_idr,
            if is_idr { 2048 } else { 512 },
            is_idr,
            None,
        )));

        while next_audio_pts <= pts {
            ring.push(MediaPacket::Audio(make_aac_pkt(
                1,
                AudioTrackKind::GameSystem,
                next_audio_pts,
                audio_step_us as u64,
                vec![0x21; 128],
                None,
            )));
            ring.push(MediaPacket::Audio(make_aac_pkt(
                2,
                AudioTrackKind::Microphone,
                next_audio_pts,
                audio_step_us as u64,
                vec![0x22; 128],
                None,
            )));
            next_audio_pts += audio_step_us;
        }
    }

    let stats = ring.stats();
    // 15s window with 2s GOPs -> exact 8 GOPs retained covering [104s .. 120s) = 16s!
    assert_eq!(
        stats.gop_count, 8,
        "expected 8 retained 2s GOPs for 15s window"
    );
    assert_eq!(stats.evicted_gops, 52, "expected 52 evicted GOPs out of 60");
    assert!(stats.buffered_duration_us >= 15_000_000);
    assert!(stats.buffered_duration_us <= 17_000_000 + frame_step_us as u64);
    assert_eq!(stats.audio_tracks_present, vec![1, 2]);
    // Audio must also have been evicted alongside old GOPs (~16s * 50 pkts/s * 2 tracks ≈ 1600).
    assert!(
        stats.audio_packets <= 1700,
        "stale audio should be evicted with old GOPs, got {}",
        stats.audio_packets
    );

    let snap = ring.snapshot(None).expect("default 15s snapshot");
    assert!(snap.video_packets[0].is_keyframe);
    assert_eq!(snap.start_pts_us, 104_000_000);
    assert!(snap.duration_us >= 15_000_000);
    assert_eq!(snap.audio_tracks.len(), 2);
    for track in &snap.audio_tracks {
        assert!(track.packets[0].pts_us >= 0);
        assert!(track.packets[0].pts_us <= audio_step_us);
    }
}

#[test]
fn rolling_window_with_pre_roll_margin_retains_slack_and_slices_requested_window() {
    let cfg = BufferConfig {
        duration_secs: 15,
        max_memory_mb: 64,
        pre_roll_margin_secs: 2,
    };
    let ring = ReplayRingBuffer::new(cfg);

    for gop in 0..55i64 {
        for f in 0..20i64 {
            let pts = (gop * 20 + f) * 100_000;
            ring.push_video(make_video_pkt(pts, pts, 100_000, f == 0, 128, f == 0, None));
        }
    }

    let stats = ring.stats();
    // 15s + 2s pre-roll = 17s -> 9 GOPs (18s) retained out of 55.
    assert_eq!(stats.gop_count, 9);
    assert_eq!(stats.evicted_gops, 46);

    // Snapshot for default 15s still slices starting at 110s - 15s = 95s -> IDR at 94s (16s)!
    let snap = ring.snapshot(None).expect("snapshot");
    assert_eq!(snap.start_pts_us, 94_000_000);
    assert_eq!(snap.duration_us, 16_000_000);
}

// ============================================================================
// 3. Hard Memory Cap Enforcement Tests
// ============================================================================

#[test]
fn hard_memory_cap_evicts_oldest_gops_and_bounds_retained_bytes() {
    let cfg = BufferConfig {
        duration_secs: 120,
        max_memory_mb: 16,
        pre_roll_margin_secs: 0,
    };
    let cap_bytes = 20_000usize;
    let ring = ReplayRingBuffer::with_max_memory_bytes(cfg, cap_bytes);

    // Each GOP is ~4_500 bytes (1 IDR ~2000B + 5 P-frames ~500B each).
    // Pushing 25 GOPs (~112 KB) must keep retained_bytes <= 20_000 bytes at every step.
    for gop in 0..25i64 {
        for f in 0..6i64 {
            let pts = (gop * 6 + f) * 100_000;
            let payload_len = if f == 0 { 2_000 } else { 500 };
            ring.push_video(make_video_pkt(
                pts,
                pts,
                100_000,
                f == 0,
                payload_len,
                f == 0,
                None,
            ));
            ring.push_audio(make_aac_pkt(
                1,
                AudioTrackKind::GameSystem,
                pts,
                100_000,
                vec![0x55; 100],
                None,
            ));
            let s = ring.stats();
            assert!(
                s.retained_bytes <= cap_bytes,
                "retained_bytes {} exceeded cap {} at gop={gop} f={f}",
                s.retained_bytes,
                cap_bytes
            );
        }
    }

    let stats = ring.stats();
    assert!(stats.retained_bytes <= cap_bytes);
    assert!(stats.evicted_gops >= 18);
    assert!(stats.gop_count >= 1);

    let snap = ring.snapshot(None).expect("snapshot after memory eviction");
    assert!(snap.video_packets[0].is_keyframe);
}

#[test]
fn hard_memory_cap_audio_eviction_and_oversized_single_gop_edge_cases() {
    let cfg = BufferConfig {
        duration_secs: 60,
        max_memory_mb: 16,
        pre_roll_margin_secs: 0,
    };
    let cap_bytes = 4_000usize;
    let ring = ReplayRingBuffer::with_max_memory_bytes(cfg.clone(), cap_bytes);

    // Edge case 1: Audio-only before any video IDR must stay <= cap.
    for i in 0..50i64 {
        ring.push_audio(make_aac_pkt(
            1,
            AudioTrackKind::GameSystem,
            i * 20_000,
            20_000,
            vec![0x11; 300],
            None,
        ));
        assert!(ring.stats().retained_bytes <= cap_bytes);
    }

    // Edge case 2: 1 small GOP + lots of audio pushing over cap -> oldest audio evicted
    // while keeping the single active GOP intact and retained_bytes <= cap.
    ring.clear();
    ring.push_video(make_video_pkt(0, 0, 33_333, true, 500, true, None));
    for i in 0..40i64 {
        ring.push_audio(make_aac_pkt(
            1,
            AudioTrackKind::GameSystem,
            i * 20_000,
            20_000,
            vec![0xAA; 250],
            None,
        ));
        ring.push_audio(make_aac_pkt(
            2,
            AudioTrackKind::Microphone,
            i * 20_000 + 5_000,
            20_000,
            vec![0xBB; 250],
            None,
        ));
        assert!(ring.stats().retained_bytes <= cap_bytes);
    }
    assert_eq!(ring.stats().gop_count, 1);
    assert!(ring.stats().evicted_audio_packets > 0);

    // Edge case 3: Single GOP that itself exceeds cap_bytes.
    // The cap is strict: the oversized GOP is dropped immediately (buffer refills from the
    // next IDR), retained_bytes never exceeds the cap, and audio is kept while it fits.
    let ring2 = ReplayRingBuffer::with_max_memory_bytes(cfg, cap_bytes);
    ring2.push_video(make_video_pkt(0, 0, 33_333, true, 6_000, true, None));
    let stats_oversized = ring2.stats();
    assert_eq!(
        stats_oversized.gop_count, 0,
        "a single GOP larger than the cap must be evicted to keep the cap strict"
    );
    assert!(stats_oversized.retained_bytes <= cap_bytes);

    // Audio that fits within the cap is retained while no video GOP is present.
    ring2.push_audio(make_aac_pkt(
        1,
        AudioTrackKind::GameSystem,
        0,
        20_000,
        vec![0xCC; 200],
        None,
    ));
    let stats_audio = ring2.stats();
    assert_eq!(stats_audio.gop_count, 0);
    assert_eq!(stats_audio.audio_packets, 1);
    assert!(stats_audio.retained_bytes <= cap_bytes);

    // New smaller IDR arrives -> buffering resumes cleanly and stays within the cap.
    ring2.push_video(make_video_pkt(
        2_000_000, 2_000_000, 33_333, true, 500, true, None,
    ));
    let stats_recovered = ring2.stats();
    assert_eq!(stats_recovered.gop_count, 1);
    assert_eq!(
        stats_recovered.dropped_over_memory_cap, 1,
        "the oversized keyframe must be refused before it can consume memory"
    );
    assert_eq!(stats_recovered.evicted_gops, 0);
    assert!(stats_recovered.retained_bytes <= cap_bytes);
}

#[test]
fn memory_cap_counts_allocated_packet_capacity_not_just_live_packets() {
    let cfg = BufferConfig {
        duration_secs: 300,
        max_memory_mb: 16,
        pre_roll_margin_secs: 10,
    };
    // Large enough to hold the tiny GOP without eviction, so we can inspect the accounting.
    let ring = ReplayRingBuffer::new(cfg.clone());

    ring.push_video(make_video_pkt(0, 0, 33_333, true, 512, true, None));
    let mut payload_bytes = 0usize;
    for i in 1..=200i64 {
        let pts = i * 33_333;
        let pkt = make_video_pkt(pts, pts, 33_333, false, 8, false, None);
        payload_bytes = payload_bytes.saturating_add(pkt.byte_len());
        ring.push_video(pkt);
    }

    let stats = ring.stats();
    assert_eq!(stats.gop_count, 1);
    assert!(
        stats.video_bytes
            >= payload_bytes.saturating_add(
                (stats.video_packets).saturating_mul(std::mem::size_of::<EncodedVideoPacket>())
            ),
        "video accounting ({}) must charge the allocated packet slots, not only payload ({})",
        stats.video_bytes,
        payload_bytes
    );

    // Now repeat under a tiny cap: the instant the GOP cannot fit (including its allocated
    // packet-vector slots) it must be refused, rather than letting real heap exceed the cap.
    let cap_bytes = 24_000usize;
    let tight = ReplayRingBuffer::with_max_memory_bytes(cfg, cap_bytes);
    let mut refused = 0usize;
    tight.push_video(make_video_pkt(0, 0, 33_333, true, 512, true, None));
    for i in 1..=2_000i64 {
        let pts = i * 33_333;
        let outcome = tight.push_video(make_video_pkt(pts, pts, 33_333, false, 8, false, None));
        if outcome == PushOutcome::DroppedOverMemoryCap {
            refused = refused.saturating_add(1);
        }
        let s = tight.stats();
        assert!(
            s.retained_bytes <= cap_bytes,
            "retained_bytes {} exceeded cap {} at packet {i}",
            s.retained_bytes,
            cap_bytes
        );
        assert!(
            s.peak_retained_bytes <= cap_bytes,
            "peak {} exceeded cap {} at packet {i}",
            s.peak_retained_bytes,
            cap_bytes
        );
    }
    assert!(
        refused > 0,
        "a growing GOP must eventually be refused once allocated slots exceed the cap"
    );
    assert_eq!(tight.stats().gop_count, 0);
    assert!(tight.stats().dropped_over_memory_cap > 0);
}

#[test]
fn memory_cap_holds_for_audio_heavy_tracks_with_pre_roll() {
    let cfg = BufferConfig {
        duration_secs: 5,
        max_memory_mb: 16,
        pre_roll_margin_secs: 10,
    };
    let cap_bytes = 12_000usize;
    let ring = ReplayRingBuffer::with_max_memory_bytes(cfg, cap_bytes);

    ring.push_video(make_video_pkt(0, 0, 33_333, true, 500, true, None));
    let tracks = [
        (1u8, AudioTrackKind::GameSystem, 0x11u8),
        (2, AudioTrackKind::Microphone, 0x22),
        (3, AudioTrackKind::VoiceChat, 0x33),
    ];
    for i in 0..1_500i64 {
        let pts = i * 20_000;
        for &(track_id, kind, marker) in &tracks {
            ring.push_audio(make_aac_pkt(
                track_id,
                kind,
                pts,
                20_000,
                vec![marker; 128],
                None,
            ));
            let s = ring.stats();
            assert!(
                s.retained_bytes <= cap_bytes,
                "audio-heavy retained_bytes {} exceeded cap {} at packet {i}",
                s.retained_bytes,
                cap_bytes
            );
            assert!(s.peak_retained_bytes <= cap_bytes);
        }
    }

    let stats = ring.stats();
    assert_eq!(
        stats.gop_count, 1,
        "audio pressure must not evict the sole GOP"
    );
    assert!(stats.evicted_audio_packets > 0);
    assert!(stats.retained_bytes <= cap_bytes);
    assert!(stats.peak_retained_bytes <= cap_bytes);
}

#[test]
fn memory_cap_holds_for_many_small_video_packets_and_many_gops() {
    let cfg = BufferConfig {
        duration_secs: 300,
        max_memory_mb: 16,
        pre_roll_margin_secs: 10,
    };
    let cap_bytes = 20_000usize;
    let ring = ReplayRingBuffer::with_max_memory_bytes(cfg, cap_bytes);

    for gop in 0..200i64 {
        for frame in 0..40i64 {
            let pts = (gop * 40 + frame) * 10_000;
            ring.push_video(make_video_pkt(
                pts,
                pts,
                10_000,
                frame == 0,
                16,
                frame == 0,
                None,
            ));
            let s = ring.stats();
            assert!(
                s.retained_bytes <= cap_bytes,
                "retained_bytes {} exceeded cap {} at gop {gop} frame {frame}",
                s.retained_bytes,
                cap_bytes
            );
            assert!(
                s.peak_retained_bytes <= cap_bytes,
                "peak {} exceeded cap {} at gop {gop} frame {frame}",
                s.peak_retained_bytes,
                cap_bytes
            );
        }
    }

    let stats = ring.stats();
    assert!(stats.evicted_gops > 0);
    assert!(stats.gop_count >= 1);
    assert!(stats.retained_bytes <= cap_bytes);
    assert!(stats.peak_retained_bytes <= cap_bytes);
    let snap = ring.snapshot(None).expect("snapshot under memory pressure");
    assert!(snap.video_packets[0].is_keyframe);
}

#[test]
fn zero_and_tiny_caps_retain_no_auxiliary_overhead() {
    let cfg = BufferConfig {
        duration_secs: 30,
        max_memory_mb: 16,
        pre_roll_margin_secs: 10,
    };
    let ring = ReplayRingBuffer::with_max_memory_bytes(cfg.clone(), 0);

    let keyframe = make_video_pkt(0, 0, 33_333, true, 512, true, Some(annex_b_h264_config()));
    assert_eq!(ring.push_video(keyframe), PushOutcome::DroppedOverMemoryCap);
    assert_eq!(ring.stats().retained_bytes, 0);
    assert_eq!(ring.stats().gop_count, 0);

    let audio = make_aac_pkt(
        1,
        AudioTrackKind::GameSystem,
        0,
        20_000,
        vec![0x11; 256],
        Some(Bytes::from_static(&[0x11, 0x90])),
    );
    assert_eq!(ring.push_audio(audio), PushOutcome::DroppedOverMemoryCap);
    assert_eq!(ring.stats().retained_bytes, 0);
    assert_eq!(ring.stats().audio_packets, 0);

    // A 1-byte cap may hold one tiny sample's payload, but never the GOP/track auxiliary
    // allocations beyond it.
    let barely = ReplayRingBuffer::with_max_memory_bytes(cfg, 1);
    barely.push_video(make_video_pkt(0, 0, 33_333, true, 8, false, None));
    assert!(barely.stats().retained_bytes <= 1);
    assert!(barely.stats().peak_retained_bytes <= 1);
}

#[test]
fn configured_512_mib_limit_is_exact_and_oversized_samples_are_refused() {
    let cfg = BufferConfig {
        duration_secs: 30,
        max_memory_mb: BufferConfig::MAX_MEMORY_MB,
        pre_roll_margin_secs: 2,
    };
    assert_eq!(cfg.max_memory_bytes(), 512 * 1024 * 1024);
    let ring = ReplayRingBuffer::new(cfg);
    assert_eq!(ring.max_memory_bytes(), 512 * 1024 * 1024);

    // A sample larger than the configured cap is refused before retention, and a normal
    // keyframe afterwards still starts a clean GOP.
    let cap_bytes = 8_000usize;
    let cfg_small = BufferConfig {
        duration_secs: 30,
        max_memory_mb: 16,
        pre_roll_margin_secs: 0,
    };
    let tight = ReplayRingBuffer::with_max_memory_bytes(cfg_small, cap_bytes);
    assert_eq!(
        tight.push_video(make_video_pkt(
            0,
            0,
            33_333,
            true,
            cap_bytes + 1,
            true,
            None
        )),
        PushOutcome::DroppedOverMemoryCap
    );
    assert_eq!(tight.stats().gop_count, 0);
    assert!(tight.stats().retained_bytes <= cap_bytes);
    assert_eq!(
        tight.push_video(make_video_pkt(
            1_000_000, 1_000_000, 33_333, true, 500, true, None
        )),
        PushOutcome::Accepted
    );
    assert_eq!(tight.stats().gop_count, 1);
    assert!(tight.stats().retained_bytes <= cap_bytes);

    // An oversized keyframe arriving later must not evict the usable GOP that is already
    // buffered; it is refused before any state mutation.
    assert_eq!(
        tight.push_video(make_video_pkt(
            2_000_000,
            2_000_000,
            33_333,
            true,
            cap_bytes + 1,
            true,
            None
        )),
        PushOutcome::DroppedOverMemoryCap
    );
    assert_eq!(tight.stats().gop_count, 1);
    assert!(tight.stats().retained_bytes <= cap_bytes);
}

#[test]
fn video_batch_in_flight_bytes_are_reserved_against_the_cap() {
    let cfg = BufferConfig {
        duration_secs: 300,
        max_memory_mb: 16,
        pre_roll_margin_secs: 10,
    };
    let cap_bytes = 64_000usize;
    let ring = ReplayRingBuffer::with_max_memory_bytes(cfg, cap_bytes);

    // Pre-fill close to the cap.
    ring.push_video(make_video_pkt(0, 0, 100_000, true, 1_000, true, None));
    for i in 1..8i64 {
        let pts = i * 100_000;
        ring.push_video(make_video_pkt(pts, pts, 100_000, false, 1_500, false, None));
    }

    // A multi-packet encoder burst must evict old data up front so ring-retained bytes plus the
    // still-unpushed members of this burst never exceed the cap.
    let batch: Vec<_> = (0..12i64)
        .map(|i| {
            let pts = 1_000_000 + i * 33_333;
            make_video_pkt(pts, pts, 33_333, i == 0, 1_200, i == 0, None)
        })
        .collect();
    let outcomes = ring.push_video_batch(batch);
    assert_eq!(outcomes.len(), 12);

    let stats = ring.stats();
    assert!(stats.retained_bytes <= cap_bytes);
    assert!(stats.peak_retained_bytes <= cap_bytes);
    assert!(
        stats.gop_count >= 1,
        "the batch's initial keyframe must be usable"
    );

    // A batch that cannot fit at all is refused incrementally instead of overrunning the cap.
    let tight = ReplayRingBuffer::with_max_memory_bytes(
        BufferConfig {
            duration_secs: 300,
            max_memory_mb: 16,
            pre_roll_margin_secs: 10,
        },
        4_000,
    );
    let oversized_batch: Vec<_> = (0..40i64)
        .map(|i| {
            let pts = i * 33_333;
            make_video_pkt(pts, pts, 33_333, i == 0, 512, i == 0, None)
        })
        .collect();
    let outcomes = tight.push_video_batch(oversized_batch);
    assert_eq!(outcomes.len(), 40);
    assert!(
        outcomes.contains(&PushOutcome::DroppedOverMemoryCap),
        "an over-cap batch must report dropped packets"
    );
    assert!(tight.stats().retained_bytes <= 4_000);
    assert!(tight.stats().peak_retained_bytes <= 4_000);
}

#[test]
fn memory_cap_holds_at_512_mib_with_shared_payloads() {
    let cfg = BufferConfig {
        duration_secs: 300,
        max_memory_mb: BufferConfig::MAX_MEMORY_MB,
        pre_roll_margin_secs: 10,
    };
    let cap_bytes = cfg.max_memory_bytes();
    let ring = ReplayRingBuffer::new(cfg);

    // Test the 512 MiB eviction arithmetic without allocating 512 MiB: every packet references
    // the same 1 MiB payload, but the ring accounts each logical payload once per packet.
    let shared = Bytes::from(vec![0xA5; 1024 * 1024]);
    ring.push_video(make_video_pkt(0, 0, 33_333, true, 1024, true, None));
    for i in 1..700i64 {
        let mut pkt = make_video_pkt(i * 33_333, i * 33_333, 33_333, i % 300 == 0, 8, false, None);
        pkt.data = shared.clone();
        pkt.is_keyframe = i % 300 == 0;
        ring.push_video(pkt);
        let s = ring.stats();
        assert!(
            s.retained_bytes <= cap_bytes,
            "512 MiB cap breached at packet {i}: {} > {}",
            s.retained_bytes,
            cap_bytes
        );
        assert!(s.peak_retained_bytes <= cap_bytes);
    }
    let stats = ring.stats();
    assert!(stats.evicted_gops > 0);
    assert!(stats.retained_bytes <= cap_bytes);
}

// ============================================================================
// 4. Timestamp Monotonicity & Multi-Track Audio Sync Tests
// ============================================================================

#[test]
fn timestamp_monotonicity_clamp_and_reject_policies() {
    // Policy 1: Clamp (default)
    let ring_clamp = ReplayRingBuffer::new(BufferConfig::default());
    assert_eq!(
        ring_clamp.push_video(make_video_pkt(
            1_000_000, 1_000_000, 33_333, true, 64, true, None
        )),
        PushOutcome::Accepted
    );
    assert_eq!(
        ring_clamp.push_video(make_video_pkt(
            1_033_333, 1_033_333, 33_333, false, 64, false, None
        )),
        PushOutcome::Accepted
    );
    // Regressed video DTS/PTS (backwards jump)
    assert_eq!(
        ring_clamp.push_video(make_video_pkt(
            900_000, 900_000, 33_333, false, 64, false, None
        )),
        PushOutcome::TimestampAdjusted
    );
    // Duplicate video DTS
    assert_eq!(
        ring_clamp.push_video(make_video_pkt(
            1_066_666, 1_066_666, 33_333, false, 64, false, None
        )),
        PushOutcome::TimestampAdjusted
    );

    // Audio regression on track 1 must not affect track 2.
    assert_eq!(
        ring_clamp.push_audio(make_aac_pkt(
            1,
            AudioTrackKind::GameSystem,
            1_000_000,
            21_333,
            vec![1; 32],
            None
        )),
        PushOutcome::Accepted
    );
    assert_eq!(
        ring_clamp.push_audio(make_aac_pkt(
            1,
            AudioTrackKind::GameSystem,
            950_000,
            21_333,
            vec![2; 32],
            None
        )),
        PushOutcome::TimestampAdjusted
    );
    assert_eq!(
        ring_clamp.push_audio(make_aac_pkt(
            2,
            AudioTrackKind::Microphone,
            1_000_000,
            21_333,
            vec![3; 32],
            None
        )),
        PushOutcome::Accepted
    );

    let stats = ring_clamp.stats();
    assert_eq!(stats.non_monotonic_video_packets, 2);
    assert_eq!(stats.non_monotonic_audio_packets, 1);
    assert_eq!(stats.dropped_non_monotonic, 0);

    let snap = ring_clamp.snapshot(None).expect("clamped snapshot");
    // Verify video DTS is strictly increasing after clamping.
    for pair in snap.video_packets.windows(2) {
        assert!(
            pair[1].dts_us > pair[0].dts_us,
            "expected strictly increasing DTS, got {} -> {}",
            pair[0].dts_us,
            pair[1].dts_us
        );
    }
    // Verify track 1 audio PTS is strictly increasing after clamping.
    let t1 = &snap.audio_tracks[0];
    assert_eq!(t1.track_id, 1);
    assert_eq!(t1.packets.len(), 2);
    assert!(t1.packets[1].pts_us > t1.packets[0].pts_us);

    // Policy 2: Reject
    let ring_reject =
        ReplayRingBuffer::with_policy(BufferConfig::default(), TimestampPolicy::Reject);
    assert_eq!(
        ring_reject.push_video(make_video_pkt(
            1_000_000, 1_000_000, 33_333, true, 64, true, None
        )),
        PushOutcome::Accepted
    );
    assert_eq!(
        ring_reject.push_video(make_video_pkt(
            900_000, 900_000, 33_333, false, 64, false, None
        )),
        PushOutcome::DroppedNonMonotonic
    );
    assert_eq!(
        ring_reject.push_audio(make_aac_pkt(
            1,
            AudioTrackKind::GameSystem,
            1_020_000,
            21_333,
            vec![1; 32],
            None
        )),
        PushOutcome::Accepted
    );
    assert_eq!(
        ring_reject.push_audio(make_aac_pkt(
            1,
            AudioTrackKind::GameSystem,
            1_010_000,
            21_333,
            vec![2; 32],
            None
        )),
        PushOutcome::DroppedNonMonotonic
    );
    let rstats = ring_reject.stats();
    assert_eq!(rstats.non_monotonic_video_packets, 1);
    assert_eq!(rstats.non_monotonic_audio_packets, 1);
    assert_eq!(rstats.dropped_non_monotonic, 2);
    assert_eq!(rstats.video_packets, 1);
    assert_eq!(rstats.audio_packets, 1);
}

#[test]
fn valid_b_frames_accepted_without_false_clamping_and_multi_track_audio_synced() {
    let ring = ReplayRingBuffer::new(BufferConfig {
        duration_secs: 30,
        max_memory_mb: 64,
        pre_roll_margin_secs: 0,
    });

    // GOP 0 at t=0s (2 frames) and GOP 1 at t=2s spanning >1s with B-frame reorder:
    // I(dts=2.0, pts=2.033), P(dts=2.033, pts=2.100), B(dts=2.066, pts=2.066), P(dts=3.0, pts=3.033)
    assert_eq!(
        ring.push_video(make_video_pkt(0, 0, 1_000_000, true, 64, true, None)),
        PushOutcome::Accepted
    );
    assert_eq!(
        ring.push_video(make_video_pkt(
            1_000_000, 1_000_000, 1_000_000, false, 64, false, None
        )),
        PushOutcome::Accepted
    );
    assert_eq!(
        ring.push_video(make_video_pkt(
            2_033_333, 2_000_000, 33_333, true, 64, true, None
        )),
        PushOutcome::Accepted
    );
    assert_eq!(
        ring.push_video(make_video_pkt(
            2_100_000, 2_033_333, 33_333, false, 64, false, None
        )),
        PushOutcome::Accepted
    );
    assert_eq!(
        ring.push_video(make_video_pkt(
            2_066_666, 2_066_666, 33_334, false, 64, false, None
        )),
        PushOutcome::Accepted
    );
    assert_eq!(
        ring.push_video(make_video_pkt(
            3_033_333, 3_000_000, 100_000, false, 64, false, None
        )),
        PushOutcome::Accepted
    );
    assert_eq!(ring.stats().non_monotonic_video_packets, 0);

    // Push 3 audio tracks spanning both GOPs; Track 3 starts 150ms AFTER GOP 1's IDR PTS.
    for i in 0..10i64 {
        let t = i * 300_000; // 0, 0.3, ..., 2.7s
        ring.push_audio(make_aac_pkt(
            1,
            AudioTrackKind::GameSystem,
            t,
            300_000,
            vec![1; 32],
            None,
        ));
        ring.push_audio(make_aac_pkt(
            2,
            AudioTrackKind::Microphone,
            t + 50_000,
            300_000,
            vec![2; 32],
            None,
        ));
    }
    ring.push_audio(make_aac_pkt(
        3,
        AudioTrackKind::VoiceChat,
        2_033_333 + 150_000,
        20_000,
        vec![3; 32],
        None,
    ));

    // Request 1s -> selects GOP 1 (start_pts_us = 2_033_333, origin_pts_us = 2_000_000).
    let snap = ring.snapshot(Some(1)).expect("1s snapshot");
    assert_eq!(snap.start_pts_us, 2_033_333);
    assert_eq!(snap.origin_pts_us, 2_000_000);
    assert_eq!(snap.video_packets[0].dts_us, 0);
    assert_eq!(snap.video_packets[0].pts_us, 33_333);
    assert_eq!(snap.audio_tracks.len(), 3);

    // Every audio packet included must have original pts >= start_pts_us, so normalized pts >= 33_333.
    for track in &snap.audio_tracks {
        for pkt in &track.packets {
            assert!(pkt.pts_us >= snap.video_packets[0].pts_us);
        }
    }
    // Track 3 starts exactly 150_000 us after video's first presented frame.
    let track3 = snap.audio_tracks.iter().find(|t| t.track_id == 3).unwrap();
    assert_eq!(
        track3.packets[0].pts_us - snap.video_packets[0].pts_us,
        150_000
    );
}

// ============================================================================
// 5. Bitstream & Codec Config Helper Tests
// ============================================================================

#[test]
fn bitstream_helpers_handle_annex_b_adts_asc_avcc_hvcc_and_dops() {
    // Mixed 4-byte and 3-byte Annex-B start codes
    let mut annex_b = Vec::new();
    annex_b.extend_from_slice(&[0, 0, 0, 1]);
    annex_b.extend_from_slice(TEST_H264_SPS);
    annex_b.extend_from_slice(&[0, 0, 1]);
    annex_b.extend_from_slice(TEST_H264_PPS);
    annex_b.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]);
    let nals = split_annex_b_nals(&annex_b);
    assert_eq!(nals.len(), 3);
    assert_eq!(nals[0], TEST_H264_SPS);
    assert_eq!(nals[1], TEST_H264_PPS);
    assert_eq!(nals[2], &[0x65, 0x88, 0x84]);

    // H.264 avcC generation from Annex-B keyframe
    let mut h264_col = H264ConfigCollector::default();
    h264_col.collect_from_packet(&annex_b);
    let avcc = h264_col.build_avcc().expect("build avcC");
    assert_eq!(avcc[0], 1); // configurationVersion
    assert_eq!(&avcc[1..4], &TEST_H264_SPS[1..4]); // profile/compat/level
    assert_eq!(avcc[4], 0xFF); // 4-byte length prefix
    assert_eq!(avcc[5], 0xE1); // 1 SPS

    // HEVC hvcC generation from VPS/SPS/PPS
    let mut hevc_annex = Vec::new();
    for nal in [TEST_HEVC_VPS, TEST_HEVC_SPS, TEST_HEVC_PPS] {
        hevc_annex.extend_from_slice(&[0, 0, 0, 1]);
        hevc_annex.extend_from_slice(nal);
    }
    let mut hevc_col = HevcConfigCollector::default();
    hevc_col.collect_from_packet(&hevc_annex);
    let hvcc = hevc_col.build_hvcc().expect("build hvcC");
    assert_eq!(hvcc[0], 1); // configurationVersion
    assert_eq!(hvcc[1], 1); // Main profile
    assert_eq!(hvcc[12], 120); // Level 4.0
    assert_eq!(hvcc[22], 3); // 3 NAL arrays: VPS, SPS, PPS

    // ADTS stripping (valid 7-byte header vs raw AAC starting with 0xFF 0xF1 with wrong length)
    let raw_aac = vec![0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C];
    let adts_wrapped = wrap_with_adts(&raw_aac);
    assert_eq!(strip_adts_header(&adts_wrapped), raw_aac.as_slice());

    let false_sync = vec![0xFF, 0xF1, 0x50, 0x80, 0x99, 0x1F, 0xFC, 0xAA, 0xBB];
    assert_eq!(
        strip_adts_header(&false_sync),
        false_sync.as_slice(),
        "must not strip when ADTS aac_frame_length does not match slice length"
    );

    // AAC-LC AudioSpecificConfig synthesis
    assert_eq!(synthesize_aac_lc_asc(48_000, 2).unwrap(), vec![0x11, 0x90]);
    assert_eq!(synthesize_aac_lc_asc(44_100, 2).unwrap(), vec![0x12, 0x10]);
    assert_eq!(synthesize_aac_lc_asc(48_000, 1).unwrap(), vec![0x11, 0x88]);

    // Opus dOps synthesis + OpusHead conversion
    let dops = build_opus_dops(48_000, 2, None).unwrap();
    assert_eq!(dops.len(), 11);
    assert_eq!(dops[0], 0); // version
    assert_eq!(dops[1], 2); // stereo
    assert_eq!(&dops[4..8], &48_000u32.to_be_bytes());

    let mut opus_head = Vec::new();
    opus_head.extend_from_slice(b"OpusHead");
    opus_head.push(1); // version
    opus_head.push(2); // channels
    opus_head.extend_from_slice(&312u16.to_le_bytes());
    opus_head.extend_from_slice(&48_000u32.to_le_bytes());
    opus_head.extend_from_slice(&0i16.to_le_bytes());
    opus_head.push(0); // mapping family
    let dops_from_head = build_opus_dops(48_000, 2, Some(&opus_head)).unwrap();
    assert_eq!(&dops_from_head[2..4], &312u16.to_be_bytes());
}

// ============================================================================
// 6. ISO BMFF Box Parser & Exact Structural + stco/co64 Validation Tests
// ============================================================================

#[derive(Debug, Clone)]
struct Mp4Box<'a> {
    box_type: [u8; 4],
    offset: usize,
    total_size: usize,
    payload: &'a [u8],
}

fn parse_boxes(data: &[u8], base_offset: usize) -> Vec<Mp4Box<'_>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let box_type = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (header_len, total_size) = if size32 == 1 {
            assert!(pos + 16 <= data.len(), "truncated 64-bit box header");
            let size64 = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().unwrap()) as usize;
            (16usize, size64)
        } else if size32 == 0 {
            (8usize, data.len() - pos)
        } else {
            (8usize, size32 as usize)
        };
        assert!(
            total_size >= header_len && pos + total_size <= data.len(),
            "invalid box {:?} size {} at offset {}",
            std::str::from_utf8(&box_type),
            total_size,
            base_offset + pos
        );
        out.push(Mp4Box {
            box_type,
            offset: base_offset + pos,
            total_size,
            payload: &data[pos + header_len..pos + total_size],
        });
        pos += total_size;
    }
    assert_eq!(pos, data.len(), "trailing unparsed bytes in container");
    out
}

fn find_child<'a>(boxes: &'a [Mp4Box<'a>], tag: &[u8; 4]) -> &'a Mp4Box<'a> {
    boxes
        .iter()
        .find(|b| &b.box_type == tag)
        .unwrap_or_else(|| panic!("missing box {:?}", std::str::from_utf8(tag)))
}

fn parse_stsc_entries(payload: &[u8]) -> Vec<(u32, u32, u32)> {
    let count = u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let o = 8 + i * 12;
        out.push((
            u32::from_be_bytes(payload[o..o + 4].try_into().unwrap()),
            u32::from_be_bytes(payload[o + 4..o + 8].try_into().unwrap()),
            u32::from_be_bytes(payload[o + 8..o + 12].try_into().unwrap()),
        ));
    }
    out
}

fn parse_stsz_sizes(payload: &[u8]) -> Vec<u32> {
    let sample_size = u32::from_be_bytes(payload[4..8].try_into().unwrap());
    let count = u32::from_be_bytes(payload[8..12].try_into().unwrap()) as usize;
    if sample_size != 0 {
        return vec![sample_size; count];
    }
    (0..count)
        .map(|i| {
            let o = 12 + i * 4;
            u32::from_be_bytes(payload[o..o + 4].try_into().unwrap())
        })
        .collect()
}

fn parse_chunk_offsets(stbl_children: &[Mp4Box<'_>]) -> (bool, Vec<u64>) {
    if let Some(stco) = stbl_children.iter().find(|b| &b.box_type == b"stco") {
        let count = u32::from_be_bytes(stco.payload[4..8].try_into().unwrap()) as usize;
        let offsets = (0..count)
            .map(|i| {
                let o = 8 + i * 4;
                u64::from(u32::from_be_bytes(
                    stco.payload[o..o + 4].try_into().unwrap(),
                ))
            })
            .collect();
        (false, offsets)
    } else {
        let co64 = find_child(stbl_children, b"co64");
        let count = u32::from_be_bytes(co64.payload[4..8].try_into().unwrap()) as usize;
        let offsets = (0..count)
            .map(|i| {
                let o = 8 + i * 8;
                u64::from_be_bytes(co64.payload[o..o + 8].try_into().unwrap())
            })
            .collect();
        (true, offsets)
    }
}

/// Reconstruct every sample byte slice for a track by following its `stco`/`co64`, `stsc`, and `stsz` tables!
fn extract_samples_via_sample_tables<'a>(
    mp4: &'a [u8],
    stbl_children: &[Mp4Box<'_>],
) -> Vec<&'a [u8]> {
    let (_, chunk_offsets) = parse_chunk_offsets(stbl_children);
    let stsc = parse_stsc_entries(find_child(stbl_children, b"stsc").payload);
    let stsz = parse_stsz_sizes(find_child(stbl_children, b"stsz").payload);

    let mut samples = Vec::with_capacity(stsz.len());
    let mut sample_idx = 0usize;

    for (chunk_zero_idx, &chunk_offset) in chunk_offsets.iter().enumerate() {
        let chunk_1based = (chunk_zero_idx + 1) as u32;
        // Find last stsc entry with first_chunk <= chunk_1based.
        let samples_in_chunk = stsc
            .iter()
            .rfind(|&&(first_chunk, _, _)| first_chunk <= chunk_1based)
            .expect("valid stsc mapping")
            .1 as usize;

        let mut pos = chunk_offset as usize;
        for _ in 0..samples_in_chunk {
            let sz = stsz[sample_idx] as usize;
            assert!(
                pos + sz <= mp4.len(),
                "sample {sample_idx} at offset {pos} len {sz} exceeds file len {}",
                mp4.len()
            );
            samples.push(&mp4[pos..pos + sz]);
            pos += sz;
            sample_idx += 1;
        }
    }
    assert_eq!(sample_idx, stsz.len());
    samples
}

fn build_multi_track_test_snapshot() -> crate::ClipSnapshot {
    let ring = ReplayRingBuffer::new(BufferConfig::default());

    // 2 GOPs of 1.5s each (total 3s @ 10fps = 30 frames), keyframes at frame 0 and frame 15.
    // Codec config intentionally None on packets -> muxer MUST extract SPS/PPS from Annex-B IDR!
    for i in 0..30i64 {
        let pts = i * 100_000;
        let is_idr = i % 15 == 0;
        ring.push_video(make_video_pkt(
            pts,
            pts,
            100_000,
            is_idr,
            if is_idr { 256 } else { 128 },
            is_idr,
            None,
        ));
    }

    // Track 1: GameSystem (AAC wrapped in ADTS, ASC = None -> synthesize [0x11, 0x90])
    // Track 2: Microphone (raw AAC, explicit ASC [0x11, 0x90])
    // Track 3: VoiceChat (raw AAC, starts 150ms AFTER video IDR -> triggers edts/elst!)
    for i in 0..140i64 {
        let pts = (i * 1_024 * 1_000_000) / 48_000;
        let raw1 = vec![0x21, (i & 0xFF) as u8, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60];
        ring.push_audio(make_aac_pkt(
            1,
            AudioTrackKind::GameSystem,
            pts,
            21_333,
            wrap_with_adts(&raw1),
            None,
        ));

        let raw2 = vec![0x22, (i & 0xFF) as u8, 0xAA, 0xBB, 0xCC, 0xDD];
        ring.push_audio(make_aac_pkt(
            2,
            AudioTrackKind::Microphone,
            pts,
            21_333,
            raw2,
            Some(Bytes::from_static(&[0x11, 0x90])),
        ));

        if pts >= 150_000 {
            let raw3 = vec![0x23, (i & 0xFF) as u8, 0x77, 0x88, 0x99];
            ring.push_audio(make_aac_pkt(
                3,
                AudioTrackKind::VoiceChat,
                pts,
                21_333,
                raw3,
                None,
            ));
        }
    }

    ring.snapshot_with_tag(None, Some("Valorant".to_string()))
        .expect("build multi-track snapshot")
}

#[test]
fn mp4_muxer_fast_start_multi_track_structure_and_exact_stco_validation() {
    let snap = build_multi_track_test_snapshot();
    let mut mp4 = Vec::new();
    let stats = write_mp4_to_writer(&snap, &mut mp4).expect("mux MP4");

    assert!(stats.fast_start);
    assert!(!stats.used_co64);
    assert_eq!(stats.bytes_written, mp4.len() as u64);
    assert_eq!(stats.video_samples, 30);
    assert_eq!(stats.video_keyframes, 2);
    assert_eq!(stats.audio_tracks, 3);

    // Top-level boxes must be strictly: ftyp -> moov -> mdat (fast-start!)
    let top = parse_boxes(&mp4, 0);
    assert_eq!(top.len(), 3);
    assert_eq!(
        top.iter().map(|b| b.total_size).sum::<usize>(),
        mp4.len(),
        "top-level box sizes must cover entire file exactly"
    );
    assert_eq!(&top[0].box_type, b"ftyp");
    assert_eq!(&top[1].box_type, b"moov");
    assert_eq!(&top[2].box_type, b"mdat");
    assert!(top[1].offset < top[2].offset, "moov must precede mdat");

    let moov_children = parse_boxes(top[1].payload, top[1].offset + 8);
    let _mvhd = find_child(&moov_children, b"mvhd");
    let traks: Vec<&Mp4Box<'_>> = moov_children
        .iter()
        .filter(|b| &b.box_type == b"trak")
        .collect();
    assert_eq!(traks.len(), 4, "expected 1 video + 3 audio tracks");

    // --- Validate Video Track (Track 1) ---
    let v_children = parse_boxes(traks[0].payload, traks[0].offset + 8);
    let v_tkhd = find_child(&v_children, b"tkhd");
    // Width/Height at end of tkhd (16.16 fixed point)
    let w_fp = u32::from_be_bytes(
        v_tkhd.payload[v_tkhd.payload.len() - 8..v_tkhd.payload.len() - 4]
            .try_into()
            .unwrap(),
    );
    let h_fp = u32::from_be_bytes(
        v_tkhd.payload[v_tkhd.payload.len() - 4..]
            .try_into()
            .unwrap(),
    );
    assert_eq!(w_fp >> 16, 1920);
    assert_eq!(h_fp >> 16, 1080);

    let v_mdia = find_child(&v_children, b"mdia");
    let v_mdia_ch = parse_boxes(v_mdia.payload, v_mdia.offset + 8);
    let v_mdhd = find_child(&v_mdia_ch, b"mdhd");
    let v_timescale = if v_mdhd.payload[0] == 1 {
        u32::from_be_bytes(v_mdhd.payload[20..24].try_into().unwrap())
    } else {
        u32::from_be_bytes(v_mdhd.payload[12..16].try_into().unwrap())
    };
    assert_eq!(v_timescale, VIDEO_TIMESCALE);

    let v_hdlr = find_child(&v_mdia_ch, b"hdlr");
    assert_eq!(&v_hdlr.payload[8..12], b"vide");

    let v_minf = find_child(&v_mdia_ch, b"minf");
    let v_minf_ch = parse_boxes(v_minf.payload, v_minf.offset + 8);
    let v_stbl = find_child(&v_minf_ch, b"stbl");
    let v_stbl_ch = parse_boxes(v_stbl.payload, v_stbl.offset + 8);

    // Verify `avc1` -> `avcC`
    let v_stsd = find_child(&v_stbl_ch, b"stsd");
    let v_entries = parse_boxes(&v_stsd.payload[8..], v_stsd.offset + 16);
    assert_eq!(&v_entries[0].box_type, b"avc1");
    let avc1_children = parse_boxes(&v_entries[0].payload[78..], v_entries[0].offset + 8 + 78);
    let avcc = find_child(&avc1_children, b"avcC");
    assert_eq!(avcc.payload[0], 1);
    assert_eq!(&avcc.payload[1..4], &TEST_H264_SPS[1..4]);

    // Verify `stss` (1-based keyframe indices: frames 1 and 16)
    let stss = find_child(&v_stbl_ch, b"stss");
    let stss_count = u32::from_be_bytes(stss.payload[4..8].try_into().unwrap());
    assert_eq!(stss_count, 2);
    assert_eq!(
        u32::from_be_bytes(stss.payload[8..12].try_into().unwrap()),
        1
    );
    assert_eq!(
        u32::from_be_bytes(stss.payload[12..16].try_into().unwrap()),
        16
    );

    // No B-frames -> `ctts` must be omitted
    assert!(v_stbl_ch.iter().all(|b| &b.box_type != b"ctts"));

    // Follow `stco` + `stsc` + `stsz` into `mdat` and verify every video sample payload is valid 4-byte length-prefixed AVCC!
    let extracted_video = extract_samples_via_sample_tables(&mp4, &v_stbl_ch);
    assert_eq!(extracted_video.len(), 30);
    for (idx, sample) in extracted_video.iter().enumerate() {
        let nal_len = u32::from_be_bytes(sample[0..4].try_into().unwrap()) as usize;
        assert_eq!(
            4 + nal_len,
            sample.len(),
            "exact AVCC framing for frame {idx}"
        );
        let expected_nal_header = if idx % 15 == 0 { 0x65 } else { 0x41 };
        assert_eq!(sample[4], expected_nal_header);
    }

    // --- Validate 3 Audio Tracks ---
    let expected_names = [
        audio_handler_name(AudioTrackKind::GameSystem),
        audio_handler_name(AudioTrackKind::Microphone),
        audio_handler_name(AudioTrackKind::VoiceChat),
    ];
    assert_eq!(expected_names, ["Game Audio", "Microphone", "Voice Chat"]);

    for (a_idx, trak) in traks[1..].iter().enumerate() {
        let a_ch = parse_boxes(trak.payload, trak.offset + 8);
        let has_edts = a_ch.iter().any(|b| &b.box_type == b"edts");
        if a_idx == 2 {
            // VoiceChat started ~150ms after video IDR -> MUST have edts/elst!
            assert!(has_edts, "delayed audio track must emit edts/elst");
            let edts = find_child(&a_ch, b"edts");
            let edts_ch = parse_boxes(edts.payload, edts.offset + 8);
            let elst = find_child(&edts_ch, b"elst");
            let entry_count = u32::from_be_bytes(elst.payload[4..8].try_into().unwrap());
            assert_eq!(entry_count, 2);
            let empty_dur = u32::from_be_bytes(elst.payload[8..12].try_into().unwrap());
            let empty_media_time = i32::from_be_bytes(elst.payload[12..16].try_into().unwrap());
            assert_eq!(empty_media_time, -1);
            assert!(
                (145..=175).contains(&empty_dur),
                "expected ~150ms empty edit in {MOVIE_TIMESCALE}Hz timescale, got {empty_dur}"
            );
        } else {
            assert!(!has_edts, "zero-delay audio track should not emit edts");
        }

        let mdia = find_child(&a_ch, b"mdia");
        let mdia_ch = parse_boxes(mdia.payload, mdia.offset + 8);
        let hdlr = find_child(&mdia_ch, b"hdlr");
        assert_eq!(&hdlr.payload[8..12], b"soun");
        let hdlr_name = std::str::from_utf8(&hdlr.payload[24..hdlr.payload.len() - 1]).unwrap();
        assert_eq!(hdlr_name, expected_names[a_idx]);

        let minf = find_child(&mdia_ch, b"minf");
        let minf_ch = parse_boxes(minf.payload, minf.offset + 8);
        let stbl = find_child(&minf_ch, b"stbl");
        let stbl_ch = parse_boxes(stbl.payload, stbl.offset + 8);

        // Verify `mp4a` -> `esds` with [0x11, 0x90] ASC
        let stsd = find_child(&stbl_ch, b"stsd");
        let entries = parse_boxes(&stsd.payload[8..], stsd.offset + 16);
        assert_eq!(&entries[0].box_type, b"mp4a");
        let mp4a_ch = parse_boxes(&entries[0].payload[28..], entries[0].offset + 8 + 28);
        let esds = find_child(&mp4a_ch, b"esds");
        assert_eq!(esds.payload[4], 0x03); // ES_Descriptor tag
        assert!(
            esds.payload
                .windows(4)
                .any(|w| w == [0x05, 0x02, 0x11, 0x90]),
            "esds must embed DecoderSpecificInfo [0x05, 0x02, 0x11, 0x90]"
        );

        // Follow `stco` + `stsc` + `stsz` and verify EVERY audio sample byte-for-byte!
        let extracted_audio = extract_samples_via_sample_tables(&mp4, &stbl_ch);
        let expected_track = &snap.audio_tracks[a_idx];
        assert_eq!(extracted_audio.len(), expected_track.packets.len());
        for (s_idx, (&actual, pkt)) in extracted_audio
            .iter()
            .zip(expected_track.packets.iter())
            .enumerate()
        {
            let expected_raw = strip_adts_header(&pkt.data);
            assert_eq!(
                actual, expected_raw,
                "exact audio sample mismatch at track {a_idx} sample {s_idx}"
            );
        }
    }
}

#[test]
fn mp4_muxer_co64_and_ctts_v1_and_hevc_opus_support() {
    // 1. Force `co64` mode and verify 64-bit chunk offsets match exact sample data in `mdat`.
    let snap = build_multi_track_test_snapshot();
    let mut mp4_64 = Vec::new();
    let stats_64 = write_mp4_internal(&snap, &mut mp4_64, true).expect("mux with co64");
    assert!(stats_64.used_co64);
    let top = parse_boxes(&mp4_64, 0);
    let moov_ch = parse_boxes(top[1].payload, top[1].offset + 8);
    for trak in moov_ch.iter().filter(|b| &b.box_type == b"trak") {
        let tch = parse_boxes(trak.payload, trak.offset + 8);
        let mdia = find_child(&tch, b"mdia");
        let mdia_ch = parse_boxes(mdia.payload, mdia.offset + 8);
        let minf = find_child(&mdia_ch, b"minf");
        let minf_ch = parse_boxes(minf.payload, minf.offset + 8);
        let stbl = find_child(&minf_ch, b"stbl");
        let stbl_ch = parse_boxes(stbl.payload, stbl.offset + 8);
        let (used_co64, _) = parse_chunk_offsets(&stbl_ch);
        assert!(used_co64);
        let samples = extract_samples_via_sample_tables(&mp4_64, &stbl_ch);
        assert!(!samples.is_empty());
    }

    // 2. HEVC (`hvc1` + `hvcC`) with B-frame `ctts` v1 (positive & negative offsets) + Opus (`Opus` + `dOps`)
    let mut hevc_idr = Vec::new();
    for nal in [TEST_HEVC_VPS, TEST_HEVC_SPS, TEST_HEVC_PPS] {
        hevc_idr.extend_from_slice(&[0, 0, 0, 1]);
        hevc_idr.extend_from_slice(nal);
    }
    hevc_idr.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAA, 0xBB, 0xCC, 0xDD]); // IDR_W_RADL (type 19)

    let hevc_p = vec![0, 0, 0, 1, 0x02, 0x01, 0x11, 0x22, 0x33, 0x44];
    let hevc_b = vec![0, 0, 0, 1, 0x00, 0x01, 0x55, 0x66, 0x77, 0x88];

    let ring = ReplayRingBuffer::new(BufferConfig::default());
    ring.push_video(EncodedVideoPacket {
        pts_us: 33_333,
        dts_us: 0,
        duration_us: 33_333,
        is_keyframe: true,
        codec: VideoCodec::Hevc,
        width: 1280,
        height: 720,
        data: Bytes::from(hevc_idr),
        codec_config: None,
    });
    ring.push_video(EncodedVideoPacket {
        pts_us: 100_000,
        dts_us: 33_333,
        duration_us: 33_333,
        is_keyframe: false,
        codec: VideoCodec::Hevc,
        width: 1280,
        height: 720,
        data: Bytes::from(hevc_p),
        codec_config: None,
    });
    ring.push_video(EncodedVideoPacket {
        pts_us: 33_333, // negative ctts relative to dts=66_666!
        dts_us: 66_666,
        duration_us: 33_334,
        is_keyframe: false,
        codec: VideoCodec::Hevc,
        width: 1280,
        height: 720,
        data: Bytes::from(hevc_b),
        codec_config: None,
    });
    ring.push_audio(EncodedAudioPacket {
        track_id: 1,
        kind: AudioTrackKind::GameSystem,
        pts_us: 33_333,
        duration_us: 20_000,
        sample_rate: 48_000,
        channels: 2,
        codec: AudioCodec::Opus,
        data: Bytes::from_static(&[0xFC, 0xFF, 0xFE, 0x11, 0x22, 0x33]),
        audio_specific_config: None,
    });

    let snap_hevc = ring.snapshot(None).expect("hevc+opus snapshot");
    let mut mp4_hevc = Vec::new();
    write_mp4_to_writer(&snap_hevc, &mut mp4_hevc).expect("mux HEVC + Opus");

    let top_h = parse_boxes(&mp4_hevc, 0);
    let moov_h = parse_boxes(top_h[1].payload, top_h[1].offset + 8);
    let traks_h: Vec<&Mp4Box<'_>> = moov_h.iter().filter(|b| &b.box_type == b"trak").collect();
    assert_eq!(traks_h.len(), 2);

    // Check hvc1 + hvcC + ctts version 1 with signed negative offset
    let v_ch = parse_boxes(traks_h[0].payload, traks_h[0].offset + 8);
    let v_mdia = find_child(&v_ch, b"mdia");
    let v_mdia_ch = parse_boxes(v_mdia.payload, v_mdia.offset + 8);
    let v_minf = find_child(&v_mdia_ch, b"minf");
    let v_minf_ch = parse_boxes(v_minf.payload, v_minf.offset + 8);
    let v_stbl = find_child(&v_minf_ch, b"stbl");
    let v_stbl_ch = parse_boxes(v_stbl.payload, v_stbl.offset + 8);

    let v_stsd = find_child(&v_stbl_ch, b"stsd");
    let v_entries = parse_boxes(&v_stsd.payload[8..], v_stsd.offset + 16);
    let v_entry = &v_entries[0];
    assert_eq!(&v_entry.box_type, b"hvc1");
    let hvc1_ch = parse_boxes(&v_entry.payload[78..], v_entry.offset + 8 + 78);
    let hvcc = find_child(&hvc1_ch, b"hvcC");
    assert_eq!(hvcc.payload[0], 1);

    let ctts = find_child(&v_stbl_ch, b"ctts");
    assert_eq!(
        ctts.payload[0], 1,
        "ctts must be version 1 for signed offsets"
    );
    let ctts_count = u32::from_be_bytes(ctts.payload[4..8].try_into().unwrap()) as usize;
    assert_eq!(ctts_count, 3);
    let cto_0 = i32::from_be_bytes(ctts.payload[12..16].try_into().unwrap());
    let cto_1 = i32::from_be_bytes(ctts.payload[20..24].try_into().unwrap());
    let cto_2 = i32::from_be_bytes(ctts.payload[28..32].try_into().unwrap());
    assert_eq!(cto_0, 3_000);
    assert_eq!(cto_1, 6_000);
    assert_eq!(cto_2, -3_000);

    // Check Opus + dOps
    let a_ch = parse_boxes(traks_h[1].payload, traks_h[1].offset + 8);
    let a_mdia = find_child(&a_ch, b"mdia");
    let a_mdia_ch = parse_boxes(a_mdia.payload, a_mdia.offset + 8);
    let a_minf = find_child(&a_mdia_ch, b"minf");
    let a_minf_ch = parse_boxes(a_minf.payload, a_minf.offset + 8);
    let a_stbl = find_child(&a_minf_ch, b"stbl");
    let a_stbl_ch = parse_boxes(a_stbl.payload, a_stbl.offset + 8);
    let a_stsd = find_child(&a_stbl_ch, b"stsd");
    let a_entries = parse_boxes(&a_stsd.payload[8..], a_stsd.offset + 16);
    let a_entry = &a_entries[0];
    assert_eq!(&a_entry.box_type, b"Opus");
    let opus_ch = parse_boxes(&a_entry.payload[28..], a_entry.offset + 8 + 28);
    let dops = find_child(&opus_ch, b"dOps");
    assert_eq!(dops.payload.len(), 11);
    assert_eq!(dops.payload[0], 0);
}

// ============================================================================
// 7. Async Background Exporter & Concurrent Ring Buffer Tests
// ============================================================================

#[test]
fn async_exporter_writes_atomically_while_ring_buffer_ingests_concurrently() {
    let dir = tempdir().expect("create tempdir");
    let ring = Arc::new(ReplayRingBuffer::new(BufferConfig::default()));
    let exporter = ClipExporter::new().expect("spawn cliprs-muxer");

    // Seed initial GOP so snapshots succeed immediately.
    ring.push_video(make_video_pkt(0, 0, 33_333, true, 128, true, None));
    ring.push_audio(make_aac_pkt(
        1,
        AudioTrackKind::GameSystem,
        0,
        21_333,
        vec![0x21; 64],
        None,
    ));

    // Continuously push frames from a producer thread while exporting multiple clips concurrently.
    let producer_ring = Arc::clone(&ring);
    let producer = thread::spawn(move || {
        for i in 1..180i64 {
            let pts = i * 33_333;
            let is_idr = i % 30 == 0;
            producer_ring.push_video(make_video_pkt(pts, pts, 33_333, is_idr, 128, is_idr, None));
            producer_ring.push_audio(make_aac_pkt(
                1,
                AudioTrackKind::GameSystem,
                pts,
                21_333,
                vec![0x21; 64],
                None,
            ));
        }
    });

    let mut receivers = Vec::new();
    for k in 0..3 {
        let snap = ring
            .snapshot_with_tag(None, Some(format!("Game{k}")))
            .expect("concurrent snapshot");
        let out_path = dir.path().join(format!("clip_{k}.mp4"));
        let rx = exporter
            .export_async(snap, out_path)
            .expect("enqueue async export");
        receivers.push(rx);
    }

    producer.join().expect("producer finished cleanly");

    for (k, rx) in receivers.into_iter().enumerate() {
        let report = rx.recv().expect("receive report").expect("mux succeeded");
        assert!(report.output_path.exists());
        assert_eq!(report.metadata.filename, format!("clip_{k}.mp4"));
        assert_eq!(
            report.metadata.game_tag.as_deref(),
            Some(format!("Game{k}").as_str())
        );
        assert_eq!(report.metadata.size_bytes, report.mux_stats.bytes_written);
        // Atomic write must leave no `.mp4.part` file behind.
        let part = dir.path().join(format!("clip_{k}.mp4.part"));
        assert!(
            !part.exists(),
            "temporary .part file should be renamed away"
        );
    }

    exporter.shutdown().expect("clean exporter shutdown");
}

#[test]
fn atomic_file_write_cleans_up_part_file_on_mux_error() {
    let dir = tempdir().expect("create tempdir");
    let out_path = dir.path().join("broken.mp4");
    let invalid_snap = crate::ClipSnapshot {
        origin_pts_us: 0,
        start_pts_us: 0,
        duration_us: 0,
        video_codec: VideoCodec::H264,
        width: 1920,
        height: 1080,
        video_codec_config: None,
        video_packets: Vec::new(),
        audio_tracks: Vec::new(),
        game_tag: None,
    };

    assert!(write_mp4_to_file(&invalid_snap, &out_path).is_err());
    assert!(!out_path.exists());
    assert!(!dir.path().join("broken.mp4.part").exists());
}

// ============================================================================
// 8. Real H.264 + Multi-Track AAC (+ B-frames) End-to-End `ffprobe` Tests
// ============================================================================

fn tool_available(name: &str) -> bool {
    Command::new(name)
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn split_adts_frames(stream: &[u8]) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let mut pos = 0usize;
    while pos + 7 <= stream.len() {
        assert_eq!(stream[pos], 0xFF, "ADTS sync byte 0 at {pos}");
        assert_eq!(stream[pos + 1] & 0xF0, 0xF0, "ADTS sync nibble at {pos}");
        let frame_len = ((usize::from(stream[pos + 3] & 0x03)) << 11)
            | (usize::from(stream[pos + 4]) << 3)
            | (usize::from(stream[pos + 5] & 0xE0) >> 5);
        assert!(frame_len >= 7 && pos + frame_len <= stream.len());
        frames.push(stream[pos..pos + frame_len].to_vec());
        pos += frame_len;
    }
    frames
}

/// Group raw single-slice H.264 Annex-B NALs into access units `(is_keyframe, annex_b_bytes)`.
fn group_h264_annex_b_access_units(bitstream: &[u8]) -> Vec<(bool, Vec<u8>)> {
    let nals = split_annex_b_nals(bitstream);
    let mut aus = Vec::new();
    let mut current = Vec::new();

    for nal in nals {
        let nal_type = nal[0] & 0x1F;
        current.extend_from_slice(&[0, 0, 0, 1]);
        current.extend_from_slice(nal);

        if nal_type == 5 {
            aus.push((true, std::mem::take(&mut current)));
        } else if nal_type == 1 {
            aus.push((false, std::mem::take(&mut current)));
        }
    }
    aus
}

fn run_ffprobe_json(path: &Path) -> serde_json::Value {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
        .expect("run ffprobe");
    assert!(
        out.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("parse ffprobe json")
}

fn verify_ffmpeg_decodes_cleanly(path: &Path) {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("run ffmpeg decode verification");
    assert!(
        out.status.success(),
        "ffmpeg decode failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "expected zero ffmpeg decode errors, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn real_h264_and_three_aac_tracks_verified_with_ffprobe_and_ffmpeg_decode() {
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        return;
    }

    // Generate real H.264 High-profile Annex-B video (2s, 640x360, 30fps, 1s GOP, no B-frames).
    let vid_out = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2:size=640x360:rate=30",
            "-c:v",
            "libx264",
            "-profile:v",
            "high",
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
            "-slices",
            "1",
            "-f",
            "h264",
            "pipe:1",
        ])
        .output()
        .expect("generate real H.264 bitstream");
    assert!(
        vid_out.status.success(),
        "ffmpeg H.264 generation failed: {}",
        String::from_utf8_lossy(&vid_out.stderr)
    );
    let video_aus = group_h264_annex_b_access_units(&vid_out.stdout);
    assert_eq!(video_aus.len(), 60, "expected 60 video frames (2s @ 30fps)");
    assert!(
        video_aus[0].0 && video_aus[30].0,
        "expected keyframes at 0 and 30"
    );

    // Generate 3 distinct real AAC-LC ADTS streams (440 Hz Game, 880 Hz Mic, 660 Hz VoiceChat).
    let gen_aac = |freq: u32| -> Vec<Vec<u8>> {
        let out = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency={freq}:sample_rate=48000:duration=2"),
                "-ac",
                "2",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "-f",
                "adts",
                "pipe:1",
            ])
            .output()
            .expect("generate real AAC ADTS stream");
        assert!(out.status.success());
        split_adts_frames(&out.stdout)
    };

    let aac_game = gen_aac(440);
    let aac_mic = gen_aac(880);
    let aac_voice = gen_aac(660);
    assert!(aac_game.len() >= 90);

    // Feed everything through ReplayRingBuffer with `codec_config: None` and `audio_specific_config: None`
    // so both inline SPS/PPS extraction, ADTS stripping, and ASC synthesis are exercised end-to-end!
    let ring = ReplayRingBuffer::new(BufferConfig {
        duration_secs: 15,
        max_memory_mb: 64,
        pre_roll_margin_secs: 0,
    });

    for (idx, (is_keyframe, au_bytes)) in video_aus.into_iter().enumerate() {
        let pts = (idx as i64 * 1_000_000) / 30;
        let next_pts = ((idx as i64 + 1) * 1_000_000) / 30;
        ring.push_video(EncodedVideoPacket {
            pts_us: pts,
            dts_us: pts,
            duration_us: (next_pts - pts) as u64,
            is_keyframe,
            codec: VideoCodec::H264,
            width: 640,
            height: 360,
            data: Bytes::from(au_bytes),
            codec_config: None,
        });
    }

    for (idx, frame) in aac_game.into_iter().enumerate() {
        let pts = (idx as i64 * 1_024 * 1_000_000) / 48_000;
        // Track 1: keep ADTS header intact to verify muxer ADTS stripping on real AAC!
        ring.push_audio(make_aac_pkt(
            1,
            AudioTrackKind::GameSystem,
            pts,
            21_333,
            frame,
            None,
        ));
    }

    for (idx, frame) in aac_mic.into_iter().enumerate() {
        let pts = (idx as i64 * 1_024 * 1_000_000) / 48_000;
        // Track 2: pre-stripped raw AAC frame
        let raw = strip_adts_header(&frame).to_vec();
        ring.push_audio(make_aac_pkt(
            2,
            AudioTrackKind::Microphone,
            pts,
            21_333,
            raw,
            None,
        ));
    }

    // Track 3: delayed by 200ms to test `edts`/`elst` alignment in real ffprobe!
    for (idx, frame) in aac_voice.into_iter().take(80).enumerate() {
        let pts = 200_000 + (idx as i64 * 1_024 * 1_000_000) / 48_000;
        ring.push_audio(make_aac_pkt(
            3,
            AudioTrackKind::VoiceChat,
            pts,
            21_333,
            frame,
            None,
        ));
    }

    let snap = ring
        .snapshot_with_tag(None, Some("RealE2E".to_string()))
        .expect("snapshot real media");
    let dir = tempdir().expect("tempdir");
    let out_mp4 = dir.path().join("real_multitrack.mp4");

    let exporter = ClipExporter::new().expect("spawn exporter");
    let report = exporter
        .export_async(snap, out_mp4.clone())
        .expect("submit")
        .recv()
        .expect("recv")
        .expect("export ok");
    exporter.shutdown().expect("shutdown");

    assert!(report.mux_stats.fast_start);
    assert_eq!(report.mux_stats.video_samples, 60);
    assert_eq!(report.mux_stats.audio_tracks, 3);

    // Probe with real ffprobe!
    let probe = run_ffprobe_json(&out_mp4);
    let streams = probe["streams"].as_array().expect("streams array");
    assert_eq!(
        streams.len(),
        4,
        "expected 1 video + 3 audio streams in ffprobe"
    );

    // Stream 0: H.264 640x360
    assert_eq!(streams[0]["codec_type"], "video");
    assert_eq!(streams[0]["codec_name"], "h264");
    assert_eq!(streams[0]["width"], 640);
    assert_eq!(streams[0]["height"], 360);
    assert_eq!(streams[0]["nb_frames"], "60");

    // Streams 1..=3: 3 independent AAC-LC stereo 48 kHz tracks with human-readable handler names
    let expected_handlers = ["Game Audio", "Microphone", "Voice Chat"];
    for (i, expected_handler) in expected_handlers.iter().enumerate() {
        let s = &streams[i + 1];
        assert_eq!(s["codec_type"], "audio");
        assert_eq!(s["codec_name"], "aac");
        assert_eq!(s["sample_rate"], "48000");
        assert_eq!(s["channels"], 2);
        assert_eq!(s["tags"]["handler_name"], *expected_handler);
    }

    // Track 3 (`Voice Chat`) must reflect its 200ms `edts`/`elst` start offset in ffprobe!
    let voice_start: f64 = streams[3]["start_time"]
        .as_str()
        .expect("start_time str")
        .parse()
        .expect("parse float");
    assert!(
        (voice_start - 0.2).abs() < 0.02,
        "expected Voice Chat start_time ≈ 0.2s, got {voice_start}"
    );

    // Decode EVERY video & audio frame with ffmpeg to prove zero bitstream/container errors!
    verify_ffmpeg_decodes_cleanly(&out_mp4);
}

fn group_hevc_annex_b_access_units(bitstream: &[u8]) -> Vec<(bool, Vec<u8>)> {
    let nals = split_annex_b_nals(bitstream);
    let mut aus = Vec::new();
    let mut current = Vec::new();

    for nal in nals {
        let nal_type = (nal[0] >> 1) & 0x3F;
        current.extend_from_slice(&[0, 0, 0, 1]);
        current.extend_from_slice(nal);

        // VCL NAL unit types in HEVC are 0..=31; IRAP/IDR keyframes are 16..=21.
        if nal_type <= 31 {
            let is_idr = matches!(nal_type, 16..=21);
            aus.push((is_idr, std::mem::take(&mut current)));
        }
    }
    aus
}

#[test]
fn real_hevc_and_aac_verified_with_ffprobe_and_ffmpeg_decode() {
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        return;
    }

    let vid_out = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2:size=320x240:rate=30",
            "-c:v",
            "libx265",
            "-pix_fmt",
            "yuv420p",
            "-x265-params",
            "log-level=error:keyint=30:min-keyint=30:scenecut=0:bframes=0",
            "-f",
            "hevc",
            "pipe:1",
        ])
        .output()
        .expect("run ffmpeg libx265");
    if !vid_out.status.success() {
        // Skip gracefully if libx265 is not compiled into ffmpeg on this host.
        return;
    }

    let video_aus = group_hevc_annex_b_access_units(&vid_out.stdout);
    assert_eq!(video_aus.len(), 60, "expected 60 HEVC frames (2s @ 30fps)");
    assert!(video_aus[0].0, "first HEVC frame must be an IDR keyframe");

    let aac_out = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=523:sample_rate=48000:duration=2",
            "-ac",
            "2",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-f",
            "adts",
            "pipe:1",
        ])
        .output()
        .expect("generate AAC");
    assert!(aac_out.status.success());
    let aac_frames = split_adts_frames(&aac_out.stdout);

    let ring = ReplayRingBuffer::new(BufferConfig::default());
    for (idx, (is_keyframe, au_bytes)) in video_aus.into_iter().enumerate() {
        let pts = (idx as i64 * 1_000_000) / 30;
        let next_pts = ((idx as i64 + 1) * 1_000_000) / 30;
        ring.push_video(EncodedVideoPacket {
            pts_us: pts,
            dts_us: pts,
            duration_us: (next_pts - pts) as u64,
            is_keyframe,
            codec: VideoCodec::Hevc,
            width: 320,
            height: 240,
            data: Bytes::from(au_bytes),
            codec_config: None,
        });
    }
    for (idx, frame) in aac_frames.into_iter().enumerate() {
        let pts = (idx as i64 * 1_024 * 1_000_000) / 48_000;
        ring.push_audio(make_aac_pkt(
            1,
            AudioTrackKind::GameSystem,
            pts,
            21_333,
            frame,
            None,
        ));
    }

    let snap = ring.snapshot(None).expect("HEVC snapshot");
    let dir = tempdir().expect("tempdir");
    let out_mp4 = dir.path().join("real_hevc.mp4");
    write_mp4_to_file(&snap, &out_mp4).expect("mux HEVC MP4");

    let probe = run_ffprobe_json(&out_mp4);
    let streams = probe["streams"].as_array().expect("streams");
    assert_eq!(streams.len(), 2);
    assert_eq!(streams[0]["codec_name"], "hevc");
    assert_eq!(streams[0]["width"], 320);
    assert_eq!(streams[0]["height"], 240);
    assert_eq!(streams[1]["codec_name"], "aac");

    verify_ffmpeg_decodes_cleanly(&out_mp4);
}

#[test]
fn exporter_fire_and_forget_and_error_validation() {
    let ring = ReplayRingBuffer::new(BufferConfig::default());
    ring.push_video(make_video_pkt(0, 0, 33_333, true, 64, true, None));
    assert!(ring.snapshot(Some(0)).is_err());

    // Fire-and-forget submit with reply = None; shutdown() must wait until file lands on disk.
    let snap = ring.snapshot(Some(5)).expect("snapshot");
    let dir = tempdir().expect("tempdir");
    let out_path = dir.path().join("nested").join("fire_and_forget.mp4");
    let exporter = ClipExporter::with_capacity(4).expect("exporter");
    exporter
        .submit(snap, out_path.clone(), None)
        .expect("submit");
    exporter.shutdown().expect("shutdown drains queued job");
    assert!(out_path.exists());

    // PCM audio track cannot be muxed directly into MP4.
    let ring_pcm = ReplayRingBuffer::new(BufferConfig::default());
    ring_pcm.push_video(make_video_pkt(0, 0, 33_333, true, 64, true, None));
    ring_pcm.push_audio(EncodedAudioPacket {
        track_id: 1,
        kind: AudioTrackKind::GameSystem,
        pts_us: 0,
        duration_us: 20_000,
        sample_rate: 48_000,
        channels: 2,
        codec: AudioCodec::Pcm,
        data: Bytes::from_static(&[0u8; 64]),
        audio_specific_config: None,
    });
    let pcm_snap = ring_pcm.snapshot(None).expect("pcm snapshot");
    assert!(write_mp4_to_writer(&pcm_snap, Vec::new()).is_err());
}
