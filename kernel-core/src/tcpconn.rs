//! A TCP connection as a bounded state machine with no device in it (REQ-NET-004, ADR-138).
//!
//! The wire lives in [`crate::tcp`]; what lives here is the part that has to be right when a peer
//! is hostile, slow, or gone: which segments are acceptable, what an acknowledgement means, when a
//! segment is retransmitted, and when a connection gives up and says so.
//!
//! The shape is the same one the file panel and the scheduler use, for the same reasons:
//!
//! * **No device.** The connection never touches virtio-net. It is FED parsed segments and it
//!   HANDS BACK bytes to transmit, so it can be proved on every CPU at boot with no NIC attached,
//!   and so a slow device can never be a stalled state machine.
//! * **No allocation, ever.** The send and receive buffers are fixed arrays sized at construction.
//!   On a heap that never frees (ADR-063), a per-segment allocation is a leak, and a connection
//!   handles a segment every time the wire does.
//! * **Total, with named refusals.** Every operation is defined in every state. A `send` before
//!   the handshake, an acknowledgement of data never sent, a segment for another port, a peer that
//!   never answers — each is a distinct refusal, counted, never a silent drop.
//!
//! ## What this connection deliberately does NOT do
//!
//! No selective acknowledgement, no window scaling, and no simultaneous open.
//! The retransmission timeout is estimated from measured round trips (RFC 6298, ADR-233), never
//! below the caller's initial value. Each omission is a thing a browser's
//! transport can live without on this wire, and each is stated here rather than discovered by
//! someone reading the code for it.
//!
//! ## Segments that arrive out of order (REQ-NET-014, ADR-316)
//!
//! Data inside the advertised window is put in the receive buffer at its own offset and recorded
//! in a table of [`HELD_RANGES`] ranges; it is delivered when the gap before it fills. A byte once
//! accepted or held is never written again: a later, different copy of the same sequence numbers
//! is how data is injected into a stream, so the first copy wins.
//!
//! ## Loss and congestion on the sending side (REQ-NET-015, ADR-317)
//!
//! RFC 5681 in integers: the third duplicate acknowledgement resends the oldest segment without
//! waiting for the timer, and a congestion window (slow start, then congestion avoidance) bounds
//! what is in flight after a loss. No partial-acknowledgement recovery (RFC 6582).
//!
//! ## A closed window (REQ-NET-017, ADR-324)
//!
//! A reader that frees room says so, and a sender facing a zero window with nothing in flight
//! probes it with one byte on a backed-off timer, because that update can be lost. A peer that
//! answers is alive however long its window stays shut: the caller's own budget ends that wait.
//! One that does not answer ends after [`MAX_RETRIES`] probes.

use crate::tcp::{
    build_segment, seq_leq, seq_lt, Segment, TcpView, ACK, FIN, PSH, RST, SYN, TCP_HDR_MIN,
};
use crate::udpv4::IPV4_HDR_MIN;

/// Bytes staged for transmission but not yet acknowledged. A connection refuses to stage more
/// rather than growing, because growing is how a peer that stops acknowledging exhausts a heap.
/// Four full segments: a lost one can be followed by three, whose duplicate acknowledgements are
/// what [`DUP_ACK_THRESHOLD`] counts.
pub const SEND_CAP: usize = 4 * MSS;
/// Bytes received and not yet read by the application above.
pub const RECV_CAP: usize = 2048;
/// The largest payload this stack puts in one segment. Conservative on purpose: 536 is the IPv4
/// default MSS every host must accept without knowing the path.
pub const MSS: usize = 536;
/// Duplicate acknowledgements that mean a segment was lost rather than late (RFC 5681 3.2).
const DUP_ACK_THRESHOLD: u8 = 3;
/// The congestion window a connection starts with, for this MSS (RFC 5681 section 3.1).
const INITIAL_CWND: usize = 4 * MSS;
/// The slow-start threshold never falls below this (RFC 5681 equation 4).
const SSTHRESH_FLOOR: usize = 2 * MSS;
/// How much more room than last advertised is worth telling the peer unasked (the receiver's
/// silly-window rule, RFC 1122 section 4.2.3.3).
const WINDOW_UPDATE_MIN: usize = if RECV_CAP / 2 < MSS {
    RECV_CAP / 2
} else {
    MSS
};
/// The smallest buffer `poll_transmit` can ever need.
pub const TX_BUF_MIN: usize = IPV4_HDR_MIN + TCP_HDR_MIN + MSS;
/// The first octet from which an IPv4 address is no single host's: 224.0.0.0 and above are
/// multicast, reserved and the broadcast address.
const FIRST_GROUP_OCTET: u8 = 224;
/// Whether no single host can have `src` as its address, seen from a machine at `local`.
pub fn no_such_peer(src: [u8; 4], local: [u8; 4]) -> bool {
    src == [0; 4] || src[0] >= FIRST_GROUP_OCTET || src == local
}
/// Separate runs of out-of-order bytes held at once; a segment needing one more is dropped. Four
/// covers one loss in a full window (at most three segments can follow it) with one to spare.
pub const HELD_RANGES: usize = 4;
/// Duplicate acknowledgements owed at once: enough for a peer's three-duplicate threshold, and a
/// bound on what a flood of out-of-order segments can make this side send.
const DUP_ACKS_OWED_MAX: u8 = 8;
/// How many times one segment is retransmitted before the connection declares the peer gone.
pub const MAX_RETRIES: u8 = 5;
/// The estimated timeout never exceeds this many initial timeouts (60 s at the console's 200 ms).
pub const RTO_CEILING: u64 = 300;

