# Requirements Document

## Project Description (Input)

Address the findings of the 2026-12-10 repository security scan (Sunfire Review depth run `20261210-114506-47d12f`, 17 findings: 3 high, 2 medium, 12 low). The high findings are one flaw: the main RDP session path never validates the server certificate before CredSSP releases the username and password (`src-tauri/src/rdp/client.rs:708`, `src-tauri/src/rdp/peer_identity.rs:207`), and the legacy key exchange is unauthenticated (`src-tauri/src/rdp/legacy_security.rs:513`). Legacy RDP security must remain available for compatibility with old systems, hardened (Requirement 2), never removed. The remaining findings: RC4/MD5-SHA1 legacy primitives, no CSP in the webview, an unused command that reads keychain passwords into the webview, share path traversal beyond the granted root, unclamped server-announced desktop sizes, and stored CSS injection via imported `colorAccent`.

## Introduction

A user who connects to a saved host from a network they do not control cannot be sure today that the machine answering is that host. The session accepts any server certificate; the identity the user confirmed for a host is checked only for shared folders and credential tests. A machine in the network path can therefore pose as the host, receive the sign-in and relay the desktop. Legacy security has no server authentication at all and accepts weak key strengths.

This specification makes every connection prove the server's identity before a credential or a folder is released, keeps Legacy security for old hosts in a hardened form, and closes the smaller findings of the scan: the unrestricted app window, the command that hands a saved password to the window, the edges of shared-folder confinement, sizes a server controls, and the accent colour taken from imported data.

The scan's findings are hypotheses from reading code. Each was checked against the code on 2026-12-11; where the code differs from the finding, the requirement states the behaviour that is still missing and `research.md` records the difference.

## Boundary Context

- **In scope**: server identity on the session's own connection, at connect and at every reconnect; Legacy security at 128 bits only, with a confirmable server key and sign-in gated on it; a persistent marker on legacy sessions; a content security policy for the app window; removing the window's access to saved passwords; refusing share paths outside the shared folder before any look outside it; answering requests for unknown shared devices; bounds on server-announced desktop sizes; the accent colour as a validated value.
- **Out of scope**: the RDP library's own code; the updater and its signature check; how the keychain stores secrets; the CI pipeline; new protocol features; the default of the Security setting (it stays Automatic); 3DES/FIPS legacy encryption; sizes inside the graphics pipeline and the frame store of the native layer (owned by the graphics specifications); a way for the window to show a saved password (a later feature would need its own confirmation step).
- **Adjacent expectations**: `rdp-folder-sharing` owns folder grants, their review and the rule that a folder goes only to the server key it was granted for; this specification changes neither. `rdp-session-actions` owns the session's life cycle; this specification adds one more reason for a session to end. The existing review of a server's identity (see the candidate, compare the fingerprint, confirm or cancel, saved whole or not at all, never sending a credential) is kept and extended to legacy keys.
- **Effect on existing hosts**: a saved host with a self-signed certificate and no confirmed identity connects today without a question. After this change its first connection is refused until the user has reviewed and confirmed its identity once. This is intended (Requirement 1) and is the visible cost of the change.

## Requirements

### Requirement 1: The server proves its identity before a credential is sent

**Objective:** As a user connecting to a saved host, I want 1-1 to check who answers on the very connection that will carry my sign-in, so that a machine in the network path cannot pose as the host and receive my user name and password.

#### Acceptance Criteria

1. When a session connects with TLS, 1-1 shall check the server's identity on the connection that will carry the session before it sends a password or any other credential on it.
2. Where no identity is confirmed for the host's address, 1-1 shall accept the server only if its certificate chains to a root the operating system trusts and is issued for that address.
3. Where an identity is confirmed for the host's address, 1-1 shall accept the server only if it presents exactly the confirmed key, also when another key would pass the check of criterion 2.
4. If the server's identity is not accepted, then 1-1 shall end the attempt without sending a credential, without attaching a shared folder and without starting the desktop.
5. If the server's identity is not accepted, then 1-1 shall show the host's address, the fingerprint the server presented, and whether no identity was confirmed yet or the confirmed one changed.
6. If the saved identities cannot be read, then 1-1 shall refuse the connection and say so, and shall not treat the host as having no confirmed identity.
7. When a session reconnects, 1-1 shall apply criteria 1 to 6 to the new connection, with the identities as saved at that moment.
8. If the server's identity is not accepted while a session reconnects, then 1-1 shall end the session and shall not try again by itself.
9. When 1-1 shows that a server's identity was not accepted, 1-1 shall offer the review of that host's identity from the same view.
10. When the user confirms the reviewed identity from that view, 1-1 shall offer to connect again there, and that connection shall accept the confirmed key.
11. The 1-1 log shall name the address and the fingerprint of a refused identity and shall never contain a password.

### Requirement 2: Legacy security stays for old hosts, hardened

**Objective:** As a user whose old host refuses TLS and NLA, I want a clearly marked Legacy mode that still connects but does not hand my password to an unknown machine, so that compatibility with old systems is not a way to steal credentials.

#### Acceptance Criteria

