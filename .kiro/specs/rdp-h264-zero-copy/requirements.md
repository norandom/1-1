# H.264 pictures on the GPU

## Introduction

Since v0.2.0-beta.1 a host can be set to H.264 (AVC420 or AVC444). Every H.264 frame then takes a round trip through main memory: the decoder yields YUV, the CPU converts it to RGBA, and the native layer uploads the result to the GPU again. This holds for every decoder: Cisco's OpenH264 in software on all three systems, and VA-API on Linux, whose picture is read back from the GPU first. The native layer can already convert YUV 4:2:0 on the GPU, exact against the CPU conversion, but no session feeds it.

This spec removes the round trip for H.264 only, in two steps, on Windows, Linux and macOS:

- **Step 1, conversion on the GPU.** A decoded picture reaches the native layer as YUV and is converted there. Shared by all platforms and all decoders.
- **Step 2, no copy from a hardware decoder.** Where the system decodes H.264 on the GPU, the picture stays there until it is shown. Per platform only the decoder and the hand-over of its picture differ.

The maintainer's aim (5 December 2026): the same interfaces on all platforms, so that each platform adds little code.

## Boundary

In scope: how an H.264 picture gets from the decoder to the screen on the native layer; decoding with the system's own hardware decoder on Windows and macOS, and without the read-back on Linux; what the session's details say about it; the measurements that decide what becomes the default.

Out of scope: every other codec (ClearCodec, planar, RemoteFX, RemoteFX Progressive, the caches), which keep their pixels in main memory and the upload of changed areas; the canvas renderer, which keeps today's path; what 1-1 advertises to a host and the per-host Graphics setting (`rdp-terminal-graphics`); new settings in the UI; H.264 encoding; video redirection (MS-RDPEVOR).

Adjacent expectations: the native layer, its choice and its fallback to the canvas belong to `rdp-native-renderer` and keep their behavior. The decoders of `rdp-terminal-graphics` (Cisco's OpenH264, VA-API through GStreamer) stay available as they are. IronRDP stays the only RDP stack: where a step needs pictures in a form upstream does not hand out, the change is proposed upstream.

## Requirements

### 1. The same picture as today

1. For the same H.264 data, 1-1 shall show the same pixels with either step as with today's path, for AVC420 and for AVC444.
2. When a graphics command reads from an area that an H.264 picture filled (a copy within or between surfaces, a copy into the cache), 1-1 shall produce the same result as today's path.
3. When another codec draws over an area that an H.264 picture filled, or an H.264 picture over an area of another codec, 1-1 shall show both as today's path does.
4. If a case of criteria 1 to 3 cannot be served with a step, 1-1 shall use today's path for it rather than show a different picture.
5. 1-1 shall keep every feature that reads a session's picture today working with the same content while a step is in use.

### 2. Step 1: conversion on the GPU

1. While a session is shown by the native layer and its host sends H.264, 1-1 shall convert the decoded picture on the GPU and not on the CPU.
2. Step 1 shall work with every H.264 decoder 1-1 has, the software decoder included, on Windows, Linux and macOS.
3. Step 1 shall apply to AVC420 and to AVC444.
4. While a session is shown by the canvas renderer, 1-1 shall use today's path.

### 3. Step 2: no copy from a hardware decoder

1. Where the system offers a hardware H.264 decoder and the session is shown by the native layer, 1-1 shall decode with it and show the picture without bringing it back to main memory.
2. Step 2 shall be offered on Windows, on Linux and on macOS.
3. 1-1 shall use only decoders that the system already provides for step 2 on Windows and macOS; it shall download and bundle nothing for them.
4. If the system has no hardware decoder, or none is free for a further session, 1-1 shall decode as it does today and still apply step 1.
5. If the decoder's picture cannot be used by the GPU that shows the session, 1-1 shall decode as it does today and still apply step 1.
6. The hardware decoder shall return every picture for the data it was given (no held-back picture), and its output shall match the Cisco decoder's on the test streams of `rdp-terminal-graphics` requirement 6.2.

### 4. Choice of decoder and path

1. When a session with H.264 starts, 1-1 shall choose by itself in this order: step 2, then step 1 with the decoder of `rdp-terminal-graphics`, then today's path.
2. 1-1 shall add no setting to the UI for this choice; the per-host Graphics setting and what 1-1 advertises shall not change.
3. Where an environment variable asks for it, 1-1 shall use today's path, or step 1 without step 2, so that the paths can be measured and compared on one machine.
4. A change of the path shall never change which codec the host is asked for.

### 5. Failures

1. If a step cannot start for a session, 1-1 shall connect with the next path of requirement 4.1 and shall not fail the connection.
2. If a step fails while a session runs, 1-1 shall continue the session on the next path of requirement 4.1 without an action by the user, and shall not leave a damaged picture on the screen.
3. When the native layer falls back to the canvas while a session with H.264 runs, 1-1 shall show the complete current picture on the canvas without reconnecting, as `rdp-native-renderer` requires.
4. When a path was left because of a failure, the session's details shall give the reason.

### 6. Session details

1. While a host sends H.264, the session's details shall name the decoder in use and the path of the picture: no copy, conversion on the GPU, or conversion on the CPU.
2. The status overlay shall keep naming the codec the server uses, as today.

### 7. Shared across platforms

1. Step 1 shall behave the same on Windows, Linux and macOS, and shall need nothing that only one platform has.
2. A platform on which step 2 is not available or not yet adopted shall run step 1 unchanged.
3. Adopting step 2 on one platform shall not change the behavior of the other two.
4. The choice of path, the failure handling and the session details of requirements 4 to 6 shall be the same on all three platforms.

### 8. Upstream

1. 1-1 shall not carry a fork of IronRDP for either step.
2. Where a step needs a change in upstream IronRDP, 1-1 shall propose it upstream with the measurement that motivates it, and shall adopt it only through a released version.
3. While such a release is missing, 1-1 shall keep today's path for the cases that depend on it.

### 9. Measurement and adoption

1. Before step 1 is built, the round trip shall be measured on release builds: CPU time per session and time from received data to shown picture, for AVC420 and AVC444, with the terminal workloads of `rdp-terminal-graphics` requirement 1.2, a window drag and a playing video.
2. The same measurement shall be repeated after each step, on each platform, at the same resolution and against the same host; results go to `measurements.md` in this spec.
3. A step shall become the default on a platform only if the measurement shows less CPU time per session there and no longer time to the shown picture.
4. If a step does not qualify on a platform, today's path shall stay the default there, and the result shall be recorded.

### 10. Verification per platform

1. Each step shall be checked on its own platform with a real host that sends H.264, a Windows host and an xrdp host; a check on one platform shall not stand for another.
2. The checks shall include several sessions at once, a resize, a reconnect, a monitor with another scale, and the injected failure of the native layer.
3. Results shall be recorded per platform in `validation.md` in this spec, naming what was not checked.
