#!/usr/bin/env python3
"""Precompute the slideshow photo-filter prompt embeddings (issue #237).

This is DEV TOOLING — it is **not** shipped to the device and is **not** run by the
Core at runtime. It runs the MobileCLIP2-S0 **text** encoder (`text_model.onnx`, the
counterpart of the `vision_model.onnx` the Core loads) once over an ordered list of
positive ("keep") prompts followed by negative ("clutter") prompts, L2-normalizes each
512-d embedding, and writes them into the little-endian binary the Core parses in
`anamanti-core/src/photo_filter/embeddings.rs`.

Because the text and vision encoders share one embedding space, a photo's image
embedding can be scored by cosine similarity against these precomputed text embeddings
— no text encoder or tokenizer ever has to run on the Mac at request time.

**Use the text encoder + tokenizer from the SAME export as `vision_model.onnx`** (the
`felixhrdyn/mobileclip2-s0-onnx` repo ships `text_model.onnx` + `tokenizer.json`
alongside it). Generating prompts from a *different* MobileCLIP checkpoint (e.g. a
generic open_clip export) lands them in a miscalibrated joint space, so cosine scores
collapse and the filter rejects almost every photo — that was the issue-237 slideshow
freeze. Fetch the matching artifacts with
`anamanti-core/scripts/fetch-mobileclip-model.sh` (it pulls the text model + tokenizer
next to the vision model), then:

    pip install onnxruntime tokenizers numpy
    python3 -I anamanti-core/scripts/gen-photo-prompts.py \
        --text-model models/mobileclip2-s0-text.onnx \
        --tokenizer  models/mobileclip2-s0-tokenizer.json \
        --out        models/photo-prompts.bin

Then point the Core at the `.bin`: `drive.filter.embeddings_path` in `anamanti.json`,
or the config page's Integrations → Drive drawer.

## Binary format (all integers little-endian) — keep in sync with embeddings.rs
    magic          : b"ACLP"
    version        : u32 = 1
    dim            : u32   (512 for MobileCLIP2-S0)
    count          : u32   (len(POSITIVE) + len(NEGATIVE))
    positive_count : u32   (len(POSITIVE))
    vectors        : count * dim * f32   (each row L2-normalized)
"""

import argparse
import struct
import sys

# --- Prompt lists -----------------------------------------------------------------
# ORDER MATTERS: positives are written first, then negatives, and `positive_count`
# records the split. Keep these human-readable; tweak and regenerate to tune behaviour.
#
# POSITIVE ("keep"): the photos a family actually wants on the idle screen.
POSITIVE = [
    "a photo of a landscape",
    "a scenic nature photograph",
    "a photo of people",
    "a family photo",
    "a portrait of a person",
    "a photo of a pet",
    "a photo of a city or buildings",
    "a travel or vacation photo",
    "a photo of a celebration or event",
    "a photo of a sunset or sunrise",
    "a photo of the beach or ocean",
    "a photo of mountains",
    "a photo of a garden or flowers",
    "a photo of a meal or food",
]

# NEGATIVE ("clutter"): what the filter should hide from the slideshow.
NEGATIVE = [
    "a photo of a receipt",
    "a scanned paper document",
    "a screenshot of a phone screen",
    "a screenshot of a computer screen",
    "a photo of a page of text",
    "a photo of a product label or packaging",
    "a photo of a QR code or barcode",
    "a photo of a whiteboard full of writing",
    "a blurry out-of-focus photo",
    "a dark accidental photo",
    "a photo of a form or spreadsheet",
    "a meme or image with overlaid text",
]

MAGIC = b"ACLP"
VERSION = 1
CONTEXT_LENGTH = 77  # MobileCLIP / CLIP text context length.


def l2_normalize(vec):
    import math

    norm = math.sqrt(sum(x * x for x in vec))
    if norm <= 0.0:
        return vec
    return [x / norm for x in vec]


def encode_prompts(text_model_path, tokenizer_path, prompts):
    """Return a list of 512-d text embeddings via the MobileCLIP2-S0 text ONNX model."""
    import numpy as np
    import onnxruntime as ort
    from tokenizers import Tokenizer

    tok = Tokenizer.from_file(tokenizer_path)
    # Tokenize to a fixed [N, 77] int64 matrix, zero-padded / truncated — matching the
    # model card's reference preprocessing (the tokenizer.json already inserts the
    # start/end-of-text markers via its post-processor).
    rows = []
    for p in prompts:
        ids = tok.encode(p).ids[:CONTEXT_LENGTH]
        ids = ids + [0] * (CONTEXT_LENGTH - len(ids))
        rows.append(ids)
    tokens = np.array(rows, dtype=np.int64)

    sess = ort.InferenceSession(text_model_path, providers=["CPUExecutionProvider"])
    inputs = sess.get_inputs()
    feed = {inputs[0].name: tokens}
    # Some text exports take a second `attention_mask` input; feed 1 for real tokens.
    if len(inputs) > 1:
        feed[inputs[1].name] = (tokens != 0).astype(np.int64)
    feats = sess.run(None, feed)[0]
    return [list(map(float, row)) for row in feats]


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", required=True, help="output embeddings .bin path")
    ap.add_argument(
        "--text-model",
        required=True,
        help="path to the MobileCLIP2-S0 text_model.onnx (same export as the vision model)",
    )
    ap.add_argument(
        "--tokenizer",
        required=True,
        help="path to the matching tokenizer.json",
    )
    args = ap.parse_args()

    prompts = POSITIVE + NEGATIVE
    print(
        f"encoding {len(POSITIVE)} positive + {len(NEGATIVE)} negative prompts "
        f"with {args.text_model}...",
        file=sys.stderr,
    )
    embeddings = encode_prompts(args.text_model, args.tokenizer, prompts)

    dim = len(embeddings[0])
    for i, e in enumerate(embeddings):
        if len(e) != dim:
            raise SystemExit(f"prompt {i}: dim {len(e)} != {dim}")

    with open(args.out, "wb") as f:
        f.write(MAGIC)
        f.write(struct.pack("<I", VERSION))
        f.write(struct.pack("<I", dim))
        f.write(struct.pack("<I", len(embeddings)))
        f.write(struct.pack("<I", len(POSITIVE)))
        for e in embeddings:
            for x in l2_normalize(e):
                f.write(struct.pack("<f", float(x)))

    print(
        f"wrote {args.out}: {len(embeddings)} prompts x {dim} dims "
        f"({len(POSITIVE)} positive, {len(NEGATIVE)} negative)",
        file=sys.stderr,
    )


if __name__ == "__main__":
    main()
