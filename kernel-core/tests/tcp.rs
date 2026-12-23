//! Host proof of the TCP stack (REQ-NET-004, ADR-138).
//!
//! The live per-target suites (`tcp::tcp_suite`, `tcpsuite::tcpconn_suite`) prove the contract on
//! each CPU. These tests attack it instead: every byte of a valid segment is flipped to show the
//! parser refuses rather than reads, and a connection is driven against a peer that drops
//! segments, stalls, and disappears, because those are the peers a real network has.

use kernel_core::tcp::{
    build_segment, parse_tcp, seq_in_window, seq_lt, tcp_suite, Segment, TcpError, ACK, FIN, PSH,
    RST, SYN,
};
use kernel_core::tcpconn::{
    Connection, TcpEvent, TcpRefusal, TcpState, MAX_RETRIES, MSS, RECV_CAP, TX_BUF_MIN,
};
use kernel_core::tcpsuite::tcpconn_suite;
use kernel_core::udpv4::{parse_ipv4, IPV4_HDR_MIN};

const CLIENT: [u8; 4] = [10, 0, 2, 15];
const SERVER: [u8; 4] = [10, 0, 2, 2];
const CPORT: u16 = 49152;
const SPORT: u16 = 80;
const RTO: u64 = 10;

#[test]
fn the_live_wire_suite_passes_on_the_host_too() {
    let mut names = Vec::new();
    let n = tcp_suite(|_, passed, name| {
        assert!(passed, "live wire invariant failed on the host: {name}");
        names.push(name);
    })
    .expect("the wire suite holds on the host");
    assert_eq!(n as usize, names.len());
}

#[test]
fn the_live_connection_suite_passes_on_the_host_too() {
    let mut names = Vec::new();
    let n = tcpconn_suite(&mut || 0, |_, passed, name| {
        assert!(
            passed,
            "live connection invariant failed on the host: {name}"
        );
        names.push(name);
    })
    .expect("the connection suite holds on the host");
    assert_eq!(n as usize, names.len());
}

/// Every single-bit flip inside the TCP segment must be refused. Not a sample: the whole segment,
/// every byte, every bit — the checksum is the only evidence these bytes are the peer's bytes.
#[test]
fn every_flipped_bit_in_a_segment_is_refused_rather_than_read() {
    let mut buf = [0u8; 128];
    let seg = Segment {
        seq: 0x0102_0304,
        ack: 0x0506_0708,
        flags: ACK | PSH,
        window: 8192,
        payload: b"the quick brown fox",
    };
    let n = build_segment(&mut buf, 1, CLIENT, SERVER, CPORT, SPORT, &seg)
        .expect("a valid segment builds")
        .len();

    for i in IPV4_HDR_MIN..n {
        for bit in 0..8 {
            let saved = buf[i];
            buf[i] ^= 1 << bit;
            let ip = parse_ipv4(&buf[..n]).expect("the IPv4 header is untouched");
            let verdict = parse_tcp(&ip);
            assert!(
                verdict.is_err(),
                "byte {i} bit {bit} was accepted: {verdict:?}"
            );
            buf[i] = saved;
        }
    }
    // And the unmodified segment still parses, so the sweep proved refusal rather than a parser
    // that refuses everything.
    let ip = parse_ipv4(&buf[..n]).unwrap();
    assert_eq!(parse_tcp(&ip).map(|v| v.payload), Ok(seg.payload));
}

#[test]
fn a_header_claiming_more_bytes_than_arrived_is_refused_by_name() {
    let mut buf = [0u8; 64];
    let seg = Segment {
        seq: 1,
        ack: 1,
        flags: ACK,
        window: 1,
        payload: b"",
    };
    let n = build_segment(&mut buf, 1, CLIENT, SERVER, CPORT, SPORT, &seg)
        .unwrap()
        .len();
    // Data offset 15 (60 bytes) with only 20 bytes of segment present.
    buf[IPV4_HDR_MIN + 12] = 0xF0;
    let ip = parse_ipv4(&buf[..n]).unwrap();
    assert_eq!(parse_tcp(&ip), Err(TcpError::BadDataOffset));
}

