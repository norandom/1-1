# Capability inventory: what is installed

Bound to one source snapshot. Refresh the affected entries when a manifest, a lock file or a cited
contract changes. Written for the first trial under the skill `lesscode-discovery` (9 December 2026).

Snapshot `e60f056db99379bce3c4742733f300c29cdf3752`, tree clean.

- `src-tauri/Cargo.toml` and `src-tauri/Cargo.lock` (SHA-256 of the lock file `0E989B790E7F7FE2…`)
- `package.json` and `package-lock.json` (SHA-256 of the lock file `CBE7754A4FDC6D81…`)

An entry says what an installed package supplies, so that owned code can be compared with it. It does
not say that owned code must be replaced. A new dependency needs a decision for the whole repository,
and its integration cost is counted.

## Runtime, Rust (`src-tauri/Cargo.toml`)

| Capability | Installed | Supplies |
| --- | --- | --- |
| RDP protocol and session | ironrdp-connector 0.12.0, -pdu 0.11.0, -core 0.3.1, -session 0.13.0, -tls 0.3.0 (rustls-ring), -tokio 0.12.0 | PDUs and capability sets, the connection sequence, credentials, framing, TLS |
| Graphics | ironrdp-graphics 0.11.0, -egfx 0.5.0 (openh264-libloading) | bitmap codecs; the EGFX pipeline's wire handling and capabilities |
| Channels | ironrdp-dvc 0.10.0, -svc 0.10.0, -cliprdr 0.9.0, -rdpdr 0.9.0, -rdpdr-native 0.9.0, -rdpsnd 0.11.0, -displaycontrol 0.10.0, -input 0.9.0 | clipboard, drive redirection with its native file system backend, sound, display control, input |
| Security | sspi 0.23.0, rustls 0.23, tokio-rustls 0.26, rustls-native-certs 0.8, x509-cert 0.3, sha2 0.10, md-5 0.10, sha1 0.11, num-bigint 0.4, getrandom 0.3, keyring 3 | NLA (CredSSP, NTLM, Kerberos), TLS, certificates, hashes, big numbers, the system credential store |
| Media | openh264 0.9.10 (and openh264-sys2), image 0.25 (png, jpeg, bmp), bzip2 0.6 | H.264 decoding (Cisco); BMP, PNG and JPEG coding; bulk compression |
| GPU and window | wgpu 31.0.1, raw-window-handle 0.6, pollster 0.4; Windows: `windows` 0.62.2 (D3D11, D3D12, DXGI, DirectComposition, Media Foundation, COM); macOS: objc2-app-kit, objc2-quartz-core (CAMetalLayer), objc2-io-surface; Linux: gtk 0.18, wayland-client 0.31 with wayland-protocols, gdkwayland-sys, webkit2gtk | the graphics API, platform layers and surfaces |
| Application | tauri 2.12.5 with the plugins log, updater, clipboard-manager, single-instance and dialog; tokio 1; serde 1 (derive); serde_json 1; uuid 1; chrono 0.4; dirs 5; tempfile 3; socket2 0.6; thiserror 1; log 0.4; nix 0.31.4 | the app shell, the async runtime, serialization, paths, time |
| Loaded at run time | GStreamer through libloading 0.8 (feature `vaapi`) | H.264 decoding on Linux |

Owned operations compared with this inventory:

- **Already supplied and used as such:** DIB and PNG handling (`image`, in `rdp/clipboard_payload.rs`),
  base64 (`base64`), hashes (`md-5`, `sha1`, `sha2`).
- **Owned, with no installed replacement:** the RC4 stream cipher (`Rc4` in
  `rdp/legacy_security/crypto.rs`, about 30 lines; no RC4 crate is installed, and whether `sspi`
  offers the Standard RDP Security key derivation is not established); the parsing of `.rdp` files
  (`parse_rdp_file` in `store/connections.rs`).
- **Owned, replacement not established:** four "smallest rectangle around" folds
  (`ironrdp_pdu::geometry::Rectangle::union_all` and `OutputRect::around` exist; whether they cover
  all four folds has not been verified).

## Runtime, frontend (`package.json`)

| Capability | Installed | Supplies |
| --- | --- | --- |
| UI | react 19, react-dom 19, react-router-dom 7 | components and routing |
| State | zustand 5 | stores |
| Primitives | radix-ui 1.4, cmdk 1.1, sonner 2, lucide-react, framer-motion 12, next-themes | menus, dialogs, the command palette, toasts, icons, motion |
| Styling | tailwindcss 4, clsx, tailwind-merge, class-variance-authority, tw-animate-css | classes |
| Drag and drop | @dnd-kit/core 6 | sensors and context |
| Bridge | @tauri-apps/api 2.12.4, plugin-os, plugin-shell | IPC |

Not supplied by any installed package: traversal of the connection tree (order, subtree, parents).
The frontend owns it in several copies; see the experiment `2026-12-09-tree-walk`.

## Build, test, analysis and research (not shipped)

| Tool | Version | Role |
| --- | --- | --- |
| cargo, rustc, rustfmt, clippy | the repository's pinned toolchain | build and lint |
| cargo-nextest | as pinned | Rust test runner (default and the `ci` profile of `.config/nextest.toml`); `cargo test --doc` for doctests |
| Dagger and GitHub Actions | `.dagger/`, `.github/` | Linux checks and builds in containers; native Windows and macOS jobs |
| Node, npm | Node 26.14.0 | frontend toolchain |
| vite, vitest, tsc, eslint | vite 8, vitest 4.1, tsc 5.9, eslint 9 (typescript-eslint, react-hooks, react-refresh) | frontend build, tests (677 in 65 files, 3 seconds), types, lint |
| lesscode-core | 2.3.0 (debug build `D:\BuildArtifacts\lesscode-cargo-test\debug\lesscode-core.exe`; sources `D:\Source\lesscode` at `v2.3.0-3-g9db562e`) | plans, pins, checks and records steps; `budgets`, `deconvolute analyze`, `density`; reads Rust and `.ts`, not `.tsx` |
| jscpd | 4.0.5 (`D:\Source\lesscode\.tools\analyzers\node`) | exact copies |
| rust-code-analysis, cegis, the python and node analyzers | `D:\Source\lesscode\.tools` | research |

Constraints for every trial: Linux CI denies warnings; work on `master` only; unsafe stays in its
module; PowerShell on Windows; outputs under `D:\BuildArtifacts`.
