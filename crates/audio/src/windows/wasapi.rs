//! Windows 10/11 WASAPI multi-track audio capture backend.
//!
//! Supports all three `cliprs` audio tracks with native Windows APIs:
//! - **Track 1 (`GameSystem`)**: System desktop loopback (`AUDCLNT_STREAMFLAGS_LOOPBACK`)
//!   on the default or selected render endpoint, OR Windows 10 2004+ **Process Loopback**
//!   (`ActivateAudioInterfaceAsync` + `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` +
//!   `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`) with automatic fallback to
//!   system loopback when unavailable.
//! - **Track 2 (`Microphone`)**: Event-driven WASAPI capture endpoint (`eCapture`) with
//!   optional live pure-Rust RNNoise (`nnnoiseless`) noise suppression.
//! - **Track 3 (`VoiceChat`)**: Process loopback targeting configured executables (e.g.
//!   `Discord.exe` via `find_process_id_by_name`), cleanly waiting if the voice chat app
//!   is not running yet and attaching automatically once it launches.

use std::mem::{size_of, ManuallyDrop};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cliprs_common::{
    AudioCaptureBackend, AudioPcmFrame, AudioTrackKind, AudioTrackSettings, ClipError, Result,
};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError};
use parking_lot::Mutex;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, ActivateAudioInterfaceAsync,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, IAgileObject, IAgileObject_Impl, BLOB, CLSCTX_ALL,
};
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows_core::{implement, ComObject, ComObjectInner, Interface, HRESULT, HSTRING, PCWSTR};

use crate::clock::{SharedMediaClock, TrackPtsTracker};
use crate::devices::find_first_matching_process_id;
use crate::dsp::{
    adapt_channels, apply_track_gain, f32_le_bytes_to_f32, i16_le_bytes_to_f32,
    i24_le_bytes_to_f32, i32_le_bytes_to_f32, LinearResampler, RnnoiseProcessor,
};
use crate::synthetic::send_drop_oldest;

use super::{CoTaskMemPtr, ComGuard, OwnedHandle};

/// Bounded channel capacity between WASAPI capture thread and downstream audio encoder.
const WASAPI_QUEUE_CAPACITY: usize = 64;

/// WASAPI shared-mode buffer duration in 100-nanosecond units (`100 ms`).
const WASAPI_BUFFER_DURATION_HNS: i64 = 1_000_000;

/// Timeout waiting for `ActivateAudioInterfaceAsync` completion (`5 s`).
const PROCESS_LOOPBACK_ACTIVATE_TIMEOUT_MS: u32 = 5_000;

/// Wait slice for `WaitForMultipleObjects` in capture loop (`50 ms`).
const CAPTURE_WAIT_TIMEOUT_MS: u32 = 50;

/// Polling interval while waiting for a configured voice-chat process to launch (`500 ms`).
const PROCESS_WAIT_POLL_MS: u32 = 500;

/// Maximum backoff while no configured voice-chat process is running (`5 s`). Process
/// enumeration (`CreateToolhelp32Snapshot`) is not free, and an idle voice-chat track should
/// not enumerate every process twice per second for an entire session.
const PROCESS_WAIT_POLL_MAX_MS: u32 = 5_000;

/// Adaptive polling delay for the voice-chat process watcher: starts responsive and backs off
/// while no matching executable is running, then resets as soon as one attaches.
#[derive(Debug, Clone, Copy)]
struct ProcessPollBackoff {
    next_ms: u32,
}

impl ProcessPollBackoff {
    fn new() -> Self {
        Self {
            next_ms: PROCESS_WAIT_POLL_MS,
        }
    }

    fn reset(&mut self) {
        self.next_ms = PROCESS_WAIT_POLL_MS;
    }

    /// Return the delay to use for this miss and double it for the next one (capped).
    fn next_wait_ms(&mut self) -> u32 {
        let wait = self.next_ms;
        self.next_ms = self.next_ms.saturating_mul(2).min(PROCESS_WAIT_POLL_MAX_MS);
        wait
    }
}

/// Selection mode determining which Windows WASAPI audio source [`WasapiCaptureBackend`] opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WasapiCaptureMode {
    /// Full desktop system loopback on the specified render endpoint ID (or default output).
    SystemLoopback { device_id: Option<String> },
    /// Windows 10 2004+ Process Loopback isolating `pid` and its child process tree.
    /// When `fallback_to_system` is `true`, automatically falls back to desktop system loopback
    /// if the process loopback API is unavailable or fails to activate.
    ProcessLoopback {
        pid: u32,
        fallback_to_system: bool,
        fallback_device_id: Option<String>,
    },
    /// Process loopback targeting the first running executable in `process_names`
    /// (e.g. `["Discord.exe", "DiscordPTB.exe"]`). If none is running yet, waits cleanly
    /// without failing and attaches automatically once a matching process starts.
    ProcessNameLoopback { process_names: Vec<String> },
    /// Microphone / line-in capture endpoint (`eCapture`).
    Microphone { device_id: Option<String> },
}

