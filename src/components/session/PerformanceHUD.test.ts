import { createElement } from 'react';
import { afterEach, describe, expect, it } from 'vitest';
import { renderToStaticMarkup } from 'react-dom/server';
import { PerformanceHUD } from './PerformanceHUD';
import { useSessionStore } from '../../stores/sessionStore';

afterEach(() => { useSessionStore.getInitialState().showPerformanceHud = false; });

describe('network performance details', () => {
  it('reports unknown without transport measurements or observed codecs', () => {
    useSessionStore.getInitialState().showPerformanceHud = true;
    const html = renderToStaticMarkup(createElement(PerformanceHUD, { fps: 0, latency: 0, resolution: '800x600' }));
    expect(html).toContain('Receive');
    expect(html).toContain('Send');
    expect(html.match(/Unknown/g)).toHaveLength(5); // four values plus explanation
    expect(html).not.toContain('0 B/s');
  });

  it('shows directional byte rates, totals, observation and measurement boundary', () => {
    useSessionStore.getInitialState().showPerformanceHud = true;
    const html = renderToStaticMarkup(createElement(PerformanceHUD, { fps: 20, latency: 30, resolution: '1920x1080',
      network: { rxBytes: 1048576, txBytes: 2048, rxBytesPerSecond: 1536, txBytesPerSecond: 32.4 },
      graphics: { channels: ['egfx'], codecs: ['rfx-progressive', 'clearcodec'] } }));
    expect(html).toContain('1.5 KiB/s');
    expect(html).toContain('32 B/s');
    expect(html).toContain('Received 1.0 MiB');
    expect(html).toContain('Sent 2.0 KiB');
    expect(html).toContain('rfx-progressive, clearcodec');
    expect(html).toContain('Channel: egfx');
    // The display path is asked asynchronously; the first render shows the canvas.
    expect(html).toContain('Renderer: web canvas');
    expect(html).toContain('Excludes TCP/IP headers, retransmissions');
    expect(html).toContain('Totals reset on reconnect');
  });

  it('shows the graphics choice in force with the decoder, or why H.264 is not offered', () => {
    useSessionStore.getInitialState().showPerformanceHud = true;
    const render = (graphics: Parameters<typeof PerformanceHUD>[0]['graphics']) =>
      renderToStaticMarkup(createElement(PerformanceHUD, { fps: 20, latency: 30, resolution: '1920x1080', graphics }));
    const decoding = render({ channels: ['egfx'], codecs: ['avc444'], choice: 'avc444', decoder: 'Cisco OpenH264 2.7.0' });
    expect(decoding).toContain('Codecs: avc444');
    expect(decoding).toContain('Graphics: H.264 AVC444 · Cisco OpenH264 2.7.0');
    expect(decoding).not.toContain('not offered');
    const missing = render({
      channels: ['egfx'], codecs: ['clearcodec'], choice: 'automatic',
      h264NotOffered: 'decoder not installed — download it in Settings',
    });
    expect(missing).toContain('Graphics: Automatic');
    expect(missing).toContain('H.264 not offered: decoder not installed — download it in Settings');
    expect(missing).not.toContain('Picture:');
  });

  it('shows the picture path next to the decoder when H.264 is in force', () => {
    useSessionStore.getInitialState().showPerformanceHud = true;
    const render = (graphics: Parameters<typeof PerformanceHUD>[0]['graphics']) =>
      renderToStaticMarkup(createElement(PerformanceHUD, { fps: 20, latency: 30, resolution: '1920x1080', graphics }));
    const base = { channels: ['egfx'], codecs: ['avc444'], choice: 'avc444' as const, decoder: 'Cisco OpenH264 2.7.0' };
    const paths = [
      ['noCopy', 'Picture: no copy'],
      ['gpuConversion', 'Picture: conversion on the GPU'],
      ['cpuConversion', 'Picture: conversion on the CPU'],
    ] as const;
    for (const [picturePath, line] of paths) {
      const bare = render({ ...base, picturePath });
      expect(bare).toContain(`>${line}<`);
      const reasoned = render({ ...base, picturePath, picturePathReason: 'the canvas shows the session' });
      expect(reasoned).toContain(`>${line} · the canvas shows the session<`);
      expect(reasoned.indexOf('Graphics: H.264 AVC444')).toBeLessThan(reasoned.indexOf('Picture:'));
    }
    expect(render(base)).not.toContain('Picture:');
  });
});
