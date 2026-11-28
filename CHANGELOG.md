# Changelog

Framework changes that affect forks. Breaking changes include migration notes.
Format: [Keep a Changelog](https://keepachangelog.com/), versions follow semver.

## [Unreleased]

### Added
- M2 Matrix adapter (`channel-matrix`, default feature `matrix`): E2EE via matrix-sdk 0.20 with
  an encrypted crypto-only SQLite store (state, event cache, media in memory); device owned by
  the store (saved `device_id`, new device + old-device cleanup for a new store); cross-signing
  bootstrap/reset; auto-join with `invite_allowlist`; threads, replies, edits, typing, markdown;
  only messages sent after start are handled (no replay, even from cached syncs).
- `ChannelAdapter::connect()` and `ChannelAdapter::user_id()`; the runtime connects channels
  before starting and adds their user IDs to the agent identity.
- Dev stack: `deploy/docker-compose.yml` (Synapse v1.166.0, Element Web v1.12.36), `deploy/dev.sh`.
- Ignored-by-default E2EE end-to-end test `agent-runtime/tests/matrix_e2e.rs`.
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
- MSRV 1.96 (required by matrix-sdk 0.20).
- Default log filter quiets matrix-sdk's internal noise when `RUST_LOG` is unset.
- `run_with` takes `Settings` (runtime + pipeline + context) instead of `RuntimeConfig`.
