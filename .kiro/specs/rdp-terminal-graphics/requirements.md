# Terminal graphics defaults

## Introduction

1-1 is used mostly for terminals: text that must stay sharp, typing that must echo at once, and little bandwidth. This spec adopts upstream IronRDP capabilities that serve that use. Requirements 1–3 were approved by the maintainer on 20 November 2026.

Amendment of 5 December 2026 (requirements 4–9, approved by the maintainer the same day): H.264 returns, as the spec foresaw, as a per-host codec choice on top of the same codec policy. The maintainer's codec order for a host is ClearCodec, H.264 (AVC444) for text, RemoteFX, RemoteFX Progressive. The client decides only what it advertises: with H.264 off the server picks among the other graphics pipeline codecs (ClearCodec, planar, RemoteFX Progressive); with H.264 on it may also send H.264; without the graphics pipeline the client lists its bitmap codecs one by one, which is where RemoteFX can be asked for. Choices of 5 December 2026: Cisco's prebuilt OpenH264 loaded at run time, a setting with Off, AVC420 and AVC444, and all four follow-ups below in scope.

## Boundary

In scope: what 1-1 advertises by default (graphics cache size, lossless bitmap codecs for sessions without the graphics pipeline) and the measurements that decide it; a per-host graphics setting with H.264 (AVC420, AVC444) and legacy RemoteFX; the decoders behind it (Cisco OpenH264 on every OS, GStreamer VA-API as an optional decoder on Linux); RemoteFX inside the graphics pipeline; an upstream IronRDP change so AVC420 converts only the changed areas.

Out of scope: H.264 pictures on the GPU (YUV into the native layer, DMA-BUF zero-copy; needs an upstream hook that hands over YUV pictures, see `rdp-native-renderer` requirement 7), Media Foundation and VideoToolbox decoders, NSCodec (lossy, bad for text), the persistent bitmap cache (writes screen content to disk; needs a switch first), UDP transport and the glyph cache (not implemented in IronRDP 0.x).

## Requirements

### 1. Graphics cache size

1. 1-1 shall advertise the large EGFX bitmap cache (100 MB, 25,600 entries) instead of the small one (16 MB, 4,096 entries) only if measurement shows it lowers received bytes for terminal work on the Windows and xrdp hosts.
2. The measurement shall record received bytes and resident memory per session for typing, scrolling a long log, switching between terminal tabs and window switching, with both cache sizes at the same resolution.
3. If the large cache is adopted, the cache shall not be filled beyond the advertised budget, and the session details shall not change.

### 2. Lossless codecs without the graphics pipeline

1. When a session runs without EGFX, 1-1 shall advertise QOI and QOIZ (lossless, zstd-compressed) bitmap codecs in addition to today's uncompressed and planar bitmaps, if the IronRDP-based host uses them and the Windows and xrdp hosts ignore them.
2. The status overlay shall show QOI or QOIZ as the observed codec when the server uses them.

### 3. Codec policy stays the single source

1. Every graphics capability shall still come from `CodecPolicy`, so a later per-host codec choice (H.264) changes one place.
2. Diagnostics for the measurements may use an environment variable, as `ONE_ONE_SHARE_TRACE` does; no setting is added to the UI.

### 4. Per-host graphics setting

1. Each host shall have a Graphics setting with the values Automatic, H.264 AVC420, H.264 AVC444 and RemoteFX (no graphics pipeline). Automatic is the default and advertises exactly what 1-1 advertises today; hosts saved before this change read as Automatic.
2. Automatic shall advertise the graphics pipeline with H.264 disabled, so the server picks among ClearCodec, planar and RemoteFX Progressive.
3. H.264 AVC420 shall advertise the graphics pipeline with AVC420 and without AVC444; H.264 AVC444 shall advertise both. 1-1 shall not advertise H.264 when no decoder is ready, and shall then say so in the session's details instead of failing the connection.
4. RemoteFX shall connect without the graphics pipeline and list RemoteFX among the bitmap codecs, next to the lossless ones of requirement 2.
5. A change of the setting shall apply at the next connection or reconnect, as other host settings do; it shall be offered on the command line like the other host settings.
6. An H.264 frame that arrives while the host's setting does not advertise H.264 shall stay a terminal error with a clear message, as today.
7. The status overlay shall name the codec the server actually uses (for example AVC444, ClearCodec, RemoteFX), so the setting can be checked against the result.

### 5. H.264 decoder from Cisco

1. 1-1 shall decode H.264 with Cisco's prebuilt OpenH264 library, loaded at run time, never with OpenH264 compiled into 1-1, so Cisco's patent licence covers the decoder.
2. 1-1 shall download the library from Cisco only when the user asks for it (from the host's Graphics setting or the app settings), shall name the source and size before downloading, and shall make no other network request for it.
3. 1-1 shall load only the release that matches its OpenH264 bindings, verified by a SHA-256 checksum pinned per OS and architecture; a file that does not match shall not be loaded and shall be reported.
4. The library shall be kept in the app's data directory and survive updates; the app settings shall show whether it is installed and allow removing it.

### 6. Hardware decoding on Linux (optional)

1. On Linux, when GStreamer and its `va` plugin with an H.264 decoder are present, 1-1 shall decode H.264 with VA-API; otherwise it shall use the Cisco decoder of requirement 5.
2. The VA-API decoder shall return every picture for the data it was given (no held-back picture), as AVC444 requires, and its output shall match the Cisco decoder's on the spike's test streams.
3. A missing GStreamer or plugin shall never fail a connection; the session's details shall name the decoder in use.
4. Linux packages shall not require GStreamer; it is a recommended dependency.

### 7. Converting only what changed

1. 1-1 shall propose to upstream IronRDP that AVC420 converts only the changed regions of a decoded picture to RGBA, as its AVC444 path already does, with the measurement that motivates it.
2. 1-1 shall adopt the change only through a released `ironrdp-egfx`; it shall not carry a fork.

### 8. RemoteFX inside the graphics pipeline

1. A RemoteFX update (codec 0x3) inside the graphics pipeline shall be decoded and shown, not treated as an unsupported codec, since upstream decodes it.

### 9. Measurement and documentation

1. Before the setting ships, received bytes and CPU time per session shall be recorded for Automatic, AVC420, AVC444 and RemoteFX on the lamco and Windows hosts, using the terminal workloads of requirement 1.2, together with a screenshot of small text per value; results go to `measurements.md`.
2. Steering, README and ARCHITECTURE shall stop saying that H.264 is never advertised once the setting ships, and shall describe Automatic as the default for sharp text.
