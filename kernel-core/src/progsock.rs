//! A console-started program's network: one outbound TCP connection (ADR-301), or one port it
//! serves (ADR-309).
//!
//! No call waits for the network. Each one turns the wire once ([`Socket`]'s pump) and answers
//! with what is there, or [`AGAIN`]; the run loop then puts the program to sleep for
//! [`POLL_NAP_NS`], so the sleep budget (ADR-287) and Ctrl-C (ADR-293) bound the wait without a
//! second wait loop. Where the connection may go, or which port is served, is decided by the
//! console, not here.
//!
//! The same destination may instead be sent UDP datagrams (ADR-327): a run does one or the other.

use crate::netguard::SECRET_LEN;
use crate::tcp::parse_tcp;
use crate::tcpconn::{Connection, TcpState, TX_BUF_MIN};
use crate::tcpnet::{Held, Ipv4Link, Listener, ServerLink};
use crate::udpv4::{build_datagram, parse_ipv4, parse_udp, PROTOCOL_UDP};

/// What a network call answers when there is nothing yet: ask again. `u64::MAX` stays "refused".
pub const AGAIN: u64 = u64::MAX - 1;
/// The most bytes one send or receive carries, so one call copies a bounded amount.
pub const IO_MAX: usize = 512;
/// How long a program told [`AGAIN`] sleeps before it asks again. Charged against the sleep
/// budget of a blocking run, so a silent peer holds the console no longer than a sleeper does.
pub const POLL_NAP_NS: u64 = 10_000_000;
/// What a datagram call with a length of 0 or over [`IO_MAX`] answers (ADR-327).
pub const BAD_LENGTH: u64 = u64::MAX - 2;
/// Datagrams held for a program between its receives. One more is dropped, the newest, and counted.
pub const UDP_QUEUE: usize = 4;
/// The largest IPv4 datagram an Ethernet frame carries, so none that arrives is missed.
const DATAGRAM_ROOM: usize = 1500;
/// Device polls one look at the wire waits for a datagram: short, the program asks again.
const SPINS: u64 = 1_000;
/// Datagrams one call takes at most, so a flooding peer cannot keep the call from returning.
const SEGMENTS_PER_CALL: usize = 8;
/// A served peer the program has finished with has this many retransmission timeouts (3 s at the
/// console's 200 ms) to end before it is reset.
const SERVED_LINGER_RTOS: u64 = 15;
/// Closing waits this many retransmission timeouts (0.4 s at the console's 200 ms) for the peer,
/// then resets it.
const CLOSE_RTOS: u64 = 2;
/// And at most this many looks, for a clock that does not move.
const CLOSE_TURNS: u32 = 4_096;

/// Where a run may connect: the address and port its operator typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Destination {
    pub ip: [u8; 4],
    pub port: u16,
}

/// What the operator's line grants a run (ADR-309): one destination to dial, or one port to
/// serve, never both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    Dial(Destination),
    Listen(u16),
}

/// What a target hands over to serve one port.
pub struct Bound<S> {
    pub link: S,
    /// The SYN cookies' key (ADR-295), `None` on a machine with no entropy.
    pub cookie_key: Option<[u8; SECRET_LEN]>,
    /// The initial sequence number for `(local address, port, peer, peer port)` (RFC 6528).
    pub iss: fn([u8; 4], u16, [u8; 4], u16) -> u32,
    /// The retransmission timeout the listener starts from, in the clock's ticks.
    pub rto: u64,
}

struct Server<S> {
    bound: Bound<S>,
    listener: Listener,
    /// The peer the program accepted and has not finished with.
    held: Option<Held>,
}

impl<S: ServerLink> Server<S> {
    fn turn(&mut self, now: fn() -> u64) {
        let (port, local) = (self.listener.local_port(), self.bound.link.local_ip());
        let number = self.bound.iss;
        let linger = self.bound.rto.saturating_mul(SERVED_LINGER_RTOS);
        // A frame the device refuses is a lost segment: retransmission covers it.
        let _ = self.listener.turn(
            &self.bound.link,
            SPINS,
            SEGMENTS_PER_CALL,
            &mut |peer, peer_port| number(local, port, peer, peer_port),
            &mut || now(),
            linger,
        );
    }

