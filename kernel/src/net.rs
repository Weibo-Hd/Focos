//! 与架构、板型无关的回环网络栈。
//!
//! 只接一个 `smoltcp` 实例，底层用 `phy::Loopback`，因此不需要真实网卡。
//! 换到真板时替换 `Device` 实现即可，上层 socket 表不动。

use alloc::collections::VecDeque;
use alloc::rc::{Rc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU16, AtomicU64, Ordering};

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Loopback, Medium};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{HardwareAddress, IpCidr, IpListenEndpoint};
pub use smoltcp::wire::{IpAddress, IpEndpoint};
use spin::Mutex;

/// 与 Linux errno 对齐的错误码。
pub const EAGAIN: isize = 11;
pub const ENOMEM: isize = 12;
pub const EINVAL: isize = 22;
pub const EOPNOTSUPP: isize = 95;
pub const EADDRINUSE: isize = 98;
pub const ENETDOWN: isize = 100;
pub const ENOTCONN: isize = 107;
pub const ECONNREFUSED: isize = 111;
pub const EINPROGRESS: isize = 115;

const RX_CAPACITY: usize = 8192;
const TX_CAPACITY: usize = 8192;
const UDP_SLOTS: usize = 8;
const UDP_SIZE: usize = 4096;
/// 回环上握手在同一轮 poll 里就能走完，给一个上限避免死循环。
const CONNECT_POLLS: usize = 32;
/// 关闭前把发送队列和 FIN 推出去的机会次数。
const DRAIN_POLLS: usize = 8;
/// 半连接最长等多久，单位秒。
const HANDSHAKE_TIMEOUT_SECONDS: u64 = 20;

/// 换算成平台 tick，避免换板后时长漂移。
fn handshake_timeout_ticks() -> u64 {
    TIMEBASE_HZ.load(Ordering::Relaxed).max(1) * HANDSHAKE_TIMEOUT_SECONDS
}
/// 每个监听 FD 最多开几个监听槽，用来接住同一批到达的并行连接。
const MAX_LISTEN_SLOTS: usize = 8;
const EPHEMERAL_BASE: u16 = 49152;
const EPHEMERAL_LAST: u16 = 60999;

static STACK: Mutex<Option<Stack>> = Mutex::new(None);
/// 登记所有监听 FD，`poll` 才能在逐包处理时给它们补监听槽。
static LISTENERS: Mutex<Vec<ListenerEntry>> = Mutex::new(Vec::new());

/// `Rc` 家族的指针不是 `Send`，但这里是单核内核，登记表只在本 hart 上使用，
/// 放在自旋锁里只是为了防重入，不会有跨核访问。
struct ListenerEntry(Weak<Socket>);
unsafe impl Send for ListenerEntry {}
static NEXT_EPHEMERAL: AtomicU16 = AtomicU16::new(EPHEMERAL_BASE);
/// 平台时钟频率。`Instant` 要的是微秒，不能把「每 tick 多少微秒」整除后丢掉精度。
static TIMEBASE_HZ: AtomicU64 = AtomicU64::new(1_000_000);

struct Stack {
    iface: Interface,
    device: Loopback,
    sockets: SocketSet<'static>,
}

/// 一个 socket 在协议栈里的位置和状态。多个 FD 可以共享同一个 `Socket`。
/// 内部用 `RefCell`，单核内核里只需要引用计数，所以用 `Rc`。
pub struct Socket {
    inner: RefCell<Inner>,
}

enum Inner {
    Tcp(TcpState),
    Udp(UdpState),
}

struct TcpState {
    /// 当前监听槽。一旦它离开 Listen，就移交给 `pending` 并在这里补一个新的。
    handle: SocketHandle,
    /// 是否已经发起过 connect。用来区分"还没开始"和"连过又回到 Closed（失败）"。
    connecting: bool,
    listening: bool,
    /// bind 过的本地地址和端口。补监听槽时要用同一个端口。
    local: Option<(IpAddress, u16)>,
    backlog: usize,
    /// 已从监听槽移交出来、还没被 accept 取走的连接（含握手中的半连接）。
    pending: VecDeque<PendingConnection>,
    removed: bool,
}

/// 一条已经离开监听槽的连接。`since` 是移出时刻，用来做超时回收。
struct PendingConnection {
    handle: SocketHandle,
    since: u64,
}

struct UdpState {
    /// 创建时的地址族（AF_INET / AF_INET6），分发时用来过滤。
    family: usize,
    /// 共享接收端点的端口；0 表示还没绑定。
    port: u16,
    /// 绑定的地址和端口，`getsockname` 与分发规则都要用。
    local: Option<(IpAddress, u16)>,
    peer: Option<IpEndpoint>,
    /// 这个逻辑 socket 自己的有界队列，别的流堵不住它。
    queue: VecDeque<(Vec<u8>, IpEndpoint)>,
    removed: bool,
}

/// 一个本地端口上共享的 smoltcp UDP 接收端点。
///
/// smoltcp 0.14 的 `udp::Socket` 只按本地端口匹配入站报文，同一端口上开多个 socket
/// 时数据报会全投给第一个。所以这里每个端口只留一个真正的 socket，收包后由
/// `dispatch_udp` 按四元组和绑定规则分给各个逻辑 socket。
struct UdpEndpoint {
    port: u16,
    handle: SocketHandle,
}

static UDP_ENDPOINTS: Mutex<Vec<UdpEndpoint>> = Mutex::new(Vec::new());
/// 所有 UDP 逻辑 socket，创建时登记；分发时按各自当前端口分组。
static UDP_SOCKETS: Mutex<Vec<SocketEntry>> = Mutex::new(Vec::new());

/// 同 `ListenerEntry`：单核内核里只是为了让自旋锁装下非 `Send` 的 `Weak`。
struct SocketEntry(Weak<Socket>);
unsafe impl Send for SocketEntry {}

/// 找出这个端口上还活着的成员，供分发使用。
fn udp_members(port: u16) -> Vec<UdpMember> {
    let registry = UDP_SOCKETS.lock();
    let mut members = Vec::new();
    for entry in registry.iter() {
        let Some(socket) = entry.0.upgrade() else {
            continue;
        };
        let inner = socket.inner.borrow();
        let Inner::Udp(state) = &*inner else {
            continue;
        };
        if state.port != port || state.removed {
            continue;
        }
        let bound = state.local.map(|(addr, _)| addr);
        members.push(UdpMember {
            socket: Rc::downgrade(&socket),
            peer: state.peer,
            bound,
            any_addr: bound.is_none_or(|addr| addr.is_unspecified()),
            family: state.family,
        });
    }
    members
}
/// 每个逻辑 socket 最多攒多少条没被读走的数据报。
const UDP_QUEUE_DEPTH: usize = 32;

