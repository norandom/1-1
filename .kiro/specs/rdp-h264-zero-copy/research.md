# Research & Design Decisions

## Summary
- **Feature**: `rdp-h264-zero-copy`
- **Discovery Scope**: Complex Integration (full discovery: codebase map, upstream source, external research on GPU interop)
- **Date**: 5 December 2026
- **Key Findings**:
  - The round trip happens inside upstream. `ironrdp-egfx` 0.5.0 calls 1-1's decoder with the H.264 bytes only, converts the result to RGBA on the CPU and composites it into its own RGBA surfaces. 1-1 never sees picture and destination together, and cannot stop the conversion.
  - No fork is needed. Upstream documents running the pipeline behind a forwarding channel processor (`ironrdp_session::composite_graphics_pipeline`), and every piece needed to take the H.264 updates out of the stream first is public.
  - A picture that lives only on the GPU leaves a debt in the CPU picture. Everything that reads the CPU picture (surface copies, the cache, the canvas) needs that debt paid first. This, not the decoder, is the core of the design.
  - On wgpu 24 a decoder's GPU picture can be wrapped on DX12 and Metal; Linux DMA-BUF import is hand-written Vulkan there and one call from wgpu 30 on.

Evidence labels: **[code]** read in this repository or in the crate source in the local registry; **[doc]** read in primary documentation; **[2nd]** a third-party project or forum; **[inf]** inference, to be checked by a probe or a task. Nothing was compiled or run during discovery.

## Research Log

### Where the picture goes today
- **Context**: requirement 2.1 needs the decoded picture before the CPU conversion.
- **Sources**: `src-tauri/src/rdp/egfx.rs`, `rdp/h264/`, `rdp/session.rs`, `renderer/`; `ironrdp-egfx-0.5.0/src/{client,decode,compositor,avc444}.rs`; `ironrdp-session-0.13.0/src/active_stage.rs`.
- **Findings** [code]:
  - `H264Decoder::decode_yuv420(&mut self, data: &[u8])` receives the bytes only: no surface, no rectangle (`decode.rs:306`).
  - AVC420: `decode_avc420` converts the whole picture with `Yuv420Frame::to_rgba`, then copies the region rectangles (`client.rs:1232`). AVC444: both views go into a per-surface `Yuv444Frame`; only the rectangles are converted (`client.rs:1370`).
  - Every update is blitted into the compositor's RGBA surface (`compositor.rs:465`); `SolidFill`, `SurfaceToSurface`, `SurfaceToCache` and `CacheToSurface` read and write those surfaces, and the handler is called after the compositor has run.
  - `ActiveStage` finds the pipeline by type (`get_dvc_mut::<GraphicsPipelineClient>()`, `active_stage.rs:311`) and drains it into the session's `DecodedImage`.
  - The session's `DecodedImage` is the authoritative picture: `present_image_update` writes it into `SharedFrame` (native layer) or into IPC packets (canvas); `use_canvas` builds the fallback's full frame from it (`session.rs:784`, `828`).
  - `renderer/yuv.rs` (`FrameSource::Yuv420`, `YuvConverter`) is tested exact against upstream but is dead code; `gpu.rs:493` `upload_source` is never called.
  - The render thread keeps one picture texture and shows one session; a session switch re-uploads the whole `SharedFrame` (`gpu.rs:413`).
- **Implications**: the picture must be taken before upstream sees the update; the CPU picture then lacks those pixels and needs a rule for every reader.

### What upstream allows without a fork
- **Context**: requirement 8.1.
- **Findings** [code]:
  - `composite_graphics_pipeline(gfx, image)` is public and documented for a pipeline that "runs elsewhere"; the caller registers its own `DvcClientProcessor` under `ironrdp_egfx::CHANNEL_NAME`, forwards messages, and tracks the damage regions itself (`active_stage.rs:1156-1196`).
  - Public: `ironrdp_graphics::zgfx::Decompressor`, `zgfx::wrap_uncompressed` (`wrapper.rs:76`), `GfxPdu` with `Decode`/`Encode`, `WireToSurface1Pdu`, `Avc420BitmapStream`/`Avc444BitmapStream` with their rectangles and data, `avc444::Yuv444Frame` (`apply_main_view`, `apply_auxiliary_view`, `to_rgba(rect)`), `Yuv420Frame::to_rgba`.
  - Upstream handles `Codec1Type::Uncompressed` in `WireToSurface1` (`client.rs:1110`), so RGBA pixels can be written into an upstream surface with an ordinary PDU.
  - The capability filter drops AVC sets when the client has no decoder, and AVC444 when `supports_yuv420()` is false (`client.rs:1960-1999`).
  - Only 0.5.0 is in the local registry; whether a later release changes any of this was not checked.
