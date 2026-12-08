#!/usr/bin/env python3
"""Compare the same lock and resource-limit ELF on FocOS and RISC-V Linux."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from creds_dac_diff_smoke import drive, ext4_image, stage_linux_modules
from mountns_diff_smoke import pack_cpio_tree
from process_smoke import build_user
from sched_diff_smoke import linux_release
from smoke import ELF, EVIDENCE_DIR, validate_result
from syslog_diff_smoke import capture, differences, qemu

EXPECTED = {
    "vmlck_initial_zero": 0,
    "mlock_unmapped_len0_ok": 0,
    "munlock_unmapped_len0_ok": 0,
    "mlock_unmapped_enomem": -12,
    "munlock_unmapped_enomem": -12,
    "mlock2_invalid_flag_einval": -22,
    "mlockall_zero_flag_einval": -22,
    "mlockall_bad_flag_einval": -22,
    "mlockall_onfault_only_einval": -22,
    "mlock_lazy_anon_materializes_and_vmlck": 0,
    "mlock_unaligned_addr_rounds_outward_2pages": 8,
    "mlock_overlap_no_double_charge_and_partial_munlock": 0,
    "mlock_breaks_cow_after_fork_and_child_not_inherited": 8,
    "mlock2_onfault_charges_vmlck_and_faults_cleanly": 8,
    "mlock_prot_none_enomem_still_locks_vma_and_onfault_ok": 4,
    "mprotect_preserves_locked_state": 4,
    "madvise_dontneed_on_locked_einval": -22,
    "mremap_preserves_and_grows_locked_vma": 4,
    "mlockall_current_future_and_munlockall": 0,
    "mlockall_future_only_keeps_existing_and_clears_on_current_only": 0,
    "mlockall_onfault_future_charges_without_access": 4,
    "rlimit_memlock_root_bypasses_zero": 0,
    "rlimit_memlock_unpriv_zero_eperm_mapped": -1,
    "rlimit_memlock_unpriv_zero_eperm_unmapped_and_len0": 0,
    "rlimit_memlock_unpriv_quota_overlap_ok_exceed_enomem": -12,
    "rlimit_memlock_unpriv_mcl_future_mmap_and_mremap_eagain_brk_refused": 4,
    "rlimit_memlock_locked_mremap_growth_without_future": -11,
    "prlimit_unpriv_cannot_raise_hard_eperm_soft_gt_hard_einval": -1,
    "prlimit_reports_previous_soft_and_hard_limits": 0,
    "rlimit_as_blocks_mmap_mremap_brk_even_for_root": 0,
    "rlimit_as_map_fixed_replaces_without_double_charge": 0,
    "rlimit_as_blocks_stack_growth_sigsegv": 11,
    "rlimit_data_blocks_brk_and_priv_rw_mmap": -12,
    "rlimit_data_allows_priv_ro_and_shared_rw_blocks_mprotect_rw": -12,
    "rlimit_fsize_write_partial_then_efbig_and_sigxfsz": -27,
    "rlimit_fsize_pwrite_writev_append_and_copy_file_range": -27,
    "rlimit_fsize_truncate_grow_efbig_shrink_above_limit_ok": -27,
    "rlimit_fsize_pipe_and_chardev_exempt": 3,
    "rlimit_fsize_ext4_write_and_truncate": -27,
    "rlimit_fsize_tmpfs_sendfile": -27,
    "rlimit_fsize_ext4_sendfile": -27,
    "rlimit_fsize_ext4_copy_file_range": -27,
    "rlimit_fsize_sendfile_eof_at_limit_does_not_signal": 0,
    "rlimit_fsize_sendfile_signals_after_full_chunks": 0,
    "rlimit_fsize_writev_partial_and_signal_at_limit": -27,
    "rlimit_nproc_root_and_euid0_and_ruid0_exempt": 0,
    "rlimit_nproc_unpriv_process_zombie_and_reap": -11,
    "rlimit_nproc_unpriv_clone_thread_enforced": -11,
    "rlimit_cpu_soft_sigxcpu_and_hard_sigkill": 9,
    "rlimit_inherited_across_fork": 0,
    "rlimit_rtprio_target_limit_and_rt_downgrade": 0,
    "anti_spec_custom_dir_bind_pt_interp_creds_sched_mlock_rlimit": 0,
    "anti_spec_private_bind_not_visible_to_next_child": -2,
    "fhs_standard_root_files_and_writable_var": 0,
}
DONE = "MLOCK_RLIMIT_DIFF_DONE"
FAILED = "MLOCK_RLIMIT_DIFF_FAILED"
CASE = re.compile(r"CASE ([a-z0-9_]+) = (0|-?[1-9][0-9]*)")
FHS_MARKER = "FHS root write persisted\n"

# _start applies the static PIE's relative relocations without an external loader.
# Keep all relocation targets in the writable segment.
LINKER_SCRIPT = """
ENTRY(_start)
PHDRS {
    headers PT_PHDR PHDRS;
    code PT_LOAD FILEHDR PHDRS FLAGS(5);
    data PT_LOAD FLAGS(6);
    dynamic PT_DYNAMIC FLAGS(6);
}
SECTIONS {
    . = 0x200;
    .text : { KEEP(*(.text.entry)) *(.text .text.*) } :code
    . = ALIGN(4096);
    .rodata : { *(.rodata .rodata.* .srodata .srodata.*) } :data
    .data : { *(.data .data.* .sdata .sdata.* .got .got.*) } :data
    .dynamic : { *(.dynamic) } :data :dynamic
    .rela.dyn : { *(.rela.dyn) } :data
    .bss : { *(.bss .bss.* .sbss .sbss.* COMMON) } :data
}
"""


def parse_cases(output, expected=EXPECTED):
    if FAILED in output:
        raise ValueError("guest assertion failed")
    cases = {}
    order = iter(expected)
    done = False
    for line in output.splitlines():
        if line.startswith(DONE):
            if line != DONE or done:
                raise ValueError(f"invalid or duplicate {DONE}")
            done = True
        elif re.match(r"\s*CASE(?:\s|$)", line):
            match = CASE.fullmatch(line)
            if not match:
                raise ValueError(f"malformed case: {line!r}")
            name, value = match.groups()
            if done or name in cases:
                raise ValueError(f"late or duplicate case: {name}")
            next_name = next(order, None)
            if name != next_name:
                raise ValueError(f"expected case {next_name!r}, got {name!r}")
            cases[name] = int(value)
    if not done:
        raise ValueError(f"missing {DONE}")
    if (missing := next(order, None)) is not None:
        raise ValueError(f"missing case: {missing}")
    return cases


def validate_runs(report, reference_requested):
    focos = report["runs"]["focos"]
    linux = report["runs"].get("linux", {})
    if "cases" in focos and "cases" in linux:
        report["differences_linux_vs_focos"] = differences(linux["cases"], focos["cases"])
    required = [focos, linux] if reference_requested else [focos]
    for record in required:
        if "cases" not in record or record.get("errors"):
            raise ValueError("guest or disk validation failed")
        record["differences_from_expected"] = differences(EXPECTED, record["cases"])
    if any(record["differences_from_expected"] for record in required):
        raise ValueError("guest results differ from the expected contract")
    if report["differences_linux_vs_focos"]:
        raise ValueError("FocOS and Linux results differ")


def sha256(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def build_root(root, linker):
    for directory in (
        "bin", "dev", "etc", "lib", "proc", "sbin", "tmp", "usr/bin", "var/tmp",
        "tmp_work", "ext4_work", "custom_fhs_slot",
    ):
        (root / directory).mkdir(parents=True)
    for path in (root / "tmp", root / "var/tmp"):
        path.chmod(0o1777)
    (root / "etc/passwd").write_text("root:x:0:0:root:/root:/bin/sh\n", encoding="ascii")
    (root / "etc/group").write_text("root:x:0:\n", encoding="ascii")
    linker.write_text(LINKER_SCRIPT, encoding="ascii")
    init = root / "init"
    build_user(
        "mlock_rlimit_diff.rs", init, "-Crelocation-model=pic", "-Clto=fat",
        "-Ccodegen-units=1", "-Clink-arg=-pie", "-Clink-arg=--no-dynamic-linker",
        f"-Clink-arg=-T{linker}",
    )
    init.chmod(0o755)
    elf = subprocess.check_output(
        ["readelf", "-l", "-d", "-r", "-W", str(init)], text=True,
        env={**os.environ, "LC_ALL": "C"},
    )
    relocations = set(re.findall(r"\bR_RISCV_\w+", elf))
    if re.search(r"\b(?:INTERP|NEEDED|TEXTREL)\b", elf) or relocations != {"R_RISCV_RELATIVE"}:
        raise ValueError("expected a self-relocating static init with only relative relocations")
    return init


def check_disks(disks, out, record):
    for disk in disks:
        check = subprocess.run(["e2fsck", "-fn", str(disk)], stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT, text=True, check=False)
        log = out / f"{disk.stem}-e2fsck.log"
        log.write_text(check.stdout, encoding="utf-8")
        record.setdefault("e2fsck", {})[disk.name] = {
            "exit": check.returncode, "log": log.name,
        }
        if check.returncode:
            record["errors"].append(f"e2fsck failed on {disk.name}")
    root = disks[0]
    marker = subprocess.run(
        ["debugfs", "-R", "cat /var/stage2-proof", str(root)],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=False,
    )
    record["root_marker_persisted"] = marker.returncode == 0 and marker.stdout == FHS_MARKER
    if not record["root_marker_persisted"]:
        record["errors"].append("FHS root write did not persist")


def run_guest(name, kernel, command, out, disks=()):
    log = out / f"{name}.log"
    record = {
        "kernel_sha256": sha256(kernel),
        "command": command,
        "serial_log": log.name,
        "errors": [],
    }
    try:
        output, code = capture(command, log)
        record["qemu_exit"] = code
        if name == "focos":
            validate_result(output, code)
            if output.splitlines().count("FocOS init exit=0") != 1:
                raise ValueError("expected one successful FocOS init exit")
            check_disks(disks, out, record)
        else:
            if code != 0:
                raise ValueError(f"Linux QEMU exited with status {code}")
            record["kernel_release"] = linux_release(output)
        record["cases"] = parse_cases(output)
    except (ValueError, OSError) as error:
        record["errors"].append(str(error))
    return record


def run(args):
    args.out.mkdir(parents=True, exist_ok=True)
    evidence = args.out / "result.json"
    report = {
        "result": "FAIL",
        "contract_cases": len(EXPECTED),
        "contract_scope": [
            "VMA locks, VmLck, fork and exec inheritance, prlimit and seven enforced limits",
            "tmpfs and Ext4 file-size limits, custom bind mount and PT_INTERP execution",
            "FocOS writable non-contest Ext4 root and scratch disk integrity after shutdown",
        ],
        "normalization_rules": [
            "Decode serial as UTF-8 with replacement and normalize line endings with splitlines.",
            "Compare ordered CASE records as signed decimal integers. Ignore unrelated serial lines.",
            "Composite cases check all observations in the guest. Compare page accounting and "
            "relative changes, without comparing virtual addresses, PIDs or CPU timestamps.",
        ],
        "differences_linux_vs_focos": None,
        "runs": {},
    }
    try:
        if not ELF.is_file():
            raise ValueError("FocOS ELF missing; run make build")
        if args.linux_kernel and not args.linux_kernel.is_file():
            raise ValueError(f"Linux Image missing: {args.linux_kernel}")
        report["qemu"] = subprocess.check_output(
            ["qemu-system-riscv64", "--version"], text=True,
        ).splitlines()[0]
        with tempfile.TemporaryDirectory(prefix="focos-mlock-rlimit-") as temp:
            work = Path(temp)
            root = work / "root"
            init = build_root(root, work / "init.ld")
            report["init_sha256"] = sha256(init)
            root_disk = work / "focos-root.ext4"
            scratch = work / "focos-scratch.ext4"
            ext4_image(root_disk, "-d", str(root))
            ext4_image(scratch)
            focos = qemu(
                ELF, "-append", "root=/dev/vda init=/init",
                # FocOS enumerates MMIO addresses from low to high.
                *drive(scratch, "scratch"), *drive(root_disk, "root"),
            )
            with ThreadPoolExecutor(max_workers=2) as workers:
                runs = {"focos": workers.submit(
                    run_guest, "focos", ELF, focos, args.out, (root_disk, scratch),
                )}
                if args.linux_kernel:
                    report["reference_linux_module_sha256"] = stage_linux_modules(
                        root, args.linux_kernel, args.linux_modules,
                    )
                    archive = work / "reference.cpio"
                    pack_cpio_tree(root, archive)
                    linux_scratch = work / "linux-scratch.ext4"
                    ext4_image(linux_scratch)
                    linux = qemu(
                        args.linux_kernel, "-initrd", str(archive), "-append",
                        "console=ttyS0 rdinit=/init quiet panic=-1",
                        *drive(linux_scratch, "scratch"),
                    )
                    runs["linux"] = workers.submit(
                        run_guest, "linux", args.linux_kernel, linux, args.out,
                    )
                report["runs"] = {name: future.result() for name, future in runs.items()}
            validate_runs(report, args.linux_kernel is not None)
        report["result"] = "PASS"
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        report["error"] = str(error)
        print(f"FAIL: {error}. See {evidence}", file=sys.stderr)
        return 1
    finally:
        evidence.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    scope = "FocOS vs Linux, 0 differences" if args.linux_kernel else "FocOS"
    print(f"PASS: mlock/RLIMIT {len(EXPECTED)}/{len(EXPECTED)} ({scope}). Evidence: {evidence}")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linux-kernel", type=Path, metavar="Image")
    parser.add_argument("--linux-modules", type=Path, metavar="DIR")
    parser.add_argument("--out", type=Path, default=EVIDENCE_DIR / "mlock-rlimit-diff")
    args = parser.parse_args()
    if args.linux_modules and not args.linux_kernel:
        parser.error("--linux-modules requires --linux-kernel")
    return run(args)


if __name__ == "__main__":
    sys.exit(main())
