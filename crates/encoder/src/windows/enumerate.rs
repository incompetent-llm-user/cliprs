//! Media Foundation Transform (MFT) hardware & software video encoder discovery.
//!
//! Uses `MFTEnumEx` against `MFT_CATEGORY_VIDEO_ENCODER` and classifies discovered MFTs
//! by GPU vendor priority: **NVENC -> AMD AMF -> Intel QuickSync -> other hardware -> software**.
//!
//! Hardware MFTs are gated behind [`super::gpu`] DXGI adapter detection: an MFT attributed
//! to NVENC/AMF/QuickSync is only offered when a matching physical GPU vendor is actually
//! present, so driver leftovers never advertise encoders for absent GPUs. Attribution does
//! not rely on the friendly name alone: the `MFT_ENUM_HARDWARE_URL` device symbolic link
//! (`VEN_10DE` / `DEV_xxxx`), `MFT_ENUM_HARDWARE_VENDOR_ID`, and the CLSID's registered
//! implementation module are consulted first (see [`crate::EncoderVendorEvidence`]).

use std::ptr;

use cliprs_common::{ClipError, EncoderPreference, Result, VideoCodec};
use tracing::{debug, warn};
use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFTransform, MFMediaType_Video, MFTEnumEx, MFT_ENUM_HARDWARE_URL_Attribute,
    MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, MFT_FRIENDLY_NAME_Attribute,
    MFT_TRANSFORM_CLSID_Attribute, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY_CLASSES_ROOT, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
};
use windows_core::{GUID, PCWSTR, PWSTR};

use crate::{
    deduplicate_by_key, pci_device_id_from_symbolic_link, pci_vendor_id_from_symbolic_link,
    EncoderDescriptor, EncoderVendor, EncoderVendorEvidence,
};

use super::gpu::GpuVendorPresence;
use super::{codec_to_mf_subtype, MfSessionGuard};

/// Metadata describing an enumerated Windows Media Foundation video encoder MFT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardwareEncoderInfo {
    /// Stable cliprs identifier (e.g. `"mf-h264-nvenc"`).
    pub id: String,
    /// Friendly name reported by `MFT_FRIENDLY_NAME_Attribute`.
    pub friendly_name: String,
    /// Output video codec supported by this MFT.
    pub codec: VideoCodec,
    /// Classified GPU / software vendor.
    pub vendor: EncoderVendor,
    /// Corresponding [`EncoderPreference`] selector.
    pub preference: EncoderPreference,
    /// `true` for hardware-accelerated GPU/ASIC MFTs; `false` for CPU software MFTs.
    pub is_hardware: bool,
    /// Vendor priority rank (`0` = NVENC, `1` = AMF, `2` = QuickSync, `3` = other HW, `4` = SW).
    pub priority: u8,
}

impl HardwareEncoderInfo {
    /// Convert into the cross-platform [`EncoderDescriptor`] used by GUI settings and CLI doctor.
    pub fn to_descriptor(&self) -> EncoderDescriptor {
        EncoderDescriptor {
            id: self.id.clone(),
            name: self.friendly_name.clone(),
            codec: self.codec,
            vendor: self.vendor,
            preference: self.preference,
            is_hardware: self.is_hardware,
        }
    }
}

pub(crate) struct EnumeratedMft {
    pub info: HardwareEncoderInfo,
    pub clsid: Option<GUID>,
    pub activate: IMFActivate,
}

/// Enumerate all available hardware video encoder MFTs for `codec`, sorted by vendor priority
/// (`NVENC -> AMD AMF -> Intel QuickSync -> other hardware`).
pub fn available_hardware_encoders(codec: VideoCodec) -> Vec<HardwareEncoderInfo> {
    let Ok(_guard) = MfSessionGuard::new() else {
        return Vec::new();
    };
    let infos: Vec<HardwareEncoderInfo> = enumerate_mfts(codec)
        .into_iter()
        .map(|entry| entry.info)
        .filter(|info| info.is_hardware)
        .collect();
    deduplicate_encoder_infos(infos)
}

