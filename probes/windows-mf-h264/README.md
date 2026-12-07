# Probe: the Windows system H.264 decoder into wgpu's D3D12 device

Task 8.1 of spec `rdp-h264-zero-copy`. Question: can the Media Foundation
H.264 decoder (DXVA on a D3D11 device of the render adapter) feed the app's
wgpu renderer without bringing pictures back to main memory, with one picture
per access unit? [Results](results-2026-12-07.md).

The probe is a standalone binary, not part of the app: its own `[workspace]`
and lock file, `windows` =0.62.2 (the app's line), `wgpu` =31.0.1 (the version
task 6.2 moves to), and Cisco's OpenH264 2.7.0 loaded at run time from the
app's data folder (`%APPDATA%\com.drift.app\openh264\2.7.0\`, or
`ONE_ONE_APP_DATA`) through the same checked loader the app uses. Download
the library once from the app's Settings first.

## Build and run (native PowerShell)

```powershell
$env:CARGO_TARGET_DIR = 'D:\BuildArtifacts\drift-rdp\probe-windows-mf-h264\target'
cargo build --release --manifest-path probes/windows-mf-h264/Cargo.toml
$probe = "$env:CARGO_TARGET_DIR\release\probe-windows-mf-h264.exe"
& $probe encode     # writes the test streams first
& $probe all        # every check below, in order
```

Options: `--adapter N` (DXGI order, default 0), `--dir PATH` (default
`D:\BuildArtifacts\drift-rdp\probe-windows-mf-h264`; streams go to
`<dir>\streams`), `--latency off|codecapi|attribute|both` (default `both`),
`--frames N`, `--stream SUBSTRING`.

| Command | What it prints |
| --- | --- |
| `adapters` | DXGI adapters with LUID and driver version; whether a D3D11 device with `VIDEO_SUPPORT` can be created, `ExtendedNV12SharedTextureSupported`, the H.264 DXVA profile |
| `decoders` | every H.264 decoder MFT `MFTEnumEx` lists (sync/async, hardware, `MF_SA_D3D11_AWARE`, `MF_SA_D3D12_AWARE`) and how the Microsoft decoder takes its settings |
| `encode` | writes synthetic `.264` streams (raw Annex B, one access unit per frame, no B-frames) with Cisco's encoder and the Microsoft encoder MFT, and `manifest.txt` describing them |
| `verify` | per stream: pictures per access unit, stream changes, drain; the decoder's output surface; the GPU copy into a shareable NV12 texture; what wgpu samples through the plane views; equality with Cisco's picture, plane by plane |
| `latency` | pictures per access unit for each low-latency setting, in DXVA and software mode |
| `sequences` | the first access unit, a resolution change mid-stream, an IDR after a gap |
| `sharing` | creation flags of the shareable texture, `OpenSharedHandle` on wgpu's device, the D3D12 resource it gives, wrapping, sampling |
| `stale` | reads through wgpu with no synchronisation, a flush only, a shared fence, a CPU wait |
| `d3d12`, `d3d12-direct` | whether the decoder takes a D3D12 device manager; then the decoder on wgpu's own `ID3D12Device` with its output wrapped directly, ordered by Media Foundation's D3D12 sync object, compared with Cisco |
| `d3d12-order` | a wgpu instance made after the decoder ran on a D3D12 device of the probe's own |
| `limits` | decoder instances at once and one after another; WARP; a handle opened on another adapter |
| `timing` | per access unit at 1920x1080, 1428x1296 and 3840x2160, D3D11 route and D3D12 route: decode call, decode finished on the GPU, GPU copy (timestamps), picture ready; use a release build |
| `decoder-surfaces` | the decoder's own surfaces made shareable and opened on wgpu's device (removes wgpu's device on the test machine, so `all` runs it last) |

`all` runs everything except `d3d12-order` and the separate `d3d12-direct`
(which `d3d12` calls). `PROBE_LOG=info|debug` prints wgpu's log;
`PROBE_TRACE=1` prints every `ProcessInput`/`ProcessOutput` call.

The streams are synthetic (no recorded RDP stream exists on the machine); see
the results for how far they resemble what RDP hosts send.

Not production code: every check builds its own devices, reads pictures back
for comparison, and waits for the GPU after each one.
