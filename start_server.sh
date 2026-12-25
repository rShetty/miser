#!/bin/bash

# Miser Gateway Startup Script
set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
cd "$SCRIPT_DIR"
. "$SCRIPT_DIR/scripts/local_gateway.sh"

if [ -f "$GATEWAY_PID_FILE" ] && read_gateway_pid; then
    echo "Miser gateway is already running (PID: $pid)" >&2
    exit 1
fi

# Load environment variables.
#
# Sourced, not `export $(cat .env | xargs)`. That idiom runs every value
# through word splitting, so a value containing a space, a `#`, a quote or a
# backslash is silently split or truncated -- and because `export` still exits
# 0, the server comes up with a *wrong* secret rather than refusing to start.
# The keys in here happen to be alphanumeric today, which is the only reason it
# has worked. `set -a` + `.` preserves each value verbatim.
#
# This loads the *project* .env. The client key lives in ~/.env.
if [ -f .env ]; then
  set -a
  # shellcheck disable=SC1091
  . ./.env
  set +a
fi

# Fail fast on the one misconfiguration that yields a gateway which boots
# cleanly and then rejects every key with `401 invalid API key`: no key store.
# Without this the symptom is indistinguishable from a bad key, which is
# exactly how it presents -- see docs/CORRECTNESS_FINDINGS.md.
if [ -z "${MISER_KEYS_FILE:-}" ]; then
  echo "MISER_KEYS_FILE is not set; the gateway would fall back to" >&2
  echo "/etc/miser/keys.json and reject every key. Source a .env that" >&2
  echo "defines it, or export it." >&2
  exit 1
fi
if [ ! -f "$MISER_KEYS_FILE" ]; then
  echo "MISER_KEYS_FILE=$MISER_KEYS_FILE does not exist." >&2
  exit 1
fi

# Let Cargo detect stale sources; an existing binary need not be current.
cargo build --release --locked -p miser-gateway --target-dir "$SCRIPT_DIR/target"

nohup "$GATEWAY_BIN" --config config/miser.toml >> "$SCRIPT_DIR/server.log" 2>&1 &
pid=$!
printf '%s\n' "$pid" > "$GATEWAY_PID_FILE"
sleep 2

if is_gateway_pid "$pid"; then
    echo "Miser gateway is running (PID: $pid)"
    echo "  Use ./opencode2 logs to follow its output and ./opencode2 stop to stop it."
    echo "  Default health endpoint: $GATEWAY_HEALTH_URL"
else
    echo "Miser gateway did not stay running; see server.log." >&2
    rm -f "$GATEWAY_PID_FILE"
    exit 1
fi
