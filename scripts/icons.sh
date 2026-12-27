#!/bin/sh
# Rebuild Robin icons from the 16×16 pixel mark.
# Nearest-neighbor scaling keeps the pixels sharp. Opaque pixels stay the
# source ink.
set -eu
cd "$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)"

python3 - <<'PY'
from PIL import Image

src = Image.open("assets/robin-icon.png").convert("RGBA")
if src.size != (16, 16):
    raise SystemExit(f"assets/robin-icon.png must be 16×16, got {src.size}")

for size in (16, 48, 64, 128):
    src.resize((size, size), Image.Resampling.NEAREST).save(
        f"assets/icons/robin-{size}.png", optimize=True
    )
PY
