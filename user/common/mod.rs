//! RISC-V Linux ABI helpers shared by standalone binaries.
#![allow(dead_code)] // Each binary uses a different subset of the shared ABI.

pub mod fs;
pub mod process;
pub mod syscall;

use core::fmt::{self, Write};

core::arch::global_asm!(
    ".section .text.entry, \"ax\"",
    ".global _start",
    "_start:",
    "mv a0, sp",
    "tail user_main",
);

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    print(2, format_args!("user panic: {info}\n"));
    syscall::exit_group(1)
}

pub fn print(fd: usize, args: fmt::Arguments<'_>) {
    struct Output(usize);
    impl Write for Output {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            let mut bytes = text.as_bytes();
            while !bytes.is_empty() {
                match syscall::write(self.0, bytes) {
                    Ok(0) => return Err(fmt::Error),
                    Ok(n) => bytes = &bytes[n..],
                    Err(syscall::EINTR) => continue,
                    Err(_) => return Err(fmt::Error),
                }
            }
            Ok(())
        }
    }
    let _ = Output(fd).write_fmt(args);
}
