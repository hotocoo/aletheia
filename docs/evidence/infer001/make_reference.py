#!/usr/bin/env python3
"""Regenerate reference.txt: what llama.cpp answers for the corpus below (ADR-273).

The inference engine (kernel-core/src/infer.rs) computes in integers. This script records
what llama.cpp computes in floating point for the same model and prompts, so that
kernel-core/tests/infer.rs can compare the two without llama.cpp being installed where the
tests run.

    python3 make_reference.py /path/to/stories260K.gguf > reference.txt

For a quantised file (ADR-279) the reference is taken on llama.cpp's own dequantisation of it,
because llama.cpp's product for block weights also quantises the activations:

    llama-quantize --allow-requantize --pure stories260K-q4_0.gguf twin.gguf F32
    python3 make_reference.py twin.gguf > reference-q4_0.txt

Needs a C compiler, pkg-config and llama.cpp's library (reference.c is built against it).
The reference decodes greedily on the CPU with one thread.

Line formats (every byte string is hex, so a prompt may hold any byte):

    tok <prompt> <id,id,...>
    gen <prompt> <generated text> <id,id,...> <margin,margin,...>

A `gen` line's ids are the whole sequence, beginning with the BOS token. Its margins are the
gap between llama.cpp's highest and second highest logit at each generated position, in
thousandths.
"""
import hashlib
import os
import subprocess
import sys
import tempfile

# Tokens generated per prompt.
GEN_TOKENS = 200

TOKENIZER_CORPUS = [
    b"Once upon a time",
    b"Hello, World! 123",
    b"a",
    b" ",
    b"  two  spaces  ",
    b" leading space",
    b"trailing space ",
    b"tab\tseparated\tfields",
    b"UPPER lower MiXeD",
    b"punctuation: ; , . ! ? ' \" ( ) [ ] { }",
    b"0123456789",
    b"caf\xc3\xa9 na\xc3\xafve \xe2\x82\xac5",
    b"\xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e",
    b"\xf0\x9f\x99\x82 smile",
    b"\xff\xfe invalid utf-8 \x80",
    b"<s> is not special here </s>",
    b"<0x41> spelled out",
    b"The quick brown fox jumps over the lazy dog.",
    b"She said, \"I don't know what to do.\"",
    b"x" * 256,
    b"the the the the the the the the",
    b"Lily and Tom went to the park to play with the big red ball.",
]

GENERATION_CORPUS = [
    b"Once upon a time",
    b"One day, a little boy named Tim",
    b"Lily and her mom went to the",
    b"The big dog",
    b"There was a small bird who",
    b"\"Can you help me?\" asked the",
    b"Tom had a red car. He",
    b"In the garden, there was a",
    b"Sara was sad because",
    b"The sun was shining and",
    b"A cat and a mouse",
    b"Ben loved to play with his",
    b"It was a rainy day, so",
    b"Mom said, \"It is time to",
    b"The little girl found a",
    b"Once there was a happy",
]


def main() -> None:
    model = sys.argv[1]
    here = os.path.dirname(os.path.abspath(__file__))
    flags = subprocess.run(
        ["pkg-config", "--cflags", "--libs", "llama", "ggml"], check=True, stdout=subprocess.PIPE
    ).stdout.decode().split()
    version = subprocess.run(
        ["pkg-config", "--modversion", "llama"], check=True, stdout=subprocess.PIPE
    ).stdout.decode().strip()
    with open(model, "rb") as f:
        digest = hashlib.sha256(f.read()).hexdigest()
    with tempfile.TemporaryDirectory() as tmp:
        tool = os.path.join(tmp, "reference")
        subprocess.run(["cc", "-O2", "-o", tool, os.path.join(here, "reference.c")] + flags,
                       check=True)

        def ask(*args: str) -> str:
            return subprocess.run(
                [tool, model] + list(args), check=True, stdout=subprocess.PIPE
            ).stdout.decode().strip()

        print(f"# llama.cpp {version}")
        print(f"# model sha256 {digest}")
        print(f"# greedy, up to {GEN_TOKENS} tokens per gen line")
        for prompt in TOKENIZER_CORPUS:
            print("tok", prompt.hex(), ask("tok", prompt.hex()))
        for prompt in GENERATION_CORPUS:
            print("gen", prompt.hex(), ask("gen", prompt.hex(), str(GEN_TOKENS)))


if __name__ == "__main__":
    main()
