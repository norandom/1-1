import { isValidElement, type ReactElement, type ReactNode } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ServerIdentityReview } from '../../types';

interface HookSlotBag {
  slots: unknown[];
  cursor: number;
  effects: Array<() => void | (() => void)>;
  cleanups: Array<(() => void) | void>;
}

const hookDriver = vi.hoisted(() => ({
  current: null as HookSlotBag | null,
}));

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>();
  const hooks = {
    useState<T>(initial: T | (() => T)) {
      const bag = hookDriver.current;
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
      const bag = hookDriver.current;
      if (!bag) return actual.useRef(initial);
      const index = bag.cursor++;
      if (!(index in bag.slots)) {
        bag.slots[index] = { current: initial };
      }
      return bag.slots[index] as { current: T };
    },
    useEffect(effect: () => void | (() => void)) {
      const bag = hookDriver.current;
      if (!bag) return actual.useEffect(effect);
      bag.effects.push(effect);
    },
    useCallback<T extends (...args: never[]) => unknown>(fn: T, deps: readonly unknown[]) {
      const bag = hookDriver.current;
      if (!bag) return actual.useCallback(fn, deps);
      return fn;
    },
    useSyncExternalStore<T>(
      subscribe: (onStoreChange: () => void) => () => void,
      getSnapshot: () => T,
      getServerSnapshot?: () => T,
    ) {
      const bag = hookDriver.current;
      if (!bag) return actual.useSyncExternalStore(subscribe, getSnapshot, getServerSnapshot);
      return getSnapshot();
    },
  };
  return {
    ...actual,
    ...hooks,
    default: {
      ...actual,
      ...hooks,
    },
  };
});

const tauriMocks = vi.hoisted(() => ({
  reviewServerIdentity: vi.fn<(id: string) => Promise<ServerIdentityReview>>(),
  confirmServerIdentity: vi.fn<(selection: string) => Promise<void>>(),
  cancelServerIdentity: vi.fn<(selection: string) => Promise<void>>(),
  addToast: vi.fn(),
}));

vi.mock('../../lib/tauri', () => ({
  reviewServerIdentity: tauriMocks.reviewServerIdentity,
  confirmServerIdentity: tauriMocks.confirmServerIdentity,
  cancelServerIdentity: tauriMocks.cancelServerIdentity,
}));

vi.mock('../../stores/toastStore', () => ({
  useToastStore: <T>(selector: (state: { addToast: typeof tauriMocks.addToast }) => T) =>
    selector({ addToast: tauriMocks.addToast }),
}));

import { Button } from '@/components/ui/button';
import { ServerIdentityDialog } from './ServerIdentityDialog';

function createBag(): HookSlotBag {
  return { slots: [], cursor: 0, effects: [], cleanups: [] };
}

function renderWithBag<P>(bag: HookSlotBag, Component: (props: P) => ReactNode, props: P): ReactNode {
  bag.cursor = 0;
  bag.effects = [];
  hookDriver.current = bag;
  try {
    return Component(props);
  } finally {
    hookDriver.current = null;
  }
}

function flushEffects(bag: HookSlotBag) {
  for (const effect of bag.effects) {
    const cleanup = effect();
    if (cleanup) bag.cleanups.push(cleanup);
  }
  bag.effects = [];
}

function unmountBag(bag: HookSlotBag) {
  for (const cleanup of bag.cleanups) cleanup?.();
  bag.cleanups = [];
}

function textContent(node: ReactNode): string {
  if (typeof node === 'string' || typeof node === 'number') return String(node);
  if (Array.isArray(node)) return node.map(textContent).join('');
  if (isValidElement<{ children?: ReactNode }>(node)) return textContent(node.props.children);
  return '';
}

function findElements(
  node: ReactNode,
  predicate: (el: ReactElement<Record<string, unknown>>) => boolean,
): Array<ReactElement<Record<string, unknown>>> {
  const out: Array<ReactElement<Record<string, unknown>>> = [];
  const visit = (current: ReactNode) => {
    if (Array.isArray(current)) {
      current.forEach(visit);
      return;
    }
    if (!isValidElement<Record<string, unknown>>(current)) return;
    if (predicate(current)) out.push(current);
    if ('children' in current.props) {
      visit(current.props.children as ReactNode);
    }
  };
  visit(node);
  return out;
}

function definitionEntries(node: ReactNode): Array<[string, string]> {
  const terms = findElements(node, (el) => el.type === 'dt').map((el) => textContent(el).trim());
  const values = findElements(node, (el) => el.type === 'dd').map((el) => textContent(el).trim());
  expect(terms).toHaveLength(values.length);
  return terms.map((term, i) => [term, values[i]]);
}

function alerts(node: ReactNode): string[] {
  return findElements(node, (el) => el.props.role === 'alert').map((el) => textContent(el).trim());
}

function buttonByLabel(node: ReactNode, label: string) {
  return findElements(node, (el) => el.type === Button || el.type === 'button')
    .find((btn) => textContent(btn).trim() === label);
}

