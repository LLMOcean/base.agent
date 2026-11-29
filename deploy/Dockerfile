# syntax=docker/dockerfile:1
#
# Generic agent image: builds the `agent` crate of this repo (or fork).
#   docker build -f deploy/Dockerfile -t my-agent .
#
# Runtime layout:
#   /app/config/agent.yaml   config (override with BASE_AGENT__* env vars)
#   /app/agent/assets        runtime files (prompts, knowledge) from agent/assets
#   /app/data                crypto store etc. — mount a volume here
# Endpoints on :8090 when http is enabled (BASE_AGENT__HTTP__ENABLED=true).

ARG RUST_IMAGE=rust:1.100.0-slim-trixie
ARG RUNTIME_IMAGE=debian:trixie-slim

FROM ${RUST_IMAGE} AS build
WORKDIR /src
COPY . .
# Cache mounts keep the registry and build artifacts between builds.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p agent \
 && cp target/release/agent /agent

FROM ${RUNTIME_IMAGE}
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home-dir /app agent \
 && mkdir -p /app/data /app/config \
 && chown -R agent:agent /app
WORKDIR /app
COPY --from=build /agent /usr/local/bin/agent
COPY --chown=agent:agent config/agent.yaml /app/config/agent.yaml
# Runtime files of the agent (prompts, knowledge): paths like agent/assets/... in the config.
COPY --chown=agent:agent agent/assets /app/agent/assets
USER agent
ENV BASE_AGENT_CONFIG=/app/config/agent.yaml \
    BASE_AGENT__CHANNELS__CLI__ENABLED=false \
    BASE_AGENT__HTTP__ENABLED=true \
    BASE_AGENT__HTTP__BIND=0.0.0.0:8090
VOLUME ["/app/data"]
EXPOSE 8090
ENTRYPOINT ["/usr/local/bin/agent"]
