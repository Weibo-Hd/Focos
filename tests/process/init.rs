#![no_std]
#![no_main]

use core::arch::{asm, global_asm};

global_asm!(
    ".section .text.entry",
    ".global _start",
    "_start:",
    "mv a0, sp",
    "tail start",
    ".global clone_worker",
    "clone_worker:",
    "li a7, 220",
    "ecall",
    "bnez a0, 1f",
    "tail runtime_thread",
    "1: ret",
    // vfork 子进程复用父栈，只在寄存器中运行到 exit。
    ".global check_vfork",
    "check_vfork:",
    "mv t0, a0",
    "li a0, 0x4111",
    "li a1, 0",
    "li a2, 0",
    "li a3, 0",
    "li a4, 0",
    "li a7, 220",
    "ecall",
    "bnez a0, 1f",
    "li t1, 57",
    "sb t1, 0(t0)",
    "li a0, 24",
    "li a7, 93",
    "ecall",
    "unimp",
    "1: ret",
    // 两个进程使用不同标记。覆盖用户 tp、调用者和被调用者浮点寄存器及 fcsr。
    ".global check_registers",
    "check_registers:",
    "addi sp, sp, -32",
    "sd tp, 0(sp)",
    "fsd fs0, 8(sp)",
    "frcsr t0",
    "sd t0, 16(sp)",
    "sd a0, 24(sp)",
    "mv tp, a0",
    "mv t6, a0",
    "fmv.d.x ft0, a0",
    "fmv.d.x fs0, a0",
    "fscsr a0",
    "li a7, 124",
    "ecall",
    "rdtime t0",
    "li t1, 400000",
    "add t1, t0, t1",
    "2: rdtime t0",
    "bltu t0, t1, 2b",
    "ld t0, 24(sp)",
    "li a0, 0",
    "bne tp, t0, 3f",
    "bne t6, t0, 3f",
    "fmv.x.d t1, ft0",
    "bne t1, t0, 3f",
    "fmv.x.d t1, fs0",
    "bne t1, t0, 3f",
    "frcsr t1",
    "bne t1, t0, 3f",
    "li a0, 1",
    "3: ld t0, 16(sp)",
    "fscsr t0",
    "fld fs0, 8(sp)",
    "ld tp, 0(sp)",
    "addi sp, sp, 32",
    "ret",
);

unsafe extern "C" {
    fn clone_worker(flags: usize, sp: usize, ptid: usize, tls: usize, ctid: usize) -> isize;
    fn check_vfork(shared: *mut u8) -> isize;
    fn check_registers(tag: usize) -> usize;
}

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

fn write(fd: usize, data: &[u8]) -> isize {
    call(64, fd, data.as_ptr() as usize, data.len())
}

fn read(fd: usize, data: &mut [u8]) -> isize {
    call(63, fd, data.as_mut_ptr() as usize, data.len())
}

fn exit(code: usize) -> ! {
    call(93, code, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    write(2, b"user: assertion failed\n");
    exit(111)
}

fn fork() -> isize {
    let pid = call(220, 17, 0, 0);
    assert!(pid >= 0);
    pid
}

fn check_group_cleanup() -> ! {
    const CWD: usize = (-100isize) as usize;
    const ROUND_ONE: &core::ffi::CStr = c"/cleanup-round1";
    const MARKERS: [&core::ffi::CStr; 2] = [c"/tmp/group-marker", c"/dev/shm/group-marker"];
    let round = call(56, CWD, ROUND_ONE.as_ptr() as usize, 0);
    for path in MARKERS {
        assert_eq!(call(56, CWD, path.as_ptr() as usize, 0), -2);
    }
    if round >= 0 {
        assert_eq!(call(57, round as usize, 0, 0), 0);
        write(1, b"user: inter-group cleanup verified PASS\n");
        exit(0);
    }
    assert_eq!(round, -2);
    for path in core::iter::once(ROUND_ONE).chain(MARKERS) {
        let fd = syscall(56, [CWD, path.as_ptr() as usize, 0xc1, 0o600, 0, 0]);
        assert!(fd >= 0);
        assert_eq!(write(fd as usize, b"stale"), 5);
        assert_eq!(call(57, fd as usize, 0, 0), 0);
    }

    let id = call(194, 0, 4096, 0o1600);
    assert!(id > 0);
    let addr = call(196, id as usize, 0, 0);
    assert!(addr > 0);
    let marker = addr as *mut u8;
    unsafe { marker.write_volatile(b'S') };

    let mut pipe = [-1i32; 2];
    assert_eq!(call(59, pipe.as_mut_ptr() as usize, 0, 0), 0);
    let [rd, wr] = pipe.map(|fd| fd as usize);
    if fork() == 0 {
        // 先确认子进程能访问继承的映射，再保留映射等待内核回收。
        let inherited = unsafe { marker.read_volatile() };
        assert_eq!(write(wr, &[inherited]), 1);
        loop {
            core::hint::spin_loop();
        }
    }
    assert_eq!(call(57, wr, 0, 0), 0);
    let mut inherited = [0];
    assert_eq!(read(rd, &mut inherited), 1);
    assert_eq!(inherited, *b"S");
    write(1, b"user: cleanup round 1 spawned background task\n");
    exit(0);
}

fn wait(pid: isize) -> i32 {
    let mut status = -1i32;
    assert_eq!(
        call(260, pid as usize, (&mut status as *mut i32) as usize, 0),
        pid
    );
    status
}

fn check_pipe_writev() {
    let mut pipe = [-1i32; 2];
    assert_eq!(call(59, pipe.as_mut_ptr() as usize, 0x800, 0), 0);
    let [rd, wr] = pipe.map(|n| n as usize);
    let mut bytes = [b'A'; 4096];
    assert_eq!(write(wr, &bytes[..4094]), 4094);
    let iov = [[b"bc".as_ptr() as usize, 2], [b"de".as_ptr() as usize, 2]];
    // 四字节写入须一起提交。管道只剩两个空位时不能写入前半段。
    assert_eq!(call(66, wr, iov.as_ptr() as usize, iov.len()), -11);
    assert_eq!(read(rd, &mut bytes), 4094);
    assert!(bytes[..4094].iter().all(|&byte| byte == b'A'));
    assert_eq!(read(rd, &mut bytes), -11);
    assert_eq!(call(66, wr, iov.as_ptr() as usize, iov.len()), 4);
    assert_eq!(read(rd, &mut bytes), 4);
    assert_eq!(&bytes[..4], b"bcde");
    // 阻塞写在腾出足够空间后重试，父进程先读到完整旧数据，再读到四字节。
    bytes.fill(b'A');
    assert_eq!(write(wr, &bytes[..4094]), 4094);
    assert_eq!(call(25, wr, 4, 0), 0);
    let child = fork();
    if child == 0 {
        assert_eq!(call(66, wr, iov.as_ptr() as usize, iov.len()), 4);
        exit(0);
    }
    assert_eq!(call(124, 0, 0, 0), 0);
    assert_eq!(read(rd, &mut bytes), 4094);
    assert_eq!(wait(child), 0);
    let (mut first, mut last) = ([0u8; 2], [0u8; 2]);
    let dst = [
        [first.as_mut_ptr() as usize, 2],
        [last.as_mut_ptr() as usize, 2],
    ];
    assert_eq!(call(65, rd, dst.as_ptr() as usize, dst.len()), 4);
    assert_eq!((&first, &last), (b"bc", b"de"));
    assert_eq!(call(57, wr, 0, 0), 0);
    assert_eq!(call(57, rd, 0, 0), 0);
    assert_eq!(call(66, wr, 0, 0), -9);
    assert_eq!(call(65, rd, 0, 0), -9);
    write(1, b"user: atomic pipe writev\n");
}

fn large_pipe_write(vectored: bool) {
    let mut fds = [0i32; 2];
    assert_eq!(call(59, fds.as_mut_ptr() as usize, 0, 0), 0);
    let [rd, wr] = fds.map(|n| n as usize);
    let data: [u8; 8192] = core::array::from_fn(|i| ((i * 13 + i / 251) % 251) as u8);
    let child = fork();
    if child == 0 {
        assert_eq!(call(57, wr, 0, 0), 0);
        let mut buf = [0; 971];
        let mut offset = 0;
        loop {
            let n = read(rd, &mut buf);
            if n == 0 {
                break;
            }
            assert!(n > 0);
            let end = offset + n as usize;
            assert_eq!(&buf[..n as usize], &data[offset..end]);
            offset = end;
        }
        assert_eq!(offset, data.len());
        exit(0);
    }
    assert_eq!(call(57, rd, 0, 0), 0);
    let written = if vectored {
        let iov = [
            [data.as_ptr() as usize, 1733],
            [0, 0],
            [data[1733..].as_ptr() as usize, 4711],
            [data[6444..].as_ptr() as usize, 1748],
        ];
        call(66, wr, iov.as_ptr() as usize, iov.len())
    } else {
        write(wr, &data)
    };
    assert_eq!(call(57, wr, 0, 0), 0);
    let status = wait(child);
    assert_eq!(written, 8192);
    assert_eq!(status, 0);
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

/// 宿主在每个等待点从 QEMU 串口送入一个字节。
fn check_console() {
    let open = |name: &core::ffi::CStr, flags| {
        let fd = call(56, (-100isize) as usize, name.as_ptr() as usize, flags);
        assert!(fd >= 0);
        fd as usize
    };
    let tty = open(c"/dev/tty", 2);
    let console = open(c"/dev/console", 0x800);
    let mut byte = [0];
    assert_eq!(read(console, &mut byte), -11);
    assert_eq!(read(1, &mut byte), -9);
    assert_eq!(call(62, tty, 0, 1), -29);
    let zero_time = [0u64; 2];
    let poll = |fds: &mut [PollFd], timeout| {
        syscall(73, [fds.as_mut_ptr() as usize, fds.len(), timeout, 0, 8, 0])
    };
    let entry = |fd, events| PollFd {
        fd,
        events,
        revents: -1,
    };
    let mut fds = [entry(0, 1), entry(tty as i32, 1), entry(console as i32, 1)];
    assert_eq!(poll(&mut fds, zero_time.as_ptr() as usize), 0);
    let mut output = [entry(tty as i32, 5), entry(1, 5), entry(0, 4)];
    assert_eq!(poll(&mut output, zero_time.as_ptr() as usize), 2);
    assert_eq!(output.map(|fd| fd.revents), [4, 4, 0]);
    let select = |bits: &mut u64, timeout| {
        syscall(72, [tty + 1, bits as *mut u64 as usize, 0, 0, timeout, 0])
    };
    let mut bits = 1u64 << tty;
    assert_eq!(select(&mut bits, zero_time.as_ptr() as usize), 0);
    assert_eq!(bits, 0);

    write(1, b"user: tty ppoll waiting\n");
    // 只用重新打开的 tty 等待，防止标准输入掩盖丢失的唤醒源。
    assert_eq!(poll(&mut fds[1..2], 0), 1);
    assert_eq!(poll(&mut fds, zero_time.as_ptr() as usize), 3);
    assert_eq!(fds.map(|fd| fd.revents), [1, 1, 1]);
    assert_eq!(read(console, &mut byte), 1);
    assert_eq!(byte, *b"P");
    assert_eq!(read(console, &mut byte), -11);

    write(1, b"user: tty pselect waiting\n");
    bits = 1u64 << tty;
    assert_eq!(select(&mut bits, 0), 1);
    assert_eq!(bits, 1 << tty);
    assert_eq!(read(0, &mut byte), 1);
    assert_eq!(byte, *b"S");

    write(1, b"user: tty read waiting\n");
    let mut line = [0; 8];
    assert_eq!(read(tty, &mut line), 1);
    assert_eq!(line[0], b'\n');
    assert_eq!(read(console, &mut byte), -11);
    let null = open(c"/dev/null", 2);
    assert_eq!(read(null, &mut byte), 0);
    let mut block = [0xa5u8; 8192];
    assert_eq!(write(null, &block), 8192);
    assert_eq!(read(open(c"/dev/zero", 0), &mut block), 8192);
    assert!(block.iter().all(|&byte| byte == 0));
    let dev = open(c"/dev", 0x10000);
    let mut entries = [0u8; 256];
    let size = call(61, dev, entries.as_mut_ptr() as usize, entries.len());
    assert!(size > 0);
    for name in [b"tty\0".as_slice(), b"console\0"] {
        assert!(
            entries[..size as usize]
                .windows(name.len())
                .any(|s| s == name)
        );
    }
    write(1, b"user: shared console input PASS\n");
}

fn check_pipe_edges() {
    let mut pipe = [0i32; 2];
    assert_eq!(call(59, pipe.as_mut_ptr() as usize, 0x800, 0), 0);
    let [rd, wr] = pipe.map(|fd| fd as usize);
    let data = [0x5a; 8192];
    assert_eq!(write(wr, &data), 4096);
    assert_eq!(write(wr, &data), -11);
    let mut p = PollFd {
        fd: wr as i32,
        events: 4,
        revents: -1,
    };
    let mut zero = [0u64; 2];
    let mut poll = |p: &mut PollFd| {
        syscall(
            73,
            [
                p as *mut PollFd as usize,
                1,
                (&raw mut zero) as usize,
                0,
                8,
                0,
            ],
        )
    };
    assert_eq!(poll(&mut p), 0);
    assert_eq!(read(rd, &mut [0; 4096]), 4096);
    assert_eq!(poll(&mut p), 1);
    assert_eq!(p.revents, 4);
    let page = syscall(222, [0, 8192, 3, 0x22, usize::MAX, 0]) as usize;
    assert!((page as isize) > 0);
    assert_eq!(call(226, page + 4096, 4096, 0), 0);
    assert_eq!(write(wr, b"Q"), 1);
    // 实际只会读一个字节，后一字节落在保护页不能使这次短读失败。
    assert_eq!(call(63, rd, page + 4095, 2), 1);
    assert_eq!(unsafe { *((page + 4095) as *const u8) }, b'Q');
    assert_eq!(call(215, page, 8192, 0), 0);
    assert_eq!(call(25, wr, 4, 0), 0);
    let ignore = [1usize, 0, 0];
    assert_eq!(syscall(134, [13, ignore.as_ptr() as usize, 0, 8, 0, 0]), 0);
    let child = fork();
    if child == 0 {
        call(57, wr, 0, 0);
        let mut input = PollFd {
            fd: rd as i32,
            events: 1,
            revents: 0,
        };
        assert_eq!(syscall(73, [(&raw mut input) as usize, 1, 0, 0, 8, 0]), 1);
        // 已经有一页数据。保持缓冲区全满直到读端关闭。
        call(57, rd, 0, 0);
        exit(0);
    }
    call(57, rd, 0, 0);
    assert_eq!(write(wr, &data), 4096);
    assert_eq!(wait(child), 0);
    assert_eq!(write(wr, b"x"), -32);
    p.events = 0;
    assert_eq!(poll(&mut p), 1);
    assert_eq!(p.revents, 8);
    call(57, wr, 0, 0);
}

fn check_poll() {
    let mut fds = [0i32; 2];
    assert_eq!(call(59, fds.as_mut_ptr() as usize, 0, 0), 0);
    let [rd, wr] = fds.map(|n| n as usize);
    let mut p = [
        PollFd {
            fd: fds[0],
            events: 1,
            revents: -1,
        },
        PollFd {
            fd: -1,
            events: 1,
            revents: -1,
        },
        PollFd {
            fd: 999,
            events: 0,
            revents: -1,
        },
    ];
    let ppoll = |p: &mut [PollFd], timeout| {
        syscall(73, [p.as_mut_ptr() as usize, p.len(), timeout, 0, 8, 0])
    };
    let mut zero = [0u64; 2];
    assert_eq!(ppoll(&mut p, zero.as_mut_ptr() as usize), 1);
    assert_eq!((p[0].revents, p[1].revents, p[2].revents), (0, 0, 32));
    let mut rset = 1u64 << rd;
    let mut wset = 1u64 << wr;
    let temp_mask = 1u64 << 12;
    let packed = [(&raw const temp_mask) as usize, 8];
    assert_eq!(
        syscall(
            72,
            [
                wr + 1,
                (&raw mut rset) as usize,
                (&raw mut wset) as usize,
                0,
                zero.as_mut_ptr() as usize,
                packed.as_ptr() as usize
            ]
        ),
        1
    );
    assert_eq!((rset, wset), (0, 1 << wr));
    let mut restored = u64::MAX;
    assert_eq!(
        syscall(135, [2, 0, (&raw mut restored) as usize, 8, 0, 0]),
        0
    );
    assert_eq!(restored, 0);
    let child = fork();
    if child == 0 {
        call(57, rd, 0, 0);
        assert_eq!(write(wr, b"x"), 1);
        exit(0);
    }
    call(57, wr, 0, 0);
    assert_eq!(ppoll(&mut p[..1], 0), 1);
    assert_ne!(p[0].revents & 1, 0);
    assert_eq!(wait(child), 0);
    assert_eq!(ppoll(&mut p[..1], 0), 1);
    assert_eq!(p[0].revents, 1 | 16);
    assert_eq!(read(rd, &mut [0]), 1);
    p[0].events = 0;
    assert_eq!(ppoll(&mut p[..1], 0), 1);
    assert_eq!(p[0].revents, 16);
    let mut bits = 1u64 << rd;
    assert_eq!(
        syscall(72, [rd + 1, (&raw mut bits) as usize, 0, 0, 0, 0]),
        1
    );
    assert_eq!(bits, 1u64 << rd);
    call(57, rd, 0, 0);
    assert_eq!(
        syscall(72, [rd + 1, (&raw mut bits) as usize, 0, 0, 0, 0]),
        -9
    );
    let mut timeout = [0i64, 3_000_000];
    let before = ticks();
    assert_eq!(ppoll(&mut [], timeout.as_mut_ptr() as usize), 0);
    assert!(ticks() - before >= 30_000); // QEMU virt 的时钟为 10 MHz。
    assert_eq!(timeout, [0, 0]);
}

fn check_byte_exec() {
    assert_eq!(call(221, c"/long-shebang".as_ptr() as usize, 0, 0), -8);
    for path in [c"/init", c"/byte-script", c"/no-newline"] {
        let child = fork();
        if child == 0 {
            let args = [
                path.as_ptr() as usize,
                b"arg\xff\0".as_ptr() as usize,
                c"".as_ptr() as usize,
                0,
            ];
            let env = [b"X=\x80\xff\0".as_ptr() as usize, 0];
            syscall(
                221,
                [
                    path.as_ptr() as usize,
                    args.as_ptr() as usize,
                    env.as_ptr() as usize,
                    0,
                    0,
                    0,
                ],
            );
            exit(115);
        }
        assert_eq!(wait(child), 38 << 8);
    }
}

fn exec_with_arg(path: &core::ffi::CStr, arg: &core::ffi::CStr) -> ! {
    let name = path.as_ptr() as usize;
    let argv = [name, arg.as_ptr() as usize, 0];
    call(221, name, argv.as_ptr() as usize, 0);
    exit(115);
}

fn exec_check(path: &core::ffi::CStr, arg: &core::ffi::CStr, expected: i32) {
    let child = fork();
    if child == 0 {
        exec_with_arg(path, arg);
    }
    assert_eq!(wait(child), expected << 8);
}

fn check_exec_credentials() {
    const CWD: usize = (-100isize) as usize;
    const INVALID: usize = 0xdead_beef;
    const MOUNT: &core::ffi::CStr = c"/tmp/exec-creds";
    const ELF: &core::ffi::CStr = c"/tmp/exec-creds/image";
    let dir = MOUNT.as_ptr() as usize;
    assert_eq!(call(97, 0x20000, 0, 0), 0); // CLONE_NEWNS
    assert_eq!(call(34, CWD, dir, 0o755), 0);
    assert_eq!(
        syscall(
            40,
            [
                c"none".as_ptr() as usize,
                dir,
                c"tmpfs".as_ptr() as usize,
                0,
                0,
                0
            ]
        ),
        0
    );
    let input = call(56, CWD, c"/init".as_ptr() as usize, 0);
    let output = syscall(56, [CWD, ELF.as_ptr() as usize, 0xc1, 0o700, 0, 0]);
    assert!(input >= 0 && output >= 0);
    let mut bytes = [0; 4096];
    loop {
        let n = read(input as usize, &mut bytes);
        assert!(n >= 0);
        if n == 0 {
            break;
        }
        assert_eq!(write(output as usize, &bytes[..n as usize]), n);
    }
    assert_eq!(call(55, output as usize, 0, 200), 0); // fchown
    assert_eq!(call(52, output as usize, 0o6750, 0), 0); // fchmod
    assert_eq!(call(57, output as usize, 0, 0), 0);
    assert_eq!(call(57, input as usize, 0, 0), 0);

    assert_eq!(call(159, 0, INVALID, 0), 0);
    assert_eq!(call(158, 1, INVALID, 0), 0);
    assert_eq!(call(159, usize::MAX, INVALID, 0), -22);
    assert_eq!(call(159, 1, INVALID, 0), -14);
    let groups = [300u32, 100, 300, 200];
    assert_eq!(call(159, 4, groups.as_ptr() as usize, 0), 0);
    assert_eq!(call(159, 1, [u32::MAX].as_ptr() as usize, 0), -22);
    assert_eq!(call(158, 0, INVALID, 0), 4);
    assert_eq!(call(158, 3, INVALID, 0), -22);
    assert_eq!(call(158, 4, INVALID, 0), -14);
    assert_eq!(call(158, usize::MAX, INVALID, 0), -22);

    for (no_new_privs, nosuid) in [(false, false), (true, false), (false, true)] {
        let mount_flags = 0x20 | if nosuid { 2 } else { 0 }; // MS_REMOUNT | MS_NOSUID
        assert_eq!(syscall(40, [0, dir, 0, mount_flags, 0, 0]), 0);
        let mut stats = [0u64; 15];
        assert_eq!(call(43, dir, stats.as_mut_ptr() as usize, 0), 0);
        assert_eq!(stats[10], 0x20 | (u64::from(nosuid) << 1));
        let pid = fork();
        if pid == 0 {
            assert_eq!(call(144, 1000, 0, 0), 0); // setgid
            assert_eq!(call(146, 1000, 0, 0), 0); // setuid
            assert_eq!(call(167, 3, 0, 0), 0);
            for size in [0, 70000, usize::MAX] {
                assert_eq!(call(159, size, INVALID, 0), -1);
            }
            if no_new_privs {
                assert_eq!(call(167, 38, 1, 0), 0);
            }
            assert_eq!(call(167, 4, 1, 0), 0);
            assert_eq!(call(221, c"/no-exec-image".as_ptr() as usize, 0, 0), -2);
            assert_eq!(call(221, c"/broken".as_ptr() as usize, 0, 0), -8);
            assert_eq!(call(167, 3, 0, 0), 1);
            assert_eq!(call(175, 0, 0, 0), 1000);
            exec_with_arg(
                ELF,
                if no_new_privs || nosuid {
                    c"creds-plain"
                } else {
                    c"creds-setid"
                },
            );
        }
        assert_eq!(wait(pid), 0);
    }
    assert_eq!(call(39, dir, 0, 0), 0); // umount2
    assert_eq!(call(35, CWD, dir, 0x200), 0);
}

fn check_exec_credential_result(elevated: bool) -> ! {
    const CWD: usize = (-100isize) as usize;
    let mut groups = [0u32; 4];
    assert_eq!(call(158, groups.len(), groups.as_mut_ptr() as usize, 0), 4);
    assert_eq!(groups, [100, 200, 300, 300]);
    assert_eq!(call(174, 0, 0, 0), 1000);
    assert_eq!(call(176, 0, 0, 0), 1000);
    assert_eq!(call(175, 0, 0, 0), if elevated { 0 } else { 1000 });
    assert_eq!(call(177, 0, 0, 0), if elevated { 200 } else { 1000 });
    assert_eq!(call(167, 3, 0, 0), isize::from(!elevated));

    let fd = call(56, CWD, c"/proc/self/status".as_ptr() as usize, 0);
    assert!(fd >= 0);
    let mut text = [0; 256];
    let len = read(fd as usize, &mut text);
    assert!(len > 0);
    let text = core::str::from_utf8(&text[..len as usize]).unwrap();
    assert!(text.starts_with("Name:\timage\n"));
    assert!(text.contains("\nGroups:\t100 200 300 300 \n"));
    let exe = c"/proc/1/exe".as_ptr() as usize;
    let mut link = [0; 16];
    let link_len = syscall(78, [CWD, exe, link.as_mut_ptr() as usize, link.len(), 0, 0]);
    let other = call(56, CWD, exe, 0);
    let mut stat = [0u8; 128];
    let stat_result = syscall(79, [CWD, exe, stat.as_mut_ptr() as usize, 0, 0, 0]);
    if elevated {
        assert!(text.contains("\nUid:\t1000\t0\t0\t0\nGid:\t1000\t200\t200\t200\n"));
        assert_eq!(link_len, 5);
        assert_eq!(&link[..5], b"/init");
        assert!(other >= 0);
        assert_eq!(stat_result, 0);
    } else {
        assert!(text.contains("\nUid:\t1000\t1000\t1000\t1000\nGid:\t1000\t1000\t1000\t1000\n"));
        assert_eq!((link_len, other, stat_result), (-13, -13, -13));
        assert_eq!(call(221, exe, 0, 0), -13);
    }
    let mounts = call(56, CWD, c"/proc/1/mounts".as_ptr() as usize, 0);
    assert!(mounts >= 0);
    let mut mount_text = [0; 1024];
    let n = read(mounts as usize, &mut mount_text);
    assert!(n > 0);
    let mounts = core::str::from_utf8(&mount_text[..n as usize]).unwrap();
    assert!(mounts.contains(" /tmp tmpfs rw "));
    assert!(!mounts.contains(" /tmp/exec-creds "));
    exit(0);
}

fn bind_suite_and_exec(lib: &core::ffi::CStr, app: &core::ffi::CStr) {
    const CLONE_NEWNS: usize = 0x0002_0000;
    const MS_BIND: usize = 4096;
    let child = fork();
    if child == 0 {
        assert_eq!(call(97, CLONE_NEWNS, 0, 0), 0);
        assert_eq!(
            syscall(
                40,
                [
                    lib.as_ptr() as usize,
                    c"/lib".as_ptr() as usize,
                    0,
                    MS_BIND,
                    0,
                    0
                ]
            ),
            0
        );
        exec_with_arg(app, c"suite");
    }
    assert_eq!(wait(child), 40 << 8);
}

fn check_suite_id(expected: u8) {
    const CWD: usize = (-100isize) as usize;
    let fd = call(56, CWD, c"/lib/suite-id".as_ptr() as usize, 0);
    assert!(fd >= 0);
    let mut id = [0];
    assert_eq!(read(fd as usize, &mut id), 1);
    assert_eq!(id, [expected]);
    assert_eq!(call(57, fd as usize, 0, 0), 0);
}

// 将 statfs 给出的容量与临时盘大小对照；utimensat 写入的时间由宿主再读一次。
fn check_fs_metadata(dir: usize) {
    const CWD: usize = (-100isize) as usize;
    let mut stats = [0u64; 15];
    let mut by_fd = [0u64; 15];
    assert_eq!(
        call(43, c"/".as_ptr() as usize, stats.as_mut_ptr() as usize, 0),
        0
    );
    assert_eq!(call(44, dir, by_fd.as_mut_ptr() as usize, 0), 0);
    assert_eq!(stats, by_fd);
    assert_eq!(stats[0], 0xef53);
    assert_eq!(stats[1] * stats[2], 16 * 1024 * 1024);
    assert!(0 < stats[4] && stats[4] < stats[3] && stats[3] <= stats[2]);
    assert!(0 < stats[6] && stats[6] < stats[5]);
    assert_eq!(stats[10] & 1, 0);
    assert_eq!(
        call(
            43,
            c"/proc".as_ptr() as usize,
            stats.as_mut_ptr() as usize,
            0
        ),
        0
    );
    assert_eq!((stats[0], stats[2], stats[10] & 1), (0x9fa0, 0, 1));

    let path = c"times".as_ptr() as usize;
    let fd = syscall(56, [dir, path, 0x42, 0o600, 0, 0]);
    assert!(fd >= 0);
    let fd = fd as usize;
    let times = [1_600_000_000i64, 500_000_000, 1_700_000_001, 999_999_999];
    assert_eq!(call(88, dir, path, times.as_ptr() as usize), 0);
    let times = [1_600_000_001i64, 1, -1, 0x3fff_fffe]; // UTIME_OMIT 保留 mtime。
    assert_eq!(call(88, fd, 0, times.as_ptr() as usize), 0);
    let mut st = [0u64; 16];
    assert_eq!(call(80, fd, st.as_mut_ptr() as usize, 0), 0);
    assert_eq!(&st[9..13], &[1_600_000_001, 0, 1_700_000_001, 0]);
    let invalid = [0i64, 1_000_000_000, 0, 0];
    assert_eq!(call(88, fd, 0, invalid.as_ptr() as usize), -22);
    let overflow = [i64::MAX, 0, 0, 0];
    assert_eq!(call(88, fd, 0, overflow.as_ptr() as usize), -75);
    let omit = [0i64, 0x3fff_fffe, 0, 0x3fff_fffe];
    assert_eq!(
        call(
            88,
            CWD,
            c"/absent".as_ptr() as usize,
            omit.as_ptr() as usize
        ),
        0
    );
    assert_eq!(call(57, fd, 0, 0), 0);
}

/// 在可写临时盘通过真正的 Linux 用户 ABI 检查文件和共享映射。
fn check_private_mappings() {
    let fd = call(56, (-100isize) as usize, c"/letters".as_ptr() as usize, 0) as usize;
    let addr = syscall(222, [0, 4096, 3, 2, fd, 0]) as usize;
    let view = syscall(222, [0, 4096, 1, 1, fd, 0]) as usize;
    let p = addr as *mut u8;
    let q = view as *const u8;
    unsafe {
        let first = q.read_volatile();
        assert_eq!(p.read_volatile(), first);
        p.write_volatile(0x72);
        assert_eq!(q.read_volatile(), first);
        assert_eq!(syscall(222, [addr, 4096, 3, 0x100022, 0, 0]), -17);
        assert_eq!(syscall(222, [addr, 4096, 3, 0x12, fd, 1]), -22);
        assert_eq!(p.read_volatile(), 0x72);
        let child = fork();
        if child == 0 {
            // read 需要内核向用户页写回，随后还会直接从用户态写同一页。
            assert_eq!(call(63, fd, addr, 1), 1);
            assert_eq!(p.read_volatile(), first);
            p.write_volatile(0x36);
            exit(0);
        }
        assert_eq!(wait(child), 0);
        assert_eq!(p.read_volatile(), 0x72);
        assert_eq!(q.read_volatile(), first);
        assert_eq!(
            syscall(222, [addr, 4096, 3, 0x32, usize::MAX, 0]),
            addr as isize
        );
        assert_eq!(p.read_volatile(), 0);
    }
    assert_eq!(call(215, addr, 4096, 0), 0);
    assert_eq!(call(215, view, 4096, 0), 0);
}

fn check_mapped_file() {
    const CWD: usize = (-100isize) as usize;
    let open = |dir: usize, path: &core::ffi::CStr, flags: usize| {
        syscall(56, [dir, path.as_ptr() as usize, flags, 0o644, 0, 0])
    };
    let map = |fd: usize, len: usize, prot: usize, offset: usize| {
        syscall(222, [0, len, prot, 1, fd, offset])
    };
    assert_eq!(call(34, CWD, c"/mapped".as_ptr() as usize, 0o755), 0);
    let dir = open(CWD, c"/mapped", 0x10000);
    assert!(dir >= 0);
    let dir = dir as usize;
    // 打开目录和 cwd 均按 inode 跟随改名，原名可以指向另一个目录。
    assert_eq!(call(49, c"/mapped".as_ptr() as usize, 0, 0), 0);
    let rename = |from: &core::ffi::CStr, to: &core::ffi::CStr| {
        syscall(
            38,
            [CWD, from.as_ptr() as usize, CWD, to.as_ptr() as usize, 0, 0],
        )
    };
    assert_eq!(rename(c"/mapped", c"/moved"), 0);
    assert_eq!(call(34, CWD, c"/mapped".as_ptr() as usize, 0o755), 0);
    let mut cwd = [0; 24];
    assert_eq!(call(17, cwd.as_mut_ptr() as usize, cwd.len(), 0), 7);
    assert_eq!(&cwd[..7], b"/moved\0");
    let marker = open(dir, c"marker", 0x42);
    assert!(marker >= 0);
    assert_eq!(open(CWD, c"/mapped/marker", 0), -2);
    assert_eq!(call(57, marker as usize, 0, 0), 0);
    assert_eq!(call(35, dir, c"marker".as_ptr() as usize, 0), 0);
    assert_eq!(call(35, CWD, c"/mapped".as_ptr() as usize, 0x200), 0);
    assert_eq!(
        call(
            36,
            c"/moved".as_ptr() as usize,
            CWD,
            c"/mapped".as_ptr() as usize
        ),
        0
    );
    assert_eq!(call(17, cwd.as_mut_ptr() as usize, cwd.len(), 0), 7);
    assert_eq!(&cwd[..7], b"/moved\0");
    assert_eq!(call(35, CWD, c"/mapped".as_ptr() as usize, 0), 0);
    assert_eq!(rename(c"/moved", c"/mapped"), 0);
    let fd = open(dir, c"first", 0x42);
    assert!(fd >= 0);
    let fd = fd as usize;
    assert_eq!(call(62, fd, i64::MAX as usize, 0), i64::MAX as isize);
    assert_eq!(call(62, fd, 1, 1), -22);
    assert_eq!(call(62, fd, 0, 1), i64::MAX as isize);
    assert_eq!(call(62, fd, 0, 0), 0);
    let seed = [0x57u8; 5000];
    assert_eq!(write(fd, &seed), 5000);
    assert_eq!(
        syscall(
            38,
            [
                dir,
                c"first".as_ptr() as usize,
                dir,
                c"result".as_ptr() as usize,
                0,
                0
            ]
        ),
        0
    );
    // 同一 inode 经两个硬链接打开，仍共享映射与普通 I/O。
    assert_eq!(
        syscall(
            37,
            [
                dir,
                c"result".as_ptr() as usize,
                dir,
                c"alias".as_ptr() as usize,
                0,
                0
            ]
        ),
        0
    );
    let reader = open(dir, c"alias", 0);
    assert!(reader >= 0);
    let reader = reader as usize;
    assert_eq!(call(64, reader, 0, 0), -9); // 零长写也要检查访问模式。
    assert_eq!(call(50, reader, 0, 0), -20);
    assert_eq!(call(50, dir, 0, 0), 0);
    assert_eq!(call(35, dir, c"alias".as_ptr() as usize, 0), 0);
    let mut entries = [0u8; 128];
    assert_eq!(call(61, dir, entries.as_mut_ptr() as usize, 8), -22);
    let n = call(61, dir, entries.as_mut_ptr() as usize, entries.len());
    assert!(n > 0 && entries[..n as usize].windows(7).any(|s| s == b"result\0"));
    assert_eq!(
        call(61, dir, entries.as_mut_ptr() as usize, entries.len()),
        0
    );
    check_fs_metadata(dir);
    // 带尾斜杠的 mkdir 不能沿最终链接在另一处创建目标。
    let mkdir = |path: &core::ffi::CStr| call(34, dir, path.as_ptr() as usize, 0o755);
    assert_eq!(
        call(
            36,
            c"target".as_ptr() as usize,
            dir,
            c"dangling".as_ptr() as usize
        ),
        0
    );
    assert_eq!(mkdir(c"dangling///"), -17);
    assert_eq!(open(dir, c"target", 0), -2);
    assert_eq!(mkdir(c"target/"), 0);
    assert_eq!(mkdir(c"dangling/child/"), 0);
    assert_eq!(mkdir(c"target/child"), -17);
    let detached = open(dir, c"target/child", 0x10000);
    assert!(detached >= 0);
    assert_eq!(call(50, detached as usize, 0, 0), 0);
    assert_eq!(call(35, dir, c"target/child".as_ptr() as usize, 0x200), 0);
    assert_eq!(call(17, cwd.as_mut_ptr() as usize, cwd.len(), 0), -2);
    assert_eq!(call(50, dir, 0, 0), 0);
    assert_eq!(call(57, detached as usize, 0, 0), 0);
    assert_eq!(mkdir(c"//"), -17);
    for (path, expected) in [(c"fresh/", -2), (c"dangling/", -17), (c"result/", -17)] {
        assert_eq!(
            call(36, c"result".as_ptr() as usize, dir, path.as_ptr() as usize),
            expected
        );
        assert_eq!(
            syscall(
                37,
                [
                    dir,
                    c"result".as_ptr() as usize,
                    dir,
                    path.as_ptr() as usize,
                    0,
                    0
                ]
            ),
            expected
        );
    }
    assert_eq!(
        call(36, c"".as_ptr() as usize, dir, c"fresh".as_ptr() as usize),
        -2
    );
    assert_eq!(open(dir, c"fresh", 0x20000), -2);

    let mut pipe = [0i32; 2];
    assert_eq!(call(59, pipe.as_mut_ptr() as usize, 0, 0), 0);
    let null = open(CWD, c"/dev/null", 2);
    assert!(null >= 0);
    for nr in [46, 82, 83] {
        // ftruncate、fsync、fdatasync
        for fd in [0, 1, null as usize, pipe[0] as usize, pipe[1] as usize] {
            assert_eq!(call(nr, fd, 0, 0), -22);
        }
        assert_eq!(call(nr, 999, 0, 0), -9);
    }
    for fd in [null as usize, pipe[0] as usize, pipe[1] as usize] {
        assert_eq!(call(57, fd, 0, 0), 0);
    }
    assert_eq!(call(46, reader, 0, 0), -22);
    assert_eq!(call(46, dir, 0, 0), -22);
    for nr in [82, 83] {
        assert_eq!(call(nr, dir, 0, 0), 0);
        assert_eq!(call(nr, reader, 0, 0), 0);
    }
    write(
        1,
        b"user: directory links, detached cwd and fd errors PASS\n",
    );
    // 文件映射的页和干净副本来自帧分配器，17 MiB 映射不能耗尽 16 MiB 内核堆。
    let large_len = 17 * 1024 * 1024;
    let large = map(fd, large_len, 3, 0);
    assert!(large > 0);
    assert_eq!(unsafe { (large as *const u8).read_volatile() }, b'W');
    assert_eq!(call(215, large as usize, large_len, 0), 0);
    let mapping = map(fd, 8192, 3, 0);
    let alias = map(reader, 4096, 1, 4096);
    assert!(mapping > 0 && alias > 0);
    let addr = mapping as usize;
    let at = (addr + 4096) as *mut u8;
    let second = alias as *const u8;
    assert_eq!(map(reader, 4096, 3, 0), -13);
    assert_eq!(map(fd, 4096, 3, 1), -22);
    assert_eq!(call(226, alias as usize, 4096, 3), -13);
    unsafe {
        assert_eq!(second.read_volatile(), 0x57);
        at.write_volatile(b'A');
        assert_eq!(second.read_volatile(), b'A');
        // 最后一个不足整页的尾部补零，写它不能扩大文件。
        assert_eq!((addr as *const u8).add(5100).read_volatile(), 0);
        (addr as *mut u8).add(5100).write_volatile(99);
    }
    assert_eq!(call(62, reader, 4096, 0), 4096);
    let mut b = [0];
    assert_eq!(read(reader, &mut b), 1);
    assert_eq!(b, [b'A']);
    assert_eq!(call(62, fd, 4096, 0), 4096);
    assert_eq!(write(fd, b"B"), 1);
    assert_eq!(unsafe { second.read_volatile() }, b'B');
    let child = fork();
    if child == 0 {
        unsafe {
            at.write_volatile(b'C');
        }
        exit(0);
    }
    assert_eq!(wait(child), 0);
    assert_eq!(unsafe { second.read_volatile() }, b'C');
    assert_eq!(call(227, addr, 8192, 4), 0);
    assert_eq!(call(62, fd, 0, 2), 5000);
    // 截断后引用越过 EOF 的整页产生 SIGBUS。重新增长不能暴露旧数据。
    assert_eq!(call(46, fd, 4, 0), 0);
    let child = fork();
    if child == 0 {
        unsafe { at.read_volatile() };
        exit(12);
    }
    assert_eq!(wait(child), 7);
    assert_eq!(call(46, fd, 8192, 0), 0);
    assert_eq!(unsafe { second.read_volatile() }, 0);
    assert_eq!(call(215, alias as usize, 4096, 0), 0);
    assert_eq!(call(215, addr + 4096, 4096, 0), 0);
    assert_eq!(call(46, fd, 4, 0), 0);
    assert_eq!(call(57, fd, 0, 0), 0);
    assert_eq!(call(57, reader, 0, 0), 0);
    // fd 已关闭，映射仍持有 inode。解除映射后由宿主机核对实际磁盘字节。
    for (i, &byte) in b"Foc!".iter().enumerate() {
        unsafe {
            (addr as *mut u8).add(i).write_volatile(byte);
        }
    }
    assert_eq!(call(215, addr, 4096, 0), 0);
    let fd = open(dir, c"unlinked", 0x42) as usize;
    assert_eq!(write(fd, b"kept"), 4);
    assert_eq!(call(35, dir, c"unlinked".as_ptr() as usize, 0), 0);
    assert_eq!(open(dir, c"unlinked", 0), -2);
    assert_eq!(call(62, fd, 0, 0), 0);
    let mut kept = [0; 4];
    assert_eq!(read(fd, &mut kept), 4);
    assert_eq!(&kept, b"kept");
    assert_eq!(call(57, fd, 0, 0), 0);
    // 已写时复制的 MAP_PRIVATE 私有副本与文件脱钩，文件扩展或页内截断都不应清零其字节。
    let pfd = open(dir, c"privcopy", 0x42) as usize;
    assert_eq!(write(pfd, b"init"), 4);
    let pmap = syscall(222, [0, 4096, 3, 2, pfd, 0]) as usize;
    let pbyte = unsafe { (pmap as *mut u8).add(16) };
    unsafe {
        pbyte.write_volatile(0x5a);
    }
    assert_eq!(write(pfd, &[b'X'; 32]), 32);
    assert_eq!(unsafe { pbyte.read_volatile() }, 0x5a);
    assert_eq!(call(46, pfd, 8, 0), 0);
    assert_eq!(unsafe { pbyte.read_volatile() }, 0x5a);
    assert_eq!(call(215, pmap, 4096, 0), 0);
    assert_eq!(call(57, pfd, 0, 0), 0);
    assert_eq!(call(35, dir, c"privcopy".as_ptr() as usize, 0), 0);
    assert_eq!(call(57, dir, 0, 0), 0);
    check_vfat_mount();
    check_mount_namespace();
    write(1, b"user: VFS and shared file mappings PASS\n");
}

fn check_mount_namespace() {
    use core::ffi::CStr;
    const CWD: usize = (-100isize) as usize;
    const NEWNS: usize = 0x20000;
    const CLONE_FS: usize = 0x200;
    const BIND: usize = 0x1000;

    let open = |path: &CStr, flags| syscall(56, [CWD, path.as_ptr() as usize, flags, 0o755, 0, 0]);
    let mount = |src: Option<&CStr>, dst: &CStr, fs: Option<&CStr>, flags| {
        syscall(
            40,
            [
                src.map_or(0, |p| p.as_ptr() as usize),
                dst.as_ptr() as usize,
                fs.map_or(0, |p| p.as_ptr() as usize),
                flags,
                0,
                0,
            ],
        )
    };
    let umount = |dst: &CStr| call(39, dst.as_ptr() as usize, 0, 0);
    let read_file = |path: &CStr, buf: &mut [u8]| {
        let fd = open(path, 0);
        assert!(fd >= 0);
        let n = read(fd as usize, buf);
        assert!(n >= 0);
        assert_eq!(call(57, fd as usize, 0, 0), 0);
        n as usize
    };
    let contains = |bytes: &[u8], needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    let mut buf = [0; 1024];
    let n = read_file(c"/proc/cmdline", &mut buf);
    assert_eq!(&buf[..n], b"root=/dev/vda init=/init -- vfs\n");
    assert_eq!(open(c"/dev/vda", 1), -30);
    let raw = open(c"/dev/vda", 0);
    assert!(raw >= 0);
    assert_eq!(call(62, raw as usize, 1024 + 56, 0), 1080);
    assert_eq!(read(raw as usize, &mut buf[..2]), 2);
    assert_eq!(&buf[..2], &[0x53, 0xef]);
    assert_eq!(call(57, raw as usize, 0, 0), 0);

    assert_eq!(call(220, NEWNS | CLONE_FS | 17, 0, 0), -22);
    assert_eq!(call(97, 0, 0, 0), 0);
    let src = c"/tmp/mns-source";
    let dst = c"/tmp/mns-target";
    let file = c"/tmp/mns-source/payload";
    let dst_file = c"/tmp/mns-file";
    for path in [src, dst] {
        assert_eq!(call(34, CWD, path.as_ptr() as usize, 0o755), 0);
    }
    let fd = open(file, 0o101);
    assert!(fd >= 0);
    assert_eq!(write(fd as usize, b"bind"), 4);
    assert_eq!(call(57, fd as usize, 0, 0), 0);
    let fd = open(dst_file, 0o101);
    assert!(fd >= 0);
    assert_eq!(call(57, fd as usize, 0, 0), 0);
    assert_eq!(mount(Some(c"/dev/vda"), dst, Some(c"ext4"), 1), -16);
    assert_eq!(call(49, src.as_ptr() as usize, 0, 0), 0);

    for via_clone in [false, true] {
        let pid = if via_clone {
            call(220, NEWNS | 17, 0, 0)
        } else {
            fork()
        };
        assert!(pid >= 0);
        if pid == 0 {
            if !via_clone {
                assert_eq!(call(97, NEWNS, 0, 0), 0);
            }
            assert_eq!(mount(None, c"/", None, (1 << 18) | 0x4000), 0);
            assert_eq!(mount(None, dst, None, 1 << 18), -22);
            assert_eq!(mount(None, dst, None, 1 << 20), -22);
            assert_eq!(mount(None, dst, None, BIND), -22);
            assert_eq!(mount(Some(c"missing"), dst, None, BIND), -2);
            assert_eq!(mount(Some(c"."), dst, None, BIND | 1), 0);
            assert_eq!(mount(Some(c"payload"), dst_file, None, BIND), 0);
            assert_eq!(read_file(c"/tmp/mns-target/payload", &mut buf), 4);
            assert_eq!(&buf[..4], b"bind");
            assert_eq!(read_file(dst_file, &mut buf), 4);
            assert_eq!(&buf[..4], b"bind");
            let write_fd = open(c"/tmp/mns-target/payload", 1);
            assert!(write_fd >= 0);
            assert_eq!(call(57, write_fd as usize, 0, 0), 0);
            assert_eq!(mount(None, dst, None, BIND | 0x20 | 1), 0);
            assert_eq!(open(c"/tmp/mns-target/payload", 1), -30);
            let n = read_file(c"/proc/mounts", &mut buf);
            assert!(contains(&buf[..n], b" /tmp/mns-target tmpfs ro "));
            assert!(contains(&buf[..n], b" /tmp/mns-file tmpfs rw "));
            let mut self_mounts = [0; 1024];
            let m = read_file(c"/proc/self/mounts", &mut self_mounts);
            assert_eq!(&self_mounts[..m], &buf[..n]);

            assert_eq!(mount(Some(c"none"), c"/tmp", Some(c"tmpfs"), 0), 0);
            assert_eq!(open(dst_file, 0), -2);
            assert_eq!(umount(c"/tmp"), 0);
            assert_eq!(read_file(dst_file, &mut buf), 4);
            assert_eq!(call(147, 65534, 65534, 65534), 0);
            assert_eq!(call(220, NEWNS | CLONE_FS | 17, 0, 0), -22);
            assert_eq!(call(220, NEWNS | 17, 0, 0), -1);
            assert_eq!(call(97, NEWNS | (1 << 28), 0, 0), -22);
            assert_eq!(call(97, NEWNS, 0, 0), -1);
            assert_eq!(umount(dst), -1);
            exit(0);
        }
        assert_eq!(wait(pid), 0);
        assert_eq!(open(c"/tmp/mns-target/payload", 0), -2);
        assert_eq!(read_file(dst_file, &mut buf), 0);
        for path in [c"/proc/mounts", c"/proc/self/mounts"] {
            let n = read_file(path, &mut buf);
            assert!(!contains(&buf[..n], b" /tmp/mns-target "));
            assert!(!contains(&buf[..n], b" /tmp/mns-file "));
        }
    }
    assert_eq!(call(49, c"/".as_ptr() as usize, 0, 0), 0);
}

fn check_vfat_mount() {
    const CWD: usize = (-100isize) as usize;
    let mount_call =
        |src: &core::ffi::CStr, dst: &core::ffi::CStr, fstype: &core::ffi::CStr, flags: usize| {
            syscall(
                40,
                [
                    src.as_ptr() as usize,
                    dst.as_ptr() as usize,
                    fstype.as_ptr() as usize,
                    flags,
                    0,
                    0,
                ],
            )
        };
    let umount_call = |dst: &core::ffi::CStr, flags: usize| {
        syscall(39, [dst.as_ptr() as usize, flags, 0, 0, 0, 0])
    };
    assert_eq!(call(34, CWD, c"/vfat_mnt".as_ptr() as usize, 0o755), 0);
    assert_eq!(call(34, CWD, c"/vfat_other".as_ptr() as usize, 0o755), 0);

    // 负例：非块设备、缺失设备、缺失挂载点、未支持文件系统、未挂载目录卸载。
    assert_eq!(mount_call(c"/dev/null", c"/vfat_mnt", c"vfat", 0), -15);
    assert_eq!(mount_call(c"/dev/missing", c"/vfat_mnt", c"vfat", 0), -2);
    assert_eq!(mount_call(c"/dev/vda2", c"/no_such_dir", c"vfat", 0), -2);
    assert_eq!(mount_call(c"/dev/vda2", c"/vfat_mnt", c"unknownfs", 0), -19);
    assert_eq!(mount_call(c"none", c"/vfat_mnt", c"unknownfs", 0), -19);
    assert_eq!(mount_call(c"/dev/vda2", c"/vfat_mnt", c"vfat", 8), -22);
    assert_eq!(umount_call(c"/vfat_mnt", 0), -22);
    assert_eq!(umount_call(c"/no_such_dir", 0), -2);

    // 正常挂载、重复挂载拒绝、statfs、LFN 与跨簇读写、busy 卸载拒绝、卸载与只读重挂载校验。
    // 兼容 BusyBox mount 默认传入的 MS_SILENT (0x8000)。
    assert_eq!(mount_call(c"/dev/vda2", c"/vfat_mnt", c"vfat", 0x8000), 0);
    assert_eq!(umount_call(c"/vfat_mnt", 0), 0);
    assert_eq!(
        syscall(
            40,
            [
                c"/dev/vda2".as_ptr() as usize,
                c"/vfat_mnt".as_ptr() as usize,
                c"vfat".as_ptr() as usize,
                0,
                c"dmask=000".as_ptr() as usize,
                0,
            ],
        ),
        0
    );
    assert_eq!(mount_call(c"/dev/vda2", c"/vfat_other", c"vfat", 0), -16);
    let child = fork();
    if child == 0 {
        assert_eq!(call(149, 1000, 1000, 1000), 0);
        assert_eq!(call(147, 1000, 1000, 1000), 0);
        assert_eq!(
            call(34, CWD, c"/vfat_mnt/userdir".as_ptr() as usize, 0o755),
            0
        );
        let fd = syscall(
            56,
            [
                CWD,
                c"/vfat_mnt/userdir/new.txt".as_ptr() as usize,
                0x41,
                0o644,
                0,
                0,
            ],
        );
        assert!(fd >= 0);
        assert_eq!(call(57, fd as usize, 0, 0), 0);
        exit(0);
    }
    assert_eq!(wait(child), 0);
    let mut stats = [0u64; 15];
    assert_eq!(
        call(
            43,
            c"/vfat_mnt".as_ptr() as usize,
            stats.as_mut_ptr() as usize,
            0
        ),
        0
    );
    assert_eq!(stats[0], 0x4d44);
    assert_eq!(
        call(34, CWD, c"/vfat_mnt/sub_dir".as_ptr() as usize, 0o755),
        0
    );
    let fd = syscall(
        56,
        [
            CWD,
            c"/vfat_mnt/sub_dir/long_file_name.txt".as_ptr() as usize,
            0x42,
            0o644,
            0,
            0,
        ],
    );
    assert!(fd >= 0);
    let fd = fd as usize;
    let chown_at = |uid, gid| {
        syscall(
            54,
            [
                CWD,
                c"/vfat_mnt/sub_dir/long_file_name.txt".as_ptr() as usize,
                uid,
                gid,
                0,
                0,
            ],
        )
    };
    for (uid, gid, expected) in [(usize::MAX, usize::MAX, 0), (0, 0, 0), (1000, 1000, -1)] {
        assert_eq!(call(55, fd, uid, gid), expected);
        assert_eq!(chown_at(uid, gid), expected);
    }
    let payload = [0x4bu8; 1200];
    assert_eq!(write(fd, &payload), 1200);
    let map = syscall(222, [0, 4096, 3, 1, fd, 0]);
    assert!(map > 0);
    unsafe {
        (map as *mut u8).write_volatile(b'V');
    }
    assert_eq!(umount_call(c"/vfat_mnt", 0), -16);
    assert_eq!(call(215, map as usize, 4096, 0), 0);
    assert_eq!(umount_call(c"/vfat_mnt", 0), -16);
    assert_eq!(call(57, fd, 0, 0), 0);
    assert_eq!(umount_call(c"/vfat_mnt", 0), 0);

    // 只读重挂载（带 MS_MGC_VAL | MS_SILENT | MS_RDONLY）并读回之前写入的字节。
    assert_eq!(
        mount_call(c"/dev/vda2", c"/vfat_mnt", c"vfat", 0xc0ed_8001),
        0
    );
    assert_eq!(
        syscall(
            56,
            [
                CWD,
                c"/vfat_mnt/sub_dir/long_file_name.txt".as_ptr() as usize,
                2,
                0,
                0,
                0,
            ],
        ),
        -30
    );
    let rfd = syscall(
        56,
        [
            CWD,
            c"/vfat_mnt/sub_dir/long_file_name.txt".as_ptr() as usize,
            0,
            0,
            0,
            0,
        ],
    );
    assert!(rfd >= 0);
    // 只读 FAT32 上 fchown 优先返回 EROFS (-30)。
    assert_eq!(call(55, rfd as usize, 1000, 1000), -30);
    assert_eq!(chown_at(usize::MAX, usize::MAX), -30);
    let mut readback = [0u8; 1200];
    assert_eq!(read(rfd as usize, &mut readback), 1200);
    assert_eq!(readback[0], b'V');
    assert!(readback[1..].iter().all(|&b| b == 0x4b));
    assert_eq!(call(57, rfd as usize, 0, 0), 0);

    // 同一长文件名也应可通过其 8.3 短名读取。
    let sfd = syscall(
        56,
        [
            CWD,
            c"/vfat_mnt/sub_dir/LONG_F~1.TXT".as_ptr() as usize,
            0,
            0,
            0,
            0,
        ],
    );
    assert!(sfd >= 0);
    let mut sreadback = [0u8; 1200];
    assert_eq!(read(sfd as usize, &mut sreadback), 1200);
    assert_eq!(sreadback, readback);
    assert_eq!(call(57, sfd as usize, 0, 0), 0);

    assert_eq!(umount_call(c"/vfat_mnt", 0), 0);
    check_lazy_anon_mmap();
    check_proc_file_pipe_primitives();
    check_event_timer_epoll_posix_timers();
    check_m2_runtime_extras();
}

fn check_event_timer_epoll_posix_timers() {
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct EpollEvent {
        events: u32,
        _pad: u32,
        data: u64,
    }
    const _: () = assert!(core::mem::size_of::<EpollEvent>() == 16);
    const _: () = assert!(core::mem::offset_of!(EpollEvent, events) == 0);
    const _: () = assert!(core::mem::offset_of!(EpollEvent, data) == 8);

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Timespec {
        tv_sec: i64,
        tv_nsec: i64,
    }
    const _: () = assert!(core::mem::size_of::<Timespec>() == 16);
    const _: () = assert!(core::mem::offset_of!(Timespec, tv_nsec) == 8);

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Itimerspec {
        it_interval: Timespec,
        it_value: Timespec,
    }
    const _: () = assert!(core::mem::size_of::<Itimerspec>() == 32);
    const _: () = assert!(core::mem::offset_of!(Itimerspec, it_value) == 16);

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Sigevent {
        sigev_value: u64,
        sigev_signo: i32,
        sigev_notify: i32,
        sigev_notify_tid: i32,
        _pad: [i32; 11],
    }
    const _: () = assert!(core::mem::size_of::<Sigevent>() == 64);
    const _: () = assert!(core::mem::offset_of!(Sigevent, sigev_signo) == 8);
    const _: () = assert!(core::mem::offset_of!(Sigevent, sigev_notify) == 12);
    const _: () = assert!(core::mem::offset_of!(Sigevent, sigev_notify_tid) == 16);

    #[repr(C)]
    struct KernelSigAction {
        sa_handler: usize,
        sa_flags: usize,
        sa_mask: u64,
    }
    const _: () = assert!(core::mem::size_of::<KernelSigAction>() == 24);

    const AT_FDCWD: usize = (-100isize) as usize;
    let call6 = |nr: usize, args: [usize; 6]| syscall(nr, args);

    // 1. eventfd2：信号量模式、非阻塞 EAGAIN、短读写 EINVAL、u64::MAX EINVAL。
    let efd = call(19, 2, 1 | 0x800 | 0x80000, 0); // EFD_SEMAPHORE | NONBLOCK | CLOEXEC
    assert!(efd >= 0);
    let mut short_buf = [0u8; 4];
    assert_eq!(read(efd as usize, &mut short_buf), -22); // EINVAL
    assert_eq!(write(efd as usize, &short_buf), -22);
    assert_eq!(call(63, efd as usize, 0, 4), -22); // NULL + len < 8 -> EINVAL (not EFAULT)
    assert_eq!(call(64, efd as usize, 0, 4), -22);
    assert_eq!(write(efd as usize, &u64::MAX.to_le_bytes()), -22);
    let mut ebuf = [0u8; 8];
    assert_eq!(read(efd as usize, &mut ebuf), 8);
    assert_eq!(u64::from_le_bytes(ebuf), 1);
    assert_eq!(read(efd as usize, &mut ebuf), 8);
    assert_eq!(u64::from_le_bytes(ebuf), 1);
    assert_eq!(read(efd as usize, &mut ebuf), -11); // EAGAIN
    assert_eq!(write(efd as usize, &3u64.to_le_bytes()), 8);

    // 2. timerfd_create / timerfd_settime / timerfd_gettime + 硬件定时器阻塞唤醒。
    let tfd = call(85, 1, 0x80000, 0); // CLOCK_MONOTONIC | TFD_CLOEXEC
    assert!(tfd >= 0);
    assert_eq!(call(25, tfd as usize, 3, 0) & 3, 2); // F_GETFL & O_ACCMODE == O_RDWR
    assert_eq!(call(64, tfd as usize, 0, 8), -22); // write(tfd, NULL, 8) -> EINVAL
    assert_eq!(call(63, tfd as usize, 0, 4), -22); // read(tfd, NULL, 4) -> EINVAL
    let new_spec = Itimerspec {
        it_interval: Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: Timespec {
            tv_sec: 0,
            tv_nsec: 20_000_000,
        },
    };
    let mut old_spec = Itimerspec::default();
    assert_eq!(
        call6(
            86,
            [
                tfd as usize,
                0,
                (&new_spec as *const Itimerspec) as usize,
                (&mut old_spec as *mut Itimerspec) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(old_spec.it_value.tv_sec, 0);
    assert_eq!(old_spec.it_value.tv_nsec, 0);
    let mut cur_spec = Itimerspec::default();
    assert_eq!(
        call(
            87,
            tfd as usize,
            (&mut cur_spec as *mut Itimerspec) as usize,
            0
        ),
        0
    );
    assert!(cur_spec.it_value.tv_nsec <= 20_000_000);
    let mut exp_buf = [0u8; 8];
    assert_eq!(read(tfd as usize, &mut exp_buf), 8);
    assert!(u64::from_le_bytes(exp_buf) >= 1);

    // 3. epoll_create1 / epoll_ctl / epoll_pwait / epoll_pwait2：
    //    普通文件 EPERM、O_PATH EBADF、EPOLLET 读空再填再触发、EPOLLONESHOT、嵌套 ELOOP/深度上限。
    let ep = call(20, 0x80000, 0, 0); // EPOLL_CLOEXEC
    assert!(ep >= 0);
    assert_eq!(call(25, ep as usize, 3, 0) & 3, 2); // F_GETFL & O_ACCMODE == O_RDWR
    assert_eq!(call(63, ep as usize, 0, 8), -22); // read(epfd, NULL, 8) -> EINVAL
    assert_eq!(call(64, ep as usize, 0, 8), -22); // write(epfd, NULL, 8) -> EINVAL
    assert_eq!(call6(22, [ep as usize, 0, 2, 0, 0, 0]), 0); // 0 事件超时不要求 events 预映射
    assert_eq!(call6(22, [ep as usize, 0, i32::MAX as usize, 0, 0, 0]), -22); // maxevents 超限 -> EINVAL
    let mut ev = EpollEvent {
        events: 1 | (1 << 31), // EPOLLIN | EPOLLET
        _pad: 0,
        data: 0x1122_3344_5566_7788,
    };
    assert_eq!(
        call6(
            21,
            [
                ep as usize,
                1,
                ep as usize,
                (&ev as *const EpollEvent) as usize,
                0,
                0
            ]
        ),
        -22
    ); // self -> EINVAL
    let reg_fd = call6(
        56,
        [
            AT_FDCWD,
            b"/tmp/ep_reg\0".as_ptr() as usize,
            0o102,
            0o600,
            0,
            0,
        ],
    );
    assert!(reg_fd >= 0);
    assert_eq!(
        call6(
            21,
            [
                ep as usize,
                1,
                reg_fd as usize,
                (&ev as *const EpollEvent) as usize,
                0,
                0
            ]
        ),
        -1
    ); // regular file -> EPERM
    let path_fd = call6(
        56,
        [
            AT_FDCWD,
            b"/tmp/ep_reg\0".as_ptr() as usize,
            0x200000,
            0,
            0,
            0,
        ],
    );
    assert!(path_fd >= 0);
    assert_eq!(
        call6(
            21,
            [
                ep as usize,
                1,
                path_fd as usize,
                (&ev as *const EpollEvent) as usize,
                0,
                0
            ]
        ),
        -9
    ); // O_PATH -> EBADF
    assert_eq!(call(57, path_fd as usize, 0, 0), 0);
    assert_eq!(call(57, reg_fd as usize, 0, 0), 0);
    assert_eq!(call(35, AT_FDCWD, b"/tmp/ep_reg\0".as_ptr() as usize, 0), 0);

    // EPOLLET 边沿触发 + 读空再写再触发。
    let mut et_p = [0i32; 2];
    assert_eq!(call(59, et_p.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(write(et_p[1] as usize, b"a"), 1);
    assert_eq!(
        call6(
            21,
            [
                ep as usize,
                1,
                et_p[0] as usize,
                (&ev as *const EpollEvent) as usize,
                0,
                0
            ]
        ),
        0
    );
    let mut out_ev = [EpollEvent::default(); 2];
    assert_eq!(
        call6(22, [ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]),
        1
    );
    assert_eq!(out_ev[0].data, 0x1122_3344_5566_7788);
    assert_eq!(
        call6(22, [ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]),
        0
    ); // ET 不重复触发
    let mut one = [0u8; 1];
    assert_eq!(read(et_p[0] as usize, &mut one), 1);
    assert_eq!(write(et_p[1] as usize, b"b"), 1);
    assert_eq!(
        call6(22, [ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]),
        1
    ); // 读空再写后必须重新触发

    // EPOLLONESHOT + EPOLL_CTL_MOD 重武装。
    ev.events = 1 | (1 << 30); // EPOLLIN | EPOLLONESHOT
    assert_eq!(
        call6(
            21,
            [
                ep as usize,
                3,
                et_p[0] as usize,
                (&ev as *const EpollEvent) as usize,
                0,
                0
            ]
        ),
        0
    );
    assert_eq!(
        call6(22, [ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]),
        1
    );
    assert_eq!(
        call6(22, [ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]),
        0
    ); // ONESHOT 已禁用
    assert_eq!(
        call6(
            21,
            [
                ep as usize,
                3,
                et_p[0] as usize,
                (&ev as *const EpollEvent) as usize,
                0,
                0
            ]
        ),
        0
    );
    // EPOLLONESHOT 写目标不可写时返回 EFAULT 且不得提前消费状态；大 maxevents 配小数组成功返回实际事件数。
    assert_eq!(call6(22, [ep as usize, 0, 2, 0, 0, 0]), -14); // EFAULT, 未消耗 ONESHOT
    let ts_zero = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(
        call6(
            441,
            [
                ep as usize,
                out_ev.as_mut_ptr() as usize,
                1024,
                (&ts_zero as *const Timespec) as usize,
                0,
                0,
            ]
        ),
        1
    ); // epoll_pwait2 重武装后就绪
    assert_eq!(call6(21, [ep as usize, 2, et_p[0] as usize, 0, 0, 0]), 0); // DEL
    assert_eq!(call(57, et_p[0] as usize, 0, 0), 0);
    assert_eq!(call(57, et_p[1] as usize, 0, 0), 0);

    // 嵌套 epoll：环检测 ELOOP + 外层 epoll 等待内层 timerfd 硬件唤醒。
    let ep_sub = call(20, 0x80000, 0, 0);
    assert!(ep_sub >= 0);
    let sub_ev = EpollEvent {
        events: 1,
        _pad: 0,
        data: 0xabcd,
    };
    assert_eq!(
        call6(
            21,
            [
                ep as usize,
                1,
                ep_sub as usize,
                (&sub_ev as *const EpollEvent) as usize,
                0,
                0
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            21,
            [
                ep_sub as usize,
                1,
                ep as usize,
                (&sub_ev as *const EpollEvent) as usize,
                0,
                0
            ]
        ),
        -40
    ); // ELOOP
    assert_eq!(
        call6(
            21,
            [
                ep_sub as usize,
                1,
                tfd as usize,
                (&sub_ev as *const EpollEvent) as usize,
                0,
                0
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            86,
            [
                tfd as usize,
                0,
                (&new_spec as *const Itimerspec) as usize,
                0,
                0,
                0
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            22,
            [
                ep as usize,
                out_ev.as_mut_ptr() as usize,
                2,
                -1isize as usize,
                0,
                0
            ]
        ),
        1
    );
    assert_eq!(out_ev[0].data, 0xabcd);
    assert_eq!(read(tfd as usize, &mut exp_buf), 8);
    assert_eq!(call(57, ep_sub as usize, 0, 0), 0);
    assert_eq!(call(57, ep as usize, 0, 0), 0);
    assert_eq!(call(57, tfd as usize, 0, 0), 0);
    assert_eq!(call(57, efd as usize, 0, 0), 0);

    // 4. POSIX 定时器（timer_create / settime / gettime / getoverrun / delete + Sigevent 64B）。
    let child = fork();
    if child == 0 {
        let ignore = KernelSigAction {
            sa_handler: 1,
            sa_flags: 0,
            sa_mask: 0,
        };
        assert_eq!(
            call6(
                134,
                [10, (&ignore as *const KernelSigAction) as usize, 0, 8, 0, 0]
            ),
            0
        ); // SIGUSR1 = SIG_IGN
        let mut ptid = -1i32;
        let sev = Sigevent {
            sigev_value: 0xfeed_face,
            sigev_signo: 10, // SIGUSR1
            sigev_notify: 0, // SIGEV_SIGNAL
            sigev_notify_tid: 0,
            _pad: [0; 11],
        };
        assert_eq!(
            call(
                107,
                1, // CLOCK_MONOTONIC
                (&sev as *const Sigevent) as usize,
                (&mut ptid as *mut i32) as usize,
            ),
            0
        );
        assert!(ptid >= 0);
        let pspec = Itimerspec {
            it_interval: Timespec {
                tv_sec: 0,
                tv_nsec: 10_000_000,
            },
            it_value: Timespec {
                tv_sec: 0,
                tv_nsec: 10_000_000,
            },
        };
        assert_eq!(
            call6(
                110,
                [
                    ptid as usize,
                    0,
                    (&pspec as *const Itimerspec) as usize,
                    0,
                    0,
                    0
                ]
            ),
            0
        );
        let mut rem = Itimerspec::default();
        assert_eq!(
            call(
                108,
                ptid as usize,
                (&mut rem as *mut Itimerspec) as usize,
                0
            ),
            0
        );
        assert_eq!(rem.it_interval.tv_nsec, 10_000_000);
        assert!(call(109, ptid as usize, 0, 0) >= 0);
        assert_eq!(call(111, ptid as usize, 0, 0), 0);
        assert_eq!(call(111, ptid as usize, 0, 0), -22); // deleted -> EINVAL

        // CLOCK_PROCESS_CPUTIME_ID / CLOCK_THREAD_CPUTIME_ID 定时器创建与查询。
        let mut cpu_tid = -1i32;
        let sev_none = Sigevent {
            sigev_value: 0,
            sigev_signo: 0,
            sigev_notify: 1, // SIGEV_NONE
            sigev_notify_tid: 0,
            _pad: [0; 11],
        };
        assert_eq!(
            call(
                107,
                2, // CLOCK_PROCESS_CPUTIME_ID
                (&sev_none as *const Sigevent) as usize,
                (&mut cpu_tid as *mut i32) as usize,
            ),
            0
        );
        assert_eq!(
            call6(
                110,
                [
                    cpu_tid as usize,
                    0,
                    (&pspec as *const Itimerspec) as usize,
                    0,
                    0,
                    0
                ]
            ),
            0
        );
        assert_eq!(
            call(
                108,
                cpu_tid as usize,
                (&mut rem as *mut Itimerspec) as usize,
                0
            ),
            0
        );
        assert_eq!(call(111, cpu_tid as usize, 0, 0), 0);

        // SIGEV_NONE 周期定时器跨多周期后 timer_getoverrun 恒返回 0。
        let mut none_tid = -1i32;
        assert_eq!(
            call(
                107,
                1, // CLOCK_MONOTONIC
                (&sev_none as *const Sigevent) as usize,
                (&mut none_tid as *mut i32) as usize,
            ),
            0
        );
        let none_spec = Itimerspec {
            it_interval: Timespec {
                tv_sec: 0,
                tv_nsec: 1_000_000,
            },
            it_value: Timespec {
                tv_sec: 0,
                tv_nsec: 1,
            },
        };
        assert_eq!(
            call6(
                110,
                [
                    none_tid as usize,
                    1, // TIMER_ABSTIME: 已跨越多周期
                    (&none_spec as *const Itimerspec) as usize,
                    0,
                    0,
                    0,
                ]
            ),
            0
        );
        assert_eq!(call(109, none_tid as usize, 0, 0), 0);
        assert_eq!(call(111, none_tid as usize, 0, 0), 0);

        // timer_delete 撤回队列中尚未投递的 SI_TIMER 信号。
        let mask_usr1: u64 = 1 << (10 - 1);
        assert_eq!(
            call6(135, [0, (&mask_usr1 as *const u64) as usize, 0, 8, 0, 0]),
            0
        ); // SIG_BLOCK SIGUSR1
        let default_act = KernelSigAction {
            sa_handler: 0,
            sa_flags: 0,
            sa_mask: 0,
        };
        assert_eq!(
            call6(
                134,
                [
                    10,
                    (&default_act as *const KernelSigAction) as usize,
                    0,
                    8,
                    0,
                    0
                ]
            ),
            0
        );
        let mut del_tid = -1i32;
        assert_eq!(
            call(
                107,
                1,
                (&sev as *const Sigevent) as usize,
                (&mut del_tid as *mut i32) as usize,
            ),
            0
        );
        let imm_spec = Itimerspec {
            it_interval: Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: Timespec {
                tv_sec: 0,
                tv_nsec: 1,
            },
        };
        assert_eq!(
            call6(
                110,
                [
                    del_tid as usize,
                    1, // TIMER_ABSTIME: 已到期，立即入队 SI_TIMER
                    (&imm_spec as *const Itimerspec) as usize,
                    0,
                    0,
                    0,
                ]
            ),
            0
        );
        let mut pend = 0u64;
        assert_eq!(call(136, (&mut pend as *mut u64) as usize, 8, 0), 0);
        assert_ne!(pend & mask_usr1, 0);
        assert_eq!(call(111, del_tid as usize, 0, 0), 0); // timer_delete 应撤回残留信号
        pend = 0;
        assert_eq!(call(136, (&mut pend as *mut u64) as usize, 8, 0), 0);
        assert_eq!(pend & mask_usr1, 0);
        exit(0);
    }
    assert_eq!(wait(child), 0);

    // EPOLLET 监听已到期但未 read 的单次 timerfd，再次 epoll_pwait(10ms) 应正常超时返回 0 不空转。
    let et_ep = call(20, 0x80000, 0, 0);
    let et_tf = call(85, 1, 0x80000, 0);
    assert!(et_ep >= 0 && et_tf >= 0);
    let et_ev = EpollEvent {
        events: 1 | (1 << 31), // EPOLLIN | EPOLLET
        _pad: 0,
        data: 0x77,
    };
    assert_eq!(
        call6(
            21,
            [
                et_ep as usize,
                1,
                et_tf as usize,
                (&et_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    let fast_spec = Itimerspec {
        it_interval: Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: Timespec {
            tv_sec: 0,
            tv_nsec: 5_000_000,
        },
    };
    assert_eq!(
        call6(
            86,
            [
                et_tf as usize,
                0,
                (&fast_spec as *const Itimerspec) as usize,
                0,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            22,
            [
                et_ep as usize,
                out_ev.as_mut_ptr() as usize,
                2,
                -1isize as usize,
                0,
                0
            ]
        ),
        1
    );
    assert_eq!(out_ev[0].data, 0x77);
    // 未 read(et_tf) 再次 epoll_pwait(10ms)，应返回 0。
    assert_eq!(
        call6(
            22,
            [et_ep as usize, out_ev.as_mut_ptr() as usize, 2, 10, 0, 0]
        ),
        0
    );
    assert_eq!(call(57, et_ep as usize, 0, 0), 0);
    assert_eq!(call(57, et_tf as usize, 0, 0), 0);

    // 5. eventfd 精确 8B 写、writev/readv 逐段语义、页尾 8B read(fd, buf, 16) 与满计数阻塞写。
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct IoVec {
        base: usize,
        len: usize,
    }
    const _: () = assert!(core::mem::size_of::<IoVec>() == 16);
    const _: () = assert!(core::mem::offset_of!(IoVec, len) == 8);

    let efd_io = call(19, 0, 1 | 0x800 | 0x80000, 0); // EFD_SEMAPHORE | NONBLOCK | CLOEXEC
    assert!(efd_io >= 0);
    let big_w = [1u8; 16];
    assert_eq!(write(efd_io as usize, &big_w), -22); // 16B 标量写 -> EINVAL
    let b4 = [0u8; 4];
    let iov_w4 = [
        IoVec {
            base: b4.as_ptr() as usize,
            len: 4,
        },
        IoVec {
            base: b4.as_ptr() as usize,
            len: 4,
        },
    ];
    assert_eq!(call(66, efd_io as usize, iov_w4.as_ptr() as usize, 2), -22); // writev([4B, 4B]) -> EINVAL
    let w1 = 2u64.to_le_bytes();
    let w2 = 3u64.to_le_bytes();
    let iov_w8 = [
        IoVec {
            base: w1.as_ptr() as usize,
            len: 8,
        },
        IoVec {
            base: w2.as_ptr() as usize,
            len: 8,
        },
    ];
    assert_eq!(call(66, efd_io as usize, iov_w8.as_ptr() as usize, 2), 16); // writev([8B, 8B]) -> 16
    let mut r4a = [0u8; 4];
    let mut r4b = [0u8; 4];
    let iov_r4 = [
        IoVec {
            base: r4a.as_mut_ptr() as usize,
            len: 4,
        },
        IoVec {
            base: r4b.as_mut_ptr() as usize,
            len: 4,
        },
    ];
    // Linux 5.10+ eventfd 实现了 read_iter：readv([4B, 4B]) 成功返回 8，EFD_SEMAPHORE readv([8B, 8B]) 仅读一次返回 8。
    assert_eq!(call(65, efd_io as usize, iov_r4.as_ptr() as usize, 2), 8);
    let mut joined = [0u8; 8];
    joined[..4].copy_from_slice(&r4a);
    joined[4..].copy_from_slice(&r4b);
    assert_eq!(u64::from_le_bytes(joined), 1);
    let mut r8a = [0u8; 8];
    let mut r8b = [0xaa; 8];
    let iov_r8 = [
        IoVec {
            base: r8a.as_mut_ptr() as usize,
            len: 8,
        },
        IoVec {
            base: r8b.as_mut_ptr() as usize,
            len: 8,
        },
    ];
    assert_eq!(call(65, efd_io as usize, iov_r8.as_ptr() as usize, 2), 8);
    assert_eq!(u64::from_le_bytes(r8a), 1);
    assert_eq!(r8b, [0xaa; 8]);
    // 剩余计数为 3：readv([16B, 8B]) 应仅返回 8 且只扣减 1 次信号量计数（剩 2）。
    let mut r16 = [0u8; 16];
    let mut r8c = [0xbb; 8];
    let iov_r16_8 = [
        IoVec {
            base: r16.as_mut_ptr() as usize,
            len: 16,
        },
        IoVec {
            base: r8c.as_mut_ptr() as usize,
            len: 8,
        },
    ];
    assert_eq!(call(65, efd_io as usize, iov_r16_8.as_ptr() as usize, 2), 8);
    assert_eq!(u64::from_le_bytes(r16[..8].try_into().unwrap()), 1);
    assert_eq!(r8c, [0xbb; 8]);
    // 跳过 0 长度段的 writev + lseek 返回 0 + pread/pwrite 返回 ESPIPE + 非阻塞空 read(NULL, 8) 返回 EAGAIN。
    let iov_w0_8 = [
        IoVec { base: 0, len: 0 },
        IoVec {
            base: w1.as_ptr() as usize,
            len: 8,
        },
    ];
    assert_eq!(call(66, efd_io as usize, iov_w0_8.as_ptr() as usize, 2), 8);
    assert_eq!(call(62, efd_io as usize, 0, 0), 0); // lseek -> 0 (noop_llseek)
    assert_eq!(call(62, efd_io as usize, 0, 99), -22); // 非法 whence -> EINVAL
    assert_eq!(call6(67, [efd_io as usize, 0, 8, 0, 0, 0]), -29); // pread64 -> ESPIPE
    assert_eq!(call6(68, [efd_io as usize, 0, 8, 0, 0, 0]), -29); // pwrite64 -> ESPIPE
    let empty_efd = call(19, 0, 0x800 | 0x80000, 0);
    assert!(empty_efd >= 0);
    assert_eq!(call(63, empty_efd as usize, 0, 8), -11); // 非阻塞空 eventfd read(NULL, 8) -> EAGAIN
    assert_eq!(call(63, empty_efd as usize, 0, 0), -22); // 标量 read(efd, NULL, 0) -> EINVAL
    assert_eq!(call(65, empty_efd as usize, 0, 0), 0); // 向量 readv(efd, NULL, 0) -> 0
    // 计数为 1 的非阻塞 eventfd 读无效地址或分段中途失败均返回 EFAULT 且已消费计数，重读返回 EAGAIN。
    assert_eq!(write(empty_efd as usize, &1u64.to_le_bytes()), 8);
    assert_eq!(call(63, empty_efd as usize, 0, 8), -14); // EFAULT
    let mut efd_chk = [0u8; 8];
    assert_eq!(read(empty_efd as usize, &mut efd_chk), -11); // EAGAIN
    assert_eq!(write(empty_efd as usize, &1u64.to_le_bytes()), 8);
    let mut efd_p4 = [0u8; 4];
    let iov_part_bad = [
        IoVec {
            base: efd_p4.as_mut_ptr() as usize,
            len: 4,
        },
        IoVec { base: 0, len: 4 },
    ];
    assert_eq!(
        call(65, empty_efd as usize, iov_part_bad.as_ptr() as usize, 2),
        -14
    ); // eventfd 要求完整 8B -> EFAULT
    assert_eq!(read(empty_efd as usize, &mut efd_chk), -11); // 计数已消费 -> EAGAIN
    assert_eq!(call(57, empty_efd as usize, 0, 0), 0);

    // 页尾 8 字节 + 下一页 PROT_NONE，read(efd/tfd, page_end - 8, 16) 应成功返回 8。
    let guard_map = call6(222, [0, 8192, 3, 0x22, usize::MAX, 0]) as usize;
    assert_ne!(guard_map as isize, -1);
    assert_eq!(call(226, guard_map + 4096, 4096, 0), 0); // PROT_NONE
    let tail_ptr = guard_map + 4096 - 8;
    assert_eq!(call(63, efd_io as usize, tail_ptr, 16), 8);
    assert_eq!(
        unsafe { core::ptr::read_unaligned(tail_ptr as *const u64) },
        1
    );
    let tf_tail = call(85, 1, 0x800 | 0x80000, 0); // NONBLOCK | CLOEXEC
    assert!(tf_tail >= 0);
    let abs_past = Itimerspec {
        it_interval: Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: Timespec {
            tv_sec: 0,
            tv_nsec: 1,
        },
    };
    assert_eq!(
        call6(
            86,
            [
                tf_tail as usize,
                1, // TFD_TIMER_ABSTIME
                (&abs_past as *const Itimerspec) as usize,
                0,
                0,
                0,
            ]
        ),
        0
    );
    // Linux 6.18 timerfd_read_iter 按总长校验：readv([4B, 4B]) 成功返回 8 并分散写出。
    r4a = [0; 4];
    r4b = [0; 4];
    assert_eq!(call(65, tf_tail as usize, iov_r4.as_ptr() as usize, 2), 8);
    joined[..4].copy_from_slice(&r4a);
    joined[4..].copy_from_slice(&r4b);
    assert!(u64::from_le_bytes(joined) >= 1);
    assert_eq!(call(62, tf_tail as usize, 0, 0), 0); // lseek(tfd) -> 0
    assert_eq!(call(62, tf_tail as usize, 0, 99), -22); // 非法 whence -> EINVAL
    assert_eq!(call6(68, [tf_tail as usize, 0, 8, 0, 0, 0]), -29); // pwrite64(tfd) -> ESPIPE
    // 重置到期后测试页尾 8B read(tfd, tail_ptr, 16) 返回 8。
    assert_eq!(
        call6(
            86,
            [
                tf_tail as usize,
                1,
                (&abs_past as *const Itimerspec) as usize,
                0,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(call(63, tf_tail as usize, tail_ptr, 16), 8);
    assert!(unsafe { core::ptr::read_unaligned(tail_ptr as *const u64) } >= 1);
    assert_eq!(call(63, tf_tail as usize, 0, 8), -11); // 未到期非阻塞 timerfd read(NULL, 8) -> EAGAIN
    // 已到期非阻塞单次 timerfd 读无效地址返回 EFAULT 且已消费计数，重读返回 EAGAIN。
    assert_eq!(
        call6(
            86,
            [
                tf_tail as usize,
                1,
                (&abs_past as *const Itimerspec) as usize,
                0,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(call(63, tf_tail as usize, 0, 8), -14); // EFAULT
    let mut tf_chk = [0u8; 8];
    assert_eq!(read(tf_tail as usize, &mut tf_chk), -11); // EAGAIN
    // timerfd 分段中途失败（[4B 可写, 4B 无效]）返回已复制的 4 字节且消费计数。
    assert_eq!(
        call6(
            86,
            [
                tf_tail as usize,
                1,
                (&abs_past as *const Itimerspec) as usize,
                0,
                0,
                0,
            ]
        ),
        0
    );
    let mut tf_p4 = [0u8; 4];
    let iov_tf_part_bad = [
        IoVec {
            base: tf_p4.as_mut_ptr() as usize,
            len: 4,
        },
        IoVec { base: 0, len: 4 },
    ];
    assert_eq!(
        call(65, tf_tail as usize, iov_tf_part_bad.as_ptr() as usize, 2),
        4
    );
    assert!(u32::from_le_bytes(tf_p4) >= 1);
    assert_eq!(read(tf_tail as usize, &mut tf_chk), -11); // 计数已消费 -> EAGAIN
    // timerfd 单段跨页中途失败（page_end - 4 读 8B，下一页 PROT_NONE）返回 4 且消费计数。
    assert_eq!(
        call6(
            86,
            [
                tf_tail as usize,
                1,
                (&abs_past as *const Itimerspec) as usize,
                0,
                0,
                0,
            ]
        ),
        0
    );
    let half_ptr = guard_map + 4096 - 4;
    assert_eq!(call(63, tf_tail as usize, half_ptr, 8), 4);
    assert!(unsafe { core::ptr::read_unaligned(half_ptr as *const u32) } >= 1);
    assert_eq!(read(tf_tail as usize, &mut tf_chk), -11); // 计数已消费 -> EAGAIN
    // 阻塞式单次 timerfd 调 readv([8B, 8B]) 应只取一次到期计数返回 8，不得阻塞等待第二次到期。
    let tf_blk = call(85, 1, 0x80000, 0); // blocking
    assert!(tf_blk >= 0);
    let blk_spec = Itimerspec {
        it_interval: Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: Timespec {
            tv_sec: 0,
            tv_nsec: 3_000_000,
        },
    };
    assert_eq!(
        call6(
            86,
            [
                tf_blk as usize,
                0,
                (&blk_spec as *const Itimerspec) as usize,
                0,
                0,
                0,
            ]
        ),
        0
    );
    let mut tr8a = [0u8; 8];
    let mut tr8b = [0xcc; 8];
    let iov_tr8 = [
        IoVec {
            base: tr8a.as_mut_ptr() as usize,
            len: 8,
        },
        IoVec {
            base: tr8b.as_mut_ptr() as usize,
            len: 8,
        },
    ];
    assert_eq!(call(65, tf_blk as usize, iov_tr8.as_ptr() as usize, 2), 8);
    assert!(u64::from_le_bytes(tr8a) >= 1);
    assert_eq!(tr8b, [0xcc; 8]);
    assert_eq!(call(57, tf_blk as usize, 0, 0), 0);
    assert_eq!(call(215, guard_map, 8192, 0), 0);
    assert_eq!(call(57, tf_tail as usize, 0, 0), 0);
    assert_eq!(call(57, efd_io as usize, 0, 0), 0);

    // eventfd 满计数阻塞写（含阻塞 writev([8B_成功, 8B_满]) 在第二段阻塞等待空间）。
    let blk_efd = call(19, 0, 0x80000, 0); // blocking
    assert!(blk_efd >= 0);
    let near_max = (u64::MAX - 2).to_le_bytes();
    assert_eq!(write(blk_efd as usize, &near_max), 8);
    let efd_child = fork();
    if efd_child == 0 {
        let one_a = 1u64.to_le_bytes();
        let one_b = 1u64.to_le_bytes();
        let iov_blk = [
            IoVec {
                base: one_a.as_ptr() as usize,
                len: 8,
            },
            IoVec {
                base: one_b.as_ptr() as usize,
                len: 8,
            },
        ];
        // 第一段写 1 凑满 u64::MAX - 1，第二段必须阻塞等待父进程读走后再完成，返回 16。
        assert_eq!(call(66, blk_efd as usize, iov_blk.as_ptr() as usize, 2), 16);
        exit(0);
    }
    let sleep_5ms = Timespec {
        tv_sec: 0,
        tv_nsec: 5_000_000,
    };
    assert_eq!(call(101, (&sleep_5ms as *const Timespec) as usize, 0, 0), 0);
    let mut drain_buf = [0u8; 8];
    assert_eq!(read(blk_efd as usize, &mut drain_buf), 8);
    assert_eq!(u64::from_le_bytes(drain_buf), u64::MAX - 1);
    assert_eq!(wait(efd_child), 0);
    assert_eq!(read(blk_efd as usize, &mut drain_buf), 8);
    assert_eq!(u64::from_le_bytes(drain_buf), 1);
    assert_eq!(call(57, blk_efd as usize, 0, 0), 0);

    // EPOLLET 返回完整就绪掩码（OUT -> 写 1 -> IN|OUT）及向已可读 eventfd 写入 0 再次通知 EPOLLET。
    let et_efd = call(19, 0, 0x800 | 0x80000, 0);
    let et_efd_ep = call(20, 0x80000, 0, 0);
    assert!(et_efd >= 0 && et_efd_ep >= 0);
    let et_io_ev = EpollEvent {
        events: 1 | 4 | (1 << 31), // EPOLLIN | EPOLLOUT | EPOLLET
        _pad: 0,
        data: 0x201,
    };
    assert_eq!(
        call6(
            21,
            [
                et_efd_ep as usize,
                1,
                et_efd as usize,
                (&et_io_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            22,
            [et_efd_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]
        ),
        1
    );
    assert_eq!(out_ev[0].events, 4); // EPOLLOUT
    assert_eq!(write(et_efd as usize, &1u64.to_le_bytes()), 8);
    assert_eq!(
        call6(
            22,
            [et_efd_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]
        ),
        1
    );
    assert_eq!(out_ev[0].events, 1 | 4); // 必须返回完整当前就绪掩码 EPOLLIN | EPOLLOUT
    assert_eq!(
        call6(
            22,
            [et_efd_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]
        ),
        0
    );
    // 向已可读 eventfd 写入 0，EPOLLET 必须再次报告 EPOLLIN。
    assert_eq!(write(et_efd as usize, &0u64.to_le_bytes()), 8);
    assert_eq!(
        call6(
            22,
            [et_efd_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]
        ),
        1
    );
    assert_ne!(out_ev[0].events & 1, 0);
    assert_eq!(call(57, et_efd_ep as usize, 0, 0), 0);
    assert_eq!(call(57, et_efd as usize, 0, 0), 0);

    // 阻塞读应持有原 eventfd Rc<OpenFile>：同进程另一线程 dup3 替换该 fd 号后，原对象就绪仍唤醒读者。
    let dup_child = fork();
    if dup_child == 0 {
        let e_orig = call(19, 0, 0x80000, 0);
        let e_new = call(19, 0, 0x80000, 0);
        assert!(e_orig >= 0 && e_new >= 0);
        let e_dup = call(23, e_orig as usize, 0, 0); // dup
        assert!(e_dup >= 0);
        EFD_READ_FD.store(e_orig as u32, Ordering::SeqCst);
        EFD_READ_VAL.store(0, Ordering::SeqCst);
        THREAD_MODE.store(4, Ordering::SeqCst);
        THREAD_STATE.store(0, Ordering::SeqCst);
        let rstack = call6(222, [0, 32768, 3, 0x22, usize::MAX, 0]) as usize;
        assert_ne!(rstack as isize, -1);
        assert!(unsafe { clone_worker(0x10f00, rstack + 32768, 0, 0, 0) } > 0);
        assert_eq!(call(101, (&sleep_5ms as *const Timespec) as usize, 0, 0), 0);
        // 用 e_new 替换 e_orig 的 fd 编号，并先触发 e_new（不应唤醒读原对象的线程）。
        assert_eq!(call(24, e_new as usize, e_orig as usize, 0), e_orig);
        assert_eq!(write(e_new as usize, &99u64.to_le_bytes()), 8);
        assert_eq!(call(101, (&sleep_5ms as *const Timespec) as usize, 0, 0), 0);
        assert_eq!(THREAD_STATE.load(Ordering::SeqCst), 0);
        // 触发原对象 e_dup：读者应从原对象返回 42。
        assert_eq!(write(e_dup as usize, &42u64.to_le_bytes()), 8);
        while THREAD_STATE.load(Ordering::SeqCst) == 0 {
            call(98, THREAD_STATE.as_ptr() as usize, 128, 0);
        }
        assert_eq!(EFD_READ_VAL.load(Ordering::SeqCst), 42);
        assert_eq!(call(57, e_dup as usize, 0, 0), 0);
        assert_eq!(call(57, e_new as usize, 0, 0), 0);
        assert_eq!(call(57, e_orig as usize, 0, 0), 0);
        assert_eq!(call(215, rstack, 32768, 0), 0);
        exit(0);
    }
    assert_eq!(wait(dup_child), 0);

    // 6. timerfd 停用保留 it_interval + 未读周期 timerfd 不重复触发 EPOLLET。
    let tf_iv = call(85, 1, 0x800 | 0x80000, 0);
    assert!(tf_iv >= 0);
    let disarm_keep = Itimerspec {
        it_interval: Timespec {
            tv_sec: 0,
            tv_nsec: 12_345_000,
        },
        it_value: Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
    };
    assert_eq!(
        call6(
            86,
            [
                tf_iv as usize,
                0,
                (&disarm_keep as *const Itimerspec) as usize,
                0,
                0,
                0,
            ]
        ),
        0
    );
    let mut got_iv = Itimerspec::default();
    assert_eq!(
        call(
            87,
            tf_iv as usize,
            (&mut got_iv as *mut Itimerspec) as usize,
            0
        ),
        0
    );
    assert_eq!(got_iv.it_value.tv_nsec, 0);
    assert_eq!(got_iv.it_interval.tv_nsec, 12_345_000);

    let per_ep = call(20, 0x80000, 0, 0);
    assert!(per_ep >= 0);
    let per_ev = EpollEvent {
        events: 1 | (1 << 31), // EPOLLIN | EPOLLET
        _pad: 0,
        data: 0x33,
    };
    assert_eq!(
        call6(
            21,
            [
                per_ep as usize,
                1,
                tf_iv as usize,
                (&per_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    let per_spec = Itimerspec {
        it_interval: Timespec {
            tv_sec: 0,
            tv_nsec: 3_000_000,
        },
        it_value: Timespec {
            tv_sec: 0,
            tv_nsec: 3_000_000,
        },
    };
    assert_eq!(
        call6(
            86,
            [
                tf_iv as usize,
                0,
                (&per_spec as *const Itimerspec) as usize,
                0,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            22,
            [
                per_ep as usize,
                out_ev.as_mut_ptr() as usize,
                2,
                -1isize as usize,
                0,
                0,
            ]
        ),
        1
    );
    let sleep_10ms = Timespec {
        tv_sec: 0,
        tv_nsec: 10_000_000,
    };
    assert_eq!(
        call(101, (&sleep_10ms as *const Timespec) as usize, 0, 0),
        0
    );
    // 跨越多周期但未 read，EPOLLET 阻塞超时等待不应重复触发或空转。
    assert_eq!(
        call6(
            22,
            [per_ep as usize, out_ev.as_mut_ptr() as usize, 2, 10, 0, 0]
        ),
        0
    );
    assert_eq!(call(57, per_ep as usize, 0, 0), 0);
    assert_eq!(call(57, tf_iv as usize, 0, 0), 0);

    // 7. epoll 5 层可用 / 6 层拒绝，外层 EPOLLET 监听内层 EPOLLOUT/EPOLLONESHOT/LT 单次 timerfd，以及 EPOLLET 写失败重试。
    let mut chain = [0isize; 6];
    for slot in &mut chain {
        *slot = call(20, 0x80000, 0, 0);
        assert!(*slot >= 0);
    }
    let link_ev = EpollEvent {
        events: 1,
        _pad: 0,
        data: 0x55,
    };
    for i in 0..4 {
        assert_eq!(
            call6(
                21,
                [
                    chain[i] as usize,
                    1,
                    chain[i + 1] as usize,
                    (&link_ev as *const EpollEvent) as usize,
                    0,
                    0,
                ]
            ),
            0
        );
    }
    // 5 层链已满，再挂第 6 层应返回 EINVAL (-22)。
    assert_eq!(
        call6(
            21,
            [
                chain[4] as usize,
                1,
                chain[5] as usize,
                (&link_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        -22
    );
    let mut deep_p = [0i32; 2];
    assert_eq!(call(59, deep_p.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(
        call6(
            21,
            [
                chain[4] as usize,
                1,
                deep_p[0] as usize,
                (&link_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(write(deep_p[1] as usize, b"x"), 1);
    assert_eq!(
        call6(
            22,
            [chain[0] as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0,]
        ),
        1
    );
    assert_eq!(call(57, deep_p[0] as usize, 0, 0), 0);
    assert_eq!(call(57, deep_p[1] as usize, 0, 0), 0);
    for fd in chain {
        assert_eq!(call(57, fd as usize, 0, 0), 0);
    }

    // 外层 EPOLLET 监听内层 EPOLLOUT（写端代数变化）与 EPOLLONESHOT（MOD 重武装）及 LT 单次 timerfd。
    let outer_ep = call(20, 0x80000, 0, 0);
    let inner_ep = call(20, 0x80000, 0, 0);
    let mut nest_p = [0i32; 2];
    assert!(outer_ep >= 0 && inner_ep >= 0);
    assert_eq!(call(59, nest_p.as_mut_ptr() as usize, 0, 0), 0);
    let outer_ev = EpollEvent {
        events: 1 | (1 << 31), // EPOLLIN | EPOLLET
        _pad: 0,
        data: 0x99,
    };
    let inner_out_ev = EpollEvent {
        events: 4, // EPOLLOUT
        _pad: 0,
        data: 0x101,
    };
    assert_eq!(
        call6(
            21,
            [
                outer_ep as usize,
                1,
                inner_ep as usize,
                (&outer_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            21,
            [
                inner_ep as usize,
                1,
                nest_p[1] as usize,
                (&inner_out_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    // EPOLLET 写出目标 NULL -> EFAULT，不消费边沿，重试有效缓冲仍返回 1。
    assert_eq!(call6(22, [outer_ep as usize, 0, 2, 0, 0, 0]), -14);
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0,]
        ),
        1
    );
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0,]
        ),
        0
    );
    // 写 1B 再读 1B 推进 write_gen，外层 EPOLLET 应重新触发。
    assert_eq!(write(nest_p[1] as usize, b"z"), 1);
    assert_eq!(read(nest_p[0] as usize, &mut one), 1);
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0,]
        ),
        1
    );
    // 内层切换为 EPOLLOUT | EPOLLONESHOT，消费后经 EPOLL_CTL_MOD 重武装应再次触发外层 EPOLLET。
    let inner_os_ev = EpollEvent {
        events: 4 | (1 << 30),
        _pad: 0,
        data: 0x102,
    };
    assert_eq!(
        call6(
            21,
            [
                inner_ep as usize,
                3,
                nest_p[1] as usize,
                (&inner_os_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            22,
            [inner_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0,]
        ),
        1
    );
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0,]
        ),
        0
    );
    assert_eq!(
        call6(
            21,
            [
                inner_ep as usize,
                3,
                nest_p[1] as usize,
                (&inner_os_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0,]
        ),
        1
    );
    assert_eq!(
        call6(21, [inner_ep as usize, 2, nest_p[1] as usize, 0, 0, 0]),
        0
    );
    // 外层 EPOLLET 监听内层 LT 单次已到期未读 timerfd：消费一次后等待 10ms 应正常超时返回 0 不忙等。
    let nest_tf = call(85, 1, 0x80000, 0);
    assert!(nest_tf >= 0);
    let inner_lt_ev = EpollEvent {
        events: 1,
        _pad: 0,
        data: 0x103,
    };
    assert_eq!(
        call6(
            21,
            [
                inner_ep as usize,
                1,
                nest_tf as usize,
                (&inner_lt_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            86,
            [
                nest_tf as usize,
                1,
                (&abs_past as *const Itimerspec) as usize,
                0,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0,]
        ),
        1
    );
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 10, 0, 0,]
        ),
        0
    );
    // 往已有就绪 nest_tf 的 inner_ep 添加一个未就绪的 nest_tf2：不应立刻触发外层 EPOLLET 假唤醒，
    // 但当 nest_tf2 5ms 后到期时，即使 nest_tf 在前导致 has_ready 短路，外层 EPOLLET 也必须收到唤醒。
    let nest_tf2 = call(85, 1, 0x80000, 0);
    assert!(nest_tf2 >= 0);
    let inner_lt_ev2 = EpollEvent {
        events: 1,
        _pad: 0,
        data: 0x104,
    };
    assert_eq!(
        call6(
            21,
            [
                inner_ep as usize,
                1,
                nest_tf2 as usize,
                (&inner_lt_ev2 as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]
        ),
        0
    ); // 新增未就绪 fd 不得触发外层假唤醒
    assert_eq!(
        call6(
            86,
            [
                nest_tf2 as usize,
                0,
                (&fast_spec as *const Itimerspec) as usize,
                0,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            22,
            [
                outer_ep as usize,
                out_ev.as_mut_ptr() as usize,
                2,
                -1isize as usize,
                0,
                0,
            ]
        ),
        1
    ); // nest_tf2 到期必须唤醒外层 EPOLLET，不漏通知也不假死锁
    // 新增曾有过 I/O 但当前未就绪的 efd 以及删除它，均不得触发外层 EPOLLET 假唤醒。
    assert_eq!(call(62, outer_ep as usize, 0, 0), 0); // lseek(epfd) -> 0
    assert_eq!(call(62, outer_ep as usize, 0, 99), -22); // 非法 whence -> EINVAL
    assert_eq!(call6(67, [outer_ep as usize, 0, 8, 0, 0, 0]), -29); // pread64(epfd) -> ESPIPE
    assert_eq!(call6(68, [outer_ep as usize, 0, 8, 0, 0, 0]), -29); // pwrite64(epfd) -> ESPIPE
    let used_efd = call(19, 1, 0x800 | 0x80000, 0);
    assert!(used_efd >= 0);
    let mut tmp8 = [0u8; 8];
    assert_eq!(write(used_efd as usize, &1u64.to_le_bytes()), 8);
    assert_eq!(read(used_efd as usize, &mut tmp8), 8); // count 归零但 read_gen/write_gen 非零
    let used_ev = EpollEvent {
        events: 1,
        _pad: 0,
        data: 0x105,
    };
    assert_eq!(
        call6(
            21,
            [
                inner_ep as usize,
                1,
                used_efd as usize,
                (&used_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]
        ),
        0
    ); // 添加曾有过 I/O 但当前未就绪的 fd 不得假唤醒
    assert_eq!(
        call6(21, [inner_ep as usize, 2, used_efd as usize, 0, 0, 0]),
        0
    );
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]
        ),
        0
    ); // 删除无关 fd 不得假唤醒
    // 直接 close(fd)（不调 EPOLL_CTL_DEL）回收曾有 I/O 的条目也不得触发外层 EPOLLET 假唤醒。
    assert_eq!(
        call6(
            21,
            [
                inner_ep as usize,
                1,
                used_efd as usize,
                (&used_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(write(used_efd as usize, &1u64.to_le_bytes()), 8);
    assert_eq!(read(used_efd as usize, &mut tmp8), 8);
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]
        ),
        1
    ); // 消费 used_efd 产生的边沿
    assert_eq!(call(57, used_efd as usize, 0, 0), 0); // 直接 close 触发弱引用回收
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]
        ),
        0
    ); // 不得假唤醒
    // 内层以 events = 0 监听管道读端，关闭写端触发隐式 EPOLLHUP 时外层 EPOLLET 必须唤醒。
    let mut hup_p = [0i32; 2];
    assert_eq!(call(59, hup_p.as_mut_ptr() as usize, 0, 0), 0);
    let zero_ev = EpollEvent {
        events: 0,
        _pad: 0,
        data: 0x106,
    };
    assert_eq!(
        call6(
            21,
            [
                inner_ep as usize,
                1,
                hup_p[0] as usize,
                (&zero_ev as *const EpollEvent) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]
        ),
        0
    );
    assert_eq!(call(57, hup_p[1] as usize, 0, 0), 0); // 关闭写端触发 EPOLLHUP
    assert_eq!(
        call6(
            22,
            [outer_ep as usize, out_ev.as_mut_ptr() as usize, 2, 0, 0, 0]
        ),
        1
    );
    assert_eq!(call(57, hup_p[0] as usize, 0, 0), 0);
    assert_eq!(call(57, nest_tf2 as usize, 0, 0), 0);
    assert_eq!(call(57, nest_tf as usize, 0, 0), 0);
    assert_eq!(call(57, nest_p[0] as usize, 0, 0), 0);
    assert_eq!(call(57, nest_p[1] as usize, 0, 0), 0);
    assert_eq!(call(57, inner_ep as usize, 0, 0), 0);
    assert_eq!(call(57, outer_ep as usize, 0, 0), 0);

    // 8. 两个定时器共用 SIGUSR1 不丢通知 + sigsuspend 下 SI_TIMER overrun 不归零 +
    //    SIGEV_THREAD_ID 跨线程投递 + execve 撤回旧 SI_TIMER + 定时器 SIGCONT 唤醒 SIGSTOP。
    let pt_child = fork();
    if pt_child == 0 {
        let mask_usr1: u64 = 1 << (10 - 1);
        assert_eq!(
            call6(135, [0, (&mask_usr1 as *const u64) as usize, 0, 8, 0, 0]),
            0
        );
        let mut t1 = -1i32;
        let mut t2 = -1i32;
        let sev1 = Sigevent {
            sigev_value: 111,
            sigev_signo: 10,
            sigev_notify: 0,
            sigev_notify_tid: 0,
            _pad: [0; 11],
        };
        let sev2 = Sigevent {
            sigev_value: 222,
            sigev_signo: 10,
            sigev_notify: 0,
            sigev_notify_tid: 0,
            _pad: [0; 11],
        };
        assert_eq!(
            call(
                107,
                1,
                (&sev1 as *const Sigevent) as usize,
                (&mut t1 as *mut i32) as usize,
            ),
            0
        );
        assert_eq!(
            call(
                107,
                1,
                (&sev2 as *const Sigevent) as usize,
                (&mut t2 as *mut i32) as usize,
            ),
            0
        );
        assert_eq!(
            call6(
                110,
                [
                    t1 as usize,
                    1,
                    (&abs_past as *const Itimerspec) as usize,
                    0,
                    0,
                    0,
                ]
            ),
            0
        );
        assert_eq!(
            call6(
                110,
                [
                    t2 as usize,
                    1,
                    (&abs_past as *const Itimerspec) as usize,
                    0,
                    0,
                    0,
                ]
            ),
            0
        );
        let mut si1 = SigInfoTimer::zeroed();
        let mut si2 = SigInfoTimer::zeroed();
        assert_eq!(
            call6(
                137,
                [
                    (&mask_usr1 as *const u64) as usize,
                    (&mut si1 as *mut SigInfoTimer) as usize,
                    (&ts_zero as *const Timespec) as usize,
                    8,
                    0,
                    0,
                ]
            ),
            10
        );
        assert_eq!(
            call6(
                137,
                [
                    (&mask_usr1 as *const u64) as usize,
                    (&mut si2 as *mut SigInfoTimer) as usize,
                    (&ts_zero as *const Timespec) as usize,
                    8,
                    0,
                    0,
                ]
            ),
            10
        );
        let v1 = si1.si_value;
        let v2 = si2.si_value;
        assert!((v1 == 111 && v2 == 222) || (v1 == 222 && v2 == 111));
        assert_eq!(call(111, t1 as usize, 0, 0), 0);
        assert_eq!(call(111, t2 as usize, 0, 0), 0);

        // sigsuspend 下 SI_TIMER overrun 不归零。
        TIMER_SEEN_OVERRUN.store(0, Ordering::SeqCst);
        let act = KernelSigAction {
            sa_handler: timer_overrun_handler as *const () as usize,
            sa_flags: 4, // SA_SIGINFO
            sa_mask: 0,
        };
        assert_eq!(
            call6(
                134,
                [10, (&act as *const KernelSigAction) as usize, 0, 8, 0, 0]
            ),
            0
        );
        let mut ov_t = -1i32;
        assert_eq!(
            call(
                107,
                1,
                (&sev1 as *const Sigevent) as usize,
                (&mut ov_t as *mut i32) as usize,
            ),
            0
        );
        let ov_spec = Itimerspec {
            it_interval: Timespec {
                tv_sec: 0,
                tv_nsec: 2_000_000,
            },
            it_value: Timespec {
                tv_sec: 0,
                tv_nsec: 2_000_000,
            },
        };
        assert_eq!(
            call6(
                110,
                [
                    ov_t as usize,
                    0,
                    (&ov_spec as *const Itimerspec) as usize,
                    0,
                    0,
                    0,
                ]
            ),
            0
        );
        assert_eq!(
            call(101, (&sleep_10ms as *const Timespec) as usize, 0, 0),
            0
        );
        let empty_mask = 0u64;
        assert_eq!(
            call(133, (&empty_mask as *const u64) as usize, 8, 0),
            -4 // EINTR
        );
        assert!(TIMER_SEEN_OVERRUN.load(Ordering::SeqCst) >= 1);
        let ov_before_disarm = call(109, ov_t as usize, 0, 0);
        assert!(ov_before_disarm >= 1);
        // timer_settime 停表不得清零最近一次已投递信号的 last_overrun。
        let disarm_spec = Itimerspec::default();
        assert_eq!(
            call6(
                110,
                [
                    ov_t as usize,
                    0,
                    (&disarm_spec as *const Itimerspec) as usize,
                    0,
                    0,
                    0,
                ]
            ),
            0
        );
        assert_eq!(call(109, ov_t as usize, 0, 0), ov_before_disarm);
        assert_eq!(call(111, ov_t as usize, 0, 0), 0);

        // SIGEV_THREAD_ID 跨线程投递。
        let mask_usr2: u64 = 1 << (12 - 1);
        assert_eq!(
            call6(135, [0, (&mask_usr2 as *const u64) as usize, 0, 8, 0, 0]),
            0
        );
        THREAD_MODE.store(3, Ordering::SeqCst);
        THREAD_STATE.store(0, Ordering::SeqCst);
        let tstack = call6(222, [0, 32768, 3, 0x22, usize::MAX, 0]) as usize;
        assert_ne!(tstack as isize, -1);
        let ctid = unsafe {
            clone_worker(
                0x10f00, // CLONE_VM|FS|FILES|SIGHAND|THREAD
                tstack + 32768,
                0,
                0,
                0,
            )
        };
        assert!(ctid > 0);
        let mut dir_t = -1i32;
        let sev_tid = Sigevent {
            sigev_value: 0x55aa,
            sigev_signo: 12, // SIGUSR2
            sigev_notify: 4, // SIGEV_THREAD_ID
            sigev_notify_tid: ctid as i32,
            _pad: [0; 11],
        };
        assert_eq!(
            call(
                107,
                1,
                (&sev_tid as *const Sigevent) as usize,
                (&mut dir_t as *mut i32) as usize,
            ),
            0
        );
        let dir_spec = Itimerspec {
            it_interval: Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: Timespec {
                tv_sec: 0,
                tv_nsec: 3_000_000,
            },
        };
        assert_eq!(
            call6(
                110,
                [
                    dir_t as usize,
                    0,
                    (&dir_spec as *const Itimerspec) as usize,
                    0,
                    0,
                    0,
                ]
            ),
            0
        );
        while THREAD_STATE.load(Ordering::SeqCst) == 0 {
            call(98, THREAD_STATE.as_ptr() as usize, 128, 0);
        }
        assert_eq!(THREAD_STATE.load(Ordering::SeqCst), 1);
        assert_eq!(call(111, dir_t as usize, 0, 0), 0);
        assert_eq!(call(215, tstack, 32768, 0), 0);
        exit(0);
    }
    assert_eq!(wait(pt_child), 0);

    // execve 撤回队列中旧 SI_TIMER（保留普通 kill 信号）。
    let exec_t = fork();
    if exec_t == 0 {
        let mask_both: u64 = (1 << (10 - 1)) | (1 << (12 - 1));
        assert_eq!(
            call6(135, [0, (&mask_both as *const u64) as usize, 0, 8, 0, 0]),
            0
        );
        let mut etid = -1i32;
        let sev_ex = Sigevent {
            sigev_value: 0x777,
            sigev_signo: 10, // SIGUSR1
            sigev_notify: 0,
            sigev_notify_tid: 0,
            _pad: [0; 11],
        };
        assert_eq!(
            call(
                107,
                1,
                (&sev_ex as *const Sigevent) as usize,
                (&mut etid as *mut i32) as usize,
            ),
            0
        );
        assert_eq!(
            call6(
                110,
                [
                    etid as usize,
                    1,
                    (&abs_past as *const Itimerspec) as usize,
                    0,
                    0,
                    0,
                ]
            ),
            0
        );
        let me = call(172, 0, 0, 0);
        assert_eq!(call(129, me as usize, 12, 0), 0); // 普通 kill(SIGUSR2)
        let name = c"/init".as_ptr() as usize;
        let argv = [name, c"exec-timer".as_ptr() as usize, 0];
        call(221, name, argv.as_ptr() as usize, 0);
        exit(116);
    }
    assert_eq!(wait(exec_t), 0);

    // 定时器触发 SIGCONT 唤醒处于 SIGSTOP 的子进程。
    let stop_c = fork();
    if stop_c == 0 {
        let mut ct = -1i32;
        let sev_cont = Sigevent {
            sigev_value: 0,
            sigev_signo: 18, // SIGCONT
            sigev_notify: 0,
            sigev_notify_tid: 0,
            _pad: [0; 11],
        };
        assert_eq!(
            call(
                107,
                1,
                (&sev_cont as *const Sigevent) as usize,
                (&mut ct as *mut i32) as usize,
            ),
            0
        );
        let cont_spec = Itimerspec {
            it_interval: Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: Timespec {
                tv_sec: 0,
                tv_nsec: 15_000_000,
            },
        };
        assert_eq!(
            call6(
                110,
                [
                    ct as usize,
                    0,
                    (&cont_spec as *const Itimerspec) as usize,
                    0,
                    0,
                    0,
                ]
            ),
            0
        );
        let me = call(172, 0, 0, 0);
        assert_eq!(call(129, me as usize, 19, 0), 0); // SIGSTOP
        exit(0);
    }
    let mut stop_st = 0i32;
    assert_eq!(
        call6(
            260,
            [
                stop_c as usize,
                (&mut stop_st as *mut i32) as usize,
                2,
                0,
                0,
                0
            ]
        ),
        stop_c
    ); // WUNTRACED
    assert_eq!(stop_st & 0xff, 0x7f);
    assert_eq!((stop_st >> 8) & 0xff, 19);
    assert_eq!(wait(stop_c), 0);

    write(1, b"user: eventfd/timerfd/epoll/posix-timers ok\n");
}

fn check_proc_file_pipe_primitives() {
    #[repr(C)]
    struct IoVec {
        iov_base: usize,
        iov_len: usize,
    }
    const _: () = assert!(core::mem::size_of::<IoVec>() == 16);
    const _: () = assert!(core::mem::offset_of!(IoVec, iov_len) == 8);

    #[repr(C)]
    #[derive(Default)]
    struct RLimit64 {
        rlim_cur: u64,
        rlim_max: u64,
    }
    const _: () = assert!(core::mem::size_of::<RLimit64>() == 16);

    #[repr(C)]
    #[derive(Default)]
    struct Stat {
        st_dev: u64,
        st_ino: u64,
        st_mode: u32,
        st_nlink: u32,
        st_uid: u32,
        st_gid: u32,
        st_rdev: u64,
        __pad1: u64,
        st_size: i64,
        st_blksize: i32,
        __pad2: i32,
        st_blocks: i64,
        st_atime: i64,
        st_atime_nsec: i64,
        st_mtime: i64,
        st_mtime_nsec: i64,
        st_ctime: i64,
        st_ctime_nsec: i64,
        __unused: [u32; 2],
    }
    const _: () = assert!(core::mem::size_of::<Stat>() == 128);
    const _: () = assert!(core::mem::offset_of!(Stat, st_mode) == 16);
    const _: () = assert!(core::mem::offset_of!(Stat, st_size) == 48);

    const AT_FDCWD: usize = (-100isize) as usize;
    let call6 = |nr: usize, args: [usize; 6]| syscall(nr, args);
    let open_at = |dirfd: usize, path: &[u8], flags: usize, mode: usize| -> isize {
        call6(56, [dirfd, path.as_ptr() as usize, flags, mode, 0, 0])
    };

    // 1. PID 1 信号免疫：对 PID 1 发送 SIGKILL 不应杀死 init。
    assert_eq!(call(129, 1, 9, 0), 0);

    // 2. F_SETPIPE_SZ / F_GETPIPE_SZ：真实扩容、2 的幂取整、EBUSY、负数 EINVAL、0 夹到单页、root 可超 1 MiB、非管道 EBADF。
    let mut p_sz = [0i32; 2];
    assert_eq!(call(59, p_sz.as_mut_ptr() as usize, 0x800, 0), 0); // O_NONBLOCK
    assert_eq!(call(25, p_sz[1] as usize, 1032, 0), 4096);
    assert_eq!(call(25, p_sz[1] as usize, 1031, 8192), 8192);
    assert_eq!(call(25, p_sz[1] as usize, 1032, 0), 8192);
    let big_pipe_buf = [0x33u8; 8192];
    assert_eq!(write(p_sz[1] as usize, &big_pipe_buf), 8192);
    assert_eq!(call(25, p_sz[1] as usize, 1031, 4096), -16); // EBUSY (< buffered)
    assert_eq!(call(25, p_sz[1] as usize, 1031, 12288), 16384); // power-of-two rounding
    assert_eq!(call(25, p_sz[1] as usize, 1031, 0xffff_ffff), -22); // negative -> EINVAL
    assert_eq!(call(25, 0, 1032, 0), -9); // non-pipe -> EBADF
    assert_eq!(call(25, 0, 1031, 4096), -9); // non-pipe -> EBADF
    assert_eq!(call(57, p_sz[0] as usize, 0, 0), 0);
    assert_eq!(call(57, p_sz[1] as usize, 0, 0), 0);

    let mut sz_p = [0i32; 2];
    assert_eq!(call(59, sz_p.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(call(25, sz_p[1] as usize, 1031, 0), 4096);
    assert_eq!(
        call(25, sz_p[1] as usize, 1031, 2 * 1024 * 1024),
        2 * 1024 * 1024
    );
    assert_eq!(call(57, sz_p[0] as usize, 0, 0), 0);
    assert_eq!(call(57, sz_p[1] as usize, 0, 0), 0);

    // 3. mincore + MADV_WILLNEED：区分懒匿名未触碰页（0）与已触碰/预落页（1），越界 len=0 报 ENOMEM，vec 位于未触碰页时先采样再写回。
    assert_eq!(call(232, 0x40_0000_0000, 0, 0), -12); // high addr len=0 -> ENOMEM
    let mc = syscall(222, [0, 8192, 3, 0x22, usize::MAX, 0]);
    assert!(mc > 0);
    let mc = mc as usize;
    unsafe { *(mc as *mut u8) = 1 };
    assert_eq!(call(232, mc, 8192, 0), -14); // EFAULT
    let mut vec = [0xffu8; 2];
    assert_eq!(call(232, mc, 8192, vec.as_mut_ptr() as usize), 0);
    assert_eq!(vec, [1, 0]);
    // vec_ptr 落在未触碰第 2 页上时，采样仍应看到 [1, 0]，写回后再物化该页。
    assert_eq!(call(232, mc, 8192, mc + 4096), 0);
    assert_eq!(unsafe { *(mc as *const u8).add(4096) }, 1);
    assert_eq!(unsafe { *(mc as *const u8).add(4097) }, 0);
    assert_eq!(call(232, mc, 8192, vec.as_mut_ptr() as usize), 0);
    assert_eq!(vec, [1, 1]);
    assert_eq!(call(215, mc, 8192, 0), 0);

    let mc2 = syscall(222, [0, 8192, 3, 0x22, usize::MAX, 0]);
    assert!(mc2 > 0);
    let mc2 = mc2 as usize;
    assert_eq!(call(233, mc2, 8192, 3), 0); // MADV_WILLNEED 预落页
    assert_eq!(call(232, mc2, 8192, vec.as_mut_ptr() as usize), 0);
    assert_eq!(vec, [1, 1]);
    assert_eq!(call(215, mc2, 8192, 0), 0);

    // 4. fallocate + SEEK_DATA / SEEK_HOLE + RLIMIT_FSIZE（打洞豁免、扩展拦截、TmpFs 真实块分配/释放）。
    assert_eq!(call6(47, [usize::MAX, 0, usize::MAX, 0, 0, 0]), -9); // invalid fd -> EBADF
    assert_eq!(call(62, 0, 0, 3), -29); // console SEEK_DATA -> ESPIPE
    let dir_fd = open_at(AT_FDCWD, b"/tmp\0", 0o200000, 0);
    assert!(dir_fd >= 0);
    assert_eq!(call(62, dir_fd as usize, 0, 3), -22); // dir SEEK_DATA -> EINVAL
    assert_eq!(call(62, dir_fd as usize, 0, 4), -22); // dir SEEK_HOLE -> EINVAL
    let ffd = open_at(AT_FDCWD, b"/tmp/falloc-test\0", 0o102, 0o600);
    assert!(ffd >= 0);
    assert_eq!(call6(47, [ffd as usize, 1, 0, 4096, 0, 0]), -95); // KEEP_SIZE alone -> EOPNOTSUPP
    assert_eq!(call6(47, [ffd as usize, 0, 0, 4096, 0, 0]), 0);
    let mut st = Stat::default();
    assert_eq!(
        call(80, ffd as usize, (&mut st as *mut Stat) as usize, 0),
        0
    );
    assert_eq!(st.st_size, 4096);
    assert!(st.st_blocks > 0); // TmpFs 真实预分配页
    assert_eq!(write(ffd as usize, b"ABCD"), 4);
    assert_eq!(call6(47, [ffd as usize, 3, 1, 2, 0, 0]), 0); // PUNCH_HOLE | KEEP_SIZE
    assert_eq!(call(62, ffd as usize, 0, 0), 0);
    assert_eq!(call(62, ffd as usize, 0, 3), 0); // SEEK_DATA
    assert_eq!(call(62, ffd as usize, 0, 4), 4096); // SEEK_HOLE -> EOF
    assert_eq!(call(62, ffd as usize, 4096, 4), -6); // past EOF -> ENXIO
    assert_eq!(call(62, ffd as usize, 0, 0), 0);
    let mut fbuf = [0u8; 4];
    assert_eq!(read(ffd as usize, &mut fbuf), 4);
    assert_eq!(&fbuf, b"A\0\0D");
    assert_eq!(call6(47, [ffd as usize, 3, 0, 4096, 0, 0]), 0); // 整页打洞释放 TmpFs 页
    assert_eq!(
        call(80, ffd as usize, (&mut st as *mut Stat) as usize, 0),
        0
    );
    assert_eq!(st.st_size, 4096);
    assert_eq!(st.st_blocks, 0);

    // RLIMIT_FSIZE < size 时：PUNCH_HOLE | KEEP_SIZE 仅在既有长度内打洞应成功，扩展应返回 -EFBIG（并投递 SIGXFSZ）。
    let child = fork();
    if child == 0 {
        #[repr(C)]
        struct KernelSigAction {
            sa_handler: usize,
            sa_flags: usize,
            sa_mask: u64,
        }
        const _: () = assert!(core::mem::size_of::<KernelSigAction>() == 24);
        let ignore = KernelSigAction {
            sa_handler: 1,
            sa_flags: 0,
            sa_mask: 0,
        };
        assert_eq!(
            call6(
                134,
                [25, (&ignore as *const KernelSigAction) as usize, 0, 8, 0, 0]
            ),
            0
        ); // SIGXFSZ = SIG_IGN
        let lim = RLimit64 {
            rlim_cur: 16,
            rlim_max: 16,
        };
        assert_eq!(call(164, 1, (&lim as *const RLimit64) as usize, 0), 0); // setrlimit(RLIMIT_FSIZE)
        assert_eq!(call6(47, [ffd as usize, 3, 0, 64, 0, 0]), 0);
        assert_eq!(call6(47, [ffd as usize, 0, 0, 8192, 0, 0]), -27); // EFBIG
        exit(0);
    }
    assert_eq!(wait(child), 0);
    assert_eq!(call(57, ffd as usize, 0, 0), 0);
    assert_eq!(
        call(35, AT_FDCWD, b"/tmp/falloc-test\0".as_ptr() as usize, 0),
        0
    );

    // 5. mknodat（/tmp 下普通文件与 FIFO 节点、S_IFDIR 报 EPERM、S_IFLNK 报 EINVAL、非 root 已存在路径优先 EEXIST）。
    assert_eq!(
        call6(
            33,
            [
                AT_FDCWD,
                b"/tmp/mk_reg\0".as_ptr() as usize,
                0o100644,
                0,
                0,
                0
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            33,
            [
                AT_FDCWD,
                b"/tmp/mk_fifo\0".as_ptr() as usize,
                0o010644,
                0,
                0,
                0
            ]
        ),
        0
    );
    assert_eq!(
        call6(
            33,
            [
                AT_FDCWD,
                b"/tmp/mk_dir\0".as_ptr() as usize,
                0o040755,
                0,
                0,
                0
            ]
        ),
        -1
    ); // S_IFDIR -> EPERM
    assert_eq!(
        call6(
            33,
            [
                AT_FDCWD,
                b"/tmp/mk_lnk\0".as_ptr() as usize,
                0o120777,
                0,
                0,
                0
            ]
        ),
        -22
    ); // S_IFLNK -> EINVAL
    let child = fork();
    if child == 0 {
        assert_eq!(call(147, 1000, 1000, 1000), 0);
        assert_eq!(
            call6(
                33,
                [
                    AT_FDCWD,
                    b"/tmp/mk_reg\0".as_ptr() as usize,
                    0o020600,
                    0,
                    0,
                    0
                ]
            ),
            -17
        ); // EEXIST before EPERM
        assert_eq!(
            call6(
                33,
                [
                    AT_FDCWD,
                    b"/tmp/mk_chr\0".as_ptr() as usize,
                    0o020600,
                    0,
                    0,
                    0
                ]
            ),
            -1
        ); // non-root char device -> EPERM
        exit(0);
    }
    assert_eq!(wait(child), 0);
    assert_eq!(call(35, AT_FDCWD, b"/tmp/mk_reg\0".as_ptr() as usize, 0), 0);
    assert_eq!(
        call(35, AT_FDCWD, b"/tmp/mk_fifo\0".as_ptr() as usize, 0),
        0
    );

    // 6. splice / tee / vmsplice（含 S_ISUID 清除、满管阻塞/非阻塞保序、未知 flags 与 EFAULT）。
    let mut p1 = [0i32; 2];
    let mut p2 = [0i32; 2];
    assert_eq!(call(59, p1.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(call(59, p2.as_mut_ptr() as usize, 0, 0), 0);
    let payload = b"splice-tee-ok";
    let iov = IoVec {
        iov_base: payload.as_ptr() as usize,
        iov_len: payload.len(),
    };
    assert_eq!(
        call6(
            75,
            [p1[1] as usize, (&iov as *const IoVec) as usize, 1, 0, 0, 0]
        ),
        payload.len() as isize
    );
    assert_eq!(
        call6(77, [p1[0] as usize, p2[1] as usize, payload.len(), 0, 0, 0]),
        payload.len() as isize
    );
    let mut out1 = [0u8; 32];
    let mut out2 = [0u8; 32];
    assert_eq!(
        read(p2[0] as usize, &mut out2[..payload.len()]),
        payload.len() as isize
    );
    assert_eq!(&out2[..payload.len()], payload);
    let sp_fd = open_at(AT_FDCWD, b"/tmp/sp_out\0", 0o100 | 0o1000 | 2, 0o600);
    assert!(sp_fd >= 0);
    let mut off_out = 0i64;
    assert_eq!(
        call6(
            76,
            [
                p1[0] as usize,
                0,
                sp_fd as usize,
                (&mut off_out as *mut i64) as usize,
                payload.len(),
                0,
            ]
        ),
        payload.len() as isize
    );
    assert_eq!(off_out as usize, payload.len());
    assert_eq!(
        read(sp_fd as usize, &mut out1[..payload.len()]),
        payload.len() as isize
    );
    assert_eq!(&out1[..payload.len()], payload);
    assert_eq!(call(57, sp_fd as usize, 0, 0), 0);
    assert_eq!(call(35, AT_FDCWD, b"/tmp/sp_out\0".as_ptr() as usize, 0), 0);
    assert_eq!(call(57, p1[0] as usize, 0, 0), 0);
    assert_eq!(call(57, p1[1] as usize, 0, 0), 0);
    assert_eq!(call(57, p2[0] as usize, 0, 0), 0);
    assert_eq!(call(57, p2[1] as usize, 0, 0), 0);

    // 非 root 通过 fallocate / splice 修改普通文件清除 S_ISUID。
    let suid_fd = open_at(AT_FDCWD, b"/tmp/sp_suid\0", 0o100 | 0o1000 | 2, 0o666);
    assert!(suid_fd >= 0);
    assert_eq!(call(52, suid_fd as usize, 0o4777, 0), 0);
    let child = fork();
    if child == 0 {
        assert_eq!(call(147, 1000, 1000, 1000), 0);
        assert_eq!(call6(47, [suid_fd as usize, 0, 0, 16, 0, 0]), 0);
        exit(0);
    }
    assert_eq!(wait(child), 0);
    assert_eq!(
        call(80, suid_fd as usize, (&mut st as *mut Stat) as usize, 0),
        0
    );
    assert_eq!(st.st_mode & 0o4000, 0);

    assert_eq!(call(52, suid_fd as usize, 0o4777, 0), 0);
    let mut sp_p = [0i32; 2];
    assert_eq!(call(59, sp_p.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(write(sp_p[1] as usize, b"suid"), 4);
    let child = fork();
    if child == 0 {
        assert_eq!(call(147, 1000, 1000, 1000), 0);
        assert_eq!(
            call6(76, [sp_p[0] as usize, 0, suid_fd as usize, 0, 4, 0]),
            4
        );
        exit(0);
    }
    assert_eq!(wait(child), 0);
    assert_eq!(
        call(80, suid_fd as usize, (&mut st as *mut Stat) as usize, 0),
        0
    );
    assert_eq!(st.st_mode & 0o4000, 0);
    assert_eq!(call(57, sp_p[0] as usize, 0, 0), 0);
    assert_eq!(call(57, sp_p[1] as usize, 0, 0), 0);
    assert_eq!(call(57, suid_fd as usize, 0, 0), 0);
    assert_eq!(
        call(35, AT_FDCWD, b"/tmp/sp_suid\0".as_ptr() as usize, 0),
        0
    );

    // splice 目标管道满时非阻塞返回 -EAGAIN 且不丢源管道字节，阻塞模式等待唤醒。
    let mut fp1 = [0i32; 2];
    let mut fp2 = [0i32; 2];
    assert_eq!(call(59, fp1.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(call(59, fp2.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(call(25, fp2[1] as usize, 1031, 4096), 4096);
    let fill = [b'x'; 512];
    for _ in 0..8 {
        assert_eq!(write(fp2[1] as usize, &fill), 512);
    }
    assert_eq!(write(fp1[1] as usize, b"keep1234"), 8);
    assert_eq!(
        call6(76, [fp1[0] as usize, 0, fp2[1] as usize, 0, 8, 2]),
        -11
    );
    let child = fork();
    if child == 0 {
        assert_eq!(call6(76, [fp1[0] as usize, 0, fp2[1] as usize, 0, 8, 0]), 8);
        exit(0);
    }
    let mut drain = [0u8; 512];
    for _ in 0..8 {
        assert_eq!(read(fp2[0] as usize, &mut drain), 512);
    }
    assert_eq!(wait(child), 0);
    let mut kept = [0u8; 8];
    assert_eq!(read(fp2[0] as usize, &mut kept), 8);
    assert_eq!(&kept, b"keep1234");
    assert_eq!(call(57, fp1[0] as usize, 0, 0), 0);
    assert_eq!(call(57, fp1[1] as usize, 0, 0), 0);
    assert_eq!(call(57, fp2[0] as usize, 0, 0), 0);
    assert_eq!(call(57, fp2[1] as usize, 0, 0), 0);

    // splice/tee/vmsplice 未知 flags、权限/目录校验与 vmsplice 长度溢出/EFAULT 不丢管道字节。
    let mut vm_p = [0i32; 2];
    assert_eq!(call(59, vm_p.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(write(vm_p[1] as usize, b"safe"), 4);
    assert_eq!(
        call6(76, [dir_fd as usize, 0, vm_p[1] as usize, 0, 4, 0]),
        -22
    ); // splice(dir -> pipe) -> EINVAL
    assert_eq!(call(57, dir_fd as usize, 0, 0), 0);
    assert_eq!(
        call6(77, [vm_p[1] as usize, vm_p[1] as usize, 4, 0, 0, 0]),
        -9
    ); // tee(write-only fd_in) -> EBADF
    assert_eq!(
        call6(77, [vm_p[0] as usize, vm_p[0] as usize, 4, 0, 0, 0]),
        -9
    ); // tee(read-only fd_out) -> EBADF
    let overflow_iov = IoVec {
        iov_base: payload.as_ptr() as usize,
        iov_len: usize::MAX,
    };
    assert_eq!(
        call6(
            75,
            [
                vm_p[1] as usize,
                (&overflow_iov as *const IoVec) as usize,
                1,
                0,
                0,
                0
            ]
        ),
        -22
    ); // vmsplice total iov_len > isize::MAX -> EINVAL without writing
    assert_eq!(
        call6(76, [vm_p[0] as usize, 0, vm_p[1] as usize, 0, 4, 0x100]),
        -22
    );
    assert_eq!(
        call6(77, [vm_p[0] as usize, vm_p[1] as usize, 4, 0x100, 0, 0]),
        -22
    );
    let bad_iov = IoVec {
        iov_base: 0,
        iov_len: 4,
    };
    assert_eq!(
        call6(
            75,
            [
                vm_p[0] as usize,
                (&bad_iov as *const IoVec) as usize,
                1,
                0x100,
                0,
                0
            ]
        ),
        -22
    );
    assert_eq!(
        call6(
            75,
            [
                vm_p[0] as usize,
                (&bad_iov as *const IoVec) as usize,
                1,
                0,
                0,
                0
            ]
        ),
        -14
    );
    let mut safe_buf = [0u8; 4];
    assert_eq!(read(vm_p[0] as usize, &mut safe_buf), 4);
    assert_eq!(&safe_buf, b"safe");
    assert_eq!(call(57, vm_p[0] as usize, 0, 0), 0);
    assert_eq!(call(57, vm_p[1] as usize, 0, 0), 0);

    // 扩容后单次 splice 超过 4 KiB（8192 字节）应一次性搬完，不截断在 4096；只读 off_out_ptr 预检报 EFAULT 且不丢管道字节。
    let mut big_p = [0i32; 2];
    assert_eq!(call(59, big_p.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(call(25, big_p[1] as usize, 1031, 8192), 8192);
    let big_fd = open_at(AT_FDCWD, b"/tmp/sp_big\0", 0o100 | 0o1000 | 2, 0o600);
    assert!(big_fd >= 0);
    let big_src = [0x5au8; 8192];
    assert_eq!(write(big_p[1] as usize, &big_src), 8192);
    let ro_page = syscall(222, [0, 4096, 1, 0x22, usize::MAX, 0]); // PROT_READ | MAP_PRIVATE | MAP_ANON
    assert!(ro_page > 0);
    assert_eq!(
        call6(
            76,
            [
                big_p[0] as usize,
                0,
                big_fd as usize,
                ro_page as usize,
                8192,
                0
            ]
        ),
        -14
    ); // EFAULT on read-only off_out_ptr without consuming pipe
    assert_eq!(call(215, ro_page as usize, 4096, 0), 0);
    let mut big_off = 0i64;
    assert_eq!(
        call6(
            76,
            [
                big_p[0] as usize,
                0,
                big_fd as usize,
                (&mut big_off as *mut i64) as usize,
                8192,
                0,
            ]
        ),
        8192
    );
    assert_eq!(big_off, 8192);
    let mut big_back = [0u8; 8192];
    assert_eq!(read(big_fd as usize, &mut big_back), 8192);
    assert_eq!(big_back, big_src);
    assert_eq!(call(57, big_fd as usize, 0, 0), 0);
    assert_eq!(call(35, AT_FDCWD, b"/tmp/sp_big\0".as_ptr() as usize, 0), 0);
    assert_eq!(call(57, big_p[0] as usize, 0, 0), 0);
    assert_eq!(call(57, big_p[1] as usize, 0, 0), 0);

    write(1, b"user: proc/file/pipe primitives ok\n");
}

fn check_lazy_anon_mmap() {
    // 128 MiB 私有匿名映射在 128 MiB QEMU 下必须按需缺页分配：瞬时成功、零多余页帧占用。
    const BIG_LEN: usize = 128 * 1024 * 1024;
    let base = syscall(222, [0, BIG_LEN, 3, 0x22, usize::MAX, 0]);
    assert!(base > 0);
    let base = base as usize;
    // 未触碰页首次读（load page fault）应返回 0，首次写（store page fault）可正常落页。
    assert_eq!(unsafe { *(base as *const u64) }, 0);
    unsafe { *((base + 64 * 1024 * 1024) as *mut u64) = 0xfeed_face_cafe_babe };
    assert_eq!(
        unsafe { *((base + 64 * 1024 * 1024) as *const u64) },
        0xfeed_face_cafe_babe
    );
    // 内核态 read 直接写入尚未触碰过的懒匿名页（验证 Memory::check 按需具象化）。
    let mut pfds = [0i32; 2];
    assert_eq!(call(59, pfds.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(write(pfds[1] as usize, b"lazy-io"), 7);
    let io_page = base + 32 * 1024 * 1024;
    assert_eq!(call(63, pfds[0] as usize, io_page, 7), 7);
    assert_eq!(
        unsafe { core::slice::from_raw_parts(io_page as *const u8, 7) },
        b"lazy-io"
    );
    assert_eq!(call(57, pfds[0] as usize, 0, 0), 0);
    assert_eq!(call(57, pfds[1] as usize, 0, 0), 0);
    // mprotect 切分未触碰区间为 PROT_NONE，子进程触碰应收到 SIGSEGV，不影响父进程。
    let guard = base + 16 * 1024 * 1024;
    assert_eq!(call(226, guard, 8192, 0), 0);
    let bad = fork();
    if bad == 0 {
        let _ = unsafe { (guard as *const u8).read_volatile() };
        exit(0);
    }
    assert_eq!(wait(bad), 11); // SIGSEGV
    assert_eq!(call(226, guard, 8192, 3), 0);
    unsafe { *(guard as *mut u32) = 0x1357_2468 };
    assert_eq!(unsafe { *(guard as *const u32) }, 0x1357_2468);
    // fork 继承 128 MiB 懒区间：父子写已触碰页走 COW，未触碰页各自按需分配。
    let child = fork();
    if child == 0 {
        assert_eq!(
            unsafe { *((base + 64 * 1024 * 1024) as *const u64) },
            0xfeed_face_cafe_babe
        );
        unsafe { *((base + 64 * 1024 * 1024) as *mut u64) = 0x1111_2222_3333_4444 };
        assert_eq!(unsafe { *((base + 96 * 1024 * 1024) as *const u64) }, 0);
        unsafe { *((base + 96 * 1024 * 1024) as *mut u64) = 0x5555_6666_7777_8888 };
        exit(0);
    }
    assert_eq!(wait(child), 0);
    assert_eq!(
        unsafe { *((base + 64 * 1024 * 1024) as *const u64) },
        0xfeed_face_cafe_babe
    );
    assert_eq!(unsafe { *((base + 96 * 1024 * 1024) as *const u64) }, 0);
    // madvise(MADV_DONTNEED) 回收物理页帧并归零。
    assert_eq!(call(233, base + 64 * 1024 * 1024, 4096, 4), 0);
    assert_eq!(unsafe { *((base + 64 * 1024 * 1024) as *const u64) }, 0);
    // 混合区间（已触碰 + 未触碰）mremap 迁移并扩展。
    let mix = syscall(222, [0, 64 * 1024, 3, 0x22, usize::MAX, 0]);
    assert!(mix > 0);
    let mix = mix as usize;
    unsafe { *((mix + 8192) as *mut u32) = 0xabcd_ef01 };
    let moved = syscall(216, [mix, 64 * 1024, 128 * 1024, 1, 0, 0]);
    assert!(moved > 0);
    let moved = moved as usize;
    assert_eq!(unsafe { *((moved + 8192) as *const u32) }, 0xabcd_ef01);
    assert_eq!(unsafe { *((moved + 4096) as *const u32) }, 0);
    assert_eq!(unsafe { *((moved + 96 * 1024) as *const u32) }, 0);
    assert_eq!(call(215, moved, 128 * 1024, 0), 0);
    assert_eq!(call(215, base, BIG_LEN, 0), 0);
}

#[inline(never)]
fn touch_deep_stack() -> u8 {
    // 跨越初始 32 KiB 栈底并跳过中间页，验证按需扩栈与栈洞缺页均可正常分配。
    let mut buf = [0u8; 64 * 1024];
    let p_low = core::ptr::addr_of_mut!(buf[0]);
    let p_mid = core::ptr::addr_of_mut!(buf[32 * 1024]);
    let p_high = core::ptr::addr_of_mut!(buf[64 * 1024 - 1]);
    unsafe {
        p_low.write_volatile(0x11);
        p_mid.write_volatile(0x22);
        p_high.write_volatile(0x33);
        p_low.read_volatile() ^ p_mid.read_volatile() ^ p_high.read_volatile()
    }
}

fn check_m2_runtime_extras() {
    const CWD: usize = (-100isize) as usize;
    // 1. /tmp 与 /dev/shm 稀疏文件、64 位 utimensat 及 pread64/pwrite64/preadv/pwritev。
    let tfd = syscall(
        56,
        [
            CWD,
            c"/tmp/sparse_check".as_ptr() as usize,
            0x42,
            0o644,
            0,
            0,
        ],
    );
    assert!(tfd >= 0);
    let tfd = tfd as usize;
    let big_off = 1usize << 32;
    assert_eq!(
        syscall(68, [tfd, b"Hi64".as_ptr() as usize, 4, big_off, 0, 0]),
        4
    );
    let mut rbuf = [0u8; 4];
    assert_eq!(
        syscall(67, [tfd, rbuf.as_mut_ptr() as usize, 4, big_off, 0, 0]),
        4
    );
    assert_eq!(&rbuf, b"Hi64");
    let iov_w = [[b"AB".as_ptr() as usize, 2], [b"CD".as_ptr() as usize, 2]];
    assert_eq!(syscall(70, [tfd, iov_w.as_ptr() as usize, 2, 16, 0, 0]), 4);
    let mut v1 = [0u8; 2];
    let mut v2 = [0u8; 2];
    let iov_r = [[v1.as_mut_ptr() as usize, 2], [v2.as_mut_ptr() as usize, 2]];
    assert_eq!(syscall(69, [tfd, iov_r.as_ptr() as usize, 2, 16, 0, 0]), 4);
    assert_eq!((&v1, &v2), (b"AB", b"CD"));
    let future_ts = [[1i64 << 32, 0], [1i64 << 32, 0]];
    assert_eq!(
        syscall(88, [tfd, 0, future_ts.as_ptr() as usize, 0, 0, 0]),
        0
    );
    assert_eq!(call(57, tfd, 0, 0), 0);
    assert_eq!(call(35, CWD, c"/tmp/sparse_check".as_ptr() as usize, 0), 0);
    let shm_fd = syscall(
        56,
        [CWD, c"/dev/shm/probe".as_ptr() as usize, 0x42, 0o600, 0, 0],
    );
    assert!(shm_fd >= 0);
    assert_eq!(call(57, shm_fd as usize, 0, 0), 0);
    assert_eq!(call(35, CWD, c"/dev/shm/probe".as_ptr() as usize, 0), 0);

    // 2. 用户栈按需自动扩展（含跳跃访问中间栈洞）。
    assert_eq!(touch_deep_stack(), 0x11 ^ 0x22 ^ 0x33);

    // 3. RLIMIT_NOFILE 软限制生效与恢复。
    let mut old_lim = [0usize; 2];
    assert_eq!(
        syscall(261, [0, 7, 0, old_lim.as_mut_ptr() as usize, 0, 0]),
        0
    );
    let tight = [5usize, old_lim[1]];
    assert_eq!(syscall(261, [0, 7, tight.as_ptr() as usize, 0, 0, 0]), 0);
    let d1 = call(23, 1, 0, 0);
    let d2 = call(23, 1, 0, 0);
    assert!(d1 >= 0 && d2 >= 0);
    assert_eq!(call(23, 1, 0, 0), -24);
    assert_eq!(call(57, d1 as usize, 0, 0), 0);
    assert_eq!(call(57, d2 as usize, 0, 0), 0);
    assert_eq!(syscall(261, [0, 7, old_lim.as_ptr() as usize, 0, 0, 0]), 0);

    // 普通文件越过文件大小限制只写到边界，下次写入收到 SIGXFSZ。
    let child = fork();
    if child == 0 {
        let set_limit = |resource, soft, hard| {
            let limit = [soft, hard];
            assert_eq!(call(164, resource, limit.as_ptr() as usize, 0), 0);
        };
        let mmap = |prot| syscall(222, [0, 4096, prot, 0x22, usize::MAX, 0]);
        set_limit(9, 0usize, usize::MAX);
        assert_eq!(mmap(0), -12);
        set_limit(9, usize::MAX, usize::MAX);
        set_limit(2, 0, usize::MAX);
        assert_eq!(mmap(3), -12);
        let readonly = mmap(1);
        assert!(readonly > 0);
        assert_eq!(call(226, readonly as usize, 4096, 3), -12);
        assert_eq!(call(215, readonly as usize, 4096, 0), 0);

        let fd = call(279, c"fsize".as_ptr() as usize, 0, 0);
        assert!(fd >= 0);
        let fd = fd as usize;
        assert_eq!(call(46, fd, 8, 0), 0);
        set_limit(1, 3, usize::MAX);
        assert_eq!(call(46, fd, 5, 0), 0); // 缩小文件允许仍高于限制。
        assert_eq!(write(fd, b"12345"), 3);
        write(fd, b"4");
        exit(99);
    }
    assert_eq!(wait(child), 25);

    let child = fork();
    if child == 0 {
        let limit = [1usize, 1];
        assert_eq!(call(164, 6, limit.as_ptr() as usize, 0), 0);
        assert_eq!(call(146, 12345, 0, 0), 0);
        assert_eq!(call(220, 17, 0, 0), -11);
        exit(0);
    }
    assert_eq!(wait(child), 0);

    for (hard, signal) in [(usize::MAX, 24), (0, 9)] {
        let child = fork();
        if child == 0 {
            let limit = [0usize, hard];
            assert_eq!(call(164, 0, limit.as_ptr() as usize, 0), 0);
            exit(99);
        }
        assert_eq!(wait(child), signal);
    }

    // 4. System V 共享内存（父子共享并随 IPC_RMID + shmdt 完整回收）。
    let shmid = call(194, 0, 4096, 0o600);
    assert!(shmid > 0);
    let shmptr = call(196, shmid as usize, 0, 0);
    assert!(shmptr > 0);
    let child = fork();
    if child == 0 {
        unsafe {
            (shmptr as *mut u8).write_volatile(0x6d);
        }
        assert_eq!(call(197, shmptr as usize, 0, 0), 0);
        exit(0);
    }
    assert_eq!(wait(child), 0);
    assert_eq!(unsafe { (shmptr as *const u8).read_volatile() }, 0x6d);
    assert_eq!(call(195, shmid as usize, 0, 0), 0);
    assert_eq!(call(197, shmptr as usize, 0, 0), 0);

    // 5. 调度/亲和性、clock_getres/clock_nanosleep、mlockall、syslog 与 AF_UNIX socketpair。
    let mut mask = [0u8; 8];
    assert_eq!(call(123, 0, 8, mask.as_mut_ptr() as usize), 8);
    assert_eq!(mask[0], 1);
    assert_eq!(call(122, 0, 8, mask.as_ptr() as usize), 0);
    let prio = 10i32;
    assert_eq!(call(119, 0, 1, (&raw const prio) as usize), 0);
    assert_eq!(call(120, 0, 0, 0), 1);
    let mut got_prio = 0i32;
    assert_eq!(call(121, 0, (&raw mut got_prio) as usize, 0), 0);
    assert_eq!(got_prio, 10);
    let zero_prio = 0i32;
    assert_eq!(call(119, 0, 0, (&raw const zero_prio) as usize), 0);
    assert_eq!(call(125, 1, 0, 0), 99);
    assert_eq!(call(126, 1, 0, 0), 1);
    let mut res = [0u64; 2];
    assert_eq!(call(114, 1, res.as_mut_ptr() as usize, 0), 0);
    assert!(res[1] > 0);
    let short_sleep = [0u64, 1_000_000];
    assert_eq!(
        syscall(115, [1, 0, short_sleep.as_ptr() as usize, 0, 0, 0]),
        0
    );
    assert_eq!(call(230, 1, 0, 0), 0);
    assert_eq!(call(231, 0, 0, 0), 0);
    let user_marker = b"user: syslog stdout isolation probe\n";
    assert_eq!(write(1, user_marker), user_marker.len() as isize);
    let mut logbuf = [0u8; 16 * 1024];
    let loglen = call(116, 3, logbuf.as_mut_ptr() as usize, logbuf.len());
    assert!(loglen > 0);
    let log = &logbuf[..loglen as usize];
    let boot_marker = b"FocOS RAM: ";
    assert!(
        log.windows(boot_marker.len())
            .any(|line| line == boot_marker)
    );
    assert!(
        !log.windows(user_marker.len())
            .any(|line| line == user_marker)
    );
    let mut sv = [0i32; 2];
    assert_eq!(syscall(199, [1, 1, 0, sv.as_mut_ptr() as usize, 0, 0]), 0);
    assert_eq!(write(sv[0] as usize, b"ping"), 4);
    let mut spbuf = [0u8; 4];
    assert_eq!(read(sv[1] as usize, &mut spbuf), 4);
    assert_eq!(&spbuf, b"ping");
    assert_eq!(write(sv[1] as usize, b"pong"), 4);
    assert_eq!(read(sv[0] as usize, &mut spbuf), 4);
    assert_eq!(&spbuf, b"pong");
    assert_eq!(call(57, sv[0] as usize, 0, 0), 0);
    assert_eq!(call(57, sv[1] as usize, 0, 0), 0);

    // 6. 复核边界：mlock(PROT_NONE)/未映射返回 -ENOMEM、shmat 重叠返回 -EINVAL、
    //    munmap 同步清理 SHM 附着、dup 无效 fd 返回 -EBADF、TmpFs 同目录重命名覆盖目录 nlink。
    let check_vm_lck = |path: &core::ffi::CStr, expected: &str| {
        let fd = call(56, CWD, path.as_ptr() as usize, 0);
        assert!(fd >= 0);
        let mut buf = [0; 256];
        let len = read(fd as usize, &mut buf);
        assert!(len > 0);
        assert!(
            core::str::from_utf8(&buf[..len as usize])
                .unwrap()
                .contains(expected)
        );
        assert_eq!(call(57, fd as usize, 0, 0), 0);
    };
    let prot_none = syscall(222, [0, 4096, 0, 0x22, usize::MAX, 0]) as usize;
    assert_eq!(call(228, prot_none, 4096, 0), -12);
    check_vm_lck(c"/proc/self/status", "\nVmLck:\t4 kB\n");
    assert_eq!(syscall(284, [prot_none, 4096, 1, 0, 0, 0]), 0);
    assert_eq!(call(229, prot_none, 4096, 0), 0);
    check_vm_lck(c"/proc/1/status", "\nVmLck:\t0 kB\n");
    assert_eq!(call(215, prot_none, 4096, 0), 0);
    assert_eq!(call(228, prot_none, 4096, 0), -12); // -ENOMEM
    let shmid2 = call(194, 0, 4096, 0o600);
    assert!(shmid2 > 0);
    let shm2 = call(196, shmid2 as usize, 0, 0) as usize;
    assert_eq!(call(196, shmid2 as usize, shm2, 0), -22); // -EINVAL on overlap
    assert_eq!(call(215, shm2, 4096, 0), 0); // munmap 同步清理 SHM 附着
    assert_eq!(call(197, shm2, 0, 0), -22); // shmdt 应返回 -EINVAL
    assert_eq!(call(195, shmid2 as usize, 0, 0), 0); // IPC_RMID
    // 部分 munmap 多页 SHM 应保持 nattach == 1，直到剩余页 shmdt 才归零。
    let shmid3 = call(194, 0, 8192, 0o600);
    assert!(shmid3 > 0);
    let shm3 = call(196, shmid3 as usize, 0, 0) as usize;
    assert_eq!(call(215, shm3 + 4096, 4096, 0), 0);
    let mut ds3 = [0u8; 112];
    assert_eq!(call(195, shmid3 as usize, 2, ds3.as_mut_ptr() as usize), 0);
    assert_eq!(u64::from_le_bytes(ds3[88..96].try_into().unwrap()), 1);
    assert_eq!(call(197, shm3, 0, 0), 0);
    assert_eq!(call(195, shmid3 as usize, 0, 0), 0);
    // pread/pwrite 错误码顺序：无效 fd -> -EBADF、只读管道 pwrite -> -EBADF、目录 pread -> -EISDIR。
    let mut b1 = [0u8; 4];
    assert_eq!(
        syscall(67, [999, b1.as_mut_ptr() as usize, 4, usize::MAX, 0, 0]),
        -9
    );
    let mut pfds = [0i32; 2];
    assert_eq!(call(59, pfds.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(
        syscall(68, [pfds[0] as usize, b1.as_ptr() as usize, 4, 0, 0, 0]),
        -9
    );
    assert_eq!(call(57, pfds[0] as usize, 0, 0), 0);
    assert_eq!(call(57, pfds[1] as usize, 0, 0), 0);
    let dfd = call(56, CWD, c"/tmp".as_ptr() as usize, 0x10000);
    assert!(dfd >= 0);
    assert_eq!(
        syscall(67, [dfd as usize, b1.as_mut_ptr() as usize, 4, 0, 0, 0]),
        -21
    );
    assert_eq!(call(57, dfd as usize, 0, 0), 0);
    assert_eq!(call(23, 999, 0, 0), -9); // dup(invalid) -> -EBADF
    assert_eq!(call(34, CWD, c"/tmp/rn-parent".as_ptr() as usize, 0o755), 0);
    assert_eq!(
        call(34, CWD, c"/tmp/rn-parent/a".as_ptr() as usize, 0o755),
        0
    );
    assert_eq!(
        call(34, CWD, c"/tmp/rn-parent/b".as_ptr() as usize, 0o755),
        0
    );
    assert_eq!(
        syscall(
            38,
            [
                CWD,
                c"/tmp/rn-parent/a".as_ptr() as usize,
                CWD,
                c"/tmp/rn-parent/b".as_ptr() as usize,
                0,
                0,
            ],
        ),
        0
    );
    let mut pst = [0u8; 128];
    assert_eq!(
        syscall(
            79,
            [
                CWD,
                c"/tmp/rn-parent".as_ptr() as usize,
                pst.as_mut_ptr() as usize,
                0,
                0,
                0,
            ],
        ),
        0
    );
    assert_eq!(u32::from_le_bytes(pst[20..24].try_into().unwrap()), 3); // ., .., b
    assert_eq!(
        call(35, CWD, c"/tmp/rn-parent/b".as_ptr() as usize, 0x200),
        0
    );
    assert_eq!(call(35, CWD, c"/tmp/rn-parent".as_ptr() as usize, 0x200), 0);

    // 7. LTP 高频基础能力：fchmod/fchmodat、truncate、getsid、madvise、sched_rr_get_interval、
    //    全 rlimit、ITIMER_VIRTUAL、renameat2(RENAME_NOREPLACE)、mount tmpfs 与 /proc 扩展节点。
    let mfd = syscall(
        56,
        [CWD, c"/tmp/m2-mode".as_ptr() as usize, 0x42, 0o644, 0, 0],
    );
    assert!(mfd >= 0);
    assert_eq!(write(mfd as usize, b"abcdef"), 6);
    assert_eq!(call(52, mfd as usize, 0o600, 0), 0); // fchmod
    assert_eq!(call(53, CWD, c"/tmp/m2-mode".as_ptr() as usize, 0o755), 0); // fchmodat (3 args)
    let mut st = [0u8; 128];
    assert_eq!(call(80, mfd as usize, st.as_mut_ptr() as usize, 0), 0);
    assert_eq!(
        u32::from_le_bytes(st[16..20].try_into().unwrap()) & 0o777,
        0o755
    );
    assert_eq!(call(45, c"/tmp/m2-mode".as_ptr() as usize, 3, 0), 0); // truncate
    assert_eq!(call(80, mfd as usize, st.as_mut_ptr() as usize, 0), 0);
    assert_eq!(u64::from_le_bytes(st[48..56].try_into().unwrap()), 3);
    assert_eq!(call(57, mfd as usize, 0, 0), 0);
    let mfd2 = syscall(
        56,
        [CWD, c"/tmp/m2-mode2".as_ptr() as usize, 0x42, 0o644, 0, 0],
    );
    assert!(mfd2 >= 0);
    assert_eq!(call(57, mfd2 as usize, 0, 0), 0);
    assert_eq!(
        syscall(
            276,
            [
                CWD,
                c"/tmp/m2-mode".as_ptr() as usize,
                CWD,
                c"/tmp/m2-mode2".as_ptr() as usize,
                1, // RENAME_NOREPLACE
                0,
            ],
        ),
        -17
    );
    assert_eq!(call(35, CWD, c"/tmp/m2-mode".as_ptr() as usize, 0), 0);
    assert_eq!(call(35, CWD, c"/tmp/m2-mode2".as_ptr() as usize, 0), 0);
    assert!(call(156, 0, 0, 0) > 0); // getsid(0)
    // madvise(MADV_DONTNEED) 清零匿名私有页，未映射地址返回 -ENOMEM。
    let madv = syscall(222, [0, 4096, 3, 0x22, usize::MAX, 0]) as usize;
    unsafe { *(madv as *mut u8) = 0x5a };
    assert_eq!(call(233, madv, 4096, 0), 0); // MADV_NORMAL
    assert_eq!(call(233, madv, 4096, 4), 0); // MADV_DONTNEED
    assert_eq!(unsafe { *(madv as *const u8) }, 0);
    assert_eq!(call(233, madv + 1, 4096, 0), -22); // unaligned
    assert_eq!(call(215, madv, 4096, 0), 0);
    assert_eq!(call(233, madv, 4096, 0), -12); // -ENOMEM on unmapped
    // mremap：扩展并迁移保留原数据，再收缩并释放。
    let mr = syscall(222, [0, 4096, 3, 0x22, usize::MAX, 0]) as usize;
    unsafe { *(mr as *mut u32) = 0x1234_5678 };
    let mr2 = syscall(216, [mr, 4096, 8192, 1, 0, 0]) as usize; // MREMAP_MAYMOVE
    assert_eq!(unsafe { *(mr2 as *const u32) }, 0x1234_5678);
    unsafe { *((mr2 + 4096) as *mut u32) = 0x8765_4321 };
    assert_eq!(syscall(216, [mr2, 8192, 4096, 0, 0, 0]) as usize, mr2);
    assert_eq!(call(215, mr2, 4096, 0), 0);
    // waitid(P_PID, child, &siginfo, WEXITED)
    let wchild = fork();
    if wchild == 0 {
        exit(42);
    }
    let mut winfo = [0i32; 32];
    assert_eq!(
        syscall(
            95,
            [1, wchild as usize, winfo.as_mut_ptr() as usize, 4, 0, 0]
        ),
        0
    );
    assert_eq!(
        (winfo[0], winfo[2], winfo[4], winfo[6]),
        (17, 1, wchild as i32, 42)
    );
    // close_range
    let mut cr_fds = [0i32; 2];
    assert_eq!(call(59, cr_fds.as_mut_ptr() as usize, 0, 0), 0);
    let lo_fd = cr_fds[0].min(cr_fds[1]) as usize;
    let hi_fd = cr_fds[0].max(cr_fds[1]) as usize;
    assert_eq!(call(436, lo_fd, hi_fd, 0), 0);
    assert_eq!(call(57, lo_fd, 0, 0), -9);
    // sched_getattr / sched_setattr + sched_setparam 联动及 size > 48 尾部清零
    let mut sattr = [0xAAu8; 64];
    assert_eq!(
        syscall(275, [0, sattr.as_mut_ptr() as usize, 64, 0, 0, 0]),
        0
    );
    assert_eq!(u32::from_le_bytes(sattr[0..4].try_into().unwrap()), 48);
    assert!(sattr[48..64].iter().all(|&b| b == 0));
    assert_eq!(u64::from_le_bytes(sattr[8..16].try_into().unwrap()), 0);
    sattr[4..8].copy_from_slice(&3u32.to_le_bytes()); // SCHED_BATCH
    assert_eq!(call(274, 0, sattr.as_ptr() as usize, 0), 0);
    let sparam = 0i32;
    assert_eq!(call(118, 0, (&sparam as *const i32) as usize, 0), 0); // sched_setparam
    sattr[4..8].copy_from_slice(&0u32.to_le_bytes()); // 恢复 SCHED_OTHER
    assert_eq!(call(274, 0, sattr.as_ptr() as usize, 0), 0);
    assert_eq!(call(125, 3, 0, 0), 0); // SCHED_BATCH max
    assert_eq!(call(126, 6, 0, 0), 0); // SCHED_DEADLINE min
    let check_deadline_attr = |policy, params: [u64; 3]| {
        let mut attr = [u64::MAX; 6];
        assert_eq!(call(275, 0, attr.as_mut_ptr() as usize, 48), 0);
        assert_eq!(attr[0] >> 32, policy);
        assert_eq!(attr[3..], params);
    };
    let mut deadline_attr = [48 | (6u64 << 32), 0, 0, 10_000_000, 30_000_000, 30_000_000];
    let expected_deadline = [10_000_000, 30_000_000, 30_000_000];
    assert_eq!(call(274, 0, deadline_attr.as_ptr() as usize, 0), 0);
    check_deadline_attr(6, expected_deadline);
    let child = fork();
    if child == 0 {
        check_deadline_attr(6, expected_deadline);
        exit(0);
    }
    assert_eq!(wait(child), 0);
    assert_eq!(call(119, 0, 0, &raw const sparam as usize), 0);
    check_deadline_attr(0, [0; 3]);

    // period=0 回读生效周期，RESET_ON_FORK 清除子进程的策略和参数。
    deadline_attr[1] = 1;
    deadline_attr[5] = 0;
    assert_eq!(call(274, 0, deadline_attr.as_ptr() as usize, 0), 0);
    check_deadline_attr(6, expected_deadline);
    let child = fork();
    if child == 0 {
        check_deadline_attr(0, [0; 3]);
        exit(0);
    }
    assert_eq!(wait(child), 0);
    assert_eq!(call(274, 0, sattr.as_ptr() as usize, 0), 0);
    check_deadline_attr(0, [0; 3]);
    let mut rr = [0u64; 2];
    assert_eq!(call(127, 0, rr.as_mut_ptr() as usize, 0), 0); // sched_rr_get_interval
    assert!(rr[1] > 0);
    let mut rl = [0usize; 2];
    assert_eq!(call(163, 0, rl.as_mut_ptr() as usize, 0), 0); // RLIMIT_CPU
    assert_eq!(rl, [usize::MAX; 2]);
    let mut itv = [1u64; 4];
    assert_eq!(call(102, 1, itv.as_mut_ptr() as usize, 0), 0); // getitimer(ITIMER_VIRTUAL)
    assert_eq!(itv, [0; 4]);
    let pfd = call(56, CWD, c"/proc/sys/kernel/pid_max".as_ptr() as usize, 0);
    assert!(pfd >= 0);
    let mut pbuf = [0u8; 16];
    let pn = read(pfd as usize, &mut pbuf);
    assert!(pn > 0 && &pbuf[..pn as usize] == b"32768\n");
    assert_eq!(call(57, pfd as usize, 0, 0), 0);
    // /proc/<pid> 仅对真实存在进程生效，不存在 PID 返回 ENOENT
    assert_eq!(call(56, CWD, c"/proc/9999/stat".as_ptr() as usize, 0), -2);
    let cfd = call(56, CWD, c"/proc/cpuinfo".as_ptr() as usize, 0);
    assert!(cfd >= 0);
    // fchown 对只读文件系统 fd 返回 EROFS
    assert_eq!(call(55, cfd as usize, 0, 0), -30);
    assert_eq!(call(57, cfd as usize, 0, 0), 0);
    // 悬空符号链接上的 fchownat(AT_SYMLINK_NOFOLLOW) 不应误报 ENOENT
    assert_eq!(
        call(
            36,
            c"/tmp/no-such-target".as_ptr() as usize,
            CWD,
            c"/tmp/dangling-link".as_ptr() as usize
        ),
        0
    );
    assert_eq!(
        syscall(
            54,
            [
                CWD,
                c"/tmp/dangling-link".as_ptr() as usize,
                0,
                0,
                0x100, // AT_SYMLINK_NOFOLLOW
                0,
            ]
        ),
        0
    );
    // RENAME_NOREPLACE 源不存在且目标存在时返回 ENOENT
    assert_eq!(
        syscall(
            276,
            [
                CWD,
                c"/tmp/no-such-src".as_ptr() as usize,
                CWD,
                c"/tmp/dangling-link".as_ptr() as usize,
                1, // RENAME_NOREPLACE
                0,
            ]
        ),
        -2
    );
    assert_eq!(call(35, CWD, c"/tmp/dangling-link".as_ptr() as usize, 0), 0);
    // waitid(P_PGID, 0, ...) 等待自身进程组
    let pg_child = fork();
    if pg_child == 0 {
        exit(7);
    }
    let mut pg_info = [0i32; 32];
    assert_eq!(
        syscall(95, [2, 0, pg_info.as_mut_ptr() as usize, 4, 0, 0]),
        0
    );
    assert_eq!((pg_info[4], pg_info[6]), (pg_child as i32, 7));
    // rt_sigqueueinfo 透传 si_code/si_value
    let mask = 1u64 << (10 - 1); // SIGUSR1
    assert_eq!(
        syscall(135, [0, (&mask as *const u64) as usize, 0, 8, 0, 0]),
        0
    );
    let mut qinfo = [0u8; 128];
    qinfo[8..12].copy_from_slice(&(-1i32).to_le_bytes()); // SI_QUEUE
    qinfo[24..32].copy_from_slice(&0x1234_5678_9abcusize.to_le_bytes());
    let me = call(172, 0, 0, 0) as usize;
    assert_eq!(call(138, me, 10, qinfo.as_ptr() as usize), 0);
    let mut got = [0u8; 128];
    assert_eq!(
        syscall(
            137,
            [
                (&mask as *const u64) as usize,
                got.as_mut_ptr() as usize,
                0,
                8,
                0,
                0
            ]
        ),
        10
    );
    assert_eq!(i32::from_le_bytes(got[8..12].try_into().unwrap()), -1);
    assert_eq!(
        usize::from_le_bytes(got[24..32].try_into().unwrap()),
        0x1234_5678_9abc
    );
    assert_eq!(
        syscall(135, [1, (&mask as *const u64) as usize, 0, 8, 0, 0]),
        0
    );
    // mount tmpfs 支持 MS_RDONLY
    assert_eq!(call(34, CWD, c"/tmp/mnt-tmpfs".as_ptr() as usize, 0o755), 0);
    assert_eq!(
        syscall(
            40,
            [
                c"none".as_ptr() as usize,
                c"/tmp/mnt-tmpfs".as_ptr() as usize,
                c"tmpfs".as_ptr() as usize,
                1, // MS_RDONLY
                0,
                0,
            ],
        ),
        0
    );
    assert_eq!(
        syscall(
            56,
            [
                CWD,
                c"/tmp/mnt-tmpfs/ro-test".as_ptr() as usize,
                0o102,
                0o644,
                0,
                0
            ]
        ),
        -30
    );
    assert_eq!(call(39, c"/tmp/mnt-tmpfs".as_ptr() as usize, 0, 0), 0);
    assert_eq!(call(35, CWD, c"/tmp/mnt-tmpfs".as_ptr() as usize, 0x200), 0);
    let mut long_name = [b'a'; 260];
    long_name[259] = 0;
    assert_eq!(call(49, long_name.as_ptr() as usize, 0, 0), -36); // ENAMETOOLONG

    // 8. 凭据、/etc/passwd、/dev/rtc0、O_PATH + /proc/self/fd、prctl/sysinfo/flock/memfd/sendfile。
    let rtc = call(56, CWD, c"/dev/rtc0".as_ptr() as usize, 0);
    assert!(rtc >= 0);
    let mut rtc_tm = [0i32; 9];
    assert_eq!(
        call(29, rtc as usize, 0x8024_7009, rtc_tm.as_mut_ptr() as usize),
        0
    );
    assert!(rtc_tm[5] >= 70); // tm_year >= 1970
    assert!((0..=365).contains(&rtc_tm[7])); // tm_yday 合法范围
    assert_eq!(call(57, rtc as usize, 0, 0), 0);
    let mrtc = call(56, CWD, c"/dev/misc/rtc".as_ptr() as usize, 0);
    assert!(mrtc >= 0);
    assert_eq!(call(57, mrtc as usize, 0, 0), 0);
    let ur = call(56, CWD, c"/dev/urandom".as_ptr() as usize, 0);
    assert!(ur >= 0);
    let mut ubuf = [0u8; 16];
    assert_eq!(read(ur as usize, &mut ubuf), 16);
    assert_eq!(call(57, ur as usize, 0, 0), 0);
    for (path, prefix) in [
        (c"/etc/passwd", b"root:x:0:0:".as_slice()),
        (c"/etc/group", b"root:x:0:\n".as_slice()),
    ] {
        let fd = call(56, CWD, path.as_ptr() as usize, 0);
        assert!(fd >= 0);
        let mut buf = [0; 64];
        let len = read(fd as usize, &mut buf);
        assert!(len > prefix.len() as isize);
        assert!(buf[..len as usize].starts_with(prefix));
        assert_eq!(call(57, fd as usize, 0, 0), 0);
    }
    for path in [c"/proc/passwd", c"/proc/group"] {
        assert_eq!(call(56, CWD, path.as_ptr() as usize, 0), -2);
    }
    let opath = call(56, CWD, c"/tmp".as_ptr() as usize, 0x200000); // O_PATH
    assert!(opath >= 0);
    assert_eq!(call(32, opath as usize, 2, 0), -9); // flock on O_PATH -> EBADF
    assert_eq!(call(29, opath as usize, 0, 0), -9); // ioctl on O_PATH -> EBADF
    assert_eq!(call(62, opath as usize, 0, 0), -9); // lseek on O_PATH -> EBADF
    assert_eq!(syscall(222, [0, 4096, 1, 2, opath as usize, 0]), -9); // mmap on O_PATH -> EBADF
    let mut rbuf = [0u8; 32];
    assert_eq!(
        syscall(
            78,
            [
                CWD,
                c"/proc/9999/fd/0".as_ptr() as usize,
                rbuf.as_mut_ptr() as usize,
                rbuf.len(),
                0,
                0,
            ],
        ),
        -2
    );
    let fd_link = [
        b'/',
        b'p',
        b'r',
        b'o',
        b'c',
        b'/',
        b's',
        b'e',
        b'l',
        b'f',
        b'/',
        b'f',
        b'd',
        b'/',
        b'0' + opath as u8,
        0,
    ];
    let rn = syscall(
        78,
        [
            CWD,
            fd_link.as_ptr() as usize,
            rbuf.as_mut_ptr() as usize,
            rbuf.len(),
            0,
            0,
        ],
    );
    assert_eq!(rn, 4);
    assert_eq!(&rbuf[..4], b"/tmp");
    let exe_n = syscall(
        78,
        [
            CWD,
            c"/proc/self/exe".as_ptr() as usize,
            rbuf.as_mut_ptr() as usize,
            rbuf.len(),
            0,
            0,
        ],
    );
    assert_eq!(exe_n, 5);
    assert_eq!(&rbuf[..5], b"/init");
    assert_eq!(call(57, opath as usize, 0, 0), 0);
    let mut sinfo = [0u8; 112];
    assert_eq!(call(179, sinfo.as_mut_ptr() as usize, 0, 0), 0);
    let total_ram = u64::from_le_bytes(sinfo[32..40].try_into().unwrap());
    let free_ram = u64::from_le_bytes(sinfo[40..48].try_into().unwrap());
    assert!(total_ram > 0 && total_ram >= free_ram);
    assert_eq!(call(167, 3, 0, 0), 1); // PR_GET_DUMPABLE
    assert_eq!(call(167, 4, 2, 0), -22); // PR_SET_DUMPABLE(2) -> EINVAL
    assert_eq!(call(167, 15, c"focos-test".as_ptr() as usize, 0), 0); // PR_SET_NAME
    let mut comm = [0u8; 16];
    assert_eq!(call(167, 16, comm.as_mut_ptr() as usize, 0), 0); // PR_GET_NAME
    assert_eq!(&comm[..10], b"focos-test");
    assert_eq!(call(167, 15, usize::MAX, 0), -14); // EFAULT
    let mut pd_ready = [0i32; 2];
    assert_eq!(call(59, pd_ready.as_mut_ptr() as usize, 0, 0), 0);
    let mut pd_hold = [0i32; 2];
    assert_eq!(call(59, pd_hold.as_mut_ptr() as usize, 0, 0), 0);
    let pd_parent = fork();
    if pd_parent == 0 {
        assert_eq!(call(57, pd_hold[0] as usize, 0, 0), 0);
        let grand = fork();
        if grand == 0 {
            assert_eq!(call(57, pd_ready[0] as usize, 0, 0), 0);
            assert_eq!(call(167, 1, 9, 0), 0); // PR_SET_PDEATHSIG(SIGKILL)
            assert_eq!(write(pd_ready[1] as usize, b"R"), 1);
            loop {
                call(124, 0, 0, 0); // sched_yield
            }
        }
        assert_eq!(call(57, pd_ready[1] as usize, 0, 0), 0);
        assert_eq!(call(57, pd_hold[1] as usize, 0, 0), 0);
        let mut r = [0u8; 1];
        assert_eq!(read(pd_ready[0] as usize, &mut r), 1);
        exit(0);
    }
    assert_eq!(call(57, pd_ready[0] as usize, 0, 0), 0);
    assert_eq!(call(57, pd_ready[1] as usize, 0, 0), 0);
    assert_eq!(call(57, pd_hold[1] as usize, 0, 0), 0);
    assert_eq!(wait(pd_parent), 0);
    let mut eof = [0u8; 1];
    assert_eq!(read(pd_hold[0] as usize, &mut eof), 0); // 孙进程被 PDEATHSIG 终止
    assert_eq!(call(57, pd_hold[0] as usize, 0, 0), 0);
    let mut grand_status = 0i32;
    assert!(
        syscall(
            260,
            [usize::MAX, (&raw mut grand_status) as usize, 0, 0, 0, 0],
        ) > 0
    );
    assert_eq!(grand_status & 0x7f, 9);
    let cred_child = fork();
    if cred_child == 0 {
        assert_eq!(call(147, 1000, 1001, 1002), 0); // setresuid(r=1000, e=1001, s=1002)
        assert_eq!(call(174, 0, 0, 0), 1000); // getuid
        assert_eq!(call(175, 0, 0, 0), 1001); // geteuid
        assert_eq!(call(146, 0, 0, 0), -1); // non-root setuid(0) -> EPERM
        assert_eq!(call(145, 1002, u32::MAX as usize, 0), -1); // ruid 不能设为 old_suid
        assert_eq!(call(145, u32::MAX as usize, 1002, 0), 0); // euid 允许设为 old_suid
        assert_eq!(call(175, 0, 0, 0), 1002);
        exit(0);
    }
    assert_eq!(wait(cred_child), 0);
    let mfd_a = call(279, c"m2-a".as_ptr() as usize, 1, 0);
    let mfd_b = call(279, c"m2-b".as_ptr() as usize, 1, 0);
    assert!(mfd_a >= 0 && mfd_b >= 0);
    assert_eq!(call(32, mfd_a as usize, 2, 0), 0); // flock LOCK_EX
    assert_eq!(call(223, mfd_a as usize, 0, 0), 0); // fadvise64
    assert_eq!(write(mfd_a as usize, b"copy-ok"), 7);
    let mut off_in = 0i64;
    assert_eq!(
        syscall(
            71,
            [
                mfd_b as usize,
                mfd_a as usize,
                (&raw mut off_in) as usize,
                7,
                0,
                0,
            ],
        ),
        7
    );
    assert_eq!(off_in, 7);
    assert_eq!(call(62, mfd_b as usize, 0, 0), 0);
    let mut cbuf = [0u8; 7];
    assert_eq!(read(mfd_b as usize, &mut cbuf), 7);
    assert_eq!(&cbuf, b"copy-ok");
    // sendfile off_in == NULL 写入失败（EPIPE）时不得推进输入偏移。
    assert_eq!(call(62, mfd_a as usize, 0, 0), 0);
    let mut sp = [0i32; 2];
    assert_eq!(call(59, sp.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(call(57, sp[0] as usize, 0, 0), 0);
    assert_eq!(
        syscall(71, [sp[1] as usize, mfd_a as usize, 0, 4, 0, 0]),
        -32
    );
    assert_eq!(call(62, mfd_a as usize, 0, 1), 0); // SEEK_CUR 仍为 0
    assert_eq!(call(57, sp[1] as usize, 0, 0), 0);
    // copy_file_range 对 O_APPEND 目标（即使 off_out == NULL）应返回 EBADF。
    assert_eq!(call(25, mfd_b as usize, 4, 0x400), 0); // F_SETFL O_APPEND
    assert_eq!(
        syscall(285, [mfd_a as usize, 0, mfd_b as usize, 0, 4, 0]),
        -9
    );
    // sendfile 对 O_APPEND 目标仍按追加写入。
    assert_eq!(call(62, mfd_b as usize, 0, 0), 0);
    assert_eq!(syscall(71, [mfd_b as usize, mfd_a as usize, 0, 4, 0, 0]), 4);
    assert_eq!(call(62, mfd_b as usize, 0, 1), 11);
    assert_eq!(call(57, mfd_a as usize, 0, 0), 0);
    assert_eq!(call(57, mfd_b as usize, 0, 0), 0);

    // 9. TmpFs 内存属主更新与 SUID/SGID 清除边界、非 root 新建保留特权位、fcntl 记录锁与 F_SETLKW 阻塞唤醒。
    let chfd = syscall(
        56,
        [
            CWD,
            c"/tmp/chown-test".as_ptr() as usize,
            0o102,
            0o770,
            0,
            0,
        ],
    );
    assert!(chfd >= 0);
    // 即使保留 UID 和 GID，fchown(-1, -1) 也会清除普通文件的 S_ISUID。
    assert_eq!(call(52, chfd as usize, 0o4644, 0), 0);
    assert_eq!(
        call(55, chfd as usize, u32::MAX as usize, u32::MAX as usize),
        0
    );
    let mut cst = [0u8; 128];
    assert_eq!(call(80, chfd as usize, cst.as_mut_ptr() as usize, 0), 0);
    assert_eq!(
        u32::from_le_bytes(cst[16..20].try_into().unwrap()) & 0o7777,
        0o0644
    );
    assert_eq!(call(55, chfd as usize, 700, 701), 0); // fchown(700, 701)
    assert_eq!(call(80, chfd as usize, cst.as_mut_ptr() as usize, 0), 0);
    let cmode = u32::from_le_bytes(cst[16..20].try_into().unwrap());
    let cuid = u32::from_le_bytes(cst[24..28].try_into().unwrap());
    let cgid = u32::from_le_bytes(cst[28..32].try_into().unwrap());
    assert_eq!((cmode & 0o7777, cuid, cgid), (0o0644, 700, 701));
    // 0o2644 无组执行位保留 S_ISGID；0o6770 含组执行位同时清除 S_ISUID 与 S_ISGID。
    assert_eq!(call(52, chfd as usize, 0o2644, 0), 0);
    assert_eq!(call(55, chfd as usize, 700, 702), 0);
    assert_eq!(call(80, chfd as usize, cst.as_mut_ptr() as usize, 0), 0);
    assert_eq!(
        u32::from_le_bytes(cst[16..20].try_into().unwrap()) & 0o7777,
        0o2644
    );
    assert_eq!(call(52, chfd as usize, 0o6770, 0), 0);
    assert_eq!(call(55, chfd as usize, 700, 701), 0);
    assert_eq!(call(80, chfd as usize, cst.as_mut_ptr() as usize, 0), 0);
    assert_eq!(
        u32::from_le_bytes(cst[16..20].try_into().unwrap()) & 0o7777,
        0o0770
    );
    // fcntl(F_SETLK) 跨进程锁冲突检测与释放
    let mut flk = [0u8; 32];
    flk[0..2].copy_from_slice(&1i16.to_le_bytes()); // F_WRLCK
    flk[16..24].copy_from_slice(&16i64.to_le_bytes()); // l_len = 16
    assert_eq!(call(25, chfd as usize, 6, flk.as_ptr() as usize), 0); // F_SETLK
    let me_pid = call(172, 0, 0, 0) as i32;
    let lk_child = fork();
    if lk_child == 0 {
        let mut q = [0u8; 32];
        q[0..2].copy_from_slice(&1i16.to_le_bytes()); // F_WRLCK
        q[16..24].copy_from_slice(&16i64.to_le_bytes());
        assert_eq!(call(25, chfd as usize, 6, q.as_ptr() as usize), -11); // EAGAIN
        assert_eq!(call(25, chfd as usize, 5, q.as_mut_ptr() as usize), 0); // F_GETLK
        assert_eq!(i16::from_le_bytes(q[0..2].try_into().unwrap()), 1);
        assert_eq!(i32::from_le_bytes(q[24..28].try_into().unwrap()), me_pid);
        // 降权后对 0o444 文件检查 W_OK 应返回 EACCES
        assert_eq!(call(52, chfd as usize, 0o444, 0), 0);
        assert_eq!(call(149, 65534, 65534, 65534), 0);
        assert_eq!(call(147, 65534, 65534, 65534), 0);
        assert_eq!(
            syscall(
                439,
                [CWD, c"/tmp/chown-test".as_ptr() as usize, 2, 0x200, 0, 0]
            ),
            -13
        );
        // 非 root openat(O_CREAT, 0o4755) 应继承 euid/egid 且保留 S_ISUID 位
        let sfd = syscall(
            56,
            [
                CWD,
                c"/tmp/nobody-suid".as_ptr() as usize,
                0o102,
                0o4755,
                0,
                0,
            ],
        );
        assert!(sfd >= 0);
        let mut sst = [0u8; 128];
        assert_eq!(call(80, sfd as usize, sst.as_mut_ptr() as usize, 0), 0);
        assert_eq!(
            (
                u32::from_le_bytes(sst[16..20].try_into().unwrap()) & 0o7777,
                u32::from_le_bytes(sst[24..28].try_into().unwrap()),
                u32::from_le_bytes(sst[28..32].try_into().unwrap()),
            ),
            (0o4755, 65534, 65534)
        );
        assert_eq!(call(57, sfd as usize, 0, 0), 0);
        assert_eq!(call(35, CWD, c"/tmp/nobody-suid".as_ptr() as usize, 0), 0);
        // 非 root mkdir 应继承 euid/egid，本人可 fchmodat
        assert_eq!(
            call(34, CWD, c"/tmp/nobody-dir".as_ptr() as usize, 0o700),
            0
        );
        assert_eq!(
            call(53, CWD, c"/tmp/nobody-dir".as_ptr() as usize, 0o750),
            0
        );
        assert_eq!(
            call(35, CWD, c"/tmp/nobody-dir".as_ptr() as usize, 0x200),
            0
        );
        exit(0);
    }
    assert_eq!(wait(lk_child), 0);
    // F_SETLKW 阻塞等待：先测信号中断返回 EINTR (-4)，再测父进程释放锁后唤醒成功。
    let mut sync_pipe = [0i32; 2];
    assert_eq!(call(59, sync_pipe.as_mut_ptr() as usize, 0, 0), 0);
    let lkw_child = fork();
    if lkw_child == 0 {
        assert_eq!(call(57, sync_pipe[0] as usize, 0, 0), 0);
        // 安装不带 SA_RESTART 的 SIGUSR1 处理函数，验证 F_SETLKW 返回 EINTR。
        let act = [record_signal as *const () as usize, 4, 0];
        assert_eq!(syscall(134, [10, act.as_ptr() as usize, 0, 8, 0, 0]), 0);
        assert_eq!(write(sync_pipe[1] as usize, b"1"), 1);
        let mut q = [0u8; 32];
        q[0..2].copy_from_slice(&1i16.to_le_bytes()); // F_WRLCK
        q[16..24].copy_from_slice(&16i64.to_le_bytes());
        assert_eq!(call(25, chfd as usize, 7, q.as_ptr() as usize), -4); // EINTR
        assert_eq!(write(sync_pipe[1] as usize, b"2"), 1);
        // 再次阻塞等待，父进程释放锁后应成功获取并返回 0。
        assert_eq!(call(25, chfd as usize, 7, q.as_ptr() as usize), 0);
        assert_eq!(call(57, sync_pipe[1] as usize, 0, 0), 0);
        exit(0);
    }
    assert_eq!(call(57, sync_pipe[1] as usize, 0, 0), 0);
    let mut tok = [0u8; 1];
    assert_eq!(read(sync_pipe[0] as usize, &mut tok), 1);
    assert_eq!(tok, [b'1']);
    // 稍作等待确保子进程进入 Wait::FileLock 后发送 SIGUSR1 中断。
    let ts = [0i64, 20_000_000i64];
    assert_eq!(call(101, ts.as_ptr() as usize, 0, 0), 0);
    assert_eq!(call(129, lkw_child as usize, 10, 0), 0);
    assert_eq!(read(sync_pipe[0] as usize, &mut tok), 1);
    assert_eq!(tok, [b'2']);
    assert_eq!(call(101, ts.as_ptr() as usize, 0, 0), 0);
    // 释放父进程持有的锁，唤醒子进程的 F_SETLKW。
    let mut unlk = [0u8; 32];
    unlk[0..2].copy_from_slice(&2i16.to_le_bytes()); // F_UNLCK
    unlk[16..24].copy_from_slice(&16i64.to_le_bytes());
    assert_eq!(call(25, chfd as usize, 6, unlk.as_ptr() as usize), 0);
    assert_eq!(wait(lkw_child), 0);
    assert_eq!(call(57, sync_pipe[0] as usize, 0, 0), 0);
    // 重新加锁以测试后续 EOVERFLOW 与 close_range 释放。
    assert_eq!(call(25, chfd as usize, 6, flk.as_ptr() as usize), 0);
    // fcntl(F_SETLK) 结束偏移溢出 i64::MAX 应返回 EOVERFLOW (-75)
    let mut ovf = [0u8; 32];
    ovf[0..2].copy_from_slice(&1i16.to_le_bytes());
    ovf[8..16].copy_from_slice(&i64::MAX.to_le_bytes());
    ovf[16..24].copy_from_slice(&16i64.to_le_bytes());
    assert_eq!(call(25, chfd as usize, 6, ovf.as_ptr() as usize), -75);
    // close_range 关闭持锁 fd 后应释放跨进程记录锁
    assert_eq!(call(436, chfd as usize, chfd as usize, 0), 0);
    let chfd2 = syscall(56, [CWD, c"/tmp/chown-test".as_ptr() as usize, 2, 0, 0, 0]);
    assert!(chfd2 >= 0);
    // execve 关闭带 FD_CLOEXEC 的持锁 fd 时，子进程尚未退出即应释放记录锁。
    let mut p_up = [0i32; 2];
    let mut p_dn = [0i32; 2];
    assert_eq!(call(59, p_up.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(call(59, p_dn.as_mut_ptr() as usize, 0, 0), 0);
    let exec_lk = fork();
    if exec_lk == 0 {
        assert_eq!(call(57, p_up[0] as usize, 0, 0), 0);
        assert_eq!(call(57, p_dn[1] as usize, 0, 0), 0);
        assert_eq!(call(24, p_dn[0] as usize, 0, 0), 0);
        assert_eq!(call(24, p_up[1] as usize, 1, 0), 1);
        assert_eq!(call(57, p_dn[0] as usize, 0, 0), 0);
        assert_eq!(call(57, p_up[1] as usize, 0, 0), 0);
        let cfd = syscall(
            56,
            [
                CWD,
                c"/tmp/chown-test".as_ptr() as usize,
                2 | 0x80000, // O_RDWR | O_CLOEXEC
                0,
                0,
                0,
            ],
        );
        assert!(cfd >= 0);
        assert_eq!(call(25, cfd as usize, 6, flk.as_ptr() as usize), 0);
        let name = c"/init".as_ptr() as usize;
        let argv = [name, c"exec-lock".as_ptr() as usize, 0];
        call(221, name, argv.as_ptr() as usize, 0);
        exit(115);
    }
    assert_eq!(call(57, p_up[1] as usize, 0, 0), 0);
    assert_eq!(call(57, p_dn[0] as usize, 0, 0), 0);
    let mut ready = [0u8; 1];
    assert_eq!(read(p_up[0] as usize, &mut ready), 1);
    assert_eq!(ready, [b'R']);
    // 此时 exec_lk 仍在运行，但 FD_CLOEXEC 已在 execve 时关闭，父进程应可立即获锁。
    assert_eq!(call(25, chfd2 as usize, 6, flk.as_ptr() as usize), 0);
    assert_eq!(call(25, chfd2 as usize, 6, unlk.as_ptr() as usize), 0);
    assert_eq!(write(p_dn[1] as usize, b"G"), 1);
    assert_eq!(wait(exec_lk), 0);
    assert_eq!(call(57, p_up[0] as usize, 0, 0), 0);
    assert_eq!(call(57, p_dn[1] as usize, 0, 0), 0);
    // F_SETLKW 跨进程死锁环检测应返回 EDEADLK (-35)。
    let chfd3 = syscall(
        56,
        [
            CWD,
            c"/tmp/chown-test-2".as_ptr() as usize,
            0o102,
            0o660,
            0,
            0,
        ],
    );
    assert!(chfd3 >= 0);
    assert_eq!(call(25, chfd2 as usize, 6, flk.as_ptr() as usize), 0);
    let mut dl_p = [0i32; 2];
    assert_eq!(call(59, dl_p.as_mut_ptr() as usize, 0, 0), 0);
    let dl_child = fork();
    if dl_child == 0 {
        assert_eq!(call(57, dl_p[0] as usize, 0, 0), 0);
        assert_eq!(call(25, chfd3 as usize, 6, flk.as_ptr() as usize), 0);
        assert_eq!(write(dl_p[1] as usize, b"L"), 1);
        // 阻塞等待父进程持有的 chfd2 锁。
        assert_eq!(call(25, chfd2 as usize, 7, flk.as_ptr() as usize), 0);
        assert_eq!(call(57, dl_p[1] as usize, 0, 0), 0);
        exit(0);
    }
    assert_eq!(call(57, dl_p[1] as usize, 0, 0), 0);
    let mut dl_tok = [0u8; 1];
    assert_eq!(read(dl_p[0] as usize, &mut dl_tok), 1);
    assert_eq!(dl_tok, [b'L']);
    assert_eq!(call(101, ts.as_ptr() as usize, 0, 0), 0);
    assert_eq!(call(25, chfd3 as usize, 7, flk.as_ptr() as usize), -35); // EDEADLK
    assert_eq!(call(25, chfd2 as usize, 6, unlk.as_ptr() as usize), 0);
    assert_eq!(wait(dl_child), 0);
    assert_eq!(call(57, dl_p[0] as usize, 0, 0), 0);
    assert_eq!(call(57, chfd3 as usize, 0, 0), 0);
    assert_eq!(call(35, CWD, c"/tmp/chown-test-2".as_ptr() as usize, 0), 0);
    assert_eq!(call(57, chfd2 as usize, 0, 0), 0);
    assert_eq!(call(35, CWD, c"/tmp/chown-test".as_ptr() as usize, 0), 0);
}

use core::sync::atomic::{AtomicU32, Ordering};

static CAUGHT: AtomicU32 = AtomicU32::new(0);
static SIGNAL_ADDRESS: AtomicU32 = AtomicU32::new(0);
extern "C" fn record_signal(sig: usize, info: *const i32, context: usize) {
    let local = 0u32;
    if !info.is_null() && unsafe { info.read() } == sig as i32 && context != 0 {
        SIGNAL_ADDRESS.store((&raw const local) as usize as u32, Ordering::SeqCst);
        CAUGHT.fetch_or(1 << sig, Ordering::SeqCst);
    }
}
fn check_runtime_signals() {
    let area = syscall(222, [0, 16384, 3, 0x22, usize::MAX, 0]) as usize;
    let alternate = [area, 0, 16384];
    assert_eq!(call(132, alternate.as_ptr() as usize, 0, 0), 0);
    let act = [record_signal as *const () as usize, 4 | 0x0800_0000, 0];
    for sig in [10, 14] {
        assert_eq!(syscall(134, [sig, act.as_ptr() as usize, 0, 8, 0, 0]), 0);
    }
    let pid = call(172, 0, 0, 0) as usize;
    let mask = 1u64 << 9;
    assert_eq!(syscall(135, [0, (&raw const mask) as usize, 0, 8, 0, 0]), 0);
    assert_eq!(call(129, pid, 10, 0), 0);
    let mut pending = 0u64;
    assert_eq!(call(136, (&raw mut pending) as usize, 8, 0), 0);
    assert_eq!(pending & mask, mask);
    assert_eq!(CAUGHT.load(Ordering::SeqCst), 0);
    assert_eq!(syscall(135, [1, (&raw const mask) as usize, 0, 8, 0, 0]), 0);
    assert_eq!(CAUGHT.load(Ordering::SeqCst), 1 << 10);
    assert!((area..area + 16384).contains(&(SIGNAL_ADDRESS.load(Ordering::SeqCst) as usize)));
    let timer = [0u64, 0, 0, 40_000];
    assert_eq!(call(103, 0, timer.as_ptr() as usize, 0), 0);
    let delay = [1u64, 0];
    let mut left = [0u64; 2];
    assert_eq!(
        call(101, delay.as_ptr() as usize, left.as_mut_ptr() as usize, 0),
        -4
    );
    assert!(left[0] == 0 && left[1] > 0 && left[1] < 1_000_000_000);
    assert_eq!(CAUGHT.load(Ordering::SeqCst), (1 << 10) | (1 << 14));
    let mut current = [1u64; 4];
    assert_eq!(call(102, 0, current.as_mut_ptr() as usize, 0), 0);
    assert_eq!(current, [0; 4]);

    let ignored = [1usize, 0, 0];
    assert_eq!(syscall(134, [10, ignored.as_ptr() as usize, 0, 8, 0, 0]), 0);
    assert_eq!(syscall(135, [0, (&raw const mask) as usize, 0, 8, 0, 0]), 0);
    assert_eq!(call(129, pid, 10, 0), 0);
    assert_eq!(syscall(135, [1, (&raw const mask) as usize, 0, 8, 0, 0]), 0);
    CAUGHT.store(0, Ordering::SeqCst);
    assert_eq!(syscall(134, [10, act.as_ptr() as usize, 0, 8, 0, 0]), 0);
    assert_eq!(CAUGHT.load(Ordering::SeqCst), 0);

    for number in [73, 72] {
        let mut timeout = [1u64, 0];
        let ptr = timeout.as_mut_ptr() as usize;
        let args = if number == 73 {
            [0, 0, ptr, 0, 0, 0]
        } else {
            [0, 0, 0, 0, ptr, 0]
        };
        assert_eq!(call(103, 0, timer.as_ptr() as usize, 0), 0);
        assert_eq!(syscall(number, args), -4);
        assert!(timeout[0] == 0 && timeout[1] > 0 && timeout[1] < 1_000_000_000);
    }

    // 清空消费游标后，验证阻塞读取能被定时信号中断。
    let mut log = [0u8; 256];
    while call(116, 9, 0, 0) > 0 {
        assert!(call(116, 2, log.as_mut_ptr() as usize, log.len()) > 0);
    }
    assert_eq!(call(103, 0, timer.as_ptr() as usize, 0), 0);
    assert_eq!(call(116, 2, log.as_mut_ptr() as usize, log.len()), -4);
}

fn check_job_control() {
    let mask = 1u64 << 16;
    let set = (&raw const mask) as usize;
    assert_eq!(syscall(135, [0, set, 0, 8, 0, 0]), 0);
    let mut pipe = [0i32; 2];
    assert_eq!(call(59, pipe.as_mut_ptr() as usize, 0, 0), 0);
    let child = fork();
    if child == 0 {
        let pid = call(172, 0, 0, 0) as usize;
        assert_eq!(call(129, pid, 19, 0), 0);
        assert_eq!(read(pipe[0] as usize, &mut [0]), 1);
        exit(23);
    }
    let mut status = 0i32;
    let pointer = (&raw mut status) as usize;
    let timeout = [1u64, 0];
    let mut info = [0i32; 32];
    let args = [
        set,
        info.as_mut_ptr() as usize,
        timeout.as_ptr() as usize,
        8,
        0,
        0,
    ];
    assert_eq!(call(260, child as usize, pointer, 2), child);
    assert_eq!(status, 19 << 8 | 0x7f);
    assert_eq!(syscall(137, args), 17);
    assert_eq!((info[2], info[4], info[6]), (5, child as i32, 19));
    assert_eq!(call(260, child as usize, pointer, 3), 0);
    assert_eq!(call(129, child as usize, 18, 0), 0);
    assert_eq!(call(260, child as usize, pointer, 8), child);
    assert_eq!(status, 0xffff);
    assert_eq!(syscall(137, args), 17);
    assert_eq!((info[2], info[4], info[6]), (6, child as i32, 18));
    assert_eq!(call(260, child as usize, pointer, 9), 0);
    assert_eq!(write(pipe[1] as usize, &[1]), 1);
    assert_eq!(wait(child), 23 << 8);
    assert_eq!(syscall(137, args), 17);

    // 阻塞在 rt_sigsuspend 时收到默认 SIGSTOP/SIGCONT 不应提前返回 -EINTR 或丢失原掩码。
    let mut ready_pipe = [0i32; 2];
    assert_eq!(call(59, ready_pipe.as_mut_ptr() as usize, 0, 0), 0);
    let susp = fork();
    if susp == 0 {
        CAUGHT.store(0, Ordering::SeqCst);
        let act = [record_signal as *const () as usize, 4, 0];
        assert_eq!(syscall(134, [10, act.as_ptr() as usize, 0, 8, 0, 0]), 0);
        let orig = 1u64 << 9;
        let temp = 1u64 << 11;
        assert_eq!(syscall(135, [2, (&raw const orig) as usize, 0, 8, 0, 0]), 0);
        assert_eq!(write(ready_pipe[1] as usize, &[1]), 1);
        assert_eq!(call(133, (&raw const temp) as usize, 8, 0), -4);
        assert_eq!(CAUGHT.load(Ordering::SeqCst), 1 << 10);
        let mut after = 0u64;
        assert_eq!(syscall(135, [2, 0, (&raw mut after) as usize, 8, 0, 0]), 0);
        assert_eq!(after, orig);
        exit(29);
    }
    assert_eq!(read(ready_pipe[0] as usize, &mut [0]), 1);
    for _ in 0..4 {
        call(124, 0, 0, 0);
    }
    assert_eq!(call(129, susp as usize, 19, 0), 0);
    assert_eq!(call(260, susp as usize, pointer, 2), susp);
    assert_eq!(status, 19 << 8 | 0x7f);
    assert_eq!(syscall(137, args), 17);
    assert_eq!((info[2], info[4], info[6]), (5, susp as i32, 19));
    assert_eq!(call(129, susp as usize, 18, 0), 0);
    assert_eq!(call(260, susp as usize, pointer, 8), susp);
    assert_eq!(status, 0xffff);
    assert_eq!(syscall(137, args), 17);
    assert_eq!((info[2], info[4], info[6]), (6, susp as i32, 18));
    for _ in 0..4 {
        call(124, 0, 0, 0);
    }
    assert_eq!(call(260, susp as usize, pointer, 1), 0);
    assert_eq!(call(129, susp as usize, 10, 0), 0);
    assert_eq!(wait(susp), 29 << 8);
    assert_eq!(syscall(137, args), 17);

    // tkill(SIGSTOP) 后再 kill(SIGCONT) 应一并清理线程队列中的待决停止信号，不重复停止。
    let mut sync_pipe = [0i32; 2];
    assert_eq!(call(59, sync_pipe.as_mut_ptr() as usize, 0, 0), 0);
    let tk_child = fork();
    if tk_child == 0 {
        assert_eq!(read(sync_pipe[0] as usize, &mut [0]), 1);
        exit(31);
    }
    assert_eq!(call(130, tk_child as usize, 19, 0), 0);
    assert_eq!(call(129, tk_child as usize, 18, 0), 0);
    assert_eq!(write(sync_pipe[1] as usize, &[1]), 1);
    assert_eq!(wait(tk_child), 31 << 8);
    assert_eq!(syscall(137, args), 17);
    for fd in [
        pipe[0],
        pipe[1],
        ready_pipe[0],
        ready_pipe[1],
        sync_pipe[0],
        sync_pipe[1],
    ] {
        assert_eq!(call(57, fd as usize, 0, 0), 0);
    }
}

static THREAD_TID: AtomicU32 = AtomicU32::new(0);
static THREAD_STATE: AtomicU32 = AtomicU32::new(0);
static THREAD_MODE: AtomicU32 = AtomicU32::new(0);
static TIMER_SEEN_OVERRUN: AtomicU32 = AtomicU32::new(0);
static EFD_READ_FD: AtomicU32 = AtomicU32::new(0);
static EFD_READ_VAL: AtomicU32 = AtomicU32::new(0);
static SEM_UNDO_TARGET: AtomicU32 = AtomicU32::new(0);

#[repr(C)]
#[derive(Clone, Copy)]
struct SigInfoTimer {
    si_signo: i32,
    si_errno: i32,
    si_code: i32,
    _pad: i32,
    si_tid: i32,
    si_overrun: i32,
    si_value: u64,
    _tail: [u8; 96],
}
const _: () = assert!(core::mem::size_of::<SigInfoTimer>() == 128);
const _: () = assert!(core::mem::offset_of!(SigInfoTimer, si_code) == 8);
const _: () = assert!(core::mem::offset_of!(SigInfoTimer, si_overrun) == 20);
const _: () = assert!(core::mem::offset_of!(SigInfoTimer, si_value) == 24);

impl SigInfoTimer {
    const fn zeroed() -> Self {
        Self {
            si_signo: 0,
            si_errno: 0,
            si_code: 0,
            _pad: 0,
            si_tid: 0,
            si_overrun: 0,
            si_value: 0,
            _tail: [0; 96],
        }
    }
}

extern "C" fn timer_overrun_handler(_sig: i32, info: *const SigInfoTimer, _uc: *const u8) {
    let ov = unsafe { (*info).si_overrun };
    if ov > 0 {
        TIMER_SEEN_OVERRUN.store(ov as u32, Ordering::SeqCst);
    }
}
static TLS_VALUE: usize = 0x51a7;
#[unsafe(no_mangle)]
extern "C" fn runtime_thread() -> ! {
    match THREAD_MODE.load(Ordering::SeqCst) {
        1 => {
            let tid = call(178, 0, 0, 0);
            assert!(tid > 0);
            assert_eq!(call(155, tid as usize, 0, 0), call(155, 0, 0, 0));
            assert_eq!(call(154, tid as usize, 0, 0), -22);
            assert_eq!(write(97, &(tid as i32).to_le_bytes()), 4);
            assert_eq!(read(98, &mut [0]), 1);
            exit(29);
        }
        2 => {
            let name = c"/init".as_ptr() as usize;
            let argv = [name, c"layout".as_ptr() as usize, 0];
            call(221, name, argv.as_ptr() as usize, 0);
            exit(118);
        }
        3 => {
            let mask_usr2: u64 = 1 << (12 - 1);
            let mut si = SigInfoTimer::zeroed();
            let got = syscall(
                137,
                [
                    (&mask_usr2 as *const u64) as usize,
                    (&mut si as *mut SigInfoTimer) as usize,
                    0,
                    8,
                    0,
                    0,
                ],
            );
            assert_eq!(got, 12);
            assert_eq!(si.si_code, -2);
            assert_eq!(si.si_value, 0x55aa);
            THREAD_STATE.store(1, Ordering::SeqCst);
            call(98, THREAD_STATE.as_ptr() as usize, 129, 1);
            exit(0);
        }
        4 => {
            let fd = EFD_READ_FD.load(Ordering::SeqCst) as usize;
            let mut buf = [0u8; 8];
            assert_eq!(read(fd, &mut buf), 8);
            EFD_READ_VAL.store(u64::from_le_bytes(buf) as u32, Ordering::SeqCst);
            THREAD_STATE.store(1, Ordering::SeqCst);
            call(98, THREAD_STATE.as_ptr() as usize, 129, 1);
            exit(0);
        }
        5 => {
            #[repr(C)]
            struct SemOpBuf {
                sem_num: u16,
                sem_op: i16,
                sem_flg: i16,
            }
            let semid = SEM_UNDO_TARGET.load(Ordering::SeqCst) as usize;
            let dec = [SemOpBuf {
                sem_num: 0,
                sem_op: -1,
                sem_flg: 0x1000, // SEM_UNDO
            }];
            assert_eq!(call(193, semid, dec.as_ptr() as usize, 1), 0);
            exit(0);
        }
        _ => {}
    }
    let tp: usize;
    unsafe {
        asm!("mv {}, tp",out(reg)tp);
    }
    assert_eq!(tp, (&raw const TLS_VALUE) as usize);
    assert_ne!(call(172, 0, 0, 0), call(178, 0, 0, 0));
    assert_eq!(call(57, 99, 0, 0), 0);
    THREAD_STATE.store(1, Ordering::SeqCst);
    call(98, THREAD_STATE.as_ptr() as usize, 129, 1);
    exit(0);
}

fn check_thread_futex() {
    let (mut previous, mut size) = (0usize, 0usize);
    let lenp = (&raw mut size) as usize;
    assert_eq!(call(100, 0, (&raw mut previous) as usize, lenp), 0);
    assert_eq!(size, size_of::<[usize; 3]>());
    let mut list = [0usize; 3];
    let head = list.as_mut_ptr() as usize;
    list[0] = head;
    assert_eq!(call(99, head, size, 0), 0);
    let mut observed = 0usize;
    let headp = (&raw mut observed) as usize;
    let tid = call(178, 0, 0, 0) as usize;
    assert_eq!(call(100, tid, headp, lenp), 0);
    assert_eq!(observed, head);
    assert_eq!(list[0], observed);
    assert_eq!(call(100, i32::MAX as usize, headp, lenp), -3);
    assert_eq!(call(100, (-1isize) as usize, headp, lenp), -22);
    assert_eq!(call(100, 0, headp, usize::MAX), -14);
    assert_eq!(call(99, previous, size, 0), 0);
    THREAD_MODE.store(0, Ordering::SeqCst);
    let stack = syscall(222, [0, 32768, 3, 0x22, usize::MAX, 0]) as usize;
    let addr = THREAD_TID.as_ptr() as usize;
    let state = THREAD_STATE.as_ptr() as usize;
    for _ in 0..16 {
        THREAD_STATE.store(0, Ordering::SeqCst);
        assert_eq!(call(24, 1, 99, 0), 99);
        let tid = unsafe {
            clone_worker(
                0x3d0f00,
                stack + 32768,
                addr,
                (&raw const TLS_VALUE) as usize,
                addr,
            )
        };
        assert!(tid > 0);
        while THREAD_STATE.load(Ordering::SeqCst) == 0 {
            assert!(matches!(call(98, state, 128, 0), 0 | -11));
        }
        while THREAD_TID.load(Ordering::SeqCst) != 0 {
            assert!(matches!(call(98, addr, 0, tid as usize), 0 | -11));
        }
        assert_eq!(call(25, 99, 1, 0), -9);
        assert_eq!(call(260, tid as usize, 0, 1), -10);
    }
    assert_eq!(call(98, state, 128, 2), -11);
    let timeout = [0u64, 10_000_000];
    assert_eq!(
        syscall(98, [state, 128, 1, timeout.as_ptr() as usize, 0, 0]),
        -110
    );
    assert_eq!(call(215, stack, 32768, 0), 0);
}

fn check_review_abi() {
    for fd in [0, u32::MAX as usize, usize::MAX] {
        let page = syscall(222, [0, 4096, 3, 0x22, fd, 0]);
        assert!(page > 0);
        assert_eq!(call(215, page as usize, 4096, 0), 0);
    }
    let high = 1usize << 40;
    let pid = call(172, 0, 0, 0) as usize;
    assert_eq!(call(154, high | pid, high | pid, 0), 0);
    assert_eq!(call(155, high | pid, 0, 0), pid as isize);
    assert_eq!(call(154, pid, u32::MAX as usize, 0), -22);
    let dirfd = (-100isize) as usize;
    assert_eq!(call(88, dirfd, c"/letters".as_ptr() as usize, 0), -30);
    assert_eq!(call(34, dirfd, c"/new".as_ptr() as usize, 0o755), -30);
    assert_eq!(call(34, dirfd, c"/letters".as_ptr() as usize, 0o755), -17);
    assert_eq!(
        call(34, dirfd, c"/missing/new".as_ptr() as usize, 0o755),
        -2
    );
}

fn check_clone_wait() {
    for options in [0x8000_0000, 0x4000_0000] {
        if options == 0x4000_0000 {
            // 无退出信号的子进程不受父进程忽略 SIGCHLD 的自动回收规则影响。
            let ignore = [1usize, 0, 0];
            assert_eq!(syscall(134, [17, ignore.as_ptr() as usize, 0, 8, 0, 0]), 0);
        }
        let child = call(220, 0, 0, 0);
        if child == 0 {
            exit(42);
        }
        assert!(child > 0);
        assert_eq!(call(260, child as usize, 0, 0), -10);
        let mut status = 0i32;
        assert_eq!(
            call(260, child as usize, (&raw mut status) as usize, options),
            child
        );
        assert_eq!(status, 42 << 8);
    }
    let default = [0usize; 3];
    assert_eq!(syscall(134, [17, default.as_ptr() as usize, 0, 8, 0, 0]), 0);
    let mut sync = [0i32; 2];
    assert_eq!(call(59, sync.as_mut_ptr() as usize, 0x80000, 0), 0);
    let child = call(220, 0, 0, 0);
    if child == 0 {
        call(57, sync[0] as usize, 0, 0);
        let stack = syscall(222, [0, 16384, 3, 0x22, usize::MAX, 0]) as usize;
        THREAD_MODE.store(2, Ordering::SeqCst);
        THREAD_STATE.store(0, Ordering::SeqCst);
        assert!(unsafe { clone_worker(0x10f00, stack + 16384, 0, 0, 0) } > 0);
        loop {
            call(98, THREAD_STATE.as_ptr() as usize, 128, 0);
        }
    }
    assert!(child > 0);
    assert_eq!(call(57, sync[1] as usize, 0, 0), 0);
    assert_eq!(read(sync[0] as usize, &mut [0]), 0);
    assert_eq!(call(57, sync[0] as usize, 0, 0), 0);
    assert_eq!(call(260, child as usize, 0, 0x8000_0000), -10);
    assert_eq!(wait(child), 39 << 8);
}

static mut LAYOUT_DATA: u8 = 1;

fn probe(label: &[u8], test: fn()) -> bool {
    let child = fork();
    if child == 0 {
        test();
        exit(0);
    }
    let ok = wait(child) == 0;
    write(1, label);
    write(1, if ok { b" PASS\n" } else { b" FAIL\n" });
    ok
}

fn check_child_reaping() {
    // 显式忽略 SIGCHLD 或指定 SA_NOCLDWAIT 时，子进程退出应唤醒 wait 并返回 ECHILD。
    let default = [0usize; 3];
    for action in [[1usize, 0, 4], [0, 2, 0]] {
        let mut old = [usize::MAX; 3];
        let act = |new, old| syscall(134, [17, new, old, 8, 0, 0]);
        assert_eq!(act(action.as_ptr() as usize, old.as_mut_ptr() as usize), 0);
        assert_eq!(old, default);
        let child = fork();
        if child == 0 {
            // fork 保留父进程的信号处置。
            assert_eq!(act(0, old.as_mut_ptr() as usize), 0);
            assert_eq!(old, action);
            exit(25);
        }
        assert_eq!(call(260, child as usize, 0, 0), -10);
        assert_eq!(act(default.as_ptr() as usize, old.as_mut_ptr() as usize), 0);
        assert_eq!(old, action);
    }
    let mut gate = [0i32; 2];
    assert_eq!(call(59, gate.as_mut_ptr() as usize, 0, 0), 0);
    let child = fork();
    if child == 0 {
        assert_eq!(read(gate[0] as usize, &mut [0]), 1);
        exit(26);
    }
    assert_eq!(call(154, child as usize, child as usize, 0), 0);
    assert_eq!(call(155, child as usize, 0, 0), child);
    assert_eq!(call(260, 0, 0, 1), -10);
    assert_eq!(write(gate[1] as usize, b"x"), 1);
    assert_eq!(call(260, (-child) as usize, 0, 0), child);
    let (mut info, mut hold) = ([0i32; 2], [0i32; 2]);
    assert_eq!(call(59, info.as_mut_ptr() as usize, 0, 0), 0);
    assert_eq!(call(59, hold.as_mut_ptr() as usize, 0, 0), 0);
    let grouped = fork();
    if grouped == 0 {
        call(57, info[0] as usize, 0, 0);
        call(57, hold[1] as usize, 0, 0);
        assert_eq!(call(24, info[1] as usize, 97, 0), 97);
        assert_eq!(call(24, hold[0] as usize, 98, 0), 98);
        let stack = syscall(222, [0, 16384, 3, 0x22, usize::MAX, 0]) as usize;
        THREAD_MODE.store(1, Ordering::SeqCst);
        assert!(unsafe { clone_worker(0x10f00, stack + 16384, 0, 0, 0) } > 0);
        assert_eq!(read(gate[0] as usize, &mut [0]), 1);
        exit(27);
    }
    assert_eq!(call(57, info[1] as usize, 0, 0), 0);
    assert_eq!(call(57, hold[0] as usize, 0, 0), 0);
    let mut tid_bytes = [0u8; 4];
    assert_eq!(read(info[0] as usize, &mut tid_bytes), 4);
    let worker_tid = i32::from_le_bytes(tid_bytes) as usize;
    let parent_pgid = call(155, 0, 0, 0);
    assert_eq!(call(154, worker_tid, worker_tid, 0), -22);
    assert_eq!(call(154, worker_tid, 0, 0), -22);
    assert_eq!(call(155, grouped as usize, 0, 0), parent_pgid);
    assert_eq!(call(155, worker_tid, 0, 0), parent_pgid);
    assert_eq!(call(154, grouped as usize, grouped as usize, 0), 0);
    assert_eq!(call(155, grouped as usize, 0, 0), grouped);
    assert_eq!(call(155, worker_tid, 0, 0), grouped);
    assert_eq!(write(gate[1] as usize, b"x"), 1);
    let (mut head, mut len) = (0usize, 0usize);
    while call(
        100,
        grouped as usize,
        (&raw mut head) as usize,
        (&raw mut len) as usize,
    ) != -3
    {
        assert_eq!(call(124, 0, 0, 0), 0);
    }
    assert_eq!(call(155, grouped as usize, 0, 0), grouped);
    assert_eq!(call(154, grouped as usize, parent_pgid as usize, 0), 0);
    assert_eq!(call(155, worker_tid, 0, 0), parent_pgid);
    assert_eq!(call(154, grouped as usize, grouped as usize, 0), 0);
    assert_eq!(write(hold[1] as usize, b"x"), 1);
    let mut grouped_status = 0i32;
    assert_eq!(
        call(
            260,
            (-grouped) as usize,
            (&raw mut grouped_status) as usize,
            0
        ),
        grouped
    );
    assert_eq!(grouped_status, 27 << 8);
    assert_eq!(call(57, info[0] as usize, 0, 0), 0);
    assert_eq!(call(57, hold[1] as usize, 0, 0), 0);
    let middle = fork();
    if middle == 0 {
        if fork() == 0 {
            assert_eq!(read(gate[0] as usize, &mut [0]), 1);
            assert_eq!(call(173, 0, 0, 0), 1);
            exit(32);
        }
        exit(31);
    }
    assert_eq!(wait(middle), 31 << 8);
    assert_eq!(write(gate[1] as usize, b"x"), 1);
    let mut adopted_status = 0i32;
    assert!(call(260, usize::MAX, (&raw mut adopted_status) as usize, 0) > 0);
    assert_eq!(adopted_status, 32 << 8);
    assert_eq!(call(260, usize::MAX, 0, 0), -10);
    assert_eq!(call(57, gate[0] as usize, 0, 0), 0);
    assert_eq!(call(57, gate[1] as usize, 0, 0), 0);
    write(1, b"user: child groups and automatic reaping\n");
}

#[unsafe(no_mangle)]
extern "C" fn start(stack: *const usize) -> ! {
    // argc 和 argv 来自内核建立的、16 字节对齐的初始用户栈。
    assert!((stack as usize).is_multiple_of(16));
    let argc = unsafe { *stack };
    let string = |i: usize| unsafe {
        core::ffi::CStr::from_ptr(*stack.add(i) as *const core::ffi::c_char).to_bytes()
    };
    if argc == 2 {
        match string(2) {
            b"console" => {
                check_console();
                exit(0);
            }
            b"vfs" => {
                check_mapped_file();
                exit(0);
            }
            b"layout" => {
                let data = &raw mut LAYOUT_DATA;
                unsafe {
                    data.write_volatile(42);
                    assert_eq!(data.read_volatile(), 42);
                }
                exit(39);
            }
            b"no-alias" => {
                const CWD: usize = (-100isize) as usize;
                for path in [c"/lib/suite-id", c"/proc/passwd"] {
                    assert_eq!(call(56, CWD, path.as_ptr() as usize, 0), -2);
                }
                exit(40);
            }
            b"suite" => {
                let musl = string(1) == b"/musl/app";
                check_suite_id(if musl { b'M' } else { b'G' });
                let target: &[u8] = if musl { b"suite-id" } else { b"./suite-id" };
                let mut buf = [0xa5; 16];
                let readlink = |buf: &mut [u8], size| {
                    syscall(
                        78,
                        [
                            (-100isize) as usize,
                            c"/lib/suite-link".as_ptr() as usize,
                            buf.as_mut_ptr() as usize,
                            size,
                            0,
                            0,
                        ],
                    )
                };
                for size in [0, usize::MAX, 1usize << 31] {
                    assert_eq!(readlink(&mut buf, size), -22);
                }
                assert_eq!(buf, [0xa5; 16]);
                assert_eq!(readlink(&mut buf, (1usize << 32) | 2), 2);
                assert_eq!(&buf[..2], &target[..2]);
                assert_eq!(buf[2], 0xa5);
                assert_eq!(readlink(&mut buf, 16), target.len() as isize);
                assert_eq!(&buf[..target.len()], target);
                assert_eq!(buf[target.len()], 0xa5);
                if musl {
                    bind_suite_and_exec(c"/glibc/lib", c"/glibc/app");
                    check_suite_id(b'M');
                }
                exit(40);
            }
            b"creds-setid" => check_exec_credential_result(true),
            b"creds-plain" => check_exec_credential_result(false),
            b"cleanup" => check_group_cleanup(),
            b"deadlock" => {
                let mut fds = [0i32; 2];
                assert_eq!(call(59, fds.as_mut_ptr() as usize, 0, 0), 0);
                write(1, b"user: waiting on own empty pipe\n");
                read(fds[0] as usize, &mut [0]);
                exit(116);
            }
            b"seedless" => {
                let mut p = unsafe { stack.add(argc + 2) };
                unsafe {
                    while *p != 0 {
                        p = p.add(1);
                    }
                    p = p.add(1);
                    while *p != 0 && *p != 25 {
                        p = p.add(2);
                    }
                    assert_eq!(*p, 25);
                    let bytes = core::slice::from_raw_parts(*p.add(1) as *const u8, 16);
                    assert!(bytes.iter().any(|&b| b != 0));
                }
                let mut bytes = [0xa5; 8];
                assert_eq!(call(278, bytes.as_mut_ptr() as usize, 8, 0), -38);
                assert_eq!(bytes, [0xa5; 8]);
                write(1, b"user: seedless auxv and getrandom PASS\n");
                exit(0);
            }
            b"exec-lock" => {
                assert_eq!(write(1, b"R"), 1);
                let mut ack = [0u8; 1];
                assert_eq!(read(0, &mut ack), 1);
                exit(0);
            }
            b"exec-timer" => {
                let mut pend = 0u64;
                assert_eq!(call(136, (&mut pend as *mut u64) as usize, 8, 0), 0);
                // 旧 SI_TIMER (SIGUSR1 = 10) 必须被 execve 撤回，普通 kill (SIGUSR2 = 12) 应保留。
                assert_eq!(pend & (1 << (10 - 1)), 0);
                assert_ne!(pend & (1 << (12 - 1)), 0);
                exit(0);
            }
            _ => {}
        }
    }
    if argc == 3 || argc == 4 {
        assert_eq!(string(argc - 1), b"arg\xff");
        assert!(string(argc).is_empty());
        assert_eq!(unsafe { *stack.add(argc + 1) }, 0);
        assert_eq!(string(argc + 2), b"X=\x80\xff");
        if argc == 4 {
            assert!(matches!(string(2), b"/byte-script" | b"/no-newline"));
        }
        exit(38);
    }
    if unsafe { *stack } == 2 {
        assert_eq!(unsafe { *(stack.add(2).read() as *const u8) }, b'c');
        assert_eq!(write(1, b"exec"), 4);
        assert_eq!(call(25, 100, 1, 0), -9); // FD_CLOEXEC
        exit(37);
    }
    assert_eq!(call(9999, 0, 0, 0), -38);
    let checks = [
        probe(b"user: signal frame and timer", check_runtime_signals),
        probe(b"user: child stop and continue", check_job_control),
        probe(b"user: clone TLS and futex", check_thread_futex),
        probe(b"user: mmap pid and mkdir ABI", check_review_abi),
        probe(b"user: clone exit signal", check_clone_wait),
        probe(b"user: stripped ELF", || {
            exec_check(c"/stripped", c"layout", 39)
        }),
        probe(b"user: sparse ELF", || {
            exec_check(c"/sparse-app", c"layout", 39)
        }),
        probe(b"user: shared ELF page and loader placement", || {
            exec_check(c"/overlap", c"layout", 39);
            exec_check(c"/high-app", c"layout", 39)
        }),
        probe(b"user: cross-suite exec", || {
            const CWD: usize = (-100isize) as usize;
            exec_check(c"/musl/app", c"no-alias", 40);
            bind_suite_and_exec(c"/musl/lib", c"/musl/app");
            assert_eq!(call(56, CWD, c"/lib/suite-id".as_ptr() as usize, 0), -2);
        }),
        probe(
            b"user: file private fixed and fork COW",
            check_private_mappings,
        ),
        probe(b"user: large write", || large_pipe_write(false)),
        probe(b"user: large writev", || large_pipe_write(true)),
        probe(b"user: pipe edges", check_pipe_edges),
        probe(b"user: poll and select", check_poll),
        probe(b"user: byte argv/envp", check_byte_exec),
        probe(
            b"user: supplementary groups and exec credentials",
            check_exec_credentials,
        ),
        probe(b"user: sysv ipc", check_sysv_ipc),
        probe(b"user: loop block device", check_loop_device),
        probe(b"user: procfs sys maps and fd", check_procfs_unify),
    ];
    assert!(checks.into_iter().all(|ok| ok));
    check_pipe_writev();
    check_child_reaping();
    assert_eq!(call(64, 1, usize::MAX, 4), -14);
    // 同时申请可写和可执行页必须失败，随后保护普通匿名页也遵守同一约定。
    assert_eq!(syscall(222, [0, 4096, 7, 0x22, usize::MAX, 0]), -13);
    let page = syscall(222, [0, 4096, 3, 0x22, usize::MAX, 0]);
    assert!(page > 0);
    assert_eq!(call(226, page as usize, 4096, 7), -13);
    assert_eq!(call(215, page as usize, 4096, 0), 0);
    let mut pipes = [-1i32; 2];
    assert_eq!(call(59, pipes.as_mut_ptr() as usize, 0, 0), 0);
    let (rd, wr) = (pipes[0] as usize, pipes[1] as usize);
    let file = call(56, (-100isize) as usize, c"/letters".as_ptr() as usize, 0);
    assert!(file >= 0);
    assert_eq!(call(24, file as usize, 100, 0x80000), 100);
    let mut stat = [0u8; 256];
    assert_eq!(
        syscall(
            291,
            [
                file as usize,
                c"".as_ptr() as usize,
                0x1000,
                0x7ff,
                stat.as_mut_ptr() as usize,
                0
            ]
        ),
        0
    );
    let mask = u32::from_le_bytes(stat[..4].try_into().unwrap());
    assert_eq!(mask & 0x304, 0x304); // 大小、inode 和硬链接数均由 Ext4 提供。
    let ino = u64::from_le_bytes(stat[32..40].try_into().unwrap());
    assert!(ino > 0);
    assert_eq!(u32::from_le_bytes(stat[16..20].try_into().unwrap()), 1);
    let mut legacy = [0u8; 128];
    assert_eq!(call(80, file as usize, legacy.as_mut_ptr() as usize, 0), 0);
    assert_eq!(u64::from_le_bytes(legacy[8..16].try_into().unwrap()), ino);
    assert_eq!(u64::from_le_bytes(stat[40..48].try_into().unwrap()), 2);
    let mut private = 19u8;
    let child = fork();
    if child == 0 {
        unsafe {
            (&raw mut private).write_volatile(42);
        }
        let mut first = [0u8];
        assert_eq!(read(file as usize, &mut first), 1);
        assert_eq!(&first, b"A");
        call(57, rd, 0, 0);
        assert_eq!(call(24, wr, 1, 0), 1);
        call(57, wr, 0, 0);
        let name = c"/init".as_ptr() as usize;
        let argv = [name, c"child".as_ptr() as usize, 0];
        assert_eq!(
            call(221, c"/broken".as_ptr() as usize, argv.as_ptr() as usize, 0),
            -8
        );
        assert_eq!(
            call(
                221,
                c"/wrong-machine".as_ptr() as usize,
                argv.as_ptr() as usize,
                0
            ),
            -8
        );
        assert_eq!(call(25, 100, 1, 0), 1);
        call(221, name, argv.as_ptr() as usize, 0);
        exit(112);
    }
    call(57, wr, 0, 0);
    let mut data = [0u8; 4];
    assert_eq!(call(63, rd, usize::MAX, 4), -14);
    assert_eq!(read(rd, &mut data), 4);
    assert_eq!(&data, b"exec");
    assert_eq!(read(rd, &mut data), 0);
    assert_eq!(call(260, child as usize, usize::MAX, 0), -14);
    let mut usage = [0u64; 18];
    assert_eq!(call(165, usize::MAX, usage.as_mut_ptr() as usize, 0), 0);
    let previous_blocks = usage[11];
    let mut exit_status = -1i32;
    assert_eq!(
        syscall(
            260,
            [
                child as usize,
                (&raw mut exit_status) as usize,
                0,
                usage.as_mut_ptr() as usize,
                0,
                0
            ]
        ),
        child
    );
    assert_eq!(exit_status, 37 << 8);
    assert!(usage[4] > 0 && usage[11] > 0); // 实际驻留页及 exec 的块读取
    let child_blocks = usage[11];
    assert_eq!(call(165, usize::MAX, usage.as_mut_ptr() as usize, 0), 0);
    assert_eq!(usage[11] - previous_blocks, child_blocks);
    assert_eq!(call(25, 100, 1, 0), 1);
    assert_eq!(unsafe { (&raw const private).read_volatile() }, 19);
    assert_eq!(read(file as usize, &mut data[..1]), 1);
    assert_eq!(data[0], b'B');
    assert_eq!(call(260, child as usize, 0, 0), -10);
    let mut shared = 0u8;
    let vchild = unsafe { check_vfork(&mut shared) };
    assert!(vchild > 0);
    assert_eq!(shared, 57);
    assert_eq!(wait(vchild), 24 << 8);
    write(1, b"user: fork/exec/pipe/wait\n");

    let other = fork();
    if other == 0 {
        assert_eq!(unsafe { check_registers(1) }, 1);
        exit(0);
    }
    assert_eq!(unsafe { check_registers(2) }, 1);
    assert_eq!(wait(other), 0);
    write(1, b"user: registers, TLS and FCSR restored\n");

    // 父任务一直占用 CPU，子任务只有在硬件时钟抢占后才能先退出。
    let child = fork();
    if child == 0 {
        exit(23);
    }
    let mut status = 0i32;
    let deadline = ticks() + 100_000_000;
    let mut observed = false;
    while ticks() < deadline {
        // 给父任务一个不经过内核的忙等窗口，再用 WNOHANG 检查子任务。
        let until = ticks() + 1_000_000;
        while ticks() < until {
            core::hint::spin_loop();
        }
        let result = call(260, child as usize, (&mut status as *mut i32) as usize, 1);
        if result == child {
            observed = true;
            break;
        }
        assert_eq!(result, 0);
    }
    assert!(observed && status == 23 << 8);
    write(1, b"user: preempted\n");
    let child = fork();
    if child == 0 {
        unsafe {
            asm!("unimp", options(noreturn));
        }
    }
    assert_eq!(wait(child) & 0x7f, 4);
    let child = fork();
    if child == 0 {
        // 用实际 load 访问 S 模式的内核段。内核应通知父进程 SIGSEGV。
        unsafe {
            asm!("ld zero, 0({})", in(reg) 0x8020_0000usize, options(nostack));
        }
        exit(113);
    }
    assert_eq!(wait(child) & 0x7f, 11);
    let child = fork();
    if child == 0 {
        let mut fds = [0i32; 2];
        assert_eq!(call(59, fds.as_mut_ptr() as usize, 0, 0), 0);
        call(57, fds[0] as usize, 0, 0);
        assert_eq!(write(fds[1] as usize, b""), 0);
        write(fds[1] as usize, b"broken");
        exit(114);
    }
    assert_eq!(wait(child) & 0x7f, 13);
    write(1, b"user: fault isolated\n");
    write(1, b"user: process checks passed\n");
    exit(0);
}

fn ticks() -> usize {
    let value;
    unsafe {
        asm!("rdtime {}", out(reg) value, options(nomem, nostack));
    }
    value
}

fn check_sysv_ipc() {
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Ipc64Perm {
        key: i32,
        uid: u32,
        gid: u32,
        cuid: u32,
        cgid: u32,
        mode: u32,
        seq: u16,
        _pad2: u16,
        _pad3: u32,
        _unused1: u64,
        _unused2: u64,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Msqid64Ds {
        msg_perm: Ipc64Perm,
        msg_stime: i64,
        msg_rtime: i64,
        msg_ctime: i64,
        msg_cbytes: u64,
        msg_qnum: u64,
        msg_qbytes: u64,
        msg_lspid: i32,
        msg_lrpid: i32,
        _unused4: u64,
        _unused5: u64,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Semid64Ds {
        sem_perm: Ipc64Perm,
        sem_otime: i64,
        sem_ctime: i64,
        sem_nsems: u64,
        _unused3: u64,
        _unused4: u64,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Shmid64Ds {
        shm_perm: Ipc64Perm,
        shm_segsz: u64,
        shm_atime: i64,
        shm_dtime: i64,
        shm_ctime: i64,
        shm_cpid: i32,
        shm_lpid: i32,
        shm_nattch: u64,
        _unused4: u64,
        _unused5: u64,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ShmInfo64 {
        shmmax: u64,
        shmmin: u64,
        shmmni: u64,
        shmseg: u64,
        shmall: u64,
        _unused1: u64,
        _unused2: u64,
        _unused3: u64,
        _unused4: u64,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ShmInfo {
        used_ids: i32,
        _pad: u32,
        shm_tot: u64,
        shm_rss: u64,
        shm_swp: u64,
        swap_attempts: u64,
        swap_successes: u64,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct MsgInfo {
        msgpool: i32,
        msgmap: i32,
        msgmax: i32,
        msgmnb: i32,
        msgmni: i32,
        msgssz: i32,
        msgtql: i32,
        msgseg: u16,
        _pad: u16,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct SemInfo {
        semmap: i32,
        semmni: i32,
        semmns: i32,
        semmnu: i32,
        semmsl: i32,
        semopm: i32,
        semume: i32,
        semusz: i32,
        semvmx: i32,
        semaem: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct SemBuf {
        sem_num: u16,
        sem_op: i16,
        sem_flg: i16,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MsgBuf16 {
        mtype: i64,
        mtext: [u8; 16],
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Timespec {
        tv_sec: i64,
        tv_nsec: i64,
    }
    const _: () = assert!(core::mem::size_of::<Ipc64Perm>() == 48);
    const _: () = assert!(core::mem::size_of::<Msqid64Ds>() == 120);
    const _: () = assert!(core::mem::size_of::<Semid64Ds>() == 88);
    const _: () = assert!(core::mem::size_of::<Shmid64Ds>() == 112);
    const _: () = assert!(core::mem::size_of::<ShmInfo64>() == 72);
    const _: () = assert!(core::mem::size_of::<ShmInfo>() == 48);
    const _: () = assert!(core::mem::size_of::<MsgInfo>() == 32);
    const _: () = assert!(core::mem::size_of::<SemInfo>() == 40);
    const _: () = assert!(core::mem::size_of::<SemBuf>() == 6);

    const NR_MSGGET: usize = 186;
    const NR_MSGCTL: usize = 187;
    const NR_MSGRCV: usize = 188;
    const NR_MSGSND: usize = 189;
    const NR_SEMGET: usize = 190;
    const NR_SEMCTL: usize = 191;
    const NR_SEMTIMEDOP: usize = 192;
    const NR_SEMOP: usize = 193;
    const NR_SHMGET: usize = 194;
    const NR_SHMCTL: usize = 195;
    const NR_SHMAT: usize = 196;
    const NR_SHMDT: usize = 197;

    const IPC_CREAT: usize = 0o1000;
    const IPC_EXCL: usize = 0o2000;
    const IPC_NOWAIT: usize = 0o4000;
    const IPC_RMID: usize = 0;
    const IPC_SET: usize = 1;
    const IPC_STAT: usize = 2;
    const IPC_INFO: usize = 3;
    const MSG_NOERROR: usize = 0o10000;
    const MSG_EXCEPT: usize = 0o20000;
    const MSG_STAT: usize = 11;
    const MSG_INFO: usize = 12;
    const MSG_STAT_ANY: usize = 13;
    const SEM_UNDO: i16 = 0x1000;
    const SEM_GETPID: usize = 11;
    const SEM_GETVAL: usize = 12;
    const SEM_GETALL: usize = 13;
    const SEM_GETNCNT: usize = 14;
    const SEM_GETZCNT: usize = 15;
    const SEM_SETVAL: usize = 16;
    const SEM_SETALL: usize = 17;
    const SEM_STAT: usize = 18;
    const SEM_INFO: usize = 19;
    const SEM_STAT_ANY: usize = 20;
    const SHM_LOCK: usize = 11;
    const SHM_UNLOCK: usize = 12;
    const SHM_STAT: usize = 13;
    const SHM_INFO: usize = 14;
    const SHM_STAT_ANY: usize = 15;

    // 1. 消息队列：创建、跨进程阻塞收发、msgtyp 选择、qbytes==0 0B 拒绝、EFAULT 不消费、EIDRM、权限与统计。
    let mkey = 0x51a0_0001usize;
    assert_eq!(call(NR_MSGGET, mkey, 0o600, 0), -2); // ENOENT
    let msqid = call(NR_MSGGET, mkey, IPC_CREAT | IPC_EXCL | 0o600, 0);
    assert!(msqid > 0);
    assert_eq!(call(NR_MSGGET, mkey, IPC_CREAT | IPC_EXCL | 0o600, 0), -17); // EEXIST
    assert_eq!(call(NR_MSGGET, mkey, 0o600, 0), msqid);

    // 跨进程阻塞 msgrcv + msgsnd 唤醒
    let child = fork();
    if child == 0 {
        let mut rbuf = MsgBuf16 {
            mtype: 0,
            mtext: [0; 16],
        };
        let n = syscall(
            NR_MSGRCV,
            [
                msqid as usize,
                (&mut rbuf as *mut MsgBuf16) as usize,
                16,
                7,
                0,
                0,
            ],
        );
        assert_eq!(n, 5);
        assert_eq!(rbuf.mtype, 7);
        assert_eq!(&rbuf.mtext[..5], b"hello");
        exit(0);
    }
    let sbuf = MsgBuf16 {
        mtype: 7,
        mtext: *b"hello\0\0\0\0\0\0\0\0\0\0\0",
    };
    assert_eq!(
        syscall(
            NR_MSGSND,
            [
                msqid as usize,
                (&sbuf as *const MsgBuf16) as usize,
                5,
                0,
                0,
                0
            ]
        ),
        0
    );
    assert_eq!(wait(child), 0);

    // msgtyp < 0 / MSG_EXCEPT / E2BIG / MSG_NOERROR / EFAULT 不消费消息
    let m10 = MsgBuf16 {
        mtype: 10,
        mtext: *b"ten-payload\0\0\0\0\0",
    };
    let m3 = MsgBuf16 {
        mtype: 3,
        mtext: *b"three\0\0\0\0\0\0\0\0\0\0\0",
    };
    assert_eq!(
        syscall(
            NR_MSGSND,
            [
                msqid as usize,
                (&m10 as *const MsgBuf16) as usize,
                11,
                0,
                0,
                0
            ]
        ),
        0
    );
    assert_eq!(
        syscall(
            NR_MSGSND,
            [
                msqid as usize,
                (&m3 as *const MsgBuf16) as usize,
                5,
                0,
                0,
                0
            ]
        ),
        0
    );
    // 坏指针 msgrcv 返 EFAULT 且不消耗消息
    assert_eq!(
        syscall(NR_MSGRCV, [msqid as usize, 0, 16, 3, IPC_NOWAIT, 0]),
        -14
    );
    // E2BIG
    let mut small = MsgBuf16 {
        mtype: 0,
        mtext: [0; 16],
    };
    assert_eq!(
        syscall(
            NR_MSGRCV,
            [
                msqid as usize,
                (&mut small as *mut MsgBuf16) as usize,
                2,
                (-5isize) as usize,
                IPC_NOWAIT,
                0,
            ]
        ),
        -7
    );
    // msgtyp = -5 选中 mtype == 3，带 MSG_NOERROR 截断读取 2 字节
    assert_eq!(
        syscall(
            NR_MSGRCV,
            [
                msqid as usize,
                (&mut small as *mut MsgBuf16) as usize,
                2,
                (-5isize) as usize,
                IPC_NOWAIT | MSG_NOERROR,
                0,
            ]
        ),
        2
    );
    assert_eq!(small.mtype, 3);
    assert_eq!(&small.mtext[..2], b"th");
    // MSG_EXCEPT 匹配非 99 的 mtype == 10
    assert_eq!(
        syscall(
            NR_MSGRCV,
            [
                msqid as usize,
                (&mut small as *mut MsgBuf16) as usize,
                16,
                99,
                IPC_NOWAIT | MSG_EXCEPT,
                0,
            ]
        ),
        11
    );
    assert_eq!(small.mtype, 10);
    assert_eq!(&small.mtext[..11], b"ten-payload");

    // IPC_STAT / MSG_STAT / MSG_INFO / IPC_SET (qbytes=0 -> 0B msgsnd 返 EAGAIN)
    let mut mds = Msqid64Ds::default();
    assert_eq!(
        call(
            NR_MSGCTL,
            msqid as usize,
            IPC_STAT,
            (&mut mds as *mut Msqid64Ds) as usize
        ),
        0
    );
    assert_eq!(mds.msg_perm.key, mkey as i32);
    assert_eq!(mds.msg_qnum, 0);
    let mut minfo = MsgInfo::default();
    assert!(
        call(
            NR_MSGCTL,
            0,
            IPC_INFO,
            (&mut minfo as *mut MsgInfo) as usize
        ) >= 0
    );
    assert_eq!(minfo.msgmax, 8192);
    assert!(
        call(
            NR_MSGCTL,
            0,
            MSG_INFO,
            (&mut minfo as *mut MsgInfo) as usize
        ) >= 0
    );
    assert!(minfo.msgpool >= 1);
    let mut stat_ds = Msqid64Ds::default();
    assert_eq!(
        call(
            NR_MSGCTL,
            0,
            MSG_STAT,
            (&mut stat_ds as *mut Msqid64Ds) as usize
        ),
        msqid
    );
    assert_eq!(
        call(
            NR_MSGCTL,
            0,
            MSG_STAT_ANY,
            (&mut stat_ds as *mut Msqid64Ds) as usize
        ),
        msqid
    );
    mds.msg_qbytes = 0;
    assert_eq!(
        call(
            NR_MSGCTL,
            msqid as usize,
            IPC_SET,
            (&mds as *const Msqid64Ds) as usize
        ),
        0
    );
    assert_eq!(
        syscall(
            NR_MSGSND,
            [
                msqid as usize,
                (&sbuf as *const MsgBuf16) as usize,
                0,
                IPC_NOWAIT,
                0,
                0,
            ]
        ),
        -11
    );

    // 阻塞中的 msgrcv 遇到 IPC_RMID 返 EIDRM (-43)
    let mut p_rm = [-1i32; 2];
    assert_eq!(call(59, p_rm.as_mut_ptr() as usize, 0, 0), 0);
    let rm_child = fork();
    if rm_child == 0 {
        call(57, p_rm[0] as usize, 0, 0);
        assert_eq!(write(p_rm[1] as usize, b"R"), 1);
        call(57, p_rm[1] as usize, 0, 0);
        let mut rbuf = MsgBuf16 {
            mtype: 0,
            mtext: [0; 16],
        };
        let r = syscall(
            NR_MSGRCV,
            [
                msqid as usize,
                (&mut rbuf as *mut MsgBuf16) as usize,
                16,
                0,
                0,
                0,
            ],
        );
        assert_eq!(r, -43); // EIDRM
        exit(0);
    }
    call(57, p_rm[1] as usize, 0, 0);
    let mut tok = [0u8; 1];
    assert_eq!(read(p_rm[0] as usize, &mut tok), 1);
    call(57, p_rm[0] as usize, 0, 0);
    // 让子进程进入 msgrcv 阻塞态后再删除队列
    for _ in 0..8 {
        call(124, 0, 0, 0);
    }
    assert_eq!(call(NR_MSGCTL, msqid as usize, IPC_RMID, 0), 0);
    assert_eq!(wait(rm_child), 0);

    // 补充组权限校验（非属主同组可访问，非组员拒 EACCES，非属主 IPC_RMID 拒 EPERM）
    let gkey = 0x51a0_0002usize;
    let gmsq = call(NR_MSGGET, gkey, IPC_CREAT | 0o060, 0);
    assert!(gmsq > 0);
    let mut gds = Msqid64Ds::default();
    assert_eq!(
        call(
            NR_MSGCTL,
            gmsq as usize,
            IPC_STAT,
            (&mut gds as *mut Msqid64Ds) as usize
        ),
        0
    );
    gds.msg_perm.gid = 200;
    assert_eq!(
        call(
            NR_MSGCTL,
            gmsq as usize,
            IPC_SET,
            (&gds as *const Msqid64Ds) as usize
        ),
        0
    );
    let gchild = fork();
    if gchild == 0 {
        let groups = [200u32];
        assert_eq!(call(159, 1, groups.as_ptr() as usize, 0), 0); // setgroups([200])
        assert_eq!(call(144, 1000, 1000, 0), 0); // setgid(1000)
        assert_eq!(call(146, 1000, 1000, 0), 0); // setuid(1000)
        assert_eq!(
            syscall(
                NR_MSGSND,
                [
                    gmsq as usize,
                    (&sbuf as *const MsgBuf16) as usize,
                    4,
                    0,
                    0,
                    0
                ]
            ),
            0
        );
        assert_eq!(call(NR_MSGCTL, gmsq as usize, IPC_RMID, 0), -1); // EPERM
        exit(0);
    }
    assert_eq!(wait(gchild), 0);
    let gdeny = fork();
    if gdeny == 0 {
        assert_eq!(call(159, 0, 0, 0), 0);
        assert_eq!(call(144, 1000, 1000, 0), 0);
        assert_eq!(call(146, 1000, 1000, 0), 0);
        assert_eq!(
            syscall(
                NR_MSGSND,
                [
                    gmsq as usize,
                    (&sbuf as *const MsgBuf16) as usize,
                    4,
                    0,
                    0,
                    0
                ]
            ),
            -13
        ); // EACCES
        exit(0);
    }
    assert_eq!(wait(gdeny), 0);
    assert_eq!(call(NR_MSGCTL, gmsq as usize, IPC_RMID, 0), 0);

    // 2. 信号量：88 字节 Semid64Ds 防踩栈哨兵、SEM_GETNCNT/ZCNT、semtimedop、SEM_UNDO 退出恢复与 EIDRM。
    #[repr(C)]
    struct SemDsGuarded {
        ds: Semid64Ds,
        canary: [u8; 32],
    }
    let semid = call(NR_SEMGET, 0, 2, IPC_CREAT | 0o600);
    assert!(semid > 0);
    let mut guarded = SemDsGuarded {
        ds: Semid64Ds::default(),
        canary: [0x5au8; 32],
    };
    assert_eq!(
        syscall(
            NR_SEMCTL,
            [
                semid as usize,
                0,
                IPC_STAT,
                (&mut guarded.ds as *mut Semid64Ds) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(guarded.ds.sem_nsems, 2);
    assert_eq!(guarded.canary, [0x5au8; 32]); // 严格 88 字节，不越界踩栈

    let mut sinfo = SemInfo::default();
    assert!(
        syscall(
            NR_SEMCTL,
            [0, 0, IPC_INFO, (&mut sinfo as *mut SemInfo) as usize, 0, 0]
        ) >= 0
    );
    assert_eq!(sinfo.semvmx, 32767);
    assert!(
        syscall(
            NR_SEMCTL,
            [0, 0, SEM_INFO, (&mut sinfo as *mut SemInfo) as usize, 0, 0]
        ) >= 0
    );
    assert!(sinfo.semusz >= 1);
    assert_eq!(
        syscall(
            NR_SEMCTL,
            [
                0,
                0,
                SEM_STAT,
                (&mut guarded.ds as *mut Semid64Ds) as usize,
                0,
                0,
            ]
        ),
        semid
    );
    assert_eq!(
        syscall(
            NR_SEMCTL,
            [
                0,
                0,
                SEM_STAT_ANY,
                (&mut guarded.ds as *mut Semid64Ds) as usize,
                0,
                0,
            ]
        ),
        semid
    );

    // SETALL / GETALL
    let init_vals = [1u16, 1u16];
    assert_eq!(
        syscall(
            NR_SEMCTL,
            [
                semid as usize,
                0,
                SEM_SETALL,
                init_vals.as_ptr() as usize,
                0,
                0,
            ]
        ),
        0
    );
    let mut got_vals = [0u16; 2];
    assert_eq!(
        syscall(
            NR_SEMCTL,
            [
                semid as usize,
                0,
                SEM_GETALL,
                got_vals.as_mut_ptr() as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(got_vals, [1, 1]);

    // semtimedop 零超时立即满足 -> 0；不可满足 -> EAGAIN
    let zero_ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let op_dec0 = [SemBuf {
        sem_num: 0,
        sem_op: -1,
        sem_flg: 0,
    }];
    assert_eq!(
        syscall(
            NR_SEMTIMEDOP,
            [
                semid as usize,
                op_dec0.as_ptr() as usize,
                1,
                (&zero_ts as *const Timespec) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        syscall(
            NR_SEMTIMEDOP,
            [
                semid as usize,
                op_dec0.as_ptr() as usize,
                1,
                (&zero_ts as *const Timespec) as usize,
                0,
                0,
            ]
        ),
        -11
    );

    // 多操作阻塞：sem[0]==0, sem[1]==1，操作 [{0, 0}, {1, 0}] 实际阻塞在 sem[1]==0，仅计入 sem[1] 的 zcnt
    let mut p_sem = [-1i32; 2];
    assert_eq!(call(59, p_sem.as_mut_ptr() as usize, 0, 0), 0);
    let sem_waiter = fork();
    if sem_waiter == 0 {
        call(57, p_sem[0] as usize, 0, 0);
        assert_eq!(write(p_sem[1] as usize, b"S"), 1);
        call(57, p_sem[1] as usize, 0, 0);
        let ops = [
            SemBuf {
                sem_num: 0,
                sem_op: 0,
                sem_flg: 0,
            },
            SemBuf {
                sem_num: 1,
                sem_op: 0,
                sem_flg: 0,
            },
        ];
        assert_eq!(call(NR_SEMOP, semid as usize, ops.as_ptr() as usize, 2), 0);
        exit(0);
    }
    call(57, p_sem[1] as usize, 0, 0);
    assert_eq!(read(p_sem[0] as usize, &mut tok), 1);
    call(57, p_sem[0] as usize, 0, 0);
    for _ in 0..8 {
        call(124, 0, 0, 0);
    }
    assert_eq!(
        syscall(NR_SEMCTL, [semid as usize, 0, SEM_GETZCNT, 0, 0, 0]),
        0
    );
    assert_eq!(
        syscall(NR_SEMCTL, [semid as usize, 1, SEM_GETZCNT, 0, 0, 0]),
        1
    );
    assert_eq!(
        syscall(NR_SEMCTL, [semid as usize, 1, SEM_GETNCNT, 0, 0, 0]),
        0
    );
    // 将 sem[1] 归零唤醒子进程
    let op_dec1 = [SemBuf {
        sem_num: 1,
        sem_op: -1,
        sem_flg: 0,
    }];
    assert_eq!(
        call(NR_SEMOP, semid as usize, op_dec1.as_ptr() as usize, 1),
        0
    );
    assert_eq!(wait(sem_waiter), 0);

    // SEM_UNDO 子进程退出恢复信号量并更新 sempid
    assert_eq!(
        syscall(NR_SEMCTL, [semid as usize, 0, SEM_SETVAL, 5, 0, 0]),
        0
    );
    let undo_child = fork();
    if undo_child == 0 {
        let ops = [SemBuf {
            sem_num: 0,
            sem_op: -2,
            sem_flg: SEM_UNDO,
        }];
        assert_eq!(call(NR_SEMOP, semid as usize, ops.as_ptr() as usize, 1), 0);
        exit(0);
    }
    assert_eq!(wait(undo_child), 0);
    assert_eq!(
        syscall(NR_SEMCTL, [semid as usize, 0, SEM_GETVAL, 0, 0, 0]),
        5
    );
    assert_eq!(
        syscall(NR_SEMCTL, [semid as usize, 0, SEM_GETPID, 0, 0, 0]),
        undo_child
    );
    assert_eq!(
        syscall(NR_SEMCTL, [semid as usize, 0, IPC_RMID, 0, 0, 0]),
        0
    );

    // 3. 共享内存：ShmInfo64 (72B)、SHM_INFO (48B)、SHM_DEST、SHM_LOCK/UNLOCK、权限与 STAT_ANY。
    let skey = 0x51a0_0003usize;
    let shmid = call(NR_SHMGET, skey, 4096, IPC_CREAT | IPC_EXCL | 0o600);
    assert!(shmid > 0);
    let addr = call(NR_SHMAT, shmid as usize, 0, 0);
    assert!(addr > 0);
    unsafe { *(addr as *mut u32) = 0x1234_5678 };

    assert_eq!(call(NR_SHMCTL, shmid as usize, SHM_LOCK, 0), 0);
    let mut shds = Shmid64Ds::default();
    assert_eq!(
        call(
            NR_SHMCTL,
            shmid as usize,
            IPC_STAT,
            (&mut shds as *mut Shmid64Ds) as usize
        ),
        0
    );
    assert_eq!(shds.shm_segsz, 4096);
    assert_eq!(shds.shm_nattch, 1);
    assert_ne!(shds.shm_perm.mode & 0o2000, 0); // SHM_LOCKED
    assert_eq!(call(NR_SHMCTL, shmid as usize, SHM_UNLOCK, 0), 0);

    let mut shinfo64 = ShmInfo64::default();
    assert!(
        call(
            NR_SHMCTL,
            0,
            IPC_INFO,
            (&mut shinfo64 as *mut ShmInfo64) as usize
        ) >= 0
    );
    assert_eq!(shinfo64.shmmin, 1);
    assert_eq!(shinfo64.shmmni, 4096);
    let mut shinfo = ShmInfo::default();
    assert!(
        call(
            NR_SHMCTL,
            0,
            SHM_INFO,
            (&mut shinfo as *mut ShmInfo) as usize
        ) >= 0
    );
    assert!(shinfo.used_ids >= 1 && shinfo.shm_tot >= 1);
    assert_eq!(
        call(
            NR_SHMCTL,
            0,
            SHM_STAT,
            (&mut shds as *mut Shmid64Ds) as usize
        ),
        shmid
    );
    assert_eq!(
        call(
            NR_SHMCTL,
            0,
            SHM_STAT_ANY,
            (&mut shds as *mut Shmid64Ds) as usize
        ),
        shmid
    );

    // 非属主拒 SHM_STAT/IPC_RMID，放行 SHM_STAT_ANY
    let shm_other = fork();
    if shm_other == 0 {
        assert_eq!(call(144, 1000, 1000, 0), 0);
        assert_eq!(call(146, 1000, 1000, 0), 0);
        let mut d = Shmid64Ds::default();
        assert_eq!(
            call(NR_SHMCTL, 0, SHM_STAT, (&mut d as *mut Shmid64Ds) as usize),
            -13
        );
        assert_eq!(
            call(
                NR_SHMCTL,
                0,
                SHM_STAT_ANY,
                (&mut d as *mut Shmid64Ds) as usize
            ),
            shmid
        );
        assert_eq!(call(NR_SHMCTL, shmid as usize, IPC_RMID, 0), -1);
        exit(0);
    }
    assert_eq!(wait(shm_other), 0);

    // IPC_RMID 在 nattach > 0 时标记 SHM_DEST 且允许继续 shmat，但按 key shmget 返 ENOENT
    assert_eq!(call(NR_SHMCTL, shmid as usize, IPC_RMID, 0), 0);
    assert_eq!(
        call(
            NR_SHMCTL,
            shmid as usize,
            IPC_STAT,
            (&mut shds as *mut Shmid64Ds) as usize
        ),
        0
    );
    assert_ne!(shds.shm_perm.mode & 0o1000, 0); // SHM_DEST
    assert_eq!(shds.shm_perm.key, 0); // IPC_RMID 清 key 为 IPC_PRIVATE
    assert_eq!(call(NR_SHMGET, skey, 4096, 0o600), -2); // ENOENT
    let addr2 = call(NR_SHMAT, shmid as usize, 0, 0);
    assert!(addr2 > 0);
    assert_eq!(unsafe { *(addr2 as *const u32) }, 0x1234_5678);
    assert_eq!(call(NR_SHMDT, addr2 as usize, 0, 0), 0);
    assert_eq!(call(NR_SHMDT, addr as usize, 0, 0), 0);
    assert_eq!(
        call(
            NR_SHMCTL,
            shmid as usize,
            IPC_STAT,
            (&mut shds as *mut Shmid64Ds) as usize
        ),
        -22
    ); // 已彻底回收

    // 4. 边界回归：cmd=0x100 拒 EINVAL、IPC_SET 拒 u32::MAX、MSG_COPY、阻塞后收紧权限不踢错、
    //    ipcperms 0o100 与 EACCES 优先、semtimedop 校验顺序与大 tv_sec、shm exit dtime 与跨段 SHM_LOCK。
    const MSG_COPY: usize = 0o40000;
    let q_edge = call(NR_MSGGET, 0x51a0_0004usize, IPC_CREAT | 0o600, 0);
    assert!(q_edge > 0);
    // cmd = 0x100 不得剥离为 IPC_RMID
    assert_eq!(call(NR_MSGCTL, q_edge as usize, 0x100, 0), -22);
    let mut bad_mds = Msqid64Ds::default();
    assert_eq!(
        call(
            NR_MSGCTL,
            q_edge as usize,
            IPC_STAT,
            (&mut bad_mds as *mut Msqid64Ds) as usize
        ),
        0
    );
    bad_mds.msg_perm.uid = u32::MAX;
    assert_eq!(
        call(
            NR_MSGCTL,
            q_edge as usize,
            IPC_SET,
            (&bad_mds as *const Msqid64Ds) as usize
        ),
        -22
    );
    // MSG_COPY 校验与非破坏性按索引读取
    let mc1 = MsgBuf16 {
        mtype: 11,
        mtext: *b"copy-first\0\0\0\0\0\0",
    };
    let mc2 = MsgBuf16 {
        mtype: 22,
        mtext: *b"copy-second\0\0\0\0\0",
    };
    assert_eq!(
        syscall(
            NR_MSGSND,
            [
                q_edge as usize,
                (&mc1 as *const MsgBuf16) as usize,
                10,
                0,
                0,
                0
            ]
        ),
        0
    );
    assert_eq!(
        syscall(
            NR_MSGSND,
            [
                q_edge as usize,
                (&mc2 as *const MsgBuf16) as usize,
                11,
                0,
                0,
                0
            ]
        ),
        0
    );
    let mut cbuf = MsgBuf16 {
        mtype: 0,
        mtext: [0; 16],
    };
    assert_eq!(
        syscall(
            NR_MSGRCV,
            [
                q_edge as usize,
                (&mut cbuf as *mut MsgBuf16) as usize,
                16,
                0,
                MSG_COPY,
                0,
            ]
        ),
        -22
    );
    assert_eq!(
        syscall(
            NR_MSGRCV,
            [
                q_edge as usize,
                (&mut cbuf as *mut MsgBuf16) as usize,
                16,
                0,
                MSG_COPY | IPC_NOWAIT | MSG_EXCEPT,
                0,
            ]
        ),
        -22
    );
    assert_eq!(
        syscall(
            NR_MSGRCV,
            [
                q_edge as usize,
                (&mut cbuf as *mut MsgBuf16) as usize,
                16,
                1,
                MSG_COPY | IPC_NOWAIT,
                0,
            ]
        ),
        11
    );
    assert_eq!(cbuf.mtype, 22);
    assert_eq!(&cbuf.mtext[..11], b"copy-second");
    assert_eq!(
        syscall(
            NR_MSGRCV,
            [
                q_edge as usize,
                (&mut cbuf as *mut MsgBuf16) as usize,
                16,
                2,
                MSG_COPY | IPC_NOWAIT,
                0,
            ]
        ),
        -42
    ); // ENOMSG
    assert_eq!(
        call(
            NR_MSGCTL,
            q_edge as usize,
            IPC_STAT,
            (&mut bad_mds as *mut Msqid64Ds) as usize
        ),
        0
    );
    assert_eq!(bad_mds.msg_qnum, 2); // MSG_COPY 未消耗消息
    // 消费两条消息后验证：非 root 阻塞在 msgrcv 期间 root 收紧权限为 0o000，唤醒仍成功
    assert_eq!(
        syscall(
            NR_MSGRCV,
            [
                q_edge as usize,
                (&mut cbuf as *mut MsgBuf16) as usize,
                16,
                0,
                IPC_NOWAIT,
                0,
            ]
        ),
        10
    );
    assert_eq!(
        syscall(
            NR_MSGRCV,
            [
                q_edge as usize,
                (&mut cbuf as *mut MsgBuf16) as usize,
                16,
                0,
                IPC_NOWAIT,
                0,
            ]
        ),
        11
    );
    bad_mds.msg_perm.mode = 0o666;
    assert_eq!(
        call(
            NR_MSGCTL,
            q_edge as usize,
            IPC_SET,
            (&bad_mds as *const Msqid64Ds) as usize
        ),
        0
    );
    let mut p_perm = [-1i32; 2];
    assert_eq!(call(59, p_perm.as_mut_ptr() as usize, 0, 0), 0);
    let perm_waiter = fork();
    if perm_waiter == 0 {
        call(57, p_perm[0] as usize, 0, 0);
        assert_eq!(call(144, 1000, 1000, 0), 0);
        assert_eq!(call(146, 1000, 1000, 0), 0);
        // 既有对象检 0o100 位返 EACCES
        assert_eq!(call(NR_MSGGET, 0x51a0_0004usize, 0o100, 0), -13);
        assert_eq!(write(p_perm[1] as usize, b"P"), 1);
        call(57, p_perm[1] as usize, 0, 0);
        let mut r = MsgBuf16 {
            mtype: 0,
            mtext: [0; 16],
        };
        assert_eq!(
            syscall(
                NR_MSGRCV,
                [
                    q_edge as usize,
                    (&mut r as *mut MsgBuf16) as usize,
                    16,
                    11,
                    0,
                    0
                ]
            ),
            10
        );
        assert_eq!(&r.mtext[..10], b"copy-first");
        exit(0);
    }
    call(57, p_perm[1] as usize, 0, 0);
    assert_eq!(read(p_perm[0] as usize, &mut tok), 1);
    call(57, p_perm[0] as usize, 0, 0);
    for _ in 0..8 {
        call(124, 0, 0, 0);
    }
    bad_mds.msg_perm.mode = 0o000;
    assert_eq!(
        call(
            NR_MSGCTL,
            q_edge as usize,
            IPC_SET,
            (&bad_mds as *const Msqid64Ds) as usize
        ),
        0
    );
    assert_eq!(
        syscall(
            NR_MSGSND,
            [
                q_edge as usize,
                (&mc1 as *const MsgBuf16) as usize,
                10,
                0,
                0,
                0
            ]
        ),
        0
    );
    assert_eq!(wait(perm_waiter), 0);
    assert_eq!(call(NR_MSGCTL, q_edge as usize, IPC_RMID, 0), 0);

    // semop(-1, NULL, 1) -> EINVAL，semtimedop bad_ts 先于 NULL sops -> EINVAL，大 tv_sec 不报 EOVERFLOW，cmd=0x100 -> EINVAL
    let s_edge = call(NR_SEMGET, 0x51a0_0005usize, 1, IPC_CREAT | 0o600);
    assert!(s_edge > 0);
    assert_eq!(call(NR_SEMOP, (-1isize) as usize, 0, 1), -22);
    let bad_ts = Timespec {
        tv_sec: -1,
        tv_nsec: 0,
    };
    assert_eq!(
        syscall(
            NR_SEMTIMEDOP,
            [
                s_edge as usize,
                0,
                1,
                (&bad_ts as *const Timespec) as usize,
                0,
                0,
            ]
        ),
        -22
    );
    let huge_ts = Timespec {
        tv_sec: i64::MAX,
        tv_nsec: 0,
    };
    let op_wait0 = [SemBuf {
        sem_num: 0,
        sem_op: 0,
        sem_flg: 0,
    }];
    assert_eq!(
        syscall(
            NR_SEMTIMEDOP,
            [
                s_edge as usize,
                op_wait0.as_ptr() as usize,
                1,
                (&huge_ts as *const Timespec) as usize,
                0,
                0,
            ]
        ),
        0
    );
    assert_eq!(
        syscall(NR_SEMCTL, [s_edge as usize, 0, 0x100, 0, 0, 0]),
        -22
    );
    // 非 root semget(key, 超大 nsems, 0o400) 优先返 EACCES 而非 EINVAL
    let sem_perm_child = fork();
    if sem_perm_child == 0 {
        assert_eq!(call(144, 1000, 1000, 0), 0);
        assert_eq!(call(146, 1000, 1000, 0), 0);
        assert_eq!(call(NR_SEMGET, 0x51a0_0005usize, 10, 0o400), -13);
        exit(0);
    }
    assert_eq!(wait(sem_perm_child), 0);
    assert_eq!(
        syscall(NR_SEMCTL, [s_edge as usize, 0, IPC_RMID, 0, 0, 0]),
        0
    );

    // shm：exit(0) 更新 dtime/lpid、shmget EACCES 优先于 size>seg.size、cmd=0x100 -> EINVAL、跨段 SHM_LOCK 累计 RLIMIT_MEMLOCK
    let sh_edge = call(NR_SHMGET, 0x51a0_0006usize, 4096, IPC_CREAT | 0o600);
    assert!(sh_edge > 0);
    assert_eq!(call(NR_SHMCTL, sh_edge as usize, 0x100, 0), -22);
    let sh_exit_child = fork();
    if sh_exit_child == 0 {
        let a = call(NR_SHMAT, sh_edge as usize, 0, 0);
        assert!(a > 0);
        exit(0);
    }
    assert_eq!(wait(sh_exit_child), 0);
    let mut sh_after = Shmid64Ds::default();
    assert_eq!(
        call(
            NR_SHMCTL,
            sh_edge as usize,
            IPC_STAT,
            (&mut sh_after as *mut Shmid64Ds) as usize
        ),
        0
    );
    assert_eq!(sh_after.shm_lpid, sh_exit_child as i32);
    assert_eq!(sh_after.shm_nattch, 0);
    let sh_lock_child = fork();
    if sh_lock_child == 0 {
        assert_eq!(call(144, 1000, 1000, 0), 0);
        assert_eq!(call(146, 1000, 1000, 0), 0);
        // 无权限叠加超大 size 优先返 EACCES
        assert_eq!(call(NR_SHMGET, 0x51a0_0006usize, 8192, 0o400), -13);
        // RLIMIT_MEMLOCK = 4096 时，两段 4 KiB shm 仅能锁定一段，重复锁同一段成功，锁第二段返 ENOMEM
        let lim = [4096usize, 4096usize];
        assert_eq!(syscall(261, [0, 8, lim.as_ptr() as usize, 0, 0, 0]), 0);
        let s1 = call(NR_SHMGET, 0, 4096, IPC_CREAT | 0o600);
        let s2 = call(NR_SHMGET, 0, 4096, IPC_CREAT | 0o600);
        assert!(s1 > 0 && s2 > 0);
        assert_eq!(call(NR_SHMCTL, s1 as usize, SHM_LOCK, 0), 0);
        assert_eq!(call(NR_SHMCTL, s1 as usize, SHM_LOCK, 0), 0);
        assert_eq!(call(NR_SHMCTL, s2 as usize, SHM_LOCK, 0), -12); // ENOMEM
        assert_eq!(call(NR_SHMCTL, s1 as usize, SHM_UNLOCK, 0), 0);
        assert_eq!(call(NR_SHMCTL, s2 as usize, SHM_LOCK, 0), 0);
        assert_eq!(call(NR_SHMCTL, s1 as usize, IPC_RMID, 0), 0);
        assert_eq!(call(NR_SHMCTL, s2 as usize, IPC_RMID, 0), 0);
        exit(0);
    }
    assert_eq!(wait(sh_lock_child), 0);
    assert_eq!(call(NR_SHMCTL, sh_edge as usize, IPC_RMID, 0), 0);

    // 5. Codex 评审 3 项回归：CLONE_SYSVSEM 共享 SEM_UNDO、0200 混合 semop 仅检写权限、SHM_LOCK 按 ruid 累计。
    let s_share = call(NR_SEMGET, 0, 1, IPC_CREAT | 0o600);
    assert!(s_share > 0);
    assert_eq!(
        syscall(NR_SEMCTL, [s_share as usize, 0, SEM_SETVAL, 1, 0, 0]),
        0
    );
    let holder = fork();
    if holder == 0 {
        // CLONE_SYSVSEM (0x40000) | SIGCHLD (17)
        let sub = call(220, 0x40000 | 17, 0, 0);
        assert!(sub >= 0);
        if sub == 0 {
            let dec = [SemBuf {
                sem_num: 0,
                sem_op: -1,
                sem_flg: SEM_UNDO,
            }];
            assert_eq!(
                call(NR_SEMOP, s_share as usize, dec.as_ptr() as usize, 1),
                0
            );
            exit(0);
        }
        assert_eq!(wait(sub), 0);
        // 共享撤销表仍有存活持有者，子进程退出后信号量必须保持为 0
        assert_eq!(
            syscall(NR_SEMCTL, [s_share as usize, 0, SEM_GETVAL, 0, 0, 0]),
            0
        );
        exit(0);
    }
    assert_eq!(wait(holder), 0);
    // 最后一个持有者退出后才回滚恢复为 1
    assert_eq!(
        syscall(NR_SEMCTL, [s_share as usize, 0, SEM_GETVAL, 0, 0, 0]),
        1
    );
    assert_eq!(
        syscall(NR_SEMCTL, [s_share as usize, 0, IPC_RMID, 0, 0, 0]),
        0
    );

    // 非 root 仅 0200 写权限：混合 [+1, -1, 0] 成功，纯 [0] 返 EACCES
    let w_child = fork();
    if w_child == 0 {
        assert_eq!(call(144, 1000, 1000, 0), 0);
        assert_eq!(call(146, 1000, 1000, 0), 0);
        let sw = call(NR_SEMGET, 0, 1, IPC_CREAT | 0o200);
        assert!(sw > 0);
        let mix = [
            SemBuf {
                sem_num: 0,
                sem_op: 1,
                sem_flg: 0,
            },
            SemBuf {
                sem_num: 0,
                sem_op: -1,
                sem_flg: 0,
            },
            SemBuf {
                sem_num: 0,
                sem_op: 0,
                sem_flg: 0,
            },
        ];
        assert_eq!(call(NR_SEMOP, sw as usize, mix.as_ptr() as usize, 3), 0);
        let only_zero = [SemBuf {
            sem_num: 0,
            sem_op: 0,
            sem_flg: 0,
        }];
        assert_eq!(
            call(NR_SEMOP, sw as usize, only_zero.as_ptr() as usize, 1),
            -13
        );
        assert_eq!(syscall(NR_SEMCTL, [sw as usize, 0, IPC_RMID, 0, 0, 0]), 0);
        exit(0);
    }
    assert_eq!(wait(w_child), 0);

    // 同真实 UID (1000)、不同有效 UID (1001 vs 1002) 跨段 SHM_LOCK 共享 4096 额度
    let ruid_s1 = call(NR_SHMGET, 0, 4096, IPC_CREAT | 0o600);
    let ruid_s2 = call(NR_SHMGET, 0, 4096, IPC_CREAT | 0o600);
    assert!(ruid_s1 > 0 && ruid_s2 > 0);
    let mut ds1 = Shmid64Ds::default();
    let mut ds2 = Shmid64Ds::default();
    assert_eq!(
        call(
            NR_SHMCTL,
            ruid_s1 as usize,
            IPC_STAT,
            (&mut ds1 as *mut Shmid64Ds) as usize
        ),
        0
    );
    assert_eq!(
        call(
            NR_SHMCTL,
            ruid_s2 as usize,
            IPC_STAT,
            (&mut ds2 as *mut Shmid64Ds) as usize
        ),
        0
    );
    ds1.shm_perm.uid = 1001;
    ds2.shm_perm.uid = 1002;
    assert_eq!(
        call(
            NR_SHMCTL,
            ruid_s1 as usize,
            IPC_SET,
            (&ds1 as *const Shmid64Ds) as usize
        ),
        0
    );
    assert_eq!(
        call(
            NR_SHMCTL,
            ruid_s2 as usize,
            IPC_SET,
            (&ds2 as *const Shmid64Ds) as usize
        ),
        0
    );
    let lock_e1 = fork();
    if lock_e1 == 0 {
        let lim = [4096usize, 4096usize];
        assert_eq!(syscall(261, [0, 8, lim.as_ptr() as usize, 0, 0, 0]), 0);
        assert_eq!(call(147, 1000, 1001, 1000), 0); // setresuid(1000, 1001, 1000)
        assert_eq!(call(NR_SHMCTL, ruid_s1 as usize, SHM_LOCK, 0), 0);
        exit(0);
    }
    assert_eq!(wait(lock_e1), 0);
    let lock_e2 = fork();
    if lock_e2 == 0 {
        let lim = [4096usize, 4096usize];
        assert_eq!(syscall(261, [0, 8, lim.as_ptr() as usize, 0, 0, 0]), 0);
        assert_eq!(call(147, 1000, 1002, 1000), 0); // setresuid(1000, 1002, 1000)
        assert_eq!(call(NR_SHMCTL, ruid_s2 as usize, SHM_LOCK, 0), -12); // 同 ruid 超额 ENOMEM
        exit(0);
    }
    assert_eq!(wait(lock_e2), 0);
    assert_eq!(call(NR_SHMCTL, ruid_s1 as usize, IPC_RMID, 0), 0);
    assert_eq!(call(NR_SHMCTL, ruid_s2 as usize, IPC_RMID, 0), 0);

    // 6. 队长与 Codex 复审回归：负 id 入口返 EINVAL、SEM_UNDO 逐项当场校验 ERANGE、SHMALL 总页数上限 ENOSPC。
    let neg_id = (-1isize) as usize;
    assert_eq!(
        call(
            NR_MSGCTL,
            neg_id,
            IPC_INFO,
            (&mut minfo as *mut MsgInfo) as usize
        ),
        -22
    );
    assert_eq!(call(NR_MSGCTL, neg_id, IPC_SET, 0), -22);
    assert_eq!(
        syscall(
            NR_SEMCTL,
            [
                neg_id,
                0,
                IPC_INFO,
                (&mut sinfo as *mut SemInfo) as usize,
                0,
                0
            ]
        ),
        -22
    );
    assert_eq!(
        syscall(NR_SEMCTL, [neg_id, 0, SEM_SETVAL, (-1isize) as usize, 0, 0]),
        -22
    );
    assert_eq!(
        call(
            NR_SHMCTL,
            neg_id,
            IPC_INFO,
            (&mut shinfo64 as *mut ShmInfo64) as usize
        ),
        -22
    );
    assert_eq!(call(NR_SHMCTL, neg_id, IPC_SET, 0), -22);

    // SEM_UNDO 逐项当场校验 ERANGE（净增量为 0 的反向抵消与后续未就绪操作均须立即返 ERANGE）
    let s_undo = call(NR_SEMGET, 0, 2, IPC_CREAT | 0o600);
    assert!(s_undo > 0);
    let uchild = fork();
    if uchild == 0 {
        assert_eq!(
            syscall(NR_SEMCTL, [s_undo as usize, 0, SEM_SETVAL, 32767, 0, 0]),
            0
        );
        let fill = [SemBuf {
            sem_num: 0,
            sem_op: -32767,
            sem_flg: SEM_UNDO,
        }];
        assert_eq!(
            call(NR_SEMOP, s_undo as usize, fill.as_ptr() as usize, 1),
            0
        );
        // 先加 1 使 sem[0]==1（不带 SEM_UNDO，undo 仍为 +32767）
        let bump = [SemBuf {
            sem_num: 0,
            sem_op: 1,
            sem_flg: 0,
        }];
        assert_eq!(
            call(NR_SEMOP, s_undo as usize, bump.as_ptr() as usize, 1),
            0
        );
        // 同批反向抵消：第一步 undo=+32768 已越界，须立即返 ERANGE (-34)
        let cancel_ops = [
            SemBuf {
                sem_num: 0,
                sem_op: -1,
                sem_flg: SEM_UNDO,
            },
            SemBuf {
                sem_num: 0,
                sem_op: 1,
                sem_flg: SEM_UNDO,
            },
        ];
        assert_eq!(
            call(NR_SEMOP, s_undo as usize, cancel_ops.as_ptr() as usize, 2),
            -34
        );
        // 后续未就绪操作：第一步 undo=+32768 已越界，须返 ERANGE (-34) 而非 EAGAIN (-11)
        let block_ops = [
            SemBuf {
                sem_num: 0,
                sem_op: -1,
                sem_flg: SEM_UNDO,
            },
            SemBuf {
                sem_num: 1,
                sem_op: -1,
                sem_flg: IPC_NOWAIT as i16,
            },
        ];
        assert_eq!(
            call(NR_SEMOP, s_undo as usize, block_ops.as_ptr() as usize, 2),
            -34
        );
        exit(0);
    }
    assert_eq!(wait(uchild), 0);
    assert_eq!(
        syscall(NR_SEMCTL, [s_undo as usize, 0, IPC_RMID, 0, 0, 0]),
        0
    );

    // SHMALL (64 MiB = 16384 页) 总页数上限强制校验：33 MiB + 33 MiB > 64 MiB -> ENOSPC (-28)
    let big_bytes = 33 * 1024 * 1024;
    let big1 = call(NR_SHMGET, 0, big_bytes, IPC_CREAT | 0o600);
    assert!(big1 > 0);
    assert_eq!(call(NR_SHMGET, 0, big_bytes, IPC_CREAT | 0o600), -28);
    assert_eq!(call(NR_SHMCTL, big1 as usize, IPC_RMID, 0), 0);

    // 不带 CLONE_SYSVSEM 的单线程退出须立即回滚其 SEM_UNDO（即使同线程组主线程仍存活）
    let s_thr = call(NR_SEMGET, 0, 1, IPC_CREAT | 0o600);
    assert!(s_thr > 0);
    assert_eq!(
        syscall(NR_SEMCTL, [s_thr as usize, 0, SEM_SETVAL, 1, 0, 0]),
        0
    );
    let t_stack = syscall(222, [0, 32768, 3, 0x22, usize::MAX, 0]) as usize;
    assert!(t_stack > 0);
    SEM_UNDO_TARGET.store(s_thr as u32, Ordering::SeqCst);
    THREAD_MODE.store(5, Ordering::SeqCst);
    THREAD_TID.store(1, Ordering::SeqCst);
    let tid_ptr = THREAD_TID.as_ptr() as usize;
    // CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_CHILD_CLEARTID (不含 CLONE_SYSVSEM 0x40000)
    let ctid = unsafe { clone_worker(0x210f00, t_stack + 32768, 0, 0, tid_ptr) };
    assert!(ctid > 0);
    while THREAD_TID.load(Ordering::SeqCst) != 0 {
        let _ = call(98, tid_ptr, 0, 1);
    }
    THREAD_MODE.store(0, Ordering::SeqCst);
    assert_eq!(call(215, t_stack, 32768, 0), 0);
    assert_eq!(
        syscall(NR_SEMCTL, [s_thr as usize, 0, SEM_GETVAL, 0, 0, 0]),
        1
    );
    assert_eq!(
        syscall(NR_SEMCTL, [s_thr as usize, 0, IPC_RMID, 0, 0, 0]),
        0
    );

    // 特权进程 (ruid=1000, euid=0) 执行 SHM_LOCK 不计入 ruid=1000 的非 root 配额
    let priv_s1 = call(NR_SHMGET, 0, 4096, IPC_CREAT | 0o600);
    let priv_s2 = call(NR_SHMGET, 0, 4096, IPC_CREAT | 0o600);
    assert!(priv_s1 > 0 && priv_s2 > 0);
    let mut pds2 = Shmid64Ds::default();
    assert_eq!(
        call(
            NR_SHMCTL,
            priv_s2 as usize,
            IPC_STAT,
            (&mut pds2 as *mut Shmid64Ds) as usize
        ),
        0
    );
    pds2.shm_perm.uid = 1000;
    assert_eq!(
        call(
            NR_SHMCTL,
            priv_s2 as usize,
            IPC_SET,
            (&pds2 as *const Shmid64Ds) as usize
        ),
        0
    );
    let priv_locker = fork();
    if priv_locker == 0 {
        assert_eq!(call(147, 1000, 0, 0), 0); // setresuid(1000, 0, 0)
        assert_eq!(call(NR_SHMCTL, priv_s1 as usize, SHM_LOCK, 0), 0);
        exit(0);
    }
    assert_eq!(wait(priv_locker), 0);
    let unpriv_locker = fork();
    if unpriv_locker == 0 {
        let lim = [4096usize, 4096usize];
        assert_eq!(syscall(261, [0, 8, lim.as_ptr() as usize, 0, 0, 0]), 0);
        assert_eq!(call(147, 1000, 1000, 1000), 0);
        assert_eq!(call(NR_SHMCTL, priv_s2 as usize, SHM_LOCK, 0), 0);
        exit(0);
    }
    assert_eq!(wait(unpriv_locker), 0);
    assert_eq!(call(NR_SHMCTL, priv_s1 as usize, IPC_RMID, 0), 0);
    assert_eq!(call(NR_SHMCTL, priv_s2 as usize, IPC_RMID, 0), 0);
}

fn check_loop_device() {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct LoopInfo64 {
        lo_device: u64,
        lo_inode: u64,
        lo_rdevice: u64,
        lo_offset: u64,
        lo_sizelimit: u64,
        lo_number: u32,
        lo_encrypt_type: u32,
        lo_encrypt_key_size: u32,
        lo_flags: u32,
        lo_file_name: [u8; 64],
        lo_crypt_name: [u8; 64],
        lo_encrypt_key: [u8; 32],
        lo_init: [u64; 2],
    }
    impl Default for LoopInfo64 {
        fn default() -> Self {
            Self {
                lo_device: 0,
                lo_inode: 0,
                lo_rdevice: 0,
                lo_offset: 0,
                lo_sizelimit: 0,
                lo_number: 0,
                lo_encrypt_type: 0,
                lo_encrypt_key_size: 0,
                lo_flags: 0,
                lo_file_name: [0; 64],
                lo_crypt_name: [0; 64],
                lo_encrypt_key: [0; 32],
                lo_init: [0; 2],
            }
        }
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct LoopConfig {
        fd: u32,
        block_size: u32,
        info: LoopInfo64,
        reserved: [u64; 8],
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct LoopInfo {
        lo_number: i32,
        lo_device: u32,
        lo_inode: u64,
        lo_rdevice: u32,
        lo_offset: i32,
        lo_encrypt_type: i32,
        lo_encrypt_key_size: i32,
        lo_flags: i32,
        lo_name: [u8; 64],
        lo_encrypt_key: [u8; 32],
        _pad: u32,
        lo_init: [u64; 2],
        reserved: [u8; 4],
        _tail_pad: [u8; 4],
    }
    impl Default for LoopInfo {
        fn default() -> Self {
            Self {
                lo_number: 0,
                lo_device: 0,
                lo_inode: 0,
                lo_rdevice: 0,
                lo_offset: 0,
                lo_encrypt_type: 0,
                lo_encrypt_key_size: 0,
                lo_flags: 0,
                lo_name: [0; 64],
                lo_encrypt_key: [0; 32],
                _pad: 0,
                lo_init: [0; 2],
                reserved: [0; 4],
                _tail_pad: [0; 4],
            }
        }
    }
    const _: () = assert!(core::mem::size_of::<LoopInfo64>() == 232);
    const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_rdevice) == 16);
    const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_offset) == 24);
    const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_flags) == 52);
    const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_file_name) == 56);
    const _: () = assert!(core::mem::size_of::<LoopConfig>() == 304);
    const _: () = assert!(core::mem::offset_of!(LoopConfig, info) == 8);
    const _: () = assert!(core::mem::offset_of!(LoopConfig, reserved) == 240);
    const _: () = assert!(core::mem::size_of::<LoopInfo>() == 160);
    const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_rdevice) == 16);
    const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_offset) == 20);
    const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_flags) == 32);

    const NR_OPENAT: usize = 56;
    const NR_CLOSE: usize = 57;
    const NR_IOCTL: usize = 29;
    const NR_MKDIRAT: usize = 34;
    const NR_UNLINKAT: usize = 35;
    const NR_UMOUNT2: usize = 39;
    const NR_MOUNT: usize = 40;
    const NR_FTRUNCATE: usize = 46;
    const NR_PREAD64: usize = 67;
    const NR_PWRITE64: usize = 68;
    const NR_SETRESUID: usize = 147;
    const AT_FDCWD: usize = (-100isize) as usize;
    const AT_REMOVEDIR: usize = 0x200;
    const O_RDONLY: usize = 0;
    const O_RDWR: usize = 2;
    const O_CREAT: usize = 0x40;
    const O_TRUNC: usize = 0x200;

    const LOOP_CTL_ADD: usize = 0x4C80;
    const LOOP_CTL_REMOVE: usize = 0x4C81;
    const LOOP_CTL_GET_FREE: usize = 0x4C82;
    const LOOP_SET_FD: usize = 0x4C00;
    const LOOP_CLR_FD: usize = 0x4C01;
    const LOOP_SET_STATUS: usize = 0x4C02;
    const LOOP_GET_STATUS: usize = 0x4C03;
    const LOOP_SET_STATUS64: usize = 0x4C04;
    const LOOP_GET_STATUS64: usize = 0x4C05;
    const LOOP_CHANGE_FD: usize = 0x4C06;
    const LOOP_SET_CAPACITY: usize = 0x4C07;
    const LOOP_SET_DIRECT_IO: usize = 0x4C08;
    const LOOP_SET_BLOCK_SIZE: usize = 0x4C09;
    const LOOP_CONFIGURE: usize = 0x4C0A;
    const LO_FLAGS_READ_ONLY: u32 = 1;
    const LO_FLAGS_AUTOCLEAR: u32 = 4;
    const LO_FLAGS_PARTSCAN: u32 = 8;
    const LO_FLAGS_DIRECT_IO: u32 = 16;

    const BLKROSET: usize = 0x125D;
    const BLKROGET: usize = 0x125E;
    const BLKRRPART: usize = 0x125F;
    const BLKGETSIZE: usize = 0x1260;
    const BLKFLSBUF: usize = 0x1261;
    const BLKSSZGET: usize = 0x1268;
    const BLKBSZGET: usize = 0x8008_1270;
    const BLKGETSIZE64: usize = 0x8008_1272;

    // 1. /dev/loop-control：GET_FREE、ADD/REMOVE 及负号/高 32 位截断/重复/非法路径名校验
    let ctl = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/dev/loop-control".as_ptr() as usize,
            O_RDWR,
            0,
            0,
            0,
        ],
    );
    assert!(ctl >= 0);
    let free_nr = call(NR_IOCTL, ctl as usize, LOOP_CTL_GET_FREE, 0);
    assert_eq!(free_nr, 0);
    assert_eq!(call(NR_IOCTL, ctl as usize, LOOP_CTL_ADD, 0), -17); // EEXIST
    assert_eq!(
        call(NR_IOCTL, ctl as usize, LOOP_CTL_ADD, (-1isize) as usize),
        -22
    ); // EINVAL
    assert_eq!(
        call(NR_IOCTL, ctl as usize, LOOP_CTL_ADD, 1usize << 32),
        -22
    ); // 高 32 位非零拒绝
    assert_eq!(
        call(NR_IOCTL, ctl as usize, LOOP_CTL_REMOVE, 1usize << 32),
        -22
    );
    assert_eq!(call(NR_IOCTL, ctl as usize, LOOP_CTL_ADD, 9), 9);
    assert_eq!(call(NR_IOCTL, ctl as usize, LOOP_CTL_REMOVE, 9), 0);
    // 非规范路径名（前导零、+ 号）必须返回 ENOENT (-2)
    assert_eq!(
        syscall(
            NR_OPENAT,
            [
                AT_FDCWD,
                c"/dev/loop00".as_ptr() as usize,
                O_RDONLY,
                0,
                0,
                0
            ],
        ),
        -2
    );
    assert_eq!(
        syscall(
            NR_OPENAT,
            [
                AT_FDCWD,
                c"/dev/loop+0".as_ptr() as usize,
                O_RDONLY,
                0,
                0,
                0
            ],
        ),
        -2
    );

    // 2. 准备 16 KiB 镜像文件
    let img = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/tmp/loop-test.img".as_ptr() as usize,
            O_RDWR | O_CREAT | O_TRUNC,
            0o600,
            0,
            0,
        ],
    );
    assert!(img >= 0);
    assert_eq!(call(NR_FTRUNCATE, img as usize, 16384, 0), 0);

    let lfd = syscall(
        NR_OPENAT,
        [AT_FDCWD, c"/dev/loop0".as_ptr() as usize, O_RDWR, 0, 0, 0],
    );
    assert!(lfd >= 0);
    // 设备正被打开，LOOP_CTL_REMOVE 须返 EBUSY (-16)
    assert_eq!(call(NR_IOCTL, ctl as usize, LOOP_CTL_REMOVE, 0), -16);

    // 未绑定时 LOOP_GET_STATUS64 / LOOP_CLR_FD 返 ENXIO (-6)
    let mut info64 = LoopInfo64::default();
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_GET_STATUS64,
            (&mut info64 as *mut LoopInfo64) as usize
        ),
        -6
    );
    assert_eq!(call(NR_IOCTL, lfd as usize, LOOP_CLR_FD, 0), -6);

    // 3. LOOP_CONFIGURE (304B) 严格校验 reserved[8] 全零与已知 flags
    let mut bad_cfg = LoopConfig::default();
    bad_cfg.fd = u32::MAX;
    bad_cfg.reserved[7] = 1;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_CONFIGURE,
            (&bad_cfg as *const LoopConfig) as usize
        ),
        -22
    );
    let mut bad_flag_cfg = LoopConfig::default();
    bad_flag_cfg.fd = img as u32;
    bad_flag_cfg.info.lo_flags = 0x80;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_CONFIGURE,
            (&bad_flag_cfg as *const LoopConfig) as usize
        ),
        -22
    );
    // 未实现的 LO_FLAGS_PARTSCAN / LO_FLAGS_DIRECT_IO 必须拒绝 EINVAL (-22)
    bad_flag_cfg.info.lo_flags = LO_FLAGS_PARTSCAN;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_CONFIGURE,
            (&bad_flag_cfg as *const LoopConfig) as usize
        ),
        -22
    );
    bad_flag_cfg.info.lo_flags = LO_FLAGS_DIRECT_IO;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_CONFIGURE,
            (&bad_flag_cfg as *const LoopConfig) as usize
        ),
        -22
    );
    // lo_offset / lo_sizelimit 超过 i64::MAX 须返回 EOVERFLOW (-75)
    let mut ovf_cfg = LoopConfig::default();
    ovf_cfg.fd = img as u32;
    ovf_cfg.info.lo_offset = (i64::MAX as u64) + 1;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_CONFIGURE,
            (&ovf_cfg as *const LoopConfig) as usize
        ),
        -75
    );
    // LOOP_SET_FD 高 32 位非零须返回 EBADF (-9)
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_SET_FD,
            (1usize << 32) | (img as usize)
        ),
        -9
    );
    // 未绑定时 LOOP_SET_BLOCK_SIZE / LOOP_SET_STATUS64 须优先返 ENXIO (-6)
    assert_eq!(call(NR_IOCTL, lfd as usize, LOOP_SET_BLOCK_SIZE, 123), -6);
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_SET_STATUS64,
            (&info64 as *const LoopInfo64) as usize
        ),
        -6
    );

    // 合法 LOOP_CONFIGURE：offset=4096, sizelimit=8192, block_size=1024
    let mut cfg = LoopConfig::default();
    cfg.fd = img as u32;
    cfg.block_size = 1024;
    cfg.info.lo_offset = 4096;
    cfg.info.lo_sizelimit = 8192;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_CONFIGURE,
            (&cfg as *const LoopConfig) as usize
        ),
        0
    );

    // 4. BLK* ioctl（含 BLKBSZGET 仅写 4B i32 防踩栈哨兵）
    let mut size64 = 0u64;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            BLKGETSIZE64,
            (&mut size64 as *mut u64) as usize
        ),
        0
    );
    assert_eq!(size64, 8192);
    let mut sectors = 0usize;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            BLKGETSIZE,
            (&mut sectors as *mut usize) as usize
        ),
        0
    );
    assert_eq!(sectors, 16);
    let mut ssz = 0i32;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            BLKSSZGET,
            (&mut ssz as *mut i32) as usize
        ),
        0
    );
    assert_eq!(ssz, 1024);

    #[repr(C)]
    struct BszGuarded {
        bsz: i32,
        canary: [u8; 4],
    }
    let mut bsz_g = BszGuarded {
        bsz: 0,
        canary: [0x5a; 4],
    };
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            BLKBSZGET,
            (&mut bsz_g.bsz as *mut i32) as usize
        ),
        0
    );
    assert_eq!(bsz_g.bsz, 4096);
    assert_eq!(bsz_g.canary, [0x5a; 4]); // 严格 4 字节，不越界踩栈

    let mut ro = -1i32;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            BLKROGET,
            (&mut ro as *mut i32) as usize
        ),
        0
    );
    assert_eq!(ro, 0);
    assert_eq!(call(NR_IOCTL, lfd as usize, BLKFLSBUF, 0), 0);

    // 通过 /dev/loop0 写入并从底层文件 offset=4096 读回核验
    assert_eq!(
        syscall(
            NR_PWRITE64,
            [lfd as usize, b"LOOP-IO!".as_ptr() as usize, 8, 0, 0, 0]
        ),
        8
    );
    let mut back = [0u8; 8];
    assert_eq!(
        syscall(
            NR_PREAD64,
            [img as usize, back.as_mut_ptr() as usize, 8, 4096, 0, 0]
        ),
        8
    );
    assert_eq!(&back, b"LOOP-IO!");

    // LOOP_GET_STATUS64 / LOOP_GET_STATUS (160B) 与 lo_rdevice == 0
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_GET_STATUS64,
            (&mut info64 as *mut LoopInfo64) as usize
        ),
        0
    );
    assert_eq!(info64.lo_rdevice, 0);
    assert_eq!(info64.lo_offset, 4096);
    assert_eq!(info64.lo_sizelimit, 8192);
    assert_eq!(info64.lo_number, 0);
    let mut info32 = LoopInfo::default();
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_GET_STATUS,
            (&mut info32 as *mut LoopInfo) as usize
        ),
        0
    );
    assert_eq!(info32.lo_rdevice, 0);
    assert_eq!(info32.lo_offset, 4096);
    assert_eq!(info32.lo_number, 0);
    // LOOP_SET_DIRECT_IO(1) 拒绝 EINVAL，(0) 成功；BLKRRPART 未实现拒绝 EINVAL
    assert_eq!(call(NR_IOCTL, lfd as usize, LOOP_SET_DIRECT_IO, 1), -22);
    assert_eq!(call(NR_IOCTL, lfd as usize, LOOP_SET_DIRECT_IO, 0), 0);
    assert_eq!(call(NR_IOCTL, lfd as usize, BLKRRPART, 0), -22);
    // block_size=1024 且 sizelimit=1536 时，BLKGETSIZE64 须向下对齐到 1024
    let mut align_info = info64;
    align_info.lo_sizelimit = 1536;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_SET_STATUS64,
            (&align_info as *const LoopInfo64) as usize
        ),
        0
    );
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            BLKGETSIZE64,
            (&mut size64 as *mut u64) as usize
        ),
        0
    );
    assert_eq!(size64, 1024);
    // 旧版 LOOP_SET_STATUS 须清零 sizelimit
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_SET_STATUS,
            (&info32 as *const LoopInfo) as usize
        ),
        0
    );
    assert_eq!(
        call(
            NR_IOCTL,
            lfd as usize,
            LOOP_GET_STATUS64,
            (&mut info64 as *mut LoopInfo64) as usize
        ),
        0
    );
    assert_eq!(info64.lo_sizelimit, 0);

    // 5. 多打开者 LOOP_CLR_FD 置 AUTOCLEAR，最后一个 fd 关闭后自动解绑
    let lfd2 = syscall(
        NR_OPENAT,
        [AT_FDCWD, c"/dev/loop0".as_ptr() as usize, O_RDWR, 0, 0, 0],
    );
    assert!(lfd2 >= 0);
    assert_eq!(call(NR_IOCTL, lfd as usize, LOOP_CLR_FD, 0), 0);
    assert_eq!(
        call(
            NR_IOCTL,
            lfd2 as usize,
            LOOP_GET_STATUS64,
            (&mut info64 as *mut LoopInfo64) as usize
        ),
        0
    );
    assert_ne!(info64.lo_flags & LO_FLAGS_AUTOCLEAR, 0);
    assert_eq!(call(NR_CLOSE, lfd as usize, 0, 0), 0);
    // lfd2 仍开着，尚未解绑
    assert_eq!(
        call(
            NR_IOCTL,
            lfd2 as usize,
            LOOP_GET_STATUS64,
            (&mut info64 as *mut LoopInfo64) as usize
        ),
        0
    );
    assert_eq!(call(NR_CLOSE, lfd2 as usize, 0, 0), 0);
    // 重开 /dev/loop0，确认已自动解绑（ENXIO）
    let lfd3 = syscall(
        NR_OPENAT,
        [AT_FDCWD, c"/dev/loop0".as_ptr() as usize, O_RDWR, 0, 0, 0],
    );
    assert!(lfd3 >= 0);
    assert_eq!(
        call(
            NR_IOCTL,
            lfd3 as usize,
            LOOP_GET_STATUS64,
            (&mut info64 as *mut LoopInfo64) as usize
        ),
        -6
    );

    // 6. O_RDONLY 绑定可写 backing 后，允许 BLKROSET(0) 恢复可写并再以 O_RDWR 打开
    assert_eq!(call(NR_CLOSE, lfd3 as usize, 0, 0), 0);
    let lfd_ro = syscall(
        NR_OPENAT,
        [AT_FDCWD, c"/dev/loop0".as_ptr() as usize, O_RDONLY, 0, 0, 0],
    );
    assert!(lfd_ro >= 0);
    assert_eq!(
        call(NR_IOCTL, lfd_ro as usize, LOOP_SET_FD, img as usize),
        0
    );
    assert_eq!(
        call(
            NR_IOCTL,
            lfd_ro as usize,
            BLKROGET,
            (&mut ro as *mut i32) as usize
        ),
        0
    );
    assert_eq!(ro, 1);
    let set_rw = 0i32;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd_ro as usize,
            BLKROSET,
            (&set_rw as *const i32) as usize
        ),
        0
    );
    assert_eq!(
        call(
            NR_IOCTL,
            lfd_ro as usize,
            BLKROGET,
            (&mut ro as *mut i32) as usize
        ),
        0
    );
    assert_eq!(ro, 0);
    assert_eq!(call(NR_CLOSE, lfd_ro as usize, 0, 0), 0);
    let lfd3 = syscall(
        NR_OPENAT,
        [AT_FDCWD, c"/dev/loop0".as_ptr() as usize, O_RDWR, 0, 0, 0],
    );
    assert!(lfd3 >= 0);
    assert_eq!(call(NR_IOCTL, lfd3 as usize, LOOP_SET_BLOCK_SIZE, 2048), 0);
    let set_ro = 1i32;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd3 as usize,
            BLKROSET,
            (&set_ro as *const i32) as usize
        ),
        0
    );
    assert_eq!(
        call(
            NR_IOCTL,
            lfd3 as usize,
            BLKROGET,
            (&mut ro as *mut i32) as usize
        ),
        0
    );
    assert_eq!(ro, 1);
    let mut ro_info = LoopInfo64::default();
    ro_info.lo_flags = LO_FLAGS_READ_ONLY;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd3 as usize,
            LOOP_SET_STATUS64,
            (&ro_info as *const LoopInfo64) as usize
        ),
        0
    );
    // LOOP_SET_STATUS64 拒绝 lo_sizelimit > i64::MAX (-75 EOVERFLOW) 与 LO_FLAGS_PARTSCAN (-22)
    ro_info.lo_flags = LO_FLAGS_READ_ONLY;
    ro_info.lo_sizelimit = (i64::MAX as u64) + 1;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd3 as usize,
            LOOP_SET_STATUS64,
            (&ro_info as *const LoopInfo64) as usize
        ),
        -75
    );
    ro_info.lo_sizelimit = 0;
    ro_info.lo_flags = LO_FLAGS_PARTSCAN;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd3 as usize,
            LOOP_SET_STATUS64,
            (&ro_info as *const LoopInfo64) as usize
        ),
        -22
    );
    // LOOP_SET_CAPACITY 缓存语义：底层文件扩容后，调用 LOOP_SET_CAPACITY 前 BLKGETSIZE64 不提前变化
    let mut sz_before = 0u64;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd3 as usize,
            BLKGETSIZE64,
            (&mut sz_before as *mut u64) as usize
        ),
        0
    );
    assert_eq!(sz_before, 16384);
    assert_eq!(call(NR_FTRUNCATE, img as usize, 24576, 0), 0);
    let mut sz_cached = 0u64;
    assert_eq!(
        call(
            NR_IOCTL,
            lfd3 as usize,
            BLKGETSIZE64,
            (&mut sz_cached as *mut u64) as usize
        ),
        0
    );
    assert_eq!(sz_cached, 16384);
    assert_eq!(call(NR_IOCTL, lfd3 as usize, LOOP_SET_CAPACITY, 0), 0);
    assert_eq!(
        call(
            NR_IOCTL,
            lfd3 as usize,
            BLKGETSIZE64,
            (&mut sz_cached as *mut u64) as usize
        ),
        0
    );
    assert_eq!(sz_cached, 24576);
    // LOOP_CHANGE_FD：仅在只读绑定状态下允许切换为同大小普通文件
    let img_same = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/tmp/loop-same.img".as_ptr() as usize,
            O_RDWR | O_CREAT | O_TRUNC,
            0o600,
            0,
            0,
        ],
    );
    assert!(img_same >= 0);
    assert_eq!(call(NR_FTRUNCATE, img_same as usize, 8192, 0), 0);
    // 大小不同返回 EINVAL (-22)
    assert_eq!(
        call(NR_IOCTL, lfd3 as usize, LOOP_CHANGE_FD, img_same as usize),
        -22
    );
    assert_eq!(call(NR_FTRUNCATE, img_same as usize, 24576, 0), 0);
    assert_eq!(
        syscall(
            NR_PWRITE64,
            [img_same as usize, b"NEW-BACK".as_ptr() as usize, 8, 0, 0, 0]
        ),
        8
    );
    assert_eq!(
        call(NR_IOCTL, lfd3 as usize, LOOP_CHANGE_FD, img_same as usize),
        0
    );
    let mut swapped = [0u8; 8];
    assert_eq!(
        syscall(
            NR_PREAD64,
            [lfd3 as usize, swapped.as_mut_ptr() as usize, 8, 0, 0, 0]
        ),
        8
    );
    assert_eq!(&swapped, b"NEW-BACK");
    // 切换到 O_RDONLY 底层文件后，BLKROSET(0) 须返 EACCES (-13)；切回 O_RDWR 后恢复允许
    let img_same_ro = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/tmp/loop-same.img".as_ptr() as usize,
            O_RDONLY,
            0,
            0,
            0,
        ],
    );
    assert!(img_same_ro >= 0);
    assert_eq!(
        call(
            NR_IOCTL,
            lfd3 as usize,
            LOOP_CHANGE_FD,
            img_same_ro as usize
        ),
        0
    );
    assert_eq!(
        call(
            NR_IOCTL,
            lfd3 as usize,
            BLKROSET,
            (&set_rw as *const i32) as usize
        ),
        -13
    );
    assert_eq!(
        call(NR_IOCTL, lfd3 as usize, LOOP_CHANGE_FD, img_same as usize),
        0
    );
    assert_eq!(call(NR_CLOSE, img_same_ro as usize, 0, 0), 0);
    // 切回可写后 LOOP_CHANGE_FD 须返 EINVAL (-22)
    assert_eq!(
        call(
            NR_IOCTL,
            lfd3 as usize,
            BLKROSET,
            (&set_rw as *const i32) as usize
        ),
        0
    );
    assert_eq!(
        call(NR_IOCTL, lfd3 as usize, LOOP_CHANGE_FD, img as usize),
        -22
    );
    assert_eq!(call(NR_CLOSE, img_same as usize, 0, 0), 0);
    assert_eq!(
        call(
            NR_UNLINKAT,
            AT_FDCWD,
            c"/tmp/loop-same.img".as_ptr() as usize,
            0
        ),
        0
    );
    assert_eq!(call(NR_IOCTL, lfd3 as usize, LOOP_CLR_FD, 0), 0);
    assert_eq!(call(NR_CLOSE, lfd3 as usize, 0, 0), 0);

    // 7. 非 loop 块设备：可写 /dev/vda2 BLKROSET(1) 返 EOPNOTSUPP (-95)、BLKRRPART 返 EINVAL (-22)；
    //    已挂载只读根盘 /dev/vda BLKRRPART 返 EBUSY (-16)、BLKROSET(0) 返 EACCES (-13)
    let vda2 = syscall(
        NR_OPENAT,
        [AT_FDCWD, c"/dev/vda2".as_ptr() as usize, O_RDONLY, 0, 0, 0],
    );
    assert!(vda2 >= 0);
    assert_eq!(
        call(
            NR_IOCTL,
            vda2 as usize,
            BLKROSET,
            (&set_ro as *const i32) as usize
        ),
        -95
    ); // EOPNOTSUPP
    assert_eq!(
        call(
            NR_IOCTL,
            vda2 as usize,
            BLKROSET,
            (&set_rw as *const i32) as usize
        ),
        0
    );
    assert_eq!(call(NR_IOCTL, vda2 as usize, BLKRRPART, 0), -22);
    let vda = syscall(
        NR_OPENAT,
        [AT_FDCWD, c"/dev/vda".as_ptr() as usize, O_RDONLY, 0, 0, 0],
    );
    assert!(vda >= 0);
    assert_eq!(call(NR_IOCTL, vda as usize, BLKRRPART, 0), -16); // EBUSY
    assert_eq!(
        call(
            NR_IOCTL,
            vda as usize,
            BLKROSET,
            (&set_rw as *const i32) as usize
        ),
        -13
    ); // EACCES
    assert_eq!(call(NR_CLOSE, vda as usize, 0, 0), 0);

    // 8. 非 root 权限校验（先由 root 打开 fd，子进程降权后测试 LOOP_* -> EPERM (-1)、BLKROSET -> EACCES (-13)）
    let perm_child = fork();
    if perm_child == 0 {
        let u_lfd = syscall(
            NR_OPENAT,
            [AT_FDCWD, c"/dev/loop0".as_ptr() as usize, O_RDONLY, 0, 0, 0],
        );
        assert!(u_lfd >= 0);
        assert_eq!(call(NR_SETRESUID, 1000, 1000, 1000), 0);
        assert_eq!(call(NR_IOCTL, ctl as usize, LOOP_CTL_GET_FREE, 0), -1);
        assert_eq!(
            call(NR_IOCTL, u_lfd as usize, LOOP_SET_FD, img as usize),
            -1
        );
        assert_eq!(
            call(
                NR_IOCTL,
                u_lfd as usize,
                BLKROSET,
                (&set_ro as *const i32) as usize
            ),
            -13
        );
        exit(0);
    }
    assert_eq!(wait(perm_child), 0);

    // 9. 用户态 mount(2) + close(lfd) + umount2(2) 端到端 LO_FLAGS_AUTOCLEAR 回归
    //    仅拷贝 /dev/vda2 的 BPB + FAT1/FAT2 首页（3 页 12 KiB）到稀疏 tmpfs 文件，即可构成合法 vfat 镜像。
    let mut vda2_bytes = 0u64;
    assert_eq!(
        call(
            NR_IOCTL,
            vda2 as usize,
            BLKGETSIZE64,
            (&mut vda2_bytes as *mut u64) as usize
        ),
        0
    );
    let fat_img = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/tmp/loop-vfat.img".as_ptr() as usize,
            O_RDWR | O_CREAT | O_TRUNC,
            0o600,
            0,
            0,
        ],
    );
    assert!(fat_img >= 0);
    assert_eq!(
        call(NR_FTRUNCATE, fat_img as usize, vda2_bytes as usize, 0),
        0
    );
    let mut page = [0u8; 4096];
    assert_eq!(
        syscall(
            NR_PREAD64,
            [vda2 as usize, page.as_mut_ptr() as usize, 4096, 0, 0, 0]
        ),
        4096
    );
    let rsvd = u16::from_le_bytes([page[14], page[15]]) as usize;
    let fatsz = u32::from_le_bytes([page[36], page[37], page[38], page[39]]) as usize;
    assert_eq!(
        syscall(
            NR_PWRITE64,
            [fat_img as usize, page.as_ptr() as usize, 4096, 0, 0, 0]
        ),
        4096
    );
    for fat_off in [rsvd * 512, (rsvd + fatsz) * 512] {
        assert_eq!(
            syscall(
                NR_PREAD64,
                [
                    vda2 as usize,
                    page.as_mut_ptr() as usize,
                    4096,
                    fat_off,
                    0,
                    0
                ]
            ),
            4096
        );
        assert_eq!(
            syscall(
                NR_PWRITE64,
                [
                    fat_img as usize,
                    page.as_ptr() as usize,
                    4096,
                    fat_off,
                    0,
                    0
                ]
            ),
            4096
        );
    }
    assert_eq!(call(NR_CLOSE, vda2 as usize, 0, 0), 0);

    let mnt_lfd = syscall(
        NR_OPENAT,
        [AT_FDCWD, c"/dev/loop0".as_ptr() as usize, O_RDWR, 0, 0, 0],
    );
    assert!(mnt_lfd >= 0);
    let mut auto_cfg = LoopConfig::default();
    auto_cfg.fd = fat_img as u32;
    assert_eq!(
        call(
            NR_IOCTL,
            mnt_lfd as usize,
            LOOP_CONFIGURE,
            (&auto_cfg as *const LoopConfig) as usize
        ),
        0
    );
    assert_eq!(
        call(
            NR_MKDIRAT,
            AT_FDCWD,
            c"/tmp/loop-mnt".as_ptr() as usize,
            0o755
        ),
        0
    );
    assert_eq!(
        syscall(
            NR_MOUNT,
            [
                c"/dev/loop0".as_ptr() as usize,
                c"/tmp/loop-mnt".as_ptr() as usize,
                c"vfat".as_ptr() as usize,
                0,
                0,
                0,
            ]
        ),
        0
    );
    // 已挂载时改 offset / BLKROSET(1) / BLKRRPART 均须返回 EBUSY (-16)
    let mut busy_info = LoopInfo64::default();
    busy_info.lo_offset = 512;
    assert_eq!(
        call(
            NR_IOCTL,
            mnt_lfd as usize,
            LOOP_SET_STATUS64,
            (&busy_info as *const LoopInfo64) as usize
        ),
        -16
    );
    assert_eq!(
        call(
            NR_IOCTL,
            mnt_lfd as usize,
            BLKROSET,
            (&set_ro as *const i32) as usize
        ),
        -16
    );
    assert_eq!(call(NR_IOCTL, mnt_lfd as usize, BLKRRPART, 0), -16);
    // 对齐 Linux `loop_clr_fd`：已挂载时 LOOP_CLR_FD 置 LO_FLAGS_AUTOCLEAR 并返 0，待卸载后自动解绑
    assert_eq!(call(NR_IOCTL, mnt_lfd as usize, LOOP_CLR_FD, 0), 0);
    assert_eq!(
        call(
            NR_IOCTL,
            mnt_lfd as usize,
            LOOP_GET_STATUS64,
            (&mut info64 as *mut LoopInfo64) as usize
        ),
        0
    );
    assert_ne!(info64.lo_flags & LO_FLAGS_AUTOCLEAR, 0);
    // 先关闭 loop fd（挂载期间不得解绑），再 umount2 触发自动解绑
    assert_eq!(call(NR_CLOSE, mnt_lfd as usize, 0, 0), 0);
    assert_eq!(
        call(NR_UMOUNT2, c"/tmp/loop-mnt".as_ptr() as usize, 0, 0),
        0
    );
    let check_fd = syscall(
        NR_OPENAT,
        [AT_FDCWD, c"/dev/loop0".as_ptr() as usize, O_RDONLY, 0, 0, 0],
    );
    assert!(check_fd >= 0);
    assert_eq!(
        call(
            NR_IOCTL,
            check_fd as usize,
            LOOP_GET_STATUS64,
            (&mut info64 as *mut LoopInfo64) as usize
        ),
        -6
    ); // ENXIO：umount2 后已自动解绑
    assert_eq!(call(NR_CLOSE, check_fd as usize, 0, 0), 0);
    assert_eq!(
        call(
            NR_UNLINKAT,
            AT_FDCWD,
            c"/tmp/loop-mnt".as_ptr() as usize,
            AT_REMOVEDIR
        ),
        0
    );
    assert_eq!(call(NR_CLOSE, fat_img as usize, 0, 0), 0);
    assert_eq!(
        call(
            NR_UNLINKAT,
            AT_FDCWD,
            c"/tmp/loop-vfat.img".as_ptr() as usize,
            0
        ),
        0
    );
    assert_eq!(call(NR_CLOSE, img as usize, 0, 0), 0);
    assert_eq!(call(NR_CLOSE, ctl as usize, 0, 0), 0);
    assert_eq!(
        call(
            NR_UNLINKAT,
            AT_FDCWD,
            c"/tmp/loop-test.img".as_ptr() as usize,
            0
        ),
        0
    );
}

fn check_procfs_unify() {
    const AT_FDCWD: usize = (-100isize) as usize;
    const O_RDONLY: usize = 0;
    const O_WRONLY: usize = 1;
    const O_RDWR: usize = 2;
    const O_CREAT: usize = 0x40;
    const O_TRUNC: usize = 0x200;
    const O_NONBLOCK: usize = 0x800;
    const O_DIRECTORY: usize = 0x10000;
    const O_NOFOLLOW: usize = 0x20000;
    const O_PATH: usize = 0x200000;
    const NR_FCNTL: usize = 25;
    const NR_STATFS: usize = 43;
    const NR_TRUNCATE: usize = 45;
    const NR_FACCESSAT: usize = 48;
    const NR_CHDIR: usize = 49;
    const NR_FCHMODAT: usize = 53;
    const NR_OPENAT: usize = 56;
    const NR_CLOSE: usize = 57;
    const NR_PIPE2: usize = 59;
    const NR_GETDENTS64: usize = 61;
    const NR_LSEEK: usize = 62;
    const NR_PREAD64: usize = 67;
    const NR_READLINKAT: usize = 78;
    const NR_NEWFSTATAT: usize = 79;
    const NR_FSTAT: usize = 80;
    const NR_UNLINKAT: usize = 35;
    const NR_SYMLINKAT: usize = 36;
    const NR_EVENTFD2: usize = 19;
    const NR_SETRESUID: usize = 147;
    const NR_PRCTL: usize = 167;
    const NR_BRK: usize = 214;
    const NR_MMAP: usize = 222;
    const NR_MUNMAP: usize = 215;

    let read_small = |path: &core::ffi::CStr, buf: &mut [u8]| -> usize {
        let fd = syscall(
            NR_OPENAT,
            [AT_FDCWD, path.as_ptr() as usize, O_RDONLY, 0, 0, 0],
        );
        assert!(fd >= 0);
        let n = read(fd as usize, buf);
        assert!(n > 0);
        assert_eq!(call(NR_CLOSE, fd as usize, 0, 0), 0);
        n as usize
    };

    // 1. /proc/sys/* 只读内核常量及写拒绝 EROFS (-30)
    let mut small = [0u8; 64];
    let n = read_small(c"/proc/sys/kernel/tainted", &mut small);
    assert_eq!(&small[..n], b"0\n");
    let n = read_small(c"/proc/sys/kernel/shmmax", &mut small);
    assert_eq!(&small[..n], b"67108864\n");
    let n = read_small(c"/proc/sys/kernel/shmall", &mut small);
    assert_eq!(&small[..n], b"16384\n");
    let n = read_small(c"/proc/sys/kernel/shmmni", &mut small);
    assert_eq!(&small[..n], b"4096\n");
    let n = read_small(c"/proc/sys/fs/pipe-max-size", &mut small);
    assert_eq!(&small[..n], b"1048576\n");
    assert_eq!(
        syscall(
            NR_OPENAT,
            [
                AT_FDCWD,
                c"/proc/sys/kernel/tainted".as_ptr() as usize,
                O_WRONLY,
                0,
                0,
                0
            ]
        ),
        -30
    ); // EROFS

    // /proc/self 为原生符号链接，readlinkat 返回当前 TGID 字符串
    let mut self_link = [0u8; 16];
    let self_ln = syscall(
        NR_READLINKAT,
        [
            AT_FDCWD,
            c"/proc/self".as_ptr() as usize,
            self_link.as_mut_ptr() as usize,
            self_link.len(),
            0,
            0,
        ],
    );
    assert!(self_ln > 0);
    let my_pid = call(172, 0, 0, 0) as usize; // getpid
    let mut pid_str = [0u8; 16];
    let pid_len = {
        let mut tmp = [0u8; 16];
        let mut len = 0usize;
        let mut x = my_pid;
        while x > 0 {
            tmp[len] = b'0' + (x % 10) as u8;
            x /= 10;
            len += 1;
        }
        tmp[..len].reverse();
        pid_str[..len].copy_from_slice(&tmp[..len]);
        len
    };
    assert_eq!(&self_link[..self_ln as usize], &pid_str[..pid_len]);

    // 2. /proc/self/maps：实时反映 mmap/munmap、非页对齐 brk 的 [heap] 与文件映射元数据
    let cur_brk = call(NR_BRK, 0, 0, 0);
    assert!(cur_brk > 0);
    let new_brk = call(NR_BRK, (cur_brk as usize) + 128, 0, 0);
    assert!(new_brk >= cur_brk + 128);
    let mapped = syscall(NR_MMAP, [0, 4096, 3, 0x22, (-1isize) as usize, 0]);
    assert!(mapped > 0);
    let maps_fd = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/proc/self/maps".as_ptr() as usize,
            O_RDONLY,
            0,
            0,
            0,
        ],
    );
    assert!(maps_fd >= 0);
    let mut maps_buf = [0u8; 4096];
    let mut maps_len = 0usize;
    loop {
        let got = read(maps_fd as usize, &mut maps_buf[maps_len..]);
        assert!(got >= 0);
        if got == 0 {
            break;
        }
        maps_len += got as usize;
        if maps_len == maps_buf.len() {
            break;
        }
    }
    let maps_text = core::str::from_utf8(&maps_buf[..maps_len]).unwrap();
    assert!(maps_text.contains("[stack]"));
    assert!(maps_text.contains("[heap]"));
    assert!(maps_text.contains("r-xp"));
    // 校验新 mmap 页出现在 maps 中
    let mut hex = [0u8; 12];
    let mut v = mapped as usize;
    for i in (0..12).rev() {
        let nib = (v & 0xf) as u8;
        hex[i] = if nib < 10 {
            b'0' + nib
        } else {
            b'a' + nib - 10
        };
        v >>= 4;
    }
    let hex_str = core::str::from_utf8(&hex).unwrap();
    assert!(maps_text.contains(hex_str));
    // pread64 与 lseek 回读一致
    let mut head = [0u8; 16];
    assert_eq!(
        syscall(
            NR_PREAD64,
            [maps_fd as usize, head.as_mut_ptr() as usize, 16, 0, 0, 0]
        ),
        16
    );
    assert_eq!(&head, &maps_buf[..16]);
    // lseek(SEEK_END) 具备活跃 proc 视图，不返回 -ENOENT
    assert_eq!(call(NR_LSEEK, maps_fd as usize, 0, 2), 0);
    assert_eq!(call(NR_LSEEK, maps_fd as usize, 0, 0), 0);
    assert_eq!(call(NR_MUNMAP, mapped as usize, 4096, 0), 0);
    // munmap 后再次读取应不再包含该地址
    let mut maps_len2 = 0usize;
    loop {
        let got = read(maps_fd as usize, &mut maps_buf[maps_len2..]);
        assert!(got >= 0);
        if got == 0 {
            break;
        }
        maps_len2 += got as usize;
        if maps_len2 == maps_buf.len() {
            break;
        }
    }
    let maps_text2 = core::str::from_utf8(&maps_buf[..maps_len2]).unwrap();
    assert!(!maps_text2.contains(hex_str));
    assert_eq!(call(NR_CLOSE, maps_fd as usize, 0, 0), 0);
    // 2 页 MAP_SHARED | MAP_ANONYMOUS 在 /proc/self/maps 中应合并为单行（8192 字节）
    let sh_mapped = syscall(NR_MMAP, [0, 8192, 3, 0x21, (-1isize) as usize, 0]);
    assert!(sh_mapped > 0);
    let sh_mfd = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/proc/self/maps".as_ptr() as usize,
            O_RDONLY,
            0,
            0,
            0,
        ],
    );
    assert!(sh_mfd >= 0);
    let mut sh_mlen = 0usize;
    loop {
        let got = read(sh_mfd as usize, &mut maps_buf[sh_mlen..]);
        assert!(got >= 0);
        if got == 0 {
            break;
        }
        sh_mlen += got as usize;
        if sh_mlen == maps_buf.len() {
            break;
        }
    }
    let sh_mtext = core::str::from_utf8(&maps_buf[..sh_mlen]).unwrap();
    let fmt_hex12 = |mut val: usize, out: &mut [u8; 12]| {
        for i in (0..12).rev() {
            let nib = (val & 0xf) as u8;
            out[i] = if nib < 10 {
                b'0' + nib
            } else {
                b'a' + nib - 10
            };
            val >>= 4;
        }
    };
    let mut sh_range = [0u8; 25];
    let mut h1 = [0u8; 12];
    let mut h2 = [0u8; 12];
    fmt_hex12(sh_mapped as usize, &mut h1);
    fmt_hex12(sh_mapped as usize + 8192, &mut h2);
    sh_range[..12].copy_from_slice(&h1);
    sh_range[12] = b'-';
    sh_range[13..25].copy_from_slice(&h2);
    assert!(sh_mtext.contains(core::str::from_utf8(&sh_range).unwrap()));
    assert_eq!(call(NR_CLOSE, sh_mfd as usize, 0, 0), 0);
    assert_eq!(call(NR_MUNMAP, sh_mapped as usize, 8192, 0), 0);
    // 父进程打开 /proc/self/maps 后 fork，子进程读继承 fd 仍应读到父进程 maps（绑定打开时的 TGID）
    let inherited_maps = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/proc/self/maps".as_ptr() as usize,
            O_RDONLY,
            0,
            0,
            0,
        ],
    );
    assert!(inherited_maps >= 0);
    let maps_child = fork();
    if maps_child == 0 {
        let child_only = syscall(NR_MMAP, [0, 4096, 3, 0x22, (-1isize) as usize, 0]);
        assert!(child_only > 0);
        let mut c_hex = [0u8; 12];
        fmt_hex12(child_only as usize, &mut c_hex);
        let c_hex_str = core::str::from_utf8(&c_hex).unwrap();
        let mut c_len = 0usize;
        loop {
            let got = read(inherited_maps as usize, &mut maps_buf[c_len..]);
            assert!(got >= 0);
            if got == 0 {
                break;
            }
            c_len += got as usize;
            if c_len == maps_buf.len() {
                break;
            }
        }
        let c_text = core::str::from_utf8(&maps_buf[..c_len]).unwrap();
        assert!(!c_text.contains(c_hex_str));
        assert_eq!(call(NR_MUNMAP, child_only as usize, 4096, 0), 0);
        exit(0);
    }
    assert_eq!(wait(maps_child), 0);
    assert_eq!(call(NR_CLOSE, inherited_maps as usize, 0, 0), 0);
    assert_eq!(
        syscall(
            NR_OPENAT,
            [
                AT_FDCWD,
                c"/proc/01/maps".as_ptr() as usize,
                O_RDONLY,
                0,
                0,
                0
            ]
        ),
        -2
    );

    // 3. /proc/self/fd：真实 VFS 目录 getdents64 (DT_LNK) + readlinkat（文件/管道/eventfd）+ 符号链接打开
    let f = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/tmp/proc-fd-test".as_ptr() as usize,
            O_RDWR | O_CREAT | O_TRUNC,
            0o600,
            0,
            0,
        ],
    );
    assert!(f >= 0);
    assert_eq!(write(f as usize, b"PROC-FD-OK"), 10);
    let mut p = [0i32; 2];
    assert_eq!(call(NR_PIPE2, p.as_mut_ptr() as usize, 0, 0), 0);
    let efd = call(NR_EVENTFD2, 0, 0, 0);
    assert!(efd >= 0);

    let fd_dir = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/proc/self/fd".as_ptr() as usize,
            O_RDONLY | O_DIRECTORY,
            0,
            0,
            0,
        ],
    );
    assert!(fd_dir >= 0);
    let mut dent_buf = [0u8; 2048];
    let n_dents = call(
        NR_GETDENTS64,
        fd_dir as usize,
        dent_buf.as_mut_ptr() as usize,
        dent_buf.len(),
    );
    assert!(n_dents > 0);
    // 确认普通文件 fd、管道读端与 eventfd 均以 DT_LNK (10) 出现
    let mut found_f = false;
    let mut found_p = false;
    let mut found_e = false;
    let mut pos = 0usize;
    while pos < n_dents as usize {
        let reclen = u16::from_le_bytes([dent_buf[pos + 16], dent_buf[pos + 17]]) as usize;
        let dtype = dent_buf[pos + 18];
        let name_bytes = &dent_buf[pos + 19..pos + reclen];
        let nul = name_bytes.iter().position(|&b| b == 0).unwrap_or(0);
        let name = core::str::from_utf8(&name_bytes[..nul]).unwrap_or("");
        if let Ok(num) = name.parse::<isize>() {
            assert_eq!(dtype, 10); // DT_LNK
            if num == f {
                found_f = true;
            }
            if num == p[0] as isize {
                found_p = true;
            }
            if num == efd {
                found_e = true;
            }
        }
        pos += reclen;
    }
    assert!(found_f && found_p && found_e);

    // 借助 fd_dir 相对路径 readlinkat 校验三类 fd 目标
    let format_fd_cstr = |num: usize, out: &mut [u8; 16]| -> usize {
        let mut tmp = [0u8; 16];
        let mut len = 0usize;
        let mut x = num;
        if x == 0 {
            tmp[0] = b'0';
            len = 1;
        } else {
            while x > 0 {
                tmp[len] = b'0' + (x % 10) as u8;
                x /= 10;
                len += 1;
            }
            tmp[..len].reverse();
        }
        out[..len].copy_from_slice(&tmp[..len]);
        out[len] = 0;
        len
    };
    let mut name_buf = [0u8; 16];
    let mut link_buf = [0u8; 128];

    format_fd_cstr(f as usize, &mut name_buf);
    let ln = syscall(
        NR_READLINKAT,
        [
            fd_dir as usize,
            name_buf.as_ptr() as usize,
            link_buf.as_mut_ptr() as usize,
            link_buf.len(),
            0,
            0,
        ],
    );
    assert!(ln > 0);
    assert_eq!(&link_buf[..ln as usize], b"/tmp/proc-fd-test");
    // 通过 /proc/self/fd/<f> 跟随符号链接打开并读回数据
    let reopened = syscall(
        NR_OPENAT,
        [
            fd_dir as usize,
            name_buf.as_ptr() as usize,
            O_RDONLY,
            0,
            0,
            0,
        ],
    );
    assert!(reopened >= 0);
    let mut back = [0u8; 10];
    assert_eq!(read(reopened as usize, &mut back), 10);
    assert_eq!(&back, b"PROC-FD-OK");
    assert_eq!(call(NR_CLOSE, reopened as usize, 0, 0), 0);
    // 文件映射在 /proc/self/maps 中必须带出后端路径与非零 inode
    let fmapped = syscall(NR_MMAP, [0, 4096, 3, 1, f as usize, 0]);
    assert!(fmapped > 0);
    // SAFETY: fmapped 为有效的 4096 字节可读写共享映射页，先写入脏字节验证 O_TRUNC 失效。
    unsafe {
        *(fmapped as *mut u8) = b'Z';
    }
    let mfd_file = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/proc/self/maps".as_ptr() as usize,
            O_RDONLY,
            0,
            0,
            0,
        ],
    );
    assert!(mfd_file >= 0);
    let mut fmaps_len = 0usize;
    loop {
        let got = read(mfd_file as usize, &mut maps_buf[fmaps_len..]);
        assert!(got >= 0);
        if got == 0 {
            break;
        }
        fmaps_len += got as usize;
        if fmaps_len == maps_buf.len() {
            break;
        }
    }
    let fmaps_text = core::str::from_utf8(&maps_buf[..fmaps_len]).unwrap();
    assert!(fmaps_text.contains(" /tmp/proc-fd-test"));
    assert_eq!(call(NR_CLOSE, mfd_file as usize, 0, 0), 0);
    // openat(O_TRUNC) 截断已 mmap 的文件后，旧脏页与越界字节必须失效归零、不残留旧内容
    let trunc_fd = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/tmp/proc-fd-test".as_ptr() as usize,
            O_WRONLY | O_TRUNC,
            0,
            0,
            0,
        ],
    );
    assert!(trunc_fd >= 0);
    assert_eq!(write(trunc_fd as usize, b"AB"), 2);
    assert_eq!(call(NR_CLOSE, trunc_fd as usize, 0, 0), 0);
    // SAFETY: 文件已重新写入 2 字节，映射页首 3 字节应为 "AB\0"，不含旧脏字节 'Z' 或旧内容 'O'。
    let tail_bytes = unsafe { core::slice::from_raw_parts(fmapped as *const u8, 3) };
    assert_eq!(tail_bytes, b"AB\0");
    assert_eq!(call(NR_MUNMAP, fmapped as usize, 4096, 0), 0);
    assert_eq!(call(NR_LSEEK, f as usize, 0, 0), 0);
    assert_eq!(write(f as usize, b"PROC-FD-OK"), 10);
    // 尾随斜杠访问指向普通文件的 /proc/self/fd/<f>/ 返回 -ENOTDIR (-20)
    let mut slash_name = [0u8; 20];
    let slen = format_fd_cstr(f as usize, &mut name_buf);
    slash_name[..slen].copy_from_slice(&name_buf[..slen]);
    slash_name[slen] = b'/';
    slash_name[slen + 1] = 0;
    assert_eq!(
        syscall(
            NR_OPENAT,
            [
                fd_dir as usize,
                slash_name.as_ptr() as usize,
                O_RDONLY,
                0,
                0,
                0
            ]
        ),
        -20
    );
    // O_PATH | O_NOFOLLOW 打开普通符号链接，再通过 /proc/self/fd/<sfd> 普通打开返回 -ELOOP (-40)
    let _ = call(
        NR_UNLINKAT,
        AT_FDCWD,
        c"/tmp/proc-fd-sym".as_ptr() as usize,
        0,
    );
    assert_eq!(
        call(
            NR_SYMLINKAT,
            c"/tmp/proc-fd-test".as_ptr() as usize,
            AT_FDCWD,
            c"/tmp/proc-fd-sym".as_ptr() as usize,
        ),
        0
    );
    let real_sym_fd = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/tmp/proc-fd-sym".as_ptr() as usize,
            O_PATH | O_NOFOLLOW,
            0,
            0,
            0,
        ],
    );
    assert!(real_sym_fd >= 0);
    let mut sym_name = [0u8; 16];
    format_fd_cstr(real_sym_fd as usize, &mut sym_name);
    assert_eq!(
        syscall(
            NR_OPENAT,
            [
                fd_dir as usize,
                sym_name.as_ptr() as usize,
                O_RDONLY,
                0,
                0,
                0
            ]
        ),
        -40
    );
    assert_eq!(call(NR_CLOSE, real_sym_fd as usize, 0, 0), 0);
    assert_eq!(
        call(
            NR_UNLINKAT,
            AT_FDCWD,
            c"/tmp/proc-fd-sym".as_ptr() as usize,
            0
        ),
        0
    );
    // 删除原路径并在同路径创建替换文件后，通过 /proc/self/fd/<f> 仍打开原未链接 inode
    assert_eq!(
        call(
            NR_UNLINKAT,
            AT_FDCWD,
            c"/tmp/proc-fd-test".as_ptr() as usize,
            0
        ),
        0
    );
    let repl = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/tmp/proc-fd-test".as_ptr() as usize,
            O_RDWR | O_CREAT | O_TRUNC,
            0o600,
            0,
            0,
        ],
    );
    assert!(repl >= 0);
    assert_eq!(write(repl as usize, b"REPLACED!!"), 10);
    assert_eq!(call(NR_CLOSE, repl as usize, 0, 0), 0);
    let unlinked_open = syscall(
        NR_OPENAT,
        [
            fd_dir as usize,
            name_buf.as_ptr() as usize,
            O_RDONLY,
            0,
            0,
            0,
        ],
    );
    assert!(unlinked_open >= 0);
    let mut orig_back = [0u8; 10];
    assert_eq!(read(unlinked_open as usize, &mut orig_back), 10);
    assert_eq!(&orig_back, b"PROC-FD-OK");
    // 已 unlink 的文件映射在 /proc/self/maps 中应标注 " (deleted)"
    let del_mapped = syscall(NR_MMAP, [0, 4096, 1, 2, unlinked_open as usize, 0]);
    assert!(del_mapped > 0);
    let del_mfd = syscall(
        NR_OPENAT,
        [
            AT_FDCWD,
            c"/proc/self/maps".as_ptr() as usize,
            O_RDONLY,
            0,
            0,
            0,
        ],
    );
    assert!(del_mfd >= 0);
    let mut del_mlen = 0usize;
    loop {
        let got = read(del_mfd as usize, &mut maps_buf[del_mlen..]);
        assert!(got >= 0);
        if got == 0 {
            break;
        }
        del_mlen += got as usize;
        if del_mlen == maps_buf.len() {
            break;
        }
    }
    let del_mtext = core::str::from_utf8(&maps_buf[..del_mlen]).unwrap();
    assert!(del_mtext.contains(" /tmp/proc-fd-test (deleted)"));
    assert_eq!(call(NR_CLOSE, del_mfd as usize, 0, 0), 0);
    assert_eq!(call(NR_MUNMAP, del_mapped as usize, 4096, 0), 0);
    assert_eq!(call(NR_CLOSE, unlinked_open as usize, 0, 0), 0);
    // O_PATH | O_NOFOLLOW 打开符号链接本身，再空路径 readlinkat
    let sym_fd = syscall(
        NR_OPENAT,
        [
            fd_dir as usize,
            name_buf.as_ptr() as usize,
            O_PATH | O_NOFOLLOW,
            0,
            0,
            0,
        ],
    );
    assert!(sym_fd >= 0);
    let ln_empty = syscall(
        NR_READLINKAT,
        [
            sym_fd as usize,
            c"".as_ptr() as usize,
            link_buf.as_mut_ptr() as usize,
            link_buf.len(),
            0,
            0,
        ],
    );
    assert_eq!(ln_empty, ln);
    assert_eq!(&link_buf[..ln_empty as usize], b"/tmp/proc-fd-test");
    assert_eq!(call(NR_CLOSE, sym_fd as usize, 0, 0), 0);

    format_fd_cstr(p[0] as usize, &mut name_buf);
    let ln_p = syscall(
        NR_READLINKAT,
        [
            fd_dir as usize,
            name_buf.as_ptr() as usize,
            link_buf.as_mut_ptr() as usize,
            link_buf.len(),
            0,
            0,
        ],
    );
    assert!(ln_p > 0);
    assert!(
        core::str::from_utf8(&link_buf[..ln_p as usize])
            .unwrap()
            .starts_with("pipe:[")
    );
    // 跟随指向管道读端的 /proc/self/fd/<p[0]> 魔法链接：O_RDONLY 成功并读出管道数据，O_WRONLY 返 EACCES
    assert_eq!(
        syscall(
            NR_OPENAT,
            [
                fd_dir as usize,
                name_buf.as_ptr() as usize,
                O_WRONLY,
                0,
                0,
                0
            ]
        ),
        -13
    );
    let pipe_via_proc = syscall(
        NR_OPENAT,
        [
            fd_dir as usize,
            name_buf.as_ptr() as usize,
            O_RDONLY | O_NONBLOCK,
            0,
            0,
            0,
        ],
    );
    assert!(pipe_via_proc >= 0);
    // 独立 flags：空管 O_NONBLOCK 读返 -EAGAIN (-11)，且不污染原 p[0] 的 flags
    let mut pbuf = [0u8; 4];
    assert_eq!(read(pipe_via_proc as usize, &mut pbuf), -11);
    assert_eq!(call(NR_FCNTL, p[0] as usize, 3, 0) & O_NONBLOCK as isize, 0);
    assert_eq!(call(NR_FCNTL, pipe_via_proc as usize, 4, 0), 0);
    assert_eq!(write(p[1] as usize, b"PIPE"), 4);
    assert_eq!(read(pipe_via_proc as usize, &mut pbuf), 4);
    assert_eq!(&pbuf, b"PIPE");
    assert_eq!(call(NR_CLOSE, pipe_via_proc as usize, 0, 0), 0);
    // 关闭重开的管道读端后，原 p[0] 仍保持读端存活
    assert_eq!(write(p[1] as usize, b"OK"), 2);
    assert_eq!(read(p[0] as usize, &mut pbuf[..2]), 2);
    assert_eq!(&pbuf[..2], b"OK");
    // O_PATH 打开非 VFS fd 仅得路径句柄，read/write/F_SETFL 均返 -EBADF (-9)
    let pipe_opath = syscall(
        NR_OPENAT,
        [fd_dir as usize, name_buf.as_ptr() as usize, O_PATH, 0, 0, 0],
    );
    assert!(pipe_opath >= 0);
    assert_eq!(read(pipe_opath as usize, &mut pbuf), -9);
    assert_eq!(write(pipe_opath as usize, b"x"), -9);
    assert_eq!(call(NR_FCNTL, pipe_opath as usize, 4, O_NONBLOCK), -9);
    // faccessat 对 O_PATH 管道句柄与 openat 一致：R_OK 成功、W_OK 返 -EACCES (-13)
    let mut opath_name = [0u8; 16];
    format_fd_cstr(pipe_opath as usize, &mut opath_name);
    assert_eq!(
        syscall(
            NR_FACCESSAT,
            [fd_dir as usize, opath_name.as_ptr() as usize, 4, 0, 0, 0]
        ),
        0
    );
    assert_eq!(
        syscall(
            NR_FACCESSAT,
            [fd_dir as usize, opath_name.as_ptr() as usize, 2, 0, 0, 0]
        ),
        -13
    );
    assert_eq!(call(NR_CLOSE, pipe_opath as usize, 0, 0), 0);
    // chdir("/proc/self/fd/<pipe>") 返回 -ENOTDIR (-20)，statfs 成功，truncate 返 -EINVAL (-22)
    let mut pipe_abs = [0u8; 32];
    let prefix = b"/proc/self/fd/";
    pipe_abs[..prefix.len()].copy_from_slice(prefix);
    let plen = format_fd_cstr(p[0] as usize, &mut name_buf);
    pipe_abs[prefix.len()..prefix.len() + plen].copy_from_slice(&name_buf[..plen]);
    pipe_abs[prefix.len() + plen] = 0;
    assert_eq!(call(NR_CHDIR, pipe_abs.as_ptr() as usize, 0, 0), -20);
    let mut sfs_buf = [0u8; 120];
    assert_eq!(
        call(
            NR_STATFS,
            pipe_abs.as_ptr() as usize,
            sfs_buf.as_mut_ptr() as usize,
            0
        ),
        0
    );
    assert_eq!(call(NR_TRUNCATE, pipe_abs.as_ptr() as usize, 0, 0), -22);
    assert_eq!(
        call(NR_FCHMODAT, AT_FDCWD, pipe_abs.as_ptr() as usize, 0o600),
        -22
    );

    format_fd_cstr(efd as usize, &mut name_buf);
    let ln_e = syscall(
        NR_READLINKAT,
        [
            fd_dir as usize,
            name_buf.as_ptr() as usize,
            link_buf.as_mut_ptr() as usize,
            link_buf.len(),
            0,
            0,
        ],
    );
    assert!(ln_e > 0);
    assert_eq!(&link_buf[..ln_e as usize], b"anon_inode:[eventfd]");
    // 对齐 Linux anon_inode：eventfd 经 /proc/self/fd/<efd> 非 O_PATH 重开一律返 -EACCES (-13)，仅 O_PATH 成功
    for fl in [O_RDONLY, O_WRONLY, O_RDWR] {
        assert_eq!(
            syscall(
                NR_OPENAT,
                [fd_dir as usize, name_buf.as_ptr() as usize, fl, 0, 0, 0]
            ),
            -13
        );
    }
    let efd_opath = syscall(
        NR_OPENAT,
        [fd_dir as usize, name_buf.as_ptr() as usize, O_PATH, 0, 0, 0],
    );
    assert!(efd_opath >= 0);
    let one = 1u64.to_le_bytes();
    let mut ebuf = [0u8; 8];
    assert_eq!(write(efd_opath as usize, &one), -9);
    assert_eq!(read(efd_opath as usize, &mut ebuf), -9);
    assert_eq!(call(NR_FCNTL, efd_opath as usize, 4, O_NONBLOCK), -9);
    let mut efd_st = [0u8; 128];
    assert_eq!(
        call(
            NR_FSTAT,
            efd_opath as usize,
            efd_st.as_mut_ptr() as usize,
            0
        ),
        0
    );
    assert_eq!(call(NR_CLOSE, efd_opath as usize, 0, 0), 0);

    // 非规范 fd 名称（前导零、+ 号）返回 ENOENT (-2)
    assert_eq!(
        syscall(
            NR_READLINKAT,
            [
                fd_dir as usize,
                c"00".as_ptr() as usize,
                link_buf.as_mut_ptr() as usize,
                link_buf.len(),
                0,
                0
            ]
        ),
        -2
    );
    assert_eq!(
        syscall(
            NR_READLINKAT,
            [
                fd_dir as usize,
                c"+0".as_ptr() as usize,
                link_buf.as_mut_ptr() as usize,
                link_buf.len(),
                0,
                0
            ]
        ),
        -2
    );

    // 4. 跨进程 ptrace-read / dumpable 权限复用检查
    let child = fork();
    if child == 0 {
        assert_eq!(call(NR_SETRESUID, 1000, 1000, 1000), 0);
        // 即使 dumpable=0，进程仍可读自身 /proc/self/maps 与 /proc/self/fd
        assert_eq!(call(NR_PRCTL, 4, 0, 0), 0); // PR_SET_DUMPABLE = 0
        let self_m = syscall(
            NR_OPENAT,
            [
                AT_FDCWD,
                c"/proc/self/maps".as_ptr() as usize,
                O_RDONLY,
                0,
                0,
                0,
            ],
        );
        assert!(self_m >= 0);
        assert_eq!(call(NR_CLOSE, self_m as usize, 0, 0), 0);
        let self_fd = syscall(
            NR_OPENAT,
            [
                AT_FDCWD,
                c"/proc/self/fd".as_ptr() as usize,
                O_RDONLY | O_DIRECTORY,
                0,
                0,
                0,
            ],
        );
        assert!(self_fd >= 0);
        assert_eq!(call(NR_CLOSE, self_fd as usize, 0, 0), 0);
        // 非 root 对 /proc/1/maps 的 stat、F_OK、O_PATH 均应成功（0444 / size=0），仅非 O_PATH open 返 EACCES (-13)
        let mut st_maps = [0u8; 128];
        assert_eq!(
            syscall(
                NR_NEWFSTATAT,
                [
                    AT_FDCWD,
                    c"/proc/1/maps".as_ptr() as usize,
                    st_maps.as_mut_ptr() as usize,
                    0,
                    0,
                    0
                ]
            ),
            0
        );
        assert_eq!(
            syscall(
                NR_FACCESSAT,
                [AT_FDCWD, c"/proc/1/maps".as_ptr() as usize, 0, 0, 0, 0]
            ),
            0
        );
        let maps1_opath = syscall(
            NR_OPENAT,
            [AT_FDCWD, c"/proc/1/maps".as_ptr() as usize, O_PATH, 0, 0, 0],
        );
        assert!(maps1_opath >= 0);
        assert_eq!(call(NR_CLOSE, maps1_opath as usize, 0, 0), 0);
        // 不可读取 root(PID 1) 的 /proc/1/maps、/proc/1/fd 及 /proc/1/fd/0 -> EACCES (-13)
        assert_eq!(
            syscall(
                NR_OPENAT,
                [
                    AT_FDCWD,
                    c"/proc/1/maps".as_ptr() as usize,
                    O_RDONLY,
                    0,
                    0,
                    0
                ]
            ),
            -13
        );
        assert_eq!(
            syscall(
                NR_OPENAT,
                [
                    AT_FDCWD,
                    c"/proc/1/fd".as_ptr() as usize,
                    O_RDONLY | O_DIRECTORY,
                    0,
                    0,
                    0
                ]
            ),
            -13
        );
        assert_eq!(
            syscall(
                NR_READLINKAT,
                [
                    AT_FDCWD,
                    c"/proc/1/fd/0".as_ptr() as usize,
                    link_buf.as_mut_ptr() as usize,
                    link_buf.len(),
                    0,
                    0
                ]
            ),
            -13
        );
        exit(0);
    }
    assert_eq!(wait(child), 0);

    assert_eq!(call(NR_CLOSE, fd_dir as usize, 0, 0), 0);
    assert_eq!(call(NR_CLOSE, efd as usize, 0, 0), 0);
    assert_eq!(call(NR_CLOSE, p[0] as usize, 0, 0), 0);
    assert_eq!(call(NR_CLOSE, p[1] as usize, 0, 0), 0);
    assert_eq!(call(NR_CLOSE, f as usize, 0, 0), 0);
    assert_eq!(
        call(
            NR_UNLINKAT,
            AT_FDCWD,
            c"/tmp/proc-fd-test".as_ptr() as usize,
            0
        ),
        0
    );
}
