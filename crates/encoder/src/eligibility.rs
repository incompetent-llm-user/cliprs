//! Pure GPU-vendor eligibility and Media Foundation vendor-correlation helpers.
//!
//! Hardware encoder MFTs are registered by GPU drivers and can survive the removal of the
//! GPU (leftover driver packages, VM images, or a driver installed for a different machine).
//! `MFTEnumEx` will happily enumerate them, and activating them later fails with confusing
//! errors. This module gates hardware encoders on **physically present** DXGI adapters:
//!
//! * NVENC / NVIDIA MFTs require an NVIDIA adapter.
//! * AMD AMF MFTs require an AMD adapter.
//! * Intel QuickSync MFTs require an Intel adapter.
//! * Software encoders are always eligible.
//!
//! Vendor attribution is not based on the MFT friendly name alone. [`EncoderVendorEvidence`]
//! resolves, in descending confidence: the `MFT_ENUM_HARDWARE_URL` device symbolic link
//! (`VEN_10DE` / `DEV_xxxx`), the `MFT_ENUM_HARDWARE_VENDOR_ID` attribute, the CLSID's
//! `InprocServer32` module name, and finally the friendly name. This keeps hybrid systems
//! correct and prevents a software-pass duplicate of a vendor MFT from being treated as a
//! CPU encoder.
//!
//! Everything here is platform-independent and unit-tested so the eligibility matrix can be
//! verified without a GPU (or Windows).

use cliprs_common::EncoderPreference;

use crate::{EncoderDescriptor, EncoderVendor};

/// PCI SIG vendor ID for NVIDIA.
pub const PCI_VENDOR_ID_NVIDIA: u32 = 0x10DE;
/// PCI SIG vendor ID for AMD/ATI display adapters.
pub const PCI_VENDOR_ID_AMD: u32 = 0x1002;
/// Legacy AMD vendor ID (chipset/CPU functions; retained for DXGI compatibility).
pub const PCI_VENDOR_ID_ATI: u32 = 0x1022;
/// PCI SIG vendor ID for Intel.
pub const PCI_VENDOR_ID_INTEL: u32 = 0x8086;

impl EncoderVendor {
    /// `true` for vendor families backed by a physical GPU that must be present.
    pub const fn is_gpu_vendor(self) -> bool {
        matches!(self, Self::Nvenc | Self::Amf | Self::QuickSync)
    }

    /// Map a PCI vendor ID to the encoder vendor family it belongs to.
    pub const fn from_pci_vendor_id(vendor_id: u32) -> Option<Self> {
        match vendor_id {
            PCI_VENDOR_ID_NVIDIA => Some(Self::Nvenc),
            PCI_VENDOR_ID_AMD | PCI_VENDOR_ID_ATI => Some(Self::Amf),
            PCI_VENDOR_ID_INTEL => Some(Self::QuickSync),
            _ => None,
        }
    }

    /// Canonical PCI vendor ID for this encoder family (if GPU-gated).
    pub const fn pci_vendor_id(self) -> Option<u32> {
        match self {
            Self::Nvenc => Some(PCI_VENDOR_ID_NVIDIA),
            Self::Amf => Some(PCI_VENDOR_ID_AMD),
            Self::QuickSync => Some(PCI_VENDOR_ID_INTEL),
            _ => None,
        }
    }
}

/// Snapshot of the GPU vendor families physically present in the system.
///
/// This is the platform-independent counterpart of the Windows DXGI
/// [`GpuVendorPresence`](crate::GpuVendorPresence) snapshot and is used by the settings UI,
/// encoder factory, and unit tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DetectedGpuVendors {
    /// At least one non-software NVIDIA adapter is present.
    pub nvidia: bool,
    /// At least one non-software AMD/ATI adapter is present.
    pub amd: bool,
    /// At least one non-software Intel adapter is present.
    pub intel: bool,
    /// DXGI detection failed and vendor flags are fail-open defaults (`true`).
    pub detection_failed: bool,
}

impl DetectedGpuVendors {
    /// No physical GPU adapters detected (software-only / headless VM).
    pub const fn none() -> Self {
        Self {
            nvidia: false,
            amd: false,
            intel: false,
            detection_failed: false,
        }
    }

    /// Assume every vendor is available (non-Windows platforms and fail-open fallback).
    pub const fn all() -> Self {
        Self {
            nvidia: true,
            amd: true,
            intel: true,
            detection_failed: false,
        }
    }

