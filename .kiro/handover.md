# 1-1 Handover (11 December 2026)

This handover replaces the Group 3 boundary note for continuing `security-hardening` in a fresh session. Previous handovers stay in git history at `git show 0722f7a:.kiro/handover.md` (Group 3 state), `git show d028876:.kiro/handover.md` (Group 2 state), and `git show 18f340c:.kiro/handover.md` (the multi-track note before it).

## Where things stand

- **Branch:** `master` at `8564e9a` (20 unpushed commits ahead of `origin/master` `ddc5bbf`; do not push unless asked).
- **Active spec:** `security-hardening` ([spec.json](specs/security-hardening/spec.json): `approvals.tasks.approved = true`, `ready_for_implementation = true`).
  - Spec documents: [requirements.md](specs/security-hardening/requirements.md), [design.md](specs/security-hardening/design.md), [tasks.md](specs/security-hardening/tasks.md), [research.md](specs/security-hardening/research.md), [validation.md](specs/security-hardening/validation.md).
  - Steering rules: [workflow.md](steering/workflow.md), [tech.md](steering/tech.md), [structure.md](steering/structure.md).
- **Completed — Groups 1–3 (committed on `master`):**
  - **Group 1 (`1.1`–`1.3`):** `5011e86`, `078d775`, `1303722` (identity kinds & pin store, `DesktopSize`, `ColorAccent`).
  - **Group 2 (`2.1`–`2.3`):** `8ded5b0`, `7479821`, `f862fc7` (`VerifiedTls`, `IdentityRefusal`, `ConnectionTrust`, `IdentitySource`, `SessionSecurity::Tls`, terminal refusals).
  - **Group 3 (`3.1`–`3.5`):** `bac7225`, `d20024d`, `b4322bd`, `b319ce8`, `a64d360` (128-bit RC4 only, `LegacyTrust`/`LegacyObservation`/`LegacyReport`, legacy sign-in from saved identity, `SessionSecurity::Legacy`, `identity_review::observe`).
- **Completed — Group 4 (`4. Bound what a server can ask for`, all reviewed `kiro-review` APPROVED and committed on `master`):**
  - `46e0b2b` (**4.1**): `DesktopSize::announced` enforced at connect, reconnect, and reactivation before `DecodedImage::new` (and before entering `Connected` / re-arming reactivation); validated `DesktopSize` passed into `run_real_session_loop` and `run_framed_session_loop`; terminal `DisconnectReason::DesktopRefused` and `record_desktop_refusal`; Task 4.1 `dead_code` expects removed from `src-tauri/src/rdp/display.rs`.
  - `6d23d4f` (**4.2**): `policy::lexically_inside` and `path_refusal` (reusing `worker::error_reply(..., NtStatus::ACCESS_DENIED)`) run right after `normalize_separators` in `ShareBackend::handle_drive_io_request` before `link_count` or the inner backend; cross-platform `path_gate_tests` (canonicalizing temp dir on Unix for symlinked `TMPDIR` / macOS `/var`) verify dot/dot-dot, rooted-beyond-one-separator, drive, and NT device spellings with zero inner-backend calls and byte-identical replies across outside-target states (Req 4.2, 4.4, 4.5), while `%2e%2e` and xrdp single-leading-slash paths stay inside.
  - `2fbd500` (**4.3**): Unix real-backend characterization test `symlinks_pointing_outside_are_refused_for_open_list_and_rename` in `src-tauri/src/rdp/folder_share/unix_tests.rs` (pre-existing & swapped-in symlinks for open, mutating open, list with `FILE_BOTH_DIRECTORY_INFORMATION`, and rename with identical refused status regardless of outside target existence); Windows component-wise non-reparse + strict-descendant final-path check in `#[cfg(windows)] policy::link_count` (`windows_root::{final_path_of, handle_resolves_below, is_reparse_point}` + cross-platform unit-tested `dos_path_below`); Windows tests in `folder_share/tests.rs` and `folder_share/tests/policy/operations.rs` (`STATUS_REPARSE_POINT_ENCOUNTERED = 0xC000_050B` / `ACCESS_DENIED`); Linux results and `"not checked on Windows"` recorded in [validation.md](specs/security-hardening/validation.md).
  - `8564e9a` (**4.4**): `WorkerBackend` holds `announced_devices: HashSet<u32>` (populated by `with_statuses`, fail-closed by default) and `logged_unknown_device: bool`; both `handle_drive_io_request` and `handle_drive_device_control` answer unknown device IDs before `admit` with `NtStatus::INVALID_DEVICE_REQUEST`, taking no slot, queueing nothing, and logging at most one `log::warn!` line per session; `unix::DriveRouter` returns `INVALID_DEVICE_REQUEST` instead of silence and no longer logs per request; 10,000-request worker test + Unix router test pass.
