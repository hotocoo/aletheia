#!/usr/bin/env bash
# Automated boot smoke test: boot the Aletheia x86-64 disk image under QEMU + OVMF (UEFI) at
# -smp 4 (the SMP suite must run, not skip) and assert the kernel reached its end-to-end PASS.
# PASS criteria:
#   - QEMU process exit code 33  (kernel isa-debug-exit encodes success 0 as value 0x10)
#   - serial log contains "[e2e] PASS" + all four invariant-family markers (memory, vm, SMP, ring-3)
#   - the kernel built its OWN address map, MADE IT LIVE (CR3), and the live tree has ZERO W^X
#     violations (ALET-P1-031) — the whole suite after that point runs on the kernel's own tree
# A 30s watchdog guards against a hang (triple fault / no exit). Exit 0 = PASS, 1 = FAIL.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMG="${1:-$HERE/build/aletheia-x86_64.img}"
# HDA_AUDIODEV: the HD Audio output's backend, `none` unless a gate records it
# (scripts/hda-e2e.sh passes `wav,path=FILE`).
[ -f "$IMG" ] || { echo "missing image: $IMG (run scripts/build-image.sh first)"; exit 1; }

# Locate OVMF/edk2 UEFI firmware across hosts: macOS (Homebrew qemu) and Linux/CI (Debian/Ubuntu
# `ovmf` package). CODE is the read-only firmware; VARSSRC is a writable NVRAM template we copy.
# Override with OVMF_CODE / OVMF_VARS to point at a custom build.
QSHARE="$(brew --prefix qemu 2>/dev/null)/share/qemu"
CODE=""
for c in "${OVMF_CODE:-}" \
         "$QSHARE/edk2-x86_64-code.fd" /opt/homebrew/share/qemu/edk2-x86_64-code.fd \
         /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd \
         /usr/share/OVMF/OVMF_CODE.secboot.fd /usr/share/edk2/x64/OVMF_CODE.4m.fd \
         /usr/share/qemu/edk2-x86_64-code.fd; do
  [ -n "$c" ] && [ -f "$c" ] && { CODE="$c"; break; }
done
VARSSRC=""
for v in "${OVMF_VARS:-}" \
         "$QSHARE/edk2-i386-vars.fd" /opt/homebrew/share/qemu/edk2-i386-vars.fd \
         /usr/share/OVMF/OVMF_VARS_4M.fd /usr/share/OVMF/OVMF_VARS.fd \
         /usr/share/edk2/x64/OVMF_VARS.4m.fd /usr/share/qemu/edk2-i386-vars.fd; do
  [ -n "$v" ] && [ -f "$v" ] && { VARSSRC="$v"; break; }
done
[ -n "$CODE" ]    || { echo "OVMF firmware (CODE) not found — install ovmf (apt-get install -y ovmf) or set OVMF_CODE"; exit 1; }
[ -n "$VARSSRC" ] || { echo "OVMF NVRAM (VARS) template not found — install ovmf or set OVMF_VARS"; exit 1; }

WORK="$(mktemp -d)"
VARS="$WORK/vars.fd"
LOG="$WORK/serial.log"
cp "$VARSSRC" "$VARS"
: > "$LOG"

# A SECOND, scratch disk on the virtio-pci bus (REQ-DRV-005, ADR-037): 1 MiB = 2048 sectors = 256
# 4 KiB blocks, so the shared driver suite runs the journal + the whole filesystem namespace over a
# real device on this target too. The boot disk above stays untouched — the kernel never writes to the
# medium it booted from.
SCRATCH="$WORK/virtio-blk-test.img"
dd if=/dev/zero of="$SCRATCH" bs=1048576 count=1 2>/dev/null || { echo "FAIL: create scratch disk"; exit 1; }

# A THIRD disk, PERSISTENT (REQ-STOR-003, ADR-038): created once and kept across the TWO boots below.
# Boot 1 creates the durable store on it; boot 2 must FIND and verify what boot 1 wrote — the difference
# between "the OS can write" and "the OS remembers". The scratch disk is reformatted by the suites; the
# boot medium is never written at all.
PERSIST="$WORK/virtio-blk-persistent.img"
dd if=/dev/zero of="$PERSIST" bs=1048576 count=1 2>/dev/null || { echo "FAIL: create persistent disk"; exit 1; }
# NVMe namespace (ADR-223): 1 MiB, fresh each run.
NVMEIMG="$WORK/nvme-test.img"
dd if=/dev/zero of="$NVMEIMG" bs=1048576 count=1 2>/dev/null || { echo "FAIL: create nvme image"; exit 1; }
# SATA scratch disk (ADR-225): the ONLY disk the AHCI driver may write, marked by its serial.
SATAIMG="$WORK/sata-scratch.img"
dd if=/dev/zero of="$SATAIMG" bs=1048576 count=1 2>/dev/null || { echo "FAIL: create sata image"; exit 1; }

