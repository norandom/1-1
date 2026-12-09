# 1-1 maintainer handover

Brought up to date on 9 December 2026. It says where things stand, what comes next and what a new session needs to work here. The dated notes from 19 November to 8 December are in the history of this file (`git show ec7b244:.kiro/handover.md`); the `tasks.md` and `design.md` of each spec hold the details of its own tasks.

## Where things stand (9 December 2026)

- **Branches.** Work on `master` only and push to `fork` (`norandom/1-1`) only, never to `origin` (`CREVIOS/drift-rdp`). `master` and `fork/master` are the same: the checkpoint of 9 December 2026 is pushed. `101bfda` commits everything earlier sessions had left untracked, `11e55ca` brings this file up to date, and the commits after them fix the CI contracts and say so here. `spike/h264-hw-decode` on `fork` stays: it holds the Linux decoder probe that three specs cite (`probes/gst-h264-decode/`, with `ZERO-COPY.md`).
- **Latest release:** v0.2.0-beta.1 (pre-release, tag on `f1196ad`, 5 December 2026). Unreleased on `master`: H.264 without a copy on Windows, the default since `f31c0b3`, with the fixes of 8 and 9 December (`258a5ad`, `85fc916`, `0a6964d`, `4a7bc86`).
- **H.264 without a copy on Windows** (spec `rdp-h264-zero-copy`: [tasks](specs/rdp-h264-zero-copy/tasks.md), [design](specs/rdp-h264-zero-copy/design.md); `tech.md` has it in short). Without `ONE_ONE_H264_PICTURE` the system's decoder (Media Foundation on the render adapter) is tried for AVC420 and AVC444, and its pictures are imported on DX12 without a copy. Where it is not tried or cannot be made, the pictures are converted on the CPU as before, with `convert` on the GPU, and the session's details give the reason. `cpu` is the off switch; `convert` and `nocopy` are as before; unset, empty or ASCII whitespace alone means the defaults; any other value means `cpu`, with a warning in the log. On Windows clearing the variable therefore gives the defaults: `cpu` turns the hardware path off. A hardware decoder that fails while a session runs is not tried again on that host until the app restarts; the session reconnects once without it and says why, on the reconnect overlay too. macOS and Linux keep today's path (groups 9 and 10).
- **Verified.** On `4a7bc86`, with `ONE_ONE_REQUIRE_HW_H264=1`: `cargo nextest run` 1143 passed, 19 skipped, the ci profile with the same numbers; `cargo test --doc`, `cargo fmt --check`, the `rustfmt --edition 2024 --check` of the four `include!` files and `cargo clippy --all-targets -- -D warnings` clean; frontend `npx vitest run` 677 passed, `npx tsc --noEmit` clean. Three independent reviews of the fixes (`D:\BuildArtifacts\drift-rdp\review-7.3\fix-review.md`), the last "sound"; every change is pinned by a test that fails under mutation. First run on a real host with the default alone (9 December, preview build of `61a2a8d`, Windows host 10.0.0.51 at 3150x1305, AVC444, AMD Radeon 890M): the system decoder, "no copy (the default for AVC444 on this platform)", 1608 frames without a copy in 66 s, none converted, no read-back, received to presented median 1.6 ms. The host then closed the connection (os error 10054; the log does not say why) and the app reconnected on the first attempt. Whether the picture is right is for the maintainer to say.
- **Decisions of the maintainer (8 and 9 December):** no copy is the Windows default, for every adapter, with `cpu` as the way out, and the measurements are not a condition for it (tasks 1.5, 3.9, 4.3 and 8.4 stay open and are not handed to the maintainer); an unknown value of the variable means `cpu`; the reconnect overlay names the cause of every reconnect on every platform; the hardware decoder is made when the connection is made, not later; two findings of the tests (pictures stopping after about a hundred decoders made and dropped in one process; a rare access violation in test processes with several devices) are AMD driver bugs by the maintainer's assessment and are noted once for users in [Known issues](../docs/user-guide/known-issues.md).

## Next

