//! Video encoding backends and Annex-B bitstream utilities for `cliprs`.
//!
//! - **Windows (`#[cfg(target_os = "windows")]`)**: Zero-copy Direct3D 11 GPU Video Processor
//!   (`BGRA8 -> NV12` + hardware scaling) feeding Media Foundation hardware `IMFTransform` MFTs
//!   prioritized as **NVENC -> AMD AMF -> Intel QuickSync -> other HW MFT -> software MFT**.
//!   Hardware MFTs are gated behind DXGI GPU vendor detection ([`windows::gpu`]);
//!   vendor attribution uses the MFT hardware URL, declared vendor ID, and CLSID
//!   implementation module before the friendly name. NVENC is only offered when an
//!   NVIDIA adapter is present, AMF behind AMD, and QuickSync behind Intel.
//! - **macOS / Linux**: Real-time streaming [`ffmpeg_pipe::FfmpegPipeEncoder`] (Apple
//!   VideoToolbox hardware acceleration on macOS, `libx264`/`libx265` ultrafast/zerolatency
//!   fallback) plus zero-dependency [`fallback::PureRustH264Encoder`] Constrained Baseline
//!   `I_PCM` fallback when `ffmpeg` is unavailable.
//! - **Cross-platform bitstream utilities**: [`nal`] Annex-B NAL parser, parameter-set
//!   extractor (`SPS+PPS` / `VPS+SPS+PPS`), IDR keyframe detector, and streaming AU assembler.

pub mod eligibility;
pub mod fallback;
pub mod ffmpeg_pipe;
#[cfg(all(target_os = "linux", feature = "ffmpeg-next"))]
pub mod linux_ffmpeg_next;
pub mod nal;
#[cfg(target_os = "windows")]
pub mod windows;

pub use eligibility::{
    encoder_descriptor_is_eligible, encoder_preference_is_offered, first_eligible_encoder,
    pci_device_id_from_symbolic_link, pci_vendor_id_from_symbolic_link,
    sanitize_encoder_preference, DetectedGpuVendors, EncoderVendorEvidence, ResolvedEncoderVendor,
    PCI_VENDOR_ID_AMD, PCI_VENDOR_ID_ATI, PCI_VENDOR_ID_INTEL, PCI_VENDOR_ID_NVIDIA,
};

use std::fmt;

#[cfg(not(target_os = "windows"))]
use cliprs_common::ClipError;
#[cfg(target_os = "windows")]
pub use cliprs_common::D3D11DeviceHandle;
pub use cliprs_common::{
    AudioEncoder, EncodedAudioPacket, EncodedVideoPacket, EncoderConfig, EncoderPreference,
    ResolutionPreset, Result, VideoCodec, VideoEncoder,
};
pub use fallback::PureRustH264Encoder;
pub use ffmpeg_pipe::{FfmpegBackend, FfmpegPipeEncoder};
pub use nal::{
    contains_keyframe, extract_parameter_sets, iter_annex_b_nals, normalize_to_4byte_annex_b,
    AnnexBAuAssembler, AnnexBNal, ParameterSetCache,
};
#[cfg(target_os = "windows")]
pub use windows::gpu::{GpuAdapterInfo, GpuPciVendor, GpuVendorPresence};

/// Platform-specific shared GPU device handle accepted by [`create_video_encoder`].
///
/// On Windows this is [`cliprs_common::D3D11DeviceHandle`] (for zero-copy WGC texture sharing).
/// On non-Windows targets this aliases `()`, so `create_video_encoder(&cfg, None)` compiles
/// uniformly across all platforms without `#[cfg]` noise.
#[cfg(target_os = "windows")]
pub type PlatformDeviceHandle = D3D11DeviceHandle;

/// Platform-specific shared GPU device handle (unused on non-Windows targets).
#[cfg(not(target_os = "windows"))]
pub type PlatformDeviceHandle = ();

/// Hardware or software vendor family for an enumerated video encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EncoderVendor {
    Nvenc,
    Amf,
    QuickSync,
    AppleVideoToolbox,
    Software,
    Other,
}

