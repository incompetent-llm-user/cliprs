//! Native `eframe` / `egui` graphical shell for `cliprs`.
//!
//! Coordinates the recording pipeline, background services and native views.

pub mod components;
mod header;
pub mod library;
pub mod player;
pub mod settings;
pub mod theme;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cliprs_buffer::ExportReport;
use cliprs_common::{
    AppConfig, AudioConfig, AudioTrackKind, CaptureTarget, ClipError, HotkeyConfig,
    NestripAuthMode, NestripConfig, OverlayPosition, Result,
};
use cliprs_editor::{compress_for_target, CompressOptions, CompressReport};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender};
use egui::{
    Align, Align2, Area, Context, Event, Frame, IconData, Id, Key, Layout, Margin, Order, Pos2,
    Rect, RichText, Sense, Shadow, Stroke, Ui, UiBuilder, Vec2, ViewportBuilder, ViewportCommand,
};
use parking_lot::Mutex;

use crate::autodetect::{
    AutoDetectEvent, GameAutoDetector, DEFAULT_AUTODETECT_INTERVAL, DEFAULT_STOP_HYSTERESIS_POLLS,
};
use crate::chime::play_save_chime;
use crate::hotkey::{
    HotkeyAction, HotkeyDebouncer, HotkeyManager, SharedHotkeyMap, DEFAULT_SAVE_CLIP_HOTKEY,
};
use crate::nestrip::{
    credentials_path_for_config, start_oauth_flow, NestripAccountSummary, NestripClient,
    NestripCredentials, NestripFileStats, NestripFolder, NestripUploadResponse, OAuthFlowHandle,
};
use crate::overlay::{
    paint_in_app_overlay_in_rect, show_desktop_overlay, InAppOverlayState, OverlayNotification,
    OVERLAY_MARGIN_PX,
};
use crate::pipeline::{PipelineStats, RecordingPipeline};
use crate::platform::{
    copy_file_to_clipboard, copy_text_to_clipboard, open_folder_selecting, set_start_with_windows,
};
use crate::tray::{generate_tray_icon_rgba, TrayCommand, TrayDaemon, TrayStatus};
use crate::ui::components::{icon_button, icon_widget, paint_icon, secondary_button, Icon};
use crate::ui::library::{ActiveClipJobs, ClipLibrary, LibraryAction, LibraryClip};
use crate::ui::player::{unique_derived_clip_path, ClipEditor, EditorEvent};
use crate::ui::settings::{
    needs_pipeline_restart, GeneralPreferencesPatch, NestripUiStatus, SettingsAction, SettingsView,
};
use crate::ui::theme::{
    apply_cliprs_theme, font_medium, format_bytes, ACCENT, ACCENT_BORDER, BG_CANVAS, BG_CARD,
    CORNER_PANEL, DESTRUCTIVE, DESTRUCTIVE_BORDER, SPACE_2, SPACE_4, STATUS_LIVE,
    STATUS_LIVE_BORDER, STATUS_WARNING, STATUS_WARNING_BORDER, STATUS_WARNING_SOFT, TEXT_PRIMARY,
};

/// Always-alive background event dispatcher cadence (independent of `eframe` redraws / App Nap).
const BG_DISPATCH_INTERVAL: Duration = Duration::from_millis(20);
/// Idle repaint interval keeping background GUI CPU utilization near 0%.
const IDLE_REPAINT_INTERVAL: Duration = Duration::from_millis(250);
/// Active clip playback repaint interval (~60 fps smooth playhead & 1080p60 frame updates).
const PLAYBACK_REPAINT_INTERVAL: Duration = Duration::from_millis(16);
/// Progress repaint interval when an async export/compression job is running.
const JOB_PROGRESS_REPAINT_INTERVAL: Duration = Duration::from_millis(100);
/// Backoff between automatic pipeline recovery attempts after an unexpected capture stop.
const RECOVERY_BACKOFF: Duration = Duration::from_secs(2);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    Library,
    Editor,
    Settings,
}

/// Visual tone for non-blocking floating toast banners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    Success,
    Info,
    Error,
}

struct Toast {
    kind: ToastKind,
    message: String,
    created_at: Instant,
    duration: Duration,
}

struct QuickCompressJob {
    source_path: PathBuf,
    progress_bits: Arc<AtomicU32>,
    rx: Receiver<Result<CompressReport>>,
}

struct NestripVerifyJob {
    session_gen: u64,
    is_initial_verify: bool,
    rx: Receiver<Result<(NestripCredentials, NestripAccountSummary)>>,
}

struct ActiveUploadJob {
    session_gen: u64,
    clip_path: PathBuf,
    progress_bits: Arc<AtomicU32>,
    /// `Some(rx)` for GUI-initiated uploads; `None` when tracked by `cliprs-bg-dispatch`.
    rx: Option<Receiver<Result<(NestripUploadResponse, NestripCredentials)>>>,
}

/// Active asynchronous replay export polled on the always-alive background dispatcher thread.
struct PendingSave {
    rx: Receiver<Result<ExportReport>>,
}

/// Synchronized `nest.rip` credential/upload state shared with the background dispatcher thread.
struct SharedNestripState {
    creds_path: PathBuf,
    credentials: NestripCredentials,
    session_gen: u64,
    upload_in_progress: bool,
}

/// Commands dispatched from the GUI thread to `cliprs-bg-dispatch`.
enum BgCommand {
    SaveClip,
    ToggleRecording,
    RetryCapture,
}

/// Events emitted by `cliprs-bg-dispatch` to [`CliprsApp`] followed by `egui_ctx.request_repaint()`.
#[derive(Debug)]
enum BgUiEvent {
    ClipSaved(ExportReport),
    ShowWindow,
    OpenLibrary,
    Quit,
    Toast(ToastKind, String),
    ShowInAppOverlay(OverlayNotification),
    MicMuteToggled(bool),
    CaptureRetryFinished,
    /// A clip save was rejected because the storage cap was reached under the `ask` policy;
    /// the GUI shows the storage-cap prompt modal.
    StorageCapReached {
        usage_bytes: u64,
        cap_bytes: u64,
    },
    AutoUploadStarted {
        clip_path: PathBuf,
        progress_bits: Arc<AtomicU32>,
        session_gen: u64,
    },
    AutoUploadFinished {
        clip_label: String,
        session_gen: u64,
        share_url: String,
        copied_url: bool,
        updated_creds: Option<NestripCredentials>,
        error: Option<String>,
    },
    RefreshTray,
}

/// Action returned by the compact amber capture-fallback / Screen Recording permission banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureBannerAction {
    None,
    #[cfg(target_os = "macos")]
    RequestScreenRecording,
    RetryCapture,
}

/// Shared runtime handles owned by the always-alive `cliprs-bg-dispatch` thread.
struct BgDispatchContext {
    pipeline: Arc<Mutex<Option<RecordingPipeline>>>,
    config: Arc<Mutex<AppConfig>>,
    shared_hotkeys: SharedHotkeyMap,
    tray_rx: Option<Receiver<TrayCommand>>,
    autodetect_rx: Arc<Mutex<Option<Receiver<AutoDetectEvent>>>>,
    nestrip: Arc<Mutex<SharedNestripState>>,
    user_paused: Arc<AtomicBool>,
    force_quit: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    cmd_rx: Receiver<BgCommand>,
    /// Optional injected hotkey action channel used by deterministic unit tests.
    test_hotkey_rx: Option<Receiver<HotkeyAction>>,
    ui_tx: Sender<BgUiEvent>,
    egui_ctx: Context,
}

/// Choose one wgpu backend for the desktop GUI instead of letting `eframe` enumerate every
/// available backend (which loads each vendor driver into the process).
///
/// An explicit `WGPU_BACKEND` override is respected. On Windows, the default is D3D12 (a single
/// backend, including its WARP software fallback). This deliberately avoids Vulkan by default:
/// the egui-wgpu 0.38.1 idle device-loss panic (emilk/egui#8450) has been reported on Vulkan,
/// and stability takes priority over the extra idle memory Vulkan saves. Users who prefer
/// Vulkan can opt in with `WGPU_BACKEND=vulkan`.
fn preferred_wgpu_backends() -> Option<eframe::wgpu::Backends> {
    pick_wgpu_backends(eframe::wgpu::Backends::from_env())
}

/// Pure backend-selection policy used by [`preferred_wgpu_backends`] and unit tests.
fn pick_wgpu_backends(
    env_override: Option<eframe::wgpu::Backends>,
) -> Option<eframe::wgpu::Backends> {
    if env_override.is_some() {
        return env_override;
    }

    #[cfg(target_os = "windows")]
    {
        Some(eframe::wgpu::Backends::DX12)
    }

    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Launch the native `eframe` / `egui` `cliprs` desktop application.
pub fn run_gui(config: AppConfig, config_path: PathBuf) -> Result<()> {
    // Persist initial default config on first run so users can inspect or edit config.toml.
    if !config_path.exists() {
        if let Err(err) = config.save(&config_path) {
            tracing::warn!(
                path = %config_path.display(),
                error = %err,
                "could not persist initial default config.toml"
            );
        }
    }

    let (icon_rgba, icon_w, icon_h) = generate_tray_icon_rgba(64, true);
    let icon = IconData {
        rgba: icon_rgba,
        width: icon_w,
        height: icon_h,
    };

    let viewport = ViewportBuilder::default()
        .with_title("cliprs")
        .with_app_id("cliprs")
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([940.0, 620.0])
        .with_icon(Arc::new(icon));
    let start_minimized = config.start_minimized;

    let mut native_options = eframe::NativeOptions {
        viewport,
        centered: true,
        ..Default::default()
    };

    // Favor memory over allocation performance for the GUI device. wgpu's default
    // `MemoryHints::Performance` lets the Vulkan/D3D12 backends sub-allocate large device
    // memory blocks (measured ~170-180 MB private bytes on the reporter's AMD GPU) for the
    // handful of tiny egui textures/buffers this UI uses. `MemoryUsage` keeps the same
    // rendering path/backend but requests small blocks, which is appropriate for an
    // idle-heavy desktop UI that shares the GPU with game capture.
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(ref mut setup) =
        native_options.wgpu_options.wgpu_setup
    {
        let base_device_descriptor = Arc::clone(&setup.device_descriptor);
        setup.device_descriptor = Arc::new(move |adapter| {
            let mut descriptor = base_device_descriptor(adapter);
            descriptor.memory_hints = eframe::wgpu::MemoryHints::MemoryUsage;
            descriptor
        });
    }

    // Pin the GUI to a single wgpu backend. eframe's default (`PRIMARY | GL`) creates
    // instances for Vulkan, D3D12 *and* OpenGL, which forces the AMD/NVIDIA/Intel Vulkan,
    // D3D12 and OpenGL driver DLLs into the process at once even though only one renders.
    // On the reporter's AMD RX 6700 XT that idle baseline alone costs ~82 MB private /
    // ~71 MB working set (three drivers resident: amdvlk64, amdxc64, atio6axx).
    //
    // DX12 is deliberately the Windows default: Vulkan is the backend associated with the
    // captured egui-wgpu 0.38.1 device-loss panic (emilk/egui#8450), so crash hardening wins
    // over Vulkan's ~100 MB lower idle private footprint. `WGPU_BACKEND` remains an explicit
    // escape hatch for users who want Vulkan (or to force another backend).
    if let Some(backends) = preferred_wgpu_backends() {
        if let eframe::egui_wgpu::WgpuSetup::CreateNew(ref mut setup) =
            native_options.wgpu_options.wgpu_setup
        {
            setup.instance_descriptor.backends = backends;
        }
        tracing::info!(
            backends = ?backends,
            "pinned native GUI to a single wgpu backend to avoid loading unused GPU drivers"
        );
    }

    // GPU memory-pressure hardening (see ARCHITECTURE.md "GPU device loss
    // mitigation"): cap the presentation engine at one queued frame instead of
    // wgpu's default of two, shrinking the swapchain memory the GUI holds on the
    // GPU that is shared with the capture/encode pipeline.
    native_options
        .wgpu_options
        .surface
        .desired_maximum_frame_latency = Some(1);

    let app_creator: eframe::AppCreator<'_> = Box::new(move |cc: &eframe::CreationContext<'_>| {
        let mut app = CliprsApp::new(cc, config, config_path);
        if start_minimized {
            app.pending_start_minimized = true;
        }
        Ok(Box::new(app))
    });

    // Wrap the event loop in `catch_unwind` so a panic inside eframe/egui-wgpu
    // (notably the egui-wgpu 0.38.1 device-loss panic in `Renderer::update_buffers`,
    // upstream emilk/egui#8450) unwinds through the winit event loop — running
    // `CliprsApp::drop` and therefore `cleanup()` so the recording pipeline, tray
    // and hotkeys are torn down cleanly — instead of aborting the process
    // instantly. This requires `panic = "unwind"` in the release profile (set in
    // the workspace Cargo.toml; previously `panic = "abort"` made this a no-op).
    let event_loop_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        eframe::run_native("cliprs", native_options, app_creator)
    }));

    let gpu = crate::gpu_diagnostics::snapshot();

    match event_loop_result {
        Ok(Ok(())) => {
            // Clean exit: user quit, or the GPU device-loss mitigation in
            // `CliprsApp::logic` closed the window before egui-wgpu could panic.
            if gpu.device_lost {
                show_gpu_device_lost_dialog(&gpu, None);
            }
            Ok(())
        }
        Ok(Err(err)) => Err(ClipError::Config(format!(
            "failed to launch native cliprs GUI: {err}"
        ))),
        Err(panic_payload) => {
            // A panic unwound out of the winit event loop. `CliprsApp::drop` already
            // ran during the unwind, so the pipeline/tray/hotkeys were cleaned up
            // and the crash report was written by the panic hook.
            let message = crate::logging::panic_payload_message(panic_payload.as_ref());
            tracing::error!(
                panic = %message,
                gpu_device_lost = gpu.device_lost,
                "native GUI event loop panicked"
            );
            if gpu.device_lost {
                show_gpu_device_lost_dialog(&gpu, Some(&message));
                Ok(())
            } else {
                Err(ClipError::Config(format!(
                    "native GUI event loop panicked: {message}\n\nDiagnostic log:\n{}",
                    crate::logging::log_file_path().display()
                )))
            }
        }
    }
}

/// Show a native modal explaining that the GPU device was lost and cliprs closed
/// (or its GUI crashed) because of it, so the user knows to relaunch. Called after
/// the event loop has exited; `panic_message` is set when the exit was caused by a
/// caught panic rather than the clean device-loss shutdown path.
fn show_gpu_device_lost_dialog(
    gpu: &crate::gpu_diagnostics::GpuDiagnosticsSnapshot,
    panic_message: Option<&str>,
) {
    let mut message = String::from(
        "The GPU device was lost (driver reset/TDR or out of memory), so cliprs closed its \
         window to avoid the known egui-wgpu 0.38.1 device-loss crash (emilk/egui#8450, fix \
         PR #8452 not yet released).\n\n\
         The recording pipeline was stopped cleanly. Relaunch cliprs to continue recording.\n",
    );
    if let Some(detail) = &gpu.device_lost_detail {
        message.push_str(&format!("\nDevice loss: {detail}\n"));
    }
    if let Some(panic) = panic_message {
        message.push_str(&format!("\nPanic: {panic}\n"));
    }
    message.push_str(&format!(
        "\nDiagnostic log:\n{}",
        crate::logging::log_file_path().display()
    ));
    crate::logging::show_fatal_error_dialog("cliprs stopped: GPU device lost", &message);
}

/// Root native `eframe` application state for the `cliprs` desktop shell.
pub struct CliprsApp {
    config: AppConfig,
    shared_config: Arc<Mutex<AppConfig>>,
    config_path: PathBuf,
    active_tab: ActiveTab,
    pipeline: Arc<Mutex<Option<RecordingPipeline>>>,
    has_pipeline: bool,
    last_pipeline_stats: Option<PipelineStats>,
    user_paused: Arc<AtomicBool>,
    autodetector: Option<GameAutoDetector>,
    shared_autodetect_rx: Arc<Mutex<Option<Receiver<AutoDetectEvent>>>>,
    hotkeys: Option<HotkeyManager>,
    shared_hotkeys: SharedHotkeyMap,
    tray: Option<TrayDaemon>,
    last_tray_refresh: Instant,
    stop_bg: Arc<AtomicBool>,
    bg_cmd_tx: Sender<BgCommand>,
    bg_ui_rx: Receiver<BgUiEvent>,
    bg_worker: Option<JoinHandle<()>>,
    quick_compress: Option<QuickCompressJob>,
    nestrip_creds_path: PathBuf,
    nestrip_credentials: NestripCredentials,
    nestrip_status: NestripUiStatus,
    nestrip_session_gen: u64,
    shared_nestrip: Arc<Mutex<SharedNestripState>>,
    active_oauth: Option<OAuthFlowHandle>,
    active_nestrip_verify: Option<NestripVerifyJob>,
    active_upload: Option<ActiveUploadJob>,
    library: ClipLibrary,
    editor: ClipEditor,
    settings: SettingsView,
    toast: Option<Toast>,
    /// Pending ask-on-cap storage prompt `(usage_bytes, cap_bytes)` awaiting user choice.
    pending_storage_cap: Option<(u64, u64)>,
    hud_overlay: InAppOverlayState,
    #[cfg(target_os = "macos")]
    screen_access_missing: bool,
    capture_retry_in_progress: bool,
    /// Last encoder fallback reason already surfaced via toast (dedup across stats polls).
    encoder_fallback_toasted: Option<String>,
    pending_start_minimized: bool,
    force_quit: Arc<AtomicBool>,
    cleaned_up: bool,
    /// Set once the GPU device-loss mitigation has initiated a clean window close.
    gpu_loss_handled: bool,
}