/// A scripted peer: it acknowledges what it has received, sends back what it was told to, and
/// drops every `drop_every`-th segment the client sends. This is the closest thing to a network
/// that a host test can be honest about.
struct Peer {
    seq: u32,
    ack: u32,
    received: Vec<u8>,
    drop_every: u32,
    seen: u32,
    window: u16,
}

impl Peer {
    fn new(iss: u32, drop_every: u32) -> Self {
        Peer {
            seq: iss,
            ack: 0,
            received: Vec::new(),
            drop_every,
            seen: 0,
            window: 4096,
        }
    }

    /// Take one segment the client transmitted. Returns whether it was delivered (not dropped).
    fn take(&mut self, wire: &[u8]) -> bool {
        self.seen += 1;
        if self.drop_every != 0 && self.seen.is_multiple_of(self.drop_every) {
            return false;
        }
        let ip = parse_ipv4(wire).expect("the client emits valid IPv4");
        let v = parse_tcp(&ip).expect("the client emits valid TCP");
        if v.has(SYN) {
            self.ack = v.seq.wrapping_add(1);
            return true;
        }
        if v.seq == self.ack {
            self.received.extend_from_slice(v.payload);
            self.ack = self.ack.wrapping_add(v.seq_len());
        }
        true
    }

    /// The acknowledgement this peer would send right now.
    fn ack_segment<'a>(&mut self, buf: &'a mut [u8], flags: u8, payload: &[u8]) -> &'a [u8] {
        let seg = Segment {
            seq: self.seq,
            ack: self.ack,
            flags,
            window: self.window,
            payload,
        };
        self.seq = self.seq.wrapping_add(payload.len() as u32);
        if flags & (SYN | FIN) != 0 {
            self.seq = self.seq.wrapping_add(1);
        }
        let n = build_segment(buf, 1, SERVER, CLIENT, SPORT, CPORT, &seg)
            .expect("the peer's buffer holds a segment")
            .len();
        &buf[..n]
    }
}

fn feed(conn: &mut Connection, wire: &[u8], now: u64) -> TcpEvent {
    let ip = parse_ipv4(wire).unwrap();
    let v = parse_tcp(&ip).unwrap();
    conn.on_segment(&v, now)
}

#[test]
fn every_byte_arrives_in_order_across_a_lossy_link() {
    let mut tx = [0u8; TX_BUF_MIN];
    let mut rx = [0u8; TX_BUF_MIN];
    let mut c = Connection::new(CLIENT, CPORT, SERVER, SPORT, RTO);
    let mut peer = Peer::new(0x7000, 3); // every third client segment is lost
    let mut now = 0u64;

    c.open(0x1000, now).unwrap();
    let n = c.poll_transmit(now, &mut tx).unwrap();
    assert!(peer.take(&tx[..n]), "the first SYN is delivered");
    now += 1;
    let reply = peer.ack_segment(&mut rx, SYN | ACK, b"");
    assert_eq!(feed(&mut c, reply, now), TcpEvent::Connected);

    // A payload larger than one segment and larger than the peer's initial window.
    let payload: Vec<u8> = (0..2000u32).map(|i| (i % 251) as u8).collect();
    let mut offered = 0usize;
    for _ in 0..4000 {
        if offered < payload.len() {
            offered += c.send(&payload[offered..]).unwrap_or(0);
        }
        if let Some(n) = c.poll_transmit(now, &mut tx) {
            if peer.take(&tx[..n]) {
                let reply = peer.ack_segment(&mut rx, ACK, b"");
                feed(&mut c, reply, now);
            }
        }
        now += 1;
        if peer.received.len() == payload.len() && c.unacked() == 0 {
            break;
        }
    }

    assert_eq!(offered, payload.len(), "every byte was staged");
    assert_eq!(peer.received, payload, "every byte arrived, in order");
    assert!(c.retransmits > 0, "a lossy link must have cost retransmits");
    assert_eq!(c.state(), TcpState::Established);
}

