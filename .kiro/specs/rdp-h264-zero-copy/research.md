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

## Task 6.1: the wgpu version for step 2 (7 December 2026)

### Result
- **Target: wgpu 31.0.1** (`wgpu`, `wgpu-core`, `wgpu-hal`, `wgpu-types`, `naga` all 31.0.1; 31.0.0 on 4 December 2026, 31.0.1 on 5 December 2026, a build fix for `wgpu-sync` only). Manifest line for 6.2: `wgpu = "31.0.1"`. Fallback if 6.2 finds a regression on a platform: 30.0.2 (see "Why not 30").
- How it was read: the published 31.0.1 crates were downloaded from crates.io and their source read (it is the source docs.rs renders); the wgpu `CHANGELOG.md` on `trunk` as of today; `gh` for the wgpu issue tracker. Nothing was compiled. Labels as above: **[code]** read in the 31.0.1 crate source (file:line below are in that crate), **[doc]** a doc comment or the changelog, **[inf]** inference, to be checked by the probes 8.1, 9.1 and a test in 10.2.
- docs.rs on 7 December 2026: the pages for `wgpu`, `wgpu-types`, `wgpu-hal` (Linux target, `vulkan` module) and `wgpu-hal` on `x86_64-apple-darwin` (`metal` module, `texture_from_raw_planar` present) exist. The `dx12` module on the `x86_64-pc-windows-msvc` target redirected to the crate page, so every DX12 signature below is from the source only.

### Releases after 24.0
| Version | Date | `rust-version` |
|---|---|---|
| 25.0.0 / 25.0.2 | 10 Apr / 24 May 2025 | 1.84 |
| 26.0.0 / 26.0.1 (hal to 26.0.6) | 9 Jul 2025 | 1.84 |
| 27.0.0 / 27.0.1 (hal to 27.0.4) | 1 Oct 2025 | 1.88 |
| 28.0.0 | 17 Dec 2025 | 1.92 |
| 29.0.0 to 29.0.4 | 18 Mar to 2 Jul 2026 | 1.87 |
| 30.0.0 to 30.0.2 | 1 Jul to 12 Nov 2026 | 1.87 |
| 31.0.0 / 31.0.1 | 4 / 5 Dec 2026 | 1.87 |

From crates.io. Since 29 wgpu's policy is an MSRV of at most stable − 3 [doc].

