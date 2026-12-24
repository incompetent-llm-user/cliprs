//! GPU device-loss diagnostics and early-warning mitigation for the egui-wgpu
//! crash-on-idle bug.
//!
//! ## Background
//!
//! egui-wgpu 0.38.1 panics in `Renderer::update_buffers` ("Failed to create staging
//! buffer for index/vertex data", `renderer.rs`) when `wgpu::Queue::write_buffer_with`
//! returns `None`. That happens once the wgpu device has been lost (driver reset/TDR,
//! OOM, …): `wgpu-core` marks the device invalid and every staging-buffer allocation
//! fails. egui-wgpu panics instead of recovering — upstream issue
//! [emilk/egui#8450](https://github.com/emilk/egui/issues/8450), fixed by
//! [PR #8452](https://github.com/emilk/egui/pull/8452) on `main` but **not yet
//! contained in any released egui version** (0.38.1 is the latest release at the
//! time of writing).
//!
//! ## What this module does
//!
//! 1. Installs a wgpu **uncaptured error handler** and a **device-lost callback** on
//!    the device that eframe/egui-wgpu created, logging validation errors, OOM
//!    events and device loss (with reason) to `cliprs.log` via `tracing`.
//! 2. Records the events in process-global state so the panic hook
//!    ([`crate::logging`]) can embed the GPU device state in the crash report and
//!    [`crate::ui`] can initiate a clean shutdown before egui-wgpu panics on the
//!    dead device.
//! 3. Configures the GUI's wgpu adapter preference ([`prefer_dx12_adapter`]):
//!    on Windows, prefer a DX12 adapter of the same device class over Vulkan.
//!    The reported crash happened on the Vulkan backend, and upstream reports
//!    device loss on Vulkan while DX12 is reliable for the same hardware. The
//!    preference only reorders adapters that wgpu already enumerated; if DX12 is
//!    unavailable, Vulkan/GL still fall back normally (and `WGPU_BACKEND` always
//!    wins when set).
//!
//! The device-lost callback distinguishes [`wgpu::DeviceLostReason::Unknown`]
//! (genuine loss: driver reset, OOM) from [`wgpu::DeviceLostReason::Destroyed`]
//! (fires during *normal* teardown when the device is dropped — must not trigger
//! the crash mitigation path).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

/// Re-exported wgpu (30.x) via eframe, so we do not need a direct `wgpu` dependency.
use eframe::wgpu;

/// Set when the wgpu device was genuinely lost (`DeviceLostReason::Unknown`).
static DEVICE_LOST: AtomicBool = AtomicBool::new(false);
/// Human-readable detail of the device loss (reason + driver message).
static DEVICE_LOST_DETAIL: Mutex<Option<String>> = Mutex::new(None);
/// Number of uncaptured wgpu errors observed since startup.
static UNCAPTURED_ERROR_COUNT: AtomicU64 = AtomicU64::new(0);
/// Description of the most recent uncaptured wgpu error.
static LAST_UNCAPTURED_ERROR: Mutex<Option<String>> = Mutex::new(None);
/// Adapter / driver description recorded at install time.
static DEVICE_INFO: Mutex<Option<String>> = Mutex::new(None);

/// Point-in-time copy of the GPU diagnostic state, used by the panic hook and by
/// the post-`run_native` dialog in [`crate::ui::run_gui`].
#[derive(Debug, Clone, Default)]
pub struct GpuDiagnosticsSnapshot {
    /// Whether the wgpu device was genuinely lost.
    pub device_lost: bool,
    /// Reason + message recorded by the device-lost callback.
    pub device_lost_detail: Option<String>,
    /// Total uncaptured wgpu errors observed.
    pub uncaptured_error_count: u64,
    /// Most recent uncaptured wgpu error description.
    pub last_uncaptured_error: Option<String>,
    /// Adapter / driver description recorded at install time.
    pub device_info: Option<String>,
}

/// Returns `true` once the wgpu device has been genuinely lost.
pub fn is_device_lost() -> bool {
    DEVICE_LOST.load(Ordering::Acquire)
}

/// Copy the current GPU diagnostic state.
pub fn snapshot() -> GpuDiagnosticsSnapshot {
    GpuDiagnosticsSnapshot {
        device_lost: is_device_lost(),
        device_lost_detail: DEVICE_LOST_DETAIL.lock().clone(),
        uncaptured_error_count: UNCAPTURED_ERROR_COUNT.load(Ordering::Relaxed),
        last_uncaptured_error: LAST_UNCAPTURED_ERROR.lock().clone(),
        device_info: DEVICE_INFO.lock().clone(),
    }
}

