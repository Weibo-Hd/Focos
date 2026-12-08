#!/usr/bin/env python3
"""Run the FAT32 read experiment or import VisionFive2 fatbench serial captures."""

import argparse
import csv
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import statistics
import struct
import subprocess
import sys
import tempfile
import uuid

ROOT = Path(__file__).resolve().parents[1]
SECTOR = 512
SECTORS_PER_CLUSTER = 8
CLUSTER = SECTOR * SECTORS_PER_CLUSTER
RESERVED = 32
FAT_SECTORS = 528
TOTAL_SECTORS = 540_672
FIRST_DATA = RESERVED + 2 * FAT_SECTORS
CLUSTERS = (TOTAL_SECTORS - FIRST_DATA) // SECTORS_PER_CLUSTER
CORPUS_BYTES = 4 * 1024 * 1024
CORPUS_SEED = 0x464F_434F_535F_4633
WORKLOAD_SEED = 0x202612080009CAFE
HOT_BYTES = 128 * 1024
MASK = (1 << 64) - 1
WORKLOADS = ("hot_random", "uniform_random", "sequential")
DEFAULT_CURVE = "0,4,8,16,17,64,256,512,1024"
QEMU_NOTE = ("QEMU VirtIO-MMIO validates the cache, telemetry and plotting pipeline. "
             "Board performance requires physical VisionFive2 SD measurements (#2/#3/#6).")
METRICS = (
    "wall_ms", "p50_us", "p95_us", "p99_us", "mean_us", "throughput_mib_s",
    "hit_rate_pct", "cache_read_hits", "cache_read_misses", "cache_evictions",
    "ctrl_read_submissions", "ctrl_read_bytes", "cache_total_bytes",
    "driver_buffer_bytes", "total_software_budget_bytes", "cache_metadata_bytes",
    "cache_data_budget_bytes",
)


def splitmix64(seed):
    while True:
        seed = (seed + 0x9E3779B97F4A7C15) & MASK
        z = ((seed ^ (seed >> 30)) * 0xBF58476D1CE4E5B9) & MASK
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & MASK
        yield z ^ (z >> 31)