### Fit with this repository [code]
- MSRV 1.87 is below the package's `rust-version = "1.94"` and the CI toolchain 1.98.1 (`.github/workflows/ci.yml`, `.dagger/src/pins.ts`). No conflict.
- `wgpu-hal` 31.0.1 depends on `windows = "0.62"`, `windows-core = "0.62"`, `windows-result = "0.4"`: the same minor line as the app's `windows = "=0.62.2"`, so the `ID3D12Device`/`ID3D12Resource`/`ID3D12Fence` types wgpu-hal takes are the app's own types once the app enables the D3D12/DXGI features on its `windows` dependency. `gpu-allocator` 0.28 accepts `windows >=0.58, <=0.62`. Today's lock has `windows` 0.58 only for `wgpu-hal` 24 and `gpu-allocator` 0.27; it should leave the graph [inf].
- Apple: `objc2 0.6.3`, `objc2-metal 0.3.2`, `objc2-quartz-core 0.3.2`, `objc2-foundation 0.3.2` (no `metal` crate any more; the switch is in **29.0.0**, PR #5641, not 28 as the 5 December entry above says). The app's `objc2 = "0.6"` and `objc2-* = "0.3"` are compatible. The import code hands wgpu `Retained<ProtocolObject<dyn MTLTexture>>` from `objc2-metal`; `objc2-metal` 0.3.2 has `MTLDevice::newTextureWithDescriptor_iosurface_plane(&self, descriptor: &MTLTextureDescriptor, iosurface: &IOSurfaceRef, plane: NSUInteger) -> Option<Retained<ProtocolObject<dyn MTLTexture>>>` behind its features `MTLTexture`, `MTLResource` and `objc2-io-surface` (`src/generated/MTLDevice.rs:997`).
- Vulkan: `ash = "0.38"`, the version already in the lock. `wgpu-hal` does not re-export `ash`, `windows` or `objc2-metal`; step 2 adds each as a direct dependency for its platform, at these versions.
- `wgpu` default features include `dx12`, `metal`, `vulkan`, `gles`, `wgsl` (`wgpu/Cargo.toml:52`); `wgpu::hal` is `wgpu_hal` (`wgpu/src/lib.rs:70`). The `parking_lot` feature is gone in 31; the app does not name it.

### Calls common to all three backends [code]
- `pub unsafe fn wgpu::Device::as_hal<A: hal::Api>(&self) -> Option<impl Deref<Target = A::Device> + WasmNotSendSync>` (`wgpu/src/api/device.rs:853`); the same shape on `Adapter`, `Queue`, `Texture`. Guards since 26, no callbacks.
- `pub unsafe fn wgpu::Device::create_texture_from_hal<A: hal::Api>(&self, hal_texture: A::Texture, desc: &TextureDescriptor<'_>, initial_state: wgt::TextureUses, cleared: bool) -> Texture` (`device.rs:393`). `initial_state` arrived in 30 (#9496), `cleared` in 31 (#10076). Doc: `initial_state` is the source state of the first barrier; `UNINITIALIZED` means "contents may be discarded". `cleared: false` makes wgpu clear the texture before its first read, so an import must pass **`true`**. Errors (for example a missing feature for the format) go to the error sink, not to a `Result` (`wgpu-core/src/device/resource.rs:1642-1690`): wrap the call in an error scope.
- `wgpu::hal::DropCallback = Box<dyn FnOnce() + Send + Sync + 'static>` (`wgpu-hal/src/lib.rs:342`). It runs when wgpu is done with the texture; it is where a pooled decoder surface goes back.
- `TextureFormat::NV12`: two planes, plane 0 viewed as `R8Unorm`, plane 1 as `Rg8Unorm`, width and height even (`wgpu-types/src/texture/format.rs:259-272`, `:492-493`). Needs `Features::TEXTURE_FORMAT_NV12`, documented for DX12, Vulkan and "Metal (simulated)" (`wgpu-types/src/features.rs:746-757`). Views use `TextureAspect::Plane0` / `Plane1`; a view with `TextureAspect::All` on a multi-planar texture is rejected since 31 (#9703). `create_texture_from_hal` checks the format's feature, so the device must be requested with `TEXTURE_FORMAT_NV12` when the import wraps an NV12 texture.
- The converter (`YuvConverter::convert_views`) takes a luma view and chroma views, not one NV12 texture. So each backend may also wrap the planes as two single-plane textures (`R8Unorm`, `Rg8Unorm`) and need no NV12 feature at all [inf]. Since 26, `TextureView::texture()` gives the texture behind a view, so the size check asked for in the 7.x note can be made on the view.

### DX12 (Windows, task 8.3)
- Raw device [code]: `wgpu::hal::dx12::Device::raw_device(&self) -> &Direct3D12::ID3D12Device` (`wgpu-hal/src/dx12/device.rs:456`), `raw_queue(&self) -> &ID3D12CommandQueue` (`:460`).
- Opening the shared handle: wgpu has no DX12 helper. The import calls `ID3D12Device::OpenSharedHandle` from the `windows` crate itself [code: no such function in `dx12/`]. The "shared-handle import" in 31 is `wgpu_hal::vulkan::Device::texture_from_shared_handle` (Vulkan on Windows, renamed from `texture_from_d3d11_shared_handle`, #8388), not DX12; the 5 December entry above reads otherwise.
- Wrap [code]: `pub unsafe fn wgpu::hal::dx12::Device::texture_from_raw(resource: Direct3D12::ID3D12Resource, format: wgt::TextureFormat, dimension: wgt::TextureDimension, size: wgt::Extent3d, mip_level_count: u32, sample_count: u32, drop_callback: Option<crate::DropCallback>) -> super::Texture` (`dx12/device.rs:480`). An associated function, no `&self`. Doc: the reference passed in belongs to the texture and is released when wgpu destroys it; `drop_callback` runs after that release (`drop_callback` is new in 31, #10303).
- Plane views [code]: NV12 maps to `DXGI_FORMAT_NV12` (`auxil/dxgi/conv.rs:73`); `TEXTURE_FORMAT_NV12` is always reported on DX12 (`dx12/adapter.rs:578`); a view's plane slice follows its aspect (`dx12/view.rs:42`). So: one `texture_from_raw` with `TextureFormat::NV12`, one `create_texture_from_hal::<Dx12>`, two views (`format: Some(R8Unorm), aspect: Plane0` and `Some(Rg8Unorm), Plane1`).
- Alternative [code]: `pub fn wgpu::hal::dx12::Texture::with_plane_slice(self, plane_slice: u32) -> Self` (since 30, #9551; `dx12/mod.rs:806`) wraps one plane as a single-plane texture; two wrappers of the same resource are aliased and wgpu's tracker does not know it (doc). The single NV12 texture is the simpler choice.
- Initial state [code]: on DX12 `TextureUses::UNINITIALIZED` maps to `D3D12_RESOURCE_STATE_COMMON` (`dx12/conv.rs:191-198`, "`PRESENT` is the same as `COMMON`") and no D3D12 transition discards contents. A resource opened from a shared handle is in `COMMON` [inf, from the D3D12 rules on shared resources; check in 8.1]. So `initial_state: TextureUses::UNINITIALIZED, cleared: true`.
- Ordering with the D3D11 copy [code]: `wgpu::hal::dx12::Queue::add_wait_fence(&self, fence: Direct3D12::ID3D12Fence, value: u64)` (since 30, #9463; `dx12/mod.rs:514`) makes the next `Queue::submit` wait on a fence on the GPU; reached through `wgpu::Queue::as_hal::<Dx12>()`. The decoder side signals a shared `ID3D11Fence` opened as an `ID3D12Fence` [inf].

### Metal (macOS, task 9.3)
- Raw device [code]: `wgpu::hal::metal::Device::raw_device(&self) -> &Retained<ProtocolObject<dyn MTLDevice>>` (`metal/device.rs:494`).
- Wrap [code]: `pub unsafe fn wgpu::hal::metal::Device::texture_from_raw_planar(planes: [Retained<ProtocolObject<dyn MTLTexture>>; 2], format: wgt::TextureFormat, raw_type: MTLTextureType, array_layers: u32, mip_levels: u32, copy_size: crate::CopyExtent, drop_callback: Option<DropCallback>) -> super::Texture` (`metal/device.rs:447`), and the single-plane `texture_from_raw(raw: Retained<ProtocolObject<dyn MTLTexture>>, format, raw_type, array_layers, mip_levels, copy_size, drop_callback)` (`:426`). Both associated functions.
- NV12 on Metal is new in 31 (#9624) and "simulated": a texture of that format is two `MTLTexture`s, and a view takes the plane its aspect names (`metal/device.rs:643-722`; `metal/mod.rs:938`). `TEXTURE_FORMAT_NV12` is always reported on Metal (`metal/adapter.rs:1400`). The two textures from `newTextureWithDescriptor:iosurface:plane:` (plane 0 `R8Unorm` at full size, plane 1 `RG8Unorm` at half size) go into `texture_from_raw_planar` with `TextureFormat::NV12` and `copy_size` of the luma plane [inf for the exact descriptor values; 9.1 checks].
- Initial state [code]: Metal records no barriers (`metal/command.rs:601`), so `initial_state` only feeds wgpu's tracker; `UNINITIALIZED` with `cleared: true` is enough.
- The `CVPixelBuffer` must outlive the textures: the `drop_callback` can hold it.

### Vulkan (Linux, task 10.2)
- Extensions [code]: since 31 (#10635) wgpu enables `VK_KHR_external_memory_fd`, `VK_EXT_external_memory_dma_buf` and `VK_EXT_image_drm_format_modifier` whenever the adapter supports them (`vulkan/adapter.rs:1543-1556`); the `VULKAN_EXTERNAL_MEMORY_*` features of 30 are removed. Support is checked with `Adapter::as_hal::<Vulkan>()` then `physical_device_capabilities().supports_extension(name)` (`:2805`, `:1359`). `VK_EXT_queue_family_foreign` is not enabled by wgpu.
- More extensions [code]: `pub unsafe fn wgpu::hal::vulkan::Adapter::open_with_callback<'a>(&self, features: wgt::Features, limits: &wgt::Limits, memory_hints: &wgt::MemoryHints, callback: Option<Box<super::CreateDeviceCallback<'a>>>) -> Result<crate::OpenDevice<super::Api>, crate::DeviceError>` (`vulkan/adapter.rs:3338`; the `limits` argument is not in the 26 changelog example), then `pub unsafe fn wgpu::Adapter::create_device_from_hal<A: hal::Api>(&self, hal_device: hal::OpenDevice<A>, desc: &DeviceDescriptor<'_>) -> Result<(Device, Queue), RequestDeviceError>` (`wgpu/src/api/adapter.rs:86`). The callback may add extensions and features, never remove them.
- Helper [code]: `pub unsafe fn wgpu::hal::vulkan::Device::texture_from_dmabuf_fd(&self, fd: std::os::unix::io::OwnedFd, desc: &crate::TextureDescriptor, drm_modifier: u64, stride: u64, offset: u64) -> Result<super::Texture, crate::DeviceError>` (since 30, #9366; `vulkan/device.rs:590`). Doc: "Currently only supports single-plane DMA-bufs". It passes one `VkSubresourceLayout`, imports the fd with a dedicated allocation and creates the image with `initialLayout = UNDEFINED`. **It cannot import an NV12 DMA-BUF as one image**; open upstream issue gfx-rs/wgpu#9801 (10 October 2026) asks for per-plane layouts, and #9989 reports layout failures. So the "one call from wgpu 30 on" in the summary above holds only per plane.
- Two routes for NV12, both [inf] until 10.2's test:
  1. Two single-plane imports from the same DMA-BUF (a `dup` of the fd each): plane 0 as `R8Unorm` (width × height, plane 0 offset and pitch), plane 1 as `Rg8Unorm` (half size, plane 1 offset and pitch), same modifier. Uses the helper as it is and fits the two-view converter; needs no `TEXTURE_FORMAT_NV12`. Works only for modifiers the driver supports on `R8`/`R8G8` single-plane images (linear always; compressed modifiers with an auxiliary plane, such as Intel CCS, not). GStreamer's caps can restrict the modifier.
  2. Hand-built NV12 image: `VkImageCreateInfo` with `G8_B8R8_2PLANE_420_UNORM`, `DRM_FORMAT_MODIFIER_EXT` tiling, `VkImageDrmFormatModifierExplicitCreateInfoEXT` with both plane layouts, flags `MUTABLE_FORMAT | EXTENDED_USAGE` (what wgpu sets for its own multi-planar images, `vulkan/device.rs:408-411`), the memory import as the helper does it, then `pub unsafe fn wgpu::hal::vulkan::Device::texture_from_raw(&self, vk_image: vk::Image, desc: &crate::TextureDescriptor, drop_callback: Option<crate::DropCallback>, memory: super::TextureMemory) -> super::Texture` (`:312`; `TextureMemory::{Allocation, Dedicated(vk::DeviceMemory), External}`, `vulkan/mod.rs:1002`). About the 120 lines #9801 describes. Needs `TEXTURE_FORMAT_NV12` on the device.
- NV12 on Vulkan [code]: `TEXTURE_FORMAT_NV12` is reported when `VK_KHR_sampler_ycbcr_conversion` exists and `G8_B8R8_2PLANE_420_UNORM` supports sampling and transfers with **optimal** tiling, never on MoltenVK (`vulkan/adapter.rs:1164-1177`); requesting it adds `VK_KHR_sampler_ycbcr_conversion` (`:1401-1404`). Plane views use `VK_IMAGE_ASPECT_PLANE_0/1_BIT` (`vulkan/conv.rs:527-531`). That check says nothing about DRM-modifier tiling: route 2 must query the modifier's format properties itself [inf].
- Initial state [code]: `derive_image_layout` maps `UNINITIALIZED` to `UNDEFINED`, `RESOURCE` to `SHADER_READ_ONLY_OPTIMAL`, and any other color combination that is not `PRESENT` to `GENERAL` (`vulkan/conv.rs:243-269`). A transition from `UNDEFINED` may discard the contents (the reason #9496 added `initial_state`); a DMA-BUF import should start from `GENERAL` with an acquire from the foreign queue family. Declaring a combination that maps to `GENERAL` (for example `COPY_SRC | RESOURCE`) as `initial_state` is [inf]; nothing documents it for this case.
- Queue family transfer [code]: since 31, `hal::TextureBarrier::queue_family_ownership_transfer: Option<QueueFamilyOwnershipTransfer>` with `QueueFamily::{Explicit(u32), External, Foreign}` (`wgpu-hal/src/lib.rs:2978-3030`, #9668), and `vulkan::Device::queue_family_index(&self) -> u32` (`vulkan/device.rs:895`). wgpu-core always passes `None` (`wgpu-core/src/track/mod.rs:313`), so the acquire must be recorded on a hal command encoder of its own and submitted before wgpu's work; using `as_hal_mut` on an encoder that also records wgpu commands panics (28). `Foreign` needs `VK_EXT_queue_family_foreign`, added through `open_with_callback`. Waiting on the decoder's work: `vulkan::Queue::add_wait_semaphore(&self, semaphore: vk::Semaphore, semaphore_value: Option<u64>, stage: vk::PipelineStageFlags)` (`vulkan/mod.rs:1783`); for VA-API a DMA-BUF fence is the usual signal [inf].
- GL [code]: 31 also adds `wgpu::hal::gles::Device::texture_from_dmabuf_fd(&self, fd: OwnedFd, desc, drm_format: u32, drm_modifier: Option<u64>, stride: u64, offset: u64) -> Result<_, ImportTextureError>` (single plane, EGL; `gles/device.rs:243`, #10522). Not needed for 10.2 (GL takes the download), noted for later.

### The wgpu 24 pitfalls in 31.0.1
- **`Device::poll` panics on a lost device: not fixed.** `wgpu::Device::poll` returns `Result<PollStatus, PollError>` since 25, but `PollError` has only `Timeout`, `WrongSubmissionIndex`, `CantWait` (`wgpu-types/src/lib.rs:352`). A hal error during the wait becomes `WaitIdleError::Device(..)` (`wgpu-core/src/device/resource.rs:1091-1096`), `to_poll_error` returns `None` for it (`wgpu-core/src/device/life.rs:148-156`), and the wgpu backend calls `handle_error_fatal`, which panics (`wgpu/src/backend/wgpu_core.rs:1711-1722`, `:48`). Keep the `catch_unwind` in `read_back.rs`. Its comment ("wgpu 25 adds one", a poll that returns the error) is wrong and should be corrected in 6.2. No changelog entry or issue found for it.
- **`Queue::write_texture` copying a full `bytes_per_row` for the last row: changed.** 24.0.5 copies `min(stage_bytes_per_row, bytes_per_row)` bytes per row in the chunked path (`wgpu-core-24.0.5/src/device/queue.rs:793`); 31.0.1 copies `bytes_in_last_row` (`width × block size`) per row (`wgpu-core-31.0.1/src/device/queue.rs:1282-1308`). No changelog entry names it. `row_uploads` in `yuv.rs` can stay through 6.2 (behavior unchanged) and be simplified later after a DX12 test with a short last row. Open, maybe related: gfx-rs/wgpu#11147 (28 November 2026, DX12 on Intel Arc, `copy_unaligned_rows` returns wrong rows).
- **GL refuses one texture with two samplers: unchanged.** `naga` 31.0.1 still returns `Error::ImageMultipleSamplers` (`src/back/glsl/writer.rs:4573`). The fix stays with `rdp-native-renderer` (one sampler per bind group).

### Why not 30, and anything against 31
- 30.0.2 already has `texture_from_dmabuf_fd`, `initial_state`, `with_plane_slice` and `add_wait_fence`. It lacks Metal NV12 and `texture_from_raw_planar`, the DX12 `drop_callback`, the `cleared` argument (in 30 an imported texture's lazy clear cannot be declared), and the automatic external-memory extensions (30 needs the `VULKAN_EXTERNAL_MEMORY_*` features). gfx-rs/wgpu#11111: `Surface::configure` drops pending `map_async` callbacks in 30.0.2, fixed in 31 by #10686; the read-back maps buffers on the render thread that also reconfigures the surface.
- Against 31: it is three days old. Open issues filed since 15 November 2026 contain no regression on DX12 with a composition visual, Metal, or Vulkan on Linux that this layer uses; the DX12 ones are Intel Arc correctness reports (#11147, #11154 linear sampling at texel centres) and WARP. The "Unreleased" section on `trunk` holds nothing for these paths. Not checked: issues older than 15 November that may also hit 31.
- The DirectComposition path is unchanged in substance: `SurfaceTargetUnsafe::CompositionVisual(*mut c_void)` still exists (`wgpu/src/api/surface.rs:438`) and the hal still calls `IDCompositionVisual::SetContent` and leaves the commit to the caller (`wgpu-hal/src/dx12/mod.rs:242`, `:1267`). 31 presents with `DXGI_PRESENT_RESTART` after a swapchain resize (#10548) and fixes a 1 s stall after an unpresented surface texture (#10511).

### Migration checklist for 6.2
File references are today's code. Changelog version in brackets; "[code]" where the change is in the 31.0.1 source but no changelog entry was found.
1. `src-tauri/Cargo.toml:116`: `wgpu = "31.0.1"`; update steering `tech.md` ("wgpu 24") and design "Technology Stack".
2. `Instance::new` takes `InstanceDescriptor` by value [code], and `InstanceDescriptor` has no `Default` [29]: `display_path.rs:649`, `gpu.rs:408`, `yuv.rs:947`, `yuv/protect.rs:26`, `yuv/views_tests.rs:171`, `session_picture/testing.rs:53` become `Instance::new(wgpu::InstanceDescriptor { backends, ..wgpu::InstanceDescriptor::new_without_display_handle() })`. On Wayland with the GL backend wgpu wants the display at instance creation (`new_with_display_handle(Box<dyn WgpuHasDisplayHandle>)`, needs `HasDisplayHandle + Debug + Send + Sync + 'static`) [29, #8012]; Vulkan does not. Decide for `gpu.rs:408` on Linux.
3. `SurfaceTargetUnsafe::RawHandle { raw_display_handle: Option<RawDisplayHandle>, .. }` [code]: `gpu.rs:419` becomes `Some(*display)`. `CompositionVisual` and `CoreAnimationLayer` are unchanged (`gpu.rs:424-430`).
4. `request_adapter` returns `Result` [25]: `gpu.rs:434-439` (`.ok_or` becomes `.map_err`), `display_path.rs:653-658` (`.ok_or(GpuFailure::NoAdapter)`), and the tests that use `let Some(adapter)` / `?` on an `Option` (`yuv.rs:954`, `yuv/views_tests.rs:178`, `session_picture/testing.rs:57`, `yuv/protect.rs:33`). `RequestAdapterOptions` gained `apply_limit_buckets` [30]: the struct literal at `gpu.rs:434` needs it or `..Default::default()`.
5. `request_device(&desc)` has one argument [code; the trace path is `DeviceDescriptor::trace`]: `gpu.rs:440-446`, `yuv.rs:960`, `yuv/protect.rs:34`, `yuv/views_tests.rs:183`, `session_picture/testing.rs:64`. `DeviceDescriptor` gained `default_queue` [31]; `..Default::default()` covers it.
6. `on_uncaptured_error(Arc<dyn UncapturedErrorHandler>)`, handler `Send + Sync` [27]: `gpu.rs:448`.
7. `Device::poll(PollType)` returns `Result` [25; `Wait` has fields since 27]: `wgpu::Maintain::Wait` becomes `wgpu::PollType::wait_indefinitely()` and the `Result` is handled: `session_picture/read_back.rs:38` (keep the catch, see pitfalls), `yuv.rs:1005`, `yuv/protect.rs:82`, `session_picture/testing.rs:99`, `yuv/views_tests.rs:291`.
8. `BufferSlice::get_mapped_range` returns `Result` [30], must match the map mode [31], and a view must not be alive across `poll`, `submit` or `configure` [31, #10307]: `session_picture/read_back.rs:122`, `yuv.rs:1006`, `yuv/protect.rs:83`, `session_picture/testing.rs:100`, `yuv/views_tests.rs:292`.
9. Error scopes are guards, thread-local [28]: `session_picture/read_back.rs:137-138`, `:176-177` become `let memory = device.push_error_scope(..); let validation = device.push_error_scope(..); ... validation.pop().await; memory.pop().await`.
10. `Surface::get_current_texture` returns `CurrentSurfaceTexture { Success, Suboptimal, Timeout, Occluded, Outdated, Lost, Validation }` and `SurfaceError` is gone [29]: `gpu.rs:537-556` and `gpu.rs:583-598` (`draw` returns `Result<(), wgpu::SurfaceError>`). There is no `OutOfMemory` any more; decide how `Lost` and `Validation` count toward `FAILURES_BEFORE_FALLBACK`; `Occluded` is new (Metal, a hidden window).
11. `SurfaceTexture::present()` became `Queue::present(surface_texture)` [30]: `gpu.rs:597`.
12. `SurfaceConfiguration::color_space: SurfaceColorSpace::Auto` [30]: `gpu.rs:562-571`.
13. `PipelineLayoutDescriptor`: `bind_group_layouts: &[Some(&layout)]` [29], `push_constant_ranges` replaced by `immediate_size: 0` [28]: `gpu.rs:643-647`, `yuv.rs:665-669`.
14. `RenderPipelineDescriptor::multiview` renamed `multiview_mask` [28]: `gpu.rs:673`, `yuv.rs:692`. `VertexState::buffers` is `&[Option<VertexBufferLayout>]` [30]; `&[]` still compiles (`gpu.rs:654`, `yuv.rs:676`).
15. `RenderPassColorAttachment::depth_slice: None` [code]: `gpu.rs:937-944`, `yuv.rs:780-787`. The descriptors already end with `..Default::default()`, which covers `multiview_mask` [28].
16. `TextureDescriptor::texture_binding_view_dimension: None` [31]: `yuv.rs:389`, `yuv.rs:969`, `gpu.rs:1005`, `session_picture.rs:271`, `yuv/protect.rs:49`, `gpu/frames_tests.rs:51`, `yuv/views_tests.rs:204`, `:242`. `TextureViewDescriptor` gained `swizzle` [31]; all views here use `&Default::default()`.
17. `SamplerDescriptor::mipmap_filter` is `MipmapFilterMode` [28]; `gpu.rs:677-681` uses `..Default::default()`, no change.
18. `Queue::submit` returns `Option<SubmissionIndex>` [31]; not `#[must_use]`, the calls compile as they are.
19. Shaders: integer stage I/O needs `@interpolate(flat)` [30]; `native_layer.wgsl` and `yuv_convert.wgsl` have no integer I/O and no `enable` directives (checked by search).
20. Behavior to re-check under the protection tests and on the machine: the Metal surface's alpha modes (the layer uses `Opaque`) [31]; `Surface::configure` now destroys an acquired, unpresented surface texture [31]; the DX12 present after a resize [31]; log levels (wgpu `info` is silent since 28).

### Could not confirm
- Any signature by building against it: nothing was compiled; `cargo check` in 6.2 is the first proof of the checklist.
- Whether a D3D11 shared NV12 texture opened on D3D12 is in `COMMON` and samples correctly through `Plane0`/`Plane1` views (8.1).
- The `MTLTextureDescriptor` values for each IOSurface plane and whether `texture_from_raw_planar` with `TextureFormat::NV12` validates against them (9.1).
- Which DRM modifiers `vah264dec` gives on the reference machine and whether route 1 (two single-plane imports) accepts them; whether `initial_state` alone can make the first barrier start from `GENERAL`; whether the foreign-queue acquire is needed on Mesa for these modifiers (10.2).
- When `Instance::new` went from by-reference to by-value, when `request_device` lost its second argument and when `RenderPassColorAttachment::depth_slice` appeared: confirmed in the 31.0.1 source, no changelog entry found.
- Regressions in 31 reported before 15 November or not yet reported.

### Sources
- Crates: [wgpu 31.0.1](https://docs.rs/crate/wgpu/31.0.1/source/), [wgpu-hal 31.0.1](https://docs.rs/crate/wgpu-hal/31.0.1/source/), [wgpu-core 31.0.1](https://docs.rs/crate/wgpu-core/31.0.1/source/), [wgpu-types 31.0.1](https://docs.rs/crate/wgpu-types/31.0.1/source/), [naga 31.0.1](https://docs.rs/crate/naga/31.0.1/source/), [objc2-metal 0.3.2](https://docs.rs/crate/objc2-metal/0.3.2/source/); version list and MSRV from `https://crates.io/api/v1/crates/wgpu/versions`.
- Rendered docs: [wgpu::Device](https://docs.rs/wgpu/31.0.1/wgpu/struct.Device.html), [wgpu_hal::vulkan::Device](https://docs.rs/wgpu-hal/31.0.1/wgpu_hal/vulkan/struct.Device.html), [wgpu_hal::vulkan::Adapter](https://docs.rs/wgpu-hal/31.0.1/wgpu_hal/vulkan/struct.Adapter.html), [wgpu_hal::metal::Device (x86_64-apple-darwin)](https://docs.rs/wgpu-hal/31.0.1/x86_64-apple-darwin/wgpu_hal/metal/struct.Device.html), [wgpu_types::Features](https://docs.rs/wgpu-types/31.0.1/wgpu_types/struct.Features.html), [wgpu_types::TextureFormat](https://docs.rs/wgpu-types/31.0.1/wgpu_types/enum.TextureFormat.html).
- [wgpu CHANGELOG.md on trunk](https://github.com/gfx-rs/wgpu/blob/trunk/CHANGELOG.md), read 7 December 2026: sections v25.0.0 to v31.0.1 and "Unreleased".
- Issues: [#9801 NV12 DMA-BUF import](https://github.com/gfx-rs/wgpu/issues/9801), [#9989 DMA-BUF import layout failures](https://github.com/gfx-rs/wgpu/issues/9989), [#10705 keep the DMA-BUF helper](https://github.com/gfx-rs/wgpu/issues/10705) (closed, kept), [#11111 configure drops map callbacks in 30.0.2](https://github.com/gfx-rs/wgpu/issues/11111), [#11147](https://github.com/gfx-rs/wgpu/issues/11147), [#11154](https://github.com/gfx-rs/wgpu/issues/11154).
- Local for the 24 comparison: `wgpu-core-24.0.5` and `naga-24.0.0` in the cargo registry (`D:\BuildArtifacts\cargo\registry\src\index.crates.io-1949cf8c6b5b557f\`).