/// Where the connection is. RFC 793's state names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TcpState {
    Closed,
    /// Waiting for any peer's SYN on this port (a passive open, ADR-276). No peer is known yet.
    Listen,
    SynSent,
    /// A peer's SYN was accepted and answered; its acknowledgement of ours is awaited. Bounded
    /// in time: an unanswered SYN+ACK returns the listener to [`TcpState::Listen`].
    SynReceived,
    Established,
    /// Our FIN is sent and unacknowledged.
    FinWait1,
    /// Our FIN is acknowledged; the peer may still send.
    FinWait2,
    /// Both sides sent FIN; ours is unacknowledged.
    Closing,
    /// The peer sent FIN first; we may still send.
    CloseWait,
    /// Our FIN followed the peer's and is unacknowledged.
    LastAck,
    /// Both FINs are acknowledged; the connection is over for this stack's purposes.
    TimeWait,
}

/// Why the connection did nothing. Named, so a refusal can be counted and tested rather than
/// inferred from an absence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TcpRefusal {
    /// `open` on a connection that is not closed.
    AlreadyOpen,
    /// `send` before the handshake completed, or after the sending half was closed.
    NotEstablished,
    /// The staged bytes would not fit and the connection will not grow to hold them.
    SendFull,
    /// A segment whose ports are not this connection's pair.
    NotOurs,
    /// A segment that is neither the next byte expected nor one this side can hold: outside the
    /// receive window, a range too many, or no data. Dropped and re-acknowledged.
    OutOfWindow,
    /// An acknowledgement of bytes that were never sent.
    AckTooHigh,
    /// The peer reset the connection.
    Reset,
    /// The retransmission budget is spent; the peer is treated as gone.
    PeerGone,
    /// Received data that does not fit the receive buffer. Dropped without advancing the
    /// acknowledgement, so the peer sends it again once the application has read.
    RecvFull,
    /// A reset inside the receive window but not at its first byte (RFC 5961 section 3.2): only
    /// a peer that sees our acknowledgements can send the exact one, so this one is answered with
    /// a challenge acknowledgement and the connection stays.
    ResetNotExact,
    /// A listener was sent something other than a bare SYN: an acknowledgement, a reset, a FIN,
    /// or a second SYN that is not the first one again. Dropped, and nothing is sent back.
    NotASyn,
    /// A SYN carrying payload. This stack keeps no bytes for a connection that does not exist.
    SynWithData,
    /// A SYN whose source no host can have: the zero address, a broadcast or multicast one, or
    /// this machine's own. Answering it would send a SYN+ACK to everyone, to nobody, or to
    /// this listener itself.
    NoSuchPeer,
}

/// What a received segment meant to the layer above.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TcpEvent {
    /// Nothing that changes the caller's world.
    Nothing,
    /// A listener accepted a peer's SYN; its own SYN+ACK is owed to the wire.
    Incoming,
    /// The handshake completed; the connection may now carry bytes.
    Connected,
    /// Payload arrived and is readable with [`Connection::recv`].
    Data(usize),
    /// The peer closed its sending half.
    PeerClosed,
    /// The connection ended, for the named reason.
    Ended(TcpRefusal),
    /// The segment was refused, for the named reason.
    Refused(TcpRefusal),
}

/// One connection: opened by this machine ([`Connection::open`]) or by a peer
/// ([`Connection::listen`], ADR-276).
pub struct Connection {
    state: TcpState,
    local: [u8; 4],
    remote: [u8; 4],
    lport: u16,
    rport: u16,

    /// Oldest unacknowledged sequence number.
    snd_una: u32,
    /// Next sequence number to use for new data.
    snd_nxt: u32,
    /// What the peer said it can receive.
    snd_wnd: u32,
    /// Next sequence number expected from the peer.
    rcv_nxt: u32,
    /// Congestion window and slow-start threshold, in bytes (RFC 5681).
    cwnd: usize,
    ssthresh: usize,
    /// Duplicate acknowledgements in a row; at the threshold and above, recovering.
    dup_acks: u8,
    /// The oldest segment is to be resent now, without waiting for the timer.
    resend_due: bool,
    /// The wait before the next zero-window probe; 0 while there is no closed window to probe.
    persist: u64,
    /// The window in the last segment sent.
    advertised: usize,

    /// Staged bytes. `send[..send_len]` starts at `snd_una`; `in_flight` of them have been sent.
    send: [u8; SEND_CAP],
    send_len: usize,
    in_flight: usize,

    recv: [u8; RECV_CAP],
    recv_len: usize,
    /// Out-of-order bytes waiting in `recv`: `[start, end)` as offsets from `rcv_nxt`, disjoint
    /// and not touching, the first `held_len` entries. Offsets, so sequence wrap never shows.
    held: [(usize, usize); HELD_RANGES],
    held_len: usize,
    /// Acknowledgements still owed for out-of-order segments, one each (the peer counts them).
    dup_acks_owed: u8,

    /// The application asked to close; a FIN follows once the staged bytes are acknowledged.
    close_pending: bool,
    /// The sequence number our FIN occupies, once it has been sent. Recorded rather than
    /// recomputed: `snd_una` moves when the acknowledgement that covers the FIN arrives, so a
    /// derived answer would be computed from a number that has already changed.
    fin_seq: Option<u32>,
    /// Something arrived that the peer must be told we saw.
    ack_due: bool,
    /// The handshake's SYN has not gone out yet. A separate fact from the retransmission timer,
    /// because a connection opened at tick zero has no "one timeout ago" to point at, and must not
    /// wait a whole timeout before saying hello.
    syn_due: bool,

    /// Retransmission timeout, in the caller's own tick units (RFC 6298, ADR-233): starts at the
    /// caller's value, which is also its floor, and follows the measured round trips above it.
    rto: u64,
    rto_floor: u64,
    /// Smoothed round trip x8 and its mean deviation x4 (Jacobson's fixed point); 0 = no sample yet.
    srtt8: u64,
    rttvar4: u64,
    /// The one segment being timed: the acknowledgement that completes it, and when it was sent.
    /// Cleared by any retransmission (Karn's rule: an ambiguous echo is not a measurement).
    timing: Option<(u32, u64)>,
    last_tx: u64,
    retries: u8,
    ident: u16,

