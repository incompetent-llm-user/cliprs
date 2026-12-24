# Bundled Third-Party Codec Plan (HEVC / AV1 encode & decode)

Status: decision-ready plan. Phase 0 diagnostics and Phase 2 automatic
Windows FFmpeg fallback are implemented in this branch; Phase 3 (shipping the
sidecar) is the recommended next step. No binaries are added to the repository.

## Problem statement

cliprs relies on **system-provided** media components:

| Function | Windows | macOS / Linux |
| --- | --- | --- |
| H.264 / HEVC / AV1 **encode** | Media Foundation hardware/software MFTs (`crates/encoder`) | external `ffmpeg` binary (VideoToolbox / libx264), pure-Rust H.264 fallback |
| MP4 (H.264/HEVC) **decode** for editor playback, thumbnails, compression | Media Foundation `IMFSourceReader` (`crates/editor`) | external `ffmpeg` binary |
| WebM (AV1) **decode** | external `ffmpeg` binary | external `ffmpeg` binary |
| MP4 (AV1) decode | not produced by cliprs | n/a |

Consequences reported by users:

1. **Decode:** HEVC clips are unplayable (in cliprs and other Windows apps) on
   machines without the *HEVC Video Extensions* package. AV1 needs a recent
   Windows 11 or the *AV1 Video Extension*. Until this change set the failure
   surfaced only as a generic decode error.
2. **Encode:** selecting HEVC/AV1 on a system without a matching hardware MFT
   silently falls back to a software MFT (or fails). `VideoEncoder::fallback_notice()`
   now labels this in the UI.
3. **Portability:** clips shared with other users may be unplayable on their
   machines for the same reason.

The user request is explicit: **do not rely on system components unless cliprs
installs a codec alongside the app.** That makes a bundled decoder a product
requirement, not only a portability nicety.

## Goals

- Guarantee that any clip cliprs records can be decoded **by cliprs itself** on
  every supported machine, regardless of installed system codec packs.
- Keep Media Foundation hardware encoders as the preferred encode path.
- Make missing-decoder failures actionable in the UI, logs, and `cliprs info`.

## Non-goals

- Replacing NVENC/AMF/QuickSync hardware encode.
- Shipping GPU vendor SDKs (NVENC/AMF/QSV) — redistribution constraints.
- Bundling `ffprobe`; it is used only by tests, not at runtime.
- A full media-player stack; cliprs only needs H.264/HEVC/AV1 video decode and
  AAC/Opus audio decode.

## Recommendation (decision)

**Ship a per-platform FFmpeg sidecar executable, not in-process FFmpeg
libraries, as the first bundled decoder.**

- Keep the existing Media Foundation path for Windows MP4 playback and hardware
  encode; it stays the preferred backend.
- Use the sidecar as the guaranteed fallback for HEVC/AV1 (and as the existing
  AV1/WebM backend), including thumbnails, scrub preview, and compression input.
- Keep `CLIPRS_FFMPEG` and PATH discovery for development/power users; bundled
  sidecar lookup must win over PATH so the app is reproducible.
- Defer shared-library/`ffmpeg-next` integration until a sidecar is proven
  insufficient (latency, process management, antivirus friction, or licensing).

Why sidecar first:

- No new Rust FFI, no build-time native dependency, no ABI coupling to a
  specific FFmpeg major version.
- The discovery/plumbing already exists in `crates/common/src/ffmpeg.rs`; every
  decode path already understands "external ffmpeg".
- LGPL compliance is simplest: the sidecar is a separate program. Ship its
  license and source offer; no relinking obligation for cliprs itself.
- A crash or hang in FFmpeg cannot take down the recorder/editor process.
- Easy rollback: remove/rename the sidecar and cliprs behaves exactly as today.

Tradeoffs accepted: ~25-50 MB compressed installer growth, child-process IPC,
AV false-positive risk, and a second binary to sign/update.

### Decisions needed before Phase 3

1. Approve the installer/download-size increase (target: decode-focused LGPL
   build; measure the pinned artifact first).
2. Approve LGPL FFmpeg plus the macOS compression switch to
   `h264_videotoolbox`; alternatively approve a GPL sidecar with full
   source/notice compliance.
3. Decide whether the standalone Windows EXE remains a supported artifact or
   becomes ZIP-installer-only (or a sidecar downloader).