# The custody anchor (ALET-P1-034, ADR-072): a DETERMINISTIC 32-byte root delivered over the
# firmware configuration ioports, outside every disk the vault protects. Fixed bytes keep the
# gate reproducible; DELIVERY is what is proved here, not this demo anchor's secrecy.
ROOTBIN="$WORK/capvault-root.bin"
printf 'aletheia-capvault-root-0123456789abcdef' | head -c 32 > "$ROOTBIN"
[ "$(wc -c < "$ROOTBIN")" -eq 32 ] || { echo "FAIL: create custody anchor"; exit 1; }

# One boot, into the log path given. The NVRAM copy is per-boot (OVMF rewrites it), the disks are not:
# that is what makes the second boot a real reboot of the same machine rather than a fresh one.
boot_once() {
  local log="$1" vars="$2" root="${3:-}"
  local fwargs=""
  if [ -n "$root" ]; then
    fwargs="-fw_cfg name=opt/org.aletheia/capvault-root,file=$root"
  fi
  : > "$log"
  cp "$VARSSRC" "$vars"
  # The boot disk carries bootindex=0 (here and in every other x86-64 gate) so that OVMF connects
  # it alone. Left to connect everything, OVMF starts its PXE client, which asks the virtio-rng
  # device for bytes and polls for the answer without a bound; one boot in six to fourteen it never
  # came, and the machine stayed at the firmware's logo with no kernel line (ADR-284).
  # iommu_platform=on + disable-legacy=on on every virtio device: the device then REQUIRES
  # VIRTIO_F_IOMMU_PLATFORM, which both proves the driver negotiates it and routes the device's
  # DMA through the VT-d unit the [dmar] suite programs (ADR-073). Modern-only is required for
  # the flag, and intel-iommu must precede the devices it serves.
  qemu-system-x86_64 -machine q35 -m 256 -smp 4 \
    -cpu qemu64,+smep,+umip,+fsgsbase \
    -device intel-iommu \
    -drive if=pflash,format=raw,unit=0,file="$CODE",readonly=on \
    -drive if=pflash,format=raw,unit=1,file="$vars" \
    -drive if=none,id=boot,format=raw,file="$IMG" -device ide-hd,drive=boot,bus=ide.0,bootindex=0 \
    -drive if=none,format=raw,file="$SCRATCH",id=blk0 \
    -device virtio-blk-pci,drive=blk0,disable-legacy=on,iommu_platform=on \
    -drive if=none,format=raw,file="$PERSIST",id=blk1 \
    -device virtio-blk-pci,drive=blk1,disable-legacy=on,iommu_platform=on \
    -drive if=none,format=raw,file="$NVMEIMG",id=nvm0 -device nvme,serial=ALETHEIA-SCRATCH,drive=nvm0 \
    -netdev user,id=n1,guestfwd=tcp:10.0.2.100:7-cmd:cat -device e1000,netdev=n1 -device qemu-xhci,id=xhci -device usb-kbd,bus=xhci.0 -netdev user,id=n2,guestfwd=tcp:10.0.2.100:7-cmd:cat -device e1000e,netdev=n2 -audiodev "${HDA_AUDIODEV:-none}",id=snd0 -device intel-hda -device hda-output,audiodev=snd0 \
    -drive if=none,format=raw,file="$SATAIMG",id=sata1 -device ide-hd,drive=sata1,bus=ide.1,serial=ALETHEIA-SCRATCH \
    -netdev user,id=n0 -device virtio-net-pci,netdev=n0,disable-legacy=on,iommu_platform=on \
    -device virtio-rng-pci,disable-legacy=on,iommu_platform=on \
    -device virtio-gpu-pci,disable-legacy=on,iommu_platform=on,xres=640,yres=240 \
    -device virtio-keyboard-pci,iommu_platform=on \
    -device virtio-tablet-pci,iommu_platform=on \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    $fwargs \
    -serial file:"$log" -display none -no-reboot &
  local qpid=$!
  # 90s: the boot runs every suite PLUS the live VT-d probes, whose bounded device-kick timeouts
  # and MMIO fault-status polling each cost real seconds under TCG. The guard exists to catch
  # HANGS (triple fault / silent wedge), not to bound slow-but-progressing boots.
  ( sleep 240; kill -9 "$qpid" 2>/dev/null ) &
  local wpid=$!
  wait "$qpid"; local rc=$?
  kill "$wpid" 2>/dev/null
  return $rc
}

boot_once "$LOG" "$VARS" "$ROOTBIN"; RC=$?

