"""Synthetic checks for the CI regression gate. No database required."""

from io import StringIO
import unittest
from unittest.mock import patch

from summarize import CASES, DRIVERS, EXPERIMENTS, paired_wall, read_experiments, read_samples


class SampleChecks(unittest.TestCase):
    def setUp(self):
        self.rows = [
            f"{case},{driver},{round_id},20,42,0,0,0"
            for case in sorted(CASES)
            for driver in sorted(DRIVERS)
            for round_id in range(1, 7)
        ]

    def check_samples(self):
        header = "case,driver,round,operations,checksum,allocations,bytes,peak_bytes\n"
        with patch("builtins.open", return_value=StringIO(header + "\n".join(self.rows))):
            return read_samples("alloc.csv", allocations=True, check=True)

    def test_complete(self):
        self.assertEqual(len(self.check_samples()), 18)

    def test_only_one_round_allocates(self):
        self.rows[0] = self.rows[0].replace("42,0,0,0", "42,1,8,8")
        with self.assertRaisesRegex(ValueError, "allocated 8 bytes"):
            self.check_samples()

    def test_mismatched_checksums(self):
        self.rows[0] = self.rows[0].replace(",42,", ",41,")
        with self.assertRaisesRegex(ValueError, "results differ"):
            self.check_samples()

    def test_missing_sample(self):
        self.rows.pop()
        with self.assertRaisesRegex(ValueError, "every round"):
            self.check_samples()

    def test_duplicate_sample(self):
        self.rows.append(self.rows[0])
        with self.assertRaisesRegex(ValueError, "duplicate"):
            self.check_samples()


class ExperimentChecks(unittest.TestCase):
    def setUp(self):
        self.rows = [
            f"{case},{driver},1,{n},80000,44000,1200,{500 if case == 'FirstRow' else 0},123"
            for case, (n, drivers) in EXPERIMENTS.items()
            for driver in sorted(drivers)
        ]

    def read(self):
        header = "case,driver,round,items,wall_ns,cpu_ns,p95_ns,first_ns,checksum\n"
        with patch("builtins.open", return_value=StringIO(header + "\n".join(self.rows))):
            return read_experiments("experiments.csv", 1)

    def test_per_id_and_per_scan_units(self):
        samples = self.read()
        self.assertEqual(samples["Groups", "prepared"][1], (125, 68.75, 1200, 0))
        self.assertEqual(samples["FirstRow", "rowframe"][1], (2000, 1100, 1200, 500))

    def test_bad_first_row_timestamp(self):
        self.rows[-1] = self.rows[-1].replace(",500,", ",5000,")
        with self.assertRaisesRegex(ValueError, "invalid timings"):
            self.read()

    def test_mismatched_checksum(self):
        self.rows[1] = self.rows[1].replace(",123", ",456")
        with self.assertRaisesRegex(ValueError, "mismatched experiment"):
            self.read()

    def test_missing_driver(self):
        self.rows.pop()
        with self.assertRaisesRegex(ValueError, "missing experiment"):
            self.read()

    def test_duplicate_driver(self):
        self.rows.append(self.rows[0])
        with self.assertRaisesRegex(ValueError, "duplicate experiment"):
            self.read()

    def test_deltas_use_round_numbers_regardless_of_csv_order(self):
        samples = {
            ("Lookup", "rowframe"): {1: (81,), 2: (10,)},
            ("Lookup", "sqlx"): {2: (14,), 1: (80,)},
        }
        self.assertEqual(paired_wall(samples, "Lookup", "sqlx"), [1, -4])
