//! Where a TCP connection meets a real network device (REQ-NET-005, ADR-139).
//!
//! [`crate::tcpconn::Connection`] is deliberately deviceless: it is fed parsed segments and hands
//! back bytes to transmit. Something has to carry those bytes, and this module is that something —
//! kept apart from both the driver and the state machine so that:
//!
//! * the connection stays provable with no hardware attached (ADR-138),
//! * the driver stays a driver, with no opinion about handshakes or retransmission,
//! * and the pump that joins them is itself provable, over a link that is a test double.
//!
//! The link is a trait with three methods, which is all a TCP client needs from a network: send an
//! IPv4 datagram, wait for one addressed to us, and say what our own address is.
//!
//! ## The budget is the point
//!
//! Every loop here is bounded. A network is the one place in this kernel where "wait until it
//! answers" means "wait forever, on a peer's decision", so [`exchange`] takes a budget of poll
//! turns and returns a named refusal when it is spent. A caller that wants to wait longer asks for
//! more turns; nobody gets to wait indefinitely by accident.

use crate::crypto::hmac_sha256;
use crate::netguard::SECRET_LEN;
use crate::tcp::{build_segment, parse_tcp, Segment, TcpView, ACK, FIN, RST, SYN};
use crate::tcpconn::{no_such_peer, Connection, TcpEvent, TcpState, RECV_CAP, TX_BUF_MIN};
use crate::udpv4::parse_ipv4;

/// What a TCP client needs from a network device. Implemented by the virtio-net driver on a live
/// machine, and by a test double in this module's own suite.
pub trait Ipv4Link {
    /// Put one complete IPv4 datagram on the wire.
    fn send_ipv4(&self, datagram: &[u8]) -> Result<(), LinkError>;

    /// Wait up to `spins` device polls for one IPv4 datagram of `protocol` addressed to us,
    /// copying it into `out` and returning its length. `Ok(0)` means nothing arrived in time,
    /// which is a normal turn of the pump rather than a failure.
    fn recv_ipv4(&self, spins: u64, protocol: u8, out: &mut [u8]) -> Result<usize, LinkError>;

    /// This machine's own IPv4 address on that link.
    fn local_ip(&self) -> [u8; 4];
}

/// Why the link or the exchange could not continue. Each is a distinct fact; none is "error".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// The device refused the frame, or the frame was longer than the link allows.
    Device,
    /// The datagram did not fit the caller's buffer.
    TooLong,
    /// The budget of poll turns is spent. The peer may still be alive; we stopped asking.
    BudgetSpent,
    /// The connection ended before the exchange finished, for the connection's own reason.
    ConnectionEnded,
}

/// What one exchange achieved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Exchange {
    /// Bytes of the reply copied out.
    pub received: usize,
    /// Segments this side put on the wire.
    pub sent_segments: u64,
    /// Segments accepted from the peer.
    pub recv_segments: u64,
    /// Poll turns actually used, so a caller can see how close it came to its budget.
    pub turns: u64,
}

/// How an exchange is tuned: the initial sequence number the platform chose, how many poll turns
/// it may take, and how long one turn waits on the device. Grouped into a value because these three
/// are a policy, and a policy is easier to state once than to thread through every call site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The initial sequence number. Unpredictable on a real network, and therefore the platform's
    /// choice rather than this module's (ADR-138).
    pub iss: u32,
    /// Poll turns the exchange may take before it says so and stops.
    pub budget: u64,
    /// Device polls one turn waits for a datagram.
    pub spins_per_turn: u64,
}

/// Run one request/response exchange to completion: open the connection, send `request`, collect
/// the reply into `reply` until the peer closes or the budget is spent, then close.
///
/// `now` is the caller's clock in whatever units the connection's retransmission timeout uses. It
/// is a closure rather than a parameter because a pump that cannot observe time passing cannot
/// retransmit, and a pump that reads a clock directly is a pump that cannot be tested.
///
/// Returns what the exchange achieved, or the named reason it stopped. A short reply is not an
/// error: a peer is allowed to say less than the buffer holds.
pub fn exchange<L: Ipv4Link + ?Sized>(
    link: &L,
    conn: &mut Connection,
    plan: Plan,
    request: &[u8],
    reply: &mut [u8],
    now: &mut dyn FnMut() -> u64,
) -> Result<Exchange, LinkError> {
    let mut tx = [0u8; TX_BUF_MIN];
    let mut rx = [0u8; TX_BUF_MIN];
    let mut out = Exchange::default();

    conn.open(plan.iss, now())
        .map_err(|_| LinkError::ConnectionEnded)?;
    let mut offered = 0usize;
    let mut requested = false;
    let mut closing = false;

    for turn in 0..plan.budget {
        out.turns = turn + 1;

        // Stage the request as soon as the handshake allows it. Staging before then is how a
        // stack loses the first bytes of every conversation it has.
        if !requested && conn.state() == TcpState::Established {
            offered += conn.send(&request[offered..]).unwrap_or(0);
            if offered == request.len() {
                requested = true;
            }
        }

        // Everything this side owes the wire, one segment per turn.
        while let Some(n) = conn.poll_transmit(now(), &mut tx) {
            link.send_ipv4(&tx[..n])?;
            out.sent_segments += 1;
        }

        match conn.state() {
            TcpState::Closed => {
                // Ended by the peer (a reset) or by the budget inside the connection itself.
                return if out.received > 0 {
                    Ok(out)
                } else {
                    Err(LinkError::ConnectionEnded)
                };
            }
            TcpState::TimeWait => return Ok(out),
            _ => {}
        }

        let n = link.recv_ipv4(plan.spins_per_turn, crate::tcp::PROTOCOL_TCP, &mut rx)?;
        if n > 0 {
            if let Ok(ip) = parse_ipv4(&rx[..n]) {
                if ip.dst == link.local_ip() {
                    if let Ok(view) = parse_tcp(&ip) {
                        let before = conn.readable();
                        let event = conn.on_segment(&view, now());
                        if !matches!(event, TcpEvent::Refused(_)) {
                            out.recv_segments += 1;
                        }
                        if conn.readable() > before || matches!(event, TcpEvent::PeerClosed) {
                            out.received += conn.recv(&mut reply[out.received..]);
                        }
                        if matches!(event, TcpEvent::Ended(_)) {
                            return if out.received > 0 {
                                Ok(out)
                            } else {
                                Err(LinkError::ConnectionEnded)
                            };
                        }
                    }
                }
            }
        }

        // Once the request is out and acknowledged, this side has nothing more to say. Closing
        // here rather than at the end means the peer learns it can stop waiting for us.
        if requested && !closing && conn.unacked() == 0 {
            closing = true;
            let _ = conn.close();
        }
    }
    if out.received > 0 {
        // The budget ran out, but the peer did answer. Saying "spent" here would throw away bytes
        // that are already in the caller's buffer.
        return Ok(out);
    }
    Err(LinkError::BudgetSpent)
}

/// What a TCP listener needs from the network device (ADR-276). A client chooses its peer and
/// resolves it once; a listener learns who its peer is from the first datagram, so it receives
/// from any station and answers the one that spoke.
pub trait ServerLink {
    /// Wait up to `spins` device polls for one IPv4 datagram of `protocol` addressed to this
    /// machine, from any station, answering address-resolution questions about this machine
    /// meanwhile (a peer cannot send its first packet until it knows where this machine is).
    /// Returns the datagram's length in `out` and the hardware address it came from; `None`
    /// when nothing arrived in time.
    fn recv_from(
        &self,
        spins: u64,
        protocol: u8,
        out: &mut [u8],
    ) -> Result<Option<(usize, [u8; 6])>, LinkError>;

    /// Put one complete IPv4 datagram on the wire, to `station`.
    fn send_to(&self, station: [u8; 6], datagram: &[u8]) -> Result<(), LinkError>;

    /// This machine's own IPv4 address on the link.
    fn local_ip(&self) -> [u8; 4];
}

/// How long a listener waits, in the caller's own clock ticks, which are what make a wait mean
/// the same on a fast machine and a slow one; and in poll turns, which bound it where the clock
/// does not move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServePlan {
    /// Poll turns in all.
    pub budget: u64,
    /// Device polls one turn waits for a frame.
    pub spins_per_turn: u64,
    /// Ticks to wait for a peer while nobody has called.
    pub ticks: u64,
    /// Ticks a peer that completed the handshake has to be served in, restarted when its answer
    /// is ready. One that overstays is reset.
    pub peer_ticks: u64,
}

/// What one received Ethernet frame is to a listener.
pub enum Arrival {
    /// A station asked where this machine is; this is the answer it is owed.
    Question([u8; crate::netguard::ARP_FRAME_LEN]),
    /// An IPv4 datagram for this machine, copied out: its length and the station it came from.
    Datagram(usize, [u8; 6]),
}

/// Classify one received frame for a listener at `ip`/`mac`: an address-resolution question
/// about this machine, an IPv4 datagram of `protocol` addressed to it (copied into `out` at
/// its own declared length, never the frame's), or nothing this listener wants.
pub fn arrival(
    frame: &[u8],
    mac: [u8; 6],
    ip: [u8; 4],
    protocol: u8,
    out: &mut [u8],
) -> Option<Arrival> {
    use crate::netguard::ETH_HDR_LEN;
    if let Some(answer) = crate::netguard::arp_answer(frame, mac, ip) {
        return Some(Arrival::Question(answer));
    }
    if frame.len() < ETH_HDR_LEN || frame[12..14] != crate::netguard::ETHERTYPE_IPV4_BYTES {
        return None;
    }
    let body = &frame[ETH_HDR_LEN..];
    let datagram = parse_ipv4(body).ok()?;
    if datagram.protocol != protocol || datagram.dst != ip {
        return None;
    }
    let total = u16::from_be_bytes([body[2], body[3]]) as usize;
    if total > body.len() || total > out.len() {
        return None;
    }
    out[..total].copy_from_slice(&body[..total]);
    let mut from = [0u8; 6];
    from.copy_from_slice(&frame[6..12]);
    Some(Arrival::Datagram(total, from))
}

/// What serving one peer achieved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Served {
    /// Who called.
    pub peer: [u8; 4],
    pub peer_port: u16,
    /// Bytes of the peer's request copied out.
    pub received: usize,
    pub sent_segments: u64,
    pub recv_segments: u64,
    pub turns: u64,
    /// Segments refused by name: not a bare SYN while listening, not this peer's once one was
    /// taken, outside the window.
    pub refused: u64,
    /// Handshakes begun by a peer and never finished, each of which held the port until its
    /// SYN+ACK went unanswered through the retransmission budget or the peer reset it.
    pub half_open_dropped: u64,
}

/// What a served peer is answered with.
pub enum Answer<'a> {
    /// The same bytes, whatever was asked.
    Fixed(&'a [u8]),
    /// Computed from the request once it is whole: the function writes into the buffer and
    /// returns how many bytes it wrote. The buffer is the caller's, so a server that answers
    /// peer after peer allocates it once.
    Computed(&'a mut [u8], &'a mut dyn FnMut(&[u8], &mut [u8]) -> usize),
}

/// Connection slots a listener keeps: one peer being answered and the rest waiting or mid-handshake.
/// Fixed, so what peers can make this machine hold is fixed too (about 3.3 KB a slot).
pub const LISTEN_BACKLOG: usize = 4;

/// A SYN cookie's time counter advances once in this many initial retransmission timeouts (16 s at
/// the console's 200 ms). The current and the previous count are accepted, so a cookie lives one to
/// two periods.
pub const COOKIE_PERIOD_RTOS: u64 = 80;
/// Resets to acknowledgements of nothing this listener holds: at most this many per window.
pub const RESET_BURST: u32 = 4;
/// That window, in initial retransmission timeouts (1 s at the console's 200 ms).
pub const RESET_WINDOW_RTOS: u64 = 5;

/// How long an established peer whose request is not whole may make no progress before a newly
/// proved peer may take its slot (ADR-305), in initial retransmission timeouts: 3 s at the
/// console's 200 ms. A client sends its request right after the handshake, and 3 s covers a lost
/// segment's first retransmissions.
pub const REQUEST_GRACE_RTOS: u64 = 15;
/// Progress is this many further bytes of the request, taken in order, inside one grace: about
/// 11 bytes a second. A retransmitted or out-of-order byte is never taken, so it does not count.
pub const REQUEST_PROGRESS_BYTES: usize = 32;

/// An address holding this many slots gives one up to an address that holds none (ADR-305).
pub const SHARE_YIELDS_AT: usize = 2;

/// Whether the request this connection holds is whole, for a caller whose buffer holds `cap`.
fn request_whole(c: &Connection, cap: usize) -> bool {
    let got = c.received();
    match c.state() {
        TcpState::CloseWait => true,
        TcpState::Established => got.len() >= cap.min(RECV_CAP) || got.contains(&b'\n'),
        _ => false,
    }
}