/// One enumerated adapter reduced to the fields that drive GUI adapter preference.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy)]
struct AdapterCandidate {
    backend: wgpu::Backend,
    device_type: wgpu::DeviceType,
    surface_supported: bool,
}

/// Rank a surface-compatible adapter for the GUI renderer (lower is better).
///
/// Device class is the primary key so a software DX12 adapter (Microsoft Basic
/// Render Driver / WARP) never beats a real GPU. Within the same class, DX12 wins
/// when `prefer_dx12` is set because the reported `egui-wgpu` device loss happened
/// on Vulkan, and upstream reports Vulkan device loss while DX12 is reliable.
#[cfg(any(target_os = "windows", test))]
fn adapter_rank(candidate: &AdapterCandidate, prefer_dx12: bool) -> Option<(u8, u8)> {
    if !candidate.surface_supported {
        return None;
    }
    let device_rank = match candidate.device_type {
        wgpu::DeviceType::DiscreteGpu => 0,
        wgpu::DeviceType::IntegratedGpu => 1,
        wgpu::DeviceType::VirtualGpu => 2,
        wgpu::DeviceType::Cpu => 3,
        wgpu::DeviceType::Other => 4,
    };
    let backend_rank = if prefer_dx12 && candidate.backend == wgpu::Backend::Dx12 {
        0
    } else {
        1
    };
    Some((device_rank, backend_rank))
}

/// Pick the best surface-compatible adapter index, preserving enumeration order
/// as the tie-breaker. Returns `None` when no enumerated adapter can present to
/// the GUI surface.
#[cfg(any(target_os = "windows", test))]
fn select_preferred_adapter(candidates: &[AdapterCandidate], prefer_dx12: bool) -> Option<usize> {
    candidates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            adapter_rank(candidate, prefer_dx12).map(|rank| (rank, index))
        })
        .min()
        .map(|(_, index)| index)
}

/// Prefer a DX12 adapter for the GUI renderer on Windows.
///
/// The crash report for emilk/egui#8450 was produced on the Vulkan backend;
/// upstream reports GPU device loss on Vulkan while DX12 is reliable for the same
/// hardware. This installs a `native_adapter_selector` that reorders the adapters
/// wgpu already enumerated (DX12 first within the same device class), so Vulkan
/// and GL remain available as fallbacks when DX12 is absent or cannot present to
/// the window. `WGPU_BACKEND` and `WGPU_POWER_PREF` always win when the user sets
/// them.
pub fn prefer_dx12_adapter(config: &mut eframe::WgpuConfiguration) {
    #[cfg(target_os = "windows")]
    {
        if std::env::var_os("WGPU_BACKEND").is_some()
            || std::env::var_os("WGPU_POWER_PREF").is_some()
        {
            tracing::info!(
                "WGPU_BACKEND/WGPU_POWER_PREF set; keeping the user-selected wgpu adapter policy"
            );
            return;
        }

        let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut config.wgpu_setup else {
            tracing::info!(
                "wgpu setup is externally supplied; GUI adapter preference left unchanged"
            );
            return;
        };
        if setup.native_adapter_selector.is_some() {
            tracing::info!("wgpu adapter selector already set; leaving it unchanged");
            return;
        }

        setup.native_adapter_selector = Some(Arc::new(|adapters, surface| {
            let candidates: Vec<AdapterCandidate> = adapters
                .iter()
                .map(|adapter| {
                    let info = adapter.get_info();
                    AdapterCandidate {
                        backend: info.backend,
                        device_type: info.device_type,
                        surface_supported: surface
                            .is_none_or(|surface| adapter.is_surface_supported(surface)),
                    }
                })
                .collect();
            let index = select_preferred_adapter(&candidates, true).ok_or_else(|| {
                format!(
                    "none of the {} enumerated wgpu adapters supports the GUI surface",
                    adapters.len()
                )
            })?;
            let info = adapters[index].get_info();
            tracing::info!(
                backend = ?info.backend,
                device_type = ?info.device_type,
                name = %info.name,
                driver = %info.driver,
                "selected wgpu adapter for GUI (DX12 preferred on Windows)"
            );
            Ok(adapters[index].clone())
        }));
        tracing::info!("configured GUI wgpu adapter selection to prefer DX12 on Windows");
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = config;
    }
}

/// Format a [`wgpu::Error`] including its source chain for logging.
fn render_wgpu_error(error: &wgpu::Error) -> String {
    let mut rendered = format!("{error}");
    let mut source = std::error::Error::source(error);
    while let Some(err) = source {
        rendered.push_str(&format!(" | caused by: {err}"));
        source = err.source();
    }
    rendered
}

