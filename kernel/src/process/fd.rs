//! fork/dup 共享打开文件描述，最后一个管道端关闭后唤醒读写者。
use super::{BootVolume, error::*};
use crate::fs::{
    FdTable, FsCreds, FsError, Metadata, NodeKind, OpenFileDescription, OpenFlags, PathBase,
    SeekFrom,
};
use alloc::{collections::VecDeque, rc::Rc, sync::Arc};
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicU64, Ordering};

const APPEND: usize = 0x400;
static NEXT_PIPE: AtomicU64 = AtomicU64::new(1);

pub const CLOEXEC: usize = 0x80000;
pub const NONBLOCK: usize = 0x800;
pub(super) const O_PATH: usize = 0x200000;
pub(super) const FD_LIMIT: usize = 1024;
pub const PIPE_BUF: usize = 4096;
const PIPE_MAX_SZ: usize = 1024 * 1024;

struct Pipe {
    ino: u64,
    bytes: VecDeque<u8>,
    capacity: usize,
    reader: bool,
    writer: bool,
}

enum Kind {
    Node(Arc<OpenFileDescription>),
    PathOnly(Arc<OpenFileDescription>),
    ReadPipe(Rc<RefCell<Pipe>>),
    WritePipe(Rc<RefCell<Pipe>>),
    SocketPair {
        rx: Rc<RefCell<Pipe>>,
        tx: Rc<RefCell<Pipe>>,
    },
    /// 多个 FD 可以指向同一个连接（dup、fork、accept），最后一个引用关闭时才拆栈。
    Socket(Rc<crate::net::Socket>),
}

pub struct OpenFile {
    kind: Kind,
    mode: u16,
    flags: Cell<usize>,
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        match &self.kind {
            Kind::ReadPipe(p) => p.borrow_mut().reader = false,
            Kind::WritePipe(p) => p.borrow_mut().writer = false,
            Kind::SocketPair { rx, tx } => {
                rx.borrow_mut().reader = false;
                tx.borrow_mut().writer = false;
            }
            _ => {}
        }
    }
}

impl OpenFile {
    pub fn can_read(&self) -> bool {
        match &self.kind {
            Kind::Node(f) => f.readable(),
            Kind::ReadPipe(_) | Kind::SocketPair { .. } | Kind::Socket(_) => true,
            Kind::WritePipe(_) | Kind::PathOnly(_) => false,
        }
    }
    pub fn can_write(&self) -> bool {
        match &self.kind {
            Kind::Node(f) => f.writable(),
            Kind::WritePipe(_) | Kind::SocketPair { .. } | Kind::Socket(_) => true,
            Kind::ReadPipe(_) | Kind::PathOnly(_) => false,
        }
    }
    pub fn is_path_only(&self) -> bool {
        matches!(self.kind, Kind::PathOnly(_))
    }

    pub fn path(&self) -> Option<&str> {
        self.any_node().ok().map(|node| node.path_hint())
    }
    /// connect 是否已经有结论（成功或失败），阻塞 connect 靠它唤醒。
    pub fn connect_settled(&self) -> bool {
        match &self.kind {
            Kind::Socket(socket) => socket.connect_settled(),
            _ => false,
        }
    }
    pub fn is_socket(&self) -> bool {
        matches!(&self.kind, Kind::Socket(_))
    }
    pub fn socket(&self) -> Result<&Rc<crate::net::Socket>> {
        match &self.kind {
            Kind::Socket(socket) => Ok(socket),
            _ => Err(ENOTSOCK),
        }
    }
    pub fn is_console_input(&self) -> bool {
        matches!(&self.kind, Kind::Node(f) if f.readable() && f.console_io().is_some())
    }
    pub fn pipe_space(&self) -> Option<Result<usize>> {
        let pipe = match &self.kind {
            Kind::WritePipe(p) | Kind::SocketPair { tx: p, .. } => p,
            _ => return None,
        };
        let p = pipe.borrow();
        Some(if p.reader {
            Ok(p.capacity.saturating_sub(p.bytes.len()))
        } else {
            Err(EPIPE)
        })
    }