const flushMicrotasks = async () => {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
};

const activeBags: HookSlotBag[] = [];

async function openDialogWithReview(
  review: ServerIdentityReview,
  options?: {
    id?: string;
    name?: string;
    onClose?: () => void;
    onConfirmed?: () => void;
  },
) {
  tauriMocks.reviewServerIdentity.mockResolvedValueOnce(review);
  const props = {
    id: options?.id ?? 'host-1',
    name: options?.name ?? 'Lab Host',
    onClose: options?.onClose ?? vi.fn(),
    onConfirmed: options?.onConfirmed,
  };
  const bag = createBag();
  activeBags.push(bag);
  renderWithBag(bag, ServerIdentityDialog, props);
  flushEffects(bag);
  await flushMicrotasks();
  const tree = renderWithBag(bag, ServerIdentityDialog, props);
  return { bag, props, tree };
}

beforeEach(() => {
  hookDriver.current = null;
  tauriMocks.reviewServerIdentity.mockReset();
  tauriMocks.confirmServerIdentity.mockReset();
  tauriMocks.cancelServerIdentity.mockReset();
  tauriMocks.cancelServerIdentity.mockResolvedValue(undefined);
  tauriMocks.addToast.mockReset();
});

afterEach(() => {
  while (activeBags.length > 0) {
    unmountBag(activeBags.pop()!);
  }
  hookDriver.current = null;
});

