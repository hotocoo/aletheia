#!/usr/bin/env bash
# Live GUI workflow gate for the aarch64 and RISC-V DT targets (ADR-127).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
[ -x "$HOME/.cargo/bin/cargo" ] && export PATH="$HOME/.cargo/bin:$PATH"

run_target() {
  local arch="$1" dir qemu machine cpu target elf img qmp ser log rootbin dtbraw dtb
  if [ "$arch" = aarch64 ]; then
    dir="$ROOT/kernel"; qemu=qemu-system-aarch64; target=aarch64-unknown-none-softfloat
    machine='virt,iommu=smmuv3,highmem-ecam=off,gic-version=2'; cpu=cortex-a72
    elf="$dir/target/$target/debug/aletheia-kernel"
  else
    dir="$ROOT/kernel-riscv64"; qemu=qemu-system-riscv64; target=riscv64gc-unknown-none-elf
    machine=virt; cpu=rv64; elf="$dir/target/$target/debug/aletheia-kernel-riscv64"
  fi
  command -v "$qemu" >/dev/null 2>&1 || { echo "DESKTOP-E2E-$arch: SKIP (missing $qemu)"; return 0; }

  echo "==> [$arch] build interactive kernel"
  (cd "$dir" && cargo build --features interactive)
  img="$dir/target/desktop-e2e.img"
  dd if=/dev/zero of="$img" bs=1048576 count=1 2>/dev/null
  local pciimg="$dir/target/desktop-e2e-pci.img"
  dd if=/dev/zero of="$pciimg" bs=1048576 count=1 2>/dev/null
  qmp="${TMPDIR:-/tmp}/aletheia-desktop-$arch-$$.qmp"; ser="${TMPDIR:-/tmp}/aletheia-desktop-$arch-$$.ser"
  log="$dir/target/desktop-e2e-$arch.log"; rm -f "$qmp" "$ser" "$log"
  rootbin="$dir/target/capvault-root.bin"
  printf 'aletheia-capvault-root-0123456789abcdef' | head -c 32 > "$rootbin"

  local -a args=("$qemu" -machine "$machine" -cpu "$cpu" -smp 4 -m 128M -display none -S
    -global virtio-mmio.force-legacy=false
    -drive "if=none,format=raw,file=$img,id=blk0" -device virtio-blk-device,drive=blk0
    -drive "if=none,format=raw,file=$pciimg,id=pciblk0" -device virtio-blk-pci,disable-legacy=on,iommu_platform=on,drive=pciblk0
    -device virtio-gpu-device,xres=640,yres=240 -device virtio-keyboard-device -device virtio-tablet-device
    -kernel "$elf" -chardev "socket,id=ser0,path=$ser,server=on,wait=off" -serial chardev:ser0
    -qmp "unix:$qmp,server,nowait")
  if [ "$arch" = aarch64 ]; then
    dtbraw="$dir/target/desktop-e2e-dtb-raw.bin"; dtb="$dir/target/desktop-e2e-dtb.bin"
    "$qemu" -machine "$machine" -global arm-smmuv3.stage=2 -cpu "$cpu" -smp 4 -m 128M \
      -device virtio-gpu-device,xres=640,yres=240 -device virtio-keyboard-device -device virtio-tablet-device \
      -machine dumpdtb="$dtbraw" >/dev/null 2>&1
    set -- $(od -An -tu1 -j4 -N4 "$dtbraw")
    local tsz=$(( $1 << 24 | $2 << 16 | $3 << 8 | $4 )); head -c "$tsz" "$dtbraw" > "$dtb"
    args+=( -global arm-smmuv3.stage=2 -fw_cfg "name=opt/org.aletheia/capvault-root,file=$rootbin" -fw_cfg "name=opt/org.aletheia/dtb,file=$dtb" )
  else
    args+=( -bios default )
  fi

  "${args[@]}" & local pid=$!
  # EXIT too: under `set -e` a failed step leaves the script, not the function.
  # shellcheck disable=SC2064
  trap "kill -9 $pid 2>/dev/null || true; rm -f '$qmp' '$ser'" RETURN EXIT

  python3 - "$qmp" "$ser" "$log" "$dir/target/desktop-e2e-$arch.ppm" "$ROOT/kernel-core/assets/wallpaper-640x240.bgr" <<'PY'
import json, re, socket, sys, threading, time
qmp, serial, log, shot, photo = sys.argv[1:]
def conn(path):
    end=time.time()+60
    while time.time()<end:
        s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)
        try: s.connect(path); return s
        except OSError: s.close(); time.sleep(.1)
    raise RuntimeError('socket timeout: '+path)