- **Fresh verification (after `8564e9a`, Linux, `src-tauri/`):**
  - `cargo fmt --check`: PASS
  - `rustfmt --edition 2024 --check src/rdp/folder_share/tests.rs src/rdp/folder_share/tests/policy/operations.rs src/rdp/session/{tap_differential,manual_redraw,manual_pause_traffic,hardware_failure}.rs`: PASS
  - `cargo clippy --all-targets -- -D warnings`: PASS
  - `cargo check --features test-support --all-targets`: PASS
  - `cargo nextest run`: `1141 passed, 0 failed, 24 skipped`
  - `cargo test --doc`: PASS (`0` doc-tests)

## How to continue in the next session

1. **Resume `security-hardening` at Group 5** (`5. Restrict the app window` — tasks `5.1`–`5.2` in [tasks.md](specs/security-hardening/tasks.md)) via `/mmhmem-recap` + `/kiro-impl` or direct execution.
2. **Remaining groups in `security-hardening`:**
   - **Group 5 (`5.1`–`5.2`):** remove `get_connection_password` (command, `lib.rs` registration, `src/lib/tauri.ts` wrapper) + add `tauri.test.ts` guard (keep `has_connection_password`), and configure `app.security.csp` / `devCsp` in `src-tauri/tauri.conf.json` (plus verify dev and release start without console CSP violations on this machine). **Frontend gates (`npx vitest run`, `npx tsc --noEmit`) start here.**
   - **Group 6 (`6.1`–`6.4`):** frontend `IdentityRefusalPanel`, `DocumentTabs` legacy badge + `SecurityStatus`, `ServerIdentityDialog` legacy key warning, and `color-accent.ts`. Mirrored types in `src/types.ts`: `SessionSecurity`, `IdentityRefusal`, both optional on `SessionInfo` — the backend fields already exist and serialize camelCase.
   - **Group 7 (`7.1`–`7.2`):** full gates, stale-comment/log sweep (no text may still say the legacy host is simply `"not authenticated"` — see `store/connections.rs:221`, `client.rs` `negotiation_failure_text`, `session.rs:3421`, plus log check for no passwords), and release-build walk against real hosts (self-signed TLS host + ZEAL Legacy host) + native Windows check of Task 4.3 (`validation.md`).
3. **Per-task & boundary workflow:**
   - Follow red-green-refactor TDD, run the Rust + frontend gates, and run an independent `kiro-review` check per sub-task before marking `[x]` in `tasks.md`.
   - Stage explicit files and commit one commit per sub-task on `master`.
   - Save an `mmhmem` checkpoint (`project: "1-1"`, `agent_harness: "opencode"`) after tasks and at group boundaries.
   - **Hold at each task-group boundary** per [workflow.md](steering/workflow.md) so the next group starts in a fresh context.

## Deferred & other open tracks

- **Deferred from `security-hardening` to a follow-up spec:** `SharedFrame::new` `u32` overflow bounds, graphics pipeline surface budgets, and `SSLKEYLOGFILE` handling on session TLS.
- **`rdp-h264-zero-copy`:** macOS is built and GPU-tested through `9.3` (real H.264 session + `9.4` measurements pending); Linux is built through `10.1` (`10.2` Vulkan DMA-BUF import with Intel Y-tiled NV12 modifier `0x100000000000002`, real H.264 session, and `10.3` measurements pending — see `git show 18f340c:.kiro/handover.md` and `specs/rdp-h264-zero-copy/validation.md`).
- **Older open items:** macOS `/dev/fd` share tests, Windows Super-as-Ctrl low-level hook, `rdp-folder-sharing` tasks `6`/`7.5`/`7.6`, and the Lesscode backlog remain as recorded in `git show 18f340c:.kiro/handover.md`.

## Essential working & build rules

- **Git:** work on `master` only; push only to `norandom/1-1` (`origin` on Linux / `fork` on Windows), never upstream `CREVIOS/drift-rdp`, and only when asked.
- **Rust gates (run from `src-tauri/`):**
  - `cargo fmt --check`
  - `rustfmt --edition 2024 --check src/rdp/folder_share/tests.rs src/rdp/folder_share/tests/policy/operations.rs src/rdp/session/{tap_differential,manual_redraw,manual_pause_traffic,hardware_failure}.rs`
  - `cargo clippy --all-targets -- -D warnings`
  - `cargo check --features test-support --all-targets`
  - `cargo nextest run` and `cargo test --doc`
- **Frontend gates (Groups 5–7, from repo root):** `npx vitest run`, `npx tsc --noEmit`.
- **Linux local builds:** the user's shell may export `CC=icx`/`CXX=icpx` (which breaks `ring`); build with `CC=gcc CXX=g++ npx tauri build --bundles deb`. Never use `dbus-run-session` on Hyprland (crashes `xdg-desktop-portal-hyprland`).
- **Windows:** native PowerShell (`pwsh`) only, never WSL/Git Bash; disposable build outputs under `D:/BuildArtifacts/...`.
