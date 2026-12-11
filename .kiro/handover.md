# 1-1 Handover (11 December 2026)

This handover replaces the 10–11 December multi-track note for continuing `security-hardening` in a fresh session. The previous handover (v0.2.0-beta.2 release details, Lesscode survey/experiment logs, full `rdp-h264-zero-copy` notes, and machine leftovers) stays in git history at `git show 18f340c:.kiro/handover.md`.

## Where things stand

- **Branch:** `master` at `f862fc7` (9 unpushed commits ahead of `origin/master` `ddc5bbf`; do not push unless asked).
- **Active spec:** `security-hardening` ([spec.json](specs/security-hardening/spec.json): `approvals.tasks.approved = true`, `ready_for_implementation = true`).
  - Spec documents: [requirements.md](specs/security-hardening/requirements.md), [design.md](specs/security-hardening/design.md), [tasks.md](specs/security-hardening/tasks.md), [research.md](specs/security-hardening/research.md).
  - Steering rules: [workflow.md](steering/workflow.md), [tech.md](steering/tech.md), [structure.md](steering/structure.md).
- **Completed — Group 1 (`1. Foundation`, committed on `master`):**
  - `5011e86` (**1.1**): `KeyKind`, `LegacyKeyId`, `SavedIdentity`, `ObservedIdentity` in `src-tauri/src/rdp/peer_identity.rs`; versioned `PinRecord` / `PinStore::{saved, select, offer}` and `IdentityReview::{kind, key_bits}` in `src-tauri/src/rdp/peer_identity/pins.rs`; `commands/peer_identity.rs` bridge.
  - `078d775` (**1.2**): `MAX_DESKTOP_AXIS = 8192`, `DesktopSize`, `OversizedDesktop` in `src-tauri/src/rdp/display.rs`; bounded `FrameBuffer` and its 4 callers in `src-tauri/src/rdp/session.rs`.
  - `1303722` (**1.3**): `ColorAccent` and `lenient_accent` in `src-tauri/src/store/connections.rs` and `src-tauri/src/store/library.rs`.
- **Completed — Group 2 (`2. The server proves its identity on the session's TLS connection`, committed on `master`):**
  - `8ded5b0` (**2.1**): `KeyKind` (`pub`), `IdentityRefusal` (camelCase serde + `Display`/`Error`), `VerifiedTls<S>`, and `SignedTls::into_verified` / `into_verified_with_roots` in `src-tauri/src/rdp/peer_identity.rs`; migrated `discover_on_stream` and `src-tauri/src/rdp/credential_probe.rs`.
  - `7479821` (**2.2**): Removed `VerifiedPeer`, `SignedTls::verify`, and `SignedTls::into_parts` from `peer_identity.rs`; `folder_share/attach.rs` takes `&VerifiedTls<S>` via `tls.presents(...)`; added `ConnectionTrust` and `ConnectionOutcome::IdentityRefused` in `src-tauri/src/rdp/client.rs` (unreadable identity store refused before `tcp_connect`; `into_verified` gates `drive_channel` and `connect_finalize`); mechanical updates in `session.rs`, `session/hardware_failure.rs`, `baseline.rs`, and `baseline/legacy_security_probe.rs`.
  - `f862fc7` (**2.3**): Added `IdentitySource`, `SessionSecurity`, `LegacyIdentity`, and `SessionInfo.{security, identity_refusal}` in `src-tauri/src/rdp/session.rs`; wired `identity_source` on `PinStore::saved` in `src-tauri/src/commands/session.rs`; terminal refusal without retry on initial connect and in `run_reconnect_loop`; connected TLS/local sessions report `SessionSecurity::Tls`.
- **Temporary seams left intentionally for Group 3:**
  - `src-tauri/src/rdp/client.rs`: `SecurityLayer::Legacy` currently ignores `saved_identity` until task `3.3` enforces legacy trust.
  - `src-tauri/src/rdp/session.rs`: `SessionSecurity::Legacy { identity }` carries `#[cfg_attr(not(test), allow(dead_code, ...))]` until task `3.4` constructs it.
  - `src-tauri/src/commands/peer_identity.rs`: bridges `select` + TLS `discover` + `offer` until task `3.5` adds legacy observation (`observe`).
