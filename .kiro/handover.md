# 1-1 Handover (12 December 2026)

This handover replaces the Group 5 boundary note for continuing `security-hardening` in a fresh session. Previous handovers stay in git history at `git show 3d5b812:.kiro/handover.md` (Group 5 state), `git show ff894a2:.kiro/handover.md` (Group 4 state), `git show 0722f7a:.kiro/handover.md` (Group 3 state), `git show d028876:.kiro/handover.md` (Group 2 state), and `git show 18f340c:.kiro/handover.md` (the multi-track note before it).

## Where things stand

- **Branch:** `master` at `04f69a1` (28 unpushed commits ahead of `origin/master` `ddc5bbf` before this handover commit; do not push unless asked).
- **Active spec:** `security-hardening` ([spec.json](specs/security-hardening/spec.json): `approvals.tasks.approved = true`, `ready_for_implementation = true`).
  - Spec documents: [requirements.md](specs/security-hardening/requirements.md), [design.md](specs/security-hardening/design.md), [tasks.md](specs/security-hardening/tasks.md), [research.md](specs/security-hardening/research.md), [validation.md](specs/security-hardening/validation.md).
  - Steering rules: [workflow.md](steering/workflow.md), [tech.md](steering/tech.md), [structure.md](steering/structure.md).
- **Completed — Groups 1–5 (committed on `master`):**
  - **Group 1 (`1.1`–`1.3`):** `5011e86`, `078d775`, `1303722` (identity kinds & pin store, `DesktopSize`, `ColorAccent`).
  - **Group 2 (`2.1`–`2.3`):** `8ded5b0`, `7479821`, `f862fc7` (`VerifiedTls`, `IdentityRefusal`, `ConnectionTrust`, `IdentitySource`, `SessionSecurity::Tls`, terminal refusals).
  - **Group 3 (`3.1`–`3.5`):** `bac7225`, `d20024d`, `b4322bd`, `b319ce8`, `a64d360` (128-bit RC4 only, `LegacyTrust`/`LegacyObservation`/`LegacyReport`, legacy sign-in from saved identity, `SessionSecurity::Legacy`, `identity_review::observe`).
  - **Group 4 (`4.1`–`4.4`):** `46e0b2b`, `6d23d4f`, `2fbd500`, `8564e9a` (`DesktopSize::announced` enforcement, lexical share path gate, Unix/Windows link & junction confinement, unknown drive device admission).
  - **Group 5 (`5.1`–`5.2`):** `678ed2c`, `3e7408b` (`get_connection_password` removal + password boundary test, `app.security.csp`/`devCsp` + `window_policy.rs` + Linux release/dev start-screen CSP verification).
- **Completed — Group 6 (`6. The window's side`, all reviewed `kiro-review` APPROVED and committed on `master`):**
  - `661dba0` (**6.1**): mirrored `KeyKind`, `IdentityRefusal`, `SessionSecurity`, and optional `security`/`identityRefusal` on `SessionInfo` in `src/types.ts`; added `IdentityRefusalPanel` (`src/components/session/IdentityRefusalPanel.tsx`, with `data-local-input="true"` and refusal-keyed `reviewingKey`/`confirmedKey` state); wired refusal rendering into `SessionCanvas` error state and `useConnectAction().connectById` in `SessionView`; gated `SessionCanvas` window keyboard subscription (`subscribeCanvasKeyboard`) off when no `<canvas>` is rendered (`error`/`connecting`/`disconnected`) so `Tab` and `Ctrl+C`/`Cmd+C` fingerprint copying work cleanly; added minimal backwards-compatible `onConfirmed?: () => void` on `ServerIdentityDialog` (Round 1 REJECTED on keyboard capture & missing `data-local-input`; remediated; Round 2 APPROVED).
  - `ded7e5f` (**6.2**): added `SecurityStatus` (`src/components/layout/SecurityStatus.tsx`) mounted beside `KeyboardStatus` in `StatusBar` showing confirmed/unconfirmed legacy status text (nothing for TLS, non-connected, or non-session routes); added persistent `"Legacy security: weak encryption"` badge on connected legacy tabs in `DocumentTabs`; verified persistence in `App` with sidebar, top toolbar, and bottom bar hidden and fullscreen via `document.documentElement.requestFullscreen()` (Round 1 APPROVED).
  - `9c80edd` (**6.3**): added `kind: KeyKind` and `keyBits: number | null` to `ServerIdentityReview` in `src/types.ts`; updated `ServerIdentityDialog` to display `"Legacy RDP key, N bits"` (or `"Legacy RDP key"` if `keyBits` is null) and a weak-key `role="alert"` warning below 2048 bits while leaving `tls-spki` identical; added `ServerIdentityDialog.test.ts` and updated existing `ServerIdentityReview` test fixtures (Round 1 APPROVED).
  - `04f69a1` (**6.4**): added `src/lib/color-accent.ts` (`DEFAULT_ACCENT`, `isAccent`, `accentOrDefault`, `translucentAccent`) matching backend `ColorAccent::parse` (`#rgb`, `#rrggbb`, `#rrggbbaa`, ASCII hex only); applied across `DashboardCard`, `ConnectionForm`, `QuickConnect` (`'22'` suffix derived only from 7-character `#rrggbb` values), and `host-command.ts` (write omits invalid accents, read drops them to `null` without failing host import); verified with all Rust backend accepted/refused vectors + component tests (Round 1 APPROVED).
