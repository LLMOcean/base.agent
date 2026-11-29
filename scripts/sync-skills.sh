#!/usr/bin/env bash
# Coding-assistant skills live in .agents/skills (OpenAI Codex reads them there); Claude Code
# reads .claude/skills. This copies the first to the second. `--check`: fail if they differ (CI).
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ ${1:-} == --check ]]; then
  diff -r .agents/skills .claude/skills >/dev/null ||
    { echo "error: .claude/skills differs from .agents/skills; run scripts/sync-skills.sh" >&2; exit 1; }
  exit 0
fi
rm -rf .claude/skills
mkdir -p .claude
cp -r .agents/skills .claude/skills
echo "synced .agents/skills -> .claude/skills"
