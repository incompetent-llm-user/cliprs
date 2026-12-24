//! Windows Media Foundation hardware H.264 / HEVC video encoder backend.
//!
//! Implements zero-copy GPU encoding from WGC `ID3D11Texture2D` (BGRA8) frames via:
//! 1. [`enumerate`]: `MFTEnumEx` discovery & vendor prioritization (NVENC -> AMF -> QuickSync -> SW),
//!    gated by [`gpu`]: DXGI adapter vendor detection plus MFT hardware URL / declared vendor ID /
//!    CLSID implementation-module evidence so NVENC/AMF/QuickSync are only offered when the
//!    matching GPU is physically present.
//! 2. [`video_processor`]: D3D11 `ID3D11VideoProcessor` GPU BGRA8 -> NV12 conversion & scaling.
//! 3. [`mf_encoder`]: `IMFDXGIDeviceManager` + `IMFTransform` + `ICodecAPI` hardware MFT encoder.

pub mod enumerate;
pub mod gpu;
pub mod mf_encoder;
pub mod video_processor;

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use cliprs_common::{ClipError, Result, VideoCodec};
use windows::Win32::Foundation::{VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::Media::MediaFoundation::{
    MFStartup, MFVideoFormat_H264, MFVideoFormat_HEVC, MFSTARTUP_NOSOCKET, MF_VERSION,
};
use windows::Win32::System::Com::{CoDecrementMTAUsage, CoIncrementMTAUsage, CO_MTA_USAGE_COOKIE};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
};
use windows_core::GUID;

pub use enumerate::{available_hardware_encoders, HardwareEncoderInfo};
pub use gpu::{GpuAdapterInfo, GpuPciVendor, GpuVendorPresence};
pub use mf_encoder::MfVideoEncoder;
pub use video_processor::GpuVideoProcessor;

/// Process-lifetime Media Foundation initialization state.
///
/// Repeatedly cycling `MFStartup` -> `MFShutdown` down to refcount 0 tears down `RTWorkQ.dll`
/// while async hardware MFT callbacks (notably NVIDIA `nvEncMFTH264x.dll`) can still be in
/// flight, causing intermittent `0xC0000005` crashes in `ntdll.dll`. Keeping MF initialized
/// for the process lifetime (matching Chromium/OBS) prevents that teardown race.
static MF_INITIALIZED: OnceLock<std::result::Result<(), String>> = OnceLock::new();

/// Thread-agnostic RAII guard ensuring the process MTA remains initialized across COM calls
/// (`MFTEnumEx`, `ActivateObject`, hardware MFTs) even when moved across Rust threads.
pub(crate) struct MtaUsageGuard {
    cookie: isize,
}

impl MtaUsageGuard {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: `CoIncrementMTAUsage` initializes/pins the implicit MTA for the process and
        // returns an opaque cookie valid to release from any thread via `CoDecrementMTAUsage`.
        let cookie = unsafe { CoIncrementMTAUsage() }
            .map_err(|e| ClipError::Encoder(format!("CoIncrementMTAUsage failed: {e}")))?;
        Ok(Self {
            cookie: cookie.0 as isize,
        })
    }
}

impl Drop for MtaUsageGuard {
    fn drop(&mut self) {
        if self.cookie != 0 {
            // SAFETY: Paired 1-to-1 with `CoIncrementMTAUsage` above.
            let _ = unsafe { CoDecrementMTAUsage(CO_MTA_USAGE_COOKIE(self.cookie as *mut c_void)) };
            self.cookie = 0;
        }
    }
}

/// Guard ensuring COM MTA usage and Media Foundation are initialized.
///
/// Always place this as the *last* field in any owning struct so all Media Foundation
/// COM objects are released before `CoDecrementMTAUsage` executes.
pub(crate) struct MfSessionGuard {
    _mta: MtaUsageGuard,
}

impl MfSessionGuard {
    pub(crate) fn new() -> Result<Self> {
        let mta = MtaUsageGuard::new()?;
        let res = MF_INITIALIZED.get_or_init(|| {
            // SAFETY: Called once per process; avoids cycling `RTWorkQ.dll` shutdown across
            // async hardware encoder lifetimes.
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(|e| e.to_string())
        });
        if let Err(err) = res {
            return Err(ClipError::Encoder(format!("MFStartup failed: {err}")));
        }
        Ok(Self { _mta: mta })
    }
}

/// Standard Media Foundation video subtype GUID for AV1 (`FCC('AV01')`).
const MF_VIDEO_FORMAT_AV1: GUID = GUID::from_u128(0x3130_5641_0000_0010_8000_00AA_0038_9B71);

/// Map `cliprs_common::VideoCodec` to its Media Foundation output subtype GUID.
#[inline]
pub(crate) fn codec_to_mf_subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MF_VIDEO_FORMAT_AV1,
    }
}

/// Pack two `u32` values into the Media Foundation `UINT64` attribute layout (`MFSetAttributeSize` /
/// `MFSetAttributeRatio`).
#[inline]
pub(crate) const fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Convert microseconds to Media Foundation 100-nanosecond (HNS) units.
#[inline]
pub(crate) const fn us_to_hns(us: i64) -> i64 {
    us.saturating_mul(10)
}

/// Convert Media Foundation 100-nanosecond (HNS) units to microseconds.
#[inline]
pub(crate) const fn hns_to_us(hns: i64) -> i64 {
    hns / 10
}

/// Construct a `VT_UI4` COM `VARIANT` for `ICodecAPI::SetValue`.
#[inline]
pub(crate) fn variant_u32(val: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: val },
            }),
        },
    }
}

/// Construct a `VT_BOOL` COM `VARIANT` for `ICodecAPI::SetValue`.
#[inline]
pub(crate) fn variant_bool(val: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: if val { VARIANT_TRUE } else { VARIANT_FALSE },
                },
            }),
        },
    }
}
