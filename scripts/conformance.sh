#!/usr/bin/env bash
# Cross-architecture conformance gate (GAPS2 Issue #2).
#
# The biggest systemic risk once a feature exists on all three CPU targets is *silent behavioral
# divergence* — the security boundary differing by architecture. This gate asserts that every target
# proves the SAME core SEMANTIC contract, booting each and checking that each named behavior appears
# in that target's live invariant log.
#
# It is spec'd on NAMED BEHAVIORS, not identical invariant COUNTS: architectures legitimately differ
# (e.g. x86-64 proves 13 virtual-memory invariants where aarch64/RISC-V prove 21, because long mode
# cannot do the MMU-off→on flip — an honest arch difference, not a regression). Such per-arch invariants
# are EXTENSIONS, reported informationally, never conformance failures. Only the core contract below is
# required of all three.
#
# Exit 0 iff every core behavior is proved by every target.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

# The CORE CONTRACT: arch-neutral substrings (no el0/u-mode/ring3 privilege term, no TTBR0/satp/PML4
# address-space term, no svc/ecall/int-0x80 trap term) that each target's boot log MUST contain. These
# are the capability-secure user-mode + IPC semantics every Aletheia backend must reproduce identically.
CONTRACT=(
  "capability-secure IPC — message delivered kernel-mediated across distinct address spaces"
  "shared-memory grant is capability-gated"
  "grant-table maps one frame into two distinct"
  "a successful grant revoke gates the unmap"
  "recv on an empty endpoint BLOCKS the receiver"
  "a send WAKES the blocked receiver"
  "the woken receiver RESUMES past its"
  "scheduler dispatches boosted LOW over Ready MEDIUM"
  # Mapping-API admission check (ALET-P1-001, REQ-MM-001). Worded identically on every target on
  # purpose: these are the refusals that must NOT differ by architecture, since a target that
  # accepts an address the others refuse is a security boundary that varies by CPU.
  "mapping an unaligned VA is refused"
  "mapping an unaligned PA is refused"
  "mapping a PA outside the frame-allocator window is refused"
  "mapping the null page is refused"
  # Frame-ownership model (ALET-P1-003, REQ-MM-002, ADR-030). The physical-memory twin of the
  # rules above: a double free hands ONE page to two owners, and freeing a frame you do not hold
  # takes a live page from whoever does. Every target must refuse both, in the same words — an
  # architecture where a double free is accepted is a different memory-safety boundary.
  "double free is refused (would hand one page to two owners)"
  "freeing another owner's frame is refused (fail-closed)"
  "freeing a never-allocated frame is refused"
  "a freed frame has no owner"
  "ownership table and free list agree on the free count"
  # Erase on free (ALET-P2-026, REQ-MM-005, ADR-033). Ownership stops two owners holding one frame
  # at the same TIME; this is what stops the next owner READING the last one's bytes. A target that
  # hands back a dirty frame is a cross-task information leak, whatever its CPU.
  "a reused frame carries NO bytes of its previous owner (erased on free)"
  "the next allocation reuses the just-freed frame (LIFO)"
  # Page-table reclamation (ALET-P1-002, REQ-MM-003, ADR-031). The level COUNT differs honestly by
  # architecture (3-level aarch64/Sv39 vs 4-level x86-64), so the contract names the behavior, not
  # the number: a sibling mapping must protect the tables, an emptied chain must come back to the
  # allocator, the root must survive, and the address space must still work afterwards.
  "unmapping one of two pages in a leaf table reclaims NO table (sibling still mapped)"
  "no table frame was returned while the leaf table was still in use"
  "the reclaimed table frames came back to the allocator"
  "neither VA resolves after reclamation"
  "the address space rebuilds the reclaimed chain (root intact, frames reusable)"
  # Address-space destruction (ALET-P1-004, REQ-MM-004, ADR-032). A dying space must give back
  # everything it owned and nothing else, and no target may allow the running kernel to destroy the
  # space it is executing in.
  "destroying the ACTIVE address space is refused (the kernel is running in it)"
  "teardown freed exactly the pages the space owned"
  "every table in the tree was one this space owned"
  "destroying the space returned every frame it held, including its root"
  "the surviving address space is intact after the teardown"
  # W^X and attribute validation (ALET-P1-007/008, REQ-MM-006, ADR-034). Every target must refuse a
  # writable+executable mapping and must be able to audit a live tree and find none among the pages
  # its own APIs created. The third rule (a user page that is kernel-executable) is expressible on
  # aarch64 (PXN) and x86-64 (SMEP) but NOT on RISC-V, whose single X bit is qualified by PTE_U — an
  # honest architectural difference, so it is not part of the shared contract.
  "wx: mapping a writable+executable page is refused (W^X)"
  "wx: a legal non-executable writable mapping still succeeds"
  "wx: the attribute audit actually walked the live address space"
  "wx: NO dynamically mapped page in the live tree is writable+executable"
  # The kernel image is not remappable through the mapping APIs (REQ-MM-006, ALET-P2-032). Every
  # target that splits its image into 4 KiB pages to make text read-only also removes the block/huge
  # descriptor that had made those addresses undescendable — so all three must refuse the span
  # explicitly, and since the refusal now lives once in `kernel_core::vmaddr` rather than per target,
  # this pair is what proves each one declared its span rather than merely owning the code.
  "wx: mapping over the split kernel image is refused (text still maps to itself)"
  "wx: unmapping the split kernel image is refused (text still read-only + executable)"
  # Addresses that must be dead in EVERY space (REQ-MM-007/008, ALET-P2-033). The guard page and VA 0
  # were proved only of the map each kernel built for itself; a per-process root is a different tree,
  # and a user space that can reach an address the kernel's own map deliberately cannot is the guard
  # inverted. Worded identically on all three because "which addresses are unreachable" is precisely
  # the kind of boundary that must not vary by CPU.
  "dead: this map has both dead pages absent, and the declaration names exactly two"
  "dead: an empty declaration is refused, not reported clean (the audit cannot pass vacuously)"
  "dead: a DERIVED per-process space has both dead pages absent (walked, not assumed)"
  "dead: unprivileged code cannot reach VA 0 or the kernel stack guard through its own root"
  # The authority lattice and capability lifetime (REQ-CAP-007/008, ADR-048). What "narrower" means
  # and what survives a reboot are the two halves of one question, and neither may vary by CPU: a
  # target that accepts a delegation the others refuse has a different authority boundary, and a
  # target that resurrects a revoked capability across a restart has no revocation at all.
  "delegation: a child pattern reaching past its parent is denied"
  "delegation: a legal two-step narrowing still authorizes at the leaf"
  "capstore: a revoked capability is still revoked after the reboot"
  "capstore: the revocation cascade is re-derived, not trusted from the image"
  "capstore: loading under an earlier clock is refused (expiry would be undone)"
  "capstore: a child widened in the image is refused (attenuation re-checked on load)"
  "capstore: an image whose counter could re-mint a stored id is refused"
  "capstore: every single-bit corruption of the image is refused"
  "capstore: an authenticated image still authorizes with its trusted key"
  "capstore: an authenticated image rejects a wrong key before load"
  "capstore: an authenticated image rejects tamper before load"
  # The IOMMU contract (ALET-P1-018, ADR-071): device-visible memory enforced by
  # TRANSLATION. Per-device address spaces, deny-by-default with named faults, and
  # kernel-image protection are the same contract on every CPU - a target whose
  # IOMMU model let one device see another's windows would be a different machine.
  "iommu: a mapped window translates each page to its own physical page"
  "iommu: an unmapped page of an attached device faults by name"
  "iommu: one device's windows do not exist for another"
  "iommu: the kernel image is refused as IOVA and as physical target"
  "iommu: an overlapping IOVA window is a named refusal"
  "iommu: unmapping ends access immediately"
  "iommu: a read-only page refuses stores under its own name"
  # Custody crosses the platform boundary (ALET-P1-034, ADR-072): the SAME delivery semantics
  # must hold over fw_cfg ioports (x86-64) and fw_cfg MMIO (aarch64/RISC-V) — the refusals are
  # the security boundary, so they are worded identically on purpose.
  "platform custody: the firmware-delivered root opens the vault"
  "platform custody: the sealed registry refuses a foreign root"
  "platform custody: rolled-back custody is refused by name against the witness"
  "platform custody: an undelivered root refuses fail-closed by name"
  # What a scancode MEANS (REQ-CON-003, ADR-049). The DEVICE is x86-64's alone — the QEMU `virt`
  # machine has no PS/2 controller — but the decoder is arch-independent and its output alphabet is
  # the console's shared contract. A target that decoded a byte the line editor refuses would be a
  # way to feed the editor something it has no rule for, from a device someone else is holding.
  "keymap: a press types once and its release types nothing"
  "keymap: shift is held state and ends at its own release"
  "keymap: caps affects letters only, and shift cancels it"
  "keymap: a Ctrl chord is delivered only when the editor has a rule for it"
  "keymap: an extended prefix consumes exactly one code and cannot be re-armed forever"
  "keymap: Enter is a carriage return and Backspace is 0x08"
  "keymap: no scancode in any modifier state emits a byte the console refuses"
  "keymap: the navigation keys emit the sequences the editor parses"
  "keymap: a navigation key moves the cursor and never types into the line"
  "keymap: a spurious release or unmapped code changes no state"
  # The filesystem namespace (REQ-FS-001, ADR-035). The namespace is arch-independent code, so a
  # divergence here would mean a target's heap/alloc or storage path behaves differently — and the
  # behaviors that matter are refusals and crash outcomes, which must not vary by CPU. On aarch64 the
  # same twelve are additionally proved over the real virtio-blk device (an arch extension).
  "fs: a formatted device mounts and is empty"
  "fs: a created object reads back byte for byte"
  "fs: creating a duplicate name is refused (names are unique)"
  "fs: a malformed name is refused (empty, over-long, or reserved byte)"
  "fs: reading an absent name is refused"
  "fs: two objects never share a data block"
  "fs: removing an object returns exactly its blocks to the free map"
  "fs: a deleted object's blocks carry no bytes of it (erased on delete)"
  "fs: an object too large for one transaction is refused"
  "fs: the namespace survives a remount (all durable state is on the device)"
  "fs: a create that dies before its commit record leaves the namespace unchanged"
  "fs: a create that dies after its commit record is completed by the next mount"
  # Atomic UPDATE (REQ-FS-001, ADR-035 + ADR-038's prerequisite). "remove then create" is two
  # transactions, so a crash between them loses the NAME — the one outcome an update must never have.
  "fs: replacing an object's contents updates it in one transaction"
  "fs: a replace that dies before its commit record keeps the OLD contents (never nothing)"
  "fs: a replace that dies after its commit record is completed by the next mount"
  # Repair (REQ-FS-005, ADR-294): the block map is rebuilt only when the entries can be trusted.
  "fs: a damaged block map is detected and repaired, no object touched"
  "fs: repair of a namespace with a damaged object is refused and writes nothing"
  # The OS remembers (REQ-STOR-003, ADR-038). A store that reloads is not enough: loading must
  # RE-VERIFY each entity's content address, so a damaged medium is a refusal rather than accepted
  # state. Every target must agree, because "your data is wrong" must not depend on the CPU.
  "persist: a blank medium yields an empty store, not a failure"
  "persist: saving the store writes one object atomically"
  "persist: a reloaded store holds the same entities, byte for byte"
  "persist: the id sequence continues across a reload (no id is ever reissued)"
  "persist: a single flipped content byte is REFUSED, not restored (content address re-verified)"
  "persist: a flipped metadata byte is REFUSED (the whole record is checksummed)"
  "persist: an unknown record format is refused"
  "persist: a truncated record is refused"
  "persist: the witness survives a remount and counts the boot"
  # The cross-reboot claim itself (REQ-STOR-003, ADR-038). Each target's gate boots the SAME image
  # TWICE against the SAME persistent disk; this line is boot 1 creating the store on real hardware,
  # and the gate additionally requires boot 2 to find and verify it. "The OS remembers" must not be a
  # property of one CPU.
  "PERSISTENT MEDIUM: boot #1, 0 entities verified"
  # Address-space layout (REQ-MM-007/008, ALET-P1-006/012, ADR-040). Two properties that must not vary
  # by CPU: a kernel stack overflow FAULTS instead of walking into .bss, and VA 0 has no translation at
  # all — the second was a real hole this wave found, since the boot identity maps covered page 0.
  "guard: the guard page has no leaf"
  "layout: VA 0 has NO translation in the live map (a kernel null dereference faults)"
  # Networking (REQ-NET-001/002/003, ADR-041 + ADR-060). The whole point is that something ANSWERS: a
  # transmit-only driver is indistinguishable from a frame that vanished. Every target must resolve the
  # gateway by ARP and get a verified ICMP echo reply back — "the network works" must not vary by CPU
  # or by bus (two of the three run virtio-mmio, one runs virtio-pci). The ADR-060 slice adds the UDP
  # round trip through the network's own DHCP server, the cache that stops re-asking answered
  # questions, and the cross-check of the driver's claimed address against the network's OFFER.
  "net: the device reported a unicast MAC address from its config space"
  "net: the DMA gate denies an unregistered descriptor address (rings and buffers are registered)"
  "net: an ARP request for the gateway is answered with its hardware address"
  "net: an ICMP echo request is answered with a matching reply (both checksums verified)"
  "net: a second echo is matched on its own sequence (replies are read, not assumed)"
  "net: a repeated ARP resolve is answered from the cache and puts no second request on the wire"
  "net: a DHCP DISCOVER is answered by an OFFER bound to its transaction id (UDP round trip)"
  "net: the network's lease is requested and acknowledged, and the driver speaks from the leased address"
  "net: a second DISCOVER under a new transaction id draws its own fresh answer"
  "net: a wedged device sends nothing until a reset on the same frames, and the wire answers after it"
  # The task supervisor's POLICY (REQ-REL-002, ADR-042) — every target compiles it in and routes its
  # unexpected-user-fault path through it. All three targets now take an undeclared fault, reclaim its
  # address space, then run another task; this is the part that must not vary.
  "supervisor: the policy is live in this kernel"
  # The DMA boundary (REQ-DRV-006, ADR-043). What the KERNEL may tell a device about is policy, not a
  # hardware property, so it must be identical everywhere — and "deny by default" is the rule that matters.
  "virtio-blk: the DMA gate denies an unregistered descriptor address (ring and data are registered)"
  "dma: an address nobody registered is never device-visible (deny by default)"
  "dma: a range overlapping the kernel image is refused"
  "dma: revoking ends visibility, and revoking twice is refused"
  # The interactive console (REQ-CON-001, ADR-044). The console is where a HUMAN meets the OS, so
  # "what may become a command" must not vary by CPU: a target whose editor admits a byte the others
  # refuse has a different input boundary, and a target whose console write is not committed has a
  # different durability boundary. The editor rules and the namespace effects are both here.
  # The console's INPUT RING (REQ-CON-002, ADR-045). Only aarch64 takes the interrupt today, but the
  # ring's overflow POLICY is what decides whether a burst truncates a line or silently rewrites one,
  # and a target that lost different keystrokes than its siblings would be a different console. The
  # policy is therefore contracted on every target, ahead of the interrupt wiring.
  "conring: a full ring refuses the NEWEST byte and never overwrites the oldest"
  "conring: every refused byte is counted (loss is reportable, not invisible)"
  "conring: after an overflow the accepted bytes are still intact and in order"
  "conring: a line that overflows keeps its terminator as Ctrl-C, so it is cancelled, never run truncated"
  "console: a non-printable byte never enters the line"
  "console: a line stops growing at its bound instead of allocating"
  "console: Ctrl-C discards the line without running it"
  "console: an unknown command is refused by name"
  "console: an object written through the console reads back byte for byte"
  "console: a console write is committed, not held in the session"
  "console: an invalid name is refused with the reason, and writes nothing"
  # The editor as an EDITOR (REQ-CON-004, ADR-050). An arrow key is a SEQUENCE, and a target that
  # parsed it differently would type different text into the operator's line than its siblings —
  # which is exactly the divergence that made the arrows unusable in the first place.
  "console: an arrow key moves the cursor and types nothing into the line"
  "console: text is inserted where the cursor is, not always at the end"
  "console: an unrecognized sequence is consumed whole and leaves the parser unarmed"
  "console: the up arrow recalls the previous line and it runs again"
  "console: Tab completes a command name from its prefix"
  "conring: an escape sequence is admitted whole or not at all, never truncated"
  # The command set (REQ-CON-005, ADR-051). What an operator can DO must not vary by CPU: a target
  # whose `mv` left both names, or whose `touch` truncated, would be a different operating system
  # wearing the same command table.
  "console: a copy is an independent object, not a second name for the same bytes"
  "console: a rename moves the bytes and removes the old name"
  "console: append keeps what was there and creates what was not"
  "console: touch leaves an existing object's bytes alone"
  "console: a bad count is refused rather than replaced with a default"
  "console: every command that needs an argument refuses to run without one"
  "console: faults reports supervisor counters"
  "the boosted LOW runs and services the endpoint"
  "HIGH resumes as highest-priority and receives"
  # Long-running soak (ALET-P2-009, ADR-063). Repetition is where an arch-specific shortcut would
  # eventually diverge, so the three behaviors that define "the machine can run forever" are
  # contracted identically on every CPU: churn that allocates nothing per transaction, revocation
  # that stays refused forever after, and a Finished task that never runs again.
  "soak: journal churn allocates nothing per transaction"
  "soak: a revoked grant is refused by name"
  "soak: a Finished task never runs again"
  # The power/performance contract (ALET-P2-022, ADR-076). "Who may push a clock" is an
  # authority question and "how hot may it run" is a ceiling question, so the security-critical
  # half of the PM boundary is contracted identically on every CPU: elevation is granted,
  # attenuated, revocable, and envelope-capped; trips clamp and cool; the governor never
  # overclocks. A target whose PM let an ungranted caller into the OC band would be a
  # different machine.
  "pm: a fresh machine idles at its lowest points and elevation without authority is refused by name"
  "pm: delegation attenuates (never amplifies) and never crosses domains"
  "pm: a revoked grant clamps the domain back to nominal immediately and cascades"
  "pm: the thermal envelope is absolute - no grant is minted past it"
  "pm: a thermal trip clamps every domain and refuses elevation until the cooldown expires"
  "pm: the demand governor never enters the overclock band"
  # The composition contract (ALET-P2-021, ADR-077). WHO may put pixels on the scanout is an
  # authority question and WHERE they may land is a bounds question, so the security-critical
  # half is contracted identically on every CPU: owner tokens gate every op, clipping is
  # exact, the z-order is owner-controlled, buffers are size-honest, and a quiet frame
  # writes nothing (measured, not assumed).
  "compositor: a scanout with no owned surfaces composes nothing and unknown ids are refused by name"
  "compositor: a surface answers only to its own owner token"
  "compositor: a surface crossing the scanout edge is clipped exactly - nothing lands outside"
  "compositor: the painter's order is the z-order and only the owner may change it"
  "compositor: a fill buffer that is not exactly the packed size is refused by name"
  "compositor: an unchanged frame writes zero pixels and a one-pixel change writes exactly its region"
  # The real-pixel rung (ADR-078): the contract's sink is real backing pages and the device
  # only CARRIES the verdict - one flush per changed frame, nothing on a quiet one. The
  # authority half and the nothing-to-move half are the parts that must not vary by CPU.
  "compose: a wrong token changes nothing on the real path - no writes, no recomposition, no device traffic"
  "compose: a quiet frame writes zero pixels and issues zero device commands"
  # Input routing (ADR-079): the authority halves that must not vary by CPU - one input
  # session, one focus, the owner alone reads, the cursor is nobody's to steer but the
  # input path's, and a keystroke is not a pixel.
  "input: the input path mints exactly one session and a second opener is refused by name"
  "input: events route to the focused surface and only its owner drains them - in order, exactly once"
  "input: a wrong session token changes nothing - absent, wrong and forged are all not-the-input-path"
  "input: the cursor is the compositor's - session-moved, fully-off refused by name, partially-off clipped exactly"

  # Input hardware (ADR-080): real devices through the session, and the click that routes -
  # the authority halves that must not vary by CPU.
  "input: a pointer click focuses the topmost surface under the point and a click on empty space clears focus"
  "vinput: real devices answer for their identity by name and reach DRIVER_OK"
  "vinput: the event path is DMA-gated - unregistered addresses are refused, grants carry their owner"
  "vinput: an armed input device sends nothing uninvited - the silence is measured"
  "vinput: a real keyboard record routes through the decoder into the focused surface's queue"
  "vinput: a real pointer record moves the compositor's cursor to the exactly mapped position"
  "vinput: no keycode in any modifier state emits a byte the console refuses"

  # The memory boundary (ADR-081): admission is bounded by the allocator's word on every CPU.
  "mlsched: a reading that is not a meter is refused by name and records nothing"
  "mlsched: with no allocator reading the bounded door admits nothing - fail closed, counted"
  "mlsched: a task asking for more than is free is refused by name before the model is asked - the scheduler untouched"
  "mlsched: the meter is a ledger - low-water exact, a pressure crossing counted once per entry"
  "mlsched: the boundary follows the latest reading and refuses deterministically"

  # Reclaim under pressure (ADR-082): the same policy, the same forest, the same order on every CPU.
  "reclaim: the eviction-event forest verifies under the risk forest's own loader and contract"
  "reclaim: a machine not under pressure reclaims nothing - refused by name, counted"
  "reclaim: with nothing evictable the round is refused by name and no frame moves"
  "reclaim: the largest footprint goes first and the round stops the moment the need is met"
  "reclaim: the same pressure over the same tasks evicts the same tasks in the same order"
  # The terminal window's text (ADR-083): the console's alphabet, exact scrolling, exact pixels.
  "textgrid: printable bytes land in cells, carriage return returns, backspace erases one"
  "textgrid: a newline on the last row scrolls exactly one row"
  "textgrid: rendering is pixel-exact - solid title band, glyph bits at the cell, blank elsewhere"
  "textgrid: title-bar lifecycle controls are painted in exact manager hit-test slots"
  "textgrid: scrolled-off rows are kept in a fixed ring, scrolled back to and left by output"
  "textgrid: a drag selects and copies one line of bytes, a logout erases it, nothing allocates"
  "textgrid: a resize loses no history and keeps the cursor's row"
  "textgrid: what a logout prints erases the screen and the history"

  # The desktop's shell conventions (ADR-136): the same reachability on every CPU, every persona.
  "persona: the in-house convention reproduces the historic packed panel layout"
  "persona: every persona keeps every affordance inside the scanout"
  "persona: no persona lets two affordances claim the same pixel"
  "persona: every cluster pixel resolves to the affordance that owns it"
  "persona: the panel is pinned to the edge the persona declares"
  "persona: cycling forward reaches every persona and returns to the start"
  "persona: only the macOS convention puts the window controls on the leading edge"
  "persona: a scanout too narrow for a convention degrades to packed order"


  # The desktop's file panel, and the namespace crossing it is fed by (ADR-137): the same
  # bounded view, the same refusals, and the same console-owned listing on every CPU.
  "filepanel: an empty listing has no selection and refuses every action by name"
  "filepanel: the selection stays inside the listing however far it is stepped"
  "filepanel: the visible window always contains the selection"
  "filepanel: a listing longer than capacity is truncated and counted"
  "filepanel: a name longer than the row is truncated and says so"
  "filepanel: refreshing the listing reuses its storage and never reallocates"
  "filepanel: a refresh keeps the selection on the same name when it survives"
  "filepanel: a press below the last row is refused by name and selects nothing"
  "filepanel: the same listing renders byte-identically and refuses nothing"
  "filepanel: the rendered rows are exactly the visible window, in order"
  "filepanel: an idle turn with nothing activated neither reads the disk nor prints"
  "filepanel: a settle publishes every live name with the device's own free space"
  "filepanel: opening a row prints its bytes safely and a vanished name is refused"
  "console: a command line ends on return and on no other byte"
  "console: the serviced loop settles once before the prompt and once per command line"


  # TCP, the transport a browser needs (ADR-138, Lethe stage N1): the same bytes refused and the
  # same state machine on every CPU, with no network device in the proof.
  "tcp: a built segment parses back to exactly what was written"
  "tcp: a segment with any flipped byte is refused by checksum, not read"
  "tcp: a segment re-addressed in flight fails the pseudo-header checksum"
  "tcp: a data offset below the header or past the buffer is refused by name"
  "tcp: fewer bytes than a header is refused as too short"
  "tcp: sequence comparison is wrapping, and a zero window contains nothing"
  "tcp: a segment's sequence length counts SYN and FIN as well as its bytes"
  "tcp: an urgent segment and a zero port are refused by name"
  "tcp: a buffer too small refuses and writes nothing at all"
  "tcpconn: a closed connection transmits nothing and refuses to send by name"
  "tcpconn: open sends one SYN and stays quiet until the timer expires"
  "tcpconn: an unanswered SYN is retransmitted to the budget, then the peer is gone"
  "tcpconn: only a SYN+ACK acknowledging our own SYN opens the connection"
  "tcpconn: data is sent one MSS at a time and an acknowledgement frees exactly its bytes"
  "tcpconn: a zero window stops data, and the bytes stay staged rather than lost"
  "tcpconn: an acknowledgement of data never sent is refused and changes nothing"
  "tcpconn: in-order data is readable once and acknowledged by exactly its length"
  "tcpconn: an out-of-order segment is held, re-acknowledged and delivered when the gap fills"
  "tcpconn: data with no room is dropped without acknowledging it"
  "tcpconn: a reset ends the connection by name and it transmits nothing after"
  "tcpconn: a close sends FIN after the staged bytes and walks to TIME-WAIT"
  "tcpconn: the peer's FIN opens CLOSE-WAIT, and ours closes the connection from there"
  "tcpconn: a segment for another port pair is refused by name and not counted as ours"
  "tcpconn: a segment from another host with this connection's ports is refused by name"
  "tcpconn: a reset not at the next expected byte is challenged or dropped, never believed"
  "tcpconn: a reset before the handshake ends it only when it acknowledges our SYN"
  "tcpconn: two hundred segments in and out allocate nothing at all"
  # A listening socket (ADR-276): the passive open, the server pump, the ARP answer.
  "tcpconn: a listener answers a bare SYN with one SYN+ACK and takes that peer"
  "tcpconn: only the acknowledgement of its own SYN opens an accepted connection"
  "tcpconn: what is not a bare SYN is refused by a listener by name and nothing is sent back"
  "tcpconn: an unfinished handshake frees the listener after the budget and nobody takes it meanwhile"
  "tcpconn: an exact reset returns a half-open listener to listening and any other is dropped"
  "tcpconn: one listener serves a second peer and keeps nothing of the first"
  "tcpconn: accepting, serving and listening again allocate nothing"
  "tcpnet: a peer that dials in is answered through the station it called from"
  "tcpnet: a port nobody calls costs the budget and says so by name"
  "tcpnet: a peer that never finishes its handshake leaves the listener listening"
  "tcpnet: two interleaved peers are each answered with their own bytes"
  "tcpnet: a SYN flood that never stops does not keep a real peer out"
  "tcpnet: a stranger's RST and ACK leave another peer's connection alone"
  "tcpnet: more SYNs than slots between every segment do not displace a real peer"
  "tcpnet: a forged, expired or misdirected cookie opens nothing and is counted"
  "tcpnet: an acknowledgement of nothing held is reset, at a bounded rate"
  "netguard: a question about this machine's address is answered to its asker, and no other is"
  # The inference engine (ADR-273): a transformer in integers, a model file read as hostile.
  "infer: exp is exact at zero, known at one and ln 2, and never rises"
  "infer: sine and cosine are known at the corners and stay on the unit circle"
  "infer: the integer square root is the floor over the whole range"
  "infer: a weight is read from its bits exactly and a non-finite one is refused"
  "infer: the reader finds the model the file describes"
  "infer: a model cut short at any byte of its header is refused"
  "infer: a foreign container, version, architecture or tensor is refused by name"
  "infer: a tensor outside the file, off its alignment or over another is refused"
  "infer: a non-finite, oversized or accumulator-overflowing weight is refused at load"
  "infer: a model stored as halves or in blocks is the singles its values spell"
  "infer: the tokenizer merges by score and falls back to bytes, then to unknown"
  "infer: a token prints as text, a byte token as its byte, a control token as nothing"
  "infer: the same prompt yields the pinned tokens, twice, on every CPU"
  "infer: generating tokens allocates nothing"
  "infer: the context is a hard bound and a token past it is refused by name"
  "infer: every encoding llama.cpp writes decodes to the pinned singles on every CPU"
  "infer: a model computed on its blocks is the model decoded, allocating nothing"
  "infer: a model computed by every processor is the model computed by one"



  # The console can open a real connection (ADR-140): the same refusals on every CPU.
  "console: an address that is not a dotted quad is refused rather than guessed at"
  "console: tcp refuses a bad port by usage and a missing network by name"
  "console: tls refuses a pin that is not a 32-byte key by usage and a missing network by name"
  "console: https refuses a path it would never send by usage and a missing network by name"
  "console: go refuses plaintext and an unpinned host by name before anything is dialed"
  "console: follow refuses a link the page never offered before anything is dialed"
  "console: block refuses go by name before lookup, and forget leaves back nowhere to go"







  # The certificate reader (ADR-146): the same DER refusals and the same name rules on every
  # CPU.
  "x509: a real Ed25519 certificate parses to its key, its tbs bytes and its signature"
  "x509: the certificate's own signature verifies over the tbs bytes this reader returns"
  "x509: the validity window is read as the seconds it means"
  "x509: the certificate speaks for the name it carries, case-insensitively, and no other"
  "x509: a wildcard covers exactly one label, never a subtree"
  "x509: every truncation of a certificate is refused, never partially read"
  "x509: indefinite, non-minimal and overlong lengths are refused by name"
  "x509: a certificate that is not Ed25519 is refused by name rather than half-read"
  "x509: nesting deeper than this reader follows is refused rather than recursed"

  # The pinned verifier (ADR-147): the same trust decision, in the same order, on every CPU.
  "trust: a leaf the pinned root signed, for the expected name, in its window, is accepted"
  "trust: the same leaf under a different pin is refused as unsigned"
  "trust: a certificate that vouches for itself is refused rather than believed"
  "trust: a leaf for another name is refused by name even though the root signed it"
  "trust: before notBefore is not yet valid, after notAfter is expired, both edges inclusive"
  "trust: a verifier cannot be built without a clock; zero is not the epoch"
  "trust: one changed byte in the tbs or the signature is refused as unsigned"
  "trust: the chain message's framing is checked to its end; a length that lies is refused"
  "trust: certificates after the leaf are framed and never read; too many is refused"

  # The wall clock (ADR-148): a different device on every CPU, the same contract on all three.
  "clock: the platform clock is present and reads a plausible time, never zero"
  "clock: two reads never run backwards and agree to within a few seconds"
  "clock: an absent clock is a named refusal, and a refusal builds no verifier"
  "clock: the platform's own time builds a verifier that accepts the pinned fixture"
  "clock: the epoch, the year 2000 and the year 2100 are refused as no time at all"
  "clock: civil dates convert to the seconds they mean and back, leap days included"
  "clock: a civil reading with a field out of range is refused rather than wrapped"

  # The signature half of a certificate verifier (ADR-145): the same digests and the same
  # refusals - malleable scalars, off-curve points, short inputs - on every CPU.
  "sha512: the empty message hashes to FIPS 180-4's published digest"
  "sha512: the published abc vector holds exactly"
  "sha512: a message spanning the padding boundary hashes correctly"
  "sha512: a thousand-byte message hashes correctly across many blocks"
  "sha512: the digest is deterministic and changes with every input bit"
  "ed25519: RFC 8032's published signature over the empty message verifies"
  "ed25519: a signature does not verify over a message it was not made for"
  "ed25519: a flipped bit in either half of the signature, or a different key, is refused"
  "ed25519: a scalar at or above the group order is refused rather than accepted twice"
  "ed25519: S exactly equal to the group order is refused by name"
  "ed25519: a public key or R that is not on the curve is refused by name"
  "ed25519: a short key or signature is refused before any byte of it is read"
  "ed25519: the base point round-trips through compression and [0]B is the identity"

  # The TLS 1.3 handshake (ADR-144): the same order, the same downgrade check, and the same
  # fail-closed peer verification on every CPU.
  "tlshandshake: the ClientHello offers exactly one suite, one group and one scheme"
  "tlshandshake: a TLS 1.3 ServerHello derives handshake keys that did not exist before"
  "tlshandshake: RFC 8446's downgrade sentinel ends the handshake by name"
  "tlshandshake: a suite this client did not offer is refused by name"
  "tlshandshake: with no verifier installed the peer is refused and no traffic keys exist"
  "tlshandshake: a message out of order ends the handshake rather than being processed"
  "tlshandshake: a length field that lies about the buffer is refused by name"
  "tlshandshake: the transcript binds the keys to every byte of what was said"
  "tlshandshake: the Finished value is deterministic over the transcript and compared in constant time"
  "tlshandshake: past a pinned Certificate, a wrong scheme or a bad signature in CertificateVerify is refused by name"
  "tlshandshake: under a pinned root the server's CertificateVerify and Finished verify, application keys exist, and the client's Finished is the transcript's"
  "tlshandshake: a CertificateVerify over a different transcript is refused as a bad signature"

  # The join (ADR-151): handshake, records and TCP in one pump, the same refusals on every CPU.
  "tlsclient: over a link and a stand-in server the handshake completes, the request goes out protected and the answer comes back decrypted"
  "tlsclient: a peer that cannot prove its key ends the conversation by name and receives nothing protected"
  "tlsclient: a record that fails authentication ends the conversation and nothing is sent after it"
  "tlsclient: application data before the handshake finished is refused and never copied out"
  "tlsclient: a deaf peer costs the budget and is refused by name, never waited on forever"
  "tlsclient: a fatal alert from the peer ends the conversation naming the alert"
  "tlsclient: the compatibility ChangeCipherSpec is skipped whether or not the peer sends it"
  "tlsclient: an answer larger than the caller's buffer is truncated, said so, never overflowed"

  # An entropy source (ADR-153): the same contract over virtio-rng on every CPU.
  "entropy: the device fills a 64-byte request completely"
  "entropy: two consecutive draws differ, and neither was refused"
  "entropy: a page-sized draw shows at least 200 of the 256 byte values"
  "entropy: the DMA gate refuses an address the driver never registered"
  "entropy: no device is a named refusal, and a refusal seeds no TLS key"
  "entropy: two TLS seeds derive two different ephemeral keys, neither zero"
  "entropy: a wedged device hands out nothing until a reset, and draws are fresh after it"

  # The HTTP/1.1 client (ADR-155): the same bounded reader on every CPU.
  "http: a GET carries the host, asks the peer to close, and ends with the blank line"
  "http: a path that is not absolute, or carries whitespace or control bytes, is refused before it is sent"
  "http: a Content-Length response reads to its status, headers and exact body"
  "http: a chunked body is reassembled exactly and the zero chunk ends it"
  "http: a body larger than the caller's buffer is truncated, said so, never overflowed"
  "http: a bad status line, version, header, fold, unfinished head, or too many or too long headers is refused by name"
  "http: a chunk whose size is not hex, carries an extension, or does not end where it says is refused"
  "http: two body boundaries are refused as ambiguous, and a short Content-Length body is incomplete"

  # The browser's navigation model (ADR-156): the same refusals on every CPU, no network.
  "browser: a URL parses to host, port and path with 443 and / as the defaults"
  "browser: http:// is refused as plaintext, never downgraded to"
  "browser: a bad host, port or path is refused for the part that is bad"
  "browser: an unknown host is refused before anything is dialed; a trusted one resolves to its pin and address"
  "browser: the host table is bounded, and trusting a name again replaces its pin"
  "browser: history walks back and forward, a new page drops the forward pages, and the ring is bounded"
  "browser: a page renders as URL, status and a body cut at the grid's last row"
  "browser: a failed page names its reason and its URL, and an over-long body is cut and said to be"

  # The content renderer (ADR-158): the same bounded subset on every CPU, nothing executed.
  "content: headings, paragraphs and breaks become lines, whitespace collapses, the title is kept"
  "content: script and style content is dropped whole and counted, never shown, never run"
  "content: links keep their text, are numbered, and their hrefs are kept to be chosen by number"
  "content: lists and preformatted text keep their shape, known entities decode, unknown ones stay literal"
  "content: output is cut at the grid's last row and said so, never written past the buffer"
  "content: a document longer than the renderer reads is cut at the bound and said so"
  "content: an unknown tag is invisible, its attributes are never text, an unterminated tag ends the page"
  "content: comments and declarations are skipped whole, and bytes that could drive a terminal show as ?"

  # Lethe's policy contract (ADR-159): the same refusals on every CPU, nothing remembered.
  "policy: plaintext is refused as plaintext, never rewritten to https, and leaves no history"
  "policy: a blocked host is refused before lookup, pinned or not, forward or back; the ninth block is refused, not evicted"
  "policy: the renderer makes no requests - img, script, iframe and stylesheet sources become neither links nor text"
  "policy: a link to another host is third-party by name and dials only a host the operator pinned and did not block"
  "policy: the user agent is one fixed string - requests to different hosts differ only in host and path"
  "policy: no site data is kept - a Set-Cookie in the answer changes nothing about the next request"
  "policy: forget empties history, page and links and keeps the operator's trust and block lists"
  "policy: a fresh navigator holds nothing - no hosts, no blocks, no history, no page; every host is unknown"

  # The DNS resolver's reader (ADR-176): the same questions and the same refusals on every CPU.
  "dns: a query is header, labels, type A and class IN with recursion desired, nothing else"
  "dns: an empty, spaced, dashed-edge, trailing-dot, non-ASCII or over-long name is refused by name"
  "dns: an answer yields its A records in order with the smallest TTL"
  "dns: an answer with a foreign id, or to a different name, is someone else's and refused"
  "dns: a question sent back, a truncated answer, NXDOMAIN and SERVFAIL are refused by name"
  "dns: a self or forward compression pointer is refused, so a pointer loop cannot run"
  "dns: every prefix of an answer is refused as truncated, never read past its end"
  "dns: an A record owned by a different name is not an address for ours"
  "dns: a CNAME is followed to the A record its target owns, and the link is counted"

  # The TLS 1.3 record layer (ADR-143): the same framing, the same sequencing and the same
  # refusals on every CPU.
  "tlsrecord: a sealed record opens to the same bytes and the same inner content type"
  "tlsrecord: the outer type says application data while the inner type is the truth"
  "tlsrecord: padding is inside the AEAD, changes the wire length, and is stripped exactly"
  "tlsrecord: a flipped bit in the header, the ciphertext or the tag is refused, never read"
  "tlsrecord: the sequence advances, so identical content is never identical on the wire"
  "tlsrecord: a record opened out of order fails its tag rather than being accepted"
  "tlsrecord: framing answers incomplete and bad-header without touching the AEAD"
  "tlsrecord: an all-padding inner plaintext is a decode error, not an invented type"
  "tlsrecord: a rekey resets the sequence and changes the bytes on the wire with it"

  # The key exchange (ADR-142): the same published vectors and the same small-order refusal
  # on every CPU.
  "x25519: the base point derives RFC 7748's published public keys"
  "x25519: both sides of RFC 7748's exchange reach the published shared secret"
  "x25519: RFC 7748's scalar-multiplication vector holds exactly"
  "x25519: a small-order peer key is refused by name rather than yielding zeros"
  "x25519: the scalar is clamped inside the function, exactly as RFC 7748 says"
  "x25519: the high bit of a peer's u-coordinate is masked off, as the RFC requires"
  "x25519: a different private scalar reaches a different secret, and both sides agree"

  # The TLS 1.3 key schedule (ADR-141): the same derivations, the same order, the same
  # refusals on every CPU.
  "hkdf: extraction and expansion match RFC 5869's published vector"
  "hkdf: an empty salt and empty info derive the published answer, not a special case"
  "hkdf: expansion beyond 255 blocks is refused by name, never wrapped"
  "hkdf: the TLS label structure is written exactly as RFC 8446 specifies"
  "hkdf: a label or context that does not fit the wire format is refused, not truncated"
  "hkdf: the schedule refuses every secret that belongs to a stage it has not reached"
  "hkdf: the schedule walks its stages and every derived secret is distinct"
  "hkdf: traffic keys derive, and the record nonce mixes the sequence into the IV"
  "hkdf: derivation is deterministic, and one flipped bit changes every secret below it"

  # Where TCP meets a real link (ADR-139): the join is bounded on every CPU, with no device in
  # the proof.
  "tcpnet: a request goes out over the link and the peer's answer comes back"
  "tcpnet: a deaf peer costs the budget and is refused by name, never waited on forever"
  "tcpnet: a reply larger than the caller's buffer is truncated, never overflowed"

  # What a neighbour must not guess or forge (ADR-265): the same keyed numbers and the same ARP
  # check on every CPU.
  "netguard: the initial sequence number depends on the secret and on every part of the 4-tuple"
  "netguard: one 4-tuple's initial sequence number moves forward with the clock, across the wrap"
  "netguard: local ports stay in the dynamic range and step by one per destination, across the wrap"
  "netguard: the port towards one host says nothing about the port towards another, or under another secret"
  "netguard: each DNS question takes a fresh id and source port from the secret"
  "netguard: a secret seeded from the clock says so, and still differs per boot moment"
  "netguard: a reply to this machine's question about the asked address is believed"
  "netguard: a reply to someone else's question, about another address, or a request, is not believed"
  "netguard: a reply naming a broadcast, zero, or other-than-its-own sender is not believed"

  # Windows are a managed set (ADR-084): the same routing decision on every CPU.
  "wm: the close box, the drag band and the client area are exactly the painted chrome"
  "wm: a press in the overlap routes to the topmost window and raises it, alone"
  "wm: the title band drags the window by the pointer delta and release ends it exactly"
  "wm: the close box detaches the window and its owner token dies with it"
  "wm: closing the focused window hands focus to the topmost survivor, which receives"
  "wm: closing the last window clears focus and a keystroke is refused by name"

  # The desktop at EVENT VOLUME (ADR-086): the same storm, the same answers, on every CPU.
  "storm: a thousand open/close cycles leave the compositor exactly as they found it"
  "storm: a window that stops draining backs up to exactly its cap, and every loss is named and counted"
  "storm: four thousand pointer events in the steady state allocate NOTHING"
  "storm: a settled desktop repaints once and then writes nothing at all"
  "storm: the same storm told twice lands bit-identically, down to the frame's cost"

  # The SCHEDULER at dispatch volume (ADR-087): the same answers on every CPU.
  "schedstorm: over eight thousand dispatches, no ready task of higher priority was ever passed over"
  "schedstorm: inside one priority band every task is served, and no task is served twice before another once"
  "schedstorm: the advised drain is a PERMUTATION of the model-free one - same tasks, each once, different order"
  "schedstorm: four thousand admit-dispatch-finish cycles allocate NOTHING"
  "schedstorm: the same storm told twice dispatches the same tasks in the same order"

  # The NAMESPACE at write volume (ADR-088): the same answers on every CPU.
  "fsstorm: five hundred writes in the steady state allocate NOTHING"
  "fsstorm: two thousand create/remove cycles leak no block and lose no slot"
  "fsstorm: every removed object's blocks read back zero - erase on delete, at volume"
  "fsstorm: a fault at every position of a commit leaves the object wholly old or wholly new"
  "fsstorm: the same storm told twice leaves the namespace byte-for-byte identical"

  # The CONSOLE at command volume (ADR-089): the same answers on every CPU.
  "linebuf: a line that fits comes back byte-for-byte, untruncated"
  "linebuf: truncation drops a whole character rather than splitting one"
  "shellstorm: two hundred and fifty-six reporting commands allocate NOTHING"
  "shellstorm: a thousand submitted lines keep a bounded history and cost only the line itself"
  "shellstorm: the same session told twice prints byte-for-byte the same answer"
  "shellstorm: the whole session path - typing, Tab, history walk, reporting commands - allocates NOTHING"
  # Lethe, the resident performance advisor (REQ-ML-007, ADR-165). The advisory discipline
  # must not vary by CPU: the bundled blob verifies, wrong blobs are refused BY NAME, parity
  # with the trainer holds, and the advised path obeys the ADR-076 contract it advises.
  "lethe: the bundled advisor verifies at boot (both trees present, compare bound exact)"
  "lethe: every way a blob can be wrong is a named refusal"
  "lethe: the committed parity fixture replays exactly through the live observer"
  "lethe: with Lethe present the governor range is never left - the overclock band stays authority-only"
  "lethe: demanded silicon is never parked; every park happened at zero demand"
  "lethe: with the advisor absent the advised path is bit-identical to the baseline governor"
  "lethe: the observer is bounded - slots refuse overflow, rings saturate, no history means no guess"
  "lethed: a replayed or rolled-back tick is refused by name and moves nothing"
  "lethed: a tick sooner than the cadence floor is refused and rate-limits churn"
  "lethed: exactly one domain is serviced per tick, round-robin over the watch"
  "lethed: the advisor is withheld until a full window of post-resync truth exists"
  "lethed: a stale window is resynced and the advisor withheld, never guessed through"
  "lethed: while the thermal cooldown is latched the governor stands down and heat wins"
  "lethed: the resident holds no grant, so no reachable point leaves the governor range"
)

