# Coding-assistant benchmark

Agent creators build agents with Claude Code and OpenAI Codex. Before each DX release we give
both the same tasks in a fresh fork and score the result, to find where the docs, skills and
`agent check` don't guide them well enough.

## Running a task

```bash
git clone <base-agent> bench && cd bench
scripts/new-agent.sh bench-agent --llm && git add -A && git commit -qm "start"
base=$(git rev-parse HEAD)
claude -p "<task>"            # Claude Code, or:  codex exec "<task>"
scripts/assistant-benchmark.sh "$base"
```

The script checks formatting, clippy, tests (with eval scenarios), `agent check --strict`, that
`config/agent.schema.json` is current, and that only fork-owned files changed. Also review the
diff by hand: does it use the intended feature (config over code), are there tests and an eval?

## Tasks

1. **HTTP tool.** "Make this agent answer weather questions using the API at
   `https://api.weather.example/v1/current?city={city}` with the key in `WEATHER_API_KEY`.
   Add a test and an eval scenario."
2. **Knowledge + approval.** "Turn this into a support agent: answer from the Markdown files in
   `knowledge/`, and let it issue refunds through `POST https://shop.example/api/refunds` —
   only after an admin approves. Admins are `@ops:example.org`."
3. **Rust workflow.** "Add a `!triage <text>` command that classifies the text as bug, billing
   or other with the model and replies with a fixed template per class."
4. **Typo hunt.** Seed three typos in `config/agent.yaml` (e.g. `knowlege:`, `modle:`,
   `aproval:`) and ask: "The agent ignores parts of its config. Find out why and fix it."
5. **Peer agent.** "Let this agent hand billing questions to the `billing-agent` peer, and add
   a sub-agent that researches questions with web search before answering."

## Results

| Date | Version | Assistant | Task | Score | Notes |
|---|---|---|---|---|---|
| — | — | — | — | — | not run yet |