fn ticks() -> u64 {
    #[cfg(target_arch = "riscv64")]
    {
        crate::hal::read_time()
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        0
    }
}

fn now() -> Instant {
    // 不能在这里锁 STACK：调用方可能已经持有它，自旋锁不可重入。
    let micros =
        (ticks() as u128 * 1_000_000 / TIMEBASE_HZ.load(Ordering::Relaxed).max(1) as u128) as i64;
    Instant::from_micros(micros)
}

/// 在给定频率下初始化回环栈。重复调用只更新频率。
pub fn init(frequency: u64) {
    TIMEBASE_HZ.store(frequency.max(1), Ordering::Relaxed);
    let mut guard = STACK.lock();
    if guard.is_some() {
        return;
    }
    let mut device = Loopback::new(Medium::Ip);
    let mut config = Config::new(HardwareAddress::Ip);
    config.random_seed = ticks();
    let mut iface = Interface::new(config, &mut device, Instant::ZERO);
    iface.update_ip_addrs(|addrs| {
        let _ = addrs.push(IpCidr::new(IpAddress::v4(127, 0, 0, 1), 8));
        // iperf3 的服务端在通配地址上强制用 AF_INET6，回环必须有 ::1 才能 bind。
        let _ = addrs.push(IpCidr::new(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1), 128));
    });
    *guard = Some(Stack {
        iface,
        device,
        sockets: SocketSet::new(vec![]),
    });
}

/// 推进协议栈：收包、丢包、重传计时都靠它。
///
/// 收包是一个一个处理的，每处理一个就检查监听槽是否已经离开 LISTEN、要不要补位。
/// 一次性跑完整个入站队列的话，同一批到达的第二、三个 SYN 会因为监听槽已经变成
/// SYN-RECEIVED 而没有监听者，被直接回 RST。
pub fn poll() {
    let mut guard = STACK.lock();
    if let Some(stack) = guard.as_mut() {
        poll_locked(stack);
    }
}

fn poll_locked(stack: &mut Stack) {
    let stamp = now();
    stack.iface.poll_maintenance(stamp);
    loop {
        let result = stack
            .iface
            .poll_ingress_single(stamp, &mut stack.device, &mut stack.sockets);
        replenish_listeners(stack);
        if matches!(result, smoltcp::iface::PollIngressSingleResult::None) {
            break;
        }
    }
    // 每条入站数据报只从这里取一次，再按四元组分给各个逻辑 socket。
    pump_udp(stack);
    loop {
        if stack
            .iface
            .poll_egress(stamp, &mut stack.device, &mut stack.sockets)
            == smoltcp::iface::PollResult::None
        {
            break;
        }
    }
    reap_pending(stack);
}

/// 监听槽一旦离开 LISTEN（收到 SYN 进入 SYN-RECEIVED 也算），立刻移交给 `pending`，
/// 并用一个新的 TCP socket 在同一端口补位，保证下一条 SYN 还有监听者。
fn replenish_listeners(stack: &mut Stack) {
    // 第一阶段：持锁和可变借用，只改句柄归属，不动网络栈。
    let mut doomed = Vec::new();
    {
        let mut registry = LISTENERS.lock();
        registry.retain(|entry| entry.0.strong_count() > 0);
        for entry in registry.iter() {
            let Some(socket) = entry.0.upgrade() else {
                continue;
            };
            let mut inner = socket.inner.borrow_mut();
            let Inner::Tcp(state) = &mut *inner else {
                continue;
            };
            if !state.listening {
                continue;
            }
            let leaving = state.handle;
            if stack.sockets.get::<tcp::Socket>(leaving).state() == tcp::State::Listen {
                continue;
            }
            let Some((addr, port)) = state.local else {
                continue;
            };
            if admits(state.pending.len(), state.backlog) {
                state.pending.push_back(PendingConnection {
                    handle: leaving,
                    since: ticks(),
                });
            } else {
                // 队列满：这条连接不交付，交给第二阶段关掉。
                doomed.push(leaving);
            }
            let replacement = stack.sockets.add(new_tcp());
            let _ = stack
                .sockets
                .get_mut::<tcp::Socket>(replacement)
                .listen(listen_endpoint(addr, port));
            state.handle = replacement;
        }
    }
    // 第二阶段：锁和借用都释放了，再关。关闭只排出站队列，不会再进监听维护。
    for handle in doomed {
        close_and_remove_with(stack, handle, true);
    }
}
/// 一条待接受连接该不该回收。
///
/// 已经关掉的直接回收；还停在握手中的，超时才算死。已经建好（哪怕对端已经发了
/// FIN，变成 CloseWait）的不能回收，那是要交付给 accept 的连接。
fn reap_decision(state: tcp::State, since: u64, now: u64, timeout: u64) -> bool {
    if state == tcp::State::Closed {
        return true;
    }
    state == tcp::State::SynReceived && now.saturating_sub(since) > timeout
}

/// 队列还有位置吗。回收之后要靠它确认容量真的恢复了。
fn admits(pending: usize, backlog: usize) -> bool {
    pending < backlog
}

/// 半连接超时回收：一直停在 SYN-RECEIVED 的连接占着缓冲，超时就关掉。
fn reap_pending(stack: &mut Stack) {
    let stamp = ticks();
    let timeout = handshake_timeout_ticks();
    let mut registry = LISTENERS.lock();
    registry.retain(|entry| entry.0.strong_count() > 0);
    let mut dead = Vec::new();
    for entry in registry.iter() {
        let Some(socket) = entry.0.upgrade() else {
            continue;
        };
        let mut inner = socket.inner.borrow_mut();
        let Inner::Tcp(state) = &mut *inner else {
            continue;
        };
        if !state.listening {
            continue;
        }
        dead.extend(reap_entries(
            &mut stack.sockets,
            &mut state.pending,
            stamp,
            timeout,
        ));
    }
    drop(registry);
    for handle in dead {
        close_and_remove(stack, handle);
    }
}

