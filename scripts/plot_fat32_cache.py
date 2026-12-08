#!/usr/bin/env python3
"""Regenerate FAT32 cache experiment SVGs with the Python standard library."""

import argparse
from html import escape
import json
from pathlib import Path
import math

WIDTH = 1160
B0 = "#4c78a8"
B1 = "#f58518"
TEAL = "#2a9d8f"
INK = "#182636"
MUTED = "#4e5f70"
GRID = "#dce5ee"
WORKLOADS = {
    "hot_random": ("Hot random", TEAL),
    "uniform_random": ("Uniform random", B0),
    "sequential": ("Sequential", B1),
}


class Svg:
    def __init__(self, height, title):
        self.items = [
            f'<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{height}" '
            f'viewBox="0 0 {WIDTH} {height}" role="img">',
            f"<title>{escape(title)}</title>",
            '<g font-family="system-ui, sans-serif" font-variant-numeric="tabular-nums">',
        ]
        self.rect(0, 0, WIDTH, height, "#f7fafc")
        self.text(32, 40, title, size=27, bold=True)

    def text(self, x, y, label, size=12, color=INK, anchor="start", bold=False):
        self.items.append(
            f'<text x="{x:.2f}" y="{y:.2f}" fill="{color}" font-size="{size}" '
            f'text-anchor="{anchor}" font-weight="{700 if bold else 400}">{escape(str(label))}</text>'
        )

    def rect(self, x, y, width, height, color, radius=0):
        self.items.append(
            f'<rect x="{x:.2f}" y="{y:.2f}" width="{width:.2f}" height="{height:.2f}" '
            f'fill="{color}" rx="{radius}"/>'
        )

    def line(self, x1, y1, x2, y2, color, width=1, css_class=""):
        self.items.append(
            f'<line x1="{x1:.2f}" y1="{y1:.2f}" x2="{x2:.2f}" y2="{y2:.2f}" '
            f'stroke="{color}" stroke-width="{width}" class="{css_class}"/>'
        )

    def dot(self, x, y, color):
        self.items.append(f'<circle cx="{x:.2f}" cy="{y:.2f}" r="3.5" fill="{color}"/>')

    def whisker(self, x, high, low, color):
        self.line(x, high, x, low, color, 1.5, "iqr-error-bar")
        for y in (high, low):
            self.line(x - 4, y, x + 4, y, color, 1.5, "iqr-error-bar")

    def write(self, path):
        path.write_text("\n".join([*self.items, "</g>", "</svg>", ""]), encoding="utf-8")


def header(svg, meta, sample_count, schedule):
    image = meta["image"]
    params = meta["workload_params"]
    if meta["environment"] == "qemu_riscv64_virt":
        environment = ("QEMU RISC-V virt (128M, 1 hart, VirtIO-MMIO) · Pipeline baseline only "
                       "· Physical VisionFive2 SD measurements pending #2/#3/#6")
    else:
        environment = "VisionFive2 SD · Imported serial results"
    svg.text(32, 64, environment, color=MUTED)
    commit = (meta.get("git_sha") or "unrecorded")[:12]
    dirty = " + working-tree changes" if meta.get("git_dirty") else ""
    svg.text(32, 85, f"Commit {commit}{dirty}  ·  n={sample_count} {schedule} rounds "
             f"× {params['requests']} pread64({params['req_bytes'] / 1024:g} KiB) req/round  ·  "
             f"corpus={image['corpus_bytes'] / 2**20:g} MiB "
             f"({image['corpus_fat_sectors']} FAT sectors + {image['corpus_data_sectors']} data sectors)",
             color=MUTED)


def panel(svg, x, width, height, title, unit):
    svg.rect(x, 104, width, height, "#ffffff", 12)
    svg.text(x + 15, 131, title, size=15, bold=True)
    svg.text(x + 15, 152, unit, color=MUTED)


def axis(svg, left, right, top, bottom, limit):
    target_step = limit / 4 or 1
    magnitude = 10 ** math.floor(math.log10(target_step))
    step = next(scale * magnitude for scale in (1, 2, 2.5, 5, 10)
                if scale * magnitude >= target_step)
    scale_max = 4 * step

    def y(value):
        return bottom - value / scale_max * (bottom - top)

    for index in range(5):
        value = index * step
        svg.line(left, y(value), right, y(value), GRID)
        svg.text(left - 7, y(value) + 4, f"{value:,.4g}" if value < 1 else f"{value:,.2f}".rstrip("0").rstrip("."),
                 size=10, color=MUTED, anchor="end")
    return y


def legend(svg, x, y, color, label):
    svg.rect(x, y - 9, 12, 9, color, 2)
    svg.text(x + 18, y, label, color=MUTED)