1. The Security setting shall keep Legacy as a choice the user makes per host, and 1-1 shall never select Legacy by itself nor fall back to it when a TLS connection fails.
2. When 1-1 negotiates a legacy session, 1-1 shall offer 128-bit encryption only.
3. If the server selects any other encryption strength or method, then 1-1 shall refuse the connection before a credential is sent and shall say which strength the server selected.
4. When the user reviews the identity of a host set to Legacy, 1-1 shall show the fingerprint of the key the server presents for the legacy exchange, marked as a legacy key, together with the key's size.
5. When the user confirms a reviewed legacy key, 1-1 shall save it as the confirmed identity of that address, in the same way as a TLS identity.
6. An identity confirmed for a TLS key shall not be accepted for a legacy session, and an identity confirmed for a legacy key shall not be accepted for a TLS session.
7. Where a legacy key is confirmed for the address and the server presents that key, 1-1 shall send the password for the sign-in, as it does today.
8. Where no legacy key is confirmed for the address, 1-1 shall connect without sending any password, saved or entered at connect, so that the user signs in on the host's own screen.
9. If the server presents a legacy key other than the confirmed one, then 1-1 shall refuse the connection before a credential is sent and shall treat it as an identity that changed (Requirement 1, criteria 4, 5, 8, 9 and 10).
10. While a legacy session is connected, 1-1 shall show a marker on that session that says the encryption is weak and whether the host's identity is confirmed, and the marker shall stay visible whatever chrome the user has hidden.
11. Where a legacy session connected without a confirmed key, the marker shall also say that no password was sent and why.
12. While a host's Security setting is Legacy, 1-1 shall not attach a shared folder to its sessions, as today.

### Requirement 3: The app window runs under a restrictive policy and cannot read saved passwords

**Objective:** As a user of the desktop app, I want the window to load only the app's own code and to have no way to read my saved passwords, so that injected content or a compromised frontend package cannot take them.

#### Acceptance Criteria

1. The app window shall run under a content security policy that allows scripts, styles, fonts and images from the app's own bundle only, plus images the app itself produces as inline data.
2. The policy shall allow the window to exchange data with the app's own backend only, and shall forbid embedding the window's pages in other pages, plugins and form submissions.
3. While the policy is in force, every screen and function of the released app shall work as before, and normal use shall produce no policy violation.
4. A development build shall run under a policy that differs from the released one only by what the development server needs.
5. The 1-1 backend shall offer the window no operation that returns a saved password; the window can ask only whether a password is saved.

### Requirement 4: A shared folder is the only place the remote host can reach

**Objective:** As a user who shares one local folder, I want the remote host to reach that folder and nothing else, so that a hostile or compromised host cannot read, change or probe other files on my machine.

#### Acceptance Criteria

1. When the remote host names a path in a shared folder to open, create, list, rename or as the target of a rename, 1-1 shall resolve that path inside the shared folder only.
2. If a path is rooted, names a drive or device, or holds a `.` or `..` part, then 1-1 shall refuse the request without opening, reading the attributes of or testing the existence of anything outside the shared folder.
3. If a part of a path inside the shared folder is a link or a mount that leads elsewhere, including one put there after the session began, then 1-1 shall refuse the request without following it.
4. 1-1 shall give the same answer to a refused path whatever exists at the place the path would have named outside the shared folder.
5. When the remote host writes a path with forward slashes as separators, 1-1 shall treat them as separators and apply criteria 1 to 4, as today.

### Requirement 5: Sizes and device numbers a server announces are bounded

**Objective:** As a user, I want a hostile or faulty host to be unable to make 1-1 reserve huge amounts of memory or wear out a shared folder, so that a bad host cannot freeze or crash the client.

#### Acceptance Criteria

1. If the server announces a desktop wider or higher than 8192 pixels, or with a width or height of zero, at connect, at reconnect or when it reactivates the session, then 1-1 shall end the session with an error that names the announced size.
2. 1-1 shall decide criterion 1 before it reserves memory for a desktop of the announced size.
3. If a session ends under criterion 1, then 1-1 shall not reconnect by itself.
4. Where the announced desktop is within the bound, 1-1 shall behave as today.
5. 1-1 shall size the placeholder picture of a session from a width and height within the same bound, whatever display size is saved or requested for the host.
6. When the remote host sends a drive request for a device 1-1 did not announce, 1-1 shall answer it with an error reply and shall do no file work for it.
7. While the remote host repeats such requests, 1-1 shall keep serving requests for its shared folders at the same capacity and shall write at most one log line per session about them.

### Requirement 6: The accent colour is a colour and nothing else

**Objective:** As a user who imports a host from a file or a command line, I want a hostile accent colour to be dropped, so that imported data cannot make the app load outside content or change how the app looks beyond one colour.

#### Acceptance Criteria

1. When a host is created, changed, imported from an `.rdp` file, an SSH configuration or a host command line, or read from the saved library, 1-1 shall keep its accent colour only if it is a hexadecimal colour of the form `#rgb`, `#rrggbb` or `#rrggbbaa`, in either letter case.
2. If an accent colour has any other form, then 1-1 shall treat the host as having no accent colour and shall still create, change, import or load the host.
3. When the app shows a host's accent colour, the app shall apply the rule of criterion 1 to the value it received and shall show the default accent for any other value.
4. When the app writes a host as a command line, the app shall include the accent colour only if it passes the rule of criterion 1.