describe('ServerIdentityDialog legacy key display (Req 2.4)', () => {
  it('shows the legacy key label, size, and weak-key warning for a 512-bit legacy key', async () => {
    const onClose = vi.fn();
    const onConfirmed = vi.fn();
    tauriMocks.confirmServerIdentity.mockResolvedValueOnce(undefined);

    const { tree } = await openDialogWithReview(
      {
        selection: 'sel-legacy-512',
        endpoint: 'xp-host.example:3389',
        kind: 'legacy-rsa',
        keyBits: 512,
        previousFingerprint: null,
        observedFingerprint: 'SHA256:legacy-512-fingerprint',
      },
      { name: 'Windows XP Lab', onClose, onConfirmed },
    );

    expect(definitionEntries(tree)).toEqual([
      ['Endpoint', 'xp-host.example:3389'],
      ['Key', 'Legacy RDP key, 512 bits'],
      ['Observed fingerprint', 'SHA256:legacy-512-fingerprint'],
    ]);

    const alertTexts = alerts(tree);
    expect(alertTexts).toHaveLength(1);
    expect(alertTexts[0]).toMatch(/512/);
    expect(alertTexts[0]).toMatch(/2048/);
    expect(alertTexts[0]).toMatch(/weak/i);
    expect(alertTexts[0]).toMatch(/key itself/i);

    const confirmBtn = buttonByLabel(tree, 'Confirm fingerprint');
    expect(confirmBtn).toBeDefined();
    (confirmBtn!.props.onClick as () => void)();
    await flushMicrotasks();

    expect(tauriMocks.confirmServerIdentity).toHaveBeenCalledWith('sel-legacy-512');
    expect(onConfirmed).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(tauriMocks.addToast).toHaveBeenCalledWith({
      message: 'Server identity saved for xp-host.example:3389.',
      type: 'success',
    });
  });

  it.each([1024, 2047])('warns that a %i-bit legacy key below 2048 bits is weak', async (keyBits) => {
    const { tree } = await openDialogWithReview({
      selection: `sel-legacy-${keyBits}`,
      endpoint: 'old.example:3389',
      kind: 'legacy-rsa',
      keyBits,
      previousFingerprint: null,
      observedFingerprint: `SHA256:legacy-${keyBits}`,
    });

    expect(definitionEntries(tree)).toContainEqual(['Key', `Legacy RDP key, ${keyBits} bits`]);
    const alertTexts = alerts(tree);
    expect(alertTexts).toHaveLength(1);
    expect(alertTexts[0]).toMatch(/weak/i);
    expect(alertTexts[0]).toMatch(/key itself/i);
    expect(alertTexts[0]).toMatch(/2048/);
  });

  it('shows the legacy label and size without a weak-key warning for a 2048-bit legacy key', async () => {
    const { tree } = await openDialogWithReview({
      selection: 'sel-legacy-2048',
      endpoint: 'legacy-2048.example:3389',
      kind: 'legacy-rsa',
      keyBits: 2048,
      previousFingerprint: null,
      observedFingerprint: 'SHA256:legacy-2048-fingerprint',
    });

    expect(definitionEntries(tree)).toEqual([
      ['Endpoint', 'legacy-2048.example:3389'],
      ['Key', 'Legacy RDP key, 2048 bits'],
      ['Observed fingerprint', 'SHA256:legacy-2048-fingerprint'],
    ]);
    expect(alerts(tree)).toEqual([]);
    expect(textContent(tree)).not.toMatch(/weak/i);
  });

  it('shows the legacy label gracefully without size or weak-key warning when keyBits is null', async () => {
    const { tree } = await openDialogWithReview({
      selection: 'sel-legacy-unknown-size',
      endpoint: 'legacy-unknown.example:3389',
      kind: 'legacy-rsa',
      keyBits: null,
      previousFingerprint: null,
      observedFingerprint: 'SHA256:legacy-unknown-size-fp',
    });

    expect(definitionEntries(tree)).toEqual([
      ['Endpoint', 'legacy-unknown.example:3389'],
      ['Key', 'Legacy RDP key'],
      ['Observed fingerprint', 'SHA256:legacy-unknown-size-fp'],
    ]);
    expect(alerts(tree)).toEqual([]);
    const rendered = textContent(tree);
    expect(rendered).not.toContain('null');
    expect(rendered).not.toMatch(/\bbits\b/i);
    expect(rendered).not.toMatch(/weak/i);
  });

  it('shows neither legacy label, key size, nor weak-key warning for a TLS key', async () => {
    const { tree } = await openDialogWithReview({
      selection: 'sel-tls',
      endpoint: 'tls-host.example:3389',
      kind: 'tls-spki',
      keyBits: null,
      previousFingerprint: null,
      observedFingerprint: 'SHA256:tls-fingerprint',
    });

    expect(definitionEntries(tree)).toEqual([
      ['Endpoint', 'tls-host.example:3389'],
      ['Observed fingerprint', 'SHA256:tls-fingerprint'],
    ]);
    expect(alerts(tree)).toEqual([]);
    const rendered = textContent(tree);
    expect(rendered).not.toMatch(/legacy/i);
    expect(rendered).not.toMatch(/\bbits\b/i);
    expect(rendered).not.toMatch(/weak/i);
    expect(buttonByLabel(tree, 'Confirm fingerprint')).toBeDefined();
  });

  it('keeps TLS presentation unchanged even if keyBits is populated on a tls-spki review', async () => {
    const { tree } = await openDialogWithReview({
      selection: 'sel-tls-with-bits',
      endpoint: 'tls-host.example:3389',
      kind: 'tls-spki',
      keyBits: 512,
      previousFingerprint: null,
      observedFingerprint: 'SHA256:tls-fingerprint',
    });

    expect(definitionEntries(tree)).toEqual([
      ['Endpoint', 'tls-host.example:3389'],
      ['Observed fingerprint', 'SHA256:tls-fingerprint'],
    ]);
    expect(alerts(tree)).toEqual([]);
    const rendered = textContent(tree);
    expect(rendered).not.toMatch(/legacy/i);
    expect(rendered).not.toMatch(/\b512\b/);
    expect(rendered).not.toMatch(/weak/i);
  });

  it('shows both the changed-key alert, weak-key warning, legacy label, and both fingerprints when a legacy key changed', async () => {
    const { tree } = await openDialogWithReview({
      selection: 'sel-legacy-changed',
      endpoint: 'legacy-changed.example:3389',
      kind: 'legacy-rsa',
      keyBits: 512,
      previousFingerprint: 'SHA256:previously-confirmed-key',
      observedFingerprint: 'SHA256:new-512-legacy-key',
    });

    expect(definitionEntries(tree)).toEqual([
      ['Endpoint', 'legacy-changed.example:3389'],
      ['Key', 'Legacy RDP key, 512 bits'],
      ['Previously confirmed fingerprint', 'SHA256:previously-confirmed-key'],
      ['Observed fingerprint', 'SHA256:new-512-legacy-key'],
    ]);

    const alertTexts = alerts(tree);
    expect(alertTexts).toHaveLength(2);
    expect(alertTexts[0]).toBe('The server key has changed.');
    expect(alertTexts[1]).toMatch(/weak/i);
    expect(alertTexts[1]).toMatch(/key itself/i);
    expect(buttonByLabel(tree, 'Confirm changed key')).toBeDefined();
  });

  it('cancels an unconfirmed legacy review and discards the draft selection on unmount', async () => {
    const onClose = vi.fn();
    const onConfirmed = vi.fn();
    const { bag, tree } = await openDialogWithReview(
      {
        selection: 'sel-legacy-cancel',
        endpoint: 'legacy-cancel.example:3389',
        kind: 'legacy-rsa',
        keyBits: 512,
        previousFingerprint: null,
        observedFingerprint: 'SHA256:legacy-cancel',
      },
      { onClose, onConfirmed },
    );

    const cancelBtn = buttonByLabel(tree, 'Cancel');
    expect(cancelBtn).toBeDefined();
    (cancelBtn!.props.onClick as () => void)();
    unmountBag(bag);

    expect(onClose).toHaveBeenCalledTimes(1);
    expect(onConfirmed).not.toHaveBeenCalled();
    expect(tauriMocks.cancelServerIdentity).toHaveBeenCalledWith('sel-legacy-cancel');
  });
});