    /// Counters. Every one of these is a fact a boot log or an operator can ask for.
    pub segments_in: u64,
    pub segments_out: u64,
    pub retransmits: u64,
    pub refusals: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// Segments that arrived ahead of a gap and were kept.
    pub segments_held: u64,
    /// Retransmissions sent on duplicate acknowledgements (also counted in `retransmits`).
    pub fast_retransmits: u64,
    /// Probes sent into a zero window.
    pub window_probes: u64,
}

impl Connection {
    /// A closed connection between this address/port and that one. Nothing is sent, and nothing is
    /// allocated here or ever after.
    pub fn new(local: [u8; 4], lport: u16, remote: [u8; 4], rport: u16, rto: u64) -> Self {
        Connection {
            state: TcpState::Closed,
            local,
            remote,
            lport,
            rport,
            snd_una: 0,
            snd_nxt: 0,
            snd_wnd: 0,
            rcv_nxt: 0,
            cwnd: INITIAL_CWND,
            ssthresh: usize::MAX,
            dup_acks: 0,
            resend_due: false,
            persist: 0,
            advertised: RECV_CAP,
            send: [0; SEND_CAP],
            send_len: 0,
            in_flight: 0,
            recv: [0; RECV_CAP],
            recv_len: 0,
            held: [(0, 0); HELD_RANGES],
            held_len: 0,
            dup_acks_owed: 0,
            close_pending: false,
            fin_seq: None,
            ack_due: false,
            syn_due: false,
            rto: rto.max(1),
            rto_floor: rto.max(1),
            srtt8: 0,
            rttvar4: 0,
            timing: None,
            last_tx: 0,
            retries: 0,
            ident: 0,
            segments_in: 0,
            segments_out: 0,
            retransmits: 0,
            refusals: 0,
            bytes_in: 0,
            bytes_out: 0,
            segments_held: 0,
            fast_retransmits: 0,
            window_probes: 0,
        }
    }

    /// A closed listener on `local:lport`. It has no peer until [`Connection::accept`] takes one.
    pub fn listener(local: [u8; 4], lport: u16, rto: u64) -> Self {
        Connection::new(local, lport, [0; 4], 0, rto)
    }

    /// Wait for a peer to open a connection to this port (RFC 793's passive OPEN). Whatever an
    /// earlier connection left in the buffers and counters is discarded: one listener serves
    /// one peer after another, and no peer sees the last one's bytes.
    pub fn listen(&mut self) -> Result<(), TcpRefusal> {
        if !matches!(self.state, TcpState::Closed | TcpState::TimeWait) {
            self.refusals += 1;
            return Err(TcpRefusal::AlreadyOpen);
        }
        *self = Connection::listener(self.local, self.lport, self.rto_floor);
        self.state = TcpState::Listen;
        Ok(())
    }

    /// This machine's address, as given.
    pub fn local(&self) -> [u8; 4] {
        self.local
    }

    /// The retransmission timeout the connection started from.
    pub fn rto_floor(&self) -> u64 {
        self.rto_floor
    }

    /// The port this connection is on at this machine.
    pub fn local_port(&self) -> u16 {
        self.lport
    }

    /// The peer this connection is with: its address and port. Zero while listening.
    pub fn peer(&self) -> ([u8; 4], u16) {
        (self.remote, self.rport)
    }

    /// Take a peer's SYN while listening, with the initial sequence number the caller chose for
    /// THIS peer (RFC 6528 keys it on the 4-tuple, which is only known now). Only a bare SYN to
    /// this port is taken; everything else is refused by name and nothing is sent back, so a
    /// listener gives a scanner no reset to count. (A [`crate::tcpnet::Listener`] does send a
    /// rate-bounded reset to an acknowledgement of nothing it holds, ADR-295.)
    pub fn accept(&mut self, seg: &TcpView<'_>, iss: u32, now: u64) -> TcpEvent {
        if self.state != TcpState::Listen || seg.dport != self.lport {
            self.refusals += 1;
            return TcpEvent::Refused(TcpRefusal::NotOurs);
        }
        if seg.flags & (SYN | ACK | RST | FIN) != SYN {
            self.refusals += 1;
            return TcpEvent::Refused(TcpRefusal::NotASyn);
        }
        if !seg.payload.is_empty() {
            self.refusals += 1;
            return TcpEvent::Refused(TcpRefusal::SynWithData);
        }
        if no_such_peer(seg.src, self.local) {
            self.refusals += 1;
            return TcpEvent::Refused(TcpRefusal::NoSuchPeer);
        }
        self.remote = seg.src;
        self.rport = seg.sport;
        self.rcv_nxt = seg.seq.wrapping_add(1);
        self.snd_una = iss;
        self.snd_nxt = iss;
        self.snd_wnd = seg.window as u32;
        self.state = TcpState::SynReceived;
        self.syn_due = true;
        self.retries = 0;
        self.last_tx = now;
        self.segments_in += 1;
        TcpEvent::Incoming
    }

    /// Give up on the peer and TELL it: one reset at the next byte this side would send (RFC 793
    /// section 3.4), then closed. For a peer that is still there but has had its time; a peer that
    /// is simply dropped keeps retransmitting to a machine that has stopped answering.
    pub fn abort(&mut self, buf: &mut [u8]) -> Option<usize> {
        if matches!(
            self.state,
            TcpState::Closed | TcpState::Listen | TcpState::TimeWait
        ) {
            return None;
        }
        let seg = Segment {
            seq: self.snd_nxt,
            ack: self.rcv_nxt,
            flags: RST | ACK,
            window: 0,
            payload: &[],
        };
        self.state = TcpState::Closed;
        self.send_len = 0;
        self.in_flight = 0;
        self.emit(buf, seg)
    }

    /// Give up on a peer whose handshake never finished, and listen again.
    fn back_to_listen(&mut self) {
        self.remote = [0; 4];
        self.rport = 0;
        self.syn_due = false;
        self.rto = self.rto_floor;
        self.state = TcpState::Listen;
    }

    pub fn state(&self) -> TcpState {
        self.state
    }

