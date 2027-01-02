#!/bin/bash
# Run clippy and all tests locally, then post/update the evidence comment and
# set the `local-checks` commit status on the branch's open pull request.
# Plain macOS /bin/bash (3.2) and gh. See docs/ci.md.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT" || exit 1

MARKER="<!-- rusterm-local-checks -->"

die() {
    echo "check-local: $*" >&2
    exit 1
}

format_duration() {
    local total="$1"
    local mins=$((total / 60))
    local secs=$((total % 60))
    if [[ "$mins" -gt 0 ]]; then
        printf '%dm %02ds' "$mins" "$secs"
    else
        printf '%ds' "$secs"
    fi
}

read_load() {
    local raw
    raw="$(sysctl -n vm.loadavg 2>/dev/null || echo "")"
    raw="$(printf '%s' "$raw" | sed 's/^[[:space:]]*{[[:space:]]*//; s/[[:space:]]*}[[:space:]]*$//')"
    if [[ -z "$raw" ]]; then
        echo "unknown"
    else
        echo "$raw"
    fi
}

measure_script_start() {
    local tmpdir i f t out
    tmpdir="$(mktemp -d "${TMPDIR:-/tmp}/rusterm-start-time.XXXXXX")" || {
        echo "unknown"
        return 0
    }
    out=""
    for i in 1 2 3; do
        f="$tmpdir/s-$i-$$-$RANDOM.sh"
        printf '#!/bin/sh\n# %s %s %s\nexit 0\n' "$i" "$$" "$RANDOM" >"$f"
        chmod +x "$f"
        t="$(/usr/bin/perl -MTime::HiRes=time -e 'my $t=time; system(@ARGV); printf "%.2f", time-$t' "$f" 2>/dev/null || echo "?")"
        if [[ -z "$out" ]]; then
            out="${t} s"
        else
            out="${out}, ${t} s"
        fi
    done
    rm -rf "$tmpdir"
    echo "$out"
}

parse_counts() {
    awk '
        /^test result: (ok|FAILED)\. [0-9]+ passed; [0-9]+ failed; [0-9]+ ignored;/ {
            p += $4
            f += $6
            ig += $8
        }
        END {
            printf "%d %d %d\n", p, f, ig
        }
    ' "$1"
}

extract_failed_targets() {
    grep -E '^failed: (--lib|--bins|--test [A-Za-z0-9_-]+)$' "$1" 2>/dev/null | sed 's/^failed: //' || true
}

extract_safe_failed_names() {
    awk '/^test [A-Za-z0-9_:-]+ \.\.\. FAILED$/ { print $2 }' "$1" 2>/dev/null | awk '!seen[$0]++' || true
}

has_doc_failure() {
    awk '
        /^   Doc-tests / { in_doc = 1; next }
        in_doc && /^== times of part / { in_doc = 0 }
        in_doc && (/^test result: FAILED\./ || /\.\.\. FAILED$/) { found = 1 }
        END { exit(found ? 0 : 1) }
    ' "$1" 2>/dev/null
}

contains_line() {
    local needle="$1"
    local haystack="$2"
    printf '%s\n' "$haystack" | grep -Fxq -- "$needle" 2>/dev/null
}

join_csv() {
    local out=""
    local item
    for item in ${@+"$@"}; do
        if [[ -z "$out" ]]; then
            out="$item"
        else
            out="${out}, ${item}"
        fi
    done
    printf '%s' "$out"
}

# ---- pre-flight checks (before acquiring lock or building) ----

if [[ "${1:-}" != "--locked" ]]; then
    if [[ -n "$(git status --porcelain)" ]]; then
        die "working tree is not clean (modified or untracked files present)"
    fi

    expected_rust="$(sed -n 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' rust-toolchain.toml 2>/dev/null | head -n 1)"
    [[ -n "$expected_rust" ]] || die "cannot read channel from rust-toolchain.toml"
    actual_rust="$(rustc --version 2>/dev/null | awk '{print $2}')"
    if [[ "$actual_rust" != "$expected_rust" ]]; then
        die "rustc version mismatch: expected ${expected_rust}, got ${actual_rust:-missing}"
    fi

    git fetch --quiet origin main || die "git fetch origin main failed"
    head_sha="$(git rev-parse HEAD)" || die "cannot read HEAD commit"
    main_sha="$(git rev-parse origin/main)" || die "cannot read origin/main commit"
    if ! git merge-base --is-ancestor "$main_sha" "$head_sha"; then
        die "current branch does not contain the newest origin/main (${main_sha:0:12})"
    fi

    branch="$(git symbolic-ref --quiet --short HEAD 2>/dev/null || true)"
    pr_number=""
    if [[ -n "$branch" ]]; then
        pr_line="$(
            gh pr list --head "$branch" --state open --limit 1 \
                --json number,headRefOid,isDraft \
                --jq '.[0] // empty | "\(.number) \(.headRefOid) \(.isDraft)"'
        )" || die "gh pr list failed"
        if [[ -n "$pr_line" ]]; then
            read -r pr_number pr_head_sha _ <<<"$pr_line"
            if [[ "$pr_head_sha" != "$head_sha" ]]; then
                die "local HEAD (${head_sha:0:12}) is not the newest commit of PR #${pr_number} (${pr_head_sha:0:12})"
            fi
        fi
    fi

    lock_file="${RUSTERM_TEST_LOCK_FILE:-/tmp/rusterm-check-local-$(id -u).lock}"
    if ! lockf -k -t 0 "$lock_file" /usr/bin/true 2>/dev/null; then
        echo "Waiting for another check-local run to finish..." >&2
    fi
    exec lockf -k "$lock_file" /bin/bash "$SCRIPT_DIR/check-local.sh" --locked "$head_sha" "$main_sha" "$pr_number"
