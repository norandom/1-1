import { createElement } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { renderToStaticMarkup } from 'react-dom/server';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import type { ConnectionConfig, IdentityRefusal, SessionInfo, SessionStatus } from '../../types';

interface EffectRecord {
  deps: readonly unknown[] | undefined;
  cleanup: (() => void) | void;
}

interface CanvasHookBag {
  slots: unknown[];
  cursor: number;
  pendingEffects: Array<{ index: number; effect: () => void | (() => void); deps: readonly unknown[] | undefined }>;
}

const canvasHooks = vi.hoisted(() => ({
  current: null as CanvasHookBag | null,
  subscribeCanvasKeyboard: vi.fn<() => () => void>(),
}));

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>();
  const registerEffect = (effect: () => void | (() => void), deps?: readonly unknown[]) => {
    const bag = canvasHooks.current!;
    const index = bag.cursor++;
    const prev = bag.slots[index] as EffectRecord | undefined;
    const changed =
      !prev ||
      deps === undefined ||
      prev.deps === undefined ||
      deps.length !== prev.deps.length ||
      deps.some((d, i) => !Object.is(d, prev.deps![i]));
    if (changed) {
      bag.pendingEffects.push({ index, effect, deps });
    }
  };
  const hooks = {
    useState<T>(initial: T | (() => T)) {
      const bag = canvasHooks.current;
      if (!bag) return actual.useState(initial);
      const index = bag.cursor++;
      if (!(index in bag.slots)) {
        bag.slots[index] = typeof initial === 'function' ? (initial as () => T)() : initial;
      }
      const setState = (next: T | ((prev: T) => T)) => {
        bag.slots[index] = typeof next === 'function'
          ? (next as (prev: T) => T)(bag.slots[index] as T)
          : next;
      };
      return [bag.slots[index] as T, setState] as const;
    },
    useRef<T>(initial: T) {
      const bag = canvasHooks.current;
      if (!bag) return actual.useRef(initial);
      const index = bag.cursor++;
      if (!(index in bag.slots)) {
        bag.slots[index] = { current: initial };
      }
      return bag.slots[index] as { current: T };
    },
    useCallback<T extends (...args: never[]) => unknown>(fn: T, deps: readonly unknown[]) {
      const bag = canvasHooks.current;
      if (!bag) return actual.useCallback(fn, deps);
      const index = bag.cursor++;
      const prev = bag.slots[index] as { fn: T; deps: readonly unknown[] } | undefined;
      if (prev && prev.deps.length === deps.length && deps.every((d, i) => Object.is(d, prev.deps[i]))) {
        return prev.fn;
      }
      bag.slots[index] = { fn, deps };
      return fn;
    },
    useEffect(effect: () => void | (() => void), deps?: readonly unknown[]) {
      if (!canvasHooks.current) return actual.useEffect(effect, deps);
      registerEffect(effect, deps);
    },
    useLayoutEffect(effect: () => void | (() => void), deps?: readonly unknown[]) {
      if (!canvasHooks.current) return actual.useLayoutEffect(effect, deps);
      registerEffect(effect, deps);
    },
  };
  return { ...actual, ...hooks, default: { ...actual, ...hooks } };
});

vi.mock('./canvas-keyboard', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./canvas-keyboard')>();
  return {
    ...actual,
    subscribeCanvasKeyboard: canvasHooks.subscribeCanvasKeyboard,
  };
});

import { SessionCanvas } from './SessionCanvas';
import { SessionView } from './SessionView';
import { useConnectionStore } from '../../stores/connectionStore';
import { useSessionStore } from '../../stores/sessionStore';

const render = (
  status: SessionStatus,
  lastError: string | null,
  extra?: {
    identityRefusal?: IdentityRefusal | null;
    connectionId?: string;
    connectionName?: string;
    onConnectAgain?: () => void;
  },
) =>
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
    ...extra,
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

