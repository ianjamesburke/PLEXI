#!/usr/bin/env bash
# Runs the SDK pytest suite and every bundled plugin pytest suite (stint 1883).
# Plugins are discovered as plugins/<name>/tests. plugins/dev holds probes and
# fixtures that no pack bundles, so it is not walked. Needs uv only: no Rust
# build, no host, no GPU. Prints one result line per suite; exits non-zero if
# any suite fails.
set -uo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
sdk="$root/sdk/python"
# Pinned to the bundled runtime's minor version so uv never falls back to a
# system Python that predates the SDK's floor.
pytest=(uv run --python 3.12 --project "$sdk" --with pytest --with pytest-asyncio pytest -p no:cacheprovider -q)

failed=()
run_suite() { # name dir
  local name="$1" dir="$2" log status start
  log="$(mktemp)"
  start=$SECONDS
  if (cd "$dir" && "${pytest[@]}" tests) >"$log" 2>&1; then status=pass; else status=FAIL; failed+=("$name"); fi
  printf 'suite=%s status=%s secs=%d %s\n' "$name" "$status" $((SECONDS - start)) "$(tail -n 1 "$log")"
  if [[ $status == FAIL ]]; then cat "$log"; fi
  rm -f "$log"
}

run_suite sdk "$sdk"
for tests in "$root"/plugins/*/tests; do
  [[ -d $tests ]] || continue
  dir="$(dirname "$tests")"
  run_suite "plugin:$(basename "$dir")" "$dir"
done

if ((${#failed[@]})); then
  echo "FAILED suites: ${failed[*]}" >&2
  exit 1
fi
echo "all suites passed"
