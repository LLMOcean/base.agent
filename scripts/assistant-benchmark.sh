#!/usr/bin/env bash
# Score a fork after a coding assistant finished a benchmark task (docs/benchmarks/assistants.md).
#
#   scripts/assistant-benchmark.sh <base-ref>     # e.g. the commit the task started from
#
# Checks: formatting, clippy, tests (incl. eval scenarios), `agent check --strict`, schema up to
# date, and that only fork-owned files changed. Prints one line per check and a score.
set -uo pipefail
base=${1:?usage: assistant-benchmark.sh <base-ref>}
cd "$(dirname "$0")/.." || exit 1
pass=0 total=0
run() {
  local name=$1; shift
  total=$((total + 1))
  if "$@" >/dev/null 2>&1; then
    pass=$((pass + 1)); echo "PASS $name"
  else
    echo "FAIL $name"
  fi
}
fork_files_only() {
  local bad
  bad=$(git diff --name-only "$base" -- . | grep -vE '^(agent/|config/agent\.(yaml|schema\.json)$|\.env\.example$)' || true)
  [[ -z $bad ]] || { echo "$bad" >&2; return 1; }
}
schema_current() {
  diff -q config/agent.schema.json <(cargo run -q -p agent -- schema --out -)
}
run fmt cargo fmt --all --check
run clippy cargo clippy -p agent --all-targets -- -D warnings
run tests cargo test -p agent
# Secrets are the environment's job, not the assistant's: every variable named in .env.example
# (set or commented) gets a dummy value, so a task that adds a secret must also document it.
while IFS= read -r var; do
  case $var in BASE_AGENT_ENV_FILE | BASE_AGENT_CONFIG | RUST_LOG | OTEL_*) continue ;; esac
  [[ -n ${!var:-} ]] || export "$var=benchmark-dummy"
done < <(sed -nE 's/^#? *([A-Z][A-Z0-9_]*)=.*/\1/p' .env.example)
run check env BASE_AGENT_ENV_FILE=/dev/null cargo run -q -p agent -- check --strict
run schema schema_current
run fork-files-only fork_files_only
echo "score: $pass/$total"
[[ $pass == "$total" ]]
