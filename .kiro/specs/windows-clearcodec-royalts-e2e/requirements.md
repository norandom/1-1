# Requirements Document

## Introduction

Drift (drift-rdp) is a brownfield Tauri v2 + React 19 + IronRDP remote desktop client, currently shipping for macOS and Linux. This specification captures two layers:

1. **Realized baseline (Requirements 1–7)** — behavior to characterize against the existing codebase; fresh verification is required before preservation claims, serving as the regression baseline. Each is tagged `[PRESERVE]`, `[MODIFIED]`, or `[SUPERSEDED]` relative to this spec's delta.
2. **Delta (Requirements 8–14)** — new capabilities: first-class Windows support, a non-AVC bitmap graphics policy (no H.264 anywhere in the pipeline), a Royal TS-style sidebar/GUI refactor, persistent document tabs for open sessions (Requirement 11), an end-to-end test harness, TDD adoption, and remote font-smoothing controls.

The delta must not regress the realized baseline except where explicitly superseded.

## Boundary Context

- **In scope**:
  - Windows 10/11 x64 as a fully supported platform (build, installer, CI, credential storage, platform identification, shortcut mapping).
  - RDP graphics via ClearCodec, Planar, Uncompressed and RFX Progressive over EGFX, with standard bitmap fallback; removal of H.264/AVC remote codec negotiation and of the client-side openh264 transcoding transport.
  - GUI refactor toward a Royal TS-style experience: multi-document connection libraries as top-level tree nodes, hierarchical folder tree, live status, context actions, folder dashboard view, persistent document tabs for open sessions.
  - E2E test integration driving the built app, and TDD process for all delta work.
  - Data migration of existing flat connection lists into the multi-library tree model.
- **Out of scope**:
  - Royal TS "credential document" management and other non-connection document types (connections-only libraries; credentials remain per-connection in the OS keychain).
  - Promoting the dormant wgpu surface to the visible display path (IPC canvas remains the visible renderer).
  - Roadmap features: audio redirection, file transfer, multi-monitor, session recording, SSH tunneling, LAN discovery. Image clipboard sync is now in scope under the user-directed 14.18-14.19 amendment (2026-11-17).
  - Automated interoperability testing against live RDP servers (manual smoke testing only).
- **Adjacent expectations**:
  - E2E automation relies on a mock session mode that renders synthetic frames without a live RDP server.
  - CI must provide Windows, macOS, and Linux runners for the test matrix.

## Requirements

### Requirement 1: Connection Management (CRUD, Import, Probing) `[PRESERVE]`
**Objective:** As a user, I want to create, organize, and validate saved connections, so that I can connect to my machines quickly.

#### Acceptance Criteria
1. When the user creates or edits a connection with a missing name/host/username or invalid port, the Drift shall reject the submission and display a validation message.
2. When the user saves a connection, the Drift shall persist it locally and store any provided password in the OS credential store, never in the connection file.
3. When the user imports an `.rdp` file or an SSH config, the Drift shall create connections from the parsed entries (host, port, username, domain, resolution where available).
4. When the user runs a connection test, the Drift shall report reachability within a bounded timeout and display a measured latency value.
5. When the user deletes a connection, the Drift shall remove it from the library and best-effort delete its stored credential.

### Requirement 2: RDP Session Establishment and Lifecycle `[PRESERVE]`
**Objective:** As a user, I want secure, reliable RDP sessions with automatic recovery, so that I stay productive on flaky links.

#### Acceptance Criteria
1. When the user connects to a host requiring Network Level Authentication, the Drift shall authenticate via CredSSP/NLA over TLS using IronRDP.
2. While 10 sessions are active, when the user attempts another connection, the Drift shall reject it with an explanatory message.
3. If the transport drops unexpectedly, the Drift shall enter a reconnecting state and retry with capped exponential backoff until the maximum attempt count is reached.
4. While a session is reconnecting, when the user cancels, the Drift shall stop retrying and mark the session disconnected.
5. The Drift shall surface session state (disconnected, connecting, connected, reconnecting, error) with the last error message when present.

### Requirement 3: Input Forwarding and Session Controls `[PRESERVE]`
**Objective:** As a user, I want full keyboard/mouse control of the remote machine, so that the session feels local.

