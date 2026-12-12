import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, expect, it } from 'vitest';
import { StatusBar } from './StatusBar';
import { useConnectionStore } from '../../stores/connectionStore';
import { useSettingsStore } from '../../stores/settingsStore';
import { useSessionChrome } from '../../stores/sessionChromeStore';
import { DEFAULT_HOST_PROFILE } from '../../lib/host-profile';
import { useSessionStore } from '../../stores/sessionStore';
import type { SessionInfo } from '../../types';

const original = useSettingsStore.getInitialState().settings;
afterEach(() => {
  useSettingsStore.getInitialState().settings = original;
  useConnectionStore.getInitialState().connections = [];
  useSessionStore.getInitialState().sessions = new Map();
  useSessionStore.getInitialState().activeSessionId = null;
  useSessionChrome.getInitialState().visible = false;
});

it('shows the selected desktop’s confirmed control, image age and unavailable reason inside the status row', () => {
  const first: SessionInfo = {
    id: 'one', connectionId: 'host-one', connectionName: 'Host one', host: 'one.invalid', status: 'connected',
    fps: 0, latency: 0, bandwidth: 0, width: 640, height: 480, reconnectAttempts: 0, maxReconnectAttempts: 5,
    displayPauseAvailable: true, displayPaused: true, idlePreviewState: 'off', idlePreviewUpdatedAt: null,
  };
  const second = { ...first, id: 'two', displayPaused: false, displayPauseAvailable: false,
    displayPauseUnavailableReason: 'Server declined display suppression.' };
  useSessionStore.getInitialState().sessions = new Map([['one', first], ['two', second]]);
  useSessionStore.getInitialState().activeSessionId = 'two';
  const render = (path: string) => renderToStaticMarkup(createElement(MemoryRouter, { initialEntries: [path] }, createElement(StatusBar)));
  expect(render('/session/one')).toContain('Resume live');
  expect(render('/session/one')).toContain('Last update unknown');
  expect(render('/session/two')).toContain('aria-disabled="true"');
  expect(render('/session/two')).toContain('Server declined display suppression.');
  expect(render('/session/two')).not.toContain('Resume live');
  expect(render('/')).not.toContain('Pause display');
  first.displayPaused = false;
  expect(render('/session/one')).toContain('Pause display');
  expect(render('/session/one')).not.toContain('Last update unknown');
});

it('shows the bar with the top toolbar for a host that chose it, and as a row everywhere else', () => {
  const build = { id: 'opaque-id', name: 'Build host', host: 'build.example',
    port: 3389, username: '', domain: '', colorAccent: null, tags: [], displayWidth: null,
    displayHeight: null, fontSmoothing: true, createdAt: '', updatedAt: '' };
  useConnectionStore.getInitialState().connections = [{ ...build, hostProfile: { ...DEFAULT_HOST_PROFILE, bottomBar: 'withToolbar' } }];
  const render = (path: string) => renderToStaticMarkup(createElement(MemoryRouter, { initialEntries: [path] }, createElement(StatusBar)));
  const pending = render('/session/opaque-id');
  expect(pending).toContain('data-status-bar-mode="with-toolbar"');
  // An overlay line: it never takes a layout row from the desktop.
  expect(pending).toContain('fixed inset-x-0 bottom-0');
  expect(pending).not.toMatch(/data-status-bar-mode="with-toolbar"[^>]*style=/);
  // Hidden until the pointer reaches the top edge and the toolbar shows.
  expect(pending).toContain('translate-y-full');
  expect(pending).not.toContain('aria-keyshortcuts');
  expect(pending).toContain('Keep shown');
  expect(pending).toContain('data-local-input="true"');
  useSessionChrome.getInitialState().visible = true;
  expect(render('/session/opaque-id')).toContain('translate-y-0');
  useSessionStore.getInitialState().sessions = new Map([['session-id', { id: 'session-id', connectionId: 'opaque-id',
    connectionName: '', host: '', status: 'connected', fps: 0, latency: 0, bandwidth: 0, width: 940, height: 736,
    reconnectAttempts: 0, maxReconnectAttempts: 5 }]]);
  useSessionStore.getInitialState().activeSessionId = 'session-id';
  expect(render('/session/session-id')).toContain('Connected to Build host - 940x736');
  for (const path of ['/', '/settings', '/session/stale']) {
    expect(render(path)).toContain('data-status-bar-mode="visible"');
    expect(render(path)).not.toContain('fixed inset-x-0');
  }
  useConnectionStore.getInitialState().connections = [{ ...build, hostProfile: { ...DEFAULT_HOST_PROFILE, bottomBar: 'always' } }];
  expect(render('/session/session-id')).toContain('data-status-bar-mode="visible"');
  expect(render('/session/session-id')).toContain('style="height:28px"');
  expect(render('/session/session-id')).toContain('>Hide</span>');
  expect(render('/')).not.toContain('>Hide</span>');
});

