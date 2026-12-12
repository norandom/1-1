import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, expect, it } from 'vitest';
import App from '../../App';
import { DocumentTabs } from './DocumentTabs';
import { DEFAULT_HOST_PROFILE } from '../../lib/host-profile';
import { useConnectionStore } from '../../stores/connectionStore';
import { useSessionChrome } from '../../stores/sessionChromeStore';
import { useSessionStore } from '../../stores/sessionStore';
import { useSettingsStore } from '../../stores/settingsStore';
import type { ConnectionConfig, SessionInfo } from '../../types';

const originalSettings = useSettingsStore.getInitialState().settings;

afterEach(() => {
  useSettingsStore.getInitialState().settings = originalSettings;
  useConnectionStore.getInitialState().connections = [];
  useSessionStore.getInitialState().sessions = new Map();
  useSessionStore.getInitialState().activeSessionId = null;
  useSessionStore.setState({ sessions: new Map(), activeSessionId: null });
  useSessionChrome.getInitialState().visible = false;
});

it('offers Resume on the paused session tab only', () => {
  const active = { id: 'a', connectionId: 'host-a', status: 'connected', idlePreviewState: 'live' } as SessionInfo;
  const idle = { ...active, id: 'b', connectionId: 'host-b', idlePreviewState: 'suppressed' } as SessionInfo;
  useSessionStore.getInitialState().sessions = new Map([[active.id, active], [idle.id, idle]]);
  useConnectionStore.getInitialState().connections = [active, idle].map((s) => ({ id: s.connectionId, name: s.connectionId }) as ConnectionConfig);
  const render = (path: string) => renderToStaticMarkup(createElement(MemoryRouter, { initialEntries: [path] }, createElement(DocumentTabs)));
  expect(render('/session/b')).toContain('Resume live updates');
  expect(render('/session/a')).not.toContain('Resume live updates');
  expect(render('/')).not.toContain('Resume live updates');
});

it('reserves the real document strip before first connect, but not on empty dashboards or stale routes', () => {
  // SSR reads Zustand's initial snapshot; seed that snapshot explicitly.
  useConnectionStore.getInitialState().connections = [{ id: 'first', name: 'First host', host: 'test.invalid',
    port: 3389, username: '', domain: '', colorAccent: null, tags: [],
    displayWidth: null, displayHeight: null, fontSmoothing: true, createdAt: '', updatedAt: '' }];
  const render = (path: string) => renderToStaticMarkup(createElement(MemoryRouter, { initialEntries: [path] }, createElement(DocumentTabs)));
  expect(render('/session/first')).toContain('role="tablist"');
  expect(render('/session/first')).toContain('Connecting to First host');
  expect(render('/')).toBe('');
  expect(render('/session/missing')).toBe('');
});

it('shows the legacy security badge on connected legacy tabs only, never on TLS or non-connected tabs', () => {
  const decodeHtml = (html: string) => html.replaceAll('&#x27;', "'");
  const base = {
    fps: 0, latency: 0, bandwidth: 0, width: 1280, height: 720,
    reconnectAttempts: 0, maxReconnectAttempts: 5,
  };
  const legacyConfirmed: SessionInfo = {
    ...base, id: 's-legacy-ok', connectionId: 'c-legacy-ok', connectionName: 'Old Confirmed',
    host: 'old1.invalid', status: 'connected', security: { mode: 'legacy', identity: 'confirmed' },
  };
  const legacyUnconfirmed: SessionInfo = {
    ...base, id: 's-legacy-new', connectionId: 'c-legacy-new', connectionName: 'Old Unconfirmed',
    host: 'old2.invalid', status: 'connected', security: { mode: 'legacy', identity: 'unconfirmed' },
  };
  const tlsSession: SessionInfo = {
    ...base, id: 's-tls', connectionId: 'c-tls', connectionName: 'Modern TLS',
    host: 'tls.invalid', status: 'connected', security: { mode: 'tls' },
  };
  const unsetSession: SessionInfo = {
    ...base, id: 's-unset', connectionId: 'c-unset', connectionName: 'Unset Security',
    host: 'unset.invalid', status: 'connected', security: null,
  };
  const reconnectingLegacy: SessionInfo = {
    ...base, id: 's-reconn', connectionId: 'c-reconn', connectionName: 'Reconnecting Legacy',
    host: 'reconn.invalid', status: 'reconnecting', security: { mode: 'legacy', identity: 'unconfirmed' },
  };

  useConnectionStore.getInitialState().connections = [
    legacyConfirmed, legacyUnconfirmed, tlsSession, unsetSession, reconnectingLegacy,
  ].map((s) => ({
    id: s.connectionId, name: s.connectionName, host: s.host, port: 3389,
    username: '', domain: '', colorAccent: null, tags: [],
    displayWidth: null, displayHeight: null, fontSmoothing: true, createdAt: '', updatedAt: '',
  }));

  const renderTabs = (list: SessionInfo[], path: string) => {
    useSessionStore.getInitialState().sessions = new Map(list.map((s) => [s.id, s]));
    return decodeHtml(
      renderToStaticMarkup(createElement(MemoryRouter, { initialEntries: [path] }, createElement(DocumentTabs))),
    );
  };

  // TLS, unset security, and non-connected legacy sessions show no badge.
  for (const s of [tlsSession, unsetSession, reconnectingLegacy]) {
    const html = renderTabs([s], `/session/${s.id}`);
    expect(html, s.id).not.toContain('Legacy security: weak encryption');
  }

  // Confirmed and unconfirmed legacy sessions each show the badge with accessible name.
  const confirmedHtml = renderTabs([legacyConfirmed], '/session/s-legacy-ok');
  expect(confirmedHtml).toContain('role="img"');
  expect(confirmedHtml).toContain('aria-label="Legacy security: weak encryption"');
  expect(confirmedHtml).toContain('Legacy security, weak encryption. Host identity confirmed.');

  const unconfirmedHtml = renderTabs([legacyUnconfirmed], '/session/s-legacy-new');
  expect(unconfirmedHtml).toContain('role="img"');
  expect(unconfirmedHtml).toContain('aria-label="Legacy security: weak encryption"');
  expect(unconfirmedHtml).toContain(
    "Legacy security, weak encryption. Host identity not confirmed: no password was sent. Review the host's identity to sign in automatically.",
  );

  // Mixed strip: only the legacy tab gets the badge, even when viewing the TLS tab or `/`.
  const mixedOnTls = renderTabs([tlsSession, legacyUnconfirmed], '/session/s-tls');
  const badgeMatches = mixedOnTls.match(/aria-label="Legacy security: weak encryption"/g) ?? [];
  expect(badgeMatches).toHaveLength(1);
  const tlsTabIdx = mixedOnTls.indexOf('Modern TLS');
  const legacyTabIdx = mixedOnTls.indexOf('Old Unconfirmed');
  const badgeIdx = mixedOnTls.indexOf('aria-label="Legacy security: weak encryption"');
  expect(badgeIdx).toBeGreaterThan(legacyTabIdx);
  expect(tlsTabIdx).toBeLessThan(legacyTabIdx);

  const mixedOnDashboard = renderTabs([tlsSession, legacyUnconfirmed], '/');
  expect(mixedOnDashboard).toContain('aria-label="Legacy security: weak encryption"');
});

