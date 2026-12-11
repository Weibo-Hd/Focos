//! RISC-V Linux 系统调用分派。阻塞时保留 ecall，唤醒后重新验证参数与资源。
use super::{
    Action, Pending, Scheduler, Task, TaskPath, Wait,
    abi::{self, nr},
    error::*,
    fd::{NONBLOCK, OpenFile, PIPE_BUF},
    load_program,
    memory::Memory,
    rt_prio::check_rt_prio_limit,
    runtime,
};
use crate::block::ArcBlockDevice;
use crate::fs::{
    Ext4Filesystem, Ext4Fs, Fat32Filesystem, Fat32Fs, FsCreds, FsError, MAY_EXEC, MAY_WRITE,
    Metadata, NodeKind, OpenFlags, PathBase, SeekFrom, TmpFs,
};
use crate::hal;

/// 单次 socket 收发的内核中转缓冲上限，和 socket 自身的收发缓冲一致。
const SOCKET_IO_MAX: usize = 8192;
use crate::klog::{
    self, SYSLOG_ACTION_CLEAR, SYSLOG_ACTION_CLOSE, SYSLOG_ACTION_CONSOLE_LEVEL,
    SYSLOG_ACTION_CONSOLE_OFF, SYSLOG_ACTION_CONSOLE_ON, SYSLOG_ACTION_OPEN, SYSLOG_ACTION_READ,
    SYSLOG_ACTION_READ_ALL, SYSLOG_ACTION_READ_CLEAR, SYSLOG_ACTION_SIZE_BUFFER,
    SYSLOG_ACTION_SIZE_UNREAD,
};
use crate::sched::{
    SCHED_BATCH, SCHED_DEADLINE, SCHED_FIFO, SCHED_FLAG_RESET_ON_FORK, SCHED_IDLE, SCHED_NORMAL,
    SCHED_RESET_ON_FORK, SCHED_RR,
};
use alloc::{borrow::Cow, rc::Rc, sync::Arc, vec::Vec};
use core::cell::RefCell;

