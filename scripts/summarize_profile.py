# /// script
# requires-python = ">=3.12"
# dependencies = []
# ///
"""
Summarize CPU profiles from samply or macOS xctrace into plain-text tables and folded call stacks.

Reads either a samply Firefox Profiler JSON capture (with its optional `.syms.json` presymbolication sidecar)
or an `xctrace export` `time-profile` XML file, aggregates self time, inclusive time, and full call paths,
and writes a concise Markdown report to stdout.
"""

from __future__ import annotations

import argparse
import bisect
import gzip
import json
import shutil
import subprocess
import xml.etree.ElementTree as ET
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

MAX_HOT_PATHS = 10
HOT_PATH_TAIL_FRAMES = 5
NANOSECONDS_PER_MILLISECOND = 1_000_000.0


@dataclass(frozen=True)
class LibrarySymbols:
    """Resolved symbol lookup tables for one loaded binary in a samply capture."""

    known_addresses: dict[int, int]
    rvas: list[int]
    symbol_table: list[dict[str, Any]]


@dataclass(frozen=True)
class ProfileSummary:
    """Aggregated self time, inclusive time, and call-stack counts from one profile capture."""

    profiler_label: str
    source_line: str
    total_line: str
    unit_column: str
    total_weight: int
    self_counts: Counter[str]
    inclusive_counts: Counter[str]
    stack_counts: Counter[str]
    weight_divisor: float = 1.0


def load_samply_symbols(
    syms_path: Path,
    libs: list[dict[str, Any]],
) -> tuple[list[str], list[LibrarySymbols | None]]:
    """Load samply's `.syms.json` sidecar and match its entries to the profile's library list."""
    if not syms_path.exists():
        return [], [None] * len(libs)

    with syms_path.open("r", encoding="utf-8") as handle:
        syms_doc: dict[str, Any] = json.load(handle)

    sym_strings: list[str] = syms_doc.get("string_table", [])
    syms_by_key: dict[tuple[str | None, str], LibrarySymbols] = {}
    for entry in syms_doc.get("data", []):
        table: list[dict[str, Any]] = entry.get("symbol_table", [])
        known = {int(addr): int(idx) for addr, idx in entry.get("known_addresses", [])}
        rvas = [int(item["rva"]) for item in table]
        lookup = LibrarySymbols(known_addresses=known, rvas=rvas, symbol_table=table)
        for identifier_key in ("debug_id", "code_id"):
            identifier = entry.get(identifier_key)
            if identifier:
                syms_by_key[(entry.get("debug_name"), identifier)] = lookup
                syms_by_key[(None, identifier)] = lookup

    lib_lookups: list[LibrarySymbols | None] = []
    for lib in libs:
        matched: LibrarySymbols | None = None
        for identifier_key in ("breakpadId", "codeId"):
            identifier = lib.get(identifier_key)
            if not identifier:
                continue
            matched = syms_by_key.get((lib.get("debugName"), identifier)) or syms_by_key.get((None, identifier))
            if matched is not None:
                break
        lib_lookups.append(matched)

    return sym_strings, lib_lookups


def resolve_samply_symbol(
    sym_strings: list[str],
    lib_lookups: list[LibrarySymbols | None],
    lib_index: int | None,
    address: int | None,
    fallback: str,
) -> str:
    """Resolve one samply frame address to its presymbolicated function name."""
    if lib_index is None or lib_index < 0 or lib_index >= len(lib_lookups):
        return fallback
    lookup = lib_lookups[lib_index]
    if lookup is None or address is None or address < 0:
        return fallback

    symbol_index = lookup.known_addresses.get(address)
    if symbol_index is not None:
        return sym_strings[lookup.symbol_table[symbol_index]["symbol"]]

    position = bisect.bisect_right(lookup.rvas, address) - 1
    if position >= 0:
        item = lookup.symbol_table[position]
        rva = int(item["rva"])
        size = int(item.get("size", 0))
        if rva <= address < rva + size:
            return sym_strings[item["symbol"]]
    return fallback


def sample_weight(
    index: int,
    weights: list[int | None] | None,
    cpu_deltas: list[int | None] | None,
    *,
    wall_clock: bool,
) -> int:
    """Compute the weight for one samply sample, preferring on-CPU `threadCPUDelta` unless `wall_clock` is set."""
    if not wall_clock and cpu_deltas is not None:
        value = cpu_deltas[index]
        return int(value) if value is not None else 0
    if weights is not None:
        raw_weight = weights[index]
        if raw_weight is not None:
            return int(raw_weight)
    return 1


