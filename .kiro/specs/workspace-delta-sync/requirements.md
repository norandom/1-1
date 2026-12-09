# Workspace delta sync requirements

## Introduction

Developers need to update selected files between a local workspace and a remote coding host while they continue to use the remote desktop. Each run transfers files in one direction. The basis file is the existing destination copy whose contents the receiver can reuse. Ordinary copies through a mounted folder follow the folder-sharing specification. The maintainer approved the requirements on 18 November 2026.

### 1. Select a transfer

1. When the user prepares a sync, 1-1 shall show the host, source root, destination root, direction and selected files or directory tree before starting.
2. When the user starts a sync on a supported peer, 1-1 shall transfer the selection in the chosen direction, either upload or download.
3. If the required peer or permission is unavailable, 1-1 shall identify the unavailable capability and stop the operation. Installing software, starting a remote helper, choosing an alternate transport or sending a full copy as a fallback each requires an explicit choice.
4. While a sync is running, 1-1 shall confine reads and changes to the authorized roots and direction, including when a path contains a link resolving outside a root.

### 2. Reuse existing content

1. When a selected file is new at the destination, 1-1 shall deliver its complete contents.
2. When a selected file is identical at both endpoints, 1-1 shall omit its file contents from the transfer.
3. When a basis file contains matching ranges, 1-1 shall reuse matching destination data, including ranges shifted by an insertion, and transfer the data needed to reconstruct the source version. Each endpoint shall inspect its own local file so that finding matches does not require reading the entire basis across the network.
4. When 1-1 reports a file as complete, its contents shall match the selected source version byte for byte.
5. When a selected tree contains empty directories or zero-byte files, 1-1 shall reproduce those entries in the destination in either direction.

### 3. Protect concurrent work and recover from interruption

1. When a selected directory contains destination-only entries, 1-1 shall preserve them.
2. If a different destination copy has no known common revision or contains independent edits since the last sync, 1-1 shall require an explicit overwrite choice for that file or identified group of files.
3. If the source or destination changes during an operation in a way that invalidates the update, 1-1 shall report a per-file conflict and preserve the independently edited version.
4. If cancellation, disconnection or an integrity check interrupts a file transfer, 1-1 shall preserve the preceding destination file when one existed and keep partial data distinguishable from a completed file.
5. When a transfer stops, 1-1 shall report completed and unfinished files so the user can retry outstanding work.
6. If an entry selected for transfer disappears or cannot be read, 1-1 shall identify the affected entry and report an incomplete result, preserving any existing destination copy.

### 4. Demonstrate what crosses the link

1. When reporting a delta-sync benchmark, the acceptance report shall identify the client, host, chosen transport, direction and workload, and give bytes received and sent including transfer metadata. The report shall state which other traffic, if any, the counters include.
2. When testing a claimed supported direction, the acceptance run shall compare whole-file copy with delta sync from the same starting state for a new file, an identical file, a small edit, an insertion that shifts later content, and a mixed source tree. Each comparison shall record elapsed time and verify final contents independently.
3. When the small-edit and shifted-content fixtures retain most of a large basis file, the acceptance run shall demonstrate fewer total transfer bytes than a full copy of the same final file on the measured transport.
4. While the remote desktop is in use, the acceptance run shall record input-to-visible-update latency with the same typing workload before and during a transfer, and report any delayed or missing input.

The first acceptance client is Windows. Results identify each remote host and available peer separately, including Linux hosts used for coding. The transport and any numerical latency target belong to design review.
