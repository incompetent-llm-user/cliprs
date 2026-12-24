//! Application orchestration, CLI, system tray, global hotkeys, save chime, OS utilities,
//! game auto-detection, and native `egui` UI for `cliprs`.

pub mod audio_playback;
pub mod autodetect;
pub mod chime;
pub mod cli;
pub mod daemon;
pub mod gpu_diagnostics;
pub mod hotkey;
pub mod logging;
pub mod nestrip;
pub mod overlay;
pub mod pipeline;
pub mod platform;
pub mod single_instance;
pub mod tray;
pub mod ui;

pub use autodetect::{AutoDetectEvent, GameAutoDetector, GameDetectorState};
pub use chime::{build_save_chime_wav, play_save_chime};
pub use cliprs_common::{
    AppConfig, ClipError, NestripAuthMode, NestripConfig, NestripServer, OverlayConfig,
    OverlayPosition, Result, DEFAULT_NESTRIP_REDIRECT_PORT,
};
pub use daemon::{run_daemon, DaemonOptions};
pub use hotkey::{
    parse_hotkey, HotkeyAction, HotkeyDebouncer, HotkeyManager, SharedHotkeyMap,
    DEFAULT_HOTKEY_DEBOUNCE, DEFAULT_SAVE_CLIP_HOTKEY,
};
pub use logging::{
    crash_log_path, init_logging, install_panic_hook, log_file_path, logs_dir,
    show_fatal_error_dialog, CRASH_LOG_FILE_NAME, LOG_FILE_NAME, MAX_LOG_FILE_BYTES,
};
pub use nestrip::{
    build_authorize_url, credentials_path_for_config, start_oauth_flow, NestripAccountSummary,
    NestripClient, NestripCredentials, NestripFileStats, NestripFolder, NestripTokenResponse,
    NestripUploadResponse, NestripUser, OAuthFlowHandle, OAuthFlowResult,
    NESTRIP_CREDENTIALS_FILENAME, NESTRIP_OAUTH_SCOPES,
};
pub use overlay::{
    compute_overlay_frame, compute_overlay_origin, paint_in_app_overlay,
    paint_in_app_overlay_in_rect, render_overlay_bitmap, show_desktop_overlay, InAppOverlayState,
    OverlayBitmap, OverlayFrameState, OverlayKind, OverlayNotification,
};
pub use pipeline::{ClipSaveHandle, PipelineStats, RecordingPipeline};
pub use platform::{
    copy_file_to_clipboard, copy_text_to_clipboard, is_start_with_windows_enabled,
    open_folder_selecting, open_screen_recording_settings, open_url_in_browser,
    set_start_with_windows,
};
pub use single_instance::{
    acquire_single_instance, SingleInstanceGuard, SingleInstanceResult, MAIN_WINDOW_TITLE,
    WINDOWS_MUTEX_NAME,
};
pub use tray::{generate_tray_icon_rgba, pump_os_events, TrayCommand, TrayDaemon, TrayStatus};
pub use ui::run_gui;

/// Workspace crate version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
