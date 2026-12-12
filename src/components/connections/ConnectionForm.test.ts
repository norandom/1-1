import { isValidElement, type ReactElement, type ReactNode } from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { ConnectionConfig, ConnectionInput } from '../../types';

interface HookSlotBag {
  slots: unknown[];
  cursor: number;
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
    useMemo<T>(factory: () => T, deps: readonly unknown[]) {
      const bag = hookDriver.current;
      if (!bag) return actual.useMemo(factory, deps);
      return factory();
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

const storeMocks = vi.hoisted(() => ({
  createConnection: vi.fn<(input: ConnectionInput) => Promise<ConnectionConfig>>(),
  updateConnection: vi.fn<(id: string, input: ConnectionInput) => Promise<ConnectionConfig>>(),
  fetchTree: vi.fn<() => Promise<void>>(),
  addToast: vi.fn(),
}));

vi.mock('../../stores/connectionStore', () => ({
  useConnectionStore: <T>(
    selector: (state: {
      createConnection: typeof storeMocks.createConnection;
      updateConnection: typeof storeMocks.updateConnection;
    }) => T,
  ) =>
    selector({
      createConnection: storeMocks.createConnection,
      updateConnection: storeMocks.updateConnection,
    }),
}));

vi.mock('../../stores/settingsStore', () => ({
  useSettingsStore: <T>(selector: (state: { settings: { defaultPort: number } }) => T) =>
    selector({ settings: { defaultPort: 3389 } }),
}));

vi.mock('../../stores/libraryStore', () => ({
  useLibraryStore: <T>(selector: (state: { tree: { libraries: [] }; selectedNodeId: null }) => T) =>
    selector({ tree: { libraries: [] }, selectedNodeId: null }),
  selectNewConnectionDestination: () => null,
  selectIsWriteBlocked: () => false,
}));

vi.mock('../../stores/toastStore', () => ({
  useToastStore: <T>(selector: (state: { addToast: typeof storeMocks.addToast }) => T) =>
    selector({ addToast: storeMocks.addToast }),
}));

import { Button } from '@/components/ui/button';
import { ConnectionForm } from './ConnectionForm';

const EXPECTED_DEFAULT_ACCENT = '#6366f1';

const ACCEPTED_ACCENTS = [
  '#abc',
  '#ABC',
  '#aBc',
  '#ff8800',
  '#FF8800',
  '#aB12cD',
  '#11223344',
  '#AABBCCDD',
  '#12ab34EF',
] as const;

const REFUSED_ACCENTS = [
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
] as const;

function makeConnection(colorAccent: string | null): ConnectionConfig {
  return {
    id: 'conn-1',
    name: 'Lab Host',
    host: 'lab.invalid',
    port: 3389,
    username: 'admin',
    domain: '',
    colorAccent,
    tags: [],
    displayWidth: 1920,
    displayHeight: 1080,
    fontSmoothing: true,
    createdAt: '2026-01-01T00:00:00Z',
    updatedAt: '2026-01-01T00:00:00Z',
    libraryId: 'lib-1',
    folderId: null,
  };
}

function renderForm(connection: ConnectionConfig | null, onClose = vi.fn()): ReactNode {
  const bag: HookSlotBag = { slots: [], cursor: 0 };
  hookDriver.current = bag;
  try {
    return ConnectionForm({ connection, onClose });
  } finally {
    hookDriver.current = null;
  }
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

function textContent(node: ReactNode): string {
  if (typeof node === 'string' || typeof node === 'number') return String(node);
  if (Array.isArray(node)) return node.map(textContent).join('');
  if (isValidElement<{ children?: ReactNode }>(node)) return textContent(node.props.children);
  return '';
}

function findAccentStrip(tree: ReactNode) {
  const strips = findElements(
    tree,
    (el) =>
      el.type === 'div' &&
      typeof el.props.className === 'string' &&
      el.props.className.includes('rounded-t-xl') &&
      el.props.className.includes('h-1'),
  );
  expect(strips).toHaveLength(1);
  return strips[0];
}

afterEach(() => {
  vi.clearAllMocks();
});

describe('ConnectionForm accent validation (security-hardening 6.3)', () => {
  it('initializes with the default accent when editing a host with a bad or null stored accent', () => {
    for (const bad of [...REFUSED_ACCENTS, null]) {
      const tree = renderForm(makeConnection(bad));
      const strip = findAccentStrip(tree);
      const style = strip.props.style as { background?: string } | undefined;
      expect(style?.background, JSON.stringify(bad)).toBe(EXPECTED_DEFAULT_ACCENT);

      const defaultSwatch = findElements(
        tree,
        (el) =>
          el.type === 'button' &&
          (el.props.style as { background?: string } | undefined)?.background === EXPECTED_DEFAULT_ACCENT,
      );
      expect(defaultSwatch).toHaveLength(1);
      expect((defaultSwatch[0].props.style as { borderColor?: string }).borderColor).toBe('white');
    }
  });

  it('initializes with the default accent when creating a new host', () => {
    const tree = renderForm(null);
    const strip = findAccentStrip(tree);
    expect((strip.props.style as { background?: string }).background).toBe(EXPECTED_DEFAULT_ACCENT);
  });

  it('preserves valid #rgb, #rrggbb, and #rrggbbaa accents in the initial strip', () => {
    for (const valid of ACCEPTED_ACCENTS) {
      const tree = renderForm(makeConnection(valid));
      const strip = findAccentStrip(tree);
      expect((strip.props.style as { background?: string }).background, valid).toBe(valid);
    }
  });

  it('saves the default accent rather than a bad stored accent on submit', async () => {
    const conn = makeConnection('url(https://evil.example/x)');
    storeMocks.updateConnection.mockResolvedValue({ ...conn, colorAccent: EXPECTED_DEFAULT_ACCENT });
    storeMocks.fetchTree.mockResolvedValue(undefined);
    const onClose = vi.fn();

    const tree = renderForm(conn, onClose);
    const saveButtons = findElements(
      tree,
      (el) => el.type === Button && textContent(el.props.children as ReactNode).trim() === 'Save Changes',
    );
    expect(saveButtons).toHaveLength(1);
    const onClick = saveButtons[0].props.onClick as () => Promise<void>;
    await onClick();

    expect(storeMocks.updateConnection).toHaveBeenCalledTimes(1);
    const [, payload] = storeMocks.updateConnection.mock.calls[0];
    expect(payload.colorAccent).toBe(EXPECTED_DEFAULT_ACCENT);
  });
});