#### Acceptance Criteria
1. When the user types, the Drift shall forward keyboard events as RDP scancodes including modifiers and extended keys.
2. When the user moves the pointer, clicks, or scrolls over the session surface, the Drift shall translate coordinates with scaling and clamping to the remote resolution before forwarding.
3. When the session window is resized, the Drift shall request a remote resolution change (debounced, bounded to a maximum of 8192×8192).
4. When the user triggers the special key action, the Drift shall send a Ctrl+Alt+Del sequence to the remote session.
5. When the user copies text locally or remotely, the Drift shall synchronize plain-text clipboard content in both directions.
6. When the user requests a screenshot, the Drift shall capture the current session frame as an image.

### Requirement 4: Frame Rendering Pipeline `[MODIFIED by Requirement 9]`
**Objective:** As a user, I want a smooth, accurate remote display, so that remote work is comfortable.

#### Acceptance Criteria
1. When bitmap updates arrive for a session, the Drift shall composite full frames and dirty rectangles onto the session canvas with letterboxed fit-to-container scaling.
2. The Drift shall keep the GPU render surface synchronized behind the webview and shall fall back to webview-canvas rendering when GPU initialization fails, without user-visible failure.
3. While the performance HUD is enabled, the Drift shall display live FPS, latency, bandwidth, and resolution for the active session.
4. `Delta:` When frames are delivered to the UI, the Drift shall deliver decoded bitmap (RGBA) packets only, per Requirement 9.

### Requirement 5: UI Shell, Settings, and Theming `[MODIFIED by Requirements 10–11]`
**Objective:** As a user, I want a polished shell with persisted preferences, so that the app stays out of my way.

#### Acceptance Criteria
1. The Drift shall provide dark, light, and system-following themes applied consistently across all views.
2. When the user changes settings, the Drift shall persist them and restore them on next launch; frontend and backend defaults shall agree for every setting.
3. When transient events occur, the Drift shall surface them as auto-dismissing toasts, and a status bar shall show app-level state.
4. When the user invokes the shortcut overlay, the Drift shall display available keyboard shortcuts.

### Requirement 6: Persistence and Credential Security `[PRESERVE]`
**Objective:** As a security-conscious user, I want local-only storage, so that my data stays mine.

#### Acceptance Criteria
1. The Drift shall persist connections and settings as local JSON files and shall not write passwords to those files.
2. The Drift shall store and retrieve credentials exclusively through the OS credential store.
3. The Drift shall perform no network telemetry or cloud synchronization.

### Requirement 7: Platform and CI Baseline `[MODIFIED by Requirement 8]`
**Objective:** As the maintainer, I want reproducible builds and quality gates, so that regressions are caught before release.

#### Acceptance Criteria
1. The CI shall run typecheck, frontend unit tests, cargo check/fmt/clippy, cargo nextest run and cargo test --doc on every push and pull request.
2. The CI build matrix shall produce bundled artifacts for macOS (aarch64, x86_64) and Linux (x86_64).
3. When any quality gate fails, the CI shall fail the corresponding job.
4. The CI shall run portable and Linux checks/builds through a shared Dagger pipeline, retaining native Windows and macOS validation jobs and publishing their artifacts/results. — `[target-state delta: introduced by this spec; current CI predates the Dagger migration]`
5. When executing on a Windows host, development and CI commands shall use native shells and clients; WSL-backed container engines shall be accessed through native clients without direct WSL or Git Bash repository commands. — `[target-state delta: introduced by this spec; current CI predates the Dagger migration]`

### Requirement 8: Windows Platform Support `[DELTA]`
**Objective:** As a Windows user, I want a native Drift build, so that I can use the same client on all my machines.

#### Acceptance Criteria
1. When Drift is launched on Windows 10/11 x64, the app shall present the complete UI in a platform webview window with platform-appropriate window chrome.
2. When a credential is stored on Windows, the Drift shall store it in Windows Credential Manager.
3. When Drift negotiates an RDP connection from a Windows build, the client shall identify itself with Windows platform capabilities.
4. When CI runs on push or pull request, the build matrix shall compile, test, and produce a Windows installer artifact.
5. When the user views keyboard shortcut hints or uses shortcuts on Windows, the Drift shall label and respond to Ctrl-based equivalents of the macOS Cmd shortcuts.
6. When launched on Windows, the Drift shall initialize an available GPU backend when supported and keep the visible canvas usable if GPU initialization fails.

### Requirement 9: ClearCodec Graphics Policy (No H.264) `[DELTA]`
**Objective:** As a user, I want efficient bitmap compression without H.264, so that frames stay sharp, low-latency, and license-clean.