/// Decoded WASAPI stream PCM sample layout extracted from `WAVEFORMATEX`/`WAVEFORMATEXTENSIBLE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaveSampleEncoding {
    Float32,
    Int16,
    Int24,
    Int32,
}

#[derive(Debug, Clone, Copy)]
struct ParsedWaveFormat {
    sample_rate: u32,
    channels: u16,
    block_align: u16,
    encoding: WaveSampleEncoding,
}

/// COM completion handler for Windows 10/11 `ActivateAudioInterfaceAsync` process loopback.
///
/// Owns an `Arc<OwnedHandle>` for the manual-reset completion event so even if the caller
/// times out waiting on activation, a late `ActivateCompleted` callback still signals a
/// valid, unclosed Win32 event handle rather than risking use-after-close.
#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ProcessLoopbackCompletionHandler {
    event: Arc<OwnedHandle>,
    result: Mutex<Option<Result<IAudioClient>>>,
}

// SAFETY: `event` is a thread-safe `Arc<OwnedHandle>` and `result` is guarded by a `Mutex`.
unsafe impl Send for ProcessLoopbackCompletionHandler {}
unsafe impl Sync for ProcessLoopbackCompletionHandler {}

impl IAgileObject_Impl for ProcessLoopbackCompletionHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessLoopbackCompletionHandler_Impl {
    fn ActivateCompleted(
        &self,
        activate_operation: windows_core::Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        let outcome: Result<IAudioClient> = (|| {
            let op = activate_operation.as_ref().ok_or_else(|| {
                ClipError::Audio(
                    "ActivateCompleted received null IActivateAudioInterfaceAsyncOperation"
                        .to_string(),
                )
            })?;

            let mut activate_hr = HRESULT(0);
            let mut activated_unk: Option<windows_core::IUnknown> = None;
            // SAFETY: Calling `GetActivateResult` inside `ActivateCompleted` per WASAPI contract.
            unsafe { op.GetActivateResult(&mut activate_hr, &mut activated_unk) }.map_err(|e| {
                ClipError::Audio(format!(
                    "IActivateAudioInterfaceAsyncOperation::GetActivateResult failed: {e}"
                ))
            })?;

            activate_hr.ok().map_err(|e| {
                ClipError::Audio(format!("WASAPI process loopback activation failed: {e}"))
            })?;

            let unk = activated_unk.ok_or_else(|| {
                ClipError::Audio(
                    "WASAPI process loopback returned null IAudioClient interface".to_string(),
                )
            })?;

            unk.cast::<IAudioClient>().map_err(|e| {
                ClipError::Audio(format!(
                    "failed to query IAudioClient from process loopback activation: {e}"
                ))
            })
        })();

        *self.result.lock() = Some(outcome);
        // SAFETY: `self.event` keeps the Win32 event handle open for the entire COM object lifetime.
        let _ = unsafe { SetEvent(self.event.raw()) };
        Ok(())
    }
}

struct ActiveWasapi {
    stop_flag: Arc<AtomicBool>,
    stop_event: Arc<OwnedHandle>,
    rx: Receiver<AudioPcmFrame>,
    worker: Option<JoinHandle<()>>,
}

/// Native Windows WASAPI [`AudioCaptureBackend`] supporting system loopback, Windows 10/11
/// process-tree loopback, and microphone capture with live RNNoise suppression.
pub struct WasapiCaptureBackend {
    name: &'static str,
    track_id: u8,
    kind: AudioTrackKind,
    mode: WasapiCaptureMode,
    clock: SharedMediaClock,
    active: Option<ActiveWasapi>,
}

impl WasapiCaptureBackend {
    /// Create a WASAPI capture backend for `kind` using its default 1-based track ID.
    pub fn new(kind: AudioTrackKind, mode: WasapiCaptureMode, clock: SharedMediaClock) -> Self {
        Self::with_track_id(kind.default_track_id(), kind, mode, clock)
    }

    /// Create a WASAPI capture backend with an explicit 1-based `track_id`.
    pub fn with_track_id(
        track_id: u8,
        kind: AudioTrackKind,
        mode: WasapiCaptureMode,
        clock: SharedMediaClock,
    ) -> Self {
        let name = match &mode {
            WasapiCaptureMode::SystemLoopback { .. } => "wasapi-system-loopback",
            WasapiCaptureMode::ProcessLoopback { .. } => "wasapi-process-loopback",
            WasapiCaptureMode::ProcessNameLoopback { .. } => "wasapi-voice-process-loopback",
            WasapiCaptureMode::Microphone { .. } => "wasapi-microphone",
        };
        Self {
            name,
            track_id,
            kind,
            mode,
            clock,
            active: None,
        }
    }