impl Scheduler {
    pub(super) fn syscall(
        &mut self,
        task: &mut Task,
        number: usize,
        args: [usize; 6],
    ) -> Result<Action> {
        let [a, b, c, d, e, f] = args;
        let volume = task.volume();
        let old_ids = (task.creds.euid, task.creds.egid);
        let result = match number {
            nr::GETCWD => {
                // getcwd
                let cwd = task
                    .fs_context
                    .borrow()
                    .cwd
                    .directory_path(&task.mount_ns)
                    .map_err(FsError::to_errno)?;
                let len = cwd.len() + 1;
                if len > b {
                    return Err(ERANGE);
                }
                let mem = task.memory.borrow();
                mem.check(a, len, true)?;
                mem.write(a, cwd.as_bytes())?;
                mem.write(a + len - 1, &[0])?;
                len
            }
            nr::EVENTFD2 => task.fds.eventfd(a as u32, b)?,
            nr::EPOLL_CREATE1 => task.fds.epoll_create(a)?,
            nr::EPOLL_CTL => {
                const EPOLL_CTL_DEL: usize = 2;
                let ep_file = task.fds.get(a)?;
                let target = task.fds.get(c)?;
                if ep_file.is_path_only() || target.is_path_only() {
                    return Err(EBADF);
                }
                let ep = ep_file.epoll()?;
                if !matches!(b, 1..=3) {
                    return Err(EINVAL);
                }
                let (events, data) = if b == EPOLL_CTL_DEL {
                    (0, 0)
                } else {
                    let mut raw = [0u8; abi::EpollEvent::SIZE];
                    task.memory.borrow().read(d, &mut raw)?;
                    let ev = abi::EpollEvent::from_bytes(&raw);
                    (ev.events, ev.data)
                };
                ep.borrow_mut().ctl(&ep_file, b, c, &target, events, data)?;
                0
            }
            nr::EPOLL_PWAIT | nr::EPOLL_PWAIT2 => {
                return super::poll::start_epoll(
                    task,
                    number == nr::EPOLL_PWAIT2,
                    args,
                    self.timer.frequency,
                );
            }
            nr::DUP => task.fds.dup(a)?,
            nr::DUP3 => {
                let replaced = (a != b)
                    .then(|| task.fds.get(b).ok())
                    .flatten()
                    .and_then(|f| f.node().ok().map(|n| n.identity()));
                let fd = task.fds.dup3(a, b, c)?;
                if let Some(key) = replaced {
                    task.files.locks.release_inode(task.tgid, key);
                }
                fd
            }
            nr::FCNTL => {
                if matches!(b, 5..=7) {
                    return self.fcntl_record_lock(task, a, b, c);
                } else {
                    task.fds.fcntl(a, b, c, task.creds.euid)?
                }
            }
            nr::IOCTL => handle_ioctl(task, a, b as u32, c)?,
            nr::FLOCK => {
                let file = task.fds.get(a)?;
                if file.is_path_only() {
                    return Err(EBADF);
                }
                let op = b & !4; // 去掉 LOCK_NB
                if !matches!(op, 1 | 2 | 8) {
                    return Err(EINVAL);
                }
                0
            }
            nr::MKNODAT => {
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                let ftype = c & 0o170000;
                let kind = match ftype {
                    0 | 0o100000 => NodeKind::RegularFile,
                    0o010000 => NodeKind::Fifo,
                    0o020000 => NodeKind::CharDevice,
                    0o040000 => return Err(EPERM),
                    0o060000 => NodeKind::BlockDevice,
                    0o140000 => NodeKind::Socket,
                    _ => return Err(EINVAL),
                };
                let perm = (c & !task.fs_context.borrow().umask & 0o7777) as u16;
                self.with_proc_view(task, || {
                    task.vfs()
                        .mknod_as(path.base(), &path.name, kind, perm, &task.fs_creds())
                        .map_err(|e| match e {
                            FsError::Unsupported => EPERM,
                            other => other.to_errno(),
                        })
                })?;
                0
            }
            nr::MKDIRAT => {
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                self.with_proc_view(task, || {
                    volume
                        .vfs
                        .mkdir_as(
                            path.base(),
                            &path.name,
                            (c & !task.fs_context.borrow().umask & 0o7777) as u16,
                            &task.fs_creds(),
                        )
                        .map_err(FsError::to_errno)
                })?;
                0
            }
            nr::UNLINKAT => {
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                self.with_proc_view(task, || {
                    match c {
                        0 => volume
                            .vfs
                            .unlink_as(path.base(), &path.name, &task.fs_creds()),
                        0x200 => volume
                            .vfs
                            .rmdir_as(path.base(), &path.name, &task.fs_creds()),
                        _ => return Err(EINVAL),
                    }
                    .map_err(FsError::to_errno)
                })?;
                0
            }
            nr::RENAMEAT | nr::RENAMEAT2 | nr::LINKAT => {
                const AT_SYMLINK_FOLLOW: usize = 0x400;
                if number == nr::LINKAT && e & !AT_SYMLINK_FOLLOW != 0 {
                    return Err(if e == 0x1000 { EOPNOTSUPP } else { EINVAL });
                }
                if number == nr::RENAMEAT2 && e & !1 != 0 {
                    return Err(if e & !7 != 0 { EINVAL } else { EOPNOTSUPP });
                }
                let mem = task.memory.borrow();
                let from = task.path(a, &mem.string(b, 4096)?)?;
                let to = task.path(c, &mem.string(d, 4096)?)?;
                let vfs = &volume.vfs;
                self.with_proc_view(task, || {
                    if number == nr::LINKAT {
                        vfs.link_at_bases_as(
                            from.base(),
                            &from.name,
                            to.base(),
                            &to.name,
                            e & AT_SYMLINK_FOLLOW != 0,
                            &task.fs_creds(),
                        )
                        .map(|_| ())
                        .map_err(FsError::to_errno)
                    } else {
                        let noreplace = number == nr::RENAMEAT2 && e & 1 != 0;
                        vfs.rename_at_as(
                            from.base(),
                            &from.name,
                            to.base(),
                            &to.name,
                            noreplace,
                            &task.fs_creds(),
                        )
                        .map_err(FsError::to_errno)
                    }
                })?;
                0
            }
            nr::SYMLINKAT => {
                let mem = task.memory.borrow();
                let target = mem.string(a, 4096)?;
                let name = task.path(b, &mem.string(c, 4096)?)?;
                self.with_proc_view(task, || {
                    volume
                        .vfs
                        .symlink_as(name.base(), &target, &name.name, &task.fs_creds())
                        .map_err(FsError::to_errno)
                })?;
                0
            }
            nr::READLINKAT => {
                let size = d as i32;
                if size <= 0 {
                    return Err(EINVAL);
                }
                let mem = task.memory.borrow();
                let raw = mem.string(b, 4096)?;
                let target = if raw.is_empty() && a as i32 != -100 {
                    let file = task.fds.get(a as u32 as usize)?;
                    self.with_proc_view(task, || {
                        file.any_node()
                            .map_err(|_| EINVAL)?
                            .readlink()
                            .map_err(FsError::to_errno)
                    })?
                } else {
                    let path = task.path(a, &raw)?;
                    if let Some(tgid) = path.proc_exe_tgid(task.tgid) {
                        self.check_proc_ptrace_read(task, tgid)?.exe_path.clone()
                    } else {
                        self.with_proc_view(task, || {
                            volume
                                .vfs
                                .readlink_as(path.base(), &path.name, &task.fs_creds())
                                .map_err(FsError::to_errno)
                        })?
                    }
                };
                let n = target.len().min(size as usize);
                mem.write(c, &target.as_bytes()[..n])?;
                n
            }
            nr::UNSHARE => {
                const SUPPORTED: usize = abi::CLONE_FS | abi::CLONE_FILES | abi::CLONE_NEWNS;
                if a & !SUPPORTED != 0 {
                    return Err(EINVAL);
                }
                let new_mount_ns = a & abi::CLONE_NEWNS != 0;
                if new_mount_ns && task.creds.euid != 0 {
                    return Err(EPERM);
                }
                if a & abi::CLONE_FILES != 0 {
                    task.fds = task.fds.fork_copy();
                }
                if a & (abi::CLONE_FS | abi::CLONE_NEWNS) != 0 {
                    let mut ctx = task.fs_context.borrow().clone();
                    if new_mount_ns {
                        let ns = task.mount_ns.clone_namespace();
                        ctx.cwd = ns.rebind_cwd(&task.mount_ns, &ctx.cwd);
                        task.mount_ns = ns;
                    }
                    task.fs_context = Rc::new(RefCell::new(ctx));
                }
                0
            }
            nr::UMOUNT2 => {
                const UMOUNT_NOFOLLOW: usize = 8;
                if b & !UMOUNT_NOFOLLOW != 0 {
                    return Err(EINVAL);
                }
                if a == 0 {
                    return Err(EFAULT);
                }
                let target = task.memory.borrow().string(a, 4096)?;
                if target.is_empty() {
                    return Err(ENOENT);
                }
                if task.creds.euid != 0 {
                    return Err(EPERM);
                }
                let target = task.path(-100isize as usize, &target)?;
                self.with_proc_view(task, || {
                    task.vfs()
                        .umount_existing_as(
                            target.base(),
                            &target.name,
                            b & UMOUNT_NOFOLLOW != 0,
                            &task.fs_creds(),
                        )
                        .map_err(FsError::to_errno)
                })?;
                0
            }
            nr::MOUNT => {
                self.with_proc_view(task, || mount_fs(task, a, b, c, d, e))?;
                0
            }
            nr::STATFS | nr::FSTATFS => {
                let stats = if number == nr::FSTATFS {
                    self.with_proc_view(task, || task.fds.get(a)?.fs_stats())?
                } else {
                    let path =
                        task.path((-100isize) as usize, &task.memory.borrow().string(a, 4096)?)?;
                    match self.with_proc_view(task, || {
                        volume
                            .vfs
                            .stats_as(path.base(), &path.name, &task.fs_creds())
                    }) {
                        Ok(stats) => stats,
                        Err(FsError::ExternalFd(pid, target_fd)) => {
                            self.resolve_external_fd(task, pid, target_fd)?.fs_stats()?
                        }
                        Err(err) => return Err(err.to_errno()),
                    }
                };
                let words = [
                    stats.magic,
                    stats.block_size,
                    stats.blocks,
                    stats.free,
                    stats.available,
                    stats.inodes,
                    stats.free_inodes,
                    stats.id,
                    255,
                    stats.block_size,
                    0x20 | u64::from(stats.read_only) | (u64::from(stats.nosuid) << 1),
                    0,
                    0,
                    0,
                    0,
                ]
                .map(u64::to_le_bytes);
                task.memory.borrow().write(b, words.as_flattened())?;
                0
            }
            nr::UTIMENSAT => {
                set_file_times(self, task, a, b, c, d)?;
                0
            }
            nr::TRUNCATE => {
                if (b as isize) < 0 {
                    return Err(EINVAL);
                }
                let path = task.path(-100isize as usize, &task.memory.borrow().string(a, 4096)?)?;
                let node = match self.with_proc_view(task, || {
                    volume.open_at_as_fs_err(
                        path.base(),
                        &path.name,
                        OpenFlags::WRONLY,
                        0,
                        &task.fs_creds(),
                    )
                }) {
                    Ok(node) => node,
                    Err(FsError::ExternalFd(pid, target_fd)) => {
                        self.resolve_external_fd(task, pid, target_fd)?;
                        return Err(EINVAL);
                    }
                    Err(err) => return Err(err.to_errno()),
                };
                check_fsize_truncate(task, &node, b as u64)?;
                node.truncate(b as u64).map_err(FsError::to_errno)?;
                task.files.mappings.truncated(&node, b as u64);
                node.clear_suid_sgid_if_unprivileged(&task.fs_creds())
                    .map_err(FsError::to_errno)?;
                0
            }
            nr::FTRUNCATE => {
                if (b as isize) < 0 {
                    return Err(EINVAL);
                }
                let fd = task.fds.get(a)?;
                if fd.is_path_only() {
                    return Err(EBADF);
                }
                let node = fd.node().map_err(|_| EINVAL)?;
                check_fsize_truncate(task, node, b as u64)?;
                node.truncate(b as u64).map_err(FsError::to_errno)?;
                task.files.mappings.truncated(node, b as u64);
                node.clear_suid_sgid_if_unprivileged(&task.fs_creds())
                    .map_err(FsError::to_errno)?;
                0
            }
            nr::FALLOCATE => {
                const FALLOC_FL_KEEP_SIZE: usize = 1;
                const FALLOC_FL_PUNCH_HOLE: usize = 2;
                let fd = task.fds.get(a)?;
                if fd.is_path_only() {
                    return Err(EBADF);
                }
                let off = c as i64;
                let len = d as i64;
                if off < 0 || len <= 0 {
                    return Err(EINVAL);
                }
                if !fd.can_write() {
                    return Err(EBADF);
                }
                let end = off.checked_add(len).ok_or(EFBIG)? as u64;
                let Ok(node) = fd.node() else {
                    let kind = fd.metadata()?.kind;
                    return Err(if kind == NodeKind::Fifo {
                        ESPIPE
                    } else {
                        ENODEV
                    });
                };
                match node.kind() {
                    NodeKind::RegularFile => {}
                    NodeKind::Directory => return Err(EISDIR),
                    NodeKind::Fifo => return Err(ESPIPE),
                    _ => return Err(ENODEV),
                }
                if node.is_read_only() {
                    return Err(EROFS);
                }
                if !matches!(b, 0 | 3) {
                    return Err(EOPNOTSUPP);
                }
                let size = node.stat().map_err(FsError::to_errno)?.size;
                if b == 0 && end > size {
                    check_fsize_truncate(task, node, end)?;
                }
                node.fallocate(b as u32, off as u64, len as u64)
                    .map_err(|e| match e {
                        FsError::Unsupported => EOPNOTSUPP,
                        other => other.to_errno(),
                    })?;
                let mut modified = false;
                if b == (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE) {
                    let hole_end = end.min(size);
                    if (off as u64) < hole_end {
                        task.files.mappings.zero_range(node, off as u64, hole_end);
                        modified = true;
                    }
                } else {
                    if end > size {
                        task.files.mappings.truncated(node, end);
                    }
                    modified = true;
                }
                if modified {
                    node.clear_suid_sgid_if_unprivileged(&task.fs_creds())
                        .map_err(FsError::to_errno)?;
                }
                0
            }
            nr::FCHMOD => {
                let fd = task.fds.get(a)?;
                if fd.is_path_only() {
                    return Err(EBADF);
                }
                let node = fd.node().map_err(|_| EINVAL)?;
                if node.is_read_only() {
                    return Err(EROFS);
                }
                let meta = node.stat().map_err(FsError::to_errno)?;
                let mut mode = b as u16;
                if task.creds.euid != 0 {
                    if meta.uid != task.creds.euid {
                        return Err(EPERM);
                    }
                    if !task.creds.in_group(meta.gid) {
                        mode &= !0o2000;
                    }
                }
                node.set_mode(mode).map_err(FsError::to_errno)?;
                0
            }
            nr::FCHMODAT => {
                // Linux fchmodat(dirfd, pathname, mode) 仅取 3 个参数，不含 flags。
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                let meta = match self.with_proc_view(task, || {
                    volume
                        .vfs
                        .stat_as(path.base(), &path.name, true, &task.fs_creds())
                }) {
                    Ok(meta) => meta,
                    Err(FsError::ExternalFd(pid, target_fd)) => {
                        self.resolve_external_fd(task, pid, target_fd)?;
                        return Err(EINVAL);
                    }
                    Err(err) => return Err(err.to_errno()),
                };
                self.with_proc_view(task, || {
                    if volume
                        .vfs
                        .read_only_with_follow_as(path.base(), &path.name, true, &task.fs_creds())
                        .map_err(FsError::to_errno)?
                    {
                        return Err(EROFS);
                    }
                    let mut mode = c as u16;
                    if task.creds.euid != 0 {
                        if meta.uid != task.creds.euid {
                            return Err(EPERM);
                        }
                        if !task.creds.in_group(meta.gid) {
                            mode &= !0o2000;
                        }
                    }
                    volume
                        .vfs
                        .set_mode_as(path.base(), &path.name, true, mode, &task.fs_creds())
                        .map_err(FsError::to_errno)
                })?;
                0
            }
            nr::FCHMODAT2 => {
                if d & !0x100 != 0 {
                    return Err(EINVAL);
                }
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                let follow = d & 0x100 == 0;
                let meta = match self.with_proc_view(task, || {
                    volume
                        .vfs
                        .stat_as(path.base(), &path.name, follow, &task.fs_creds())
                }) {
                    Ok(meta) => meta,
                    Err(FsError::ExternalFd(pid, target_fd)) => {
                        self.resolve_external_fd(task, pid, target_fd)?;
                        return Err(EINVAL);
                    }
                    Err(err) => return Err(err.to_errno()),
                };
                self.with_proc_view(task, || {
                    if volume
                        .vfs
                        .read_only_with_follow_as(path.base(), &path.name, follow, &task.fs_creds())
                        .map_err(FsError::to_errno)?
                    {
                        return Err(EROFS);
                    }
                    let mut mode = c as u16;
                    if task.creds.euid != 0 {
                        if meta.uid != task.creds.euid {
                            return Err(EPERM);
                        }
                        if !task.creds.in_group(meta.gid) {
                            mode &= !0o2000;
                        }
                    }
                    volume
                        .vfs
                        .set_mode_as(path.base(), &path.name, follow, mode, &task.fs_creds())
                        .map_err(FsError::to_errno)
                })?;
                0
            }
            nr::FCHOWN => {
                let fd = task.fds.get(a)?;
                if fd.is_path_only() {
                    return Err(EBADF);
                }
                let node = fd.node().map_err(|_| EINVAL)?;
                if node.is_read_only() {
                    return Err(EROFS);
                }
                let uid = (b as u32 != u32::MAX).then_some(b as u32);
                let gid = (c as u32 != u32::MAX).then_some(c as u32);
                let meta = node.stat().map_err(FsError::to_errno)?;
                check_chown_perm(task, &meta, uid, gid)?;
                node.set_owner_as(uid, gid, &task.fs_creds())
                    .map_err(FsError::to_errno)?;
                0
            }
            nr::FCHOWNAT => {
                if e & !0x1100 != 0 {
                    return Err(EINVAL);
                }
                let uid = (c as u32 != u32::MAX).then_some(c as u32);
                let gid = (d as u32 != u32::MAX).then_some(d as u32);
                let raw = task.memory.borrow().string(b, 4096)?;
                if raw.is_empty() && e & 0x1000 != 0 {
                    let node = if a as i32 == -100 {
                        task.fs_context.borrow().cwd.clone()
                    } else {
                        task.fds.get(a)?.any_node().map_err(|_| EINVAL)?.clone()
                    };
                    if node.is_read_only() {
                        return Err(EROFS);
                    }
                    let meta = node.stat().map_err(FsError::to_errno)?;
                    check_chown_perm(task, &meta, uid, gid)?;
                    node.set_owner_as(uid, gid, &task.fs_creds())
                        .map_err(FsError::to_errno)?;
                } else {
                    let path = task.path(a, &raw)?;
                    let follow = e & 0x100 == 0;
                    let meta = match self.with_proc_view(task, || {
                        volume
                            .vfs
                            .stat_as(path.base(), &path.name, follow, &task.fs_creds())
                    }) {
                        Ok(meta) => meta,
                        Err(FsError::ExternalFd(pid, target_fd)) => {
                            self.resolve_external_fd(task, pid, target_fd)?;
                            return Err(EINVAL);
                        }
                        Err(err) => return Err(err.to_errno()),
                    };
                    self.with_proc_view(task, || {
                        if volume
                            .vfs
                            .read_only_with_follow_as(
                                path.base(),
                                &path.name,
                                follow,
                                &task.fs_creds(),
                            )
                            .map_err(FsError::to_errno)?
                        {
                            return Err(EROFS);
                        }
                        check_chown_perm(task, &meta, uid, gid)?;
                        volume
                            .vfs
                            .set_owner_as(
                                path.base(),
                                &path.name,
                                follow,
                                uid,
                                gid,
                                &task.fs_creds(),
                            )
                            .map_err(FsError::to_errno)
                    })?;
                }
                0
            }
            nr::SYNC => {
                task.vfs().sync_all().map_err(FsError::to_errno)?;
                0
            }
            nr::FSYNC | nr::FDATASYNC => {
                let fd = task.fds.get(a)?;
                if fd.is_path_only() {
                    return Err(EBADF);
                }
                let node = fd.node().map_err(|_| EINVAL)?;
                task.files.mappings.sync_file(node)?;
                node.sync().map_err(FsError::to_errno)?;
                0
            }
            nr::TIMERFD_CREATE => task.fds.timerfd(a, b)?,
            nr::TIMERFD_SETTIME => {
                const TFD_TIMER_ABSTIME: usize = 1;
                const TFD_TIMER_CANCEL_ON_SET: usize = 2;
                if b & !(TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET) != 0 {
                    return Err(EINVAL);
                }
                let file = task.fds.get(a)?;
                if file.is_path_only() {
                    return Err(EBADF);
                }
                let tf = file.timerfd()?;
                let mem = task.memory.borrow();
                let mut raw = [0u8; abi::Itimerspec::SIZE];
                mem.read(c, &mut raw)?;
                let spec = abi::Itimerspec::from_bytes(&raw);
                let iv_total = spec.it_interval.checked_nonneg_ns().ok_or(EINVAL)?;
                let val_total = spec.it_value.checked_nonneg_ns().ok_or(EINVAL)?;
                if d != 0 {
                    mem.check(d, abi::Itimerspec::SIZE, true)?;
                }
                let (old_rem, old_iv) =
                    tf.borrow_mut()
                        .settime(b & TFD_TIMER_ABSTIME != 0, val_total, iv_total);
                if d != 0 {
                    let out = abi::Itimerspec::from_ns(old_iv, old_rem).to_bytes();
                    mem.write(d, &out)?;
                }
                0
            }
            nr::TIMERFD_GETTIME => {
                let file = task.fds.get(a)?;
                if file.is_path_only() {
                    return Err(EBADF);
                }
                let tf = file.timerfd()?;
                let (rem, iv) = tf.borrow_mut().gettime();
                let out = abi::Itimerspec::from_ns(iv, rem).to_bytes();
                task.memory.borrow().write(b, &out)?;
                0
            }
            nr::UMASK => core::mem::replace(&mut task.fs_context.borrow_mut().umask, a & 0o777),
            nr::PRCTL => match a {
                1 => {
                    // PR_SET_PDEATHSIG
                    if b > 64 {
                        return Err(EINVAL);
                    }
                    task.pdeathsig = b as i32;
                    0
                }
                2 => {
                    // PR_GET_PDEATHSIG
                    task.memory
                        .borrow()
                        .write(b, &task.pdeathsig.to_le_bytes())?;
                    0
                }
                3 => usize::from(task.dumpable), // PR_GET_DUMPABLE
                4 => {
                    // PR_SET_DUMPABLE
                    if b > 1 {
                        return Err(EINVAL);
                    }
                    task.dumpable = b as u8;
                    0
                }
                15 => {
                    // PR_SET_NAME
                    let mem = task.memory.borrow();
                    let mut comm = [0u8; 16];
                    for (i, slot) in comm.iter_mut().take(15).enumerate() {
                        let mut byte = [0u8; 1];
                        mem.read(b.checked_add(i).ok_or(EFAULT)?, &mut byte)?;
                        if byte[0] == 0 {
                            break;
                        }
                        *slot = byte[0];
                    }
                    task.comm = comm;
                    0
                }
                16 => {
                    // PR_GET_NAME
                    task.memory.borrow().write(b, &task.comm)?;
                    0
                }
                38 => {
                    // PR_SET_NO_NEW_PRIVS
                    if b != 1 || c != 0 || d != 0 || e != 0 {
                        return Err(EINVAL);
                    }
                    task.no_new_privs = true;
                    0
                }
                39 => usize::from(task.no_new_privs), // PR_GET_NO_NEW_PRIVS
                _ => return Err(EINVAL),
            },
            nr::SYSINFO => {
                let mut info = [0u8; 112];
                let uptime = hal::read_time() / self.timer.frequency.max(1);
                let free_bytes = (crate::mm::available_frames() * crate::mm::PAGE_SIZE) as u64;
                let total_bytes = (crate::mm::total_frames() * crate::mm::PAGE_SIZE) as u64;
                let total_bytes = total_bytes.max(free_bytes);
                let procs = (self.live().count() + 1) as u16;
                info[0..8].copy_from_slice(&uptime.to_le_bytes());
                info[32..40].copy_from_slice(&total_bytes.to_le_bytes());
                info[40..48].copy_from_slice(&free_bytes.to_le_bytes());
                info[80..82].copy_from_slice(&procs.to_le_bytes());
                info[104..108].copy_from_slice(&1u32.to_le_bytes()); // mem_unit = 1
                task.memory.borrow().write(a, &info)?;
                0
            }
            nr::FACCESSAT | nr::FACCESSAT2 => {
                // faccessat / faccessat2
                if c & !7 != 0 || (number == nr::FACCESSAT2 && d & !0x300 != 0) {
                    return Err(EINVAL);
                }
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                let follow = !(number == nr::FACCESSAT2 && d & 0x100 != 0);
                let use_eff = number == nr::FACCESSAT2 && d & 0x200 != 0;
                let creds = if use_eff {
                    task.fs_creds()
                } else {
                    task.real_fs_creds()
                };
                match self.with_proc_view(task, || {
                    volume.vfs.stat_as(path.base(), &path.name, follow, &creds)
                }) {
                    Ok(info) => {
                        if c & usize::from(MAY_WRITE) != 0
                            && info.kind.writes_filesystem_data()
                            && self.with_proc_view(task, || {
                                volume
                                    .vfs
                                    .read_only_with_follow_as(
                                        path.base(),
                                        &path.name,
                                        follow,
                                        &creds,
                                    )
                                    .map_err(FsError::to_errno)
                            })?
                        {
                            return Err(EROFS);
                        }
                        creds
                            .check_access(&info, (c & 7) as u8)
                            .map_err(FsError::to_errno)?;
                    }
                    Err(FsError::ExternalFd(pid, target_fd)) => {
                        let orig = self.resolve_external_fd(task, pid, target_fd)?;
                        let (can_read, can_write) = orig.proc_access_caps();
                        if c & usize::from(MAY_EXEC) != 0 {
                            return Err(EACCES);
                        }
                        if c & usize::from(super::MAY_READ) != 0 && !can_read {
                            return Err(EACCES);
                        }
                        if c & usize::from(MAY_WRITE) != 0 && !can_write {
                            return Err(EACCES);
                        }
                    }
                    Err(err) => return Err(err.to_errno()),
                }
                0
            }
            nr::CHDIR => {
                let path =
                    task.path((-100isize) as usize, &task.memory.borrow().string(a, 4096)?)?;
                let dir = self
                    .with_proc_view(task, || {
                        volume.open_at_as_fs_err(
                            path.base(),
                            &path.name,
                            OpenFlags::PATH | OpenFlags::DIRECTORY,
                            0,
                            &task.fs_creds(),
                        )
                    })
                    .map_err(|e| match e {
                        FsError::ExternalFd(_, _) => ENOTDIR,
                        other => other.to_errno(),
                    })?;
                let meta = self.with_proc_view(task, || {
                    dir.check_open(OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                        .map_err(FsError::to_errno)?;
                    dir.stat().map_err(FsError::to_errno)
                })?;
                task.fs_creds()
                    .check_access(&meta, MAY_EXEC)
                    .map_err(FsError::to_errno)?;
                task.fs_context.borrow_mut().cwd = dir;
                0
            }
            nr::FCHDIR => {
                let fd = task.fds.get(a)?;
                let dir = fd.any_node()?;
                if dir.kind() != NodeKind::Directory {
                    return Err(ENOTDIR);
                }
                let meta = self.with_proc_view(task, || {
                    dir.check_open(OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                        .map_err(FsError::to_errno)?;
                    dir.stat().map_err(FsError::to_errno)
                })?;
                task.fs_creds()
                    .check_access(&meta, MAY_EXEC)
                    .map_err(FsError::to_errno)?;
                task.fs_context.borrow_mut().cwd = dir.clone();
                0
            }
            nr::OPENAT => {
                let mut path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                let volume = if let Some(tgid) = path.proc_exe_tgid(task.tgid) {
                    let target = self.check_proc_ptrace_read(task, tgid)?;
                    path = TaskPath::absolute(target.exe_path.clone());
                    target.volume()
                } else {
                    volume
                };
                let creds = task.fs_creds();
                let mode = d & !task.fs_context.borrow().umask;
                match self.with_proc_view(task, || {
                    task.fds
                        .open_as_fs_err(&volume, path.base(), &path.name, c, mode, &creds)
                }) {
                    Ok(new_fd) => new_fd,
                    Err(Ok(FsError::ExternalFd(pid, target_fd))) => {
                        let orig = self.resolve_external_fd(task, pid, target_fd)?;
                        let reopened = orig.reopen_proc_fd(c)?;
                        task.fds
                            .install_existing(reopened, c & super::fd::CLOEXEC != 0)?
                    }
                    Err(Ok(fs_err)) => return Err(fs_err.to_errno()),
                    Err(Err(errno)) => return Err(errno),
                }
            }
            nr::CLOSE => {
                if let Ok(file) = task.fds.get(a)
                    && let Ok(node) = file.node()
                {
                    task.files.locks.release_inode(task.tgid, node.identity());
                }
                task.fds.close(a)?;
                0
            }
            nr::CLOSE_RANGE => {
                for key in task.fds.close_range(a, b, c)? {
                    task.files.locks.release_inode(task.tgid, key);
                }
                0
            }
            nr::PIPE2 => {
                let mem = task.memory.borrow();
                mem.check(a, 8, true)?;
                let [read, write] = task.fds.pipe(b)?;
                mem.write(a, &read.to_le_bytes())?;
                mem.write(a + 4, &write.to_le_bytes())?;
                0
            }
            nr::SOCKET => {
                // socket(domain, type, protocol)：SOCK_CLOEXEC/SOCK_NONBLOCK 在 type 里。
                let flags = b & !0xf;
                if flags & !(NONBLOCK | 0x80000) != 0 {
                    return Err(EINVAL);
                }
                let socket = crate::net::socket(a, b & 0xf, c)?;
                task.fds.socket(socket, flags)?
            }
            nr::BIND => {
                let socket = task.fds.get(a)?.socket()?.clone();
                let mem = task.memory.borrow();
                let (addr, port) = sockaddr(&mem, b, c)?;
                drop(mem);
                crate::net::bind(&socket, addr, port)?;
                0
            }
            nr::LISTEN => {
                let socket = task.fds.get(a)?.socket()?.clone();
                crate::net::listen(&socket, b)?;
                0
            }
            nr::CONNECT => {
                let file = task.fds.get(a)?;
                let socket = file.socket()?.clone();
                let mem = task.memory.borrow();
                let (addr, port) = sockaddr(&mem, b, c)?;
                drop(mem);
                match crate::net::connect(&socket, addr, port) {
                    Ok(()) => 0,
                    // 阻塞 socket 先挂起，握手定下来后再重入把结论返回。
                    Err(crate::net::EINPROGRESS) if file.flags() & NONBLOCK == 0 => {
                        return Ok(Action::Block(Wait::Connect(a)));
                    }
                    Err(error) => return Err(error),
                }
            }
            nr::ACCEPT | nr::ACCEPT4 => {
                let file = task.fds.get(a)?;
                let socket = file.socket()?.clone();
                let accepted = match crate::net::accept(&socket) {
                    Ok(accepted) => accepted,
                    // 队列空：非阻塞直接返回，阻塞时挂到监听 fd 上等队列非空。
                    Err(crate::net::EAGAIN) if file.flags() & NONBLOCK == 0 => {
                        return Ok(Action::Block(Wait::Read(a)));
                    }
                    Err(e) => return Err(e),
                };
                let flags = if number == nr::ACCEPT4 { d } else { 0 };
                if flags & !(NONBLOCK | 0x80000) != 0 {
                    return Err(EINVAL);
                }
                let fd = task.fds.socket(accepted, flags)?;
                if b != 0 && c != 0 {
                    let result = (|| -> Result<()> {
                        let mem = task.memory.borrow();
                        let len = read_addrlen(&mem, c)?;
                        if let Some(peer) = task.fds.get(fd)?.socket()?.peer_endpoint() {
                            write_sockaddr(&mem, b, len, peer.addr, peer.port)?;
                        }
                        write_addrlen(&mem, c, 16)
                    })();
                    // 写回用户内存失败时不能把刚装好的 fd 泄漏出去。
                    if let Err(error) = result {
                        task.fds.close(fd)?;
                        return Err(error);
                    }
                }
                fd
            }
            nr::SENDTO => {
                // sendto(fd, buf, len, flags, dest_addr, addrlen)
                let file = task.fds.get(a)?;
                let socket = file.socket()?;
                let len = c.min(SOCKET_IO_MAX);
                let mem = task.memory.borrow();
                mem.check(b, len, false)?;
                let dest = if e != 0 {
                    let (addr, port) = sockaddr(&mem, e, f)?;
                    Some(crate::net::IpEndpoint::new(addr, port))
                } else {
                    None
                };
                let mut data = Vec::new();
                data.try_reserve_exact(len).map_err(|_| ENOMEM)?;
                data.resize(len, 0);
                mem.read(b, &mut data)?;
                drop(mem);
                socket.write(&data, dest)?
            }
            nr::RECVFROM => {
                // recvfrom(fd, buf, len, flags, src_addr, addrlen)
                let file = task.fds.get(a)?;
                let socket = file.socket()?;
                if !socket.read_ready() {
                    if file.flags() & NONBLOCK != 0 {
                        return Err(EAGAIN);
                    }
                    return Ok(Action::Block(Wait::Read(a)));
                }
                let len = c.min(SOCKET_IO_MAX);
                let mut data = Vec::new();
                data.try_reserve_exact(len).map_err(|_| ENOMEM)?;
                data.resize(len, 0);
                let (n, from) = socket.recv_from(&mut data)?;
                let mem = task.memory.borrow();
                mem.check(b, n, true)?;
                mem.write(b, &data[..n])?;
                if e != 0 && f != 0 {
                    let len = read_addrlen(&mem, f)?;
                    if let Some(from) = from {
                        write_sockaddr(&mem, e, len, from.addr, from.port)?;
                    }
                    write_addrlen(&mem, f, 16)?;
                }
                n
            }
            nr::GETSOCKNAME | nr::GETPEERNAME => {
                let file = task.fds.get(a)?;
                let socket = file.socket()?;
                let endpoint = if number == nr::GETPEERNAME {
                    socket.peer_endpoint().ok_or(crate::net::ENOTCONN)?
                } else {
                    socket.local_endpoint().ok_or(EINVAL)?
                };
                let mem = task.memory.borrow();
                let len = read_addrlen(&mem, c)?;
                write_sockaddr(&mem, b, len, endpoint.addr, endpoint.port)?;
                write_addrlen(&mem, c, 16)?;
                0
            }
            nr::SETSOCKOPT => {
                // setsockopt(fd, level, optname, optval, optlen)
                task.fds.get(a)?.socket()?;
                match (b, c) {
                    // SOL_SOCKET：复用地址、保活、收发缓冲都接受，缓冲大小暂不改变行为。
                    (1, 2) | (1, 15) | (1, 9) | (1, 7) | (1, 8) | (1, 13) => 0,
                    // IPPROTO_TCP 的 TCP_NODELAY：smoltcp 本来就不攒包。
                    (6, 1) => 0,
                    // IPPROTO_IPV6 的 IPV6_V6ONLY：回环上通配监听同时接 IPv4。
                    (41, 26) => 0,
                    _ => return Err(ENOPROTOOPT),
                }
            }
            nr::GETSOCKOPT => {
                // getsockopt(fd, level, optname, optval, optlen)
                let socket = task.fds.get(a)?.socket()?.clone();
                let value: i32 = match (b, c) {
                    (1, 3) => {
                        if socket.is_tcp() {
                            1
                        } else {
                            2
                        }
                    }
                    (1, 2) | (1, 9) | (1, 15) | (6, 1) => 1,
                    // SO_ERROR：把待报告的 connect 错误取走，读一次清一次。
                    (1, 4) => socket.take_connect_error() as i32,
                    (1, 7) | (1, 8) => SOCKET_IO_MAX as i32,
                    _ => return Err(ENOPROTOOPT),
                };
                let mem = task.memory.borrow();
                mem.check(d, 4, true)?;
                mem.write(d, &value.to_le_bytes())?;
                if e != 0 {
                    write_addrlen(&mem, e, 4)?;
                }
                0
            }
            nr::SHUTDOWN => {
                task.fds.get(a)?.socket()?.shutdown()?;
                0
            }
            nr::GETDENTS64 => getdents(task, a, b, c)?,
            nr::LSEEK => task.fds.get(a)?.seek(b as i64, c)?,
            nr::READ | nr::WRITE => {
                return io(
                    self,
                    task,
                    a,
                    Cow::Borrowed(&[(b, c)]),
                    number == nr::WRITE,
                    false,
                    self.timer.frequency,
                );
            }
            nr::READV | nr::WRITEV => {
                task.fds.get(a)?;
                let vectors = read_iovecs(&task.memory.borrow(), b, c)?;
                return io(
                    self,
                    task,
                    a,
                    Cow::Owned(vectors),
                    number == nr::WRITEV,
                    true,
                    self.timer.frequency,
                );
            }
            nr::PREAD64 | nr::PWRITE64 => {
                let file = task.fds.get(a)?;
                let offset = u64::try_from(d as i64).map_err(|_| EINVAL)?;
                return pio(self, task, &file, &[(b, c)], offset, number == nr::PWRITE64);
            }
            nr::PREADV | nr::PWRITEV => {
                let file = task.fds.get(a)?;
                let offset = u64::try_from(d as i64).map_err(|_| EINVAL)?;
                let vectors = read_iovecs(&task.memory.borrow(), b, c)?;
                return pio(self, task, &file, &vectors, offset, number == nr::PWRITEV);
            }
            nr::PSELECT6 | nr::PPOLL => {
                return super::poll::start(task, number, args, self.timer.frequency);
            }
            nr::NEWFSTATAT => {
                let info = self.info_at(task, a, b, d)?;
                stat(task, c, &info)?;
                0
            }
            nr::FSTAT => {
                let meta = self.with_proc_view(task, || task.fds.get(a)?.metadata())?;
                stat(task, b, &meta)?;
                0
            }
            nr::EXIT => return Ok(Action::ExitThread(((a as i32) & 255) << 8)),
            nr::EXIT_GROUP => return Ok(Action::Exit(((a as i32) & 255) << 8)),
            nr::SET_TID_ADDRESS => {
                task.clear_tid = a;
                task.pid
            }
            nr::NANOSLEEP => {
                let mut time = [0u8; 16];
                task.memory.borrow().read(a, &mut time)?;
                let sec = i64::from_le_bytes(time[..8].try_into().unwrap());
                let ns = i64::from_le_bytes(time[8..].try_into().unwrap());
                if sec < 0 || !(0..1_000_000_000).contains(&ns) {
                    return Err(EINVAL);
                }
                let ticks = ((sec as u128 * 1_000_000_000 + ns as u128)
                    * u128::from(self.timer.frequency))
                .div_ceil(1_000_000_000);
                let until =
                    hal::read_time().saturating_add(u64::try_from(ticks).map_err(|_| EINVAL)?);
                return Ok(Action::Block(Wait::Until(until, b)));
            }
            nr::CLOCK_GETTIME => {
                if matches!(a, 0 | 5) {
                    let ns = super::runtime::realtime_ns().ok_or(ENOSYS)?;
                    time_pair(task, b, ns / 1_000_000_000, ns % 1_000_000_000)?;
                    return Ok(Action::Return(0));
                }
                // CLOCK_MONOTONIC, MONOTONIC_RAW, MONOTONIC_COARSE, BOOTTIME
                let ticks = match a {
                    1 | 4 | 6 | 7 => hal::read_time(),
                    2 => {
                        let sum = self.group_usage(task, false);
                        sum.user.saturating_add(sum.system)
                    }
                    3 => task.usage.user.saturating_add(task.usage.system),
                    _ => return Err(EINVAL),
                };
                self.write_time(task, b, ticks, 1_000_000_000)?;
                0
            }
            nr::CLOCK_GETRES => {
                if !matches!(a, 0..=7) {
                    return Err(EINVAL);
                }
                if b != 0 {
                    let res_ns = (1_000_000_000 / self.timer.frequency).max(1);
                    time_pair(task, b, 0, res_ns)?;
                }
                0
            }
            nr::CLOCK_NANOSLEEP => {
                const TIMER_ABSTIME: usize = 1;
                if !matches!(a, 0 | 1 | 7) || b & !TIMER_ABSTIME != 0 {
                    return Err(EINVAL);
                }
                let mut time = [0u8; 16];
                task.memory.borrow().read(c, &mut time)?;
                let sec = i64::from_le_bytes(time[..8].try_into().unwrap());
                let ns = i64::from_le_bytes(time[8..].try_into().unwrap());
                if sec < 0 || !(0..1_000_000_000).contains(&ns) {
                    return Err(EINVAL);
                }
                let req_ns = (sec as u128) * 1_000_000_000 + (ns as u128);
                let freq = u128::from(self.timer.frequency);
                if b & TIMER_ABSTIME != 0 {
                    let until = if a == 0 {
                        let now_ns = u128::from(super::runtime::realtime_ns().ok_or(ENOSYS)?);
                        if req_ns <= now_ns {
                            return Ok(Action::Return(0));
                        }
                        let delta = ((req_ns - now_ns) * freq).div_ceil(1_000_000_000);
                        hal::read_time().saturating_add(u64::try_from(delta).map_err(|_| EINVAL)?)
                    } else {
                        let target = (req_ns * freq).div_ceil(1_000_000_000);
                        let target = u64::try_from(target).map_err(|_| EINVAL)?;
                        if hal::read_time() >= target {
                            return Ok(Action::Return(0));
                        }
                        target
                    };
                    return Ok(Action::Block(Wait::Until(until, 0)));
                }
                let ticks = (req_ns * freq).div_ceil(1_000_000_000);
                if ticks == 0 {
                    return Ok(Action::Return(0));
                }
                let until =
                    hal::read_time().saturating_add(u64::try_from(ticks).map_err(|_| EINVAL)?);
                return Ok(Action::Block(Wait::Until(until, d)));
            }
            nr::SYSLOG => return syslog(task, a as i32, b, c as i32),
            nr::SCHED_GET_PRIORITY_MAX => match a as i32 {
                SCHED_NORMAL | SCHED_BATCH | SCHED_IDLE | SCHED_DEADLINE => 0,
                SCHED_FIFO | SCHED_RR => 99,
                _ => return Err(EINVAL),
            },
            nr::SCHED_GET_PRIORITY_MIN => match a as i32 {
                SCHED_NORMAL | SCHED_BATCH | SCHED_IDLE | SCHED_DEADLINE => 0,
                SCHED_FIFO | SCHED_RR => 1,
                _ => return Err(EINVAL),
            },
            nr::SCHED_RR_GET_INTERVAL => {
                let pid = a as i32;
                if pid < 0 {
                    return Err(EINVAL);
                }
                let target = self.find_task(task, pid)?;
                let quantum_ns = if target.sched_policy == SCHED_FIFO {
                    0
                } else {
                    10_000_000
                };
                time_pair(task, b, 0, quantum_ns)?;
                0
            }
            nr::SCHED_GETATTR => {
                let pid = a as i32;
                let size = c as u32 as usize;
                if b == 0 || pid < 0 || d != 0 || !(48..=crate::mm::PAGE_SIZE).contains(&size) {
                    return Err(EINVAL);
                }
                let target = self.find_task(task, pid)?;
                let mut attr = [0u8; 48];
                attr[0..4].copy_from_slice(&48u32.to_le_bytes());
                attr[4..8].copy_from_slice(&(target.sched_policy as u32).to_le_bytes());
                let flags = if target.sched_reset_on_fork {
                    SCHED_FLAG_RESET_ON_FORK
                } else {
                    0
                };
                attr[8..16].copy_from_slice(&flags.to_le_bytes());
                attr[20..24].copy_from_slice(&target.sched_priority.to_le_bytes());
                if target.sched_policy == SCHED_DEADLINE {
                    let params = target.sched_deadline_params.map(u64::to_le_bytes);
                    attr[24..48].copy_from_slice(params.as_flattened());
                }
                let mem = task.memory.borrow();
                mem.check(b, size, true)?;
                mem.write(b, &attr)?;
                let zeros = [0u8; 64];
                let mut off = attr.len();
                while off < size {
                    let chunk = (size - off).min(zeros.len());
                    mem.write(b + off, &zeros[..chunk])?;
                    off += chunk;
                }
                0
            }
            nr::SCHED_SETATTR => {
                let pid = a as i32;
                if pid < 0 || c != 0 || b == 0 {
                    return Err(EINVAL);
                }
                let target = self.find_task(task, pid)?;
                let mut attr = [0u8; 48];
                task.memory.borrow().read(b, &mut attr)?;
                let size = u32::from_le_bytes(attr[0..4].try_into().unwrap());
                let policy = i32::from_le_bytes(attr[4..8].try_into().unwrap());
                let flags = u64::from_le_bytes(attr[8..16].try_into().unwrap());
                let priority = i32::from_le_bytes(attr[20..24].try_into().unwrap());
                if size < 48 || flags & !SCHED_FLAG_RESET_ON_FORK != 0 {
                    return Err(EINVAL);
                }
                let reset = flags & SCHED_FLAG_RESET_ON_FORK != 0;
                let deadline_params = if policy == SCHED_DEADLINE {
                    let runtime = u64::from_le_bytes(attr[24..32].try_into().unwrap());
                    let deadline = u64::from_le_bytes(attr[32..40].try_into().unwrap());
                    let period = u64::from_le_bytes(attr[40..48].try_into().unwrap());
                    let period = if period == 0 { deadline } else { period };
                    if priority != 0 || runtime == 0 || runtime > deadline || deadline > period {
                        return Err(EINVAL);
                    }
                    [runtime, deadline, period]
                } else {
                    check_sched_priority(policy, priority)?;
                    [0; 3]
                };
                check_sched_permission(task, target, policy, priority, reset)?;
                self.update_sched(task, pid, policy, priority, reset, deadline_params);
                0
            }
            nr::SCHED_GETSCHEDULER => {
                let pid = a as i32;
                if pid < 0 {
                    return Err(EINVAL);
                }
                let target = self.find_task(task, pid)?;
                (target.sched_policy
                    | if target.sched_reset_on_fork {
                        SCHED_RESET_ON_FORK
                    } else {
                        0
                    }) as usize
            }
            nr::SCHED_GETPARAM => {
                let pid = a as i32;
                if pid < 0 || b == 0 {
                    return Err(EINVAL);
                }
                let prio = self.find_task(task, pid)?.sched_priority;
                task.memory.borrow().write(b, &prio.to_le_bytes())?;
                0
            }
            nr::SCHED_SETSCHEDULER | nr::SCHED_SETPARAM => {
                let pid = a as i32;
                if pid < 0 {
                    return Err(EINVAL);
                }
                let (policy, param_ptr) = if number == nr::SCHED_SETSCHEDULER {
                    (Some(b as i32), c)
                } else {
                    (None, b)
                };
                if param_ptr == 0 || policy.is_some_and(|policy| policy < 0) {
                    return Err(EINVAL);
                }
                let mut raw = [0u8; 4];
                task.memory.borrow().read(param_ptr, &mut raw)?;
                let priority = i32::from_le_bytes(raw);
                let target = self.find_task(task, pid)?;
                let (policy, reset) = match policy {
                    Some(policy) => (
                        policy & !SCHED_RESET_ON_FORK,
                        policy & SCHED_RESET_ON_FORK != 0,
                    ),
                    None => (target.sched_policy, target.sched_reset_on_fork),
                };
                check_sched_priority(policy, priority)?;
                check_sched_permission(task, target, policy, priority, reset)?;
                self.update_sched(task, pid, policy, priority, reset, [0; 3]);
                0
            }
            nr::SCHED_GETAFFINITY => {
                let pid = a as i32;
                if pid < 0 || b < 8 || !b.is_multiple_of(8) {
                    return Err(EINVAL);
                }
                let _ = self.find_task(task, pid)?;
                let mut mask = [0u8; 8];
                mask[0] = 1; // 单 hart CPU 0
                task.memory.borrow().write(c, &mask)?;
                8
            }
            nr::SCHED_SETAFFINITY => {
                let pid = a as i32;
                if pid < 0 || b == 0 {
                    return Err(EINVAL);
                }
                let check_len = b.min(128);
                let mut buf = [0u8; 128];
                task.memory.borrow().read(c, &mut buf[..check_len])?;
                let target = self.find_task(task, pid)?;
                if task.creds.euid != 0 && !same_sched_owner(task, target) {
                    return Err(EPERM);
                }
                if buf[0] & 1 == 0 {
                    return Err(EINVAL);
                }
                0
            }
            nr::SCHED_YIELD => return Ok(Action::Yield),
            nr::GETITIMER | nr::SETITIMER => {
                return task.itimer(number, a, b, c, self.timer.frequency);
            }
            nr::TIMER_CREATE => self.timer_create(task, a as i32, b, c)?,
            nr::TIMER_GETTIME => self.timer_gettime(task, a as i32, b)?,
            nr::TIMER_GETOVERRUN => self.timer_getoverrun(task, a as i32)?,
            nr::TIMER_SETTIME => self.timer_settime(task, a as i32, b, c, d)?,
            nr::TIMER_DELETE => self.timer_delete(task, a as i32)?,
            nr::KILL | nr::TKILL | nr::TGKILL => return self.send_signal(task, number, a, b, c),
            nr::RT_SIGQUEUEINFO => {
                let pid = a as i32;
                if pid <= 0 {
                    return Err(EINVAL);
                }
                let mut info = [0u8; 128];
                task.memory.borrow().read(c, &mut info)?;
                let code = i32::from_le_bytes(info[8..12].try_into().unwrap());
                let value = usize::from_le_bytes(info[24..32].try_into().unwrap());
                if (code >= 0 || code == -6) && pid as usize != task.tgid {
                    return Err(EPERM);
                }
                return self.send_queued_signal(task, pid, b as i32, code, value);
            }
            nr::RT_SIGRETURN => return task.return_from_handler(),
            nr::SIGALTSTACK => return task.sigaltstack(a, b),
            nr::RT_SIGPENDING | nr::RT_SIGSUSPEND | nr::RT_SIGTIMEDWAIT => {
                return task.signal_wait(number, args, self.timer.frequency);
            }
            nr::RT_SIGACTION => {
                signal_action(task, a, b, c, d)?;
                if b != 0 && task.ignores(a) {
                    for t in self
                        .ready
                        .iter_mut()
                        .chain(self.blocked.iter_mut().map(|(t, _)| t))
                    {
                        if Rc::ptr_eq(&t.signal_actions, &task.signal_actions) {
                            t.discard_signal(a);
                        }
                    }
                }
                0
            }
            nr::RT_SIGPROCMASK => {
                if d != 8 {
                    return Err(EINVAL);
                }
                let mem = task.memory.borrow();
                let old = task.signal_mask;
                let mut new = old;
                if b != 0 {
                    let mut buf = [0u8; 8];
                    mem.read(b, &mut buf)?;
                    let bits = u64::from_le_bytes(buf);
                    new = match a {
                        0 => old | bits,
                        1 => old & !bits,
                        2 => bits,
                        _ => return Err(EINVAL),
                    };
                    new &= !abi::UNMASKABLE_SIGNALS;
                }
                if c != 0 {
                    mem.check(c, 8, true)?;
                    mem.write(c, &old.to_le_bytes())?;
                }
                task.signal_mask = new;
                0
            }
            nr::TIMES => {
                let clock = |ticks: u64| {
                    (u128::from(ticks) * 100 / u128::from(self.timer.frequency)) as u64
                };
                if a != 0 {
                    let own = self.group_usage(task, false);
                    let children = self.group_usage(task, true);
                    let times = [own.user, own.system, children.user, children.system]
                        .map(|ticks| clock(ticks).to_le_bytes());
                    task.memory.borrow().write(a, times.as_flattened())?;
                }
                clock(hal::read_time()) as usize
            }
            nr::SETPGID => {
                self.set_group(task, a, b)?;
                0
            }
            nr::GETPGID => {
                let a = usize::try_from(a as i32).map_err(|_| ESRCH)?;
                if a == 0 || a == task.pid || a == task.tgid {
                    task.group
                } else {
                    self.live()
                        .find(|t| t.pid == a || t.tgid == a)
                        .map(|t| t.group)
                        .or_else(|| self.zombies.iter().find(|z| z.pid == a).map(|z| z.group))
                        .ok_or(ESRCH)?
                }
            }
            nr::GETSID => {
                if a == 0 || a == task.tgid {
                    task.group
                } else if let Some(target) = self
                    .live()
                    .find(|t| t.tgid == a)
                    .map(|t| t.group)
                    .or_else(|| self.zombies.iter().find(|z| z.pid == a).map(|z| z.group))
                {
                    target
                } else {
                    return Err(ESRCH);
                }
            }
            nr::SETSID => {
                if task.group == task.tgid
                    || self.live().any(|t| t.group == task.tgid)
                    || self.zombies.iter().any(|z| z.group == task.tgid)
                {
                    return Err(EPERM);
                }
                let tgid = task.tgid;
                task.group = tgid;
                for t in self
                    .ready
                    .iter_mut()
                    .chain(self.blocked.iter_mut().map(|(t, _)| t))
                {
                    if t.tgid == tgid {
                        t.group = tgid;
                    }
                }
                tgid
            }
            nr::UNAME => {
                let mut data = [0u8; 65 * 6];
                // release 表示 RISC-V Linux 用户 ABI 目标，version 保留 FocOS 自身版本。
                for (i, text) in [
                    "FocOS",
                    "focos",
                    "4.15.0-focos",
                    "FocOS 0.1",
                    hal::MACHINE_NAME,
                    "",
                ]
                .iter()
                .enumerate()
                {
                    data[i * 65..i * 65 + text.len()].copy_from_slice(text.as_bytes());
                }
                task.memory.borrow().write(a, &data)?;
                0
            }
            nr::GETRLIMIT | nr::SETRLIMIT | nr::PRLIMIT64 => {
                let (pid, resource, new, old) = match number {
                    nr::GETRLIMIT => (0, a, 0, b),
                    nr::SETRLIMIT => (0, a, b, 0),
                    _ => (a as i32, b, c, d),
                };
                let res = resource as u32 as usize;
                if res >= 16 {
                    return Err(EINVAL);
                }
                let target = if pid == 0 || pid == task.pid as i32 || pid == task.tgid as i32 {
                    &*task
                } else {
                    self.live()
                        .find(|t| t.pid as i32 == pid || t.tgid as i32 == pid)
                        .ok_or(ESRCH)?
                };
                let cap = match res {
                    abi::RLIMIT_STACK => super::memory::STACK_CAPACITY,
                    abi::RLIMIT_NOFILE => super::fd::FD_LIMIT,
                    _ => usize::MAX,
                };
                let limits = match res {
                    abi::RLIMIT_STACK => target.stack_limit.get(),
                    abi::RLIMIT_NOFILE => target.fds.nofile_limit().get(),
                    i => target.rlimits.borrow()[i],
                };
                let mem = task.memory.borrow();
                let update = if new != 0 || number == nr::SETRLIMIT {
                    let mut bytes = [0; 16];
                    mem.read(new, &mut bytes)?;
                    let soft = usize::from_le_bytes(bytes[..8].try_into().unwrap());
                    let hard = usize::from_le_bytes(bytes[8..].try_into().unwrap());
                    if soft > hard {
                        return Err(EINVAL);
                    }
                    let same_owner =
                        target.creds.uid == task.creds.euid || target.creds.uid == task.creds.uid;
                    if hard > cap || (task.creds.euid != 0 && (hard > limits[1] || !same_owner)) {
                        return Err(EPERM);
                    }
                    Some([soft, hard])
                } else {
                    None
                };
                if old != 0 || number == nr::GETRLIMIT {
                    mem.write(old, limits.map(usize::to_le_bytes).as_flattened())?;
                }
                if let Some(update) = update {
                    target.rlimits.borrow_mut()[res] = update;
                    if res == abi::RLIMIT_CPU {
                        self.check_cpu_rlimit(target, Some(task));
                    } else if res == abi::RLIMIT_STACK {
                        target.stack_limit.set(update);
                    } else if res == abi::RLIMIT_NOFILE {
                        target.fds.nofile_limit().set(update);
                    }
                }
                0
            }
            nr::GETRUSAGE => {
                let usage = match a as isize {
                    0 => self.group_usage(task, false),
                    1 => task.usage,
                    -1 => self.group_usage(task, true),
                    _ => return Err(EINVAL),
                };
                usage.write(&task.memory.borrow(), b, self.timer.frequency)?;
                0
            }
            nr::GETTIMEOFDAY => {
                if a != 0 {
                    let ns = super::runtime::realtime_ns().ok_or(ENOSYS)?;
                    time_pair(task, a, ns / 1_000_000_000, (ns % 1_000_000_000) / 1000)?;
                }
                if b != 0 {
                    task.memory.borrow().write(b, &[0; 8])?;
                }
                0
            }
            nr::GETPID => task.tgid,
            nr::GETTID => task.pid,
            nr::GETPPID => task.parent,
            nr::GETUID => task.creds.uid as usize,
            nr::GETEUID => task.creds.euid as usize,
            nr::GETGID => task.creds.gid as usize,
            nr::GETEGID => task.creds.egid as usize,
            nr::SETUID => {
                let id = a as u32;
                if id == u32::MAX {
                    return Err(EINVAL);
                }
                if task.creds.euid == 0 {
                    task.creds.uid = id;
                    task.creds.euid = id;
                    task.creds.suid = id;
                } else if id == task.creds.uid || id == task.creds.suid || id == task.creds.euid {
                    task.creds.euid = id;
                } else {
                    return Err(EPERM);
                }
                0
            }
            nr::SETGID => {
                let id = a as u32;
                if id == u32::MAX {
                    return Err(EINVAL);
                }
                if task.creds.euid == 0 {
                    task.creds.gid = id;
                    task.creds.egid = id;
                    task.creds.sgid = id;
                } else if id == task.creds.gid || id == task.creds.sgid || id == task.creds.egid {
                    task.creds.egid = id;
                } else {
                    return Err(EPERM);
                }
                0
            }
            nr::SETREUID => {
                let (ruid, euid) = (a as u32, b as u32);
                let old_uid = task.creds.uid;
                let old_euid = task.creds.euid;
                let old_suid = task.creds.suid;
                let ruid_ok = ruid == u32::MAX || ruid == old_uid || ruid == old_euid;
                let euid_ok =
                    euid == u32::MAX || euid == old_uid || euid == old_euid || euid == old_suid;
                if old_euid != 0 && (!ruid_ok || !euid_ok) {
                    return Err(EPERM);
                }
                if ruid != u32::MAX {
                    task.creds.uid = ruid;
                }
                if euid != u32::MAX {
                    task.creds.euid = euid;
                }
                if ruid != u32::MAX || (euid != u32::MAX && euid != old_uid) {
                    task.creds.suid = task.creds.euid;
                }
                0
            }
            nr::SETREGID => {
                let (rgid, egid) = (a as u32, b as u32);
                let old_gid = task.creds.gid;
                let old_egid = task.creds.egid;
                let old_sgid = task.creds.sgid;
                let rgid_ok = rgid == u32::MAX || rgid == old_gid || rgid == old_egid;
                let egid_ok =
                    egid == u32::MAX || egid == old_gid || egid == old_egid || egid == old_sgid;
                if task.creds.euid != 0 && (!rgid_ok || !egid_ok) {
                    return Err(EPERM);
                }
                if rgid != u32::MAX {
                    task.creds.gid = rgid;
                }
                if egid != u32::MAX {
                    task.creds.egid = egid;
                }
                if rgid != u32::MAX || (egid != u32::MAX && egid != old_gid) {
                    task.creds.sgid = task.creds.egid;
                }
                0
            }
            nr::SETRESUID => {
                let (ruid, euid, suid) = (a as u32, b as u32, c as u32);
                let (ou, oe, os) = (task.creds.uid, task.creds.euid, task.creds.suid);
                let allowed = |v: u32| v == u32::MAX || v == ou || v == oe || v == os;
                if oe != 0 && (!allowed(ruid) || !allowed(euid) || !allowed(suid)) {
                    return Err(EPERM);
                }
                if ruid != u32::MAX {
                    task.creds.uid = ruid;
                }
                if euid != u32::MAX {
                    task.creds.euid = euid;
                }
                if suid != u32::MAX {
                    task.creds.suid = suid;
                }
                0
            }
            nr::SETRESGID => {
                let (rgid, egid, sgid) = (a as u32, b as u32, c as u32);
                let (og, oe, os) = (task.creds.gid, task.creds.egid, task.creds.sgid);
                let allowed = |v: u32| v == u32::MAX || v == og || v == oe || v == os;
                if task.creds.euid != 0 && (!allowed(rgid) || !allowed(egid) || !allowed(sgid)) {
                    return Err(EPERM);
                }
                if rgid != u32::MAX {
                    task.creds.gid = rgid;
                }
                if egid != u32::MAX {
                    task.creds.egid = egid;
                }
                if sgid != u32::MAX {
                    task.creds.sgid = sgid;
                }
                0
            }
            nr::GETRESUID => {
                let mem = task.memory.borrow();
                mem.write(a, &task.creds.uid.to_le_bytes())?;
                mem.write(b, &task.creds.euid.to_le_bytes())?;
                mem.write(c, &task.creds.suid.to_le_bytes())?;
                0
            }
            nr::GETRESGID => {
                let mem = task.memory.borrow();
                mem.write(a, &task.creds.gid.to_le_bytes())?;
                mem.write(b, &task.creds.egid.to_le_bytes())?;
                mem.write(c, &task.creds.sgid.to_le_bytes())?;
                0
            }
            nr::GETGROUPS => {
                let size = a as i32;
                if size < 0 {
                    return Err(EINVAL);
                }
                let len = task.creds.groups.len();
                if size == 0 {
                    return Ok(Action::Return(len));
                }
                if (size as usize) < len {
                    return Err(EINVAL);
                }
                if len != 0 {
                    let mut bytes = Vec::new();
                    bytes.try_reserve_exact(len * 4).map_err(|_| ENOMEM)?;
                    bytes.extend(task.creds.groups.iter().flat_map(|gid| gid.to_le_bytes()));
                    task.memory.borrow().write(b, &bytes)?;
                }
                len
            }
            nr::SETGROUPS => {
                if task.creds.euid != 0 {
                    return Err(EPERM);
                }
                if a > 65536 {
                    return Err(EINVAL);
                }
                let mut groups = Vec::new();
                if a != 0 {
                    let mem = task.memory.borrow();
                    mem.check(b, a * 4, false)?;
                    groups.try_reserve_exact(a).map_err(|_| ENOMEM)?;
                    let mut bytes = [0; 256];
                    for offset in (0..a).step_by(bytes.len() / 4) {
                        let len = ((a - offset) * 4).min(bytes.len());
                        mem.read(b + offset * 4, &mut bytes[..len])?;
                        for &value in bytes[..len].as_chunks::<4>().0 {
                            let gid = u32::from_le_bytes(value);
                            if gid == u32::MAX {
                                return Err(EINVAL);
                            }
                            groups.push(gid);
                        }
                    }
                    groups.sort_unstable();
                }
                task.creds.groups = Arc::from(groups);
                0
            }
            nr::MSGGET => self.sysv.msgget(a as i32, b, &task.creds)?,
            nr::MSGSND => {
                const IPC_NOWAIT: usize = 0o4000;
                let (mtype, data) =
                    self.sysv
                        .msgsnd_prepare(&task.memory.borrow(), a as i32, b, c)?;
                if !self
                    .sysv
                    .try_msgsnd(a as i32, mtype, &data, &task.creds, task.tgid, false)?
                {
                    if d & IPC_NOWAIT != 0 {
                        return Err(EAGAIN);
                    }
                    return Ok(Action::Block(Wait::MsgSend(
                        super::sysv_ipc::PendingMsgSend {
                            msqid: a as i32,
                            mtype,
                            data,
                        },
                    )));
                }
                0
            }
            nr::MSGRCV => {
                const IPC_NOWAIT: usize = 0o4000;
                if let Some(n) = self.sysv.try_msgrcv(
                    &task.memory.borrow(),
                    a as i32,
                    b,
                    c,
                    d as isize as i64,
                    e,
                    &task.creds,
                    task.tgid,
                    false,
                )? {
                    n
                } else {
                    if e & IPC_NOWAIT != 0 {
                        return Err(ENOMSG);
                    }
                    return Ok(Action::Block(Wait::MsgRecv(
                        super::sysv_ipc::PendingMsgRecv {
                            msqid: a as i32,
                            msgp: b,
                            msgsz: c,
                            msgtyp: d as isize as i64,
                            msgflg: e,
                        },
                    )));
                }
            }
            nr::MSGCTL => self
                .sysv
                .msgctl(&task.memory.borrow(), a as i32, b, c, &task.creds)?,
            nr::SEMGET => self.sysv.semget(a as i32, b as i32, c, &task.creds)?,
            nr::SEMOP | nr::SEMTIMEDOP => {
                let deadline = if number == nr::SEMTIMEDOP && d != 0 {
                    let mut raw = [0u8; abi::Timespec::SIZE];
                    task.memory.borrow().read(d, &mut raw)?;
                    let ns = abi::Timespec::from_bytes(&raw)
                        .checked_nonneg_ns()
                        .ok_or(EINVAL)?;
                    let ticks = (u128::from(ns) * u128::from(self.timer.frequency))
                        .div_ceil(1_000_000_000)
                        .min(u128::from(u64::MAX)) as u64;
                    Some(hal::read_time().saturating_add(ticks))
                } else {
                    None
                };
                if (a as i32) < 0 || c == 0 {
                    return Err(EINVAL);
                }
                if c > 500 {
                    return Err(E2BIG);
                }
                let ops = self.sysv.read_semops(&task.memory.borrow(), b, c)?;
                if let super::sysv_ipc::SemOpOutcome::Blocked { num, for_zero } =
                    self.sysv.try_semop(
                        a as i32,
                        &ops,
                        &task.creds,
                        task.tgid,
                        *task.sem_undo_id,
                        false,
                    )?
                {
                    if deadline.is_some_and(|dl| hal::read_time() >= dl) {
                        return Err(EAGAIN);
                    }
                    return Ok(Action::Block(Wait::SemOp(super::sysv_ipc::PendingSemOp {
                        semid: a as i32,
                        ops,
                        deadline,
                        blocked_num: num,
                        blocked_for_zero: for_zero,
                    })));
                }
                0
            }
            nr::SEMCTL => {
                let semid = a as i32;
                let semnum = b as i32;
                let (mut ncnt, mut zcnt) = (0usize, 0usize);
                for (_, wait) in &self.blocked {
                    if let Wait::SemOp(p) = wait
                        && p.semid == semid
                        && i32::from(p.blocked_num) == semnum
                    {
                        if p.blocked_for_zero {
                            zcnt += 1;
                        } else {
                            ncnt += 1;
                        }
                    }
                }
                self.sysv.semctl(
                    &task.memory.borrow(),
                    semid,
                    semnum,
                    c,
                    d,
                    &task.creds,
                    task.tgid,
                    ncnt,
                    zcnt,
                )?
            }
            nr::SHMGET => task
                .files
                .shm
                .shmget(a as i32, b, c, &task.creds, task.tgid)?,
            nr::SHMAT => task.files.shm.shmat(
                &mut task.memory.borrow_mut(),
                a as i32,
                b,
                c,
                &task.creds,
                task.tgid,
            )?,
            nr::SHMDT => {
                task.files
                    .shm
                    .shmdt(&mut task.memory.borrow_mut(), a, task.tgid)?;
                0
            }
            nr::SHMCTL => {
                let memlock_limit = task.rlimits.borrow()[abi::RLIMIT_MEMLOCK][0];
                task.files.shm.shmctl(
                    &task.memory.borrow(),
                    a as i32,
                    b,
                    c,
                    &task.creds,
                    memlock_limit,
                )?
            }
            nr::SOCKETPAIR => {
                if a != 1 {
                    return Err(EAFNOSUPPORT);
                }
                let sock_type = b & 0xf;
                let flags = b & !0xf;
                if !matches!(sock_type, 1 | 2 | 5) || c != 0 {
                    return Err(EINVAL);
                }
                task.memory.borrow().check(d, 8, true)?;
                let pair = task.fds.socketpair(flags)?;
                task.memory
                    .borrow()
                    .write(d, pair.map(i32::to_le_bytes).as_flattened())?;
                0
            }
            nr::BRK => {
                let (result, detached) = {
                    let mut mem = task.memory.borrow_mut();
                    let res = mem.brk(a, task.creds.euid == 0);
                    let detached = mem.take_detached_shm();
                    (res, detached)
                };
                task.files.shm.release_ids(&detached, task.tgid);
                result
            }
            nr::MUNMAP => {
                let detached = {
                    let mut mem = task.memory.borrow_mut();
                    mem.munmap(a, b)?;
                    mem.take_detached_shm()
                };
                task.files.shm.release_ids(&detached, task.tgid);
                task.files.mappings.reap()?;
                0
            }
            nr::MREMAP => {
                let (result, detached) = {
                    let mut mem = task.memory.borrow_mut();
                    let res =
                        mem.mremap(&task.files.mappings, [a, b, c, d, e], task.creds.euid == 0);
                    let detached = mem.take_detached_shm();
                    (res, detached)
                };
                task.files.shm.release_ids(&detached, task.tgid);
                let _ = task.files.mappings.reap();
                result?
            }
            nr::FUTEX => return self.futex(task, args),
            nr::SET_ROBUST_LIST => {
                if b != size_of::<[usize; 3]>() {
                    return Err(EINVAL);
                }
                task.robust_list = a;
                0
            }
            nr::GET_ROBUST_LIST => {
                let tid = a as i32;
                if tid < 0 {
                    return Err(EINVAL);
                }
                let head = if tid == 0 || tid == task.pid as i32 {
                    task.robust_list
                } else {
                    self.live()
                        .find(|t| t.pid as i32 == tid)
                        .ok_or(ESRCH)?
                        .robust_list
                };
                let mem = task.memory.borrow();
                mem.check(b, size_of::<usize>(), true)?;
                mem.check(c, size_of::<usize>(), true)?;
                mem.write(c, &size_of::<[usize; 3]>().to_le_bytes())?;
                mem.write(b, &head.to_le_bytes())?;
                0
            }
            nr::CLONE => return self.fork(task, args),
            nr::EXECVE => {
                let mem = task.memory.borrow();
                let mut path = task.path((-100isize) as usize, &mem.string(a, 4096)?)?;
                let target_volume = if let Some(tgid) = path.proc_exe_tgid(task.tgid) {
                    let target = self.check_proc_ptrace_read(task, tgid)?;
                    path = TaskPath::absolute(target.exe_path.clone());
                    Some(target.volume())
                } else {
                    None
                };
                let mut budget = 0;
                let mut argv = mem.strings(b, &mut budget)?;
                let env = mem.strings(c, &mut budget)?;
                drop(mem);
                // Linux 5.18+ (CVE-2021-4034): 空 argv 补入一个空串使 argc == 1。
                if argv.is_empty() {
                    argv.push(Vec::new());
                }
                let mut program = self.with_proc_view(task, || {
                    load_program(
                        &volume,
                        (
                            target_volume.as_ref().unwrap_or(&volume),
                            path.base(),
                            &path.name,
                        ),
                        argv,
                        &env,
                        task.stack_limit.get()[0],
                        (&task.creds, task.no_new_privs),
                    )
                })?;
                program.memory.set_stack_limit(task.stack_limit.clone());
                program.memory.set_rlimits(task.rlimits.clone());
                program.memory.set_privileged(program.creds.euid == 0);
                self.end_peers(task.tgid);
                self.release_thread_words(task);
                task.pid = task.tgid;
                task.dead_threads.borrow_mut().leader_status = None;
                task.clear_posix_timers();
                task.robust_list = 0;
                if Rc::strong_count(&task.memory) == 1 {
                    task.files
                        .shm
                        .detach_all(&mut task.memory.borrow_mut(), task.tgid);
                }
                task.memory = Rc::new(RefCell::new(program.memory));
                let _ = task.files.mappings.reap();
                task.context = program.context;
                task.exe_path = program.exe_path;
                task.comm = program.comm;
                task.creds = program.creds;
                task.dumpable = program.dumpable;
                runtime::register_task(task);
                task.clear_tid = 0;
                task.did_exec = true;
                // Linux execve(2) 在替换映像并合并线程组时统一将进程退出信号重置为 SIGCHLD。
                task.exit_signal = super::SIGCHLD;
                let actions = task.signal_actions.borrow().clone();
                task.signal_actions = Rc::new(RefCell::new(actions));
                task.altstack = [0, 2, 0];
                task.signal_actions.borrow_mut().retain(|_, action| {
                    action.flags = 0;
                    action.mask = 0;
                    action.handler == 1
                });
                task.fds = task.fds.fork_copy();
                for key in task.fds.on_exec() {
                    task.files.locks.release_inode(task.tgid, key);
                }
                return Ok(Action::Exec);
            }
            nr::MMAP => {
                let file = if d & abi::MAP_ANONYMOUS == 0 {
                    let f = task.fds.get(e as u32 as usize)?;
                    if f.is_path_only() {
                        return Err(EBADF);
                    }
                    Some(f.node()?.clone())
                } else {
                    None
                };
                let (result, detached) = {
                    let mut mem = task.memory.borrow_mut();
                    let res = mem.mmap(
                        &task.files.mappings,
                        file.as_ref(),
                        args,
                        task.creds.euid == 0,
                    );
                    let detached = mem.take_detached_shm();
                    (res, detached)
                };
                task.files.shm.release_ids(&detached, task.tgid);
                // 即使其他 inode 的延迟写回失败，已经安装的映射仍需返回给调用者。
                let _ = task.files.mappings.reap();
                result?
            }
            nr::MSYNC => {
                if c & !7 != 0 || c & 5 == 5 {
                    return Err(EINVAL);
                }
                task.memory.borrow().sync_range(a, b, false)?;
                if c & 4 != 0 {
                    volume.vfs.sync_all().map_err(FsError::to_errno)?;
                }
                0
            }
            nr::FADVISE64 => {
                let file = task.fds.get(a)?;
                if file.is_path_only() {
                    return Err(EBADF);
                }
                let node = file.node().map_err(|_| ESPIPE)?;
                if node.kind() == NodeKind::Fifo {
                    return Err(ESPIPE);
                }
                if (c as i64) < 0 || d > 5 {
                    return Err(EINVAL);
                }
                0
            }
            nr::MEMFD_CREATE => {
                const MFD_CLOEXEC: usize = 1;
                const MFD_ALLOW_SEALING: usize = 2;
                if b & !(MFD_CLOEXEC | MFD_ALLOW_SEALING) != 0 {
                    return Err(EINVAL);
                }
                let _name = task
                    .memory
                    .borrow()
                    .string(a, 249)
                    .map_err(|e| if e == ENAMETOOLONG { EINVAL } else { e })?;
                static NEXT_MEMFD: core::sync::atomic::AtomicU64 =
                    core::sync::atomic::AtomicU64::new(1);
                let id = NEXT_MEMFD.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                let path = alloc::format!("/dev/shm/.memfd-{id}");
                let open_flags = 2 | 0x40 | 0x80 | if b & MFD_CLOEXEC != 0 { 0x80000 } else { 0 };
                let fd = task.fds.open_as(
                    &volume,
                    PathBase::Root,
                    &path,
                    open_flags,
                    0o777,
                    &FsCreds::root(),
                )?;
                let _ = volume.vfs.unlink(PathBase::Root, &path);
                if let Err(err) = task
                    .fds
                    .get(fd)
                    .and_then(|file| file.node().cloned())
                    .and_then(|node| {
                        node.init_owner(task.creds.euid, task.creds.egid)
                            .map_err(FsError::to_errno)
                    })
                {
                    let _ = task.fds.close(fd);
                    return Err(err);
                }
                fd
            }
            nr::SENDFILE => copy_between_fds(self, task, b, a, c, 0, d, FileCopy::Sendfile)?,
            nr::SPLICE => return handle_splice(self, task, a, b, c, d, e, args[5]),
            nr::TEE => return handle_tee(task, a, b, c, d),
            nr::VMSPLICE => return handle_vmsplice(task, a, b, c, d),
            nr::COPY_FILE_RANGE => {
                if args[5] != 0 {
                    return Err(EINVAL);
                }
                copy_between_fds(self, task, a, c, b, d, e, FileCopy::CopyFileRange)?
            }
            nr::MPROTECT => {
                task.memory.borrow_mut().protect(a, b, c)?;
                0
            }
            nr::MLOCK | nr::MLOCK2 => {
                let flags = if number == nr::MLOCK { 0 } else { c };
                task.memory
                    .borrow_mut()
                    .mlock_range(a, b, flags, task.creds.euid == 0)?;
                0
            }
            nr::MUNLOCK => {
                task.memory.borrow_mut().munlock_range(a, b)?;
                0
            }
            nr::MLOCKALL => {
                task.memory.borrow_mut().mlockall(a, task.creds.euid == 0)?;
                0
            }
            nr::MUNLOCKALL => {
                task.memory.borrow_mut().munlockall();
                0
            }
            nr::MINCORE => {
                task.memory.borrow().mincore(a, b, c)?;
                0
            }
            nr::MADVISE => {
                if !a.is_multiple_of(crate::mm::PAGE_SIZE) {
                    return Err(EINVAL);
                }
                if a.checked_add(b)
                    .is_none_or(|end| end > crate::mm::address::USER_END)
                {
                    return Err(EINVAL);
                }
                match c {
                    3 => task.memory.borrow().populate_anon(a, b)?,
                    4 => task.memory.borrow_mut().madvise_dontneed(a, b)?,
                    0..=2 | 8 | 9 | 12..=17 | 20..=25 => {
                        task.memory.borrow().check_mapped(a, b)?;
                    }
                    _ => return Err(EINVAL),
                }
                0
            }
            nr::WAIT4 => return self.wait4(task, args),
            nr::WAITID => return self.waitid(task, args),
            nr::GETRANDOM => {
                if c & !3 != 0 {
                    return Err(EINVAL);
                }
                let mut buffer = [0; 256];
                let n = b.min(buffer.len());
                let mem = task.memory.borrow();
                mem.check(a, n, true)?;
                if n != 0 && !super::runtime::random(&mut buffer[..n]) {
                    return Err(ENOSYS);
                }
                mem.write(a, &buffer[..n])?;
                n
            }
            nr::STATX => {
                // statx 的结果掩码可准确标记启动文件源已提供的字段。
                if d & 0x8000_0000 != 0 || c & 0x6000 == 0x6000 {
                    return Err(EINVAL);
                }
                let info = self.info_at(task, a, b, c & !0x6000)?;
                statx(task, e, info)?;
                0
            }
            _ => return Err(ENOSYS),
        };
        match number {
            nr::SETUID
            | nr::SETGID
            | nr::SETREUID
            | nr::SETREGID
            | nr::SETRESUID
            | nr::SETRESGID => {
                if old_ids != (task.creds.euid, task.creds.egid) {
                    task.dumpable = 0;
                    task.memory.borrow().set_privileged(task.creds.euid == 0);
                }
                runtime::refresh_task(task);
            }
            nr::SETGROUPS | nr::UNSHARE => runtime::refresh_task(task),
            nr::PRCTL if a == 15 => runtime::refresh_task(task),
            _ => {}
        }
        Ok(Action::Return(result))
    }

    fn info_at(&self, task: &Task, dirfd: usize, address: usize, flags: usize) -> Result<Metadata> {
        const NOFOLLOW: usize = 0x100;
        const EMPTY_PATH: usize = 0x1000;
        if flags & !(NOFOLLOW | 0x800 | EMPTY_PATH) != 0 {
            return Err(EINVAL);
        }
        let name = task.memory.borrow().string(address, 4096)?;
        if name.is_empty() && flags & EMPTY_PATH != 0 {
            return self.with_proc_view(task, || {
                if dirfd as i32 == -100 {
                    task.fs_context
                        .borrow()
                        .cwd
                        .stat()
                        .map_err(FsError::to_errno)
                } else {
                    task.fds.get(dirfd)?.metadata()
                }
            });
        }
        let path = task.path(dirfd, &name)?;
        let volume = task.volume();
        if let Some(tgid) = path.proc_exe_tgid(task.tgid) {
            let target = self.check_proc_ptrace_read(task, tgid)?;
            return if flags & NOFOLLOW != 0 {
                Ok(Metadata {
                    dev: 3,
                    ino: 0x40000 + target.tgid as u64,
                    kind: NodeKind::Symlink,
                    mode: 0o120777,
                    rdev: 0,
                    uid: target.creds.uid,
                    gid: target.creds.gid,
                    nlink: 1,
                    size: target.exe_path.len() as u64,
                    blocks: 0,
                    atime: 0,
                    mtime: 0,
                    ctime: 0,
                })
            } else {
                target
                    .volume()
                    .info_at_as(PathBase::Root, &target.exe_path, true, &task.fs_creds())
            };
        }
        match self.with_proc_view(task, || {
            volume.vfs.stat_as(
                path.base(),
                &path.name,
                flags & NOFOLLOW == 0,
                &task.fs_creds(),
            )
        }) {
            Ok(meta) => Ok(meta),
            Err(FsError::ExternalFd(pid, target_fd)) => {
                let target_tgid = match pid {
                    None => task.tgid,
                    Some(p) => usize::try_from(p).map_err(|_| ENOENT)?,
                };
                let target = self.check_proc_ptrace_read(task, target_tgid)?;
                target.fds.get(target_fd).map_err(|_| ENOENT)?.metadata()
            }
            Err(err) => Err(err.to_errno()),
        }
    }

    fn set_group(&mut self, task: &mut Task, pid: usize, pgid: usize) -> Result<()> {
        let pid = usize::try_from(pid as i32).map_err(|_| ESRCH)?;
        let pgid = usize::try_from(pgid as i32).map_err(|_| EINVAL)?;
        let pid = if pid == 0 { task.tgid } else { pid };
        let group = if pgid == 0 { pid } else { pgid };
        let exists = group == pid
            || group == task.group
            || self.live().any(|t| t.group == group)
            || self.zombies.iter().any(|z| z.group == group);
        if pid != task.tgid {
            if task.pid == pid || self.live().any(|t| t.pid == pid && t.tgid != pid) {
                return Err(EINVAL);
            }
            let (parent, did_exec) = self
                .live()
                .find(|t| t.tgid == pid)
                .map(|t| (t.parent, t.did_exec))
                .or_else(|| {
                    self.zombies
                        .iter()
                        .find(|z| z.pid == pid)
                        .map(|z| (z.parent, z.did_exec))
                })
                .ok_or(ESRCH)?;
            if parent != task.tgid {
                return Err(ESRCH);
            }
            if did_exec {
                return Err(EACCES);
            }
        }
        if pid == 1 || !exists {
            return Err(EPERM);
        }
        if task.tgid == pid {
            task.group = group;
        }
        for t in self
            .ready
            .iter_mut()
            .chain(self.blocked.iter_mut().map(|(t, _)| t))
        {
            if t.tgid == pid {
                t.group = group;
            }
        }
        for z in &mut self.zombies {
            if z.pid == pid {
                z.group = group;
            }
        }
        Ok(())
    }

    fn find_task<'a>(&'a self, current: &'a Task, pid: i32) -> Result<&'a Task> {
        if pid == 0 || pid == current.pid as i32 {
            return Ok(current);
        }
        self.live().find(|t| t.pid as i32 == pid).ok_or(ESRCH)
    }

    fn update_sched(
        &mut self,
        current: &mut Task,
        pid: i32,
        policy: i32,
        priority: i32,
        reset: bool,
        deadline_params: [u64; 3],
    ) {
        let slice = self.timer.slice();
        let update = |target: &mut Task| {
            target.sched_policy = policy;
            target.sched_priority = priority;
            target.sched_deadline_params = deadline_params;
            target.sched_reset_on_fork = reset;
            target.rr_ticks = slice;
        };
        if pid == 0 || pid == current.pid as i32 {
            update(current);
        } else if !self.ready.update_by_pid(pid as usize, update) {
            // 分派前已查过 PID，单核上目标仍在就绪或阻塞队列。
            let (target, _) = self
                .blocked
                .iter_mut()
                .find(|(task, _)| task.pid as i32 == pid)
                .expect("validated scheduling target");
            update(target);
        }
    }

    fn write_time(&self, task: &Task, address: usize, ticks: u64, unit: u64) -> Result<()> {
        let freq = self.timer.frequency;
        let mut data = [0u8; 16];
        data[..8].copy_from_slice(&(ticks / freq).to_le_bytes());
        let frac = (u128::from(ticks % freq) * u128::from(unit) / u128::from(freq)) as u64;
        data[8..].copy_from_slice(&frac.to_le_bytes());
        task.memory.borrow().write(address, &data)
    }
}

fn check_sched_priority(policy: i32, priority: i32) -> Result<()> {
    match policy {
        SCHED_NORMAL | SCHED_BATCH | SCHED_IDLE if priority == 0 => Ok(()),
        SCHED_FIFO | SCHED_RR if (1..=99).contains(&priority) => Ok(()),
        _ => Err(EINVAL),
    }
}

fn same_sched_owner(caller: &Task, target: &Task) -> bool {
    caller.creds.euid == target.creds.euid || caller.creds.euid == target.creds.uid
}

fn check_sched_permission(
    caller: &Task,
    target: &Task,
    policy: i32,
    priority: i32,
    reset: bool,
) -> Result<()> {
    if caller.creds.euid == 0 {
        return Ok(());
    }
    if !same_sched_owner(caller, target)
        || (target.sched_reset_on_fork && !reset)
        || (target.sched_policy == SCHED_IDLE && policy != SCHED_IDLE)
        || policy == SCHED_DEADLINE
    {
        return Err(EPERM);
    }
    if matches!(policy, SCHED_FIFO | SCHED_RR) {
        let rlim_rtprio = target.rlimits.borrow()[abi::RLIMIT_RTPRIO][0];
        check_rt_prio_limit(
            target.sched_policy,
            target.sched_priority,
            rlim_rtprio,
            policy,
            priority,
        )?;
    }
    Ok(())
}

fn read_iovecs(mem: &super::Memory, ptr: usize, count: usize) -> Result<Vec<(usize, usize)>> {
    if count > 1024 {
        return Err(EINVAL);
    }
    let mut vectors = Vec::new();
    vectors.try_reserve_exact(count).map_err(|_| ENOMEM)?;
    for idx in 0..count {
        let mut pair = [0u8; 16];
        let at = ptr.checked_add(idx * 16).ok_or(EFAULT)?;
        mem.read(at, &mut pair)?;
        let addr = usize::from_le_bytes(pair[..8].try_into().unwrap());
        let len = usize::from_le_bytes(pair[8..].try_into().unwrap());
        vectors.push((addr, len));
    }
    Ok(vectors)
}

fn fsize_limit(task: &Task) -> u64 {
    task.rlimits.borrow()[abi::RLIMIT_FSIZE][0] as u64
}

fn fsize_exceeded(task: &mut Task) -> isize {
    let _ = task.queue_thread_signal(super::signal::Info::kernel(abi::SIGXFSZ));
    FsError::FileTooLarge.to_errno()
}

fn clamp_fsize_write(task: &mut Task, start_offset: u64, total_len: usize) -> Result<usize> {
    let limit = fsize_limit(task);
    if total_len == 0 || limit == u64::MAX {
        return Ok(total_len);
    }
    if start_offset >= limit {
        return Err(fsize_exceeded(task));
    }
    Ok(total_len.min((limit - start_offset) as usize))
}

fn check_fsize_truncate(
    task: &mut Task,
    node: &crate::fs::OpenFileDescription,
    size: u64,
) -> Result<()> {
    if node.kind() == NodeKind::RegularFile
        && node.writable()
        && size > fsize_limit(task)
        && size > node.stat().map_err(FsError::to_errno)?.size
    {
        return Err(fsize_exceeded(task));
    }
    Ok(())
}

fn write_offset(file: &OpenFile, node: &crate::fs::OpenFileDescription) -> Result<u64> {
    if file.flags() & 0x400 != 0 {
        Ok(node.stat().map_err(FsError::to_errno)?.size)
    } else {
        Ok(node.offset())
    }
}

fn pio(
    scheduler: &Scheduler,
    task: &mut Task,
    file: &Rc<OpenFile>,
    vectors: &[(usize, usize)],
    mut offset: u64,
    write: bool,
) -> Result<Action> {
    if file.is_eventfd() && ((write && !file.can_write()) || (!write && !file.can_read())) {
        return Err(EBADF);
    }
    if file.is_anon_fd() {
        return Err(ESPIPE);
    }
    if write && !file.can_write() || !write && !file.can_read() {
        return Err(EBADF);
    }
    let node = file.node().map_err(|_| ESPIPE)?;
    if node.kind() == NodeKind::Directory {
        return Err(EISDIR);
    }
    let mapped_file = node.kind() == NodeKind::RegularFile;
    if !matches!(
        node.kind(),
        NodeKind::RegularFile | NodeKind::BlockDevice | NodeKind::CharDevice
    ) || node.console_io().is_some()
    {
        return Err(ESPIPE);
    }
    let len = vectors.iter().try_fold(0usize, |n, &(_, size)| {
        n.checked_add(size)
            .filter(|v| *v <= isize::MAX as usize)
            .ok_or(EINVAL)
    })?;
    if write && mapped_file && file.flags() & 0x400 != 0 {
        offset = node.stat().map_err(FsError::to_errno)?.size;
    }
    let max_len = if write && mapped_file {
        clamp_fsize_write(task, offset, len)?
    } else {
        len
    };
    let mut buf = io_buffer(max_len.min(PIPE_BUF))?;
    let mut done = 0usize;
    let mem = task.memory.borrow();
    for &(base, size) in vectors {
        let mut pos = 0usize;
        while pos < size && done < max_len {
            let n = (size - pos).min(buf.len()).min(max_len - done);
            let op = (|| {
                let at = base.checked_add(pos).ok_or(EFAULT)?;
                if write {
                    mem.read(at, &mut buf[..n])?;
                    let got = node
                        .write_at(offset, &buf[..n])
                        .map_err(FsError::to_errno)?;
                    if mapped_file {
                        task.files.mappings.wrote(node, offset, &buf[..got]);
                    }
                    Ok(got)
                } else {
                    mem.check(at, n, true)?;
                    let got = scheduler.with_proc_view(task, || {
                        node.read_at(offset, &mut buf[..n])
                            .map_err(FsError::to_errno)
                    })?;
                    if mapped_file {
                        task.files
                            .mappings
                            .overlay_read(node, offset, &mut buf[..got]);
                    }
                    mem.write(at, &buf[..got])?;
                    Ok(got)
                }
            })();
            let got = match op {
                Ok(n) => n,
                Err(_) if done > 0 => return Ok(Action::Return(done)),
                Err(e) => return Err(e),
            };
            if write && done == 0 && got != 0 {
                node.clear_suid_sgid_if_unprivileged(&task.fs_creds())
                    .map_err(FsError::to_errno)?;
            }
            done += got;
            offset = offset.saturating_add(got as u64);
            if got < n {
                return Ok(Action::Return(done));
            }
            pos += got;
        }
    }
    Ok(Action::Return(done))
}

fn io(
    scheduler: &Scheduler,
    task: &mut Task,
    fd: usize,
    vectors: Cow<'_, [(usize, usize)]>,
    write: bool,
    vectored: bool,
    frequency: u64,
) -> Result<Action> {
    let file = task.fds.get(fd)?;
    let len = vectors.iter().try_fold(0usize, |n, &(_, size)| {
        n.checked_add(size)
            .filter(|v| *v <= isize::MAX as usize)
            .ok_or(EINVAL)
    })?;
    // 终端读停在当前输入或行尾；普通文件和可连续传输的设备分块处理整个 iovec。
    if let Ok(node) = file.node()
        && matches!(node.kind(), NodeKind::RegularFile | NodeKind::CharDevice)
        && (write || node.console_io().is_none())
    {
        let mapped_file = node.kind() == NodeKind::RegularFile;
        if write && !node.writable() || !write && !node.readable() {
            return Err(EBADF);
        }
        let max_len = if write && mapped_file && len != 0 {
            clamp_fsize_write(task, write_offset(&file, node)?, len)?
        } else {
            len
        };
        let mut buf = io_buffer(max_len.min(PIPE_BUF))?;
        let mut done = 0;
        let mem = task.memory.borrow();
        for &(base, size) in vectors.iter() {
            let mut pos = 0;
            while pos < size && done < max_len {
                let n = (size - pos).min(buf.len()).min(max_len - done);
                let op = (|| {
                    let at = base.checked_add(pos).ok_or(EFAULT)?;
                    if write {
                        mem.read(at, &mut buf[..n])?;
                        let got = file.write(&buf[..n])?;
                        if mapped_file {
                            task.files.mappings.wrote(
                                node,
                                node.offset() - got as u64,
                                &buf[..got],
                            );
                        }
                        Ok(got)
                    } else {
                        mem.check(at, n, true)?;
                        let offset = node.offset();
                        let got = scheduler.with_proc_view(task, || file.read(&mut buf[..n]))?;
                        if mapped_file {
                            task.files
                                .mappings
                                .overlay_read(node, offset, &mut buf[..got]);
                        }
                        mem.write(at, &buf[..got])?;
                        Ok(got)
                    }
                })();
                let got = match op {
                    Ok(n) => n,
                    Err(_) if done > 0 => return Ok(Action::Return(done)),
                    Err(e) => return Err(e),
                };
                if write && done == 0 && got != 0 {
                    node.clear_suid_sgid_if_unprivileged(&task.fs_creds())
                        .map_err(FsError::to_errno)?;
                }
                done += got;
                if got < n {
                    return Ok(Action::Return(done));
                }
                pos += got;
            }
        }
        return Ok(Action::Return(done));
    }
    if write && file.pipe_space().is_some() {
        let op = PipeWrite {
            file: file.clone(),
            vectors: vectors.into_owned(),
            index: 0,
            offset: 0,
            total: len,
            written: 0,
        };
        return Pending::Write(op).start(task, frequency);
    }
    if file.is_eventfd() || file.is_timerfd() {
        if file.is_eventfd() && ((write && !file.can_write()) || (!write && !file.can_read())) {
            return Err(EBADF);
        }
        if write {
            if file.is_timerfd() {
                return Err(EINVAL);
            }
            let op = EventFdWrite {
                file: file.clone(),
                vectors: vectors.into_owned(),
                vectored,
                index: 0,
                written: 0,
            };
            return Pending::EventFdWrite(op).start(task, frequency);
        }
        let op = FdRead {
            file: file.clone(),
            vectors: vectors.into_owned(),
            total: len,
            vectored,
            progress: 0,
        };
        return Pending::FdRead(op).start(task, frequency);
    }
    file.check_io_request(write, len)?;
    let mem = task.memory.borrow();
    let cap = file.pipe_read_len().unwrap_or(PIPE_BUF).min(len);
    let mut buf = io_buffer(cap)?;
    let mut filled = 0;
    for &(addr, size) in vectors.iter() {
        let n = size.min(cap - filled);
        if write {
            mem.read(addr, &mut buf[filled..filled + n])?;
        } else {
            mem.check(addr, n, true)?;
        }
        filled += n;
        if filled == cap {
            break;
        }
    }
    if !write && len != 0 && !file.read_ready() {
        return if file.flags() & NONBLOCK != 0 {
            Err(EAGAIN)
        } else {
            Ok(Action::Block(Wait::Read(fd)))
        };
    }
    let n = if write {
        file.write(&buf[..filled])?
    } else {
        let n = file.read(&mut buf[..filled])?;
        let mut copied = 0;
        for &(addr, size) in vectors.iter() {
            if copied == n {
                break;
            }
            let count = size.min(n - copied);
            mem.write(addr, &buf[copied..copied + count])?;
            copied += count;
        }
        n
    };
    Ok(Action::Return(n))
}

/// eventfd / timerfd 阻塞读：直接持有 `Rc<OpenFile>`，免疫阻塞期间其他线程 `close`/`dup2` 替换 fd 号。
/// 对齐 Linux 6.18 `eventfd_read` / `timerfd_read_iter`：按总长度校验，一次调用最多取一次 8 字节计数；
/// 确认就绪后先消费计数再复制到用户缓冲，目标无效返回 `EFAULT` 时计数已消耗。
pub(super) struct FdRead {
    file: Rc<OpenFile>,
    vectors: Vec<(usize, usize)>,
    total: usize,
    vectored: bool,
    progress: usize,
}

impl FdRead {
    pub(super) fn progress(&self) -> usize {
        self.progress
    }

    pub(super) fn external_wakeup(&self) -> bool {
        self.file.has_external_wakeup()
    }

    pub(super) fn deadline(&self) -> Option<u64> {
        self.file.timer_deadline_ticks()
    }

    pub(super) fn advance(&mut self, task: &mut Task) -> Result<Option<usize>> {
        let nonblocking = self.file.flags() & NONBLOCK != 0;
        if self.vectored && self.total == 0 {
            return Ok(Some(0));
        }
        if self.total < 8 {
            return Err(EINVAL);
        }
        if !self.file.read_ready() {
            return if nonblocking { Err(EAGAIN) } else { Ok(None) };
        }
        let mut raw = [0u8; 8];
        let n = match self.file.read(&mut raw) {
            Ok(n) => n,
            Err(EAGAIN) => return if nonblocking { Err(EAGAIN) } else { Ok(None) },
            Err(e) => return Err(e),
        };
        self.progress += n;
        let mem = task.memory.borrow();
        let is_timerfd = self.file.is_timerfd();
        let mut copied = 0usize;
        for &(addr, size) in &self.vectors {
            if copied == n {
                break;
            }
            let count = size.min(n - copied);
            let mut off = 0usize;
            while off < count {
                let Some(cur_addr) = addr.checked_add(off) else {
                    return if is_timerfd && copied > 0 {
                        Ok(Some(copied))
                    } else {
                        Err(EFAULT)
                    };
                };
                // 按页边界切分：timerfd 在分段或单段跨页中途失败时返回实际已复制字节数，
                // eventfd 则要求完整 8 字节否则返回 EFAULT（两者计数均已消费）。
                let page_rem = crate::mm::PAGE_SIZE - (cur_addr & (crate::mm::PAGE_SIZE - 1));
                let chunk = (count - off).min(page_rem);
                if let Err(e) = mem.write(cur_addr, &raw[copied..copied + chunk]) {
                    return if is_timerfd && copied > 0 {
                        Ok(Some(copied))
                    } else {
                        Err(e)
                    };
                }
                copied += chunk;
                off += chunk;
            }
        }
        Ok(Some(copied))
    }
}

/// eventfd 逐段 8 字节写入（对齐 Linux `do_loop_readv_writev` + `eventfd_write`），
/// 阻塞时持有 `Rc<OpenFile>` 与 iovec 进度，唤醒后从断点继续提交。
pub(super) struct EventFdWrite {
    file: Rc<OpenFile>,
    vectors: Vec<(usize, usize)>,
    vectored: bool,
    index: usize,
    written: usize,
}

impl EventFdWrite {
    pub(super) fn written(&self) -> usize {
        self.written
    }

    pub(super) fn advance(&mut self, task: &mut Task) -> Result<Option<usize>> {
        let nonblocking = self.file.flags() & NONBLOCK != 0;
        let mem = task.memory.borrow();
        while self.index < self.vectors.len() {
            let (addr, size) = self.vectors[self.index];
            if self.vectored && size == 0 {
                self.index += 1;
                continue;
            }
            if size != 8 {
                return if self.written > 0 {
                    Ok(Some(self.written))
                } else {
                    Err(EINVAL)
                };
            }
            let mut raw = [0u8; 8];
            if let Err(e) = mem.read(addr, &mut raw) {
                return if self.written > 0 {
                    Ok(Some(self.written))
                } else {
                    Err(e)
                };
            }
            match self.file.write(&raw) {
                Ok(n) => {
                    self.written += n;
                    self.index += 1;
                }
                Err(EAGAIN) => {
                    return if nonblocking {
                        if self.written > 0 {
                            Ok(Some(self.written))
                        } else {
                            Err(EAGAIN)
                        }
                    } else {
                        Ok(None)
                    };
                }
                Err(e) => {
                    return if self.written > 0 {
                        Ok(Some(self.written))
                    } else {
                        Err(e)
                    };
                }
            }
        }
        Ok(Some(self.written))
    }
}

/// 大写入在内核中保留原始 iovec 和游标。唤醒后只提交尚未写入的字节。
pub(super) struct PipeWrite {
    file: Rc<OpenFile>,
    vectors: Vec<(usize, usize)>,
    index: usize,
    offset: usize,
    total: usize,
    written: usize,
}

/// 解析 `sockaddr_in` / `sockaddr_in6`：family 小端，端口和地址都是网络字节序。
fn sockaddr(mem: &Memory, addr: usize, len: usize) -> Result<(crate::net::IpAddress, u16)> {
    if addr == 0 || len < 2 {
        return Err(EINVAL);
    }
    let mut family = [0u8; 2];
    mem.read(addr, &mut family)?;
    match u16::from_le_bytes(family) {
        2 => {
            if len < 16 {
                return Err(EINVAL);
            }
            let mut buf = [0u8; 16];
            mem.read(addr, &mut buf)?;
            let port = u16::from_be_bytes([buf[2], buf[3]]);
            Ok((
                crate::net::IpAddress::v4(buf[4], buf[5], buf[6], buf[7]),
                port,
            ))
        }
        10 => {
            if len < 28 {
                return Err(EINVAL);
            }
            let mut buf = [0u8; 28];
            mem.read(addr, &mut buf)?;
            let port = u16::from_be_bytes([buf[2], buf[3]]);
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&buf[8..24]);
            let address = crate::net::IpAddress::v6(
                u16::from_be_bytes([octets[0], octets[1]]),
                u16::from_be_bytes([octets[2], octets[3]]),
                u16::from_be_bytes([octets[4], octets[5]]),
                u16::from_be_bytes([octets[6], octets[7]]),
                u16::from_be_bytes([octets[8], octets[9]]),
                u16::from_be_bytes([octets[10], octets[11]]),
                u16::from_be_bytes([octets[12], octets[13]]),
                u16::from_be_bytes([octets[14], octets[15]]),
            );
            Ok((address, port))
        }
        _ => Err(EAFNOSUPPORT),
    }
}

/// 读用户传进来的 `socklen_t *addrlen`。0 指针或长度不足都按 0 处理。
fn read_addrlen(mem: &Memory, addr: usize) -> Result<usize> {
    if addr == 0 {
        return Ok(0);
    }
    let mut buf = [0u8; 4];
    mem.read(addr, &mut buf)?;
    Ok(u32::from_le_bytes(buf) as usize)
}

/// 写回 `sockaddr_in`。只写用户缓冲区容得下的部分，不能越过 `len`。
fn write_sockaddr(
    mem: &Memory,
    addr: usize,
    len: usize,
    address: crate::net::IpAddress,
    port: u16,
) -> Result<()> {
    if addr == 0 || len == 0 {
        return Ok(());
    }
    match address {
        crate::net::IpAddress::Ipv4(v4) => {
            let mut buf = [0u8; 16];
            buf[..2].copy_from_slice(&2u16.to_le_bytes());
            buf[2..4].copy_from_slice(&port.to_be_bytes());
            buf[4..8].copy_from_slice(&v4.octets());
            mem.write(addr, &buf[..len.min(16)])
        }
        crate::net::IpAddress::Ipv6(v6) => {
            let mut buf = [0u8; 28];
            buf[..2].copy_from_slice(&10u16.to_le_bytes());
            buf[2..4].copy_from_slice(&port.to_be_bytes());
            buf[8..24].copy_from_slice(&v6.octets());
            mem.write(addr, &buf[..len.min(28)])
        }
    }
}

fn write_addrlen(mem: &Memory, addr: usize, len: u32) -> Result<()> {
    if addr == 0 {
        return Ok(());
    }
    mem.write(addr, &len.to_le_bytes())
}

fn io_buffer(len: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| ENOMEM)?;
    buf.resize(len, 0);
    Ok(buf)
}

