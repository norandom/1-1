# What was run and checked on macOS (step 2, group 9)

Written on 10 December 2026, on the MacBook (Apple M5 Pro, macOS 27.2.1, Retina 2400x1600 at scale 2), by the session that built tasks 9.1 to 9.3. What was not checked is here, per requirement 10.3. The gates are those of the working rules, run from `src-tauri` with `PATH=/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:$PATH`.

## The baseline, before anything was changed

The first run of the gates on this machine (10 December 2026, on `ea95878`):

- `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test --doc`: clean.
- `cargo nextest run`: 1057 passed, 16 failed, 15 skipped. The 16 are the known set, none new: 14 `folder_share` tests (`/dev/fd/…: ENOTDIR`, the macOS quirk known since before 21 November) and 2 `display_path::protect` tests (they expect Vulkan or GL while `layer_backends()` gives Metal; older than this spec).
- Frontend: `npx vitest run` 687 passed. `tsc`, `eslint` and `vite build` were not run in this session; no frontend file changed after the baseline, so the frontend gates were not run again.
- Cisco's OpenH264 2.7.0 for the app: the dylib in the app data folder is the pinned release and its checksum verifies (`~/Library/Application Support/com.drift.app/openh264/2.7.0/`).

## Task 9.1, the probe (commit `8229571`)

`probes/macos-vt-h264` decoded the fixtures and the findings are in its results file (`results-2026-12-10.md`): one picture per access unit, delivered within the decode call; bit-exact with Cisco's decoder on every plane with video-range NV12 (`'420v'`); `'420f'` remaps limited-range samples; `'f420'` is planar, not NV12; both planes sample exactly through wgpu; decode medians 0.83 ms (1080p) and 3.6 ms (4K).

## Task 9.2, the decoder (commit `ae226a4`)

`rdp/h264/video_toolbox.rs`: the hook makes the decoder for an unnamed adapter (`NotAvailable::VideoToolbox` otherwise), the session comes with the first SPS/PPS and is made anew on a stream change, pictures are surfaces that retain their pixel buffer with the IOSurface handle.

Its tests run on the machine's hardware decoder, and all pass (0.17 s):

- Both fixtures decode one picture per access unit, and every picture's download hashes exactly what Cisco's decoder gives (the same hashes as the Windows decoder's fixtures carry).
- All eight surfaces of a stream held at once still download what they held: a retained pixel buffer is not recycled.
- A resolution change remakes the session; the old stream's pictures live on.
- After `reset` a P picture is an error (the host starts again with an IDR), never a silent skip; the IDR decodes.
- An empty access unit and parameter sets without a slice are errors.
- A surface outlives its decoder and downloads on another thread.

The search test of `connection.rs` (`a_hardware_decoder_that_cannot_be_made_leaves_the_search_as_before`) was updated: where the platform hook makes a decoder (macOS, unnamed adapter), the search now takes the hardware path; where it cannot, the search is as before. On Windows the test behaves exactly as it did (its two adapters are the ones the Windows hook refuses).

## Task 9.3, the import (commit `50e4a40`)

`renderer/import/metal.rs`: the IOSurface's two planes as Metal textures, wrapped through `texture_from_raw_planar` as one wgpu NV12 texture with plane views. `import::features` asks for `TEXTURE_FORMAT_NV12` on macOS now.

Its tests run on the machine's GPU, and all pass:

- The done-when: every picture of both fixtures, imported and converted, is pixel for pixel what its download converts to; all eight held surfaces import and sample again beside each other.
- A device made without NV12 textures refuses the picture (`ImportError::NoNv12`) and its download stands, as the render thread's fallback converts it.
- The macOS reasons read as the details show them.

## The gates after both

`cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test --doc`: clean. `cargo nextest run --no-fail-fast`: **1067 passed, 16 failed, 16 skipped of 1083** — the same known 16 as the baseline, nothing new.

## Sessions on the machine, and what nobody has run

- No session against a real H.264 host was run. The maintainer opened the app built from `master` with `ONE_ONE_H264_PICTURE=convert` (10 December, 17:55) but did not connect, and decided that the tests above suffice for the commits.
- **The defaults decision came the same evening, the maintainer's** (10 December, before 9.4's measurements): no copy is the default on macOS for AVC420 and AVC444, as on Windows — `PictureDefaults::of`. Where the decoder cannot be made or its pictures imported, the pictures take today's path with the reason in the details, as without step 2.
- Not run, and needed to finish the group: the session of 9.3's done-when (`ONE_ONE_H264_PICTURE=nocopy` against an H.264 host showing "Picture: no copy" with the hardware decoder's name — with the new default, an ordinary session shows it) and the measurements of 9.4 (cpu, convert and nocopy on the same release build, Retina at 200 %), which `measurements.md` still holds open.
- The ignored stream tests did not run: no recorded stream exists on this machine (`ONE_ONE_H264_STREAMS` unset). The fixtures carry the same equality proof, per the probe.

## What was not checked

- Windows and Linux builds. Every change is `cfg`-gated to macOS except the search test, which behaves there as before; the portable checks in CI own the confirmation and have not run on these commits yet.
- Lesscode: the step tooling is absent on this machine, so `step plan` was not run on the files of the changes, among them the shared `import::features`, which Windows and macOS both use. No fault was noticed in review of that function's change.
- The wgpu 31 notes of the handover (occlusion reads on the render thread, P3 colour comparison with the canvas) were not re-checked; they are older than this spec and untouched by it.