it('keeps the legacy badge rendered in App when the sidebar, top toolbar, and bottom bar are hidden', () => {
  const legacyConn: ConnectionConfig = {
    id: 'conn-legacy',
    name: 'Legacy Box',
    host: 'legacy.invalid',
    port: 3389,
    username: '',
    domain: '',
    colorAccent: null,
    tags: [],
    displayWidth: 1280,
    displayHeight: 720,
    fontSmoothing: true,
    createdAt: '',
    updatedAt: '',
    hostProfile: { ...DEFAULT_HOST_PROFILE, bottomBar: 'withToolbar' },
  };
  const legacySession: SessionInfo = {
    id: 'sess-legacy',
    connectionId: legacyConn.id,
    connectionName: legacyConn.name,
    host: legacyConn.host,
    status: 'connected',
    fps: 30,
    latency: 10,
    bandwidth: 0,
    width: 1280,
    height: 720,
    reconnectAttempts: 0,
    maxReconnectAttempts: 5,
    security: { mode: 'legacy', identity: 'unconfirmed' },
  };

  useSettingsStore.getInitialState().settings = { ...originalSettings, sidebarHidden: true };
  useSessionChrome.getInitialState().visible = false;
  useConnectionStore.getInitialState().connections = [legacyConn];
  useSessionStore.getInitialState().sessions = new Map([[legacySession.id, legacySession]]);
  useSessionStore.getInitialState().activeSessionId = legacySession.id;

  const html = renderToStaticMarkup(
    createElement(MemoryRouter, { initialEntries: ['/session/sess-legacy'] }, createElement(App)),
  );

  // Sidebar is hidden behind the thin reveal strip.
  expect(html).toContain('aria-label="Show sidebar"');
  expect(html).not.toContain('aria-label="Resize sidebar"');
  // Top toolbar is hidden.
  expect(html).not.toContain('Ctrl+Alt+Del');
  // Bottom bar is hidden as an offscreen overlay.
  expect(html).toContain('data-status-bar-mode="with-toolbar"');
  expect(html).toContain('translate-y-full');
  const statusBarIdx = html.indexOf('aria-label="Connection status bar"');
  expect(statusBarIdx).toBeGreaterThan(-1);
  expect(html.slice(statusBarIdx)).toContain('aria-hidden="true"');
  // DocumentTabs sits hoisted above the session viewport (so documentElement fullscreen keeps it) and shows the badge.
  const tablistIdx = html.indexOf('role="tablist"');
  const badgeIdx = html.indexOf('aria-label="Legacy security: weak encryption"');
  const viewportIdx = html.indexOf('data-rdp-session="sess-legacy"');
  expect(tablistIdx).toBeGreaterThan(-1);
  expect(badgeIdx).toBeGreaterThan(tablistIdx);
  expect(viewportIdx).toBeGreaterThan(badgeIdx);
  expect(html.slice(tablistIdx, viewportIdx)).toContain('role="img"');
});
