#!/usr/bin/env python3
"""List the tensor types a published GGUF file holds, reading only its header (ADR-280).

    python3 remote_types.py URL [URL ...]

The header is fetched with HTTP range requests that double until it parses; the tensor data is
never downloaded. For each file: the architecture, the tokenizer model, the size, and how many
tensors of each ggml type it holds. Nothing outside the standard library is used.
"""
import http.client
import struct
import sys
import urllib.request

# ggml's type codes at llama.cpp 4a31d3e (ggml/include/ggml.h), by name.
TYPES = {0: "F32", 1: "F16", 2: "Q4_0", 3: "Q4_1", 6: "Q5_0", 7: "Q5_1", 8: "Q8_0", 9: "Q8_1",
         10: "Q2_K", 11: "Q3_K", 12: "Q4_K", 13: "Q5_K", 14: "Q6_K", 15: "Q8_K", 16: "IQ2_XXS",
         17: "IQ2_XS", 18: "IQ3_XXS", 19: "IQ1_S", 20: "IQ4_NL", 21: "IQ3_S", 22: "IQ2_S",
         23: "IQ4_XS", 24: "I8", 25: "I16", 26: "I32", 27: "I64", 28: "F64", 29: "IQ1_M",
         30: "BF16", 34: "TQ1_0", 35: "TQ2_0", 39: "MXFP4", 40: "NVFP4", 41: "Q1_0", 42: "Q2_0",
         43: "F8_E4M3"}
# Bytes of each scalar metadata value type; 8 is a string, 9 an array.
SCALAR = {0: 1, 1: 1, 2: 2, 3: 2, 4: 4, 5: 4, 6: 4, 7: 1, 10: 8, 11: 8, 12: 8}
FIRST_FETCH = 1 << 20


class Short(Exception):
    pass


class Cur:
    def __init__(self, b):
        self.b, self.at = b, 0

    def take(self, n):
        if self.at + n > len(self.b):
            raise Short()
        v = self.b[self.at:self.at + n]
        self.at += n
        return v

    def u32(self):
        return struct.unpack("<I", self.take(4))[0]

    def u64(self):
        return struct.unpack("<Q", self.take(8))[0]

    def text(self):
        return self.take(self.u64()).decode("utf-8", "replace")

    def value(self, t):
        if t == 8:
            return self.text()
        if t == 9:
            et, n = self.u32(), self.u64()
            if et == 8:
                for _ in range(n):
                    self.text()
            else:
                self.take(SCALAR[et] * n)
            return None
        raw = self.take(SCALAR[t])
        return int.from_bytes(raw, "little")


def header(b):
    c = Cur(b)
    if c.take(4) != b"GGUF":
        raise ValueError("not GGUF")
    c.u32()
    n_tensors, n_kv = c.u64(), c.u64()
    kv = {}
    for _ in range(n_kv):
        k = c.text()
        kv[k] = c.value(c.u32())
    types = {}
    for _ in range(n_tensors):
        c.text()
        dims = c.u32()
        for _ in range(dims):
            c.u64()
        t = c.u32()
        c.u64()
        types[t] = types.get(t, 0) + 1
    return kv, types


# Attempts at one range before the run gives up: a CDN can cut a read short.
ATTEMPTS = 4


def fetch(url, n):
    req = urllib.request.Request(url, headers={"Range": f"bytes=0-{n - 1}"})
    for attempt in range(ATTEMPTS):
        try:
            with urllib.request.urlopen(req) as r:
                size = int(r.headers.get("Content-Range", "/0").split("/")[-1] or 0)
                return r.read(), size
        except http.client.IncompleteRead:
            if attempt == ATTEMPTS - 1:
                raise


def main():
    for url in sys.argv[1:]:
        n = FIRST_FETCH
        while True:
            b, size = fetch(url, n)
            try:
                kv, types = header(b)
                break
            except Short:
                n *= 2
        name = url.rsplit("/", 1)[-1]
        mix = ", ".join(f"{TYPES.get(t, f'type{t}')} {c}" for t, c in sorted(types.items()))
        print(f"{name}: arch {kv.get('general.architecture')}, tokenizer "
              f"{kv.get('tokenizer.ggml.model')}, {size} bytes, header {n} bytes read; {mix}")


if __name__ == "__main__":
    main()
