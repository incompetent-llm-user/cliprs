//! Windows Graphics Capture (WGC) backend producing zero-copy GPU `ID3D11Texture2D` frames.
//!
//! Pipeline:
//! 1. Resolve target (`AutoGame` -> active fullscreen/borderless game window with automatic
//!    primary-monitor fallback, explicit `WindowHwnd`, `PrimaryMonitor`, or `MonitorIndex`).
//! 2. Acquire a WinRT `GraphicsCaptureItem` via `IGraphicsCaptureItemInterop`.
//! 3. Create a free-threaded `Direct3D11CaptureFramePool` (2 buffers, BGRA8) +
//!    `GraphicsCaptureSession` with cursor/border preferences applied safely across Windows
//!    10/11 versions.
//! 4. In `FrameArrived`, extract the surface's `ID3D11Texture2D`, GPU-copy via
//!    `CopyResource` into a dedicated GPU-only texture (`D3D11_USAGE_DEFAULT`,
//!    `D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET`), immediately close the WGC
//!    frame so the pool never stalls, and enqueue into a bounded `crossbeam_channel` using
//!    non-blocking drop-oldest backpressure.
//!
//! # Older Windows capture-item exception guard
//!
//! Affected Windows 10 builds can throw a native C++ exception from
//! `IGraphicsCaptureItemInterop::CreateForMonitor` / `CreateForWindow` instead of returning an
//! `HRESULT`. Allowing that exception to cross the Rust FFI boundary aborts the process with
//! `0xC0000409` before the surrounding `Result` handling can run, which is why the panic hook
//! never fires for this crash.
//!
//! Native Windows builds therefore compile the small C++ boundary in
//! `capture_item_interop.cpp` (see `build.rs`), which catches the exception and returns an
//! `HRESULT`. The `Result` below then surfaces a contextual [`ClipError::Capture`] that is logged
//! and shown in the UI instead of killing the process. This does not make an affected OS build
//! capturable; installing the latest Windows cumulative update remains necessary if item creation
//! fails.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cliprs_common::{
    CaptureBackend, CaptureConfig, CaptureTarget, CapturedFrame, ClipError, D3D11DeviceHandle,
    D3D11TextureHandle, FramePayload, Result,
};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError};
use parking_lot::Mutex;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::IsWindow;
use windows_core::{IInspectable, Interface};

use crate::queue::{next_monotonic_timestamp, push_drop_oldest};
use crate::windows::d3d11::D3D11CaptureDevice;
use crate::windows::detector::{
    detect_active_game, inspect_window, monitor_by_index, monitor_for_window, monitor_label,
    primary_monitor,
};
use crate::windows::WinRtGuard;

/// Number of frame buffers held inside WGC's `Direct3D11CaptureFramePool`.
const WGC_FRAME_POOL_BUFFERS: i32 = 2;
/// Bounded output queue depth between the WGC callback thread and the encoder thread.
/// Oldest frame is evicted on overflow so WGC never blocks or stalls the compositor.
const FRAME_CHANNEL_CAPACITY: usize = 3;

/// RAII closer ensuring every acquired `Direct3D11CaptureFrame` returns its slot to the
/// WGC frame pool immediately on all exit paths.
struct FrameCloseGuard(Direct3D11CaptureFrame);

impl Drop for FrameCloseGuard {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}

/// RAII rollback guard for `WgcCaptureBackend::start()` so every created WinRT capture
/// object and registered event token is cleanly torn down on any early error return.
struct WgcStartRollback {
    item: Option<GraphicsCaptureItem>,
    closed_token: Option<i64>,
    frame_pool: Option<Direct3D11CaptureFramePool>,
    frame_arrived_token: Option<i64>,
    session: Option<GraphicsCaptureSession>,
}

impl WgcStartRollback {
    fn new(item: GraphicsCaptureItem) -> Self {
        Self {
            item: Some(item),
            closed_token: None,
            frame_pool: None,
            frame_arrived_token: None,
            session: None,
        }
    }
}