    pub fn poll_events(&self, requested: i16) -> i16 {
        use super::poll::{ERR, HUP, IN, OUT, RDNORM, WRNORM};
        let (read, write) = (IN | RDNORM, OUT | WRNORM);
        let available = match &self.kind {
            Kind::Node(f) => match f.console_io() {
                Some(console) => {
                    let input = requested & read != 0 && f.readable() && console.read_ready();
                    (if input { read } else { 0 }) | (if f.writable() { write } else { 0 })
                }
                None => read | write,
            },
            Kind::ReadPipe(pipe) => {
                let p = pipe.borrow();
                (if p.bytes.is_empty() { 0 } else { read }) | (if p.writer { 0 } else { HUP })
            }
            Kind::WritePipe(pipe) => {
                let p = pipe.borrow();
                (if p.bytes.len() < p.capacity { write } else { 0 })
                    | (if p.reader { 0 } else { ERR })
            }
            Kind::SocketPair { rx, tx } => {
                let r = rx.borrow();
                let t = tx.borrow();
                (if r.bytes.is_empty() { 0 } else { read })
                    | (if r.writer { 0 } else { HUP })
                    | (if t.bytes.len() < t.capacity { write } else { 0 })
                    | (if t.reader { 0 } else { ERR })
            }
            Kind::PathOnly(_) => 0,
            Kind::Socket(socket) => {
                let mut events = 0;
                if requested & read != 0 && socket.read_ready() {
                    events |= read;
                }
                if requested & write != 0 && socket.write_ready() {
                    events |= write;
                }
                if socket.hangup() {
                    events |= HUP;
                }
                events
            }
        };
        available & (requested | HUP | ERR)
    }
    fn new(kind: Kind, mode: u16, flags: usize) -> Rc<Self> {
        Rc::new(Self {
            kind,
            mode,
            flags: Cell::new(flags),
        })
    }
    pub fn flags(&self) -> usize {
        self.flags.get()
    }
    pub fn set_flags(&self, flags: usize) {
        self.flags
            .set((self.flags.get() & !(NONBLOCK | APPEND)) | (flags & (NONBLOCK | APPEND)));
    }
    pub fn pipe_read_len(&self) -> Option<usize> {
        let pipe = match &self.kind {
            Kind::ReadPipe(p) | Kind::SocketPair { rx: p, .. } => p,
            _ => return None,
        };
        Some(pipe.borrow().bytes.len())
    }
    pub fn is_pipe(&self) -> bool {
        matches!(self.kind, Kind::ReadPipe(_) | Kind::WritePipe(_))
    }
    pub fn is_write_pipe(&self) -> bool {
        matches!(self.kind, Kind::WritePipe(_))
    }
    pub fn same_pipe(&self, other: &Self) -> bool {
        let ptr = |k: &Kind| match k {
            Kind::ReadPipe(p) | Kind::WritePipe(p) => Some(Rc::as_ptr(p)),
            _ => None,
        };
        matches!((ptr(&self.kind), ptr(&other.kind)), (Some(a), Some(b)) if a == b)
    }
    pub fn tee_to(&self, dst: &Self, len: usize) -> Result<usize> {
        let Kind::ReadPipe(src_p) = &self.kind else {
            return Err(EINVAL);
        };
        let Kind::WritePipe(dst_p) = &dst.kind else {
            return Err(EINVAL);
        };
        if Rc::ptr_eq(src_p, dst_p) {
            return Err(EINVAL);
        }
        if len == 0 {
            return Ok(0);
        }
        let src = src_p.borrow();
        let mut out = dst_p.borrow_mut();
        if !out.reader {
            return Err(EPIPE);
        }
        if src.bytes.is_empty() {
            return if src.writer { Err(EAGAIN) } else { Ok(0) };
        }
        let space = out.capacity.saturating_sub(out.bytes.len());
        if space == 0 {
            return Err(EAGAIN);
        }
        let n = len.min(src.bytes.len()).min(space);
        for &b in src.bytes.iter().take(n) {
            out.bytes.push_back(b);
        }
        Ok(n)
    }
    /// 非破坏性查看管道头部字节（用于 `splice(pipe -> file)` 避免写失败丢字节）。
    pub fn pipe_peek(&self, dst: &mut [u8]) -> Result<usize> {
        let pipe = match &self.kind {
            Kind::ReadPipe(p) | Kind::SocketPair { rx: p, .. } => p,
            _ => return Err(EBADF),
        };
        let p = pipe.borrow();
        if p.bytes.is_empty() && p.writer && !dst.is_empty() {
            return Err(EAGAIN);
        }
        let n = dst.len().min(p.bytes.len());
        for (out, &byte) in dst[..n].iter_mut().zip(p.bytes.iter()) {
            *out = byte;
        }
        Ok(n)
    }
    /// 消费管道头部已成功写出的字节。
    pub fn pipe_consume(&self, count: usize) {
        if count == 0 {
            return;
        }
        let pipe = match &self.kind {
            Kind::ReadPipe(p) | Kind::SocketPair { rx: p, .. } => p,
            _ => return,
        };
        let mut p = pipe.borrow_mut();
        let n = count.min(p.bytes.len());
        p.bytes.drain(..n);
    }
    pub fn read_ready(&self) -> bool {
        match &self.kind {
            Kind::Node(f) => !f.readable() || f.console_io().is_none_or(|c| c.read_ready()),
            Kind::ReadPipe(p) | Kind::SocketPair { rx: p, .. } => {
                let p = p.borrow();
                !p.bytes.is_empty() || !p.writer
            }
            Kind::Socket(socket) => socket.read_ready(),
            _ => true,
        }
    }
    pub fn read(&self, dst: &mut [u8]) -> Result<usize> {
        match &self.kind {
            Kind::Node(f) => f.read(dst).map_err(FsError::to_errno),
            Kind::ReadPipe(p) | Kind::SocketPair { rx: p, .. } => {
                let mut p = p.borrow_mut();
                if p.bytes.is_empty() && p.writer && !dst.is_empty() {
                    return Err(EAGAIN);
                }
                let n = dst.len().min(p.bytes.len());
                for (out, byte) in dst[..n].iter_mut().zip(p.bytes.drain(..n)) {
                    *out = byte;
                }
                Ok(n)
            }
            Kind::Socket(socket) => socket.read(dst),
            _ => Err(EBADF),
        }
    }
    pub fn write(&self, data: &[u8]) -> Result<usize> {
        match &self.kind {
            Kind::Node(f) => f
                .write_with_append(data, self.flags() & APPEND != 0)
                .map_err(FsError::to_errno),
            Kind::WritePipe(p) | Kind::SocketPair { tx: p, .. } => {
                let mut p = p.borrow_mut();
                if !p.reader && !data.is_empty() {
                    return Err(EPIPE);
                }
                let n = p.capacity.saturating_sub(p.bytes.len()).min(data.len());
                if n == 0 && !data.is_empty() {
                    return Err(EAGAIN);
                }
                p.bytes.extend(&data[..n]);
                Ok(n)
            }
            Kind::Socket(socket) => socket.write(data, None),
            _ => Err(EBADF),
        }
    }
    pub fn seek(&self, offset: i64, whence: usize) -> Result<usize> {
        if self.is_path_only() {
            return Err(EBADF);
        }
        let f = self.node().map_err(|_| ESPIPE)?;
        let pos = match whence {
            0 => SeekFrom::Start(u64::try_from(offset).map_err(|_| EINVAL)?),
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            3 | 4 => {
                let st = f.stat().map_err(FsError::to_errno)?;
                if f.console_io().is_some() || matches!(st.kind, NodeKind::Fifo | NodeKind::Socket)
                {
                    return Err(ESPIPE);
                }
                if st.kind == NodeKind::Directory {
                    return Err(EINVAL);
                }
                let off = u64::try_from(offset).map_err(|_| ENXIO)?;
                if off >= st.size {
                    return Err(ENXIO);
                }
                let target = if whence == 3 { off } else { st.size };
                return Ok(f.seek(SeekFrom::Start(target)).map_err(FsError::to_errno)? as usize);
            }
            _ => return Err(EINVAL),
        };
        Ok(f.seek(pos).map_err(FsError::to_errno)? as usize)
    }
    pub fn node(&self) -> Result<&Arc<OpenFileDescription>> {
        match &self.kind {
            Kind::Node(f) => Ok(f),
            Kind::PathOnly(_) => Err(EBADF),
            _ => Err(ENODEV),
        }
    }
    pub fn any_node(&self) -> Result<&Arc<OpenFileDescription>> {
        match &self.kind {
            Kind::Node(f) | Kind::PathOnly(f) => Ok(f),
            _ => Err(ENOTDIR),
        }
    }

