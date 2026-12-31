"""Vector tables and paired frontiers. No fonts, scripts or network resources embedded."""
from itertools import groupby
import textwrap
import xml.etree.ElementTree as ET

from metrics import TITLES, USER
from render_md import LEGEND, ZONES, columns, marker, notes, rows

INK = "#142640"
MUTED = "#516782"
BLUE = "#1A73E8"
PALE = "#E8F0FE"
RULE = "#DCE5F0"
TEAL = "#00786D"


def element(parent, tag, **attrs):
    return ET.SubElement(parent, tag, {k.replace("_", "-"): str(v) for k, v in attrs.items()})


def canvas(width, height, title):
    root = ET.Element("svg", xmlns="http://www.w3.org/2000/svg", width=str(width),
                      height=str(height), viewBox=f"0 0 {width} {height}",
                      role="img", **{"font-family": "Inter, Segoe UI, Arial, sans-serif"})
    element(root, "title").text = title
    element(root, "rect", width=width, height=height, fill="white")
    return root


def label(svg, x, y, text, size=14, fill=INK, weight=400, anchor="start", limit=None):
    node = element(svg, "text", x=x, y=y, fill=fill, font_size=size,
                   font_weight=weight, text_anchor=anchor)
    node.text = text
    if limit and len(text) * size * .65 > limit:
        node.set("textLength", str(limit))
        node.set("lengthAdjust", "spacingAndGlyphs")
    return node


def line(svg, x1, y1, x2, y2, color=RULE, **attrs):
    element(svg, "line", x1=x1, y1=y1, x2=x2, y2=y2, stroke=color, **attrs)


def serialize(root):
    xml = ET.tostring(root, encoding="unicode")
    ET.fromstring(xml)
    return xml + "\n"


