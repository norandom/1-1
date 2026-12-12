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
