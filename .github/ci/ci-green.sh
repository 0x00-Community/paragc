#!/usr/bin/env bash
# Shared CI: ci-green.sh, before a release builds or publishes anything. Passes when the CI workflow (CI_WORKFLOW,
# ci.yml) has a successful run on the commit SHA from a push or a manual dispatch, on any branch: a fast-forward tests
# the same tree. A pull request's run tests a merge commit, not SHA, and does not count.
# GitHub's macOS runners can take hours to come, and a release does not wait for one: with every other job of a run passed
# on SHA, a macOS job that got no runner, still queued or cancelled so, lets the release go on, untested on macOS, which
# it says. A macOS job that got one is waited for and has to pass.
# While another job is queued or in progress it waits, up to CI_WAIT_MINUTES (150; CI's longest job may take 120). A run that
# failed, was cancelled (a runner that never came counts: the code was not tested) or timed out, or no run at all (a
# commit that touches only paths CI ignores gets none), fails the release, with the commands that fix it: run CI again
# or once on the tag, then the release ($RERUN, given by the caller). There is no other way around a green CI.
# Needs GH_TOKEN with actions: read (the job's GITHUB_TOKEN), GITHUB_REPOSITORY, curl and jq.
set -euo pipefail

fail() { echo "::error::$*" && exit 1; }
: "${GH_TOKEN:?}" "${GITHUB_REPOSITORY:?}" "${SHA:?}"
[[ $SHA =~ ^[0-9a-f]{40}$ ]] || fail "SHA must be a full commit id, not $SHA"
workflow=${CI_WORKFLOW:-ci.yml} wait=${CI_WAIT_MINUTES:-150} macos='macOS arm64'
deadline=$((SECONDS + wait * 60))

api() {
  curl -fsS --retry 3 -H "Authorization: Bearer $GH_TOKEN" -H 'Accept: application/vnd.github+json' \
    "${GITHUB_API_URL:-https://api.github.com}/repos/$GITHUB_REPOSITORY/actions/$1"
}

# what run $1, its latest attempt, says: `tried` when its macOS job got a runner and has not passed (yet), or else `untested`
# when that job got none and every other one passed. Only a job that got a runner has steps
macos_of() {
  api "runs/$1/jobs?per_page=100" | jq -r --arg m "$macos" '
    (.jobs | map(select(.name == $m))) as $mac | (.jobs - $mac) as $rest
    | if any($mac[]; (.steps | length > 0) and .conclusion != "success") then "tried"
      elif ($mac | length > 0 and all(.[]; (.steps | length == 0) and (.conclusion | IN(null, "cancelled"))))
        and ($rest | length > 0 and all(.[]; .conclusion == "success")) then "untested"
      else "" end'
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
  says=$(for id in $(jq '.[].id' <<<"$runs"); do macos_of "$id" || exit; done)
  if [[ $says == *untested* && $says != *tried* ]]; then
    echo "::warning::macOS was not tested: no runner came for it. Every other job of CI passed on $SHA"
    exit 0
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
