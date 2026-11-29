#!/usr/bin/env bash
# Turn a fresh fork of base-agent into your own agent. Run once, from the repo root.
#
#   scripts/new-agent.sh <agent-id> [--name "Display Name"] [--matrix-user @id:server] [--llm]
#                        [--force]
#
#   <agent-id>     lowercase letters, digits and dashes, e.g. weather-agent
#   --name         display name (default: <agent-id> in title case)
#   --matrix-user  the agent's Matrix user (default: @<agent-id>:localhost, the dev stack)
#   --llm          start from the LLM agent template (agent_llm::LlmAgent: model, instructions,
#                  tools in config; Rust tools in agent/src/lib.rs) instead of the echo agent
#   --force        run even if the agent was already renamed
#
# Only fork-owned files are changed (see AGENTS.md "Repository zones"):
#   config/agent.yaml, agent/Cargo.toml, agent/README.md, agent/src/**, agent/tests/**
# The crate stays named `agent`: upstream tooling (Dockerfile, dev.sh, CI) builds `-p agent`.
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }

[[ -f agent/Cargo.toml && -f config/agent.yaml && -d crates/agent-core ]] ||
  die "run from the repository root"

id="" name="" matrix_user="" force=no llm=no
while (($#)); do
  case "$1" in
    --name) name="${2:?--name needs a value}"; shift 2 ;;
    --matrix-user) matrix_user="${2:?--matrix-user needs a value}"; shift 2 ;;
    --force) force=yes; shift ;;
    --llm) llm=yes; shift ;;
    -h|--help) sed -n '2,17p' "$0"; exit 0 ;;
    -*) die "unknown option $1" ;;
    *) [[ -z $id ]] || die "unexpected argument $1"; id="$1"; shift ;;
  esac
done

[[ -n $id ]] || { sed -n '2,17p' "$0"; exit 1; }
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

# The LLM agent template: agent/ becomes an `agent_llm::LlmAgent` with an (empty) extension,
# and the `agent:` section of config/agent.yaml its LLM settings.
write_llm_template() {
  rm -rf agent/src/handlers agent/tests
  mkdir -p agent/tests agent/evals
  cat >agent/Cargo.toml <<'TOML'
# FORK-OWNED: this crate is your agent. Rename it with scripts/new-agent.sh after forking.
[package]
name = "agent"
description = "LLM agent"
version.workspace = true
edition.workspace = true
rust-version.workspace = true
license.workspace = true
publish.workspace = true

[dependencies]
agent-core.workspace = true
agent-llm.workspace = true
agent-runtime.workspace = true
anyhow.workspace = true
schemars.workspace = true
serde.workspace = true
tokio.workspace = true

[dev-dependencies]
agent-llm = { workspace = true, features = ["testing", "eval"] }
channel-cli.workspace = true
serde_json.workspace = true
tokio-util.workspace = true

[lints]
workspace = true
TOML
  cat >agent/src/main.rs <<'RS'
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    agent_runtime::run::<agent::MyAgent>().await
}
RS
  cat >agent/src/lib.rs <<'RS'
//! An LLM agent. Most behavior is config: the `agent:` section of `config/agent.yaml` sets the
//! model, instructions, commands, skills, knowledge and MCP tools (see `agent_llm::LlmAgent`).
//! Rust goes in [`Extension`]: typed tools, extra routes, workflow handlers using `agent_llm::Llm`.

use agent_core::prelude::*;
use agent_llm::{LlmAgentBuilder, LlmExtension};
use schemars::JsonSchema;
use serde::Deserialize;

/// The agent: the framework's LLM agent plus this crate's extension.
pub type MyAgent = agent_llm::LlmAgent<Extension>;

/// Extension settings: extra keys in the `agent:` section, next to `llm:`, `instructions:`, ...
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ExtensionConfig {}

pub struct Extension;

#[derive(Deserialize, JsonSchema)]
struct WordCount {
    /// The text to count words in.
    text: String,
}

#[async_trait]
impl LlmExtension for Extension {
    type Config = ExtensionConfig;

    async fn init(_config: &ExtensionConfig, agent: &mut LlmAgentBuilder) -> Result<Self> {
        // An example tool; replace it with your own.
        agent.tool(agent_llm::tool(
            "word_count",
            "Count the words in a text.",
            |args: WordCount, _ctx| async move { args.text.split_whitespace().count().to_string() },
        ));
        Ok(Self)
    }
}
RS
  cat >agent/tests/agent.rs <<'RS'
#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The agent against a mock model API (never the real one in `cargo test`).

use std::sync::Arc;
use std::time::Duration;

