"""Validate and summarize separate timing and allocation runs."""

import argparse
import csv
from collections import defaultdict
from statistics import median, quantiles

CASES = {"Scalar", "Lookup", "Scan", "Consume", "Decode", "Update"}
DRIVERS = {"rowframe", "sqlx", "tokio-postgres"}


def read_samples(path, *, allocations=False, check=False):
    samples = defaultdict(dict)
    checksums = {}
    seen = set()
    with open(path, newline="") as source:
        for row in csv.DictReader(source):
            case, driver = row["case"], row["driver"]
            round_id, n = int(row["round"]), int(row["operations"])
            key = (case, driver, round_id)
            if key in seen or n <= 0 or round_id <= 0:
                raise ValueError(f"invalid or duplicate sample {key}")
            seen.add(key)
            result = n, int(row["checksum"])
            if checksums.setdefault((case, round_id), result) != result:
                raise ValueError(f"driver results differ for {case} round {round_id}")
            if allocations:
                calls, size, peak = (int(row[k]) for k in ("allocations", "bytes", "peak_bytes"))
                if check and driver == "rowframe" and (calls or size or peak):
                    raise ValueError(f"{case} round {round_id} allocated {size} bytes in {calls} calls")
                values = calls / n, size / n, peak
            else:
                values = int(row["wall_ns"]) / n, int(row["cpu_ns"]) / n, int(row["p95_ns"])
            samples[case, driver][round_id] = values

    rounds = max((r for _, _, r in seen), default=0)
    if not rounds or len(seen) != rounds * len(CASES) * len(DRIVERS) or any(
        case not in CASES or driver not in DRIVERS for case, driver, _ in seen
    ):
        raise ValueError(f"expected all cases and drivers in every round of {path}")
    if check and (rounds % 6 or (allocations and rounds != 6)):
        raise ValueError("expected balanced timing rounds and six allocation rounds")
    return samples


def summarize(time_path, allocation_path, check=False, experiments=None):
    timings = read_samples(time_path, check=check)
    allocations = read_samples(allocation_path, allocations=True, check=check)
    print("Medians across rounds. Wall IQR in brackets. Peak is the maximum extra live bytes.")
    print("Case     Driver            Wall µs      [p25, p75]      P95 µs    CPU µs     Ops/s     Calls      Bytes       Peak")
    for key in sorted(timings):
        case, driver = key
        wall, cpu, p95 = zip(*timings[key].values())
        low, _, high = quantiles(wall, n=4, method="inclusive") if len(wall) > 1 else wall * 3
        calls, size, peak = zip(*allocations[key].values())
        print(
            f"{case:8} {driver:15} {median(wall)/1000:9.2f} "
            f"[{low/1000:8.2f}, {high/1000:8.2f}] "
            f"{median(p95)/1000:9.2f} {median(cpu)/1000:9.2f} {1e9/median(wall):9.0f} "
            f"{median(calls):9.2f} {median(size):10.1f} {max(peak):10d}"
        )

    print("Paired wall time in µs. Negative means Rowframe was faster.")
    for case in sorted(CASES):
        line = [case]
        for other in ("sqlx", "tokio-postgres"):
            diffs = paired_wall(timings, case, other)
            wins = sum(delta < 0 for delta in diffs)
            line.append(f"vs {other} {median(diffs)/1000:+.2f} ({wins}/{len(diffs)} wins)")
        print("  ".join(line))
    if experiments:
        report_experiments(experiments, len(timings["Lookup", "rowframe"]))


def paired_wall(timings, case, other):
    return [
        values[0] - timings[case, other][round_id][0]
        for round_id, values in timings[case, "rowframe"].items()
    ]


EXPERIMENTS = {
    "Groups": (640, {"serial", "pipeline", "prepared", "array"}),
    "Concurrent": (640, DRIVERS),
    "FirstRow": (40, DRIVERS | {"portal-64"}),
}


def read_experiments(path, rounds):
    samples = defaultdict(dict)
    checksums = {}
    with open(path, newline="") as source:
        for row in csv.DictReader(source):
            case, driver = row["case"], row["driver"]
            r, items = int(row["round"]), int(row["items"])
            expected, drivers = EXPERIMENTS.get(case, (0, set()))
            if (driver not in drivers or items != expected or not 1 <= r <= rounds
                    or r in samples[case, driver]):
                raise ValueError(f"invalid or duplicate experiment {case} {driver} {r}")
            checksum = int(row["checksum"])
            if checksums.setdefault((case, r), checksum) != checksum:
                raise ValueError(f"mismatched experiment results for {case} round {r}")
            wall, cpu, p95, first = (int(row[f"{k}_ns"]) for k in ("wall", "cpu", "p95", "first"))
            if (wall <= 0 or cpu < 0 or not 0 < p95 <= wall or first < 0
                    or first * items > wall or (first > 0) != (case == "FirstRow")):
                raise ValueError(f"invalid timings for {case} {driver} {r}")
            samples[case, driver][r] = wall / items, cpu / items, p95, first
    for case, (_, drivers) in EXPERIMENTS.items():
        if any(len(samples[case, driver]) != rounds for driver in drivers):
            raise ValueError(f"missing experiment samples for {case}")
    return samples


def report_experiments(path, rounds):
    print("Wall and CPU are µs per ID or scan. P95 is per group, lookup or complete scan.")
    print("Case         Driver             Wall       CPU       P95    First µs   Items/s")
    for (case, driver), samples in sorted(read_experiments(path, rounds).items()):
        wall, cpu, p95, first = map(median, zip(*samples.values()))
        initial = f"{first/1000:9.2f}" if first else "        -"
        print(f"{case:12} {driver:15} {wall/1000:8.2f}  {cpu/1000:8.2f} {p95/1000:9.2f}  {initial} {1e9/wall:9.0f}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("time_path")
    parser.add_argument("allocation_path")
    parser.add_argument("--experiments", help="group, concurrency and first-row CSV")
    parser.add_argument("--check", action="store_true", help="require balanced samples and zero warm Rowframe allocations")
    summarize(**vars(parser.parse_args()))
