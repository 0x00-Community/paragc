#!/usr/bin/env bash
# Tests ci-green.sh against a made-up GitHub: `curl` answers from files, `sleep` ends the wait. Needs jq and a checkout.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
cd "$here"
dir=$(mktemp -d "${TMPDIR:-/tmp}/ci-green.XXXXXXXX")
trap 'rm -rf "$dir"' EXIT
mkdir "$dir/bin"
SHA=$(git rev-parse HEAD) TREE=$(git rev-parse 'HEAD^{tree}')
export SHA dir

cat > "$dir/bin/curl" <<'STUB'
#!/usr/bin/env bash
url=${!#}
case $url in
  */workflows/ci.yml/runs\?head_sha="$SHA"*) cat "$dir/runs" ;;
  */artifacts\?name=*) name=${url#*name=} && cat "$dir/${name%%&*}" 2>/dev/null || echo '{"artifacts": []}' ;;
  */runs/*/jobs*) id=${url#*/runs/} && cat "$dir/jobs-${id%%/*}" ;;
  */runs/*) cat "$dir/run-${url##*/}" ;;
  *) echo "unexpected $url" >&2 && exit 22 ;;
esac
STUB
printf '#!/usr/bin/env bash\necho WAITED\nexit 9\n' > "$dir/bin/sleep"
chmod +x "$dir/bin/"*

# this commit's run: event, status, conclusion, then the conclusions of its Formatting, Linux and macOS jobs
commit() {
  echo "{\"workflow_runs\": [{\"id\": 1, \"event\": \"$1\", \"head_branch\": \"main\", \"status\": \"$2\", \"conclusion\": $3, \"html_url\": \"run-1\"}]}" > "$dir/runs"
  jobs 1 "$4" "$5" "$6"
}
jobs() {
  jq -n --arg f "$2" --arg l "$3" --arg m "$4" \
    '{jobs: [{name: "Formatting", conclusion: $f}, {name: "Linux x86_64", conclusion: $l}, {name: "macOS arm64", conclusion: $m}]
      | map(if .conclusion == "queued" then {name, status: "queued", conclusion: null} else . end)}' > "$dir/jobs-$1"
}
# another run (2) that left the artifact for tree $1: the repository it comes from, its workflow, its macOS job
elsewhere() {
  echo "{\"artifacts\": [{\"workflow_run\": {\"id\": 2, \"repository_id\": 7, \"head_repository_id\": $2}}]}" > "$dir/macos-passed-$1"
  echo "{\"path\": \".github/workflows/$3\", \"html_url\": \"run-2\"}" > "$dir/run-2"
  jobs 2 success failure "$4"
}
bad=0
# what, the expected end: passes, waits or fails
expect() {
  local out got=fails
  if out=$(PATH="$dir/bin:$PATH" GH_TOKEN=x GITHUB_REPOSITORY=o/r bash ./ci-green.sh 2>&1); then got=passes; elif [[ $out == *WAITED ]]; then got=waits; fi
  # an end that is not one of the script's own is a mistake in it
  if [[ $got == fails && $out != *'::error::CI has not passed'* ]]; then got="breaks: $out"; fi
  if [[ $got == "$2" ]]; then echo "ok: $1"; else echo "FAILED: $1: expected $2, got $got" && bad=1; fi
  rm -f "$dir"/macos-passed-* "$dir"/run* "$dir"/jobs-*
}

commit push completed '"success"' success success success
expect 'all of CI passed on the commit' passes
commit push queued null success success queued && elsewhere "$TREE" 7 ci.yml success
expect 'macOS waits for a runner, and passed on the same tree' passes
commit workflow_dispatch completed '"cancelled"' success success cancelled && elsewhere "$TREE" 7 ci.yml success
expect 'macOS never got a runner, and passed on the same tree' passes

commit push queued null success success queued && elsewhere 0000000000000000000000000000000000000000 7 ci.yml success
expect 'macOS passed on another tree only, this one still runs' waits
commit push completed '"cancelled"' success success cancelled && elsewhere 0000000000000000000000000000000000000000 7 ci.yml success
expect 'macOS passed on another tree only' fails
commit push completed '"failure"' success success failure && elsewhere "$TREE" 7 ci.yml success
expect 'macOS failed on the commit, though it passed on the same tree' fails
commit push completed '"failure"' success success timed_out && elsewhere "$TREE" 7 ci.yml success
expect 'macOS timed out on the commit, though it passed on the same tree' fails
commit push completed '"cancelled"' success success cancelled && elsewhere "$TREE" 7 ci.yml success
jq '.workflow_runs += [.workflow_runs[0] | .id = 3 | .event = "workflow_dispatch" | .conclusion = "failure"]' "$dir/runs" > "$dir/runs-both"
mv "$dir/runs-both" "$dir/runs" && jobs 3 success success failure
expect 'macOS never got a runner in one run on the commit and failed in another' fails
commit push completed '"cancelled"' success success cancelled && elsewhere "$TREE" 7 ci.yml failure
expect 'macOS failed when it ran again on the same tree' fails
commit push completed '"failure"' success failure cancelled && elsewhere "$TREE" 7 ci.yml success
expect 'Linux failed on the commit' fails
commit push completed '"failure"' failure success cancelled && elsewhere "$TREE" 7 ci.yml success
expect 'formatting failed on the commit' fails
commit push completed '"cancelled"' success success cancelled && elsewhere "$TREE" 8 ci.yml success
expect 'the same tree passed in a fork' fails
commit push completed '"cancelled"' success success cancelled && elsewhere "$TREE" 7 other.yml success
expect 'the artifact comes from another workflow' fails
commit pull_request completed '"success"' success success success && elsewhere "$TREE" 7 ci.yml success
expect 'only a pull request ran on the commit' fails
echo '{"workflow_runs": []}' > "$dir/runs" && elsewhere "$TREE" 7 ci.yml success
expect 'nothing ran on the commit' fails
exit "$bad"