impl PipeWrite {
    pub(super) fn written(&self) -> usize {
        self.written
    }
    pub(super) fn advance(&mut self, task: &mut Task) -> Result<Option<usize>> {
        if self.total == 0 {
            return Ok(Some(0));
        }
        let space = match self.file.pipe_space().expect("pipe writer") {
            Ok(n) => n,
            Err(e) => {
                task.queue_thread_signal(super::signal::Info::kernel(super::SIGPIPE as usize))?;
                return self.partial_or_error(e);
            }
        };
        let nonblocking = self.file.flags() & NONBLOCK != 0;
        let atomic = self.total <= PIPE_BUF;
        if space == 0 || (atomic && space < self.total) {
            return if nonblocking {
                self.partial_or_error(EAGAIN)
            } else {
                Ok(None)
            };
        }
        let limit = space.min(self.total - self.written);
        let mut buf = match io_buffer(limit) {
            Ok(buf) => buf,
            Err(e) => return self.partial_or_error(e),
        };
        let mut n = 0;
        let mem = task.memory.borrow();
        // 按页取数：后续页故障时，大写入可报告已提交前缀，小写入仍整体提交。
        while n < limit {
            let (base, len) = self.vectors[self.index];
            if self.offset == len {
                self.index += 1;
                self.offset = 0;
                continue;
            }
            let copied = base
                .checked_add(self.offset)
                .ok_or(EFAULT)
                .and_then(|addr| {
                    let size = (len - self.offset)
                        .min(limit - n)
                        .min(crate::mm::PAGE_SIZE - addr % crate::mm::PAGE_SIZE);
                    mem.read(addr, &mut buf[n..n + size])?;
                    Ok(size)
                });
            match copied {
                Ok(size) => {
                    n += size;
                    self.offset += size;
                }
                Err(e) => {
                    if !atomic && n != 0 {
                        self.written += self.file.write(&buf[..n])?;
                    }
                    return self.partial_or_error(e);
                }
            }
        }
        self.written += self.file.write(&buf[..n])?;
        Ok((nonblocking || self.written == self.total).then_some(self.written))
    }
    fn partial_or_error(&self, err: isize) -> Result<Option<usize>> {
        if self.written == 0 {
            Err(err)
        } else {
            Ok(Some(self.written))
        }
    }
}