impl Drop for WgcStartRollback {
    fn drop(&mut self) {
        if let (Some(pool), Some(token)) = (&self.frame_pool, self.frame_arrived_token) {
            let _ = pool.RemoveFrameArrived(token);
        }
        if let (Some(item), Some(token)) = (&self.item, self.closed_token) {
            let _ = item.RemoveClosed(token);
        }
        if let Some(session) = &self.session {
            let _ = session.Close();
        }
        if let Some(pool) = &self.frame_pool {
            let _ = pool.Close();
        }
    }
}

/// Serialized callback state preventing concurrent `CreateFreeThreaded` `FrameArrived`
/// invocations from racing on `pool.Recreate(...)` or pushing out-of-order timestamps.
struct FrameCallbackState {
    last_size: SizeInt32,
}

struct ActiveWgcSession {
    item: GraphicsCaptureItem,
    closed_token: i64,
    frame_pool: Direct3D11CaptureFramePool,
    frame_arrived_token: i64,
    session: GraphicsCaptureSession,
    rx: Receiver<CapturedFrame>,
    _winrt_guard: WinRtGuard,
}

impl ActiveWgcSession {
    fn shutdown(self) {
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
        // Dropping `self.rx`, `self.session`, `self.frame_pool`, `self.item`, and
        // `_winrt_guard` completes cleanup in order.
    }
}

/// Zero-copy Windows Graphics Capture backend backed by Direct3D 11.
pub struct WgcCaptureBackend {
    d3d11: Arc<D3D11CaptureDevice>,
    running: Arc<AtomicBool>,
    target_closed: Arc<AtomicBool>,
    dropped_frames: Arc<AtomicU64>,
    current_target_name: Arc<Mutex<Option<String>>>,
    active: Option<ActiveWgcSession>,
}

// SAFETY: All WinRT capture objects (`GraphicsCaptureItem`, `Direct3D11CaptureFramePool`,
// `GraphicsCaptureSession`) are declared `Send + Sync` by `windows`, `D3D11CaptureDevice`
// is multithread-protected, and `WinRtGuard` validates thread identity before calling
// `RoUninitialize`.
unsafe impl Send for WgcCaptureBackend {}

impl WgcCaptureBackend {
    /// Create a new WGC backend with its own multithread-protected hardware D3D11 device.
    ///
    /// Call [`Self::d3d11_device`] to retrieve the shared [`D3D11DeviceHandle`] and pass it
    /// to `cliprs-encoder` for zero-copy hardware encoding.
    pub fn new() -> Result<Self> {
        let d3d11 = Arc::new(D3D11CaptureDevice::new()?);
        Ok(Self::from_d3d11(d3d11))
    }

    /// Create a WGC backend sharing an externally owned [`D3D11DeviceHandle`].
    pub fn with_device(handle: D3D11DeviceHandle) -> Result<Self> {
        let d3d11 = Arc::new(D3D11CaptureDevice::from_handle(handle)?);
        Ok(Self::from_d3d11(d3d11))
    }

    fn from_d3d11(d3d11: Arc<D3D11CaptureDevice>) -> Self {
        Self {
            d3d11,
            running: Arc::new(AtomicBool::new(false)),
            target_closed: Arc::new(AtomicBool::new(false)),
            dropped_frames: Arc::new(AtomicU64::new(0)),
            current_target_name: Arc::new(Mutex::new(None)),
            active: None,
        }
    }

    /// Expose the underlying hardware D3D11 device handle so `cliprs-encoder` can encode
    /// captured `ID3D11Texture2D` frames without GPU-to-CPU-to-GPU copies.
    pub fn d3d11_device(&self) -> Option<D3D11DeviceHandle> {
        Some(self.d3d11.handle())
    }

