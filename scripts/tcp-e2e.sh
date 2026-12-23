#!/usr/bin/env bash
# The first LIVE TCP conversation, end to end (REQ-NET-006, ADR-140).
#
# Every other network gate proves this kernel can ARP, ping and exchange a datagram. This one
# proves the transport: a human types `tcp` at the console, the kernel opens a real connection
# through virtio-net to a server running on THIS host, sends what was typed, and prints what came
# back. Serial in, TCP out, TCP in, serial out.
#
# The peer is a real socket server on the host loopback. QEMU's user networking maps 10.0.2.2 to
# the host, so the guest dials a port this script opened moments earlier — nothing is emulated on
# the guest's behalf, and nothing about the answer is arranged by the gate except its text.
#
# And the other direction (ADR-276, ADR-289): the operator types `listen`, and TWO clients on THIS
# host dial IN through QEMU's port forward, connected at the same time. The first sends half its line
# and finishes only after the second has been answered, which a listener without a backlog cannot
# pass. The guest must print what each sent and where it came from, and each must be answered.
#
# Then silent callers (ADR-305): as many host connections as the listener has slots open and say
# nothing, and a fifth sends a line. It must be answered, which without the eviction it is not: the
# silent ones keep every slot for as long as the guest waits. They end only when the guest or the
# gate ends them, so nothing here has to land inside a short window.
#
# And a PROGRAM (ADR-301): `run dial ADDR:PORT TEXT` talks to the same peer from user mode, a
# `start`ed one (handed no destination) is refused, and Ctrl-C ends one waiting on a peer that never
# answers - after which the next one connects, so the one slot was freed.
#
# And a program that SERVES (ADR-309): `run echod :PORT` answers host clients on the forwarded
# port, a `start`ed one (handed no port) is refused, Ctrl-C ends it and a caller it was holding sees
# its connection end, and the port is free for the next `run echod`, which ends itself.
#
# A guest that cannot reach the peer must FAIL here rather than print a friendly refusal: a console
# that says "the peer did not answer" when a peer is answering is exactly the bug this gate exists
# to catch.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if [ -x "$HOME/.cargo/bin/cargo" ]; then export PATH="$HOME/.cargo/bin:$PATH"; fi

command -v python3 >/dev/null 2>&1 || { echo "TCP-E2E: SKIP (python3 is needed for the peer)"; exit 0; }

# What the operator types, and what the peer answers with. The peer's answer is deliberately NOT
# an echo of the request: an echo cannot distinguish "the reply came back" from "the console
# printed what was typed".
REQUEST="hello-from-aletheia"
ANSWER_PREFIX="peer-saw:"
# What the datagram program sends (ADR-327), and the answers it must and must not print. The peer
# serves UDP on the same port number as TCP; `udp-big` is answered with more than one receive takes.
UDP_REQUEST="udp-asks"
UDP_BIG="udp-big"
UDP_STRAY="from-a-wrong-port"
UDP_BIG_BYTES=600
# What the program sends, and what the peer never answers.
PROGRAM_REQUEST="program-asks"
SILENT_REQUEST="say-nothing"

# The inbound leg: the port the guest listens on, what the host client sends, and what the
# operator answers with. Neither text is the other's echo.
LISTEN_PORT=7777
KNOCK="knock-from-the-host"
SECOND_KNOCK="second-knock"
LISTEN_ANSWER="aletheia-answers"
DIAL_LOG="$(mktemp)"
DIAL_PY="$(mktemp)"
cat > "$DIAL_PY" <<'PYSRC'
import socket, sys, time

port, knock, second = int(sys.argv[1]), sys.argv[2].encode(), sys.argv[3].encode()

def dial(line):
    c = socket.create_connection(("127.0.0.1", port), timeout=10)
    c.settimeout(25)
    c.sendall(line)
    return c