    /// Convenience constructor for Track 1 (`GameSystem`) system or process loopback.
    pub fn game_system(
        device_id: Option<String>,
        target_pid: Option<u32>,
        clock: SharedMediaClock,
    ) -> Self {
        let mode = match target_pid {
            Some(pid) if pid != 0 => WasapiCaptureMode::ProcessLoopback {
                pid,
                fallback_to_system: true,
                fallback_device_id: device_id,
            },
            _ => WasapiCaptureMode::SystemLoopback { device_id },
        };
        Self::new(AudioTrackKind::GameSystem, mode, clock)
    }

    /// Convenience constructor for Track 2 (`Microphone`).
    pub fn microphone(device_id: Option<String>, clock: SharedMediaClock) -> Self {
        Self::new(
            AudioTrackKind::Microphone,
            WasapiCaptureMode::Microphone { device_id },
            clock,
        )
    }

    /// Convenience constructor for Track 3 (`VoiceChat`) isolating configured executables.
    pub fn voice_chat(process_names: Vec<String>, clock: SharedMediaClock) -> Self {
        Self::new(
            AudioTrackKind::VoiceChat,
            WasapiCaptureMode::ProcessNameLoopback { process_names },
            clock,
        )
    }
}

impl AudioCaptureBackend for WasapiCaptureBackend {
    fn name(&self) -> &str {
        self.name
    }

    fn track_kind(&self) -> AudioTrackKind {
        self.kind
    }

    fn track_id(&self) -> u8 {
        self.track_id
    }

    fn start(
        &mut self,
        sample_rate: u32,
        channels: u16,
        settings: &AudioTrackSettings,
    ) -> Result<()> {
        if self.active.is_some() {
            self.stop()?;
        }
        if sample_rate == 0 {
            return Err(ClipError::InvalidArgument(
                "WASAPI target sample_rate must be > 0".to_string(),
            ));
        }
        if !matches!(channels, 1 | 2) {
            return Err(ClipError::InvalidArgument(format!(
                "WASAPI target channels must be 1 or 2, got {channels}"
            )));
        }

        // SAFETY: Creating an unnamed manual-reset Win32 event to wake the capture loop on `stop()`.
        let raw_stop_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|e| ClipError::Audio(format!("CreateEventW (stop event) failed: {e}")))?;
        let stop_event = Arc::new(OwnedHandle::new(raw_stop_event)?);

        let stop_flag = Arc::new(AtomicBool::new(false));
        let (tx, rx) = bounded::<AudioPcmFrame>(WASAPI_QUEUE_CAPACITY);
        let drop_rx = rx.clone();

        // One-shot startup handshake so immediate device-open errors surface from `start()`.
        let (init_tx, init_rx) = crossbeam_channel::bounded::<Result<()>>(1);

        let worker_stop = Arc::clone(&stop_flag);
        let worker_stop_event = Arc::clone(&stop_event);
        let track_id = self.track_id;
        let kind = self.kind;
        let mode = self.mode.clone();
        let clock = self.clock.clone();
        let track_settings = settings.clone();

