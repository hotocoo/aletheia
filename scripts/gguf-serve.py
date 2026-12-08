#!/usr/bin/env python3
"""Write a copy of a GGUF model that asks to be served over the network (ADR-277).

    scripts/gguf-serve.py MODEL.gguf SERVED.gguf PORT

A machine booted with a model on its first volume is an inference engine on its serial line
(ADR-274). It opens a network port only if the MODEL says so, in one metadata key:

    aletheia.serve.port = PORT        (u32, 1..65535)

This script adds that key. Nothing else in the file changes: the other keys, the tensor
directory and every weight are copied byte for byte, and the data section is re-padded to the
file's own alignment. A model that already carries the key is refused, not edited twice.

`--as-string` writes the port as a GGUF string instead. That is a WRONG file on purpose: the
gate uses it to prove that a key that is not a port is refused by name and opens nothing.
"""
import struct
import sys

MAGIC = b"GGUF"
VERSION = 3
KEY = b"aletheia.serve.port"
DEFAULT_ALIGNMENT = 32
T_U32, T_STRING, T_ARRAY = 4, 8, 9
SCALAR_WIDTH = {0: 1, 1: 1, 2: 2, 3: 2, 4: 4, 5: 4, 6: 4, 7: 1, 10: 8, 11: 8, 12: 8}


class Reader:
    def __init__(self, data: bytes) -> None:
        self.data = data
        self.at = 0

    def take(self, n: int) -> bytes:
        if self.at + n > len(self.data):
            raise SystemExit("not a whole GGUF file: it ends inside its header")
        out = self.data[self.at:self.at + n]
        self.at += n
        return out

    def u32(self) -> int:
        return struct.unpack("<I", self.take(4))[0]

    def u64(self) -> int:
        return struct.unpack("<Q", self.take(8))[0]

    def string(self) -> bytes:
        return self.take(self.u64())

    def skip_value(self, kind: int) -> None:
        if kind == T_STRING:
            self.string()
        elif kind == T_ARRAY:
            element, count = self.u32(), self.u64()
            if element == T_STRING:
                for _ in range(count):
                    self.string()
            elif element in SCALAR_WIDTH:
                self.take(count * SCALAR_WIDTH[element])
            else:
                raise SystemExit(f"unsupported array element type {element}")
        elif kind in SCALAR_WIDTH:
            self.take(SCALAR_WIDTH[kind])
        else:
            raise SystemExit(f"unsupported metadata type {kind}")


def serve_key(port: int, as_string: bool) -> bytes:
    head = struct.pack("<Q", len(KEY)) + KEY
    if as_string:
        text = str(port).encode()
        return head + struct.pack("<IQ", T_STRING, len(text)) + text
    return head + struct.pack("<II", T_U32, port)


def main() -> None:
    args = [a for a in sys.argv[1:] if a != "--as-string"]
    as_string = "--as-string" in sys.argv[1:]
    if len(args) != 3:
        raise SystemExit(__doc__)
    source, target, port = args[0], args[1], int(args[2])
    if not 1 <= port <= 65535:
        raise SystemExit("PORT is 1..65535")
    with open(source, "rb") as f:
        data = f.read()

    r = Reader(data)
    if r.take(4) != MAGIC or r.u32() != VERSION:
        raise SystemExit("not a GGUF version 3 file")
    tensors, keys = r.u64(), r.u64()
    alignment = DEFAULT_ALIGNMENT
    for _ in range(keys):
        key, kind = r.string(), r.u32()
        if key == KEY:
            raise SystemExit("this model already carries aletheia.serve.port")
        if key == b"general.alignment" and kind == T_U32:
            alignment = r.u32()
        else:
            r.skip_value(kind)
    keys_end = r.at
    for _ in range(tensors):
        r.string()
        r.take(8 * r.u32())
        r.take(4 + 8)
    directory_end = r.at
    data_start = -(-directory_end // alignment) * alignment

    added = serve_key(port, as_string)
    header = (
        data[:16]
        + struct.pack("<Q", keys + 1)
        + data[24:keys_end]
        + added
        + data[keys_end:directory_end]
    )
    padding = -len(header) % alignment
    with open(target, "wb") as f:
        f.write(header + bytes(padding) + data[data_start:])


if __name__ == "__main__":
    main()
