# Bundled Third-Party Codec Plan (HEVC / AV1 encode & decode)

## Problem statement

cliprs currently relies on **system-provided** media components:

| Function | Windows | macOS / Linux |
| --- | --- | --- |
| H.264 / HEVC / AV1 **encode** | Media Foundation hardware/software MFTs (`crates/encoder`) | external `ffmpeg` binary, pure-Rust H.264 fallback |
| MP4 (H.264/HEVC) **decode** for editor playback, thumbnails, transcode | Media Foundation `IMFSourceReader` (`crates/editor`) | external `ffmpeg` binary |
| WebM (AV1) **decode** | external `ffmpeg` binary | external `ffmpeg` binary |

Consequences:

1. **Encode:** a user who selects HEVC/AV1 on a system without a matching hardware
   MFT silently falls back to a software MFT (or fails). See the new
   `VideoEncoder::fallback_notice()` warning surfaced in the UI.
2. **Decode:** clips recorded as HEVC cannot be played back (in cliprs or in other
   Windows apps) on machines without the *HEVC Video Extensions* package; AV1 needs a
   recent Windows 11 or the *AV1 Video Extension*. The failure historically surfaced
   only as a generic decode error. `crates/editor/src/codec_support.rs` now detects
   this up front and the player shows a warning banner.
3. **Portability:** clips shared to other users may be unplayable on their machines
   for the same reason.

## Goals

- Guarantee that any clip cliprs records can be decoded **by cliprs itself** on any
  supported machine, regardless of installed system codec packs.
- Optionally guarantee encode capability for HEVC/AV1 without vendor hardware.

## Non-goals

- Replacing hardware encoders (NVENC/AMF/QuickSync) — they remain the preferred path.
- Shipping GPU vendor SDKs (NVENC/AMF/QSV) — licensing and redistribution constraints.

## Options evaluated

### A. Bundle `ffmpeg` binaries (status quo on macOS/Linux, extend to Windows WebM)

- **Pros:** smallest change; `cliprs_common::ffmpeg::find_ffmpeg()` already searches
  next to the executable; ffmpeg decodes H.264/HEVC/AV1 in software everywhere.
- **Cons:** ~80-150 MB per platform binary; license compliance (LGPL/GPL build
  flags); still an external process (IPC overhead, path/antivirus issues).
- **Verdict:** already the de-facto fallback for WebM; reasonable short-term mitigation
  for MP4 playback too (route MP4 decode through ffmpeg when no MF decoder exists).

### B. `ffmpeg-next` (Rust bindings to libav* libraries)

- **Pros:** in-process decode/encode; no child process; the encoder crate already has
  an optional `ffmpeg-next` feature for Linux (`crates/encoder/src/linux_ffmpeg_next.rs`).
- **Cons:** requires vcpkg/prebuilt libav tables per platform; LGPL/GPL licensing
  depends on build configuration; large binary size; unsafe FFI surface.
- **Verdict:** viable for an in-process bundled decoder, but the build/packaging
  complexity is significant.

### C. `dav1d` (AV1 decode only) + `libhevc`/`vvdec` style single-codec libraries

- **Pros:** small, focused, permissive licenses (dav1d is BSD-2-Clause); dav1d is the
  reference-grade AV1 decoder used by browsers.
- **Cons:** covers decode only, one library per codec; HEVC options are fragmented
  (no single dominant permissive HEVC decoder crate).
- **Verdict:** attractive for AV1 WebM playback specifically; does not solve HEVC.

### D. Pure-Rust decoders (`hevc`/`av1-grain` ecosystem crates)

- **Pros:** no FFI, easy packaging.
- **Cons:** immature/incomplete for real-time 1080p60 playback today.
- **Verdict:** revisit in 12-18 months.

## Recommended plan (phased)

### Phase 1 — Detection & warning (shipped)

- `cliprs-encoder`: DXGI GPU vendor gating so only present-GPU encoders are offered;
  `fallback_notice()` warning when software encoding is used despite a hardware
  preference (especially AV1).
- `cliprs-editor`: `codec_support::check_clip_playback_compatibility()` probes a clip
  and verifies the selected decode backend (Media Foundation vs ffmpeg) can decode
  its codec; the editor player shows a persistent warning banner with remediation
  guidance (install HEVC/AV1 extensions, or install ffmpeg).

### Phase 2 — Automatic ffmpeg decode fallback on Windows (low effort, high value)

- In `ContinuousVideoDecoder::open` (and thumbnail/compress decode paths), when
  `codec_support` reports `can_decode == false` for the Media Foundation backend,
  **automatically retry with the ffmpeg backend** instead of failing.
- Ship a known-good ffmpeg build next to the installer (the lookup order in
  `cliprs_common::ffmpeg` already prefers the executable's directory), or download it
  on first use behind user consent.
- Result: every clip cliprs records remains playable in cliprs on every machine.

### Phase 3 — In-process bundled decoder (larger investment)

- Evaluate `ffmpeg-next` with a static, LGPL-compliant build (or dav1d for AV1 +
  ffmpeg-next for HEVC) as an optional cargo feature (`bundled-codecs`).
- Wire it as a third `VideoDecoderInner` variant in `crates/editor/src/playback.rs`
  selected when neither Media Foundation nor external ffmpeg can decode.
- Publish licensing analysis (LGPL relinking requirements) before committing.

### Phase 4 — Bundled software **encoder** for HEVC/AV1 (optional)

- Only if user demand justifies it: x265/svt-av1 via ffmpeg-next, used when no
  hardware MFT exists, instead of the current software-MFT fallback. Software AV1
  encode is extremely CPU-heavy; keep the Phase 1 warning regardless.

## Decision record

- Phase 1 implemented in this change set (encoder gating + fallback notice +
  playback compatibility check + player banner).
- Phase 2 is the recommended next step; it reuses existing ffmpeg plumbing and
  requires no new native dependencies.
- Phases 3-4 require a licensing review and packaging budget approval before
  implementation.