        let worker = thread::Builder::new()
            .name(format!("cliprs-wasapi-t{track_id}"))
            .spawn(move || {
                run_wasapi_worker(
                    track_id,
                    kind,
                    mode,
                    sample_rate,
                    channels,
                    track_settings,
                    clock,
                    worker_stop,
                    worker_stop_event,
                    tx,
                    drop_rx,
                    init_tx,
                );
            })
            .map_err(|e| ClipError::Audio(format!("failed to spawn WASAPI worker thread: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => {
                self.active = Some(ActiveWasapi {
                    stop_flag,
                    stop_event,
                    rx,
                    worker: Some(worker),
                });
                Ok(())
            }
            Ok(Err(err)) => {
                stop_flag.store(true, Ordering::Release);
                // SAFETY: Signaling stop event so worker exits promptly.
                let _ = unsafe { SetEvent(stop_event.raw()) };
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                let _ = unsafe { SetEvent(stop_event.raw()) };
                let _ = worker.join();
                Err(ClipError::Audio(
                    "WASAPI capture worker terminated before completing initialization".to_string(),
                ))
            }
        }
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<AudioPcmFrame>> {
        let Some(active) = self.active.as_ref() else {
            return Ok(None);
        };
        match active.rx.recv_timeout(timeout) {
            Ok(frame) => Ok(Some(frame)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Ok(None),
        }
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(mut active) = self.active.take() {
            active.stop_flag.store(true, Ordering::Release);
            // SAFETY: Signaling manual-reset stop event so `WaitForMultipleObjects` wakes immediately.
            let _ = unsafe { SetEvent(active.stop_event.raw()) };
            drop(active.rx);
            if let Some(worker) = active.worker.take() {
                let _ = worker.join();
            }
        }
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| !a.stop_flag.load(Ordering::Acquire))
    }
}

impl Drop for WasapiCaptureBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_wasapi_worker(
    track_id: u8,
    kind: AudioTrackKind,
    mode: WasapiCaptureMode,
    target_rate: u32,
    target_channels: u16,
    settings: AudioTrackSettings,
    clock: SharedMediaClock,
    stop_flag: Arc<AtomicBool>,
    stop_event: Arc<OwnedHandle>,
    tx: crossbeam_channel::Sender<AudioPcmFrame>,
    drop_rx: Receiver<AudioPcmFrame>,
    init_tx: crossbeam_channel::Sender<Result<()>>,
) {
    let _com = match ComGuard::new() {
        Ok(g) => g,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    // ProcessNameLoopback (VoiceChat) succeeds immediately even if Discord/TeamSpeak is not yet
    // running, then polls cleanly until a matching process appears.
    if let WasapiCaptureMode::ProcessNameLoopback { process_names } = mode {
        let _ = init_tx.send(Ok(()));
        run_process_name_loopback_loop(
            track_id,
            kind,
            &process_names,
            target_rate,
            target_channels,
            &settings,
            &clock,
            &stop_flag,
            &stop_event,
            &tx,
            &drop_rx,
        );
        return;
    }

    let session = match open_wasapi_session(&mode, target_rate, target_channels) {
        Ok(s) => s,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let _ = init_tx.send(Ok(()));

    if let Err(err) = pump_wasapi_session(
        track_id,
        kind,
        session,
        target_rate,
        target_channels,
        &settings,
        &clock,
        &stop_flag,
        &stop_event,
        &tx,
        &drop_rx,
    ) {
        warn!(track_id, ?kind, error = %err, "WASAPI capture session ended with error");
    }
}

#[allow(clippy::too_many_arguments)]
fn run_process_name_loopback_loop(
    track_id: u8,
    kind: AudioTrackKind,
    process_names: &[String],
    target_rate: u32,
    target_channels: u16,
    settings: &AudioTrackSettings,
    clock: &SharedMediaClock,
    stop_flag: &AtomicBool,
    stop_event: &OwnedHandle,
    tx: &crossbeam_channel::Sender<AudioPcmFrame>,
    drop_rx: &Receiver<AudioPcmFrame>,
) {
    let mut logged_waiting = false;
    let mut backoff = ProcessPollBackoff::new();

    while !stop_flag.load(Ordering::Acquire) {
        let mut matched_process = false;
        if let Some((exe_name, pid)) = find_first_matching_process_id(process_names) {
            matched_process = true;
            backoff.reset();
            info!(
                track_id,
                ?kind,
                process = %exe_name,
                pid,
                "attaching WASAPI process loopback to voice chat process"
            );
            logged_waiting = false;

            match open_process_loopback_session(pid, target_rate, target_channels) {
                Ok(session) => {
                    if let Err(err) = pump_wasapi_session(
                        track_id,
                        kind,
                        session,
                        target_rate,
                        target_channels,
                        settings,
                        clock,
                        stop_flag,
                        stop_event,
                        tx,
                        drop_rx,
                    ) {
                        debug!(
                            track_id,
                            ?kind,
                            process = %exe_name,
                            pid,
                            error = %err,
                            "voice chat process loopback session disconnected; waiting for process"
                        );
                    }
                }
                Err(err) => {
                    warn!(
                        track_id,
                        ?kind,
                        process = %exe_name,
                        pid,
                        error = %err,
                        "failed to activate voice chat process loopback; will retry"
                    );
                }
            }
        } else if !logged_waiting {
            debug!(
                track_id,
                ?kind,
                candidates = ?process_names,
                "no configured voice chat process running yet; waiting cleanly"
            );
            logged_waiting = true;
        }

        if stop_flag.load(Ordering::Acquire) {
            break;
        }

        // Responsive 500 ms polling when a match was just seen (e.g. it exited and may restart),
        // backing off to 5 s while no matching process is running so idle voice-chat tracks do
        // not enumerate the process list constantly.
        let wait_ms = if matched_process {
            PROCESS_WAIT_POLL_MS
        } else {
            backoff.next_wait_ms()
        };

        // Wait on stop_event with the adaptive poll timeout so `stop()` wakes immediately.
        // SAFETY: `stop_event` is a valid manual-reset Win32 event handle.
        let wait = unsafe { WaitForSingleObject(stop_event.raw(), wait_ms) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
    }
}

struct WasapiSession {
    audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    sample_event: OwnedHandle,
    format: ParsedWaveFormat,
}

impl Drop for WasapiSession {
    fn drop(&mut self) {
        // SAFETY: Cleanly stopping the WASAPI audio client before releasing COM references.
        let _ = unsafe { self.audio_client.Stop() };
    }
}

fn open_wasapi_session(
    mode: &WasapiCaptureMode,
    target_rate: u32,
    target_channels: u16,
) -> Result<WasapiSession> {
    match mode {
        WasapiCaptureMode::SystemLoopback { device_id } => {
            open_endpoint_session(device_id.as_deref(), true)
        }
        WasapiCaptureMode::Microphone { device_id } => {
            open_endpoint_session(device_id.as_deref(), false)
        }
        WasapiCaptureMode::ProcessLoopback {
            pid,
            fallback_to_system,
            fallback_device_id,
        } => match open_process_loopback_session(*pid, target_rate, target_channels) {
            Ok(session) => Ok(session),
            Err(err) if *fallback_to_system => {
                warn!(
                    pid,
                    error = %err,
                    "WASAPI process loopback unavailable; falling back to system loopback"
                );
                open_endpoint_session(fallback_device_id.as_deref(), true)
            }
            Err(err) => Err(err),
        },
        WasapiCaptureMode::ProcessNameLoopback { .. } => Err(ClipError::Audio(
            "ProcessNameLoopback is handled by the dedicated polling loop".to_string(),
        )),
    }
}

fn open_endpoint_session(device_id: Option<&str>, loopback: bool) -> Result<WasapiSession> {
    // SAFETY: COM is initialized on the worker thread.
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
    .map_err(|e| ClipError::Audio(format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}")))?;

    let flow = if loopback { eRender } else { eCapture };
    let device: IMMDevice = if let Some(id) = device_id.filter(|s| !s.trim().is_empty()) {
        let wide_id = HSTRING::from(id);
        match unsafe { enumerator.GetDevice(PCWSTR(wide_id.as_ptr())) } {
            Ok(dev) => dev,
            Err(e) => {
                warn!(
                    device_id = id,
                    loopback,
                    error = %e,
                    "saved WASAPI device unavailable; falling back to system default endpoint"
                );
                unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }.map_err(|def_err| {
                    ClipError::Audio(format!(
                        "GetDevice({id}) failed ({e}) and GetDefaultAudioEndpoint(loopback={loopback}) failed: {def_err}"
                    ))
                })?
            }
        }
    } else {
        unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }.map_err(|e| {
            ClipError::Audio(format!(
                "GetDefaultAudioEndpoint(loopback={loopback}) failed: {e}"
            ))
        })?
    };

    // SAFETY: Activating `IAudioClient` on the chosen `IMMDevice`.
    let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| ClipError::Audio(format!("IMMDevice::Activate(IAudioClient) failed: {e}")))?;

    // SAFETY: `GetMixFormat` returns a COM task-allocated `WAVEFORMATEX` pointer freed on drop.
    let mix_fmt_ptr = unsafe { audio_client.GetMixFormat() }
        .map_err(|e| ClipError::Audio(format!("IAudioClient::GetMixFormat failed: {e}")))?;
    let mix_fmt_guard = CoTaskMemPtr::new(mix_fmt_ptr);
    if mix_fmt_guard.is_null() {
        return Err(ClipError::Audio(
            "IAudioClient::GetMixFormat returned null pointer".to_string(),
        ));
    }

    let parsed = parse_wave_format(mix_fmt_guard.as_ptr())?;
    let stream_flags = if loopback {
        AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
    } else {
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK
    };

    // SAFETY: Initializing shared-mode WASAPI session with the device's native mix format.
    unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            stream_flags,
            WASAPI_BUFFER_DURATION_HNS,
            0,
            mix_fmt_guard.as_ptr(),
            None,
        )
    }
    .map_err(|e| {
        ClipError::Audio(format!(
            "IAudioClient::Initialize(loopback={loopback}) failed: {e}"
        ))
    })?;