def accumulate_samply_thread(
    thread: dict[str, Any],
    sym_strings: list[str],
    lib_lookups: list[LibrarySymbols | None],
    counts: tuple[Counter[str], Counter[str], Counter[str]],
    *,
    wall_clock: bool,
) -> int:
    """Aggregate one thread's samples from a samply capture and return its total sample weight."""
    samples = thread.get("samples", {})
    stacks: list[int | None] = samples.get("stack", [])
    if not stacks:
        return 0

    weights: list[int | None] | None = samples.get("weight")
    cpu_deltas: list[int | None] | None = samples.get("threadCPUDelta")
    stack_table = thread["stackTable"]
    prefixes: list[int | None] = stack_table["prefix"]
    stack_frames: list[int] = stack_table["frame"]
    frame_table = thread["frameTable"]
    frame_addrs: list[int | None] = frame_table["address"]
    frame_funcs: list[int] = frame_table["func"]
    func_table = thread["funcTable"]
    func_names: list[int] = func_table["name"]
    func_resources: list[int | None] = func_table["resource"]
    resource_libs: list[int | None] = thread["resourceTable"]["lib"]
    strings: list[str] = thread["stringArray"]

    self_counts, inclusive_counts, stack_counts = counts
    frame_cache: dict[int, str] = {}
    thread_weight = 0

    for index, stack_index in enumerate(stacks):
        if stack_index is None:
            continue
        weight = sample_weight(index, weights, cpu_deltas, wall_clock=wall_clock)
        if weight <= 0:
            continue

        chain: list[str] = []
        cursor: int | None = stack_index
        while cursor is not None:
            frame_index = stack_frames[cursor]
            name = frame_cache.get(frame_index)
            if name is None:
                func_index = frame_funcs[frame_index]
                fallback = strings[func_names[func_index]]
                resource_index = func_resources[func_index]
                lib_index = (
                    resource_libs[resource_index] if resource_index is not None and resource_index >= 0 else None
                )
                name = resolve_samply_symbol(sym_strings, lib_lookups, lib_index, frame_addrs[frame_index], fallback)
                frame_cache[frame_index] = name
            chain.append(name)
            cursor = prefixes[cursor]

        if not chain:
            continue
        thread_weight += weight
        self_counts[chain[0]] += weight
        for func_name in set(chain):
            inclusive_counts[func_name] += weight
        chain.reverse()
        stack_counts[";".join(chain)] += weight

    return thread_weight


def summarize_samply(profile_path: Path, syms_path: Path, *, wall_clock: bool) -> ProfileSummary:
    """Load and aggregate a samply profile JSON file and its optional `.syms.json` sidecar."""
    if profile_path.suffix == ".gz":
        with gzip.open(profile_path, "rt", encoding="utf-8") as handle:
            profile: dict[str, Any] = json.load(handle)
    else:
        with profile_path.open("r", encoding="utf-8") as handle:
            profile = json.load(handle)

    sym_strings, lib_lookups = load_samply_symbols(syms_path, profile.get("libs", []))
    self_counts: Counter[str] = Counter()
    inclusive_counts: Counter[str] = Counter()
    stack_counts: Counter[str] = Counter()
    total_weight = 0
    active_threads = 0

    for thread in profile.get("threads", []):
        thread_weight = accumulate_samply_thread(
            thread,
            sym_strings,
            lib_lookups,
            (self_counts, inclusive_counts, stack_counts),
            wall_clock=wall_clock,
        )
        if thread_weight > 0:
            total_weight += thread_weight
            active_threads += 1

    mode_label = "wall-clock samples" if wall_clock else "on-CPU time (threadCPUDelta)"
    unit_column = "samples" if wall_clock else "cpu (us)"
    return ProfileSummary(
        profiler_label=f"samply ({mode_label})",
        source_line=f"Profile: {profile_path} (open visually with: samply load {profile_path})",
        total_line=f"Total weight: {total_weight} across {active_threads} active thread(s)",
        unit_column=unit_column,
        total_weight=total_weight,
        self_counts=self_counts,
        inclusive_counts=inclusive_counts,
        stack_counts=stack_counts,
    )


