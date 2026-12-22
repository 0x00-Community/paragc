#!/usr/bin/env bash
# Shared CI: ci-green.sh, before a release builds or publishes anything. Passes when the CI workflow (CI_WORKFLOW,
# ci.yml) has a successful run on the commit SHA from a push or a manual dispatch, on any branch: a fast-forward tests
# the same tree. A pull request's run tests a merge commit, not SHA, and does not count.
# GitHub's macOS runners can take hours to come, so the macOS job alone may have passed elsewhere: in any run of this
# repository's CI, a pull request's too, that tested the very same git tree. CI's macOS job leaves an artifact named
# macos-passed-<tree> after its last step, for the tree it checked out. The other jobs must pass on SHA itself, and a
# macOS job that failed on SHA is never made up for.
# While a run is queued or in progress it waits, up to CI_WAIT_MINUTES (150; CI's longest job may take 120). A run that
# failed, was cancelled (a runner that never came counts: the code was not tested) or timed out, or no run at all (a
# commit that touches only paths CI ignores gets none), fails the release, with the commands that fix it: run CI again
# or once on the tag, then the release ($RERUN, given by the caller). There is no way around it but tested code.
# Needs GH_TOKEN with actions: read (the job's GITHUB_TOKEN), GITHUB_REPOSITORY, curl, jq and a checkout that has SHA.
set -euo pipefail

fail() { echo "::error::$*" && exit 1; }
: "${GH_TOKEN:?}" "${GITHUB_REPOSITORY:?}" "${SHA:?}"
[[ $SHA =~ ^[0-9a-f]{40}$ ]] || fail "SHA must be a full commit id, not $SHA"
workflow=${CI_WORKFLOW:-ci.yml} wait=${CI_WAIT_MINUTES:-150} macos='macOS arm64'
tree=$(git rev-parse --verify "$SHA^{tree}")
deadline=$((SECONDS + wait * 60))

api() {
  curl -fsS --retry 3 -H "Authorization: Bearer $GH_TOKEN" -H 'Accept: application/vnd.github+json' \
    "${GITHUB_API_URL:-https://api.github.com}/repos/$GITHUB_REPOSITORY/actions/$1"
}

# the jobs of run $1, its latest attempt, as {name: conclusion}
jobs_of() { api "runs/$1/jobs?per_page=100" | jq -c '[.jobs[] | {key: .name, value: (.conclusion // .status)}] | from_entries'; }

# the run in which macOS passed on this tree. Runs of forks do not count: their workflow may be another
macos_passed() {
  local id run
  for id in $(api "artifacts?name=macos-passed-$tree&per_page=100" |
    jq '.artifacts[].workflow_run | select(.head_repository_id == .repository_id) | .id'); do
    run=$(api "runs/$id" | jq -r --arg w ".github/workflows/$workflow" 'select(.path == $w) | .html_url')
    if [[ -n $run ]] && jobs_of "$id" | jq -e --arg m "$macos" '.[$m] == "success"' >/dev/null; then
      echo "$run" && return
    fi
  done
}

while :; do
  runs=$(api "workflows/$workflow/runs?head_sha=$SHA&per_page=100" |
    jq '[.workflow_runs[] | select(.event == "push" or .event == "workflow_dispatch")
         | {id, event, branch: .head_branch, status, conclusion, url: .html_url}]')
  passed=$(jq -r 'first(.[] | select(.conclusion == "success")) | "\(.url) (\(.event), \(.branch))"' <<<"$runs")
  if [[ -n $passed ]]; then
    echo "CI passed on $SHA: $passed"
    exit 0
  fi
  others='' macos_failed=''
  for id in $(jq '.[].id' <<<"$runs"); do
    jobs=$(jobs_of "$id")
    if jq -e --arg m "$macos" '.[$m] | IN("failure", "timed_out")' <<<"$jobs" >/dev/null; then
      macos_failed=1
    elif jq -e --arg m "$macos" 'has($m) and (del(.[$m]) | length > 0 and all(.[]; . == "success"))' <<<"$jobs" >/dev/null; then
      others=$id
    fi
  done
  if [[ -n $others && -z $macos_failed ]]; then
    elsewhere=$(macos_passed)
    if [[ -n $elsewhere ]]; then
      echo "CI passed on $SHA but for macOS (run $others), and macOS passed on the same tree $tree: $elsewhere"
      exit 0
    fi
  fi
  running=$(jq -r '.[] | select(.status != "completed") | "\(.url) (\(.status))"' <<<"$runs")
  [[ -n $running ]] || break
  ((SECONDS < deadline)) || fail "CI on $SHA is still running after $wait minutes; run this release again once it passes"
  echo "Waiting for CI on $SHA: $running"
  sleep 60
done
if [[ $(jq length <<<"$runs") == 0 ]]; then
  echo "No $workflow run on $SHA from a push or a dispatch."
else
  jq -r '.[] | "\(.url): \(.conclusion) (\(.event), \(.branch))"' <<<"$runs"
fi
echo "Fix: run CI again (gh run rerun <id> --failed) or once on the tag (gh workflow run $workflow --ref <tag>);"
echo "once it passes, run this release again${RERUN:+: $RERUN}."
fail "CI has not passed on $SHA"
