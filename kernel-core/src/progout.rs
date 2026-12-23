//! What a console-started program writes, held without allocating (ADR-204).
//!
//! `SYS_WRITE_CONSOLE` is served on the trap path, where nothing may allocate (ADR-086) and nothing
//! may be lost without saying so. The sink keeps the first [`CAPACITY`] bytes a run writes and
//! COUNTS the rest; the console shows what was kept and says how much was not.

use crate::spine::{CapEngine, CapToken, Constraints, Decision, Scope, Target};
use crate::usermem::UserSlice;

/// Bytes one run may leave for the console.
pub const CAPACITY: usize = 256;

/// A page, as every target maps them.
const PAGE: u64 = 4096;

/// The authority a console `run` hands its program (ADR-204): one `console.output` capability,
/// minted when the run starts and gone when it ends. The chain is the operator's `run` (itself
/// authorized as `system.schedule`) -> this grant -> `SYS_WRITE_CONSOLE`; a task started any other
/// way holds no grant and is refused by the same evaluation every syscall effect goes through.
pub struct Grant {
    engine: CapEngine,
    tokens: [CapToken; 6],
}

/// The action `SYS_WRITE_CONSOLE` is authorized as.
pub const ACTION: &str = "console.output";
/// The action `SYS_FS_READ` is authorized as (ADR-207).
pub const FS_READ: &str = "fs.read";
/// The action `SYS_FS_WRITE` is authorized as (ADR-286).
pub const FS_WRITE: &str = "fs.write";
/// The action `SYS_FS_LIST` is authorized as (ADR-292).
pub const FS_LIST: &str = "fs.inspect";
/// The action the network calls are authorized as (ADR-301, ADR-309). Where a run may connect is
/// decided by the console, from what the operator typed.
pub const NET_CONNECT: &str = "net.connect";
/// The action `SYS_PRESENT` is authorized as (ADR-215).
pub const PRESENT: &str = "window.present";

impl Grant {
    pub fn new(secret: u64) -> Self {
        let mut engine = CapEngine::new(secret, 0);
        let output = engine.mint("program:run", ACTION, Scope::All, Constraints::none());
        let read = engine.mint("program:run", FS_READ, Scope::All, Constraints::none());
        let write = engine.mint("program:run", FS_WRITE, Scope::All, Constraints::none());
        let list = engine.mint("program:run", FS_LIST, Scope::All, Constraints::none());
        let present = engine.mint("program:run", PRESENT, Scope::All, Constraints::none());
        let net = engine.mint("program:run", NET_CONNECT, Scope::All, Constraints::none());
        Grant {
            engine,
            tokens: [output, read, write, list, present, net],
        }
    }

    /// Whether this run's program may perform `action`.
    pub fn allows(&self, action: &str) -> bool {
        self.engine
            .evaluate(action, &Target::default(), &self.tokens)
            == Decision::Allow
    }
}

/// Which page a name lies in (ADR-211): a program may pass one from its first code page, its
/// stack, or one of its data pages (ADR-214: the index counts from the first), and the run loop
/// views exactly that page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamePage {
    Code,
    Stack,
    Data(usize),
}

/// A `SYS_FS_READ` the trap handler admitted (ADR-207), for the run loop to serve once the program
/// is off the CPU: the loop is back in the console's address space with the namespace in reach,
/// and it reads and writes the program's pages through their physical frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadRequest {
    /// Offset of the name in the page `name_page` names.
    pub name_off: usize,
    pub name_len: usize,
    /// The name lies in the stack page (else in the code page).
    pub name_page: NamePage,
    /// Offset of the buffer in the page `buf_in_data` names.
    pub buf_off: usize,
    pub buf_len: usize,
    /// The buffer lies in a data page (ADR-210), else in the stack page.
    pub buf_in_data: bool,
    /// Which data page, counting from the first (ADR-214); 0 when the buffer is on the stack.
    pub buf_data_page: usize,
}

/// The data page `[addr, addr + len)` lies wholly inside, and its index, when the program's data
/// pages run from `first` to `top` (ADR-214). A range that crosses from one page into the next is
/// in none: the run loop serves through physical frames, which are not adjacent.
fn data_page_of(addr: u64, len: usize, first: u64, top: u64) -> Option<(usize, u64)> {
    let index = addr.checked_sub(first)? / PAGE;
    let page = first + index * PAGE;
    // Saturating: a program chooses `addr`, and one near the top of the space must be refused.
    UserSlice::validate(addr, len, page, page.saturating_add(PAGE).min(top)).ok()?;
    Some((index as usize, page))
}

/// The page of the program's an object name lies wholly inside, and its offset there. At most
/// [`crate::fs::MAX_NAME`] bytes. A name in the code segment must lie in its FIRST page: requests
/// are served through physical frames, and the run loop views that one (ADR-211); later code pages
/// hold instructions, not names a program would pass.
fn place_name(name: u64, len: usize, w: Window) -> Option<(NamePage, usize)> {
    if len == 0 || len > crate::fs::MAX_NAME {
        return None;
    }
    let (page, at) = if UserSlice::validate(name, len, w.code_va, w.code_va + PAGE).is_ok() {
        (NamePage::Code, w.code_va)
    } else if UserSlice::validate(name, len, w.stack_va, w.stack_top).is_ok() {
        (NamePage::Stack, w.stack_va)
    } else {
        let (i, at) = data_page_of(name, len, w.stack_top, w.data_top)?;
        (NamePage::Data(i), at)
    };
    Some((page, (name - at) as usize))
}

/// Where a buffer the kernel writes into lies: whether in a data page, which one, and the offset
/// there. The stack page or ONE data page - never the read+execute code page, where a write
/// through its frame would rewrite the program's own text.
fn place_buf(buf: u64, len: usize, w: Window) -> Option<(bool, usize, usize)> {
    let (in_data, page, at) = match data_page_of(buf, len, w.stack_top, w.data_top) {
        Some((i, at)) => (true, i, at),
        None => {
            UserSlice::validate(buf, len, w.stack_va, w.stack_top).ok()?;
            (false, 0, w.stack_va)
        }
    };
    Some((in_data, page, (buf - at) as usize))
}

/// Admit `SYS_FS_READ(name, name_len, buf, buf_len)` or refuse it (`None`), touching no memory.
/// The name must lie inside ONE of the program's two pages (served through physical frames, which
/// are not adjacent, a straddling name would have to be stitched: refused) and be at most
/// [`crate::fs::MAX_NAME`] bytes; the buffer must lie inside the STACK page only - written through
/// its frame, a buffer in the read+execute code page would rewrite the program's text.
pub fn admit_read(
    grant: Option<&Grant>,
    name: u64,
    name_len: u64,
    buf: u64,
    buf_len: u64,
    w: Window,
) -> Option<ReadRequest> {
    if !grant.is_some_and(|g| g.allows(FS_READ)) {
        return None;
    }
    let name_len = usize::try_from(name_len).ok()?;
    let buf_len = usize::try_from(buf_len).ok()?;
    let (name_page, name_off) = place_name(name, name_len, w)?;
    let (buf_in_data, buf_data_page, buf_off) = place_buf(buf, buf_len, w)?;
    Some(ReadRequest {
        name_off,
        name_len,
        name_page,
        buf_off,
        buf_len,
        buf_in_data,
        buf_data_page,
    })
}

