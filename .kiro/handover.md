# 1-1 Handover (11 December 2026)

This handover replaces the Group 2 boundary note for continuing `security-hardening` in a fresh session. The previous handovers stay in git history at `git show d028876:.kiro/handover.md` (Group 2 state) and `git show 18f340c:.kiro/handover.md` (the multi-track note before it).

## Where things stand

- **Branch:** `master` at `a64d360` (15 unpushed commits ahead of `origin/master` `ddc5bbf`; do not push unless asked).
- **Active spec:** `security-hardening` ([spec.json](specs/security-hardening/spec.json): `approvals.tasks.approved = true`, `ready_for_implementation = true`).
  - Spec documents: [requirements.md](specs/security-hardening/requirements.md), [design.md](specs/security-hardening/design.md), [tasks.md](specs/security-hardening/tasks.md), [research.md](specs/security-hardening/research.md).
  - Steering rules: [workflow.md](steering/workflow.md), [tech.md](steering/tech.md), [structure.md](steering/structure.md).
- **Completed — Group 1 (`1. Foundation`, committed on `master`):**
  - `5011e86` (**1.1**): `KeyKind`, `LegacyKeyId`, `SavedIdentity`, `ObservedIdentity` in `src-tauri/src/rdp/peer_identity.rs`; versioned `PinRecord` / `PinStore::{saved, select, offer}` and `IdentityReview::{kind, key_bits}` in `src-tauri/src/rdp/peer_identity/pins.rs`; the review command bridge.
  - `078d775` (**1.2**): `MAX_DESKTOP_AXIS = 8192`, `DesktopSize`, `OversizedDesktop` in `src-tauri/src/rdp/display.rs`; bounded `FrameBuffer` and its 4 callers in `src-tauri/src/rdp/session.rs`.
  - `1303722` (**1.3**): `ColorAccent` and `lenient_accent` in `src-tauri/src/store/connections.rs` and `src-tauri/src/store/library.rs`.
- **Completed — Group 2 (`2. The server proves its identity on the session's TLS connection`, committed on `master`):**
  - `8ded5b0` (**2.1**), `7479821` (**2.2**), `f862fc7` (**2.3**): `VerifiedTls`, `IdentityRefusal`, `ConnectionTrust`, `IdentitySource`, `SessionSecurity::Tls`, terminal refusals; handover replaced at `d028876`.
