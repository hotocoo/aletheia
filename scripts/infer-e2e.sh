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
# A model does not have to be on a virtio disk, and the disk does not have to be the model's size
# (ADR-275): x86-64 and aarch64 are also booted with the model at the start of a 16 MiB NVMe
# namespace and of a 16 MiB SATA disk behind AHCI, which is what VMware, VirtualBox and real
# machines offer. RISC-V has neither controller wired.
#
# The network (ADR-277). A machine opens a TCP port only for a model that asks for one, in one
# metadata key that scripts/gguf-serve.py writes. Each CPU is booted with such a model and a
# network device, a client on this host dials the forwarded port with the same prompt, and what
# comes back must carry the host's digest, with nothing allocated and none of the peer's text on
# the serial line. Then the three ways the door stays shut: a network device and a model that
# does not ask, a key that is not a port, and a model that asks on a machine with no device.
# x86-64 and aarch64 are also served from an NVMe disk through an e1000, and x86-64 from a SATA
# disk through an e1000 the boot had already kept: the pair the VMware package has (ADR-278).
#
# Quantised models (ADR-279): every CPU is also booted with the model as llama.cpp's quantiser
# writes it in Q4_0 blocks, and its answer must carry the digest the host computes for that file.
#
# A model larger than the heap (ADR-281): every CPU is also booted with the published 15M-parameter
# model, 19 MB in Q4_0 blocks (about 98 MB decoded). The machine takes its room from the frame pool
# and, where the decoded copy does not fit, computes on the blocks; the line it prints says which.
# The answer must carry the digest the host computes.
#
# Every processor (ADR-283): each machine has four, all of them must be at work on the model, and
# the others must have done parts of the large model's answer.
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
# The same model as llama.cpp's quantiser writes it in Q4_0 blocks (ADR-279), and the digest
# and opening the host computes for the same prompt.
Q4_MODEL="$ROOT/kernel-core/models/stories260K-q4_0.gguf"
Q4_DIGEST="$(sed -n 's/^const SERIAL_Q4_DIGEST: &str = "\([0-9a-f]*\)";$/\1/p' "$TESTS")"
Q4_OPENS="$(sed -n '/^const SERIAL_Q4_OPENS: &str =$/{n;s/^ *"\(.*\)";$/\1/p;}' "$TESTS")"
[ "${#Q4_DIGEST}" -eq 64 ] && [ -n "$Q4_OPENS" ] || { echo "INFER-E2E: FAIL (no pinned Q4_0 digest and opening in $TESTS)"; exit 1; }
# The model larger than the heap (ADR-281) and the host's answer on it.
LARGE_MODEL="$ROOT/kernel-core/models/stories15M-q4_0.gguf"
LARGE_DIGEST="$(sed -n '/^const SERIAL_LARGE_DIGEST: &str =$/{n;s/^ *"\([0-9a-f]*\)";$/\1/p;}' "$TESTS")"
LARGE_OPENS="$(sed -n '/^const SERIAL_LARGE_OPENS: &str =$/{n;s/^ *"\(.*\)";$/\1/p;}' "$TESTS")"
[ "${#LARGE_DIGEST}" -eq 64 ] && [ -n "$LARGE_OPENS" ] || { echo "INFER-E2E: FAIL (no pinned large-model digest and opening in $TESTS)"; exit 1; }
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
# The model at the start of a disk larger than the engine will ever load: the rest is zeros here,
# and whatever it is, it is not read.
DISK="$WORK/disk.img"
DISK_MIB=16
DISK_BLOCKS=$((DISK_MIB * 256))
dd if=/dev/zero of="$DISK" bs=1048576 count="$DISK_MIB" 2>/dev/null
dd if="$MODEL" of="$DISK" conv=notrunc 2>/dev/null || { echo "INFER-E2E: FAIL (cannot build the model disk)"; exit 1; }
MODEL_BLOCKS=$(( $(wc -c < "$GOOD") / 4096 ))
Q4="$WORK/model-q4_0.img"
dd if="$Q4_MODEL" of="$Q4" bs=4096 conv=sync 2>/dev/null || { echo "INFER-E2E: FAIL (cannot build the Q4_0 volume)"; exit 1; }
LARGE="$WORK/model-large.img"
dd if="$LARGE_MODEL" of="$LARGE" bs=4096 conv=sync 2>/dev/null || { echo "INFER-E2E: FAIL (cannot build the large-model volume)"; exit 1; }
# The same volume claiming a container version nobody speaks (byte 4 is the version's low byte).
BAD="$WORK/refused.img"
cp "$GOOD" "$BAD"
printf '\011' | dd of="$BAD" bs=1 seek=4 conv=notrunc 2>/dev/null

