#!/bin/bash

set -e
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
. "$SCRIPT_DIR/scripts/local_gateway.sh"

if [ ! -f "$GATEWAY_PID_FILE" ]; then
    echo "No managed Miser gateway is running."
    exit 0
fi
if ! read_gateway_pid; then
    echo "Removing stale Miser gateway PID file."
    rm -f "$GATEWAY_PID_FILE"
    exit 0
fi

echo "Stopping Miser gateway (PID: $pid)..."
kill "$pid"
for ((attempt = 0; attempt < 50; attempt++)); do
    if ! is_gateway_pid "$pid"; then
        rm -f "$GATEWAY_PID_FILE"
        echo "Miser gateway stopped."
        exit 0
    fi
    sleep 0.1
done
echo "Miser gateway did not stop; keeping its PID file." >&2
exit 1