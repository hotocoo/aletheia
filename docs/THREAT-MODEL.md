# Aletheia Security Threat Model

**Status:** Accepted · **Date:** 2026-09-08 · **Advances:** ALET-P2-029, ALET-P2-030, ALET-P2-031
· **Builds on:** ADR-003, ADR-016, ADR-043, ADR-059, ADR-065, ADR-071, ADR-081

This is the maintained security-boundary inventory for the current architecture. Each boundary names
its crossing data, authoritative admission, unauthorized-effect failure, and availability/DoS failure.
Residual threats remain in the gap register until enforcement is actually delivered.

## 1. Adversary and trust assumptions

The adversary may supply model output, entity/component content, malformed device/network data,
forged/replayed/expired/revoked capability handles, hostile resource demand, and concurrent requests
that race authorization, revocation, approval, or ownership. The local model and entity/component
content are untrusted. Emulator evidence is not hardware evidence.

## 2. Security-boundary inventory

| ID | Boundary | Untrusted input | Authoritative admission | Security failure if bypassed | Availability failure if abused |
|---|---|---|---|---|---|
| B-01 | Model/content → validation | model output, entity content | structured intent validation | unauthorized effect | inference/validation CPU exhaustion |
| B-02 | Validation → capability engine | action, target, tokens | `CapEngine::evaluate` | capability bypass/amplification | authorization work exhaustion |
| B-03 | Capability → policy/approval | authorized action, risk | `PolicyEngine`, approval state | unauthorized destructive effect | approval queue exhaustion |
| B-04 | Service/API → System Core | subject, capability, command/query | service authorization | ambient authority / cross-subject access | request/stream exhaustion |
| B-05 | Component → host ABI | WASM calls, dependency requests | sandbox + host capability checks | sandbox escape / privilege gain | fuel/memory/table/stack/deadline exhaustion |
| B-06 | Kernel mapping API → MMU | VA/PA, permissions, roots | address/permission/ownership validation | memory isolation failure | mapping/reclamation exhaustion |
| B-07 | Kernel → DMA device | descriptor addresses, buffers | DMA registry + IOMMU/device window | device memory corruption | descriptor/buffer exhaustion |
| B-08 | Firmware → custody | firmware root/config | delivery parser + custody witness | forged/rolled-back authority | boot/custody resource exhaustion |
| B-09 | Device/network wire → parser | packets, options, lengths, checksums; since ADR-276 also who may open a connection TO this machine while it listens | bounded parser + protocol validation; a listener that takes only a bare SYN from a possible source, sends nothing to anything else, and holds a half-open connection for the retransmission budget only; since ADR-289 it keeps four connections delivered by remote address and port, and a full backlog replaces only the oldest half-open one | parser confusion / unauthorized state; a listener answering a spoofed or impossible source, or a reply reported delivered that was not | packet/poll exhaustion; a port held by half-open connections (each bounded and counted, four slots, one peer answered at a time; no SYN cookies); since ADR-277 the inference mode's port, which a model opens by asking and which has no authentication: anyone who can reach it spends this machine's processor, one prompt at a time, and a peer that connects and says nothing holds the port and the serial line for up to thirty seconds before it is reset; the released package's inference machine (ADR-278) listens this way as soon as it boots, on whatever network its `.vmx` is attached to (VMware NAT as shipped) |
| B-10 | Input device → compositor | keycodes, axes, buttons | device classification + input session | cross-owner input injection | event queue flooding |
| B-11 | Compositor → framebuffer/GPU | surfaces, placement, pages | owner token + scanout bounds + DMA | cross-surface write | compose/frame exhaustion |
| B-12 | Allocator → resident services | free-frame/pressure readings | allocator-owned admission boundary | advisor bypass of memory authority | memory exhaustion |
| B-13 | Persistent bytes → state | store/capability images, journal | checksum/authentication + structural validation | forged/stale authority | oversized/corrupt-state processing |
| B-14 | Remote page → browser stack | TLS peer's HTTP head and body, HTML markup, URLs a page offers | bounded HTTP reader (every peer-named length checked, ambiguity refused) + fail-closed renderer (list of known elements, script/style content dropped, nothing executed) + https-only navigator with operator-filled trust and block lists | markup or header confusion, script execution, a request to a host the operator did not pin, a request split by a smuggled line end | oversized page/header processing (bounded by construction: 8 KiB input, 32 headers, fixed buffers) |
| B-15 | Model file → inference engine | every byte of the GGUF volume: counts, lengths, offsets, tensor shapes, weights, vocabulary; and, through the weights, every byte the model prints | bounded GGUF reader (every count, length and offset checked against the bytes present; 29 named refusals; unknown tensors and tensor types refused; every ggml weight encoding decoded at load into room the bound counts, or kept in its blocks and decoded a row at a time with every row's blocks inside its tensor (ADR-279/ADR-280/ADR-281), each block's indices bounded by its own type's layout, every lookup-table index built from model bits masked to no more than the table's width, and arbitrary bytes of every encoding decoded without panic or overflow) + per-row accumulator proof at load + activations clamped and counted + model output written behind a line mark with control bytes dropped; the volume is read, never written | an out-of-bounds read or an integer overflow in the kernel, a model line passing as the machine's own, an escape sequence reaching the operator's terminal | a model too large for the heap and the frame pool together (refused by name from its header, before a tensor block is read; a header can declare a key/value cache larger than any heap, which the allocation refuses as `NoMemory`), a long generation (bounded by the context) |
| B-16 | Program → namespace (ADR-207, ADR-286, ADR-300) | names, addresses, lengths and bytes a user-mode program passes to `SYS_FS_READ` and `SYS_FS_WRITE` | per-run grant and page-window check in the handler; writes only to objects named on the command line, under the operator's ownership, and for a background job only while that operator is at the console; `.users` and `.owners` do not exist for a program | another operator's object or the account record read or overwritten | journal transactions (64 writes of 64 KiB a run), namespace space |