    fn conn(&mut self) -> Option<&mut Connection> {
        let held = self.held?;
        self.listener.held(held)
    }
}

/// A link and a closed connection over it, as the target made them for one [`Destination`].
pub struct Dialled<L> {
    pub link: L,
    pub conn: Connection,
    /// The initial sequence number, chosen by the target (RFC 6528).
    pub iss: u32,
}

/// The connection a running program holds, as the console sees it.
pub trait Port {
    /// 0 once connected, [`AGAIN`] while the handshake runs, `u64::MAX` when it failed.
    fn connect(&mut self, to: Destination) -> u64;
    /// Bytes taken, [`AGAIN`] while there is no room, `u64::MAX` without a connection.
    fn send(&mut self, bytes: &[u8]) -> u64;
    /// Bytes copied out, 0 once the peer has closed, [`AGAIN`], or `u64::MAX`.
    fn recv(&mut self, out: &mut [u8]) -> u64;
    /// 0 once `port` is served, `u64::MAX` when it cannot be. One port a run.
    fn listen(&mut self, port: u16) -> u64;
    /// Finish with the peer held, then 0 when another is held for send and receive, [`AGAIN`]
    /// while none has called, `u64::MAX` when no port is served.
    fn accept(&mut self) -> u64;
    /// Send one datagram to `to`: its length, [`BAD_LENGTH`], or `u64::MAX` (ADR-327).
    fn udp_send(&mut self, _to: Destination, _bytes: &[u8]) -> u64 {
        u64::MAX
    }
    /// The next datagram from `to` into `out`: its true length, which is more than `out` holds
    /// when it was cut, [`AGAIN`], [`BAD_LENGTH`], or `u64::MAX`.
    fn udp_recv(&mut self, _to: Destination, _out: &mut [u8]) -> u64 {
        u64::MAX
    }
    /// Datagrams dropped this run: strays, and those there was no room for.
    fn drops(&self) -> (u32, u32) {
        (0, 0)
    }
    /// End the connection, or reset the served port's peers, and free the slot for the next run.
    fn close(&mut self);
}

/// One datagram held: its true length, and as much of it as a receive can ever take.
#[derive(Clone, Copy)]
struct Datagram {
    len: usize,
    bytes: [u8; IO_MAX],
}

/// The datagrams of a run, in fixed storage (ADR-327).
struct Datagrams {
    held: [Datagram; UDP_QUEUE],
    first: usize,
    count: usize,
    /// Dropped: not from the typed address and port to ours, or damaged.
    stray: u32,
    /// Dropped: from the peer, with no room left.
    overflow: u32,
    rx: [u8; DATAGRAM_ROOM],
}

impl Datagrams {
    const EMPTY: Self = Datagrams {
        held: [Datagram {
            len: 0,
            bytes: [0; IO_MAX],
        }; UDP_QUEUE],
        first: 0,
        count: 0,
        stray: 0,
        overflow: 0,
        rx: [0; DATAGRAM_ROOM],
    };
}

/// The one slot: its buffers are here, so no call allocates.
pub struct Socket<L, S> {
    bind: fn(u16) -> Option<Bound<S>>,
    server: Option<Server<S>>,
    dial: fn(Destination) -> Option<Dialled<L>>,
    now: fn() -> u64,
    up: Option<Dialled<L>>,
    /// A connection was asked for: one a run, whether or not it came up.
    spent: bool,
    /// The run exchanges datagrams: `up` then only carries the link and the local port.
    udp: bool,
    datagrams: Datagrams,
    tx: [u8; TX_BUF_MIN],
    rx: [u8; TX_BUF_MIN],
}

impl<L: Ipv4Link, S: ServerLink> Socket<L, S> {
    pub const fn new(
        dial: fn(Destination) -> Option<Dialled<L>>,
        bind: fn(u16) -> Option<Bound<S>>,
        now: fn() -> u64,
    ) -> Self {
        Socket {
            bind,
            server: None,
            dial,
            now,
            up: None,
            spent: false,
            udp: false,
            datagrams: Datagrams::EMPTY,
            tx: [0; TX_BUF_MIN],
            rx: [0; TX_BUF_MIN],
        }
    }