def comparison(data, path):
    summary = {(row["workload"], row["config_label"]): row for row in data["summary"]}
    values = list(summary.values())
    svg = Svg(518, "FAT32 block cache · paired comparison")
    header(svg, data["protocol_metadata"], values[0]["n_rounds"], "interleaved")
    b0, b1 = (summary[("hot_random", label)]["bcache_blocks"] for label in ("B0", "B1"))
    legend(svg, 36, 489, B0, f"B0 · {b0} blocks" + (" (bypass)" if not b0 else ""))
    legend(svg, 206, 489, B1, f"B1 · {b1} blocks" + (" (write-through LRU)" if b1 else ""))
    svg.text(465, 489, "Counters measure host controller submissions, not media-internal I/O.",
             color=MUTED)

    for x, title, unit in [
        (24, "Per-request latency", "µs per pread64"),
        (400, "Host-to-controller read submissions", "512 B block requests per round"),
        (776, "Total software storage buffer budget", "KiB · hit rate above bars"),
    ]:
        panel(svg, x, 360, 354, title, unit)

    top, bottom = 175, 361
    latency_y = axis(svg, 78, 370, top, bottom, max(row["p95_us"]["q75"] for row in values))
    reads_y = axis(svg, 459, 746, top, bottom, max(
        row["ctrl_read_submissions"]["median"] + row["cache_read_hits"]["median"]
        for row in values
    ))
    memory_y = axis(svg, 833, 1122, top, bottom, max(
        row["total_software_budget_bytes"]["median"] / 1024 for row in values
    ))
    for index, (workload, (name, _)) in enumerate(WORKLOADS.items()):
        center = 125 + index * 97
        for panel_offset in (0, 376, 752):
            svg.text(center + panel_offset, 384, name, size=11, anchor="middle")
        for label, color, offset in (("B0", B0, -16), ("B1", B1, 16)):
            row = summary[workload, label]
            x = center + offset
            p50 = row["p50_us"]
            p95 = row["p95_us"]["median"]
            y = latency_y(p50["median"])
            svg.rect(x - 11, y, 22, bottom - y, color)
            svg.whisker(x, latency_y(p50["q75"]), latency_y(p50["q25"]), INK)
            svg.dot(x, latency_y(p95), color)

            reads_x = x + 376
            reads = row["ctrl_read_submissions"]
            hits = row["cache_read_hits"]["median"]
            y = reads_y(reads["median"])
            svg.rect(reads_x - 11, y, 22, bottom - y, color)
            svg.rect(reads_x - 11, reads_y(reads["median"] + hits), 22, y - reads_y(reads["median"] + hits), "#b3d9cf")
            svg.whisker(reads_x, reads_y(reads["q75"]), reads_y(reads["q25"]), INK)

            memory_x = x + 752
            total = 0
            for key, fill in (("driver_buffer_bytes", "#6d8198"), ("cache_metadata_bytes", "#8d6bb1"),
                              ("cache_data_budget_bytes", TEAL)):
                last = total
                total += row[key]["median"] / 1024
                svg.rect(memory_x - 11, memory_y(total), 22, memory_y(last) - memory_y(total), fill)
            svg.text(memory_x, memory_y(total) - 8, f"{row['hit_rate_pct']['median']:.0f}%",
                     size=10, anchor="middle")

    svg.text(40, 423, "Bars · median p50   • · median p95", color=MUTED)
    svg.text(40, 442, "Whiskers · p50 Q25–Q75 (IQR)", color=MUTED)
    legend(svg, 416, 423, "#b3d9cf", "Cache hits that avoided a submission")
    svg.text(416, 442, "Whiskers · submissions Q25–Q75 (IQR)", color=MUTED)
    legend(svg, 792, 423, "#6d8198", "Driver DMA + bounce")
    legend(svg, 970, 423, "#8d6bb1", "Hash / LRU metadata")
    legend(svg, 792, 442, TEAL, "Block cache data budget")
    svg.write(path)


