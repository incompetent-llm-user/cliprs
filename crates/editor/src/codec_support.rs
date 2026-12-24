//! Playback codec compatibility checks for recorded clips.
//!
//! cliprs records H.264/HEVC into MP4 and AV1 into WebM. In-app playback decodes
//! WebM through an external `ffmpeg` binary on every platform, while MP4 playback on
//! Windows relies on system Media Foundation decoder MFTs. Systems without the HEVC
//! Video Extensions package (or an AV1 decoder) cannot play back clips recorded with
//! those codecs, and the failure only surfaces later as a generic decode error.
//!
//! This module probes a clip and checks, *before* playback starts, whether the decode
//! backend that [`crate::playback::ContinuousVideoDecoder`] would select can actually
//! decode the clip's codec, so the UI can warn the user with actionable guidance.

use std::path::Path;

use cliprs_common::{ClipError, FfmpegBinary, Result, VideoCodec};

use crate::demux::{probe_clip, ClipProbe};
use crate::webm_probe::is_webm_path;

/// Playback compatibility report for one clip on the current system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecPlaybackSupport {
    /// Video codec used by the clip.
    pub codec: VideoCodec,
    /// Decode backend that in-app playback would use for this clip.
    pub decoder_backend: DecoderBackend,
    /// `true` when the selected backend can decode this codec on the current system.
    pub can_decode: bool,
    /// Human-readable detail; contains remediation guidance when `can_decode == false`.
    pub detail: String,
}

/// System-wide decode backend preflight report for logs and `cliprs info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaDecodeReport {
    /// Located `ffmpeg` executable and how it was discovered, if any.
    pub ffmpeg: Option<FfmpegBinary>,
    /// Per-codec support for the container cliprs records that codec in
    /// (H.264/HEVC in MP4, AV1 in WebM).
    pub codecs: Vec<CodecPlaybackSupport>,
}

impl MediaDecodeReport {
    /// `true` when every codec cliprs can record is decodable on this system.
    pub fn all_codecs_decodable(&self) -> bool {
        self.codecs.iter().all(|support| support.can_decode)
    }

    /// Human-readable report lines suitable for `cliprs info` and startup logging.
    pub fn summary_lines(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(self.codecs.len() + 1);
        lines.push(match &self.ffmpeg {
            Some(bin) => format!("ffmpeg: {} [{}]", bin.path.display(), bin.source.label()),
            None => "ffmpeg: not found (external or bundled ffmpeg unavailable)".to_string(),
        });

        for support in &self.codecs {
            lines.push(format!(
                "{} ({}): {} via {}",
                support.codec.display_label(),
                container_label(support.codec),
                if support.can_decode {
                    "OK"
                } else {
                    "UNAVAILABLE"
                },
                support.decoder_backend.label()
            ));
            if !support.can_decode {
                lines.push(format!("  {}", support.detail));
            }
        }

        if self.ffmpeg.is_some()
            && self
                .codecs
                .iter()
                .any(|support| support.decoder_backend == DecoderBackend::MediaFoundation)
        {
            lines.push(
                "note: ffmpeg is available for WebM clips; MP4 playback uses Media Foundation"
                    .to_string(),
            );
        }

        lines
    }
}

/// Container cliprs records `codec` in.
fn container_label(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 | VideoCodec::Hevc => "MP4",
        VideoCodec::Av1 => "WebM",
    }
}

/// Decode backend selected for a clip, mirroring
/// [`crate::playback::ContinuousVideoDecoder::open`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderBackend {
    /// External `ffmpeg` process (all WebM clips; all clips on macOS/Linux).
    Ffmpeg,
    /// Windows Media Foundation `IMFSourceReader` (MP4 clips on Windows).
    MediaFoundation,
}

impl DecoderBackend {
    /// Human-readable backend label for UI display.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::MediaFoundation => "Windows Media Foundation",
        }
    }
}

/// Media Foundation `MF_E_TOPO_CODEC_NOT_FOUND`: no decoder transform for the codec.
#[cfg(target_os = "windows")]
pub(crate) const MF_E_TOPO_CODEC_NOT_FOUND: i32 = 0xC00D5212u32 as i32;
/// Media Foundation `MF_E_INVALIDMEDIATYPE`; observed when no decoder can negotiate RGB32.
#[cfg(target_os = "windows")]
pub(crate) const MF_E_INVALIDMEDIATYPE: i32 = 0xC00D36B4u32 as i32;

