//! 文件系统通用错误定义与 Linux errno 映射（架构无关）。

use crate::block::BlockError;
use rsext4::{Ext4Error, Ext4ErrorKind};

/// 统一文件系统与 VFS 错误类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    AlreadyExists,
    NotADirectory,
    IsADirectory,
    NotEmpty,
    InvalidInput,
    PermissionDenied,
    NotPermitted,
    ReadOnly,
    NoSpace,
    NoMemory,
    BadFd,
    Io,
    Corrupted,
    Unsupported,
    TooManySymlinks,
    NameTooLong,
    FileTooLarge,
    TooManyLinks,
    Busy,
    BrokenPipe,
    IllegalSeek,
    WouldBlock,
    CrossDevice,
    NotBlockDevice,
    NoDevice,
    Overflow,
    /// `/proc/<pid>/fd/<n>` 魔法链接指向非 VFS 内核文件对象（如 pipe/socketpair/eventfd/timerfd/epoll）。
    ExternalFd(Option<u64>, usize),
}

impl FsError {
    /// 转换为标准 Linux 正数 errno 编码（系统调用返回时取负值）。
    pub const fn to_errno(self) -> isize {
        match self {
            Self::NotPermitted => 1,      // EPERM
            Self::NotFound => 2,          // ENOENT
            Self::Io => 5,                // EIO
            Self::BadFd => 9,             // EBADF
            Self::WouldBlock => 11,       // EAGAIN
            Self::NoMemory => 12,         // ENOMEM
            Self::PermissionDenied => 13, // EACCES
            Self::NotBlockDevice => 15,   // ENOTBLK
            Self::Busy => 16,             // EBUSY
            Self::AlreadyExists => 17,    // EEXIST
            Self::CrossDevice => 18,      // EXDEV
            Self::NoDevice => 19,         // ENODEV
            Self::NotADirectory => 20,    // ENOTDIR
            Self::IsADirectory => 21,     // EISDIR
            Self::InvalidInput => 22,     // EINVAL
            Self::FileTooLarge => 27,     // EFBIG
            Self::NoSpace => 28,          // ENOSPC
            Self::IllegalSeek => 29,      // ESPIPE
            Self::ReadOnly => 30,         // EROFS
            Self::TooManyLinks => 31,     // EMLINK
            Self::BrokenPipe => 32,       // EPIPE
            Self::NameTooLong => 36,      // ENAMETOOLONG
            Self::Unsupported => 38,      // ENOSYS
            Self::NotEmpty => 39,         // ENOTEMPTY
            Self::TooManySymlinks => 40,  // ELOOP
            Self::Overflow => 75,         // EOVERFLOW
            Self::ExternalFd(_, _) => 2,  // ENOENT（未接管的 VFS 路径操作按不存在处理）
            Self::Corrupted => 117,       // EUCLEAN
        }
    }
}

impl From<BlockError> for FsError {
    fn from(err: BlockError) -> Self {
        match err {
            BlockError::InvalidBufferLength
            | BlockError::OutOfBounds
            | BlockError::InvalidCapacity => Self::InvalidInput,
            BlockError::Io => Self::Io,
            BlockError::Unsupported => Self::Unsupported,
        }
    }
}

impl From<Ext4Error> for FsError {
    fn from(err: Ext4Error) -> Self {
        match err.kind() {
            Ext4ErrorKind::NotFound => Self::NotFound,
            Ext4ErrorKind::AlreadyExists => Self::AlreadyExists,
            Ext4ErrorKind::NotDirectory => Self::NotADirectory,
            Ext4ErrorKind::IsDirectory => Self::IsADirectory,
            Ext4ErrorKind::NotEmpty => Self::NotEmpty,
            Ext4ErrorKind::InvalidInput | Ext4ErrorKind::Overflow => Self::InvalidInput,
            Ext4ErrorKind::PermissionDenied => Self::PermissionDenied,
            Ext4ErrorKind::ReadOnly => Self::ReadOnly,
            Ext4ErrorKind::NoSpace | Ext4ErrorKind::QuotaExceeded => Self::NoSpace,
            Ext4ErrorKind::NoMemory => Self::NoMemory,
            Ext4ErrorKind::BadFileDescriptor => Self::BadFd,
            Ext4ErrorKind::Io | Ext4ErrorKind::Timeout | Ext4ErrorKind::JournalAborted => Self::Io,
            Ext4ErrorKind::Corrupted
            | Ext4ErrorKind::ChecksumMismatch
            | Ext4ErrorKind::BadSuperblock
            | Ext4ErrorKind::InvalidMagic => Self::Corrupted,
            Ext4ErrorKind::Unsupported
            | Ext4ErrorKind::UnsupportedFeature
            | Ext4ErrorKind::UnsupportedCapability => Self::Unsupported,
            Ext4ErrorKind::FileTooLarge => Self::FileTooLarge,
            Ext4ErrorKind::TooManyLinks => Self::TooManyLinks,
            Ext4ErrorKind::Busy => Self::Busy,
        }
    }
}
