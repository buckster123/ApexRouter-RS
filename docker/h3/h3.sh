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
H3_TASK_TYPE="${H3_TASK_TYPE:-ref2va}"
H3_QUANT="${H3_QUANT:-none}"
H3_TP="${H3_TP:-1}"
H3_TEXT_ENCODER_TP="${H3_TEXT_ENCODER_TP:-${H3_TP}}"
H3_CPU_OFFLOAD="${H3_CPU_OFFLOAD:-1}"
H3_VAE_TILING="${H3_VAE_TILING:-1}"
H3_EXTRA_ARGS="${H3_EXTRA_ARGS:-}"
MODEL_SOURCE="${MODEL_SOURCE:-hf}"

if [ -d /opt/vllm-omni ]; then
    export PYTHONPATH="/opt/vllm-omni${PYTHONPATH:+:${PYTHONPATH}}"
fi

resolve_bin() {
    local name="$1"
    if [ -x "${H3_VENV}/bin/${name}" ]; then
        printf '%s' "${H3_VENV}/bin/${name}"
    elif command -v "${name}" >/dev/null 2>&1; then
        command -v "${name}"
    else
        die "required binary '${name}' not found in ${H3_VENV}/bin or PATH"
    fi
}

VLLM_BIN="$(resolve_bin vllm)"

mkdir -p "${PID_DIR}" "${MODELS_DIR}"

PIDFILE="${PID_DIR}/h3-omni.pid"
if [ -f "${PIDFILE}" ] && kill -0 "$(cat "${PIDFILE}")" 2>/dev/null; then
    log "already running (pid $(cat "${PIDFILE}"))"
    exit 0
fi

MODEL_DIR="${MODELS_DIR}/$(basename "${H3_MODEL_REPO}")"
mkdir -p "${MODEL_DIR}"

weights_ready() {
    case "${H3_TASK_TYPE}" in
        ref2va) [ -f "${MODEL_DIR}/Ref2VA/model_index.json" ] && [ -f "${MODEL_DIR}/model_index.json" ] ;;
        fl2va)  [ -f "${MODEL_DIR}/FL2VA/model_index.json" ] && [ -f "${MODEL_DIR}/model_index.json" ] ;;
        *)      [ -f "${MODEL_DIR}/Ref2VA/model_index.json" ] && [ -f "${MODEL_DIR}/FL2VA/model_index.json" ] ;;
    esac
}

fetch_weights() {
    if weights_ready; then
        log "weights already present at ${MODEL_DIR} ($(du -sh "${MODEL_DIR}" | awk '{print $1}')), skipping pull"
        return 0
    fi
    log "pulling ${H3_MODEL_REPO} (task_type=${H3_TASK_TYPE}) into ${MODEL_DIR} via ${MODEL_SOURCE}"
    local -a PATTERNS=()
    case "${H3_TASK_TYPE}" in
        ref2va) PATTERNS=(model_index.json "Ref2VA/*") ;;
        fl2va)  PATTERNS=(model_index.json "FL2VA/*") ;;
        *)      PATTERNS=(model_index.json "FL2VA/*" "Ref2VA/*") ;;
    esac

    local attempt
    for attempt in 1 2 3; do
        case "${MODEL_SOURCE}" in
            modelscope)
                local ms_bin
                ms_bin="$(resolve_bin modelscope)"
                if "${ms_bin}" download --model "${H3_MODEL_REPO}" \
                        --local_dir "${MODEL_DIR}"; then
                    return 0
                fi
                ;;
            hf)
                local hf_bin
                hf_bin="$(resolve_bin hf)"
                if [ -n "${HF_ENDPOINT:-}" ]; then
                    if env -u HF_HUB_ENABLE_HF_TRANSFER \
                        "${hf_bin}" download "${H3_MODEL_REPO}" "${PATTERNS[@]}" --local-dir "${MODEL_DIR}"; then
                        return 0
                    fi
                else
                    if env HF_HUB_ENABLE_HF_TRANSFER=1 \
                        "${hf_bin}" download "${H3_MODEL_REPO}" "${PATTERNS[@]}" --local-dir "${MODEL_DIR}"; then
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

if [ "${H3_TASK_TYPE}" = "ref2va" ] || [ "${H3_TASK_TYPE}" = "fl2va" ]; then
    ARGS+=(--task-type "${H3_TASK_TYPE}")
fi
if [ -n "${H3_QUANT}" ] && [ "${H3_QUANT}" != "none" ]; then
    ARGS+=(--quantization "${H3_QUANT}")
fi
if [ "${H3_TP}" -gt 1 ]; then
    ARGS+=(--num-gpus "${H3_TP}" --tensor-parallel-size "${H3_TP}" --usp 1 --ring 1 --vae-patch-parallel-size "${H3_TP}")
fi
if [ "${H3_TEXT_ENCODER_TP}" -gt 1 ]; then
    ARGS+=(--text-encoder-tp-size "${H3_TEXT_ENCODER_TP}")
fi
if [ "${H3_CPU_OFFLOAD}" = "1" ] || [ "${H3_CPU_OFFLOAD}" = "true" ]; then
    ARGS+=(--enable-cpu-offload)
fi
if [ "${H3_VAE_TILING}" = "1" ] || [ "${H3_VAE_TILING}" = "true" ]; then
    ARGS+=(--vae-parallel-mode tile --vae-use-tiling)
fi
if [ -n "${H3_EXTRA_ARGS}" ]; then
    # shellcheck disable=SC2206
    EXTRA_ARR=(${H3_EXTRA_ARGS})
    ARGS+=("${EXTRA_ARR[@]}")
fi

export VLLM_WORKER_MULTIPROC_METHOD=spawn
export VLLM_OMNI_VIDEO_SYNC_TIMEOUT="${VLLM_OMNI_VIDEO_SYNC_TIMEOUT:-1800}"
export FLASHINFER_DISABLE_VERSION_CHECK=1
log "launching vLLM-Omni: ${VLLM_BIN} ${ARGS[*]}"
nohup "${VLLM_BIN}" "${ARGS[@]}" > /var/log/h3-omni.log 2>&1 &
echo $! > "${PIDFILE}"
log "started pid $(cat "${PIDFILE}") (logs: /var/log/h3-omni.log)"
