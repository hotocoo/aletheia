#!/usr/bin/env python3
"""Ask an inference engine that serves over TCP (ADR-277) one prompt, and keep the answer.

    scripts/infer-dial.py PORT PROMPT ANSWER_FILE WAIT_SECONDS ATTEMPTS

Dials 127.0.0.1:PORT, sends PROMPT and a line end, and writes everything the machine sends until
it closes to ANSWER_FILE. A forwarded port accepts whether or not the guest listens, so an empty
answer is not an answer: the dial is made again, up to ATTEMPTS times. ANSWER_FILE is written
either way, empty when nothing answered.
"""
import socket
import sys
import time

LOOPBACK = "127.0.0.1"
READ_BYTES = 4096
RETRY_SECONDS = 1


def ask(port: int, prompt: bytes, wait: float) -> bytes:
    data = b""
    try:
        with socket.create_connection((LOOPBACK, port), timeout=wait) as conn:
            conn.settimeout(wait)
            conn.sendall(prompt + b"\n")
            while chunk := conn.recv(READ_BYTES):
                data += chunk
    except OSError as exc:
        print("dialer:", exc, flush=True)
    return data


def main() -> None:
    if len(sys.argv) != 6:
        raise SystemExit(__doc__)
    port, prompt, out = int(sys.argv[1]), sys.argv[2].encode(), sys.argv[3]
    wait, attempts = float(sys.argv[4]), int(sys.argv[5])
    data = b""
    for _ in range(attempts):
        data = ask(port, prompt, wait)
        if data:
            break
        time.sleep(RETRY_SECONDS)
    with open(out, "wb") as f:
        f.write(data)


if __name__ == "__main__":
    main()
