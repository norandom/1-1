import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { expect, it } from 'vitest';
import { DEFAULT_HOST_PROFILE } from '../host-profile';
import { experiencePreset, presetName, VISUAL_OPTIONS, NETWORK_OPTIONS } from '../host-experience';
import { HostProfileFields } from '../../components/connections/HostProfileFields';
import { SessionCanvas } from '../../components/session/SessionCanvas';
it('exposes graphics requests with scope help and preserves them across visual presets', () => {
  const profile = { ...DEFAULT_HOST_PROFILE, colorDepth: '16' as const, bulkCompression: 'rdp61' as const, idlePreview: true };
  for (const preset of ['low', 'balanced', 'quality'] as const) {
    expect({ ...profile, ...experiencePreset(preset).hostProfile }).toMatchObject({ colorDepth: '16', bulkCompression: 'rdp61', idlePreview: true });
  }
  const html = renderToStaticMarkup(createElement(HostProfileFields, { profile, fontSmoothing: true, onChange: () => {} }));
  for (const label of ['15-bit', '16-bit', '24-bit', '32-bit', 'MPPC 8 KB', 'MPPC 64 KB', 'NCRUSH', 'XCRUSH']) expect(html).toContain(label);
  expect(html).toContain('standard bitmap');
  expect(html).toContain('aria-label="Idle preview after 5 minutes"');
  expect(html).toContain('Reconnect');
});

it('offers the graphics choice with help that says which values need the decoder', () => {
  const html = renderToStaticMarkup(createElement(HostProfileFields, { profile: { ...DEFAULT_HOST_PROFILE, graphics: 'avc420' }, fontSmoothing: true, onChange: () => {} }));
  for (const value of ['automatic', 'avc420', 'avc444', 'remotefx']) expect(html).toContain(`value="${value}"`);
  expect(html).toMatch(/<option value="avc420" selected="">/);
  expect(html).toContain('aria-describedby="graphics-help"');
  for (const words of ['ClearCodec', 'GStreamer', 'OpenH264', 'app settings', 'lossy']) expect(html).toContain(words);
  expect({ ...DEFAULT_HOST_PROFILE, graphics: 'remotefx' as const, ...experiencePreset('low').hostProfile }.graphics).toBe('remotefx');
});

it('presets keep display and network choices independent while retaining explicit visual requests', () => {
  const profile = { ...DEFAULT_HOST_PROFILE, displayMode: 'native' as const, resizeMode: 'fixed' as const, networkHint: 'satellite' as const };
  const low = experiencePreset('low');
  const chosen = { ...profile, ...low.hostProfile };
  expect(chosen).toMatchObject({ displayMode: 'native', resizeMode: 'fixed', networkHint: 'satellite', fullWindowDrag: false, cursorBlinking: false });
  expect(low.fontSmoothing).toBe(false);
  expect(presetName(chosen, false)).toBe('low');
  expect(presetName({ ...chosen, themes: true }, false)).toBe('');
  expect(experiencePreset('balanced')).toMatchObject({ fontSmoothing: true, hostProfile: { fullWindowDrag: true, wallpaper: false } });
  expect(Object.values(experiencePreset('quality').hostProfile).every(Boolean)).toBe(true);
});

it('host settings expose all supported visual flags and network hints with linked help', () => {
  const html = renderToStaticMarkup(createElement(HostProfileFields, { profile: { ...DEFAULT_HOST_PROFILE }, fontSmoothing: false, onChange: () => {} }));
  for (const [, label] of [...VISUAL_OPTIONS, ...NETWORK_OPTIONS]) expect(html).toContain(label);
  expect(html).toContain('id="host-fontSmoothing"');
  expect(html).toContain('aria-describedby="experience-help composition-help"');
  expect(html).toContain('Server policy can override');
  expect(html).toContain('not a bandwidth limit');
  expect(html).toContain('data-state="unchecked"');
});

it('connected canvas uses the full viewport without a display-control row', () => {
  const noop = () => {};
  const html = renderToStaticMarkup(createElement(SessionCanvas, {
    status: 'connected', displayMode: 'native', surfaceWidth: 1920, surfaceHeight: 1080,
    subscribeToFrames: () => noop, onKeyDown: noop, onKeyUp: noop, onMouseMove: noop,
    onMouseDown: noop, onMouseUp: noop, onWheel: noop,
  }));
  expect(html).toContain('<canvas');
  expect(html).toContain('image-rendering:pixelated');
  expect(html).not.toContain('<select');
  expect(html).not.toContain('Display size');
});

it('rates every Graphics value in the codec guide behind a (?) next to the select', async () => {
  const { GRAPHICS_GUIDE, GRAPHICS_OPTIONS } = await import('../host-experience');
  expect(GRAPHICS_GUIDE.map((row) => row.value)).toEqual(GRAPHICS_OPTIONS.map(([value]) => value));
  for (const row of GRAPHICS_GUIDE) {
    for (const score of [row.text, row.motion, row.bandwidth]) expect([1, 2, 3]).toContain(score);
    expect(row.goodFor.length).toBeGreaterThan(10);
  }
  // Text is what 1-1 is for: Automatic keeps the best text score.
  expect(GRAPHICS_GUIDE.find((row) => row.value === 'automatic')?.text).toBe(3);
  const html = renderToStaticMarkup(createElement(HostProfileFields, { profile: DEFAULT_HOST_PROFILE, fontSmoothing: false, onChange: () => {} }));
  expect(html).toContain('aria-label="What each codec is good for"');
  expect(html).toContain('for="host-graphics"');
});

it('describes hardened Legacy security accurately without claiming the host cannot be checked', () => {
  const html = renderToStaticMarkup(createElement(HostProfileFields, { profile: { ...DEFAULT_HOST_PROFILE, security: 'legacy' }, fontSmoothing: false, onChange: () => {} }));
  expect(html).toContain('value="automatic"');
  expect(html).toContain('value="legacy"');
  expect(html).toContain('128-bit RC4');
  expect(html).toContain('no password is sent until you review and confirm');
  expect(html).not.toMatch(/host not verified/i);
  expect(html).not.toMatch(/not authenticated/i);
  expect(html).not.toMatch(/no check that the host/i);
});
