import { describe, expect, it } from 'vitest';

import type { PicturePath } from '../../types';
import { formatBandwidth, fpsLevel, graphicsDetails, latencyLevel } from '../hud-format';

describe('formatBandwidth', () => {
  it('formats byte rates below 1 KiB', () => {
    expect(formatBandwidth(0)).toBe('0 B/s');
    expect(formatBandwidth(1023)).toBe('1023 B/s');
  });

  it('formats KiB/s and MiB/s at their boundaries', () => {
    expect(formatBandwidth(1024)).toBe('1.0 KiB/s');
    expect(formatBandwidth(1536)).toBe('1.5 KiB/s');
    expect(formatBandwidth(1024 * 1024 - 1)).toBe('1024.0 KiB/s');
    expect(formatBandwidth(1024 * 1024)).toBe('1.0 MiB/s');
    expect(formatBandwidth(3 * 1024 * 1024)).toBe('3.0 MiB/s');
  });
});

describe('fpsLevel', () => {
  it('classifies at the 24 and 15 fps thresholds', () => {
    expect(fpsLevel(24)).toBe('good');
    expect(fpsLevel(60)).toBe('good');
    expect(fpsLevel(23)).toBe('medium');
    expect(fpsLevel(15)).toBe('medium');
    expect(fpsLevel(14)).toBe('bad');
    expect(fpsLevel(0)).toBe('bad');
  });
});

describe('latencyLevel', () => {
  it('classifies at the 50 ms and 150 ms thresholds', () => {
    expect(latencyLevel(0)).toBe('good');
    expect(latencyLevel(49)).toBe('good');
    expect(latencyLevel(50)).toBe('medium');
    expect(latencyLevel(149)).toBe('medium');
    expect(latencyLevel(150)).toBe('bad');
  });
});

describe('graphicsDetails', () => {
  it('names the choice in force and, for H.264, the decoder or why it is not offered', () => {
    expect(graphicsDetails(undefined)).toEqual({ setting: null, notOffered: null, picture: null });
    expect(graphicsDetails({ channels: [], codecs: [] })).toEqual({ setting: null, notOffered: null, picture: null });
    expect(graphicsDetails({ channels: ['egfx'], codecs: ['clearcodec'], choice: 'automatic' }))
      .toEqual({ setting: 'Automatic', notOffered: null, picture: null });
    expect(graphicsDetails({ channels: ['egfx'], codecs: ['avc444'], choice: 'avc444', decoder: 'Cisco OpenH264 2.7.0' }))
      .toEqual({ setting: 'H.264 AVC444 · Cisco OpenH264 2.7.0', notOffered: null, picture: null });
    expect(graphicsDetails({
      channels: ['egfx'], codecs: ['clearcodec'], choice: 'automatic', decoder: null,
      h264NotOffered: 'decoder not installed — download it in Settings',
    })).toEqual({ setting: 'Automatic', notOffered: 'H.264 not offered: decoder not installed — download it in Settings', picture: null });
    expect(graphicsDetails({ channels: [], codecs: [], choice: 'remotefx' }).setting).toBe('RemoteFX');
  });

  it('names the picture path, with its reason when there is one, and nothing without H.264 in force', () => {
    const picture = (picturePath?: PicturePath | null, picturePathReason?: string | null) =>
      graphicsDetails({ channels: ['egfx'], codecs: ['avc444'], choice: 'avc444', picturePath, picturePathReason }).picture;
    expect(picture(undefined)).toBeNull();
    expect(picture(null, 'ignored without a path')).toBeNull();
    expect(picture('noCopy')).toBe('Picture: no copy');
    expect(picture('gpuConversion')).toBe('Picture: conversion on the GPU');
    expect(picture('cpuConversion')).toBe('Picture: conversion on the CPU');
    expect(picture('cpuConversion', '')).toBe('Picture: conversion on the CPU');
    expect(picture('noCopy', 'the default for AVC444 on this platform'))
      .toBe('Picture: no copy · the default for AVC444 on this platform');
    expect(picture('gpuConversion', 'chosen with ONE_ONE_H264_PICTURE'))
      .toBe('Picture: conversion on the GPU · chosen with ONE_ONE_H264_PICTURE');
    expect(picture('cpuConversion', 'the canvas shows the session'))
      .toBe('Picture: conversion on the CPU · the canvas shows the session');
    expect(graphicsDetails(undefined).picture).toBeNull();
  });
});