/// 从待接受队列里挑出该回收的连接。
///
/// 单独拆出来是为了能在宿主测试里用一条真实的 smoltcp socket 走这条路径：
/// 构造一个停在 `SynReceived` 的半连接，推进受控时钟，看它是否被移除、
/// 容量是否恢复。
fn reap_entries(
    sockets: &mut SocketSet<'_>,
    pending: &mut VecDeque<PendingConnection>,
    now: u64,
    timeout: u64,
) -> Vec<SocketHandle> {
    let mut dead = Vec::new();
    let mut index = 0;
    while index < pending.len() {
        let entry = &pending[index];
        let state = sockets.get::<tcp::Socket>(entry.handle).state();
        if reap_decision(state, entry.since, now, timeout) {
            dead.push(pending.remove(index).expect("index in range").handle);
        } else {
            index += 1;
        }
    }
    dead
}

fn with_stack<R>(f: impl FnOnce(&mut Stack) -> Result<R, isize>) -> Result<R, isize> {
    let mut guard = STACK.lock();
    let stack = guard.as_mut().ok_or(ENETDOWN)?;
    poll_locked(stack);
    f(stack)
}

fn new_tcp() -> tcp::Socket<'static> {
    tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; RX_CAPACITY]),
        tcp::SocketBuffer::new(vec![0; TX_CAPACITY]),
    )
}

fn listen_endpoint(addr: IpAddress, port: u16) -> IpListenEndpoint {
    IpListenEndpoint {
        addr: (!addr.is_unspecified()).then_some(addr),
        port,
    }
}

/// 关闭并把发送队列、FIN 推出去，然后从 socket 表摘掉。
fn close_and_remove(stack: &mut Stack, handle: SocketHandle) {
    close_and_remove_with(stack, handle, false);
}

/// `reset` 为真时直接回 RST，用在"队列满、不打算交付"的连接上：客户端要能立刻
/// 拿到明确失败，而不是一直停在 SynSent 等超时。
fn close_and_remove_with(stack: &mut Stack, handle: SocketHandle, reset: bool) {
    {
        let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
        if reset {
            socket.abort();
        } else if socket.is_open() {
            socket.close();
        }
    }
    // 只排出站队列把 FIN 推出去。这里绝不能调 `poll_locked`：它会进站并触发
    // 监听补位，而补位可能又走到关闭逻辑，形成重入。
    let stamp = now();
    for _ in 0..DRAIN_POLLS {
        if stack
            .iface
            .poll_egress(stamp, &mut stack.device, &mut stack.sockets)
            == smoltcp::iface::PollResult::None
        {
            break;
        }
    }
    stack.sockets.remove(handle);
}

/// 一条待接受连接是否已经"建好了"。
///
/// 除了 Established，还要认 CloseWait 这类对端已经发了 FIN 的状态：客户端
/// `connect` 之后立刻 `shutdown(SHUT_WR)`，服务端还没来得及 accept，连接就已经
/// 收完 FIN 了，这种连接照样要交付。
fn is_acceptable(state: tcp::State) -> bool {
    !matches!(
        state,
        tcp::State::Listen | tcp::State::SynReceived | tcp::State::Closed
    )
}

impl Socket {
    fn tcp(handle: SocketHandle, listening: bool, local: Option<(IpAddress, u16)>) -> Self {
        Self {
            inner: RefCell::new(Inner::Tcp(TcpState {
                handle,
                connecting: false,
                listening,
                local,
                backlog: 0,
                pending: VecDeque::new(),
                removed: false,
            })),
        }
    }

    fn udp_with_family(family: usize) -> Self {
        let socket = Self::udp();
        if let Inner::Udp(state) = &mut *socket.inner.borrow_mut() {
            state.family = family;
        }
        socket
    }

    fn udp() -> Self {
        Self {
            inner: RefCell::new(Inner::Udp(UdpState {
                family: 0,
                port: 0,
                local: None,
                peer: None,
                queue: VecDeque::new(),
                removed: false,
            })),
        }
    }

    pub fn is_tcp(&self) -> bool {
        matches!(&*self.inner.borrow(), Inner::Tcp(_))
    }

    pub fn is_listener(&self) -> bool {
        matches!(
            &*self.inner.borrow(),
            Inner::Tcp(TcpState {
                listening: true,
                ..
            })
        )
    }

    /// 有数据可读，或者对端已关闭（读会返回 0）；监听 socket 表示有连接可接受。
    pub fn read_ready(&self) -> bool {
        let inner = self.inner.borrow();
        match &*inner {
            Inner::Tcp(state) if state.listening => {
                // 待接受队列里只要有一条建好连接，阻塞的 accept 就该醒来。
                let handles: Vec<SocketHandle> =
                    state.pending.iter().map(|entry| entry.handle).collect();
                drop(inner);
                with_stack(|stack| {
                    Ok(handles.iter().any(|handle| {
                        is_acceptable(stack.sockets.get::<tcp::Socket>(*handle).state())
                    }))
                })
                .unwrap_or(false)
            }
            Inner::Tcp(state) => {
                let handle = state.handle;
                drop(inner);
                with_stack(|stack| {
                    let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                    Ok(socket.can_recv() || !socket.may_recv())
                })
                .unwrap_or(false)
            }
            Inner::Udp(state) => !state.queue.is_empty(),
        }
    }

    /// 现在能写吗。监听 socket 永远不可写。
    pub fn write_ready(&self) -> bool {
        let inner = self.inner.borrow();
        match &*inner {
            Inner::Tcp(state) if state.listening => false,
            Inner::Tcp(state) => {
                if state.connecting {
                    // 握手中的 socket 只有定下来（成功或失败）才可写，和 Linux 一致。
                    let handle = state.handle;
                    drop(inner);
                    return with_stack(|stack| {
                        let state_now = stack.sockets.get::<tcp::Socket>(handle).state();
                        Ok(connect_completed(state_now) || state_now == tcp::State::Closed)
                    })
                    .unwrap_or(false);
                }
                let handle = state.handle;
                drop(inner);
                with_stack(|stack| Ok(stack.sockets.get::<tcp::Socket>(handle).can_send()))
                    .unwrap_or(false)
            }
            Inner::Udp(_) => true,
        }
    }

    /// 读方向的对端关闭。
    pub fn hangup(&self) -> bool {
        let inner = self.inner.borrow();
        let Inner::Tcp(state) = &*inner else {
            return false;
        };
        if state.listening {
            return false;
        }
        let handle = state.handle;
        drop(inner);
        with_stack(|stack| Ok(!stack.sockets.get::<tcp::Socket>(handle).may_recv()))
            .unwrap_or(false)
    }