**Rule:** a boundary is not closed merely because an upstream layer validates the same input. The
layer owning the effect must enforce its own authority invariant.

## 3. Security versus denial of service

**Unauthorized access/effect** means an actor obtains an effect it is not authorized to obtain:
capability bypass, privilege amplification, cross-owner observation, forged/replayed authority, or
execution outside a declared sandbox. The question is **who may cause what**.

**Denial of service (DoS)** means a bounded resource is consumed so another actor cannot make
progress: memory, queue slots, CPU budget, storage, I/O service, approval records, or descriptors.
DoS can occur while every authorization check is correct, and preventing DoS must not weaken
authorization.

Therefore: resource refusal is not authorization evidence; authorization denial must not become an
unbounded retry loop; bounded resources need explicit refusal/accounting/recovery; security tests
assert unauthorized effects and state preservation separately from exhaustion behavior.

## 4. Maintained evidence map

* B-01/B-02: `aletheia/src/intent_action.rs`, `aletheia/src/capabilities.rs`, `aletheia/tests/intent_confusion.rs`;
* B-03: `aletheia/src/policy.rs`;
* B-04: `aletheia/src/service.rs`, `aletheia/src/transport.rs`;
* B-05: `docs/adr/ADR-065-a-sandbox-bounded-in-every-dimension.md`;
* B-06: `kernel-core/src/vmaddr.rs`, `kernel-core/src/memattr.rs`, `kernel-core/src/frameown.rs`;
* B-07: `kernel-core/src/dma.rs`, `kernel-core/src/iommu.rs`, `kernel-core/src/vtd.rs`, `kernel-core/src/smmu.rs`;
* B-08: `kernel-core/src/bootroot.rs`, `kernel-core/src/capvault.rs`;
* B-09: `kernel-core/src/virtionet.rs`, `kernel-core/src/udpv4.rs`, `kernel-core/src/dhcp.rs`, `kernel-core/src/netguard.rs` and `kernel-core/src/tcpsuite.rs` (off-path forgery: keyed ISN, port and DNS id, 4-tuple matching, RFC 5961 resets, checked and aged ARP; ADR-265);
* B-10: `kernel-core/src/vinput.rs`;
* B-11: `kernel-core/src/compositor.rs`, `kernel-core/src/fbcon.rs`, `kernel-core/src/wm.rs`;
* B-12: `kernel-core/src/mlsched.rs`, `kernel-core/src/reclaim.rs`;
* B-13: `kernel-core/src/persist.rs`, `kernel-core/src/capstore.rs`, `kernel-core/src/compress.rs`;
* B-14: `kernel-core/src/http.rs`, `kernel-core/src/content.rs`, `kernel-core/src/browser.rs`, `kernel-core/src/policy.rs`, `kernel-core/tests/hostile_page.rs` (the hostile-page property campaign, ADR-161), `scripts/https-e2e.sh`, `scripts/browser-e2e.sh`.
* B-15: `kernel-core/src/gguf.rs`, `kernel-core/src/infer.rs`, `kernel-core/src/appliance.rs`, `kernel-core/tests/infer.rs` (the hostile-model property campaign, ADR-273), `scripts/infer-e2e.sh`.

`scripts/check-threat-model.sh` checks boundary-ID uniqueness, referenced source existence, and the
required threat-class sections. It is a consistency gate, not a claim of production completeness.

## 5. Residual threats

Interrupt-driven I/O, complete network protocols, live reclaim residency, hardware frequency control,
secure boot/update milestones, and hardware-level DMA isolation remain governed by their open/deferred
findings. They are not silently promoted to security-complete by this document.

The wire (B-09) resists an off-path forger only (ADR-265): a host that sees the traffic sees every
sequence number, port and id, and only TLS protects a conversation from it. A machine without an
entropy source keys those numbers from its boot clock and reports that it did.

The browser stack (B-14) reads only what its list names: no DOM, CSS, images, forms or subresources,
one connection at a time, no DNS. The property campaign proves bounds, printability, determinism and
refusals over generated adversarial input; it is not a proof that the HTML subset is parsed the way any
other browser parses it, and this document does not claim one.
