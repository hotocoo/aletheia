#!/usr/bin/env bash
# The VMware release package (REQ-REL-001): every stable version ships a build a person can open
# in VMware Fusion/Workstation, and the package is VERIFIED by booting it before it is published.
#
#   .efi (release, two feature sets)  ->  GPT/ESP raw images (mkesp.py, deterministic)
#   ->  VMware VMDK (qemu-img)  ->  .vmx configs + README + SHA256SUMS  ->  one zip + its .sha256
#   ->  the packaged SELFTEST disk is BOOTED under QEMU+OVMF from the VMDK itself and must print
#       `[e2e] PASS` and exit 33; the packaged INTERACTIVE disk must reach its console prompt.
#
# Two disks, on purpose. `aletheia-x86_64-selftest.vmdk` boots, proves every invariant suite on
# the boot log (serial0 -> aletheia-serial.log) and halts: it is the machine's own proof that the
# artifact you downloaded is the artifact the gates passed. `aletheia-x86_64.vmdk` is the OS you
# sit in front of: the same kernel with the interactive console (and, with virtio-input devices,
# the live desktop) — it stays up.
#
# A third machine, not a third boot disk (ADR-278). `aletheia-x86_64-infer.vmx` boots the
# interactive disk with `aletheia-model.vmdk` beside it: a small real language model that asks,
# in its own metadata, to be served on TCP port 7777 (ADR-277). A machine that finds a model on a
# disk starts no operating system; it serves the model. A VMware serial port is a file nobody can
# type into, so the port is the only way to ask that machine anything - and it has no
# authentication. That is why it is a separate, plainly named .vmx and not a disk added to the
# other two. The packaged pair is booted here as well, and must answer a client on this host with
# the digest the host tests pin.
#
# Usage: scripts/release-vmware.sh [--version vX.Y.Z|dev] [--out DIR] [--no-verify]
#   --version   defaults to the exact tag on HEAD, else `dev` (a package that is not a release).
#   --out       defaults to dist/
#   --no-verify skips the QEMU boot of the packaged disks (CI never passes this; a host without
#               QEMU/OVMF gets a loud SKIP of the verify step, never a silent one).
#
# Portable: python3 (mkesp.py + deterministic ZIP/VMDK helpers are stdlib-only), qemu-img, the Rust
# nightly via the rustup shim.
# No hdiutil, no mtools, no root. Exit 0 = the package exists AND (unless skipped) booted.
set -euo pipefail

# Honor the per-crate nightly toolchain via the rustup shim (a Homebrew/system cargo earlier in
# PATH ignores rust-toolchain.toml and fails cross-compilation with E0463).
if [ -x "$HOME/.cargo/bin/cargo" ]; then export PATH="$HOME/.cargo/bin:$PATH"; fi

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
X86="$ROOT/kernel-x86_64"
BUILD="$X86/build"
VERSION=""
OUT="$ROOT/dist"
VERIFY=1
while [ $# -gt 0 ]; do
  case "$1" in
    --version) VERSION="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --no-verify) VERIFY=0; shift ;;
    -h|--help) sed -n '2,24p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1"; exit 2 ;;
  esac
done
if [ -z "$VERSION" ]; then
  VERSION="$(git -C "$ROOT" describe --tags --exact-match 2>/dev/null || echo dev)"
fi
case "$VERSION" in
  dev|v[0-9]*.[0-9]*.[0-9]*) ;;
  *) echo "FAIL: --version must be dev or vX.Y.Z (got '$VERSION')"; echo "RELEASE-VMWARE: FAIL"; exit 2 ;;
esac

hr() { printf '========================================================================\n'; }
fail() { echo "FAIL: $*"; echo "RELEASE-VMWARE: FAIL"; exit 1; }

PY="$(command -v python3 || command -v python || true)"
[ -n "$PY" ] || fail "python3 is required (mkesp.py)"
command -v qemu-img >/dev/null 2>&1 || fail "qemu-img is required (raw -> VMDK)"
SHA() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }

