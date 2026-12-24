//! Windows-native screen and game capture backend powered by Direct3D 11 and
//! Windows Graphics Capture (WGC).

pub mod d3d11;
pub mod detector;
pub mod wgc;

pub use d3d11::D3D11CaptureDevice;
pub use detector::{
    detect_active_game, enumerate_monitors, enumerate_windows, foreground_window_id,
    is_game_process_alive, monitor_by_index, primary_monitor,
};
pub use wgc::WgcCaptureBackend;

use std::thread::{self, ThreadId};

use cliprs_common::Result;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

/// RAII guard for WinRT apartment initialization on the owning thread.
///
/// Tolerates `RPC_E_CHANGED_MODE` (when the host thread already initialized STA, e.g. a
/// desktop GUI thread) and only calls `RoUninitialize` on the exact thread that called
/// `RoInitialize`.
pub(crate) struct WinRtGuard {
    should_uninit: bool,
    init_thread: ThreadId,
}

impl WinRtGuard {
    pub(crate) fn initialize_mta() -> Result<Self> {
        let should_uninit = match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
            Ok(()) => true,
            Err(err) if err.code() == RPC_E_CHANGED_MODE => false,
            Err(err) => return Err(err.into()),
        };

        Ok(Self {
            should_uninit,
            init_thread: thread::current().id(),
        })
    }
}

impl Drop for WinRtGuard {
    fn drop(&mut self) {
        if self.should_uninit && thread::current().id() == self.init_thread {
            unsafe {
                RoUninitialize();
            }
        }
    }
}
