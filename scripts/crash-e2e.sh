#!/usr/bin/env bash
# Pull the plug, many times, on all three CPUs (ADR-183).
#
# The journal's crash consistency is proved on the host by injecting a crash at every recorded
# device operation, and the persistence gates reboot cleanly and read back. Nothing killed a RUNNING
# machine mid-write and looked at what the real virtio-blk device kept. This gate does: on one
# persistent disk image, CRASH_ROUNDS times, it boots the interactive console, checks that the
# namespace mounts and that every object holds exactly ONE complete version (never a torn mixture,
# never a version that was never written), then types a stream of whole-object rewrites and
# removals and SIGKILLs QEMU at a random moment - mid-command, mid-flush, whenever.
#
# Objects are o0..o7; version v of object k reads `v<v>-k<k>-` followed by filler whose length also
# encodes v, so a torn object cannot pass for any real version. An object that was rewritten or
# removed in the crashed round may show either its old or its new state; anything else fails.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if [ -x "$HOME/.cargo/bin/cargo" ]; then export PATH="$HOME/.cargo/bin:$PATH"; fi
command -v python3 >/dev/null 2>&1 || { echo "CRASH-E2E: SKIP (python3 drives the rounds)"; exit 0; }
CRASH_ROUNDS="${CRASH_ROUNDS:-12}"
CRASH_SEED="${CRASH_SEED:-0xc4a54}"
CRASH_TARGETS="${CRASH_TARGETS:-aarch64 riscv64 x86-64}"
want() { case " $CRASH_TARGETS " in *" $1 "*) return 0 ;; esac; return 1; }
fail=0; declare -a RESULTS=()

# ADR-319: a virtio-blk disk that keeps a write is reset. QMP throttles the persistent disk to one
# byte a second, so a commit outlasts the driver's twenty-second budget; the driver must fail that
# command, reset the device, go on reading, refuse to write until the next boot has replayed the
# journal, and that boot must find the object whole.
wedge() {
  local label="$1"; shift
  local q; q="$(mktemp -d)"
  python3 - "$label" "$q/qmp" "$@" <<'PY'
import atexit, json, os, select, socket, subprocess, sys, time
label, path = sys.argv[1:3]
argv = sys.argv[3:] + ["-qmp", f"unix:{path},server=on,wait=off"]
STALL_BPS = 1
OLD, NEW = b"w-before-the-stall", b"w-during-the-stall"
KEPT = b"r-never-read-this-boot"
p = None; buf = bytearray()
# No exit, by a failed check or an exception, leaves a QEMU behind.
atexit.register(lambda: p and p.poll() is None and p.kill())
def fail(why):
    print(f"  FAIL [{label}] wedge: {why}")
    print("    last bytes: " + bytes(buf[-600:]).decode("utf-8", "replace").replace("\n", "\n    | "))
    sys.exit(1)
def pump(t):
    r, _, _ = select.select([p.stdout], [], [], t)
    if r: buf.extend(os.read(p.stdout.fileno(), 65536))
def run(cmd, limit=120):
    mark = len(buf)
    if cmd: p.stdin.write(cmd + b"\r"); p.stdin.flush()
    end = time.time() + limit
    while buf.find(b"aletheia> ", mark + len(cmd)) < 0:
        if p.poll() is not None or time.time() > end: fail(f"`{cmd[:20]!r}` did not answer")
        pump(0.05)
    return bytes(buf[mark + len(cmd):])
def boot():
    global p, buf
    buf = bytearray()
    p = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    # The boot suites print prompts of their own: the console's comes after its banner.
    end = time.time() + 400
    while not (b"interactive console" in buf
               and b"aletheia> " in buf[buf.find(b"interactive console"):]):
        if p.poll() is not None or time.time() > end: fail("the machine never reached its console")
        pump(0.05)
    time.sleep(1); pump(0.2)
def halt():
    p.stdin.write(b"halt\r"); p.stdin.flush()
    try: p.wait(timeout=60)
    except subprocess.TimeoutExpired: p.kill()
def throttle(bps):
    s = socket.socket(socket.AF_UNIX); s.connect(path); f = s.makefile("rw")
    f.readline()
    # Both disks: virtio-mmio hands out its slots from the top, so which drive the console took
    # differs by machine, and the other one is idle there.
    for msg in [{"execute": "qmp_capabilities"}] + [
                {"execute": "block_set_io_throttle", "arguments": {"device": d, "bps": 0,
                 "bps_rd": 0, "bps_wr": bps, "iops": 0, "iops_rd": 0, "iops_wr": 0}}
                for d in ("blk0", "blk1")]:
        f.write(json.dumps(msg) + "\n"); f.flush()
        while True:
            got = json.loads(f.readline())
            if "error" in got: fail(f"QMP refused: {got['error']}")
            if "return" in got: break
    s.close()

# The step before this one leaves its disk damaged on purpose (ADR-312): start from blank ones.
for a in argv:
    if "file=" in a and ",id=blk" in a:
        with open(a.split("file=", 1)[1].split(",")[0], "r+b") as f:
            f.write(bytes(os.fstat(f.fileno()).st_size))
boot()
if b"wrote" not in run(b"write r " + KEPT): fail("the object to read later was not written")
halt()
boot()
if b"wrote" not in run(b"write w " + OLD): fail("the write before the stall failed")
throttle(STALL_BPS)
t0 = time.time()
if b"wrote" in run(b"write w " + NEW): fail("the stalled write was reported as done")
stalled = time.time() - t0
if stalled < 15: fail(f"the write failed after {stalled:.0f} s, before the driver's budget")
throttle(0)
if KEPT not in run(b"cat r"): fail("the disk did not answer a read after the reset")
if b"wrote" in run(b"write w again"): fail("a disk with a write of unknown outcome took another")
halt()
boot()
got = run(b"cat w")
if (OLD in got) == (NEW in got): fail("after reboot the object is neither whole version")
if b"wrote" not in run(b"write w after-reboot"): fail("after reboot the disk still refused writes")
halt()
print(f"    wedge: a write stalled {stalled:.0f} s was failed, the reset disk read on, refused writes until reboot, and the object came back whole")
PY
  local rc=$?; rm -rf "$q"; return $rc
}

