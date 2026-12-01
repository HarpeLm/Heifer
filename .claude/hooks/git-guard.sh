#!/usr/bin/env bash
# PreToolUse (Bash): block git commands that break the repo's rules. Exit 2 = blocked, stderr goes to Claude.
cmd=$(jq -r '.tool_input.command // empty')
block() { echo "git-guard: $1" >&2; exit 2; }
end='([[:space:];&|)]|$)'

grep -Eq "git[[:space:]]+add[[:space:]]+(.*[[:space:]])?(-A|--all|\.)$end" <<<"$cmd" \
  && block "one commit per file: git add each file by name, not -A/--all/."
grep -Eq "git[[:space:]]+commit[[:space:]]+(.*[[:space:]])?(-a|-am|--all)$end" <<<"$cmd" \
  && block "one commit per file: stage the file explicitly, no commit -a."
grep -Eq "git[[:space:]]+push[[:space:]]+(.*[[:space:]])?(-f|--force)$end" <<<"$cmd" \
  && block "no force push (use --force-with-lease if really needed, after asking the user)."
grep -Eq "git[[:space:]]+add[[:space:]].*(\.DS_Store|repomix)" <<<"$cmd" \
  && block ".DS_Store and repomix-*.xml must never be committed."
if grep -Eq "git[[:space:]]+commit" <<<"$cmd"; then
  # Ignore the .claude/ and CLAUDE.md paths; anything else naming Claude in a commit is refused.
  sed 's#\.claude/##g; s#CLAUDE\.md##g' <<<"$cmd" | grep -Eiq "claude|co-authored-by" \
    && block "commit messages must not mention Claude or carry a Co-Authored-By trailer."
fi
exit 0