    /// The retransmission timeout now, in the caller's tick units.
    pub fn rto(&self) -> u64 {
        self.rto
    }

    /// Fold one round-trip measurement into the estimate (RFC 6298 section 2): the first sets
    /// SRTT = R and RTTVAR = R/2, later ones move them by 1/8 and 1/4. RTO = SRTT + 4 RTTVAR
    /// (at least one tick), held between the caller's initial value and [`RTO_CEILING`] times it.
    fn sample_rtt(&mut self, r: u64) {
        if self.srtt8 == 0 {
            self.srtt8 = (r * 8).max(1);
            self.rttvar4 = r * 2;
        } else {
            let srtt = self.srtt8 / 8;
            self.rttvar4 = self.rttvar4 - self.rttvar4 / 4 + srtt.abs_diff(r);
            self.srtt8 = self.srtt8 - self.srtt8 / 8 + r;
        }
        let rto = self.srtt8 / 8 + self.rttvar4.max(1);
        self.rto = rto.clamp(self.rto_floor, self.rto_floor.saturating_mul(RTO_CEILING));
    }

    /// A retransmission timer expired: double the timeout and keep it until a clean measurement
    /// recomputes it (RFC 6298 sections 5.5 and 5.7). Otherwise, on a path slower than the
    /// initial timeout, every segment would be retransmitted before its echo, Karn's rule would
    /// discard every echo, and the estimate would never learn the path.
    fn back_off(&mut self) {
        self.timing = None;
        self.rto = (self.rto * 2).min(self.rto_floor.saturating_mul(RTO_CEILING));
    }

    /// Bytes readable right now.
    pub fn readable(&self) -> usize {
        self.recv_len
    }

    /// The received bytes without consuming them, so a listener can tell whose request is whole.
    pub fn received(&self) -> &[u8] {
        &self.recv[..self.recv_len]
    }

    /// Bytes staged and not yet acknowledged.
    pub fn unacked(&self) -> usize {
        self.send_len
    }

    /// Room left for staged bytes.
    pub fn writable(&self) -> usize {
        SEND_CAP - self.send_len
    }

    /// Begin the handshake with an initial sequence number the caller chose.
    ///
    /// The ISN is an argument rather than a constant because it must be unpredictable on a real
    /// network, and choosing it is the platform's job — the same posture as every other place in
    /// this tree where policy is handed in rather than invented at the bottom.
    pub fn open(&mut self, iss: u32, now: u64) -> Result<(), TcpRefusal> {
        if self.state != TcpState::Closed {
            self.refusals += 1;
            return Err(TcpRefusal::AlreadyOpen);
        }
        self.snd_una = iss;
        self.snd_nxt = iss;
        self.state = TcpState::SynSent;
        self.retries = 0;
        self.syn_due = true;
        self.last_tx = now;
        self.held_len = 0;
        self.dup_acks_owed = 0;
        self.cwnd = INITIAL_CWND;
        self.ssthresh = usize::MAX;
        self.dup_acks = 0;
        self.resend_due = false;
        self.persist = 0;
        Ok(())
    }

    /// Stage bytes for transmission, returning how many were accepted. A short accept is the
    /// truth about a bounded buffer; a refusal is what a caller gets when nothing fits.
    pub fn send(&mut self, bytes: &[u8]) -> Result<usize, TcpRefusal> {
        if !matches!(self.state, TcpState::Established | TcpState::CloseWait) || self.close_pending
        {
            self.refusals += 1;
            return Err(TcpRefusal::NotEstablished);
        }
        let room = self.writable();
        if room == 0 {
            self.refusals += 1;
            return Err(TcpRefusal::SendFull);
        }
        let take = bytes.len().min(room);
        self.send[self.send_len..self.send_len + take].copy_from_slice(&bytes[..take]);
        self.send_len += take;
        Ok(take)
    }

    /// Read received bytes, returning how many were copied out.
    pub fn recv(&mut self, out: &mut [u8]) -> usize {
        let take = self.recv_len.min(out.len());
        out[..take].copy_from_slice(&self.recv[..take]);
        // The whole tail moves: held bytes sit beyond `recv_len`.
        self.recv.copy_within(take.., 0);
        self.recv_len -= take;
        if RECV_CAP - self.recv_len >= self.advertised + WINDOW_UPDATE_MIN {
            self.ack_due = true;
        }
        take
    }

    /// Ask to close the sending half. Staged bytes are still sent; the FIN follows them.
    pub fn close(&mut self) -> Result<(), TcpRefusal> {
        match self.state {
            TcpState::Established | TcpState::CloseWait => {
                self.close_pending = true;
                Ok(())
            }
            TcpState::Closed => {
                self.refusals += 1;
                Err(TcpRefusal::NotEstablished)
            }
            // Already closing: asking twice is not an error, and must not send a second FIN.
            _ => Ok(()),
        }
    }

    /// Hand the connection a parsed segment. Returns what it meant.
    pub fn on_segment(&mut self, seg: &TcpView<'_>, now: u64) -> TcpEvent {
        if seg.src != self.remote || seg.sport != self.rport || seg.dport != self.lport {
            self.refusals += 1;
            return TcpEvent::Refused(TcpRefusal::NotOurs);
        }
        self.segments_in += 1;
        if seg.has(RST) {
            return self.on_reset(seg);
        }
        match self.state {
            TcpState::Closed => TcpEvent::Nothing,
            // The peer's FIN again: it did not hear our acknowledgement, so it is owed another.
            TcpState::TimeWait => {
                if seg.has(FIN) && seg.seq.wrapping_add(1) == self.rcv_nxt {
                    self.ack_due = true;
                }
                TcpEvent::Nothing
            }
            // A listener has no peer, so the 4-tuple check above already refused this segment;
            // a peer is only ever taken through `accept`.
            TcpState::Listen => TcpEvent::Refused(TcpRefusal::NotASyn),
            TcpState::SynSent => self.on_syn_ack(seg, now),
            TcpState::SynReceived => self.on_handshake_ack(seg, now),
            _ => self.on_open_segment(seg, now),
        }
    }

