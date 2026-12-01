#!/usr/bin/env bash
# PostToolUse (Edit|Write|MultiEdit): format the edited Rust file so `cargo fmt --check` passes in CI.
f=$(jq -r '.tool_input.file_path // empty')
[[ "$f" == *.rs && -f "$f" ]] && rustfmt --edition 2024 "$f" 2>/dev/null
exit 0