/// Enumerate both hardware and software video encoder MFTs for `codec` (for GUI settings / diagnostics).
pub(crate) fn available_all_mf_encoders(codec: VideoCodec) -> Vec<HardwareEncoderInfo> {
    let Ok(_guard) = MfSessionGuard::new() else {
        return Vec::new();
    };
    let infos: Vec<HardwareEncoderInfo> = enumerate_mfts(codec)
        .into_iter()
        .map(|entry| entry.info)
        .collect();
    deduplicate_encoder_infos(infos)
}

/// Select and activate the best Media Foundation video encoder MFT for `(codec, preference)`.
///
/// Caller must hold an active [`MfSessionGuard`].
pub(crate) fn select_and_activate_mft(
    codec: VideoCodec,
    preference: EncoderPreference,
) -> Result<(HardwareEncoderInfo, IMFActivate, IMFTransform)> {
    let presence = GpuVendorPresence::cached();

    // Fail fast with a clear reason when the user explicitly requested a hardware
    // vendor whose GPU is not present in this system.
    let requested_vendor = match preference {
        EncoderPreference::Nvenc => Some(EncoderVendor::Nvenc),
        EncoderPreference::Amf => Some(EncoderVendor::Amf),
        EncoderPreference::QuickSync => Some(EncoderVendor::QuickSync),
        _ => None,
    };
    if let Some(vendor) = requested_vendor {
        if !presence.is_encoder_vendor_present(vendor) {
            return Err(ClipError::Encoder(format!(
                "{vendor} encoder requested but no matching GPU was detected via DXGI ({}); \
                 select a different encoder or Auto",
                presence.summary()
            )));
        }
    }

    // Enumerate once so hardware and software passes are classified consistently, then
    // reject any hardware entry that does not match a present adapter vendor. The
    // enumeration already filters these, but keeping the guard here makes Auto
    // selection independent of any future enumeration filter regression.
    let mut candidates: Vec<EnumeratedMft> = enumerate_mfts(codec)
        .into_iter()
        .filter(|entry| {
            let vendor_gated = entry.info.is_hardware || entry.info.vendor.is_gpu_vendor();
            !vendor_gated
                || presence
                    .detected_vendors()
                    .allows_encoder_vendor(entry.info.vendor)
        })
        .filter(|entry| match preference {
            EncoderPreference::Auto => true,
            EncoderPreference::Software => !entry.info.is_hardware,
            EncoderPreference::Nvenc | EncoderPreference::Amf | EncoderPreference::QuickSync => {
                entry.info.preference == preference
            }
        })
        .collect();
    candidates.sort_by(|a, b| {
        a.info
            .priority
            .cmp(&b.info.priority)
            .then_with(|| a.info.friendly_name.cmp(&b.info.friendly_name))
    });

    if candidates.is_empty() {
        return Err(ClipError::Encoder(format!(
            "no Media Foundation video encoder MFT found for codec={codec}, preference={preference} \
             (detected GPUs: {})",
            presence.summary()
        )));
    }

    let mut last_error: Option<String> = None;
    for candidate in candidates {
        debug!(
            name = %candidate.info.friendly_name,
            vendor = ?candidate.info.vendor,
            hardware = candidate.info.is_hardware,
            "attempting to activate Media Foundation video encoder MFT"
        );
        // SAFETY: `candidate.activate` is a valid `IMFActivate` returned by `MFTEnumEx`.
        match unsafe { candidate.activate.ActivateObject::<IMFTransform>() } {
            Ok(transform) => return Ok((candidate.info, candidate.activate, transform)),
            Err(err) => {
                warn!(
                    name = %candidate.info.friendly_name,
                    error = %err,
                    "failed to activate candidate MFT; trying next candidate"
                );
                last_error = Some(format!("{}: {err}", candidate.info.friendly_name));
            }
        }
    }

    Err(ClipError::Encoder(format!(
        "all candidate Media Foundation encoder MFTs failed to activate for codec={codec}, preference={preference} (last error: {})",
        last_error.unwrap_or_else(|| "unknown".to_string())
    )))
}

