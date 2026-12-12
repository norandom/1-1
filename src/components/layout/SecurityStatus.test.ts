import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, describe, expect, it } from 'vitest';
import { SecurityStatus } from './SecurityStatus';
import { useSessionStore } from '../../stores/sessionStore';
import type { SessionInfo, SessionSecurity } from '../../types';

const CONFIRMED_TEXT = 'Legacy security, weak encryption. Host identity confirmed.';
const UNCONFIRMED_TEXT =
  "Legacy security, weak encryption. Host identity not confirmed: no password was sent. Review the host's identity to sign in automatically.";

const decodeHtml = (html: string) => html.replaceAll('&#x27;', "'");

function makeSession(
  id: string,
  security?: SessionSecurity | null,
  status: SessionInfo['status'] = 'connected',
): SessionInfo {
  return {
    id,
    connectionId: `conn-${id}`,
    connectionName: `Host ${id}`,
    host: `${id}.invalid`,
    status,
    fps: 0,
    latency: 0,
    bandwidth: 0,
    width: 1280,
    height: 720,
    reconnectAttempts: 0,
    maxReconnectAttempts: 5,
    security,
  };
}

afterEach(() => {
  useSessionStore.getInitialState().sessions = new Map();
  useSessionStore.getInitialState().activeSessionId = null;
  useSessionStore.setState({ sessions: new Map(), activeSessionId: null });
});

describe('SecurityStatus (security-hardening 2.10, 2.11)', () => {
  it('renders the confirmed legacy text for an active connected legacy session with a confirmed host identity', () => {
    const legacy = makeSession('legacy-ok', { mode: 'legacy', identity: 'confirmed' });
    useSessionStore.getInitialState().sessions = new Map([[legacy.id, legacy]]);
    useSessionStore.getInitialState().activeSessionId = legacy.id;

    const routed = decodeHtml(
      renderToStaticMarkup(
        createElement(MemoryRouter, { initialEntries: ['/session/legacy-ok'] }, createElement(SecurityStatus)),
      ),
    );
    expect(routed).toContain(CONFIRMED_TEXT);
    expect(routed).not.toContain('no password was sent');

    const standalone = decodeHtml(renderToStaticMarkup(createElement(SecurityStatus)));
    expect(standalone).toContain(CONFIRMED_TEXT);
  });

  it('renders the unconfirmed legacy text explaining no password was sent and how to confirm identity', () => {
    const legacy = makeSession('legacy-unconfirmed', { mode: 'legacy', identity: 'unconfirmed' });
    useSessionStore.getInitialState().sessions = new Map([[legacy.id, legacy]]);
    useSessionStore.getInitialState().activeSessionId = legacy.id;

    const routed = decodeHtml(
      renderToStaticMarkup(
        createElement(
          MemoryRouter,
          { initialEntries: ['/session/legacy-unconfirmed'] },
          createElement(SecurityStatus),
        ),
      ),
    );
    expect(routed).toContain(UNCONFIRMED_TEXT);

    const standalone = decodeHtml(renderToStaticMarkup(createElement(SecurityStatus)));
    expect(standalone).toContain(UNCONFIRMED_TEXT);
  });

  it('renders nothing for a TLS session, unset security, or a non-connected legacy session', () => {
    const tls = makeSession('tls-one', { mode: 'tls' });
    const unknown = makeSession('unset-one', null);
    const reconnecting = makeSession('reconnecting-legacy', { mode: 'legacy', identity: 'unconfirmed' }, 'reconnecting');
    const error = makeSession('error-legacy', { mode: 'legacy', identity: 'confirmed' }, 'error');

    useSessionStore.getInitialState().sessions = new Map([
      [tls.id, tls],
      [unknown.id, unknown],
      [reconnecting.id, reconnecting],
      [error.id, error],
    ]);

    for (const id of [tls.id, unknown.id, reconnecting.id, error.id]) {
      useSessionStore.getInitialState().activeSessionId = id;
      expect(
        renderToStaticMarkup(
          createElement(MemoryRouter, { initialEntries: [`/session/${id}`] }, createElement(SecurityStatus)),
        ),
      ).toBe('');
      expect(renderToStaticMarkup(createElement(SecurityStatus))).toBe('');
    }
  });

  it('follows the viewed /session/:id route and renders nothing on non-session or stale routes', () => {
    const legacy = makeSession('legacy-one', { mode: 'legacy', identity: 'confirmed' });
    const tls = makeSession('tls-one', { mode: 'tls' });
    useSessionStore.getInitialState().sessions = new Map([
      [legacy.id, legacy],
      [tls.id, tls],
    ]);
    useSessionStore.getInitialState().activeSessionId = legacy.id;

    const render = (path: string) =>
      decodeHtml(
        renderToStaticMarkup(
          createElement(MemoryRouter, { initialEntries: [path] }, createElement(SecurityStatus)),
        ),
      );

    expect(render('/session/legacy-one')).toContain(CONFIRMED_TEXT);
    expect(render('/session/tls-one')).toBe('');
    expect(render('/')).toBe('');
    expect(render('/settings')).toBe('');
    expect(render('/session/stale')).toBe('');
  });

  it('accepts an explicit session prop directly', () => {
    const legacy = makeSession('prop-legacy', { mode: 'legacy', identity: 'unconfirmed' });
    const tls = makeSession('prop-tls', { mode: 'tls' });
    expect(
      decodeHtml(renderToStaticMarkup(createElement(SecurityStatus, { session: legacy }))),
    ).toContain(UNCONFIRMED_TEXT);
    expect(renderToStaticMarkup(createElement(SecurityStatus, { session: tls }))).toBe('');
    expect(renderToStaticMarkup(createElement(SecurityStatus, { session: null }))).toBe('');
  });
});
