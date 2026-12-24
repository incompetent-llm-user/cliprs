use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;

use bytes::Bytes;
use cliprs_buffer::bitstream::{split_annex_b_nals, strip_adts_header};
use cliprs_buffer::{
    write_mp4_to_file, write_mp4_to_writer, AudioTrackSnapshot, ClipSnapshot, ReplayRingBuffer,
};
use cliprs_common::{
    AudioCodec, AudioTrackKind, BufferConfig, EncodedAudioPacket, EncodedVideoPacket, VideoCodec,
};
use tempfile::tempdir;

use crate::compress::{
    adjust_video_bitrate_for_mf_aac, calculate_compression_plan, compress_for_target,
    snap_mf_aac_bytes_per_sec, CompressOptions, CompressionTarget, PcmTrackMixer, BYTES_PER_MB,
    DISCORD_FREE_TARGET_MB,
};
use crate::demux::{parse_mp4, parse_mp4_reader, probe_clip};
use crate::thumbnail::{bgrx_to_rgba_top_down, extract_preview_frame_rgba, extract_thumbnail};
use crate::trim::{
    convert_length_prefixed_to_annex_b, trim_clip, trim_clip_lossless, trim_clip_precise,
    TrimOptions,
};

// Minimal synthetic parameter sets for fast pure-Rust unit tests (matching cliprs-buffer tests).
const TEST_H264_SPS: &[u8] = &[0x67, 0x42, 0xC0, 0x1F, 0xD9, 0x00, 0xA0, 0x47, 0xFE, 0x88];
const TEST_H264_PPS: &[u8] = &[0x68, 0xCE, 0x38, 0x80];
const TEST_HEVC_VPS: &[u8] = &[0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0x00, 0x00];
const TEST_HEVC_SPS: &[u8] = &[
    0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78, 0xA0,
    0x02, 0x80, 0x80,
];
const TEST_HEVC_PPS: &[u8] = &[0x44, 0x01, 0xC1, 0x73, 0xD1, 0x89];

fn tool_available(tool: &str) -> bool {
    Command::new(tool)
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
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
        .args(["-map", "0", "-f", "null", "-"])
        .output()
        .expect("run ffmpeg decode verification");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stderr.trim().is_empty(),
        "ffmpeg reported decode errors for '{}': status={}, stderr={}",
        path.display(),
        out.status,
        stderr
    );
}