fn set_file_times(
    scheduler: &Scheduler,
    task: &Task,
    dirfd: usize,
    path_ptr: usize,
    time_ptr: usize,
    flags: usize,
) -> Result<()> {
    let volume = task.volume();
    use crate::fs::FileTime;
    const NOFOLLOW: usize = 0x100;
    const EMPTY_PATH: usize = 0x1000;
    if flags & !(NOFOLLOW | EMPTY_PATH) != 0 {
        return Err(EINVAL);
    }
    let mem = task.memory.borrow();
    let mut times = [FileTime::Now; 2];
    if time_ptr != 0 {
        let mut raw = [[0u8; 16]; 2];
        mem.read(time_ptr, raw.as_flattened_mut())?;
        for (t, pair) in times.iter_mut().zip(raw) {
            let sec = i64::from_le_bytes(pair[..8].try_into().unwrap());
            *t = match i64::from_le_bytes(pair[8..].try_into().unwrap()) {
                0x3fffffff => FileTime::Now,
                0x3ffffffe => FileTime::Omit,
                0..=999_999_999 => FileTime::Set(sec),
                _ => return Err(EINVAL),
            };
        }
        if times == [FileTime::Omit; 2] {
            return Ok(());
        }
    }
    if path_ptr == 0 {
        if dirfd as i32 == -100 {
            return Err(EFAULT);
        }
        if flags != 0 {
            return Err(EINVAL);
        }
        return task
            .fds
            .get(dirfd)?
            .node()?
            .set_times_as(times, &task.fs_creds())
            .map_err(FsError::to_errno);
    }
    let path = mem.string(path_ptr, 4096)?;
    if path.is_empty() && flags & EMPTY_PATH != 0 {
        let node = if dirfd as i32 == -100 {
            task.fs_context.borrow().cwd.clone()
        } else {
            task.fds.get(dirfd)?.node()?.clone()
        };
        return node
            .set_times_as(times, &task.fs_creds())
            .map_err(FsError::to_errno);
    }
    let path = task.path(dirfd, &path)?;
    match scheduler.with_proc_view(task, || {
        volume.vfs.set_times_as(
            path.base(),
            &path.name,
            flags & NOFOLLOW == 0,
            times,
            &task.fs_creds(),
        )
    }) {
        Ok(()) => Ok(()),
        Err(FsError::ExternalFd(pid, target_fd)) => {
            scheduler.resolve_external_fd(task, pid, target_fd)?;
            Err(ENODEV)
        }
        Err(err) => Err(err.to_errno()),
    }
}

