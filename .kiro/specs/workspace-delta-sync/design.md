# Workspace delta sync design

## Overview

A developer chooses **Sync workspace**, reviews the files and direction, and starts one upload or download. Each endpoint reads its own files. For a small edit, the receiver should reconstruct the result using the bytes it already holds.

**Decision for review.** After the folder-sharing measurements justify delta transfer, prototype it on a Windows client with an explicitly configured SSH endpoint. Reuse native OpenSSH for authentication and transport. Evaluate stock rsync where genuine native binaries exist on both sides. Also try native Unison, which already implements SSH deltas and conflict detection. Prefer an existing tool that passes the one-direction, root and publication contracts. On this workstation `ssh.exe` exists and `rsync` resolves to a PowerShell function. If those tools cannot meet the contract, the Windows-first proof would use an opt-in SSH subsystem running a small peer that uses librsync 2.3.4 to generate signatures, deltas and patches. No target host has a verified peer or a verified overwrite capability. A successful experiment on dedicated test directories qualifies only that experiment.

## Boundary Commitments

### This Spec Owns

One-direction job preview, peer consent, local and remote root grants, per-file version checks, reconstruction, publication, recovery and transport benchmarks. The receiver owns the authoritative result for each published file.

### Out of Boundary

Ordinary shell and file-manager copies belong to [RDP folder sharing](../rdp-folder-sharing/requirements.md). Parallel range copying, background mirroring, deletion propagation, two-way merge, SSH server administration and RDP display tuning have separate owners.

### Allowed Dependencies

Use existing host references as display context, the existing Tauri command boundary and optional native OpenSSH with separately approved endpoint identity. For the custom-peer option, an administrator provisions authorized root aliases and a fixed subsystem on the remote host. Sync can operate independently of an active mount. The delta worker runs outside the RDP input and display loop.

### Revalidation Triggers

Repeat path and conflict tests for a new OS, filesystem, publisher or peer. Repeat transport and typing measurements after changing the codec, pacing, SSH topology or transport. A new server-side process, credential source or deployment method requires a separate user decision.

## Architecture

```mermaid
flowchart LR
    UI[Sync workspace dialog] --> Job[Transfer coordinator]
    Job --> Local[Local endpoint and root grant]
    Job --> SSH[Native OpenSSH client]
    SSH --> Peer[Approved remote transfer tool]
    Peer --> Remote[Remote endpoint and root grant]
    Local --> FilesA[Local filesystem]
    Remote --> FilesB[Remote filesystem]
```

Upload and download exchange the sender and receiver roles. The first experiment uses the chosen stock tool's own SSH invocation and wire format. Qualify it against the behavior below using its native controls and observable results. A custom subsystem, with the wire messages and crate layout described below, is a fallback design for gaps that testing demonstrates.

For that subsystem, one ordered data stream and one active file per job provide backpressure. Bound queued bytes, peer frame lengths and signature-table memory. Negotiate limits at startup, use bounded literal chunks, and reject a file exceeding available limits with an actionable reason. A separately selected full-copy mode can use the same peer, limits, confinement, verification and commit path.

## File Structure Plan

| Planned path | Responsibility |
| --- | --- |
| `src/components/session/SessionOptionsMenu.tsx`, `src/components/session/WorkspaceSyncDialog.tsx`, `src/types.ts`, `src/lib/tauri.ts` | Preview, consent, conflict and per-file results through typed IPC. Open the dialog from the existing session menu. |
| `src-tauri/src/commands/workspace_sync.rs`, `src-tauri/src/lib.rs` | Register and dispatch preview, start, resolve, cancel and status commands. |
| `src-tauri/src/workspace_sync/mod.rs` | Transfer coordinator, separate native SSH child and bounded worker queue. |
| `src-tauri/src/store/sync_history.rs` | Job progress and common-revision history, persisted privately under application data. |
| `src-tauri/workspace-sync-peer/src/lib.rs`, `src-tauri/workspace-sync-peer/src/main.rs` | Proposed native library for both roles and fixed SSH subsystem executable. Keep protocol, codec and OS-specific root and publication operations here so both directions exercise the same contracts. |
| `scripts/Test-WorkspaceDeltaSync.ps1` | Planned native Windows fixture, transport capture and controlled typing comparison. |

## Components and Interfaces

**Preview and consent.** A plan identifies the RDP host label, independently configured SSH host/port, host-key fingerprint and user, source and destination roots, direction, relative selection and available peer operations. Discovering a configured SSH client locally is inert. First obtain an explicit choice to start the named remote subsystem and inspect its authorized roots. Installation, choosing another transport and whole-file fallback each require their own explicit action. A missing peer or changed SSH identity stops the job. Run the native client directly with fixed arguments for a subsystem, batch authentication, verified host key and disabled PTY, forwarding, proxy command and multiplexing. Allow separately configured SSH keys or agent identities. Never feed RDP credentials or user path text into a shell.

