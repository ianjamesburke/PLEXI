---
name: plexi-logs
description: "Read what a Plexi channel's host actually did: host status, deduped WARN/ERROR, recent log lines and the latest flight session, with CLI-startup and self-call noise stripped. Use when Ian asks about recent activity, user logs, what happened in alpha/beta, or before diagnosing a live bug."
---

# Plexi logs

Run first, read output, then dig:

```
.agents/skills/plexi-logs/logs.sh [channel=alpha] [tail_lines=40]
```

Sections: `host` (running vs installed build), `WARN/ERROR` (counted, last seen, pane ids folded), last N log lines, latest session trace (focus_changed runs collapsed, `cli_call` dropped).

Digging further:
- Older sessions: `plexi-<ch> debug session list`, then `debug session show <id> --pane N --join-agents`.
- One pattern in the raw log: `grep -a '<pattern>' ~/.plexi-<ch>/plexi.log`. Rotated days sit beside it as `plexi-YYYY-MM-DD.log`.
- New noise line? Add it to `noise` in `logs.sh`; never filter WARN/ERROR content you haven't read.

Report: what Ian did, then anomalies (interleaved lines, warn spam, freezes, stale running build), each with its log line.
