#!/usr/bin/env bash
# Fetch the MobileCLIP2-S0 vision encoder for the slideshow photo content filter
# (issue #237). The `photo-filter` build feature runs this model on onnxruntime (the
# same `ort` as the Silero VAD). Only the VISION encoder is fetched — the TEXT encoder
# runs offline once in scripts/gen-photo-prompts.py to precompute the prompt embeddings.
#
# Usage:
#   anamanti-core/scripts/fetch-mobileclip-model.sh [DEST_DIR]
#
# DEST_DIR defaults to ./models (the config default dir). Idempotent: skips the download
# if the file is already present. Then generate the prompt embeddings:
#   python3 -I anamanti-core/scripts/gen-photo-prompts.py --out models/photo-prompts.bin
# and enable in anamanti.json (Integrations → Drive on the config page does the same):
#   "drive": { "filter": {
#       "enabled": true,
#       "model_path": "models/mobileclip2-s0-vision.onnx",
#       "embeddings_path": "models/photo-prompts.bin"
#   } }
# then build with --features photo-filter (on by default).
set -euo pipefail

DEST="${1:-models}"
OUT="$DEST/mobileclip2-s0-vision.onnx"
# FP32 vision export (43.4 MB) — do NOT use the INT8 export (lower quality for this use).
# Hugging Face repo: felixhrdyn/mobileclip2-s0-onnx.
URL="https://huggingface.co/felixhrdyn/mobileclip2-s0-onnx/resolve/main/vision_model.onnx?download=true"

mkdir -p "$DEST"
if [ -f "$OUT" ]; then
  echo "✓ $OUT already present"
else
  echo "↓ vision_model.onnx → $OUT"
  curl -fL --progress-bar -o "$OUT" "$URL"
fi

if command -v shasum >/dev/null 2>&1; then
  echo "  sha256: $(shasum -a 256 "$OUT" | awk '{print $1}')"
fi

echo
echo "Done. Vision model in: $OUT"
echo "Next: generate prompt embeddings with scripts/gen-photo-prompts.py, then set"
echo "drive.filter.{model_path,embeddings_path} in anamanti.json (or Integrations → Drive)."
