#!/bin/bash
# Run one of the two parts of the tests. CI runs both at the same time (#260).
# Together they run what `cargo test --workspace --locked` runs.
# Usage: test-part.sh [--list] 1|2
#   --list  Print what the part runs, one target on each line, and run nothing.
#
# The part builds its targets first and then runs several test files at the same
# time (#487): most tests only wait. Each file is still one program, started by
# cargo, so what a lock inside a file keeps apart stays apart.
# Beside one heavy file run RUSTERM_TEST_JOBS others, by default 2.
set -euo pipefail

# One target, its output in a file and then in one piece on the screen. The
# script calls itself for this.
if [[ "${1:-}" == "--one" ]]; then
    logs="$2"
    target="$3"
    file="$logs/${target// /_}"
    status=0
    SECONDS=0
    # At once: a file that hangs is named when the job reaches its time limit.
    echo "start $target"
    # shellcheck disable=SC2086 # "--test NAME" is two arguments.
    cargo test --workspace --locked --no-fail-fast $target >"$file.log" 2>&1 || status=$?
    echo "$status" >"$file.status"
    echo "$SECONDS" >"$file.seconds"
    # One that died while it printed must not keep the others waiting, so the
    # wait ends after RUSTERM_PRINT_WAIT seconds.
    end=$((SECONDS + ${RUSTERM_PRINT_WAIT:-60}))
    until mkdir "$logs/printing" 2>/dev/null; do
        [[ $SECONDS -lt $end ]] || break
        sleep 0.1
    done
    cat "$file.log"
    rmdir "$logs/printing" 2>/dev/null || true
    exit 0
fi

cd "$(dirname "$0")/.."

# Part 1 is the unit tests, the doc tests and these files. Part 2 is every other
# file in tests/, so a new file needs no change here. When the parts need
# clearly different times on CI, move a file. The slowest come first, so that
# none of them starts last.
part_1="start_on_show message_draft bundle_rush control_starts daemon_reopen hive ask_user new_tabs control_waits"

# These use the processor or the disk, so they get slower beside each other
# instead of faster: one of them at a time. The others mostly wait. The runner
# has three cores.
heavy="move_in rush_pair bundle_rush bundle_names bundle_folders beside_old_app"

# These and the unit tests run after the others, with nothing beside them: they
# fail when what they wait for comes a second or two late. The unit tests have
# many tests of that kind.
alone="ask_user control_waits daemon_find_clear late_answer link_open_failed links live new_tabs quick_tabs rename_standin run_button seen small_waits start_disk window_redraws window_waits workspace"

list=""
if [[ "${1:-}" == "--list" ]]; then
    list=1
    shift
fi
part="${1:-}"
if [[ $# -ne 1 || ! "$part" =~ ^[12]$ ]]; then
    echo "usage: test-part.sh [--list] 1|2" >&2
    exit 1
fi

targets=()
if [[ "$part" == 1 ]]; then
    targets+=(--lib --bins)
    for name in $part_1; do
        targets+=("--test $name")
    done
else
    for file in tests/*.rs; do
        name="$(basename "$file" .rs)"
        [[ " $part_1 " == *" $name "* ]] || targets+=("--test $name")
    done
fi

if [[ -n "$list" ]]; then
    printf '%s\n' "${targets[@]}"
    [[ "$part" != 1 ]] || echo "--doc"
    exit 0
fi

one_by_one=()
together=()
later=()
for target in "${targets[@]}"; do
    if [[ "$target" == --lib || " $alone " == *" ${target#--test } "* ]]; then
        later+=("$target")
    elif [[ " $heavy " == *" ${target#--test } "* ]]; then
        one_by_one+=("$target")
    else
        together+=("$target")
    fi
done

SECONDS=0
# One build for all, so that the runs below only wait for tests.
# shellcheck disable=SC2068 # "--test NAME" is two arguments.
cargo test --workspace --locked --no-run ${targets[@]}
build=$SECONDS

logs="$(mktemp -d "${TMPDIR:-/tmp}/test-part.XXXXXX")"
trap 'rm -rf "$logs"' EXIT
script="scripts/test-part.sh"
# The heavy ones in a row of their own, beside the others.
(
    for target in ${one_by_one[@]+"${one_by_one[@]}"}; do
        "$script" --one "$logs" "$target"
    done
) &
heavy_row=$!
printf '%s\0' "${together[@]}" |
    xargs -0 -n 1 -P "${RUSTERM_TEST_JOBS:-2}" "$script" --one "$logs"
wait "$heavy_row"
for target in ${later[@]+"${later[@]}"}; do
    "$script" --one "$logs" "$target"
done

# A failure does not stop what is behind it, so one run shows every failure
# (#290). The part still fails, with the status of the first target that failed.
# A target without a status did not run, and that is a failure too.
status=0
for target in "${targets[@]}"; do
    one="$(cat "$logs/${target// /_}.status" 2>/dev/null || echo 1)"
    if [[ "$one" != 0 ]]; then
        echo "failed: $target" >&2
        [[ "$status" != 0 ]] || status=$one
    fi
done
if [[ "$part" == 1 ]]; then
    # Cargo does not run doc tests together with chosen targets.
    doc_status=0
    cargo test --workspace --locked --no-fail-fast --doc || doc_status=$?
    [[ "$status" != 0 ]] || status=$doc_status
fi

# For the next split of the parts: no need to read the whole log.
for target in "${targets[@]}"; do
    echo "$(cat "$logs/${target// /_}.seconds" 2>/dev/null || echo 0) $target"
done | sort -rn >"$logs/times"
printf '== times of part %s ==\n%5ss  build\n%5ss  the whole part\n' "$part" "$build" "$SECONDS"
head -n 10 "$logs/times" | while read -r seconds target; do
    printf '%5ss  %s\n' "$seconds" "$target"
done
exit "$status"
