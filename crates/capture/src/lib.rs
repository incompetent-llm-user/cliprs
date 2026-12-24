//! Screen and game capture backends for `cliprs`.
//!
//! - **Windows (`#[cfg(target_os = "windows")]`)**: Hardware Direct3D 11 device creation
//!   (`D3D11CaptureDevice`), Win32 fullscreen/borderless game window auto-detection
//!   (`detect_active_game`, `enumerate_windows`, `enumerate_monitors`), and zero-copy
//!   Windows Graphics Capture (`WgcCaptureBackend`) producing GPU-resident
//!   `ID3D11Texture2D` frames without CPU readback.
//! - **macOS (`#[cfg(target_os = "macos")]`)**: Native ScreenCaptureKit (`SCStream`) live
//!   display capture (`MacOsSckCaptureBackend`) with instant permission preflight and GPU
//!   scaling, automatic fallback to legacy AVFoundation (`MacOsScreenCaptureBackend`) when
//!   needed, and graceful fallback to [`SyntheticCaptureBackend`] when Screen Recording
//!   permission is unavailable.
//! - **Cross-platform / Test Pattern**: Pure-Rust window classification & game-tag logic
//!   (`detector_logic`) and a real-time paced animated BGRA8 backend
//!   (`SyntheticCaptureBackend`) so the full capture -> encode -> ring buffer -> MP4
//!   pipeline runs end-to-end on macOS, Linux, and Windows test mode.

pub mod detector_logic;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::x11_session;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
pub mod macos_sck;
#[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
mod queue;
pub mod synthetic;
#[cfg(target_os = "windows")]
pub mod windows;

use std::time::Duration;

/// Cross-platform summary of an attached display monitor for UI target pickers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayDescriptor {
    pub index: usize,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
}

impl DisplayDescriptor {
    /// Clean label showing display name and resolution (e.g. `"Display 1 (1920x1080)"`).
    pub fn label(&self) -> String {
        if self.width > 0 && self.height > 0 {
            format!("{} ({}×{})", self.name, self.width, self.height)
        } else {
            self.name.clone()
        }
    }
}

pub use cliprs_common::{
    CaptureBackend, CaptureConfig, CaptureTarget, CapturedFrame, FramePayload, ResolutionPreset,
    Result,
};
#[cfg(target_os = "windows")]
pub use cliprs_common::{D3D11DeviceHandle, D3D11TextureHandle};
pub use detector_logic::{
    classify_window, covers_monitor, extract_process_basename, format_game_tag,
    is_excluded_system_process, is_excluded_window_class, is_process_allowlisted,
    sanitize_tag_for_filename, CapturedWindowInfo, MonitorInfo, WindowClassification, WindowRect,
    WindowStyleFlags,
};
#[cfg(target_os = "macos")]
pub use macos::{
    parse_avfoundation_screen_devices, probe_avfoundation_screen_devices, AvFoundationScreenDevice,
    MacOsScreenCaptureBackend, MACOS_CAPTURE_PROBE_TIMEOUT,
    MACOS_SCREEN_RECORDING_PERMISSION_REASON,
};
#[cfg(target_os = "macos")]
pub use macos_sck::{
    has_screen_recording_permission, list_sck_displays, request_screen_recording_permission,
    MacOsSckCaptureBackend, MACOS_SCK_STARTUP_TIMEOUT,
};
pub use synthetic::SyntheticCaptureBackend;
#[cfg(target_os = "windows")]
pub use windows::{D3D11CaptureDevice, WgcCaptureBackend};

/// Owns a configured [`CaptureBackend`] alongside any platform GPU device handle needed
/// for zero-copy hardware encoding in `cliprs-encoder` and an optional fallback diagnostic
/// reason when real screen/game capture could not be initialized.
pub struct ActiveCaptureContext {
    backend: Box<dyn CaptureBackend>,
    #[cfg(target_os = "windows")]
    d3d11_device: Option<D3D11DeviceHandle>,
    fallback_reason: Option<String>,
}

impl ActiveCaptureContext {
    /// Wrap a capture backend without an associated GPU device handle or fallback warning.
    pub fn new(backend: Box<dyn CaptureBackend>) -> Self {
        Self {
            backend,
            #[cfg(target_os = "windows")]
            d3d11_device: None,
            fallback_reason: None,
        }
    }

