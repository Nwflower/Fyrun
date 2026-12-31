"""Shared ranking and release notes, plus a GitHub Markdown representation."""
from html import escape
import re

from metrics import HIGH, METRICS, TITLES, USER

LEGEND = "Bold = zone best   ·   ◆ overall best   ·   — unavailable   ·   ↑ higher / ↓ lower"
ZONES = ("Same-host VMMs", "Cross-device native references")


def columns(targets, card):
    return [t for t in targets if card == USER or t.same]


def rows(targets, card):
    for key, metric in METRICS.items():
        if metric.card != card:
            continue
        values = [t.values.get(key) for t in targets]
        # Compare the conservative endpoint, never the midpoint of an interval.
        scores = {i: v.low if metric.direction == HIGH else -v.high
                  for i, v in enumerate(values) if v is not None}
        overall = max(scores.values(), default=None)
        best = {}
        for i, score in scores.items():
            zone = targets[i].same
            best[zone] = max(best.get(zone, score), score)
        cells = []
        for i, v in enumerate(values):
            if v is None:
                cells.append(("—", False, False))
            else:
                cells.append((str(v), scores[i] == best[targets[i].same], scores[i] == overall))
        yield metric, cells


def marker(target, index):
    return target.mark or str(index + 1)


def notes(targets):
    for i, t in enumerate(targets):
        yield marker(t, i), f"{t.name} · {t.note} · {t.hardware}", t.urls


def plain(text):
    return re.sub(r"([\\|`*_\[\]~])", r"\\\1", escape(text, quote=False))


def sup(key):
    return f"<sup>{key}</sup>"


def render(targets, card):
    cols = columns(targets, card)
    lines = [f"## {TITLES[card]}", ""]
    if not cols:
        return "\n".join(lines + ["— No same-host targets.\n"])
    n = sum(t.same for t in cols)
    dual = 0 < n < len(cols)
    zones = " ┆ ".join(z for z, present in zip(ZONES, (n, len(cols) - n)) if present)
    lines += [zones, "", LEGEND, ""]

    def table(first, cells, separator="┆"):
        if dual:
            cells.insert(n, separator)
        lines.append("| " + " | ".join([first, *cells]) + " |")

    table("Metric", [plain(t.name) + sup(marker(t, i)) for i, t in enumerate(cols)])
    table(":---", ["---:"] * len(cols), ":---:")
    for metric, cells in rows(cols, card):
        rendered = []
        for t, (s, best, overall) in zip(cols, cells):
            value = f"**{s}**" if best else s
            if s != "—" and t.mark:
                value += sup(t.mark)
            rendered.append(value + (" ◆" if overall else ""))
        table(f"{metric.label} ({metric.unit}) {metric.arrow}", rendered)
    lines.append("")
    for mark, note, urls in notes(cols):
        lines.append(f"- {sup(mark)} {plain(note)}" + "".join(f" · <{url}>" for url in urls))
    return "\n".join(lines) + "\n"
