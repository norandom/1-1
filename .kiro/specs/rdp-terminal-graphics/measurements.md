# Terminal graphics measurements

Requirement 9.1 (task 12): received bytes, CPU time and memory per connection for each Graphics value on the lamco and Windows hosts, with a screenshot of small text per value. Results pending the maintainer's runs.

## What 1-1 records

At the end of every connection 1-1 writes one line to its log:

```
Session <id> graphics avc444 decoder VA-API (GStreamer vah264dec): received 18234567 bytes, sent 412345 bytes over 63.2 s at 1920x1080; process CPU 9.84 s, RSS 287.4 MiB (peak 301.0 MiB); codecs [avc444, clearcodec]; channels [egfx]; ended UserDisconnect
```

- `graphics`: the choice in force. A host set to H.264 without a ready decoder shows `automatic` and ends with `H.264 not offered: <reason>`.
- `received`/`sent`: transport bytes of this connection, handshake included (TLS payload; no TCP/IP headers).
- `over`: time from the end of the handshake to the disconnect.
- `process CPU`: user plus system CPU of the `rdp-client` process during the connection, all threads. It does not include the WebKit web process. Linux only; other systems log `n/a`.
- `RSS`: resident memory of `rdp-client` at the end; `peak` is the process's high-water mark since start.
- `codecs`, `channels`: what the server actually used.

The log is `~/.local/share/com.drift.app/logs/1-1.log` on Linux, `%LOCALAPPDATA%\com.drift.app\logs\1-1.log` on Windows. Read the newest line with:

```bash
grep ' decoder ' ~/.local/share/com.drift.app/logs/1-1.log | tail -1
```

During a run the performance HUD (Ctrl+Shift+P) shows the same Received/Sent totals, Codecs, Graphics and why H.264 was not offered.

## Method

Client: the maintainer's Linux machine, release build, one session open (CPU and memory are per process). Note the renderer from Settings, Display ("Now: GPU layer" or "web canvas") and keep it for all runs.

Host settings, the same for every run: display mode native, resize mode fixed, 1920×1080, scaling off, color depth 32, bulk compression as saved (note it). Only Graphics changes.

On Windows, AVC444 needs the policy "Prioritize H.264/AVC 444 graphics mode for Remote Desktop Connections" (Remote Desktop Session Host, Remote Session Environment); without it the server sends AVC420. The `codecs` field shows what was used.

### Workloads

Each run is one connection: connect, wait 10 s without input, do the workload, disconnect at once, copy the log line. Three runs per workload. Use the same terminal, font and size on the server for every run.

| Workload | Steps on the server |
|---|---|
| Idle | Do nothing for 60 s. Baseline for the others. |
| Typing | Type into a shell prompt for 60 s, about two keys per second: a 150-character `typing.txt` with `wtype -d 400 "$(cat typing.txt)"` on the client (Wayland), or by hand. Do not press Enter. |
| Scrolling | `seq -f 'line %g of the measurement log, filled to the width of the terminal' 5000 > m.log; less m.log` (Windows: `1..5000 \| % { "line $_ of the measurement log, filled to the width of the terminal" } > m.log; more m.log`), then Space until the end. |
| Tabs | Ten terminal tabs, each showing different text (for example `seq $((n*100)) $((n*100+60))` in tab n). Next tab (Ctrl+PageDown) 30 times, one press per second. |
| Windows | Three maximized windows: a terminal, an editor with a source file, a file manager. Alt+Tab 30 times, one press per second. |

### Per host and value

For each host (lamco, Windows) and each value (Automatic, H.264 AVC420, H.264 AVC444, RemoteFX):

1. Set the host's Graphics in its settings and restart 1-1, so the peak memory belongs to this value.
2. For H.264, check which decoder is ready: the line names it. Record both decoders if you can (VA-API with GStreamer installed; Cisco after removing the GStreamer `va` plugin or on a machine without it).
3. Run the five workloads, three runs each, and fill the table below.
4. Take the small-text screenshot.

### Small-text screenshot