fn split_adts_frames(stream: &[u8]) -> Vec<Vec<u8>> {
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

fn group_h264_annex_b_access_units(bitstream: &[u8]) -> Vec<(bool, Vec<u8>)> {
    let nals = split_annex_b_nals(bitstream);
    let mut aus = Vec::new();
    let mut current = Vec::new();
    for nal in nals {
        let nal_type = nal[0] & 0x1F;
        current.extend_from_slice(&[0, 0, 0, 1]);
        current.extend_from_slice(nal);
        // VCL NAL unit types in H.264 are 1..=5; 5 is IDR slice.
        if (1..=5).contains(&nal_type) {
            let is_idr = nal_type == 5;
            aus.push((is_idr, std::mem::take(&mut current)));
        }
    }
    aus
}

fn generate_real_multitrack_mp4(
    output_path: &Path,
    duration_secs: u32,
    width: u32,
    height: u32,
    fps: u32,
    gop_frames: u32,
) {
    let size_arg = format!("{width}x{height}");
    let lavfi_src = format!("testsrc2=duration={duration_secs}:size={size_arg}:rate={fps}");
    let gop_str = gop_frames.to_string();

    let vid_out = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &lavfi_src,
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            &gop_str,
            "-keyint_min",
            &gop_str,
            "-sc_threshold",
            "0",
            "-bf",
            "0",
            "-b:v",
            "2500k",
            "-f",
            "h264",
            "pipe:1",
        ])
        .output()
        .expect("generate real H.264 stream");
    assert!(
        vid_out.status.success(),
        "ffmpeg H.264 failed: {}",
        String::from_utf8_lossy(&vid_out.stderr)
    );
    let video_aus = group_h264_annex_b_access_units(&vid_out.stdout);
    assert_eq!(
        video_aus.len(),
        (duration_secs * fps) as usize,
        "unexpected H.264 frame count"
    );

    let gen_aac = |freq: u32, dur: u32| -> Vec<Vec<u8>> {
        let src = format!("sine=frequency={freq}:sample_rate=48000:duration={dur}");
        let out = Command::new("ffmpeg")
            .args([
                "-v", "error", "-f", "lavfi", "-i", &src, "-ac", "2", "-c:a", "aac", "-b:a",
                "128k", "-f", "adts", "pipe:1",
            ])
            .output()
            .expect("generate real AAC stream");
        assert!(out.status.success(), "ffmpeg AAC failed");
        split_adts_frames(&out.stdout)
    };

    let aac_game = gen_aac(440, duration_secs);
    let aac_mic = gen_aac(660, duration_secs);
    let aac_voice = gen_aac(880, duration_secs);

    let ring = ReplayRingBuffer::new(BufferConfig {
        duration_secs: duration_secs + 10,
        max_memory_mb: 128,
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

    for (idx, frame) in aac_game.into_iter().enumerate() {
        let pts = (idx as i64 * 1_024 * 1_000_000) / 48_000;
        ring.push_audio(EncodedAudioPacket {
            track_id: 1,
            kind: AudioTrackKind::GameSystem,
            pts_us: pts,
            duration_us: 21_333,
            sample_rate: 48_000,
            channels: 2,
            codec: AudioCodec::Aac,
            data: Bytes::from(frame),
            audio_specific_config: None,
        });
    }

    for (idx, frame) in aac_mic.into_iter().enumerate() {
        let pts = (idx as i64 * 1_024 * 1_000_000) / 48_000;
        let raw = strip_adts_header(&frame).to_vec();
        ring.push_audio(EncodedAudioPacket {
            track_id: 2,
            kind: AudioTrackKind::Microphone,
            pts_us: pts,
            duration_us: 21_333,
            sample_rate: 48_000,
            channels: 2,
            codec: AudioCodec::Aac,
            data: Bytes::from(raw),
            audio_specific_config: None,
        });
    }

    // Track 3 delayed by 200ms to test `edts`/`elst` roundtrip through demux + trim!
    for (idx, frame) in aac_voice.into_iter().enumerate() {
        let pts = 200_000 + (idx as i64 * 1_024 * 1_000_000) / 48_000;
        if pts >= i64::from(duration_secs) * 1_000_000 {
            break;
        }
        ring.push_audio(EncodedAudioPacket {
            track_id: 3,
            kind: AudioTrackKind::VoiceChat,
            pts_us: pts,
            duration_us: 21_333,
            sample_rate: 48_000,
            channels: 2,
            codec: AudioCodec::Aac,
            data: Bytes::from(frame),
            audio_specific_config: None,
        });
    }

    let snap = ring
        .snapshot_with_tag(None, Some("TestGame".to_string()))
        .expect("snapshot real media");
    write_mp4_to_file(&snap, output_path).expect("mux real multitrack MP4");
}

// ============================================================================
// 1. Target-Size Discord Bitrate Calculator Unit Tests
// ============================================================================

#[test]
fn compression_plan_discord_9_5mb_durations_scale_bitrate_audio_and_resolution() {
    let durations = [10.0, 30.0, 60.0, 120.0, 300.0, 600.0];
    let mut prev_video_bps = u64::MAX;
    let mut prev_audio_bps = u64::MAX;
    let mut prev_pixels = u64::MAX;

    let mut plans = Vec::new();
    for &dur in &durations {
        let target = CompressionTarget::discord(dur, 1920, 1080, 60.0, 3);
        let plan = calculate_compression_plan(&target).expect("valid discord plan");

        assert_eq!(
            plan.target_bytes,
            (DISCORD_FREE_TARGET_MB * BYTES_PER_MB).floor() as u64
        );
        assert!(
            plan.estimated_total_bytes <= plan.target_bytes,
            "duration {dur}s: estimated {} > target {}",
            plan.estimated_total_bytes,
            plan.target_bytes
        );
        assert_eq!(plan.output_audio_tracks, 1, "Discord mixes to 1 track");
        assert!(plan.video_bitrate_bps > 0);
        assert!(plan.max_video_bitrate_bps >= plan.video_bitrate_bps);
        assert!(plan.vbv_bufsize_bits >= plan.video_bitrate_bps);
        assert_eq!(plan.output_width % 2, 0);
        assert_eq!(plan.output_height % 2, 0);
        assert!(plan.output_width <= 1920 && plan.output_height <= 1080);
        assert!(plan.output_fps <= 60.0);
        assert!(plan.two_pass);

        assert!(
            plan.video_bitrate_bps < prev_video_bps,
            "video bitrate must decrease monotonically as duration grows ({dur}s)"
        );
        assert!(
            plan.audio_bitrate_bps <= prev_audio_bps,
            "audio bitrate must step down monotonically ({dur}s)"
        );
        let pixels = u64::from(plan.output_width) * u64::from(plan.output_height);
        assert!(
            pixels <= prev_pixels,
            "output resolution must never increase as duration grows ({dur}s)"
        );

        prev_video_bps = plan.video_bitrate_bps;
        prev_audio_bps = plan.audio_bitrate_bps;
        prev_pixels = pixels;
        plans.push(plan);
    }

    // Specific expected scaling behavior across Discord 9.5 MB durations:
    // 10s: generous bitrate -> keeps 1080p60 + 128 kbps audio
    assert_eq!(
        (plans[0].output_width, plans[0].output_height),
        (1920, 1080)
    );
    assert_eq!(plans[0].output_fps, 60.0);
    assert_eq!(plans[0].audio_bitrate_bps, 128_000);

    // 30s: steps down to 720p60 + 128 kbps audio
    assert_eq!((plans[1].output_width, plans[1].output_height), (1280, 720));
    assert_eq!(plans[1].audio_bitrate_bps, 128_000);

    // 60s: 720p30 + 96 kbps audio
    assert_eq!((plans[2].output_width, plans[2].output_height), (1280, 720));
    assert_eq!(plans[2].output_fps, 30.0);
    assert_eq!(plans[2].audio_bitrate_bps, 96_000);

    // 120s: 540p30 + 64 kbps audio
    assert_eq!((plans[3].output_width, plans[3].output_height), (960, 540));
    assert_eq!(plans[3].audio_bitrate_bps, 64_000);

    // 300s: 360p + 48 kbps audio
    assert_eq!(plans[4].output_height, 360);
    assert_eq!(plans[4].audio_bitrate_bps, 48_000);

    // 600s: 360p + 32 kbps audio
    assert_eq!(plans[5].output_height, 360);
    assert_eq!(plans[5].audio_bitrate_bps, 32_000);
}

#[test]
fn compression_plan_custom_targets_8mb_25mb_50mb() {
    let p8 = calculate_compression_plan(&CompressionTarget {
        duration_secs: 60.0,
        target_size_mb: 8.0,
        source_width: 1920,
        source_height: 1080,
        source_fps: 60.0,
        audio_tracks: 1,
        mix_audio_to_single_track: true,
    })
    .expect("8 MB plan");

    let p25 = calculate_compression_plan(&CompressionTarget {
        duration_secs: 60.0,
        target_size_mb: 25.0,
        source_width: 1920,
        source_height: 1080,
        source_fps: 60.0,
        audio_tracks: 1,
        mix_audio_to_single_track: true,
    })
    .expect("25 MB plan");

    let p50 = calculate_compression_plan(&CompressionTarget {
        duration_secs: 60.0,
        target_size_mb: 50.0,
        source_width: 1920,
        source_height: 1080,
        source_fps: 60.0,
        audio_tracks: 1,
        mix_audio_to_single_track: true,
    })
    .expect("50 MB plan");

    assert!(p8.estimated_total_bytes <= p8.target_bytes);
    assert!(p25.estimated_total_bytes <= p25.target_bytes);
    assert!(p50.estimated_total_bytes <= p50.target_bytes);

    assert!(p8.video_bitrate_bps < p25.video_bitrate_bps);
    assert!(p25.video_bitrate_bps < p50.video_bitrate_bps);

    // At 50 MB for 60s (~6.6 Mbps), 1080p60 stays full 1080p!
    assert_eq!((p50.output_width, p50.output_height), (1920, 1080));
    assert_eq!(p50.audio_bitrate_bps, 128_000);
}

#[test]
fn compression_plan_multitrack_vs_mixed_audio_scaling() {
    let mixed = calculate_compression_plan(&CompressionTarget {
        duration_secs: 60.0,
        target_size_mb: 9.5,
        source_width: 1920,
        source_height: 1080,
        source_fps: 60.0,
        audio_tracks: 3,
        mix_audio_to_single_track: true,
    })
    .expect("mixed plan");

    let unmixed = calculate_compression_plan(&CompressionTarget {
        duration_secs: 60.0,
        target_size_mb: 9.5,
        source_width: 1920,
        source_height: 1080,
        source_fps: 60.0,
        audio_tracks: 3,
        mix_audio_to_single_track: false,
    })
    .expect("unmixed plan");

    let silent = calculate_compression_plan(&CompressionTarget {
        duration_secs: 60.0,
        target_size_mb: 9.5,
        source_width: 1920,
        source_height: 1080,
        source_fps: 60.0,
        audio_tracks: 0,
        mix_audio_to_single_track: false,
    })
    .expect("silent plan");

    assert_eq!(mixed.output_audio_tracks, 1);
    assert_eq!(unmixed.output_audio_tracks, 3);
    assert_eq!(silent.output_audio_tracks, 0);
    assert_eq!(silent.audio_bitrate_bps, 0);

    // Unmixed 3-track clip steps per-track audio bitrate lower than single-track mixdown
    // so video isn't starved, yet mixed still gives video strictly more bitrate overall!
    assert!(unmixed.audio_bitrate_bps <= mixed.audio_bitrate_bps);
    assert!(mixed.video_bitrate_bps > unmixed.video_bitrate_bps);
    assert!(silent.video_bitrate_bps > mixed.video_bitrate_bps);

    assert!(mixed.estimated_total_bytes <= mixed.target_bytes);
    assert!(unmixed.estimated_total_bytes <= unmixed.target_bytes);
    assert!(silent.estimated_total_bytes <= silent.target_bytes);
}

#[test]
fn compression_plan_never_upscales_and_enforces_even_dimensions() {
    // Small 640x360 source at huge 50 MB budget must never upscale above 640x360 or 30fps.
    let small = calculate_compression_plan(&CompressionTarget {
        duration_secs: 10.0,
        target_size_mb: 50.0,
        source_width: 640,
        source_height: 360,
        source_fps: 30.0,
        audio_tracks: 1,
        mix_audio_to_single_track: true,
    })
    .expect("small source plan");
    assert_eq!((small.output_width, small.output_height), (640, 360));
    assert_eq!(small.output_fps, 30.0);

    // Odd dimensions & ultrawide aspect ratios always resolve to even dimensions <= source.
    let odd_ultrawide = calculate_compression_plan(&CompressionTarget {
        duration_secs: 60.0,
        target_size_mb: 9.5,
        source_width: 3441,
        source_height: 1441,
        source_fps: 60.0,
        audio_tracks: 2,
        mix_audio_to_single_track: true,
    })
    .expect("ultrawide plan");
    assert_eq!(odd_ultrawide.output_width % 2, 0);
    assert_eq!(odd_ultrawide.output_height % 2, 0);
    assert!(odd_ultrawide.output_width <= 3440);
    assert!(odd_ultrawide.output_height <= 1440);
    assert!(odd_ultrawide.estimated_total_bytes <= odd_ultrawide.target_bytes);
}

#[test]
fn compression_plan_strict_size_invariant_across_dense_matrix() {
    let durations = [1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0];
    let sizes_mb = [0.2, 1.0, 5.0, 8.0, 9.5, 25.0, 50.0, 100.0];
    let track_counts = [0u32, 1, 2, 3];

    for &dur in &durations {
        for &mb in &sizes_mb {
            for &tracks in &track_counts {
                for mix in [true, false] {
                    let plan = calculate_compression_plan(&CompressionTarget {
                        duration_secs: dur,
                        target_size_mb: mb,
                        source_width: 1920,
                        source_height: 1080,
                        source_fps: 60.0,
                        audio_tracks: tracks,
                        mix_audio_to_single_track: mix,
                    })
                    .expect("valid matrix entry");

                    assert!(
                        plan.estimated_total_bytes <= plan.target_bytes,
                        "INVARIANT VIOLATED dur={dur} mb={mb} tracks={tracks} mix={mix}: est {} > target {}",
                        plan.estimated_total_bytes,
                        plan.target_bytes
                    );
                    assert_eq!(plan.output_width % 2, 0);
                    assert_eq!(plan.output_height % 2, 0);
                }
            }
        }
    }
}

#[test]
fn compression_plan_rejects_invalid_inputs() {
    let base = CompressionTarget::default();

    for bad_dur in [0.0, -1.0, -60.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut t = base.clone();
        t.duration_secs = bad_dur;
        assert!(
            calculate_compression_plan(&t).is_err(),
            "expected error for duration_secs={bad_dur}"
        );
    }

    for bad_mb in [0.1, 0.05, 0.0, -5.0, f64::NAN, f64::INFINITY] {
        let mut t = base.clone();
        t.target_size_mb = bad_mb;
        assert!(
            calculate_compression_plan(&t).is_err(),
            "expected error for target_size_mb={bad_mb}"
        );
    }

    let mut bad_w = base.clone();
    bad_w.source_width = 0;
    assert!(calculate_compression_plan(&bad_w).is_err());

    let mut bad_h = base.clone();
    bad_h.source_height = 1;
    assert!(calculate_compression_plan(&bad_h).is_err());

    for bad_fps in [0.0f32, -30.0, f32::NAN, f32::INFINITY] {
        let mut t = base.clone();
        t.source_fps = bad_fps;
        assert!(calculate_compression_plan(&t).is_err());
    }
}

// ============================================================================
// 2. Pure-Rust Demuxer, Bitstream Conversion & RGB Helper Unit Tests
// ============================================================================

#[test]
fn demux_roundtrips_synthetic_bframes_hevc_and_opus_tracks() {
    // Build a multi-track HEVC + Opus + AAC synthetic clip with B-frame composition offsets
    // and delayed audio edit list, then verify pure-Rust demuxer recovers exact tables.
    let mut hevc_cfg = Vec::new();
    hevc_cfg.extend_from_slice(&[0, 0, 0, 1]);
    hevc_cfg.extend_from_slice(TEST_HEVC_VPS);
    hevc_cfg.extend_from_slice(&[0, 0, 0, 1]);
    hevc_cfg.extend_from_slice(TEST_HEVC_SPS);
    hevc_cfg.extend_from_slice(&[0, 0, 0, 1]);
    hevc_cfg.extend_from_slice(TEST_HEVC_PPS);

    // 4 frames with B-frame reordering: DTS = 0, 33333, 66666, 100000; PTS = 33333, 100000, 66666, 133333
    let timings = [
        (33_333i64, 0i64, true),
        (100_000, 33_333, false),
        (66_666, 66_666, false),
        (133_333, 100_000, false),
    ];
    let mut video_packets = Vec::new();
    for (pts_us, dts_us, is_kf) in timings {
        let mut data = Vec::new();
        data.extend_from_slice(&[0, 0, 0, 1]);
        // HEVC IDR_W_RADL (type 19 -> byte0 = 19<<1 = 0x26) or TRAIL_R (type 1 -> byte0 = 0x02)
        if is_kf {
            data.extend_from_slice(&[0x26, 0x01, 0xAF, 0x01, 0x02, 0x03]);
        } else {
            data.extend_from_slice(&[0x02, 0x01, 0xBE, 0x04, 0x05, 0x06]);
        }
        video_packets.push(EncodedVideoPacket {
            pts_us,
            dts_us,
            duration_us: 33_333,
            is_keyframe: is_kf,
            codec: VideoCodec::Hevc,
            width: 1280,
            height: 720,
            data: Bytes::from(data),
            codec_config: None,
        });
    }

    let opus_packets = (0..5)
        .map(|i| EncodedAudioPacket {
            track_id: 2,
            kind: AudioTrackKind::Microphone,
            pts_us: 33_333 + 100_000 + i * 20_000, // 100ms delay after video first PTS
            duration_us: 20_000,
            sample_rate: 48_000,
            channels: 1,
            codec: AudioCodec::Opus,
            data: Bytes::from(vec![0xFC, 0x01, 0x02, 0x03, i as u8]),
            audio_specific_config: None,
        })
        .collect();

    let snapshot = ClipSnapshot {
        origin_pts_us: 0,
        start_pts_us: 33_333,
        duration_us: 200_000,
        video_codec: VideoCodec::Hevc,
        width: 1280,
        height: 720,
        video_codec_config: Some(Bytes::from(hevc_cfg)),
        video_packets,
        audio_tracks: vec![AudioTrackSnapshot {
            track_id: 2,
            kind: AudioTrackKind::Microphone,
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 1,
            audio_specific_config: None,
            packets: opus_packets,
        }],
        game_tag: Some("HevcTest".to_string()),
    };

    let mut mp4_bytes = Vec::new();
    let mux_stats = write_mp4_to_writer(&snapshot, &mut mp4_bytes).expect("mux HEVC+Opus");
    let len = mp4_bytes.len() as u64;
    let mut cursor = Cursor::new(mp4_bytes);
    let demuxed = parse_mp4_reader(&mut cursor, len, PathBuf::from("synthetic.mp4"))
        .expect("demux HEVC+Opus");

    assert!(demuxed.fast_start);
    assert_eq!(demuxed.video.codec, VideoCodec::Hevc);
    assert_eq!((demuxed.video.width, demuxed.video.height), (1280, 720));
    assert_eq!(demuxed.video.samples.len(), 4);
    assert_eq!(demuxed.video.keyframe_indices, vec![0]);
    // Edit list shifts initial B-frame PTS back to 0!
    assert_eq!(demuxed.video.samples[0].pts_us, 0);
    assert!(
        demuxed.video.samples[1].pts_us > demuxed.video.samples[2].pts_us,
        "B-frame ctts ordering must be preserved"
    );

    assert_eq!(demuxed.audio_tracks.len(), 1);
    let audio = &demuxed.audio_tracks[0];
    assert_eq!(audio.codec, AudioCodec::Opus);
    assert_eq!(audio.kind, AudioTrackKind::Microphone);
    assert_eq!(audio.label, "Microphone");
    assert_eq!(audio.channels, 1);
    assert_eq!(audio.sample_rate, 48_000);
    assert_eq!(audio.samples.len(), 5);
    // 100ms edit-list empty edit delay preserved!
    assert!((audio.samples[0].pts_us - 100_000).abs() <= 1_500);

    let probe = demuxed.to_probe();
    assert_eq!(probe.size_bytes, mux_stats.bytes_written);
    assert_eq!(probe.audio_tracks.len(), 1);
    assert_eq!(probe.keyframe_timestamps_secs.len(), 1);
}

#[test]
fn demux_rejects_corrupt_and_non_mp4_inputs() {
    let mut empty = Cursor::new(Vec::<u8>::new());
    assert!(parse_mp4_reader(&mut empty, 0, PathBuf::from("empty.mp4")).is_err());

    let garbage = vec![
        0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A,
        0x0B, 0x0C, 0x0D,
    ];
    let len = garbage.len() as u64;
    let mut cur = Cursor::new(garbage);
    assert!(parse_mp4_reader(&mut cur, len, PathBuf::from("bad.mp4")).is_err());
}

#[test]
fn length_prefixed_to_annex_b_handles_ambiguous_lengths_and_trailing_zeros() {
    // Regression guard: NAL length = 300 (0x0000012C) begins with `00 00 01`!
    // Converting explicitly to 4-byte Annex-B ensures cliprs-buffer never mis-parses it.
    let mut sample = Vec::new();
    let nal1_len = 300u32;
    sample.extend_from_slice(&nal1_len.to_be_bytes());
    sample.push(0x41); // non-IDR slice header
    sample.resize(sample.len() + 297, 0x5A);
    sample.extend_from_slice(&[0x00, 0x00]); // trailing zero bytes inside NAL 1

    let nal2 = [0x65, 0x88, 0x84, 0x21];
    sample.extend_from_slice(&(nal2.len() as u32).to_be_bytes());
    sample.extend_from_slice(&nal2);

    let annex_b = convert_length_prefixed_to_annex_b(&sample, 4).expect("convert 4-byte AVCC");
    let split = split_annex_b_nals(&annex_b);
    assert_eq!(split.len(), 2);
    assert_eq!(split[0].len(), 300);
    assert_eq!(split[0][0], 0x41);
    assert_eq!(&split[0][298..300], &[0x00, 0x00]);
    assert_eq!(split[1], &nal2);

    // 2-byte NAL length prefix support:
    let mut sample_2b = Vec::new();
    sample_2b.extend_from_slice(&(nal2.len() as u16).to_be_bytes());
    sample_2b.extend_from_slice(&nal2);
    let annex_b_2 = convert_length_prefixed_to_annex_b(&sample_2b, 2).expect("convert 2-byte AVCC");
    assert_eq!(split_annex_b_nals(&annex_b_2), vec![&nal2[..]]);
}

#[test]
fn bgrx_to_rgba_handles_top_down_padding_and_bottom_up_stride() {
    // 2x2 image:
    // top row:    pixel(0,0) = Red (B=0, G=0, R=255), pixel(1,0) = Green (B=0, G=255, R=0)
    // bottom row: pixel(0,1) = Blue (B=255, G=0, R=0), pixel(1,1) = White (B=255, G=255, R=255)
    // Stride = 12 bytes (8 bytes pixels + 4 bytes padding)
    let top_down = vec![
        0, 0, 255, 0, 0, 255, 0, 0, 99, 99, 99, 99, // row 0 + padding
        255, 0, 0, 0, 255, 255, 255, 0, 88, 88, 88, 88, // row 1 + padding
    ];
    let rgba = bgrx_to_rgba_top_down(&top_down, 2, 2, 12).expect("top-down convert");
    assert_eq!(
        rgba,
        vec![
            255, 0, 0, 255, 0, 255, 0, 255, // row 0: R, G
            0, 0, 255, 255, 255, 255, 255, 255, // row 1: B, W
        ]
    );

    // Bottom-up DIB (negative stride = -8): row 0 in memory is bottom row!
    let bottom_up = vec![
        255, 0, 0, 0, 255, 255, 255, 0, // bottom row stored first
        0, 0, 255, 0, 0, 255, 0, 0, // top row stored second
    ];
    let rgba_bu = bgrx_to_rgba_top_down(&bottom_up, 2, 2, -8).expect("bottom-up convert");
    assert_eq!(rgba_bu, rgba);
}

#[test]
fn lossless_trim_works_pure_rust_without_ffmpeg() {
    // Pure-Rust synthetic multi-GOP H.264 + 2-track AAC clip (runs even without ffmpeg).
    let mut cfg = Vec::new();
    cfg.extend_from_slice(&[0, 0, 0, 1]);
    cfg.extend_from_slice(TEST_H264_SPS);
    cfg.extend_from_slice(&[0, 0, 0, 1]);
    cfg.extend_from_slice(TEST_H264_PPS);

    let ring = ReplayRingBuffer::new(BufferConfig::default());
    // 3 GOPs of 2 seconds each (0s, 2s, 4s) at 10 fps = 60 frames
    for idx in 0..60i64 {
        let is_kf = idx % 20 == 0;
        let mut data = Vec::new();
        data.extend_from_slice(&[0, 0, 0, 1, if is_kf { 0x65 } else { 0x41 }]);
        data.resize(300, (idx as u8).wrapping_add(1)); // exercise ~300-byte NAL lengths!
        ring.push_video(EncodedVideoPacket {
            pts_us: idx * 100_000,
            dts_us: idx * 100_000,
            duration_us: 100_000,
            is_keyframe: is_kf,
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            data: Bytes::from(data),
            codec_config: if idx == 0 {
                Some(Bytes::from(cfg.clone()))
            } else {
                None
            },
        });
    }
    for i in 0..280i64 {
        let pts = (i * 1024 * 1_000_000) / 48_000;
        ring.push_audio(EncodedAudioPacket {
            track_id: 1,
            kind: AudioTrackKind::GameSystem,
            pts_us: pts,
            duration_us: 21_333,
            sample_rate: 48_000,
            channels: 2,
            codec: AudioCodec::Aac,
            data: Bytes::from(vec![0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]),
            audio_specific_config: None,
        });
        ring.push_audio(EncodedAudioPacket {
            track_id: 2,
            kind: AudioTrackKind::Microphone,
            pts_us: pts,
            duration_us: 21_333,
            sample_rate: 48_000,
            channels: 2,
            codec: AudioCodec::Aac,
            data: Bytes::from(vec![0x21, 0x10, 0x05, 0x60, 0x8C, 0x1D]),
            audio_specific_config: None,
        });
    }

    let dir = tempdir().expect("tempdir");
    let src_path = dir.path().join("synthetic_6s.mp4");
    let dst_path = dir.path().join("trimmed.mp4");

    let snap = ring.snapshot(None).expect("snapshot");
    write_mp4_to_file(&snap, &src_path).expect("write source mp4");

    let probe = probe_clip(&src_path).expect("probe source");
    assert_eq!(probe.width, 1920);
    assert_eq!(probe.height, 1080);
    assert_eq!(probe.keyframe_timestamps_secs.len(), 3);
    assert_eq!(probe.audio_tracks.len(), 2);

    let report = trim_clip_lossless(
        &src_path,
        &dst_path,
        &TrimOptions {
            start_secs: 2.35,
            end_secs: 4.5,
            enabled_audio_tracks: Some(vec![2]), // Keep only Microphone track
            align_to_keyframe: true,
        },
    )
    .expect("lossless trim");

    assert!(report.lossless);
    assert!(report.fast_start);
    assert!((report.actual_start_secs - 2.0).abs() < 0.01);
    assert_eq!(report.audio_tracks, 1);
    assert!(report.elapsed.as_secs_f64() < 1.0);

    let trimmed_probe = probe_clip(&dst_path).expect("probe trimmed");
    assert!(trimmed_probe.fast_start);
    assert_eq!(trimmed_probe.audio_tracks.len(), 1);
    assert_eq!(
        trimmed_probe.audio_tracks[0].kind,
        AudioTrackKind::Microphone
    );
    assert_eq!(trimmed_probe.audio_tracks[0].label, "Microphone");

    // Validate invalid trim options are rejected (including start_secs >= duration).
    assert!(trim_clip_lossless(&src_path, &dst_path, &TrimOptions::lossless(-1.0, 2.0)).is_err());
    assert!(trim_clip_lossless(&src_path, &dst_path, &TrimOptions::lossless(3.0, 2.0)).is_err());
    assert!(trim_clip_lossless(&src_path, &dst_path, &TrimOptions::lossless(6.0, 7.0)).is_err());
    assert!(trim_clip_lossless(&src_path, &dst_path, &TrimOptions::lossless(10.0, 12.0)).is_err());
    assert!(trim_clip_precise(
        &src_path,
        &dst_path,
        &TrimOptions {
            start_secs: 6.5,
            end_secs: 8.0,
            enabled_audio_tracks: None,
            align_to_keyframe: false,
        }
    )
    .is_err());
}

#[test]
fn mf_aac_floor_deducts_excess_from_video_bitrate_budget() {
    // 120s Discord clip plans 64 kbps audio + ~570 kbps video.
    // Windows MF AAC snaps audio up to 96 kbps (12_000 B/s); excess 32 kbps must be deducted
    // from video bitrate so total combined bitrate never exceeds the planned media budget.
    let plan = calculate_compression_plan(&CompressionTarget::discord(120.0, 1920, 1080, 60.0, 2))
        .expect("120s discord plan");
    assert_eq!(plan.audio_bitrate_bps, 64_000);

    let snapped_bps = snap_mf_aac_bytes_per_sec(plan.audio_bitrate_bps);
    assert_eq!(snapped_bps, 12_000); // 96 kbps

    let adjusted_video_bps = adjust_video_bitrate_for_mf_aac(&plan, snapped_bps, 1);
    assert_eq!(adjusted_video_bps, plan.video_bitrate_bps - 32_000);
    assert!(
        adjusted_video_bps + u64::from(snapped_bps) * 8
            <= plan.video_bitrate_bps + plan.audio_bitrate_bps
    );

    // Zero audio streams leaves video bitrate untouched.
    assert_eq!(
        adjust_video_bitrate_for_mf_aac(&plan, snapped_bps, 0),
        plan.video_bitrate_bps
    );
}

#[test]
fn pcm_track_mixer_sums_clamps_aligns_delay_and_flushes_cleanly() {
    let mut mixer = PcmTrackMixer::new(2);

    // Track 0: 1024 stereo frames (2048 i16 samples) of +20_000 starting at t=0.
    let mut track0_bytes = Vec::with_capacity(2048 * 2);
    for _ in 0..2048 {
        track0_bytes.extend_from_slice(&20_000i16.to_le_bytes());
    }
    mixer.push_pcm_bytes(0, 0, &track0_bytes);
    // Track 1 hasn't pushed anything yet (and isn't ended), so live pop returns None.
    assert!(mixer.pop_mixed_chunk(false).is_none());

    // Track 1: starts 512 frames later (512 / 48000 s ≈ 106_667 HNS) with +20_000 (saturates when summed!).
    let delay_hns = (512i64 * 10_000_000) / 48_000;
    let mut track1_bytes = Vec::with_capacity(1024 * 2);
    for _ in 0..1024 {
        track1_bytes.extend_from_slice(&20_000i16.to_le_bytes());
    }
    mixer.push_pcm_bytes(1, delay_hns, &track1_bytes);

    // Track 1 now has ~512 leading silence frames + 512 active frames = 1024 frames total!
    let (ts0, dur0, mixed0) = mixer
        .pop_mixed_chunk(false)
        .expect("first full mixed chunk");
    assert_eq!(ts0, 0);
    assert!(dur0 > 210_000 && dur0 < 215_000);
    assert_eq!(mixed0.len(), 2048 * 2);

    // First sample (before Track 1 starts): 20_000 + 0 = 20_000.
    let first_sample = i16::from_le_bytes([mixed0[0], mixed0[1]]);
    assert_eq!(first_sample, 20_000);
    // Last sample (after Track 1 starts): 20_000 + 20_000 = 40_000 clamped to i16::MAX (32767).
    let last_sample = i16::from_le_bytes([mixed0[mixed0.len() - 2], mixed0[mixed0.len() - 1]]);
    assert_eq!(last_sample, i16::MAX);

    // Push a short tail on Track 0 and mark both tracks ended, then flush remaining audio.
    let tail_bytes: Vec<u8> = [1000i16, -1000i16, 2000i16, -2000i16]
        .iter()
        .flat_map(|s| s.to_le_bytes())
        .collect();
    mixer.push_pcm_bytes(0, 0, &tail_bytes);
    mixer.mark_ended(0);
    mixer.mark_ended(1);

    let (ts1, _, tail_mixed) = mixer.pop_mixed_chunk(true).expect("flush tail chunk");
    assert!(ts1 > ts0);
    assert_eq!(tail_mixed.len(), 8);
    assert!(mixer.pop_mixed_chunk(true).is_none());
}

// ============================================================================
// 3. Real Multi-GOP Multi-Track Demux + Lossless Trim + Precise Trim E2E Tests
// ============================================================================

#[test]
fn real_multigop_multitrack_demux_probe_and_lossless_trim_verified_with_ffmpeg() {
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        return;
    }

    let dir = tempdir().expect("tempdir");
    let source_mp4 = dir.path().join("source_6s_3tracks.mp4");
    // 6s @ 30fps with 2-second GOPs -> keyframes at 0.0s, 2.0s, 4.0s
    generate_real_multitrack_mp4(&source_mp4, 6, 640, 360, 30, 60);

    // 1. Probe with our pure-Rust MP4 demuxer.
    let probe = probe_clip(&source_mp4).expect("probe_clip");
    assert_eq!(probe.width, 640);
    assert_eq!(probe.height, 360);
    assert_eq!(probe.video_codec, VideoCodec::H264);
    assert!((probe.fps - 30.0).abs() < 0.5, "got fps {}", probe.fps);
    assert!(
        (probe.duration_secs - 6.0).abs() < 0.1,
        "got duration {}",
        probe.duration_secs
    );
    assert!(probe.fast_start);
    assert_eq!(probe.video_sample_count, 180);
    assert_eq!(probe.keyframe_timestamps_secs.len(), 3);
    assert!((probe.keyframe_timestamps_secs[0] - 0.0).abs() < 0.02);
    assert!((probe.keyframe_timestamps_secs[1] - 2.0).abs() < 0.02);
    assert!((probe.keyframe_timestamps_secs[2] - 4.0).abs() < 0.02);
    assert_eq!(probe.audio_tracks.len(), 3);
    assert_eq!(probe.audio_tracks[0].label, "Game Audio");
    assert_eq!(probe.audio_tracks[1].label, "Microphone");
    assert_eq!(probe.audio_tracks[2].label, "Voice Chat");

    let meta = probe.to_clip_metadata(&source_mp4, Some("Valorant".to_string()));
    assert_eq!(meta.game_tag.as_deref(), Some("Valorant"));
    assert_eq!(meta.width, 640);
    assert_eq!(meta.height, 360);
    assert_eq!(meta.audio_tracks.len(), 3);
    assert_eq!(meta.size_bytes, probe.size_bytes);

    // 2. Lossless keyframe-aligned trim [2.3s, 4.8s] keeping tracks 1 (Game) and 3 (Voice Chat).
    let trimmed_mp4 = dir.path().join("trimmed_lossless.mp4");
    let report = trim_clip_lossless(
        &source_mp4,
        &trimmed_mp4,
        &TrimOptions {
            start_secs: 2.3,
            end_secs: 4.8,
            enabled_audio_tracks: Some(vec![1, 3]),
            align_to_keyframe: true,
        },
    )
    .expect("trim_clip_lossless");

    assert!(report.lossless);
    assert!(report.fast_start);
    assert!(
        report.elapsed.as_secs_f64() < 1.0,
        "lossless trim took {:?}, expected < 1s",
        report.elapsed
    );
    assert!(
        (report.actual_start_secs - 2.0).abs() < 0.02,
        "expected alignment to 2.0s IDR, got {}",
        report.actual_start_secs
    );
    assert!(
        (report.output_duration_secs - 2.8).abs() < 0.15,
        "expected ~2.8s duration, got {}",
        report.output_duration_secs
    );
    assert_eq!(report.audio_tracks, 2);

    // Verify fast-start box layout with our demuxer.
    let trimmed_demux = parse_mp4(&trimmed_mp4).expect("parse trimmed mp4");
    assert!(trimmed_demux.fast_start);
    assert!(trimmed_demux.moov_offset < trimmed_demux.mdat_offset);
    assert_eq!(trimmed_demux.audio_tracks.len(), 2);

    // Verify stream structure and zero decode errors with real ffprobe + ffmpeg!
    let ffprobe_json = run_ffprobe_json(&trimmed_mp4);
    let streams = ffprobe_json["streams"].as_array().expect("streams array");
    assert_eq!(
        streams.len(),
        3,
        "expected 1 video + 2 selected audio tracks in ffprobe"
    );
    assert_eq!(streams[0]["codec_type"], "video");
    assert_eq!(streams[0]["codec_name"], "h264");
    assert_eq!(streams[0]["width"], 640);
    assert_eq!(streams[0]["height"], 360);
    assert_eq!(streams[1]["codec_type"], "audio");
    assert_eq!(streams[1]["tags"]["handler_name"], "Game Audio");
    assert_eq!(streams[2]["codec_type"], "audio");
    assert_eq!(streams[2]["tags"]["handler_name"], "Voice Chat");

    verify_ffmpeg_decodes_cleanly(&trimmed_mp4);

    // 3. Muted video-only lossless trim (`enabled_audio_tracks: Some(vec![])`).
    let muted_mp4 = dir.path().join("trimmed_muted.mp4");
    let muted_report = trim_clip(
        &source_mp4,
        &muted_mp4,
        &TrimOptions {
            start_secs: 0.0,
            end_secs: 2.0,
            enabled_audio_tracks: Some(vec![]),
            align_to_keyframe: true,
        },
    )
    .expect("muted lossless trim");
    assert_eq!(muted_report.audio_tracks, 0);
    assert_eq!(
        probe_clip(&muted_mp4)
            .expect("probe muted")
            .audio_tracks
            .len(),
        0
    );
    verify_ffmpeg_decodes_cleanly(&muted_mp4);

    // 4. Precise non-keyframe trim [1.25s, 3.5s] (`align_to_keyframe: false`).
    let precise_mp4 = dir.path().join("trimmed_precise.mp4");
    let precise_report = trim_clip_precise(
        &source_mp4,
        &precise_mp4,
        &TrimOptions {
            start_secs: 1.25,
            end_secs: 3.5,
            enabled_audio_tracks: Some(vec![1]),
            align_to_keyframe: false,
        },
    )
    .expect("precise trim");
    assert!(!precise_report.lossless);
    assert!(precise_report.fast_start);
    assert!(
        (precise_report.output_duration_secs - 2.25).abs() < 0.2,
        "expected ~2.25s precise duration, got {}",
        precise_report.output_duration_secs
    );
    assert_eq!(precise_report.audio_tracks, 1);
    verify_ffmpeg_decodes_cleanly(&precise_mp4);
}

