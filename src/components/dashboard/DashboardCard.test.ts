import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { describe, expect, it, vi } from 'vitest';
import type { ConnectionConfig } from '../../types';
import type { DashboardCardModel } from '../../lib/dashboard-view';
import { DashboardCard } from './DashboardCard';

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

function makeCard(): DashboardCardModel {
  return {
    connectionId: 'conn-1',
    name: 'Build Box',
    host: 'build.invalid',
    status: 'disconnected',
    statusText: 'Disconnected',
  };
}

function makeDetail(colorAccent: string | null): ConnectionConfig {
  return {
    id: 'conn-1',
    name: 'Build Box',
    host: 'build.invalid',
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

describe('DashboardCard accent validation (security-hardening 6.3)', () => {
  it('renders the default accent strip when the stored accent fails the hex rule or is absent', () => {
    for (const bad of [...REFUSED_ACCENTS, null]) {
      const html = renderToStaticMarkup(
        createElement(DashboardCard, {
          card: makeCard(),
          detail: makeDetail(bad),
          onConnect: vi.fn(),
        }),
      );
      expect(html, JSON.stringify(bad)).toContain(
        `class="h-[3px] w-full" style="background:${EXPECTED_DEFAULT_ACCENT}"`,
      );
      if (bad) {
        expect(html, JSON.stringify(bad)).not.toContain(`style="background:${bad}"`);
      }
    }

    const withoutDetail = renderToStaticMarkup(
      createElement(DashboardCard, {
        card: makeCard(),
        onConnect: vi.fn(),
      }),
    );
    expect(withoutDetail).toContain(
      `class="h-[3px] w-full" style="background:${EXPECTED_DEFAULT_ACCENT}"`,
    );
  });

  it('renders valid #rgb, #rrggbb, and #rrggbbaa accents as provided', () => {
    for (const valid of ACCEPTED_ACCENTS) {
      const html = renderToStaticMarkup(
        createElement(DashboardCard, {
          card: makeCard(),
          detail: makeDetail(valid),
          onConnect: vi.fn(),
        }),
      );
      expect(html, valid).toContain(`class="h-[3px] w-full" style="background:${valid}"`);
    }
  });
});
