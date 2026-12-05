#!/bin/sh
# CPU per second of a running 1-1 on macOS: the app process and its WebKit
# processes (content = renderer, GPU, networking = other). No admin, no sudo,
# base-system tools only (sh, ps, awk, sed; perl for the clock when present).
#
# Usage: scripts/macos/measure-app-cpu.sh [-s seconds] [-n name] [-o outdir]
#                                         [-p process-name] [-a app-pid]
#                                         [-w webkit-pids] [-i interval] [-h]
#   -s  seconds to record (default 30); Ctrl+C ends early and still summarizes
#   -n  name of the run, used in the summary and the CSV file name (default run)
#   -o  directory for a CSV of the rows (not a filesystem root)
#   -p  process name of the app (default: 1-1 or rdp-client)
#   -a  app pid, when several processes match
#   -w  comma-separated WebKit pids, when the automatic match is wrong
#   -i  seconds between samples (default 1)
# Example: scripts/macos/measure-app-cpu.sh -s 30 -n idle -o ~/1-1-profiles
#
# Output: the columns of scripts/windows/Measure-AppCpu.ps1, in percent of one
# core per sample interval: second, main, app, renderer, gpu, browser, other,
# webview, whole; then average and maximum of main, app, renderer, gpu,
# webview, whole. Mapping: app = the 1-1 process; renderer = every
# com.apple.WebKit.WebContent process; gpu = com.apple.WebKit.GPU; other =
# com.apple.WebKit.Networking; webview = renderer + gpu + other; whole = app +
# webview. "main" (the main thread) and "browser" (WebView2's browser process)
# have no counterpart that is readable without admin rights and print NA.
#
# Method: cumulative CPU time (user + system) from `ps -o time`, differenced
# between samples and divided by the elapsed time, as the Windows script does
# with TotalProcessorTime. Resolution of the time is 1/100 s, so one sample of
# one process is exact to about 1 percentage point at a 1 s interval. The
# elapsed time comes from perl's Time::HiRes; without perl it is the nominal
# interval, which reads a few percent high (ps and sleep add latency).
# `ps -o %cpu` is not used: it is a decaying average, not a rate.
#
# Attribution: WebKit processes are XPC services started by launchd, not
# children of the app, and ps shows no responsible process. They are matched by
# their command (WebContent, GPU, Networking) at the start and the set is
# fixed for the run, as in the Windows script. If another WebKit app (Safari,
# Mail, another Tauri app) runs, its processes are matched too and the numbers
# are too high: quit it, or pass the right pids with -w. A WebKit process that
# starts during the run (a new tab or session window) is not counted.

LC_ALL=C
export LC_ALL

seconds=30
name=run
outdir=
names="1-1 rdp-client"
apppid=
webpids=
interval=1

usage() {
  sed -n '6,16p' "$0" | sed 's/^# \{0,1\}//'
}

die() {
  echo "measure-app-cpu: $*" >&2
  exit 1
}

while getopts "s:n:o:p:a:w:i:h" opt; do
  case "$opt" in
    s) seconds=$OPTARG ;;
    n) name=$OPTARG ;;
    o) outdir=$OPTARG ;;
    p) names=$OPTARG ;;
    a) apppid=$OPTARG ;;
    w) webpids=$OPTARG ;;
    i) interval=$OPTARG ;;
    h) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done

case "$seconds" in ''|*[!0-9]*) die "-s needs a whole number of seconds" ;; esac
case "$interval" in ''|*[!0-9]*) die "-i needs a whole number of seconds" ;; esac
[ "$seconds" -ge 1 ] || die "-s must be at least 1"
[ "$interval" -ge 1 ] || die "-i must be at least 1"
case "$name" in *[!A-Za-z0-9._-]*|'') die "-n may contain only letters, digits, . _ -" ;; esac

# The app: a process whose executable's file name is one of $names.
if [ -z "$apppid" ]; then
  found=$(ps -axww -o pid= -o comm= | awk -v names="$names" '
    BEGIN { n = split(names, want, " ") }
    {
      pid = $1
      sub(/^ *[0-9]+ +/, "")
      m = split($0, part, "/")
      for (i = 1; i <= n; i++) if (part[m] == want[i]) print pid
    }')
  count=$(printf '%s\n' "$found" | grep -c '[0-9]')
  [ "$count" -eq 1 ] || die "expected one running 1-1 process ($names), found $count; pass -a PID"
  apppid=$found
fi
case "$apppid" in ''|*[!0-9]*) die "-a needs a pid" ;; esac
ps -p "$apppid" >/dev/null 2>&1 || die "no process with pid $apppid"

# WebKit processes, as "pid kind" lines.
if [ -n "$webpids" ]; then
  case "$webpids" in *[!0-9,]*) die "-w needs comma-separated pids" ;; esac
  webmap=$(ps -ww -o pid= -o command= -p "$webpids" 2>/dev/null)
else
  webmap=$(ps -axww -o pid= -o command=)