- **Implications**: a processor of 1-1's own in front of the upstream client can take the H.264 updates, and can pay the CPU debt with uncompressed updates. Upstream's types do the parsing.

### GPU interop per platform
- **Context**: requirement 3.
- **wgpu 24** [doc]: `Device::create_texture_from_hal`, `wgpu_hal::{dx12,vulkan,metal}::Device::texture_from_raw`; `TEXTURE_FORMAT_NV12` with `Plane0`/`Plane1` views on DX12 and Vulkan, not Metal; no DMA-BUF helper; `wgpu-hal` 24 uses `windows` 0.58 and `metal` 0.31, the project `windows` 0.62.2 and `objc2`. Later versions, from the changelog and to be re-read before use: 28 moves Metal to `objc2`; 30 adds `texture_from_dmabuf_fd` and an initial state for imported textures; 31 adds Metal NV12, shared-handle import, a drop callback on DX12 and enables the external-memory extensions.
- **Windows**:
  - The Media Foundation H.264 decoder outputs NV12 slices of a D3D11 texture array; `CODECAPI_AVLowLatencyMode` exists since Windows 8 [doc]. FreeRDP sets it because the decoder otherwise holds frames back [2nd].
  - Two Rust projects feeding wgpu on DX12 copy the slice on the GPU into a shareable NV12 texture and open it with `ID3D12Device::OpenSharedHandle`; the handle opens only on the same adapter [2nd]. Copying subresource 0 alone moves luma only [2nd].
  - Media Foundation on a D3D12 device has attributes (`MF_SA_D3D12_AWARE`), but nothing shows that the inbox H.264 decoder supports it: a run-time probe, not a plan.
  - D3D12 Video on wgpu's own device is the only route with no copy at all, at the cost of parsing slices and filling the DXVA structures by hand (1–2 thousand lines [inf]); no Rust crate found.
- **macOS**: `VTDecompressionSession` yields IOSurface-backed NV12 `CVPixelBuffer`s; `MTLDevice newTextureWithDescriptor:iosurface:plane:` gives one texture per plane [doc]; Moonlight and two Rust crates use this shape [2nd]. Synchronous decoding returns the picture before the call returns for streams without reordering [inf].
- **Linux**: GStreamer 1.24 negotiates `video/x-raw(memory:DMABuf), format=DMA_DRM` from `vah264dec` [doc]; `vaExportSurfaceHandle` does not synchronize [doc]; the pipeline must be live for early output [2nd]; `nvidia-vaapi-driver` is ignored by the plugin since 1.24 [2nd]. The spike's `ZERO-COPY.md` (branch `spike/h264-hw-decode`) has the Vulkan steps.
- **Common** [inf]: two plane views (R8 luma, RG8 chroma), a visible size smaller than the coded size (1080 in 1088), the color matrix, and something that keeps the decoder's surface alive. Decoder and renderer must sit on the same adapter.

### Cost of the round trip
- The spike measured `Yuv420Frame::to_rgba` at about 17 ms per 1080p picture, more than decoding (`ZERO-COPY.md`, Linux, Intel). No measurement exists for Windows or macOS, or for AVC444 (`rdp-terminal-graphics` task 12 is open). Requirement 9.1 closes this before anything is built.

## Architecture Pattern Evaluation

