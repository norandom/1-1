# Design Document: Security hardening

## Overview

**Purpose**: This design closes the findings of the 2026-12-10 security scan. A session proves the server's identity on its own connection before a credential or a shared folder is released; Legacy security keeps working at 128 bits with a confirmable server key; the app window runs under a content security policy and cannot read saved passwords; shared-folder requests, announced desktop sizes and the accent colour are bounded at the point they enter.

**Users**: every user who connects to a saved host, above all from networks they do not control, and users with old hosts that need Legacy security.

**Impact**: the session path changes from "any certificate, identity checked only for shares and credential tests" to "identity checked on the same socket before `connect_finalize`". A host with a self-signed certificate and no confirmed identity is refused until the user has reviewed it once. Legacy sessions without a confirmed key no longer send a password.

### Goals

- No password leaves 1-1 on a session connection whose server identity was not accepted (TLS: chain and name, or the confirmed key; Legacy: the confirmed key).
- The order "verify, then release" is enforced by types, not by convention.
- Legacy offers 128-bit RC4 only; weaker key paths no longer exist in the code.
- A refused path, device or size costs no file work and no large allocation.
- The released window loads only bundled code and has no command that returns a saved password.

### Non-Goals

- No change to IronRDP crates; `SignatureVerifier` (possession of the key, no trust) stays for the handshake.
- No trust on first use without the user: the first key of a self-signed host is reviewed, not accepted silently.
- No 3DES/FIPS legacy encryption, no new protocol feature, no change of the Security default.
- No change to the updater, the keychain store, CI, grants or the share review of `rdp-folder-sharing`.
- No bounds inside the graphics pipeline or `SharedFrame` (recorded as a follow-up in `research.md`).

## Boundary Commitments

### This Spec Owns

- The identity decision on the session's connection: `SavedIdentity`, `VerifiedTls`, `IdentityRefusal`, and the rule that the TLS stream leaves `peer_identity` only through verification.
- The `kind` of a saved identity (`tls-spki`, `legacy-rsa`) and its backward-compatible storage in `server-pins.json`.
- Legacy hardening: the 128-bit-only offer, the enforcement of the confirmed key inside `LegacyStream`, the credential-free legacy discovery, the rule that an unconfirmed legacy host gets no password.
- The session's report of its security (`SessionSecurity`) and of a refused identity to the UI, the refusal panel and the legacy marker.
- The window's content security policy and the removal of `get_connection_password`.
- The lexical gate for share paths, the verified Windows link count, and the answer to unknown drive devices.
- `DesktopSize` and its use at connect, reconnect, reactivation and in `FrameBuffer`.
- `ColorAccent` on the Rust side and `accentOrDefault` on the TypeScript side.

### Out of Boundary