4. Obtain legal sign-off on HEVC patent exposure; AV1 can ship independently if
   HEVC is blocked.

## Options evaluated

| Option | Size / packaging | Licensing | Operational cost | Verdict |
| --- | --- | --- | --- | --- |
| **A. FFmpeg sidecar executable** (recommended) | Stock Windows x64 `ffmpeg.exe` ~80-140 MB on disk, ~30-60 MB in a compressed installer. A decode-focused build can be ~30-50 MB on disk. macOS arm64 similar; universal ~2x. | LGPL-2.1+ if built without GPL components; GPL if `--enable-gpl` / libx264 / libx265 are included. Patents are separate (see below). | Child process per stream; discovery/error handling already exists; sign + checksum. | **Adopt.** |
| B. Shared FFmpeg libs + `ffmpeg-next` | `avcodec`/`avformat`/`avutil`/`swscale`/`swresample` ~30-70 MB installed, plus per-platform build/vcpkg tables. | LGPL dynamic linking requires replaceable DLLs/dylibs; static linking requires relinkable objects. GPL if same GPL components are enabled. | In-process decode, but build matrix, panic/UB surface, and upgrade coupling. | Defer to Phase 4. |
| C. `dav1d` (AV1 only) + per-codec HEVC lib | dav1d is small and BSD-2-Clause, but HEVC remains fragmented (`libhevc`/`vvdec` etc.). | Permissive for dav1d; HEVC decoder patent exposure remains. | One library per codec; still need an HEVC answer. | Useful for AV1-only Phase 4 variant; does not solve HEVC. |
| D. Pure-Rust decoders | Small, no FFI. | Permissive/H.264 patent caveats. | Not mature enough for real-time 1080p60 playback today. | Revisit in 12-18 months. |

## Licensing and patent caveats

This is engineering guidance, not legal advice; get counsel before a commercial
release.

- **FFmpeg license:** the default build is LGPL-2.1-or-later. Enabling
  `--enable-gpl` (or linking `libx264`/`libx265`) makes the binary GPL. cliprs
  itself is MIT/Apache-2.0 and can remain so alongside a separate GPL sidecar,
  but shipping GPL binaries triggers GPL source/notice obligations. Prefer an
  **LGPL build** for the bundled decoder.
- **Sidecar compliance:** ship FFmpeg's `COPYING.LGPLv2.1` (and `LICENSE`),
  the exact `ffmpeg -version` configure line, and a source-code URL or written
  offer for the corresponding FFmpeg source. State that FFmpeg is a separate
  program and that users may replace it. Do not imply FFmpeg is part of cliprs
  or endorsed by the FFmpeg project.
- **Shared-library compliance (Phase 4):** dynamic linking requires that users
  can replace the LGPL libraries; static linking requires relinkable object
  files. Static, fully self-contained binaries are the highest-risk option.
- **Codec patents are separate from copyright licenses.** FFmpeg's LGPL/GPL
  grant says nothing about H.264/HEVC patent pools. AV1 is royalty-free under
  the AOMedia patent policy; HEVC (Access Advance / MPEG LA/Via LA pools) and,
  to a lesser extent, H.264 still have patent-licensing exposure for
  distributors and encoders. Bundling a decoder shifts that exposure to cliprs'
  distributor. Practical options: ship AV1 first, rely on OS HEVC for
  commercial builds, or budget a HEVC patent license. Document the decision.
- **Trademark/attribution:** keep FFmpeg's license files next to the binary,
  expose its version in diagnostics, and do not rename it in a way that implies
  endorsement.

### `libx264` caveat for macOS compression

`crates/editor/src/compress.rs::transcode_ffmpeg_two_pass` hardcodes
`-c:v libx264`, which requires a GPL FFmpeg build. If cliprs bundles one LGPL
FFmpeg for decode, macOS compression must either:

1. switch to `h264_videotoolbox` (LGPL-compatible, hardware, already used by
   `crates/encoder/src/ffmpeg_pipe.rs`), or
2. keep using a user-installed/separately licensed GPL FFmpeg for compression,
   or
3. ship a GPL sidecar with full source/notice compliance.

Recommendation: make (1) the bundled-build path and keep the current external
FFmpeg path as an override. This should be its own small change before Phase 3.

## Approximate size budget

Measure the actual pinned build in CI before committing to installer limits.

