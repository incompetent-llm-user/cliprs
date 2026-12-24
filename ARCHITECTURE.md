# cliprs Architecture

`cliprs` is an open-source, native Rust game clipping and instant-replay application (MIT OR Apache-2.0 dual-licensed). It is designed as a lightweight, zero-login, zero-telemetry alternative to Medal.tv and Outplayed with Windows 10/11 (`x86_64-pc-windows-msvc`) as the primary target and clean backend abstractions for macOS (ScreenCaptureKit / local E2E verification) and Linux (PipeWire / VAAPI).

## Design Constraints & Performance Budget

| Metric | Target | Enforcement Mechanism |
| --- | --- | --- |
| Idle / Buffering RAM | **< 80 MB** (default 30–60s @ 1080p60 8–12 Mbps) | Encoded packets stored in-memory as compact `bytes::Bytes` slices; zero uncompressed YUV/BGRA frames retained in ring buffer. Configurable `max_memory_mb` hard cap. |
| CPU Overhead (Windows) | **< 2%** on modern desktop CPUs | Zero-copy GPU pipeline: WGC `ID3D11Texture2D` -> DXGI `IMFDXGIDeviceManager` -> Media Foundation Hardware MFT (NVENC / AMF / QuickSync). No CPU pixel readback during normal operation. |
| Disk I/O While Buffering | **0 bytes/sec** | Strictly in-memory GOP-aligned ring buffer. Disk is touched **only** when the user saves a clip (or explicitly updates config). |
| Runtime Dependencies | **Zero external DLLs** on Windows | Uses official `windows` crate (WGC, D3D11, DXGI, Media Foundation, WASAPI), pure-Rust ISO BMFF MP4 muxing/demuxing, pure-Rust `nnnoiseless` (RNNoise), and native `eframe`/`egui` + `tray-icon` + `global-hotkey`. |
| Privacy & Distribution | **Zero accounts / zero telemetry** | Local-only storage (`%USERPROFILE%\Videos\cliprs`), TOML config, no WebView/Electron, no outbound network calls. |

### Memory Budget Breakdown (Default Profile: 1080p60, 10 Mbps H.264, 30s–60s Replay)

- **Encoded video stream**:
  - 30s @ 10 Mbps ≈ 37.5 MB; 60s @ 8 Mbps ≈ 60.0 MB (user-configurable duration/bitrate).
  - Pre-allocated GOP index (`VecDeque<GopChunk>`) adds < 256 KB overhead.
- **Encoded multi-track audio** (up to 3 AAC-LC tracks @ 192 kbps each):
  - 30s × 3 tracks ≈ 2.1 MB; 60s × 3 tracks ≈ 4.3 MB.
- **Native Rust runtime + capture/encoder threads + tray icon** (UI window closed/minimized to tray):
  - ~12–18 MB RSS (D3D11 frame pool holds at most 2–3 GPU-resident swap textures; `eframe` window is only materialized on demand or kept parked).
- **Total idle/buffering RSS** (30s @ 10 Mbps or 60s @ 8 Mbps): **~52–78 MB**, staying comfortably under the 80 MB ceiling while writing **0 B/s** to disk.

## End-to-End Media Pipeline