#### Acceptance Criteria
1. When negotiating capabilities with an RDP server, the Drift shall advertise ClearCodec bitmap compression support and shall not advertise H.264/AVC video codec support.
2. When the server sends ClearCodec-compressed updates, the Drift shall decode them and display the resulting bitmap frames.
3. If the server uses another supported non-AVC EGFX codec, the Drift shall display those updates; if EGFX is not negotiated, the Drift shall use standard/uncompressed bitmap updates.
4. The Drift shall not transcode session frames to H.264 for UI display transport; frame packets delivered to the UI shall be bitmap packets exclusively.
5. The Drift build shall not include an H.264 encoder dependency.

6. If an unsupported codec including AVC arrives, the Drift shall stop the session with an actionable codec error without decoding it or automatically retrying the incompatible configuration.
7. If three consecutive EGFX frames fail to decode, the Drift shall stop the session with a decode error; a successfully decoded frame shall reset that counter.
8. When the UI consumes updates slower than they arrive, the Drift shall bound pending frame delivery and eventually display the latest complete image without losing accumulated dirty regions.

### Requirement 10: Royal TS-Style Sidebar — Libraries, Tree, and Dashboard `[DELTA]`
**Objective:** As a power user, I want a Royal TS-style multi-library connection tree with live status and folder dashboards, so that I can manage dozens of connections efficiently.

#### Acceptance Criteria
1. The Drift shall present connection libraries as top-level nodes in the sidebar tree, each containing folders and connections, replacing the flat two-item navigation.
2. When the user creates, renames, or deletes a library, the Drift shall reflect the change on the corresponding top-level tree node and persist it.
3. When the user expands or collapses a folder or library, the Drift shall show or hide its children in place.
4. The Drift shall display each connection's live status (connected, connecting, reconnecting, error, disconnected) on its tree entry.
5. When the user selects a library or folder node, the Drift shall display a dashboard in the main panel listing its contained connections, including connections in nested folders, with live status.
6. When the user double-clicks a connection in the tree or on a dashboard, the Drift shall connect using its saved settings and open a session tab for it.
7. When the user invokes an item's context actions, the Drift shall offer Connect, Edit, Duplicate, and Delete for connections; New Connection, New Folder, Rename, and Delete for folders; and New Connection, New Folder, Rename, and Delete for libraries.
8. When the user drags a connection or folder onto another folder or library, the Drift shall atomically move it there, including across libraries, preserving descendant connections, IDs and credential identities.
9. When the user types in the sidebar filter, the Drift shall show matching items by name, host, or tags together with their ancestor paths; clearing the filter shall restore prior expansion state.
10. When the app starts with an existing flat connection library, the Drift shall migrate it into a default library without data loss, placing all connections at that library's root.
11. When the user invokes the sidebar collapse control, the Drift shall collapse the sidebar to a narrow rail without losing tree state, and the collapsed/expanded preference shall persist.

12. If migration or store loading fails, the Drift shall preserve the original file and existing backup, block store mutations, and present recovery instructions until valid data is restored and reloaded.
13. When navigating the tree by keyboard, the Drift shall support arrow-key traversal and expansion, Home/End, Enter to select a dashboard or connect, and Shift+F10 context actions with visible focus.
14. The Drift shall expose accessible tree names, levels, selection, expansion and textual status, and a keyboard-accessible Move action equivalent to drag-and-drop.
15. If a move fails validation or persistence, the Drift shall retain the previous persisted tree and restore its visible location with an error message.

16. When the user confirms folder deletion, the Drift shall remove that folder and all nested folders, move every descendant connection to the same library root, and preserve their credentials and sessions.
17. When the user confirms connection or library deletion, the Drift shall stop affected sessions and remove their tabs before committing deletion; if stopping or persistence fails, it shall keep the saved data and report the failure.
18. When showing deletion confirmation, the Drift shall state the exact counts of folders removed, connections deleted or moved, and sessions stopped.
19. When duplicating a connection, the Drift shall assign a new ID, copy non-secret settings into the same folder, and require password re-entry without copying or sharing the original credential.

### Requirement 11: Document Tabs for Open Sessions `[DELTA]`
**Objective:** As a multi-session user, I want Royal TS-style document tabs, so that I can switch contexts instantly.

#### Acceptance Criteria
1. The Drift shall display one persistent tab per open session, visible across navigation, with active, hover, and close affordances.
2. When the user selects a tab, the Drift shall bring that exact session to the foreground.
3. When the user closes a tab, the Drift shall disconnect that session and remove its tab.
4. The Drift shall keep tab identity stable per session such that tab selection always resolves to the correct session, including after reconnection.
5. When no session tab is open, the Drift shall display the dashboard of the currently selected tree node, or a start view offering quick connect when no node is selected.