/// What [`Listener::deliver`] did with a segment.
enum Delivery {
    /// A slot's connection saw it.
    Slot(usize, TcpEvent),
    /// No slot holds anything for it, and `tx[..n]` is owed to the station it came from.
    Reply(usize),
    /// The segment was refused, and `tx[..n]` is the reset that says so.
    Reset(usize),
    /// A proved peer took an established peer's slot (ADR-305): `tx[..n]` is the reset owed to
    /// the displaced peer, at `station`.
    Displaced(usize, [u8; 6]),
    /// Dropped.
    Dropped,
}

struct Slot {
    conn: Connection,
    /// The hardware address this peer's frames come from.
    station: [u8; 6],
    /// Admission order: the oldest half-open is replaced first, the oldest whole request served first.
    order: u64,
    /// When the SYN was admitted.
    called: u64,
    /// When the peer completed the handshake; `None` until then.
    since: Option<u64>,
    /// When the request last made progress, and the bytes it held then (ADR-305).
    heard: u64,
    marked: usize,
    /// Its request was taken to be answered: the slot gives way to nobody.
    answering: bool,
}

impl Slot {
    fn free(&self) -> bool {
        matches!(
            self.conn.state(),
            TcpState::Closed | TcpState::Listen | TcpState::TimeWait
        )
    }

    fn half_open(&self) -> bool {
        self.conn.state() == TcpState::SynReceived
    }

    /// The handshake is complete and the connection is not over.
    fn taken(&self) -> bool {
        !self.free() && !self.half_open()
    }
}

/// A port with a fixed backlog (ADR-289). It outlives a [`serve`] call, so a peer that called while
/// another was being answered is answered by the next one.
///
/// With a cookie key (ADR-295) a SYN replaces nothing: see [`Listener::set_cookie_key`]. Without
/// one:
///
/// Admission: a free slot, else the OLDEST half-open one is replaced; an established peer is never
/// replaced. Dropping the new SYN instead would let a flood that never stops retake every slot as
/// it expires, so a real peer would have to win a race. Replacing means a real peer is in as long
/// as fewer than [`LISTEN_BACKLOG`] strangers' SYNs arrive between its SYN and its acknowledgement.
///
/// ADR-305 narrows "never replaced" above, with a cookie key only: when no slot is free or
/// half-open, a peer that returned its cookie takes the slot of an established peer that
/// [`Listener::victim`] names.
pub struct Listener {
    slots: [Slot; LISTEN_BACKLOG],
    admitted: u64,
    /// Handshakes begun and never finished: expired, reset by the peer, or replaced.
    pub half_open_dropped: u64,
    /// Established peers reset because their time ran out.
    pub overstayed: u64,
    /// Established peers reset so that another proved peer could have their slot.
    pub displaced: u64,
    /// The request length at which the current caller of [`serve`] takes a request as whole.
    whole_at: usize,
    /// Segments put on the wire.
    pub segments_out: u64,
    /// Keys the SYN cookies; `None` on a machine with no entropy.
    cookie_key: Option<[u8; SECRET_LEN]>,
    /// SYNs answered without keeping anything, because no slot was free.
    pub cookies_sent: u64,
    /// Acknowledgements of no held connection that carried no valid cookie.
    pub cookies_refused: u64,
    /// Resets sent to those, and the window they are counted in.
    pub resets_sent: u64,
    reset_since: u64,
    reset_count: u32,
}

impl Listener {
    pub fn new(local: [u8; 4], port: u16, rto: u64) -> Self {
        Listener {
            slots: core::array::from_fn(|_| Slot {
                conn: Connection::listener(local, port, rto),
                station: [0; 6],
                order: 0,
                called: 0,
                since: None,
                heard: 0,
                marked: 0,
                answering: false,
            }),
            admitted: 0,
            half_open_dropped: 0,
            overstayed: 0,
            displaced: 0,
            whole_at: RECV_CAP,
            segments_out: 0,
            cookie_key: None,
            cookies_sent: 0,
            cookies_refused: 0,
            resets_sent: 0,
            reset_since: 0,
            reset_count: 0,
        }
    }

    /// Turn SYN cookies on (ADR-295). The key must come from an entropy source: whoever can guess
    /// it can open connections from addresses that are not theirs, so a machine without one passes
    /// `None` and keeps ADR-289's replacement.
    ///
    /// With a key, the initial sequence number of every SYN+ACK is the cookie, a SYN never
    /// replaces a half-open connection, a SYN that finds no free slot is answered statelessly, and
    /// the acknowledgement that returns the cookie takes a free slot or the oldest half-open one.
    pub fn set_cookie_key(&mut self, key: Option<[u8; SECRET_LEN]>) {
        self.cookie_key = key;
    }

    /// The keyed hash of everything a handshake fixes, and the coarse time `count`.
    fn cookie(&self, key: &[u8; SECRET_LEN], view: &TcpView<'_>, peer_isn: u32, count: u64) -> u32 {
        let mut m = [0u8; 24];
        m[0..4].copy_from_slice(&view.src);
        m[4..8].copy_from_slice(&self.slots[0].conn.local());
        m[8..10].copy_from_slice(&view.sport.to_be_bytes());
        m[10..12].copy_from_slice(&view.dport.to_be_bytes());
        m[12..16].copy_from_slice(&peer_isn.to_be_bytes());
        m[16..24].copy_from_slice(&count.to_be_bytes());
        let d = hmac_sha256(key, &m);
        u32::from_be_bytes([d[0], d[1], d[2], d[3]])
    }

    fn cookie_count(&self, now: u64) -> u64 {
        now / self.slots[0]
            .conn
            .rto_floor()
            .saturating_mul(COOKIE_PERIOD_RTOS)
    }

    /// A fresh connection that has taken `view` as its peer's SYN.
    fn fresh(&self, view: &TcpView<'_>, iss: u32, now: u64) -> Option<Connection> {
        let like = &self.slots[0].conn;
        let mut fresh = Connection::listener(like.local(), like.local_port(), like.rto_floor());
        fresh.listen().ok()?;
        (fresh.accept(view, iss, now) == TcpEvent::Incoming).then_some(fresh)
    }

    fn oldest_half_open(&self) -> Option<usize> {
        (0..LISTEN_BACKLOG)
            .filter(|&i| self.slots[i].half_open())
            .min_by_key(|&i| self.slots[i].order)
    }

    fn place(&mut self, i: usize, conn: Connection, station: [u8; 6], now: u64) {
        if self.slots[i].half_open() {
            self.half_open_dropped += 1;
        }
        self.admitted += 1;
        self.slots[i] = Slot {
            conn,
            station,
            order: self.admitted,
            called: now,
            since: None,
            heard: now,
            marked: 0,
            answering: false,
        };
    }

    /// Start the clock of every newly established peer, and restart it for one whose request grew
    /// by [`REQUEST_PROGRESS_BYTES`] since it last did.
    fn note_progress(&mut self, now: u64) {
        for slot in self.slots.iter_mut().filter(|s| s.taken()) {
            let got = slot.conn.received().len();
            if slot.since.is_none() {
                slot.since = Some(now);
                (slot.heard, slot.marked) = (now, got);
            } else if got >= slot.marked + REQUEST_PROGRESS_BYTES {
                (slot.heard, slot.marked) = (now, got);
            }
        }
    }

    /// The established peer that gives way to a proved peer at `src` (ADR-305), if any does.
    /// Two reasons, and never the peer being answered:
    /// its request is not whole and made no progress for [`REQUEST_GRACE_RTOS`]; or `src` holds
    /// no slot and the victim's address holds two or more. An address's only slot is therefore
    /// taken for silence alone. Silent peers go first, then the address holding most, then an
    /// unfinished request, then the longest without progress.
    fn victim(&self, src: [u8; 4], now: u64) -> Option<usize> {
        let held = |address: [u8; 4]| {
            self.slots
                .iter()
                .filter(|s| s.taken() && s.conn.peer().0 == address)
                .count()
        };
        let grace = self.slots[0]
            .conn
            .rto_floor()
            .saturating_mul(REQUEST_GRACE_RTOS);
        let newcomer = held(src) == 0;
        (0..LISTEN_BACKLOG)
            .filter_map(|i| {
                let s = &self.slots[i];
                if !s.taken() || s.answering {
                    return None;
                }
                let unfinished = !request_whole(&s.conn, self.whole_at);
                let silent = s.conn.state() == TcpState::Established
                    && unfinished
                    && s.since.is_some()
                    && now.saturating_sub(s.heard) >= grace;
                let share = held(s.conn.peer().0);
                (silent || (newcomer && share >= SHARE_YIELDS_AT))
                    .then_some((i, (silent, share, unfinished, u64::MAX - s.heard)))
            })
            .max_by_key(|&(_, rank)| rank)
            .map(|(i, _)| i)
    }

    /// Tell a peer that believes in a connection this listener does not hold (RFC 793: the reset
    /// takes its sequence number from the acknowledgement), at a bounded rate.
    fn reset_unknown(&mut self, view: &TcpView<'_>, now: u64, tx: &mut [u8]) -> Delivery {
        let window = self.slots[0]
            .conn
            .rto_floor()
            .saturating_mul(RESET_WINDOW_RTOS);
        if now.saturating_sub(self.reset_since) >= window {
            self.reset_since = now;
            self.reset_count = 0;
        }
        if self.reset_count >= RESET_BURST {
            return Delivery::Dropped;
        }
        let reset = Segment {
            seq: view.ack,
            ack: 0,
            flags: RST,
            window: 0,
            payload: &[],
        };
        let local = self.slots[0].conn.local();
        match build_segment(tx, 0, local, view.src, view.dport, view.sport, &reset) {
            Some(wire) => {
                self.reset_count += 1;
                self.resets_sent += 1;
                Delivery::Reset(wire.len())
            }
            None => Delivery::Dropped,
        }
    }

    pub fn local_port(&self) -> u16 {
        self.slots[0].conn.local_port()
    }

    /// No peer holds a slot, not even half of one.
    pub fn idle(&self) -> bool {
        self.slots.iter().all(Slot::free)
    }

    /// Reset every peer still holding a slot, for a port about to close: each is told.
    pub fn shutdown<L: ServerLink + ?Sized>(&mut self, link: &L) -> Result<(), LinkError> {
        let mut tx = [0u8; TX_BUF_MIN];
        for slot in &mut self.slots {
            if let Some(n) = slot.conn.abort(&mut tx) {
                link.send_to(slot.station, &tx[..n])?;
                self.segments_out += 1;
            }
        }
        Ok(())
    }

