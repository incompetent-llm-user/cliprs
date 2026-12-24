use std::fs;
use std::path::{Path, PathBuf};

use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};

use crate::error::{ClipError, Result};
use crate::frame::CaptureTarget;
use crate::media::{AudioCodec, EncoderPreference, QualityPreset, ResolutionPreset, VideoCodec};

/// Video capture backend settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureConfig {
    pub target: CaptureTarget,
    pub fps: u32,
    pub resolution: ResolutionPreset,
    pub capture_cursor: bool,
    pub capture_border: bool,
    /// Optional additional executable names (e.g. `["MyIndieGame.exe"]`) treated as games
    /// by `CaptureTarget::AutoGame`.
    pub game_process_allowlist: Vec<String>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            target: CaptureTarget::AutoGame,
            fps: 60,
            resolution: ResolutionPreset::P1080,
            capture_cursor: true,
            capture_border: false,
            game_process_allowlist: Vec::new(),
        }
    }
}

impl CaptureConfig {
    pub fn validate(&self) -> Result<()> {
        if self.fps == 0 || self.fps > 240 {
            return Err(ClipError::Config(format!(
                "capture.fps must be in 1..=240, got {}",
                self.fps
            )));
        }
        if let ResolutionPreset::Custom { width, height } = self.resolution {
            if width < 64 || height < 64 || width > 7680 || height > 4320 {
                return Err(ClipError::Config(format!(
                    "custom resolution {}x{} out of bounds (64x64..=7680x4320)",
                    width, height
                )));
            }
            if width % 2 != 0 || height % 2 != 0 {
                return Err(ClipError::Config(format!(
                    "custom resolution {}x{} must use even dimensions",
                    width, height
                )));
            }
        }
        Ok(())
    }
}

/// Hardware/software video encoder settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EncoderConfig {
    pub codec: VideoCodec,
    pub preference: EncoderPreference,
    pub bitrate_kbps: u32,
    pub keyframe_interval_secs: u32,
    pub low_latency: bool,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            codec: VideoCodec::H264,
            preference: EncoderPreference::Auto,
            bitrate_kbps: 10_000,
            keyframe_interval_secs: 2,
            low_latency: true,
        }
    }
}

impl EncoderConfig {
    pub fn validate(&self) -> Result<()> {
        if !(500..=150_000).contains(&self.bitrate_kbps) {
            return Err(ClipError::Config(format!(
                "encoder.bitrate_kbps must be in 500..=150000, got {}",
                self.bitrate_kbps
            )));
        }
        if !(1..=10).contains(&self.keyframe_interval_secs) {
            return Err(ClipError::Config(format!(
                "encoder.keyframe_interval_secs must be in 1..=10, got {}",
                self.keyframe_interval_secs
            )));
        }
        Ok(())
    }
}

/// In-memory GOP-aligned replay ring buffer settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BufferConfig {
    /// Target replay window duration in seconds (5..=300).
    pub duration_secs: u32,
    /// Hard upper bound on encoded packet memory in MiB to guarantee bounded RAM usage.
    pub max_memory_mb: u32,
    /// Extra GOP slack in seconds retained to ensure complete keyframe-aligned replay windows.
    pub pre_roll_margin_secs: u32,
}

impl Default for BufferConfig {
    fn default() -> Self {
        Self {
            duration_secs: 30,
            max_memory_mb: 64,
            pre_roll_margin_secs: 2,
        }
    }
}

impl BufferConfig {
    pub fn validate(&self) -> Result<()> {
        if !(5..=300).contains(&self.duration_secs) {
            return Err(ClipError::Config(format!(
                "buffer.duration_secs must be in 5..=300, got {}",
                self.duration_secs
            )));
        }
        if !(16..=4096).contains(&self.max_memory_mb) {
            return Err(ClipError::Config(format!(
                "buffer.max_memory_mb must be in 16..=4096, got {}",
                self.max_memory_mb
            )));
        }
        if self.pre_roll_margin_secs > 10 {
            return Err(ClipError::Config(format!(
                "buffer.pre_roll_margin_secs must be <= 10, got {}",
                self.pre_roll_margin_secs
            )));
        }
        Ok(())
    }

    /// Maximum ring buffer capacity in bytes.
    pub fn max_memory_bytes(&self) -> usize {
        (self.max_memory_mb as usize).saturating_mul(1024 * 1024)
    }
}

/// Per-track audio capture and processing settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioTrackSettings {
    pub enabled: bool,
    /// OS audio endpoint identifier; `None` selects the default system endpoint.
    pub device_id: Option<String>,
    /// Linear gain adjustment in decibels (`-60.0..=24.0`).
    pub gain_db: f32,
    pub muted: bool,
    /// Enable pure-Rust RNNoise (`nnnoiseless`) suppression (intended for microphone input).
    pub noise_suppression: bool,
    /// Executable names targeted for Windows WASAPI process-loopback capture (e.g. `Discord.exe`).
    pub process_names: Vec<String>,
}

impl Default for AudioTrackSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            device_id: None,
            gain_db: 0.0,
            muted: false,
            noise_suppression: false,
            process_names: Vec::new(),
        }
    }
}

impl AudioTrackSettings {
    pub fn validate(&self, track_name: &str) -> Result<()> {
        if !self.gain_db.is_finite() || !(-60.0..=24.0).contains(&self.gain_db) {
            return Err(ClipError::Config(format!(
                "audio.{track_name}.gain_db must be in -60.0..=24.0, got {}",
                self.gain_db
            )));
        }
        Ok(())
    }

    /// Convert `gain_db` into a linear amplitude multiplier (0.0 when muted).
    pub fn linear_gain(&self) -> f32 {
        if self.muted {
            0.0
        } else {
            10.0_f32.powf(self.gain_db / 20.0)
        }
    }
}