    /// `true` when at least one non-software GPU adapter is present.
    pub const fn any_physical(self) -> bool {
        self.nvidia || self.amd || self.intel
    }

    /// `true` when a hardware encoder of `vendor` may be offered on this system.
    ///
    /// Software and Apple VideoToolbox encoders are never GPU-gated. Unknown ("other")
    /// hardware MFTs are only offered when at least one physical GPU is present, so a
    /// driver leftover cannot advertise a phantom hardware option on a GPU-less system.
    /// When DXGI detection failed the snapshot fails open so a detection problem cannot
    /// silently disable hardware encoding that would otherwise work.
    pub const fn allows_encoder_vendor(self, vendor: EncoderVendor) -> bool {
        match vendor {
            EncoderVendor::Nvenc => self.detection_failed || self.nvidia,
            EncoderVendor::Amf => self.detection_failed || self.amd,
            EncoderVendor::QuickSync => self.detection_failed || self.intel,
            EncoderVendor::Other => self.detection_failed || self.any_physical(),
            EncoderVendor::AppleVideoToolbox | EncoderVendor::Software => true,
        }
    }

    /// `true` when an [`EncoderPreference`] hardware family may be offered on this system
    /// (`Auto` and `Software` are always offered).
    pub const fn allows_preference(self, preference: EncoderPreference) -> bool {
        match preference {
            EncoderPreference::Nvenc => self.allows_encoder_vendor(EncoderVendor::Nvenc),
            EncoderPreference::Amf => self.allows_encoder_vendor(EncoderVendor::Amf),
            EncoderPreference::QuickSync => self.allows_encoder_vendor(EncoderVendor::QuickSync),
            EncoderPreference::Auto | EncoderPreference::Software => true,
        }
    }
}

/// `true` when `descriptor` may be shown/selected on a system with `presence`.
///
/// A descriptor whose vendor is GPU-gated is rejected even if some caller forgot to set
/// `is_hardware`, which keeps a software-pass duplicate of NVENC/AMF/QuickSync from being
/// offered as a CPU encoder.
pub fn encoder_descriptor_is_eligible(
    descriptor: &EncoderDescriptor,
    presence: DetectedGpuVendors,
) -> bool {
    if descriptor.is_hardware || descriptor.vendor.is_gpu_vendor() {
        presence.allows_encoder_vendor(descriptor.vendor)
    } else {
        true
    }
}

/// First descriptor in best-first order that is eligible on this system.
///
/// [`available_encoders`](crate::available_encoders) already returns an eligible list, but
/// this is also used to verify that `Auto` never resolves to a vendor-mismatched encoder.
pub fn first_eligible_encoder<'a>(
    available: &'a [EncoderDescriptor],
    presence: DetectedGpuVendors,
) -> Option<&'a EncoderDescriptor> {
    available
        .iter()
        .find(|encoder| encoder_descriptor_is_eligible(encoder, presence))
}

/// `true` when a settings dropdown may offer `preference` for the currently selected codec.
///
/// Unlike a global "is the GPU present" check this also requires an actually enumerated
/// encoder for that vendor and codec, so the UI cannot offer e.g. NVIDIA AV1 on a GPU that
/// only exposes H.264/HEVC NVENC. `Auto` and `Software` are always selectable.
pub fn encoder_preference_is_offered(
    preference: EncoderPreference,
    available: &[EncoderDescriptor],
    presence: DetectedGpuVendors,
) -> bool {
    match preference {
        EncoderPreference::Auto | EncoderPreference::Software => true,
        EncoderPreference::Nvenc | EncoderPreference::Amf | EncoderPreference::QuickSync => {
            presence.allows_preference(preference)
                && available.iter().any(|encoder| {
                    encoder.is_hardware
                        && encoder.preference == preference
                        && encoder_descriptor_is_eligible(encoder, presence)
                })
        }
    }
}

/// Fall back to `Auto` when a saved hardware preference is no longer backed by a present,
/// enumerated encoder (e.g. the GPU was removed or the codec changed to one the GPU cannot
/// encode). `Auto` itself always remains valid and selects the best eligible encoder.
pub fn sanitize_encoder_preference(
    preference: EncoderPreference,
    available: &[EncoderDescriptor],
    presence: DetectedGpuVendors,
) -> EncoderPreference {
    if encoder_preference_is_offered(preference, available, presence) {
        preference
    } else {
        EncoderPreference::Auto
    }
}