impl EncoderVendor {
    /// Short lowercase slug used inside stable encoder identifiers.
    pub fn slug(self) -> &'static str {
        match self {
            Self::Nvenc => "nvenc",
            Self::Amf => "amf",
            Self::QuickSync => "quicksync",
            Self::AppleVideoToolbox => "videotoolbox",
            Self::Software => "software",
            Self::Other => "hardware",
        }
    }
}

impl fmt::Display for EncoderVendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Nvenc => "NVIDIA NVENC",
            Self::Amf => "AMD AMF",
            Self::QuickSync => "Intel QuickSync",
            Self::AppleVideoToolbox => "Apple VideoToolbox",
            Self::Software => "Software",
            Self::Other => "Hardware",
        };
        f.write_str(label)
    }
}

/// Cross-platform metadata describing an available video encoder (used by GUI settings and CLI doctor).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderDescriptor {
    /// Stable cliprs encoder identifier (e.g. `"mf-h264-nvenc"`, `"ffmpeg-h264-videotoolbox"`).
    pub id: String,
    /// Human-readable friendly name for display in settings UI.
    pub name: String,
    /// Supported output video codec.
    pub codec: VideoCodec,
    /// Hardware or software vendor family.
    pub vendor: EncoderVendor,
    /// Matching [`EncoderPreference`] value to select this vendor family.
    pub preference: EncoderPreference,
    /// `true` when backed by dedicated GPU/ASIC hardware encoding.
    pub is_hardware: bool,
}

/// Classify an encoder friendly name into `(vendor, preference, priority_rank)`.
///
/// Priority order (lower = preferred under [`EncoderPreference::Auto`]):
/// `0` = NVENC / Apple VideoToolbox -> `1` = AMD AMF -> `2` = Intel QuickSync ->
/// `3` = other hardware -> `4` = software.
pub fn classify_encoder_vendor(
    friendly_name: &str,
    is_hardware: bool,
) -> (EncoderVendor, EncoderPreference, u8) {
    if !is_hardware {
        return (EncoderVendor::Software, EncoderPreference::Software, 4);
    }

    let lower = friendly_name.to_ascii_lowercase();
    if lower.contains("nvidia") || lower.contains("nvenc") {
        (EncoderVendor::Nvenc, EncoderPreference::Nvenc, 0)
    } else if lower.contains("amd") || lower.contains("amf") || lower.contains("radeon") {
        (EncoderVendor::Amf, EncoderPreference::Amf, 1)
    } else if lower.contains("intel")
        || lower.contains("quick sync")
        || lower.contains("quicksync")
        || lower.contains("qsv")
    {
        (EncoderVendor::QuickSync, EncoderPreference::QuickSync, 2)
    } else if lower.contains("videotoolbox") || lower.contains("apple") {
        (EncoderVendor::AppleVideoToolbox, EncoderPreference::Auto, 0)
    } else {
        (EncoderVendor::Other, EncoderPreference::Auto, 3)
    }
}

/// Keep the first item for each available key, preserving order. Items without a key are all
/// retained because the absence of an identity must not cause distinct items to be merged.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn deduplicate_by_key<T, K>(
    items: impl IntoIterator<Item = T>,
    key: impl Fn(&T) -> Option<K>,
) -> Vec<T>
where
    K: Eq + std::hash::Hash,
{
    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter(|item| match key(item) {
            Some(key) => seen.insert(key),
            None => true,
        })
        .collect()
}

