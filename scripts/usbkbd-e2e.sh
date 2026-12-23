#!/usr/bin/env bash
# A USB keyboard as console input, LIVE (REQ-DRV-014/015, ADR-255/256).
#
# The boot gates prove the xHCI driver enumerates and configures a USB boot keyboard (ADR-253);
# this rung proves the keyboard TYPES: an interactive machine keeps the keyboard, and keys QEMU
# delivers to that USB keyboard - and only to it - reach the shell and run. Two legs:
#
# * x86-64: the q35 machine also has a PS/2 keyboard, so routing is explicit: the usb-kbd is bound
#   to the display `vga0` and every key is sent with QMP `input-send-event` naming `vga0`, which
#   delivers it to the bound USB keyboard and to no other input handler.
# * aarch64: QEMU virt has no other keyboard, so the USB keyboard is the only place a key can go.
#
# Each then loses the keyboard and gets a new one, twice (ADR-290): `device_del`, then `device_add`
# on another root port, and the new one types. A second leg per machine boots with the controller
# and NO keyboard and picks one up once the console is up; on x86-64 that leg also removes the
# PS/2 controller, so nothing else could carry a key. A third leg boots with a live desktop: the
# USB keys are routed by it, as the virtio keyboard's are (Alt+Tab takes focus off the terminal).
#
# A hub leg per machine (ADR-298) boots with the keyboard behind a `usb-hub`: it types, the
# keyboard is pulled from its hub port and put back, then the hub is pulled with the keyboard behind
# it and both are put back, and after each the new keyboard types.
#
# The desktop leg also holds a USB mouse (ADR-306): it moves the cursor and clicks focus away and
# back, at a root port and again behind a hub.
#
# The first leg of each machine also boots with a USB disk (ADR-307): `usbdisk` reports its size
# and reads the bytes the script put on it, the disk is pulled and put back, the keyboard types all
# the while, and the image is byte for byte what it was: nothing was written to it.
#
# The first two legs also hold USB devices that are no keyboard (ADR-331): a tablet on a lower port
# than the keyboard, and in the leg with no keyboard a tablet and a hub with an audio and a serial
# device behind it. The boot passes them over and the keyboard, then or later, types.
#
# In every leg the serial line is a FILE with no writer. A keystroke that reaches the
# console can only have come through the xHCI controller, its interrupt-IN endpoint, the boot
# report decoder and the console's USB poll.
#
# Exit 0 PASS. SKIP (exit 0, never silent pass) when the host lacks QEMU/OVMF/python.
set -uo pipefail

if [ -x "$HOME/.cargo/bin/cargo" ]; then export PATH="$HOME/.cargo/bin:$PATH"; fi

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
X86="$ROOT/kernel-x86_64"
BUILD="$X86/build"
LOG="$BUILD/usbkbd-e2e.log"
QMP="${TMPDIR:-/tmp}/aletheia-usbkbd-e2e-$$.qmp"
# The USB disk: 1 MiB, a marker at the start of its second 4096-byte block (ADR-307).
STICK="$BUILD/usbkbd-stick.img"
A64="$ROOT/kernel"
A64LOG="$A64/target/usbkbd-e2e.log"

hr() { printf '========================================================================\n'; }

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

PY="$(command -v python3 || command -v python)"
if ! command -v qemu-system-x86_64 >/dev/null 2>&1 || [ -z "$OVMF_CODE_PATH" ] \
   || [ -z "$OVMF_VARS_PATH" ] || [ -z "$PY" ]; then
  echo "SKIP: needs qemu-system-x86_64 + OVMF + python3 (this rung did NOT run)"
  echo "USBKBD-E2E: SKIP"
  exit 0
fi

