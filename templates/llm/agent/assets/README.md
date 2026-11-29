# Runtime files

Prompts, knowledge documents and other files the agent reads at runtime. Paths in
`config/agent.yaml` are relative to the directory the agent runs in (the repo root locally,
`/app` in the Docker image, which copies this folder to `/app/agent/assets`).
