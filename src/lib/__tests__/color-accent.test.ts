import { describe, expect, it } from 'vitest';
import {
  DEFAULT_ACCENT,
  accentOrDefault,
  isAccent,
  translucentAccent,
} from '../color-accent';

// Same accepted and refused vectors as Rust's `store::connections` tests
// (`src-tauri/src/store/connections.rs`) plus the cases listed in design.md.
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

const REFUSED_STRING_ACCENTS = [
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
  '#ff0000\r\n',
] as const;

const REFUSED_NON_STRINGS: readonly unknown[] = [
  null,
  undefined,
  123,
  true,
  { hex: '#ff0000' },
  ['#ff0000'],
];

describe('color-accent (security-hardening 6.1, 6.3, 6.4)', () => {
  it('defines a valid 6-digit hex default accent', () => {
    expect(DEFAULT_ACCENT).toBe('#6366f1');
    expect(isAccent(DEFAULT_ACCENT)).toBe(true);
    expect(DEFAULT_ACCENT).toHaveLength(7);
  });

  it('accepts #rgb, #rrggbb, and #rrggbbaa hex values in either case', () => {
    for (const valid of ACCEPTED_ACCENTS) {
      expect(isAccent(valid), valid).toBe(true);
    }
  });

  it('refuses CSS values, wrong lengths, non-hex characters, whitespace, and non-strings', () => {
    for (const invalid of REFUSED_STRING_ACCENTS) {
      expect(isAccent(invalid), JSON.stringify(invalid)).toBe(false);
    }
    for (const nonString of REFUSED_NON_STRINGS) {
      expect(isAccent(nonString), String(nonString)).toBe(false);
    }
  });

  it('returns the accent when valid and DEFAULT_ACCENT for any other value', () => {
    for (const valid of ACCEPTED_ACCENTS) {
      expect(accentOrDefault(valid), valid).toBe(valid);
    }
    for (const invalid of REFUSED_STRING_ACCENTS) {
      expect(accentOrDefault(invalid), JSON.stringify(invalid)).toBe(DEFAULT_ACCENT);
    }
    expect(accentOrDefault(null)).toBe(DEFAULT_ACCENT);
    expect(accentOrDefault(undefined)).toBe(DEFAULT_ACCENT);
    expect(accentOrDefault(123 as unknown as string)).toBe(DEFAULT_ACCENT);
  });

  it('derives the translucent variant only from a six-digit (#rrggbb) value', () => {
    for (const sixDigit of ['#ff8800', '#FF8800', '#aB12cD']) {
      expect(translucentAccent(sixDigit), sixDigit).toBe(`${sixDigit}22`);
    }

    // Missing or invalid accents fall back to DEFAULT_ACCENT (#6366f1), which is 7 chars.
    expect(translucentAccent(null)).toBe(`${DEFAULT_ACCENT}22`);
    expect(translucentAccent(undefined)).toBe(`${DEFAULT_ACCENT}22`);
    for (const invalid of REFUSED_STRING_ACCENTS) {
      expect(translucentAccent(invalid), JSON.stringify(invalid)).toBe(`${DEFAULT_ACCENT}22`);
    }

    // 3-digit (#rgb) and 8-digit (#rrggbbaa) accents never get a '22' suffix appended.
    for (const nonSixDigit of ['#abc', '#ABC', '#aBc', '#11223344', '#AABBCCDD', '#12ab34EF']) {
      expect(translucentAccent(nonSixDigit), nonSixDigit).toBeUndefined();
    }
  });
});