    fn transmit(&mut self) {
        let Some(up) = self.up.as_mut() else { return };
        while let Some(n) = up.conn.poll_transmit((self.now)(), &mut self.tx) {
            // A frame the device refuses is a lost segment: retransmission covers it.
            if up.link.send_ipv4(&self.tx[..n]).is_err() {
                break;
            }
        }
    }

    /// One turn of the wire: what is owed goes out, what has arrived is taken in.
    fn pump(&mut self) {
        self.transmit();
        for _ in 0..SEGMENTS_PER_CALL {
            let Some(up) = self.up.as_mut() else { return };
            let Ok(n @ 1..) = up
                .link
                .recv_ipv4(SPINS, crate::tcp::PROTOCOL_TCP, &mut self.rx)
            else {
                break;
            };
            let Ok(ip) = parse_ipv4(&self.rx[..n]) else {
                continue;
            };
            if ip.dst != up.link.local_ip() {
                continue;
            }
            if let Ok(view) = parse_tcp(&ip) {
                up.conn.on_segment(&view, (self.now)());
            }
        }
        self.transmit();
    }

    /// Make the link and the unpredictable local port on the run's first datagram call (ADR-265).
    fn datagram_up(&mut self, to: Destination) -> bool {
        if !self.spent && self.server.is_none() {
            self.spent = true;
            self.udp = true;
            self.up = (self.dial)(to);
        }
        self.udp && self.up.is_some()
    }

    /// Take what has arrived from `to` into the queue; everything else is dropped and counted.
    fn take_datagrams(&mut self, to: Destination) {
        let Some(up) = self.up.as_ref() else { return };
        let q = &mut self.datagrams;
        for _ in 0..SEGMENTS_PER_CALL {
            let Ok(n @ 1..) = up.link.recv_ipv4(SPINS, PROTOCOL_UDP, &mut q.rx) else {
                break;
            };
            let ip = parse_ipv4(&q.rx[..n]).ok();
            let ip = ip.filter(|ip| ip.src == to.ip && ip.dst == up.link.local_ip());
            let udp = ip.and_then(|ip| parse_udp(&ip).ok());
            let Some(udp) = udp.filter(|u| u.sport == to.port && u.dport == up.conn.local_port())
            else {
                q.stray = q.stray.saturating_add(1);
                continue;
            };
            if q.count == UDP_QUEUE {
                q.overflow = q.overflow.saturating_add(1);
                continue;
            }
            let slot = &mut q.held[(q.first + q.count) % UDP_QUEUE];
            let kept = udp.payload.len().min(IO_MAX);
            slot.len = udp.payload.len();
            slot.bytes[..kept].copy_from_slice(&udp.payload[..kept]);
            q.count += 1;
        }
    }

    fn state(&self) -> TcpState {
        self.up
            .as_ref()
            .map_or(TcpState::Closed, |u| u.conn.state())
    }
}

impl<L: Ipv4Link, S: ServerLink> Port for Socket<L, S> {
    fn connect(&mut self, to: Destination) -> u64 {
        if self.udp {
            return u64::MAX;
        }
        if !self.spent {
            self.spent = true;
            self.up = (self.dial)(to);
            let now = (self.now)();
            if let Some(up) = self.up.as_mut() {
                if up.conn.open(up.iss, now).is_err() {
                    return u64::MAX;
                }
            }
        }
        self.pump();
        match self.state() {
            TcpState::Established | TcpState::CloseWait => 0,
            TcpState::SynSent => AGAIN,
            _ => u64::MAX,
        }
    }