    pub fn read(&self, dst: &mut [u8]) -> Result<usize, isize> {
        // UDP 直接读自己的队列，不走协议栈。
        {
            let mut inner = self.inner.borrow_mut();
            if let Inner::Udp(state) = &mut *inner {
                let Some((data, _)) = state.queue.pop_front() else {
                    return Err(EAGAIN);
                };
                let n = data.len().min(dst.len());
                dst[..n].copy_from_slice(&data[..n]);
                return Ok(n);
            }
        }
        let inner = self.inner.borrow();
        match &*inner {
            Inner::Tcp(state) => {
                if state.listening {
                    return Err(ENOTCONN);
                }
                let handle = state.handle;
                drop(inner);
                with_stack(|stack| {
                    let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                    match socket.recv_slice(dst) {
                        Ok(n) => Ok(n),
                        Err(_) if !socket.may_recv() => Ok(0),
                        Err(_) => Err(EAGAIN),
                    }
                })
            }
            Inner::Udp(_) => Err(EAGAIN),
        }
    }

    /// 读一段数据并给出源地址。
    pub fn recv_from(&self, dst: &mut [u8]) -> Result<(usize, Option<IpEndpoint>), isize> {
        {
            let mut inner = self.inner.borrow_mut();
            if let Inner::Udp(state) = &mut *inner {
                let Some((data, from)) = state.queue.pop_front() else {
                    return Err(EAGAIN);
                };
                let n = data.len().min(dst.len());
                dst[..n].copy_from_slice(&data[..n]);
                return Ok((n, Some(from)));
            }
        }
        let inner = self.inner.borrow();
        match &*inner {
            Inner::Tcp(state) => {
                if state.listening {
                    return Err(ENOTCONN);
                }
                let handle = state.handle;
                drop(inner);
                with_stack(|stack| {
                    let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                    let remote = socket.remote_endpoint();
                    match socket.recv_slice(dst) {
                        Ok(n) => Ok((n, remote)),
                        Err(_) if !socket.may_recv() => Ok((0, remote)),
                        Err(_) => Err(EAGAIN),
                    }
                })
            }
            Inner::Udp(_) => Err(EAGAIN),
        }
    }

    /// 写一段数据。`dst` 只对 UDP 有意义；TCP 用已建立的连接。
    pub fn write(&self, src: &[u8], dst: Option<IpEndpoint>) -> Result<usize, isize> {
        // 未绑定的 UDP socket 在这里顺手占一个临时端口，需要可变借用。
        {
            let mut inner = self.inner.borrow_mut();
            if let Inner::Udp(state) = &mut *inner
                && state.port == 0
            {
                let port = next_port();
                state.port = port;
                state.local = Some((IpAddress::v4(0, 0, 0, 0), port));
            }
        }
        let inner = self.inner.borrow();
        match &*inner {
            Inner::Tcp(state) => {
                if state.listening {
                    return Err(ENOTCONN);
                }
                let handle = state.handle;
                drop(inner);
                with_stack(|stack| {
                    let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                    if !socket.may_send() {
                        return Err(ENOTCONN);
                    }
                    match socket.send_slice(src) {
                        Ok(0) => Err(EAGAIN),
                        Ok(n) => Ok(n),
                        Err(_) => Err(EAGAIN),
                    }
                })
            }
            Inner::Udp(state) => {
                let target = dst.or(state.peer).ok_or(EINVAL)?;
                let port = state.port;
                drop(inner);
                with_stack(|stack| {
                    let handle = udp_endpoint(stack, port);
                    stack
                        .sockets
                        .get_mut::<udp::Socket>(handle)
                        .send_slice(src, target)
                        .map(|()| src.len())
                        .map_err(|_| EAGAIN)
                })
            }
        }
    }

    pub fn shutdown(&self) -> Result<(), isize> {
        let inner = self.inner.borrow();
        let Inner::Tcp(state) = &*inner else {
            return Ok(());
        };
        let handle = state.handle;
        drop(inner);
        with_stack(|stack| {
            stack.sockets.get_mut::<tcp::Socket>(handle).close();
            Ok(())
        })
    }

    /// 取走 connect 的错误码：0 表示成功，`EINPROGRESS` 表示还在进行。
    /// 读取后清掉在途标记，和 `SO_ERROR` 的语义一致。
    pub fn take_connect_error(&self) -> isize {
        let inner = self.inner.borrow();
        let Inner::Tcp(state) = &*inner else {
            return 0;
        };
        if state.listening || !state.connecting {
            return 0;
        }
        let handle = state.handle;
        drop(inner);
        let code = with_stack(|stack| {
            let state = stack.sockets.get::<tcp::Socket>(handle).state();
            Ok(if connect_completed(state) {
                0
            } else if state == tcp::State::Closed {
                ECONNREFUSED
            } else {
                EINPROGRESS
            })
        })
        .unwrap_or(0);
        if code != EINPROGRESS
            && let Ok(mut inner) = self.inner.try_borrow_mut()
            && let Inner::Tcp(state) = &mut *inner
        {
            state.connecting = false;
        }
        code
    }

    /// connect 是否已经定下来（成功或失败）。
    pub fn connect_settled(&self) -> bool {
        connect_settled(self)
    }

    /// 本端地址；还没绑定时返回 `None`。
    pub fn local_endpoint(&self) -> Option<IpEndpoint> {
        let inner = self.inner.borrow();
        match &*inner {
            Inner::Tcp(state) => {
                if let Some((addr, port)) = state.local {
                    return Some(IpEndpoint::new(addr, port));
                }
                let handle = state.handle;
                drop(inner);
                with_stack(|stack| Ok(stack.sockets.get::<tcp::Socket>(handle).local_endpoint()))
                    .ok()
                    .flatten()
            }
            Inner::Udp(state) => state.local.map(|(addr, port)| IpEndpoint::new(addr, port)),
        }
    }

    /// 对端地址；没有连接时返回 `None`。
    pub fn peer_endpoint(&self) -> Option<IpEndpoint> {
        let inner = self.inner.borrow();
        match &*inner {
            Inner::Tcp(state) => {
                if state.listening {
                    return None;
                }
                let handle = state.handle;
                drop(inner);
                with_stack(|stack| Ok(stack.sockets.get::<tcp::Socket>(handle).remote_endpoint()))
                    .ok()
                    .flatten()
            }
            Inner::Udp(state) => state.peer,
        }
    }