/// Admit `SYS_FS_LIST(after, after_len, buf, buf_len)` (ADR-292) or refuse it (`None`), touching no
/// memory. `after` is the name the walk last saw, taken as a read takes a name; `after_len` 0
/// starts the walk and the pointer is not looked at. The buffer is placed as a read's is and must
/// hold the longest name, so a name is never cut.
pub fn admit_list(
    grant: Option<&Grant>,
    after: u64,
    after_len: u64,
    buf: u64,
    buf_len: u64,
    w: Window,
) -> Option<ReadRequest> {
    if !grant.is_some_and(|g| g.allows(FS_LIST)) {
        return None;
    }
    let name_len = usize::try_from(after_len).ok()?;
    let buf_len = usize::try_from(buf_len)
        .ok()
        .filter(|&n| n >= crate::fs::MAX_NAME)?;
    let (name_page, name_off) = match name_len {
        0 => (NamePage::Code, 0),
        _ => place_name(after, name_len, w)?,
    };
    let (buf_in_data, buf_data_page, buf_off) = place_buf(buf, buf_len, w)?;
    Some(ReadRequest {
        name_off,
        name_len,
        name_page,
        buf_off,
        buf_len,
        buf_in_data,
        buf_data_page,
    })
}

/// Serve an admitted list (ADR-292): the next name after the one passed goes into the buffer. The
/// result is `object length << 32 | name length`, 0 at the end of the walk, or `u64::MAX` when
/// refused. The name passed is copied out first: it may be the same bytes as the buffer.
pub fn serve_list(
    req: &ReadRequest,
    services: &mut dyn ProgramServices,
    code_page: &[u8],
    stack_page: &mut [u8],
    data_pages: &mut [&mut [u8]],
) -> u64 {
    let mut after = [0u8; crate::fs::MAX_NAME];
    let at = (req.name_page, req.name_off, req.name_len);
    let Some(after) = copy_name(at, code_page, stack_page, data_pages, &mut after) else {
        return u64::MAX;
    };
    let mut name = [0u8; crate::fs::MAX_NAME];
    let (len, size) = match services.next_object(after, &mut name) {
        Ok(Some(found)) => found,
        Ok(None) => return 0,
        Err(_) => return u64::MAX,
    };
    let target: &mut [u8] = if req.buf_in_data {
        match data_pages.get_mut(req.buf_data_page) {
            Some(p) => p,
            None => return u64::MAX,
        }
    } else {
        stack_page
    };
    let Some(buf) = target.get_mut(req.buf_off..req.buf_off + len) else {
        return u64::MAX;
    };
    buf.copy_from_slice(&name[..len]);
    (size.min(u64::from(u32::MAX)) << 32) | len as u64
}

/// Copy a placed name out of the program's page; `None` when it is not UTF-8.
fn copy_name<'n>(
    (page, off, len): (NamePage, usize, usize),
    code_page: &[u8],
    stack_page: &[u8],
    data_pages: &[impl AsRef<[u8]>],
    name: &'n mut [u8; crate::fs::MAX_NAME],
) -> Option<&'n str> {
    let src = match page {
        NamePage::Code => code_page,
        NamePage::Stack => stack_page,
        NamePage::Data(i) => data_pages.get(i)?.as_ref(),
    };
    let name = name.get_mut(..len)?;
    name.copy_from_slice(src.get(off..off + len)?);
    core::str::from_utf8(name).ok()
}

/// Serve an admitted read (ADR-207) over the program's two pages as the run loop sees them - its
/// code page and its stack page, each viewed through its physical frame. The name is copied out
/// first (it may lie in the stack page, which is also where the object lands). Returns the object's
/// full length, or `u64::MAX` when the name is not UTF-8 or the namespace refuses it.
pub fn serve_read(
    req: &ReadRequest,
    services: &mut dyn ProgramServices,
    code_page: &[u8],
    stack_page: &mut [u8],
    data_pages: &mut [&mut [u8]],
) -> u64 {
    let mut name = [0u8; crate::fs::MAX_NAME];
    let at = (req.name_page, req.name_off, req.name_len);
    let Some(name) = copy_name(at, code_page, stack_page, data_pages, &mut name) else {
        return u64::MAX;
    };
    let target: &mut [u8] = if req.buf_in_data {
        match data_pages.get_mut(req.buf_data_page) {
            Some(p) => p,
            None => return u64::MAX,
        }
    } else {
        stack_page
    };
    let Some(buf) = target.get_mut(req.buf_off..req.buf_off + req.buf_len) else {
        return u64::MAX;
    };
    match services.read_object(name, buf) {
        Ok(len) => len as u64,
        Err(_) => u64::MAX,
    }
}

/// The most bytes one `SYS_FS_WRITE` may carry (ADR-286). The namespace replaces an object in one
/// journal transaction that holds its old blocks and its new ones, so an object written at this
/// size can always be written again at it.
pub const MAX_WRITE: usize = 64 * 1024;
const _: () = assert!(2 * MAX_WRITE / PAGE as usize + 2 <= crate::storage::MAX_ENTRIES);

/// A `SYS_FS_WRITE` the trap handler admitted (ADR-286), served like a [`ReadRequest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteRequest {
    pub name_page: NamePage,
    pub name_off: usize,
    pub name_len: usize,
    /// The bytes lie in the data pages, else in the stack page.
    pub in_data: bool,
    /// Their offset from the first data page, or in the stack page.
    pub off: usize,
    pub len: usize,
}

/// Admit `SYS_FS_WRITE(name, name_len, buf, len)` or refuse it (`None`), touching no memory: the
/// name as [`admit_read`] takes one, and at most [`MAX_WRITE`] bytes lying wholly in the stack
/// page or wholly in the data pages, which they may cross.
pub fn admit_write(
    grant: Option<&Grant>,
    name: u64,
    name_len: u64,
    buf: u64,
    len: u64,
    w: Window,
) -> Option<WriteRequest> {
    if !grant.is_some_and(|g| g.allows(FS_WRITE)) {
        return None;
    }
    let name_len = usize::try_from(name_len).ok()?;
    let len = usize::try_from(len).ok().filter(|&n| n <= MAX_WRITE)?;
    let (name_page, name_off) = place_name(name, name_len, w)?;
    let in_data = UserSlice::validate(buf, len, w.stack_top, w.data_top).is_ok();
    if !in_data {
        UserSlice::validate(buf, len, w.stack_va, w.stack_top).ok()?;
    }
    let first = if in_data { w.stack_top } else { w.stack_va };
    Some(WriteRequest {
        name_page,
        name_off,
        name_len,
        in_data,
        off: buf.checked_sub(first)? as usize,
        len,
    })
}

/// Serve an admitted write (ADR-286). The bytes are gathered first and the object replaced in one
/// transaction, so it holds the old contents or all of the new. Returns the bytes written, or
/// `u64::MAX` when refused.
pub fn serve_object_write(
    req: &WriteRequest,
    services: &mut dyn ProgramServices,
    code_page: &[u8],
    stack_page: &[u8],
    data_pages: &[impl AsRef<[u8]>],
) -> u64 {
    let mut name = [0u8; crate::fs::MAX_NAME];
    let at = (req.name_page, req.name_off, req.name_len);
    let Some(name) = copy_name(at, code_page, stack_page, data_pages, &mut name) else {
        return u64::MAX;
    };
    let mut bytes = alloc::vec::Vec::new();
    if bytes.try_reserve_exact(req.len).is_err() {
        return u64::MAX;
    }
    bytes.resize(req.len, 0);
    let gathered = if req.in_data {
        gather(req.off, data_pages, &mut bytes)
    } else {
        gather(req.off, &[stack_page], &mut bytes)
    };
    if gathered && services.write_object(name, &bytes) {
        req.len as u64
    } else {
        u64::MAX
    }
}

