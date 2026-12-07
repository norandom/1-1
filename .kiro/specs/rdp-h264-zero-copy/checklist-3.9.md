# Checklist for tasks 1.5 and 3.9 (on the machines)

What to do at each machine, in order, and what to write down. The numbers go to `measurements.md`, the checks to `validation.md` (new file; one section per platform, naming what was not checked). Order: Windows first, then Linux, then macOS.

Written on 7 December 2026 from the code and the spec, not from a run. Where a step does not behave as written here, note that too: it is a finding.

## Before you start (once per machine)

- [ ] Check out the commit to measure and note its short hash. Use the same commit on every machine.
- [ ] Make a release build the usual way (`npm run tauri build`, or the release binary you normally start). Debug builds do not count (requirement 9.2).
- [ ] Have two hosts reachable that send H.264: one Windows host, one xrdp host. Note each host's name and version.
- [ ] In 1-1, set the host's Graphics setting to AVC420. Note the session resolution; keep it the same for every run you compare.
- [ ] Know where the log is: the terminal you start 1-1 from, and the log file in the app's log directory. The summary line is written when a session ends.

The path is chosen by an environment variable set before 1-1 starts:

| Value | Meaning |
| --- | --- |
| `ONE_ONE_H264_PICTURE=cpu` | today's path (the baseline of 1.5) |
| `ONE_ONE_H264_PICTURE=convert` | step 1: conversion on the GPU |

Windows (pwsh): `$env:ONE_ONE_H264_PICTURE = 'cpu'`, then start 1-1 from that shell. Linux and macOS: `ONE_ONE_H264_PICTURE=cpu <path to 1-1>`.

Step 1 runs only on the native layer. If the session's details say the canvas shows the session, start with `ONE_ONE_RENDERER=native` as well and note it.

## Part A: first look (5 minutes, once per platform)

- [ ] Start with `convert`, connect to the Windows host, AVC420.
- [ ] The session's details show the decoder and "conversion on the GPU". The HUD shows a "Picture: …" line after the Graphics line. Note both texts.
- [ ] Disconnect. The log has the summary line: `H.264 frames <per path>; read-backs N; received to presented median X ms, p95 Y ms over K of N presents`. Note that it is there and counts frames under "conversion on the GPU".
- [ ] Start with `cpu`, connect again. The details show "conversion on the CPU". The picture looks the same.

If the first box of the second or third line fails, stop and report: the rest depends on it.

## Part B: the measurement (tasks 1.5 and 3.9)

One run = one mode, one host, one workload, 30 seconds. Do each run twice: once with `cpu`, once with `convert`. One session open, nothing else busy on the machine.

Workloads:

1. typing in a terminal
2. scrolling a long log
3. switching terminal tabs
4. switching windows
5. dragging a window
6. a playing video

For each run:

- [ ] Start 1-1 in the mode, connect, start the workload.
- [ ] Start the recorder once the workload is on screen:
  - Windows: `pwsh -NoProfile -File scripts/windows/Measure-AppCpu.ps1 -Seconds 30 -Name <workload>-<mode> -OutDirectory D:/BuildArtifacts/drift-rdp/profiles`
  - Linux: `scripts/linux/profile.sh start --wait`, then `scripts/linux/profile.sh cpu`; the log is `cpu.log` under `~/.cache/1-1-profiles/`
  - macOS: `scripts/macos/measure-app-cpu.sh -s 30 -n <workload>-<mode> -o ~/1-1-profiles` (quit Safari and Mail first, or pass `-w`)
- [ ] Keep the workload going for the 30 seconds, then disconnect the session.
- [ ] Write one row in `measurements.md`: platform, host, codec, workload, resolution, build, mode, app total CPU, CPU per process group, median ms, p95 ms, H.264 frames per path, read-backs. CPU comes from the recorder, the rest from the summary line.

Notes:

- Linux has no whole-app column. App total there is the summary line's `process CPU` divided by the session's duration; `cpu.log` gives the web process. Compare each platform only with itself.
- The macOS script has never run on a Mac. Its first run is also the check of task 1.4: `ps -p` with a comma list, the `ps -o time=` format, the WebKit process names, Ctrl+C printing the summary.
- A session that switched to the canvas has lost its time samples. Do not use such a run.
- In the `cpu` rows, also do AVC444 (set the host's Graphics setting to AVC444) for the baseline of 1.5. Step 1 is not built for AVC444 yet, so there is no `convert` row for it.

Minimum that still answers the question, if time is short: workloads 2, 5 and 6, both modes, both hosts, per platform.

## Part C: the checks (requirement 10.2), with `convert`

Per platform and per host. For each: what you did, what you saw, and whether the picture was right.

- [ ] **Several sessions at once**: three sessions with H.264, switch between them. Each shows its own picture; a hidden one is current when you switch to it.
- [ ] **Resize** the window during a workload. No stale or shifted areas afterwards.
- [ ] **Reconnect**: disconnect and reconnect, and let a connection drop and come back. The details show "conversion on the GPU" again.
- [ ] **A monitor with another scale**: move the window to it and back.
- [ ] **Minimize and restore** during a playing video. Note any single long sample on Linux.
- [ ] **Scrolling in a Windows session** for a minute (Windows scrolls with surface copies, each a read-back). Afterwards note the read-back count. If the details change to "conversion on the CPU (left the GPU: too many read-backs)", note after how long: the limit is 32 per connection and is provisional.
- [ ] **Switch to the canvas by hand** while a video plays, if the UI offers it. The canvas shows the complete picture at once; no reconnect.

## Part D: the injected failure (task 3.8's open points)

- [ ] Start with `ONE_ONE_H264_PICTURE=convert` and `ONE_ONE_RENDERER_FAIL_AFTER=600` (the native layer fails after that many frames; pick a number that lets a video get going).
- [ ] Connect, play a video or scroll, wait for the failure.
- [ ] Expected: the session moves to the canvas **without reconnecting**. Note whether it reconnected.
- [ ] Look at the picture right after the switch. Are there areas with old content (most likely where the video or the last H.264 update was)? If yes: do they repair themselves, and after how long? This is the main open question: after a layer failure the pixels held on the GPU are gone, and 1-1 asks the host to draw the picture again. Whether a host answers that request is not known.
- [ ] The log has a line "asking the host to draw the picture again" or a report of pixels not paid back. Copy the lines around the switch.
- [ ] The details name the path as "conversion on the CPU" with the reason.
- [ ] Repeat against the other host. A Windows host and xrdp may behave differently here.

If stale areas stay until the host redraws them on its own, say so with the host's name: the request is then changed (Refresh Rect in place of the Suppress Output "Allow").

## What decides the default (requirement 9.3)

On a platform, AVC420 goes to "conversion on the GPU" by default only if, in the rows of Part B, CPU time per session is lower with `convert` and the median and p95 times are not longer. Otherwise `cpu` stays the default there and the result is recorded all the same.

## When you are done

Tell Claude which platforms and hosts are filled in. It then reads `measurements.md` and `validation.md`, sets the defaults they support, updates the codec guide and steering where a default changes, and closes 1.5 and 3.9.
