"""Summarize separate, uninstrumented timing and allocation runs."""

import csv
from collections import defaultdict
from statistics import median, quantiles
import sys


def read_samples(path, metrics):
    samples = defaultdict(list)
    with open(path, newline="") as source:
        for row in csv.DictReader(source):
            key = (row["case"], row["driver"])
            n = int(row["operations"])
            samples[key].append(tuple(int(row[name]) / n for name in metrics))
    return samples


def summarize(time_path, allocation_path):
    timings = read_samples(time_path, ("wall_ns", "cpu_ns"))
    allocations = read_samples(allocation_path, ("allocations", "bytes"))
    if timings.keys() != allocations.keys() or not timings:
        raise ValueError("expected the same cases and drivers in both runs")
    print("Median of round means per operation, wall IQR in brackets")
    print("Case     Driver            Wall µs      [p25, p75]         CPU µs     Calls      Bytes")
    for case, driver in sorted(timings):
        key = (case, driver)
        wall, cpu = zip(*timings[key])
        low, _, high = quantiles(wall, n=4, method="inclusive") if len(wall) > 1 else wall * 3
        calls, size = map(median, zip(*allocations[key]))
        print(
            f"{case:8} {driver:15} {median(wall)/1000:9.2f} "
            f"[{low/1000:8.2f}, {high/1000:8.2f}] "
            f"{median(cpu)/1000:9.2f} {calls:9.2f} {size:10.1f}"
        )


if __name__ == "__main__":
    summarize(*sys.argv[1:])