    /// Total frames dropped due to downstream encoder backpressure during the current run.
    pub fn dropped_frame_count(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// Returns `true` if the captured window closed while capture was active.
    pub fn target_closed(&self) -> bool {
        self.target_closed.load(Ordering::Acquire)
    }

    fn resolve_capture_item(
        &self,
        config: &CaptureConfig,
    ) -> Result<(GraphicsCaptureItem, String)> {
        match &config.target {
            CaptureTarget::AutoGame => {
                // Capture the detected game's own window (`CreateForWindow`) so Alt-Tabbing to
                // Discord/Chrome/Cliprs keeps recording the game window in the background instead
                // of leaking the desktop or other apps. Fall back to the hosting monitor only if
                // `CreateForWindow` fails for that window (e.g. restricted/anti-cheat HWND).
                if let Some(game) = detect_active_game(&config.game_process_allowlist) {
                    let hwnd = HWND(game.hwnd as *mut c_void);
                    let label = if game.game_tag.is_empty() {
                        "Game".to_string()
                    } else {
                        game.game_tag.clone()
                    };
                    match create_item_for_window(hwnd) {
                        Ok(item) => {
                            return Ok((item, label));
                        }
                        Err(err) => {
                            tracing::warn!(
                                hwnd = game.hwnd,
                                game = %label,
                                error = %err,
                                "CreateForWindow failed for detected game; falling back to hosting monitor"
                            );
                        }
                    }
                    let hmon = monitor_for_window(hwnd).or_else(|| primary_monitor().ok());
                    if let Some(hmon) = hmon {
                        if let Ok(item) = create_item_for_monitor(hmon) {
                            let mon_label = if game.game_tag.is_empty() {
                                monitor_label(hmon)
                            } else {
                                game.game_tag
                            };
                            return Ok((item, mon_label));
                        }
                    }
                }
                let hmon = primary_monitor()?;
                let item = create_item_for_monitor(hmon)?;
                Ok((item, monitor_label(hmon)))
            }
            CaptureTarget::WindowHwnd(raw) => {
                if *raw == 0 {
                    return Err(ClipError::InvalidArgument(
                        "CaptureTarget::WindowHwnd(0) is not a valid window handle".to_string(),
                    ));
                }
                let hwnd = HWND(*raw as *mut c_void);
                if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                    return Err(ClipError::Capture(format!(
                        "window handle 0x{:x} is no longer valid",
                        *raw
                    )));
                }
                let item = create_item_for_window(hwnd)?;
                let label = inspect_window(hwnd, &config.game_process_allowlist)
                    .map(|(info, _)| info.game_tag)
                    .filter(|s| !s.is_empty())
                    .or_else(|| item.DisplayName().ok().map(|s| s.to_string_lossy()))
                    .unwrap_or_else(|| format!("Window 0x{:x}", *raw));
                Ok((item, label))
            }
            CaptureTarget::PrimaryMonitor => {
                let hmon = primary_monitor()?;
                let item = create_item_for_monitor(hmon)?;
                Ok((item, monitor_label(hmon)))
            }
            CaptureTarget::MonitorIndex(index) => {
                let (hmon, info) = monitor_by_index(*index)?;
                let item = create_item_for_monitor(hmon)?;
                let label = if info.is_primary {
                    "Desktop (Primary)".to_string()
                } else if !info.name.is_empty() {
                    format!("Desktop ({})", info.name)
                } else {
                    format!("Monitor {}", index)
                };
                Ok((item, label))
            }
            CaptureTarget::TestPattern => Err(ClipError::InvalidArgument(
                "CaptureTarget::TestPattern must use SyntheticCaptureBackend, not WgcCaptureBackend"
                    .to_string(),
            )),
        }
    }
}

impl CaptureBackend for WgcCaptureBackend {
    fn name(&self) -> &str {
        "wgc-d3d11"
    }

    fn start(&mut self, config: &CaptureConfig) -> Result<()> {
        config.validate()?;

        if self.active.is_some() {
            self.stop()?;
        }

        let winrt_guard = WinRtGuard::initialize_mta()?;

        let supported = GraphicsCaptureSession::IsSupported().unwrap_or(false);
        if !supported {
            return Err(ClipError::PlatformUnsupported(
                "Windows Graphics Capture is not supported on this OS version (requires Windows 10 1903+)"
                    .to_string(),
            ));
        }

        let (item, target_name) = self.resolve_capture_item(config)?;
        let initial_size = item.Size()?;
        if initial_size.Width <= 0 || initial_size.Height <= 0 {
            return Err(ClipError::Capture(format!(
                "capture target '{}' reported empty size {}x{}",
                target_name, initial_size.Width, initial_size.Height
            )));
        }

        let mut rollback = WgcStartRollback::new(item);

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            self.d3d11.winrt_device(),
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            WGC_FRAME_POOL_BUFFERS,
            initial_size,
        )?;
        rollback.frame_pool = Some(frame_pool);