impl CliprsApp {
    /// Construct the live `cliprs` desktop application shell for an `eframe` creation context.
    pub fn new(cc: &eframe::CreationContext<'_>, config: AppConfig, config_path: PathBuf) -> Self {
        apply_cliprs_theme(&cc.egui_ctx);
        egui_extras::install_image_loaders(&cc.egui_ctx);

        // Arm GPU device-loss diagnostics (wgpu uncaptured error handler +
        // device-lost callback) on the device eframe created. See the
        // `gpu_diagnostics` module docs for the egui-wgpu 0.38.1 crash this
        // mitigates (upstream emilk/egui#8450).
        if let Some(render_state) = &cc.wgpu_render_state {
            crate::gpu_diagnostics::install(
                &render_state.device,
                Some(&render_state.adapter),
                &cc.egui_ctx,
            );
        } else {
            tracing::warn!(
                "wgpu render state unavailable; GPU device-loss diagnostics not installed"
            );
        }

        let mut startup_toast: Option<Toast> = None;

        // 1. Start live RecordingPipeline (best-effort so headless/restricted hosts still open GUI).
        let pipeline = match RecordingPipeline::new(config.clone()) {
            Ok(p) if config.uses_portal() => Some(p),
            Ok(mut p) => match p.start() {
                Ok(()) => Some(p),
                Err(err) => {
                    tracing::warn!(error = %err, "recording pipeline failed to start in GUI");
                    startup_toast = Some(Toast {
                        kind: ToastKind::Error,
                        message: format!("Capture unavailable: {err}"),
                        created_at: Instant::now(),
                        duration: Duration::from_secs(6),
                    });
                    Some(p)
                }
            },
            Err(err) => {
                tracing::warn!(error = %err, "failed to construct recording pipeline in GUI");
                startup_toast = Some(Toast {
                    kind: ToastKind::Error,
                    message: format!("Pipeline init error: {err}"),
                    created_at: Instant::now(),
                    duration: Duration::from_secs(6),
                });
                None
            }
        };
        let has_pipeline = pipeline.is_some();
        let last_pipeline_stats = pipeline.as_ref().map(RecordingPipeline::stats);
        let is_recording = last_pipeline_stats
            .as_ref()
            .is_some_and(|s| s.is_running && s.capture_fallback_reason.is_none());

        // 2. Start GameAutoDetector when AutoGame mode is configured.
        let autodetector = spawn_autodetector_if_needed(&config);
        let shared_autodetect_rx = Arc::new(Mutex::new(
            autodetector.as_ref().map(|det| det.receiver().clone()),
        ));

        // 3. Register system-wide global hotkeys on the main thread (best-effort) and export a
        //    thread-safe shared ID -> action table for the background event dispatcher.
        let hotkeys = match HotkeyManager::new() {
            Ok(mut mgr) => {
                if let Err(err) = mgr.apply_config(&config.hotkeys) {
                    tracing::warn!(error = %err, "global hotkey registration failed; continuing without hotkeys");
                }
                Some(mgr)
            }
            Err(err) => {
                tracing::warn!(error = %err, "global hotkey subsystem unavailable in this environment");
                None
            }
        };
        let shared_hotkeys = hotkeys
            .as_ref()
            .map(HotkeyManager::shared_map)
            .unwrap_or_default();

        let save_hotkey_display = resolve_save_hotkey_display(&shared_hotkeys, &config);

        // 4. Initialize system tray icon on the main thread (best-effort).
        let initial_tray = TrayStatus {
            is_recording,
            waiting_for_game: last_pipeline_stats
                .as_ref()
                .is_some_and(|s| s.waiting_for_game),
            buffered_secs: 0.0,
            buffer_mb: 0.0,
            active_game: None,
            save_hotkey: save_hotkey_display,
        };
        let tray = match TrayDaemon::new(&initial_tray) {
            Ok(t) => Some(t),
            Err(err) => {
                tracing::info!(error = %err, "system tray unavailable; running GUI without tray icon");
                None
            }
        };
        let tray_rx = tray.as_ref().map(|t| t.receiver().clone());

        // 5. Initialize Clip Library and start immediate background scan.
        let mut library = ClipLibrary::new();
        library.request_scan(config.output_dir.clone(), cc.egui_ctx.clone());

        // 6. Load local nest.rip credentials without performing any network calls on startup.
        let nestrip_creds_path = credentials_path_for_config(&config_path);
        let nestrip_credentials = match NestripCredentials::load_or_default(&nestrip_creds_path) {
            Ok(creds) => creds,
            Err(err) => {
                tracing::warn!(
                    path = %nestrip_creds_path.display(),
                    error = %err,
                    "failed to load nestrip_credentials.json; starting disconnected"
                );
                NestripCredentials::default()
            }
        };
        let nestrip_status = NestripUiStatus {
            connected: nestrip_credentials.is_connected(config.nestrip.auth_mode),
            connecting: false,
            verifying: false,
            loading_folders: false,
            username: nestrip_credentials
                .user
                .as_ref()
                .map(|u| u.display_name().to_string()),
            stats: nestrip_credentials.stats.clone(),
            folders: Vec::new(),
            last_error: None,
        };

        let mut settings = SettingsView::new_deferred(&config);
        settings.sync_nestrip_credentials(&nestrip_credentials);

        // 7. Spawn the always-alive background event dispatcher thread (`cliprs-bg-dispatch`)
        //    running every 20ms completely independent of `eframe`/`egui` repaint throttling,
        //    window minimization, occlusion behind fullscreen games, or macOS App Nap.
        let shared_pipeline = Arc::new(Mutex::new(pipeline));
        let shared_config = Arc::new(Mutex::new(config.clone()));
        let user_paused = Arc::new(AtomicBool::new(config.uses_portal()));
        let force_quit = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::new(AtomicBool::new(false));
        let shared_nestrip = Arc::new(Mutex::new(SharedNestripState {
            creds_path: nestrip_creds_path.clone(),
            credentials: nestrip_credentials.clone(),
            session_gen: 0,
            upload_in_progress: false,
        }));

        let (bg_cmd_tx, bg_cmd_rx) = bounded::<BgCommand>(32);
        let (bg_ui_tx, bg_ui_rx) = bounded::<BgUiEvent>(256);

        let bg_ctx = BgDispatchContext {
            pipeline: Arc::clone(&shared_pipeline),
            config: Arc::clone(&shared_config),
            shared_hotkeys: shared_hotkeys.clone(),
            tray_rx,
            autodetect_rx: Arc::clone(&shared_autodetect_rx),
            nestrip: Arc::clone(&shared_nestrip),
            user_paused: Arc::clone(&user_paused),
            force_quit: Arc::clone(&force_quit),
            stop_flag: Arc::clone(&stop_bg),
            cmd_rx: bg_cmd_rx,
            test_hotkey_rx: None,
            ui_tx: bg_ui_tx,
            egui_ctx: cc.egui_ctx.clone(),
        };
        let bg_worker = spawn_bg_dispatcher(bg_ctx);

        Self {
            config,
            shared_config,
            config_path,
            active_tab: ActiveTab::Library,
            pipeline: shared_pipeline,
            has_pipeline,
            last_pipeline_stats,
            user_paused,
            autodetector,
            shared_autodetect_rx,
            hotkeys,
            shared_hotkeys,
            tray,
            last_tray_refresh: Instant::now(),
            stop_bg,
            bg_cmd_tx,
            bg_ui_rx,
            bg_worker,
            quick_compress: None,
            nestrip_creds_path,
            nestrip_credentials,
            nestrip_status,
            nestrip_session_gen: 0,
            shared_nestrip,
            active_oauth: None,
            active_nestrip_verify: None,
            active_upload: None,
            library,
            editor: ClipEditor::new(),
            settings,
            toast: startup_toast,
            pending_storage_cap: None,
            hud_overlay: InAppOverlayState::new(),
            #[cfg(target_os = "macos")]
            screen_access_missing: !cliprs_capture::has_screen_recording_permission(),
            capture_retry_in_progress: false,
            encoder_fallback_toasted: None,
            pending_start_minimized: false,
            force_quit,
            cleaned_up: false,
            gpu_loss_handled: false,
        }
    }

    /// Switch the active top-level view.
    pub fn set_active_tab(&mut self, tab: ActiveTab) {
        if self.active_tab == ActiveTab::Editor && tab != ActiveTab::Editor {
            self.editor.stop_playback();
            // Free the decoded preview audio (up to hundreds of MB for long multi-track
            // clips) when leaving the editor; it is re-decoded lazily on next playback.
            self.editor.release_decoded_audio();
        }
        self.active_tab = tab;
    }

    /// Inspect the background clip library manager.
    pub fn library(&self) -> &ClipLibrary {
        &self.library
    }

    /// Inspect the built-in clip preview/trim editor.
    pub fn editor(&self) -> &ClipEditor {
        &self.editor
    }

    /// Mutably access the built-in clip preview/trim editor.
    pub fn editor_mut(&mut self) -> &mut ClipEditor {
        &mut self.editor
    }

    /// Load `clip` into the editor and switch the active view to [`ActiveTab::Editor`].
    pub fn open_clip_in_editor(&mut self, clip: LibraryClip, ctx: &Context) {
        self.editor.open_clip(clip, ctx);
        self.active_tab = ActiveTab::Editor;
    }

    /// Display a settled live HUD overlay preview inside the application window (used for
    /// visual screenshot verification and inspecting notification styling).
    pub fn trigger_preview_overlay(&mut self, notification: OverlayNotification) {
        self.hud_overlay.show_settled(
            notification,
            self.config.overlay.position,
            self.config.overlay.duration_ms,
        );
    }

    /// Populate deterministic connected `nest.rip` account state for offline visual verification
    /// without hitting any live servers.
    #[doc(hidden)]
    pub fn set_demo_nestrip_connected(
        &mut self,
        username: &str,
        folders: Vec<NestripFolder>,
        stats: NestripFileStats,
    ) {
        self.nestrip_status = NestripUiStatus {
            connected: true,
            connecting: false,
            verifying: false,
            loading_folders: false,
            username: Some(username.to_string()),
            stats: Some(stats),
            folders,
            last_error: None,
        };
    }

    fn save_hotkey_display(&self) -> String {
        resolve_save_hotkey_display(&self.shared_hotkeys, &self.config)
    }

    fn sync_shared_config(&self) {
        *self.shared_config.lock() = self.config.clone();
    }

    fn sync_hotkey_recording_suspension(&mut self, is_recording: bool) {
        let Some(ref mut mgr) = self.hotkeys else {
            return;
        };
        if is_recording && !mgr.is_suspended() {
            mgr.suspend_all();
        } else if !is_recording && mgr.is_suspended() {
            if let Err(err) = mgr.resume_all() {
                tracing::warn!(
                    error = %err,
                    "failed to resume one or more global hotkeys after recording"
                );
            }
        }
    }

    fn apply_live_hotkeys(&mut self, new_hotkeys: HotkeyConfig, ctx: &Context) {
        let old_hotkeys = self.config.hotkeys.clone();

        if let Some(ref mut mgr) = self.hotkeys {
            if mgr.is_suspended() {
                let _ = mgr.resume_all();
            }
            if let Err(err) = mgr.apply_live_hotkeys(&old_hotkeys, &new_hotkeys) {
                self.settings.sync_hotkeys(&old_hotkeys);
                self.show_toast(ToastKind::Error, format!("Could not apply hotkey: {err}"));
                return;
            }
        }

        let mut updated = self.config.clone();
        updated.hotkeys = new_hotkeys.clone();
        if let Err(err) = updated.save(&self.config_path) {
            if let Some(ref mut mgr) = self.hotkeys {
                let _ = mgr.apply_config(&old_hotkeys);
            }
            self.settings.sync_hotkeys(&old_hotkeys);
            self.show_toast(
                ToastKind::Error,
                format!("Failed to save config.toml: {err}"),
            );
            return;
        }

        let toast_msg = format_hotkey_update_toast(&old_hotkeys, &new_hotkeys);
        self.config.hotkeys = new_hotkeys;
        self.sync_shared_config();
        self.settings.sync_hotkeys(&self.config.hotkeys);
        let save_hotkey = self.save_hotkey_display();
        if let Some(ref mut tray) = self.tray {
            let status = if let Some(ref stats) = self.last_pipeline_stats {
                TrayStatus {
                    is_recording: stats.is_running && stats.capture_fallback_reason.is_none(),
                    waiting_for_game: stats.waiting_for_game
                        && !self.user_paused.load(Ordering::Acquire),
                    buffered_secs: stats.buffer.buffered_duration_us as f64 / 1_000_000.0,
                    buffer_mb: stats.buffer.retained_bytes as f64 / (1024.0 * 1024.0),
                    active_game: stats.current_target_name.clone(),
                    save_hotkey,
                }
            } else {
                TrayStatus {
                    is_recording: false,
                    waiting_for_game: false,
                    buffered_secs: 0.0,
                    buffer_mb: 0.0,
                    active_game: None,
                    save_hotkey,
                }
            };
            tray.update_status(&status);
            self.last_tray_refresh = Instant::now();
        }
        self.show_toast(ToastKind::Success, toast_msg);
        ctx.request_repaint();
    }

    fn apply_general_preferences(&mut self, patch: GeneralPreferencesPatch) {
        let mut updated = self.config.clone();
        updated.start_minimized = patch.start_minimized;
        updated.close_to_tray = patch.close_to_tray;
        updated.play_save_chime = patch.play_save_chime;
        updated.copy_path_on_save = patch.copy_path_on_save;
        updated.overlay = patch.overlay;

        if let Err(err) = updated.save(&self.config_path) {
            self.show_toast(
                ToastKind::Error,
                format!("Failed to save preference to config.toml: {err}"),
            );
            return;
        }

        self.config.start_minimized = updated.start_minimized;
        self.config.close_to_tray = updated.close_to_tray;
        self.config.play_save_chime = updated.play_save_chime;
        self.config.copy_path_on_save = updated.copy_path_on_save;
        self.config.overlay = updated.overlay;
        self.sync_shared_config();
    }

    fn sync_shared_nestrip(&self) {
        let mut shared = self.shared_nestrip.lock();
        shared.credentials = self.nestrip_credentials.clone();
        shared.session_gen = self.nestrip_session_gen;
    }

    fn refresh_pipeline_stats_nonblocking(&mut self) {
        if let Some(guard) = self.pipeline.try_lock() {
            self.has_pipeline = guard.is_some();
            self.last_pipeline_stats = guard.as_ref().map(RecordingPipeline::stats);
        }
        // Surface encoder tier fallbacks (e.g. software AV1 because no hardware AV1
        // encoder exists) exactly once per distinct reason.
        let fallback = self
            .last_pipeline_stats
            .as_ref()
            .and_then(|s| s.encoder_fallback_reason.clone());
        if let Some(reason) = fallback {
            if self.encoder_fallback_toasted.as_deref() != Some(reason.as_str()) {
                self.encoder_fallback_toasted = Some(reason.clone());
                self.show_toast(ToastKind::Error, reason);
            }
        }
    }

    fn show_toast(&mut self, kind: ToastKind, message: impl Into<String>) {
        let duration = match kind {
            ToastKind::Error => Duration::from_secs(6),
            ToastKind::Success | ToastKind::Info => Duration::from_secs(4),
        };
        self.toast = Some(Toast {
            kind,
            message: message.into(),
            created_at: Instant::now(),
            duration,
        });
    }

    fn trigger_save_clip(&mut self) {
        if !self.has_pipeline {
            self.show_toast(ToastKind::Error, "Recording pipeline is not initialized");
            return;
        }
        if self.bg_cmd_tx.try_send(BgCommand::SaveClip).is_err() {
            self.show_toast(
                ToastKind::Error,
                "Background event dispatcher is busy or unavailable",
            );
        }
    }

    fn toggle_recording(&mut self) {
        if !self.has_pipeline {
            self.show_toast(ToastKind::Error, "Recording pipeline is unavailable");
            return;
        }
        if self.bg_cmd_tx.try_send(BgCommand::ToggleRecording).is_err() {
            self.show_toast(
                ToastKind::Error,
                "Background event dispatcher is busy or unavailable",
            );
        }
    }

    fn trigger_retry_capture(&mut self) {
        if self.capture_retry_in_progress {
            return;
        }
        #[cfg(target_os = "macos")]
        if self.config.capture.target != CaptureTarget::TestPattern {
            self.screen_access_missing = !cliprs_capture::has_screen_recording_permission();
            if self.screen_access_missing {
                self.show_toast(ToastKind::Error, "This copy still lacks access. Enable it in Screen Recording, then quit and reopen it.");
                return;
            }
            self.settings.refresh_hardware();
            if self
                .last_pipeline_stats
                .as_ref()
                .is_some_and(|s| s.waiting_for_game)
            {
                self.show_toast(
                    ToastKind::Success,
                    "Screen access granted. Waiting for a game.",
                );
                return;
            }
        }
        self.capture_retry_in_progress = true;
        if self.bg_cmd_tx.try_send(BgCommand::RetryCapture).is_err() {
            self.capture_retry_in_progress = false;
            self.show_toast(
                ToastKind::Error,
                "Background event dispatcher is busy or unavailable",
            );
        }
    }