def heard(c):
    data = b""
    try:
        while True:
            chunk = c.recv(1024)
            if not chunk:
                break
            data += chunk
    except Exception as exc:
        print("dialer error:", exc, flush=True)
    c.close()
    print("dialer got:", data, flush=True)
    return data

# The forward accepts at once whether or not the guest is listening yet; an answer is what says the
# guest took the connection. Two attempts, waiting at most the guest's own wait.
for attempt in range(2):
    try:
        a = dial(knock[:6])
        time.sleep(1)
        b = heard(dial(second + b"\n"))
        a.sendall(knock[6:] + b"\n")
        if heard(a) and b:
            break
    except Exception as exc:
        print("dialer error:", exc, flush=True)
    time.sleep(1)
PYSRC
# The silent callers, one per listener slot (tcpnet::LISTEN_BACKLOG), then one with a line.
SILENT_CALLERS=4
CROWD_KNOCK="past-the-silent-ones"
CROWD_ANSWER="aletheia-made-room"
CROWD_PY="$(mktemp)"
cat > "$CROWD_PY" <<'PYSRC'
import socket, sys, time

port, silent, knock = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3].encode()
held = [socket.create_connection(("127.0.0.1", port), timeout=10) for _ in range(silent)]
# Past the guest's grace for a silent peer (tcpnet::REQUEST_GRACE_RTOS, 3 s), so the fifth's first
# SYN already finds one that gives way instead of waiting on the forward's retransmission.
time.sleep(5)
# Twice, for the two answers the guest was told to give: a workstation's own port monitor may dial in
# and use one up, and then the second of these finds nobody listening.
for attempt in range(2):
    data = b""
    try:
        c = socket.create_connection(("127.0.0.1", port), timeout=10)
        c.settimeout(25)           # under the guest's own 30 s wait
        c.sendall(knock + b"\n")
        while True:
            chunk = c.recv(1024)
            if not chunk:
                break
            data += chunk
    except Exception as exc:
        print("crowd error:", exc, flush=True)
    print("crowded dialer got:", data, flush=True)
PYSRC
# The clients of `echod`. `serve`: two lines answered, then a connection that says nothing and is
# held until the guest ends it. `quit`: the line that ends the program. Each asks until it has ITS
# OWN answer: a workstation's port monitor may be answered in between, which the server survives.
ECHO_LOG="$(mktemp)"
ECHO_PY="$(mktemp)"
cat > "$ECHO_PY" <<'PYSRC'
import socket, sys, time

port, phase = int(sys.argv[1]), sys.argv[2]

def ask(line):
    for attempt in range(5):
        data = b""
        try:
            c = socket.create_connection(("127.0.0.1", port), timeout=10)
            c.settimeout(10)
            c.sendall(line + b"\n")
            while True:
                chunk = c.recv(1024)
                if not chunk:
                    break
                data += chunk
            c.close()
        except Exception as exc:
            print("echo error:", exc, flush=True)
        if data == b"echod: " + line + b"\n":
            print("echo got:", data, flush=True)
            return
        time.sleep(1)

if phase == "quit":
    ask(b"quit")
    sys.exit()
ask(b"first")
ask(b"second")
held = socket.create_connection(("127.0.0.1", port), timeout=10)
time.sleep(2)              # for the forward's handshake with the guest
print("held open", flush=True)
held.settimeout(20)        # under the program's sleep budget: only Ctrl-C can end it in time
try:
    print("held ended:", held.recv(64), flush=True)
except socket.timeout:
    print("held still open", flush=True)
except ConnectionError:
    print("held ended: reset", flush=True)
PYSRC
free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
HOST_PORT=0

PEER_LOG="$(mktemp)"
PORT_FILE="$(mktemp)"
# The peer: one socket, bound to the loopback, answering every connection with what it was told,
# then closing so the guest's side walks its own shutdown path. Written to a file and run, rather
# than fed on stdin, because a here-document and a background job do not share stdin.
PEER_PY="$(mktemp)"
cat > "$PEER_PY" <<'PYSRC'
import socket, sys, threading, time