/// Install the wgpu uncaptured error handler and device-lost callback on the
/// device that eframe/egui-wgpu created, and record adapter information.
///
/// Call once during app construction with [`eframe::CreationContext::wgpu_render_state`].
/// Neither eframe nor egui-wgpu 0.38.1 install their own handlers, so this does
/// not clobber existing callbacks. Safe to call again (e.g. tests): handlers are
/// replaced, global state is preserved.
pub fn install(device: &wgpu::Device, adapter: Option<&wgpu::Adapter>, egui_ctx: &egui::Context) {
    if let Some(adapter) = adapter {
        let info = adapter.get_info();
        let description = format!(
            "name={:?} backend={:?} device_type={:?} driver={:?} driver_info={:?} vendor={:#x} device={:#x}",
            info.name, info.backend, info.device_type, info.driver, info.driver_info, info.vendor,
            info.device,
        );
        *DEVICE_INFO.lock() = Some(description.clone());
        tracing::info!(adapter = %description, "wgpu device initialized; GPU diagnostics armed");
    }

    // Log every wgpu error that is not captured by an error scope. Without a
    // handler wgpu's default is to panic on uncaptured errors; logging instead
    // matches the recovery philosophy of upstream PR #8452 and, more
    // importantly, gives us the full error text (the stock egui-wgpu log only
    // records "Dropped frame with error: Validation").
    device.on_uncaptured_error(Arc::new(|error: wgpu::Error| {
        let rendered = render_wgpu_error(&error);
        UNCAPTURED_ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
        *LAST_UNCAPTURED_ERROR.lock() = Some(rendered.clone());
        match error {
            wgpu::Error::OutOfMemory { .. } => {
                tracing::error!(error = %rendered, "wgpu out-of-memory error; device loss may follow (wgpu-core lose_if_oom)");
            }
            wgpu::Error::Validation { .. } => {
                tracing::warn!(error = %rendered, "wgpu validation error (uncaptured)");
            }
            wgpu::Error::Internal { .. } => {
                tracing::error!(error = %rendered, "wgpu internal error (uncaptured)");
            }
        }
    }));

    // Device-lost callback: fires from wgpu-core `Device::lose()` when a hal
    // error (Lost / OutOfMemory / Unexpected) invalidates the device, and with
    // `Destroyed` during normal teardown when the device is dropped.
    let ctx = egui_ctx.clone();
    device.set_device_lost_callback(move |reason: wgpu::DeviceLostReason, message: String| {
        match reason {
            wgpu::DeviceLostReason::Destroyed => {
                // Normal teardown (device dropped while exiting). Not a crash.
                tracing::info!(message = %message, "wgpu device destroyed during shutdown");
            }
            wgpu::DeviceLostReason::Unknown => {
                let detail = format!("reason={reason:?} message={message}");
                DEVICE_LOST.store(true, Ordering::Release);
                *DEVICE_LOST_DETAIL.lock() = Some(detail);
                tracing::error!(
                    reason = ?reason,
                    message = %message,
                    "wgpu GPU device LOST (driver reset/TDR or OOM). egui-wgpu 0.38.1 will panic on the next buffer upload \
                     (upstream emilk/egui#8450, fix PR #8452 unreleased); initiating clean shutdown"
                );
                // Wake the UI thread so `CliprsApp::logic` observes the flag and
                // closes the window before egui-wgpu paints on the dead device.
                ctx.request_repaint();
            }
        }
    });
}

