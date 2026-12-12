import type { ReportedLayout } from './lib/keyboard-status';
import type { PointerImage } from './lib/remote-cursor';
export interface ServerIdentityReview {
  selection: string;
  endpoint: string;
  kind: KeyKind;
  keyBits: number | null;
  previousFingerprint: string | null;
  observedFingerprint: string;
}

/** Folder access mode for a saved host's share (rdp-folder-sharing 3.2). */
export type ShareMode = 'readOnly' | 'readWrite';

export interface FolderShareGrant {
  endpoint: string;
  fingerprint: string;
  folder: string;
  shareName: string;
  mode: ShareMode;
}

/** The committed folder shares of one saved host. */
export interface FolderShareState {
  supported: boolean;
  /** In the order they were added; each is one drive on the remote. */
  folders: FolderShareGrant[];
  /** Why sharing is off although a grant may exist. */
  error: string | null;
}

/** A chosen folder awaiting confirmation, bound to the host and trusted key. */
export interface FolderShareDraft {
  selection: string;
  endpoint: string;
  fingerprint: string;
  folder: string;
  suggestedShareName: string;
}

export type CredentialCheckReason = 'timeout' | 'unknownHost' | 'hostChanged' | 'storeUnavailable'
  | 'keyringUnavailable' | 'unreachable' | 'negotiation' | 'untrustedPeer' | 'missingIdentity'
  | 'missingCredential' | 'authorizationDenied' | 'noServerConfirmation' | 'serverStatus'
  | 'interactiveSignInRequired' | 'authentication' | 'unsupportedAuthentication' | 'malformedResponse' | 'transportClosed';

export type CheckedCredential = { connectionId: string; revision: string } & (
  | { outcome: 'accepted' | 'rejected' }
  | { outcome: 'unableToVerify'; reason: CredentialCheckReason }
);

export interface HostProfile {
  idlePreview: boolean;
  clipboardDirection: 'off' | 'bidirectional' | 'localToRemote' | 'remoteToLocal';
  colorDepth: '15' | '16' | '24' | '32';
  bulkCompression: 'off' | 'rdp4' | 'rdp5' | 'rdp6' | 'rdp61';
  displayMode: 'fit' | 'native';
  resizeMode: 'dynamic' | 'fixed';
  wallpaper: boolean;
  fullWindowDrag: boolean;
  menuAnimations: boolean;
  themes: boolean;
  cursorShadow: boolean;
  cursorBlinking: boolean;
  desktopComposition: boolean;
  networkHint: 'lan' | 'wan' | 'broadbandHigh' | 'broadbandLow' | 'satellite' | 'modem';
  /** A status row below the desktop, or an overlay shown with the top toolbar. */
  bottomBar: 'always' | 'withToolbar';
  /** Automatic follows this display's density; Off is 100%; Custom uses scalePercent; Low resolution enlarges locally. */
  scaling: 'automatic' | 'off' | 'custom' | 'lowResolution';
  /** The remote scale in percent when scaling is 'custom'. */
  scalePercent: number;
  /** Keep the password in the system keychain; otherwise it is asked at connect. */
  savePassword: boolean;
  /** How shared-folder file data shares the connection with input and frames. */
  transferPace: 'responsive' | 'balanced' | 'fastest';
  /** Layout reported at connect: the detected local one, none, or a fixed Windows layout ID (KLID). */
  keyboardLayout: 'automatic' | 'serverDefault' | number;
  /** Automatic: printable characters as Unicode, the rest as keys. Physical: every key as a scancode. */
  keyboardKeys: 'automatic' | 'physical';
  /** Super chords reach the remote as Ctrl chords; Super alone stays the Windows key. */
  superAsCtrl: boolean;
  /** Automatic is TLS with NLA where offered; Legacy is 128-bit RC4 for hosts that refuse both, with confirmable legacy RSA key pinning (no password is sent until the key is confirmed). */
  security: 'automatic' | 'legacy';
  /** Codecs offered at connect: Automatic (no H.264), H.264 AVC420 or AVC444 (need OpenH264), or RemoteFX without the graphics pipeline. */
  graphics: 'automatic' | 'avc420' | 'avc444' | 'remotefx';
}