    pub fn fs_stats(&self) -> Result<crate::fs::FsStats> {
        use crate::fs::FsStats;
        match &self.kind {
            Kind::Node(f) | Kind::PathOnly(f) => f.stats().map_err(FsError::to_errno),
            Kind::ReadPipe(_) | Kind::WritePipe(_) => Ok(FsStats::pseudo(0x50495045, 4, false)),
            Kind::SocketPair { .. } => Ok(FsStats::pseudo(0x534f434b, 7, false)),
            Kind::Socket(_) => Ok(FsStats::pseudo(0x534f434b, 4, false)),
        }
    }

    pub fn metadata(&self) -> Result<Metadata> {
        let (dev, ino, kind) = match &self.kind {
            Kind::Node(f) | Kind::PathOnly(f) => return f.stat().map_err(FsError::to_errno),
            Kind::ReadPipe(p) | Kind::WritePipe(p) => (4, p.borrow().ino, NodeKind::Fifo),
            Kind::SocketPair { rx, .. } => (7, rx.borrow().ino, NodeKind::Socket),
            Kind::Socket(_) => (
                4,
                NEXT_PIPE.fetch_add(1, Ordering::Relaxed),
                NodeKind::Socket,
            ),
        };
        Ok(Metadata {
            dev,
            ino,
            kind,
            mode: self.mode,
            rdev: 0,
            uid: 0,
            gid: 0,
            nlink: 1,
            size: 0,
            blocks: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
        })
    }
}

