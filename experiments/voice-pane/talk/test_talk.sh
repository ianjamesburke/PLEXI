#!/bin/bash
# Self-check for talk.sh with a fake helper and a fake plexi: no mic, no host.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d -t talk-test)
trap 'rm -rf "$tmp"' EXIT
unset PLEXI_CONFIG_DIR TALK_PLEXI PLEXI_PANE_ID
mkdir "$tmp/model"

cat >"$tmp/helper" <<'EOF'
#!/bin/bash
[ "${FAKE_HELPER_FAIL:-}" ] && { echo "no microphone" >&2; exit 1; }
echo '{"text":"open a terminal on the right"}'
EOF

# Fake plexi: one item is already waiting; two asks appear while the turn waits.
cat >"$tmp/plexi" <<'EOF'
#!/bin/bash
n=$(cat "$FAKE_DIR/polls" 2>/dev/null || echo 0)
case "$1 $2" in
"context current")
  [ "${PLEXI_PANE_ID:-}" = 34 ] || exit 1
  echo '{"context_id":73}' ;;
"experiments list")
  case "${FAKE_SPEECH:-absent}" in
    enabled) echo '[{"name":"voice_speak","enabled":true}]' ;;
    disabled) echo '[{"name":"voice_speak","enabled":false}]' ;;
    invalid) echo 'no data' ;;
    unavailable) echo 'host unavailable' >&2; exit 1 ;;
    *) echo '[]' ;;
  esac ;;
"needs-you list")
  case $n in
  0) echo '{"items":[{"id":"old","kind":"question"}],"ok":true}' ;;
  1) echo '{"items":[{"id":"old","kind":"question"},{"id":"a1","kind":"approval"}],"ok":true}' ;;
  *) echo '{"items":[{"id":"a2","kind":"approval"}],"ok":true}' ;;
  esac ;;
"assistant send")
  printf '%s\n' "$*" >>"$FAKE_DIR/submissions"
  if [ "${FAKE_TIMEOUT:-}" ]; then echo 'transport timed out' >&2; exit 1; fi
  if [ "${FAKE_BUSY:-}" ]; then echo '{"state":"failed","error":"assistant_busy"}'; exit 1; fi
  if [ "${FAKE_SEND_FAIL:-}" ]; then echo "error: assistant experiment disabled" >&2; exit 1; fi
  echo $((n + 1)) >"$FAKE_DIR/polls"
  if [ "$n" -lt 2 ] && [ "${FAKE_IMMEDIATE:-}" != 1 ]; then
    echo '{"state":"waiting_for_permission","turn_id":"t1","pane_id":91}'; exit 2
  fi
  case "${FAKE_REPLY:-}" in
    empty) echo '{"state":"succeeded","turn_id":"t1","reply":""}' ;;
    status) echo '{"state":"succeeded","turn_id":"t1","status":"ok"}' ;;
    failure) echo '{"state":"failed","error":"failed","reply":"partial"}'; exit 1 ;;
    multiline) printf '%s\n' '{"state":"succeeded","turn_id":"t1","reply":"-hello \"world\"\nsecond line"}' ;;
    *) echo '{"state":"succeeded","turn_id":"t1","reply":"done\twith a tab"}' ;;
  esac ;;
esac
EOF
cat >"$tmp/say" <<'EOF'
#!/bin/bash
cat >"$FAKE_DIR/spoken"
echo called >>"$FAKE_DIR/say-calls"
if [ "${FAKE_SAY_FAIL:-}" ]; then echo 'device unavailable' >&2; exit 9; fi
EOF
chmod +x "$tmp/helper" "$tmp/plexi" "$tmp/say"
mkdir "$tmp/bin"
for channel in alpha beta; do
  cat >"$tmp/bin/plexi-$channel" <<EOF
#!/bin/bash
echo '$channel' >>"\$FAKE_DIR/launchers"
exec "$tmp/plexi" "\$@"
EOF
  chmod +x "$tmp/bin/plexi-$channel"
done

