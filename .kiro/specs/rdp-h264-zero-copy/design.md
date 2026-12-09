# Design: H.264 pictures on the GPU

## Overview

**Purpose**: for hosts set to H.264, the decoded picture reaches the native layer without the CPU color conversion (step 1) and, with a hardware decoder, without passing through main memory at all (step 2), on Windows, Linux and macOS.

**Users**: people who work against H.264 hosts, and the maintainer, who wants one set of interfaces for the three systems.

**Impact**: today upstream `ironrdp-egfx` decodes, converts to RGBA on the CPU and composites; 1-1 only sees RGBA. This design puts a small processor of 1-1's own, the tap, in front of the upstream client. The tap takes the H.264 updates out of the graphics stream, sends their pictures to the GPU, and keeps the CPU picture correct for everything that reads it. All other codecs still go through upstream unchanged.

### Goals
- The same pixels as today (requirement 1), with less CPU time per session (requirement 9.3).
- Two seams shared by all platforms: a decoder yields a `Picture`; the layer takes a `Picture`. Per platform only one decoder and one import function.
- No fork of IronRDP, public upstream API only.
- Every stage ends with a measurement and can stay off by default.

### Non-Goals
- A GPU compositor for EGFX surfaces. Upstream's compositor stays the owner of the CPU picture.
- Other codecs, the canvas renderer, what 1-1 advertises, new settings.
- Decoding H.264 on the GPU by parsing slices in 1-1 (D3D12 Video, Vulkan Video).
- Hardware decoding with a read-back on Windows and macOS as an interim step.

## Boundary Commitments

### This Spec Owns
- The tap: which graphics updates 1-1 handles itself (AVC420, AVC444, AVC444v2 in `WireToSurface1`) and how the rest is forwarded.
- The held region: which pixels of a surface are newer on the GPU than in the CPU picture, and paying them back.
- The `Picture` contract between decoders and the layer, and the per-session GPU picture.
- The hardware decoders of Windows and macOS, the no-read-back mode of the Linux decoder, and the import of their surfaces.
- The choice of the picture path, its failure handling and its line in the session's details.
- `measurements.md` and `validation.md` of this spec.

### Out of Boundary
- `CodecPolicy`, the per-host Graphics setting and the decoder download (`rdp-terminal-graphics`).
- The native layer's attachment, geometry, presentation and its fallback decision (`rdp-native-renderer`); this spec only adds what the render thread draws.
- Upstream's compositor, cache and capability exchange.
- RGBA frames of other codecs: `SharedFrame`'s damage path keeps its behavior and its protection tests.

### Allowed Dependencies
- `ironrdp-egfx`, `ironrdp-graphics`, `ironrdp-session`, `ironrdp-dvc` at their pinned versions, public API only.
- `wgpu` and `wgpu-hal`; `windows`; `objc2` and its framework crates (new: VideoToolbox, CoreVideo, CoreMedia, Metal, IOSurface); GStreamer through the existing run-time FFI.
- Direction: `renderer` (picture, region, converter, import) ← `rdp::h264` (decoders) ← `rdp::egfx` (tap) ← `rdp::session`. `renderer` never imports from `rdp`.
- Not allowed: a second H.264 decoder compiled in or bundled; protocol parsing that upstream's types do not do; `unsafe` outside `renderer/import/` and the platform decoder modules.

### Revalidation Triggers
- A version change of any `ironrdp-*` crate (the tap relies on `composite_graphics_pipeline`, ZGFX wrapping and the PDU types). To re-check by hand on each change, because the compiler does not: the variants of `GfxPdu` (non-exhaustive upstream) against `held.rs`; that the tap's handler wrapper passes on every handler callback (22 in 0.5.0); that upstream calls `decoder.reset()` exactly where it clears its AVC444 frames; the private logic of `ActiveStage` that the session's drain copies.
- A wgpu upgrade (import functions, plane views).
- A change of `SharedFrame`'s update contract or of how the render thread chooses the session to present.
- A new reader of the session's CPU picture (it must pay back the held region first).
- A new graphics command upstream that reads or writes surfaces.
- Graphics carried over a UDP tunnel (`ActiveStage::process_dvc_tunnel`, Soft-Sync): the session's drain covers only the TCP path, which is the only one 1-1 uses today.

## Architecture

### Existing Architecture Analysis
- The graphics channel is one upstream `GraphicsPipelineClient` with 1-1's handler and decoder (`rdp/egfx.rs:174`). `ActiveStage` drains it into the session's `DecodedImage`; `present_image_update` copies damage into `SharedFrame` or into IPC packets (`rdp/session.rs:784`).
- The render thread shows one session from one picture texture and uploads RGBA damage (`renderer/gpu.rs:384`, `515`). `YuvConverter` and `FrameSource::Yuv420` exist, are exact against upstream, and are unused.
- Decoders are chosen per connection by `graphics_in_force` and handed over as `Box<dyn H264Decoder>` (`rdp/h264/connection.rs:97`).
- Upstream documents the placement used here: a processor of the application under the graphics channel's name that forwards to the pipeline, with `composite_graphics_pipeline` called by the application (`ironrdp-session` `active_stage.rs:1156`).

### Architecture Pattern & Boundary Map

```mermaid
graph TB
    Host[Graphics channel] --> Tap[GfxTap]
    Tap -->|other PDUs unchanged| Up[Upstream client and compositor]
    Tap -->|H264 bytes| Dec[PictureDecoder]
    Dec -->|Picture| Tap
    Tap -->|PictureOps and held region| SF[SharedFrame]
    Up -->|RGBA regions| Img[DecodedImage]
    Img -->|damage| SF
    SF --> RT[Render thread]
    RT -->|planes or imported surface| Conv[YuvConverter and Avc444]
    Conv --> GP[Session GPU picture]
    RT -->|RGBA damage outside held region| GP
    GP --> Layer[Native layer]
    RT -->|read back held pixels| Tap
    Tap -->|uncompressed update| Up
```

- **Pattern**: a tap in front of the upstream pipeline, plus a debt register (the held region) between the GPU picture and the CPU picture.
- **Two modes per update, one decoder per connection.** The tap decodes every H.264 update of the connection, so the decoder's state never splits. What follows the decoding is chosen per update: *GPU* (a `PictureOp` to the layer, the rectangles join the held region) or *CPU* (planes are converted with upstream's own functions and written into the upstream surface as an uncompressed update, which is today's result).
- **Why the result is right** (requirements 1.1–1.3): a pixel outside the held region was last written by upstream, and the CPU picture has it. A pixel inside was last written by an H.264 picture, and the pictures are drawn in arrival order, each clipped to its rectangles. The render thread uploads RGBA damage only outside the held region.
- **Steering compliance**: IronRDP stays the only RDP stack; `CodecPolicy` stays the single source of what is advertised; one actor per session; decoders load at run time or belong to the system.

### Technology Stack

| Layer | Choice / Version | Role in Feature | Notes |
|-------|------------------|-----------------|-------|
| Protocol | `ironrdp-egfx` =0.5.0, `ironrdp-graphics` =0.11.0, `ironrdp-session` =0.13.0 | PDU types, ZGFX, compositor, CPU reference conversions | Public API only |
| GPU | wgpu 31.0.1 since task 6.2 (step 1 was built on 24) | Conversion, per-session picture, read-back, surface import | Upgrade is its own task group |
| Windows decoder | Media Foundation H.264 decoder, D3D11, `windows` =0.62.2 | Step 2 | Probe first; system component |
| macOS decoder | VideoToolbox through `objc2-video-toolbox` | Step 2 | New dependencies, macOS only |
| Linux decoder | GStreamer `vah264dec` through the existing FFI, DMA-BUF output | Step 2 | GStreamer ≥ 1.24 for DMA-BUF; else step 1 |
| Frontend | `src/types.ts`, `src/lib/hud-format.ts` | One line in the session's details | No setting |