NAME="aletheia-$VERSION-x86_64-vmware"
STAGE="$OUT/$NAME"
rm -rf "$STAGE" "$OUT/$NAME.zip" "$OUT/$NAME.zip.sha256"
mkdir -p "$STAGE" "$BUILD"

hr; echo "==> [1/6] build the release kernels (x86_64-unknown-uefi): selftest + interactive"; hr
EFI_OUT="$X86/target/x86_64-unknown-uefi/release/aletheia-kernel-x86_64.efi"
( cd "$X86" && cargo build --release ) || fail "selftest kernel build"
cp "$EFI_OUT" "$BUILD/release-selftest.efi"
( cd "$X86" && cargo build --release --features interactive ) || fail "interactive kernel build"
cp "$EFI_OUT" "$BUILD/release-interactive.efi"

hr; echo "==> [2/6] write the GPT/ESP disk images (deterministic, mkesp.py)"; hr
"$PY" "$X86/scripts/mkesp.py" --efi "$BUILD/release-selftest.efi" --out "$BUILD/release-selftest.img" >/dev/null \
  || fail "selftest image"
"$PY" "$X86/scripts/mkesp.py" --efi "$BUILD/release-interactive.efi" --out "$BUILD/release-interactive.img" >/dev/null \
  || fail "interactive image"

# The model disk (ADR-278): the tree's model with the one key that asks for a port, at the start
# of a disk padded to whole mebibytes. Nothing here depends on the clock or the host.
MODEL="$ROOT/kernel-core/models/stories260K.gguf"
MODEL_PORT=7777
"$PY" "$ROOT/scripts/gguf-serve.py" "$MODEL" "$BUILD/release-model.gguf" "$MODEL_PORT" || fail "model that asks to be served"
dd if="$BUILD/release-model.gguf" of="$BUILD/release-model.img" bs=1048576 conv=sync 2>/dev/null || fail "model image"

hr; echo "==> [3/6] convert raw -> VMware VMDK (then normalize generated identity)"; hr
qemu-img convert -f raw -O vmdk "$BUILD/release-selftest.img" "$STAGE/aletheia-x86_64-selftest.vmdk" \
  || fail "selftest vmdk"
qemu-img convert -f raw -O vmdk "$BUILD/release-interactive.img" "$STAGE/aletheia-x86_64.vmdk" \
  || fail "interactive vmdk"
"$PY" "$ROOT/scripts/normalize-vmdk.py" --vmdk "$STAGE/aletheia-x86_64-selftest.vmdk" \
  --seed "$BUILD/release-selftest.img" || fail "normalize selftest vmdk"
"$PY" "$ROOT/scripts/normalize-vmdk.py" --vmdk "$STAGE/aletheia-x86_64.vmdk" \
  --seed "$BUILD/release-interactive.img" || fail "normalize interactive vmdk"
qemu-img convert -f raw -O vmdk "$BUILD/release-model.img" "$STAGE/aletheia-model.vmdk" || fail "model vmdk"
"$PY" "$ROOT/scripts/normalize-vmdk.py" --vmdk "$STAGE/aletheia-model.vmdk" \
  --seed "$BUILD/release-model.img" || fail "normalize model vmdk"
qemu-img compare -q -f raw -F vmdk "$BUILD/release-model.img" "$STAGE/aletheia-model.vmdk" \
  || fail "the normalized model VMDK no longer holds its image"
# The normalizer must not have moved a grain: each VMDK must still read back as EXACTLY the raw
# image it was converted from. A VMDK that fails this is a disk OVMF finds nothing on (ADR-152).
"$PY" "$ROOT/scripts/normalize-vmdk.py" --self-test "$STAGE/aletheia-x86_64-selftest.vmdk" \
  || fail "the VMDK normalizer's own self-test"
qemu-img compare -q -f raw -F vmdk "$BUILD/release-selftest.img" "$STAGE/aletheia-x86_64-selftest.vmdk" \
  || fail "the normalized selftest VMDK no longer holds its image"
qemu-img compare -q -f raw -F vmdk "$BUILD/release-interactive.img" "$STAGE/aletheia-x86_64.vmdk" \
  || fail "the normalized interactive VMDK no longer holds its image"