def demangle_rust_symbols(names: list[str]) -> dict[str, str]:
    """Demangle Rust and C++ symbol names using `xcrun llvm-cxxfilt` when available."""
    xcrun = shutil.which("xcrun")
    if not names or xcrun is None:
        return {}
    try:
        completed = subprocess.run(  # noqa: S603
            [xcrun, "llvm-cxxfilt"],
            input="\n".join(names) + "\n",
            text=True,
            capture_output=True,
            check=True,
        )
    except (OSError, subprocess.SubprocessError):
        return {}

    demangled_lines = completed.stdout.splitlines()
    if len(demangled_lines) != len(names):
        return {}
    return dict(zip(names, demangled_lines, strict=True))


@dataclass
class XctraceCache:
    """Lookup tables for resolving `id` and `ref` deduplication in `xctrace export` XML."""

    weights: dict[str, int] = field(default_factory=dict)
    frames: dict[str, str] = field(default_factory=dict)
    backtraces: dict[str, list[str]] = field(default_factory=dict)

    def parse_weight(self, element: ET.Element | None) -> int:
        """Resolve a `<weight>` element to its integer nanosecond count."""
        if element is None:
            return 1
        ref = element.attrib.get("ref")
        if ref is not None:
            return self.weights.get(ref, 1)
        try:
            value = int(element.text.strip()) if element.text else 1
        except ValueError:
            value = 1
        weight_id = element.attrib.get("id")
        if weight_id is not None:
            self.weights[weight_id] = value
        return value

    def parse_frame(self, element: ET.Element) -> str:
        """Resolve a `<frame>` element to its symbol name or raw address."""
        ref = element.attrib.get("ref")
        if ref is not None:
            return self.frames.get(ref, "?")
        name = element.attrib.get("name") or element.attrib.get("addr") or "?"
        frame_id = element.attrib.get("id")
        if frame_id is not None:
            self.frames[frame_id] = name
        return name

    def parse_backtrace(self, element: ET.Element | None) -> list[str]:
        """Resolve a `<tagged-backtrace>` or `<backtrace>` element to a leaf-first frame list."""
        if element is None:
            return []
        ref = element.attrib.get("ref")
        if ref is not None:
            return self.backtraces.get(ref, [])
        chain = [self.parse_frame(child) for child in element if child.tag == "frame"]
        backtrace_id = element.attrib.get("id")
        if backtrace_id is not None:
            self.backtraces[backtrace_id] = chain
        return chain


def summarize_xctrace(trace_path: Path, xml_path: Path) -> ProfileSummary:
    """Parse an `xctrace export` `time-profile` XML file and aggregate weighted call stacks."""
    tree = ET.parse(xml_path)  # noqa: S314
    root = tree.getroot()
    cache = XctraceCache()

    raw_self: Counter[str] = Counter()
    raw_inclusive: Counter[str] = Counter()
    raw_stacks: Counter[tuple[str, ...]] = Counter()
    total_weight = 0
    row_count = 0

    for row in root.findall(".//row"):
        backtrace_element = row.find("tagged-backtrace")
        if backtrace_element is None:
            backtrace_element = row.find("backtrace")
        chain = cache.parse_backtrace(backtrace_element)
        if not chain:
            continue
        weight = cache.parse_weight(row.find("weight"))
        if weight <= 0:
            continue
        row_count += 1
        total_weight += weight
        raw_self[chain[0]] += weight
        for name in set(chain):
            raw_inclusive[name] += weight
        raw_stacks[tuple(reversed(chain))] += weight

    demangled = demangle_rust_symbols(sorted(raw_inclusive.keys()))
    self_counts: Counter[str] = Counter()
    for name, weight in raw_self.items():
        self_counts[demangled.get(name, name)] += weight

    inclusive_counts: Counter[str] = Counter()
    for name, weight in raw_inclusive.items():
        inclusive_counts[demangled.get(name, name)] += weight

    stack_counts: Counter[str] = Counter()
    for stack, weight in raw_stacks.items():
        stack_counts[";".join(demangled.get(part, part) for part in stack)] += weight

    return ProfileSummary(
        profiler_label="xctrace (Time Profiler)",
        source_line=f"Trace: {trace_path} (open visually with: open {trace_path})",
        total_line=f"Total weight: {total_weight} ns across {row_count} sample(s)",
        unit_column="weight (ms)",
        total_weight=total_weight,
        self_counts=self_counts,
        inclusive_counts=inclusive_counts,
        stack_counts=stack_counts,
        weight_divisor=NANOSECONDS_PER_MILLISECOND,
    )


