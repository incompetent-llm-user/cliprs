//! Command-line interface for `cliprs`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand, ValueEnum};
use cliprs_audio::enumerate_audio_devices;
use cliprs_capture::{detect_active_game, enumerate_displays};
use cliprs_common::{
    AppConfig, BufferConfig, CaptureTarget, ClipError, ResolutionPreset, Result, VideoCodec,
};
use cliprs_editor::{
    compress_for_target, trim_clip, CompressOptions, TrimOptions, DISCORD_FREE_TARGET_MB,
};
use cliprs_encoder::available_encoders;

use crate::daemon::{run_daemon, DaemonOptions};
use crate::nestrip::NestripClient;
use crate::pipeline::RecordingPipeline;
use crate::platform::copy_text_to_clipboard;
use crate::ui::player::unique_derived_clip_path;
use crate::ui::run_gui;
use crate::ui::theme::{format_bitrate_bps, format_bytes};

/// Top-level `cliprs` CLI arguments.
#[derive(Debug, Parser)]
#[command(
    name = "cliprs",
    version,
    about = "Lightweight, zero-login native Rust game clipping and instant-replay recorder"
)]
pub struct Cli {
    /// Optional path to a custom configuration TOML file.
    #[arg(short, long, global = true)]
    pub config: Option<PathBuf>,

    /// Start minimized to the system tray (used by Windows autostart registry entries).
    #[arg(long, global = true, default_value_t = false)]
    pub minimized: bool,

    /// Subcommand to execute.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Supported CLI subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the headless tray + global hotkey + game auto-detection background daemon.
    Daemon(DaemonArgs),
    /// Run a live capture -> encode -> in-memory GOP ring buffer test and dump an MP4 clip.
    TestCapture(TestCaptureArgs),
    /// Trim an `.mp4` clip losslessly (keyframe-aligned) or with frame-accurate re-encoding.
    Trim(TrimArgs),
    /// Compress an `.mp4` clip to fit a target size ceiling (default: 9.5 MB for Discord).
    Compress(CompressArgs),
    /// Upload a clip file to nest.rip using configured OAuth 2.0 or API Key credentials.
    Upload(UploadArgs),
    /// Print detected encoders, monitors, active game window, and default paths.
    Info,
}

/// Arguments for `cliprs upload`.
#[derive(Debug, Clone, Args)]
pub struct UploadArgs {
    /// Path to the clip file to upload to nest.rip.
    pub file: PathBuf,

    /// Optional destination nest.rip folder UUID (overrides the configured default folder).
    #[arg(long)]
    pub folder: Option<String>,
}

/// Arguments for `cliprs trim`.
#[derive(Debug, Clone, Args)]
pub struct TrimArgs {
    /// Source `.mp4` clip file to trim.
    pub input: PathBuf,

    /// Trim start position in seconds (`>= 0.0`).
    #[arg(long)]
    pub start: f64,

    /// Trim end position in seconds (`> start`).
    #[arg(long)]
    pub end: f64,

    /// Destination `.mp4` output path (defaults to `<input>_trim.mp4`).
    #[arg(long)]
    pub out: Option<PathBuf>,

    /// Perform frame-accurate re-encoded trim instead of instant lossless keyframe alignment.
    #[arg(long, default_value_t = false)]
    pub precise: bool,

    /// Optional comma-separated 1-based audio track IDs to keep (e.g. `--tracks 1,2`).
    #[arg(long, value_delimiter = ',')]
    pub tracks: Option<Vec<u8>>,
}

/// Arguments for `cliprs compress`.
#[derive(Debug, Clone, Args)]
pub struct CompressArgs {
    /// Source `.mp4` clip file to compress.
    pub input: PathBuf,

    /// Maximum target output size in megabytes (default: `9.5` MB for Discord's 10 MB cap).
    #[arg(long = "target-mb", default_value_t = DISCORD_FREE_TARGET_MB)]
    pub target_mb: f64,

