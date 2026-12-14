#!/bin/bash
# talk: one spoken instruction to the Plexi Assistant, one log row per press.
# usage: talk.sh [16khz-mono.wav]   a wav skips the microphone (self-test)
set -u

here=$(cd "$(dirname "$0")" && pwd) || exit 1
# The local experiment reuses the helper and model built in the spike checkout.
spike=$here/../../../worktrees/claude/voice-pane-spike/experiments/voice-pane
helper=${TALK_HELPER:-$spike/helper/target/release/plexi-voice}
model=${TALK_MODEL:-$spike/models/parakeet-tdt-0.6b-v3-int8}
# Both run surfaces set the destination profile. A terminal may have inherited
# another channel, even when the user explicitly invoked a named launcher.
profile=${PLEXI_CONFIG_DIR:-}
channel=${PLEXI_CHANNEL:-alpha}
case "${profile##*/}" in
  .plexi-*) channel=${profile##*/.plexi-} ;;
  .plexi) echo "talk: use a named experiment channel" >&2; exit 1 ;;
esac
plexi=${TALK_PLEXI:-${TALK_BIN_DIR:-$HOME/.local/bin}/plexi-$channel}
jq=${TALK_JQ:-/opt/homebrew/bin/jq}
say=${TALK_SAY:-/usr/bin/say}
log=${TALK_LOG:-$here/log.tsv}
max_wait=${TALK_MAX_WAIT:-180} # seconds one press may wait on approvals

for tool in "$helper" "$plexi" "$jq"; do
  [ -x "$tool" ] || { echo "talk: missing $tool; fix its path at the top of $0" >&2; exit 1; }
done
[ -d "$model" ] || { echo "talk: missing model dir $model; fix its path at the top of $0" >&2; exit 1; }

now_ms() { /usr/bin/perl -MTime::HiRes=time -e 'printf "%d\n", time * 1000'; }
flat() { printf '%s' "$1" | tr '\t\n' '  '; }
ask_ids() { "$plexi" needs-you list --json 2>/dev/null | "$jq" -r '.items[]? | "\(.id) \(.kind)"'; }

listen_ms= first_ms= turn_ms= asks=0 ask_kinds= heard= speaker=script
row() { # state, detail
  local prompt=$heard detail=$2
  if [ "$speaker" = host ]; then prompt=; detail=; fi
  [ -f "$log" ] || printf 'utc\tlisten_ms\tfirst_ms\tturn_ms\tasks\task_kinds\tstate\theard\tdetail\n' >"$log"
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$(date -u +%FT%TZ)" "$listen_ms" "$first_ms" "$turn_ms" \
    "$asks" "$ask_kinds" "$1" "$(flat "$prompt")" "$(flat "$detail")" >>"$log"
}
fail() { # state, message
  row "$1" "$2"
  echo "talk: $2" >&2
  exit 1
}

err=$(mktemp -t talk-err) || exit 1
trap 'rm -f "$err"' EXIT

t0=$(now_ms)
out=$("$helper" "$model" "$@" 2>"$err") || fail listen_failed "listen: $(cat "$err")"
heard=$(printf '%s' "$out" | "$jq" -r '.text // empty' 2>"$err") || fail listen_failed "listen: bad helper output: $(cat "$err")"
t1=$(now_ms)
listen_ms=$((t1 - t0))
[ -n "$heard" ] || fail silence "heard nothing"

before=$(ask_ids)
seen=
# Pick one speaker before submitting. Retrying with a different flag could
# execute the same instruction twice, even if the first response was lost.
context=
submit=(assistant send --desktop)
if [ "$channel" != beta ]; then
  if ! experiments=$("$plexi" experiments list --json 2>"$err") ||
     ! host_voice=$(printf '%s' "$experiments" | "$jq" -r 'if type == "array" then any(.[]; .name == "voice_speak" and .enabled == true) else error("expected experiment list") end' 2>"$err"); then
    echo "talk: cannot check host speech, using local say: $(cat "$err")" >&2
  elif [ "$host_voice" = true ]; then
    speaker=host
    submit+=(--voice)
    # Resolve the invoking pane once. Its spawn-time context may be stale.
    if [ -n "${PLEXI_PANE_ID:-}" ]; then
      if ! current=$("$plexi" context current --json 2>"$err") ||
         ! context=$(printf '%s' "$current" | "$jq" -er '.context_id | numbers' 2>"$err"); then
        fail send_failed "cannot resolve the invoking pane's context"
      fi
      submit+=(--context-id "$context")
    fi
  fi
fi
[ "$speaker" = host ] || echo "Heard: $heard"
reply=$("$plexi" "${submit[@]}" --text="$heard" 2>"$err")
# first_ms: until the Assistant answered or first asked. turn_ms also counts the person's clicks.
first_ms=$(($(now_ms) - t1))
state=$(printf '%s' "$reply" | "$jq" -r '.state // empty' 2>/dev/null)
if [ -z "$state" ]; then
  turn_ms=$first_ms
  [ "$speaker" != host ] || fail send_failed "assistant send failed"
  fail send_failed "assistant send: $(cat "$err") $reply"
fi
turn=$(printf '%s' "$reply" | "$jq" -r '.turn_id // empty')
poll=(assistant send --status-for "$turn")
if [ "$speaker" = host ] && [ "$state" = waiting_for_permission ]; then
  [ -z "$context" ] || poll+=(--context-id "$context")
  if pane=$(printf '%s' "$reply" | "$jq" -er '.pane_id | numbers' 2>"$err"); then
    poll+=(--pane-id "$pane")
  elif [ -z "$context" ]; then
    turn_ms=$first_ms
    fail status_failed "missing Assistant owner"
  fi
fi

deadline=$((SECONDS + max_wait))
while [ "$state" = waiting_for_permission ]; do
  seen=$(printf '%s\n%s\n' "$seen" "$(ask_ids)")
  if [ "$SECONDS" -ge "$deadline" ] || [ -z "$turn" ]; then
    state=gave_up_waiting
    break
  fi
  sleep 1
  reply=$("$plexi" "${poll[@]}" 2>"$err")
  state=$(printf '%s' "$reply" | "$jq" -r '.state // "status_failed"' 2>/dev/null)
done
turn_ms=$(($(now_ms) - t1))

# Asks: needs-you items that showed up while this turn waited.
new=$(printf '%s\n' "$seen" | sort -u | grep -v '^$' | grep -vxF -f <(printf '%s\n' "$before" | grep -v '^$'; echo __none__))
if [ -n "$new" ]; then
  asks=$(printf '%s\n' "$new" | wc -l | tr -d ' ')
  ask_kinds=$(printf '%s\n' "$new" | cut -d' ' -f2 | sort | uniq -c | awk '{printf "%s%sx%s", sep, $2, $1; sep=","}')
fi

detail=$(printf '%s' "$reply" | "$jq" -r '.reply // .error // .status // empty' 2>/dev/null)
if [ "$state" = succeeded ] && [ "$channel" != beta ] && [ "$speaker" = script ]; then
  spoken_reply=$(printf '%s' "$reply" | "$jq" -r '.reply | strings' 2>"$err") ||
    fail invalid_reply "reply: $(cat "$err")"
  if [[ "$spoken_reply" =~ [^[:space:]] ]] && ! printf '%s' "$spoken_reply" | "$say" 2>"$err"; then
    playback_error=$(cat "$err")
    [ -n "$playback_error" ] || playback_error='say exited non-zero'
    detail="playback failed: $playback_error"
    echo "talk: $detail" >&2
  fi
fi
row "$state" "$detail"
echo "Assistant: $state"
[ "$state" = succeeded ]
