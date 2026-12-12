# Security Hardening Validation Notes

## Task 4.3 — Folder share link/mount confinement and Windows link count

- **Linux (`x86_64-unknown-linux-gnu`)**:
  - `rdp::folder_share::unix::tests::symlinks_pointing_outside_are_refused_for_open_list_and_rename` passes against the real `NixRdpdrBackend` (pre-existing symlinks and symlinks swapped in after the share began are refused for open, directory listing, and rename without following the link, with identical status whether or not the outside target exists).
  - `rdp::folder_share::path_gate_tests::dos_path_below_requires_strict_descendant_on_component_boundary` passes on Linux, pinning the strict-descendant DOS final-path check used by Windows `policy::link_count`.
- **Windows**: **not checked on Windows** (no native Windows runner or MinGW C toolchain on this Linux dev host). `windows_root::final_path_of`, `windows_root::handle_resolves_below`, `windows_root::is_reparse_point`, `policy::link_count`, `folder_share::tests::links::link_count_through_a_junction_below_the_root_is_an_error`, and `folder_share::tests::policy::operations::junctions_pointing_outside_are_refused_for_open_list_and_rename` are gated under `#[cfg(windows)]` / `#[cfg(all(test, windows))]` and must be verified on the native Windows CI job.

## Task 5.2 — Window Content Security Policy (`app.security.csp` and `app.security.devCsp`)

- **Configuration tests (`src-tauri/tests/window_policy.rs`)**:
  - `release_csp_matches_window_policy_design` and `dev_csp_adds_only_what_the_vite_dev_server_needs` pass, pinning the exact directive map and source lists in `src-tauri/tauri.conf.json` against `design.md` ("Window policy") and Requirements `3.1`, `3.2`, `3.4`.
