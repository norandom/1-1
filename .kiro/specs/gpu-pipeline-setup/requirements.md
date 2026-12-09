# Requirements: one place for the setup of the renderer's passes

Written 2026-12-09 for a reduction step of lesscode. The owner chose the step in
the session of 9 December 2026, before the release and before the macOS and Linux
sessions of step 2 (spec rdp-h264-zero-copy, groups 9 and 10), which add passes of
their own on top of this code. No design and no task list: one checked step.

`src-tauri/src/renderer/yuv.rs`, `avc444.rs` and `gpu.rs` each build their wgpu
pipelines by hand: the texture binding of a plane, the uniforms binding, a
pipeline layout over one bind group layout, and a full-screen pass with no
blending. The three copies are the same code with other names.

## Requirement 1: one place for the setup the passes share

The renderer shall have one function for a plane's texture binding, one for the
uniforms binding and one for a pass of one shader over one bind group layout with
no blending. `yuv.rs`, `avc444.rs` and `gpu.rs` shall call them instead of their
own copies.

#### Acceptance Criteria

1. Every pipeline is built as before: the same shader, the same entry points, the
   same format, the same colour mask, the same primitive topology and the same
   debug labels.
2. No test changes.
3. `lesscode-core step check` accepts the step: the renderer's tests (232 on
   9 December 2026) pass before and after, and no function has more unnoticed
   faults than before. The whole suite and the other gates run on the final tree
   of the day, outside the step.
4. The scope is smaller in tokens than before (`max_token_growth` is 0).
5. The branch is `master`, as the project works on `master` only; landing the
   commit on `fork` is the owner's decision.

**Outcome (9 December 2026).** `step check` refused the step on the planted faults
alone; the other six checks pass, and the scope is 279 tokens smaller (18,319 to
18,040). `YuvConverter::new` has one more unnoticed fault: the debug label
`"yuv-convert"`, now passed to the shared helper (the kind of fault that
protect-yuv wrote off). `spawn` in `gpu.rs` is held to one unnoticed fault by the
ledger of 26 November and has two before and after the step, which does not change
it. In all, 20 faults went unnoticed before the step and 16 after, of 73 each.
Through the menu the owner decided to record the step as overridden, with that
reason on the ledger. The test that a failed render thread reports its failure
(`spawn`) follows after the release.

**Reverted (9 December 2026, through the menu).** Judged by the skill
`lesscode-discovery`, the step does not earn its place: the family lost 135 lines,
and the kernel, the wrapper closure and the call sites bring 122 back; the helper
adds indirection (eight parameters, a clippy allowance, a wrapper closure). The
skill keeps the original when the reduction is not useful. The revert puts the
three setups back, so the renderer is again the one of `95b4c69`. The ledger entry
stays as history.
