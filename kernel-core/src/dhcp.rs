//! DHCP — the machine ASKS the network where it lives, instead of being told by a constant (REQ-NET-003, ADR-060).
//!
//! The first networking slice hardcoded the guest address `10.0.2.15` because "that is what QEMU's
//! user network expects". That is spec recall about one simulator, not knowledge the machine had.
//! Every QEMU user-net backend also runs a DHCP server whose whole job is to ANSWER that question,
//! and DHCP rides on UDP — so a DISCOVER that draws a valid OFFER is simultaneously the proof of the
//! UDP round trip AND the replacement of an assumption with a measurement. The suite now asserts the
//! address the network OFFERS equals the address the driver claims; if someone changes either side,
//! the boot says so instead of silently talking to a network that stopped listening years ago.
//!
//! ## Scope and refusals
//!
//! Exactly one transaction is implemented — DISCOVER → OFFER — and the parser is a bounded walk that
//! refuses by name: short buffers, a non-reply op code, a broken magic cookie, a foreign transaction
//! id (an answer to SOMEONE ELSE's question is not an answer to ours), a truncated option, a message
//! type that is not an OFFER, and an offer of no address at all. Options are skipped by declared
//! length with every step bounds-checked, PAD (0) and END (255) honored per RFC 2131 §4.1 — a walk
//! that could run past the buffer would be an attacker-controlled loop in kernel space.
//!
//! ADR-234 takes the lease: a REQUEST names the offered address and the offering server, and only
//! an ACK bound to the same transaction, for that address, configures the machine. A NAK is a
//! refusal by name. Not implemented: renewal (a lease outlives every session so far), option
//! overload, relay agents.

/// Ports DHCP speaks on (client 68 → server 67).
pub const CLIENT_PORT: u16 = 68;
pub const SERVER_PORT: u16 = 67;

/// The RFC 2131 §2 legacy minimum packet size, OPTIONS INCLUDED — every real server pads to it, and
/// a client that accepts less is parsing something no peer sends.
pub const BOOTP_MIN_LEN: usize = 300;

/// The magic cookie at offset 236: RFC 1497 vendor extensions, carried into DHCP unchanged.
const COOKIE: [u8; 4] = [99, 130, 83, 99];

const OP_REQUEST: u8 = 1;
const OP_REPLY: u8 = 2;
const HT_ETHERNET: u8 = 1;
const HLEN_ETHERNET: u8 = 6;

const FLAG_BROADCAST: u16 = 0x8000;

const OPT_PAD: u8 = 0;
const OPT_END: u8 = 255;
const OPT_SUBNET: u8 = 1;
const OPT_ROUTER: u8 = 3;
const OPT_DNS: u8 = 6;
const OPT_REQUESTED_ADDR: u8 = 50;
const OPT_PARAMS: u8 = 55;
const OPT_LEASE_TIME: u8 = 51;
const OPT_MSG_TYPE: u8 = 53;
const OPT_SERVER_ID: u8 = 54;
const OPT_RENEW_TIME: u8 = 58;
const OPT_REBIND_TIME: u8 = 59;

const NS_PER_SEC: u64 = 1_000_000_000;
/// A shorter lease is refused: it would spend the console on renewals (ADR-321).
pub const MIN_LEASE_SECS: u32 = 60;
/// A longer lease, "for ever" (0xFFFF_FFFF) included, is held as this long.
pub const MAX_LEASE_SECS: u32 = 7 * 24 * 60 * 60;
/// The shortest wait between two renewal requests (RFC 2131 section 4.4.5).
const RENEW_RETRY_MIN_SECS: u64 = 60;
/// First and longest wait between two DISCOVERs after the address was lost.
const REDISCOVER_FIRST_SECS: u64 = 4;
const REDISCOVER_MAX_SECS: u64 = 64;
/// What a network verb says once the lease is gone.
pub const NO_LEASE: &str = "this machine's DHCP lease ran out or was refused; it has no address";

const MSG_DISCOVER: u8 = 1;
const MSG_OFFER: u8 = 2;
const MSG_REQUEST: u8 = 3;
const MSG_ACK: u8 = 5;
const MSG_NAK: u8 = 6;

/// Why these bytes are not an acceptable OFFER. Every refusal names itself; none is a silent shrug.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DhcpError {
    /// Shorter than the fixed header plus its magic cookie — nothing to even be wrong ABOUT.
    TooShort,
    /// The op field is not BOOTREPLY(2): a question came back where an answer was required.
    BadOp,
    /// The magic cookie does not match: these options do not speak this protocol.
    BadCookie,
    /// The transaction id belongs to some other exchange. Binding to the exact xid is what makes a
    /// late reply to an EARLIER ask unable to masquerade as this one's answer.
    XidMismatch,
    /// No message-type option, or it is not the one this exchange waits for (OFFER, or ACK).
    NotAnOffer,
    /// The server refused the REQUEST (DHCPNAK): the address is not ours to take.
    Nak,
    /// An option's length runs past the end of the buffer — the walk refuses rather than reads.
    TruncatedOption,
    /// A well-formed OFFER that offers no address (yiaddr all zero).
    NoAddress,
}

/// What a server offered us. Only `yiaddr` is load-bearing for this slice; the rest are recorded
/// facts the console can show a human, each present only when the server actually sent it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offer {
    /// The address offered to OUR hardware address.
    pub yiaddr: [u8; 4],
    /// Option 54 — which server said this.
    pub server_id: Option<[u8; 4]>,
    /// Option 1 — the netmask the server assumes for this network.
    pub subnet_mask: Option<[u8; 4]>,
    /// Option 3 — the router the server proposes.
    pub router: Option<[u8; 4]>,
    /// Option 51: how long the server says the lease lives (seconds).
    pub lease_secs: Option<u32>,
    /// Options 58 and 59: when to renew (T1) and to rebind (T2), seconds into the lease.
    pub renew_secs: Option<u32>,
    pub rebind_secs: Option<u32>,
    /// Option 6: the first name server the network names (ADR-234).
    pub dns: Option<[u8; 4]>,
}