blocks_of() { printf '%s' "$(( $(wc -c < "$1") / 4096 ))"; }

# The network door (ADR-277): models that ask to be served, and one that asks wrongly.
SERVE_PORT=7777
# Seconds a client waits on a port that must not answer.
SHUT_WAIT=5
# Dials a client makes before giving up: another program on this host may probe the forwarded
# port, and the machine serves one peer at a time.
DIAL_ATTEMPTS=3
SERVED="$WORK/served.img"
SERVED_DISK="$WORK/served-disk.img"
WRONG="$WORK/wrong.img"
DOOR_LEGS=1
if command -v python3 >/dev/null 2>&1; then
  python3 "$ROOT/scripts/gguf-serve.py" "$MODEL" "$WORK/served.gguf" "$SERVE_PORT" \
    && python3 "$ROOT/scripts/gguf-serve.py" --as-string "$MODEL" "$WORK/wrong.gguf" "$SERVE_PORT" \
    && dd if="$WORK/served.gguf" of="$SERVED" bs=4096 conv=sync 2>/dev/null \
    && dd if="$WORK/wrong.gguf" of="$WRONG" bs=4096 conv=sync 2>/dev/null \
    && dd if=/dev/zero of="$SERVED_DISK" bs=1048576 count="$DISK_MIB" 2>/dev/null \
    && dd if="$WORK/served.gguf" of="$SERVED_DISK" conv=notrunc 2>/dev/null \
    || { echo "INFER-E2E: FAIL (cannot build the models that ask to be served)"; exit 1; }
else
  DOOR_LEGS=0
  echo "  the network legs need python3 for the client - SKIPPED (never a silent pass)."
fi
free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }

# The client (scripts/infer-dial.py): dial the forwarded port, send one line, keep everything
# that comes back until the machine closes.
HOST_PORT=0
# dial ANSWER_FILE WAIT ATTEMPTS: send the prompt to the forwarded port.
dial() { python3 "$ROOT/scripts/infer-dial.py" "$HOST_PORT" "$PROMPT" "$1" "$2" "$3"; }

prompts() {
  local n
  n="$(grep -c "infer> " "$1" 2>/dev/null)"
  printf '%s' "${n:-0}"
}

# Typed lines the machine has answered and then prompted after. A prompt alone is not an answer:
# one is also printed after every peer served, and any program on this host may dial HOST_PORT.
answers() {
  LC_ALL=C awk '/^\[infer\] ([0-9]+ prompt |refused: )/ { done = 1 }
    /infer> / && done { n++; done = 0 }
    END { print n + 0 }' "$1"
}

SESSION_ARGV=()
# What `drive` runs once the machine prompts, before it types anything: nothing, or a dial.
ON_READY=()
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
  [ "${#ON_READY[@]}" -eq 0 ] || "${ON_READY[@]}"
  for line in "$@"; do
    local want=$(( $(answers "$log") + 1 )) spun=0
    printf '%s\r' "$line" >&3
    while [ "$(answers "$log")" -lt "$want" ] && kill -0 "$qpid" 2>/dev/null && [ "$spun" -lt "$ANSWER_TIMEOUT" ]; do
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

# Every machine here is booted with PROCESSORS processors, and every one must be at work (ADR-283).
# A digest alone would not notice a crew that never came: the boot processor would do it all.
PROCESSORS=4
check_crew() {
  grep -aq "\[infer\] computed by $PROCESSORS processors" "$2" || { echo "  FAIL [$1] the machine's $PROCESSORS processors are not all at work on the model"; return 1; }
}

