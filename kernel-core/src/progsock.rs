//! A console-started program's one outbound TCP connection (ADR-301).
//!
//! No call waits for the network. Each one turns the wire once ([`Socket`]'s pump) and answers
//! with what is there, or [`AGAIN`]; the run loop then puts the program to sleep for
//! [`POLL_NAP_NS`], so the sleep budget (ADR-287) and Ctrl-C (ADR-293) bound the wait without a
//! second wait loop. Where the connection may go is decided by the console, not here.

use crate::tcp::parse_tcp;
use crate::tcpconn::{Connection, TcpState, TX_BUF_MIN};
use crate::tcpnet::Ipv4Link;
use crate::udpv4::parse_ipv4;

/// What a network call answers when there is nothing yet: ask again. `u64::MAX` stays "refused".
pub const AGAIN: u64 = u64::MAX - 1;
/// The most bytes one send or receive carries, so one call copies a bounded amount.
pub const IO_MAX: usize = 512;
/// How long a program told [`AGAIN`] sleeps before it asks again. Charged against the sleep
/// budget of a blocking run, so a silent peer holds the console no longer than a sleeper does.
pub const POLL_NAP_NS: u64 = 10_000_000;
/// Device polls one look at the wire waits for a datagram: short, the program asks again.
const SPINS: u64 = 1_000;
/// Datagrams one call takes at most, so a flooding peer cannot keep the call from returning.
const SEGMENTS_PER_CALL: usize = 8;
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
    /// End the connection and free the slot for the next run.
    fn close(&mut self);
}

/// The one slot: its buffers are here, so no call allocates.
pub struct Socket<L> {
    dial: fn(Destination) -> Option<Dialled<L>>,
    now: fn() -> u64,
    up: Option<Dialled<L>>,
    /// A connection was asked for: one a run, whether or not it came up.
    spent: bool,
    tx: [u8; TX_BUF_MIN],
    rx: [u8; TX_BUF_MIN],
}

impl<L: Ipv4Link> Socket<L> {
    pub const fn new(dial: fn(Destination) -> Option<Dialled<L>>, now: fn() -> u64) -> Self {
        Socket {
            dial,
            now,
            up: None,
            spent: false,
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

    fn state(&self) -> TcpState {
        self.up
            .as_ref()
            .map_or(TcpState::Closed, |u| u.conn.state())
    }
}

impl<L: Ipv4Link> Port for Socket<L> {
    fn connect(&mut self, to: Destination) -> u64 {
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

    fn send(&mut self, bytes: &[u8]) -> u64 {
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
        self.pump();
        let Some(up) = self.up.as_mut() else {
            return u64::MAX;
        };
        let n = up.conn.recv(out);
        if n > 0 {
            return n as u64;
        }
        match self.state() {
            TcpState::CloseWait | TcpState::TimeWait => 0,
            TcpState::SynSent | TcpState::Closed => u64::MAX,
            _ => AGAIN,
        }
    }

    fn close(&mut self) {
        if let Some(up) = self.up.as_mut() {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn peer(f: impl FnOnce(&mut Connection)) {
        PEER.with_borrow_mut(f);
    }

    #[test]
    fn a_conversation_takes_turns_and_the_slot_is_freed() {
        peer(|p| p.listen().unwrap());
        let mut s = Socket::new(dial, now);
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
        use crate::syscall::{SYS_NET_CONNECT, SYS_NET_RECV, SYS_NET_SEND};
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
