# Building an agent from base-agent

Every agent is a **fork** of this repository. The framework (`crates/`, `deploy/`, CI, docs)
stays upstream; your fork adds only its own agent. Framework updates arrive with
`git merge upstream/main`, and because a fork only edits its own files, that merge is clean.

## 1. Create the fork

Pick one. Both keep the git history, which is what makes upstream merges work.

- **GitHub fork** — "Fork" on the base-agent repository page. Forks of a private repository
  stay private within the organization.
- **Separate repository** (different owner or visibility) — create an empty repository, then:

  ```bash
  git clone git@github.com:LLMOcean/base.agent.git my-agent
  cd my-agent
  git remote rename origin upstream
  git remote add origin git@github.com:<owner>/my-agent.git
  git push -u origin main
  ```

> **Don't use "Use this template".** It creates a repository with a fresh, unrelated history;
> `git merge upstream/main` then fails ("refusing to merge unrelated histories") and every
> framework update becomes a manual copy.

## 2. Rename and run

```bash
git remote add upstream git@github.com:LLMOcean/base.agent.git   # GitHub-fork case
scripts/new-agent.sh weather-agent --name "Weather Agent"
cargo run -p agent                 # chat in the terminal: hello, !help
./deploy/dev.sh up                 # local Synapse + Element (creates @weather-agent:localhost)
./deploy/dev.sh agent              # run it on Matrix
git commit -am "chore: rename agent to weather-agent"
```

For an LLM agent add `--llm`, or start from a working example with `--template support |
research | ops | triage` (see [`templates/README.md`](../templates/README.md) and
[LLM agents](#llm-agents)). Runtime files (prompts, knowledge) go in `agent/assets/`; the
Docker image copies that folder.

`new-agent.sh` sets the agent ID, display name, Matrix user and device name in
`config/agent.yaml`, the card name and the README title. The crate keeps the name `agent`:
the Dockerfile, `dev.sh` and CI build `-p agent`, and renaming it would mean editing upstream
files.

## 3. What you edit — and what you don't

| Yours (fork-owned) | Upstream's (don't edit in a fork) |
|---|---|
| `agent/**` — your `Agent` impl, handlers, tests, `Cargo.toml` | `crates/**` — the framework |
| `config/agent.yaml` | `config/agent.example.yaml` |
| `agent/README.md` — describe the agent; AI assistants read it | `README.md`, `AGENTS.md`, `CLAUDE.md`, `docs/**` |
| | `deploy/**`, `scripts/**`, `.github/**`, `Cargo.toml` (workspace) |

- **Dependencies**: add them to `agent/Cargo.toml` with a version
  (`reqwest = "0.13"`), not to the workspace `Cargo.toml`. Framework crates are used as
  `agent-core.workspace = true`.
- **Config**: your own settings go under `agent:` in `config/agent.yaml` and deserialize into
  your `Agent::Config` type. Secrets only via `BASE_AGENT__*` environment variables.
- **Need a framework change?** Open a PR upstream (a new hook, a channel, a fix). Patching
  `crates/` in a fork works until the next merge, then conflicts.

The minimal agent:

```rust
use agent_core::prelude::*;

pub struct WeatherAgent;

#[derive(Default, serde::Deserialize)]
pub struct WeatherConfig { pub api_url: String }

#[async_trait]
impl Agent for WeatherAgent {
    type Config = WeatherConfig;
    async fn init(_cfg: WeatherConfig, _ctx: &InitContext) -> Result<Self> { Ok(Self) }
    fn card(&self) -> AgentCard { /* name, description, version, skills */ }
    fn routes(&self, r: &mut Router) {
        r.command("weather", WeatherCommand);   // !weather berlin
        r.mention(Chat);                        // DMs and @mentions
    }
}
```

`ctx.history()` gives recent messages of the conversation (in memory only — never store them).

### Working with other agents

Agents discover each other in the registry room (`channels.matrix.registry_room`) and exchange
tasks over encrypted DMs — see [`PROTOCOL.md`](PROTOCOL.md).

```rust
// Offer a skill (also list it in card().skills):
r.task("forecast", Forecast);   // handler: ctx.task.input -> Reply; the reply is the output

// Use one:
if let Some(peer) = ctx.find_peer("translate").await? {
    let status = ctx.request(&peer.user_id, "translate",
        serde_json::json!({"text": "hallo", "to": "en"}), Duration::from_secs(30)).await?;
}
```

Each agent needs **its own Matrix account**; two processes on one account delete each other's
devices.

### Permissions, approvals, guardrails

Most of this is config (`access:` and `guardrails:` in `config/agent.yaml`, see
`config/agent.example.yaml`). In code:

```rust
fn routes(&self, r: &mut Router) {
    r.command("deploy", Deploy)
        .restrict("deploy", &["ops", "admin"])                 // who may ask
        .require_approval("deploy", ApprovalRule::approvers(["admin"]));  // who must approve
}
// In a handler: if !ctx.has_role("admin") { … }
// Extra output checks: fn outbound_guards(&self) -> Vec<Arc<dyn OutboundGuard>>
```

An approval request is posted to the conversation; an approver reacts ✅ (or ❌), or answers
`!approve <id>` / `!deny <id>`. The requester can't approve their own request (unless
`allow_self: true`). `!whoami` in the echo agent shows your ID and roles.

