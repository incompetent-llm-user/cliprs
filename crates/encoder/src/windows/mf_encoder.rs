//! Windows Media Foundation hardware MFT video encoder (`NVENC` / `AMD AMF` / `Intel QuickSync`
//! + Microsoft software MFT fallback).
//!
//! Shares the Direct3D 11 device from `cliprs-capture` via `IMFDXGIDeviceManager` so GPU
//! frames flow zero-copy from WGC -> `ID3D11VideoProcessor` (NV12) -> `IMFTransform` ->
//! Annex-B `EncodedVideoPacket`.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::ptr;

use bytes::Bytes;
use cliprs_common::{
    CapturedFrame, ClipError, D3D11DeviceHandle, EncodedVideoPacket, EncoderConfig,
    EncoderPreference, FramePayload, ResolutionPreset, Result, VideoCodec, VideoEncoder,
};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{E_NOTIMPL, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
    ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_Quality, eAVEncH264VProfile_High,
    eAVEncH264VProfile_Main, CODECAPI_AVEncCommonLowLatency, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, ICodecAPI, IMF2DBuffer,
    IMFActivate, IMFDXGIDeviceManager, IMFMediaEvent, IMFMediaEventGenerator, IMFMediaType,
    IMFSample, IMFTransform, MEError, METransformDrainComplete, METransformHaveOutput,
    METransformNeedInput, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSampleExtension_CleanPoint,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_INFO, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_EVENT_FLAG_NO_WAIT,
    MF_E_NOTACCEPTING, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows_core::Interface;

use crate::fallback::{bgra_to_nv12, scale_bgra_nearest};
use crate::nal::{contains_keyframe, normalize_to_4byte_annex_b, ParameterSetCache};

use super::enumerate::{select_and_activate_mft, HardwareEncoderInfo};
use super::gpu;
use super::video_processor::GpuVideoProcessor;
use super::{
    codec_to_mf_subtype, hns_to_us, pack_u64, us_to_hns, variant_bool, variant_u32, MfSessionGuard,
};

struct ActivateShutdownGuard(Option<IMFActivate>);

impl ActivateShutdownGuard {
    fn new(activate: IMFActivate) -> Self {
        Self(Some(activate))
    }

    fn into_inner(mut self) -> IMFActivate {
        self.0.take().expect("activate still held")
    }
}

impl Drop for ActivateShutdownGuard {
    fn drop(&mut self) {
        if let Some(activate) = self.0.take() {
            // SAFETY: Cleanly shut down an activated MFT if `init()` fails before constructing `MfRuntime`.
            let _ = unsafe { activate.ShutdownObject() };
        }
    }
}

/// Cached CPU-readable staging surface allocated ONLY when the encoder falls back
/// to a non-D3D software MFT (`uses_d3d_surfaces == false`) and receives GPU WGC textures.
struct CpuReadbackStaging {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    texture: ID3D11Texture2D,
}

impl CpuReadbackStaging {
    fn read_bgra_to_nv12(
        slot: &mut Option<Self>,
        src_tex: &ID3D11Texture2D,
        output_width: u32,
        output_height: u32,
    ) -> Result<Vec<u8>> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_tex` is a valid `ID3D11Texture2D`.
        unsafe { src_tex.GetDesc(&mut src_desc) };
        if src_desc.Width == 0 || src_desc.Height == 0 {
            return Err(ClipError::InvalidArgument(format!(
                "GPU texture has zero dimensions: {}x{}",
                src_desc.Width, src_desc.Height
            )));
        }
        if src_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(ClipError::Encoder(format!(
                "software MFT readback requires BGRA8 GPU texture, got format {:?}",
                src_desc.Format
            )));
        }

        // SAFETY: Querying the owning D3D11 device of the incoming texture.
        let src_device = unsafe { src_tex.GetDevice() }
            .map_err(|e| ClipError::Encoder(format!("ID3D11Texture2D::GetDevice failed: {e}")))?;

        let needs_alloc = match slot.as_ref() {
            Some(cached) => {
                cached.device.as_raw() != src_device.as_raw()
                    || cached.width != src_desc.Width
                    || cached.height != src_desc.Height
                    || cached.format != src_desc.Format
            }
            None => true,
        };

        if needs_alloc {
            // SAFETY: Acquiring immediate context and creating a CPU-readable staging texture.
            let context = unsafe { src_device.GetImmediateContext() }.map_err(|e| {
                ClipError::Encoder(format!("ID3D11Device::GetImmediateContext failed: {e}"))
            })?;
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: src_desc.Width,
                Height: src_desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: src_desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging_opt: Option<ID3D11Texture2D> = None;
            unsafe { src_device.CreateTexture2D(&staging_desc, None, Some(&mut staging_opt)) }
                .map_err(|e| {
                    ClipError::Encoder(format!(
                        "CreateTexture2D (software MFT staging readback) failed: {e}"
                    ))
                })?;
            let texture = staging_opt.ok_or_else(|| {
                ClipError::Encoder("CreateTexture2D returned null staging texture".to_string())
            })?;
            *slot = Some(Self {
                device: src_device,
                context,
                width: src_desc.Width,
                height: src_desc.Height,
                format: src_desc.Format,
                texture,
            });
        }

        let staging = slot.as_ref().expect("allocated above");
        let src_res: ID3D11Resource = src_tex.cast().map_err(|e| {
            ClipError::Encoder(format!("cast src texture to ID3D11Resource failed: {e}"))
        })?;
        let dst_res: ID3D11Resource = staging.texture.cast().map_err(|e| {
            ClipError::Encoder(format!(
                "cast staging texture to ID3D11Resource failed: {e}"
            ))
        })?;

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: Both resources belong to `staging.device` with identical dimensions and format.
        unsafe {
            staging.context.CopyResource(&dst_res, &src_res);
            staging
                .context
                .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| {
                    ClipError::Encoder(format!("ID3D11DeviceContext::Map (staging) failed: {e}"))
                })?;
        }

        let min_row_pitch = staging.width.saturating_mul(4);
        let nv12_res = if mapped.pData.is_null() || mapped.RowPitch < min_row_pitch {
            Err(ClipError::Encoder(format!(
                "invalid mapped staging buffer (null={}, row_pitch={}, min={min_row_pitch})",
                mapped.pData.is_null(),
                mapped.RowPitch
            )))
        } else {
            let total_bytes = (mapped.RowPitch as usize).saturating_mul(staging.height as usize);
            // SAFETY: Mapped staging subresource is readable for `RowPitch * height` bytes until `Unmap`.
            let src_slice =
                unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), total_bytes) };
            Ok(bgra_frame_to_nv12(
                src_slice,
                mapped.RowPitch,
                staging.width,
                staging.height,
                output_width,
                output_height,
            ))
        };

        // SAFETY: Paired 1-to-1 with the successful `Map` above on every exit path.
        unsafe { staging.context.Unmap(&dst_res, 0) };
        nv12_res
    }
}

fn bgra_frame_to_nv12(
    bgra: &[u8],
    stride: u32,
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
) -> Vec<u8> {
    if src_width == dst_width && src_height == dst_height {
        bgra_to_nv12(bgra, stride, dst_width, dst_height)
    } else {
        let scaled = scale_bgra_nearest(bgra, stride, src_width, src_height, dst_width, dst_height);
        bgra_to_nv12(&scaled, dst_width * 4, dst_width, dst_height)
    }
}

/// Inspect an async Media Foundation event's type and status, failing fast on `MEError`
/// or any failing HRESULT status instead of hanging in an event loop.
fn inspect_async_event(event: &IMFMediaEvent) -> Result<u32> {
    // SAFETY: Reading event type and HRESULT status from a valid `IMFMediaEvent`.
    let event_type = unsafe { event.GetType() }
        .map_err(|e| ClipError::Encoder(format!("IMFMediaEvent::GetType failed: {e}")))?;
    let status = unsafe { event.GetStatus() }
        .map_err(|e| ClipError::Encoder(format!("IMFMediaEvent::GetStatus failed: {e}")))?;
    if status.is_err() {
        return Err(ClipError::Encoder(format!(
            "async MFT reported error status {status:?} (event_type={event_type})"
        )));
    }
    if event_type == MEError.0 as u32 {
        return Err(ClipError::Encoder(format!(
            "async MFT reported MEError (status={status:?})"
        )));
    }
    Ok(event_type)
}

struct MfRuntime {
    // Field order matters! COM objects are dropped top-to-bottom BEFORE `_device_manager`
    // and `_mf_guard` (`MFShutdown` / `CoDecrementMTAUsage`).
    info: HardwareEncoderInfo,
    video_processor: Option<GpuVideoProcessor>,
    cpu_readback_staging: Option<CpuReadbackStaging>,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    transform: IMFTransform,
    _device_manager: Option<IMFDXGIDeviceManager>,
    activate: IMFActivate,
    is_async: bool,
    pending_need_input: u32,
    drained: bool,
    uses_d3d_surfaces: bool,
    input_stream_id: u32,
    output_stream_id: u32,
    output_stream_info: MFT_OUTPUT_STREAM_INFO,
    _mf_guard: MfSessionGuard,
}

impl Drop for MfRuntime {
    fn drop(&mut self) {
        // SAFETY: Notify EOS (only if not already drained in `flush()`) and shut down the MFT
        // activation handle before releasing `transform`, `_device_manager`, and `_mf_guard`.
        unsafe {
            if !self.drained {
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            }
            let _ = self.activate.ShutdownObject();
        }
    }
}

/// Windows Media Foundation hardware/software video encoder implementing [`VideoEncoder`].
pub struct MfVideoEncoder {
    name: String,
    codec: VideoCodec,
    is_hardware: bool,
    config: EncoderConfig,
    resolution_preset: ResolutionPreset,
    shared_d3d11_device: Option<D3D11DeviceHandle>,
    output_width: u32,
    output_height: u32,
    fps: u32,
    frame_duration_us: u64,
    keyframe_interval_us: i64,
    runtime: Option<MfRuntime>,
    param_cache: ParameterSetCache,
    force_next_keyframe: bool,
    last_keyframe_request_pts_us: Option<i64>,
    last_emitted_pts_us: Option<i64>,
    pending_pts: VecDeque<i64>,
    fallback_notice: Option<String>,
}

// SAFETY: `MfVideoEncoder` holds exclusive ownership of its Media Foundation MFT,
// `IMFDXGIDeviceManager`, and multithread-protected D3D11 resources (`ID3D11Multithread`).
// All `VideoEncoder` methods require `&mut self`, ensuring single-owner access when moved
// onto the dedicated encoder worker thread.
unsafe impl Send for MfVideoEncoder {}

impl MfVideoEncoder {
    /// Construct a new uninitialized Media Foundation video encoder.
    ///
    /// Pass `d3d11_device` from `cliprs-capture` to enable zero-copy GPU texture encoding on
    /// the shared D3D11 device, or `None` to create a dedicated hardware D3D11 device on `init()`.
    pub fn new(config: &EncoderConfig, d3d11_device: Option<D3D11DeviceHandle>) -> Self {
        Self {
            name: format!("mf-{}-uninitialized", config.codec.as_str()),
            codec: config.codec,
            is_hardware: config.preference != EncoderPreference::Software,
            config: config.clone(),
            resolution_preset: ResolutionPreset::Source,
            shared_d3d11_device: d3d11_device,
            output_width: 0,
            output_height: 0,
            fps: 60,
            frame_duration_us: 16_666,
            keyframe_interval_us: i64::from(config.keyframe_interval_secs) * 1_000_000,
            runtime: None,
            param_cache: ParameterSetCache::new(config.codec),
            force_next_keyframe: true,
            last_keyframe_request_pts_us: None,
            last_emitted_pts_us: None,
            pending_pts: VecDeque::with_capacity(32),
            fallback_notice: None,
        }
    }

    /// Optional resolution scaling preset applied inside `init()` via the D3D11 GPU video processor.
    pub fn with_resolution_preset(mut self, preset: ResolutionPreset) -> Self {
        self.resolution_preset = preset;
        self
    }

    /// Return the active MFT metadata once initialized.
    pub fn encoder_info(&self) -> Option<&HardwareEncoderInfo> {
        self.runtime.as_ref().map(|rt| &rt.info)
    }

    /// User-facing notice when `init()` fell back to a lower encoder tier than the
    /// configuration requested (e.g. software encoding because no hardware encoder
    /// supports the selected codec). `None` when the requested tier was honored.
    pub fn fallback_notice(&self) -> Option<&str> {
        self.fallback_notice.as_deref()
    }

    fn device_vendor_id(device: &ID3D11Device) -> Option<u32> {
        let dxgi: IDXGIDevice = device.cast().ok()?;
        let adapter = unsafe { dxgi.GetAdapter() }.ok()?;
        let desc = unsafe { adapter.GetDesc() }.ok()?;
        Some(desc.VendorId)
    }

    fn create_owned_d3d11_device_for_vendor(vendor: crate::EncoderVendor) -> Result<ID3D11Device> {
        let matched_adapter =
            gpu::pci_vendor_id(vendor).and_then(gpu::find_adapter_by_vendor);

        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let driver_type = if matched_adapter.is_some() {
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        let adapter_param: Option<&windows::Win32::Graphics::Dxgi::IDXGIAdapter> = None;
        let owned_adapter = matched_adapter.and_then(|a| {
            a.cast::<windows::Win32::Graphics::Dxgi::IDXGIAdapter>()
                .ok()
        });
        let adapter_ref = owned_adapter.as_ref().or(adapter_param);

        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let res = unsafe {
            D3D11CreateDevice(
                adapter_ref,
                driver_type,
                HMODULE::default(),
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        };
        if res.is_err() {
            unsafe {
                D3D11CreateDevice(
                    adapter_ref,
                    driver_type,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    None,
                )
            }
            .map_err(|e| ClipError::Encoder(format!("D3D11CreateDevice failed: {e}")))?;
        }

        let device = device.ok_or_else(|| {
            ClipError::Encoder("D3D11CreateDevice returned null device".to_string())
        })?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = unsafe { mt.SetMultithreadProtected(true) };
        }
        Ok(device)
    }

    fn apply_codec_api(codec_api: &ICodecAPI, fps: u32, config: &EncoderConfig) {
        let rc_mode = if config.low_latency {
            eAVEncCommonRateControlMode_CBR.0 as u32
        } else {
            eAVEncCommonRateControlMode_Quality.0 as u32
        };
        let bitrate_bps = config.bitrate_kbps.saturating_mul(1_000);
        let gop_frames = fps.saturating_mul(config.keyframe_interval_secs).max(1);

        let settings = [
            (
                "RateControlMode",
                &CODECAPI_AVEncCommonRateControlMode,
                variant_u32(rc_mode),
            ),
            (
                "MeanBitRate",
                &CODECAPI_AVEncCommonMeanBitRate,
                variant_u32(bitrate_bps),
            ),
            (
                "MPVGOPSize",
                &CODECAPI_AVEncMPVGOPSize,
                variant_u32(gop_frames),
            ),
            (
                "LowLatency",
                &CODECAPI_AVEncCommonLowLatency,
                variant_bool(config.low_latency),
            ),
            (
                "DefaultBPictureCount",
                &CODECAPI_AVEncMPVDefaultBPictureCount,
                variant_u32(0),
            ),
        ];

        for (label, guid, val) in &settings {
            // SAFETY: `val` is a plain `VT_UI4`/`VT_BOOL` `VARIANT` passed by const pointer.
            if let Err(err) = unsafe { codec_api.SetValue(*guid, val) } {
                debug!(property = label, error = %err, "ICodecAPI::SetValue not accepted by MFT");
            }
        }
    }

    fn configure_output_type(
        transform: &IMFTransform,
        output_stream_id: u32,
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<()> {
        let make_type = |h264_profile: Option<u32>| -> Result<IMFMediaType> {
            // SAFETY: Standard Media Foundation media type creation & attribute setters.
            unsafe {
                let mt = MFCreateMediaType()
                    .map_err(|e| ClipError::Encoder(format!("MFCreateMediaType failed: {e}")))?;
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                mt.SetGUID(&MF_MT_SUBTYPE, &codec_to_mf_subtype(codec))?;
                mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps.saturating_mul(1_000))?;
                mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
                mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
                mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
                if let Some(profile) = h264_profile {
                    mt.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
                }
                Ok(mt)
            }
        };

        if codec == VideoCodec::H264 {
            // Prefer H.264 High profile, fall back to Main, then driver default.
            for profile in [
                Some(eAVEncH264VProfile_High.0 as u32),
                Some(eAVEncH264VProfile_Main.0 as u32),
                None,
            ] {
                let mt = make_type(profile)?;
                // SAFETY: Valid `IMFMediaType` configured above.
                match unsafe { transform.SetOutputType(output_stream_id, &mt, 0) } {
                    Ok(()) => return Ok(()),
                    Err(err) => {
                        debug!(?profile, error = %err, "MFT rejected H.264 output profile; trying fallback");
                    }
                }
            }
            return Err(ClipError::Encoder(format!(
                "MFT rejected all H.264 output types for {width}x{height}@{fps}fps"
            )));
        }

        let mt = make_type(None)?;
        // SAFETY: Valid HEVC or AV1 `IMFMediaType` configured above.
        unsafe { transform.SetOutputType(output_stream_id, &mt, 0) }
            .map_err(|e| ClipError::Encoder(format!("MFT SetOutputType({codec}) failed: {e}")))
    }

    fn configure_input_type(
        transform: &IMFTransform,
        input_stream_id: u32,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<()> {
        // First try to pick the MFT's advertised NV12 input type template if available.
        let mut idx = 0u32;
        let mut chosen: Option<IMFMediaType> = None;
        // SAFETY: Enumerating advertised input media types for stream `input_stream_id`.
        while let Ok(candidate) = unsafe { transform.GetInputAvailableType(input_stream_id, idx) } {
            // SAFETY: Reading `MF_MT_SUBTYPE` from valid media type.
            if let Ok(sub) = unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) } {
                if sub == MFVideoFormat_NV12 {
                    chosen = Some(candidate);
                    break;
                }
            }
            idx += 1;
        }

        let mt = match chosen {
            Some(existing) => existing,
            None => {
                // SAFETY: Creating a fresh NV12 input media type when MFT does not advertise templates.
                unsafe { MFCreateMediaType() }.map_err(|e| {
                    ClipError::Encoder(format!("MFCreateMediaType (NV12) failed: {e}"))
                })?
            }
        };

        // SAFETY: Setting required NV12 geometry, frame rate, and progressive interlace mode.
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
            mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
            mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
            transform.SetInputType(input_stream_id, &mt, 0)
        }
        .map_err(|e| ClipError::Encoder(format!("MFT SetInputType(NV12) failed: {e}")))
    }

    fn build_input_sample(&mut self, frame: &CapturedFrame) -> Result<IMFSample> {
        let rt = self
            .runtime
            .as_mut()
            .ok_or_else(|| ClipError::Encoder("MF encoder not initialized".to_string()))?;

        // SAFETY: Creating a Media Foundation sample and attaching either a DXGI GPU surface
        // buffer (zero-copy) or a CPU NV12 memory buffer (software MFT fallback).
        let sample = unsafe { MFCreateSample() }
            .map_err(|e| ClipError::Encoder(format!("MFCreateSample failed: {e}")))?;

        if rt.uses_d3d_surfaces {
            let vp = rt.video_processor.as_mut().ok_or_else(|| {
                ClipError::Encoder("D3D11 video processor missing for GPU MFT".to_string())
            })?;
            let nv12_tex: ID3D11Texture2D = vp.convert_frame(frame)?;

            let buffer =
                unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12_tex, 0, false) }
                    .map_err(|e| {
                        ClipError::Encoder(format!("MFCreateDXGISurfaceBuffer failed: {e}"))
                    })?;

            if let Ok(buf_2d) = buffer.cast::<IMF2DBuffer>() {
                if let Ok(contig_len) = unsafe { buf_2d.GetContiguousLength() } {
                    let _ = unsafe { buffer.SetCurrentLength(contig_len) };
                }
            }

            unsafe { sample.AddBuffer(&buffer) }
                .map_err(|e| ClipError::Encoder(format!("IMFSample::AddBuffer failed: {e}")))?;
        } else {
            let nv12 = match &frame.payload {
                FramePayload::CpuBgra { stride, data } => {
                    if frame.width == 0 || frame.height == 0 {
                        return Err(ClipError::InvalidArgument(format!(
                            "frame dimensions must be non-zero, got {}x{}",
                            frame.width, frame.height
                        )));
                    }
                    let min_stride = frame.width.saturating_mul(4);
                    if *stride < min_stride {
                        return Err(ClipError::InvalidArgument(format!(
                            "BGRA stride {stride} is smaller than width * 4 ({min_stride})"
                        )));
                    }
                    let required = (*stride as usize).saturating_mul(frame.height as usize);
                    if data.len() < required {
                        return Err(ClipError::InvalidArgument(format!(
                            "BGRA buffer length {} is smaller than stride * height ({required})",
                            data.len()
                        )));
                    }
                    bgra_frame_to_nv12(
                        data,
                        *stride,
                        frame.width,
                        frame.height,
                        self.output_width,
                        self.output_height,
                    )
                }
                FramePayload::D3D11Texture(tex_handle) => CpuReadbackStaging::read_bgra_to_nv12(
                    &mut rt.cpu_readback_staging,
                    tex_handle.texture(),
                    self.output_width,
                    self.output_height,
                )?,
            };

            let buffer = unsafe { MFCreateMemoryBuffer(nv12.len() as u32) }
                .map_err(|e| ClipError::Encoder(format!("MFCreateMemoryBuffer failed: {e}")))?;
            unsafe {
                let mut dst_ptr: *mut u8 = ptr::null_mut();
                buffer.Lock(&mut dst_ptr, None, None)?;
                ptr::copy_nonoverlapping(nv12.as_ptr(), dst_ptr, nv12.len());
                buffer.Unlock()?;
                buffer.SetCurrentLength(nv12.len() as u32)?;
                sample.AddBuffer(&buffer)?;
            }
        }

        unsafe {
            sample.SetSampleTime(us_to_hns(frame.timestamp_us))?;
            sample.SetSampleDuration(us_to_hns(self.frame_duration_us as i64))?;
        }

        Ok(sample)
    }

    fn pull_one_output(&mut self) -> Result<Option<EncodedVideoPacket>> {
        const MAX_STREAM_CHANGE_RETRIES: u32 = 4;
        let mut stream_change_retries = 0u32;

        loop {
            let rt = self
                .runtime
                .as_mut()
                .ok_or_else(|| ClipError::Encoder("MF encoder not initialized".to_string()))?;

            let mft_provides_sample = (rt.output_stream_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                != 0;

            let caller_sample = if mft_provides_sample {
                None
            } else {
                let alloc_size = rt.output_stream_info.cbSize.max(512 * 1024);
                // SAFETY: Allocating caller-provided output sample + memory buffer when required by MFT.
                let sample = unsafe { MFCreateSample() }?;
                let mem_buf = unsafe { MFCreateMemoryBuffer(alloc_size) }?;
                unsafe { sample.AddBuffer(&mem_buf)? };
                Some(sample)
            };

            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: rt.output_stream_id,
                pSample: ManuallyDrop::new(caller_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status: u32 = 0;

            // SAFETY: Calling `IMFTransform::ProcessOutput` and properly taking/dropping the
            // `ManuallyDrop` COM fields (`pSample`, `pEvents`) on every exit path.
            let proc_res = unsafe {
                rt.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
            };
            let sample_opt = unsafe { ManuallyDrop::take(&mut out_buf.pSample) };
            let _events_opt = unsafe { ManuallyDrop::take(&mut out_buf.pEvents) };

            match proc_res {
                Ok(()) => {
                    let Some(sample) = sample_opt else {
                        return Ok(None);
                    };
                    return self.sample_to_packet(&sample).map(Some);
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    return Ok(None);
                }
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    stream_change_retries += 1;
                    if stream_change_retries > MAX_STREAM_CHANGE_RETRIES {
                        return Err(ClipError::Encoder(
                            "MFT repeatedly returned MF_E_TRANSFORM_STREAM_CHANGE".to_string(),
                        ));
                    }
                    debug!("MFT reported MF_E_TRANSFORM_STREAM_CHANGE; renegotiating output type");
                    // SAFETY: Renegotiating output type per Media Foundation MFT contract.
                    unsafe {
                        let new_type = rt
                            .transform
                            .GetOutputAvailableType(rt.output_stream_id, 0)?;
                        rt.transform
                            .SetOutputType(rt.output_stream_id, &new_type, 0)?;
                        rt.output_stream_info =
                            rt.transform.GetOutputStreamInfo(rt.output_stream_id)?;
                    }
                    continue;
                }
                Err(err) => {
                    return Err(ClipError::Encoder(format!(
                        "IMFTransform::ProcessOutput failed: {err}"
                    )));
                }
            }
        }
    }

    fn sample_to_packet(&mut self, sample: &IMFSample) -> Result<EncodedVideoPacket> {
        // SAFETY: Extracting contiguous bytes, timestamps, and clean-point flag from valid `IMFSample`.
        let (raw_bytes, sample_time_hns, sample_dur_hns, clean_point) = unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut ptr_buf: *mut u8 = ptr::null_mut();
            let mut cur_len: u32 = 0;
            buffer.Lock(&mut ptr_buf, None, Some(&mut cur_len))?;
            let copied = if !ptr_buf.is_null() && cur_len > 0 {
                std::slice::from_raw_parts(ptr_buf, cur_len as usize).to_vec()
            } else {
                Vec::new()
            };
            let _ = buffer.Unlock();

            let time_hns = sample.GetSampleTime().ok();
            let dur_hns = sample.GetSampleDuration().ok();
            let is_clean = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            (copied, time_hns, dur_hns, is_clean)
        };

        let data: Bytes = if self.codec == VideoCodec::Av1 {
            strip_ivf_framing(&raw_bytes)
        } else {
            normalize_to_4byte_annex_b(&raw_bytes)
        };
        let _ = self.param_cache.ingest(&data);

        let is_keyframe = clean_point || contains_keyframe(self.codec, &data);

        let popped_pts = self.pending_pts.pop_front();
        let raw_pts_us = sample_time_hns
            .map(hns_to_us)
            .or(popped_pts)
            .unwrap_or_else(|| {
                self.last_emitted_pts_us
                    .map_or(0, |p| p.saturating_add(self.frame_duration_us as i64))
            });
        let pts_us = match self.last_emitted_pts_us {
            Some(prev) if raw_pts_us <= prev => prev.saturating_add(1),
            _ => raw_pts_us,
        };
        self.last_emitted_pts_us = Some(pts_us);

        let duration_us = sample_dur_hns
            .filter(|&h| h > 0)
            .map(|h| hns_to_us(h).max(1) as u64)
            .unwrap_or(self.frame_duration_us);

        let codec_config = if is_keyframe {
            self.param_cache.codec_config()
        } else {
            None
        };

        Ok(EncodedVideoPacket {
            pts_us,
            dts_us: pts_us,
            duration_us,
            is_keyframe,
            codec: self.codec,
            width: self.output_width,
            height: self.output_height,
            data,
            codec_config,
        })
    }

    fn drain_sync_outputs(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<()> {
        while let Some(pkt) = self.pull_one_output()? {
            if !pkt.data.is_empty() {
                out.push(pkt);
            }
        }
        Ok(())
    }

    fn process_async_input_and_drain(
        &mut self,
        sample: &IMFSample,
        timestamp_us: i64,
        out: &mut Vec<EncodedVideoPacket>,
    ) -> Result<()> {
        // Wait until we hold at least one `METransformNeedInput` credit, servicing any
        // `METransformHaveOutput` events that arrive first so the pipeline never stalls.
        while self
            .runtime
            .as_ref()
            .is_some_and(|rt| rt.pending_need_input == 0)
        {
            let event_type = {
                let rt = self.runtime.as_ref().expect("runtime initialized");
                let eg = rt.event_gen.as_ref().ok_or_else(|| {
                    ClipError::Encoder("async MFT missing IMFMediaEventGenerator".to_string())
                })?;
                // SAFETY: Blocking wait for next async MFT event (`METransformNeedInput` / `HaveOutput`).
                let event = unsafe { eg.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                    .map_err(|e| {
                        ClipError::Encoder(format!("IMFMediaEventGenerator::GetEvent failed: {e}"))
                    })?;
                inspect_async_event(&event)?
            };

            if event_type == METransformNeedInput.0 as u32 {
                if let Some(rt) = self.runtime.as_mut() {
                    rt.pending_need_input = rt.pending_need_input.saturating_add(1);
                }
            } else if event_type == METransformHaveOutput.0 as u32 {
                if let Some(pkt) = self.pull_one_output()? {
                    if !pkt.data.is_empty() {
                        out.push(pkt);
                    }
                }
            } else if event_type == METransformDrainComplete.0 as u32 {
                return Ok(());
            }
        }

        // Consume one `METransformNeedInput` credit and feed the input sample.
        {
            let rt = self.runtime.as_mut().expect("runtime initialized");
            rt.pending_need_input = rt.pending_need_input.saturating_sub(1);
            // SAFETY: MFT granted an input credit via `METransformNeedInput`.
            unsafe { rt.transform.ProcessInput(rt.input_stream_id, sample, 0) }
                .map_err(|e| ClipError::Encoder(format!("async MFT ProcessInput failed: {e}")))?;
        }
        self.pending_pts.push_back(timestamp_us);

        // Non-blockingly harvest any immediately available outputs while preserving any
        // `METransformNeedInput` credits that arrive on the event queue.
        loop {
            let maybe_event = {
                let rt = self.runtime.as_ref().expect("runtime initialized");
                let Some(eg) = rt.event_gen.as_ref() else {
                    break;
                };
                // SAFETY: Non-blocking poll for ready output/input events.
                unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) }
            };
            match maybe_event {
                Ok(event) => {
                    let event_type = inspect_async_event(&event)?;
                    if event_type == METransformHaveOutput.0 as u32 {
                        if let Some(pkt) = self.pull_one_output()? {
                            if !pkt.data.is_empty() {
                                out.push(pkt);
                            }
                        }
                    } else if event_type == METransformNeedInput.0 as u32 {
                        if let Some(rt) = self.runtime.as_mut() {
                            rt.pending_need_input = rt.pending_need_input.saturating_add(1);
                        }
                    }
                }
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(err) => {
                    return Err(ClipError::Encoder(format!(
                        "async MFT non-blocking GetEvent failed: {err}"
                    )));
                }
            }
        }

        Ok(())
    }
}

impl VideoEncoder for MfVideoEncoder {
    fn name(&self) -> &str {
        &self.name
    }

    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        self.is_hardware
    }

    fn init(&mut self, width: u32, height: u32, fps: u32, config: &EncoderConfig) -> Result<()> {
        config.validate()?;
        if width < 2 || height < 2 {
            return Err(ClipError::InvalidArgument(format!(
                "encoder dimensions must be >= 2x2, got {width}x{height}"
            )));
        }
        if fps == 0 {
            return Err(ClipError::InvalidArgument("fps must be >= 1".to_string()));
        }

        // Tear down any existing runtime before re-initializing.
        self.runtime = None;

        let (out_w, out_h) = self.resolution_preset.resolve(width, height);
        self.config = config.clone();
        self.codec = config.codec;
        self.output_width = out_w;
        self.output_height = out_h;
        self.fps = fps;
        self.frame_duration_us = (1_000_000u64 / u64::from(fps)).max(1);
        self.keyframe_interval_us = i64::from(config.keyframe_interval_secs) * 1_000_000;
        self.param_cache = ParameterSetCache::new(config.codec);
        self.force_next_keyframe = true;
        self.last_keyframe_request_pts_us = None;
        self.last_emitted_pts_us = None;
        self.pending_pts.clear();

        let mf_guard = MfSessionGuard::new()?;
        let (info, activate_raw, transform) =
            select_and_activate_mft(config.codec, config.preference)?;
        let activate_guard = ActivateShutdownGuard::new(activate_raw);

        // Warn when a hardware-preferring configuration lands on a software MFT.
        // The user-facing notice is AV1-specific (H.264/HEVC users are not shown an
        // AV1 software-encoding warning) and uses the software MFT actually selected
        // plus detected DXGI adapters rather than a GPU model allow-list.
        self.fallback_notice = None;
        if !info.is_hardware && config.preference != EncoderPreference::Software {
            let notice = build_av1_software_fallback_notice(config.codec, &info.friendly_name);
            warn!(
                encoder = %info.friendly_name,
                codec = %config.codec,
                preference = %config.preference,
                notice = notice.as_deref().unwrap_or("<not surfaced for this codec>"),
                "hardware encoder unavailable; falling back to software encoding"
            );
            self.fallback_notice = notice;
        }

        // Unlock async hardware MFT if required by Media Foundation.
        let mut is_async = false;
        let mut event_gen: Option<IMFMediaEventGenerator> = None;
        // SAFETY: Querying MFT attributes to unlock asynchronous MFT operation.
        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            if unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0 {
                unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }.map_err(|e| {
                    ClipError::Encoder(format!("failed to set MF_TRANSFORM_ASYNC_UNLOCK: {e}"))
                })?;
                is_async = true;
                event_gen = transform.cast::<IMFMediaEventGenerator>().ok();
            }
        }

        // Acquire or create D3D11 device matching the MFT's GPU vendor when possible.
        // On hybrid-GPU systems (e.g. NVIDIA RTX 3070 capture + Intel QuickSync AV1 MFT),
        // binding the wrong GPU's D3D11 device causes `MF_E_UNSUPPORTED_D3D_TYPE` (0xC00D6D76).
        let mft_vendor_pci = gpu::pci_vendor_id(info.vendor);
        let shared_matches_vendor = self.shared_d3d11_device.as_ref().is_some_and(|handle| {
            let dev_pci = Self::device_vendor_id(handle.device());
            match (mft_vendor_pci, dev_pci) {
                (Some(want), Some(have)) => want == have,
                _ => true,
            }
        });

        let (d3d_device, allow_zero_copy) = if shared_matches_vendor {
            let dev = self
                .shared_d3d11_device
                .as_ref()
                .expect("checked above")
                .device()
                .clone();
            (dev, true)
        } else {
            let dev = Self::create_owned_d3d11_device_for_vendor(info.vendor)?;
            // If a shared capture device exists on a *different* GPU, skip zero-copy D3D
            // sharing and feed CPU-staged NV12 buffers to the MFT instead.
            let zero_copy = self.shared_d3d11_device.is_none();
            if !zero_copy {
                info!(
                    encoder = %info.friendly_name,
                    vendor = ?info.vendor,
                    "MFT GPU vendor differs from capture D3D11 device; using staged NV12 path"
                );
            }
            (dev, zero_copy)
        };
        if let Ok(mt) = d3d_device.cast::<ID3D11Multithread>() {
            // SAFETY: Ensuring multithread protection on shared or owned D3D11 device.
            let _ = unsafe { mt.SetMultithreadProtected(true) };
        }

        let mut uses_d3d_surfaces = false;
        let mut bound_manager: Option<IMFDXGIDeviceManager> = None;
        if allow_zero_copy {
            let mut reset_token: u32 = 0;
            let mut manager_opt: Option<IMFDXGIDeviceManager> = None;
            // SAFETY: Creating `IMFDXGIDeviceManager` and binding our D3D11 device.
            unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager_opt) }.map_err(
                |e| ClipError::Encoder(format!("MFCreateDXGIDeviceManager failed: {e}")),
            )?;
            let device_manager = manager_opt.ok_or_else(|| {
                ClipError::Encoder("MFCreateDXGIDeviceManager returned null manager".to_string())
            })?;
            unsafe { device_manager.ResetDevice(&d3d_device, reset_token) }.map_err(|e| {
                ClipError::Encoder(format!("IMFDXGIDeviceManager::ResetDevice failed: {e}"))
            })?;

            // SAFETY: Passing `IMFDXGIDeviceManager*` as `ULONG_PTR` per `MFT_MESSAGE_SET_D3D_MANAGER`.
            let d3d_bind_res = unsafe {
                transform.ProcessMessage(
                    MFT_MESSAGE_SET_D3D_MANAGER,
                    device_manager.as_raw() as usize,
                )
            };
            match d3d_bind_res {
                Ok(()) => {
                    uses_d3d_surfaces = true;
                    bound_manager = Some(device_manager);
                }
                Err(err) => {
                    debug!(
                        name = %info.friendly_name,
                        error = %err,
                        "MFT declined MFT_MESSAGE_SET_D3D_MANAGER; using CPU NV12 buffers"
                    );
                }
            }
        }

        // Determine input/output stream IDs (`E_NOTIMPL` means IDs are 0 and 0 per MSDN).
        let mut in_ids = [0u32; 1];
        let mut out_ids = [0u32; 1];
        // SAFETY: Querying stream IDs with 1-element slices.
        let (input_stream_id, output_stream_id) =
            match unsafe { transform.GetStreamIDs(&mut in_ids, &mut out_ids) } {
                Ok(()) => (in_ids[0], out_ids[0]),
                Err(err) if err.code() == E_NOTIMPL => (0, 0),
                Err(_) => (0, 0),
            };

        let codec_api = transform.cast::<ICodecAPI>().ok();
        if let Some(api) = &codec_api {
            Self::apply_codec_api(api, fps, config);
        }

        // Media Foundation video encoders require SetOutputType BEFORE SetInputType.
        let negotiate_res = Self::configure_output_type(
            &transform,
            output_stream_id,
            config.codec,
            out_w,
            out_h,
            fps,
            config.bitrate_kbps,
        )
        .and_then(|()| Self::configure_input_type(&transform, input_stream_id, out_w, out_h, fps));
        if let Err(err) = negotiate_res {
            if uses_d3d_surfaces {
                debug!(
                    encoder = %info.friendly_name,
                    error = %err,
                    "D3D media type negotiation failed; retrying MFT without D3D manager"
                );
                let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0) };
                bound_manager = None;
                uses_d3d_surfaces = false;
                Self::configure_output_type(
                    &transform,
                    output_stream_id,
                    config.codec,
                    out_w,
                    out_h,
                    fps,
                    config.bitrate_kbps,
                )?;
                Self::configure_input_type(&transform, input_stream_id, out_w, out_h, fps)?;
            } else {
                return Err(err);
            }
        }

        // Re-apply ICodecAPI parameters after media type negotiation for drivers that reset defaults.
        if let Some(api) = &codec_api {
            Self::apply_codec_api(api, fps, config);
        }

        // SAFETY: Querying output buffer ownership/size requirements.
        let output_stream_info = unsafe { transform.GetOutputStreamInfo(output_stream_id) }
            .map_err(|e| ClipError::Encoder(format!("GetOutputStreamInfo failed: {e}")))?;

        let video_processor = if uses_d3d_surfaces {
            Some(GpuVideoProcessor::new(
                &d3d_device,
                width,
                height,
                out_w,
                out_h,
                fps,
            )?)
        } else {
            None
        };

        // SAFETY: Signaling streaming start before feeding input samples.
        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        self.name = info.id.clone();
        self.is_hardware = info.is_hardware;

        info!(
            encoder = %info.friendly_name,
            id = %info.id,
            vendor = ?info.vendor,
            hardware = info.is_hardware,
            d3d_zero_copy = uses_d3d_surfaces,
            is_async,
            width = out_w,
            height = out_h,
            fps,
            bitrate_kbps = config.bitrate_kbps,
            "initialized Windows Media Foundation video encoder"
        );

        self.runtime = Some(MfRuntime {
            info,
            video_processor,
            cpu_readback_staging: None,
            codec_api,
            event_gen,
            _device_manager: bound_manager,
            transform,
            activate: activate_guard.into_inner(),
            is_async,
            pending_need_input: 0,
            drained: false,
            uses_d3d_surfaces,
            input_stream_id,
            output_stream_id,
            output_stream_info,
            _mf_guard: mf_guard,
        });

        Ok(())
    }

    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedVideoPacket>> {
        if self.runtime.is_none() {
            return Err(ClipError::Encoder(
                "MF encoder encode() called before init()".to_string(),
            ));
        }

        let sample = self.build_input_sample(frame)?;

        // Track keyframe cadence against input request PTS (not delayed output PTS) so pipelined
        // hardware MFTs with 2-5 frames in flight never spam back-to-back forced IDR frames.
        let interval_elapsed = self.last_keyframe_request_pts_us.is_none_or(|last_req| {
            frame.timestamp_us.saturating_sub(last_req) >= self.keyframe_interval_us
        });
        if self.force_next_keyframe || interval_elapsed {
            if let Some(api) = self.runtime.as_ref().and_then(|rt| rt.codec_api.as_ref()) {
                let force_val = variant_u32(1);
                // SAFETY: `CODECAPI_AVEncVideoForceKeyFrame` takes a `VT_UI4` value of `1`.
                if let Err(err) =
                    unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &force_val) }
                {
                    debug!(error = %err, "CODECAPI_AVEncVideoForceKeyFrame rejected");
                }
            }
            self.force_next_keyframe = false;
            self.last_keyframe_request_pts_us = Some(frame.timestamp_us);
        }

        let mut packets = Vec::new();
        let is_async = self.runtime.as_ref().is_some_and(|rt| rt.is_async);

        if is_async {
            self.process_async_input_and_drain(&sample, frame.timestamp_us, &mut packets)?;
        } else {
            let input_res = {
                let rt = self.runtime.as_ref().expect("runtime initialized");
                // SAFETY: Synchronous MFT `ProcessInput` with valid `IMFSample`.
                unsafe { rt.transform.ProcessInput(rt.input_stream_id, &sample, 0) }
            };
            match input_res {
                Ok(()) => {}
                Err(err) if err.code() == MF_E_NOTACCEPTING => {
                    self.drain_sync_outputs(&mut packets)?;
                    let rt = self.runtime.as_ref().expect("runtime initialized");
                    unsafe { rt.transform.ProcessInput(rt.input_stream_id, &sample, 0) }.map_err(
                        |e| ClipError::Encoder(format!("MFT ProcessInput retry failed: {e}")),
                    )?;
                }
                Err(err) => {
                    return Err(ClipError::Encoder(format!(
                        "MFT ProcessInput failed: {err}"
                    )));
                }
            }
            self.pending_pts.push_back(frame.timestamp_us);
            self.drain_sync_outputs(&mut packets)?;
        }

        Ok(packets)
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>> {
        let Some((is_async, already_drained)) =
            self.runtime.as_ref().map(|rt| (rt.is_async, rt.drained))
        else {
            return Ok(Vec::new());
        };
        if already_drained {
            return Ok(Vec::new());
        }

        {
            let rt = self.runtime.as_mut().expect("checked above");
            rt.drained = true;
            // SAFETY: Standard Media Foundation EOS + Drain sequence.
            unsafe {
                let _ = rt
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                rt.transform
                    .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                    .map_err(|e| {
                        ClipError::Encoder(format!("MFT_MESSAGE_COMMAND_DRAIN failed: {e}"))
                    })?;
            }
        }

        let mut packets = Vec::new();
        if is_async {
            loop {
                let event_type = {
                    let rt = self.runtime.as_ref().expect("checked above");
                    let Some(eg) = rt.event_gen.as_ref() else {
                        break;
                    };
                    // SAFETY: Draining remaining async MFT output events until `METransformDrainComplete`.
                    let ev = unsafe { eg.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                        .map_err(|e| {
                            ClipError::Encoder(format!(
                                "IMFMediaEventGenerator::GetEvent failed during flush: {e}"
                            ))
                        })?;
                    inspect_async_event(&ev)?
                };
                if event_type == METransformHaveOutput.0 as u32 {
                    if let Some(pkt) = self.pull_one_output()? {
                        if !pkt.data.is_empty() {
                            packets.push(pkt);
                        }
                    }
                } else if event_type == METransformDrainComplete.0 as u32 {
                    break;
                }
            }
        } else {
            self.drain_sync_outputs(&mut packets)?;
        }

        Ok(packets)
    }

    fn request_keyframe(&mut self) -> Result<()> {
        self.force_next_keyframe = true;
        Ok(())
    }

    fn codec_config(&self) -> Option<Bytes> {
        self.param_cache.codec_config()
    }

    fn fallback_notice(&self) -> Option<&str> {
        self.fallback_notice.as_deref()
    }
}

/// Build the user-facing warning shown when a hardware-preferring encoder configuration
/// falls back to a software MFT because no usable hardware AV1 encoder supports the codec.
///
/// Returns `None` for codecs without a warning (H.264/HEVC) and lets the shared encoder
/// helper explain the fallback using the software MFT actually selected plus the DXGI
/// adapters detected on this system.
fn build_av1_software_fallback_notice(codec: VideoCodec, encoder_name: &str) -> Option<String> {
    if codec != VideoCodec::Av1 {
        return None;
    }
    let gpus = crate::detected_gpu_summary();
    Some(crate::av1_software_encoding_message(
        encoder_name,
        gpus.as_deref(),
    ))
}

/// Strip optional IVF (`DKIF`) file/frame headers emitted by some Windows AV1 MFTs (such as
/// Intel QuickSync AV1) so packets contain raw low-overhead AV1 OBUs required by WebM (`V_AV1`).
fn strip_ivf_framing(raw: &[u8]) -> Bytes {
    let mut slice = raw;
    if slice.len() >= 44 && &slice[0..4] == b"DKIF" && &slice[8..12] == b"AV01" {
        let hdr_len = u16::from_le_bytes([slice[6], slice[7]]) as usize;
        if hdr_len >= 32 && hdr_len < slice.len() {
            slice = &slice[hdr_len..];
        }
    }
    if slice.len() > 12 {
        let frame_size = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as usize;
        if frame_size == slice.len() - 12 {
            slice = &slice[12..];
        }
    }
    Bytes::copy_from_slice(slice)
}
