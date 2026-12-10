# Probe: the macOS system H.264 decoder into wgpu's Metal device

Task 9.1 of spec `rdp-h264-zero-copy`. Question: does VideoToolbox decode one
picture per access unit, with IOSurface-backed NV12 output whose two planes
become Metal textures that wgpu samples, equal to what Cisco's decoder makes?
[Results](results-2026-12-10.md).

The probe is a standalone binary, not part of the app: its own `[workspace]`
and lock file, `wgpu` =31.0.1 (the app's version), and Cisco's OpenH264 2.7.0
loaded at run time from the app's data folder
(`~/Library/Application Support/com.drift.app/openh264/2.7.0/`, or
`ONE_ONE_APP_DATA`) through the same checked loader the app uses. Download
the library once from the app's Settings first. VideoToolbox, CoreMedia and
CoreVideo are linked as the frameworks that ship with macOS; the C functions
the probe calls are declared in `src/vt.rs` (objc2 publishes no bindings for
them, so the design's `objc2-video-toolbox` dependency does not exist).

## Build and run

```sh
cd probes/macos-vt-h264
cargo build --release            # its own target/ directory
./target/release/probe-macos-vt-h264 encode   # writes the test streams first
./target/release/probe-macos-vt-h264 all      # encode, then every check
```

Options: `--dir PATH` (default `probes/macos-vt-h264/out` relative to the
repository root; streams go to `<dir>/streams`), `--frames N` (streams this
long), `--stream SUBSTRING` (only streams whose name contains it).

| Command | What it prints |
| --- | --- |
| `encode` | writes synthetic `.264` streams (raw Annex B, one access unit per frame, no B-frames) with Cisco's encoder, and `manifest.txt` describing them |
| `verify` | per stream, and per fixture of `media_foundation/fixtures`: pictures per access unit; the pixel format and coded size VideoToolbox negotiated; the plane textures' descriptors; the IOSurface IDs (the decoder's pool or one per picture); the picture downloaded and compared with Cisco's, plane by plane; both planes imported through wgpu and sampled, the sampled samples against the downloaded bytes; the per-call decode times |
| `all` | `encode` then `verify` |

`PROBE_LOG=info|debug` for wgpu's and the probe's logging.