/// Multi-track audio subsystem configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate_kbps: u32,
    pub codec: AudioCodec,
    pub game_system: AudioTrackSettings,
    pub microphone: AudioTrackSettings,
    pub voice_chat: AudioTrackSettings,
    /// Store each enabled source as an independent MP4 audio track.
    pub separate_tracks: bool,
    /// When enabled on Windows 10 2004+, isolate only the captured game process via
    /// WASAPI process loopback instead of full desktop audio.
    pub game_only_loopback: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            bitrate_kbps: 192,
            codec: AudioCodec::Aac,
            game_system: AudioTrackSettings {
                enabled: true,
                noise_suppression: false,
                ..AudioTrackSettings::default()
            },
            microphone: AudioTrackSettings {
                enabled: true,
                noise_suppression: true,
                ..AudioTrackSettings::default()
            },
            voice_chat: AudioTrackSettings {
                enabled: false,
                noise_suppression: false,
                process_names: vec![
                    "Discord.exe".to_string(),
                    "DiscordPTB.exe".to_string(),
                    "DiscordCanary.exe".to_string(),
                    "ts3client_win64.exe".to_string(),
                ],
                ..AudioTrackSettings::default()
            },
            separate_tracks: true,
            game_only_loopback: false,
        }
    }
}

impl AudioConfig {
    pub fn validate(&self) -> Result<()> {
        if !matches!(self.sample_rate, 44_100 | 48_000) {
            return Err(ClipError::Config(format!(
                "audio.sample_rate must be 44100 or 48000, got {}",
                self.sample_rate
            )));
        }
        if !matches!(self.channels, 1 | 2) {
            return Err(ClipError::Config(format!(
                "audio.channels must be 1 or 2, got {}",
                self.channels
            )));
        }
        if !(64..=512).contains(&self.bitrate_kbps) {
            return Err(ClipError::Config(format!(
                "audio.bitrate_kbps must be in 64..=512, got {}",
                self.bitrate_kbps
            )));
        }
        self.game_system.validate("game_system")?;
        self.microphone.validate("microphone")?;
        self.voice_chat.validate("voice_chat")?;
        Ok(())
    }
}

/// System-wide hotkey bindings (human-readable shortcut strings such as `"Ctrl+Shift+S"` or `"F8"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    pub save_clip: String,
    pub toggle_recording: String,
    pub toggle_mic_mute: String,
    pub open_library: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        #[cfg(target_os = "macos")]
        let default_save_clip = "Ctrl+Shift+S";
        #[cfg(not(target_os = "macos"))]
        let default_save_clip = "F8";

        Self {
            save_clip: default_save_clip.to_string(),
            toggle_recording: "Alt+F9".to_string(),
            toggle_mic_mute: "Alt+M".to_string(),
            open_library: "Alt+F11".to_string(),
        }
    }
}

impl HotkeyConfig {
    pub fn validate(&self) -> Result<()> {
        if self.save_clip.trim().is_empty() {
            return Err(ClipError::Config(
                "hotkeys.save_clip must not be empty".to_string(),
            ));
        }
        Ok(())
    }
}

/// Screen corner anchor for the non-intrusive HUD overlay notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayPosition {
    #[default]
    #[serde(alias = "TopRight")]
    TopRight,
    #[serde(alias = "TopLeft")]
    TopLeft,
    #[serde(alias = "BottomRight")]
    BottomRight,
    #[serde(alias = "BottomLeft")]
    BottomLeft,
}

/// Non-intrusive corner HUD overlay notification settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    /// Show a sleek corner HUD overlay when clips save or buffer state changes.
    pub enabled: bool,
    /// Screen corner where the HUD notification slides in.
    pub position: OverlayPosition,
    /// Steady visibility duration in milliseconds (`500..=10_000`).
    pub duration_ms: u32,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            position: OverlayPosition::TopRight,
            duration_ms: 2_800,
        }
    }
}

impl OverlayConfig {
    pub fn validate(&self) -> Result<()> {
        if !(500..=10_000).contains(&self.duration_ms) {
            return Err(ClipError::Config(format!(
                "overlay.duration_ms must be in 500..=10000, got {}",
                self.duration_ms
            )));
        }
        Ok(())
    }
}

/// Default local loopback port used for the `nest.rip` OAuth 2.0 redirect callback.
pub const DEFAULT_NESTRIP_REDIRECT_PORT: u16 = 24680;

/// Target `nest.rip` deployment environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NestripServer {
    #[default]
    #[serde(alias = "Production")]
    Production,
    #[serde(alias = "Beta")]
    Beta,
}

impl NestripServer {
    /// Base REST API URL (without trailing slash).
    pub const fn api_base_url(self) -> &'static str {
        match self {
            Self::Production => "https://nest.rip/api",
            Self::Beta => "https://beta.nest.rip/api",
        }
    }

    /// Base web application URL (without trailing slash).
    pub const fn web_base_url(self) -> &'static str {
        match self {
            Self::Production => "https://nest.rip",
            Self::Beta => "https://beta.nest.rip",
        }
    }

    /// Default OAuth 2.0 browser authorization URL.
    pub const fn default_authorize_url(self) -> &'static str {
        match self {
            Self::Production => "https://nest.rip/oauth/authorize",
            Self::Beta => "https://beta.nest.rip/oauth/authorize",
        }
    }

    /// Short human-readable label for settings UI controls.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Production => "Production (nest.rip)",
            Self::Beta => "Beta (beta.nest.rip)",
        }
    }
}

/// Authentication method used to connect to `nest.rip`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NestripAuthMode {
    #[default]
    #[serde(alias = "OAuth", alias = "oauth2")]
    OAuth,
    #[serde(alias = "ApiKey", alias = "api-key")]
    ApiKey,
}

impl NestripAuthMode {
    /// Short human-readable label for settings UI controls.
    pub const fn label(self) -> &'static str {
        match self {
            Self::OAuth => "OAuth 2.0",
            Self::ApiKey => "API Key",
        }
    }
}

/// Non-secret `nest.rip` upload and OAuth 2.0 client preferences persisted in `config.toml`.
///
/// Secrets (`client_secret`, OAuth tokens, API key) are intentionally excluded from this struct
/// and stored in a restricted sibling credentials file (`nestrip_credentials.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NestripConfig {
    pub server: NestripServer,
    pub auth_mode: NestripAuthMode,
    pub client_id: String,
    pub redirect_port: u16,
    pub authorize_url_override: Option<String>,
    pub folder_id: Option<String>,
    pub folder_name: Option<String>,
    pub copy_url_on_upload: bool,
    pub auto_upload: bool,
}

