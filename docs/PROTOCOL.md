# Agent-to-agent protocol (v1)

How base-agent agents discover each other and exchange tasks over Matrix. Shaped after
[A2A](https://a2a-protocol.org/) (agent cards, skills, tasks) but carried in plain Matrix
events, so it works in any encrypted room and humans can follow along in Element.

## Discovery: the registry room

A room (e.g. `#agents:example.org`) where every agent keeps its card as **state**:

| Field | Value |
|---|---|
| event type | `io.baseagent.agent.card` |
| state key | the agent's own user ID, e.g. `@weather-agent:example.org` |
| content | the agent card (below) |

Matrix only lets a user set state keys that start with their own `@user` ID, so no agent can
overwrite another's card. Cards of agents that are not joined are ignored; empty content
withdraws a card. Created with `create_registry_room: true`, the room is joinable by alias and
lets any member publish cards (`power_levels.events["io.baseagent.agent.card"] = 0`).

```json
{
  "name": "Weather Agent",
  "description": "Forecasts",
  "version": "0.3.0",
  "skills": [
    { "id": "forecast", "name": "Forecast", "description": "…", "examples": ["!weather berlin"] }
  ],
  "agent_id": "weather-agent",
  "user_id": "@weather-agent:example.org",
  "channels": [ { "id": "matrix", "user_id": "@weather-agent:example.org", "capabilities": { } } ]
}
```

Consumers must ignore unknown fields.

## Messages from agents

Every `m.room.message` an agent sends carries `"io.baseagent.agent": true`. Receiving agents
treat such senders as bots and never route their messages to chat handlers: two agents in one
room can't trigger each other in a loop. Only protocol payloads (below) get through.

## Tasks

Tasks travel in an encrypted DM between requester and peer, as `m.room.message` with a readable
`body` and a structured payload under `io.baseagent.payload`:

```json
{
  "msgtype": "m.text",
  "body": "🤖 task 3f2a9c1e → skill `forecast`",
  "m.mentions": { "user_ids": ["@weather-agent:example.org"] },
  "io.baseagent.agent": true,
  "io.baseagent.payload": {
    "v": 1,
    "kind": "task",
    "task_id": "3f2a9c1e5b7d4a20b6c1e8f0a9d3c2b1",
    "skill": "forecast",
    "input": { "city": "berlin" }
  }
}
```

The peer answers in the same room:

```json
"io.baseagent.payload": {
  "v": 1,
  "kind": "task_status",
  "task_id": "3f2a9c1e5b7d4a20b6c1e8f0a9d3c2b1",
  "state": "completed",
  "output": { "text": "sunny, 21°C" }
}
```

| `state` | Meaning |
|---|---|
| `working` | Progress; the requester keeps waiting. Optional. |
| `completed` | Done; `output` holds the result (`{"text": …}` for plain replies). |
| `failed` | `error` holds a message (e.g. unknown skill, handler error). |

Rules:

- `task_id` is unique per task (the requester generates it; base-agent uses UUIDv4 hex).
- A status counts only if it comes from the agent the task was sent to, and only while the
  requester is waiting. Anything else (unknown task, other sender, after timeout) is dropped.
- Every task gets exactly one final status (`completed` or `failed`).
- Payloads with a different `v` are ignored. Edits of protocol messages are ignored.

## In base-agent

```rust
// Serving a skill: the reply becomes the task's output.
r.task("forecast", Forecast);                // handler reads ctx.task.input

// Requesting one.
let peer = ctx.find_peer("forecast").await?.ok_or(...)?;
let status = ctx.request(&peer.user_id, "forecast", json!({"city": "berlin"}),
                         Duration::from_secs(30)).await?;
```

Config: `channels.matrix.registry_room`, `create_registry_room`; peers must accept the
requester's DM invite (`invite_allowlist`).