rounds() {
  local label="$1"; shift
  python3 - "$label" "$CRASH_SEED" "$CRASH_ROUNDS" "$@" <<'PY'
import atexit, os, random, re, select, signal, subprocess, sys, time
label, seed, rounds = sys.argv[1:4]
argv = sys.argv[4:]
rounds = int(rounds)
rng = random.Random(int(seed, 16) ^ sum(label.encode()))
N = 8
def body(k, v):
    return f"v{v}-k{k}-" + "x" * (20 + (v * 37 + k * 11) % 180)
def parse(text):
    m = re.fullmatch(r"v(\d+)-k(\d+)-(x*)", text)
    if not m: return None
    v, k = int(m.group(1)), int(m.group(2))
    return (k, v) if body(k, v) == text else None
# committed[k] = set of states the object may be in: an int version, or None (absent)
committed = {k: {None} for k in range(N)}
version = 0

def boot():
    p = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    # A failed check exits: no QEMU is left holding the images.
    atexit.register(lambda: p.poll() is None and p.kill())
    return p, bytearray()
def pump(p, buf, t):
    r, _, _ = select.select([p.stdout], [], [], t)
    if r:
        c = os.read(p.stdout.fileno(), 65536)
        if c: buf.extend(c); return True
    return False
def wait_prompt(p, buf, mark, limit):
    end = time.time() + limit
    while buf.find(b"aletheia> ", mark) < 0:
        if p.poll() is not None or time.time() > end: return False
        pump(p, buf, 0.05)
    return True
def run(p, buf, cmd, limit=60):
    mark = len(buf)
    p.stdin.write(cmd + b"\r"); p.stdin.flush()
    end = time.time() + limit
    while True:
        i = buf.find(b"aletheia> ", mark + len(cmd))
        if i >= 0: return bytes(buf[mark:i])
        if p.poll() is not None or time.time() > end: return None
        pump(p, buf, 0.05)
def fail(why, buf=b""):
    print(f"  FAIL [{label}] {why} (seed {seed})")
    print("    last bytes: " + bytes(buf[-500:]).decode("utf-8", "replace").replace("\n", "\n    | "))
    sys.exit(1)

kills = 0; checked = 0; present = 0; t0 = time.time()
for rnd in range(rounds + 1):
    p, buf = boot()
    if not wait_prompt(p, buf, 0, 400):
        fail(f"round {rnd}: the machine never reached its prompt after the crash", buf)
    if b"no usable namespace" in buf or b"FATAL" in buf:
        fail(f"round {rnd}: the namespace did not mount after the crash", buf)
    time.sleep(1)
    while pump(p, buf, 0.2): pass
    # Verify every object against what may legally be on the disk.
    listing = run(p, buf, b"ls")
    if listing is None: fail(f"round {rnd}: `ls` did not answer", buf)
    now = {}
    for k in range(N):
        out = run(p, buf, b"cat o%d" % k)
        if out is None: fail(f"round {rnd}: `cat o{k}` did not answer", buf)
        text = out.decode("utf-8", "replace").split("\r\n", 1)[-1].strip()
        if "no such object" in text or text == "":
            state = None
        else:
            got = parse(text.splitlines()[0].strip() if text else "")
            if got is None or got[0] != k:
                fail(f"round {rnd}: o{k} holds a TORN or foreign value: {text[:120]!r}", buf)
            state = got[1]
        if state not in committed[k]:
            fail(f"round {rnd}: o{k} is {state!r}, but only {sorted(committed[k], key=str)} were legal", buf)
        now[k] = state
        checked += 1
        present += state is not None
    committed = {k: {now[k]} for k in range(N)}
    if rnd == rounds:
        p.stdin.write(b"halt\r"); p.stdin.flush()
        try: p.wait(timeout=60)
        except subprocess.TimeoutExpired: p.kill()
        break
    # A stream of mutations, killed at a random moment. Every issued mutation widens the set of
    # legal states for its object until its answer is seen.
    deadline = time.time() + rng.uniform(0.2, 6.0)
    killed = False
    while not killed:
        k = rng.randrange(N)
        if rng.randrange(5) == 0:
            cmd, new = b"rm o%d" % k, None
        else:
            version += 1
            cmd, new = b"write o%d %s" % (k, body(k, version).encode()), version
        committed[k].add(new)
        mark = len(buf)
        p.stdin.write(cmd + b"\r"); p.stdin.flush()
        while buf.find(b"aletheia> ", mark + len(cmd)) < 0:
            if time.time() > deadline:
                p.send_signal(signal.SIGKILL); p.wait(); killed = True; kills += 1
                break
            if p.poll() is not None: fail(f"round {rnd}: the machine died on its own", buf)
            pump(p, buf, 0.01)
        else:
            # Answered: the object is now exactly the new state (or unchanged, if refused).
            out = bytes(buf[mark:]).decode("utf-8", "replace")
            if ("wrote" in out or "removed" in out):
                committed[k] = {new}
            else:
                committed[k].discard(new) if len(committed[k]) > 1 else None
print(f"    {kills} crashes, {version} versions issued, {checked} object checks ({present} found present), every object whole and legal after every crash ({time.time() - t0:.0f} s)")
if present == 0:
    fail("no object was ever found present - the check proved nothing")

# More objects than one directory block's 63 (ADR-329), and the plug pulled while it holds them.
MANY = 70
p, buf = boot()
if not wait_prompt(p, buf, 0, 400):
    fail("directory: the machine never reached its prompt", buf)
time.sleep(1)
while pump(p, buf, 0.2): pass
for i in range(MANY):
    if b"wrote" not in (run(p, buf, b"write g%d value-%d-end" % (i, i)) or b""):
        fail(f"directory: g{i} was not written", buf)
p.stdin.write(b"write g%d value-%d-end\r" % (MANY, MANY)); p.stdin.flush()
time.sleep(rng.uniform(0.0, 0.3))
p.send_signal(signal.SIGKILL); p.wait()
p, buf = boot()
if not wait_prompt(p, buf, 0, 400):
    fail("directory: no prompt after the crash", buf)
time.sleep(1)
while pump(p, buf, 0.2): pass
for i in range(MANY + 1):
    out = run(p, buf, b"cat g%d" % i)
    if out is None or (b"value-%d-end" % i not in out and not (i == MANY and b"no such object" in out)):
        fail(f"directory: g{i} is not whole after the crash", buf)
if b"fsck: clean" not in (run(p, buf, b"fsck") or b""):
    fail("directory: the grown namespace is not clean", buf)
p.send_signal(signal.SIGKILL); p.wait()
print(f"    directory: {MANY + N} objects and more, each whole after the plug was pulled; fsck clean")

# The machine's records and the header keep a second copy (ADR-312), on the disk the rounds left.
BLOCK, SLOT, DIR = 4096, 64, 65
PASSWORD = b"Sesame-42"
images = [a.split("file=", 1)[1].split(",")[0] for a in argv if "file=" in a and ",id=blk" in a]
def directory(f):
    # The block numbers of the directory (ADR-329): the first, then those its header names.
    f.seek(DIR * BLOCK); head = f.read(40)
    return [DIR] + [b for b in (int.from_bytes(head[at:at + 8], "little") for at in (16, 24, 32)) if b]
def find(f, name):
    # The offset on the disk of the entry called `name`.
    for block in directory(f):
        f.seek(block * BLOCK); d = f.read(BLOCK)
        for i in range(SLOT, BLOCK, SLOT):
            if d[i:i + 40].rstrip(b"\0") == name:
                return block * BLOCK + i
def persistent():
    # Which image the machine took as its persistent one differs by bus: the one holding the record.
    for path in images:
        with open(path, "rb") as f:
            if find(f, b"o0") is not None or find(f, b".users") is not None:
                return path
    fail("records: no image holds the account record")
def rot(names, header=False):
    with open(disk, "r+b") as f:
        f.write(bytes(BLOCK))  # no commit record left to replay over the damage
        for name in names:
            f.seek(find(f, name) + 40)
            data = int.from_bytes(f.read(8), "little") * BLOCK
            f.seek(data); byte = f.read(1)[0]; f.seek(data); f.write(bytes([byte ^ 0x40]))
        if header:
            f.seek(DIR * BLOCK); byte = f.read(1)[0]; f.seek(DIR * BLOCK); f.write(bytes([byte ^ 0xff]))
def say(p, buf, line, want, limit=90):
    mark = len(buf)
    p.stdin.write(line + b"\r"); p.stdin.flush()
    end = time.time() + limit
    while buf.find(want, mark) < 0:
        if p.poll() is not None or time.time() > end:
            fail(f"records: no {want!r} after {line!r}", buf)
        pump(p, buf, 0.05)
def session(steps):
    p, buf = boot()
    if not wait_prompt(p, buf, 0, 400):
        fail("records: the machine never reached its prompt", buf)
    time.sleep(1)
    while pump(p, buf, 0.2): pass
    for line, want in steps:
        say(p, buf, line, want)
    p.send_signal(signal.SIGKILL); p.wait()
    return bytes(buf)
session([(b"rm g0", b"removed"), (b"passwd ada", b"password"), (PASSWORD, b"confirm"), (PASSWORD, b"passwd: ada set")])
disk = persistent()
with open(disk, "rb") as f:
    if find(f, b".users") // BLOCK == find(f, b"/users") // BLOCK:
        fail("records: the record and its copy share a directory block")
rot([b".users"], header=True)
log = session([(b"login ada", b"password"), (PASSWORD, b"welcome, ada (admin)"),
               # The damaged record's old block frees nothing until the repair takes and erases it.
               (b"fsck", b"marked used, owned by no object"), (b"fsck-repair", b"fsck: repaired"),
               (b"fsck", b"fsck: clean")])
if b"this console is locked" not in log:
    fail("records: the restored machine did not start locked", log)
rot([b".users", b"/users"])
log = session([(b"login ada", b"password"), (PASSWORD, b"do not match"),
               (b"ls", b"this console is locked")])
if b"welcome" in log:
    fail("records: a machine with both copies damaged was opened", log)
# Both header copies lost: the machine must not take its disk for a blank one and format it.
rot([], header=True)
with open(disk, "r+b") as f:
    at = (DIR + 1) * BLOCK + BLOCK - 64
    f.seek(at); byte = f.read(1)[0]; f.seek(at); f.write(bytes([byte ^ 0xff]))
p, buf = boot()
end = time.time() + 400
while b"Fs(Corrupt)" not in buf:
    if time.time() > end or (not pump(p, buf, 0.05) and p.poll() is not None):
        fail("records: no refusal to mount a disk with both header copies lost", buf)
p.send_signal(signal.SIGKILL); p.wait()
with open(disk, "rb") as f:
    kept = find(f, b".users")
if b"formatting a fresh one" in buf or kept is None:
    fail("records: a damaged disk was formatted", buf)
print("    records: a damaged account record and header were restored from their copies; "
      "with both copies damaged the console stayed locked; "
      "with the header lost nothing was formatted")
PY
  local rc=$?; [ "$rc" -eq 0 ] || return "$rc"
  wedge "$label" "$@"
}

