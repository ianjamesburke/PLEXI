#!/usr/bin/env bash
# Print one test selection token per line for filter_check.py. See the table for
# libtest filters and suite tokens.
# Taxonomy and scene selection: src/testing/TESTING.md.
# Unknown src/ module relationships report ::, never no tests; replace that
# broad fallback with reviewed relevant filters.
# scripts/** selects no Rust filters; run script-specific checks separately.
# With no arguments, detect branch + staged + unstaged + untracked paths against
# SCOPED_TEST_BASE (default origin/alpha), using the merge base. Set this to the
# actual PR base for aggregate lanes. Detection failure conservatively selects ::.
# The path table lives in scoped-tests.table (tested for drift by test_filter_check.py).
# Selection always exits 0. --selftest is a diagnostic and exits 1 on failure.
# The sibling docs_gate_scope.py classifies Markdown for the Rust suite.
# --compile-inputs applies that same classification to an explicit merged path
# list, including Rust and Cargo files that have no scoped host test filter.

table_file="$(dirname "$0")/scoped-tests.table"
layout_check=check:ui-layout
compile_inputs=0

# Path -> filters comes from scoped-tests.table (first matching row wins).
select_filters() {
    local path patterns filters pattern filter
    local -a pats words
    # An unreadable table must never read as "no tests apply".
    if ! grep -q $'\t' "$table_file" 2>/dev/null; then
        printf 'scoped-tests: cannot read a path table with rows at %s; selecting the full host suite\n' "$table_file" >&2
        printf '%s\n' :: "$layout_check"
        return 0
    fi
    for path in "$@"; do
        path=${path#./}
        if [[ "$compile_inputs" == 1 ]]; then
            case "$path" in
                *.rs|Cargo.toml|*/Cargo.toml|Cargo.lock|*/Cargo.lock|rust-toolchain|rust-toolchain.toml|.cargo/config|.cargo/config.toml)
                    printf '%s\n' ::
                    continue ;;
            esac
        fi
        if [[ "$path" == src/* || "$path" == tests/scenes/* ]]; then
            printf '%s\n' "$layout_check"
        fi
        # The Markdown classifier decides whether Rust tests apply. Other
        # suites still come from the path table.
        if [[ "$path" == *.md ]] && ! python3 "$(dirname "$0")/docs_gate_scope.py" "$path" >/dev/null 2>&1; then
            printf '%s\n' ::
        fi
        while IFS=$'\t' read -r patterns filters || [[ -n "$patterns" ]]; do
            [[ -z "$patterns" || "$patterns" == \#* ]] && continue
            IFS='|' read -ra pats <<< "$patterns"
            for pattern in "${pats[@]}"; do
                # shellcheck disable=SC2053 # the table entry is a glob
                if [[ "$path" == $pattern ]]; then
                    read -ra words <<< "$filters"
                    for filter in "${words[@]}"; do
                        if [[ "$path" != *.md || "$filter" == suite:* ]]; then
                            printf '%s\n' "$filter"
                        fi
                    done
                    break 2
                fi
            done
        done < "$table_file"
    done | LC_ALL=C sort -u
}

selftest() {
    local got first second
    got=$(select_filters NORTH_STAR.md docs/explorer.md)
    [[ -z "$got" ]] || { printf 'FAIL docs-only selected: %s\n' "$got"; return 1; }
    printf 'PASS non-embedded docs-only: <empty>\n'
    got=$(select_filters docs/CONFIG.md)
    [[ "$got" == :: ]] || { printf 'FAIL embedded markdown: %s\n' "$got"; return 1; }
    got=$(select_filters plugins/AGENTS.md)
    [[ "$got" == "::"$'\n'suite:python ]] || { printf 'FAIL include_dir markdown: %s\n' "$got"; return 1; }
    printf 'PASS embedded markdown -> :: (code)\n'
    got=$(select_filters src/host/model.rs)
    [[ "$got" == *host::* && "$got" == *testing::* ]] || { printf 'FAIL host: %s\n' "$got"; return 1; }
    printf 'PASS host: %s\n' "${got//$'\n'/ }"
    got=$(select_filters src/ui/widgets.rs)
    [[ "$got" == *ui_tests::* && "$got" != *scene_suite* ]] || { printf 'FAIL UI: %s\n' "$got"; return 1; }
    [[ "$(select_filters src/scenes.rs)" == *scene_suite* ]] || { printf 'FAIL shared scene runner requires suite\n'; return 1; }
    [[ "$(select_filters tests/scenes/example.toml)" != *scene_suite* ]] || { printf 'FAIL individual scene selected entire suite\n'; return 1; }
    [[ "$(select_filters src/editor/example.rs)" != *scene_suite* ]] || { printf 'FAIL editor selected entire suite\n'; return 1; }
    printf 'PASS targeted UI and editor; shared scene runner selects suite\n'
    printf 'PASS UI: %s\n' "${got//$'\n'/ }"
    first=$(select_filters src/ui/widgets.rs src/host/model.rs src/host/model.rs)
    second=$(select_filters src/ui/widgets.rs src/host/model.rs src/host/model.rs)
    [[ "$first" == "$second" ]] || { printf 'FAIL determinism\n'; return 1; }
    [[ "$first" == "$(select_filters src/host/model.rs src/ui/widgets.rs)" ]] || return 1
    printf 'PASS determinism: byte-identical, sorted and deduplicated\n'
    [[ "$(select_filters src/future/module.rs)" == "::"$'\n'"$layout_check" ]] || return 1
    [[ "$(select_filters tests/scenes/example.toml)" == *"$layout_check"* ]] || { printf 'FAIL scene edit skips layout guard\n'; return 1; }
    [[ -z "$(select_filters scripts/example.sh)" ]] || return 1
    [[ "$(select_filters plugins/example/app.py sdk/python/example.py)" == suite:python ]] || return 1
    printf 'PASS unknown src: :: and layout guard; scripts: <empty>; PGAP: suite:python\n'
}

if [[ "${1:-}" == --compile-inputs ]]; then
    shift
    compile_inputs=1
    set -o pipefail
    select_filters "$@" | sed '/^check:/d; /^suite:/d'
    exit $?
fi

if [[ "${1:-}" == --selftest ]]; then
    selftest
    exit $?
fi
if [[ $# -gt 0 ]]; then
    select_filters "$@"
else
    root=$(git rev-parse --show-toplevel) &&
        base=$(git merge-base "${SCOPED_TEST_BASE:-origin/alpha}" HEAD)
    if [[ $? -ne 0 ]]; then
        printf 'scoped-tests: cannot detect base; selecting the full host suite\n' >&2
        printf '%s\n' :: "$layout_check"
    else
        paths=()
        # NUL delimiters preserve spaces, Unicode, newlines and Git-quoted names.
        # A failed producer emits an unknown src path, forcing the broad fallback.
        while IFS= read -r -d '' path; do
            paths+=("$path")
        done < <(
            git -C "$root" diff --name-only --no-renames -z "$base" -- ||
                printf 'src/__detection_failed__\0'
            git -C "$root" ls-files --others --exclude-standard -z ||
                printf 'src/__detection_failed__\0'
        )
        select_filters "${paths[@]}"
    fi

fi
exit 0