```text
+---------------------------------------------------------------------------+
|                         CAPTURE & AUDIO THREADS                           |
+------------------------------------+--------------------------------------+
| Video (cliprs-capture)             | Audio (cliprs-audio)                 |
|  Windows: WGC Direct3D11Capture    |  Track 1: WASAPI Loopback / Process  |
|           FramePool ->             |           Loopback (Game/System)     |
|           ID3D11Texture2D (GPU)    |  Track 2: WASAPI Capture (Mic)       |
|  Cross-platform / Test:            |           -> nnnoiseless (RNNoise)   |
|           CpuBgra test generator   |  Track 3: WASAPI Process Loopback    |
|                                    |           (Voice Chat / Discord)     |
+------------------+-----------------+------------------+-------------------+
                   | CapturedFrame                      | AudioPcmFrame (f32)
                   | (D3D11TextureHandle / CpuBgra)     |
                   v                                    v
+------------------------------------+--------------------------------------+
| Video Encoder (cliprs-encoder)     | Audio Encoder (cliprs-audio / enc)   |
|  Windows: Media Foundation         |  Windows: MF AAC-LC Hardware/OS MFT  |
|           IMFTransform Hardware    |  Cross-platform / Test:              |
|           MFT (NVENC / AMF / QSV)  |           ADTS/AAC or PCM framing    |
|           bound to shared          |                                      |
|           IMFDXGIDeviceManager     |                                      |
|           (H.264 / HEVC, 2s GOP)   |                                      |
|  Fallback/Test: Annex-B / ffmpeg   |                                      |
+------------------+-----------------+------------------+-------------------+
                   | EncodedVideoPacket                 | EncodedAudioPacket
                   +-----------------+------------------+
                                     | crossbeam-channel (bounded)
                                     v
+---------------------------------------------------------------------------+
|              GOP-ALIGNED IN-MEMORY RING BUFFER (cliprs-buffer)            |
|  - Groups video packets into complete GOPs starting on IDR keyframes      |
|  - Synchronizes audio packets by monotonic microsecond PTS                |
|  - Evicts oldest whole GOP when duration or max_memory_mb ceiling is hit  |
|  - ZERO disk writes during continuous capture                             |
+------------------------------------+--------------------------------------+
                                     | On Save-Clip Hotkey (snapshot Arc/Bytes,
                                     | O(N) refcount clone — non-blocking!)
                                     v
+---------------------------------------------------------------------------+
|            ASYNC PURE-RUST ISO BMFF MP4 MUXER (cliprs-buffer)             |
|  - Runs on background I/O worker thread so capture never stalls           |
|  - Writes ftyp + moov (fast-start) or mdat + moov with:                   |
|      * Track 1: avc1 (H.264) or hvc1 (HEVC) video                         |
|      * Track 2..N: mp4a (AAC-LC) independent audio tracks                 |
|  - Emits ClipMetadata + optional thumbnail & save chime                   |
+------------------------------------+--------------------------------------+
                                     |
                                     v
+---------------------------------------------------------------------------+
|          NON-DESTRUCTIVE CLIP EDITOR & SHELL (cliprs-editor / app)        |
|  - Pure-Rust MP4 demuxer + keyframe-aligned lossless trim/remux           |
|  - Multi-track volume/mute metadata & export mixdown                      |
|  - System tray (`tray-icon`), global hotkeys (`global-hotkey`),           |
|    native UI library/settings/trimmer (`eframe` / `egui`)                 |
+---------------------------------------------------------------------------+
```

## Crate Dependency Graph

```text
                        +---------------+
                        | cliprs-common |  (types, config, errors, traits)
                        +-------+-------+
                                ^
        +-----------+-----------+-----------+-----------+
        |           |           |           |           |
+-------+-------+ +-+-----------+-+ +-------+-------+ +-+-----------+
|cliprs-capture | |cliprs-encoder | | cliprs-buffer | |cliprs-audio |
| (WGC/D3D11 +  | | (MF MFT H264/ | | (GOP ring buf | | (WASAPI +   |
|  game detect) | |  HEVC + test) | |  + MP4 muxer) | |  RNNoise)   |
+-------+-------+ +-------+-------+ +-------+-------+ +------+------+
        |                 |                 ^                |
        |                 |         +-------+-------+        |
        |                 |         | cliprs-editor |        |
        |                 |         | (MP4 demux,   |        |
        |                 |         |  trim, remux) |        |
        |                 |         +-------+-------+        |
        |                 |                 |                |
        +-----------------+--------+--------+----------------+
                                   |
                                   v
                            +------+------+
                            |   cliprs    |  (crates/app: CLI, pipeline
                            |  (binary)   |   orchestrator, tray, hotkeys,
                            +-------------+   egui library/editor/settings)
```

## Cross-Platform Strategy