run() { # log name, extra env...
  local log=$tmp/$1.tsv; shift
  rm -f "$tmp/polls" "$tmp/say-calls" "$tmp/spoken" "$tmp/submissions"
  env FAKE_DIR="$tmp" TALK_HELPER="$tmp/helper" TALK_MODEL="$tmp/model" TALK_PLEXI="$tmp/plexi" \
    TALK_SAY="$tmp/say" TALK_LOG="$log" "$@" "$here/talk.sh" >"$log.out" 2>&1 || true
  tail -1 "$log"
}
expect() { # name, got, want
  [ "$2" = "$3" ] || { printf 'FAIL %s\n  got:  %s\n  want: %s\n' "$1" "$2" "$3"; exit 1; }
  echo "ok $1"
}
fields() { cut -f5-9; } # asks, ask_kinds, state, heard, detail

run hosted env PLEXI_CHANNEL=alpha PLEXI_PANE_ID=34 PLEXI_CONTEXT_ID=2 FAKE_SPEECH=enabled >/dev/null
expect "only initial submission requests host speech" "$(grep -c -- '--voice' "$tmp/submissions")" 1
expect "host speaks instead of script" "$(test -e "$tmp/say-calls" && echo yes || echo no)" no
expect "spoken submit targets the invoking pane's live context" "$(head -1 "$tmp/submissions")" \
  "assistant send --desktop --voice --context-id 73 --text=open a terminal on the right"
expect "status requests stay with the original Assistant" "$(grep -c '^assistant send --status-for t1 --context-id 73 --pane-id 91$' "$tmp/submissions")" 2
expect "host metrics omit both texts" "$(tail -1 "$tmp/hosted.tsv" | fields)" "$(printf '2\tapprovalx2\tsucceeded\t\t')"
expect "host output omits the prompt" "$(grep -c 'open a terminal' "$tmp/hosted.tsv.out" || true)" 0
run stale env PLEXI_CHANNEL=alpha PLEXI_PANE_ID=35 FAKE_SPEECH=enabled >/dev/null
expect "missing invoking pane never falls back to active" "$(test -e "$tmp/submissions" && echo yes || echo no)" no
run refused env PLEXI_CHANNEL=alpha FAKE_SPEECH=enabled FAKE_SEND_FAIL=1 >/dev/null
expect "a refused send is never retried" "$(wc -l <"$tmp/submissions" | tr -d ' ')" 1
expect "a refused send stays silent" "$(test -e "$tmp/say-calls" && echo yes || echo no)" no
expect "host failure keeps only the state" "$(tail -1 "$tmp/refused.tsv" | cut -f7-9)" "$(printf 'send_failed\t\t')"
run legacy env PLEXI_CHANNEL=alpha FAKE_SPEECH=disabled FAKE_IMMEDIATE=1 >/dev/null
expect "disabled host speech leaves standalone talk intact" "$(cat "$tmp/say-calls")" called
expect "standalone talk does not request host speech" "$(grep -c -- '--voice' "$tmp/submissions" || true)" 0
run direct env PLEXI_CHANNEL=alpha FAKE_SPEECH=enabled FAKE_IMMEDIATE=1 >/dev/null
expect "host owns immediate reply" "$(test -e "$tmp/say-calls" && echo yes || echo no)" no
expect "one direct spoken turn with a single text argument" "$(cat "$tmp/submissions")" \
  "assistant send --desktop --voice --text=open a terminal on the right"
for failure in FAKE_BUSY FAKE_TIMEOUT; do
  run "$failure" env PLEXI_CHANNEL=alpha FAKE_SPEECH=enabled "$failure=1" >/dev/null
  expect "$failure has no retry" "$(wc -l <"$tmp/submissions" | tr -d ' ')" 1
  expect "$failure is silent" "$(test -e "$tmp/say-calls" && echo yes || echo no)" no
done
for discovery in invalid unavailable; do
  run "$discovery" env PLEXI_CHANNEL=alpha FAKE_SPEECH="$discovery" FAKE_IMMEDIATE=1 >/dev/null
  expect "$discovery discovery uses one legacy submission" "$(cat "$tmp/submissions")" \
    "assistant send --desktop --text=open a terminal on the right"
  expect "$discovery discovery has one speaker" "$(cat "$tmp/say-calls")" called
done

for kind in status failure; do
  run "$kind" env PLEXI_CHANNEL=alpha FAKE_REPLY="$kind" FAKE_IMMEDIATE=1 >/dev/null
  expect "$kind never spoken" "$(test -e "$tmp/say-calls" && echo yes || echo no)" no