    /// Wrap a fallback capture backend with a human-readable diagnostic explaining why live
    /// OS capture was unavailable.
    pub fn with_fallback_reason(
        backend: Box<dyn CaptureBackend>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            backend,
            #[cfg(target_os = "windows")]
            d3d11_device: None,
            fallback_reason: Some(reason.into()),
        }
    }

    /// Wrap a capture backend with an optional shared Windows D3D11 device handle.
    #[cfg(target_os = "windows")]
    pub fn with_d3d11_device(
        backend: Box<dyn CaptureBackend>,
        d3d11_device: Option<D3D11DeviceHandle>,
    ) -> Self {
        Self {
            backend,
            d3d11_device,
            fallback_reason: None,
        }
    }

    /// Returns `Some(reason)` only when the caller requested real screen/game capture
    /// (`AutoGame`, `PrimaryMonitor`, `MonitorIndex`, etc.) and initialization fell back to
    /// [`SyntheticCaptureBackend`]. Returns `None` when real capture is active or
    /// [`CaptureTarget::TestPattern`] was explicitly selected.
    pub fn fallback_reason(&self) -> Option<&str> {
        self.fallback_reason.as_deref()
    }

    /// Borrow the underlying [`CaptureBackend`].
    pub fn backend(&self) -> &dyn CaptureBackend {
        self.backend.as_ref()
    }

    /// Mutably borrow the underlying [`CaptureBackend`].
    pub fn backend_mut(&mut self) -> &mut dyn CaptureBackend {
        self.backend.as_mut()
    }

    /// Consume this context and return the boxed [`CaptureBackend`].
    pub fn into_backend(self) -> Box<dyn CaptureBackend> {
        self.backend
    }

    /// Retrieve a cloned handle to the shared Direct3D 11 device used by WGC capture
    /// (when active on Windows), enabling zero-copy GPU texture encoding in `cliprs-encoder`.
    #[cfg(target_os = "windows")]
    pub fn d3d11_device(&self) -> Option<D3D11DeviceHandle> {
        self.d3d11_device.clone()
    }

    /// Returns `true` when this capture context owns a hardware GPU device for zero-copy
    /// encoding (Windows WGC backend).
    pub fn has_gpu_device(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.d3d11_device.is_some()
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }
}

impl CaptureBackend for ActiveCaptureContext {
    fn name(&self) -> &str {
        self.backend.name()
    }

    fn start(&mut self, config: &CaptureConfig) -> Result<()> {
        self.backend.start(config)
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        self.backend.next_frame(timeout)
    }

    fn stop(&mut self) -> Result<()> {
        self.backend.stop()
    }

    fn is_running(&self) -> bool {
        self.backend.is_running()
    }

    fn current_target_name(&self) -> Option<String> {
        self.backend.current_target_name()
    }
}

