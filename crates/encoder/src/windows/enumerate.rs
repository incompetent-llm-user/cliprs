//! Media Foundation Transform (MFT) hardware & software video encoder discovery.
//!
//! Uses `MFTEnumEx` against `MFT_CATEGORY_VIDEO_ENCODER` and classifies discovered MFTs
//! by GPU vendor priority: **NVENC -> AMD AMF -> Intel QuickSync -> other hardware -> software**.
//!
//! Hardware MFTs are gated behind [`super::gpu`] DXGI adapter detection: an MFT
//! classified as NVENC/AMF/QuickSync is only offered when a matching physical GPU vendor
//! is actually present, so driver leftovers never advertise encoders for absent GPUs.

use std::ptr;

use cliprs_common::{ClipError, EncoderPreference, Result, VideoCodec};
use tracing::{debug, warn};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFTransform, MFMediaType_Video, MFTEnumEx, MFT_FRIENDLY_NAME_Attribute,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_REGISTER_TYPE_INFO,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows_core::PWSTR;

use crate::{classify_encoder_vendor, EncoderDescriptor, EncoderVendor};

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
    pub activate: IMFActivate,
}

/// Enumerate all available hardware video encoder MFTs for `codec`, sorted by vendor priority
/// (`NVENC -> AMD AMF -> Intel QuickSync -> other hardware`).
pub fn available_hardware_encoders(codec: VideoCodec) -> Vec<HardwareEncoderInfo> {
    let Ok(_guard) = MfSessionGuard::new() else {
        return Vec::new();
    };
    let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    enumerate_mfts_with_flags(codec, flags, true)
        .into_iter()
        .map(|entry| entry.info)
        .collect()
}

/// Enumerate both hardware and software video encoder MFTs for `codec` (for GUI settings / diagnostics).
pub(crate) fn available_all_mf_encoders(codec: VideoCodec) -> Vec<HardwareEncoderInfo> {
    let Ok(_guard) = MfSessionGuard::new() else {
        return Vec::new();
    };
    let mut results: Vec<HardwareEncoderInfo> = enumerate_mfts_with_flags(
        codec,
        MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0),
        true,
    )
    .into_iter()
    .map(|e| e.info)
    .collect();

    let sw_flags = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_SYNCMFT.0
            | MFT_ENUM_FLAG_ASYNCMFT.0
            | MFT_ENUM_FLAG_LOCALMFT.0
            | MFT_ENUM_FLAG_SORTANDFILTER.0,
    );
    for entry in enumerate_mfts_with_flags(codec, sw_flags, false) {
        if !results
            .iter()
            .any(|existing| existing.friendly_name == entry.info.friendly_name)
        {
            results.push(entry.info);
        }
    }

    results.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.friendly_name.cmp(&b.friendly_name))
    });
    results
}

/// Select and activate the best Media Foundation video encoder MFT for `(codec, preference)`.
///
/// Caller must hold an active [`MfSessionGuard`].
pub(crate) fn select_and_activate_mft(
    codec: VideoCodec,
    preference: EncoderPreference,
) -> Result<(HardwareEncoderInfo, IMFActivate, IMFTransform)> {
    let hw_flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    let sw_flags = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_SYNCMFT.0
            | MFT_ENUM_FLAG_ASYNCMFT.0
            | MFT_ENUM_FLAG_LOCALMFT.0
            | MFT_ENUM_FLAG_SORTANDFILTER.0,
    );

    let mut candidates: Vec<EnumeratedMft> = Vec::new();

    // Fail fast with a clear reason when the user explicitly requested a hardware
    // vendor whose GPU is not present in this system.
    let requested_vendor = match preference {
        EncoderPreference::Nvenc => Some(EncoderVendor::Nvenc),
        EncoderPreference::Amf => Some(EncoderVendor::Amf),
        EncoderPreference::QuickSync => Some(EncoderVendor::QuickSync),
        _ => None,
    };
    if let Some(vendor) = requested_vendor {
        let presence = GpuVendorPresence::cached();
        if !presence.is_encoder_vendor_present(vendor) {
            return Err(ClipError::Encoder(format!(
                "{vendor} encoder requested but no matching GPU was detected via DXGI ({}); \
                 select a different encoder or Auto",
                presence.summary()
            )));
        }
    }

    match preference {
        EncoderPreference::Auto => {
            candidates.extend(enumerate_mfts_with_flags(codec, hw_flags, true));
            candidates.extend(enumerate_mfts_with_flags(codec, sw_flags, false));
        }
        EncoderPreference::Nvenc | EncoderPreference::Amf | EncoderPreference::QuickSync => {
            let hw = enumerate_mfts_with_flags(codec, hw_flags, true);
            for entry in hw {
                if entry.info.preference == preference {
                    candidates.push(entry);
                }
            }
        }
        EncoderPreference::Software => {
            candidates.extend(enumerate_mfts_with_flags(codec, sw_flags, false));
        }
    }

    if candidates.is_empty() {
        return Err(ClipError::Encoder(format!(
            "no Media Foundation video encoder MFT found for codec={codec}, preference={preference}"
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

fn enumerate_mfts_with_flags(
    codec: VideoCodec,
    flags: MFT_ENUM_FLAG,
    is_hardware: bool,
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
            let friendly_name = read_friendly_name(&activate).unwrap_or_else(|| {
                if is_hardware {
                    format!("Hardware {} Encoder MFT", codec.as_str().to_uppercase())
                } else {
                    format!("Software {} Encoder MFT", codec.as_str().to_uppercase())
                }
            });

            let (vendor, preference, priority) =
                classify_encoder_vendor(&friendly_name, is_hardware);

            // Gate hardware MFTs behind actual GPU vendor presence: driver packages can
            // register NVENC/AMF/QuickSync MFTs even when no matching GPU is installed.
            // Offering those encoders would always fail at activation time.
            if is_hardware
                && !GpuVendorPresence::cached().is_encoder_vendor_present(vendor)
            {
                warn!(
                    name = %friendly_name,
                    vendor = ?vendor,
                    %codec,
                    "skipping hardware encoder MFT: no matching GPU vendor detected via DXGI"
                );
                continue;
            }

            let id = format!("mf-{}-{}", codec.as_str(), vendor.slug());

            entries.push(EnumeratedMft {
                info: HardwareEncoderInfo {
                    id,
                    friendly_name,
                    codec,
                    vendor,
                    preference,
                    is_hardware,
                    priority,
                },
                activate,
            });
        }
        CoTaskMemFree(Some(activates_ptr.cast()));
    }

    entries.sort_by(|a, b| {
        a.info
            .priority
            .cmp(&b.info.priority)
            .then_with(|| a.info.friendly_name.cmp(&b.info.friendly_name))
    });
    entries
}

fn read_friendly_name(activate: &IMFActivate) -> Option<String> {
    let mut wide_ptr = PWSTR::null();
    let mut wide_len: u32 = 0;

    // SAFETY: `GetAllocatedString` allocates a null-terminated UTF-16 buffer via COM task memory
    // which we convert and free with `CoTaskMemFree`.
    let res = unsafe {
        activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut wide_ptr, &mut wide_len)
    };
    if res.is_err() || wide_ptr.is_null() {
        return None;
    }

    // SAFETY: `wide_ptr` is valid for `wide_len` UTF-16 code units until `CoTaskMemFree`.
    let name = unsafe {
        let slice = std::slice::from_raw_parts(wide_ptr.0, wide_len as usize);
        let decoded = String::from_utf16_lossy(slice);
        CoTaskMemFree(Some(wide_ptr.0.cast()));
        decoded
    };
    Some(name)
}
