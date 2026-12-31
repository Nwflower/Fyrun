"""Check the responsive README tables against the published observations."""

from pathlib import Path
import sys
import unittest
from xml.etree import ElementTree

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import render_guest as chart


class GuestCharts(unittest.TestCase):
    def test_source_table(self):
        table = (chart.BASE / "baselines" / "README.md").read_text("utf8")
        reference = (chart.BASE / "baselines" / "x86_64.md").read_text("utf8")
        refs = chart.references()
        self.assertEqual(refs.keys(), chart.ROWS.keys())
        for key, values in chart.measurements().items():
            row = next(
                line for line in table.splitlines() if line.startswith(f"| [{chart.ROWS[key]}]")
            )
            self.assertIn(" | ".join(f"{v:.2f}" for v in values), row)
            ref_row = next(
                line for line in reference.splitlines() if line.startswith(f"| [{chart.ROWS[key]}]")
            )
            value, status = refs[key]
            self.assertTrue(ref_row.endswith(f" | {value:.2f} | {status} |"))

    def test_references_cannot_enter_ranked_results(self):
        for path in chart.X86_REFERENCES.values():
            with self.assertRaises(ValueError):
                chart.read_result(chart.BASE / path, "fyrun", "arm64")

    def test_published_layouts(self):
        data = chart.measurements()
        refs = chart.references()
        for zh, doc in [(False, "README.md"), (True, "README.zh-CN.md")]:
            readme = (chart.ASSETS.parents[1] / doc).read_text("utf8")
            for compact in (False, True):
                with self.subTest(doc=doc, compact=compact):
                    name = chart.asset_name(compact, zh)
                    self.assertIn(f'docs/assets/{name}"', readme)
                    source = chart.render(compact, zh)
                    self.assertEqual(source, (chart.ASSETS / name).read_text("utf8"))
                    svg = ElementTree.fromstring(source)
                    self.assertIn("viewBox", svg.attrib)
                    self.assertNotIn("width", svg.attrib)
                    self.assertEqual(len(svg.findall(".//*[@data-engine]")), len(data) * 3)
                    self.assertEqual(len(svg.findall(".//*[@data-rank]")), len(data) * 3)
                    for key, values in data.items():
                        cells = svg.findall(f".//{{*}}g[@id='{key}']/{{*}}g")
                        self.assertEqual(len(cells), 4)
                        ref = cells.pop()
                        expected, status = refs[key]
                        self.assertEqual(
                            ref.attrib, {"data-reference": "x86_64", "data-status": status}
                        )
                        self.assertIsNone(ref.find("{*}rect"))
                        self.assertEqual(
                            [t.text for t in ref.findall("{*}text")],
                            [f"{expected:.2f}"] + (["*"] if status == "NOISY" else []),
                        )
                        self.assertEqual([c.get("data-engine") for c in cells], list(chart.ENGINES))
                        times = [float(f"{v:.2f}") for v in values]
                        for t, cell in zip(times, cells):
                            self.assertEqual(cell.find("{*}text").text, f"{t:.2f}")
                            rank = sorted(set(times)).index(t)
                            self.assertEqual(int(cell.get("data-rank")), rank + 1)
                            fill = [r.get("fill") for r in cell.findall("{*}rect")]
                            self.assertEqual(fill, [[chart.BEST], [chart.SECOND], []][rank])
