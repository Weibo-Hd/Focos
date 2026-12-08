use std::{env, fs, path::Path, path::PathBuf, process::Command};

fn main() {
    println!("cargo::rerun-if-changed=src/platform/qemu_riscv64/linker.ld");
    println!("cargo::rerun-if-changed=../user");
    println!("cargo::rerun-if-env-changed=CARGO_TARGET_DIR");
    println!("cargo::rustc-check-cfg=cfg(focos_platform, values(\"qemu_riscv64\"))");

    let target = env::var("TARGET").expect("Cargo must provide TARGET");
    let target_os = env::var("CARGO_CFG_TARGET_OS").expect("Cargo must provide target OS");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo must provide OUT_DIR"));
    let mut rootfs = Newc::default();
    if target_os == "none" {
        assert_eq!(
            target, "riscv64gc-unknown-none-elf",
            "unsupported bare-metal target: {target}; expected riscv64gc-unknown-none-elf"
        );
        println!("cargo::rustc-cfg=focos_platform=\"qemu_riscv64\"");
        println!("cargo::warning=FocOS platform: qemu_riscv64");

        let target_dir = env::var_os("CARGO_TARGET_DIR").map_or_else(
            || {
                out.ancestors()
                    .nth(5)
                    .expect("Cargo target directory")
                    .to_owned()
            },
            |dir| Path::new("..").join(dir),
        );
        let user_out = target_dir.join("user");
        fs::create_dir_all(&user_out).expect("create user artifact directory");
        for (name, mode) in [
            ("sbin", 0o755),
            ("bin", 0o755),
            ("lib", 0o755),
            ("etc", 0o755),
            ("proc", 0o755),
            ("sys", 0o755),
            ("dev", 0o755),
            ("tmp", 0o1777),
            ("var", 0o755),
            ("var/tmp", 0o1777),
            ("root", 0o700),
            ("mnt", 0o755),
            ("mnt/contest", 0o755),
            ("mnt/fatbench", 0o755),
            ("musl", 0o755),
            ("glibc", 0o755),
        ] {
            rootfs.entry(name, 0o040000 | mode, &[]);
        }
        for (name, path) in [
            ("init", "sbin/init"),
            ("runner", "sbin/runner"),
            ("fatbench", "sbin/fatbench"),
        ] {
            let binary = out.join(name);
            compile_user(name, &target, &binary);
            let elf = fs::read(&binary).expect("read user ELF");
            check_static_elf(name, &elf);
            rootfs.entry(path, 0o100755, &elf);
            fs::copy(&binary, user_out.join(name)).expect("publish user ELF");
        }
        rootfs.entry("etc/passwd", 0o100644, b"root:x:0:0:root:/root:/bin/sh\ndaemon:x:1:1:daemon:/usr/sbin:/bin/false\nbin:x:2:2:bin:/bin:/bin/false\nnobody:x:65534:65534:nobody:/nonexistent:/bin/false\n");
        rootfs.entry(
            "etc/group",
            0o100644,
            b"root:x:0:\ndaemon:x:1:\nbin:x:2:\nusers:x:100:\nnogroup:x:65534:\nnobody:x:65534:\n",
        );
        let archive = rootfs.finish();
        fs::write(target_dir.join("rootfs.cpio"), &archive).expect("publish rootfs.cpio");
        fs::write(out.join("rootfs.cpio"), archive).expect("write embedded rootfs.cpio");
    } else {
        fs::write(out.join("rootfs.cpio"), rootfs.finish()).expect("write empty rootfs.cpio");
    }
}

fn compile_user(name: &str, target: &str, output: &Path) {
    let status = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .args([
            "--edition=2024",
            "--target",
            target,
            "-Dwarnings",
            "-Cpanic=abort",
            "-Copt-level=s",
            "-Cstrip=debuginfo",
            "-Crelocation-model=static",
            "-Clink-arg=-Ttext=0x20000",
            "-Clink-arg=--no-relax",
        ])
        .arg(format!("../user/{name}/main.rs"))
        .arg("-o")
        .arg(output)
        .status()
        .unwrap_or_else(|err| panic!("start rustc for {name}: {err}"));
    assert!(status.success(), "compile user {name}: {status}");
}

fn check_static_elf(name: &str, elf: &[u8]) {
    assert_eq!(
        elf.get(..6),
        Some(&b"\x7fELF\x02\x01"[..]),
        "{name}: expected little-endian ELF64"
    );
    let field = |offset: usize, size: usize| {
        let mut bytes = [0; 8];
        bytes[..size].copy_from_slice(&elf[offset..offset + size]);
        u64::from_le_bytes(bytes) as usize
    };
    // ELF64 header offsets give the table positions, record sizes and counts.
    for (offset, size, count, kind_offset, forbidden, label) in [
        (32, 54, 56, 0, 3, "PT_INTERP"),
        (40, 58, 60, 4, 6, "SHT_DYNAMIC"),
    ] {
        let base = field(offset, 8);
        let size = field(size, 2);
        let count = field(count, 2);
        assert!(
            size >= kind_offset + 4 && base + size * count <= elf.len(),
            "{name}: invalid ELF table"
        );
        for slot in 0..count {
            assert_ne!(
                field(base + slot * size + kind_offset, 4),
                forbidden,
                "{name}: {label} is present"
            );
        }
    }
}

#[derive(Default)]
struct Newc {
    bytes: Vec<u8>,
    ino: u32,
}

impl Newc {
    fn entry(&mut self, name: &str, mode: u32, data: &[u8]) {
        self.ino += 1;
        let links = if mode & 0o170000 == 0o040000 { 2 } else { 1 };
        self.bytes.extend_from_slice(b"070701");
        for field in [
            self.ino,
            mode,
            0,
            0,
            links,
            0,
            u32::try_from(data.len()).expect("newc file size"),
            0,
            0,
            0,
            0,
            u32::try_from(name.len() + 1).expect("newc path size"),
            0,
        ] {
            self.bytes
                .extend_from_slice(format!("{field:08x}").as_bytes());
        }
        self.bytes.extend_from_slice(name.as_bytes());
        self.bytes.push(0);
        self.pad();
        self.bytes.extend_from_slice(data);
        self.pad();
    }

    fn pad(&mut self) {
        self.bytes.resize(self.bytes.len().next_multiple_of(4), 0);
    }

    fn finish(mut self) -> Vec<u8> {
        self.entry("TRAILER!!!", 0, &[]);
        self.bytes
    }
}