**Root grants.** The native picker binds the local root and the authenticated remote peer maps an allowed root ID to a configured directory. Each side validates the direction and requested read/write operations. The receiver can read its basis and write within its selected destination. Resolve component-by-component against retained directory handles. Linux must demonstrate anchored resolution and publication with directory rename protection. On Windows retain directory handles, check resolved identity, and deny ancestry replacement during use. Reject traversal, absolute or alternate-stream names, links/reparse points, ambiguous case or name collisions, and multiply linked files whose confinement cannot be established. Test parent detachment between lookup and publication. A canonicalized path string alone is insufficient. Reject an entry when these guarantees are unavailable.

**Wire and data.** The peer handshake returns protocol version, authenticated root grants, permitted direction, naming constraints, codec, limits and publication capabilities. Preview and transfer messages use length-bounded typed fields, request IDs and segmented relative paths. Exchange file kind, size and SHA-256 of each endpoint's stable local version. Identical digests omit file payload. For a missing file send complete bytes. For a differing existing file the receiver sends a block signature, the sender scans its local source with the rolling matcher, and the receiver applies copy references and literals against its local basis into a private stage. Verify length and full digest before publication. Persist empty directories and empty files using explicit entry types. Traversal covers just the selected source entries. Destination-only entries receive no operations.

## System Flows

1. The coordinator binds an immutable plan to the grants, root identities, direction and selection. A start command references that plan. Spurious, late or repeated messages cannot widen it.
2. Both peers inspect stable file versions. Read failures and vanished selections become per-entry results. An identical pair establishes a common revision after stable verification. For a different destination, automatically proceed only when its digest matches the last confirmed common revision. Otherwise request overwrite consent naming the observed paths and expected destination digests. An approved group enumerates its exact entries. A later edit invalidates that consent.
3. The sender holds a stable read version, the receiver stages and verifies, then requests authorization to publish. Keep the source version bound through the commit point using enforced exclusion or a controlled immutable snapshot with protected version selection. Fail with a conflict when a pre-commit edit invalidates that selection. A sender loss before commit authority has been granted aborts the entry. A disconnected sender cannot provide a fresh version guarantee to a receiver awaiting authorization. Protect receiver parents and the expected destination version across final verification and atomic publication. A new name requires atomic create-if-absent. An existing name requires enforceable exclusion or a genuinely conditional replacement. A final hash followed by an unconditional rename leaves a data-loss race.
4. Atomicity is per destination file. Before authorizing publication, persist the job ID, path, expected old version and intended new digest on the receiver. Persist the publication result before sending its receipt. Advance the client’s common-revision history only on a verified receipt. A lost reply becomes **outcome unknown** until the receiver reconciles its journal and published state. A competing edit or ambiguous result remains unresolved. Retry outstanding entries with fresh versions and consent. Cancellation stops additional commits, discards private stages and reconciles commits already authorized.

**First useful outcome on an ordinary workspace.** Offer a verified preview of identical, new and conflicting files where root access can be confined. When an existing destination cannot be safely replaced, offer an explicitly chosen unused sibling filename for the delta reconstruction, using the original file as a read-only basis. Publish there only with verified create-if-absent and root protection. The existing destination remains the comparison basis, and its original sync entry remains outstanding. An alternate-name copy never counts as a passed overwrite or as a common revision of the original pair.

**Release gate for ordinary in-place updates.** First demonstrate the end-to-end flow in disposable, OS-protected roots with a single write authority and serialized mutations. Then use independent editor processes on representative Windows and Linux filesystems to attempt in-place writes, replacement and ancestor moves across the commit boundary. If an adapter cannot exclude or detect these races atomically, advertise the missing capability and hold release of that overwrite path. The existing-file acceptance criteria remain open until an ordinary coding workspace passes.

## Data Models

| Record | Identity and lifetime |
| --- | --- |
| `Plan` | Job ID, both endpoint identities and root grants, direction, selection and negotiated capabilities. Expires when identity or root changes. |
| `CommonRevision` | Local root identity, authenticated remote host key/user and root identity, relative path and both endpoints' last confirmed SHA-256. The same pair can be used in reverse. An older installation starts with empty history. |
| `EntryResult` | Relative path, expected versions, source digest and outcome. Outcomes distinguish identical, published, alternate-name copy, conflict, unavailable, unreadable, cancelled and outcome unknown. |
| `Receipt` | Job and entry IDs, published name, digest and durable disposition. Replayed requests reconcile against this record before initiating writes. |

