#!/usr/bin/env bash
# Interactive-console end-to-end gate, all three targets (REQ-CON-001, ADR-044).
#
# Every other gate proves the OS behaves while it BOOTS. This one proves it behaves while somebody
# is USING it: each kernel is built with `--features interactive`, so after the invariant suites it
# hands the machine to the serial line instead of exiting — and then a scripted operator types at
# it. That is the difference between an OS that runs a proof and an OS you can run.
#
# A session still has an exit-code contract, because `halt` is a command: the guest halts through the
# same path the gates use (semihosting / SiFive test / isa-debug-exit), so a wedged console fails as a
# timeout instead of hanging CI forever.
#
# Per target, TWO sessions against the SAME persistent disk:
#   1. an operator writes an object through the console, reads it back, halts
#   2. the machine boots again and `cat`s it — what was typed survived a reboot
#
# The x86-64 leg SKIPs (never silently passes) when the host lacks OVMF or mtools.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# Honor the per-crate nightly via the rustup shim (a Homebrew cargo earlier in PATH ignores
# rust-toolchain.toml and cross-builds for the host — see scripts/vm-e2e.sh).
if [ -x "$HOME/.cargo/bin/cargo" ]; then export PATH="$HOME/.cargo/bin:$PATH"; fi

# What the scripted operator types, and what must come back. The body is 30 bytes; the gate asserts
# the exact count so a silently truncated line cannot pass as a write.
BODY="the OS you can sit in front of"
WROTE="wrote 30 bytes to manifesto"
# `kernel_core::jobs::RUNNING_NOTICE`: the console is watching for Ctrl-C.
RUNNING_NOTICE="console: a blocking run is on"

# Drive one session: boot the machine, WAIT FOR ITS PROMPT, then type.
#
# Waiting rather than sleeping is not politeness, it is correctness. A byte typed before the console
# exists is not merely early: on x86-64 the boot's `serial::init` CLEARS the receive FIFO, so those
# keystrokes are destroyed rather than queued, and a fixed sleep turns the whole gate into a race
# against however long the invariant suites take on that host. The operator here does what a human
# does — waits to see `aletheia> `, then types one line at a time.
#
# The caller puts the QEMU argv in SESSION_ARGV before calling. A nameref (`local -n`) would read
# better and does NOT work here: macOS ships bash 3.2, where namerefs do not exist and every leg
# fails with "local: -n: invalid option" — a global array is the portable spelling.
#
# $1 = log path, $2 = timeout seconds, rest = the lines to type.
# Sets CONSOLE_RC to the guest's exit code.
CONSOLE_RC=0
SESSION_ARGV=()
prompt_count() {
  # `grep -c` prints 0 and EXITS 1 when there is no match, so `|| echo 0` would print a SECOND zero
  # and every later `[ "$n" -ge ... ]` would die with "integer expression expected".
  local n
  n="$(grep -cE "aletheia> |password: " "$1" 2>/dev/null)"
  printf '%s' "${n:-0}"
}
drive_session() {
  local log="$1" boot_timeout="$2"; shift 2
  local fifo; fifo="$(mktemp -u)"
  mkfifo "$fifo"
  : > "$log"

  # Hold the FIFO open from this shell, so QEMU never sees EOF between lines.
  exec 3<>"$fifo"
  "${SESSION_ARGV[@]}" < "$fifo" > "$log" 2>&1 &
  local qpid=$!
  ( sleep "$boot_timeout"; kill -9 "$qpid" 2>/dev/null ) &
  local wpid=$!

  # The machine is ready when it has printed a prompt.
  local waited=0
  while ! grep -q "aletheia> " "$log" 2>/dev/null; do
    kill -0 "$qpid" 2>/dev/null || break        # it died; the assertions will say why
    sleep 1
    waited=$((waited + 1))
    [ "$waited" -ge "$boot_timeout" ] && break
  done

  for line in "$@"; do
    # Sample the prompt count BEFORE typing, not after. Sampling after is a race: if the guest has
    # already answered and printed its next prompt by the time the sample is taken, `want` is one too
    # high, that command spins its full timeout, and every later command inherits the skew — six
    # commands x 30s is exactly the watchdog, which is how this presented (a session that answered
    # every command and then "never received" the last one).
    # `+N` is not typed: the operator waits N seconds, so a clock that stops while idle shows (ADR-200).
    if [[ "$line" =~ ^\+([0-9]+)$ ]]; then sleep "${BASH_REMATCH[1]}"; continue; fi
    # `@COMMAND@TYPED` (ADR-293): start a blocking run, and type TYPED (with `\r`, `\x03`) only once
    # the console says the run is on. It is not waited for by a fixed sleep: a run is short, so the
    # notice is polled for often.
    if [[ "$line" =~ ^@([^@]+)@(.*)$ ]]; then
      local command="${BASH_REMATCH[1]}" typed="${BASH_REMATCH[2]}" before after tries=0
      before="$(grep -ac "$RUNNING_NOTICE" "$log")"
      after=$(( $(prompt_count "$log") + 2 ))
      printf '%s\r' "$command" >&3
      while [ "$(grep -ac "$RUNNING_NOTICE" "$log")" -le "$before" ]; do
        kill -0 "$qpid" 2>/dev/null || break
        sleep 0.02
        tries=$((tries + 1))
        [ "$tries" -ge 1500 ] && break
      done
      printf '%b' "$typed" >&3
      tries=0
      while [ "$(prompt_count "$log")" -lt "$after" ]; do
        kill -0 "$qpid" 2>/dev/null || break
        sleep 1
        tries=$((tries + 1))
        [ "$tries" -ge 30 ] && break
      done
      continue
    fi
    local want cur spun=0
    want=$(( $(prompt_count "$log") + 1 ))
    printf '%s\r' "$line" >&3
    # `halt` is the one command that does NOT print another prompt — waiting for one would just
    # burn the timeout on every session.
    [ "$line" = "halt" ] && break
    while : ; do
      cur="$(prompt_count "$log")"
      [ "$cur" -ge "$want" ] && break
      kill -0 "$qpid" 2>/dev/null || break
      sleep 1
      spun=$((spun + 1))
      [ "$spun" -ge 30 ] && break
    done
  done

  wait "$qpid"; CONSOLE_RC=$?
  kill "$wpid" 2>/dev/null
  exec 3>&-
  rm -f "$fifo"
}

