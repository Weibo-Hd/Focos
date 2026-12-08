#![no_std]

//! FocOS 内核组件与平台接口。

extern crate alloc;

pub mod arch;
pub mod block;
pub mod drivers;
pub mod fs;
pub mod hal;
pub mod klog;
pub mod mm;
pub mod net;
pub mod platform;
#[cfg(target_arch = "riscv64")]
pub mod process;
pub mod sched;

// Compile the pure process permission check for host unit tests.
#[cfg(all(test, not(target_arch = "riscv64")))]
#[allow(dead_code)]
#[path = "process/error.rs"]
mod error;
#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "process/rt_prio.rs"]
mod rt_prio;