/// Enumerate hardware and software MFTs, classify each from vendor evidence, drop hardware
/// entries whose GPU vendor is absent, and de-duplicate by CLSID.
fn enumerate_mfts(codec: VideoCodec) -> Vec<EnumeratedMft> {
    let hw_flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    let sw_flags = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_SYNCMFT.0
            | MFT_ENUM_FLAG_ASYNCMFT.0
            | MFT_ENUM_FLAG_LOCALMFT.0
            | MFT_ENUM_FLAG_SORTANDFILTER.0,
    );

    let mut entries = enumerate_mfts_with_flags(codec, hw_flags, true);
    entries.extend(enumerate_mfts_with_flags(codec, sw_flags, false));

    let presence = GpuVendorPresence::cached();
    entries.retain(|entry| {
        let vendor_gated = entry.info.is_hardware || entry.info.vendor.is_gpu_vendor();
        if !vendor_gated || presence.is_encoder_vendor_present(entry.info.vendor) {
            return true;
        }
        warn!(
            name = %entry.info.friendly_name,
            vendor = ?entry.info.vendor,
            %codec,
            "skipping hardware encoder MFT: no matching GPU vendor detected via DXGI"
        );
        false
    });

    // A vendor MFT can be returned by both the hardware and software passes (registered as
    // a local/async MFT). Keep the first occurrence, which is the hardware-pass entry.
    let mut entries = deduplicate_by_key(entries, |entry| entry.clsid);
    entries.sort_by(|a, b| {
        a.info
            .priority
            .cmp(&b.info.priority)
            .then_with(|| a.info.friendly_name.cmp(&b.info.friendly_name))
    });
    entries
}