    /// Destination `.mp4` output path (defaults to `<input>_discord.mp4`).
    #[arg(long)]
    pub out: Option<PathBuf>,
}

/// Arguments for `cliprs daemon`.
#[derive(Debug, Clone, Args)]
pub struct DaemonArgs {
    /// Run without creating an OS system tray icon.
    #[arg(long, default_value_t = false)]
    pub no_tray: bool,

    /// Run without registering OS global hotkeys.
    #[arg(long, default_value_t = false)]
    pub no_hotkeys: bool,

    /// Optional automatic shutdown timeout in seconds (primarily for smoke tests).
    #[arg(long)]
    pub max_seconds: Option<u64>,
}

/// CLI resolution preset choices for `test-capture`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliResolution {
    Source,
    #[value(name = "1080p")]
    P1080,
    #[value(name = "720p")]
    P720,
}

impl From<CliResolution> for ResolutionPreset {
    fn from(value: CliResolution) -> Self {
        match value {
            CliResolution::Source => Self::Source,
            CliResolution::P1080 => Self::P1080,
            CliResolution::P720 => Self::P720,
        }
    }
}

/// CLI codec choices for `test-capture`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliCodec {
    H264,
    Hevc,
    Av1,
}

impl From<CliCodec> for VideoCodec {
    fn from(value: CliCodec) -> Self {
        match value {
            CliCodec::H264 => Self::H264,
            CliCodec::Hevc => Self::Hevc,
            CliCodec::Av1 => Self::Av1,
        }
    }
}

/// CLI capture target choices for `test-capture`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliTarget {
    Auto,
    Primary,
    Test,
}

impl From<CliTarget> for CaptureTarget {
    fn from(value: CliTarget) -> Self {
        match value {
            CliTarget::Auto => Self::AutoGame,
            CliTarget::Primary => Self::PrimaryMonitor,
            CliTarget::Test => Self::TestPattern,
        }
    }
}

/// Arguments for `cliprs test-capture`.
#[derive(Debug, Clone, Args)]
pub struct TestCaptureArgs {
    /// Total duration to capture and buffer in memory before triggering a save (seconds).
    #[arg(long, default_value_t = 15)]
    pub seconds: u64,

    /// Replay window duration to snapshot and write to MP4 (seconds).
    #[arg(long, default_value_t = 15)]
    pub window: u32,

    /// Target capture and encoding frame rate.
    #[arg(long, default_value_t = 30)]
    pub fps: u32,

    /// Output resolution preset.
    #[arg(long, value_enum, default_value_t = CliResolution::P720)]
    pub resolution: CliResolution,

    /// Target video bitrate in kbps.
    #[arg(long = "bitrate-kbps", default_value_t = 8000)]
    pub bitrate_kbps: u32,

    /// Output video codec.
    #[arg(long, value_enum, default_value_t = CliCodec::H264)]
    pub codec: CliCodec,

    /// Capture source target.
    #[arg(long, value_enum, default_value_t = CliTarget::Auto)]
    pub target: CliTarget,

    /// Destination `.mp4` output file path.
    #[arg(long, default_value = "cliprs_test.mp4")]
    pub out: PathBuf,

    /// Enable multi-track audio capture & encoding (default: enabled).
    #[arg(long, default_value_t = true, action = clap::ArgAction::SetTrue, overrides_with = "no_audio")]
    pub audio: bool,

    /// Disable audio capture (video-only capture test).
    #[arg(long = "no-audio", default_value_t = false, action = clap::ArgAction::SetTrue, overrides_with = "audio")]
    pub no_audio: bool,

    /// Also enable Track 3 (Voice Chat) during the capture test to verify 3-track MP4 muxing.
    #[arg(long = "voice-chat-test", default_value_t = false)]
    pub voice_chat_test: bool,
}

impl TestCaptureArgs {
    /// Returns `true` when multi-track audio capture is enabled for this test run.
    pub fn audio_enabled(&self) -> bool {
        self.audio && !self.no_audio
    }
}