#[cfg(target_os = "windows")]
fn is_missing_decoder_hresult(code: i32) -> bool {
    code == MF_E_TOPO_CODEC_NOT_FOUND || code == MF_E_INVALIDMEDIATYPE
}

/// `true` when `error` is Media Foundation's "no decoder found for this codec" failure.
///
/// Some MF call sites wrap the HRESULT into an [`ClipError::Editor`] string, so the
/// code is also recognized textually. This keeps fallback decisions working for both
/// the structured [`ClipError::Windows`] variant and historical string-wrapped errors.
pub(crate) fn is_missing_decoder_error(error: &ClipError) -> bool {
    match error {
        #[cfg(target_os = "windows")]
        ClipError::Windows(err) => is_missing_decoder_hresult(err.code().0),
        ClipError::Editor(message) => {
            let upper = message.to_ascii_uppercase();
            upper.contains("C00D5212") || upper.contains("C00D36B4")
        }
        _ => false,
    }
}

/// Decide whether a failed Media Foundation decode should retry through FFmpeg.
///
/// `support` may be `None` when the clip could not be probed; a specific
/// missing-decoder HRESULT still permits the retry. Unrelated MF errors are only
/// retried when preflight already says the selected backend cannot decode the codec.
pub(crate) fn should_fallback_to_ffmpeg(
    error: &ClipError,
    support: Option<&CodecPlaybackSupport>,
    ffmpeg: Option<&FfmpegBinary>,
) -> bool {
    ffmpeg.is_some()
        && (is_missing_decoder_error(error) || support.is_some_and(|support| !support.can_decode))
}

/// Build the user-facing error when both Media Foundation and the FFmpeg fallback fail.
pub(crate) fn ffmpeg_fallback_failure(
    codec: VideoCodec,
    mf_error: &ClipError,
    ffmpeg: &FfmpegBinary,
    ffmpeg_error: &ClipError,
) -> ClipError {
    ClipError::Editor(format!(
        "Media Foundation could not decode this {} clip ({mf_error}). \
         FFmpeg fallback via {} ({}) failed: {ffmpeg_error}",
        codec.display_label(),
        ffmpeg.path.display(),
        ffmpeg.source.label()
    ))
}

/// Probe `path` and report whether this system can decode its video track.
pub fn check_clip_playback_compatibility(path: &Path) -> Result<CodecPlaybackSupport> {
    let probe = probe_clip(path)?;
    Ok(playback_support_for(path, &probe))
}

/// Report playback compatibility for an already-probed clip without re-parsing it.
///
/// `path` selects the decode backend exactly like
/// [`crate::playback::ContinuousVideoDecoder::open`] does (`.webm` -> ffmpeg,
/// otherwise Media Foundation on Windows / ffmpeg elsewhere).
pub fn playback_support_for(path: &Path, probe: &ClipProbe) -> CodecPlaybackSupport {
    let backend = select_decoder_backend(path);
    match backend {
        DecoderBackend::Ffmpeg => {
            ffmpeg_support(probe.video_codec, cliprs_common::locate_ffmpeg().as_ref())
        }
        DecoderBackend::MediaFoundation => mf_support(probe.video_codec),
    }
}

/// Preflight every codec cliprs can record against the decode backends that
/// playback would actually use on this system.
///
/// Used by startup logging and `cliprs info`; never touches clip files and never
/// loads a bundled decoder. On Windows this enumerates Media Foundation decoder
/// MFTs for H.264/HEVC and checks for an `ffmpeg` sidecar for AV1/WebM.
pub fn media_decode_report() -> MediaDecodeReport {
    let ffmpeg = cliprs_common::locate_ffmpeg();
    let codecs = [
        (VideoCodec::H264, false),
        (VideoCodec::Hevc, false),
        (VideoCodec::Av1, true),
    ]
    .into_iter()
    .map(|(codec, is_webm)| support_for(codec, is_webm, ffmpeg.as_ref()))
    .collect();

    MediaDecodeReport { ffmpeg, codecs }
}

