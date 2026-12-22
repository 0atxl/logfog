#!/usr/bin/env python3
"""Compare Criterion median point estimates across two saved baselines.

Exits non-zero if any benchmark regresses by more than --max-regression-pct,
if a matching base baseline file is missing, or if fewer than --min-benchmarks
are found.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path


def format_ns(ns: float) -> str:
    if ns >= 1_000_000_000.0:
        return f"{ns / 1_000_000_000.0:.3f} s"
    if ns >= 1_000_000.0:
        return f"{ns / 1_000_000.0:.3f} ms"
    if ns >= 1_000.0:
        return f"{ns / 1_000.0:.3f} us"
    return f"{ns:.1f} ns"


def load_median_ns(path: Path) -> float:
    data = json.loads(path.read_text(encoding="utf-8"))
    return float(data["median"]["point_estimate"])


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--criterion-dir",
        type=Path,
        default=Path("target/criterion"),
        help="Path to Criterion output directory (default: target/criterion)",
    )
    parser.add_argument("--base", required=True, help="Baseline name to compare from")
    parser.add_argument("--new", required=True, help="Baseline name to compare against")
    parser.add_argument(
        "--max-regression-pct",
        type=float,
        default=20.0,
        help="Maximum allowed regression percentage (default: 20.0)",
    )
    parser.add_argument(
        "--min-benchmarks",
        type=int,
        default=1,
        help="Minimum number of benchmarks required (default: 1)",
    )
    args = parser.parse_args()

    if not args.criterion_dir.exists():
        print(f"error: criterion directory not found: {args.criterion_dir}", file=sys.stderr)
        return 1

    new_files = sorted(args.criterion_dir.rglob(f"{args.new}/estimates.json"))
    if len(new_files) < args.min_benchmarks:
        print(
            f"error: found {len(new_files)} benchmark(s) for baseline '{args.new}', "
            f"expected at least {args.min_benchmarks}",
            file=sys.stderr,
        )
        return 1

    rows: list[tuple[str, str, str, str, str]] = []
    failed = False
    for new_est in new_files:
        bench_dir = new_est.parent.parent
        name = bench_dir.relative_to(args.criterion_dir).as_posix()
        base_est = bench_dir / args.base / "estimates.json"
        if not base_est.exists():
            print(f"error: missing base estimate for '{name}': {base_est}", file=sys.stderr)
            failed = True
            continue
        base_ns = load_median_ns(base_est)
        new_ns = load_median_ns(new_est)
        if base_ns <= 0.0:
            pct = 0.0 if new_ns <= 0.0 else float("inf")
        else:
            pct = (new_ns - base_ns) / base_ns * 100.0
        regressed = pct > args.max_regression_pct
        if regressed:
            failed = True
        status = "REGRESSION" if regressed else "OK"
        rows.append((name, format_ns(base_ns), format_ns(new_ns), f"{pct:+.2f}%", status))

    if rows:
        widths = [
            max(len("benchmark"), max(len(r[0]) for r in rows)),
            max(len("base"), max(len(r[1]) for r in rows)),
            max(len("new"), max(len(r[2]) for r in rows)),
            max(len("change"), max(len(r[3]) for r in rows)),
            max(len("status"), max(len(r[4]) for r in rows)),
        ]
        header = (
            f"{'benchmark':<{widths[0]}} | {'base':>{widths[1]}} | "
            f"{'new':>{widths[2]}} | {'change':>{widths[3]}} | {'status':<{widths[4]}}"
        )
        sep = "-+-".join("-" * w for w in widths)
        print(header)
        print(sep)
        for name, b, n, c, s in rows:
            print(
                f"{name:<{widths[0]}} | {b:>{widths[1]}} | "
                f"{n:>{widths[2]}} | {c:>{widths[3]}} | {s:<{widths[4]}}"
            )

    if failed:
        print(
            f"\nerror: benchmark regression exceeded {args.max_regression_pct:.1f}% limit "
            f"(or base estimate missing)",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