    fn delete_clip(&mut self, path: &Path) {
        let thumb_path = self
            .library
            .find_by_path(path)
            .map(|c| c.thumbnail_path.clone());

        match std::fs::remove_file(path) {
            Ok(()) => {
                if let Some(thumb) = thumb_path {
                    let _ = std::fs::remove_file(thumb);
                }
                self.editor.close_if_path(path);
                self.library.remove_clip_by_path(path);
                self.show_toast(ToastKind::Success, "Clip deleted");
            }
            Err(err) => {
                self.show_toast(ToastKind::Error, format!("Could not delete clip: {err}"));
            }
        }
    }

    fn has_modal_open(&self) -> bool {
        self.library.has_modal_open() || self.editor.has_modal_open()
    }

    fn rename_clip_safely(&mut self, old_path: &Path, new_stem: &str, ctx: &Context) {
        // Release any active Windows MF / FFmpeg playback file handles before renaming on disk.
        if self.editor.current_clip_path() == Some(old_path) {
            self.editor.stop_playback();
        }

        match rename_clip_file_safely(old_path, new_stem) {
            Ok(new_path) => {
                if new_path == old_path {
                    return;
                }
                if let Some(updated_clip) = self.library.apply_renamed_clip(old_path, &new_path) {
                    self.editor
                        .update_open_clip_after_rename(old_path, updated_clip);
                } else {
                    self.library
                        .request_scan(self.config.output_dir.clone(), ctx.clone());
                }
                self.show_toast(ToastKind::Success, "Clip renamed");
            }
            Err(msg) => {
                self.show_toast(ToastKind::Error, msg);
            }
        }
    }

    fn handle_global_shortcuts(&mut self, ctx: &Context, was_recording_hotkey: bool) {
        if ctx.egui_wants_keyboard_input() || self.has_modal_open() || was_recording_hotkey {
            return;
        }

        let mut open_settings = false;
        let mut focus_search = false;
        let mut slash_pressed = false;
        let mut tab_1 = false;
        let mut tab_2 = false;
        let mut tab_3 = false;

        ctx.input_mut(|i| {
            for ev in &i.events {
                if let Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } = ev
                {
                    let cmd_only = modifiers.command && !modifiers.alt && !modifiers.shift;
                    let bare =
                        !modifiers.command && !modifiers.ctrl && !modifiers.alt && !modifiers.shift;
                    let no_mod_slash = !modifiers.command && !modifiers.ctrl && !modifiers.alt;

                    match key {
                        Key::Comma if cmd_only => open_settings = true,
                        Key::K if cmd_only => focus_search = true,
                        Key::Slash if no_mod_slash => {
                            slash_pressed = true;
                            focus_search = true;
                        }
                        Key::Num1 if bare => tab_1 = true,
                        Key::Num2 if bare => tab_2 = true,
                        Key::Num3 if bare => tab_3 = true,
                        _ => {}
                    }
                }
            }
            if slash_pressed {
                // Prevent the literal `/` character from being typed into the newly focused search bar.
                i.events
                    .retain(|ev| !matches!(ev, Event::Text(t) if t == "/"));
            }
        });

