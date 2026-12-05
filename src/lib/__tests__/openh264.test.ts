import { beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { openh264Download, openh264Remove, openh264Status, type OpenH264Status } from '../tauri';
import {
  CISCO_ATTRIBUTION,
  approximateSize,
  openH264Actions,
  openH264DownloadConfirmation,
  openH264StateLabel,
} from '../openh264';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
const invokeMock = vi.mocked(invoke);
beforeEach(() => invokeMock.mockReset());

// The JSON shapes of the Rust status test (`not_installed_names_the_source_and_size`).
const notInstalled: OpenH264Status = {
  state: 'notInstalled',
  release: '2.7.0',
  host: 'ciscobinary.openh264.org',
  url: 'https://ciscobinary.openh264.org/libopenh264-2.7.0-linux64.8.so.bz2',
  downloadBytes: 628667,
};
const installed: OpenH264Status = { state: 'installed', release: '2.7.0', path: '/data/openh264/2.7.0/lib.so' };
const mismatch: OpenH264Status = { state: 'mismatch', release: '2.7.0', path: '/data/openh264/2.7.0/lib.so' };
const unavailable: OpenH264Status = { state: 'unavailable' };

describe('H.264 decoder row', () => {
  it('names each state', () => {
    expect([null, unavailable, notInstalled, installed, mismatch].map(openH264StateLabel)).toEqual([
      'Checking…',
      'Unavailable on this platform',
      'Not installed',
      'Installed (OpenH264 2.7.0)',
      'The file does not match OpenH264 2.7.0 and is not used',
    ]);
  });

  it('offers Download only when not installed and Remove only when a file is there', () => {
    expect([null, unavailable, notInstalled, installed, mismatch].map(openH264Actions)).toEqual([
      { download: false, remove: false },
      { download: false, remove: false },
      { download: true, remove: false },
      { download: false, remove: true },
      { download: false, remove: true },
    ]);
  });

  it('names Cisco, the host and the approximate size before downloading', () => {
    const confirmation = openH264DownloadConfirmation(notInstalled);
    expect(confirmation.title).toBe('Download the H.264 decoder from Cisco?');
    const text = confirmation.lines.join(' ');
    expect(text).toContain('Cisco');
    expect(text).toContain('ciscobinary.openh264.org');
    expect(text).toContain('about 630 KB');
    expect(text).toContain('OpenH264 2.7.0');
  });

  it('rounds sizes for people', () => {
    expect(approximateSize(452053)).toBe('about 450 KB');
    expect(approximateSize(1731128)).toBe('about 1.7 MB');
  });

  it('carries the text Cisco requires where the user controls the library', () => {
    expect(CISCO_ATTRIBUTION).toBe('OpenH264 Video Codec provided by Cisco Systems, Inc.');
  });
});

describe('OpenH264 commands', () => {
  it('invoke the three commands without arguments', async () => {
    invokeMock.mockResolvedValue(installed);
    await openh264Status();
    await openh264Download();
    await openh264Remove();
    expect(invokeMock.mock.calls).toEqual([['openh264_status'], ['openh264_download'], ['openh264_remove']]);
  });
});
