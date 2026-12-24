//! Win32 game window auto-detection, window enumeration, and monitor discovery.
//!
//! Queries native Win32/DWM attributes (`GetForegroundWindow`, `DWMWA_EXTENDED_FRAME_BOUNDS`,
//! `DWMWA_CLOAKED`, `GetMonitorInfoW`, `GetWindowLongPtrW`, `QueryFullProcessImageNameW`)
//! and delegates classification to the pure-Rust rules in [`crate::detector_logic`].

use std::ffi::c_void;
use std::mem::size_of;

use cliprs_common::{ClipError, Result};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HWND, LPARAM, POINT, RECT, STILL_ACTIVE,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, GWL_EXSTYLE,
    GWL_STYLE, MONITORINFOF_PRIMARY,
};
use windows_core::{BOOL, PWSTR};

use crate::detector_logic::{
    classify_window, extract_process_basename, format_game_tag, CapturedWindowInfo, MonitorInfo,
    WindowClassification, WindowRect, WindowStyleFlags,
};

/// RAII wrapper ensuring Win32 process handles are always closed.
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn open_process_limited(pid: u32) -> Option<Self> {
        if pid == 0 {
            return None;
        }
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        if handle.is_invalid() {
            None
        } else {
            Some(Self(handle))
        }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// Returns `true` when the previously detected game window or process is still alive
/// (even if minimized or unfocused after Alt-Tab).
pub fn is_game_process_alive(pid: u32, hwnd: isize) -> bool {
    if hwnd != 0 {
        let handle = HWND(hwnd as *mut c_void);
        if unsafe { IsWindow(Some(handle)) }.as_bool() {
            return true;
        }
    }
    if pid == 0 {
        return false;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) };
    match handle {
        Ok(h) if !h.is_invalid() => {
            let owned = OwnedHandle(h);
            let mut exit_code: u32 = 0;
            if unsafe { GetExitCodeProcess(owned.0, &mut exit_code) }.is_ok() {
                exit_code == STILL_ACTIVE.0 as u32
            } else {
                false
            }
        }
        Ok(_) => false,
        // Anti-cheat / elevated processes can deny query access while still running.
        Err(err) => err.code() == ERROR_ACCESS_DENIED.to_hresult(),
    }
}

/// Returns the current foreground window `HWND` as `isize` via a single cheap
/// `GetForegroundWindow` call, or `None` when there is no foreground window. Pollers use
/// this to skip expensive full window inspection while the foreground window is unchanged.
pub fn foreground_window_id() -> Option<isize> {
    let fg = unsafe { GetForegroundWindow() };
    (!fg.is_invalid()).then_some(fg.0 as isize)
}

/// Detect the currently focused fullscreen, borderless-fullscreen, or allowlisted game
/// window. Returns `None` if no qualifying game window is active (callers should fall back
/// to the primary monitor).
pub fn detect_active_game(allowlist: &[String]) -> Option<CapturedWindowInfo> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_invalid() {
        return None;
    }

    let (info, classification) = inspect_window(fg, allowlist)?;
    (classification.is_auto_game_candidate()
        && (info.is_allowlisted || !crate::detector_logic::is_launcher(&info.process_name)))
    .then_some(info)
}

/// Enumerate visible, capturable top-level windows (excluding desktop/shell/system
/// windows). Detected fullscreen/borderless/allowlisted games are sorted first.
pub fn enumerate_windows(allowlist: &[String]) -> Vec<CapturedWindowInfo> {
    struct EnumState<'a> {
        allowlist: &'a [String],
        windows: Vec<CapturedWindowInfo>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = unsafe { &mut *(lparam.0 as *mut EnumState<'_>) };
        if let Some((info, classification)) = inspect_window(hwnd, state.allowlist) {
            let include = classification != WindowClassification::Excluded
                && (classification.is_auto_game_candidate() || !info.title.trim().is_empty());
            if include {
                state.windows.push(info);
            }
        }
        BOOL(1)
    }

    let mut state = EnumState {
        allowlist,
        windows: Vec::new(),
    };

    let _ = unsafe {
        EnumWindows(
            Some(enum_proc),
            LPARAM((&mut state as *mut EnumState<'_>) as isize),
        )
    };

    state.windows.sort_by(|a, b| {
        let a_priority = u8::from(a.is_fullscreen || a.is_allowlisted);
        let b_priority = u8::from(b.is_fullscreen || b.is_allowlisted);
        b_priority.cmp(&a_priority).then_with(|| {
            a.game_tag
                .to_ascii_lowercase()
                .cmp(&b.game_tag.to_ascii_lowercase())
        })
    });

    state.windows
}

/// Inspect a specific `HWND` and classify it against its hosting monitor.
pub fn inspect_window(
    hwnd: HWND,
    allowlist: &[String],
) -> Option<(CapturedWindowInfo, WindowClassification)> {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return None;
    }

    let is_visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    let is_minimized = unsafe { IsIconic(hwnd) }.as_bool();
    let is_cloaked = is_window_cloaked(hwnd);

    let rect = window_bounds(hwnd)?;
    let (monitor_rect, work_rect) =
        monitor_bounds_for_window(hwnd).unwrap_or((WindowRect::default(), WindowRect::default()));

    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    let flags = WindowStyleFlags {
        style,
        ex_style,
        is_visible,
        is_minimized,
        is_cloaked,
    };

    let title = read_window_text(hwnd);
    let class_name = read_class_name(hwnd);

    let mut pid: u32 = 0;
    let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let path = read_process_path(pid).unwrap_or_default();
    let process_name = extract_process_basename(&path);

    let classification = classify_window(
        &class_name,
        &process_name,
        rect,
        monitor_rect,
        work_rect,
        flags,
        allowlist,
    );

    let classification = crate::detector_logic::refine_windows_classification(
        classification,
        &process_name,
        &class_name,
        &title,
        &path,
    );
    let game_tag = format_game_tag(&title, &process_name);
    let is_borderless = classification == WindowClassification::BorderlessFullscreen;
    let is_fullscreen = matches!(
        classification,
        WindowClassification::Fullscreen | WindowClassification::BorderlessFullscreen
    );
    let is_allowlisted = classification == WindowClassification::AllowlistedWindow
        || crate::detector_logic::is_process_allowlisted(&process_name, allowlist);

    let info = CapturedWindowInfo {
        hwnd: hwnd.0 as isize,
        pid,
        title,
        class_name,
        process_name,
        game_tag,
        rect,
        is_fullscreen,
        is_borderless,
        is_allowlisted,
    };

    Some((info, classification))
}

/// Enumerate all active display monitors, ordered with the primary monitor at index 0
/// followed by remaining monitors left-to-right, top-to-bottom.
pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    unsafe extern "system" fn monitor_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<MonitorInfo>) };
        if let Some(info) = query_monitor_info(hmon, list.len()) {
            list.push(info);
        }
        BOOL(1)
    }

    let mut monitors: Vec<MonitorInfo> = Vec::new();
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(monitor_proc),
            LPARAM((&mut monitors as *mut Vec<MonitorInfo>) as isize),
        )
    };

    monitors.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.rect.left.cmp(&b.rect.left))
            .then_with(|| a.rect.top.cmp(&b.rect.top))
    });

    for (idx, mon) in monitors.iter_mut().enumerate() {
        mon.index = idx;
    }

    monitors
}

