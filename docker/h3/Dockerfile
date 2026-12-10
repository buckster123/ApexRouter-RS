# syntax=docker/dockerfile:1
# vastai-h3:cu128 — zero-ComfyUI MiniMax H3 (vLLM-Omni) studio box for ApexRouter-RS.
#
# Built directly on the official `vllm/vllm-omni:v0.34.0-x86_64` release image (matched
# PyTorch + CUDA + vLLM + vLLM-Omni with modular MiniMax-H3 FL2VA/Ref2VA pipeline baked in),
# serving MiniMaxAI/MiniMax-H3 (T2VA, FL2VA, Ref2VA, native 32 kHz stereo audio & lip-sync)
# over OpenAI-compatible multipart /v1/videos on in-container 127.0.0.1:8000,
# tunneled by ApexRouter-RS to fixed local port 127.0.0.1:8813 (Imaginarium-RS default).
#
# Weights stay on the persistent /workspace volume across park/wake (never baked into the image).

ARG BASE_IMAGE=vllm/vllm-omni:v0.34.0-x86_64
FROM ${BASE_IMAGE}

ARG DEBIAN_FRONTEND=noninteractive

USER root

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl jq tini aria2 ffmpeg libsndfile1 \
    && rm -rf /var/lib/apt/lists/*

# Keep the base image's matched vllm + vllm_omni + huggingface_hub untouched;
# add only hf_transfer (and modelscope if absent) without touching pinned deps.
RUN pip install --no-cache-dir --no-deps hf_transfer \
 && mkdir -p /run/studio /workspace/models \
 && python3 -c "import torch, vllm, vllm_omni; print('torch', torch.__version__, 'cuda', torch.version.cuda, 'vllm', vllm.__version__, 'omni', getattr(vllm_omni, '__version__', 'ok'))"

WORKDIR /app
COPY h3.sh stop.sh /app/
RUN chmod +x /app/h3.sh /app/stop.sh

# Tunnel-only posture: ApexRouter force-sets HOST=127.0.0.1 at rent time either way.
ENV MODELS_DIR=/workspace/models \
    WORKSPACE=/workspace \
    HOST=127.0.0.1 \
    H3_PORT=8000 \
    H3_MODEL_REPO=MiniMaxAI/MiniMax-H3 \
    H3_TASK_TYPE=ref2va \
    H3_QUANT=none \
    H3_TP=1 \
    H3_TEXT_ENCODER_TP=1 \
    H3_CPU_OFFLOAD=1 \
    H3_VAE_TILING=1 \
    MODEL_SOURCE=hf \
    STUDIO_PID_DIR=/run/studio \
    VLLM_WORKER_MULTIPROC_METHOD=spawn \
    VLLM_OMNI_VIDEO_SYNC_TIMEOUT=1800 \
    FLASHINFER_DISABLE_VERSION_CHECK=1

EXPOSE 8000
VOLUME ["/workspace"]

# tini as PID 1 so SIGTERM reaches the vLLM-Omni process group cleanly.
ENTRYPOINT ["/usr/bin/tini", "-g", "--"]
CMD ["sleep", "infinity"]
