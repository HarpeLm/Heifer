#!/usr/bin/env bash
# Stop: run clippy (CI flags) on the crates with uncommitted changes; on failure, make Claude fix it.
[[ $(jq -r '.stop_hook_active // false') == true ]] && exit 0 # already retried once: avoid a loop
cd "${CLAUDE_PROJECT_DIR:-.}" || exit 0
crates=$( { git diff --name-only HEAD; git ls-files --others --exclude-standard; } \
  | sed -n 's#^crates/\([^/]*\)/.*\.rs$#\1#p' | sort -u)
[[ -z "$crates" ]] && exit 0
args=(); for c in $crates; do args+=(-p "$c"); done
if ! out=$(cargo clippy --quiet "${args[@]}" --all-targets --all-features -- -D warnings 2>&1); then
  { echo "clippy fails on: $crates (CI uses -D warnings). Fix before finishing:"; head -60 <<<"$out"; } >&2
  exit 2
fi
exit 0