hr() { printf '========================================================================\n'; }

hr; echo "==> Booting all three targets to capture their live invariant logs"; hr
# Each leg's exit status counts too: a target that prints every marker and then fails its own gate
# has not passed.
echo "--> aarch64 …";  AOUT="$(bash "$ROOT/scripts/vm-e2e.sh" 2>&1)"; ARC=$?
echo "--> RISC-V …";   ROUT="$(bash "$ROOT/scripts/vm-e2e-riscv.sh" 2>&1)"; RRC=$?
echo "--> x86-64 …"
# Drive the portable leg (scripts/vm-e2e-x86.sh: mtools ESP, no hdiutil/root) so the x86-64 column
# is really compared on Linux/CI too, not only on a macOS workstation. It builds the .efi from HEAD
# and boots under QEMU+OVMF. The leg SKIPs — never silently passes — when the host lacks the tools.
x86_ran=0
have_ovmf=0
for c in /opt/homebrew/share/qemu/edk2-x86_64-code.fd /usr/share/OVMF/OVMF_CODE_4M.fd \
         /usr/share/OVMF/OVMF_CODE.fd /usr/share/edk2/x64/OVMF_CODE.4m.fd; do
  [ -f "$c" ] && { have_ovmf=1; break; }
done
if command -v qemu-system-x86_64 >/dev/null 2>&1 && command -v mformat >/dev/null 2>&1 && [ "$have_ovmf" = "1" ]; then
  XOUT="$(bash "$ROOT/scripts/vm-e2e-x86.sh" 2>&1)"; XRC=$?
  x86_ran=1