check_served() {
  local label="$1" log="$2" image="$3" before="$4" blocks="$5" bad=0
  grep -aq "\[infer\] MODEL VOLUME: $blocks blocks - this machine is an inference engine" "$log" || { echo "  FAIL [$label] the model volume was not recognised"; bad=1; }
  grep -aq "\[infer\] model: llama, 5 layers x 64 wide, 8 heads (4 key/value), vocabulary 512, context 512 of 2048" "$log" || { echo "  FAIL [$label] the model was not described as the file describes it"; bad=1; }
  check_crew "$label" "$log" || bad=1
  grep -aq "\[infer\] READY" "$log" || { echo "  FAIL [$label] the engine never became ready"; bad=1; }
  grep -aq "^| , there was a little girl named Lily\." "$log" || { echo "  FAIL [$label] the model's answer did not come back behind its mark"; bad=1; }
  grep -aq "\[infer\] 5 prompt + 507 new tokens, stop ContextFull, .* 0 B allocated, 0 clamps, digest $DIGEST" "$log" || { echo "  FAIL [$label] the answer is not the host's, token for token, or generating it allocated"; bad=1; }
  grep -aq "\[infer\] refused: PromptTooLong" "$log" || { echo "  FAIL [$label] a line longer than the engine reads was not refused by name"; bad=1; }
  grep -aq "aletheia> \|interactive console\|\[virtio\] ALL\|VIRTIO-BLK INVARIANTS" "$log" && { echo "  FAIL [$label] an operating system started beside the engine"; bad=1; }
  [ "$(sha "$image")" = "$before" ] || { echo "  FAIL [$label] the model volume was written to"; bad=1; }
  grep -a "\[infer\] loaded in\|\[infer\] computed by\|\[infer\] 5 prompt" "$log" | sed "s/^/  [$label] /"
  return $bad
}

# The Q4_0 model served: decoded at load, and the same tokens the host computes from it.
check_q4() {
  local label="$1" log="$2" before="$3" bad=0
  grep -aq "\[infer\] MODEL VOLUME: $(blocks_of "$Q4") blocks - this machine is an inference engine" "$log" || { echo "  FAIL [$label] the Q4_0 model volume was not recognised"; bad=1; }
  grep -aq "\[infer\] READY" "$log" || { echo "  FAIL [$label] the engine never became ready on the Q4_0 model"; bad=1; }
  check_crew "$label" "$log" || bad=1
  grep -aqF "| $Q4_OPENS" "$log" || { echo "  FAIL [$label] the Q4_0 model's answer did not come back behind its mark"; bad=1; }
  grep -aq "\[infer\] 5 prompt + 507 new tokens, stop ContextFull, .* 0 B allocated, 0 clamps, digest $Q4_DIGEST" "$log" || { echo "  FAIL [$label] the Q4_0 answer is not the host's, token for token, or generating it allocated"; bad=1; }
  [ "$(sha "$Q4")" = "$before" ] || { echo "  FAIL [$label] the Q4_0 volume was written to"; bad=1; }
  grep -a "\[infer\] loaded in\|\[infer\] computed by\|\[infer\] 5 prompt" "$log" | sed "s/^/  [$label q4_0] /"
  return $bad
}