echo "==== serial log ===="
cat "$LOG"
echo "===================="
echo "QEMU exit code: $RC (expect 33)"

# The per-device WINDOW rung (ADR-075) requires a 4-level unit; on 3-level-only emulator
# generations the suite SKIPS LOUDLY before programming anything, and this gate holds it to
# the named skip line plus every OTHER family instead.
VT_LINE='ALL 14 VT-D INVARIANTS HOLD'
DMAP='dmar=14'
if grep -q 'window rung SKIPPED' "$LOG"; then
  VT_LINE='window rung SKIPPED: unit offers only a 3-level AGAW'
  DMAP=''
fi

if [ "$RC" -eq 33 ] \
   && grep -q 'ALL 22 MEMORY INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 14 CAPABILITY-LIFETIME INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 14 CUSTODY-DELIVERY INVARIANTS HOLD' "$LOG" \
   && grep -q 'platform custody: root DELIVERED over firmware configuration' "$LOG" \
   && grep -q 'ALL 9 IOMMU-CONTRACT INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 14 COMPOSITION-CONTRACT INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 8 REAL-PIXEL COMPOSITION INVARIANTS HOLD' "$LOG" \
   && grep -qF '[desktop] RECOVERY: display lost and recovered, live desktop' "$LOG" \
   && grep -q 'ALL 13 INPUT-ROUTING INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 10 INPUT-HARDWARE INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 11 TEXT-GRID INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 14 WINDOW-MANAGER INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 6 WINDOW-STORM INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 5 SCHEDULER-STORM INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 5 FILESYSTEM-STORM INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 5 CONSOLE-STORM INVARIANTS HOLD' "$LOG" \
   && grep -q "$VT_LINE" "$LOG" \
   && grep -q 'ALL 22 RISK-ADVISOR INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 8 STRESS INVARIANTS HOLD' "$LOG" \
   && grep -qE 'abstaining workload: [0-9]+ tasks, 0 positions move' "$LOG" \
   && grep -q 'ALL 72 VIRTUAL-MEMORY INVARIANTS HOLD' "$LOG" \
   && grep -q 'kernel map built @' "$LOG" \
   && grep -q 'kernel map ACTIVE' "$LOG" \
   && grep -q 'live W\^X audit: .* 0 violations' "$LOG" \
   && grep -q 'SMP INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 84 RING-3 BOUNDARY INVARIANTS HOLD' "$LOG" \
   && grep -q 'TERMINATED (Fault(UserNotMapped)); system continues' "$LOG" \
   && grep -q 'ALL 17 FILESYSTEM INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 25 VIRTIO-BLK INVARIANTS HOLD' "$LOG" \
   && grep -Eq '\[virtio\] wrote 48 blocks: .* with 4 runs in flight' "$LOG" \
   && grep -qE '\[nvme\] completions: interrupt-driven \(MSI-X vector 0x54, table entry 1\), [0-9]+ interrupts, [0-9]+ sleeps, 0 bound wakes' "$LOG" \
   && grep -qE '\[ahci\] completions: interrupt-driven \(MSI vector 0x55\), [0-9]+ interrupts, [0-9]+ sleeps, 0 bound wakes' "$LOG" \
   && grep -q 'ALL 10 DURABLE-STORE INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 12 SOAK INVARIANTS HOLD' "$LOG" \
   && grep -qE '\[soak\] journal: [0-9]+ txs .* => [0-9]+ tx/s' "$LOG" \
   && grep -q 'ALL 12 BENCHMARK INVARIANTS HOLD' "$LOG" \
   && grep -qE '\[bench\] authority: [0-9]+ checks \| ' "$LOG" \
   && grep -q 'ALL 10 NETWORK INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 14 VIRTIO-GPU INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 6 FRAMEBUFFER-CONSOLE INVARIANTS HOLD' "$LOG" \
   && grep -q 'ALL 9 DMA-BOUNDARY INVARIANTS HOLD' "$LOG" \
&& grep -q 'ALL 10 INPUT-RING INVARIANTS HOLD' "$LOG" \
&& grep -q 'ALL 59 CONSOLE INVARIANTS HOLD' "$LOG" \
&& grep -q 'ALL 17 LIVE-ADVISORY INVARIANTS HOLD' "$LOG" \
    && grep -q 'frames free - bounded admission ON' "$LOG" \
    && grep -q 'commissioning: .*, 0 refused at the memory boundary' "$LOG" \
    && grep -q 'ALL 11 RECLAIM INVARIANTS HOLD' "$LOG" \
    && grep -q 'storm: pressure entered and cleared, every frame back EXACTLY' "$LOG" \
