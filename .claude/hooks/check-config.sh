#!/usr/bin/env bash
# Claude Code PostToolUse hook: after an edit of config/agent.yaml, run `agent check` and hand
# any problems back to Claude (exit 2 = feedback). Silent when the config is fine or another
# file was edited.
input=$(cat)
file=$(printf '%s' "$input" | sed -n 's/.*"file_path"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -1)
case "$file" in
  */config/agent.yaml) ;;
  *) exit 0 ;;
esac
cd "${CLAUDE_PROJECT_DIR:-.}" || exit 0
PATH="$HOME/.cargo/bin:$PATH"
command -v cargo >/dev/null || exit 0
# --strict: unknown keys (typos) count as problems here.
if ! out=$(cargo run -q -p agent -- check --json --strict 2>&1); then
  printf 'agent check found problems in config/agent.yaml:\n%s\n' "$out" >&2
  exit 2
fi
exit 0