    finalize_audio_client(audio_client, parsed)
}

fn open_process_loopback_session(
    pid: u32,
    sample_rate: u32,
    channels: u16,
) -> Result<WasapiSession> {
    if pid == 0 {
        return Err(ClipError::InvalidArgument(
            "process loopback requires non-zero target PID".to_string(),
        ));
    }

    let audio_client = activate_process_loopback_client(pid)?;

    // Note: Windows Process Loopback virtual clients do NOT implement `GetMixFormat` (`E_NOTIMPL`).
    // Callers specify their desired IEEE float32 `WAVEFORMATEX` directly in `Initialize()`.
    let ch = channels.clamp(1, 2);
    let block_align = ch * 4;
    let avg_bytes_per_sec = sample_rate.saturating_mul(u32::from(block_align));
    let wfx = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: ch,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: avg_bytes_per_sec,
        nBlockAlign: block_align,
        wBitsPerSample: 32,
        cbSize: 0,
    };

    let parsed = ParsedWaveFormat {
        sample_rate,
        channels: ch,
        block_align,
        encoding: WaveSampleEncoding::Float32,
    };

    // SAFETY: Initializing the activated process-loopback `IAudioClient` in shared loopback +
    // event-driven mode with IEEE float32 PCM.
    unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            WASAPI_BUFFER_DURATION_HNS,
            0,
            &wfx,
            None,
        )
    }
    .map_err(|e| {
        ClipError::Audio(format!(
            "IAudioClient::Initialize(process_loopback, pid={pid}) failed: {e}"
        ))
    })?;

    finalize_audio_client(audio_client, parsed)
}