1. **`../lesscode` on a fresh session, before the release** (the maintainer, 9 December). Lesscode makes a grown codebase smaller without losing features; `lesscode-core` plans a step, pins tests, checks the change against planted faults and protects the result, and keeps its receipts in this repository. Earlier runs left the step specs [protect-yuv](specs/protect-yuv), [protect-shared-frame](specs/protect-shared-frame), [protect-display-path](specs/protect-display-path) and [display-path-in-force](specs/display-path-in-force), and the ledger `.kiro/steps/ledger.jsonl` (last entry 26 November). The branches of two earlier runs were deleted on 9 December at the maintainer's request, with their worktree; neither had reached `master`: `lesscode/clipboard-lease-machine` (`1a49d70`, one commit) and `lesscode/shared-frame-wake-tests` (`204782f`, six commits, the verdict of the step `shared-frame-pending` accepted). While git still keeps them, `git branch <name> <sha>` brings one back.
2. **The release**, when the maintainer says so (see [Releasing](#releasing)). CI for the commits of 8 and 9 December was not watched.
3. **After the release:** macOS (group 9 of the H.264 spec: VideoToolbox, Metal import) and Linux (group 10: VA-API surfaces, Vulkan import), then the upstream proposal (group 5). Neither platform can be built or tested from the Windows workstation: agree first how that work is verified. Later: a nextest group that runs the GPU tests one at a time, and splitting `rdp/egfx/tap/gpu.rs` (the AVC444 part into `gpu/avc444.rs`).

## Working rules

- Master only; push to `fork` only, never to `origin`. Native PowerShell, no WSL, Git Bash or MSYS. `cargo` from `src-tauri`. Outputs under `D:\BuildArtifacts`, never on a drive root.
- Gates per task: `cargo fmt --check`; `rustfmt --edition 2024 --check` on the four `include!` files (`rdp/session/{tap_differential,manual_redraw,manual_pause_traffic,hardware_failure}.rs`), which `cargo fmt` does not reach; `cargo clippy --all-targets -- -D warnings`; `cargo nextest run` (also `--config-file .config/nextest.toml --profile ci`); `cargo test --doc`; `npx vitest run` for frontend changes. A ready script: `D:\BuildArtifacts\drift-rdp\fix-7.3\gates.ps1`.
- Hardware tests skip without a hardware decoder. `ONE_ONE_REQUIRE_HW_H264=1` makes a skip fail: set it on this machine, never in CI. The ignored stream tests need `ONE_ONE_H264_STREAMS=D:\BuildArtifacts\drift-rdp\probe-windows-mf-h264\streams` or `ONE_ONE_AVC444_STREAMS=D:\BuildArtifacts\drift-rdp\task-4.2\streams`.
- A known rare access violation in the GPU tests (about 3 in 1,000 runs, since before the H.264 work) can end a test run: rerun it and say so in the notes.
- The maintainer does not run measurement sessions by hand, does not want manual benchmarks, and wants decisions offered through the menu. Plain language. Never end the maintainer's running app: the preview build must replace its executable, so ask for it to be closed.
- GitHub reads `[skip ci]` from the last commit of a push only. Linux CI denies warnings: code used on one platform only needs `cfg_attr(not(...), allow(dead_code))`.

## To try a Windows build

- `pwsh -NoProfile -File scripts/Invoke-WindowsPreview.ps1` builds into `D:/BuildArtifacts/cargo-target/release/rdp-client.exe` (the frontend under `D:/BuildArtifacts/drift-rdp/releases/v<version>/`). Close 1-1 first: the build replaces the executable at its end. `-Installer` needs the updater signing key.
- The app log is `%LOCALAPPDATA%\com.drift.app\logs\1-1.log` (five files of 2 MB, UTC timestamps, panics with a backtrace). The INFO lines of a session name the decoder, the picture path and any reason a picture went to the CPU.
- A session writes its closing line only when it ends with the app's own disconnect (closing the window writes none): "H.264 frames no copy N, conversion on the GPU N, conversion on the CPU N; read-backs N; received to presented median …". Its times are an indication from one run, not a measurement.
- Speed checks use release builds (`npx tauri dev --release`); the debug build was the cause of a sluggish Windows session.

## Releasing

1. Bump the five version files and push.
2. When CI is green, push a `v*` tag. The tag triggers `preview-build.yml`, which exports the signed AppImage and the `.deb` together.
3. Verify each asset's SHA-256 against its `build-info.json`, and check that the `.sig` key ID matches the updater key in `tauri.conf.json`.
4. Create the release, then run `scripts/update-manifest.mjs` on a folder that holds only the published platforms (`windows-x86_64`, `darwin-aarch64` without the `.dmg`, `linux-x86_64` without the `.deb`), and upload `latest.json`. The release assets are the Windows installer and `.sig`, the AppImage and `.sig`, the `.deb`, the `.dmg`, `1-1.app.tar.gz` and `.sig`, and `SHA256SUMS.txt`.

GitHub's macOS arm64 runners often fail to start a job: rerun it, or release on green code checks when macOS is not shipped. Only the last three past releases are kept (maintainer, 5 December 2026). [Releases](https://github.com/norandom/1-1/releases)

## Specs

- **rdp-h264-zero-copy:** groups 2, 6, 7 and 8 done except the measurements; 1, 3 and 4 done except the measurements; open: 1.5, 3.9, 4.3, 8.4 (on the machine), 5 (the upstream proposal), 9 (macOS) and 10 (Linux). "No copy" is the Windows default.
- **rdp-native-renderer:** groups 1–8 done (7 skipped by decision) and the Windows native layer done on 21 November. Open: 9.1 and 9.2 (macOS) and 10.4 (snap, a monitor with another scale, several sessions, `ONE_ONE_RENDERER_FAIL_AFTER`). [Validation](specs/rdp-native-renderer/validation.md)
- **rdp-keyboard-layout:** done and verified against Windows on 21 November; 4.3 (input methods) deferred.
- **rdp-session-actions:** tasks 1 and 2 complete; group 3 (the actions in the Windows build) open. The validation record was untracked until 9 December.
- **rdp-folder-sharing:** tasks 1–5.3 and 7.1–7.4 complete; open: 6 (acceptance and typing latency), 7.5 and 7.6.
- **rdp-terminal-graphics:** approved on 20 November. Open: 1–4 (the cache measurement and its decision, hypr_rdp and EGFX, QOI and QOIZ), 11 (upstream) and 12 (measurements).
- **windows-clearcodec-royalts-e2e:** all but group 11 done. Open: the 11.x end-to-end harness, interoperability, text fidelity at 100–200 % DPI, performance and release evidence. Its design, requirements and task-plan review were untracked until 9 December; an OpenUltraCode review of them was in its remediation phase on 8 December (state in `.opencode/open-ultracode/state/workflow-state.json`, which that tool rewrites: a change there is nobody's edit).
- **workspace-delta-sync:** in writing (brief, requirements, research, design); no tasks yet. It was untracked until 9 December.
- **protect-yuv, protect-shared-frame, protect-display-path, display-path-in-force:** steps of lesscode (24 and 26 November), accepted and recorded.

## Known and left open

**H.264 without a copy**

- An update painting beyond the output stays on the CPU.
- Intel and NVIDIA adapters were never seen; the default was kept for every adapter all the same (9 December).
- The AVC444v2 chroma offset uses the width rounded to 16 as upstream does (FreeRDP rounds to 32); it is the same on GPU and CPU, and this host's 3168 makes both agree.
- Operations put back in the queue are lost if a push is refused again after leaving the GPU (render memory only).
- Where no GPU render side can be built, 1 stream test checks nothing and 32 check the CPU model alone; the session test with the system's decoder passes without a decoder unless `ONE_ONE_REQUIRE_HW_H264=1` is set.
- Known and kept: the reconnect for a failed hardware decoder does not depend on the automatic reconnect setting and retries up to 5 attempts; every connection that tries the decoder with a seat free starts COM's multithreaded apartment for the process's life, and a host that sends no H.264 holds one of 8 decoder seats and a D3D11 device for the connection's life.

**The CI contracts (9 December 2026)**

- Found and fixed: 26 contract checks could not run, because the Dagger tier required the native Podman client and this machine no longer has it. The tier now takes the native client that is installed, podman or docker, and ran its `contract` entry through Docker Desktop. CT16 had failed since 5 December (`b9fbb47`), because it demanded no `openh264` in the app manifest at all; it now guards the rule that holds: Cisco's OpenH264 is loaded at run time and never compiled in, and the app's own code uses no encoder of the bindings.
- The container engines (maintainer, 9 December): Podman on Linux, with aliases for `docker`; Docker Desktop on Windows; Podman Desktop on macOS. `C:\Program Files\RedHat\Podman` is still on this machine's PATH although the folder is gone; that does no harm.

**The Windows test host** (10.0.0.51, 3150x1305)

- It sends H.264 only to a client that offers the 10.x capabilities, and then as AVC444v2 (pictures of 3168x1312); with Graphics AVC420 it sends none (ClearCodec and progressive RemoteFX).
- It needs the policy "Prioritize H.264/AVC 444 graphics mode" (`AVC444ModePreferred` = 1): `scripts/windows/Set-HostH264Preference.ps1 -Action On|Off|Show`, run on the host as administrator.
- The client keeps offering only what the host's Graphics setting says (the maintainer's principle: never offer a mode the user did not choose).

**Older, still open**

- MacBook (agreed 21 November): build and run from source on the Mac (`npm ci`, then `npx tauri build --bundles app` or `npx tauri dev`; `export PATH=/opt/homebrew/opt/rustup/bin:$PATH` first); the native pointer in WKWebView and the canvas measurement with `docs/profiling-macos.md` (9.1, 9.2); the keyboard on macOS; 200 % on Retina; shared folders from the macOS build (14 tests fail with `/dev/fd/3: ENOTDIR`, since before 21 November).
- Windows: Super as Ctrl needs a low-level keyboard hook while a session has focus (Windows opens the Start menu before 1-1 sees the key); batching key-event IPC while typing; the 1 s resize delay against a Windows host.
- Folder sharing: 7.5 and 7.6; the README line "Shared folders (Windows build)" stays until 7.6 passes.
- Acceptance checks from 17 November: Windows and FreeRDP shrink and restore (11.4); clipboard resync in both directions after resize and reconnect; separate active and unattended bandwidth comparisons.
- Server side: hypr_rdp ignores Suppress Output (1-1 detects it after about 8 seconds and falls back to live updates) and seems not to implement drive redirection.
- Legacy RDP security ([user guide](../docs/user-guide/legacy-security.md)), not verified on a real host: whether `autologon` removes the password prompt, the server-to-client key update, a server certificate in X.509 form, 40- and 56-bit RC4. Not built: FIPS (3DES), pinning the server's RSA key on first use.

## CI and local builds

- **CI times:** a full run takes about 9 minutes with the Rust build cache. Docs-only pushes are skipped. The macOS cold-launch spike and Intel macOS builds run on a manual dispatch only.
- **Linux coverage:** Linux CI compiles and tests the non-Windows code paths. Keep test paths portable.
- **Security scanning:** CodeQL covers Actions, JavaScript/TypeScript and Rust. GitHub listed 13 Dependabot alerts on the default branch on 8 December, with two `fork/dependabot/...` branches waiting; not looked into.
- **Contract checks:** `pwsh -NoProfile -File scripts/Invoke-CI.Tests.ps1` on 9 December 2026: 254 pass, 0 fail. The Dagger tier on this host: `pwsh -NoProfile -File scripts/Invoke-CI.ps1 -Tier dagger -DaggerEntry contract` (about 100 s through Docker Desktop).
- **A build next to the target:** copy the executable under `D:/BuildArtifacts/drift-rdp/releases/` before testing; later builds overwrite the target. Launch it with stderr redirected and `RUST_BACKTRACE=1` to capture a panic.
- **Linux local builds:** the maintainer's shell exports `CC=icx` and `CXX=icpx`, and `ring` then fails to link. Build with `CC=gcc CXX=g++ npx tauri build --bundles deb`, and install with `sudo apt install --reinstall ./src-tauri/target/release/bundle/deb/1-1_<version>_amd64.deb` after quitting 1-1 (the single-instance check hands a new launch to the running window). `cargo-nextest` is in `~/.local/bin`. The Linux log is `~/.local/share/com.drift.app/logs/1-1.log`.
- **Linux profiling:** `scripts/linux/profile.sh start --wait`, then `dump` and `report`; planned scenarios use `record 15 <name>`. [Profiling on Linux](../docs/profiling-linux.md), [on Windows](../docs/profiling-windows.md).
- **Do not** use `dbus-run-session` to get around the single-instance check: it crashes `xdg-desktop-portal-hyprland`. Quit 1-1 instead.
- **Release profile:** Cargo's defaults on purpose. Thin LTO did not make decoding faster; one codegen unit makes the binary 26 % smaller at five times the rebuild time.
- **Storage:** run native PowerShell from the repository and reuse the configured Cargo target directory. [Storage script](../scripts/Invoke-BuildStorage.ps1)

## Leftovers on this machine

- Removed on 9 December 2026: the two review worktrees of 18 November and the worktree of a lesscode run. `git worktree list` shows this repository alone.
- `.opencode/open-ultracode/state/` is ignored since 9 December 2026: the state file of an OpenCode plugin, which rewrites it whenever a tool call fails. A workflow's state stays on disk, only out of git.
- `D:\BuildArtifacts\drift-rdp\fix-7.3`: the gate and mutation scripts with their logs of 8 and 9 December. `D:\BuildArtifacts\drift-rdp\review-7.3`: the review reports.
