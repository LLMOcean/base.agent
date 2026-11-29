#!/usr/bin/env bash
# Turn a fresh fork of base-agent into your own agent. Run once, from the repo root.
#
#   scripts/new-agent.sh <agent-id> [--name "Display Name"] [--matrix-user @id:server]
#                        [--template <name> | --llm] [--force]
#
#   <agent-id>     lowercase letters, digits and dashes, e.g. weather-agent
#   --name         display name (default: <agent-id> in title case)
#   --matrix-user  the agent's Matrix user (default: @<agent-id>:localhost, the dev stack)
#   --template     start from templates/<name> instead of the echo agent: llm (empty LLM agent),
#                  support, research, ops, triage (see templates/README.md)
#   --llm          same as --template llm
#   --force        run even if the agent was already renamed
#
# Only fork-owned files are changed (see AGENTS.md "Repository zones"):
#   config/agent.yaml, agent/Cargo.toml, agent/README.md, agent/src/**, agent/tests/**
# The crate stays named `agent`: upstream tooling (Dockerfile, dev.sh, CI) builds `-p agent`.
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }

[[ -f agent/Cargo.toml && -f config/agent.yaml && -d crates/agent-core ]] ||
  die "run from the repository root"

id="" name="" matrix_user="" force=no template=""
while (($#)); do
  case "$1" in
    --name) name="${2:?--name needs a value}"; shift 2 ;;
    --matrix-user) matrix_user="${2:?--matrix-user needs a value}"; shift 2 ;;
    --force) force=yes; shift ;;
    --llm) template=llm; shift ;;
    --template) template="${2:?--template needs a name}"; shift 2 ;;
    -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
    -*) die "unknown option $1" ;;
    *) [[ -z $id ]] || die "unexpected argument $1"; id="$1"; shift ;;
  esac
done

[[ -n $id ]] || { sed -n '2,18p' "$0"; exit 1; }
[[ $id =~ ^[a-z][a-z0-9-]{1,62}[a-z0-9]$ ]] ||
  die "agent id must be lowercase letters, digits and dashes (e.g. weather-agent)"
if [[ -z $name ]]; then
  # weather-agent -> Weather Agent (portable: no GNU-only sed \u)
  name=""
  IFS=- read -ra words <<<"$id"
  for w in "${words[@]}"; do
    name+="${name:+ }$(tr '[:lower:]' '[:upper:]' <<<"${w:0:1}")${w:1}"
  done
fi
[[ $name != *'"'* && $name != *\\* ]] || die "--name must not contain quotes or backslashes"
matrix_user="${matrix_user:-@$id:localhost}"
[[ $matrix_user =~ ^@[a-z0-9._=/+-]+:[A-Za-z0-9.:-]+$ ]] ||
  die "--matrix-user must look like @localpart:server"

current_id=$(sed -n 's/^  id: *//p' config/agent.yaml | head -1)
if [[ $current_id != echo-agent && $force != yes ]]; then
  die "already renamed (identity.id is '$current_id'); use --force to run again"
fi

# sed -i that works with GNU and BSD sed.
sedi() { local f="$1"; shift; sed "$@" "$f" >"$f.tmp" && mv "$f.tmp" "$f"; }
# Escape a value for the right-hand side of a sed s|||.
esc() {
  local s=${1//\\/\\\\}
  s=${s//&/\\&}
  printf '%s' "${s//|/\\|}"
}

# Start agent/ from templates/<name> (agent crate + the `agent:` section of the config).
apply_template() {
  local t="templates/$1"
  [[ -d $t/agent && -f $t/config.yaml ]] ||
    die "unknown template '$1' (available: $(for d in templates/*/; do basename "$d"; done | tr '\n' ' '))"
  rm -rf agent
  cp -r "$t/agent" agent
  mkdir -p agent/assets # runtime files (prompts, knowledge); the Docker image copies it
  # Replace the `agent:` section (the last one in the file) and add the template's sections.
  awk '/^agent:/ { exit } { print }' config/agent.yaml >config/agent.yaml.tmp
  cat "$t/config.yaml" >>config/agent.yaml.tmp
  mv config/agent.yaml.tmp config/agent.yaml
}

# config/agent.yaml: identity and Matrix user/device name.
sedi config/agent.yaml \
  -e "s|^  id: .*|  id: $(esc "$id")|" \
  -e "s|^  name: .*|  name: \"$(esc "$name")\"|" \
  -e "s|^    user: .*|    user: \"$(esc "$matrix_user")\"|"
if grep -q '^    device_name:' config/agent.yaml; then
  sedi config/agent.yaml -e "s|^    device_name: .*|    device_name: $(esc "$id")|"
else
  awk -v line="    device_name: $id" '{ print } /^    user: / { print line }' \
    config/agent.yaml >config/agent.yaml.tmp && mv config/agent.yaml.tmp config/agent.yaml
fi

if [[ -n $template ]]; then
  [[ -d agent/src/handlers || $force == yes ]] ||
    die "agent/ is no longer the echo template; use --force to replace it"
  apply_template "$template"
fi

# Crate description, agent card and README title (the crate name stays `agent`).
sedi agent/Cargo.toml -e "s|^description = .*|description = \"$(esc "$name")\"|"
for f in agent/src/lib.rs agent/tests/*.rs; do
  [[ -f $f ]] && sedi "$f" -e "s|Echo Agent|$(esc "$name")|g"
done
sedi agent/README.md -e "1s|^# .*|# $(esc "$name")|"

# The config schema (editor autocomplete, `agent check`) depends on the agent: regenerate it.
if command -v cargo >/dev/null; then
  cargo run -q -p agent -- schema >/dev/null || echo "warning: could not refresh config/agent.schema.json" >&2
fi

cat <<EOF
Renamed the agent:
  identity.id    $id
  identity.name  $name
  matrix user    $matrix_user  (device name: $id)

Next steps:
  1. git remote add upstream <base-agent repository URL>   # if not done yet
  2. Edit agent/src/ (your handlers or tools), agent/README.md and config/agent.yaml
  3. cargo run -p agent -- check             # config, secrets, files (doctor: also connects)
     cargo run -p agent -- schema            # refresh config/agent.schema.json (autocomplete)
     cargo run -p agent -- chat              # chat with it in the terminal
  4. ./deploy/dev.sh up && ./deploy/dev.sh agent   # try it on the local Matrix stack
  5. git commit -am "chore: rename agent to $id"
See docs/FORKING.md for keeping your fork up to date.
EOF
