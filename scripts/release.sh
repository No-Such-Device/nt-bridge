#!/usr/bin/env bash
# Publish the exact commit already on origin/main. The tag starts release.yml.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

fail() { echo "$*" >&2; exit 1; }
tag=${1:-}
[[ $# == 1 && $tag =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] ||
    fail "Usage: scripts/release.sh vMAJOR.MINOR.PATCH"
git diff --quiet HEAD -- || fail "Commit tracked changes before releasing."
head=$(git rev-parse HEAD)
remote=$(git ls-remote --exit-code origin refs/heads/main | cut -f1)
[[ $head == "$remote" ]] || fail "HEAD must match the published origin/main."
[[ -z $(git tag --list "$tag") ]] || fail "Local tag $tag already exists."
existing=$(git ls-remote origin "refs/tags/$tag")
[[ -z $existing ]] || fail "Remote tag $tag already exists."

version=$(cargo run --locked --quiet -- version)
[[ $version == "nt-bridge ${tag#v}" ]] || fail "Tag $tag does not match $version."
cargo test --locked
git tag -a "$tag" "$head" -m "NT Bridge $tag"
git push origin "refs/tags/$tag"
