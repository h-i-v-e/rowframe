"""Synthetic checks for the CI regression gate. No database required."""

from io import StringIO
import unittest
from unittest.mock import patch

from summarize import CASES, DRIVERS, read_samples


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
