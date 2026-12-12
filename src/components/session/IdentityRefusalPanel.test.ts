import { createElement, isValidElement, type ReactElement, type ReactNode } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { IdentityRefusal, ServerIdentityReview } from '../../types';

// Stateful React hook driver for node-environment interactive component tests.
// When inactive, hooks delegate directly to real React so renderToStaticMarkup
// exercises unmodified React SSR.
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
import { ServerIdentityDialog } from '../connections/ServerIdentityDialog';
import { IdentityRefusalPanel } from './IdentityRefusalPanel';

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

function findButtons(node: ReactNode) {
  return findElements(node, (el) => el.type === Button || el.type === 'button');
}

function buttonByLabel(node: ReactNode, label: string) {
  return findButtons(node).find((btn) => textContent(btn).trim() === label);
}

function isPrimaryButton(button: ReactElement<Record<string, unknown>>) {
  const variant = button.props.variant;
  return variant === undefined || variant === 'default';
}

const flushMicrotasks = async () => {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
};

beforeEach(() => {
  hookDriver.current = null;
  tauriMocks.reviewServerIdentity.mockReset();
  tauriMocks.confirmServerIdentity.mockReset();
  tauriMocks.cancelServerIdentity.mockReset();
  tauriMocks.cancelServerIdentity.mockResolvedValue(undefined);
  tauriMocks.addToast.mockReset();
});

afterEach(() => {
  hookDriver.current = null;
});

describe('IdentityRefusalPanel static rendering (Req 1.5, 1.9, 1.10, 2.9)', () => {
  it('renders address, unconfirmed explanation, observed fingerprint, and Review server identity', () => {
    const refusal: IdentityRefusal = {
      cause: 'unconfirmed',
      endpoint: 'lab.example:3389',
      kind: 'tls-spki',
      observedFingerprint: 'SHA256:unconfirmed-observed-key',
    };
    const html = renderToStaticMarkup(createElement(IdentityRefusalPanel, {
      refusal,
      connectionId: 'conn-lab',
      connectionName: 'Lab Host',
      onConnectAgain: () => {},
    }));
    expect(html).toContain('lab.example:3389');
    expect(html).toContain('SHA256:unconfirmed-observed-key');
    expect(html).toMatch(/not confirmed|no .*identity .*confirmed/i);
    expect(html).toContain('data-local-input="true"');
    expect(html).toContain('Review server identity');
    expect(html).not.toContain('Connect again');
    expect(html).not.toContain('Confirmed fingerprint');
  });

  it('renders address, changed explanation, and both presented and confirmed fingerprints', () => {
    const refusal: IdentityRefusal = {
      cause: 'changed',
      endpoint: 'prod.example:3389',
      kind: 'tls-spki',
      observedFingerprint: 'SHA256:new-key-presented',
      confirmedFingerprint: 'SHA256:old-confirmed-key',
    };
    const html = renderToStaticMarkup(createElement(IdentityRefusalPanel, {
      refusal,
      connectionId: 'conn-prod',
      connectionName: 'Prod Host',
      onConnectAgain: () => {},
    }));
    expect(html).toContain('prod.example:3389');
    expect(html).toMatch(/changed/i);
    expect(html).toContain('SHA256:new-key-presented');
    expect(html).toContain('SHA256:old-confirmed-key');
    expect(html).toContain('data-local-input="true"');
    expect(html).toContain('Review server identity');
    expect(html).not.toContain('Connect again');
  });

  it('treats a changed legacy-rsa key the same as a changed identity (Req 2.9)', () => {
    const refusal: IdentityRefusal = {
      cause: 'changed',
      endpoint: 'legacy.example:3389',
      kind: 'legacy-rsa',
      observedFingerprint: 'SHA256:legacy-new-rsa',
      confirmedFingerprint: 'SHA256:legacy-confirmed-rsa',
    };
    const html = renderToStaticMarkup(createElement(IdentityRefusalPanel, {
      refusal,
      connectionId: 'conn-legacy',
      connectionName: 'Legacy Host',
      onConnectAgain: () => {},
    }));
    expect(html).toContain('legacy.example:3389');
    expect(html).toMatch(/changed/i);
    expect(html).toContain('SHA256:legacy-new-rsa');
    expect(html).toContain('SHA256:legacy-confirmed-rsa');
    expect(html).toContain('Review server identity');
  });

  it('omits absent fingerprints on a kind-mismatch changed refusal without rendering null', () => {
    const kindMismatch: IdentityRefusal = {
      cause: 'changed',
      endpoint: 'legacy.example:3389',
      kind: 'legacy-rsa',
      observedFingerprint: null,
      confirmedFingerprint: 'SHA256:previously-tls-key',
    };
    const html = renderToStaticMarkup(createElement(IdentityRefusalPanel, {
      refusal: kindMismatch,
      connectionId: 'conn-legacy',
      connectionName: 'Legacy Host',
      onConnectAgain: () => {},
    }));
    expect(html).toContain('legacy.example:3389');
    expect(html).toContain('SHA256:previously-tls-key');
    expect(html).not.toContain('Presented fingerprint');
    expect(html).not.toContain('null');
    expect(html).toContain('Review server identity');

    const unknownSaved: IdentityRefusal = {
      cause: 'changed',
      endpoint: 'future.example:3389',
      kind: 'tls-spki',
      observedFingerprint: 'SHA256:observed-tls-key',
      confirmedFingerprint: null,
    };
    const unknownHtml = renderToStaticMarkup(createElement(IdentityRefusalPanel, {
      refusal: unknownSaved,
      connectionId: 'conn-future',
      connectionName: 'Future Host',
      onConnectAgain: () => {},
    }));
    expect(unknownHtml).toContain('future.example:3389');
    expect(unknownHtml).toContain('SHA256:observed-tls-key');
    expect(unknownHtml).not.toContain('Confirmed fingerprint');
    expect(unknownHtml).not.toContain('null');
    expect(unknownHtml).toContain('Review server identity');
  });

  it('shows only the unreadable message and Connect again for storeUnreadable', () => {
    const refusal: IdentityRefusal = {
      cause: 'storeUnreadable',
      endpoint: 'broken.example:3389',
    };
    const html = renderToStaticMarkup(createElement(IdentityRefusalPanel, {
      refusal,
      connectionId: 'conn-broken',
      connectionName: 'Broken Store Host',
      onConnectAgain: () => {},
    }));
    expect(html).toContain('broken.example:3389');
    expect(html).toMatch(/could not be read|cannot be read|unreadable/i);
    expect(html).toContain('data-local-input="true"');
    expect(html).toContain('Connect again');
    expect(html).not.toContain('Review server identity');
    expect(html).not.toContain('Presented fingerprint');
    expect(html).not.toContain('Confirmed fingerprint');
  });
});