q=conn(qmp); qf=q.makefile('rwb'); qf.readline()
def qcmd(x):
    qf.write((json.dumps(x)+'\n').encode()); qf.flush()
    while True:
        m=json.loads(qf.readline())
        if 'return' in m or 'error' in m: return m
s=conn(serial); lf=open(log,'ab')
def rd():
    while True:
        try: b=s.recv(4096)
        except OSError: return
        if not b: return
        lf.write(b); lf.flush()
threading.Thread(target=rd,daemon=True).start()
def txt():
    try: return open(log,'rb').read().decode('utf-8','replace')
    except FileNotFoundError: return ''
def wait(needle, sec=180):
    end=time.time()+sec
    while time.time()<end:
        if needle in txt(): return True
        time.sleep(.2)
    return False
qcmd({'execute':'qmp_capabilities'}); qcmd({'execute':'cont'})
if not wait('Aletheia interactive console',240) or not wait('aletheia>',60):
    raise RuntimeError('interactive console/prompt did not start')
def send(events):
    r=qcmd({'execute':'input-send-event','arguments':{'events':events}})
    if 'error' in r: raise RuntimeError(r['error'])
    time.sleep(.15)
def key(k):
    send([{'type':'key','data':{'down':True,'key':{'type':'qcode','data':k}}},{'type':'key','data':{'down':False,'key':{'type':'qcode','data':k}}}])
def keys(s):
    for c in s:
        key(c.lower() if c.isalpha() else ('spc' if c==' ' else 'ret'))
def command(c):
    n=len(txt()); s.sendall(c.encode()+b'\r'); end=time.time()+30
    while time.time()<end:
        tail=txt()[n:]
        # The startup prompt can race this first command: wait for command-owned output as well,
        # rather than mistaking the prompt printed before the UART interrupt path was armed for
        # the response to this command.
        if 'session:' in tail and 'aletheia>' in tail: return tail
        time.sleep(.1)
    raise RuntimeError('serial command timed out: '+c)
# The machine is ASYNCHRONOUS: a QMP-injected event reaches the device, and the desktop's pump
# picks it up on its own tick. Asking once and asserting is a race that a loaded runner loses, so
# every assertion about a device event re-reads the machine's own readout until it agrees or a
# bound is spent. The bound is what turns "slow" into a failure instead of a hang.
def eventually(pred, why, secs=20):
    end=time.time()+secs; last=''
    while time.time()<end:
        last=command('input')
        if pred(last): return last
    raise RuntimeError('the machine never reported '+why+': '+last[-300:])
t=txt(); assert '[desktop] LIVE:' in t; assert 'ALL 10 INPUT-HARDWARE INVARIANTS HOLD' in t
# The photograph behind the wallpaper (ADR-175) must reach the DISPLAY, not just the model: dump
# the scanout through QMP and count the pixels that equal the asset's pixel at the same place.
# Windows cover part of it and the panel's ink border covers the edge, so the bound is a share,
# and a 1-bit desktop (no photo) matches almost nothing.
def photo_share():
    r=qcmd({'execute':'screendump','arguments':{'filename':shot}})
    if 'error' in r: raise RuntimeError(r['error'])
    raw=open(shot,'rb').read(); parts=raw.split(b'\n',3)
    w,h=map(int,parts[1].split()); px=parts[3]; bgr=open(photo,'rb').read()
    assert (w,h)==(640,240), (w,h)
    hit=sum(1 for i in range(w*h) if px[3*i]==bgr[3*i+2] and px[3*i+1]==bgr[3*i+1] and px[3*i+2]==bgr[3*i])
    return hit/(w*h)
