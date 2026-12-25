# Sourced by start_server.sh, stop_server.sh and opencode2 after setting SCRIPT_DIR.
GATEWAY_BIN="$SCRIPT_DIR/target/release/miser-gateway"
GATEWAY_PID_FILE="$SCRIPT_DIR/server.pid"
GATEWAY_HEALTH_URL="http://127.0.0.1:8787/health/live"

is_gateway_pid() {
    local pid="$1" cmd
    case "$pid" in
        ''|0*|*[!0-9]*) return 1 ;;
    esac
    [ "$pid" != 1 ] || return 1
    cmd=$(ps -ww -p "$pid" -o command= 2>/dev/null) || return 1
    [ "$cmd" = "$GATEWAY_BIN --config config/miser.toml" ]
}

read_gateway_pid() {
    IFS= read -r pid < "$GATEWAY_PID_FILE" && is_gateway_pid "$pid"
}