#[test]
fn a_peer_that_stops_acknowledging_ends_the_connection_rather_than_spinning() {
    let mut tx = [0u8; TX_BUF_MIN];
    let mut rx = [0u8; TX_BUF_MIN];
    let mut c = Connection::new(CLIENT, CPORT, SERVER, SPORT, RTO);
    let mut peer = Peer::new(0x8000, 0);
    let mut now = 0u64;

    c.open(0x2000, now).unwrap();
    let n = c.poll_transmit(now, &mut tx).unwrap();
    peer.take(&tx[..n]);
    now += 1;
    let reply = peer.ack_segment(&mut rx, SYN | ACK, b"");
    feed(&mut c, reply, now);

    c.send(b"anybody there?").unwrap();
    let mut sends = 0;
    for _ in 0..1000 {
        if c.poll_transmit(now, &mut tx).is_some() {
            sends += 1;
        }
        now += 1;
        if c.state() == TcpState::Closed {
            break;
        }
    }
    assert_eq!(c.state(), TcpState::Closed, "the peer is declared gone");
    assert!(
        sends <= MAX_RETRIES as usize + 2,
        "the budget bounds the transmissions: {sends}"
    );
    assert!(c.poll_transmit(now + 1000, &mut tx).is_none());
}

#[test]
fn received_bytes_are_bounded_by_the_buffer_and_never_silently_dropped() {
    let mut tx = [0u8; TX_BUF_MIN];
    let mut rx = [0u8; TX_BUF_MIN];
    let mut c = Connection::new(CLIENT, CPORT, SERVER, SPORT, RTO);
    let mut peer = Peer::new(0x9000, 0);
    let mut now = 0u64;
    c.open(0x3000, now).unwrap();
    let n = c.poll_transmit(now, &mut tx).unwrap();
    peer.take(&tx[..n]);
    now += 1;
    let reply = peer.ack_segment(&mut rx, SYN | ACK, b"");
    feed(&mut c, reply, now);

    // Push data until the connection says it has no room, reading nothing.
    let chunk = [b'q'; MSS];
    let mut refusals = 0;
    let mut accepted = 0usize;
    for _ in 0..16 {
        let seg = peer.ack_segment(&mut rx, ACK | PSH, &chunk);
        let n = seg.len();
        let owned: Vec<u8> = rx[..n].to_vec();
        match feed(&mut c, &owned, now) {
            TcpEvent::Data(k) => accepted += k,
            TcpEvent::Refused(_) => {
                refusals += 1;
                // The peer is told the same acknowledgement again, so it will resend.
                peer.seq = peer.seq.wrapping_sub(chunk.len() as u32);
            }
            _ => {}
        }
        now += 1;
    }
    assert!(refusals > 0, "a full buffer must refuse rather than grow");
    assert_eq!(accepted, c.readable(), "everything accepted is readable");

    // After reading, the same data is accepted: nothing was lost, only deferred.
    let mut sink = vec![0u8; accepted];
    assert_eq!(c.recv(&mut sink), accepted);
    let seg = peer.ack_segment(&mut rx, ACK | PSH, &chunk);
    let n = seg.len();
    let owned: Vec<u8> = rx[..n].to_vec();
    assert_eq!(feed(&mut c, &owned, now), TcpEvent::Data(MSS));
}

#[test]
fn sequence_helpers_agree_with_the_definition_across_the_whole_space() {
    // A window that straddles the wrap contains exactly its own span, and ordering is consistent
    // for every distance a connection can hold.
    for start in [0u32, 1, 0x7FFF_FF00, 0xFFFF_FF00] {
        for len in [1u32, 2, 1500, 65535] {
            for probe in 0..64u32 {
                let seq = start.wrapping_add(probe);
                assert_eq!(seq_in_window(seq, start, len), probe < len);
            }
            assert!(!seq_in_window(start.wrapping_sub(1), start, len));
        }
        assert!(seq_lt(start, start.wrapping_add(1)));
    }
}