fn activate_process_loopback_client(pid: u32) -> Result<IAudioClient> {
    // SAFETY: Creating a manual-reset Win32 event waited on until `ActivateCompleted` fires.
    let raw_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| {
        ClipError::Audio(format!(
            "CreateEventW (process loopback activation) failed: {e}"
        ))
    })?;
    let event = Arc::new(OwnedHandle::new(raw_event)?);

    let handler_obj: ComObject<ProcessLoopbackCompletionHandler> =
        ProcessLoopbackCompletionHandler {
            event: Arc::clone(&event),
            result: Mutex::new(None),
        }
        .into_object();
    let handler_iface: IActivateAudioInterfaceCompletionHandler = handler_obj.to_interface();

    let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };

    // IMPORTANT: `windows::Win32::System::Com::StructuredStorage::PROPVARIANT` implements `Drop`
    // calling `PropVariantClear` (which invokes `CoTaskMemFree` on `VT_BLOB`). Wrap the
    // stack-borrowed `PROPVARIANT` in `ManuallyDrop` so `PropVariantClear` NEVER frees our
    // stack `activation_params`! `ActivateAudioInterfaceAsync` synchronously copies the blob
    // before returning.
    let propvariant = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: (&mut activation_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS)
                            .cast::<u8>(),
                    },
                },
            }),
        },
    });

    // Keep `_operation` alive until the completion event fires.
    // SAFETY: Calling Windows 10 2004+ `ActivateAudioInterfaceAsync` with
    // `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` and an agile completion handler.
    let _operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*propvariant),
            &handler_iface,
        )
    }
    .map_err(|e| {
        ClipError::Audio(format!(
            "ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, pid={pid}) failed: {e}"
        ))
    })?;

    // SAFETY: Waiting on our manual-reset completion event.
    let wait = unsafe { WaitForSingleObject(event.raw(), PROCESS_LOOPBACK_ACTIVATE_TIMEOUT_MS) };
    if wait != WAIT_OBJECT_0 {
        return Err(ClipError::Audio(format!(
            "timed out waiting for WASAPI process loopback activation (pid={pid})"
        )));
    }

    let outcome = handler_obj.result.lock().take().ok_or_else(|| {
        ClipError::Audio(format!(
            "WASAPI process loopback completion handler signaled without result (pid={pid})"
        ))
    })?;
    outcome
}

fn finalize_audio_client(
    audio_client: IAudioClient,
    format: ParsedWaveFormat,
) -> Result<WasapiSession> {
    // SAFETY: Creating auto-reset event signaled by WASAPI whenever new captured frames are ready.
    let raw_sample_event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
        .map_err(|e| ClipError::Audio(format!("CreateEventW (WASAPI sample event) failed: {e}")))?;
    let sample_event = OwnedHandle::new(raw_sample_event)?;

    // SAFETY: Registering the sample-ready event and obtaining `IAudioCaptureClient`, then starting capture.
    unsafe { audio_client.SetEventHandle(sample_event.raw()) }
        .map_err(|e| ClipError::Audio(format!("IAudioClient::SetEventHandle failed: {e}")))?;

    let capture_client: IAudioCaptureClient =
        unsafe { audio_client.GetService() }.map_err(|e| {
            ClipError::Audio(format!(
                "IAudioClient::GetService(IAudioCaptureClient) failed: {e}"
            ))
        })?;

    unsafe { audio_client.Start() }
        .map_err(|e| ClipError::Audio(format!("IAudioClient::Start failed: {e}")))?;

    Ok(WasapiSession {
        audio_client,
        capture_client,
        sample_event,
        format,
    })
}

