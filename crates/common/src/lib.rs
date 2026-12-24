//! Shared domain types, configuration, error types, and backend traits for `cliprs`.

pub mod config;
pub mod error;
pub mod ffmpeg;
pub mod frame;
pub mod media;
pub mod metadata;
pub mod traits;

pub use config::{
    AppConfig, AudioConfig, AudioTrackSettings, AutoCompressConfig, AutoCompressMode, BufferConfig,
    CaptureConfig, EncoderConfig, HotkeyConfig, NestripAuthMode, NestripConfig, NestripServer,
    OverlayConfig, OverlayPosition, StorageCapPolicy, StorageConfig, StorageEstimate,
    DEFAULT_NESTRIP_REDIRECT_PORT, MAX_CAPTURE_FPS, MAX_REPLAY_DURATION_SECS,
    MAX_RESOLUTION_HEIGHT, MAX_RESOLUTION_WIDTH, MIN_CAPTURE_FPS, MIN_REPLAY_DURATION_SECS,
    MIN_RESOLUTION_DIMENSION,
};
pub use error::{ClipError, Result};
pub use ffmpeg::{find_ffmpeg, find_ffprobe, force_english_locale};
pub use frame::{CaptureTarget, CapturedFrame, FramePayload};
#[cfg(target_os = "windows")]
pub use frame::{D3D11DeviceHandle, D3D11TextureHandle};
pub use media::{
    AudioCodec, AudioPcmFrame, AudioTrackKind, EncodedAudioPacket, EncodedVideoPacket,
    EncoderPreference, MediaPacket, PixelFormat, QualityPreset, ResolutionPreset, VideoCodec,
};
pub use metadata::{AudioTrackInfo, ClipMetadata};
pub use traits::{AudioCaptureBackend, AudioEncoder, CaptureBackend, VideoEncoder};

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use tempfile::tempdir;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn shared_types_are_send_and_sync() {
        assert_send_sync::<CapturedFrame>();
        assert_send_sync::<FramePayload>();
        assert_send_sync::<EncodedVideoPacket>();
        assert_send_sync::<EncodedAudioPacket>();
        assert_send_sync::<MediaPacket>();
        assert_send_sync::<AudioPcmFrame>();
        assert_send_sync::<AppConfig>();
        assert_send_sync::<QualityPreset>();
        assert_send_sync::<StorageEstimate>();
        assert_send_sync::<NestripConfig>();
        assert_send_sync::<NestripServer>();
        assert_send_sync::<NestripAuthMode>();
        assert_send_sync::<OverlayConfig>();
        assert_send_sync::<OverlayPosition>();
        assert_send_sync::<ClipMetadata>();
        assert_send_sync::<ClipError>();
    }

    #[test]
    fn default_config_validates_and_roundtrips_toml() {
        let dir = tempdir().expect("create tempdir");
        let path = dir.path().join("config.toml");

        let cfg = AppConfig::default();
        cfg.validate().expect("default config must be valid");
        cfg.save(&path).expect("save config");

        let loaded = AppConfig::load_or_default(&path).expect("load config");
        assert_eq!(cfg, loaded);
    }

    #[test]
    fn config_validation_rejects_invalid_values() {
        let mut cfg = AppConfig::default();
        cfg.capture.fps = 0;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.capture.resolution = ResolutionPreset::Custom {
            width: 1921,
            height: 1080,
        };
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.buffer.duration_secs = 2;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.audio.sample_rate = 22_050;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.audio.microphone.gain_db = 40.0;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.overlay.duration_ms = 499;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.overlay.duration_ms = 10_001;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.overlay.duration_ms = 500;
        assert!(cfg.validate().is_ok());
        cfg.overlay.duration_ms = 10_000;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn legacy_config_toml_without_overlay_deserializes_with_defaults() {
        let legacy_toml = r#"
output_dir = "clips"
play_save_chime = true
start_minimized = false
"#;
        let parsed: AppConfig = toml::from_str(legacy_toml).expect("parse legacy config.toml");
        assert!(parsed.overlay.enabled);
        assert_eq!(parsed.overlay.position, OverlayPosition::TopRight);
        assert_eq!(parsed.overlay.duration_ms, 2_800);
        assert_eq!(parsed.nestrip, NestripConfig::default());
        assert_eq!(parsed.nestrip.server, NestripServer::Production);
        assert_eq!(parsed.nestrip.auth_mode, NestripAuthMode::OAuth);
        assert_eq!(parsed.nestrip.redirect_port, DEFAULT_NESTRIP_REDIRECT_PORT);
        assert!(parsed.nestrip.copy_url_on_upload);
        assert!(!parsed.nestrip.auto_upload);
        parsed.validate().expect("legacy config should validate");
    }

    #[test]
    fn nestrip_config_defaults_validation_and_urls() {
        let mut cfg = NestripConfig::default();
        assert_eq!(cfg.server, NestripServer::Production);
        assert_eq!(cfg.auth_mode, NestripAuthMode::OAuth);
        assert_eq!(cfg.redirect_port, 24680);
        assert_eq!(cfg.redirect_uri(), "http://127.0.0.1:24680/callback");
        assert_eq!(cfg.authorize_url(), "https://nest.rip/oauth/authorize");
        assert_eq!(cfg.server.api_base_url(), "https://nest.rip/api");
        assert_eq!(cfg.server.web_base_url(), "https://nest.rip");
        assert_eq!(
            NestripServer::Beta.api_base_url(),
            "https://beta.nest.rip/api"
        );
        assert_eq!(NestripServer::Beta.web_base_url(), "https://beta.nest.rip");
        assert_eq!(
            NestripServer::Beta.default_authorize_url(),
            "https://beta.nest.rip/oauth/authorize"
        );
        assert!(cfg.copy_url_on_upload);
        assert!(!cfg.auto_upload);
        cfg.validate()
            .expect("default nestrip config must validate");

        cfg.server = NestripServer::Beta;
        assert_eq!(cfg.authorize_url(), "https://beta.nest.rip/oauth/authorize");

        cfg.authorize_url_override = Some("https://custom.nest.rip/auth?a=1&b=2#ok".to_string());
        assert_eq!(
            cfg.authorize_url(),
            "https://custom.nest.rip/auth?a=1&b=2#ok"
        );
        cfg.validate().expect("valid override should pass");

        for bad in [
            "javascript:alert(1)",
            "https://nest.rip/auth with spaces",
            "https://nest.rip/auth\"quote",
            "https://nest.rip/auth'single",
            "https://nest.rip/auth`tick",
            "https://nest.rip/auth\\slash",
            "https://nest.rip/auth<tag>",
            "https://nest.rip/auth|pipe",
            "https://nest.rip/auth^caret",
            "https://nest.rip/auth{brace}",
            "https://nest.rip/auth$var",
            "https://nest.rip/auth;cmd",
            "https://#foo",
            "https://:80/path",
            "https://@evil.com",
            "https:///empty-host",
            "https://?query=only",
        ] {
            cfg.authorize_url_override = Some(bad.to_string());
            assert!(
                cfg.validate().is_err(),
                "authorize_url_override should reject {bad:?}"
            );
        }

        cfg.authorize_url_override = None;
        cfg.redirect_port = 80;
        assert!(cfg.validate().is_err());

        cfg.redirect_port = 1024;
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.redirect_uri(), "http://127.0.0.1:1024/callback");

        // Roundtrip with non-default fields through TOML
        let mut app_cfg = AppConfig::default();
        app_cfg.nestrip.server = NestripServer::Beta;
        app_cfg.nestrip.auth_mode = NestripAuthMode::ApiKey;
        app_cfg.nestrip.client_id = "app_12345".to_string();
        app_cfg.nestrip.redirect_port = 25000;
        app_cfg.nestrip.folder_id = Some("550e8400-e29b-41d4-a716-446655440000".to_string());
        app_cfg.nestrip.folder_name = Some("Highlights".to_string());
        app_cfg.nestrip.copy_url_on_upload = false;
        app_cfg.nestrip.auto_upload = true;

        let serialized = toml::to_string_pretty(&app_cfg).expect("serialize");
        let reparsed: AppConfig = toml::from_str(&serialized).expect("deserialize");
        assert_eq!(reparsed.nestrip, app_cfg.nestrip);
    }

    #[test]
    fn overlay_config_roundtrips_all_positions() {
        for position in [
            OverlayPosition::TopRight,
            OverlayPosition::TopLeft,
            OverlayPosition::BottomRight,
            OverlayPosition::BottomLeft,
        ] {
            let mut cfg = AppConfig::default();
            cfg.overlay.enabled = false;
            cfg.overlay.position = position;
            cfg.overlay.duration_ms = 3_500;

            let serialized = toml::to_string_pretty(&cfg).expect("serialize config");
            let parsed: AppConfig = toml::from_str(&serialized).expect("deserialize config");
            assert_eq!(parsed.overlay, cfg.overlay);
        }
    }

    #[test]
    fn resolution_preset_resolves_to_even_dimensions() {
        assert_eq!(ResolutionPreset::Source.resolve(2560, 1440), (2560, 1440));
        assert_eq!(ResolutionPreset::P1080.resolve(2560, 1440), (1920, 1080));
        assert_eq!(ResolutionPreset::P720.resolve(2560, 1440), (1280, 720));
        assert_eq!(ResolutionPreset::P1080.resolve(1280, 720), (1280, 720));
        assert_eq!(ResolutionPreset::P720.resolve(3440, 1440), (1720, 720));
        assert_eq!(ResolutionPreset::Source.resolve(1919, 1079), (1918, 1078));
    }

    #[test]
    fn media_packet_and_pcm_helpers_work() {
        let video = EncodedVideoPacket {
            pts_us: 33_333,
            dts_us: 33_333,
            duration_us: 16_666,
            is_keyframe: true,
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            data: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
            codec_config: Some(Bytes::from_static(&[0, 0, 0, 1, 0x67])),
        };
        assert_eq!(video.byte_len(), 10);

        let pkt = MediaPacket::Video(video);
        assert!(pkt.is_video());
        assert!(!pkt.is_audio());
        assert_eq!(pkt.pts_us(), 33_333);
        assert_eq!(pkt.byte_len(), 10);

        let pcm = AudioPcmFrame {
            track_id: AudioTrackKind::Microphone.default_track_id(),
            kind: AudioTrackKind::Microphone,
            pts_us: 0,
            sample_rate: 48_000,
            channels: 2,
            samples: vec![0.0; 960],
        };
        assert_eq!(pcm.frame_count(), 480);
        assert_eq!(pcm.duration_us(), 10_000);
    }

    #[test]
    fn gain_db_to_linear_respects_mute() {
        let mut s = AudioTrackSettings::default();
        assert!((s.linear_gain() - 1.0).abs() < 1e-6);
        s.gain_db = -6.0;
        assert!((s.linear_gain() - 0.5011872).abs() < 1e-4);
        s.muted = true;
        assert_eq!(s.linear_gain(), 0.0);
    }

    #[test]
    fn quality_presets_roundtrip_custom_detection_and_ram_bump() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.detect_quality_preset(), None); // default is 1080p60 @ 10 Mbps

        for preset in QualityPreset::ALL {
            cfg.apply_quality_preset(preset);
            assert_eq!(cfg.detect_quality_preset(), Some(preset));
            assert_eq!(cfg.capture.resolution, preset.resolution());
            assert_eq!(cfg.capture.fps, preset.fps());
            assert_eq!(cfg.encoder.bitrate_kbps, preset.bitrate_kbps());
            assert_eq!(
                cfg.encoder.keyframe_interval_secs,
                preset.keyframe_interval_secs()
            );
            cfg.validate().expect("preset config must validate");
        }

        // Lossless 30s @ 50 Mbps + audio (~189 MB) must auto-bump RAM cap past default 64 MB.
        let est = cfg.storage_estimate();
        assert!(est.clip_mb > 180.0);
        assert!(est.mb_per_minute > 360.0);
        assert!((est.ten_clips_mb - est.clip_mb * 10.0).abs() < 1e-6);
        assert!(!est.exceeds_ram_cap);
        assert!(cfg.buffer.max_memory_mb >= 192);

        // Tweaking bitrate switches back to Custom (None).
        cfg.encoder.bitrate_kbps = 12_000;
        assert_eq!(cfg.detect_quality_preset(), None);

        // auto_compress (Basic mode, default 25 MB target) derives the video bitrate from the
        // target file size and replay duration, minus active audio bitrate.
        cfg.apply_quality_preset(QualityPreset::High);
        let full = cfg.storage_estimate();
        cfg.auto_compress = true;
        let compressed = cfg.storage_estimate();
        assert!(compressed.clip_mb < full.clip_mb);
        let expected_total_kbps = (cfg.auto_compress_options.target_size_mb * 8000.0
            / f64::from(cfg.buffer.duration_secs)) as u32;
        let expected_video_kbps =
            expected_total_kbps.saturating_sub(cfg.active_audio_bitrate_kbps());
        assert_eq!(compressed.effective_video_kbps, expected_video_kbps);
        assert!(compressed.clip_mb <= cfg.auto_compress_options.target_size_mb + 0.5);

        // Basic mode never raises the bitrate above the configured encoder rate.
        cfg.auto_compress_options.target_size_mb = 10_000.0;
        assert_eq!(cfg.video_bitrate_kbps(), cfg.encoder.bitrate_kbps);

        // Advanced mode uses the explicit bitrate override directly.
        cfg.auto_compress_options.mode = AutoCompressMode::Advanced;
        cfg.auto_compress_options.bitrate_kbps = 4_000;
        assert_eq!(cfg.video_bitrate_kbps(), 4_000);

        // Advanced overrides are applied to pipeline-bound config clones.
        cfg.auto_compress_options.codec = VideoCodec::Hevc;
        cfg.auto_compress_options.fps = 24;
        cfg.auto_compress_options.resolution = ResolutionPreset::P720;
        let mut pipeline_cfg = cfg.clone();
        cfg.apply_auto_compress_to(&mut pipeline_cfg);
        assert_eq!(pipeline_cfg.encoder.bitrate_kbps, 4_000);
        assert_eq!(pipeline_cfg.encoder.codec, VideoCodec::Hevc);
        assert_eq!(pipeline_cfg.capture.fps, 24);
        assert_eq!(pipeline_cfg.capture.resolution, ResolutionPreset::P720);
    }
}

#[cfg(target_os = "linux")]
pub mod linux_pipe;