port_file, silent = sys.argv[1], sys.argv[2].encode()
big, stray_text, big_bytes = sys.argv[3].encode(), sys.argv[4].encode(), int(sys.argv[5])
# How long one connection may say nothing before this peer gives up on it.
IDLE_S = 30
srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
srv.listen(8)
udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
udp.bind(("127.0.0.1", srv.getsockname()[1]))
stray = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
stray.bind(("127.0.0.1", 0))

def datagrams():
    while True:
        data, addr = udp.recvfrom(2048)
        print("udp received:", data, flush=True)
        if data == big:
            udp.sendto(b"B" * big_bytes, addr)
        else:
            # The wrong port first, so the guest has it in hand before the answer.
            stray.sendto(stray_text, addr)
            time.sleep(0.2)
            udp.sendto(b"udp-saw:" + data, addr)

threading.Thread(target=datagrams, daemon=True).start()
with open(port_file, "w") as f:
    f.write(str(srv.getsockname()[1]))
srv.settimeout(600)

def serve(conn):
    conn.settimeout(IDLE_S)
    try:
        data = b""
        while b"\n" not in data and len(data) < 4096:
            chunk = conn.recv(1024)
            if not chunk:
                break
            data += chunk
            if data:
                break
        print("peer received:", data, flush=True)
        if data.startswith(silent):
            try:
                while conn.recv(1024):
                    pass
            except ConnectionError:
                pass
            print("peer silent: the guest ended the connection", flush=True)
            return
        conn.sendall(b"peer-saw:" + data + b"\n")
    except Exception as exc:                      # a guest may vanish mid-conversation; say so
        print("peer error:", exc, flush=True)
    finally:
        try:
            conn.shutdown(socket.SHUT_WR)
        except Exception:
            pass
        conn.close()

while True:
    try:
        conn, addr = srv.accept()
    except socket.timeout:
        break
    print("peer accepted:", addr, flush=True)
    threading.Thread(target=serve, args=(conn,), daemon=True).start()
PYSRC
python3 "$PEER_PY" "$PORT_FILE" "$SILENT_REQUEST" "$UDP_BIG" "$UDP_STRAY" "$UDP_BIG_BYTES" >"$PEER_LOG" 2>&1 &
PEER_PID=$!

# Wait for the peer to publish its port.
PEER_PORT=""
for _ in $(seq 1 50); do
  PEER_PORT="$(cat "$PORT_FILE" 2>/dev/null)"
  [ -n "$PEER_PORT" ] && break
  sleep 0.2
done
if [ -z "$PEER_PORT" ]; then
  echo "TCP-E2E: FAIL (the peer never opened a port)"; cat "$PEER_LOG"; kill "$PEER_PID" 2>/dev/null; exit 1
fi
echo "==> the peer is listening on 127.0.0.1:$PEER_PORT (the guest dials 10.0.2.2:$PEER_PORT)"

cleanup() {
  kill "$PEER_PID" 2>/dev/null
  rm -f "$PORT_FILE" "$PEER_PY" "$DIAL_PY" "$CROWD_PY" "$ECHO_PY"
}
trap cleanup EXIT

