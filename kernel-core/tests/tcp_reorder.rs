//! Out-of-order data (REQ-NET-014, ADR-316): a seeded wire that loses, duplicates, reorders and
//! delays, between two real connections, and hand-built segments for what honest peers never send.

use kernel_core::tcp::{build_segment, parse_tcp, Segment, ACK, FIN, PSH, RST, SYN};
use kernel_core::tcpconn::{
    Connection, TcpEvent, TcpRefusal, TcpState, HELD_RANGES, MAX_RETRIES, MSS, RECV_CAP,
    RTO_CEILING, TX_BUF_MIN,
};
use kernel_core::udpv4::parse_ipv4;
use std::collections::HashMap;

const A: [u8; 4] = [10, 0, 2, 15];
const B: [u8; 4] = [10, 0, 2, 2];
const APORT: u16 = 49152;
const BPORT: u16 = 80;
/// Longer than the longest round trip of the simulated wire.
const RTO: u64 = 40;
const DELAY_MAX: u64 = 12;
/// Losses of segments starting at one sequence number; with more, the retry budget can rightly
/// give the peer up.
const DROPS_PER_SEQ: u32 = 2;
const STREAM: usize = 30_000;
const TICKS: u64 = 400_000;
const SEEDS: u64 = 60;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        // xorshift64
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Segments in flight one way.
#[derive(Default)]
struct Pipe {
    flying: Vec<(u64, Vec<u8>)>,
    dropped: HashMap<u32, u32>,
}

impl Pipe {
    fn put(&mut self, rng: &mut Rng, now: u64, wire: &[u8]) {
        let seq = parse_tcp(&parse_ipv4(wire).unwrap()).unwrap().seq;
        let lost = self.dropped.entry(seq).or_default();
        if rng.below(10) == 0 && *lost < DROPS_PER_SEQ {
            *lost += 1;
            return;
        }
        let copies = 1 + u64::from(rng.below(10) == 0);
        for _ in 0..copies {
            let at = now + 1 + rng.below(DELAY_MAX);
            self.flying.push((at, wire.to_vec()));
        }
    }

    fn take(&mut self, now: u64) -> Option<Vec<u8>> {
        let i = self.flying.iter().position(|(at, _)| *at <= now)?;
        Some(self.flying.remove(i).1)
    }
}

struct End {
    conn: Connection,
    send: Vec<u8>,
    offered: usize,
    got: Vec<u8>,
    /// Ticks between reads; 1 reads every time.
    reads_every: u64,
}

impl End {
    fn step(&mut self, rng: &mut Rng, now: u64, rx: &mut Pipe, tx: &mut Pipe) {
        let mut wire = [0u8; TX_BUF_MIN];
        let mut out = [0u8; RECV_CAP];
        let mut arrived = true;
        while arrived {
            match rx.take(now) {
                Some(bytes) => {
                    let ip = parse_ipv4(&bytes).unwrap();
                    let view = parse_tcp(&ip).unwrap();
                    if self.conn.state() == TcpState::Listen {
                        self.conn.accept(&view, 0xFFFF_F000, now);
                    } else {
                        self.conn.on_segment(&view, now);
                    }
                }
                None => arrived = false,
            }
            assert!(self.conn.readable() <= RECV_CAP);
            if now.is_multiple_of(self.reads_every) {
                let n = self.conn.recv(&mut out);
                self.got.extend_from_slice(&out[..n]);
            }
            if self.offered < self.send.len() {
                let chunk = (1 + rng.below(900) as usize).min(self.send.len() - self.offered);
                let piece = &self.send[self.offered..self.offered + chunk];
                self.offered += self.conn.send(piece).unwrap_or(0);
            } else {
                let _ = self.conn.close();
            }
            while let Some(n) = self.conn.poll_transmit(now, &mut wire) {
                tx.put(rng, now, &wire[..n]);
            }
        }
    }
}