fi

head_sha="$2"
main_sha="$3"
pr_number="$4"

logs="$(mktemp -d "${TMPDIR:-/tmp}/rusterm-check-local-logs.XXXXXX")" || die "cannot create temp directory"
trap 'rm -rf "$logs"' EXIT

run_start_utc="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
SECONDS=0

load_start="$(read_load)"
start_time_begin="$(measure_script_start)"
macos_ver="$(sw_vers -productVersion 2>/dev/null || echo unknown)"
macos_build="$(sw_vers -buildVersion 2>/dev/null || echo unknown)"
arch="$(uname -m 2>/dev/null || echo unknown)"
rust_ver="$(rustc --version 2>/dev/null | awk '{print $2}')"
[[ -n "$rust_ver" ]] || rust_ver="unknown"

# ---- run steps (never hide later failures) ----

step_names=()
step_results=()
step_durations=()
step_tests=()
failed_steps=()
failed_targets_all=""
unretriable_failure=0
unretriable_reasons=()

run_simple_step() {
    local name="$1"
    shift
    local log="$logs/${name}.log"
    local step_start=$SECONDS
    local rc=0
    echo "== ${name} ==" >&2
    "$@" >"$log" 2>&1 || rc=$?
    local dur=$((SECONDS - step_start))
    step_names+=("$name")
    step_durations+=("$(format_duration "$dur")")
    step_tests+=("-")
    if [[ "$rc" -eq 0 ]]; then
        step_results+=("passed")
        echo "${name}: passed ($(format_duration "$dur"))" >&2
    else
        step_results+=("failed")
        failed_steps+=("$name")
        echo "${name}: failed ($(format_duration "$dur"))" >&2
    fi
}

run_part_step() {
    local part="$1"
    local name="part-${part}"
    local log="$logs/${name}.log"
    local step_start=$SECONDS
    local rc=0
    echo "== ${name} ==" >&2
    CARGO_PROFILE_TEST_DEBUG=line-tables-only ./scripts/test-part.sh "$part" >"$log" 2>&1 || rc=$?
    local dur=$((SECONDS - step_start))

    local counts p f ig
    counts="$(parse_counts "$log")"
    read -r p f ig <<<"$counts"
    step_names+=("$name")
    step_durations+=("$(format_duration "$dur")")
    step_tests+=("${p} passed, ${f} failed, ${ig} ignored")

    if [[ "$rc" -eq 0 ]]; then
        step_results+=("passed")
        echo "${name}: passed ($(format_duration "$dur"), ${p} passed, ${f} failed, ${ig} ignored)" >&2
        return 0
    fi

    local targets
    targets="$(extract_failed_targets "$log")"
    if ! grep -q "^== times of part ${part} ==$" "$log" 2>/dev/null; then
        step_results+=("failed (build failed)")
        unretriable_failure=1
        unretriable_reasons+=("${name} build failed")
        echo "${name}: build failed ($(format_duration "$dur"))" >&2
        return 0
    fi

    local doc_failed=0
    if [[ "$part" == "1" ]]; then
        if [[ -z "$targets" ]] || has_doc_failure "$log"; then
            doc_failed=1
            unretriable_failure=1
            unretriable_reasons+=("doc test failed")
        fi
    fi

    if [[ -n "$targets" ]]; then
        local t
        while IFS= read -r t; do
            [[ -n "$t" ]] || continue
            if ! contains_line "$t" "$failed_targets_all"; then
                if [[ -z "$failed_targets_all" ]]; then
                    failed_targets_all="$t"
                else
                    failed_targets_all="${failed_targets_all}"$'\n'"$t"
                fi
            fi
        done <<<"$targets"
    fi

    if [[ "$doc_failed" == "1" && -n "$targets" ]]; then
        step_results+=("failed (doc test failed, will retry files)")
    elif [[ "$doc_failed" == "1" ]]; then
        step_results+=("failed (doc test failed)")
    else
        step_results+=("failed (will retry)")
    fi
    echo "${name}: failed ($(format_duration "$dur"), ${p} passed, ${f} failed, ${ig} ignored)" >&2
}

