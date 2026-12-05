# Terminal graphics defaults tasks

- [ ] 1. Measure the EGFX cache size
  - Add `ONE_ONE_EGFX_CACHE=large` to `CodecPolicy` with a test that the flag is the only difference. Measure as in the design on Windows and xrdp; record in `measurements.md`; decide with the maintainer.
  - _Requirements: 1.1, 1.2, 3.2_
- [ ] 2. Adopt the cache decision
  - Large adopted: remove `SMALL_CACHE` and the variable; tests pin the new advertisement. Otherwise remove the variable.
  - _Depends: 1_
  - _Requirements: 1.3, 3.1_
- [ ] 3. Check whether hypr_rdp negotiates EGFX
  - From the session log's channel observation. If it does, close requirement 2 as not applicable.
  - _Requirements: 2.1_
- [ ] 4. Advertise QOI and QOIZ for non-EGFX sessions
  - Enable the session features, list both codecs in `fastpath_bitmap()`, label them in the codec observation. Verify Windows and xrdp connect unchanged and hypr_rdp sends them.
  - _Depends: 3_
  - _Requirements: 2.1, 2.2, 3.1_

Amendment of 5 December 2026, approved by the maintainer the same day:

- [x] 5. Graphics setting in the host profile
  - Done 5 December 2026: `HostProfile.graphics` (`GraphicsChoice`: automatic, avc420, avc444, remotefx; old hosts read as automatic) is saved, edited in the host's Graphics section with help text and carried by `--graphics`; nothing it advertises changes yet.
  - `graphics` in `HostProfile` (Rust and TypeScript), default Automatic, old files read as Automatic; the select in the host settings with help text; `--graphics` on the command line. Tests: serde round trip and old profiles, host-command parsing, the select.
  - _Requirements: 4.1, 4.5_
- [ ] 6. Advertisement per value in `CodecPolicy`
  - The table in the design: EGFX sets, `support_dyn_vc_gfx_protocol` and `BitmapCodecs` per value; AVC variants supported only when advertised; RemoteFX (0x3) supported for every value. Tests pin each value's capabilities and that Automatic is byte-for-byte today's advertisement.
  - _Depends: 5_
  - _Requirements: 3.1, 4.2, 4.3, 4.4, 4.6, 8.1_
- [x] 7. Pin and download Cisco's OpenH264
  - Done 5 December 2026: OpenH264 2.6.0 pinned (the bindings' commit c2e7c4a3 is v2.6.0 plus four commits with no API change; libraries ABI 8), with HTTPS URL and library SHA-256 for Linux x86_64/aarch64, Windows x64 and macOS arm64/x86_64 matching Cisco's published MD5; `rdp/h264/cisco.rs` (status, install, remove), the `openh264_status`/`openh264_download`/`openh264_remove` commands, pure-Rust `bzip2`, and the settings row with Cisco's required attribution. For task 8: 0.8.1's checked `from_blob_path` has wrong Linux hashes and refuses Cisco's Linux files.
  - Find the Cisco release matching `openh264-sys2` 0.8.1; record per-target URLs and SHA-256 in `rdp/h264/cisco.rs`. Download command (user-initiated only), bz2, hash check, atomic write to the app data directory; settings row with status and Remove. Tests: hash mismatch refused and nothing left behind, no request without the command.
  - _Requirements: 5.1, 5.2, 5.3, 5.4_
- [ ] 8. Hand the decoder to the graphics pipeline
  - `openh264-libloading` feature; load once per process on the first connection that needs it; pass it to `GraphicsPipelineClient::new` for AVC420/AVC444; publish "decoder not installed" and the decoder in use in the session's graphics details; the overlay names AVC420/AVC444. Tests with a fake decoder: advertisement falls back without a ready decoder; AVC frames reach the image.
  - _Depends: 6, 7_
  - _Requirements: 4.3, 4.7, 5.1_
- [ ] 9. RemoteFX without the graphics pipeline
  - RemoteFX client container in `fastpath_bitmap()` for the RemoteFX value; codec observation labels RemoteFX surface bits. Verify against the lamco host (and Windows with the graphics pipeline off on the client) that frames arrive and text is legible.
  - _Depends: 6_
  - _Requirements: 4.4, 4.7_
- [ ] 10. VA-API decoder on Linux
  - Move the spike's GStreamer decoder and SPS rewrite into `rdp/h264/gstreamer.rs` behind the `vaapi` feature, GStreamer loaded at run time; choose VA-API, else Cisco, else none at connect. Tests: SPS rewrite unit tests from the spike; with GStreamer present, the spike's streams decode 120/120 and match the Cisco decoder. Packaging: GStreamer and `gstreamer1.0-plugins-bad` (the `va` plugin) as Recommends in the `.deb`.
  - _Depends: 8_
  - _Requirements: 6.1, 6.2, 6.3, 6.4_
- [ ] 11. Upstream: AVC420 converts only the changed areas
  - Pull request to IronRDP for `decode_avc420` with a test against the full conversion and the measurement; adopt with the next `ironrdp-egfx` release, no fork.
  - _Requirements: 7.1, 7.2_
- [ ] 12. Measure and document
  - Bytes, CPU and a small-text screenshot per value on the lamco and Windows hosts into `measurements.md`; then update steering (`tech.md`, `product.md`), README and ARCHITECTURE.
  - _Depends: 8, 9_
  - _Requirements: 9.1, 9.2_
