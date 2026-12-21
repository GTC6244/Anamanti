#!/usr/bin/env python3
"""Precompute the slideshow photo-filter prompt embeddings (issue #237).

This is DEV TOOLING — it is **not** shipped to the device and is **not** run by the
Core at runtime. It runs the MobileCLIP2-S0 **text** encoder (the same model whose
vision encoder the Core loads as `vision_model.onnx`) once over an ordered list of
positive ("keep") prompts followed by negative ("clutter") prompts, L2-normalizes each
512-d embedding, and writes them into the little-endian binary the Core parses in
`anamanti-core/src/photo_filter/embeddings.rs`.

Because the text and vision encoders share one embedding space, a photo's image
embedding can be scored by cosine similarity against these precomputed text embeddings
— no text encoder or tokenizer ever has to run on the Mac at request time.

Run it on a desktop with PyTorch + open_clip installed (CLIP space must match the ONNX
vision export — use the SAME open_clip model the `vision_model.onnx` was exported from):

    pip install open_clip_torch torch
    python3 -I anamanti-core/scripts/gen-photo-prompts.py --out models/photo-prompts.bin

Then point the Core at it: `drive.filter.embeddings_path` in `anamanti.json`, or the
config page's Integrations → Drive drawer.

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


def l2_normalize(vec):
    import math

    norm = math.sqrt(sum(x * x for x in vec))
    if norm <= 0.0:
        return vec
    return [x / norm for x in vec]


def encode_prompts(model_name, pretrained, prompts):
    """Return a list of 512-d text embeddings via open_clip (torch)."""
    import open_clip
    import torch

    model, _, _ = open_clip.create_model_and_transforms(model_name, pretrained=pretrained)
    model.eval()
    tokenizer = open_clip.get_tokenizer(model_name)
    with torch.no_grad():
        tokens = tokenizer(prompts)
        feats = model.encode_text(tokens)
    return [row.tolist() for row in feats]


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", required=True, help="output embeddings .bin path")
    ap.add_argument(
        "--model",
        default="MobileCLIP2-S0",
        help="open_clip model name (must match the exported vision_model.onnx)",
    )
    ap.add_argument(
        "--pretrained",
        default="dfndr2b",
        help="open_clip pretrained tag for the model",
    )
    args = ap.parse_args()

    prompts = POSITIVE + NEGATIVE
    print(f"encoding {len(POSITIVE)} positive + {len(NEGATIVE)} negative prompts "
          f"with {args.model}/{args.pretrained}...", file=sys.stderr)
    embeddings = encode_prompts(args.model, args.pretrained, prompts)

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

    print(f"wrote {args.out}: {len(embeddings)} prompts x {dim} dims "
          f"({len(POSITIVE)} positive, {len(NEGATIVE)} negative)", file=sys.stderr)


if __name__ == "__main__":
    main()
