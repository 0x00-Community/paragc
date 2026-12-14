#!/usr/bin/env bash
# The lib-class release: check a version tag, then check or publish the workspace's crates on crates.io.
#   crates.sh check    the guards, then package and verify-build every crate to publish (cargo publish --dry-run)
#   crates.sh publish  the guards, then publish the crates crates.io lacks (CARGO_REGISTRY_TOKEN) and compare what
#                      crates.io serves with what was packaged
# Values, from the environment (release.yml sets them at its top):
#   TAG      the tag, vX.Y.Z, or vX.Y.Z-ces.N on a ces line (github.ref_name); never a pre-release
#   BRANCH   the line's branch; the tagged commit must be on it
#   STAGE    optional: a command given an empty directory, which it fills with the sources to publish (for crates
#            whose published form differs from the checkout); empty publishes the checkout as is
#   STAGED   with STAGE: the workspace inside that directory to publish from
#   INDEPENDENT_MEMBERS  optional: space-separated workspace members with a version line of their own; they need not
#            be at the tag's version, are published at theirs (or skipped if crates.io has it) in dependency order
#   UNPATCHED_CHECK  optional, 1: `check` also runs cargo check with the workspace's [patch.crates-io] removed, which
#            is what a dependent builds unless it repeats the patch (crates.io ignores [patch])
# Guards: an annotated tag on a tag ref, naming the checked-out commit (and GITHUB_SHA), on origin/$BRANCH; Cargo.lock
# agrees with the manifests; every crate to publish is at the tag's version (but INDEPENDENT_MEMBERS) and no crate
# version is a pre-release (X.Y.Z, or X.Y.Z-ces.N on a ces line); no published
# crate depends on a git source, on a path without a version, or on an exact version crates.io has yanked. Versions crates.io already has are skipped, so a failed run is repeated with
# `gh workflow run <release workflow> --ref <tag>`.
set -euo pipefail
fail() { echo "::error::release: $*" >&2; exit 1; }

mode=${1:-}
[[ $mode == check || $mode == publish ]] || fail 'usage: crates.sh check|publish'
: "${TAG:?}" "${BRANCH:?}"
[[ ${GITHUB_REF:-refs/tags/$TAG} == "refs/tags/$TAG" ]] || fail "run on the tag $TAG, not ${GITHUB_REF}"
[[ $TAG =~ ^v([0-9]+\.[0-9]+\.[0-9]+(-ces\.[0-9]+)?)$ ]] || fail "invalid tag $TAG (vX.Y.Z, or vX.Y.Z-ces.N; no pre-releases)"
version=${BASH_REMATCH[1]}

git fetch -q --force origin "+refs/heads/$BRANCH:refs/remotes/origin/$BRANCH" "+refs/tags/$TAG:refs/tags/$TAG"
[[ $(git cat-file -t "refs/tags/$TAG") == tag ]] || fail "$TAG must be an annotated tag"
tagged=$(git rev-parse "refs/tags/$TAG^{commit}")
[[ $tagged == "$(git rev-parse HEAD)" && $tagged == "${GITHUB_SHA:-$tagged}" ]] || fail "$TAG ($tagged) is not the checked-out commit"
git merge-base --is-ancestor "$tagged" "refs/remotes/origin/$BRANCH" || fail "$TAG ($tagged) is not on $BRANCH"
cargo metadata --locked --format-version 1 >/dev/null || fail 'Cargo.lock does not agree with the manifests'

workspace=$PWD
if [[ -n ${STAGE:-} ]]; then
  stage="${RUNNER_TEMP:-$(mktemp -d)}/release-stage"
  [[ ! -e $stage ]] || fail "$stage already exists"
  # shellcheck disable=SC2086 # STAGE is a command line
  $STAGE "$stage"
  workspace="$stage/${STAGED:?STAGE needs STAGED}"
fi
cd "$workspace"

metadata=$(mktemp)
cargo metadata --locked --format-version 1 >"$metadata"
# the workspace members cargo would publish: those without `publish = false` (or a registry list without crates.io)
crates=$(jq -c '.workspace_members as $m | [.packages[] | select(.id as $id | $m | index($id))
  | select(.publish == null or (.publish | index("crates-io")))]' "$metadata")
[[ $(jq length <<<"$crates") -gt 0 ]] || fail 'no crate to publish'
independent=$(jq -cn --arg s "${INDEPENDENT_MEMBERS:-}" '$s | split(" ") | map(select(. != ""))')
missing=$(jq -r --argjson i "$independent" '[.[].name] as $n | $i[] | . as $x | select(($n | index($x)) == null)' <<<"$crates")
[[ -z $missing ]] || fail "INDEPENDENT_MEMBERS names no publishable member: $missing"
others=$(jq -r --arg v "$version" --argjson i "$independent" \
  '.[] | select(.version != $v and ((.name as $n | $i | index($n)) == null)) | "\(.name) \(.version)"' <<<"$crates")
