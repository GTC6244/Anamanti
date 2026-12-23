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
REPO="https://huggingface.co/felixhrdyn/mobileclip2-s0-onnx/resolve/main"
# FP32 vision export (43.4 MB) — do NOT use the INT8 export (lower quality for this use).
OUT="$DEST/mobileclip2-s0-vision.onnx"
# The text encoder + tokenizer are only for the OFFLINE prompt-embedding step
# (scripts/gen-photo-prompts.py); the Core never loads them at runtime. They MUST come
# from this same repo/export as the vision model, or the prompt embeddings land in a
# miscalibrated space and the filter rejects nearly every photo (the issue-237 freeze).
TEXT_OUT="$DEST/mobileclip2-s0-text.onnx"
TOK_OUT="$DEST/mobileclip2-s0-tokenizer.json"

mkdir -p "$DEST"

fetch() { # <url> <dest> <label>
  if [ -f "$2" ]; then
    echo "✓ $2 already present"
  else
    echo "↓ $3 → $2"
    curl -fL --progress-bar -o "$2" "$1"
  fi
}

fetch "$REPO/vision_model.onnx?download=true" "$OUT" "vision_model.onnx"
fetch "$REPO/text_model.onnx?download=true" "$TEXT_OUT" "text_model.onnx"
fetch "$REPO/tokenizer.json?download=true" "$TOK_OUT" "tokenizer.json"

if command -v shasum >/dev/null 2>&1; then
  echo "  vision sha256: $(shasum -a 256 "$OUT" | awk '{print $1}')"
fi

echo
echo "Done. Vision model (loaded by the Core at runtime): $OUT"
echo "Text model + tokenizer (offline prompt generation only): $TEXT_OUT, $TOK_OUT"
echo "Next: generate prompt embeddings —"
echo "  python3 -I anamanti-core/scripts/gen-photo-prompts.py \\"
echo "    --text-model $TEXT_OUT --tokenizer $TOK_OUT --out $DEST/photo-prompts.bin"
echo "then set drive.filter.{model_path,embeddings_path} in anamanti.json (or Integrations → Drive)."