| Option | Description | Strengths | Risks / Limitations | Notes |
|--------|-------------|-----------|---------------------|-------|
| Wait for an upstream hook | Propose a handler hook that claims an AVC update; build after its release | Least code in 1-1 | Blocks both steps on a release; one hook is not enough, readers need a second | Proposed anyway (requirement 8.2) |
| Pair decoder and handler | 1-1's decoder remembers the picture; the handler's `on_bitmap_updated` supplies the rectangles | No change to the channel | Upstream still converts on the CPU: no gain | Rejected |
| **Tap in front of the upstream client** | 1-1's channel processor takes the H.264 updates and forwards the rest | Public API only, upstream-documented placement, both steps unblocked | 1-1 drains the pipeline itself; must stay equal to `ActiveStage` | Selected |
| GPU compositor for all EGFX surfaces | Replay every command on GPU surfaces | No CPU picture at all | Reimplements the compositor; canvas and IPC still need pixels | Rejected: out of boundary |

## Design Decisions

### Decision: the tap
- **Context**: the picture must leave the stream before upstream converts it.
- **Alternatives**: see the table above.
- **Selected Approach**: `GfxTap` implements `DvcProcessor` under the graphics channel's name, owns the upstream `GraphicsPipelineClient`, decompresses, walks the PDUs with upstream's decoder, handles AVC `WireToSurface1` itself and forwards every other PDU unchanged.
- **Rationale**: public API only; the placement is the one upstream documents; decoding state stays in one place for the whole connection.
- **Trade-offs**: one more copy of each graphics message; 1-1 calls `composite_graphics_pipeline` and tracks damage itself.
- **Follow-up**: differential tests against the direct client; the upstream proposal.

### Decision: the held region, and paying it back from the GPU
- **Context**: requirements 1.2, 1.3, 1.5, 5.3.
- **Alternatives**:
  1. Keep converting on the CPU off the hot path — same CPU time, fails requirement 9.3.
  2. Keep the last decoded picture and convert from it when needed — relies on the encoder leaving unlisted areas untouched; not guaranteed.
  3. Keep a CPU copy of all H.264 areas — impossible in step 2.
  4. Read the shown pixels back from the session's GPU picture when a reader needs them.
- **Selected Approach**: 4. Per surface a `Region` of pixels whose newest content is on the GPU; before a reader runs, those pixels are read back and written into the upstream surface with an uncompressed update.
- **Rationale**: exact by construction (the same pixels the user sees), one mechanism for both steps, no assumption about the encoder.
- **Trade-offs**: a blocking read-back on the session's thread when a reader hits a held area (expected to be rare; counted in the graphics summary); nothing to read back if the GPU device is gone.
- **Follow-up**: count read-backs per session on both hosts; decide the device-loss behavior after the first measurement.

### Decision: one GPU picture per H.264 session
- **Context**: the render thread has one picture texture and re-uploads on a session switch, which would overwrite pixels that exist nowhere else.
- **Alternatives**: read back and return to the CPU path whenever a session is hidden (races between the page, the render thread and the session).
- **Selected Approach**: a session with held pixels owns an RGBA texture; the render thread converts every such session's pictures on arrival and presents the visible one. Sessions without H.264 keep the shared texture.
- **Trade-offs**: width × height × 4 bytes of GPU memory per H.264 session.

### Decision: Windows route for step 2
- **Selected Approach**: the Media Foundation decoder on a D3D11 device of the render adapter, one GPU copy of both planes into a pooled shareable NV12 texture, opened on wgpu's D3D12 device. A probe comes first and also tests the D3D12-aware decoder path, which would remove the copy.
- **Rationale**: least code, system decoder (requirement 3.3), no read-back (requirement 3.1 asks for no copy to main memory; the GPU copy stays on the GPU).
- **Rejected**: D3D12 Video (own H.264 parsing), D3D11VA (both drawbacks), FFmpeg (a bundled decoder).

### Decision: wgpu version
- **Selected Approach**: step 1 stays on wgpu 24 (it imports nothing). Before step 2 one task reads the release notes of the then-current wgpu, upgrades, and re-runs the `protect-*` tests and the native layer on the three systems. Step 2 is written against the upgraded `wgpu-hal`.
- **Rationale**: from wgpu 30 on the import code shrinks to a few calls per platform, which is the maintainer's aim; on 24 Linux needs a hand-built Vulkan device.
- **Trade-offs**: an upgrade across seven major versions touches the layer code of all three systems.
- **Follow-up**: if the upgrade fails on a platform, step 2 there waits; step 1 is unaffected.

