#!/usr/bin/env bash
# Stop the MiniMax H3 (vLLM-Omni) service cleanly via its PID file (never pkill).

set -euo pipefail

PID_DIR="${STUDIO_PID_DIR:-/run/studio}"
PIDFILE="${PID_DIR}/h3-omni.pid"

if [ ! -f "${PIDFILE}" ]; then
    exit 0
fi

PID="$(cat "${PIDFILE}")"
if kill -0 "${PID}" 2>/dev/null; then
    kill -TERM "${PID}" 2>/dev/null || true
    for _ in $(seq 1 30); do
        kill -0 "${PID}" 2>/dev/null || break
        sleep 1
    done
    if kill -0 "${PID}" 2>/dev/null; then
        kill -KILL "${PID}" 2>/dev/null || true
    fi
fi
rm -f "${PIDFILE}"