/// Rewrite a decode failure into actionable guidance when this system has no
/// decoder for the clip's codec.
///
/// Returns `error` unchanged when preflight says the selected backend can decode
/// the codec, when the clip cannot be probed, or when detection itself fails, so
/// this is always safe to call on an already-failed decode path.
pub fn explain_decode_error(path: &Path, error: ClipError) -> ClipError {
    let Ok(probe) = probe_clip(path) else {
        return error;
    };
    explain_decode_error_with_probe(path, &probe, error)
}

/// [`explain_decode_error`] variant for callers that already probed the clip.
pub fn explain_decode_error_with_probe(
    path: &Path,
    probe: &ClipProbe,
    error: ClipError,
) -> ClipError {
    let support = playback_support_for(path, probe);
    decode_failure_with_support(&support, error)
}

/// Append codec remediation guidance to a decode error when `support` reports
/// that no decoder is available. Split out for unit testing.
fn decode_failure_with_support(support: &CodecPlaybackSupport, error: ClipError) -> ClipError {
    if support.can_decode {
        return error;
    }

    ClipError::Editor(format!(
        "{} decoding is unavailable on this system. {} Decode backend: {}. Original error: {error}",
        support.codec.display_label(),
        support.detail,
        support.decoder_backend.label()
    ))
}

/// Select the decode backend for `path`, mirroring
/// [`crate::playback::ContinuousVideoDecoder::open`].
fn select_decoder_backend(path: &Path) -> DecoderBackend {
    select_decoder_backend_for(is_webm_path(path))
}

/// Select the decode backend for a container, mirroring
/// [`crate::playback::ContinuousVideoDecoder::open`].
fn select_decoder_backend_for(is_webm: bool) -> DecoderBackend {
    if is_webm {
        return DecoderBackend::Ffmpeg;
    }
    #[cfg(target_os = "windows")]
    {
        DecoderBackend::MediaFoundation
    }
    #[cfg(not(target_os = "windows"))]
    {
        DecoderBackend::Ffmpeg
    }
}

/// Compatibility for an already-selected backend and codec.
fn support_for(
    codec: VideoCodec,
    is_webm: bool,
    ffmpeg: Option<&FfmpegBinary>,
) -> CodecPlaybackSupport {
    match select_decoder_backend_for(is_webm) {
        DecoderBackend::Ffmpeg => ffmpeg_support(codec, ffmpeg),
        DecoderBackend::MediaFoundation => mf_support(codec),
    }
}

/// Compatibility when playback decodes through an external `ffmpeg` binary.
fn ffmpeg_support(codec: VideoCodec, ffmpeg: Option<&FfmpegBinary>) -> CodecPlaybackSupport {
    match ffmpeg {
        Some(bin) => {
            let source = if bin.is_bundled() {
                "bundled ffmpeg sidecar".to_string()
            } else {
                format!("ffmpeg from {}", bin.source.label())
            };
            CodecPlaybackSupport {
                codec,
                decoder_backend: DecoderBackend::Ffmpeg,
                can_decode: true,
                detail: format!(
                    "{} playback uses {} ({}).",
                    codec.display_label(),
                    source,
                    bin.path.display()
                ),
            }
        }
        None => {
            let sidecar_name = if cfg!(windows) {
                "ffmpeg.exe"
            } else {
                "ffmpeg"
            };
            CodecPlaybackSupport {
                codec,
                decoder_backend: DecoderBackend::Ffmpeg,
                can_decode: false,
                detail: format!(
                    "This clip uses {}, but no ffmpeg executable was found on this system. \
                     Install ffmpeg or place {sidecar_name} next to the cliprs executable to \
                     enable playback.",
                    codec.display_label()
                ),
            }
        }
    }
}

/// Compatibility when playback decodes through Windows Media Foundation.
#[cfg(not(target_os = "windows"))]
fn mf_support(codec: VideoCodec) -> CodecPlaybackSupport {
    // `select_decoder_backend` never returns `MediaFoundation` off Windows; delegate
    // to the ffmpeg report defensively if this is ever reached.
    ffmpeg_support(codec, cliprs_common::locate_ffmpeg().as_ref())
}