hr; echo "==> building the UEFI image WITH the interactive console"; hr
mkdir -p "$BUILD"
make_stick() {
  dd if=/dev/zero of="$STICK" bs=1048576 count=1 2>/dev/null
  printf 'ALETHEIA' | dd of="$STICK" bs=4096 seek=1 conv=notrunc 2>/dev/null
  cp "$STICK" "$STICK.orig"
  stick_args=(-blockdev "driver=file,filename=$STICK,node-name=stickimg"
              -device usb-storage,bus=xhci.0,port=4,id=stick0,drive=stickimg)
}
stick_untouched() {
  if cmp -s "$STICK" "$STICK.orig"; then
    echo "  [pass] usbdisk: the disk's image is unchanged"
  else
    echo "  [FAIL] usbdisk: the disk's image was written"
    return 1
  fi
}
( cd "$X86" && cargo build --release --features interactive ) \
  || { echo "FAIL: build"; echo "USBKBD-E2E: FAIL"; exit 1; }
IMG="$BUILD/aletheia-usbkbd.img"
"$PY" "$X86/scripts/mkesp.py" \
  --efi "$X86/target/x86_64-unknown-uefi/release/aletheia-kernel-x86_64.efi" \
  --out "$IMG" >/dev/null \
  || { echo "FAIL: image build"; echo "USBKBD-E2E: FAIL"; exit 1; }

rm -f "$LOG" "$QMP"
VARS="$BUILD/usbkbd-e2e-vars.fd"
cp "$OVMF_VARS_PATH" "$VARS"

cat > "$BUILD/usbkbd-drive.py" <<'PYEOF'
import json, re, socket, sys, time

qmp_path, log_path = sys.argv[1], sys.argv[2]
display = None if sys.argv[3] == 'plain' else sys.argv[3]   # the display the keyboard is bound to
empty = sys.argv[4] == 'empty'   # booted with the controller only
desktop = sys.argv[4] == 'desktop'
hub = sys.argv[4] == 'hub'   # booted with the keyboard behind a hub on root port 1

def log_text():
    try:
        with open(log_path, 'rb') as f:
            return f.read().decode('utf-8', 'replace')
    except FileNotFoundError:
        return ''

def wait_for(needle, timeout=180):
    end = time.time() + timeout
    while time.time() < end:
        if needle in log_text():
            return True
        time.sleep(0.25)
    return False

end = time.time() + 60
sock = None
while time.time() < end and sock is None:
    try:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(qmp_path)
        sock = s
    except OSError:
        time.sleep(0.25)
if sock is None:
    print("FAIL: QMP socket never appeared"); sys.exit(1)
f = sock.makefile('rwb')

def cmd(obj):
    f.write((json.dumps(obj) + '\n').encode()); f.flush()
    while True:
        line = f.readline()
        if not line:
            raise RuntimeError('QMP closed')
        msg = json.loads(line)
        if 'return' in msg or 'error' in msg:
            return msg

f.readline()
cmd({'execute': 'qmp_capabilities'})

def key(name, down):
    args = {'events': [{'type': 'key', 'data': {'down': down, 'key': {'type': 'qcode', 'data': name}}}]}
    if display:
        args['device'] = display
    r = cmd({'execute': 'input-send-event', 'arguments': args})
    if 'error' in r:
        raise RuntimeError('input-send-event refused: %r' % r['error'])
    time.sleep(0.04)

NAMES = {' ': 'spc', '-': 'minus', '.': 'dot', '/': 'slash'}
def press(*names):
    for n in names:
        key(n, True)
    for n in reversed(names):
        key(n, False)

def typed(text):
    for ch in text:
        if ch.isupper():
            press('shift', ch.lower())
        else:
            press(NAMES.get(ch, ch))

def enter():
    press('ret')
    time.sleep(0.6)

fails = []
def check(ok, name):
    print(('  [pass] ' if ok else '  [FAIL] ') + name)
    if not ok:
        fails.append(name)

if not wait_for('Aletheia interactive console', timeout=240):
    print('FAIL: the console never started'); print(log_text()[-3000:]); sys.exit(1)
wait_for('aletheia>', timeout=60)
time.sleep(0.5)

def qmp(execute, **arguments):
    r = cmd({'execute': execute, 'arguments': arguments})
    if 'error' in r:
        raise RuntimeError('%s refused: %r' % (execute, r['error']))

keyboards = [] if empty else ['usbkbd0']

def wait_new(mark, needle):
    end = time.time() + 60
    while time.time() < end and needle not in log_text()[mark:]:
        time.sleep(0.25)
    return needle in log_text()[mark:]

