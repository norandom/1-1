import { isValidElement, type ReactElement, type ReactNode } from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { ConnectionConfig } from '../../types';

const hookDriver = vi.hoisted(() => ({
  active: false,
}));

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>();
  const hooks = {
    useCallback<T extends (...args: never[]) => unknown>(fn: T, deps: readonly unknown[]) {
      if (!hookDriver.active) return actual.useCallback(fn, deps);
      return fn;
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

const storeState = vi.hoisted(() => ({
  showQuickConnect: false,
  setShowQuickConnect: vi.fn<(show: boolean) => void>(),
  connections: [] as ConnectionConfig[],
}));

vi.mock('../../stores/sessionStore', () => ({
  useSessionStore: <T>(
    selector: (state: {
      showQuickConnect: boolean;
      setShowQuickConnect: (show: boolean) => void;
    }) => T,
  ) =>
    selector({
      showQuickConnect: storeState.showQuickConnect,
      setShowQuickConnect: storeState.setShowQuickConnect,
    }),
}));

vi.mock('../../stores/connectionStore', () => ({
  useConnectionStore: <T>(selector: (state: { connections: ConnectionConfig[] }) => T) =>
    selector({ connections: storeState.connections }),
}));

vi.mock('../../hooks/useConnectAction', () => ({
  useConnectAction: () => ({
    connect: vi.fn(),
    connectById: vi.fn(),
  }),
}));

import { Monitor } from 'lucide-react';
import { CommandItem } from '@/components/ui/command';
import { QuickConnect } from './QuickConnect';

const EXPECTED_DEFAULT_ACCENT = '#6366f1';

const SIX_DIGIT_ACCENTS = ['#ff8800', '#FF8800', '#aB12cD'] as const;
const NON_SIX_DIGIT_VALID_ACCENTS = [
  '#abc',
  '#ABC',
  '#aBc',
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

function makeConnection(id: string, colorAccent: string | null): ConnectionConfig {
  return {
    id,
    name: `Host ${id}`,
    host: `${id}.invalid`,
    port: 3389,
    username: 'dev',
    domain: '',
    colorAccent,
    tags: [],
    displayWidth: 1920,
    displayHeight: 1080,
    fontSmoothing: true,
    createdAt: '2026-01-01T00:00:00Z',
    updatedAt: '2026-01-01T00:00:00Z',
    libraryId: 'lib-1',
  };
}

function renderQuickConnect(): ReactNode {
  hookDriver.active = true;
  try {
    return QuickConnect();
  } finally {
    hookDriver.active = false;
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

function getItemStyles(tree: ReactNode, id: string) {
  const items = findElements(tree, (el) => el.type === CommandItem && el.props.value === id);
  expect(items, `item ${id}`).toHaveLength(1);
  const item = items[0];

  const iconBoxes = findElements(
    item,
    (el) =>
      el.type === 'div' &&
      typeof el.props.className === 'string' &&
      el.props.className.includes('w-8 h-8 rounded-lg'),
  );
  expect(iconBoxes, `icon box for ${id}`).toHaveLength(1);

  const monitors = findElements(iconBoxes[0], (el) => el.type === Monitor);
  expect(monitors, `Monitor icon for ${id}`).toHaveLength(1);

  return {
    background: (iconBoxes[0].props.style as { background?: string } | undefined)?.background,
    color: (monitors[0].props.style as { color?: string } | undefined)?.color,
  };
}

afterEach(() => {
  storeState.showQuickConnect = false;
  storeState.connections = [];
  vi.clearAllMocks();
});

describe('QuickConnect accent validation (security-hardening 6.3)', () => {
  it('shows the default accent and its translucent variant for bad or missing stored accents', () => {
    const cases: Array<[string, string | null]> = [
      ...REFUSED_ACCENTS.map((bad, idx): [string, string | null] => [`bad-${idx}`, bad]),
      ['null-accent', null],
    ];
    storeState.showQuickConnect = true;
    storeState.connections = cases.map(([id, accent]) => makeConnection(id, accent));

    const tree = renderQuickConnect();
    for (const [id, raw] of cases) {
      const styles = getItemStyles(tree, id);
      expect(styles.color, JSON.stringify(raw)).toBe(EXPECTED_DEFAULT_ACCENT);
      expect(styles.background, JSON.stringify(raw)).toBe(`${EXPECTED_DEFAULT_ACCENT}22`);
    }
  });

  it('derives the translucent background with a 22 suffix for valid 6-digit accents', () => {
    storeState.showQuickConnect = true;
    storeState.connections = SIX_DIGIT_ACCENTS.map((accent, idx) =>
      makeConnection(`six-${idx}`, accent),
    );

    const tree = renderQuickConnect();
    SIX_DIGIT_ACCENTS.forEach((accent, idx) => {
      const styles = getItemStyles(tree, `six-${idx}`);
      expect(styles.color, accent).toBe(accent);
      expect(styles.background, accent).toBe(`${accent}22`);
    });
  });

  it('does not append a 22 suffix for valid 3-digit (#rgb) or 8-digit (#rrggbbaa) accents', () => {
    storeState.showQuickConnect = true;
    storeState.connections = NON_SIX_DIGIT_VALID_ACCENTS.map((accent, idx) =>
      makeConnection(`other-${idx}`, accent),
    );

    const tree = renderQuickConnect();
    NON_SIX_DIGIT_VALID_ACCENTS.forEach((accent, idx) => {
      const styles = getItemStyles(tree, `other-${idx}`);
      expect(styles.color, accent).toBe(accent);
      expect(styles.background, accent).toBeUndefined();
    });
  });
});
