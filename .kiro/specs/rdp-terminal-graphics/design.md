# Terminal graphics defaults design

## Cache size

`CodecPolicy::egfx_caps()` sets `SMALL_CACHE` on every capability set today. Upstream `ironrdp-egfx` 0.5 derives the cache budget from the confirmed set (`CACHE_BYTES` 100 MB / `CACHE_SLOTS` 25,600 without the flag, 16 MB / 4,096 with it) and allocates entries only when the server stores them. For the measurement, `ONE_ONE_EGFX_CACHE=large` drops the flag; the default stays small until the numbers decide. If adopted, the flag is removed from the policy and the variable deleted.

Measurement uses the existing Transport RX/TX counters and the process's resident memory, on Windows and xrdp, 1920×1080 and 3180×1271, three runs each of: 60 s typing in a shell, scrolling 5,000 lines of a log in `less`, cycling ten terminal tabs, and switching between three windows. Results go to `measurements.md`.

## QOI and QOIZ

`ironrdp-session` 0.13 decodes `CODEC_ID_QOI` and `CODEC_ID_QOIZ` surface bits behind its `qoi` and `qoiz` features (adds `qoicoubeh` and `zstd-safe`). `CodecPolicy::fastpath_bitmap()` would list both in `BitmapCodecs`. They matter only when EGFX is not negotiated, so the first check is whether hypr_rdp negotiates EGFX at all; if it does, this requirement is dropped. Windows and xrdp must connect unchanged with the extra codec entries.

## Graphics setting (amendment, 5 December 2026)

### What the client can control

[MS-RDPEGFX] capability sets carry a version and flags, not a codec list. Every version includes ClearCodec (`ironrdp-egfx` `server.rs`: "ClearCodec is a mandatory lossless codec for all EGFX versions"), planar and uncompressed; which version a server pairs with RemoteFX Progressive is its own policy, and task 12 records what each value gets. The only codec flags are about H.264: `AVC420_ENABLED` in 8.1, `AVC_DISABLED` from 10.0. Without the graphics pipeline, the Bitmap Codecs capability set lists codecs by GUID (`ironrdp-pdu` `bitmap_codecs`: NSCodec, RemoteFX, Image RemoteFX, QOI, QOIZ), and the connector adds the Surface Commands set whenever that list is not empty (`ironrdp-connector` `connection_activation.rs:579`).

### Setting and advertisement

`HostProfile` gains `graphics: Automatic | Avc420 | Avc444 | RemoteFx` (serde camelCase, default `automatic`, so old hosts read as Automatic). `CodecPolicy` takes it and stays the only place that builds capabilities:

| Value | `support_dyn_vc_gfx_protocol` | EGFX sets | `BitmapCodecs` | Decoder handed to `GraphicsPipelineClient` |
|---|---|---|---|---|
| Automatic | yes | today's: 10.7, 10.6, 10.4 with `AVC_DISABLED \| SMALL_CACHE`, V8 | today's (QOI/QOIZ after task 4) | none |
| AVC420 | yes | 8.1 with `AVC420_ENABLED`, V8 | as Automatic | decoder returning RGBA or planes |
| AVC444 | yes | 10.7, 10.6, 10.4 without `AVC_DISABLED`, then 8.1 with `AVC420_ENABLED`, V8 | as Automatic | decoder with `supports_yuv420()` |
| RemoteFX | no | none | RemoteFX client container plus the lossless codecs | none |

AVC420 uses the 8.1 set because every 10.x set without `AVC_DISABLED` also promises AVC444, and upstream's `CodecCapabilities` reads it that way. Upstream already drops sets the decoder cannot honor (`client.rs` `start()`: no ready decoder, no AVC sets; no YUV planes, no AVC444 sets), so a missing decoder falls back to the H.264-free advertisement by itself; 1-1 reads the confirmed set and publishes "H.264 unavailable: decoder not installed" in the session's graphics details.

`ObservedCodec` treats AVC variants as supported when the connection's value advertised them and keeps them terminal otherwise (requirement 4.6). Codec 0x3 (RemoteFX) moves into the supported set for every value (requirement 8), since `GraphicsPipelineClient` decodes it (`client.rs:1096`).

Host profile wiring follows the existing pattern of `bulk_compression`: Rust `store/connections.rs`, `src/types.ts`, `src/lib/host-profile.ts`, `HostProfileFields.tsx` (one select in the experience section, with a line that says which values need the decoder), `host-command.ts` (`--graphics automatic|avc420|avc444|remotefx`).

### RemoteFX without the graphics pipeline

