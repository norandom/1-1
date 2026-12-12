/**
 * Single accent-colour validation rule for the window, mirroring the backend's
 * `ColorAccent::parse` (`src-tauri/src/store/connections.rs`).
 */

export const DEFAULT_ACCENT = '#6366f1';

/** `#rgb`, `#rrggbb`, or `#rrggbbaa`, ASCII hex digits in either case. */
const ACCENT_PATTERN = /^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$/;

/** True only for `#rgb`, `#rrggbb`, or `#rrggbbaa` with ASCII hex digits. */
export function isAccent(value: unknown): value is string {
  return typeof value === 'string' && ACCENT_PATTERN.test(value);
}

/** Return `value` when it passes `isAccent`, otherwise `DEFAULT_ACCENT`. */
export function accentOrDefault(value: string | null | undefined): string {
  return isAccent(value) ? value : DEFAULT_ACCENT;
}

/**
 * Derive a translucent `#rrggbb22` background only from a six-digit hex accent
 * (`#rrggbb`). Returns `undefined` for valid 3-digit (`#rgb`) and 8-digit
 * (`#rrggbbaa`) accents so `'22'` is never appended to a non-7-character value.
 */
export function translucentAccent(value: string | null | undefined): string | undefined {
  const accent = accentOrDefault(value);
  return accent.length === 7 ? `${accent}22` : undefined;
}