// ============================================================================
// 4. Real Target-Size Compression E2E Test (`compress_for_target`)
// ============================================================================

#[test]
fn real_compress_for_target_produces_valid_faststart_mp4_strictly_under_target_size() {
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        return;
    }

    let dir = tempdir().expect("tempdir");
    let source_mp4 = dir.path().join("high_bitrate_source.mp4");
    // 6s @ 1280x720 30fps at ~2.5 Mbps + 3 audio tracks (~2.2 MB source)
    generate_real_multitrack_mp4(&source_mp4, 6, 1280, 720, 30, 60);
    let source_size = std::fs::metadata(&source_mp4).expect("src meta").len();

    let compressed_mp4 = dir.path().join("discord_compressed.mp4");
    let target_mb = 0.6; // ~629 KB strict target — forces real compression & mixdown!
    let mut progress_points = Vec::new();

    let report = compress_for_target(
        &source_mp4,
        &compressed_mp4,
        &CompressOptions {
            target_size_mb: target_mb,
            mix_audio_to_single_track: true,
            enabled_audio_tracks: None,
            trim_range: None,
        },
        |p| progress_points.push(p),
    )
    .expect("compress_for_target");

    let target_bytes = (target_mb * BYTES_PER_MB).floor() as u64;
    assert!(compressed_mp4.exists());
    assert!(
        report.output_size_bytes <= target_bytes,
        "compressed size {} bytes exceeded target {} bytes ({target_mb} MB)",
        report.output_size_bytes,
        target_bytes
    );
    assert!(
        report.output_size_bytes < source_size,
        "expected compressed size ({}) < source size ({})",
        report.output_size_bytes,
        source_size
    );
    assert_eq!(progress_points.first().copied(), Some(0.0));
    assert_eq!(progress_points.last().copied(), Some(1.0));

    // Verify fast-start and single mixed audio track via pure-Rust prober AND ffprobe/ffmpeg.
    let probe = probe_clip(&compressed_mp4).expect("probe compressed");
    assert!(
        probe.fast_start,
        "compressed MP4 must have moov before mdat"
    );
    assert_eq!(probe.video_codec, VideoCodec::H264);
    assert_eq!(
        probe.audio_tracks.len(),
        1,
        "expected 1 mixed stereo AAC track"
    );
    assert_eq!(probe.width % 2, 0);
    assert_eq!(probe.height % 2, 0);

    let ffprobe_json = run_ffprobe_json(&compressed_mp4);
    let streams = ffprobe_json["streams"].as_array().expect("streams");
    assert_eq!(streams.len(), 2, "expected 1 H.264 + 1 mixed AAC stream");
    assert_eq!(streams[0]["codec_name"], "h264");
    assert_eq!(streams[1]["codec_name"], "aac");
    assert_eq!(streams[1]["channels"], 2);

    verify_ffmpeg_decodes_cleanly(&compressed_mp4);
}