&& grep -q 'ALL 12 LETHE ADVISOR INVARIANTS HOLD' "$LOG" \
&& grep -q '\[mlsched\] RESIDENT:' "$LOG" \
&& grep -q 'advised drain is a permutation of the model-free one' "$LOG" \
   && grep -q 'PERSISTENT MEDIUM: boot #1, 0 entities verified' "$LOG" \
   && grep -Eq '\[ahci\] port [0-9]+ read .* us queued 4 in flight' "$LOG" \
   && grep -Eq '\[ahci\] port [0-9]+ wrote .* us queued 4 in flight' "$LOG" \
   && grep -q 'e2e\] PASS' "$LOG"; then
  # ---- STRUCTURED MARKER MAP (ALET-P2-007, REQ-QUAL-004, ADR-061): the whole family/count ----
  # surface held against an expected map declared HERE — measured on this target. The per-family
  # greps above stay as named diagnoses; this closes what they cannot see: a family vanishing from
  # the boot, or a count changing without the gate being told. Extra families fail too.
  # shellcheck disable=SC1091
  source "$HERE/../scripts/lib-markers.sh"
  X86_EXPECTED="ahci=36 bench=12 browser=9 cap=14 clock=7 compose=8 compositor=14 conring=10 content=8 policy=8 console=59 dma=9 ${DMAP} dns=9 e1000=6 e1000e=6 hda=7 ed25519=8 edid=5 kheap=5 entropy=7 fbcon=6 fs=17 fsstorm=5 lethe=12 lethed=15 linebuf=4 shellstorm=5 gpu=14 hkdf=9 http=8 infer=18 input=13 iommu=9 keys=12 mlrisk-stress=8 mlrisk=22 mlsched=17 mm=22 nvme=35 net=10 netguard=10 persist=10 persona=8 filepanel=13 pm=14 ps2=5 reclaim=11 anomaly=7 selftest=13 sha512=5 smp=23 soak=12 tcp=9 tcpconn=25 tcpnet=12 textgrid=11 tlsclient=8 tlshandshake=12 tlsrecord=9 trust=9 schedstorm=5 wm=14 wmstorm=6 usermode=84 vault=14 vinput=10 virtio=25 x25519=7 x509=9 vm=72 xhci=7"
  if ! markers_assert "$X86_EXPECTED" < "$LOG"; then
    echo "SMOKE TEST: FAIL (structured marker map)"
    exit 1
  fi
  # ---- SECOND BOOT against the SAME persistent disk: the OS must REMEMBER (REQ-STOR-003) ----
  echo "==> rebooting the same image against the SAME persistent disk (cross-reboot proof)"
  LOG2="$WORK/serial2.log"
  boot_once "$LOG2" "$WORK/vars2.fd" "$ROOTBIN"; RC2=$?
  grep -E 'PERSISTENT MEDIUM' "$LOG2" || true
  echo "second boot exit code: $RC2 (expect 33)"
  if [ "$RC2" -eq 33 ] \
     && grep -q 'PERSISTENT MEDIUM: boot #2, 1 entities verified' "$LOG2" \
     && grep -q 'e2e\] PASS' "$LOG2"; then
    # ---- THIRD BOOT, platform silent: custody refuses FAIL-CLOSED, machine continues ----
    echo "==> third boot WITHOUT the firmware root (absence must be a named refusal, not a crash)"
    LOG3="$WORK/serial3.log"
    boot_once "$LOG3" "$WORK/vars3.fd"; RC3=$?
    grep -E '\[vault\]' "$LOG3" || true
    echo "third boot exit code: $RC3 (expect 33)"
    if [ "$RC3" -eq 33 ] \
       && grep -q 'PLATFORM ROOT ABSENT (RootNotProvided)' "$LOG3" \
       && grep -q 'PERSISTENT MEDIUM: boot #3,' "$LOG3" \
       && grep -q 'e2e\] PASS' "$LOG3"; then
      echo "SMOKE TEST: PASS"
      rm -rf "$WORK"
      exit 0
    fi
    echo "SMOKE TEST: FAIL (absent platform root was not refused by name, or the machine did not continue)"
    echo "--- last 40 lines of the third boot's serial log ---"; tail -n 40 "$LOG3"
    rm -rf "$WORK"
    exit 1
  fi
  echo "SMOKE TEST: FAIL (the OS did not remember across the reboot)"
  # The log goes with $WORK, so a later boot's failure says where it stopped before it is deleted.
  echo "--- last 40 lines of the second boot's serial log ---"; tail -n 40 "$LOG2"
  rm -rf "$WORK"
  exit 1
fi
echo "SMOKE TEST: FAIL"
rm -rf "$WORK"
exit 1
