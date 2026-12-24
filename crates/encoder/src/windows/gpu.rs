//! DXGI GPU adapter enumeration and PCI vendor detection.
//!
//! Media Foundation hardware encoder MFTs are registered by GPU drivers and can be
//! enumerated by `MFTEnumEx` even when the corresponding GPU is not present in the
//! system (e.g. leftover driver components, driver packages installed for a GPU that
//! was removed, or virtualized environments). Offering those encoders to the user
//! produces confusing choices that always fail at activation time.
//!
//! This module enumerates the actually-present GPUs via DXGI
//! (`CreateDXGIFactory1` -> `EnumAdapters1` -> `GetDesc1`) and exposes their PCI vendor
//! IDs so encoder discovery can gate **NVENC** behind an NVIDIA adapter, **AMF** behind
//! an AMD adapter, and **QuickSync** behind an Intel adapter.

use std::sync::OnceLock;

use cliprs_common::{ClipError, EncoderPreference, Result};
use tracing::{debug, warn};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
};

use crate::EncoderVendor;

/// PCI SIG vendor ID for NVIDIA.
pub const PCI_VENDOR_ID_NVIDIA: u32 = 0x10DE;
/// PCI SIG vendor ID for AMD (modern adapters).
pub const PCI_VENDOR_ID_AMD: u32 = 0x1002;
/// Legacy PCI vendor ID for ATI (pre-AMD adapters, still seen on older parts).
pub const PCI_VENDOR_ID_ATI: u32 = 0x1022;
/// PCI SIG vendor ID for Intel.
pub const PCI_VENDOR_ID_INTEL: u32 = 0x8086;

/// Metadata describing one DXGI adapter present in the system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuAdapterInfo {
    /// Human-readable adapter description (e.g. `"NVIDIA GeForce RTX 3070"`).
    pub name: String,
    /// PCI vendor ID (e.g. `0x10DE` for NVIDIA).
    pub vendor_id: u32,
    /// PCI device ID reported by the driver.
    pub device_id: u32,
    /// Dedicated VRAM in bytes.
    pub dedicated_video_memory: usize,
    /// `true` for software adapters (e.g. Microsoft Basic Render Driver).
    pub is_software: bool,
}

impl GpuAdapterInfo {
    /// Canonical vendor family for this adapter's PCI vendor ID.
    pub fn vendor(&self) -> GpuPciVendor {
        GpuPciVendor::from_pci_id(self.vendor_id)
    }
}

/// GPU vendor families recognized by cliprs hardware encoder gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuPciVendor {
    Nvidia,
    Amd,
    Intel,
    Other,
}

impl GpuPciVendor {
    /// Classify a raw PCI vendor ID into a known vendor family.
    pub fn from_pci_id(vendor_id: u32) -> Self {
        match vendor_id {
            PCI_VENDOR_ID_NVIDIA => Self::Nvidia,
            PCI_VENDOR_ID_AMD | PCI_VENDOR_ID_ATI => Self::Amd,
            PCI_VENDOR_ID_INTEL => Self::Intel,
            _ => Self::Other,
        }
    }
}

/// Snapshot of the GPU vendors physically present in the system.
#[derive(Debug, Clone, Default)]
pub struct GpuVendorPresence {
    /// All adapters reported by DXGI (including software adapters).
    pub adapters: Vec<GpuAdapterInfo>,
    /// `true` when at least one non-software NVIDIA adapter is present.
    pub nvidia: bool,
    /// `true` when at least one non-software AMD/ATI adapter is present.
    pub amd: bool,
    /// `true` when at least one non-software Intel adapter is present.
    pub intel: bool,
    /// `true` when DXGI enumeration failed and the vendor flags above are fail-open
    /// defaults (`true`) so encoder discovery keeps working on broken systems.
    pub detection_failed: bool,
}

