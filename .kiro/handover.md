# 1-1 Handover (11 December 2026)

This handover replaces the Group 4 boundary note for continuing `security-hardening` in a fresh session. Previous handovers stay in git history at `git show ff894a2:.kiro/handover.md` (Group 4 state), `git show 0722f7a:.kiro/handover.md` (Group 3 state), `git show d028876:.kiro/handover.md` (Group 2 state), and `git show 18f340c:.kiro/handover.md` (the multi-track note before it).

## Where things stand

- **Branch:** `master` at `3e7408b` (23 unpushed commits ahead of `origin/master` `ddc5bbf` before this handover commit; do not push unless asked).
- **Active spec:** `security-hardening` ([spec.json](specs/security-hardening/spec.json): `approvals.tasks.approved = true`, `ready_for_implementation = true`).
  - Spec documents: [requirements.md](specs/security-hardening/requirements.md), [design.md](specs/security-hardening/design.md), [tasks.md](specs/security-hardening/tasks.md), [research.md](specs/security-hardening/research.md), [validation.md](specs/security-hardening/validation.md).
  - Steering rules: [workflow.md](steering/workflow.md), [tech.md](steering/tech.md), [structure.md](steering/structure.md).
- **Completed — Groups 1–4 (committed on `master`):**
  - **Group 1 (`1.1`–`1.3`):** `5011e86`, `078d775`, `1303722` (identity kinds & pin store, `DesktopSize`, `ColorAccent`).
  - **Group 2 (`2.1`–`2.3`):** `8ded5b0`, `7479821`, `f862fc7` (`VerifiedTls`, `IdentityRefusal`, `ConnectionTrust`, `IdentitySource`, `SessionSecurity::Tls`, terminal refusals).
  - **Group 3 (`3.1`–`3.5`):** `bac7225`, `d20024d`, `b4322bd`, `b319ce8`, `a64d360` (128-bit RC4 only, `LegacyTrust`/`LegacyObservation`/`LegacyReport`, legacy sign-in from saved identity, `SessionSecurity::Legacy`, `identity_review::observe`).
  - **Group 4 (`4.1`–`4.4`):** `46e0b2b`, `6d23d4f`, `2fbd500`, `8564e9a` (`DesktopSize::announced` enforcement, lexical share path gate, Unix/Windows link & junction confinement, unknown drive device admission).