fail=0
declare -a RESULTS=()

# Assert one session's transcript. $1 = label, $2 = exit code, $3 = expected code, $4 = log,
# $5 = "first" | "second".
check_session() {
  local label="$1" code="$2" want="$3" log="$4" phase="$5" bad=0
  [ "$code" -eq "$want" ] || { echo "  FAIL [$label/$phase] exit $code, expected $want"; bad=1; }
  grep -q "Aletheia interactive console" <<<"$log" || { echo "  FAIL [$label/$phase] the console never started"; bad=1; }
  grep -q "aletheia> "                   <<<"$log" || { echo "  FAIL [$label/$phase] no prompt was printed"; bad=1; }
  grep -q "halting."                     <<<"$log" || { echo "  FAIL [$label/$phase] halt did not run"; bad=1; }
  grep -q "persistent virtio-blk device" <<<"$log" || { echo "  FAIL [$label/$phase] the console did not choose the persistent disk"; bad=1; }
  # ADR-265: the gated machine has an entropy source, so its ports and sequence numbers are keyed
  # from it; a clock-seeded secret, or a printed next port, fails here.
  if [ "$phase" = first ]; then
    grep -q "ports and sequence numbers keyed from the entropy source" <<<"$log" \
      || { echo "  FAIL [$label/$phase] net did not report a secret keyed from the entropy source"; bad=1; }
  fi
  # An interactive boot pays for contracts, not storms (ADR-163): the image SAYS which proofs it
  # deferred, and none of the deferred families' markers appear - the gate image proves those.
  grep -q "\[boot\] deferred in this interactive image (ADR-163): bench, soak, mlrisk-stress, wmstorm, schedstorm, fsstorm, shellstorm" <<<"$log" \
    || { echo "  FAIL [$label/$phase] the interactive boot did not say which proofs it deferred"; bad=1; }
  for fam in bench soak mlrisk-stress wmstorm schedstorm fsstorm shellstorm; do
    grep -q "^\[$fam\] ALL " <<<"$log" && { echo "  FAIL [$label/$phase] the interactive boot ran the deferred $fam suite"; bad=1; }
  done
  grep -q "\[cap\] ALL .* CAPABILITY-LIFETIME INVARIANTS HOLD" <<<"$log" || { echo "  FAIL [$label/$phase] the interactive boot skipped a contract suite"; bad=1; }
  grep -q "\[policy\] ALL 8 POLICY INVARIANTS HOLD" <<<"$log" || { echo "  FAIL [$label/$phase] the interactive boot skipped the policy contract"; bad=1; }
  if [ "$phase" = "first" ]; then
    grep -q "commands:" <<<"$log" || { echo "  FAIL [$label/first] help did not answer"; bad=1; }
    grep -q "$WROTE"    <<<"$log" || { echo "  FAIL [$label/first] the write was not accepted"; bad=1; }
    grep -q "$BODY"     <<<"$log" || { echo "  FAIL [$label/first] the object did not read back"; bad=1; }
    # The command set an operator actually works with (REQ-CON-005, ADR-051). Each of these is a
    # DIFFERENT path through the namespace - read-modify-write, copy, rename, create, search,
    # non-text inspection - and a console that only writes and reads is not one you can work in.
    grep -q "capability-secure microkernel" <<<"$log" || { echo "  FAIL [$label/first] ver did not answer"; bad=1; }
    # The LIVE desktop, if this machine brought one up (ADR-085): `input` is answered from the
    # model the PUMP is mutating, so a readout naming every window and the focused terminal is
    # evidence that the timer fired and the pump ran without taking the fatal branch of an IRQ
    # path that is fatal by default for everything it does not name.
    if grep -q "\[desktop\] LIVE" <<<"$log"; then
      grep -q "windows: 5 open" <<<"$log" || { echo "  FAIL [$label/first] the live desktop did not report its five windows"; bad=1; }
      grep -q "focus: surface 2" <<<"$log" || { echo "  FAIL [$label/first] the terminal window did not hold focus"; bad=1; }
      grep -q "session: held" <<<"$log" || { echo "  FAIL [$label/first] the input session was not reported"; bad=1; }
    fi
    grep -q "blocks of "  <<<"$log" || { echo "  FAIL [$label/first] lsblk did not report the device"; bad=1; }
    grep -q "manifesto is now" <<<"$log" || { echo "  FAIL [$label/first] append did not extend the object"; bad=1; }
    grep -q "manifesto -> copy" <<<"$log" || { echo "  FAIL [$label/first] cp did not copy"; bad=1; }
    grep -q "copy -> backup" <<<"$log" || { echo "  FAIL [$label/first] mv did not rename"; bad=1; }
    grep -q "created marker" <<<"$log" || { echo "  FAIL [$label/first] touch did not create"; bad=1; }
    grep -q "work in"     <<<"$log" || { echo "  FAIL [$label/first] grep found nothing it should have"; bad=1; }
    grep -q "device flushed" <<<"$log" || { echo "  FAIL [$label/first] sync did not report"; bad=1; }
    # System 1 is consulted during the machine's life, not only at boot (ADR-199): two runs of real
    # user-mode tasks, each admitted through the resident advisor, under the live desktop.
    [ "$(grep -c "every task ran in its own address space and exited" <<<"$log")" -ge 2 ] \
      || { echo "  FAIL [$label/first] tasks did not run and exit twice"; bad=1; }
    grep -q "tasks: 2 user-mode task(s) admitted: advisor said" <<<"$log" || { echo "  FAIL [$label/first] tasks did not report the advisor's answers"; bad=1; }
    grep -q "FAILED:" <<<"$log" && { echo "  FAIL [$label/first] a tasks run reported a failure"; bad=1; }
    # A program from the namespace runs as a user-mode task (ADR-201): the seeded `hello` sums
    # 1..10 in user mode and exits with 55, twice; text and missing objects are refused by name.
    [ "$(grep -Ec "run: hello exited with status 55 after [0-9]+ slice\(s\)" <<<"$log")" -ge 2 ] \
      || { echo "  FAIL [$label/first] run hello did not exit with status 55 twice"; bad=1; }
    # And a program speaks (ADR-204): `hello` writes its line through SYS_WRITE_CONSOLE.
    grep -q "run: hello said:" <<<"$log" && grep -q "^hello from user mode" <<<"$log" \
      || { echo "  FAIL [$label/first] hello's line did not reach the console"; bad=1; }
    # And arguments (ADR-206): what follows the name reaches the program, which greets it back.
    grep -q "^hello from user mode: to the world" <<<"$log" \
      || { echo "  FAIL [$label/first] hello was not handed its arguments"; bad=1; }
    # And a program with real mutable globals (ADR-210): `counter` counts in .data and .bss and
    # reads an object into a global buffer on its writable page.
    grep -q "^counter read: $BODY" <<<"$log" \
      || { echo "  FAIL [$label/first] counter did not read into its writable page"; bad=1; }
    # 55 is what its counters reach (.data 40 + 15 ticks); it adds the object's length to that, and
    # `manifesto` has been appended to by this session, so the status is 55 + whatever it read.
    local counted; counted="$(grep -Eo "run: counter exited with status [0-9]+" <<<"$log" | tail -1 | grep -Eo "[0-9]+$")"
    { [ -n "$counted" ] && [ "$counted" -gt 55 ]; } \
      || { echo "  FAIL [$label/first] counter did not count in its globals (status '${counted}')"; bad=1; }
    # And a program reads the namespace (ADR-207): `show` prints the object the operator wrote.
    grep -q "run: show said:" <<<"$log" && [ "$(grep -c "^$BODY" <<<"$log")" -ge 2 ] \
      || { echo "  FAIL [$label/first] show did not print manifesto"; bad=1; }
    # And a program writes the object it was started on (ADR-286): `sort` reverses the two lines.
    grep -q "run: sort wrote 1 time(s)" <<<"$log" \
      && grep -A1 "^and work in" <<<"$log" | grep -q "^$BODY" \
      || { echo "  FAIL [$label/first] sort did not write its object back in order"; bad=1; }
    # And a background job writes the object `start` named (ADR-300), through this machine's own
    # console and job table, and the console says so.
    grep -q "jobs: a background program wrote jobsorted" <<<"$log" \
      && grep -Eq "job [0-9]+ \\(sort\\) ended:" <<<"$log" \
      || { echo "  FAIL [$label/first] a background sort did not write its object"; bad=1; }
    # The console puts a run's output into an object (ADR-310): `>` writes it, `>>` appends, and a
    # program that faults leaves it as it was, so the last append makes exactly three copies.
    local one; one="$(grep -aEo "run: [0-9]+ byte\(s\) of output into shown" <<<"$log" | head -1 | grep -Eo "[0-9]+")"
    { [ -n "$one" ] \
      && grep -aq "run: $one byte(s) of output into shown, now $one byte(s)" <<<"$log" \
      && grep -aq "run: shown left as it was: the program did not exit" <<<"$log" \
      && grep -aq "run: $one byte(s) of output into shown, now $((one * 3)) byte(s)" <<<"$log"; } \
      || { echo "  FAIL [$label/first] a run's output was not redirected into an object"; bad=1; }
    # And one program's output is the next one's input (ADR-314): `sort`, given no object, prints
    # what `show` wrote in order, and the console puts that into an object.
    { [ -n "$one" ] \
      && grep -aq "run: $one byte(s) of show's output into sort" <<<"$log" \
      && grep -aq "run: $one byte(s) of output into piped, now $one byte(s)" <<<"$log" \
      && grep -a -A3 "aletheia> cat piped" <<<"$log" | grep -a -A1 "^and work in" | grep -aq "^$BODY"; } \
      || { echo "  FAIL [$label/first] a program's output was not piped into the next"; bad=1; }
    grep -q "run: hello admitted: advisor said" <<<"$log" || { echo "  FAIL [$label/first] run did not report the advisor's answer"; bad=1; }
    # And a program that executes an undefined instruction costs that task, never the machine
    # (ADR-202): twice, each terminated by the supervisor, and `hello` still runs afterwards.
    [ "$(grep -Ec "run: trap TERMINATED \(user-permission\) after [0-9]+ slice\(s\); the machine continues" <<<"$log")" -ge 2 ] \
      || { echo "  FAIL [$label/first] run trap was not contained twice"; bad=1; }
    [ "$(grep -Ec "run: hello exited with status 55 after [0-9]+ slice\(s\)" <<<"$log")" -ge 3 ] \
      || { echo "  FAIL [$label/first] hello did not run again after trap was contained"; bad=1; }
    # Ctrl-C ends a blocking run (ADR-293): all four programs by name, and the line typed during
    # the run, before the Ctrl-C, is kept and runs afterwards.
    [ "$(grep -ac "run: spin TERMINATED (interrupted by the operator)" <<<"$log")" -eq 4 ] \
      || { echo "  FAIL [$label/first] Ctrl-C did not end the blocking run by name"; bad=1; }
    sed -n '/interrupted by the operator/,$p' <<<"$log" | grep -a "wrote 4 bytes to during" >/dev/null \
      || { echo "  FAIL [$label/first] the line typed during the interrupted run did not execute"; bad=1; }
    grep -aq "wrote 4 bytes to charged" <<<"$log" \
      || { echo "  FAIL [$label/first] the line typed during run spin did not execute"; bad=1; }
    # A program that never yields is preempted by the timer and abandoned at its budget (ADR-203),
    # under the live desktop, and the console answers the next command.
    grep -Eq "run: spin did not exit: abandoned after [0-9]+ slice\(s\), 64 of them ended by the timer; the machine continues" <<<"$log" \
      || { echo "  FAIL [$label/first] run spin was not preempted and abandoned"; bad=1; }
    # Programs run together (ADR-212): a spinner started first never yields, yet hello and trap
    # finish before it is abandoned (trap in its first slice) - they took turns on the CPU, each in its own address space.
    grep -q "together: 3 programs admitted: advisor said" <<<"$log" \
      && grep -Eq "together: finished in order: (hello trap|trap hello) spin" <<<"$log" \
      || { echo "  FAIL [$label/first] together did not interleave spin, hello and trap"; bad=1; }
    # Programs left running (ADR-213): `start` gives the console back at once, the spinner keeps
    # running while the operator types, `hello` ends on its own and is reported, `kill` ends the
    # spinner - and the `mem` readings around all of it still agree.
    grep -Eq "start: spin is job [0-9]+, running in the background: advisor said" <<<"$log" \
      && grep -Eq "job [0-9]+ \\(hello\\) ended:" <<<"$log" \
      && grep -Eq "  job [0-9]+  spin  [1-9][0-9]* slice\(s\) so far" <<<"$log" \
      && grep -Eq "kill: job [0-9]+ \(spin\) ended by the operator after [1-9][0-9]* slice\(s\)" <<<"$log" \
      && grep -q "jobs: no program is running in the background" <<<"$log" \
      || { echo "  FAIL [$label/first] start/jobs/kill did not run a program in the background"; bad=1; }
    # While a job is live the console busy-polls instead of sleeping (ADR-213): every pass of that
    # loop must allocate nothing net, so two heap readings two seconds apart, with only the spinner
    # running, are equal.
    local jobheap; jobheap="$(python3 -c '
import re, sys
t = sys.stdin.read()
t = t[t.find("start hello"):]
used = re.findall(r"heap: (\d+) B used", t)[:2]
print("ok" if len(used) == 2 and used[0] == used[1] else "drift %s" % used)
' <<<"$log")"
    [ "$jobheap" = ok ] || { echo "  FAIL [$label/first] the console's polling with a job live changed the heap ($jobheap)"; bad=1; }
    # A program draws into its own window (ADR-215): while `draw` runs the desktop holds one more
    # managed window than it booted with, and `kill draw` closes it again. A target this gate boots
    # without a desktop refuses the frame, and `draw` ends on its own with status 0.
    local drew; drew="$(python3 -c '
import re, sys
t = sys.stdin.read()
t = t[t.find("start draw"):]
w = re.findall(r"windows: (\d+) open, (\d+) closed", t)[:2]
ok = len(w) == 2 and int(w[0][0]) == int(w[1][0]) + 1 and int(w[1][1]) == int(w[0][1]) + 1
ok = ok and "(draw) ended by the operator" in t
# A target booted with no desktop refuses the frame: draw then ends on its own, status 0.
headless = "no machine input session" in t and re.search(r"\(draw\) ended:\s+run: draw exited with status 0", t)
print("ok" if ok or headless else "no %s" % w)
' <<<"$log")"
    [ "$drew" = ok ] || { echo "  FAIL [$label/first] draw did not open its window while running and close it when killed ($drew)"; bad=1; }
    # Turns follow weights (ADR-239): the older of two spinners set to weight 1, the newer left at
    # the default 4, across two idle seconds; the newer gets at least twice the older's new turns,
    # and the older still gets some. Job ids differ between machines, so the order decides.
    local share; share="$(python3 -c '
import re, sys
t = sys.stdin.read()
t = t[t.find("weight spin 1"):]
m = [(int(a), int(b)) for a, b in re.findall(r"job (\d+)\s+spin\s+(\d+) slice", t)][:4]
a, b = dict(m[:2]), dict(m[2:])
if len(m) < 4 or set(a) != set(b) or len(a) != 2:
    print("no listings %s" % m)
else:
    old, new = sorted(a)
    d_old, d_new = b[old] - a[old], b[new] - a[new]
    print("ok" if d_old > 0 and d_new >= 2 * d_old else "weights not honoured: weight 1 +%d, weight 4 +%d" % (d_old, d_new))
' <<<"$log")"
    [ "$share" = ok ] || { echo "  FAIL [$label/first] background turns did not follow weights ($share)"; bad=1; }
    # Console accounts (ADR-244): the first `passwd` is accepted, asked twice, and not echoed.
    grep -q "passwd: ada set (admin); every console session on this machine now starts locked" <<<"$log" \
      && ! grep -q "Sesame-42" <<<"$log" \
      || { echo "  FAIL [$label/first] passwd did not set the account, or echoed the password"; bad=1; }
    # The anomaly watch (ADR-242): three programs faulting in one interval, on a machine whose
    # faults so far came one at a time, break the contained-fault baseline, and `mlstat` says so.
    grep -Eq "anomaly: [0-9]+ interval\(s\) watched, [1-9][0-9]* flagged; last: faults contained \+[3-9]" <<<"$log" \
      || { echo "  FAIL [$label/first] three faults in one interval were not flagged by the anomaly watch"; bad=1; }
    # The desktop's refresh is a setting (ADR-219): set on a machine with a desktop, refused by name
    # on one booted without.
    grep -Eq "refresh: the desktop now redraws at 120 Hz|refresh refused: this machine has no" <<<"$log" \
      || { echo "  FAIL [$label/first] refresh was neither set nor refused by name"; bad=1; }
    # The desktop's look is a setting too (ADR-220): set to macOS-like, or refused by name.
    grep -Eq "persona: the desktop now looks like macos|persona refused: this machine has no" <<<"$log" \
      || { echo "  FAIL [$label/first] persona was neither set nor refused by name"; bad=1; }
    grep -q "autostart: hello starts at boot from now on" <<<"$log" && grep -q "  autostart hello" <<<"$log" \
      || { echo "  FAIL [$label/first] autostart did not keep hello"; bad=1; }
    grep -q "run refused: manifesto: not an ELF image" <<<"$log" || { echo "  FAIL [$label/first] run did not refuse a text object by name"; bad=1; }
    # Every frame a run takes it gives back: the `mem` reading before the runs (the second of the
    # session) and the last one, after every job has ended, agree.
    local fr; fr="$(grep -o '^frames: [0-9]* free' <<<"$log" | sed -n '2p;$p' | sort -u | wc -l | tr -d ' ')"
    [ "$fr" = "1" ] || { echo "  FAIL [$label/first] tasks runs changed the free frame count"; bad=1; }
    # The machine's clock keeps time while it idles (ADR-200): across ten idle seconds of real time,
    # `uptime` advances by at least 80% of what the RTC says passed.
    local clock; clock="$(python3 -c '
import re, sys
t = sys.stdin.read()
unix = [int(x) for x in re.findall(r"\(unix (\d+)\)", t)][-2:]
up = [int(x) for x in re.findall(r"\((\d+) ns since boot\)", t)][-2:]
if len(unix) < 2 or len(up) < 2:
    print("missing"); sys.exit()
wall, mono = unix[1] - unix[0], (up[1] - up[0]) / 1e9
print("ok" if wall >= 9 and mono >= 0.8 * wall else "rtc %ds, uptime %.2fs" % (wall, mono))
' <<<"$log")"
    [ "$clock" = "ok" ] || { echo "  FAIL [$label/first] the clock did not keep time while idle: $clock"; bad=1; }
    # And `mlstat` then measures the silence in uptime: seconds, not commissioning's simulated hours.
    local sil; sil="$(grep -o 'silence: [0-9]*s since the last advice' <<<"$log" | tail -1 | tr -dc '0-9')"
    { [ -n "$sil" ] && [ "$sil" -lt 60 ]; } || { echo "  FAIL [$label/first] mlstat silence after tasks was '${sil}' s, not under 60"; bad=1; }
  else
    grep -q "$BODY" <<<"$log" \
      || { echo "  FAIL [$label/second] what the operator wrote did NOT survive the reboot"; bad=1; }
    # And what the WORKING commands produced survived too: an object made through cp+mv is a real
    # object on the medium, not a session-lifetime one, and the appended line is part of it. This is
    # the half a single write cannot prove.
    grep -q "work in" <<<"$log" \
      || { echo "  FAIL [$label/second] the appended line did not survive the reboot"; bad=1; }
    if grep -q "no namespace on this device" <<<"$log"; then
      echo "  FAIL [$label/second] the second boot reformatted the disk instead of mounting it"; bad=1
    fi
    # Console accounts (ADR-244): the password set at the end of the first session locks this boot's
    # console; a wrong one is refused, the right one opens it, the record is refused to `cat`, and
    # the password never appears on the line.
    grep -q "this console is locked: \`login NAME\`" <<<"$log" \
      && grep -q "login refused: that name and password do not match" <<<"$log" \
      && grep -q "welcome, ada (admin)" <<<"$log" \
      && grep -q "refused: .users holds this machine's console accounts" <<<"$log" \
      && ! grep -q "Sesame-42\|wrong-guess" <<<"$log" \
      || { echo "  FAIL [$label/second] the console was not locked and opened by the account set in session one"; bad=1; }
    # The refresh chosen in the first session came back before the first prompt (ADR-219).
    # This gate boots the x86-64 console without a GPU, so there `refresh` is refused and nothing is
    # kept; the targets it boots with a desktop must put the kept rate back.
    if [ "$label" != "x86-64" ]; then
      grep -q "settings: refresh 120 Hz" <<<"$log" && grep -q "refresh: the desktop redraws at 120 Hz" <<<"$log" \
        || { echo "  FAIL [$label/second] the kept refresh was not put back at the next start"; bad=1; }
      grep -q "settings: persona macos" <<<"$log" && grep -q "persona: the desktop looks like macos" <<<"$log" \
        || { echo "  FAIL [$label/second] the kept persona was not put back at the next start"; bad=1; }
    fi
    # A program the operator added to the boot (ADR-221) starts in the background before the first
    # prompt and is reported when it ends - on every target, desktop or not.
    grep -Eq "settings: start: hello is job [0-9]+, running in the background" <<<"$log" \
      && grep -Eq "job [0-9]+ \(hello\) ended:" <<<"$log" \
      || { echo "  FAIL [$label/second] the autostart program was not started at boot"; bad=1; }
  fi
  # ADR-288: in both sessions the namespace checks clean. "0 unchecked" on a disk this gate formatted
  # says every write path (seed, shell, program, account, settings) recorded a checksum.
  grep -Eq "^fsck: clean, [1-9][0-9]* object\(s\), 0 unchecked" <<<"$log" \
    || { echo "  FAIL [$label/$phase] fsck did not report a clean, fully checked namespace"; bad=1; }
  [ "$bad" -eq 0 ] || fail=1
  return $bad
}

