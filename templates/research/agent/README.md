# Research agent

Searches the web (Claude's server-side `web_search`), reads pages with `web_fetch` and hands
long reading to a `researcher` sub-agent on a cheaper model. Answers cite their sources.

- Behavior: `config/agent.yaml` (`agent:`). Other search backends: `web.search.backend: brave |
  tavily | searxng` (set the key in `.env`).
- `web_fetch` only reaches public addresses; restrict it with `web.fetch.allow_domains`.
- Tests: `cargo test -p agent` (mock model); evals in `agent/evals/`.