# check_large LABEL LOG BEFORE HELD: HELD is how the weights must be held on this machine.
check_large() {
  local label="$1" log="$2" before="$3" held="$4" bad=0
  grep -aq "\[infer\] MODEL VOLUME: $(blocks_of "$LARGE") blocks - this machine is an inference engine" "$log" || { echo "  FAIL [$label] the large model's volume was not recognised"; bad=1; }
  grep -aq "\[infer\] model: llama, 6 layers x 288 wide, 6 heads (6 key/value), vocabulary 32000, context 128 of 128" "$log" || { echo "  FAIL [$label] the large model was not described as the file describes it"; bad=1; }
  grep -aEq "\[infer\] loaded in [0-9]+ ms, [0-9]+ B taken, weights $held" "$log" || { echo "  FAIL [$label] the large model was not loaded with its weights $held"; bad=1; }
  check_crew "$label" "$log" || bad=1
  grep -aEq "tokens/s, [1-9][0-9]* parts by other processors, " "$log" || { echo "  FAIL [$label] the other processors did no part of the large model's answer"; bad=1; }
  grep -aqF "| $LARGE_OPENS" "$log" || { echo "  FAIL [$label] the large model's answer did not come back behind its mark"; bad=1; }
  grep -aq "\[infer\] 5 prompt + 123 new tokens, stop ContextFull, .* 0 B allocated, 0 clamps, digest $LARGE_DIGEST" "$log" || { echo "  FAIL [$label] the large model's answer is not the host's, token for token, or generating it allocated"; bad=1; }
  [ "$(sha "$LARGE")" = "$before" ] || { echo "  FAIL [$label] the large model's volume was written to"; bad=1; }
  grep -a "\[infer\] loaded in\|\[infer\] computed by\|\[infer\] 5 prompt" "$log" | sed "s/^/  [$label 15M] /"
  return $bad
}

check_refused() {
  local label="$1" log="$2" before="$3" bad=0
  grep -aq "\[infer\] MODEL REFUSED: Version - the volume is untouched" "$log" || { echo "  FAIL [$label] a model of an unknown version was not refused by name"; bad=1; }
  grep -aq "\[infer\] READY\|infer> \|aletheia> \|VIRTIO-BLK INVARIANTS" "$log" && { echo "  FAIL [$label] the machine went on after refusing its model"; bad=1; }
  [ "$(sha "$BAD")" = "$before" ] || { echo "  FAIL [$label] the refused volume was written to"; bad=1; }
  return $bad
}

# A model that asked, served to a peer: `answer` is what the client received.
check_door_served() {
  local label="$1" log="$2" answer="$3" image="$4" before="$5" bad=0
  grep -aEq "\[infer\] network proved: tcp [0-9]+, tcpconn [0-9]+, tcpnet [0-9]+, netguard [0-9]+ invariants" "$log" || { echo "  FAIL [$label] the network stack was not proved before the port was opened"; bad=1; }
  grep -aq "\[infer\] SERVING on 10\.0\.2\.15:$SERVE_PORT, one prompt per connection; sequence numbers keyed from the entropy source" "$log" || { echo "  FAIL [$label] the port the model asked for was not opened, or its sequence numbers are not keyed from entropy"; bad=1; }
  grep -aq "\[infer\] no authentication: anyone who can reach that port can use this processor" "$log" || { echo "  FAIL [$label] the machine did not say its port is open to anyone"; bad=1; }
  grep -aEq "\[infer\] served 10\.0\.2\.2:[0-9]+: $(( ${#PROMPT} + 1 )) byte\(s\) asked, 5 prompt \+ 507 new tokens, stop ContextFull, [0-9]+ ms, 0 B allocated, 0 clamps, digest $DIGEST" "$log" || { echo "  FAIL [$label] the peer's answer is not the host's, token for token, or serving it allocated"; bad=1; }
  head -n 1 "$answer" | grep -aq "^| , there was a little girl named Lily\." || { echo "  FAIL [$label] the peer did not receive the model's answer behind its mark"; bad=1; }
  [ "$(tail -n 1 "$answer")" = "[infer] 5 prompt + 507 new tokens, stop ContextFull, digest $DIGEST" ] || { echo "  FAIL [$label] the peer's answer does not end on the machine's line with the host's digest"; bad=1; }
  grep -av '^| \|^\[infer\] ' "$answer" | grep -q . && { echo "  FAIL [$label] a line the peer received is in neither voice"; bad=1; }
  # The model may say the prompt's words itself, behind its mark; the machine's voice never does.
  grep -av '^| ' "$log" | grep -aqF "$PROMPT" && { echo "  FAIL [$label] the peer's text reached the serial line"; bad=1; }
  grep -aq "\[infer\] refused: PromptTooLong" "$log" || { echo "  FAIL [$label] the serial line stopped answering once a peer was served"; bad=1; }
  grep -aq "aletheia> \|interactive console\|\[virtio\] ALL\|VIRTIO-BLK INVARIANTS" "$log" && { echo "  FAIL [$label] an operating system started beside the engine"; bad=1; }
  [ "$(sha "$image")" = "$before" ] || { echo "  FAIL [$label] the model volume was written to"; bad=1; }
  grep -a "\[infer\] SERVING\|\[infer\] served" "$log" | sed "s/^/  [$label] /"
  return $bad
}

