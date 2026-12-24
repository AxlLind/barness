#!/usr/bin/env bash
set -euo pipefail

NAME=barness-vllm
IMAGE=vllm/vllm-openai:v0.33.0
REVISION=29688b8959bebb6d019ddd8f174a5b4bfd670456
HUB_DIR="$HOME/.cache/huggingface/hub"
SNAPSHOT="models--Intel--Qwen3.5-9B-int4-AutoRound/snapshots/$REVISION"
PORT="${BARNESS_VLLM_PORT:-8000}"
GPU_FRACTION="${BARNESS_GPU_FRACTION:-0.80}"
CONTEXT="${BARNESS_CONTEXT:-32768}"

start() {
  if [[ ! -d "$HUB_DIR/$SNAPSHOT" ]]; then
    echo "Model missing. Download it with:" >&2
    echo "  uvx --from huggingface_hub hf download Intel/Qwen3.5-9B-int4-AutoRound --revision $REVISION" >&2
    exit 1
  fi
  docker run -d --rm --name "$NAME" \
    --device /dev/dxg \
    -v /usr/lib/wsl:/usr/lib/wsl:ro \
    -e LD_LIBRARY_PATH=/usr/lib/wsl/lib \
    -v "$HUB_DIR:/hub:ro" \
    -e HF_HUB_OFFLINE=1 \
    -e VLLM_NO_USAGE_STATS=1 \
    -p "127.0.0.1:$PORT:8000" \
    --memory 14g --memory-swap 14g --cpus 8 --pids-limit 2048 --shm-size 2g \
    --security-opt no-new-privileges \
    "$IMAGE" "/hub/$SNAPSHOT" \
    --served-model-name qwen3.5-9b \
    --language-model-only \
    --max-model-len "$CONTEXT" \
    --max-num-seqs 4 \
    --gpu-memory-utilization "$GPU_FRACTION" \
    --enable-auto-tool-choice --tool-call-parser qwen3_coder \
    --reasoning-parser qwen3
}

case "${1:-}" in
  start) start ;;
  stop) docker stop "$NAME" ;;
  logs) docker logs -f "$NAME" ;;
  status)
    docker ps --filter "name=^$NAME$" --format '{{.Names}}: {{.Status}}'
    curl -fsS -m 3 "http://127.0.0.1:$PORT/health" >/dev/null && echo "ready" || echo "not ready"
    ;;
  *) echo "usage: $0 start|stop|status|logs" >&2; exit 2 ;;
esac
