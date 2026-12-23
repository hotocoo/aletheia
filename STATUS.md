# Aletheia — Implementation Status

## 2026-09-09 — Hosted GUI CSP hardening wave

- The hosted Experience GUI now uses a fresh 128-bit per-response CSP nonce for its trusted inline
  `<style>` and `<script>` blocks. `unsafe-inline` has been removed from the GUI policy; API/error
  responses receive a script/style-disabled policy instead.
- Runtime verification against `127.0.0.1:18787` returned HTTP 200, a matching nonce in the HTML and
  `Content-Security-Policy`, no `unsafe-inline`, and no unresolved nonce placeholder.
- `cargo test --manifest-path aletheia/Cargo.toml --tests` passed: **127 unit + 14 acceptance + all
  integration suites**, including the 3 hosted-GUI security/telemetry tests.
- `rustfmt --check aletheia/src/experience.rs` and `git diff --check` passed. The repository-wide
  `cargo fmt --all -- --check` remains blocked by two pre-existing formatting differences in
  `aletheia/src/capabilities.rs` and `aletheia/src/worldmodel.rs`; those unrelated files were not
  modified by this wave.
- `REQUIRE_X86=1 REQUIRE_DESKTOP=1 bash scripts/e2e-all.sh` passed: **aarch64 full, RISC-V full,
  x86-64 UEFI, and live GUI**; VirtualBox remains an explicit host-architecture SKIP.

## 2026-09-09 qualification snapshot

The current tree was re-qualified after the event-driven x86 input wave. `bash scripts/e2e-all.sh`
passed end to end: aarch64 full, RISC-V full, x86-64 UEFI full, and live GUI workflows on both DT
targets. The x86 smoke gate passed its three-boot persistence/custody sequence; VirtualBox remains
an explicit SKIP on this arm64 validation host. `bash scripts/vinput-e2e.sh` passed the live QEMU
keyboard/tablet workflow with **29 MSI-X hits / 29 foreground wake samples**, and the 100 Hz PIT
watchdog remained active as the recovery path.

Fresh same-host/same-QEMU/TCG comparative measurement with `BOOT_SAMPLES=3 WORKLOAD_OPS=50` recorded
Aletheia boot median **3067 ms** (3074/3058/3067), idle host CPU **3.9%**, and typed echo **115 ms
total / 2 ms per op**. Linux 6.12-lts recorded boot median **2056 ms** (2057/2042/2056), idle host
CPU **2.4%**, and typed echo **1623 ms total / 32 ms per op**. The workload is an end-to-end serial
interactive comparison under identical QEMU/TCG conditions; it is not a GUI pointer-latency or
physical-hardware measurement. The payload sizes were **1,822,208 B** for the Aletheia EFI and
**13,895,207 B** for Linux kernel+initramfs. No physical overclock claim is made.