/// Drive `c` against a peer `delay` ticks away each way, for `ticks`, staging `payload`. Returns
/// what the peer received and how many retransmissions it took.
fn over_a_path(c: &mut Connection, payload: &[u8], delay: u64, ticks: u64) -> (Vec<u8>, u64) {
    let mut tx = [0u8; TX_BUF_MIN];
    let mut rx = [0u8; TX_BUF_MIN];
    let mut peer = Peer::new(0x5000, 0);
    let mut to_peer: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut to_client: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut offered = 0;
    c.open(0x4000, 0).unwrap();
    for now in 0..ticks {
        to_client.retain(|(at, wire)| {
            if *at == now {
                feed(c, wire, now);
            }
            *at != now
        });
        if c.state() == TcpState::Established && offered < payload.len() {
            offered += c.send(&payload[offered..]).unwrap_or(0);
        }
        while let Some(n) = c.poll_transmit(now, &mut tx) {
            to_peer.push((now + delay, tx[..n].to_vec()));
        }
        for (_, wire) in to_peer.iter().filter(|(at, _)| *at == now) {
            let syn = parse_tcp(&parse_ipv4(wire).unwrap()).unwrap().has(SYN);
            peer.take(wire);
            let flags = if syn { SYN | ACK } else { ACK };
            to_client.push((now + delay, peer.ack_segment(&mut rx, flags, b"").to_vec()));
        }
        to_peer.retain(|(at, _)| *at != now);
    }
    (peer.received, c.retransmits)
}

#[test]
fn a_path_slower_than_the_initial_timeout_is_learned_and_stops_costing_retransmits() {
    // A 26-tick round trip against a 10-tick initial timeout: a fixed timeout would send every
    // segment at least three times.
    // One round trip is timed per window: enough windows for the variance to settle.
    let payload: Vec<u8> = (0..40_000u32).map(|i| (i % 253) as u8).collect();
    let mut c = Connection::new(CLIENT, CPORT, SERVER, SPORT, RTO);
    let (got, retransmits) = over_a_path(&mut c, &payload, 13, 40_000);
    eprintln!(
        "[tcp] 26-tick path: rto {} after {} retransmits",
        c.rto(),
        retransmits
    );
    assert_eq!(got, payload, "every byte arrived, in order");
    // Backing off alone would leave it at 40; measurements bring it to the round trip.
    assert!(
        (26..=32).contains(&c.rto()),
        "the timeout did not learn the round trip: {}",
        c.rto()
    );
    let segments = payload.len().div_ceil(MSS) as u64;
    assert!(
        retransmits <= 6,
        "{retransmits} retransmissions for {segments} segments: the estimate did not converge"
    );
}

#[test]
fn a_fast_path_keeps_the_initial_timeout_as_its_floor() {
    let payload = [7u8; 3000];
    let mut c = Connection::new(CLIENT, CPORT, SERVER, SPORT, RTO);
    let (got, retransmits) = over_a_path(&mut c, &payload, 1, 2000);
    assert_eq!((got.len(), retransmits), (payload.len(), 0));
    assert_eq!(c.rto(), RTO, "a two-tick round trip never lowers the floor");
}

