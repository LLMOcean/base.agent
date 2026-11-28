# Changelog

Framework changes that affect forks. Breaking changes include migration notes.
Format: [Keep a Changelog](https://keepachangelog.com/), versions follow semver.

## [Unreleased]

### Added
- M1 pipeline: dedupe of redelivered messages, built-in filters (own messages, bots with
  allowlist, edits), per-conversation ordered workers running in parallel across
  conversations with a global concurrency limit and idle shutdown, graceful drain of
  in-flight messages.
- `agent-context` crate: ephemeral in-memory conversation history (size + age bounded),
  exposed to handlers as `TurnContext::history()`. `HistoryEntry`'s `Debug` redacts text.
- `Envelope::kind` (`MessageKind::{Message, Edit}`).
- Config sections `pipeline:` and `context:`; new `runtime:` keys.
- M0 skeleton: `agent-core` (envelope, `ChannelAdapter`, `Handler`, `Middleware`, `Router`,
  `Agent` trait, agent card), `agent-runtime` (config, message loop, shutdown), `channel-cli`
  (terminal and in-memory channels), echo agent in `agent/`.

### Changed
- `run_with` takes `Settings` (runtime + pipeline + context) instead of `RuntimeConfig`.