/// Vendor evidence gathered from an enumerated Media Foundation encoder MFT.
///
/// The fields are ordered by confidence in [`Self::resolve`]: hardware device symbolic link,
/// declared hardware vendor ID, CLSID implementation module, then friendly name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncoderVendorEvidence<'a> {
    /// `MFT_FRIENDLY_NAME` (empty when unavailable).
    pub friendly_name: &'a str,
    /// Whether `MFTEnumEx` returned this MFT under `MFT_ENUM_FLAG_HARDWARE`.
    pub enumerated_as_hardware: bool,
    /// `MFT_ENUM_HARDWARE_URL`: device symbolic link such as
    /// `\\?\PCI#VEN_10DE&DEV_2484&SUBSYS_...`.
    pub hardware_url: Option<&'a str>,
    /// `MFT_ENUM_HARDWARE_VENDOR_ID`: optional informational vendor string.
    pub declared_vendor_id: Option<&'a str>,
    /// Module path resolved from the MFT CLSID's `InprocServer32` registry value.
    pub module_path: Option<&'a str>,
}

/// Fully resolved vendor classification for one encoder MFT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedEncoderVendor {
    pub vendor: EncoderVendor,
    pub preference: EncoderPreference,
    /// Vendor priority rank (`0` = NVENC, `1` = AMF, `2` = QuickSync, `3` = other HW,
    /// `4` = software).
    pub priority: u8,
    pub is_hardware: bool,
}

impl EncoderVendorEvidence<'_> {
    /// Resolve the vendor family, preference selector, priority, and hardware flag.
    ///
    /// A hardware URL implies a hardware MFT even if it was enumerated through software
    /// flags, and any recognized GPU vendor implies hardware encoding. Microsoft/software
    /// modules are forced back to the software tier so a stray enum flag cannot make them
    /// look like a GPU encoder.
    pub fn resolve(self) -> ResolvedEncoderVendor {
        let url_vendor = self
            .hardware_url
            .and_then(vendor_from_hardware_url)
            .or_else(|| self.hardware_url.and_then(vendor_from_text));
        let declared_vendor = self.declared_vendor_id.and_then(vendor_from_vendor_id_text);
        let module_vendor = self.module_path.and_then(vendor_from_module_path);
        let name_vendor = vendor_from_text(self.friendly_name);

        let vendor = url_vendor
            .or(declared_vendor)
            .or(module_vendor)
            .or(name_vendor)
            .unwrap_or(EncoderVendor::Other);

        let software_hint = module_vendor == Some(EncoderVendor::Software)
            || friendly_name_is_software(self.friendly_name);

        let is_hardware = !software_hint
            && (self.enumerated_as_hardware
                || self.hardware_url.is_some()
                || vendor.is_gpu_vendor()
                || vendor == EncoderVendor::AppleVideoToolbox);

        let vendor = if is_hardware {
            vendor
        } else {
            EncoderVendor::Software
        };
        let preference = preference_for_vendor(vendor);
        let priority = priority_for_vendor(vendor);

        ResolvedEncoderVendor {
            vendor,
            preference,
            priority,
            is_hardware,
        }
    }
}

fn preference_for_vendor(vendor: EncoderVendor) -> EncoderPreference {
    match vendor {
        EncoderVendor::Nvenc => EncoderPreference::Nvenc,
        EncoderVendor::Amf => EncoderPreference::Amf,
        EncoderVendor::QuickSync => EncoderPreference::QuickSync,
        EncoderVendor::Software => EncoderPreference::Software,
        EncoderVendor::AppleVideoToolbox | EncoderVendor::Other => EncoderPreference::Auto,
    }
}

fn priority_for_vendor(vendor: EncoderVendor) -> u8 {
    match vendor {
        EncoderVendor::Nvenc | EncoderVendor::AppleVideoToolbox => 0,
        EncoderVendor::Amf => 1,
        EncoderVendor::QuickSync => 2,
        EncoderVendor::Other => 3,
        EncoderVendor::Software => 4,
    }
}

