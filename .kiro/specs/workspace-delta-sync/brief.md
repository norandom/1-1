# Workspace delta sync

## Problem and desired outcome

A developer makes a small edit to a large build artifact or source tree and wants to update a second copy on a remote workstation. An ordinary filesystem copy through a redirected folder can send the entire changed file. The developer wants to start an upload or download and reuse the matching contents at the destination, even when an insertion shifted the matching bytes.

## Approach and scope

Propose **Sync workspace** as an explicit follow-on to [RDP folder sharing](../rdp-folder-sharing/requirements.md). Each operation has one source, one destination and one direction. Ordinary shell, editor and file-manager access to a redirected folder stays independent. Background mirroring, two-way merge and splitting one copy into parallel ranges belong to other work.

Delta transfer requires cooperation at both endpoints. Each peer reads its local files and exchanges enough information to identify existing content. Design candidates include existing rsync over SSH on a suitably configured host and a companion using an RDP virtual channel. A mount alone does not establish peer support. The design review will choose a transport after checking availability on the intended hosts and what the user must enable. [How rsync works](https://rsync.samba.org/how-rsync-works.html)

## Boundary candidates and dependencies

The sync operation owns file selection, integrity, conflicts and transfer results. Folder sharing owns access through ordinary RDP mounts. A host that supports both features may use either independently. This is a conditional delivery decision following folder-sharing measurements. Evidence should include bytes on the actual transport and typing responsiveness during a transfer.