# A door that stayed shut: by the refusal named, or, with none, without a word about the network.
# A model that asks properly has the stack proved before the machine looks for a device, so
# `asked` (1) allows that one line; no device is ever brought up behind a shut door.
check_door_shut() {
  local label="$1" log="$2" refusal="$3" asked="${4:-0}" bad=0
  grep -aq "\[infer\] SERVING\|NETWORK INVARIANTS" "$log" && { echo "  FAIL [$label] a network was brought up for a model that may not be served"; bad=1; }
  [ "$asked" -eq 1 ] || { grep -aq "\[infer\] network proved" "$log" && { echo "  FAIL [$label] the network stack was run for a model that did not ask properly"; bad=1; }; }
  if [ -n "$refusal" ]; then
    grep -aqF "[infer] NETWORK REFUSED: $refusal - serial only" "$log" || { echo "  FAIL [$label] the door was not refused by name"; bad=1; }
  else
    grep -aq "NETWORK" "$log" && { echo "  FAIL [$label] a model that did not ask was answered about the network"; bad=1; }
  fi
  return $bad
}

# The door on whatever machine BASE_ARGV and `with_volume` name. The remaining arguments attach
# the network and entropy devices, forwarding HOST_PORT to the port the model asks for.
door_legs() {
  local label="$1 door" rc=0 before; shift
  [ "$DOOR_LEGS" -eq 1 ] || { RESULTS+=("$label : SKIP"); return 0; }

  before="$(sha "$SERVED")"
  with_volume "$SERVED"; SESSION_ARGV+=("$@")
  ON_READY=(dial "$WORK/$label.answer" "$ANSWER_TIMEOUT" "$DIAL_ATTEMPTS")
  drive "$WORK/$label.served.log" "$TOO_LONG"
  check_door_served "$label" "$WORK/$label.served.log" "$WORK/$label.answer" "$SERVED" "$before" || rc=1

  # A network device is not consent: the same machine, a model that does not ask.
  before="$(sha "$GOOD")"
  with_volume "$GOOD"; SESSION_ARGV+=("$@")
  ON_READY=(dial "$WORK/$label.unasked.answer" "$SHUT_WAIT" 1)
  drive "$WORK/$label.unasked.log" "$PROMPT" "$TOO_LONG"
  check_served "$label" "$WORK/$label.unasked.log" "$GOOD" "$before" "$MODEL_BLOCKS" || rc=1
  check_door_shut "$label" "$WORK/$label.unasked.log" "" || rc=1
  [ -s "$WORK/$label.unasked.answer" ] && { echo "  FAIL [$label] a model that did not ask answered a peer"; rc=1; }

  # A key that is not a port.
  before="$(sha "$WRONG")"
  with_volume "$WRONG"; SESSION_ARGV+=("$@")
  ON_READY=(dial "$WORK/$label.wrong.answer" "$SHUT_WAIT" 1)
  drive "$WORK/$label.wrong.log" "$PROMPT" "$TOO_LONG"
  check_served "$label" "$WORK/$label.wrong.log" "$WRONG" "$before" "$(blocks_of "$WRONG")" || rc=1
  check_door_shut "$label" "$WORK/$label.wrong.log" "the model's aletheia.serve.port is not a port (1..65535)" || rc=1
  [ -s "$WORK/$label.wrong.answer" ] && { echo "  FAIL [$label] a key that is not a port answered a peer"; rc=1; }

  # A model that asks, on a machine with no network device.
  before="$(sha "$SERVED")"
  with_volume "$SERVED"
  ON_READY=()
  drive "$WORK/$label.alone.log" "$PROMPT" "$TOO_LONG"
  check_served "$label" "$WORK/$label.alone.log" "$SERVED" "$before" "$(blocks_of "$SERVED")" || rc=1
  check_door_shut "$label" "$WORK/$label.alone.log" "this machine has no network device" 1 || rc=1

  [ "$rc" -eq 0 ] || fail=1
  RESULTS+=("$label : $([ "$rc" -eq 0 ] && echo PASS || echo FAIL)")
  return $rc
}