/// A network call a trap handler admitted (ADR-301).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetRequest {
    Connect(crate::progsock::Destination),
    /// Serve a port (ADR-309).
    Listen(u16),
    Accept,
    Send(NetBuf),
    Recv(NetBuf),
    /// One datagram out or in (ADR-327).
    UdpSend(NetBuf),
    UdpRecv(NetBuf),
    /// A datagram call with a length out of bounds: answered by name, nothing touched.
    BadLength,
}

/// A buffer in the stack page or in one data page, as [`place_buf`] places it: a network call's,
/// or the one input is read into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetBuf {
    pub in_data: bool,
    pub data_page: usize,
    pub off: usize,
    pub len: usize,
}

/// Admit a network call or refuse it (`None`), touching no memory. A buffer holds 1 to
/// [`crate::progsock::IO_MAX`] bytes of the stack page or of one data page, never the code page.
pub fn admit_net(num: u64, grant: Option<&Grant>, a: u64, b: u64, w: Window) -> Option<NetRequest> {
    if !grant.is_some_and(|g| g.allows(NET_CONNECT)) {
        return None;
    }
    if num == crate::syscall::SYS_NET_CONNECT {
        let ip = u32::try_from(a).ok()?.to_be_bytes();
        let port = u16::try_from(b).ok().filter(|&p| p != 0)?;
        return Some(NetRequest::Connect(crate::progsock::Destination {
            ip,
            port,
        }));
    }
    if num == crate::syscall::SYS_NET_LISTEN {
        let port = u16::try_from(a).ok().filter(|&p| p != 0)?;
        return Some(NetRequest::Listen(port));
    }
    if num == crate::syscall::SYS_NET_ACCEPT {
        return Some(NetRequest::Accept);
    }
    let len = usize::try_from(b)
        .ok()
        .filter(|n| (1..=crate::progsock::IO_MAX).contains(n));
    let Some(len) = len else {
        let udp = [crate::syscall::SYS_UDP_SEND, crate::syscall::SYS_UDP_RECV].contains(&num);
        return udp.then_some(NetRequest::BadLength);
    };
    let (in_data, data_page, off) = place_buf(a, len, w)?;
    let buf = NetBuf {
        in_data,
        data_page,
        off,
        len,
    };
    match num {
        crate::syscall::SYS_NET_SEND => Some(NetRequest::Send(buf)),
        crate::syscall::SYS_NET_RECV => Some(NetRequest::Recv(buf)),
        crate::syscall::SYS_UDP_SEND => Some(NetRequest::UdpSend(buf)),
        crate::syscall::SYS_UDP_RECV => Some(NetRequest::UdpRecv(buf)),
        _ => None,
    }
}

/// Serve an admitted network call: what the program finds in its result register.
pub fn serve_net(
    req: &NetRequest,
    services: &mut dyn ProgramServices,
    stack_page: &mut [u8],
    data_pages: &mut [&mut [u8]],
) -> u64 {
    let (b, send) = match req {
        NetRequest::Connect(to) => return services.net_connect(*to),
        NetRequest::Listen(port) => return services.net_listen(*port),
        NetRequest::Accept => return services.net_accept(),
        NetRequest::BadLength => return crate::progsock::BAD_LENGTH,
        NetRequest::UdpSend(b) => {
            return buf_page(b, stack_page, data_pages)
                .map_or(u64::MAX, |bytes| services.udp_send(bytes))
        }
        NetRequest::UdpRecv(b) => {
            return buf_page(b, stack_page, data_pages)
                .map_or(u64::MAX, |bytes| services.udp_recv(bytes))
        }
        NetRequest::Send(b) => (b, true),
        NetRequest::Recv(b) => (b, false),
    };
    match buf_page(b, stack_page, data_pages) {
        Some(bytes) if send => services.net_send(bytes),
        Some(bytes) => services.net_recv(bytes),
        None => u64::MAX,
    }
}

/// The bytes of the program's page a placed buffer names.
fn buf_page<'p>(
    b: &NetBuf,
    stack_page: &'p mut [u8],
    data_pages: &'p mut [&mut [u8]],
) -> Option<&'p mut [u8]> {
    let page: &mut [u8] = if b.in_data {
        data_pages.get_mut(b.data_page)?
    } else {
        stack_page
    };
    page.get_mut(b.off..b.off + b.len)
}

/// Admit `SYS_READ_INPUT(buf, len)` (ADR-314) or refuse it, touching no memory: a buffer of the
/// stack page or of one data page, as a read takes one.
pub fn admit_input(grant: Option<&Grant>, buf: u64, len: u64, w: Window) -> Option<NetBuf> {
    if !grant.is_some_and(|g| g.allows(FS_READ)) {
        return None;
    }
    let len = usize::try_from(len).ok().filter(|&n| n > 0)?;
    let (in_data, data_page, off) = place_buf(buf, len, w)?;
    Some(NetBuf {
        in_data,
        data_page,
        off,
        len,
    })
}

/// Whether a served request told its program to wait (ADR-301): the run loop then puts it to sleep.
pub fn must_wait(req: &FsRequest, result: u64) -> bool {
    matches!(req, FsRequest::Net(_)) && result == crate::progsock::AGAIN
}

/// A namespace or network request a trap handler admitted, for the run loop to serve once the
/// program is off the CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsRequest {
    Read(ReadRequest),
    Write(WriteRequest),
    List(ReadRequest),
    Net(NetRequest),
    Input(NetBuf),
}

/// Admit namespace or network syscall `num` with its four arguments: [`admit_read`],
/// [`admit_write`], [`admit_list`] or [`admit_net`] by number; any other number is refused.
pub fn admit_fs(num: u64, grant: Option<&Grant>, args: [u64; 4], w: Window) -> Option<FsRequest> {
    let [name, name_len, buf, len] = args;
    match num {
        crate::syscall::SYS_FS_READ => {
            admit_read(grant, name, name_len, buf, len, w).map(FsRequest::Read)
        }
        crate::syscall::SYS_FS_WRITE => {
            admit_write(grant, name, name_len, buf, len, w).map(FsRequest::Write)
        }
        crate::syscall::SYS_FS_LIST => {
            admit_list(grant, name, name_len, buf, len, w).map(FsRequest::List)
        }
        crate::syscall::SYS_NET_CONNECT
        | crate::syscall::SYS_NET_SEND
        | crate::syscall::SYS_NET_RECV
        | crate::syscall::SYS_NET_LISTEN
        | crate::syscall::SYS_NET_ACCEPT
        | crate::syscall::SYS_UDP_SEND
        | crate::syscall::SYS_UDP_RECV => {
            admit_net(num, grant, name, name_len, w).map(FsRequest::Net)
        }
        crate::syscall::SYS_READ_INPUT => {
            admit_input(grant, name, name_len, w).map(FsRequest::Input)
        }
        _ => None,
    }
}