        if open_settings || tab_3 {
            self.set_active_tab(ActiveTab::Settings);
        } else if focus_search || tab_1 {
            self.set_active_tab(ActiveTab::Library);
            if focus_search {
                self.library.focus_search();
            }
        } else if tab_2 {
            self.set_active_tab(ActiveTab::Editor);
        }
    }

    fn start_quick_discord_compress(&mut self, clip: LibraryClip, ctx: &Context) {
        if self.quick_compress.is_some() {
            self.show_toast(
                ToastKind::Info,
                "A compression job is already running in the background",
            );
            return;
        }
        let input = clip.metadata.path.clone();
        let output = unique_derived_clip_path(&input, "discord");
        let options = CompressOptions::discord();

        let progress_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let worker_progress = Arc::clone(&progress_bits);
        let (tx, rx) = bounded::<Result<CompressReport>>(1);
        let worker_ctx = ctx.clone();

        let _ = thread::Builder::new()
            .name("cliprs-quick-compress".to_string())
            .spawn(move || {
                let res = compress_for_target(&input, &output, &options, |p| {
                    worker_progress.store(p.clamp(0.0, 1.0).to_bits(), Ordering::Release);
                    worker_ctx.request_repaint();
                });
                let _ = tx.send(res);
                worker_ctx.request_repaint();
            });

        self.quick_compress = Some(QuickCompressJob {
            source_path: clip.metadata.path,
            progress_bits,
            rx,
        });
        self.show_toast(
            ToastKind::Info,
            format!(
                "Compressing '{}' for Discord (9.5 MB)…",
                clip.metadata.filename
            ),
        );
    }

    fn apply_new_config(&mut self, new_config: AppConfig, ctx: &Context) {
        let old_config = self.config.clone();

        // 1. Validate & save TOML to disk.
        if let Err(err) = new_config.save(&self.config_path) {
            self.show_toast(
                ToastKind::Error,
                format!("Failed to save config.toml: {err}"),
            );
            return;
        }

        let mut apply_errors: Vec<String> = Vec::new();

        // 2. Apply Windows autostart registry setting when changed.
        if new_config.start_with_windows != old_config.start_with_windows {
            if let Err(err) = set_start_with_windows(new_config.start_with_windows) {
                apply_errors.push(format!("autostart update failed: {err}"));
            }
        }

        // 3. Re-register global hotkeys if changed (automatically syncs SharedHotkeyMap for
        //    the always-alive background event dispatcher thread).
        if new_config.hotkeys != old_config.hotkeys {
            if let Some(ref mut mgr) = self.hotkeys {
                if let Err(err) = mgr.apply_config(&new_config.hotkeys) {
                    apply_errors.push(format!("hotkey update failed: {err}"));
                }
            }
        }

        let restart = needs_pipeline_restart(&old_config, &new_config);
        if restart {
            *self.shared_autodetect_rx.lock() = None;
            if let Some(mut det) = self.autodetector.take() {
                det.stop();
            }
            let old_pipeline = self.pipeline.lock().take();
            if let Some(mut p) = old_pipeline {
                let _ = p.stop();
            }
            match RecordingPipeline::new(new_config.clone()) {
                Ok(mut fresh) => {
                    if new_config.uses_portal() {
                        self.user_paused.store(true, Ordering::Release);
                    } else if !self.user_paused.load(Ordering::Acquire) {
                        if let Err(err) = fresh.start() {
                            apply_errors.push(format!("pipeline restart failed: {err}"));
                        }
                    }
                    self.last_pipeline_stats = Some(fresh.stats());
                    self.has_pipeline = true;

                    *self.pipeline.lock() = Some(fresh);
                }
                Err(err) => {
                    self.has_pipeline = false;
                    self.last_pipeline_stats = None;
                    apply_errors.push(format!("pipeline init failed: {err}"));
                }
            }
        }

        let dir_changed = new_config.output_dir != old_config.output_dir;
        self.config = new_config;
        self.sync_shared_config();
        if restart {
            self.autodetector = spawn_autodetector_if_needed(&self.config);
            *self.shared_autodetect_rx.lock() =
                self.autodetector.as_ref().map(|d| d.receiver().clone());
        }
        self.settings.reset_from(&self.config);
        self.nestrip_status.connected = self
            .nestrip_credentials
            .is_connected(self.config.nestrip.auth_mode);

        if dir_changed {
            self.library
                .request_scan(self.config.output_dir.clone(), ctx.clone());
        }

        if apply_errors.is_empty() {
            self.show_toast(ToastKind::Success, "Settings saved and applied");
        } else {
            self.show_toast(
                ToastKind::Error,
                format!("Settings saved, but {}", apply_errors.join("; ")),
            );
        }
    }

    fn save_nestrip_secrets(
        &mut self,
        client_secret: String,
        api_key: String,
        quiet_on_success: bool,
    ) -> bool {
        self.nestrip_credentials.client_secret = client_secret;
        self.nestrip_credentials.api_key = api_key;
        match self.nestrip_credentials.save(&self.nestrip_creds_path) {
            Ok(()) => {
                self.nestrip_session_gen = self.nestrip_session_gen.wrapping_add(1);
                self.sync_shared_nestrip();
                self.settings
                    .sync_nestrip_credentials(&self.nestrip_credentials);
                self.nestrip_status.connected = self
                    .nestrip_credentials
                    .is_connected(self.config.nestrip.auth_mode);
                if !quiet_on_success {
                    self.show_toast(ToastKind::Success, "Saved nest.rip credentials");
                }
                true
            }
            Err(err) => {
                self.show_toast(
                    ToastKind::Error,
                    format!("Failed to save nestrip_credentials.json: {err}"),
                );
                false
            }
        }
    }

    fn start_nestrip_oauth(
        &mut self,
        mut nestrip_cfg: NestripConfig,
        client_secret: String,
        ctx: &Context,
    ) {
        if let Some(prev) = self.active_oauth.take() {
            prev.cancel();
        }
        nestrip_cfg.auth_mode = NestripAuthMode::OAuth;
        self.config.nestrip = nestrip_cfg.clone();
        if let Err(err) = self.config.save(&self.config_path) {
            self.nestrip_status.last_error = Some(err.to_string());
            self.show_toast(
                ToastKind::Error,
                format!("Failed to save config.toml: {err}"),
            );
            return;
        }
        self.nestrip_credentials.client_secret = client_secret.clone();
        if let Err(err) = self.nestrip_credentials.save(&self.nestrip_creds_path) {
            self.nestrip_status.last_error = Some(err.to_string());
            self.show_toast(
                ToastKind::Error,
                format!("Failed to save nestrip_credentials.json: {err}"),
            );
            return;
        }
        self.nestrip_session_gen = self.nestrip_session_gen.wrapping_add(1);
        self.sync_shared_config();
        self.sync_shared_nestrip();
        self.settings.sync_nestrip_config(&self.config.nestrip);
        self.settings
            .sync_nestrip_credentials(&self.nestrip_credentials);

        match start_oauth_flow(nestrip_cfg, client_secret, self.nestrip_creds_path.clone()) {
            Ok(handle) => {
                self.active_oauth = Some(handle);
                self.nestrip_status.connecting = true;
                self.nestrip_status.last_error = None;
                self.show_toast(ToastKind::Info, "Opening nest.rip sign-in in your browser…");
                ctx.request_repaint_after(JOB_PROGRESS_REPAINT_INTERVAL);
            }
            Err(err) => {
                self.nestrip_status.connecting = false;
                self.nestrip_status.last_error = Some(err.to_string());
                self.show_toast(
                    ToastKind::Error,
                    format!("Could not start nest.rip sign-in: {err}"),
                );
            }
        }
    }

    fn cancel_nestrip_oauth(&mut self) {
        if let Some(handle) = self.active_oauth.take() {
            handle.cancel();
        }
        self.nestrip_status.connecting = false;
        self.show_toast(ToastKind::Info, "nest.rip sign-in cancelled");
    }

    fn start_nestrip_verify_api_key(
        &mut self,
        mut nestrip_cfg: NestripConfig,
        api_key: String,
        ctx: &Context,
    ) {
        if let Some(handle) = self.active_oauth.take() {
            handle.cancel();
        }
        self.nestrip_status.connecting = false;
        nestrip_cfg.auth_mode = NestripAuthMode::ApiKey;
        self.config.nestrip = nestrip_cfg;
        if let Err(err) = self.config.save(&self.config_path) {
            self.nestrip_status.last_error = Some(err.to_string());
            self.show_toast(
                ToastKind::Error,
                format!("Failed to save config.toml: {err}"),
            );
            return;
        }
        self.nestrip_credentials.api_key = api_key;
        if let Err(err) = self.nestrip_credentials.save(&self.nestrip_creds_path) {
            self.nestrip_status.last_error = Some(err.to_string());
            self.show_toast(
                ToastKind::Error,
                format!("Failed to save nestrip_credentials.json: {err}"),
            );
            return;
        }
        self.nestrip_session_gen = self.nestrip_session_gen.wrapping_add(1);
        self.active_nestrip_verify = None;
        self.sync_shared_config();
        self.sync_shared_nestrip();
        self.settings.sync_nestrip_config(&self.config.nestrip);
        self.settings
            .sync_nestrip_credentials(&self.nestrip_credentials);
        self.spawn_nestrip_verify(true, ctx);
    }

    fn spawn_nestrip_verify(&mut self, is_initial_verify: bool, ctx: &Context) {
        if self.active_nestrip_verify.is_some() {
            return;
        }
        self.nestrip_status.verifying = is_initial_verify;
        self.nestrip_status.loading_folders = true;
        self.nestrip_status.last_error = None;

        let nestrip_cfg = self.config.nestrip.clone();
        let creds = self.nestrip_credentials.clone();
        let creds_path = self.nestrip_creds_path.clone();
        let worker_ctx = ctx.clone();
        let (tx, rx) = bounded::<Result<(NestripCredentials, NestripAccountSummary)>>(1);

        let _ = thread::Builder::new()
            .name("cliprs-nestrip-verify".to_string())
            .spawn(move || {
                let mut client = NestripClient::new(nestrip_cfg, creds, Some(creds_path));
                let outcome = client
                    .verify_connection()
                    .map(|summary| (client.into_credentials(), summary));
                let _ = tx.send(outcome);
                worker_ctx.request_repaint();
            });

        self.active_nestrip_verify = Some(NestripVerifyJob {
            session_gen: self.nestrip_session_gen,
            is_initial_verify,
            rx,
        });
        ctx.request_repaint_after(JOB_PROGRESS_REPAINT_INTERVAL);
    }

    fn disconnect_nestrip(&mut self) {
        if let Some(handle) = self.active_oauth.take() {
            handle.cancel();
        }
        self.active_nestrip_verify = None;
        self.nestrip_credentials.clear_tokens();
        self.nestrip_credentials.api_key.clear();
        if let Err(err) = self.nestrip_credentials.save(&self.nestrip_creds_path) {
            tracing::warn!(
                path = %self.nestrip_creds_path.display(),
                error = %err,
                "failed to persist cleared nest.rip credentials"
            );
            self.show_toast(
                ToastKind::Error,
                format!("Failed to clear nestrip_credentials.json: {err}"),
            );
            return;
        }
        self.nestrip_session_gen = self.nestrip_session_gen.wrapping_add(1);
        self.sync_shared_nestrip();
        self.settings
            .sync_nestrip_credentials(&self.nestrip_credentials);
        self.nestrip_status = NestripUiStatus::default();
        self.show_toast(ToastKind::Info, "Disconnected from nest.rip");
    }

    fn start_nestrip_upload(&mut self, path: PathBuf, ctx: &Context, auto_triggered: bool) {
        if !self
            .nestrip_credentials
            .is_connected(self.config.nestrip.auth_mode)
        {
            if !auto_triggered {
                self.set_active_tab(ActiveTab::Settings);
                self.settings.open_sharing();
                self.show_toast(
                    ToastKind::Info,
                    "Connect nest.rip in Settings to upload clips",
                );
            }
            return;
        }

        let already_uploading =
            self.active_upload.is_some() || self.shared_nestrip.lock().upload_in_progress;
        if already_uploading {
            if !auto_triggered {
                self.show_toast(ToastKind::Info, "A nest.rip upload is already in progress");
            } else {
                tracing::info!(
                    path = %path.display(),
                    "skipping auto-upload while another nest.rip upload is active"
                );
            }
            return;
        }
        self.shared_nestrip.lock().upload_in_progress = true;

        let nestrip_cfg = self.config.nestrip.clone();
        let creds = self.nestrip_credentials.clone();
        let creds_path = self.nestrip_creds_path.clone();
        let folder_id = nestrip_cfg.folder_id.clone();

        let progress_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let worker_progress = Arc::clone(&progress_bits);
        let (tx, rx) = bounded::<Result<(NestripUploadResponse, NestripCredentials)>>(1);
        let worker_ctx = ctx.clone();
        let worker_path = path.clone();

        let _ = thread::Builder::new()
            .name("cliprs-nestrip-upload".to_string())
            .spawn(move || {
                let mut client = NestripClient::new(nestrip_cfg, creds, Some(creds_path));
                let res = client
                    .upload_file(&worker_path, folder_id.as_deref(), |p| {
                        worker_progress.store(p.clamp(0.0, 1.0).to_bits(), Ordering::Release);
                        worker_ctx.request_repaint();
                    })
                    .map(|resp| (resp, client.into_credentials()));
                let _ = tx.send(res);
                worker_ctx.request_repaint();
            });

        if !auto_triggered {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "clip".to_string());
            self.show_toast(ToastKind::Info, format!("Uploading '{name}' to nest.rip…"));
        }

        self.active_upload = Some(ActiveUploadJob {
            session_gen: self.nestrip_session_gen,
            clip_path: path,
            progress_bits,
            rx: Some(rx),
        });
        ctx.request_repaint_after(JOB_PROGRESS_REPAINT_INTERVAL);
    }

    fn poll_background_events(&mut self, ctx: &Context) {
        let mut force_tray_refresh = false;

        // 0. Non-blocking pipeline stats snapshot for header, banner, and tray tooltip.
        self.refresh_pipeline_stats_nonblocking();

        // 1. Drain events emitted by the always-alive `cliprs-bg-dispatch` thread.
        while let Ok(ev) = self.bg_ui_rx.try_recv() {
            match ev {
                BgUiEvent::ClipSaved(report) => {
                    if self.config.overlay.enabled {
                        if self
                            .toast
                            .as_ref()
                            .is_some_and(|t| t.message == "Saving replay clip…")
                        {
                            self.toast = None;
                        }
                    } else {
                        let name = report
                            .output_path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| report.output_path.display().to_string());
                        self.show_toast(
                            ToastKind::Success,
                            format!(
                                "Saved '{name}' ({}) in {} ms",
                                format_bytes(report.mux_stats.bytes_written),
                                report.elapsed.as_millis()
                            ),
                        );
                    }
                    self.library
                        .request_scan(self.config.output_dir.clone(), ctx.clone());
                    force_tray_refresh = true;
                }
                BgUiEvent::ShowWindow => {}
                BgUiEvent::OpenLibrary => self.set_active_tab(ActiveTab::Library),
                BgUiEvent::Quit => {
                    self.force_quit.store(true, Ordering::SeqCst);
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                BgUiEvent::Toast(kind, msg) => {
                    self.show_toast(kind, msg);
                }
                BgUiEvent::ShowInAppOverlay(notif) => {
                    self.hud_overlay.show(notif, &self.config.overlay);
                }
                BgUiEvent::MicMuteToggled(muted) => {
                    self.config.audio.microphone.muted = muted;
                    self.settings.sync_mic_muted(muted);
                }
                BgUiEvent::CaptureRetryFinished => {
                    self.capture_retry_in_progress = false;

                    self.refresh_pipeline_stats_nonblocking();
                    force_tray_refresh = true;
                }
                BgUiEvent::StorageCapReached {
                    usage_bytes,
                    cap_bytes,
                } => {
                    self.pending_storage_cap = Some((usage_bytes, cap_bytes));
                    // Make sure the window is visible so the prompt can be answered.
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                }
                BgUiEvent::AutoUploadStarted {
                    clip_path,
                    progress_bits,
                    session_gen,
                } => {
                    self.active_upload = Some(ActiveUploadJob {
                        session_gen,
                        clip_path,
                        progress_bits,
                        rx: None,
                    });
                }
                BgUiEvent::AutoUploadFinished {
                    clip_label,
                    session_gen,
                    share_url,
                    copied_url,
                    updated_creds,
                    error,
                } => {
                    if self
                        .active_upload
                        .as_ref()
                        .is_some_and(|j| j.rx.is_none() && j.session_gen == session_gen)
                    {
                        self.active_upload = None;
                    }
                    if session_gen == self.nestrip_session_gen {
                        if let Some(creds) = updated_creds {
                            self.nestrip_credentials = creds;
                            self.settings
                                .sync_nestrip_credentials(&self.nestrip_credentials);
                        }
                    }
                    if let Some(err) = error {
                        self.show_toast(ToastKind::Error, format!("nest.rip upload failed: {err}"));
                    } else {
                        let toast_msg = if copied_url && !share_url.is_empty() {
                            format!("Uploaded to nest.rip (link copied): {share_url}")
                        } else if !share_url.is_empty() {
                            format!("Uploaded to nest.rip: {share_url}")
                        } else {
                            format!("Uploaded '{clip_label}' to nest.rip")
                        };
                        self.show_toast(ToastKind::Success, toast_msg);
                    }
                }
                BgUiEvent::RefreshTray => {
                    force_tray_refresh = true;
                }
            }
        }

        // 2. Completed quick-compress job triggered from a Library card.
        if let Some(ref job) = self.quick_compress {
            match job.rx.try_recv() {
                Ok(Ok(report)) => {
                    let name = report
                        .output_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| report.output_path.display().to_string());
                    self.show_toast(
                        ToastKind::Success,
                        format!(
                            "Discord clip '{name}' ready ({}) in {:.1}s",
                            format_bytes(report.output_size_bytes),
                            report.elapsed.as_secs_f64()
                        ),
                    );
                    self.quick_compress = None;
                    self.library
                        .request_scan(self.config.output_dir.clone(), ctx.clone());
                }
                Ok(Err(err)) => {
                    self.show_toast(
                        ToastKind::Error,
                        format!("Discord compression failed: {err}"),
                    );
                    self.quick_compress = None;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.quick_compress = None;
                }
            }
        }

        // 2b. Completed browser OAuth 2.0 loopback sign-in for nest.rip.
        if let Some(ref handle) = self.active_oauth {
            if let Some(outcome) = handle.try_recv() {
                self.active_oauth = None;
                self.nestrip_status.connecting = false;
                match outcome {
                    Ok(result) => {
                        self.nestrip_session_gen = self.nestrip_session_gen.wrapping_add(1);
                        self.nestrip_credentials = result.credentials;
                        self.sync_shared_nestrip();
                        self.settings
                            .sync_nestrip_credentials(&self.nestrip_credentials);
                        let username = result
                            .summary
                            .user
                            .as_ref()
                            .map(|u| u.display_name().to_string());
                        self.nestrip_status = NestripUiStatus {
                            connected: true,
                            connecting: false,
                            verifying: false,
                            loading_folders: false,
                            username: username.clone(),
                            stats: result.summary.stats,
                            folders: result.summary.folders,
                            last_error: None,
                        };
                        let msg = match username {
                            Some(name) => format!("Connected to nest.rip as @{name}"),
                            None => "Connected to nest.rip".to_string(),
                        };
                        self.show_toast(ToastKind::Success, msg);
                    }
                    Err(err) => {
                        self.nestrip_status.last_error = Some(err.to_string());
                        self.show_toast(
                            ToastKind::Error,
                            format!("nest.rip sign-in failed: {err}"),
                        );
                    }
                }
            }
        }

        // 2c. Completed background nest.rip account verification / folder refresh.
        if let Some(ref job) = self.active_nestrip_verify {
            match job.rx.try_recv() {
                Ok(Ok((updated_creds, summary))) => {
                    let was_initial = job.is_initial_verify;
                    let job_session_gen = job.session_gen;
                    self.active_nestrip_verify = None;
                    if reconcile_worker_credentials(
                        &mut self.nestrip_credentials,
                        self.nestrip_session_gen,
                        job_session_gen,
                        Some(updated_creds),
                        &self.nestrip_creds_path,
                    ) {
                        self.sync_shared_nestrip();
                        self.settings
                            .sync_nestrip_credentials(&self.nestrip_credentials);
                        let username = summary.user.as_ref().map(|u| u.display_name().to_string());
                        self.nestrip_status = NestripUiStatus {
                            connected: self
                                .nestrip_credentials
                                .is_connected(self.config.nestrip.auth_mode),
                            connecting: false,
                            verifying: false,
                            loading_folders: false,
                            username: username.clone(),
                            stats: summary.stats,
                            folders: summary.folders,
                            last_error: None,
                        };
                        let msg = if was_initial {
                            match username {
                                Some(name) => format!("Connected to nest.rip as @{name}"),
                                None => "Verified nest.rip API key".to_string(),
                            }
                        } else {
                            "Refreshed nest.rip account and folders".to_string()
                        };
                        self.show_toast(ToastKind::Success, msg);
                    }
                }
                Ok(Err(err)) => {
                    let job_session_gen = job.session_gen;
                    self.active_nestrip_verify = None;
                    self.nestrip_status.verifying = false;
                    self.nestrip_status.loading_folders = false;
                    if reconcile_worker_credentials(
                        &mut self.nestrip_credentials,
                        self.nestrip_session_gen,
                        job_session_gen,
                        None,
                        &self.nestrip_creds_path,
                    ) {
                        self.nestrip_status.last_error = Some(err.to_string());
                        self.show_toast(
                            ToastKind::Error,
                            format!("nest.rip verification failed: {err}"),
                        );
                    }
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.active_nestrip_verify = None;
                    self.nestrip_status.verifying = false;
                    self.nestrip_status.loading_folders = false;
                }
            }
        }

        // 2d. Completed GUI-initiated nest.rip clip upload.
        let manual_upload_outcome = self.active_upload.as_ref().and_then(|job| {
            job.rx
                .as_ref()
                .map(|rx| (job.clip_path.clone(), job.session_gen, rx.try_recv()))
        });
        if let Some((clip_path, job_session_gen, recv_res)) = manual_upload_outcome {
            match recv_res {
                Ok(Ok((resp, updated_creds))) => {
                    let clip_label = clip_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "clip.mp4".to_string());
                    self.active_upload = None;
                    self.shared_nestrip.lock().upload_in_progress = false;
                    if reconcile_worker_credentials(
                        &mut self.nestrip_credentials,
                        self.nestrip_session_gen,
                        job_session_gen,
                        Some(updated_creds),
                        &self.nestrip_creds_path,
                    ) {
                        self.sync_shared_nestrip();
                        self.settings
                            .sync_nestrip_credentials(&self.nestrip_credentials);
                    }

                    let share_url = resp.best_share_url().to_string();
                    let copied_url =
                        if self.config.nestrip.copy_url_on_upload && !share_url.is_empty() {
                            match copy_text_to_clipboard(&share_url) {
                                Ok(()) => true,
                                Err(err) => {
                                    tracing::warn!(
                                        error = %err,
                                        "uploaded clip, but failed to copy share URL to clipboard"
                                    );
                                    false
                                }
                            }
                        } else {
                            false
                        };

                    if self.config.overlay.enabled {
                        let notif = OverlayNotification::clip_uploaded(&clip_label, copied_url);
                        show_desktop_overlay(notif.clone(), &self.config.overlay);
                        self.hud_overlay.show(notif, &self.config.overlay);
                    }

                    let toast_msg = if copied_url && !share_url.is_empty() {
                        format!("Uploaded to nest.rip (link copied): {share_url}")
                    } else if !share_url.is_empty() {
                        format!("Uploaded to nest.rip: {share_url}")
                    } else {
                        format!("Uploaded '{clip_label}' to nest.rip")
                    };
                    self.show_toast(ToastKind::Success, toast_msg);
                }
                Ok(Err(err)) => {
                    self.active_upload = None;
                    self.shared_nestrip.lock().upload_in_progress = false;
                    let _ = reconcile_worker_credentials(
                        &mut self.nestrip_credentials,
                        self.nestrip_session_gen,
                        job_session_gen,
                        None,
                        &self.nestrip_creds_path,
                    );
                    self.show_toast(ToastKind::Error, format!("nest.rip upload failed: {err}"));
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.active_upload = None;
                    self.shared_nestrip.lock().upload_in_progress = false;
                }
            }
        }

        // 3. Intercept window close when `close_to_tray` is active so replay buffering stays live
        //    on the always-alive background thread while the window is hidden.
        if ctx.input(|i| i.viewport().close_requested())
            && self.config.close_to_tray
            && !self.force_quit.load(Ordering::Acquire)
            && self.tray.is_some()
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            components::cancel_hotkey_recording(ctx);
            self.sync_hotkey_recording_suspension(false);
            self.editor.stop_playback();
        }

        if self.pending_start_minimized {
            self.pending_start_minimized = false;
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }

        // 4. Poll Library scanner/thumbnails & Editor decoder/exports.
        self.library.poll_background(ctx);
        let editor_events = self.editor.poll_background(ctx);
        self.handle_editor_events(editor_events, ctx);

        // 5. Refresh system tray tooltip roughly once per second (or on immediate state change).
        if force_tray_refresh || self.last_tray_refresh.elapsed() >= Duration::from_secs(1) {
            #[cfg(target_os = "macos")]
            if self.screen_access_missing || force_tray_refresh {
                let was_missing = self.screen_access_missing;
                self.screen_access_missing = !cliprs_capture::has_screen_recording_permission();
                if was_missing && !self.screen_access_missing {
                    self.settings.refresh_hardware();
                    if self
                        .last_pipeline_stats
                        .as_ref()
                        .is_some_and(|s| s.capture_fallback_reason.is_some())
                    {
                        self.trigger_retry_capture();
                    }
                }
            }
            if let Some(ref mut tray) = self.tray {
                let save_hotkey = resolve_save_hotkey_display(&self.shared_hotkeys, &self.config);
                let status = if let Some(ref stats) = self.last_pipeline_stats {
                    TrayStatus {
                        is_recording: stats.is_running && stats.capture_fallback_reason.is_none(),
                        waiting_for_game: stats.waiting_for_game
                            && !self.user_paused.load(Ordering::Acquire),
                        buffered_secs: stats.buffer.buffered_duration_us as f64 / 1_000_000.0,
                        buffer_mb: stats.buffer.retained_bytes as f64 / (1024.0 * 1024.0),
                        active_game: stats.current_target_name.clone(),
                        save_hotkey,
                    }
                } else {
                    TrayStatus {
                        is_recording: false,
                        waiting_for_game: false,
                        buffered_secs: 0.0,
                        buffer_mb: 0.0,
                        active_game: None,
                        save_hotkey,
                    }
                };
                tray.update_status(&status);
            }
            self.last_tray_refresh = Instant::now();
        }

        // 6. Expire finished toast banners.
        if let Some(ref toast) = self.toast {
            if toast.created_at.elapsed() >= toast.duration {
                self.toast = None;
            }
        }

        // 7. Adaptive low-CPU repaint cadence.
        let repaint_after = if self.hud_overlay.is_active() {
            Duration::from_millis(16)
        } else if self.active_tab == ActiveTab::Editor && self.editor.is_playing() {
            PLAYBACK_REPAINT_INTERVAL
        } else if self.editor.has_active_job()
            || self.quick_compress.is_some()
            || self.active_oauth.is_some()
            || self.active_nestrip_verify.is_some()
            || self.active_upload.is_some()
            || self.capture_retry_in_progress
        {
            JOB_PROGRESS_REPAINT_INTERVAL
        } else {
            IDLE_REPAINT_INTERVAL
        };
        ctx.request_repaint_after(repaint_after);
    }

    fn handle_editor_events(&mut self, events: Vec<EditorEvent>, ctx: &Context) {
        for ev in events {
            match ev {
                EditorEvent::ToastInfo(msg) => self.show_toast(ToastKind::Info, msg),
                EditorEvent::ToastSuccess(msg) => self.show_toast(ToastKind::Success, msg),
                EditorEvent::ToastError(msg) => self.show_toast(ToastKind::Error, msg),
                EditorEvent::ClipExported(_) => {
                    self.library
                        .request_scan(self.config.output_dir.clone(), ctx.clone());
                }
                EditorEvent::UploadToNestrip(path) => {
                    self.start_nestrip_upload(path, ctx, false);
                }
                EditorEvent::RenameClip { old_path, new_stem } => {
                    self.rename_clip_safely(&old_path, &new_stem, ctx);
                }
                EditorEvent::GoToLibrary => {
                    self.active_tab = ActiveTab::Library;
                }
                EditorEvent::OpenLatestClip => {
                    if let Some(latest) = self.library.latest_clip().cloned() {
                        self.editor.open_clip(latest, ctx);
                        self.active_tab = ActiveTab::Editor;
                    }
                }
            }
        }
    }

    fn render_header(&mut self, ui: &mut Ui) {
        let stats = self.last_pipeline_stats.as_ref();
        let paused = self.user_paused.load(Ordering::Acquire);
        let source = resolve_source_label(
            stats.and_then(|s| s.current_target_name.as_deref()),
            &self.config.capture.target,
            self.has_pipeline,
        );
        let (audio, _) = resolve_audio_status_label(stats, &self.config.audio, self.has_pipeline);
        let memory = stats.map_or(0, |s| s.buffer.retained_bytes);
        let details = format!(
            "{source}  ·  {audio}\n{}\nBuffer memory: {} / {} MB",
            format_audio_status_tooltip(stats, &self.config.audio),
            format_bytes(memory as u64),
            self.config.buffer.max_memory_mb
        );
        let fallback = stats.is_some_and(|s| s.capture_fallback_reason.is_some());
        let choosing_source = self.config.uses_portal()
            && stats.is_some_and(|s| s.is_running && s.captured_frames == 0);
        let header = header::Header {
            choosing_source,
            tab: self.active_tab,
            hotkey: &self.save_hotkey_display(),
            available: self.has_pipeline && !fallback,
            live: stats.is_some_and(|s| s.is_running) && !paused && !fallback && !choosing_source,
            paused,
            waiting: stats.is_some_and(|s| s.waiting_for_game),
            can_save: memory > 0,
            seconds: stats.filter(|_| !fallback).map_or(0, |s| {
                (s.buffer.buffered_duration_us / 1_000_000)
                    .min(u64::from(self.config.buffer.duration_secs))
            }),
            details: &details,
        };
        match header.show(ui) {
            Some(header::Action::Switch(tab)) => self.set_active_tab(tab),
            Some(header::Action::Save) => self.trigger_save_clip(),
            Some(header::Action::Toggle) => self.toggle_recording(),
            None => {}
        }
    }

    /// Render the ask-on-cap storage prompt modal and apply the user's choice.
    fn render_storage_cap_prompt(&mut self, ctx: &Context) {
        let Some((usage_bytes, cap_bytes)) = self.pending_storage_cap else {
            return;
        };
        let Some(choice) = components::storage_cap_modal(ctx, usage_bytes, cap_bytes) else {
            return;
        };
        self.pending_storage_cap = None;

        match choice {
            components::StorageCapChoice::Cancel => {}
            components::StorageCapChoice::OverrideSession => {
                {
                    let guard = self.pipeline.lock();
                    if let Some(p) = guard.as_ref() {
                        p.grant_storage_override();
                    }
                }
                self.show_toast(
                    ToastKind::Info,
                    "Storage limit overridden for this session".to_string(),
                );
                // Retry the save that was blocked by the cap.
                let _ = self.bg_cmd_tx.try_send(BgCommand::SaveClip);
            }
            components::StorageCapChoice::DiscardOldest => {
                let deleted = {
                    let guard = self.pipeline.lock();
                    guard
                        .as_ref()
                        .map(|p| {
                            let incoming = p.estimated_save_bytes(None);
                            p.discard_oldest_for_storage_cap(incoming)
                        })
                        .unwrap_or_default()
                };
                if deleted.is_empty() {
                    self.show_toast(
                        ToastKind::Error,
                        "No clips could be discarded to free space".to_string(),
                    );
                    return;
                }
                self.show_toast(
                    ToastKind::Success,
                    format!("Discarded {} oldest clip(s) to free space", deleted.len()),
                );
                // Library contents changed on disk; rescan so deleted cards disappear.
                self.library
                    .request_scan(self.config.output_dir.clone(), ctx.clone());
                // Retry the save that was blocked by the cap.
                let _ = self.bg_cmd_tx.try_send(BgCommand::SaveClip);
            }
        }
    }

    fn render_toast_overlay(&mut self, ctx: &Context) {
        let Some(ref toast) = self.toast else {
            return;
        };
        let (icon, icon_color, border_color) = match toast.kind {
            ToastKind::Success => (Icon::Check, STATUS_LIVE, STATUS_LIVE_BORDER),
            ToastKind::Info => (Icon::Sparkles, ACCENT, ACCENT_BORDER),
            ToastKind::Error => (Icon::AlertCircle, DESTRUCTIVE, DESTRUCTIVE_BORDER),
        };
        let message = toast.message.clone();
        let mut dismiss = false;

        let bottom_offset =
            if self.hud_overlay.active_position() == Some(OverlayPosition::BottomRight) {
                -98.0
            } else {
                -20.0
            };

        Area::new(Id::unique("cliprs_toast_banner"))
            .order(Order::Foreground)
            .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-20.0, bottom_offset))
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0, border_color))
                    .corner_radius(CORNER_PANEL)
                    .inner_margin(Margin::symmetric(12, 8))
                    .shadow(Shadow::NONE)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = SPACE_2;
                            let (ic_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                            paint_icon(ui.painter(), ic_rect, icon, icon_color, 1.75);

                            ui.label(
                                RichText::new(&message)
                                    .font(font_medium(12.5))
                                    .color(TEXT_PRIMARY),
                            );

                            if icon_button(ui, Icon::Close, "Dismiss", false, false).clicked() {
                                dismiss = true;
                            }
                        });
                    });
            });

        if dismiss {
            self.toast = None;
        }
    }

    fn render_capture_fallback_banner(&mut self, ui: &mut Ui) -> bool {
        #[cfg(target_os = "linux")]
        if self.config.uses_portal() {
            let stats = self.last_pipeline_stats.as_ref();
            let active = stats.is_some_and(|s| s.is_running);
            let pending = stats.is_some_and(|s| s.is_running && s.captured_frames == 0);
            let window = self.config.games_only();
            let label = if active {
                "Stop sharing"
            } else if window {
                "Choose game window"
            } else {
                "Choose screen or window"
            };
            let hint = if pending {
                "Choose a source in the system dialog.".to_string()
            } else if active {
                "Sharing continues when you switch apps. Audio uses your configured tracks."
                    .to_string()
            } else if let Some(err) = stats.and_then(|s| s.last_error.as_deref()) {
                let short: String = err
                    .lines()
                    .next()
                    .unwrap_or(err)
                    .chars()
                    .take(120)
                    .collect();
                format!(
                    "Sharing ended ({short}). If window sharing is unavailable, select Clip everything."
                )
            } else {
                "Wayland requires manual selection. Sharing continues until stopped.".to_string()
            };
            ui.horizontal(|ui| {
                if secondary_button(ui, Some(Icon::Monitor), label).clicked() {
                    self.toggle_recording();
                }
                ui.label(hint);
            });
            return true;
        }
        let reason = self
            .last_pipeline_stats
            .as_ref()
            .and_then(|s| s.capture_fallback_reason.clone());
        #[cfg(target_os = "macos")]
        let reason = reason.or_else(|| {
            (self.screen_access_missing && self.config.capture.target != CaptureTarget::TestPattern)
                .then(|| cliprs_capture::MACOS_SCREEN_RECORDING_PERMISSION_REASON.to_string())
        });
        let Some(reason) = reason else {
            return false;
        };

        match render_capture_fallback_banner_ui(ui, &reason, self.capture_retry_in_progress) {
            CaptureBannerAction::None => {}
            #[cfg(target_os = "macos")]
            CaptureBannerAction::RequestScreenRecording => {
                if cliprs_capture::request_screen_recording_permission() {
                    self.trigger_retry_capture();
                    return true;
                }
                match crate::platform::open_screen_recording_settings() {
                    Ok(()) => self.show_toast(
                        ToastKind::Info,
                        "Enable Cliprs, then quit and reopen it if macOS asks.",
                    ),
                    Err(err) => self.show_toast(
                        ToastKind::Error,
                        format!("Could not open Screen Recording settings: {err}"),
                    ),
                }
            }
            CaptureBannerAction::RetryCapture => {
                self.trigger_retry_capture();
            }
        }
        true
    }

    /// GPU device-loss mitigation (see the [`crate::gpu_diagnostics`] module docs):
    /// when the wgpu device-lost callback fires, close the window cleanly before
    /// egui-wgpu 0.38.1 panics on the dead device in `Renderer::update_buffers`.
    ///
    /// Runs from [`eframe::App::logic`], which eframe calls every frame *before*
    /// painting — and even while the window is hidden/occluded, where the
    /// logic-only pass performs no paint at all (the common "crash on idle"
    /// scenario for a tray recorder; in that case the clean close wins the race
    /// and no panic ever occurs). When the window is visible the current frame
    /// still paints after `logic` returns; if the device is already dead that
    /// paint panics, but `catch_unwind` in [`run_gui`] catches it after the
    /// unwind has run `Drop`/`cleanup`.
    ///
    /// `force_quit` is set so the `close_to_tray` interception in
    /// [`Self::poll_background_events`] does not cancel the close.
    fn handle_gpu_device_loss(&mut self, ctx: &Context) {
        if self.gpu_loss_handled || !crate::gpu_diagnostics::is_device_lost() {
            return;
        }
        self.gpu_loss_handled = true;

        let snapshot = crate::gpu_diagnostics::snapshot();
        tracing::error!(
            detail = %snapshot.device_lost_detail.as_deref().unwrap_or("<unknown>"),
            "GPU device lost; closing the window cleanly before egui-wgpu panics on the dead device"
        );
        self.show_toast(
            ToastKind::Error,
            "GPU device lost (driver reset or out of memory) — closing cliprs safely. \
             Relaunch to continue recording.",
        );
        self.force_quit.store(true, Ordering::SeqCst);
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn cleanup(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;

        self.stop_bg.store(true, Ordering::SeqCst);
        self.editor.stop_playback();
        if let Some(handle) = self.bg_worker.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.active_oauth.take() {
            handle.cancel();
        }
        *self.shared_autodetect_rx.lock() = None;
        if let Some(mut det) = self.autodetector.take() {
            det.stop();
        }
        if let Some(mut mgr) = self.hotkeys.take() {
            mgr.unregister_all();
        }
        self.tray.take();
        let taken_pipeline = self.pipeline.lock().take();
        if let Some(mut pipeline) = taken_pipeline {
            let _ = pipeline.stop();
        }
    }
}