/// Execute the parsed CLI command against `base_config`.
pub fn execute(cli: Cli, base_config: AppConfig, config_path: PathBuf) -> Result<()> {
    match cli.command {
        Some(Command::Daemon(args)) => run_daemon(
            base_config,
            config_path,
            DaemonOptions {
                no_tray: args.no_tray,
                no_hotkeys: args.no_hotkeys,
                max_seconds: args.max_seconds,
                minimized: cli.minimized,
            },
        ),
        Some(Command::TestCapture(args)) => run_test_capture(&args, base_config),
        Some(Command::Trim(args)) => run_trim(&args),
        Some(Command::Compress(args)) => run_compress(&args),
        Some(Command::Upload(args)) => run_upload(&args, &base_config, &config_path),
        Some(Command::Info) => {
            run_info(&base_config, &config_path);
            Ok(())
        }
        None if cli.minimized => run_daemon(
            base_config,
            config_path,
            DaemonOptions {
                minimized: true,
                ..DaemonOptions::default()
            },
        ),
        None => run_gui(base_config, config_path),
    }
}

/// Build an [`AppConfig`] customized from [`TestCaptureArgs`].
pub fn build_test_capture_config(
    args: &TestCaptureArgs,
    mut config: AppConfig,
) -> Result<AppConfig> {
    if args.seconds == 0 {
        return Err(ClipError::InvalidArgument(
            "--seconds must be >= 1".to_string(),
        ));
    }
    if args.window == 0 {
        return Err(ClipError::InvalidArgument(
            "--window must be >= 1".to_string(),
        ));
    }

    config.clip_everything = true;
    config.capture.target = args.target.into();
    config.capture.fps = args.fps;
    config.capture.resolution = args.resolution.into();
    config.encoder.codec = args.codec.into();
    config.encoder.bitrate_kbps = args.bitrate_kbps;
    config.encoder.keyframe_interval_secs = 2;

    if args.audio_enabled() {
        config.audio.game_system.enabled = true;
        config.audio.microphone.enabled = true;
        config.audio.voice_chat.enabled = args.voice_chat_test;
    } else {
        config.audio.game_system.enabled = false;
        config.audio.microphone.enabled = false;
        config.audio.voice_chat.enabled = false;
    }

    let buffer_window_secs = args.window.clamp(5, 300);
    config.buffer.duration_secs = buffer_window_secs;
    config.buffer.pre_roll_margin_secs = 2;

    // Size hard memory ceiling cleanly for the requested window + bitrate (minimum 64 MiB),
    // never exceeding the product-wide hard cap enforced by the ring buffer.
    let estimated_bytes = u64::from(args.bitrate_kbps)
        .saturating_mul(1000 / 8)
        .saturating_mul(u64::from(buffer_window_secs.saturating_add(4)));
    let estimated_mb = (estimated_bytes / (1024 * 1024)).saturating_add(32);
    let max_memory_mb = u32::try_from(estimated_mb)
        .unwrap_or(BufferConfig::MAX_MEMORY_MB)
        .clamp(64, BufferConfig::MAX_MEMORY_MB);
    config.buffer.max_memory_mb = max_memory_mb;

    config.validate()?;
    Ok(config)
}