share=0.0
for _ in range(50):
    share=photo_share()
    if share>=0.25: break
    time.sleep(.2)
print(f'wallpaper photo share of the scanout: {share:.1%} ({shot})')
assert share>=0.25, f'the photograph did not reach the display: {share:.1%} of pixels match'
o=command('input'); m=re.search(r'events posted (\d+) dropped (\d+)',o); assert m and m.group(1)=='0' and m.group(2)=='0'
send([{'type':'abs','data':{'axis':'x','value':16384}},{'type':'abs','data':{'axis':'y','value':16384}}])
eventually(lambda o: 'cursor: (320, 120) shown' in o, 'the pointer move')
send([{'type':'btn','data':{'button':'left','down':True}}]); send([{'type':'btn','data':{'button':'left','down':False}}])
eventually(lambda o: re.search(r'focus: surface \d+ \(0 queued\)',o) is not None, 'the click')
keys('help\n'); assert wait('commands:',30)
# Scrollback (ADR-322): `help` pushed rows off the terminal's top. Shift+PageUp and the wheel
# bring them back onto the DISPLAY; going down or typing returns the view to the bottom.
def term_px():
    r=qcmd({'execute':'screendump','arguments':{'filename':shot+'.scroll'}})
    if 'error' in r: raise RuntimeError(r['error'])
    px=open(shot+'.scroll','rb').read().split(b'\n',3)[3]
    return b''.join(px[(y*640+300)*3:(y*640+620)*3] for y in range(70,166))
def shows(pred, why):
    end=time.time()+20
    while time.time()<end:
        if pred(term_px()): return
        time.sleep(.2)
    raise RuntimeError('scrollback: '+why)
def combo(ks):
    send([{'type':'key','data':{'down':True,'key':{'type':'qcode','data':k}}} for k in ks])
    send([{'type':'key','data':{'down':False,'key':{'type':'qcode','data':k}}} for k in reversed(ks)])
def wheel(way):
    for down in (True,False): send([{'type':'btn','data':{'button':'wheel-'+way,'down':down}}])
def settled():
    # The console may still be printing on a loaded host: two equal looks a second apart.
    end=time.time()+60; last=term_px()
    while time.time()<end:
        time.sleep(1); now=term_px()
        if now==last and txt().rstrip().endswith('aletheia>'): break
        last=now
    return last
bottom=settled()
combo(['shift','pgup']); shows(lambda p: p!=bottom, 'Shift+PageUp showed nothing new')
combo(['shift','pgdn']); shows(lambda p: p==bottom, 'Shift+PageDown did not return to the bottom')
wheel('up'); shows(lambda p: p!=bottom, 'the wheel did not scroll back')
wheel('down'); shows(lambda p: p==bottom, 'the wheel down did not return')
combo(['shift','pgup']); shows(lambda p: p!=bottom, 'the second Shift+PageUp')
key('x'); key('backspace'); shows(lambda p: p==bottom, 'typing did not return the view')
print('terminal scrollback: PASS')
# Ctrl-C from the virtio keyboard ends a blocking run started in the terminal window (ADR-303).
# `draw nap` only sleeps, so nothing but the chord ends it inside the wait.
# Each key waits for its echo: a burst longer than the device's queue is dropped by the device.
n=len(txt()); line='run draw nap'
for i,c in enumerate(line):
    keys(c)
    end=time.time()+30
    while time.time()<end and line[:i+1] not in txt()[n:]: time.sleep(.05)
keys('\n'); assert wait('a blocking run is on',30), 'the blocking run did not start'
def chord(down, ks):
    send([{'type':'key','data':{'down':down,'key':{'type':'qcode','data':k}}} for k in ks])