def render(targets, card):
    cols = columns(targets, card)
    body = list(rows(cols, card))
    n = sum(t.same for t in cols)
    dual = 0 < n < len(cols)
    left, step = 292, 164
    width = max(960, left + len(cols) * step + 32)
    headers = [textwrap.wrap(t.name, 18) for t in cols]
    top = 143 + 19 * max(2, max(map(len, headers), default=0))
    bottom = top + 50 * len(body)
    foot = []
    for mark, note, urls in notes(cols):
        for i, part in enumerate(textwrap.wrap(note, (width - 100) // 9)):
            foot.append((mark if not i else "", part, ""))
        for url in urls:
            foot.append(("", url, url))
    svg = canvas(width, bottom + 85 + 21 * len(foot), TITLES[card])
    label(svg, 32, 34, "FYRUN  /  BENCH     +     0" + ("1" if card == USER else "2"),
          13, BLUE, 700)
    label(svg, 32, 72, TITLES[card], 29, INK, 700)
    label(svg, width - 32, 70, LEGEND, 13, MUTED, anchor="end")
    for start, end, title, color in ((0, n, ZONES[0], BLUE), (n, len(cols), ZONES[1], TEAL)):
        if start < end:
            label(svg, left + (start + end) * step / 2, 105, title.upper(), 12,
                  color, 700, "middle", step * (end - start) - 15)
    if dual:
        x = left + n * step
        line(svg, x, 89, x, bottom + 6, MUTED, stroke_dasharray="4 5", id="zone-divider")
    label(svg, 32, top - 19, "METRIC", 12, MUTED, 700)
    for j, (target, parts) in enumerate(zip(cols, headers)):
        x = left + (j + .5) * step
        if target.flagship:
            element(svg, "rect", x=x-step/2+5, y=117, width=step-10,
                    height=bottom-111, rx=13, fill=PALE, stroke=BLUE, stroke_width=1.6)
        group = element(svg, "g")
        element(group, "title").text = target.name + target.mark
        for k, part in enumerate(parts):
            node = label(group, x, (117+top)/2 + (k-(len(parts)-1)/2)*19 + 5,
                         part, 14, BLUE if target.flagship else INK, 650, "middle", step-26)
            if k == len(parts)-1:
                element(node, "tspan", dy=-5, font_size=10).text = marker(target, j)
    if not cols:
        label(svg, left, top - 19, "— No same-host targets", 14, MUTED)
    for i, (metric, cells) in enumerate(body):
        y = top + 50*i
        line(svg, 32, y, width-32, y)
        label(svg, 32, y+30, metric.label, 15, INK, 550, limit=184)
        label(svg, left-15, y+30, metric.unit + " " + metric.arrow, 13, MUTED, 500, "end")
        for j, (s, best, overall) in enumerate(cells):
            x = left + (j+.5)*step
            color = "#104FAD" if overall else MUTED if s == "—" else INK
            node = label(svg, x, y+31, s, 16, color, 750 if best else 400, "middle", step-46)
            if cols[j].mark and s != "—":
                element(node, "tspan", dy=-6, font_size=11).text = cols[j].mark
            if overall:
                label(svg, x + step/2 - 20, y+29, "◆", 10, BLUE, anchor="middle")
    line(svg, 32, bottom, width-32, bottom)
    label(svg, 32, bottom+37, "SOURCES  /  RUN CONDITIONS", 12, MUTED, 700)
    for i, (key, text, url) in enumerate(foot):
        y = bottom+61+i*21
        label(svg, 32, y-4, key, 11, BLUE, 700)
        parent = element(svg, "a", href=url) if url else svg
        label(parent, 55, y, text, 13, BLUE if url else MUTED, limit=width-90)
    return serialize(svg)


def frontier(points):
    """Non-dominated coordinates: minimize cost, maximize throughput, keep tied names."""
    best = -1
    result = []
    for x, group in groupby(sorted(points), key=lambda p: p[0]):
        y = max(p[1] for p in group)
        if y > best:
            result.append((x, y))
            best = y
    return result


def panel(svg, offset, title, xaxis, yaxis, points, color):
    label(svg, offset+30, 112, title, 22, INK, 700)
    label(svg, offset+30, 144, yaxis + " ↑", 14, MUTED)
    label(svg, offset+344, 437, xaxis + " ↓", 14, MUTED, 500, "middle")
    x0, y0 = offset+98, 390
    if not points:
        element(svg, "rect", x=x0, y=170, width=472, height=220, rx=9, fill="#F5F8FC")
        label(svg, x0+236, 285, "— No paired measurements", 16, MUTED, 500, "middle")
        return
    xmax = max(p[0] for p in points) or 1
    ymax = max(p[1] for p in points) or 1

    def xy(x, y):
        return x0+x/xmax*470, y0-y/ymax*214

    for i in range(5):
        x, y = xy(xmax*(i/4), ymax*(i/4))
        line(svg, x0, y, x0+470, y)
        label(svg, x0-12, y+4, f"{ymax*(i/4):.4g}", 12, MUTED, 400, "end")
        label(svg, x, y0+20, f"{xmax*(i/4):.4g}", 12, MUTED, 400, "middle")
    line(svg, x0, y0, x0, y0-214)
    edge = frontier(points)
    coords = " ".join(f"{x},{y}" for x, y in (xy(*p) for p in edge))
    element(svg, "polyline", points=coords, stroke=color, stroke_width=2.4, fill="none")
    # External key rows give even coincident points separate, legible names.
    for i, (cost, score, name) in enumerate(sorted(points)):
        x, y = xy(cost, score)
        on_edge = (cost, score) in edge
        fill = color if on_edge else "white"
        key_y = 478+i*30
        for cx, cy in ((x, y), (offset+39, key_y-5)):
            dot = element(svg, "circle", cx=cx, cy=cy, r=5, stroke=color, stroke_width=2, fill=fill)
            element(dot, "title").text = f"{name} ({cost:.6g}, {score:.6g})"
        label(svg, offset+55, key_y, name, 14, INK, 600, limit=326)
        label(svg, offset+585, key_y, f"{cost:.6g}  /  {score:.6g}", 14, MUTED, 400, "end", 182)


def pareto(targets):
    jit, gpu = [], []
    for t in targets:
        if not t.same:
            continue
        name = t.name + (" · UNQUIET WARNING" if t.unquiet_warning else "")
        if t.jit_wall_ms is not None:
            jit.append((t.jit_wall_ms, t.values["arm64_jit_gm_vs_tcg"].low, name))
        if {"vram_idle_mib", "gpu_gemm_fp32"} <= t.values.keys():
            gpu.append((t.values["vram_idle_mib"].low, t.values["gpu_gemm_fp32"].low, name))
    height = 490+30*max(len(jit), len(gpu))
    svg = canvas(1240, height, "Same-host Pareto frontiers")
    label(svg, 30, 47, "Performance and cost", 29, INK, 700)
    label(svg, 1210, 45, "Same host   ·   ● frontier   ○ dominated   ·   cost / throughput",
          14, MUTED, 500, "end")
    line(svg, 620, 88, 620, height-24, stroke_dasharray="4 5")
    panel(svg, 0, "ARM64 JIT", "Sum of JIT net times (ms)", "E005 GM vs TCG (×)", jit, BLUE)
    panel(svg, 620, "GPU throughput", "Idle VRAM (MiB)", "FP32 GEMM (GFLOPS)", gpu, TEAL)
    return serialize(svg)
