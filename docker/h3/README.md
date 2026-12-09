# `vastai-h3:cu128` — Zero-ComfyUI MiniMax H3 (`vLLM-Omni`) Studio Image

Dedicated Vast.ai container for running open-weight **`MiniMaxAI/MiniMax-H3`** (`T2VA`, `FL2VA`, `Ref2VA`, native 32 kHz stereo audio & lip-sync) natively via **`vLLM-Omni`** — with **zero ComfyUI**.

## Architecture
- **In-container:** `127.0.0.1:8000` (`vllm serve /workspace/models/MiniMax-H3 --omni`)
- **Local tunnel port:** `127.0.0.1:8813` (`STUDIO_H3_PORT`, inside the reserved `8810–8819` studio slice — zero collision with Comfy `8811`/`8812`)
- **Consumer:** `Imaginarium-RS` points `[minimax_omni] base_url = "http://127.0.0.1:8813"` once, forever.

## Seeded Recipes
1. **`studio-h3-96gb`** — 2×48 GB (e.g. `★140330` dual modded-4090 @ `$0.836/hr`), `FP8`, `TP=2`, `--vae-use-tiling`.
2. **`studio-h3-80gb`** — 1×80/96 GB (`H100` / `A100` / `RTX PRO 6000`), `FP8` + `--enable-cpu-offload` + `--vae-use-tiling`.

## Build & Pin
1. Trigger `.github/workflows/vastai-h3-image.yml` (`workflow_dispatch`).
2. Copy the printed `sha256:…` digest into `[docker] studio_h3_digest` in `~/.config/apexrouter/config.toml`.
3. Spin up / park via one verb:
   ```bash
   apexrouter studio up --recipe studio-h3-96gb --max-usd-per-hour 1.60 --confirm
   apexrouter studio down
   ```
