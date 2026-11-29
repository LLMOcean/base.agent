# Triage agent

`!triage <request>` classifies a request (bug / billing / other) with a cheap model, turns bugs
into a structured ticket and replies with a fixed template; other messages are answered as a
normal chat. The workflow is Rust in `agent/src/lib.rs` (`Llm::classify`, `Llm::extract`).

- Settings: `config/agent.yaml` (`agent:`; `triage_model` is the extension's own key).
- Tests: `cargo test -p agent` (mock model); evals in `agent/evals/`.