mmio_leg() {
  local label="$1" dir="$2" triple="$3" bin="$4"; shift 4
  echo "==> $label: building WITH the interactive console"
  ( cd "$ROOT/$dir" && cargo build -q --features interactive ) || { echo "  FAIL [$label] build"; return 1; }
  local s="$ROOT/$dir/target/crash-scratch.img" d="$ROOT/$dir/target/crash-persist.img"
  dd if=/dev/zero of="$s" bs=1048576 count=1 2>/dev/null
  dd if=/dev/zero of="$d" bs=1048576 count=1 2>/dev/null
  rounds "$label" "$@" -kernel "$ROOT/$dir/target/$triple/debug/$bin" \
    -global virtio-mmio.force-legacy=false -device virtio-rng-device \
    -drive "if=none,format=raw,file=$s,id=blk0" -device virtio-blk-device,drive=blk0 \
    -drive "if=none,format=raw,file=$d,id=blk1" -device virtio-blk-device,drive=blk1
}
x86_leg() {
  local code="" vars=""
  for c in "${OVMF_CODE:-}" /opt/homebrew/share/qemu/edk2-x86_64-code.fd \
      /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd /usr/share/edk2/x64/OVMF_CODE.4m.fd; do
    [ -n "$c" ] && [ -f "$c" ] && { code="$c"; break; }
  done
  for v in "${OVMF_VARS:-}" /opt/homebrew/share/qemu/edk2-i386-vars.fd \
      /usr/share/OVMF/OVMF_VARS_4M.fd /usr/share/OVMF/OVMF_VARS.fd /usr/share/edk2/x64/OVMF_VARS.4m.fd; do
    [ -n "$v" ] && [ -f "$v" ] && { vars="$v"; break; }
  done
  if ! command -v qemu-system-x86_64 >/dev/null 2>&1 || ! command -v mformat >/dev/null 2>&1 \
      || [ -z "$code" ] || [ -z "$vars" ]; then
    echo "  x86-64 leg unavailable (needs qemu-system-x86_64 + mtools + OVMF) — SKIPPED (never a silent pass)"; return 2
  fi
  echo "==> x86-64: building the UEFI image WITH the interactive console"
  local img="$ROOT/kernel-x86_64/build/aletheia-x86_64-interactive.img"
  CARGO_FEATURES=interactive IMG="$img" bash "$ROOT/kernel-x86_64/scripts/build-image-linux.sh" >/dev/null \
    || { echo "  FAIL [x86-64] build"; return 1; }
  local w; w="$(mktemp -d)"; cp "$vars" "$w/vars.fd"
  dd if=/dev/zero of="$w/s.img" bs=1048576 count=1 2>/dev/null
  dd if=/dev/zero of="$w/p.img" bs=1048576 count=1 2>/dev/null
  rounds "x86-64" qemu-system-x86_64 -machine q35 -m 256 -smp 4 -cpu qemu64,+smep \
    -display none -serial stdio -monitor none \
    -drive "if=pflash,format=raw,unit=0,file=$code,readonly=on" \
    -drive "if=pflash,format=raw,unit=1,file=$w/vars.fd" \
    -drive "if=none,id=boot,format=raw,file=$img" -device ide-hd,drive=boot,bus=ide.0,bootindex=0 \
    -drive "if=none,format=raw,file=$w/s.img,id=blk0" -device virtio-blk-pci,drive=blk0 \
    -drive "if=none,format=raw,file=$w/p.img,id=blk1" -device virtio-blk-pci,drive=blk1 \
    -device virtio-rng-pci,disable-legacy=on \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 -no-reboot
  local rc=$?; rm -rf "$w"; return $rc
}