| Artifact | On disk (approx.) | Compressed (approx.) |
| --- | --- | --- |
| Windows x64 stock FFmpeg (shared build + DLLs) | 100-160 MB | 35-65 MB |
| Windows x64 static `ffmpeg.exe` (stock) | 80-140 MB | 30-60 MB |
| Decode-focused Windows build (no encoders/muxers/filters) | 30-50 MB | 12-25 MB |
| macOS arm64 thin | 60-110 MB | 25-50 MB |
| macOS universal (arm64 + x86_64) | 120-220 MB | 50-100 MB |
| `ffprobe` | +60-100 MB | +25-45 MB (do not ship) |

For comparison, the current Windows release is a single ~10-20 MB `cliprs.exe`
plus assets. A bundled decoder would be the largest release artifact; consider
a decode-only build to keep the download reasonable.

## Distribution, signing, and update implications

### Windows

- Current release (`.github/workflows/release.yml`) publishes a **standalone
  EXE**, a portable ZIP staged with only `cliprs.exe`, and a one-liner
  PowerShell installer that downloads the standalone EXE.
- A sidecar cannot ride inside the standalone EXE. Choose one:
  - make the ZIP the primary artifact and have the installer download/extract
    the ZIP (recommended); or
  - keep a "lite" standalone EXE that downloads `ffmpeg.exe` on first use with a
    pinned SHA-256; or
  - install the app and sidecar into `%LOCALAPPDATA%\Programs\cliprs` and keep
    both updated together.
- Stage `ffmpeg.exe` next to `cliprs.exe` in the ZIP. Update
  `Install-Cliprs.ps1` to copy the whole staging directory, not just the EXE.
- Verify the pinned SHA-256 in CI and at install time. Do not load DLLs from
  the current working directory; the sidecar path is explicit.
- Code signing: Windows builds are currently unsigned, so SmartScreen already
  warns. An unsigned `ffmpeg.exe` may increase antivirus false positives. When a
  certificate is available, Authenticode-sign both binaries with timestamping.
  Until then, publish checksums and the FFmpeg build provenance.
- No auto-updater exists today. Treat FFmpeg like any other shipped dependency:
  pin a version per cliprs release, rebuild/replace on FFmpeg security releases,
  and keep the previous sidecar until the new app version is installed.

### macOS

- `scripts/bundle-macos.sh` assembles `Cliprs.app` and copies only the cliprs
  binary into `Contents/MacOS`. `find_ffmpeg()` already searches that directory,
  so bundling is a packaging change, not a lookup change.
- Nested Mach-O binaries must be signed before the outer app; `codesign --deep`
  is not a substitute for signing each nested binary. Add `ffmpeg` to
  `Contents/MacOS/`, sign it with the hardened runtime and timestamp, then sign
  the app. For notarization, the sidecar must also be notarized/stapled as part
  of the bundle.
- Build a universal (arm64 + x86_64) FFmpeg if the app remains universal, or
  ship per-architecture builds that match the app target.
- Include the LGPL license in `Contents/Resources/` and keep the source offer
  in the app/release notes.
- Current builds are ad-hoc signed and not notarized; bundling an unsigned
  nested binary would make Gatekeeper failures more likely, so signing must be
  part of the same release change.

### Unix/Linux (not currently released)

- `PATH`/Homebrew discovery already works. If Linux packaging is added later,
  declare FFmpeg as a package dependency or ship a sidecar in the same
  directory; do not silently download at runtime.

## H.265/HEVC and AV1 fallback matrix

| Path | Today | Target |
| --- | --- | --- |
| Windows MP4 HEVC decode | MF decoder if the HEVC extension exists; otherwise generic error | MF first; if no MF decoder, use bundled FFmpeg sidecar |
| Windows MP4 H.264 decode | MF decoder | unchanged (MF first; sidecar only if MF fails) |
| WebM AV1 decode (all platforms) | external FFmpeg | bundled FFmpeg sidecar preferred, then env/PATH |
| macOS MP4 HEVC/AV1 decode | external FFmpeg | bundled FFmpeg sidecar |
| Windows HEVC/AV1 encode | hardware MFT, else software MFT with warning | unchanged; optional Phase 5 software FFmpeg encode |
| macOS HEVC encode | VideoToolbox via FFmpeg | unchanged |
| macOS H.264 encode | VideoToolbox preferred, libx264 fallback | keep VideoToolbox; avoid requiring GPL libx264 in the bundled build |
| Compression transcode input | MF on Windows; external FFmpeg on macOS | same selection helper as playback, with sidecar fallback |
| Compression output | MF H.264 on Windows; libx264 on macOS | Windows unchanged; macOS switch to `h264_videotoolbox` for LGPL build |