impl GpuVendorPresence {
    /// Enumerate present GPUs via DXGI and classify their vendors.
    ///
    /// Software adapters (Microsoft Basic Render Driver / WARP) never count toward
    /// hardware vendor presence. Returns `Err` when the DXGI factory cannot be created.
    pub fn detect() -> Result<Self> {
        // SAFETY: `CreateDXGIFactory1` returns a valid DXGI factory on any Windows
        // system with DXGI 1.1+ (Windows 7+); adapter enumeration is read-only.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }
            .map_err(|e| ClipError::Encoder(format!("CreateDXGIFactory1 failed: {e}")))?;

        let mut presence = Self::default();
        let mut index = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
            index += 1;
            // SAFETY: `adapter` is a valid `IDXGIAdapter1` from `EnumAdapters1`.
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            let name = {
                let len = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                String::from_utf16_lossy(&desc.Description[..len])
            };
            let is_software = desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
            let info = GpuAdapterInfo {
                name,
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                dedicated_video_memory: desc.DedicatedVideoMemory,
                is_software,
            };
            debug!(
                adapter = %info.name,
                vendor_id = format!("{:#06X}", info.vendor_id),
                device_id = format!("{:#06X}", info.device_id),
                is_software,
                "detected DXGI adapter"
            );
            if !is_software {
                match info.vendor() {
                    GpuPciVendor::Nvidia => presence.nvidia = true,
                    GpuPciVendor::Amd => presence.amd = true,
                    GpuPciVendor::Intel => presence.intel = true,
                    GpuPciVendor::Other => {}
                }
            }
            presence.adapters.push(info);
        }
        Ok(presence)
    }

    /// Process-lifetime cached vendor presence.
    ///
    /// Adapter composition is fixed at boot for the vast majority of systems; caching
    /// avoids re-enumerating DXGI on every encoder query. When detection fails, the
    /// cache fails **open** (all vendors treated as present) so a DXGI problem can
    /// never silently disable hardware encoding that would otherwise work.
    pub fn cached() -> &'static Self {
        static CACHED: OnceLock<GpuVendorPresence> = OnceLock::new();
        CACHED.get_or_init(|| match Self::detect() {
            Ok(presence) => presence,
            Err(err) => {
                warn!(
                    error = %err,
                    "DXGI GPU vendor detection failed; assuming all GPU vendors present (fail-open)"
                );
                Self {
                    adapters: Vec::new(),
                    nvidia: true,
                    amd: true,
                    intel: true,
                    detection_failed: true,
                }
            }
        })
    }

    /// `true` when a hardware encoder of `vendor` family may be offered on this system.
    ///
    /// Software / unknown / Apple vendors are never gated. NVIDIA/AMD/Intel families
    /// require a matching physical adapter unless detection failed (fail-open).
    pub fn is_encoder_vendor_present(&self, vendor: EncoderVendor) -> bool {
        match vendor {
            EncoderVendor::Nvenc => self.detection_failed || self.nvidia,
            EncoderVendor::Amf => self.detection_failed || self.amd,
            EncoderVendor::QuickSync => self.detection_failed || self.intel,
            _ => true,
        }
    }

    /// `true` when an [`EncoderPreference`] hardware family may be offered on this
    /// system (used by the settings UI to hide vendor options for absent GPUs).
    /// `Auto` and `Software` are always offered.
    pub fn is_preference_present(&self, preference: EncoderPreference) -> bool {
        match preference {
            EncoderPreference::Nvenc => self.detection_failed || self.nvidia,
            EncoderPreference::Amf => self.detection_failed || self.amd,
            EncoderPreference::QuickSync => self.detection_failed || self.intel,
            _ => true,
        }
    }

    /// Comma-separated names of physical (non-software) adapters, or `None` when
    /// DXGI reported no physical adapters.
    pub fn hardware_adapter_summary(&self) -> Option<String> {
        let names: Vec<&str> = self
            .adapters
            .iter()
            .filter(|a| !a.is_software)
            .map(|a| a.name.as_str())
            .collect();
        if names.is_empty() {
            None
        } else {
            Some(names.join(", "))
        }
    }

    /// Human-readable summary of detected adapters for diagnostics (`cliprs info`).
    pub fn summary(&self) -> String {
        if self.adapters.is_empty() {
            return if self.detection_failed {
                "GPU detection failed (fail-open)".to_string()
            } else {
                "no DXGI adapters reported".to_string()
            };
        }
        self.adapters
            .iter()
            .map(|a| {
                format!(
                    "{} (vendor {:#06X}, device {:#06X}{})",
                    a.name,
                    a.vendor_id,
                    a.device_id,
                    if a.is_software { ", software" } else { "" }
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Map an [`EncoderVendor`] to its PCI vendor ID when the family is GPU-gated.
pub(crate) fn pci_vendor_id(vendor: EncoderVendor) -> Option<u32> {
    match vendor {
        EncoderVendor::Nvenc => Some(PCI_VENDOR_ID_NVIDIA),
        EncoderVendor::Amf => Some(PCI_VENDOR_ID_AMD),
        EncoderVendor::QuickSync => Some(PCI_VENDOR_ID_INTEL),
        _ => None,
    }
}

/// Find the first present DXGI adapter matching `vendor_pci_id`, for binding a D3D11
/// device to the GPU that owns a given hardware MFT.
pub(crate) fn find_adapter_by_vendor(vendor_pci_id: u32) -> Option<IDXGIAdapter1> {
    // SAFETY: Read-only DXGI factory creation and adapter enumeration.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let mut index = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
        index += 1;
        // SAFETY: `adapter` is a valid `IDXGIAdapter1` from `EnumAdapters1`.
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            let is_software = desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
            if !is_software && desc.VendorId == vendor_pci_id {
                return Some(adapter);
            }
        }
    }
    None
}
