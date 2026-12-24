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

use cliprs_common::{Result, VideoCodec};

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
        DecoderBackend::Ffmpeg => ffmpeg_support(probe.video_codec),
        DecoderBackend::MediaFoundation => mf_support(probe.video_codec),
    }
}

/// Select the decode backend for `path`, mirroring
/// [`crate::playback::ContinuousVideoDecoder::open`].
fn select_decoder_backend(path: &Path) -> DecoderBackend {
    if is_webm_path(path) {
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

/// Compatibility when playback decodes through an external `ffmpeg` binary.
fn ffmpeg_support(codec: VideoCodec) -> CodecPlaybackSupport {
    match cliprs_common::find_ffmpeg() {
        Some(path) => CodecPlaybackSupport {
            codec,
            decoder_backend: DecoderBackend::Ffmpeg,
            can_decode: true,
            detail: format!(
                "{} playback uses bundled/system ffmpeg ({}).",
                codec.display_label(),
                path.display()
            ),
        },
        None => CodecPlaybackSupport {
            codec,
            decoder_backend: DecoderBackend::Ffmpeg,
            can_decode: false,
            detail: format!(
                "This clip uses {}, but no ffmpeg executable was found on this system. \
                 Install ffmpeg or place it next to the cliprs executable to enable playback.",
                codec.display_label()
            ),
        },
    }
}

/// Compatibility when playback decodes through Windows Media Foundation.
#[cfg(not(target_os = "windows"))]
fn mf_support(codec: VideoCodec) -> CodecPlaybackSupport {
    // `select_decoder_backend` never returns `MediaFoundation` off Windows; delegate
    // to the ffmpeg report defensively if this is ever reached.
    ffmpeg_support(codec)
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
        VideoCodec::H264 => (
            "This clip uses H.264, but no Media Foundation H.264 decoder is registered. \
             Playback may fail; consider reinstalling or updating Windows media components."
        )
            .to_string(),
        VideoCodec::Hevc => (
            "This clip uses HEVC (H.265), but this system has no HEVC decoder. Install the \
             'HEVC Video Extensions' package from the Microsoft Store (or from the device \
             manufacturer) to play HEVC clips in cliprs and other Windows apps."
        )
            .to_string(),
        VideoCodec::Av1 => (
            "This clip uses AV1, but this system has no AV1 decoder. Install the 'AV1 Video \
             Extension' from the Microsoft Store or update to a Windows release that ships \
             an AV1 decoder to enable playback."
        )
            .to_string(),
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::ptr;

    use cliprs_common::{ClipError, Result, VideoCodec};
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, MFMediaType_Video, MFVideoFormat_AV1, MFVideoFormat_H264,
        MFVideoFormat_HEVC, MFTEnumEx, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG,
        MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
        MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO,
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
        let hw_flags =
            MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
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
}