fn enumerate_mfts_with_flags(
    codec: VideoCodec,
    flags: MFT_ENUM_FLAG,
    enumerated_as_hardware: bool,
) -> Vec<EnumeratedMft> {
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec_to_mf_subtype(codec),
    };

    let mut activates_ptr: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count: u32 = 0;

    // SAFETY: `MFTEnumEx` allocates an array of `count` `IMFActivate*` pointers via COM task
    // memory, which we read and free below via `CoTaskMemFree`.
    let enum_res = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            Some(&output_type),
            &mut activates_ptr,
            &mut count,
        )
    };
    if let Err(err) = enum_res {
        debug!(error = %err, ?flags, %codec, "MFTEnumEx returned error");
        return Vec::new();
    }

    if activates_ptr.is_null() || count == 0 {
        if !activates_ptr.is_null() {
            // SAFETY: Non-null COM task memory returned by `MFTEnumEx`.
            unsafe { CoTaskMemFree(Some(activates_ptr.cast())) };
        }
        return Vec::new();
    }

    let mut entries = Vec::with_capacity(count as usize);

    // SAFETY: `activates_ptr` points to `count` initialized `Option<IMFActivate>` slots.
    // We take ownership of each `IMFActivate` out of the raw COM array before freeing the array.
    unsafe {
        let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
        for slot in slice.iter_mut() {
            let Some(activate) = slot.take() else {
                continue;
            };
            let clsid = read_clsid(&activate);
            let friendly_name = read_string_attribute(&activate, &MFT_FRIENDLY_NAME_Attribute)
                .filter(|name| !name.trim().is_empty());
            let hardware_url = read_string_attribute(&activate, &MFT_ENUM_HARDWARE_URL_Attribute)
                .filter(|url| !url.trim().is_empty());
            let declared_vendor_id =
                read_string_attribute(&activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute)
                    .filter(|vendor_id| !vendor_id.trim().is_empty());
            let module_path = clsid
                .as_ref()
                .and_then(clsid_module_path)
                .filter(|path| !path.trim().is_empty());

            let resolved = EncoderVendorEvidence {
                friendly_name: friendly_name.as_deref().unwrap_or(""),
                enumerated_as_hardware,
                hardware_url: hardware_url.as_deref(),
                declared_vendor_id: declared_vendor_id.as_deref(),
                module_path: module_path.as_deref(),
            }
            .resolve();

            let friendly_name = friendly_name.unwrap_or_else(|| {
                if resolved.is_hardware {
                    format!("Hardware {} Encoder MFT", codec.as_str().to_uppercase())
                } else {
                    format!("Software {} Encoder MFT", codec.as_str().to_uppercase())
                }
            });

            let pci_vendor_id = hardware_url
                .as_deref()
                .and_then(pci_vendor_id_from_symbolic_link);
            let pci_device_id = hardware_url
                .as_deref()
                .and_then(pci_device_id_from_symbolic_link);
            if let (Some(vendor_id), Some(device_id)) = (pci_vendor_id, pci_device_id) {
                let presence = GpuVendorPresence::cached();
                if !presence.adapters.is_empty()
                    && !presence.has_adapter_device(vendor_id, device_id)
                {
                    debug!(
                        name = %friendly_name,
                        vendor_id = format!("{vendor_id:#06X}"),
                        device_id = format!("{device_id:#06X}"),
                        "MFT hardware URL references a device not reported by DXGI; \
                         keeping vendor-level gating"
                    );
                }
            }

            let id = format!("mf-{}-{}", codec.as_str(), resolved.vendor.slug());

            debug!(
                name = %friendly_name,
                clsid = ?clsid,
                hardware_url = hardware_url.as_deref().unwrap_or(""),
                declared_vendor_id = declared_vendor_id.as_deref().unwrap_or(""),
                module = module_path.as_deref().unwrap_or(""),
                vendor = ?resolved.vendor,
                hardware = resolved.is_hardware,
                "classified Media Foundation encoder MFT"
            );

            entries.push(EnumeratedMft {
                info: HardwareEncoderInfo {
                    id,
                    friendly_name,
                    codec,
                    vendor: resolved.vendor,
                    preference: resolved.preference,
                    is_hardware: resolved.is_hardware,
                    priority: resolved.priority,
                },
                clsid,
                activate,
            });
        }
        CoTaskMemFree(Some(activates_ptr.cast()));
    }

    entries
}

fn deduplicate_encoder_infos(infos: Vec<HardwareEncoderInfo>) -> Vec<HardwareEncoderInfo> {
    // The public/UI identity is `(codec, vendor)`, so collapse multiple MFTs of the same
    // vendor (e.g. one per GPU) to a single settings/CLI entry. `select_and_activate_mft`
    // still sees every CLSID and can fall back to the next one if activation fails.
    let mut infos = deduplicate_by_key(infos, |info| Some(info.id.clone()));
    infos.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.friendly_name.cmp(&b.friendly_name))
    });
    infos
}

fn read_clsid(activate: &IMFActivate) -> Option<GUID> {
    // SAFETY: `activate` is a valid `IMFActivate` returned by `MFTEnumEx`, and the attribute
    // key is the static `MFT_TRANSFORM_CLSID_Attribute` GUID.
    unsafe { activate.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) }.ok()
}

fn read_string_attribute(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let mut wide_ptr = PWSTR::null();
    let mut wide_len: u32 = 0;

    // SAFETY: `GetAllocatedString` allocates a null-terminated UTF-16 buffer via COM task memory
    // which we convert and free with `CoTaskMemFree`.
    let res = unsafe { activate.GetAllocatedString(key, &mut wide_ptr, &mut wide_len) };
    if res.is_err() || wide_ptr.is_null() {
        return None;
    }

    // SAFETY: `wide_ptr` is valid for `wide_len` UTF-16 code units until `CoTaskMemFree`.
    unsafe {
        let slice = std::slice::from_raw_parts(wide_ptr.0, wide_len as usize);
        let decoded = String::from_utf16_lossy(slice);
        CoTaskMemFree(Some(wide_ptr.0.cast()));
        Some(decoded)
    }
}