describe('IdentityRefusalPanel review and connect-again flow (Req 1.9, 1.10, 2.9)', () => {
  it('opens ServerIdentityDialog, stays unconfirmed on cancel, and switches primary action to Connect again after confirmation', async () => {
    const refusal: IdentityRefusal = {
      cause: 'unconfirmed',
      endpoint: 'lab.example:3389',
      kind: 'tls-spki',
      observedFingerprint: 'SHA256:lab-key-1',
    };
    const onConnectAgain = vi.fn();
    const panelProps = {
      refusal,
      connectionId: 'conn-lab',
      connectionName: 'Lab Host',
      onConnectAgain,
    };

    const panelBag = createBag();
    let tree = renderWithBag(panelBag, IdentityRefusalPanel, panelProps);

    // Initially: Review server identity is primary; no dialog; no Connect again.
    const reviewBtn = buttonByLabel(tree, 'Review server identity');
    expect(reviewBtn).toBeDefined();
    expect(isPrimaryButton(reviewBtn!)).toBe(true);
    expect(buttonByLabel(tree, 'Connect again')).toBeUndefined();
    expect(findElements(tree, (el) => el.type === ServerIdentityDialog)).toHaveLength(0);

    // Click "Review server identity" -> opens ServerIdentityDialog for the host.
    (reviewBtn!.props.onClick as () => void)();
    tree = renderWithBag(panelBag, IdentityRefusalPanel, panelProps);
    let dialogs = findElements(tree, (el) => el.type === ServerIdentityDialog);
    expect(dialogs).toHaveLength(1);
    expect(dialogs[0].props.id).toBe('conn-lab');
    expect(dialogs[0].props.name).toBe('Lab Host');

    // Drive real ServerIdentityDialog through Cancel -> must NOT mark confirmed.
    tauriMocks.reviewServerIdentity.mockResolvedValueOnce({
      selection: 'sel-cancel',
      endpoint: 'lab.example:3389',
      kind: 'tls-spki',
      keyBits: null,
      previousFingerprint: null,
      observedFingerprint: 'SHA256:lab-key-1',
    });
    const cancelDialogBag = createBag();
    let dialogTree = renderWithBag(
      cancelDialogBag,
      ServerIdentityDialog,
      dialogs[0].props as Parameters<typeof ServerIdentityDialog>[0],
    );
    flushEffects(cancelDialogBag);
    await flushMicrotasks();
    dialogTree = renderWithBag(
      cancelDialogBag,
      ServerIdentityDialog,
      dialogs[0].props as Parameters<typeof ServerIdentityDialog>[0],
    );
    const cancelBtn = buttonByLabel(dialogTree, 'Cancel');
    expect(cancelBtn).toBeDefined();
    (cancelBtn!.props.onClick as () => void)();
    unmountBag(cancelDialogBag);

    tree = renderWithBag(panelBag, IdentityRefusalPanel, panelProps);
    expect(findElements(tree, (el) => el.type === ServerIdentityDialog)).toHaveLength(0);
    expect(buttonByLabel(tree, 'Connect again')).toBeUndefined();
    expect(isPrimaryButton(buttonByLabel(tree, 'Review server identity')!)).toBe(true);
    expect(onConnectAgain).not.toHaveBeenCalled();

    // Open review again and confirm through the real ServerIdentityDialog.
    (buttonByLabel(tree, 'Review server identity')!.props.onClick as () => void)();
    tree = renderWithBag(panelBag, IdentityRefusalPanel, panelProps);
    dialogs = findElements(tree, (el) => el.type === ServerIdentityDialog);
    expect(dialogs).toHaveLength(1);

    tauriMocks.reviewServerIdentity.mockResolvedValueOnce({
      selection: 'sel-confirm',
      endpoint: 'lab.example:3389',
      kind: 'tls-spki',
      keyBits: null,
      previousFingerprint: null,
      observedFingerprint: 'SHA256:lab-key-1',
    });
    tauriMocks.confirmServerIdentity.mockResolvedValueOnce(undefined);

    const confirmDialogBag = createBag();
    dialogTree = renderWithBag(
      confirmDialogBag,
      ServerIdentityDialog,
      dialogs[0].props as Parameters<typeof ServerIdentityDialog>[0],
    );
    flushEffects(confirmDialogBag);
    await flushMicrotasks();
    dialogTree = renderWithBag(
      confirmDialogBag,
      ServerIdentityDialog,
      dialogs[0].props as Parameters<typeof ServerIdentityDialog>[0],
    );
    const confirmBtn = buttonByLabel(dialogTree, 'Confirm fingerprint');
    expect(confirmBtn).toBeDefined();
    (confirmBtn!.props.onClick as () => void)();
    await flushMicrotasks();
    unmountBag(confirmDialogBag);

    expect(tauriMocks.confirmServerIdentity).toHaveBeenCalledWith('sel-confirm');
    expect(tauriMocks.addToast).toHaveBeenCalledWith({
      message: 'Server identity saved for lab.example:3389.',
      type: 'success',
    });

    // After confirmation closes the dialog, Connect again is the primary action.
    tree = renderWithBag(panelBag, IdentityRefusalPanel, panelProps);
    expect(findElements(tree, (el) => el.type === ServerIdentityDialog)).toHaveLength(0);
    const connectAgainBtn = buttonByLabel(tree, 'Connect again');
    expect(connectAgainBtn).toBeDefined();
    expect(isPrimaryButton(connectAgainBtn!)).toBe(true);
    const secondaryReviewBtn = buttonByLabel(tree, 'Review server identity');
    if (secondaryReviewBtn) {
      expect(isPrimaryButton(secondaryReviewBtn)).toBe(false);
    }

    // Clicking Connect again calls the host connect action.
    (connectAgainBtn!.props.onClick as () => void)();
    expect(onConnectAgain).toHaveBeenCalledTimes(1);
  });

  it('stays unconfirmed if confirmServerIdentity fails (e.g. expired review) and user closes the dialog', async () => {
    const refusal: IdentityRefusal = {
      cause: 'changed',
      endpoint: 'legacy.example:3389',
      kind: 'legacy-rsa',
      observedFingerprint: 'SHA256:new-legacy',
      confirmedFingerprint: 'SHA256:old-legacy',
    };
    const onConnectAgain = vi.fn();
    const panelProps = {
      refusal,
      connectionId: 'conn-legacy',
      connectionName: 'Legacy Host',
      onConnectAgain,
    };

    const panelBag = createBag();
    let tree = renderWithBag(panelBag, IdentityRefusalPanel, panelProps);
    (buttonByLabel(tree, 'Review server identity')!.props.onClick as () => void)();
    tree = renderWithBag(panelBag, IdentityRefusalPanel, panelProps);
    const dialog = findElements(tree, (el) => el.type === ServerIdentityDialog)[0];

    tauriMocks.reviewServerIdentity.mockResolvedValueOnce({
      selection: 'sel-expired',
      endpoint: 'legacy.example:3389',
      kind: 'legacy-rsa',
      keyBits: 2048,
      previousFingerprint: 'SHA256:old-legacy',
      observedFingerprint: 'SHA256:new-legacy',
    });
    tauriMocks.confirmServerIdentity.mockRejectedValueOnce(new Error('Review expired'));

    const dialogBag = createBag();
    renderWithBag(dialogBag, ServerIdentityDialog, dialog.props as Parameters<typeof ServerIdentityDialog>[0]);
    flushEffects(dialogBag);
    await flushMicrotasks();
    let dialogTree = renderWithBag(dialogBag, ServerIdentityDialog, dialog.props as Parameters<typeof ServerIdentityDialog>[0]);

    const confirmChangedBtn = buttonByLabel(dialogTree, 'Confirm changed key');
    expect(confirmChangedBtn).toBeDefined();
    (confirmChangedBtn!.props.onClick as () => void)();
    await flushMicrotasks();

    dialogTree = renderWithBag(dialogBag, ServerIdentityDialog, dialog.props as Parameters<typeof ServerIdentityDialog>[0]);
    const closeBtn = buttonByLabel(dialogTree, 'Close');
    expect(closeBtn).toBeDefined();
    (closeBtn!.props.onClick as () => void)();
    unmountBag(dialogBag);

    tree = renderWithBag(panelBag, IdentityRefusalPanel, panelProps);
    expect(findElements(tree, (el) => el.type === ServerIdentityDialog)).toHaveLength(0);
    expect(buttonByLabel(tree, 'Connect again')).toBeUndefined();
    expect(isPrimaryButton(buttonByLabel(tree, 'Review server identity')!)).toBe(true);
    expect(tauriMocks.addToast).not.toHaveBeenCalled();
    expect(onConnectAgain).not.toHaveBeenCalled();
  });

  it('confirms a changed legacy-rsa identity and calls onConnectAgain (Req 2.9, 1.10)', async () => {
    const refusal: IdentityRefusal = {
      cause: 'changed',
      endpoint: 'legacy.example:3389',
      kind: 'legacy-rsa',
      observedFingerprint: 'SHA256:legacy-new',
      confirmedFingerprint: 'SHA256:legacy-old',
    };
    const onConnectAgain = vi.fn();
    const panelProps = {
      refusal,
      connectionId: 'conn-legacy',
      connectionName: 'Legacy Host',
      onConnectAgain,
    };

    const panelBag = createBag();
    let tree = renderWithBag(panelBag, IdentityRefusalPanel, panelProps);
    (buttonByLabel(tree, 'Review server identity')!.props.onClick as () => void)();
    tree = renderWithBag(panelBag, IdentityRefusalPanel, panelProps);
    const dialog = findElements(tree, (el) => el.type === ServerIdentityDialog)[0];
    expect(dialog.props.id).toBe('conn-legacy');
    expect(dialog.props.name).toBe('Legacy Host');

    tauriMocks.reviewServerIdentity.mockResolvedValueOnce({
      selection: 'sel-legacy-ok',
      endpoint: 'legacy.example:3389',
      kind: 'legacy-rsa',
      keyBits: 2048,
      previousFingerprint: 'SHA256:legacy-old',
      observedFingerprint: 'SHA256:legacy-new',
    });
    tauriMocks.confirmServerIdentity.mockResolvedValueOnce(undefined);

    const dialogBag = createBag();
    renderWithBag(dialogBag, ServerIdentityDialog, dialog.props as Parameters<typeof ServerIdentityDialog>[0]);
    flushEffects(dialogBag);
    await flushMicrotasks();
    const dialogTree = renderWithBag(dialogBag, ServerIdentityDialog, dialog.props as Parameters<typeof ServerIdentityDialog>[0]);
    (buttonByLabel(dialogTree, 'Confirm changed key')!.props.onClick as () => void)();
    await flushMicrotasks();
    unmountBag(dialogBag);

    tree = renderWithBag(panelBag, IdentityRefusalPanel, panelProps);
    const connectAgainBtn = buttonByLabel(tree, 'Connect again');
    expect(connectAgainBtn).toBeDefined();
    expect(isPrimaryButton(connectAgainBtn!)).toBe(true);
    (connectAgainBtn!.props.onClick as () => void)();
    expect(onConnectAgain).toHaveBeenCalledTimes(1);
  });

  it('calls onConnectAgain directly for storeUnreadable without opening ServerIdentityDialog', () => {
    const refusal: IdentityRefusal = {
      cause: 'storeUnreadable',
      endpoint: 'broken.example:3389',
    };
    const onConnectAgain = vi.fn();
    const panelBag = createBag();
    const tree = renderWithBag(panelBag, IdentityRefusalPanel, {
      refusal,
      connectionId: 'conn-broken',
      connectionName: 'Broken Host',
      onConnectAgain,
    });

    expect(buttonByLabel(tree, 'Review server identity')).toBeUndefined();
    const connectAgainBtn = buttonByLabel(tree, 'Connect again');
    expect(connectAgainBtn).toBeDefined();
    expect(isPrimaryButton(connectAgainBtn!)).toBe(true);

    (connectAgainBtn!.props.onClick as () => void)();
    expect(onConnectAgain).toHaveBeenCalledTimes(1);
    expect(findElements(tree, (el) => el.type === ServerIdentityDialog)).toHaveLength(0);
  });

  it('resets confirmed state when a different refusal arrives', async () => {
    const first: IdentityRefusal = {
      cause: 'unconfirmed',
      endpoint: 'lab.example:3389',
      kind: 'tls-spki',
      observedFingerprint: 'SHA256:key-a',
    };
    const second: IdentityRefusal = {
      cause: 'changed',
      endpoint: 'lab.example:3389',
      kind: 'tls-spki',
      observedFingerprint: 'SHA256:key-b',
      confirmedFingerprint: 'SHA256:key-a',
    };
    const onConnectAgain = vi.fn();
    const panelBag = createBag();

    let tree = renderWithBag(panelBag, IdentityRefusalPanel, {
      refusal: first,
      connectionId: 'conn-lab',
      connectionName: 'Lab Host',
      onConnectAgain,
    });
    (buttonByLabel(tree, 'Review server identity')!.props.onClick as () => void)();
    tree = renderWithBag(panelBag, IdentityRefusalPanel, {
      refusal: first,
      connectionId: 'conn-lab',
      connectionName: 'Lab Host',
      onConnectAgain,
    });
    const dialog = findElements(tree, (el) => el.type === ServerIdentityDialog)[0];
    (dialog.props.onConfirmed as () => void)();
    (dialog.props.onClose as () => void)();

    tree = renderWithBag(panelBag, IdentityRefusalPanel, {
      refusal: first,
      connectionId: 'conn-lab',
      connectionName: 'Lab Host',
      onConnectAgain,
    });
    expect(buttonByLabel(tree, 'Connect again')).toBeDefined();

    // A new refusal for a different presented key must require review again.
    tree = renderWithBag(panelBag, IdentityRefusalPanel, {
      refusal: second,
      connectionId: 'conn-lab',
      connectionName: 'Lab Host',
      onConnectAgain,
    });
    expect(buttonByLabel(tree, 'Connect again')).toBeUndefined();
    expect(isPrimaryButton(buttonByLabel(tree, 'Review server identity')!)).toBe(true);
  });

  it('closes an open ServerIdentityDialog when a different refusal arrives without unmounting', () => {
    const first: IdentityRefusal = {
      cause: 'unconfirmed',
      endpoint: 'lab.example:3389',
      kind: 'tls-spki',
      observedFingerprint: 'SHA256:key-a',
    };
    const second: IdentityRefusal = {
      cause: 'changed',
      endpoint: 'lab.example:3389',
      kind: 'tls-spki',
      observedFingerprint: 'SHA256:key-b',
      confirmedFingerprint: 'SHA256:key-a',
    };
    const panelBag = createBag();

    let tree = renderWithBag(panelBag, IdentityRefusalPanel, {
      refusal: first,
      connectionId: 'conn-lab',
      connectionName: 'Lab Host',
      onConnectAgain: () => {},
    });
    (buttonByLabel(tree, 'Review server identity')!.props.onClick as () => void)();
    tree = renderWithBag(panelBag, IdentityRefusalPanel, {
      refusal: first,
      connectionId: 'conn-lab',
      connectionName: 'Lab Host',
      onConnectAgain: () => {},
    });
    expect(findElements(tree, (el) => el.type === ServerIdentityDialog)).toHaveLength(1);

    // Replacing the refusal in place closes the stale review dialog cleanly.
    tree = renderWithBag(panelBag, IdentityRefusalPanel, {
      refusal: second,
      connectionId: 'conn-lab',
      connectionName: 'Lab Host',
      onConnectAgain: () => {},
    });
    expect(findElements(tree, (el) => el.type === ServerIdentityDialog)).toHaveLength(0);
    expect(isPrimaryButton(buttonByLabel(tree, 'Review server identity')!)).toBe(true);
  });
});