Decode should be **capability-driven, not container-hardcoded** in Phase 2:
pick Media Foundation when it can decode the codec, otherwise the sidecar.
The UI/error path must say which backend was chosen.

## Exact integration points in this repository

Discovery and reporting:

- `crates/common/src/ffmpeg.rs`
  - `find_ffmpeg()` / `find_ffprobe()` — existing search order.
  - `locate_ffmpeg()` — new: returns `FfmpegBinary { path, source }` where
    source distinguishes env override, bundled sibling, PATH, and well-known
    Unix locations.
  - `BinarySource::is_bundled()` — used by capability reporting.
- `crates/editor/src/codec_support.rs`
  - `media_decode_report()` — new: preflights H.264/HEVC (MP4) and AV1 (WebM)
    against the backend playback would use.
  - `MediaDecodeReport::summary_lines()` — `cliprs info` and startup logging.
  - `playback_support_for()` — per-clip report used by the player banner.
  - `explain_decode_error()` / `explain_decode_error_with_probe()` — annotates
    failed decodes with codec remediation when preflight says no decoder exists.
  - `is_missing_decoder_error()` / `should_fallback_to_ffmpeg()` /
    `ffmpeg_fallback_failure()` — Phase 2 MF-to-FFmpeg retry decision and
    combined error reporting.
- `crates/app/src/cli.rs::run_info` — prints the "Media Decode Backends"
  section.
- `crates/app/src/ui/mod.rs::run_gui` — `log_media_decode_backends()` logs the
  report once at GUI startup.

Decode paths:

- `crates/editor/src/playback.rs::ContinuousVideoDecoder::open`
  - Windows WebM -> `ffmpeg_impl::FfmpegVideoDecoder`.
  - Windows MP4 -> `windows_impl::WindowsVideoDecoder` (MF) first; missing
    decoder (`0xC00D5212` / `0xC00D36B4`) or preflight-unsupported codecs retry
    through `open_ffmpeg_fallback`.
  - `next_frame` switches to FFmpeg on a codec-related MF decode failure or an
    empty first frame when preflight says no decoder exists.
  - `decode_clip_audio_tracks` retries an MF audio failure through the existing
    FFmpeg audio decoder.
- `crates/editor/src/thumbnail.rs::extract_preview_frame_rgba`
  - Windows WebM -> `extract_preview_ffmpeg`.
  - Windows MP4 -> `extract_preview_windows_mf_with_fallback`; MF failures
    retry through `extract_preview_ffmpeg`.
- `crates/editor/src/compress.rs`
  - Windows MF transcode path (`compress_*` MF source reader/sink writer); this
    is still MF-only and is the remaining Phase 2 touchpoint.
  - `transcode_ffmpeg_two_pass` on non-Windows (libx264).
- `crates/editor/src/demux.rs` / `webm_probe.rs` — pure-Rust probing; no
  decoder dependency.

Encode paths:

- `crates/encoder/src/windows/mf_encoder.rs` — hardware/software MFT selection,
  `fallback_notice()`.
- `crates/encoder/src/windows/enumerate.rs` — MFT enumeration/vendor gating.
- `crates/encoder/src/windows/gpu.rs` — DXGI vendor presence gating.
- `crates/encoder/src/ffmpeg_pipe.rs` — macOS VideoToolbox / libx264 / libx265
  pipe encoder.
- `crates/encoder/src/linux_ffmpeg_next.rs` — optional Linux `ffmpeg-next`
  feature; a reference for a future in-process backend.

Packaging/release:

- `.github/workflows/release.yml` — Windows staging (`Copy-Item $exePath`),
  ZIP, standalone EXE, PowerShell installer/checksum generation.
- `scripts/bundle-macos.sh` — `Contents/MacOS` assembly (`cp "${BINARY_PATH}"`)
  and `codesign`.
