#![no_std]
#![no_main]

//! UDP 分流验证：两个 UDP socket 绑同一个本地端口，两个对端各发一条不同载荷，
//! 看数据报落到哪个 socket 上。
//!
//! Linux 上 iperf3 的服务端就是每个流各绑一个 5001 的 UDP socket，靠四元组分流。
//! 这个用例只负责给出"当前内核把报文交给了谁"的事实，不预设结论。

use core::arch::{asm, global_asm};

global_asm!(
    ".section .text.entry",
    ".global _start",
    "_start:",
    "mv a0, sp",
    "tail start",
);

const AF_INET: usize = 2;
const SOCK_DGRAM: usize = 2;
const PORT: u16 = 5025;
const PORT_CONNECTED: u16 = 5026;
const PEER_ONE: u16 = 40001;
const PEER_TWO: u16 = 40002;
const LOCAL: [u8; 4] = [127, 0, 0, 1];
const O_NONBLOCK: usize = 0x800;
const F_GETFL: usize = 3;
const F_SETFL: usize = 4;
const POLLIN: i16 = 1;

fn syscall(number: usize, args: [usize; 6]) -> isize {
    let result: isize;
    unsafe {
        asm!("ecall", inlateout("a0") args[0] => result, in("a1") args[1], in("a2") args[2],
             in("a3") args[3], in("a4") args[4], in("a5") args[5], in("a7") number);
    }
    result
}

fn call(number: usize, a: usize, b: usize, c: usize) -> isize {
    syscall(number, [a, b, c, 0, 0, 0])
}

fn print(text: &str) {
    call(64, 1, text.as_ptr() as usize, text.len());
}

fn print_code(prefix: &str, value: isize) {
    let mut buf = [0u8; 80];
    let mut len = 0;
    for byte in prefix.as_bytes() {
        buf[len] = *byte;
        len += 1;
    }
    let mut digits = [0u8; 20];
    let mut count = 0;
    let negative = value < 0;
    let mut rest = value.unsigned_abs();
    if rest == 0 {
        digits[0] = b'0';
        count = 1;
    }
    while rest > 0 {
        digits[count] = b'0' + (rest % 10) as u8;
        rest /= 10;
        count += 1;
    }
    if negative {
        buf[len] = b'-';
        len += 1;
    }
    while count > 0 {
        count -= 1;
        buf[len] = digits[count];
        len += 1;
    }
    buf[len] = b'\n';
    call(64, 1, buf.as_ptr() as usize, len + 1);
}

