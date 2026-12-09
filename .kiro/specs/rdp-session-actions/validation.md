# Windows session action validation

## Integrated native tests

On 18 November 2026 the Windows x64 checkout at `aeaea7a` passed 407 native tests with all features enabled. Five tests were skipped. The separate doctest run found zero cases. The commands were `cargo nextest run --manifest-path src-tauri/Cargo.toml --locked --all-features` and `cargo test --manifest-path src-tauri/Cargo.toml --locked --all-features --doc`.

| Behavior | Observed in native fixtures |
| --- | --- |
| Manual pause | The selected session requested suppression immediately with automatic idle preview disabled. The virtual-clock test opened two-second preview windows about a minute apart. |
| Return to typing | The session writer resumed output before forwarding the first deliberate input. A timed-out paste stayed cancelled. Clipboard traffic and graphics acknowledgements continued while paused. |
| Resize | The previous image and timestamp survived a size announcement, a blank surface mapping and a failed cache copy. A visible replacement bitmap or valid cached copy advanced the timestamp and re-suppressed output. |
| Credential evidence | A verified HYBRID_EX acceptance produced green. A credential-specific status received after sending proof produced red. A policy denial, transport failure or inconclusive response produced gray. Fixtures used synthetic credentials. |

For an ambiguous white-only copy that could be a software cursor, the client can retain the previous timestamp until another paint. A live frame combining a copy with a blank surface mapping can also display with the prior timestamp. The age shown is the age of the last **confirmed** desktop paint.

The earlier [three-host desktop smoke test](../rdp-folder-sharing/validation.md) recorded connection and resize observations. The Windows application and live-host checks have separate entries in the [task list](tasks.md).