if want aarch64; then
  mmio_leg aarch64 kernel aarch64-unknown-none-softfloat aletheia-kernel \
    qemu-system-aarch64 -machine virt,gic-version=2 -cpu cortex-a72 -smp 4 -m 128M \
    -display none -serial stdio -monitor none -semihosting-config enable=on,target=native
  rc=$?; [ "$rc" -eq 0 ] || fail=1; RESULTS+=("aarch64 : $([ "$rc" -eq 0 ] && echo PASS || echo FAIL)")
fi
if want riscv64; then
  mmio_leg riscv64 kernel-riscv64 riscv64gc-unknown-none-elf aletheia-kernel-riscv64 \
    qemu-system-riscv64 -machine virt -cpu rv64 -smp 4 -m 128M -display none -serial stdio -monitor none -bios default
  rc=$?; [ "$rc" -eq 0 ] || fail=1; RESULTS+=("riscv64 : $([ "$rc" -eq 0 ] && echo PASS || echo FAIL)")
fi
if want x86-64; then x86_leg; rc=$?; else rc=2; fi
case "$rc" in 0) RESULTS+=("x86-64  : PASS") ;; 2) RESULTS+=("x86-64  : SKIP") ;; *) fail=1; RESULTS+=("x86-64  : FAIL") ;; esac
for r in "${RESULTS[@]}"; do echo "  $r"; done
if [ "$fail" -eq 0 ]; then
  echo "CRASH-E2E: PASS — after every pulled plug the namespace mounted and every object held one whole, legal version"
  exit 0
fi
echo "CRASH-E2E: FAIL"
exit 1