- **Fresh verification (after `04f69a1`, Linux):**
  - Rust (`src-tauri/`):
    - `cargo fmt --check`: PASS
    - `rustfmt --edition 2024 --check src/rdp/folder_share/tests.rs src/rdp/folder_share/tests/policy/operations.rs src/rdp/session/{tap_differential,manual_redraw,manual_pause_traffic,hardware_failure}.rs`: PASS
    - `cargo clippy --all-targets -- -D warnings`: PASS
    - `cargo check --features test-support --all-targets`: PASS
    - `cargo nextest run`: `1143 passed, 0 failed, 24 skipped`
    - `cargo test --doc`: PASS (`0` doc-tests)
  - Frontend (repo root):
    - `npm run build` (`tsc -b && vite build`): PASS
    - `npx vitest run`: `73 files, 744 passed`
    - `npx tsc --noEmit` & `npx tsc -p tsconfig.app.json --noEmit`: PASS
    - `npx eslint src/`: PASS (note: `eslint .` scans `src-tauri/target/` build artifacts if present locally; CI filters `src-tauri/target`)

## How to continue in the next session

1. **Resume `security-hardening` at Group 7** (`7. Validation` — tasks `7.1`–`7.2` in [tasks.md](specs/security-hardening/tasks.md)) via `/mmhmem-recap` + `/kiro-impl` or direct execution.
2. **Remaining tasks in `security-hardening`:**
   - **Task `7.1` (Run the gates and remove what the change made stale):**
     - Run all Rust (`cargo nextest run`, `cargo test --doc`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, `cargo check --features test-support --all-targets`) and frontend (`npx vitest run`, `npx tsc --noEmit`, `npx tsc -p tsconfig.app.json --noEmit`, `npx eslint src/`, `npm run build`) gates.
     - Sweep and update stale comments/log text so nothing still claims a desktop permits self-signed hosts or that Legacy security is simply `"not authenticated"` — known locations to check and clean up include:
       - `src-tauri/src/store/connections.rs:221`
       - `src-tauri/src/rdp/client.rs` (`negotiation_failure_text` and any legacy comments/logs)
       - `src-tauri/src/rdp/session.rs:3421`
       - `src/types.ts:80` (`/** Automatic is TLS with NLA where offered; Legacy is RC4 for hosts that refuse both, without server authentication. */` — check frontend comments/UI text too!)
     - Search every log statement added/touched by `security-hardening` to confirm no password is ever logged (Req `1.11`).
     - Record the gate and search results in [validation.md](specs/security-hardening/validation.md).
   - **Task `7.2` (Check the built app against real hosts):**
     - Walk the release build through connect, session, settings, import, folder share review, and update check with the console open on Linux (and macOS/Windows where a machine is at hand; explicitly name any system/step not checked).
     - Test against lab hosts (self-signed TLS host refused → reviewed → connected again from session view; ZEAL / legacy host connecting without password before review and with password after, plus verifying the legacy badge stays visible in fullscreen and with sidebar/toolbar/bottom bar hidden). Precondition: a person at the window and the two lab hosts — any unavailable system or lab host must be explicitly recorded as not checked in [validation.md](specs/security-hardening/validation.md).
     - Match all 17 open findings of the 2026-12-10 Sunfire Review scan against the tasks that closed them in [validation.md](specs/security-hardening/validation.md), noting follow-up scan by maintainer.
     - Keep native Windows check of Task `4.3` and Windows/macOS CSP checks accurately tracked in [validation.md](specs/security-hardening/validation.md).
3. **Per-task & completion workflow:**
   - Follow red-green-refactor TDD where applicable, run the Rust + frontend gates, include verbatim verification evidence / `RED_PHASE_OUTPUT` in review reports, and run an independent `kiro-review` check per sub-task before marking `[x]` in `tasks.md`.
   - Stage explicit files and commit one commit per sub-task on `master`.
   - Save an `mmhmem` checkpoint (`project: "1-1"`, `agent_harness: "opencode"`) after tasks and at completion.
   - After Group 7 completes, run `/kiro-validate-impl security-hardening` (honoring `MANUAL_VERIFY_REQUIRED` if lab hosts or macOS/Windows hardware are unavailable in the session).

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