- **Linux (`x86_64-unknown-linux-gnu`, WebKitGTK 4.1) start-screen checks**:
  - **Release build** (`CC=gcc CXX=g++ npx tauri build --bundles deb` → `src-tauri/target/release/rdp-client`, `tauri://localhost`): started and rendered the start screen (`rootChildren=1`, `styleTags=0`, `linkStylesheets=1`) with **0 CSP violations** and 0 console errors. A negative-control probe (attempting `fetch('https://example.invalid/csp-probe')` and injecting an inline `<script>`) confirmed the release policy is actively enforced (`connect-src` and `script-src-elem` both blocked with `disposition=enforce` and WebKitGTK `CONSOLE SECURITY ERROR`). No `dangerousDisableAssetCspModification` fallback was needed.
  - **Development build** (`npm run dev` on `http://localhost:5173` + debug `rdp-client`): started, connected to Vite HMR (`[vite] connected.`), and rendered the start screen (`rootChildren=1`, `styleTags=1`) with **0 CSP violations** and 0 console errors. (Note: Tauri v2 applies `app.security.devCsp` on Tauri-served HTML/data URLs; Vite's own HTTP server at `http://localhost:5173` does not send a `Content-Security-Policy` response header.)
- **Windows / macOS & full interactive walkthrough (Req 3.3)**: **not checked yet** — deferred to Task `7.2`.

## Task 7.1 — Verification gates, stale text cleanup, and log audit

### Stale comment, docstring, and UI text sweep

- **Search patterns run across `src-tauri/src/`, `src-tauri/tests/`, and `src/`**:
  - `permits self|ordinary desktop|not authenticated|unauthenticated|without server authentication|no authentication|host not verified|no check that the host`
  - `self[- ]signed|40[- ]?bit|56[- ]?bit|40BIT|56BIT`
- **Stale locations updated**:
  - `src-tauri/src/store/connections.rs:220-222`: updated `SecurityLayer::Legacy` doc comment from claiming the server is not authenticated to describing 128-bit RC4 with confirmable per-host RSA key pinning and no password sent without a confirmed key.
  - `src-tauri/src/rdp/legacy_security.rs:17-21`: updated module docstring to describe 128-bit RC4, MD5/SHA-1 MAC, absence of CA-verified certificates, per-host RSA key confirmation, and password gating rather than claiming no server authentication and unconditional password exposure.
  - `src-tauri/src/rdp/client.rs:99` and `src-tauri/src/rdp/session.rs:3484`: clarified `LegacyFramed` and `SessionTransport::Legacy` doc comments as `128-bit RC4 over plain TCP`.
  - `src-tauri/src/rdp/client.rs:498-501` (`negotiation_failure_text`): replaced `"the encryption is weak and the host is not authenticated."` with `"encryption is weak (128-bit RC4), and no password is sent until you review and confirm the host's legacy key."` (pinned by updated unit test `rdp::client::tests::a_host_that_refuses_tls_is_named_with_the_setting_that_reaches_it`).
  - `src/types.ts:82`: updated `HostProfile.security` JSDoc comment from `"without server authentication"` to describe 128-bit RC4 with confirmable legacy RSA key pinning.
  - `src/components/connections/HostProfileFields.tsx:96,126`: updated the Legacy `<option>` label (`Legacy (128-bit RC4, weak encryption)`) and `SECURITY_HELP` copy to reflect 128-bit RC4 and key confirmation before any password is sent (pinned by new unit test in `src/lib/__tests__/host-experience.test.ts`).
- **Post-cleanup grep result**:
  - Zero production comments, docstrings, UI strings, or log lines remain that claim a desktop permits self-signed hosts or that a legacy host is simply `"not authenticated"` / `"host not verified"` / `"no check that the host"`. The only matches in the tree are the negative assertions in `src-tauri/src/rdp/client.rs:1154-1155` and `src/lib/__tests__/host-experience.test.ts:84-86`.
  - Remaining matches for `self-signed` / `40-bit` / `56-bit` are intentional test fixtures/assertions and `selected_method` refusal messages naming rejected legacy strengths (Requirement `2.3`).

### Log statement audit (Requirement 1.11, Design "Monitoring")

- **Range & command**:
  - Commit range inspected: `5011e86^..HEAD` (`22fd76c..534a870`) plus working-tree edits for Task `7.1`.
  - Command: `git diff 5011e86^ -- src-tauri/src src-tauri/tests src | grep -E '^\+\+\+ b/|^\+.*(log::|tracing::|eprintln!|println!|console\.)'` (plus `-U6` context inspection for multi-line calls).
- **Every added or modified log/output statement**:
  1. `src-tauri/src/rdp/client.rs:572` — modified `log::warn!("Connecting to {} with legacy RDP security: weak encryption, 128-bit RC4", config.host);` (replaced `"host not authenticated"`; logs host only; no password).
  2. `src-tauri/src/rdp/client.rs:627` — added `log::warn!("{refusal}");` on changed legacy key (`IdentityRefusal::Changed` logs endpoint, observed fingerprint, and confirmed fingerprint; no password).
  3. `src-tauri/src/rdp/client.rs:699` — added `log::warn!("{refusal} ({error})");` on unreadable pin store (`IdentityRefusal::StoreUnreadable` logs endpoint and IO error; no password).
  4. `src-tauri/src/rdp/client.rs:714` — added `log::warn!("{refusal}");` when saved identity is TLS/Unknown on a Legacy host (`IdentityRefusal::Changed` logs endpoint and confirmed fingerprint if present; no password).
  5. `src-tauri/src/rdp/client.rs:869` — added `log::warn!("{refusal}");` on refused TLS identity (`IdentityRefusal::Unconfirmed` / `Changed` logs endpoint, observed fingerprint, and confirmed fingerprint when changed; no password).
  6. `src-tauri/src/rdp/legacy_security.rs:575` — replaced old `(not authenticated)` `log::info!` with `log::info!("Legacy RDP security: 128-bit RC4, encryption level {}, server key {} bits, identity {}", ...)` (logs encryption strength, level, RSA key bit-length, and `confirmed` / `not confirmed` / `different than the confirmed one`; no password).
  7. `src-tauri/src/rdp/folder_share/worker.rs:241` — added once-per-session `log::warn!("Folder share: refused request for unannounced device {device_id}; ...")` (and removed per-request warning in `src-tauri/src/rdp/folder_share/unix.rs`; logs device ID only; no password).
  8. `src-tauri/src/rdp/session.rs:1027` — added `log::warn!("Session {}: {}", self.id, text);` for `OversizedDesktop` refusal (logs session ID and announced dimensions; no password).
  9. `src-tauri/src/rdp/baseline.rs:1153` (test-only smoke harness) — added `eprintln!("SMOKE host{n}: connect REFUSED: {reason}");` (`reason` is `IdentityRefusal::to_string()`; no password).
- **Result**: **0 passwords or secrets** appear in any added or modified log statement. Every refused identity logs the endpoint address and fingerprint(s) via `log::warn!`, matching Requirement `1.11` and `design.md` ("Monitoring").

### Verification gates (Linux `x86_64-unknown-linux-gnu`, run fresh after all edits)

- **Rust (`src-tauri/`)**:
  - `cargo fmt --check`: PASS (exit 0, no output)
  - `rustfmt --edition 2024 --check src/rdp/folder_share/tests.rs src/rdp/folder_share/tests/policy/operations.rs src/rdp/session/tap_differential.rs src/rdp/session/manual_redraw.rs src/rdp/session/manual_pause_traffic.rs src/rdp/session/hardware_failure.rs`: PASS (exit 0, no output)
  - `cargo clippy --all-targets -- -D warnings`: PASS (exit 0; manifest warning `unused dependency ironrdp-input` only, 0 clippy warnings)
  - `cargo check --features test-support --all-targets`: PASS (exit 0)
  - `cargo nextest run`: PASS — `Summary [  20.608s] 1143 tests run: 1143 passed, 24 skipped`
  - `cargo test --doc`: PASS — `test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s`
- **Frontend (repo root)**:
  - `npm run build` (`tsc -b && vite build`): PASS (`✓ 2378 modules transformed.`, `✓ built in 2.78s`)
  - `npx vitest run`: PASS — `Test Files  73 passed (73)`, `Tests  745 passed (745)`
  - `npx tsc --noEmit`: PASS (exit 0, no output)
  - `npx tsc -p tsconfig.app.json --noEmit`: PASS (exit 0, no output)
  - `npx eslint src/`: PASS (exit 0, no output)

## Task 7.2 — Built-app walkthrough and scan-finding closure

### Release build & interactive session provenance (2026-12-12, commit `5dc0732`)

- **Linux (`x86_64-unknown-linux-gnu`)**:
  - Environment: WebKitGTK 4.1, Wayland/Hyprland, Intel(R) UHD Graphics 630 (CFL GT2) Vulkan native layer.
  - Release build: `CC=gcc CXX=g++ npx tauri build --bundles deb` succeeded cleanly at `5dc0732`, producing `src-tauri/target/release/rdp-client` and `src-tauri/target/release/bundle/deb/1-1_0.2.0-beta.2_amd64.deb` (15,970,652 bytes / 15.23 MiB).
  - Interactive release run (`RUST_LOG=info`, `2026-12-12 11:07:42`–`11:10:15`, reviewed in `/tmp/opencode/rdp-client-7.2.log`): **0** `CONSOLE SECURITY ERROR` or CSP violation messages were emitted to stderr during the entire session.
- **macOS**: **not checked** (no macOS machine at hand in this session).
- **Windows**: **not checked** (no native Windows machine at hand in this session).

### Per-system release walkthrough results

| Walkthrough step | Requirements | Linux (`x86_64`, WebKitGTK 4.1) | macOS | Windows |
|---|---|---|---|---|
| Release build & start screen (CSP / console) | 3.3 | **PASS** — fresh `.deb` / release binary launched with 0 CSP or console security errors (start screen + negative-control CSP enforcement also verified in Task `5.2`). | not checked | not checked |
| Connect screen (CSP / console) | 3.3 | **PASS** — 0 CSP violations while initiating connections to two real lab hosts. | not checked | not checked |
| Session screen (CSP / console) | 3.3 | **PASS** — 0 CSP violations; live RDP sessions rendered on the Vulkan native layer and reactivated cleanly in place. | not checked | not checked |
| Settings screen (CSP / console) | 3.3 | not checked (not individually exercised in this walkthrough). | not checked | not checked |
| Import screen (CSP / console) | 3.3 | not checked (not individually exercised in this walkthrough). | not checked | not checked |
| Folder share review (CSP / console) | 3.3 | not checked (not individually exercised in this walkthrough). | not checked | not checked |
| Update check (CSP / console) | 3.3 | not checked (not individually exercised in this walkthrough). | not checked | not checked |
| Self-signed TLS lab host: refused → reviewed → connected again from session view | 1.9, 1.10 | **PASS** — verified against two real self-signed TLS lab hosts (`10.0.0.62:3389` and `10.0.0.58:3389`; details below). | not checked | not checked |
| Legacy (ZEAL) lab host: unconfirmed host-screen sign-in → review & confirm → automatic sign-in | 2.7, 2.8 | not checked against a live legacy lab host in this session (automated scripted-server coverage in Tasks `3.3` and `3.5`). | not checked | not checked |
| Legacy session badge in fullscreen and with sidebar, toolbar, and bottom bar hidden | 2.10 | not checked against a live legacy session in this session (automated DOM/layout coverage in `src/components/session/DocumentTabs.test.ts`, Task `6.2`). | not checked | not checked |
| CSP style-element fallback (`dangerousDisableAssetCspModification: ["style-src"]`) | 3.3 | **Not needed** — no style element was blocked on Linux (0 CSP violations), so no fallback change was applied and Task `7.1` / `5.2` re-runs were not triggered. | not checked | not checked |

### Observed Linux self-signed TLS lab-host evidence (`2026-12-12 11:07:42`–`11:10:15`)

- **Lab TLS host 1 (`10.0.0.62:3389`, `SecurityProtocol(HYBRID_EX)`)**:
  - `11:07:46`: After X.224 negotiation and TLS upgrade, connection was refused **before** `mark_as_upgraded`, `connect_finalize`, and CredSSP with `[WARN] Server identity for 10.0.0.62:3389 is not confirmed yet (presented SHA256:aWEv+P0yPT8EuK70Awq9QttBmKTZnSSsca8sPrIGuPw).` (no password logged).
  - `11:07:52`: After reviewing and confirming the identity, **Connect again** restarted the terminal errored session (`Connection b98fc620-720e-4a8c-9c3f-0396593b3d04 has terminal session Error(...); restarting as session 4156587e-7f71-483f-966f-a4ac692e57dd`), passed verification, ran `mark_as_upgraded` and CredSSP/NLA `connect_finalize`, and entered a real RDP session (`1772x1158`). Two `deactivate-all` events (`11:07:56`, `11:08:46`) reactivated cleanly in place.
- **Lab TLS host 2 (`10.0.0.58:3389`, `SecurityProtocol(HYBRID_EX)`)**:
  - `11:08:02`: After X.224 negotiation and TLS upgrade, connection was refused **before** `mark_as_upgraded`, `connect_finalize`, and CredSSP with `[WARN] Server identity for 10.0.0.58:3389 is not confirmed yet (presented SHA256:Bz9h2lvMW4yWDj1RQM1lFLM20e3voVl6xf7bUhFGA8Y).` (no password logged). An unrelated local Secret Service keyring `Unpad Error` warning occurred before the connect attempt; identity refusal still fired before CredSSP.
  - `11:08:06`: After reviewing and confirming the identity, **Connect again** restarted the terminal errored session (`restarting as session d015cb00-93e0-4a5e-af41-83060d890e52`), passed verification, ran `mark_as_upgraded` and CredSSP/NLA `connect_finalize`, and entered a real RDP session (`1772x1186`).
- **Session shutdown (`11:10:15`)**: Clean exit with **0** `CONSOLE SECURITY ERROR` or CSP violation lines across the entire log.

### Remaining cross-platform and manual follow-up checks

- **Windows**: Run the native Windows CI/host checks for Task `4.3` (`#[cfg(windows)]` `policy::link_count` and junction confinement tests), walk the release build through all six screens with WebView2 DevTools console open (CSP check), and verify the self-signed TLS and legacy lab-host flows.
- **macOS**: Walk the release build through all six screens with WKWebView console open (CSP check), and verify the self-signed TLS and legacy lab-host flows.
- **Linux**: Walk the four unchecked screens (Settings, Import, Folder share review, Update check) with the console open, and run the live Legacy (ZEAL) lab-host check (unconfirmed host-screen sign-in, confirmed automatic sign-in, and fullscreen + hidden-chrome legacy badge check).

### 2026-12-10 Sunfire Review scan findings closure (`20261210-114506-47d12f`)

The raw external Sunfire Review per-finding JSON/ID export is stored outside this repository. The table below matches all **17 open findings (3 High, 2 Medium, 12 Low)** against their closing tasks and commits using the exact finding categories and source locations documented in `requirements.md`, `brief.md`, `research.md`, and `spec.json`, without fabricating external scan IDs.

| Scan severity & count | Documented finding / category | Closing task(s) & commit(s) | Status & verification notes |
|---|---|---|---|
| **High (1 of 3)** | Main RDP session TLS path skips certificate / pin verification before CredSSP (`src-tauri/src/rdp/client.rs:708`) | `1.1` (`5011e86`), `2.1` (`8ded5b0`), `2.2` (`7479821`), `2.3` (`f862fc7`), `6.1` (`661dba0`), `7.1` (`5dc0732`), `7.2` | **Closed** — session verifies TLS chain/name or confirmed pin before `connect_finalize` on every attempt including reconnects; verified by unit/integration tests and live Linux self-signed lab hosts. |
| **High (2 of 3)** | Unverified stream release `SignedTls::into_parts` / accept-any `SignatureVerifier` seam (`src-tauri/src/rdp/peer_identity.rs:207`) | `1.1` (`5011e86`), `2.1` (`8ded5b0`), `2.2` (`7479821`), `2.3` (`f862fc7`), `6.1` (`661dba0`), `7.1` (`5dc0732`) | **Closed** — `into_parts` moved to `VerifiedTls`, obtainable only via `SignedTls::into_verified`; `SignatureVerifier` remains confined to credential-free TOFU discovery/review. |
| **High (3 of 3)** | Unauthenticated legacy RDP key exchange (`src-tauri/src/rdp/legacy_security.rs:513`) | `1.1` (`5011e86`), `3.1` (`bac7225`), `3.2` (`d20024d`), `3.3` (`b4322bd`), `3.4` (`b319ce8`), `3.5` (`a64d360`), `6.1` (`661dba0`), `6.2` (`ded7e5f`), `6.3` (`9c80edd`), `7.1` (`5dc0732`) | **Closed** — 40/56-bit paths deleted (128-bit RC4 only), legacy RSA key pinning enforced inside `Transcoder::begin` before Security Exchange, password/autologon gated on confirmed legacy key, credential-free legacy discovery & review added, persistent UI warning badge/status added. |
| **Medium (2 of 2)** | Legacy RC4 stream cipher and MD5/SHA-1 cryptographic primitives (`src-tauri/src/rdp/legacy_security.rs`, `legacy_security/crypto.rs`) | `3.1` (`bac7225`), `3.2` (`d20024d`), `3.3` (`b4322bd`), `3.4` (`b319ce8`), `3.5` (`a64d360`), `6.2` (`ded7e5f`), `6.3` (`9c80edd`) | **Hardened; residual protocol risk accepted by maintainer (2026-12-10)** — kept for old-system compatibility per product constraint: opt-in per-host only (never default or downgrade), 128-bit RC4 only, key confirmation required before sending passwords, folder shares disabled, persistent weak-encryption badge/status, and `<2048`-bit key warning in review. |
| **Low (12 total, category 1 of 6)** | Missing webview Content Security Policy (`src-tauri/tauri.conf.json`, `app.security.csp: null`) | `5.2` (`3e7408b`), `7.2` | **Closed** — restrictive release `csp` and scoped `devCsp` configured and pinned by `src-tauri/tests/window_policy.rs`; Linux start/connect/session runs clean with 0 violations (macOS, Windows, and remaining Linux screens pending). |
| **Low (12 total, category 2 of 6)** | Unused `get_connection_password` IPC command exposing saved keychain passwords to the webview (`src-tauri/src/commands/connection.rs`, `src-tauri/src/lib.rs:237`, `src/lib/tauri.ts`) | `5.1` (`678ed2c`) | **Closed** — command, Tauri registration, and frontend wrapper removed; `has_saved_password` retained and pinned by `src/lib/__tests__/tauri.test.ts`. |
| **Low (12 total, category 3 of 6)** | Shared folder path traversal and link/junction confinement (`src-tauri/src/rdp/folder_share.rs`, Windows `policy::link_count`) | `4.2` (`6d23d4f`), `4.3` (`2fbd500`) | **Closed** — pre-call lexical confinement gate (`policy::lexically_inside`) rejects traversal/rooted/device paths uniformly before file calls; Unix symlink characterization passes; Windows `#[cfg(windows)]` final-path check & junction tests implemented and pending native Windows verification. |
| **Low (12 total, category 4 of 6)** | Unknown drive device requests left un-replied / worker admission slot exhaustion (`src-tauri/src/rdp/folder_share/unix.rs`, `worker.rs`) | `4.4` (`8564e9a`) | **Closed** — unannounced device IDs receive `INVALID_DEVICE_REQUEST` immediately at admission without holding a worker slot, with at most one warning log line per session. |
| **Low (12 total, category 5 of 6)** | Unclamped server-announced desktop sizes & `FrameBuffer::new` `u32` overflow (`src-tauri/src/rdp/session.rs`, `src-tauri/src/rdp/display.rs`) | `1.2` (`078d775`), `4.1` (`46e0b2b`) | **Closed** — `DesktopSize` bounds announced sizes to `1..=8192` per axis before allocation at connect, reconnect, and reactivation (terminal refusal, no auto-reconnect) and saturates local placeholder frame sizes with overflow-free sizing. |
| **Low (12 total, category 6 of 6)** | Stored CSS injection via imported/stored `colorAccent` (`src-tauri/src/store/connections.rs`, `store/library.rs`, `src/lib/host-command.ts`, UI components) | `1.3` (`1303722`), `6.4` (`04f69a1`) | **Closed** — backend `ColorAccent` newtype and lenient library deserializer plus frontend `color-accent.ts` validator restrict accents to `#rgb`, `#rrggbb`, or `#rrggbbaa` across create, edit, import, load, render, and CLI export. |

- **Deferred out-of-scope follow-ups** (documented in `spec.json`, `research.md`, and `design.md`):
  - `SharedFrame::new` `u32` multiplication bounds and graphics pipeline surface size budgets (owned by the graphics specifications / separate follow-up spec).
  - `SSLKEYLOGFILE` handling on session TLS (unchanged, outside the 2026-12-10 scan's findings, deferred to a separate follow-up spec).
- **Maintainer scan re-run required**: The maintainer is to run the **Sunfire Review depth scan** again against the updated tree to independently confirm closure of the 3 High findings, hardening/acceptance of the 2 Medium findings, and closure of the 12 Low findings.