# ADR-304: between the two boots, damage the persistent disk as a bad disk would: a directory entry
# whose extent starts far off the data area (in the last slot, which these sessions never reach), one
# leaked bit in the block map, and no commit record left for the mount to replay over either. Which
# image is the persistent disk depends on the machine's device order, so it is the one whose
# directory holds what session 1 wrote.
DAMAGED_SLOT=63
damage_disk() {
  python3 - "$DAMAGED_SLOT" "$@" <<'PY'
import struct, sys
BLOCK, SLOT, DATA_START = 4096, 64, 65
def directory(path):
    with open(path, "rb") as disk:
        disk.seek(DATA_START * BLOCK)
        return disk.read(BLOCK)
found = [p for p in sys.argv[2:] if b"manifesto\0" in directory(p)]
assert len(found) == 1, f"the persistent disk is not one image: {found}"
with open(found[0], "r+b") as disk:
    disk.write(bytes(BLOCK))
    disk.seek(DATA_START * BLOCK + int(sys.argv[1]) * SLOT)
    disk.write(struct.pack("<40sQQQ", b"bogus", 1 << 40, 1, 1))
    at = (DATA_START + 1) * BLOCK + 20
    disk.seek(at)
    leak = disk.read(1)[0]
    assert not leak & 1, "the block to leak is in use"
    disk.seek(at)
    disk.write(bytes([leak | 1]))
PY
}