#[derive(Clone)]
pub struct Fds {
    table: Rc<RefCell<FdTable<Rc<OpenFile>>>>,
    nofile: Rc<Cell<[usize; 2]>>,
}

impl Fds {
    pub fn fork_copy(&self) -> Self {
        Self {
            table: Rc::new(RefCell::new(self.table.borrow().clone())),
            nofile: Rc::new(Cell::new(self.nofile.get())),
        }
    }
    pub fn nofile_limit(&self) -> &Cell<[usize; 2]> {
        &self.nofile
    }
    fn soft_limit(&self) -> usize {
        self.nofile.get()[0].min(FD_LIMIT)
    }
    pub fn stdio(fs: &BootVolume) -> Result<Self> {
        let mut fds = Self {
            table: Rc::new(RefCell::new(FdTable::new())),
            nofile: Rc::new(Cell::new([FD_LIMIT, FD_LIMIT])),
        };
        let creds = FsCreds::root();
        fds.open_as(fs, PathBase::Root, "/dev/console", 0, 0, &creds)?;
        let out = fds.open_as(fs, PathBase::Root, "/dev/console", 1, 0, &creds)?;
        fds.dup_from(out, 2, false)?;
        Ok(fds)
    }
    fn add(&mut self, file: Rc<OpenFile>, from: usize, cloexec: bool) -> Result<usize> {
        let limit = self.soft_limit();
        let fd = self.table.borrow().free_from(from, limit).ok_or(EMFILE)?;
        self.table.borrow_mut().install(fd, file, cloexec);
        Ok(fd)
    }
    /// 把新建的 socket 装进空闲 FD。`flags` 只保留 O_CLOEXEC/O_NONBLOCK。
    pub fn socket(&mut self, socket: Rc<crate::net::Socket>, flags: usize) -> Result<usize> {
        let file = OpenFile::new(Kind::Socket(socket), 0o0140777, 2 | (flags & NONBLOCK));
        self.add(file, 0, flags & CLOEXEC != 0)
    }
    pub fn get(&self, n: usize) -> Result<Rc<OpenFile>> {
        self.table.borrow().get(n).map_err(FsError::to_errno)
    }
    pub fn close(&mut self, n: usize) -> Result<()> {
        self.table.borrow_mut().close(n).map_err(FsError::to_errno)
    }
    pub fn close_range(
        &mut self,
        first: usize,
        last: usize,
        flags: usize,
    ) -> Result<alloc::vec::Vec<(usize, u64)>> {
        const CLOSE_RANGE_CLOEXEC: usize = 4;
        if flags & !CLOSE_RANGE_CLOEXEC != 0 || first > last {
            return Err(EINVAL);
        }
        let mut closed = alloc::vec::Vec::new();
        let end = last.min(FD_LIMIT - 1);
        if first > end {
            return Ok(closed);
        }
        let mut table = self.table.borrow_mut();
        for fd in first..=end {
            if flags & CLOSE_RANGE_CLOEXEC != 0 {
                let _ = table.set_cloexec(fd, true);
            } else {
                if let Ok(file) = table.get(fd)
                    && let Ok(node) = file.node()
                {
                    closed.push(node.identity());
                }
                let _ = table.close(fd);
            }
        }
        Ok(closed)
    }
    pub fn on_exec(&mut self) -> alloc::vec::Vec<(usize, u64)> {
        self.table
            .borrow_mut()
            .take_cloexec()
            .into_iter()
            .filter_map(|file| file.node().ok().map(|n| n.identity()))
            .collect()
    }
    pub fn dup(&mut self, old: usize) -> Result<usize> {
        let file = self.get(old)?;
        self.add(file, 0, false)
    }
    pub fn dup_from(&mut self, old: usize, from: usize, cloexec: bool) -> Result<usize> {
        let file = self.get(old)?;
        if from >= self.soft_limit() {
            return Err(EINVAL);
        }
        self.add(file, from, cloexec)
    }
    pub fn dup3(&mut self, old: usize, new: usize, flags: usize) -> Result<usize> {
        if flags & !CLOEXEC != 0 {
            return Err(EINVAL);
        }
        if new >= self.soft_limit() {
            return Err(EBADF);
        }
        self.table
            .borrow_mut()
            .dup3(old, new, flags != 0)
            .map_err(FsError::to_errno)
    }
    pub fn fcntl(&mut self, fd: usize, cmd: usize, arg: usize, euid: u32) -> Result<usize> {
        let file = self.get(fd)?;
        match cmd {
            0 | 1030 => self.dup_from(fd, arg, cmd == 1030),
            1 => Ok(usize::from(
                self.table
                    .borrow()
                    .is_cloexec(fd)
                    .map_err(FsError::to_errno)?,
            )),
            2 => {
                self.table
                    .borrow_mut()
                    .set_cloexec(fd, arg & 1 != 0)
                    .map_err(FsError::to_errno)?;
                Ok(0)
            }
            3 => Ok(file.flags()),
            4 => {
                file.set_flags(arg);
                Ok(0)
            }
            1031 => {
                // F_SETPIPE_SZ：非管道返回 EBADF，按不小于单页的 2 的幂向上取整，仅非 root 受 pipe-max-size 限制。
                let pipe = match &file.kind {
                    Kind::ReadPipe(p) | Kind::WritePipe(p) => p,
                    _ => return Err(EBADF),
                };
                let raw = arg as i32;
                if raw < 0 {
                    return Err(EINVAL);
                }
                let target = (raw as usize)
                    .max(PIPE_BUF)
                    .checked_next_power_of_two()
                    .filter(|&v| v <= (1usize << 31))
                    .ok_or(EINVAL)?;
                if euid != 0 && target > PIPE_MAX_SZ {
                    return Err(EPERM);
                }
                let mut p = pipe.borrow_mut();
                if target < p.bytes.len() {
                    return Err(EBUSY);
                }
                if target > p.bytes.capacity() {
                    let additional = target - p.bytes.len();
                    p.bytes.try_reserve(additional).map_err(|_| ENOMEM)?;
                }
                p.capacity = target;
                Ok(target)
            }
            1032 => {
                // F_GETPIPE_SZ
                let pipe = match &file.kind {
                    Kind::ReadPipe(p) | Kind::WritePipe(p) => p,
                    _ => return Err(EBADF),
                };
                Ok(pipe.borrow().capacity)
            }
            _ => Err(EINVAL),
        }
    }
    pub fn pipe(&mut self, flags: usize) -> Result<[i32; 2]> {
        if flags & !(CLOEXEC | NONBLOCK) != 0 {
            return Err(EINVAL);
        }
        let mut bytes = VecDeque::new();
        bytes.try_reserve_exact(PIPE_BUF).map_err(|_| ENOMEM)?;
        let shared = Rc::new(RefCell::new(Pipe {
            ino: NEXT_PIPE.fetch_add(1, Ordering::Relaxed),
            bytes,
            capacity: PIPE_BUF,
            reader: true,
            writer: true,
        }));
        let r = self.add(
            OpenFile::new(Kind::ReadPipe(shared.clone()), 0o010400, flags & NONBLOCK),
            0,
            flags & CLOEXEC != 0,
        )?;
        match self.add(
            OpenFile::new(Kind::WritePipe(shared), 0o010200, 1 | (flags & NONBLOCK)),
            0,
            flags & CLOEXEC != 0,
        ) {
            Ok(w) => Ok([r as i32, w as i32]),
            Err(e) => {
                self.close(r)?;
                Err(e)
            }
        }
    }
    pub fn socketpair(&mut self, flags: usize) -> Result<[i32; 2]> {
        if flags & !(CLOEXEC | NONBLOCK) != 0 {
            return Err(EINVAL);
        }
        let make_pipe = || -> Result<Rc<RefCell<Pipe>>> {
            let mut bytes = VecDeque::new();
            bytes.try_reserve_exact(PIPE_BUF).map_err(|_| ENOMEM)?;
            Ok(Rc::new(RefCell::new(Pipe {
                ino: NEXT_PIPE.fetch_add(1, Ordering::Relaxed),
                bytes,
                capacity: PIPE_BUF,
                reader: true,
                writer: true,
            })))
        };
        let a_to_b = make_pipe()?;
        let b_to_a = make_pipe()?;
        let mode = 0o140600;
        let open_flags = 2 | (flags & NONBLOCK);
        let fd0 = self.add(
            OpenFile::new(
                Kind::SocketPair {
                    rx: b_to_a.clone(),
                    tx: a_to_b.clone(),
                },
                mode,
                open_flags,
            ),
            0,
            flags & CLOEXEC != 0,
        )?;
        match self.add(
            OpenFile::new(
                Kind::SocketPair {
                    rx: a_to_b,
                    tx: b_to_a,
                },
                mode,
                open_flags,
            ),
            0,
            flags & CLOEXEC != 0,
        ) {
            Ok(fd1) => Ok([fd0 as i32, fd1 as i32]),
            Err(e) => {
                self.close(fd0)?;
                Err(e)
            }
        }
    }
    pub fn open_as(
        &mut self,
        fs: &BootVolume,
        base: PathBase<'_>,
        path: &str,
        flags: usize,
        mode: usize,
        creds: &FsCreds,
    ) -> Result<usize> {
        let fd = self
            .table
            .borrow()
            .free_from(0, self.soft_limit())
            .ok_or(EMFILE)?;
        const CREAT: usize = 0x40;
        const EXCL: usize = 0x80;
        const TRUNC: usize = 0x200;
        const DIRECTORY: usize = 0x10000;
        const NOFOLLOW: usize = 0x20000;
        const LARGEFILE: usize = 0x8000;
        const NOCTTY: usize = 0x100;
        if flags
            & !(3
                | CREAT
                | EXCL
                | TRUNC
                | APPEND
                | DIRECTORY
                | NOFOLLOW
                | CLOEXEC
                | NONBLOCK
                | LARGEFILE
                | NOCTTY
                | O_PATH)
            != 0
        {
            return Err(EOPNOTSUPP);
        }
        let path_only = flags & O_PATH != 0;
        let mut options = if path_only {
            OpenFlags::PATH
        } else {
            match flags & 3 {
                0 => OpenFlags::RDONLY,
                1 => OpenFlags::WRONLY,
                2 => OpenFlags::RDWR,
                _ => return Err(EINVAL),
            }
        };
        for (bit, opt) in [
            (CREAT, OpenFlags::CREAT),
            (EXCL, OpenFlags::EXCL),
            (TRUNC, OpenFlags::TRUNC),
            (APPEND, OpenFlags::APPEND),
            (DIRECTORY, OpenFlags::DIRECTORY),
            (NOFOLLOW, OpenFlags::NOFOLLOW),
        ] {
            if flags & bit != 0 {
                options |= opt;
            }
        }
        let node = fs.open_at_as(base, path, options, mode as u16 & 0o7777, creds)?;
        let (kind, keep) = if path_only {
            (
                Kind::PathOnly(node),
                flags & (O_PATH | DIRECTORY | NOFOLLOW),
            )
        } else {
            (
                Kind::Node(node),
                flags & !(CREAT | EXCL | TRUNC | CLOEXEC | NOCTTY),
            )
        };
        self.table
            .borrow_mut()
            .install(fd, OpenFile::new(kind, 0, keep), flags & CLOEXEC != 0);
        Ok(fd)
    }
}