fn syslog(task: &Task, action: i32, buf: usize, len: i32) -> Result<Action> {
    // 当前采用基于 euid 的简化凭据检查（对齐 dmesg_restrict=0，未实现 CAP_SYSLOG/LSM）。
    if task.creds.euid != 0 && !matches!(action, SYSLOG_ACTION_READ_ALL | SYSLOG_ACTION_SIZE_BUFFER)
    {
        return Err(EPERM);
    }
    let result = match action {
        SYSLOG_ACTION_CLOSE | SYSLOG_ACTION_OPEN => 0,
        SYSLOG_ACTION_READ..=SYSLOG_ACTION_READ_CLEAR => {
            if buf == 0 || len < 0 {
                return Err(EINVAL);
            }
            if len == 0 {
                return Ok(Action::Return(0));
            }
            let len = len as usize;
            let n = read_syslog(task, buf, len, action)?;
            if action == SYSLOG_ACTION_READ && n == 0 {
                // S 态全程关本核中断（SIE=0），入队 blocked 后外层循环首步即调用 wake(None)，无丢唤醒窗口。
                return Ok(Action::Block(Wait::SyslogRead(buf, len)));
            }
            n
        }
        SYSLOG_ACTION_CLEAR => {
            klog::clear();
            0
        }
        SYSLOG_ACTION_CONSOLE_OFF => {
            klog::console_off();
            0
        }
        SYSLOG_ACTION_CONSOLE_ON => {
            klog::console_on();
            0
        }
        SYSLOG_ACTION_CONSOLE_LEVEL => {
            if !(1..=8).contains(&len) {
                return Err(EINVAL);
            }
            klog::set_console_level(len as u8);
            0
        }
        SYSLOG_ACTION_SIZE_UNREAD => klog::size_unread(),
        SYSLOG_ACTION_SIZE_BUFFER => klog::LOG_BUF_LEN,
        _ => return Err(EINVAL),
    };
    Ok(Action::Return(result))
}