impl Offer {
    /// The zero offer, used only so a failed suite run can report before unwrapping.
    pub fn none() -> Self {
        Offer {
            yiaddr: [0; 4],
            server_id: None,
            subnet_mask: None,
            router: None,
            lease_secs: None,
            renew_secs: None,
            rebind_secs: None,
            dns: None,
        }
    }
}

/// Write a complete DHCPDISCOVER into buf and return the bytes written. Broadcast flag SET (the
/// client has no address yet, so the server must answer on the wire, not to an address we lack);
/// minimum-length padded per RFC 2131 §2. Returns None when buf cannot hold the minimum — a
/// refusal, never a partial question.
pub fn write_discover(buf: &mut [u8], chaddr: [u8; 6], xid: u32) -> Option<&[u8]> {
    if buf.len() < BOOTP_MIN_LEN {
        return None;
    }
    let b = &mut buf[..BOOTP_MIN_LEN];
    b.fill(0); // sname/file/chaddr-pad/option padding are all defined-zero anyway
    b[0] = OP_REQUEST;
    b[1] = HT_ETHERNET;
    b[2] = HLEN_ETHERNET;
    b[3] = 0; // hops
    b[4..8].copy_from_slice(&xid.to_be_bytes());
    put_be16(b, 10, FLAG_BROADCAST); // secs stays 0: we have waited no time worth reporting
                                     // ciaddr/yiaddr/siaddr/giaddr remain zero — asking, not telling.
    b[28..34].copy_from_slice(&chaddr);
    b[236..240].copy_from_slice(&COOKIE);
    // Options: who we are, then END, then the padding the minimum length demands. Pad bytes ARE
    // option 0, so the tail is legal option space, not dead bytes.
    b[240] = OPT_MSG_TYPE;
    b[241] = 1;
    b[242] = MSG_DISCOVER;
    b[243] = OPT_END;
    Some(b)
}

/// Parse a received bootreply as an OFFER bound to `want_xid`. Structural facts first (length, op,
/// cookie, transaction), then a bounds-checked option walk, then the semantic requirements (it IS an
/// offer, and it offers AN ADDRESS).
pub fn parse_offer(buf: &[u8], want_xid: u32) -> Result<Offer, DhcpError> {
    parse_reply(buf, want_xid, MSG_OFFER)
}

/// Parse the server's answer to a REQUEST (ADR-234): an ACK bound to `want_xid`, carrying the
/// address granted. A NAK is [`DhcpError::Nak`].
pub fn parse_ack(buf: &[u8], want_xid: u32) -> Result<Offer, DhcpError> {
    parse_reply(buf, want_xid, MSG_ACK)
}

/// Write a DHCPREQUEST for the address `offer` made (ADR-234): broadcast, naming the address
/// (option 50) and the server that offered it (option 54), and asking for mask, router, name
/// server and lease time (option 55). `None` when `buf` cannot hold the minimum packet.
pub fn write_request<'a>(
    buf: &'a mut [u8],
    chaddr: [u8; 6],
    xid: u32,
    offer: &Offer,
) -> Option<&'a [u8]> {
    write_discover(buf, chaddr, xid)?;
    let b = &mut buf[..BOOTP_MIN_LEN];
    b[242] = MSG_REQUEST;
    let mut at = 243;
    let mut opt = |kind: u8, val: &[u8]| {
        b[at] = kind;
        b[at + 1] = val.len() as u8;
        b[at + 2..at + 2 + val.len()].copy_from_slice(val);
        at += 2 + val.len();
    };
    opt(OPT_REQUESTED_ADDR, &offer.yiaddr);
    if let Some(server) = offer.server_id {
        opt(OPT_SERVER_ID, &server);
    }
    opt(OPT_PARAMS, PARAMS);
    b[at] = OPT_END;
    Some(b)
}

const PARAMS: &[u8] = &[
    OPT_SUBNET,
    OPT_ROUTER,
    OPT_DNS,
    OPT_LEASE_TIME,
    OPT_RENEW_TIME,
    OPT_REBIND_TIME,
];

/// Write the DHCPREQUEST that extends a lease held on `ciaddr` (renewing and rebinding, RFC 2131
/// section 4.3.2): no requested-address and no server option, and no broadcast flag.
pub fn write_renew(buf: &mut [u8], chaddr: [u8; 6], xid: u32, ciaddr: [u8; 4]) -> Option<&[u8]> {
    write_discover(buf, chaddr, xid)?;
    let b = &mut buf[..BOOTP_MIN_LEN];
    put_be16(b, 10, 0);
    b[12..16].copy_from_slice(&ciaddr);
    b[242] = MSG_REQUEST;
    b[243] = OPT_PARAMS;
    b[244] = PARAMS.len() as u8;
    b[245..245 + PARAMS.len()].copy_from_slice(PARAMS);
    b[245 + PARAMS.len()] = OPT_END;
    Some(b)
}

/// Whether a reply names our hardware address.
pub fn is_for(buf: &[u8], chaddr: [u8; 6]) -> bool {
    buf.get(28..34) == Some(&chaddr[..])
}

/// A server's answer to a REQUEST. Who sent it is for the caller to judge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Ack(Offer),
    Nak(Option<[u8; 4]>),
}

/// The ACK or NAK bound to `want_xid`, or `None`.
pub fn parse_answer(buf: &[u8], want_xid: u32) -> Option<Answer> {
    match walk(buf, want_xid).ok()? {
        (Some(MSG_ACK), o) if o.yiaddr != [0; 4] => Some(Answer::Ack(o)),
        (Some(MSG_NAK), o) => Some(Answer::Nak(o.server_id)),
        _ => None,
    }
}