impl Default for NestripConfig {
    fn default() -> Self {
        Self {
            server: NestripServer::Production,
            auth_mode: NestripAuthMode::OAuth,
            client_id: String::new(),
            redirect_port: DEFAULT_NESTRIP_REDIRECT_PORT,
            authorize_url_override: None,
            folder_id: None,
            folder_name: None,
            copy_url_on_upload: true,
            auto_upload: false,
        }
    }
}

/// Validate that `url` is a syntactically safe `http://` or `https://` URL with a non-empty host
/// and no whitespace, control characters, or shell/HTML injection metacharacters.
pub fn validate_http_url_syntax(url: &str) -> std::result::Result<(), &'static str> {
    let after_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or("URL must start with https:// or http://")?;

    if url.chars().any(|c| {
        c.is_control()
            || c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '\\' | '<' | '>' | '|' | '^' | '{' | '}' | '$' | ';'
            )
    }) {
        return Err("URL must not contain whitespace, control characters, or shell metacharacters");
    }

    let has_valid_host = if let Some(rest) = after_scheme.strip_prefix('[') {
        rest.find(']').is_some_and(|idx| idx > 0)
    } else {
        let host_end = after_scheme
            .find(['/', '?', '#', ':', '@'])
            .unwrap_or(after_scheme.len());
        host_end > 0
    };
    if !has_valid_host {
        return Err("URL must contain a non-empty host");
    }

    Ok(())
}

impl NestripConfig {
    /// Local loopback OAuth 2.0 callback URI (`http://127.0.0.1:<port>/callback`).
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.redirect_port)
    }

    /// Effective OAuth 2.0 browser authorize URL, honoring a non-empty override if configured.
    pub fn authorize_url(&self) -> &str {
        self.authorize_url_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.server.default_authorize_url())
    }

    /// Validate non-secret `nest.rip` preferences.
    pub fn validate(&self) -> Result<()> {
        if self.redirect_port < 1024 {
            return Err(ClipError::Config(format!(
                "nestrip.redirect_port must be in 1024..=65535, got {}",
                self.redirect_port
            )));
        }
        if let Some(override_url) = self
            .authorize_url_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Err(reason) = validate_http_url_syntax(override_url) {
                return Err(ClipError::Config(format!(
                    "nestrip.authorize_url_override is invalid: {reason}"
                )));
            }
        }
        Ok(())
    }
}

/// Strategy used by the auto-compress feature when `AppConfig::auto_compress` is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoCompressMode {
    /// Derive the video bitrate from a target maximum clip file size (in MB) and the
    /// configured replay duration, so saved clips fit within the target.
    #[default]
    Basic,
    /// Full manual override of the capture/encoder options used for saved clips
    /// (codec, bitrate, resolution scaling, and frame rate).
    Advanced,
}

impl AutoCompressMode {
    /// Short human-readable label for settings UI controls.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Basic => "Basic",
            Self::Advanced => "Advanced",
        }
    }
}

/// Lowest video bitrate (kbps) Basic auto-compress will use when squeezing a clip toward a
/// target size. Below this the encoder cannot produce watchable output, so the target is
/// reported as unreachable instead of being silently missed.
pub const AUTO_COMPRESS_MIN_VIDEO_KBPS: u32 = 500;

/// Decimal megabytes (`10^6` bytes) used consistently by auto-compress target math and the
/// storage estimate. Not to be confused with MiB (`2^20` bytes) used by file managers.
pub const AUTO_COMPRESS_BYTES_PER_MB: f64 = 1_000_000.0;

/// Configuration for the auto-compress feature (`AppConfig::auto_compress`).
///
/// Persisted as the `[auto_compress_options]` table in `config.toml`; absent tables in older
/// configuration files deserialize to [`AutoCompressConfig::default`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoCompressConfig {
    /// Whether auto-compress derives bitrate from a target file size ([`AutoCompressMode::Basic`])
    /// or applies explicit encoder overrides ([`AutoCompressMode::Advanced`]).
    pub mode: AutoCompressMode,
    /// Basic mode: maximum target clip size in decimal megabytes (`1.0..=10240.0`).
    pub target_size_mb: f64,
    /// Advanced mode: video codec override for saved clips.
    pub codec: VideoCodec,
    /// Advanced mode: target video bitrate in kbps (`500..=150000`).
    pub bitrate_kbps: u32,
    /// Advanced mode: output resolution scaling override.
    pub resolution: ResolutionPreset,
    /// Advanced mode: capture/encode frame rate override (`1..=240`).
    pub fps: u32,
    /// Advanced mode: keyframe (IDR) interval override in seconds (`1..=10`). Matches the
    /// general capture setting, so lossless trims snap to the same boundary granularity.
    pub keyframe_interval_secs: u32,
    /// Advanced mode: optional per-track audio bitrate override in kbps (`64..=512`).
    /// `None` keeps the general capture [`AudioConfig::bitrate_kbps`] setting.
    pub audio_bitrate_kbps: Option<u32>,
}

impl Default for AutoCompressConfig {
    fn default() -> Self {
        Self {
            mode: AutoCompressMode::Basic,
            target_size_mb: 25.0,
            codec: VideoCodec::H264,
            bitrate_kbps: 4_000,
            resolution: ResolutionPreset::P1080,
            fps: 30,
            keyframe_interval_secs: 2,
            audio_bitrate_kbps: None,
        }
    }
}