fn exit(code: usize) -> ! {
    call(93, code, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

fn fork() -> isize {
    call(220, 17, 0, 0)
}

fn wait(pid: isize) -> i32 {
    let mut status = -1i32;
    let _ = call(260, pid as usize, (&mut status as *mut i32) as usize, 0);
    status
}

fn nanosleep(millis: usize) {
    let request = (millis / 1000) as u64;
    let remainder = ((millis % 1000) * 1_000_000) as u64;
    let mut spec = [0u8; 16];
    spec[..8].copy_from_slice(&request.to_le_bytes());
    spec[8..].copy_from_slice(&remainder.to_le_bytes());
    call(101, spec.as_ptr() as usize, 0, 0);
}

fn sockaddr(port: u16) -> [u8; 16] {
    let mut addr = [0u8; 16];
    addr[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    addr[2..4].copy_from_slice(&port.to_be_bytes());
    addr[4..8].copy_from_slice(&LOCAL);
    addr
}

fn sockaddr_at(port: u16) -> [u8; 16] {
    let mut addr = [0u8; 16];
    addr[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    addr[2..4].copy_from_slice(&port.to_be_bytes());
    addr[4..8].copy_from_slice(&LOCAL);
    addr
}

fn dgram() -> isize {
    call(198, AF_INET, SOCK_DGRAM, 0)
}

fn bind(fd: isize, addr: &[u8; 16]) -> isize {
    call(200, fd as usize, addr.as_ptr() as usize, addr.len())
}

fn connect(fd: isize, addr: &[u8; 16]) -> isize {
    call(203, fd as usize, addr.as_ptr() as usize, addr.len())
}

fn sendto(fd: isize, data: &[u8], addr: &[u8; 16]) -> isize {
    syscall(
        206,
        [
            fd as usize,
            data.as_ptr() as usize,
            data.len(),
            0,
            addr.as_ptr() as usize,
            addr.len(),
        ],
    )
}

fn recvfrom(fd: isize, data: &mut [u8]) -> isize {
    let mut addr = [0u8; 16];
    let mut len = 16i32;
    let n = syscall(
        207,
        [
            fd as usize,
            data.as_ptr() as usize,
            data.len(),
            0,
            (&mut addr as *mut [u8; 16]) as usize,
            (&mut len as *mut i32) as usize,
        ],
    );
    n
}

fn set_nonblocking(fd: isize) {
    let flags = call(25, fd as usize, F_GETFL, 0) as usize;
    let _ = call(25, fd as usize, F_SETFL, flags | O_NONBLOCK);
}

fn poll_in(fd: isize, timeout: i32) -> i16 {
    let mut entry = [0u8; 8];
    entry[..4].copy_from_slice(&(fd as i32).to_le_bytes());
    entry[4..6].copy_from_slice(&POLLIN.to_le_bytes());
    let mut spec = [0u8; 16];
    spec[..8].copy_from_slice(&(timeout as i64).to_le_bytes());
    let n = syscall(73, [entry.as_ptr() as usize, 1, spec.as_ptr() as usize, 0, 0, 0]);
    if n <= 0 {
        return 0;
    }
    i16::from_le_bytes([entry[6], entry[7]])
}

fn name_of(fd: isize) -> &'static str {
    if fd == FIRST.load(core::sync::atomic::Ordering::Relaxed) {
        "A"
    } else {
        "B"
    }
}

static FIRST: core::sync::atomic::AtomicIsize = core::sync::atomic::AtomicIsize::new(-1);

/// 收一轮：把两个 socket 上能读到的报文都读出来并打印。
fn drain(tag: &str) {
    for slot in 0..2 {
        let fd = if slot == 0 {
            FIRST.load(core::sync::atomic::Ordering::Relaxed)
        } else {
            OTHER.load(core::sync::atomic::Ordering::Relaxed)
        };
        let mut buffer = [0u8; 16];
        loop {
            let n = recvfrom(fd, &mut buffer);
            if n <= 0 {
                break;
            }
            let name = name_of(fd);
            let payload = core::str::from_utf8(&buffer[..n as usize]).unwrap_or("?");
            print("udp: ");
            print(tag);
            print(" socket ");
            print(name);
            print(" got ");
            print(payload);
            print("\n");
        }
    }
}

static OTHER: core::sync::atomic::AtomicIsize = core::sync::atomic::AtomicIsize::new(-1);

fn server() -> ! {
    let addr = sockaddr(PORT);
    let a = dgram();
    let b = dgram();
    if a < 0 || b < 0 {
        print("udp: socket failed\n");
        exit(1);
    }
    FIRST.store(a, core::sync::atomic::Ordering::Relaxed);
    OTHER.store(b, core::sync::atomic::Ordering::Relaxed);
    let ra = bind(a, &addr);
    let rb = bind(b, &addr);
    print_code("udp: bind A rc=", ra);
    print_code("udp: bind B rc=", rb);
    if ra != 0 {
        print("udp: first bind failed\n");
        exit(1);
    }
    set_nonblocking(a);
    set_nonblocking(b);

    // 等两个对端都把报文发出来。
    nanosleep(200);
    print("udp: drain begin\n");
    drain("pre");
    // 再看一轮，确认没有迟到的报文。
    let _ = poll_in(a, 50);
    let _ = poll_in(b, 50);
    drain("late");
    print("udp: drain end\n");
    exit(0);
}


/// iperf3 的实际顺序：服务端每个流各 socket + bind 同一端口，再按流 connect 到对端。
/// 两条流必须各收各的，不能串。
fn connected_server() -> ! {
    let addr = sockaddr_at(PORT_CONNECTED);
    let a = dgram();
    let b = dgram();
    if a < 0 || b < 0 {
        print("udp: connected socket failed\n");
        exit(1);
    }
    if bind(a, &addr) != 0 || bind(b, &addr) != 0 {
        print("udp: connected bind failed\n");
        exit(1);
    }
    if connect(a, &sockaddr_at(PEER_ONE)) != 0 {
        print("udp: connect A failed\n");
        exit(1);
    }
    if connect(b, &sockaddr_at(PEER_TWO)) != 0 {
        print("udp: connect B failed\n");
        exit(1);
    }
    print("udp: connected ready\n");
    set_nonblocking(a);
    set_nonblocking(b);

    // 第一条流：只应该收到 one。
    nanosleep(220);
    let mut buffer = [0u8; 16];
    let n = recvfrom(a, &mut buffer);
    if n <= 0 {
        print("udp: conn A got nothing\n");
        exit(1);
    }
    print("udp: conn A got ");
    print(core::str::from_utf8(&buffer[..n as usize]).unwrap_or("?"));
    print("\n");
    // 关掉 A 之后，B 那条流还要能继续收。
    let _ = call(57, a as usize, 0, 0);
    print("udp: conn A closed\n");

    nanosleep(400);
    let mut buffer = [0u8; 16];
    let n = recvfrom(b, &mut buffer);
    if n <= 0 {
        print("udp: conn B got nothing after close\n");
        exit(1);
    }
    print("udp: conn B got ");
    print(core::str::from_utf8(&buffer[..n as usize]).unwrap_or("?"));
    print(" after close\n");
    print("udp: connected drain end\n");
    exit(0);
}

fn connected_client(local_port: u16, payload: &[u8]) -> ! {
    nanosleep(if local_port == PEER_ONE { 60 } else { 500 });
    let fd = dgram();
    if fd < 0 {
        print("udp: conn client socket failed\n");
        exit(1);
    }
    // 先绑固定本地端口，服务端才能按四元组 connect。
    if bind(fd, &sockaddr_at(local_port)) != 0 {
        print("udp: conn client bind failed\n");
        exit(1);
    }
    let target = sockaddr_at(PORT_CONNECTED);
    print_code("udp: conn client sent ", sendto(fd, payload, &target));
    nanosleep(200);
    exit(0);
}

fn client(tag: u8, payload: &[u8]) -> ! {
    nanosleep(60 + tag as usize * 20);
    let fd = dgram();
    if fd < 0 {
        print("udp: client socket failed\n");
        exit(1);
    }
    let target = sockaddr(PORT);
    let sent = sendto(fd, payload, &target);
    print_code("udp: client sent bytes ", sent);
    nanosleep(200);
    exit(0);
}

#[unsafe(no_mangle)]
pub extern "C" fn start(_sp: usize) -> ! {
    let server_pid = fork();
    if server_pid == 0 {
        server();
    }
    let connected_pid = fork();
    if connected_pid == 0 {
        connected_server();
    }
    let conn_one = fork();
    if conn_one == 0 {
        connected_client(PEER_ONE, b"one");
    }
    let conn_two = fork();
    if conn_two == 0 {
        connected_client(PEER_TWO, b"two");
    }
    let first = fork();
    if first == 0 {
        client(1, b"alpha");
    }
    let second = fork();
    if second == 0 {
        client(2, b"beta");
    }
    let mut failed = 0;
    for pid in [server_pid, connected_pid, conn_one, conn_two, first, second] {
        if wait(pid) != 0 {
            failed += 1;
        }
    }
    print_code("udp: failed children ", failed);
    if failed == 0 {
        print("udp: DONE\n");
        exit(0);
    }
    exit(1);
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    print("udp: panic\n");
    exit(1);
}