## File Structure Plan

### Directory Structure
```
src-tauri/src/
├── renderer/
│   ├── picture.rs            # Picture, DecoderSurface, PictureOp, View, PicturePath: the shared contract
│   ├── region.rs             # Region: disjoint rectangles with union, subtraction, intersection
│   ├── yuv.rs                # (modified) converter takes plane views and rectangles
│   ├── avc444.rs             # GPU state and passes for AVC444, mirrors upstream Yuv444Frame
│   ├── avc444.wgsl           # integer shader for the two views and the 4:4:4 conversion
│   ├── session_picture.rs    # per-session RGBA texture, drawing PictureOps, read-back
│   ├── import.rs             # import(device, surface) -> ImportedPlanes, cfg per platform
│   └── import/
│       ├── dx12.rs           # shared NV12 handle -> plane views (Windows)
│       ├── metal.rs          # IOSurface planes -> two textures (macOS)
│       └── vulkan.rs         # DMA-BUF -> plane views (Linux)
├── rdp/
│   ├── egfx/
│   │   ├── tap.rs            # GfxTap: DvcProcessor in front of the upstream client
│   │   └── held.rs           # per-surface held regions, eligibility, paying back
│   └── h264/
│       ├── picture.rs        # PictureDecoder trait, PlanesDecoder adapter, choose_picture_path
│       ├── media_foundation.rs  # Windows hardware decoder
│       └── video_toolbox.rs     # macOS hardware decoder
probes/
├── windows-mf-h264/          # one picture per access unit, shared handle into D3D12, D3D12-aware check
└── macos-vt-h264/            # synchronous decode, IOSurface planes into Metal
.kiro/specs/rdp-h264-zero-copy/
├── measurements.md           # requirement 9
└── validation.md             # requirement 10
```

### Modified Files
- `src-tauri/src/rdp/egfx.rs` — installs the tap in place of the client when the picture path asks for it; declares `mod tap; mod held;`.
- `src-tauri/src/rdp/session.rs` — when the tap is installed, calls `composite_graphics_pipeline` after each `ActiveStage::process` and presents the result; pays back the held region in `use_canvas`. As built in task 3.8: the pay-back runs in the `UseCanvas` branch before `use_canvas`; `session/repaint.rs` (new) bounds the requests to the host, `rdp/egfx/tap/canvas.rs` (new) paints paid-back pixels into the image, `rdp/idle_preview.rs` gains `repaint`.
- `src-tauri/src/rdp/h264/connection.rs` — `GraphicsInForce` carries the picture decoder and the `PicturePath`; `find_decoder` tries the hardware decoder of the platform first.
- `src-tauri/src/rdp/h264/gstreamer.rs` — a second output mode that negotiates DMA-BUF and returns surfaces.
- `src-tauri/src/rdp/codec_policy.rs` — `GraphicsObservation` gains `picture_path` and `picture_path_reason`.
- `src-tauri/src/rdp/session/summary.rs` — pictures per path, read-backs, time from received data to presented picture.
- `src-tauri/src/renderer/shared_frame.rs` — `push_pictures`, `take_update`, `read_back`; the RGBA damage API is unchanged.
- `src-tauri/src/renderer/gpu.rs` — processes pictures of every native session, presents the visible session's picture, serves read-backs; removes the dead `upload_source`.
- `src-tauri/src/renderer/display_path.rs` — publishes the render adapter's identity for the decoders.
- `src-tauri/Cargo.toml` — macOS framework crates; `windows` features for Media Foundation and D3D11; later the wgpu version.
- `src/types.ts`, `src/lib/hud-format.ts`, their tests — the picture path line.
- `docs/` (codec guide, architecture), `.kiro/steering/tech.md` — once a step is the default somewhere.

## System Flows

```mermaid
sequenceDiagram
    participant H as Host
    participant T as GfxTap
    participant U as Upstream client
    participant R as Render thread
    H->>T: WireToSurface1 AVC420 rects
    T->>T: decode, rects join held region
    T->>R: PictureOp
    R->>R: convert into session picture, clipped to rects
    H->>T: SurfaceToSurface reading a held area
    T->>R: read back held pixels
    R-->>T: RGBA rectangles
    T->>U: WireToSurface1 Uncompressed
    T->>T: held region emptied
    T->>U: SurfaceToSurface unchanged
```

- **A reader pays back first.** Readers are `SurfaceToSurface` and `SurfaceToCache` whose source touches the held region, `use_canvas`, and a surface that stops being eligible. The whole held region of the surface is paid back, not only the touched part: one mechanism, and readers are expected to be rare.
- **A writer shrinks the region.** Any forwarded update that writes a destination (`WireToSurface1` of another codec, `WireToSurface2`, `SolidFill`, `CacheToSurface`, the destination of `SurfaceToSurface`) is subtracted. `DeleteSurface`, `CreateSurface` and `ResetGraphics` empty it.
- **Eligible for the GPU mode**: the session has a GPU picture, the surface is mapped to the output without scaling and not to a window, and the read-back count of the session is below the limit. Otherwise the update takes the CPU mode.

## Requirements Traceability

| Requirement | Summary | Components | Interfaces | Flows |
|-------------|---------|------------|------------|-------|
| 1.1 | Same pixels, AVC420 and AVC444 | YuvConverter, Avc444, PictureDecoder | reference tests against upstream | — |
| 1.2 | Readers of an H.264 area | GfxTap, HeldRegions, SessionPicture | `read_back`, uncompressed update | sequence above |
| 1.3 | Overlap with other codecs | HeldRegions, render thread | `take_update` (damage, pictures, held) | boundary map |
| 1.4 | Fall back per case | HeldRegions eligibility, CPU mode | `Disposition` | — |
| 1.5 | Other readers of the picture | session `use_canvas`, IPC | pay back before reading | — |
| 2.1 | Conversion on the GPU | GfxTap, SessionPicture, YuvConverter | `PictureOp` | boundary map |
| 2.2 | Every decoder, three systems | PlanesDecoder | `PictureDecoder` | — |
| 2.3 | AVC420 and AVC444 | Avc444 | `View` | — |
| 2.4 | Canvas keeps today's path | `choose_picture_path` | tap not installed | — |
| 3.1 | Hardware decoder, no copy to memory | platform decoders, import | `DecoderSurface`, `import` | — |
| 3.2 | Windows, Linux, macOS | `media_foundation`, `gstreamer`, `video_toolbox` | same | — |
| 3.3 | System decoders only | `media_foundation`, `video_toolbox` | — | — |
| 3.4 | No hardware decoder or none free | `find_decoder` | falls to `PlanesDecoder` | — |
| 3.5 | Surface unusable by the layer's GPU | render thread, tap | `DecoderSurface::download`, `PictureOutput` | — |
| 3.6 | Every picture returned, equal to Cisco | platform decoders | probe and stream test | — |
| 4.1 | Order of paths | `choose_picture_path` | `PicturePath` | — |
| 4.2 | No setting | — | — | — |
| 4.3 | Environment variable | `choose_picture_path` | `ONE_ONE_H264_PICTURE` | — |
| 4.4 | Codec asked for is unchanged | `graphics_in_force` | path chosen after the policy | — |
| 5.1 | Start failure | `find_decoder`, `choose_picture_path` | next path | — |
| 5.2 | Failure while running | tap, render thread, session | see Error Handling | — |
| 5.3 | Fallback to the canvas | session `use_canvas`, SessionPicture | `read_back` | — |
| 5.4 | Reason in the details | `GraphicsObservation` | `picture_path_reason` | — |
| 6.1 | Decoder and path in the details | `GraphicsObservation`, `hud-format.ts` | `picturePath` | — |
| 6.2 | Codec still named | tap | reports the codec to the handler's policy | — |
| 7.1 | Step 1 identical everywhere | renderer modules without `cfg` | — | — |
| 7.2 | Platform without step 2 runs step 1 | `find_decoder` | — | — |
| 7.3 | One platform does not change another | `cfg` modules behind `PictureDecoder` and `import` | — | — |
| 7.4 | Same choice, failures, details | `choose_picture_path`, tap | — | — |
| 8.1 | No fork | GfxTap | public API only | — |
| 8.2 | Proposal upstream | upstream task | claim hook, pre-read hook | — |
| 8.3 | Wait for a release where needed | — | nothing here needs one | — |
| 9.1 | Baseline first | `summary.rs`, scripts | `measurements.md` | — |
| 9.2 | Repeat per step and platform | same | same | — |
| 9.3 | Default only if better | `choose_picture_path` defaults | per-platform constant | — |
| 9.4 | Otherwise today's path stays | same | same | — |
| 10.1 | Real hosts per platform | — | `validation.md` | — |
| 10.2 | Sessions, resize, reconnect, scale, failure | — | `validation.md` | — |
| 10.3 | Record what was not checked | — | `validation.md` | — |