fn run_test_capture(args: &TestCaptureArgs, base_config: AppConfig) -> Result<()> {
    let config = build_test_capture_config(args, base_config)?;
    let mut pipeline = RecordingPipeline::new(config)?;
    pipeline.start()?;

    let capture_duration = Duration::from_secs(args.seconds);
    let target_window_us = u64::from(args.window).saturating_mul(1_000_000);
    let started = Instant::now();
    // Allow a brief encoder-latency grace period (up to 1.5s) when seconds >= window so the
    // full requested replay window is already encoded in RAM before triggering live snapshot.
    let max_grace = if args.seconds >= u64::from(args.window) {
        Duration::from_millis(1500)
    } else {
        Duration::from_millis(500)
    };

    loop {
        let elapsed = started.elapsed();
        let stats = pipeline.stats();

        if let Some(err) = stats.last_error {
            let _ = pipeline.stop();
            return Err(ClipError::Capture(format!(
                "pipeline aborted during capture: {err}"
            )));
        }
        if !stats.is_running {
            let _ = pipeline.stop();
            return Err(ClipError::Capture(
                "pipeline worker stopped unexpectedly during capture".to_string(),
            ));
        }

        if elapsed >= capture_duration {
            let enough_buffered = stats.buffer.gop_count >= 1
                && (stats.buffer.buffered_duration_us >= target_window_us
                    || args.seconds < u64::from(args.window));
            if enough_buffered || elapsed >= capture_duration + max_grace {
                break;
            }
        }

        thread::sleep(Duration::from_millis(50));
    }

    let pre_save_stats = pipeline.stats();
    let save_started = Instant::now();
    let export_rx = pipeline.save_clip_async(args.out.clone(), Some(args.window))?;
    let report = export_rx
        .recv_timeout(Duration::from_secs(30))
        .map_err(|err| {
            ClipError::Muxer(format!("timed out waiting for async MP4 export: {err}"))
        })??;
    let total_save_latency = save_started.elapsed();

    pipeline.stop()?;
    let final_stats = pipeline.stats();

    let peak_bytes = final_stats
        .peak_buffer_bytes
        .max(pre_save_stats.peak_buffer_bytes);
    let peak_mib = peak_bytes as f64 / (1024.0 * 1024.0);
    let file_size_bytes = report.mux_stats.bytes_written;
    let file_size_mib = file_size_bytes as f64 / (1024.0 * 1024.0);
    let hw_tag = if pre_save_stats.encoder_is_hardware {
        "hardware"
    } else {
        "software"
    };

    println!("=== cliprs test-capture summary ===");
    println!("Capture backend : {}", pre_save_stats.capture_backend);
    println!(
        "Encoder backend : {} ({hw_tag})",
        pre_save_stats.encoder_backend
    );
    println!("Captured frames : {}", pre_save_stats.captured_frames);
    println!(
        "Encoded packets : {} (keyframes: {})",
        pre_save_stats.encoded_packets, pre_save_stats.keyframes_encoded
    );
    let audio_track_labels: Vec<&str> = pre_save_stats
        .active_audio_tracks
        .iter()
        .map(|k| k.label())
        .collect();
    println!(
        "Audio tracks    : {} ({} encoded packets)",
        if audio_track_labels.is_empty() {
            "none".to_string()
        } else {
            audio_track_labels.join(", ")
        },
        pre_save_stats.audio_packets_encoded
    );
    println!(
        "Ring buffer     : {} GOPs, {:.2}s buffered, evicted GOPs: {}",
        pre_save_stats.buffer.gop_count,
        pre_save_stats.buffer.buffered_duration_us as f64 / 1_000_000.0,
        pre_save_stats.buffer.evicted_gops
    );
    println!("Peak buffer RAM : {peak_bytes} bytes ({peak_mib:.2} MiB)");
    println!(
        "Save latency    : {:.2} ms total (muxer I/O: {:.2} ms)",
        total_save_latency.as_secs_f64() * 1000.0,
        report.elapsed.as_secs_f64() * 1000.0
    );
    println!(
        "Output          : {} ({file_size_bytes} bytes / {file_size_mib:.2} MiB)",
        report.output_path.display()
    );
    println!(
        "Muxed video     : {} samples, {} keyframes, {:.2}s",
        report.mux_stats.video_samples,
        report.mux_stats.video_keyframes,
        report.mux_stats.duration_us as f64 / 1_000_000.0
    );
    println!(
        "Muxed audio     : {} tracks, {} samples",
        report.mux_stats.audio_tracks, report.mux_stats.audio_samples
    );

    Ok(())
}