    /// The handshake's third segment, on the accepting side. Only an acknowledgement of exactly
    /// our SYN, at the next byte we expect, opens the connection; the peer's first SYN arriving
    /// again is its retransmission and is answered by ours, on the timer.
    fn on_handshake_ack(&mut self, seg: &TcpView<'_>, now: u64) -> TcpEvent {
        if seg.has(SYN) {
            if !seg.has(ACK) && seg.seq.wrapping_add(1) == self.rcv_nxt {
                return TcpEvent::Nothing;
            }
            self.refusals += 1;
            return TcpEvent::Refused(TcpRefusal::NotASyn);
        }
        if !seg.has(ACK) || seg.ack != self.snd_nxt.wrapping_add(1) {
            self.refusals += 1;
            return TcpEvent::Refused(TcpRefusal::AckTooHigh);
        }
        if seg.seq != self.rcv_nxt {
            self.refusals += 1;
            return TcpEvent::Refused(TcpRefusal::OutOfWindow);
        }
        self.snd_una = seg.ack;
        self.snd_nxt = seg.ack;
        self.state = TcpState::Established;
        // A SYN+ACK that went out once times the path; a retransmitted one is ambiguous (Karn).
        if self.retries == 1 && self.retransmits == 0 {
            self.sample_rtt(now.saturating_sub(self.last_tx));
        }
        self.retries = 0;
        self.last_tx = now;
        // The acknowledgement may carry the peer's first bytes.
        match self.on_open_segment(seg, now) {
            TcpEvent::Nothing => TcpEvent::Connected,
            other => other,
        }
    }

    /// A reset is believed only when it proves it saw this connection (ADR-265). Before the
    /// handshake that proof is acknowledging our SYN (RFC 793); after it, a sequence number exactly
    /// at `rcv_nxt` (RFC 5961 section 3.2). One elsewhere in the window earns a challenge
    /// acknowledgement, which the real peer answers with the exact reset if it meant one; one
    /// outside the window is dropped. Guessing a port pair is no longer enough to end a connection.
    fn on_reset(&mut self, seg: &TcpView<'_>) -> TcpEvent {
        let believed = match self.state {
            TcpState::Closed | TcpState::TimeWait | TcpState::Listen => return TcpEvent::Nothing,
            TcpState::SynSent => seg.has(ACK) && seg.ack == self.snd_nxt.wrapping_add(1),
            _ => seg.seq == self.rcv_nxt,
        };
        self.refusals += 1;
        if believed {
            // A half-open connection that is reset returns the listener to listening (RFC 793);
            // any other ends.
            if self.state == TcpState::SynReceived {
                self.back_to_listen();
            } else {
                self.state = TcpState::Closed;
            }
            self.send_len = 0;
            self.in_flight = 0;
            return TcpEvent::Ended(TcpRefusal::Reset);
        }
        let window = (RECV_CAP - self.recv_len) as u32;
        let handshaking = matches!(self.state, TcpState::SynSent | TcpState::SynReceived);
        if !handshaking && seg.seq.wrapping_sub(self.rcv_nxt) < window {
            self.ack_due = true;
            return TcpEvent::Refused(TcpRefusal::ResetNotExact);
        }
        TcpEvent::Refused(TcpRefusal::OutOfWindow)
    }

    /// The handshake's second segment. Anything that is not SYN+ACK acknowledging exactly our SYN
    /// is refused: an acknowledgement of something we never sent is either a bug or a peer
    /// guessing at our sequence space.
    fn on_syn_ack(&mut self, seg: &TcpView<'_>, now: u64) -> TcpEvent {
        if !(seg.has(SYN) && seg.has(ACK)) {
            self.refusals += 1;
            return TcpEvent::Refused(TcpRefusal::OutOfWindow);
        }
        if seg.ack != self.snd_nxt.wrapping_add(1) {
            self.refusals += 1;
            return TcpEvent::Refused(TcpRefusal::AckTooHigh);
        }
        self.snd_una = seg.ack;
        self.snd_nxt = seg.ack;
        self.rcv_nxt = seg.seq.wrapping_add(1);
        self.snd_wnd = seg.window as u32;
        self.state = TcpState::Established;
        self.ack_due = true;
        // A SYN that went once times the path; a retransmitted one is ambiguous (Karn).
        if self.retries == 1 && self.retransmits == 0 {
            self.sample_rtt(now.saturating_sub(self.last_tx));
        }
        self.retries = 0;
        self.last_tx = now;
        TcpEvent::Connected
    }

