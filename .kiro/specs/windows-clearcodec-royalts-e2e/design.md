# Design Document — windows-clearcodec-royalts-e2e

## Overview

**Purpose**: This feature turns Drift from a macOS/Linux RDP client into a tri-platform (Windows/macOS/Linux) product with a Royal TS-style multi-library connection tree, a non-AVC bitmap graphics pipeline (no H.264 anywhere), an E2E test harness, and TDD discipline.

**Users**: The sole maintainer plus end users on Windows 10/11 x64, macOS (aarch64/x86_64), and Linux (x86_64) who manage many saved RDP connections.

**Impact**: Upgrades the IronRDP stack (0.14 → component-crate release train of late 2026) to gain client-side EGFX; reworks the GUI shell (tree sidebar, dashboards, document tabs); extends persistence with libraries/folders (v2 schema + migration); removes the openh264 transport; adds tri-OS CI including E2E.

### Goals
- Windows as a first-class target: build, installer, Credential Manager, platform identity, CI (8.1–8.6).
- ClearCodec over the EGFX pipeline; AVC/H.264 neither advertised nor decoded nor transcoded (9.1–9.8).
- Royal TS-style sidebar: libraries as top-level tree nodes, folders, live status, dashboards, DnD, migration (10.1–10.19).
- Persistent session document tabs with correct identity semantics (11.1–11.9).
- E2E harness driving the real app on all three OSes, with a mock session mode (12.1–12.10).
- TDD enforced for all delta work (13.1–13.4).
- Preserve realized baseline Req 1–7 except where superseded.

### Non-Goals
- Promoting the dormant wgpu surface to the visible display path (IPC canvas remains visible).
- Credential documents, "Connect as", open/close document semantics, per-library files (see Revalidation Triggers).
- SSH transport, audio, file transfer, multi-monitor, session recording, LAN discovery. Image clipboard was promoted into scope by the user-directed requirements 14.18-14.19 amendment on 2026-11-17.
- Automated live-server interop testing (manual smoke checklist only).

## Boundary Commitments

### This Spec Owns
- Codec policy: capability negotiation set, EGFX integration, H.264 removal end-to-end.
- IronRDP dependency strategy (component crates + version alignment) and MSRV bump.
- Library/folder/connection tree data model, v1→v2 migration, tree/dashboard/tab UI, and their IPC surface.
- Windows build/CI/bundle configuration and platform-aware shortcut labels.
- E2E harness (driver stack, mock session mode, frame-kind spy) and test-tier commands.

### Out of Boundary
- Frame transport packet format for kinds 1/2 (unchanged contract; only kind 3 is removed).
- Keyring entry scheme (account = connection id, stable across libraries).
- GPU renderer internals (SharedFrame/GpuRenderer kept as-is except encoder deletion).
- Roadmap features listed in Non-Goals.

### Allowed Dependencies
- Existing tempfile may be promoted from dev-dependency for verified same-directory replacement; Tokio test-util is dev-only. No other general-purpose Rust crate is added by default.
- Tooling only: pinned cargo-nextest (retain doctests), Dagger TypeScript SDK/engine and the Dagger Actions bridge; native platform jobs remain mandatory.
- IronRDP component crates aligned with `ironrdp-egfx` 0.5.0 — **proposed pin: the exact component set and generation (pdu/graphics ≥ 0.9 expected, not asserted) is resolved and recorded by the task 4.1 compile-probe spike before any group-9 work starts**: `ironrdp-pdu`, `ironrdp-core`, `ironrdp-connector`, `ironrdp-session`, `ironrdp-graphics`, `ironrdp-dvc`, `ironrdp-input`, `ironrdp-cliprdr`, `ironrdp-displaycontrol`, `ironrdp-egfx` (default features only — **openh264 feature must stay off**), `ironrdp-tokio`, `ironrdp-tls`.
- Existing frontend stack (React 19, Zustand, shadcn/Radix, framer-motion) + new: `dnd-kit/core`, WebdriverIO 9 + WebdriverIO Tauri service (macOS) / msedgedriver (Windows) / WebKitGTK driver (Linux) (devDependencies only; direct tauri-driver does not drive WKWebView on macOS).
- `keyring` with `windows-native` feature added; `openh264` removed.

### Revalidation Triggers
- ironrdp-egfx major/minor bump (caps API, `GraphicsPipelineHandler` shape, drain semantics).
- Per-library file storage (B′) introduction → library store + migration rework.
- Facade `ironrdp` gaining an `egfx` feature → consider collapsing direct deps back onto the facade.
- Frame packet kinds 1/2 contract change → frontend/backend contract tests re-run.
- MSRV/toolchain changes in CI runners.

## CI ownership and reuse decisions