        let session = {
            let pool = rollback
                .frame_pool
                .as_ref()
                .expect("frame_pool just initialized");
            let item_ref = rollback.item.as_ref().expect("item just initialized");
            pool.CreateCaptureSession(item_ref)?
        };

        // Optional Windows 10 2004+ / Windows 11 session settings: ignore E_NOINTERFACE on
        // older Windows builds so capture still runs cleanly everywhere.
        if let Err(err) = session.SetIsCursorCaptureEnabled(config.capture_cursor) {
            tracing::debug!(
                error = %err,
                "SetIsCursorCaptureEnabled not supported on this Windows build"
            );
        }
        if let Err(err) = session.SetIsBorderRequired(config.capture_border) {
            tracing::debug!(
                error = %err,
                "SetIsBorderRequired not supported on this Windows build"
            );
        }
        rollback.session = Some(session);

        let (tx, rx) = bounded::<CapturedFrame>(FRAME_CHANNEL_CAPACITY);
        let rx_drop = rx.clone();

        self.target_closed.store(false, Ordering::Release);
        self.dropped_frames.store(0, Ordering::Relaxed);

        let closed_flag = Arc::clone(&self.target_closed);
        let closed_handler =
            TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                closed_flag.store(true, Ordering::Release);
                Ok(())
            });
        let closed_token = rollback
            .item
            .as_ref()
            .expect("item just initialized")
            .Closed(&closed_handler)?;
        rollback.closed_token = Some(closed_token);

        let d3d11 = Arc::clone(&self.d3d11);
        let running = Arc::clone(&self.running);
        let dropped_frames = Arc::clone(&self.dropped_frames);
        let callback_state = Arc::new(Mutex::new(FrameCallbackState {
            last_size: initial_size,
        }));
        let start_instant = Instant::now();
        let last_timestamp_us = Arc::new(AtomicI64::new(-1));

        let frame_handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
            move |pool_ref, _| {
                if !running.load(Ordering::Acquire) {
                    return Ok(());
                }

                // Serialize concurrent MTA threadpool callbacks so `pool.Recreate`,
                // `last_size`, timestamp generation, and channel ordering never race.
                // Safe against deadlock: `stop()` never locks `callback_state`, and
                // `push_drop_oldest` never blocks.
                let mut state = callback_state.lock();
                if !running.load(Ordering::Acquire) {
                    return Ok(());
                }

                let Some(pool) = pool_ref.as_ref() else {
                    return Ok(());
                };

                let frame = match pool.TryGetNextFrame() {
                    Ok(f) => FrameCloseGuard(f),
                    Err(_) => return Ok(()),
                };

                let content_size = match frame.0.ContentSize() {
                    Ok(sz) => sz,
                    Err(_) => return Ok(()),
                };
                if content_size.Width <= 0 || content_size.Height <= 0 {
                    return Ok(());
                }

                // Handle dynamic window/display resize by recreating the frame pool to
                // match the new content bounds.
                if state.last_size.Width != content_size.Width
                    || state.last_size.Height != content_size.Height
                {
                    drop(frame);
                    tracing::info!(
                        width = content_size.Width,
                        height = content_size.Height,
                        "WGC target resized; recreating Direct3D11CaptureFramePool"
                    );
                    match pool.Recreate(
                        d3d11.winrt_device(),
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        WGC_FRAME_POOL_BUFFERS,
                        content_size,
                    ) {
                        Ok(()) => {
                            state.last_size = content_size;
                        }
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "failed to recreate WGC frame pool after resize"
                            );
                        }
                    }
                    return Ok(());
                }

                let surface = match frame.0.Surface() {
                    Ok(s) => s,
                    Err(err) => {
                        tracing::debug!(error = %err, "failed to get WGC frame surface");
                        return Ok(());
                    }
                };
                let access: IDirect3DDxgiInterfaceAccess = match surface.cast() {
                    Ok(a) => a,
                    Err(err) => {
                        tracing::debug!(error = %err, "failed to cast surface to DXGI interop");
                        return Ok(());
                    }
                };
                let src_tex: ID3D11Texture2D = match unsafe { access.GetInterface() } {
                    Ok(t) => t,
                    Err(err) => {
                        tracing::debug!(error = %err, "failed to obtain ID3D11Texture2D from WGC");
                        return Ok(());
                    }
                };

                // GPU-only copy into a dedicated texture so the WGC frame pool slot can be
                // released immediately without stalling WGC or touching CPU memory.
                let (dst_tex, width, height) = match d3d11.copy_surface_to_gpu_texture(&src_tex) {
                    Ok(copied) => copied,
                    Err(err) => {
                        tracing::warn!(error = %err, "GPU CopyResource failed for WGC frame");
                        return Ok(());
                    }
                };

                // Release WGC surface & close frame before queueing downstream.
                drop(src_tex);
                drop(access);
                drop(surface);
                drop(frame);

                let raw_us = Instant::now()
                    .saturating_duration_since(start_instant)
                    .as_micros()
                    .min(i64::MAX as u128) as i64;
                let timestamp_us = next_monotonic_timestamp(&last_timestamp_us, raw_us);

                let captured = CapturedFrame {
                    timestamp_us,
                    width,
                    height,
                    payload: FramePayload::D3D11Texture(D3D11TextureHandle::new(dst_tex)),
                };

                push_drop_oldest(
                    &tx,
                    &rx_drop,
                    captured,
                    &dropped_frames,
                    FRAME_CHANNEL_CAPACITY,
                );
                Ok(())
            },
        );

        let frame_arrived_token = rollback
            .frame_pool
            .as_ref()
            .expect("frame_pool just initialized")
            .FrameArrived(&frame_handler)?;
        rollback.frame_arrived_token = Some(frame_arrived_token);

        // Enable callbacks right before `StartCapture` so the first frame is not dropped;
        // if `StartCapture` fails, reset `running` and let `rollback` tear everything down.
        self.running.store(true, Ordering::Release);
        if let Err(err) = rollback
            .session
            .as_ref()
            .expect("session just initialized")
            .StartCapture()
        {
            self.running.store(false, Ordering::Release);
            return Err(err.into());
        }

        // Disarm rollback by moving all owned handles into `ActiveWgcSession`.
        let active = ActiveWgcSession {
            item: rollback.item.take().expect("item present"),
            closed_token: rollback.closed_token.take().expect("closed_token present"),
            frame_pool: rollback.frame_pool.take().expect("frame_pool present"),
            frame_arrived_token: rollback
                .frame_arrived_token
                .take()
                .expect("frame_arrived_token present"),
            session: rollback.session.take().expect("session present"),
            rx,
            _winrt_guard: winrt_guard,
        };
        *self.current_target_name.lock() = Some(target_name.clone());
        self.active = Some(active);

        tracing::info!(
            backend = self.name(),
            target = %target_name,
            width = initial_size.Width,
            height = initial_size.Height,
            cursor = config.capture_cursor,
            border = config.capture_border,
            "started Windows Graphics Capture session"
        );

        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        let Some(active) = &self.active else {
            return Err(ClipError::Capture(
                "WGC capture backend is not running".to_string(),
            ));
        };

        match active.rx.recv_timeout(timeout) {
            Ok(frame) => Ok(Some(frame)),
            Err(RecvTimeoutError::Timeout) => {
                if self.target_closed.load(Ordering::Acquire) {
                    let _ = self.stop();
                    return Err(ClipError::Capture(
                        "captured target window was closed".to_string(),
                    ));
                }
                Ok(None)
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = self.stop();
                Err(ClipError::ChannelClosed(
                    "WGC capture frame channel disconnected".to_string(),
                ))
            }
        }
    }

    fn stop(&mut self) -> Result<()> {
        self.running.store(false, Ordering::Release);
        if let Some(active) = self.active.take() {
            active.shutdown();
            tracing::info!(
                backend = self.name(),
                dropped_frames = self.dropped_frames.load(Ordering::Relaxed),
                "stopped Windows Graphics Capture session"
            );
        }
        *self.current_target_name.lock() = None;
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire) && self.active.is_some()
    }

    fn current_target_name(&self) -> Option<String> {
        self.current_target_name.lock().clone()
    }
}

