"""Hermetic offline tests for the single-pass OpenBLAS fixture."""

import hashlib
import json
import struct
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

from fixture import Plan
from workloads import numerics


class NumericsTests(unittest.TestCase):
    def test_independent_exact_product(self):
        # Check the actual serialized input across both index periods.
        n = 31
        data, expected = numerics.matrices(n)
        floats = struct.unpack(f"<{2 * n * n}f", data)
        a, b = floats[: n * n], floats[n * n :]
        result = [
            sum(a[i * n + k] * b[k * n + j] for k in range(n)) for i in range(n) for j in range(n)
        ]
        self.assertGreater(len(set(result)), 50)
        actual = hashlib.sha256(struct.pack(f"<{n * n}f", *result)).hexdigest()
        self.assertEqual(expected, actual)

    def test_fixed_work_and_kernel_evidence(self):
        pair = []
        for cores in (1, 4, 8):
            plan = Plan("quick", cores, ["blas"])
            numerics.register(plan)
            self.assertEqual(len(plan.jobs), 1)
            job = plan.jobs[0]
            self.assertEqual(job["group"], "blas")
            self.assertEqual(job["variant"], "adapted")
            self.assertEqual(job["run"].count("/opt/blas/sgemm "), 1)
            self.assertIn(f"threads={cores} workers={cores} ASIMD=1", job["check"])
            self.assertIn("fmla", job["provenance"]["first_fmla"])
            for name in ("libopenblas.so.3", "sgemm", "libgfortran.so.5"):
                data = plan.files["opt/blas/" + name][1]
                self.assertEqual(data[18:20], b"\xb7\0")
            pair.append((job["dimensions"], job["input_sha256"], job["result_sha256"]))
        self.assertTrue(all(item == pair[0] for item in pair))

    def test_separate_selection_and_corruption(self):
        skip = Plan("quick", 1, ["sqlite"])
        numerics.register(skip)
        self.assertFalse(skip.jobs or skip.files)
        plan = Plan("quick", 1, ["blas"])
        root = plan.cache / "numerics"
        with TemporaryDirectory(dir=root) as tmp:
            plan.cache = Path(tmp)
            folder = plan.cache / "numerics"
            folder.mkdir()
            manifest = (root / "manifest.json").read_bytes()
            (folder / "manifest.json").write_bytes(manifest)
            (folder / "libopenblas.so.3").write_bytes(b"damaged")
            with self.assertRaisesRegex(ValueError, "payload changed"):
                numerics.register(plan)
            record = json.loads(manifest)
            record["neon_instructions"] = 0
            (folder / "manifest.json").write_text(json.dumps(record))
            with self.assertRaisesRegex(ValueError, "unverified"):
                numerics.register(plan)


if __name__ == "__main__":
    unittest.main()