def add(driver, ident, port):
    bound = {'display': display} if display and driver == 'usb-kbd' else {}
    qmp('device_add', driver=driver, bus='xhci.0', id=ident, port=port, **bound)

def behind_hub(ident):
    # A keyboard on hub port 2: the line must name the hub port, so a root keyboard cannot pass.
    mark = len(log_text())
    add('usb-kbd', ident, '1.2')
    check(wait_new(mark, 'keyboard attached on port') and wait_new(mark, ', hub port 2'),
          'hub: a keyboard added behind the hub is bound')

def hub_leg():
    check('USB keyboard kept as console input' in text, 'hub: the keyboard behind the hub was found at boot')
    echoes('Hubbed', 'hub: the keyboard behind the hub types')
    mark = len(log_text())
    qmp('device_del', id='usbkbd0')
    check(wait_new(mark, 'keyboard detached from port') and wait_new(mark, ', hub port 2'),
          'hub: a keyboard removed from the hub is let go')
    for i in range(3):
        behind_hub('k%d' % i)
        echoes('Back%d' % i, 'hub: the replugged keyboard types (%d)' % i)
        mark = len(log_text())
        # The hub goes with the keyboard on it: QEMU removes both.
        qmp('device_del', id='hub0' if i == 0 else 'hub%d' % i)
        check(wait_new(mark, 'keyboard detached from port') and wait_new(mark, 'hub detached from port'),
              'hub: a removed hub takes its keyboard with it (%d)' % i)
        time.sleep(1)
        mark = len(log_text())
        add('usb-hub', 'hub%d' % (i + 1), '1')
        check(wait_new(mark, 'hub attached on port'), 'hub: the replugged hub is set up (%d)' % i)
    behind_hub('last')
    echoes('Last', 'hub: and the keyboard behind the third new hub types')
    mark = len(log_text())
    add('usb-hub', 'deep', '1.3')
    qmp('device_del', id='last')
    check(wait_new(mark, 'HubTier'), 'hub: a hub behind the hub is refused by name')
    behind_hub('end')   # aarch64 has no other keyboard to type `halt` on
    echoes('Still', 'hub: and the first hub still works after refusing it')

def plug(port):
    ident = 'hot%s' % port
    mark = len(log_text())
    bound = {'display': display} if display else {}
    qmp('device_add', driver='usb-kbd', bus='xhci.0', id=ident, port=port, **bound)
    keyboards.append(ident)
    end = time.time() + 60
    while time.time() < end and 'keyboard attached on port' not in log_text()[mark:]:
        time.sleep(0.25)
    check('keyboard attached on port' in log_text()[mark:], 'usb: a keyboard added on root port %s is bound' % port)

def unplug():
    mark = len(log_text())
    qmp('device_del', id=keyboards.pop())
    end = time.time() + 60
    while time.time() < end and 'keyboard detached from port' not in log_text()[mark:]:
        time.sleep(0.25)
    check('keyboard detached from port' in log_text()[mark:], 'usb: a removed keyboard is let go')

def echoes(word, name):
    mark = len(log_text())
    typed('echo ' + word)
    enter()
    check('\n' + word in log_text()[mark:].replace('\r', ''), name)

def interrupts(name):
    # `draw nap` only sleeps, so nothing but Ctrl-C ends it inside the wait (ADR-303).
    mark = len(log_text())
    typed('run draw nap')
    enter()
    on = wait_new(mark, 'a blocking run is on')
    press('ctrl', 'c')
    ended = on and wait_new(mark, 'interrupted by the operator')
    check(ended, name)
def mouse_select():
    # QEMU gives pointer events to one handler: name the USB mouse, or the tablet takes the buttons.
    mice = cmd({'execute': 'query-mice'})['return']
    index = next(m['index'] for m in mice if 'HID Mouse' in m['name'])
    qmp('human-monitor-command', **{'command-line': 'mouse_set %d' % index})

def pointer(*events):
    qmp('input-send-event', events=list(events))
    time.sleep(0.3)