def corpus_chunks(size):
    rng = splitmix64(CORPUS_SEED)
    while size:
        length = min(size, 65536)
        yield b"".join(struct.pack("<Q", next(rng)) for _ in range((length + 7) // 8))[:length]
        size -= length


def sha256_file(path):
    with open(path, "rb") as file:
        digest = hashlib.sha256()
        for chunk in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(chunk)
        return digest.hexdigest()


def build_fat32_image(path, corpus_bytes=CORPUS_BYTES):
    """Build a sparse superfloppy image and return its logical contents' hashes."""
    corpus_clusters = (corpus_bytes + CLUSTER - 1) // CLUSTER
    if not 0 < corpus_clusters <= CLUSTERS - 2:
        raise ValueError("corpus size must leave space for the root and a free cluster")

    boot = bytearray(SECTOR)
    boot[:11] = b"\xeb\x58\x90FOCOS1.0"
    struct.pack_into("<HBHBHHBHHHII", boot, 11, SECTOR, SECTORS_PER_CLUSTER,
                     RESERVED, 2, 0, 0, 0xF8, 0, 63, 255, 0, TOTAL_SECTORS)
    struct.pack_into("<IHHIHH", boot, 36, FAT_SECTORS, 0, 0, 2, 1, 6)
    struct.pack_into("<BBBI11s8s", boot, 64, 0x80, 0, 0x29, 0x20261208,
                     b"FOCOS_BENCH", b"FAT32   ")
    boot[510:] = b"\x55\xaa"

    fsinfo = bytearray(SECTOR)
    struct.pack_into("<I", fsinfo, 0, 0x41615252)
    struct.pack_into("<III", fsinfo, 484, 0x61417272,
                     CLUSTERS - 1 - corpus_clusters, 3 + corpus_clusters)
    struct.pack_into("<I", fsinfo, 508, 0xAA550000)

    fat = bytearray(FAT_SECTORS * SECTOR)
    struct.pack_into("<III", fat, 0, 0x0FFFFFF8, 0x0FFFFFFF, 0x0FFFFFFF)
    last_cluster = corpus_clusters + 2
    for cluster in range(3, last_cluster):
        struct.pack_into("<I", fat, cluster * 4, cluster + 1)
    struct.pack_into("<I", fat, last_cluster * 4, 0x0FFFFFFF)

    directory = bytearray(CLUSTER)
    dos_date = ((2026 - 1980) << 9) | (12 << 5) | 8
    struct.pack_into("<11sBBB7HI", directory, 0, b"CORPUS  BIN", 0x20, 0x18,
                     0, 0, dos_date, dos_date, 0, 0, dos_date, 3, corpus_bytes)
    # dosfsck expects the BPB volume label to have a matching root entry.
    struct.pack_into("<11sB", directory, 32, b"FOCOS_BENCH", 0x08)

    corpus_hash = hashlib.sha256()
    with open(path, "wb") as image:
        image.truncate(TOTAL_SECTORS * SECTOR)
        for sector in (0, 6):
            image.seek(sector * SECTOR)
            image.write(boot)
            image.write(fsinfo)
        image.seek(RESERVED * SECTOR)
        image.write(fat)
        image.write(fat)
        image.write(directory)
        for chunk in corpus_chunks(corpus_bytes):
            image.write(chunk)
            corpus_hash.update(chunk)

    fsck = shutil.which("fsck.vfat") or next(
        (p for p in ("/usr/sbin/fsck.vfat", "/sbin/fsck.vfat") if os.access(p, os.X_OK)),
        None,
    )
    if fsck:
        check = subprocess.run([fsck, "-n", os.fspath(path)], capture_output=True, text=True)
        if check.returncode:
            raise ValueError(f"fsck.vfat -n failed ({check.returncode}):\n{check.stdout}{check.stderr}")

    return {
        "image_bytes": TOTAL_SECTORS * SECTOR,
        "image_sha256": sha256_file(path),
        "corpus_bytes": corpus_bytes,
        "corpus_sha256": corpus_hash.hexdigest(),
        "bytes_per_sector": SECTOR,
        "sectors_per_cluster": SECTORS_PER_CLUSTER,
        "cluster_bytes": CLUSTER,
        "fatsz32": FAT_SECTORS,
        "count_of_clusters": CLUSTERS,
        # The corpus starts at FAT entry 3, so 1024 entries occupy parts of 9 sectors.
        "corpus_fat_sectors": last_cluster * 4 // SECTOR + 1,
        "corpus_data_sectors": (corpus_bytes + SECTOR - 1) // SECTOR,
        "fsck_vfat_verified": bool(fsck),
    }


def workload_offsets(workload, requests, req_bytes, file_bytes=CORPUS_BYTES,
                     hot_bytes=HOT_BYTES, seed=WORKLOAD_SEED):
    total = file_bytes // req_bytes
    hot = min(total, max(1, hot_bytes // req_bytes))
    rng = splitmix64(seed)
    for index in range(requests):
        if workload == "sequential":
            block = index % total
        elif workload == "uniform_random":
            block = next(rng) % total
        elif workload == "hot_random":
            pick_hot = next(rng) % 10 < 9
            block = next(rng) % (hot if pick_hot else total)
        else:
            raise ValueError(f"unknown workload {workload!r}")
        yield block * req_bytes


def boundary_checksum(corpus, offsets, req_bytes):
    checksum = 0xCBF29CE484222325
    for offset in offsets:
        for start in range(offset, offset + req_bytes, SECTOR):
            for byte in (corpus[start], corpus[start + SECTOR - 1]):
                checksum = ((checksum ^ byte) * 0x100000001B3) & MASK
    return f"0x{checksum:016x}"


def interleaved_schedule(rounds, b0_blocks, b1_blocks):
    pair = (("B0", b0_blocks), ("B1", b1_blocks))
    return [(number, label, blocks) for number in range(1, rounds + 1)
            for label, blocks in (pair if number % 2 else pair[::-1])]


def capacity_schedule(rounds, capacities):
    for number in range(1, rounds + 1):
        shift = (number - 1) % len(capacities)
        for blocks in capacities[shift:] + capacities[:shift]:
            yield number, f"C{blocks}", blocks


def validate_result(result, expected_checksum):
    checks = {
        "checksum": expected_checksum,
        "cache_read_requests": result["cache_read_hits"] + result["cache_read_misses"],
        "ctrl_read_submissions": result["cache_read_misses"],
        "ctrl_read_bytes": result["ctrl_read_submissions"] * SECTOR,
        "ctrl_failures": 0,
    }
    for field, expected in checks.items():
        if result[field] != expected:
            raise ValueError(f"{field}: expected {expected}, got {result[field]}")


def parse_serial(serial):
    """Retain completion boundaries, including for concatenated serial captures."""
    batch = []
    for line in serial.splitlines():
        if line.startswith("FATBENCH_RESULT "):
            batch.append(json.loads(line.removeprefix("FATBENCH_RESULT ")))
        elif line.strip() == "FATBENCH_DONE":
            if not batch:
                raise ValueError("FATBENCH_DONE without results")
            yield batch
            batch = []
        elif "fatbench failed errno=" in line:
            raise ValueError(line.strip())
    if batch:
        raise ValueError("serial capture ended before FATBENCH_DONE")


def collect_batch(batch, schedule_entry, sequence, params, checksums):
    number, label, blocks = schedule_entry
    if [row["workload"] for row in batch] != list(WORKLOADS):
        raise ValueError(f"run {sequence}: expected workloads {WORKLOADS}")
    for result in batch:
        for field, expected in {
            "round": number, "bcache_blocks": blocks, "cache_capacity_blocks": blocks,
            **params,
        }.items():
            if result[field] != expected:
                raise ValueError(f"run {sequence}: {field} expected {expected}, got {result[field]}")
        validate_result(result, checksums[result["workload"]])
        wall_ns = result["wall_ns"]
        yield {
            **result, "execution_seq": sequence, "config_label": label,
            "wall_ms": wall_ns / 1e6,
            **{f"{key}_us": result[f"{key}_ns"] / 1000 for key in ("p50", "p95", "p99", "mean")},
            "throughput_mib_s": (params["requests"] * params["req_bytes"] * 1e9
                                 / (wall_ns * 2**20)),
            "hit_rate_pct": 100 * result["cache_read_hits"] / result["cache_read_requests"],
        }


def distribution(values):
    if len(values) == 1:
        low = high = values[0]
    else:
        low, _, high = statistics.quantiles(values, n=4, method="inclusive")
    return {"median": statistics.median(values), "q25": low, "q75": high, "iqr": high - low}


def aggregate_summary(rows, group="config_label"):
    groups = {}
    for row in rows:
        groups.setdefault((row["workload"], row[group]), []).append(row)
    summary = [{
        "workload": workload, group: label, "bcache_blocks": samples[0]["bcache_blocks"],
        "n_rounds": len(samples),
        **{metric: distribution([row[metric] for row in samples]) for metric in METRICS},
    } for (workload, label), samples in groups.items()]
    if group == "config_label":
        indexed = {(row["workload"], row[group]): row for row in summary}
        for row in summary:
            baseline = indexed[(row["workload"], "B0")]
            reads = baseline["ctrl_read_submissions"]["median"]
            latency = row["p50_us"]["median"]
            row["submission_reduction_pct"] = (
                100 * (1 - row["ctrl_read_submissions"]["median"] / reads) if reads else None
            )
            row["p50_speedup_ratio"] = baseline["p50_us"]["median"] / latency if latency else None
    return summary


def command_output(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def qemu_command(qemu, kernel, image, device, number, blocks, params):
    return [
        qemu, "-machine", "virt", "-bios", "default", "-m", "128M", "-smp", "1",
        "-nographic", "-no-reboot",
        "-drive", f"file={str(image).replace(',', ',,')},if=none,format=raw,id=x0,readonly=on",
        "-device", "virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0",
        "-append", (f"focos.bcache={blocks} rdinit=/sbin/fatbench -- --dev={device} "
                    f"--file=corpus.bin --workload=all --bcache={blocks} --round={number} "
                    f"--requests={params['requests']} --req-bytes={params['req_bytes']} "
                    f"--seed={params['seed']}"),
        "-kernel", str(kernel),
    ]


def run_qemu(command, timeout, failure_log):
    try:
        vm = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                            timeout=timeout)
    except subprocess.TimeoutExpired as error:
        failure_log.write_bytes(error.stdout or b"")
        raise ValueError(f"QEMU timed out after {timeout}s. See {failure_log}") from error
    serial = vm.stdout.decode("utf-8", errors="replace")
    try:
        if vm.returncode:
            raise ValueError(f"QEMU exited {vm.returncode}")
        batches = list(parse_serial(serial))
        if len(batches) != 1:
            raise ValueError(f"expected one completed QEMU batch, got {len(batches)}")
        match = re.search(r"FocOS RAM: .*timebase: (\d+) Hz", serial)
        if not match:
            raise ValueError("missing QEMU timebase")
        return batches[0], int(match[1]), serial
    except (ValueError, TypeError) as error:
        failure_log.write_text(serial, encoding="utf-8")
        raise ValueError(f"{error}. See {failure_log}") from error


def import_batches(paths):
    for path in paths:
        yield from parse_serial(path.read_text(encoding="utf-8", errors="replace"))


def execute(args, image, image_meta):
    params = {"requests": args.requests, "req_bytes": args.req_bytes, "file_bytes": CORPUS_BYTES,
              "hot_bytes": HOT_BYTES, "seed": f"0x{WORKLOAD_SEED:016x}"}
    with image.open("rb") as file:
        file.seek((FIRST_DATA + SECTORS_PER_CLUSTER) * SECTOR)
        corpus = file.read(CORPUS_BYTES)
    checksums = {workload: boundary_checksum(
        corpus, workload_offsets(workload, args.requests, args.req_bytes), args.req_bytes
    ) for workload in WORKLOADS}
    schedules = [interleaved_schedule(args.rounds, args.b0_blocks, args.b1_blocks),
                 list(capacity_schedule(args.curve_rounds, args.capacity_curve))]
    external = bool(args.from_serial_log)
    metadata = {
        "run_id": str(uuid.uuid4()),
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "git_sha": None, "git_dirty": None, "kernel_elf_sha256": None,
        "fatbench_elf_sha256": None, "rustc_version": None, "qemu_version": None,
        "environment": "visionfive2" if external else "qemu_riscv64_virt",
        "board_note": ("VisionFive2 serial import. Board conditions are operator-supplied."
                       if external else QEMU_NOTE),
        "cpu_smp": None, "memory_limit": None, "timebase_hz": None,
        "medium": "VisionFive2 SD (serial import)" if external else "virtio-blk-device (host raw image)",
        "medium_controller": None,
        "cache_layer_controls": {
            "application": "Single-threaded pread64; no application cache or warmup",
            "vfs_fat32": "Read-only remount and open for each workload; no FAT chain cache",
            "public_block_cache": "Set capacity before mount, cold reset after mount/open, write-through LRU",
            "kernel_driver": None,
            "host_os_medium": None,
        },
        "timing_boundary": {
            "request": "CLOCK_MONOTONIC around pread64",
            "wall": "CLOCK_MONOTONIC across request loop including offset generation and checksum",
            "excluded": "Mount/open, cold reset, stat collection, close/unmount and serial output",
        },
        "image": image_meta,
        "workload_params": {**params, "workloads": WORKLOADS, "concurrency": 1,
                            "expected_checksums": checksums},
        "schedule": {"primary": schedules[0], "capacity_curve": schedules[1]},
        "summary_method": "Median and inclusive interpolated quartiles across rounds; IQR = q75 - q25",
        "ctrl_read_submissions_label": "Host-to-controller read submissions (主机向控制器提交读请求数)",
    }
    if external:
        metadata["image_provenance"] = "Locally generated reference; serial checksum verifies sampled bytes"
        metadata["serial_sources"] = [
            {"name": path.name, "sha256": sha256_file(path)}
            for path in args.from_serial_log + args.curve_serial_log
        ]
        if args.serial_metadata:
            supplied = json.loads(args.serial_metadata.read_text(encoding="utf-8"))
            for field in ("git_sha", "git_dirty", "kernel_elf_sha256", "fatbench_elf_sha256",
                          "rustc_version", "cpu_smp", "memory_limit", "timebase_hz",
                          "medium_controller", "cache_layer_controls"):
                if field in supplied:
                    metadata[field] = supplied[field]
    else:
        subprocess.run(["make", "build"], cwd=ROOT, check=True)
        target = ROOT / os.environ.get("CARGO_TARGET_DIR", "target")
        kernel = target / "riscv64gc-unknown-none-elf/release/focos-kernel"
        metadata.update(
            git_sha=command_output("git", "rev-parse", "HEAD"),
            git_dirty=bool(command_output("git", "status", "--porcelain")),
            kernel_elf_sha256=sha256_file(kernel),
            fatbench_elf_sha256=sha256_file(target / "user/fatbench"),
            rustc_version=command_output("rustc", "-vV"),
            qemu_version=command_output(args.qemu, "--version"),
            cpu_smp=1, memory_limit="128 MiB",
            medium_controller="VirtIO-MMIO / virtio-blk-device / read-only raw drive / QEMU default BIOS",
        )
        metadata["cache_layer_controls"].update(
            kernel_driver="VirtIOBlock DMA/bounce buffers; driver cache and readahead disabled",
            host_os_medium="Host page cache and storage caches left in their default state",
        )
        metadata["qemu_command_template"] = qemu_command(
            args.qemu, "<kernel>", "<image>", args.device, "<round>", "<blocks>", params
        )

    sequence = 0
    results = []
    for schedule, paths in zip(schedules, (args.from_serial_log, args.curve_serial_log)):
        imported = iter(import_batches(paths))
        rows = []
        for entry in schedule:
            sequence += 1
            if external:
                batch = next(imported, None)
                if batch is None:
                    raise ValueError(f"serial capture missing batch for {entry}")
                rows.extend(collect_batch(batch, entry, sequence, params, checksums))
            else:
                failure_log = args.out_dir / f"qemu-failure-{sequence}.log"
                number, _, blocks = entry
                command = qemu_command(args.qemu, kernel, image, args.device, number, blocks, params)
                batch, hz, serial = run_qemu(command, args.timeout, failure_log)
                try:
                    if metadata["timebase_hz"] not in (None, hz):
                        raise ValueError(f"QEMU timebase changed to {hz} Hz")
                    metadata["timebase_hz"] = hz
                    rows.extend(collect_batch(batch, entry, sequence, params, checksums))
                except (KeyError, TypeError, ValueError, ZeroDivisionError):
                    failure_log.write_text(serial, encoding="utf-8")
                    raise
        if external and next(imported, None) is not None:
            raise ValueError("serial capture contains extra completed batches")
        results.append(rows)
    if not external and sha256_file(image) != image_meta["image_sha256"]:
        raise ValueError("QEMU image hash changed")
    paired, curve = results
    return {"protocol_metadata": metadata, "paired_rounds": paired,
            "summary": aggregate_summary(paired), "capacity_curve_rounds": curve,
            "capacity_curve_summary": aggregate_summary(curve, "bcache_blocks")}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=7)
    parser.add_argument("--b0-blocks", type=int, default=0)
    parser.add_argument("--b1-blocks", type=int, default=512)
    parser.add_argument("--requests", type=int, default=1024)
    parser.add_argument("--req-bytes", type=int, default=4096)
    parser.add_argument("--capacity-curve", help="comma-separated capacities; 'none' disables")
    parser.add_argument("--curve-rounds", type=int, default=7)
    parser.add_argument("--qemu", default="qemu-system-riscv64")
    parser.add_argument("--timeout", type=float, default=30, help="seconds per QEMU process")
    parser.add_argument("--device", default="vda", help="QEMU guest block device name")
    parser.add_argument("--from-serial-log", type=Path, action="append", default=[],
                        help="import VisionFive2 primary captures in AB/BA order (repeatable)")
    parser.add_argument("--curve-serial-log", type=Path, action="append", default=[],
                        help="import capacity captures in rotated order (repeatable)")
    parser.add_argument("--serial-metadata", type=Path,
                        help="JSON with board, build, and cache-control metadata for serial import")
    args = parser.parse_args()
    if (args.curve_serial_log or args.serial_metadata) and not args.from_serial_log:
        parser.error("serial metadata and capacity captures require --from-serial-log")
    capacities = args.capacity_curve
    if capacities is None:
        capacities = "none" if args.from_serial_log and not args.curve_serial_log else DEFAULT_CURVE
    try:
        args.capacity_curve = [] if capacities == "none" else [int(part) for part in capacities.split(",")]
    except ValueError:
        parser.error("--capacity-curve must be 'none' or comma-separated integers")
    if args.rounds < 1 or args.curve_rounds < 1 or args.timeout <= 0:
        parser.error("rounds and timeout must be positive")
    if not 1 <= args.requests <= 4096 or not SECTOR <= args.req_bytes <= 16384 or args.req_bytes % SECTOR:
        parser.error("requests must be in 1..4096; req-bytes must be a multiple of 512 in 512..16384")
    if (any(not 0 <= blocks <= 16384 for blocks in [args.b0_blocks, args.b1_blocks, *args.capacity_curve])
            or len(set(args.capacity_curve)) != len(args.capacity_curve)):
        parser.error("capacities must be in 0..16384 and capacity-curve entries must be unique")
    try:
        args.out_dir.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="fat32-cache-") as tmp:
            image = Path(tmp) / "corpus.img"
            result = execute(args, image, build_fat32_image(image))
        rows = [{**row, "experiment": kind} for key, kind in
                (("paired_rounds", "primary"), ("capacity_curve_rounds", "capacity_curve"))
                for row in result[key]]
        with (args.out_dir / "rounds.csv").open("w", encoding="utf-8", newline="") as file:
            writer = csv.DictWriter(file, fieldnames=list(rows[0]), lineterminator="\n")
            writer.writeheader()
            writer.writerows(rows)
        (args.out_dir / "results.json").write_text(
            json.dumps(result, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
        )
        print(f"Wrote {len(rows)} workload rows to {args.out_dir}")
    except (OSError, ValueError, KeyError, TypeError, ZeroDivisionError, subprocess.SubprocessError) as error:
        print(f"fat32 cache experiment: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