fn run_trim(args: &TrimArgs) -> Result<()> {
    let output = args
        .out
        .clone()
        .unwrap_or_else(|| unique_derived_clip_path(&args.input, "trim"));

    let options = TrimOptions {
        start_secs: args.start,
        end_secs: args.end,
        enabled_audio_tracks: args.tracks.clone(),
        align_to_keyframe: !args.precise,
    };

    let report = trim_clip(&args.input, &output, &options)?;
    let mode = if report.lossless {
        "lossless (keyframe-aligned)"
    } else {
        "precise (re-encoded)"
    };

    println!("=== cliprs trim summary ===");
    println!("Input           : {}", report.input_path.display());
    println!("Output          : {}", report.output_path.display());
    println!("Mode            : {mode}");
    println!(
        "Trim range      : {:.2}s -> {:.2}s (duration: {:.2}s)",
        report.actual_start_secs, report.actual_end_secs, report.output_duration_secs
    );
    println!(
        "Output size     : {} ({} bytes)",
        format_bytes(report.output_size_bytes),
        report.output_size_bytes
    );
    println!(
        "Video / Audio   : {} video samples ({} keyframes), {} audio tracks ({} samples)",
        report.video_samples, report.video_keyframes, report.audio_tracks, report.audio_samples
    );
    println!(
        "Elapsed         : {:.2} ms",
        report.elapsed.as_secs_f64() * 1000.0
    );

    Ok(())
}

fn run_compress(args: &CompressArgs) -> Result<()> {
    let suffix = if (args.target_mb - DISCORD_FREE_TARGET_MB).abs() < 0.6 {
        "discord".to_string()
    } else {
        format!("{}mb", args.target_mb.round().max(1.0) as u32)
    };
    let output = args
        .out
        .clone()
        .unwrap_or_else(|| unique_derived_clip_path(&args.input, &suffix));

    let options = CompressOptions::with_target_mb(args.target_mb);
    let mut last_printed_bucket: u32 = 0;

    let report = compress_for_target(&args.input, &output, &options, |progress| {
        let pct = (progress.clamp(0.0, 1.0) * 100.0).floor() as u32;
        let bucket = pct / 25;
        if bucket > last_printed_bucket && pct < 100 {
            last_printed_bucket = bucket;
            tracing::info!(progress_pct = pct, "compressing clip...");
        }
    })?;

    println!("=== cliprs compress summary ===");
    println!(
        "Input           : {} ({})",
        report.input_path.display(),
        format_bytes(report.input_size_bytes)
    );
    println!(
        "Output          : {} ({})",
        report.output_path.display(),
        format_bytes(report.output_size_bytes)
    );
    println!(
        "Target ceiling  : {:.1} MB ({} bytes)",
        args.target_mb, report.plan.target_bytes
    );
    println!(
        "Output format   : {}x{} @ {:.0}fps · Video {} · Audio {} ({} track(s))",
        report.plan.output_width,
        report.plan.output_height,
        report.plan.output_fps,
        format_bitrate_bps(report.plan.video_bitrate_bps),
        format_bitrate_bps(report.plan.audio_bitrate_bps),
        report.plan.output_audio_tracks
    );
    println!(
        "Elapsed         : {:.2}s (attempts: {})",
        report.elapsed.as_secs_f64(),
        report.attempts
    );

    Ok(())
}