**As of:** 2026-12-24, latest (PROGRAMS ON SEVERAL HARTS, A TEXT EDITOR, A PROGRAM THAT SERVES, PIPES AND REDIRECTION, SECOND COPIES OF THE MACHINE'S RECORDS, A DISK THAT IS RESET, TCP LOSS RECOVERY, A USB MOUSE AND STICK, COPY AND PASTE, NO REGISTER LEAKS BETWEEN PROGRAMS, UDP FOR PROGRAMS, 252 NAMES, NO USB DEVICE FAILS THE BOOT — ADR-306 to ADR-331; before it JOBS THAT WRITE, PROGRAM SOCKETS, AHCI QUEUED WRITES, CTRL-C FROM A KEYBOARD, FSCK-DROP, SILENT PEERS GIVE WAY — ADR-300 to ADR-305; before it A PROGRAM LISTS OBJECTS, CTRL-C, FSCK-REPAIR, SYN COOKIES, NVME RUN WRITES, AHCI QUEUED READS, A USB HUB, DISPLAY RECOVERY — ADR-292 to ADR-299; before it SLEEP, CHECKED OBJECTS, A LISTENER BACKLOG, USB HOT-PLUG, NVME IN FLIGHT — ADR-287 to ADR-291; before it A PROGRAM WRITES THE OBJECT IT WAS HANDED — ADR-286; before it AN IDLE CORE HALTS — ADR-285; before it THE FIRMWARE IS TOLD WHICH DISK TO BOOT — ADR-284; before it EVERY PROCESSOR WORKS ON THE MODEL — ADR-283; before it A QUANTISED MODEL COMPUTED ON ITS INTEGERS — ADR-282; before it A MODEL LARGER THAN THE HEAP — ADR-281; before it EVERY WEIGHT ENCODING LLAMA.CPP READS — ADR-280; before it A MODEL IN HALVES AND BLOCKS — ADR-279; before it THE RELEASED PACKAGE IS ALSO AN INFERENCE ENGINE — ADR-278; before it THE INFERENCE ENGINE ON A PORT THE MODEL ASKS FOR — ADR-277; before it A LISTENING SOCKET — ADR-276; before it A MODEL ON ANY DISK THE MACHINE HAS — ADR-275; before it THE MACHINE AS AN INFERENCE ENGINE — ADR-274; before it A LANGUAGE MODEL IN INTEGERS — ADR-273; before it v0.9.0, THE HARDENING RELEASE — ADR-264..272; before it AN APPROVAL IS A SECOND PERSON'S DECISION — ADR-272; before it ONE FRAME ALLOCATOR FOR EVERY CPU — ADR-271; before it SMMUV3 PER-STREAM WINDOWS AND ORDERED PUBLICATION — ADR-270; before it THE GPU WEDGES UNTIL RESET — ADR-269; before it HD AUDIO WEDGES UNTIL A LINK RESET — ADR-268; before it VIRTIO-NET AND VIRTIO-RNG WEDGE UNTIL RESET — ADR-267; before it A COMMAND LEFT WITH THE DEVICE WEDGES THE DRIVER — ADR-266; before it THE NETWORK STOPS BEING GUESSABLE — ADR-265; before it NVME AND AHCI COMPLETIONS WAKE THE CPU — ADR-264; before it THE AUDIT WAVE — ADR-263; before it ONE COMMAND RUNS EVERY END-TO-END GATE — ADR-262; before it BLOCK COMPLETIONS WAKE THE CPU ON EVERY CPU — ADR-260/261; before it A NATIVE SYSTEM 1, LAYA WITHOUT PYTHON, CONSOLE ACCOUNTS AND ROLES, BLOCK RUNS, OWNERSHIP, A FASTER NATIVE LAYA, AND v0.7.3 — ADR-237..251; before it DRIVERS FOR DEVICE CLASSES REAL MACHINES SHIP, AND v0.5.0 — ADR-223..228; before it A GAME, AND A CLOCK TO PACE IT — ADR-222; before it THE OPERATOR ADDS PROGRAMS TO THE BOOT — ADR-221; before it THE DESKTOP'S LOOK IS A SETTING — ADR-220; before it THE MACHINE KEEPS ITS SETTINGS — ADR-219; before it A PROGRAM DRAWS IN COLOUR — ADR-218; before it A PROGRAM FEELS THE POINTER OVER ITS WINDOW — ADR-217; before it A PROGRAM HEARS WHAT IS TYPED AT ITS WINDOW — ADR-216; before it A PROGRAM DRAWS INTO ITS OWN WINDOW — ADR-215; before it A PROGRAM'S WRITABLE MEMORY IS SEVERAL PAGES — ADR-214; before it PROGRAMS LEFT RUNNING IN THE BACKGROUND — ADR-213; before it PROGRAMS RUN TOGETHER — ADR-212; before it A PROGRAM LARGER THAN ONE PAGE — ADR-211; before it A PROGRAM HAS WRITABLE MEMORY — ADR-210; before it SYSTEM 1 V3, MEASURED AND NOT SHIPPED — ADR-209; before it THE COMPARISONS, RE-MEASURED — ADR-208; before it A PROGRAM READS THE NAMESPACE — ADR-207; before it A PROGRAM IS HANDED ITS ARGUMENTS — ADR-206; before it A PROGRAM WRITTEN IN RUST — ADR-205; before it A PROGRAM WRITES TO THE CONSOLE — ADR-204; before it A PROGRAM THAT NEVER YIELDS IS PREEMPTED — ADR-203; before it A PROGRAM CANNOT STOP THE MACHINE BY FAULTING — ADR-202; before it A PROGRAM FROM THE NAMESPACE RUNS — ADR-201; before it THE CLOCK KEEPS TIME WHILE THE MACHINE IDLES — ADR-200; before it THE SCHEDULER IS ADVISED WHILE THE MACHINE RUNS — ADR-199, see the dated section below; waves ADR-174..198 are recorded there too. Before it: THE LETHE GOVERNOR WAVES, MERGED — ADR-165..173. The resident performance
advisor (`lethe=12`) and the resident governor on real timer interrupts (`lethed=15`) boot on all three CPUs, 4-7 ms each,
with a live census gated on every target; conformance 383 -> **397**; attack surface measured against Linux and the boot
gap attributed, each its own CI job. Before it: THE BROWSER WINDOW'S OWN KEYS — ADR-164. While the browser window holds focus,
`Ctrl+1..9` follow link `[n]` of the page it shows, `Ctrl+B` goes back and `Ctrl+F` forward; the desktop latches one
`BrowserRequest` and the console session resolves it through the same navigator as `follow`, `back` and `forward`, so
the window refuses exactly what the console refuses and names a missing link or empty history. Proved live on both
device-tree targets by `scripts/browser-e2e.sh`; conformance unchanged (383). Before it: AN INTERACTIVE BOOT PAYS FOR CONTRACTS, NOT STORMS — ADR-163. One constant per
`kmain`, `STORMS_AT_BOOT = !cfg!(feature = "interactive")`, keeps the seven load blocks (bench, soak, mlrisk-stress,
wmstorm, schedstorm, fsstorm, shellstorm) and aarch64's post-suite perf pass in the GATE image only; the interactive
image prints one `[boot] deferred ...` line naming them and where they are proved. Gate images unchanged (conformance
383, every expected map); the interactive boot's suite time fell 3847 -> 1410 ms on aarch64 (63%), 2265 -> 1150 ms on
riscv64 (49%), and on x86-64 to 436 ms on the input gate's machine (which has no remapping unit; the VT-d suite stays
before the prompt where one exists, because enforcement is a security property). Before it: BOOT COST, MEASURED — ADR-162. A stopwatch over the Hal clock
(`kernel-core/src/boottime.rs`) prints `[boot] FAMILY suite: N ms` under every suite marker and one `[boot] suites: N
timed, T ms total, slowest F at S ms` line before the console, on all three CPUs, without touching a marker line.
`docs/BOOT-COST.md` is the harvest (regenerated by `scripts/boot-cost-harvest.py`): aarch64 3723 ms, riscv64 2348 ms,
x86-64 4493 ms of suites-to-console, under 32 ms unattributed on each. x86-64's boot IS the VT-d suite (`dmar`, 3511 ms,
78%); aarch64's largest cost is the performance-validation pass after the suites (`perf-report`, 1316 ms, 35%);
everywhere else the storms and the bench are the cost and the contract suites cost tens of milliseconds each. Before
it: THE HOSTILE PAGE — ADR-161. `kernel-core/tests/hostile_page.rs` is a seeded,
dependency-free property campaign over the browser stack, run under `scripts/property-campaign.sh` on every push:
generated adversarial HTML (unterminated tags, script bodies, control bytes, deep nesting, past the input bound) into
guarded buffers - nothing panics, nothing written past a buffer, every shown byte printable, script content never
shown, every cut said, rendering deterministic; generated HTTP answers with lying lengths, both framings at once,
chunk sizes past the digit bound, bad headers, flipped bytes and truncations - read exactly when honest, refused when
not, never misread; URLs of every byte round-tripping through their text and never splitting a request line; a
navigator under random trust/block/go/back/forward/forget never resolving a host the operator did not allow. Threat
model boundary B-14 names the remote page. Before it: THE BROWSER WINDOW, LIVE — ADR-160. The console's `input` readout reports the browser
window's own state (`browser: url "...", page N bytes, first "..."` / `fetching` / `no page`), and a new live gate,
`scripts/browser-e2e.sh`, boots the desktop's devices and the network on one machine on both device-tree targets,
pins the peer with `trust`, focuses the window with `Alt+5` through the real virtio keyboard, types a URL key by
key, presses Enter, and reads the fetched page back FROM THE WINDOW while the peer logs the GET; then types a
plaintext URL and reads `refused: plaintext` from the window with nothing dialed. In CI as its own job. Before it:
LETHE'S POLICY CONTRACT — ADR-159, Lethe stage N6 delivered; Track 2 of
`docs/LETHE-INTEGRATION.md` is complete. `kernel-core/src/policy.rs` proves eight invariants against the browser as
built: plaintext refused as plaintext and never rewritten; an operator-filled block list (`block HOST`) checked before
the trust table and on `back`; the renderer makes no requests; third-party links named and dialed only to a pinned,
unblocked host; one fixed user agent; a `Set-Cookie` kept nowhere; `forget` emptying history, page and links while
trust and blocks stay; a fresh navigator holding nothing. `policy=8` on all three CPUs, `console=51`, conformance
374 -> 383, `block`/`forget` proved live in `scripts/https-e2e.sh`. Before it: THE CONTENT RENDERER — ADR-158,
Lethe stage N5 delivered. `kernel-core/src/content.rs`
renders a bounded, fail-closed subset of HTML into lines: headings, paragraphs, breaks, lists, `pre`, links and the
title; script and style CONTENT dropped whole and counted; every other tag invisible, its attributes never text;
input 8 KiB, output the grid, links sixteen, nothing executed, nothing grown. `go` renders `text/html` through it,
`follow N` opens link `[N]` through the same refusals as any URL. `content=8` on all three CPUs, `console=50`,
conformance 365 -> 374, LIVE against the real server's HTML page in `scripts/https-e2e.sh`. Before it: THE BROWSER
WINDOW — ADR-157, Lethe stage N4 delivered. The desktop has a fifth
managed window, `browser`: a URL line the person types into and the page the model rendered, on the same contract as
the terminal, monitor, files and shortcuts windows (a `TextGrid`, a window-manager slot, a taskbar button, `Alt+5`).
The desktop owns no network and no trust: Enter LATCHES the URL, and the console session collects it on its idle
turn, navigates through its own `Navigator` (the same host table `trust` fills, the same fetch `go` uses) and pushes
the page back. Nine-cell taskbar buttons make five fit the 640-pixel panel with the launcher and four workspace
buttons, proved by the persona layout suite. The live desktop gates require `5 managed windows`. Previously: THE
BROWSER NAVIGATES — ADR-156, Lethe stage N4 started. `kernel-core/src/browser.rs`
is the navigation model, touching no wire: `https://` only (`http://` refused as PLAINTEXT, never downgraded to), a
table of eight hosts a person pinned with `trust NAME IP PIN` (no DNS, no root store, nothing pre-installed; an
unpinned host is refused before any address is dialed; the ninth is refused, not evicted), a history ring of eight
walked by `back`, and a bounded page rendered into a `TextGrid` and cut at its last row. From the console, `go URL`
prints the page the window will show. `browser=8` on all three CPUs; `console=49`; LIVE in `scripts/https-e2e.sh`:
an unpinned host refused, plaintext refused, `trust`, two pages from the real server, `back`. Conformance 356 -> 365
core behaviours. The managed window is the next rung. Previously: THE HTTP/1.1 CLIENT — ADR-155, Lethe stage N3
delivered. `kernel-core/src/http.rs`
builds a `GET` with `Connection: close` and reads the answer with every length the peer names checked against the
bytes that arrived: status line and version, each header's colon and bound, the header count, each chunk's hex size
and CRLF, a Content-Length the body must honour. Two body boundaries (Content-Length with chunked, or two
Content-Lengths) are refused as AMBIGUOUS rather than resolved — two parsers disagreeing about a body's end is the
whole of a request-smuggling bug. A body larger than the caller's buffer is truncated and said so. The console's
`https ADDR PORT NAME PIN PATH` runs the request over ADR-151's conversation under the operator's pin. `http=8` on
all three CPUs; LIVE in `scripts/https-e2e.sh` (a CI gate) against Python's `http.server` behind OpenSSL: a
Content-Length body, a chunked body reassembled, a 4000-byte body truncated to 2048 and said so, a 404, a wrong
pin refused by name. `console=48`. Conformance 347 -> 356 core behaviours. Previously: AN ENTROPY SOURCE —
ADR-153, and HEAP HEADROOM — ADR-154. ADR-151's
one named gap is closed: `kernel-core/src/entropy.rs` is a virtio-rng driver on the shared virtqueue behind a
one-sentence contract (fill the whole buffer or refuse by name), every draw checked for the failure modes a
broken device actually has (all one value, the same answer twice, no answer), the DMA gate enforced; the boot
suite proves it (`entropy=6` on all three CPUs) and KEEPS it, and the console's `tls` keys are made from it —
a machine without the device opens no conversation and says so, no fallback to the clock. Every gate that
boots a networked guest attaches the device; VirtualBox lists the family as skipped by name. Lethe stage N2 is
delivered without a caveat. ADR-154, from two red runner gates the re-runs did not clear: the interactive
aarch64 boot reached its console with the 12 MiB bump heap spent (`memory allocation of 536576 bytes
failed` at the console's RAM disk). One handshake now serves the handshake suite's last three checks, all
three heaps are 16 MiB, and every boot prints its margin (`[boot] heap: ... free after every suite`,
`[console] heap: ... free`). Conformance 341 -> 347 core behaviours. Previously: THE KERNEL SPEAKS TLS —
ADR-151. `kernel-core/src/tlsclient.rs` joins
the handshake (ADR-144..149), the record layer (ADR-143) and the TCP client (ADR-139/140) in one bounded
pump, and the console gained `tls ADDR PORT NAME PIN TEXT`: the OPERATOR states the DNS name the peer must
speak for and the Ed25519 root they trust, as 64 hex digits — this console ships no root of its own. The
time is the platform's own clock (ADR-148). `tlsclient=8` on all three CPUs over a stand-in server whose
CertificateVerify is the independently signed fixture; and LIVE, in `scripts/tls-e2e.sh` (a CI gate): the
aarch64 and RISC-V guests dial Python's `ssl` (OpenSSL) on the runner through virtio-net, report `peer
verified as aletheia.test under the pin`, the peer logs `TLSv1.3` and the request it received in the clear
only on its side, and the protected answer comes back on the serial line; the same server under a pin one
digit off is refused BY NAME before a byte of the request leaves the guest. Everything allocates ONCE
(`TlsPump`, `Handshake::rebind`): the first draft built per conversation and the desktop that boots after
the suite found the heap gone. **Named gap:** the ephemeral key is seeded from timer readings; this kernel
has no entropy device, so `tls` is a demonstration on a private network until one lands (next rung).
Lethe stage N2 is delivered with that caveat. Also ADR-152: the VMDK CID normalizer spliced the whole
file and, one time in sixteen (a 7-digit CID), grew it by one byte — every grain moved, OVMF found no
disk, the packaged boot hung to its watchdog and two builds disagreed about a digest; it now rewrites
inside the descriptor region, self-tests both shapes, and the packager verifies every VMDK against its raw
image with `qemu-img compare`. Conformance 332 -> 341 core behaviours. Previously: A COMPLETION BUDGET IN
TIME — ADR-150. The aarch64 boot gate on the
GitHub runner failed twice in two runs at two different storage invariants and passed on re-run both
times: `virtioblk::submit` bounded its wait for a completion in POLLS (fifty million), and a spin count
measures how fast this CPU looks, not how long the device has had — on a starved runner a healthy disk
was declared dead. `VirtioHal` now has `now_ns()` and the wait is bounded on the platform clock
(twenty seconds; probe suites set half a second per kick). Host proof: with a clock that leaps past the
budget on its first tick a silent device is refused after one look, so the bound is the time, not the
count. Also: the reproducibility gate's drift report died under `set -o pipefail` at its first `cmp`
and printed nothing; it now survives and uses `od`, and the packager verifies its own manifest before
zipping. Previously: THE HANDSHAKE COMPLETES — ADR-149. ADR-144's handshake stopped at
the server's CertificateVerify because it could not check it. Now `PeerVerifier::verify` returns the
peer's KEY, and CertificateVerify is checked under that key — never one the message carries — over the
transcript this client saw (RFC 8446 §4.4.3); a wrong scheme, a wrong length, a bad signature or a
signature over a different transcript each end the handshake by name. The client's own Finished exists
and is refused as out of order until the server's Finished verifies. The fixture CertificateVerify was
signed by `scripts/tls-fixtures.py` (OpenSSL, via Python) with the leaf's private key, a key this
kernel does not have. `tlshandshake=12` on all three CPUs: **under a pinned root the handshake reaches
Done and application traffic keys exist.** Conformance 330 -> 332 core behaviours. **This kernel still
does not speak TLS to a live peer:** the handshake, the record layer and the TCP client are three proved
pieces not yet joined over a socket. Previously: THE WALL CLOCK — ADR-148. ADR-147's verifier refused a time of zero
because this kernel had no clock. Now every target reads its own real-time clock (PL031 on aarch64 with
its PrimeCell identity checked first, the goldfish RTC on RISC-V, the CMOS RTC on x86-64 read twice
until two snapshots agree), and `kernel-core/src/clock.rs` is the contract: a reading is PLAUSIBLE
(2026 to 2100) or it is a named refusal — a clock that says 1970 is the absence of a clock wearing a
number. One shared civil-date conversion now serves the certificate reader and every clock driver.
`clock=7` on all three CPUs, including: **the platform's own time builds a verifier that accepts the
pinned fixture** — the first certificate this kernel judges at a time it read itself. Each kernel prints
its reading at boot for a person to check against their watch. Conformance 323 -> 330 core behaviours.
**This kernel still cannot speak TLS:** CertificateVerify is not yet checked. Previously: THE PINNED
VERIFIER — ADR-147. `kernel-core/src/trust.rs` is the
first `PeerVerifier` that can say yes, and it says yes to exactly one shape: a leaf signed DIRECTLY by
one pinned Ed25519 root, speaking for the expected name, inside its window at a time the caller
supplies. A pin rather than a store: no chain to walk, so no path building, no intermediates, no
chain-walking bug — certificates after the leaf are framed and never read. The clock is a constructor
argument and a time of zero or less is refused by name (`NoClock`): read as the epoch it would find
every certificate not yet valid, read as "skip" it would accept every expired one. The signature is
checked FIRST, so nothing in an unsigned document is read as a fact. 9 new boot invariants (`trust=9`)
on all three CPUs against a real OpenSSL root-issued leaf, plus `tlshandshake=10`: with a pinned root
and a chain it signed the handshake now passes the server's Certificate and stops at
CertificateVerify by name. Conformance 313 -> 323 core behaviours. **This kernel still cannot speak
TLS:** CertificateVerify is not yet checked and the platform has no clock. Previously: THE
CERTIFICATE READER — ADR-146. Certificate parsers are where TLS
clients get compromised, and the historical failures share one shape: a parser that reads what a
length CLAIMS instead of refusing what the buffer cannot hold. `kernel-core/src/x509.rs` is
therefore a DER reader with a bounded nesting depth, DER's minimal definite length encoding
enforced (indefinite and non-minimal forms are how two parsers are made to see different documents,
which is the whole of a signature-bypass bug), and a named refusal for every malformed shape. It
returns the `tbsCertificate` bytes AS THEY APPEARED — a re-encoded tbs is a different document, and
verifying over it would verify nothing. A certificate that is not Ed25519 is refused by name rather
than half-understood, a wildcard name covers exactly one label and never a subtree, and a time this
reader cannot read is a refusal rather than a zero that would make a certificate valid from the
epoch. 9 new boot invariants (`x509=9`) on all three CPUs against a real OpenSSL-issued
certificate — including that its own signature verifies over the tbs bytes this reader returns, and
that EVERY truncation of it is refused. Conformance 304 -> 313 core behaviours. **This kernel still
cannot speak TLS:** no trust root, no clock for validity windows. Previously: SHA-512 AND ED25519
VERIFICATION — ADR-145 builds the signature
half of the certificate verifier ADR-144's handshake refuses to run without. Verification ONLY: a
TLS client checks signatures and never makes them, so this kernel has no private-key path at all.
The curve arithmetic reuses X25519's field rather than copying it, because two carry chains are two
places for a carry bug and only one would have published vectors pointed at it. The cofactored
equation of RFC 8032 §5.1.7 is used deliberately: it accepts exactly what batch verifiers accept,
and it removes a scalar reduction that has no published vectors of its own — the kind of code that
is wrong quietly. What is NOT relaxed is malleability: S at or above the group order is refused by
name, because accepting S+L accepts a second signature for one message. 13 new boot invariants
(`sha512=5`, `ed25519=8`) on all three CPUs; conformance 291 -> 304 core behaviours. On the host,
three signatures made by OpenSSL over keys and messages this kernel never saw all verify, every
cross-pairing is refused, and every single bit of a signature and of a message is swept. **This
kernel still cannot speak TLS:** no X.509 parsing, no clock for validity windows, no name checking,
no trust root. Previously: THE TLS 1.3 HANDSHAKE, BUILT SO IT CANNOT BE USED INSECURELY —
ADR-144. A TLS handshake that completes without checking who it is talking to is worse than no TLS
at all, because it looks encrypted, and certificate verification is the one step whose absence
produces no error, no warning and no visible difference. This kernel has no X.509 parser, no
signature verification and no trust root — so the handshake takes its verifier as a CONSTRUCTOR
ARGUMENT, the only implementation in the tree refuses every peer, and `application_keys()` returns
`None` on every path. The boot suite and a host test prove the negative directly: no sequence of
messages, in any order, reaches application traffic keys. When a real verifier arrives it will be an
addition rather than the removal of a guard someone has to remember. The rest is the usual shape:
the offer is exactly one suite, one group, one signature scheme and one key share; RFC 8446's
downgrade sentinels are checked (a client that ignores them can be talked down to TLS 1.2 by anyone
in the path); every parse refuses rather than reads; the transcript binds the keys to every byte of
what was said; Finished is compared in constant time. 9 new boot invariants (`tlshandshake=9`) on
all three CPUs; conformance 282 -> 291 core behaviours. **This kernel still cannot speak TLS** —
and now it cannot pretend to either. Previously: THE TLS 1.3 RECORD LAYER — ADR-143 builds the part of TLS where
every mistake is silent. A sequence that does not advance reuses a nonce and lets anyone watching
XOR two records together; a header that is not associated data lets an attacker rewrite a length in
flight; a content type read from the OUTER header (which always says `application_data`) lets a peer
claim a record is whatever it likes; a failed tag returned as a soft error gives an attacker one
guess per record for the life of the connection. So each of those is an invariant rather than a
comment: `kernel-core/src/tlsrecord.rs` is a pair of sequence-numbered state machines over the
ChaCha20-Poly1305 this kernel already proves, the header IS the associated data, the real content
type is the last non-zero byte of the decrypted inner plaintext, an all-padding inner plaintext is a
decode error, a failed tag is FATAL, the sequence is refused rather than wrapped, and a rekey
resets it only because the key changes with it. One allocation at construction; none per record,
because the record rate is the peer's to choose. 9 new boot invariants (`tlsrecord=9`) on all three
CPUs; conformance 273 -> 282 core behaviours. On the host it interoperates with OpenSSL in BOTH
directions: it opens what OpenSSL sealed, and sealing the same content here produces exactly the
same bytes. **This kernel still cannot speak TLS:** no handshake state machine, no certificates, no
trust root. Previously: X25519, THE KEY EXCHANGE — ADR-142 gives stage N2 its second rung:
RFC 7748's Montgomery ladder over GF(2^255-19), with fixed 255 iterations, a masked conditional swap
rather than a branch, a fixed inversion chain, no allocation, clamping inside the function and the
peer's high bit masked. The part that matters most is a REFUSAL: an all-zero shared secret is
`X25519Refusal::SmallOrder`, because RFC 8446 §7.4.2 requires aborting there — a peer sending a
small-order point is making both sides agree on a key it already knows, and an implementation that
returns those 32 zero bytes has handed its caller a key that works perfectly and protects nothing.
The zero test is constant-time, because branching on it would leak which peers are hostile. 7 new
boot invariants (`x25519=7`) on all three CPUs against RFC 7748's published vectors; conformance
266 -> 273 core behaviours. The host tests pin public keys and shared secrets against OpenSSL
through Python's `cryptography`, refuse ALL SEVEN published small-order points, and run RFC 7748's
iterated ladder a thousand rounds — an error anywhere in the field arithmetic diverges under
iteration and never comes back. The first run found one: the ladder constant was 121666 rather than
a24 = 121665, and every vector failed at once, which is why the vectors are in the boot suite rather
than in a comment. **This kernel still cannot speak TLS:** no record layer, no handshake state
machine, no certificates, no trust root. Previously: THE TLS 1.3 KEY SCHEDULE — ADR-141 starts Lethe stage N2 at the
part where a mistake is invisible. A wrong length is a failed handshake; a wrong ORDER is a key
derived from zeros that looks exactly like a correct key to every test written about it, and only
the peer can tell. So `kernel-core/src/hkdf.rs` is a state machine, not a bag of functions: Early ->
Handshake -> Master, with every out-of-order derivation a NAMED, counted refusal. HKDF's 255-block
bound is enforced by a refusal rather than a wrapping counter (a counter that wraps repeats key
material); a label too long for the wire format is refused rather than truncated (a truncated label
is a different label, deriving a different key in silence); the `HkdfLabel` encoding is exposed so
the bytes this kernel writes can be read rather than assumed. 9 new boot invariants (`hkdf=9`) on
all three CPUs against RFC 5869's published vectors and RFC 8446's exact encoding; conformance
257 -> 266 core behaviours. The host tests add what a boot suite cannot: the traffic keys and the
full handshake/application secrets are checked against an INDEPENDENT implementation written from
the RFCs, because a key schedule that agrees only with itself derives keys no peer can reproduce.
**This kernel still cannot speak TLS:** no key exchange, no record layer, no handshake state
machine, no certificates, no trust root. Previously: THE FIRST LIVE TCP CONVERSATION — ADR-140. This kernel has now
spoken TCP to a program it did not write, driven by a person at a console. `net_suite` hands the
proved device back instead of consuming the only NIC (the kernel used to prove its network and then
have none), each target keeps it in a boot-written static that only the console's thread reads, and
the console gained one command: `tcp ADDR PORT TEXT`. Every bound is this machine's — the local
port, an initial sequence number drawn from the clock because it must be unpredictable on a real
network, a fifth-of-a-second retransmission timeout, a poll budget and a 512-byte reply — so a peer
can make this slow but cannot make it unbounded. The new gate `scripts/tcp-e2e.sh` (in CI) starts a
REAL socket server on the host loopback and dials it from the guest through QEMU's user network:
the peer's own transcript shows the request arriving, and the answer the PEER prefixes comes back on
the serial line, so a console echoing its own input cannot pass. A port nobody listens on is refused
by name rather than hanging. `tcp` is classified DESTRUCTIVE for hosted approval: nothing on the
medium changes, and it is outward facing — it announces this machine to a peer that did not ask.
2 new console invariants (`console=46`) on all three CPUs. Still absent above the transport: no
TLS, no HTTP, no DNS, one connection at a time, no listening socket. Previously: TCP MEETS THE LINK — ADR-139 gives the transport somewhere to run
without giving the driver an opinion about TCP. `kernel-core/src/tcpnet.rs` names what a TCP client
needs from a network as an `Ipv4Link` of exactly three methods (send a datagram, take one addressed
to us, say our own address) and carries one request/response conversation over it inside a BUDGET of
poll turns, naming its refusal when the budget is spent rather than waiting on a peer's decision.
`virtionet.rs` gains exactly two carrying methods and no more. A reply larger than the caller's
buffer is truncated rather than overflowed, and bytes already received are never thrown away by an
expiring budget. 3 new boot invariants (`tcpnet=3`) on all three CPUs, proved over a scripted link
rather than a device; the conformance contract grew 252 -> 255 core behaviours. **No live machine
opens a socket yet:** no console command and no boot-time conversation uses the join, so the first
real TCP conversation on this kernel is still the next rung. Previously: TCP, THE TRANSPORT A
BROWSER NEEDS — ADR-138 closes stage N1 of
`docs/LETHE-INTEGRATION.md`, which that page named as the blocker for everything below it. TCP
arrives the way every other contract in this tree arrives: as a bounded model with no device in it.
`kernel-core/src/tcp.rs` is the wire (a data offset that lies about the buffer is refused, the
checksum is verified over the pseudo-header so a segment re-addressed in flight cannot verify, and
sequence numbers are compared as WRAPPING differences rather than integers); `kernel-core/src/
tcpconn.rs` is the connection (RFC 793's client states over fixed send and receive buffers, a fixed
retransmission timeout, and a budget after which a silent peer is declared gone BY NAME rather than
waited on forever). Nothing is reassembled, and data the receive buffer cannot keep is never
acknowledged — a stack that acknowledges what it dropped has lost it silently. 24 new boot
invariants (`tcp=9`, `tcpconn=15`) hold on all three CPUs, proved by driving REAL bytes through the
real builder and parser; the conformance contract grew 228 -> 252 core behaviours. The allocation
claim is measured, not asserted: two hundred segments in and out move the platform's own heap
watermark by zero. Host tests flip every single BIT of a valid segment (all refused), drop every
third segment on a scripted peer (every byte still arrives in order), and stall a peer completely
(the connection ends inside its budget). **Not yet attached to virtio-net:** no live machine opens
a socket in this wave, so what is delivered is the transport's contract, and the integration page
says exactly that. Previously: THE FILE PANEL AND THE NAMESPACE CROSSING — ADR-137 gives the
desktop a fourth managed window that shows what is on the disk, without giving the desktop a disk.
`kernel-core/src/filepanel.rs` is a bounded, allocation-free MODEL: it allocates once at
construction, reuses that row storage for every listing, and is total on an empty listing, on one
longer than its capacity and on a name longer than its row, counting every truncation. The console
feeds it — it is the only component holding both a mounted filesystem and its device — through the
new `shell::run_loop_serviced` hook, which reads the directory once per completed command line and
does NO device work on an idle turn unless a row was activated, so a slow disk delays a typist
rather than the compositor. Opening a row prints that object back through the console, bounded to
512 bytes with every unprintable byte shown as a dot, so a panel pointed at a binary cannot drive
the terminal. 13 new boot invariants (`filepanel=13`) and 2 more console invariants
(`console=44`) hold on all three CPUs; the conformance contract grew 213 -> 228 core behaviours.
The end-to-end proof is live rather than modelled: in `scripts/vinput-e2e.sh` a `write` typed on
the serial wire appears in the panel on the next settle, and the row opened with the real virtio
keyboard prints that object back on the serial wire. Previously: THE DESKTOP SHELL PERSONA — ADR-136 turns the desktop's layout
convention into an explicit pure value. `ShellPersona::{Aletheia, Windows, Macos, Gnome}` resolves
the chrome's measurements into ONE `ChromeLayout` that the panel painter and all three hit maps
read, so they cannot disagree; `Alt+P` cycles the convention as a MOVE that rebuilds no surface and
allocates nothing. The in-house persona reproduces the historic layout byte for byte. 8 new boot
invariants hold on all three CPUs (`persona=8`); the conformance contract grew 205 -> 213 core
behaviours. The reachability invariant FOUND and closed a live defect: at eighteen cells per
application button the chrome needed 720px on a 640px scanout, so workspace buttons 3 and 4 were
painted off the right edge and could not be clicked; the button is now fourteen cells. Also repaired
three doc/CI gates that were red on main before this wave — a stale `textgrid` conformance row, an
undocumented `hwpm.rs` asm site with drifted unsafe counts, and `scripts/desktop-e2e-dt.sh` running
in no CI job. Previously: X86 INTERACTIVE INPUT — ADR-135 makes the existing virtio-input MSI-X
wake path the default for the `interactive` x86-64 build. The interrupt remains wake+EOI only and a
100 Hz PIT is retained as a lost-interrupt watchdog. `scripts/vinput-e2e.sh` passed with real QEMU
keyboard/tablet events and reported **29 MSI-X hits / 29 wake samples**; the live workflow also
verified the watchdog at 100 Hz. The full `kernel-core` suite passed (**133 unit tests, 7 bench tests,
all integration/doc tests**). Fresh same-host/same-QEMU comparative measurement with 20 typed echo
round-trips recorded Aletheia **63 ms / 3 ms per op** versus Linux **623 ms / 31 ms per op**; boot
was **3055 ms** vs **2061 ms** and idle host CPU **4.2%** vs **2.3%**. This console benchmark is
not a direct measurement of GUI pointer latency, so no GUI latency delta is claimed from it. Before
that: X86 QUALIFICATION HOT-PATH — ADR-134 compiles MSI-X/timer wake-latency
telemetry only into the explicit `input-msix` qualification build, removing dead telemetry state and
sampling calls from the normal interactive desktop hot path while preserving the complete A/B
measurement surface. `scripts/vm-e2e-x86.sh` passes with the normal interactive build, and the
`interactive,input-msix` release image also builds successfully. Before that: POINTER FAST LANE —
ADR-133 gives the interactive desktop pump a
one-event pointer fast lane before the bounded keyboard burst, preventing a noisy keyboard from
delaying cursor/focus input behind the full keyboard budget while preserving the existing bounded
work and authority paths. `cargo test --manifest-path kernel-core/Cargo.toml` passed with **133 unit
tests plus all integration/doc tests**; `scripts/vinput-e2e.sh` passed with the real virtio
keyboard/tablet workflow. This is a latency/fairness improvement, not an interrupt-driven virtio
claim. True device-interrupt delivery remains open. Before that: CROSS-TARGET 1 kHz DESKTOP CADENCE — ADR-132 raises the interactive
aarch64 and RISC-V timer-driven desktop pump from 250 Hz to 1 kHz / 1 ms nominal cadence, matching
x86-64. The timer remains a wake signal and all compositor/input/framebuffer work stays foreground-only.
The change is intended to reduce timer-driven input latency; interrupt-driven virtio-input remains open.
Fresh verification after ADR-132: `bash scripts/desktop-e2e-dt.sh` PASS on both aarch64 and RISC-V, and
`bash scripts/e2e-all.sh` PASS with aarch64 full, RISC-V full, x86-64 UEFI full, and live GUI all green;
VirtualBox remains an explicit SKIP on this arm64 validation host. Same-host QEMU/TCG comparative run
(`BOOT_SAMPLES=2 WORKLOAD_OPS=10`) measured Aletheia boot median **6153 ms**, idle host CPU **3.6%**,
typed echo **9 ms/op** (92 ms total); Linux measured **5165 ms**, **1.2%**, and **33 ms/op** (333 ms
total). This benchmark is a fresh baseline for the current tree; the cadence change targets DT GUI input
latency and is not inferred from the x86 serial workload. No physical overclock claim is made.
Before that: CROSS-TARGET DESKTOP CADENCE — ADR-131 raised the interactive aarch64 and
RISC-V timer-driven desktop pump from 100 Hz to 250 Hz / 4 ms nominal cadence, matching x86-64. The
live DT workflow was re-run after the change: aarch64 PASS and RISC-V PASS, including real QEMU
virtio keyboard/tablet events, pointer mapping, focus routing, shell input, and a desktop shortcut.
This is explicitly a timer-latency posture; interrupt-driven virtio input remains open. Before that:
PER-CPU HARDWARE PERFORMANCE POSTURE — ADR-129 applies the architectural
HWP performance request independently on every x86-64 AP after it enters long mode, closing the
multi-core gap where only the BSP received the requested performance posture; the SMP gate now
requires every online AP to accept its own request when HWP is available, while unsupported CPUs
remain fail-closed. `scripts/vm-e2e-x86.sh` passes with the structured marker map updated to `smp=23`.
The validation QEMU CPU reports HWP unsupported, so physical HWP behavior remains hardware-qualified
work rather than an invented benchmark claim. Before that: HOSTED GUI TRANSPORT HARDENING — ADR-128 makes the Experience HTTP
boundary incrementally framed and bounded at 64 KiB, rejects malformed framing and cross-origin browser
requests, adds short read/write timeouts, and strengthens browser isolation headers. Targeted GUI tests
remain green; live `aletheiad gui` returned HTTP 200 with the security headers and an evil Origin was
refused with HTTP 403. Oversized-body server rejection is implemented but its live probe was not counted
because the local curl client refused to construct the oversized payload. Before that: LIVE GUI E2E PARITY — ADR-127 adds `scripts/desktop-e2e-dt.sh`, which
boots the actual `interactive` aarch64 and RISC-V kernels and drives real QEMU virtio keyboard/tablet
events through the timer-pumped desktop. Verified pointer mapping, click-to-focus, hardware keyboard
execution of `help`, and desktop keyboard window-management on BOTH targets; integrated into
`scripts/e2e-all.sh`. Full `REQUIRE_DESKTOP=1 bash scripts/e2e-all.sh` passed: aarch64 PASS, RISC-V PASS,
x86-64 PASS, live GUI PASS; VirtualBox remains SKIP because this validation host is arm64. Same-host
QEMU/TCG comparative benchmark also re-ran: Aletheia boot median 3050 ms, idle 1.7%, typed echo
3 ms/op in the 25-op sample; Linux boot median 2043 ms, idle 2.7%, typed echo 36 ms/op. Before that:
EXPERIENCE/PERFORMANCE OBSERVABILITY — the hosted GUI now has a
capability-gated Performance surface with average, P95, P99, max, and bounded rolling request-dispatch
latency telemetry; the service keeps a fixed 256-sample window with no per-request allocation. The GUI
also sends a strict browser security-header policy (CSP, CORP, Permissions-Policy, no-store) while
keeping bearer tokens out of rendered capability/telemetry data. Targeted GUI/security verification:
3/3 tests passed. Same-host QEMU/TCG comparative benchmark remains independently measured below.
Before that: HARDWARE PERFORMANCE RUNG — `kernel-x86_64/src/hwpm.rs` now drives an
explicit Intel HWP performance posture when architectural HWP is present: min=`guaranteed`,
max=`highest`, desired=`highest`, EPP=0, with MSR readback verification; this stays strictly inside
the CPU-advertised envelope and does not pretend to be unlocked-ratio overclocking. Current QEMU
`qemu64` correctly reports HWP unsupported, so no unsafe MSR probing occurs. Same-host QEMU/TCG
comparison re-run: Aletheia boot median 3067 ms (3067/3070), idle 1.6%, typed echo 45 ms/10 ops;
Linux 6.12.81 boot median 2060 ms (2060/2062), idle 2.1%, typed echo 308 ms/10 ops. The measured
interactive workload remains materially faster on Aletheia, while boot remains slower because the
comparison intentionally boots Aletheia through UEFI and Linux directly with `-kernel`. Full x86
smoke gate reached QEMU exit 33 and all required markers including the three-boot persistence/custody
workflow; physical HWP performance-mode validation remains pending because the current validation host
is QEMU. Before that: INPUT HOT-PATH — `kernel-core/src/vinput.rs` now batches receive-buffer
repost notifications in bounded groups of four, flushes a short pending batch at observed quiescence,
and exposes live keyboard/pointer doorbell counters; `kernel-core/src/desktop.rs` reports them and the
terminal queue is O(1) FIFO via `VecDeque`; ADR-126. This preserves DMA validation and bounded queue
semantics while reducing MMIO notification work on bursty input. Targeted vinput verification: 10/10
passed. Full kernel-core verification is still running; no commit/push claim is made until it settles.
Before that: COMPOSITOR HOT-PATH — `kernel-core/src/compositor.rs` now collects
bounded repaint regions in fixed stack storage and walks live z-order directly, removing per-frame
heap allocation while preserving clipping/damage/z-order authority; ADR-125; this wave also restored
cross-target `Hal` implementations for the target-specific Virtio seams and synchronized stale GUI
E2E marker expectations to the current three-window desktop. Live verification: aarch64, RISC-V and
x86-64 VM gates PASS; real virtio-input workflow PASS; same-host QEMU/TCG comparative benchmark PASS
(Aletheia idle 0.3% vs Linux 0.9%; typed echo 35 ms/op vs 266 ms/op in the measured run). VirtualBox
remains SKIP on this arm64 host. Before that: REPRODUCIBLE RELEASE ARTIFACTS — qemu-img's random VMDK `CID` is now
normalized from the exact raw image payload, ZIP entries use fixed metadata and sorted paths, and
`scripts/reproducible-release.sh` builds the release twice and requires byte-identical ZIP bytes plus
matching digest metadata; CI runs the gate on every push while the normal release path still boots
its packaged VMDKs before publication, ADR-090; PROPERTY CAMPAIGNS — `scripts/property-campaign.sh`
runs 64 deterministic generated load shapes on every push/PR, captures the seed and failure log,
shrinks failing shapes, and a scheduled workflow runs 512 nightly with retained artifacts; before that:
THE CONSOLE SESSION THAT NEVER GROWS — the
fourth hot path measured and
the only one a human drives: ~453 bytes per command, closed to ZERO by a fixed stack `LineBuf` behind
`outf!` at all fifty formatting sites, a reused history buffer, streamed `ls`/`find`, an
allocation-free `CapEngine::allows`, and in-place wildcard matching in `action_covers` — that last one
invisible until the storm ran ON THE TARGET, where the real capability engine runs; ADR-089); before
that: (THE FILESYSTEM UNDER A MERCILESS STORM — the third hot path measured,
and the worst: 16 498 bytes per write, enough to kill a twelve-megabyte never-freeing heap in about
seven hundred writes. A fresh `Vec` of whole 4 KiB blocks per transaction and an owning `String` per
directory slot scanned; closed by a resident staging buffer that starts empty and in-place slot reads,
measured after at 0 bytes per write with boot heap use down 7.55 -> 6.81 MB. `fsstorm` holds the
namespace to five claims on every CPU including a fault at every sampled commit position landing
wholly old or wholly new; ADR-088); before that: (THE SCHEDULER UNDER A MERCILESS STORM — `kernel-core/src/schedstorm.rs`
floods the priority scheduler as a boot suite on all three CPUs, measured on the platform's own heap:
strict priority on every one of 8192 dispatches, FIFO service inside a band, an advised drain that is
a PERMUTATION of the model-free one, four thousand admit-dispatch-finish cycles moving the heap
watermark by ZERO bytes, and the same storm twice in the same order. It FOUND ~66 bytes per dispatch
— a band's decisive-Low census was deleted the moment it emptied and reallocated on the next Low
admission — and the census is now kept, so a dispatch costs nothing; ADR-087); before that:
(THE DESKTOP UNDER A MERCILESS STORM — `kernel-core/src/wmstorm.rs` is a
boot suite on all three CPUs measured on the platform's own heap: a thousand open/close cycles close
exactly, a window that stops draining backs up to exactly its cap with every loss named and counted,
a drain restores exactly that capacity, four thousand pointer events in the steady state move the
heap watermark by ZERO bytes (printed pass or fail), a settled desktop repaints once and then writes
nothing, and the same storm twice lands bit-identically. The storm FOUND two per-event allocations on
a heap that never frees — the manager's `z_order()` per event and the pump's `drain_input()` per tick
— and both are now allocation-free; ADR-086); before that: (ONE DESKTOP, THREE CPUs — `kernel-core/src/desktop.rs` makes the live
desktop a value generic over the same `VirtioHal`+`Transport` seams the drivers cross, so aarch64,
RISC-V and x86-64 install and pump the SAME compositor, input session, window manager, terminal and
monitor: each kernel keeps only its own static, its own way of shutting the pump out (IF / `DAIF.I` /
`sstatus.SIE`), its own timer (x86 PIT 250 Hz / generic timer PPI / SBI `set_timer`) and its own frame
ledger, handed to `pump(free, total)`; the console's second surface reaches all three; all three
gates assert `[desktop] LIVE ... 2 managed windows`; ADR-085); before that: (WINDOWS ARE A MANAGED SET, NOT ONE PRIVILEGED SURFACE — `kernel-core/src/wm.rs`
gives the desktop a window manager that owns every window's owner token (unknown, duplicate and
over-ceiling opens refused BY NAME and counted), chrome whose geometry is the painter's (the close box
`textgrid` paints and `wm::hit_at` hit-tests from the same constants), a press that is a routing
DECISION reported (`Closed`/`Dragging`/`Focused`/`Empty` over the compositor's own z-order and
visible-rect math — what is clipped away cannot be clicked — touching no pixel), and CLOSE as a
LIFECYCLE: surface, input queue and owner token die together, focus falls to the topmost survivor or is
CLEARED so the next keystroke is refused `NoFocus`, and a re-opened id is a NEW window. ONE authority
decides a click (`vinput::route_pointer_motion` moves the cursor and hands the press back undecided).
The x86-64 live desktop runs TWO managed windows — the console's terminal and a system MONITOR that
repaints when a FACT CHANGES rather than on a timer, so an idle machine still composes nothing — with
12 boot invariants on all three targets (`wm=12`), `textgrid` 6 -> 7, six cross-CPU conformance
behaviours (178 -> 185), 11 host proofs, the live gate 22 -> 30, and the x86-64 heap 8 -> 12 MiB;
ADR-084); before that: (THE TERMINAL WINDOW IS THE CONSOLE'S SECOND SURFACE — the live
desktop's window shows the console and types at it: `kernel-core/src/textgrid.rs` is a pixel-exact
grid of the console's own alphabet (printable bytes in cells, exact scroll, wrap as newline, backspace
erases one, the editor's `ESC [` sequences consumed unpainted, unknown bytes refused and counted)
rendered by a pure function into the 1-bpp buffer `fill_packed` consumes, allocated once; the x86-64
desktop's window is that grid under a title band, every byte the console emits lands in it
(`desktop::term_write`), every keystroke the input session routed to the focused window is drained by
its OWNER into the console's `getc` (`desktop::term_getc`) — one shell, two surfaces — and a LEFT press
on the title band drags the window by the pointer's delta and raises it (`route_pointer_batch`,
`Compositor::placement`); two contexts (IRQ0 pump, main thread under `without_interrupts`) serialized
by the interrupt flag, no lock; `input` prints the window's placement and the terminal's last line —
6 boot invariants on all three targets (`textgrid=6`, fails 700+i, VirtualBox requires it), three
cross-CPU conformance behaviors (175 -> 178), 7 host proofs, the live gate grows 17 -> 22 (a virtio
keystroke ECHOED by the console, `help` typed on the virtio keyboard answered, the window's last line
carries the prompt, a drag by the title band moves the window by exactly the mapped pointer delta), unsafe audit +1,
ADR-083); before that, the same evening: (RECLAIM UNDER PRESSURE — the allocator triggers, the policy chooses,
the forest advises: `kernel-core/src/reclaim.rs` wires the eviction-event forest (REQ-ML-005,
`memrisk`, verified by the SAME loader and contract as the risk forest) into a reclaim round that
only a `MemoryMeter` under the watermark opens (`NotUnderPressure` refused by name otherwise), whose
NEED is the shortfall to twice the watermark, whose candidates are ranked in a TOTAL order — protected
never chosen and counted even when it leaves a named SHORTFALL, then the forest's tier
(eviction-likely first, completion-likely last, abstain/out-of-box/no-model in between so a machine
without the blob ranks bit-identically to one whose forest abstains), then largest footprint, lowest
priority, oldest, id — and whose evictions go through one `ReclaimOps` seam the policy asks once per
chosen task and whose returned frame count it COUNTS rather than trusting the candidate; and on every
target a REAL storm takes frames from the machine's own allocator until the meter is under pressure,
the reclaimer takes them back through the real ownership table, and the free count is restored
EXACTLY — 9 boot invariants on all three targets (`reclaim=9`, boot fails 700+i / 699 on a storm
that did not come back), five cross-CPU conformance behaviors (170 -> 175), 7 host proofs, unsafe
audit UNCHANGED, ADR-082); before that, the same afternoon: (MEMORY IS A BOUNDARY THE ADVISOR CANNOT CROSS — the
allocator decides admissibility, the forest advises order: `kernel-core/src/mlsched.rs` gains
`MemoryMeter` (the frame allocator's own reading, refused `MeterInvalid` by name when it cannot be
true), a pressure ledger (last reading, exact low-water mark, crossings of the 10 % watermark counted
once per entry) and the BOUNDED admission door — `Unmetered` while no allocator has reported (fail
closed), `MemoryExhausted { requested, free }` when a task asks for more than is free, both refused
BEFORE the model is consulted with the scheduler and the feature history untouched, exactly-free
admissible; the resident seam IS that door, every target reads its allocator before each real
admission, commissioning is sized by the machine's own free frames and refused nothing (boot fails
187 otherwise), `mlstat` prints the ledger — 5 more boot invariants on all three targets
(`mlsched=17`), five cross-CPU conformance behaviors (165 -> 170), 6 host proofs, unsafe audit
UNCHANGED, ADR-081; the same day v0.1.0 was RELEASED as the first stable version with a boot-verified
VMware package on its GitHub release, and three CI jobs red since ADR-074 for runner-only reasons —
QEMU 8.2's stage-1-only SMMUv3, a newer clippy's `chunks_exact` lint, GNU grep reading `\r` as `r` —
were fixed, giving the first fully green pipeline on this lineage); before that, the same morning:
(REAL DEVICES THROUGH THE INPUT SESSION — the input HARDWARE rung, and the
desktop goes LIVE: `kernel-core/src/vinput.rs` is one virtio-input driver over both buses (virtio-mmio on
aarch64/RISC-V, virtio-pci on x86-64) with the one config WRITE the transports never needed named as the
`ConfigWrite` seam, devices classified by their OWN declared names (a lone or unclassifiable device refused
by name), a Linux-keycode decoder whose WHOLE output space is the console's alphabet (host-swept over every
keycode in every modifier state, modifier state held separately from the PS/2 decoder's), an absolute-axis
pointer decoder committing on SYN with the device's OWN pinned axis range mapped exactly onto the scanout,
and the click as a ROUTING decision — `Compositor::focus_at` focuses the topmost placed surface under the
point, an empty click clears focus, the loser is told, a forged session is refused — with `route_key` /
`route_pointer` shared between the boot suite and the live pump; `kernel-x86_64/src/desktop.rs` installs
the LIVE desktop before the VT-d gate (one compositor, one session, panel + window, the tablet steering the
cursor) and pumps it from the PIT tick at 250 Hz on x86-64, bounded, composing only when pixels changed and issuing
exactly one TRANSFER + one FLUSH per changed frame, its facts published as single machine words the new
`input` console command reads LIVE — 10 boot invariants against the REAL devices on all three targets
(`[vinput] ALL 10 INPUT-HARDWARE INVARIANTS HOLD`, init fails 679, suite fails 680+i; `input_suite` grows
12 -> 13 with click-as-routing), 10 + 2 host proofs, seven cross-CPU conformance behaviors (158 -> 165), a
LIVE gate `scripts/vinput-e2e.sh` driving the pump with QMP-injected real device events, unsafe audit
CHANGED (+14/+1/+12/+1) and counted, ADR-080); before that: 2026-08-29 (THE COMPOSED DESKTOP MEETS INPUT — focus is AUTHORITY and the cursor is
the COMPOSITOR'S OWN: `kernel-core/src/compositor.rs` mints exactly ONE possession-based input
session whose every event post, focus change and cursor move answers to it (`InputSealed` on a
second opener, `NotInputSession` on absent/wrong/forged), focuses at most ONE placed surface
and tells the loser `FocusLost` through its own bounded queue, routes keystrokes to the focused
surface only and empties them only through the surface's OWNER token — the input path decides
WHERE events go, the owner decides WHO reads them, and neither can act as the other — with
seq-monotonic exactly-once delivery, `MAX_INPUT_EVENTS`-bounded queues whose overflow is
refused `Backlogged` AND counted, capacity restored exactly on drain, queues and focus dying
with detach and never resurrected under a re-minted id, and the cursor as a compositor-owned
8x8 transparent crosshair that no token names and no surface can cover: session-moved only,
fully-off refused `CursorOffScanout` with the position named, partially-off clipped EXACTLY,
painted above every surface, hide visible the same frame, its cost REPORTED in the new
`FrameStats::cursor_pixels` — and input is not pixels: a keystroke with no repaint writes
nothing — 12 boot invariants on all three targets (`[input] ALL 12 INPUT-ROUTING INVARIANTS
HOLD`, boot fails 660+i), 8 host proofs, ADR-079); before that: 2026-08-28 (THE COMPOSITION
CONTRACT IS ON THE SCANOUT — the model's sink is now
REAL backing pages and the display device carries each composed frame: `kernel-core/src/fbcon.rs`
gains `ComposeSink`, a `Raster` over the framebuffer console's scatter-gather backing frames
whose put/refusal counters make "the model's bound and the real raster's bounds agree" a
MEASURED zero, and `kernel-core/src/virtiogpu.rs` gains `compose_suite`: the composed frame's
virtio-gpu resource is created, its 150 DMA-gated backing pages attached and scanout 0 bound,
the first compose is read back pixel-exact from real memory and handed to the device as one
TRANSFER plus one FLUSH (exactly two commands), a QUIET frame writes zero pixels AND issues
zero device commands (the idle desktop moves nothing — measured on the driver's command
counter), a wrong token changes no real byte and no device traffic, a move is visible the same
frame with no ghost, the z-order flips on real pixels, an overhanging surface lands only its
intersection and never asks the raster for a pixel it does not have, and the teardown revokes
every page's DMA registration with the DEVICE confirming the end — 8 boot invariants on all
three targets (`[compose] ALL 8 REAL-PIXEL COMPOSITION INVARIANTS HOLD`, boot fails 640+i), 5
host proofs, ADR-078); before that: THE COMPOSITION CONTRACT is modeled, not assumed — pixels are AUTHORITY
and the scanout is a HARD BOUND: `kernel-core/src/compositor.rs` mints surfaces with
possession-based owner tokens that gate every op, clips placements exactly to the scanout
(proved against a guard-band raster), keeps the painter's order as the owner-controlled
z-order, refuses size-dishonest buffer fills with nothing touched, makes placement changes
visible the same frame through screen-space damage (clear-then-repaint through the z-order,
so vacated areas lose the pixels of whoever left), coalesces its bounded damage ledgers,
writes ZERO pixels on an unchanged frame with the cost of every frame REPORTED, and lands
bit-identical under identical op sequences — 14 boot invariants on all three targets, six
behaviors pinned cross-CPU, 11 host proofs, ADR-077); before that: THE POWER/PERFORMANCE CONTRACT is modeled, not assumed — frequency is
AUTHORITY and heat is a HARD CEILING: `kernel-core/src/pm.rs` gives every domain an honest
discrete ladder, keeps the governor range free to any caller, gates the overclock band behind
live per-domain elevation grants that attenuate on delegation and clamp the domain back to
nominal the moment their grant dies, makes the thermal envelope absolute BY CONSTRUCTION,
answers a thermal trip with a machine-wide clamp and a tick-exact cooldown that refuses even
valid grants, never lets the governor overclock or park demanded silicon, accounts idle
residency and wake latency exactly, moves device power along legal arcs only, and audits every
act in a bounded monotonic ledger — 14 boot invariants on all three targets, six behaviors
pinned cross-CPU, 19 host proofs, ADR-076); before that: 2026-08-26 (PER-DEVICE DMA WINDOWS are enforced by the real VT-d unit - each driven function
translates ONLY the frames its own driver registry granted; a revoked PAGE is denied by name with measured
reason 6 while sibling windows keep serving - ADR-075); before that: the IOMMU contract crosses the ARM fence — on x86-64 the kernel
discovers the VT-d unit through ACPI DMAR/DRHD, programs an identity domain over owned frames with
the kernel image punched out of it, adopts that domain via SRTP and turns enforcement ON, then
proves live enforcement from the unit's own fault bank: the granted function walks clean, a
revoked function is denied with an ACTIVE record naming its source-id and reason CONTEXT_ENTRY_P,
a restored grant returns to silence, and enforcement stays latched until halt — ADR-073); before that: the custody anchor crosses the platform boundary — the vault root is DELIVERED over the firmware configuration channel on all three targets (QEMU fw_cfg: ioports under q35+OVMF, MMIO on both virt machines), through one door that names every impostor — absent, firmware-absent, wrong-size, foreign-root, rolled-back — with a THIRD rootless boot in each gate proving absence seals the vault while the machine continues, and the combined-transaction question DECIDED: paired commits write the vault generation into the durable entity-store record so even a consistent older VAULT-pair rollback is caught BY NAME (ADR-072); before that: authority custody is a LIFECYCLE, not a caller-supplied key — the persisted registry gains `capvault`: a versioned data-key keystore sealed with in-tree RFC 8439 ChaCha20-Poly1305 under a root-derived subkey the vault alone retains, one-way rotation whose retirement DESTROYS the retired key, constructed prefix||counter nonces reserved before use because the kernel has no boot entropy, a three-commit rekey pivot crash-proved at EVERY recorded device-op position, and 17 custody invariants on every boot of all three targets — the custody half of ALET-P1-034 over authority, ADR-070; before that: encryption at rest is a LIFECYCLE, not a key file — the hosted semantic store gains versioned data keys under a root-derived keystore with rotation/rekey/retirement, constructed prefix||counter nonces whose ledger is the authenticated log itself, position-bound AEAD frames that refuse reordering/deletion/duplication with the position named, plaintext-SHA-256 identity semantics proved in both directions, and transparent wholesale migration of pre-ADR-069 logs detected by trial-authentication — closing the P1-028/029/030 trio over the store, ADR-069; before that: the supply chain is VERIFIED, LIVE, and RECORDED — chain verification crosses the installation boundary: root→signing-key→component provenance is enforced at install against public keys only, admitted entities record their full evidence, the launch gate re-judges that evidence against CURRENT trust so signer revocation goes live at the next launch, all faults are named per link, and the spawn path — found skipping provenance entirely, ALET-P2-050 — now passes the same gate, ADR-067; before that: the component DECLARES what it speaks — the ABI is explicitly versioned: a custom-section declaration enforced at BOTH gates, install refusing undeclared/malformed/foreign-version modules before their bytes are stored and run re-checking on every path, refusals naming both sides of a version disagreement, in... (line truncated to 2000 chars)
**Milestone delivered:** M1 — Hosted System-Core Reference (Rust); **P2 (start)** — WASM capability-secure component runtime; **P4 (start)** — bootable microkernel on THREE CPU targets, VM-tested: aarch64 (bootstrap) + AMD64/x86-64 (first-class) + **RISC-V/RV64GC (first-class)**; **P5 (start)** — real memory management: physical page-frame allocator + MMU virtual memory (identity map + dynamic map/unmap) + **EL0 user-mode with a capability-gated syscall boundary, hardware address-space isolation, per-process address spaces (separate TTBR0), and preemptive multitasking (full trap-frame context switch + round-robin scheduler + GICv2/generic-timer IRQ preemption)**, VM-tested on the aarch64 dev backend
**Maturity:** `docs/MATURITY.md` grades every subsystem Proved / Implemented / Architecture and states
plainly that **nothing here is production-ready** — read it before quoting any claim below.
**Sources of truth:** `docs/Aletheia_Product_Requirements_Document.md` (PRD-003),
`docs/Aletheia_Software_Architecture_Document.md` (SAD-002), `docs/adr/ADR-001..083`.
**Releases:** every stable version (`vX.Y.Z`, from v0.1.0) ships the x86-64 VMware package as GitHub
release assets, boot-verified from its own VMDKs before publishing — `docs/RELEASING.md`.

## Current wave — the console session that never grows (2026-09-03, ADR-089)

Three storms had measured the desktop, the scheduler and the filesystem. The console is the fourth
hot path and the only one a HUMAN drives: a session is exactly a stream of commands, so a console
that spends memory per command is a machine that dies of being used. Measured before this wave:
**~453 bytes per command**.

Five changes, each aimed at a specific spender:

* **`LineBuf` + `outf!`** — a fixed stack buffer implementing `core::fmt::Write`. All fifty
  `out(&format!(...))` sites in the dispatcher became `outf!(out, ...)`: same formatting, no heap.
  Truncation is NAMED (`truncated()`), never silent, and never splits a character.
* **A reused history buffer** — the editor rotated its bounded history by dropping the oldest
  `String` and allocating a new one per line. It now reuses that buffer.
* **Streamed listings** — `Filesystem::for_each` walks slots in place; `ls` and `find` no longer
  build a `Vec<DirEntry>` of owned names.
* **`CapEngine::allows`** — the yes/no half of `evaluate`, without building
  `Decision::Deny(String)` for a caller that only asks "may I?". The console asks every command.
* **In-place wildcard matching** — `capalg::action_covers` compared `format!("{}.", prefix)`
  against the action, a `String` on EVERY wildcard capability test.

That last one is the wave's lesson: the host suite passed at ZERO while the machine still spent
eight bytes a command, because the host stand-in authorizes without a capability engine. Only the
storm running ON THE TARGET, against the real `Host::privileged()`, found it — and the boot log's
per-command breakdown named which command was spending.

`[shellstorm] ALL 4 CONSOLE-STORM INVARIANTS HOLD` and `[linebuf] ALL 4 LINE-BUFFER INVARIANTS
HOLD` on all three targets (markers `shellstorm=4`, `linebuf=4`; boots fail 820+i and 800+i), five
cross-CPU conformance behaviours. Measured after: **0 bytes** for a reporting command. NAMED:
`Edit::Line` still owns its bytes, data-returning commands (`cat`, `wc`, `hexdump`) still allocate
their data, and `Decision::Deny(String)` is untouched where a refusal is AUDITED — naming a
refusal is worth an allocation, asking a yes/no question is not.

## Previous wave — the filesystem under a merciless storm (2026-09-03, ADR-088)

Two storms had already found per-event allocations the machine could not afford. The filesystem is
the third hot path a real machine hammers — every console `write`, every component that persists
anything, every transaction — and it was by far the worst: **16 498 bytes per write**. A
twelve-megabyte heap that never frees (ADR-063) survives about seven hundred writes. An
interactive session that saved files would have killed the machine, and nothing in the tree would
have said why.

Two causes, both invisible without measuring: every transaction built a fresh
`Vec<(usize, [u8; BLOCK_SIZE])>` — a vector of whole 4 KiB blocks — and dropped it; and every
directory lookup called `decode`, which builds an owning `DirEntry` with a `String`, once per slot
scanned. A lookup that allocates is a write that costs memory.

Closed by two changes and a suite that would have caught it: a RESIDENT staging buffer that starts
EMPTY (reserving the journal's 64-entry ceiling would be 262 KiB per mount, paid by every boot
that mounts a namespace it never writes) and settles at the largest transaction that filesystem
actually commits; and IN-PLACE slot reads (`slot_is`, `slot_used`, `slot_extent`), leaving
`decode` exactly as it was for `list`/`stat` where the caller keeps the answer.

`kernel-core/src/fsstorm.rs` holds the namespace to five claims on all three CPUs, measured on the
platform's own heap: five hundred steady-state writes allocate NOTHING; two thousand create/remove
cycles leak no block and lose no slot; every removed object's blocks read back ZERO
(erase-on-delete at volume); a fault at EVERY sampled position of a commit leaves the object
wholly old or wholly new (the ADR-062 adversary); and the same storm twice leaves the namespace
byte-for-byte identical. It threads ONE 96-block device through every claim and reformats it,
because a suite that allocated a fresh two-megabyte device per claim would be the disease it
exists to catch.

Measured after: **0 bytes per write**, and the boot's total heap use at the desktop storm fell
from 7.55 MB to 6.81 MB — the old cost was being paid by every suite that touched storage.
`[fsstorm] ALL 5 FILESYSTEM-STORM INVARIANTS HOLD` on all three targets (marker `fsstorm=5`, boot
fails 780+i), five cross-CPU conformance behaviours. NAMED: mounting still allocates (a lifecycle
operation, not a hot path), there is no fragmentation or compaction claim, and the fault sweep
walks eight commit positions rather than every write in a large transaction.

## Previous wave — the scheduler under a merciless storm (2026-09-03, ADR-087)

ADR-086 stormed the desktop and found two per-event allocations. The scheduler is the other half
of that question and the more serious one: it runs on EVERY dispatch, it is where the machine
learning actually touches the machine (ADR-056 — the forest advises the ORDER, it never invents a
task), and a bug there is not a stutter but a task nobody ever runs.

`kernel-core/src/schedstorm.rs` floods the priority scheduler with the same deterministic stream,
as a BOOT suite on all three CPUs, measured on the platform's own heap. Five claims: strict
priority holds on EVERY one of 8192 dispatches (no ready task of higher effective priority ever
passed over — checked per dispatch, not sampled); inside a band service is FIFO and counts differ
by at most one turn; a full drain WITH a decisive advisor is a PERMUTATION of the model-free drain
(same tasks, each exactly once, different order — the model decides what runs FIRST, never what
runs); four thousand admit → dispatch → finish cycles move the heap watermark by ZERO bytes; and
the same storm twice dispatches the same tasks in the same order, the whole sequence folded into
one number.

**What the storm found.** Claim 4 failed at about sixty bytes per dispatch.
`PriorityScheduler::ready_dequeue` deleted a band's decisive-`Low` census the moment it emptied,
and the next `Low` admission at that priority allocated a whole fresh `BTreeSet`. On a bump heap
that never frees, that is a machine that dies of its own scheduling. The census is now KEPT when
it empties — an empty census costs one map entry per priority band (bounded by the 256 that can
exist), `pick` already reads an empty band as "no Low member", and a dispatch now costs zero.

Proofs: `[schedstorm] ALL 5 SCHEDULER-STORM INVARIANTS HOLD` on all three targets (marker
`schedstorm=5`, boot fails 760+i) with the heap measurement printed beside it, five cross-CPU
conformance behaviours, and a host proof under a counting allocator that ignores frees. NAMED:
no preemption or context switch is measured here (that is the SMP/user-mode gates' business), and
there is no cross-band starvation claim — strict priority is the policy, aging is not implemented.

## Previous wave — the desktop under a merciless storm (2026-09-03, ADR-086)

Every window invariant so far was proved on a handful of events: one press, one drag, one close.
That proves the RULES; it says nothing about the ten-thousandth event, when a queue nobody drained
is full and a heap that never frees (ADR-063) has had every chance to grow by a few bytes per
event forever. `kernel-core/src/wmstorm.rs` is the storm, and it is a BOOT suite on all three
CPUs measured on the platform's OWN heap — not a host benchmark.

Six claims: a thousand open/close cycles return the compositor to EXACTLY its starting surface,
placement and window counts with zero refusals; a window that stops draining backs up to exactly
`MAX_INPUT_EVENTS` with every further event refused `Backlogged` AND counted, the drop ledger
equal to `flood - cap` to the event; a drain restores exactly that capacity and not one event
more; four thousand pointer events in the STEADY STATE move the heap watermark by ZERO bytes
(both numbers printed on the boot log, pass or fail); a settled desktop repaints once and then
writes nothing at all, damage ledger empty; and the same storm told twice lands bit-identically,
down to the frame's cost.

**What the storm found.** Claim 4 failed on its first run. The window manager asked
`Compositor::z_order()` on every pointer event — a `Vec` per event — and the live desktop's pump
called `drain_input()` every tick — another `Vec`, thrown away immediately. On a heap that never
frees those are leaks with polite names. Both paths are now allocation-free: `placed_len`/
`placed_at` walk the compositor's own placement table in place, and `pop_input` takes one event
under the same owner-token authority `drain_input` enforces. Measured on x86-64 afterwards:
`[wmstorm] heap watermark across the storm: 7550448 -> 7550448 bytes (0 moved)`.

Proofs: `[wmstorm] ALL 6 WINDOW-STORM INVARIANTS HOLD` on all three targets (marker `wmstorm=6`,
boot fails 740+i), five cross-CPU conformance behaviours, and a host proof under a counting
allocator that IGNORES frees — because the kernel heap cannot give bytes back, and a net-bytes
measurement would let a doubling `Vec` through. NAMED: opening a window allocates by design (its
pixels and its queue), so the allocation round does not press close boxes and a user who opens and
closes windows without end still grows the never-freeing heap — ADR-063's posture, stated rather
than hidden by a suite that avoids it.

## Previous wave — one desktop, three CPUs (2026-09-03, ADR-085)

ALET-P2-021's portability rung. Every contract under the desktop was arch-neutral and proved on
all three CPUs; the thing that RAN them was one target's module. aarch64 and RISC-V proved every
invariant and then showed a black screen, so "Aletheia has a GUI" was true of one target and a
claim about the other two.

`kernel-core/src/desktop.rs` is the desktop as a VALUE, generic over the same seams the drivers
already cross (`Desktop<H: VirtioHal, T: Transport + ConfigWrite>`): the compositor, the input
session, the window manager, both windows' grids, the GPU resource and the pump. Each kernel
keeps only what a CPU can answer for:

* **Ownership and the concurrency posture** — x86-64 masks IF, aarch64 masks `DAIF.I`, RISC-V
  clears `sstatus.SIE`. The shared desktop takes no lock and knows no interrupt flag, so no
  platform's rule is imposed on another.
* **The wake-up** — the PIT (IRQ0) on x86-64, the generic timer PPI (INTID 30, armed from
  `CNTFRQ_EL0/100`) on aarch64, the S-mode timer through SBI `set_timer` on RISC-V. All three
  tick at 100 Hz. Both DT targets' fatal-by-default IRQ paths gained exactly ONE new named
  source, gated to interactive builds and rearmed BEFORE the pump runs, so a slow pump cannot
  silently stop the clock; everything else stays fatal.
* **The frame allocator's reading** — `pump(free, total)` is handed the machine's memory ledger
  rather than calling an allocator.

The DT targets also gained the console's SECOND SURFACE (ADR-083): `emit` writes to the UART and
to the terminal window, `getc` reads the UART ring and then the window's queue, and `input`
answers on all three machines. On aarch64 the desktop is installed BEFORE the SMMUv3 gate, so its
backing frames sit inside the stage-2 identity domain enforcement covers.

Proofs: all three VM gates assert `[desktop] LIVE: ... 2 managed windows` beside the suites they
already ran; `console-e2e` (a scripted operator on all three targets) and `vinput-e2e` (real
QMP-injected device events on x86-64) stay green; `kernel-x86_64/src/desktop.rs` shrank 627 ->
~120 lines and its atomics ledger went with it. NAMED non-claims: the DT desktops pump only on
interactive builds (a gate build composes the first frame and stands still — nothing is claimed
about motion nobody is there to see), and the live injected-input gate still runs on x86-64 only.

## Previous wave — windows are a managed set, not one privileged surface (2026-09-03, ADR-084)

ALET-P2-021's window rung. After ADR-083 the desktop had exactly ONE window, and the code that
decided what a click meant lived in `kernel-x86_64/src/desktop.rs`, written for that one surface
id: a second application could not exist, nothing could be closed, and TWO authorities decided a
single click (`route_pointer_batch` focused the surface under the pointer before anyone could
observe that the pointer was over a close box). `kernel-core/src/wm.rs` is the layer that was
missing between "a compositor with surfaces" and "a desktop with windows".

* **The manager owns the tokens.** `WindowManager::open` mints the surface, places it, and KEEPS
  the owner token, so "who may move, raise or close this window" has one answer. `UnknownWindow`,
  `DuplicateWindow` and `TooManyWindows` are refused BY NAME and counted; a window that could not
  be placed is detached rather than left minted as an unreachable id.
* **Chrome is geometry, and the geometry is the PAINTER's.** `textgrid` paints the close box
  (`CLOSE_W`, `has_close_box`) and `wm::hit_at` classifies a window-local point from the SAME
  constants — painted and clickable cannot disagree — and a window too narrow to carry a name
  beside a box carries no box at all, because chrome that is nearly all close box destroys a
  window on every press near its top.
* **A press is a routing DECISION, reported.** `press` walks the compositor's own z-order front
  to back with the compositor's own visible-rect math (what is clipped away cannot be clicked)
  and returns `Closed` / `Dragging` / `Focused` / `Empty`. It touches no pixel.
* **Close is a LIFECYCLE.** The surface, its input queue and its owner token die together; focus
  falls to the topmost survivor the manager owns, or is CLEARED when none is left so the next
  keystroke is refused `NoFocus` rather than routed at a corpse; a re-opened id is a NEW window
  (fresh token, empty queue, dead old token).
* **One authority per click.** `vinput::route_pointer_motion` moves the cursor — the session's
  own plane — and hands the press back UNDECIDED for the manager. `route_pointer_batch` keeps its
  ADR-080 behaviour for the boot suites.

The x86-64 live desktop now runs TWO managed windows: the console's terminal (ADR-083) and a
system MONITOR reporting free frames, device events, keystrokes posted, drops, refusals, windows
open and closed, drags and focus. **The monitor carries no clock, deliberately** — a panel that
repaints once a second is a compose, a TRANSFER and a FLUSH every second forever on a machine
where nothing happened, which would quietly end ADR-080's quiet desktop. It repaints when a FACT
CHANGES (the pump compares every number the panel prints, whole — not a hash), so an idle machine
still costs two used-ring reads and one damage check per tick. The wallpaper panel stays a plain
surface, not a window: no chrome, no focus, no close, and a press on it is a press on empty
desktop.

Proofs: 12 boot invariants on all three targets (`[wm] ALL 12 WINDOW-MANAGER INVARIANTS HOLD`,
marker `wm=12`, boot fails 720+i), `textgrid` 6 -> 7 for the painted close box, six cross-CPU
conformance behaviours (178 -> 185), 11 host proofs in `kernel-core/tests/wm.rs` (partially-off
windows clicked only where visible, a window closed mid-drag, FocusLost across a press, queues
dying with their window, the ceiling under a long open/close story, and the motion route proved
NOT to take the click decision), and the live gate `scripts/vinput-e2e.sh` 22 -> 30 checks: two
managed windows up, a click focusing the second, a keystroke queued behind it while the console
sees nothing, the CLOSE BOX ending that window, focus falling to the surviving terminal, and the
keyboard typing there again. `InputFacts` gained `windows`/`closes`/`drags` and now reports the
FOCUSED surface's backlog rather than the terminal's. The x86-64 heap grew 8 -> 12 MiB (the
ADR-072 posture): this heap never frees, and at 8 MiB the vt-d gate's page tables were the
allocation that found the ceiling. NAMED non-claims: no resize (a window's grid and surface are
allocated once on a heap that never frees), no minimise/maximise/window list, no keyboard focus
cycling, no live desktop on aarch64/RISC-V (they prove the manager in their boot suites), no
user-mode application owning a window, and close is immediate — what a window held is gone.

## Previous wave — the terminal window is the console's second surface (2026-09-02, ADR-083)

ALET-P2-021's text rung. ADR-080 left the live desktop with a window nobody could read:
keystrokes reached its queue, the queue was drained by nobody, and the window showed a border.
This wave makes the window a TERMINAL without inventing a second shell, session or alphabet.
`kernel-core/src/textgrid.rs` is a `cols x rows` grid of the console's OUTPUT bytes: printable
ASCII lands in a cell, `\n` ends the line (scrolling exactly one row on the last row), `\r`
returns to the column, a wrap at the right edge is a newline, backspace erases exactly one cell,
the editor's `ESC [ ... <final>` sequences are consumed unpainted (a teletype for the console's
stream, not a terminal emulator — named), anything else refused and COUNTED. `render_packed` is
a pure function of the cells into the row-major 1-bpp buffer `Compositor::fill_packed` consumes
(one 8x8 `font8x8` glyph per cell) into a caller-owned buffer allocated once — a changed grid is
one `fill_packed` and no allocation on a heap that never frees; above the text a `TITLE_H` band,
solid ink with the name knocked out, is the strip the pointer drags by. The x86-64 desktop
(`kernel-x86_64/src/desktop.rs`) makes the window that grid: every byte the console emits also
lands in it (`term_write` from the console's `emit`), the console's `getc` asks the serial/PS-2
ring and then the window (`term_getc` — the keystrokes the session routed to the focused window,
drained by their OWNER token into a bounded line), so a virtio keyboard types at the same shell a
serial line does and the answer is painted where the keystroke landed. `vinput::route_pointer_batch`
hands the committed batch back after the cursor move and the click-as-focus, so a LEFT press in
the title band starts a drag (offset from the window's origin) and raises the window, motion
moves it by exactly the pointer's delta (`move_surface`; a fully-off placement is refused and the
window stays), a release ends and counts it; `Compositor::placement` reports where it sits. Two
contexts touch the desktop and never overlap — the IRQ0 pump (IF=0) and the main thread through
`with_desktop` inside `without_interrupts` — serialized by the interrupt flag, no lock, because
the main thread holds console locks an IRQ path must never spin on. `input` prints `window: at
(x, y)` and `terminal: N lines, last "..."` from the grid the compositor paints. Proof: 7 host
tests in `kernel-core/tests/textgrid.rs`; `textgrid_suite` — 6 invariants on all three targets
(`textgrid=6`, fails 700+i; VirtualBox requires the marker); three cross-CPU conformance
behaviors (175 -> 178); the live gate `scripts/vinput-e2e.sh` grows 17 -> 22 — a virtio
keystroke is ECHOED by the console (its owner drained it, `queued` back to zero), `help` typed on
the virtio keyboard is answered (`commands:` on the serial log), the window's last non-blank line is the console's own at (300, 60), and a press on the title band at (400, 64), a move to (420, 90), a
release move the window by exactly the mapped pointer delta with focus kept. Unsafe audit +1 (kernel-x86_64
271: `with_desktop`). Named non-claims, in the register: the grid is a teletype (no cursor
addressing, colors, attributes); one window, no resize/close/second application; the live pump
and the terminal are x86-64's; the i8042 wire still reaches the console directly; input polled
from the tick; alpha, IME, device-level GPU isolation open.

## Previous wave — reclaim under pressure (2026-09-02, ADR-082)

REQ-ML-005, wired. ADR-081 refused a task at the door; the machine ALREADY under pressure still had
to decide whose frames go, and the register had carried the raw material for weeks: `memrisk`, the
second forest trained on the eviction event, measured, exported, "NOT CLAIMED AND NOT WIRED".
`kernel-core/src/reclaim.rs` wires it the way ADR-056 wired the first forest — as an ORDERING, never
a verdict with authority. Three parties, three jobs: the ALLOCATOR triggers (only a `MemoryMeter`
under the watermark opens a round, `NotUnderPressure` refused by name otherwise, the NEED being the
shortfall to `HEADROOM_FACTOR` x the watermark); the POLICY chooses (a total order — protected
candidates never chosen and counted even when that leaves a SHORTFALL the round names rather than
hides, then tier, then largest footprint, then lowest priority, then oldest, then id — so two rounds
over the same inputs evict the same tasks in the same sequence); the FOREST advises the tier
(`Elevated` = the trace says this task would have been evicted anyway, cheapest to lose, first;
`Low` = likely to complete, taking its frames destroys work, last; abstain / out-of-box / degenerate
/ NO MODEL = the middle tier, so a machine without the blob or with one the loader refused by name
ranks bit-identically to one whose forest abstains about everyone). The blob is verified by the SAME
`RiskAdvisor::load` — no second loader, no second contract hash. Execution is one seam,
`ReclaimOps::evict(task, owner) -> frames`, asked exactly once per chosen task, whose ANSWER the
policy counts (a stingy seam makes the round keep evicting until the need is met). On every target
a REAL storm: a storm owner takes frames from the machine's own allocator until the meter is under
the watermark (the resident advisor's pressure ledger counts the crossing), the reclaimer is handed
the storm as its one candidate and the real ops seam walks the ownership table, and the free count
is restored EXACTLY — `StormReport::holds` is the verdict, and a storm that took nothing proves
nothing (~25 800 frames on the 128 MiB `virt` machines, ~58 000 on the 256 MiB q35). Proof: 7 host
tests in `kernel-core/tests/reclaim.rs`; `reclaim_suite` with 9 invariants on all three targets
(`reclaim=9`, boot fails 700+i / 699; the three QEMU gates also require the storm's verdict line);
five cross-CPU conformance behaviors (170 -> 175). Unsafe audit UNCHANGED. Named non-claims, in the
register: the reclaimer is not yet RESIDENT (it runs at boot — suite and storm — and is not consulted
by a running machine's allocator on its own pressure; that seam, and which live tasks are candidates
or protected, is the next rung); the forest sees submission-time vectors only (frozen contract); whole
tasks only, no swap, no compression; constants for watermark and headroom; the storm's candidate
carries a zero vector so the live path exercises the policy, the seam and the allocator while the
forest's opinion is exercised by invariant 7 over ADR-056-shaped tasks.

## Previous wave — memory is a boundary the advisor cannot cross (2026-09-02, ADR-081)

REQ-ML-006. The resident advisor (ADR-056) answered "is this task going to die if I admit it?"
with an ordering hint; nothing asked whether the task could be admitted at all — its requested
frames were a FEATURE, never a BOUND. This wave makes memory reach the decision the only honest
way available today: as a hard boundary the allocator states and the forest cannot cross.
`MemoryMeter { total_pages, free_pages }` is one reading of the machine's own frame allocator;
`RiskService::observe_memory` records it or refuses it by name (`MeterInvalid` — zero frames, or
more free than exist — records nothing), keeping the last reading, the exact low-water mark and a
pressure ledger that counts a crossing INTO the band below `LOW_WATERMARK_PERMILLE` (10 %) once
per entry. `RiskService::admit_bounded` — and the resident seam `resident::admit`, which IS that
door, there being no second admission path — refuses `Unmetered` while no allocator has reported
(fail closed, never "unbounded until told") and `MemoryExhausted { requested, free }` when the task
asks for more frames than are free, both BEFORE the model is consulted (the advice census does
not move), without touching the scheduler (no state, nothing dispatched) and without touching the
feature history (a refused task never existed); exactly-free is admissible (`<=`). Every target
reads `frames::free_count`/`total_count` into the service before anything is admitted and prints
the reading the door judges by; the real ring-3 tasks read the allocator immediately before each
admission and a refusal there is printed and fails the suite; `commission` sizes its synthetic
workload against the machine's OWN free frames (a rounding error to every free frame) and reports
refusals — a target whose allocator never reported exits 187 rather than reporting a census of
nothing. `mlstat` prints the ledger or names the unmetered state. Proof: 6 host tests in
`kernel-core/tests/mlsched.rs` (unmetered door admits nothing; invalid meter recorded nowhere;
by-name refusal with scheduler and history untouched and exactly-free admitted; ledger with exact
low-water and once-per-entry crossings; deterministic latest-reading boundary; the resident seam
carries the same door with a 256-task commissioning refused nothing); `mlsched_suite` 12 -> 17 on
all three targets (`mlsched=17`; the three QEMU gates also require the allocator's reading line
and a commissioning refused nothing); five cross-CPU conformance behaviors (165 -> 170). Unsafe
audit UNCHANGED: the rung adds no unsafe site. Named non-claims, in the register: RAM pressure is
not a forest feature (the 20-column contract is frozen and hash-checked; a column means
retraining); the eviction-event forest (REQ-ML-005, `memrisk`) stays UNWIRED — nothing reclaims
on the advisor's opinion; the boundary is per-admission against the latest reading and reserves
nothing (the allocator refuses the actual allocation, ADR-030); the watermark is a constant; the
service is still installed with the suite machine's capacity for feature normalisation.

Same day, before this wave: v0.1.0 was cut on `a52d48b` and RELEASED — `scripts/release-vmware.sh`
built both disks, booted the packaged VMDKs under QEMU+OVMF on the runner and
`.github/workflows/release.yml` published the zip, its digest and SHA256SUMS as the tag's release
assets (REQ-REL-003, `docs/RELEASING.md`); and three CI jobs red since ADR-074 for reasons only the
runner could see were fixed — the ubuntu-24.04 runner's QEMU 8.2 creates the virt machine's SMMUv3
stage-1-only (`-global arm-smmuv3.stage=2` in `scripts/vm-e2e.sh`), a newer stable clippy rejects
`chunks_exact(2)` (`kernel-core/src/udpv4.rs` uses `as_chunks`), and GNU grep reads `\r` in an ERE
as the letter `r` (`scripts/comparative-bench.sh` carries a real CR byte) — the first fully green
`aletheia-ci` on this lineage.

## Previous wave — real devices through the input session (2026-09-02, ADR-080)

ALET-P2-021's input HARDWARE rung. ADR-079 built the input path as an authority question and
named its own limit: no REAL device was wired through it. This wave wires two, on every CPU,
and on x86-64 lets the machine RUN the whole graphics stack at once. `kernel-core/src/vinput.rs`
is one virtio-input driver body (VIRTIO 1.2 §5.8, device id 18) over the existing transport
seam on both buses: the eventq the device fills with `{type, code, value}` records, the statusq
created, armed and never fed, identity/event-bits/axis geometry read from the config space
through the select/subsel pair — the one config WRITE this kernel's transports had never
needed, now the `ConfigWrite` seam (a read-modify-write of the aligned word on virtio-mmio, a
volatile store into the device-config capability on virtio-pci). Devices are classified by
their OWN names, never by slot order; a lone device, a failed bring-up, an unclassifiable
device are refused by name. `KeyDecoder` turns Linux keycodes into `keymap::Keys` under the
ONE rule the PS/2 decoder already obeys — only bytes the editor has a rule for — swept on the
host over the whole keycode space in every reachable modifier state, sharing the grammar
(`csi`/`csi_delete` public now) but never the modifier STATE with the PS/2 decoder.
`PointerDecoder` commits absolute-axis batches on SYN (half-batches refused), maps the
device's OWN pinned range (0..32767) onto the scanout exactly and monotonically, and treats a
LEFT press as a FOCUS decision: `Compositor::focus_at` focuses the topmost PLACED surface
whose VISIBLE area covers the point, clears focus on empty space, tells the loser through its
own queue, queues nothing on the already-focused surface, refuses a forged session, and
ignores button autorepeat. `route_key`/`route_pointer` are the shared functions the boot suite
drives with synthetic records and the live desktop pumps with hardware records.
`kernel-x86_64/src/desktop.rs` installs the LIVE desktop BEFORE the VT-d gate (its GPU and input
grants inside the per-device windows), one compositor over the console's geometry, one
session, a panel and a window under owner tokens, the cursor over the window; the IRQ0 (PIT)
handler pumps it at 100 Hz — at most one queue depth per device per tick, a compose only when
something owes a repaint, a device command only when the model reports pixels written, exactly
one TRANSFER + one FLUSH per changed frame, nothing at all on a quiet tick — with exactly ONE writer and facts published as single machine words the new
`input` console command (`shell::InputFacts`, `Safe` in the hosted operator) reads LIVE; a
target without a desktop says so instead of printing zeros. Proof: 10 host tests in
`kernel-core/tests/vinput.rs` plus the click-to-focus routing table and the quiet-tick proof in
`tests/input.rs` (the pump composes only when `has_pending_damage`, allocation-free — an idle
tick touches no heap on a heap that never frees); 10 boot
invariants against the REAL devices on all three targets (`[vinput] ALL 10 INPUT-HARDWARE
INVARIANTS HOLD` — identity pinned from config space, DMA-gated queues, armed silence
MEASURED over 10 000 polls, keyboard record through the decoder into the focused queue,
pointer record to the exactly mapped position, click routes focus, unknown records counted,
whole-alphabet proof, axis edges and clamps, keystroke composes nothing; init fails 679, suite
fails 680+i; `input_suite` 12 -> 13); seven cross-CPU conformance behaviors (158 -> 165); the
LIVE gate `scripts/vinput-e2e.sh` (its own CI job) drives the pump with QMP-injected events —
typed over the serial wire (COM1 a socket the harness attaches before the guest runs) — the
hardware wire starts silent, the cursor lands where the device's axis range says, click focuses
/ empty click clears with the loser told (one FocusLost in its queue) / clicks post no keystroke,
one virtio keystroke posts exactly one byte
queued behind the focused window while the console sees nothing (QEMU hands injected keys to
the virtio keyboard once it is DRIVER_OK, so the two wires are distinct by construction), quiet
counters hold still. Marker
maps changed deliberately (`input=13`, `vinput=10` on the three QEMU gates; VirtualBox requires
the routing marker and lists the hardware marker SKIP — it emulates no virtio-input). The
unsafe audit CHANGED and is counted: kernel-core +14, kernel +1, kernel-x86_64 +12,
kernel-riscv64 +1, every site with its SAFETY argument. The first live run found the tick
never reached the pump (the ring-3 suite leaves IRQ0 on its preemption entry and the console
masked it): `idt::restore_timer` re-points IRQ0 at the plain tick handler after that suite, and
`conirq::init` keeps IRQ0 unmasked when `desktop::is_live` — a console-only machine quiets it
as before. Both UEFI e2e scripts now put the
rustup shim first on PATH (E0463 under a Homebrew cargo — how this gate first failed locally).
Named non-claims, in the register: the live pump is x86-64's (aarch64/RISC-V prove the path in
the boot suite, install no desktop yet), input is polled from the tick, the PS/2 wire stays the
console's, no relative pointers, no hotplug, statusq unused, right button counted not routed,
no device-level GPU isolation, no alpha, no text/IME.

## Previous wave — the composed desktop meets input (2026-08-29, ADR-079)

ALET-P2-021's input-routing rung. ADR-078 made the composed frame visible; this wave makes the
desktop ANSWER, by decomposing input into the two questions this kernel already knows how to
answer plus one new possession. The input path is ONE principal: `open_input_session` mints
exactly one session token per compositor and every event post, focus change and cursor move
answers to it — a second opening is refused `InputSealed`, absent/wrong/forged tokens are all
`NotInputSession`, refused by name and counted. At most ONE surface is focused, only a placed
one; refocusing tells the loser `FocusLost` through its own bounded queue (dropped and counted
if it stopped draining); refocusing the already-focused surface queues nothing. `post_key`
routes a decoded keystroke — the keymap's own alphabet, never a raw device byte — to the
focused surface's `MAX_INPUT_EVENTS`-bounded queue; `drain_input` empties it, OWNER TOKEN
ONLY: the input path decides WHERE events go, the owner decides WHO reads them, and a wrong
owner token here is the same refusal a forged draw token is. Delivery is seq-monotonic and
exactly-once; a keystroke with nothing focused is refused `NoFocus` and exists nowhere; an
overflow is refused `Backlogged` and counted without evicting the backlog; draining restores
capacity exactly; detaching the focused surface clears focus and the queue dies with the
surface — a re-minted id starts empty and the old token is dead. The cursor is the
compositor's OWN plane — not a surface, no token, no z-order slot: an 8x8 transparent
crosshair that only the session may move or hide, refused `CursorOffScanout` with the position
named when its glyph could never show a pixel, clipped exactly when partially off (the
guard-band proofs hold through every edge), painted LAST above every surface as a mask (window
ink shows through the transparent bits; raising a window changes nothing), visible the SAME
frame through the same damage machinery, free when it does not move, and REPORTED —
`FrameStats` gained `cursor_pixels`. And input is not pixels: a keystroke with no repaint
damages nothing; a quiet frame stays quiet.

Proofs: 8 host tests in kernel-core/tests/input.rs (the boot suite host-run first; the session
table swept fail-closed; the focus decision table over every reachable state × every op target;
the routing/reading split swept over a four-surface alphabet delivery with zero raster puts
across a whole post/drain cycle; the bounded-queue matrix at capacity; the cursor's authority
and exact clipped geometry against a guard-band raster; the punch-through matrix; determinism
over a mixed input sequence) plus 12 boot invariants on all three targets (`[input] ALL 12
INPUT-ROUTING INVARIANTS HOLD`, boot fails 660+i), four pinned cross-CPU in the conformance
contract (154 -> 158). Marker maps changed deliberately (`input=12` on the three QEMU gates;
VirtualBox adds the family to its REQUIRED list — the suite is arch-neutral and proves there
too, unlike the virtio-gpu families it lists SKIP, ADR-061). The unsafe audit is UNCHANGED:
the rung adds no unsafe site. Named non-claims, in the register: no REAL input device is wired
through the session yet (the console's PS/2/serial path still feeds the serial console; the
hardware rung is next), no pointer hardware (the cursor moves through the session API), no
flow control beyond the bounded queue, no text rendering, no IME, no alpha, no device-level
GPU isolation, no interrupt-driven completion.

## Previous wave — the composition contract meets the scanout (2026-08-28, ADR-078)

ALET-P2-021's real-pixel rung. ADR-077 defined who may draw and where; this wave puts the
verdict where a human can see it, without giving the device any authority it did not have.
`ComposeSink` (`kernel-core/src/fbcon.rs`) implements the compositor's `Raster` over the
framebuffer console's scatter-gather backing frames — the same page list a virtio-gpu 2D
resource names as its backing store — and counts every put and every REFUSAL: the model's
structural bound and the raster's bounds must agree EXACTLY, and a non-zero refusal would name
the disagreement. `compose_suite` (`kernel-core/src/virtiogpu.rs`) then drives the real device:
resource created, 150 DMA-gated pages attached, scanout bound; the first compose read back
pixel-exact from real memory and flushed as exactly TWO commands; a quiet frame writing ZERO
pixels and issuing ZERO device commands; a wrong token changing no real byte and no traffic; a
move visible the same frame with no ghost; the z-order flipping on real pixels; a window pushed
160 px past the right edge landing only its intersection with the sink never asked for an
out-of-bounds pixel; and the teardown revoking every page's DMA registration with the DEVICE
itself confirming the end (`ERR_INVALID_RESOURCE_ID`).

Proofs: 5 host tests in kernel-core/tests/compfb.rs (composed frames read back pixel-exact,
moves leave no ghost in real bytes, overhang never asks outside the raster, a wrong token
changes no real byte, and the device legs — move, clip and z-flip — are visible in real host
pages without QEMU) plus 8 boot invariants on all three targets (`[compose] ALL 8 REAL-PIXEL
COMPOSITION INVARIANTS HOLD`, boot fails 640+i), two pinned cross-CPU in the conformance
contract (152 -> 154). Marker maps changed deliberately (`compose=8` on the three QEMU gates;
VirtualBox lists the family SKIP with the rest of the graphics stack — no virtio-gpu,
ADR-061). The unsafe audit grew ten named sites (the live-device ops inside the suite).
Named non-claims, in the register: the device still enforces nothing about who composes — the
enforcement lives in the kernel-side contract layered over the DMA registry; one command pair
per changed frame is not interrupt-driven completion; no alpha beyond the 1-bit model depth, no
cursors, no input routing, no device-level GPU isolation between surfaces.

## Previous wave — the composition contract is modeled, not assumed (2026-08-28, ADR-077)

ALET-P2-021's compositor rung. The GUI question decomposes into the two questions this kernel
already knows how to answer: WHO may put pixels on the scanout (an authority question) and
WHERE those pixels may land (a bounds question). `kernel-core/src/compositor.rs` defines the
contract as a complete software model: surfaces are minted with unforgeable possession-based
OWNER tokens and every op — attach, move, raise, lower, detach, and each pixel write — is
refused `NotOwner` without the right one; placements are clipped to the scanout EXACTLY
(hangs off any edge -> intersection only; could-never-show-a-pixel placements refused at
attach AND move; the write loops only visit pixels that exist in both surface and scanout —
the host proofs run against a GUARD-BAND raster whose out-of-bounds-put counter must stay
zero); the painter's order is the z-order and only the owner may change it; packed buffer
fills are SIZE-HONEST (short can never overread, long can never smuggle, refused fills leave
the surface untouched); placement changes are VISIBLE the same frame — attach/move/detach/
raise/lower damage the screen regions they vacate and cover, and compose clears each damaged
region to background before repainting it through the z-order, so a moved surface leaves no
ghost and a damaged bottom surface cannot paint over the windows above it; damage ledgers
are bounded and coalesce (summarized, never lost); an unchanged frame visits NO region and
writes ZERO pixels, with every frame's cost REPORTED (`FrameStats` — the measured shape of
"maximum performance", ADR-064's posture); and identical op sequences land bit-identical.

Proofs: 11 host tests in kernel-core/tests/compositor.rs (four-edge clip sweep with
per-pixel oracles, the ownership table over every op, the buffer-honesty matrix,
placement-damage visibility, exact damage accounting, bounds/capacity, token non-reuse,
determinism) plus 14 in-kernel invariants booting on all three targets (`[compositor] ALL 14
COMPOSITION-CONTRACT INVARIANTS HOLD`, boot fails 600+i), six pinned cross-CPU in the
conformance contract (146 -> 152). Marker maps changed deliberately (`compositor=14`,
ADR-061). Named non-claims, in the register: no real-pixel compositor leg over the virtio-gpu
flush path yet (QEMU's virtio-gpu can SHOW a frame but enforces nothing about who composes
it — the ADR-071/076 posture), no alpha blending beyond the 1-bit depth the framebuffer
console already runs, no cursors, no input routing, no device-level GPU isolation between
surfaces.

## Previous wave — the power/performance contract is modeled, not assumed (2026-08-28, ADR-076)

ALET-P2-022 leaves the deferred column. The wave answers the OS's overclocking promise the way
this kernel answers every privileged act: frequency is AUTHORITY, heat is a HARD CEILING.
`kernel-core/src/pm.rs` defines the contract as a complete software model: every core belongs to
a frequency DOMAIN with an honest discrete ladder (registration refuses dishonest ladders by
name); the governor range (at or below nominal) is free to any caller; the OVERCLOCK band above
nominal exists only through a LIVE, per-domain elevation grant — attenuated on delegation
(a child ceiling never widens its parent, `Amplification`/`CrossDomain` refused), revoked with
cascade, and clamping the domain back to nominal the moment its grant dies (a governor-range
grant clamps nothing); the thermal ENVELOPE is absolute BY CONSTRUCTION — no ladder point above
it can register and no grant past it can mint, so no reachable state exceeds it, whatever
authority says; a thermal TRIP clamps every domain to its lowest point and latches a tick-exact
cooldown that refuses elevation BY NAME even with a valid grant while the governor range keeps
serving; the demand governor never enters the OC band and never parks demanded silicon
(`DomainBusy`), parking zero-demand domains instead (the idle machine costs nothing, ADR-056);
idle residency and wake latency are accounted exactly, with a clock change CLOSING a parked
span so real time is never lost; device power moves only along legal arcs (D3→D1 refused — wake
through D0 or not at all); and every accepted act and every refusal lands in a bounded audit
ledger under a monotonic sequence, the holder named on grant acts.

Proofs: 19 host tests in kernel-core/tests/pm.rs — the full OC-band decision table over every
point × ceiling × authority state, a 5^3 attenuation-chain sweep, revocation clamps and
idempotence, envelope absoluteness from registration and mint, cooldown tick-exactness across
the whole window, idle accounting under transition interference, the complete device-arc table,
ledger completeness with wraparound, capacity bounds, and bit-identical determinism — plus 14
in-kernel invariants booting on all three targets (`[pm] ALL 14 POWER-PERFORMANCE INVARIANTS
HOLD`, boot fails 560+i), six of them pinned cross-CPU in the conformance contract. The marker
maps changed deliberately (`pm=14`, ADR-061). Named non-claims, in the register: no
MSR/CPPC/ACPI programming (QEMU TCG exposes no frequency control to the guest — a hardware rung
attempted today could only prove code ran, not that anything enforced; the ADR-071 posture),
no battery, no system sleep/wake, no voltage rail enforcement beyond recording mV, no
thermodynamic simulation — callers report temperatures, the contract decides.

## Previous wave — per-device DMA windows (2026-08-26, ADR-075)

ALET-P1-018 advances to its third hardware rung. The registry-driven narrowing lands on VT-d:
every DRIVEN function now gets its OWN second-level tree containing exactly the frames ITS
driver registry vouches for (leaf-set equality audited live against sorted spans), ungranted
functions get NO context entry and the gate reads their absence back from the live context
table, grant sets are pairwise disjoint or the boot refuses, and revocation granularity drops
to ONE PAGE: the block device data-frame leaf is revoked under enforcement and the unit answers
with an ACTIVE record naming source-id AND address with MEASURED reason 6 (PAGING_NOT_PRESENT,
pinned beside the ADR-073 codes 2/4/5) while sibling windows keep serving; restore returns
read-back equality and silence; enforcement stays latched layered over the software registry.
dmar 12 -> 14; host proofs tests/vtd.rs 12 -> 15. En route the wave EXPOSED and FIXED a
repo-wide boot breaker: the ADR-074 seam mapped [bar_base, len) instead of bar_base+offset, so
q35 device-cfg ran unmapped and every target gate died in an infinite mis-labelled ring-3 fault
loop (commit fix(pci), found by bisect plus CR3/translate instrumentation). Named at the
boundary: SMMUv3 per-stream windows, device-side walk probes on ARM (QEMU 11.1 artifact),
interrupt remapping, queued invalidation and pass-through types stay open in the gap register.
## Previous wave - the IOMMU contract crosses the ARM fence (2026-08-26, ADR-074)

ALET-P1-018 advances to its second hardware rung. DELIVERY on aarch64: kernel_core::smmu programs
the ARM SMMUv3 QEMU emulates on virt - discovered through the machine's own device tree, delivered over
the firmware configuration channel (the same door as the custody anchor; direct -kernel ELF boots get
NO DTB pointer at all - measured x0=0), stage-2-only identity domain over OWNED frames minus image, every
present PCI function granted an STE under its DECLARED iommu-map stream id, stream table + command/event
queues published with readback, enforcement enabled through CR0->CR0ACK and latched layered over the software
DMA registry: a 10-invariant boot gate (smmu=10) on top of 15 host proofs against a simulated unit and a
device-side walker built from the emulator's own decoder shapes. The virtio-pci transport moved ONCE into
kernel-core (PciEnv seam) when this wave became its second consumer; the aarch64 kernel became its own PCI
firmware (BAR sizing + assignment) because bare-metal boots run none. NAMED at the boundary: CLI-attached
virtio-pci DMA does not traverse the legacy iommu=smmuv3 unit on QEMU 11.1 (abort-canary measured), so
grant-serves/revocation-events stay open in the gap register beside ADR-073's completion-loss artifact.


## Previous wave — the IOMMU contract is programmed into real silicon (2026-08-25, ADR-073)

ALET-P1-018 advances to the first hardware rung. DELIVERY on x86-64:
`kernel-core/src/vtd.rs` (the wire: register map, root/context encodings, second-level domain
builder, auditor, controller with named refusals) + `kernel-x86_64/src/vtd.rs` (the platform:
ACPI DMAR/DRHD discovery, UEFI-map spans minus the kernel image, per-bus-0-function context
entries, and a 12-invariant live gate). The gate adopts the root (SRTP), turns enforcement ON
(TES observed), kicks the LIVE block functions this boot already drives, and takes its evidence
from the unit's own fault bank: the granted function walks CLEAN; revoking a function's context
and kicking produces an ACTIVE record naming its source-id with reason CONTEXT_ENTRY_P; restoring
the grant returns that function to silence; enforcement stays latched until halt
(`[dmar] ALL 12`, marker dmar=12). Drivers negotiate VIRTIO_F_IOMMU_PLATFORM whenever offered.
Two register-interface facts were forced by the live unit and are documented in ADR-073: the
fault bank is WRITE-ONE-TO-CLEAR, and QEMU serves FSTS at 0x34 where the spec puts 0x30 — so
enforcement EVIDENCE comes from the fault-record BANK (exact everywhere), not from FSTS.PPF.
Boot order changed deliberately: every DMA-dependent suite runs BEFORE the vt-d gate (devices are
brought up before enforcement — how real platforms meet an IOMMU) and the gate is last, because
what it turns on stays on until halt. Named non-claims: SMMUv3 delivery, per-device windows,
interrupt remapping, queued invalidation, pass-through types, and post-enable completion
assertions — QEMU 11.x TCG loses virtio completions across a mid-run enablement ('bogus descriptor
or out of resources'); the full evidence trail is in ADR-073.

## Previous wave — the custody anchor crosses the platform boundary (2026-08-24, ADR-072)

ALET-P1-034 closes completely. DELIVERY: \`kernel-core/src/bootroot.rs\` + per-target fw_cfg
transports hand the vault its 32-byte root over the platform channel; only Delivered(exactly 32)
opens a vault, and RootNotProvided / FirmwareAbsent / MalformedRoot are refused BY NAME. DECISION:
image and entity store stay two commits but are mutually detectable — each paired commit writes
the vault generation inside the durable entity record, and custody-open enforces
witnessed_generation <= keystore_counter, converting ADR-070's pinned undetectable residual into
a named refusal. Proofs: host sweeps in tests/bootroot.rs (lying directories, truncations,
wrong sizes, constructed pair-rollback, fault-at-every-pair-position) plus [vault] ALL 14
CUSTODY-DELIVERY INVARIANTS HOLD on real firmware + real persistent media on all three targets.
Every QEMU gate gained a THIRD rootless boot proving absence seals the vault while the machine
continues; marker maps gained vault=14 deliberately (ADR-061). Heap grew 8 -> 12 MiB on the DT
targets to hold the resident custody state (ADR-063 posture).

## Previous wave — the IOMMU contract is modeled, not assumed (2026-08-23, ADR-071)

ALET-P1-018 advances: `kernel-core/src/iommu.rs` defines and proves the full enforcement semantics
of a hardware IOMMU as a software model (`SoftIommu`), so every proof runs on the host today and
a hardware implementation must satisfy the same contract. Nine invariants boot on all three
targets; seven are pinned cross-CPU. The gate-marker map changed deliberately (`iommu=9`).
Hardware realization (VT-d/SMMUv3 programming) stays scoped in the gap register.


## Current wave — authority custody is a lifecycle, not a caller-supplied key (2026-08-23, ADR-070)


The custody and rotation halves of ALET-P1-034 close, because they were one gap: `capstore` could
authenticate a persisted registry only under a key the CALLER handed in on every call, so custody
was nobody's, rotation was impossible, and every boot re-asked the question a keystore exists to
answer. The constraint that shaped everything: the kernel has NO entropy source at boot, so
randomness could not be the mechanism — the lifecycle had to be safe BY CONSTRUCTION.

* **The root is custody; working keys are derived.** `CapVault::open` takes the 32-byte root once,
## Gates executed in CI

Both pipelines (GitHub Actions and GitLab CI) execute exactly these scripts, each asserted by
scripts/check-ci-parity.sh against this file: scripts/build-all.sh (every crate on its own
toolchain, host crates tested), scripts/check-boundary-docs.sh, scripts/check-ci-parity.sh,
scripts/check-lethe-pin.sh (the upstream Lethe pin, validated offline — docs/LETHE-INTEGRATION.md),
scripts/check-register.sh, scripts/check-traceability.sh, scripts/comparative-bench.sh,
scripts/conformance.sh (the cross-CPU core contract), scripts/console-agent-e2e.sh,
scripts/console-ai-e2e.sh, scripts/console-e2e.sh, scripts/keyboard-e2e.sh, scripts/vinput-e2e.sh (the live
input-hardware rung),
scripts/quality-gate.sh, scripts/release-vmware.sh (the VMware package — both disks built,
packaged and BOOTED from their own VMDKs on every push; on every `vX.Y.Z` tag
.github/workflows/release.yml publishes the same package as GitHub release assets, REQ-REL-003,
docs/RELEASING.md), and the four VM gates — scripts/vm-e2e.sh (aarch64),
scripts/vm-e2e-riscv.sh (RISC-V), scripts/vm-e2e-x86.sh (x86-64 under OVMF) and
scripts/vm-e2e-vbox.sh (VirtualBox, the second-hypervisor rung), and scripts/desktop-e2e-dt.sh
(the LIVE desktop on both device-tree targets — it was invoked only by the aggregate runner until
2026-09-11, which check-ci-parity.sh refuses; it now has its own CI job).


### 2026-09-08 — Security threat-model maintenance

- ALET-P2-029/030/031 resolved by ADR-091: `docs/THREAT-MODEL.md` inventories 13 security boundaries and explicitly separates unauthorized effects from denial of service.
- `scripts/check-threat-model.sh` is CI-enforced and validates the inventory sections, unique boundary IDs, and referenced evidence paths.

### 2026-09-09 — Performance/security/GUI verification wave

- Re-ran the complete `kernel-core` host suite: **all tests passed**, including the compositor, input, scheduler, reclaim, power/performance, IOMMU, VT-d/SMMU models, persistent-store, security-behavior, ML-advisor stress, and GUI/window-manager suites. The long virtio-block fuzz surface also completed successfully (14/14, 110.46 s).
- Re-ran `REQUIRE_X86=1 REQUIRE_DESKTOP=1 bash scripts/e2e-all.sh`: **aarch64 PASS, RISC-V PASS, x86-64 UEFI PASS, live GUI PASS** on both DT targets. x86-64 completed the full live VT-d gate with 14 invariants and the persistent-medium two-reboot proof; the rootless third boot remained fail-closed and continued. VirtualBox is explicitly **SKIP** on this arm64 host because it cannot virtualize the x86-64 target.
- The x86-64 live boot now has direct evidence for the performance posture: PIT at **250 Hz**, live timer IRQs, TSC calibration, kernel-owned identity map active, and **0 live W^X violations** across 6,645 audited leaves. The architectural HWP actuator correctly reports unsupported on this QEMU CPU rather than probing unsafe MSRs.
- Fresh same-host/same-QEMU comparative measurement (`BOOT_SAMPLES=2`, `WORKLOAD_OPS=10`) recorded Aletheia median boot **9,252 ms** vs Linux **5,167 ms** (not a kernel-speed claim because the boot paths differ), idle host CPU **2.2%** vs **1.4%**, and typed echo **279 ms** vs **468 ms** on the final samples. Aletheia's bootable payload was **1,817,600 B** vs Linux kernel+initramfs **13,895,205 B**. The benchmark remains deliberately non-gating for wall-clock superiority under TCG.
- No hardware overclock claim is made: the PM policy and HWP actuator remain bounded by the CPU's advertised architectural envelope. Physical unlocked-ratio/voltage control requires a hardware-qualified platform backend and cannot be truthfully validated by this QEMU host.

### 2026-09-09 — x86 interactive-latency / hard-IRQ isolation wave

- x86-64 PIT cadence increased from **250 Hz to 1 kHz**, reducing the timer-driven interactive service quantum from 4 ms to 1 ms.
- The x86 desktop pump no longer executes inside IRQ0. IRQ0 now performs only the tick accounting plus a release-store wakeup; foreground interactive code consumes the pending flag and runs the compositor/input pump with interrupts disabled around the singleton borrow. This keeps device draining, window routing, and framebuffer work out of the hard-IRQ path.
- The interactive x86 build completed successfully with the deferred pump. `kernel-core` host verification remained **133 unit + 7 bench + all integration suites passed**, including security behavior, compositor, input, W^X/IOMMU models, ML stress, filesystem, and window-manager suites.
- Fresh x86-64 UEFI smoke verification passed all three boots: **boot #1 PASS, persistent boot #2 PASS, rootless boot #3 PASS** with `PLATFORM ROOT ABSENT (RootNotProvided)` and final process exit 33. The same run reached the live VT-d gate with **14/14 invariants**, **39/39 ring-3**, **72/72 VM**, **23/23 SMP**, and **10/10 live input-hardware** invariants.
- Live GUI E2E remained **PASS** on both aarch64 and RISC-V. VirtualBox remains a deliberate **SKIP** on this arm64 host because it cannot execute the x86-64 guest.
- The QEMU x86 host still reports no architectural HWP actuator; therefore this wave makes no unsafe frequency/voltage or physical-overclock claim.

### 2026-09-09 — x86 hard-IRQ micro-path + qualification-timing hardening

- Shortened the live IRQ0 path further: PIC EOI now occurs before the deferred desktop wakeup store, and IRQ0 no longer performs the desktop-enabled atomic load. The production path is now timer accounting + EOI + one release-store wakeup; all compositor/input/framebuffer work remains foreground-only.
- Added an explicit PIT programming seam for qualification-only timing. The live desktop/scheduler cadence remains **1 kHz**; the ring-3 involuntary-preemption proof temporarily uses **100 Hz / 10 ms slices** under QEMU TCG, then restores 1 kHz before the live path continues. This removes host-vCPU scheduling jitter from the register-preservation proof rather than weakening the invariant.
- Rebuilt the x86-64 release UEFI image with the pinned `nightly-2026-08-09` toolchain and re-ran the complete three-boot smoke gate: **PASS**. Boot #1 reached `[e2e] PASS`; persistent boot #2 verified the prior entity; rootless boot #3 reported `RootNotProvided` and remained sealed; all three exited 33.
- Current live x86 evidence includes **14/14 VT-d, 39/39 ring-3, 72/72 VM, 23/23 SMP, 10/10 live input-hardware** invariants. `kernel-core` host verification remains **133 unit + 7 bench + all integration suites passed**.
- Fresh same-host/same-QEMU comparative measurement (`BOOT_SAMPLES=3`, `WORKLOAD_OPS=12`) passed: Aletheia median boot **8,193 ms** vs Linux **4,149 ms**, idle host CPU **5.3%** vs **1.1%**, typed echo **7 ms/op** vs **39 ms/op**. The boot-path asymmetry and TCG variability remain documented; no overall speed winner is claimed.
- QEMU still reports no architectural HWP actuator. Physical unlocked-ratio/voltage overclocking remains hardware-qualified work only; no unsafe or synthetic OC claim was introduced.

### 2026-12-24 — twenty-four parallel waves (ADR-306 to ADR-331)

ADR-311 and ADR-326 are unused.

Programs:

- **Programs run on several harts at once, on RISC-V (ADR-315).** `together` goes in rounds: each hart
  runs one program until its first trap, and the boot hart serves the traps. aarch64 and x86-64 still
  run every program on the boot processor, and so do `run` and `start` everywhere.
- **No program reaches a floating-point or vector register (ADR-325).** On RISC-V and x86-64 a program
  could read what the kernel or the program before it left there. All three CPUs now deny them to user
  mode, and a use ends only that program.
- **No other register carries data from one program to the next (ADR-330).** `TPIDR_EL0` on aarch64 and
  the segment selectors on x86-64 did. Before this, any x86-64 program could also hang the machine by
  setting the direction flag before `int 0x80`. A CPU without UMIP still shows a program where the
  kernel's descriptor tables are, and high-resolution clocks stay readable.
- **A program serves the one TCP port its operator typed (ADR-309)**, and **dials a name (ADR-313)**
  that the console resolves before the program starts.
- **A program exchanges UDP datagrams with the one address its operator typed (ADR-327).** `run query`
  shows it. A datagram from any other address or port is dropped.
- **A run a person is using is not ended by a budget (ADR-328).** On the live console a program that
  has slept or waited has no limit, and Ctrl-C ends it. One that never sleeps is still ended after
  64 slices, and so is any unattended run. While a run holds the console, background jobs and the
  DHCP renewal wait.
- **Output goes into an object (ADR-310), or into the next program (ADR-314)**: `run A > OBJECT`,
  `>>`, and `run A | B`. The console writes the object, so the program gains no authority. Two stages,
  one after the other, 256 bytes.
- **`edit NAME` is a text editor in its own window (ADR-320)**, as an ordinary program, for objects of
  one page.

Storage:

- **The namespace holds 252 names instead of 63 (ADR-329).** The directory grows by blocks when it is
  full. A grown disk is format version 2, which older kernels refuse; kernels before ADR-312 can still
  format one after an ill-timed power cut. A disk that never grew is unchanged.
- **The machine's records have a second copy (ADR-312).** A damaged `.users`, `.owners` or namespace
  header is restored at the next mount. With both copies bad the console stays locked, and only a
  blank device is formatted. Before this, one flipped header bit erased the accounts and opened the
  console to anyone.
- **`fsck-repair` erases a block in the transaction that frees it (ADR-308).**
- **virtio-blk writes runs with several requests in flight (ADR-318)**, and **the persistent disk is
  reset after a lost request (ADR-319)**, at most 3 times a boot. After a lost write or flush the disk
  is read-only until reboot, where the journal replays.
- **A read error no longer hands one operator's object to another (ADR-250).**

Network:

- **TCP keeps segments that arrive out of order (ADR-316), resends without waiting for its timer and
  bounds what is in flight (ADR-317), and reopens a closed window (ADR-324).** These are proved on the
  host only: QEMU's user network neither loses nor reorders.
- **The DHCP lease is renewed (ADR-321)**, and an address whose lease ran out is not used. Not during
  a long command.

Desktop:

- **A USB mouse moves the pointer beside the USB keyboard (ADR-306)**, on aarch64 and x86-64. Two
  buttons, no wheel.
- **A USB stick is found, and `usbdisk [BLOCK]` shows its size or the first 64 bytes of a block
  (ADR-307)**, on aarch64 and x86-64. Nothing writes to it, mounts it or formats it.
- **No USB device fails the boot (ADR-331).** One that answers nonsense, or nothing, is refused by
  name and the search goes on, for 5 s in all. Before, one bad device could stop a machine with no
  USB keyboard. Proved on the host only: no QEMU device fails that way. After boot the console can
  still stall up to 5 s on a bad device, once each time it is plugged in.
- **The terminal keeps what scrolled off (ADR-322).** Shift+PageUp and PageDown and a wheel walk it,
  and a logout erases it.
- **Terminal text is selected with the pointer, copied, and pasted with Shift+Insert (ADR-323)**, at
  most 256 bytes. A paste types printable bytes only, never submits a line, and is refused at a
  password prompt and on a locked console.

### 2026-12-23 — six parallel waves (ADR-300 to ADR-305)

These close several of the limits the section below still names.

- **A background job writes what `start` named (ADR-300)**, under the same checks as `run`, and only
  while the operator who started it is at the console. The last writer wins: there is no lock and no
  version check.
- **A program opens a TCP connection (ADR-301).** `run dial ADDR:PORT TEXT` reaches the one address
  its operator typed and no other. `start` and `together` hand out no destination. No listening, no
  UDP and no names.
- **AHCI writes runs with several commands in flight (ADR-302)**, as it already read them. Completion
  is read from the port's interrupt status, because VirtualBox posts the completion FIS untyped.
- **Ctrl-C from a keyboard and from the desktop's terminal window ends a blocking run (ADR-303).** The
  desktop is pumped during a run. A program that owns a window gets Ctrl-C as its own input.
- **`fsck-drop SLOT` removes one damaged directory entry (ADR-304)**, named by `fsck`. The object is
  lost; its blocks come back through `fsck-repair`. Damaged account, ownership or header blocks are
  still not repaired.
- **A silent peer gives way (ADR-305).** When the listener is full, a peer that sent nothing for 3 s,
  or one of several from the same address, loses its slot to a proved newcomer. Four or more addresses
  that keep sending can still hold it for 30 s.
- **Two boot checks no longer depend on how busy the host is.** They failed correct kernels on a
  starved runner. With 100 busy processes on the workstation, x86-64 then booted 6 times out of 6.

### 2026-12-22 — eight parallel waves (ADR-292 to ADR-299)

- **A program walks the namespace (ADR-292).** `SYS_FS_LIST` returns the next name after the one it
  is given, so the kernel keeps no cursor. The account and ownership records are not listed. `tally`
  uses it.
- **Ctrl-C ends a blocking run (ADR-293).** Every unfinished program of the run ends and is reported
  by name; other typed bytes are kept for the editor. Proved over serial on three CPUs. No gate types
  Ctrl-C on a keyboard, and the desktop's window does not have it.
- **`fsck-repair` rebuilds the block map (ADR-294)**, in one transaction, and only that. It refuses
  and writes nothing on any other damage, so a damaged object still cannot be repaired.
- **A SYN flood does not displace a real peer (ADR-295).** With a full backlog the listener answers
  from a keyed cookie and keeps nothing. There is no per-address limit: four silent peers that
  complete the handshake still hold the backlog for 30 s.
- **NVMe writes runs with several commands in flight (ADR-296).** The journal's flushes do not move.
  Its crash safety rests on host tests over every subset of a stretch; the crash gate uses
  virtio-blk.
- **AHCI reads runs with native command queuing (ADR-297)**, when both the controller and the disk
  offer it: 7 to 10 times faster per run than one command per block under QEMU TCG on a busy machine.
  Writes are still one command at a time.
- **A USB keyboard may sit behind a hub (ADR-298)**: one hub, one tier, up to 15 ports, with
  hot-plug. High-speed hubs and their transaction translators ran in the host simulation only, because
  QEMU's hub is full speed.
- **The live desktop recovers a display that stops answering (ADR-299).** The first silence can
  freeze the desktop for 5 s. A later attempt costs 100 ms on a silent device and up to 500 ms on one
  that answers slowly.

### 2026-12-22 — five parallel waves (ADR-287 to ADR-291)

- **A waiting program sleeps (ADR-287).** `SYS_SLEEP` gives the processor up until a deadline. A
  sleeper takes no turn and spends no preemption budget; a blocking run may sleep 60 s in all. The
  console halts while every job sleeps, but only where a tick already runs (a live desktop, or a USB
  keyboard). `snake` sleeps between steps.
- **A damaged object is refused by name (ADR-288).** Each directory entry carries a checksum over its
  name and bytes, and every read verifies the whole object. `fsck` checks the namespace against the
  block map. The checksum detects accident, not tampering, and nothing is repaired.
- **A listener keeps a backlog (ADR-289).** Four connections at once; a full backlog replaces its
  oldest half-open one and never an established one. `listen PORTxN TEXT` serves N peers.
- **A USB keyboard may come and go (ADR-290)** on x86-64 and aarch64, on the text console and the
  live desktop. Hubs are still not supported.
- **NVMe reads runs with several commands in flight (ADR-291).** Up to 4 commands of 8 blocks behind
  one doorbell: 5.7 to 8.5 times faster per run than one block per command under QEMU TCG on a busy
  machine. Writes and AHCI are still one request at a time.

### 2026-12-22 — a program writes the object it was handed (ADR-286)

- `SYS_FS_WRITE`, refused since the ABI was fixed, now replaces an object whole in one journal
  transaction. A program started with `run` may write only the objects named on its command line,
  under its operator's ownership, at most 64 KiB a write and 64 writes a run.
- `run sort NAME`: a new seeded program orders the lines of an object and writes it back.
- The account record and the ownership record no longer exist for a program that asks to read them.
- Three new user-mode invariants on each processor. `start` and `together` still cannot write.

### 2026-12-22 — an idle core halts (ADR-285)

ADR-283's waiting aarch64 cores slept in `WFE`, which the CI runner's older QEMU appears only to
yield on, so three idle cores kept the small runner busy and NVMe's completions came late: all three
aarch64 boots failed there and none here. They now wait in `WFI` and are woken by an SGI. The boot
gate costs 47 s of host processor time, against 157 s with a wait that only yields.

### 2026-12-22 — the firmware is told which disk to boot (ADR-284)

- The x86-64 boots that died at the watchdog with no kernel byte were OVMF's: its PXE client waited
  without a bound on the entropy device, before opening the kernel's image. Found from a memory dump
  of a hung machine.
- Every x86-64 gate gives its boot disk `bootindex=0`: 300 of 300 boots came up, against 50 of 60
  without; the kernel's first line comes about a second sooner.

### 2026-12-22 — every processor works on the model (ADR-283)

- The processors the SMP suite starts are no longer parked: they form a crew that takes rows of the
  engine's matrix products and heads of its attention, and sleep between prompts. Same tokens and
  clamps as one processor, nothing allocated while generating.
- The 15M model's answer under QEMU, 1 -> 4 processors, same kernel: aarch64 6494 -> 1895 ms, RISC-V
  5835 -> 1740 ms (both on blocks), x86-64 3795 -> 1415 ms (decoded). Emulator figures.
- `infer-e2e.sh` requires all four processors at work; aarch64 runs its SMP suite before its devices.
- Family `infer` 17 -> 18 on all three CPUs; conformance 450 -> 451.
- Not delivered: a decoded model stops gaining past about four host threads; the 260K model gains
  little; loading is still one processor's; scalar.

### 2026-12-09 — a quantised model computed on its integers (ADR-282)

- A `Q8_0` or `Q4_0` matrix kept in its blocks is multiplied on each block's integers and its half
  scale, not decoded element by element: the scale applied once per block when its quantum is no
  finer than Q20, each weight rounded as its single would be otherwise. Same weights, same sums,
  same tokens; checked under every one of the 65,536 half scales.
- The 15M model on its blocks: 68 -> 6.5 ms a token on the host (decoded: 1.8 ms).
  Live with the host's digest at 128 MiB: aarch64 2 -> 13 tokens/s, RISC-V 2 -> 17 tokens/s
  under QEMU.
- Family `infer` stays 17 (invariant 17 already runs both encodings on blocks); conformance 450.
- Not delivered: the other block encodings still decode a row per use; still about 3.6x slower
  than decoded on the host; one CPU, scalar.

### 2026-12-09 — a model larger than the heap (ADR-281)

- A model past the heap's 8 MiB bound is held in one contiguous run of frames taken from the page
  pool and given to the heap. If its decoded copy fits it is decoded; if not, the engine keeps
  every matrix in its stored blocks and decodes each row as a product uses it. Same weights digest,
  same tokens, nothing allocated while generating; refused from the header when neither fits.
- The published 19 MB TinyStories 15M (`Q4_0`, about 98 MB decoded) runs on every CPU with the
  host's digest: computed on its blocks at 128 MiB (RISC-V 2 tokens/s under QEMU), decoded at
  256 MiB on x86-64 (36 tokens/s under QEMU).
- Family `infer` 16 -> 17 on all three CPUs; conformance 449 -> 450.
- Not delivered: speed (on blocks is about 9x slower per token on the host), a fragmented pool
  can refuse a model that fits by frame count, no llama.cpp reference for the 15M model.

### 2026-12-09 — every weight encoding llama.cpp reads (ADR-280)

- The inference engine reads every one of the 29 encodings ggml stores weights in: beside
  ADR-279's three, `BF16`, `F8_E4M3`, `Q4_1`, `Q5_0`, `Q5_1`, `Q1_0`, `Q2_0`, the K-quants
  `Q2_K`..`Q6_K`, the i-quants (`IQ1_S` to `IQ4_XS`), `TQ1_0`/`TQ2_0`, `MXFP4` and `NVFP4`. Only
  ggml's integer types, `F64` and the activation-only `Q8_1`/`Q8_K` are still refused by name.
- Each block decodes in integers to exactly the singles ggml decodes it to, rounded once as the
  hardware rounds: checked against ggml itself at a pinned llama.cpp commit (28 encodings, blocks
  ggml quantised and random bytes, `docs/evidence/infer002/`). ggml's lookup tables are generated
  from its header, never retyped (`third_party/ggml-tables.pin`).
- llama.cpp 0.8.0's `Q4_1`, `Q5_0`, `Q5_1`, `IQ4_NL`, `BF16`, `Q2_0` and `MXFP4` files of the
  real model load to exactly the weights llama.cpp dequantises them to.
- Family `infer` 15 -> 16 on all three CPUs (every encoding decodes seeded bytes to one pinned
  digest); conformance 448 -> 449.
- Not delivered: a real K-quant or i-quant model file (the real model's rows are too narrow for
  them), computing on blocks (memory unchanged), a speed change.

### 2026-12-09 — a model in halves and blocks (ADR-279)

- The inference engine reads GGUF tensors stored as halves (`F16`) and in llama.cpp's `Q8_0` and
  `Q4_0` blocks, beside singles, and decodes them at load into the Q20 it computes with, under the
  same per-row accumulator proof. The K-quants and every other type are still refused by name; a
  block tensor that is not a whole number of blocks is refused as `TensorBlocks` (29 refusals).
- llama.cpp 0.8.0's own `Q8_0` and `Q4_0` files of TinyStories 260K (pinned beside the singles
  file) load to exactly the weights llama.cpp dequantises them to. On those weights the engine
  agrees with llama.cpp as before: `Q8_0` 3200 of 3200 most-likely tokens and 16 of 16
  continuations identical, `Q4_0` 3198 of 3200 and 14 of 16 (misses only at near ties). Run on
  the quantised files, llama.cpp quantises its activations too and agrees on 3163 of 3200.
- The bound counts the file and the decoded room (8 MiB), refuses from the header, and reserves
  both at once. A quantised model costs the heap MORE than its singles file: no memory claim.
- Family `infer` 14 -> 15 on all three CPUs; conformance 447 -> 448. `scripts/infer-e2e.sh` boots
  every CPU with the `Q4_0` model too and holds its answer to the host's digest.
- Not delivered: computing on blocks (so no model larger than before fits), the K-quants, a
  speed change.

### 2026-12-09 — the released package is also an inference engine (ADR-278)

- The VMware package gains a model disk (`aletheia-model.vmdk`: TinyStories 260K with the key that
  asks for port 7777) and a third machine, `aletheia-x86_64-infer.vmx`, that boots the interactive
  disk with the model beside it. A VMware serial port is a file nobody can type into, so the port
  is the only way to ask that machine anything. Its name and the package README say it opens a
  TCP port with no authentication; the two existing machines are unchanged and open nothing.
- The packager boots the packaged pair before publishing: a client on the build host must
  receive the digest the host tests pin, and the model disk's digest must not change. Two builds
  of the package are byte-identical (`scripts/reproducible-release.sh`).
- `scripts/infer-e2e.sh` gains the path the package takes: the model on a SATA disk, served
  through an e1000 the boot had already kept, keyed by RDRAND. `scripts/infer-dial.py` is the one
  client both scripts use.
- Not delivered: a run under VMware itself, keyboard input or screen output in the mode, a model
  of any use beyond showing the engine. No tag was made; this is what the next stable tag ships.

### 2026-12-09 — the inference engine on a port the model asks for (ADR-277)

- The inference mode answers over TCP when the MODEL asks for it, in one metadata key
  (`aletheia.serve.port`, written by `scripts/gguf-serve.py`). A network device alone opens
  nothing and is not brought up. A key that is not a port, a stack whose invariants do not hold
  and a machine with no device are each refused by name, and the serial line still serves.
- A peer sends one line and receives the model's text behind `| ` and one `[infer]` line with the
  same digest the serial line gives. Nothing a peer sends is printed on the serial line. The
  listener's sequence numbers are keyed from the entropy device, which the mode brings up with
  the network device (virtio-net, else the e1000).
- `scripts/infer-e2e.sh` gains four sessions per CPU and two legs that serve from an NVMe disk
  through an e1000 (x86-64, aarch64): all PASS with the host's digest and `0 B allocated`; 507
  tokens to a peer in 704 to 937 ms under QEMU TCG. Five new host tests, one of which measures
  zero bytes allocated across the serving look and every quiet one.
- Not delivered: authentication, encryption, HTTP, more than one peer at a time. A peer that
  connects and says nothing holds the port and the serial line for up to thirty seconds. No run
  under VMware or VirtualBox. No speed claim.

### 2026-12-08 — the peer's FIN is acknowledged; a pump a server can loop on (ADR-276 addendum)

- A bug as old as the TCP stack (ADR-138): in TIME-WAIT the acknowledgement of the peer's FIN was
  marked due and never sent, so every peer of `tcp`, `tls`, `https` and the browser retransmitted
  its FIN to a machine that had stopped answering. It is sent now, and again for a retransmitted
  FIN. No gate had seen it; a host test fails on the old code.
- The server pump no longer cuts a live peer when the wait for a peer runs out: each bound has one
  owner, and a peer that overstays its own is reset, not dropped. The pump is re-enterable and can
  compute its answer from the request. Boot invariant names and counts are unchanged.

### 2026-12-08 — a listening socket (ADR-276)

- The TCP stack can be dialled: `Connection` gains LISTEN and SYN-RECEIVED, `listen()` and
  `accept()`. A listener sends nothing to what is not a bare SYN; a half-open connection holds the
  port for the retransmission budget (about 6 s at the console's timeout) and then frees it; an
  exact reset frees it at once; a second peer sees nothing of the first.
- While it listens, the stack answers ARP questions about its own address, which it never did:
  without that a peer on a real network has nowhere to send its first packet.
- "Answered" means delivered: a peer that asks and then resets or goes silent is reported as gone,
  not as served (a bug in this wave's first draft, caught in review before it was committed).
- `listen PORT TEXT` on the console waits up to 30 s for one peer, prints who called and what it
  sent, answers and closes, over virtio-net or the e1000.
- `tcpconn` 18 -> 25, `tcpnet` 3 -> 6, `netguard` 9 -> 10 on all three CPUs; conformance 436 -> 447.
  `scripts/tcp-e2e.sh` gains an inbound leg (a host client dials through QEMU's port forward):
  PASS on aarch64, RISC-V, x86-64 virtio-net and x86-64 e1000-only.
- Not delivered: a backlog or a second connection, SYN cookies, a socket layer, a TLS server,
  hostile inbound segments delivered live, the inference engine served over the network.

### 2026-12-08 — a model on any disk the machine has (ADR-275)

- The inference mode asks the NVMe namespace and every SATA disk behind AHCI for a model, beside
  the first virtio block device, on x86-64 and aarch64. Those are the disks VMware, VirtualBox and
  real machines offer.
- Only the model is read: a 64 KiB header prefix that doubles until the header fits, then exactly
  the blocks the tensors reach. A disk of any size works; the 8 MiB bound is on the model.
- `scripts/infer-e2e.sh` gains four legs (NVMe and AHCI on x86-64 and aarch64, the model at the
  start of a 16 MiB disk): all PASS with the host's digest and `0 B allocated`. The model loads in
  14 to 58 ms over NVMe and AHCI under QEMU TCG, one block per command.
- Not delivered: a run under VMware or VirtualBox themselves, a model disk in the released
  package, a model inside a partition or file system, RISC-V (neither controller is wired).

### 2026-12-08 — the machine as an inference engine (ADR-274)

- A first volume that starts with the GGUF magic makes the machine an inference engine for that
  model: the kernel proves its invariants, loads the model and serves prompts on the serial line.
  No block suite, file system, console, desktop or network is started. The volume is the selector,
  so no firmware variable is involved. A refused model stops the machine by name; the volume is
  never written. Model output is written behind `| ` with control bytes dropped, so it cannot pass
  as a machine line.
- `scripts/infer-e2e.sh` (new CI job, and in `scripts/e2e-all.sh`) PASS on aarch64, RISC-V and
  x86-64 with TinyStories 260K: each CPU's answer carries the digest the host computes, `0 B
  allocated`, `0 clamps`. 507 tokens took 1013 ms on aarch64, 818 ms on RISC-V and 588 ms on x86-64
  under QEMU TCG (an emulator's numbers on a host whose load was not controlled: a second run
  measured 1334, 1302 and 1607 ms). The model loads in 9 to 10 ms.
- Not delivered: a GPU path (no GPU compute device any gate can exercise), any speed claim against
  llama.cpp, AHCI/NVMe model volumes (so no VMware, VirtualBox or bare-metal run), serving over the
  network, models larger than the 16 MiB heap allows.

### 2026-12-08 — a language model in integers (ADR-273)

- `kernel-core` gains `fixmath` (fixed-point `exp`, sine, cosine, square root), `gguf` (a bounded
  reader for llama.cpp's container, 28 named refusals) and `infer` (a llama-architecture
  transformer with the SentencePiece tokenizer and greedy decoding). No floating point: weights
  are converted in place to Q20 with a per-row proof that no accumulator can overflow.
- Against llama.cpp 0.8.0 on TinyStories 260K (`docs/evidence/infer001/`): 22 of 22 tokenizations
  identical, 3199 of 3200 most-likely tokens agree (the one miss is where llama.cpp's own top two
  logits are 0.001 apart), 15 of 16 200-token continuations byte-identical, 0 activations clamped,
  0 bytes allocated per generation.
- Family `infer=14` on all three CPUs on a fixture the suite builds, with one pinned token digest
  for every CPU; conformance 422 -> 436. A generated hostile-model campaign runs under
  `scripts/property-campaign.sh`.

### 2026-11-19 — v0.9.0 (ADR-264..272)

- Crates 0.9.0: the hardening release (interrupt-driven NVMe/AHCI, wedge-until-reset across six
  drivers, an unguessable network, SMMUv3 per-stream windows with ordered publication, separation
  of persons for approvals, one shared frame allocator, the x86-64 clock fix, candle 0.11 with no
  open advisories). CI green on main before the tag.

### 2026-11-19 — an approval is a second person's decision (ADR-272)

- A pending approval records who asked (the subjects of the capabilities that carried it); only a
  different principal's `Allow` resolves it, grant or deny, across restarts. Inline consent stays
  the one-person path. Closes ADR-263's last residual.

### 2026-11-19 — one frame allocator for every CPU (ADR-271)

- The physical frame allocator the three kernels each carried lives once in
  `kernel_core::framealloc`, proved on the host by `tests/framealloc.rs`; the targets keep only their
  memory maps and boot selftests (-364 lines net).

### 2026-11-19 — SMMUv3 per-stream windows and ordered publication (ADR-270)

- aarch64: the block function's stream gets its own stage-2 window from exactly its driver's
  grants (VMID 2), audited leaf for leaf; a revoked page is denied by name (`F_TRANSLATION` at
  stream 0x48 in that page) and restores to silence. `smmu=13 -> 16`. QEMU completes the denied
  request OK after dropping the writes, so the proof is the unit's record plus a sentinel page.
- The interactive image's kept USB keyboard controller gets its own resident window (VMID 3);
  `usbkbd-e2e.sh` types through it.
- Every SMMU register write that makes the unit read memory is preceded by `dsb sy`
  (`Regs::publish_barrier`); the host's simulated unit flags any unordered doorbell.
- The console resets a wedged NIC or entropy source before the next command;
  `tests/virtio_wedge.rs` proves the virtqueue wedge on a simulated device with mutants.

### 2026-11-19 — the GPU wedges until reset (ADR-269)

- An unanswered virtio-gpu control command wedges the device; `VirtioGpu::reset` re-negotiates,
  re-publishes the control queue on its frame and empties the resource table (revoking backings)
  to match the device. `gpu=13 -> 14` on all three CPUs.
- CI's stable moved to Rust 1.100; its new clippy lints are fixed, and laya's unused
  `candle-transformers` is gone. The VirtualBox job fetches Oracle's key with retries.

### 2026-11-19 — HD Audio wedges until a link reset (ADR-268)

- A verb whose answer never came (or came unsolicited, or from another codec) wedges the
  controller; no verb is written until `Hda::reset` (CRST, CORB and RIRB re-run on the same frame).
  `hda=6 -> 7` on aarch64 and x86-64; the tone `hda-e2e.sh` captures is played after the reset.

### 2026-11-19 — virtio-net and virtio-rng wedge until reset (ADR-267)

- The virtqueue completion waits (GPU control, net transmit, entropy) are bounded in time now
  (`Virtqueue::poll_used_within`, ADR-150 addendum), not in 20 M polls.
- A transmit or entropy request the device never hands back wedges the driver; nothing more is
  offered until `reset` re-negotiates and re-publishes the queues on their frames
  (`Virtqueue::reset`). Invariants: `net=9 -> 10` and `entropy=6 -> 7` on all three CPUs;
  conformance 420 -> 422.

### 2026-11-19 — a command left with the device wedges the driver (ADR-266)

- NVMe and AHCI: a command that timed out (or, for NVMe, was answered by a completion that was not
  its own) leaves the driver wedged; every later command is refused before its doorbell or PxCI
  until `reset` (NVMe CC.EN=0 and the queues recreated with their vector; AHCI PxCMD.ST=0) on the
  same frames. The simulated controllers now drop their queues on disable and can answer late.
- Invariants: `nvme=30 -> 31`, `ahci=31 -> 32` on aarch64 and x86-64; VirtualBox accepts
  `ahci=26|32`. virtio-gpu, virtio-net, HD Audio and xHCI are the next rung.

### 2026-11-19 — x86-64's clock no longer freezes at 184 s (ADR-200 addendum)

- `ticks_to_ns` on x86-64 saturated `ticks * 10^9` in 64 bits: with QEMU's 100 MHz HPET the clock
  stopped at 184.47 s of uptime (`uptime` read the same value twenty seconds apart), and on
  VirtualBox's 1.26-1.80 GHz TSC 10-15 s in. Every clock-bounded wait after that was unbounded: the
  VirtualBox job's hang after e1000 invariant 5 (its never-answered echo-peer ARP crossed the freeze).
  The loaded x86-64 second-boot watchdog is a different flake: its log shows OVMF never handing off. One 128-bit `kernel_core::ticks_to_ns_at` now serves all three CPUs
  (`kernel-core/tests/ticks.rs`); live, `uptime` reads 203.7 s then 223.7 s.

### 2026-11-19 — the network stops being guessable (ADR-265)

- `kernel_core::netguard::NetSecret`: 32 bytes drawn once from the platform's `random`
  (virtio-rng, RDRAND on x86-64), or the boot clock by name. The TCP ISN is RFC 6528's
  `M + F(4-tuple, key)`, the local port RFC 6056 algorithm 3, a DNS question's id and source port a
  keyed counter (RFC 5452). `net` reports where the secret came from instead of the next port.
- `TcpView` carries the IPv4 source; a segment from any host but the peer is refused `NotOurs`. A
  reset ends a connection only at exactly `rcv_nxt` (RFC 5961 section 3.2; elsewhere in the window
  it earns a challenge ACK, outside it is dropped) or, in SYN-SENT, when it acknowledges our SYN.
- `netguard::arp_request` / `arp_reply` serve virtio-net and the e1000: a reply is believed only as
  an answer to this machine's question about the asked address, from a unicast, non-zero sender that
  is the frame's own source. The virtio-net ARP cache forgets a binding after 60 s.
- Invariants: new `netguard=9` on all three CPUs (and required on VirtualBox), `tcpconn=15 -> 18`;
  conformance gains 12 named behaviors. Also: candle 0.11.1 and `ctutils` 0.4.4 clear every open
  RustSec advisory, so the `quality-gate.sh` ignore list is gone (ADR-263 addendum).

### 2026-10-23 — NVMe and AHCI completions wake the CPU (ADR-264)

- `Nvme` and `AhciDisk` join the `CompletionWait` seam (`set_completion_wait`, `completion_counts`),
  refusing a wait on a controller whose interrupt was never enabled. NVMe's I/O completion queue is
  created with `IEN = 1` on MSI-X entry 1 (admin entry 0 stays masked); AHCI enables `PxIE` and
  `GHC.IE` and acknowledges `PxIS` then `IS` after every completion. `virtiopci` gains shared
  `enable_msi` / `enable_msix_entry`; `kernel_core::devirq` holds the counters and `judge_run`.
- x86-64: vectors 0x54 (NVMe) and 0x55 (AHCI) to the BSP's xAPIC; aarch64: two SPIs of the GICv2m
  frame the device tree declares, the GIC opened for the interrupt group only and restored after.
  RISC-V runs neither driver, so its gate is unchanged.
- New invariants: `nvme=23 -> 30`, `ahci=24 -> 31` on aarch64 (`scripts/vm-e2e.sh`) and x86-64
  (`kernel-x86_64/scripts/smoke-test.sh`); VirtualBox (`vm-e2e-vbox.sh`) accepts `ahci=25` (named
  polled fallback) or 31 and requires the `completions:` line. Gates also pin the boot line
  `completions: interrupt-driven (...), N interrupts, M sleeps, 0 bound wakes`.
- Review fixes: NVMe now has the same named polled fallback as AHCI (`nvme::fallback_suite`, 24
  invariants, `[nvme] completions: POLLED, fallback 1 (<reason>)`) where the message path cannot be
  armed (x2APIC-mode LAPIC, no GICv2m frame, no MSI-X), so ADR-228 holds: a shorter suite, never a
  failed boot; the QEMU gates still pin the interrupt-driven line. A stale AHCI `PxIS` fails one
  command and is acknowledged, not wedged. `enable_msix_entry` refuses a table outside its BAR or in
  a 64-bit BAR's upper half. The aarch64 bound wake counts every one-shot that fired, lost wakes
  included.
- Second review wave: a command is credited to the platform wait (`slept`) only when it called it
  (the wait is entered once before the first look), so a driver with a wait set that spins anyway
  fails `judge_run`; the x86-64 NVMe / AHCI wait disarms the one-shot with interrupts off and books a
  bound wake on its own counters only when the one-shot fired and the controller did not interrupt
  (the shared console counter is no longer reported); NVMe's quiet-window invariant (it could not
  fail on edge-triggered MSI-X) became "a run longer than the queue was fully consumed", which fails
  if the CQ head doorbell is skipped (the simulated controller refuses to post into a full queue);
  the GICv2m frame must lie in the peripheral GiB; `find_cap` refuses a pointer below 0x40, a body
  past 0x100 and a looping list by name. Invariant counts unchanged (30 / 31).
- Measured: x86-64 `nvme` 52 interrupts / 50 sleeps (1 interrupt was already counted when the
  window opened, 0 sleeps), `ahci` 19 / 18; aarch64 `nvme` 51 / 50, `ahci`
  19 / 18; 0 bound wakes everywhere. A mutation (the `PxIE` write removed) fails the boot at
  `ahci invariant 26: completions arrived but no interrupt did`.
- Gates run on this host (load 6 to 12): kernel-core `cargo test` (75 suites), quality gate,
  `vm-e2e.sh`, `vm-e2e-riscv.sh`, `vm-e2e-x86.sh`, `console-e2e`, `usbkbd-e2e`, `keyboard-e2e`,
  `vinput-e2e`, `desktop-e2e-dt`, `crash-e2e`, `hda-e2e` PASS (`hda-e2e`'s x86-64 third boot failed
  once under load and passed alone). `vm-e2e-vbox.sh` was not run (arm64 host): CI decides.

### 2026-10-15 — one command runs every end-to-end gate (ADR-262)

- `scripts/e2e-all.sh` leg 6 runs the 16 CI end-to-end gates its boot legs did not (console,
  fuzz, crash, model-driven console, TCP, TLS, HTTPS, DNS, browser, hostile peer, PS/2, USB,
  virtio-input, desktop storm, HD Audio), classified PASS / `PASS (legs SKIPPED)` / SKIP / FAIL;
  `REQUIRE_ALL=1` makes any skip fatal. `check-ci-parity.sh` check [5] fails when CI runs a
  `*-e2e.sh` gate the aggregate does not (negative control: dropping `hda-e2e` fails it).
- `tcp-e2e.sh` gains x86-64 legs (virtio-net-pci, and an e1000 alone): 4/4 PASS; the peer check
  now counts per leg. `hda-e2e.sh` measures the x86-64 tone too (`HDA_AUDIODEV` in
  `smoke-test.sh`): aarch64 and x86-64 both 1499 crossings/s, RMS 3929.
- Local run on a loaded host (Blender at ~7 cores, load 12): first pass aarch64 third boot (exit
  237), `usbkbd-e2e`, `desktop-fuzz-e2e` and `hda-e2e` failed on timing; each re-run alone PASS.
  `tls`/`https`/`browser`/`net-fuzz` SKIP without python `cryptography`; with it, all PASS, 0 skips.
  Result: every leg PASS except VirtualBox (SKIP, arm64 host) and the model arms of
  `console-ai-e2e`/`console-agent-e2e` (no model served).

### 2026-10-15 — v0.8.0 (ADR-252..261)

- Crates 0.8.0: the drivers release (xHCI + USB keyboard as console input, e1000e, HD Audio,
  in-flight block reads, interrupt-driven block completions on all three CPUs, the SMMU fix and
  two-level stream table). CI green on every wave before the tag.
- **Published:** tag `v0.8.0` at `7706194`, latest; release workflow built and booted the VMware
  package; the zip and `aletheia-laya` Linux asset both verified against their `.sha256`.

### 2026-10-15 — block completions wake the CPU on every CPU (ADR-261)

- aarch64 (GIC SPI 48+n) and riscv64 (PLIC source 1+n) route the persistent virtio-mmio device's
  interrupt, acknowledge it at the device, and sleep in `wfi`; a timer one-shot armed only while a
  request waits bounds the sleep. `console-e2e.sh` asserts all three CPUs: aarch64 7/6/0, riscv64
  6/6/0, x86-64 7/4/0 (interrupts/sleeps/bound wakes). aarch64 idle 0.00 %.

### 2026-10-15 — block completions wake the CPU (ADR-260)

- `VirtioBlk::set_completion_wait`: a platform wait in place of the spin (boot suites still spin).
  x86-64 console binds the persistent device's queue to MSI-X vector 0x52 and sleeps in `hlt`; a
  LAPIC one-shot (0x53) keeps the clock bound alive. `lsblk`: interrupts / sleeps / bound wakes.
- `console-e2e.sh` x86 asserts it: 7 interrupts, 4 sleeps, 0 bound wakes. Idle unchanged (0.00 %).

### 2026-10-15 — a two-level SMMU stream table (ADR-259)

- aarch64 builds a two-level stream table (level-1 frame + four 64-STE level-2 frames, all 256
  bus-0 ids) when IDR0.ST_LEVEL allows, else ADR-256's linear frame. The gate adds a ninth PCI
  function (00:08.0) and moves the probe virtio-blk-pci to 00:09.0 (second level-2 frame): `smmu`
  13/13 twice; 3 new host tests (19).

### 2026-10-15 — an HD Audio driver plays a tone (ADR-258)

- `kernel_core::hda`: controller reset, CORB/RIRB, codec walk (AFG, converter, output pin),
  48 kHz/16-bit/stereo, a 750 Hz tone on the first output stream from a two-entry IOC BDL. New
  family `hda` = 6 on aarch64 and x86-64; 7 host tests against a lying simulator.
- New CI gate `scripts/hda-e2e.sh`: QEMU's wav backend captures the tone; 0.243 s, RMS 3931,
  1496 zero crossings/s (750 Hz). aarch64's one-frame stream table is now full (devices 0..7).

### 2026-10-15 — ARM IOMMU enforcement observed from the device (ADR-257)

- `smmu` 10 -> 13 on aarch64: under the latched SMMU a granted virtio-blk-pci completes byte for
  byte with the event queue empty; its revoked STE is `C_BAD_STE` at its own stream id and the read
  fails; restoring the STE (and resetting the device) brings the bytes back with the unit quiet.
- QEMU virtio-pci bypasses the IOMMU unless `iommu_platform=on`; every aarch64 gate now sets it
  (vm-e2e, usbkbd-e2e, browser-e2e, desktop-e2e-dt, desktop-fuzz-e2e: all pass; browser-e2e SKIPs
  on a host without python `cryptography`).

### 2026-10-15 — the SMMU really translates; a USB keyboard types on aarch64 (ADR-256)

- Found by keeping the USB keyboard on aarch64: every STE since ADR-074 was illegal
  (`ste_cfg::S2_ONLY` was 0b010, the spec value is 0b110) and the 256-entry linear stream table sat
  in one unaligned 4 KiB frame, so no PCI device could DMA once enforcement latched (QEMU:
  `C_BAD_STE`, "invalid STE"). Fixed: spec Config values pinned by a host test, a 64-entry
  one-frame table, `set_strtab` refuses a base not aligned to the table size.
- aarch64 keeps the USB keyboard like x86-64; `usbkbd-e2e.sh` gains an aarch64 leg (5/5). Idle
  with a keyboard held 0.70 % (0.00 % without). `smmu=10` unchanged, aarch64 gate green twice.

### 2026-10-15 — a USB keyboard at the console (ADR-255)

- Interactive x86-64 keeps the first USB boot keyboard (`pci::xhci_keep`, `usbkbd`); the console's
  `getc` polls it in the foreground after the serial/PS-2 ring; PIT at 100 Hz only while one is
  held (idle 0.75 % vs 0.00 % without); its rings join the VT-d table.
- New CI gate `scripts/usbkbd-e2e.sh`: keys routed by QMP to the USB keyboard alone type and run
  commands (5/5); with the USB poll removed the same run fails (negative control).

### 2026-10-15 — the e1000 driver drives an 82574L (ADR-254)

- `DEVICE_IDS_82574` (0x10D3): the unchanged e1000 driver over QEMU `e1000e` in legacy-descriptor
  mode, MAC from RA[0]. New family `e1000e` = 6 (ARP, ICMP, DHCP, TCP) on aarch64 and x86-64.

### 2026-10-15 — an xHCI driver and a USB keyboard (ADR-253)

- `kernel_core::xhci`: controller bring-up from its capability registers, DCBAA/command/event
  rings over DMA-gated frames, port reset, Enable Slot, Address Device (Evaluate Context for a
  larger full-speed EP0), descriptors, HID boot keyboard configured; boot reports decode through
  the virtio keyboard decoder. Polled. New family `xhci` = 7 on aarch64 and x86-64 (gates attach
  `qemu-xhci` + `usb-kbd`); 14 host tests against a simulated controller that lies.
- Not yet wired as console input; no hubs, mice or storage.

### 2026-10-14 — several block requests in flight (ADR-252)

- virtio-blk queue 8 -> 32 descriptors, 24 data frames; `read_run` posts up to 4 runs of 6 behind one
  doorbell; `submit_batch` matches completions in any order and refuses unknown, duplicate or short
  ones; a batch reaches the caller only when all of it validated. virtio-blk family 22 -> 23.
- 48 blocks, per block / runs (ADR-248) / 4 in flight (QEMU TCG, two boots): aarch64 984/950,
  214/211, 127/130 us; riscv64 1180/1072, 234/172, 107/108 us; x86-64 983/961, 232/224, 143/138 us.
  Still polled; interrupt-driven completion is the next rung.

### 2026-10-09 — v0.7.3 (ADR-249..251)

- Crates 0.7.3; README and audit updated. Native Laya 1.1x of torch on CPU; operator ownership.
- **Published:** tag `v0.7.3` at `668820e` (CI green; a clippy deprecation in the vendored encoder
  had kept CI red since ADR-249 and was fixed first), latest; assets' `.sha256` checked.

### 2026-10-09 — the native runtime sizes its thread pool (ADR-251)

- Default rayon pool = half the logical CPUs (measured optimum with BLAS threads and efficiency
  cores): native CPU p50 129 -> 112 ms vs torch 102 ms (1.1x); parity 932/932.

### 2026-10-09 — operators own what they create (ADR-250)

- `.owners` (private like `.users`): operators own objects they create and may change only their
  own or unowned objects (`write`, `append`, `rm`, `mv`, `cp`, `touch`); admins unaffected.

### 2026-10-09 — the native Laya runtime closes most of its latency gap (ADR-249)

- ModernBERT encoder vendored (`third_party/candle-modernbert.pin`); fused CPU GeGLU (f32 erf),
  scale+mask+softmax, once-per-pass window mask, fused LayerNorm, LTO. Native CPU p50 261 -> 129 ms
  vs torch 100-115 ms; scheduler checkpoint 225 -> 159 vs 125 ms; parity 932/932 and 700/700.

### 2026-10-08 — v0.7.2 (ADR-247, ADR-248)

- Crates 0.7.2: console roles and run reads, with the peer session's ADR-231 run 5 evidence
  (729b862). CI green on the source commit before the tag.
- **Published:** tag `v0.7.2` at `a467d2c`, latest; VMware package booted by the release workflow;
  `aletheia-laya` Linux asset built there; both `.sha256` checked after download.

### 2026-10-08 — a run of blocks in one request (ADR-248)

- `BlockDevice::read_run` (default: per block); virtio-blk registers 6 data frames and serves runs
  of up to 6 blocks per request, fully validated; guard, cache (misses as one run), journal and
  `Filesystem::read` pass runs through. virtio-blk family 21 -> 22.
- 48 blocks, per-block vs runs (QEMU TCG, two boots each): 3-5x on every CPU (e.g. x86-64 1162/910
  vs 194/210 us). Still polled, one request in flight.

### 2026-10-08 — console roles (ADR-247)

- Account lines carry a role (`admin`, `operator`, `viewer`); `ShellAction::allowed_for(role)` gates
  every console action before the machine's capabilities (`execute_as`); first account is admin;
  only admins manage other accounts or roles; everyone may change their own password; `ls`/`find`
  skip `.users`. Pre-role lines read as admin.

### 2026-10-08 — the lock covers the desktop; a pinned model is that model; v0.7.1 (ADR-246)

- Post-release review of v0.7.0: a locked console still opened objects clicked in the desktop's
  file panel and navigated the browser window, and its first settle served a click latched during
  boot. Now the lock is decided before the desktop is served and a `Locked` service phase drops
  both; the panel never lists or opens `.users`.
- Discovery satisfies an archive-pinned manifest only from its own snapshot (an older cached v2
  was served under the v4 manifest). kernel-core 946, aletheia 284 passed; boot, console, vinput,
  keyboard, desktop gates pass. Crates 0.7.1.
- **Published:** tag `v0.7.1` at `1f38847`, marked latest; v0.7.0's notes say it is superseded.
  Assets re-downloaded and their `.sha256` checked; `model pull aletheia-console-s1` verified.

### 2026-10-08 — console System 1 v4, and release v0.7.0 (ADR-245)

- v4 = v2 warm-started on 465 new corpus rows (weight, passwd, login, logout, whoami) + 250
  replayed groups, CPU, 21 min. Bench 7/10 (v2 6/10 on the current table), new-verb rows answered
  alone 17/18 (v2 14/18), 0 wrong-and-sure; native/Python parity 464/464.
- `model pull` counts only the pinned snapshot (a cached v2 had made a v4 pull a no-op).
- Crates 0.7.0, `ver` prints the crate version; release workflow ships `aletheia-laya` for Linux
  x86-64; `docs/PRODUCTION-READINESS.md`; BENCHMARKS section 000.
- **Published:** tag `v0.7.0` at `88d7355`; the release workflow booted the VMware package and
  built `aletheia-laya` for Linux x86-64; `aletheia-console-s1-v4.tar` uploaded; a fresh
  `aletheiad model pull aletheia-console-s1` from GitHub verified the archive digest and unpacked
  the model whose SHA-256 the manifest pins; every asset's `.sha256` checked after download.

### 2026-10-08 — console accounts (ADR-244)

- `kernel_core::login` + console session: `passwd NAME` (twice, no echo) writes `.users`
  (PBKDF2-HMAC-SHA256, 20 000 rounds, 16-byte salt from virtio-rng/RDRAND); then every session
  starts locked until `login NAME`; constant-time, name-blind refusals; back-off after 3 failures;
  `.users` refused to every command; `logout`, `whoami`.
- Live on all three CPUs across a reboot (console-e2e); kernel-core 945 passed.

### 2026-10-08 — the block cache, measured against the optimum (ADR-243)

- Read traces of the namespace workload simulated under CLOCK (equal to the real cache), LRU,
  S3-FIFO and Belady's optimum. At 16 blocks CLOCK 49 misses vs optimum 29; at 32 CLOCK = optimum
  = 23 (compulsory). Console cache doubled to 32 blocks (128 KiB): 778 -> 23 device reads.
- No learned eviction policy: on a 4x namespace the gap is request randomness (S3-FIFO saves 5
  of 73). Row closed by measurement.

### 2026-10-08 — an anomaly watch over the kernel's own counters (ADR-242)

- `kernel_core::anomaly`: one-second intervals over five counters (faults contained/escalated,
  refused admissions, pressure entries, programs reclaimed), fast + slow bias-corrected baselines,
  flag above max(4x baseline, 2 events); fed by the console loop, reported by `mlstat`.
- anomaly family = 7 on every CPU; live console-e2e: a whole session flags nothing until
  `together trap trap trap`, then exactly one interval (`faults contained +3`) on all three CPUs.

### 2026-10-08 — Laya runs natively: the System-1 backend without Python (ADR-241)

- New host crate `aletheia-laya` (candle ModernBERT + Laya head/scorer, decision wire on
  127.0.0.1, one 6.2 MB binary); `serve_command` prefers `aletheia-<backend>` over the script
  (`SYSTEM1_RUNTIME=python|native`). CI job builds it and runs its 8 checkpoint-free tests.
- `scripts/system1/native_parity.py`: console v2 928/928 answers, scheduler run 2 700/700, same
  threshold side, max |dconf| 0.0001. Load 0.3-3.6 s vs 22 s; RSS 0.88 GB vs 1.13 GB on Metal;
  per-decision latency 1.8x (Metal) / 2.3x (CPU) slower than torch - an open row.

### 2026-10-08 — the OS keeps its thinking systems running (ADR-240)

- `aletheia::ai::supervise`: identity preflight (already served / another model refused), bounded
  restarts (500 ms..8 s back-off, crash loop = 5 exits in 60 s), ready = endpoint answers with the
  manifest's `serve_id`, a POSIX `sh` tether so a server dies with its supervisor (SIGKILL too).
  `model serve [<id>] [--pull]`.
- Live with the shipped console checkpoint: SIGKILLed sidecar back in 500 ms + 22.5 s load;
  SIGKILLed supervisor left port 8091 free. Laya still needs Python + `pip install laya`.

### 2026-10-08 — background programs share turns by weight (ADR-239)

- `jobs::Jobs` is a stride scheduler: weight 1..=16 (default 4), lowest pass runs, newcomers start
  at the present, equal passes ordered by the advisor's admission verdict (Low first). Console
  `weight ID|NAME [N]`; `jobs` shows weights; `aletheiad` classifies `weight` destructive.
- Live on all three CPUs (console-e2e): weight 1 vs 4 measured 3.98x / 4.00x / 3.99x new turns.
  kernel-core 935 passed.

### 2026-10-08 — the running machine reclaims under pressure (ADR-238)

- `reclaim::resident` installs the `memrisk` forest for the machine's uptime on all three CPUs;
  `Jobs::reclaim` ranks running background programs (forest tier, footprint, age) and takes the
  chosen ones out; each CPU's job tick asks after every slice (one comparison when not short).
- Jobs keep the vector they were admitted with (`resident::last_features`); submissions state the
  frames a placed program really holds. `mlstat` prints the reclaim ledger.
- reclaim family 9 -> 11 on every CPU; kernel-core release suite 933 passed. Not proved: a live
  machine driven into pressure by real programs (they cannot reach the watermark today).

### 2026-10-08 — System 1 native in the OS: audit and gap register (ADR-237)

- Audit at `88661be`: in-kernel System 1 is three frozen integer forests (scheduler advice live,
  Lethe governor live, `memrisk` reclaim NOT live), background jobs are blind round-robin, block
  cache and anomaly detection have no System 1, Laya runs only as a hand-started Python sidecar.
- Decisions: role stays model-agnostic, the Laya backend becomes shipped and supervised; every
  kernel model follows ADR-056's advisory shape; external driver code allowed when pinned and
  recorded. Wave order and open rows (GPU 3D, gaming, virtualization, silicon OC, interrupt I/O,
  authentication) named in the ADR. REQ-AI-017 `deferred`.

### 2026-10-08 — RDRAND keys TLS where there is no virtio-rng; v0.6.0 prepared (ADR-236)

- `kernel-x86_64/src/rdrand.rs`: the CPU generator as an `EntropySource` (CPUID-gated, ten bounded retries, refused by name); `fetch_tls` uses it only when the machine has no virtio-rng. `tls-e2e.sh` adds an x86-64 leg with no virtio-rng and `+rdrand`: a full TLS 1.3 conversation with OpenSSL.
- Release preparation: the shipped `.vmx` carries an e1000 on NAT and the packager boots its disks with the same NIC (selftest e1000 suite 5/5, interactive prompt reached); crate versions 0.6.0; BENCHMARKS re-measured (section 00); a console-storm regression on e1000-only machines (`net` allocated a grant list) fixed.

### 2026-10-08 — the console speaks over the NIC the machine has (ADR-235)

- One DHCP exchange for every NIC (`virtionet::take_lease`); the e1000 leases and speaks from its lease. DNS runs over any `Ipv4Link` (`tcpnet::udp_query`, `dns::resolve_over`).
- The boot keeps the proved e1000 on x86-64 and aarch64, and `netstatic` uses virtio-net or else the e1000, so `fetch`, `tls`, `resolve` and `net` work on a machine with only an Intel NIC (the VMware package's case). `dns-e2e.sh` adds an x86-64 e1000-only leg: all eight console questions answered as over virtio-net.
- bcache: a read of a block index past the device is refused before the cache lookup (a slot parked by a failed write could otherwise answer it).

### 2026-10-08 — the machine takes a DHCP lease (ADR-234)

- `dhcp.rs` REQUEST/ACK/NAK and option 6; `VirtioNet` holds a learned `Addressing` and speaks from it everywhere (ARP, ICMP, UDP, TCP, DNS next hop by mask); DISCOVER/REQUEST from 0.0.0.0.
- vm-e2e third boot runs on `net=192.168.76.0/24` and must log `lease 192.168.76.15 via 192.168.76.2` with every invariant holding; all three boot gates pass. `resolve` defaults to the lease's name server. e1000 still uses the constant.

### 2026-10-08 — TCP learns its retransmission timeout (ADR-233)

- `tcpconn::Connection` estimates its RTO per RFC 6298 (SRTT/RTTVAR, Karn's rule, back-off kept until a clean sample), floored at the caller's 200 ms and capped at 300 times it; data and FIN retransmissions now back off like the SYN.
- Host: a 26-tick path against a 10-tick initial timeout settles at RTO 29 with 2 retransmissions over 38 segments (a fixed timeout resends every segment at least three times); both the estimate and Karn's rule are mutation-checked.

### 2026-10-08 — a write-through block cache under the namespace (ADR-232)

- `kernel_core::bcache::BlockCache`: 16 blocks, write-through, read-allocate, CLOCK eviction, nothing kept on a device error; under the capability guard in each CPU's console session.
- Host proof: same answers, same device write sequence and bytes with and without it; namespace workload device reads 778 to 49 (94 % saved). Stale-read property over a failing, tearing device across 40 seeds.

### 2026-10-08 — a System-1 checkpoint learns the scheduler's dispatch decision (ADR-231)

- Scheduler corpus rows now render the ready pool by base priority (oldest first) and each task's held endpoints and place in line; the label self-check is unchanged. `scripts/system1/sched_bench.py` benchmarks any System-1 sidecar on it over `POST /v1/decide`.
- Laya fine-tuned in two runs (30 000 rows in the second): **99.5 % on an untouched seed** (99.9 % at confidence >= 0.9, 3 wrong-and-sure of 3000), 99.2 % on longer episodes, 98.6 % on the trainer's held-out groups, so not overfitted. Donation is the weakest kind (98.7 %).
- Not in the dispatch path and not released; the live scheduler System 1 is still the resident forest (ADR-056, ADR-199).

### 2026-10-08 — a program grows its writable memory at run time (ADR-230)

- `SYS_BRK = 16`: zeroed writable pages mapped above what a program holds, up to 64 pages (256 KiB) above its stack with image and growth counted together; never shrinks; no capability (bounded by the program's own ceiling). Decided by `progout::admit_brk` (host test), served by each CPU's run loop like `SYS_FS_READ`, so reads, writes and frames reach grown pages unchanged.
- `wide grow` proves refusal past the ceiling, eight zeroed distinct pages, a read into them and no shrink: usermode 62/62/70 on aarch64/riscv64/x86-64, all three gates PASS.

### 2026-10-08 — a System-1 corpus for the scheduler, labelled by the scheduler (ADR-229)

- `kernel-core/examples/sched_corpus.rs` drives the real `PriorityScheduler` through seeded hard episodes (few bands, donation chains, wait cycles, advisory reorders, mid-run admissions) and writes choice rows on the System-1 wire; every label is `schedule_next`'s answer, recomputed from the rendered state or the generator panics.
- 20 001 rows at seed 56 (6667 donation, 6667 advice, 6667 fifo); eight further seeds pass. CI `property-campaign` job generates 2000 rows per run, seeded by the run number.
- Open: no checkpoint trained on it yet, no scheduler arm in `console bench`. The live scheduler System 1 is still the resident forest (ADR-199).

### 2026-10-08 — drivers for device classes real machines ship; v0.5.0 (ADR-223..228)

- NVMe (ADR-223), Intel 8254x e1000 (ADR-224) with the TCP stack over it (ADR-227), and AHCI
  (ADR-225): shared drivers in `kernel-core`, found by PCI class or id, polled, DMA-gated, each
  with a simulated-controller test suite. x86-64 and aarch64 gates attach QEMU's `nvme`, `e1000`
  and SATA devices (`nvme=23`, `e1000=6`, `ahci=24`); the VirtualBox gate runs e1000 and AHCI
  against VirtualBox's own controllers (`e1000=5`, `ahci=24`). VirtualBox NVMe needs the Oracle
  Extension Pack and is not gated.
- ADR-226: aarch64 BAR assignment size-probes every BAR and skips I/O-port BARs; the AHCI
  signature is read after FIS receive starts.
- ADR-228: storage is written only when its serial is `ALETHEIA-SCRATCH`; a missing scratch
  disk or network shortens a suite instead of failing the boot (one-disk x86 jobs and the
  VMware package had failed on the ADR-225 push); dropped drivers stop their devices.
- Released **v0.5.0** (VMware package boot-verified, System 1 asset re-attached, SHA-256
  checked). Not run on physical hardware.

### 2026-10-08 — a game, and a clock to pace it (ADR-222)

- `SYS_CLOCK` gives programs the machine's monotonic time; `snake`, seeded on every new machine,
  is a playable colour game paced by it (`start snake`, `w`/`a`/`s`/`d`, `q`). Its frames are
  proved on the live display on aarch64 and riscv64. `usermode` 61/61/69.

### 2026-10-08 — the operator adds programs to the boot (ADR-221)

- `autostart add NAME` keeps a program in the `settings` object; the console starts it in the
  background before its first prompt at every boot. Proved across a reboot on all three CPUs.

### 2026-10-07 — the desktop's look is a setting (ADR-220)

- `persona [aletheia|windows|macos|gnome]` chooses the desktop's layout - its own, or one a
  Windows, macOS or GNOME user knows - and keeps it across boots, proved on aarch64 and riscv64.

### 2026-10-07 — the machine keeps its settings (ADR-219)

- `refresh [HZ]` sets the desktop's redraw/poll rate (30-1000 Hz, was a 1 kHz constant on every
  target); `refresh` and `resolution` are kept in the namespace object `settings` and put back
  when the console starts. Proved across a reboot on aarch64 and riscv64.

### 2026-10-07 — a program draws in colour (ADR-218)

- `SYS_PRESENT` takes RGB332 frames (a flag in the width); the window keeps a colour plane and the
  compose sink paints it. `start draw colour` shows red, green and blue bands; the dumped scanout
  proves them on aarch64 and riscv64.

### 2026-10-07 — a program feels the pointer over its window (ADR-217)

- Pointer moves and left-button changes over a program window's client area reach its owner
  through `SYS_POLL_INPUT`, in window coordinates; moves coalesce in a fixed 16-event ring. A
  click on `draw` parks its bar and is reported in its exit status, proved on the live desktop.

### 2026-10-07 — a program hears what is typed at its window (ADR-216)

- A program's window takes the keyboard when it opens; `SYS_POLL_INPUT` hands its owner the keys
  typed there. `draw` moves its bar on `a`/`d` and quits on `q`, proved on the live desktop.
  `usermode` 59/59/67.

### 2026-10-07 — a program draws into its own window (ADR-215)

- `SYS_PRESENT` shows a program's one-bit frame in a managed desktop window that is its alone and
  closes when it ends. The seeded `draw` animates a framed scene: `start draw` and watch it, `kill
  draw` to end it. `usermode` 58/58/66; the dumped scanout proves the pixels on aarch64 and riscv64.

### 2026-10-07 — a program's writable memory is several pages (ADR-214)

- A program's `.data` + `.bss` may be up to 16 pages, mapped contiguously above its stack, each
  zeroed; reads of the namespace land in any one of them. `wide` (three pages of `.bss`) proves
  every page is there and distinct. `usermode` 57/57/65.

### 2026-10-07 — programs left running in the background (ADR-213)

- `start NAME [TEXT]` leaves a program running and gives the console back; `jobs` lists what is
  running and `kill ID` ends it. The console's idle loop gives each job a slice per pass, the
  desktop keeps drawing while a job spins, and a job that ends is reported in `run`'s words.
  `usermode` 56/56/64.

### 2026-10-07 — programs run together (ADR-212)

- Up to four programs run at once, each in its own address space, taking turns on the CPU through
  one advised priority scheduler; `run` is the same path with one. Console: `together NAME1 NAME2
  [NAME3] [NAME4]`. A spinner admitted first does not stop `hello` and `trap` finishing before it.
  `usermode` 54/54/62. CI's VirtualBox gate now boots a real guest instead of reporting SKIP.

### 2026-09-27 — a program larger than one page (ADR-211)

- A program may be up to 16 pages of code, mapped page by page, with its own layout (code pages,
  stack, data) separate from the boot suites' stubs. The boot suite runs `big`, three pages of code
  summing a 2,048-word table. `usermode` 52/52/60. Second rung of the production roadmap.

### 2026-09-27 — a program has writable memory (ADR-210)

- Programs may declare one writable, never executable segment; the target maps it above the stack
  with `.bss` zeroed, and the syscall window follows the pages a program actually has. The seeded
  `counter` keeps `.data` and `.bss` globals and reads an object into one. `usermode` 51/51/59.
  First rung of `docs/research/PRODUCTION-ROADMAP.md`.

### 2026-09-27 — System 1 v3, measured and not shipped (ADR-209)

- Two retrained System-1 candidates (v3: +450 `tasks`/`run` rows; v3b: the same corpus with 37 %
  paraphraser debris scrubbed) both fail criteria fixed in advance (each has one wrong-and-sure on
  the 10-case bench, dual 8/10 against v2's 9/10). v2 stays shipped. `run NAME [TEXT]` fixes a
  planner refusal of multi-word program arguments; the bench and `console-ai-e2e` gained the two
  new commands.

### 2026-09-27 — the comparisons, re-measured (ADR-208)

- Against Linux 6.12-lts on the same emulator: boot 2210 ms vs 1774 ms (1371 ms of ours is OVMF),
  idle CPU 0.0 % vs 2.0 %, typed echo 3 vs 29 ms/op. IPC round trip by the HPET 27.4-29.9 us on
  x86-64: the 22.1 us ADR-179 published was the miscalibrated TSC's. The run storms now run in
  the gate image only. `docs/BENCHMARKS.md` section 0 and `docs/BOOT-COST.md` are today's.

### 2026-09-27 — a program reads the namespace (ADR-207)

- `SYS_FS_READ` lands: admitted by the trap handler, served by the run loop through the program's
  frames with an allocation-free `read_into`; the seeded `show` prints an object (`run show
  manifesto`, live on all three CPUs). x86-64 programs gained the `memset` family (the prebuilt
  `core` calls it without providing it) and SysV entry alignment. `usermode` 49/49/57.

### 2026-09-27 — a program is handed its arguments (ADR-206)

- `run NAME ARGS` puts up to 256 argument bytes at the top of the program's stack page and enters
  it with their address and length in the C-ABI argument registers; the Rust `hello` greets them
  (`hello from user mode: to the world`, live on all three CPUs). `usermode` 45/45/53.

### 2026-09-27 — a program written in Rust (ADR-205)

- `userland/` builds `hello` from Rust for aarch64, riscv64 and x86-64 into the one read+execute
  page the judge accepts; the ELFs live in `userland/bin/`, `scripts/check-userland.sh` (a new CI
  job) rebuilds them byte-identically, and each target seeds its own as `hello`. Runs at boot and
  live on all three CPUs, printing its line and exiting 55. `usermode` 43/43/51.

### 2026-09-27 — a program writes to the console (ADR-204)

- `SYS_WRITE_CONSOLE` (capability `console.output`, minted per `run`): the range is checked against
  the program's two pages, copied into a 256-byte sink that counts overflow, and shown through the
  byte filter. `run hello` prints `hello from user mode` on all three CPUs; bad ranges refused at
  boot (aarch64 writes the result into the saved x0; its EL0 entry returned none); 1,024 writes
  allocate exactly what 16 do. The run budget now counts timer slices only (a syscall had spent
  one). `usermode` 42/42/50.

### 2026-09-26 — a program that never yields is preempted (ADR-203)

- `run` frames are preemptible on all three CPUs; the timer ends each slice and a program is
  abandoned at 64. A new medium also holds `spin` (branch to itself): `run spin` is abandoned and
  the console answers, live, then `hello` still exits 55. The timer goes back to the desktop's pump
  (aarch64 GIC ownership by GICD_CTLR, x86-64 IRQ0 entry and the quiesced PIT restored).
  `usermode` 38/38/46.

### 2026-09-26 — a program cannot stop the machine by faulting (ADR-202)

- Every exception a user-mode program raises now reaches the supervisor on all three CPUs (before:
  aarch64 and riscv64 exited on anything but a page fault; x86-64 double-faulted on `#DE`). A new
  medium also holds `trap` (undefined first instruction): `run trap` is TERMINATED and `run hello`
  still exits with 55, live under the desktop; sixteen faulting runs at boot hold no record and
  leak nothing. `usermode` 36/36/44. Still open: a program that never yields (ADR-203).

### 2026-09-26 — a program from the namespace runs (ADR-201)

- `run NAME` judges an object as an ELF64 executable for the booting CPU (`kernel_core::elf`, total
  on any bytes, 60,000-image mutation campaign) and runs it as a user-mode task through the advised
  scheduler. A new medium is seeded with `hello` (sum 1..10 in user mode): `run hello` exits with
  status 55 on all three CPUs under the live desktop, frames unchanged. Not yet contained: a program
  that spins or takes a non-page-fault exception.

### 2026-09-26 — the clock keeps time while the machine idles (ADR-200)

- x86-64 used the TSC as its clock; `qemu64` does not advertise invariant TSC and the TSC stopped
  while idle (15 s of RTC, 0.47 s of `uptime`). The HAL now takes the ACPI HPET unless CPUID says
  the TSC is invariant; `uptime` tracks the RTC (15.03 s of 15), asserted on all three CPUs by
  `console-e2e.sh`. `docs/BOOT-COST.md` regenerated.

### 2026-09-26 — the scheduler is advised while the machine runs (ADR-199)

- `tasks` (capability `system.schedule`) admits real user-mode tasks through the resident risk
  advisor, the scheduler's System 1, on all three CPUs under the live desktop; before, only the boot
  suite's two tasks ever reached it. Commissioning's simulated clock no longer outlives it:
  `mlstat` silence after `tasks` reads 0-1 s instead of ~28,660 s. Every run gives its frames back
  on every CPU (the runs had kept page tables: ~338 frames per run on riscv64, 14 on aarch64, 4 on
  x86-64).

### 2026-09-26 — the kernel heap frees (ADR-198)

- `kheap` is the global allocator on all three CPUs (spin lock with interrupts masked). Twelve
  resolution switches in a row succeed with the live heap flat; `kheap=5` at boot everywhere.

### 2026-09-26 — only what changed reaches the display (ADR-197)

- The desktop transfers and flushes only the rects it redrew (a cursor move: 2 KiB instead of the
  8 MB framebuffer at 1080p). A freeing kernel heap (`kheap.rs`) is built and proved on the host; not
  yet wired as the global allocator.

### 2026-09-26 — the resolution changes while the machine runs (ADR-196)

- `resolution WxH` switches the live desktop to any mode the display lists (capability
  `system.display`), validated first, rebuilt through the boot's install path; refused by name when
  the mode is not listed, cannot be backed, or the never-freeing heap would drop under 4 MiB (about
  four switches per boot). aarch64 and riscv64; x86-64 refuses (VT-d window fixed at boot).
  `console=59`.

### 2026-09-26 — windows open where the screen is (ADR-195); v0.4.0 released

- Windows open at the same fraction of the screen they held at 640x240, kept inside the work area
  above the taskbar (historic coordinates untouched at 640x240).
- v0.4.0 published: boot-verified VMware package plus `aletheia-console-s1-v2.tar` (System 1 v2),
  installed from GitHub by `aletheiad model pull aletheia-console-s1` with its digest checked.

### 2026-09-26 — the UI scales with the display (ADR-194)

- Integer UI scale from the display height (1080p/1440p 2x, 2160p 4x): the desktop lays out at a
  logical size and the compositor sink writes each logical pixel as a scaled block; the taskbar
  spans the screen. Screenshots in `docs/evidence/desktop-*-scale2.png`.

### 2026-09-26 — the desktop runs at the display's best mode; System 1 v2 (ADR-192, ADR-193)

- The desktop's size is chosen at boot from the EDID best fit (with memory and driver bounds):
  live at 2560x1440 with the photograph filling the screen and the taskbar on the real bottom edge.
  Backing pages coalesce into DMA runs (3,600 pages = 1 run); the compositor's surface ceiling is
  4 Mpx; gates pin their monitor at 640x240. UI scaling (text and windows at high resolution) is
  not done yet.
- System 1 v2: held-out 90.4% (v1 83.8%); console bench 6/8 alone with 0 wrong-and-sure; dual path
  8/8, better than System 2 alone. Ships on v0.4.0.

### 2026-09-26 — the display says what it can show (ADR-191)

- EDID: the GPU driver accepts `VIRTIO_GPU_F_EDID`, reads the monitor's EDID and parses every
  detailed, standard and established mode with its exact refresh rate (`kernel-core/src/edid.rs`,
  `edid=5` on all three CPUs); `display` lists them with the preferred mode and the best fit.
- The GPU suite no longer pins 1280x800 (any other monitor used to fail boot): the scanout must be
  the display's own preferred mode. Live at 2560x1440: 12 modes, best fit 2560x1440 @ 74.99 Hz.

### 2026-09-26 — the browser follows redirects, under its own policy (ADR-190)

- `go` and the browser window follow `301/302/303/307/308` up to 5 hops: https only, same-host paths
  or a named https URL, every target through the same trust/block check `go` applies; loops,
  downgrades, blocked or untrusted targets and a missing `Location` refused by name. `browser=9` on
  all three CPUs; live in `scripts/https-e2e.sh` on all three.

### 2026-09-26 — the OS starts its own thinking systems (ADR-189)

- `aletheiad model serve [<id>]` starts System 2 (`llama-server`) and/or System 1 (the backend's
  sidecar) from the manifests, bound to 127.0.0.1, refusing absent weights with the `model pull`
  they need. Measured: System-1 sidecar 1.4 GiB resident, System 2 0.65 GiB; fp16 System-1 serving
  tried and rejected (0/8).

### 2026-09-26 — System 1 under storm (ADR-188)

- `aletheiad console system1-storm` + `scripts/system1-storm-e2e.sh`: 1,000 seeded hostile requests,
  four concurrent storms, and wire abuse at the sidecar. PASS: 0 unsafe lines, 0 System-1 errors,
  p50 27.6 ms / p99 56.9 ms sequential, every abuse probe refused with the right status.
- Found and fixed: a one-option choice crashed the backend (now never asked; the sidecar refuses it
  with 400 and turns any other backend exception into a logged 500), and neighbouring storm seeds
  were identical (now splitmix64).

### 2026-09-26 — System 1, trained on the console (ADR-187)

- `aletheiad console system1-schema` / `system1-questions` export the exact questions the console
  asks; `scripts/system1/corpus.py` generates a corpus from the kernel's command table by System-2
  paraphrase (4,751 examples, 47 commands, 0 of the 8 bench requests in it);
  `scripts/system1/laya_finetune.py` trains the backend (top 8 layers + head, 5 epochs, 18 min on
  MPS, temperatures refitted on held-out groups).
- Held-out test 83.8% (command 88%, name 98%); at 0.90, 64% answered at 98.0% accuracy. Console
  bench: 5/8 with 0 wrong-and-sure (base: 1/8, 4 wrong-and-sure); with System 2, 7/8 (same as
  System 2 alone) and faster only where System 2 is slow: 12.1 s vs 16.1 s on the measured server,
  ~5% projected at ADR-174's 583 ms median (conditions in the ADR).
- Ships as release asset `aletheia-console-s1.tar` (807 MiB), manifest
  `models/aletheia-console-s1.toml` (`ready`, System-1 default); `aletheiad model pull <id>` verifies
  the archive digest and unpacks it into the model cache. Release notes list model assets per tag.

### 2026-09-26 — two thinking systems, as registry roles (ADR-186)

- The model registry now has roles: `system2` (the language model, as before) and `system1` (a
  non-autoregressive decision model answering typed questions with calibrated confidence). Per-role
  defaults and selections; `model use` routes by the entry's role; `model list` shows it.
- `ai/decision.rs` (Aletheia's own `/v1/decide` wire, identity-checked like System 2) and
  `ai/dual.rs` (System 1 first, escalating to System 2 below the manifest threshold or on any
  argument it cannot type, the route always reported). `console bench` gains a System-1 arm.
- Current occupant `models/laya.toml` (temporary). Measured base checkpoint: 1/8 console cases,
  4 wrong-and-sure at 0.90, so its manifest says `unfit` and the console stays on System 2 until a
  checkpoint trained on Aletheia's command table measures fit. aletheia suite 271/271.

### 2026-09-26 — the console names its authority and its wire (ADR-185)

- Three report-only commands on every CPU: `caps` (the console's capabilities by subject and
  action, live or revoked; tokens never printed), `net` (MAC, static address, gateway and the
  driver's counters) and `boot` (the recorded suite timing). `console=57` on all three CPUs; heap
  storm still 0 B per reporting command; console e2e and console fuzz PASS on all three.

### 2026-09-26 — the console reaches the clock and the calendar (ADR-184)

- Three new console commands on every CPU: `date` (the RTC, UTC), `power` (the resident Lethe
  governor: every domain's clock, ladder, demand, idle, heat and holds, plus the tick census) and
  `oc KHZ [DOMAIN]` / `oc off` (an operator hold through the power contract's grant-only overclock
  band; capability `system.overclock`; heat ends a hold). `console=54` on all three CPUs; the heap
  storm still requires 0 B over 256 commands with the new verbs in it; console e2e and 1,500-line
  console fuzz PASS on aarch64, riscv64, x86-64.
- Non-claim unchanged: QEMU has no DVFS actuator; `oc` moves the contract's modeled point and
  writes no hardware register.

### 2026-09-26 — pull the plug (ADR-183)

- New gate `scripts/crash-e2e.sh`: on one persistent disk, 12 times per CPU, the running machine is
  SIGKILLed at a random moment inside a stream of rewrites and removals; after every crash the
  namespace must mount and every object must hold one whole, legal version. PASS on aarch64, riscv64
  and x86-64 (6,000-15,000 versions issued per CPU, ~70% of checks found the object present).

### 2026-09-26 — the desktop under random input, and heap forensics (ADR-182)

- New gate `scripts/desktop-fuzz-e2e.sh`: seeded random keyboard/tablet storms through QMP on
  aarch64, riscv64 and x86-64 (chords, edges, aimed chrome clicks, paced drags); no panic, the
  console answers after every batch, and the heap must plateau (last third < 16 KiB).
- New aarch64 `heaptrace` feature + `scripts/heaptrace-symbolize.py`: per-allocation backtraces.
  They attributed ~227 KB per 3,000 events to resize drags (per-motion reallocation), window
  reopen, menu hover, per-navigation page grids and regrowing history; all fixed. Last-third growth
  after the fixes: 7.2 KB / 0 / 3.2 KB over 3,000 events.

### 2026-09-26 — a hostile network peer, live (ADR-181)

- New gate `scripts/net-fuzz-e2e.sh`: a seeded peer answers the guest's `tcp`, `tls`, `https` and
  `resolve` with resets, garbage, 16 MiB record headers, trickles, floods, silence, real TLS
  followed by garbage or malformed HTTP, and hostile DNS replies. PASS on aarch64, riscv64 and
  x86-64: every command refused by name, no panic, heap bounded, clean `halt`.
- It found per-conversation heap leaks (~1.3 KB per `tls`, ~4.8 KB per `https`): HMAC and Ed25519
  built `Vec`s per call. Both now stream through new incremental `Sha256` / `Sha512`; `tls`, `tcp`
  and `resolve` cost 0 B per command in steady state; the apparent `https` residual was later
  attributed with `heaptrace` to the history filling to its 32 entries (bounded, first-use).

### 2026-09-26 — the console under hostile input (ADR-180)

- New gate `scripts/console-fuzz-e2e.sh`: seeded hostile lines (every command with hostile
  arguments, control bytes, escapes, high bytes, 257-2000-byte lines, a full filesystem) typed into
  the booted OS on aarch64, riscv64 and x86-64, each followed by an `echo` sentinel.
- It found six defects, all fixed at the root: a pasted long line hung the console (the ring had no
  room for the CR; now a damaged line is cancelled, `conring` invariant 10); a lone ESC ate the
  Enter; the idle could sleep on input that had already arrived (`conirq::wait_for_input` on every
  target); and three per-command heap leaks (history cloned per line, Tab collecting candidates, the
  file panel re-listing the namespace) that killed every CPU after ~1,100-1,900 commands. The session
  path now allocates 0 bytes per command on real aarch64 (`shellstorm` invariant 5; `mem` prints
  the heap).
- Fuzz PASS: 1,500 lines per CPU on two seeds, and a 5,000-line soak (10,000 commands per CPU with sentinels) on a third.

### 2026-09-26 — IPC across address spaces is timed, against Linux (ADR-179)

- Each target's user-mode suite times 1000 kernel-endpoint round trips between two address spaces
  and gates that every body crosses and the heap does not move (`usermode` 33/33/40). Boot numbers
  under TCG: x86-64 21.9 us, aarch64 27.5 us, riscv64 41.7 us.
- `comparative-bench.sh` runs a static pipe `pingpong` in the Linux guest: same emulator, Aletheia
  22.1 us against Linux 41.1 us per round trip. ADR-179 names the asymmetries (a one-word mailbox
  with no scheduler in the loop against buffered pipes and a scheduler wakeup).
- Same day: the storage bench stopped timing its own workload generator (aarch64 83 -> 70 us/tx).

### 2026-09-26 — trust by name (ADR-178)

- `trust NAME PIN` asks the `nameserver` (default 10.0.2.3:53, set with `nameserver ADDR PORT`) for
  NAME's address and pins it under the typed root; a blocked host is refused before the question is
  asked, and a failed lookup pins nothing. `https-e2e.sh` proves it live on all three CPUs with a
  DNS stub whose log shows the blocked name was never asked about.
- TCP's SYN retransmission backs off exponentially (RFC 6298 5.5): a connect now survives ~6 s of
  silence instead of ~1 s, after the x86-64 leg lost one connect at load average 46. `tcpconn`
  invariant 3 proves the doubling.

### 2026-09-25 — the browser window, live on x86-64 too

- `scripts/browser-e2e.sh` gains an x86-64 leg (q35 + OVMF, virtio gpu/keyboard/tablet/net/rng over
  PCI): Alt+5, a URL typed key by key, the page fetched over TLS 1.3 and shown in the window,
  plaintext refused there. PASS on aarch64, riscv64 and x86-64; CI installs the x86 toolchain.

### 2026-09-25 — an answer in hand is not refused (ADR-177)

- The agent loop ends a session with the machine's own answer, labelled, when the model keeps
  re-asking for a reading whose answer is already on the transcript; a repeated mutation still
  refuses. `console-agent-e2e` model arm now PASS on aarch64, riscv64 and x86-64 (was FAIL on two).
- The gate no longer prints FAIL under a PASS verdict when an arm's machine never boots.
- riscv64 `u-mode` invariant 13 stops failing on a saturated host: it checks that the counter never
  goes backwards and that each task advances over the run, not in every 5 ms wall-clock slice.

### 2026-09-25 — a name becomes an address (ADR-176)

- `kernel_core::dns`: one A-record query, one bounded reader that refuses foreign ids, foreign
  questions, TC, NXDOMAIN, SERVFAIL, malformed or looping compression and address-less answers by
  name. `resolve NAME [SERVER [PORT]]` at the console (default 10.0.2.3). An answer is where to dial,
  never whom to trust: TLS still checks the pinned root.
- Boot: `dns=9` on aarch64, riscv64 and x86-64 (the 9th a real CNAME chain); conformance gains the 9 rows. Live:
  `scripts/dns-e2e.sh` (new CI job) PASS on all three CPUs against a stub with six known answers,
  plus `example.com` through QEMU's resolver.

### 2026-09-25 — x86-64 joins the live TLS and HTTPS gates

- `scripts/tls-e2e.sh` and `scripts/https-e2e.sh` gain an x86-64 leg (q35 + OVMF, virtio-net-pci,
  virtio-rng-pci) typing the SAME operator script as aarch64 and riscv64, judged by the same checks
  against the same OpenSSL / `http.server` peer. Before today x86-64 ran the identical TLS and HTTP
  code with no live peer at all. Both gates PASS on all three CPUs; CI installs the x86 toolchain
  for both jobs so the leg runs rather than SKIPs (`bff8f6b`).

### 2026-09-25 — four operating systems benchmarked on one emulator (`docs/BENCHMARKS.md`)

- `comparative-bench.sh` measures Aletheia, Linux 6.12, Redox and FreeBSD 15.1 again: the Redox
  leg resolves the newest image (its pin had 404'd) and no longer charges Redox an 8 s keypress
  delay; FreeBSD boots its official serial-console BASIC-CI image; no leg gets a NIC it does not
  need. No-NIC boot medians: Aletheia 2132-2310 ms (kernel share ~800 ms), Linux 1834 ms, Redox
  4402 ms, FreeBSD 13488 ms. Idle CPU at the prompt: Aletheia 0.0 %, Linux 0.6 %, Redox 2.9 %.
- Stress: property campaigns pass on 8 seeds (1,024 scheduler loads and 32,768 hostile documents
  per seed, `--release`). The report ranks what to improve; firmware-free boot is rejected as
  benchmark tuning (Aletheia's pre-ExitBootServices code costs 16 ms; the rest is EDK2).

### 2026-09-25 — a photograph behind the desktop (ADR-175)

- The wallpaper panel's paper pixels show NASA ISS007-E-17719 (public domain), 640x240 BGR in the
  kernel image. `Raster::put_from` tells the sink which surface a pixel came from; surfaces stay
  1-bit. `desktop-e2e-dt.sh` screendumps the live scanout and requires >= 25% photo pixels
  (aarch64 45.2%, riscv64 43.8%). Photorealistic rendering stays out of reach of this compositor.

### 2026-09-25 — DavidAU's LFM2.5 merge is the temporary default model (ADR-174)

- `models/davidau-neo-max.toml` (Q8_0, sha256 `524dbaa8…837e`) is the default until Aletheia-LM is
  ready; stock `lfm2.5` stays selectable. Measured: forced-thinking (runs no-think), GBNF grammar,
  `serve_id = "NEO-MAX"`. Operations 5/6 at median 583 ms, console 7/8, `console-ai-e2e` model arm
  PASS, `console-agent-e2e` model arm PASS on x86-64 only. Stock LFM2.5 recorded 6/6 and 8/8.
- Same day (`14cadb1`): the renderer reads a `<` that opens no markup as literal text (nightly
  property campaign case 839); nightly re-dispatched green.

### 2026-09-23 — the Lethe governor waves, merged (ADR-165..173)

- **Nine waves from `wave/lethe` (2026-08-28 .. 2026-09-12) merged into main** instead of being dropped. They were written as ADR-078..086 on a branch cut before main used those numbers, so they land renumbered **ADR-165..173** (REQ-ML-006 -> **REQ-ML-007**, REQ-SEC-002 -> **REQ-SEC-005**; REQ-PM-002 unchanged). What they add: Lethe, the resident performance advisor over the ADR-076 power contract (`kernel-core/src/lethe.rs`, `lethe=12`), the resident governor on real timer interrupts (`kernel-core/src/lethed.rs`, `lethed=15`, live census gated on every CPU), a parked x86-64 console that stops the 8254 as well as masking IRQ0, the boot clock split, attack surface measured against Linux (`scripts/security-surface.sh`), a Redox and a FreeBSD leg in the comparative bench, and the boot-gap attribution (`scripts/boot-profile.sh`).
- **Placed into today's structure, not replayed:** the two suites run after the input suite, each with a `[boot] FAMILY suite: N ms` lap, outside `STORMS_AT_BOOT` (they are contracts, not load tests); main's 1 kHz PIT and its removal of `pit::rearm` stand; the x86-64 console keeps IRQ0 live when a desktop is installed (ADR-080) and quiesces the counter only when none is.
- **Proof on the merged tree:** build-all, kernel-core tests (835), vm-e2e on aarch64/riscv64/x86-64, conformance (397 behaviors on each CPU), console-e2e, desktop-e2e-dt, keyboard-e2e, vinput-e2e, browser-e2e, https-e2e, property-campaign, security-surface, boot-profile, quality-gate and the six doc gates all PASS locally.
- The waves' own notes follow as they were written on the branch (numbers already renumbered; counts in them are the branch's, not today's).

#### the verification is not slow, the emulator is (2026-09-12, ADR-173)

ADR-172 named the next move and its one constraint: shaving the ~291 ms in the two ML advisor suites
means making verification FASTER, never OPTIONAL. This wave went to shave them and found nothing
there to shave.

The largest single gap (~147 ms) is not an invariant check at all. It follows `[mlsched] ALL 12
LIVE-ADVISORY INVARIANTS HOLD`, so the work happens AFTER the suite: it is
`mlsched::commission(4_096, 7)`, the commissioning WORKLOAD that admits 4,096 real tasks through
both an advised and a model-free scheduler and proves the advised drain is a permutation of the
model-free one. First correction, to ADR-172's own wording: a large part of what it called
"self-verification" is more precisely a commissioning workload, not an invariant check.

Second question: is it quadratic? No. Timed natively, in `--release`, on the host — 512 / 1024 /
2048 / 4096 tasks cost 0.37 / 0.69 / 1.39 / **2.64 ms**. Cleanly linear.

The benchmarked image is already built `--release` (`opt-level = 3`, `lto = true`), so ~147 ms
against 2.64 ms is roughly **56x** — squarely normal for QEMU TCG on compute-bound integer code.
There is no algorithmic win available. The verification is not slow; the emulator is.

**This distorts the boot comparison a THIRD way, and this one favours Linux.** Aletheia's
self-verification is compute-bound — tight integer loops through two schedulers and two decision
forests, exactly what TCG emulates worst. A Linux boot is dominated by device probing, firmware
tables and I/O, which TCG handles comparatively well. So the ~735 ms ADR-172 attributed to
self-verification is a TCG NUMBER, and on real silicon it would shrink by far more than Linux's boot
would.

Named non-claims, in register: that is a reason to be CAREFUL, not a reason to claim a win. Exactly
ONE component was timed natively (`mlsched::commission`, 56x); the other ~588 ms was NOT, and no
native boot of either system exists to compare. Extrapolating 56x across the whole share would be
inventing a number. The honest statement is that the absolute boot figures in ADR-169 and ADR-172
are properties of the measurement ENVIRONMENT as much as of either kernel, and closing that requires
HARDWARE. ADR-172's ~70% figure stands and is corrected, not withdrawn. NO code changed: the suites
keep their sizes, the schedulers keep their algorithms, the kernel is byte-for-byte what it was.

A **FreeBSD leg** was also added to the bench (`WITH_FREEBSD=1`) and honestly SKIPs: FreeBSD's stock
VM image gives its KERNEL a VGA console, so no login prompt reaches ttyu0 and there is nothing on
the serial line to measure; enabling it means editing somebody else's disk image (`/boot.config`
with `-h`, or `console="comconsole"`), which this bench does not do; and its loader ignores the QEMU
monitor's `sendkey`, so it cannot be driven from outside the way Redox's can. Point `FREEBSD_IMG` at
a serial-enabled image and it measures normally. Reported as a blocked leg with the reason rather
than as "FreeBSD did not boot", which would repeat the ADR-171 mistake.

#### the remaining boot gap is self-verification (2026-09-12, ADR-172)

ADR-169 split the boot clock and left a specific, unexplained number: ~1077 ms of KERNEL share
against Linux's ~1786 ms. An unattributed number is a number waiting to be misused — "our kernel
boots in a second" invites exactly one follow-up, *doing what?*, and nothing here could answer it.

`scripts/boot-profile.sh` boots the same interactive image the benchmark measures, on the same
machine flag for flag, and timestamps every serial line as it arrives ON THE HOST. Host-side
deliberately: a kernel timestamping itself would depend on a clock calibrated during the very window
being measured, and the instrumentation would change the thing it measures. This way the binary
profiled is the binary shipped.

Two profiler bugs had to be fixed first, both the same species as the Redox skip in ADR-171 — a
harness failing and blaming the kernel. A line-oriented reader blocks forever on the shell prompt
because a prompt has NO trailing newline; it reported "the image never reached a prompt" for a boot
that reached one in 2414 ms. A chunk-oriented reader sees the prompt but shreds every line into
fragments, making "which print did this gap follow" meaningless. It now stamps whole lines when they
complete and watches the residual tail separately for the prompt.

```
total to prompt: 2407 ms   firmware share: 1360 ms   kernel share: 1047 ms
```

The largest gaps after `ExitBootServices`: 146.8 ms after the mlsched invariants, 144.7 ms after the
mlrisk invariants, 92.1 ms in mlrisk-stress, 89.7 ms in the SMP selftests, 65.1 + 64.1 ms in the
benchmark selftests, 59.1 ms in the ring-3 advisory check, 50.4 ms in soak, 40.0 ms waiting for
timer IRQs, 39.4 ms in the resident governor.

Reported gaps total 879.7 ms of the kernel share, and **735.6 ms of that — 84% of attributed time,
~70% of the whole kernel share — is Aletheia RUNNING ITS OWN INVARIANT SUITES.**

So the boot comparison was never like-for-like in a SECOND way. ADR-169 found the first asymmetry
(Aletheia pays for UEFI; the `-kernel`-loaded Linux leg does not). This is the second: Aletheia
proves ~470 invariants on every boot and Linux proves none, because Linux does not run its test
suite at boot and this kernel does, by design (ADR-061).

**The suites are not going to be deleted to win a column.** A build that skips its own verification
is not this operating system; stripping it to produce a faster number would be exactly the move the
honesty rule exists to forbid, and the number would describe software nobody ships.

Named non-claims, in register: the honest statement has THREE required parts and anyone quoting the
first without the other two is quoting dishonestly — kernel share ~1047-1077 ms against Linux's
~1786 ms; roughly 70% of Aletheia's is self-verification Linux does not perform; and Aletheia STILL
LOSES the boot total because of firmware. This wave OPTIMIZED NOTHING: no boot path changed, the
same binary was attributed rather than improved. A real target is now visible (the two ML advisor
suites cost ~291 ms between them) but shaving it means making verification FASTER, never optional.
The profile is one boot, on one host, under TCG, and gaps include serial transmission.

#### a second operating system (2026-09-12, ADR-171)

Every performance number here was measured against exactly one other OS. The harness had always
carried a Redox leg, and it had always SKIPped on this host with "Redox did not reach a login
prompt" — which was the harness describing ITS OWN inability to press a key, not a fact about Redox.
Redox's bootloader draws a video-mode picker and waits on the UEFI CONSOLE; under `-nographic`
nobody can answer it. The guest was BLOCKED, not slow, and reporting that as a skip was a bug in the
instrument dressed up as a property of somebody else's operating system.

Three fixes, all of them about the harness rather than about Redox: it gets the same OVMF pflash
Aletheia does (it is a UEFI image); the picker is released with `sendkey ret` through the QEMU
MONITOR, which drives FIRMWARE and never the measured system, so every serial byte still comes from
the same path as the other legs; and it is excluded from the typed-workload leg AND ONLY THAT LEG,
because logging in would measure how well this script can drive somebody else's OS. A latent bug
surfaced on the way and is fixed: with `WORKLOAD_OPS=0`, `set -u` met an unbound `WORKLOAD_MS` and
killed the run mid-leg.

Three runs, same host, same `qemu-system-x86_64`, same TCG mode, same `-machine q35 -smp 4 -cpu
qemu64`:

| Column | Aletheia | Linux 6.12-lts | Redox OS |
|---|---|---|---|
| boot to a prompt (total) | 2500-2517 ms | 1777-1817 ms | 11371-11438 ms |
| of which firmware (OVMF) | ~1433 ms | none (`-kernel`) | UEFI, not split |
| of which this kernel | ~1077 ms | 1777-1817 ms | — |
| idle host CPU at prompt | **0.0 %** | 0.3-0.7 % | 3.4 % |
| bootable payload | **1.44 MB** | 14.16 MB | 536.87 MB |
| typed echo round-trip | **65-66 ms** | 661-783 ms | n/a (login) |

**Redox is the FAIR boot comparison.** It boots through UEFI like Aletheia, so both pay firmware and
their totals are directly comparable in a way neither is with the `-kernel`-loaded Linux leg: ~2510
ms against ~11412 ms, about **4.5x**. Aletheia wins EVERY measured column against Redox, including
the boot total it loses to Linux.

Named non-claims, in register: two operating systems is not "every other OS". Windows, macOS, the
BSDs and every RTOS remain entirely unmeasured and no claim is made about them. Redox is a young
research OS like this one — beating it is not the same as beating a production kernel, and the
Linux leg is still the one that matters. Nothing here measures security (ADR-170 measures attack
SURFACE, which is not the same thing), exploitability, throughput under real load, or hardware
support. And `docs/MATURITY.md` still says plainly that nothing here is production-ready.

#### attack surface is measured, not asserted (2026-09-12, ADR-170)

The comparative benchmark made "faster than Linux" measurable. NOTHING here made "safer than Linux"
measurable, so every security sentence in this repository was an adjective. That gap is worse than
it looks: security is the easiest property in systems software to claim and the hardest to measure,
and the standard move — compare your design story against somebody else's CVE count — is cheap and
worthless. ADR-056 forbids that shape of argument everywhere else; it should not get an exemption on
the one topic where the temptation is strongest.

`scripts/security-surface.sh` measures things COUNTABLE ON BOTH SIDES from PRIMARY sources, names
the threat model, and refuses to produce a verdict.

**The threat model, stated up front:** unprivileged code already executing on the machine, in user
space, trying to obtain authority it was not granted. Not physical access. Not a malicious
hypervisor. Not supply chain (ADR-067 covers that). Not network-remote, because Aletheia's network
stack is not exposed the way a general-purpose OS's is and the comparison would be dishonest.

Aletheia's syscall surface is counted from its own ABI decode table, not a doc that could drift;
Linux's from the kernel tree's own `arch/x86/entry/syscalls/syscall_64.tbl` at a pinned tag,
fetched rather than cited. The column SKIPs loudly when offline.

| | Aletheia | Linux 6.12 |
|---|---|---|
| syscalls exposed to user space | 11 | 375 |
| of which gated on a named object capability | 8 | 0 (model differs) |
| privileged lines of code | 39,984 counted Rust | ~40M cited C |
| privileged code in a memory-safe language | yes, except 806 `unsafe` (2.02%) | no |

Linux exposes **34.1x** as many entry points. Of Aletheia's eleven, eight consult a named capability
action before the effect; the other three (yield, exit, register check) carry no object authority.

Named non-claims, in register, and the script prints them in its own output: **this is NOT a
verdict.** A smaller surface is not a safer system — surface is ONE input to risk, and the others
(maturity, adversarial review, exploit economics, defense in depth, and the plain fact that Linux
has been attacked by professionals for thirty years while Aletheia has never been attacked by
anyone) are unmeasured here and every one favours Linux. The syscall ratio is real AND unfair:
Linux's 375 exist because it runs containers, graphics, io_uring and BPF; Aletheia's 11 exist
because it does almost nothing yet, and REMOVING FEATURES IS NOT A SECURITY TECHNIQUE. Linux's
`capability-gated: 0` is its model, not a finding. The 2.02% `unsafe` figure says where an auditor
should look, not how many bugs are there. NOT measured at all: exploitability, defect density, CVE
history, side channels, speculative execution, firmware, or ANY other operating system — Windows,
macOS, the BSDs and every RTOS are absent and no claim is made about them.

#### the boot clock is split (2026-09-12, ADR-169)

ADR-168 left one column lost and refused to spend the caveat that might have excused it: *splitting
Aletheia's total into a firmware share and a kernel share has not been done, so no part of that gap
is currently excused.* A caveat that excuses a loss without measuring it is worth nothing. Either
the firmware share is real and can be shown, or the caveat should be deleted.

`boot_and_measure` now takes an optional `SPLIT_MARKER` — the line a guest prints the moment it owns
the machine, which for Aletheia is `calling ExitBootServices`. One boot yields two numbers, medianed
over the same runs as everything else. The marker is cleared before the Linux leg, because Linux has
no firmware share here: `-kernel` loading is the start of its own work, so its total IS its kernel
share.

| | Aletheia | Linux 6.12-lts |
|---|---|---|
| boot to a prompt (total) | 2507 / 2516 / 2509 ms | 1790 / 1780 / 1786 ms |
| of which firmware (OVMF) | 1431 / 1429 / 1427 ms | none (`-kernel`) |
| **of which this kernel** | **1076 / 1087 / 1082 ms** | **1790 / 1780 / 1786 ms** |

The caveat was real, and it was most of the gap. On the part each project actually wrote, Aletheia
reaches an interactive prompt in ~1082 ms against ~1786 ms — about **1.65x faster** — while STILL
losing the total by ~0.72 s, because it pays for UEFI and the other leg does not. Both statements
are true and neither replaces the other; the table prints all three rows so a reader cannot take one
without seeing the others.

Named non-claims, in register: splitting a number does not win it — the TOTAL boot column is still
lost and still reported as lost, because a machine that boots through firmware takes longer to reach
a prompt than one handed the CPU, and that is the honest end-to-end experience. The two kernel
shares are far closer to like-for-like than the totals were but are NOT identical work: Linux's
1786 ms includes QEMU loading and decompressing a 14.16 MB kernel-plus-initramfs payload, while
Aletheia's 1082 ms starts from a 1.44 MB image firmware has already placed — part of the difference
is the payload difference, priced separately in its own row, and anyone quoting the 1.65x owes the
reader that sentence. This wave did NOT change the kernel: no boot path was optimized, the same
binary was measured more carefully.

#### a parked machine costs nothing (2026-09-12, ADR-168)

The comparative benchmark exists so "faster than Linux" is a measurable statement rather than an
adjective. Run honestly, it said Aletheia **LOST** the idle column: 0.5% host CPU at the prompt
against Linux's 0.1-0.4%. That is one of the two genuinely fair columns in the whole table, so
there was nowhere to put the loss except on this kernel. Two things were wrong — the instrument
first, then the kernel.

**The instrument.** `boot_and_measure` polled for the prompt marker with `sleep 1`: one SECOND of
quantization on a two-to-three second measurement, so every boot time was rounded up toward the
next poll and a gap between two legs could be mostly the sleep. At 5 ms the same binaries measure
2487 ms against 1773 ms where the coarse poll reported 3065 against 2044 — both legs overstated,
the reported gap shrinking from ~1.02 s to ~0.71 s. Pre-fix numbers are NOT comparable to post-fix
ones and are retired rather than reconciled. The Linux leg also required Docker purely to obtain a
static busybox, so on a machine with no container daemon the comparison SKIPped and the claim
stayed unmeasured; it now builds the same busybox initramfs from Alpine's minirootfs with host
tooling, carrying the musl loader.

**The kernel.** `conirq::init` masked IRQ0 at the 8259A, which stops the interrupt being DELIVERED
but does not stop the 8254 from COUNTING. The emulator went on modelling a device ticking a hundred
times a second, and a host emulating a counter for a sleeping guest is a host burning CPU on behalf
of nothing. Masking answered "does the kernel get woken up"; the column was asking "does the
machine cost anything". `pit::quiesce()` reprograms channel 0 to mode 0 — interrupt on terminal
count, which does not reload — so the counter runs down once and stops. Not a slower tick: the last
tick.

Idle host CPU at the prompt went from 0.5% to **0.0%** across three runs, against Linux's 0.6%. The
column flipped because a real periodic cost was found and removed, not because a measurement was
chosen differently.

The table after both fixes (`docs/evidence/perf001`, three independent runs, same host, same
`qemu-system-x86_64`, same TCG mode, same `-machine q35 -m 256 -smp 4 -cpu qemu64`, both to an
interactive ttyS0 shell):

| Column | Aletheia | Linux 6.12-lts | Winner |
|---|---|---|---|
| boot to a prompt (total) | 2507-2516 ms | 1780-1790 ms | Linux, by ~0.72 s |
| idle host CPU at prompt | 0.0 % | 0.2-0.3 % | **Aletheia** |
| bootable payload | 1,439,744 B | 14,163,373 B | **Aletheia**, 9.8x |
| typed echo round-trip | 64-69 ms | 751-783 ms | **Aletheia**, ~11.3x |
| privileged lines of code | 42,078 Rust | ~40M C (cited) | **Aletheia**, ~950x |

Named non-claims, in register: four of five is NOT "Aletheia beats Linux". Boot time is still lost
by ~0.71 s, and Aletheia boots through OVMF while the Linux leg is `-kernel`-loaded and skips
firmware entirely — splitting Aletheia's total into firmware and kernel shares is the obvious next
rung and HAS NOT been done, so no part of that gap is currently excused. The round-trip win carries
a kernel-space/user-space asymmetry stated beside it (Aletheia's dispatcher is in kernel space;
busybox `sh` is user space over syscalls). The payload win is mostly a size difference, not a
design victory. NOTHING here measures security. NO other operating system is measured — Windows,
macOS, the BSDs and every RTOS are absent, and the Redox leg is opt-in and was skipped. And
`docs/MATURITY.md` still says plainly that nothing here is production-ready.

#### the watch is wired to the clock (2026-09-12, ADR-167)

ADR-166 closed with a named non-claim: *nothing calls `tick` from a real timer interrupt yet*. This
wave closes that one. The resident governor is now driven by each target's real periodic interrupt,
on demand it measures from the machine's own busy/idle split, with nobody declaring anything on its
behalf.

Two failure modes come free with wiring a governor to an interrupt handler, and both are refused by
construction:

* **The lock is never waited on.** A handler runs on top of what it interrupted, so if the
  interrupted code held the watch lock, spinning would wait for code that cannot run until the
  handler returns — a one-core deadlock with no second core to blame. `SpinLock::try_lock` (new,
  and the only form a handler may use) turns that into `contended()`, a counted stand-down that is
  REPORTED, never gated: a nonzero count is a fact about the machine, not a fault in it.
* **An uncommissioned watch is a no-op.** The interrupt may be wired before the governor is stood,
  in either order; an early tick does nothing rather than crashing or acting on stale state. And
  `commission` refuses a second call, so a live governor is never silently replaced.

Demand comes from the machine: on x86-64 the IRQ0 handler reads an IDLE flag the boot path sets
around its `hlt`, so a tick that woke a halted core is an IDLE tick and one that interrupted working
code is a BUSY tick; on aarch64 and RISC-V the timer trap fires while a ring-3/U-mode task runs, so
the slice it closes is busy. Temperature is a fixed STAND-IN on every target and named as one in the
source — no target exposes a thermal sensor to a guest, and inventing a curve would be the thing
ADR-056 forbids.

What the machine prints — the same governor, the same boot, two opposite regimes:

```
[lethed] THE WATCH IS LIVE: 5 of 5 real IRQ0 ticks admitted, demand 0% measured, point index 0
[lethed] the watch under load: 14 of 14 ticks admitted, demand 100% measured, point index 2 of nominal 2
[lethed] THE ADVISOR IS CONSULTED LIVE: 1 consultations over 16 admitted real timer ticks
```

Core halted: measured 0%, governor at the lowest point. Core working: measured 100%, governor at
nominal and no further. Nobody supplied either number.

Gated are the contract's properties, never the numbers: the census balances, `pm_refusals == 0`, the
governor range is never left, measured demand is actually answered, and on x86-64 the advisor is
genuinely consulted on live measurements (boot fails 619/618/617/616/615/614 respectively). A
fifteenth boot invariant joins `lethed_suite` on all three targets — the machine-wide watch is stood
exactly once and is a no-op until it is — and the VirtualBox gate requires the marker too
(`lethed=15` on all four gates).

Named non-claims, in register: **the advisor reaches live consultation on x86-64 only.** aarch64 and
RISC-V arm their timer for the ring-3 run and disarm it after, so their watch sees six slices — under
one 16-sample window — and correctly reports itself still WARMING rather than claiming a
consultation it did not make. Giving those targets a free-running periodic tick is a separate rung.
Still no MSR/CPPC/ACPI frequency programming (QEMU TCG exposes no frequency control to a guest, the
ADR-071 posture). And still nothing about other operating systems: this says the governor is live,
measured and bounded on THIS kernel, not that its power management beats Linux, Windows or anything
else — no such comparison has been run.

#### the advisor takes the watch (2026-09-12, ADR-166)

ADR-165 published a named non-claim: *no live governor thread exists yet*. This wave closes it.
`kernel-core/src/lethed.rs` is **the watch** — Lethe resident, running on the clock — and it closes
the gap without loosening a single bound.

The question a resident governor raises is not "what should the clock be" (ADR-165 answered that).
It is **who gets to make the machine act, and how often**. A governor driven by the timer interrupt
is reachable by anything that can influence when the timer fires, so the contract here is about the
TICK, not the clock:

* **The cadence is authority.** A tick is admitted only if it is strictly newer than the last
  admitted tick and at least `min_gap` beyond it. A replayed or rolled-back timestamp is
  `NotMonotone`, a too-eager one is `TooSoon`, a nested one is `Reentered` (the ADR-039 guard), an
  empty watch is `NoDomains`, an unusable cadence is `BadCadence`. A refused tick moves NO state —
  not the cursor, not the history, not the contract — and lands in a census that balances at every
  instant. A host proof fires 10,000 ticks at a floor of 1,000 and asserts exactly 10 admissions:
  churn, which on real silicon is energy and heat, cannot be amplified through this door.
* **A stale window is not a window.** Past the staleness ceiling the machine moved without us, so
  the governor RESYNCS — forgets every window, withholds the advisor until a full 16-sample window
  refills with post-gap truth, and says how many times it did so. The same rule covers cold boot,
  so the advisor is never consulted on a partially-filled ring: a feature built from six samples of
  sixteen is not a weak signal, it is a false one. Withholding is ADR-056 applied to time.
* **The work per tick is bounded, constant, and allocation-free.** Exactly one domain per tick,
  round-robin: one demand read, one sensor read, one depth-3 tree walk, at most one contract act —
  independent of domain count. The attached list is a fixed array claimed once, deliberately not
  `domain_ids()`, which allocates.
* **Demand is MEASURED, not declared.** `DemandMeter` turns busy/idle accounting into a percentage
  over disjoint windows whose counters RENORMALIZE rather than saturate — saturation would destroy
  the ratio and report a fully loaded domain as 1%, so an unconsumed window degrades in precision,
  never in truth.
* **The ceiling outranks the advisor.** While a thermal cooldown is latched the governor stands
  down, even though the contract would permit a raise inside the governor range, because raising
  silicon the thermal contract just clamped is how a machine oscillates at its trip point. It still
  parks a genuinely idle domain — the one act that can only help while cooling.
* **No new authority.** The resident holds no grant and offers no token, so the overclock band is
  unreachable BY CONSTRUCTION, not by policy.

Every act flows through `lethe::govern_one_advised` — ADR-165's sweep body, lifted unchanged, all
32 pre-existing `lethe` and `pm` proofs still green — so the resident inherits that wave's proofs
whole, including the one that matters most: with the advisor absent the advised path drives the
machine through the SAME clock sequence as the untouched ADR-076 baseline. `PmEngine::govern` is
byte-for-byte unchanged; `PmEngine::cooldown_remaining` became public, read-only, so the resident
can see the ceiling holding and stand down on its own.

Proofs: 15 host tests in `kernel-core/tests/lethed.rs` (adversarial clock streams that jump, stall
and run BACKWARDS with the census asserted to balance at every step; the berserk-timer rate limit;
stale resync and full-window rewarm; the advisor-free resident landing exactly on the baseline
demand map over 40 randomized trials; no point above nominal over 4,000 ticks; demanded silicon
never parked over 3,000 ticks; heat outranking the advisor for a whole 200-tick cooldown with
`pm_refusals == 0`; meter exactness across the entire 0..=100 range and under `u64::MAX` input;
capacity bounding; round-robin fairness), plus 14 invariants booting on all three targets
(`[lethed] ALL 14 RESIDENT GOVERNOR INVARIANTS HOLD`, boot fails 620+i, `lethed=14`), and seven
pinned cross-CPU in the conformance contract (159 -> 166 named behaviors).

Named non-claims, in register: this wave makes the governor RESIDENT, not HARDWARE. Nothing calls
`tick` from a real timer IRQ yet — the watch is built, proved and booted on three targets, and
wiring it to each target's timer interrupt and to the scheduler's busy/idle accounting is the next
rung, deliberately separate so the contract is proved before it is connected. The kernel still
programs no MSR/CPPC/ACPI frequency control (QEMU TCG exposes none to a guest, the ADR-071
posture), temperature is still reported by a caller rather than simulated thermodynamically, and
ADR-165's benchmark numbers still live in the trainer's documented cost model — they say nothing
about Linux, Windows, or any real operating system.

#### Lethe, the resident performance advisor (2026-08-28, ADR-165)

The power/performance contract (ADR-076) made frequency AUTHORITY and heat a HARD CEILING; this
wave gives its governor a MEMORY that obeys it. `kernel-core/src/lethe_contract.rs` + `kernel-core/src/lethe.rs`
define the 12-feature contract (demand history over 16 samples, dwell at the current point,
churn in the last 16 steps, reported temperature against the trip margin, the point's share of
the governor range) and the advisor: two decision trees packed into `models/lethe_pm.alth`,
verified at load against ten named refusals — including a CYCLE check (load walks each tree
with a visited set, because an evaluate-time loop would be a hang, not an error) and an
inverted training box (the range guard must be able to fire). `govern_advised` observes the
live state EXCLUSIVELY (history strictly before the advice acts), consults the advisor, and
acts only through the contract's own named APIs — `request_index`, `wake`, `enter_idle` — so
every act is audited and every refusal named.

The advisor proposes; the contract disposes. The suite proves the sharp edges: with a
full-ceiling grant MINTED and the advisor decisive, no reachable point exceeds nominal; parks
happen only at zero demand; residency is monotone and wake latency is a sum of real wake costs;
the census accounts for every consultation; and with the advisor ABSENT — or abstaining on a
collapsed training box — the advised path drives the machine through the SAME clock sequence as
the untouched `govern` baseline. `PmEngine::govern` is byte-for-byte unchanged.

Proofs: 13 host tests in kernel-core/tests/lethe.rs (the full mutation table for every named
refusal, contract/blob agreement, fixture parity with determinism, the absent- and
abstaining-advisor equivalence sweeps over randomized multi-regime traces, the safety sweep,
engine-level determinism including the ledger, ledger wraparound, observer bounds with
features in-domain for arbitrary streams, degenerate-input withholding, a REPORTED advice-cost
measurement of ~370 ns/advice in a debug build), plus the 12 invariants booting on all three
targets (`[lethe] ALL 12 LETHE ADVISOR INVARIANTS HOLD`, boot fails 580+i), seven pinned
cross-CPU in the conformance contract. The marker maps changed deliberately (lethe=12,
ADR-061).

The benchmark proof is vendored (docs/evidence/lethe006): a deterministic trainer/exporter
(six workload regimes with a thermal stand-in that heats on the clock each arm ran at;
cost-sensitive depth-3 CART on expected per-row cost; K=16 class-consistent counterfactual
rollout labels; two DAgger rounds on the policy's own trajectory) plus the six-arm comparison
on 300 held-out traces — ADR-076 baseline, eager C2 parker, TUNED classic hysteresis, Lethe,
always-nominal, always-low — under a documented cost model (ramp 2 steps, wake penalties 1/3
steps, CV² energy with the ladder's own mV, unmet work weighted 10× energy with the α sweep
published). Lethe 0.6100 vs baseline 0.6280 (+2.88%) and hysteresis 0.6876 (+11.29%),
dominating the baseline on BOTH components; the per-regime decomposition shows the lead is the
idle policy (0.017 vs 0.097 on idle regimes) and Boost's anti-churn pinning (staccato 1.017 vs
1.083), with the bursty regime honestly LOST (0.869 vs 0.857). Named non-claims, in the
register: the numbers live in the simulator's cost model (the kernel models transitions as
free); no live governor thread exists yet (residency = wired into the model's govern path and
proved at boot, the pre-REQ-ML-003 posture); the corpus is synthetic — this says nothing about
real silicon or real operating systems.

### 2026-09-23 — the browser window's own keys (ADR-164)

- **A window that shows links it cannot follow is half a browser.** ADR-160 left the window typed-only; `follow N`, `back` and `forward` lived at the console. Now `Ctrl+1..9`, `Ctrl+B` and `Ctrl+F` act in the window, only while it holds focus, only on a press with Ctrl held and Alt not (`browser_shortcut`, pure, host-tested). A bare digit stays URL text; `Ctrl+Alt+digit` stays a workspace; `Ctrl+W` stays close.
- **The desktop still never dials.** The latch widens from a typed URL to one `BrowserRequest` (`Go`, `Follow`, `Back`, `Forward`); the console session resolves it through its own navigator, so an unpinned, blocked or plaintext target is refused in the window as at the console, and `refused: the page offers no such link` / `no previous page` / `no next page` name the empty cases.
- **Live:** `scripts/browser-e2e.sh` step 6 - an HTML index with one link, `Ctrl+1` follows it (the peer sees the second GET), `Ctrl+B` back, `Ctrl+F` forward, `Ctrl+9` refused by name. The first CI run of this wave was red on the gate's own oracle: the readout cuts `first` at 30 bytes and the gate expected the whole refusal; it now matches the first 30 bytes.
- No new boot invariants; conformance unchanged (383).

### 2026-09-23 — what an interactive boot pays for (ADR-163)

- **Acting on ADR-162's evidence.** The load tests - the storms (`fsstorm`, `schedstorm`, `shellstorm`, `wmstorm`), the soak, the ML-risk stress, the bench and aarch64's post-suite perf pass - are two thirds of aarch64's boot and half of riscv64's. They prove bounds under volume on this machine's own heap, and they prove the same thing on every boot while the gate image proves the identical code on every push. The contract suites (capabilities, memory, TLS, HTTP, renderer, policy, IOMMU) cost tens of milliseconds each and say what THIS machine does. They stay.
- **One constant per `kmain`:** `STORMS_AT_BOOT = !cfg!(feature = "interactive")`. The seven blocks and `bench::run()` run when true. The gate image (no feature) keeps every one of them and every expected-map count; conformance is unchanged at 383. The interactive image prints `[boot] deferred in this interactive image (ADR-163): bench, soak, mlrisk-stress, wmstorm, schedstorm, fsstorm, shellstorm - the gate image proves them on every push`.
- **What stays before the prompt, deliberately:** the VT-d suite on x86-64 (3.5 s under TCG). It programs a real remapping unit and PROVES enforcement; a machine that offered a console before its IOMMU was proved to enforce would be offering the wrong thing first.
- **Measured** (`docs/BOOT-COST.md`, second table): interactive-image suite time 1410 ms on aarch64 (gate 3847, 63% saved), 1150 ms on riscv64 (gate 2265, 49%), 436 ms on x86-64 on the input gate's machine, which carries no remapping unit (like-for-like against the gate image minus `dmar`, about a second: roughly half).
- **Proof:** three boot gates + conformance (383) green and unchanged; every interactive gate green (console-e2e ×3, desktop-e2e-dt, keyboard-e2e, vinput-e2e, https-e2e, browser-e2e), each boot log carrying the deferred line. No `selftest storms` verb yet: the storms need what the console does not own, and a verb that ran a third of them would misname what it proves.

### 2026-09-23 — boot cost, measured (ADR-162)

- **"Fastest" is an adjective until it is a number with a name next to it.** `kernel-core/src/boottime.rs` is a stopwatch with one hand - a handful of atomics over the platform's monotonic counter through `Hal` - `start` when the suites begin, `lap(family)` as each reports, `summary` before the console. Every target prints one `[boot] FAMILY suite: N ms` line under each marker and one summary line; the marker lines every gate greps are untouched.
- **The harvest, `docs/BOOT-COST.md`** (QEMU TCG, uncontended, one boot each; `scripts/boot-cost-harvest.py` regenerates it from the three gate logs): aarch64 3723 ms total, 27 ms unattributed, heaviest the performance-validation pass after the suites (`perf-report` phase, 1316 ms, 35%), then `bench` 334, `fsstorm` 294; riscv64 2348 ms, 32 ms unattributed, heaviest `bench` 403 ms (17%), `mlrisk-stress` 235, `schedstorm` 214; x86-64 4493 ms, 28 ms unattributed, and **the VT-d suite is 3511 ms of it (78%)** - a real remapping unit programmed with per-device windows and probed under TCG - with every other x86-64 suite under 160 ms. Everywhere else the heavy laps are the STORMS and the bench (`bench`, `fsstorm`, `mlrisk-stress`, `reclaim`, `schedstorm`, `conring`, `compose`); the contract suites (TLS, HTTP, renderer, policy) cost tens of milliseconds each.
- **Two harvests in one day:** the first lapped only one marker shape and left 1.4 s (aarch64) and 3.5 s (x86-64) unattributed; the compositor's multi-line marker, the VT-d suite (its success print lives in `vtd.rs`) and aarch64's `bench::run()` pass were lapped the same day and the page regenerated. Also corrected: ADR-154's "heap after every suite" print on x86-64 sat fourteen suites in; it now says what it is, and a true after-every-suite heap line prints with the summary.
- **Not decided here:** whether the VT-d suite on x86-64 and the perf pass on aarch64 belong before the prompt of an INTERACTIVE image, or behind an opt-in `selftest` command while the gate images keep them, is its own ADR with this page as evidence.
- Full local chain: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, quality-gate PASS, doc gates PASS**.

### 2026-09-23 — the hostile page (ADR-161)

- **The inputs nobody named.** The boot suites prove named behaviours on named inputs; browsers are broken by the rest. `kernel-core/tests/hostile_page.rs` is a deterministic property campaign in the shape of `property_campaign.rs` (seeded generator, no dependency, `PROPERTY FAILURE seed=... case=...` line, shrinking before the panic is re-raised), run under `scripts/property-campaign.sh` with the same seed and case count - CI's 64 cases drive a few thousand adversarial inputs.
- **Four campaigns.** The renderer over generated HTML into guarded buffers: no panic, guard bytes untouched, every shown byte printable or a newline, a marker inside script/style/iframe/object/embed content never shown, links/hrefs/title within their caps, no line wider than the grid, a document past the bound said to be cut, identical on a second render. The HTTP reader over lying lengths, both framings at once, chunk sizes past the digit bound, folded and colon-less headers, too many and too long headers, flipped bytes, truncations, leading garbage: no panic, nothing past the body buffer, honest complete answers read exactly with truncation said exactly when it happened, lies refused, identical twice. URLs of every byte: a parsed URL has a host in its alphabet and a sendable path, writes back to text that parses to itself, and a request from any host and path is refused or carries exactly six line ends - nothing smuggles a header. The navigator under random `trust`/`block`/go/`back`/`forward`/`forget`/pages: an unpinned or blocked host never resolves, a resolution carries the host's own pin, history never exceeds its ring, a new navigation drops the forward pages, following a link is refused exactly as typing it.
- **Threat model:** boundary **B-14, remote page -> browser stack**, with the campaign, the live gates and the four modules as evidence; the residual section says what the campaign does not prove (parity with any other browser's parse).
- **Found:** two wrong oracles in the campaign's own first draft (request line count; history after `back`), no fault in the stack. Conformance unchanged (383).
- Local: **property-campaign PASS at 64 cases, kernel-core clippy/test PASS, doc gates PASS**.

### 2026-09-23 — the browser window, LIVE (ADR-160)

- **The proof gap ADR-157 named, closed.** The window path - compositor queue, URL line, Enter latch, the console session's idle turn, the page pushed back - had unit tests and a `5 managed windows` marker behind it; the live gates typed at the console. Now the GUI is driven and the GUI answers.
- **The window answers for itself.** `input` gains a `browser:` line read from the window's own state: the URL line as typed, `fetching` while a latched navigation is in flight, else the page's byte count and first line. Host test renders all three shapes.
- **`scripts/browser-e2e.sh`** (aarch64 + riscv64, its own CI job): desktop devices AND network on one machine; `trust` on the serial line; `Alt+5` through the real virtio keyboard -> `focus: surface 9`; the URL typed one key event at a time (shift for the colon) and shown in the URL line; Enter -> the readout shows the page with the URL as its first line, the peer logs the GET with `aletheia/0.1`; Backspace empties the line; a plaintext URL typed there -> `first "refused: plaintext`, and the peer saw exactly one request.
- **No new boot invariants:** this rung proves the assembly, which only exists on a live machine. Conformance unchanged (383).
- Full local chain re-run: **build-all PASS, browser-e2e PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS, quality-gate PASS, doc gates PASS, desktop-e2e-dt PASS, console-e2e PASS, https-e2e PASS**.

### 2026-09-23 — Lethe's policy contract, adopted natively (ADR-159)

- **Lethe stage N6, the last rung of Track 2.** Lethe's README specifies BEHAVIOURS, not an engine; `kernel-core/src/policy.rs` proves them at boot against the browser this tree built in N1..N5. Nothing here is engine code: every invariant says what the browser CANNOT do.
- **Two additions to the model make the contract complete.** A block list (`Navigator::blocked`, eight names, `block HOST`) checked BEFORE the trust table - a pin never overrides a block - and on `back` as well as on a typed URL; the ninth is refused, not evicted. `forget` empties history, the page and its links; the trust and block lists stay, because they are what the person typed, not what a site left. `follow` names a third-party link when the target host is not the page's. `http::USER_AGENT` is the one constant the client sends.
- **The eight invariants:** plaintext refused as plaintext, typed or followed, never rewritten, no history; a blocked host refused before lookup, pinned or not, forward or back; the renderer makes no requests (img/script/iframe/stylesheet sources become neither links nor text); a third-party link dials only a pinned, unblocked host, to THAT host's pin; requests to different hosts differ only in host and path and name no platform, language or build; a `Set-Cookie` is a header and nothing more, the next request byte-identical; `forget` keeps trust and blocks; a fresh navigator holds nothing.
- **Proof:** `policy=8` on all three CPUs; `console=51`; LIVE in `scripts/https-e2e.sh` - the real server's host, pinned and just fetched from, is blocked by name, the next `go` is refused with nothing dialed, `forget` then `back` has nowhere to go. Conformance contract **374 -> 383**.
- **No shipped tracker list**, for the reason this kernel ships no root store and no DNS: a list nobody here typed is trust nobody here gave. The mechanism is the contract; the names are the operator's.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (383 on all three), quality-gate PASS, doc gates PASS, https-e2e PASS, console-e2e PASS, vinput-e2e PASS, desktop-e2e-dt PASS**.

### 2026-09-23 — the content renderer (ADR-158)

- **Lethe stage N5: content.** `kernel-core/src/content.rs` makes sense of a LIST and nothing else: `h1`..`h6`, `p`, `br`, `ul`/`ol`/`li`, `pre`, `a`, `title`, `hr`. Each becomes lines in a `TextGrid`-shaped buffer; whitespace collapses; the title is kept aside.
- **Dropped whole:** the content of `script`, `style`, `template`, `iframe`, `object`, `embed` - to the matching close tag or the end - and counted, so a page can say how much it refused. **Invisible:** every tag the renderer does not know; its text flows, its attributes never become text. Comments and declarations are skipped; a `<` never closed ends the document rather than leaking markup.
- **Bounded by construction:** input at 8 KiB (cut and said so), output at the grid's rows (cut at the last row, guard bytes untouched), sixteen links, fixed-size hrefs and title. Five named entities and decimal references decode; the rest stay literal. Bytes outside printable ASCII show as `?`, so no page drives a terminal.
- **Links** keep their text in the flow and are numbered `[n]`; the navigator keeps their hrefs, makes a path absolute against the current page, and `follow N` opens one through `navigate` - so a plaintext or unpinned link is refused for what it is, and a number the page never printed is refused by name. The console's `go` and the browser window render `text/html` answers through this; other content stays text, bounded as before.
- **Proof:** `content=8` on all three CPUs; `console=50`; host proofs that every prefix of a page renders without panic; LIVE in `scripts/https-e2e.sh` - the real server's `/index.html` renders its heading, its numbered link and its list, never its script, `follow 1` fetches `/plain.txt`, `follow 7` is refused. Conformance contract **365 -> 374**.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (374 on all three), quality-gate PASS, doc gates PASS, https-e2e PASS, desktop-e2e-dt PASS**.
- **Runner correction (same day):** the ADR-157 push went red in two gates the local chain had not run - `console-e2e.sh` expected `windows: 4 open` and `vinput-e2e.sh` expected four managed windows AND clicked the monitor at (100, 170) and its close box at (254, 144), both of which the browser window at (20, 100) covered. The browser moved to (20, 210), below the monitor, where no live gate's click lands; both gates now say five. `vinput-e2e`, `console-e2e`, `keyboard-e2e`, `desktop-e2e-dt` and the three boot gates re-run green locally.

### 2026-09-23 — the browser window (ADR-157)

- **Lethe stage N4, second rung: the window.** `kernel-core/src/desktop.rs` gains a fifth managed window, `browser`, on the contract the four before it keep: a `TextGrid`, a window-manager slot, a taskbar button (`web`), `Alt+5`, a line in the shortcuts window.
- **The desktop owns no network and no trust.** The window shows a URL line (`url> …`) and the page text the platform pushed. Keys reach it through the compositor's per-window queue like the terminal's; Enter latches the URL (`take_navigation`). The console session collects the latch on its idle turn (`BrowserHooks` on `run_loop_serviced`), navigates through its own `Navigator` — the host table `trust` fills, the fetch `go` uses — renders the page into the window's shape and pushes it back (`set_browser_page`). One navigator, one history, one trust table for the console and the window.
- **Five buttons fit the panel by arithmetic:** nine cells per button; launcher + five buttons + four workspace buttons = 616 of 640 pixels; the persona layout suite and chrome-parity test hold for every persona.
- **Proof:** the live desktop comes up with **5 managed windows** on both device-tree targets (the gates require the marker); desktop, console and storm unit tests hold with the hooks; boot gates, conformance (365) and the live HTTPS gate unchanged and green. Typing a URL into the window travels the path `scripts/https-e2e.sh` proves live through `go`.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, desktop-e2e-dt PASS, conformance PASS (365), quality-gate PASS, doc gates PASS**.

### 2026-09-23 — the browser navigates: URLs, trusted hosts, history, the page (ADR-156)

- **Lethe stage N4, first rung.** `kernel-core/src/browser.rs` parses URLs, keeps the hosts a person chose to trust, keeps history, holds the page; the platform dials (ADR-151) and requests (ADR-155). Proved alone before a fifth window is cut into the desktop.
- **`https://` only.** `http://` is refused as `Plaintext`, its own refusal; nothing is downgraded to or upgraded from (Lethe's HTTPS-first rule, adopted in the model).
- **`trust NAME IP PIN`:** a table of eight hosts with their address and the Ed25519 root that vouches for them, operator-filled, nothing pre-installed — this kernel has no DNS and no root store, and the table is both. An unpinned host is refused before any address is resolved; the ninth is refused, not evicted; re-trusting a name replaces its pin.
- **History** is a bounded ring of eight; `back` walks it and a new page drops the forward pages. **The page** is two kilobytes of body plus status and reason, or the named refusal with its URL; `render` draws it into a `TextGrid` and cuts at the last row.
- **Proof:** `browser=8` on all three CPUs (no network); `console=49` (`go` refuses plaintext and an unpinned host by name before anything is dialed); LIVE in `scripts/https-e2e.sh` — an unpinned host refused, `trust`, plaintext refused, `/plain.txt` and `/chunked.txt` rendered from the real server, `back`. Conformance contract **356 -> 365**.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (365 on all three), quality-gate PASS, doc gates PASS, https-e2e PASS**.

### 2026-09-22 — the HTTP/1.1 client, bounded by construction (ADR-155)

- **Lethe stage N3.** `kernel-core/src/http.rs`: a `GET` that asks the peer to close, and a response reader in which every length the peer names is checked against the bytes that arrived before anything is read past them. Nothing allocates.
- **Refused by name:** a status line that is not `HTTP/1.x NNN reason`; a header without a colon, with a leading space (obsolete folding), or over 1024 bytes; more than 32 headers; a chunk size that is not hex, carries an extension, or does not end where it says; a body shorter than its `Content-Length` (`Incomplete`, not a shorter body); and **two body boundaries** — `Content-Length` with `Transfer-Encoding: chunked`, or two different `Content-Length`s — refused as `Ambiguous` rather than resolved, because two parsers disagreeing about where a body ends is the whole of a request-smuggling bug.
- **A body larger than the caller's buffer is truncated and said to be**, never overflowed and never grown into (ADR-063).
- **`https ADDR PORT NAME PIN PATH`** at the console: the path is checked by the request builder's own rule before a connection is opened; the answer prints as `HTTP status reason; N header(s); N byte(s) of body` with `(chunked)` and `(truncated)` when true, then the body if it is text.
- **Proof, boot (`http=8`):** exact request bytes; refused paths; a Content-Length response read exactly; a chunked body reassembled with its trailer skipped; truncation with guard bytes untouched; every malformed head by name; every malformed chunk; ambiguity and short bodies. **Live (`scripts/https-e2e.sh`, a CI gate):** against Python's `http.server` behind OpenSSL on the runner — `/plain.txt` (Content-Length), `/chunked.txt` (three chunks, reassembled), `/big.txt` (4000 bytes, `2048 byte(s) of body (truncated)`), `/missing.txt` (`HTTP 404`), a wrong pin refused by name, a dead port refused by name; the peer logs each GET with its `Host`. `console=48`. Conformance contract **347 -> 356**.
- **What the live gate found:** a refused conversation returned without an alert or a FIN, and a server that handshakes on its accept thread then answered nobody. The client now sends a fatal alert naming the refusal (RFC 8446 §6) and closes, pumped for a bounded number of turns; the boot suite proves the stand-in receives alert 51 and sees the FIN. The gate's server handshakes per connection thread.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (356 on all three), quality-gate PASS, doc gates PASS, https-e2e PASS**.

### 2026-09-22 — an entropy source (ADR-153) and heap headroom (ADR-154)

- **The bytes a key must be made of.** `kernel-core/src/entropy.rs`: a virtio-rng driver on the shared virtqueue substrate behind a contract one sentence long — `fill` fills the whole buffer with bytes the device produced, or refuses by name. Every draw is checked before it is believed: all one value is `Degenerate`, the previous answer again is `Repeated`, no answer is `Device(..)`; none reaches a key. The absence has a type (`NoEntropy`, `Absent`): a console without the device opens no TLS conversation and says so — no fallback to the clock, because a fallback is how ADR-151's caveat would have quietly become permanent.
- **Kept, like the network device.** The boot suite proves the device and `netstatic::keep_entropy` keeps it; `fetch_tls` draws sixty-four fresh bytes per conversation through `tls_seed`. Every gate that boots a networked guest now attaches `virtio-rng`; the VirtualBox gate lists `ENTROPY INVARIANTS HOLD` as skipped by name; the VMware package boots without one and its console says so.
- **Proof (`entropy=6`, all three CPUs, mmio and PCI):** a 64-byte request filled completely; two draws differ, neither refused; a page-sized draw shows at least 200 of 256 byte values; the DMA gate refuses an unregistered address; no device seeds no key; two seeds derive two different scalars, neither zero. Conformance contract **341 -> 347**. **Lethe stage N2 is delivered without a caveat.**
- **ADR-154, from the runner's red gates.** The live-desktop and comparative-bench jobs stayed red through re-runs with a console that never printed its prompt. Locally the same gate showed the panic: `memory allocation of 536576 bytes failed` — the console's RAM disk found the 12 MiB bump heap (ADR-063: never frees) already spent after every suite plus the desktop; the handshake suite's three 18 KB handshakes (now one, restarted) tipped it. All three heaps are now 16 MiB (`HEAP_SIZE` in the two linker scripts, the static region on x86-64), and the margin is printed on every boot: `[boot] heap: N B used, M B free after every suite` and `[console] heap: N B used, M B free`. aarch64 reports ~4.3 MB free after every suite and ~4.5 MB at the console; RISC-V ~5.4 MB.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, desktop-e2e-dt PASS (both targets), conformance PASS (347 on all three), quality-gate PASS, doc gates PASS, tls-e2e PASS with the device attached**.

### 2026-09-22 — the kernel speaks TLS (ADR-151) and a VMDK normalizer that keeps its length (ADR-152)

- **The join.** `kernel-core/src/tlsclient.rs`: one bounded pump opens the connection, sends the ClientHello as a plaintext record, routes every record to the layer it belongs to, splits coalesced handshake messages and reassembles split ones, completes the handshake, sends the client's Finished under the handshake keys, switches to the application keys, and only then sends the request. It refuses by name: an encrypted record before keys, application data before Finished, a fatal alert (by description), a post-handshake message it does not process, an oversized record. The compatibility ChangeCipherSpec is dropped unread.
- **Allocation, once.** `TlsPump` (workspace + record layer) and `Handshake::rebind` let one set of buffers serve every conversation. The suite's first draft built them per conversation and the desktop booting after it hit `memory allocation of 2600 bytes failed` — the ADR-063 trap, met again and closed.
- **The operator states whom to trust.** `tls ADDR PORT NAME PIN TEXT`: the DNS name and the root's Ed25519 public key as 64 hex digits, typed by the person; a pin that is not exactly a 32-byte key is refused by usage before a byte reaches a wire. The time is the platform's clock (ADR-148). Each target's console keeps ONE pump and handshake in `netstatic.rs`, built on the first command and rebound after.
- **Proof, boot (`tlsclient=8`):** over a link double with a stand-in TLS server whose CertificateVerify is the independently signed fixture: the whole conversation completes and decrypts; a peer that cannot prove its key gets nothing protected; a failed tag is fatal; data before Finished is refused; a deaf peer costs the budget; an alert names itself; CCS is skipped; an oversized answer is truncated and said so.
- **Proof, live (`scripts/tls-e2e.sh`, a CI gate):** the aarch64 and RISC-V guests dial Python's `ssl` (OpenSSL) serving the fixture leaf on the runner's loopback. Right pin: `peer verified as aletheia.test under the pin`, the peer logs `TLSv1.3` and the request received in the clear only on its side, the protected answer returns on the serial line. Wrong pin (one digit off): refused by name before a byte of the request leaves the guest, and the peer logs a handshake the client refused. Dead port: refused by name. `console=47`. Conformance contract **332 -> 341**.
- **Named gap: entropy.** The ephemeral X25519 key and client random are SHA-256 of timer readings; this kernel has no entropy device. Adequate for a gate on a private network, for nothing else; the next rung is virtio-rng / `RNDR` / `RDRAND`. Lethe stage N2 is delivered with this caveat stated in `docs/LETHE-INTEGRATION.md`.
- **ADR-152, from the runner's own logs:** the VMDK CID normalizer spliced the whole file around the match; when qemu-img's random CID had seven digits (one time in sixteen) the file grew by one byte, every grain moved, QEMU read garbage, OVMF fell through to PXE and the packaged selftest boot hung to its watchdog — and two builds of one commit disagreed about a VMDK digest at the same rate. It now rewrites inside the descriptor region the sparse header declares (length unchanged), `--self-test` proves a 7- and an 8-digit CID normalize to identical bytes, and the packager runs `qemu-img compare` against each raw image and verifies its manifest before zipping.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (341 on all three), quality-gate PASS, doc gates PASS, tls-e2e PASS, release-vmware PASS, reproducible-release PASS**.
- **Still open on the runner:** the live-desktop gate once did not reach its prompt inside 240 s; not explained by ADR-150 or ADR-152, watched.

### 2026-09-22 — a completion budget in time, not in looks (ADR-150)

- Two consecutive aarch64 boot-gate failures on the GitHub runner — `[persist] PERSISTENT MEDIUM FAILED: Fs(Storage(Device))`, then `fs: two objects never share a data block` — each passing on re-run, each impossible to reproduce locally. One fault: `virtioblk::submit` waited for a completion by polling `used.idx` fifty million times. A spin count measures how fast THIS CPU looks, not how long the device has had; under TCG on a loaded runner a healthy disk was refused as dead.
- **`VirtioHal::now_ns()`** — a monotonic clock from each target's existing counter — and **the wait is bounded on it**: `SUBMIT_BUDGET_NS` is twenty seconds, so only a device that will never answer exhausts it and a late answer is a slow device, not a dead one. The VT-d and SMMUv3 probe suites, which deliberately provoke lost completions, set `PROBE_BUDGET_NS` (half a second) per kick.
- `virtq::poll_used_bounded` keeps its poll count on purpose: a caller waiting for a packet or a keypress is waiting for an event that may never come and chooses how many times to ask; a block request the driver issued is owed an answer.
- Host proof (`kernel-core/tests/virtioblk.rs`): the stand-in's clock advances by a chosen step per look; a silent device is refused once the clock passes the budget, and with a clock that leaps past the budget on its first tick the refusal comes after a single look — a count of one could never be a budget.
- **CI diagnostics fixed alongside:** `scripts/reproducible-release.sh`'s drift report ended under `set -o pipefail` at its first `cmp` (exit 1 in a pipeline) and printed nothing but "DIFFERS" — twice on 2026-09-22; it now survives, prints both manifests and uses `od` (always present) for byte context. `scripts/release-vmware.sh` now verifies its manifest against the staged files before zipping and names the file that moved. The intermittent manifest drift itself (a VMDK digest, files otherwise identical) is still open; the next occurrence will be diagnosable.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (332 on all three), quality-gate PASS, doc gates PASS, reproducible-release PASS**.

### 2026-09-22 — the handshake completes (ADR-149)

- ADR-144's handshake stopped at the server's CertificateVerify by name. ADR-145 gave it the signature check, ADR-146 the reader, ADR-147 the decision, ADR-148 the time. This wave adds the last binding: the party whose certificate was accepted is the party speaking in THIS conversation.
- **The verifier names the key.** `PeerVerifier::verify` returns `Option<[u8; 32]>`; `RefuseAllPeers` returns `None` and stays the fail-closed default the suites keep.
- **CertificateVerify is checked under that key, over this transcript** (RFC 8446 §4.4.3: 64 spaces, the context string, a zero byte, the transcript hash through the Certificate). Wrong scheme -> `UnsupportedChoice`; wrong length -> `BadLength`; a signature that does not verify, or verifies over a different transcript -> `BadSignature`. Never a key the message carries.
- **The client's Finished exists** (`client_finished`), written only once the server's Finished has verified, and refused as out of order before.
- **Signed by someone else.** The suites' deterministic flight has a constant transcript hash; its CertificateVerify was produced by `scripts/tls-fixtures.py` (Python `cryptography` over OpenSSL) with the leaf's private key — a key this kernel does not have. The host test pins the hash and names the regeneration command if the ClientHello ever changes.
- `tlshandshake=12` on all three CPUs: a wrong scheme or a zero signature refused by name with no keys left behind; **under a pinned root the server's CertificateVerify and Finished verify, application keys exist, and the client's Finished is the transcript's**; the same valid signature over a transcript one byte different is refused. Host suite flips every bit of the signature and of the transcript hash. Conformance contract **330 -> 332** core behaviours.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (332 on all three), quality-gate PASS, doc gates PASS**.
- **Named as still open:** carrying this handshake over ADR-143's records and ADR-140's TCP to a LIVE TLS 1.3 server on the runner. Until that gate exists, this kernel does not speak TLS.

### 2026-09-22 — the wall clock (ADR-148)

- ADR-147's `PinnedRoot` takes the time as an argument and refuses zero, because this kernel had no clock. A TLS client that cannot tell what day it is cannot judge a validity window; this wave gives every target one.
- `kernel-core/src/clock.rs` is the contract: `WallClock::read_utc` returns seconds since the epoch or a named refusal (`Absent`, `Unsettled`, `Implausible`). **A reading is plausible or it is a refusal**: only `[2026-01-01, 2100-01-01)` is a time; a clock that says 1970 is the absence of a clock reporting itself as the epoch.
- **The device is checked before it is believed.** aarch64 (`kernel/src/rtc.rs`) reads the PL031's PrimeCell identification registers and trusts the data register only once the page has answered as a PL031. x86-64 (`kernel-x86_64/src/rtc.rs`) waits for the CMOS update flag, takes every field twice and accepts only two identical snapshots, decodes BCD/binary and 12/24-hour form as Status B declares, and range-checks the civil fields so a month of 13 is refused rather than wrapped. RISC-V (`kernel-riscv64/src/rtc.rs`) reads the goldfish count LOW-then-HIGH, the order that latches a consistent value.
- **One conversion, shared.** ADR-146's days-from-civil algorithm moves into `clock.rs`, gains its inverse, and is the only date arithmetic in the tree. `verifier_at(clock, root)` is the one door from a clock to a `PinnedRoot`; a clock that refuses builds no verifier.
- New boot family `clock=7` on all three CPUs, each against its own device, including **the platform's own time builds a verifier that accepts the pinned fixture** — the first certificate this kernel judges at a time it read itself. Each kernel prints its reading (`[clock] platform time: 2026-09-22T09:54:06Z ...`). Host suite runs the same contract against the host's clock and round-trips every day of the 2000–2100 century. Conformance contract **323 -> 330** core behaviours. Unsafe inventory +1 per target (one register seam each).
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (330 on all three), quality-gate PASS, doc gates PASS**.
- **Named as still open:** the CertificateVerify check over the transcript and the client's own Finished. Until they land, this kernel cannot speak TLS.

### 2026-09-22 — the pinned verifier (ADR-147)

- ADR-145 and ADR-146 built the two mechanisms a verifier needs — checking a signature and reading a certificate — but not the decision: whom to trust, when, and for which name. This wave takes the decision.
- `kernel-core/src/trust.rs` — `PinnedRoot`, the first `PeerVerifier` that can say yes. It says yes to exactly one shape: a leaf signed **directly** by one pinned Ed25519 root, speaking for the expected name, inside its validity window at a time the caller supplies.
- **A pin, not a store.** One party allowed to speak for the names this client will dial, rather than a list of parties allowed to speak for every name. There is no chain to walk, so there is no path building, no name constraints, no intermediate handling and no chain-walking bug. Certificates after the leaf are framed (a lying length is refused) and never read.
- **The clock is an argument, and zero is a refusal.** `PinnedRoot::new(root, now)` refuses a time of zero or less by name. Read as the epoch it would find every certificate not yet valid; read as "skip the check" it would accept every expired one. When the platform grows a clock it hands a real time here rather than changing this code.
- **The signature is checked first.** The validity window and the names are consulted only once the pinned root has been shown to have signed them; a forged leaf is `NotSignedByRoot`, never `WrongName`.
- The TLS 1.3 `Certificate` message is framed to its last byte: a request context this client never sent, a list length that lies in either direction, a zero-length certificate, an extensions length past the end, more than four entries — each a named refusal.
- New boot family `trust=9` on all three CPUs, against a **real root-issued Ed25519 leaf** produced by OpenSSL. `tlshandshake=10`: with a pinned root and a chain it signed, the handshake now passes the server's Certificate and reaches CertificateVerify, where it **still stops by name** with no application keys — the rung seen moving, the ADR-144 negative kept where it now belongs. Host suite (`kernel-core/tests/trust.rs`) flips every bit of the leaf, one at a time, and every one is refused. Conformance contract **313 -> 323** core behaviours.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (323 on all three), quality-gate PASS, doc gates PASS**.
- **Named as still open:** checking CertificateVerify over the transcript with the key this verifier returns, and a platform clock. Until both land, this kernel cannot speak TLS.

### 2026-09-18 — the certificate reader (ADR-146)

- A verifier needs three things: a way to check a signature (ADR-145), a way to read a certificate, and something to trust. This wave takes the reader — the part where TLS clients historically get compromised, always in the same shape: a parser that reads what a length claims instead of refusing what the buffer cannot hold.
- `kernel-core/src/x509.rs` is a DER reader with a bounded nesting depth and a named refusal for every malformed shape. It returns the `tbsCertificate` bytes **as they appeared**: a re-encoded tbs is a different document, and verifying over it would verify nothing.
- **DER's length encoding is enforced**, not tolerated: indefinite lengths (legal in BER) and non-minimal long forms are refused, because those are how two parsers are made to see different documents.
- **A wildcard covers exactly one label.** `*.a.test` matches `b.a.test` and never `c.b.a.test` — the rule that keeps one compromised host from speaking for a subtree. **A time that cannot be read is a refusal**, never a zero that would make a certificate valid from the epoch.
- Deliberately not read: RSA and ECDSA keys, the full distinguished-name grammar, path-length constraints, CRL and OCSP pointers, every extension but SAN. Each is attacker-reachable surface, and none answers "is this the key that signed, and is that name this host". A certificate carrying something else is refused by name rather than half-understood.
- New boot family `x509=9` on all three CPUs, against a **real OpenSSL-issued certificate** (parsing something this kernel generated would prove only self-agreement): it parses to key, tbs and signature; its own signature verifies over the tbs bytes the reader returns; the validity window reads as the seconds it means; **every truncation** is refused, prefix by prefix. Conformance contract **304 -> 313** core behaviours.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (313 on all three), quality-gate PASS, doc gates PASS**.
- **Named as still open:** a trust root and a clock for validity windows. Until both land, `RefuseAllPeers` stays and this kernel cannot speak TLS.

### 2026-09-18 — SHA-512 and Ed25519 verification (ADR-145)

- ADR-144's handshake refuses every peer because `PeerVerifier` has no permissive implementation. A real one needs a way to check a signature, a way to parse a certificate, and a trust root. This wave takes the first — the part with published vectors and an independent implementation to check against.
- `kernel-core/src/sha512.rs` is FIPS 180-4 written as the specification reads (Ed25519 is defined over SHA-512, and a signature verified with the wrong hash is not verified). `kernel-core/src/ed25519.rs` is **verification only**: a client checks signatures and never makes them, so there is no private-key path in this kernel to leak.
- The curve arithmetic **reuses X25519's field** rather than copying it: two carry chains are two places for a carry bug, and only one of them would have published vectors pointed at it.
- **The cofactored equation, on purpose.** RFC 8032 §5.1.7 permits `[8S]B = [8]R + [8k]A`; using it means accepting exactly what batch verifiers accept (so this kernel cannot reject a chain everyone else takes) and letting `k` stay the full 512-bit hash, which removes a hundred lines of scalar reduction that have **no published vectors of their own**. What is not relaxed: `S` must be strictly below the group order, because accepting `S + L` accepts a second signature for one message.
- New boot families `sha512=5` and `ed25519=8` on all three CPUs; conformance contract **291 -> 304** core behaviours.
- **Independent agreement on the host:** three signatures made by OpenSSL over keys and messages this kernel never saw, all verifying; every cross-pairing of key, message and signature refused; every single bit of a signature and of a message swept, each required to break verification.
- A vector chosen carefully rather than conveniently: the suite's "not a point" encoding is `y = 2`, checked in advance to be a non-residue. Most random 32-byte encodings **are** valid points, so a test that fills bytes with `0xff` and expects a refusal proves nothing.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (304 on all three), quality-gate PASS, doc gates PASS**.
- **Named as still open:** X.509 parsing, a clock for validity windows, name checking, and a trust root — until those land, `RefuseAllPeers` stays and this kernel cannot speak TLS.

### 2026-09-18 — the TLS 1.3 handshake, built so it cannot be used insecurely (ADR-144)

- The handshake drives the three rungs before it: ClientHello out, ServerHello in, keys derived from the transcript, the server's flight checked, Finished exchanged. It is also the rung where a partial implementation is **dangerous** rather than merely incomplete: a handshake that completes without checking who it is talking to looks encrypted and protects nothing, and the missing step produces no error, no warning and no visible difference.
- This kernel has no X.509 parser, no signature verification and no trust root. So certificate verification is a **constructor argument** (`PeerVerifier`), the only implementation in the tree is `RefuseAllPeers`, and every handshake stops at the server's `Certificate` with `PeerUnverified`. `application_keys()` returns `None` on every path — proved as a NEGATIVE both in the boot suite and in a host test that walks every message type from every stage.
- When a real verifier arrives it is an **addition**, not the removal of a guard someone has to remember. That is the difference between a fail-closed default and a documented caution.
- The offer is exactly what this client can honour: one cipher suite (ChaCha20-Poly1305), one group (x25519), one signature scheme (Ed25519), one key share. Advertising more invites a server to choose something the client must then refuse.
- **RFC 8446 §4.1.3's downgrade sentinels are checked.** A client that ignores them can be talked down to TLS 1.2 by anyone in the path, and everything above would still look like it worked.
- Every parse refuses rather than reads (a lying length, a version that is not TLS 1.3, an unoffered suite or group, a malformed key share, a message out of order); the transcript binds the keys to every byte of what was said; Finished is compared in constant time, because a byte-by-byte early exit lets a peer learn the expected value one byte at a time.
- New boot family `tlshandshake=9` on all three CPUs; conformance contract **282 -> 291** core behaviours.
- **A trap this wave hit and closed, again:** the first version allocated an 80 KB workspace per handshake and the suite built ten, which exhausted the aarch64 kernel's heap exactly as ADR-137's file-panel suite once did. The workspace is now 18 KB and `restart` reuses it, so the suite allocates one.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (291 on all three), quality-gate PASS, doc gates PASS**.
- **Named as still open:** X.509 parsing, signature verification, a trust root and name checking — the verifier itself. Until it lands this kernel cannot speak TLS.

### 2026-09-18 — the TLS 1.3 record layer (ADR-143)

- A record layer is small — a five-byte header, an AEAD, a counter — and it is the part of TLS where the failures do not announce themselves. A sequence that does not advance reuses a nonce (and two records can then be XORed together by anyone watching); an unauthenticated header lets an attacker rewrite a length in flight; a content type read from the outer header lets a peer claim a record is anything; a failed tag returned softly gives an attacker one guess per record, forever.
- `kernel-core/src/tlsrecord.rs` makes each of those an invariant: the header is the associated data, the real content type is the last non-zero byte of the decrypted inner plaintext (the outer byte always says `application_data`, which is what keeps the handshake's stage off the wire), padding is inside the AEAD, a failed tag is **fatal**, the sequence is refused rather than wrapped, and `rekey` resets the sequence only because the key changes with it.
- **One allocation, at construction** (a 33 KB workspace); none per record, because the record rate is the peer's to choose and this heap never frees. `reset` reuses the workspace — which is also what keeps the boot suite to two layers instead of twenty-six, the same trap ADR-137's file-panel suite hit.
- `kernel-core/src/crypto.rs` gained allocation-free AEAD entry points (`aead_seal_into`, `aead_open_into`, `aead_scratch_len`) over caller-owned buffers; the `Vec`-returning versions remain for callers off the hot path.
- New boot family `tlsrecord=9` on all three CPUs; conformance contract **273 -> 282** core behaviours.
- **Interoperability, both directions, on the host:** a record produced by OpenSSL over ADR-141's key schedule opens here byte for byte, and sealing the same content here produces exactly the same record. A layer that frames, pads or nonces differently from the specification is perfectly self-consistent and cannot talk to anything. The host tests also run a full-size 2^14 record, two thousand records with no repeated ciphertext and no lost ordering, and a sweep of **every single bit** of a record requiring each one to be authenticated.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (282 on all three), quality-gate PASS, doc gates PASS**.
- **Named as still open:** no handshake state machine (ClientHello through Finished, with the transcript hash), no certificate parsing, no signature verification, no trust root — this kernel cannot speak TLS, and the integration page says so.

### 2026-09-18 — X25519, the key exchange (ADR-142)

- ADR-141 built the schedule that turns a shared secret into traffic keys and left the shared secret undefined. `kernel-core/src/x25519.rs` is RFC 7748's Montgomery ladder over GF(2^255-19), field elements as five 51-bit limbs so every product fits a `u128` and every sum fits a `u64`.
- **The properties are stated rather than implied**, because the ones easy to lose are the ones a reader cannot see: fixed 255 iterations whatever the scalar, a conditional swap that is a mask rather than an `if`, a fixed inversion chain rather than a loop over exponent bits, no allocation, clamping inside the function (a caller who forgets is not a caller who gets a different answer), and the peer's high bit masked as the RFC requires.
- **The refusal is the point.** `x25519` returns a `Result`, and an all-zero shared secret is `SmallOrder`. RFC 8446 §7.4.2 requires aborting: the all-zero output happens when the peer sends a point of small order, which is a cheap remote way to make both sides agree on a key the attacker already knows. An implementation that returns those zeros has handed its caller a key that works and protects nothing. The zero test is constant-time — branching on the secret would leak which peers are hostile, and the answer is a refusal either way.
- New boot family `x25519=7` on all three CPUs: RFC 7748 §6.1's published pairs in both directions, §5.2's scalar-multiplication vector, the small-order refusal, clamping, the masked high bit, and sensitivity. Conformance contract **266 -> 273** core behaviours.
- **Cross-implementation agreement on the host** (`kernel-core/tests/x25519.rs`): public keys and shared secrets for four key pairs taken from OpenSSL through Python's `cryptography`, **all seven** published small-order points refused by name, and RFC 7748's iterated ladder run **a thousand rounds**, matching at round 1 and round 1000. An error anywhere in the field arithmetic diverges under iteration and never comes back, which makes that one test worth more than any number of single-shot vectors.
- **A defect the vectors caught immediately:** the ladder constant was written 121666 rather than a24 = (A-2)/4 = 121665. Every vector failed at once. That is why the published vectors are in the boot suite rather than in a comment.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (273 on all three), quality-gate PASS, doc gates PASS**.
- **Named as still open:** no record layer over the AEAD, no handshake state machine, no certificate parsing or signature verification, no trust root — this kernel cannot speak TLS, and the integration page says so.

### 2026-09-18 — the TLS 1.3 key schedule (ADR-141)

- With stage N1 delivered, `docs/LETHE-INTEGRATION.md` names TLS 1.3 as the next blocker. A TLS client decomposes into a key schedule, a key exchange, a record layer, a handshake state machine and certificate verification; this wave takes the first, because it is the part where a mistake is **invisible**. A wrong length fails a handshake loudly. A wrong order derives a key from zeros that looks exactly like a correct one.
- `kernel-core/src/hkdf.rs` is therefore a **state machine with named refusals**: Early -> Handshake -> Master, each stage's secrets existing only there, every out-of-order derivation counted. It is built entirely on primitives this kernel already proves at boot (SHA-256, HMAC-SHA-256 — ADR-069); nothing new is invented at the bottom, and nothing allocates.
- **Bounds that are refusals, not comments:** HKDF's 255-block limit is enforced rather than reached by a wrapping counter (which would repeat key material); a label or context too long for `opaque label<7..255>` is refused rather than truncated; the per-record nonce is a function, because a nonce reused across two records under one key destroys the AEAD entirely.
- `write_hkdf_label` is **exposed rather than hidden**. That encoding is the domain separation between TLS and everything else that expands a secret, and the only way to know which bytes this kernel writes is to be able to look at them.
- New boot family `hkdf=9` on all three CPUs: RFC 5869's published vectors including the empty-salt case TLS starts from, RFC 8446's exact label bytes, the block bound, the over-long label refusal, the schedule's ordering, the distinctness of every derived secret, traffic keys plus record nonce, and determinism with one-bit sensitivity. Conformance contract **257 -> 266** core behaviours.
- **Cross-implementation agreement** (`kernel-core/tests/hkdf.rs`): the traffic keys and the full client/server handshake and application secrets are pinned against values produced by an INDEPENDENT HKDF written from the RFCs in Python. A key schedule that agrees only with itself is invisible to any test it writes about itself.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (266 on all three), quality-gate PASS, doc gates PASS**.
- **Named as still open:** no key exchange (X25519), no record layer over the AEAD, no handshake state machine, no certificate parsing or signature verification, and no trust root — so this kernel cannot speak TLS, and the integration page says so rather than counting a key schedule as a client.

### 2026-09-17 — the first live TCP conversation (ADR-140)

- After ADR-138 and ADR-139 this kernel had proved a transport and a join, and had still never opened a socket. It also had a plain defect in the network bring-up: `net_suite` **consumed** the device, so the kernel proved its network and then had none.
- `net_suite` now hands the device back, each target keeps it in `netstatic.rs` (one static, written once at boot, read only by the console's own thread between keystrokes — the desktop singleton's posture, for the same reason), and the console gained `tcp ADDR PORT TEXT` through a new defaulted `ShellHost::tcp_fetch`. A machine with no NIC keeps the default, which is a **named refusal** rather than a zero-length answer that would read as a silent peer.
- **Every bound is this machine's, not the peer's:** the local port walks upward per connection, the initial sequence number is drawn from the clock (it must be unpredictable on a real network), the retransmission timeout is a fifth of a second, the poll budget is fixed, and the reply buffer is 512 bytes. A peer can make this slow; it cannot make it unbounded. A non-text answer is named rather than executed — a peer's answer is the least trustworthy input this machine has.
- **`scripts/tcp-e2e.sh` is the proof, and it does not mock the peer.** It starts a real socket server on the host loopback; QEMU's user network maps `10.0.2.2` to that host. A scripted operator types `tcp 10.0.2.2 1 nobody-listens-here` (which must be refused BY NAME, not by a hang) and then dials the live peer. Three separate things are asserted: the console printed an answer, the answer carries a prefix **the peer added** (so a console echoing its own input cannot pass), and the peer's own transcript shows the request arriving. Serial in, TCP out, TCP in, serial out. Both device-tree targets, and the job runs in CI.
- `tcp` is classified **destructive** for hosted approval (`aletheia/src/console_ops.rs`). Nothing on the medium changes; the classification is still right, because the command is outward facing.
- 2 new console invariants (`console=46`) on all three CPUs: an address that is not a dotted quad is refused rather than guessed at, and a bad port is refused by usage while a missing network is refused by name.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS, tcp-e2e PASS on both DT targets, console-e2e PASS, quality-gate PASS, doc gates PASS**.
- **Named as still open:** no TLS, no HTTP, no DNS (the operator types an address), one connection at a time, no listening socket, and the live gate covers the two device-tree targets while x86-64 runs the identical code path.

### 2026-09-17 — where TCP meets the link (ADR-139)

- ADR-138 left the transport with nothing to carry it. The obvious place for the carrying is the driver, and that is the wrong place: a driver that knows about handshakes cannot be reviewed as a driver, and a state machine that can only be exercised through hardware is proved on one machine and hoped for on the others.
- `kernel-core/src/tcpnet.rs` names what a TCP client actually needs from a network — `send_ipv4`, `recv_ipv4`, `local_ip` — as the `Ipv4Link` trait, and carries one request/response conversation over it: open, send the request once the handshake allows it, collect the reply until the peer closes, then close.
- **Every loop is bounded.** `exchange` takes a budget of poll turns and a clock closure. When the budget is spent it says `BudgetSpent` rather than waiting on a peer's decision; a caller that wants to wait longer asks for more turns instead of getting an unbounded wait by accident. Bytes already received are returned rather than converted into a failure by an expiring budget.
- **The reply buffer is the caller's bound, not the peer's.** A reply larger than the buffer is truncated and nothing is written past it, asserted with a guard pattern because that is the shape of the classic remote overflow.
- `virtionet.rs` gains exactly two public methods (`send_ipv4_to`, `recv_ipv4_into`) and keeps no opinion about sequence numbers.
- New boot family `tcpnet=3` on all three CPUs, proved over a scripted link (a peer that echoes, a peer that is deaf, a peer that says more than the buffer holds) rather than a device. Conformance contract **252 -> 255** core behaviours. Full local chain re-run: **build-all PASS, vm-e2e (aarch64/riscv/x86) PASS, conformance PASS (255 on all three), quality-gate PASS, doc gates PASS**.
- **Named as still open:** no live machine opens a socket — there is no console command and no boot-time conversation using the join, so the first real TCP conversation on this kernel is the next rung's work; and stages N2 through N6 of the Lethe integration remain not started.

### 2026-09-17 — TCP: the transport a browser needs, as a bounded state machine (ADR-138)

- `docs/LETHE-INTEGRATION.md` named TCP as **the blocker for everything below it** — stages N2 (TLS 1.3) through N6 (Lethe's policy contract adopted natively) all sit on a transport this tree did not have. This wave delivers it, and the page now says so rather than claiming more than that.
- **Two modules, split so neither needs the other to be provable.** `kernel-core/src/tcp.rs` is the wire: parsing that refuses rather than reads (a data offset that lies about the buffer, a checksum that does not verify over the pseudo-header, a zero port, an urgent pointer this stack has no channel for), building that writes both checksums correctly or writes nothing at all, and sequence arithmetic done as **wrapping differences** — `a < b` on `u32` is wrong exactly at the wrap, which is unreachable by casual testing and reachable by a peer. `kernel-core/src/tcpconn.rs` is the connection: RFC 793's client states, fixed buffers, a fixed retransmission timeout and a retransmission budget.
- **No device in the proof.** The connection is fed parsed segments and hands back bytes to transmit; it never touches virtio-net, so it holds on a machine with no NIC attached and a slow device can never be a stalled state machine. Same posture as the file panel owning no block device (ADR-137).
- **Four bounds, each a named refusal rather than a silent drop:** nothing is reassembled (an out-of-order segment is dropped and re-acknowledged, so the peer's retransmission is what makes progress); data with no room does NOT advance the acknowledgement, so the peer sends it again after the application reads; a peer that stops acknowledging is declared gone after the budget; and nothing is allocated after construction, measured against the platform's own heap watermark across two hundred segments in and out.
- New boot families `tcp=9` and `tcpconn=15` on all three CPUs. The suite drives **real bytes**: every step builds a segment with the builder, parses it with the parser, and hands the view to the connection, so a connection cannot pass while disagreeing with what is on the wire. Conformance contract **228 -> 252** core behaviours.
- Host tests (`kernel-core/tests/tcp.rs`) attack the same code from the other side: every single **bit** of a valid segment is flipped and must be refused; a scripted peer drops every third segment and every byte still arrives in order, with retransmits counted; a peer that stops acknowledging ends the connection inside its budget instead of spinning; and a full receive buffer defers data rather than losing it.
- **A defect the host tests found and closed:** a connection opened at tick zero had no "one timeout ago" to point at, so its first SYN waited a whole retransmission timeout. The handshake now carries an explicit `syn_due` fact rather than inferring urgency from a timer that has not started.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64) PASS, vm-e2e-riscv PASS, vm-e2e-x86 PASS, conformance PASS (252 behaviours on all three targets), quality-gate PASS, and the four doc gates PASS**.
- **Named as still open:** the connection is not attached to virtio-net, so no live machine opens a socket yet; there is no listening socket, no selective acknowledgement, no window scaling, no RTT estimation and no congestion control beyond the peer's advertised window; and stages N2 through N6 of the Lethe integration remain not started.

### 2026-09-17 — the file panel, and the namespace crossing that feeds it (ADR-137)

- The desktop can now show you your own files. `kernel-core/src/filepanel.rs` holds `FilePanel`: a bounded list of rows, a selection and a scroll window, with **no block device in it**. It allocates once, at construction, and reuses that row storage for every listing — on a heap that never frees (ADR-063) a per-refresh allocation is a leak, and a file panel refreshes whenever the disk changes. It is total: defined on an empty listing, on one longer than `ROW_CAP`, and on a name longer than `NAME_CAP`, with every truncation counted rather than silent.
- **The desktop never learns that a filesystem exists.** It owns the `files` window (`Alt+3`, the fourth taskbar button, a `files` menu item), turns presses and arrow keys into rows, and latches an activation as a **name** rather than an index — the listing can change between the click and the read, and reopening whatever now sits at row four is how a user loses the wrong file. The alternative (making `Desktop<H, T>` generic over `BlockDevice`) would have put directory reads on the compositor's tick, where a slow device is a frozen cursor.
- **The console feeds it**, because on a live machine the console is the only component holding both a mounted `Filesystem` and the device to read it with. `shell::run_loop_serviced` hands the namespace to `filepanel::service_panel` in two phases: `Settled` once per completed command line (one directory read the operator already paid for by pressing return) and `Idle` on every idle turn, which does **no device work at all** unless a row was activated — that check is a take of an `Option<[u8; 24]>` and allocates nothing.
- Opening a row prints the object the way `cat` would, bounded to 512 bytes, with every unprintable byte shown as a dot: a file panel must be safe to point at a binary, so bytes that would move the cursor or reprogram the terminal are shown rather than executed. A name that left the namespace between the click and the read is refused by name. When the hook prints, the loop re-issues the prompt.
- New boot family `filepanel=13` on all three CPUs, plus 2 new console invariants (`console=44`: a command line ends on return and on no other byte; the serviced loop settles once before the first prompt and once per completed line, never mid-line and never for the line that halts the machine). Conformance contract **213 -> 228** core behaviours on all three targets.
- **The end-to-end proof is live, not modelled.** `scripts/vinput-e2e.sh` now writes an object on the serial wire, checks it appears in the panel on the next settle (`files: N rows, M listings, K dropped` in the `input` readout), focuses the panel window with a real virtio-tablet click, opens the selected row with a real virtio-keyboard Enter, and waits for that object's bytes to come back on the serial wire. Serial in, GUI across, serial out.
- **A trap this wave hit and closed:** the first version of the suite built its own 512 KB RAM disk for each of the three crossing checks. On a heap that never frees, three of those exhausted the aarch64 kernel's heap and the console suite died in the allocator. `filepanel_suite` now takes the caller's scratch device, the way `console_suite` already did.
- Full local chain re-run: **build-all PASS, vm-e2e (aarch64) PASS, vm-e2e-riscv PASS, vm-e2e-x86 PASS (three boots, exit 33), desktop-e2e-dt PASS on both DT targets, console-e2e PASS on all three, keyboard-e2e PASS, vinput-e2e PASS (including the new file-panel section), conformance PASS (228 behaviours on all three targets), quality-gate PASS, and the four doc gates PASS**.
- **Named as still open:** the panel is fed only while the interactive console session is running, so a machine that never reaches the console shows an empty panel (which says so rather than inventing a listing); an opened object prints into the terminal rather than into a viewer window of its own; and the panel is read-only — there is no rename, delete or copy from the GUI.

### 2026-09-11 — Lethe: the upstream is pinned, and the honest scope is written down

- `docs/LETHE-INTEGRATION.md` states the position plainly: **Lethe's engine does not run on the Aletheia kernel, and this tree does not claim it does.** Lethe is C++ over the host OS web view (WKWebView / WebKitGTK / WebView2); Aletheia is `no_std` bare metal with no libc, no hosted process model, and — the decisive gap — **no TCP and no TLS**. The stack is virtio-net + ARP + DHCP + UDPv4; `grep -rn tcp kernel-core/src` returns nothing.
- What IS delivered is the tracking half: `third_party/lethe.pin` records the upstream remote, branch, commit and date Aletheia's integration surface is written against; `scripts/sync-lethe.sh` fetches upstream, shows what moved since the pin, and rewrites it (operator-run — it needs the network, so it is not a gate); `scripts/check-lethe-pin.sh` IS a CI gate and refuses a malformed pin, an abbreviated commit, an unfetchable remote, a future date, or a pin the integration doc does not describe. Pinned at upstream `main` `d105cd3f`, verified against the real remote.
- The page also stages what "built in" would actually require, in dependency order: TCP, then TLS 1.3, then a bounded HTTP/1.1 client, then a browser window as a managed desktop window, then a fail-closed content subset, and finally Lethe's SECURITY CONTRACT adopted natively as boot-proved invariants (HTTPS-first with plaintext refused, third-party tracker hosts refused, fixed low-entropy user agent, ephemeral-by-default site data). That last one is the sense in which Lethe can genuinely be built in to this kernel: not the binary, the contract. **None of those six stages is started**, and the page says so rather than implying progress.

### 2026-09-11 — the desktop shell persona (ADR-136)

- The desktop's layout convention is no longer four compiled-in constants. `kernel-core/src/persona.rs` is a pure, allocation-free, arch-neutral policy: `ShellPersona::{Aletheia, Windows, Macos, Gnome}` maps `ChromeMetrics` to a `ChromeLayout` carrying the panel edge, the panel's y origin, each cluster's x origin, and the title-bar control side. The desktop's painter and all three hit maps now read that one value.
- `Alt+P` cycles the persona. The change is a MOVE: the panel surface, its token, its grid and every managed window survive untouched, and nothing is allocated — required on a heap that never frees (ADR-063). The persona is presentation-only and never becomes window-manager authority.
- `ShellPersona::Aletheia` reproduces the historic packed layout exactly, so the default boot is visually unchanged and every GUI proof recorded before this wave keeps its meaning.
- **A live defect the new invariant exposed, and closed:** the application button was eighteen cells, so launcher + three buttons + four workspace buttons needed 720px on a 640px scanout. Workspace buttons 3 and 4 were painted past the right edge and were unclickable. The button is now fourteen cells (624px total) and invariant 2 asserts every affordance ends inside the scanout, under every persona.
- New boot family `persona=8` on all three CPUs; conformance contract 205 -> 213 core behaviours; `kernel-core` host tests 133 -> 155 unit tests. Full local chain re-run: **build-all PASS, vm-e2e (aarch64) PASS, vm-e2e-riscv PASS, vm-e2e-x86 PASS (three boots, exit 33), desktop-e2e-dt PASS on both DT targets, conformance PASS (213 behaviours on all three targets)**.
- **Named as still open:** `ControlSide` is declared and proved, but `wm`'s title-bar painter and hit map still place the controls on the trailing edge unconditionally — so the macOS persona differs from macOS in exactly that respect. There is also no way to persist a chosen persona across a reboot. Both are recorded in the gap register rather than implied away.
- **Repaired three gates that were already red on `main` before this wave:** the conformance contract still named a `textgrid` behaviour by its old wording ("the close box is painted…") after the invariant was renamed to cover all three title-bar controls; `docs/ASM-BOUNDARY.md` did not list the two `rdmsr`/`wrmsr` sites in `kernel-x86_64/src/hwpm.rs` and `docs/UNSAFE-AUDIT.md`'s counts had drifted (kernel-core 184 -> 194, kernel-x86_64 269 -> 305, reconciled against the tree with the deltas attributed); and `scripts/desktop-e2e-dt.sh` was executed by no CI job, which `check-ci-parity.sh` refuses — it now has its own workflow job.

### 2026-09-09 — x86 MSI-X watchdog cadence optimization

- With both live virtio-input functions on MSI-X, reduced the fallback PIT desktop watchdog from **100 Hz to 60 Hz**. The watchdog is now aligned to a 60 Hz display cadence while device activity wakes the foreground pump immediately through MSI-X; this removes 40% of periodic watchdog interrupts without adding input-wake latency.
- Updated the interactive-input E2E assertion to pin the new 60 Hz contract. `scripts/vinput-e2e.sh` completed the real keyboard + tablet + GPU workflow with **all checks PASS**, including live MSI-X wake samples and the 60 Hz watchdog marker.
- Rebuilt the complete repository matrix after the change: **host tests PASS, kernel-core 133 unit + all integration/bench suites PASS, aarch64 build PASS, RISC-V build PASS, x86-64 release build PASS**. The full `REQUIRE_X86=1 REQUIRE_DESKTOP=1 bash scripts/e2e-all.sh` gate remained **PASS**, including x86 three-boot persistence/rootless proof and live GUI E2E on aarch64/RISC-V.
- Fresh same-host/same-QEMU comparative measurement (`BOOT_SAMPLES=3`, `WORKLOAD_OPS=20`) recorded Aletheia **3067 ms boot, 4.2% idle CPU, 62 ms total typed workload** versus Linux **2062 ms, 3.5%, 542 ms**. No overall speed winner is claimed; TCG and the boot-path asymmetry remain material. The interactive MSI-X E2E is the authoritative verification of the new watchdog path.