`fastpath_bitmap()` for the RemoteFX value adds `CodecProperty::RemoteFx(RemoteFxContainer::ClientContainer(RfxClientCapsContainer { .. }))`; `ironrdp-pdu` has no default constructor, so the container is built as in its own tests (`bitmap_codecs/tests.rs:235`), and the entropy and capture flags are checked against what the lamco host accepts. `ironrdp-session` decodes RemoteFX surface bits (`fast_path.rs:733`, `rfx.rs`) into the same `DecodedImage`, so the frame path does not change. It is lossy: the setting's help text says so.

## Decoders (amendment, 5 December 2026)

### Cisco OpenH264 at run time

`ironrdp-egfx` gets the `openh264-libloading` feature (not `openh264-bundled`). `OpenH264Decoder::from_library_path(path)` loads the file; the bindings warn that a library of another version is undefined behavior, so 1-1 pins `openh264`/`openh264-sys2` to 0.9.10 (what `ironrdp-egfx` 0.5's `openh264 = "0.9"` resolves to; upstream commit `1bca6231`, OpenH264 2.7.0) and the matching Cisco release with a SHA-256 per target (Linux x86_64 and aarch64, Windows x64 and arm64, macOS arm64 and x86_64) in a small table in `rdp/h264/cisco.rs`; the two pins move together.

Download: one Tauri command, started only from the UI (requirement 5.2). It fetches Cisco's file for the current target from `ciscobinary.openh264.org` with the existing `reqwest` stack, decompresses it (Cisco ships `.bz2`), checks the hash, and writes it with the existing atomic same-directory staging (`store/atomic_write.rs`) to `<app data>/openh264/<release>/`. Nothing is downloaded at startup or on connect. The app settings show installed/not installed, the release, and a Remove button. Loading happens once per process, on the first connection that needs it; a load failure is logged and makes the decoder "not ready".

Cisco's licence asks for its attribution line where the user controls the binary (the settings row) and for its full text wherever licensing information is presented (condition 4). `src-tauri/licenses/notices.{txt,rtf}` carry 1-1's MIT licence and Cisco's file byte for byte, generated and checked by `tests/third_party_notices.rs`: the RTF is the Windows installer's licence page (`bundle.licenseFile`) and is copied as "License and Notices.rtf" into the macOS disk image by `scripts/macos/add-dmg-notices.sh`; the text file is installed with the app on every platform (`bundle.resources`).

### VA-API through GStreamer (Linux, optional)

The spike's decoder (`spike/h264-hw-decode`, `probes/gst-h264-decode/src/lib.rs` and `sps.rs`) moves into `rdp/h264/gstreamer.rs` behind a Cargo feature `vaapi`, built only for Linux. It implements `H264Decoder` with `decode_yuv420`, `appsrc ! h264parse ! vah264dec ! appsink` in system memory, and the SPS rewrite (`max_num_reorder_frames = 0`, `max_dec_frame_buffering >= 2`) that makes every call return its own picture (requirement 6.2; measured 120/120 and bit-exact on Intel and AMD on 20 November 2026). The legacy `vaapih264dec` is not used.

GStreamer is loaded at run time, not linked, so the binary starts without it (requirement 6.4): `gstreamer-rs` links at build time, so the module goes through `libloading` of `libgstreamer-1.0.so.0` and `libgstapp-1.0.so.0` with the handful of calls the spike uses; if that proves too large, the fallback is linking and moving GStreamer from Recommends to Depends, which needs the maintainer's decision. Choice at connect: VA-API decoder if it initializes and finds `vah264dec`, else Cisco, else none.

Pictures still go through upstream's CPU conversion to RGBA. Handing YUV to the native layer's GPU converter (`renderer/yuv.rs`) needs an upstream hook that delivers YUV pictures with their regions; that is a later spec.

### Upstream: convert only changed areas

`GraphicsPipelineClient::decode_avc420` (`client.rs:1244`) calls `Yuv420Frame::to_rgba()` on the whole picture and copies the `regionRects` afterwards; AVC444 already calls `to_rgba(&clipped)` (`client.rs:1450`). The proposal converts only the region rectangles in AVC420 too, with a unit test against the full conversion and the spike's numbers (about 17 ms per 1080p picture today). 1-1 picks it up with the next `ironrdp-egfx` release; until then the full conversion stays.

## Not adopted

| Capability | Reason |
|---|---|
| NSCodec | Lossy; blurs text. |
| H.264 compiled into 1-1 (`openh264-bundled`) | Cisco's patent licence covers only Cisco's binaries. |
| H.264 on the GPU, DMA-BUF zero-copy | Needs an upstream hook for YUV pictures and `wgpu-hal` interop; later spec. |
| Media Foundation, VideoToolbox | Cisco's decoder covers Windows and macOS; hardware there is a later spec. |
| Persistent EGFX cache | Stores screen fragments, possibly secrets, on disk; needs an explicit switch. |
| UDP transport | IronRDP has no RDPEUDP implementation. |
| Glyph cache | IronRDP has no GDI drawing orders; ClearCodec's glyph cache covers EGFX sessions. |