/// Parse a PCI vendor ID from an `MFT_ENUM_HARDWARE_URL` device symbolic link.
///
/// Accepts the standard device-interface form (`\\?\PCI#VEN_10DE&DEV_2484&...`) as well as
/// any opaque string containing a `VEN_xxxx` component. Symbolic links without a PCI vendor
/// component (e.g. `SWD#...`) return `None`.
pub fn pci_vendor_id_from_symbolic_link(link: &str) -> Option<u32> {
    pci_component_from_symbolic_link(link, "VEN_")
}

/// Parse a PCI device ID from an `MFT_ENUM_HARDWARE_URL` device symbolic link.
pub fn pci_device_id_from_symbolic_link(link: &str) -> Option<u32> {
    pci_component_from_symbolic_link(link, "DEV_")
}

fn pci_component_from_symbolic_link(link: &str, prefix: &str) -> Option<u32> {
    let upper = link.to_ascii_uppercase();
    let index = upper.find(prefix)?;
    let rest = &upper[index + prefix.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    if digits.len() < 4 {
        return None;
    }
    u32::from_str_radix(&digits[..4], 16).ok()
}

fn vendor_from_hardware_url(link: &str) -> Option<EncoderVendor> {
    pci_vendor_id_from_symbolic_link(link).and_then(EncoderVendor::from_pci_vendor_id)
}

fn vendor_from_vendor_id_text(text: &str) -> Option<EncoderVendor> {
    if let Some(vendor_id) = pci_vendor_id_from_symbolic_link(text) {
        return EncoderVendor::from_pci_vendor_id(vendor_id);
    }

    // Bare PCI IDs such as "10DE", "0x1002", or "8086".
    let trimmed = text.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.len() == 4 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        if let Ok(vendor_id) = u32::from_str_radix(hex, 16) {
            if let Some(vendor) = EncoderVendor::from_pci_vendor_id(vendor_id) {
                return Some(vendor);
            }
        }
    }

    vendor_from_text(text)
}

fn vendor_from_module_path(path: &str) -> Option<EncoderVendor> {
    let file_name = path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();

    if contains_any(
        &file_name,
        &[
            "nvidia", "nvenc", "nvencode", "nvh264", "nvhevc", "nvav1", "nvencmft",
        ],
    ) {
        Some(EncoderVendor::Nvenc)
    } else if contains_any(&file_name, &["amd", "amf", "radeon"]) {
        Some(EncoderVendor::Amf)
    } else if contains_any(
        &file_name,
        &[
            "intel",
            "mfx",
            "igfx",
            "qsv",
            "quicksync",
            "quick sync",
            "igd",
        ],
    ) {
        Some(EncoderVendor::QuickSync)
    } else if contains_any(
        &file_name,
        &[
            "mfh264enc",
            "mfh265enc",
            "mfhevcenc",
            "mfav1enc",
            "mfh263enc",
        ],
    ) {
        Some(EncoderVendor::Software)
    } else {
        None
    }
}

fn friendly_name_is_software(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    contains_any(&lower, &["software", "microsoft"])
}