fn parse_reply(buf: &[u8], want_xid: u32, want: u8) -> Result<Offer, DhcpError> {
    let (msg_type, o) = walk(buf, want_xid)?;
    if want == MSG_ACK && msg_type == Some(MSG_NAK) {
        return Err(DhcpError::Nak);
    }
    if msg_type != Some(want) {
        return Err(DhcpError::NotAnOffer);
    }
    if o.yiaddr == [0; 4] {
        return Err(DhcpError::NoAddress);
    }
    Ok(o)
}

/// The structural checks and the option walk: the message type and what came with it.
fn walk(buf: &[u8], want_xid: u32) -> Result<(Option<u8>, Offer), DhcpError> {
    if buf.len() < 240 {
        return Err(DhcpError::TooShort);
    }
    if buf[0] != OP_REPLY {
        return Err(DhcpError::BadOp);
    }
    if buf[236..240] != COOKIE {
        return Err(DhcpError::BadCookie);
    }
    let got_xid = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if got_xid != want_xid {
        return Err(DhcpError::XidMismatch);
    }

    let mut msg_type: Option<u8> = None;
    let mut o = Offer::none();
    let mut terminated = false; // the option list MUST reach END — an unterminated walk is a truncation
    let mut i = 240usize;
    while i < buf.len() {
        let kind = buf[i];
        match kind {
            OPT_PAD => {
                i += 1;
                continue;
            }
            OPT_END => {
                terminated = true;
                break;
            }
            _ => {}
        }
        // Every non-pad, non-end option carries its length byte; both bytes must exist, and the
        // value must fit inside the buffer — BEFORE anything is read from it.
        if i + 2 > buf.len() {
            return Err(DhcpError::TruncatedOption);
        }
        let len = buf[i + 1] as usize;
        if i + 2 + len > buf.len() {
            return Err(DhcpError::TruncatedOption);
        }
        let val = &buf[i + 2..i + 2 + len];
        match kind {
            // Guards live in the match arms themselves (collapsible-if lint, clippy 1.9x):
            // a short option value is SKIPPED by its declared length, never interpreted.
            OPT_MSG_TYPE if len >= 1 => {
                msg_type = Some(val[0]);
            }
            OPT_SERVER_ID if len == 4 => {
                o.server_id = Some([val[0], val[1], val[2], val[3]]);
            }
            OPT_SUBNET if len == 4 => {
                o.subnet_mask = Some([val[0], val[1], val[2], val[3]]);
            }
            OPT_ROUTER if len == 4 => {
                o.router = Some([val[0], val[1], val[2], val[3]]);
            }
            OPT_DNS if len >= 4 && len.is_multiple_of(4) => {
                o.dns = Some([val[0], val[1], val[2], val[3]]);
            }
            OPT_LEASE_TIME if len == 4 => {
                o.lease_secs = Some(u32::from_be_bytes([val[0], val[1], val[2], val[3]]));
            }
            OPT_RENEW_TIME if len == 4 => {
                o.renew_secs = Some(u32::from_be_bytes([val[0], val[1], val[2], val[3]]));
            }
            OPT_REBIND_TIME if len == 4 => {
                o.rebind_secs = Some(u32::from_be_bytes([val[0], val[1], val[2], val[3]]));
            }
            _ => {} // unknown options are SKIPPED by their declared length — never interpreted
        }
        i += 2 + len;
    }

    if !terminated {
        // The buffer ended before END: whatever this is, it is not the whole option list, and a
        // parser that accepts prefixes would accept one crafted to look finished.
        return Err(DhcpError::TruncatedOption);
    }
    o.yiaddr = [buf[16], buf[17], buf[18], buf[19]];
    Ok((msg_type, o))
}

/// Where a lease stands at a given moment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// No lease was ever taken: the static addresses stand.
    #[default]
    Static,
    Bound,
    Renewing,
    Rebinding,
    /// Ran out or was refused: the machine has no address.
    Lost,
}

/// Whether a machine in `phase` may open a network conversation.
pub fn usable(phase: Phase) -> Result<(), &'static str> {
    match phase {
        Phase::Lost => Err(NO_LEASE),
        _ => Ok(()),
    }
}

/// What the machine should send now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    /// Unicast to the server that granted the lease.
    Renew,
    /// Broadcast: any server may extend it.
    Rebind,
    /// Start again.
    Discover,
}

/// The clock of one lease (ADR-321). Pure: every time is the caller's monotonic nanoseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lease {
    pub server: Option<[u8; 4]>,
    pub server_mac: [u8; 6],
    t1: u64,
    t2: u64,
    /// 0: no lease was ever taken.
    end: u64,
    next: u64,
    backoff: u64,
    lost: bool,
}

impl Lease {
    pub const NONE: Lease = Lease {
        server: None,
        server_mac: [0; 6],
        t1: 0,
        t2: 0,
        end: 0,
        next: 0,
        backoff: 0,
        lost: false,
    };

    /// The lease `ack` grants, counted from when its REQUEST was sent. `None` when it names no
    /// usable length. T1 and T2 that are not in order fall back to the RFC's half and 7/8.
    pub fn granted(sent_ns: u64, ack: &Offer, server_mac: [u8; 6]) -> Option<Lease> {
        let secs = ack.lease_secs?.min(MAX_LEASE_SECS);
        if secs < MIN_LEASE_SECS {
            return None;
        }
        let (mut t1, mut t2) = (secs / 2, secs - secs / 8);
        let (a, b) = (ack.renew_secs.unwrap_or(t1), ack.rebind_secs.unwrap_or(t2));
        if a >= MIN_LEASE_SECS / 2 && a < b && b < secs {
            (t1, t2) = (a, b);
        }
        let at = |s: u32| sent_ns.saturating_add(u64::from(s) * NS_PER_SEC);
        Some(Lease {
            server: ack.server_id,
            server_mac,
            t1: at(t1),
            t2: at(t2),
            end: at(secs),
            next: at(t1),
            backoff: 0,
            lost: false,
        })
    }