use agent::MyAgent;
use agent_core::prelude::*;
use agent_llm::LlmAgentConfig;
use agent_llm::testing::{MockServer, anthropic};
use agent_runtime::Settings;
use channel_cli::MemoryChannel;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn answers_a_dm_using_the_word_count_tool() {
    let mock = MockServer::anthropic(vec![
        anthropic::response(
            vec![anthropic::tool_use(
                0,
                "t1",
                "word_count",
                &["{\"text\": \"one two three\"}"],
            )],
            "tool_use",
        ),
        anthropic::answer(&["That's 3 words."]),
    ])
    .await;
    let mut config = LlmAgentConfig::default();
    config.llm.api_key = Some("test-key".into());
    config.llm.base_url = Some(mock.base_url.clone());

    let (channel, mut h) = MemoryChannel::new("mem");
    let channels: Vec<Arc<dyn ChannelAdapter>> = vec![channel];
    let identity = AgentIdentity {
        id: "test".into(),
        name: "Test".into(),
        user_ids: vec![],
    };
    let stop = CancellationToken::new();
    let token = stop.clone();
    let task = tokio::spawn(async move {
        agent_runtime::run_with::<MyAgent>(identity, config, channels, Settings::default(), token)
            .await
            .unwrap();
    });

    let sender = Sender {
        id: "@alice:x".into(),
        display_name: None,
        is_bot: false,
    };
    let text = Content::text("How many words in 'one two three'?");
    h.inject(Envelope::new("1", "mem", "dm", sender, text).direct(true))
        .await;
    let reply = tokio::time::timeout(Duration::from_secs(10), h.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.content.text, "That's 3 words.");
    let result = &mock.requests()[1].body["messages"][2]["content"][0];
    assert_eq!(result["content"], "3");

    stop.cancel();
    task.await.unwrap();
}
RS
  cat >agent/evals/word-count.yaml <<'YAML'
# Eval scenario: `cargo test -p agent --test evals` (mock model), or with EVAL_LIVE=1 and an
# API key against the real model, graded by `judge`. See agent_llm::eval for all checks.
name: counts words with the tool
mock:
  - tool: word_count
    input: { text: "one two three" }
  - text: That's 3 words.
turns:
  - user: "How many words are in 'one two three'?"
    expect:
      tool_calls: [word_count]
      contains: ["3"]
      judge: Says the text has 3 words.
YAML
  cat >agent/tests/evals.rs <<'RS'
#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Eval scenarios in `agent/evals/`. Mock model by default; `EVAL_LIVE=1` uses the real one.

use agent_llm::eval::{EvalOptions, run_dir};

#[tokio::test(flavor = "multi_thread")]
async fn scenarios_pass() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/evals");
    let config = concat!(env!("CARGO_MANIFEST_DIR"), "/../config/agent.yaml");
    let report = run_dir::<agent::Extension>(dir, config, &EvalOptions::from_env(), |_| {})
        .await
        .unwrap();
    eprintln!("{report}");
    assert!(report.passed(), "{report}");
}
RS
  cat >agent/README.md <<'MD'
# LLM agent

An LLM agent built on `agent_llm::LlmAgent`.

- Settings: the `agent:` section of `config/agent.yaml` (model, instructions, commands, skills,
  knowledge, MCP servers). API key: `ANTHROPIC_API_KEY` in `.env`.
- Rust tools and handlers: `agent/src/lib.rs` (`Extension`).
- Tests: `cargo test -p agent` (mock model API). Evals: `agent/evals/*.yaml`, run by
  `cargo test -p agent --test evals`; `EVAL_LIVE=1` runs them against the real model.
MD
  # Replace the `agent:` section (the last one in the file) with LLM settings.
  awk '/^agent:/ { exit } { print }' config/agent.yaml >config/agent.yaml.tmp
  cat >>config/agent.yaml.tmp <<'YAML'
agent:
  llm:
    provider: anthropic            # or `openai` (OpenAI-compatible: OpenAI, Ollama, vLLM, ...)
    model: claude-opus-5-5
    effort: medium
  instructions:
    system: >-
      You are {name}, an assistant in a team chat. Answer helpfully and concisely. Use your
      tools when a question needs them; never invent tool results.
  # commands:                      # !summarize → answered by the model ({args} = arguments)
  #   summarize: "Summarize the recent conversation in 5 bullets. {args}"
  # knowledge:                     # documents the model can search
  #   path: knowledge
  # mcp:
  #   servers:
  #     - name: tickets
  #       url: https://mcp.example.org/mcp
YAML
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

if [[ $llm == yes ]]; then
  [[ -d agent/src/handlers || $force == yes ]] ||
    die "agent/ is no longer the echo template; use --force to replace it with the LLM template"
  write_llm_template
fi

# Crate description, agent card and README title (the crate name stays `agent`).
sedi agent/Cargo.toml -e "s|^description = .*|description = \"$(esc "$name")\"|"
for f in agent/src/lib.rs agent/tests/*.rs; do
  [[ -f $f ]] && sedi "$f" -e "s|Echo Agent|$(esc "$name")|g"
done
sedi agent/README.md -e "1s|^# .*|# $(esc "$name")|"

cat <<EOF
Renamed the agent:
  identity.id    $id
  identity.name  $name
  matrix user    $matrix_user  (device name: $id)

Next steps:
  1. git remote add upstream <base-agent repository URL>   # if not done yet
  2. Edit agent/src/ (your handlers or tools), agent/README.md and config/agent.yaml
  3. cargo run -p agent                      # chat with it in the terminal
  4. ./deploy/dev.sh up && ./deploy/dev.sh agent   # try it on the local Matrix stack
  5. git commit -am "chore: rename agent to $id"
See docs/FORKING.md for keeping your fork up to date.
EOF