def move(dx, dy):
    pointer({'type': 'rel', 'data': {'axis': 'x', 'value': dx}},
            {'type': 'rel', 'data': {'axis': 'y', 'value': dy}})
    time.sleep(0.7)   # QEMU hands a long move over in several reports

def click():
    for down in (True, False):
        pointer({'type': 'btn', 'data': {'button': 'left', 'down': down}})

def readout():
    mark = len(log_text())
    typed('input')
    enter()
    wait_new(mark, 'focus: ')
    wait_new(mark, 'window: at ')
    time.sleep(1)
    chunk = log_text()[mark:]
    at = re.search(r'cursor: \((\d+), (\d+)\)', chunk)
    focus = re.search(r'focus: (surface \d+|none)', chunk)
    win = re.search(r'window: at \((-?\d+), (-?\d+)\)', chunk)
    pair = lambda m: (int(m.group(1)), int(m.group(2))) if m else None
    return pair(at), focus and focus.group(1), pair(win)

def cursor_is(want):
    # Polled, not timed: a loaded host delivers a long move's reports late.
    end = time.time() + 60
    while True:
        got = readout()
        if got[0] == want or time.time() > end:
            return got

def mouse_moves_and_clicks(where):
    mouse_select()
    start, focus, win = readout()
    check(start and win, 'mouse (%s): the desktop reports its cursor and terminal' % where)
    if not (start and win):
        return
    target = (start[0] + 40, start[1] + 20)
    move(40, 20)
    moved = cursor_is(target)[0]
    check(moved == target,
          'mouse (%s): the cursor moved by what the mouse moved (%r to %r)' % (where, start, moved))
    if moved != target:
        return
    inside = (win[0] + 100, win[1] + 60)   # in the terminal's client area
    empty = (1200, 100)   # right of every window on the 1280x800 scanout
    move(empty[0] - moved[0], empty[1] - moved[1])
    time.sleep(1)
    click()
    mark = len(log_text())
    typed('zzz')
    time.sleep(1.5)
    check('zzz' not in log_text()[mark:],
          'mouse (%s): a click beside the terminal takes focus off it' % where)
    move(inside[0] - empty[0], inside[1] - empty[1])
    time.sleep(1)
    click()
    at, back, _ = cursor_is(inside)
    check(at == inside and back == focus,
          'mouse (%s): a click on the terminal takes focus back (%r, %r)' % (where, at, back))

def stick_leg():
    said = 'QEMU QEMU HARDDISK, 2048 blocks of 512 bytes = 1024 KiB; not mounted'
    def asks(line, want, name):
        mark = len(log_text())
        typed(line)
        enter()
        check(wait_new(mark, want), name)
    check(wait_new(0, 'USB disk attached on port'), 'usbdisk: the disk is found beside the keyboard')
    for again in (False, True):
        asks('usbdisk', said, 'usbdisk: the disk reports its size')
        asks('usbdisk 1', 'block 1 +00: 41 4c 45 54 48 45 49 41 00',
             'usbdisk: its second block holds what was put there')
        asks('usbdisk 256', 'past the end of the USB disk', 'usbdisk: a block past the end is refused')
        if again:
            break
        mark = len(log_text())
        qmp('device_del', id='stick0')
        check(wait_new(mark, 'USB disk detached from port'), 'usbdisk: a pulled disk is let go')
        asks('usbdisk 1', 'usbdisk: no USB disk', 'usbdisk: and is not read after')
        echoes('Gone', 'usbdisk: the keyboard types without the disk')
        mark = len(log_text())
        qmp('device_add', driver='usb-storage', bus='xhci.0', id='stick0', port='4', drive='stickimg')
        check(wait_new(mark, 'USB disk attached on port'), 'usbdisk: a disk plugged in later is found')