1. **Windows 10/11 (`x86_64-pc-windows-msvc`)**: Full zero-copy native implementation using official `windows 0.101.0` bindings (WGC, D3D11, DXGI, Media Foundation hardware MFTs, WASAPI loopback + process loopback, Win32 clipboard, registry autostart, `PlaySoundW`).
2. **macOS / Linux**: All shared types, config, ring buffer, ISO BMFF MP4 muxer/demuxer, RNNoise denoiser, clip trimmer, CLI, and `egui` UI compile and run natively. A deterministic synthetic `TestPattern` capture backend + H.264/AAC test pipeline allows full end-to-end verification of playable multi-track MP4 files on macOS without Windows hardware, while leaving clean trait entry points for future ScreenCaptureKit and PipeWire/VAAPI backends.

## Verified Crate Versions

All versions verified against crates.io for Rust 1.100.0 (workspace MSRV 1.95) and cross-checked cleanly for both native `aarch64-apple-darwin` and `x86_64-pc-windows-msvc` with zero C build-script failures:

| Crate | Version | Role | Platform Scope |
| --- | --- | --- | --- |
| `windows` | `0.101.0` | WGC, D3D11, DXGI, Media Foundation, WASAPI, Shell, Registry | `cfg(windows)` |
| `windows-core` | `0.101.0` | COM/WinRT core types, `Error`, `#[implement]` proc-macros | `cfg(windows)` |
| `eframe` | `0.38.1` | Native desktop windowing & rendering host for `egui` | All |
| `egui` | `0.38.1` | Immediate-mode native GUI (library, trimmer, settings) | All |
| `egui_extras` | `0.38.1` | Image loaders and layout extras for `egui` | All |
| `tray-icon` | `0.28.0` | Native system tray icon and context menu | All |
| `global-hotkey` | `0.11.0` | System-wide hotkeys (save clip, toggle record, mute) | All |
| `nnnoiseless` | `0.5.2` | Pure-Rust RNNoise real-time microphone noise suppression | All |
| `serde` | `1.0.230` | Serialization for config and clip metadata | All |
| `serde_json` | `1.0.157` | Sidecar metadata and structured CLI output | All |
| `toml` | `1.2.3` | Human-editable TOML configuration persistence | All |
| `thiserror` | `2.0.21` | Typed error definitions (`ClipError`) | All |
| `tracing` | `0.1.45` | Structured diagnostics and performance spans | All |
| `tracing-subscriber` | `0.3.24` | Log formatting and `RUST_LOG` env filtering | All |
| `clap` | `4.6.10` | CLI flags and subcommands (`run`, `doctor`, `trim`, etc.) | All |
| `crossbeam-channel` | `0.5.17` | Lock-free bounded MPSC queues between media threads | All |
| `parking_lot` | `0.13.0` | Low-overhead mutexes/rwlocks for ring buffer snapshots | All |
| `directories` | `6.0.0` | Standard OS config and Videos folder discovery | All |
| `bytes` | `1.12.2` | Zero-copy ref-counted packet payloads (`Bytes`, `BytesMut`) | All |
| `image` | `0.25.10` | Pure-Rust PNG/JPEG/ICO handling (thumbnails & tray icon) | All |
| `chrono` | `0.4.46` | UTC clip timestamps and filenames | All |
| `rfd` | `0.18.0` | Native OS file/folder picker dialogs | All |
| `tempfile` | `3.27.0` | Temporary directories for unit/integration tests | Dev |

## GPU Device Loss Mitigation (egui-wgpu crash-on-idle)

### Symptom & root cause

The GUI occasionally crashed while idle (typically minimized to tray while
recording). `cliprs-crash.log` showed a panic in `egui-wgpu 0.38.1`
`Renderer::update_buffers` (`renderer.rs:1095`): *"Failed to create staging
buffer for index data"*, preceded ~119 ms earlier in `cliprs.log` by
`WARN egui_wgpu: Dropped frame with error: Validation`.

Root cause chain (verified against the vendored wgpu 30.0.2 / egui-wgpu 0.38.1
sources):

1. The wgpu GPU device is lost (driver reset/TDR, driver crash, or OOM — the
   D3D11 capture/encode pipeline shares the same physical GPU as the GUI).
2. `wgpu-core` marks the device invalid (`Device::lose()`); every subsequent
   staging-buffer allocation fails `check_is_valid()`.
3. `wgpu::Queue::write_buffer_with()` returns `None`.
4. egui-wgpu 0.38.1 **panics** on `None` instead of recovering.

