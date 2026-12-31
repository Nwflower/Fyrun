"""Synthetic scores exist only in these tests. Never publish the fixture."""
from contextlib import redirect_stderr, redirect_stdout
import io
import json
from pathlib import Path
import sys
import tempfile
import tomllib
import unittest
import xml.etree.ElementTree as ET

HERE = Path(__file__).resolve().parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import cli
from ingest import ingest, summarize
from metrics import HYPERVISOR, METRICS, USER
import render_md
import render_svg
from schema import fidelity_matrix, load, validate

EXAMPLE = HERE / "bench_manifest.example.toml"
DEBUG = HERE.parents[1] / ".debug"
SVG = "{http://www.w3.org/2000/svg}"


def manifest():
    return tomllib.loads(EXAMPLE.read_text(encoding="utf-8"))


def comparison():
    data = manifest()
    whp, jit, go, qemu, tcg, m5, oppo, disclosure = data["targets"]
    for t in (whp, jit, go, qemu, tcg):
        del t["unquiet_warning"]
        t["verdict"] = "CLEAN"
    whp["values"] = dict(cpu_single_7z=10, cold_boot_login_s=10, whp_vmexit_ns=34,
                         gpu_gemm_fp32=240, vram_idle_mib=150)
    go["values"] = dict(cpu_single_7z=17, cold_boot_login_s=8, whp_vmexit_ns=28,
                        gpu_gemm_fp32=230, vram_idle_mib=160)
    qemu["values"] = dict(cpu_single_7z=17, cold_boot_login_s=7, whp_vmexit_ns=31)
    m5["values"] = dict(cpu_single_7z=22, cold_boot_login_s=4)
    oppo["values"] = dict(cpu_single_7z=19, cold_boot_login_s=3, gpu_gemm_fp32=287)
    disclosure["values"]["cold_boot_login_s"] = None
    jit["values"] = dict(arm64_jit_gm_vs_tcg=4.5)
    jit["jit_wall_ms"] = 125
    return validate(data)


class SchemaTests(unittest.TestCase):
    def test_catalog_and_example(self):
        targets = load(EXAMPLE)
        self.assertEqual(len(targets), 8)
        self.assertEqual([len(t.values) for t in targets], [0]*7 + [2])
        self.assertEqual(sum(m.card == USER for m in METRICS.values()), 7)
        self.assertEqual(sum(m.card == HYPERVISOR for m in METRICS.values()), 6)
        self.assertTrue(all(0 < m.wall_budget_s < 180 for m in METRICS.values()))
        self.assertEqual(METRICS["disk_4k_rand_iops"].wall_budget_s, 15)

    def test_required_metadata(self):
        for i, key in ((0, "provenance"), (0, "unquiet_warning"), (-1, "source_date"),
                       (-1, "source_url"), (-1, "footnote_key"), (5, "hardware")):
            with self.subTest(key=key), self.assertRaises(ValueError):
                data = manifest()
                del data["targets"][i][key]
                validate(data)

    def test_rejects_bad_inputs(self):
        for i, change in (
            (0, dict(hardware="different machine")), (0, dict(unquiet_warning="true")),
            (0, dict(provenance="estimated")), (0, dict(verdict="CONTAMINATED", unquiet_warning=False)),
            (0, dict(values={"mystery": 7})), (0, dict(values={"cpu_multi_7z": "null"})),
            (5, dict(values={"vram_idle_mib": 5})), (5, dict(values={"cpu_multi_7z": True})),
            (5, dict(values={"cpu_multi_7z": 2}, wall_s={"cpu_multi_7z": 31})),
            (5, dict(values={"cold_boot_login_s": 180})),
            (1, dict(values={"snapshot_restore_ms": 120001})),
            (5, dict(values={"cpu_multi_7z": 2}, wall_s={"cpu_multi_7z": float("inf")})),
            (-1, dict(source_url="javascript:alert(1)")), (-1, dict(source_date="2026-02-30")),
            (-1, dict(values={"gpu_gemm_fp32": {"min": 280, "max": 270}})),
            (-1, dict(values={"gpu_gemm_fp32": {"approx": float("nan")}})),
            (-1, dict(values={"cpu_single_7z": float("inf")})),
            (1, dict(flagship=True)), (1, dict(jit_wall_ms=100)),
        ):
            with self.subTest(change=change), self.assertRaises(ValueError):
                data = manifest()
                data["targets"][i].update(change)
                validate(data)

    def test_explicit_warning_visible(self):
        data = manifest()
        data["targets"][0].update(verdict="CONTAMINATED", values={"whp_vmexit_ns": 10})
        cols = validate(data)
        svg = ET.fromstring(render_svg.render(cols, HYPERVISOR))
        for visible in (render_md.render(cols, HYPERVISOR), " ".join(svg.itertext())):
            self.assertIn("UNQUIET WARNING · CONTAMINATED", visible)


