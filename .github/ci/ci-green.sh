#!/usr/bin/env bash
# Shared CI: ci-green.sh, before a release builds or publishes anything. Passes when the CI workflow (CI_WORKFLOW,
# ci.yml) has a successful run on the commit SHA from a push or a manual dispatch, on any branch: a fast-forward tests
# the same tree. A pull request's run tests a merge commit, not SHA, and does not count. While a run is queued or in
# progress it waits, up to CI_WAIT_MINUTES (150; CI's longest job may take 120). A run that failed, was cancelled
# (a runner that never came counts: the code was not tested) or timed out, or no run at all (a commit that touches only
# paths CI ignores gets none), fails the release, with the commands that fix it: run CI again or once on the tag, then
# the release ($RERUN, given by the caller). There is no way around it but a green CI.
# Needs GH_TOKEN with actions: read (the job's GITHUB_TOKEN), GITHUB_REPOSITORY, curl and jq.
set -euo pipefail

fail() { echo "::error::$*" && exit 1; }
: "${GH_TOKEN:?}" "${GITHUB_REPOSITORY:?}" "${SHA:?}"
[[ $SHA =~ ^[0-9a-f]{40}$ ]] || fail "SHA must be a full commit id, not $SHA"
workflow=${CI_WORKFLOW:-ci.yml} wait=${CI_WAIT_MINUTES:-150}
url="${GITHUB_API_URL:-https://api.github.com}/repos/$GITHUB_REPOSITORY/actions/workflows/$workflow/runs"
deadline=$((SECONDS + wait * 60))
while :; do
  runs=$(curl -fsS --retry 3 -H "Authorization: Bearer $GH_TOKEN" -H 'Accept: application/vnd.github+json' \
    "$url?head_sha=$SHA&per_page=100" |
    jq '[.workflow_runs[] | select(.event == "push" or .event == "workflow_dispatch")
         | {id, event, branch: .head_branch, status, conclusion, url: .html_url}]')
  passed=$(jq -r 'first(.[] | select(.conclusion == "success")) | "\(.url) (\(.event), \(.branch))"' <<<"$runs")
  if [[ -n $passed ]]; then
    echo "CI passed on $SHA: $passed"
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
