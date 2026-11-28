#!/usr/bin/env bash
# Manage the local dev stack (Synapse + Element). DEV ONLY.
#
#   ./deploy/dev.sh up      start the stack and create dev users
#   ./deploy/dev.sh up-all  also start Jaeger and the agent container (builds the image)
#   ./deploy/dev.sh users   (re)create dev users
#   ./deploy/dev.sh down    stop the stack, keep data
#   ./deploy/dev.sh reset   stop the stack and delete all Synapse data
#   ./deploy/dev.sh logs    follow logs
set -euo pipefail

cd "$(dirname "$0")"
COMPOSE=(docker compose -f docker-compose.yml)

# The agent's Matrix localpart, from config/agent.yaml (channels.matrix.user).
AGENT=$(sed -n 's/^ *user: *"\{0,1\}@\([^:"]*\):.*/\1/p' ../config/agent.yaml | head -1)
AGENT=${AGENT:-echo-agent}
AGENT_DEV_PASSWORD="$AGENT-dev-password"
export AGENT_DEV_PASSWORD

# Dev users: name:password:admin. e2e-agent/e2e-peer belong to the framework's e2e tests, so
# they never share an account with a dev agent that is running.
USERS=(
  "admin:admin-dev-password:yes"
  "alice:alice-dev-password:no"
  "echo-agent:echo-agent-dev-password:no"
  "e2e-agent:e2e-agent-dev-password:no"
  "e2e-asker:e2e-asker-dev-password:no"
  "e2e-peer:e2e-peer-dev-password:no"
  "e2e-llm:e2e-llm-dev-password:no"
  "llm-agent:llm-agent-dev-password:no"
)
[[ $AGENT == echo-agent ]] || USERS+=("$AGENT:$AGENT_DEV_PASSWORD:no")

wait_healthy() {
  printf 'waiting for synapse'
  for _ in $(seq 60); do
    if curl -fsS http://localhost:8018/health >/dev/null 2>&1; then
      echo ' ok'
      return 0
    fi
    printf '.'
    sleep 1
  done
  echo ' timed out' >&2
  return 1
}

create_users() {
  for entry in "${USERS[@]}"; do
    IFS=: read -r name password admin <<<"$entry"
    flag=--no-admin
    [[ $admin == yes ]] && flag=--admin
    if out=$("${COMPOSE[@]}" exec -T synapse register_new_matrix_user \
      -c /config/homeserver.yaml -u "$name" -p "$password" "$flag" http://localhost:8008 2>&1); then
      echo "created @$name:localhost"
    elif grep -q "User ID already taken" <<<"$out"; then
      echo "exists  @$name:localhost"
    else
      echo "failed  @$name:localhost: $out" >&2
      return 1
    fi
  done
}

case "${1:-}" in
  up)
    "${COMPOSE[@]}" up -d
    wait_healthy
    create_users
    cat <<EOF

Synapse: http://localhost:8018   Element: http://localhost:8088
Log in to Element as alice / alice-dev-password and invite @$AGENT:localhost.
Run the agent with:  ./deploy/dev.sh agent
EOF
    ;;
  up-all)
    "${COMPOSE[@]}" up -d synapse element
    wait_healthy
    create_users
    "${COMPOSE[@]}" --profile agent up -d --build
    echo
    echo "Synapse: http://localhost:8018   Element: http://localhost:8088   Jaeger: http://localhost:16686"
    echo "Agent:   http://localhost:8090/readyz   (logs: ./deploy/dev.sh logs agent)"
    ;;
  users) create_users ;;
  down) "${COMPOSE[@]}" --profile agent down ;;
  reset) "${COMPOSE[@]}" --profile agent down -v ;;
  logs) "${COMPOSE[@]}" --profile agent logs -f "${@:2}" ;;
  agent)
    # Run the agent against the dev stack with dev secrets.
    cd ..
    export BASE_AGENT__CHANNELS__MATRIX__ENABLED=true
    export BASE_AGENT__CHANNELS__MATRIX__PASSWORD="$AGENT_DEV_PASSWORD"
    export BASE_AGENT__CHANNELS__MATRIX__STORE_PASSPHRASE=dev-store-passphrase
    # shellcheck source=/dev/null
    command -v cargo >/dev/null || source "$HOME/.cargo/env"
    exec cargo run -p agent -- "${@:2}"
    ;;
  *)
    sed -n '2,10p' "$0"
    exit 1
    ;;
esac
