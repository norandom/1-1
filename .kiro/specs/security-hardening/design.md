# Security hardening design

## Overview

**Purpose**: Close the identity gap on the RDP session path and the scan's smaller hardening findings, so that credentials and shared folders are only ever released to a proven peer.
**Users**: every user connecting to a saved host, especially from untrusted networks; users with old servers that need Legacy mode.
**Impact**: the session connect path changes from "accept any certificate, verify only for shares/checks" to "verify on the same socket before credentials"; legacy mode gains 128-bit-only negotiation and server-key pinning; the webview gets a CSP; the share worker gets strict path confinement; framebuffer allocation gets clamps.

### Goals

- No credential (CredSSP/NLA or autologon Client Info PDU) is sent before the server's identity is proven on that socket (chain + name, or confirmed pin).
- Legacy RDP security remains available for old systems, but only at 128-bit RC4, with the server key pinned and autologon gated on that pin.
- Shared folders cannot be escaped via `..`/absolute paths, and denials do not leak outside-root existence.
- Server-controlled sizes are clamped with checked arithmetic before allocation.
- The webview runs under a CSP and has no keychain-reading command.

### Non-Goals

- No changes to IronRDP upstream crates; the accept-any `SignatureVerifier` stays only for the TOFU discovery/review handshake, never for the session path.
- No new protocol features, no updater/keyring redesign, no CI changes, no change to the default Security setting.
- FIPS/3DES legacy encryption is not added.

## Boundary Commitments

| Boundary | Commitment |
|---|---|
| This Spec Owns | Session-path peer verification (`rdp/client.rs`, `rdp/session.rs`), pin store extension for legacy keys (`rdp/peer_identity/pins.rs`), legacy negotiation hardening (`rdp/legacy_security.rs`, `crypto.rs`), webview CSP (`tauri.conf.json`), removal of `get_connection_password`, share path confinement (`rdp/folder_share.rs`, `unix.rs`, `worker.rs`), size clamps (`rdp/session.rs`, `rdp/display.rs`), `colorAccent` validation (Rust `store/connections.rs` + frontend). |
| Out of Boundary | Grant UI and share commands (`rdp-folder-sharing` spec), session actor lifecycle beyond the verification hook (`rdp-session-actions`), IronRDP upstream, updater, keyring storage design, CI. |
| Allowed Dependencies | Existing `SignedTls::verify` seam, existing `PinStore` + review/confirm commands, existing atomic writer, existing bound-root share handles, existing settings store. |
| Revalidation Triggers | Pin schema change; connect seam signature change; CSP breaking a UI feature; legacy method negotiation change; share root binding change. |

## Architecture

```mermaid
flowchart LR
    Connect[connect command] --> Target[ConnectionTarget]
    Target --> TCP[TCP + X.224]
    TCP --> HS[handshake: capture SPKI, accept-any verifier]
    HS --> Verify{SignedTls::verify<br/>chain+name or pin?}
    Verify -->|ok| CredSSP[connect_finalize: CredSSP / autologon]
    Verify -->|fail| FailClosed[fail closed: no credential, no share, error + review flow]
    Verify -->|ok + pin| Share[drive_channel only if grant matches pin]
    Reconnect[reconnect] --> TCP
```

Legacy mode reuses the same decision with the server's RSA key instead of a TLS SPKI:

```mermaid
flowchart LR
    Legacy[host Security = Legacy] --> Nego[Standard RDP Security exchange: offer 128-bit only]
    Nego --> Key[ServerKey::parse: RSA modulus+exponent]
    Key --> LegacyPin{confirmed legacy pin for endpoint?}
    LegacyPin -->|yes| Auto[autologon may send stored password]
    LegacyPin -->|no| NoAuto[no autologon: server login screen; no shares; warning shown]
    LegacyPin -->|changed| FailClosed2[refuse credentials; review again]
```

### Data models

- **Pin record v2** (`server-pins.json`): add a `kind` field — `"tls-spki"` (existing records, SHA-256 of the TLS SPKI DER) or `"legacy-rsa"` (SHA-256 of the little-endian RSA modulus + exponent as presented). The store reads v1 files (no `kind`) as `tls-spki` and rewrites on next change; unknown kinds make the entry inert (fail closed).
- **Connection validation**: `colorAccent` is validated in `store/connections.rs` at create/update/import time (`#rgb|#rrggbb|#rrggbbaa`, case-insensitive) and mirrored in `src/types.ts`/frontend before render.
- **CSP**: `app.security.csp` in `tauri.conf.json` set to `default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self'` (the bundled React build needs self scripts and inline styles; no remote origins).