# What the second boot says of it: the healthy slot refused, the repair blocked, then the entry
# named by `fsck` removed and the repair done. The later `fsck` is checked clean with every session.
check_damage() {
  local label="$1" log="$2" line
  for line in "fsck: slot $DAMAGED_SLOT is damaged: \`fsck-drop $DAMAGED_SLOT\` removes its entry" \
    "does not judge slot 1 damaged" "fsck: repair refused, nothing written" \
    "fsck-drop: slot $DAMAGED_SLOT removed: bogus" "fsck: repaired, 1 block(s) returned to free"; do
    grep -qF "$line" <<<"$log" || { echo "  FAIL [$label/second] damaged entry: no '$line'"; return 1; }
  done
  echo "  [pass] $label: the damaged entry was removed by slot and the block map repaired"
}

hr() { printf '========================================================================\n'; }

# ---------------------------------------------------------------------------------------------
# aarch64 and RISC-V: direct `-kernel` boots, serial on stdio, exit code straight from the guest
# ---------------------------------------------------------------------------------------------
# The completion-interrupt proof (ADR-260/261) over BOTH boots' `lsblk` readouts: each boot's
# completions came by interrupt (at least one, and the bounding timer never woke the CPU), and the
# CPU slept for a completion at least once across the two. Whether one boot sleeps at all is a race
# with the emulator's I/O thread (a fast host answers a read before the CPU looks), so a single
# boot's sleep count is not a verdict; the first boot's write burst and sync make the pair one.
completion_proof() {
  local label="$1" r1="$2" r2="$3" sleeps=0 r
  for r in "$r1" "$r2"; do
    if ! [[ "$r" =~ completions:\ interrupt-driven,\ ([1-9][0-9]*)\ interrupts,\ ([0-9]+)\ sleeps,\ 0\ bound\ wakes ]]; then
      echo "  FAIL [$label] block completions were not interrupt-driven: ${r:-no lsblk readout}"
      return 1
    fi
    sleeps=$((sleeps + BASH_REMATCH[2]))
  done
  if [ "$sleeps" -eq 0 ]; then
    echo "  FAIL [$label] the CPU never slept for a completion across both boots: $r1 / $r2"
    return 1
  fi
  echo "  [pass] $label: block reads slept until the completion interrupt ($sleeps sleeps over two boots, no bound wakes)"
}