## Components and Interfaces

| Component | Layer | Intent | Req Coverage | Key Dependencies | Contracts |
|-----------|-------|--------|--------------|------------------|-----------|
| Picture contract | renderer | What a decoder yields and the layer takes | 2.2, 3.1, 7.1 | — | Service |
| Region | renderer | Rectangle set arithmetic | 1.2, 1.3 | — | Service |
| SessionPicture | renderer | Per-session GPU picture, drawing, read-back | 1.2, 1.3, 2.1, 5.3 | YuvConverter (P0), import (P1) | Service, State |
| Avc444 | renderer | The two AVC444 views on the GPU | 1.1, 2.3 | SessionPicture (P0) | State |
| import | renderer, per platform | A decoder surface as two plane views | 3.1, 3.5, 7.3 | wgpu-hal (P0) | Service |
| PictureDecoder | rdp::h264 | One picture per access unit | 2.2, 3.1–3.6 | upstream `H264Decoder` (P0) | Service |
| GfxTap | rdp::egfx | Takes H.264 updates, forwards the rest | 1.2–1.4, 2.1, 6.2, 8.1 | upstream client (P0), PictureDecoder (P0) | Service, State |
| HeldRegions | rdp::egfx | The debt register and eligibility | 1.2–1.5 | Region (P0) | State |
| Picture path | rdp::h264 | Choice, reasons, details | 4.1–4.4, 5.1, 5.4, 6.1, 9.3 | display path (P0) | Service |

### renderer

#### Picture contract (`renderer/picture.rs`)

```rust
/// A decoded H.264 picture, 4:2:0.
pub enum Picture {
    /// Planes in main memory (software decoder, hardware decoder with read-back).
    Planes(YuvFrame),
    /// A surface of a hardware decoder; alive until dropped.
    Surface(Box<dyn DecoderSurface>),
}

pub trait DecoderSurface: Send + fmt::Debug {
    fn handle(&self) -> &SurfaceHandle;
    fn visible_size(&self) -> PictureSize;
    fn matrix(&self) -> YuvMatrix;
    /// Copies the picture to main memory; used when the layer cannot import it.
    fn download(&self) -> Result<YuvFrame, PictureError>;
}

pub enum SurfaceHandle {
    #[cfg(windows)] SharedNv12(dx12::SharedNv12),
    #[cfg(target_os = "macos")] IoSurface(metal::IoSurfaceNv12),
    #[cfg(target_os = "linux")] DmaBuf(vulkan::DmaBufNv12),
}

/// What an H.264 picture is for.
pub enum View { Avc420, Avc444Main, Avc444Auxiliary(Avc444Layout) }

/// One picture for some rectangles of the session's output.
pub struct PictureOp {
    pub picture: Arc<Picture>,
    pub view: View,
    pub surface_origin: OutputPoint,   // where the surface sits in the output
    pub rects: Vec<SurfaceRect>,       // region rectangles, in surface coordinates
}

/// How H.264 pictures of a session reach the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum PicturePath { NoCopy, GpuConversion, CpuConversion }
```