    /// Give one segment to the connection it belongs to, by remote address and port. A segment of
    /// no known peer may open a connection (a bare SYN, or an acknowledgement returning a cookie)
    /// or be reset; anything else from it touches no slot.
    fn deliver(
        &mut self,
        view: &TcpView<'_>,
        station: [u8; 6],
        iss: &mut dyn FnMut([u8; 4], u16) -> u32,
        now: u64,
        tx: &mut [u8],
    ) -> Delivery {
        let bare_syn = view.flags & (SYN | ACK | RST | FIN) == SYN;
        let known = self.slots.iter().position(|s| {
            !matches!(s.conn.state(), TcpState::Closed | TcpState::Listen)
                && s.conn.peer() == (view.src, view.sport)
        });
        if let Some(i) = known {
            // A new SYN on a finished pair is a new connection; anything else belongs to the old.
            if !(bare_syn && self.slots[i].conn.state() == TcpState::TimeWait) {
                let half_open = self.slots[i].half_open();
                let event = self.slots[i].conn.on_segment(view, now);
                if half_open && self.slots[i].conn.state() == TcpState::Listen {
                    self.half_open_dropped += 1;
                }
                return Delivery::Slot(i, event);
            }
        }
        if view.dport != self.local_port() || no_such_peer(view.src, self.slots[0].conn.local()) {
            return Delivery::Dropped;
        }
        if !bare_syn {
            if view.flags & (SYN | ACK | RST) != ACK {
                return Delivery::Dropped;
            }
            let Some(key) = self.cookie_key else {
                return self.reset_unknown(view, now, tx);
            };
            let (isn, offered) = (view.seq.wrapping_sub(1), view.ack.wrapping_sub(1));
            let count = self.cookie_count(now);
            if offered != self.cookie(&key, view, isn, count)
                && offered != self.cookie(&key, view, isn, count.saturating_sub(1))
            {
                self.cookies_refused += 1;
                return self.reset_unknown(view, now, tx);
            }
            // Every slot established and none gives way: dropped without a word, so the peer
            // sends its bytes again and gets in if a slot is free before the cookie is too old.
            let Some(i) = self
                .slots
                .iter()
                .position(Slot::free)
                .or_else(|| self.oldest_half_open())
                .or_else(|| self.victim(view.src, now))
            else {
                return Delivery::Dropped;
            };
            // The SYN this acknowledgement proves was sent, replayed into the state machine.
            let syn = TcpView {
                seq: isn,
                flags: SYN,
                payload: &[],
                ..*view
            };
            let Some(mut conn) = self.fresh(&syn, offered, now) else {
                return Delivery::Dropped;
            };
            let event = conn.on_segment(view, now);
            // An established peer in the way is told before its slot is reused.
            let old = self.slots[i].station;
            let told = if self.slots[i].taken() {
                self.displaced += 1;
                self.slots[i].conn.abort(tx)
            } else {
                None
            };
            self.place(i, conn, station, now);
            if let Some(n) = told {
                return Delivery::Displaced(n, old);
            }
            return Delivery::Slot(i, event);
        }
        // Judge the SYN on a fresh listener first, so a segment that opens nothing evicts nothing
        // and the sequence number is chosen only for a peer that could be admitted.
        if !view.payload.is_empty() {
            return Delivery::Dropped;
        }
        let free = known.or_else(|| self.slots.iter().position(Slot::free));
        match self.cookie_key {
            None => {
                let Some(i) = free.or_else(|| self.oldest_half_open()) else {
                    return Delivery::Dropped;
                };
                let Some(conn) = self.fresh(view, iss(view.src, view.sport), now) else {
                    return Delivery::Dropped;
                };
                self.place(i, conn, station, now);
                Delivery::Slot(i, TcpEvent::Incoming)
            }
            Some(key) => {
                // With nothing but established peers, a cookie would promise a slot there is not.
                if free.is_none()
                    && self.oldest_half_open().is_none()
                    && self.victim(view.src, now).is_none()
                {
                    return Delivery::Dropped;
                }
                let cookie = self.cookie(&key, view, view.seq, self.cookie_count(now));
                let Some(mut conn) = self.fresh(view, cookie, now) else {
                    return Delivery::Dropped;
                };
                if let Some(i) = free {
                    self.place(i, conn, station, now);
                    return Delivery::Slot(i, TcpEvent::Incoming);
                }
                // The SYN+ACK goes out once and the connection is forgotten with this scope.
                match conn.poll_transmit(now, tx) {
                    Some(n) => {
                        self.cookies_sent += 1;
                        Delivery::Reply(n)
                    }
                    None => Delivery::Dropped,
                }
            }
        }
    }
}

/// One established peer a caller of [`Listener::take`] holds. The order it was admitted in goes
/// with the slot, so a slot that was since given to another peer is never mistaken for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    slot: usize,
    order: u64,
}

/// What [`serve`] and [`Listener::turn`] share, and the surface of a caller that cannot wait
/// (ADR-309): it turns the wire, takes an established peer, and talks to it call by call.
impl Listener {
    /// Take in one received datagram and send what it is owed at once.
    #[allow(clippy::too_many_arguments)]
    fn take_datagram<L: ServerLink + ?Sized>(
        &mut self,
        link: &L,
        datagram: &[u8],
        from: [u8; 6],
        iss: &mut dyn FnMut([u8; 4], u16) -> u32,
        now: &mut dyn FnMut() -> u64,
        tx: &mut [u8],
        out: &mut Served,
    ) -> Result<(), LinkError> {
        let Ok(ip) = parse_ipv4(datagram) else {
            return Ok(());
        };
        if ip.dst != link.local_ip() {
            return Ok(());
        }
        let Ok(view) = parse_tcp(&ip) else {
            return Ok(());
        };
        let delivery = self.deliver(&view, from, iss, now(), tx);
        match delivery {
            Delivery::Dropped | Delivery::Slot(_, TcpEvent::Refused(_)) => out.refused += 1,
            Delivery::Slot(..) => out.recv_segments += 1,
            Delivery::Displaced(n, station) => {
                out.recv_segments += 1;
                link.send_to(station, &tx[..n])?;
                out.sent_segments += 1;
                self.segments_out += 1;
            }
            Delivery::Reply(n) | Delivery::Reset(n) => {
                out.refused += u64::from(matches!(delivery, Delivery::Reset(_)));
                link.send_to(from, &tx[..n])?;
                out.sent_segments += 1;
                self.segments_out += 1;
            }
        }
        Ok(())
    }

    /// Put on the wire what every slot owes.
    fn transmit<L: ServerLink + ?Sized>(
        &mut self,
        link: &L,
        now: &mut dyn FnMut() -> u64,
        tx: &mut [u8],
        out: &mut Served,
    ) -> Result<(), LinkError> {
        for slot in &mut self.slots {
            let half_open = slot.half_open();
            while let Some(n) = slot.conn.poll_transmit(now(), tx) {
                link.send_to(slot.station, &tx[..n])?;
                out.sent_segments += 1;
                self.segments_out += 1;
            }
            // The peer never acknowledged our SYN+ACK: the slot is free again.
            if half_open && slot.conn.state() == TcpState::Listen {
                self.half_open_dropped += 1;
            }
        }
        Ok(())
    }

    /// One turn of the wire: at most `takes` datagrams in, what is owed out. A peer this side
    /// has finished with and that has not ended `linger` ticks later is reset.
    pub fn turn<L: ServerLink + ?Sized>(
        &mut self,
        link: &L,
        spins: u64,
        takes: usize,
        iss: &mut dyn FnMut([u8; 4], u16) -> u32,
        now: &mut dyn FnMut() -> u64,
        linger: u64,
    ) -> Result<(), LinkError> {
        let mut tx = [0u8; TX_BUF_MIN];
        let mut rx = [0u8; TX_BUF_MIN];
        let mut out = Served::default();
        for _ in 0..takes {
            let Some((n, from)) = link.recv_from(spins, crate::tcp::PROTOCOL_TCP, &mut rx)? else {
                break;
            };
            self.take_datagram(link, &rx[..n], from, iss, now, &mut tx, &mut out)?;
        }
        let t = now();
        self.note_progress(t);
        for slot in self.slots.iter_mut().filter(|s| s.answering) {
            let ours_is_over = matches!(
                slot.conn.state(),
                TcpState::FinWait1 | TcpState::FinWait2 | TcpState::Closing | TcpState::LastAck
            );
            if ours_is_over && t.saturating_sub(slot.since.unwrap_or(t)) >= linger {
                if let Some(n) = slot.conn.abort(&mut tx) {
                    link.send_to(slot.station, &tx[..n])?;
                    self.segments_out += 1;
                }
            }
        }
        self.transmit(link, now, &mut tx, &mut out)
    }

    /// The oldest established peer nobody holds yet. It gives way to nobody from here on.
    pub fn take(&mut self) -> Option<Held> {
        let i = (0..LISTEN_BACKLOG)
            .filter(|&i| {
                let s = &self.slots[i];
                !s.answering
                    && matches!(s.conn.state(), TcpState::Established | TcpState::CloseWait)
            })
            .min_by_key(|&i| self.slots[i].order)?;
        self.slots[i].answering = true;
        Some(Held {
            slot: i,
            order: self.slots[i].order,
        })
    }

    /// The connection `held` names, while its slot is still that peer's.
    pub fn held(&mut self, held: Held) -> Option<&mut Connection> {
        let slot = &mut self.slots[held.slot];
        (slot.order == held.order).then_some(&mut slot.conn)
    }

    /// Close this side of a held peer: what is staged goes out, then a FIN.
    pub fn finish(&mut self, held: Held, now: u64) {
        let slot = &mut self.slots[held.slot];
        if slot.order == held.order {
            let _ = slot.conn.close();
            slot.since = Some(now);
        }
    }
}

/// [`serve`] with a reply that does not depend on the request.
pub fn serve_once<L: ServerLink + ?Sized>(
    link: &L,
    listener: &mut Listener,
    plan: ServePlan,
    iss: &mut dyn FnMut([u8; 4], u16) -> u32,
    request: &mut [u8],
    reply: &[u8],
    now: &mut dyn FnMut() -> u64,
) -> Result<Served, LinkError> {
    serve(
        link,
        listener,
        plan,
        iss,
        request,
        Answer::Fixed(reply),
        now,
    )
}

/// Serve one peer of `listener`: the oldest one whose request is whole. Others may call, finish
/// their handshake and send meanwhile; they keep their slots for the next call.
///
/// A request is whole when it holds a line end, when the peer closes its sending half, or when
/// `request` (or the connection's receive buffer) is full - whichever comes first. `iss` chooses
/// the initial sequence number for a peer once it is known (RFC 6528 keys it on the 4-tuple).
///
/// Every wait is bounded and each bound has one owner. Waiting while no peer is established costs
/// at most `plan.ticks` and says so by name. A half-open peer is bounded by its connection's own
/// retransmission budget. A peer that completed the handshake has `plan.peer_ticks`, restarted when
/// its answer is ready and not running while another's is computed, and is reset if it overstays:
/// told, never silently dropped.
pub fn serve<L: ServerLink + ?Sized>(
    link: &L,
    listener: &mut Listener,
    plan: ServePlan,
    iss: &mut dyn FnMut([u8; 4], u16) -> u32,
    request: &mut [u8],
    mut answer: Answer<'_>,
    now: &mut dyn FnMut() -> u64,
) -> Result<Served, LinkError> {
    let mut tx = [0u8; TX_BUF_MIN];
    let mut rx = [0u8; TX_BUF_MIN];
    let mut out = Served::default();
    let dropped_before = listener.half_open_dropped;
    let mut active: Option<usize> = None;
    let mut computed = 0usize;
    let mut offered = 0usize;
    let mut closing = false;
    let waiting_since = now();
    listener.whole_at = request.len();

    for turn in 0..plan.budget {
        out.turns = turn + 1;
        if let Some((n, from)) =
            link.recv_from(plan.spins_per_turn, crate::tcp::PROTOCOL_TCP, &mut rx)?
        {
            listener.take_datagram(link, &rx[..n], from, iss, now, &mut tx, &mut out)?;
        }

        // Every established peer has its own time, answered or waiting.
        let t = now();
        // Before the loop below, which would otherwise be what first marks a peer established.
        listener.note_progress(t);
        for i in 0..LISTEN_BACKLOG {
            let slot = &mut listener.slots[i];
            if !slot.taken() {
                continue;
            }
            let since = *slot.since.get_or_insert(t);
            if t.saturating_sub(since) < plan.peer_ticks {
                continue;
            }
            if let Some(n) = slot.conn.abort(&mut tx) {
                link.send_to(slot.station, &tx[..n])?;
                listener.segments_out += 1;
            }
            listener.overstayed += 1;
            // With another peer to serve, one that overstays is only its own loss.
            if active == Some(i) || (active.is_none() && !listener.slots.iter().any(Slot::taken)) {
                return Err(LinkError::BudgetSpent);
            }
        }

        if active.is_none() {
            active = (0..LISTEN_BACKLOG)
                .filter(|&i| request_whole(&listener.slots[i].conn, request.len()))
                .min_by_key(|&i| listener.slots[i].order);
            if let Some(i) = active {
                let slot = &mut listener.slots[i];
                slot.answering = true;
                (out.peer, out.peer_port) = slot.conn.peer();
                out.received = slot.conn.recv(request);
                if let Answer::Computed(buf, compute) = &mut answer {
                    let began = now();
                    computed = compute(&request[..out.received], buf).min(buf.len());
                    // Computing takes as long as it takes: this peer's time starts over, and the
                    // peers waiting behind it are not charged for it.
                    let ended = now();
                    slot.since = Some(ended);
                    for (_, other) in listener
                        .slots
                        .iter_mut()
                        .enumerate()
                        .filter(|(j, _)| *j != i)
                    {
                        other.since = other.since.map(|s| s + ended.saturating_sub(began));
                        other.heard = other.heard.saturating_add(ended.saturating_sub(began));
                    }
                }
            }
        }
        if let Some(i) = active {
            let reply: &[u8] = match &answer {
                Answer::Fixed(reply) => reply,
                Answer::Computed(buf, _) => &buf[..computed],
            };
            let conn = &mut listener.slots[i].conn;
            if matches!(conn.state(), TcpState::Established | TcpState::CloseWait) {
                if offered < reply.len() {
                    offered += conn.send(&reply[offered..]).unwrap_or(0);
                }
                if offered == reply.len() && !closing && conn.unacked() == 0 {
                    closing = true;
                    let _ = conn.close();
                }
            }
        }

        listener.transmit(link, now, &mut tx, &mut out)?;
        out.half_open_dropped = listener.half_open_dropped - dropped_before;

        match active.map(|i| listener.slots[i].conn.state()) {
            Some(TcpState::TimeWait) => return Ok(out),
            // `closing` is set only once the whole reply was ACKNOWLEDGED. A connection that
            // ended before that - the peer reset, or stopped answering until the
            // retransmission budget ran out - was not answered, whatever was staged for it.
            Some(TcpState::Closed) => {
                return if closing {
                    Ok(out)
                } else {
                    Err(LinkError::ConnectionEnded)
                };
            }
            Some(_) => {}
            // The wait is for a peer to call: one that has is not cut by it, established or
            // half-way there. A SYN arriving after the wait ran out does not extend it, so a
            // flood cannot keep a caller here. At least one look, however short the wait: a
            // caller that polls with a wait of zero is asking "is anyone calling right now".
            None => {
                let until = waiting_since.saturating_add(plan.ticks);
                let held = |s: &Slot| s.taken() || (s.half_open() && s.called < until);
                if now() >= until && !listener.slots.iter().any(held) {
                    break;
                }
            }
        }
    }
    if closing {
        // The reply was delivered and acknowledged; only the goodbye ran out of budget.
        return Ok(out);
    }
    Err(LinkError::BudgetSpent)
}