- **Completed — Group 3 (`3. Legacy security, hardened`, committed on `master`):**
  - `bac7225` (**3.1**): the GCC security block offers and accepts 128-bit RC4 alone; the 40/56-bit key paths and salting are gone from `legacy_security/crypto.rs`; a server answer of 40 bits, 56 bits, FIPS or an unknown method fails the exchange with the strength in the text, and the transcoder's `refused` latch keeps every later PDU off the wire.
  - `d20024d` (**3.2**): `LegacyTrust {Pinned, Unpinned, Discover}`, `LegacyObservation {key, key_bits, matched}`, `KeyMatch`, `LegacyReport` in `legacy_security.rs`; `LegacyKeyId::of` (SHA-256 over the modulus little-endian without padding, then the exponent LE32) in `peer_identity.rs`; `begin` writes the report before it applies the trust; a different key and discovery stop before the Security Exchange; `LegacyStream::new(stream, trust, report)`.
  - `b4322bd` (**3.3**): `legacy_sign_in` decides from the saved identity before a socket opens — a confirmed legacy key signs in with the password and pins the exchange, none signs in on the host's screen with no password sent, a confirmed TLS or unknown entry refuses as `Changed`; `finish_legacy_connection` turns a report `Different` into `IdentityRefused(Changed)` with both fingerprints; `RealSessionLegacy` carries `identity: LegacyIdentity`.
  - `b319ce8` (**3.4**): both connect paths set `SessionSecurity::Legacy { identity }`; a refused legacy identity stays terminal (2.3's loop break, kind-agnostic).
  - `a64d360` (**3.5**): `identity_review::observe` (new `src-tauri/src/rdp/identity_review.rs`) and `client::discover_legacy_key` — the review observes by the host's Security setting, TLS discovery as today or the legacy exchange up to the server's key with no credential and nothing sent after it; `commands/peer_identity.rs` selects, observes and offers (the 1.1 bridge is gone).
  - The scripted legacy host lives in `client.rs`'s tests (`legacy_negotiation`, `legacy_host_through_sign_in`), sharing the throwaway 512-bit key and server-side decryptor with `legacy_security::tests` (now `pub(crate)`).
- **Fresh verification (after `a64d360`, Linux, `src-tauri/`):**
  - `cargo fmt --check`: PASS
  - `rustfmt --edition 2024 --check src/rdp/session/{tap_differential,manual_redraw,manual_pause_traffic,hardware_failure}.rs`: PASS
  - `cargo clippy --all-targets -- -D warnings`: PASS
  - `cargo check --features test-support --all-targets`: PASS
  - `cargo nextest run`: `1131 passed, 0 failed, 24 skipped`
  - `cargo test --doc`: PASS (`0` doc-tests)

## How to continue in the next session

1. **Resume `security-hardening` at Group 4** (`4. Bound what a server can ask for` — tasks `4.1`–`4.4` in [tasks.md](specs/security-hardening/tasks.md)) via `/mmhmem-recap` + `/kiro-impl` or direct execution.
2. **Remaining groups in `security-hardening`:**
   - **Group 4 (`4.1`–`4.4`):** desktop bounds at connect/reconnect/reactivation (`DesktopSize::announced` before `DecodedImage::new`, `DesktopRefused` terminal), share path gate (`lexically_inside`), symlink/junction tests + Windows link count, and unknown drive device admission in the share worker. 4.3 and 4.4 both add to the Unix share tests — keep them sequential.
   - **Group 5 (`5.1`–`5.2`):** remove `get_connection_password` + add `tauri.test.ts` guard, configure `app.security.csp` / `devCsp` in `tauri.conf.json`.
   - **Group 6 (`6.1`–`6.4`):** frontend `IdentityRefusalPanel`, `DocumentTabs` legacy badge + `SecurityStatus`, `ServerIdentityDialog` legacy key warning, and `color-accent.ts`. Mirrored types in `src/types.ts`: `SessionSecurity`, `IdentityRefusal`, both optional on `SessionInfo` — the backend fields already exist and serialize camelCase.
   - **Group 7 (`7.1`–`7.2`):** full gates, stale-comment/log sweep (no text may still say the legacy host is simply "not authenticated" — see `store/connections.rs:221`, `client.rs` `negotiation_failure_text`, `session.rs:3421`), and release-build walk against real hosts (self-signed TLS host + ZEAL Legacy host).
3. **Per-task & boundary workflow:**
   - Follow red-green-refactor TDD, run the Rust/frontend gates, and run an independent `kiro-review` check per sub-task before marking `[x]` in `tasks.md`.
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
  - `rustfmt --edition 2024 --check src/rdp/session/{tap_differential,manual_redraw,manual_pause_traffic,hardware_failure}.rs`
  - `cargo clippy --all-targets -- -D warnings`
  - `cargo check --features test-support --all-targets`
  - `cargo nextest run` and `cargo test --doc`
- **Frontend gates (Groups 5–7, from repo root):** `npx vitest run`, `npx tsc --noEmit`.
- **Linux local builds:** the user's shell may export `CC=icx`/`CXX=icpx` (which breaks `ring`); build with `CC=gcc CXX=g++ npx tauri build --bundles deb`. Never use `dbus-run-session` on Hyprland (crashes `xdg-desktop-portal-hyprland`).
- **Windows:** native PowerShell (`pwsh`) only, never WSL/Git Bash; disposable build outputs under `D:/BuildArtifacts/...`.
