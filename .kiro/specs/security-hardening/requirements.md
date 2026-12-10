# Security hardening requirements

## Project Description (Input)

Address the findings of the 2026-12-10 repository security scan (Sunfire Review depth run `20261210-114506-47d12f`, 17 findings: 3 high, 2 medium, 12 low). The high findings are one flaw: the main RDP session path never validates the server certificate before CredSSP releases the username and password (`src-tauri/src/rdp/client.rs:708`, `src-tauri/src/rdp/peer_identity.rs:207`), and the legacy key exchange is unauthenticated (`src-tauri/src/rdp/legacy_security.rs:513`). Legacy RDP security must remain available for compatibility with old systems, hardened (Requirement 2), never removed. The remaining findings: RC4/MD5-SHA1 legacy primitives, no CSP in the webview, an unused command that reads keychain passwords into the webview, share path traversal beyond the granted root, unclamped server-announced desktop sizes, and stored CSS injection via imported `colorAccent`.

## Introduction

A user connecting to a saved RDP host from an untrusted network currently cannot be sure the machine answering is the saved host: 1-1's session path accepts any TLS certificate and only enforces the operator-confirmed pin for folder shares and credential checks. A machine in the network path can therefore impersonate the host, capture credentials and proxy the desktop. Legacy mode (Standard RDP Security) is additionally unauthenticated and uses weak crypto by protocol design. This spec makes every credential- or file-releasing path prove the peer's identity first, hardens legacy mode for old-system compatibility, and closes the smaller webview, share-confinement, resource-clamp and input-validation findings.

## Boundary Context

- **In scope**: server identity verification on the session connect and reconnect paths; legacy-mode hardening (128-bit-only offer, legacy server-key pinning, autologon gating, UI warning); webview CSP; removal of the unused `get_connection_password` command; folder-share path confinement; server-size allocation clamps; `colorAccent` validation.
- **Out of scope**: IronRDP upstream crates; the updater and its signature flow (already verified); keyring storage design (already sound); CI pipeline changes; new protocol features; changing the default Security setting away from Automatic.
- **Adjacent expectations**: `rdp-folder-sharing` owns grants and the share commands; `rdp-session-actions` owns the session actor lifecycle. This spec consumes the existing pin store and review/confirm identity UI and extends them; it does not fork them.

## Requirements

### Requirement 1: Prove the server's identity before any credential is released on the session path

**Objective:** As a user connecting to a saved host, I want 1-1 to verify the server's TLS identity on the very connection that will carry my credentials, so that a machine in the network path cannot impersonate the host and capture my username and password.

#### Acceptance Criteria

1. When a session connects over TLS, 1-1 shall validate the server certificate on that same socket — chain to the system roots with the endpoint name checked, or an exact match against the operator-confirmed pin for that endpoint — before CredSSP/NLA or the Client Info PDU carries a password.
2. If the certificate is neither chain-valid for the endpoint nor matching a confirmed pin, 1-1 shall fail the connection with an error naming the endpoint and the observed fingerprint, and shall not release any credential, attach any folder share, or continue the session.
3. When the operator reviews and confirms a new or changed server identity, 1-1 shall save the pin atomically, bound to the saved host's revision, and the next connection shall accept exactly that key and reject any other.
4. When a session reconnects, 1-1 shall re-run the same verification on the new socket; a pin mismatch or failed chain shall end the session instead of continuing.
5. Where the certificate is chain-valid and no pin exists, 1-1 shall connect normally (no pin required for CA-valid servers).
6. When verification fails, the error and the session details shall point to the existing review-server-identity flow, and the flow shall be able to confirm the observed key for the endpoint.

### Requirement 2: Keep Legacy RDP security for old systems, hardened

**Objective:** As a user whose old RDP server refuses TLS and NLA, I want a clearly marked Legacy mode that keeps working but no longer leaks my stored password to an unauthenticated peer, so that compatibility with old systems does not become a credential theft path.

#### Acceptance Criteria