pub(super) fn read_syslog(task: &Task, buf: usize, len: usize, action: i32) -> Result<usize> {
    let memory = task.memory.borrow();
    // 持有 memory 借用并先完成按需扩栈/COW 物化与可写校验，以及临时缓冲分配；
    // 确保 EFAULT / ENOMEM 均在触碰 read_seq 或 clear_seq 游标之前返回。
    memory.check(buf, len, true)?;
    let consume = action == SYSLOG_ACTION_READ;
    if consume && klog::size_unread() == 0 {
        return Ok(0);
    }
    let cap = len.min(klog::LOG_BUF_LEN);
    let mut tmp = Vec::new();
    tmp.try_reserve_exact(cap).map_err(|_| ENOMEM)?;
    tmp.resize(cap, 0);
    let n = if consume {
        klog::read_consume(&mut tmp)
    } else {
        klog::read_all(&mut tmp, action == SYSLOG_ACTION_READ_CLEAR)
    };
    if n > 0 {
        memory.write(buf, &tmp[..n])?;
    }
    Ok(n)
}

fn time_pair(task: &Task, address: usize, seconds: u64, fraction: u64) -> Result<()> {
    let mut data = [0; 16];
    data[..8].copy_from_slice(&seconds.to_le_bytes());
    data[8..].copy_from_slice(&fraction.to_le_bytes());
    task.memory.borrow().write(address, &data)
}

fn stat(task: &Task, address: usize, m: &Metadata) -> Result<()> {
    task.memory
        .borrow()
        .write(address, &crate::fs::stat_bytes(m))
}

fn statx(task: &Task, address: usize, m: Metadata) -> Result<()> {
    task.memory
        .borrow()
        .write(address, &crate::fs::statx_bytes(&m))
}

fn getdents(task: &Task, fd: usize, address: usize, count: usize) -> Result<usize> {
    let fd = task.fds.get(fd)?;
    if fd.is_path_only() {
        return Err(EBADF);
    }
    let open = fd.node().map_err(|_| ENOTDIR)?;
    let entries = open
        .read_dir_in(&task.mount_ns)
        .map_err(FsError::to_errno)?;
    let start = usize::try_from(open.offset()).map_err(|_| EINVAL)?;
    let mut written = 0;
    let mem = task.memory.borrow();
    for (index, entry) in entries.iter().enumerate().skip(start) {
        // linux_dirent64 头长 19，名字含 NUL，整个记录按 8 字节对齐。
        let len = (20 + entry.name.len()).next_multiple_of(8);
        if len > count - written {
            return if written == 0 {
                Err(EINVAL)
            } else {
                Ok(written)
            };
        }
        let mut bytes = io_buffer(len)?;
        bytes[..8].copy_from_slice(&entry.ino.to_le_bytes());
        bytes[8..16].copy_from_slice(&((index + 1) as u64).to_le_bytes());
        bytes[16..18].copy_from_slice(&(len as u16).to_le_bytes());
        bytes[18] = match entry.kind {
            NodeKind::Fifo => 1,
            NodeKind::CharDevice => 2,
            NodeKind::Directory => 4,
            NodeKind::BlockDevice => 6,
            NodeKind::RegularFile => 8,
            NodeKind::Symlink => 10,
            NodeKind::Socket => 12,
        };
        bytes[19..19 + entry.name.len()].copy_from_slice(entry.name.as_bytes());
        if let Err(e) = address
            .checked_add(written)
            .ok_or(EFAULT)
            .and_then(|at| mem.write(at, &bytes))
        {
            return if written == 0 { Err(e) } else { Ok(written) };
        }
        open.seek(SeekFrom::Start((index + 1) as u64))
            .map_err(FsError::to_errno)?;
        written += len;
    }
    Ok(written)
}

fn signal_action(
    task: &mut Task,
    signal: usize,
    new: usize,
    old: usize,
    size: usize,
) -> Result<()> {
    if !(1..=64).contains(&signal) || size != 8 {
        return Err(EINVAL);
    }
    let mem = task.memory.borrow();
    let previous = task.signal_action(signal);
    let update = if new == 0 {
        None
    } else {
        if matches!(signal, abi::SIGKILL | abi::SIGSTOP) {
            return Err(EINVAL);
        }
        let mut data = [0; 24];
        mem.read(new, &mut data)?;
        let mut action = hal::UserSignalAction::decode(data);
        // 部分 libc 会把 32 位 sa_flags 符号扩展。RV64 不使用用户提供的 restorer。
        action.flags &= u32::MAX as usize;
        action.flags &= abi::SUPPORTED_SA_FLAGS;
        action.mask &= !abi::UNMASKABLE_SIGNALS; // SIGKILL / SIGSTOP
        Some(action)
    };
    if old != 0 {
        let bytes = previous.encode();
        mem.check(old, bytes.len(), true)?;
        mem.write(old, &bytes)?;
    }
    drop(mem);
    if let Some(action) = update {
        if action == hal::UserSignalAction::default() {
            task.signal_actions.borrow_mut().remove(&signal);
        } else {
            task.signal_actions.borrow_mut().insert(signal, action);
        }
        if task.ignores(signal) {
            task.discard_signal(signal);
        }
    }
    Ok(())
}