impl AutoCompressConfig {
    pub fn validate(&self) -> Result<()> {
        if !self.target_size_mb.is_finite() || !(1.0..=10_240.0).contains(&self.target_size_mb) {
            return Err(ClipError::Config(format!(
                "auto_compress_options.target_size_mb must be in 1.0..=10240.0, got {}",
                self.target_size_mb
            )));
        }
        if !(500..=150_000).contains(&self.bitrate_kbps) {
            return Err(ClipError::Config(format!(
                "auto_compress_options.bitrate_kbps must be in 500..=150000, got {}",
                self.bitrate_kbps
            )));
        }
        if !(1..=240).contains(&self.fps) {
            return Err(ClipError::Config(format!(
                "auto_compress_options.fps must be in 1..=240, got {}",
                self.fps
            )));
        }
        if !(1..=10).contains(&self.keyframe_interval_secs) {
            return Err(ClipError::Config(format!(
                "auto_compress_options.keyframe_interval_secs must be in 1..=10, got {}",
                self.keyframe_interval_secs
            )));
        }
        if let Some(kbps) = self.audio_bitrate_kbps {
            if !(64..=512).contains(&kbps) {
                return Err(ClipError::Config(format!(
                    "auto_compress_options.audio_bitrate_kbps must be in 64..=512, got {kbps}"
                )));
            }
        }
        if let ResolutionPreset::Custom { width, height } = self.resolution {
            if width < 64 || height < 64 || width > 7680 || height > 4320 {
                return Err(ClipError::Config(format!(
                    "auto_compress_options custom resolution {}x{} out of bounds (64x64..=7680x4320)",
                    width, height
                )));
            }
            if width % 2 != 0 || height % 2 != 0 {
                return Err(ClipError::Config(format!(
                    "auto_compress_options custom resolution {}x{} must use even dimensions",
                    width, height
                )));
            }
        }
        Ok(())
    }

    /// Basic-mode target clip size in decimal megabytes.
    pub fn target_mb(&self) -> f64 {
        self.target_size_mb
    }

    /// Basic-mode target clip size in bytes.
    pub fn target_bytes(&self) -> u64 {
        (self.target_size_mb * AUTO_COMPRESS_BYTES_PER_MB).floor() as u64
    }
}

fn default_true() -> bool {
    true
}

/// Policy applied when a new clip save would exceed the configured storage cap
/// ([`StorageConfig::max_total_gb`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageCapPolicy {
    /// Ask the user at save time (the GUI prompts: discard oldest clips, temporarily
    /// override the limit for this session, or cancel the save).
    #[default]
    Ask,
    /// Automatically delete the oldest clips in the output directory until the new clip fits.
    DiscardOldest,
    /// Configured override: ignore the cap entirely.
    Override,
    /// Reject new clip saves while the cap is exceeded.
    Block,
}

impl StorageCapPolicy {
    /// Short human-readable label for settings UI controls.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask each time",
            Self::DiscardOldest => "Discard oldest clips",
            Self::Override => "Override limit",
            Self::Block => "Block new saves",
        }
    }
}

/// Clip library storage cap settings, persisted as the `[storage]` table in `config.toml`.
///
/// Absent tables in older configuration files deserialize to [`StorageConfig::default`]
/// (10 GB cap, ask-on-cap policy).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// Maximum combined size of recorded clips in the output directory, in whole GB
    /// (`0` disables the cap; default 10 GB).
    pub max_total_gb: u32,
    /// Policy applied when a new clip save would exceed the cap.
    pub on_cap: StorageCapPolicy,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            max_total_gb: 10,
            on_cap: StorageCapPolicy::Ask,
        }
    }
}

impl StorageConfig {
    pub fn validate(&self) -> Result<()> {
        if self.max_total_gb > 100_000 {
            return Err(ClipError::Config(format!(
                "storage.max_total_gb must be in 0..=100000 (0 disables the cap), got {}",
                self.max_total_gb
            )));
        }
        Ok(())
    }

    /// Storage cap in bytes; `0` disables enforcement.
    pub fn max_total_bytes(&self) -> u64 {
        u64::from(self.max_total_gb).saturating_mul(1024 * 1024 * 1024)
    }
}

/// Top-level `cliprs` user configuration persisted as TOML.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub clip_everything: bool,
    pub auto_compress: bool,
    /// Auto-compress behavior configuration (target size or advanced encoder overrides).
    #[serde(default)]
    pub auto_compress_options: AutoCompressConfig,
    pub capture: CaptureConfig,
    pub encoder: EncoderConfig,
    pub buffer: BufferConfig,
    pub audio: AudioConfig,
    pub hotkeys: HotkeyConfig,
    #[serde(default)]
    pub overlay: OverlayConfig,
    #[serde(default)]
    pub nestrip: NestripConfig,
    /// Clip library storage cap (`[storage]` table).
    #[serde(default)]
    pub storage: StorageConfig,
    pub output_dir: PathBuf,
    pub start_with_windows: bool,
    pub start_minimized: bool,
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    pub play_save_chime: bool,
    pub copy_path_on_save: bool,
    pub auto_delete_after_days: Option<u32>,
    pub max_library_gb: Option<u32>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            clip_everything: false,
            auto_compress: false,
            auto_compress_options: AutoCompressConfig::default(),
            capture: CaptureConfig::default(),
            encoder: EncoderConfig::default(),
            buffer: BufferConfig::default(),
            audio: AudioConfig::default(),
            hotkeys: HotkeyConfig::default(),
            overlay: OverlayConfig::default(),
            nestrip: NestripConfig::default(),
            storage: StorageConfig::default(),
            output_dir: Self::default_output_dir(),
            start_with_windows: false,
            start_minimized: false,
            close_to_tray: true,
            play_save_chime: true,
            copy_path_on_save: false,
            auto_delete_after_days: None,
            max_library_gb: None,
        }
    }
}

pub fn wayland_session() -> bool {
    cfg!(target_os = "linux")
        && std::env::var("XDG_SESSION_TYPE").map_or_else(
            |_| std::env::var_os("WAYLAND_DISPLAY").is_some(),
            |s| s == "wayland" || (s != "x11" && std::env::var_os("WAYLAND_DISPLAY").is_some()),
        )
}

/// Estimated disk and RAM footprint for the current replay & quality configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StorageEstimate {
    /// Estimated single saved clip size in decimal megabytes (`10^6` bytes).
    pub clip_mb: f64,
    /// Estimated in-memory replay buffer usage in MiB (`2^20` bytes).
    pub ram_mib: f64,
    /// Estimated storage consumed per minute of saved footage (decimal MB/min).
    pub mb_per_minute: f64,
    /// Estimated storage consumed by 10 clips of the current replay duration (decimal MB).
    pub ten_clips_mb: f64,
    /// Effective encoded video bitrate in kbps (after `auto_compress` if enabled).
    pub effective_video_kbps: u32,
    /// Combined bitrate of all enabled audio tracks in kbps.
    pub total_audio_kbps: u32,
    /// `true` when `ram_mib` exceeds `buffer.max_memory_mb`.
    pub exceeds_ram_cap: bool,
}

