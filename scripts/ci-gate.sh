#!/bin/bash
# The last job of ci: does the gate pass? See docs/ci.md.
# It takes EVENT, DRAFT, DOCUMENTS (the answer of ci-files.sh) and TESTED (the
# run that ci-tested.sh found), and the results of the other jobs in LINUX, FILES, LINT and TESTS.
set -uo pipefail

gate_passes() {
    [[ "$LINUX" == "success" && "$FILES" == "success" ]] || return 1
    [[ "$LINT" == "success" && "$TESTS" == "success" ]] && return 0
    # The macOS jobs may be skipped for a draft, whose last job is not named
    # `gate`, for a pull request that changes only documents, and for a push to
    # main whose content a run of its pull request has tested.
    case "$EVENT" in
        pull_request) [[ "$DRAFT" == "true" || "$DOCUMENTS" == "yes" ]] || return 1 ;;
        push) [[ -n "${TESTED:-}" ]] || return 1 ;;
        *) return 1 ;;
    esac
    [[ "$LINT" == "success" || "$LINT" == "skipped" ]] || return 1
    [[ "$TESTS" == "success" || "$TESTS" == "skipped" ]]
}

# The test takes only the function.
[[ "${BASH_SOURCE[0]}" == "$0" ]] || return 0

for name in EVENT DRAFT DOCUMENTS TESTED LINUX FILES LINT TESTS; do
    # What is missing is empty, and empty is not a success.
    printf -v "$name" '%s' "${!name:-}"
    printf '%s: %s\n' "$name" "${!name}"
done
if gate_passes; then
    echo "The gate passes."
    if [[ -n "$TESTED" && "$LINT" == "skipped" ]]; then
        echo "It relies on run $TESTED, which tested this content:"
        echo "${GITHUB_SERVER_URL:-https://github.com}/${GITHUB_REPOSITORY:-}/actions/runs/$TESTED"
    fi
else
    echo "The gate does not pass."
    exit 1
fi