# ---------------------------------------------------------------------------------------------
# The scripted operator. Same discipline as scripts/console-e2e.sh: wait for the prompt, then type
# one line at a time, because a byte typed before the console exists is destroyed rather than
# queued.
# ---------------------------------------------------------------------------------------------
CONSOLE_RC=0
SESSION_ARGV=()
prompt_count() {
  local n
  n="$(grep -c "aletheia> " "$1" 2>/dev/null)"
  printf '%s' "${n:-0}"
}
drive_session() {
  local log="$1" boot_timeout="$2"; shift 2
  local fifo; fifo="$(mktemp -u)"
  mkfifo "$fifo"
  : > "$log"
  exec 3<>"$fifo"
  "${SESSION_ARGV[@]}" < "$fifo" > "$log" 2>&1 &
  local qpid=$!
  ( sleep "$boot_timeout"; kill -9 "$qpid" 2>/dev/null ) &
  local wpid=$!
  local waited=0
  while ! grep -q "aletheia> " "$log" 2>/dev/null; do
    kill -0 "$qpid" 2>/dev/null || break
    sleep 1
    waited=$((waited + 1))
    [ "$waited" -ge "$boot_timeout" ] && break
  done
  local echoes=0 held_before=0
  for line in "$@"; do
    local want cur spun=0
    want=$(( $(prompt_count "$log") + 1 ))
    # The host client dials in once the guest has had a moment to start listening.
    case "$line" in "listen ${LISTEN_PORT}x2 $LISTEN_ANSWER")
      ( sleep 3; python3 "$DIAL_PY" "$HOST_PORT" "$KNOCK" "$SECOND_KNOCK" >> "$DIAL_LOG" 2>&1 ) & ;;
      "listen ${LISTEN_PORT}x2 $CROWD_ANSWER")
      ( sleep 3; python3 "$CROWD_PY" "$HOST_PORT" "$SILENT_CALLERS" "$CROWD_KNOCK" >> "$DIAL_LOG" 2>&1 ) & ;;
    esac
    local serving=""
    if [ "$line" = "run echod :$LISTEN_PORT" ]; then
      echoes=$((echoes + 1))
      [ "$echoes" -eq 1 ] && serving=serve || serving=quit
      held_before="$(grep -c "^held " "$ECHO_LOG")"
      ( sleep 3; python3 "$ECHO_PY" "$HOST_PORT" "$serving" >> "$ECHO_LOG" 2>&1 ) &
    fi
    local silent_before
    silent_before="$(grep -c "peer received: b'$SILENT_REQUEST" "$PEER_LOG")"
    printf '%s\r' "$line" >&3
    [ "$line" = "halt" ] && break
    # Ctrl-C once the peer holds the program's line: from then the run cannot end by the peer.
    case "$line" in "run dial "*"$SILENT_REQUEST")
      local asked=0
      while [ "$(grep -c "peer received: b'$SILENT_REQUEST" "$PEER_LOG")" -le "$silent_before" ] \
          && kill -0 "$qpid" 2>/dev/null && [ "$asked" -lt 30 ]; do
        sleep 1; asked=$((asked + 1))
      done
      printf '\003' >&3 ;;
    esac
    # Ctrl-C once the server holds a caller; then, before the next line, that caller's verdict.
    if [ "$serving" = serve ]; then
      local waited_held=0
      while [ "$(grep -c "^held open" "$ECHO_LOG")" -le "$((held_before / 2))" ] \
          && kill -0 "$qpid" 2>/dev/null && [ "$waited_held" -lt 60 ]; do
        sleep 1; waited_held=$((waited_held + 1))
      done
      printf '\003' >&3
      while [ "$(grep -c "^held " "$ECHO_LOG")" -lt "$((held_before + 2))" ] \
          && [ "$waited_held" -lt 90 ]; do
        sleep 1; waited_held=$((waited_held + 1))
      done
    fi
    local retyped=0
    while : ; do
      cur="$(prompt_count "$log")"
      [ "$cur" -ge "$want" ] && break
      kill -0 "$qpid" 2>/dev/null || break
      sleep 1
      spun=$((spun + 1))
      [ "$spun" -ge 60 ] && break
    done
    # The forwarded port is open to every process on this host, and `listen` serves a fixed count.
    # If another program dialled it first (seen 2026-12-08: a local model-server prober's
    # `GET /api/version`), the guest served that one correctly and a client this gate started
    # is still waiting: listen once more, for both.
    case "$line" in "listen ${LISTEN_PORT}x2 $LISTEN_ANSWER")
      if [ "$retyped" -eq 0 ] && { ! grep -q "^$KNOCK" "$log" || ! grep -q "^$SECOND_KNOCK" "$log"; }; then
        echo "  note: another host process took the forwarded port first; listening once more" >&2
        retyped=1
        want=$(( $(prompt_count "$log") + 1 )); spun=0
        printf '%s\r' "$line" >&3
        while [ "$(prompt_count "$log")" -lt "$want" ] && kill -0 "$qpid" 2>/dev/null && [ "$spun" -lt 60 ]; do
          sleep 1; spun=$((spun + 1))
        done
      fi ;;
    esac
  done
  wait "$qpid"; CONSOLE_RC=$?
  kill "$wpid" 2>/dev/null
  exec 3>&-
  rm -f "$fifo"
}