impl AppConfig {
    pub fn games_only(&self) -> bool {
        !self.clip_everything && self.capture.target != CaptureTarget::TestPattern
    }

    pub fn uses_portal(&self) -> bool {
        self.capture.target != CaptureTarget::TestPattern && wayland_session()
    }

    pub fn needs_game_detector(&self) -> bool {
        !self.uses_portal() && (self.games_only() || self.capture.target == CaptureTarget::AutoGame)
    }

    /// Effective encoded video bitrate in kbps after applying auto-compress (when enabled).
    ///
    /// - Disabled: the configured `encoder.bitrate_kbps`.
    /// - Basic mode: bitrate derived from `auto_compress_options.target_size_mb` and the replay
    ///   duration (minus active audio bitrate), clamped to
    ///   `AUTO_COMPRESS_MIN_VIDEO_KBPS..=encoder.bitrate_kbps` so auto-compress only ever
    ///   reduces quality and never drops below a watchable floor.
    /// - Advanced mode: the explicit `auto_compress_options.bitrate_kbps` override.
    ///
    /// When Basic mode's computed rate hits the [`AUTO_COMPRESS_MIN_VIDEO_KBPS`] floor the
    /// target may be unreachable; use [`Self::auto_compress_target_reachable`] to surface that
    /// explicitly instead of silently missing the target.
    pub fn video_bitrate_kbps(&self) -> u32 {
        let rate = self.encoder.bitrate_kbps;
        if !self.auto_compress {
            return rate;
        }
        match self.auto_compress_options.mode {
            AutoCompressMode::Basic => {
                let duration_secs = f64::from(self.buffer.duration_secs).max(1.0);
                let total_kbps =
                    (self.auto_compress_options.target_size_mb * 8000.0 / duration_secs) as u32;
                total_kbps
                    .saturating_sub(self.active_audio_bitrate_kbps())
                    .clamp(
                        AUTO_COMPRESS_MIN_VIDEO_KBPS,
                        rate.max(AUTO_COMPRESS_MIN_VIDEO_KBPS),
                    )
            }
            AutoCompressMode::Advanced => self.auto_compress_options.bitrate_kbps,
        }
    }

    /// Effective video codec used for recorded clips after auto-compress overrides.
    ///
    /// Advanced mode can switch the container (AV1 -> WebM); filename generation and
    /// playback checks must use this rather than `encoder.codec`.
    pub fn effective_video_codec(&self) -> VideoCodec {
        if self.auto_compress && self.auto_compress_options.mode == AutoCompressMode::Advanced {
            self.auto_compress_options.codec
        } else {
            self.encoder.codec
        }
    }

    /// Effective audio codec for recorded clips. WebM (AV1) output always uses Opus; this
    /// mirrors the pipeline's explicit codec switch instead of leaving it implicit.
    pub fn effective_audio_codec(&self) -> AudioCodec {
        if self.effective_video_codec().is_webm() {
            AudioCodec::Opus
        } else {
            self.audio.codec
        }
    }

    /// Effective per-track audio bitrate in kbps after auto-compress overrides.
    pub fn effective_audio_bitrate_kbps(&self) -> u32 {
        if self.auto_compress && self.auto_compress_options.mode == AutoCompressMode::Advanced {
            self.auto_compress_options
                .audio_bitrate_kbps
                .unwrap_or(self.audio.bitrate_kbps)
        } else {
            self.audio.bitrate_kbps
        }
    }

    /// Effective keyframe (IDR) interval in seconds after auto-compress overrides.
    pub fn effective_keyframe_interval_secs(&self) -> u32 {
        if self.auto_compress && self.auto_compress_options.mode == AutoCompressMode::Advanced {
            self.auto_compress_options.keyframe_interval_secs
        } else {
            self.encoder.keyframe_interval_secs
        }
    }

    /// Basic-mode auto-compress target in decimal MB, or `None` when auto-compress is off or in
    /// Advanced mode.
    pub fn auto_compress_target_mb(&self) -> Option<f64> {
        (self.auto_compress && self.auto_compress_options.mode == AutoCompressMode::Basic)
            .then_some(self.auto_compress_options.target_size_mb)
    }

    /// Basic-mode auto-compress target in bytes, or `None` when no size target applies.
    pub fn auto_compress_target_bytes(&self) -> Option<u64> {
        self.auto_compress_target_mb()
            .map(|_| self.auto_compress_options.target_bytes())
    }

    /// Check an actual saved clip size against the Basic-mode target.
    ///
    /// Returns `None` when no size target applies (auto-compress disabled or Advanced mode),
    /// `Some(true)` when the clip fits, and `Some(false)` when the target was missed.
    pub fn auto_compress_target_met(&self, actual_bytes: u64) -> Option<bool> {
        self.auto_compress_target_bytes()
            .map(|target_bytes| actual_bytes <= target_bytes)
    }

    /// Size in decimal MB a clip would reach at the minimum watchable video bitrate plus the
    /// currently enabled audio tracks. This is the smallest realistic Basic-mode clip.
    pub fn basic_auto_compress_floor_mb(&self) -> f64 {
        let total_kbps =
            u64::from(AUTO_COMPRESS_MIN_VIDEO_KBPS) + u64::from(self.active_audio_bitrate_kbps());
        total_kbps as f64 * f64::from(self.buffer.duration_secs) / 8000.0
    }

    /// `true` when the current Basic-mode target is achievable. Always `true` when no Basic
    /// target applies.
    pub fn auto_compress_target_reachable(&self) -> bool {
        self.auto_compress_target_mb()
            .is_none_or(|target_mb| self.estimated_clip_mb() <= target_mb)
    }

