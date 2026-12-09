#!/usr/bin/env bash
# Regenerate vectors.txt from llama.cpp's ggml at a pinned commit (ADR-280).
#
#     ./make_vectors.sh PATH/TO/llama.cpp > vectors.txt
#
# PATH/TO/llama.cpp is a checkout of the commit in third_party/ggml-tables.pin, configured and
# built CPU-only into build/ (cmake -B build -DGGML_METAL=OFF -DGGML_NATIVE=OFF; cmake --build
# build --target ggml). The tool is compiled with -ffp-contract=off so it adds nothing of its own;
# the dequantisation is ggml's, as that build compiled it.
set -euo pipefail
LC="$1"
HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/vectors.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
cc -O2 -ffp-contract=off -I"$LC/ggml/include" -o "$TMP/vectors" "$HERE/vectors.c" \
  -L"$LC/build/bin" -lggml -lggml-base -lggml-cpu -Wl,-rpath,"$LC/build/bin"
echo "# ggml at llama.cpp $(git -C "$LC" rev-parse HEAD)"
echo "# <type> <q|r> <block bytes> <ggml float32 values, little-endian>"
"$TMP/vectors"