    /// Every state after the handshake: acknowledgement first, then data, then the peer's FIN.
    fn on_open_segment(&mut self, seg: &TcpView<'_>, now: u64) -> TcpEvent {
        // RFC 5681's duplicate: nothing but the same acknowledgement and window again, while data
        // is unacknowledged.
        let duplicate = seg.has(ACK)
            && !seg.has(SYN)
            && !seg.has(FIN)
            && seg.payload.is_empty()
            && self.in_flight > 0
            && seg.window != 0
            && seg.ack == self.snd_una
            && u32::from(seg.window) == self.snd_wnd;
        // A segment overtaken on the way carries an old window.
        if !(seg.has(ACK) && seq_lt(seg.ack, self.snd_una)) {
            self.snd_wnd = seg.window as u32;
        }
        if duplicate {
            self.on_duplicate_ack();
        }
        if seg.has(ACK) {
            if let Err(r) = self.apply_ack(seg.ack, now) {
                self.refusals += 1;
                return TcpEvent::Refused(r);
            }
            // A peer that answers with its window shut is alive: what it is not taking does not
            // count against it.
            if self.snd_wnd == 0 && self.send_len > 0 && !seq_lt(seg.ack, self.snd_una) {
                self.retries = 0;
            }
        }
        // How much of this segment was already taken. A resend that carries something new past
        // `rcv_nxt` (bytes, or a FIN) is in order once that front is cut off; the bytes already
        // accepted are not written again.
        let old = self.rcv_nxt.wrapping_sub(seg.seq) as usize;
        let len = seg.payload.len();
        let resend = !seg.has(SYN) && (old < len || (old == len && seg.has(FIN)));
        if old != 0 && !resend {
            if seg.seq_len() == 0 {
                return self.after_ack_event();
            }
            if seq_lt(self.rcv_nxt, seg.seq) {
                // Ahead of a gap: keep what fits the window, and acknowledge each such segment
                // so the peer can tell a loss from a delay.
                self.dup_acks_owed = (self.dup_acks_owed + 1).min(DUP_ACKS_OWED_MAX);
                if self.hold(seg) {
                    self.segments_held += 1;
                    return TcpEvent::Nothing;
                }
            } else {
                self.ack_due = true;
            }
            self.refusals += 1;
            return TcpEvent::Refused(TcpRefusal::OutOfWindow);
        }
        let payload = &seg.payload[old..];
        let mut event = TcpEvent::Nothing;
        if !payload.is_empty() || seg.has(FIN) {
            if payload.len() > RECV_CAP - self.recv_len {
                // No room: do NOT advance the acknowledgement. The peer will send it again after
                // the application reads, which is exactly what a closed window means.
                self.ack_due = true;
                self.refusals += 1;
                return TcpEvent::Refused(TcpRefusal::RecvFull);
            }
            self.place(0, payload);
            // Nothing lies beyond a FIN, so whatever was held past it is discarded.
            let advance = if seg.has(FIN) {
                self.held_len = 0;
                payload.len()
            } else {
                self.drain_held(payload.len())
            };
            // The cumulative acknowledgement says more than any duplicate still owed.
            self.dup_acks_owed = 0;
            self.ack_due = true;
            if advance > 0 {
                self.recv_len += advance;
                self.rcv_nxt = self.rcv_nxt.wrapping_add(advance as u32);
                self.bytes_in += advance as u64;
                event = TcpEvent::Data(advance);
            }
        }
        if seg.has(FIN) {
            self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
            self.ack_due = true;
            self.state = match self.state {
                TcpState::Established => TcpState::CloseWait,
                TcpState::FinWait1 => TcpState::Closing,
                TcpState::FinWait2 => TcpState::TimeWait,
                other => other,
            };
            return TcpEvent::PeerClosed;
        }
        if matches!(event, TcpEvent::Nothing) {
            return self.after_ack_event();
        }
        event
    }

    /// Keep an out-of-order segment's bytes, if they lie wholly inside the window and the table
    /// has room. Only while the peer may still send, and never its FIN: it sends that again.
    fn hold(&mut self, seg: &TcpView<'_>) -> bool {
        let start = seg.seq.wrapping_sub(self.rcv_nxt) as usize;
        let window = RECV_CAP - self.recv_len;
        let open = matches!(
            self.state,
            TcpState::Established | TcpState::FinWait1 | TcpState::FinWait2
        );
        if !open
            || seg.has(SYN)
            || seg.payload.is_empty()
            || start >= window
            || seg.payload.len() > window - start
        {
            return false;
        }
        // Merge with every range it overlaps or touches.
        let (mut lo, mut hi) = (start, start + seg.payload.len());
        let mut kept = [(0, 0); HELD_RANGES];
        let mut n = 0;
        for &(a, b) in &self.held[..self.held_len] {
            if b < start || a > start + seg.payload.len() {
                kept[n] = (a, b);
                n += 1;
            } else {
                lo = lo.min(a);
                hi = hi.max(b);
            }
        }
        if n == HELD_RANGES {
            return false;
        }
        self.place(start, seg.payload);
        kept[n] = (lo, hi);
        self.held = kept;
        self.held_len = n + 1;
        true
    }

    /// Write `bytes` at offset `at` from `rcv_nxt`, leaving every byte already held as it is.
    /// The caller has checked that they fit the window.
    fn place(&mut self, at: usize, bytes: &[u8]) {
        for (offset, &byte) in (at..).zip(bytes) {
            let held = self.held[..self.held_len]
                .iter()
                .any(|&(a, b)| (a..b).contains(&offset));
            if !held {
                self.recv[self.recv_len + offset] = byte;
            }
        }
    }

    /// `n` in-order bytes arrived: take in every held range they reach, rebase the rest, and
    /// return how far the stream advanced.
    fn drain_held(&mut self, n: usize) -> usize {
        let mut advance = n;
        while let Some(i) = self.held[..self.held_len]
            .iter()
            .position(|&(a, _)| a <= advance)
        {
            advance = advance.max(self.held[i].1);
            self.held_len -= 1;
            self.held[i] = self.held[self.held_len];
        }
        for range in &mut self.held[..self.held_len] {
            *range = (range.0 - advance, range.1 - advance);
        }
        advance
    }

    /// What a pure acknowledgement meant: possibly the end of the connection.
    fn after_ack_event(&mut self) -> TcpEvent {
        match self.state {
            TcpState::TimeWait => TcpEvent::Ended(TcpRefusal::PeerGone),
            _ => TcpEvent::Nothing,
        }
    }