    /// Apply auto-compress encoder overrides to a pipeline-bound clone of this configuration.
    ///
    /// Always applies the effective (possibly reduced) video bitrate; in
    /// [`AutoCompressMode::Advanced`] also overrides codec, keyframe interval, resolution
    /// scaling, frame rate, and (when set) per-track audio bitrate.
    pub fn apply_auto_compress_to(&self, pipeline_config: &mut AppConfig) {
        if !self.auto_compress {
            return;
        }
        pipeline_config.encoder.bitrate_kbps = self.video_bitrate_kbps();
        if self.auto_compress_options.mode == AutoCompressMode::Advanced {
            pipeline_config.encoder.codec = self.auto_compress_options.codec;
            pipeline_config.encoder.keyframe_interval_secs =
                self.auto_compress_options.keyframe_interval_secs;
            pipeline_config.capture.resolution = self.auto_compress_options.resolution;
            pipeline_config.capture.fps = self.auto_compress_options.fps;
            if let Some(kbps) = self.auto_compress_options.audio_bitrate_kbps {
                pipeline_config.audio.bitrate_kbps = kbps;
            }
        }
    }

    /// Combined bitrate of all currently enabled audio tracks in kbps.
    pub fn active_audio_bitrate_kbps(&self) -> u32 {
        let tracks = [
            self.audio.game_system.enabled,
            self.audio.microphone.enabled,
            self.audio.voice_chat.enabled,
        ]
        .into_iter()
        .filter(|enabled| *enabled)
        .count() as u32;
        tracks.saturating_mul(self.effective_audio_bitrate_kbps())
    }

    /// Estimated single clip size in decimal megabytes (`10^6` bytes) for `buffer.duration_secs`.
    pub fn estimated_clip_mb(&self) -> f64 {
        let rate = self.video_bitrate_kbps() + self.active_audio_bitrate_kbps();
        f64::from(rate) * f64::from(self.buffer.duration_secs) / 8000.0
    }

    /// Detailed clip/library storage and replay-buffer RAM estimate for the current settings.
    pub fn storage_estimate(&self) -> StorageEstimate {
        let effective_video_kbps = self.video_bitrate_kbps();
        let total_audio_kbps = self.active_audio_bitrate_kbps();
        let total_kbps = f64::from(effective_video_kbps.saturating_add(total_audio_kbps));
        let clip_mb = total_kbps * f64::from(self.buffer.duration_secs) / 8000.0;
        let ram_mib = clip_mb / 1.048_576;
        let mb_per_minute = total_kbps * 60.0 / 8000.0;
        StorageEstimate {
            clip_mb,
            ram_mib,
            mb_per_minute,
            ten_clips_mb: clip_mb * 10.0,
            effective_video_kbps,
            total_audio_kbps,
            exceeds_ram_cap: ram_mib > f64::from(self.buffer.max_memory_mb),
        }
    }

    /// Detect which built-in [`QualityPreset`] exactly matches the current capture/encoder
    /// settings, or `None` when the user has customized them manually.
    pub fn detect_quality_preset(&self) -> Option<QualityPreset> {
        QualityPreset::ALL.into_iter().find(|&preset| {
            self.capture.resolution == preset.resolution()
                && self.capture.fps == preset.fps()
                && self.encoder.bitrate_kbps == preset.bitrate_kbps()
        })
    }

    /// Apply a built-in [`QualityPreset`] to capture and encoder settings.
    ///
    /// Automatically raises `buffer.max_memory_mb` (rounded up to 16 MiB steps, clamped to
    /// `32..=512 MiB`) if the new preset's estimated replay buffer RAM would exceed the current
    /// cap, so presets like `Lossless` do not silently truncate the replay window.
    pub fn apply_quality_preset(&mut self, preset: QualityPreset) {
        self.capture.resolution = preset.resolution();
        self.capture.fps = preset.fps();
        self.encoder.bitrate_kbps = preset.bitrate_kbps();
        self.encoder.keyframe_interval_secs = preset.keyframe_interval_secs();

        let needed_mib = (self.storage_estimate().ram_mib * 1.1).ceil() as u32;
        if needed_mib > self.buffer.max_memory_mb {
            let rounded = needed_mib.div_ceil(16).saturating_mul(16);
            self.buffer.max_memory_mb = rounded.clamp(32, 512);
        }
    }