/// Standard `HKCR\CLSID\{...}\InprocServer32` path for an MFT CLSID.
fn clsid_inprocserver_key(clsid: &GUID) -> String {
    let [b0, b1, b2, b3, b4, b5, b6, b7] = clsid.data4;
    format!(
        "CLSID\\{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}\\InprocServer32",
        clsid.data1,
        clsid.data2,
        clsid.data3,
        b0,
        b1,
        b2,
        b3,
        b4,
        b5,
        b6,
        b7
    )
}

/// Resolve the DLL implementing a COM CLSID. Vendor MFTs (NVIDIA `nvEncMFT*.dll`, AMD
/// `amd*.dll`, Intel `mfx_mft_*.dll`) are identified from this path when the hardware URL
/// is unavailable, which avoids trusting a possibly generic friendly name.
fn clsid_module_path(clsid: &GUID) -> Option<String> {
    let subkey = clsid_inprocserver_key(clsid);
    let subkey_wide: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();

    let mut size = 0u32;
    // SAFETY: `subkey_wide` is a valid null-terminated string; a size query with a null data
    // buffer is permitted and writes the required byte count to `size`.
    let status = unsafe {
        RegGetValueW(
            HKEY_CLASSES_ROOT,
            PCWSTR(subkey_wide.as_ptr()),
            PCWSTR::null(),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS && status != ERROR_MORE_DATA {
        return None;
    }
    if size < 2 {
        return None;
    }

    let mut buffer = vec![0u16; (size as usize).div_ceil(2) + 1];
    let mut written = (buffer.len() * 2) as u32;
    // SAFETY: `buffer` is writable for `written` bytes and `subkey_wide` is null-terminated.
    let status = unsafe {
        RegGetValueW(
            HKEY_CLASSES_ROOT,
            PCWSTR(subkey_wide.as_ptr()),
            PCWSTR::null(),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut written),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }

    let len = buffer
        .iter()
        .position(|&code_unit| code_unit == 0)
        .unwrap_or(buffer.len());
    if len == 0 {
        None
    } else {
        Some(String::from_utf16_lossy(&buffer[..len]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_clsid_inprocserver_registry_key() {
        let clsid = GUID::from_u128(0x6821_c42b_65a4_4e82_99bc_9a88_205e_cd0c);
        assert_eq!(
            clsid_inprocserver_key(&clsid),
            "CLSID\\{6821C42B-65A4-4E82-99BC-9A88205ECD0C}\\InprocServer32"
        );
    }

    #[test]
    fn deduplicates_encoder_infos_by_public_id() {
        let info = |name: &str| HardwareEncoderInfo {
            id: "mf-h264-nvenc".to_string(),
            friendly_name: name.to_string(),
            codec: VideoCodec::H264,
            vendor: EncoderVendor::Nvenc,
            preference: EncoderPreference::Nvenc,
            is_hardware: true,
            priority: 0,
        };
        let software = HardwareEncoderInfo {
            id: "mf-h264-software".to_string(),
            friendly_name: "Microsoft H264 Video Encoder MFT".to_string(),
            codec: VideoCodec::H264,
            vendor: EncoderVendor::Software,
            preference: EncoderPreference::Software,
            is_hardware: false,
            priority: 4,
        };

        let deduped = deduplicate_encoder_infos(vec![
            info("NVIDIA H.264 Encoder MFT"),
            info("NVIDIA H.264 Encoder MFT (GPU 1)"),
            software,
        ]);

        assert_eq!(deduped.len(), 2);
        assert_eq!(deduped[0].id, "mf-h264-nvenc");
        assert_eq!(deduped[1].id, "mf-h264-software");
    }
}
