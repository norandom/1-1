/**
 * Performance HUD value formatting extracted from `PerformanceHUD`
 * (task 3.4 characterization): pure classification/formatting moves,
 * rewired into the component with identical semantics.
 */

import type { GraphicsObservation, HostProfile, PicturePath } from '../types';

export function formatBandwidth(bps: number): string {
  if (bps < 1024) return `${Math.round(bps)} B/s`;
  if (bps < 1024 * 1024) return `${(bps / 1024).toFixed(1)} KiB/s`;
  return `${(bps / (1024 * 1024)).toFixed(1)} MiB/s`;
}

export type HudTrendLevel = 'good' | 'medium' | 'bad';

export function fpsLevel(fps: number): HudTrendLevel {
  return fps >= 24 ? 'good' : fps >= 15 ? 'medium' : 'bad';
}

export function latencyLevel(latency: number): HudTrendLevel {
  return latency < 50 ? 'good' : latency < 150 ? 'medium' : 'bad';
}

const GRAPHICS_IN_FORCE: Record<HostProfile['graphics'], string> = {
  automatic: 'Automatic',
  avc420: 'H.264 AVC420',
  avc444: 'H.264 AVC444',
  remotefx: 'RemoteFX',
};

const PICTURE_PATH: Record<PicturePath, string> = {
  noCopy: 'no copy',
  gpuConversion: 'conversion on the GPU',
  cpuConversion: 'conversion on the CPU',
};

/**
 * The graphics choice in force and, for H.264, the decoder in use or why
 * H.264 is not offered (spec rdp-terminal-graphics, requirements 4.3, 4.7),
 * and the picture path with its reason (spec rdp-h264-zero-copy,
 * requirements 5.4, 6.1).
 */
export function graphicsDetails(
  graphics?: GraphicsObservation,
): { setting: string | null; notOffered: string | null; picture: string | null } {
  const choice = graphics?.choice ? GRAPHICS_IN_FORCE[graphics.choice] : null;
  const path = graphics?.picturePath ? `Picture: ${PICTURE_PATH[graphics.picturePath]}` : null;
  return {
    setting: choice && graphics?.decoder ? `${choice} · ${graphics.decoder}` : choice,
    notOffered: graphics?.h264NotOffered ? `H.264 not offered: ${graphics.h264NotOffered}` : null,
    picture: path && graphics?.picturePathReason ? `${path} · ${graphics.picturePathReason}` : path,
  };
}
