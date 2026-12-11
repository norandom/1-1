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