echo "  PASS: both VMDKs read back as the raw images they were converted from"

hr; echo "==> [4/6] VMware configs, README, checksums"; hr
vmx() { # $1 = vmdk file name, $2 = display name, $3 = serial log name, $4 = out file
  sed -e "s#^sata0:0.fileName = .*#sata0:0.fileName = \"$1\"#" \
      -e "s#^displayName = .*#displayName = \"$2\"#" \
      -e "s#^serial0.fileName = .*#serial0.fileName = \"$3\"#" \
      "$X86/aletheia-x86_64.vmx" > "$4"
}
vmx "aletheia-x86_64.vmdk" "Aletheia $VERSION x86-64 (interactive console)" "aletheia-serial.log" \
    "$STAGE/aletheia-x86_64.vmx"
vmx "aletheia-x86_64-selftest.vmdk" "Aletheia $VERSION x86-64 (selftest: boots, proves, halts)" \
    "aletheia-selftest-serial.log" "$STAGE/aletheia-x86_64-selftest.vmx"
# The inference machine: the interactive disk boots it, the model disk beside it is what it finds.
vmx "aletheia-x86_64.vmdk" "Aletheia $VERSION x86-64 (inference engine: OPENS TCP $MODEL_PORT, NO AUTHENTICATION)" \
    "aletheia-infer-serial.log" "$STAGE/aletheia-x86_64-infer.vmx"
cat >> "$STAGE/aletheia-x86_64-infer.vmx" <<VMX

# --- the model (ADR-278): a second SATA disk that starts with a GGUF model. The machine serves
# it instead of starting an operating system, on the TCP port the model asks for (ADR-277). ---
sata0:1.present = "TRUE"
sata0:1.deviceType = "disk"
sata0:1.fileName = "aletheia-model.vmdk"
VMX
GIT_SHA="$(git -C "$ROOT" rev-parse --short=12 HEAD 2>/dev/null || echo unknown)"
cat > "$STAGE/README.txt" <<EOF
Aletheia $VERSION — x86-64 VMware package (built from $GIT_SHA)