/// Run one seed to both FINs; returns segments held and retransmissions.
fn run(seed: u64, reads_every: u64) -> (u64, u64, u64, u64, u64) {
    let mut rng = Rng(seed * 0x9E37_79B9 + 1);
    let stream = |rng: &mut Rng| (0..STREAM).map(|_| rng.below(256) as u8).collect();
    let mut a = End {
        conn: Connection::new(A, APORT, B, BPORT, RTO),
        send: stream(&mut rng),
        offered: 0,
        got: Vec::new(),
        reads_every: 1,
    };
    let mut b = End {
        conn: Connection::listener(B, BPORT, RTO),
        send: stream(&mut rng),
        offered: 0,
        got: Vec::new(),
        reads_every,
    };
    b.conn.listen().unwrap();
    // Both sequence spaces wrap during the run.
    a.conn.open(0xFFFF_FF00, 0).unwrap();
    let (mut ab, mut ba) = (Pipe::default(), Pipe::default());
    for now in 0..TICKS {
        a.step(&mut rng, now, &mut ba, &mut ab);
        b.step(&mut rng, now, &mut ab, &mut ba);
        if a.got.len() == b.send.len() && b.got.len() == a.send.len() {
            assert_eq!(a.got, b.send, "seed {seed}: stream to A");
            assert_eq!(b.got, a.send, "seed {seed}: stream to B");
            return (
                a.conn.segments_held + b.conn.segments_held,
                a.conn.retransmits + b.conn.retransmits,
                now,
                a.conn.fast_retransmits + b.conn.fast_retransmits,
                a.conn.window_probes + b.conn.window_probes,
            );
        }
    }
    panic!(
        "seed {seed}: stuck at {} and {} of {STREAM}, states {:?} {:?}",
        a.got.len(),
        b.got.len(),
        a.conn.state(),
        b.conn.state()
    );
}

#[test]
fn two_connections_over_a_hostile_wire_deliver_exact_streams() {
    let (mut held, mut retransmits, mut ticks, mut fast) = (0, 0, 0, 0);
    for seed in 1..=SEEDS {
        let (h, r, t, f, _) = run(seed, 1);
        fast += f;
        ticks += t;
        held += h;
        retransmits += r;
    }
    eprintln!("[tcp] {SEEDS} seeds: {held} segments held, {retransmits} retransmissions, {ticks} ticks, {fast} fast retransmits");
    assert!(held > 0, "the wire never exercised reassembly");
    assert!(fast > 0, "no loss was recovered before its timer");
}

/// An established connection, and the peer's next sequence number.
fn open(peer_iss: u32) -> (Connection, u32) {
    let mut c = Connection::new(A, APORT, B, BPORT, RTO);
    let mut wire = [0u8; TX_BUF_MIN];
    c.open(0x1000, 0).unwrap();
    c.poll_transmit(0, &mut wire).unwrap();
    assert_eq!(put(&mut c, peer_iss, SYN | ACK, b""), TcpEvent::Connected);
    c.poll_transmit(1, &mut wire).unwrap();
    (c, peer_iss.wrapping_add(1))
}

fn put(c: &mut Connection, seq: u32, flags: u8, payload: &[u8]) -> TcpEvent {
    let mut wire = [0u8; TX_BUF_MIN];
    let seg = Segment {
        seq,
        ack: 0x1001,
        flags,
        window: 4096,
        payload,
    };
    let n = build_segment(&mut wire, 1, B, A, BPORT, APORT, &seg)
        .unwrap()
        .len();
    let ip = parse_ipv4(&wire[..n]).unwrap();
    c.on_segment(&parse_tcp(&ip).unwrap(), 2)
}

fn data(c: &mut Connection, seq: u32, payload: &[u8]) -> TcpEvent {
    put(c, seq, ACK | PSH, payload)
}

/// The acknowledgement numbers of everything the connection now wants to say.
fn acks(c: &mut Connection) -> Vec<u32> {
    let mut wire = [0u8; TX_BUF_MIN];
    let mut out = Vec::new();
    while let Some(n) = c.poll_transmit(3, &mut wire) {
        let ip = parse_ipv4(&wire[..n]).unwrap();
        out.push(parse_tcp(&ip).unwrap().ack);
    }
    out
}

const REFUSED: TcpEvent = TcpEvent::Refused(TcpRefusal::OutOfWindow);

#[test]
fn a_byte_once_held_or_accepted_is_never_rewritten() {
    // Across the sequence wrap.
    let (mut c, n) = open(0xFFFF_FFFC);
    data(&mut c, n.wrapping_add(4), b"EF");
    data(&mut c, n.wrapping_add(8), b"IJ");
    // Covers both held pieces and the space between, with other bytes over the held ones.
    data(&mut c, n.wrapping_add(2), b"cdxxghyyk");
    assert_eq!(data(&mut c, n, b"abzz"), TcpEvent::Data(11));
    assert_eq!(c.received(), b"abcdEFghIJk");
    // A resend that overlaps what was accepted adds only its new tail.
    assert_eq!(data(&mut c, n.wrapping_add(9), b"??l"), TcpEvent::Data(1));
    assert_eq!(c.received(), b"abcdEFghIJkl");
}