fn mount_fs(
    task: &Task,
    source_ptr: usize,
    target_ptr: usize,
    fstype_ptr: usize,
    flags: usize,
    data_ptr: usize,
) -> Result<()> {
    const MS_RDONLY: usize = 1;
    const MS_NOSUID: usize = 2;
    const MS_REMOUNT: usize = 0x20;
    const MS_BIND: usize = 0x1000;
    const MS_REC: usize = 0x4000;
    const MS_SILENT: usize = 0x8000;
    const MS_PRIVATE: usize = 1 << 18;
    const MS_MGC_MSK: usize = 0xffff_0000;
    const MS_MGC_VAL: usize = 0xc0ed_0000;
    let flags = if (flags & MS_MGC_MSK) == MS_MGC_VAL {
        flags & !MS_MGC_MSK
    } else {
        flags
    };
    const REMOUNT_BIND: usize = MS_REMOUNT | MS_BIND;
    let operation = if flags & MS_PRIVATE != 0 {
        MS_PRIVATE
    } else if flags & MS_REMOUNT != 0 {
        flags & REMOUNT_BIND
    } else {
        flags & MS_BIND
    };
    let allowed = match operation {
        MS_PRIVATE => MS_PRIVATE | MS_REC | MS_SILENT,
        0 => MS_RDONLY | MS_NOSUID | MS_SILENT,
        _ => operation | MS_RDONLY | MS_NOSUID | MS_REC | MS_SILENT,
    };
    if flags & !allowed != 0 {
        return Err(EINVAL);
    }
    if target_ptr == 0 {
        return Err(EFAULT);
    }
    let target_raw = task.memory.borrow().string(target_ptr, 4096)?;
    if target_raw.is_empty() {
        return Err(ENOENT);
    }

    let vfs = task.vfs();
    let creds = task.fs_creds();
    let want_ro = flags & MS_RDONLY != 0;
    let nosuid = flags & MS_NOSUID != 0;
    if operation != 0 {
        if task.creds.euid != 0 {
            return Err(EPERM);
        }
        let target = task.path(-100isize as usize, &target_raw)?;
        return match operation {
            MS_PRIVATE => vfs.check_private_mount_as(target.base(), &target.name, &creds),
            MS_BIND => {
                if source_ptr == 0 {
                    return Err(EINVAL);
                }
                let source = task.memory.borrow().string(source_ptr, 4096)?;
                if source.is_empty() {
                    return Err(EINVAL);
                }
                let source = task.path(-100isize as usize, &source)?;
                // 两条路径相对时都从同一个 cwd 开始。
                let base = if target.dir.is_some() {
                    target.base()
                } else {
                    source.base()
                };
                vfs.bind_mount_as(
                    base,
                    &source.name,
                    &target.name,
                    flags & MS_REC != 0,
                    &creds,
                )
            }
            MS_REMOUNT => {
                vfs.remount_mount_as(target.base(), &target.name, want_ro, nosuid, &creds)
            }
            _ => vfs.remount_mount_flags_with_nosuid_as(
                target.base(),
                &target.name,
                want_ro,
                nosuid,
                &creds,
            ),
        }
        .map_err(FsError::to_errno);
    }

    if source_ptr == 0 || fstype_ptr == 0 {
        return Err(EINVAL);
    }
    let (source_raw, fstype, data) = {
        let mem = task.memory.borrow();
        let fstype = mem.string(fstype_ptr, 256)?;
        let source = mem.string(source_ptr, 4096)?;
        let data = if data_ptr == 0 {
            alloc::string::String::new()
        } else {
            mem.string(data_ptr, 4096)
                .map_err(|err| if err == ENAMETOOLONG { EINVAL } else { err })?
        };
        (source, fstype, data)
    };
    if task.creds.euid != 0 {
        return Err(EPERM);
    }
    if !matches!(
        fstype.as_str(),
        "vfat" | "fat32" | "msdos" | "ext4" | "tmpfs"
    ) {
        return Err(ENODEV);
    }
    if fstype != "tmpfs" && source_raw.is_empty() {
        return Err(ENOENT);
    }
    let target = task.path(-100isize as usize, &target_raw)?;
    let clock = vfs.clock();
    if fstype == "tmpfs" {
        static NEXT_TMPFS_DEV: core::sync::atomic::AtomicU64 =
            core::sync::atomic::AtomicU64::new(20);
        let dev = NEXT_TMPFS_DEV.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return vfs.mount_existing_with_flags_as(
            target.base(),
            &target.name,
            None,
            want_ro,
            nosuid,
            || Ok(Arc::new(TmpFs::with_clock(dev, clock))),
            &creds,
        );
    }
    let source = task.path(-100isize as usize, &source_raw)?;
    let blk = vfs
        .open_block_device_as(source.base(), &source.name, &creds)
        .map_err(FsError::to_errno)?;
    if !want_ro && blk.read_only() {
        return Err(EROFS);
    }
    let ro = want_ro || blk.read_only();
    let dev_key = Arc::as_ptr(&blk) as *const () as usize;

    let mount_err = |err: FsError| match err {
        FsError::Corrupted | FsError::InvalidInput | FsError::Unsupported => EINVAL,
        other => other.to_errno(),
    };
    vfs.mount_existing_with_flags_as(
        target.base(),
        &target.name,
        Some(dev_key),
        want_ro,
        nosuid,
        || match fstype.as_str() {
            "vfat" | "fat32" | "msdos" => {
                let dir_mask = data
                    .split(',')
                    .filter_map(|option| option.strip_prefix("dmask="))
                    .next_back()
                    .map(|value| {
                        u16::from_str_radix(value, 8)
                            .ok()
                            .filter(|&mask| mask <= 0o777)
                            .ok_or(EINVAL)
                    })
                    .transpose()?;
                let fat =
                    Fat32Fs::mount_with_clock(ArcBlockDevice(blk), clock, ro).map_err(mount_err)?;
                let fs = match dir_mask {
                    Some(mask) => Fat32Filesystem::with_dir_mask(fat, mask),
                    None => Fat32Filesystem::new(fat),
                };
                Ok(Arc::new(fs))
            }
            "ext4" => {
                let ext4 =
                    Ext4Fs::mount_with_clock(ArcBlockDevice(blk), clock, ro).map_err(mount_err)?;
                Ok(Arc::new(Ext4Filesystem::new(ext4)))
            }
            _ => Err(ENODEV),
        },
        &creds,
    )
}

fn handle_ioctl(task: &Task, fd: usize, req: u32, arg: usize) -> Result<usize> {
    use crate::fs::{DevFs, LoopConfig, LoopInfo, LoopInfo64};

    const RTC_RD_TIME: u32 = 0x8024_7009;
    // Loop control ioctls
    const LOOP_CTL_ADD: u32 = 0x4C80;
    const LOOP_CTL_REMOVE: u32 = 0x4C81;
    const LOOP_CTL_GET_FREE: u32 = 0x4C82;
    // Loop device ioctls
    const LOOP_SET_FD: u32 = 0x4C00;
    const LOOP_CLR_FD: u32 = 0x4C01;
    const LOOP_SET_STATUS: u32 = 0x4C02;
    const LOOP_GET_STATUS: u32 = 0x4C03;
    const LOOP_SET_STATUS64: u32 = 0x4C04;
    const LOOP_GET_STATUS64: u32 = 0x4C05;
    const LOOP_CHANGE_FD: u32 = 0x4C06;
    const LOOP_SET_CAPACITY: u32 = 0x4C07;
    const LOOP_SET_DIRECT_IO: u32 = 0x4C08;
    const LOOP_SET_BLOCK_SIZE: u32 = 0x4C09;
    const LOOP_CONFIGURE: u32 = 0x4C0A;
    // Generic block device ioctls
    const BLKROSET: u32 = 0x125D;
    const BLKROGET: u32 = 0x125E;
    const BLKRRPART: u32 = 0x125F;
    const BLKGETSIZE: u32 = 0x1260;
    const BLKFLSBUF: u32 = 0x1261;
    const BLKSSZGET: u32 = 0x1268;
    const BLKBSZGET: u32 = 0x8008_1270;
    const BLKGETSIZE64: u32 = 0x8008_1272;

    let file = task.fds.get(fd)?;
    if file.is_path_only() {
        return Err(EBADF);
    }
    if req == RTC_RD_TIME {
        let meta = file.metadata()?;
        if DevFs::is_rtc_node(&meta) {
            let secs = super::runtime::realtime_ns().unwrap_or(0) / 1_000_000_000;
            let rtc = encode_rtc_time(secs as i64);
            task.memory.borrow().write(arg, &rtc)?;
            return Ok(0);
        }
    }
    let Ok(node) = file.node() else {
        return Err(ENOTTY);
    };
    let (fs_key, ino) = node.identity();
    if let Some(ctl) = node.loop_control() {
        let vfs = task.vfs();
        return match req {
            LOOP_CTL_ADD => {
                if task.creds.euid != 0 {
                    return Err(EPERM);
                }
                let nr = i32::try_from(arg as isize)
                    .ok()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or(EINVAL)?;
                let added = ctl.ctl_add(nr).map_err(FsError::to_errno)?;
                Ok(added as usize)
            }
            LOOP_CTL_REMOVE => {
                if task.creds.euid != 0 {
                    return Err(EPERM);
                }
                let nr = i32::try_from(arg as isize)
                    .ok()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or(EINVAL)?;
                vfs.with_op_lock(|| -> Result<()> {
                    let removed_key = ctl
                        .ctl_remove(nr, |n, key| {
                            vfs.is_backing_dev_mounted(key)
                                || vfs.open_inode_count(fs_key, DevFs::loop_ino(n)) > 0
                        })
                        .map_err(FsError::to_errno)?;
                    vfs.unregister_loop_autoclear(removed_key);
                    Ok(())
                })?;
                Ok(0)
            }
            LOOP_CTL_GET_FREE => {
                if task.creds.euid != 0 {
                    return Err(EPERM);
                }
                let nr = ctl
                    .ctl_get_free(|_, key| vfs.is_backing_dev_mounted(key))
                    .map_err(FsError::to_errno)?;
                Ok(nr as usize)
            }
            _ => Err(ENOTTY),
        };
    }
    if let Some(loop_dev) = node.loop_device() {
        let map_loop_err = |e: FsError| match e {
            FsError::NoDevice => ENXIO,
            other => other.to_errno(),
        };
        let vfs = task.vfs();
        let can_modify_loop = node.writable() || task.creds.euid == 0;
        match req {
            LOOP_SET_FD => {
                if !can_modify_loop {
                    return Err(EPERM);
                }
                let bfd = i32::try_from(arg as isize)
                    .ok()
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or(EBADF)?;
                let backing_file = task.fds.get(bfd)?;
                if backing_file.is_path_only() {
                    return Err(EBADF);
                }
                let backing_node = backing_file.node().map_err(|_| EINVAL)?.clone();
                if !backing_node.readable() {
                    return Err(EBADF);
                }
                if backing_node.kind() != NodeKind::RegularFile {
                    return Err(EINVAL);
                }
                let backing_ro = !backing_node.writable() || backing_node.is_read_only();
                let read_only = backing_ro || !node.writable();
                let name = backing_file.path().unwrap_or("");
                loop_dev
                    .set_fd(backing_node, backing_ro, read_only, name)
                    .map_err(map_loop_err)?;
                return Ok(0);
            }
            LOOP_CLR_FD => {
                if !can_modify_loop {
                    return Err(EPERM);
                }
                // 在 op_lock 内原子判占用并取出旧 backing，锁外再 drop 避免重入 op_lock 死锁。
                let old_backing = vfs.with_op_lock(|| {
                    if !loop_dev.is_bound() {
                        return Err(ENXIO);
                    }
                    // 对齐 Linux `loop_clr_fd`：挂载占用或存在其他打开描述符时均置 AUTOCLEAR 并返 0。
                    if vfs.is_backing_dev_mounted(loop_dev.dev_key())
                        || vfs.open_inode_count(fs_key, ino) > 1
                    {
                        loop_dev.set_autoclear(true);
                        vfs.register_loop_autoclear(fs_key, ino, &loop_dev);
                        return Ok(None);
                    }
                    let old = loop_dev.take_backing().map_err(map_loop_err)?;
                    vfs.unregister_loop_autoclear(loop_dev.dev_key());
                    Ok(old)
                })?;
                drop(old_backing);
                return Ok(0);
            }
            LOOP_GET_STATUS64 => {
                let info = loop_dev.get_status64().map_err(map_loop_err)?;
                task.memory.borrow().write(arg, &info.to_bytes())?;
                return Ok(0);
            }
            LOOP_SET_STATUS64 => {
                if !can_modify_loop {
                    return Err(EPERM);
                }
                let mut raw = [0u8; LoopInfo64::SIZE];
                task.memory.borrow().read(arg, &mut raw)?;
                let info = LoopInfo64::from_bytes(&raw);
                vfs.with_op_lock(|| -> Result<()> {
                    let mounted = vfs.is_backing_dev_mounted(loop_dev.dev_key());
                    loop_dev
                        .set_status64(&info, mounted)
                        .map_err(map_loop_err)?;
                    if loop_dev.autoclear_enabled() {
                        vfs.register_loop_autoclear(fs_key, ino, &loop_dev);
                    } else {
                        vfs.unregister_loop_autoclear(loop_dev.dev_key());
                    }
                    Ok(())
                })?;
                return Ok(0);
            }
            LOOP_GET_STATUS => {
                let info = loop_dev.get_status32().map_err(map_loop_err)?;
                task.memory.borrow().write(arg, &info.to_bytes())?;
                return Ok(0);
            }
            LOOP_SET_STATUS => {
                if !can_modify_loop {
                    return Err(EPERM);
                }
                let mut raw = [0u8; LoopInfo::SIZE];
                task.memory.borrow().read(arg, &mut raw)?;
                let info = LoopInfo::from_bytes(&raw);
                vfs.with_op_lock(|| -> Result<()> {
                    let mounted = vfs.is_backing_dev_mounted(loop_dev.dev_key());
                    loop_dev
                        .set_status32(&info, mounted)
                        .map_err(map_loop_err)?;
                    if loop_dev.autoclear_enabled() {
                        vfs.register_loop_autoclear(fs_key, ino, &loop_dev);
                    } else {
                        vfs.unregister_loop_autoclear(loop_dev.dev_key());
                    }
                    Ok(())
                })?;
                return Ok(0);
            }
            LOOP_CHANGE_FD => {
                if !can_modify_loop {
                    return Err(EPERM);
                }
                if !loop_dev.is_bound() {
                    return Err(ENXIO);
                }
                if !crate::block::SharedBlockDevice::read_only(loop_dev.as_ref()) {
                    return Err(EINVAL);
                }
                let bfd = i32::try_from(arg as isize)
                    .ok()
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or(EBADF)?;
                let backing_file = task.fds.get(bfd)?;
                if backing_file.is_path_only() {
                    return Err(EBADF);
                }
                let backing_node = backing_file.node().map_err(|_| EINVAL)?.clone();
                if !backing_node.readable() {
                    return Err(EBADF);
                }
                if backing_node.kind() != NodeKind::RegularFile {
                    return Err(EINVAL);
                }
                let new_backing_ro = !backing_node.writable() || backing_node.is_read_only();
                let name = backing_file.path().unwrap_or("");
                loop_dev
                    .change_fd(backing_node, new_backing_ro, name)
                    .map_err(map_loop_err)?;
                return Ok(0);
            }
            LOOP_SET_CAPACITY => {
                if !can_modify_loop {
                    return Err(EPERM);
                }
                loop_dev.set_capacity().map_err(map_loop_err)?;
                return Ok(0);
            }
            LOOP_SET_DIRECT_IO => {
                if !can_modify_loop {
                    return Err(EPERM);
                }
                loop_dev.set_direct_io(arg != 0).map_err(map_loop_err)?;
                return Ok(0);
            }
            LOOP_SET_BLOCK_SIZE => {
                if !can_modify_loop {
                    return Err(EPERM);
                }
                vfs.with_op_lock(|| {
                    if !loop_dev.is_bound() {
                        return Err(ENXIO);
                    }
                    if vfs.is_backing_dev_mounted(loop_dev.dev_key()) {
                        return Err(EBUSY);
                    }
                    let sz = u32::try_from(arg).map_err(|_| EINVAL)?;
                    loop_dev.set_block_size(sz).map_err(map_loop_err)
                })?;
                return Ok(0);
            }
            LOOP_CONFIGURE => {
                if !can_modify_loop {
                    return Err(EPERM);
                }
                let mut raw = [0u8; LoopConfig::SIZE];
                task.memory.borrow().read(arg, &mut raw)?;
                let cfg = LoopConfig::from_bytes(&raw);
                cfg.validate_params().map_err(map_loop_err)?;
                let bfd = usize::try_from(cfg.fd as i32).map_err(|_| EBADF)?;
                let backing_file = task.fds.get(bfd)?;
                if backing_file.is_path_only() {
                    return Err(EBADF);
                }
                let backing_node = backing_file.node().map_err(|_| EINVAL)?.clone();
                if !backing_node.readable() {
                    return Err(EBADF);
                }
                if backing_node.kind() != NodeKind::RegularFile {
                    return Err(EINVAL);
                }
                let backing_ro = !backing_node.writable() || backing_node.is_read_only();
                let read_only = backing_ro || !node.writable();
                let name = backing_file.path().unwrap_or("");
                vfs.with_op_lock(|| -> Result<()> {
                    loop_dev
                        .configure(backing_node, backing_ro, read_only, name, &cfg)
                        .map_err(map_loop_err)?;
                    if loop_dev.autoclear_enabled() {
                        vfs.register_loop_autoclear(fs_key, ino, &loop_dev);
                    }
                    Ok(())
                })?;
                return Ok(0);
            }
            _ => {}
        }
    }
    if let Some(blk) = node.block_device() {
        let sector_size: u32 = node
            .loop_device()
            .map_or(crate::block::BLOCK_SIZE as u32, |l| l.block_size());
        let mem = task.memory.borrow();
        return match req {
            BLKROSET => {
                if task.creds.euid != 0 {
                    return Err(EACCES);
                }
                let mut raw = [0u8; 4];
                mem.read(arg, &mut raw)?;
                let ro = i32::from_le_bytes(raw) != 0;
                if let Some(loop_dev) = node.loop_device() {
                    let vfs = task.vfs();
                    vfs.with_op_lock(|| {
                        if vfs.is_backing_dev_mounted(loop_dev.dev_key())
                            && ro != crate::block::SharedBlockDevice::read_only(loop_dev.as_ref())
                        {
                            return Err(EBUSY);
                        }
                        loop_dev.set_read_only(ro).map_err(FsError::to_errno)
                    })?;
                    Ok(0)
                } else if ro == blk.read_only() {
                    Ok(0)
                } else if !ro && blk.read_only() {
                    Err(EACCES)
                } else {
                    Err(EOPNOTSUPP)
                }
            }
            BLKROGET => {
                let ro: i32 = i32::from(blk.read_only());
                mem.write(arg, &ro.to_le_bytes())?;
                Ok(0)
            }
            BLKRRPART => {
                if task.creds.euid != 0 {
                    return Err(EACCES);
                }
                let blk_key = Arc::as_ptr(&blk) as *const () as usize;
                if task.vfs().is_backing_dev_mounted(blk_key) {
                    return Err(EBUSY);
                }
                // 未实现分区表解析与 `/dev/loop<n>p<m>` 节点，不静默返回成功。
                Err(EINVAL)
            }
            BLKGETSIZE => {
                let sectors = blk.block_count() as usize;
                mem.write(arg, &sectors.to_le_bytes())?;
                Ok(0)
            }
            BLKGETSIZE64 => {
                let bytes = blk
                    .block_count()
                    .saturating_mul(crate::block::BLOCK_SIZE as u64);
                mem.write(arg, &bytes.to_le_bytes())?;
                Ok(0)
            }
            BLKSSZGET => {
                mem.write(arg, &(sector_size as i32).to_le_bytes())?;
                Ok(0)
            }
            BLKBSZGET => {
                // Linux `blkdev_common_ioctl` 使用 `put_int` 写入 4 字节 `i32`。
                let bsz = (sector_size as i32).max(crate::mm::PAGE_SIZE as i32);
                mem.write(arg, &bsz.to_le_bytes())?;
                Ok(0)
            }
            BLKFLSBUF => {
                if task.creds.euid != 0 {
                    return Err(EACCES);
                }
                match blk.flush() {
                    Ok(()) | Err(crate::block::BlockError::Unsupported) => Ok(0),
                    Err(e) => Err(FsError::from(e).to_errno()),
                }
            }
            _ => Err(ENOTTY),
        };
    }
    Err(ENOTTY)
}

