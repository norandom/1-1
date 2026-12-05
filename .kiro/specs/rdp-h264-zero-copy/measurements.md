# H.264 zero-copy measurements

Today's path (9.1): H.264 is decoded and converted on the CPU, then uploaded. Task 1.5 fills the table below before group 3 starts. Every result cell is empty until it is measured.

## Commands

CPU time per session, once a second, percent of one core. Start the recorder after the session shows the workload, stop it after the same number of seconds on every run.

| System | Command | Columns |
| --- | --- | --- |
| Windows | `pwsh -NoProfile -File scripts/windows/Measure-AppCpu.ps1 -Seconds 30 -Name <workload> -OutDirectory D:/BuildArtifacts/drift-rdp/profiles` | main thread, app, renderer, gpu, browser, other, webview, whole |
| Linux | `scripts/linux/profile.sh start --wait`, then `scripts/linux/profile.sh cpu` ([profiling-linux.md](../../../docs/profiling-linux.md), "Recording"); the log is `cpu.log` of the run directory under `~/.cache/1-1-profiles/` | main thread, web process (no whole column) |
| macOS | `scripts/macos/measure-app-cpu.sh -s 30 -n <workload> -o ~/1-1-profiles` | app, renderer, gpu, other, webview, whole; `main` and `browser` print NA |

- macOS: `ps -o time` has a resolution of 1/100 s, about one percentage point per sample. The WebKit processes are matched by command, not by parentage: quit other WebKit apps (Safari, Mail) during a run or pass `-w`. Windows and macOS give the whole app as app plus WebView or WebKit processes; Linux has no such column: its `cpu.log` line is `HH:MM:SS main=N% web=N%`, and main plus web omits the app's other threads, so it is not the same quantity as "whole" on Windows and macOS. Do not enter it as an app total.
- The macOS script has not run on the MacBook yet; its first run is the check for task 1.4.

## Frame counts and times

The connection summary line (task 1.3), written when the session ends, is the source of the H.264 frame counts and the received-to-presented times:

`H.264 frames <per path>; read-backs N; received to presented median X ms, p95 Y ms over K of N presents`

- Frames are graphics frames that carried H.264, counted per picture path.
- The clock runs from the network read to after `frame.present()`; decode and conversion are inside it. It is not taken for a session switch, a present that times out, or a minimized window on Windows and macOS. The latest 16,384 samples are kept; a session that switches to the canvas loses them.
- Path: `ONE_ONE_H264_PICTURE=cpu|convert|nocopy` before starting 1-1. Today's path is `cpu`. `convert` and `nocopy` are for stages 3 and 4; do not set them in 1.5.
- Cross-check on Linux: the same line contains `process CPU {:.2} s, RSS ... MiB (peak ... MiB)`, the CPU time of the whole `rdp-client` process over the session (all threads, all sessions, not the web process), read from `/proc/self`. Other systems print `process CPU n/a, RSS n/a`. Task 1.5 divides it by the session duration for the Linux app process; the web process comes from `cpu.log`.
- The summary line carries the numbers for the native layer only. Confirm the line shows H.264 frames on the first run (tasks.md, "For 1.5").

## Conditions

- Release builds only. Same resolution, host and build for every run that is compared; each row names them.
- Codecs: AVC420 and AVC444. Hosts: Windows host and xrdp host.
- Workloads (as `rdp-terminal-graphics` 1.2): typing, scrolling a long log, switching terminal tabs, switching windows, a window drag, a playing video.
- Order: Windows first, then Linux and macOS.

## Today's path (`cpu`)

CPU is percent of one core. "App total" is whole on Windows and macOS; on Linux it is the process CPU of the summary line divided by the duration (not main plus web), and the web process goes in the per-group cell. Per process group: Windows renderer / gpu / browser / other; Linux web process; macOS renderer / gpu / other.

| Platform | Host | Codec | Workload | Resolution | Build | App total | Per process group | Median ms | p95 ms | H.264 frames | Read-backs |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Windows | Windows | AVC420 | typing | | | | | | | | |
| Windows | Windows | AVC420 | scrolling a long log | | | | | | | | |
| Windows | Windows | AVC420 | switching terminal tabs | | | | | | | | |
| Windows | Windows | AVC420 | switching windows | | | | | | | | |
| Windows | Windows | AVC420 | window drag | | | | | | | | |
| Windows | Windows | AVC420 | playing video | | | | | | | | |
| Windows | xrdp | AVC420 | typing | | | | | | | | |
| Windows | Windows | AVC444 | typing | | | | | | | | |
| Linux | Windows | AVC420 | typing | | | | | | | | |
| Linux | xrdp | AVC420 | typing | | | | | | | | |
| macOS | Windows | AVC420 | typing | | | | | | | | |
| macOS | xrdp | AVC420 | typing | | | | | | | | |

The rows are a start: 1.5 repeats the other five workloads and AVC444 for every platform and host it can reach, and adds a row for each.