#[test]
fn every_out_of_order_segment_earns_its_own_duplicate_ack() {
    let (mut c, n) = open(0x5000);
    for i in 1..=3u32 {
        data(&mut c, n + i * 10, b"x");
    }
    assert_eq!(acks(&mut c), [n, n, n]);
    // Data going out does not stand in for them.
    data(&mut c, n + 50, b"x");
    c.send(b"reply").unwrap();
    assert_eq!(acks(&mut c).len(), 2);
}

#[test]
fn one_range_too_many_is_dropped_and_re_acknowledged() {
    let (mut c, n) = open(0x5000);
    for i in 1..=HELD_RANGES as u32 {
        assert_eq!(data(&mut c, n + 2 * i, b"h"), TcpEvent::Nothing);
    }
    acks(&mut c);
    assert_eq!(data(&mut c, n + 100, b"h"), REFUSED);
    assert_eq!(acks(&mut c), [n]);
    // Joining two ranges needs no new slot.
    assert_eq!(data(&mut c, n + 3, b"j"), TcpEvent::Nothing);
    assert_eq!(c.segments_held, HELD_RANGES as u64 + 1);
}

#[test]
fn nothing_outside_the_window_is_held() {
    let (mut c, n) = open(0x5000);
    let cap = RECV_CAP as u32;
    assert_eq!(data(&mut c, n + cap, b"x"), REFUSED);
    assert_eq!(data(&mut c, n + cap - 1, b"xy"), REFUSED);
    assert_eq!(data(&mut c, n + 0x4000_0000, b"x"), REFUSED);
    assert_eq!(data(&mut c, n + cap - 1, b"x"), TcpEvent::Nothing);
    // A zero window holds nothing.
    let (mut c, mut n) = open(0x5000);
    for _ in 0..RECV_CAP / 512 {
        data(&mut c, n, &[7; 512]);
        n += 512;
    }
    assert_eq!(data(&mut c, n + 1, b"x"), REFUSED);
    assert_eq!(c.segments_held, 0);
}

#[test]
fn a_fin_ahead_of_a_gap_changes_nothing_until_it_is_sent_again() {
    let (mut c, n) = open(0x5000);
    assert_eq!(put(&mut c, n + 2, ACK | FIN, b"cd"), TcpEvent::Nothing);
    assert_eq!(put(&mut c, n + 4, ACK | FIN, b""), REFUSED);
    assert_eq!(data(&mut c, n, b"ab"), TcpEvent::Data(4));
    assert_eq!(c.state(), TcpState::Established);
    assert_eq!(put(&mut c, n + 4, ACK | FIN, b""), TcpEvent::PeerClosed);
    // After the FIN nothing more is held.
    assert_eq!(data(&mut c, n + 8, b"x"), REFUSED);
}

#[test]
fn a_fin_in_order_discards_what_was_held_past_it() {
    let (mut c, n) = open(0x5000);
    data(&mut c, n + 3, b"past the end");
    assert_eq!(put(&mut c, n, ACK | FIN, b"end"), TcpEvent::PeerClosed);
    assert_eq!(c.received(), b"end");
    assert_eq!(acks(&mut c), [n + 4]);
}

#[test]
fn held_bytes_survive_a_read_and_a_reset_rule_does_not_move() {
    let (mut c, n) = open(0x5000);
    data(&mut c, n, b"ab");
    data(&mut c, n + 4, b"ef");
    let mut out = [0u8; 2];
    assert_eq!(c.recv(&mut out), 2);
    // Inside the window but not at the next byte: challenged, held data or not (RFC 5961).
    assert_eq!(
        put(&mut c, n + 4, RST, b""),
        TcpEvent::Refused(TcpRefusal::ResetNotExact)
    );
    assert_eq!(data(&mut c, n + 2, b"cd"), TcpEvent::Data(4));
    assert_eq!(c.received(), b"cdef");
    assert_eq!(
        put(&mut c, n + 6, RST, b""),
        TcpEvent::Ended(TcpRefusal::Reset)
    );
}