chord(True,['ctrl','c']); chord(False,['c','ctrl'])
assert wait('interrupted by the operator',30), 'Ctrl-C on the virtio keyboard did not end the run'
# Exercise a desktop-only action through the real keyboard path; Alt+F9 must be consumed by the desktop.
send([{'type':'key','data':{'down':True,'key':{'type':'qcode','data':'alt'}}},{'type':'key','data':{'down':True,'key':{'type':'qcode','data':'f9'}}},{'type':'key','data':{'down':False,'key':{'type':'qcode','data':'f9'}}},{'type':'key','data':{'down':False,'key':{'type':'qcode','data':'alt'}}}])
eventually(lambda o: 'windows:' in o, 'the window set after Alt+F9')
# A program's own window (ADR-215): `draw` runs in the background and animates a framed scene in
# a window the desktop opens for it. The pixels must reach the DISPLAY: the scanout changes by
# thousands of pixels when it appears, keeps changing while the bar moves, and goes back when the
# program is killed and its window closes.
def frame_px(tag):
    path=shot+'.'+tag
    r=qcmd({'execute':'screendump','arguments':{'filename':path}})
    if 'error' in r: raise RuntimeError(r['error'])
    parts=open(path,'rb').read().split(b'\n',3)
    return parts[3]
def changed(a,b):
    return sum(1 for i in range(0,len(a),3) if a[i:i+3]!=b[i:i+3])
def wait_from(n, needle, secs):
    end=time.time()+secs
    while time.time()<end:
        if needle in txt()[n:]: return True
        time.sleep(.2)
    return False
def serial(c, needle, secs=30):
    n=len(txt()); s.sendall(c.encode()+b'\r'); end=time.time()+secs
    while time.time()<end:
        if needle in txt()[n:]: return
        time.sleep(.1)
    raise RuntimeError('serial command did not answer: '+c)
before=frame_px('before')
serial('start draw','running in the background')
time.sleep(2); during=frame_px('during'); time.sleep(1.5); later=frame_px('later')
# Input (ADR-216): the window took the keyboard when it opened; `q` typed on the virtio keyboard
# reaches the program, which ends itself and takes its window with it.
# Pointer (ADR-217): a click at scanout (200, 100) lands at x = 40 in the window, which opens at
# (160, 40); draw reports the last click's x in its exit status (1000 + x).
send([{'type':'abs','data':{'axis':'x','value':10240}},{'type':'abs','data':{'axis':'y','value':13654}}])
time.sleep(.5)
send([{'type':'btn','data':{'button':'left','down':True}}]); send([{'type':'btn','data':{'button':'left','down':False}}])
time.sleep(1)
n0=len(txt()); key('q')
if not wait_from(n0,'exited with status 1040',30):
    raise RuntimeError('the click and the key at the program window did not reach the program: '+txt()[n0:][-300:])
time.sleep(1.5); after=frame_px('after')
opened, moving, left = changed(before,during), changed(during,later), changed(before,after)
print(f'program window: {opened} px changed when it opened, {moving} while it ran, {left} left after it closed')
assert opened>=4000, f'the program window did not reach the display ({opened} px)'
assert moving>0, 'the program window did not animate'
assert left*3<opened, f'the program window did not go away ({left} of {opened} px still changed)'
# Colour (ADR-218): `draw colour` presents RGB332, and the display must show it in colour. Pure
# red (255, 0, 0) is a pixel neither the one-bit desktop nor the photograph (every channel capped
# below 0xFF) ever produces; the red band of a 160 x 96 frame is thousands of them.
def red_px(px):
    return sum(1 for i in range(0,len(px),3) if px[i]==255 and px[i+1]==0 and px[i+2]==0)
serial('start draw colour','running in the background')
time.sleep(2); red=red_px(frame_px('colour'))
print(f'colour window: {red} pure red px on the display')
assert red>=2000, f'the colour frame did not reach the display in colour ({red} red px)'
n0=len(txt()); key('q')
if not wait_from(n0,'exited with status 113',30):
    raise RuntimeError('draw colour did not end on q')
# A game (ADR-222): `snake` runs in its own colour window - its yellow head (255, 255, 0) and grey
# wall reach the display - takes `w` as a turn, and ends itself when it hits the wall, reporting
# 2000 + its score as its exit status.
def colour_px(px, rgb):
    return sum(1 for i in range(0,len(px),3) if (px[i],px[i+1],px[i+2])==rgb)
