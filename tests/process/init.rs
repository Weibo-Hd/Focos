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
    check_m2_runtime_extras();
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