/// How long the console's `listen` waits for a peer, and how long a peer that called has to be
/// served in, in seconds each.
pub const LISTEN_WAIT_SECONDS: u64 = 30;
/// Device polls one turn of a listener waits for a frame.
pub const LISTEN_SPINS_PER_TURN: u64 = 20_000;
/// Retransmissions per second a listener starts from (a fifth of a second apart): long enough
/// that a local answer arrives first, short enough that a lost segment is not a hung console.
pub const LISTEN_RTO_PER_SECOND: u64 = 5;

/// The most peers one console `listen` serves, so the command stays bounded in time.
pub const LISTEN_PEERS_MAX: u32 = 8;

/// The console's `listen`: serve `peers` peers on `port` over `link`, one after another, each
/// waited for and served inside the machine's own clock (`hz` ticks per second, read by `now`),
/// and say why in words when one could not be. `each` sees what every peer sent. Peers still
/// waiting when the port closes are reset.
#[allow(clippy::too_many_arguments)]
pub fn listen_on<L: ServerLink + ?Sized>(
    link: &L,
    port: u16,
    peers: u32,
    hz: u64,
    iss: &mut dyn FnMut([u8; 4], u16) -> u32,
    request: &mut [u8],
    reply: &[u8],
    cookie_key: Option<[u8; SECRET_LEN]>,
    now: &mut dyn FnMut() -> u64,
    each: &mut dyn FnMut(&Served, &[u8]),
) -> Result<(), &'static str> {
    let hz = hz.max(1);
    let mut listener = Listener::new(link.local_ip(), port, (hz / LISTEN_RTO_PER_SECOND).max(1));
    listener.set_cookie_key(cookie_key);
    let plan = ServePlan {
        budget: u64::MAX,
        spins_per_turn: LISTEN_SPINS_PER_TURN,
        ticks: hz.saturating_mul(LISTEN_WAIT_SECONDS),
        peer_ticks: hz.saturating_mul(LISTEN_WAIT_SECONDS),
    };
    let mut outcome = Ok(());
    for _ in 0..peers.clamp(1, LISTEN_PEERS_MAX) {
        match serve_once(link, &mut listener, plan, iss, request, reply, now) {
            Ok(served) => each(&served, &request[..served.received]),
            Err(why) => {
                outcome = Err(match why {
                    LinkError::BudgetSpent => {
                        "nobody completed a connection inside the machine's wait"
                    }
                    LinkError::ConnectionEnded => {
                        "the peer went away before the answer was delivered to it"
                    }
                    LinkError::TooLong => "a segment did not fit the machine's buffer",
                    LinkError::Device => "the network device refused the frame",
                });
                break;
            }
        }
    }
    let closed = listener.shutdown(link);
    outcome?;
    closed.map_err(|_| "the network device refused the frame")
}

/// A peer that dials a listener, for proofs: a real client [`Connection`] behind a
/// [`ServerLink`], so the listener's bytes go through the real parser and the real client state
/// machine. It is this stack talking to itself, which proves the JOIN and self-agreement and no
/// more; a peer that is not this stack is the live gate's job (`scripts/tcp-e2e.sh`).
pub mod dialer {
    use core::cell::RefCell;

    use super::{LinkError, ServePlan, ServerLink};
    use crate::tcp::{build_segment, parse_tcp, Segment, ACK, RST, SYN};
    use crate::tcpconn::{Connection, TcpState, TX_BUF_MIN};
    use crate::udpv4::parse_ipv4;

    /// The listener's address and port, and the timeout both ends start from.
    pub const LISTENER: [u8; 4] = [10, 0, 2, 15];
    pub const LISTEN_PORT: u16 = 7777;
    pub const RTO: u64 = 4;
    /// The initial sequence number the proofs hand the listener.
    pub const LISTENER_ISS: u32 = 0x8800;
    /// The peer that calls: its address, port and the station its frames come from.
    pub const CALLER: [u8; 4] = [10, 0, 2, 2];
    pub const CALLER_PORT: u16 = 49152;
    pub const STATION: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x99];
    const CALLER_ISS: u32 = 0x6000;
    /// A second host, whose SYN is the only thing it ever sends.
    pub const STRANGER: [u8; 4] = [10, 0, 2, 77];
    const STRANGER_STATION: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x77];
    const STRANGER_ISS: u32 = 0x0300;
    /// What the caller asks and what the proofs answer it with.
    pub const QUESTION: &[u8] = b"ping\n";
    pub const ANSWER: &[u8] = b"pong";
    /// Bytes of the listener's answer the caller keeps unless told otherwise, and reads per turn.
    const ANSWER_CAP: usize = 64;
    /// The window the caller's hand-built segments advertise.
    const STRAY_WINDOW: u16 = 4096;
    /// The caller's turn at which it dials when a stranger went first: long after the
    /// listener's retransmission budget for the stranger's half-open connection has run out.
    const DIAL_AFTER_STRANGER: u64 = 400;
    /// Turns enough for every behaviour below to run to its end, bounded by turns alone.
    pub const PLAN: ServePlan = ServePlan {
        budget: 1200,
        spins_per_turn: 1,
        ticks: u64::MAX,
        peer_ticks: u64::MAX,
    };

    /// What the peer does.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Peer {
        /// Dials, asks [`QUESTION`], reads the answer, closes when the listener does.
        Asks,
        /// Never sends anything.
        Absent,
        /// Sends its SYN and then nothing, ever: a half-open peer.
        SilentAfterSyn,
        /// Asks, and never acknowledges or sends anything again.
        SilentAfterAsking,
        /// Asks, and resets the connection instead of reading the answer.
        ResetsAfterAsking,
        /// Asks without a line end and closes its sending half at once.
        ClosesWithoutLineEnd,
        /// A stranger's lone SYN arrives first; the real caller dials long afterwards.
        StrangerFirst,
        /// Completes the handshake and then says nothing at all.
        ConnectsAndSaysNothing,
    }

    struct State {
        client: Connection,
        tick: u64,
        dialled: bool,
        asked: bool,
        gone: bool,
        reset_owed: bool,
        stranger_sent: bool,
        question: &'static [u8],
        answer: alloc::vec::Vec<u8>,
        station_answered: [u8; 6],
    }

    pub struct Dialer {
        state: RefCell<State>,
        peer: Peer,
    }

    fn stray(out: &mut [u8], src: [u8; 4], seq: u32, flags: u8) -> Option<usize> {
        let seg = Segment {
            seq,
            ack: 0,
            flags,
            window: STRAY_WINDOW,
            payload: &[],
        };
        build_segment(out, 1, src, LISTENER, CALLER_PORT, LISTEN_PORT, &seg).map(|b| b.len())
    }

    impl Dialer {
        pub fn new(peer: Peer) -> Self {
            Dialer::asking(peer, QUESTION, ANSWER_CAP)
        }

        /// A caller that asks `question` and keeps up to `answer_cap` bytes of the answer. The
        /// room for the answer is reserved here, so reading it allocates nothing later.
        pub fn asking(peer: Peer, question: &'static [u8], answer_cap: usize) -> Self {
            Dialer {
                state: RefCell::new(State {
                    client: Connection::new(CALLER, CALLER_PORT, LISTENER, LISTEN_PORT, RTO),
                    tick: 0,
                    dialled: false,
                    asked: false,
                    gone: false,
                    reset_owed: false,
                    stranger_sent: false,
                    question,
                    answer: alloc::vec::Vec::with_capacity(answer_cap),
                    station_answered: [0; 6],
                }),
                peer,
            }
        }

        /// Whether the caller has read exactly `expected` from the listener.
        pub fn answered(&self, expected: &[u8]) -> bool {
            self.state.borrow().answer == expected
        }

        /// A copy of what the caller has read from the listener so far.
        pub fn answer(&self) -> alloc::vec::Vec<u8> {
            self.state.borrow().answer.clone()
        }

        /// Where the caller's own connection stands.
        pub fn caller_state(&self) -> TcpState {
            self.state.borrow().client.state()
        }

        /// The station the listener last sent a datagram to.
        pub fn station_answered(&self) -> [u8; 6] {
            self.state.borrow().station_answered
        }
    }

    impl ServerLink for Dialer {
        fn recv_from(
            &self,
            _spins: u64,
            _protocol: u8,
            out: &mut [u8],
        ) -> Result<Option<(usize, [u8; 6])>, LinkError> {
            let mut st = self.state.borrow_mut();
            st.tick += 1;
            let now = st.tick;
            if core::mem::take(&mut st.reset_owed) {
                // The exact reset: at the byte after the question the caller asked.
                let seq = CALLER_ISS
                    .wrapping_add(1)
                    .wrapping_add(QUESTION.len() as u32);
                return Ok(stray(out, CALLER, seq, RST).map(|n| (n, STATION)));
            }
            if self.peer == Peer::Absent || st.gone {
                return Ok(None);
            }
            if self.peer == Peer::StrangerFirst {
                if !st.stranger_sent {
                    st.stranger_sent = true;
                    return Ok(
                        stray(out, STRANGER, STRANGER_ISS, SYN).map(|n| (n, STRANGER_STATION))
                    );
                }
                if now < DIAL_AFTER_STRANGER {
                    return Ok(None);
                }
            }
            if !st.dialled {
                st.dialled = true;
                st.client.open(CALLER_ISS, now).ok();
            } else if self.peer == Peer::SilentAfterSyn {
                return Ok(None);
            }
            let speaks = self.peer != Peer::ConnectsAndSaysNothing;
            if st.client.state() == TcpState::Established && !st.asked && speaks {
                let question = match self.peer {
                    Peer::ClosesWithoutLineEnd => &st.question[..st.question.len() - 1],
                    _ => st.question,
                };
                st.asked = st.client.send(question).is_ok();
                if self.peer == Peer::ClosesWithoutLineEnd {
                    let _ = st.client.close();
                }
            }
            let mut got = [0u8; ANSWER_CAP];
            let room = (st.answer.capacity() - st.answer.len()).min(ANSWER_CAP);
            let n = st.client.recv(&mut got[..room]);
            st.answer.extend_from_slice(&got[..n]);
            if st.client.state() == TcpState::CloseWait {
                let _ = st.client.close();
            }
            let mut wire = [0u8; TX_BUF_MIN];
            let Some(n) = st.client.poll_transmit(now, &mut wire) else {
                return Ok(None);
            };
            out[..n].copy_from_slice(&wire[..n]);
            let carried_question = parse_ipv4(&wire[..n])
                .ok()
                .and_then(|ip| parse_tcp(&ip).ok().map(|v| !v.payload.is_empty()))
                .unwrap_or(false);
            if carried_question {
                match self.peer {
                    Peer::SilentAfterAsking => st.gone = true,
                    Peer::ResetsAfterAsking => {
                        st.gone = true;
                        st.reset_owed = true;
                    }
                    _ => {}
                }
            }
            Ok(Some((n, STATION)))
        }

        fn send_to(&self, station: [u8; 6], datagram: &[u8]) -> Result<(), LinkError> {
            let mut st = self.state.borrow_mut();
            st.station_answered = station;
            if st.gone || station != STATION {
                return Ok(());
            }
            let Ok(ip) = parse_ipv4(datagram) else {
                return Err(LinkError::Device);
            };
            let Ok(view) = parse_tcp(&ip) else {
                return Err(LinkError::Device);
            };
            let now = st.tick;
            st.client.on_segment(&view, now);
            Ok(())
        }

        fn local_ip(&self) -> [u8; 4] {
            LISTENER
        }
    }

    /// The second caller of a [`Crowd`].
    pub const SECOND_CALLER: [u8; 4] = [10, 0, 2, 3];
    const SECOND_STATION: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x88];
    /// The two callers' lines: different, so a crossed stream cannot pass.
    pub const FIRST_LINE: &[u8] = b"alpha\n";
    pub const SECOND_LINE: &[u8] = b"bravo-two\n";
    /// How much of its line the first caller of a [`Crowd`] sends before it holds the rest back.
    const FIRST_PART: usize = 2;
    /// Strangers' SYNs between two segments of the real caller: the most the backlog rides out.
    const FLOOD_PER_TURN: u64 = super::LISTEN_BACKLOG as u64 - 1;
    /// Turns from one segment of the real caller to its next: enough for more SYNs than slots.
    const STORM_PERIOD: u64 = super::LISTEN_BACKLOG as u64 + 2;
    /// Forged segments the first caller waits through before it finishes its line.
    pub const STRAYS: u64 = 6;

    /// What a [`Crowd`] is.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Crowding {
        /// Two callers: the first sends half its line and finishes only once the second has
        /// been answered.
        Interleaved,
        /// One caller among SYNs from addresses that never answer, without end. They come first
        /// and fill the backlog, so the caller gets in only by displacing one.
        Flood,
        /// One caller, and strangers sending resets and acknowledgements that fit its numbers.
        Strays,
        /// One caller with more strangers' SYNs than the backlog holds between any two of its
        /// segments, without end.
        Storm,
    }

    struct Member {
        client: Connection,
        address: [u8; 4],
        station: [u8; 6],
        line: &'static [u8],
        sent: usize,
        heard: [u8; ANSWER_CAP],
        heard_len: usize,
    }

    struct CrowdState {
        members: [Member; 2],
        tick: u64,
        forged: u64,
        turns: u64,
    }

    /// Several hosts on one wire, for the backlog's proofs. Nothing in it allocates.
    pub struct Crowd {
        state: RefCell<CrowdState>,
        kind: Crowding,
    }

    impl Crowd {
        pub fn new(kind: Crowding) -> Self {
            let member = |address, station, line| Member {
                client: Connection::new(address, CALLER_PORT, LISTENER, LISTEN_PORT, RTO),
                address,
                station,
                line,
                sent: 0,
                heard: [0; ANSWER_CAP],
                heard_len: 0,
            };
            Crowd {
                state: RefCell::new(CrowdState {
                    members: [
                        member(CALLER, STATION, FIRST_LINE),
                        member(SECOND_CALLER, SECOND_STATION, SECOND_LINE),
                    ],
                    tick: 0,
                    forged: 0,
                    turns: 0,
                }),
                kind,
            }
        }

        /// Whether caller `i` read exactly its own line back in capitals.
        pub fn echoed(&self, i: usize) -> bool {
            let st = self.state.borrow();
            let m = &st.members[i];
            let heard = &m.heard[..m.heard_len];
            heard.len() == m.line.len() && heard.eq_ignore_ascii_case(m.line) && heard != m.line
        }

        /// Segments caller `i` had to send again.
        pub fn retransmits(&self, i: usize) -> u64 {
            self.state.borrow().members[i].client.retransmits
        }
    }

    impl ServerLink for Crowd {
        fn recv_from(
            &self,
            _spins: u64,
            _protocol: u8,
            out: &mut [u8],
        ) -> Result<Option<(usize, [u8; 6])>, LinkError> {
            let mut st = self.state.borrow_mut();
            st.tick += 1;
            let now = st.tick;
            match self.kind {
                Crowding::Storm
                    if now <= super::LISTEN_BACKLOG as u64 || !now.is_multiple_of(STORM_PERIOD) =>
                {
                    st.forged += 1;
                    let [_, _, hi, lo] = (st.forged as u32).to_be_bytes();
                    let src = [10, 9, hi, lo];
                    return Ok(stray(out, src, STRANGER_ISS, SYN).map(|n| (n, STRANGER_STATION)));
                }
                Crowding::Flood
                    if now <= super::LISTEN_BACKLOG as u64 || now % (FLOOD_PER_TURN + 1) != 1 =>
                {
                    st.forged += 1;
                    let [_, _, hi, lo] = (st.forged as u32).to_be_bytes();
                    let src = [10, 9, hi, lo];
                    return Ok(stray(out, src, STRANGER_ISS, SYN).map(|n| (n, STRANGER_STATION)));
                }
                // Once the first caller's opening part is in, forge what would end or feed its
                // connection if the listener looked at less than the whole pair.
                Crowding::Strays
                    if st.members[0].sent > 0 && st.forged < STRAYS && now.is_multiple_of(2) =>
                {
                    st.forged += 1;
                    let seq = CALLER_ISS.wrapping_add(1).wrapping_add(FIRST_PART as u32);
                    let flags = if st.forged.is_multiple_of(2) {
                        RST
                    } else {
                        ACK
                    };
                    return Ok(stray(out, STRANGER, seq, flags).map(|n| (n, STRANGER_STATION)));
                }
                _ => {}
            }
            let count = if self.kind == Crowding::Interleaved {
                2
            } else {
                1
            };
            let i = (st.turns % count) as usize;
            st.turns += 1;
            let second_done = st.members[1].heard_len == SECOND_LINE.len();
            let forged = st.forged;
            let m = &mut st.members[i];
            if m.client.state() == TcpState::Closed && m.sent == 0 {
                m.client.open(CALLER_ISS, now).ok();
            }
            if m.client.state() == TcpState::Established {
                let held = i == 0
                    && match self.kind {
                        Crowding::Interleaved => !second_done,
                        Crowding::Strays => forged < STRAYS,
                        Crowding::Flood | Crowding::Storm => false,
                    };
                let upto = if held { FIRST_PART } else { m.line.len() };
                if m.sent < upto {
                    m.sent += m.client.send(&m.line[m.sent..upto]).unwrap_or(0);
                }
            }
            let at = m.heard_len;
            m.heard_len += m.client.recv(&mut m.heard[at..]);
            if m.client.state() == TcpState::CloseWait {
                let _ = m.client.close();
            }
            let mut wire = [0u8; TX_BUF_MIN];
            let Some(n) = m.client.poll_transmit(now, &mut wire) else {
                return Ok(None);
            };
            out[..n].copy_from_slice(&wire[..n]);
            Ok(Some((n, m.station)))
        }

        fn send_to(&self, station: [u8; 6], datagram: &[u8]) -> Result<(), LinkError> {
            let mut st = self.state.borrow_mut();
            let now = st.tick;
            let Ok(ip) = parse_ipv4(datagram) else {
                return Err(LinkError::Device);
            };
            let Ok(view) = parse_tcp(&ip) else {
                return Err(LinkError::Device);
            };
            // The address and the station must both be this caller's, or it hears nothing.
            for m in &mut st.members {
                if m.address == ip.dst && m.station == station {
                    m.client.on_segment(&view, now);
                }
            }
            Ok(())
        }

        fn local_ip(&self) -> [u8; 4] {
            LISTENER
        }
    }
}