#[test]
fn an_echo_of_a_retransmitted_segment_is_never_taken_as_a_measurement() {
    let mut tx = [0u8; TX_BUF_MIN];
    let mut rx = [0u8; TX_BUF_MIN];
    let mut c = Connection::new(CLIENT, CPORT, SERVER, SPORT, RTO);
    let mut peer = Peer::new(0x6000, 0);
    c.open(0x5000, 0).unwrap();
    let n = c.poll_transmit(0, &mut tx).unwrap();
    peer.take(&tx[..n]);
    let reply = peer.ack_segment(&mut rx, SYN | ACK, b"");
    feed(&mut c, reply, 1);
    assert_eq!(c.rto(), RTO);
    c.send(b"lost once").unwrap();
    let _lost = c.poll_transmit(1, &mut tx).unwrap();
    // The timer expires and the segment goes again with a doubled timeout.
    let n = c.poll_transmit(1 + RTO, &mut tx).unwrap();
    assert_eq!((c.retransmits, c.rto()), (1, 2 * RTO));
    peer.take(&tx[..n]);
    let ack = peer.ack_segment(&mut rx, ACK, b"");
    feed(&mut c, ack, 2 + RTO);
    // Was that echo for the first send (RTT 1 + RTO) or the second (RTT 1)? Unknown, so the
    // backed-off timeout stands.
    assert_eq!(c.rto(), 2 * RTO, "an ambiguous echo moved the estimate");
    assert_eq!(c.unacked(), 0);
}

/// A blind reset campaign (ADR-265, RFC 5961 section 3.2): an off-path forger who knows the port
/// pair sprays resets across the sequence space. Only the one at exactly `rcv_nxt` ends the
/// connection; every other one inside the receive window earns exactly one challenge ACK naming the
/// real `rcv_nxt`, and every one outside it is dropped without a word. The same resets from any
/// other host are not this connection's segments at all.
#[test]
fn a_blind_reset_must_hit_the_exact_sequence_number() {
    let mut tx = [0u8; TX_BUF_MIN];
    let mut rx = [0u8; TX_BUF_MIN];
    let mut c = Connection::new(CLIENT, CPORT, SERVER, SPORT, RTO);
    c.open(0x1000, 0).unwrap();
    c.poll_transmit(0, &mut tx).unwrap();
    let mut p = Peer::new(0x7000_0000, 0);
    let syn_ack = Segment {
        seq: 0x7000_0000,
        ack: 0x1001,
        flags: SYN | ACK,
        window: 4096,
        payload: &[],
    };
    let n = build_segment(&mut rx, 1, SERVER, CLIENT, SPORT, CPORT, &syn_ack)
        .unwrap()
        .len();
    assert_eq!(feed(&mut c, &rx[..n], 1), TcpEvent::Connected);
    p.seq = 0x7000_0001;
    while c.poll_transmit(1, &mut tx).is_some() {}
    let rcv_nxt = p.seq;

    let (mut challenged, mut dropped) = (0u32, 0u32);
    // Every 2^16-th sequence number around the space, plus the window's edges.
    let mut guesses: Vec<u32> = (0..=0xFFFFu32).map(|i| i << 16).collect();
    guesses.extend([
        rcv_nxt.wrapping_add(1),
        rcv_nxt.wrapping_add(RECV_CAP as u32 - 1),
    ]);
    guesses.extend([
        rcv_nxt.wrapping_add(RECV_CAP as u32),
        rcv_nxt.wrapping_sub(1),
    ]);
    for &g in guesses.iter().filter(|&&g| g != rcv_nxt) {
        let forged = Segment {
            seq: g,
            ack: 0,
            flags: RST,
            window: 0,
            payload: &[],
        };
        let n = build_segment(&mut rx, 1, SERVER, CLIENT, SPORT, CPORT, &forged)
            .unwrap()
            .len();
        match feed(&mut c, &rx[..n], 2) {
            TcpEvent::Refused(TcpRefusal::ResetNotExact) => {
                challenged += 1;
                let k = c
                    .poll_transmit(2, &mut tx)
                    .expect("a challenge ACK goes out");
                let ip = parse_ipv4(&tx[..k]).unwrap();
                let v = parse_tcp(&ip).unwrap();
                assert!(
                    v.has(ACK) && !v.has(RST) && v.ack == rcv_nxt,
                    "the challenge names rcv_nxt"
                );
                assert!(
                    c.poll_transmit(2, &mut tx).is_none(),
                    "one challenge per reset"
                );
            }
            TcpEvent::Refused(TcpRefusal::OutOfWindow) => {
                dropped += 1;
                assert!(
                    c.poll_transmit(2, &mut tx).is_none(),
                    "{g:#x}: dropped without a word"
                );
            }
            other => panic!("reset at {g:#x} gave {other:?}"),
        }
        assert_eq!(
            c.state(),
            TcpState::Established,
            "reset at {g:#x} must not end it"
        );
    }
    assert_eq!(challenged, 2, "only the window's two edges fall inside it");
    assert_eq!(dropped as usize, guesses.len() - 2);

    let exact = Segment {
        seq: rcv_nxt,
        ack: 0,
        flags: RST,
        window: 0,
        payload: &[],
    };
    let n = build_segment(&mut rx, 1, [10, 0, 2, 99], CLIENT, SPORT, CPORT, &exact)
        .unwrap()
        .len();
    assert_eq!(
        feed(&mut c, &rx[..n], 3),
        TcpEvent::Refused(TcpRefusal::NotOurs)
    );
    assert_eq!(
        c.state(),
        TcpState::Established,
        "the exact reset from another host is not ours"
    );
    let n = build_segment(&mut rx, 1, SERVER, CLIENT, SPORT, CPORT, &exact)
        .unwrap()
        .len();
    assert_eq!(
        feed(&mut c, &rx[..n], 3),
        TcpEvent::Ended(TcpRefusal::Reset)
    );
}