fn run_upload(args: &UploadArgs, config: &AppConfig, config_path: &Path) -> Result<()> {
    if !args.file.is_file() {
        return Err(ClipError::InvalidArgument(format!(
            "cannot upload non-existent file: {}",
            args.file.display()
        )));
    }

    let file_size = std::fs::metadata(&args.file)?.len();
    let folder = args
        .folder
        .as_deref()
        .or(config.nestrip.folder_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut client = NestripClient::from_config_path(config.nestrip.clone(), config_path)?;
    let started = Instant::now();
    let last_printed_bucket = AtomicU32::new(0);

    let uploaded = client.upload_file(&args.file, folder, |progress| {
        let pct = (progress.clamp(0.0, 1.0) * 100.0).floor() as u32;
        let bucket = pct / 25;
        if bucket > 0 && pct < 100 {
            let prev = last_printed_bucket.fetch_max(bucket, Ordering::Relaxed);
            if bucket > prev {
                tracing::info!(progress_pct = pct, "uploading clip to nest.rip...");
            }
        }
    })?;
    let elapsed = started.elapsed();

    let share_url = uploaded.best_share_url();
    let copied = if config.nestrip.copy_url_on_upload && !share_url.is_empty() {
        match copy_text_to_clipboard(share_url) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(error = %err, "uploaded clip, but could not copy share URL to clipboard");
                false
            }
        }
    } else {
        false
    };

    println!("=== cliprs upload summary ===");
    println!(
        "File            : {} ({})",
        args.file.display(),
        format_bytes(file_size)
    );
    println!("Server          : {}", config.nestrip.server.label());
    if let Some(folder_id) = folder {
        println!("Folder UUID     : {folder_id}");
    }
    println!("Share URL       : {share_url}");
    if !uploaded.file_url.is_empty() && uploaded.file_url != share_url {
        println!("Direct URL      : {}", uploaded.file_url);
    }
    if !uploaded.deletion_url.is_empty() {
        println!("Deletion URL    : {}", uploaded.deletion_url);
    }
    println!("Copied link     : {}", if copied { "yes" } else { "no" });
    println!("Elapsed         : {:.2}s", elapsed.as_secs_f64());

    Ok(())
}