/// The pump's contract, proved on every CPU at boot over a link that is a test double rather than
/// a device. What is proved here is the JOIN: that a real connection driven over a link that can
/// drop, stall, or answer produces the bytes the peer sent and never waits without a bound.
pub fn tcpnet_suite(
    used_bytes: &mut dyn FnMut() -> usize,
    mut report: impl FnMut(u32, bool, &'static str),
) -> Result<u32, (u32, &'static str)> {
    use crate::tcp::{build_segment, Segment, ACK, FIN, PSH, SYN};
    use core::cell::RefCell;
    use dialer::{Dialer, Peer};

    let mut n: u32 = 0;
    macro_rules! check {
        ($cond:expr, $name:expr) => {{
            n += 1;
            let passed = $cond;
            report(n, passed, $name);
            if !passed {
                return Err((n, $name));
            }
        }};
    }

    const CLIENT: [u8; 4] = [10, 0, 2, 15];
    const SERVER: [u8; 4] = [10, 0, 2, 2];
    const CPORT: u16 = 49152;
    const SPORT: u16 = 7;

    /// A link with a scripted peer behind it: it completes the handshake, echoes whatever it is
    /// sent, and closes. `deaf` makes it answer nothing at all, which is the case a budget exists
    /// for.
    struct Loopback {
        state: RefCell<PeerState>,
        deaf: bool,
    }
    struct PeerState {
        seq: u32,
        ack: u32,
        pending: [u8; TX_BUF_MIN],
        pending_len: usize,
        echo: [u8; 256],
        echo_len: usize,
        closed: bool,
    }

    impl Ipv4Link for Loopback {
        fn send_ipv4(&self, datagram: &[u8]) -> Result<(), LinkError> {
            if self.deaf {
                return Ok(());
            }
            let Ok(ip) = parse_ipv4(datagram) else {
                return Err(LinkError::Device);
            };
            let Ok(v) = parse_tcp(&ip) else {
                return Err(LinkError::Device);
            };
            let mut st = self.state.borrow_mut();
            let mut flags = ACK;
            let mut payload_len = 0usize;
            if v.has(SYN) {
                st.ack = v.seq.wrapping_add(1);
                flags |= SYN;
            } else {
                if v.seq == st.ack {
                    let at = st.echo_len;
                    let take = v.payload.len().min(st.echo.len() - at);
                    st.echo[at..at + take].copy_from_slice(&v.payload[..take]);
                    st.echo_len = at + take;
                    st.ack = st.ack.wrapping_add(v.seq_len());
                    payload_len = take;
                }
                if v.has(FIN) {
                    st.closed = true;
                }
            }
            // Build the answer: an acknowledgement, carrying the echo when there is one, and a FIN
            // once the client has closed.
            let mut body = [0u8; 256];
            let from = st.echo_len - payload_len;
            let to = st.echo_len;
            body[..payload_len].copy_from_slice(&st.echo[from..to]);
            if st.closed {
                flags |= FIN;
            }
            if payload_len > 0 {
                flags |= PSH;
            }
            let seg = Segment {
                seq: st.seq,
                ack: st.ack,
                flags,
                window: 4096,
                payload: &body[..payload_len],
            };
            st.seq = st.seq.wrapping_add(payload_len as u32);
            if flags & (SYN | FIN) != 0 {
                st.seq = st.seq.wrapping_add(1);
            }
            let mut wire = [0u8; TX_BUF_MIN];
            let Some(bytes) = build_segment(&mut wire, 1, SERVER, CLIENT, SPORT, CPORT, &seg)
            else {
                return Err(LinkError::TooLong);
            };
            let k = bytes.len();
            st.pending[..k].copy_from_slice(&wire[..k]);
            st.pending_len = k;
            Ok(())
        }

        fn recv_ipv4(
            &self,
            _spins: u64,
            _protocol: u8,
            out: &mut [u8],
        ) -> Result<usize, LinkError> {
            let mut st = self.state.borrow_mut();
            if st.pending_len == 0 {
                return Ok(0);
            }
            if out.len() < st.pending_len {
                return Err(LinkError::TooLong);
            }
            out[..st.pending_len].copy_from_slice(&st.pending[..st.pending_len]);
            let n = st.pending_len;
            st.pending_len = 0;
            Ok(n)
        }

        fn local_ip(&self) -> [u8; 4] {
            CLIENT
        }
    }

    fn link(deaf: bool) -> Loopback {
        Loopback {
            state: RefCell::new(PeerState {
                seq: 0x7000,
                ack: 0,
                pending: [0; TX_BUF_MIN],
                pending_len: 0,
                echo: [0; 256],
                echo_len: 0,
                closed: false,
            }),
            deaf,
        }
    }

    // 1 — the whole exchange: a connection opened over a link, a request sent, the peer's answer
    //     collected, and the connection closed. This is the join the rest of the stack exists for.
    {
        let l = link(false);
        let mut c = Connection::new(CLIENT, CPORT, SERVER, SPORT, 4);
        let mut reply = [0u8; 64];
        let mut tick = 0u64;
        let plan = Plan {
            iss: 0x1000,
            budget: 64,
            spins_per_turn: 1,
        };
        let got = exchange(&l, &mut c, plan, b"ALETHEIA", &mut reply, &mut || {
            tick += 1;
            tick
        });
        let ok = got.is_ok_and(|e| e.received == 8 && e.sent_segments > 0 && e.recv_segments > 0);
        check!(
            ok && &reply[..8] == b"ALETHEIA",
            "tcpnet: a request goes out over the link and the peer's answer comes back"
        );
    }

    // 2 — a peer that never answers costs exactly the budget, and says so by name. A network is
    //     the one place where "wait until it answers" means "wait on someone else's decision".
    {
        let l = link(true);
        let mut c = Connection::new(CLIENT, CPORT, SERVER, SPORT, 4);
        let mut reply = [0u8; 16];
        let mut tick = 0u64;
        let plan = Plan {
            iss: 0x2000,
            budget: 12,
            spins_per_turn: 1,
        };
        let got = exchange(&l, &mut c, plan, b"hello?", &mut reply, &mut || {
            tick += 1;
            tick
        });
        check!(
            matches!(
                got,
                Err(LinkError::BudgetSpent) | Err(LinkError::ConnectionEnded)
            ),
            "tcpnet: a deaf peer costs the budget and is refused by name, never waited on forever"
        );
    }

    // 3 — the exchange never writes past the caller's reply buffer, however much the peer says. A
    //     stack that trusts the peer's length here is a stack with a buffer overflow in it.
    {
        let l = link(false);
        let mut c = Connection::new(CLIENT, CPORT, SERVER, SPORT, 4);
        let mut guarded = [0xAAu8; 16];
        let mut tick = 0u64;
        let request = [b'Z'; 32];
        let plan = Plan {
            iss: 0x3000,
            budget: 64,
            spins_per_turn: 1,
        };
        let got = exchange(&l, &mut c, plan, &request, &mut guarded[..8], &mut || {
            tick += 1;
            tick
        });
        check!(
            got.is_ok_and(|e| e.received <= 8) && guarded[8..].iter().all(|&b| b == 0xAA),
            "tcpnet: a reply larger than the caller's buffer is truncated, never overflowed"
        );
    }

    // 4 — the passive side of the join (ADR-276): a peer dials in, its request is collected,
    //     the reply reaches it through the station its first packet came from, and the
    //     listener closes. The initial sequence number is asked for once, for that peer, and
    //     serving allocates nothing on the caller's heap.
    {
        let l = Dialer::new(Peer::Asks);
        let mut c = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
        let mut request = [0u8; 32];
        let mut tick = 0u64;
        let mut asked_for = ([0u8; 4], 0u16, 0u32);
        let before = used_bytes();
        let got = serve_once(
            &l,
            &mut c,
            dialer::PLAN,
            &mut |peer, port| {
                asked_for = (peer, port, asked_for.2 + 1);
                dialer::LISTENER_ISS
            },
            &mut request,
            dialer::ANSWER,
            &mut || {
                tick += 1;
                tick
            },
        );
        let after = used_bytes();
        check!(
            got.is_ok_and(|s| s.peer == dialer::CALLER
                && s.peer_port == dialer::CALLER_PORT
                && s.received == dialer::QUESTION.len()
                && s.half_open_dropped == 0)
                && request[..dialer::QUESTION.len()] == *dialer::QUESTION
                && l.answered(dialer::ANSWER)
                && l.station_answered() == dialer::STATION
                && asked_for == (dialer::CALLER, dialer::CALLER_PORT, 1)
                && after == before,
            "tcpnet: a peer that dials in is answered through the station it called from"
        );
    }

    // 5 — a port nobody calls costs exactly the budget, sends nothing, and says so by name:
    //     by turns, and by the caller's clock when the turns are not the bound.
    {
        let l = Dialer::new(Peer::Absent);
        let mut request = [0u8; 8];
        let mut tick = 0u64;
        let mut silence = |plan: ServePlan| {
            let mut c = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
            let got = serve_once(
                &l,
                &mut c,
                plan,
                &mut |_, _| 0,
                &mut request,
                dialer::ANSWER,
                &mut || {
                    tick += 1;
                    tick
                },
            );
            (got, c.idle(), c.segments_out)
        };
        let by_turns = silence(ServePlan {
            budget: 12,
            spins_per_turn: 1,
            ticks: u64::MAX,
            peer_ticks: u64::MAX,
        });
        let by_clock = silence(ServePlan {
            budget: u64::MAX,
            spins_per_turn: 1,
            ticks: 9,
            peer_ticks: u64::MAX,
        });
        let unserved = (Err(LinkError::BudgetSpent), true, 0);
        check!(
            by_turns == unserved && by_clock == unserved,
            "tcpnet: a port nobody calls costs the budget and says so by name"
        );
    }

    // 6 — a peer that sends its SYN and nothing else holds the port for the retransmission
    //     budget and leaves the listener listening: the SYN+ACK went out once and was
    //     retransmitted to the budget, then the port was free.
    {
        let l = Dialer::new(Peer::SilentAfterSyn);
        let mut c = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
        let mut request = [0u8; 8];
        let mut tick = 0u64;
        let got = serve_once(
            &l,
            &mut c,
            dialer::PLAN,
            &mut |_, _| 0,
            &mut request,
            dialer::ANSWER,
            &mut || {
                tick += 1;
                tick
            },
        );
        check!(
            got == Err(LinkError::BudgetSpent)
                && c.idle()
                && c.segments_out == crate::tcpconn::MAX_RETRIES as u64,
            "tcpnet: a peer that never finishes its handshake leaves the listener listening"
        );
    }

    // 7..9 — the backlog (ADR-289). Each answer is the caller's own line in capitals, so two
    // streams crossed, or a reply sent to the wrong station, cannot pass.
    let mut capitals = |asked: &[u8], out: &mut [u8]| {
        out[..asked.len()].copy_from_slice(asked);
        out[..asked.len()].make_ascii_uppercase();
        asked.len()
    };
    let mut serve_crowd = |crowd: &dialer::Crowd, listener: &mut Listener, tick: &mut u64| {
        let mut request = [0u8; 32];
        let mut reply = [0u8; 32];
        serve(
            crowd,
            listener,
            dialer::PLAN,
            &mut |_, _| dialer::LISTENER_ISS,
            &mut request,
            Answer::Computed(&mut reply, &mut capitals),
            &mut || {
                *tick += 1;
                *tick
            },
        )
    };
    let fresh = || Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
    {
        let crowd = dialer::Crowd::new(dialer::Crowding::Interleaved);
        let mut listener = fresh();
        let mut tick = 0u64;
        let before = used_bytes();
        let first = serve_crowd(&crowd, &mut listener, &mut tick);
        let second_alone = crowd.echoed(1) && !crowd.echoed(0);
        let then = serve_crowd(&crowd, &mut listener, &mut tick);
        check!(
            first.is_ok_and(|s| s.peer == dialer::SECOND_CALLER)
                && second_alone
                && then.is_ok_and(|s| s.peer == dialer::CALLER)
                && crowd.echoed(0)
                && used_bytes() == before,
            "tcpnet: two interleaved peers are each answered with their own bytes"
        );
    }
    {
        let crowd = dialer::Crowd::new(dialer::Crowding::Flood);
        let mut listener = fresh();
        let mut tick = 0u64;
        let got = serve_crowd(&crowd, &mut listener, &mut tick);
        check!(
            got.is_ok_and(|s| s.peer == dialer::CALLER && s.half_open_dropped > 0)
                && crowd.echoed(0)
                && crowd.retransmits(0) == 0,
            "tcpnet: a SYN flood that never stops does not keep a real peer out"
        );
    }
    {
        let crowd = dialer::Crowd::new(dialer::Crowding::Strays);
        let mut listener = fresh();
        let mut tick = 0u64;
        let got = serve_crowd(&crowd, &mut listener, &mut tick);
        check!(
            got.is_ok_and(|s| s.peer == dialer::CALLER && s.refused == dialer::STRAYS)
                && crowd.echoed(0),
            "tcpnet: a stranger's RST and ACK leave another peer's connection alone"
        );
    }

    // 10..12 — SYN cookies (ADR-295). The key here is a proof's, never a machine's.
    const KEY: [u8; SECRET_LEN] = [0x5A; SECRET_LEN];
    let keyed = |key| {
        let mut l = fresh();
        l.set_cookie_key(key);
        l
    };
    // The same storm with and without the key: the second half is what shows the first half's
    // peer got in through the cookie and not through luck.
    {
        let mut run = |key| {
            let crowd = dialer::Crowd::new(dialer::Crowding::Storm);
            let mut listener = keyed(key);
            let mut tick = 0u64;
            let got = serve_crowd(&crowd, &mut listener, &mut tick);
            (
                got.map(|s| s.peer),
                crowd.echoed(0),
                crowd.retransmits(0),
                listener.cookies_sent,
            )
        };
        let with = run(Some(KEY));
        let without = run(None);
        check!(
            matches!(with, (Ok(dialer::CALLER), true, 0, sent) if sent > 0)
                && without.0.is_err()
                && !without.1,
            "tcpnet: more SYNs than slots between every segment do not displace a real peer"
        );
    }
    {
        let mut tx = [0u8; TX_BUF_MIN];
        let mut listener = keyed(Some(KEY));
        let period = dialer::RTO * COOKIE_PERIOD_RTOS;
        let cookie = take_cookie(&mut listener, &mut tx);
        let good = cookie.map(cookie_ack);
        let ok = good.is_some_and(|good| {
            let forged = [
                TcpView {
                    ack: good.ack.wrapping_add(1),
                    ..good
                },
                TcpView {
                    seq: good.seq.wrapping_add(1),
                    ..good
                },
                TcpView {
                    sport: good.sport + 1,
                    ..good
                },
                TcpView {
                    src: dialer::SECOND_CALLER,
                    ..good
                },
            ];
            let mut refused = forged
                .iter()
                .all(|v| !opens(&mut listener, v, COOKIE_NOW, &mut tx));
            // Expired: two counts on. Another listener's port: the same bytes, sent there.
            refused &= !opens(&mut listener, &good, COOKIE_NOW + 2 * period, &mut tx);
            let mut other = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT + 1, dialer::RTO);
            other.set_cookie_key(Some(KEY));
            let elsewhere = TcpView {
                dport: dialer::LISTEN_PORT + 1,
                ..good
            };
            refused &= !opens(&mut other, &elsewhere, COOKIE_NOW, &mut tx);
            let counted =
                listener.cookies_refused == forged.len() as u64 + 1 && other.cookies_refused == 1;
            // One count on it is still good.
            refused && counted && opens(&mut listener, &good, COOKIE_NOW + period, &mut tx)
        });
        check!(
            ok,
            "tcpnet: a forged, expired or misdirected cookie opens nothing and is counted"
        );
    }
    {
        let mut tx = [0u8; TX_BUF_MIN];
        let mut listener = keyed(Some(KEY));
        let stray = cookie_ack(0x1234_5678);
        let mut resets = 0;
        let mut exact = true;
        for _ in 0..RESET_BURST * 2 {
            if let Delivery::Reset(n) =
                listener.deliver(&stray, dialer::STATION, &mut |_, _| 0, COOKIE_NOW, &mut tx)
            {
                resets += 1;
                exact &= parse_ipv4(&tx[..n])
                    .ok()
                    .and_then(|ip| parse_tcp(&ip).ok().map(|v| (v.flags, v.seq)))
                    == Some((RST, stray.ack));
            }
        }
        let later = COOKIE_NOW + dialer::RTO * RESET_WINDOW_RTOS;
        let again = matches!(
            listener.deliver(&stray, dialer::STATION, &mut |_, _| 0, later, &mut tx),
            Delivery::Reset(_)
        );
        check!(
            resets == RESET_BURST && exact && again && listener.idle(),
            "tcpnet: an acknowledgement of nothing held is reset, at a bounded rate"
        );
    }
    Ok(n)
}