run_simple_step "fmt" cargo fmt --all -- --check
run_simple_step "names" ./scripts/ci-names.sh
run_simple_step "docs" ./scripts/ci-docs.sh
run_simple_step "clippy" cargo clippy --workspace --all-targets --locked -- -D warnings
run_simple_step "clippy-devtools" cargo clippy --workspace --all-targets --features devtools --locked -- -D warnings
run_part_step 1
run_part_step 2

# ---- retry failed test targets alone ----

retried_passed=()
retried_failed_targets=()
retried_failed_details=()
retry_idx=0

if [[ -n "$failed_targets_all" ]]; then
    while IFS= read -r target; do
        [[ -n "$target" ]] || continue
        retry_idx=$((retry_idx + 1))
        retry_log="$logs/retry-${retry_idx}.log"
        retry_start=$SECONDS
        rc=0
        echo "== retry: ${target} ==" >&2
        # shellcheck disable=SC2086 # "--test NAME" is two arguments.
        CARGO_PROFILE_TEST_DEBUG=line-tables-only cargo test --workspace --locked --no-fail-fast $target >"$retry_log" 2>&1 || rc=$?
        retry_dur=$((SECONDS - retry_start))
        counts="$(parse_counts "$retry_log")"
        read -r p f ig <<<"$counts"
        step_names+=("retry: ${target}")
        step_durations+=("$(format_duration "$retry_dur")")
        step_tests+=("${p} passed, ${f} failed, ${ig} ignored")
        if [[ "$rc" -eq 0 ]]; then
            step_results+=("passed")
            retried_passed+=("$target")
            echo "retry ${target}: passed ($(format_duration "$retry_dur"))" >&2
        else
            step_results+=("failed")
            retried_failed_targets+=("$target")
            safe_names="$(extract_safe_failed_names "$retry_log")"
            if [[ -n "$safe_names" ]]; then
                while IFS= read -r tname; do
                    [[ -n "$tname" ]] || continue
                    retried_failed_details+=("${target}: \`${tname}\`")
                done <<<"$safe_names"
            else
                retried_failed_details+=("${target}")
            fi
            echo "retry ${target}: failed ($(format_duration "$retry_dur"))" >&2
        fi
    done <<<"$failed_targets_all"
fi

load_end="$(read_load)"
start_time_end="$(measure_script_start)"
total_dur=$SECONDS
total_human="$(format_duration "$total_dur")"

# ---- verify tree and commit did not change during the run ----

if [[ -n "$(git status --porcelain)" ]]; then
    echo "check-local: working tree changed during the run; writing nothing to GitHub" >&2
    exit 1
fi
end_head_sha="$(git rev-parse HEAD 2>/dev/null || echo "")"
if [[ "$end_head_sha" != "$head_sha" ]]; then
    echo "check-local: HEAD changed during the run (${head_sha:0:12} -> ${end_head_sha:0:12}); writing nothing to GitHub" >&2
    exit 1
fi

# ---- verdict and evidence comment ----