- **Completed — Group 5 (`5. Restrict the app window`, all reviewed `kiro-review` APPROVED and committed on `master`):**
  - `678ed2c` (**5.1**): removed `get_connection_password` from `src-tauri/src/commands/connection.rs`, its registration from `src-tauri/src/lib.rs`, and `getConnectionPassword` from `src/lib/tauri.ts` while keeping `has_saved_password` / `hasSavedPassword`; added password-access boundary tests in `src/lib/__tests__/tauri.test.ts` verifying no `tauri.ts` export or `invoke` call targets any password command other than `has_saved_password` (Round 1 REJECTED on missing verbatim `RED_PHASE_OUTPUT` + non-blocking `invokeCallCount` suggestion; remediated; Round 2 APPROVED).
  - `3e7408b` (**5.2**): configured `app.security.csp` and `app.security.devCsp` in `src-tauri/tauri.conf.json` (object form with string arrays per directive, matching `design.md` "Window policy" and avoiding `tauri-utils`'s single-token inline `'self'` duplication); added `src-tauri/tests/window_policy.rs`; verified both Linux release (`CC=gcc CXX=g++ npx tauri build --bundles deb` → `src-tauri/target/release/rdp-client`, `tauri://localhost`, including negative-control probe confirming `connect-src` and inline `script-src-elem` are blocked with `disposition=enforce`) and development (`npm run dev` + debug `rdp-client`) start screens render with 0 CSP violations and 0 console errors; recorded results in [validation.md](specs/security-hardening/validation.md).
- **Fresh verification (after `3e7408b`, Linux):**
  - Rust (`src-tauri/`):
    - `cargo fmt --check`: PASS
    - `rustfmt --edition 2024 --check src/rdp/folder_share/tests.rs src/rdp/folder_share/tests/policy/operations.rs src/rdp/session/{tap_differential,manual_redraw,manual_pause_traffic,hardware_failure}.rs`: PASS
    - `cargo clippy --all-targets -- -D warnings`: PASS
    - `cargo check --features test-support --all-targets`: PASS
    - `cargo nextest run`: `1143 passed, 0 failed, 24 skipped`
    - `cargo test --doc`: PASS (`0` doc-tests)
  - Frontend (repo root):
    - `npx vitest run`: `66 files, 690 passed`
    - `npx tsc --noEmit` & `npx tsc -p tsconfig.app.json --noEmit`: PASS
    - `npx eslint src/`: PASS (note: `eslint .` scans `src-tauri/target/` build artifacts if present locally; CI filters `src-tauri/target`)

## How to continue in the next session

1. **Resume `security-hardening` at Group 6** (`6. The window's side` — tasks `6.1`–`6.4` in [tasks.md](specs/security-hardening/tasks.md)) via `/mmhmem-recap` + `/kiro-impl` or direct execution.
2. **Remaining groups in `security-hardening`:**
   - **Group 6 (`6.1`–`6.4`):**
     - `6.1`: Mirror `KeyKind`, `IdentityRefusal`, `SessionSecurity` (and optional `security` / `identityRefusal` on `SessionInfo`) in `src/types.ts` (backend already serializes camelCase), add `IdentityRefusalPanel` (`src/components/session/`), wire into `SessionCanvas` error state with `"Review server identity"` opening `ServerIdentityDialog` and switching primary action to `"Connect again"` after confirmation (only message + `"Connect again"` for `storeUnreadable`), plus Vitest component tests.
     - `6.2`: Add persistent `"Legacy security: weak encryption"` badge on legacy tabs in `DocumentTabs` and `SecurityStatus` (`src/components/layout/`, mounted in `StatusBar` beside `KeyboardStatus`) for confirmed/unconfirmed legacy sessions (nothing for TLS), plus Vitest tests.
     - `6.3`: Extend `ServerIdentityDialog` to display a legacy key label with key size (`keyBits`) and warn below 2048 bits that the key itself is weak (TLS unchanged), plus Vitest tests.
     - `6.4`: Add `src/lib/color-accent.ts` (`isAccent`, `accentOrDefault`, `DEFAULT_ACCENT`) matching backend `ColorAccent::parse`, apply across `DashboardCard`, `ConnectionForm`, `QuickConnect` (apply `'22'` translucent suffix only on 7-char `#rrggbb`), and `host-command.ts` (write and read), plus Vitest tests.
   - **Group 7 (`7.1`–`7.2`):** full gates, stale-comment/log sweep (no text may still say the legacy host is simply `"not authenticated"` — see `store/connections.rs:221`, `client.rs` `negotiation_failure_text`, `session.rs:3421`, plus log check for no passwords), and release-build walk against real hosts (self-signed TLS host + ZEAL Legacy host) + native Windows check of Task 4.3 and Windows/macOS CSP checks (`validation.md`).
3. **Per-task & boundary workflow:**
   - Follow red-green-refactor TDD, run the Rust + frontend gates, include verbatim `RED_PHASE_OUTPUT` in review reports, and run an independent `kiro-review` check per sub-task before marking `[x]` in `tasks.md`.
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
- **Frontend gates (Groups 5–7, from repo root):** `npx vitest run`, `npx tsc --noEmit`, `npx tsc -p tsconfig.app.json --noEmit`, `npx eslint src/`.
- **Linux local builds:** the user's shell may export `CC=icx`/`CXX=icpx` (which breaks `ring`); build with `CC=gcc CXX=g++ npx tauri build --bundles deb`. Never use `dbus-run-session` on Hyprland (crashes `xdg-desktop-portal-hyprland`).
- **Windows:** native PowerShell (`pwsh`) only, never WSL/Git Bash; disposable build outputs under `D:/BuildArtifacts/...`.
