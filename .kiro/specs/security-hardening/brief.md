# Security hardening

## Problem and outcome

A user connecting to an RDP host from an untrusted network (rogue Wi-Fi, ARP-spoofed LAN, DNS hijack) currently gets no server authentication on the main session path: the TLS handshake accepts any certificate and the operator-confirmed pin is only enforced for folder shares and credential checks, so a machine in the path can impersonate the host, capture the CredSSP username/password and proxy the whole desktop session. The Sunfire Review depth scan of 2026-12-10 (run `20261210-114506-47d12f`) recorded this as 3 high findings (one flow at `rdp/client.rs:708`, `rdp/peer_identity.rs:207`, `rdp/legacy_security.rs:513`), 2 medium (legacy RC4/MD5-SHA1 primitives), and 12 low findings (no CSP, an unused command that reads keychain passwords into the webview, share path traversal, server-size allocation clamps, stored CSS injection via imported `colorAccent`). The outcome: every path that releases a credential or local file first proves the peer's identity; the remaining weaknesses are closed or explicitly accepted with a warning.

## Approach and boundary candidates

Close the identity gap on the session path by calling the existing `SignedTls::verify` (chain against system roots + endpoint name, or the operator-confirmed pin) on the same socket before `connect_finalize`, and make reconnects re-verify. Keep Legacy RDP security for old systems that refuse TLS/NLA, but harden it: offer only 128-bit RC4, pin the legacy server RSA key through the existing review/confirm flow, require a confirmed pin before autologon sends a stored password, keep folder shares off in legacy mode, and show a persistent warning. Webview: set a real CSP in `tauri.conf.json` and remove the unused `get_connection_password` command. Folder share: normalize and confine remote paths inside the bound grant root with no outside-root existence oracle. Clamps: bound server-announced desktop sizes before framebuffer allocation with checked arithmetic; answer unknown drive device ids without doing work. Validate `colorAccent` as a CSS hex color at every entry point.

## Existing spec touchpoints and constraints

- `rdp-folder-sharing` owns the grant store, the share commands and the pin-based share verification (`rdp/peer_identity.rs`, `pins.rs`); this spec extends the pin store with legacy keys and consumes the same review/confirm UI — coordinate, do not fork.
- `rdp-session-actions` owns the session connect/reconnect actor lifecycle in `rdp/session.rs`; the verification hook lands at the connect seam in `rdp/client.rs`.
- Constraint from the owner (2026-12-10): **Legacy RC4 is sometimes needed for old-system compatibility** — it must remain selectable, hardened, never the default, and never silently downgrade a TLS-capable host.
- Rust style per `.kiro/steering/tech.md` (beautiful-rust application rules): no `unwrap()` outside tests, `Result` for failures, `// SAFETY:` on unsafe, checked arithmetic for sizes. Tests: `cargo nextest run` + `cargo test --doc`, `npx vitest run`, `npx tsc --noEmit`, clippy `-D warnings`.
- Findings are hypotheses from reading code (Sunfire run 20261210-114506-47d12f); each is confirmed against current code during implementation.

## Upstream and downstream work

- No upstream IronRDP changes: the fix uses the existing `SignedTls::verify` seam in `rdp/peer_identity.rs`; the accept-any `SignatureVerifier` stays for the TOFU discovery/review handshake only.
- Lab acceptance: a MITM fixture (scripted TLS endpoint with a self-signed cert answering the RDP negotiation) proves the client refuses credentials; a pin-rotation fixture proves reconnects fail closed; a legacy fixture with a 128-bit server proves legacy still connects with a confirmed pin.
- Downstream: after implementation, re-run the Sunfire Review scan and expect the 3 high + 2 medium findings closed; the low findings closed by tasks 4–6 of `tasks.md`.