/// Serve what [`admit_fs`] admitted: what the program finds in its result register.
pub fn serve_fs(
    req: &FsRequest,
    services: &mut dyn ProgramServices,
    code_page: &[u8],
    stack_page: &mut [u8],
    data_pages: &mut [&mut [u8]],
) -> u64 {
    match req {
        FsRequest::Read(r) => serve_read(r, services, code_page, stack_page, data_pages),
        FsRequest::Write(w) => serve_object_write(w, services, code_page, stack_page, data_pages),
        FsRequest::List(l) => serve_list(l, services, code_page, stack_page, data_pages),
        FsRequest::Net(n) => serve_net(n, services, stack_page, data_pages),
        FsRequest::Input(b) => match buf_page(b, stack_page, data_pages) {
            Some(out) => services.read_input(out),
            None => u64::MAX,
        },
    }
}

/// A `SYS_PRESENT` the trap handler admitted (ADR-215), for the run loop to serve once the program
/// is off the CPU: the bitmap's offset from the first data page, its packed length, and its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresentRequest {
    pub data_off: usize,
    pub len: usize,
    pub width: u32,
    pub height: u32,
    /// One byte per pixel, RGB332 (ADR-218), else one bit per pixel.
    pub colour: bool,
}

/// Set in `SYS_PRESENT`'s width argument: the frame is RGB332, one byte per pixel (ADR-218).
pub const PRESENT_RGB332: u64 = 1 << 32;

impl PresentRequest {
    /// The frame as the window policy takes it.
    pub fn spec(&self) -> crate::appwin::FrameSpec {
        crate::appwin::FrameSpec {
            width: self.width,
            height: self.height,
            colour: self.colour,
        }
    }
}

/// Admit `SYS_PRESENT(buf, width, height)` or refuse it (`None`), touching no memory: the program
/// must hold the grant, the size must be inside [`crate::appwin::MAX_W`] x
/// [`crate::appwin::MAX_H`], and the whole packed bitmap must lie in the program's data pages -
/// the only pages that hold a buffer that size, and the ones the run loop gathers it from.
pub fn admit_present(
    grant: Option<&Grant>,
    buf: u64,
    width: u64,
    height: u64,
    w: Window,
) -> Option<PresentRequest> {
    if !grant.is_some_and(|g| g.allows(PRESENT)) {
        return None;
    }
    let colour = width & PRESENT_RGB332 != 0;
    let width = width & !PRESENT_RGB332;
    let (width, height) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    if width == 0 || height == 0 || width > crate::appwin::MAX_W || height > crate::appwin::MAX_H {
        return None;
    }
    let len = crate::appwin::FrameSpec {
        width,
        height,
        colour,
    }
    .len();
    UserSlice::validate(buf, len, w.stack_top, w.data_top).ok()?;
    Some(PresentRequest {
        data_off: (buf - w.stack_top) as usize,
        len,
        width,
        height,
        colour,
    })
}

/// Admit `SYS_POLL_INPUT` (ADR-216): the input is the window's, so the same grant that lets a
/// program present to it lets it read what was typed there.
pub fn admit_poll(grant: Option<&Grant>) -> bool {
    grant.is_some_and(|g| g.allows(PRESENT))
}

/// The most writable pages a program may hold above its stack, declared by its image and grown by
/// `SYS_BRK` together (ADR-230): 256 KiB.
pub const DATA_CEILING_PAGES: usize = 64;

/// What a `SYS_BRK(top)` asks for (ADR-230).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Brk {
    /// Nothing to map: answer with the current top. A query (`top == 0`) or a top at or below it;
    /// writable memory never shrinks while a program runs.
    Now(u64),
    /// Map this many zeroed pages above the current top, then answer with the new top.
    Grow(usize),
}

/// Admit `SYS_BRK(top)` or refuse it (`None`): a top past [`DATA_CEILING_PAGES`] above the stack.
/// The new top is `top` rounded up to a page, so the window stays exactly the mapping.
pub fn admit_brk(w: Window, top: u64) -> Option<Brk> {
    if top <= w.data_top {
        return Some(Brk::Now(w.data_top));
    }
    if top > w.stack_top + DATA_CEILING_PAGES as u64 * PAGE {
        return None;
    }
    Some(Brk::Grow((top - w.data_top).div_ceil(PAGE) as usize))
}

/// Copy an admitted present's bitmap out of the program's data pages, which the run loop views one
/// physical frame at a time, into `out` (exactly `req.len` bytes). `false` when a page it needs was
/// not handed over.
pub fn gather_present(req: &PresentRequest, data_pages: &[&[u8]], out: &mut [u8]) -> bool {
    if out.len() != req.len {
        return false;
    }
    gather(req.data_off, data_pages, out)
}

/// Fill `out` from byte `at` of `pages` taken end to end; `false` when they end first.
fn gather(mut at: usize, pages: &[impl AsRef<[u8]>], out: &mut [u8]) -> bool {
    let mut done = 0;
    while done < out.len() {
        let (page, off) = (at / PAGE as usize, at % PAGE as usize);
        let Some(src) = pages.get(page) else {
            return false;
        };
        let n = (PAGE as usize - off).min(out.len() - done);
        let Some(bytes) = src.as_ref().get(off..off + n) else {
            return false;
        };
        out[done..done + n].copy_from_slice(bytes);
        done += n;
        at += n;
    }
    true
}

/// What a program may ask of the namespace that started it (ADR-207).
pub trait ProgramServices {
    /// Copy object `name` into `out`; the object's full length, or why not.
    fn read_object(&mut self, name: &str, out: &mut [u8]) -> Result<usize, crate::fs::FsError>;
    /// Replace object `name` with `bytes`, whole (ADR-286); `false` when it may not or cannot be.
    fn write_object(&mut self, _name: &str, _bytes: &[u8]) -> bool {
        false
    }
    /// Replace object `name` for a background job holding `writes` (ADR-300); refused by default.
    fn write_for(&mut self, _writes: &mut JobWrites, _name: &str, _bytes: &[u8]) -> bool {
        false
    }
    /// The first name after `after` in byte order (ADR-292), copied into `name`: its length and the
    /// object's, `None` when there is no later one, `Err` when the walk is refused. An object that
    /// stays for a whole walk is seen exactly once, and none twice, whatever else changes.
    fn next_object(
        &mut self,
        _after: &str,
        _name: &mut [u8; crate::fs::MAX_NAME],
    ) -> Result<Option<(usize, u64)>, crate::fs::FsError> {
        Err(crate::fs::FsError::NotFound)
    }
    /// The network calls (ADR-301, ADR-309), refused unless the run was handed a destination or a
    /// port.
    fn net_connect(&mut self, _to: crate::progsock::Destination) -> u64 {
        u64::MAX
    }
    fn net_listen(&mut self, _port: u16) -> u64 {
        u64::MAX
    }
    fn net_accept(&mut self) -> u64 {
        u64::MAX
    }
    fn net_send(&mut self, _bytes: &[u8]) -> u64 {
        u64::MAX
    }
    fn net_recv(&mut self, _out: &mut [u8]) -> u64 {
        u64::MAX
    }
    /// One datagram to, or from, the destination the run was handed (ADR-327).
    fn udp_send(&mut self, _bytes: &[u8]) -> u64 {
        u64::MAX
    }
    fn udp_recv(&mut self, _out: &mut [u8]) -> u64 {
        u64::MAX
    }
    /// The next of the run's input into `out` (ADR-314): the bytes copied, 0 at the end, refused
    /// when the run was handed none.
    fn read_input(&mut self, _out: &mut [u8]) -> u64 {
        u64::MAX
    }
}

