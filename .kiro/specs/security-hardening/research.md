# Research & Design Decisions

## Summary

- **Feature**: `security-hardening`
- **Discovery Scope**: Extension of an existing system, security-sensitive. Light discovery of the integration points, escalated to a full reading of the connect path, the legacy exchange, the pin store and the share policy, because the scan's findings are hypotheses and several did not match the code.
- **Key Findings**:
  - The high finding is real and is one seam: `rdp/client.rs` takes the TLS stream out of `SignedTls` with `into_parts()` and calls `connect_finalize` without ever calling `SignedTls::verify`. A comment states the intent ("An ordinary desktop permits self-signed hosts"). The credential test (`rdp/credential_probe.rs:158`) and the folder attachment (`rdp/folder_share/attach.rs:119`) do verify. Closing it changes a deliberate behaviour: hosts with self-signed certificates need one review.
  - Share path confinement already exists, in the pinned drive backend `ironrdp-rdpdr-native 0.9.0` (handle-relative opens, `O_NOFOLLOW`, `openat2` with `RESOLVE_NO_XDEV | RESOLVE_NO_SYMLINKS`, `.` and `..` refused on both platforms). What remains is local: the Windows link-count pre-check joins an unvalidated path to the root, and a request for an unknown device gets no reply at all.
  - "Clamp the announced desktop size" is the wrong fix. The server draws at the size it announced; a smaller local picture would be written out of bounds by design. The size is refused instead.

## Research Log

### The session connect path and where identity is decided

- **Context**: Findings at `rdp/client.rs:708` and `rdp/peer_identity.rs:207`.
- **Sources Consulted**: `src-tauri/src/rdp/client.rs` (`attempt_rdp_connection_with_share`, `finish_legacy_connection`, `build_connector_config_with_codecs`), `src-tauri/src/rdp/peer_identity.rs`, `src-tauri/src/rdp/credential_probe.rs`, `src-tauri/src/rdp/session.rs` (`AttemptFn`, `ShareSource`, `run_reconnect_loop`).
- **Findings**:
  - `peer_identity::handshake` uses `SignatureVerifier`, which accepts every certificate and checks only that the server holds the leaf key. Trust is decided afterwards by `SignedTls::verify(pin)`: with a pin, the observed key must equal it; without, the chain is validated against the system roots and the endpoint name.
  - The session path never calls `verify`. It passes the stream and the CredSSP public key straight to `ironrdp_tokio::connect_finalize`.
  - `SignedTls::into_parts` needs no proof, so nothing in the types stops a caller from skipping `verify`.
  - The session reads the folder grants through a closure (`ShareSource`) on every attempt, so a reconnect sees a revoked grant. Pins have no such path into the session: `PinStore` is Tauri state used only by commands.
  - `ConnectionOutcome::Failed(String)` is the only failure shape. The session shows it as `lastError`; the reconnect loop retries any failure.
  - With NLA, CredSSP binds the TLS public key, so a relaying machine fails at the real server and an impostor without the password learns a crackable NTLM response, not the password. Without NLA (a TLS-only host such as xrdp) the password travels in the Client Info PDU and an impostor reads it. The scan's wording ("capture the password") is exact for the second case and too strong for the first; the fix is the same.
- **Implications**: Verification belongs between `handshake` and `connect_finalize`, on the same socket. The stream must be obtainable only through verification. The session needs the saved identity per attempt, and a failure shape the UI and the reconnect loop can tell from a lost connection.

### The legacy exchange

- **Context**: Finding at `rdp/legacy_security.rs:513` and the two medium findings on its primitives.
- **Sources Consulted**: `src-tauri/src/rdp/legacy_security.rs`, `legacy_security/crypto.rs`, `legacy_security/stream.rs`, [MS-RDPBCGR] 5.3 as cited in the module.
- **Findings**:
  - `Method::OFFERED` is `40BIT | 128BIT | 56BIT`; `Method::from_wire` accepts all three.
  - The server's RSA key arrives in the MCS Connect Response and is parsed in `Transcoder::begin`. The Security Exchange PDU and the Client Info PDU, which carries the password, go out later, with the first client data PDU. A check in `begin` therefore precedes every credential.
  - The client random is encrypted under the server's RSA key and both session keys derive from it. A machine in the path that cannot decrypt it cannot read or forge the session. Pinning the RSA key therefore authenticates the server as far as the key is strong; the proprietary certificate's signature proves nothing (it is made with a published key).
  - `ServerKey::parse` accepts keys from 512 bits. A 512-bit key can be factored at low cost, so a pin on it is weak.
  - `autologon` and the password are fixed in `build_connector_config_with_codecs`, before the socket opens. Whether to send them must be known before the connection, from the saved pin, and the key must then be enforced inside the stream.
  - The identity review uses `peer_identity::discover`, which requires the server to select TLS. A legacy host cannot be reviewed today.