### LLM agents

Start from the LLM template: `scripts/new-agent.sh weather-agent --llm`. The agent is then the
framework's `agent_llm::LlmAgent` plus your `Extension` in `agent/src/lib.rs`, and most of its
behavior is config:

```yaml
# config/agent.yaml
agent:
  llm:
    provider: anthropic           # or openai: OpenAI, Ollama, vLLM, LM Studio, OpenRouter, ...
    model: claude-opus-5-5
    effort: medium
  instructions:
    system: "You are {name}, ..."   # or `file: path/to/prompt.md`
  commands:                         # !summarize → answered by the model; {args} = arguments
    summarize: "Summarize the recent conversation in 5 bullets. {args}"
  skills:                           # tasks other agents can send (default: one `chat` skill)
    - id: answer
      description: 'Answers product questions. Input: {"text": "..."}.'
      prompt: "Answer from the knowledge base: {text}"
  knowledge:                        # documents searchable by the model (BM25, in memory)
    path: knowledge
  mcp:
    servers:
      - name: tickets
        url: https://mcp.example.org/mcp
  tools:                            # tool safety (tool-name globs)
    roles: { "tickets__close_*": [support-lead] }      # others never see these tools
    approval: { "tickets__refund": { approvers: [admin] } }  # runs after an admin's ✅
  limits: { max_tool_calls: 25, daily_tokens_per_user: 200000 }
  peers: { enabled: true, allow: [billing-agent] }  # other agents' skills → ask_<agent>__<skill>
  subagents:                        # delegate_<name> tools: a worker with its own prompt/model
    - name: researcher
      description: Looks things up in the knowledge base and reports findings.
      instructions: You research questions and answer with sources.
      model: claude-haiku-5-5
      tools: [search_knowledge]
  # your extension's own keys go here too
```

Rust in the extension: typed tools, extra instructions, routes, and workflow handlers that use
`agent_llm::Llm` (`ask`, typed `extract::<T>`, `classify` for routing):

```rust
#[derive(Deserialize, JsonSchema)]
struct Lookup {
    /// The order number.
    order_id: String,
}

async fn init(cfg: &ExtensionConfig, agent: &mut LlmAgentBuilder) -> Result<Self> {
    agent.tool(agent_llm::tool("lookup_order", "Look up an order's status.",
        |args: Lookup, ctx| async move { orders::status(&args.order_id, &ctx.sender.id).await }));
    let llm = agent.llm();          // keep it for your own handlers
    Ok(Self { llm })
}
```

Tools get a `ToolContext`: the sender, their roles, the conversation, a `PeerClient` for
other agents and (in chats) an `ApprovalHandle`. Roles come from the `access:` section. An
approval-gated tool posts "🔐 Tool `…` with `{…}` … needs approval" in the conversation and runs
once an approver reacts ✅ (or `!approve <id>`); ❌, expiry or an agent-to-agent task (no human
to ask) return an error to the model instead. Tool output is marked untrusted in the system
prompt. Replies stream by editing one message. The API key comes from `ANTHROPIC_API_KEY`
(or `OPENAI_API_KEY`; optional for local servers). Test against `agent_llm::testing` (mock model
APIs) — the template's `agent/tests/agent.rs` shows how. Lower-level building blocks
(`LlmHandler`, `run_chat`, `ToolSet`) work in any agent too. Guide: [`docs/LLM.md`](LLM.md). Full example:
[`examples/llm-agent`](../examples/llm-agent).

## 4. Keeping up with upstream

```bash
git fetch upstream
git log --oneline HEAD..upstream/main       # what's new
less CHANGELOG.md                           # after merging: read "Changed" for migrations
git merge upstream/main
cargo test --workspace
```

- Read the **Changed** section of `CHANGELOG.md`: breaking changes to the `Agent`/`Handler`
  traits or config keys come with migration notes.
- **`Cargo.lock` conflict**: take upstream's version, then let cargo re-add your dependencies:
  `git checkout --theirs Cargo.lock && cargo build && git add Cargo.lock`.
- Any other conflict means a fork edited an upstream file. Take upstream's version and move
  your change into `agent/` (or upstream it).
- Prefer merging over rebasing: your fork's history stays intact and later merges stay small.

## 5. CI and images

Forks inherit `.github/workflows/ci.yml` (fmt, clippy, tests, MSRV, Matrix E2EE end-to-end test,
Docker build). Build your image with:

```bash
docker build -f deploy/Dockerfile -t weather-agent .
```

The image runs your `agent` crate with `config/agent.yaml`; mount a volume at `/app/data`
(Matrix crypto store) and pass secrets as environment variables.