/// What `start` hands a background job to write with (ADR-300), held in the job's table entry so
/// it ends with the job. Everything is kept by value: the line that started it is gone by the time
/// the job writes.
#[derive(Clone, Copy, Debug)]
pub struct JobWrites {
    named: [u8; crate::elf::MAX_ARGS],
    len: usize,
    /// Who started it; `None` on a machine nobody was logged in to.
    pub user: Option<crate::jobs::JobName>,
    pub role: crate::login::Role,
    /// Objects written so far, over the job's whole life.
    pub wrote: u32,
}

impl JobWrites {
    /// `None` when there is nothing to hand out: no words, or more than a program is ever given.
    pub fn new(named: &str, user: Option<&str>, role: crate::login::Role) -> Option<Self> {
        let mut bytes = [0u8; crate::elf::MAX_ARGS];
        bytes
            .get_mut(..named.len())?
            .copy_from_slice(named.as_bytes());
        (!named.trim().is_empty()).then_some(JobWrites {
            named: bytes,
            len: named.len(),
            user: user.map(crate::jobs::JobName::new),
            role,
            wrote: 0,
        })
    }

    /// The command line's words: the objects it may write.
    pub fn named(&self) -> &str {
        core::str::from_utf8(&self.named[..self.len]).unwrap_or("")
    }
}

/// One background job's turn (ADR-300): the console's services, with writes made under what THIS
/// job was handed. A job handed nothing writes nothing.
pub struct JobTurn<'a> {
    pub services: &'a mut dyn ProgramServices,
    pub writes: Option<&'a mut JobWrites>,
}

impl ProgramServices for JobTurn<'_> {
    fn read_object(&mut self, name: &str, out: &mut [u8]) -> Result<usize, crate::fs::FsError> {
        self.services.read_object(name, out)
    }
    fn write_object(&mut self, name: &str, bytes: &[u8]) -> bool {
        match self.writes.as_deref_mut() {
            Some(w) => self.services.write_for(w, name, bytes),
            None => false,
        }
    }
    fn next_object(
        &mut self,
        after: &str,
        name: &mut [u8; crate::fs::MAX_NAME],
    ) -> Result<Option<(usize, u64)>, crate::fs::FsError> {
        self.services.next_object(after, name)
    }
}

/// A mounted namespace, as a running program may read it (ADR-207): the console hands its own, the
/// boot suite a scratch one. Reads do not allocate.
pub struct FsServices<'a, D: crate::storage::BlockDevice> {
    pub fs: &'a crate::fs::Filesystem,
    pub dev: &'a D,
}

impl<D: crate::storage::BlockDevice> ProgramServices for FsServices<'_, D> {
    fn read_object(&mut self, name: &str, out: &mut [u8]) -> Result<usize, crate::fs::FsError> {
        // The shell refuses a typed private name; a program can carry one inside it. Absent, not
        // refused: the answer does not say the record is there.
        if crate::login::is_private(name) {
            return Err(crate::fs::FsError::NotFound);
        }
        self.fs.read_into(self.dev, name, out)
    }

    fn next_object(
        &mut self,
        after: &str,
        name: &mut [u8; crate::fs::MAX_NAME],
    ) -> Result<Option<(usize, u64)>, crate::fs::FsError> {
        let mut next: Option<(usize, u64)> = None;
        self.fs.for_each(self.dev, |n, _, size| {
            if !crate::login::is_private(n)
                && n > after
                && next.is_none_or(|(len, _)| n.as_bytes() < &name[..len])
            {
                name[..n.len()].copy_from_slice(n.as_bytes());
                next = Some((n.len(), size as u64));
            }
        })?;
        Ok(next)
    }
}

/// A run with no namespace at all: every read is refused.
pub struct NoServices;

impl ProgramServices for NoServices {
    fn read_object(&mut self, _: &str, _: &mut [u8]) -> Result<usize, crate::fs::FsError> {
        Err(crate::fs::FsError::NotFound)
    }
}

/// Serve one `SYS_WRITE_CONSOLE(addr, len)`: refuse without a grant, refuse a range outside the
/// program's window `[user_start, user_end)` (which, on every target, is exactly its two mapped
/// pages), otherwise hand the range to `read` - the target's copy, in the task's address space -
/// and keep what fits. Returns the bytes kept, or `u64::MAX` when refused; nothing is appended on a
/// refusal.
/// The pages a program has (ADR-210, ADR-211): its code pages, then its stack page, then its data
/// page. `data_top` is the end of the
/// data page when the program declared one, else the stack top - a program without a data segment
/// has no third page and no address there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub code_va: u64,
    pub stack_va: u64,
    pub stack_top: u64,
    pub data_top: u64,
}

impl Window {
    /// The whole span a program may name: its code page through its last mapped page.
    pub fn end(self) -> u64 {
        self.data_top
    }
}

pub fn serve_write<'a>(
    grant: Option<&Grant>,
    sink: &mut OutputSink,
    addr: u64,
    len: u64,
    user_start: u64,
    user_end: u64,
    read: impl FnOnce(UserSlice) -> &'a [u8],
) -> u64 {
    if !grant.is_some_and(|g| g.allows(ACTION)) {
        return u64::MAX;
    }
    let Ok(len) = usize::try_from(len) else {
        return u64::MAX;
    };
    match UserSlice::validate(addr, len, user_start, user_end) {
        Ok(range) => sink.append(read(range)) as u64,
        Err(_) => u64::MAX,
    }
}

/// One run's output: the bytes kept and the number refused for want of room.
pub struct OutputSink {
    buf: [u8; CAPACITY],
    len: usize,
    dropped: u64,
}

impl OutputSink {
    pub const fn new() -> Self {
        OutputSink {
            buf: [0; CAPACITY],
            len: 0,
            dropped: 0,
        }
    }

    /// Empty the sink for the next run.
    pub fn reset(&mut self) {
        self.len = 0;
        self.dropped = 0;
    }

    /// Keep as much of `bytes` as fits; count the rest. Returns the bytes kept.
    pub fn append(&mut self, bytes: &[u8]) -> usize {
        let room = CAPACITY - self.len;
        let kept = bytes.len().min(room);
        self.buf[self.len..self.len + kept].copy_from_slice(&bytes[..kept]);
        self.len += kept;
        self.dropped += (bytes.len() - kept) as u64;
        kept
    }

    /// The bytes kept, in order.
    pub fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Bytes refused because the sink was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

impl Default for OutputSink {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static PAGE: [u8; 64] = [b'a'; 64];

    /// The machine's private records do not exist for a program, whatever name it carries.
    #[test]
    fn a_program_cannot_read_the_account_or_ownership_record() {
        use crate::fs::{Filesystem, FsError, FILE_DATA_START};
        let mut dev = crate::storage::MemBlockDevice::new(FILE_DATA_START + 16);
        Filesystem::format(&mut dev).unwrap();
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        for name in [crate::login::RECORD, crate::login::OWNERS, "plan"] {
            fs.create(&mut dev, name, b"secret").unwrap();
        }
        let mut services = FsServices { fs: &fs, dev: &dev };
        let mut buf = [0u8; 8];
        for name in [crate::login::RECORD, crate::login::OWNERS] {
            assert_eq!(services.read_object(name, &mut buf), Err(FsError::NotFound));
        }
        assert_eq!(buf, [0; 8]);
        assert_eq!(services.read_object("plan", &mut buf), Ok(6));
    }