def mouse_leg():
    check(wait_new(0, 'mouse attached on port'), 'mouse: found beside the keyboard')
    mouse_moves_and_clicks('root port')
    mark = len(log_text())
    qmp('device_del', id='usbmouse0')
    check(wait_new(mark, 'mouse detached from port'), 'mouse: a removed mouse is let go')
    echoes('Kept', 'mouse: and the keyboard goes on typing')
    mark = len(log_text())
    add('usb-hub', 'mhub', '4')
    check(wait_new(mark, 'hub attached on port'), 'mouse: a hub is set up beside the keyboard')
    add('usb-mouse', 'usbmouse1', '4.2')
    check(wait_new(mark, 'mouse attached on port') and wait_new(mark, ', hub port 2'),
          'mouse: a mouse added behind the hub is bound')
    mouse_moves_and_clicks('behind the hub')
    mark = len(log_text())
    qmp('device_del', id='mhub')
    check(wait_new(mark, 'mouse detached from port') and wait_new(mark, 'hub detached from port'),
          'mouse: a removed hub takes its mouse with it')
    echoes('Both', 'mouse: and the keyboard still types')

text = log_text()
if empty:
    check('no boot keyboard found (skipped)' in text and 'USB controller kept: no keyboard yet' in text,
          'xhci: a controller with no keyboard is kept')
else:
    check('ALL 7 XHCI INVARIANTS HOLD' in text, 'xhci: the boot suite proved the controller and keyboard')
    check('USB keyboard kept as console input' in text, 'xhci: the interactive machine kept the keyboard')
if display != 'vga0':   # aarch64, whose machine has an SMMU
    # ADR-270: the kept controller types through its OWN SMMU window, not the shared domain.
    check('the kept USB keyboard' in text and 'vmid 3' in text,
          'smmu: the kept keyboard controller has its own window (its grants only)')

check('FAILED at xhci' not in text, 'xhci: no connected device failed the boot suite')
if desktop:
    check('[desktop] LIVE' in text, 'desktop: the live desktop is up beside the USB keyboard')
    mark = len(log_text())
    typed('echo Desk')
    enter()
    check('\nDesk' in log_text()[mark:].replace('\r', ''), 'desktop: USB keys reach the terminal window')
    mouse_leg()   # first: the windows are where the desktop put them
    interrupts('desktop: Ctrl-C on the USB keyboard ends a blocking run from the terminal window')
    press('alt', 'tab')
    time.sleep(0.5)
    mark = len(log_text())
    typed('zzz')
    time.sleep(1.5)
    check('zzz' not in log_text()[mark:], 'desktop: Alt+Tab from the USB keyboard takes focus off the terminal')
    # The cycle order is the desktop's own (it raises what it picks), so press until a key shows
    # on the console; nothing is entered into the other windows on the way.
    for _ in range(8):
        press('alt', 'tab')
        time.sleep(0.5)
        mark = len(log_text())
        typed('q')
        time.sleep(1)
        if 'q' in log_text()[mark:]:
            press('backspace')
            break
    echoes('Home', 'desktop: Alt+Tab comes round to the terminal again')
    unplug()
elif hub:
    hub_leg()
elif not empty:
    mark = len(log_text())
    typed('echo Usb')
    enter()
    after = log_text()[mark:]
    check('echo Usb' in after, 'usb: keys reach the line editor (shift held gives an uppercase byte)')
    check('\nUsb' in after.replace('\r', ''), 'usb: Enter runs the line')

    mark = len(log_text())
    typed('write usbtest hello')
    enter()
    typed('cat usbtst')
    press('left')
    press('left')
    typed('e')
    press('end')
    enter()
    after = log_text()[mark:]
    check('hello' in after and '[D' not in after,
          'usb: an arrow key edits the line, and a later command reads back what an earlier one wrote')
    interrupts('usb: Ctrl-C ends a blocking run')
    stick_leg()

    unplug()

if not hub:
    plug('3')
    echoes('Again', 'usb: the added keyboard types')
    unplug()
    plug('2')
    echoes('Third', 'usb: and so does the one added after it, on another port')

typed('halt')
try:
    enter()
except (OSError, RuntimeError):
    pass  # aarch64 exits the emulator on Enter's key-down, before its key-up can be sent

print()
if fails:
    print('FAILED: ' + '; '.join(fails))
    print(log_text()[-4000:])
    sys.exit(1)
print('every keystroke travelled usb-kbd -> xHCI interrupt-IN -> boot report -> decoder -> line editor')
sys.exit(0)
PYEOF