/// The peer's FIN is acknowledged even after this side considers the connection over. Before
/// ADR-277 the acknowledgement was marked due and never sent: `poll_transmit` answered nothing
/// in TIME-WAIT, so every peer retransmitted its FIN to a machine that had stopped answering.
#[test]
fn the_peers_fin_is_acknowledged_once_and_again_when_it_is_retransmitted() {
    let mut c = Connection::new(CLIENT, CPORT, SERVER, SPORT, RTO);
    let mut tx = [0u8; TX_BUF_MIN];
    // A segment as the server would send it, through the real builder and parser.
    let from_server = |c: &mut Connection, seq: u32, ack: u32, flags: u8, now: u64| {
        let mut wire = [0u8; TX_BUF_MIN];
        let seg = Segment {
            seq,
            ack,
            flags,
            window: 4096,
            payload: &[],
        };
        let n = build_segment(&mut wire, 1, SERVER, CLIENT, SPORT, CPORT, &seg)
            .unwrap()
            .len();
        feed(c, &wire[..n], now)
    };
    c.open(0x1000, 0).unwrap();
    c.poll_transmit(0, &mut tx);
    from_server(&mut c, 0x5000, 0x1001, SYN | ACK, 1);
    while c.poll_transmit(1, &mut tx).is_some() {}
    c.close().unwrap();
    c.poll_transmit(2, &mut tx).expect("our FIN");
    from_server(&mut c, 0x5001, 0x1002, ACK, 3);
    assert_eq!(c.state(), TcpState::FinWait2);
    from_server(&mut c, 0x5001, 0x1002, ACK | FIN, 4);
    assert_eq!(c.state(), TcpState::TimeWait);

    let fin_acked = |c: &mut Connection, tx: &mut [u8], now: u64| {
        let n = c.poll_transmit(now, tx)?;
        let ip = parse_ipv4(&tx[..n]).ok()?;
        let seg = parse_tcp(&ip).ok()?;
        Some(seg.flags == ACK && seg.ack == 0x5002 && seg.seq == 0x1002)
    };
    assert_eq!(fin_acked(&mut c, &mut tx, 5), Some(true));
    assert_eq!(c.poll_transmit(6, &mut tx), None, "once, not on every poll");
    // The peer did not hear it and sends its FIN again.
    from_server(&mut c, 0x5001, 0x1002, ACK | FIN, 7);
    assert_eq!(fin_acked(&mut c, &mut tx, 8), Some(true));
    assert_eq!(c.poll_transmit(9, &mut tx), None);
}