6. When selecting a library or folder while sessions are open, the Drift shall show its dashboard without disconnecting sessions or removing tabs; selecting a tab shall return to that session.
7. When navigating tabs by keyboard, the Drift shall expose named tabs and close controls, visible focus, and focus on the adjacent tab or dashboard after closing.

8. When Connect is requested for a connection with an existing connecting, connected or reconnecting session, the Drift shall focus that session's tab without starting another session.
9. When Connect is requested for a connection with a terminal session, the Drift shall restart it in the existing tab with stable identity; the tree status shall reflect that single session.

### Requirement 12: End-to-End Test Integration `[DELTA]`
**Objective:** As the maintainer, I want E2E tests driving the real app, so that user journeys are verified on every platform.

#### Acceptance Criteria
1. The Drift repository shall include an E2E suite that launches the built app and drives its real UI.
2. The Drift shall provide a mock session mode that renders synthetic frames without a live RDP server.
3. When the E2E suite runs, it shall verify at minimum: cold launch, connection create/edit/delete via the UI, sidebar tree interactions, settings round-trip, and a mock session lifecycle (connect, frames visible, disconnect).
4. When the E2E suite runs against a mock session, it shall observe only bitmap frame packets on the UI transport, asserting the Requirement 9 policy.
5. The CI shall execute the E2E suite on Windows, macOS, and Linux runners.

6. Before changing protocol dependencies or persistence behavior, the maintainer shall classify every acceptance criterion in Requirements 1–7 as existing behavior, known defect or future delta, and record evidence for existing behavior; future deltas including 4.4 shall not be required to pass on the old stack.
7. When running automated tests, the harness shall isolate connection files, settings and credential entries from user data and clean up only its own resources.
8. Before the protocol upgrade, the CI shall demonstrate built-app cold launch on Windows, macOS and Linux with a documented supported driver path for each.
9. Before release, the maintainer shall record real-server evidence for TLS/NLA, reconnect/cancellation, input, resize, clipboard, codec negotiation/fallback and font smoothing; mock-session results shall not substitute for these checks.

10. When a production build receives a mock-session request, the Drift shall reject it and shall expose neither test control commands nor frame-spy events, regardless of environment variables or persisted test fields.

### Requirement 13: Test-Driven Development Process `[DELTA]`
**Objective:** As the maintainer, I want TDD enforced for delta work, so that behavior is specified by tests before code exists.

#### Acceptance Criteria
1. The Drift delta work shall be implemented test-first (red-green-refactor), with each task's tests committed together with its implementation.
2. When a defect is fixed, the Drift repository shall first receive a regression test that reproduces the defect.
3. The CI shall run all unit and E2E suites on all supported platforms and shall fail on any regression.
4. The Drift repository shall document how to run each test tier locally with a single command per tier.

### Requirement 14: Remote Font Smoothing and Text Quality [DELTA]
**Objective:** As a user, I want readable remote text with explicit font-smoothing controls and predictable scaling.

#### Acceptance Criteria
1. When creating a connection or loading one without a font-smoothing preference, the Drift shall default the preference to enabled and expose it in connection settings.
2. When a connection starts, the Drift shall request remote font smoothing according to its saved preference and apply changes on the next connection.
3. When importing an .rdp file with allow font smoothing:i:0 or allow font smoothing:i:1, the Drift shall preserve that preference through save, restart and migration.
4. The Drift shall explain in setting help that server policy can override font smoothing and shall not claim successful ClearType negotiation solely from the client request.
5. When displaying text in native-pixel mode, the Drift shall preserve decoded text pixels without resampling; in fit mode, it shall preserve aspect ratio and offer a native-pixel option.
6. Before release, the maintainer shall verify smoothing enabled/disabled at 100%, 125%, 150% and 200% client DPI in native-pixel and fit modes on EGFX and bitmap fallback, recording screenshots and server-policy limitations.
7. When configuring a host, 1-1 shall persist its display mode, dynamic or fixed remote sizing, visual experience flags and network connection hint through save, reopen, duplication and supported .rdp import. Visual controls shall include wallpaper, window contents while dragging, menu animations, themes, cursor shadow, cursor blinking, font smoothing and desktop composition.
8. While a session is open, 1-1 shall expose these controls from a keyboard-accessible compact menu in the existing session chrome without a dedicated display-control row. Help shall distinguish immediate local/display changes from reconnect-required protocol preferences and server overrides.
9. When connecting or explicitly reconnecting in dynamic sizing mode, 1-1 shall use the measured session viewport in physical pixels for the initial connection request, normalize dimensions once and retain server-reported actual dimensions. Fixed mode shall use the saved resolution and suppress automatic remote resize requests.
10. The application shall display the brand 1-1, pronounced zero, while preserving existing application identity, saved data and credential access.
11. The application shall offer a persisted setting to auto-hide the status bar during remote sessions, reclaiming its layout height when hidden. Revealing the bar shall reserve layout space so it never overlaps the remote desktop; reveal and hide shall resize dynamic sessions through the existing debounce, while fixed sessions retain their configured resolution. Bottom-edge and keyboard access shall remain available without reveal/hide oscillation.
12. The status bar shall identify the active host by its saved display name, with a readable fallback when unavailable, rather than exposing an internal connection identifier.