# One served peer with the asking model's disk and the network attached by the remaining
# arguments, on BASE_ARGV.
door_disk_leg() {
  local label="$1" rc=0 before; shift
  [ "$DOOR_LEGS" -eq 1 ] || { RESULTS+=("$label : SKIP"); return 0; }
  before="$(sha "$SERVED_DISK")"
  SESSION_ARGV=("${BASE_ARGV[@]}" "$@")
  ON_READY=(dial "$WORK/$label.answer" "$ANSWER_TIMEOUT" "$DIAL_ATTEMPTS")
  drive "$WORK/$label.log" "$TOO_LONG"
  ON_READY=()
  check_door_served "$label" "$WORK/$label.log" "$WORK/$label.answer" "$SERVED_DISK" "$before" || rc=1
  [ "$rc" -eq 0 ] || fail=1
  RESULTS+=("$label : $([ "$rc" -eq 0 ] && echo PASS || echo FAIL)")
  return $rc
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
  check_served "$label" "$WORK/$label.served.log" "$GOOD" "$good_before" "$MODEL_BLOCKS" || rc=1

  local q4_before
  q4_before="$(sha "$Q4")"
  with_volume "$Q4"
  drive "$WORK/$label.q4.log" "$PROMPT"
  check_q4 "$label" "$WORK/$label.q4.log" "$q4_before" || rc=1

  local large_before
  large_before="$(sha "$LARGE")"
  with_volume "$LARGE"
  drive "$WORK/$label.large.log" "$PROMPT"
  check_large "$label" "$WORK/$label.large.log" "$large_before" "${LARGE_HELD:-computed on their blocks}" || rc=1

  with_volume "$BAD"
  until_exit "$WORK/$label.refused.log"
  grep -a "\[infer\]" "$WORK/$label.refused.log" | sed "s/^/  [$label] /"
  check_refused "$label" "$WORK/$label.refused.log" "$bad_before" || rc=1

  [ "$rc" -eq 0 ] || fail=1
  return $rc
}

# One served session with the model disk attached by the remaining arguments, on BASE_ARGV.
disk_leg() {
  local label="$1" rc=0 before; shift
  before="$(sha "$DISK")"
  SESSION_ARGV=("${BASE_ARGV[@]}" "$@")
  drive "$WORK/$label.log" "$PROMPT" "$TOO_LONG"
  check_served "$label" "$WORK/$label.log" "$DISK" "$before" "$DISK_BLOCKS" || rc=1
  [ "$rc" -eq 0 ] || fail=1
  RESULTS+=("$label : $([ "$rc" -eq 0 ] && echo PASS || echo FAIL)")
  return $rc
}