    /// A program's three pages: code at 0x1000, stack at 0x2000, data at 0x3000.
    const W: Window = Window {
        code_va: 0x1000,
        stack_va: 0x2000,
        stack_top: 0x3000,
        data_top: 0x4000,
    };
    /// A program with two code pages: its stack sits after them.
    const W_BIG: Window = Window {
        stack_va: 0x3000,
        stack_top: 0x4000,
        data_top: 0x5000,
        ..W
    };
    /// The same program without a data segment: its last page is its stack.
    const W_NODATA: Window = Window {
        data_top: 0x3000,
        ..W
    };

    /// A program with three data pages (ADR-214): they run from the stack top to 0x6000.
    const W_DATA3: Window = Window {
        data_top: 0x6000,
        ..W
    };

    #[test]
    fn brk_grows_by_whole_pages_up_to_the_ceiling_and_never_shrinks() {
        let ceiling = W.stack_top + DATA_CEILING_PAGES as u64 * 4096;
        // A query, and a top at or below the current one, map nothing.
        assert_eq!(admit_brk(W, 0), Some(Brk::Now(0x4000)));
        assert_eq!(admit_brk(W, 0x3800), Some(Brk::Now(0x4000)));
        assert_eq!(admit_brk(W_NODATA, 0x3000), Some(Brk::Now(0x3000)));
        // One byte past the top is a whole page; a program with no data grows from its stack top.
        assert_eq!(admit_brk(W, 0x4001), Some(Brk::Grow(1)));
        assert_eq!(admit_brk(W_DATA3, 0x6000 + 8 * 4096), Some(Brk::Grow(8)));
        assert_eq!(admit_brk(W_NODATA, 0x3001), Some(Brk::Grow(1)));
        // The ceiling counts the image's pages too: exactly at it is admitted, a byte past is not.
        assert_eq!(
            admit_brk(W, ceiling),
            Some(Brk::Grow(DATA_CEILING_PAGES - 1))
        );
        assert_eq!(admit_brk(W, ceiling + 1), None);
        assert_eq!(admit_brk(W, u64::MAX), None);
    }

    #[test]
    fn a_present_needs_the_grant_a_bounded_size_and_a_bitmap_in_the_data_pages() {
        let g = Grant::new(9);
        // 64 x 64 one-bit = 512 bytes, starting 0x10 before the end of the first data page.
        let req = admit_present(Some(&g), 0x3FF0, 64, 64, W_DATA3).unwrap();
        assert_eq!((req.data_off, req.len), (0xFF0, 512));
        assert_eq!(admit_present(None, 0x3FF0, 64, 64, W_DATA3), None);
        for (w, h) in [(0, 8), (8, 0), (321, 8), (8, 201), (1 << 40, 1)] {
            assert_eq!(admit_present(Some(&g), 0x3000, w, h, W_DATA3), None);
        }
        // On the stack, in code, or running past the last data page: refused.
        assert_eq!(admit_present(Some(&g), 0x2000, 8, 8, W_DATA3), None);
        assert_eq!(admit_present(Some(&g), 0x1000, 8, 8, W_DATA3), None);
        assert_eq!(admit_present(Some(&g), 0x5FF8, 8, 16, W_DATA3), None);
        // Gathered across the page boundary, byte for byte.
        let (mut d0, mut d1) = ([0u8; 4096], [0u8; 4096]);
        d0[0xFF0..]
            .iter_mut()
            .enumerate()
            .for_each(|(i, b)| *b = i as u8);
        d1[..512 - 16]
            .iter_mut()
            .enumerate()
            .for_each(|(i, b)| *b = (16 + i) as u8);
        let mut out = [0u8; 512];
        assert!(gather_present(&req, &[&d0[..], &d1[..]], &mut out));
        assert!(out.iter().enumerate().all(|(i, &b)| b == i as u8));
        // A page the loop did not hand over, or a wrong-sized buffer, gathers nothing.
        assert!(!gather_present(&req, &[&d0[..]], &mut out));
        assert!(!gather_present(&req, &[&d0[..], &d1[..]], &mut out[..511]));
        // RGB332 (ADR-218): a byte per pixel, so 64 x 64 is 4096 bytes; too big for the data
        // pages from a later start, and an unknown flag bit beside it is a width past the bound.
        let c = admit_present(Some(&g), 0x3000, PRESENT_RGB332 | 64, 64, W_DATA3).unwrap();
        assert!(c.colour && c.len == 4096 && c.spec().colour);
        assert_eq!(
            admit_present(Some(&g), 0x3001, PRESENT_RGB332 | 64, 192, W_DATA3),
            None
        );
        assert_eq!(
            admit_present(Some(&g), 0x3000, (1 << 33) | 64, 8, W_DATA3),
            None
        );
    }

    #[test]
    fn a_read_names_one_data_page_of_several_and_never_straddles_two() {
        let g = Grant::new(9);
        // Name in the third data page, buffer in the second: each is found by its own page.
        let req = admit_read(Some(&g), 0x5010, 4, 0x4100, 64, W_DATA3).unwrap();
        assert_eq!(req.name_page, NamePage::Data(2));
        assert_eq!(req.name_off, 0x10);
        assert!(req.buf_in_data && req.buf_data_page == 1 && req.buf_off == 0x100);
        // A buffer that runs from one data page into the next is refused, as is one past the top.
        assert_eq!(admit_read(Some(&g), 0x5010, 4, 0x4FF0, 0x20, W_DATA3), None);
        assert_eq!(admit_read(Some(&g), 0x5010, 4, 0x6000, 1, W_DATA3), None);
        // An address at the top of the space is refused, as a name and as a buffer.
        assert_eq!(
            admit_read(Some(&g), u64::MAX - 4, 4, 0x4100, 64, W_DATA3),
            None
        );
        assert_eq!(
            admit_read(Some(&g), 0x1080, 4, u64::MAX - 4, 4, W_DATA3),
            None
        );
        // The same buffer address is refused when the program has only one data page.
        assert_eq!(admit_read(Some(&g), 0x1080, 4, 0x4100, 64, W), None);
        // Served: the name is read from page 2 and the object lands in page 1.
        let code = [0u8; 4096];
        let mut stack = [0u8; 4096];
        let (mut d0, mut d1, mut d2) = ([0u8; 4096], [0u8; 4096], [0u8; 4096]);
        d2[0x10..0x14].copy_from_slice(b"note");
        let n = serve_read(
            &req,
            &mut One,
            &code,
            &mut stack,
            &mut [&mut d0[..], &mut d1[..], &mut d2[..]],
        );
        assert_eq!(n, 10);
        assert_eq!(&d1[0x100..0x10A], b"just words");
        assert!(d0.iter().all(|&b| b == 0));
        // A request naming a page the run loop was not handed is refused, not indexed past.
        assert_eq!(
            serve_read(&req, &mut One, &code, &mut stack, &mut [&mut d0[..]]),
            u64::MAX
        );
    }