### User-directed graphics controls amendment (2026-11-17)
14.13. Each host shall expose persisted lower colour-depth requests and bulk-compression options supported by the pinned IronRDP engine, retaining current defaults for existing hosts. The UI shall explain scope and reconnect requirements and shall not imply that a server accepted a request. Unsupported modes shall not be offered as working features.
14.14. These options shall survive save, reopen, duplication, and applicable .rdp import, and be applied consistently to initial connections and reconnects without changing security or enabling AVC. Quality presets shall not silently overwrite independently selected graphics options.

14.15. Auto-hidden status-bar pointer reveal shall require one second of continuous hover, canceling when the pointer leaves; keyboard/focus reveal shall remain immediate. The delay shall not alter reserved layout space or dynamic-resize behavior once the bar is shown.

### User-directed resilient clipboard amendment (2026-11-17)
14.16. Each host shall persist clipboard direction controls (off, bidirectional, local-to-remote, remote-to-local), preserving bidirectional text behavior by default. Synchronization shall be restricted to the active connected session and remote input surface, respect local-input UI boundaries, and discard stale asynchronous work after session changes.
14.17. The status bar shall expose an accessible Resync clipboard action for the active connected session and display bounded operational state or an actionable failure. Resync shall perform real local clipboard re-read/re-advertisement and remote format re-request where permitted, with clear direction semantics and no fabricated synchronized result from mere command enqueueing. Clipboard-only failures shall be recoverable where the channel remains usable; a desktop reconnect requirement shall be explicit when channel recovery is impossible.
14.18. Clipboard transfers shall support Unicode text and images/screenshots in both directions using supported CLIPRDR formats and local clipboard facilities, with bounded input sizes/dimensions, explicit unsupported-format/failure handling and no clipboard-content logging. File transfer is outside this amendment.
14.19. Clipboard recovery shall handle reconnect and repeated copy/paste without stale format requests or cross-session writes. Validation shall cover direction enforcement, delayed/out-of-order responses, unavailable/denied local clipboard access, transfer errors and repeated text/image transfers. Distinguish automated protocol/local integration evidence from real-host acceptance.

### Requirement 15: Installable preview and verified updates (user-directed, 2026-11-17)
1. Windows previews shall include a per-user NSIS installer preserving application identity, saved settings and credentials, with normal shortcuts/uninstall support.
2. The app shall check the HTTPS preview update feed automatically once per launch and offer a manual Settings check, with current version, availability, errors and download state visible.
3. Updates shall use the official Tauri updater with mandatory signature verification and a stable embedded public key. Private signing material shall remain outside source/artifacts published to GitHub.
4. Installation shall require an explicit user action and be deferred while any remote session is active/connecting/reconnecting. Failed checks/downloads shall remain retryable without blocking normal app use.
5. Release tooling shall generate signed NSIS artifacts and a matching version/platform/download/signature manifest, validate embedding and publish the preview feed only after assets are available. Signing for update integrity shall not be described as Windows Authenticode signing or a guarantee against browser/SmartScreen warnings.

## Requirement 16 — Coding-focused bandwidth observability
User-directed amendment approved 2026-11-17: remote coding and agentic workflows prioritize sharp text and fast input; do not introduce H.264/AVC text degradation.
16.1 Report actual per-session received/sent transport bytes and rates with explicit units and measurement boundary; never label decoded local frame traffic as network bandwidth.
16.2 Expose observed graphics channel/codec separately from requested settings, using unknown until observed. Do not imply server acceptance from advertisement alone.
16.3 Reset connection counters on reconnect, update during idle, and keep session isolation; do not delay input or increase persistent UI height.
16.4 Research opt-in per-host idle graphics saving after five minutes without local session input, with approximately one preview per minute and immediate full-rate resume on input. Preserve connection and protocol/clipboard processing; do not equate local frame dropping with bandwidth savings. Server policy may still disconnect idle sessions. Implementation requires supported upstream APIs and host evidence.