Private temporary files and journals use reserved names inaccessible to the selection. Create stage files exclusively on the destination filesystem and validate available capacity. Use native durability rules for the staged bytes, publication and journal before acknowledging success. Retire stale private stages after reconciliation. Preserve destination ACL and permission expectations during replacement or stop if the adapter cannot honor them.

## Error Handling

Report the entry and step for missing peer, invalid grant, name collision, denied or vanished entry, version conflict, unsupported atomic operation, disk exhaustion, integrity failure or transport interruption. Keep previous destination contents on pre-publication failure. A UI request to cancel an already published entry returns its actual result. Recovery never initiates another write on an unknown outcome without revalidating both versions. A missing remote journal or changed host identity prevents automatic reconciliation.

## Requirements Traceability

| Criteria | Contract and verification |
| --- | --- |
| 1.1, 1.2, 1.3 | Preview and role exchange, independent consent and capability errors. Test both directions, missing subsystem, rejected roots and fallback choices. |
| 1.4 | Enforce root grants at both endpoints. Exercise links, ancestor moves, name aliases and an attempt to reverse a granted write direction. |
| 2.1, 2.2, 2.3 | Send a new file, skip identical content, and patch from local basis blocks. Record literal and signature bytes for edits and shifted ranges. |
| 2.4, 2.5 | Independently hash every completed file and enumerate entry kinds, including nested empty directories and zero-byte files. |
| 3.1, 3.2 | Source-only traversal, common revision and consent bound to expected destination digests. Exercise unknown history, reversed direction and stale group consent. |
| 3.3, 3.4 | Both endpoint version guards, private staging, receiver journal and receipt. Race real writers, corrupt the stage, cancel and disconnect around publication. |
| 3.5, 3.6 | Durable per-entry results and retry. Remove or deny an entry mid-run and verify reporting and preservation. |
| 4.1, 4.2, 4.3, 4.4 | Actual SSH transport capture, whole-file control, independent fixture verification and simultaneous RDP typing trial. |

## Testing Strategy

- **Feasibility first.** Inventory installed native tools and authorized endpoints, including the advertised OS, filesystem, client and versions. Evaluate available stock rsync and native Unison with the same confinement, one-direction, conflict, delete-preservation and consent tests. Choose the passing existing tool with the smallest integration cost and omit the custom subsystem if it suffices. Otherwise build and link the version-pinned codec with MSVC and a Linux peer and check distribution obligations before shipping it. Run these probes on synthetic roots before allowing changes to a user's files.
- **Fault injection.** Use independent processes to modify source or destination at enumeration, staging, the last check and publication. Kill either process on both sides of publish/receipt and verify recovery, previous contents or confirmed committed state, full digests and progress. Test case aliases, changed parent and stale root handles in each direction. Successful staging alone cannot qualify an ordinary in-place overwrite.
- **Real-host matrix.** Use Windows as the client. Inventory the three designated RDP hosts, including any Linux coding hosts, and record their RDP backend separately from the SSH endpoint and peer availability. No host test or software installation is implied by spec approval. Run both directions on each claimed peer. Record unavailable combinations and reasons.
- **Byte comparison.** Use seeded incompressible fixtures including a new 32 MiB file, an identical copy, a 4 KiB middle edit, a 4 KiB insertion near the beginning and a mixed tree. Restore the exact fixture, manifest, consent and connection state before each delta and whole-file run. Force complete file bytes in the comparison mode on the same SSH transport, with identical SSH compression and pacing settings. Capture one fresh, dedicated SSH TCP flow from setup through final receipt and teardown. Count actual client inbound/outbound TCP payload bytes, including SSH handshake, encryption framing, metadata and payload. Disclose capture point, retransmission policy and inclusion of other traffic. A direct test connection avoids multiplexed and proxy traffic. App-level literal counts are diagnostics. Verify each final tree with a separate digest manifest. Report elapsed time and both byte counts. The combined byte count must beat whole-file mode on the small edit and insertion.
- **Responsiveness.** Use the same active RDP session, quality settings, network conditions, link load, typing sequence and marker-rendering app with transfer off and on. Record client input to first visibly rendered matching character with a shared clock, plus late, missing and reordered characters. Report p50/p95, maximum and completed sample count across at least three paired runs. Proposed review target is zero missing or reordered characters and a p95 increase of at most 50 ms. Publish the observed numbers and latency target separately. If the target is missed, rerun with an explicit bytes-per-second limit and report the transfer time tradeoff.