impl Drop for CliprsApp {
    fn drop(&mut self) {
        self.cleanup();
    }
}

impl eframe::App for CliprsApp {
    fn logic(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.handle_gpu_device_loss(ctx);
        self.poll_background_events(ctx);
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.active_tab != ActiveTab::Settings {
            components::cancel_hotkey_recording(&ctx);
        }
        let was_recording_hotkey = components::is_recording_hotkey(&ctx);
        self.sync_hotkey_recording_suspension(was_recording_hotkey);
        self.handle_global_shortcuts(&ctx, was_recording_hotkey);

        self.render_header(ui);
        if self.active_tab != ActiveTab::Settings {
            components::cancel_hotkey_recording(&ctx);
            self.sync_hotkey_recording_suspension(false);
        }

        let central_frame = Frame::NONE
            .fill(BG_CANVAS)
            .inner_margin(Margin::ZERO)
            .shadow(Shadow::NONE);

        let mut banner_visible = false;
        egui::CentralPanel::default()
            .frame(central_frame)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                banner_visible = self.render_capture_fallback_banner(ui);
                match self.active_tab {
                    ActiveTab::Library => {
                        let save_hotkey = self.save_hotkey_display();
                        let compressing_info = self.quick_compress.as_ref().map(|j| {
                            let prog = f32::from_bits(j.progress_bits.load(Ordering::Acquire))
                                .clamp(0.0, 1.0);
                            (j.source_path.as_path(), prog)
                        });
                        let uploading_info = self.active_upload.as_ref().map(|j| {
                            let prog = f32::from_bits(j.progress_bits.load(Ordering::Acquire))
                                .clamp(0.0, 1.0);
                            (j.clip_path.as_path(), prog)
                        });
                        if let Some(action) = self.library.show(
                            ui,
                            &save_hotkey,
                            &self.config.output_dir,
                            ActiveClipJobs {
                                compressing: compressing_info,
                                uploading: uploading_info,
                            },
                        ) {
                            match action {
                                LibraryAction::OpenInEditor(clip) => {
                                    self.editor.open_clip(*clip, &ctx);
                                    self.active_tab = ActiveTab::Editor;
                                }
                                LibraryAction::CopyToClipboard(path) => {
                                    match copy_file_to_clipboard(&path) {
                                        Ok(()) => self.show_toast(
                                            ToastKind::Success,
                                            "Copied clip file to clipboard",
                                        ),
                                        Err(err) => self.show_toast(
                                            ToastKind::Error,
                                            format!("Clipboard copy failed: {err}"),
                                        ),
                                    }
                                }
                                LibraryAction::UploadToNestrip(clip) => {
                                    self.start_nestrip_upload(clip.metadata.path, &ctx, false);
                                }
                                LibraryAction::OpenFolder(path) => {
                                    if let Err(err) = open_folder_selecting(&path) {
                                        self.show_toast(
                                            ToastKind::Error,
                                            format!("Failed to open folder: {err}"),
                                        );
                                    }
                                }
                                LibraryAction::QuickCompressDiscord(clip) => {
                                    self.start_quick_discord_compress(*clip, &ctx);
                                }
                                LibraryAction::RenameClip { old_path, new_stem } => {
                                    self.rename_clip_safely(&old_path, &new_stem, &ctx);
                                }
                                LibraryAction::DeleteClip(path) => {
                                    self.delete_clip(&path);
                                }
                                LibraryAction::OpenClipsFolder => {
                                    let _ = std::fs::create_dir_all(&self.config.output_dir);
                                    if let Err(err) = open_folder_selecting(&self.config.output_dir)
                                    {
                                        self.show_toast(
                                            ToastKind::Error,
                                            format!("Failed to open clips folder: {err}"),
                                        );
                                    }
                                }
                                LibraryAction::Refresh => {
                                    self.library
                                        .request_scan(self.config.output_dir.clone(), ctx.clone());
                                }
                            }
                        }
                    }
                    ActiveTab::Editor => {
                        let has_clips = !self.library.clips().is_empty();
                        let upload_progress = self.active_upload.as_ref().and_then(|job| {
                            self.editor
                                .current_clip_path()
                                .filter(|p| *p == job.clip_path.as_path())
                                .map(|_| {
                                    f32::from_bits(job.progress_bits.load(Ordering::Acquire))
                                        .clamp(0.0, 1.0)
                                })
                        });
                        let events = self.editor.show(ui, has_clips, upload_progress);
                        self.handle_editor_events(events, &ctx);
                    }
                    ActiveTab::Settings => {
                        let actions = self.settings.show(
                            ui,
                            &self.config,
                            &self.config_path,
                            &self.nestrip_status,
                        );
                        let now_recording_hotkey = components::is_recording_hotkey(&ctx);
                        self.sync_hotkey_recording_suspension(now_recording_hotkey);

                        let has_apply_config = actions
                            .iter()
                            .any(|a| matches!(a, SettingsAction::ApplyConfig(_)));
                        let mut secrets_save_failed = false;
                        for action in actions {
                            match action {
                                SettingsAction::ApplyConfig(new_cfg) => {
                                    if !secrets_save_failed {
                                        self.apply_new_config(*new_cfg, &ctx);
                                    }
                                }
                                SettingsAction::ApplyHotkeys(new_hotkeys) => {
                                    self.apply_live_hotkeys(new_hotkeys, &ctx);
                                }
                                SettingsAction::ApplyGeneralPreferences(patch) => {
                                    self.apply_general_preferences(patch);
                                }
                                SettingsAction::SaveNestripSecrets {
                                    client_secret,
                                    api_key,
                                } => {
                                    if !self.save_nestrip_secrets(
                                        client_secret,
                                        api_key,
                                        has_apply_config,
                                    ) {
                                        secrets_save_failed = true;
                                    }
                                }
                                SettingsAction::NestripConnectOAuth {
                                    config,
                                    client_secret,
                                } => {
                                    self.start_nestrip_oauth(config, client_secret, &ctx);
                                }
                                SettingsAction::NestripCancelOAuth => {
                                    self.cancel_nestrip_oauth();
                                }
                                SettingsAction::NestripVerifyApiKey { config, api_key } => {
                                    self.start_nestrip_verify_api_key(config, api_key, &ctx);
                                }
                                SettingsAction::NestripRefreshAccount => {
                                    self.spawn_nestrip_verify(false, &ctx);
                                }
                                SettingsAction::NestripDisconnect => {
                                    self.disconnect_nestrip();
                                }
                                SettingsAction::AutostartUpdated(enabled) => {
                                    self.config.start_with_windows = enabled;
                                    self.sync_shared_config();
                                    let _ = self.config.save(&self.config_path);
                                    let msg = if enabled {
                                        "Enabled Start with Windows autostart"
                                    } else {
                                        "Disabled Start with Windows autostart"
                                    };
                                    self.show_toast(ToastKind::Success, msg);
                                }
                                SettingsAction::PreviewOverlay(position) => {
                                    let save_hotkey = self.save_hotkey_display();
                                    let notif =
                                        OverlayNotification::sample_clip_saved(&save_hotkey);
                                    #[cfg(any(target_os = "windows", target_os = "macos"))]
                                    {
                                        let mut preview_cfg = self.config.overlay.clone();
                                        preview_cfg.enabled = true;
                                        preview_cfg.position = position;
                                        show_desktop_overlay(notif.clone(), &preview_cfg);
                                    }
                                    self.hud_overlay.show_at(
                                        notif,
                                        position,
                                        self.config.overlay.duration_ms,
                                    );
                                }
                                SettingsAction::ToastSuccess(msg) => {
                                    self.show_toast(ToastKind::Success, msg);
                                }
                                SettingsAction::ToastError(msg) => {
                                    self.show_toast(ToastKind::Error, msg);
                                }
                            }
                        }
                    }
                }
            });

        self.render_toast_overlay(&ctx);
        self.render_storage_cap_prompt(&ctx);
        let screen = ctx.content_rect();
        let top_chrome = header::HEIGHT + if banner_visible { 104.0 } else { 56.0 };
        let hud_bounds = Rect::from_min_max(
            Pos2::new(
                screen.left(),
                (screen.top() + top_chrome).min(screen.bottom() - 100.0),
            ),
            screen.max,
        );
        paint_in_app_overlay_in_rect(
            &ctx,
            &mut self.hud_overlay,
            hud_bounds,
            OVERLAY_MARGIN_PX,
            12.0,
            OVERLAY_MARGIN_PX,
        );
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        BG_CANVAS.to_normalized_gamma_f32()
    }

    fn on_exit(&mut self) {
        self.cleanup();
    }
}

fn format_hotkey_update_toast(old: &HotkeyConfig, new: &HotkeyConfig) -> String {
    let entries = [
        ("Save clip", old.save_clip.trim(), new.save_clip.trim()),
        (
            "Toggle recording",
            old.toggle_recording.trim(),
            new.toggle_recording.trim(),
        ),
        (
            "Toggle mic mute",
            old.toggle_mic_mute.trim(),
            new.toggle_mic_mute.trim(),
        ),
        (
            "Open library",
            old.open_library.trim(),
            new.open_library.trim(),
        ),
    ];

    let changed: Vec<(&str, &str)> = entries
        .into_iter()
        .filter(|(_, prev, next)| !prev.eq_ignore_ascii_case(next))
        .map(|(label, _, next)| (label, next))
        .collect();

    if changed.len() == 1 {
        let (label, next) = changed[0];
        if next.is_empty() {
            format!("Hotkey cleared: {label}")
        } else {
            format!("Hotkey updated: {label} -> {next}")
        }
    } else {
        let save = if new.save_clip.trim().is_empty() {
            DEFAULT_SAVE_CLIP_HOTKEY
        } else {
            new.save_clip.trim()
        };
        format!("Hotkeys updated: Save clip -> {save}")
    }
}