class PublicationTests(unittest.TestCase):
    def test_all_zone_and_global_winners(self):
        md = render_md.render(comparison(), USER)
        self.assertIn("| 10 | — | **17** | **17** | — | ┆ | **22** ◆ | 19 | — |", md)
        self.assertIn("| 10 | — | 8 | **7** | — | ┆ | 4 | **3** ◆ | — |", md)
        self.assertIn("**287** ◆ | 286–290<sup>*</sup>", md)
        self.assertIn("**~4,500**<sup>*</sup>", md)
        self.assertNotIn("**—**", md)
        core = render_md.render(comparison(), HYPERVISOR)
        self.assertIn("| 34 | — | **28** ◆ | 31 | — |", core)
        for text in ("MacBook", "OPPO", "OnePlus", "┆"):
            self.assertNotIn(text, core)

    def test_svg_tables(self):
        user = render_svg.render(comparison(), USER)
        root = ET.fromstring(user)
        for s in ("#E8F0FE", "#1A73E8", "zone-divider", "stroke-dasharray", "OPPO Pad 4 Pro",
                  "MacBook Air M5 24GB", "OnePlus Pad 2 Pro (macOS)*", "CAPABILITIES.md",
                  "Quiet window · CLEAN", "286–290", "110–114 fps", "—"):
            self.assertIn(s, user)
        bold = [n.text for n in root.iter(SVG+"text") if n.get("font-weight") == "750"]
        self.assertIn("22", bold)
        self.assertIn("3", bold)
        self.assertEqual(bold.count("17"), 2)
        core = render_svg.render(comparison(), HYPERVISOR)
        ET.fromstring(core)
        self.assertNotIn("OPPO", core)
        self.assertNotIn("zone-divider", core)

    def test_frontier_and_ties(self):
        points = [(3, 5, "A"), (2, 5, "B"), (2, 3, "C"), (1, 1, "D"), (2, 5, "E")]
        self.assertEqual(render_svg.frontier(points), [(1, 1), (2, 5)])
        root = ET.fromstring(render_svg.pareto(comparison()))
        self.assertEqual(len(list(root.iter(SVG+"polyline"))), 2)
        self.assertEqual(len(list(root.iter(SVG+"circle"))), 6)
        empty = render_svg.pareto(load(EXAMPLE))
        self.assertNotIn("<circle", empty)
        self.assertEqual(empty.count("No paired measurements"), 2)

    def test_escaping(self):
        data = manifest()
        data["targets"][0]["name"] = "A & B | <test>"
        cols = validate(data)
        self.assertIn(r"A &amp; B \| &lt;test&gt;", render_md.render(cols, USER))
        ET.fromstring(render_svg.render(cols, USER))


def e005():
    """Tier2Report v2 projection, synthetic raw timing triples and child outcomes."""
    def timing(ms):
        return dict(net_ms=ms, instructions=10_000_000, cpi=ms*0.3,
                    cold_ms=[1]*3, hot_ms=[ms+1]*3)

    rows, smp = [], []
    for policy, ratio in (("FullQarma5", 1), ("ImpdefFast", 2), ("NullCompat", 4)):
        for name in ("IntAlu", "BranchIndirect", "MemStrided4K", "MemStrided16K",
                     "NeonSimd", "PauthStress", "MmuTlbWalk4K", "MmuTlbWalk16K",
                     "XnuMixedTrace", "NeonAdvSimd"):
            rows.append(dict(policy=policy, workload=name, speedup_vs_tcg=ratio,
                             jit=timing(10*ratio), tcg=timing(10*ratio**2), tcg_attempts=1,
                             window=dict(pre_cpu_pct=8, post_cpu_pct=9, max_bg_cpu_pct=35,
                                         free_ram_gib=10, contaminated=False)))
        for name in ("LseAtomicsSmp", "IndependentCompute"):
            for cores in (1, 2, 4):
                ms = 10 if cores == 1 else 20*ratio
                smp.append(dict(policy=policy, workload=name, cores=cores, wall_ms=[ms]*3,
                                iterations_per_cpu=100, iterations_per_second=100000*cores/ms,
                                scaling=10*cores/ms))
    children = [dict(exited_normally=True, timed_out=False, exit_code=0,
                     confirmed_dead_after_drop=True) for _ in range(214)]
    return dict(schema_version=2, tsc={"tsc_hz": 3e9}, rows=rows, smp=smp, children=children)


