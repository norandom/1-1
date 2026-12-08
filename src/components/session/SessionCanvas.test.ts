import { createElement } from 'react';
import { describe, expect, it } from 'vitest';
import { renderToStaticMarkup } from 'react-dom/server';
import { SessionCanvas } from './SessionCanvas';

const render = (status: 'reconnecting' | 'connected', lastError: string | null) =>
  renderToStaticMarkup(createElement(SessionCanvas, {
    status,
    lastError,
    reconnectAttempts: 1,
    maxReconnectAttempts: 5,
    surfaceWidth: 64,
    surfaceHeight: 64,
    subscribeToFrames: () => () => {},
    onKeyDown: () => {},
    onKeyUp: () => {},
    onMouseMove: () => {},
    onMouseDown: () => {},
    onMouseUp: () => {},
    onWheel: () => {},
  }));

describe('the reconnect overlay', () => {
  // Spec rdp-h264-zero-copy, task 7.3: a session whose hardware H.264
  // decoder failed reconnects once without it, and says why.
  it('says why the session reconnects', () => {
    const reason = 'The hardware H.264 decoder failed (Decoder failed: no picture); reconnecting without it';
    const html = render('reconnecting', reason);
    expect(html).toContain('Reconnecting... (attempt 1/5)');
    expect(html).toContain(reason);
  });

  // The same line names the cause of any other reconnect. The overlay is
  // one component on every platform, so this holds on each; before 7.3 it
  // said only "Reconnecting...".
  it('says why a lost connection reconnects', () => {
    const reason = 'Connection lost: An existing connection was forcibly closed by the remote host. (os error 10054)';
    const html = render('reconnecting', reason);
    expect(html).toContain('Reconnecting... (attempt 1/5)');
    expect(html).toContain(reason);
  });

  it('shows no reason it was not given, and none once connected', () => {
    expect(render('reconnecting', null)).toContain('Reconnecting... (attempt 1/5)');
    expect(render('reconnecting', null)).not.toContain('decoder');
    const connected = render('connected', 'The hardware H.264 decoder failed');
    expect(connected).not.toContain('Reconnecting');
    expect(connected).not.toContain('decoder failed');
  });
});