mmio_leg() {
  # $1 = label, $2 = crate dir, $3 = target triple, $4 = binary name, then the qemu argv prefix.
  local label="$1" dir="$2" triple="$3" bin="$4"; shift 4
  local -a QEMU=("$@")
  local elf="$ROOT/$dir/target/$triple/debug/$bin"

  hr; echo "==> $label: building WITH the interactive console"; hr
  ( cd "$ROOT/$dir" && cargo build --features interactive ) || { echo "  FAIL [$label] build"; fail=1; return 1; }

  local img="$ROOT/$dir/target/console-scratch.img"
  local pimg="$ROOT/$dir/target/console-persistent.img"
  dd if=/dev/zero of="$img" bs=1048576 count=1 2>/dev/null
  rm -f "$pimg"
  dd if=/dev/zero of="$pimg" bs=1048576 count=1 2>/dev/null

  # The graphics and input devices the LIVE desktop needs (ADR-085). They are here so this gate
  # covers what an interactive boot on this CPU actually runs: the desktop comes up, the timer
  # arms, the pump ticks under the console, and the machine still answers. A leg without them
  # would prove the console and say nothing about the desktop that now shares the machine.
  SESSION_ARGV=("${QEMU[@]}" -kernel "$elf"
    -global virtio-mmio.force-legacy=false
    -drive "if=none,format=raw,file=$img,id=blk0" -device virtio-blk-device,drive=blk0
    -drive "if=none,format=raw,file=$pimg,id=blk1" -device virtio-blk-device,drive=blk1
    -device virtio-gpu-device,xres=640,yres=240
    -device virtio-keyboard-device -device virtio-tablet-device
    -netdev user,id=n0 -device virtio-net-device,netdev=n0
    -device virtio-rng-device)
  local log; log="$(mktemp)"

  echo "--> session 1: an operator writes an object through the console"
  drive_session "$log" 180 "help" "ver" "arch" "mem" "lsblk" "net" "write manifesto $BODY" "cat manifesto" \
    "append manifesto and work in" "wc manifesto" "grep work manifesto" "cp manifesto copy" \
    "mv copy backup" "touch marker" "find man" "hexdump marker" "history" "ls" "input" "mem" "tasks" "tasks" "run hello" "run hello" "run trap" "run trap" "run spin" "run hello" "run hello to the world" "run show manifesto" "run counter manifesto" "cp manifesto sorted" "run sort sorted" "cat sorted" "cp manifesto jobsorted" "start sort jobsorted" "+2" "run show manifesto > shown" "cat shown" "run show manifesto >> shown" "run trap > shown" "run show manifesto >> shown" "run show manifesto | sort > piped" "cat piped" "run manifesto" "run nosuch" "together spin hello trap" "@run spin@write charged kept\r" "@together spin spin spin spin@write during kept\r\x03" "start spin" "start hello" "+1" "mem" "+2" "mem" "jobs" "kill spin" "jobs" "start spin" "start spin" "weight spin 1" "jobs" "+2" "jobs" "kill spin" "kill spin" "start draw" "+2" "input" "kill draw" "input" "refresh 120" "refresh" "persona macos" "persona" "autostart add hello" "autostart" "mem" "together trap trap trap" "+2" "mlstat" "date" "uptime" "+10" "date" "uptime" "passwd ada" "Sesame-42" "Sesame-42" "sync" "lsblk" "fsck" "halt"
  sed -n '/interactive console/,$p' "$log"
  check_session "$label" "$CONSOLE_RC" 0 "$(cat "$log")" first
  local s1=$?
  local r1; r1="$(grep -a 'completions:' "$log" | tail -1)"

  echo "--> session 2: a SECOND boot must still hold what the operator typed"
  damage_disk "$img" "$pimg" || { echo "  FAIL [$label] could not damage the disk"; fail=1; return 1; }
  drive_session "$log" 180 "cat manifesto" "login ada" "wrong-guess" "login ada" "Sesame-42" "whoami" "cat .users" "ls" "cat manifesto" "cat backup" "grep work manifesto" "fsck" "fsck-drop 1" "fsck-repair" "fsck-drop $DAMAGED_SLOT" "fsck-repair" "fsck" "refresh" "persona" "+2" "lsblk" "halt"
  sed -n '/interactive console/,$p' "$log"
  check_session "$label" "$CONSOLE_RC" 0 "$(cat "$log")" second
  local s2=$?
  check_damage "$label" "$(cat "$log")" || { s2=$((s2 + 1)); fail=1; }
  # Block reads slept until the virtio-mmio interrupt (ADR-261).
  completion_proof "$label" "$r1" "$(grep -a 'completions:' "$log" | tail -1)" || { s2=$((s2 + 1)); fail=1; }

  rm -f "$log"
  return $((s1 + s2))
}