retry_pass_count=${#retried_passed[@]}
retry_fail_count=${#retried_failed_targets[@]}
failed_step_count=${#failed_steps[@]}
unretriable_count=${#unretriable_reasons[@]}

if [[ "$unretriable_failure" -eq 1 || "$failed_step_count" -gt 0 || "$retry_fail_count" -gt 0 ]]; then
    verdict="failure"
    headline="**Local checks: failed**"
    parts_summary=()
    if [[ "$failed_step_count" -gt 0 ]]; then
        parts_summary+=("$(join_csv ${failed_steps[@]+"${failed_steps[@]}"})")
    fi
    if [[ "$unretriable_count" -gt 0 ]]; then
        parts_summary+=("$(join_csv ${unretriable_reasons[@]+"${unretriable_reasons[@]}"})")
    fi
    if [[ "$retry_fail_count" -gt 0 ]]; then
        parts_summary+=("${retry_fail_count} failed twice")
    fi
    status_desc="failed: $(join_csv ${parts_summary[@]+"${parts_summary[@]}"}) (${total_human})"
elif [[ "$retry_pass_count" -gt 0 ]]; then
    verdict="success"
    if [[ "$retry_pass_count" -eq 1 ]]; then
        headline="**Local checks: passed, 1 test file only the second time**"
        status_desc="passed, 1 test file only the second time (${total_human})"
    else
        headline="**Local checks: passed, ${retry_pass_count} test files only the second time**"
        status_desc="passed, ${retry_pass_count} test files only the second time (${total_human})"
    fi
else
    verdict="success"
    headline="**Local checks: passed**"
    status_desc="passed in ${total_human}"
fi

# GitHub commit status description limit is 140 characters.
status_desc="${status_desc:0:140}"

comment_file="$logs/comment.md"
{
    printf '%s\n\n' "$headline"
    printf '| Field | Value |\n'
    printf '| --- | --- |\n'
    printf '| Commit | `%s` |\n' "$head_sha"
    printf '| Contains `main` | `%s` |\n' "$main_sha"
    printf '| Date (UTC) | %s |\n' "$run_start_utc"
    printf '| Duration | %s |\n' "$total_human"
    printf '| macOS | %s (%s) %s |\n' "$macos_ver" "$macos_build" "$arch"
    printf '| Rust | %s |\n' "$rust_ver"
    printf '| Load | start `%s`; end `%s` |\n' "$load_start" "$load_end"
    printf '| New script start | start `%s`; end `%s` |\n' "$start_time_begin" "$start_time_end"
    printf '\n'
    printf '| Step | Result | Duration | Tests |\n'
    printf '| --- | --- | --- | --- |\n'
    i=0
    while [[ "$i" -lt "${#step_names[@]}" ]]; do
        printf '| %s | %s | %s | %s |\n' \
            "${step_names[$i]}" \
            "${step_results[$i]}" \
            "${step_durations[$i]}" \
            "${step_tests[$i]}"
        i=$((i + 1))
    done

    if [[ "$retry_pass_count" -gt 0 ]]; then
        printf '\n**Passed only the second time:**\n'
        for t in ${retried_passed[@]+"${retried_passed[@]}"}; do
            printf -- '- `%s`\n' "$t"
        done
    fi

    if [[ "$retry_fail_count" -gt 0 ]]; then
        printf '\n**Failed twice:**\n'
        for d in ${retried_failed_details[@]+"${retried_failed_details[@]}"}; do
            printf -- '- %s\n' "$d"
        done
    fi

    if [[ "$unretriable_count" -gt 0 ]]; then
        printf '\n**Not retried:**\n'
        for r in ${unretriable_reasons[@]+"${unretriable_reasons[@]}"}; do
            printf -- '- %s\n' "$r"
        done
    fi

    printf '\n%s\n' "$MARKER"
} >"$comment_file"

# ---- no open PR: print evidence and write nothing ----

if [[ -z "$pr_number" ]]; then
    cat "$comment_file"
    [[ "$verdict" == "success" ]]
    exit $?
fi

# ---- publish comment, status, and rerun failed CI if applicable ----

repo="$(gh repo view --json nameWithOwner --jq .nameWithOwner)" || die "gh repo view failed"
[[ -n "$repo" ]] || die "cannot determine repository name"

existing_comment_id="$(
    gh api "repos/${repo}/issues/${pr_number}/comments" --paginate \
        --jq ".[] | select((.body // \"\") | contains(\"${MARKER}\")) | .id" | head -n 1
)" || die "failed to query existing PR comments"

if [[ -n "$existing_comment_id" ]]; then
    gh api -X PATCH "repos/${repo}/issues/comments/${existing_comment_id}" \
        -F "body=@${comment_file}" >/dev/null || die "failed to update PR comment ${existing_comment_id}"
else
    gh pr comment "$pr_number" --body-file "$comment_file" >/dev/null || die "failed to post PR comment"
fi

gh api -X POST "repos/${repo}/statuses/${head_sha}" \
    -f "state=${verdict}" \
    -f "context=local-checks" \
    -f "description=${status_desc}" >/dev/null || die "failed to set local-checks commit status"

run_line="$(
    gh run list --workflow ci.yml --event pull_request --commit "$head_sha" --limit 1 \
        --json databaseId,status,conclusion \
        --jq '.[0] // empty | "\(.databaseId) \(.status) \(.conclusion // "")"'
)" || die "failed to query ci workflow runs"

if [[ -z "$run_line" ]]; then
    echo "No ci pull_request run found for commit ${head_sha:0:12} (the branch may have a conflict with main)." >&2
else
    read -r run_id run_status run_conclusion <<<"$run_line"
    if [[ "$run_status" != "completed" ]]; then
        echo "Waiting for ci run ${run_id} to finish..." >&2
        gh run watch "$run_id" >/dev/null || die "gh run watch ${run_id} failed"
        run_conclusion="$(gh run view "$run_id" --json conclusion --jq .conclusion)" || die "failed to read conclusion of ci run ${run_id}"
    fi
    if [[ "$run_conclusion" == "failure" ]]; then
        echo "Repeating failed jobs of ci run ${run_id}..." >&2
        gh run rerun "$run_id" --failed >/dev/null || die "gh run rerun ${run_id} --failed failed"
    fi
fi

[[ "$verdict" == "success" ]]