#[test]
fn an_acknowledged_fin_is_not_repeated_and_a_half_close_stays_open() {
    let (mut c, n) = open(0x5000);
    c.close().unwrap();
    acks(&mut c);
    let mut wire = [0u8; TX_BUF_MIN];
    let seg = Segment {
        seq: n,
        ack: 0x1002,
        flags: ACK,
        window: 4096,
        payload: b"",
    };
    let len = build_segment(&mut wire, 1, B, A, BPORT, APORT, &seg)
        .unwrap()
        .len();
    let ip = parse_ipv4(&wire[..len]).unwrap();
    c.on_segment(&parse_tcp(&ip).unwrap(), 2);
    assert_eq!(c.state(), TcpState::FinWait2);
    for now in (0..100).map(|i| i * RTO * 64) {
        assert_eq!(c.poll_transmit(now, &mut wire), None);
    }
    assert_eq!(c.state(), TcpState::FinWait2);
}

/// A sender with `segments` full segments offered; returns it and what it put on the wire.
fn sending(segments: usize) -> (Connection, u32, Vec<u32>) {
    let (mut c, n) = open(0x5000);
    c.send(&vec![1; segments * MSS]).unwrap();
    let first = sent(&mut c, 3);
    (c, n, first)
}

/// The sequence numbers, from our first byte, of the data segments it sends at `now`.
fn sent(c: &mut Connection, now: u64) -> Vec<u32> {
    let mut wire = [0u8; TX_BUF_MIN];
    let mut out = Vec::new();
    while let Some(n) = c.poll_transmit(now, &mut wire) {
        let ip = parse_ipv4(&wire[..n]).unwrap();
        let v = parse_tcp(&ip).unwrap();
        if !v.payload.is_empty() {
            out.push(v.seq - 0x1001);
        }
    }
    out
}

fn ack(c: &mut Connection, n: u32, acked: u32, window: u16) {
    let mut wire = [0u8; TX_BUF_MIN];
    let seg = Segment {
        seq: n,
        ack: 0x1001 + acked,
        flags: ACK,
        window,
        payload: b"",
    };
    let len = build_segment(&mut wire, 1, B, A, BPORT, APORT, &seg)
        .unwrap()
        .len();
    let ip = parse_ipv4(&wire[..len]).unwrap();
    c.on_segment(&parse_tcp(&ip).unwrap(), 4);
}

const M: u32 = MSS as u32;

#[test]
fn the_third_duplicate_ack_resends_the_lost_segment_without_the_timer() {
    let (mut c, n, first) = sending(4);
    assert_eq!(first, [0, M, 2 * M, 3 * M]);
    ack(&mut c, n, 0, 4096);
    ack(&mut c, n, 0, 4096);
    assert!(sent(&mut c, 5).is_empty(), "two may be reordering");
    // A changed window is not a duplicate.
    ack(&mut c, n, 0, 4000);
    assert!(sent(&mut c, 5).is_empty());
    ack(&mut c, n, 0, 4000);
    assert_eq!(sent(&mut c, 5), [0]);
    assert_eq!((c.fast_retransmits, c.rto()), (1, RTO));
    ack(&mut c, n, 0, 4000);
    assert!(sent(&mut c, 5).is_empty(), "once");
}

#[test]
fn a_timeout_closes_the_window_to_one_segment_and_acks_reopen_it() {
    let (mut c, n, _) = sending(4);
    assert_eq!(sent(&mut c, 3 + RTO), [0]);
    // Everything arrived but the first; the window is one segment, then grows by one per ack.
    ack(&mut c, n, 4 * M, 4096);
    c.send(&[2; 4 * MSS]).unwrap();
    assert_eq!(sent(&mut c, 5 + RTO), [4 * M, 5 * M]);
    ack(&mut c, n, 6 * M, 4096);
    assert_eq!(sent(&mut c, 6 + RTO).len(), 2);
}

#[test]
fn an_overtaken_acknowledgement_does_not_close_the_window() {
    let (mut c, n, _) = sending(1);
    ack(&mut c, n, M, 4096);
    // The acknowledgement before it arrives late, saying zero.
    ack(&mut c, n, 0, 0);
    c.send(b"more").unwrap();
    assert_eq!(sent(&mut c, 5), [M]);
}

#[test]
fn a_slow_reader_shuts_the_window_and_both_streams_still_arrive() {
    let probes: u64 = (1..=SEEDS).map(|seed| run(seed, 500).4).sum();
    eprintln!("[tcp] slow reader: {probes} window probes");
    assert!(probes > 0, "the window never shut");
}