    fn udp_send(&mut self, to: Destination, bytes: &[u8]) -> u64 {
        if bytes.is_empty() || bytes.len() > IO_MAX {
            return BAD_LENGTH;
        }
        if !self.datagram_up(to) {
            return u64::MAX;
        }
        let Some(up) = self.up.as_ref() else {
            return u64::MAX;
        };
        let (local, port) = (up.link.local_ip(), up.conn.local_port());
        let sent = build_datagram(&mut self.tx, 0, local, to.ip, port, to.port, bytes)
            .is_some_and(|d| up.link.send_ipv4(d).is_ok());
        if sent {
            bytes.len() as u64
        } else {
            u64::MAX
        }
    }

    fn udp_recv(&mut self, to: Destination, out: &mut [u8]) -> u64 {
        if out.is_empty() || out.len() > IO_MAX {
            return BAD_LENGTH;
        }
        if !self.datagram_up(to) {
            return u64::MAX;
        }
        self.take_datagrams(to);
        let q = &mut self.datagrams;
        if q.count == 0 {
            return AGAIN;
        }
        let d = &q.held[q.first];
        let n = d.len.min(IO_MAX).min(out.len());
        out[..n].copy_from_slice(&d.bytes[..n]);
        let len = d.len as u64;
        q.first = (q.first + 1) % UDP_QUEUE;
        q.count -= 1;
        len
    }

    fn drops(&self) -> (u32, u32) {
        (self.datagrams.stray, self.datagrams.overflow)
    }

    fn listen(&mut self, port: u16) -> u64 {
        if let Some(server) = self.server.as_ref() {
            return if server.listener.local_port() == port {
                0
            } else {
                u64::MAX
            };
        }
        let Some(bound) = (self.bind)(port) else {
            return u64::MAX;
        };
        let mut listener = Listener::new(bound.link.local_ip(), port, bound.rto);
        listener.set_cookie_key(bound.cookie_key);
        self.server = Some(Server {
            bound,
            listener,
            held: None,
        });
        0
    }

    fn accept(&mut self) -> u64 {
        let now = self.now;
        let Some(server) = self.server.as_mut() else {
            return u64::MAX;
        };
        if let Some(held) = server.held.take() {
            server.listener.finish(held, now());
        }
        server.turn(now);
        server.held = server.listener.take();
        if server.held.is_some() {
            0
        } else {
            AGAIN
        }
    }

    fn send(&mut self, bytes: &[u8]) -> u64 {
        if let Some(server) = self.server.as_mut() {
            server.turn(self.now);
            let Some(conn) = server.conn() else {
                return u64::MAX;
            };
            if !matches!(conn.state(), TcpState::Established | TcpState::CloseWait) {
                return u64::MAX;
            }
            let sent = conn.send(bytes);
            server.turn(self.now);
            return sent.map_or(AGAIN, |n| n as u64);
        }
        self.pump();
        if !matches!(self.state(), TcpState::Established | TcpState::CloseWait) {
            return u64::MAX;
        }
        let Some(up) = self.up.as_mut() else {
            return u64::MAX;
        };
        match up.conn.send(bytes) {
            Ok(n) => {
                self.transmit();
                n as u64
            }
            Err(_) => AGAIN,
        }
    }

    fn recv(&mut self, out: &mut [u8]) -> u64 {
        if let Some(server) = self.server.as_mut() {
            server.turn(self.now);
            return server.conn().map_or(u64::MAX, |conn| read(conn, out));
        }
        self.pump();
        self.up
            .as_mut()
            .map_or(u64::MAX, |up| read(&mut up.conn, out))
    }

