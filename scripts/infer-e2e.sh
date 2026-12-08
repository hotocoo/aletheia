#!/usr/bin/env bash
# The machine as an inference engine, live (REQ-INFER-002, ADR-274).
#
# The boot suite proves the engine on a fixture it builds; the host tests prove it against
# llama.cpp. This gate proves the MODE: each CPU is booted with nothing but a volume holding a
# real model (kernel-core/models/stories260K.gguf), a prompt is typed on its serial line, and the
# answer has to be the one the host computed - the same tokens, by digest, on aarch64, RISC-V and
# x86-64 - with nothing allocated while it was generated. Then the same machine is given a volume
# whose model it must refuse, and has to stop by name without writing a byte to it.
#
# What must NOT appear is checked too: no console prompt, no block-device suite, no file system.
# With a model on its first volume the machine is an inference engine and nothing else.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if [ -x "$HOME/.cargo/bin/cargo" ]; then export PATH="$HOME/.cargo/bin:$PATH"; fi

MODEL="$ROOT/kernel-core/models/stories260K.gguf"
TESTS="$ROOT/kernel-core/tests/infer.rs"
# The prompt and the digest of its answer live in the host test, which computes the digest
# itself: this gate holds every CPU to the host's value, never to one of its own.
PROMPT="$(sed -n 's/^const SERIAL_PROMPT: &str = "\(.*\)";$/\1/p' "$TESTS")"
DIGEST="$(sed -n 's/^const SERIAL_DIGEST: &str = "\([0-9a-f]*\)";$/\1/p' "$TESTS")"
[ -n "$PROMPT" ] && [ "${#DIGEST}" -eq 64 ] || { echo "INFER-E2E: FAIL (no pinned prompt and digest in $TESTS)"; exit 1; }
# Longer than the engine reads (PROMPT_CAP is 256 bytes): refused whole, never cut short.
TOO_LONG="$(printf 'x%.0s' $(seq 1 300))"
# Seconds a leg may take to boot to its first prompt, and to answer one line.
BOOT_TIMEOUT="${INFER_BOOT_TIMEOUT:-300}"
ANSWER_TIMEOUT="${INFER_ANSWER_TIMEOUT:-300}"