This is upstream issue [emilk/egui#8450](https://github.com/emilk/egui/issues/8450),
fixed by [PR #8452](https://github.com/emilk/egui/pull/8452) ("Recover rendering
instead of panicking after wgpu failures"). The fix is merged on `main` but **not
yet contained in any released egui version** (0.38.1 is the latest release), so
upgrading was evaluated and rejected as not currently viable. When egui 0.39+
ships with the fix, upgrade `eframe`/`egui`/`egui_extras` together and the
workarounds below can be relaxed (keep the diagnostics — they are useful regardless).

### Mitigation strategy (layered)

Implemented in `crates/app/src/gpu_diagnostics.rs`, `crates/app/src/ui/mod.rs`,
`crates/app/src/logging.rs`, and the workspace `Cargo.toml`:

1. **GPU diagnostics & early warning** (`gpu_diagnostics::install`, called from
   `CliprsApp::new` via `eframe::CreationContext::wgpu_render_state`):
   - Installs a wgpu **uncaptured error handler** (`Device::on_uncaptured_error`)
     logging validation / OOM / internal errors with their full source chain to
     `cliprs.log` (previously only the opaque "Dropped frame" line existed).
     Note this also changes default behavior: wgpu's built-in default handler
     *panics* on uncaptured errors ("Handling wgpu errors as fatal by default"),
     so any uncaptured wgpu error — not just device loss — used to be a potential
     process kill; it is now logged and the frame is dropped, matching the
     recovery philosophy of upstream PR #8452.
   - Installs a **device-lost callback** (`Device::set_device_lost_callback`)
     logging the loss reason + driver message. `DeviceLostReason::Destroyed`
     (fires during *normal* teardown when the device is dropped) is logged at
     info level and does **not** trigger the mitigation; only `Unknown`
     (genuine loss) does.
   - Records all events in process-global state for the panic hook and dialogs.
2. **Clean shutdown on device loss** (`CliprsApp::handle_gpu_device_loss`, run
   from `eframe::App::logic`): when the device-lost flag is set, the app sets
   `force_quit` (so the `close_to_tray` interception cannot cancel it) and sends
   `ViewportCommand::Close`. `logic()` runs every frame *before* painting — and
   while the window is hidden/occluded eframe runs a logic-only pass with **no
   paint at all**, which is the common idle-to-tray scenario: the clean close
   wins the race and no panic ever occurs. When the window is visible, the
   current frame still paints after `logic()` returns; if the device is already
   dead, that paint panics — handled by layer 3.
3. **`catch_unwind` around the event loop** (`run_gui`): a panic inside
   eframe/egui-wgpu unwinds through winit (winit catches per-event panics and
   re-throws them via `resume_unwind` at the message-loop top), running
   `CliprsApp::drop` → `cleanup()` so the recording pipeline, tray, and hotkeys
   are torn down cleanly, then is caught in `run_gui`. GPU-loss panics produce a
   native dialog explaining the cause and that cliprs must be relaunched; other
   panics become a normal `Err` (native error dialog, exit code 1).
   - **Requires `panic = "unwind"`**: the release profile was changed from
     `panic = "abort"` to `panic = "unwind"` (the `dist` profile inherits it).
     With `abort`, `catch_unwind` is a no-op and the process dies instantly with
     no cleanup. Tradeoff: slightly larger binary and marginally slower code;
     accepted because clean teardown on *any* panic protects in-progress
     recordings, not just this one bug.
4. **Panic hook enrichment** (`logging::install_panic_hook`): before writing
   `cliprs-crash.log`, the hook snapshots the GPU diagnostic state and appends a
   "GPU diagnostics" section (device info, device-lost flag + detail, uncaptured
   error count, last error, and — when the panic matches the egui-wgpu
   staging-buffer signature — an assessment naming upstream issue #8450/#8452
   plus troubleshooting hints). A one-line `PANIC ...` correlation entry is also
   appended directly to `cliprs.log` via a separate file handle (deliberately not
   through the tracing subscriber's shared lock, to avoid deadlock risk inside a
   panic context).
5. **GPU memory-pressure hardening** (`run_gui`): `wgpu_options.surface.
   desired_maximum_frame_latency = Some(1)` caps the presentation engine at one
   queued frame instead of wgpu's default of two, modestly reducing the
   swapchain memory the GUI holds on the shared GPU. Note the GUI's footprint is
   small; the dominant GPU-memory consumer is the D3D11 capture/encode pipeline
   (`cliprs-capture`/`cliprs-encoder`), so driver resets remain possible and
   layers 1–6 are the primary defense.
6. **Prefer DX12 for the GUI on Windows** (`gpu_diagnostics::prefer_dx12_adapter`,
   called from `run_gui`): installs a `native_adapter_selector` that ranks the
   adapters wgpu already enumerated by device class first (so a software/WARP
   DX12 adapter never beats a real GPU) and then prefers DX12 within that class.
   The reported panic happened on Vulkan; upstream issue reports describe
   Vulkan device loss while DX12 is reliable on the same hardware, and
   `egui_wgpu`'s adapter log shows wgpu enumerating Vulkan first on Windows.
   This is a preference, not a hard lock: Vulkan/GL remain as fallbacks when
   DX12 is unavailable or cannot present to the window, and setting
   `WGPU_BACKEND` (e.g. `WGPU_BACKEND=vulkan`) or `WGPU_POWER_PREF` overrides
   the policy for debugging/power saving. If a future eframe/egui upgrade fixes
   the underlying panic, this layer can stay — it is independent of the crash
   handling.

### Native abort hardening (Windows Graphics Capture)

The `0xC0000409` native abort did not produce a crash-log entry because it is
not a Rust panic: on affected Windows 10 builds
`IGraphicsCaptureItemInterop::CreateForMonitor` / `CreateForWindow` throw a
C++/WinRT exception, and Rust cannot unwind a foreign exception across FFI.
`crates/capture/build.rs` therefore builds a tiny C++ exception boundary
(`crates/capture/src/windows/capture_item_interop.cpp`) on native Windows hosts;
it catches the exception and returns `ERROR_NOT_SUPPORTED`, so
`crates/capture/src/windows/wgc.rs` can map the failure to a contextual
`ClipError::Capture` (reported in the UI and `cliprs.log`) instead of killing the
process. Cross-compiling from a non-Windows host keeps the direct-interop path
with a build-script warning, preserving the cross-platform build.

Because native aborts can still happen elsewhere (driver fast-fail, forced
termination), `run_gui` also writes `cliprs.last-run` at startup and deletes it
on a clean exit. If the marker exists on the next launch, the previous process
died without running its shutdown path; cliprs logs a warning and shows a
startup recovery toast pointing at `cliprs.log` / `cliprs-crash.log` (forcing the
window visible once if the app is configured to start minimized). This is purely
local (no telemetry or network upload).

### What was deliberately not done

- **Upgrading egui/eframe**: no released version contains the upstream fix
  (evaluated; see above).
- **In-process GPU recovery**: impossible without patching egui-wgpu — once the
  device is lost, all buffers/textures/surfaces are invalid and neither eframe
  nor egui-wgpu 0.38.1 has a device-recreation path. Clean exit + relaunch is
  the only correct response.
- **Auto-relaunch on device loss**: considered and rejected for now (restart-loop
  risk if the driver is repeatedly crashing); the native dialog tells the user to
  relaunch.
- **Catching the panic and continuing with a zombie GUI**: rejected — the device
  is permanently dead, so every subsequent frame would panic again.
- **Hard-locking the Windows GUI to DX12**: rejected in favour of a preference —
  a machine without a usable DX12 adapter would otherwise fail to open the GUI.
  `prefer_dx12_adapter` keeps Vulkan/GL as fallbacks and honours `WGPU_BACKEND`
  / `WGPU_POWER_PREF`.
- **Vendoring/patching egui-wgpu 0.38.1**: rejected as disproportionate. The
  proper fix is upstream PR #8452, which is unreleased at the time of writing.
  **Recommendation:** when egui/eframe 0.39 (or a 0.38.x patch release containing
  #8452) is available, bump `eframe`, `egui`, and `egui_extras` together and
  re-verify the device-loss path; the diagnostics and `catch_unwind` layers can
  remain as defense in depth. This requires a dependency upgrade and is not part
  of this patch.
