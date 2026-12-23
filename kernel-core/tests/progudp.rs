//! A program's datagrams (ADR-327): the peer filter, the bounds, the queue, and no allocation.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use kernel_core::progsock::{
    Bound, Destination, Dialled, Port, Socket, AGAIN, BAD_LENGTH, IO_MAX, UDP_QUEUE,
};
use kernel_core::tcpconn::Connection;
use kernel_core::tcpnet::{Ipv4Link, LinkError, ServerLink};
use kernel_core::udpv4::{build_datagram, parse_ipv4, parse_udp};

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    static ARRIVING: RefCell<VecDeque<Vec<u8>>> = const { RefCell::new(VecDeque::new()) };
    static SENT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

struct Counting;
// SAFETY: every call is the system allocator's, counted on the calling thread.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCATIONS.with(|a| a.set(a.get() + 1));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}
#[global_allocator]
static HEAP: Counting = Counting;

const US: [u8; 4] = [10, 0, 0, 1];
const PEER: Destination = Destination {
    ip: [10, 0, 0, 2],
    port: 5353,
};
const LOCAL_PORT: u16 = 50_001;

struct Wire;
impl Ipv4Link for Wire {
    fn send_ipv4(&self, d: &[u8]) -> Result<(), LinkError> {
        SENT.with_borrow_mut(|s| {
            s.clear();
            s.extend_from_slice(d);
        });
        Ok(())
    }
    fn recv_ipv4(&self, _: u64, _: u8, out: &mut [u8]) -> Result<usize, LinkError> {
        Ok(ARRIVING.with_borrow_mut(|a| {
            a.pop_front().map_or(0, |d| {
                out[..d.len()].copy_from_slice(&d);
                d.len()
            })
        }))
    }
    fn local_ip(&self) -> [u8; 4] {
        US
    }
}

struct NoServer;
impl ServerLink for NoServer {
    fn recv_from(
        &self,
        _: u64,
        _: u8,
        _: &mut [u8],
    ) -> Result<Option<(usize, [u8; 6])>, LinkError> {
        Ok(None)
    }
    fn send_to(&self, _: [u8; 6], _: &[u8]) -> Result<(), LinkError> {
        Ok(())
    }
    fn local_ip(&self) -> [u8; 4] {
        US
    }
}

fn dial(to: Destination) -> Option<Dialled<Wire>> {
    let conn = Connection::new(US, LOCAL_PORT, to.ip, to.port, 10);
    Some(Dialled {
        link: Wire,
        conn,
        iss: 1,
    })
}

fn bind(_: u16) -> Option<Bound<NoServer>> {
    None
}

fn arrive(src: [u8; 4], sport: u16, dport: u16, payload: &[u8]) {
    let mut buf = [0u8; 1500];
    let d = build_datagram(&mut buf, 7, src, US, sport, dport, payload)
        .unwrap()
        .to_vec();
    ARRIVING.with_borrow_mut(|a| a.push_back(d));
}

fn from_peer(payload: &[u8]) {
    arrive(PEER.ip, PEER.port, LOCAL_PORT, payload);
}

#[test]
fn only_the_typed_peer_is_heard_and_nothing_is_cut_quietly() {
    let mut s = Socket::new(dial, bind, || 0);
    let mut out = [0u8; IO_MAX];
    assert_eq!(s.udp_send(PEER, &[]), BAD_LENGTH);
    assert_eq!(s.udp_send(PEER, &[0; IO_MAX + 1]), BAD_LENGTH);
    assert_eq!(s.udp_recv(PEER, &mut []), BAD_LENGTH);
    assert_eq!(s.udp_send(PEER, b"ask"), 3);
    SENT.with_borrow(|d| {
        let ip = parse_ipv4(d).unwrap();
        let u = parse_udp(&ip).unwrap();
        assert_eq!((ip.dst, u.sport, u.dport), (PEER.ip, LOCAL_PORT, PEER.port));
        assert_eq!(u.payload, b"ask");
    });
    // A run that exchanges datagrams opens no connection.
    assert_eq!(s.connect(PEER), u64::MAX);

    arrive(PEER.ip, PEER.port + 1, LOCAL_PORT, b"wrong port");
    arrive([10, 0, 0, 3], PEER.port, LOCAL_PORT, b"wrong host");
    arrive(PEER.ip, PEER.port, LOCAL_PORT + 1, b"not to us");
    let mut damaged = [0u8; 64];
    let mut damaged = build_datagram(&mut damaged, 7, PEER.ip, US, PEER.port, LOCAL_PORT, b"x")
        .unwrap()
        .to_vec();
    *damaged.last_mut().unwrap() ^= 1;
    ARRIVING.with_borrow_mut(|a| a.push_back(damaged));
    from_peer(b"answer");
    assert_eq!(s.udp_recv(PEER, &mut out), 6);
    assert_eq!(&out[..6], b"answer");
    assert_eq!(s.drops(), (4, 0));

    // Longer than the buffer, or than any buffer: the true length says so.
    from_peer(&[1; 700]);
    from_peer(b"longer than four");
    assert_eq!(s.udp_recv(PEER, &mut out), 700);
    let mut short = [0u8; 4];
    assert_eq!(s.udp_recv(PEER, &mut short), 16);
    assert_eq!(&short, b"long");
    assert_eq!(s.udp_recv(PEER, &mut out), AGAIN);

    // The queue keeps the oldest; the rest are counted.
    for i in 0..UDP_QUEUE as u8 + 2 {
        from_peer(&[i]);
    }
    for i in 0..UDP_QUEUE as u8 {
        assert_eq!(s.udp_recv(PEER, &mut out), 1);
        assert_eq!(out[0], i);
    }
    assert_eq!(s.udp_recv(PEER, &mut out), AGAIN);
    assert_eq!(s.drops(), (4, 2));

    // The next run starts empty.
    from_peer(b"late");
    assert_eq!(s.udp_recv(PEER, &mut out), 4);
    SENT.with_borrow_mut(Vec::clear);
    s.close();
    // No connection was opened, so none is reset.
    SENT.with_borrow(|d| assert!(d.is_empty()));
    assert_eq!(s.drops(), (0, 0));
}

#[test]
fn a_datagram_call_allocates_nothing() {
    let mut s = Socket::new(dial, bind, || 0);
    let mut out = [0u8; IO_MAX];
    SENT.with_borrow_mut(|s| s.reserve(1500));
    from_peer(b"a");
    from_peer(b"b");
    let before = ALLOCATIONS.with(Cell::get);
    assert_eq!(s.udp_send(PEER, b"ask"), 3);
    assert_eq!(s.udp_recv(PEER, &mut out), 1);
    assert_eq!(s.udp_recv(PEER, &mut out), 1);
    assert_eq!(s.udp_recv(PEER, &mut out), AGAIN);
    s.close();
    assert_eq!(ALLOCATIONS.with(Cell::get), before);
}