    pub fn phase(&self, now: u64) -> Phase {
        if self.lost {
            Phase::Lost
        } else if self.end == 0 {
            Phase::Static
        } else if now >= self.end {
            Phase::Lost
        } else if now >= self.t2 {
            Phase::Rebinding
        } else if now >= self.t1 {
            Phase::Renewing
        } else {
            Phase::Bound
        }
    }

    pub fn remaining_secs(&self, now: u64) -> u64 {
        if self.lost {
            return 0;
        }
        self.end.saturating_sub(now) / NS_PER_SEC
    }

    /// Note that the lease ran out; true the one time it does.
    pub fn expire(&mut self, now: u64) -> bool {
        let ran_out = !self.lost && self.phase(now) == Phase::Lost;
        if ran_out {
            self.lose(now);
        }
        ran_out
    }

    fn lose(&mut self, now: u64) {
        self.lost = true;
        self.backoff = REDISCOVER_FIRST_SECS;
        self.next = now;
    }

    /// The server said no (DHCPNAK): the address is gone, and the next DISCOVER waits a little.
    pub fn refused(&mut self, now: u64) {
        self.lose(now);
        self.next = now.saturating_add(REDISCOVER_FIRST_SECS * NS_PER_SEC);
    }

    /// What is due at `now`. `force` asks without waiting for its time.
    pub fn due(&self, now: u64, force: bool) -> Option<Ask> {
        let waited = force || now >= self.next;
        match self.phase(now) {
            Phase::Static => force.then_some(Ask::Discover),
            Phase::Bound => force.then_some(Ask::Renew),
            Phase::Renewing => waited.then_some(Ask::Renew),
            // Entering rebinding does not wait for the renewal's retry time.
            Phase::Rebinding => waited.then_some(Ask::Rebind),
            Phase::Lost => waited.then_some(Ask::Discover),
        }
    }

    /// Nothing usable answered: set when to ask again.
    pub fn silent(&mut self, now: u64) {
        let phase = self.phase(now);
        let wait = match phase {
            Phase::Static => return,
            Phase::Lost => {
                let wait = self.backoff.max(REDISCOVER_FIRST_SECS);
                self.backoff = (wait * 2).min(REDISCOVER_MAX_SECS);
                wait * NS_PER_SEC
            }
            _ => {
                let limit = if phase == Phase::Rebinding {
                    self.end
                } else {
                    self.t2
                };
                // Half of what is left, at least a minute, never past the next boundary.
                (limit.saturating_sub(now) / 2)
                    .max(RENEW_RETRY_MIN_SECS * NS_PER_SEC)
                    .min(limit.saturating_sub(now))
            }
        };
        self.next = now.saturating_add(wait);
    }
}