- **Implications**: Offer 128 bits only and delete the 40/56-bit key paths. Give `LegacyStream` the expected key; compare in `begin`. Add a credential-free legacy discovery that stops after the Connect Response. Show the key size in the review.

### Folder share confinement

- **Context**: Low finding "share path traversal beyond the granted root".
- **Sources Consulted**: `src-tauri/src/rdp/folder_share.rs` (`policy`), `folder_share/unix.rs`, `folder_share/worker.rs`, `~/.cargo/registry/.../ironrdp-rdpdr-native-0.9.0/src/{nix,windows}/path.rs`.
- **Findings**:
  - The backend parses every server path into validated components (`RelativePath::parse`): no empty, `.` or `..` component, no rooted or UNC form, no DOS device name on Windows. It opens one component at a time relative to a directory handle and refuses links and mounts.
  - The local policy layer runs before the backend. On Unix, `unix::link_count` refuses dot names and walks with `openat` and `O_NOFOLLOW`. On Windows, `policy::link_count` calls `root.join(relative)` on the raw server path and opens the result for attributes: a path with `..` reaches a file outside the root, and the answer differs (ACCESS_DENIED from the policy for a file with several links, the backend's invalid-path status otherwise). That is a small existence and link-count oracle outside the share, and intermediate junctions below the root are followed.
  - `unix::DriveRouter` returns no message for an unknown device id and logs a warning per request. `WorkerBackend` has already admitted the request, and a ticket is settled only when a reply passes through, so each such request holds a slot until the limit refuses everything.
- **Implications**: No second path resolver. One lexical check in the policy layer, before any file call, with one refusal status; the Windows link count verifies where its handle landed; unknown devices are answered at admission. Tests pin the backend's behaviour so an upgrade that weakens it fails the suite.

### Server-announced sizes

- **Context**: Low findings on desktop size and the mock frame.
- **Sources Consulted**: `src-tauri/src/rdp/session.rs:1594, 1986, 2840, 2981`, `src-tauri/src/rdp/display.rs`.
- **Findings**:
  - The desktop size is two `u16`. `DecodedImage::new` is called with it at connect and at reactivation: up to 65535 x 65535 x 4 bytes, about 17 GiB.
  - `FrameBuffer::new` computes `(width * height * 4) as usize` in `u32`. In a release build the product wraps and the fill loop indexes out of bounds (a panic, not memory corruption). Its inputs are the saved or requested display size, not the server's.
  - `SharedFrame::new` has the same arithmetic with the same local inputs; it belongs to the graphics specifications.
- **Implications**: One validated size type, built only through a bound check, used at the three session sites and by `FrameBuffer`. `SharedFrame` is recorded as a follow-up.

### The app window

- **Context**: Low findings on the missing CSP and `get_connection_password`.
- **Sources Consulted**: `src-tauri/tauri.conf.json`, `index.html`, `src/styles/globals.css`, `src/lib/remote-cursor.ts`, `src-tauri/src/rdp/remote_pointer.rs`, `src/lib/tauri.ts`; Tauri v2 documentation, "Content Security Policy" and the configuration reference (read 2026-12-11).
- **Findings**:
  - `app.security.csp` is `null`. The window loads one module script, the bundled stylesheet, a bundled variable font (`@fontsource-variable/geist`), `data:` PNG cursors, and talks to the backend through `invoke` and `Channel`. No remote origin, no worker, no WebAssembly, no `blob:` URL.
  - Tauri docs: the CSP is enabled only when set; `app.security.devCsp` is the development policy and falls back to `csp`; at build time Tauri adds hashes for local scripts and nonces for styles; `dangerousDisableAssetCspModification` takes `true` or a list of directives to leave alone; the documented `connect-src` for IPC is `ipc: http://ipc.localhost`; the policy may be a string or an object of directives.
  - A nonce in `style-src` makes browsers ignore `'unsafe-inline'`. Style elements a library adds at run time would then be blocked. React and framer-motion set styles through the style object, which `style-src` does not govern.
  - `getConnectionPassword` in `src/lib/tauri.ts` has no caller. The command is registered in `lib.rs:237`.
- **Implications**: A strict policy fits. Whether any dependency injects a style element at run time is checked in the built app; the fallback is named in the design.

### The accent colour

- **Context**: Low finding "stored CSS injection via imported `colorAccent`".
- **Sources Consulted**: `src-tauri/src/store/connections.rs`, `store/library.rs:1619, 1666`, `src/lib/host-command.ts`, `DashboardCard.tsx`, `ConnectionForm.tsx`, `QuickConnect.tsx`.
- **Findings**:
  - `color_accent` is an unvalidated `Option<String>` from the form, the host command line and the saved library; the `.rdp` and SSH imports set `None`.
  - The UI assigns it to `style.background` and `style.color`, and `QuickConnect` appends `'22'` to it. A style-object assignment cannot add further declarations, but `url(https://...)` is a valid background and makes the window fetch from an outside server when the host is shown.
- **Implications**: A validated type on the Rust side that every entry point passes through, the saved library included, and one function on the TypeScript side used wherever the value is shown or written out. The policy of Requirement 3 blocks the fetch as a second barrier.

### Skills consulted

- `kiro-spec-requirements`, `kiro-spec-design` and their rules (EARS, review gates, design principles, light discovery, synthesis).
- `.kiro/steering/tech.md`, "Rust style": the application rules of `rust-best-practices` shape the types below (enums over flags, newtypes for validated values, `Result` for failures, proof types instead of documentation).

## Architecture Pattern Evaluation

| Option | Description | Strengths | Risks / Limitations | Notes |
|--------|-------------|-----------|---------------------|-------|
| Verify in the TLS verifier | Replace `SignatureVerifier` by one that checks chain or pin during the handshake | One place | The review needs a handshake with an untrusted host; pins are per attempt; the failure would be a TLS alert without the fingerprint | Rejected |
| Call `verify` before `connect_finalize` | Add the missing call at the seam | Smallest change | Nothing stops the next caller from skipping it again | Rejected alone |
| Proof type at the seam | `SignedTls` gives up its stream only through verification (`VerifiedTls`) | The compiler enforces the order; three callers, all updated | Signature changes in `peer_identity` | **Selected** |
| Trust on first use, silently | Pin the first key seen, refuse changes | No question for the user | The first connection is exactly the one an attacker wants; contradicts the brief | Rejected |
| Clamp announced sizes | Allocate at most 8192 x 8192 | Session continues | Updates address pixels outside the picture | Rejected for refusal |
| Own path resolver for shares | Re-implement confinement locally | Independent of upstream | Two resolvers that can disagree; steering says use upstream | Rejected |

## Design Decisions

### Decision: The TLS stream is released only by verification

- **Context**: Requirement 1.1 to 1.4. The gap exists because `into_parts` is callable without `verify`.
- **Alternatives Considered**:
  1. Add the call and a test.
  2. Make the stream reachable only through a value that verification returns.
- **Selected Approach**: `SignedTls::into_verified(self, &SavedIdentity) -> Result<VerifiedTls<S>, IdentityRefusal>`. `into_parts` moves to `VerifiedTls`. The review keeps using `SignedTls` and never gets the stream out.
- **Rationale**: Invalid states unrepresentable (steering, Rust style). The credential test and the session share the type.
- **Trade-offs**: `attach::drive_channel` and `credential_probe` change their parameter types.
- **Follow-up**: A compile-fail style check is not available in this crate; a unit test asserts that `peer_identity` exports no other way to the stream (the function list is small enough to review).

### Decision: A confirmed pin is exclusive

- **Context**: Requirement 1.3. `SignedTls::verify` already behaves so.
- **Selected Approach**: With a pin, only the pinned key passes, even when a new certificate would chain to a system root.
- **Rationale**: The user confirmed one key. A certificate from any public CA for the same name must not replace it silently.
- **Trade-offs**: A host that renews its key needs a new review. The refusal view offers it.

### Decision: One saved identity per address, with a kind

- **Context**: Requirements 2.5 and 2.6.
- **Alternatives Considered**:
  1. One record per address and kind.
  2. One record per address, tagged `tls-spki` or `legacy-rsa`.
- **Selected Approach**: Option 2. The file keeps its shape; a record gains an optional `kind` (absent means `tls-spki`). An unknown kind is read as a record that matches nothing.
- **Rationale**: A host is in one mode at a time. A record of the other kind must refuse, not be ignored, or a change of the Security setting would silently drop to "no identity".
- **Trade-offs**: Changing a host between Automatic and Legacy needs a review. An older build reads a `legacy-rsa` record as a TLS key, which never matches: it fails closed.

### Decision: The legacy key is enforced inside the stream, the sign-in is decided before it

- **Context**: Requirements 2.7 to 2.9; the password is fixed before the socket opens, the key is seen after.
- **Selected Approach**: The saved legacy pin decides, before the connection, whether the connector is built with the password. `LegacyStream` gets `LegacyTrust::{Pinned(key), Unpinned, Discover}` and the transcoder compares in `begin`. What it saw is left in a shared report cell that `client.rs` reads to build the outcome.
- **Rationale**: The comparison happens before the Security Exchange PDU, so before any credential; the report gives the UI the fingerprint without parsing error text.
- **Trade-offs**: One shared cell between the stream and its creator.

### Decision: 40- and 56-bit key paths are deleted

- **Context**: Requirements 2.2 and 2.3.
- **Selected Approach**: `Method` and the salting of keys go; the key length is 16 bytes everywhere. A server answer other than 128-bit RC4 is an error that names the method.
- **Rationale**: Code that cannot be reached cannot be negotiated. Simplification.
- **Trade-offs**: A host limited to 40 or 56 bits no longer connects. The brief accepts this.

### Decision: Oversized desktops are refused, not clamped

- **Context**: Requirement 5.1.
- **Selected Approach**: `DesktopSize::announced(width, height)` returns an error above 8192 or at zero. The session ends with a terminal reason.
- **Rationale**: See the pattern table. 8192 is the bound the client already requests and tests.

### Decision: Share paths get a lexical gate, not a second resolver

- **Context**: Requirement 4.
- **Selected Approach**: `policy::lexically_inside(path)` runs first in `ShareBackend::handle_drive_io_request` for create, directory query and rename target, and answers `ACCESS_DENIED` for dot parts, rooted forms and drive or device prefixes. The Windows link count checks, by the handle's final path, that it opened something below the root.
- **Rationale**: The refusal for a path that leaves the folder is then decided without any file call, which makes criterion 4.4 true by construction.
- **Trade-offs**: A second, deliberately smaller, check of something upstream also checks.

### Decision: Unknown devices are answered at admission

- **Context**: Requirement 5.6 and 5.7.
- **Selected Approach**: `WorkerBackend` knows the announced device ids. A request for another id gets `INVALID_DEVICE_REQUEST` at once, takes no ticket and is not queued. `DriveRouter` returns the same reply instead of nothing. One log line per session.
- **Rationale**: One place for all three platforms; no slot can leak.

### Decision: Generalization and build-versus-adopt

- **Generalization**: The TLS and the legacy refusal are one outcome (`IdentityRefusal` with a key kind) and one UI panel. The connect, reconnect and reactivation size checks are one constructor.
- **Adopt**: rustls chain and name validation (in use), the existing review and pin store, Tauri's CSP support, the upstream drive backend's confinement.
- **Build**: the legacy discovery (no library offers it), the lexical share gate (twenty lines), the validated size and colour types.
- **Simplification**: no trust-policy trait, no per-kind pin files, no generic "security indicator" framework: one status component for legacy sessions.

## Risks & Mitigations

- Every saved host with a self-signed certificate is refused once after the update. Mitigation: the refusal view carries the review and a "Connect again" action; release notes say so. This is a product decision to confirm at approval.
- Reading the system roots on each attempt can be slow on macOS. Mitigation: verification runs inside the existing 15-second TLS timeout; measure during implementation, cache per process only if needed.
- A dependency may add style elements at run time, which a nonce-bearing `style-src` blocks. Mitigation: check the built app on the three systems; fallback is `dangerousDisableAssetCspModification: ["style-src"]`, which keeps `'unsafe-inline'` effective for styles only.
- A legacy key of 512 bits gives a weak pin. Mitigation: the review shows the size and warns below 2048 bits; the session marker stays.
- A legacy host whose certificate is marked temporary may change its key after a restart of its service. Mitigation: the refusal is the changed-identity flow; observed on the lab host during implementation.
- The upstream backend's confinement may change with a version bump. Mitigation: characterization tests on both platform backends; the crate version is pinned.
- Not covered here and worth a look by the graphics specifications: `SharedFrame::new` multiplies in `u32`, and surface sizes inside the graphics pipeline rely on the library's limits.

## References

- [MS-RDPBCGR] sections 5.3.4 to 5.3.7 (Standard RDP Security), 2.2.1.4.3 (server security data) — as cited in `rdp/legacy_security.rs`.
- Tauri v2, "Content Security Policy": https://v2.tauri.app/security/csp/
- Tauri v2 configuration reference, `app.security`: https://v2.tauri.app/reference/config/
- `ironrdp-rdpdr-native` 0.9.0, `src/nix/path.rs` and `src/windows/path.rs` (path policy of the drive backend).
- `.kiro/specs/rdp-folder-sharing/` (grants and share verification), `.kiro/specs/rdp-session-actions/` (session life cycle).