describe('identity refusal error view (security-hardening task 6.1)', () => {
  it('shows IdentityRefusalPanel in the error state when identityRefusal is present', () => {
    const refusal: IdentityRefusal = {
      cause: 'changed',
      endpoint: 'db.example:3389',
      kind: 'tls-spki',
      observedFingerprint: 'SHA256:presented-fp',
      confirmedFingerprint: 'SHA256:confirmed-fp',
    };
    const html = render('error', 'Server identity changed', {
      identityRefusal: refusal,
      connectionId: 'conn-db',
      connectionName: 'Database Host',
      onConnectAgain: () => {},
    });
    expect(html).toContain('db.example:3389');
    expect(html).toContain('SHA256:presented-fp');
    expect(html).toContain('SHA256:confirmed-fp');
    expect(html).toContain('Review server identity');
    expect(html).not.toContain('<canvas');
    expect(html).not.toContain('Connection Error');
  });

  it('shows only the unreadable message and Connect again for storeUnreadable in error state', () => {
    const html = render('error', 'Could not read saved server identities', {
      identityRefusal: { cause: 'storeUnreadable', endpoint: 'pin.example:3389' },
      connectionId: 'conn-pin',
      connectionName: 'Pinned Host',
      onConnectAgain: () => {},
    });
    expect(html).toContain('pin.example:3389');
    expect(html).toContain('Connect again');
    expect(html).not.toContain('Review server identity');
    expect(html).not.toContain('Connection Error');
  });

  it('keeps the generic error view when identityRefusal is absent, and Disconnected when disconnected', () => {
    const genericError = render('error', 'Network unreachable', { identityRefusal: null });
    expect(genericError).toContain('Connection Error');
    expect(genericError).toContain('Network unreachable');
    expect(genericError).not.toContain('Review server identity');

    const disconnected = render('disconnected', null, {
      identityRefusal: {
        cause: 'unconfirmed',
        endpoint: 'db.example:3389',
        kind: 'tls-spki',
        observedFingerprint: 'SHA256:presented-fp',
      },
      connectionId: 'conn-db',
      connectionName: 'Database Host',
      onConnectAgain: () => {},
    });
    expect(disconnected).toContain('Disconnected');
    expect(disconnected).not.toContain('Review server identity');
  });
});

describe('SessionView refusal wiring (security-hardening task 6.1)', () => {
  afterEach(() => {
    useConnectionStore.getInitialState().connections = [];
    useSessionStore.getInitialState().sessions = new Map();
    useSessionStore.setState({ sessions: new Map(), activeSessionId: null });
  });

  it('passes session identityRefusal through SessionView into IdentityRefusalPanel', () => {
    const conn: ConnectionConfig = {
      id: 'conn-refused',
      name: 'Refused Lab',
      host: 'refused.example',
      port: 3389,
      username: 'alice',
      domain: '',
      colorAccent: null,
      tags: [],
      displayWidth: null,
      displayHeight: null,
      fontSmoothing: true,
      createdAt: '',
      updatedAt: '',
    };
    const session: SessionInfo = {
      id: 'sess-refused',
      connectionId: 'conn-refused',
      connectionName: 'Refused Lab',
      host: 'refused.example',
      status: 'error',
      fps: 0,
      latency: 0,
      bandwidth: 0,
      width: 1280,
      height: 720,
      reconnectAttempts: 0,
      maxReconnectAttempts: 5,
      lastError: 'Server identity for refused.example:3389 is not confirmed yet.',
      security: null,
      identityRefusal: {
        cause: 'unconfirmed',
        endpoint: 'refused.example:3389',
        kind: 'tls-spki',
        observedFingerprint: 'SHA256:session-view-fp',
      },
    };
    useConnectionStore.getInitialState().connections = [conn];
    useSessionStore.getInitialState().sessions = new Map([[session.id, session]]);

    const html = renderToStaticMarkup(
      createElement(
        MemoryRouter,
        { initialEntries: ['/session/sess-refused'] },
        createElement(
          Routes,
          null,
          createElement(Route, { path: '/session/:id', element: createElement(SessionView) }),
        ),
      ),
    );
    expect(html).toContain('refused.example:3389');
    expect(html).toContain('SHA256:session-view-fp');
    expect(html).toContain('Review server identity');
    expect(html).not.toContain('Connection Error');
  });
});