- Folder grants, their review and `attach::verify` (the grant's key must match): `rdp-folder-sharing`. This design only changes the type `drive_channel` receives.
- The session actor's life cycle beyond one new terminal reason and one new `ConnectionOutcome` variant: `rdp-session-actions`.
- Path resolution itself: the pinned drive backend `ironrdp-rdpdr-native`.
- `SharedFrame`, the graphics tap and surface sizes: the graphics specifications.
- A way to show a saved password in the window.

### Allowed Dependencies

- `rustls` chain and name validation and `rustls-native-certs`, as `SignedTls::verify` uses them today.
- `PinStore`, `LibraryStore::select_host_for_review` and `with_reviewed_host`, `write_atomic`.
- `ironrdp-connector` and `ironrdp-tokio` for the legacy discovery (the same connector the session uses).
- Tauri's `app.security.csp` and `devCsp`.
- Dependency direction in `src-tauri/src`: `store` → `rdp/peer_identity` → `rdp/legacy_security` → `rdp/client` → `rdp/identity_review` → `rdp/session` → `commands`. A module imports only from modules to its left. `rdp/desktop_bounds` imports nothing of the app; `rdp/folder_share` imports from `store` and `rdp/peer_identity` (as today) and from upstream crates.

### Revalidation Triggers

- A change of the `server-pins.json` record shape or of the meaning of `kind`.
- A change of `ConnectionOutcome`, `AttemptFn` or `SessionInfo` (session specs and their test stand-ins).
- A version change of `ironrdp-rdpdr-native` or `ironrdp-connector` (share characterization tests; legacy discovery).
- A new frontend dependency or asset origin (the policy).
- A new place that reads `colorAccent` or a new import source for hosts.

## Architecture

### Existing Architecture Analysis

- `peer_identity::handshake` proves possession of the leaf key and returns `SignedTls`. Trust is a second step, `SignedTls::verify(pin)`. The credential test and the folder attachment take that step; the session does not, and `into_parts` lets it.
- The session actor asks for a connection through `AttemptFn` and reads per-attempt inputs through closures (`ShareSource`, the display path). It has no access to `PinStore`.
- `LegacyStream` wraps the socket and rewrites PDUs in a `Transcoder`. The server key is parsed in `Transcoder::begin`, before the Security Exchange and Client Info PDUs.
- `ShareBackend` (policy) wraps the upstream drive backend; `WorkerBackend` admits requests against limits and runs them on a worker thread.
- Failures reach the UI as `SessionInfo.lastError`, a string.

### Architecture Pattern & Boundary Map

```mermaid
graph LR
    subgraph Stores
        PinStore
        LibraryStore
    end
    subgraph PeerIdentity
        Handshake
        VerifiedTls
        IdentityRefusal
    end
    subgraph Legacy
        LegacyStream
        LegacyDiscovery
    end
    Client[client connect path]
    Review[identity review]
    Session[session actor]
    Commands
    UI[window]

    PinStore --> Client
    Handshake --> VerifiedTls
    VerifiedTls --> Client
    IdentityRefusal --> Client
    LegacyStream --> Client
    Client --> Session
    LegacyDiscovery --> Review
    Handshake --> Review
    Review --> Commands
    Session --> Commands
    Commands --> UI
```

**Architecture Integration**:
- Selected pattern: a proof type at the existing seam. `SignedTls` yields its stream only as `VerifiedTls`; the legacy stream enforces its key itself. Rationale in `research.md`, "The TLS stream is released only by verification".
- Boundaries: `peer_identity` decides TLS trust, `legacy_security` decides legacy trust, `client` turns both into one `ConnectionOutcome`, the session decides what ends and what retries, the window only shows.
- Existing patterns kept: per-attempt inputs through a closure, statuses as serde enums mirrored in `src/types.ts`, thin commands, `invoke` only through `src/lib/tauri.ts`.
- New components: `rdp/identity_review.rs` (picks TLS or legacy discovery; needed because `pins` must not import `client`), `rdp/desktop_bounds.rs`, `IdentityRefusalPanel`, `SecurityStatus`, `src/lib/color-accent.ts`.
- Steering compliance: IronRDP types as upstream defines them; no custom path resolver; enums instead of flags; validated newtypes; `Result` for every failure; no `unwrap()` outside tests.

### Technology Stack

| Layer | Choice / Version | Role in Feature | Notes |
|-------|------------------|-----------------|-------|
| Frontend | React 19, TypeScript strict | Refusal panel, legacy marker, accent validation | No new package |
| Backend | Rust 2024, rustls and rustls-native-certs (as pinned) | Chain, name and pin verification | Already used by `SignedTls::verify` |
| Protocol | IronRDP connector and tokio crates (as pinned), `ironrdp-rdpdr-native` =0.9.0 | Legacy discovery; share confinement | No fork, no patch |
| Data | `server-pins.json`, written by `write_atomic` | Saved identities with a `kind` | Same file, optional new field |
| Runtime | Tauri 2.12, `app.security.csp` / `devCsp` | Window policy | Tauri adds script hashes and style nonces at build |

No new dependency on either side.

## File Structure Plan

### Directory Structure

```
src-tauri/src/
├── rdp/
│   ├── peer_identity.rs          # + SavedIdentity, KeyKind, VerifiedTls, IdentityRefusal; into_parts moves to VerifiedTls
│   ├── peer_identity/pins.rs     # + kind on PinRecord, saved(), offer() for both kinds, review split into select + offer
│   ├── legacy_security.rs        # + LegacyTrust, LegacyReport, key comparison in Transcoder::begin, ServerKey::id
│   ├── legacy_security/crypto.rs # 128-bit only: Method and salting removed
│   ├── legacy_security/stream.rs # LegacyStream::new takes LegacyTrust and the report cell
│   ├── identity_review.rs        # NEW: observe(host) -> ObservedIdentity, TLS or legacy by the host's Security setting
│   ├── desktop_bounds.rs         # NEW: DesktopSize, OversizedDesktop, MAX_DESKTOP_AXIS
│   ├── client.rs                 # verify before connect_finalize; ConnectionTrust; IdentityRefused outcome; legacy sign-in; discover_legacy_key
│   ├── credential_probe.rs       # uses into_verified instead of verify + into_parts
│   ├── session.rs                # IdentitySource; terminal reasons; SessionSecurity and refusal in SessionInfo; DesktopSize at three sites
│   ├── display.rs                # FrameBuffer::new(DesktopSize)
│   ├── folder_share.rs           # policy::lexically_inside; verified Windows link count
│   ├── folder_share/attach.rs    # drive_channel takes &VerifiedTls
│   ├── folder_share/worker.rs    # unknown device refused at admission
│   └── folder_share/unix.rs      # DriveRouter replies to unknown devices
├── commands/
│   ├── peer_identity.rs          # review_server_identity uses identity_review::observe
│   ├── session.rs                # builds the IdentitySource from PinStore
│   └── connection.rs             # get_connection_password removed
├── store/connections.rs          # ColorAccent newtype on ConnectionConfig and ConnectionInput
├── lib.rs                        # command registration without get_connection_password
└── ../tauri.conf.json            # app.security.csp and devCsp

src/
├── types.ts                      # SessionSecurity, IdentityRefusal, kind and keyBits on ServerIdentityReview
├── lib/tauri.ts                  # getConnectionPassword removed
├── lib/color-accent.ts           # NEW: isAccent, accentOrDefault, DEFAULT_ACCENT
├── lib/host-command.ts           # accent written and read through isAccent
├── components/session/IdentityRefusalPanel.tsx   # NEW: fingerprint, review, connect again
├── components/session/SessionCanvas.tsx          # shows the panel in the error state
├── components/session/DocumentTabs.tsx           # legacy badge on the session's tab
├── components/layout/SecurityStatus.tsx          # NEW: legacy marker text in the status bar
├── components/layout/StatusBar.tsx               # mounts SecurityStatus
├── components/connections/ServerIdentityDialog.tsx  # kind label, key size, weak-key warning
└── components/{dashboard/DashboardCard,connections/ConnectionForm,connections/QuickConnect}.tsx  # accentOrDefault
```

### Modified Files

Tests live beside their modules: `rdp/peer_identity/tests.rs`, `peer_identity/pins/tests.rs`, `rdp/legacy_security/tests.rs`, `rdp/folder_share/tests.rs` and `unix_tests.rs`, `rdp/credential_probe/tests.rs`, the test modules of `session.rs`, `client.rs` and `store/connections.rs`, and `src/lib/__tests__/`. Every test stand-in for `AttemptFn` in `session.rs` and its submodules takes the new `ConnectionTrust` parameter.

## System Flows

### Connect with TLS

```mermaid
sequenceDiagram
    participant S as Session actor
    participant C as Client connect path
    participant P as Peer identity
    participant H as Host
    S->>C: attempt with ConnectionTrust
    C->>H: TCP and X224 negotiation
    C->>P: handshake
    P->>H: TLS, key possession checked
    P-->>C: SignedTls
    C->>P: into_verified with SavedIdentity
    alt accepted
        P-->>C: VerifiedTls
        C->>P: drive_channel with VerifiedTls
        C->>H: connect_finalize, CredSSP and sign-in
        C-->>S: RealSession
    else refused
        P-->>C: IdentityRefusal
        C-->>S: IdentityRefused, socket closed
        S-->>S: terminal, no retry
    end
```

- Handshake and verification share the existing 15-second timeout.
- `ConnectionTrust.identity` is read by the session through `IdentitySource` on every attempt, so a reconnect sees an identity confirmed or changed meanwhile (1.7). A store that cannot be read is `Err` and becomes `IdentityRefusal::StoreUnreadable` before the socket opens (1.6).

### Connect with Legacy security

```mermaid
flowchart TD
    Start[Host set to Legacy] --> Saved{Saved identity}
    Saved -->|legacy key| WithPw[Connector built with password]
    Saved -->|none| NoPw[Connector built without password]
    Saved -->|TLS key or unknown kind| Refuse[IdentityRefused, no socket]
    WithPw --> Pinned[LegacyStream with Pinned key]
    NoPw --> Unpinned[LegacyStream Unpinned]
    Pinned --> Begin[Connect Response: method and server key]
    Unpinned --> Begin
    Begin --> Method{128 bit RC4}
    Method -->|no| Weak[Failed: strength named]
    Method -->|yes| Key{Key matches trust}
    Key -->|Pinned, equal| Go[Security Exchange, Client Info with password]
    Key -->|Pinned, different| Changed[IdentityRefused: changed]
    Key -->|Unpinned| GoNoPw[Security Exchange, Client Info without password]
    Go --> Sess[Session, marker: weak, confirmed]
    GoNoPw --> SessU[Session, marker: weak, not confirmed, no password sent]
```

- The password decision is made from the saved identity before the socket opens; the key is enforced in `Transcoder::begin`, before the Security Exchange PDU. Both must agree for a password to leave: a pinned stream that sees another key stops before any client data PDU.
- Review of a legacy host runs the same exchange with `LegacyTrust::Discover` and no credentials; the transcoder stops after the Connect Response and writes nothing more.

### Refusal, review and connect again

```mermaid
stateDiagram-v2
    [*] --> Refused: session ends with identityRefusal
    Refused --> Reviewing: Review server identity
    Reviewing --> Refused: cancel or expired
    Reviewing --> Confirmed: confirm
    Confirmed --> Connecting: Connect again
    Connecting --> Connected: confirmed key presented
    Connecting --> Refused: another key presented
```

The review is a separate, credential-free connection, as today. The connection after it checks its own socket against the saved key, so a different answerer at connect time is refused.

## Requirements Traceability

| Requirement | Summary | Components | Interfaces | Flows |
|-------------|---------|------------|------------|-------|
| 1.1 | Check before any credential | VerifiedTls, client connect path | `SignedTls::into_verified` | Connect with TLS |
| 1.2 | No pin: chain and name | VerifiedTls | `SavedIdentity::None` branch | Connect with TLS |
| 1.3 | Pin is exclusive | VerifiedTls | `SavedIdentity::Tls` branch | Connect with TLS |
| 1.4 | Refusal releases nothing | client connect path | `ConnectionOutcome::IdentityRefused` | Connect with TLS |
| 1.5 | Address, fingerprint, new or changed | IdentityRefusal, IdentityRefusalPanel | `SessionInfo.identityRefusal` | Refusal, review |
| 1.6 | Unreadable store refuses | IdentitySource, client connect path | `IdentityRefusal::StoreUnreadable` | Connect with TLS |
| 1.7 | Reconnect re-checks | session actor | `IdentitySource` read per attempt | Connect with TLS |
| 1.8 | No retry after refusal | session actor | `DisconnectReason::IdentityRefused` | Connect with TLS |
| 1.9 | Review offered in place | IdentityRefusalPanel | `ServerIdentityDialog` | Refusal, review |
| 1.10 | Connect again in place | IdentityRefusalPanel | existing connect action | Refusal, review |
| 1.11 | Log names fingerprint, never a password | client connect path | `IdentityRefusal: Display` | — |
| 2.1 | Legacy only by the user's choice | client connect path (unchanged) | `SecurityLayer` | — |
| 2.2 | Offer 128 bits only | Legacy transcoder | `OFFERED_METHODS` | Connect with Legacy |
| 2.3 | Other strength refused, named | Legacy transcoder | `Transcoder::begin` error | Connect with Legacy |
| 2.4 | Review shows legacy key and size | identity_review, ServerIdentityDialog | `ObservedIdentity`, `IdentityReview.kind/keyBits` | Refusal, review |
| 2.5 | Confirmed legacy key saved | PinStore | `PinRecord.kind` | — |
| 2.6 | Kinds are not interchangeable | PinStore, client connect path | `SavedIdentity`, `IdentityRefusal::Changed` | Connect with Legacy |
| 2.7 | Confirmed and matching: password sent | client connect path | `LegacySignIn::WithPassword`, `LegacyTrust::Pinned` | Connect with Legacy |
| 2.8 | Not confirmed: no password | client connect path | `LegacySignIn::OnHostScreen` | Connect with Legacy |
| 2.9 | Other key: refused as changed | Legacy transcoder, client connect path | `LegacyReport`, `IdentityRefused` | Connect with Legacy |
| 2.10 | Persistent marker | SessionSecurity, DocumentTabs badge, SecurityStatus | `SessionInfo.security` | — |
| 2.11 | Marker explains missing password | SecurityStatus | `LegacyIdentity::Unconfirmed` | — |
| 2.12 | No share on legacy | client connect path (unchanged) | `finish_legacy_connection` | — |
| 3.1 | Bundle-only sources | Window policy | `app.security.csp` | — |
| 3.2 | Backend-only connections, no embedding | Window policy | `connect-src`, `frame-ancestors`, `object-src`, `form-action` | — |
| 3.3 | App works unchanged | Window policy | built-app check | — |
| 3.4 | Development policy | Window policy | `app.security.devCsp` | — |
| 3.5 | No command returns a password | Password command removal | `lib.rs` registration | — |
| 4.1 | Resolve inside the folder | upstream backend (pinned by tests) | `RelativePath`, handle-relative opens | — |
| 4.2 | Dot, rooted, drive forms refused without file work | Share path gate | `policy::lexically_inside` | — |
| 4.3 | Links and mounts not followed | upstream backend; verified link count | `resolves_to` on Windows, `O_NOFOLLOW` on Unix | — |
| 4.4 | Same answer whatever exists outside | Share path gate | one `ACCESS_DENIED` before any file call | — |
| 4.5 | Forward slashes are separators | Share path gate | `normalize_separators` runs first | — |
| 5.1 | Oversized or empty desktop ends the session | DesktopSize, session actor | `DesktopSize::announced` | — |
| 5.2 | Decided before allocation | DesktopSize | constructor is the only way to a size | — |
| 5.3 | No retry | session actor | `DisconnectReason::DesktopRefused` | — |
| 5.4 | Within bound: as today | DesktopSize | — | — |
| 5.5 | Placeholder within bound | DesktopSize, FrameBuffer | `DesktopSize::requested` | — |
| 5.6 | Unknown device: error reply, no file work | Share worker admission | `WorkerBackend` device set | — |
| 5.7 | Capacity kept, one log line | Share worker admission | no ticket taken; `unknown_device_logged` | — |
| 6.1 | Hex colours only, every entry | ColorAccent | `ColorAccent::parse`, lenient deserialize | — |
| 6.2 | Otherwise no accent, host kept | ColorAccent | `Option<ColorAccent>` | — |
| 6.3 | UI applies the rule when showing | color-accent.ts | `accentOrDefault` | — |
| 6.4 | Command line carries valid accents only | host-command.ts | `isAccent` | — |

## Components and Interfaces

| Component | Domain/Layer | Intent | Req Coverage | Key Dependencies | Contracts |
|-----------|--------------|--------|--------------|------------------|-----------|
| VerifiedTls and IdentityRefusal | rdp/peer_identity | Release the TLS stream only for an accepted identity | 1.1–1.5, 1.11 | rustls (P0) | Service |
| PinStore identity kinds | rdp/peer_identity/pins | Save and read identities of two kinds | 1.6, 2.5, 2.6 | write_atomic (P0), LibraryStore (P0) | Service, State |
| Legacy transcoder trust | rdp/legacy_security | 128-bit only; enforce or report the server key | 2.2, 2.3, 2.9 | — | Service, State |
| Identity review | rdp/identity_review | Observe a host's key without credentials, by its Security setting | 2.4 | peer_identity (P0), client (P0) | Service |
| Client connect path | rdp/client | Verify, decide the legacy sign-in, produce one outcome | 1.1, 1.4, 1.6, 2.1, 2.7–2.9, 2.12 | all above (P0) | Service |
| Session actor additions | rdp/session | Read trust per attempt, end without retry, report to the UI | 1.7, 1.8, 2.10, 5.1, 5.3 | client (P0), desktop_bounds (P0) | State |
| DesktopSize | rdp/desktop_bounds | A desktop size that is known to be within bounds | 5.1, 5.2, 5.4, 5.5 | — | Service |
| Share path gate | rdp/folder_share policy | Refuse paths that leave the folder before any file call | 4.2–4.5 | upstream backend (P0) | Service |
| Share worker admission | rdp/folder_share/worker | Answer unknown devices at once | 5.6, 5.7 | — | Service |
| ColorAccent | store/connections | An accent that is a hex colour | 6.1, 6.2 | serde (P0) | Service |
| Window policy | tauri.conf.json | Restrict what the window loads and reaches | 3.1–3.4 | Tauri (P0) | State |
| Password command removal | commands, lib.rs, lib/tauri.ts | No path for a saved password into the window | 3.5 | — | API |
| IdentityRefusalPanel | UI session | Show a refusal, start the review, connect again | 1.5, 1.9, 1.10, 2.9 | ServerIdentityDialog (P0) | State |
| SecurityStatus and tab badge | UI layout, session | Mark legacy sessions | 2.10, 2.11 | SessionInfo (P0) | State |
| color-accent.ts | UI lib | One rule for showing and writing accents | 6.3, 6.4 | — | Service |

### Peer identity

#### VerifiedTls and IdentityRefusal

| Field | Detail |
|-------|--------|
| Intent | The only way from a TLS handshake to a stream that may carry credentials |
| Requirements | 1.1, 1.2, 1.3, 1.4, 1.5, 1.11 |

**Responsibilities & Constraints**
- `SignedTls` keeps its fields private and loses `into_parts`. The review path shuts the stream down inside the module, as today.
- `VerifiedTls` owns the stream, the CredSSP public key and the observed identity. It is constructed only by `into_verified`.
- With a pin, equality of endpoint and key decides and the chain is not consulted (1.3). Without, chain and name decide (1.2). A saved identity of the legacy kind, or one this build cannot interpret (`SavedIdentity::Unknown`), refuses a TLS connection as changed (2.6).
- `IdentityRefusal: Display` is the text for the log and `lastError`; it holds address and fingerprints only (1.11).

**Dependencies**
- Inbound: client connect path, credential probe, share attachment (P0)
- External: rustls, rustls-native-certs — chain and name validation (P0)

**Contracts**: Service [x] / API [ ] / Event [ ] / Batch [ ] / State [ ]

##### Service Interface

```rust
/// What is confirmed for one address, read once per connection attempt.
pub(crate) enum SavedIdentity {
    None,
    Tls(ConfirmedPin),
    Legacy(LegacyKeyId),
    /// A record this build cannot interpret. Matches nothing.
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum KeyKind { TlsSpki, LegacyRsa }

/// SHA-256 over the legacy RSA key as presented: modulus, little-endian
/// without padding, then the exponent as four little-endian bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct LegacyKeyId(pub(crate) [u8; 32]);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "cause", rename_all = "camelCase")]
pub(crate) enum IdentityRefusal {
    /// No identity is confirmed and the certificate is not valid for the address.
    Unconfirmed { endpoint: String, kind: KeyKind, observed_fingerprint: String },
    /// An identity is confirmed and the server presented another key, or a key of the other kind.
    Changed { endpoint: String, kind: KeyKind, observed_fingerprint: Option<String>, confirmed_fingerprint: Option<String> },
    /// The saved identities could not be read.
    StoreUnreadable { endpoint: String },
}

impl<S> SignedTls<S> {
    pub(crate) async fn into_verified(self, saved: &SavedIdentity) -> Result<VerifiedTls<S>, IdentityRefusal>;
}

impl<S> VerifiedTls<S> {
    /// Whether this connection presents the key a folder was granted for.
    pub(crate) fn presents(&self, pin: &ConfirmedPin) -> bool;
    pub(crate) fn identity(&self) -> &ObservedPeer;
    pub(crate) fn into_parts(self) -> (TlsStream<S>, Vec<u8>);
}
```

- Preconditions: `self` comes from `handshake` on the session's socket.
- Postconditions: on `Err` the stream is dropped (the socket closes); no byte of application data was written.
- Invariants: no function of `peer_identity` returns the `TlsStream` except `VerifiedTls::into_parts`.

**Implementation Notes**
- Integration: `SignedTls::verify` and `VerifiedPeer` are removed; `discover_trusted` uses `into_verified` and drops the result after shutdown. `attach::verify` becomes `tls.presents(&reviewed)`. `Changed.observed_fingerprint` is `None` only when the refusal is decided before a socket exists (kind mismatch).
- Validation: unit tests with the existing self-signed and CA fixtures of `peer_identity/tests.rs`.
- Risks: reading the system roots per attempt; see `research.md`.

#### PinStore identity kinds

| Field | Detail |
|-------|--------|
| Intent | One saved identity per address, of a stated kind |
| Requirements | 1.6, 2.5, 2.6 |

**Responsibilities & Constraints**
- `PinRecord` gains `kind`; the hash keeps its stored name `spkiSha256` so existing files and older builds read on.
- `saved(&Endpoint)` is the session's read; `lookup` stays for the share and credential-test callers and returns `None` for a non-TLS record.
- A read error stays an error (1.6); it is never mapped to `SavedIdentity::None`.

**Contracts**: Service [x] / API [ ] / Event [ ] / Batch [ ] / State [x]

##### Service Interface

```rust
pub(crate) struct ObservedIdentity {
    pub(crate) endpoint: Endpoint,
    pub(crate) kind: KeyKind,
    pub(crate) sha256: [u8; 32],
    /// The RSA modulus size for a legacy key.
    pub(crate) key_bits: Option<u32>,
}

impl PinStore {
    pub(crate) fn saved(&self, endpoint: &Endpoint) -> io::Result<SavedIdentity>;
    /// The host as selected for a review; the caller observes its key next.
    pub(crate) fn select(&self, library: &LibraryStore, id: &str) -> io::Result<Arc<ConnectionConfig>>;
    pub(crate) fn offer(&self, library: &LibraryStore, host: &Arc<ConnectionConfig>, observed: ObservedIdentity) -> io::Result<IdentityReview>;
    // confirm, cancel, lookup: signatures unchanged
}
```

##### State Management

- State model: `server-pins.json`, a map from `host:port` to `{ "revision": uuid, "spkiSha256": [32 bytes], "kind": "tls-spki" | "legacy-rsa" }`. `kind` absent means `tls-spki`. Any other string deserializes to an internal `Unknown` (serde `other`) and yields `SavedIdentity::Unknown`.
- Persistence & consistency: unchanged — lock file, compare with the draft's previous record, `write_atomic`.
- `IdentityReview` (to the window) gains `kind: KeyKind` and `keyBits: number | null`; `previousFingerprint` is shown whatever the previous kind was.

**Implementation Notes**
- Integration: `PinStore::review` is replaced by `select` + `offer`; `commands/peer_identity.rs` calls `identity_review::observe` between them. No migration step: files are rewritten in the new shape on the next confirmation.
- Risks: an older build treats a `legacy-rsa` record as a TLS key; it never matches, so shares and credential tests fail closed.

### Legacy security

#### Legacy transcoder trust

| Field | Detail |
|-------|--------|
| Intent | Negotiate 128-bit RC4 only and enforce or report the server's key before any client data |
| Requirements | 2.2, 2.3, 2.9 |

**Responsibilities & Constraints**
- The GCC security block offers `0x02` (128-bit) alone. `Method`, `key_len` branches and salting are removed from `crypto.rs`; `SessionKeys::derive` takes no method.
- `Transcoder::begin` order: read method and level; refuse anything but 128-bit RC4, naming the bits or the raw value; parse the key; compute `LegacyKeyId`; write the report; apply the trust; only then derive keys and stage the Security Exchange.
- `Pinned(expected)` with another key and `Discover` both return an error from `begin`, so `LegacyStream` fails the read and nothing further is written.

**Contracts**: Service [x] / API [ ] / Event [ ] / Batch [ ] / State [x]

##### Service Interface

```rust
pub enum LegacyTrust {
    /// The confirmed key; any other ends the connection.
    Pinned(LegacyKeyId),
    /// No key is confirmed; the caller sends no password.
    Unpinned,
    /// Stop after the server's key was read.
    Discover,
}

/// What the exchange saw, for the creator of the stream.
#[derive(Clone, Copy)]
pub struct LegacyObservation { pub key: LegacyKeyId, pub key_bits: u32, pub matched: KeyMatch }
pub enum KeyMatch { Confirmed, NotConfirmed, Different }

pub type LegacyReport = std::sync::Arc<std::sync::OnceLock<LegacyObservation>>;

impl<S> LegacyStream<S> {
    pub fn new(stream: S, trust: LegacyTrust, report: LegacyReport) -> Self;
}
```

- Preconditions: one stream per connection.
- Postconditions: the report is set exactly when a server key was parsed; with `KeyMatch::Different` or under `Discover` no PDU after the Connect Response reached the socket.
- Invariants: no key shorter than 128 bits is derived anywhere.

**Implementation Notes**
- Validation: the scripted-server suite in `legacy_security/tests.rs` gains the method matrix (40, 56, 128, FIPS, unknown) and the three trust modes, asserting the bytes written after the Connect Response.
- Risks: the 40/56-bit test vectors are deleted with the code; the 128-bit vectors stay.

#### Identity review

| Field | Detail |
|-------|--------|
| Intent | Obtain a host's key candidate without credentials, whichever security the host uses |
| Requirements | 2.4 |

```rust
/// TLS discovery for an Automatic host, the legacy exchange up to the
/// server's key for a Legacy host. Sends no credential in either case.
pub(crate) async fn observe(host: &ConnectionConfig) -> io::Result<ObservedIdentity>;
```

- `client::discover_legacy_key(config)` builds the connector with an empty password and no channels, uses `LegacyStream` with `LegacyTrust::Discover`, runs `connect_begin` and `connect_finalize` until the stream stops, and returns the report under the existing 15-second discovery timeout.
- `ServerIdentityDialog` shows "Legacy RDP key, N bits" for `kind: 'legacy-rsa'` and a warning below 2048 bits that the key itself is weak.

### Connection

#### Client connect path

| Field | Detail |
|-------|--------|
| Intent | One place where trust inputs become either a session or a typed refusal |
| Requirements | 1.1, 1.4, 1.6, 2.1, 2.7, 2.8, 2.9, 2.12 |

**Contracts**: Service [x] / API [ ] / Event [ ] / Batch [ ] / State [ ]

##### Service Interface

```rust
/// What one attempt may trust. Replaces the `share` parameter of `AttemptFn`
/// and of `attempt_rdp_connection_with_share`.
pub(crate) struct ConnectionTrust {
    pub(crate) identity: io::Result<SavedIdentity>,
    pub(crate) share: Vec<ShareGrant>,
}

/// How a legacy session signs in.
pub(crate) enum LegacySignIn { WithPassword, OnHostScreen }

pub enum ConnectionOutcome {
    // existing variants unchanged, RealSessionLegacy gains:
    //     identity: LegacyIdentity,
    /// The server's identity was not accepted. Nothing was released.
    IdentityRefused(IdentityRefusal),
    // ...
}
```

Order in `attempt_rdp_connection_with_share`:
1. `ConnectionTarget::new`. If `trust.identity` is `Err`, return `IdentityRefused(StoreUnreadable)` before dialing.
2. Legacy host: `SavedIdentity::Legacy(key)` gives `WithPassword` and `Pinned(key)`; `None` gives `OnHostScreen` and `Unpinned`; `Tls` or `Unknown` returns `IdentityRefused(Changed)` before dialing. The connector config is built with the password only for `WithPassword`.
3. TLS host: negotiate, `handshake`, `into_verified(&saved)`; on `Err` return `IdentityRefused`. Then `drive_channel(&verified, ...)`, `into_parts`, `connect_finalize`.
4. Legacy host after `connect_finalize`: if it failed and the report says `Different`, return `IdentityRefused(Changed)` with both fingerprints; otherwise the existing failure text. On success the outcome carries `LegacyIdentity::Confirmed` or `Unconfirmed`.

- Postconditions: `connect_finalize` on a TLS stream is reachable only with a `VerifiedTls`; on a legacy stream a non-empty password implies `LegacyTrust::Pinned`.
- `attempt_rdp_connection` (probes, baseline) passes `SavedIdentity::None`: chain and name only.

**Implementation Notes**
- Integration: the stale comment "An ordinary desktop permits self-signed hosts" is replaced. `build_connector_config_with_codecs` keeps its signature; the caller passes `""` for `OnHostScreen`.
- Validation: a scripted TLS endpoint with a self-signed certificate asserts that no byte follows the handshake when no pin is saved.

#### Session actor additions

| Field | Detail |
|-------|--------|
| Intent | Feed trust to each attempt, stop for good on a refusal, tell the window |
| Requirements | 1.7, 1.8, 2.10, 5.1, 5.3 |

**Contracts**: Service [ ] / API [ ] / Event [ ] / Batch [ ] / State [x]

##### State Management

```rust
/// Read on every attempt, like `ShareSource`.
pub(crate) type IdentitySource = Arc<dyn Fn(&Endpoint) -> io::Result<SavedIdentity> + Send + Sync>;

#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum SessionSecurity { Tls, Legacy { identity: LegacyIdentity } }

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LegacyIdentity { Confirmed, Unconfirmed }
```

- `SessionInfo` gains `security: Option<SessionSecurity>` (set when connected) and `identity_refusal: Option<IdentityRefusal>`.
- `DisconnectReason` gains `IdentityRefused` and `DesktopRefused`. Like `CodecTerminal`, neither enters `run_reconnect_loop`; inside the loop, `ConnectionOutcome::IdentityRefused` breaks it. The state becomes `SessionState::Error(text)`, `last_error` the refusal's text.
- The three sites that take `connection_result.desktop_size` or the reactivated size call `DesktopSize::announced` first; an error ends the session with `DesktopRefused` before `DecodedImage::new`.
- `commands/session.rs` builds the `IdentitySource` from `PinStore::saved`, beside `share_source`.

**Implementation Notes**
- Integration: mirrored types in `src/types.ts`: `SessionSecurity`, `IdentityRefusal`, both optional on `SessionInfo`.
- Risks: the many `AttemptFn` stand-ins in session tests change mechanically (one parameter type).

#### DesktopSize

| Field | Detail |
|-------|--------|
| Intent | A width and height that are non-zero and at most 8192 |
| Requirements | 5.1, 5.2, 5.4, 5.5 |

```rust
pub(crate) const MAX_DESKTOP_AXIS: u16 = 8192;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct DesktopSize { width: NonZeroU16, height: NonZeroU16 }

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct OversizedDesktop { pub(crate) width: u32, pub(crate) height: u32 }

impl DesktopSize {
    /// A size the server announced. Refused outside the bound.
    pub(crate) fn announced(width: u16, height: u16) -> Result<Self, OversizedDesktop>;
    /// A size the client chose itself: saturated into the bound.
    pub(crate) fn requested(width: u32, height: u32) -> Self;
    pub(crate) fn width(self) -> u16;
    pub(crate) fn height(self) -> u16;
    /// Bytes of an RGBA picture; at most 2^28, so it cannot overflow.
    pub(crate) fn rgba_len(self) -> usize;
}
```

- `FrameBuffer::new` and `generate_mock_frame` take `DesktopSize`; callers in `session.rs` pass `DesktopSize::requested(width, height)`.
- `OversizedDesktop: Display` gives "The host announced a desktop of W x H pixels; 1-1 supports up to 8192 x 8192."

### Folder share

#### Share path gate

| Field | Detail |
|-------|--------|
| Intent | Decide "this path leaves the folder" from the text alone, before any file call |
| Requirements | 4.2, 4.3, 4.4, 4.5 |

```rust
/// Whether a server path stays inside a shared folder as written: no `.` or
/// `..` part, not rooted beyond one leading separator, no drive or device prefix.
pub(super) fn lexically_inside(remote_path: &str) -> bool;
```

- `ShareBackend::handle_drive_io_request` runs `normalize_separators`, then the gate on the create path, the directory-query path (its last part may be a pattern) and the rename target. A path that fails gets the request's reply shape with `NtStatus::ACCESS_DENIED`. `link_count` is not reached.
- Windows `policy::link_count` keeps its open by path under the root's guards, then requires `resolves_to` the root's final path as a prefix of the handle's final path; otherwise it returns an error and the change is refused.
- Links and mounts below the root stay the upstream backend's refusal (not followed). Tests pin that on Unix and Windows.

**Implementation Notes**
- Integration: the gate is stricter than nothing and never looser than upstream; a path upstream would refuse for other reasons (reserved names, length) still reaches upstream.
- Validation: for each refused spelling, a test asserts the reply status and, with a recording backend, that the inner backend saw no request.

#### Share worker admission

| Field | Detail |
|-------|--------|
| Intent | A request for a device 1-1 did not announce costs one reply and nothing else |
| Requirements | 5.6, 5.7 |

- `WorkerBackend` holds the announced device ids (it already receives them with the status cells). `handle_drive_io_request` and `handle_drive_device_control` check the id before `admit`; an unknown id returns `error_reply(req, NtStatus::INVALID_DEVICE_REQUEST)` or `control_error` directly.
- A `bool` field records that the one log line was written.
- `unix::DriveRouter` returns the same reply instead of an empty list and no longer logs per request.

### Store

#### ColorAccent

| Field | Detail |
|-------|--------|
| Intent | An accent colour that is a hex colour by construction |
| Requirements | 6.1, 6.2 |

```rust
/// `#rgb`, `#rrggbb` or `#rrggbbaa`, ASCII hex digits in either case.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ColorAccent(String);

impl ColorAccent {
    pub fn parse(value: &str) -> Option<Self>;
    pub fn as_str(&self) -> &str;
}

/// For `Option<ColorAccent>` fields: any other value reads as `None`.
fn lenient_accent<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<ColorAccent>, D::Error>;
```

- `ConnectionConfig.color_accent` and `ConnectionInput.color_accent` become `Option<ColorAccent>` with `deserialize_with = "lenient_accent"`. Create, update, command-line import (all arrive as `ConnectionInput` from the window) and the saved library (read as `ConnectionConfig`) therefore pass the rule; a bad value never fails the host or the library (6.2).
- The stored JSON is unchanged for valid values; an invalid stored value disappears at the next save of that host.

### Window

#### Window policy

| Field | Detail |
|-------|--------|
| Intent | The window loads the bundle and talks to the backend, nothing else |
| Requirements | 3.1, 3.2, 3.3, 3.4 |

##### State Management

`app.security.csp` in `src-tauri/tauri.conf.json`, object form:

| Directive | Sources | Why |
|-----------|---------|-----|
| `default-src` | `'self'` | Bundle only |
| `script-src` | `'self'` | One module script; Tauri adds hashes |
| `style-src` | `'self' 'unsafe-inline'` | Bundled stylesheet; Tauri adds nonces |
| `img-src` | `'self' data:` | Icons; remote pointer shapes are `data:` PNGs |
| `font-src` | `'self'` | Bundled Geist |
| `connect-src` | `ipc: http://ipc.localhost` | Tauri commands and channels |
| `object-src`, `base-uri`, `form-action`, `frame-ancestors` | `'none'` | Not used |

`app.security.devCsp` equals the table plus `'unsafe-inline'` in `script-src` (the React refresh preamble) and `ws://localhost:5173 http://localhost:5173` in `connect-src` (the Vite server).

**Implementation Notes**
- Validation: run the built app on Windows, macOS and Linux through connect, session, settings, import, folder share review and update check with the webview console open; no violation may appear (3.3). The check is recorded in the spec's validation notes.
- Risks: if a dependency adds a style element at run time, the nonce makes `'unsafe-inline'` void and the element is blocked. Then `dangerousDisableAssetCspModification: ["style-src"]` is set and noted; scripts stay hash-only.

#### Password command removal

- Remove `get_connection_password` from `commands/connection.rs`, its line in `lib.rs`, and `getConnectionPassword` from `src/lib/tauri.ts`. `has_saved_password` stays. A Rust test over the registered command names is not available in Tauri; a repository test in `src/lib/__tests__/tauri.test.ts` asserts that no export of `tauri.ts` invokes a command whose name contains `password` other than `has_saved_password`.

#### UI components

- **IdentityRefusalPanel** (`session/`): shown by `SessionCanvas` in the error state when `identityRefusal` is set. Shows the address, what happened in one sentence per cause, the observed fingerprint, and for `changed` the confirmed one. Actions: "Review server identity" opens the existing `ServerIdentityDialog` with the host's id and name; after a confirmation the primary action becomes "Connect again", which calls the existing connect action for the host. For `storeUnreadable` only the message and "Connect again" are shown. Props: `{ refusal: IdentityRefusal; connectionId: string; connectionName: string; onConnectAgain: () => void }`.
- **Legacy badge** (`DocumentTabs`): for a session with `security.mode === 'legacy'`, an icon on its tab with the accessible name "Legacy security: weak encryption". Tabs are never hidden, so the marker is persistent (2.10).
- **SecurityStatus** (`layout/`, mounted in `StatusBar` beside `KeyboardStatus`): for the active legacy session, "Legacy security, weak encryption. Host identity confirmed." or "... Host identity not confirmed: no password was sent. Review the host's identity to sign in automatically." (2.11). Renders nothing for TLS sessions.
- **color-accent.ts**: `isAccent(value: unknown): value is string` with the same pattern as `ColorAccent::parse`; `accentOrDefault(value: string | null | undefined): string`; `DEFAULT_ACCENT`. Used by `DashboardCard`, `ConnectionForm` (initial state), `QuickConnect` (both uses; the `'22'` suffix is applied only to a 7-character value) and `host-command.ts` (write and read).

## Data Models

### Logical Data Model

- **Saved identity** (`server-pins.json`): key `host:port` → `revision`, `spkiSha256` (32 bytes; the TLS SPKI hash or the legacy key id), `kind` (optional). One record per address. Invariant: a record is accepted only by a connection of its kind.
- **Host** (`library` files): `colorAccent` is `null` or a hex colour. No other field changes.
- **Session info** (IPC, not stored): `security`, `identityRefusal`, both optional, camelCase.

### Data Contracts & Integration

```typescript
export type KeyKind = 'tls-spki' | 'legacy-rsa';

export type IdentityRefusal =
  | { cause: 'unconfirmed'; endpoint: string; kind: KeyKind; observedFingerprint: string }
  | { cause: 'changed'; endpoint: string; kind: KeyKind; observedFingerprint: string | null; confirmedFingerprint: string | null }
  | { cause: 'storeUnreadable'; endpoint: string };

export type SessionSecurity =
  | { mode: 'tls' }
  | { mode: 'legacy'; identity: 'confirmed' | 'unconfirmed' };

// SessionInfo gains: security?: SessionSecurity | null; identityRefusal?: IdentityRefusal | null;
// ServerIdentityReview gains: kind: KeyKind; keyBits: number | null;
```

## Error Handling

### Error Strategy

Fail closed, say what was seen, offer the next step. Every refusal is decided before the thing it protects is released, and none is retried automatically.

### Error Categories and Responses

| Situation | Decided in | Result | User sees |
|-----------|-----------|--------|-----------|
| TLS identity not accepted | `into_verified` | `IdentityRefused`, terminal | Refusal panel with review |
| Saved identities unreadable | client, before dialing | `IdentityRefused(StoreUnreadable)`, terminal | Message, "Connect again" |
| Legacy key differs from the confirmed one | `Transcoder::begin` | `IdentityRefused(Changed)`, terminal | Refusal panel with review |
| Saved identity of the other kind | client, before dialing | `IdentityRefused(Changed)`, terminal | Refusal panel with review |
| Legacy server selects another strength | `Transcoder::begin` | `Failed(text naming the strength)` | Error text |
| Desktop outside the bound | `DesktopSize::announced` | `DesktopRefused`, terminal | Error text naming the size |
| Share path leaves the folder | `lexically_inside` | `ACCESS_DENIED` reply | Nothing; the share goes on |
| Unknown drive device | worker admission | `INVALID_DEVICE_REQUEST` reply | Nothing; one log line |
| Accent not a hex colour | `lenient_accent`, `accentOrDefault` | No accent | Default accent |

### Monitoring

- `log::warn!` once per refused identity with address and fingerprints; once per session for unknown devices; `log::info!` for the legacy outcome ("128-bit RC4, server key N bits, identity confirmed / not confirmed"). No log line contains a password; the existing legacy log text "(not authenticated)" is replaced by the outcome.

## Testing Strategy

Gates as in steering: `cargo nextest run`, `cargo test --doc`, `cargo clippy -- -D warnings`, `cargo fmt --check`, `npx vitest run`, `npx tsc --noEmit`. Delta work is test-first.

### Unit Tests

- `peer_identity`: `into_verified` with no pin and a self-signed certificate → `Unconfirmed` with the observed fingerprint (1.2, 1.5); with a CA-valid certificate for the name → accepted; for another name → `Unconfirmed`; with the matching pin → accepted without consulting roots; with a pin and a CA-valid other key → `Changed` (1.3); with `SavedIdentity::Legacy` → `Changed` (2.6).
- `pins`: a file without `kind` reads as TLS; a `legacy-rsa` record round-trips; an unknown kind gives `SavedIdentity::Unknown` and the rest of the file still reads; an unreadable or invalid file is an error from `saved` (1.6); `lookup` returns `None` for a legacy record.
- `legacy_security`: the offer bytes are `02 00 00 00` (2.2); server answers 40, 56, FIPS and an unknown value each fail with the strength in the text and write nothing further (2.3); `Pinned` equal → Security Exchange follows; `Pinned` different → no byte after the Connect Response and the report says `Different` (2.9); `Discover` → report set, no byte written; `LegacyKeyId` is stable for the proprietary and the X.509 form of one key.
- `desktop_bounds`: 8192 x 8192 accepted; 8193 on either axis, 65535 x 65535 and a zero axis refused with the announced numbers; `requested(u32::MAX, u32::MAX)` saturates; `rgba_len` of the maximum equals 268 435 456 (5.1, 5.2, 5.5).
- `store/connections`: `ColorAccent::parse` accepts the three forms in both cases and refuses `red`, `#12`, `#12345`, `#gggggg`, `url(https://example.test/x)`, `#fff; background: url(x)`, a value with a trailing space; a host JSON with a bad accent loads with `None` and its other fields intact (6.1, 6.2).

### Integration Tests

- Session path, TLS (scripted endpoint in `client.rs` tests): self-signed certificate, no pin → outcome `IdentityRefused(Unconfirmed)` and the endpoint received no byte after the TLS handshake (1.1, 1.4); same endpoint with its key confirmed → proceeds to `connect_finalize`; a share grant present and the identity refused → no drive channel was built (1.4).
- Session actor (stand-in `AttemptFn`): the `IdentitySource` is called once per attempt, also for each reconnect attempt (1.7); `IdentityRefused` on the first attempt and inside the reconnect loop ends the session with `identityRefusal` set and no further attempt (1.8); an unreadable store reaches the outcome as `StoreUnreadable` (1.6); a reactivation to 9000 x 100 ends with `DesktopRefused` and no reconnect (5.1, 5.3).
- Legacy connect (`legacy_security_probe` scripted server): no saved identity → the Client Info PDU carries an empty password and no autologon flag, outcome `Unconfirmed` (2.8); confirmed key → password present, `Confirmed` (2.7); saved TLS identity on a Legacy host → refused before a socket is opened (2.6); shares stay unattached in every case (2.12).
- Review: `observe` on a Legacy host returns `legacy-rsa` with the key bits and the scripted server saw no Security Exchange (2.4); confirm then connect accepts; a second server key → `Changed` (2.5, 2.9).
- Folder share (recording inner backend, all platforms): create, directory query and rename target with `..\x`, `a\..\..\x`, `.\x`, `\\server\share\x`, `C:\x`, `/etc/passwd` and their forward-slash spellings each get `ACCESS_DENIED` and the inner backend sees nothing (4.2, 4.4, 4.5); `%2e%2e\x` is an ordinary name and stays inside. Unix (`unix_tests.rs`) and Windows (`tests.rs`) characterization of the real backend: a symlink or junction inside the root that points outside, also one swapped in after the drive was attached, is refused for open, list and rename, with the same status whether or not the target exists (4.1, 4.3). Windows: `link_count` through a junction below the root is an error (4.3).
- Share worker: 10 000 requests for an unknown device each get `INVALID_DEVICE_REQUEST`, `stats().requests` stays zero, a following valid request is served, and one log line was written (5.6, 5.7).
- Credential probe: its existing suite passes on `into_verified` (regression).

### E2E/UI Tests

- vitest, `IdentityRefusalPanel`: each cause renders its text and fingerprints; "Review server identity" opens the dialog; after `onClose` following a confirmation the primary action is "Connect again" and calls `onConnectAgain` (1.5, 1.9, 1.10).
- vitest, `SecurityStatus` and `DocumentTabs`: a legacy session shows the badge and the text for `confirmed` and `unconfirmed`; a TLS session shows neither (2.10, 2.11).
- vitest, `color-accent` and `host-command`: the same accepted and refused values as the Rust test; a bad stored accent renders the default; a command line is written without `color-accent` for a bad value and read without it (6.3, 6.4).
- vitest, `tauri.test.ts`: no wrapper invokes a password-returning command (3.5).
- Built app, by hand on the three systems: the policy check of "Window policy" (3.1–3.4); first connect to a lab host with a self-signed certificate is refused, reviewed and connected again from the session view (1.9, 1.10); the lab legacy host connects without password before the review and with it after (2.7, 2.8).

## Security Considerations

- **Threat model**: a machine in the network path, a hostile or compromised RDP host, hostile imported host data, and injected content in the window. Not in scope: a local attacker with the user's rights.
- **What the identity check gives**: with NLA an impostor already could not obtain the password itself, only material to attack it offline; without NLA and in Legacy mode it obtained the password directly. After this change neither receives anything unless it holds the confirmed key or a certificate valid for the address.
- **Residual risk accepted for Legacy**: RC4 and the MD5/SHA-1 signature remain (the two medium findings are the protocol, not removable without removing the mode); an unconfirmed legacy session can be read and altered by a machine in the path, including what the user types on the host's sign-in screen. The mode is per host, never automatic, 128-bit only, sends no stored password without a confirmed key, shares no folder, and is marked for as long as it runs.
- **Review is the trust anchor**: the fingerprint shown must be compared with one obtained another way. The dialog's existing wording says so; a confirmation without comparison protects only against later changes.
- **Key logging**: `SSLKEYLOGFILE` handling in `handshake` is unchanged and outside the scan's findings.

## Migration Strategy

No data migration. Behavioural migration for users: release notes state that hosts with self-signed certificates ask for one identity review, and that Legacy hosts sign in on the host's screen until their key is confirmed. Rollback is the previous build; it reads the pin file unchanged and ignores `kind`.

## Supporting References

- `research.md` in this folder: code evidence per finding, rejected alternatives, risks.
- `.kiro/specs/rdp-folder-sharing/design.md`: grants, share review, `attach`.