# Devices that are no keyboard (ADR-331). The keyboard plugged in later takes ports 3 and 2.
ODD_KEPT=(-device usb-tablet,bus=xhci.0,port=1)
ODD_EMPTY=(-device usb-tablet,bus=xhci.0,port=1 -device usb-hub,bus=xhci.0,port=4
           -audiodev none,id=oddsnd -device usb-audio,bus=xhci.0,port=4.1,audiodev=oddsnd
           -chardev null,id=oddser -device usb-serial,bus=xhci.0,port=4.2,chardev=oddser)

x86_leg() {  # kept | empty | desktop | hub
  local kbd=(-device usb-kbd,bus=xhci.0,id=usbkbd0,display=vga0) machine=q35
  [ "$1" = kept ] && kbd=("${ODD_KEPT[@]}" -device usb-kbd,bus=xhci.0,port=2,id=usbkbd0,display=vga0)
  if [ "$1" = empty ]; then kbd=("${ODD_EMPTY[@]}"); machine=q35,i8042=off; fi
  # The display comes first: a keyboard naming it before it exists is bound to nothing.
  [ "$1" = hub ] && kbd=(-device usb-hub,bus=xhci.0,port=1,id=hub0
                        -device usb-kbd,bus=xhci.0,port=1.2,id=usbkbd0,display=vga0)
  local gui=()
  [ "$1" = desktop ] && gui=(-device virtio-gpu-pci -device virtio-keyboard-pci -device virtio-tablet-pci)
  [ "$1" = desktop ] && kbd+=(-device usb-mouse,bus=xhci.0,port=2,id=usbmouse0)
  local stick_args=()
  [ "$1" = kept ] && make_stick
  hr; echo "==> x86-64 ($1): booting; the operator types on a USB keyboard behind qemu-xhci"; hr
  rm -f "$LOG" "$QMP"
  cp "$OVMF_VARS_PATH" "$VARS"
  qemu-system-x86_64 -machine "$machine" -m 256 -cpu qemu64,+smep -display none \
    -drive if=pflash,format=raw,unit=0,readonly=on,file="$OVMF_CODE_PATH" \
    -drive if=pflash,format=raw,unit=1,file="$VARS" \
    -drive if=none,id=boot,format=raw,file="$IMG" -device ide-hd,drive=boot,bus=ide.0,bootindex=0 \
    -vga none -device VGA,id=vga0 \
    ${gui[@]+"${gui[@]}"} -device qemu-xhci,id=xhci ${kbd[@]+"${kbd[@]}"} \
    ${stick_args[@]+"${stick_args[@]}"} \
    -serial "file:$LOG" \
    -qmp "unix:$QMP,server,nowait" &
  QEMU_PID=$!
  "$PY" "$BUILD/usbkbd-drive.py" "$QMP" "$LOG" vga0 "$1"
  local r=$?
  kill -9 "$QEMU_PID" 2>/dev/null
  wait "$QEMU_PID" 2>/dev/null
  if [ "$1" = kept ]; then stick_untouched || r=1; fi
  return "$r"
}
QEMU_PID=""
trap '[ -n "$QEMU_PID" ] && kill -9 "$QEMU_PID" 2>/dev/null; rm -f "$QMP"' EXIT

rc=0
x86_leg kept || rc=1
x86_leg empty || rc=1
x86_leg desktop || rc=1
x86_leg hub || rc=1
echo "  x86-64 : $([ "$rc" -eq 0 ] && echo PASS || echo FAIL)"