def e007(rounds=3):
    def child(ms):
        return dict(pid=10, launch_ms=0, cpu=dict(wall_ms=ms), exited_normally=True, timed_out=False,
                    exit_code=0, confirmed_dead_after_drop=True)

    def measurement(name, checksum, ms):
        begin, end, total, calibration = 2, ms + 2, ms + 2, child(2)
        if name.startswith("alpine_"):
            begin = 0 if name == "alpine_cold_boot" else 20
            end, total, calibration = begin + ms, 100, None
        return dict(child=child(total), calibration=calibration, checksum=checksum,
                    cold_total_ms=total, start_ms=begin, end_ms=end, net_ms=ms)

    def timing(ms, linux):
        return dict(median_ms=ms, cold_median_ms=100 if linux else ms + 2, spread_pct=0)

    rows = []
    for (name, variant, cores), (count, checksum) in fidelity_matrix().items():
        linux = variant == "alpine"
        ms = 30 if name == "syscall_return" else 15 if linux else 10
        pairs = [dict(reims_first=i % 2 == 0,
                      window=dict(pre_cpu_pct=4, post_cpu_pct=6, max_bg_cpu_pct=35,
                                  free_ram_gib=12, contaminated=False),
                      reims=measurement(name, checksum, ms), qemu=measurement(name, checksum, 10))
                 for i in range(rounds)]
        rows.append(dict(workload=name, variant=variant, cores=cores, iterations=count,
                         reims_checksum=checksum, qemu_checksum=checksum, samples=pairs, ratio=ms / 10,
                         reims=timing(ms, linux), qemu=timing(10, linux)))
    profile = dict(policy="FullQarma5", reims_pauth="full", qemu_cpu="max,pauth-qarma5=on", rows=rows,
                   worst_ratio=3, linux_ratio=1.5, smp_scaling=dict(reims=2, qemu=2),
                   parked_store_tax=dict(reims=1, qemu=1), cross_page_tax=dict(reims=1, qemu=1))
    return dict(schema_version=3, suite="e007", rounds=rounds, profiles=[profile],
                qemu_version="QEMU fixture", version_child=child(1), surviving_children=0)


class FidelityTests(unittest.TestCase):
    def test_separate_policies_and_round_counts(self):
        for rounds in (1, 3):
            report = e007(rounds)
            fast = e007(rounds)["profiles"][0]
            fast.update(policy="ImpdefFast", reims_pauth="impdef", qemu_cpu="max,pauth-impdef=on")
            report["profiles"].append(fast)
            targets = validate(tomllib.loads(summarize(report)))
            self.assertEqual(len(targets), 2)
            for target in targets:
                self.assertFalse(target.values)
                self.assertEqual(target.fidelity["worst_ratio"], 3)
                self.assertEqual(target.fidelity["linux_ratio"], 1.5)
                self.assertEqual(target.fidelity["smp_scaling_reims"], 2)
                self.assertEqual(target.fidelity["alpine_userland_alpine_4c"], 1.5)
                self.assertEqual(len(target.fidelity), 22)
                self.assertTrue(target.unquiet_warning)

    def test_tampering(self):
        for mutate in (
            lambda p: p.update(qemu_cpu="max"),
            lambda p: p.update(qemu_cpu="max,pauth-impdef=on"),
            lambda p: p.update(worst_ratio=1.5),
            lambda p: p.update(linux_ratio=1),
            lambda p: p["smp_scaling"].update(reims=3),
            lambda p: p["cross_page_tax"].update(qemu=3),
            lambda p: p["rows"].pop(),
            lambda p: p["rows"][0].update(iterations=1),
            lambda p: p["rows"][0].update(qemu_checksum="0", reims_checksum="0"),
            lambda p: p["rows"][0]["samples"][1].update(reims_first=True),
            lambda p: p["rows"][0]["samples"][0]["qemu"]["calibration"].update(exit_code=1),
            lambda p: p["rows"][0]["samples"][0]["window"].update(contaminated=True),
            lambda p: p["rows"][-1]["samples"][0]["reims"].update(checksum="bad"),
            lambda p: p["rows"][-1]["samples"][0]["qemu"]["child"].update(pid=3),
            lambda p: p["rows"][1]["samples"][0]["qemu"].update(net_ms=4),
            lambda p: p["rows"][1]["reims"].update(spread_pct=9),
        ):
            report = e007()
            mutate(report["profiles"][0])
            with self.assertRaises(ValueError):
                summarize(report)
        data = tomllib.loads(summarize(e007()))
        data["targets"][0]["fidelity"]["linux_ratio"] = 1
        with self.assertRaises(ValueError):
            validate(data)