fn put_be16(b: &mut [u8], at: usize, v: u16) {
    b[at] = (v >> 8) as u8;
    b[at + 1] = v as u8;
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    const XID: u32 = 0x1A2B_3C4D;

    /// Build a bootreply the way a real server lays one out: header, cookie, options (in the given
    /// order), END, zero padding out to the legacy minimum.
    fn offer_bytes(xid: u32, yiaddr: [u8; 4], opts: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut b = vec![0u8; BOOTP_MIN_LEN];
        b[0] = OP_REPLY;
        b[1] = HT_ETHERNET;
        b[2] = HLEN_ETHERNET;
        b[4..8].copy_from_slice(&xid.to_be_bytes());
        b[16..20].copy_from_slice(&yiaddr);
        b[236..240].copy_from_slice(&COOKIE);
        let mut p = 240usize;
        for (kind, val) in opts {
            b[p] = *kind;
            b[p + 1] = val.len() as u8;
            b[p + 2..p + 2 + val.len()].copy_from_slice(val);
            p += 2 + val.len();
        }
        b[p] = OPT_END;
        b
    }

    fn four(a: [u8; 4]) -> Vec<u8> {
        a.to_vec()
    }

    #[test]
    fn a_full_server_style_offer_parses_with_every_field_extracted() {
        let b = offer_bytes(
            XID,
            [10, 0, 2, 15],
            &[
                (OPT_MSG_TYPE, vec![MSG_OFFER]),
                (OPT_SUBNET, four([255, 255, 255, 0])),
                (OPT_ROUTER, four([10, 0, 2, 2])),
                (OPT_LEASE_TIME, vec![0, 0, 0x0E, 0x10]), // 3600s
                (OPT_SERVER_ID, four([10, 0, 2, 2])),
                // An option this parser does not know, which it must SKIP by declared length.
                (220, vec![9, 9, 9]),
                (OPT_PAD, vec![]),
                (OPT_PAD, vec![]),
            ],
        );
        let o = parse_offer(&b, XID).expect("a well-formed offer parses");
        assert_eq!(o.yiaddr, [10, 0, 2, 15]);
        assert_eq!(o.server_id, Some([10, 0, 2, 2]));
        assert_eq!(o.subnet_mask, Some([255, 255, 255, 0]));
        assert_eq!(o.router, Some([10, 0, 2, 2]));
        assert_eq!(o.lease_secs, Some(3600));
    }

    #[test]
    fn an_offer_bearing_only_the_mandatory_facts_still_parses() {
        // yiaddr + message type are the only REQUIREMENTS; everything else is optional by design.
        let b = offer_bytes(XID, [192, 168, 7, 99], &[(OPT_MSG_TYPE, vec![MSG_OFFER])]);
        let o = parse_offer(&b, XID).expect("minimal offer parses");
        assert_eq!(o.yiaddr, [192, 168, 7, 99]);
        assert_eq!(o.server_id, None);
        assert_eq!(o.lease_secs, None);
    }

    #[test]
    fn the_transaction_id_binds_the_answer_to_its_question() {
        let b = offer_bytes(XID, [10, 0, 2, 15], &[(OPT_MSG_TYPE, vec![MSG_OFFER])]);
        assert_eq!(
            parse_offer(&b, XID ^ 1).unwrap_err(),
            DhcpError::XidMismatch
        );
        assert_eq!(parse_offer(&b, 0).unwrap_err(), DhcpError::XidMismatch);
    }

    #[test]
    fn every_cookie_byte_is_checked() {
        for byte in 0..4usize {
            let mut b = offer_bytes(XID, [10, 0, 2, 15], &[(OPT_MSG_TYPE, vec![MSG_OFFER])]);
            b[236 + byte] ^= 0xFF;
            assert_eq!(
                parse_offer(&b, XID).unwrap_err(),
                DhcpError::BadCookie,
                "cookie byte {byte} unchecked"
            );
        }
    }

    #[test]
    fn a_question_is_not_an_answer_and_a_discover_is_not_an_offer() {
        let mut b = offer_bytes(XID, [10, 0, 2, 15], &[(OPT_MSG_TYPE, vec![MSG_OFFER])]);
        b[0] = OP_REQUEST;
        assert_eq!(parse_offer(&b, XID).unwrap_err(), DhcpError::BadOp);

        let c = offer_bytes(XID, [10, 0, 2, 15], &[(OPT_MSG_TYPE, vec![MSG_DISCOVER])]);
        assert_eq!(parse_offer(&c, XID).unwrap_err(), DhcpError::NotAnOffer);

        // And a reply with NO message-type option at all is not provably an offer.
        let d = offer_bytes(XID, [10, 0, 2, 15], &[(OPT_SERVER_ID, four([10, 0, 2, 2]))]);
        assert_eq!(parse_offer(&d, XID).unwrap_err(), DhcpError::NotAnOffer);
    }

    #[test]
    fn truncation_is_refused_at_every_prefix_including_inside_options() {
        // Options: msg-type (3 bytes) + server-id (6 bytes) + END = offsets 240..250, END at 249.
        const END_AT: usize = 240 + 3 + 6;
        let full = offer_bytes(
            XID,
            [10, 0, 2, 15],
            &[
                (OPT_MSG_TYPE, vec![MSG_OFFER]),
                (OPT_SERVER_ID, four([10, 0, 2, 2])),
            ],
        );
        assert_eq!(full[END_AT], OPT_END);
        // Every cut that ends BEFORE the END option must be refused: the walk never saw a
        // terminator, so the buffer is truncated no matter how well-formed its prefix looks.
        for cut in 0..=END_AT {
            let r = parse_offer(&full[..cut], XID);
            assert!(r.is_err(), "prefix {cut} must not parse");
        }
        // Cuts AFTER the END are legal — the tail is only zero padding — and parse to the same offer.
        for cut in (END_AT + 1)..full.len() {
            let o = parse_offer(&full[..cut], XID).expect("padding is optional after END");
            assert_eq!(o.yiaddr, [10, 0, 2, 15]);
        }
        // Cut EXACTLY between an option's length byte and its value.
        let mut mid = full.clone();
        mid.truncate(240 + 3 + 2); // inside the 4-byte server-id value
        assert_eq!(
            parse_offer(&mid, XID).unwrap_err(),
            DhcpError::TruncatedOption
        );
    }

    #[test]
    fn an_option_length_running_past_the_buffer_is_refused_not_followed() {
        let mut b = offer_bytes(XID, [10, 0, 2, 15], &[(OPT_MSG_TYPE, vec![MSG_OFFER])]);
        b[240] = OPT_SERVER_ID;
        b[241] = 200; // declares far more than remains
        assert_eq!(
            parse_offer(&b, XID).unwrap_err(),
            DhcpError::TruncatedOption
        );
    }

    #[test]
    fn an_offer_of_no_address_is_refused_after_it_proves_to_be_an_offer() {
        let b = offer_bytes(XID, [0, 0, 0, 0], &[(OPT_MSG_TYPE, vec![MSG_OFFER])]);
        assert_eq!(parse_offer(&b, XID).unwrap_err(), DhcpError::NoAddress);
    }

    #[test]
    fn too_short_buffers_are_refused_before_any_field_is_trusted() {
        let full = offer_bytes(XID, [10, 0, 2, 15], &[(OPT_MSG_TYPE, vec![MSG_OFFER])]);
        for cut in 0..=239usize {
            assert!(matches!(
                parse_offer(&full[..cut], XID),
                Err(DhcpError::TooShort)
            ));
        }
    }

    #[test]
    fn the_discover_we_write_has_every_field_a_server_will_check() {
        let mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
        let mut buf = [0u8; 512];
        let w = write_discover(&mut buf, mac, XID).expect("512 bytes hold the minimum");
        assert_eq!(w.len(), BOOTP_MIN_LEN);
        assert_eq!(w[0], OP_REQUEST);
        assert_eq!(w[1], HT_ETHERNET);
        assert_eq!(w[2], HLEN_ETHERNET);
        assert_eq!(&w[4..8], &XID.to_be_bytes());
        assert_eq!(u16::from_be_bytes([w[10], w[11]]), FLAG_BROADCAST);
        // Nothing told about ourselves but our hardware address.
        assert!(w[12..28].iter().all(|&b| b == 0));
        assert_eq!(&w[28..34], &mac);
        assert!(w[34..44].iter().all(|&b| b == 0));
        assert_eq!(&w[236..240], &COOKIE);
        assert_eq!(&w[240..243], &[OPT_MSG_TYPE, 1, MSG_DISCOVER]);
        assert_eq!(w[243], OPT_END);
        // The pad tail is legal option-zero space, not garbage.
        assert!(w[244..].iter().all(|&b| b == 0));
    }

    #[test]
    fn discover_into_a_buffer_that_cannot_hold_the_minimum_is_a_clean_refusal() {
        let mut small = [7u8; BOOTP_MIN_LEN - 1];
        assert!(write_discover(&mut small, [0; 6], XID).is_none());
        assert!(small.iter().all(|&b| b == 7), "no partial write leaked");
    }

    #[test]
    fn pad_and_end_options_are_walked_without_consuming_neighbors() {
        // Pads interleaved BETWEEN options must not desynchronize the walk.
        let b = offer_bytes(
            XID,
            [10, 0, 2, 15],
            &[
                (OPT_PAD, vec![]),
                (OPT_MSG_TYPE, vec![MSG_OFFER]),
                (OPT_PAD, vec![]),
                (OPT_PAD, vec![]),
                (OPT_SERVER_ID, four([10, 0, 2, 2])),
                (OPT_PAD, vec![]),
            ],
        );
        let o = parse_offer(&b, XID).expect("pads do not derail the walk");
        assert_eq!(o.server_id, Some([10, 0, 2, 2]));
    }

    #[test]
    fn a_request_names_the_offered_address_and_the_server_that_offered_it() {
        let offer = Offer {
            yiaddr: [192, 168, 76, 15],
            server_id: Some([192, 168, 76, 2]),
            ..Offer::none()
        };
        let mut buf = [0u8; BOOTP_MIN_LEN];
        let w = write_request(&mut buf, [2, 0, 0, 0, 0, 7], XID, &offer).unwrap();
        assert_eq!(
            (w[0], &w[4..8], &w[236..240]),
            (OP_REQUEST, &XID.to_be_bytes()[..], &COOKIE[..])
        );
        assert_eq!(&w[240..243], &[OPT_MSG_TYPE, 1, MSG_REQUEST]);
        assert_eq!(&w[243..249], &[OPT_REQUESTED_ADDR, 4, 192, 168, 76, 15]);
        assert_eq!(&w[249..255], &[OPT_SERVER_ID, 4, 192, 168, 76, 2]);
        assert_eq!(
            &w[255..263],
            &[
                OPT_PARAMS,
                6,
                OPT_SUBNET,
                OPT_ROUTER,
                OPT_DNS,
                OPT_LEASE_TIME,
                OPT_RENEW_TIME,
                OPT_REBIND_TIME
            ]
        );
        assert_eq!(w[263], OPT_END);
        assert!(write_request(&mut [0u8; 64], [0; 6], XID, &offer).is_none());
    }

    #[test]
    fn only_an_ack_takes_the_lease_and_a_nak_is_refused_by_name() {
        let ack = offer_bytes(
            XID,
            [192, 168, 76, 15],
            &[
                (OPT_MSG_TYPE, vec![MSG_ACK]),
                (OPT_ROUTER, four([192, 168, 76, 2])),
                (
                    OPT_DNS,
                    [four([192, 168, 76, 3]), four([1, 1, 1, 1])].concat(),
                ),
                (OPT_LEASE_TIME, vec![0, 1, 0x51, 0x80]),
            ],
        );
        let l = parse_ack(&ack, XID).expect("an ACK parses");
        assert_eq!(
            (l.yiaddr, l.router, l.dns, l.lease_secs),
            (
                [192, 168, 76, 15],
                Some([192, 168, 76, 2]),
                Some([192, 168, 76, 3]),
                Some(86_400)
            )
        );
        assert_eq!(parse_offer(&ack, XID), Err(DhcpError::NotAnOffer));
        assert_eq!(parse_ack(&ack, XID ^ 1), Err(DhcpError::XidMismatch));
        let offer = offer_bytes(XID, [192, 168, 76, 15], &[(OPT_MSG_TYPE, vec![MSG_OFFER])]);
        assert_eq!(parse_ack(&offer, XID), Err(DhcpError::NotAnOffer));
        let nak = offer_bytes(XID, [0; 4], &[(OPT_MSG_TYPE, vec![MSG_NAK])]);
        assert_eq!(parse_ack(&nak, XID), Err(DhcpError::Nak));
        // A name-server option that is not whole addresses is skipped, not half-read.
        let odd = offer_bytes(
            XID,
            [10, 0, 0, 9],
            &[
                (OPT_MSG_TYPE, vec![MSG_ACK]),
                (OPT_DNS, vec![1, 2, 3, 4, 5]),
            ],
        );
        assert_eq!(parse_ack(&odd, XID).map(|l| l.dns), Ok(None));
    }
}