- `dist-workspace.toml` — cargo-dist targets/installers; standalone archives
  need an extra `ffmpeg` asset if cargo-dist is used for the real release.
- `README.md` — document the optional/bundled decoder and where to put a
  user-supplied `ffmpeg` if they prefer their own build.

## Phased execution plan

### Phase 0 — Discovery, preflight, diagnostics, clear errors (this change)

Implemented:

- `locate_ffmpeg()` and source classification.
- `media_decode_report()` with per-codec capability and summary lines.
- Startup logging and `cliprs info` output.
- Actionable decode errors when the selected backend cannot decode the codec.
- Unit tests for discovery precedence, report formatting, and error rewriting.

Acceptance:

- `cargo check -p cliprs`, `cargo test -p cliprs-common`,
  `cargo test -p cliprs-editor codec_support`.
- `cliprs info` prints ffmpeg source and per-codec support.
- `cliprs.log` contains the preflight and a warning for each unavailable codec.
- No behavior change when MF successfully decodes; no bundled binary added.

Effort: done. No new dependencies.

### Phase 1 — In-app warnings and encoder gating (already present)

- `codec_support::playback_support_for` drives the persistent player warning
  banner.
- `fallback_notice()` warns when a hardware-preferring encode lands on a
  software MFT.
- `GpuVendorPresence` gating hides encoders whose GPU is absent.

### Phase 2 — Automatic FFmpeg fallback (implemented on Windows)

Implemented:

- `codec_support::is_missing_decoder_error` recognizes
  `MF_E_TOPO_CODEC_NOT_FOUND` (`0xC00D5212`) and `MF_E_INVALIDMEDIATYPE`
  (`0xC00D36B4`) in structured `ClipError::Windows` values and string-wrapped
  MF errors.
- `codec_support::should_fallback_to_ffmpeg` retries when a missing-decoder
  HRESULT is present, or when Phase 0 preflight says the selected backend cannot
  decode the codec, and `locate_ffmpeg()` finds an env/sidecar/PATH FFmpeg.
- `ContinuousVideoDecoder::open` keeps Media Foundation first on Windows MP4,
  then opens the existing `ffmpeg_impl::FfmpegVideoDecoder` on failure. A
  `next_frame` failure (or an empty first-frame result) with the same conditions
  also switches to FFmpeg instead of showing a blank preview.
- `thumbnail::extract_preview_frame_rgba` retries MF thumbnail/scrub failures
  through `extract_preview_ffmpeg`.
- `playback::decode_clip_audio_tracks` retries an MF audio failure through the
  existing FFmpeg audio decoder, preserving leading audio delays.
- Both backends log at info level to target `cliprs::media` with
  `backend="mf"` / `backend="ffmpeg-sidecar"`, the FFmpeg path, and
  `ffmpeg_source` (bundled sidecar, env override, PATH, or well-known location).
- Missing FFmpeg still returns the Phase 0 actionable error; a FFmpeg fallback
  failure reports both the MF failure and the FFmpeg path/source failure.

Remaining touchpoint:

- Windows **compression input decode** (`crates/editor/src/compress.rs` MF
  source reader) is a separate MF transcode pipeline, not the shared
  `ContinuousVideoDecoder`/thumbnail abstraction. It is not wired to FFmpeg in
  Phase 2. Options for a later change: decode with FFmpeg to raw frames and feed
  the MF H.264 sink, or route Windows compression through FFmpeg. Report this as
  a known limitation until then.

Policy: never download FFmpeg at runtime without explicit user consent; the
fallback only uses an env override, a sidecar installed next to the executable,
or an existing `PATH`/well-known installation.

Acceptance:

- Unit tests cover missing-decoder HRESULT detection, preflight-unsupported
  fallback, no-FFmpeg behavior, and combined fallback-failure messages.
- Env-gated HEVC integration test (`CLIPRS_HEVC_SAMPLE`) validates first-frame
  playback, thumbnail extraction, and audio decode; it skips when no sample is
  provided.
- Missing-sidecar case still returns the Phase 0 actionable error.
- No regression in MF playback performance when MF is available.
- Compression input remains MF-only on Windows (known limitation above).

Status: implemented on Windows. Risk: low-medium (new decode selection, but the
existing FFmpeg CLI decoder is already used for WebM and non-Windows MP4).

### Phase 3 — Ship the sidecar (recommended for the next release)

