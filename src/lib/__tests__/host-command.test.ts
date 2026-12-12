import { describe, expect, it } from 'vitest';
import type { ConnectionConfig } from '../../types';
import { DEFAULT_HOST_PROFILE } from '../host-profile';
import { hostCommand, parseHostCommand, splitCommand } from '../host-command';

const FINGERPRINT = 'SHA256:' + 'A'.repeat(42) + 'Q';

function host(overrides: Partial<ConnectionConfig> = {}): ConnectionConfig {
  return {
    id: 'h1', name: "Bob's build box", host: '10.0.0.51', port: 3390, username: 'dev', domain: 'LAB',
    colorAccent: '#ff8800', tags: ['agents', 'gpu box'], displayWidth: 2560, displayHeight: 1440,
    fontSmoothing: false, createdAt: '', updatedAt: '',
    hostProfile: {
      ...DEFAULT_HOST_PROFILE, scaling: 'custom', scalePercent: 150, savePassword: false,
      clipboardDirection: 'localToRemote', bulkCompression: 'rdp61', wallpaper: true, bottomBar: 'withToolbar',
      keyboardLayout: 0x407, keyboardKeys: 'physical', superAsCtrl: false, graphics: 'avc444',
    },
    ...overrides,
  };
}

/** What import should recreate: the saved fields without identity or timestamps. */
function saved(h: ConnectionConfig) {
  const rest: Record<string, unknown> = { ...h };
  for (const key of ['id', 'createdAt', 'updatedAt']) delete rest[key];
  return rest;
}