#[cfg(test)]
mod lease_tests {
    use super::*;
    use crate::virtionet::{keep_lease, take_lease, Addressing, LeaseEvent};
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::Cell;

    const MAC: [u8; 6] = [2, 0, 0, 0, 0, 7];
    const SERVER: [u8; 4] = [10, 0, 2, 2];
    const OTHER: [u8; 4] = [10, 0, 2, 9];
    const IP: [u8; 4] = [10, 0, 2, 15];
    const S: u64 = NS_PER_SEC;
    const LEASE: u32 = 1000;

    /// How the simulated server treats one question.
    #[derive(Clone, Copy)]
    struct Server {
        id: [u8; 4],
        kind: u8,
        secs: u32,
        ip: [u8; 4],
        /// Echo the question's transaction id and hardware address, or not.
        xid_off: u32,
        mac_off: u8,
        /// Options 58 and 59, when the server sends them.
        times: Option<(u32, u32)>,
    }

    const GOOD: Server = Server {
        id: SERVER,
        kind: MSG_ACK,
        secs: LEASE,
        ip: IP,
        xid_off: 0,
        mac_off: 0,
        times: None,
    };

    /// The reply frame to the question in `q`: Ethernet, IPv4, UDP to port 68.
    fn reply(q: &[u8], s: Server) -> Vec<u8> {
        let p = &q[14 + 20 + 8..];
        let asked = p[242];
        let mut b = vec![0u8; BOOTP_MIN_LEN];
        b[0] = OP_REPLY;
        let xid = u32::from_be_bytes([p[4], p[5], p[6], p[7]]) ^ s.xid_off;
        b[4..8].copy_from_slice(&xid.to_be_bytes());
        b[28..34].copy_from_slice(&p[28..34]);
        b[28] ^= s.mac_off;
        if s.kind != MSG_NAK {
            b[16..20].copy_from_slice(&s.ip);
        }
        b[236..240].copy_from_slice(&COOKIE);
        let kind = if asked == MSG_DISCOVER {
            MSG_OFFER
        } else {
            s.kind
        };
        let mut at = 240;
        for (k, v) in [
            (OPT_MSG_TYPE, &[kind][..]),
            (OPT_SERVER_ID, &s.id),
            (OPT_LEASE_TIME, &s.secs.to_be_bytes()),
        ] {
            b[at] = k;
            b[at + 1] = v.len() as u8;
            b[at + 2..at + 2 + v.len()].copy_from_slice(v);
            at += 2 + v.len();
        }
        if let Some((t1, t2)) = s.times {
            for (k, v) in [(OPT_RENEW_TIME, t1), (OPT_REBIND_TIME, t2)] {
                b[at] = k;
                b[at + 1] = 4;
                b[at + 2..at + 6].copy_from_slice(&v.to_be_bytes());
                at += 6;
            }
        }
        b[at] = OPT_END;
        let mut f = vec![0u8; 14 + 20 + 8 + BOOTP_MIN_LEN];
        f[6..12].copy_from_slice(&[2, 0, 0, 0, 0, s.id[3]]);
        f[12] = 0x08;
        let n =
            crate::udpv4::build_datagram(&mut f[14..], 1, s.id, IP, SERVER_PORT, CLIENT_PORT, &b)
                .unwrap()
                .len();
        f.truncate(14 + n);
        f
    }