describe('SessionCanvas window keyboard subscription (security-hardening task 6.1)', () => {
  const noop = () => {};
  const subscribeToFrames = () => noop;
  const baseProps = {
    reconnectAttempts: 0,
    maxReconnectAttempts: 5,
    surfaceWidth: 64,
    surfaceHeight: 64,
    subscribeToFrames,
    onKeyDown: noop,
    onKeyUp: noop,
    onMouseMove: noop,
    onMouseDown: noop,
    onMouseUp: noop,
    onWheel: noop,
  };

  function createBag(): CanvasHookBag {
    return { slots: [], cursor: 0, pendingEffects: [] };
  }

  function commitCanvas(bag: CanvasHookBag, props: Parameters<typeof SessionCanvas>[0]) {
    bag.cursor = 0;
    bag.pendingEffects = [];
    canvasHooks.current = bag;
    try {
      SessionCanvas(props);
    } finally {
      canvasHooks.current = null;
    }
    for (const pending of bag.pendingEffects) {
      const prev = bag.slots[pending.index] as EffectRecord | undefined;
      prev?.cleanup?.();
      const cleanup = pending.effect();
      bag.slots[pending.index] = { deps: pending.deps, cleanup } satisfies EffectRecord;
    }
    bag.pendingEffects = [];
  }

  function unmountCanvas(bag: CanvasHookBag) {
    for (const slot of bag.slots) {
      if (slot && typeof slot === 'object' && 'cleanup' in slot) {
        (slot as EffectRecord).cleanup?.();
      }
    }
  }

  beforeEach(() => {
    canvasHooks.current = null;
    canvasHooks.subscribeCanvasKeyboard.mockReset();
    vi.stubGlobal('window', new EventTarget());
    vi.stubGlobal('document', { getElementById: () => null });
    vi.stubGlobal('requestAnimationFrame', () => 0);
    vi.stubGlobal('cancelAnimationFrame', () => {});
    vi.stubGlobal('ImageData', class {
      width: number;
      height: number;
      data: Uint8ClampedArray;
      constructor(width: number, height: number) {
        this.width = width;
        this.height = height;
        this.data = new Uint8ClampedArray(width * height * 4);
      }
    });
  });

  afterEach(() => {
    canvasHooks.current = null;
    vi.unstubAllGlobals();
  });

  it.each(['error', 'connecting', 'disconnected'] as const)(
    'does not subscribe window keyboard capture when status is %s (no canvas rendered)',
    (status) => {
      const cleanup = vi.fn();
      canvasHooks.subscribeCanvasKeyboard.mockReturnValue(cleanup);
      const bag = createBag();
      commitCanvas(bag, {
        ...baseProps,
        status,
        identityRefusal: status === 'error'
          ? {
              cause: 'unconfirmed',
              endpoint: 'lab.example:3389',
              kind: 'tls-spki',
              observedFingerprint: 'SHA256:test',
            }
          : null,
      });
      expect(canvasHooks.subscribeCanvasKeyboard).not.toHaveBeenCalled();
      unmountCanvas(bag);
    },
  );

  it('subscribes when connected/reconnecting, unsubscribes on error transition, and respects inputBlocked', () => {
    const cleanups: Array<ReturnType<typeof vi.fn>> = [];
    canvasHooks.subscribeCanvasKeyboard.mockImplementation(() => {
      const cleanup = vi.fn();
      cleanups.push(cleanup);
      return cleanup;
    });

    const bag = createBag();
    commitCanvas(bag, { ...baseProps, status: 'connected', inputBlocked: false });
    expect(canvasHooks.subscribeCanvasKeyboard).toHaveBeenCalledTimes(1);
    expect(cleanups[0]).not.toHaveBeenCalled();

    // Transition to error (e.g., refused identity): must detach window keyboard capture.
    commitCanvas(bag, { ...baseProps, status: 'error', inputBlocked: false });
    expect(cleanups[0]).toHaveBeenCalledTimes(1);
    expect(canvasHooks.subscribeCanvasKeyboard).toHaveBeenCalledTimes(1);

    // Transition back to reconnecting -> re-subscribes while canvas is mounted.
    commitCanvas(bag, { ...baseProps, status: 'reconnecting', inputBlocked: false });
    expect(canvasHooks.subscribeCanvasKeyboard).toHaveBeenCalledTimes(2);

    // inputBlocked still suppresses subscription even while connected.
    commitCanvas(bag, { ...baseProps, status: 'connected', inputBlocked: true });
    expect(cleanups[1]).toHaveBeenCalledTimes(1);
    expect(canvasHooks.subscribeCanvasKeyboard).toHaveBeenCalledTimes(2);

    unmountCanvas(bag);
  });
});