/// The cookie proofs' clock, peer sequence number and the handshake segments they hand-build.
const COOKIE_NOW: u64 = 1000;
const COOKIE_PEER_ISN: u32 = 0x6000;

fn from_caller(src: [u8; 4], seq: u32, ack: u32, flags: u8) -> TcpView<'static> {
    TcpView {
        src,
        sport: dialer::CALLER_PORT,
        dport: dialer::LISTEN_PORT,
        seq,
        ack,
        flags,
        window: RECV_CAP as u16,
        payload: &[],
    }
}

/// The acknowledgement that returns `cookie`.
fn cookie_ack(cookie: u32) -> TcpView<'static> {
    from_caller(
        dialer::CALLER,
        COOKIE_PEER_ISN + 1,
        cookie.wrapping_add(1),
        ACK,
    )
}

/// Fill the backlog with strangers' SYNs, then call: the cookie in the stateless answer.
fn take_cookie(listener: &mut Listener, tx: &mut [u8]) -> Option<u32> {
    for host in 0..LISTEN_BACKLOG as u8 {
        let syn = from_caller([10, 9, 0, host + 1], 1, 0, SYN);
        listener.deliver(&syn, dialer::STATION, &mut |_, _| 0, COOKIE_NOW, tx);
    }
    let syn = from_caller(dialer::CALLER, COOKIE_PEER_ISN, 0, SYN);
    match listener.deliver(&syn, dialer::STATION, &mut |_, _| 0, COOKIE_NOW, tx) {
        Delivery::Reply(n) => {
            let ip = parse_ipv4(&tx[..n]).ok()?;
            parse_tcp(&ip).ok().map(|v| v.seq)
        }
        _ => None,
    }
}