[[ -z $others ]] || fail "$TAG but these crates are not at $version: $others"
# releases only: a version with any other suffix (alpha, beta, rc, ...) is never published
pre=$(jq -r '.[] | select(.version | test("^[0-9]+\\.[0-9]+\\.[0-9]+(-ces\\.[0-9]+)?$") | not) | "\(.name) \(.version)"' <<<"$crates")
[[ -z $pre ]] || fail "pre-release versions are never published: $pre"
bad=$(jq -r '.[] | .name as $p | .dependencies[] | select(.kind != "dev")
  | select((.source // "" | startswith("git+")) or (.path != null and .req == "*")) | "\($p) -> \(.name)"' <<<"$crates")
[[ -z $bad ]] || fail "dependencies crates.io cannot resolve: $bad"

index() { # crate version: its checksum on crates.io, `yanked`, or nothing when crates.io lacks it
  local name=$1 at=$2 path
  name=$(tr '[:upper:]' '[:lower:]' <<<"$name")
  case ${#name} in
    1) path=1/$name ;;
    2) path=2/$name ;;
    3) path=3/${name:0:1}/$name ;;
    *) path=${name:0:2}/${name:2:2}/$name ;;
  esac
  curl -fsS --retry 3 --connect-timeout 10 "https://index.crates.io/$path" 2>/dev/null |
    jq -r --arg v "$at" 'select(.vers == $v) | if .yanked then "yanked" else .cksum end' || true
}

# an exact pin on a yanked version resolves only from an old Cargo.lock: a dependent resolving afresh fails
yanked=()
while read -r crate dependency at; do
  [[ $(index "$dependency" "$at") == yanked ]] && yanked+=("$crate -> $dependency $at")
done < <(jq -r '.[] | .name as $p | .dependencies[] | select(.kind != "dev" and .source != null and (.source | startswith("registry+")))
  | select(.req | test("^=\\s*[0-9]")) | "\($p) \(.name) \(.req | sub("^=\\s*"; ""))"' <<<"$crates" |
  awk '{ print $1, $2, $3 }' | sort -u)
[[ ${#yanked[@]} -eq 0 ]] || fail "exact dependencies crates.io has yanked: ${yanked[*]}"

exclude=() pending=() at=()
while read -r name own; do
  case $(index "$name" "$own") in
    yanked) fail "$name $own is yanked on crates.io and cannot be published again" ;;
    '') pending+=("$name") at+=("$own") ;;
    *) echo "$name $own is on crates.io"; exclude+=(--exclude "$name") ;;
  esac
done < <(jq -r '.[] | "\(.name) \(.version)"' <<<"$crates")
if [[ ${#pending[@]} -eq 0 ]]; then
  echo "every crate is on crates.io"
  exit 0
fi
for i in "${!pending[@]}"; do echo "to publish: ${pending[$i]} ${at[$i]}"; done

if [[ $mode == check ]]; then
  cargo publish --workspace --locked --dry-run ${exclude[@]+"${exclude[@]}"}
  if [[ ${UNPATCHED_CHECK:-} == 1 ]] && grep -q '^\[patch\.crates-io\]' Cargo.toml; then
    saved=$(mktemp -d)
    cp Cargo.toml Cargo.lock "$saved/"
    trap 'cp "$saved/Cargo.toml" "$saved/Cargo.lock" .' EXIT
    # drop the [patch.crates-io] table: its header and every line up to the next table or a blank line
    awk '/^\[patch\.crates-io\]$/ { skip = 1; next } skip && (/^\[/ || /^$/) { skip = 0 } !skip' "$saved/Cargo.toml" > Cargo.toml
    cargo check --workspace --all-targets
    echo "the crates also build without [patch.crates-io]"
  fi
  exit 0
fi

[[ -n ${CARGO_REGISTRY_TOKEN:-} ]] || fail 'no crates.io token'
cargo publish --workspace --locked ${exclude[@]+"${exclude[@]}"}

packages="$(jq -r .target_directory "$metadata")/package"
packaged() { # crate version: the .crate cargo packaged and uploaded; `cargo publish -p` leaves it in package/,
  # `cargo publish --workspace` (cargo 1.90 and later) in package/tmp-crate/
  local file
  for file in "$packages/$1-$2.crate" "$packages/tmp-crate/$1-$2.crate"; do
    [[ -s $file ]] && { echo "$file"; return; }
  done
  fail "no packaged $1-$2.crate under $packages"
}
for i in "${!pending[@]}"; do
  name=${pending[$i]} own=${at[$i]}
  for _ in {1..20}; do
    registered=$(index "$name" "$own")
    [[ -n $registered ]] && break
    sleep 15
  done
  [[ -n $registered && $registered != yanked ]] || fail "crates.io does not list $name $own"
  file=$(packaged "$name" "$own")
  [[ $(sha256sum "$file" | cut -d' ' -f1) == "$registered" ]] ||
    fail "crates.io has $name $own as $registered, not the crate packaged here"
  echo "verified crates.io $name $own ($registered)"
done
