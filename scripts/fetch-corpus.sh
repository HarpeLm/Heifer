#!/usr/bin/env bash
# Fills tests/corpus/files/ with the pictures that `cargo test --test corpus` reads:
#   - synthetic.tar.xz: files made for the odd cases of the container, from generated pictures;
#   - public.tsv: test files of other projects, each at a fixed commit. They are not committed:
#     check the licence of each project before redistributing.
set -euo pipefail
cd "$(dirname "$0")/../tests/corpus"
mkdir -p files
tar -xJf synthetic.tar.xz -C files

missing() {
  while IFS=$'\t' read -r _ name path; do
    [ -f "files/$name" ] || printf 'url = "https://raw.githubusercontent.com/%s"\noutput = "files/%s"\n' "$path" "$name"
  done < public.tsv
}
for _ in 1 2 3; do
  missing > files/.curl
  [ -s files/.curl ] || break
  curl -fsSL --parallel --parallel-max 8 --retry 5 --config files/.curl || true
done
rm files/.curl

# The first column is the hash that git gives to the content. It reads paths from the root.
cut -f2 public.tsv | sed 's#^#tests/corpus/files/#' | git hash-object --no-filters --stdin-paths | paste - <(cut -f1 public.tsv) |
  awk '$1 != $2 { bad++ } END { if (bad) { print bad " damaged files"; exit 1 } }'
echo "$(find files -type f | wc -l) files"