    fn close(&mut self) {
        let now = self.now;
        if let Some(server) = self.server.as_mut() {
            if let Some(held) = server.held {
                // The last answer and its FIN get the same bounded wait a dialled one gets.
                let deadline = now().saturating_add(server.bound.rto * CLOSE_RTOS);
                server.listener.finish(held, now());
                for _ in 0..CLOSE_TURNS {
                    server.turn(now);
                    let over = server
                        .listener
                        .held(held)
                        .is_none_or(|c| matches!(c.state(), TcpState::Closed | TcpState::TimeWait));
                    if over || now() >= deadline {
                        break;
                    }
                }
            }
            // Every peer still holding a slot is told.
            let _ = server.listener.shutdown(&server.bound.link);
        }
        self.server = None;
        // A datagram run has no connection to end.
        if let Some(up) = self.up.as_mut().filter(|_| !self.udp) {
            let deadline = (self.now)().saturating_add(up.conn.rto_floor() * CLOSE_RTOS);
            // Staged bytes and a FIN go out; a connection still opening has nothing to flush.
            if up.conn.state() != TcpState::SynSent {
                let _ = up.conn.close();
                for _ in 0..CLOSE_TURNS {
                    self.pump();
                    if matches!(self.state(), TcpState::Closed | TcpState::TimeWait)
                        || (self.now)() >= deadline
                    {
                        break;
                    }
                }
            }
        }
        if let Some(up) = self.up.as_mut() {
            if let Some(n) = up.conn.abort(&mut self.tx) {
                let _ = up.link.send_ipv4(&self.tx[..n]);
            }
        }
        self.up = None;
        self.spent = false;
        self.udp = false;
        let q = &mut self.datagrams;
        (q.first, q.count, q.stray, q.overflow) = (0, 0, 0, 0);
    }
}