### Synthesis
- **Generalization**: "a decoder yields a picture" covers the software decoder, VA-API with read-back and the three hardware decoders; "the layer takes a picture" covers planes and GPU surfaces. AVC420 and the two AVC444 views are the same operation with a different target.
- **Build vs. adopt**: adopted — upstream's PDU types, ZGFX, compositor, CPU conversions (as the reference and as today's path), the systems' decoders, the existing `YuvConverter`, `sps.rs`, the graphics summary, the canvas fallback. Built — the tap, the region arithmetic (unless `ironrdp_graphics::rectangle_processing::Region` offers subtraction; check first), the AVC444 shader, three decoders, three imports.
- **Simplification**: no GPU compositor; no second decoder for the upstream client; no setting; no trait for the import (one function per platform behind `cfg`); one read-back mechanism for every reader.

### Consulted skills
- `beautiful-rust:rust-best-practices`: application rules; enums in place of flags (`PicturePath`, `PictureOutput`, `View`); newtypes for coordinates in surface and output space; `Result` with `thiserror`-style enums for the import and read-back failures; `unsafe` confined to `renderer/import/*` and the platform decoders behind safe functions, each block with a `// SAFETY:` comment; no trait where one function per platform does.

## Risks & Mitigations
- The tap drifts from `ActiveStage`'s own draining — differential tests on recorded and synthetic streams; `ironrdp-*` versions stay pinned; a version bump is a revalidation trigger.
- Read-backs turn out frequent on a host — counted per session; above a threshold the session stays on the CPU conversion (requirement 1.4) and the measurement decides (9.4).
- The GPU device is lost with held pixels — the host is asked to send the picture again; until then held areas are stale. To be checked against both hosts; recorded in `validation.md`.
- AVC444 on the GPU is not exact — integer shader, tested pixel by pixel against `Yuv444Frame`; AVC444 stays on the CPU conversion until the test passes.
- A hardware decoder holds pictures back — probe per platform with the spike's streams before building (requirement 3.6).
- Decoder and renderer on different adapters — the decoder is created for the render adapter; import failure falls back to planes.
- The wgpu upgrade regresses the layer — its own task group, gated by the existing protection tests and a run on each system.

## References
- `ironrdp-session` 0.13.0, `active_stage.rs:1156` — the documented pattern for a pipeline outside `ActiveStage`.
- [MS-RDPEGFX] 3.3.8.3 — AVC420 and AVC444 picture composition.
- [wgpu 24 Device](https://docs.rs/wgpu/24.0.0/wgpu/struct.Device.html), [wgpu changelog](https://github.com/gfx-rs/wgpu/blob/trunk/CHANGELOG.md).
- [H.264 Video Decoder (Media Foundation)](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-decoder), [Direct3D 11 video decoding in Media Foundation](https://learn.microsoft.com/en-us/windows/win32/medfound/supporting-direct3d-11-video-decoding-in-media-foundation), [CODECAPI_AVLowLatencyMode](https://learn.microsoft.com/en-us/windows/win32/medfound/codecapi-avlowlatencymode).
- [MTLDevice makeTexture(descriptor:iosurface:plane:)](https://developer.apple.com/documentation/metal/mtldevice/maketexture(descriptor:iosurface:plane:)).
- [GStreamer 1.24 release notes](https://gstreamer.freedesktop.org/releases/1.24/), [libva core API](https://intel.github.io/libva/group__api__core.html).
- [FreeRDP h264_mf.c](https://github.com/FreeRDP/FreeRDP/blob/master/libfreerdp/codec/h264_mf.c), [Moonlight d3d11va.cpp](https://github.com/moonlight-stream/moonlight-qt/blob/master/app/streaming/video/ffmpeg-renderers/d3d11va.cpp), [Moonlight vt_metal.mm](https://github.com/moonlight-stream/moonlight-qt/blob/master/app/streaming/video/ffmpeg-renderers/vt_metal.mm) — what other clients do.
- `probes/gst-h264-decode/ZERO-COPY.md` on `spike/h264-hw-decode` — the Linux route and the 17 ms measurement.
