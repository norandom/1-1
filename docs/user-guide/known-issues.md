# Known issues

## AMD graphics drivers on Windows: H.264 decoding without a copy

Both were seen in automated tests on an AMD Radeon 890M (8 December 2026), not in a real session:

- After about a hundred H.264 decoders had been made and dropped in one process, new decoders stopped giving pictures.
- A test process rarely crashed with an access violation (about 3 in 1,000 runs) when several graphics devices were made and dropped at once. The app has one graphics device, and the crash was not seen in the app.

The maintainer puts both down to the AMD driver (9 December 2026). AMD has not confirmed it, and neither was investigated further.

To keep the app from using the hardware decoder on an AMD adapter, set `ONE_ONE_H264_PICTURE=cpu` before starting the app: pictures are then decoded with Cisco's OpenH264 instead.
