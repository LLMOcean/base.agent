#!/usr/bin/env bash
# Manage the local dev stack (Synapse + Element). DEV ONLY.
#
#   ./deploy/dev.sh up      start the stack and create dev users
#   ./deploy/dev.sh up-all  also start Jaeger and the agent container (builds the image)
#   ./deploy/dev.sh mattermost  start Mattermost and create users, bots and bot tokens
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
  "e2e-multi:e2e-multi-dev-password:no"
  "e2e-ops:e2e-ops-dev-password:no"
  "e2e-tools:e2e-tools-dev-password:no"
  "e2e-orch:e2e-orch-dev-password:no"
  "e2e-worker:e2e-worker-dev-password:no"
  "e2e-vision:e2e-vision-dev-password:no"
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

# Mattermost: users, a team, and one bot account (with token) per agent account above.
MM_SECRETS=.dev-secrets/mattermost
MM_BOTS=(echo-agent e2e-agent e2e-asker e2e-peer e2e-llm e2e-multi e2e-ops llm-agent)
[[ " ${MM_BOTS[*]} " == *" $AGENT "* ]] || MM_BOTS+=("$AGENT")

mmctl() { "${COMPOSE[@]}" exec -T mattermost mmctl --local "$@"; }

mattermost_setup() {
  printf 'waiting for mattermost'
  for _ in $(seq 120); do
    if curl -fsS http://localhost:8065/api/v4/system/ping >/dev/null 2>&1 &&
      mmctl system status >/dev/null 2>&1; then
      echo ' ok'
      break
    fi
    printf '.'
    sleep 2
  done
  mmctl user create --email mmadmin@localhost.dev --username mmadmin \
    --password mmadmin-dev-password --system-admin >/dev/null 2>&1 || true
  mmctl team create --name dev --display-name Dev >/dev/null 2>&1 || true
  mmctl user create --email alice@localhost.dev --username alice \
    --password alice-dev-password >/dev/null 2>&1 || true
  mmctl team users add dev alice mmadmin >/dev/null 2>&1 || true
  mkdir -p "$MM_SECRETS"
  for bot in "${MM_BOTS[@]}"; do
    # `bot create` needs an owner and doesn't work in local mode: create a user, convert it.
    mmctl user create --email "$bot@localhost.dev" --username "$bot" \
      --password "$bot-dev-password" >/dev/null 2>&1 || true
    mmctl user convert "$bot" --bot >/dev/null 2>&1 || true
    mmctl team users add dev "$bot" >/dev/null 2>&1 || true
    if [[ ! -s $MM_SECRETS/$bot.token ]]; then
      (umask 077 && mmctl token generate "$bot" dev --json |
        sed -n 's/.*"token": *"\([^"]*\)".*/\1/p' >"$MM_SECRETS/$bot.token")
    fi
    if [[ -s $MM_SECRETS/$bot.token ]]; then
      echo "bot     $bot (token in deploy/$MM_SECRETS/$bot.token)"
    else
      echo "failed  bot $bot: no token" >&2
      return 1
    fi
  done
  echo
  echo "Mattermost: http://localhost:8065  (alice / alice-dev-password, team: dev)"
}

case "${1:-}" in
  up)
    "${COMPOSE[@]}" up -d
    wait_healthy
    create_users
    cat <<EOF

Synapse: http://localhost:8018   Element: http://localhost:8088   NATS: nats://localhost:4222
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
  mattermost)
    "${COMPOSE[@]}" --profile mattermost up -d mattermost-db mattermost
    mattermost_setup
    ;;
  users) create_users ;;
  down) "${COMPOSE[@]}" --profile agent --profile mattermost down ;;
  reset)
    "${COMPOSE[@]}" --profile agent --profile mattermost down -v
    rm -rf "$MM_SECRETS"
    ;;
  logs) "${COMPOSE[@]}" --profile agent --profile mattermost logs -f "${@:2}" ;;
  agent)
    # Run the agent against the dev stack with dev secrets.
    cd ..
    export BASE_AGENT__CHANNELS__MATRIX__ENABLED=true
    export BASE_AGENT__CHANNELS__MATRIX__PASSWORD="$AGENT_DEV_PASSWORD"
    export BASE_AGENT__CHANNELS__MATRIX__STORE_PASSPHRASE=dev-store-passphrase
    export BASE_AGENT__CHANNELS__NATS__ENABLED=true
    if [[ -s deploy/$MM_SECRETS/$AGENT.token ]]; then
      export BASE_AGENT__CHANNELS__MATTERMOST__ENABLED=true
      BASE_AGENT__CHANNELS__MATTERMOST__TOKEN=$(cat "deploy/$MM_SECRETS/$AGENT.token")
      export BASE_AGENT__CHANNELS__MATTERMOST__TOKEN
    fi
    # shellcheck source=/dev/null
    command -v cargo >/dev/null || source "$HOME/.cargo/env"
    exec cargo run -p agent -- "${@:2}"
    ;;
  *)
    sed -n '2,11p' "$0"
    exit 1
    ;;
esac