- Pick a pinned FFmpeg build (prefer a decode-focused LGPL build; no GPL
  components). Verify `ffmpeg -version`, SHA-256, and HEVC/AV1 decode.
- Add the binary + `COPYING.LGPLv2.1` + source offer to the Windows ZIP/installer
  and macOS `.app`/`.dmg`.
- Update Windows installer to copy the whole directory; decide the standalone
  EXE story (drop it, or make it download the sidecar with a pinned hash).
- Sign and timestamp both binaries on Windows; sign nested FFmpeg before the
  app on macOS; update notarization if/when enabled.
- Make macOS compression use `h264_videotoolbox` (see `libx264` caveat).
- Add a CI smoke test on a clean Windows VM without HEVC extensions:
  record/import an HEVC clip, play it, scrub, export; confirm `cliprs info`
  reports the bundled sidecar.

Acceptance:

- Fresh Windows 10/11 VM with no HEVC/AV1 extensions plays HEVC/AV1 clips
  recorded by cliprs.
- App still plays H.264 via MF when the sidecar is removed.
- License files and source offer present in every artifact; checksums published.
- Installer size and download time measured and approved.

Effort: ~3-5 days plus legal review. Risk: medium (packaging/signing, download
size, antivirus reputation).

### Phase 4 — In-process bundled decoder (only if sidecar is insufficient)

- Evaluate `ffmpeg-next` with LGPL shared libraries, or dav1d for AV1 plus an
  LGPL HEVC decoder.
- Make it an optional cargo feature (`bundled-codecs`) so normal builds stay
  small and the build matrix stays manageable.
- Use the Phase 2 selection helper to add a third `VideoDecoderInner` variant.
- Publish the LGPL relinking analysis and license notices before merging.

Acceptance: no child processes; decoder version pinned; all Phase 0-3 tests
still pass; binary-size budget approved.

### Phase 5 — Bundled software encoder (optional, demand-driven)

- Only if users need HEVC/AV1 encode without hardware: add x265/SVT-AV1 via the
  sidecar (or FFmpeg's `libsvtav1`) behind an explicit "software encode"
  setting.
- x265 is GPL; SVT-AV1 is BSD but CPU-heavy. Keep the Phase 1 warning; never
  silently choose software encode for a hardware-preferring profile.

## Risks and open questions

- **Installer size/reputation:** a 30-60 MB increase and an unsigned FFmpeg may
  hurt download conversion and trigger antivirus heuristics. Signing and a
  decode-only build mitigate this.
- **Patent licensing:** HEVC is the main unresolved business risk. AV1 can ship
  first if HEVC legal review blocks release.
- **Process lifecycle:** long-running FFmpeg decode processes must be killed on
  app exit/clip switch (already handled by the persistent decoder's `Drop`).
- **Path/security:** do not search the current working directory implicitly;
  prefer the app directory, then env override, then PATH. Validate executable
  presence/size before spawning.
- **Antivirus false positives:** report hashes/provenance and consider code
  signing; provide a `CLIPRS_FFMPEG` override for support.
- **macOS signing/notarization:** nested binaries must be signed before the app;
  current ad-hoc signing is not a release-grade substitute.
- **Distribution channel:** the standalone Windows EXE cannot carry a sidecar;
  decide whether to drop it or make it a downloader. This is a product decision,
  not a code blocker.
- **Testing:** HEVC/AV1 fixtures are large and may not be generatable in every
  CI environment; gate those tests on FFmpeg availability and keep a small
  committed sample only if the repo size budget allows.

## Decision record

- **Phase 0:** implemented discovery source reporting, capability preflight in
  logs and `cliprs info`, and actionable decode errors. No binary added; MF
  pipeline untouched on success.
- **Phase 2 (Windows):** implemented automatic FFmpeg fallback for continuous
  playback, thumbnails/scrub previews, and audio; compression input remains a
  separate MF-only touchpoint. Actual installation of the sidecar is Phase 3.
- **Next:** Phase 3 sidecar packaging, signing, and license/source notices. This
  directly satisfies "install the codec alongside the app" instead of relying
  on Windows codec packs.
- **Deferred:** in-process FFmpeg/dav1d (Phase 4) and bundled software encode
  (Phase 5). Revisit if sidecar process overhead, antivirus friction, or
  licensing constraints make the sidecar unacceptable.