fn resolve_source_label(
    active_target_name: Option<&str>,
    configured_target: &CaptureTarget,
    has_pipeline: bool,
) -> String {
    if !has_pipeline {
        return "Capture offline".to_string();
    }
    if let Some(name) = active_target_name.filter(|s| !s.trim().is_empty()) {
        let trimmed = name.trim();
        let lower = trimmed.to_ascii_lowercase();

        // Friendly display labels for raw AVFoundation / Windows DXGI monitor identifiers.
        if let Some(rest) = lower.strip_prefix("capture screen") {
            let idx_str = rest.trim();
            if let Ok(idx) = idx_str.parse::<u32>() {
                return format!("Display {}", idx + 1);
            }
            if idx_str.is_empty() {
                return "Display 1".to_string();
            }
        }
        if let Some(rest) = lower.strip_prefix(r"\\.\display") {
            if let Ok(num) = rest.trim().parse::<u32>() {
                return format!("Display {num}");
            }
        }
        if lower == "primary monitor" || lower == "primarymonitor" || lower == "primary display" {
            return "Display 1".to_string();
        }
        if lower == "testpattern" || lower == "test-pattern" || lower == "test pattern" {
            return if *configured_target == CaptureTarget::TestPattern {
                "Test pattern".to_string()
            } else {
                "Preview fallback".to_string()
            };
        }
        return trimmed.to_string();
    }
    match configured_target {
        CaptureTarget::AutoGame => "Auto-detect game".to_string(),
        CaptureTarget::PrimaryMonitor => "Display 1".to_string(),
        CaptureTarget::MonitorIndex(idx) => format!("Display {}", idx + 1),
        CaptureTarget::WindowHwnd(_) => "Active game window".to_string(),
        CaptureTarget::TestPattern => "Test pattern".to_string(),
    }
}

fn resolve_audio_status_label(
    stats: Option<&PipelineStats>,
    audio_cfg: &AudioConfig,
    has_pipeline: bool,
) -> (String, bool) {
    if !has_pipeline {
        return ("Audio: offline".to_string(), false);
    }

    let configured_tracks = [
        (AudioTrackKind::GameSystem, &audio_cfg.game_system),
        (AudioTrackKind::Microphone, &audio_cfg.microphone),
        (AudioTrackKind::VoiceChat, &audio_cfg.voice_chat),
    ];
    let enabled_count = configured_tracks.iter().filter(|(_, t)| t.enabled).count();
    let unmuted_count = configured_tracks
        .iter()
        .filter(|(_, t)| t.enabled && !t.muted)
        .count();

    if enabled_count == 0 {
        return ("Audio: off".to_string(), false);
    }
    if unmuted_count == 0 {
        return ("Audio: muted".to_string(), false);
    }

    if let Some(s) = stats {
        if s.is_running {
            if s.active_audio_tracks.is_empty() {
                return ("Audio: unavailable".to_string(), false);
            }
            let live_unmuted = s
                .active_audio_tracks
                .iter()
                .filter(|kind| match kind {
                    AudioTrackKind::GameSystem => !audio_cfg.game_system.muted,
                    AudioTrackKind::Microphone => !audio_cfg.microphone.muted,
                    AudioTrackKind::VoiceChat => !audio_cfg.voice_chat.muted,
                })
                .count();
            if live_unmuted == 0 {
                return ("Audio: muted".to_string(), false);
            }
            let word = if live_unmuted == 1 { "track" } else { "tracks" };
            return (format!("Audio: {live_unmuted} {word}"), true);
        }
    }

    let word = if unmuted_count == 1 {
        "track"
    } else {
        "tracks"
    };
    (format!("Audio: {unmuted_count} {word}"), false)
}

fn format_audio_status_tooltip(stats: Option<&PipelineStats>, audio_cfg: &AudioConfig) -> String {
    let track_state = |kind: AudioTrackKind, cfg: &cliprs_common::AudioTrackSettings| -> String {
        let name = match kind {
            AudioTrackKind::GameSystem => "System",
            AudioTrackKind::Microphone => "Mic",
            AudioTrackKind::VoiceChat => "Voice",
        };
        if !cfg.enabled {
            format!("{name}: Off")
        } else if cfg.muted {
            format!("{name}: Muted")
        } else if let Some(s) = stats.filter(|st| st.is_running) {
            if s.active_audio_tracks.contains(&kind) {
                format!("{name}: Live")
            } else {
                format!("{name}: Unavailable")
            }
        } else {
            format!("{name}: Ready")
        }
    };

    [
        track_state(AudioTrackKind::GameSystem, &audio_cfg.game_system),
        track_state(AudioTrackKind::Microphone, &audio_cfg.microphone),
        track_state(AudioTrackKind::VoiceChat, &audio_cfg.voice_chat),
    ]
    .join(" · ")
}

fn spawn_autodetector_if_needed(config: &AppConfig) -> Option<GameAutoDetector> {
    if !config.needs_game_detector() {
        return None;
    }
    match GameAutoDetector::start(
        config.capture.game_process_allowlist.clone(),
        DEFAULT_AUTODETECT_INTERVAL,
        DEFAULT_STOP_HYSTERESIS_POLLS,
    ) {
        Ok(det) => Some(det),
        Err(err) => {
            tracing::warn!(error = %err, "game auto-detector failed to start in GUI");
            None
        }
    }
}

fn resolve_save_hotkey_display(shared_hotkeys: &SharedHotkeyMap, config: &AppConfig) -> String {
    shared_hotkeys
        .binding_for(HotkeyAction::SaveClip)
        .unwrap_or_else(|| {
            if config.hotkeys.save_clip.trim().is_empty() {
                DEFAULT_SAVE_CLIP_HOTKEY.to_string()
            } else {
                config.hotkeys.save_clip.clone()
            }
        })
}

fn render_capture_fallback_banner_ui(
    ui: &mut Ui,
    reason: &str,
    retry_in_progress: bool,
) -> CaptureBannerAction {
    let mut action = CaptureBannerAction::None;
    let full_w = ui.available_width().max(320.0);

    let frame = Frame::NONE
        .fill(STATUS_WARNING_SOFT)
        .inner_margin(Margin::symmetric(SPACE_4 as i8, SPACE_2 as i8))
        .shadow(Shadow::NONE);

    let resp = frame.show(ui, |ui| {
        ui.set_width((full_w - SPACE_4 * 2.0).max(200.0));
        ui.horizontal(|ui| {
            ui.set_min_height(32.0);
            ui.spacing_mut().item_spacing.x = SPACE_2;

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = SPACE_2;

                let retry_label = if retry_in_progress {
                    "Retrying…"
                } else {
                    "Retry capture"
                };
                let retry_resp = ui
                    .add_enabled_ui(!retry_in_progress, |ui| {
                        secondary_button(ui, Some(Icon::Refresh), retry_label)
                    })
                    .inner
                    .on_hover_text("Restart capture pipeline to pick up newly granted permissions");
                if !retry_in_progress && retry_resp.clicked() {
                    action = CaptureBannerAction::RetryCapture;
                }

                #[cfg(target_os = "macos")]
                if reason == cliprs_capture::MACOS_SCREEN_RECORDING_PERMISSION_REASON
                    && !retry_in_progress
                    && secondary_button(ui, Some(Icon::Monitor), "Allow screen recording")
                        .on_hover_text("Request access from macOS or open Privacy & Security")
                        .clicked()
                {
                    action = CaptureBannerAction::RequestScreenRecording;
                }

                let left_rect = ui.available_rect_before_wrap();
                ui.scope_builder(
                    UiBuilder::new()
                        .max_rect(left_rect)
                        .layout(Layout::left_to_right(Align::Center)),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        icon_widget(ui, Icon::AlertCircle, 15.0, STATUS_WARNING);
                        ui.add(
                            egui::Label::new(
                                RichText::new(reason)
                                    .font(font_medium(12.0))
                                    .color(TEXT_PRIMARY),
                            )
                            .truncate(),
                        )
                        .on_hover_text(reason);
                    },
                );
            });
        });
    });

    let r = resp.response.rect;
    ui.painter().hline(
        r.left()..=r.right(),
        r.bottom() - 0.5,
        Stroke::new(1.0, STATUS_WARNING_BORDER),
    );

    action
}

// ============================================================================
// Always-Alive Background Event Dispatcher (`cliprs-bg-dispatch`)
// ============================================================================

fn spawn_bg_dispatcher(ctx: BgDispatchContext) -> Option<JoinHandle<()>> {
    match thread::Builder::new()
        .name("cliprs-bg-dispatch".to_string())
        .spawn(move || run_bg_dispatch_loop(ctx))
    {
        Ok(handle) => Some(handle),
        Err(err) => {
            tracing::error!(
                error = %err,
                "failed to spawn cliprs-bg-dispatch background event thread"
            );
            None
        }
    }
}