mmio_leg "aarch64" kernel aarch64-unknown-none-softfloat aletheia-kernel \
  qemu-system-aarch64 -machine virt,gic-version=2 -cpu cortex-a72 -smp 4 -m 128M -nographic \
  -semihosting-config enable=on,target=native
a_rc=$?
RESULTS+=("aarch64 : $([ "$a_rc" -eq 0 ] && echo PASS || echo FAIL)")

mmio_leg "riscv64" kernel-riscv64 riscv64gc-unknown-none-elf aletheia-kernel-riscv64 \
  qemu-system-riscv64 -machine virt -cpu rv64 -smp 4 -m 128M -nographic -bios default
r_rc=$?
RESULTS+=("riscv64 : $([ "$r_rc" -eq 0 ] && echo PASS || echo FAIL)")

# ---------------------------------------------------------------------------------------------
# x86-64: a UEFI disk image under OVMF. Serial is stdio here too, so the same operator script works;
# the exit code is isa-debug-exit's, which cannot emit 0 — success is 33.
# ---------------------------------------------------------------------------------------------
x86_leg() {
  local label="x86-64"
  local have_ovmf=0 code=""
  for c in "${OVMF_CODE:-}" /opt/homebrew/share/qemu/edk2-x86_64-code.fd \
           /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd \
           /usr/share/edk2/x64/OVMF_CODE.4m.fd; do
    [ -n "$c" ] && [ -f "$c" ] && { code="$c"; have_ovmf=1; break; }
  done
  local vars=""
  for v in "${OVMF_VARS:-}" /opt/homebrew/share/qemu/edk2-i386-vars.fd \
           /usr/share/OVMF/OVMF_VARS_4M.fd /usr/share/OVMF/OVMF_VARS.fd \
           /usr/share/edk2/x64/OVMF_VARS.4m.fd; do
    [ -n "$v" ] && [ -f "$v" ] && { vars="$v"; break; }
  done
  if ! command -v qemu-system-x86_64 >/dev/null 2>&1 || ! command -v mformat >/dev/null 2>&1 \
     || [ "$have_ovmf" = "0" ] || [ -z "$vars" ]; then
    echo "  x86-64 console leg unavailable on this host (needs qemu-system-x86_64 + mtools + OVMF) — SKIPPED (never a silent pass)."
    RESULTS+=("x86-64  : SKIP")
    return 0
  fi

  hr; echo "==> $label: building the UEFI image WITH the interactive console"; hr
  local img="$ROOT/kernel-x86_64/build/aletheia-x86_64-interactive.img"
  CARGO_FEATURES=interactive IMG="$img" bash "$ROOT/kernel-x86_64/scripts/build-image-linux.sh" \
    || { echo "  FAIL [$label] image build"; fail=1; RESULTS+=("x86-64  : FAIL"); return 1; }

  local work; work="$(mktemp -d)"
  local scratch="$work/scratch.img" persist="$work/persist.img"
  dd if=/dev/zero of="$scratch" bs=1048576 count=1 2>/dev/null
  dd if=/dev/zero of="$persist" bs=1048576 count=1 2>/dev/null

  # OVMF rewrites its NVRAM, so each boot gets a fresh copy of the template; the DISKS are kept,
  # which is what makes the second boot a real reboot of the same machine.
  cp "$vars" "$work/vars.fd"
  SESSION_ARGV=(qemu-system-x86_64 -machine q35 -m 256 -smp 4 -cpu qemu64,+smep -nographic
    -drive "if=pflash,format=raw,unit=0,file=$code,readonly=on"
    -drive "if=pflash,format=raw,unit=1,file=$work/vars.fd"
    -drive "if=none,id=boot,format=raw,file=$img" -device ide-hd,drive=boot,bus=ide.0,bootindex=0
    -drive "if=none,format=raw,file=$scratch,id=blk0" -device virtio-blk-pci,drive=blk0
    -drive "if=none,format=raw,file=$persist,id=blk1" -device virtio-blk-pci,drive=blk1
    -netdev user,id=n0 -device virtio-net-pci,netdev=n0
    -device virtio-rng-pci,disable-legacy=on
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 -no-reboot)
  local log; log="$work/serial.log"

  echo "--> session 1: an operator writes an object through the console"
  drive_session "$log" 180 "help" "ver" "arch" "mem" "lsblk" "net" "write manifesto $BODY" "cat manifesto" \
    "append manifesto and work in" "wc manifesto" "grep work manifesto" "cp manifesto copy" \
    "mv copy backup" "touch marker" "find man" "hexdump marker" "history" "ls" "input" "mem" "tasks" "tasks" "run hello" "run hello" "run trap" "run trap" "run spin" "run hello" "run hello to the world" "run show manifesto" "run counter manifesto" "cp manifesto sorted" "run sort sorted" "cat sorted" "cp manifesto jobsorted" "start sort jobsorted" "+2" "run show manifesto > shown" "cat shown" "run show manifesto >> shown" "run trap > shown" "run show manifesto >> shown" "run show manifesto | sort > piped" "cat piped" "run manifesto" "run nosuch" "together spin hello trap" "@run spin@write charged kept\r" "@together spin spin spin spin@write during kept\r\x03" "start spin" "start hello" "+1" "mem" "+2" "mem" "jobs" "kill spin" "jobs" "start spin" "start spin" "weight spin 1" "jobs" "+2" "jobs" "kill spin" "kill spin" "start draw" "+2" "input" "kill draw" "input" "refresh 120" "refresh" "persona macos" "persona" "autostart add hello" "autostart" "mem" "together trap trap trap" "+2" "mlstat" "date" "uptime" "+10" "date" "uptime" "passwd ada" "Sesame-42" "Sesame-42" "sync" "lsblk" "fsck" "halt"
  sed -n '/interactive console/,$p' "$log"
  check_session "$label" "$CONSOLE_RC" 33 "$(cat "$log")" first
  local s1=$?
  local r1; r1="$(grep -a 'completions:' "$log" | tail -1)"

  echo "--> session 2: a SECOND boot must still hold what the operator typed"
  cp "$vars" "$work/vars.fd"
  damage_disk "$scratch" "$persist" || { echo "  FAIL [$label] could not damage the disk"; fail=1; return 1; }
  drive_session "$log" 180 "cat manifesto" "login ada" "wrong-guess" "login ada" "Sesame-42" "whoami" "cat .users" "ls" "cat manifesto" "cat backup" "grep work manifesto" "fsck" "fsck-drop 1" "fsck-repair" "fsck-drop $DAMAGED_SLOT" "fsck-repair" "fsck" "refresh" "persona" "+2" "lsblk" "halt"
  sed -n '/interactive console/,$p' "$log"
  check_session "$label" "$CONSOLE_RC" 33 "$(cat "$log")" second
  local s2=$?
  check_damage "$label" "$(cat "$log")" || { s2=$((s2 + 1)); fail=1; }
  # The console's reads after boot slept until the device's completion interrupt woke the CPU, and
  # the bounding timer never had to (ADR-260): every sleep ended by a completion.
  completion_proof "$label" "$r1" "$(grep -a 'completions:' "$log" | tail -1)" || { s2=$((s2 + 1)); fail=1; }

  rm -rf "$work"
  RESULTS+=("x86-64  : $([ $((s1 + s2)) -eq 0 ] && echo PASS || echo FAIL)")
}

x86_leg

hr
echo "CONSOLE-E2E SUMMARY"
hr
for r in "${RESULTS[@]}"; do echo "  $r"; done
hr
if [ "$fail" -eq 0 ]; then
  echo "CONSOLE-E2E: PASS"
  exit 0
fi
echo "CONSOLE-E2E: FAIL"
exit 1