    /// One step against `servers`, who all answer; returns the event and the frame sent last.
    fn step(
        cell: &Cell<Addressing>,
        now: u64,
        force: bool,
        servers: &[Server],
    ) -> (Option<LeaseEvent>, Vec<u8>) {
        let mut sent = Vec::new();
        let event = keep_lease(
            MAC,
            cell,
            force,
            || now,
            |q, accept| {
                sent = q.to_vec();
                servers.iter().find_map(|s| accept(&reply(q, *s)))
            },
        );
        (event, sent)
    }

    fn leased() -> Cell<Addressing> {
        let (_, a) = take_lease(MAC, 7, Addressing::QEMU_USER, 0, |q, accept| {
            accept(&reply(q, GOOD))
        })
        .unwrap();
        Cell::new(a)
    }

    fn phase(c: &Cell<Addressing>, now: u64) -> Phase {
        c.get().lease.phase(now)
    }

    #[test]
    fn nothing_is_sent_before_t1_and_renewal_is_a_unicast_to_the_server() {
        let c = leased();
        assert_eq!(phase(&c, 499 * S), Phase::Bound);
        let (e, sent) = step(&c, 499 * S, false, &[GOOD]);
        assert!(e.is_none() && sent.is_empty());

        let (e, sent) = step(&c, 500 * S, false, &[GOOD]);
        assert_eq!(
            e,
            Some(LeaseEvent::Renewed {
                server: SERVER,
                secs: 1000
            })
        );
        assert_eq!(&sent[0..6], &[2, 0, 0, 0, 0, 2], "the server's station");
        assert_eq!((&sent[26..30], &sent[30..34]), (&IP[..], &SERVER[..]));
        let p = &sent[42..];
        assert_eq!(&p[12..16], &IP, "ciaddr");
        assert_eq!(u16::from_be_bytes([p[10], p[11]]), 0, "no broadcast flag");
        assert_eq!(&p[240..244], &[OPT_MSG_TYPE, 1, MSG_REQUEST, OPT_PARAMS]);
        assert_eq!(phase(&c, 999 * S), Phase::Bound, "counted from the renewal");
    }

    #[test]
    fn lost_answers_are_retried_then_rebound_by_broadcast_then_the_address_goes() {
        let c = leased();
        assert_eq!(step(&c, 500 * S, false, &[]).0, Some(LeaseEvent::Silent));
        // Half of what is left before T2 (875 s).
        assert_eq!(step(&c, 686 * S, false, &[GOOD]).0, None);
        assert_eq!(step(&c, 688 * S, false, &[]).0, Some(LeaseEvent::Silent));
        // A server that was not chosen is not heard while renewing.
        let other = Server { id: OTHER, ..GOOD };
        assert_eq!(
            step(&c, 800 * S, false, &[other]).0,
            Some(LeaseEvent::Silent)
        );
        assert_eq!(c.get().lease.server, Some(SERVER));
        // At T2 the question is a broadcast, and any server may answer it.
        let (e, sent) = step(&c, 875 * S, false, &[]);
        assert_eq!(e, Some(LeaseEvent::Silent));
        assert_eq!(
            (&sent[0..6], &sent[30..34]),
            (&[0xff; 6][..], &[255; 4][..])
        );
        let spare = Cell::new(c.get());
        assert_eq!(
            step(&spare, 940 * S, false, &[other]).0,
            Some(LeaseEvent::Renewed {
                server: OTHER,
                secs: 1000
            })
        );
        // Nobody at all: the address goes when the lease does, and only then.
        assert!(c.get().leased);
        assert_eq!(
            step(&c, 1000 * S, false, &[GOOD]).0,
            Some(LeaseEvent::Expired)
        );
        assert_eq!((c.get().ip, c.get().leased), ([0; 4], false));
        assert_eq!(phase(&c, 1000 * S), Phase::Lost);
    }

