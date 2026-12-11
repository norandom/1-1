# Security Hardening Validation Notes

## Task 4.3 — Folder share link/mount confinement and Windows link count

- **Linux (`x86_64-unknown-linux-gnu`)**:
  - `rdp::folder_share::unix::tests::symlinks_pointing_outside_are_refused_for_open_list_and_rename` passes against the real `NixRdpdrBackend` (pre-existing symlinks and symlinks swapped in after the share began are refused for open, directory listing, and rename without following the link, with identical status whether or not the outside target exists).
  - `rdp::folder_share::path_gate_tests::dos_path_below_requires_strict_descendant_on_component_boundary` passes on Linux, pinning the strict-descendant DOS final-path check used by Windows `policy::link_count`.
- **Windows**: **not checked on Windows** (no native Windows runner or MinGW C toolchain on this Linux dev host). `windows_root::final_path_of`, `windows_root::handle_resolves_below`, `windows_root::is_reparse_point`, `policy::link_count`, `folder_share::tests::links::link_count_through_a_junction_below_the_root_is_an_error`, and `folder_share::tests::policy::operations::junctions_pointing_outside_are_refused_for_open_list_and_rename` are gated under `#[cfg(windows)]` / `#[cfg(all(test, windows))]` and must be verified on the native Windows CI job.