/// Construct an [`ActiveCaptureContext`] tailored to `config` and the current OS.
///
/// - On Windows: selects [`WgcCaptureBackend`] (exposing its shared [`D3D11DeviceHandle`])
///   unless `config.target` is [`CaptureTarget::TestPattern`], which selects
///   [`SyntheticCaptureBackend`].
/// - On macOS: selects [`MacOsScreenCaptureBackend`] for `PrimaryMonitor`, `AutoGame`, and
///   `MonitorIndex`, automatically falling back to [`SyntheticCaptureBackend`] with a warning
///   if `ffmpeg`, an AVFoundation screen device, or Screen Recording permission is unavailable.
///   `CaptureTarget::TestPattern` always selects [`SyntheticCaptureBackend`] directly.
/// - On Linux/other platforms: selects [`SyntheticCaptureBackend`].
pub fn create_capture_context(config: &CaptureConfig) -> Result<ActiveCaptureContext> {
    config.validate()?;

    #[cfg(target_os = "windows")]
    {
        if config.target == CaptureTarget::TestPattern {
            return Ok(ActiveCaptureContext::with_d3d11_device(
                Box::new(SyntheticCaptureBackend::new()),
                None,
            ));
        }

        let wgc = WgcCaptureBackend::new()?;
        let device = wgc.d3d11_device();
        Ok(ActiveCaptureContext::with_d3d11_device(
            Box::new(wgc),
            device,
        ))
    }

    #[cfg(target_os = "macos")]
    {
        match config.target {
            CaptureTarget::TestPattern => Ok(ActiveCaptureContext::new(Box::new(
                SyntheticCaptureBackend::new(),
            ))),
            CaptureTarget::PrimaryMonitor
            | CaptureTarget::AutoGame
            | CaptureTarget::MonitorIndex(_) => {
                // Fast instant permission check before touching SCK or spawning ffmpeg.
                if !macos_sck::has_screen_recording_permission() {
                    let reason = macos::MACOS_SCREEN_RECORDING_PERMISSION_REASON.to_string();
                    tracing::warn!(
                        target = ?config.target,
                        fallback_reason = %reason,
                        "macOS Screen Recording permission not granted; falling back to SyntheticCaptureBackend"
                    );
                    return Ok(ActiveCaptureContext::with_fallback_reason(
                        Box::new(SyntheticCaptureBackend::new()),
                        reason,
                    ));
                }

                // Prefer native macOS ScreenCaptureKit (GPU-scaled, zero capture subprocess).
                if let CaptureTarget::MonitorIndex(idx) = config.target {
                    let displays = macos_sck::list_sck_displays();
                    if !displays.is_empty() && idx >= displays.len() {
                        let reason = format!(
                            "Requested macOS display unavailable (macOS display index {idx} out of range)"
                        );
                        tracing::warn!(
                            target = ?config.target,
                            display_count = displays.len(),
                            fallback_reason = %reason,
                            "requested macOS display out of range; falling back to SyntheticCaptureBackend"
                        );
                        return Ok(ActiveCaptureContext::with_fallback_reason(
                            Box::new(SyntheticCaptureBackend::new()),
                            reason,
                        ));
                    }
                }

                match MacOsSckCaptureBackend::probe(config) {
                    Ok(sck) => {
                        tracing::info!(
                            backend = sck.name(),
                            target = ?config.target,
                            display = %sck.selected_display_label(),
                            "selected native macOS ScreenCaptureKit video capture backend"
                        );
                        return Ok(ActiveCaptureContext::new(Box::new(sck)));
                    }
                    Err(sck_err) => {
                        tracing::warn!(
                            target = ?config.target,
                            error = %sck_err,
                            "native ScreenCaptureKit video capture unavailable; trying AVFoundation fallback"
                        );
                    }
                }

                match MacOsScreenCaptureBackend::probe(config) {
                    Ok(backend) => {
                        tracing::info!(
                            backend = backend.name(),
                            target = ?config.target,
                            device = ?backend.selected_device(),
                            "selected macOS AVFoundation screen capture fallback backend"
                        );
                        Ok(ActiveCaptureContext::new(Box::new(backend)))
                    }
                    Err(err) => {
                        let reason = macos::classify_fallback_reason(&err);
                        tracing::warn!(
                            target = ?config.target,
                            error = %err,
                            fallback_reason = %reason,
                            "macOS live screen capture unavailable; falling back to SyntheticCaptureBackend"
                        );
                        Ok(ActiveCaptureContext::with_fallback_reason(
                            Box::new(SyntheticCaptureBackend::new()),
                            reason,
                        ))
                    }
                }
            }
            CaptureTarget::WindowHwnd(_) => {
                let reason =
                    "Window-specific capture is Windows-only; select AutoGame or a display on macOS";
                tracing::warn!(
                    target = ?config.target,
                    "CaptureTarget::WindowHwnd is Windows-only; falling back to SyntheticCaptureBackend on macOS"
                );
                Ok(ActiveCaptureContext::with_fallback_reason(
                    Box::new(SyntheticCaptureBackend::new()),
                    reason,
                ))
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if config.target == CaptureTarget::TestPattern {
            Ok(ActiveCaptureContext::new(Box::new(
                SyntheticCaptureBackend::new(),
            )))
        } else {
            Ok(ActiveCaptureContext::new(Box::new(
                linux::LinuxCapture::default(),
            )))
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        if config.target != CaptureTarget::TestPattern {
            let reason = "Native live screen capture is not yet supported on this platform";
            tracing::debug!(
                target = ?config.target,
                "native OS capture backend not configured on this platform; using SyntheticCaptureBackend"
            );
            return Ok(ActiveCaptureContext::with_fallback_reason(
                Box::new(SyntheticCaptureBackend::new()),
                reason,
            ));
        }
        Ok(ActiveCaptureContext::new(Box::new(
            SyntheticCaptureBackend::new(),
        )))
    }
}

/// Construct a boxed [`CaptureBackend`] tailored to `config` and the current OS.
///
/// Use [`create_capture_context`] instead when you also need the shared Windows
/// [`D3D11DeviceHandle`] to pass to `cliprs-encoder`.
pub fn create_capture_backend(config: &CaptureConfig) -> Result<Box<dyn CaptureBackend>> {
    Ok(create_capture_context(config)?.into_backend())
}

/// Detect the currently focused fullscreen/borderless/allowlisted game window.
///
/// - On Windows: inspects the active foreground Win32 window (`detect_active_game`).
/// - On macOS: inspects the frontmost application via `NSWorkspace`, excluding desktop,
///   system, browser, IDE, and chat applications unless explicitly listed in `allowlist`.
/// - On other platforms: returns `None`.
pub fn detect_active_game(allowlist: &[String]) -> Option<CapturedWindowInfo> {
    #[cfg(target_os = "windows")]
    {
        windows::detect_active_game(allowlist)
    }
    #[cfg(target_os = "macos")]
    {
        macos::detect_active_game(allowlist)
    }
    #[cfg(target_os = "linux")]
    {
        linux::detect(allowlist)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = allowlist;
        None
    }
}

/// Cheap identity query for the currently focused top-level window.
///
/// - On Windows: returns the foreground `HWND` as `isize` (a single `GetForegroundWindow`
///   call) so pollers can skip expensive full window inspection while the foreground window
///   is unchanged.
/// - On other platforms: returns `None` (callers should always perform full inspection).
pub fn foreground_window_id() -> Option<isize> {
    #[cfg(target_os = "windows")]
    {
        windows::foreground_window_id()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Returns `true` if the tracked game window or process is still alive (even when unfocused
/// or minimized after Alt-Tab), so replay buffering can continue in the background.
pub fn is_game_process_alive(pid: u32, hwnd: isize) -> bool {
    #[cfg(target_os = "windows")]
    {
        windows::is_game_process_alive(pid, hwnd)
    }
    #[cfg(target_os = "linux")]
    {
        linux::is_game_process_alive(pid, hwnd)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (pid, hwnd);
        false
    }
}

/// Enumerate capturable visible top-level windows (detected games sorted first).
///
/// Returns an empty list on non-Windows platforms.
pub fn enumerate_windows(allowlist: &[String]) -> Vec<CapturedWindowInfo> {
    #[cfg(target_os = "windows")]
    {
        windows::enumerate_windows(allowlist)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = allowlist;
        Vec::new()
    }
}

/// Enumerate attached display monitors (primary monitor first).
///
/// Returns an empty list on non-Windows platforms.
pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    #[cfg(target_os = "windows")]
    {
        windows::enumerate_monitors()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Vec::new()
    }
}

/// Enumerate attached displays across Windows (`EnumDisplayMonitors`) and macOS
/// (native ScreenCaptureKit `SCShareableContent`). Returns an empty list on other platforms
/// or when macOS Screen Recording permission has not yet been granted.
pub fn enumerate_displays() -> Vec<DisplayDescriptor> {
    #[cfg(target_os = "windows")]
    {
        windows::enumerate_monitors()
            .into_iter()
            .map(|m| DisplayDescriptor {
                index: m.index,
                name: if m.is_primary {
                    format!("Display {} (Primary)", m.index + 1)
                } else {
                    format!("Display {}", m.index + 1)
                },
                width: m.rect.width().max(0) as u32,
                height: m.rect.height().max(0) as u32,
                is_primary: m.is_primary,
            })
            .collect()
    }
    #[cfg(target_os = "macos")]
    {
        macos_sck::list_sck_displays()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn public_types_satisfy_send_bounds() {
        assert_send::<SyntheticCaptureBackend>();
        assert_send::<ActiveCaptureContext>();
        assert_send::<CapturedWindowInfo>();
        assert_send::<MonitorInfo>();
        #[cfg(target_os = "windows")]
        {
            assert_send::<D3D11CaptureDevice>();
            assert_send::<WgcCaptureBackend>();
        }
        #[cfg(target_os = "macos")]
        {
            assert_send::<MacOsSckCaptureBackend>();
            assert_send::<MacOsScreenCaptureBackend>();
            assert_send::<AvFoundationScreenDevice>();
        }
    }

    #[test]
    fn factory_creates_working_test_pattern_context() {
        let cfg = CaptureConfig {
            target: CaptureTarget::TestPattern,
            fps: 60,
            resolution: ResolutionPreset::Custom {
                width: 256,
                height: 144,
            },
            ..CaptureConfig::default()
        };

        let mut ctx = create_capture_context(&cfg).expect("create context");
        assert_eq!(ctx.name(), "test-pattern");
        assert!(!ctx.has_gpu_device());
        assert_eq!(ctx.fallback_reason(), None);
        ctx.start(&cfg).expect("start context");
        assert!(ctx.is_running());

        let frame = ctx
            .next_frame(Duration::from_millis(100))
            .expect("next frame")
            .expect("first frame should arrive immediately");
        assert_eq!(frame.width, 256);
        assert_eq!(frame.height, 144);
        assert!(!frame.payload.is_gpu());

        ctx.stop().expect("stop context");
        assert!(!ctx.is_running());
    }

    #[test]
    fn factory_rejects_invalid_config() {
        let cfg = CaptureConfig {
            fps: 0,
            ..CaptureConfig::default()
        };
        assert!(create_capture_backend(&cfg).is_err());
        assert!(create_capture_context(&cfg).is_err());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn non_windows_helpers_return_clean_defaults() {
        #[cfg(not(target_os = "macos"))]
        assert!(detect_active_game(&[]).is_none());
        #[cfg(target_os = "macos")]
        if let Some(active) = detect_active_game(&[]) {
            assert_eq!(active.hwnd, 0);
            assert!(!active.game_tag.is_empty());
        }
        assert!(enumerate_windows(&[]).is_empty());
        assert!(enumerate_monitors().is_empty());

        let test_cfg = CaptureConfig {
            target: CaptureTarget::TestPattern,
            ..CaptureConfig::default()
        };
        let test_ctx = create_capture_context(&test_cfg).expect("test-pattern factory");
        assert_eq!(test_ctx.name(), "test-pattern");
        assert_eq!(test_ctx.fallback_reason(), None);

        let default_cfg = CaptureConfig::default();
        let ctx = create_capture_context(&default_cfg).expect("non-windows factory");
        #[cfg(target_os = "macos")]
        {
            match ctx.name() {
                "macos-screencapturekit" | "macos-avfoundation" => {
                    assert_eq!(ctx.fallback_reason(), None)
                }
                "test-pattern" => assert!(ctx.fallback_reason().is_some()),
                other => panic!("unexpected macOS backend name: {other}"),
            }

            // Out-of-range monitor index and Windows-only WindowHwnd must gracefully fall back
            // to SyntheticCaptureBackend with a non-empty fallback_reason.
            let invalid_mon_cfg = CaptureConfig {
                target: CaptureTarget::MonitorIndex(999),
                ..CaptureConfig::default()
            };
            let fallback_mon = create_capture_context(&invalid_mon_cfg)
                .expect("out-of-range monitor should fall back cleanly");
            assert_eq!(fallback_mon.name(), "test-pattern");
            assert!(fallback_mon.fallback_reason().is_some());

            let hwnd_cfg = CaptureConfig {
                target: CaptureTarget::WindowHwnd(1234),
                ..CaptureConfig::default()
            };
            let fallback_hwnd =
                create_capture_context(&hwnd_cfg).expect("WindowHwnd should fall back cleanly");
            assert_eq!(fallback_hwnd.name(), "test-pattern");
            assert!(fallback_hwnd.fallback_reason().is_some());
        }
        #[cfg(target_os = "linux")]
        {
            assert!(
                matches!(ctx.name(), "ffmpeg-x11grab" | "wayland-pipewire"),
                "unexpected Linux capture backend: {}",
                ctx.name()
            );
            assert!(ctx.fallback_reason().is_none());
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            assert_eq!(ctx.name(), "test-pattern");
            assert!(ctx.fallback_reason().is_some());
        }
    }
}