describe('host command line', () => {
  for (const windows of [true, false]) {
    it(`round-trips every setting through ${windows ? 'PowerShell' : 'a POSIX shell'} quoting`, () => {
      const original = host();
      const command = hostCommand(original, { windows, library: 'Lab hosts', fingerprint: FINGERPRINT });
      expect(command.startsWith(windows ? '1-1.exe import ' : '1-1 import ')).toBe(true);
      expect(command).not.toContain('--password ');
      const parsed = parseHostCommand(splitCommand(command).slice(1));
      expect(parsed.ok).toBe(true);
      if (!parsed.ok) return;
      expect(parsed.value.library).toBe('Lab hosts');
      expect(parsed.value.fingerprint).toBe(FINGERPRINT);
      expect(parsed.value.input).toEqual(saved(original));
    });
  }

  it('writes a fixed keyboard layout as a Windows layout ID and reads the named choices', () => {
    expect(hostCommand(host(), { windows: false })).toContain('--keyboard-layout 00000407 ');
    const parse = (value: string) => parseHostCommand(['import', '--name', 'B', '--host', 'b', '--keyboard-layout', value]);
    const layout = (value: string) => {
      const parsed = parse(value);
      return parsed.ok ? parsed.value.input.hostProfile?.keyboardLayout : parsed.error;
    };
    expect(layout('serverDefault')).toBe('serverDefault');
    expect(layout('00020409')).toBe(0x20409);
    expect(layout('qwerty')).toContain('Windows layout ID');
  });

  it('writes and reads each graphics choice as --graphics', () => {
    expect(hostCommand(host(), { windows: false })).toMatch(/--graphics avc444( |$)/);
    for (const value of ['automatic', 'avc420', 'avc444', 'remotefx'] as const) {
      const parsed = parseHostCommand(['import', '--name', 'B', '--host', 'b', '--graphics', value]);
      expect(parsed.ok && parsed.value.input.hostProfile?.graphics).toBe(value);
    }
    const missing = parseHostCommand(['import', '--name', 'B', '--host', 'b']);
    expect(missing.ok && missing.value.input.hostProfile?.graphics).toBe('automatic');
  });

  it('names every host setting as its own flag', () => {
    const command = hostCommand(host(), { windows: false });
    for (const key of Object.keys(DEFAULT_HOST_PROFILE)) {
      expect(command).toContain(`--${key.replace(/[A-Z]/g, (c) => `-${c.toLowerCase()}`)} `);
    }
    expect(command).not.toContain('--fingerprint');
    expect(command).not.toContain('--add-to-lib');
  });

  it('defaults what a short command leaves out', () => {
    const parsed = parseHostCommand(['import', '--name', 'Box', '--host', 'box.lan']);
    expect(parsed).toEqual({
      ok: true,
      value: {
        input: {
          name: 'Box', host: 'box.lan', port: 3389, username: '', domain: '', colorAccent: null, tags: [],
          displayWidth: null, displayHeight: null, fontSmoothing: true, hostProfile: DEFAULT_HOST_PROFILE,
        },
        library: null,
        fingerprint: null,
      },
    });
  });

  it('refuses a command that would save a half-configured host', () => {
    const cases: [string[], RegExp][] = [
      [['connect', '--host', 'x'], /import command/],
      [['import', '--host', 'x'], /--name is required/],
      [['import', '--name', 'x'], /--host is required/],
      [['import', '--name', 'x', '--host', 'y', '--scaling', 'huge'], /--scaling takes one of/],
      [['import', '--name', 'x', '--host', 'y', '--wallpaper', 'maybe'], /true or false/],
      [['import', '--name', 'x', '--host', 'y', '--graphics', 'h264'], /--graphics takes one of: automatic, avc420, avc444, remotefx/],
      [['import', '--name', 'x', '--host', 'y', '--port', '70000'], /1 to 65535/],
      [['import', '--name', 'x', '--host', 'y', '--display-width', '800'], /go together/],
      [['import', '--name', 'x', '--host', 'y', '--password', 'secret'], /Unknown option --password/],
      [['import', '--name', 'x', '--host', 'y', '--fingerprint', 'abc'], /SHA256/],
      [['import', '--name', 'x', '--host'], /needs a value/],
    ];
    for (const [args, error] of cases) {
      const parsed = parseHostCommand(args);
      expect(parsed.ok, args.join(' ')).toBe(false);
      if (!parsed.ok) expect(parsed.error).toMatch(error);
    }
  });

  it('writes and reads valid #rgb, #rrggbb, and #rrggbbaa accents in either case', () => {
    const accepted = [
      '#abc',
      '#ABC',
      '#aBc',
      '#ff8800',
      '#FF8800',
      '#aB12cD',
      '#11223344',
      '#AABBCCDD',
      '#12ab34EF',
    ];
    for (const accent of accepted) {
      const command = hostCommand(host({ colorAccent: accent }), { windows: false });
      expect(command, accent).toContain(`--color-accent '${accent}'`);
      const parsed = parseHostCommand(splitCommand(command).slice(1));
      expect(parsed.ok, accent).toBe(true);
      if (parsed.ok) expect(parsed.value.input.colorAccent).toBe(accent);
    }
  });

  it('omits --color-accent when writing a host with an invalid accent', () => {
    const refused = [
      'url(https://evil.example/x)',
      'url(https://example.test/x)',
      'red',
      '#fff; background: url(x)',
      'ff0000',
      '#12',
      '#1234',
      '#12345',
      '#1234567',
      '#123456789',
      '#zzzzzz',
      '#gggggg',
      ' #ff0000 ',
      '#ff0000 ',
      '',
      '#',
      '#ff0000\n',
    ];
    for (const bad of refused) {
      for (const windows of [false, true]) {
        const command = hostCommand(host({ colorAccent: bad }), { windows });
        expect(command, `${windows ? 'win' : 'posix'} ${JSON.stringify(bad)}`).not.toContain('--color-accent');
      }
    }
    expect(hostCommand(host({ colorAccent: null }), { windows: false })).not.toContain('--color-accent');
  });

  it('reads a command line with an invalid --color-accent as no accent without failing the host', () => {
    const refused = [
      'url(https://evil.example/x)',
      'url(https://example.test/x)',
      'red',
      '#fff; background: url(x)',
      'ff0000',
      '#12',
      '#1234',
      '#12345',
      '#1234567',
      '#123456789',
      '#zzzzzz',
      '#gggggg',
      ' #ff0000 ',
      '#ff0000 ',
      '',
      '#',
      '#ff0000\n',
    ];
    for (const bad of refused) {
      const parsed = parseHostCommand([
        'import',
        '--name', 'Box',
        '--host', 'box.lan',
        '--port', '3390',
        '--color-accent', bad,
        '--tag', 'prod',
      ]);
      expect(parsed.ok, JSON.stringify(bad)).toBe(true);
      if (!parsed.ok) continue;
      expect(parsed.value.input.colorAccent, JSON.stringify(bad)).toBeNull();
      expect(parsed.value.input.name).toBe('Box');
      expect(parsed.value.input.host).toBe('box.lan');
      expect(parsed.value.input.port).toBe(3390);
      expect(parsed.value.input.tags).toEqual(['prod']);
    }
  });
});