class CliTests(unittest.TestCase):
    def setUp(self):
        DEBUG.mkdir(exist_ok=True)
        temp = tempfile.TemporaryDirectory(dir=DEBUG)
        self.addCleanup(temp.cleanup)
        self.folder = Path(temp.name)

    def test_templates(self):
        for device, command in (("m5", "sw_vers"), ("oppo-pad-4-pro", "adb shell"),
                                ("same-host", "quiet-window sample")):
            path = self.folder / f"{device}.toml"
            self.assertEqual(cli.main(["template", "--device", device, "--out", str(path)]), 0)
            self.assertFalse(load(path)[0].values)
            self.assertIn(command, path.read_text(encoding="utf-8"))

    def test_render(self):
        with redirect_stdout(io.StringIO()):
            self.assertEqual(cli.main(["render", str(EXAMPLE), "--out-dir", str(self.folder)]), 0)
        self.assertEqual({p.name for p in self.folder.iterdir()},
                         {"card1-user-perf.md", "card1-user-perf.svg", "card2-hypervisor.md",
                          "card2-hypervisor.svg", "pareto-plots.svg", "release-cards.md"})
        for path in self.folder.glob("*.svg"):
            ET.parse(path)

    def test_invalid_manifest_writes_nothing(self):
        path = self.folder / "bad.toml"
        path.write_text("[[targets]]", encoding="utf-8")
        with redirect_stderr(io.StringIO()):
            self.assertEqual(cli.main(["render", str(path), "--out-dir", str(self.folder)]), 1)
        self.assertEqual(list(self.folder.iterdir()), [path])

    def test_ingest_fidelity(self):
        path = self.folder / "e007.json"
        report = e007()
        path.write_text(json.dumps(report), encoding="utf-8")
        self.assertIn("E007", ingest(path, "e007"))
        with self.assertRaises(ValueError):
            ingest(path, "e005")
        report["surviving_children"] = 1
        path.write_text(json.dumps(report), encoding="utf-8")
        with self.assertRaises(ValueError):
            ingest(path)

    def test_ingest(self):
        path, out = self.folder / "e005.json", self.folder / "snippet.toml"
        path.write_text(json.dumps(e005()), encoding="utf-8")
        self.assertEqual(cli.main(["ingest-e005", str(path), "--out", str(out)]), 0)
        target, = load(out)
        self.assertAlmostEqual(target.values["arm64_jit_gm_vs_tcg"].low, 2)
        self.assertEqual(target.values["arm64_jit_4k_tlb_cpi"].low, 3)
        self.assertEqual(target.values["arm64_jit_smp_4c_scaling"].low, 2)
        self.assertEqual(target.jit_wall_ms, 700)
        self.assertIn("UNQUIET WARNING", target.note)
        self.assertIn("UNQUIET WARNING", render_svg.pareto([target]))

    def test_reject_nonfinite_and_duplicate_json(self):
        path, out = self.folder / "e005.json", self.folder / "snippet.toml"
        for member in ('"unused": NaN', '"unused": 1e999', '"schema_version": 2'):
            path.write_text("{" + member + "," + json.dumps(e005())[1:], encoding="utf-8")
            with redirect_stderr(io.StringIO()):
                self.assertEqual(cli.main(["ingest-e005", str(path), "--out", str(out)]), 1)
            self.assertFalse(out.exists())

    def test_reject_inconsistent_reports(self):
        for mutate in (lambda r: r["rows"].pop(), lambda r: r["smp"].pop(),
                       lambda r: r["rows"][1].update(workload="IntAlu"),
                       lambda r: r["rows"][0]["window"].update(pre_cpu_pct=36),
                       lambda r: r["rows"][0]["window"].update(contaminated=True),
                       lambda r: r["rows"][0].update(speedup_vs_tcg=8),
                       lambda r: r["rows"][0]["jit"].update(cpi=0),
                       lambda r: r["children"][0].update(confirmed_dead_after_drop=False),
                       lambda r: r["smp"][2].update(scaling=99)):
            report = e005()
            mutate(report)
            with self.assertRaises(ValueError):
                summarize(report)


if __name__ == "__main__":
    unittest.main()