    /// Validate all nested configuration sections.
    pub fn validate(&self) -> Result<()> {
        self.capture.validate()?;
        self.encoder.validate()?;
        self.buffer.validate()?;
        self.audio.validate()?;
        self.hotkeys.validate()?;
        self.overlay.validate()?;
        self.nestrip.validate()?;
        self.auto_compress_options.validate()?;
        self.storage.validate()?;
        if self.output_dir.as_os_str().is_empty() {
            return Err(ClipError::Config(
                "output_dir must not be empty".to_string(),
            ));
        }
        if let Some(days) = self.auto_delete_after_days {
            if days == 0 {
                return Err(ClipError::Config(
                    "auto_delete_after_days must be >= 1 when set".to_string(),
                ));
            }
        }
        if let Some(gb) = self.max_library_gb {
            if gb == 0 {
                return Err(ClipError::Config(
                    "max_library_gb must be >= 1 when set".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Standard clip output directory (`~/Videos/cliprs`, falling back to `./clips`).
    pub fn default_output_dir() -> PathBuf {
        if let Some(user_dirs) = UserDirs::new() {
            if let Some(video_dir) = user_dirs.video_dir() {
                return video_dir.join("cliprs");
            }
            return user_dirs.home_dir().join("Videos").join("cliprs");
        }
        PathBuf::from("clips")
    }

    /// Standard per-user configuration file path (`config.toml`).
    pub fn default_config_path() -> PathBuf {
        if let Some(proj_dirs) = ProjectDirs::from("org", "cliprs", "cliprs") {
            return proj_dirs.config_dir().join("config.toml");
        }
        PathBuf::from("cliprs.toml")
    }

    /// Load configuration from `path`, returning `AppConfig::default()` if the file does not exist.
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        let cfg: Self = toml::from_str(&raw)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate and atomically-ish write configuration as pretty TOML.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let serialized = toml::to_string_pretty(self)?;
        fs::write(path, serialized)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_to_tray_defaults_true_and_roundtrips() {
        let defaults = AppConfig::default();
        assert!(defaults.close_to_tray);

        // Legacy TOML files without `close_to_tray` must deserialize as `true`.
        let legacy: AppConfig = toml::from_str("output_dir = \"clips\"\n").expect("parse legacy");
        assert!(legacy.close_to_tray);

        let custom = AppConfig {
            close_to_tray: false,
            ..AppConfig::default()
        };
        let encoded = toml::to_string_pretty(&custom).expect("serialize");
        let decoded: AppConfig = toml::from_str(&encoded).expect("deserialize");
        assert!(!decoded.close_to_tray);
    }

    #[test]
    fn start_minimized_defaults_false_and_roundtrips() {
        let defaults = AppConfig::default();
        assert!(
            !defaults.start_minimized,
            "manual launches must open the UI window by default (autostart passes --minimized)"
        );

        let legacy: AppConfig = toml::from_str("output_dir = \"clips\"\n").expect("parse legacy");
        assert!(!legacy.start_minimized);

        let custom = AppConfig {
            start_minimized: true,
            ..AppConfig::default()
        };
        let encoded = toml::to_string_pretty(&custom).expect("serialize");
        let decoded: AppConfig = toml::from_str(&encoded).expect("deserialize");
        assert!(decoded.start_minimized);
    }

    #[test]
    fn default_save_clip_hotkey_matches_platform() {
        let hotkeys = HotkeyConfig::default();
        #[cfg(target_os = "macos")]
        assert_eq!(hotkeys.save_clip, "Ctrl+Shift+S");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(hotkeys.save_clip, "F8");
        hotkeys.validate().expect("default hotkeys must validate");
    }

    #[test]
    fn auto_compress_options_roundtrip_and_legacy_defaults() {
        let defaults = AutoCompressConfig::default();
        assert_eq!(defaults.mode, AutoCompressMode::Basic);
        assert_eq!(defaults.target_size_mb, 25.0);
        assert_eq!(defaults.codec, VideoCodec::H264);
        assert_eq!(defaults.bitrate_kbps, 4_000);
        assert_eq!(defaults.resolution, ResolutionPreset::P1080);
        assert_eq!(defaults.fps, 30);
        assert_eq!(defaults.keyframe_interval_secs, 2);
        assert_eq!(defaults.audio_bitrate_kbps, None);
        defaults.validate().expect("default auto-compress config");

        // Legacy TOML without the table must keep the defaults.
        let legacy: AppConfig =
            toml::from_str("output_dir = \"clips\"\n").expect("parse legacy config");
        assert_eq!(legacy.auto_compress_options, defaults);
        assert!(!legacy.auto_compress);

        // A partially persisted table keeps defaults for missing newer fields.
        let partial: AppConfig = toml::from_str(
            "output_dir = \"clips\"\n\
             [auto_compress_options]\n\
             target_size_mb = 50.0\n",
        )
        .expect("parse partial table");
        assert_eq!(partial.auto_compress_options.target_size_mb, 50.0);
        assert_eq!(partial.auto_compress_options.mode, AutoCompressMode::Basic);
        assert_eq!(partial.auto_compress_options.keyframe_interval_secs, 2);
        assert_eq!(partial.auto_compress_options.audio_bitrate_kbps, None);

        // Every Advanced field must survive a serialize/deserialize round trip.
        let mut cfg = AppConfig::default();
        cfg.auto_compress = true;
        cfg.auto_compress_options = AutoCompressConfig {
            mode: AutoCompressMode::Advanced,
            target_size_mb: 42.5,
            codec: VideoCodec::Av1,
            bitrate_kbps: 7_500,
            resolution: ResolutionPreset::Custom {
                width: 1600,
                height: 900,
            },
            fps: 48,
            keyframe_interval_secs: 1,
            audio_bitrate_kbps: Some(128),
        };
        cfg.validate().expect("advanced config must validate");
        let encoded = toml::to_string_pretty(&cfg).expect("serialize config");
        let decoded: AppConfig = toml::from_str(&encoded).expect("deserialize config");
        assert!(decoded.auto_compress);
        assert_eq!(decoded.auto_compress_options, cfg.auto_compress_options);
        assert!(encoded.contains("audio_bitrate_kbps = 128"));
    }

    #[test]
    fn auto_compress_options_validation_rejects_out_of_range_values() {
        let base = AutoCompressConfig::default();

        let mut target_low = base.clone();
        target_low.target_size_mb = 0.9;
        assert!(target_low.validate().is_err());
        let mut target_high = base.clone();
        target_high.target_size_mb = 10_240.5;
        assert!(target_high.validate().is_err());
        let mut target_nan = base.clone();
        target_nan.target_size_mb = f64::NAN;
        assert!(target_nan.validate().is_err());

        let mut bitrate_low = base.clone();
        bitrate_low.bitrate_kbps = 499;
        assert!(bitrate_low.validate().is_err());
        let mut bitrate_high = base.clone();
        bitrate_high.bitrate_kbps = 150_001;
        assert!(bitrate_high.validate().is_err());

        let mut fps_zero = base.clone();
        fps_zero.fps = 0;
        assert!(fps_zero.validate().is_err());
        let mut fps_high = base.clone();
        fps_high.fps = 241;
        assert!(fps_high.validate().is_err());

        let mut gop_zero = base.clone();
        gop_zero.keyframe_interval_secs = 0;
        assert!(gop_zero.validate().is_err());
        let mut gop_high = base.clone();
        gop_high.keyframe_interval_secs = 11;
        assert!(gop_high.validate().is_err());

        let mut audio_low = base.clone();
        audio_low.audio_bitrate_kbps = Some(63);
        assert!(audio_low.validate().is_err());
        let mut audio_high = base.clone();
        audio_high.audio_bitrate_kbps = Some(513);
        assert!(audio_high.validate().is_err());

        let mut odd_custom = base.clone();
        odd_custom.resolution = ResolutionPreset::Custom {
            width: 1601,
            height: 900,
        };
        assert!(odd_custom.validate().is_err());
        let mut tiny_custom = base.clone();
        tiny_custom.resolution = ResolutionPreset::Custom {
            width: 32,
            height: 32,
        };
        assert!(tiny_custom.validate().is_err());

        let mut valid_audio = base.clone();
        valid_audio.audio_bitrate_kbps = Some(64);
        valid_audio.validate().expect("64 kbps is valid");
        valid_audio.audio_bitrate_kbps = Some(512);
        valid_audio.validate().expect("512 kbps is valid");
    }

    #[test]
    fn basic_auto_compress_derives_clamped_bitrate_and_reports_unreachable_target() {
        let mut cfg = AppConfig::default();
        cfg.audio.game_system.enabled = false;
        cfg.audio.microphone.enabled = false;
        cfg.audio.voice_chat.enabled = false;
        cfg.auto_compress = true;
        cfg.auto_compress_options.mode = AutoCompressMode::Basic;
        cfg.auto_compress_options.target_size_mb = 25.0;
        cfg.encoder.bitrate_kbps = 10_000;
        cfg.buffer.duration_secs = 30;

        // 25 MB * 8000 / 30 s = 6666 kbps total; no audio -> all video.
        assert_eq!(cfg.video_bitrate_kbps(), 6_666);
        assert!(cfg.auto_compress_target_reachable());
        assert!((cfg.estimated_clip_mb() - 25.0).abs() < 0.01);

        // A target larger than the configured encoder rate must never boost bitrate.
        cfg.auto_compress_options.target_size_mb = 10_000.0;
        assert_eq!(cfg.video_bitrate_kbps(), cfg.encoder.bitrate_kbps);
        assert!(cfg.auto_compress_target_reachable());

        // A tiny target on a long window hits the 500 kbps video floor and is explicitly
        // reported as unreachable instead of silently overshooting.
        cfg.auto_compress_options.target_size_mb = 1.0;
        cfg.buffer.duration_secs = 300;
        cfg.audio.game_system.enabled = true;
        cfg.audio.microphone.enabled = true;
        assert_eq!(cfg.video_bitrate_kbps(), AUTO_COMPRESS_MIN_VIDEO_KBPS);
        assert!(!cfg.auto_compress_target_reachable());
        assert!((cfg.basic_auto_compress_floor_mb() - 33.15).abs() < 0.01);
        assert!((cfg.estimated_clip_mb() - 33.15).abs() < 0.01);

        // Actual-size checks are strict and only apply to Basic mode.
        assert_eq!(cfg.auto_compress_target_bytes(), Some(1_000_000));
        assert_eq!(cfg.auto_compress_target_met(1_000_000), Some(true));
        assert_eq!(cfg.auto_compress_target_met(1_000_001), Some(false));

        cfg.auto_compress_options.mode = AutoCompressMode::Advanced;
        assert_eq!(cfg.auto_compress_target_bytes(), None);
        assert_eq!(cfg.auto_compress_target_met(1), None);
        assert!(cfg.auto_compress_target_reachable());

        cfg.auto_compress = false;
        assert_eq!(cfg.auto_compress_target_bytes(), None);
        assert_eq!(cfg.video_bitrate_kbps(), cfg.encoder.bitrate_kbps);
    }

    #[test]
    fn advanced_auto_compress_maps_every_override_to_the_pipeline() {
        let mut cfg = AppConfig::default();
        cfg.auto_compress = true;
        cfg.auto_compress_options = AutoCompressConfig {
            mode: AutoCompressMode::Advanced,
            target_size_mb: 25.0,
            codec: VideoCodec::Av1,
            bitrate_kbps: 6_000,
            resolution: ResolutionPreset::P720,
            fps: 24,
            keyframe_interval_secs: 1,
            audio_bitrate_kbps: Some(96),
        };
        cfg.encoder.codec = VideoCodec::H264;
        cfg.encoder.keyframe_interval_secs = 2;
        cfg.capture.resolution = ResolutionPreset::P1080;
        cfg.capture.fps = 60;
        cfg.audio.bitrate_kbps = 192;

        assert_eq!(cfg.video_bitrate_kbps(), 6_000);
        assert_eq!(cfg.effective_video_codec(), VideoCodec::Av1);
        assert_eq!(cfg.effective_audio_codec(), AudioCodec::Opus);
        assert_eq!(cfg.effective_audio_bitrate_kbps(), 96);
        assert_eq!(cfg.effective_keyframe_interval_secs(), 1);

        let mut pipeline = cfg.clone();
        cfg.apply_auto_compress_to(&mut pipeline);
        assert_eq!(pipeline.encoder.bitrate_kbps, 6_000);
        assert_eq!(pipeline.encoder.codec, VideoCodec::Av1);
        assert_eq!(pipeline.encoder.keyframe_interval_secs, 1);
        assert_eq!(pipeline.capture.resolution, ResolutionPreset::P720);
        assert_eq!(pipeline.capture.fps, 24);
        assert_eq!(pipeline.audio.bitrate_kbps, 96);
        assert_eq!(pipeline.audio.codec, cfg.audio.codec);
        assert_eq!(cfg.effective_video_codec().container_ext(), "webm");

        // Advanced options must not leak into Basic mode.
        cfg.auto_compress_options.mode = AutoCompressMode::Basic;
        let mut basic_pipeline = cfg.clone();
        cfg.apply_auto_compress_to(&mut basic_pipeline);
        assert_eq!(
            basic_pipeline.encoder.bitrate_kbps,
            cfg.video_bitrate_kbps()
        );
        assert_eq!(basic_pipeline.encoder.codec, cfg.encoder.codec);
        assert_eq!(
            basic_pipeline.encoder.keyframe_interval_secs,
            cfg.encoder.keyframe_interval_secs
        );
        assert_eq!(basic_pipeline.capture.resolution, cfg.capture.resolution);
        assert_eq!(basic_pipeline.capture.fps, cfg.capture.fps);
        assert_eq!(basic_pipeline.audio.bitrate_kbps, cfg.audio.bitrate_kbps);

        // Disabled auto-compress is a no-op for the pipeline clone.
        cfg.auto_compress = false;
        let mut untouched = cfg.clone();
        cfg.apply_auto_compress_to(&mut untouched);
        assert_eq!(untouched, cfg);
        assert_eq!(cfg.effective_video_codec(), cfg.encoder.codec);
        assert_eq!(cfg.effective_audio_bitrate_kbps(), cfg.audio.bitrate_kbps);
        assert_eq!(
            cfg.effective_keyframe_interval_secs(),
            cfg.encoder.keyframe_interval_secs
        );
    }
}