- `YuvFrame` and `YuvMatrix` are the existing types of `yuv.rs`; `FrameSource` is removed (its one variant with a user is `Rgba`).
- `SurfaceRect`, `OutputPoint` and `PictureSize` are newtypes, so surface and output coordinates cannot be mixed.
- Invariant: a `Picture` is immutable; dropping the last `Arc` returns a decoder surface to its pool.
- As built in task 4.2, replacing `View` and the struct above: `PictureOp` is an enum. `Avc420(Avc420Op)` is the struct above without `view`. `Avc444(Avc444Op)` carries both views of one update, because conversion must come after both are applied: `surface_id`, the surface's size and origin, `start: Avc444Start { Kept, New, Restored(Arc<Yuv444Frame>) }`, `main: Option<Avc444View>` and `auxiliary: Option<(Avc444Layout, Avc444View)>`, where a view is a picture (planes or a decoder surface) with its rectangles. `Avc444Dropped(Avc444Release { Surfaces(..), Every })` ends 4:4:4 pictures on the render side where upstream drops its frames. The frame store's queue counts pictures, not operations (16 pictures are 8 updates with both views).
- As built in task 7.1: `DecoderSurface` is `Send + Sync` (an `Arc<Picture>` sits in the frame store's queue and is shared between threads). `handle()` returns `Option<&SurfaceHandle>`: `None`, and with it `ImportError::NoHandle`, exists for the stand-ins of tests; every hardware decoder gives a handle. `download()` must give planes of exactly `visible_size()` in `matrix()`; `checked_download` turns anything else into a failed download (`PictureError::NotAsAnnounced`). A surface is dropped on the render thread and can outlive its decoder, so it keeps alive what it needs.
- As built in task 7.1, the Windows handle (from the probe of 8.1, D3D11 route): `SharedNv12 { texture: Arc<SharedTexture>, ready: FencePoint }`. A `SharedTexture` is a pool texture of the decoder: an owned NT handle, a `SharedId` unique in the process (so the import opens each pool texture once) and an even size (NV12; an odd visible size gets the even size above, and the visible size travels with the surface). A `FencePoint` is a shared fence and the value the render side waits for before the submit that samples: without it the render side read stale content. Open until 8.2 and 8.3: how the decoder learns that the render side has finished with a pool texture; the drop of the surface means "submitted", not "done". macOS: `IoSurfaceNv12` (a retained IOSurface). Linux: `DmaBufNv12` (an owned descriptor, offset and stride per plane, the modifier, the coded size).

#### Region (`renderer/region.rs`)

```rust
pub struct Region { /* disjoint rectangles */ }
impl Region {
    pub fn is_empty(&self) -> bool;
    pub fn add(&mut self, rect: SurfaceRect);
    pub fn subtract(&mut self, rect: SurfaceRect);
    pub fn intersects(&self, rect: SurfaceRect) -> bool;
    pub fn rects(&self) -> &[SurfaceRect];
    /// The parts of `rect` that are not in the region.
    pub fn outside(&self, rect: SurfaceRect) -> Vec<SurfaceRect>;
}
```

- Adopt `ironrdp_graphics::rectangle_processing::Region` instead if it offers subtraction; decided in the first task that needs it.
- Property tests: after any sequence of `add` and `subtract`, membership of every pixel of a small grid equals a bitmap model.

#### SessionPicture (`renderer/session_picture.rs`, with `shared_frame.rs` and `gpu.rs`)

| Field | Detail |
|-------|--------|
| Intent | The complete picture of one H.264 session on the GPU |
| Requirements | 1.2, 1.3, 2.1, 5.3 |

**Responsibilities & Constraints**
- Created when the first `PictureOp` of a session arrives; from then on the session's RGBA damage is uploaded into it instead of the shared texture.
- Pictures are drawn in arrival order, each through a scissor per rectangle. RGBA damage is uploaded for `held.outside(damage)` only.
- The render thread processes the pictures of every native session and presents the visible one, so no decoder surface waits on a hidden session.
- A surface drawn from its download is converted and released in the same pass. As built in task 8.3: an imported surface is kept until the GPU has read it (it is moved into `queue.on_submitted_work_done` of the conversion's submit) and released then, or when the device or the layer goes; while pictures are held the device is polled at the start of each pass, and a poll that fails ends the layer (`PassFailure::Release`).
- As built in task 8.3 (Windows, DX12): `Importer` (one per layer device, in `Frames`) holds `Opened`, whose `import` opens the decoder's shared NV12 texture on the layer's D3D12 device, checks it (2D, NV12, the announced size, one layer, mip and sample, simultaneous access, shader reads allowed), wraps it as a wgpu texture with an R8 and an RG8 view, and stages a wait on the decoder's fence with `wgpu::hal::dx12::Queue::add_wait_fence`; the conversion's submit, or any earlier one on the same queue, carries the wait. Opened textures are cached by `SharedId`, hold the decoder's texture weakly, at most 64, least recently used out first; opened fences live as long as their decoder object. Every raw D3D12 object kept outside wgpu holds wgpu's device and drops it after itself, or d3d12.dll is unloaded under it. A fence whose value has not moved for 2 s while a submit waits for it is waited for 1 s more and then set from the CPU, also when the layer ends; later imports of that decoder fail (`ImportError::FenceStalled`). The layer's device asks for NV12 textures where the adapter offers them, on every path. The import errors of Windows: `NotDx12`, `NotOpened`, `WrongTexture`, `NoNv12`, `Refused`, `DecoderRemoved`, `FenceStalled`.

##### Service Interface (session side, on `SharedFrame`)
```rust
// As built in task 3.3: the push is on the write guard, so damage, pictures and held
// region of one graphics frame are written in one locked section. The held region is in
// output coordinates (`OutputRegion`). The queue is bounded (16 pictures, about 64 MiB):
// a push goes through whole or hands everything back, and the writer asks first with
// `SharedFrame::has_room_for`. `Update` also carries the receipt time of task 1.3.
impl WriteGuard<'_> {
    pub fn push_pictures(&mut self, ops: Vec<PictureOp>, held: OutputRegion) -> Result<(), QueueFull>;
}
impl SharedFrame {
    /// The pixels of `region` as shown, RGBA. Blocks until the render thread answers.
    /// As built in task 3.5: the region is in output coordinates; one request at a time
    /// per session; never call it while a `WriteGuard` of the same frame is alive.
    pub fn read_back(&self, region: &OutputRegion, wait: Duration) -> Result<Vec<RectPixels>, ReadBackError>;
}
// render side
pub(super) struct Update { pub damage: Option<Damage>, pub pictures: Vec<PictureOp>, pub held: Region }
impl SharedFrame { pub(super) fn take_update(&self) -> Update; }

pub enum ReadBackError { NoRenderer, NoPicture, TimedOut, Gpu(String) }
// NoPicture (task 3.5): the render thread answered, but nothing was ever drawn on the GPU
// for this session. A device lost during a read-back answers Gpu and ends the layer.
```
- Preconditions: `push_pictures` is called with the held region as it stands after the same graphics frame's damage was written.
- Postconditions: `read_back` returns pixels that include every picture pushed before the call.
- Invariant: `take_damage` and `take_full` keep their behavior for sessions without pictures (protection tests unchanged).

**Implementation Notes**
- Validation: GPU tests compare the session picture with a CPU model for interleaved RGBA and picture updates; they skip without a GPU, as `yuv.rs` does.
- Risk: `read_back` blocks the session's thread; the wait is bounded and counted.

#### Avc444 (`renderer/avc444.rs`, `avc444.wgsl`)
- Mirrors upstream's `Yuv444Frame`: per surface a 4:4:4 state on the GPU, `apply_main_view`, `apply_auxiliary_view` for both layouts, conversion of rectangles with the reverse filter. Integer arithmetic on loaded texels only.
- The reference is upstream's public `Yuv444Frame`: the test feeds the same views to both and compares every pixel.
- Until this test passes, AVC444 updates take the CPU mode (requirement 1.4), which uses `Yuv444Frame` itself.
- As built in task 4.1: `Avc444State` is one `Rgba8Uint` texture per surface, padded to 16-pixel blocks, Y in red, U in green, V in blue, started at (0, 128, 128); 33 MB at 4K. `Avc444Converter::apply` takes one update with both views (`Avc444Update { main, auxiliary }`, each `ViewPlanes::Memory` or `ViewPlanes::Gpu`): one submit, a pass that writes the main view and then the auxiliary view over the update's rectangles, and a pass that converts all rectangles of both views with the reverse filter. `avc444/areas.rs` holds upstream's rectangle arithmetic; `avc444/hand_over.rs` moves the picture to upstream's frame (`Avc444State::upstream_frame` from the texels) and back (`Avc444Converter::restore`), both exact. A view's visible size must be the one upstream's frame gets on the CPU, or rows of the last macroblock row differ.
- As built in task 4.2: `SessionPicture` keeps one state per surface and applies one `apply` per update; imports of both pictures come before it, and both are held until read. The tap sends the tap's own frame as `Restored` when a surface's pictures move to the GPU, and takes the picture back through a state read-back (`SharedFrame::read_back_avc444`) with a replay of the operations not yet drawn when an update is declined or the tap leaves the GPU. A take-back that cannot read starts the CPU picture from the shown pixels (`Yuv444Frame::from_rgba`), reports the surface so the host is asked to repaint, and keeps reporting chroma-only updates there until main views have covered it. States cost at least 64 KiB each in the tap's account, at most 256 MiB and 1024 of them; beyond that the connection leaves the GPU (`GpuExit::Avc444Budget`). One decoder decodes both views, as upstream does: the pictures alternate in one stream, and the Windows decoder gives one picture per access unit for it, equal to Cisco's. The hardware decoder is searched for AVC444 as for AVC420; without the override AVC444 stays on the CPU.

#### import (`renderer/import.rs`, `import/{dx12,metal,vulkan}.rs`)
```rust
pub struct ImportedPlanes { pub luma: wgpu::TextureView, pub chroma: wgpu::TextureView /* + what keeps them valid */ }
pub fn import(device: &wgpu::Device, surface: &dyn DecoderSurface) -> Result<ImportedPlanes, ImportError>;
```
- One function, three `cfg` bodies. All `unsafe` of the layer side lives here, each block with a `// SAFETY:` comment naming the invariant (the handle's lifetime, the texture's format and size, the state it is in).
- `yuv.rs` gains `convert_views(luma, chroma, …)`; planes in memory are uploaded to two textures and take the same call.
- On `Err`, the render thread calls `download()`, converts the planes, and reports the failure once; the tap then asks the decoder for planes (requirement 3.5).
- As built in task 7.1: `import(device, queue, surface)` also takes the queue (the fence wait on DX12 and the acquire from a foreign queue family on Vulkan are queue operations); the render thread holds it as a function pointer, which tests replace. `ImportedPlanes::new(luma, chroma, visible)` checks the texture behind each view against the visible size, since the converter cannot. `ImportError` is `NoHandle`, `NotSupported` (every platform's answer until 8.3, 9.3 and 10.2) or `TooSmall`. An import is never called for a surface whose rectangles clip to nothing, so what an import stages on the queue always rides on the submit that samples the picture.
- As built in task 7.1, on `SharedFrame`: `record_import_failure` keeps the first failed import for the life of the store, which is the life of the session, and says once that it is the first (the one warning logged); `import_failure()` reads it at any time without consuming it, so a connection made after a reconnect learns of it too. `note_lost_pixels` and `take_lost_pixels` carry the area of pictures that could not be drawn (one rectangle around all of them, and a count) to the session, which asks the host with the tap's unpaid reports. `let_go` is called when the layer falls back, when the renderer ends and when a store is replaced: queued pictures are dropped, a pending read-back ends with "no renderer", `has_room_for` answers no from then on, and a later push drops its pictures and keeps the held region.

### rdp::h264

#### PictureDecoder (`rdp/h264/picture.rs`)
```rust
pub trait PictureDecoder: Send {
    /// One picture for one access unit; never holds a picture back.
    fn decode(&mut self, access_unit: &[u8]) -> DecoderResult<Picture>;
    fn name(&self) -> &str;
    fn output(&self) -> PictureOutput;
    /// Asks for planes from now on; a decoder that only has planes ignores it.
    fn use_planes(&mut self);
    /// As upstream's `H264Decoder`: the tap calls it when the graphics channel
    /// starts, before H.264 is advertised.
    fn wait_until_ready(&mut self) -> bool;
    /// As upstream's: the tap calls it on a graphics reset.
    fn reset(&mut self);
}
pub enum PictureOutput { Planes, Surfaces }

/// Any upstream decoder as a picture decoder.
pub struct PlanesDecoder { /* Box<dyn H264Decoder>, name */ }
```
- `PlanesDecoder` wraps what `find_decoder` returns today (Cisco, VA-API with read-back) and copies `Yuv420Frame`'s rows into a `YuvFrame`. This is all of step 1's decoder side, for every platform (requirements 2.2, 7.1).
- `DecoderResult` and `DecoderError` are upstream's.
- Platform decoders, each created for the render adapter published by `display_path`:
  - **Windows** `media_foundation.rs`: the system's H.264 decoder in low-latency mode on a D3D11 device of that adapter; each output slice is copied on the GPU, both planes, into a pooled NV12 texture with a shareable handle. `download` maps that texture.
  - **macOS** `video_toolbox.rs`: a synchronous decompression session with IOSurface-backed NV12 output; parameter sets come from the existing `sps` parser.
  - **Linux** `gstreamer.rs`: the existing pipeline with DMA-BUF caps when GStreamer offers them; the buffer is kept until the surface is dropped.
- A decoder that cannot be created (no hardware decoder, none free, wrong adapter) is not an error of the connection: `find_decoder` goes on to the next (requirements 3.4, 5.1).
- As built in task 7.2: `use_planes(&mut self) -> PictureOutput` switches a decoder to planes for good and answers what it hands over from then on; a hardware decoder should answer `Planes` (it downloads itself), or every later picture is imported in vain and downloaded on the render thread. The search is `graphics_in_force_with(host, hardware, find_decoder, conditions)` and yields `DecoderInForce::{Ready, Hardware}`. Each platform has one hook with the same signature, `hardware_decoder(RenderAdapter) -> Result<Box<dyn PictureDecoder>, NotAvailable>` (`media_foundation.rs`, `video_toolbox.rs`, `gstreamer.rs` with the `vaapi` feature), reached through `rdp/h264/hardware.rs`; all three answer "not available" until 8.2, 9.2 and 10.1.
- As built in task 7.2, the render adapter: the render thread publishes it once the layer has its device, and takes it back when the layer falls back or the renderer ends. `RenderAdapter` is `NotYet`, `Unnamed`, or on Windows `Luid` (read through the hal; wgpu's adapter info has no LUID). On macOS and Linux it is always `Unnamed` until 9.2 and 10.1 say what names the adapter there. A connection that starts before the layer has its device sees `NotYet` and gets no hardware decoder; a reconnect asks again.

#### Picture path (`rdp/h264/picture.rs`, `connection.rs`)
```rust
pub struct PictureChoice { pub path: PicturePath, pub reason: PictureReason }
pub fn choose_picture_path(facts: &PictureFacts) -> PictureChoice;
```
- `PictureFacts`: display path in force, the H.264 codec in force (AVC420 or AVC444), the decoder's `PictureOutput`, the platform's defaults, the override from `ONE_ONE_H264_PICTURE`. Its values: `cpu` (today's path), `convert` (step 1 without step 2), `nocopy` (step 2, then step 1, whatever the defaults say). Unset, the measured defaults decide.
- Order: `NoCopy`, `GpuConversion`, `CpuConversion` (requirement 4.1). `CpuConversion` means the tap is not installed and the upstream client runs as today (2.4).
- The defaults are constants per platform, per step and per codec, all `CpuConversion` until `measurements.md` qualifies that combination (9.3, 9.4). AVC420 can become a default before AVC444 is measured (maintainer, 5 December 2026).
- The choice is made after `graphics_in_force`; it reads the policy and never changes it (4.4).
- `PictureReason` is an enum with `Display`, as `display_path::Reason` is; it fills `picture_path_reason` (5.4).
- As built in task 7.2: one rule says when the hardware decoder is tried, `PictureConditions::hardware_search(codec)`: only where `choose_picture_path` would give "no copy" for a decoder of surfaces, and only with AVC420 (AVC444 waits for task 4.2), a frame store and an adapter that is known. `PictureFacts` also carries whether an import has failed for this session (`Imports`, read from the frame store): then surfaces count as planes, the reason is `PictureReason::ImportFailed`, and a connection made after it uses today's decoder (requirement 3.5). The tap reads the store's import failure when the channel starts and at each graphics frame end; from the first access unit after that the decoder gives planes, the path in effect is "conversion on the GPU" with that reason, and surfaces decoded before it are drawn from their download. An update of a surface decoder that the GPU cannot take downloads the surface for the CPU mode; leaving the GPU asks the decoder for planes. Graphics frames whose pictures were surfaces count under "no copy".
- As built in task 8.2 (Windows): `media_foundation::hardware_decoder(RenderAdapter)` makes a D3D11 device on the adapter of the given LUID and the system's H.264 decoder on it, in low-latency mode, and refuses a decoder that is asynchronous, not accelerated or without that mode. Each picture is copied into an NV12 texture of a pool (`SHARED | SHARED_NTHANDLE`), followed by a signal of the decoder's one shared fence and a flush; the surface carries `SharedNv12 { texture, ready }`, returns its texture to the pool when dropped, and downloads through a staging texture on the decoder's device. The decoder's own surfaces are never shared. Limits: 8 decoders per process, 20 textures per pool, one pool per visible size. Planes and surfaces are NV12 in `Bt709FullRdpegfx`. COM: the process's multithreaded apartment, entered once with `CoIncrementMTAUsage`; threads in a single-threaded apartment are refused. `mfplat.dll` is loaded at run time, never imported, so the app starts where Media Foundation is absent. The reasons for "not available" are the cases of `media_foundation::Unavailable`, carried by `NotAvailable::MediaFoundation`.
- As built in task 7.3 and with the Windows default (8 December 2026, `f31c0b3` and its fix round): `PictureDefaults::of(platform)` is `NO_COPY` on Windows and `TODAY` everywhere else. On Windows no copy is a default for AVC420 and for AVC444, and conversion on the GPU is not one: where the hardware decoder cannot be had, the pictures are converted on the CPU as before, and a failed import makes the tap leave the GPU. The override `ONE_ONE_H264_PICTURE` is read once per connection, in `PictureConditions::for_connection`: `cpu` is the off switch (no hardware decoder is made and the tap is not installed), `convert` and `nocopy` are as before, empty, unset or ASCII whitespace only means the defaults, and any other value means `cpu`, with a warning in the log, so that `off`, `0` or `software` cannot switch the hardware path on, and a value that is not text, or holds any other space, cannot either. macOS and Linux keep their defaults. What changed on every platform is that last rule: an unknown value now means `cpu`, and the details then give that path's reason ("chosen with ONE_ONE_H264_PICTURE").
- As built in task 7.3, the host condition: `PictureConditions` carries `HostDecoder`, `Usable` or `FailedEarlier`. The session's connect function reads it for every attempt from the session manager's `FailedHosts`, by the host's name trimmed and in lower case (the case it was entered in does not matter) and its port. `hardware_search` then does not try the decoder (`Skipped::FailedOnHost`, "the hardware decoder failed earlier on this host"), and the connection takes the next decoder with that reason in the details. The marks last until the app restarts. The connect function is `connect_through(…, attempt)`, which reads the mark and leaves the attempt to `attempt`; the session tests stand in for the attempt only, so the mark is read in them as in production. The answer is passed on through the production attempt and the connection to the decoder search, which decides on it; for tests the search keeps what it was last told on its thread (`picture::search_told`), so that a test covers every line before it.
- As built in task 7.3, the reasons (requirement 5.4): `PictureReason::NoHardwareDecoder(HardwareAbsent)` on a connection without the hardware decoder, which says whether it was not tried (`NotTried(Skipped)`: not chosen, no frame store, no adapter yet, failed on this host) or not made (`NotMade(NotAvailable)`, the platform's reason); `LeftGpu(GpuExit::ImportFailed(error))` on a session that leaves the GPU because the layer could not import; and on the connection after a hardware failure, "the hardware decoder failed earlier on this host". Where neither decoder is there, the connection offers no H.264 and the details say why both are missing (`NotOffered::Neither`), the software decoder's reason first and the hardware one last, so that the failure which led there is not lost.
- As built in task 7.3, what a failed import takes: with `nocopy` the decoder gives planes and the path is conversion on the GPU (task 7.2). Under the Windows default the tap asks to leave the GPU (`GpuExit::ImportFailed`) at the frame's end, leaves on the next message, pays back its held pixels, hands the 4:4:4 pictures of AVC444 back to the CPU as it leaves, and converts on the CPU from then on, with the reason.
- The decoder is made when the connection is made, after the TCP connection and before the capabilities are exchanged, not when the first H.264 update arrives. What is offered is fixed with the connection: H.264 is offered only with a decoder that is ready then. A decoder made later could only fail once pictures are already coming, and a stream cannot move to another decoder midway, which is the reason for the reconnect above. So a host that ends up sending no H.264 holds one of the 8 decoder seats and a D3D11 device for the connection's life. On Windows, every connection that tries the decoder with a seat free starts COM's multithreaded apartment for the process's life (and Media Foundation where it is installed), for every user with H.264 on the native layer and in the fallback cases among them too, also when the making then fails, as on Windows N. Where the search is skipped (`cpu` and `convert`, the canvas, a platform or codec without the default, an import of the frame store that failed before, a marked host, no frame store, no layer device yet) or no seat is free, nothing is started. (Confirmed by the maintainer on 9 December 2026.)

### rdp::egfx

#### GfxTap (`rdp/egfx/tap.rs`) and HeldRegions (`held.rs`)

| Field | Detail |
|-------|--------|
| Intent | Handle H.264 updates in 1-1, keep the CPU picture correct, forward everything else |
| Requirements | 1.2, 1.3, 1.4, 2.1, 6.2, 8.1 |

**Responsibilities & Constraints**
- Implements `DvcProcessor` under `ironrdp_egfx::CHANNEL_NAME` and owns the upstream `GraphicsPipelineClient`, which gets a stand-in decoder. The stand-in answers the capability filter, passes upstream's `wait_until_ready` and `reset` on to the real decoder at upstream's own call points, and is never asked to decode (amended in task 2.4).
- Per message: decompress (ZGFX), walk the PDUs with upstream's decoder, forward runs of untouched PDUs re-wrapped as uncompressed segments, return upstream's replies as its own.
- H.264 `WireToSurface1`: decode with the connection's `PictureDecoder`, then per update choose the GPU mode or the CPU mode (`Disposition`).
- Tracks per surface: size, mapping to the output, held region.
- The codec of each handled update reaches `CodecErrorPolicy` as AVC420 or AVC444: upstream labels the tap's writes "uncompressed", so the handler asks the tap (`UpdateCodec`) which codec they stand for (6.2).
- As built after the first real AVC444 session (8 December 2026, b1ca524): every reason an update is converted on the CPU is logged once per connection at INFO with the update's and the mode's numbers, counted, and named in the session's closing line; the layout commands (capabilities, reset, create, delete, map) and the first update of each codec are logged at INFO. A `MapSurfaceToScaledOutput` whose target is the surface's own size counts as a plain mapping (a Windows host maps this way at 1:1; upstream treats the plain mapping as the scaled one at the surface's size); a real scale stays on the CPU. The frame store takes the image's size also when pictures come without damage. Another surface on the output keeps an update on the CPU only where that surface is shown. A view may carry 2048 rectangles; touching ones are merged. Unchanged: an update that paints beyond the output (a surface larger than the output) is converted on the CPU.

##### Service Interface
```rust
impl GfxTap {
    // As built in tasks 2.4 and 3.7: the tap builds the upstream client itself, because
    // the stand-in decoder must be wired in at that point. Without a sink every update
    // takes the CPU mode.
    pub fn new(
        handler: impl FnOnce(UpdateCodec) -> Box<dyn GraphicsPipelineHandler>,
        decoder: Option<Box<dyn PictureDecoder>>,
        sink: Option<PictureSink>,
    ) -> Self;
    /// The upstream client, for `composite_graphics_pipeline`.
    pub fn pipeline_mut(&mut self) -> &mut GraphicsPipelineClient;
    /// The pictures and the held region of the graphics frames that ended since the
    /// last call, for the session's one write section per graphics frame.
    pub fn take_pictures(&mut self) -> Option<StorePictures>;
    /// The store refused that push: the tap leaves the GPU.
    pub fn pictures_refused(&mut self, refused: QueueFull) -> PduResult<()>;
    /// Pays back every held pixel; afterwards every update takes the CPU mode.
    /// Fails only when the pay-back cannot be written into upstream; pixels that
    /// could not be read back are reported by `take_unpaid`.
    pub fn leave_gpu(&mut self, why: GpuExit) -> PduResult<()>;
    /// Held pixels that never reached upstream's image, with the reason (task 3.8
    /// asks the host to send them again).
    pub fn take_unpaid(&mut self) -> Vec<Unpaid>;
    /// As built in task 3.8: paints the pixels paid back since the last frame's end
    /// into the image at once, for the switch to the canvas. What the paint could not
    /// put there is reported by `take_unpaid` as `Unpaid::Output`.
    pub fn paint_left(&mut self, image: &mut DecodedImage) -> SessionResult<()>;
}
enum Disposition { Gpu, Cpu }
```
- `PictureSink` is a weak reference to the session's `SharedFrame` plus the summary counters. A store that is gone makes the tap leave the GPU.
- As built in task 3.7, an AVC420 update takes the GPU only if all of these hold; otherwise it takes the CPU mode, which is exact: `HeldRegions` finds the surface eligible; the output size is known and equals the store's; no other surface overlaps it on the output; the planes pass upstream's checks with upstream's colour matrix; the picture starts at the surface's corner; the rectangles lie inside the output; the store has room for every picture of the graphics frame so far; the update has at most `MAX_UPDATE_RECTS` (64) region rectangles; holding it keeps the surface within `MAX_HELD_RECTS` (256) and the output within `MAX_OUTPUT_HELD_RECTS` (512) rectangles. Regions over a cap are paid back. The caps bound the cost of hostile rectangle counts on the session thread and the render thread; they are provisional until task 3.9.
- Hand-over is once per graphics frame (EndFrame), when upstream's compositor commits its output. A pay-back needed before that for a picture that has not reached the store converts that picture on the CPU (newest first) and removes it from the push; a picture already in the store is read back, waiting at most `READ_BACK_WAIT` (250 ms). After a read-back that timed out or failed on the GPU the store is not asked again.
- A surface that is deleted, re-created or moved to a window keeps its last pixels in upstream's image; its held pixels exist only in the store (orphans). They stay held until an update covers them, and are reported by `take_unpaid` when the tap leaves the GPU or when they pass their cap. A window mapping that upstream refuses leaves the surface on the output.
- As built in task 3.8: the session reaches these through `GraphicsDrain::leave_gpu(stage, image, why)`, which leaves the GPU and then paints (`paint_left`) even when the pay-back was refused, and `GraphicsDrain::take_unpaid(stage)`. An error of `leave_gpu` at the switch to the canvas is not fatal: the session logs it, switches, and asks the host. The paint is done by a painter client of upstream's compositor in tiles of 2,048 px (`rdp/egfx/tap/canvas.rs`).
- As built in task 3.8: the tap keeps at most `MAX_UNPAID` (16) reports of at most `MAX_UNPAID_RECTS` rectangles each. The orphans and the record of orphans already reported each stay within 256 rectangles between commands; a write or a join that would pass that gives the orphans up and reports them. Reported and unreported orphans are told apart only up to `ORPHAN_RECTS_TOLD_APART` (1,024) rectangles, so a pixel can be reported twice. A write that would cut a held region past `MAX_HELD_RECTS` pays the surface back before it is forwarded.
- A connection with AVC444 in force gets no sink until task 4.2. On an AVC420 connection an AVC444 update takes the CPU mode and counts as a writer. A graphics frame counts under "conversion on the GPU" only if every H.264 update of it took the GPU.
- Postcondition of every `process` call: for each surface, the upstream surface holds the true pixels outside the held region.
- Invariant: updates are decoded in arrival order by one decoder, whatever their disposition.

##### State Management
- State: `HashMap<SurfaceId, SurfaceState { size, mapping, held: Region }>`, the read-back count, `gpu_allowed: bool` set once by `leave_gpu`.
- Concurrency: the session's thread only. The render thread sees pictures and the held region through `SharedFrame`.

**Implementation Notes**
- Integration: `session.rs` calls `composite_graphics_pipeline(tap.pipeline_mut(), &mut image)` after each processed PDU and feeds `present_image_update` with the returned regions, which `ActiveStage` no longer reports for this channel.
- Validation: differential tests. The same PDU stream through (a) the upstream client alone, (b) the tap with every update in the CPU mode, (c) the tap in the GPU mode followed by `leave_gpu`, must give byte-equal `DecodedImage`s. Streams: the existing fake-decoder tests of `egfx.rs`, synthetic streams with overlapping codecs, surface copies and cache commands, and the spike's recorded streams.
- Risk: draining outside `ActiveStage` (reset handling, window updates); covered by (a) against (b) on streams without H.264.

## Error Handling

| Failure | Response | Requirement |
|---------|----------|-------------|
| Hardware decoder cannot be created | Next decoder; the connection proceeds. As built in task 7.2: not an error of the connection; the details give the reason ("no hardware decoder: …", or "hardware decoder not tried: …" when the search was skipped), logged once at INFO | 3.4, 5.1 |
| Import of a surface fails | `download()` for this picture, planes from then on; path becomes `GpuConversion` with a reason. As built in task 7.1: the failure is recorded once per session's frame store and stays readable. As built in task 7.3: where conversion on the GPU is not a default (Windows), the tap leaves the GPU for the CPU instead, with the reason, and hands AVC444's 4:4:4 pictures back as it leaves | 3.5, 5.2 |
| A surface's download fails or breaks its contract (task 7.1) | The picture is not drawn and the layer goes on; the area keeps its older pixels and stays held; the session asks the host to draw it again through the path of task 3.8 | 5.2 |
| The layer ends with pictures still queued (task 7.1) | Every frame store lets go: the pictures are dropped, so a decoder gets its surfaces back; their pixels come back through the tap's pay-back, which is answered "no renderer", and the host's repaint | 5.2, 5.3 |
| The Windows decoder's pool is full or a pool texture cannot be made (task 8.2) | That picture is handed over as planes; nothing blocks or fails; warning at the 1st, 2nd, 4th… time; after a failed texture the next 64 pictures needing a new one do not try | 3.4, 5.2 |
| The decoder's fence never reaches the value a submit waits for (task 8.3) | After 2 s without progress and 1 s more of waiting, the fence is set from the CPU and the queue goes on; that picture may show stale pixels; later imports fail, so the session goes on with planes. During those seconds nothing is drawn | 5.2 |
| Hardware decoder fails on an access unit | The stream cannot be resumed by another decoder mid-way: one automatic reconnect with the hardware decoder disabled for this host until the app restarts. As built in task 7.3: nothing of that message is shown, the picture stays as last presented, and the details say "The hardware H.264 decoder failed (…); reconnecting without it" while the session reconnects, on the reconnect overlay too. That reconnect is the session's own and does not depend on the automatic reconnect setting: it retries up to the attempt limit (5), as for a lost connection. A later failure on that session only drops the update, as any decoder's failure does | 5.2, 5.4 |
| Neither decoder is there on the connection after the hardware one failed | H.264 is not offered and the connection is Automatic, as today; the details say why both are missing, in one sentence with the hardware failure last | 3.4, 5.4 |
| Software decoder fails on an access unit | As today (upstream counts and drops the update) | — |
| Conversion or presentation fails | The native layer's existing failure path; each tap runs `leave_gpu` before the switch to the canvas. As built in task 3.8: the render thread is gone by then, so pixels held only on the GPU cannot be read back; the canvas gets what was paid back, and the host is asked for the rest as in the next row. No reconnect | 5.2, 5.3 |
| The user switches to the canvas (renderer answering) | `leave_gpu` reads everything back and paints it into the image before the switch; the canvas gets the complete picture | 5.2 |
| `read_back` fails (no device), a pay-back or the paint at the switch fails | The host is asked to send the picture again through the existing resume path (Suppress Output "Allow"; at most 8 requests per connection, 1 s apart, of which reports made while the tap is on the GPU use at most 7 and one is kept for leaving it; `rdp/session/repaint.rs`); the tap continues in the CPU mode; reason recorded. Whether each host answers the Allow is checked in task 3.9 | 5.3, 5.4 |
| Read-backs above the limit | `leave_gpu` for the session; reason recorded | 1.4 |

Errors are enums with `Display` (`PictureError`, `ImportError`, `ReadBackError`, `PictureReason`); nothing on these paths panics or unwraps. Every change of path is logged once with its reason and shown in the details.

## Testing Strategy

- **Unit**: `Region` against a bitmap model; `HeldRegions` for each command (writers shrink, readers pay back, reset empties); `choose_picture_path` for every combination of facts and override; `PlanesDecoder` against upstream's `to_rgba` for the same input.
- **Exactness (1.1)**: `convert_views` with rectangles against `Yuv420Frame::to_rgba`; `Avc444` against `Yuv444Frame` for both layouts, luma-only and chroma-only frames; odd sizes and rectangles at picture edges.
- **Differential (1.2–1.5, 8.1)**: the three-way comparison described under GfxTap.
- **Decoders (3.6)**: each hardware decoder returns one picture per access unit and matches Cisco's on the spike's streams (ignored without the streams, as `vaapi_returns_every_picture_and_matches_cisco`).
- **Failure injection (5.x)**: an import that fails, a decoder that fails, `ONE_ONE_RENDERER_FAIL_AFTER` with held pixels.
- **Frontend**: `hud-format` shows the path and its reason.
- **Per platform (10)**: Windows host and xrdp host; several sessions, resize, reconnect, a second scale, the injected layer failure; recorded in `validation.md`. Linux CI does not stand for Windows or macOS.
- Commands: `cargo nextest run`, `cargo test --doc`, `npx vitest run`; `cargo fmt --check` and `cargo clippy -- -D warnings` stay the gate.

## Performance & Measurement

- `summary.rs` logs per connection: H.264 pictures per path, read-backs, and the time from the received update to the presented picture (median and 95th percentile).
- CPU time per session comes from `scripts/windows/Measure-AppCpu.ps1` on Windows, the Linux profiler of `docs/profiling-linux.md`, and a per-second sampler on macOS.
- Workloads: typing, scrolling a long log, switching terminal tabs, switching windows (as `rdp-terminal-graphics` 1.2), a window drag, a playing video; AVC420 and AVC444; release builds; same resolution and host per comparison.
- Baseline first (9.1). The maintainer reads it before step 1 is built.

## Rust conventions (steering `tech.md`, "Rust style")

- States are enums, not flags: `Picture`, `View`, `PictureOutput`, `PicturePath`, `Disposition`. No `bool` parameters in the new signatures.
- Coordinates are newtypes per space; identifiers (`SurfaceId`) are not bare integers in new code.
- Failures are `Result` with enum errors that implement `Error` and `Display`; no `unwrap()` outside tests.
- `unsafe` is confined to `renderer/import/*` and the platform decoder modules, behind safe functions, with a `// SAFETY:` comment on each block.
- No trait where one function per platform does (`import`); one trait where several implementations exist (`PictureDecoder`, `DecoderSurface`).
- Dead code goes: `FrameSource` and `upload_source` are removed when their replacement lands.

## Stages

Each stage ends with tests and, from stage 2 on, a measurement. A later stage starts only when the one before is accepted.

1. **Baseline**: summary counters, the environment variable, the details line (always "conversion on the CPU"), `measurements.md` for today's path.
2. **Tap, CPU mode only**: no visible change; differential tests (a) against (b).
3. **Step 1, AVC420**: region, held regions, session picture, read-back; measured on the three systems.
4. **Step 1, AVC444**: the GPU combination; measured.
5. **Upstream proposal**: a hook to claim a `WireToSurface1` update and a way to supply pixels before a surface is read, with the measurements; adopting a release would shrink the tap.
6. **wgpu upgrade**: before any import code.
7. **Step 2, Windows**: probe, decoder, import; measured and validated.
8. **Step 2, macOS**: the same.
9. **Step 2, Linux**: the same.

Stages 7 to 9 depend only on the contracts of stage 3 and on stage 6, and do not touch each other's files.

## Decisions of the maintainer (5 December 2026)

- **A hardware decoder that fails while running**: one automatic reconnect with the hardware decoder disabled for that host until the app restarts. This is how requirement 5.2 is met for that failure.
- **Upstream**: the tap is built now, and the hook proposal goes upstream with the measurements.
- **wgpu**: upgraded after step 1 and before any import code. Done in task 6.2: 31.0.1.
- **Defaults**: per platform, step and codec.
- **No copy by default on Windows** (8 December 2026, once task 7.3 is built): without `ONE_ONE_H264_PICTURE` the system decoder is tried for AVC420 and AVC444; where it cannot be had, the connection is converted on the CPU as before, with the reason in the details. `ONE_ONE_H264_PICTURE=cpu` is the off switch. The measurements of tasks 3.9, 4.3 and 8.4 are not a condition for it.
- **Decisions of the implementer in the fix round of 8 December 2026**: an unknown value of `ONE_ONE_H264_PICTURE` means `cpu`, not the defaults; the reconnect overlay shows the cause of every reconnect on every platform (before: "Reconnecting..." only). Confirmed on 9 December 2026.

## Decisions of the maintainer (9 December 2026)

- **The Windows default stays as built**: no copy on every adapter on Windows, with `ONE_ONE_H264_PICTURE=cpu` as the way out, which any unknown value of the variable gives too. It has run on the AMD Radeon 890M only; Intel and NVIDIA were never seen. A setting in the UI stays barred (requirement 4.2).
- **The hardware decoder is made when the connection is made, not later**: what is offered is fixed with the connection, so H.264 is offered only with a decoder that is ready then (see Picture path).
- **Two findings of the tests are put down to the AMD driver** (the maintainer's assessment; AMD has not confirmed it): a process that stopped getting pictures after about a hundred decoders were made and dropped in it, and a rare access violation in test processes when several graphics devices are made and dropped at once (the app has one graphics device; the crash was not seen in the app). Neither was met in a real session. They are noted once for users in `docs/user-guide/known-issues.md` and are not investigated further.

## Open Questions

- **Device loss with held pixels**: whether both hosts resend the picture on the resume request is unverified.
- **Read-back frequency** on real hosts decides the limit of the eligibility rule; unknown until stage 3 runs.
- **One picture per access unit** from the Media Foundation and VideoToolbox decoders is expected for these streams and unproven; the probes decide.
