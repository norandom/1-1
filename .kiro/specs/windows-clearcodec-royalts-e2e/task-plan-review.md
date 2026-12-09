# Task-plan review

- Scope: user-requested bounded task planning, Rust crate reuse, cargo-nextest, native Windows shell rule and Dagger-based Actions.
- Result: PASS, independent review after one repair pass.
- Plan: 11 groups, 60 unchecked subtasks; all 94 acceptance criteria mapped, no invalid requirement references, unique sequential IDs, backward explicit dependencies, done condition and boundary per task.
- Repairs: split OS bootstrap, E2E journeys, server-class interop and DPI checks; separate backend session identity from tab focus; assign recovery UI and build-gated fixture seeding/cleanup.
- Effort controls: 1-3 focused-hour normal slices and three-hour compatibility spikes; record actual group effort and split unresolved work rather than silently extending tasks. These are planning targets, not a guaranteed project duration.
- Dependency policy: reuse existing crates; tempfile runtime promotion only after platform proof; upstream IronRDP compatibility remains a gate. No custom codec, private fork, generic mock framework or extra Rust CI SDK.
- CI boundary: Dagger owns portable/Linux checks and builds; native Windows/macOS jobs remain. AGENTS.md records the native Windows shell rule, allowing WSL-backed Podman only through native clients.
- Verification scope: documentation/task graph only. No application builds/tests, engine startup, installations or Actions runs performed. The actual Actions workflow is unchanged; migration is assigned to tasks.
- Approval: generated at the user's request; existing unapproved requirements/design state retained, tasks remain unapproved, implementation readiness false.