impl Drop for WgcCaptureBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(cliprs_wgc_exception_guard)]
unsafe extern "system" {
    fn cliprs_wgc_create_for_window(
        interop: *mut c_void,
        window: HWND,
        riid: *const windows_core::GUID,
        result: *mut *mut c_void,
    ) -> windows_core::HRESULT;
    fn cliprs_wgc_create_for_monitor(
        interop: *mut c_void,
        monitor: HMONITOR,
        riid: *const windows_core::GUID,
        result: *mut *mut c_void,
    ) -> windows_core::HRESULT;
}

/// Build the contextual error surfaced when `IGraphicsCaptureItemInterop` cannot create a capture
/// item. Shared by the guarded and unguarded build paths so both report the target and HRESULT.
fn capture_item_creation_error(target: &str, err: windows_core::Error) -> ClipError {
    ClipError::Capture(capture_item_creation_message(
        target,
        &err.to_string(),
        cfg!(cliprs_wgc_exception_guard),
    ))
}

/// Format the capture-item error, appending the Windows-update hint only on builds that use the
/// C++ exception guard (i.e. native Windows hosts). Cross-compiled check builds take the direct
/// interop path and must not claim the guard is active.
fn capture_item_creation_message(target: &str, detail: &str, guarded: bool) -> String {
    let mut message = format!(
        "Windows Graphics Capture could not create a capture item for the {target}: {detail}"
    );
    if guarded {
        message.push_str(
            ". On older Windows 10 builds, install the latest cumulative update if this persists; \
             affected builds can throw a native exception instead of returning an error",
        );
    }
    message
}