1. Legacy remains a per-host opt-in through the existing Security setting; 1-1 shall not change any host's setting automatically and shall keep telling the user at connect time that legacy encryption is weak and the host is not authenticated.
2. In the legacy security exchange, 1-1 shall offer only 128-bit RC4 (not 40- or 56-bit); if the server selects a weaker method, 1-1 shall refuse the connection with an explanation instead of negotiating it.
3. 1-1 shall pin the legacy server's RSA public key per endpoint in the same pin store (tagged as a legacy key), confirmable through the existing review/confirm flow.
4. When a host is in legacy mode, 1-1 shall send a stored password via autologon only if a confirmed pin for that endpoint exists; without a pin, 1-1 shall connect without autologon so the user types credentials at the server's own login screen, and shall never release the saved password automatically.
5. If the legacy server key changes after a pin was confirmed, 1-1 shall refuse to release credentials and shall require the operator to review the identity again.
6. While a legacy session runs, 1-1 shall show a persistent indicator that the session uses weak encryption and an unverified (or pin-verified) host.
7. Where a host is in legacy mode, 1-1 shall never attach a folder share (existing behavior, kept).

### Requirement 3: Harden the webview surface

**Objective:** As a user of the desktop app, I want the webview to run under a Content-Security-Policy and without any command that hands keychain secrets to renderer code, so that a future script injection or compromised frontend dependency cannot read my saved passwords.

#### Acceptance Criteria

1. 1-1 shall set a Content-Security-Policy in `src-tauri/tauri.conf.json` for the app's pages (default-src 'self', no wildcard hosts, styles/images limited to what the bundled UI needs), and the app shall render and function unchanged with it.
2. 1-1 shall remove the `get_connection_password` Tauri command, its registration in `lib.rs`, and its wrapper in `src/lib/tauri.ts` (no component calls it); `has_saved_password` remains the only keychain query the UI uses.
3. If a future feature needs the plaintext password in the renderer, it shall add a separate command gated behind an explicit per-use user confirmation; that work is out of scope here.

### Requirement 4: Confine shared folders against path traversal

**Objective:** As a user sharing one local folder, I want the remote host to be able to reach only that folder, so that a malicious or compromised remote server cannot read or write files elsewhere on my machine.

#### Acceptance Criteria

1. When the remote server sends a drive path (create, open, rename destination, directory listing), 1-1 shall normalize it, reject absolute paths, drive letters and any `..` component, and resolve the remainder against the bound grant root.
2. If the resolved path would leave the granted root — including via a rename destination or a link swapped after binding — 1-1 shall deny the operation.
3. 1-1 shall return the same denial result for outside-root paths as for other access denials, so the remote server cannot use error differences to probe which paths exist outside the share.
4. Tests shall cover `..` segments, encoded traversal, absolute paths, rename destinations, and symlink swaps inside the root.

### Requirement 5: Clamp server-controlled sizes before allocating

**Objective:** As a user, I want a malicious or buggy remote server to be unable to make 1-1 allocate huge framebuffers or spin on unknown device ids, so that a bad server cannot freeze or crash the client.

#### Acceptance Criteria

1. When the server announces a desktop size (initial connect or reactivation), 1-1 shall clamp width and height to the existing 8192×8192 bound before any framebuffer allocation, using checked arithmetic.
2. The mock-frame generator shall compute its buffer size with checked/saturating arithmetic and refuse sizes above the cap instead of overflowing.
3. When a drive request names an unknown device id, 1-1 shall answer with a protocol error without allocating per-request work or doing filesystem I/O.
4. Tests shall cover maximum and overflowing announced sizes and unknown device ids.

### Requirement 6: Validate imported color accents

**Objective:** As a user importing a connection from a file or command line, I want a hostile `colorAccent` value to be rejected, so that imported data cannot inject CSS into the app UI.

#### Acceptance Criteria

1. When a connection is created, updated or imported (UI, `.rdp` file, SSH config, `1-1 import` command line), 1-1 shall accept `colorAccent` only as a CSS hex color (`#rgb`, `#rrggbb`, `#rrggbbaa`) and store `null` otherwise.
2. Before rendering, the frontend shall apply the same rule to the stored value and fall back to the default accent for anything else.
3. Tests shall cover valid hex values, CSS injection payloads (`red; background: url(...)`, `expression(...)`, unclosed strings) and missing values on both the Rust and TypeScript sides.
