# /// script
# requires-python = ">=3.12"
# dependencies = []
# ///
"""
Summarize saved Criterion SIMD pipeline and kernel baselines into a Markdown report.

Reads `target/criterion/**/pipeline/estimates.json` and `target/criterion/simd_*/*/kernels/estimates.json`
and prints Markdown comparison tables to stdout.
"""

from __future__ import annotations

import argparse
import io
import json
import sys
from pathlib import Path

NANOSECONDS_PER_MILLISECOND = 1e6
NANOSECONDS_PER_MICROSECOND = 1e3


def median_nanoseconds(estimate_path: Path) -> float:
    """Return the median point estimate in nanoseconds from a Criterion `estimates.json` file."""
    with estimate_path.open("r", encoding="utf-8") as handle:
        data = json.load(handle)
    return float(data["median"]["point_estimate"])


def format_time(nanoseconds: float) -> str:
    """Format a duration in nanoseconds using ms, us, or ns units."""
    for unit, scale in (("ms", NANOSECONDS_PER_MILLISECOND), ("µs", NANOSECONDS_PER_MICROSECOND)):
        if nanoseconds >= scale:
            return f"{nanoseconds / scale:.2f} {unit}"
    return f"{nanoseconds:.1f} ns"


def summarize_criterion(root: Path) -> None:
    """Print Markdown tables for the saved `pipeline` and `kernels` Criterion baselines."""
    print("Pipeline benchmarks, median time:")
    print()
    print("| benchmark | median |")
    print("|---|---:|")
    for estimate in sorted(root.glob("**/pipeline/estimates.json")):
        benchmark = estimate.parent.parent.relative_to(root).as_posix()
        print(f"| {benchmark} | {format_time(median_nanoseconds(estimate))} |")

    print()
    print("Kernel microbenchmarks, median of the SIMD kernel against the scalar code in the same group:")
    print()
    print("| group | input | scalar variant | scalar | simd | change |")
    print("|---|---|---|---:|---:|---:|")
    for group in sorted(root.glob("simd_*")):
        simd_dir = group / "simd"
        if not simd_dir.is_dir():
            continue
        variants = sorted(path for path in group.iterdir() if path.is_dir() and path.name not in ("simd", "report"))
        for variant in variants:
            for scalar_estimate in sorted(variant.glob("*/kernels/estimates.json")):
                parameter = scalar_estimate.parent.parent.name
                simd_estimate = simd_dir / parameter / "kernels" / "estimates.json"
                if not simd_estimate.exists():
                    continue
                scalar_time = median_nanoseconds(scalar_estimate)
                simd_time = median_nanoseconds(simd_estimate)
                delta = (simd_time / scalar_time - 1.0) * 100.0
                print(
                    f"| {group.name} | {parameter} | {variant.name} | {format_time(scalar_time)} | "
                    f"{format_time(simd_time)} | {delta:+.1f}% |"
                )


def parse_args() -> argparse.Namespace:
    """Parse command line arguments."""
    parser = argparse.ArgumentParser(description="Summarize saved Criterion SIMD baselines.")
    parser.add_argument(
        "-r",
        "--root",
        type=Path,
        default=Path("target/criterion"),
        help="Path to the Criterion output directory.",
    )
    return parser.parse_args()


def main() -> None:
    """Run the SIMD benchmark summarizer."""
    args = parse_args()
    # The report holds "µs". A redirected stdout would otherwise take the code page of the system on Windows.
    if isinstance(sys.stdout, io.TextIOWrapper):
        sys.stdout.reconfigure(encoding="utf-8")
    summarize_criterion(args.root)


if __name__ == "__main__":
    main()