NVME_DISK=(-drive "if=none,format=raw,file=$DISK,id=nvm0" -device nvme,serial=ALETHEIA-MODEL,drive=nvm0)
NVME_SERVED=(-drive "if=none,format=raw,file=$SERVED_DISK,id=nvm0" -device nvme,serial=ALETHEIA-MODEL,drive=nvm0)
# The user-mode network with HOST_PORT forwarded to the port the model asks for.
forward() { printf 'user,id=n0,hostfwd=tcp:127.0.0.1:%s-:%s' "$HOST_PORT" "$SERVE_PORT"; }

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
  local rc=$?
  [ "$DOOR_LEGS" -eq 1 ] && HOST_PORT="$(free_port)"
  door_legs "$label" -netdev "$(forward)" -device virtio-net-device,netdev=n0 -device virtio-rng-device
  return $rc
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
    -drive "if=none,id=boot,format=raw,file=$img" -device ide-hd,drive=boot,bus=ide.0,bootindex=0
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 -no-reboot)
  with_volume() {
    SESSION_ARGV=("${BASE_ARGV[@]}" -drive "if=none,format=raw,file=$1,id=blk0" -device virtio-blk-pci,drive=blk0)
  }
  # 256 MiB: the frame pool holds the decoded copy too, so the 15M model is decoded (ADR-281).
  LARGE_HELD="decoded" leg "$label"
  local rc=$?
  # The boot disk is on q35's own AHCI controller; the model is a second disk on it.
  disk_leg "x86-64 nvme" "${NVME_DISK[@]}"
  disk_leg "x86-64 ahci" -drive "if=none,format=raw,file=$DISK,id=sata1" -device ide-hd,drive=sata1,bus=ide.1
  [ "$DOOR_LEGS" -eq 1 ] && HOST_PORT="$(free_port)"
  door_legs "$label" -netdev "$(forward)" -device virtio-net-pci,netdev=n0 -device virtio-rng-pci,disable-legacy=on
  door_disk_leg "x86-64 nvme e1000 door" "${NVME_SERVED[@]}" \
    -netdev "$(forward)" -device e1000,netdev=n0 -device virtio-rng-pci,disable-legacy=on
  # What the VMware package boots (ADR-278): the model on a second SATA disk, where the boot has
  # already proved and kept the e1000 by the time the disk is asked, and the CPU's own generator
  # for entropy (the last -cpu wins).
  door_disk_leg "x86-64 ahci e1000 door" -cpu qemu64,+smep,+rdrand \
    -drive "if=none,format=raw,file=$SERVED_DISK,id=sata1" -device ide-hd,drive=sata1,bus=ide.1 \
    -netdev "$(forward)" -device e1000,netdev=n0
  return $rc
}

# aarch64 finds its PCI host bridge in the device tree, and a direct -kernel boot is handed none:
# the tree QEMU generates for THIS machine is dumped, trimmed to its declared size and passed back
# over the firmware configuration channel, as scripts/vm-e2e.sh does (ADR-074).
aarch64_pci_leg() {
  local run="$1" label="$2" raw="$WORK/dtb-raw.bin" dtb="$WORK/dtb.bin"; shift 2
  local -a machine=(qemu-system-aarch64 -machine virt,iommu=smmuv3,highmem-ecam=off,gic-version=2
    -global arm-smmuv3.stage=2 -cpu cortex-a72 -smp 4 -m 128M -nographic)
  "${machine[@]}" "$@" -machine dumpdtb="$raw" >/dev/null 2>&1
  [ -s "$raw" ] || { echo "  FAIL [$label] device-tree dump"; fail=1; RESULTS+=("$label : FAIL"); return 1; }
  set -- $(od -An -tu1 -j4 -N4 "$raw") "$@"
  head -c $(( $1 << 24 | $2 << 16 | $3 << 8 | $4 )) "$raw" > "$dtb"; shift 4
  BASE_ARGV=("${machine[@]}" -semihosting-config enable=on,target=native
    -kernel "$ROOT/kernel/target/aarch64-unknown-none-softfloat/release/aletheia-kernel"
    -fw_cfg "name=opt/org.aletheia/dtb,file=$dtb")
  "$run" "$label" "$@"
}

mmio_leg "aarch64" kernel aarch64-unknown-none-softfloat aletheia-kernel \
  qemu-system-aarch64 -machine virt,gic-version=2 -cpu cortex-a72 -smp 4 -m 128M -nographic \
  -semihosting-config enable=on,target=native
RESULTS+=("aarch64 : $([ $? -eq 0 ] && echo PASS || echo FAIL)")
aarch64_pci_leg disk_leg "aarch64 nvme" "${NVME_DISK[@]}"
aarch64_pci_leg disk_leg "aarch64 ahci" -device ich9-ahci,id=ahci \
  -drive "if=none,format=raw,file=$DISK,id=sata0" -device ide-hd,drive=sata0,bus=ahci.0
[ "$DOOR_LEGS" -eq 1 ] && HOST_PORT="$(free_port)"
aarch64_pci_leg door_disk_leg "aarch64 nvme e1000 door" "${NVME_SERVED[@]}" \
  -netdev "$(forward)" -device e1000,netdev=n0 \
  -global virtio-mmio.force-legacy=false -device virtio-rng-device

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
