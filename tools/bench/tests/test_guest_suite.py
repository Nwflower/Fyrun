"""The public CI path does not need guest packages, local images or a VM."""

from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from unittest import TestCase, mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "suite"))

import fixture
import policy
import results
import runner


class GuestSuite(TestCase):
    def test_x86_linux_boot_and_elf_are_isolated(self):
        plan = fixture.describe("quick", 1, ["boot"], arch="x86_64")
        self.assertEqual(plan.cache, fixture.CACHE / "x86_64")
        elf = b"\x7fELF\x02\x01" + bytes(12) + b"\x3e\0"
        self.assertTrue(fixture.guest_elf(plan, elf))
        self.assertFalse(fixture.guest_elf(fixture.Plan("quick", 1), elf))
        spec = dict(
            arch="x86_64",
            cores=1,
            memory_mib=1024,
            cmdline="console=ttyS0",
            kernel=fixture.load(fixture.HERE / "x86_64.lock.json")["boot"]["vmlinuz-virt"],
        )
        kernel = fixture.kernel_for(spec)
        self.assertEqual(kernel, plan.cache / "vmlinuz-virt")
        cmd = runner.command("fyrun", spec, "guest.cpio", 30, kernel)
        self.assertEqual(cmd[1], "run")
        self.assertIn(str(kernel), cmd)
        self.assertNotIn("arm64", cmd)
        with self.assertRaises(ValueError):
            runner.command("qemu", spec, "guest.cpio", 30, kernel)
        with self.assertRaises(ValueError):
            fixture.kernel_for(dict(spec, kernel=fixture.VIRT_HASH))

    def test_buffered_x86_serial_cannot_be_pinned(self):
        events = list(
            zip(
                [
                    "FYBENCH READY",
                    "FYBENCH BEGIN blas",
                    "FYBENCH END blas",
                    "FYBENCH PASS blas",
                    "FYBENCH DONE",
                ],
                [1, 2, 2.0485, 2.0627, 2.0682],
            )
        )
        record = dict(
            arch="x86_64",
            cases=[dict(name="boot"), dict(name="blas")],
            engines=dict(fyrun=dict(status="OK", events=events, times=dict(boot=1, blas=0.0485))),
        )
        with self.assertRaisesRegex(ValueError, "unresolved x86 serial timing"):
            results.promote(record, "fyrun")

    def test_x86_quick_limits(self):
        for level, cores, group in [
            ("quick", 8, "blas"),
            ("full", 1, "gcc"),
            ("quick", 1, "disk"),
            ("quick", 1, "runtime"),
        ]:
            with self.assertRaises(ValueError):
                fixture.describe(level, cores, [group], arch="x86_64")

    def test_kernel_capabilities(self):
        for cores in (1, 4):
            self.assertEqual(fixture.kernel_profile(cores, []), "rpi")
            self.assertEqual(fixture.kernel_profile(cores, ["disk"]), "virt")
            self.assertEqual(fixture.kernel_profile(cores, [], "virt"), "virt")
        self.assertEqual(fixture.kernel_profile(8, []), "virt")
        with self.assertRaises(ValueError):
            fixture.kernel_profile(8, [], "rpi")

    def test_default_coverage_budget(self):
        for level, fixed in policy.DEFAULT.items():
            self.assertTrue(set(fixed) <= fixture.GROUPS)
            self.assertFalse({"python", "memory", "disk"} & set(fixed))
            for cycle in range(len(policy.ROTATION)):
                chosen = policy.choose(level, [], cycle)
                policy.check_budget([{"group": g} for g in chosen])
                self.assertEqual(len(chosen), len(set(fixed)))
                self.assertEqual(chosen, policy.choose(level, [], cycle + len(policy.ROTATION)))
                with self.assertRaises(ValueError):
                    policy.choose(level, ["git"], cycle)

    def test_markers_need_complete_pass(self):
        spec = dict(jobs=[dict(name="a")])
        events = [
            ("FYBENCH " + m, i + 1)
            for i, m in enumerate(["READY", "BEGIN a", "END a", "PASS a", "DONE"])
        ]
        self.assertEqual(runner.validate(spec, events), dict(boot=1, a=1))
        with self.assertRaises(ValueError):
            runner.validate(spec, events[:3] + events[4:])

    @mock.patch.object(runner.time, "sleep")
    @mock.patch.object(runner, "CpuSampler")
    def test_prelaunch_gate_resets(self, probe, sleep):
        values = [3] * 19 + [19] + [2] * 20
        probe.return_value.sample.side_effect = [dict(host_cpu_pct=v) for v in values]
        record = dict(quiet_limit_s=60)
        runner.preflight(record)
        self.assertEqual(sleep.call_count, 40)
        self.assertEqual(record["preflight"], 2)

    @mock.patch.object(runner.time, "sleep")
    @mock.patch.object(runner.time, "monotonic", side_effect=[0, 12])
    @mock.patch.object(runner, "CpuSampler")
    def test_no_start_when_busy(self, probe, clock, sleep):
        probe.return_value.sample.return_value = dict(host_cpu_pct=70)
        with self.assertRaises(TimeoutError):
            runner.preflight(dict(quiet_limit_s=11))

    def test_portable_reference(self):
        e = dict(
            status="OK",
            times=dict(boot=100),
            artifacts={"/test/private/fyrun": "abc"},
            preflight=5,
            noise={"contaminated": False},
            peak=9,
        )
        r = dict(
            id="old",
            host=dict(cpu="test"),
            level="quick",
            protocol="test",
            fixture="abc",
            engines=dict(fyrun=e),
        )
        with (
            TemporaryDirectory() as d,
            mock.patch.object(results, "REFS", Path(d) / "local"),
            mock.patch.object(results, "PUBLIC", Path(d) / "public"),
        ):
            self.assertIsNone(results.reference(r, "fyrun"))
            with mock.patch.object(results, "REFS", results.PUBLIC):
                results.promote(r, "fyrun")
            ref = results.reference(r, "fyrun")
            self.assertEqual(ref["artifacts"], {"fyrun": "abc"})
            self.assertIsNone(results.reference(dict(r, fixture="def"), "fyrun"))
            e["noise"]["contaminated"] = True
            with self.assertRaises(ValueError):
                results.promote(r, "fyrun")
            e["noise"]["contaminated"] = False
            e["times"]["boot"] = 50
            results.promote(r, "fyrun")
            self.assertEqual(results.reference(r, "fyrun")["times"]["boot"], 50)