done
# The CLI sets the destination profile even if an inherited channel disagrees.
env FAKE_DIR="$tmp" TALK_HELPER="$tmp/helper" TALK_MODEL="$tmp/model" TALK_BIN_DIR="$tmp/bin" \
  TALK_SAY="$tmp/say" TALK_LOG="$tmp/cli.tsv" PLEXI_CONFIG_DIR="$tmp/.plexi-alpha" \
  FAKE_IMMEDIATE=1 PLEXI_CHANNEL=beta "$here/talk.sh" >/dev/null
expect "CLI uses the invoking profile" "$(sort -u "$tmp/launchers")" alpha
expect "CLI speaks once" "$(wc -l < "$tmp/say-calls" | tr -d ' ')" 1

expect "two asks counted, old item ignored, tab flattened" "$(run ok env | fields)" \
  "$(printf '2\tapprovalx2\tsucceeded\topen a terminal on the right\tdone with a tab')"
expect "send failure is logged with its reason" "$(run send env FAKE_SEND_FAIL=1 | cut -f7,9)" \
  "$(printf 'send_failed\tassistant send: error: assistant experiment disabled ')"
expect "listen failure is logged with its reason" "$(run listen env FAKE_HELPER_FAIL=1 | cut -f7,9)" \
  "$(printf 'listen_failed\tlisten: no microphone')"
expect "header written once" "$(grep -c '^utc' "$tmp/ok.tsv")" 1
expect "successful reply spoken once from stdin" "$(run speak env PLEXI_CHANNEL=alpha >/dev/null; wc -l <"$tmp/say-calls" | tr -d ' '; cat "$tmp/spoken")" \
  "$(printf '1\ndone\twith a tab')"
expect "immediate success spoken once" "$(run immediate env PLEXI_CHANNEL=alpha FAKE_IMMEDIATE=1 >/dev/null; wc -l <"$tmp/say-calls" | tr -d ' '; cat "$tmp/spoken")" \
  "$(printf '1\ndone\twith a tab')"
expect "multiline quoted leading-option reply passed literally" "$(run literal env PLEXI_CHANNEL=alpha FAKE_REPLY=multiline >/dev/null; cat "$tmp/spoken")" \
  "$(printf '%s\n%s' '-hello "world"' 'second line')"
run empty env PLEXI_CHANNEL=alpha FAKE_REPLY=empty
expect "empty reply not spoken" "$(test -e "$tmp/say-calls" && echo yes || echo no)" no
run playback env PLEXI_CHANNEL=alpha FAKE_SAY_FAIL=1
expect "playback failure logged" "$(tail -1 "$tmp/playback.tsv" | cut -f7,9)" \
  "$(printf 'succeeded\tplayback failed: device unavailable')"
run beta env PLEXI_CHANNEL=beta
expect "beta remains silent" "$(test -e "$tmp/say-calls" && echo yes || echo no)" no
for channel in alpha beta; do
  rm -f "$tmp/polls" "$tmp/launchers" "$tmp/say-calls"
  env FAKE_DIR="$tmp" TALK_HELPER="$tmp/helper" TALK_MODEL="$tmp/model" TALK_BIN_DIR="$tmp/bin" \
    TALK_SAY="$tmp/say" TALK_LOG="$tmp/route-$channel.tsv" PLEXI_CHANNEL="$channel" \
    "$here/talk.sh" >/dev/null 2>&1 || true
  expect "$channel channel uses named launcher" "$(sort -u "$tmp/launchers")" "$channel"
done
rm -f "$tmp/polls" "$tmp/say-calls"
env FAKE_DIR="$tmp" TALK_HELPER="$tmp/helper" TALK_MODEL="$tmp/model" TALK_PLEXI="$tmp/plexi" \
  TALK_SAY="$tmp/say" TALK_LOG="$tmp/wait.tsv" TALK_MAX_WAIT=0 PLEXI_CHANNEL=alpha \
  "$here/talk.sh" >/dev/null 2>&1 || true
expect "permission wait timeout not spoken" "$(test -e "$tmp/say-calls" && echo yes || echo no)" no
echo "all passed"