def format_weight(weight: int, divisor: float) -> str:
    """Format a sample weight either as an integer or as a two-decimal scaled value."""
    if divisor == 1.0:
        return str(weight)
    return f"{weight / divisor:7.2f}"


def print_table(title: str, unit_column: str, counts: Counter[str], summary: ProfileSummary, top_count: int) -> None:
    """Print one Markdown table of top functions ranked by sample weight."""
    print()
    print(f"## {title}")
    print()
    print(f"| pct | {unit_column} | function |")
    print("|---:|---:|---|")
    for name, weight in counts.most_common(top_count):
        pct = weight * 100.0 / summary.total_weight
        escaped = name.replace("|", "\\|")
        print(f"| {pct:5.1f}% | {format_weight(weight, summary.weight_divisor)} | `{escaped}` |")


def render_summary(summary: ProfileSummary, top_count: int, folded_path: Path | None) -> None:
    """Print the Markdown profile report to stdout and optionally write collapsed stack counts."""
    print(f"Profiler: {summary.profiler_label}")
    print(summary.source_line)
    print(summary.total_line)
    if summary.total_weight == 0:
        print("No CPU samples were captured. Try increasing --iterations or --rate.")
        return

    print_table(f"Top {top_count} self time", summary.unit_column, summary.self_counts, summary, top_count)
    print_table(f"Top {top_count} inclusive time", summary.unit_column, summary.inclusive_counts, summary, top_count)

    hot_path_count = min(top_count, MAX_HOT_PATHS)
    print()
    print(f"## Top {hot_path_count} hot call paths (leaf last)")
    print()
    for stack, weight in summary.stack_counts.most_common(hot_path_count):
        pct = weight * 100.0 / summary.total_weight
        parts = stack.split(";")
        tail = " -> ".join(parts[-HOT_PATH_TAIL_FRAMES:])
        weight_text = format_weight(weight, summary.weight_divisor).strip()
        suffix = " ms" if summary.weight_divisor != 1.0 else ""
        print(f"- {pct:5.1f}% ({weight_text}{suffix}): `{tail}`")

    if folded_path is not None:
        with folded_path.open("w", encoding="utf-8") as handle:
            for stack, weight in summary.stack_counts.most_common():
                handle.write(f"{stack} {weight}\n")


def parse_args() -> argparse.Namespace:
    """Parse command line arguments for summarizing a samply or xctrace profile."""
    parser = argparse.ArgumentParser(description="Summarize a samply or xctrace CPU profile into Markdown tables.")
    subparsers = parser.add_subparsers(dest="format", required=True)

    samply_parser = subparsers.add_parser("samply", help="Summarize a samply JSON profile.")
    samply_parser.add_argument("-p", "--profile", type=Path, required=True, help="Path to the samply JSON file.")
    samply_parser.add_argument("-s", "--syms", type=Path, required=True, help="Path to the .syms.json sidecar.")
    samply_parser.add_argument("-n", "--top", type=int, default=25, help="Maximum number of functions to print.")
    samply_parser.add_argument(
        "-f", "--folded", type=Path, default=None, help="Optional output path for folded stacks."
    )
    samply_parser.add_argument("-w", "--wall-clock", action="store_true", help="Weight by wall-clock samples.")

    xctrace_parser = subparsers.add_parser("xctrace", help="Summarize an xctrace time-profile XML export.")
    xctrace_parser.add_argument("-t", "--trace", type=Path, required=True, help="Path to the .trace bundle.")
    xctrace_parser.add_argument("-x", "--xml", type=Path, required=True, help="Path to the exported XML file.")
    xctrace_parser.add_argument("-n", "--top", type=int, default=25, help="Maximum number of functions to print.")
    xctrace_parser.add_argument(
        "-f", "--folded", type=Path, default=None, help="Optional output path for folded stacks."
    )

    return parser.parse_args()


def main() -> None:
    """Run the profile summarizer CLI."""
    args = parse_args()
    if args.format == "samply":
        summary = summarize_samply(args.profile, args.syms, wall_clock=args.wall_clock)
    else:
        summary = summarize_xctrace(args.trace, args.xml)
    render_summary(summary, args.top, args.folded)


if __name__ == "__main__":
    main()
