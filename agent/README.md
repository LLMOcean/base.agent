# Echo Agent

<!-- FORK-OWNED: describe your agent here. AI coding assistants read this file for
     agent-specific context (see AGENTS.md). -->

The default agent shipped with base-agent. It echoes messages back:

- In a direct message, or when mentioned: repeats the message.
- `!echo <text>` / `/echo <text>`: repeats `<text>`.
- `!help`: lists skills.
- `!whoami`: your user ID and roles (see `access:` in the config).
- As a task from another agent (skill `echo`, input `{"text": "..."}`): returns the text.

## Config (`agent:` section)

| Key | Default | Description |
|---|---|---|
| `prefix` | `""` | Text prepended to every echo. |
