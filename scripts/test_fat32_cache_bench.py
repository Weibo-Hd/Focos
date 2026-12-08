"""Fast host-side tests for FAT32 image generation, measurement checks and plots."""

import hashlib
import json
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET

if __package__:
    from . import fat32_cache_bench as bench
else:
    import fat32_cache_bench as bench


class Fat32ExperimentTests(unittest.TestCase):
    def test_image_is_deterministic_and_has_valid_fat32_geometry(self):
        with tempfile.TemporaryDirectory() as tmp:
            image, duplicate = (Path(tmp) / name for name in ("a.img", "b.img"))
            metadata = bench.build_fat32_image(image)
            self.assertEqual(metadata, bench.build_fat32_image(duplicate))
            self.assertEqual(image.stat().st_size, 264 * 2**20)
            self.assertGreaterEqual(metadata["count_of_clusters"], 65_525)
            self.assertEqual(metadata["corpus_fat_sectors"], 9)
            with image.open("rb") as file:
                boot = file.read(512)
                fsinfo = file.read(512)
                file.seek(6 * 512)
                self.assertEqual(file.read(1024), boot + fsinfo)
                self.assertEqual(boot[:11], b"\xeb\x58\x90FOCOS1.0")
                self.assertEqual(struct.unpack_from("<HBHB", boot, 11), (512, 8, 32, 2))
                self.assertEqual(struct.unpack_from("<IIHHIHH", boot, 32),
                                 (540672, 528, 0, 0, 2, 1, 6))
                self.assertEqual(boot[67:90], struct.pack("<I", 0x20261208) + b"FOCOS_BENCHFAT32   ")
                self.assertEqual(boot[510:], b"\x55\xaa")
                self.assertEqual(struct.unpack_from("<I", fsinfo), (0x41615252,))
                self.assertEqual(struct.unpack_from("<III", fsinfo, 484),
                                 (0x61417272, 66423, 1027))
                self.assertEqual(struct.unpack_from("<I", fsinfo, 508), (0xAA550000,))
                file.seek(32 * 512)
                fat = file.read(528 * 512)
                self.assertEqual(fat, file.read(528 * 512))
                self.assertEqual(struct.unpack_from("<4I", fat),
                                 (0x0FFFFFF8, 0x0FFFFFFF, 0x0FFFFFFF, 4))
                self.assertEqual(struct.unpack_from("<2I", fat, 1025 * 4), (1026, 0x0FFFFFFF))
                self.assertEqual(file.read(32)[:13], b"CORPUS  BIN\x20\x18")
                file.seek(1096 * 512)
                corpus = file.read(bench.CORPUS_BYTES)
                self.assertEqual(hashlib.sha256(corpus).hexdigest(), metadata["corpus_sha256"])
                for workload, checksum in zip(bench.WORKLOADS, (
                    "0xe53434c595e57530", "0xfb7403b60baff626", "0x76cf09be2d47b5b8"
                )):
                    offsets = bench.workload_offsets(workload, 1024, 4096)
                    self.assertEqual(bench.boundary_checksum(corpus, offsets, 4096), checksum)

    def test_interleaved_schedules(self):
        schedule = bench.interleaved_schedule(7, 0, 512)
        self.assertEqual(len(schedule), 14)
        for number in range(1, 8):
            pair = [(number, "B0", 0), (number, "B1", 512)]
            self.assertEqual(schedule[2 * number - 2:2 * number],
                             pair if number % 2 else pair[::-1])
        curve = list(bench.capacity_schedule(3, [0, 4, 8]))
        self.assertEqual([blocks for _, _, blocks in curve], [0, 4, 8, 4, 8, 0, 8, 0, 4])

    def test_reference_random_and_sequential_offsets(self):
        self.assertEqual(next(bench.splitmix64(0)), 0xE220A8397B1DCDAF)
        expected = ([102400, 102400, 12288, 102400], [1884160, 4034560, 1290240, 102400],
                    [0, 4096, 8192, 12288])
        for workload, offsets in zip(bench.WORKLOADS, expected):
            self.assertEqual(list(bench.workload_offsets(workload, 4, 4096)), offsets)
        self.assertEqual(list(bench.workload_offsets("sequential", 3, 4096, file_bytes=8192)),
                         [0, 4096, 0])

    def test_conservation_and_serial_completion(self):
        checksum = "0x0000000000000001"
        row = {"checksum": checksum, "cache_read_requests": 10, "cache_read_hits": 6,
               "cache_read_misses": 4, "ctrl_read_submissions": 4,
               "ctrl_read_bytes": 2048, "ctrl_failures": 0}
        bench.validate_result(row, checksum)
        for field, value in (("checksum", "bad"), ("cache_read_requests", 11),
                             ("ctrl_read_submissions", 5), ("ctrl_read_bytes", 2049),
                             ("ctrl_failures", 1)):
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, field):
                bench.validate_result({**row, field: value}, checksum)
        serial = "console noise\r\nFATBENCH_RESULT " + json.dumps(row) + "\r\n"
        complete = serial + "FATBENCH_DONE\r\n"
        self.assertEqual(list(bench.parse_serial(complete * 2)), [[row], [row]])
        with self.assertRaisesRegex(ValueError, "before FATBENCH_DONE"):
            list(bench.parse_serial(serial))

    def test_round_aggregation(self):
        rows = [{"workload": "hot_random", "config_label": label, "bcache_blocks": blocks,
                 **dict.fromkeys(bench.METRICS, sample * factor)}
                for label, blocks, factor in (("B0", 0, 2), ("B1", 512, 1))
                for sample in range(1, 8)]
        baseline, cached = bench.aggregate_summary(rows)
        self.assertEqual(baseline["n_rounds"], 7)
        self.assertEqual(cached["wall_ms"], {"median": 4, "q25": 2.5, "q75": 5.5, "iqr": 3})
        self.assertEqual(cached["submission_reduction_pct"], 50)
        self.assertEqual(cached["p50_speedup_ratio"], 2)

    def test_plot_cli_writes_reproducible_svg_files(self):
        rows = [{"workload": workload, "config_label": label, "bcache_blocks": blocks,
                 **dict.fromkeys(bench.METRICS, sample)}
                for workload in bench.WORKLOADS
                for label, blocks in (("B0", 0), ("B1", 512))
                for sample in range(1, 8)]
        fixture = {
            "protocol_metadata": {
                "environment": "qemu_riscv64_virt", "git_sha": "0123456789abcdef",
                "workload_params": {"requests": 1024, "req_bytes": 4096, "file_bytes": 4194304},
                "image": {"corpus_bytes": 4194304, "corpus_fat_sectors": 9,
                          "corpus_data_sectors": 8192},
            },
            "summary": bench.aggregate_summary(rows),
            "capacity_curve_summary": bench.aggregate_summary(rows, "bcache_blocks"),
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "fixture.json"
            source.write_text(json.dumps(fixture), encoding="utf-8")
            script = Path(__file__).with_name("plot_fat32_cache.py")
            for destination in ("first", "second"):
                subprocess.run([sys.executable, "-B", str(script), "--input", str(source),
                                "--out-dir", str(root / destination)], check=True)
            for name, labels in {
                "comparison": ("Per-request latency", "µs", "p95", "KiB", "hit rate"),
                "capacity-curve": ("Round wall time", "ms per round", "blocks", "KiB"),
            }.items():
                filename = f"fat32-cache-qemu-{name}.svg"
                svg = (root / "first" / filename).read_bytes()
                self.assertEqual(svg, (root / "second" / filename).read_bytes())
                tree = ET.fromstring(svg)
                self.assertEqual(tree.tag, "{http://www.w3.org/2000/svg}svg")
                text = " ".join(tree.itertext())
                for label in (*labels, "QEMU RISC-V virt", "VisionFive2 SD", "n=7",
                              "512 B block requests", "Host-to-controller read submissions", "IQR"):
                    self.assertIn(label, text)
                self.assertTrue(tree.findall(".//*[@class='iqr-error-bar']"))


if __name__ == "__main__":
    unittest.main()