fn vendor_from_text(text: &str) -> Option<EncoderVendor> {
    let lower = text.to_ascii_lowercase();
    if contains_any(&lower, &["nvidia", "nvenc"]) {
        Some(EncoderVendor::Nvenc)
    } else if contains_any(&lower, &["amd", "amf", "radeon"]) {
        Some(EncoderVendor::Amf)
    } else if contains_any(&lower, &["intel", "quick sync", "quicksync", "qsv"]) {
        Some(EncoderVendor::QuickSync)
    } else if contains_any(&lower, &["videotoolbox", "apple"]) {
        Some(EncoderVendor::AppleVideoToolbox)
    } else if contains_any(&lower, &["software", "microsoft"]) {
        Some(EncoderVendor::Software)
    } else {
        None
    }
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EncoderDescriptor;
    use cliprs_common::VideoCodec;

    fn hardware_descriptor(
        id: &str,
        vendor: EncoderVendor,
        preference: EncoderPreference,
    ) -> EncoderDescriptor {
        EncoderDescriptor {
            id: id.to_string(),
            name: format!("{vendor} encoder"),
            codec: VideoCodec::H264,
            vendor,
            preference,
            is_hardware: true,
        }
    }

    fn software_descriptor() -> EncoderDescriptor {
        EncoderDescriptor {
            id: "pure-rust-h264".to_string(),
            name: "Pure-Rust H.264 Fallback".to_string(),
            codec: VideoCodec::H264,
            vendor: EncoderVendor::Software,
            preference: EncoderPreference::Software,
            is_hardware: false,
        }
    }

    fn encoder_set() -> Vec<EncoderDescriptor> {
        vec![
            hardware_descriptor(
                "mf-h264-nvenc",
                EncoderVendor::Nvenc,
                EncoderPreference::Nvenc,
            ),
            hardware_descriptor("mf-h264-amf", EncoderVendor::Amf, EncoderPreference::Amf),
            hardware_descriptor(
                "mf-h264-quicksync",
                EncoderVendor::QuickSync,
                EncoderPreference::QuickSync,
            ),
            software_descriptor(),
        ]
    }

    #[test]
    fn nvidia_only_offers_nvenc_not_amf_or_quicksync() {
        let presence = DetectedGpuVendors {
            nvidia: true,
            ..DetectedGpuVendors::none()
        };
        let encoders = encoder_set();

        assert!(presence.allows_encoder_vendor(EncoderVendor::Nvenc));
        assert!(!presence.allows_encoder_vendor(EncoderVendor::Amf));
        assert!(!presence.allows_encoder_vendor(EncoderVendor::QuickSync));
        assert!(presence.allows_encoder_vendor(EncoderVendor::Software));

        assert!(encoder_preference_is_offered(
            EncoderPreference::Nvenc,
            &encoders,
            presence
        ));
        assert!(!encoder_preference_is_offered(
            EncoderPreference::Amf,
            &encoders,
            presence
        ));
        assert!(!encoder_preference_is_offered(
            EncoderPreference::QuickSync,
            &encoders,
            presence
        ));
        assert!(encoder_preference_is_offered(
            EncoderPreference::Software,
            &encoders,
            presence
        ));

        let first = first_eligible_encoder(&encoders, presence).expect("software remains");
        assert_eq!(first.id, "mf-h264-nvenc");
    }

    #[test]
    fn amd_only_offers_amf_not_nvenc_or_quicksync() {
        let presence = DetectedGpuVendors {
            amd: true,
            ..DetectedGpuVendors::none()
        };
        let encoders = encoder_set();

        assert!(!presence.allows_encoder_vendor(EncoderVendor::Nvenc));
        assert!(presence.allows_encoder_vendor(EncoderVendor::Amf));
        assert!(!presence.allows_encoder_vendor(EncoderVendor::QuickSync));

        assert!(!encoder_preference_is_offered(
            EncoderPreference::Nvenc,
            &encoders,
            presence
        ));
        assert!(encoder_preference_is_offered(
            EncoderPreference::Amf,
            &encoders,
            presence
        ));
        assert!(!encoder_preference_is_offered(
            EncoderPreference::QuickSync,
            &encoders,
            presence
        ));

        let first = first_eligible_encoder(&encoders, presence).expect("software remains");
        assert_eq!(first.id, "mf-h264-amf");
    }

    #[test]
    fn intel_only_offers_quicksync_not_nvenc_or_amf() {
        let presence = DetectedGpuVendors {
            intel: true,
            ..DetectedGpuVendors::none()
        };
        let encoders = encoder_set();

        assert!(!presence.allows_encoder_vendor(EncoderVendor::Nvenc));
        assert!(!presence.allows_encoder_vendor(EncoderVendor::Amf));
        assert!(presence.allows_encoder_vendor(EncoderVendor::QuickSync));

        assert!(!encoder_preference_is_offered(
            EncoderPreference::Nvenc,
            &encoders,
            presence
        ));
        assert!(!encoder_preference_is_offered(
            EncoderPreference::Amf,
            &encoders,
            presence
        ));
        assert!(encoder_preference_is_offered(
            EncoderPreference::QuickSync,
            &encoders,
            presence
        ));

        let first = first_eligible_encoder(&encoders, presence).expect("software remains");
        assert_eq!(first.id, "mf-h264-quicksync");
    }

    #[test]
    fn hybrid_nvidia_intel_offers_both_and_still_excludes_amd() {
        let presence = DetectedGpuVendors {
            nvidia: true,
            intel: true,
            ..DetectedGpuVendors::none()
        };

        assert!(presence.allows_encoder_vendor(EncoderVendor::Nvenc));
        assert!(presence.allows_encoder_vendor(EncoderVendor::QuickSync));
        assert!(!presence.allows_encoder_vendor(EncoderVendor::Amf));
    }

    #[test]
    fn no_gpu_offers_only_software_encoders() {
        let presence = DetectedGpuVendors::none();
        let encoders = encoder_set();

        for vendor in [
            EncoderVendor::Nvenc,
            EncoderVendor::Amf,
            EncoderVendor::QuickSync,
            EncoderVendor::Other,
        ] {
            assert!(
                !presence.allows_encoder_vendor(vendor),
                "{vendor} must not be offered without a physical adapter"
            );
        }
        assert!(presence.allows_encoder_vendor(EncoderVendor::Software));

        assert!(encoder_preference_is_offered(
            EncoderPreference::Auto,
            &encoders,
            presence
        ));
        assert!(encoder_preference_is_offered(
            EncoderPreference::Software,
            &encoders,
            presence
        ));
        for preference in [
            EncoderPreference::Nvenc,
            EncoderPreference::Amf,
            EncoderPreference::QuickSync,
        ] {
            assert!(!encoder_preference_is_offered(
                preference, &encoders, presence
            ));
        }

        let first = first_eligible_encoder(&encoders, presence).expect("software remains");
        assert_eq!(first.id, "pure-rust-h264");
        assert!(!first.is_hardware);
    }

    #[test]
    fn detection_failure_fails_open_for_all_vendors() {
        let presence = DetectedGpuVendors {
            detection_failed: true,
            ..DetectedGpuVendors::none()
        };
        for vendor in [
            EncoderVendor::Nvenc,
            EncoderVendor::Amf,
            EncoderVendor::QuickSync,
            EncoderVendor::Other,
        ] {
            assert!(presence.allows_encoder_vendor(vendor));
        }
    }

    #[test]
    fn sanitize_preference_falls_back_to_auto_when_gpu_is_absent() {
        let encoders = encoder_set();
        let nvidia_only = DetectedGpuVendors {
            nvidia: true,
            ..DetectedGpuVendors::none()
        };
        let amd_only = DetectedGpuVendors {
            amd: true,
            ..DetectedGpuVendors::none()
        };
        let no_gpu = DetectedGpuVendors::none();

        assert_eq!(
            sanitize_encoder_preference(EncoderPreference::Nvenc, &encoders, nvidia_only),
            EncoderPreference::Nvenc
        );
        assert_eq!(
            sanitize_encoder_preference(EncoderPreference::Amf, &encoders, nvidia_only),
            EncoderPreference::Auto
        );
        assert_eq!(
            sanitize_encoder_preference(EncoderPreference::Amf, &encoders, amd_only),
            EncoderPreference::Amf
        );
        assert_eq!(
            sanitize_encoder_preference(EncoderPreference::Nvenc, &encoders, amd_only),
            EncoderPreference::Auto
        );
        assert_eq!(
            sanitize_encoder_preference(EncoderPreference::QuickSync, &encoders, no_gpu),
            EncoderPreference::Auto
        );
        assert_eq!(
            sanitize_encoder_preference(EncoderPreference::Software, &encoders, no_gpu),
            EncoderPreference::Software
        );
    }

    #[test]
    fn vendor_preference_is_hidden_when_that_codec_has_no_matching_encoder() {
        let presence = DetectedGpuVendors {
            nvidia: true,
            ..DetectedGpuVendors::none()
        };
        // NVENC exists for H.264 but not AV1 on older GPUs.
        let h264_encoders = vec![hardware_descriptor(
            "mf-h264-nvenc",
            EncoderVendor::Nvenc,
            EncoderPreference::Nvenc,
        )];
        let av1_encoders = vec![software_descriptor()];

        assert!(encoder_preference_is_offered(
            EncoderPreference::Nvenc,
            &h264_encoders,
            presence
        ));
        assert!(!encoder_preference_is_offered(
            EncoderPreference::Nvenc,
            &av1_encoders,
            presence
        ));
        assert_eq!(
            sanitize_encoder_preference(EncoderPreference::Nvenc, &av1_encoders, presence),
            EncoderPreference::Auto
        );
    }

    #[test]
    fn hardware_url_identifies_vendor_even_with_generic_friendly_name() {
        let nv = EncoderVendorEvidence {
            friendly_name: "Hardware H.264 Encoder MFT",
            enumerated_as_hardware: true,
            hardware_url: Some(r"\\?\PCI#VEN_10DE&DEV_2484&SUBSYS_146219DA&REV_A1#3&11583659&0&10"),
            ..EncoderVendorEvidence::default()
        }
        .resolve();
        assert_eq!(nv.vendor, EncoderVendor::Nvenc);
        assert_eq!(nv.preference, EncoderPreference::Nvenc);
        assert!(nv.is_hardware);

        let amd = EncoderVendorEvidence {
            friendly_name: "Hardware H.264 Encoder MFT",
            enumerated_as_hardware: true,
            hardware_url: Some(r"\\?\PCI#VEN_1002&DEV_73DF&SUBSYS_146219DA&REV_C1#3&11583659&0&10"),
            ..EncoderVendorEvidence::default()
        }
        .resolve();
        assert_eq!(amd.vendor, EncoderVendor::Amf);
        assert_eq!(amd.preference, EncoderPreference::Amf);

        let intel = EncoderVendorEvidence {
            friendly_name: "Hardware H.264 Encoder MFT",
            enumerated_as_hardware: true,
            hardware_url: Some(r"\\?\PCI#VEN_8086&DEV_4680&SUBSYS_88821043&REV_0C#3&11583659&0&10"),
            ..EncoderVendorEvidence::default()
        }
        .resolve();
        assert_eq!(intel.vendor, EncoderVendor::QuickSync);
        assert_eq!(intel.preference, EncoderPreference::QuickSync);
    }

    #[test]
    fn parses_pci_ids_from_device_symbolic_links() {
        let link = r"\\?\PCI#VEN_10DE&DEV_2484&SUBSYS_146219DA&REV_A1#3&11583659&0&10";
        assert_eq!(pci_vendor_id_from_symbolic_link(link), Some(0x10DE));
        assert_eq!(pci_device_id_from_symbolic_link(link), Some(0x2484));
        assert_eq!(
            pci_vendor_id_from_symbolic_link(r"\\?\PCI#VEN_1002&DEV_73DF#4&1"),
            Some(0x1002)
        );
        assert_eq!(
            pci_vendor_id_from_symbolic_link(r"\\?\PCI#VEN_8086&DEV_4680#4&1"),
            Some(0x8086)
        );
        assert_eq!(
            pci_vendor_id_from_symbolic_link(r"\\?\SWD#MMDEVAPI#{...}"),
            None
        );
        assert_eq!(pci_device_id_from_symbolic_link("no device here"), None);
    }

    #[test]
    fn hardware_url_takes_precedence_over_friendly_name() {
        let resolved = EncoderVendorEvidence {
            friendly_name: "NVIDIA H.264 Encoder MFT",
            enumerated_as_hardware: true,
            hardware_url: Some(r"\\?\PCI#VEN_1002&DEV_73DF&SUBSYS_00000000&REV_C1#4&1"),
            ..EncoderVendorEvidence::default()
        }
        .resolve();

        assert_eq!(resolved.vendor, EncoderVendor::Amf);
        assert_eq!(resolved.preference, EncoderPreference::Amf);
        assert!(resolved.is_hardware);
    }

    #[test]
    fn declared_vendor_id_and_module_path_identify_vendor() {
        let from_declared = EncoderVendorEvidence {
            friendly_name: "Generic Encoder MFT",
            enumerated_as_hardware: true,
            declared_vendor_id: Some("10DE"),
            ..EncoderVendorEvidence::default()
        }
        .resolve();
        assert_eq!(from_declared.vendor, EncoderVendor::Nvenc);

        let from_declared_name = EncoderVendorEvidence {
            friendly_name: "Generic Encoder MFT",
            enumerated_as_hardware: true,
            declared_vendor_id: Some("Intel Corporation"),
            ..EncoderVendorEvidence::default()
        }
        .resolve();
        assert_eq!(from_declared_name.vendor, EncoderVendor::QuickSync);

        let from_nvidia_module = EncoderVendorEvidence {
            friendly_name: "Generic Encoder MFT",
            // Even if MFTEnumEx returned this via software flags, the module and vendor
            // name make it a hardware NVENC encoder and it must be gated on NVIDIA.
            enumerated_as_hardware: false,
            module_path: Some(r"C:\Windows\System32\nvEncMFTH264.dll"),
            ..EncoderVendorEvidence::default()
        }
        .resolve();
        assert_eq!(from_nvidia_module.vendor, EncoderVendor::Nvenc);
        assert!(from_nvidia_module.is_hardware);

        let from_amd_module = EncoderVendorEvidence {
            friendly_name: "Generic Encoder MFT",
            module_path: Some(r"C:\Windows\System32\amdh264enc64.dll"),
            ..EncoderVendorEvidence::default()
        }
        .resolve();
        assert_eq!(from_amd_module.vendor, EncoderVendor::Amf);
        assert!(from_amd_module.is_hardware);

        let from_intel_module = EncoderVendorEvidence {
            friendly_name: "Generic Encoder MFT",
            module_path: Some(r"C:\Windows\System32\mfx_mft_h264ve_64.dll"),
            ..EncoderVendorEvidence::default()
        }
        .resolve();
        assert_eq!(from_intel_module.vendor, EncoderVendor::QuickSync);
        assert!(from_intel_module.is_hardware);
    }

    #[test]
    fn videotoolbox_name_resolves_to_hardware_encoder() {
        let vt = EncoderVendorEvidence {
            friendly_name: "H.264 VideoToolbox",
            enumerated_as_hardware: false,
            ..EncoderVendorEvidence::default()
        }
        .resolve();
        assert_eq!(vt.vendor, EncoderVendor::AppleVideoToolbox);
        assert!(vt.is_hardware);
        assert_eq!(vt.preference, EncoderPreference::Auto);
    }

    #[test]
    fn microsoft_and_generic_software_mfts_stay_software() {
        let microsoft = EncoderVendorEvidence {
            friendly_name: "Microsoft H264 Video Encoder MFT",
            enumerated_as_hardware: false,
            module_path: Some(r"C:\Windows\System32\mfh264enc.dll"),
            ..EncoderVendorEvidence::default()
        }
        .resolve();
        assert_eq!(microsoft.vendor, EncoderVendor::Software);
        assert!(!microsoft.is_hardware);
        assert_eq!(microsoft.priority, 4);

        let generic = EncoderVendorEvidence {
            friendly_name: "Generic H.264 Encoder MFT",
            enumerated_as_hardware: false,
            ..EncoderVendorEvidence::default()
        }
        .resolve();
        assert_eq!(generic.vendor, EncoderVendor::Software);
        assert!(!generic.is_hardware);
    }

    #[test]
    fn unknown_hardware_mft_is_gated_on_any_physical_gpu() {
        let other = EncoderVendorEvidence {
            friendly_name: "Hardware H.264 Encoder MFT",
            enumerated_as_hardware: true,
            ..EncoderVendorEvidence::default()
        }
        .resolve();
        assert_eq!(other.vendor, EncoderVendor::Other);
        assert!(other.is_hardware);

        assert!(!DetectedGpuVendors::none().allows_encoder_vendor(other.vendor));
        assert!(DetectedGpuVendors {
            intel: true,
            ..DetectedGpuVendors::none()
        }
        .allows_encoder_vendor(other.vendor));
    }

    #[test]
    fn gpu_vendor_flagged_as_software_is_still_gated() {
        let mut nvenc_without_flag = hardware_descriptor(
            "mf-h264-nvenc",
            EncoderVendor::Nvenc,
            EncoderPreference::Nvenc,
        );
        nvenc_without_flag.is_hardware = false;

        let no_gpu = DetectedGpuVendors::none();
        assert!(!encoder_descriptor_is_eligible(&nvenc_without_flag, no_gpu));
        assert!(encoder_descriptor_is_eligible(
            &nvenc_without_flag,
            DetectedGpuVendors {
                nvidia: true,
                ..DetectedGpuVendors::none()
            }
        ));
    }

    #[test]
    fn pci_vendor_ids_roundtrip() {
        assert_eq!(
            EncoderVendor::from_pci_vendor_id(PCI_VENDOR_ID_NVIDIA),
            Some(EncoderVendor::Nvenc)
        );
        assert_eq!(
            EncoderVendor::from_pci_vendor_id(PCI_VENDOR_ID_AMD),
            Some(EncoderVendor::Amf)
        );
        assert_eq!(
            EncoderVendor::from_pci_vendor_id(PCI_VENDOR_ID_INTEL),
            Some(EncoderVendor::QuickSync)
        );
        assert_eq!(EncoderVendor::from_pci_vendor_id(0xFFFF), None);
        assert_eq!(
            EncoderVendor::QuickSync.pci_vendor_id(),
            Some(PCI_VENDOR_ID_INTEL)
        );
    }
}