    #[test]
    fn a_lost_address_is_asked_for_again_with_a_bounded_back_off() {
        let c = leased();
        step(&c, 2000 * S, false, &[]);
        let mut now = 2000 * S;
        let mut waits = Vec::new();
        for _ in 0..7 {
            assert_eq!(step(&c, now, false, &[]).0, Some(LeaseEvent::Silent));
            let from = now;
            while c.get().lease.due(now, false).is_none() {
                now += S;
            }
            waits.push((now - from) / S);
        }
        assert_eq!(waits, [4, 8, 16, 32, 64, 64, 64]);
        let (e, _) = step(&c, now, false, &[GOOD]);
        assert_eq!(e, Some(LeaseEvent::Acquired { ip: IP, secs: 1000 }));
        assert_eq!(phase(&c, now), Phase::Bound);
    }

    #[test]
    fn a_nak_takes_the_address_and_only_our_own_answer_counts() {
        let nak = Server {
            kind: MSG_NAK,
            ..GOOD
        };
        for stranger in [
            Server { xid_off: 1, ..nak },
            Server { mac_off: 1, ..nak },
            Server { id: OTHER, ..nak },
            Server { ip: OTHER, ..GOOD },
        ] {
            let c = leased();
            assert_eq!(
                step(&c, 500 * S, false, &[stranger]).0,
                Some(LeaseEvent::Silent)
            );
            assert_eq!(c.get().ip, IP);
        }
        let c = leased();
        assert_eq!(
            step(&c, 500 * S, false, &[nak]).0,
            Some(LeaseEvent::Refused)
        );
        assert_eq!((c.get().ip, phase(&c, 500 * S)), ([0; 4], Phase::Lost));
        assert_eq!(step(&c, 503 * S, false, &[GOOD]).0, None, "not at once");
        assert!(matches!(
            step(&c, 504 * S, false, &[GOOD]).0,
            Some(LeaseEvent::Acquired { .. })
        ));
    }

    #[test]
    fn absurd_lease_values_are_refused_or_bounded() {
        let with = |secs, t1, t2| {
            let ack = Offer {
                lease_secs: secs,
                renew_secs: t1,
                rebind_secs: t2,
                ..Offer::none()
            };
            Lease::granted(0, &ack, [0; 6])
        };
        for refused in [None, Some(0), Some(1), Some(MIN_LEASE_SECS - 1)] {
            assert_eq!(with(refused, None, None), None);
        }
        let ever = with(Some(u32::MAX), None, None).unwrap();
        assert_eq!(ever.remaining_secs(0), u64::from(MAX_LEASE_SECS));
        let good = with(Some(1000), Some(100), Some(200)).unwrap();
        assert_eq!(
            (good.phase(100 * S), good.phase(200 * S)),
            (Phase::Renewing, Phase::Rebinding)
        );
        // Out of order, past the lease, or a T1 that would hammer the server: the defaults.
        for (a, b) in [(900, 800), (100, 5000), (1, 200), (0, 0)] {
            let l = with(Some(1000), Some(a), Some(b)).unwrap();
            assert_eq!(
                (l.phase(499 * S), l.phase(500 * S)),
                (Phase::Bound, Phase::Renewing)
            );
            assert_eq!(l.phase(875 * S), Phase::Rebinding);
        }
    }

    #[test]
    fn the_servers_own_t1_and_t2_are_read_from_its_ack() {
        let early = Server {
            times: Some((100, 200)),
            ..GOOD
        };
        let (_, a) = take_lease(MAC, 7, Addressing::QEMU_USER, 0, |q, accept| {
            accept(&reply(q, early))
        })
        .unwrap();
        assert_eq!(
            (
                a.lease.phase(99 * S),
                a.lease.phase(100 * S),
                a.lease.phase(200 * S)
            ),
            (Phase::Bound, Phase::Renewing, Phase::Rebinding)
        );
    }

    #[test]
    fn a_question_about_us_is_answered_while_the_ack_is_waited_for() {
        let question = crate::netguard::arp_request([2, 0, 0, 0, 0, 2], SERVER, IP);
        let mut wire = vec![question.to_vec(), vec![0u8; 60]].into_iter();
        let mut answers = 0;
        let now = Cell::new(0);
        let got = crate::virtionet::lease_wait(
            (MAC, IP),
            &|f| (f == [0u8; 60]).then(Offer::none),
            || now.get(),
            |heard| {
                now.set(now.get() + 1);
                wire.next().and_then(|f| heard(&f))
            },
            |_| answers += 1,
        );
        assert_eq!((got, answers), (Some(Offer::none()), 1));
        // A silent wire ends the wait.
        let quiet = crate::virtionet::lease_wait(
            (MAC, IP),
            &|_| None,
            || now.get(),
            |_| {
                now.set(now.get() + S);
                None
            },
            |_| {},
        );
        assert_eq!(quiet, None);
    }

    #[test]
    fn only_a_lost_lease_refuses_a_conversation() {
        for p in [
            Phase::Static,
            Phase::Bound,
            Phase::Renewing,
            Phase::Rebinding,
        ] {
            assert_eq!(usable(p), Ok(()));
        }
        assert_eq!(usable(Phase::Lost), Err(NO_LEASE));
    }

    #[test]
    fn a_forced_renewal_asks_at_once_and_a_static_machine_never_expires() {
        let c = leased();
        assert!(matches!(
            step(&c, S, true, &[GOOD]).0,
            Some(LeaseEvent::Renewed { .. })
        ));
        let fixed = Cell::new(Addressing::QEMU_USER);
        assert_eq!(step(&fixed, u64::MAX, false, &[GOOD]).0, None);
        assert_eq!(fixed.get(), Addressing::QEMU_USER);
    }
}