/// Whether `view` left an established connection in some slot.
fn opens(listener: &mut Listener, view: &TcpView<'_>, now: u64, tx: &mut [u8]) -> bool {
    matches!(
        listener.deliver(view, dialer::STATION, &mut |_, _| 0, now, tx),
        Delivery::Slot(i, _) if listener.slots[i].conn.state() == TcpState::Established
    )
}

/// One UDP question and its answer over any link (ADR-235): the question goes from this machine's
/// address, and the answer must come from `server:dport` to `sport`, both checksums verified.
/// Returns the answer's length in `reply` (truncated at its size), or [`LinkError::BudgetSpent`]
/// when `turns` waits pass with no such answer. Datagrams that are not the answer are skipped.
#[allow(clippy::too_many_arguments)]
pub fn udp_query<L: Ipv4Link + ?Sized>(
    link: &L,
    server: [u8; 4],
    sport: u16,
    dport: u16,
    ident: u16,
    question: &[u8],
    reply: &mut [u8],
    turns: u32,
) -> Result<usize, LinkError> {
    let mut buf = [0u8; 1500];
    let datagram = crate::udpv4::build_datagram(
        &mut buf,
        ident,
        link.local_ip(),
        server,
        sport,
        dport,
        question,
    )
    .ok_or(LinkError::TooLong)?;
    link.send_ipv4(datagram)?;
    for _ in 0..turns {
        // 400 000 polls a turn: over the 50 turns a name query takes, the same 20 000 000-poll wait
        // the virtio-only resolver had, which a cold first question (ARP, then the server) needs.
        let n = link.recv_ipv4(400_000, crate::udpv4::PROTOCOL_UDP, &mut buf)?;
        let Ok(ip) = parse_ipv4(&buf[..n]) else {
            continue;
        };
        if ip.src != server {
            continue;
        }
        let Ok(u) = crate::udpv4::parse_udp(&ip) else {
            continue;
        };
        if u.sport != dport || u.dport != sport {
            continue;
        }
        let take = u.payload.len().min(reply.len());
        reply[..take].copy_from_slice(&u.payload[..take]);
        return Ok(take);
    }
    Err(LinkError::BudgetSpent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_boot_suite_proves_every_pump_invariant() {
        let mut seen = 0;
        let n = tcpnet_suite(&mut || 0, |_, passed, name| {
            assert!(passed, "{name}");
            seen += 1;
        })
        .expect("the tcp pump suite should hold");
        assert_eq!(n, 12);
        assert_eq!(seen, 12);
    }

    /// Serve one [`dialer::Peer`] with a request buffer of `cap` bytes.
    fn served(peer: dialer::Peer, cap: usize) -> (Result<Served, LinkError>, dialer::Dialer) {
        let link = dialer::Dialer::new(peer);
        let mut conn = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
        let mut request = alloc::vec![0u8; cap];
        let mut tick = 0u64;
        let got = serve_once(
            &link,
            &mut conn,
            dialer::PLAN,
            &mut |_, _| dialer::LISTENER_ISS,
            &mut request,
            dialer::ANSWER,
            &mut || {
                tick += 1;
                tick
            },
        );
        (got, link)
    }

    /// "Answered" means delivered. A peer that asks and then stops acknowledging, or resets,
    /// was not answered, and the pump says so instead of reporting what it had staged.
    #[test]
    fn a_peer_that_goes_away_after_asking_is_not_reported_as_answered() {
        for peer in [
            dialer::Peer::SilentAfterAsking,
            dialer::Peer::ResetsAfterAsking,
        ] {
            let (got, link) = served(peer, 32);
            assert_eq!(got, Err(LinkError::ConnectionEnded), "{peer:?}");
            assert!(link.answered(b""), "{peer:?}");
        }
    }

    /// The case the half-open bound exists for: a stranger's lone SYN takes the port, its
    /// handshake is never finished, the port is freed, and the peer that dials afterwards is
    /// served - with the dropped handshake counted.
    #[test]
    fn a_real_peer_is_served_after_a_stranger_left_a_handshake_unfinished() {
        let (got, link) = served(dialer::Peer::StrangerFirst, 32);
        let done = got.expect("the second peer is served");
        assert_eq!(done.half_open_dropped, 1);
        assert_eq!(
            (done.peer, done.peer_port),
            (dialer::CALLER, dialer::CALLER_PORT)
        );
        assert_eq!(done.received, dialer::QUESTION.len());
        assert!(link.answered(dialer::ANSWER));
        assert_eq!(link.station_answered(), dialer::STATION);
    }

    /// A request is whole at the peer's close as well as at a line end, and when the caller's
    /// buffer is full: in each case the peer is answered instead of waited on.
    #[test]
    fn a_request_is_whole_at_the_peers_close_and_when_the_buffer_is_full() {
        let (closed, link) = served(dialer::Peer::ClosesWithoutLineEnd, 32);
        assert_eq!(closed.map(|s| s.received), Ok(dialer::QUESTION.len() - 1));
        assert!(link.answered(dialer::ANSWER));

        let (full, link) = served(dialer::Peer::Asks, 3);
        assert_eq!(full.map(|s| s.received), Ok(3));
        assert!(link.answered(dialer::ANSWER));
    }

    /// A peer that completed the handshake has its own time, and one that overstays is RESET:
    /// it learns the connection is over instead of retransmitting to a machine that left.
    #[test]
    fn a_peer_that_connects_and_says_nothing_is_reset_when_its_time_is_up() {
        let link = dialer::Dialer::new(dialer::Peer::ConnectsAndSaysNothing);
        let mut conn = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
        let mut request = [0u8; 16];
        let mut tick = 0u64;
        let plan = ServePlan {
            peer_ticks: 200,
            ..dialer::PLAN
        };
        let got = serve_once(
            &link,
            &mut conn,
            plan,
            &mut |_, _| dialer::LISTENER_ISS,
            &mut request,
            dialer::ANSWER,
            &mut || {
                tick += 1;
                tick
            },
        );
        assert_eq!(got, Err(LinkError::BudgetSpent));
        assert!(conn.idle() && conn.overstayed == 1);
        assert_eq!(link.caller_state(), TcpState::Closed);
    }

    /// The wait for a peer does not cut a peer that has already called: the caller's clock is
    /// far past `ticks` before this peer is done, and it is served all the same.
    #[test]
    fn the_wait_for_a_peer_does_not_cut_one_that_is_being_served() {
        let link = dialer::Dialer::new(dialer::Peer::Asks);
        let mut conn = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
        let mut request = [0u8; 16];
        let mut tick = 0u64;
        let plan = ServePlan {
            ticks: 8,
            ..dialer::PLAN
        };
        let got = serve_once(
            &link,
            &mut conn,
            plan,
            &mut |_, _| dialer::LISTENER_ISS,
            &mut request,
            dialer::ANSWER,
            &mut || {
                tick += 1;
                tick
            },
        );
        assert!(got.is_ok(), "{got:?}");
        assert!(tick > 8 && link.answered(dialer::ANSWER));
    }

    /// An answer computed from the request, and a listener that keeps its port between calls:
    /// one connection value serves a first peer, waits out a silence still listening, and serves
    /// a second.
    #[test]
    fn a_listener_computes_its_answer_and_keeps_its_port_between_peers() {
        let mut conn = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
        let mut tick = 0u64;
        let mut answer_buf = [0u8; 16];
        let mut round = |link: &dialer::Dialer, conn: &mut Listener, plan: ServePlan| {
            let mut request = [0u8; 16];
            let mut shout = |asked: &[u8], out: &mut [u8]| {
                out[..asked.len()].copy_from_slice(asked);
                out[..asked.len()].make_ascii_uppercase();
                asked.len()
            };
            serve(
                link,
                conn,
                plan,
                &mut |_, _| dialer::LISTENER_ISS,
                &mut request,
                Answer::Computed(&mut answer_buf, &mut shout),
                &mut || {
                    tick += 1;
                    tick
                },
            )
        };
        let first = dialer::Dialer::new(dialer::Peer::Asks);
        assert!(round(&first, &mut conn, dialer::PLAN).is_ok());
        assert!(first.answered(b"PING\n"));

        let nobody = dialer::Dialer::new(dialer::Peer::Absent);
        let brief = ServePlan {
            ticks: 20,
            ..dialer::PLAN
        };
        assert_eq!(
            round(&nobody, &mut conn, brief),
            Err(LinkError::BudgetSpent)
        );
        assert!(conn.idle());
        // Still listening: the next call takes a peer without closing the port in between.
        assert_eq!(
            round(&nobody, &mut conn, brief),
            Err(LinkError::BudgetSpent)
        );

        let second = dialer::Dialer::new(dialer::Peer::Asks);
        assert!(round(&second, &mut conn, dialer::PLAN).is_ok());
        assert!(second.answered(b"PING\n"));
    }

    /// More peers than slots, one after another on one listener: a finished slot is free again.
    #[test]
    fn a_listener_serves_more_peers_than_it_has_slots() {
        let mut conn = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
        let mut tick = 0u64;
        for _ in 0..LISTEN_BACKLOG * 2 {
            let link = dialer::Dialer::new(dialer::Peer::Asks);
            let mut request = [0u8; 16];
            let got = serve_once(
                &link,
                &mut conn,
                dialer::PLAN,
                &mut |_, _| dialer::LISTENER_ISS,
                &mut request,
                dialer::ANSWER,
                &mut || {
                    tick += 1;
                    tick
                },
            );
            assert!(got.is_ok() && link.answered(dialer::ANSWER), "{got:?}");
        }
    }

    /// A peer waiting while another's answer is computed is not charged for the computing.
    #[test]
    fn a_waiting_peer_outlives_a_long_computation() {
        let plan = ServePlan {
            peer_ticks: 1000,
            ..dialer::PLAN
        };
        let crowd = dialer::Crowd::new(dialer::Crowding::Interleaved);
        let mut conn = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
        let tick = core::cell::Cell::new(0u64);
        for peer in [dialer::SECOND_CALLER, dialer::CALLER] {
            let (mut request, mut reply) = ([0u8; 32], [0u8; 32]);
            let mut slow = |asked: &[u8], out: &mut [u8]| {
                tick.set(tick.get() + plan.peer_ticks * 2);
                out[..asked.len()].copy_from_slice(&asked.to_ascii_uppercase());
                asked.len()
            };
            let got = serve(
                &crowd,
                &mut conn,
                plan,
                &mut |_, _| dialer::LISTENER_ISS,
                &mut request,
                Answer::Computed(&mut reply, &mut slow),
                &mut || {
                    tick.set(tick.get() + 1);
                    tick.get()
                },
            );
            assert!(got.is_ok_and(|s| s.peer == peer), "{got:?}");
            // Nor is the computing counted as its silence (ADR-305).
            for slot in conn.slots.iter().filter(|s| s.taken() && !s.answering) {
                assert!(tick.get() - slot.heard < plan.peer_ticks);
            }
        }
        assert!(crowd.echoed(0) && crowd.echoed(1));
        assert_eq!(conn.overstayed, 0);
    }

    /// With every slot established a SYN gets no cookie, since no slot could back it, and a
    /// valid acknowledgement is dropped without a reset, so the peer's retransmission gets in.
    #[test]
    fn established_peers_are_never_replaced_by_a_cookie() {
        let mut tx = [0u8; TX_BUF_MIN];
        let mut listener = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
        listener.set_cookie_key(Some([7; SECRET_LEN]));
        let cookie = take_cookie(&mut listener, &mut tx).unwrap();
        // Four other peers complete their handshakes through cookies of their own.
        for host in 1..=LISTEN_BACKLOG as u8 {
            let src = [10, 8, 0, host];
            let syn = from_caller(src, 9, 0, SYN);
            let Delivery::Reply(n) =
                listener.deliver(&syn, dialer::STATION, &mut |_, _| 0, COOKIE_NOW, &mut tx)
            else {
                panic!("a half-open backlog answers statelessly");
            };
            let theirs = parse_tcp(&parse_ipv4(&tx[..n]).unwrap()).unwrap().seq;
            let ack = from_caller(src, 10, theirs.wrapping_add(1), ACK);
            assert!(opens(&mut listener, &ack, COOKIE_NOW, &mut tx));
        }
        assert_eq!(listener.half_open_dropped, LISTEN_BACKLOG as u64);
        let syn = from_caller([10, 8, 1, 1], 9, 0, SYN);
        for view in [syn, cookie_ack(cookie)] {
            assert!(matches!(
                listener.deliver(&view, dialer::STATION, &mut |_, _| 0, COOKIE_NOW, &mut tx),
                Delivery::Dropped
            ));
        }
        assert_eq!((listener.cookies_refused, listener.resets_sent), (0, 0));
    }

    /// The proofs' grace in ticks.
    const GRACE: u64 = dialer::RTO * REQUEST_GRACE_RTOS;

    /// A peer at `10.8.0.host` returns a good cookie, carrying `bytes`; what the listener did.
    fn join(listener: &mut Listener, host: u8, now: u64, bytes: &[u8], tx: &mut [u8]) -> Delivery {
        let key = listener.cookie_key.unwrap();
        let mut view = from_caller([10, 8, 0, host], COOKIE_PEER_ISN + 1, 0, ACK);
        view.sport += u16::from(listener.admitted as u8);
        let cookie = listener.cookie(&key, &view, COOKIE_PEER_ISN, listener.cookie_count(now));
        view.ack = cookie.wrapping_add(1);
        view.payload = bytes;
        listener.deliver(&view, [host; 6], &mut |_, _| 0, now, tx)
    }

    /// A keyed listener whose four slots are established at [`COOKIE_NOW`] by these hosts.
    fn full(hosts: [u8; LISTEN_BACKLOG], tx: &mut [u8]) -> Listener {
        let mut listener = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
        listener.set_cookie_key(Some([7; SECRET_LEN]));
        for host in hosts {
            assert!(matches!(
                join(&mut listener, host, COOKIE_NOW, b"", tx),
                Delivery::Slot(..)
            ));
        }
        listener.note_progress(COOKIE_NOW);
        listener
    }

    fn hosts_of(listener: &Listener) -> [u8; LISTEN_BACKLOG] {
        core::array::from_fn(|i| listener.slots[i].conn.peer().0[3])
    }

    /// More of the request from the peer in slot `i`.
    fn say(listener: &mut Listener, i: usize, bytes: &[u8], now: u64, tx: &mut [u8]) {
        let (src, sport) = listener.slots[i].conn.peer();
        let key = listener.cookie_key.unwrap();
        let mut view = from_caller(src, COOKIE_PEER_ISN + 1, 0, ACK);
        view.sport = sport;
        let cookie = listener.cookie(
            &key,
            &view,
            COOKIE_PEER_ISN,
            listener.cookie_count(COOKIE_NOW),
        );
        view.seq += listener.slots[i].conn.received().len() as u32;
        view.ack = cookie.wrapping_add(1);
        view.payload = bytes;
        let got = listener.deliver(&view, listener.slots[i].station, &mut |_, _| 0, now, tx);
        assert!(matches!(got, Delivery::Slot(_, TcpEvent::Data(_))));
        listener.note_progress(now);
    }

    /// A silent peer keeps its slot for the grace and no longer, is told when it loses it, and
    /// loses nothing while a slot is free.
    #[test]
    fn a_silent_peer_gives_way_after_the_grace_and_is_told() {
        let mut tx = [0u8; TX_BUF_MIN];
        let mut listener = full([1, 2, 3, 4], &mut tx);
        let early = join(&mut listener, 5, COOKIE_NOW + GRACE - 1, b"", &mut tx);
        assert!(matches!(early, Delivery::Dropped));
        let due = join(&mut listener, 5, COOKIE_NOW + GRACE, b"", &mut tx);
        let Delivery::Displaced(n, station) = due else {
            panic!("a silent peer gives way");
        };
        let ip = parse_ipv4(&tx[..n]).unwrap();
        let reset = parse_tcp(&ip).unwrap();
        assert_eq!((reset.flags & RST, ip.dst[3]), (RST, station[0]));
        assert_eq!((listener.displaced, listener.half_open_dropped), (1, 0));
        assert!(hosts_of(&listener).contains(&5));

        let mut roomy = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
        roomy.set_cookie_key(Some([7; SECRET_LEN]));
        join(&mut roomy, 1, COOKIE_NOW, b"", &mut tx);
        roomy.note_progress(COOKIE_NOW);
        let got = join(&mut roomy, 2, COOKIE_NOW + 10 * GRACE, b"", &mut tx);
        assert!(matches!(got, Delivery::Slot(..)) && roomy.displaced == 0);
    }

    /// Progress is new bytes at the floor rate: that peer outlasts every newcomer, one that
    /// dribbles under the floor does not, and neither does one whose request is not the newest.
    #[test]
    fn only_a_request_that_grows_fast_enough_keeps_its_slot() {
        let mut tx = [0u8; TX_BUF_MIN];
        let mut listener = full([1, 2, 3, 4], &mut tx);
        let mut now = COOKIE_NOW;
        // Slot 0 sends the floor in each grace, slot 1 one byte, slot 2 a whole line.
        say(&mut listener, 2, b"hi\n", now, &mut tx);
        for _ in 0..3 {
            now += GRACE - 1;
            say(
                &mut listener,
                0,
                &[b'a'; REQUEST_PROGRESS_BYTES],
                now,
                &mut tx,
            );
            say(&mut listener, 1, b"b", now, &mut tx);
        }
        let mut gone = [0u8; 2];
        for (n, host) in gone.iter_mut().zip([5u8, 6]) {
            let before = hosts_of(&listener);
            assert!(matches!(
                join(&mut listener, host, now, b"", &mut tx),
                Delivery::Displaced(..)
            ));
            listener.note_progress(now);
            *n = *before
                .iter()
                .find(|h| !hosts_of(&listener).contains(h))
                .unwrap();
        }
        gone.sort_unstable();
        assert_eq!(gone, [2, 4], "the silent and the dribbler");
        // The trickler, the finished one and two fresh ones: nobody else gives way.
        let got = join(&mut listener, 9, now, b"", &mut tx);
        assert!(
            matches!(got, Delivery::Dropped),
            "{:?}",
            hosts_of(&listener)
        );
    }

    /// One address holding every slot, however fresh, cannot keep another out; it cannot then
    /// take back that other's only slot, and two connections from one address are left alone
    /// while the newcomer already holds one.
    #[test]
    fn one_address_cannot_keep_another_out() {
        let mut tx = [0u8; TX_BUF_MIN];
        let mut listener = full([1, 1, 1, 1], &mut tx);
        let got = join(&mut listener, 2, COOKIE_NOW, b"", &mut tx);
        assert!(matches!(got, Delivery::Displaced(..)));
        listener.note_progress(COOKIE_NOW);
        for host in [1, 2] {
            let got = join(&mut listener, host, COOKIE_NOW, b"", &mut tx);
            assert!(matches!(got, Delivery::Dropped), "{host}");
        }
        assert_eq!(hosts_of(&listener).iter().filter(|&&h| h == 1).count(), 3);
    }

    /// The peer being answered is silent by nature and is never the one to give way; a SYN
    /// without a key displaces nothing.
    #[test]
    fn the_answered_peer_and_an_unkeyed_listener_displace_nothing() {
        let mut tx = [0u8; TX_BUF_MIN];
        let mut listener = full([1, 1, 1, 1], &mut tx);
        listener.slots.iter_mut().for_each(|s| s.answering = true);
        let got = join(&mut listener, 2, COOKIE_NOW + 10 * GRACE, b"", &mut tx);
        assert!(matches!(got, Delivery::Dropped));

        listener.slots.iter_mut().for_each(|s| s.answering = false);
        listener.set_cookie_key(None);
        let syn = from_caller([10, 8, 1, 1], 9, 0, SYN);
        let got = listener.deliver(
            &syn,
            [9; 6],
            &mut |_, _| 0,
            COOKIE_NOW + 10 * GRACE,
            &mut tx,
        );
        assert!(matches!(got, Delivery::Dropped) && listener.displaced == 0);
    }

    /// Through `serve`: four peers that completed the handshake and say nothing, then a real
    /// client. Its SYN is dropped while they are fresh and it is answered once one is stale,
    /// well before any of them overstays.
    #[test]
    fn a_real_client_gets_past_four_silent_peers() {
        let mut tx = [0u8; TX_BUF_MIN];
        let mut listener = full([1, 2, 3, 4], &mut tx);
        let link = dialer::Dialer::new(dialer::Peer::Asks);
        let mut request = [0u8; 16];
        let mut tick = COOKIE_NOW;
        let got = serve_once(
            &link,
            &mut listener,
            ServePlan {
                peer_ticks: 100 * GRACE,
                ..dialer::PLAN
            },
            &mut |_, _| 0,
            &mut request,
            dialer::ANSWER,
            &mut || {
                tick += 1;
                tick
            },
        );
        assert!(got.is_ok_and(|s| s.peer == dialer::CALLER), "{got:?}");
        assert!(link.answered(dialer::ANSWER));
        assert_eq!(listener.slots.iter().filter(|s| s.answering).count(), 1);
        assert!(tick >= COOKIE_NOW + GRACE);
        assert_eq!((listener.displaced, listener.overstayed), (1, 0));
    }

    /// The same acknowledgement again, while its connection is held, takes no second slot.
    #[test]
    fn a_replayed_cookie_takes_no_second_slot() {
        let mut tx = [0u8; TX_BUF_MIN];
        let mut listener = Listener::new(dialer::LISTENER, dialer::LISTEN_PORT, dialer::RTO);
        listener.set_cookie_key(Some([7; SECRET_LEN]));
        let good = cookie_ack(take_cookie(&mut listener, &mut tx).unwrap());
        assert!(opens(&mut listener, &good, COOKIE_NOW, &mut tx));
        let admitted = listener.admitted;
        let again = listener.deliver(&good, dialer::STATION, &mut |_, _| 0, COOKIE_NOW, &mut tx);
        assert!(matches!(again, Delivery::Slot(..)));
        assert_eq!(listener.admitted, admitted);
        assert_eq!(listener.slots.iter().filter(|s| s.taken()).count(), 1);
    }

    /// Only a secret from the entropy source keys cookies, and never as itself.
    #[test]
    fn cookies_are_keyed_only_from_entropy() {
        use crate::netguard::NetSecret;
        assert_eq!(NetSecret::new(Err("no device"), 5).cookie_key(), None);
        let key = |byte| {
            NetSecret::new(Ok([byte; SECRET_LEN]), 0)
                .cookie_key()
                .unwrap()
        };
        assert!(key(1) != [1; SECRET_LEN] && key(1) != key(2));
    }

    /// A link records what was sent and plays back a list of arrivals.
    struct Scripted {
        sent: core::cell::RefCell<alloc::vec::Vec<alloc::vec::Vec<u8>>>,
        arrivals: core::cell::RefCell<alloc::vec::Vec<alloc::vec::Vec<u8>>>,
    }

    impl Ipv4Link for Scripted {
        fn send_ipv4(&self, d: &[u8]) -> Result<(), LinkError> {
            self.sent.borrow_mut().push(d.to_vec());
            Ok(())
        }
        fn recv_ipv4(&self, _: u64, _: u8, out: &mut [u8]) -> Result<usize, LinkError> {
            let mut a = self.arrivals.borrow_mut();
            if a.is_empty() {
                return Ok(0);
            }
            let d = a.remove(0);
            out[..d.len()].copy_from_slice(&d);
            Ok(d.len())
        }
        fn local_ip(&self) -> [u8; 4] {
            [192, 168, 76, 15]
        }
    }

    #[test]
    fn a_udp_query_takes_only_the_answer_from_its_server_and_port() {
        use crate::udpv4::{build_datagram, parse_ipv4, parse_udp};
        let me = [192, 168, 76, 15];
        let server = [192, 168, 76, 3];
        let dgram = |src: [u8; 4], sport: u16, dport: u16, body: &[u8]| {
            let mut b = [0u8; 256];
            build_datagram(&mut b, 1, src, me, sport, dport, body)
                .unwrap()
                .to_vec()
        };
        let link = Scripted {
            sent: Default::default(),
            arrivals: core::cell::RefCell::new(alloc::vec![
                dgram([192, 168, 76, 9], 53, 40_000, b"impostor"),
                dgram(server, 54, 40_000, b"wrong port"),
                dgram(server, 53, 40_001, b"other query"),
                dgram(server, 53, 40_000, b"the answer"),
            ]),
        };
        let mut reply = [0u8; 64];
        let n = udp_query(&link, server, 40_000, 53, 7, b"q?", &mut reply, 10).unwrap();
        assert_eq!(&reply[..n], b"the answer");
        let sent = link.sent.borrow()[0].clone();
        let ip = parse_ipv4(&sent).unwrap();
        let u = parse_udp(&ip).unwrap();
        assert_eq!(
            (ip.src, ip.dst, u.sport, u.dport, u.payload),
            (me, server, 40_000, 53, &b"q?"[..])
        );
        // Nothing more arrives: the budget ends the wait by name.
        assert_eq!(
            udp_query(&link, server, 40_000, 53, 8, b"q?", &mut reply, 3),
            Err(LinkError::BudgetSpent)
        );
    }
}