// Task 6.6 (Req 10.1/10.19): `libraryId`/`folderId`/`mock` mirror the v2
// Rust `ConnectionConfig` serde shape. They are optional here because this
// interface doubles as the create/update payload base (the Rust
// `ConnectionInput` serde-defaults them), so v1-era callers stay valid;
// every READ from the backend always includes all three.
export interface ConnectionConfig {
  id: string;
  name: string;
  host: string;
  port: number;
  username: string;
  domain: string;
  password?: string;
  colorAccent: string | null;
  tags: string[];
  displayWidth: number | null;
  displayHeight: number | null;
  fontSmoothing: boolean;
  hostProfile?: HostProfile;
  createdAt: string;
  updatedAt: string;
  lastConnectedAt?: string;
  libraryId?: string;
  folderId?: string | null;
  mock?: boolean;
}

// Legacy create payloads may omit the preference; Rust defaults it to true.
export type ConnectionInput = Omit<ConnectionConfig, 'id' | 'createdAt' | 'updatedAt' | 'fontSmoothing'> & {
  fontSmoothing?: boolean;
};

export type SessionStatus =
  | 'disconnected'
  | 'connecting'
  | 'connected'
  | 'reconnecting'
  | 'error';

export interface SessionInfo {
  idlePreviewState?: 'off' | 'unsupported' | 'live' | 'suppressed' | 'preview';
  idlePreviewUpdatedAt?: string | null;
  displayPaused?: boolean;
  displayPauseAvailable?: boolean;
  displayPauseUnavailableReason?: string | null;
  /** TCP payload I/O below TLS; excludes IP/TCP headers and retransmissions. */
  network?: NetworkMetrics | null;
  graphics?: GraphicsObservation;
  displayStalled?: boolean;
  /** The remote desktop supplies the pointer image or requests an invisible pointer. */
  hideLocalCursor?: boolean;
  /** The remote pointer shape shown as the local cursor; absent: the default arrow. */
  pointer?: PointerImage | null;
  /** The keyboard layout the connection reported (spec rdp-keyboard-layout). */
  keyboard?: ReportedLayout | null;
  /** The server did not announce Unicode keyboard events: characters go as keys. */
  charactersUnsupported?: boolean;
  id: string;
  connectionId: string;
  connectionName: string;
  host: string;
  status: SessionStatus;
  fps: number;
  latency: number;
  bandwidth: number;
  width: number;
  height: number;
  connectedAt?: string;
  reconnectAttempts: number;
  maxReconnectAttempts: number;
  lastError?: string | null;
  /** What each of this connection's shared folders achieved, from protocol evidence. */
  folderShares?: FolderShareStatus[];
  /** How the active session protects its connection (TLS or hardened Legacy). */
  security?: SessionSecurity | null;
  /** Why the connection attempt refused the server's identity. */
  identityRefusal?: IdentityRefusal | null;
}

/** Mirrors `rdp::peer_identity::KeyKind`, serialized in kebab-case. */
export type KeyKind = 'tls-spki' | 'legacy-rsa';

/** Mirrors `rdp::peer_identity::IdentityRefusal`, tagged by `cause` in camelCase. */
export type IdentityRefusal =
  | { cause: 'unconfirmed'; endpoint: string; kind: KeyKind; observedFingerprint: string }
  | {
      cause: 'changed';
      endpoint: string;
      kind: KeyKind;
      observedFingerprint: string | null;
      confirmedFingerprint: string | null;
    }
  | { cause: 'storeUnreadable'; endpoint: string };

/** Mirrors `rdp::session::SessionSecurity`, tagged by `mode` in camelCase. */
export type SessionSecurity =
  | { mode: 'tls' }
  | { mode: 'legacy'; identity: 'confirmed' | 'unconfirmed' };

/** Mirrors `rdp::folder_share::status::ShareStatus`. */
export type FolderShareStatus = (
  | { state: 'off' }
  | { state: 'unsupported' | 'unverified' | 'folderUnavailable' | 'unknown'; reason: string }
  | { state: 'negotiating' | 'offered' | 'accepted' | 'accessObserved' | 'ended' }
  | { state: 'refused'; status: string }
) & {
  name?: string | null;
  readOnly?: boolean | null;
  lastFailure?: { operation: string; status: string; description: string } | null;
};

export interface NetworkMetrics {
  rxBytes: number;
  txBytes: number;
  rxBytesPerSecond: number;
  txBytesPerSecond: number;
}