it('shows legacy security status beside KeyboardStatus for an active legacy session and nothing for TLS or non-session routes', () => {
  const decodeHtml = (html: string) => html.replaceAll('&#x27;', "'");
  const base: SessionInfo = {
    id: 'base',
    connectionId: 'host-base',
    connectionName: 'Host',
    host: 'host.invalid',
    status: 'connected',
    fps: 0,
    latency: 0,
    bandwidth: 0,
    width: 1280,
    height: 720,
    reconnectAttempts: 0,
    maxReconnectAttempts: 5,
    keyboard: { klid: 0x0409, short: 'US', name: 'US', source: 'detected', local: 'US' },
  };
  const confirmed: SessionInfo = {
    ...base,
    id: 'legacy-confirmed',
    connectionId: 'host-confirmed',
    security: { mode: 'legacy', identity: 'confirmed' },
  };
  const unconfirmed: SessionInfo = {
    ...base,
    id: 'legacy-unconfirmed',
    connectionId: 'host-unconfirmed',
    security: { mode: 'legacy', identity: 'unconfirmed' },
  };
  const tls: SessionInfo = {
    ...base,
    id: 'tls-session',
    connectionId: 'host-tls',
    security: { mode: 'tls' },
  };
  const disconnectedLegacy: SessionInfo = {
    ...base,
    id: 'legacy-reconnecting',
    connectionId: 'host-reconnecting',
    status: 'reconnecting',
    security: { mode: 'legacy', identity: 'unconfirmed' },
  };

  useSessionStore.getInitialState().sessions = new Map([
    [confirmed.id, confirmed],
    [unconfirmed.id, unconfirmed],
    [tls.id, tls],
    [disconnectedLegacy.id, disconnectedLegacy],
  ]);
  useSessionStore.getInitialState().activeSessionId = confirmed.id;

  const render = (path: string) =>
    decodeHtml(
      renderToStaticMarkup(
        createElement(MemoryRouter, { initialEntries: [path] }, createElement(StatusBar)),
      ),
    );

  const confirmedHtml = render('/session/legacy-confirmed');
  expect(confirmedHtml).toContain('role="status"');
  expect(confirmedHtml).toContain('Legacy security, weak encryption. Host identity confirmed.');
  expect(confirmedHtml).toContain('aria-label="Keyboard layout: US, the local layout"');
  expect(confirmedHtml.indexOf('Legacy security, weak encryption. Host identity confirmed.')).toBeLessThan(
    confirmedHtml.indexOf('aria-label="Keyboard layout: US, the local layout"'),
  );
  expect(confirmedHtml).not.toContain('no password was sent');

  useSessionStore.getInitialState().activeSessionId = unconfirmed.id;
  const unconfirmedHtml = render('/session/legacy-unconfirmed');
  expect(unconfirmedHtml).toContain(
    "Legacy security, weak encryption. Host identity not confirmed: no password was sent. Review the host's identity to sign in automatically.",
  );

  // TLS, non-connected, and non-session routes show no legacy marker text.
  useSessionStore.getInitialState().activeSessionId = confirmed.id;
  for (const path of ['/session/tls-session', '/session/legacy-reconnecting', '/', '/settings', '/session/stale']) {
    const html = render(path);
    expect(html, path).not.toContain('Legacy security, weak encryption');
    expect(html, path).not.toContain('Host identity');
  }
});