#[cfg(cliprs_wgc_exception_guard)]
fn create_item_for_window(hwnd: HWND) -> Result<GraphicsCaptureItem> {
    let interop: IGraphicsCaptureItemInterop =
        windows_core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let mut raw = std::ptr::null_mut();
    let hr = unsafe {
        cliprs_wgc_create_for_window(interop.as_raw(), hwnd, &GraphicsCaptureItem::IID, &mut raw)
    };
    hr.ok()
        .map_err(|err| capture_item_creation_error("window", err))?;
    unsafe { windows_core::imp::from_abi(raw) }
        .map_err(|err| capture_item_creation_error("window", err))
}

#[cfg(cliprs_wgc_exception_guard)]
fn create_item_for_monitor(hmon: HMONITOR) -> Result<GraphicsCaptureItem> {
    let interop: IGraphicsCaptureItemInterop =
        windows_core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let mut raw = std::ptr::null_mut();
    let hr = unsafe {
        cliprs_wgc_create_for_monitor(interop.as_raw(), hmon, &GraphicsCaptureItem::IID, &mut raw)
    };
    hr.ok()
        .map_err(|err| capture_item_creation_error("monitor", err))?;
    unsafe { windows_core::imp::from_abi(raw) }
        .map_err(|err| capture_item_creation_error("monitor", err))
}

#[cfg(not(cliprs_wgc_exception_guard))]
fn create_item_for_window(hwnd: HWND) -> Result<GraphicsCaptureItem> {
    let interop: IGraphicsCaptureItemInterop =
        windows_core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
        .map_err(|err| capture_item_creation_error("window", err))?;
    Ok(item)
}

#[cfg(not(cliprs_wgc_exception_guard))]
fn create_item_for_monitor(hmon: HMONITOR) -> Result<GraphicsCaptureItem> {
    let interop: IGraphicsCaptureItemInterop =
        windows_core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(hmon) }
        .map_err(|err| capture_item_creation_error("monitor", err))?;
    Ok(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_item_creation_error_is_contextual() {
        let err = windows_core::Error::from_hresult(windows_core::HRESULT(0x8007_0032u32 as i32));
        let mapped = capture_item_creation_error("monitor", err);
        let message = mapped.to_string();
        assert!(message.contains("capture item for the monitor"));
        assert!(message.contains("0x80070032"));
        #[cfg(cliprs_wgc_exception_guard)]
        assert!(message.contains("cumulative update"));
    }

    #[test]
    fn exception_guard_hint_is_only_added_on_guarded_builds() {
        let guarded = capture_item_creation_message("window", "0x80070032", true);
        assert!(guarded.contains("cumulative update"));
        let direct = capture_item_creation_message("window", "0x80070032", false);
        assert!(!direct.contains("cumulative update"));
        assert!(direct.contains("capture item for the window"));
    }
}