- **Fresh verification (after `f862fc7`, Linux, `src-tauri/`):**
  - `cargo fmt --check`: PASS
  - `rustfmt --edition 2024 --check src/rdp/session/{tap_differential,manual_redraw,manual_pause_traffic,hardware_failure}.rs`: PASS
  - `cargo clippy --all-targets -- -D warnings`: PASS
  - `cargo check --features test-support --all-targets`: PASS
  - `cargo nextest run`: `1119 passed, 0 failed, 24 skipped`
  - `cargo test --doc`: PASS (`0` doc-tests)

## How to continue in the next session

1. **Resume `security-hardening` at Group 3** (`3. Legacy security, hardened` — tasks `3.1`–`3.5` in [tasks.md](specs/security-hardening/tasks.md)) via `/mmhmem-recap` + `/kiro-impl` or direct execution.
2. **Remaining groups in `security-hardening`:**
   - **Group 3 (`3.1`–`3.5`):** 128-bit RC4 only in `legacy_security.rs`, key enforcement/discovery inside `LegacyStream`, `WithPassword` vs `OnHostScreen` sign-in in `client.rs`, `SessionSecurity::Legacy` terminal handling in `session.rs`, and legacy identity review (`observe` + `commands/peer_identity.rs`).
   - **Group 4 (`4.1`–`4.4`):** desktop bounds at connect/reconnect/reactivation, share path gate (`lexically_inside`), symlink/junction tests + Windows link count, and unknown drive device admission in the share worker.
   - **Group 5 (`5.1`–`5.2`):** remove `get_connection_password` + add `tauri.test.ts` guard, configure `app.security.csp` / `devCsp` in `tauri.conf.json`.
   - **Group 6 (`6.1`–`6.4`):** frontend `IdentityRefusalPanel`, `DocumentTabs` legacy badge + `SecurityStatus`, `ServerIdentityDialog` legacy key warning, and `color-accent.ts`.
   - **Group 7 (`7.1`–`7.2`):** full gates, stale-comment/log sweep, and release-build walk against real hosts (self-signed TLS host + ZEAL Legacy host).
3. **Per-task & boundary workflow:**
   - Follow red-green-refactor TDD, run the Rust/frontend gates, and run an independent `kiro-review` check per sub-task before marking `[x]` in `tasks.md`.
   - Stage explicit files and commit one commit per sub-task on `master`.
   - Save an `mmhmem` checkpoint (`project: "1-1"`, `agent_harness: "codex"`) after tasks and at group boundaries.
   - **Hold at each task-group boundary** per [workflow.md](steering/workflow.md) so the next group starts in a fresh context.

## Deferred & other open tracks

- **Deferred from `security-hardening` to a follow-up spec:** `SharedFrame::new` `u32` overflow bounds, graphics pipeline surface budgets, and `SSLKEYLOGFILE` handling on session TLS.
- **`rdp-h264-zero-copy`:** macOS is built and GPU-tested through `9.3` (real H.264 session + `9.4` measurements pending); Linux is built through `10.1` (`10.2` Vulkan DMA-BUF import with Intel Y-tiled NV12 modifier `0x100000000000002`, real H.264 session, and `10.3` measurements pending — see `git show 18f340c:.kiro/handover.md` and `specs/rdp-h264-zero-copy/validation.md`).
- **Older open items:** macOS `/dev/fd` share tests, Windows Super-as-Ctrl low-level hook, `rdp-folder-sharing` tasks `6`/`7.5`/`7.6`, and the Lesscode backlog remain as recorded in `git show 18f340c:.kiro/handover.md`.

## Essential working & build rules

- **Git:** work on `master` only; push only to `norandom/1-1` (`origin` on Linux / `fork` on Windows), never upstream `CREVIOS/drift-rdp`, and only when asked.
- **Rust gates (run from `src-tauri/`):**
  - `cargo fmt --check`
  - `rustfmt --edition 2024 --check src/rdp/session/{tap_differential,manual_redraw,manual_pause_traffic,hardware_failure}.rs`
  - `cargo clippy --all-targets -- -D warnings`
  - `cargo check --features test-support --all-targets`
  - `cargo nextest run` and `cargo test --doc`
- **Frontend gates (Groups 5–7, from repo root):** `npx vitest run`, `npx tsc --noEmit`.
- **Linux local builds:** the user's shell may export `CC=icx`/`CXX=icpx` (which breaks `ring`); build with `CC=gcc CXX=g++ npx tauri build --bundles deb`. Never use `dbus-run-session` on Hyprland (crashes `xdg-desktop-portal-hyprland`).
- **Windows:** native PowerShell (`pwsh`) only, never WSL/Git Bash; disposable build outputs under `D:/BuildArtifacts/...`.