    #[test]
    fn a_read_is_admitted_only_with_the_grant_a_one_page_name_and_a_writable_buffer() {
        let g = Grant::new(9);
        let ok = admit_read(Some(&g), 0x1080, 5, 0x2100, 64, W);
        assert_eq!(
            ok,
            Some(ReadRequest {
                name_off: 0x80,
                name_len: 5,
                name_page: NamePage::Code,
                buf_off: 0x100,
                buf_len: 64,
                buf_in_data: false,
                buf_data_page: 0,
            })
        );
        assert!(
            admit_read(Some(&g), 0x2ff0, 5, 0x2000, 16, W)
                .unwrap()
                .name_page
                == NamePage::Stack
        );
        // A name past the first code page is refused: the served read views that page only.
        assert_eq!(
            admit_read(Some(&g), 0x1000u64 + super::PAGE, 5, 0x3100, 64, W_BIG),
            None
        );
        assert!(admit_read(Some(&g), 0x1080, 5, 0x3100, 64, W_BIG).is_some());
        // The buffer may lie in the data page, and its offset is then that page's (ADR-210); a
        // program with no data page has no address there.
        let into_data = admit_read(Some(&g), 0x1080, 5, 0x3040, 16, W).unwrap();
        assert!(into_data.buf_in_data && into_data.buf_off == 0x40);
        assert_eq!(admit_read(Some(&g), 0x1080, 5, 0x3040, 16, W_NODATA), None);
        assert_eq!(admit_read(None, 0x1080, 5, 0x2100, 64, W), None, "no grant");
        assert_eq!(
            admit_read(Some(&g), 0x1ffe, 4, 0x2100, 64, W),
            None,
            "name straddles the pages"
        );
        assert_eq!(
            admit_read(Some(&g), 0x1080, 5, 0x1100, 64, W),
            None,
            "buffer in the code page"
        );
        assert_eq!(
            admit_read(Some(&g), 0x1080, 5, 0x2ff0, 64, W),
            None,
            "buffer past the stack top"
        );
        assert_eq!(
            admit_read(Some(&g), 0x1080, 0, 0x2100, 64, W),
            None,
            "empty name"
        );
        assert_eq!(
            admit_read(Some(&g), 0x1080, 41, 0x2100, 64, W),
            None,
            "name past MAX_NAME"
        );
        assert_eq!(
            admit_read(Some(&g), 0x0800, 5, 0x2100, 64, W),
            None,
            "name outside"
        );
    }

    #[test]
    fn a_write_is_admitted_only_with_the_grant_and_bytes_in_the_stack_or_data_pages() {
        let g = Grant::new(9);
        let admit = |buf, len, w| admit_write(Some(&g), 0x1080, 4, buf, len, w);
        let on_stack = admit(0x2100, 64, W).unwrap();
        assert_eq!(
            (on_stack.in_data, on_stack.off, on_stack.len),
            (false, 0x100, 64)
        );
        // Across all three data pages, to their last byte.
        let in_data = admit(0x3010, 0x2FF0, W_DATA3).unwrap();
        assert_eq!((in_data.in_data, in_data.off), (true, 0x10));
        assert_eq!(
            admit_write(None, 0x1080, 4, 0x2100, 64, W),
            None,
            "no grant"
        );
        assert_eq!(
            admit_write(Some(&g), 0x1080, 0, 0x2100, 64, W),
            None,
            "no name"
        );
        for (buf, len, why) in [
            (0x1100, 16, "bytes in the code page"),
            (0x2FF0, 0x20, "from the stack into the data"),
            (0x5FF0, 0x11, "past the data pages"),
            (0x3000, MAX_WRITE as u64 + 1, "too long"),
            (0x3000, u64::MAX, "a length that wraps"),
            (u64::MAX - 4, 8, "an address that wraps"),
            (0, 8, "null"),
        ] {
            assert_eq!(admit(buf, len, W_DATA3), None, "{why}");
        }
        // Nothing larger than the bound, even where the pages would hold it.
        let wide = Window {
            data_top: 0x3000 + 2 * MAX_WRITE as u64,
            ..W
        };
        assert!(admit(0x3000, MAX_WRITE as u64, wide).is_some());
        assert_eq!(admit(0x3000, MAX_WRITE as u64 + 1, wide), None);
    }

    #[test]
    fn a_served_write_carries_the_bytes_across_pages_or_nothing() {
        #[derive(Default)]
        struct Kept(Option<(alloc::string::String, alloc::vec::Vec<u8>)>);
        impl ProgramServices for Kept {
            fn read_object(&mut self, _: &str, _: &mut [u8]) -> Result<usize, crate::fs::FsError> {
                Err(crate::fs::FsError::NotFound)
            }
            fn write_object(&mut self, name: &str, bytes: &[u8]) -> bool {
                self.0 = Some((name.into(), bytes.into()));
                true
            }
        }
        let g = Grant::new(9);
        let num = crate::syscall::SYS_FS_WRITE;
        let req = admit_fs(num, Some(&g), [0x1080, 4, 0x3FFE, 5], W_DATA3).unwrap();
        let mut code = [0u8; 4096];
        code[0x80..0x84].copy_from_slice(b"note");
        let mut stack = [0u8; 4096];
        let (mut d0, mut d1) = ([0u8; 4096], [0u8; 4096]);
        d0[0xFFE..].copy_from_slice(b"wo");
        d1[..3].copy_from_slice(b"rds");
        let mut kept = Kept::default();
        let mut pages = [&mut d0[..], &mut d1[..]];
        assert_eq!(serve_fs(&req, &mut kept, &code, &mut stack, &mut pages), 5);
        assert_eq!(kept.0.take(), Some(("note".into(), b"words".to_vec())));
        // A page the loop did not hand over, or a name that is not UTF-8, writes nothing.
        let one = &mut [&mut d0[..]];
        assert_eq!(serve_fs(&req, &mut kept, &code, &mut stack, one), u64::MAX);
        code[0x80] = 0xFF;
        let mut pages = [&mut d0[..], &mut d1[..]];
        let r = serve_fs(&req, &mut kept, &code, &mut stack, &mut pages);
        assert_eq!((r, kept.0), (u64::MAX, None));
        // A namespace that takes no writes refuses them.
        code[0x80] = b'n';
        let r = serve_fs(&req, &mut One, &code, &mut stack, &mut pages);
        assert_eq!(r, u64::MAX);
    }

    #[test]
    fn a_walk_sees_every_object_once_across_changes_and_never_a_private_record() {
        use crate::fs::{Filesystem, FILE_DATA_START};
        let mut dev = crate::storage::MemBlockDevice::new(FILE_DATA_START + 16);
        Filesystem::format(&mut dev).unwrap();
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        for name in ["pear", crate::login::RECORD, "apple", crate::login::OWNERS] {
            fs.create(&mut dev, name, b"abc").unwrap();
        }
        let g = Grant::new(9);
        let code = [0u8; 4096];
        let mut stack = [0u8; 4096];
        // The walk passes the buffer back as the name last seen.
        let mut walk = |fs: &Filesystem, dev: &crate::storage::MemBlockDevice, len: u64| {
            let num = crate::syscall::SYS_FS_LIST;
            let req = admit_fs(num, Some(&g), [0x2100, len, 0x2100, 40], W).unwrap();
            let mut services = FsServices { fs, dev };
            let r = serve_fs(&req, &mut services, &code, &mut stack, &mut []);
            let n = (r & 0xFFFF_FFFF) as usize;
            let name = core::str::from_utf8(&stack[0x100..0x100 + n]).unwrap();
            (r >> 32, alloc::string::String::from(name))
        };
        assert_eq!(walk(&fs, &dev, 0), (3, "apple".into()));
        // The name last seen is removed and an earlier one added: neither repeats the walk.
        fs.remove(&mut dev, "apple").unwrap();
        fs.create(&mut dev, "aaa", b"x").unwrap();
        fs.create(&mut dev, "fig", b"12345").unwrap();
        assert_eq!(walk(&fs, &dev, 5), (5, "fig".into()));
        assert_eq!(walk(&fs, &dev, 3), (3, "pear".into()));
        assert_eq!(walk(&fs, &dev, 4).0, 0);
    }

