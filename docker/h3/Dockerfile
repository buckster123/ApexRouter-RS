# syntax=docker/dockerfile:1
# vastai-h3:cu128 — zero-ComfyUI MiniMax H3 (vLLM-Omni) studio box for ApexRouter-RS.
#
# Runs open-weight MiniMaxAI/MiniMax-H3 (T2VA, FL2VA, Ref2VA, native 32 kHz audio & lip-sync)
# over the OpenAI-compatible multipart /v1/videos endpoint on in-container 127.0.0.1:8000,
# tunneled by ApexRouter-RS to fixed local port 127.0.0.1:8813 (Imaginarium-RS default).
#
# Weights stay on the persistent /workspace volume across park/wake (never baked into the image).
#
# Build (prefer GHA workflow .github/workflows/vastai-h3-image.yml):
#   docker build -f docker/h3/Dockerfile -t ghcr.io/buckster123/vastai-h3:cu128 docker/h3/

FROM nvidia/cuda:12.8.0-devel-ubuntu24.04

ARG DEBIAN_FRONTEND=noninteractive
ARG TORCH_INDEX=https://download.pytorch.org/whl/cu128
ARG VLLM_VERSION=0.11.0
ARG VLLM_OMNI_REF=main

RUN apt-get update && apt-get install -y --no-install-recommends \
        python3.12 python3.12-dev python3.12-venv python3-pip \
        ca-certificates curl jq tini git git-lfs aria2 \
        ffmpeg libsndfile1 libgomp1 build-essential \
    && rm -rf /var/lib/apt/lists/* \
    && ln -sf /usr/bin/python3.12 /usr/local/bin/python3 \
    && ln -sf /usr/bin/python3.12 /usr/local/bin/python

# Dedicated venv for vLLM-Omni + HuggingFace / ModelScope weight pulls (zero ComfyUI).
RUN python3 -m venv /opt/h3-venv \
 && /opt/h3-venv/bin/pip install --no-cache-dir -U pip setuptools wheel \
 && /opt/h3-venv/bin/pip install --no-cache-dir \
        --extra-index-url "${TORCH_INDEX}" \
        "vllm==${VLLM_VERSION}" \
        "huggingface_hub[cli]>=0.36" \
        hf_transfer \
        modelscope \
        soundfile \
        av \
        einops \
        sentencepiece \
 && /opt/h3-venv/bin/pip install --no-cache-dir \
        "git+https://github.com/vllm-project/vllm-omni.git@${VLLM_OMNI_REF}" \
 && mkdir -p /run/studio /workspace/models \
 && /opt/h3-venv/bin/python -c "import torch, vllm, vllm_omni; print('torch', torch.__version__, 'cuda', torch.version.cuda, 'vllm', vllm.__version__)"

WORKDIR /app
COPY h3.sh stop.sh /app/
RUN chmod +x /app/h3.sh /app/stop.sh

# Tunnel-only posture: ApexRouter force-sets HOST=127.0.0.1 at rent time either way.
ENV MODELS_DIR=/workspace/models \
    H3_VENV=/opt/h3-venv \
    WORKSPACE=/workspace \
    HOST=127.0.0.1 \
    H3_PORT=8000 \
    H3_MODEL_REPO=MiniMaxAI/MiniMax-H3 \
    H3_QUANT=fp8 \
    H3_TP=2 \
    H3_TEXT_ENCODER_TP=2 \
    H3_CPU_OFFLOAD=0 \
    H3_VAE_TILING=1 \
    MODEL_SOURCE=hf \
    STUDIO_PID_DIR=/run/studio \
    VLLM_WORKER_MULTIPROC_METHOD=spawn \
    PATH="/opt/h3-venv/bin:${PATH}"

EXPOSE 8000
VOLUME ["/workspace"]

# tini as PID 1 so SIGTERM reaches the vLLM-Omni process group cleanly.
ENTRYPOINT ["/usr/bin/tini", "-g", "--"]
CMD ["sleep", "infinity"]