/// A sender whose peer has shut its window with everything sent so far acknowledged, and more
/// staged; `iss` is our first sequence number.
fn shut(iss: u32) -> (Connection, [u8; TX_BUF_MIN]) {
    let mut c = Connection::new(A, APORT, B, BPORT, RTO);
    let mut wire = [0u8; TX_BUF_MIN];
    c.open(iss, 0).unwrap();
    c.poll_transmit(0, &mut wire).unwrap();
    from_peer(&mut c, iss.wrapping_add(1), SYN | ACK, 0, 1);
    c.send(b"data").unwrap();
    c.poll_transmit(1, &mut wire).unwrap();
    assert_eq!(c.poll_transmit(1, &mut wire), None);
    (c, wire)
}

fn from_peer(c: &mut Connection, ack: u32, flags: u8, window: u16, now: u64) -> TcpEvent {
    let mut wire = [0u8; TX_BUF_MIN];
    let seg = Segment {
        seq: if flags & SYN != 0 { 0x5000 } else { 0x5001 },
        ack,
        flags,
        window,
        payload: b"",
    };
    let n = build_segment(&mut wire, 1, B, A, BPORT, APORT, &seg)
        .unwrap()
        .len();
    let ip = parse_ipv4(&wire[..n]).unwrap();
    c.on_segment(&parse_tcp(&ip).unwrap(), now)
}

/// The next probe: when it went, and its sequence number and bytes.
fn probe(c: &mut Connection, from: u64) -> (u64, u32, Vec<u8>) {
    let mut wire = [0u8; TX_BUF_MIN];
    for now in from..=from + RTO * RTO_CEILING {
        if let Some(n) = c.poll_transmit(now, &mut wire) {
            let ip = parse_ipv4(&wire[..n]).unwrap();
            let v = parse_tcp(&ip).unwrap();
            return (now, v.seq, v.payload.to_vec());
        }
    }
    panic!("no probe, state {:?}", c.state());
}

#[test]
fn a_lost_window_update_is_recovered_by_a_one_byte_probe_across_the_wrap() {
    let iss = u32::MAX - 1;
    let (mut c, mut wire) = shut(iss);
    let una = iss.wrapping_add(1);
    assert_eq!(probe(&mut c, 2), (1 + RTO, una, b"d".to_vec()));
    // The peer has room again and takes the byte: acknowledged past anything counted as sent.
    assert_eq!(
        from_peer(&mut c, una.wrapping_add(1), ACK, 4096, 2 + RTO),
        TcpEvent::Nothing
    );
    assert_eq!(c.unacked(), 3);
    let n = c.poll_transmit(3 + RTO, &mut wire).unwrap();
    let ip = parse_ipv4(&wire[..n]).unwrap();
    let v = parse_tcp(&ip).unwrap();
    assert_eq!((v.seq, v.payload), (una.wrapping_add(1), &b"ata"[..]));
}

#[test]
fn a_peer_that_refuses_every_probe_stays_and_one_that_is_silent_ends() {
    let (mut c, mut wire) = shut(0x1000);
    let (mut at, mut last) = (1, 0);
    for i in 0..3 * u32::from(MAX_RETRIES) {
        let (now, seq, byte) = probe(&mut c, at + 1);
        assert_eq!((seq, byte), (0x1001, b"d".to_vec()));
        assert!(now - at >= last, "probe {i} came early");
        assert!(now - at <= RTO * RTO_CEILING, "the back-off has no bound");
        (at, last) = (now, (now - at).min(RTO * RTO_CEILING));
        from_peer(&mut c, 0x1001, ACK, 0, now);
    }
    assert_eq!(c.state(), TcpState::Established);
    assert_eq!(c.fast_retransmits, 0);
    // Now it says nothing.
    let mut probes = 0;
    for now in (at + 1..).step_by(RTO as usize).take(10_000) {
        probes += u32::from(c.poll_transmit(now, &mut wire).is_some());
    }
    assert_eq!(c.state(), TcpState::Closed);
    assert!(probes <= u32::from(MAX_RETRIES), "{probes} probes");
}

#[test]
fn reading_announces_the_room_once_it_is_worth_a_segment() {
    let (mut c, mut n) = open(0x5000);
    for _ in 0..RECV_CAP / 512 {
        data(&mut c, n, &[7; 512]);
        n += 512;
    }
    acks(&mut c);
    let mut out = [0u8; MSS - 1];
    c.recv(&mut out);
    assert!(acks(&mut c).is_empty(), "too little to tell");
    c.recv(&mut out[..1]);
    assert_eq!(acks(&mut c), [n]);
}