fn parse_wave_format(wfx_ptr: *const WAVEFORMATEX) -> Result<ParsedWaveFormat> {
    if wfx_ptr.is_null() {
        return Err(ClipError::Audio("null WAVEFORMATEX pointer".to_string()));
    }

    // SAFETY: `WAVEFORMATEX` is `#[repr(C, packed(1))]`; reading via `read_unaligned` is sound.
    let wfx = unsafe { ptr::read_unaligned(wfx_ptr) };
    let format_tag = u32::from(wfx.wFormatTag);
    let sample_rate = wfx.nSamplesPerSec;
    let channels = wfx.nChannels;
    let bits = wfx.wBitsPerSample;
    let block_align = wfx.nBlockAlign;

    if sample_rate == 0 || channels == 0 || block_align == 0 {
        return Err(ClipError::Audio(format!(
            "invalid WAVEFORMATEX geometry: rate={sample_rate}, ch={channels}, block_align={block_align}"
        )));
    }
    let expected_block_align = channels.saturating_mul(bits / 8);
    if bits % 8 != 0 || expected_block_align == 0 || block_align != expected_block_align {
        return Err(ClipError::Audio(format!(
            "unsupported WAVEFORMATEX block alignment: block_align={block_align}, expected={expected_block_align} (ch={channels}, bits={bits})"
        )));
    }

    let encoding = if format_tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
        WaveSampleEncoding::Float32
    } else if format_tag == WAVE_FORMAT_PCM {
        match bits {
            16 => WaveSampleEncoding::Int16,
            24 => WaveSampleEncoding::Int24,
            32 => WaveSampleEncoding::Int32,
            _ => {
                return Err(ClipError::Audio(format!(
                    "unsupported WASAPI PCM bit depth: {bits}"
                )));
            }
        }
    } else if format_tag == WAVE_FORMAT_EXTENSIBLE && wfx.cbSize >= 22 {
        // SAFETY: `wFormatTag == WAVE_FORMAT_EXTENSIBLE` and `cbSize >= 22` guarantees a valid
        // `WAVEFORMATEXTENSIBLE` layout at `wfx_ptr`.
        let ext = unsafe { ptr::read_unaligned(wfx_ptr.cast::<WAVEFORMATEXTENSIBLE>()) };
        let subformat = ext.SubFormat;
        if subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
            WaveSampleEncoding::Float32
        } else if subformat == KSDATAFORMAT_SUBTYPE_PCM {
            match bits {
                16 => WaveSampleEncoding::Int16,
                24 => WaveSampleEncoding::Int24,
                32 => WaveSampleEncoding::Int32,
                _ => {
                    return Err(ClipError::Audio(format!(
                        "unsupported WASAPI extensible PCM bit depth: {bits}"
                    )));
                }
            }
        } else {
            return Err(ClipError::Audio(format!(
                "unsupported WASAPI extensible SubFormat {:?} ({bits}-bit)",
                subformat
            )));
        }
    } else {
        return Err(ClipError::Audio(format!(
            "unsupported WASAPI WAVEFORMATEX format_tag={format_tag}, bits={bits}"
        )));
    };

    Ok(ParsedWaveFormat {
        sample_rate,
        channels,
        block_align,
        encoding,
    })
}