/// Enumerate all available video encoders for `codec` on the current platform, ordered best-first.
pub fn available_encoders(codec: VideoCodec) -> Vec<EncoderDescriptor> {
    #[cfg(target_os = "windows")]
    {
        // Defense in depth: MFT discovery already gates vendor MFTs on DXGI adapters, but
        // filter again here so a classification slip can never leak a phantom hardware
        // option into settings/CLI output.
        let presence = windows::gpu::GpuVendorPresence::cached().detected_vendors();
        let mut list: Vec<EncoderDescriptor> = windows::enumerate::available_all_mf_encoders(codec)
            .into_iter()
            .map(|info| info.to_descriptor())
            .filter(|descriptor| encoder_descriptor_is_eligible(descriptor, presence))
            .collect();
        if codec == VideoCodec::H264 {
            list.push(pure_rust_h264_descriptor());
        }
        list
    }

    #[cfg(not(target_os = "windows"))]
    {
        let mut list: Vec<EncoderDescriptor> = Vec::new();
        #[cfg(all(target_os = "linux", feature = "ffmpeg-next"))]
        {
            list.extend(linux_ffmpeg_next::available_ffmpeg_next_encoders(codec));
        }
        list.extend(
            ffmpeg_pipe::available_ffmpeg_backends(codec)
                .into_iter()
                .map(|backend| {
                    let (vendor, preference) = if backend.is_hardware() {
                        (EncoderVendor::AppleVideoToolbox, EncoderPreference::Auto)
                    } else {
                        (EncoderVendor::Software, EncoderPreference::Software)
                    };
                    EncoderDescriptor {
                        id: backend.cliprs_id().to_string(),
                        name: backend.friendly_name().to_string(),
                        codec: backend.codec(),
                        vendor,
                        preference,
                        is_hardware: backend.is_hardware(),
                    }
                }),
        );

        if codec == VideoCodec::H264 {
            list.push(pure_rust_h264_descriptor());
        }
        list
    }
}

fn pure_rust_h264_descriptor() -> EncoderDescriptor {
    EncoderDescriptor {
        id: "pure-rust-h264".to_string(),
        name: "Pure-Rust H.264 Baseline Fallback (I_PCM)".to_string(),
        codec: VideoCodec::H264,
        vendor: EncoderVendor::Software,
        preference: EncoderPreference::Software,
        is_hardware: false,
    }
}

/// Construct the best platform [`VideoEncoder`] for `config`.
///
/// - **Windows**: returns a [`windows::MfVideoEncoder`] sharing `d3d11_device` (when supplied
///   by `cliprs-capture`) for zero-copy GPU encoding.
/// - **macOS / Linux**: selects [`FfmpegPipeEncoder`] (preferring Apple VideoToolbox hardware
///   acceleration on macOS, or `libx264`/`libx265`) when `ffmpeg` is present, falling back to
///   zero-dependency [`PureRustH264Encoder`] for H.264 when `ffmpeg` is unavailable.
pub fn create_video_encoder(
    config: &EncoderConfig,
    d3d11_device: Option<PlatformDeviceHandle>,
) -> Result<Box<dyn VideoEncoder>> {
    create_video_encoder_with_preset(config, ResolutionPreset::Source, d3d11_device)
}