1. On the server, in the measurement terminal at its normal font size, run:

   ```bash
   for c in 31 32 33 34 35 36 37 90 91 94; do printf "\e[${c}m%s\e[0m\n" "The quick brown fox 0O 1lI |/\\ {}[]() ;:,. color $c"; done
   ```

   (Windows: `foreach ($c in 31,32,33,34,35,36,37,90,91,94) { Write-Host "$([char]27)[${c}mThe quick brown fox 0O 1lI |/\ {}[]() ;:,. color $c$([char]27)[0m" }`)
2. Wait 5 s without input, so H.264 has refined the picture.
3. On the client, capture the 1-1 window at 1:1 (scaling off, no zoom), for example `grim -g "$(slurp)" <host>-<value>.png`, about 600×250 pixels around the text.
4. Save it as `screenshots/<host>-<value>.png` next to this file (for example `screenshots/windows-avc444.png`).

## Results

Cells hold the three runs: `run 1 / run 2 / run 3`. RX in MB (bytes / 1,000,000), CPU in seconds, RSS is the peak in MiB of the last run.

Client: _machine, OS, renderer_ · 1-1 build: _commit_ · Date: _date_

### lamco

| Value | Decoder | Workload | RX MB | CPU s | RSS MiB | Codecs |
|---|---|---|---|---|---|---|
| Automatic | – | Idle | | | | |
| Automatic | – | Typing | | | | |
| Automatic | – | Scrolling | | | | |
| Automatic | – | Tabs | | | | |
| Automatic | – | Windows | | | | |
| AVC420 | | Idle | | | | |
| AVC420 | | Typing | | | | |
| AVC420 | | Scrolling | | | | |
| AVC420 | | Tabs | | | | |
| AVC420 | | Windows | | | | |
| AVC444 | | Idle | | | | |
| AVC444 | | Typing | | | | |
| AVC444 | | Scrolling | | | | |
| AVC444 | | Tabs | | | | |
| AVC444 | | Windows | | | | |
| RemoteFX | – | Idle | | | | |
| RemoteFX | – | Typing | | | | |
| RemoteFX | – | Scrolling | | | | |
| RemoteFX | – | Tabs | | | | |
| RemoteFX | – | Windows | | | | |

### Windows

| Value | Decoder | Workload | RX MB | CPU s | RSS MiB | Codecs |
|---|---|---|---|---|---|---|
| Automatic | – | Idle | | | | |
| Automatic | – | Typing | | | | |
| Automatic | – | Scrolling | | | | |
| Automatic | – | Tabs | | | | |
| Automatic | – | Windows | | | | |
| AVC420 | | Idle | | | | |
| AVC420 | | Typing | | | | |
| AVC420 | | Scrolling | | | | |
| AVC420 | | Tabs | | | | |
| AVC420 | | Windows | | | | |
| AVC444 | | Idle | | | | |
| AVC444 | | Typing | | | | |
| AVC444 | | Scrolling | | | | |
| AVC444 | | Tabs | | | | |
| AVC444 | | Windows | | | | |
| RemoteFX | – | Idle | | | | |
| RemoteFX | – | Typing | | | | |
| RemoteFX | – | Scrolling | | | | |
| RemoteFX | – | Tabs | | | | |
| RemoteFX | – | Windows | | | | |

### Screenshots

| Host | Automatic | AVC420 | AVC444 | RemoteFX |
|---|---|---|---|---|
| lamco | | | | |
| Windows | | | | |

Link each file, for example `![](screenshots/lamco-automatic.png)`, and add one line on legibility per value.

## After the runs

- Correct the codec guide's scores (`GRAPHICS_GUIDE` in `src/lib/host-experience.ts`, 1 to 3): text from the screenshots, low bandwidth from RX in Scrolling, Tabs and Windows, motion from RX and CPU in Tabs and Windows. Remove its "not yet from measurements" comment.
- Update the help text or the docs if a value behaves other than they say (for example a host that ignores AVC444).
- Mark task 12 done in `tasks.md`.
