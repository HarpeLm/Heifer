#!/usr/bin/env bash
# Before a release: every crate that changed since the last tag, or that uses a crate whose version
# changed (the requirements are exact), needs a new version. Otherwise the release would skip it, and
# heifer would be published with its old code. Does nothing while the version of heifer is one
# already released. Needs jq, and the tags of the repository.
set -euo pipefail
cd "$(dirname "$0")/.."

meta=$(cargo metadata --no-deps --format-version 1)
version() { jq -r --arg c "$1" '.packages[] | select(.name == $c).version' <<< "$meta"; }
if git rev-parse -q --verify "refs/tags/v$(version heifer)" > /dev/null; then
    echo "heifer $(version heifer) is released: nothing to check"
    exit 0
fi
last=$(git describe --tags --abbrev=0 --match 'v[0-9]*')
# Up to 1.9.0, crates took their version from the workspace.
old_version() {
    { git show "$last:crates/$1/Cargo.toml" 2>/dev/null; git show "$last:Cargo.toml"; } |
        sed -n 's/^version = "\([^"]*\)"/\1/p' | head -n 1
}
exists() { git cat-file -e "$last:crates/$1" 2>/dev/null; }
same() { exists "$1" && [ "$(version "$1")" = "$(old_version "$1")" ]; }

bad=0
for crate in $(jq -r '.packages[].name' <<< "$meta"); do
    same "$crate" || continue
    if ! git diff --quiet "$last" -- "crates/$crate/src" "crates/$crate/Cargo.toml"; then
        echo "$crate changed since $last and is still at $(version "$crate")" >&2
        bad=1
    fi
    for dep in $(jq -r --arg c "$crate" '.packages[] | select(.name == $c).dependencies[] | select(.path and .kind == null).name' <<< "$meta"); do
        if ! same "$dep"; then
            echo "$crate uses $dep, which has a new version, and is still at $(version "$crate")" >&2
            bad=1
        fi
    done
done
[ "$bad" = 0 ] && echo "The versions follow the changes since $last"
exit "$bad"