/// What a receive finds on `conn`: bytes, 0 once the peer has closed, [`AGAIN`], or `u64::MAX`.
fn read(conn: &mut Connection, out: &mut [u8]) -> u64 {
    let n = conn.recv(out);
    if n > 0 {
        return n as u64;
    }
    match conn.state() {
        TcpState::CloseWait | TcpState::TimeWait => 0,
        TcpState::SynSent | TcpState::Closed => u64::MAX,
        _ => AGAIN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tcpnet::dialer::{Dialer, Peer, ANSWER, LISTENER_ISS, LISTEN_PORT, QUESTION, RTO};
    use crate::tcpnet::LinkError;
    extern crate std;
    use std::cell::{Cell, RefCell};
    use std::{assert, assert_eq, matches, thread_local};

    const US: [u8; 4] = [10, 0, 0, 1];
    const THEM: Destination = Destination {
        ip: [10, 0, 0, 2],
        port: 80,
    };

    thread_local! {
        static PEER: RefCell<Connection> =
            RefCell::new(Connection::listener(THEM.ip, THEM.port, 10));
        static SILENT: Cell<bool> = const { Cell::new(false) };
        static CLOCK: Cell<u64> = const { Cell::new(0) };
    }

    fn now() -> u64 {
        CLOCK.with(|c| {
            c.set(c.get() + 1);
            c.get()
        })
    }

    /// The other end: a real listening connection, unless told to say nothing.
    struct Wire;

    impl Ipv4Link for Wire {
        fn send_ipv4(&self, datagram: &[u8]) -> Result<(), LinkError> {
            let ip = parse_ipv4(datagram).map_err(|_| LinkError::Device)?;
            let view = parse_tcp(&ip).map_err(|_| LinkError::Device)?;
            PEER.with_borrow_mut(|p| {
                if p.state() == TcpState::Listen {
                    p.accept(&view, 9_000, now());
                } else {
                    p.on_segment(&view, now());
                }
            });
            Ok(())
        }
        fn recv_ipv4(&self, _: u64, _: u8, out: &mut [u8]) -> Result<usize, LinkError> {
            if SILENT.get() {
                return Ok(0);
            }
            Ok(PEER
                .with_borrow_mut(|p| p.poll_transmit(now(), out))
                .unwrap_or(0))
        }
        fn local_ip(&self) -> [u8; 4] {
            US
        }
    }

    fn dial(to: Destination) -> Option<Dialled<Wire>> {
        let conn = Connection::new(US, 40_000, to.ip, to.port, 10);
        Some(Dialled {
            link: Wire,
            conn,
            iss: 1_000,
        })
    }

    fn bind(port: u16) -> Option<Bound<Dialer>> {
        (port == LISTEN_PORT).then(|| Bound {
            link: Dialer::new(Peer::Asks),
            cookie_key: None,
            iss: |_, _, _, _| LISTENER_ISS,
            rto: RTO,
        })
    }

    /// A served port: a real client behind the link calls, is accepted, heard, answered and
    /// closed; the next accept waits for another, and closing frees the port.
    #[test]
    fn a_served_port_takes_a_peer_and_is_freed() {
        let mut s = Socket::new(dial, bind, now);
        let mut out = [0u8; 16];
        assert_eq!(s.accept(), u64::MAX);
        assert_eq!(s.listen(LISTEN_PORT + 1), u64::MAX);
        assert_eq!(s.listen(LISTEN_PORT), 0);
        assert_eq!(s.listen(LISTEN_PORT), 0);
        assert_eq!(s.listen(LISTEN_PORT + 1), u64::MAX);
        assert_eq!(s.send(b"early"), u64::MAX);
        let mut turns = 0;
        while s.accept() == AGAIN {
            turns += 1;
            assert!(turns < 100);
        }
        while s.recv(&mut out) == AGAIN {}
        assert_eq!(&out[..QUESTION.len()], QUESTION);
        assert_eq!(s.send(ANSWER), ANSWER.len() as u64);
        for _ in 0..8 {
            assert_eq!(s.accept(), AGAIN);
        }
        assert_eq!(s.server.as_ref().unwrap().bound.link.answer(), ANSWER);
        // The next accept closed the peer it had finished with.
        let caller = s.server.as_ref().unwrap().bound.link.caller_state();
        assert_ne!(caller, TcpState::Established);
        assert_eq!(s.recv(&mut out), u64::MAX);
        s.close();
        assert_eq!(s.accept(), u64::MAX);
        assert_eq!(s.listen(LISTEN_PORT), 0);
    }

    /// The run's end resets a peer the port still holds, answered or not.
    #[test]
    fn closing_a_served_port_resets_its_peers() {
        thread_local! {
            static RESETS: Cell<u32> = const { Cell::new(0) };
        }
        /// The dialer, counting the resets sent to it.
        struct Counting(Dialer);
        impl ServerLink for Counting {
            fn recv_from(
                &self,
                spins: u64,
                protocol: u8,
                out: &mut [u8],
            ) -> Result<Option<(usize, [u8; 6])>, LinkError> {
                self.0.recv_from(spins, protocol, out)
            }
            fn send_to(&self, station: [u8; 6], datagram: &[u8]) -> Result<(), LinkError> {
                let ip = parse_ipv4(datagram).map_err(|_| LinkError::Device)?;
                let view = parse_tcp(&ip).map_err(|_| LinkError::Device)?;
                if view.has(crate::tcp::RST) {
                    RESETS.set(RESETS.get() + 1);
                }
                self.0.send_to(station, datagram)
            }
            fn local_ip(&self) -> [u8; 4] {
                self.0.local_ip()
            }
        }
        let mut s = Socket::new(
            dial,
            |_| {
                Some(Bound {
                    link: Counting(Dialer::new(Peer::ConnectsAndSaysNothing)),
                    cookie_key: None,
                    iss: |_, _, _, _| LISTENER_ISS,
                    rto: RTO,
                })
            },
            now,
        );
        assert_eq!(s.listen(LISTEN_PORT), 0);
        while s.accept() == AGAIN {}
        let mut out = [0u8; 16];
        assert_eq!(s.recv(&mut out), AGAIN);
        assert_eq!(RESETS.get(), 0);
        s.close();
        assert_eq!(RESETS.get(), 1);
    }

    fn peer(f: impl FnOnce(&mut Connection)) {
        PEER.with_borrow_mut(f);
    }

    #[test]
    fn a_conversation_takes_turns_and_the_slot_is_freed() {
        peer(|p| p.listen().unwrap());
        let mut s = Socket::new(dial, bind, now);
        let mut out = [0u8; 16];
        assert_eq!(s.send(b"early"), u64::MAX);
        while s.connect(THEM) == AGAIN {}
        assert_eq!(s.connect(THEM), 0);
        assert_eq!(s.send(b"ping"), 4);
        assert_eq!(s.recv(&mut out), AGAIN);
        peer(|p| {
            assert_eq!(p.received(), b"ping");
            p.send(b"pong").unwrap();
            p.close().unwrap();
        });
        assert_eq!(s.recv(&mut out), 4);
        assert_eq!(&out[..4], b"pong");
        while s.recv(&mut out) == AGAIN {}
        assert_eq!(s.recv(&mut out), 0);
        s.close();
        assert_eq!(s.send(b"late"), u64::MAX);

        // The next run gets the slot; a peer that stops answering is reset on close.
        peer(|p| *p = Connection::listener(THEM.ip, THEM.port, 10));
        peer(|p| p.listen().unwrap());
        while s.connect(THEM) == AGAIN {}
        SILENT.set(true);
        assert_eq!(s.recv(&mut out), AGAIN);
        s.close();
        peer(|p| assert!(matches!(p.state(), TcpState::Closed | TcpState::Listen)));
        SILENT.set(false);
    }

    /// A silent peer costs sleep, and enough of it ends a blocking run.
    #[test]
    fn waiting_on_the_network_spends_the_sleep_budget() {
        use crate::jobs::{Nap, RUN_SLEEP_BUDGET_NS};
        use crate::progout::{must_wait, FsRequest, NetBuf, NetRequest};
        let buf = NetBuf {
            in_data: false,
            data_page: 0,
            off: 0,
            len: 1,
        };
        let recv = FsRequest::Net(NetRequest::Recv(buf));
        assert!(must_wait(&recv, AGAIN));
        assert!(!must_wait(&recv, 0) && !must_wait(&recv, u64::MAX));
        let mut nap = Nap::default();
        for _ in 0..RUN_SLEEP_BUDGET_NS / POLL_NAP_NS {
            nap.sleep(0, POLL_NAP_NS);
        }
        assert!(!nap.over_run_budget());
        nap.sleep(0, POLL_NAP_NS);
        assert!(nap.over_run_budget());
    }

    /// Only the stack or one data page, 1 to [`IO_MAX`] bytes, a real port and the grant.
    #[test]
    fn a_network_call_is_admitted_only_inside_the_programs_pages() {
        use crate::progout::{admit_net, Grant, NetRequest, Window};
        use crate::syscall::{
            SYS_NET_ACCEPT, SYS_NET_CONNECT, SYS_NET_LISTEN, SYS_NET_RECV, SYS_NET_SEND,
        };
        let w = Window {
            code_va: 0x1000,
            stack_va: 0x2000,
            stack_top: 0x3000,
            data_top: 0x4000,
        };
        let g = Grant::new(7);
        let admit = |num, a, b| admit_net(num, Some(&g), a, b, w);
        assert_eq!(
            admit(SYS_NET_CONNECT, 0x0A00_0002, 80),
            Some(NetRequest::Connect(THEM))
        );
        for (a, b) in [(1 << 32, 80), (1, 0), (1, 1 << 16)] {
            assert_eq!(admit(SYS_NET_CONNECT, a, b), None);
        }
        assert_eq!(
            admit(SYS_NET_LISTEN, 8080, 0),
            Some(NetRequest::Listen(8080))
        );
        for a in [0, 1 << 16, u64::MAX] {
            assert_eq!(admit(SYS_NET_LISTEN, a, 0), None);
        }
        assert_eq!(admit(SYS_NET_ACCEPT, 0, 0), Some(NetRequest::Accept));
        assert_eq!(admit_net(SYS_NET_LISTEN, None, 8080, 0, w), None);
        assert!(admit(SYS_NET_SEND, 0x2000, IO_MAX as u64).is_some());
        assert!(admit(SYS_NET_RECV, 0x3000, 1).is_some());
        for (a, b) in [
            (0x2000, 0),
            (0x2000, IO_MAX as u64 + 1),
            (0x1000, 4),
            (0x2FFF, 2),
            (0x4000, 1),
            (u64::MAX, 2),
        ] {
            assert_eq!(admit(SYS_NET_SEND, a, b), None, "{a:#x} {b}");
            assert_eq!(admit(SYS_NET_RECV, a, b), None, "{a:#x} {b}");
        }
        assert_eq!(admit_net(SYS_NET_SEND, None, 0x2000, 4, w), None);
    }
}