fail=0
declare -a RESULTS=()
PEER_SEEN=0
SILENT_SEEN=0
PROGRAM_SEEN=0
DIALS_SEEN=0
CROWDS_SEEN=0
SESSION_CMDS=("tcp 10.0.2.2 1 nobody-listens-here" "tcp 10.0.2.2 $PEER_PORT $REQUEST"
  "start dial 10.0.2.2:$PEER_PORT $PROGRAM_REQUEST"
  "run dial 10.0.2.2:$PEER_PORT $SILENT_REQUEST"
  "run dial 10.0.2.2:$PEER_PORT $PROGRAM_REQUEST"
  "start query 10.0.2.2:$PEER_PORT $UDP_REQUEST"
  "run query 10.0.2.2:$PEER_PORT $UDP_REQUEST" "run query 10.0.2.2:$PEER_PORT $UDP_BIG"
  "start echod :$LISTEN_PORT" "run echod :$LISTEN_PORT" "run echod :$LISTEN_PORT"
  "listen 0 nothing" "listen ${LISTEN_PORT}x2 $LISTEN_ANSWER" "listen ${LISTEN_PORT}x2 $CROWD_ANSWER" "halt")

check_transcript() {
  local label="$1" log="$2" bad=0
  grep -q "Aletheia interactive console" <<<"$log" || { echo "  FAIL [$label] the console never started"; bad=1; }
  grep -q "byte(s) back"                 <<<"$log" || { echo "  FAIL [$label] the tcp command reported no answer"; bad=1; }
  grep -q "$ANSWER_PREFIX$REQUEST"       <<<"$log" || { echo "  FAIL [$label] the peer's answer never reached the console"; bad=1; }
  grep -q "$REQUEST"                     <<<"$log" || { echo "  FAIL [$label] the request text is missing from the answer"; bad=1; }
  # The refusal path must still be a refusal: a port nobody listens on is answered by name, not by
  # a hang and not by a pretend success.
  grep -q "tcp: the peer"                <<<"$log" || { echo "  FAIL [$label] dialing a dead port did not refuse by name"; bad=1; }
  # And the peer must have SEEN the request: without this, a console that printed its own input
  # would pass.
  # Counted against the leg's own starting point: the peer log is shared by every leg, so a bare
  # grep would let a later leg pass on an earlier leg's conversation.
  [ "$(grep -c "peer received: b'$REQUEST'" "$PEER_LOG")" -gt "$PEER_SEEN" ] \
    || { echo "  FAIL [$label] the peer never received the request"; bad=1; }
  # The program (ADR-301): answered through its own syscalls; refused without a destination; ended
  # by Ctrl-C while the peer said nothing, and the peer saw its connection end.
  grep -q "$ANSWER_PREFIX$PROGRAM_REQUEST" <<<"$log" \
    || { echo "  FAIL [$label] the program did not receive the peer's answer"; bad=1; }
  grep -q "dial: connection refused"     <<<"$log" \
    || { echo "  FAIL [$label] a started program, handed no destination, was not refused"; bad=1; }
  grep -q "TERMINATED (interrupted by the operator)" <<<"$log" \
    || { echo "  FAIL [$label] Ctrl-C did not end the program waiting on a silent peer"; bad=1; }
  # Before the next program's request, not merely by the end: a guest that never closes still loses
  # the connection when QEMU exits.
  local ended next
  ended="$(grep -n "peer silent: the guest ended" "$PEER_LOG" | tail -1 | cut -d: -f1)"
  next="$(grep -n "peer received: b'$PROGRAM_REQUEST" "$PEER_LOG" | tail -1 | cut -d: -f1)"
  [ "$(grep -c "peer silent: the guest ended" "$PEER_LOG")" -gt "$SILENT_SEEN" ] \
      && [ "${ended:-0}" -lt "${next:-0}" ] \
    || { echo "  FAIL [$label] the interrupted program's connection was not ended when its run was"; bad=1; }
  [ "$(grep -c "peer received: b'$PROGRAM_REQUEST" "$PEER_LOG")" -eq $(( PROGRAM_SEEN + 1 )) ] \
    || { echo "  FAIL [$label] the peer did not receive exactly one program request"; bad=1; }
  # Datagrams (ADR-327): answered by the typed port only, the stray counted, a long one named cut,
  # and a started program, handed no destination, refused.
  grep -q "udp-saw:$UDP_REQUEST" <<<"$log" \
    || { echo "  FAIL [$label] the program did not receive the datagram answer"; bad=1; }
  grep -q "$UDP_STRAY" <<<"$log" \
    && { echo "  FAIL [$label] a datagram from a wrong port reached the program"; bad=1; }
  grep -q "run: query dropped 1 datagram(s) not from the typed address" <<<"$log" \
    || { echo "  FAIL [$label] the stray datagram was not counted"; bad=1; }
  grep -q "query: the answer was cut to 512 bytes" <<<"$log" \
      && grep -q "run: query exited with status $UDP_BIG_BYTES " <<<"$log" \
    || { echo "  FAIL [$label] a long datagram was not reported as cut"; bad=1; }
  grep -q "query: refused" <<<"$log" \
    || { echo "  FAIL [$label] a started program, handed no destination, sent a datagram"; bad=1; }
  # The program that serves (ADR-309), counted from the leg's start like the rest.
  grep -q "echod: listening refused" <<<"$log" \
    || { echo "  FAIL [$label] a started server, handed no port, was not refused"; bad=1; }
  local said
  for said in first second quit; do
    [ "$(grep -c "echo got: b'echod: $said" "$ECHO_LOG")" -gt "$(grep -c "echo got: b'echod: $said" <<<"$ECHOED")" ] \
      || { echo "  FAIL [$label] the server did not answer '$said'"; bad=1; }
  done
  [ "$(grep -c "^held ended" "$ECHO_LOG")" -gt "$(grep -c "^held ended" <<<"$ECHOED")" ] \
    || { echo "  FAIL [$label] the caller the server held was not told when its run ended"; bad=1; }
  [ "$(grep -c "TERMINATED (interrupted by the operator)" <<<"$log")" -ge 2 ] \
    || { echo "  FAIL [$label] Ctrl-C did not end the server"; bad=1; }
  # Inbound (ADR-276): the guest names the peer that called (QEMU's forward dials from 10.0.2.2),
  # prints what it sent, and the host client received the operator's text - counted against this
  # leg's own starting point, like the peer's log above.
  grep -q "usage: listen PORT TEXT"      <<<"$log" || { echo "  FAIL [$label] listening on port 0 was not refused by usage"; bad=1; }
    local from="listen $LISTEN_PORT: 10\.0\.2\.2:[0-9]+ sent" first second
    second="$(grep -En "$from $(( ${#SECOND_KNOCK} + 1 )) byte\(s\), answered ${#LISTEN_ANSWER}" <<<"$log" | head -1 | cut -d: -f1)"
    first="$(grep -En "$from $(( ${#KNOCK} + 1 )) byte\(s\), answered ${#LISTEN_ANSWER}" <<<"$log" | tail -1 | cut -d: -f1)"
    [ -n "$first" ] && [ -n "$second" ] \
        || { echo "  FAIL [$label] the guest did not take both connections dialled from the host"; bad=1; }
    # The second caller was answered while the first was still mid-line: both held a slot.
    [ "${second:-0}" -lt "${first:-0}" ] \
        || { echo "  FAIL [$label] the second caller was not answered while the first was waiting"; bad=1; }
    grep -q "^$KNOCK" <<<"$log" || { echo "  FAIL [$label] what the first client sent never reached the console"; bad=1; }
    grep -q "^$SECOND_KNOCK" <<<"$log" || { echo "  FAIL [$label] what the second client sent never reached the console"; bad=1; }
    [ "$(grep -c "dialer got: b'$LISTEN_ANSWER'" "$DIAL_LOG")" -ge $(( DIALS_SEEN + 2 )) ] \
        || { echo "  FAIL [$label] both host clients did not receive the guest's answer"; bad=1; }
    # Past the silent callers (ADR-305).
    grep -q "^$CROWD_KNOCK" <<<"$log" || { echo "  FAIL [$label] the line sent past the silent callers never reached the console"; bad=1; }
    [ "$(grep -c "crowded dialer got: b'$CROWD_ANSWER'" "$DIAL_LOG")" -gt "$CROWDS_SEEN" ] \
        || { echo "  FAIL [$label] the caller behind the silent ones was not answered"; bad=1; }
  [ "$bad" -eq 0 ] || fail=1
  return $bad
}

mmio_leg() {
  local label="$1" dir="$2" triple="$3" bin="$4"; shift 4
  local -a QEMU=("$@")
  local elf="$ROOT/$dir/target/$triple/debug/$bin"

  printf '========================================================================\n'
  echo "==> $label: building WITH the interactive console"
  printf '========================================================================\n'
  ( cd "$ROOT/$dir" && cargo build --features interactive ) || { echo "  FAIL [$label] build"; fail=1; return 1; }

  local img="$ROOT/$dir/target/tcp-scratch.img"
  dd if=/dev/zero of="$img" bs=1048576 count=1 2>/dev/null

  HOST_PORT="$(free_port)"
  SESSION_ARGV=("${QEMU[@]}" -kernel "$elf"
    -global virtio-mmio.force-legacy=false
    -drive "if=none,format=raw,file=$img,id=blk0" -device virtio-blk-device,drive=blk0
    -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$HOST_PORT-:$LISTEN_PORT" -device virtio-net-device,netdev=n0
    -device virtio-rng-device)
  local log; log="$(mktemp)"

  # A dead port first (the refusal must be named), then the live peer.
  PEER_SEEN="$(grep -c "peer received: b'$REQUEST'" "$PEER_LOG")"
  SILENT_SEEN="$(grep -c "peer silent: the guest ended" "$PEER_LOG")"
  PROGRAM_SEEN="$(grep -c "peer received: b'$PROGRAM_REQUEST" "$PEER_LOG")"
  DIALS_SEEN="$(grep -c "dialer got: b'$LISTEN_ANSWER'" "$DIAL_LOG")"
  CROWDS_SEEN="$(grep -c "crowded dialer got: b'$CROWD_ANSWER'" "$DIAL_LOG")"
  ECHOED="$(cat "$ECHO_LOG")"
  drive_session "$log" 240 "${SESSION_CMDS[@]}"
  sed -n '/interactive console/,$p' "$log"
  check_transcript "$label" "$(cat "$log")"
  local rc=$?
  rm -f "$log"
  return $rc
}

# x86-64 (UEFI under OVMF): the same session, the same checks. `x86_leg LABEL NIC`: with `e1000`
# the machine has no virtio-net at all, as a VMware guest or a real machine has, so the connection
# must ride the NIC the boot kept (ADR-227, ADR-235).
x86_leg() {
  local label="${1:-x86-64}" nic="${2:-virtio-net-pci}" code="" vars=""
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
    echo "  x86-64 leg unavailable on this host (needs qemu-system-x86_64 + mtools + OVMF) — SKIPPED (never a silent pass)."
    return 2
  fi
  printf '========================================================================\n'
  echo "==> $label: building the UEFI image WITH the interactive console"
  printf '========================================================================\n'
  local img="$ROOT/kernel-x86_64/build/aletheia-x86_64-interactive.img"
  CARGO_FEATURES=interactive IMG="$img" "$ROOT/kernel-x86_64/scripts/build-image-linux.sh" \
    || { echo "  FAIL [$label] build"; fail=1; return 1; }
  local work; work="$(mktemp -d)" || { echo "  FAIL no scratch directory"; fail=1; return 1; }
  dd if=/dev/zero of="$work/scratch.img" bs=1048576 count=1 2>/dev/null
  dd if=/dev/zero of="$work/persist.img" bs=1048576 count=1 2>/dev/null
  cp "$vars" "$work/vars.fd"
  HOST_PORT="$(free_port)"
  SESSION_ARGV=(qemu-system-x86_64 -machine q35 -m 256 -smp 4 -cpu qemu64,+smep -nographic
    -drive "if=pflash,format=raw,unit=0,file=$code,readonly=on"
    -drive "if=pflash,format=raw,unit=1,file=$work/vars.fd"
    -drive "if=none,id=boot,format=raw,file=$img" -device ide-hd,drive=boot,bus=ide.0,bootindex=0
    -drive "if=none,format=raw,file=$work/scratch.img,id=blk0" -device virtio-blk-pci,drive=blk0
    -drive "if=none,format=raw,file=$work/persist.img,id=blk1" -device virtio-blk-pci,drive=blk1
    -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$HOST_PORT-:$LISTEN_PORT" -device "$nic",netdev=n0
    -device virtio-rng-pci,disable-legacy=on
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 -no-reboot)
  local log="$work/serial.log"
  PEER_SEEN="$(grep -c "peer received: b'$REQUEST'" "$PEER_LOG")"
  SILENT_SEEN="$(grep -c "peer silent: the guest ended" "$PEER_LOG")"
  PROGRAM_SEEN="$(grep -c "peer received: b'$PROGRAM_REQUEST" "$PEER_LOG")"
  DIALS_SEEN="$(grep -c "dialer got: b'$LISTEN_ANSWER'" "$DIAL_LOG")"
  CROWDS_SEEN="$(grep -c "crowded dialer got: b'$CROWD_ANSWER'" "$DIAL_LOG")"
  ECHOED="$(cat "$ECHO_LOG")"
  drive_session "$log" 400 "${SESSION_CMDS[@]}"
  sed -n '/interactive console/,$p' "$log"
  check_transcript "$label" "$(cat "$log")"
  local rc=$?
  rm -rf "$work"
  return $rc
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

for nic in virtio-net-pci e1000; do
  x86_leg "x86-64 $nic" "$nic"
  case $? in
    0) RESULTS+=("x86-64 $nic : PASS") ;;
    2) RESULTS+=("x86-64 $nic : SKIP") ;;
    *) RESULTS+=("x86-64 $nic : FAIL") ;;
  esac
done

printf '========================================================================\n'
echo "DIALER TRANSCRIPT"
cat "$DIAL_LOG"
cat "$ECHO_LOG"
printf '========================================================================\n'
echo "PEER TRANSCRIPT"
cat "$PEER_LOG"
printf '========================================================================\n'
for r in "${RESULTS[@]}"; do echo "  $r"; done
printf '========================================================================\n'
if [ "$fail" -eq 0 ]; then
  echo "TCP-E2E: PASS — a real connection, opened by a human, answered by a real peer"
  exit 0
fi
echo "TCP-E2E: FAIL"
exit 1
