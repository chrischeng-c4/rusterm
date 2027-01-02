#!/bin/bash
# The last job of ci: does the gate pass? See docs/ci.md.
# It takes EVENT, DRAFT and DOCUMENTS (the answer of ci-files.sh), the results
# of the other jobs in LINUX, FILES, LINT and TESTS, and for a ready non-doc
# pull request reads the commit status `local-checks` on HEAD_SHA.
set -uo pipefail

gate_passes() {
    [[ "$LINUX" == "success" && "$FILES" == "success" ]] || return 1
    case "$EVENT" in
        workflow_dispatch)
            [[ "$LINT" == "success" && "$TESTS" == "success" ]]
            ;;
        push)
            [[ "$LINT" == "success" || "$LINT" == "skipped" ]] || return 1
            [[ "$TESTS" == "success" || "$TESTS" == "skipped" ]]
            ;;
        pull_request)
            [[ "$LINT" == "success" || "$LINT" == "skipped" ]] || return 1
            [[ "$TESTS" == "success" || "$TESTS" == "skipped" ]] || return 1
            [[ "$DRAFT" == "true" || "$DOCUMENTS" == "yes" || "$LOCAL_CHECKS" == "success" ]]
            ;;
        *)
            return 1
            ;;
    esac
}

# The test takes only the function.
[[ "${BASH_SOURCE[0]}" == "$0" ]] || return 0

read_local_checks() {
    local sha='^[0-9a-f]{40}$'
    local state
    [[ "${HEAD_SHA:-}" =~ $sha && -n "${GH_REPO:-}" ]] || return 0
    state="$(
        gh api "repos/${GH_REPO}/commits/${HEAD_SHA}/status" \
            --jq '[.statuses[] | select(.context == "local-checks") | .state] | first // ""' \
            2>/dev/null || true
    )"
    case "$state" in
        success|failure|pending|error) printf '%s' "$state" ;;
    esac
}

for name in EVENT DRAFT DOCUMENTS LINUX FILES LINT TESTS; do
    # What is missing is empty, and empty is not a success.
    printf -v "$name" '%s' "${!name:-}"
    printf '%s: %s\n' "$name" "${!name}"
done

# Ignore any pre-set LOCAL_CHECKS env var when running as the gate job.
LOCAL_CHECKS=""
needs_local_checks=0
if [[ "$EVENT" == "pull_request" && "$DRAFT" != "true" && "$DOCUMENTS" != "yes" ]]; then
    needs_local_checks=1
    LOCAL_CHECKS="$(read_local_checks)"
    printf 'LOCAL_CHECKS: %s\n' "${LOCAL_CHECKS:-missing}"
fi

if gate_passes; then
    echo "The gate passes."
else
    if [[ "$needs_local_checks" == 1 && "$LOCAL_CHECKS" != "success" ]]; then
        echo "Missing or failing local-checks status. Run ./scripts/check-local.sh on the pull request commit."
    fi
    echo "The gate does not pass."
    exit 1
fi