n0=len(txt())
serial('start snake','running in the background')
time.sleep(1.5); shot_px=frame_px('snake')
head, wall = colour_px(shot_px,(255,255,0)), colour_px(shot_px,(146,146,170))
print(f'snake window: {head} head px, {wall} wall px on the display')
assert head>=16 and wall>=400, f'the game did not reach the display ({head} head, {wall} wall px)'
key('w')
if not wait_from(n0,'(snake) ended',90) or not wait_from(n0,'snake exited with status 2',10):
    raise RuntimeError('snake did not end on its own: '+txt()[n0:][-300:])
time.sleep(.2)  # the rest of the number
m=re.search(r'snake exited with status (\d+)',txt()[n0:])
assert m and 2000<=int(m.group(1))<2100, 'snake did not report a score: '+txt()[n0:][-300:]
print(f'snake ended with status {m.group(1)}')
# The editor (ADR-320): `edit` is typed into through the virtio keyboard and clicked, saves, asks
# once before dropping an unsaved `k`, and the object the console prints is exactly what was meant.
def press(*ks):
    chord(True,list(ks)); chord(False,list(reversed(ks)))
def typed(text):
    for c in text: press('ret' if c=='\n' else c)
n0=len(txt()); serial('start edit memo','running in the background')
time.sleep(3)
typed('helo'); press('left'); typed('l'); press('end'); typed('\nwrld'); press('home'); press('right'); typed('o')
press('pgup'); press('end'); typed('s'); press('pgdn'); typed('sz'); press('left'); press('delete')
typed('q'); press('backspace')
time.sleep(1)
# The window opens at (160, 40); text starts below its 10-pixel title band. Row 0, column 1.
send([{'type':'abs','data':{'axis':'x','value':(172*32768)//640+1}},{'type':'abs','data':{'axis':'y','value':(54*32768)//240+1}}])
time.sleep(.5)
send([{'type':'btn','data':{'button':'left','down':True}}]); send([{'type':'btn','data':{'button':'left','down':False}}])
time.sleep(1)
typed('y'); press('ctrl','s')
assert wait_from(n0,'a background program wrote memo',30), 'the save did not reach the console: '+txt()[n0:][-300:]
typed('k'); press('ctrl','q'); time.sleep(1)
assert 'edit exited' not in txt()[n0:], 'one Ctrl+Q dropped unsaved text: '+txt()[n0:][-300:]
press('ctrl','q')
assert wait_from(n0,'edit exited with status 15',30), 'the editor did not quit with 15 bytes: '+txt()[n0:][-300:]
n0=len(txt()); s.sendall(b'cat memo\r')
assert wait_from(n0,'aletheia>',30)
got=txt()[n0:].replace('\r','')
print(f'cat memo: {got!r}')
assert '\nhyellos\nworlds\n' in got, 'the saved object is not what was typed'
# A blocking run a person is using outlives the budgets (ADR-328): the editor sits idle past the
# 60 s sleep budget, on the guest's own clock, then still has its text and saves it.
def guest_secs():
    n=len(txt()); s.sendall(b'uptime\r'); assert wait_from(n,'aletheia>',30)
    return int(re.search(r'\((\d+) ns since boot',txt()[n:]).group(1))//10**9
before=guest_secs()
n0=len(txt()); serial('run edit memo2','a blocking run is on')
time.sleep(3); typed('ab'); time.sleep(100)
typed('c'); press('ctrl','s'); time.sleep(1); press('ctrl','q')
assert wait_from(n0,'edit exited with status 3',60), 'run edit did not survive the idle: '+txt()[n0:][-300:]
idled=guest_secs()-before
assert idled>80, f'only {idled} guest seconds passed: not past the old budget'
n0=len(txt()); s.sendall(b'cat memo2\r'); assert wait_from(n0,'aletheia>',30)
assert '\nabc\n' in txt()[n0:].replace('\r',''), 'the blocking editor lost text: '+txt()[n0:][-300:]
print(f'run edit kept its text over {idled} guest seconds: PASS')
print('DESKTOP LIVE E2E: PASS')
PY
  kill -9 "$pid" 2>/dev/null || true; trap - RETURN EXIT; rm -f "$qmp" "$ser"
  echo "DESKTOP-E2E-$arch: PASS"
}

run_target aarch64
run_target riscv64
echo "DESKTOP-E2E-DT: PASS"