/// Compatibility when playback decodes through Windows Media Foundation.
#[cfg(target_os = "windows")]
fn mf_support(codec: VideoCodec) -> CodecPlaybackSupport {
    match windows_impl::mf_decoder_available(codec) {
        Ok(true) => CodecPlaybackSupport {
            codec,
            decoder_backend: DecoderBackend::MediaFoundation,
            can_decode: true,
            detail: format!(
                "{} playback uses a Media Foundation decoder available on this system.",
                codec.display_label()
            ),
        },
        Ok(false) => CodecPlaybackSupport {
            codec,
            decoder_backend: DecoderBackend::MediaFoundation,
            can_decode: false,
            detail: mf_missing_codec_guidance(codec),
        },
        Err(err) => {
            // Detection failure must not block playback: report optimistically and log.
            tracing::warn!(error = %err, %codec, "MF decoder detection failed; assuming playable");
            CodecPlaybackSupport {
                codec,
                decoder_backend: DecoderBackend::MediaFoundation,
                can_decode: true,
                detail: format!(
                    "{} decoder detection failed ({err}); playback will be attempted.",
                    codec.display_label()
                ),
            }
        }
    }
}

/// User-facing remediation guidance when no Media Foundation decoder exists for `codec`.
#[cfg(target_os = "windows")]
fn mf_missing_codec_guidance(codec: VideoCodec) -> String {
    match codec {
        VideoCodec::H264 => {
            ("This clip uses H.264, but no Media Foundation H.264 decoder is registered. \
             Playback may fail; consider reinstalling or updating Windows media components.")
                .to_string()
        }
        VideoCodec::Hevc => {
            ("This clip uses HEVC (H.265), but this system has no HEVC decoder. Install the \
             'HEVC Video Extensions' package from the Microsoft Store (or from the device \
             manufacturer) to play HEVC clips in cliprs and other Windows apps.")
                .to_string()
        }
        VideoCodec::Av1 => {
            ("This clip uses AV1, but this system has no AV1 decoder. Install the 'AV1 Video \
             Extension' from the Microsoft Store or update to a Windows release that ships \
             an AV1 decoder to enable playback.")
                .to_string()
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::ptr;

    use cliprs_common::{ClipError, Result, VideoCodec};
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, MFMediaType_Video, MFTEnumEx, MFVideoFormat_AV1, MFVideoFormat_H264,
        MFVideoFormat_HEVC, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT,
        MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows_core::GUID;

    use crate::windows_mf::{ComGuard, MfSessionGuard};

    /// Map a clip video codec to its Media Foundation subtype GUID.
    fn codec_to_mf_subtype(codec: VideoCodec) -> GUID {
        match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
            VideoCodec::Av1 => MFVideoFormat_AV1,
        }
    }

    /// `true` when at least one Media Foundation video decoder MFT accepts `codec`
    /// as input (hardware or software).
    pub(super) fn mf_decoder_available(codec: VideoCodec) -> Result<bool> {
        let _com = ComGuard::init_mta()?;
        let _mf = MfSessionGuard::new()?;

        let input_type = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: codec_to_mf_subtype(codec),
        };

        // Mirror the encoder crate's proven two-pass pattern: hardware MFTs first,
        // then sync/async local (software) MFTs.
        let hw_flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
        let sw_flags = MFT_ENUM_FLAG(
            MFT_ENUM_FLAG_SYNCMFT.0
                | MFT_ENUM_FLAG_ASYNCMFT.0
                | MFT_ENUM_FLAG_LOCALMFT.0
                | MFT_ENUM_FLAG_SORTANDFILTER.0,
        );

        Ok(count_decoder_mfts(&input_type, hw_flags)? > 0
            || count_decoder_mfts(&input_type, sw_flags)? > 0)
    }

    /// Count decoder MFTs whose input type matches `input_type`, freeing the
    /// `IMFActivate` array returned by `MFTEnumEx`.
    fn count_decoder_mfts(
        input_type: &MFT_REGISTER_TYPE_INFO,
        flags: MFT_ENUM_FLAG,
    ) -> Result<u32> {
        let mut activates_ptr: *mut Option<IMFActivate> = ptr::null_mut();
        let mut count: u32 = 0;

        // SAFETY: `MFTEnumEx` allocates an array of `count` `IMFActivate*` pointers via
        // COM task memory, which we read and free below via `CoTaskMemFree`.
        let enum_res = unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                Some(input_type),
                None,
                &mut activates_ptr,
                &mut count,
            )
        };
        if let Err(err) = enum_res {
            return Err(ClipError::Editor(format!(
                "MFTEnumEx(video decoder) failed: {err}"
            )));
        }

        if activates_ptr.is_null() {
            return Ok(0);
        }

        // SAFETY: `activates_ptr` points to `count` initialized `Option<IMFActivate>`
        // slots; dropping each released reference before freeing the array.
        unsafe {
            let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
            for slot in slice.iter_mut() {
                drop(slot.take());
            }
            CoTaskMemFree(Some(activates_ptr.cast()));
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cliprs_common::BinarySource;
    use std::path::PathBuf;

    #[test]
    fn ffmpeg_backend_reported_for_webm_paths() {
        let path = Path::new("clip.webm");
        assert_eq!(select_decoder_backend(path), DecoderBackend::Ffmpeg);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn ffmpeg_backend_reported_for_mp4_on_non_windows() {
        let path = Path::new("clip.mp4");
        assert_eq!(select_decoder_backend(path), DecoderBackend::Ffmpeg);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn media_foundation_backend_reported_for_mp4_on_windows() {
        let path = Path::new("clip.mp4");
        assert_eq!(
            select_decoder_backend(path),
            DecoderBackend::MediaFoundation
        );
    }

    #[test]
    fn bundled_ffmpeg_is_reported_in_ffmpeg_support_detail() {
        let ffmpeg = FfmpegBinary {
            path: PathBuf::from("C:/cliprs/ffmpeg.exe"),
            source: BinarySource::BundledSibling,
        };
        let support = ffmpeg_support(VideoCodec::Av1, Some(&ffmpeg));
        assert!(support.can_decode);
        assert_eq!(support.decoder_backend, DecoderBackend::Ffmpeg);
        assert!(support.detail.contains("bundled ffmpeg sidecar"));
        assert!(support.detail.contains("C:/cliprs/ffmpeg.exe"));
    }

    #[test]
    fn media_report_summary_lists_backends_and_missing_decoders() {
        let report = MediaDecodeReport {
            ffmpeg: Some(FfmpegBinary {
                path: PathBuf::from("C:/cliprs/ffmpeg.exe"),
                source: BinarySource::BundledSibling,
            }),
            codecs: vec![
                CodecPlaybackSupport {
                    codec: VideoCodec::H264,
                    decoder_backend: DecoderBackend::MediaFoundation,
                    can_decode: true,
                    detail: "ok".to_string(),
                },
                CodecPlaybackSupport {
                    codec: VideoCodec::Hevc,
                    decoder_backend: DecoderBackend::MediaFoundation,
                    can_decode: false,
                    detail: "Install the HEVC Video Extensions package.".to_string(),
                },
                CodecPlaybackSupport {
                    codec: VideoCodec::Av1,
                    decoder_backend: DecoderBackend::Ffmpeg,
                    can_decode: true,
                    detail: "ok".to_string(),
                },
            ],
        };

        assert!(!report.all_codecs_decodable());
        let summary = report.summary_lines().join("\n");
        assert!(summary.contains("bundled sidecar"));
        assert!(summary.contains("H.264 (MP4): OK"));
        assert!(summary.contains("HEVC (MP4): UNAVAILABLE"));
        assert!(summary.contains("Install the HEVC Video Extensions package."));
        assert!(summary.contains("AV1 (WebM): OK"));
    }

    #[test]
    fn decode_failure_is_rewritten_only_when_codec_is_unavailable() {
        let unavailable = CodecPlaybackSupport {
            codec: VideoCodec::Hevc,
            decoder_backend: DecoderBackend::MediaFoundation,
            can_decode: false,
            detail: "Install the HEVC Video Extensions package.".to_string(),
        };
        let rewritten = decode_failure_with_support(
            &unavailable,
            ClipError::Editor("source reader rejected the stream".to_string()),
        );
        let message = rewritten.to_string();
        assert!(message.contains("HEVC"));
        assert!(message.contains("Install the HEVC Video Extensions package."));
        assert!(message.contains("source reader rejected the stream"));

        let available = CodecPlaybackSupport {
            can_decode: true,
            ..unavailable
        };
        let unchanged =
            decode_failure_with_support(&available, ClipError::Editor("boom".to_string()));
        assert!(unchanged.to_string().contains("boom"));
        assert!(!unchanged.to_string().contains("unavailable on this system"));
    }

    fn test_ffmpeg() -> FfmpegBinary {
        FfmpegBinary {
            path: PathBuf::from("C:/cliprs/ffmpeg.exe"),
            source: BinarySource::BundledSibling,
        }
    }

    fn support(can_decode: bool) -> CodecPlaybackSupport {
        CodecPlaybackSupport {
            codec: VideoCodec::Hevc,
            decoder_backend: DecoderBackend::MediaFoundation,
            can_decode,
            detail: if can_decode {
                "ok".to_string()
            } else {
                "Install the HEVC Video Extensions package.".to_string()
            },
        }
    }

    #[test]
    fn missing_decoder_hresult_is_detected_in_wrapped_errors() {
        assert!(is_missing_decoder_error(&ClipError::Editor(
            "SetCurrentMediaType failed: 0xC00D5212".to_string()
        )));
        assert!(is_missing_decoder_error(&ClipError::Editor(
            "MF_E_TOPO_CODEC_NOT_FOUND (c00d5212)".to_string()
        )));
        assert!(is_missing_decoder_error(&ClipError::Editor(
            "SetCurrentMediaType failed: 0xC00D36B4".to_string()
        )));
        assert!(!is_missing_decoder_error(&ClipError::Editor(
            "file is corrupt".to_string()
        )));
        assert!(!is_missing_decoder_error(&ClipError::InvalidArgument(
            "bad start".to_string()
        )));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn missing_decoder_hresult_is_detected_in_windows_errors() {
        use windows_core::{Error, HRESULT};

        let error = ClipError::from(Error::from_hresult(HRESULT(MF_E_TOPO_CODEC_NOT_FOUND)));
        assert!(is_missing_decoder_error(&error));

        let invalid = ClipError::from(Error::from_hresult(HRESULT(MF_E_INVALIDMEDIATYPE)));
        assert!(is_missing_decoder_error(&invalid));

        let other = ClipError::from(Error::from_hresult(HRESULT(0x8000_4005u32 as i32)));
        assert!(!is_missing_decoder_error(&other));
    }

    #[test]
    fn fallback_requires_ffmpeg_and_accepts_missing_decoder_errors() {
        let ffmpeg = test_ffmpeg();
        let missing = ClipError::Editor("MF error 0xC00D5212".to_string());
        let unrelated = ClipError::Editor("file is corrupt".to_string());

        assert!(should_fallback_to_ffmpeg(
            &missing,
            Some(&support(true)),
            Some(&ffmpeg)
        ));
        assert!(!should_fallback_to_ffmpeg(
            &missing,
            Some(&support(true)),
            None
        ));
        assert!(should_fallback_to_ffmpeg(
            &unrelated,
            Some(&support(false)),
            Some(&ffmpeg)
        ));
        assert!(!should_fallback_to_ffmpeg(
            &unrelated,
            Some(&support(true)),
            Some(&ffmpeg)
        ));
        assert!(!should_fallback_to_ffmpeg(&unrelated, None, Some(&ffmpeg)));
        assert!(should_fallback_to_ffmpeg(&missing, None, Some(&ffmpeg)));
    }

    #[test]
    fn fallback_failure_reports_both_backends_and_ffmpeg_source() {
        let error = ffmpeg_fallback_failure(
            VideoCodec::Hevc,
            &ClipError::Editor("MF failed".to_string()),
            &test_ffmpeg(),
            &ClipError::Editor("ffmpeg failed".to_string()),
        );
        let message = error.to_string();
        assert!(message.contains("HEVC"));
        assert!(message.contains("MF failed"));
        assert!(message.contains("ffmpeg failed"));
        assert!(message.contains("bundled sidecar"));
    }
}