fn run_info(config: &AppConfig, config_path: &std::path::Path) {
    println!("=== cliprs info ===");
    println!("Version         : {}", crate::VERSION);
    println!(
        "OS / Arch       : {} / {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("Config path     : {}", config_path.display());
    println!(
        "Default config  : {}",
        AppConfig::default_config_path().display()
    );
    println!("Output dir      : {}", config.output_dir.display());
    println!(
        "Default out dir : {}",
        AppConfig::default_output_dir().display()
    );

    println!("\nAvailable Video Encoders:");
    for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
        let encoders = available_encoders(codec);
        println!("  [{}]", codec.as_str().to_ascii_uppercase());
        if encoders.is_empty() {
            println!("    (none available)");
        } else {
            for enc in encoders {
                let kind = if enc.is_hardware { "HW" } else { "SW" };
                println!(
                    "    - {} [{}] ({}, vendor: {})",
                    enc.name, kind, enc.id, enc.vendor
                );
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        println!("\nDetected GPUs (DXGI):");
        let presence = cliprs_encoder::GpuVendorPresence::cached();
        println!("  {}", presence.summary());
        println!(
            "  Hardware encoder gating: NVENC={} AMF={} QuickSync={}",
            presence.nvidia, presence.amd, presence.intel
        );
    }

    println!("\nDetected Displays:");
    let displays = enumerate_displays();
    if displays.is_empty() {
        println!("  (none reported on {})", std::env::consts::OS);
    } else {
        for d in displays {
            let primary = if d.is_primary { " [primary]" } else { "" };
            println!(
                "  - [{}] {} ({}x{}){primary}",
                d.index, d.name, d.width, d.height
            );
        }
    }

    #[cfg(target_os = "macos")]
    {
        println!("\nPermissions:");
        if cliprs_capture::has_screen_recording_permission() {
            println!("  Screen Recording : Granted");
        } else {
            println!(
                "  Screen Recording : Not granted \
                 (grant in System Settings > Privacy & Security > Screen & System Audio Recording)"
            );
        }
    }

    println!("\nActive Game Window:");
    match detect_active_game(&config.capture.game_process_allowlist) {
        Some(win) => {
            println!(
                "  - {} (process: {}, title: {:?}, {}x{})",
                win.game_tag,
                win.process_name,
                win.title,
                win.rect.width(),
                win.rect.height()
            );
        }
        None => {
            println!("  (none detected)");
        }
    }

    println!("\nDetected Audio Devices:");
    match enumerate_audio_devices() {
        Ok(devices) => {
            println!("  [Playback / Loopback]");
            if devices.render_devices.is_empty() {
                println!("    (none)");
            } else {
                for d in &devices.render_devices {
                    let def = if d.is_default { " [default]" } else { "" };
                    println!("    - {} ({}){def}", d.name, d.id);
                }
            }
            println!("  [Microphone / Capture]");
            if devices.capture_devices.is_empty() {
                println!("    (none)");
            } else {
                for d in &devices.capture_devices {
                    let def = if d.is_default { " [default]" } else { "" };
                    println!("    - {} ({}){def}", d.name, d.id);
                }
            }
        }
        Err(err) => {
            println!("  (failed to enumerate audio devices: {err})");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_test_capture_defaults() {
        let cli = Cli::try_parse_from(["cliprs", "test-capture"]).expect("parse defaults");
        let Some(Command::TestCapture(args)) = cli.command else {
            panic!("expected TestCapture command");
        };
        assert_eq!(args.seconds, 15);
        assert_eq!(args.window, 15);
        assert_eq!(args.fps, 30);
        assert_eq!(args.resolution, CliResolution::P720);
        assert_eq!(args.bitrate_kbps, 8000);
        assert_eq!(args.codec, CliCodec::H264);
        assert_eq!(args.target, CliTarget::Auto);
        assert_eq!(args.out, PathBuf::from("cliprs_test.mp4"));
        assert!(args.audio_enabled());
        assert!(!args.voice_chat_test);

        let cfg = build_test_capture_config(&args, AppConfig::default()).expect("valid config");
        assert_eq!(cfg.capture.fps, 30);
        assert_eq!(cfg.capture.resolution, ResolutionPreset::P720);
        assert_eq!(cfg.encoder.bitrate_kbps, 8000);
        assert_eq!(cfg.buffer.duration_secs, 15);
        assert!(cfg.audio.game_system.enabled);
        assert!(cfg.audio.microphone.enabled);
        assert!(!cfg.audio.voice_chat.enabled);

        let no_audio_cli =
            Cli::try_parse_from(["cliprs", "test-capture", "--no-audio"]).expect("parse no-audio");
        let Some(Command::TestCapture(no_audio_args)) = no_audio_cli.command else {
            panic!("expected TestCapture");
        };
        assert!(!no_audio_args.audio_enabled());

        let vc_cli =
            Cli::try_parse_from(["cliprs", "test-capture", "--audio", "--voice-chat-test"])
                .expect("parse voice-chat-test");
        let Some(Command::TestCapture(vc_args)) = vc_cli.command else {
            panic!("expected TestCapture");
        };
        assert!(vc_args.audio_enabled());
        assert!(vc_args.voice_chat_test);
    }

    #[test]
    fn parses_custom_test_capture_and_info() {
        let cli = Cli::try_parse_from([
            "cliprs",
            "test-capture",
            "--seconds",
            "20",
            "--window",
            "10",
            "--fps",
            "60",
            "--resolution",
            "1080p",
            "--bitrate-kbps",
            "12000",
            "--codec",
            "hevc",
            "--target",
            "test",
            "--out",
            "/tmp/out.mp4",
        ])
        .expect("parse custom test-capture");

        let Some(Command::TestCapture(args)) = cli.command else {
            panic!("expected TestCapture command");
        };
        assert_eq!(args.seconds, 20);
        assert_eq!(args.window, 10);
        assert_eq!(args.fps, 60);
        assert_eq!(args.resolution, CliResolution::P1080);
        assert_eq!(args.bitrate_kbps, 12000);
        assert_eq!(args.codec, CliCodec::Hevc);
        assert_eq!(args.target, CliTarget::Test);
        assert_eq!(args.out, PathBuf::from("/tmp/out.mp4"));

        let info_cli = Cli::try_parse_from(["cliprs", "info"]).expect("parse info");
        assert!(matches!(info_cli.command, Some(Command::Info)));

        let daemon_cli = Cli::try_parse_from([
            "cliprs",
            "--minimized",
            "daemon",
            "--no-tray",
            "--no-hotkeys",
            "--max-seconds",
            "5",
        ])
        .expect("parse daemon");
        assert!(daemon_cli.minimized);
        let Some(Command::Daemon(dargs)) = daemon_cli.command else {
            panic!("expected Daemon command");
        };
        assert!(dargs.no_tray);
        assert!(dargs.no_hotkeys);
        assert_eq!(dargs.max_seconds, Some(5));

        let autostart_cli =
            Cli::try_parse_from(["cliprs", "--minimized"]).expect("parse minimized");
        assert!(autostart_cli.minimized);
        assert!(autostart_cli.command.is_none());
    }

    #[test]
    fn parses_trim_and_compress_subcommands() {
        let trim_cli = Cli::try_parse_from([
            "cliprs",
            "trim",
            "clip.mp4",
            "--start",
            "2.5",
            "--end",
            "12.0",
            "--out",
            "trimmed.mp4",
            "--precise",
            "--tracks",
            "1,2",
        ])
        .expect("parse trim");

        let Some(Command::Trim(targs)) = trim_cli.command else {
            panic!("expected Trim command");
        };
        assert_eq!(targs.input, PathBuf::from("clip.mp4"));
        assert!((targs.start - 2.5).abs() < 1e-6);
        assert!((targs.end - 12.0).abs() < 1e-6);
        assert_eq!(targs.out, Some(PathBuf::from("trimmed.mp4")));
        assert!(targs.precise);
        assert_eq!(targs.tracks, Some(vec![1, 2]));

        let trim_defaults =
            Cli::try_parse_from(["cliprs", "trim", "clip.mp4", "--start", "0", "--end", "5"])
                .expect("parse trim defaults");
        let Some(Command::Trim(td)) = trim_defaults.command else {
            panic!("expected Trim");
        };
        assert!(!td.precise);
        assert!(td.out.is_none());
        assert!(td.tracks.is_none());

        let comp_default =
            Cli::try_parse_from(["cliprs", "compress", "clip.mp4"]).expect("parse compress");
        let Some(Command::Compress(cargs)) = comp_default.command else {
            panic!("expected Compress");
        };
        assert_eq!(cargs.input, PathBuf::from("clip.mp4"));
        assert!((cargs.target_mb - DISCORD_FREE_TARGET_MB).abs() < 1e-6);
        assert!(cargs.out.is_none());

        let comp_custom = Cli::try_parse_from([
            "cliprs",
            "compress",
            "clip.mp4",
            "--target-mb",
            "24.5",
            "--out",
            "small.mp4",
        ])
        .expect("parse custom compress");
        let Some(Command::Compress(cc)) = comp_custom.command else {
            panic!("expected Compress");
        };
        assert!((cc.target_mb - 24.5).abs() < 1e-6);
        assert_eq!(cc.out, Some(PathBuf::from("small.mp4")));

        let upload_default =
            Cli::try_parse_from(["cliprs", "upload", "clip.mp4"]).expect("parse upload");
        let Some(Command::Upload(uargs)) = upload_default.command else {
            panic!("expected Upload");
        };
        assert_eq!(uargs.file, PathBuf::from("clip.mp4"));
        assert!(uargs.folder.is_none());

        let upload_folder = Cli::try_parse_from([
            "cliprs",
            "upload",
            "clip.mp4",
            "--folder",
            "550e8400-e29b-41d4-a716-446655440000",
        ])
        .expect("parse upload with folder");
        let Some(Command::Upload(uf)) = upload_folder.command else {
            panic!("expected Upload");
        };
        assert_eq!(uf.file, PathBuf::from("clip.mp4"));
        assert_eq!(
            uf.folder.as_deref(),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
    }
}