impl GpuDiagnosticsSnapshot {
    /// Build the "GPU diagnostics" section appended to the crash report by the
    /// panic hook. Returns an empty string when no GPU information is available.
    ///
    /// `panic_message` / `panic_location` are used to recognize the signature
    /// egui-wgpu device-loss panic even if the device-lost callback has not
    /// fired (yet) — `write_buffer_with` also returns `None` for plain
    /// validation failures, so the message alone is not proof of device loss.
    pub fn crash_report_section(&self, panic_message: &str, panic_location: &str) -> String {
        let signature_matches = panic_message.contains("Failed to create staging buffer")
            || (panic_location.contains("egui-wgpu") && panic_location.contains("renderer.rs"));

        if !self.device_lost
            && self.uncaptured_error_count == 0
            && self.device_info.is_none()
            && !signature_matches
        {
            return String::new();
        }

        let mut section = String::from("\n=== GPU diagnostics (wgpu / egui-wgpu) ===\n");
        if let Some(info) = &self.device_info {
            section.push_str(&format!("Device      : {info}\n"));
        }
        section.push_str(&format!(
            "Device lost : {}\n",
            if self.device_lost { "YES" } else { "no" }
        ));
        if let Some(detail) = &self.device_lost_detail {
            section.push_str(&format!("Loss detail : {detail}\n"));
        }
        section.push_str(&format!(
            "Uncaptured wgpu errors observed: {}\n",
            self.uncaptured_error_count
        ));
        if let Some(last) = &self.last_uncaptured_error {
            section.push_str(&format!("Last wgpu error: {last}\n"));
        }

        if self.device_lost || signature_matches {
            section.push_str(
                "\nAssessment: this crash is consistent with the known egui-wgpu 0.38.1 \
                 device-loss panic (emilk/egui#8450, fixed by PR #8452 on main, not yet \
                 released). wgpu Queue::write_buffer_with() returns None once the GPU \
                 device is lost and egui-wgpu panics instead of recovering.\n\
                 Typical causes: GPU driver reset/TDR, driver crash, or GPU memory \
                 pressure (the capture/encode pipeline shares the GPU with the GUI).\n\
                 Mitigations: update the GPU driver, reduce capture resolution/fps, and \
                 relaunch cliprs. See ARCHITECTURE.md \"GPU device loss mitigation\".\n",
            );
        }
        section
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_empty_before_install() {
        // NOTE: other tests in this binary may install handlers; only assert
        // structure here, not global state.
        let snap = GpuDiagnosticsSnapshot::default();
        assert!(!snap.device_lost);
        assert_eq!(snap.uncaptured_error_count, 0);
        assert!(snap
            .crash_report_section("unrelated panic", "crates/app/src/main.rs:1:1")
            .is_empty());
    }

    #[test]
    fn crash_report_section_flags_staging_buffer_signature() {
        let snap = GpuDiagnosticsSnapshot {
            device_info: Some("name=\"GPU\" backend=Dx12".to_string()),
            ..Default::default()
        };
        let section = snap.crash_report_section(
            "Failed to create staging buffer for index data. Index count: 20631.",
            "egui-wgpu-0.38.1/src/renderer.rs:1095:17",
        );
        assert!(section.contains("GPU diagnostics"));
        assert!(section.contains("emilk/egui#8450"));
        assert!(section.contains("Device lost : no"));
    }

    #[test]
    fn crash_report_section_reports_device_lost() {
        let snap = GpuDiagnosticsSnapshot {
            device_lost: true,
            device_lost_detail: Some("reason=Unknown message=DXGI_DEVICE_REMOVED".to_string()),
            uncaptured_error_count: 3,
            last_uncaptured_error: Some("Out of Memory".to_string()),
            device_info: None,
        };
        let section = snap.crash_report_section("some other panic", "elsewhere.rs:1:1");
        assert!(section.contains("Device lost : YES"));
        assert!(section.contains("DXGI_DEVICE_REMOVED"));
        assert!(section.contains('3'));
    }

    fn candidate(
        backend: wgpu::Backend,
        device_type: wgpu::DeviceType,
        surface_supported: bool,
    ) -> AdapterCandidate {
        AdapterCandidate {
            backend,
            device_type,
            surface_supported,
        }
    }

    #[test]
    fn adapter_preference_prefers_dx12_within_same_device_class() {
        let candidates = [
            candidate(wgpu::Backend::Vulkan, wgpu::DeviceType::DiscreteGpu, true),
            candidate(wgpu::Backend::Dx12, wgpu::DeviceType::DiscreteGpu, true),
        ];
        assert_eq!(select_preferred_adapter(&candidates, true), Some(1));
        // Without the DX12 preference (non-Windows) enumeration order is preserved.
        assert_eq!(select_preferred_adapter(&candidates, false), Some(0));
    }

    #[test]
    fn adapter_preference_never_picks_software_over_a_gpu() {
        let candidates = [
            candidate(wgpu::Backend::Dx12, wgpu::DeviceType::Cpu, true),
            candidate(wgpu::Backend::Vulkan, wgpu::DeviceType::DiscreteGpu, true),
        ];
        assert_eq!(select_preferred_adapter(&candidates, true), Some(1));
    }

    #[test]
    fn adapter_preference_skips_adapters_that_cannot_present() {
        let candidates = [
            candidate(wgpu::Backend::Dx12, wgpu::DeviceType::DiscreteGpu, false),
            candidate(wgpu::Backend::Vulkan, wgpu::DeviceType::IntegratedGpu, true),
        ];
        assert_eq!(select_preferred_adapter(&candidates, true), Some(1));
        assert_eq!(
            select_preferred_adapter(
                &[candidate(
                    wgpu::Backend::Dx12,
                    wgpu::DeviceType::DiscreteGpu,
                    false
                )],
                true
            ),
            None
        );
    }
}
