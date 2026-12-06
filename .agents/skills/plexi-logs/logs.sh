#!/usr/bin/env bash
# Usage: logs.sh [channel=alpha] [tail_lines=40]
# Digest of a channel's host log + latest flight session, with CLI-startup noise stripped.
set -euo pipefail
ch=${1:-alpha}; n=${2:-40}
cli="plexi-$ch"; command -v "$cli" >/dev/null || { echo "logs.sh: $cli not on PATH (install the $ch channel)" >&2; exit 1; }
# shortcut: reads the log file directly because no CLI reader exists; replace with one when `plexi debug log` ships.
log="$HOME/.plexi-$ch/plexi.log"; [[ -r $log ]] || { echo "logs.sh: no log at $log" >&2; exit 1; }
noise='program_status: emit skipped|startup: logger ready|cli_front: run|profile: migration to build|dropped foreign channel identity|SIGPIPE handling|retention: skipped|cli_trace: captured|cli: resolved command socket|debug session (list|show)|host: target profile|kind=list_panes|assistant: (loaded user agent|agent registry)|reporting running build identity|host_status: channel'

echo "== host"; "$cli" host status 2>&1 || true

echo; echo "== WARN/ERROR/panic (deduped: count, last seen, message)"
grep -aE '\[(WARN|ERROR)\]|panick' "$log" | grep -avE "$noise" \
  | awk '{ts=substr($0,2,19); m=substr($0,23); gsub(/pane [0-9]+/,"pane N",m); c[m]++; last[m]=ts}
         END{for(m in c) printf "%5d  %s  %s\n", c[m], last[m], substr(m,1,200)}' \
  | sort -k2,3 | tail -30

echo; echo "== last $n log lines (noise stripped)"
grep -avE "$noise" "$log" | tail -"$n" | cut -c1-220

echo; echo "== latest session (focus_changed runs collapsed, CLI calls dropped)"
"$cli" debug session show latest 2>&1 | grep -avE 'cli_call' \
  | awk 'function flush(){if(f) print (f>1? "        ... focus_changed x" f " until " t : last); f=0}
         /focus_changed/{f++; last=$0; t=$1; next} {flush(); print} END{flush()}' | tail -"$n"