/// Retrieve the primary display monitor handle via `MonitorFromPoint(MONITOR_DEFAULTTOPRIMARY)`.
pub fn primary_monitor() -> Result<HMONITOR> {
    let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    if hmon.is_invalid() {
        return Err(ClipError::Capture(
            "failed to locate primary display monitor".to_string(),
        ));
    }
    Ok(hmon)
}

/// Retrieve a monitor handle and metadata by zero-based index (matching [`enumerate_monitors`]).
pub fn monitor_by_index(index: usize) -> Result<(HMONITOR, MonitorInfo)> {
    let monitors = enumerate_monitors();
    let info = monitors.into_iter().nth(index).ok_or_else(|| {
        ClipError::Capture(format!(
            "monitor index {index} out of range (no such display attached)"
        ))
    })?;
    let hmon = HMONITOR(info.handle as *mut c_void);
    if hmon.is_invalid() {
        return Err(ClipError::Capture(format!(
            "monitor index {index} returned an invalid HMONITOR handle"
        )));
    }
    Ok((hmon, info))
}

/// Retrieve the display monitor hosting `hwnd`, falling back to the nearest monitor.
pub fn monitor_for_window(hwnd: HWND) -> Option<HMONITOR> {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return None;
    }
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    (!hmon.is_invalid()).then_some(hmon)
}

/// Human-readable display label for a monitor handle.
pub fn monitor_label(hmon: HMONITOR) -> String {
    match query_monitor_info(hmon, 0) {
        Some(info) if info.is_primary => "Desktop (Primary)".to_string(),
        Some(info) if !info.name.is_empty() => format!("Desktop ({})", info.name),
        _ => "Desktop".to_string(),
    }
}

fn query_monitor_info(hmon: HMONITOR, index: usize) -> Option<MonitorInfo> {
    if hmon.is_invalid() {
        return None;
    }
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut MONITORINFO) };
    if !ok.as_bool() {
        return None;
    }

    let name_end = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    let name = String::from_utf16_lossy(&info.szDevice[..name_end]);
    let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;

    Some(MonitorInfo {
        index,
        handle: hmon.0 as isize,
        name,
        rect: rect_from_win32(info.monitorInfo.rcMonitor),
        work_rect: rect_from_win32(info.monitorInfo.rcWork),
        is_primary,
    })
}

fn window_bounds(hwnd: HWND) -> Option<WindowRect> {
    let mut dwm_rect = RECT::default();
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut dwm_rect as *mut RECT).cast::<c_void>(),
            size_of::<RECT>() as u32,
        )
    };
    if dwm_ok.is_ok() {
        let parsed = rect_from_win32(dwm_rect);
        if !parsed.is_empty() {
            return Some(parsed);
        }
    }

    let mut raw_rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut raw_rect) }.ok()?;
    Some(rect_from_win32(raw_rect))
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    res.is_ok() && cloaked != 0
}

fn monitor_bounds_for_window(hwnd: HWND) -> Option<(WindowRect, WindowRect)> {
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if hmon.is_invalid() {
        return None;
    }
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        return None;
    }
    Some((rect_from_win32(mi.rcMonitor), rect_from_win32(mi.rcWork)))
}

fn read_window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

fn read_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

fn read_process_path(pid: u32) -> Option<String> {
    let handle = OwnedHandle::open_process_limited(pid)?;
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            handle.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    Some(full)
}

const fn rect_from_win32(r: RECT) -> WindowRect {
    WindowRect::new(r.left, r.top, r.right, r.bottom)
}