    #[test]
    fn a_list_needs_the_grant_a_placed_name_and_room_for_the_longest_name() {
        let g = Grant::new(9);
        let list = |after, len, buf, buf_len| admit_list(Some(&g), after, len, buf, buf_len, W);
        // A walk's start looks at no name pointer.
        assert!(list(u64::MAX, 0, 0x2100, 40).is_some());
        assert_eq!(admit_list(None, 0, 0, 0x2100, 40, W), None, "no grant");
        for (after, len, buf, buf_len, why) in [
            (0, 0, 0x2100, 39, "too small for a name"),
            (0, 0, 0x1100, 40, "buffer in the code page"),
            (0, 0, 0x2FF0, 40, "buffer past the stack"),
            (0, 0, u64::MAX - 4, 40, "an address that wraps"),
            (0x0800, 4, 0x2100, 40, "name outside"),
            (0x1FFE, 4, 0x2100, 40, "name straddling"),
            (0x2100, 41, 0x2100, 40, "name too long"),
        ] {
            assert_eq!(list(after, len, buf, buf_len), None, "{why}");
        }
        // Another number is not taken for a read.
        assert_eq!(admit_fs(99, Some(&g), [0x1080, 4, 0x2100, 64], W), None);
        // A run with no namespace refuses the walk.
        let req = list(0, 0, 0x2100, 40).unwrap();
        let code = [0u8; 4096];
        let mut stack = [0u8; 4096];
        let r = serve_list(&req, &mut NoServices, &code, &mut stack, &mut []);
        assert_eq!(r, u64::MAX);
    }

    struct One;
    impl ProgramServices for One {
        fn read_object(&mut self, name: &str, out: &mut [u8]) -> Result<usize, crate::fs::FsError> {
            if name != "note" {
                return Err(crate::fs::FsError::NotFound);
            }
            let body = b"just words";
            let n = body.len().min(out.len());
            out[..n].copy_from_slice(&body[..n]);
            Ok(body.len())
        }
    }

    #[test]
    fn a_served_read_lands_in_the_stack_page_and_reports_the_full_length() {
        let mut code = [0u8; 4096];
        code[0x80..0x84].copy_from_slice(b"note");
        let mut stack = [0u8; 4096];
        let mut data = [0u8; 4096];
        let req = ReadRequest {
            name_off: 0x80,
            name_len: 4,
            name_page: NamePage::Code,
            buf_off: 0x200,
            buf_len: 4,
            buf_in_data: false,
            buf_data_page: 0,
        };
        assert_eq!(
            serve_read(&req, &mut One, &code, &mut stack, &mut [&mut data[..]]),
            10,
            "full length"
        );
        assert_eq!(&stack[0x200..0x204], b"just", "cut to the buffer");
        // The same read, landing in the data page instead (ADR-210).
        let into_data = ReadRequest {
            buf_off: 0x40,
            buf_len: 16,
            buf_in_data: true,
            buf_data_page: 0,
            ..req
        };
        assert_eq!(
            serve_read(
                &into_data,
                &mut One,
                &code,
                &mut stack,
                &mut [&mut data[..]]
            ),
            10
        );
        assert_eq!(&data[0x40..0x4a], b"just words");
        // The name may live in the stack page, where the object also lands.
        stack[0x10..0x14].copy_from_slice(b"note");
        let req = ReadRequest {
            name_off: 0x10,
            name_len: 4,
            name_page: NamePage::Stack,
            buf_off: 0x10,
            buf_len: 16,
            buf_in_data: false,
            buf_data_page: 0,
        };
        assert_eq!(
            serve_read(&req, &mut One, &code, &mut stack, &mut [&mut data[..]]),
            10
        );
        assert_eq!(&stack[0x10..0x1a], b"just words");
        // A name may also live in the data page (ADR-211).
        data[0x100..0x104].copy_from_slice(b"note");
        let from_data = ReadRequest {
            name_off: 0x100,
            name_len: 4,
            name_page: NamePage::Data(0),
            buf_off: 0x300,
            buf_len: 16,
            buf_in_data: true,
            buf_data_page: 0,
        };
        assert_eq!(
            serve_read(
                &from_data,
                &mut One,
                &code,
                &mut stack,
                &mut [&mut data[..]]
            ),
            10
        );
        // Unknown and non-UTF-8 names are refused.
        code[0x80..0x84].copy_from_slice(b"nope");
        let req = ReadRequest {
            name_off: 0x80,
            name_len: 4,
            name_page: NamePage::Code,
            buf_off: 0,
            buf_len: 4,
            buf_in_data: false,
            buf_data_page: 0,
        };
        assert_eq!(
            serve_read(&req, &mut One, &code, &mut stack, &mut [&mut data[..]]),
            u64::MAX
        );
        code[0x80] = 0xff;
        assert_eq!(
            serve_read(&req, &mut One, &code, &mut stack, &mut [&mut data[..]]),
            u64::MAX
        );
        assert_eq!(
            serve_read(
                &req,
                &mut NoServices,
                &code,
                &mut stack,
                &mut [&mut data[..]]
            ),
            u64::MAX
        );
    }

    #[test]
    fn a_write_needs_the_grant_and_a_range_inside_the_window() {
        let grant = Grant::new(7);
        let mut sink = OutputSink::new();
        let read = |r: UserSlice| &PAGE[..r.len()];
        // No grant: refused, nothing kept.
        assert_eq!(
            serve_write(None, &mut sink, 0x1000, 4, 0x1000, 0x3000, read),
            u64::MAX
        );
        assert!(sink.bytes().is_empty());
        // Inside the window: kept.
        assert_eq!(
            serve_write(Some(&grant), &mut sink, 0x1000, 4, 0x1000, 0x3000, read),
            4
        );
        // Outside, straddling, overflowing, past the copy budget: refused, nothing appended.
        for (addr, len) in [
            (0x0800u64, 4u64),
            (0x2ffe, 4),
            (u64::MAX - 1, 4),
            (0x1000, (crate::usermem::MAX_USER_COPY + 1) as u64),
            (0xffff_0000_0000_0000, 4),
        ] {
            assert_eq!(
                serve_write(Some(&grant), &mut sink, addr, len, 0x1000, 0x3000, read),
                u64::MAX
            );
        }
        assert_eq!(sink.bytes(), b"aaaa");
    }

    #[test]
    fn keeps_what_fits_and_counts_the_rest() {
        let mut s = OutputSink::new();
        assert_eq!(s.append(b"hello"), 5);
        assert_eq!(s.bytes(), b"hello");
        assert_eq!(s.append(&[b'x'; 300]), CAPACITY - 5);
        assert_eq!(s.bytes().len(), CAPACITY);
        assert_eq!(s.dropped(), 300 - (CAPACITY as u64 - 5));
        assert_eq!(s.append(b"more"), 0);
        assert_eq!(s.dropped(), 300 - (CAPACITY as u64 - 5) + 4);
        s.reset();
        assert!(s.bytes().is_empty());
        assert_eq!(s.dropped(), 0);
    }
}
