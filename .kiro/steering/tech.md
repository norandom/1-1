# Technology Stack

## Architecture

Tauri v2 desktop app: React 19 + TypeScript webview UI overlay, Rust backend. RDP sessions run as one actor task per connection (`SessionActor`), managed by a `SessionManager` registry. Frames flow IronRDP → `SharedFrame` (double-buffered, condvar-signaled) → GPU render thread, plus IPC frame packets to the webview canvas (visible path). Input flows webview → Tauri IPC → FastPath scancodes.

## Core Technologies

- **Frontend**: TypeScript (strict), React 19, Zustand stores, Tailwind CSS v4, shadcn/ui + Radix, framer-motion, react-router-dom v7
- **Backend**: Rust 2024, MSRV 1.94 (current Cargo.toml), Tokio async runtime
- **Shell**: Tauri v2 (macOS WebKit, Linux WebKitGTK, Windows WebView2)
- **Protocol**: pinned IronRDP component crates aligned with ironrdp-egfx 0.5.0; the facade migration is complete. Cargo.toml/Cargo.lock are authoritative for component versions. The shared DRDYNVC registers graphics and Display Control. Use upstream APIs rather than custom protocol implementations.
- **GPU**: wgpu 31 (Metal / Vulkan / DX12)
- **Credentials**: `keyring` crate → macOS Keychain, Linux Secret Service, Windows Credential Manager

## Key Libraries

- `vitest` — frontend unit tests
- `cargo nextest run` plus `cargo test --doc` — target Rust test tiers; migration tasks preserve current coverage (tokio::test where async)
- Zustand for state; no global mutable singletons in components
- EARS-format acceptance criteria in specs; TDD for delta work

## Development Standards

### Type Safety
TypeScript strict mode; no `any`; shared types mirrored manually between `src/types.ts` and `src-tauri/src/store/*.rs` (camelCase serde on Rust side).

### Code Quality
ESLint 9 + typescript-eslint; `cargo fmt --check` and `cargo clippy -- -D warnings` enforced in CI.

### Rust style
Maintainer decision, 5 December 2026: Rust code that is written, changed or reviewed follows the beautiful-rust skills where they apply (`rust-best-practices` for writing, `rust-review` for reviews, `rust-port` for ports; source: https://github.com/morganlinton/BeautifulRust). Designs and task briefs for Rust work name the rules that shape them.
- 1-1 is an application, not a library: the skill's application rules apply (concrete types, simple signatures, no speculative generality). Its library-only rules (semver, `#[non_exhaustive]`, sealed traits) do not.
- Scope is the code a change touches. Existing code is not rewritten for style alone; a spec may take a module as its subject.
- Rules that matter most here: invalid states unrepresentable (enums over bool flags, newtypes for ids and units), no `bool` parameters in shared signatures, no clone to quiet the borrow checker, `Result` for failures and no `unwrap()` outside tests, a `// SAFETY:` comment on every `unsafe` block and `unsafe` kept in the smallest module behind a safe API (the platform and GPU interop code).
- Project rules win where they differ: IronRDP's types and traits are used as upstream defines them, and the CI commands above stay the gate.

### Testing
Vitest for frontend; `cargo nextest run` plus `cargo test --doc` for backend; Tri-OS built-app E2E is an active-spec target, not an established baseline. Delta work follows red-green-refactor TDD.

## Development Environment

### Required Tools
Rust 1.94+ via rustup; Node/package-manager versions follow repository preflight and manifests. Tauri v2 prerequisites per OS: Windows WebView2 + MSVC; Linux webkit2gtk-4.1 development packages; macOS Xcode CLT.

### Common Commands
```powershell
# pwsh-native (avoid WSL/Git Bash wrappers on Windows per AGENTS.md)
# Dev: npm install; cargo tauri dev
# Build: cargo tauri build
# Frontend tests: npx vitest run
# Rust tests (from src-tauri): cargo nextest run; cargo test --doc
# Typecheck: npx tsc --noEmit; cd src-tauri; cargo check
```

## Key Technical Decisions

- **IronRDP as the only RDP stack** — no custom protocol code. CodecPolicy owns advertisement and unsupported-codec behavior from the per-host Graphics choice: Automatic (default; ClearCodec/planar/RFX Progressive, H.264 off), AVC420, AVC444, or RemoteFX without the graphics pipeline. Other experience preferences must not alter it.
- **H.264 decoders load at run time, never compiled in** — VA-API through GStreamer on Linux (feature `vaapi`, GStreamer only recommended by the `.deb`), else Cisco's OpenH264 2.7.0, downloaded only on request and checksum-pinned (its notice ships in `src-tauri/licenses/`). Without a ready decoder the connection falls back to Automatic and the HUD says why.
- **On Windows, H.264 pictures come from the system decoder without a copy by default** (8 December 2026, spec `rdp-h264-zero-copy`) — the Media Foundation H.264 decoder on the render adapter (`mfplat.dll` loaded at run time, so Windows N still starts), its pictures imported on DX12 and converted on the GPU, for AVC420 and AVC444 alike. Where the decoder is not tried (`cpu` or `convert` asked for, the canvas, a session without a frame store, no layer device yet, a host it failed on) or cannot be made (an adapter the layer has no identifier for, a software adapter, a VM, no H.264 profile, Windows N, a ninth decoder), the pictures take the next path as before, conversion on the CPU, or with `convert` conversion on the GPU, and the session's details give the reason. `ONE_ONE_H264_PICTURE` overrides it per process: `cpu` is the off switch (today's path; no hardware decoder is made and the tap is not installed), `convert` is conversion on the GPU of the planes of the decoder above (no hardware decoder is made), `nocopy` keeps the hardware decoder with conversion on the GPU as its fallback; empty, unset or made only of ASCII whitespace (space, tab, line feed, form feed, carriage return) means the defaults; any other value means `cpu`, also one that is not text, holds a vertical tab, or any other space. There is no setting in the UI for this. A hardware decoder that fails while a session runs is not tried again on that host until the app restarts; the session reconnects once without it and the details say why. macOS and Linux keep today's path until tasks 9 and 10.
- **Actor-per-session** — no shared mutex contention; `SessionHandle` + mpsc commands; drop handle = kill task.
- **Dual frame paths** — GPU surface renders behind the webview (dormant display path), IPC packets render on webview canvas (visible path); keep both fed until GPU path is promoted.
- **Local-first persistence** — pretty-printed JSON (`connections.json`, `settings.json`); secrets only in OS keychain.

---

_Document standards and patterns, not every dependency_


## Native execution and target CI
Follow AGENTS.md Windows execution policy: native PowerShell and clients, no direct WSL/Git Bash commands. WSL-backed Podman is permitted behind native Dagger/Podman clients; the Dagger tier takes the native container client that is installed, podman or docker (Docker Desktop is the engine of the Windows dev host). Dagger owns portable/Linux pipeline logic; native Windows/macOS jobs remain explicit exceptions. CI definitions exist, but complete release E2E acceptance is still pending.
Rust tests use pinned cargo-nextest plus cargo test --doc; nextest is tooling, not a runtime crate. Prefer existing dependencies and short compatibility spikes over new infrastructure.

## Build storage
User removed the build guard: no mandatory checkpoints or size limits. Occasional explicit package-only cleanup while idle is sufficient. Optional report/cleanup: scripts/Invoke-BuildStorage.ps1. Honor configured output directories and preserve active output/user data/evidence.

