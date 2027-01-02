#!/bin/bash
# Whether a full run of a pull request has tested exactly the content of this
# push to main (#487, docs/ci.md). Prints "tested=<run id>", or "tested=" and
# then everything runs. The reason goes to the log. It never fails: a doubt, or
# no answer from GitHub, is "tested=".
# Reads EVENT, REPO, SHA, BEFORE, and asks GitHub with `gh api` (GH_TOKEN).
set -u -o pipefail

no() {
    echo "everything runs: $*" >&2
    echo "tested="
    exit 0
}

[[ "${EVENT:-}" == push ]] || no "this is no push"
[[ -n "${REPO:-}" ]] || no "no repository"
[[ "$(git rev-parse --verify -q HEAD)" == "${SHA:-}" ]] || no "the checkout is not the pushed commit"
[[ "${BEFORE:-}" =~ ^[0-9a-f]{40}$ ]] || no "no commit before the push"
git merge-base --is-ancestor "$BEFORE" HEAD 2>/dev/null || no "the commit before the push is not in the history"

# The key of the build cache is made of these: main has to save a new one.
changed="$(git diff --name-only --no-renames "$BEFORE" HEAD)" || no "git cannot compare"
[[ -n "$changed" ]] || no "no changed file"
cache="$(grep -E '^(Cargo\.(lock|toml)|rust-toolchain(\.toml)?|\.cargo/.*|\.github/workflows/ci\.yml)$' <<<"$changed" | head -n 1)"
[[ -z "$cache" ]] || no "$cache changes, so main saves a new build cache"

pulls="$(gh api "repos/$REPO/commits/$SHA/pulls")" || no "GitHub does not say which pull request this is"
head="$(jq -er --arg sha "$SHA" --arg repo "$REPO" '
    [.[] | select(.merged_at != null and .merge_commit_sha == $sha
        and .base.ref == "main" and .head.repo.full_name == $repo)]
    | if length == 1 then .[0].head.sha else empty end' <<<"$pulls")" ||
    no "no pull request of this repository was merged into main as this commit"

tree="$(git rev-parse --verify -q 'HEAD^{tree}')" || no "no tree"
records="$(gh api "repos/$REPO/actions/artifacts?name=tested-tree-$tree&per_page=100")" ||
    no "GitHub does not say which runs have seen this content"
runs="$(jq -r --arg head "$head" '.artifacts[]
    | select(.expired == false and .workflow_run.head_sha == $head)
    | .workflow_run.id' <<<"$records")" || no "the records cannot be read"
[[ -n "$runs" ]] || no "no run of the pull request has seen the content $tree"

for id in $runs; do
    [[ "$id" =~ ^[0-9]+$ ]] || continue
    run="$(gh api "repos/$REPO/actions/runs/$id")" || continue
    jq -e --arg head "$head" --arg repo "$REPO" '
        .path == ".github/workflows/ci.yml" and .event == "pull_request"
        and .head_sha == $head and .head_repository.full_name == $repo' \
        <<<"$run" >/dev/null || continue
    jobs="$(gh api "repos/$REPO/actions/runs/$id/jobs?per_page=100")" || continue
    # Clippy and every test part ran and passed, and it is no run of a draft.
    jq -e '. as $all
        | ["lint: clippy", "test: workspace (1 of 2)", "test: workspace (2 of 2)", "gate"]
        | all(. as $name | [$all.jobs[] | select(.name == $name) | .conclusion] == ["success"])' \
        <<<"$jobs" >/dev/null || continue
    echo "not tested again: run $id of the pull request tested this content ($tree)" >&2
    echo "tested=$id"
    exit 0
done
no "no run with this content passed clippy and every test"