Two UEFI disks and one model disk for x86-64 hosts, ready for VMware Workstation / Fusion (firmware = EFI, never
legacy BIOS). x86-64 ONLY: there is no arm64 VMware image — VMware Fusion on Apple Silicon runs
arm64 guests and cannot boot these disks; Aletheia's aarch64 kernel targets QEMU's virt machine
(docs/BOOT.md).

  aletheia-x86_64.vmx / aletheia-x86_64.vmdk
      The OS you sit in front of: Aletheia boots as its own kernel, runs its boot invariants,
      then opens the interactive console (type \`help\`). Serial port 1 is written to
      aletheia-serial.log next to the .vmx — that file is the machine-checkable boot log.

  aletheia-x86_64-selftest.vmx / aletheia-x86_64-selftest.vmdk
      The proof disk: boots, proves every invariant suite on the boot log, prints
      \`[e2e] PASS\`, halts. Open it once to see the artifact prove itself on YOUR machine.

  aletheia-x86_64-infer.vmx / aletheia-model.vmdk     ** OPENS A TCP PORT, NO AUTHENTICATION **
      The machine as an inference engine (ADR-274, ADR-277, ADR-278). It boots the interactive
      disk, finds a language model on its second disk, starts NO operating system and serves the
      model on TCP port $MODEL_PORT of the address VMware's NAT leases it. Read that address from
      the \`[infer] SERVING on ...\` line in aletheia-infer-serial.log, then from this host:
          printf 'Once upon a time\\n' | nc ADDRESS $MODEL_PORT
      Anyone who can reach that port can make this machine compute and read the answer: there
      is no authentication and no encryption. VMware's NAT reaches it from this host and from
      other machines on the same NAT, not from your LAN; do not bridge it to a network you do
      not trust. The other two machines carry no model disk and open no port.
      The model is karpathy's TinyStories 260K (MIT), 1.2 MB, in the GGUF conversion ggml-org
      publishes: a toy that writes children's stories, chosen because it is small enough to
      ship. The machine takes no keyboard input in this mode; the screen stays on the boot log.
      NOT run under VMware before publishing: what was booted is QEMU with these two disks.

Open the .vmx in VMware (File > Open). All three VMs are configured with 256 MiB, 1 vCPU, UEFI
firmware, a SATA disk, a serial port to a file, and an Intel e1000 on VMware NAT: the boot takes a
DHCP lease and the console uses it (net, resolve, fetch, and tls keyed by the CPU RDRAND; ADR-235, ADR-236). To capture more, add devices
in VMware — a virtio input keyboard/tablet is what the live desktop rung (ADR-080) drives
under QEMU; VMware exposes PS/2, which reaches the console.

Integrity: SHA256SUMS lists every file here; the zip's own digest is beside it on the
release page. The images are DETERMINISTIC for a given kernel (mkesp.py derives every GUID
and timestamp from the payload), so a rebuild of the same commit yields the same bytes.

What this is and is not: see docs/MATURITY.md in the repository — it grades every subsystem
and states plainly what is proved, implemented, or only architected. A stable version tag
means the gates in .github/workflows/ci.yml passed on this commit, and that this package
booted under QEMU+OVMF from these very VMDKs before it was published.

https://github.com/hotocoo/aletheia
EOF

hr; echo "==> [5/6] verify the PACKAGED disks boot (QEMU + OVMF, from the VMDKs themselves)"; hr
verify_skip=0
OVMF_CODE_PATH=""
for c in "${OVMF_CODE:-}" /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd \
         /opt/homebrew/share/qemu/edk2-x86_64-code.fd /usr/share/edk2/x64/OVMF_CODE.4m.fd; do
  [ -n "$c" ] && [ -f "$c" ] && { OVMF_CODE_PATH="$c"; break; }
done
OVMF_VARS_PATH=""
for v in "${OVMF_VARS:-}" /usr/share/OVMF/OVMF_VARS_4M.fd /usr/share/OVMF/OVMF_VARS.fd \
         /opt/homebrew/share/qemu/edk2-i386-vars.fd /usr/share/edk2/x64/OVMF_VARS.4m.fd; do
  [ -n "$v" ] && [ -f "$v" ] && { OVMF_VARS_PATH="$v"; break; }
done
if [ "$VERIFY" -eq 0 ]; then
  echo "SKIP: verify step disabled by --no-verify (the package is UNVERIFIED)"; verify_skip=1
elif ! command -v qemu-system-x86_64 >/dev/null 2>&1 || [ -z "$OVMF_CODE_PATH" ] || [ -z "$OVMF_VARS_PATH" ]; then
  echo "SKIP: verify needs qemu-system-x86_64 + OVMF (the package is UNVERIFIED on this host)"; verify_skip=1
fi
# A published release must have booted: the release job sets REQUIRE_VERIFY=1, so a runner that
# lost QEMU or OVMF fails instead of uploading an unbooted package under a stable tag.
if [ "$verify_skip" -eq 1 ]; then
  if [ "${REQUIRE_VERIFY:-0}" = 1 ]; then fail "REQUIRE_VERIFY=1 but the packaged disks were not booted"; fi
else
  VARS="$BUILD/release-verify-vars.fd"
  # Launch one packaged disk in the background; the caller decides how long to let it run. The
  # serial log is removed HERE, in the foreground, before QEMU starts: a stale log from an earlier
  # run once satisfied the prompt poll below before the fresh boot had written a byte, and the
  # poll then killed a machine that was three seconds from its prompt. QPID is the QEMU pid — the
  # only thing ever killed, by pid, never by pattern.
  # The NIC mirrors the .vmx: an Intel e1000 on a NAT with DHCP (ADR-235). Without `-nic`, q35
  # would add an e1000e, which no Aletheia driver claims.
  # NIC is the network option, so the inference machine can forward a port to the same e1000;
  # arguments after the log are appended, and a later -cpu overrides the earlier one.
  NIC="user,model=e1000"
  launch_vmdk() { # $1 = vmdk, $2 = serial log, rest = more QEMU arguments
    local disk="$1" log="$2"; shift 2
    cp "$OVMF_VARS_PATH" "$VARS"
    rm -f "$log"
    qemu-system-x86_64 -machine q35 -m 256 -smp 4 -cpu qemu64,+smep \
      -drive if=pflash,format=raw,unit=0,file="$OVMF_CODE_PATH",readonly=on \
      -drive if=pflash,format=raw,unit=1,file="$VARS" \
      -drive if=none,id=boot,format=vmdk,file="$disk" -device ide-hd,drive=boot,bus=ide.0,bootindex=0 \
      -nic "$NIC" \
      -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
      -serial file:"$log" -display none -no-reboot "$@" &
    QPID=$!
  }
  SLOG="$BUILD/release-verify-selftest.log"
  launch_vmdk "$STAGE/aletheia-x86_64-selftest.vmdk" "$SLOG"
  ( sleep 240; kill -9 "$QPID" 2>/dev/null ) & WPID=$!
  set +e; wait "$QPID" 2>/dev/null; RC=$?; set -e
  # The watchdog may already have fired (and so already be gone): a failed kill here must not end
  # the script under `set -e` before the diagnosis below is printed - that silence is exactly how
  # a 240-second hang on the runner once reported nothing but "exit code 1". The watchdog's own
  # `sleep` child is killed too, so it cannot hold the caller's pipe open after we are done.
  pkill -P "$WPID" 2>/dev/null || true
  kill "$WPID" 2>/dev/null || true
  wait "$WPID" 2>/dev/null || true
  echo "selftest disk: QEMU exit code $RC (expect 33; 137 means the 240s watchdog killed a machine that never finished)"
  if [ "$RC" -ne 33 ]; then
    echo "--- last 60 lines of the packaged selftest serial log ---"
    tail -60 "$SLOG" 2>/dev/null || echo "(no serial output was written)"
    echo "--- end of serial log ---"
    fail "the packaged selftest disk did not exit 33"
  fi
  grep -q '\[e2e\] PASS' "$SLOG" || fail "the packaged selftest disk did not print [e2e] PASS"
  echo "  PASS: the packaged selftest VMDK boots and proves its suites ([e2e] PASS, exit 33)"
  ILOG="$BUILD/release-verify-interactive.log"
  # The interactive disk stays up: poll its serial log for the prompt, then stop the machine.
  launch_vmdk "$STAGE/aletheia-x86_64.vmdk" "$ILOG"
  waited=0
  while ! grep -q 'aletheia> ' "$ILOG" 2>/dev/null; do
    sleep 1; waited=$((waited + 1))
    [ "$waited" -ge 240 ] && break
    kill -0 "$QPID" 2>/dev/null || break
  done
  kill -9 "$QPID" 2>/dev/null || true
  wait "$QPID" 2>/dev/null || true
  grep -q 'Aletheia interactive console' "$ILOG" || { tail -20 "$ILOG" 2>/dev/null; fail "the packaged interactive disk never opened its console"; }
  grep -q 'aletheia> ' "$ILOG" || fail "the packaged interactive disk never printed a prompt"
  echo "  PASS: the packaged interactive VMDK boots to its console prompt (${waited}s)"
  # The inference machine (ADR-278): the packaged interactive disk with the packaged model disk
  # beside it, as the .vmx attaches them. It must serve a client on this host the answer the host
  # tests pin, by digest. The prompt and the digest are read from the test, never restated here.
  TESTS="$ROOT/kernel-core/tests/infer.rs"
  PROMPT="$(sed -n 's/^const SERIAL_PROMPT: &str = "\(.*\)";$/\1/p' "$TESTS")"
  DIGEST="$(sed -n 's/^const SERIAL_DIGEST: &str = "\([0-9a-f]*\)";$/\1/p' "$TESTS")"
  [ -n "$PROMPT" ] && [ "${#DIGEST}" -eq 64 ] || fail "no pinned prompt and digest in $TESTS"
  NLOG="$BUILD/release-verify-infer.log"
  ANSWER="$BUILD/release-verify-infer.answer"
  HOST_PORT="$("$PY" -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
  # RDRAND is what keys the sequence numbers on a real CPU (ADR-236); the emulated qemu64 has none
  # unless asked. An ATA disk cannot be attached read-only, so the model disk's digest is taken
  # before the boot and must be the same after it.
  MODEL_BEFORE="$(SHA "$STAGE/aletheia-model.vmdk")"
  NIC="user,model=e1000,hostfwd=tcp:127.0.0.1:$HOST_PORT-:$MODEL_PORT"
  launch_vmdk "$STAGE/aletheia-x86_64.vmdk" "$NLOG" -cpu qemu64,+smep,+rdrand \
    -drive if=none,format=vmdk,file="$STAGE/aletheia-model.vmdk",id=model \
    -device ide-hd,drive=model,bus=ide.1
  waited=0
  while ! grep -aq '\[infer\] READY\|\[infer\] MODEL REFUSED' "$NLOG" 2>/dev/null; do
    sleep 1; waited=$((waited + 1))
    [ "$waited" -ge 240 ] && break
    kill -0 "$QPID" 2>/dev/null || break
  done
  "$PY" "$ROOT/scripts/infer-dial.py" "$HOST_PORT" "$PROMPT" "$ANSWER" 240 3 || true
  # The machine writes its own line about a peer once the connection has closed, which is after
  # the client has its answer: give it time to say so before it is stopped.
  settled=0
  while ! grep -aq "\[infer\] served .* digest $DIGEST" "$NLOG" 2>/dev/null; do
    sleep 1; settled=$((settled + 1))
    [ "$settled" -ge 30 ] && break
    kill -0 "$QPID" 2>/dev/null || break
  done
  kill -9 "$QPID" 2>/dev/null || true
  wait "$QPID" 2>/dev/null || true
  # A log with nothing to show must not end the script before the verdict is printed.
  infer_fail() { { grep -a '\[infer\]\|\[e1000\]' "$NLOG" 2>/dev/null | tail -20; } || true; fail "$1"; }
  grep -aq "\[infer\] SERVING on 10\.0\.2\.15:$MODEL_PORT, one prompt per connection; sequence numbers keyed from the entropy source" "$NLOG" \
    || infer_fail "the packaged inference machine did not open the port its model asks for"
  grep -aq '\[infer\] no authentication: anyone who can reach that port can use this processor' "$NLOG" \
    || infer_fail "the packaged inference machine did not say its port is open to anyone"
  grep -aEq "\[infer\] served 10\.0\.2\.2:[0-9]+: $(( ${#PROMPT} + 1 )) byte\(s\) asked, .* 0 B allocated, 0 clamps, digest $DIGEST" "$NLOG" \
    || infer_fail "the packaged inference machine did not serve the host's answer, or serving it allocated"
  [ "$(tail -n 1 "$ANSWER" | sed 's/.*digest //')" = "$DIGEST" ] \
    || infer_fail "the client did not receive the host's digest from the packaged inference machine"
  [ "$(SHA "$STAGE/aletheia-model.vmdk")" = "$MODEL_BEFORE" ] \
    || infer_fail "the packaged model disk was written to while it was served"
  if grep -aq 'aletheia> ' "$NLOG"; then infer_fail "an operating system started beside the packaged inference engine"; fi
  echo "  PASS: the packaged interactive VMDK with the packaged model VMDK serves the host's answer over TCP (${waited}s to ready)"
  cp "$SLOG" "$STAGE/verify-selftest-boot.log"
fi

hr; echo "==> [6/6] checksums (over EVERY shipped file, the boot log included), zip, digest, release notes"; hr
( cd "$STAGE" && rm -f SHA256SUMS && sync && SHA $(ls | grep -v '^SHA256SUMS$' | sort) > SHA256SUMS )
# The manifest must describe the files as they are about to be zipped. A digest taken while a
# file was still changing would ship a package that fails its own integrity check, and the
# reproducibility gate would see two manifests disagree about files that compare equal - so verify
# the manifest against the files HERE, and if it does not hold, say which file moved and stop.
SHA_CHECK() { if command -v sha256sum >/dev/null 2>&1; then sha256sum -c --quiet "$@"; else shasum -a 256 -c "$@" >/dev/null; fi; }
( cd "$STAGE" && SHA_CHECK SHA256SUMS ) || {
  ( cd "$STAGE" && ls -l --time-style=full-iso . 2>/dev/null || ls -lT . ) | sed 's/^/  /'
  fail "the manifest does not match the staged files - a file changed between digest and zip"
}
( cd "$OUT" && "$PY" "$ROOT/scripts/zip-reproducible.py" "$NAME" "$NAME.zip" )
( cd "$OUT" && SHA "$NAME.zip" > "$NAME.zip.sha256" )
{
  echo "# Aletheia $VERSION — x86-64 VMware package"
  echo
  echo "Built from \`$GIT_SHA\`. Open \`aletheia-x86_64.vmx\` (interactive console) or"
  echo "\`aletheia-x86_64-selftest.vmx\` (boots, proves every suite, halts) in VMware Fusion/Workstation;"
  echo "firmware is UEFI. See README.txt inside the zip."
  echo
  echo "\`aletheia-x86_64-infer.vmx\` is a third machine: it finds a small language model on its second"
  echo "disk, starts no operating system and serves the model on **TCP port $MODEL_PORT with no"
  echo "authentication** (ADR-277, ADR-278). The other two machines open no port."
  echo
  if [ "$verify_skip" -eq 0 ]; then
    echo "Verified before publishing: the packaged selftest VMDK booted under QEMU+OVMF, printed"
    echo "\`[e2e] PASS\` and exited 33; the packaged interactive VMDK reached its console prompt; the"
    echo "packaged model VMDK beside it was served to a client over TCP with the digest the host tests pin."
  else
    echo "**UNVERIFIED on the build host** (no QEMU/OVMF): the package was not booted before publishing."
  fi
  echo
  echo '```'
  cat "$OUT/$NAME.zip.sha256"
  echo '```'
  echo
  # Model assets this version publishes (ADR-187): every manifest whose archive url names this tag.
  # Nothing here names a model; the manifests do.
  "$PY" - "$ROOT/models" "$VERSION" <<'PYMODELS'
import os, re, sys
root, version = sys.argv[1], sys.argv[2]
rows = []
for f in sorted(os.listdir(root)):
    if not f.endswith(".toml"):
        continue
    kv = dict(re.findall(r'^\s*([a-z_0-9]+)\s*=\s*"([^"]*)"', open(os.path.join(root, f)).read(), re.M))
    if "/releases/download/%s/" % version in kv.get("url", ""):
        rows.append(kv)
if rows:
    print("## Model assets\n")
    print("Uploaded to this release from a locally verified build (not built by this workflow):\n")
    for kv in rows:
        print("- `%s` - %s (%s). Install: `aletheiad model pull %s` (refused unless the archive's "
              "SHA-256 is `%s`)." % (kv["url"].rsplit("/", 1)[1], kv.get("name", ""), kv.get("role", "system2"),
                                     kv["id"], kv.get("archive_sha256", "?")))
    print()
PYMODELS
  echo "## Native System-1 runtime"
  echo
  echo "\`aletheia-laya-$VERSION-x86_64-linux.tar.gz\` (built by this workflow) serves a Laya decision"
  echo "checkpoint without Python (ADR-241). Put \`aletheia-laya\` beside \`aletheiad\` (or on \`PATH\`);"
  echo "\`aletheiad model serve\` prefers it over the Python sidecar. Other platforms build it from source:"
  echo "\`cargo build --release --manifest-path aletheia-laya/Cargo.toml\`."
  echo
  echo "Maturity: nothing here is production-ready — read \`docs/MATURITY.md\` before quoting a claim."
} > "$OUT/RELEASE-NOTES.md"
cp "$STAGE/SHA256SUMS" "$OUT/SHA256SUMS"
ls -la "$OUT/$NAME.zip" "$OUT/$NAME.zip.sha256"
hr
if [ "$verify_skip" -eq 1 ]; then echo "RELEASE-VMWARE: PASS (package built; verify SKIPPED)"; else echo "RELEASE-VMWARE: PASS (package built AND booted)"; fi
