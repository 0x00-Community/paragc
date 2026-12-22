#!/usr/bin/env bash
# Tests ci-green.sh against a made-up GitHub: `curl` answers from files, `sleep` ends the wait. Needs jq.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
cd "$here"
dir=$(mktemp -d "${TMPDIR:-/tmp}/ci-green.XXXXXXXX")
trap 'rm -rf "$dir"' EXIT
mkdir "$dir/bin"
SHA=0123456789abcdef0123456789abcdef01234567
export SHA dir

cat > "$dir/bin/curl" <<'STUB'
#!/usr/bin/env bash
url=${!#}
case $url in
  */workflows/ci.yml/runs\?head_sha="$SHA"*) cat "$dir/runs" ;;
  */runs/*/jobs*) id=${url#*/runs/} && cat "$dir/jobs-${id%%/*}" ;;
  *) echo "unexpected $url" >&2 && exit 22 ;;
esac
STUB
printf '#!/usr/bin/env bash\necho WAITED\nexit 9\n' > "$dir/bin/sleep"
chmod +x "$dir/bin/"*

# the runs on the commit: event, status, conclusion of run 1, then how its Formatting, Linux and macOS jobs stand
commit() {
  echo "{\"workflow_runs\": [{\"id\": 1, \"event\": \"$1\", \"head_branch\": \"main\", \"status\": \"$2\", \"conclusion\": $3, \"html_url\": \"run-1\"}]}" > "$dir/runs"
  jobs 1 "$4" "$5" "$6"
}
# a job is `queued`, `running`, or has ended as its conclusion says; `unassigned` is cancelled before a runner came, `broken` failed
# without a step
jobs() {
  jq -n --arg f "$2" --arg l "$3" --arg m "$4" '
    def job($name; $is): {name: $name} + (if $is == "queued" then {status: "queued", conclusion: null, steps: []}
      elif $is == "unassigned" then {status: "completed", conclusion: "cancelled", steps: []}
      elif $is == "broken" then {status: "completed", conclusion: "failure", steps: []}
      elif $is == "running" then {status: "in_progress", conclusion: null, steps: [{name: "Set up job", conclusion: "success"}]}
      else {status: "completed", conclusion: $is, steps: [{name: "Set up job", conclusion: $is}]} end);
    {jobs: [job("Formatting"; $f), job("Linux x86_64"; $l), job("macOS arm64"; $m)]}' > "$dir/jobs-$1"
}
bad=0
# what, the expected end: passes, untested (passes and says that macOS was not tested), waits,
# fails as it should, or breaks
expect() {
  local out got=fails
  if out=$(PATH="$dir/bin:$PATH" GH_TOKEN=x GITHUB_REPOSITORY=o/r bash ./ci-green.sh 2>&1); then
    got=passes && [[ $out != *'macOS was not tested'* ]] || got=untested
  elif [[ $out == *WAITED ]]; then
    got=waits
  fi
  if [[ $got == fails && $out != *'::error::CI has not passed'* ]]; then got=breaks; fi
  if [[ $got == "$2" ]]; then echo "ok: $1"; else echo "FAILED: $1: expected $2, got $got: $out" && bad=1; fi
  rm -f "$dir"/runs "$dir"/jobs-*
}

commit push completed '"success"' success success success
expect 'all of CI passed' passes
commit push queued null success success queued
expect 'no runner has come for macOS' untested
commit workflow_dispatch completed '"cancelled"' success success unassigned
expect 'macOS was cancelled before a runner came' untested

commit push in_progress null success success running
expect 'macOS is running' waits
commit push queued null success running queued
expect 'Linux is running, no runner has come for macOS' waits
commit push completed '"cancelled"' success success cancelled
expect 'macOS was cancelled while it ran' fails
commit push completed '"failure"' success success failure
expect 'macOS failed' fails
commit push completed '"failure"' success success timed_out
expect 'macOS timed out' fails
commit push completed '"failure"' success success broken
expect 'macOS failed before its first step' fails
commit push completed '"cancelled"' success success unassigned
jq '.workflow_runs += [.workflow_runs[0] | .id = 2 | .event = "workflow_dispatch" | .conclusion = "failure"]' "$dir/runs" > "$dir/runs-both"
mv "$dir/runs-both" "$dir/runs" && jobs 2 success success failure
expect 'no runner came for macOS in one run, and it failed in another' fails
commit push completed '"cancelled"' success success unassigned
jq '.workflow_runs = [(.workflow_runs[0] | .id = 2), .workflow_runs[0]]' "$dir/runs" > "$dir/runs-both" && mv "$dir/runs-both" "$dir/runs"
expect 'the jobs of one of two runs cannot be read' breaks
commit push completed '"failure"' success failure unassigned
expect 'Linux failed' fails
commit push completed '"failure"' failure success unassigned
expect 'formatting failed' fails
commit push completed '"cancelled"' success unassigned unassigned
expect 'no runner came for Linux either' fails
commit pull_request completed '"cancelled"' success success unassigned
expect 'only a pull request ran on the commit' fails
echo '{"workflow_runs": []}' > "$dir/runs"
expect 'nothing ran on the commit' fails
exit "$bad"