### File structure plan

| Changes | Owner and contract |
|---|---|
| `src-tauri/src/rdp/client.rs`, `rdp/session.rs` | Look up the pin for the endpoint, call `SignedTls::verify` after handshake and before `connect_finalize`; fail closed on mismatch; re-verify on every reconnect. |
| `src-tauri/src/rdp/peer_identity.rs`, `pins.rs` | Expose pin lookup for both key kinds; v2 pin schema; legacy key fingerprint display. |
| `src-tauri/src/rdp/legacy_security.rs`, `crypto.rs` | Offer `128BIT` only; parse and hash the server key for pinning; refuse weaker server-selected methods. |
| `src-tauri/src/commands/peer_identity.rs`, frontend identity dialog | Review/confirm flow extended to legacy keys (same UI, kind label). |
| `src-tauri/tauri.conf.json` | CSP set (see Data models). |
| `src-tauri/src/lib.rs`, `commands/connection.rs`, `src/lib/tauri.ts` | Remove `get_connection_password` command, registration and wrapper. |
| `src-tauri/src/rdp/folder_share.rs`, `folder_share/unix.rs`, `worker.rs` | Normalize remote paths, reject `..`/absolute, resolve under the bound root via handle-relative ops, uniform denial result. |
| `src-tauri/src/rdp/session.rs`, `rdp/display.rs` | Clamp announced desktop size to 8192×8192 with checked arithmetic before allocation; checked mock-frame sizing; unknown device id → protocol error. |
| `src-tauri/src/store/connections.rs`, `src/types.ts`, connection form components | `colorAccent` hex validation on all entry points. |
| `src/components/session/` | Persistent legacy-security indicator while a legacy session runs. |

### Security Considerations

- Fail closed everywhere: verification failure releases nothing, shares nothing, and says why.
- The accept-any verifier remains only in `discover`/review, which never carries credentials (existing property, pinned by tests).
- Legacy mode's residual risk (RC4 confidentiality, no chain) is accepted only behind an explicit per-host opt-in, 128-bit-only, a confirmed server-key pin before any stored password is sent, no shares, and a persistent UI warning.
- No new secrets in logs: verification errors carry endpoint + fingerprint, never credentials.

### Testing Strategy

- Unit/integration (Rust, nextest): MITM fixture (self-signed cert on a scripted RDP endpoint) proves credentials are refused; chain-valid fixture connects; pin rotation fails closed; reconnect re-verifies; legacy 128-bit offered, 40/56 refused; legacy pin gate on autologon; path traversal fixtures (`..`, absolute, encoded, rename, symlink swap); size clamps at/above 8192 and u32::MAX; unknown device id; colorAccent payloads.
- Frontend (vitest): colorAccent validation; CSP smoke (app renders, no console violations in dev build).
- Gates: `cargo nextest run`, `cargo test --doc`, `npx vitest run`, `npx tsc --noEmit`, `cargo clippy -- -D warnings`, `cargo fmt --check`.
- After implementation: re-run the Sunfire Review scan; the 3 high and 2 medium findings must be closed or explicitly accepted.

## Requirements Traceability

| Requirement | Design section | Primary files |
|---|---|---|
| 1 Server verification before credentials | Architecture flow 1, Data models | `rdp/client.rs`, `rdp/session.rs`, `rdp/peer_identity.rs`, `pins.rs` |
| 2 Legacy hardening | Architecture flow 2 | `rdp/legacy_security.rs`, `crypto.rs`, `commands/peer_identity.rs` |
| 3 Webview hardening | Data models (CSP) | `tauri.conf.json`, `lib.rs`, `commands/connection.rs`, `src/lib/tauri.ts` |
| 4 Share path confinement | File structure plan | `rdp/folder_share.rs`, `folder_share/unix.rs`, `worker.rs` |
| 5 Size clamps | File structure plan | `rdp/session.rs`, `rdp/display.rs`, `folder_share/unix.rs` |
| 6 colorAccent validation | Data models | `store/connections.rs`, `src/types.ts`, form components |