fi
webmap=$(printf '%s\n' "$webmap" | awk '
  /com\.apple\.WebKit\.WebContent/ { print $1, "renderer"; next }
  /com\.apple\.WebKit\.GPU/        { print $1, "gpu"; next }
  /com\.apple\.WebKit\.Networking/ { print $1, "other"; next }
  /com\.apple\.WebKit\./           { print $1, "other" }')

if [ -n "$webpids" ]; then
  for p in $(printf '%s' "$webpids" | tr ',' ' '); do
    printf '%s\n' "$webmap" | awk -v p="$p" '$1 == p { f = 1 } END { exit !f }' ||
      echo "warning: -w pid $p is not a WebKit process or is gone; it is not sampled" >&2
  done
fi

map=$(printf '%s app\n%s\n' "$apppid" "$webmap" | grep '[0-9]')
pidlist=$(printf '%s\n' "$map" | awk '{ printf "%s%s", (NR > 1 ? "," : ""), $1 }')
summary=$(printf '%s\n' "$map" | awk '{ n[$2]++ } END { for (k in n) printf "%s%d %s", (s++ ? ", " : ""), n[k], k }')
echo "1-1 pid $apppid; WebKit and app processes: $summary"
printf '%s\n' "$webmap" | grep -q renderer || echo "warning: no com.apple.WebKit.WebContent process found; is a session window open?" >&2

csv=
if [ -n "$outdir" ]; then
  mkdir -p "$outdir" || die "cannot create $outdir"
  dir=$(cd "$outdir" && pwd -P) || die "cannot enter $outdir"
  [ "$dir" != "/" ] || die "refusing a filesystem root as the output directory"
  csv="$dir/$(date +%Y%m%d-%H%M%S)-$name.csv"
fi

if command -v perl >/dev/null 2>&1; then
  now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
else
  echo "warning: perl not found; using the nominal interval, values read a few percent high" >&2
  now() { echo NA; }
fi

tick() {
  ps -ww -o pid= -o time= -p "$pidlist" 2>/dev/null | sed 's/^/P /'
  echo "T $(now)"
}

echo "Recording '$name' for $seconds s ..."

# The producer prints the process map once, then one block of "P pid time"
# lines and a "T clock" line per sample. The consumer keeps the state, prints
# rows and the summary. Ctrl+C stops the producer; the consumer ignores it and
# summarizes when the pipe closes.
(
  trap 'exit 0' INT TERM
  printf '%s\n' "$map" | sed 's/^/G /'
  tick
  i=0
  while [ "$i" -lt "$seconds" ]; do
    sleep "$interval"
    tick
    i=$((i + 1))
  done
) | (
  trap '' INT
  exec awk -v interval="$interval" -v name="$name" -v csv="$csv" '
    function cs(t,    d, n, a, s, i) {
      d = 0
      if (index(t, "-") > 0) { split(t, a, "-"); d = a[1] + 0; t = a[2] }
      n = split(t, a, ":")
      s = 0
      for (i = 1; i <= n; i++) s = s * 60 + a[i]
      return d * 86400 + s
    }
    function pct(v, span) { v = 100 * v / span; return (v < 0 ? 0 : v) }
    BEGIN {
      if (csv != "") {
        printf "" > csv
        print "second,main,app,renderer,gpu,browser,other,webview,whole" >> csv
      }
      printf "%6s %6s %7s %9s %7s %8s %7s %8s %7s\n", "second", "main", "app", "renderer", "gpu", "browser", "other", "webview", "whole"
    }
    $1 == "G" { grp[$2] = $3; next }
    $1 == "P" { cur[$2] = cs($3); seen[$2] = 1; next }
    $1 == "T" {
      if (!have) {
        for (p in cur) prev[p] = cur[p]
        split("", cur)
        prevT = $2; have = 1
        next
      }
      span = ($2 == "NA" || prevT == "NA") ? interval : $2 - prevT
      if (span <= 0) span = interval
      for (p in prev) if (!(p in cur) && !(p in lost)) lost[p] = n + 1
      split("", d)
      for (p in cur) {
        if (p in prev) d[grp[p]] += cur[p] - prev[p]
        prev[p] = cur[p]
      }
      split("", cur)
      prevT = $2
      n++
      a = pct(d["app"], span); r = pct(d["renderer"], span)
      g = pct(d["gpu"], span); o = pct(d["other"], span)
      w = r + g + o; t = a + w
      A[n] = a; R[n] = r; G[n] = g; W[n] = w; T[n] = t
      printf "%6d %6s %7.1f %9.1f %7.1f %8s %7.1f %8.1f %7.1f\n", n, "NA", a, r, g, "NA", o, w, t
      if (csv != "") printf "%d,NA,%.1f,%.1f,%.1f,NA,%.1f,%.1f,%.1f\n", n, a, r, g, o, w, t >> csv
      next
    }
    function stat(label, arr,    i, s, m) {
      s = 0; m = 0
      for (i = 1; i <= n; i++) { s += arr[i]; if (arr[i] > m) m = arr[i] }
      printf "%-8s %8.1f %8.1f\n", label, s / n, m
    }
    END {
      if (n == 0) { print "No samples were taken."; exit 1 }
      printf "\nSummary for \x27%s\x27 (%% of one core):\n", name
      printf "%-8s %8s %8s\n", "measure", "average", "max"
      printf "%-8s %8s %8s\n", "main", "NA", "NA"
      stat("app", A); stat("renderer", R); stat("gpu", G); stat("webview", W); stat("whole", T)
      for (p in grp) if (!(p in seen)) gone = gone " " p " (never sampled)"
      for (p in lost) gone = gone " " p " (gone at second " lost[p] ")"
      if (gone != "") print "warning: processes missing from the samples:" gone ". The run is partly blind."
      if (csv != "") { close(csv); print "Saved " csv }
    }'
)