    /// Advance the send window. An acknowledgement above what was sent is refused rather than
    /// believed: it would move `snd_una` past `snd_nxt` and make every later comparison nonsense.
    fn apply_ack(&mut self, ack: u32, now: u64) -> Result<(), TcpRefusal> {
        // A probe's byte is sent but not counted in flight; a peer with room again takes it.
        let probed = self.persist > 0 && ack == self.snd_una.wrapping_add(1);
        if seq_lt(self.snd_nxt, ack) && !probed {
            return Err(TcpRefusal::AckTooHigh);
        }
        if seq_leq(ack, self.snd_una) {
            // A duplicate acknowledgement. Not an error, and not progress either.
            return Ok(());
        }
        let mut advanced = ack.wrapping_sub(self.snd_una) as usize;
        if let Some((_, sent)) = self.timing.filter(|(end, _)| seq_leq(*end, ack)) {
            self.timing = None;
            self.sample_rtt(now.saturating_sub(sent));
        }
        self.snd_una = ack;
        if seq_lt(self.snd_nxt, ack) {
            self.snd_nxt = ack;
        }
        self.retries = 0;
        self.last_tx = now;
        self.open_cwnd(advanced);
        // Our FIN occupies one byte of the sequence space, and it is the LAST one, so an
        // acknowledgement that covers it is what moves the closing states forward.
        if self
            .fin_seq
            .is_some_and(|fs| seq_leq(fs.wrapping_add(1), ack))
        {
            advanced = advanced.saturating_sub(1);
            self.state = match self.state {
                TcpState::FinWait1 => TcpState::FinWait2,
                TcpState::Closing | TcpState::LastAck => TcpState::TimeWait,
                other => other,
            };
        }
        let drop = advanced.min(self.send_len);
        self.send.copy_within(drop..self.send_len, 0);
        self.send_len -= drop;
        self.in_flight = self.in_flight.saturating_sub(drop);
        Ok(())
    }

    /// Half of what was in flight, the threshold a loss sets (RFC 5681 equation 4).
    fn half_flight(&self) -> usize {
        (self.in_flight / 2).max(SSTHRESH_FLOOR)
    }

    /// Fast retransmit on the third duplicate; each one after it says a segment has left the
    /// path, so the window grows by one to let another in (RFC 5681 section 3.2).
    fn on_duplicate_ack(&mut self) {
        self.dup_acks = self.dup_acks.saturating_add(1);
        if self.dup_acks == DUP_ACK_THRESHOLD {
            self.ssthresh = self.half_flight();
            self.cwnd = self.ssthresh + usize::from(DUP_ACK_THRESHOLD) * MSS;
            self.resend_due = true;
        } else if self.dup_acks > DUP_ACK_THRESHOLD {
            self.cwnd = (self.cwnd + MSS).min(SEND_CAP);
        }
    }

    /// New data was acknowledged: leave recovery, or grow the window, by what was acknowledged
    /// in slow start and by about one segment per round trip after it.
    fn open_cwnd(&mut self, acked: usize) {
        if self.dup_acks >= DUP_ACK_THRESHOLD {
            self.cwnd = self.ssthresh;
        } else if self.cwnd < self.ssthresh {
            self.cwnd += acked.min(MSS);
        } else {
            self.cwnd += (MSS * MSS / self.cwnd).max(1);
        }
        // Nothing beyond the send buffer can be in flight.
        self.cwnd = self.cwnd.min(SEND_CAP);
        self.dup_acks = 0;
        self.resend_due = false;
    }

    /// The sequence number our FIN will occupy: one past the last staged byte.
    fn next_fin_seq(&self) -> u32 {
        self.snd_una.wrapping_add(self.send_len as u32)
    }

    /// Build the next segment this connection owes the wire, if any, into `buf`.
    ///
    /// One segment per call, in priority order: the handshake, then new data the peer's window
    /// allows, then a retransmission whose timer expired, then a FIN, then a bare acknowledgement.
    /// Returning the LENGTH rather than a slice keeps the borrow local, so a caller can hand the
    /// same buffer to its device without fighting the borrow checker.
    pub fn poll_transmit(&mut self, now: u64, buf: &mut [u8]) -> Option<usize> {
        if buf.len() < IPV4_HDR_MIN + TCP_HDR_MIN {
            return None;
        }
        let expired = now.saturating_sub(self.last_tx) >= self.rto;
        match self.state {
            TcpState::Closed | TcpState::Listen => None,
            // Over for this stack, but the peer's FIN is still acknowledged: without that the
            // peer retransmits its FIN to a machine that has stopped answering.
            TcpState::TimeWait => self.ack_due.then(|| self.poll_open(now, false, buf))?,
            TcpState::SynSent | TcpState::SynReceived => {
                // The SYN backs off (RFC 6298 section 5.5): each unanswered SYN doubles the wait
                // before the next, so five tries cover ~31 RTOs rather than 5. With a fixed RTO a
                // peer - or an emulator's NAT on a loaded host - that took longer than a second to
                // answer was declared gone (2026-09-25, `https-e2e.sh` x86-64 at load average 46).
                if !self.syn_due && !expired {
                    return None;
                }
                let accepting = self.state == TcpState::SynReceived;
                if self.retries >= MAX_RETRIES {
                    // An unanswered SYN ends the connection. An unanswered SYN+ACK frees the
                    // listener for the next peer: a SYN from an address that never answers
                    // (a spoofed one) holds the port for this budget and no longer.
                    if accepting {
                        self.back_to_listen();
                    } else {
                        self.state = TcpState::Closed;
                    }
                    self.refusals += 1;
                    return None;
                }
                if !self.syn_due {
                    self.retransmits += 1;
                    self.back_off();
                }
                self.syn_due = false;
                self.retries += 1;
                self.last_tx = now;
                let (flags, ack) = if accepting {
                    (SYN | ACK, self.rcv_nxt)
                } else {
                    (SYN, 0)
                };
                self.emit(
                    buf,
                    Segment {
                        seq: self.snd_nxt,
                        ack,
                        flags,
                        window: RECV_CAP as u16,
                        payload: &[],
                    },
                )
            }
            _ => self.poll_open(now, expired, buf),
        }
    }