def curve_notes(indexed, meta):
    def get(workload, capacity, key):
        row = indexed.get((workload, capacity))
        return row[key]["median"] if row else None

    def reduction(workload, capacity):
        baseline = get(workload, 0, "ctrl_read_submissions")
        reads = get(workload, capacity, "ctrl_read_submissions")
        return 100 * (1 - reads / baseline) if baseline and reads is not None else None

    notes = []
    params = meta["workload_params"]
    if get("sequential", 16, "hit_rate_pct") == 0:
        notes.append("4–16 blocks (2–8 KiB) · < 17 blocks (9 FAT + 8 data/req): cyclic LRU thrashing yields 0% hits.")
    elif get("hot_random", 4, "hit_rate_pct") == 0:
        notes.append("4 blocks (2 KiB) · Cycling through FAT and data in LRU yields 0% hot-read hits.")
    # These landmarks describe the default workload and generated layout.
    if params["req_bytes"] == 4096 and params["file_bytes"] == 4194304:
        cliff = reduction("sequential", 17)
        if cliff is not None:
            notes.append(f"17 blocks (8.5 KiB) · Pins all 9 FAT sectors across 8-sector reads (-{cliff:.1f}% submissions).")
        else:
            sequential = reduction("sequential", 64)
            if sequential is not None:
                notes.append(f"64 blocks (32 KiB) · Sequential submission reduction reaches {sequential:.1f}%.")
    hot, sequential = reduction("hot_random", 512), reduction("sequential", 512)
    if hot is not None and sequential is not None:
        notes.append(f"512 blocks (256 KiB) · Submissions fall {hot:.1f}% hot / {sequential:.1f}% sequential.")
    if (params["requests"] * params["req_bytes"] <= params.get("file_bytes", 0)
            and get("sequential", 512, "ctrl_read_submissions")
            == params["requests"] * params["req_bytes"] // 512 + meta["image"]["corpus_fat_sectors"]):
        notes.append("Sequential at 512 blocks · One pass over data; the remaining hits come from FAT reuse.")
    return notes


def capacity_curve(data, path):
    rows = data["capacity_curve_summary"]
    indexed = {(row["workload"], row["bcache_blocks"]): row for row in rows}
    capacities = sorted({blocks for _, blocks in indexed})
    meta = data["protocol_metadata"]
    svg = Svg(540, "FAT32 block cache · capacity curve")
    header(svg, meta, rows[0]["n_rounds"], "rotated")
    for position, (name, color) in enumerate(WORKLOADS.values()):
        legend(svg, 34 + 136 * position, 479, color, name)
    svg.text(474, 479, "Points · round median   |   Whiskers · Q25–Q75 (IQR)", color=MUTED)
    for x, title, unit, metric in [
        (24, "Host-to-controller read submissions", "512 B block requests per round", "ctrl_read_submissions"),
        (592, "Round wall time", "ms per round", "wall_ms"),
    ]:
        panel(svg, x, 544, 349, title, unit)
        left, right = x + 63, x + 509
        y = axis(svg, left, right + 9, 170, 313, max(row[metric]["q75"] for row in rows))
        positions = {
            blocks: left + 15 + index * (right - left - 15) / max(1, len(capacities) - 1)
            for index, blocks in enumerate(capacities)
        }
        for index, blocks in enumerate(capacities):
            px = positions[blocks]
            # Alternate rows for longer custom curves; default labels use one row.
            dy = 27 * (index % 2) if len(capacities) > 9 else 0
            svg.text(px, 335 + dy, blocks, size=10, anchor="middle")
            svg.text(px, 350 + dy, f"{blocks / 2:g}", size=10, color=MUTED, anchor="middle")
        svg.text(left - 7, 335, "blocks", size=10, color=MUTED, anchor="end")
        svg.text(left - 7, 350, "KiB", size=10, color=MUTED, anchor="end")

        for index, (workload, (_, color)) in enumerate(WORKLOADS.items()):
            previous = None
            for blocks in capacities:
                stat = indexed[workload, blocks][metric]
                px = positions[blocks] + (index - 1) * 3
                point = (px, y(stat["median"]))
                if previous:
                    svg.line(*previous, *point, color, 2)
                svg.whisker(px, y(stat["q75"]), y(stat["q25"]), color)
                svg.dot(*point, color)
                previous = point
    for index, note in enumerate(curve_notes(indexed, meta)):
        svg.text(39 + 568 * (index // 3), 408 + 17 * (index % 3), note, size=11, color=MUTED)
    svg.text(34, 507, "Counters measure host controller submissions, not media-internal I/O.",
             color=MUTED)
    svg.write(path)


def plot(data, out_dir):
    out_dir.mkdir(parents=True, exist_ok=True)
    environment = data["protocol_metadata"]["environment"]
    prefix = "fat32-cache-qemu" if environment == "qemu_riscv64_virt" else "fat32-cache-visionfive2"
    comparison(data, out_dir / f"{prefix}-comparison.svg")
    if data["capacity_curve_summary"]:
        capacity_curve(data, out_dir / f"{prefix}-capacity-curve.svg")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    args = parser.parse_args()
    plot(json.loads(args.input.read_text(encoding="utf-8")), args.out_dir)


if __name__ == "__main__":
    main()
