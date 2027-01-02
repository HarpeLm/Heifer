#!/usr/bin/env bash
# The crates that each feature of `heifer` brings in when it is enabled alone, one line per feature.
#
# CI compares them with scripts/feature-crates.txt, so that no feature starts to pull in the codec
# of another one unnoticed. After a change that is meant, write the new list and review its diff:
#   ./scripts/feature-crates.sh > scripts/feature-crates.txt
set -euo pipefail
cd "$(dirname "$0")/.."

features=$(cargo metadata --locked --no-deps --format-version 1 |
  jq -r '.packages[] | select(.name == "heifer") | .features | keys[]')
for feature in none $features; do
  enabled=$feature
  [ "$feature" = none ] && enabled=
  tree=$(cargo tree --locked -p heifer --no-default-features --features "$enabled" \
    -e normal,build --target all --prefix none --format '{p}')
  # shellcheck disable=SC2086
  echo "$feature:" $(awk '$1 != "heifer" { print $1 }' <<<"$tree" | LC_ALL=C sort -u)
done