/// 将 Unix 秒数转为 Linux `struct rtc_time`（9 * i32 = 36 字节，UTC）。
fn encode_rtc_time(unix_secs: i64) -> [u8; 36] {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400);
    let sec = (rem % 60) as i32;
    let min = ((rem / 60) % 60) as i32;
    let hour = (rem / 3600) as i32;
    let wday = (days + 4).rem_euclid(7) as i32;
    // Howard Hinnant civil-from-days 算法
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let mday = (doy - (153 * mp + 2) / 5 + 1) as i32;
    let mon_1 = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(mon_1 <= 2)) as i32;
    let mon = (mon_1 - 1) as i32;
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    const CUM_DAYS: [i32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let yday = CUM_DAYS[mon as usize] + (mday - 1) + i32::from(leap && mon >= 2);
    let words = [sec, min, hour, mday, mon, year - 1900, wday, yday, 0];
    let mut out = [0u8; 36];
    for (i, w) in words.into_iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileCopy {
    Sendfile,
    CopyFileRange,
}

#[allow(clippy::too_many_arguments)]
fn copy_between_fds(
    scheduler: &Scheduler,
    task: &mut Task,
    in_fd: usize,
    out_fd: usize,
    off_in_ptr: usize,
    off_out_ptr: usize,
    count: usize,
    operation: FileCopy,
) -> Result<usize> {
    let src = task.fds.get(in_fd)?;
    let dst = task.fds.get(out_fd)?;
    if !src.can_read() || !dst.can_write() {
        return Err(EBADF);
    }
    let src_node = src.node().map_err(|_| EINVAL)?;
    if src_node.kind() == NodeKind::Directory {
        return Err(EISDIR);
    }
    let memory = task.memory.clone();
    let mem = memory.borrow();
    let mut off_in = if off_in_ptr != 0 {
        let mut raw = [0u8; 8];
        mem.read(off_in_ptr, &mut raw)?;
        let v = i64::from_le_bytes(raw);
        if v < 0 {
            return Err(EINVAL);
        }
        Some(v as u64)
    } else {
        None
    };
    let mut off_out = if off_out_ptr != 0 {
        let mut raw = [0u8; 8];
        mem.read(off_out_ptr, &mut raw)?;
        let v = i64::from_le_bytes(raw);
        if v < 0 {
            return Err(EINVAL);
        }
        Some(v as u64)
    } else {
        None
    };
    if (operation == FileCopy::CopyFileRange || off_out_ptr != 0) && dst.flags() & 0x400 != 0 {
        return Err(EBADF);
    }
    let mut buf = io_buffer(count.min(PIPE_BUF))?;
    let mut total = 0usize;
    while total < count {
        let take = (count - total).min(buf.len());
        let read_off = off_in.unwrap_or_else(|| src_node.offset());
        let got = scheduler.with_proc_view(task, || {
            src_node
                .read_at(read_off, &mut buf[..take])
                .map_err(FsError::to_errno)
        })?;
        task.files
            .mappings
            .overlay_read(src_node, read_off, &mut buf[..got]);
        if got == 0 {
            break;
        }
        let mut to_write = got;
        if let Ok(node) = dst.node()
            && node.kind() == NodeKind::RegularFile
            && fsize_limit(task) != u64::MAX
        {
            let offset = match off_out {
                Some(offset) => offset,
                None => write_offset(&dst, node)?,
            };
            if total > 0 && offset >= fsize_limit(task) {
                if operation == FileCopy::Sendfile {
                    fsize_exceeded(task);
                }
                break;
            }
            to_write = clamp_fsize_write(task, offset, got)?;
        }
        let write_res = if let Some(off) = off_out.as_mut() {
            let dst_node = dst.node().map_err(|_| ESPIPE)?;
            dst_node
                .write_at(*off, &buf[..to_write])
                .map_err(FsError::to_errno)
                .inspect(|&n| {
                    if dst_node.kind() == NodeKind::RegularFile {
                        task.files.mappings.wrote(dst_node, *off, &buf[..n]);
                    }
                    *off = off.saturating_add(n as u64);
                })
        } else {
            dst.write(&buf[..to_write]).inspect(|&n| {
                if let Ok(dst_node) = dst.node()
                    && dst_node.kind() == NodeKind::RegularFile
                {
                    task.files.mappings.wrote(
                        dst_node,
                        dst_node.offset().saturating_sub(n as u64),
                        &buf[..n],
                    );
                }
            })
        };
        let written = match write_res {
            Ok(n) => n,
            Err(_) if total > 0 => break,
            Err(e) => return Err(e),
        };
        if let Some(off) = off_in.as_mut() {
            *off = off.saturating_add(written as u64);
        } else if written > 0 {
            let _ = src_node.seek(SeekFrom::Start(read_off.saturating_add(written as u64)));
        }
        if total == 0
            && written != 0
            && let Ok(node) = dst.node()
        {
            node.clear_suid_sgid_if_unprivileged(&task.fs_creds())
                .map_err(FsError::to_errno)?;
        }
        total += written;
        if written < got {
            // sendfile retries the remaining source bytes after a limit-clamped
            // write. The retry queues SIGXFSZ and the syscall returns the bytes
            // already written. copy_file_range ends at the clamped length.
            if operation == FileCopy::Sendfile && written == to_write && to_write < got {
                fsize_exceeded(task);
            }
            break;
        }
    }
    if let Some(off) = off_in {
        mem.write(off_in_ptr, &(off as i64).to_le_bytes())?;
    }
    if let Some(off) = off_out {
        mem.write(off_out_ptr, &(off as i64).to_le_bytes())?;
    }
    Ok(total)
}

fn check_chown_perm(
    task: &Task,
    meta: &Metadata,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Result<()> {
    if task.creds.euid == 0 {
        return Ok(());
    }
    if meta.uid != task.creds.euid {
        return Err(EPERM);
    }
    if let Some(u) = uid
        && u != meta.uid
    {
        return Err(EPERM);
    }
    if let Some(g) = gid
        && g != meta.gid
        && !task.creds.in_group(g)
    {
        return Err(EPERM);
    }
    Ok(())
}

impl Scheduler {
    fn file_lock_deadlocks(
        &self,
        locks: &super::files::FileLocks,
        requester: usize,
        key: (usize, u64),
        write: bool,
        start: u64,
        end: u64,
    ) -> bool {
        let mut visited = alloc::collections::BTreeSet::new();
        let mut stack = Vec::new();
        for pid in locks.conflict_pids(key, requester, write, start, end) {
            if visited.insert(pid) {
                stack.push(pid);
            }
        }
        while let Some(holder) = stack.pop() {
            for (task, wait) in &self.blocked {
                if task.tgid != holder {
                    continue;
                }
                if let Wait::FileLock {
                    key: wk,
                    l_type,
                    start: ws,
                    end: we,
                } = *wait
                {
                    for next in locks.conflict_pids(wk, holder, l_type == 1, ws, we) {
                        if next == requester {
                            return true;
                        }
                        if visited.insert(next) {
                            stack.push(next);
                        }
                    }
                }
            }
        }
        false
    }

    fn fcntl_record_lock(&self, task: &Task, fd: usize, cmd: usize, arg: usize) -> Result<Action> {
        let file = task.fds.get(fd)?;
        if file.is_path_only() {
            return Err(EBADF);
        }
        let node = file.node().map_err(|_| EINVAL)?;
        let meta = node.stat().map_err(FsError::to_errno)?;
        let mut buf = [0u8; 32];
        task.memory.borrow().read(arg, &mut buf)?;
        let l_type = i16::from_le_bytes(buf[0..2].try_into().unwrap());
        let l_whence = i16::from_le_bytes(buf[2..4].try_into().unwrap());
        let l_start = i64::from_le_bytes(buf[8..16].try_into().unwrap());
        let l_len = i64::from_le_bytes(buf[16..24].try_into().unwrap());
        if !matches!(l_type, 0..=2) || !matches!(l_whence, 0..=2) {
            return Err(EINVAL);
        }
        let base: i128 = match l_whence {
            0 => 0,
            1 => i128::from(node.offset()),
            2 => i128::from(meta.size),
            _ => unreachable!(),
        };
        let mut start = base + i128::from(l_start);
        let end = if l_len < 0 {
            let e = start - 1;
            start += i128::from(l_len);
            e
        } else if l_len == 0 {
            i128::from(u64::MAX)
        } else {
            start + i128::from(l_len) - 1
        };
        if start < 0 || start > i128::from(i64::MAX) || end < start {
            return Err(EINVAL);
        }
        if l_len != 0 && end > i128::from(i64::MAX) {
            return Err(EOVERFLOW);
        }
        let key = node.identity();
        if cmd == 5 {
            // F_GETLK
            if l_type == 2 {
                return Err(EINVAL);
            }
            if let Some(c) = task.files.locks.find_conflict(
                key,
                task.tgid,
                l_type == 1,
                start as u64,
                end as u64,
            ) {
                let c_type: i16 = if c.write { 1 } else { 0 };
                let c_len: i64 = if c.end == u64::MAX {
                    0
                } else {
                    (c.end - c.start + 1) as i64
                };
                buf[0..2].copy_from_slice(&c_type.to_le_bytes());
                buf[2..4].copy_from_slice(&0i16.to_le_bytes());
                buf[8..16].copy_from_slice(&(c.start as i64).to_le_bytes());
                buf[16..24].copy_from_slice(&c_len.to_le_bytes());
                buf[24..28].copy_from_slice(&(c.pid as i32).to_le_bytes());
            } else {
                buf[0..2].copy_from_slice(&2i16.to_le_bytes()); // F_UNLCK
            }
            task.memory.borrow().write(arg, &buf)?;
            return Ok(Action::Return(0));
        }
        if (l_type == 0 && !file.can_read()) || (l_type == 1 && !file.can_write()) {
            return Err(EBADF);
        }
        if cmd == 7 {
            // F_SETLKW: 遇冲突检测死锁环（EDEADLK），否则阻塞直到锁释放或信号中断（EINTR）。
            match task
                .files
                .locks
                .set_lock(key, task.tgid, l_type, start as u64, end as u64)
            {
                Ok(()) => return Ok(Action::Return(0)),
                Err(EAGAIN) => {
                    if self.file_lock_deadlocks(
                        &task.files.locks,
                        task.tgid,
                        key,
                        l_type == 1,
                        start as u64,
                        end as u64,
                    ) {
                        return Err(EDEADLK);
                    }
                    return Ok(Action::Block(Wait::FileLock {
                        key,
                        l_type,
                        start: start as u64,
                        end: end as u64,
                    }));
                }
                Err(e) => return Err(e),
            }
        }
        task.files
            .locks
            .set_lock(key, task.tgid, l_type, start as u64, end as u64)?;
        Ok(Action::Return(0))
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_splice(
    scheduler: &Scheduler,
    task: &mut Task,
    fd_in: usize,
    off_in_ptr: usize,
    fd_out: usize,
    off_out_ptr: usize,
    len: usize,
    flags: usize,
) -> Result<Action> {
    const SPLICE_F_NONBLOCK: usize = 2;
    const SPLICE_KNOWN_FLAGS: usize = 0x0f;
    const O_APPEND: usize = 0x400;
    if flags & !SPLICE_KNOWN_FLAGS != 0 {
        return Err(EINVAL);
    }
    let src = task.fds.get(fd_in)?;
    let dst = task.fds.get(fd_out)?;
    if !src.can_read() || !dst.can_write() {
        return Err(EBADF);
    }
    if src.node().is_ok_and(|n| n.kind() == NodeKind::Directory) {
        return Err(EINVAL);
    }
    if dst.flags() & O_APPEND != 0 {
        return Err(EINVAL);
    }
    if !src.is_pipe() && !dst.is_pipe() {
        return Err(EINVAL);
    }
    if src.same_pipe(&dst) {
        return Err(EINVAL);
    }
    if (src.is_pipe() && off_in_ptr != 0) || (dst.is_pipe() && off_out_ptr != 0) {
        return Err(ESPIPE);
    }
    if len == 0 {
        return Ok(Action::Return(0));
    }
    let nonblock = (flags & SPLICE_F_NONBLOCK != 0)
        || (src.flags() & super::fd::NONBLOCK != 0)
        || (dst.flags() & super::fd::NONBLOCK != 0);

    let mut off_in = if off_in_ptr != 0 {
        let mut raw = [0u8; 8];
        let mem = task.memory.borrow();
        mem.check(off_in_ptr, 8, true)?;
        mem.read(off_in_ptr, &mut raw)?;
        let v = i64::from_le_bytes(raw);
        if v < 0 {
            return Err(EINVAL);
        }
        Some(v as u64)
    } else {
        None
    };
    let mut off_out = if off_out_ptr != 0 {
        let mut raw = [0u8; 8];
        let mem = task.memory.borrow();
        mem.check(off_out_ptr, 8, true)?;
        mem.read(off_out_ptr, &mut raw)?;
        let v = i64::from_le_bytes(raw);
        if v < 0 {
            return Err(EINVAL);
        }
        Some(v as u64)
    } else {
        None
    };

    let mut buf = io_buffer(PIPE_BUF)?;
    let mut total = 0usize;
    let peek_src_pipe = src.is_pipe() && !dst.is_pipe();
    while total < len {
        let mut want = (len - total).min(buf.len());
        if dst.is_pipe() {
            match dst.pipe_space() {
                Some(Err(EPIPE)) => {
                    if total > 0 {
                        break;
                    }
                    task.queue_thread_signal(super::signal::Info::kernel(13))?;
                    return Err(EPIPE);
                }
                Some(Ok(0)) => {
                    if total > 0 {
                        break;
                    }
                    if nonblock {
                        return Err(EAGAIN);
                    }
                    return Ok(Action::Block(Wait::PipeWrite(fd_out)));
                }
                Some(Ok(space)) => {
                    want = want.min(space);
                }
                Some(Err(e)) => {
                    if total > 0 {
                        break;
                    }
                    return Err(e);
                }
                None => {}
            }
        }
        let read_res = if let Some(off) = off_in {
            scheduler.with_proc_view(task, || {
                src.node()
                    .map_err(|_| EINVAL)?
                    .read_at(off, &mut buf[..want])
                    .map_err(FsError::to_errno)
            })
        } else if peek_src_pipe {
            src.pipe_peek(&mut buf[..want])
        } else {
            scheduler.with_proc_view(task, || src.read(&mut buf[..want]))
        };
        let got = match read_res {
            Ok(0) => break,
            Ok(n) => n,
            Err(EAGAIN) if total > 0 => break,
            Err(EAGAIN) if !nonblock && src.is_pipe() => {
                return Ok(Action::Block(Wait::Read(fd_in)));
            }
            Err(e) => return Err(e),
        };
        if let Ok(src_node) = src.node()
            && src_node.kind() == NodeKind::RegularFile
        {
            let read_off = off_in.unwrap_or_else(|| src_node.offset().saturating_sub(got as u64));
            task.files
                .mappings
                .overlay_read(src_node, read_off, &mut buf[..got]);
        }
        let mut to_write = got;
        if let Ok(dst_node) = dst.node()
            && dst_node.kind() == NodeKind::RegularFile
            && fsize_limit(task) != u64::MAX
        {
            let offset = match off_out {
                Some(offset) => offset,
                None => write_offset(&dst, dst_node)?,
            };
            if total > 0 && offset >= fsize_limit(task) {
                if !src.is_pipe() && off_in.is_none() {
                    let _ = src.seek(-(got as i64), 1);
                }
                break;
            }
            match clamp_fsize_write(task, offset, got) {
                Ok(n) => to_write = n,
                Err(e) => {
                    if !src.is_pipe() && off_in.is_none() {
                        let _ = src.seek(-(got as i64), 1);
                    }
                    return Err(e);
                }
            }
        }
        let write_res = if let Some(off) = off_out {
            let dst_node = dst.node().map_err(|_| EINVAL)?;
            dst_node
                .write_at(off, &buf[..to_write])
                .map_err(FsError::to_errno)
                .inspect(|&n| {
                    if dst_node.kind() == NodeKind::RegularFile {
                        task.files.mappings.wrote(dst_node, off, &buf[..n]);
                    }
                })
        } else {
            dst.write(&buf[..to_write]).inspect(|&n| {
                if let Ok(dst_node) = dst.node()
                    && dst_node.kind() == NodeKind::RegularFile
                {
                    task.files.mappings.wrote(
                        dst_node,
                        dst_node.offset().saturating_sub(n as u64),
                        &buf[..n],
                    );
                }
            })
        };
        let written = match write_res {
            Ok(n) => n,
            Err(EPIPE) if total == 0 => {
                if !src.is_pipe() && off_in.is_none() {
                    let _ = src.seek(-(got as i64), 1);
                }
                task.queue_thread_signal(super::signal::Info::kernel(13))?;
                return Err(EPIPE);
            }
            Err(_) if total > 0 => {
                if !src.is_pipe() && off_in.is_none() {
                    let _ = src.seek(-(got as i64), 1);
                }
                break;
            }
            Err(e) => {
                if !src.is_pipe() && off_in.is_none() {
                    let _ = src.seek(-(got as i64), 1);
                }
                return Err(e);
            }
        };
        if peek_src_pipe {
            src.pipe_consume(written);
        } else if written < got && !src.is_pipe() && off_in.is_none() {
            let _ = src.seek(-((got - written) as i64), 1);
        }
        if let Some(off) = off_in.as_mut() {
            *off = off.saturating_add(written as u64);
        }
        if let Some(off) = off_out.as_mut() {
            *off = off.saturating_add(written as u64);
        }
        total += written;
        if written < got {
            break;
        }
    }
    if total > 0
        && let Ok(dst_node) = dst.node()
        && dst_node.kind() == NodeKind::RegularFile
    {
        dst_node
            .clear_suid_sgid_if_unprivileged(&task.fs_creds())
            .map_err(FsError::to_errno)?;
    }
    if let Some(off) = off_in {
        task.memory
            .borrow()
            .write(off_in_ptr, &(off as i64).to_le_bytes())?;
    }
    if let Some(off) = off_out {
        task.memory
            .borrow()
            .write(off_out_ptr, &(off as i64).to_le_bytes())?;
    }
    Ok(Action::Return(total))
}

fn handle_tee(
    task: &mut Task,
    fd_in: usize,
    fd_out: usize,
    len: usize,
    flags: usize,
) -> Result<Action> {
    const SPLICE_F_NONBLOCK: usize = 2;
    const SPLICE_KNOWN_FLAGS: usize = 0x0f;
    if flags & !SPLICE_KNOWN_FLAGS != 0 {
        return Err(EINVAL);
    }
    let src = task.fds.get(fd_in)?;
    let dst = task.fds.get(fd_out)?;
    if !src.can_read() || !dst.can_write() {
        return Err(EBADF);
    }
    let nonblock = (flags & SPLICE_F_NONBLOCK != 0)
        || (src.flags() & super::fd::NONBLOCK != 0)
        || (dst.flags() & super::fd::NONBLOCK != 0);
    match src.tee_to(&dst, len) {
        Ok(n) => Ok(Action::Return(n)),
        Err(EPIPE) => {
            task.queue_thread_signal(super::signal::Info::kernel(13))?;
            Err(EPIPE)
        }
        Err(EAGAIN) if !nonblock && !src.read_ready() => Ok(Action::Block(Wait::Read(fd_in))),
        Err(EAGAIN) if !nonblock && matches!(dst.pipe_space(), Some(Ok(0))) => {
            Ok(Action::Block(Wait::PipeWrite(fd_out)))
        }
        Err(e) => Err(e),
    }
}

fn handle_vmsplice(
    task: &mut Task,
    fd: usize,
    iov_ptr: usize,
    nr_segs: usize,
    flags: usize,
) -> Result<Action> {
    const SPLICE_F_NONBLOCK: usize = 2;
    const SPLICE_KNOWN_FLAGS: usize = 0x0f;
    if flags & !SPLICE_KNOWN_FLAGS != 0 {
        return Err(EINVAL);
    }
    let file = task.fds.get(fd)?;
    if !file.is_pipe() {
        return Err(EBADF);
    }
    let vectors = read_iovecs(&task.memory.borrow(), iov_ptr, nr_segs)?;
    let mut sum = 0usize;
    for &(_, seg_len) in &vectors {
        sum = sum
            .checked_add(seg_len)
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or(EINVAL)?;
    }
    if vectors.is_empty() {
        return Ok(Action::Return(0));
    }
    let nonblock = (flags & SPLICE_F_NONBLOCK != 0) || (file.flags() & super::fd::NONBLOCK != 0);
    let mut total = 0usize;
    let mut buf = io_buffer(PIPE_BUF)?;
    if file.is_write_pipe() {
        for (addr, mut rem) in vectors {
            let mut cur = addr;
            while rem > 0 {
                let n = rem.min(buf.len());
                if let Err(e) = task.memory.borrow().read(cur, &mut buf[..n]) {
                    return if total > 0 {
                        Ok(Action::Return(total))
                    } else {
                        Err(e)
                    };
                }
                match file.write(&buf[..n]) {
                    Ok(w) => {
                        total += w;
                        cur += w;
                        rem -= w;
                        if w < n {
                            return Ok(Action::Return(total));
                        }
                    }
                    Err(EPIPE) if total == 0 => {
                        task.queue_thread_signal(super::signal::Info::kernel(13))?;
                        return Err(EPIPE);
                    }
                    Err(_) if total > 0 => return Ok(Action::Return(total)),
                    Err(EAGAIN) if !nonblock => return Ok(Action::Block(Wait::PipeWrite(fd))),
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(Action::Return(total))
    } else {
        for (addr, mut rem) in vectors {
            let mut cur = addr;
            while rem > 0 {
                let n = rem.min(buf.len());
                // 先校验用户写缓冲，避免 EFAULT 时消耗管道字节。
                if let Err(e) = task.memory.borrow().check(cur, n, true) {
                    return if total > 0 {
                        Ok(Action::Return(total))
                    } else {
                        Err(e)
                    };
                }
                match file.read(&mut buf[..n]) {
                    Ok(0) => return Ok(Action::Return(total)),
                    Ok(r) => {
                        task.memory.borrow().write(cur, &buf[..r])?;
                        total += r;
                        cur += r;
                        rem -= r;
                        if r < n {
                            return Ok(Action::Return(total));
                        }
                    }
                    Err(EAGAIN) if total > 0 => return Ok(Action::Return(total)),
                    Err(EAGAIN) if !nonblock => return Ok(Action::Block(Wait::Read(fd))),
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(Action::Return(total))
    }
}