    fn poll_open(&mut self, now: u64, expired: bool, buf: &mut [u8]) -> Option<usize> {
        // A peer that has stopped acknowledging is gone once the budget is spent. Saying so is the
        // difference between a closed connection and a connection that waits forever.
        if self.in_flight > 0 && expired && self.retries >= MAX_RETRIES {
            self.state = TcpState::Closed;
            self.refusals += 1;
            return None;
        }
        let window = (self.snd_wnd as usize).min(SEND_CAP).min(self.cwnd);
        let unsent = self.send_len - self.in_flight;

        // A duplicate acknowledgement carries no data, or the peer does not count it.
        if self.dup_acks_owed > 0 {
            self.dup_acks_owed -= 1;
            self.ack_due = false;
            return self.emit_ack(buf);
        }

        // A closed window with nothing in flight: no acknowledgement is coming to reopen it, so
        // ask (RFC 1122 section 4.2.2.17).
        if self.snd_wnd == 0 && self.in_flight == 0 && unsent > 0 {
            if self.persist == 0 {
                self.persist = self.rto;
                self.retries = 0;
                self.last_tx = now;
            } else if now.saturating_sub(self.last_tx) >= self.persist {
                if self.retries >= MAX_RETRIES {
                    self.state = TcpState::Closed;
                    self.refusals += 1;
                    return None;
                }
                self.persist = (self.persist * 2).min(self.rto_floor.saturating_mul(RTO_CEILING));
                self.retries += 1;
                self.window_probes += 1;
                self.last_tx = now;
                self.ack_due = false;
                let probe = [self.send[0]];
                return self.emit(
                    buf,
                    Segment {
                        seq: self.snd_una,
                        ack: self.rcv_nxt,
                        flags: ACK | PSH,
                        window: (RECV_CAP - self.recv_len) as u16,
                        payload: &probe,
                    },
                );
            }
        } else if self.snd_wnd > 0 {
            self.persist = 0;
        }

        // 1. New data, bounded by the peer's window, the congestion window and one MSS.
        if !self.resend_due && unsent > 0 && self.in_flight < window {
            let room = (window - self.in_flight).min(MSS).min(unsent);
            if room > 0 {
                let start = self.in_flight;
                let seq = self.snd_una.wrapping_add(start as u32);
                let mut payload = [0u8; MSS];
                payload[..room].copy_from_slice(&self.send[start..start + room]);
                self.in_flight += room;
                self.snd_nxt = self.snd_una.wrapping_add(self.in_flight as u32);
                if self.timing.is_none() {
                    self.timing = Some((self.snd_nxt, now));
                }
                self.bytes_out += room as u64;
                self.ack_due = false;
                self.last_tx = now;
                self.retries = 1;
                return self.emit(
                    buf,
                    Segment {
                        seq,
                        ack: self.rcv_nxt,
                        flags: ACK | PSH,
                        window: (RECV_CAP - self.recv_len) as u16,
                        payload: &payload[..room],
                    },
                );
            }
        }

        // 2. A retransmission of the oldest unacknowledged bytes: the timer expired, or the
        //    peer's duplicate acknowledgements say they are lost.
        if self.in_flight > 0 && (expired || self.resend_due) {
            let room = self.in_flight.min(MSS);
            let mut payload = [0u8; MSS];
            payload[..room].copy_from_slice(&self.send[..room]);
            if expired {
                // The threshold is set by the first timeout of this data only; the window
                // closes to one segment on each (RFC 5681 section 3.1).
                if self.retries <= 1 {
                    self.ssthresh = self.half_flight();
                }
                self.cwnd = MSS;
                self.dup_acks = 0;
                self.back_off();
                self.retries += 1;
            } else {
                // Not a timeout: nothing backs off, and the echo is ambiguous (Karn).
                self.timing = None;
                self.fast_retransmits += 1;
            }
            self.resend_due = false;
            self.retransmits += 1;
            self.last_tx = now;
            self.ack_due = false;
            return self.emit(
                buf,
                Segment {
                    seq: self.snd_una,
                    ack: self.rcv_nxt,
                    flags: ACK | PSH,
                    window: (RECV_CAP - self.recv_len) as u16,
                    payload: &payload[..room],
                },
            );
        }

        // 3. Our FIN, once everything staged is acknowledged.
        if self.close_pending && self.send_len == 0 {
            // An acknowledged FIN is never sent again: in FIN-WAIT-2 the peer may still be sending,
            // and repeating it would spend the retry budget and end a half-closed connection.
            let retransmit = expired && self.fin_seq.is_some_and(|fs| seq_leq(self.snd_una, fs));
            if self.fin_seq.is_none() || retransmit {
                if retransmit {
                    if self.retries >= MAX_RETRIES {
                        self.state = TcpState::Closed;
                        self.refusals += 1;
                        return None;
                    }
                    self.retransmits += 1;
                    self.back_off();
                }
                let seq = self.fin_seq.unwrap_or_else(|| self.next_fin_seq());
                if self.fin_seq.is_none() {
                    self.fin_seq = Some(seq);
                    self.snd_nxt = seq.wrapping_add(1);
                    self.state = match self.state {
                        TcpState::Established => TcpState::FinWait1,
                        TcpState::CloseWait => TcpState::LastAck,
                        other => other,
                    };
                }
                self.retries += 1;
                self.last_tx = now;
                self.ack_due = false;
                return self.emit(
                    buf,
                    Segment {
                        seq,
                        ack: self.rcv_nxt,
                        flags: ACK | FIN,
                        window: (RECV_CAP - self.recv_len) as u16,
                        payload: &[],
                    },
                );
            }
        }

        // 4. A bare acknowledgement for something that arrived.
        if self.ack_due {
            self.ack_due = false;
            return self.emit_ack(buf);
        }
        None
    }

    /// An acknowledgement with nothing else in it.
    fn emit_ack(&mut self, buf: &mut [u8]) -> Option<usize> {
        self.emit(
            buf,
            Segment {
                seq: self.snd_nxt,
                ack: self.rcv_nxt,
                flags: ACK,
                window: (RECV_CAP - self.recv_len) as u16,
                payload: &[],
            },
        )
    }

    /// Put one segment on the caller's buffer and count it.
    fn emit(&mut self, buf: &mut [u8], seg: Segment<'_>) -> Option<usize> {
        self.ident = self.ident.wrapping_add(1);
        let n = build_segment(
            buf,
            self.ident,
            self.local,
            self.remote,
            self.lport,
            self.rport,
            &seg,
        )?
        .len();
        self.advertised = seg.window as usize;
        self.segments_out += 1;
        Some(n)
    }
}