- Dagger module in .dagger/ with dagger.json and a pinned TypeScript SDK/engine owns portable frontend checks and Linux Rust checks, bundles and E2E. src-tauri/.config/nextest.toml (relocated from the repo root by task 5.1 so the Cargo workspace root auto-discovers it) defines developer/CI profiles and resource groups, with an explicit os-keyring override in default/dev/ci profiles; scripts/Invoke-CI.ps1 provides native tier entry points.
- GitHub Actions remains the trigger/artifact layer. Linux jobs call Dagger; native Windows MSVC/WebView2 and macOS bundles/UI jobs run the same tier commands through platform-appropriate tools. Windows host commands use pwsh, never WSL/Git Bash. A container engine is permitted only through native clients. Dagger Linux containers are not Windows/macOS build environments.
- First prove engine connectivity and one built-app launch per OS on the old protocol stack. Move existing checks one-for-one and verify gate/artifact parity before removing duplicate Linux workflow logic. Cache keys separate OS/architecture/toolchain/features; container caches are engine-managed, exports use scoped host outputs. No Dagger Cloud token or hosted service is required. Engine matrix: on the Windows dev host the native container client that is installed (podman where it is there, else docker; Docker Desktop is the maintainer's engine there, amended 9 December 2026); Docker engine on GitHub-hosted Linux runners. Cold-build cost on ephemeral runners is accepted for MVP (no host cache import/export); the task 2.7 parity gate records wall-time and cache-hit observations without blocking on them.
- Reuse existing Tokio, serde, uuid, thiserror, keyring, image and std collections. Add test-util to dev Tokio features for deterministic time. Prefer existing tempfile (runtime promotion if validated) for same-directory staging/replacement; test atomic replacement/failure semantics on all OSes. atomic-write-file is an alternative only after an evidenced design decision, not a second default dependency.
- Pin cargo-nextest as tooling, retaining cargo test --doc for doctests, with fail-on-zero, no hidden retries, leak/timeouts and JUnit. Use test resource groups only for truly shared native resources; benchmark Windows overhead. Do not introduce a Rust Dagger SDK or test/mocking/benchmark frameworks without a demonstrated missing capability.
- Crate alignment, Windows cold launch and macOS driver proof are capped spikes. No custom EGFX codec or maintained IronRDP fork is authorized; return to design if upstream contracts cannot meet requirements.

## Architecture

### Existing Architecture Analysis
- Actor-per-session (`SessionActor`) with mpsc commands and a `SessionManager` registry is preserved; only its IronRDP API surface changes (0.14 → new train: `ActiveStageBuilder`, typed DVC accessors).
- Dual frame path (SharedFrame → GPU behind webview; IPC packets → visible canvas) is preserved; the IPC frame source becomes "fast-path bitmap OR EGFX compositor drain", and the H.264 re-encode branch is deleted.
- `ConnectionStore` flat-array persistence is replaced by a library-aware v2 store; `CredentialStore` untouched.

### Architecture Pattern & Boundary Map

```mermaid
graph TB
    subgraph Webview
        Tree[ConnectionTree UI]
        Dash[DashboardView]
        Tabs[DocumentTabs]
        Canvas[SessionCanvas]
        Stores[Zustand stores]
        Tree --> Stores
        Dash --> Stores
        Tabs --> Stores
        Canvas --> Stores
    end
    subgraph RustBackend
        Cmds[commands layer]
        LibStore[LibraryStore v2]
        ConnStore[ConnectionStore v2]
        Actor[SessionActor]
        Egfx[EGFX handler]
        Policy[CodecPolicy]
        FastPath[FastPath bitmap route]
        Shared[SharedFrame]
        Transport[FrameTransport packets]
    end
    Stores -->|invoke| Cmds
    Cmds --> LibStore
    Cmds --> ConnStore
    Cmds --> Actor
    Actor --> Policy
    Actor --> Egfx
    Actor --> FastPath
    Egfx --> Shared
    FastPath --> Shared
    Egfx --> Transport
    FastPath --> Transport
    Transport -->|Channel frames| Canvas
    Shared -->|dormant| Canvas
```

**Key decisions**: codec selection is centralized in `CodecPolicy` (single source of truth for 9.1/9.3); EGFX integration is a new module beside the existing fast-path route so the fallback is structural, not bolted on; UI state for tree/tabs lives in new Zustand slices, reusing the sessionStore for live status.

### Technology Stack

| Layer | Choice / Version | Role in Feature | Notes |
|-------|------------------|-----------------|-------|
| RDP protocol | IronRDP component crates, aligned with ironrdp-egfx 0.5.0 (proposed pin — resolved and recorded by task 4.1 spike) | Connector, session, DVC, EGFX decode | Facade 0.17 has no egfx feature → direct deps; pin conditional on the spike's recorded lockfile |
| Graphics codec | ClearCodec + Planar + Uncompressed + RFX Progressive | 9.1–9.3 | AVC disabled; no H.264 decoder provided |
| Removed | openh264 | — | 9.5 |
| Credentials | keyring 3 + windows-native | 8.2 | Credential Manager |
| Frontend | React 19 + Zustand + Radix + dnd-kit | Tree UI, DnD | Native HTML5 DnD fallback if peer conflicts |
| E2E | WebdriverIO 9 + Tauri service (macOS) / msedgedriver (Windows) / WebKitGTK driver (Linux) | 12.x | Direct tauri-driver does not drive WKWebView on macOS; decision 2026-11-14 (user): debug-gated tauri-plugin-wdio-webdriver as the E2E-only app dependency, never in release builds |
| CI | GH Actions: windows-latest added | 8.4, 12.5 | MSVC target, NSIS artifact |
| Rust toolchain | rust-version 1.94 | IronRDP edition-2024 deps | Bump from 1.77.2; floor raised from the planned 1.89 by the 4.1 resolution (facade removed, egfx 0.5.0 train) — see research.md §4.1 |

## File Structure Plan

### Directory Structure
```
src-tauri/src/
├── rdp/
│   ├── codec_policy.rs      # NEW: caps builder — ClearCodec/Planar/Uncompressed/RFX-P; AVC off; fast-path fallback config
│   ├── egfx.rs              # NEW: GraphicsPipelineClient wiring + handler draining to SharedFrame/Transport
│   ├── session.rs           # MOD: new IronRDP APIs; dual frame source; delete h264 path; mock flag
│   ├── client.rs            # MOD: GFX early-caps + WANT_32_BPP; WINDOWS platform cfg; version-aligned connector
│   └── frame_transport.rs   # MOD: remove PACKET_KIND_H264; add frame-kind counter for tests
├── renderer/
│   ├── mod.rs               # MOD: remove h264_encoder module
│   └── h264_encoder.rs      # DELETE
├── store/
│   ├── library.rs           # NEW: Library/Folder entities, tree queries (descendants, acyclicity), v1→v2 migration
│   ├── connections.rs       # MOD: v2 schema (libraryId/folderId), library-scoped CRUD
│   └── settings.rs          # MOD: authoritative defaults (fix TS/Rust mismatch 5.2)
├── commands/
│   ├── library.rs           # NEW: library/folder CRUD, move_node, list_tree
│   ├── connection.rs        # MOD: library-scoped create; mock flag passthrough
│   └── session.rs           # MOD: connect accepts mock; unchanged surface otherwise
└── lib.rs                   # MOD: register new commands
src/
├── stores/
│   ├── libraryStore.ts      # NEW: tree state, selection, expansion, optimistic DnD
│   └── connectionStore.ts   # MOD: node-aware CRUD
├── components/
│   ├── layout/
│   │   ├── Sidebar.tsx      # MOD: hosts ConnectionTree; keeps collapse rail
│   │   └── ConnectionTree.tsx # NEW: tree, status overlays, filter, context menus, DnD
│   ├── dashboard/
│   │   ├── DashboardView.tsx # NEW: library/folder dashboard, double-click connect
│   │   ├── StartView.tsx     # NEW: no-selection start page
│   │   └── DashboardCard.tsx # NEW: status-first card (adapts ConnectionCard)
│   ├── session/
│   │   ├── DocumentTabs.tsx  # NEW: App-level tab bar, sessionId-keyed
│   │   ├── SessionView.tsx   # MOD: route param = sessionId; lookup connectionId via store
│   │   └── SessionCanvas.tsx # MOD: bitmap-only frames
│   └── connections/          # ConnectionGrid/Card retired; ConnectionForm + QuickConnect retained (MOD)
├── lib/
│   ├── tauri.ts             # MOD: library/tree wrappers
│   ├── frame-protocol.ts    # MOD: kinds 1/2 only
│   └── h264-decoder.ts      # DELETE
├── hooks/usePlatformLabel.ts # NEW: Cmd/Ctrl label helper (8.5)
├── hooks/useConnectAction.ts # NEW: shared connect-and-open-tab action for tree and dashboard (10.6)
├── App.tsx                  # MOD: routes /library/:id /folder/:id /session/:sessionId, tab bar
└── types.ts                 # MOD: Library, Folder, NodeIds; mock flag
e2e/
├── wdio.conf.ts             # WebdriverIO bootstrap; Tauri service (macOS), msedgedriver (Windows), WebKitGTK driver (Linux)
├── specs/                   # launch, library-crud, tree-dnd, dashboard, mock-session, settings, migration
└── fixtures/connections.v1.json
.dagger/                     # NEW: Dagger module (dagger.json + TypeScript pipelines: frontend, rust-checks, linux-build, linux-e2e)
src-tauri/.config/nextest.toml # NEW (relocated from .config/ by 5.1): pinned nextest tier configuration, workspace-root auto-discovery
scripts/Invoke-CI.ps1        # NEW: native pwsh entry point for shared tier commands (also invoked by CI)
scripts/Invoke-CI.Tests.ps1  # NEW: Pester contract tests for the tier entry points (CT## cases)
.github/workflows/ci.yml     # MOD: windows jobs, NSIS artifact, E2E matrix; triggers Dagger via a version-pinned dagger-for-github bridge action and collects artifacts
package.json                 # MOD: test:unit / test:e2e scripts
```

## System Flows

### Frame pipeline (EGFX primary, fast-path fallback)

```mermaid
graph LR
    Server[RDP server] --> Drdynvc[DrdynvcClient]
    Drdynvc --> Gfx[GraphicsPipelineClient]
    Gfx -->|ClearCodec or Planar or Uncompressed or Progressive| Decode[decode to RGBA]
    Decode --> Drain[drain_output per EndFrame]
    Drain --> Handler[Drift EGFX handler]
    Server -->|no EGFX caps| FastPath[FastPath bitmap updates]
    FastPath --> Rects[dirty rects RGBA]
    Handler --> Shared[SharedFrame]
    Rects --> Shared
    Handler --> Packets[kind 1 or 2 IPC packets]
    Rects --> Packets
    Packets --> Canvas[SessionCanvas]
```

- No H.264 decoder is supplied. Unsupported codec IDs, including AVC, terminate the session with an actionable error; do not silently skip them or enter an automatic retry loop.
- Codec routing: ClearCodec, Planar, Uncompressed and RFX Progressive are allowed on EGFX; the server may select any of them per update. Absence of EGFX selects fast-path bitmap. Lack of ClearCodec alone does not imply lack of EGFX. No transparent mid-session renegotiation is promised. Log channel/actual codec observations separately; EGFX activity alone is not ClearCodec evidence (9.1–9.3, 9.6–9.7).

### Session tab lifecycle

```mermaid
stateDiagram-v2
    [*] --> Connecting
    Connecting --> Connected
    Connecting --> Error
    Connected --> Reconnecting
    Reconnecting --> Connected
    Reconnecting --> Error
    Error --> [*]
    Connected --> Disconnecting
    Disconnecting --> [*]
```

- Tab identity = sessionId; reconnect preserves id (11.4). Tab close → `SessionCommand::Disconnect` → tab removed (11.3).

### Data migration

```mermaid
graph TB
    Load[load connections.json] --> Detect{version 2 object or v1 array}
    Detect -->|v1 array| Wrap[wrap into default library root]
    Wrap --> Backup[write connections.json.v1.bak]
    Backup --> Validate[assert count and id parity]
    Validate --> SaveV2[atomic write v2]
    Detect -->|v2| Use[use as is]
    SaveV2 --> Use
```

## Requirements Traceability

| Req | Summary | Components | Interfaces | Flows |
|-----|---------|------------|------------|-------|
| 1 | Connection CRUD baseline | ConnectionStore v2, commands/connection.rs | IPC CRUD | — |
| 2 | Session lifecycle baseline | SessionActor (migrated APIs) | SessionCommand, SessionInfo | Tab lifecycle |
| 3 | Input forwarding baseline | session.rs, input-mapper | unchanged IPC | — |
| 4 | Rendering (bitmap-only) | EGFX handler, FastPath, Transport, SessionCanvas | frame packets kinds 1/2 | Frame pipeline |
| 5 | Shell/settings | SettingsStore defaults fix, usePlatformLabel | get/update_settings | — |
| 6 | Persistence/security baseline | ConnectionStore v2, CredentialStore | keyring contract | Migration |
| 7 | CI baseline + tri-OS | ci.yml | — | — |
| 8 | Windows platform | client.rs cfg, Cargo keyring feature, ci.yml, bundle config, usePlatformLabel | — | — |
| 9 | ClearCodec policy | CodecPolicy, egfx.rs, frame_transport, deletions | caps set, packet kinds | Frame pipeline |
| 10 | Tree sidebar + libraries | library.rs, commands/library.rs, libraryStore, ConnectionTree, DashboardView | tree IPC, move_node | Migration |
| 11 | Document tabs | DocumentTabs, SessionView, App routes | session routes | Tab lifecycle |
| 12 | E2E harness | e2e/, mock mode in session.rs, frame-kind spy, ci.yml | wdio config, DRIFT_TEST_FRAME_SPY | — |
| 13 | TDD process | test tiers, package.json scripts, task ordering | single-command tiers | — |
| 14 | Font smoothing and text quality | Connection config/import, client flags, SessionCanvas | fontSmoothing, display mode | DPI and screenshot matrix |

## Components and Interfaces

| Component | Domain/Layer | Intent | Req | Key Dependencies | Contracts |
|-----------|--------------|--------|-----|------------------|-----------|
| CodecPolicy | Rust/rdp | Single source of codec capability truth | 9.1, 9.3 | ironrdp-pdu (P1) | Service |
| EGFX Session Handler | Rust/rdp | Drain compositor output into frame paths | 9.2, 4.1 | GraphicsPipelineClient (P0), SharedFrame (P0), Transport (P0) | Service, Event |
| LibraryStore v2 | Rust/store | Library/folder/connection persistence + migration | 10.1, 10.2, 10.8, 10.10 | serde/fs (P1) | Service |
| Library Commands | Rust/IPC | Tree CRUD + move IPC surface | 10.2, 10.4, 10.5, 10.8 | LibraryStore (P0) | API |
| ConnectionTree | UI | Royal TS tree: nodes, status, DnD, filter, context | 10.1–10.4, 10.6, 10.8, 10.9 | libraryStore (P0), dnd-kit (P1), sessionStore (P0) | State |
| DashboardView | UI | Node dashboard with double-click connect | 10.5, 10.6, 11.5 | libraryStore, sessionStore | — |
| DocumentTabs | UI | Persistent sessionId-keyed tab bar | 11.1–11.9 | sessionStore, router | State |
| Mock Session Mode | Rust/rdp | Synthetic frames without server | 12.2, 12.4 | SessionActor | Service |
| E2E Harness | Test | Tri-OS app-level tests | 12.1–12.10 | WebdriverIO + Tauri service / msedgedriver / WebKitGTK driver (P0) | Batch |

### Rust / rdp

#### CodecPolicy
| Field | Detail |
|-------|--------|
| Intent | Build the advertised capability set: EGFX caps with ClearCodec, Planar, Uncompressed, RFX Progressive; AVC disabled; fast-path bitmap config as fallback |
| Requirements | 9.1, 9.3 |

**Contracts**: Service ✔
```rust
pub struct CodecPolicy;
impl CodecPolicy {
    /// Caps advertised in RDPGFX_CAPS_ADVANCE: ClearCodec, Planar, Uncompressed, RFX-Progressive. AVC excluded.
    pub fn egfx_caps() -> CapsAdvertise;      // exact upstream type resolved in alignment spike
    /// Early capability flags: SUPPORT_DYN_VC_GFX_PROTOCOL | WANT_32_BPP_SESSION.
    pub fn early_capability_flags() -> EarlyCapabilityFlags;
    /// Standard bitmap capability set used when EGFX is not negotiated.
    pub fn fastpath_bitmap() -> BitmapCapabilitySet;
}
```
- Unit tests assert the advertised codec set contains ClearCodec and no AVC variant, and flags include GFX + 32bpp (9.1).

#### EGFX Session Handler (`rdp/egfx.rs`)
| Field | Detail |
|-------|--------|
| Intent | Register `GraphicsPipelineClient` on the DVC channel with no H.264 decoder; drain decoded bitmaps into SharedFrame + IPC packets |
| Requirements | 9.2, 9.4, 4.1 |

**Responsibilities & Constraints**
- Owns per-session handler state; one instance per SessionActor.
- Must never construct or reference an H.264 decoder (9.1/9.5 invariant).
- Sends FrameAcknowledge per compositor contract; respects flow-control queue depth.

**Dependencies**: GraphicsPipelineClient (P0) — decode + compositor; SharedFrame (P0) — GPU path feed; FrameTransport (P0) — IPC packets; CodecPolicy (P0).

**Contracts**: Service ✔ / Event ✔ — signatures below are **illustrative-TBD**: exact upstream types are resolved and proven by the task 4.1 spike, and any mismatch returns to design rather than a local fork.
```rust
pub struct DriftGfxHandler { /* session id, SharedFrame, channel sender */ }
impl GraphicsPipelineHandler for DriftGfxHandler {
    fn on_bitmap_updated(&mut self, update: &BitmapUpdate); // → SharedFrame.update_rect + kind-2 packet
}
pub fn attach(active_stage: &mut ActiveStage, handler: DriftGfxHandler); // via DrdynvcClient::with_dynamic_channel
```
- Drain after process/EndFrame into the authoritative composited framebuffer. Merge all dirty regions into one bounding rectangle, copying unchanged pixels inside that rectangle from the framebuffer; emit kind 2, or kind 1 for initial frame, resize, or full-surface invalidation. Existing packet layouts remain unchanged.
- Use one in-flight packet and one pending dirty-region accumulator per session. Canvas acknowledges consumption through an internal IPC command scoped to session ID and generation; transport bytes stay unchanged. While awaiting acknowledgement, merge new dirty regions rather than queuing encoded packets. On acknowledgement, snapshot the latest framebuffer for the accumulated region. Ignore stale-generation acknowledgements after resize/reconnect; send a full frame for the new generation.
- A slow consumer may skip intermediate presentation, never discard accumulated damage. No acknowledgement within five seconds enters a visible display-stalled state and stops further sends; renderer recovery requests a full refresh. Tests delay/drop acknowledgements, overlap disjoint updates, resize/reconnect in flight and verify eventual full-image equality. RDP frame acknowledgement follows upstream decode/compositor semantics independently of UI consumption (9.8).

#### SessionActor changes (`session.rs`)
- Migrate to `ActiveStageBuilder` / typed DVC accessors (upstream #1435/#1377 shapes; verified in spike).
- Delete `try_send_h264_frame`, `h264_encoder` field, `send_mock_frame`'s H.264 branch; mock loop emits kinds 1/2 only.
- A dedicated test-support build feature enables mock sessions, loss/cancellation controls and spy events. Production rejects mock=true at the command boundary, ignores persisted mock fields for execution, and does not register test commands/events (12.2, 12.10).
- Debug frame-kind counter for E2E codec assertion (12.4): counts are exposed via a Tauri event **only in test-support builds**; `DRIFT_TEST_FRAME_SPY=1` activates the spy within those builds and has no effect in production builds (12.10).

### Rust / store & IPC

#### LibraryStore v2 (`store/library.rs`)
| Field | Detail |
|-------|--------|
| Intent | Own libraries, folders, tree integrity, and v1→v2 migration; queried by commands and dashboard listing |
| Requirements | 10.1, 10.2, 10.5, 10.8, 10.10 |

**Responsibilities & Constraints**
- Invariants: folder parent chains acyclic and within one library; connection `libraryId` matches its folder's ancestry; ids UUID v4 unique per entity kind.
- `delete_library` cascades folders+connections and returns affected connection ids for keyring cleanup; `move_node` allows atomic cross-library subtree moves, updating descendant library IDs while preserving IDs and credential accounts; it rejects cycles, missing targets and library nodes as move sources.
- Migration writes `.v1.bak` before first v2 save; on any load/migration failure preserve original and backup and enter write-blocked recovery until valid data is restored and reloaded.

**Contracts**: Service ✔
```rust
pub struct Library { pub id: String, pub name: String, pub created_at: DateTimeUtc, pub updated_at: DateTimeUtc }
pub struct Folder { pub id: String, pub library_id: String, pub parent_id: Option<String>, pub name: String, ... }
pub struct ConnectionConfigV2 { /* existing fields */ pub library_id: String, pub folder_id: Option<String>, pub mock: bool }
impl LibraryStore {
    pub fn list_tree(&self) -> LibraryTree;                    // libraries + folders + connection summaries
    pub fn descendants(&self, node: NodeId) -> Result<Vec<ConnectionSummary>, LibraryStoreError>; // dashboard incl. nested (10.5); typed error — unknown node must not fake an empty dashboard and WriteBlocked is unrepresentable in a bare Vec (amended 2026-11-14 to match the implemented contract)
    pub fn move_node(&self, node: NodeId, target: NodeId) -> Result<(), LibraryStoreError>; // amended 2026-11-14 to match the implemented contract: &self + interior lock (shared with all store methods); LibraryStoreError because WriteBlocked/PersistFailed are unrepresentable in a bare LibraryError
    pub fn migrate_v1(legacy: Vec<ConnectionConfig>) -> LibraryDocument; // 10.10; free function, not a method (amended 2026-11-14 — ConnectionConfig is the serde-defaulted v1 legacy shape; no duplicate struct)
}
```

#### Storage transactions and recovery
Validate a proposed tree snapshot, update all moved descendants' library IDs, atomically persist on the same volume, then publish in-memory state. Serialize writes; retain the old snapshot and roll back optimistic UI on failure. Moves preserve connection IDs, credentials and active-session identity. Reject cycles/missing targets, not valid cross-library moves.

Migration verifies every legacy field and ID, adding only documented defaults. Keep credential accounts unchanged. Create the backup without overwriting an existing backup; backup failure blocks migration. Test malformed/unsupported data, existing backup, permission/disk/replace failures, interrupted commit, restart/retry, and attempted mutation in recovery. Failed load/migration cannot lead to a successful empty-store save. Transitional layout (recorded 2026-11-14): until 6.6 unifies them, the v2 store persists to `libraries.json` while the live `connections.json` remains v1-owned by ConnectionStore; 6.6 must merge the v1 connections into the (possibly already user-populated) v2 default library without data loss.

#### Library Commands (`commands/library.rs`)
**Contracts**: API ✔ — `create_library(name)`, `rename_library(id, name)`, `delete_library(id) -> CascadedIds`, `create_folder(library_id, parent_id, name)`, `rename_folder(id, name)`, `delete_folder(id) -> CascadedIds` (all descendant folders removed; all descendant connections move to library root, not deleted), `move_node(node, target)`, `list_tree() -> LibraryTree`, `get_library_status() -> LibraryStoreStatus` and `reload_library_store()` (recovery read model for 10.12, consumed by the 8.7 UI; added 2026-11-14). Errors as `Result<T, String>` matching existing command style.

#### Destructive actions and identity (10.16–10.19, 11.8–11.9)
Folder deletion removes the selected folder and all descendant folders; all descendant connections move to the same library root in one transaction. Connections, keyring entries and active sessions are unchanged. Return moved connection IDs separately from deleted IDs; no keyring cleanup for moved records.

Connection/library deletion first computes exact folder/connection/session counts and shows confirmation. Serialize against connect/move/delete for the affected IDs. Cancel reconnect and stop actors with a five-second timeout, then remove stopped tabs and atomically persist deletion. Stop failure aborts deletion; already-stopped sessions remain stopped and saved data remains. Persist failure also retains saved data and reports that sessions were stopped. Perform best-effort keyring cleanup only after successful persistence. Crash/restart tests verify valid saved state; orphan credentials after interrupted cleanup are reported for explicit retry, never mistaken for deleted connection records.

Connect is atomic per connection ID: focus its existing connecting/connected/reconnecting tab; for error/disconnected entries restart the same session/tab ID. Explicit tab close removes the entry, so a later Connect gets a new session ID. Reconnect preserves ID. Tree status is that single session's status, or disconnected if no session exists. Concurrent double-clicks and delete/connect races are covered by command tests.

Duplicate copies non-secret fields into the same folder with a fresh UUID and a deterministic available name (Name copy, then Name copy 2, etc.). Never copy/share keyring entries; prompt for credentials when needed.

### Frontend

#### ConnectionTree (`components/layout/ConnectionTree.tsx`)
| Field | Detail |
|-------|--------|
| Intent | Royal TS sidebar tree: libraries/folders/connections, status overlays, inline filter, context menus, DnD, double-click connect |
| Requirements | 10.1–10.4, 10.6, 10.8–10.9, 10.11 |

**Responsibilities & Constraints**
- Reads `libraryStore` (tree, selection, expansion persisted to localStorage); subscribes `sessionStore` for per-connection status badges (10.3).
- Single-click library/folder → dashboard; single-click connection selects it; double-click connection → connect + open tab (10.5/10.6 via shared `useConnectAction` hook).
- DnD via dnd-kit; optimistic `move_node` with rollback on error (10.8). Fallback: native HTML5 DnD if peer conflicts (P2 risk).
- Collapsed rail shows libraries as icons with status dots (10.11).

**Contracts**: State ✔ — `libraryStore`:
```typescript
interface LibraryStore {
  tree: LibraryTree; selectedNodeId: NodeId | null; expanded: Record<string, boolean>;
  filter: string; // matches name, host, tags across all libraries (10.9)
  selectNode(id: NodeId | null): void; toggleExpanded(id: string): void;
  moveNode(node: NodeId, target: NodeId): Promise<void>; // optimistic + rollback
}
type NodeId = { kind: 'library' | 'folder' | 'connection'; id: string };
```

#### DashboardView + DocumentTabs + StartView
- DashboardView lists `descendants(node)` as DashboardCards (status-first adaptation of ConnectionCard; drops latency-on-mount probing), double-click connect, "New Connection" scoped to selected folder/library (10.5/10.6).
- DocumentTabs renders one tab per `sessionStore.sessions` entry, always visible, active underline, close → `disconnect` (11.1–11.3); route `/session/:sessionId`; SessionView resolves `connectionId` through the session (fixes D1, 11.4).
- StartView at `/` when no node selected: quick connect + library shortcuts (11.5).

#### UX acceptance matrix
| Interaction | Contract | Evidence |
|---|---|---|
| Keyboard tree | Roving focus; arrows, Home/End, Enter, Shift+F10; exposed names/levels/selection/expansion | Component and keyboard E2E |
| Move | Keyboard Move dialog and DnD share transaction; failed move restores location/focus | Cross-library subtree and failed-write E2E |
| Filter | Matching nodes plus ancestors; temporary expansion never overwrites saved state | Nested/no-match/clear tests |
| Dashboard with tabs | Main panel changes; sessions/tabs remain alive | Two-session dashboard/return E2E |
| Close tab | Named close control; adjacent tab or dashboard/start view receives focus | Keyboard and session-isolation tests |
| Status/rail | Text status in addition to color; explicit collapse preserves state | Accessibility and restart tests |

Create ux-acceptance.md with annotated tree/dashboard, filtered-ancestor, rail and tab/focus states before UI work. This remains a scoped Royal TS-inspired workflow: credential documents, per-library files, document open/close semantics and docking are excluded.

#### Font smoothing and pixel mapping
Add fontSmoothing: boolean with default true to mirrored connection models, form, migration and .rdp parser. Missing fields default true; explicit false survives migration. Connector configuration sets/clears the upstream font-smoothing performance flag independently of CodecPolicy. Unit tests verify both states, import and restart. Help explains server policy; do not infer server acceptance or ClearType from the codec.

SessionCanvas provides native-pixel and fit modes. Native maps one remote pixel to one physical display pixel using devicePixelRatio, with scrolling where needed; fit preserves aspect ratio. Pointer mapping shares the content rectangle and scroll offsets. Recompute on DPI/resize without double CSS scaling. Test full/dirty text fixtures, pixel identity in native mode, and input coordinates in both modes. For each manual case use a fixed text page (font/version, size, colors and content recorded), fixed remote resolution and server scaling. Reconnect after toggling smoothing. Capture the server reference image, decoded RGBA fixture, canvas readback and OS screenshot after a stable frame. Native canvas readback must equal decoded RGBA exactly; compare OS screenshots at 100% pixel zoom for clipping, ghosting and stale rectangles. Do not require physical-screen screenshots to equal RGBA: OS composition, display scaling and subpixel layout can differ. Record client DPI, devicePixelRatio, viewport, zoom, server policy and observed codec. Fit-mode assessment uses identical scale/crop and annotated text regions. Record overrides as limitations; smoothing-on/off visual equivalence is not proof of successful ClearType. Physical-display readability requires a manual observation separately from screenshot/pixel fidelity.

Implementation surfaces: mirrored connection types/store, ConnectionForm, .rdp parsing, rdp/client.rs, SessionCanvas and input mapping. Evidence files: baseline-coverage.md, ux-acceptance.md and CONTRIBUTING interop checklist. No GPU-path promotion is required.

#### Professional host controls (user-directed amendment, 2026-11-17)
Display brand is `1-1`, pronounced zero. Keep bundle identifier, credential service,
storage locations and internal crate/package names compatible. Visible titles and
their existing smoke assertions change together.

Persist a defaulted, typed per-host profile alongside existing resolution and
fontSmoothing fields. Keep fontSmoothing as the existing single source of truth.
Profile includes fit/native display mode, dynamic/fixed resolution behavior, the
seven other supported PerformanceFlags controls, and an explicit network hint
(LAN, WAN, high/low broadband, satellite, modem). Network hints are not bandwidth
limits or automatic detection. Do not expose automatic network measurement without
an implemented negotiation path. Desktop composition is a legacy server-dependent
32-bpp request; keep the existing 32-bpp codec policy. Security negotiation and
codec policy are not altered by visual presets.

Default display behavior is dynamic/fit. Default window contents while dragging
is enabled, per the requested interactive experience; retain existing defaults
for the other flags, with font smoothing on. Missing fields receive defaults and
explicit false values survive all persistence paths. Map standard .rdp experience
keys and supported connection types with correct disable/enable polarity.

Use the existing Radix menu primitives in the document/session chrome. Remove
the persistent SessionCanvas display row, retaining viewport pixel/input mapping,
overlay clipping and remote-key isolation while local menus are open. Provide
grouped Display, Visual effects and Connection controls plus compact presets;
save errors remain visible and failed saves do not masquerade as persisted state.
Display mode and dynamic-sizing changes can apply immediately; wire performance
flags/network hint apply on next connection with explicit help. Existing host
settings also expose the profile for disconnected hosts.

Initial dynamic sizing measures the actual session viewport after its tab/chrome
layout exists, multiplies by DPR once, and passes optional dimensions through the
existing runtime/IPC connection path. Rust validates/normalizes the dimensions;
fixed mode honors persisted width/height. Do not persist transient window sizes,
guess outer-window dimensions, or report requests as server-confirmed resolution.
Preserve session admission, idempotent connect/restart, navigation and cancellation.

User-directed status-bar refinement (2026-11-17): persist a default-off
`autoHideStatusBar` application setting, preserving legacy settings and explicit
false values. While viewing a session, enabled auto-hide removes the bar from
normal layout; a bottom-edge reveal target and keyboard access expose it as a
normal-flow 28-pixel row. User correction: revealing and hiding must change the
available session viewport so the remote desktop never sits behind the bar.
Reuse the existing ResizeObserver and trailing debounce for dynamic sessions;
fixed sessions keep their remote resolution and use the smaller local viewport.
Keep reveal state stable while the pointer or focus is in the revealed bar, and
avoid layout-induced hover oscillation. Keep the bar visible on settings/dashboard pages.
Use the saved connection name for status text, hostname as a secondary fallback,
and a readable unknown-host label when the record is unavailable. Do not display
opaque IDs. Keep status/error semantics and the existing auto-reconnect behavior.

Protocol semantics: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/05ada9e4-a468-494b-8694-eb806a0ecc89
and https://learn.microsoft.com/en-us/windows-server/administration/performance-tuning/role/remote-desktop/session-hosts .

## Data Models

### Domain Model
- Aggregates: **Library** (root; owns folders and connections), **Connection** (belongs to one library, optionally one folder). Folders are structural entities inside a library aggregate.
- Invariants: acyclic folder graph; single-library ancestry; unique UUIDs; keyring entries keyed by connection id only.

### Logical Data Model
`connections.json` v2 (single file — option A′; per-library files deferred, see Revalidation Triggers):
```jsonc
{
  "version": 2,
  "libraries": [ { "id": "uuid", "name": "Work", "createdAt": "...", "updatedAt": "..." } ],
  "folders": [ { "id": "uuid", "libraryId": "uuid", "parentId": "uuid|null", "name": "Prod" } ],
  "connections": [ { "...existing ConnectionConfig fields...", "libraryId": "uuid", "folderId": "uuid|null", "mock": false } ]
}
```
- Presence of `"version": 2` discriminates from v1 (bare array). Atomic writes via temp file + rename; backup before migration.

### Data Contracts & Integration
- New IPC commands per Library Commands above plus frame-consumption acknowledgement; `connect` gains optional `mock` boolean (default false). Connection configuration gains fontSmoothing; CRUD payloads gain library/folder ownership. Update mirrored Rust/TS contracts and wrapper tests together.
- Tauri events unchanged (`session-info` polling, frame Channel). New debug event `frame-kinds` — emitted only in test-support builds when `DRIFT_TEST_FRAME_SPY=1`; production builds compile neither the event nor the test commands (12.10).

## Error Handling
- **Codec negotiation**: supported EGFX codecs remain on EGFX; no EGFX selects fast-path. Unsupported codecs terminate with an actionable error and no automatic retry (9.3, 9.6).
- **EGFX decode error**: log surface/codec context, discard the failed presentation, reset counter on successful frame; three consecutive failed frames terminate with a decode error and no automatic retry. User may explicitly reconnect (9.7).
- **Tree integrity violations** (cycle, missing target, invalid source kind): rejected in `move_node` with typed `LibraryError`; UI rolls back optimistic move and toasts.
- **Migration failure**: preserve original and backup, display persistent recovery instructions, and block CRUD/import/moves/autosave until valid data is restored and reloaded; never persist an empty recovery view.
- **Delete library/folder**: explicit confirmation listing affected connection counts; keyring cleanup best-effort with per-entry warnings.

## Testing Strategy

### Delivery gates and brownfield coverage
Before the IronRDP upgrade, establish characterization tests on the old stack and built-app cold-launch evidence on all three OSes. Minimal Windows compile/configuration fixes are allowed during this foundation without upgrading IronRDP. Use the WebdriverIO Tauri service embedded macOS server; direct tauri-driver/safaridriver does not drive WKWebView. Pin and prove platform driver versions; a failed platform feasibility gate blocks the upgrade.

Create baseline-coverage.md with a row per criterion in Requirements 1–7, classifying existing behavior, known defect or future delta (4.4 is future delta, not an old-stack gate): code seam, test/check, command, platform, actual result, known defect and evidence artifact. Cover CRUD validation/import/probes and keyring failures; session limits at 9/10/11, transport loss, capped retries, cancellation/teardown races; keyboard/pointer, special keys, clipboard/resize; full/dirty frames, GPU failure, screenshots/HUD; themes/defaults/restart, secret exclusion and CI. Use deterministic transport/clock/keyring seams. Missing tests are explicit gaps, not assumed existing coverage. Defects need regression tests rather than characterization that freezes incorrect behavior.

Test data and credential namespaces are isolated from user data. Windows disposable outputs belong under D:/BuildArtifacts/drift-rdp; honor configured caches. Mock sessions support injected loss/cancellation for reconnect E2E. Real-server checks record client/server build, policy, negotiated route, result and redacted evidence. Synthetic frames do not prove TLS/NLA, negotiation or decoding.


### Unit — Rust
1. CodecPolicy advertises ClearCodec/Planar/Uncompressed/RFX-P and no AVC; flags include GFX + 32bpp (9.1).
2. FrameTransport emits only kinds 1/2; spy counter records kinds correctly (9.4, 12.4).
3. LibraryStore: migration golden files (v1 fixture → v2 tree, id/count parity), `move_node` cycle rejection and atomic cross-library moves, `descendants` nesting (10.5, 10.8, 10.10).
4. Settings defaults: Rust-serialized defaults equal TS expectations (5.2, fixes D2).
5. Mock session loop produces bitmap packets and status transitions without network (12.2).

### Unit — TypeScript
1. frame-protocol: full-frame + dirty-rect parsing, unknown-kind rejection, absence of kind-3 handling (9.4).
2. libraryStore: filter matching across libraries, optimistic DnD + rollback (10.8, 10.9).
3. usePlatformLabel: Cmd/Ctrl per platform (8.5).
4. session route resolution sessionId→connectionId (11.4, D1).

### Integration — Rust
1. ClearCodec roundtrip: encode fixture with upstream `ClearCodecEncoder` → `GraphicsPipelineClient` dispatch → handler receives RGBA matching expected region (9.2); sibling fixtures cover every codec CodecPolicy advertises (Planar, Uncompressed, RFX-Progressive), matching task 9.2's done-criteria (9.3).
2. SessionActor lifecycle: connect(mock) → frames → disconnect drives SessionInfo states (2.x, 12.2).

### E2E — WebdriverIO + Tauri service (macOS) / msedgedriver (Windows) / WebKitGTK driver (Linux) (12.1–12.10)
1. Cold launch → default library visible; pre-seeded v1 fixture migrates (10.10).
2. Library/folder CRUD + tree DnD + filter via real UI (10.x).
3. Dashboard selection + double-click mock connection → tab opens, frames render, only kinds 1/2 observed via spy (10.5, 10.6, 12.4).
4. Tab switching, close → disconnect; reconnect preserves tab (11.x).
5. Settings round-trip persists across app restart (5.2).

### Performance
- Benchmark a deterministic text-scroll fixture: 32 dirty rectangles of 64x32 pixels per frame at 30 updates/s, plus one full-frame update each second; 10-second warmup and 60-second sample. Run 1x1920x1080, 10x1920x1080 (one visible tab, nine background sessions), and 1x3840x2160. Record OS, hardware, build, webview, DPI, codec route and viewport. Repeat three times; report median p50/p95 decode-ready-to-canvas-consumed latency, delivered FPS, CPU, process memory and queue high-water mark.
- Compare against the brownfield benchmark baseline on the same machine/workload; require p95 latency no more than 20% above baseline (5 ms tolerance for very small baselines). After warmup, memory growth from the first to last ten-second average must be at most 32 MiB, and pending delivery must obey the one-in-flight plus accumulator contract. If the old build cannot run a workload, record the gap and agree an absolute budget before protocol implementation; do not silently pass it.
- The 2 ms SharedFrame write log is diagnostic only, not an end-to-end acceptance gate. Test delayed consumers separately and require final-frame pixel equality after catching up. Report actual codec used; no performance claim from a mock-only run.

## Optional Sections

### Security Considerations
- No new network surface; EGFX decode runs in-process with upstream memory caps (256 MiB compositor budget, 8192 px axis caps).
- openh264 removal eliminates the Cisco binary-license redistribution question entirely.
- Windows Credential Manager replaces plaintext-in-file risk on the new platform (8.2); migration never touches keyring.

### Performance & Scalability
- ClearCodec (lossless) may raise bandwidth vs AVC on video-heavy content — accepted product tradeoff per requirements; text/UI workloads (primary RDP use) benefit from glyph/V-bar caching.
- No client-side transcode hop: decode → composite → packet path is shorter than the removed H.264 encode route.

### Migration Strategy
See System Flows (migration diagram). Rollback trigger: validation failure after wrap → abort, preserve original and backup, enter write-blocked recovery. Checkpoint: post-migration count parity asserted in unit + E2E.

## Risks / Open Items
- **Version alignment spike (the upstream dependency alignment tasks)**: pin the exact compatible set of ironrdp component crates around egfx 0.5.0 and adapt to `ActiveStageBuilder`/typed DVC shapes; facade does not re-export egfx.
- dnd-kit ↔ React 19 peer compatibility; fallback native HTML5 DnD.
- WebdriverIO Tauri service embedded macOS server feasibility and version pinning; msedgedriver/WebView2 runtime pinning on windows-latest.
- Linux E2E containers need the full WebKitGTK runtime (dbus, webkit2gtk libraries) beyond Xvfb; the task 2.5 spike enumerates the pinned image's prerequisites before the E2E matrix is trusted.
- Windows NSIS bundle defaults (WebView2 bootstrapper) validated in CI against a deterministic acceptance criterion: the bundle config sets the bootstrapper mode explicitly (downloadBootstrapper by default; offline behavior documented), and the installer artifact fails CI if the configured mode regresses (8.4).
- Manual interop matrix (Windows Server 2019/2022/2025, Windows 10/11, grd) — out of automated scope, checklist in CONTRIBUTING.

### Acceptance-criterion coverage index

- 1.1, 1.2, 1.3, 1.4, 1.5: Connection CRUD/import/probe baseline.
- 2.1, 2.2, 2.3, 2.4, 2.5: SessionActor lifecycle and real-server checks.
- 3.1, 3.2, 3.3, 3.4, 3.5, 3.6: Input/clipboard/display baseline and pixel mapping.
- 4.1, 4.2, 4.3, 4.4: Frame pipeline fixtures and GPU fallback.
- 5.1, 5.2, 5.3, 5.4: Shell/settings baseline and E2E.
- 6.1, 6.2, 6.3: Store/keyring and recovery.
- 7.1, 7.2, 7.3, 7.4, 7.5: CI baseline gate.
- 8.1, 8.2, 8.3, 8.4, 8.5, 8.6: Windows platform build/runtime.
- 9.1, 9.2, 9.3, 9.4, 9.5, 9.6, 9.7, 9.8: CodecPolicy/EGFX fixture and interop.
- 10.1, 10.2, 10.3, 10.4, 10.5, 10.6, 10.7, 10.8, 10.9, 10.10, 10.11, 10.12, 10.13, 10.14, 10.15, 10.16, 10.17, 10.18, 10.19: LibraryStore/ConnectionTree storage and UX matrix.
- 11.1, 11.2, 11.3, 11.4, 11.5, 11.6, 11.7, 11.8, 11.9: DocumentTabs UX and lifecycle.
- 12.1, 12.2, 12.3, 12.4, 12.5, 12.6, 12.7, 12.8, 12.9, 12.10: Harness foundation and evidence gates.
- 13.1, 13.2, 13.3, 13.4: TDD workflow audit.
- 14.1, 14.2, 14.3, 14.4, 14.5, 14.6: Font-smoothing configuration, pixels and server matrix.

### Professional graphics controls amendment (requirements 14.13-14.14)
User authorizes adding per-host lower colour depth and optional bulk compression while deferring profile tuning. Reuse the typed/defaulted host profile and shared compact session menu/connection form. Inspect pinned upstream negotiation and receive/decompression support before selecting valid options. Default to existing 32-bit/no-bulk behavior. Describe colour depth as a request for the standard bitmap path when graphics pipeline formats override it; do not silently disable EGFX or promise bandwidth savings. Compression choices must have functioning receive support. All changes take effect on reconnect. Keep existing experience presets independent. Tests cover migration, explicit values, persistence, connector mapping, and capability invariants.

### Status-bar hover timing amendment (requirement 14.15)
Apply a cancellable 1000ms pointer dwell before reveal; preserve immediate focus/keyboard access. Cancel pending work on leave/unmount and auto-hide mode changes. Keep the existing normal-flow row and stationary edge trigger. Test cancellation and focus interaction using fake timers; do not add a setting for this small timing adjustment.

### Resilient clipboard amendment (requirements 14.16-14.19)
User requested reliable text and screenshot clipboard and a status-bar Resync clipboard action. Deliver sequential slices: first persisted direction, active-session ownership and truthful status/retry on existing text CLIPRDR; then typed image payloads and tested conversion/local clipboard integration. Reuse SessionClipboardBackend, session actor commands and existing IPC boundary. Keep status state session-scoped and UI action routed through the owning controller/store rather than a second listener. A resync must specify direction and avoid simultaneous competing local and remote writes; request remote data from the latest advertised formats and re-advertise current local data as appropriate, using actual protocol acknowledgements/status where available. Do not label command acceptance as completed transfer. Allow retry after bounded failure without unlimited automatic loops; clear/reinitialize negotiation state on reconnect. Guard asynchronous local reads/writes and pending responses by active session/lifecycle generation; local settings/menu fields must not leak clipboard contents to the remote. Enforce policy in backend as well as UI. No clipboard-content logs. Prefer existing image crate conversion and pinned CLIPRDR APIs; evaluate a standard native clipboard backend if webview permissions cannot provide reliable supported local access. No custom RDP protocol or fake image switch. Use explicit size/pixel limits before decoding. Image representation crosses IPC in a typed bounded form. Keep all new controls within existing compact menu/form and normal-flow status bar. Native three-host acceptance remains separate and must use test-owned content only.

Clipboard sequencing detail: current Ctrl+V can reach the remote before asynchronous local read/advertisement finishes. The recovery slice must order clipboard-backed paste against the accepted format announcement, preserve ordinary remote key lifecycles, avoid duplicate paste events, and suppress forwarding when a required clipboard read fails. Pinned CliprdrBackend exposes on_format_list_response(ok) and CliprdrClient::is_ready; use those existing callbacks for truthful state. CLIPRDR responses are not arbitrarily request-tagged: never allow a timed-out old response to be interpreted as a new format. Keep one outstanding request and quarantine/drain stale responses or explicitly require reconnect where the channel cannot be safely resynchronized.

Clipboard policy application: persisted direction changes apply on the next connection and are labeled accordingly. The active session uses its connection-time policy consistently in frontend and backend; saving a different host policy must not silently alter just one side. Resync is an explicit directional action with bounded acknowledgement waits; do not periodically re-advertise after acceptance, because upstream notes a later rejected advertisement can invalidate the accepted clipboard.

Image/local clipboard integration decision for 11.0k: use Tauri's official clipboard-manager native Rust API behind the existing typed IPC/controller boundary for text and images, avoiding dependence on webview Clipboard API permissions. Official reference: https://v2.tauri.app/plugin/clipboard/ and https://v2.tauri.app/reference/javascript/clipboard-manager/. Pin a compatible released plugin version and register it once; no unrelated dependency upgrades, clipboard monitoring daemon, history storage, or general JS clipboard permissions are needed when only scoped app commands use Rust APIs. Guard local operations with the active session generation and direction policy. Reuse image crate BMP support (BmpDecoder::new_without_file_header explicitly supports CF_DIB), with PNG for typed image payloads and checked limits before decoded allocation; encode standard DIB via the existing image encoder rather than a handwritten bitmap codec. Verify binary format conversion and local adapter seams, with native operating-system acceptance reported separately.

Native clipboard threading: the official desktop plugin warns that read_text/read_image must not execute on the main thread (Linux can deadlock). Keep blocking native clipboard/image conversion work off the UI thread, retain bounded waits, and check lifecycle/ownership immediately before local side effects as well as after asynchronous reads. Primary source: https://raw.githubusercontent.com/tauri-apps/plugins-workspace/v2/plugins/clipboard-manager/src/desktop.rs .

### Windows installer and updater amendment (requirement15)
Reuse official tauri-plugin-updater compatible with pinned Tauri2.10.3; do not implement custom installer/download/signature protocols. Use per-user NSIS and stable com.drift.app identity. UI checks once on startup and manually in Settings; explicit install only when sessions are inactive, with backend revalidation before install. Use HTTPS preview endpoint https://github.com/norandom/1-1/releases/download/preview-channel/latest.json (dedicated mutable prerelease manifest asset; versioned installer assets remain immutable). Keep existing relative frontend embedding build helper. Signing key persists privately outside source; only public key and .sig are published. Signature mismatches fail closed. No new mandatory storage guard. Tests cover update/no-update/error/retry, install gating and manifest consistency; native rendered-app and installer inspection are required evidence, not full RDP acceptance.

User platform scope: build Windows x64 and ARM64, macOS Apple Silicon, Linux x64 when available. Runtime test only Windows x64 in this round; other artifacts are explicitly not runtime-tested. Existing Dagger owns Linux build/signing; native Windows/macOS jobs build installers and upload artifacts. Preview feed never lists a missing platform asset.


## Design amendment 16 — Coding-focused bandwidth observability
Instrument successful AsyncRead/AsyncWrite operations on the underlying TCP transport before TLS to count encrypted application transport bytes (excluding TCP/IP headers and retransmissions). Shared atomic counters and monotonic elapsed-time deltas provide per-session Rx/Tx rates; explicit tests cover partial writes, pending/error operations, idle and reset. Production actor publishes metrics periodically independently of graphics arrival. UI reads backend network metrics and keeps local frame FPS separate. Show compact details in existing performance UI, no extra toolbar. Observed codec comes from existing CodecErrorPolicy/EGFX paths; mixed codecs may be reported without claiming one negotiated codec. H.264 stays disabled. No dependency upgrades or user profile changes.
Idle-saving research must inspect pinned upstream suppress-output/refresh/capability support and frame acknowledgment behavior. Propose bounded preview windows, immediate resume before input, reconnect/resize reset and truthful unsupported fallback. Do not implement a custom protocol or claim a guaranteed one-frame-per-minute server rate.

### Idle preview implementation
Use the negotiated suppression capability and the current stage share ID. Treat local keyboard, mouse and paste as activity and wake on focus return or manual resume. After 300 seconds of local inactivity, estimate desktop-update traffic from encoded payload sizes of PDUs with graphics changes. Leave a quiet session live and account for refresh costs in subsequent decisions. Keep the current image displayed while suppressed. Offer a two-second preview around each minute, continue reading the transport and responding to clipboard and protocol traffic throughout, and cancel the timer on wake. The first input must follow the display-allow request without waiting for a redraw. Unsupported sessions continue live. Re-evaluate support and dimensions on reactivation and reconnect. Expose state and last observed desktop update in the existing session UI.