/// Construct the best platform [`VideoEncoder`] with an explicit GPU/encoder [`ResolutionPreset`].
pub fn create_video_encoder_with_preset(
    config: &EncoderConfig,
    resolution: ResolutionPreset,
    d3d11_device: Option<PlatformDeviceHandle>,
) -> Result<Box<dyn VideoEncoder>> {
    config.validate()?;

    #[cfg(target_os = "windows")]
    {
        let encoder =
            windows::MfVideoEncoder::new(config, d3d11_device).with_resolution_preset(resolution);
        Ok(Box::new(encoder))
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = d3d11_device;
        #[cfg(all(target_os = "linux", feature = "ffmpeg-next"))]
        match linux_ffmpeg_next::FfmpegNextEncoder::with_resolution_preset(config, resolution) {
            Ok(enc) => return Ok(Box::new(enc)),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "ffmpeg-next video encoder unavailable; falling back to ffmpeg pipe"
                );
            }
        }
        let _ = resolution;
        match FfmpegPipeEncoder::new(config) {
            Ok(enc) => Ok(Box::new(enc)),
            Err(ffmpeg_err) => {
                if config.codec == VideoCodec::H264 {
                    tracing::warn!(
                        error = %ffmpeg_err,
                        "ffmpeg video encoder unavailable; falling back to pure-rust-h264"
                    );
                    Ok(Box::new(PureRustH264Encoder::new()))
                } else {
                    Err(ClipError::Encoder(format!(
                        "no {} encoder available on this platform ({ffmpeg_err})",
                        config.codec
                    )))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use cliprs_common::CapturedFrame;

    use super::*;

    #[test]
    fn vendor_classification_enforces_priority_order() {
        let nv = classify_encoder_vendor("NVIDIA H.264 Encoder MFT", true);
        let amd = classify_encoder_vendor("AMDh264Encoder", true);
        let qsv = classify_encoder_vendor("Intel® Quick Sync Video H.264 Encoder MFT", true);
        let other = classify_encoder_vendor("Generic Hardware H.264 MFT", true);
        let sw = classify_encoder_vendor("Microsoft H264 Video Encoder MFT", false);

        assert_eq!(nv, (EncoderVendor::Nvenc, EncoderPreference::Nvenc, 0));
        assert_eq!(amd, (EncoderVendor::Amf, EncoderPreference::Amf, 1));
        assert_eq!(
            qsv,
            (EncoderVendor::QuickSync, EncoderPreference::QuickSync, 2)
        );
        assert_eq!(other, (EncoderVendor::Other, EncoderPreference::Auto, 3));
        assert_eq!(
            sw,
            (EncoderVendor::Software, EncoderPreference::Software, 4)
        );

        assert!(nv.2 < amd.2 && amd.2 < qsv.2 && qsv.2 < other.2 && other.2 < sw.2);
    }

    #[test]
    fn deduplicate_by_key_keeps_first_entry_and_preserves_order() {
        let entries = vec![
            (Some(2), "first"),
            (Some(1), "second"),
            (Some(2), "duplicate"),
            (Some(3), "third"),
            (Some(1), "another duplicate"),
        ];

        let unique = deduplicate_by_key(entries, |entry| entry.0);

        assert_eq!(
            unique,
            vec![(Some(2), "first"), (Some(1), "second"), (Some(3), "third")]
        );
    }

    #[test]
    fn deduplicate_by_key_preserves_distinct_and_missing_identities() {
        let entries = vec![
            (Some(1), "shared friendly name"),
            (Some(2), "shared friendly name"),
            (None, "shared friendly name"),
            (None, "shared friendly name"),
        ];

        let unique = deduplicate_by_key(entries.iter().copied(), |entry| entry.0);

        assert_eq!(unique, entries);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn available_encoders_never_include_absent_gpu_vendor_hardware() {
        let presence = windows::gpu::GpuVendorPresence::cached().detected_vendors();
        for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
            for encoder in available_encoders(codec) {
                assert!(
                    eligibility::encoder_descriptor_is_eligible(&encoder, presence),
                    "phantom hardware encoder offered without matching GPU: {encoder:?}"
                );
            }
        }
    }

    #[test]
    fn available_encoders_includes_h264_backends() {
        let encoders = available_encoders(VideoCodec::H264);
        assert!(
            !encoders.is_empty(),
            "at least pure-rust-h264 must always be available"
        );
        assert!(encoders.iter().any(|e| e.id == "pure-rust-h264"));
        assert!(encoders.iter().all(|e| e.codec == VideoCodec::H264));
    }

    #[test]
    fn factory_creates_working_h264_encoder() {
        let cfg = EncoderConfig {
            codec: VideoCodec::H264,
            preference: EncoderPreference::Auto,
            bitrate_kbps: 2_000,
            keyframe_interval_secs: 1,
            low_latency: true,
        };
        let mut enc = create_video_encoder(&cfg, None).expect("create_video_encoder");
        assert_eq!(enc.codec(), VideoCodec::H264);
        enc.init(160, 120, 30, &cfg).expect("init");

        let mut packets = Vec::new();
        for i in 0..35u32 {
            let stride = 160 * 4;
            let data = Bytes::from(vec![((i * 7) & 0xFF) as u8; (stride * 120) as usize]);
            let frame = CapturedFrame::from_cpu_bgra(i64::from(i) * 33_333, 160, 120, stride, data);
            packets.extend(enc.encode(&frame).expect("encode"));
        }
        packets.extend(enc.flush().expect("flush"));

        assert!(!packets.is_empty());
        assert!(packets.iter().any(|p| p.is_keyframe));
        assert!(enc.codec_config().is_some());
    }
}