a_rc=0
if command -v qemu-system-aarch64 >/dev/null 2>&1; then
  hr; echo "==> aarch64: building WITH the interactive console, booting with a USB keyboard"; hr
  ( cd "$A64" && cargo build --features interactive ) || { echo "FAIL: aarch64 build"; a_rc=1; }
  if [ "$a_rc" -eq 0 ]; then
    # A direct -kernel ELF boot gets no DTB pointer; the machine declares itself over fw_cfg, as
    # in vm-e2e.sh (ADR-074), or the kernel finds no PCIe and no xHCI.
    DTBRAW="$A64/target/usbkbd-dtb-raw.bin"; DTBT="$A64/target/usbkbd-dtb.bin"
    qemu-system-aarch64 -machine virt,iommu=smmuv3,highmem-ecam=off,gic-version=2 \
      -global arm-smmuv3.stage=2 -cpu cortex-a72 -smp 4 -m 128M -nographic \
      -machine dumpdtb="$DTBRAW" >/dev/null 2>&1
    set -- $(od -An -tu1 -j4 -N4 "$DTBRAW")
    head -c $(( $1 << 24 | $2 << 16 | $3 << 8 | $4 )) "$DTBRAW" > "$DTBT"
    for mode in kept empty desktop hub; do
      kbd=(-device usb-kbd,bus=xhci.0,id=usbkbd0)
      [ "$mode" = kept ] && kbd=("${ODD_KEPT[@]}" -device usb-kbd,bus=xhci.0,port=2,id=usbkbd0)
      [ "$mode" = empty ] && kbd=("${ODD_EMPTY[@]}")
      [ "$mode" = hub ] && kbd=(-device usb-hub,bus=xhci.0,port=1,id=hub0
                                -device usb-kbd,bus=xhci.0,port=1.2,id=usbkbd0)
      gui=(); route=plain
      if [ "$mode" = desktop ]; then
        kbd=(-device usb-kbd,bus=xhci.0,id=usbkbd0,display=gpu0); route=gpu0
        kbd+=(-device usb-mouse,bus=xhci.0,port=2,id=usbmouse0)
        gui=(-device virtio-gpu-device,id=gpu0 -device virtio-keyboard-device -device virtio-tablet-device)
      fi
      stick_args=()
      [ "$mode" = kept ] && make_stick
      hr; echo "==> aarch64 ($mode)"; hr
      rm -f "$A64LOG" "$QMP"
      for d in scratch persist pci; do dd if=/dev/zero of="$A64/target/usbkbd-$d.img" bs=1048576 count=1 2>/dev/null; done
      qemu-system-aarch64 -machine virt,iommu=smmuv3,highmem-ecam=off,gic-version=2 \
        -global arm-smmuv3.stage=2 -cpu cortex-a72 -smp 4 -m 128M -display none \
        -semihosting-config enable=on,target=native \
        -kernel "$A64/target/aarch64-unknown-none-softfloat/debug/aletheia-kernel" \
        -global virtio-mmio.force-legacy=false \
        -drive "if=none,format=raw,file=$A64/target/usbkbd-scratch.img,id=blk0" -device virtio-blk-device,drive=blk0 \
        -drive "if=none,format=raw,file=$A64/target/usbkbd-persist.img,id=blk1" -device virtio-blk-device,drive=blk1 \
        -drive "if=none,format=raw,file=$A64/target/usbkbd-pci.img,id=pciblk0" \
        -device virtio-blk-pci,disable-legacy=on,iommu_platform=on,drive=pciblk0 \
        ${gui[@]+"${gui[@]}"} -device qemu-xhci,id=xhci ${kbd[@]+"${kbd[@]}"} \
        ${stick_args[@]+"${stick_args[@]}"} \
        -fw_cfg name=opt/org.aletheia/dtb,file="$DTBT" \
        -serial "file:$A64LOG" \
        -qmp "unix:$QMP,server,nowait" &
      QEMU_PID=$!
      "$PY" "$BUILD/usbkbd-drive.py" "$QMP" "$A64LOG" "$route" "$mode" || a_rc=1
      kill -9 "$QEMU_PID" 2>/dev/null
      wait "$QEMU_PID" 2>/dev/null
      if [ "$mode" = kept ]; then stick_untouched || a_rc=1; fi
    done
  fi
else
  echo "SKIP: no qemu-system-aarch64 (the aarch64 leg did NOT run)"
fi
echo "  aarch64: $([ "$a_rc" -eq 0 ] && echo PASS || echo FAIL)"
rc=$((rc + a_rc))

hr
if [ "$rc" -eq 0 ]; then
  echo "USBKBD-E2E: PASS"
else
  echo "USBKBD-E2E: FAIL"
fi
exit "$rc"