else
  XOUT=""
  echo "    x86-64 boot unavailable on this host (needs qemu-system-x86_64 + mtools + OVMF) — its column is SKIPPED (never a silent pass)."
fi

fail=0
report_target() {
  # $1 = label, $2 = the captured log, $3 = the leg's exit status
  local label="$1" log="$2" rc="$3" b missing=0
  if [ "$rc" -ne 0 ]; then
    echo "  FAIL [$label] its boot gate exited $rc"
    missing=1; fail=1
  fi
  for b in "${CONTRACT[@]}"; do
    if ! grep -qF "$b" <<<"$log"; then
      echo "  FAIL [$label] missing core behavior: $b"
      missing=1; fail=1
    fi
  done
  if [ "$missing" -eq 0 ]; then
    # Count arch-specific invariants proved (informational — the per-arch EXTENSIONS).
    local n
    n="$(grep -cE '\[pass +[0-9]+\]' <<<"$log")"
    echo "  PASS [$label] proves all ${#CONTRACT[@]} core behaviors (${n} total invariants incl. arch extensions)"
  fi
}

hr; echo "CONFORMANCE — core contract (${#CONTRACT[@]} named behaviors) across targets"; hr
report_target "aarch64" "$AOUT" "$ARC"
report_target "riscv64" "$ROUT" "$RRC"
if [ "$x86_ran" -eq 1 ]; then
  report_target "x86-64 " "$XOUT" "$XRC"
elif [ "${REQUIRE_X86:-0}" = 1 ]; then
  # CI sets this: a runner image that lost OVMF must not turn "all three targets" into two.
  echo "  FAIL [x86-64 ] REQUIRE_X86=1 but this host cannot boot it"
  fail=1
else
  echo "  SKIP [x86-64 ] not booted on this host"
fi

hr
if [ "$fail" -eq 0 ]; then
  echo "CONFORMANCE: PASS — every booted target proves the same core semantic contract"
  exit 0
else
  echo "CONFORMANCE: FAIL — a target diverged (missing a core behavior another target proves)"
  exit 1
fi