/** Mirrors `rdp::codec_policy::GraphicsObservation`: the session's graphics details. */
export interface GraphicsObservation {
  channels: string[];
  codecs: string[];
  /** The choice in force: the host's Graphics setting, or automatic when H.264 could not be offered. */
  choice?: HostProfile['graphics'] | null;
  /** The H.264 decoder in use, for a host set to H.264. */
  decoder?: string | null;
  /** Why a host set to H.264 is offered no H.264 on this connection. */
  h264NotOffered?: string | null;
  /** How the H.264 pictures reach the screen; absent without H.264 in force. */
  picturePath?: PicturePath | null;
  /** Why that path was chosen. */
  picturePathReason?: string | null;
}

/** Mirrors `renderer::picture::PicturePath`, serialized in camelCase. */
export type PicturePath = 'noCopy' | 'gpuConversion' | 'cpuConversion';

/** Rust's externally tagged SessionState::Error carries its message. */
export type SessionInfoWire = Omit<SessionInfo, 'status' | 'connectedAt'> & {
  status: Exclude<SessionStatus, 'error'> | { error: string };
  connectedAt: string | null;
};

export interface AppSettings {
  theme: 'system' | 'light' | 'dark';
  defaultPort: number;
  autoReconnect: boolean;
  showPerformanceHud: boolean;
  sidebarCollapsed: boolean;
  /** Hidden behind a thin strip at the left edge; overrides the rail. */
  sidebarHidden: boolean;
  /** Expanded sidebar width in CSS pixels (200-480). */
  sidebarWidth: number;
  defaultResolution: string;
  colorDepth: number;
  quality: number;
  reconnectTimeout: number;
  connectionTimeout: number;
  /** How the remote picture is shown; read at the next start. */
  renderer: 'auto' | 'native' | 'canvas';
}

export interface KeyEvent {
  keyCode: number;
  isDown: boolean;
}

// ── Library tree (task 6.4, Req 10.1/10.2/10.3/10.5) ────────────────
// Mirrors src-tauri/src/store/library.rs (camelCase serde).

export interface Library {
  id: string;
  name: string;
  createdAt: string;
  updatedAt: string;
}

export interface Folder {
  id: string;
  libraryId: string;
  parentId: string | null;
  name: string;
}

export interface ConnectionSummary {
  id: string;
  name: string;
  host: string;
  libraryId: string;
  folderId: string | null;
}

export type NodeKind = 'library' | 'folder' | 'connection';

export interface LibraryTree {
  libraries: Library[];
  folders: Folder[];
  connections: ConnectionSummary[];
}

// Exact removal/move outcome of a destructive tree operation (task 7.2,
// Req 10.16/10.18): each list's length is the count the confirmation UI
// must state; folder deletion never deletes connections, so
// deletedConnectionIds is empty there and movedConnectionIds carries the
// re-filed descendants (IDs unchanged).
export interface CascadedIds {
  deletedFolderIds: string[];
  deletedConnectionIds: string[];
  movedConnectionIds: string[];
}

// Exact outcome of a coordinated connection/library deletion (task 7.3,
// Req 1.5/10.17/10.18): the cascaded counts/IDs for the confirmation
// UI, the sessions this deletion stopped, and credentials whose keyring
// cleanup failed after a successful persist — orphans reported for an
// explicit retry, never treated as deleted connection records.
export interface DeletionReport {
  deleted: boolean;
  cascaded: CascadedIds;
  stoppedSessionIds: string[];
  orphanedCredentialIds: string[];
}

export type LibraryStoreStatus =
  | { status: 'ready' }
  | { status: 'writeBlocked'; reason: string; instructions: string };

export interface MouseEvent {
  x: number;
  y: number;
  button: number;
  eventType: 'move' | 'down' | 'up' | 'scroll';
  scrollDelta?: number;
}

// ── UX acceptance state vocabulary (task 8.1, Req 10.13/10.14/11.6/11.7) ──
// Pure type additions backing the pinned interaction states in
// `src/lib/ux-tree-states.ts` / `src/lib/ux-tab-states.ts` (the spec's
// ux-acceptance.md is their human-readable contract). They match the
// LibraryStore/main-panel contracts in design.md; no runtime behavior.

/** Identity of a sidebar tree node (design.md `LibraryStore` contract). */
export interface NodeId {
  kind: NodeKind;
  id: string;
}

/** Where the main panel lands after a navigation action (Req 10.5/11.5/11.6). */
export type MainPanelView =
  | { view: 'session'; sessionId: string }
  | { view: 'dashboard'; node: NodeId }
  | { view: 'start' };

/** Clipboard content is transient; image bytes are bounded base64 PNG. */
export type ClipboardPayload = string | { png: string };