#[allow(clippy::too_many_arguments)]
fn pump_wasapi_session(
    track_id: u8,
    kind: AudioTrackKind,
    session: WasapiSession,
    target_rate: u32,
    target_channels: u16,
    settings: &AudioTrackSettings,
    clock: &SharedMediaClock,
    stop_flag: &AtomicBool,
    stop_event: &OwnedHandle,
    tx: &crossbeam_channel::Sender<AudioPcmFrame>,
    drop_rx: &Receiver<AudioPcmFrame>,
) -> Result<()> {
    let fmt = session.format;
    debug!(
        track_id,
        ?kind,
        in_rate = fmt.sample_rate,
        in_channels = fmt.channels,
        encoding = ?fmt.encoding,
        target_rate,
        target_channels,
        noise_suppression = settings.noise_suppression,
        "WASAPI capture loop running"
    );

    let mut rnnoise = if settings.noise_suppression {
        Some(RnnoiseProcessor::with_output_rate(
            fmt.sample_rate,
            target_rate,
            target_channels,
        )?)
    } else {
        None
    };

    let mut resampler = if rnnoise.is_none() && fmt.sample_rate != target_rate {
        Some(LinearResampler::new(
            fmt.sample_rate,
            target_rate,
            target_channels,
        )?)
    } else {
        None
    };

    let mut pts_tracker = TrackPtsTracker::new(clock.clone(), target_rate);
    let mut decoded_f32: Vec<f32> = Vec::with_capacity(4096);
    let mut resampled_f32: Vec<f32> = Vec::with_capacity(4096);
    let wait_handles = [session.sample_event.raw(), stop_event.raw()];

    while !stop_flag.load(Ordering::Acquire) {
        // SAFETY: Waiting for either a WASAPI sample-ready event, stop signal, or short timeout.
        let wait_res =
            unsafe { WaitForMultipleObjects(&wait_handles, false, CAPTURE_WAIT_TIMEOUT_MS) };
        if wait_res == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
            // Stop event signaled.
            break;
        }
        if wait_res != WAIT_OBJECT_0 && wait_res != WAIT_TIMEOUT {
            return Err(ClipError::Audio(format!(
                "WaitForMultipleObjects returned unexpected status {:?}",
                wait_res
            )));
        }

        // Drain all queued WASAPI packets.
        loop {
            if stop_flag.load(Ordering::Acquire) {
                break;
            }

            // SAFETY: Querying available packet frame count from active `IAudioCaptureClient`.
            let packet_frames = unsafe { session.capture_client.GetNextPacketSize() }
                .map_err(|e| ClipError::Audio(format!("GetNextPacketSize failed: {e}")))?;
            if packet_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;

            // SAFETY: Locking next WASAPI capture buffer; always paired with `ReleaseBuffer` below.
            unsafe {
                session.capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut flags,
                    None,
                    None,
                )
            }
            .map_err(|e| ClipError::Audio(format!("IAudioCaptureClient::GetBuffer failed: {e}")))?;

            decoded_f32.clear();
            let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
            let frame_count = num_frames as usize;

            if frame_count > 0 {
                if silent || data_ptr.is_null() {
                    decoded_f32.resize(frame_count * usize::from(fmt.channels), 0.0);
                } else {
                    let byte_len = frame_count.saturating_mul(usize::from(fmt.block_align));
                    // SAFETY: `data_ptr` is valid for `num_frames * nBlockAlign` bytes until `ReleaseBuffer`.
                    let raw_bytes = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                    match fmt.encoding {
                        WaveSampleEncoding::Float32 => {
                            f32_le_bytes_to_f32(raw_bytes, &mut decoded_f32);
                        }
                        WaveSampleEncoding::Int16 => {
                            i16_le_bytes_to_f32(raw_bytes, &mut decoded_f32);
                        }
                        WaveSampleEncoding::Int24 => {
                            i24_le_bytes_to_f32(raw_bytes, &mut decoded_f32);
                        }
                        WaveSampleEncoding::Int32 => {
                            i32_le_bytes_to_f32(raw_bytes, &mut decoded_f32);
                        }
                    }
                }
            }

            // SAFETY: Release WASAPI buffer immediately after copying samples out.
            unsafe { session.capture_client.ReleaseBuffer(num_frames) }.map_err(|e| {
                ClipError::Audio(format!("IAudioCaptureClient::ReleaseBuffer failed: {e}"))
            })?;

            if decoded_f32.is_empty() {
                continue;
            }

            // 1. Adapt channels (`fmt.channels -> target_channels`).
            let channel_adapted = if fmt.channels != target_channels {
                adapt_channels(&decoded_f32, fmt.channels, target_channels)?
            } else {
                decoded_f32.clone()
            };

            // 2. Apply optional RNNoise (with built-in resampling) or plain linear resampling.
            let mut final_samples = if let Some(denoiser) = rnnoise.as_mut() {
                if settings.muted {
                    // Fast path when muted: skip RNN compute and emit zeroed target-rate frames.
                    let out_frames = if fmt.sample_rate == target_rate {
                        frame_count
                    } else {
                        ((u64::from(num_frames) * u64::from(target_rate))
                            / u64::from(fmt.sample_rate)) as usize
                    };
                    vec![0.0_f32; out_frames.max(1) * usize::from(target_channels)]
                } else {
                    denoiser.process(&channel_adapted)
                }
            } else if let Some(rs) = resampler.as_mut() {
                resampled_f32.clear();
                rs.process(&channel_adapted, &mut resampled_f32);
                resampled_f32.clone()
            } else {
                channel_adapted
            };

            if final_samples.is_empty() {
                continue;
            }

            // 3. Apply track mute, decibel gain, and soft clipping.
            apply_track_gain(&mut final_samples, settings);

            let out_frame_count = final_samples.len() / usize::from(target_channels);
            if out_frame_count == 0 {
                continue;
            }

            let pts_us = pts_tracker.next_pts_us(out_frame_count);
            let frame = AudioPcmFrame {
                track_id,
                kind,
                pts_us,
                sample_rate: target_rate,
                channels: target_channels,
                samples: final_samples,
            };

            if !send_drop_oldest(tx, drop_rx, frame) {
                return Ok(());
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_chat_process_poll_backoff_backs_off_and_resets() {
        let mut backoff = ProcessPollBackoff::new();
        assert_eq!(backoff.next_wait_ms(), 500);
        assert_eq!(backoff.next_wait_ms(), 1_000);
        assert_eq!(backoff.next_wait_ms(), 2_000);
        assert_eq!(backoff.next_wait_ms(), 4_000);
        assert_eq!(backoff.next_wait_ms(), 5_000);
        assert_eq!(backoff.next_wait_ms(), 5_000, "cap must stay bounded");

        backoff.reset();
        assert_eq!(
            backoff.next_wait_ms(),
            PROCESS_WAIT_POLL_MS,
            "attaching a process must restore responsive polling"
        );
    }
}