sha() { shasum -a 256 "$1" | cut -d' ' -f1; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# The model as a volume: the file, padded with zeros to a whole number of 4 KiB blocks.
GOOD="$WORK/model.img"
dd if="$MODEL" of="$GOOD" bs=4096 conv=sync 2>/dev/null || { echo "INFER-E2E: FAIL (cannot build the model volume)"; exit 1; }
# The same volume claiming a container version nobody speaks (byte 4 is the version's low byte).
BAD="$WORK/refused.img"
cp "$GOOD" "$BAD"
printf '\011' | dd of="$BAD" bs=1 seek=4 conv=notrunc 2>/dev/null

prompts() {
  local n
  n="$(grep -c "infer> " "$1" 2>/dev/null)"
  printf '%s' "${n:-0}"
}

SESSION_ARGV=()
# Boot SESSION_ARGV, type each remaining argument as a line once the machine prompts, then stop it.
drive() {
  local log="$1"; shift
  local fifo; fifo="$(mktemp -u)"
  mkfifo "$fifo"
  : > "$log"
  exec 3<>"$fifo"
  "${SESSION_ARGV[@]}" < "$fifo" > "$log" 2>&1 &
  local qpid=$!
  local waited=0
  while [ "$(prompts "$log")" -lt 1 ] && kill -0 "$qpid" 2>/dev/null && [ "$waited" -lt "$BOOT_TIMEOUT" ]; do
    sleep 1; waited=$((waited + 1))
  done
  for line in "$@"; do
    local want=$(( $(prompts "$log") + 1 )) spun=0
    printf '%s\r' "$line" >&3
    while [ "$(prompts "$log")" -lt "$want" ] && kill -0 "$qpid" 2>/dev/null && [ "$spun" -lt "$ANSWER_TIMEOUT" ]; do
      sleep 1; spun=$((spun + 1))
    done
  done
  kill -9 "$qpid" 2>/dev/null
  wait "$qpid" 2>/dev/null
  exec 3>&-
  rm -f "$fifo"
}

# Boot SESSION_ARGV and wait for it to stop on its own.
until_exit() {
  local log="$1"
  "${SESSION_ARGV[@]}" < /dev/null > "$log" 2>&1 &
  local qpid=$!
  local waited=0
  while kill -0 "$qpid" 2>/dev/null && [ "$waited" -lt "$BOOT_TIMEOUT" ]; do
    sleep 1; waited=$((waited + 1))
  done
  kill -9 "$qpid" 2>/dev/null
  wait "$qpid" 2>/dev/null
}

fail=0
declare -a RESULTS=()

check_served() {
  local label="$1" log="$2" before="$3" bad=0
  grep -aq "\[infer\] MODEL VOLUME: 290 blocks - this machine is an inference engine" "$log" || { echo "  FAIL [$label] the model volume was not recognised"; bad=1; }
  grep -aq "\[infer\] model: llama, 5 layers x 64 wide, 8 heads (4 key/value), vocabulary 512, context 512 of 2048" "$log" || { echo "  FAIL [$label] the model was not described as the file describes it"; bad=1; }
  grep -aq "\[infer\] READY" "$log" || { echo "  FAIL [$label] the engine never became ready"; bad=1; }
  grep -aq "^| , there was a little girl named Lily\." "$log" || { echo "  FAIL [$label] the model's answer did not come back behind its mark"; bad=1; }
  grep -aq "\[infer\] 5 prompt + 507 new tokens, stop ContextFull, .* 0 B allocated, 0 clamps, digest $DIGEST" "$log" || { echo "  FAIL [$label] the answer is not the host's, token for token, or generating it allocated"; bad=1; }
  grep -aq "\[infer\] refused: PromptTooLong" "$log" || { echo "  FAIL [$label] a line longer than the engine reads was not refused by name"; bad=1; }
  grep -aq "aletheia> \|interactive console\|\[virtio\] ALL\|VIRTIO-BLK INVARIANTS" "$log" && { echo "  FAIL [$label] an operating system started beside the engine"; bad=1; }
  [ "$(sha "$GOOD")" = "$before" ] || { echo "  FAIL [$label] the model volume was written to"; bad=1; }
  grep -a "\[infer\] loaded in\|\[infer\] 5 prompt" "$log" | sed "s/^/  [$label] /"
  return $bad
}

check_refused() {
  local label="$1" log="$2" before="$3" bad=0
  grep -aq "\[infer\] MODEL REFUSED: Version - the volume is untouched" "$log" || { echo "  FAIL [$label] a model of an unknown version was not refused by name"; bad=1; }
  grep -aq "\[infer\] READY\|infer> \|aletheia> \|VIRTIO-BLK INVARIANTS" "$log" && { echo "  FAIL [$label] the machine went on after refusing its model"; bad=1; }
  [ "$(sha "$BAD")" = "$before" ] || { echo "  FAIL [$label] the refused volume was written to"; bad=1; }
  return $bad
}

# Both sessions on whatever machine BASE_ARGV names; the volume is appended by `with_volume`.
BASE_ARGV=()
with_volume() { :; }
leg() {
  local label="$1" rc=0
  local good_before bad_before
  good_before="$(sha "$GOOD")"; bad_before="$(sha "$BAD")"

  with_volume "$GOOD"
  drive "$WORK/$label.served.log" "$PROMPT" "$TOO_LONG"
  sed -n '/\[infer\] MODEL VOLUME/,$p' "$WORK/$label.served.log" | cut -c1-240
  check_served "$label" "$WORK/$label.served.log" "$good_before" || rc=1

  with_volume "$BAD"
  until_exit "$WORK/$label.refused.log"
  grep -a "\[infer\]" "$WORK/$label.refused.log" | sed "s/^/  [$label] /"
  check_refused "$label" "$WORK/$label.refused.log" "$bad_before" || rc=1

  [ "$rc" -eq 0 ] || fail=1
  return $rc
}

mmio_leg() {
  local label="$1" dir="$2" triple="$3" bin="$4"; shift 4
  printf '========================================================================\n'
  echo "==> $label: building the kernel (release: an inference engine is measured as shipped)"
  printf '========================================================================\n'
  ( cd "$ROOT/$dir" && cargo build --release ) || { echo "  FAIL [$label] build"; fail=1; return 1; }
  BASE_ARGV=("$@" -kernel "$ROOT/$dir/target/$triple/release/$bin" -global virtio-mmio.force-legacy=false)
  with_volume() {
    SESSION_ARGV=("${BASE_ARGV[@]}" -drive "if=none,format=raw,file=$1,id=blk0" -device virtio-blk-device,drive=blk0)
  }
  leg "$label"
}

x86_leg() {
  local label="x86-64" code="" vars=""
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
    echo "  x86-64 leg unavailable on this host (needs qemu-system-x86_64 + mtools + OVMF) - SKIPPED (never a silent pass)."
    return 2
  fi
  printf '========================================================================\n'
  echo "==> $label: building the UEFI image"
  printf '========================================================================\n'
  local img="$ROOT/kernel-x86_64/build/aletheia-x86_64-infer.img"
  IMG="$img" "$ROOT/kernel-x86_64/scripts/build-image-linux.sh" || { echo "  FAIL [$label] build"; fail=1; return 1; }
  cp "$vars" "$WORK/vars.fd"
  BASE_ARGV=(qemu-system-x86_64 -machine q35 -m 256 -smp 4 -cpu qemu64,+smep -nographic
    -drive "if=pflash,format=raw,unit=0,file=$code,readonly=on"
    -drive "if=pflash,format=raw,unit=1,file=$WORK/vars.fd"
    -drive "format=raw,file=$img"
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 -no-reboot)
  with_volume() {
    SESSION_ARGV=("${BASE_ARGV[@]}" -drive "if=none,format=raw,file=$1,id=blk0" -device virtio-blk-pci,drive=blk0)
  }
  leg "$label"
}

mmio_leg "aarch64" kernel aarch64-unknown-none-softfloat aletheia-kernel \
  qemu-system-aarch64 -machine virt,gic-version=2 -cpu cortex-a72 -smp 4 -m 128M -nographic \
  -semihosting-config enable=on,target=native
RESULTS+=("aarch64 : $([ $? -eq 0 ] && echo PASS || echo FAIL)")

mmio_leg "riscv64" kernel-riscv64 riscv64gc-unknown-none-elf aletheia-kernel-riscv64 \
  qemu-system-riscv64 -machine virt -cpu rv64 -smp 4 -m 128M -nographic -bios default
RESULTS+=("riscv64 : $([ $? -eq 0 ] && echo PASS || echo FAIL)")

x86_leg
case "$?" in
  0) RESULTS+=("x86-64  : PASS") ;;
  2) RESULTS+=("x86-64  : SKIP") ;;
  *) RESULTS+=("x86-64  : FAIL") ;;
esac

printf '========================================================================\n'
for r in "${RESULTS[@]}"; do echo "  $r"; done
printf '========================================================================\n'
if [ "$fail" -eq 0 ]; then
  echo "INFER-E2E: PASS - a model volume made each machine an inference engine, and each gave the host's answer"
  exit 0
fi
echo "INFER-E2E: FAIL"
exit 1