// ============================================================================
// 5. Real Thumbnail & Preview Frame Extraction E2E Test
// ============================================================================

#[test]
fn real_thumbnail_and_preview_frame_extraction() {
    if !tool_available("ffmpeg") {
        return;
    }

    let dir = tempdir().expect("tempdir");
    let source_mp4 = dir.path().join("thumb_source.mp4");
    generate_real_multitrack_mp4(&source_mp4, 4, 640, 360, 30, 60);

    // 1. Extract RGBA preview frame scaled down to max_width = 320.
    let preview =
        extract_preview_frame_rgba(&source_mp4, 1.5, 320).expect("extract_preview_frame_rgba");
    assert_eq!(preview.width, 320);
    assert_eq!(preview.height, 180);
    assert_eq!(
        preview.rgba.len(),
        (preview.width * preview.height * 4) as usize
    );
    // Verify opaque alpha and non-blank decoded image content.
    assert!(preview
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .all(|px| px[3] == 255));
    assert!(preview
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .any(|px| px[0] > 0 || px[1] > 0 || px[2] > 0));

    // 2. Extract PNG thumbnail to disk and verify with `image` decoder.
    let thumb_png = dir.path().join("thumbs").join("clip_thumb.png");
    let saved = extract_thumbnail(&source_mp4, &thumb_png, 2.0, 240).expect("extract_thumbnail");
    assert_eq!(saved, thumb_png);
    assert!(thumb_png.exists());

    let loaded = image::open(&thumb_png).expect("open saved thumbnail PNG");
    assert_eq!(loaded.width(), 240);
    // 240 * 360 / 640 = 135; FFmpeg `-2` rounds to an adjacent even height (134 or 136).
    assert!(
        matches!(loaded.height(), 134 | 136),
        "expected even thumbnail height near 135, got {}",
        loaded.height()
    );

    // 3. Seeking past EOF clamps gracefully instead of failing.
    let end_preview =
        extract_preview_frame_rgba(&source_mp4, 999.0, 320).expect("clamped EOF preview");
    assert_eq!(end_preview.width, 320);
    assert!(!end_preview.rgba.is_empty());

    // 4. Invalid arguments rejected.
    assert!(extract_preview_frame_rgba(&source_mp4, -1.0, 320).is_err());
    assert!(extract_preview_frame_rgba(&source_mp4, 0.0, 1).is_err());
    assert!(extract_preview_frame_rgba(&dir.path().join("missing.mp4"), 0.0, 320).is_err());
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn public_types_are_send_and_sync() {
    assert_send_sync::<crate::ClipProbe>();
    assert_send_sync::<crate::DemuxedMp4>();
    assert_send_sync::<crate::DemuxedVideoTrack>();
    assert_send_sync::<crate::DemuxedAudioTrack>();
    assert_send_sync::<crate::DemuxedSample>();
    assert_send_sync::<crate::TrimOptions>();
    assert_send_sync::<crate::TrimReport>();
    assert_send_sync::<crate::CompressionTarget>();
    assert_send_sync::<crate::CompressionPlan>();
    assert_send_sync::<crate::CompressOptions>();
    assert_send_sync::<crate::CompressReport>();
    assert_send_sync::<crate::PreviewFrame>();
}

#[cfg(target_os = "windows")]
#[test]
fn hevc_sample_uses_available_decode_backend_for_playback_and_thumbnail() {
    let Some(sample) = std::env::var_os("CLIPRS_HEVC_SAMPLE") else {
        return;
    };
    let sample = PathBuf::from(sample);
    if !sample.exists() {
        return;
    }

    let probe = probe_clip(&sample).expect("probe HEVC sample");
    assert_eq!(probe.video_codec, VideoCodec::Hevc);

    let mut decoder = match crate::playback::ContinuousVideoDecoder::open(&sample, 0.0, 320, 15.0) {
        Ok(decoder) => decoder,
        Err(err) => {
            assert!(
                cliprs_common::locate_ffmpeg().is_none(),
                "ffmpeg is available but HEVC playback open failed: {err}"
            );
            let message = err.to_string();
            assert!(
                message.contains("HEVC") || message.contains("decoder"),
                "expected actionable codec error, got: {message}"
            );
            assert!(
                message.contains("ffmpeg") || message.contains("Install"),
                "expected install/bundle guidance, got: {message}"
            );
            return;
        }
    };

    let frame = decoder
        .next_frame()
        .expect("decode first HEVC frame")
        .expect("first HEVC frame");
    assert!(frame.frame.width > 0 && frame.frame.height > 0);
    assert!(!frame.frame.rgba.is_empty());

    let preview = extract_preview_frame_rgba(&sample, 0.0, 320).expect("HEVC thumbnail frame");
    assert!(preview.width > 0 && preview.width <= 320);
    assert!(!preview.rgba.is_empty());

    let audio =
        crate::playback::decode_clip_audio_tracks(&sample).expect("HEVC sample audio decode");
    if !probe.audio_tracks.is_empty() {
        assert!(audio.track_count() > 0);
        assert!(audio.duration_secs() > 0.0);
    }
}

#[test]
fn real_compress_with_trim_range_and_selective_audio() {
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        return;
    }

    let dir = tempdir().expect("tempdir");
    let source_mp4 = dir.path().join("trim_compress_src.mp4");
    generate_real_multitrack_mp4(&source_mp4, 6, 640, 360, 30, 60);

    let out_mp4 = dir.path().join("trim_compressed.mp4");
    let target_mb = 0.4;
    let report = compress_for_target(
        &source_mp4,
        &out_mp4,
        &CompressOptions {
            target_size_mb: target_mb,
            mix_audio_to_single_track: true,
            enabled_audio_tracks: Some(vec![1, 2]),
            trim_range: Some((1.0, 4.0)),
        },
        |_| {},
    )
    .expect("trimmed compression");

    let target_bytes = (target_mb * BYTES_PER_MB).floor() as u64;
    assert!(
        report.output_size_bytes <= target_bytes,
        "output {} > target {}",
        report.output_size_bytes,
        target_bytes
    );

    let probe = probe_clip(&out_mp4).expect("probe trimmed compressed");
    assert!(probe.fast_start);
    assert!(
        (probe.duration_secs - 3.0).abs() < 0.25,
        "expected ~3.0s duration, got {}",
        probe.duration_secs
    );
    assert_eq!(probe.audio_tracks.len(), 1);
    verify_ffmpeg_decodes_cleanly(&out_mp4);
}