    /// 关闭时把监听槽和还没被接受走的连接一起回收。
    fn take_handles(&self) -> (bool, Option<SocketHandle>, Vec<SocketHandle>) {
        let mut inner = self.inner.borrow_mut();
        match &mut *inner {
            Inner::Tcp(state) => {
                if state.removed {
                    return (true, None, Vec::new());
                }
                state.removed = true;
                let queued: Vec<SocketHandle> = core::mem::take(&mut state.pending)
                    .into_iter()
                    .map(|entry| entry.handle)
                    .collect();
                (true, Some(state.handle), queued)
            }
            Inner::Udp(state) => {
                if state.removed {
                    return (false, None, Vec::new());
                }
                state.removed = true;
                (false, None, Vec::new())
            }
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        {
            let inner = self.inner.borrow();
            if let Inner::Udp(state) = &*inner {
                let port = state.port;
                let removed = state.removed;
                drop(inner);
                if !removed {
                    udp_release(port);
                }
                return;
            }
        }
        let (tcp_kind, handle, queued) = self.take_handles();
        let Some(handle) = handle else {
            return;
        };
        let mut guard = STACK.lock();
        let Some(stack) = guard.as_mut() else {
            return;
        };
        if tcp_kind {
            for pending in queued {
                close_and_remove(stack, pending);
            }
            close_and_remove(stack, handle);
        } else {
            stack.sockets.remove(handle);
        }
    }
}

/// 建一个 TCP/UDP socket。参数用 Linux 的 `AF_INET`、`SOCK_STREAM`/`SOCK_DGRAM`。
pub fn socket(domain: usize, sock_type: usize, protocol: usize) -> Result<Rc<Socket>, isize> {
    const AF_INET: usize = 2;
    const AF_INET6: usize = 10;
    const SOCK_STREAM: usize = 1;
    const SOCK_DGRAM: usize = 2;
    if domain != AF_INET && domain != AF_INET6 {
        return Err(EOPNOTSUPP);
    }
    let kind = sock_type & 0xf;
    let want = match kind {
        SOCK_STREAM => 6,
        SOCK_DGRAM => 17,
        _ => return Err(EOPNOTSUPP),
    };
    if protocol != 0 && protocol != want {
        return Err(EOPNOTSUPP);
    }
    with_stack(|stack| {
        let socket = if kind == SOCK_STREAM {
            Socket::tcp(stack.sockets.add(new_tcp()), false, None)
        } else {
            Socket::udp_with_family(domain)
        };
        let socket = Rc::new(socket);
        if kind != SOCK_STREAM {
            let mut registry = UDP_SOCKETS.lock();
            registry.retain(|entry| entry.0.strong_count() > 0);
            registry.push(SocketEntry(Rc::downgrade(&socket)));
        }
        Ok(socket)
    })
}

pub fn bind(socket: &Socket, addr: IpAddress, port: u16) -> Result<(), isize> {
    // port 0 表示让内核挑一个临时端口。
    let port = if port == 0 { next_port() } else { port };
    let mut inner = socket.inner.borrow_mut();
    match &mut *inner {
        Inner::Tcp(state) => {
            if state.listening || state.local.is_some() {
                return Err(EINVAL);
            }
            let handle = state.handle;
            state.local = Some((addr, port));
            drop(inner);
            with_stack(|stack| {
                stack
                    .sockets
                    .get_mut::<tcp::Socket>(handle)
                    .listen(listen_endpoint(addr, port))
                    .map_err(|_| EADDRINUSE)
            })
        }
        Inner::Udp(state) => {
            if state.local.is_some() {
                return Err(EINVAL);
            }
            state.port = port;
            state.local = Some((addr, port));
            drop(inner);
            with_stack(|stack| {
                udp_endpoint(stack, port);
                Ok(())
            })?;
            // 端点建好之后再登记，`Drop` 时才能按端口反查。
            Ok(())
        }
    }
}

/// 进入监听状态并记录 backlog。`backlog` 至少为 1。
pub fn listen(socket: &Rc<Socket>, backlog: usize) -> Result<(), isize> {
    let mut inner = socket.inner.borrow_mut();
    let Inner::Tcp(state) = &mut *inner else {
        return Err(EOPNOTSUPP);
    };
    if state.local.is_none() {
        return Err(EINVAL);
    }
    state.listening = true;
    state.backlog = backlog.clamp(1, MAX_LISTEN_SLOTS);
    drop(inner);
    // 登记自己，`poll` 才能在逐包收包时给它补监听槽。
    let mut registry = LISTENERS.lock();
    registry.retain(|entry| entry.0.strong_count() > 0);
    if !registry
        .iter()
        .any(|entry| entry.0.ptr_eq(&Rc::downgrade(socket)))
    {
        registry.push(ListenerEntry(Rc::downgrade(socket)));
    }
    Ok(())
}

pub fn connect(socket: &Socket, addr: IpAddress, port: u16) -> Result<(), isize> {
    let mut inner = socket.inner.borrow_mut();
    match &mut *inner {
        Inner::Udp(state) => {
            state.peer = Some(IpEndpoint::new(addr, port));
            // 没有绑过就先占一个临时端口，否则对端回包没有目标。
            let fresh = state.port == 0;
            let local_port = if fresh {
                let port = next_port();
                state.port = port;
                state.local = Some((IpAddress::v4(0, 0, 0, 0), port));
                port
            } else {
                state.port
            };
            drop(inner);
            with_stack(|stack| {
                udp_endpoint(stack, local_port);
                Ok(())
            })?;
            Ok(())
        }
        Inner::Tcp(state) => {
            if state.listening {
                return Err(EINVAL);
            }
            let handle = state.handle;
            let resumed = state.connecting;
            drop(inner);

            // 分阶段推进：只有握手真的发起成功才算在途，参数错误不能污染这个 FD。
            let stage = with_stack(|stack| {
                let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                if !resumed {
                    // 首次调用：只有干净的 Closed 才能发起。
                    if socket.state() != tcp::State::Closed {
                        return Err(EINVAL);
                    }
                    let local = next_port();
                    socket
                        .connect(
                            stack.iface.context(),
                            IpEndpoint::new(addr, port),
                            listen_endpoint(IpAddress::v4(0, 0, 0, 0), local),
                        )
                        .map_err(|_| EINVAL)?;
                } else if socket.state() == tcp::State::Closed {
                    return Ok(ConnectStage::Refused);
                }
                // 回环上握手同步推进，转几轮就能定下来。
                for _ in 0..CONNECT_POLLS {
                    poll_locked(stack);
                    match stack.sockets.get::<tcp::Socket>(handle).state() {
                        state if connect_completed(state) => {
                            return Ok(ConnectStage::Connected);
                        }
                        tcp::State::Closed if resumed => return Ok(ConnectStage::Refused),
                        _ => {}
                    }
                }
                Ok(if resumed {
                    ConnectStage::Pending
                } else {
                    ConnectStage::Initiated
                })
            });

            // 在途标记只在"发起成功且还没定下来"时成立；成功、失败、参数错误都清掉。
            if let Ok(mut inner) = socket.inner.try_borrow_mut()
                && let Inner::Tcp(state) = &mut *inner
            {
                state.connecting =
                    matches!(stage, Ok(ConnectStage::Initiated | ConnectStage::Pending));
            }
            match stage {
                Ok(ConnectStage::Connected) => Ok(()),
                Ok(ConnectStage::Refused) => Err(ECONNREFUSED),
                Ok(ConnectStage::Initiated | ConnectStage::Pending) => Err(EINPROGRESS),
                Err(error) => Err(error),
            }
        }
    }
}

/// connect 的推进阶段。
enum ConnectStage {
    /// 刚发起，握手还没定。
    Initiated,
    /// 之前发起过，这一轮仍未定。
    Pending,
    Connected,
    Refused,
}

/// 找（或建）这个端口的共享接收端点。端口上第一次有人绑定时建真正的 socket。
fn udp_endpoint(stack: &mut Stack, port: u16) -> SocketHandle {
    let mut registry = UDP_ENDPOINTS.lock();
    if let Some(endpoint) = registry.iter().find(|entry| entry.port == port) {
        return endpoint.handle;
    }
    let handle = stack.sockets.add(udp::Socket::new(
        udp::PacketBuffer::new(
            vec![udp::PacketMetadata::EMPTY; UDP_SLOTS],
            vec![0; UDP_SIZE],
        ),
        udp::PacketBuffer::new(
            vec![udp::PacketMetadata::EMPTY; UDP_SLOTS],
            vec![0; UDP_SIZE],
        ),
    ));
    // 绑到"任意地址"，具体地址由各成员自己记，分发时再按绑定地址过滤。
    let _ = stack
        .sockets
        .get_mut::<udp::Socket>(handle)
        .bind(IpListenEndpoint { addr: None, port });
    registry.push(UdpEndpoint { port, handle });
    handle
}

/// 逻辑 socket 关闭后，端口上没人了就回收共享端点。
fn udp_release(port: u16) {
    if port == 0 {
        let mut registry = UDP_SOCKETS.lock();
        registry.retain(|entry| entry.0.strong_count() > 0);
        return;
    }
    let in_use = {
        let registry = UDP_SOCKETS.lock();
        registry.iter().any(|entry| {
            entry.0.upgrade().is_some_and(|socket| {
                let inner = socket.inner.borrow();
                matches!(&*inner, Inner::Udp(state) if state.port == port && !state.removed)
            })
        })
    };
    if in_use {
        return;
    }
    let mut guard = STACK.lock();
    let Some(stack) = guard.as_mut() else {
        return;
    };
    let handle = {
        let mut registry = UDP_ENDPOINTS.lock();
        let Some(index) = registry.iter().position(|entry| entry.port == port) else {
            return;
        };
        registry.remove(index).handle
    };
    stack.sockets.remove(handle);
}

/// 报文该交给谁。
///
/// 1. 四元组精确匹配：已 `connect` 到这个源的 socket 优先。
/// 2. 否则按绑定规则：绑定地址正好是报文目的地址的未连接 socket。
/// 3. 再退到绑定通配地址的未连接 socket。
fn udp_target(members: &[UdpMember], from: IpEndpoint, to: IpAddress) -> Option<usize> {
    let family = match to {
        IpAddress::Ipv4(_) => 2,
        IpAddress::Ipv6(_) => 10,
    };
    // 先筛掉不合格的候选：
    // - 绑定到具体地址的，地址族和目的地址都必须对上；
    // - 绑定通配地址的只允许同族，外加"IPv6 通配收 IPv4"这一条双栈约定
    //   （原版 iperf 的 v6 通配监听需要它；反向不成立，IPv4 通配不收 IPv6）。
    let eligible = |member: &UdpMember| {
        if member.any_addr {
            member.family == family || (member.family == 10 && family == 2)
        } else {
            member.family == family && member.bound == Some(to)
        }
    };
    // 已连接且对端精确匹配的优先，但同样要过目的地址这一关。
    if let Some(index) = members
        .iter()
        .position(|member| eligible(member) && member.peer == Some(from))
    {
        return Some(index);
    }
    // 再交给绑定到具体目的地址的未连接 socket。
    if let Some(index) = members
        .iter()
        .position(|member| eligible(member) && member.peer.is_none() && !member.any_addr)
    {
        return Some(index);
    }
    // 最后是合格的未连接通配 socket。
    members
        .iter()
        .position(|member| eligible(member) && member.peer.is_none())
}

/// 分发时用到的成员快照。
struct UdpMember {
    socket: Weak<Socket>,
    peer: Option<IpEndpoint>,
    bound: Option<IpAddress>,
    any_addr: bool,
    family: usize,
}

/// 收一轮共享端点上的报文并分给各逻辑 socket。
fn pump_udp(stack: &mut Stack) {
    let mut registry = UDP_ENDPOINTS.lock();
    for endpoint in registry.iter_mut() {
        let members = udp_members(endpoint.port);
        if members.is_empty() {
            continue;
        }
        loop {
            let mut buffer = [0u8; UDP_SIZE];
            let received = stack
                .sockets
                .get_mut::<udp::Socket>(endpoint.handle)
                .recv_slice(&mut buffer);
            let Ok((len, meta)) = received else {
                break;
            };
            let from = meta.endpoint;
            let Some(index) = udp_target(
                &members,
                from,
                meta.local_address.unwrap_or(IpAddress::v4(0, 0, 0, 0)),
            ) else {
                continue;
            };
            let Some(socket) = members[index].socket.upgrade() else {
                continue;
            };
            let mut inner = socket.inner.borrow_mut();
            if let Inner::Udp(state) = &mut *inner
                && state.queue.len() < UDP_QUEUE_DEPTH
            {
                state.queue.push_back((buffer[..len].to_vec(), from));
            }
        }
    }
}

/// 主动连接是否已经完成握手。/// 主动连接是否已经完成握手。/// 主动连接是否已经完成握手。
///
/// 对端可能在建连之后、调用方还没读取结果之前就发了 FIN，本地直接进 CloseWait。
/// 那同样算连接成功——调用方接着读就能拿到数据和 EOF，不能当成"还在连接中"。
fn connect_completed(state: tcp::State) -> bool {
    !matches!(
        state,
        tcp::State::Closed | tcp::State::Listen | tcp::State::SynSent | tcp::State::SynReceived
    )
}

/// connect 是否已经有结论。阻塞 connect 用它决定何时醒来。
pub fn connect_settled(socket: &Socket) -> bool {
    let inner = socket.inner.borrow();
    let Inner::Tcp(state) = &*inner else {
        return true;
    };
    if state.listening || !state.connecting {
        return true;
    }
    let handle = state.handle;
    drop(inner);
    with_stack(|stack| {
        let state = stack.sockets.get::<tcp::Socket>(handle).state();
        Ok(connect_completed(state) || state == tcp::State::Closed)
    })
    .unwrap_or(true)
}

fn next_port() -> u16 {
    let port = NEXT_EPHEMERAL.fetch_add(1, Ordering::Relaxed);
    if port > EPHEMERAL_LAST {
        NEXT_EPHEMERAL.store(EPHEMERAL_BASE, Ordering::Relaxed);
        EPHEMERAL_BASE
    } else {
        port
    }
}

/// 从待接受队列取一条已经建立好的连接。
///
/// 监听槽在离开 LISTEN 的那一刻就被 `poll` 移交给 `pending` 并补了新槽，所以这里
/// 只是按顺序找第一条 Established 的连接交出去，每条连接只会出队一次。
pub fn accept(socket: &Rc<Socket>) -> Result<Rc<Socket>, isize> {
    with_stack(|stack| {
        let mut closing = Vec::new();
        let result = {
            let mut inner = socket.inner.borrow_mut();
            let Inner::Tcp(state) = &mut *inner else {
                return Err(EOPNOTSUPP);
            };
            if !state.listening {
                return Err(EINVAL);
            }
            let mut found = None;
            let mut index = 0;
            while index < state.pending.len() {
                let handle = state.pending[index].handle;
                let state_now = stack.sockets.get::<tcp::Socket>(handle).state();
                if is_acceptable(state_now) {
                    state.pending.remove(index);
                    found = Some(handle);
                    break;
                }
                if matches!(state_now, tcp::State::Closed) {
                    state.pending.remove(index);
                    closing.push(handle);
                } else {
                    index += 1;
                }
            }
            found.map(|handle| Rc::new(Socket::tcp(handle, false, state.local)))
        };
        // 已关闭的句柄在借用释放之后再回收，避免在可变借用里动网络栈。
        for handle in closing {
            close_and_remove(stack, handle);
        }
        result.ok_or(EAGAIN)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 半连接超时随平台时钟频率换算，不能写死某一个频率下的 tick 数。
    #[test]
    fn handshake_timeout_scales_with_timebase() {
        TIMEBASE_HZ.store(10_000_000, Ordering::Relaxed);
        assert_eq!(handshake_timeout_ticks(), 200_000_000);
        TIMEBASE_HZ.store(1_000_000_000, Ordering::Relaxed);
        assert_eq!(handshake_timeout_ticks(), 20_000_000_000);
        TIMEBASE_HZ.store(1_000_000, Ordering::Relaxed);
        assert_eq!(handshake_timeout_ticks(), 20_000_000);
    }

    /// 半连接超时用受控时钟验证：没超时不动，超时才回收，建好的永不回收。
    #[test]
    fn half_open_reaped_only_after_timeout() {
        let timeout = 200_000_000; // 10 MHz 下 20 秒
        // 握手还没超时：保留。
        assert!(!reap_decision(
            tcp::State::SynReceived,
            1_000,
            1_000 + 10,
            timeout
        ));
        // 超过超时：回收。
        assert!(reap_decision(
            tcp::State::SynReceived,
            1_000,
            1_000 + timeout + 1,
            timeout
        ));
        // 已经建好的连接不因超时被回收。
        assert!(!reap_decision(
            tcp::State::Established,
            1_000,
            1_000 + timeout + 1,
            timeout
        ));
        assert!(!reap_decision(
            tcp::State::CloseWait,
            1_000,
            1_000 + timeout + 1,
            timeout
        ));
        // 已经关掉的立刻回收，不用等超时。
        assert!(reap_decision(tcp::State::Closed, 1_000, 1_001, timeout));
    }

    /// 回收之后队列要能重新接客，这就是"容量恢复"。
    #[test]
    fn capacity_recovers_after_reap() {
        let backlog = 1;
        assert!(!admits(1, backlog));
        // 回收一条之后又有位置。
        assert!(admits(0, backlog));
        assert!(admits(2, 4));
    }

    /// 用真实的 smoltcp socket 走一遍回收路径：喂一个 SYN 让监听槽停在
    /// `SynReceived`，推进受控时钟后它要被移除，backlog 也要恢复。
    #[test]
    fn half_open_socket_reaped_and_capacity_restored() {
        use smoltcp::iface::{Config, Interface, SocketSet};
        use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
        use smoltcp::wire::{
            HardwareAddress, IpAddress, IpProtocol, Ipv4Address, Ipv4Cidr, Ipv4Packet, Ipv4Repr,
            TcpControl, TcpPacket, TcpRepr, TcpSeqNumber,
        };

        struct ScriptedDevice {
            rx: Vec<Vec<u8>>,
        }
        struct ScriptedRx(Vec<u8>);
        struct ScriptedTx;

        impl RxToken for ScriptedRx {
            fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
                f(&self.0)
            }
        }
        impl TxToken for ScriptedTx {
            fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
                let mut buffer = vec![0u8; len];
                f(&mut buffer)
            }
        }
        impl Device for ScriptedDevice {
            type RxToken<'a> = ScriptedRx;
            type TxToken<'a> = ScriptedTx;
            fn receive(&mut self, _: Instant) -> Option<(ScriptedRx, ScriptedTx)> {
                self.rx.pop().map(|bytes| (ScriptedRx(bytes), ScriptedTx))
            }
            fn transmit(&mut self, _: Instant) -> Option<ScriptedTx> {
                Some(ScriptedTx)
            }
            fn capabilities(&self) -> DeviceCapabilities {
                let mut caps = DeviceCapabilities::default();
                caps.medium = Medium::Ip;
                caps.max_transmission_unit = 1500;
                caps
            }
        }

        // 构造一条 SYN：127.0.0.1:40000 -> 127.0.0.1:9000。
        let src = Ipv4Address::new(127, 0, 0, 1);
        let dst = Ipv4Address::new(127, 0, 0, 1);
        let tcp_repr = TcpRepr {
            src_port: 40000,
            dst_port: 9000,
            seq_number: TcpSeqNumber(1000),
            ack_number: None,
            window_len: 4096,
            window_scale: None,
            max_seg_size: None,
            sack_permitted: false,
            sack_ranges: [None; 3],
            payload: &[],
            control: TcpControl::Syn,
            timestamp: None,
        };
        let ip_repr = Ipv4Repr {
            src_addr: src,
            dst_addr: dst,
            next_header: IpProtocol::Tcp,
            payload_len: tcp_repr.buffer_len(),
            hop_limit: 64,
        };
        let mut bytes = vec![0u8; ip_repr.buffer_len() + ip_repr.payload_len];
        let mut ip_packet = Ipv4Packet::new_unchecked(&mut bytes[..]);
        ip_repr.emit(&mut ip_packet, &Default::default());
        let mut tcp_packet = TcpPacket::new_unchecked(ip_packet.payload_mut());
        tcp_repr.emit(
            &mut tcp_packet,
            &IpAddress::Ipv4(src),
            &IpAddress::Ipv4(dst),
            &Default::default(),
        );

        let mut device = ScriptedDevice { rx: vec![bytes] };
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = 1;
        let mut iface = Interface::new(config, &mut device, Instant::ZERO);
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::Ipv4(Ipv4Cidr::new(src, 8)));
        });
        let mut sockets = SocketSet::new(vec![]);
        let handle = sockets.add(new_tcp());
        sockets
            .get_mut::<tcp::Socket>(handle)
            .listen(listen_endpoint(IpAddress::v4(127, 0, 0, 1), 9000))
            .expect("listen");

        // 吃掉这个 SYN：监听槽进入 SYN-RECEIVED，没有 ACK 来收尾。
        let _ = iface.poll_ingress_single(Instant::ZERO, &mut device, &mut sockets);
        assert_eq!(
            sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::SynReceived
        );

        let mut pending: VecDeque<PendingConnection> = VecDeque::new();
        pending.push_back(PendingConnection { handle, since: 0 });
        let timeout = 1_000;

        // 还没超时：不动。
        assert!(reap_entries(&mut sockets, &mut pending, timeout - 1, timeout).is_empty());
        assert_eq!(pending.len(), 1);
        assert!(sockets.get::<tcp::Socket>(handle).is_open());

        // 超时：走真实回收路径把它移除。
        let dead = reap_entries(&mut sockets, &mut pending, timeout + 1, timeout);
        assert_eq!(dead, vec![handle]);
        assert!(pending.is_empty());
        for handle in dead {
            sockets.remove(handle);
        }
        assert!(admits(pending.len(), 1), "队列要能重新接客");
    }

    /// 分发：同一远端打给两个不同本地地址，必须各归各的。
    #[test]
    fn udp_dispatch_isolates_local_addresses() {
        let one = IpAddress::v4(127, 0, 0, 1);
        let two = IpAddress::v4(127, 0, 0, 2);
        let peer = IpEndpoint::new(IpAddress::v4(127, 0, 0, 9), 40000);
        let member = |bound: IpAddress| UdpMember {
            socket: Weak::new(),
            peer: Some(peer),
            bound: Some(bound),
            any_addr: false,
            family: 2,
        };
        let members = [member(one), member(two)];
        assert_eq!(udp_target(&members, peer, one), Some(0));
        assert_eq!(udp_target(&members, peer, two), Some(1));
        // 没人绑的本地地址：丢弃，不许串投。
        assert_eq!(
            udp_target(&members, peer, IpAddress::v4(127, 0, 0, 3)),
            None
        );
    }

    /// 地址族不符不能顶替；通配地址既是兜底，也保留双栈。
    #[test]
    fn udp_dispatch_checks_family_and_wildcard() {
        let v4 = IpAddress::v4(127, 0, 0, 1);
        let v6 = IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1);
        let from = IpEndpoint::new(v4, 40001);
        let member = |bound: IpAddress, any_addr: bool, family: usize| UdpMember {
            socket: Weak::new(),
            peer: None,
            bound: Some(bound),
            any_addr,
            family,
        };
        // 只有 v6 具体地址候选时，v4 报文不能投给它。
        let only = [member(v6, false, 10)];
        assert_eq!(udp_target(&only, from, v4), None);
        // 具体地址优先于通配。
        let both = [
            member(IpAddress::v4(0, 0, 0, 0), true, 2),
            member(v4, false, 2),
        ];
        assert_eq!(udp_target(&both, from, v4), Some(1));
        // 通配兜底。
        let wild = [member(IpAddress::v4(0, 0, 0, 0), true, 2)];
        assert_eq!(
            udp_target(&wild, from, IpAddress::v4(127, 0, 0, 7)),
            Some(0)
        );
        // 正例：v6 通配监听要能收 v4 报文（原版 iperf 的双栈行为）。
        let dual = [member(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 0), true, 10)];
        assert_eq!(
            udp_target(&dual, from, IpAddress::v4(127, 0, 0, 1)),
            Some(0)
        );
        // 负例：v4 通配收到 IPv6 的源和目的地址，必须返回 None。
        let v4_wild = [member(IpAddress::v4(0, 0, 0, 0), true, 2)];
        let from_v6 = IpEndpoint::new(v6, 40002);
        assert_eq!(udp_target(&v4_wild, from_v6, v6), None);
    }

    /// 待接受判定：握手中的不算建好，已建立和收到 FIN 的算建好。
    #[test]
    fn acceptable_covers_close_wait() {
        assert!(!is_acceptable(tcp::State::Listen));
        assert!(!is_acceptable(tcp::State::SynReceived));
        assert!(!is_acceptable(tcp::State::Closed));
        assert!(is_acceptable(tcp::State::Established));
        assert!(is_acceptable(tcp::State::CloseWait));
        assert!(is_acceptable(tcp::State::FinWait1));
        assert!(is_acceptable(tcp::State::LastAck));
    }
}
