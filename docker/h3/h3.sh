#!/usr/bin/env bash
# MiniMax H3 (vLLM-Omni) onstart — zero ComfyUI.
#
# Idempotent by construction: wake re-runs this script, so a warm parked box does
# zero weight re-downloads and never double-spawns if /run/studio/h3-omni.pid is live.
#
# In-container listen: 127.0.0.1:${H3_PORT} (default 8000) -> ApexRouter tunnel :8813.

set -euo pipefail

log() { printf '[%s] [h3-omni] %s\n' "$(date -u +%H:%M:%SZ)" "$*"; }
die() { log "FATAL: $*"; exit 1; }

HOST="${HOST:-127.0.0.1}"
H3_PORT="${H3_PORT:-8000}"
MODELS_DIR="${MODELS_DIR:-/workspace/models}"
PID_DIR="${STUDIO_PID_DIR:-/run/studio}"
H3_VENV="${H3_VENV:-/opt/h3-venv}"
H3_MODEL_REPO="${H3_MODEL_REPO:-MiniMaxAI/MiniMax-H3}"
H3_QUANT="${H3_QUANT:-fp8}"
H3_TP="${H3_TP:-2}"
H3_TEXT_ENCODER_TP="${H3_TEXT_ENCODER_TP:-${H3_TP}}"
H3_CPU_OFFLOAD="${H3_CPU_OFFLOAD:-0}"
H3_VAE_TILING="${H3_VAE_TILING:-1}"
H3_EXTRA_ARGS="${H3_EXTRA_ARGS:-}"
MODEL_SOURCE="${MODEL_SOURCE:-hf}"

mkdir -p "${PID_DIR}" "${MODELS_DIR}"

PIDFILE="${PID_DIR}/h3-omni.pid"
if [ -f "${PIDFILE}" ] && kill -0 "$(cat "${PIDFILE}")" 2>/dev/null; then
    log "already running (pid $(cat "${PIDFILE}"))"
    exit 0
fi

MODEL_DIR="${MODELS_DIR}/$(basename "${H3_MODEL_REPO}")"
mkdir -p "${MODEL_DIR}"

fetch_weights() {
    if [ -f "${MODEL_DIR}/model_index.json" ] || [ -f "${MODEL_DIR}/config.json" ]; then
        log "weights already present at ${MODEL_DIR} ($(du -sh "${MODEL_DIR}" | awk '{print $1}')), skipping pull"
        return 0
    fi
    log "pulling ${H3_MODEL_REPO} into ${MODEL_DIR} via ${MODEL_SOURCE}"
    local attempt
    for attempt in 1 2 3; do
        case "${MODEL_SOURCE}" in
            modelscope)
                if "${H3_VENV}/bin/modelscope" download --model "${H3_MODEL_REPO}" \
                        --local_dir "${MODEL_DIR}"; then
                    return 0
                fi
                ;;
            hf)
                if [ -n "${HF_ENDPOINT:-}" ]; then
                    if env -u HF_HUB_ENABLE_HF_TRANSFER \
                        "${H3_VENV}/bin/hf" download "${H3_MODEL_REPO}" --local-dir "${MODEL_DIR}"; then
                        return 0
                    fi
                else
                    if env HF_HUB_ENABLE_HF_TRANSFER=1 \
                        "${H3_VENV}/bin/hf" download "${H3_MODEL_REPO}" --local-dir "${MODEL_DIR}"; then
                        return 0
                    fi
                fi
                ;;
            *)
                die "MODEL_SOURCE must be hf|modelscope (got ${MODEL_SOURCE})"
                ;;
        esac
        log "pull attempt ${attempt}/3 failed; retrying in 15s"
        sleep 15
    done
    die "failed to download ${H3_MODEL_REPO} after 3 attempts"
}

fetch_weights

ARGS=(
    serve "${MODEL_DIR}"
    --omni
    --trust-remote-code
    --host "${HOST}"
    --port "${H3_PORT}"
    --served-model-name "${H3_MODEL_REPO}"
)

if [ -n "${H3_QUANT}" ] && [ "${H3_QUANT}" != "none" ]; then
    ARGS+=(--quantization "${H3_QUANT}")
fi
if [ "${H3_TP}" -gt 1 ]; then
    ARGS+=(--tensor-parallel-size "${H3_TP}")
fi
if [ "${H3_TEXT_ENCODER_TP}" -gt 1 ]; then
    ARGS+=(--text-encoder-tp-size "${H3_TEXT_ENCODER_TP}")
fi
if [ "${H3_CPU_OFFLOAD}" = "1" ] || [ "${H3_CPU_OFFLOAD}" = "true" ]; then
    ARGS+=(--enable-cpu-offload)
fi
if [ "${H3_VAE_TILING}" = "1" ] || [ "${H3_VAE_TILING}" = "true" ]; then
    ARGS+=(--vae-use-tiling)
fi
if [ -n "${H3_EXTRA_ARGS}" ]; then
    # shellcheck disable=SC2206
    EXTRA_ARR=(${H3_EXTRA_ARGS})
    ARGS+=("${EXTRA_ARR[@]}")
fi

export VLLM_WORKER_MULTIPROC_METHOD=spawn
log "launching vLLM-Omni: ${H3_VENV}/bin/vllm ${ARGS[*]}"
nohup "${H3_VENV}/bin/vllm" "${ARGS[@]}" > /var/log/h3-omni.log 2>&1 &
echo $! > "${PIDFILE}"
log "started pid $(cat "${PIDFILE}") (logs: /var/log/h3-omni.log)"