fn run_bg_dispatch_loop(ctx: BgDispatchContext) {
    tracing::info!("cliprs-bg-dispatch background event thread started");
    let mut debouncer = HotkeyDebouncer::default();
    let mut pending_saves: Vec<PendingSave> = Vec::new();
    let mut last_recovery_attempt: Option<Instant> = None;

    while !ctx.stop_flag.load(Ordering::Acquire) {
        // 1. Poll active PendingSave exports first so finished MP4s chime & notify immediately.
        poll_bg_pending_saves(&ctx, &mut pending_saves);

        // 2. Poll global hotkeys (with debouncing) completely independent of egui repaints.
        while let Some(action) = ctx.shared_hotkeys.poll_action(&mut debouncer) {
            tracing::info!(action = ?action, "global hotkey triggered");
            handle_bg_hotkey_action(&ctx, action, &mut pending_saves, &mut last_recovery_attempt);
        }
        if let Some(ref test_rx) = ctx.test_hotkey_rx {
            while let Ok(action) = test_rx.try_recv() {
                if debouncer.should_fire(action, Instant::now()) {
                    tracing::info!(action = ?action, "global hotkey triggered");
                    handle_bg_hotkey_action(
                        &ctx,
                        action,
                        &mut pending_saves,
                        &mut last_recovery_attempt,
                    );
                }
            }
        }

        // 3. Poll system tray commands even when the GUI window is hidden or occluded.
        if let Some(ref tray_rx) = ctx.tray_rx {
            while let Ok(cmd) = tray_rx.try_recv() {
                handle_bg_tray_command(&ctx, cmd, &mut pending_saves, &mut last_recovery_attempt);
            }
        }

        // 4. Poll queued GUI-originated commands.
        while let Ok(cmd) = ctx.cmd_rx.try_recv() {
            handle_bg_command(&ctx, cmd, &mut pending_saves, &mut last_recovery_attempt);
        }

        // 5. Poll GameAutoDetector transitions so active game tags update while playing fullscreen.
        if let Some(rx) = ctx.autodetect_rx.lock().as_ref() {
            if let Some(event) = rx.try_iter().last() {
                handle_bg_autodetect_event(&ctx, event, &mut last_recovery_attempt);
            }
        }

        // 6. Auto-recover if capture stopped unexpectedly while user did not pause.
        maybe_bg_recover_pipeline(&ctx, &mut last_recovery_attempt);

        // Wait up to 20ms while waking immediately for GUI commands.
        match ctx.cmd_rx.recv_timeout(BG_DISPATCH_INTERVAL) {
            Ok(cmd) => {
                if !ctx.stop_flag.load(Ordering::Acquire) {
                    handle_bg_command(&ctx, cmd, &mut pending_saves, &mut last_recovery_attempt);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    // Drain any in-flight clip saves briefly on clean shutdown so no MP4 is truncated.
    for save in pending_saves {
        if let Ok(Ok(report)) = save.rx.recv_timeout(Duration::from_secs(3)) {
            tracing::info!(
                path = %report.output_path.display(),
                "finished pending clip export during shutdown"
            );
        }
    }
    tracing::info!("cliprs-bg-dispatch background event thread stopped");
}

fn handle_bg_command(
    ctx: &BgDispatchContext,
    cmd: BgCommand,
    pending_saves: &mut Vec<PendingSave>,
    last_recovery_attempt: &mut Option<Instant>,
) {
    match cmd {
        BgCommand::SaveClip => dispatch_bg_save_clip(ctx, pending_saves),
        BgCommand::ToggleRecording => dispatch_bg_toggle_recording(ctx, last_recovery_attempt),
        BgCommand::RetryCapture => dispatch_bg_retry_capture(ctx, last_recovery_attempt),
    }
}

fn handle_bg_hotkey_action(
    ctx: &BgDispatchContext,
    action: HotkeyAction,
    pending_saves: &mut Vec<PendingSave>,
    last_recovery_attempt: &mut Option<Instant>,
) {
    match action {
        HotkeyAction::SaveClip => dispatch_bg_save_clip(ctx, pending_saves),
        HotkeyAction::ToggleRecording => dispatch_bg_toggle_recording(ctx, last_recovery_attempt),
        HotkeyAction::ToggleMicMute => dispatch_bg_toggle_mic_mute(ctx),
        HotkeyAction::OpenLibrary => {
            ctx.egui_ctx
                .send_viewport_cmd(ViewportCommand::Visible(true));
            ctx.egui_ctx
                .send_viewport_cmd(ViewportCommand::Minimized(false));
            ctx.egui_ctx.send_viewport_cmd(ViewportCommand::Focus);
            let _ = ctx.ui_tx.try_send(BgUiEvent::OpenLibrary);
            ctx.egui_ctx.request_repaint();
        }
    }
}

fn handle_bg_tray_command(
    ctx: &BgDispatchContext,
    cmd: TrayCommand,
    pending_saves: &mut Vec<PendingSave>,
    last_recovery_attempt: &mut Option<Instant>,
) {
    match cmd {
        TrayCommand::SaveClip => dispatch_bg_save_clip(ctx, pending_saves),
        TrayCommand::ToggleRecording => dispatch_bg_toggle_recording(ctx, last_recovery_attempt),
        TrayCommand::OpenApp => {
            tracing::info!("Open Cliprs requested from system tray");
            ctx.egui_ctx
                .send_viewport_cmd(ViewportCommand::Visible(true));
            ctx.egui_ctx
                .send_viewport_cmd(ViewportCommand::Minimized(false));
            ctx.egui_ctx.send_viewport_cmd(ViewportCommand::Focus);
            let _ = ctx.ui_tx.try_send(BgUiEvent::ShowWindow);
            ctx.egui_ctx.request_repaint();
        }
        TrayCommand::OpenClipsFolder => {
            let output_dir = ctx.config.lock().output_dir.clone();
            let _ = std::fs::create_dir_all(&output_dir);
            if let Err(err) = open_folder_selecting(&output_dir) {
                tracing::warn!(error = %err, "failed to open clips folder from tray");
                let _ = ctx.ui_tx.try_send(BgUiEvent::Toast(
                    ToastKind::Error,
                    format!("Failed to open clips folder: {err}"),
                ));
                ctx.egui_ctx.request_repaint();
            }
        }
        TrayCommand::Quit => {
            tracing::info!("quit requested from system tray");
            ctx.force_quit.store(true, Ordering::SeqCst);
            let _ = ctx.ui_tx.try_send(BgUiEvent::Quit);
            ctx.egui_ctx.send_viewport_cmd(ViewportCommand::Close);
            ctx.egui_ctx.request_repaint();
        }
    }
}

fn dispatch_bg_save_clip(ctx: &BgDispatchContext, pending_saves: &mut Vec<PendingSave>) {
    let save_result = {
        let guard = ctx.pipeline.lock();
        guard
            .as_ref()
            .map(|pipeline| pipeline.save_clip_to_output_dir(None))
    };

    match save_result {
        None => {
            let _ = ctx.ui_tx.try_send(BgUiEvent::Toast(
                ToastKind::Error,
                "Recording pipeline is not initialized".to_string(),
            ));
            ctx.egui_ctx.request_repaint();
        }
        Some(Ok((path, rx))) => {
            tracing::info!(path = %path.display(), "triggered async replay clip save");
            pending_saves.push(PendingSave { rx });
            let _ = ctx.ui_tx.try_send(BgUiEvent::Toast(
                ToastKind::Info,
                "Saving replay clip…".to_string(),
            ));
            ctx.egui_ctx.request_repaint();
        }
        Some(Err(err)) => {
            let err_text = err.to_string();
            tracing::warn!(error = %err_text, "could not save replay clip");
            // Under the ask-on-cap policy, surface the interactive storage prompt instead of
            // a plain error toast so the user can discard oldest / override / cancel.
            if let cliprs_common::ClipError::StorageCapReached {
                usage_bytes,
                cap_bytes,
            } = err
            {
                let policy = ctx.config.lock().storage.on_cap;
                if policy == cliprs_common::StorageCapPolicy::Ask {
                    let _ = ctx.ui_tx.try_send(BgUiEvent::StorageCapReached {
                        usage_bytes,
                        cap_bytes,
                    });
                    ctx.egui_ctx.request_repaint();
                    return;
                }
            }
            let overlay_cfg = ctx.config.lock().overlay.clone();
            if overlay_cfg.enabled {
                let notif = OverlayNotification::error(err_text);
                show_desktop_overlay(notif.clone(), &overlay_cfg);
                let _ = ctx.ui_tx.try_send(BgUiEvent::ShowInAppOverlay(notif));
            } else {
                let _ = ctx.ui_tx.try_send(BgUiEvent::Toast(
                    ToastKind::Error,
                    format!("Could not save clip: {err_text}"),
                ));
            }
            ctx.egui_ctx.request_repaint();
        }
    }
}

fn poll_bg_pending_saves(ctx: &BgDispatchContext, pending_saves: &mut Vec<PendingSave>) {
    let mut completed: Vec<Result<ExportReport>> = Vec::new();
    pending_saves.retain(|save| match save.rx.try_recv() {
        Ok(res) => {
            completed.push(res);
            false
        }
        Err(crossbeam_channel::TryRecvError::Empty) => true,
        Err(crossbeam_channel::TryRecvError::Disconnected) => false,
    });

    for result in completed {
        let cfg = ctx.config.lock().clone();
        match result {
            Ok(report) => {
                tracing::info!(
                    path = %report.output_path.display(),
                    bytes = report.mux_stats.bytes_written,
                    elapsed_ms = report.elapsed.as_millis() as u64,
                    game_tag = ?report.metadata.game_tag,
                    "replay clip saved"
                );
                // 1. Immediately play save confirmation chime even when GUI is hidden/occluded.
                if cfg.play_save_chime {
                    play_save_chime();
                }
                // 2. Immediately fire desktop HUD / Notification Center banner.
                if cfg.overlay.enabled {
                    let save_hotkey = resolve_save_hotkey_display(&ctx.shared_hotkeys, &cfg);
                    let notif = OverlayNotification::clip_saved(
                        report.metadata.game_tag.as_deref(),
                        report.metadata.duration_secs,
                        report.mux_stats.bytes_written,
                    )
                    .with_badge(&save_hotkey);
                    show_desktop_overlay(notif.clone(), &cfg.overlay);
                    let _ = ctx.ui_tx.try_send(BgUiEvent::ShowInAppOverlay(notif));
                }
                // 3. Copy saved clip path to clipboard when enabled.
                if cfg.copy_path_on_save {
                    if let Err(err) = copy_file_to_clipboard(&report.output_path) {
                        tracing::warn!(error = %err, "failed to auto-copy clip to clipboard");
                    }
                }
                // 4. Kick off opt-in nest.rip auto-upload when enabled and connected.
                if cfg.nestrip.auto_upload {
                    maybe_spawn_bg_auto_upload(ctx, report.output_path.clone(), &cfg);
                }
                // 5. Notify GUI thread to refresh Library and request repaint.
                let _ = ctx.ui_tx.try_send(BgUiEvent::ClipSaved(report));
                ctx.egui_ctx.request_repaint();
            }
            Err(err) => {
                let err_text = err.to_string();
                tracing::error!(error = %err_text, "async clip save failed");
                if cfg.overlay.enabled {
                    let notif = OverlayNotification::error(err_text);
                    show_desktop_overlay(notif.clone(), &cfg.overlay);
                    let _ = ctx.ui_tx.try_send(BgUiEvent::ShowInAppOverlay(notif));
                } else {
                    let _ = ctx.ui_tx.try_send(BgUiEvent::Toast(
                        ToastKind::Error,
                        format!("Clip save failed: {err_text}"),
                    ));
                }
                ctx.egui_ctx.request_repaint();
            }
        }
    }
}

fn dispatch_bg_toggle_recording(
    ctx: &BgDispatchContext,
    last_recovery_attempt: &mut Option<Instant>,
) {
    let overlay_cfg = ctx.config.lock().overlay.clone();
    let mut guard = ctx.pipeline.lock();
    let Some(ref mut pipeline) = *guard else {
        drop(guard);
        let _ = ctx.ui_tx.try_send(BgUiEvent::Toast(
            ToastKind::Error,
            "Recording pipeline is unavailable".to_string(),
        ));
        ctx.egui_ctx.request_repaint();
        return;
    };

    if !ctx.user_paused.load(Ordering::Acquire)
        && (pipeline.is_running() || pipeline.waiting_for_game())
    {
        ctx.user_paused.store(true, Ordering::SeqCst);
        let res = pipeline.stop();
        drop(guard);
        match res {
            Ok(()) => {
                tracing::info!("replay buffer paused");
                if overlay_cfg.enabled {
                    let notif = OverlayNotification::buffer_state(false);
                    show_desktop_overlay(notif.clone(), &overlay_cfg);
                    let _ = ctx.ui_tx.try_send(BgUiEvent::ShowInAppOverlay(notif));
                } else {
                    let _ = ctx.ui_tx.try_send(BgUiEvent::Toast(
                        ToastKind::Info,
                        "Replay buffer paused".to_string(),
                    ));
                }
            }
            Err(err) => {
                let _ = ctx.ui_tx.try_send(BgUiEvent::Toast(
                    ToastKind::Error,
                    format!("Failed to pause: {err}"),
                ));
            }
        }
    } else {
        ctx.user_paused.store(false, Ordering::SeqCst);
        *last_recovery_attempt = None;
        let res = pipeline.start();
        if res.is_ok() && pipeline.config().uses_portal() {
            ctx.egui_ctx.request_repaint();
            return;
        }
        if pipeline.waiting_for_game() {
            let _ = ctx.ui_tx.try_send(BgUiEvent::RefreshTray);
            ctx.egui_ctx.request_repaint();
            return;
        }
        drop(guard);
        match res {
            Ok(()) => {
                tracing::info!("replay buffer started");
                if overlay_cfg.enabled {
                    let notif = OverlayNotification::buffer_state(true);
                    show_desktop_overlay(notif.clone(), &overlay_cfg);
                    let _ = ctx.ui_tx.try_send(BgUiEvent::ShowInAppOverlay(notif));
                } else {
                    let _ = ctx.ui_tx.try_send(BgUiEvent::Toast(
                        ToastKind::Success,
                        "Replay buffer started".to_string(),
                    ));
                }
            }
            Err(err) => {
                let _ = ctx.ui_tx.try_send(BgUiEvent::Toast(
                    ToastKind::Error,
                    format!("Failed to start: {err}"),
                ));
            }
        }
    }

    let _ = ctx.ui_tx.try_send(BgUiEvent::RefreshTray);
    ctx.egui_ctx.request_repaint();
}

fn dispatch_bg_toggle_mic_mute(ctx: &BgDispatchContext) {
    let muted = {
        let mut cfg = ctx.config.lock();
        cfg.audio.microphone.muted = !cfg.audio.microphone.muted;
        cfg.audio.microphone.muted
    };
    if let Some(ref mut pipeline) = *ctx.pipeline.lock() {
        pipeline.set_track_muted(AudioTrackKind::Microphone, muted);
    }
    tracing::info!(muted, "toggled microphone mute state");
    let msg = if muted {
        "Microphone muted"
    } else {
        "Microphone unmuted"
    };
    let _ = ctx.ui_tx.try_send(BgUiEvent::MicMuteToggled(muted));
    let _ = ctx
        .ui_tx
        .try_send(BgUiEvent::Toast(ToastKind::Info, msg.to_string()));
    ctx.egui_ctx.request_repaint();
}

fn dispatch_bg_retry_capture(ctx: &BgDispatchContext, last_recovery_attempt: &mut Option<Instant>) {
    let paused = ctx.user_paused.load(Ordering::Acquire);
    let result = ctx.pipeline.lock().as_mut().map(|pipeline| {
        pipeline.stop()?;
        if !paused {
            pipeline.start()?;
        }
        Ok::<_, cliprs_common::ClipError>(pipeline.stats())
    });
    let message = match result {
        Some(Ok(stats)) => {
            *last_recovery_attempt = None;
            if let Some(reason) = stats.capture_fallback_reason {
                Some((ToastKind::Error, reason))
            } else if stats.is_running {
                Some((ToastKind::Success, "Live screen capture active".into()))
            } else {
                None
            }
        }
        Some(Err(err)) => Some((ToastKind::Error, format!("Capture retry failed: {err}"))),
        None => Some((ToastKind::Error, "Recording pipeline unavailable".into())),
    };
    if let Some((kind, text)) = message {
        let _ = ctx.ui_tx.try_send(BgUiEvent::Toast(kind, text));
    }
    let _ = ctx.ui_tx.try_send(BgUiEvent::CaptureRetryFinished);
    let _ = ctx.ui_tx.try_send(BgUiEvent::RefreshTray);
    ctx.egui_ctx.request_repaint();
}

fn handle_bg_autodetect_event(
    ctx: &BgDispatchContext,
    event: AutoDetectEvent,
    last_recovery_attempt: &mut Option<Instant>,
) {
    let mut guard = ctx.pipeline.lock();
    let Some(pipeline) = guard.as_mut() else {
        return;
    };
    if let Err(err) = pipeline.update_game(event, ctx.user_paused.load(Ordering::Acquire)) {
        *last_recovery_attempt = Some(Instant::now());
        let _ = ctx.ui_tx.try_send(BgUiEvent::Toast(
            ToastKind::Error,
            format!("Game capture failed: {err}"),
        ));
    } else {
        *last_recovery_attempt = None;
    }
    let _ = ctx.ui_tx.try_send(BgUiEvent::RefreshTray);
    ctx.egui_ctx.request_repaint();
}

fn maybe_bg_recover_pipeline(ctx: &BgDispatchContext, last_recovery_attempt: &mut Option<Instant>) {
    if ctx.user_paused.load(Ordering::Acquire) {
        return;
    }
    let can_retry = last_recovery_attempt.is_none_or(|t| t.elapsed() >= RECOVERY_BACKOFF);
    if !can_retry {
        return;
    }

    let configured_target = ctx.config.lock().capture.target.clone();
    let mut guard = ctx.pipeline.lock();
    let Some(ref mut pipeline) = *guard else {
        return;
    };
    if pipeline.config().uses_portal() {
        if !pipeline.is_running() {
            ctx.user_paused.store(true, Ordering::Release);
            ctx.egui_ctx.request_repaint();
        }
        return;
    }
    if pipeline.is_running() || pipeline.waiting_for_game() {
        return;
    }

    *last_recovery_attempt = Some(Instant::now());
    let _ = pipeline.stop();
    if matches!(
        pipeline.config().capture.target,
        CaptureTarget::WindowHwnd(_)
    ) {
        pipeline.set_active_game_tag(None);
        pipeline.set_target_game_pid(None);
        pipeline.set_capture_target(configured_target);
    }
    let had_error = pipeline.stats().last_error.is_some();
    if pipeline.start().is_ok() {
        // Keep `last_recovery_attempt` armed when recovering from an earlier error so an async
        // encoder initialization failure on the worker thread cannot spin-restart every 200 ms.
        if !had_error {
            *last_recovery_attempt = None;
        }
        drop(guard);
        let _ = ctx.ui_tx.try_send(BgUiEvent::RefreshTray);
        ctx.egui_ctx.request_repaint();
    }
}

fn maybe_spawn_bg_auto_upload(ctx: &BgDispatchContext, clip_path: PathBuf, config: &AppConfig) {
    let (creds, creds_path, session_gen) = {
        let mut shared = ctx.nestrip.lock();
        if !shared.credentials.is_connected(config.nestrip.auth_mode) {
            return;
        }
        if shared.upload_in_progress {
            tracing::info!(
                path = %clip_path.display(),
                "skipping auto-upload while another nest.rip upload is active"
            );
            return;
        }
        shared.upload_in_progress = true;
        (
            shared.credentials.clone(),
            shared.creds_path.clone(),
            shared.session_gen,
        )
    };

    let progress_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
    let worker_progress = Arc::clone(&progress_bits);
    let nestrip_cfg = config.nestrip.clone();
    let overlay_cfg = config.overlay.clone();
    let folder_id = nestrip_cfg.folder_id.clone();
    let shared_nestrip = Arc::clone(&ctx.nestrip);
    let ui_tx = ctx.ui_tx.clone();
    let worker_ctx = ctx.egui_ctx.clone();
    let worker_path = clip_path.clone();

    let _ = ui_tx.try_send(BgUiEvent::AutoUploadStarted {
        clip_path,
        progress_bits,
        session_gen,
    });
    worker_ctx.request_repaint();

    let spawn_res = thread::Builder::new()
        .name("cliprs-nestrip-upload".to_string())
        .spawn(move || {
            let clip_label = worker_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "clip.mp4".to_string());
            let mut client =
                NestripClient::new(nestrip_cfg.clone(), creds, Some(creds_path.clone()));
            let res = client
                .upload_file(&worker_path, folder_id.as_deref(), |p| {
                    worker_progress.store(p.clamp(0.0, 1.0).to_bits(), Ordering::Release);
                    worker_ctx.request_repaint();
                })
                .map(|resp| (resp, client.into_credentials()));

            match res {
                Ok((resp, updated_creds)) => {
                    let adopted_creds = {
                        let mut shared = shared_nestrip.lock();
                        shared.upload_in_progress = false;
                        let cur_gen = shared.session_gen;
                        if reconcile_worker_credentials(
                            &mut shared.credentials,
                            cur_gen,
                            session_gen,
                            Some(updated_creds),
                            &creds_path,
                        ) {
                            Some(shared.credentials.clone())
                        } else {
                            None
                        }
                    };

                    let share_url = resp.best_share_url().to_string();
                    let copied_url = if nestrip_cfg.copy_url_on_upload && !share_url.is_empty() {
                        match copy_text_to_clipboard(&share_url) {
                            Ok(()) => true,
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "auto-uploaded clip, but failed to copy share URL to clipboard"
                                );
                                false
                            }
                        }
                    } else {
                        false
                    };

                    if overlay_cfg.enabled {
                        let notif = OverlayNotification::clip_uploaded(&clip_label, copied_url);
                        show_desktop_overlay(notif.clone(), &overlay_cfg);
                        let _ = ui_tx.try_send(BgUiEvent::ShowInAppOverlay(notif));
                    }

                    let _ = ui_tx.try_send(BgUiEvent::AutoUploadFinished {
                        clip_label,
                        session_gen,
                        share_url,
                        copied_url,
                        updated_creds: adopted_creds,
                        error: None,
                    });
                }
                Err(err) => {
                    {
                        let mut shared = shared_nestrip.lock();
                        shared.upload_in_progress = false;
                        let cur_gen = shared.session_gen;
                        let _ = reconcile_worker_credentials(
                            &mut shared.credentials,
                            cur_gen,
                            session_gen,
                            None,
                            &creds_path,
                        );
                    }
                    let _ = ui_tx.try_send(BgUiEvent::AutoUploadFinished {
                        clip_label,
                        session_gen,
                        share_url: String::new(),
                        copied_url: false,
                        updated_creds: None,
                        error: Some(err.to_string()),
                    });
                }
            }
            worker_ctx.request_repaint();
        });

    if let Err(err) = spawn_res {
        ctx.nestrip.lock().upload_in_progress = false;
        tracing::warn!(error = %err, "failed to spawn background nest.rip auto-upload thread");
    }
}

/// Reconcile credentials returned by a background `nest.rip` worker against the current session
/// generation so stale uploads/verifications cannot resurrect disconnected tokens or overwrite
/// newly saved secrets in memory or on disk.
fn reconcile_worker_credentials(
    current_creds: &mut NestripCredentials,
    current_session_gen: u64,
    job_session_gen: u64,
    worker_creds: Option<NestripCredentials>,
    creds_path: &Path,
) -> bool {
    if job_session_gen == current_session_gen {
        if let Some(updated) = worker_creds {
            *current_creds = updated;
        }
        true
    } else {
        if let Err(err) = current_creds.save(creds_path) {
            tracing::warn!(
                path = %creds_path.display(),
                error = %err,
                "failed to re-persist current nest.rip credentials after stale worker completed"
            );
        }
        false
    }
}

/// Strictly sanitize and validate a user-entered clip filename stem before renaming on disk.
///
/// Rejects empty names, path traversal (`..`, `/`, `\`), control characters, Windows illegal
/// filename characters (`<>:"|?*`), leading/trailing dots, and Windows reserved device names
/// (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`). Strips an optional trailing `.mp4`
/// suffix so `"clutch.mp4"` normalizes cleanly to `"clutch"`.
pub fn sanitize_clip_rename_stem(raw: &str) -> std::result::Result<String, String> {
    const MAX_STEM_CHARS: usize = 180;
    const WINDOWS_RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];

    let mut stem = raw.trim();
    if stem.len() >= 4 {
        let split = stem.len() - 4;
        if stem.is_char_boundary(split) && stem[split..].eq_ignore_ascii_case(".mp4") {
            stem = stem[..split].trim();
        }
    }

    if stem.is_empty() {
        return Err("Clip name cannot be empty".to_string());
    }
    if stem.chars().count() > MAX_STEM_CHARS {
        return Err(format!(
            "Clip name must be at most {MAX_STEM_CHARS} characters"
        ));
    }
    if stem.contains('/') || stem.contains('\\') || stem.contains("..") {
        return Err("Clip name cannot contain path separators or '..'".to_string());
    }
    if stem.chars().any(|c| c.is_control() || c == '\0') {
        return Err("Clip name cannot contain control characters".to_string());
    }
    if stem
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err("Clip name cannot contain <>:\"/\\|?*".to_string());
    }
    if stem.starts_with('.') || stem.ends_with('.') {
        return Err("Clip name cannot start or end with a dot".to_string());
    }

    let base_token = stem.split('.').next().unwrap_or(stem).trim();
    if WINDOWS_RESERVED
        .iter()
        .any(|&reserved| base_token.eq_ignore_ascii_case(reserved))
    {
        return Err(format!("'{base_token}' is a reserved system filename"));
    }

    Ok(stem.to_string())
}

