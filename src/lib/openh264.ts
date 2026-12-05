import type { OpenH264Status } from './tauri';

/**
 * The app settings' H.264 decoder row (spec rdp-terminal-graphics,
 * requirement 5): Cisco's OpenH264, downloaded only after the user
 * confirms a dialog that names the source and size.
 */

/** Cisco's binary licence requires this text where the user controls the library. */
export const CISCO_ATTRIBUTION = 'OpenH264 Video Codec provided by Cisco Systems, Inc.';

export function openH264StateLabel(status: OpenH264Status | null): string {
  if (!status) return 'Checking…';
  switch (status.state) {
    case 'unavailable':
      return 'Unavailable on this platform';
    case 'notInstalled':
      return 'Not installed';
    case 'installed':
      return `Installed (OpenH264 ${status.release})`;
    case 'mismatch':
      return `The file does not match OpenH264 ${status.release} and is not used`;
  }
}

/** A file that fails the checksum is removed first; then the download is offered again. */
export function openH264Actions(status: OpenH264Status | null): { download: boolean; remove: boolean } {
  return {
    download: status?.state === 'notInstalled',
    remove: status?.state === 'installed' || status?.state === 'mismatch',
  };
}

export function approximateSize(bytes: number): string {
  if (bytes >= 1_000_000) return `about ${(bytes / 1_000_000).toFixed(1)} MB`;
  return `about ${Math.max(10, Math.round(bytes / 10_000) * 10)} KB`;
}

export function openH264DownloadConfirmation(
  status: Extract<OpenH264Status, { state: 'notInstalled' }>,
): { title: string; lines: string[] } {
  return {
    title: 'Download the H.264 decoder from Cisco?',
    lines: [
      `1-1 downloads Cisco's OpenH264 ${status.release} from ${status.host} (${approximateSize(status.downloadBytes)}).`,
      'It checks the file against a pinned SHA-256 checksum and keeps it in the app data folder.',
      "Cisco's H.264 patent licence covers only Cisco's own file, so 1-1 does not ship it.",
    ],
  };
}
