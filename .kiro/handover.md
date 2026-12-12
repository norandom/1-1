# 1-1 Handover (12 December 2026)

This handover replaces the Group 6 boundary note after completing all implementation and Linux validation work for `security-hardening`. Previous handovers stay in git history at `git show 534a870:.kiro/handover.md` (Group 6 state), `git show 3d5b812:.kiro/handover.md` (Group 5 state), `git show ff894a2:.kiro/handover.md` (Group 4 state), `git show 0722f7a:.kiro/handover.md` (Group 3 state), `git show d028876:.kiro/handover.md` (Group 2 state), and `git show 18f340c:.kiro/handover.md` (the multi-track note before it).

## Where things stand

- **Branch:** `master` at `a00bdde` (32 unpushed commits ahead of `origin/master` `ddc5bbf` before this handover commit; do not push unless asked).
- **Spec `security-hardening` — implementation complete (30/30 tasks `[x]`), `/kiro-validate-impl` = `MANUAL_VERIFY_REQUIRED`:**
  - Spec documents: [requirements.md](specs/security-hardening/requirements.md), [design.md](specs/security-hardening/design.md), [tasks.md](specs/security-hardening/tasks.md), [research.md](specs/security-hardening/research.md), [validation.md](specs/security-hardening/validation.md).
  - Steering rules: [workflow.md](steering/workflow.md), [tech.md](steering/tech.md), [structure.md](steering/structure.md).
  - **Groups 1–6 (committed on `master`, all `kiro-review` APPROVED):**
    - **Group 1 (`1.1`–`1.3`):** `5011e86`, `078d775`, `1303722` (identity kinds & pin store, `DesktopSize`, `ColorAccent`).
    - **Group 2 (`2.1`–`2.3`):** `8ded5b0`, `7479821`, `f862fc7` (`VerifiedTls`, `IdentityRefusal`, `ConnectionTrust`, `IdentitySource`, `SessionSecurity::Tls`, terminal refusals).
    - **Group 3 (`3.1`–`3.5`):** `bac7225`, `d20024d`, `b4322bd`, `b319ce8`, `a64d360` (128-bit RC4 only, `LegacyTrust`/`LegacyObservation`/`LegacyReport`, legacy sign-in from saved identity, `SessionSecurity::Legacy`, `identity_review::observe`).
    - **Group 4 (`4.1`–`4.4`):** `46e0b2b`, `6d23d4f`, `2fbd500`, `8564e9a` (`DesktopSize::announced` enforcement, lexical share path gate, Unix/Windows link & junction confinement, unknown drive device admission).
    - **Group 5 (`5.1`–`5.2`):** `678ed2c`, `3e7408b` (`get_connection_password` removal + password boundary test, `app.security.csp`/`devCsp` + `window_policy.rs` + Linux release/dev start-screen CSP verification).
    - **Group 6 (`6.1`–`6.4`):** `661dba0`, `ded7e5f`, `9c80edd`, `04f69a1` (`IdentityRefusalPanel` + keyboard capture gating, `SecurityStatus` + persistent `DocumentTabs` legacy badge, legacy key size & weak-key alert in `ServerIdentityDialog`, `src/lib/color-accent.ts` across UI & host command).
  - **Group 7 (`7. Validation`, reviewed `kiro-review` APPROVED and committed on `master`):**
    - `5dc0732` (**7.1**): removed stale self-signed/legacy comments, docstrings, and UI copy (`rdp/client.rs`, `rdp/legacy_security.rs`, `rdp/session.rs`, `store/connections.rs`, `src/types.ts`, `HostProfileFields.tsx`, `host-experience.test.ts`); audited all 9 added/modified log statements across `5011e86^..HEAD` (0 passwords logged, Req `1.11`); recorded full gate & audit evidence in [validation.md](specs/security-hardening/validation.md).
    - `ee2fc03` (**7.2**): built fresh Linux release binary & `.deb` (`src-tauri/target/release/rdp-client`, `1-1_0.2.0-beta.2_amd64.deb`, 15.23 MiB); verified live Linux release run (`0` CSP/console security errors; live self-signed TLS refusal → review → connect-again verified on `10.0.0.62:3389` and `10.0.0.58:3389` with clean in-place reactivation); recorded per-system matrix with explicit `not checked` items and mapped all 17 open findings from the 2026-12-10 Sunfire Review scan (`20261210-114506-47d12f`) to their closing tasks/commits in [validation.md](specs/security-hardening/validation.md).
  - **Post-validation design cleanup:**
    - `a00bdde`: moved `LegacyIdentity` into `src-tauri/src/rdp/client.rs` (re-exported via `pub use crate::rdp::client::LegacyIdentity` in `rdp/session.rs`) to eliminate the upward `client → session` import against `design.md:54`, and moved `tls.into_verified(&saved_identity)` inside the existing 15-second TLS timeout per `design.md:205`.