/// Safely rename an existing `.mp4` clip on disk to `<sanitized_stem>.mp4` in the same folder,
/// refusing to overwrite a different existing file.
pub fn rename_clip_file_safely(
    old_path: &Path,
    new_stem: &str,
) -> std::result::Result<PathBuf, String> {
    let clean_stem = sanitize_clip_rename_stem(new_stem)?;
    let parent = old_path
        .parent()
        .ok_or_else(|| "Clip path has no parent directory".to_string())?;
    let new_filename = format!("{clean_stem}.mp4");
    let new_path = parent.join(&new_filename);

    if new_path == old_path {
        return Ok(new_path);
    }

    let same_name_case_insensitive = old_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|old_name| old_name.eq_ignore_ascii_case(&new_filename));

    if new_path.exists() && !same_name_case_insensitive {
        return Err(format!("A clip named '{new_filename}' already exists"));
    }

    std::fs::rename(old_path, &new_path).map_err(|err| format!("Could not rename clip: {err}"))?;
    Ok(new_path)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn sanitize_clip_rename_stem_validates_and_rejects_unsafe_names() {
        // Valid names
        assert_eq!(
            sanitize_clip_rename_stem("Valorant Ace 1v5").unwrap(),
            "Valorant Ace 1v5"
        );
        assert_eq!(
            sanitize_clip_rename_stem("  2026-12-16_clutch.mp4  ").unwrap(),
            "2026-12-16_clutch"
        );
        assert_eq!(
            sanitize_clip_rename_stem("CS2-Inferno.MP4").unwrap(),
            "CS2-Inferno"
        );
        assert_eq!(
            sanitize_clip_rename_stem("clip_v1.2_final").unwrap(),
            "clip_v1.2_final"
        );

        // Empty / whitespace / extension-only
        assert!(sanitize_clip_rename_stem("").is_err());
        assert!(sanitize_clip_rename_stem("   ").is_err());
        assert!(sanitize_clip_rename_stem(".mp4").is_err());

        // Path traversal & separators
        assert!(sanitize_clip_rename_stem("../escape").is_err());
        assert!(sanitize_clip_rename_stem("a/b").is_err());
        assert!(sanitize_clip_rename_stem("a\\b").is_err());
        assert!(sanitize_clip_rename_stem("foo..bar").is_err());

        // Windows illegal characters & control characters
        for bad in [
            "a<b",
            "a>b",
            "a:b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            "bad\0name",
            "bad\nname",
        ] {
            assert!(
                sanitize_clip_rename_stem(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }

        // Leading/trailing dots
        assert!(sanitize_clip_rename_stem(".hidden").is_err());
        assert!(sanitize_clip_rename_stem("trailing.").is_err());

        // Windows reserved device names (case-insensitive, with or without secondary dot)
        for reserved in [
            "CON",
            "con",
            "PRN",
            "AUX",
            "NUL",
            "COM1",
            "com9",
            "LPT1",
            "lpt9",
            "NUL.backup",
        ] {
            assert!(
                sanitize_clip_rename_stem(reserved).is_err(),
                "expected reserved name {reserved:?} to be rejected"
            );
        }
    }

    #[test]
    fn rename_clip_file_safely_renames_and_refuses_overwrite() {
        let dir = tempdir().expect("tempdir");
        let clip_a = dir.path().join("clip_a.mp4");
        let clip_b = dir.path().join("clip_b.mp4");
        std::fs::write(&clip_a, b"video-a").expect("write a");
        std::fs::write(&clip_b, b"video-b").expect("write b");

        // Refuses to overwrite an existing different clip.
        let err = rename_clip_file_safely(&clip_a, "clip_b").unwrap_err();
        assert!(err.contains("already exists"));
        assert!(clip_a.is_file());
        assert_eq!(std::fs::read(&clip_b).unwrap(), b"video-b");

        // Clean rename succeeds and preserves contents.
        let renamed = rename_clip_file_safely(&clip_a, "insane_clutch.mp4").expect("rename");
        assert_eq!(renamed, dir.path().join("insane_clutch.mp4"));
        assert!(!clip_a.exists());
        assert_eq!(std::fs::read(&renamed).unwrap(), b"video-a");

        // Renaming to the exact same stem is a clean no-op.
        let same = rename_clip_file_safely(&renamed, "insane_clutch").expect("same-name noop");
        assert_eq!(same, renamed);
    }

    #[test]
    fn reconcile_worker_credentials_adopts_same_gen_and_blocks_stale_resurrection() {
        let dir = tempdir().expect("tempdir");
        let creds_path = dir.path().join("nestrip_credentials.json");

        // 1. Matching generation adopts refreshed tokens from the background worker.
        let mut current = NestripCredentials {
            access_token: Some("old-token".to_string()),
            refresh_token: Some("old-refresh".to_string()),
            ..NestripCredentials::default()
        };
        let refreshed = NestripCredentials {
            access_token: Some("fresh-token".to_string()),
            refresh_token: Some("fresh-refresh".to_string()),
            ..NestripCredentials::default()
        };
        assert!(reconcile_worker_credentials(
            &mut current,
            2,
            2,
            Some(refreshed.clone()),
            &creds_path,
        ));
        assert_eq!(current.access_token.as_deref(), Some("fresh-token"));
        assert_eq!(current.refresh_token.as_deref(), Some("fresh-refresh"));

        // 2. Simulate user clicking Disconnect (gen 2 -> 3) while an upload worker refreshed tokens
        //    on disk mid-flight. Completing that stale gen-2 job must NOT resurrect tokens in
        //    memory and must re-persist the cleared state on disk.
        refreshed
            .save(&creds_path)
            .expect("simulate mid-flight disk write");
        current.clear_tokens();
        current.api_key.clear();

        assert!(!reconcile_worker_credentials(
            &mut current,
            3,
            2,
            Some(refreshed),
            &creds_path,
        ));
        assert!(!current.is_connected(NestripAuthMode::OAuth));
        assert!(!current.is_connected(NestripAuthMode::ApiKey));

        let on_disk = NestripCredentials::load_or_default(&creds_path).expect("reload");
        assert!(on_disk.access_token.is_none());
        assert!(on_disk.refresh_token.is_none());
        assert!(on_disk.api_key.is_empty());
    }

    #[test]
    fn background_dispatcher_saves_clip_and_handles_events_without_egui_update() {
        use cliprs_capture::{CapturedWindowInfo, WindowRect};
        use cliprs_common::ResolutionPreset;

        use crate::overlay::OverlayKind;

        let dir = tempdir().expect("tempdir");
        let mut cfg = AppConfig::default();
        cfg.capture.target = CaptureTarget::TestPattern;
        cfg.capture.fps = 30;
        cfg.capture.resolution = ResolutionPreset::Custom {
            width: 320,
            height: 180,
        };
        cfg.encoder.keyframe_interval_secs = 1;
        cfg.buffer.duration_secs = 5;
        cfg.output_dir = dir.path().join("clips");
        cfg.copy_path_on_save = false;
        cfg.play_save_chime = true;
        cfg.overlay.enabled = true;
        cfg.nestrip.auto_upload = false;

        let mut pipeline = RecordingPipeline::new(cfg.clone()).expect("new pipeline");
        pipeline.start().expect("start pipeline");

        // Wait until at least one keyframe-aligned GOP is buffered in memory.
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait_deadline {
            if pipeline.stats().buffer.gop_count >= 1 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            pipeline.stats().buffer.gop_count >= 1,
            "expected at least 1 buffered GOP before triggering background save"
        );

        let shared_pipeline = Arc::new(Mutex::new(Some(pipeline)));
        let shared_config = Arc::new(Mutex::new(cfg));
        let shared_hotkeys = SharedHotkeyMap::default();
        let (tray_tx, tray_rx) = bounded::<TrayCommand>(16);
        let (auto_tx, auto_rx) = bounded::<AutoDetectEvent>(16);
        let shared_autodetect_rx = Arc::new(Mutex::new(Some(auto_rx)));
        let (cmd_tx, cmd_rx) = bounded::<BgCommand>(16);
        let (hotkey_tx, hotkey_rx) = bounded::<HotkeyAction>(16);
        let (ui_tx, ui_rx) = bounded::<BgUiEvent>(64);
        let user_paused = Arc::new(AtomicBool::new(false));
        let force_quit = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let shared_nestrip = Arc::new(Mutex::new(SharedNestripState {
            creds_path: dir.path().join("nestrip_credentials.json"),
            credentials: NestripCredentials::default(),
            session_gen: 0,
            upload_in_progress: false,
        }));

        // Construct an idle egui::Context and NEVER call update()/logic()/ui()/run_ui().
        let egui_ctx = Context::default();

        let worker = spawn_bg_dispatcher(BgDispatchContext {
            pipeline: Arc::clone(&shared_pipeline),
            config: Arc::clone(&shared_config),
            shared_hotkeys,
            tray_rx: Some(tray_rx),
            autodetect_rx: Arc::clone(&shared_autodetect_rx),
            nestrip: Arc::clone(&shared_nestrip),
            user_paused: Arc::clone(&user_paused),
            force_quit: Arc::clone(&force_quit),
            stop_flag: Arc::clone(&stop_flag),
            cmd_rx,
            test_hotkey_rx: Some(hotkey_rx),
            ui_tx,
            egui_ctx,
        })
        .expect("spawn cliprs-bg-dispatch");

        // 1. GameAutoDetector detects Roblox in the background (macOS-style hwnd == 0).
        auto_tx
            .send(AutoDetectEvent::GameStarted(CapturedWindowInfo {
                hwnd: 0,
                pid: 4242,
                title: "Roblox".to_string(),
                class_name: String::new(),
                process_name: "RobloxPlayer".to_string(),
                game_tag: "Roblox".to_string(),
                rect: WindowRect::from_size(0, 0, 1920, 1080),
                is_fullscreen: true,
                is_borderless: false,
                is_allowlisted: true,
            }))
            .expect("send GameStarted");

        let tag_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < tag_deadline {
            let tag = shared_pipeline
                .lock()
                .as_ref()
                .and_then(|p| p.stats().current_target_name);
            if tag.as_deref() == Some("Roblox") {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            shared_pipeline
                .lock()
                .as_ref()
                .and_then(|p| p.stats().current_target_name)
                .as_deref(),
            Some("Roblox"),
            "background dispatcher must apply GameAutoDetector tag without egui::App::update"
        );

        // 2. Trigger SaveClip via global hotkey while GUI is completely asleep (no egui update).
        hotkey_tx
            .send(HotkeyAction::SaveClip)
            .expect("send SaveClip hotkey");

        let mut saved_report: Option<ExportReport> = None;
        let mut saw_clip_saved_overlay = false;
        let save_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < save_deadline && saved_report.is_none() {
            match ui_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(BgUiEvent::ShowInAppOverlay(notif)) if notif.kind == OverlayKind::ClipSaved => {
                    saw_clip_saved_overlay = true;
                }
                Ok(BgUiEvent::ClipSaved(report)) => {
                    saved_report = Some(report);
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        let report = saved_report
            .expect("background dispatcher must complete PendingSave without egui::App::update");
        assert!(
            report.output_path.is_file(),
            "exported MP4 must exist on disk"
        );
        assert_eq!(
            report.metadata.game_tag.as_deref(),
            Some("Roblox"),
            "clip saved while Roblox is active must carry Roblox game tag"
        );
        assert!(
            report
                .output_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("Roblox"),
            "saved filename must include Roblox tag: {}",
            report.output_path.display()
        );
        assert!(
            saw_clip_saved_overlay,
            "background dispatcher must emit ClipSaved overlay event"
        );

        // 3. Verify Mic mute hotkey, Tray OpenApp, Hotkey OpenLibrary, and Tray Quit all work
        //    independently of egui::App::update().
        hotkey_tx
            .send(HotkeyAction::ToggleMicMute)
            .expect("send ToggleMicMute");
        tray_tx.send(TrayCommand::OpenApp).expect("send OpenApp");
        hotkey_tx
            .send(HotkeyAction::OpenLibrary)
            .expect("send OpenLibrary");
        tray_tx.send(TrayCommand::Quit).expect("send Quit");

        let mut saw_mic = false;
        let mut saw_show = false;
        let mut saw_open_lib = false;
        let mut saw_quit = false;
        let ev_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < ev_deadline && !(saw_mic && saw_show && saw_open_lib && saw_quit) {
            match ui_rx.recv_timeout(Duration::from_millis(30)) {
                Ok(BgUiEvent::MicMuteToggled(true)) => saw_mic = true,
                Ok(BgUiEvent::ShowWindow) => saw_show = true,
                Ok(BgUiEvent::OpenLibrary) => saw_open_lib = true,
                Ok(BgUiEvent::Quit) => saw_quit = true,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(saw_mic, "expected MicMuteToggled(true) from bg thread");
        assert!(saw_show, "expected ShowWindow from TrayCommand::OpenApp");
        assert!(
            saw_open_lib,
            "expected OpenLibrary from HotkeyAction::OpenLibrary"
        );
        assert!(saw_quit, "expected Quit from TrayCommand::Quit");
        assert!(
            force_quit.load(Ordering::Acquire),
            "TrayCommand::Quit must set shared force_quit before ViewportCommand::Close"
        );
        assert!(shared_config.lock().audio.microphone.muted);

        // 4. Clean shutdown of background thread and pipeline.
        drop(cmd_tx);
        stop_flag.store(true, Ordering::SeqCst);
        worker.join().expect("join cliprs-bg-dispatch cleanly");
        let taken_pipeline = shared_pipeline.lock().take();
        if let Some(mut p) = taken_pipeline {
            p.stop().expect("stop pipeline");
        }
    }

    #[test]
    fn capture_fallback_banner_renders_headlessly_without_panicking() {
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        #[cfg(target_os = "macos")]
        let reason = cliprs_capture::MACOS_SCREEN_RECORDING_PERMISSION_REASON;
        #[cfg(not(target_os = "macos"))]
        let reason = "Capture unavailable";
        for (w, retry) in [(1080.0, false), (740.0, false), (740.0, true)] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 120.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        let action = render_capture_fallback_banner_ui(ui, reason, retry);
                        assert_eq!(action, CaptureBannerAction::None);
                    });
            });
            assert!(
                !output.shapes.is_empty(),
                "capture fallback banner must emit paint geometry at width {w}"
            );
            #[cfg(target_os = "macos")]
            assert_eq!(output.shapes.iter().any(|s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text()=="Allow screen recording")),!retry);
            output.textures_delta.clear();
        }
    }

    #[test]
    fn resolve_source_label_humanizes_raw_device_names_and_preserves_game_names() {
        assert_eq!(
            resolve_source_label(Some("Capture screen 0"), &CaptureTarget::AutoGame, true),
            "Display 1"
        );
        assert_eq!(
            resolve_source_label(Some("Capture screen 1"), &CaptureTarget::AutoGame, true),
            "Display 2"
        );
        assert_eq!(
            resolve_source_label(Some(r"\\.\DISPLAY2"), &CaptureTarget::AutoGame, true),
            "Display 2"
        );
        assert_eq!(
            resolve_source_label(Some("Roblox"), &CaptureTarget::AutoGame, true),
            "Roblox"
        );
        assert_eq!(
            resolve_source_label(Some("TestPattern"), &CaptureTarget::AutoGame, true),
            "Preview fallback"
        );
        assert_eq!(
            resolve_source_label(Some("TestPattern"), &CaptureTarget::TestPattern, true),
            "Test pattern"
        );
        assert_eq!(
            resolve_source_label(None, &CaptureTarget::PrimaryMonitor, true),
            "Display 1"
        );
        assert_eq!(
            resolve_source_label(Some("Roblox"), &CaptureTarget::AutoGame, false),
            "Capture offline"
        );
    }

    #[test]
    fn resolve_audio_status_label_reflects_live_tracks_and_mute_state() {
        let mut audio_cfg = AudioConfig::default();
        audio_cfg.game_system.enabled = true;
        audio_cfg.microphone.enabled = true;
        audio_cfg.voice_chat.enabled = false;

        let stats = PipelineStats {
            is_running: true,
            active_audio_tracks: vec![AudioTrackKind::GameSystem, AudioTrackKind::Microphone],
            ..PipelineStats::default()
        };

        assert_eq!(
            resolve_audio_status_label(Some(&stats), &audio_cfg, true),
            ("Audio: 2 tracks".to_string(), true)
        );

        // Mute mic -> 1 active track
        audio_cfg.microphone.muted = true;
        assert_eq!(
            resolve_audio_status_label(Some(&stats), &audio_cfg, true),
            ("Audio: 1 track".to_string(), true)
        );

        // Mute game audio too -> muted
        audio_cfg.game_system.muted = true;
        assert_eq!(
            resolve_audio_status_label(Some(&stats), &audio_cfg, true),
            ("Audio: muted".to_string(), false)
        );

        // Disable all tracks -> off
        audio_cfg.game_system.enabled = false;
        audio_cfg.microphone.enabled = false;
        assert_eq!(
            resolve_audio_status_label(Some(&stats), &audio_cfg, true),
            ("Audio: off".to_string(), false)
        );
    }

    #[test]
    fn wgpu_backend_selection_uses_override_and_defaults_to_dx12_on_windows() {
        let override_backends = eframe::wgpu::Backends::VULKAN;
        assert_eq!(
            pick_wgpu_backends(Some(override_backends)),
            Some(override_backends)
        );

        #[cfg(target_os = "windows")]
        {
            assert_eq!(pick_wgpu_backends(None), Some(eframe::wgpu::Backends::DX12));
        }

        #[cfg(not(target_os = "windows"))]
        {
            assert_eq!(pick_wgpu_backends(None), None);
        }
    }

    #[test]
    fn format_hotkey_update_toast_describes_single_and_multi_changes() {
        let old = HotkeyConfig {
            save_clip: "Alt+F10".to_string(),
            toggle_recording: "Alt+F9".to_string(),
            toggle_mic_mute: "Alt+M".to_string(),
            open_library: "Alt+F11".to_string(),
        };
        let mut updated = old.clone();
        updated.save_clip = "Ctrl+Shift+S".to_string();
        assert_eq!(
            format_hotkey_update_toast(&old, &updated),
            "Hotkey updated: Save clip -> Ctrl+Shift+S"
        );

        let mut cleared = updated.clone();
        cleared.open_library.clear();
        assert_eq!(
            format_hotkey_update_toast(&updated, &cleared),
            "Hotkey cleared: Open library"
        );

        let mut multi = old.clone();
        multi.save_clip = "Ctrl+Shift+S".to_string();
        multi.toggle_recording = "Alt+K".to_string();
        assert_eq!(
            format_hotkey_update_toast(&old, &multi),
            "Hotkeys updated: Save clip -> Ctrl+Shift+S"
        );
    }
}