- **Fresh verification (Linux, after `a00bdde`):**
  - Rust (`src-tauri/`):
    - `cargo fmt --check`: PASS
    - `rustfmt --edition 2024 --check src/rdp/folder_share/tests.rs src/rdp/folder_share/tests/policy/operations.rs src/rdp/session/{tap_differential,manual_redraw,manual_pause_traffic,hardware_failure}.rs`: PASS
    - `cargo clippy --all-targets -- -D warnings`: PASS
    - `cargo check --features test-support --all-targets`: PASS
    - `cargo nextest run`: `1143 passed, 0 failed, 24 skipped`
    - `cargo test --doc`: PASS (`0` doc-tests)
  - Frontend (repo root, unchanged since `5dc0732` / re-verified at `ee2fc03`):
    - `npm run build` (`tsc -b && vite build`): PASS
    - `npx vitest run`: `73 files, 745 passed`
    - `npx tsc --noEmit` & `npx tsc -p tsconfig.app.json --noEmit`: PASS
    - `npx eslint src/`: PASS

## Remaining `MANUAL_VERIFY_REQUIRED` gates for `security-hardening`

Code, unit/integration/UI tests, cross-task contracts, dependency direction, and boundary audit are all green (0 code defects). The following non-Linux / manual / external checks remain recorded as `not checked` in [validation.md](specs/security-hardening/validation.md) before calling feature-level `GO`:

1. **Windows:** Run native Windows CI/host verification for `#[cfg(windows)]` Task `4.3` (`policy::link_count`, `windows_root::*`, and junction confinement tests) and walk the Windows WebView2 release build across all 6 screens + lab hosts.
2. **macOS:** Walk the macOS WKWebView release build across all 6 screens + lab hosts.
3. **Linux:** Exercise the remaining 4 release screens not individually confirmed in Task `7.2` (**Settings**, **Import**, **Folder share review**, **Update check**).
4. **Live Legacy (ZEAL) lab host:** Verify unconfirmed no-password sign-in, review/confirm + automatic sign-in, and fullscreen + hidden-chrome legacy badge persistence (Reqs `2.7`, `2.8`, `2.10`, `2.11`).
5. **Security scan:** Maintainer re-run of the Sunfire Review depth scan (follow-up to `20261210-114506-47d12f`) to independently confirm closure of all 17 findings.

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
- **Frontend gates (from repo root):** `npm run build`, `npx vitest run`, `npx tsc --noEmit`, `npx tsc -p tsconfig.app.json --noEmit`, `npx eslint src/`.
- **Linux local builds:** the user's shell may export `CC=icx`/`CXX=icpx` (which breaks `ring`); build with `CC=gcc CXX=g++ npx tauri build --bundles deb`. Never use `dbus-run-session` on Hyprland (crashes `xdg-desktop-portal-hyprland`).
- **Windows:** native PowerShell (`pwsh`) only, never WSL/Git Bash; disposable build outputs under `D:/BuildArtifacts/...`.
