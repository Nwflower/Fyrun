"""Render both README layouts with ranked ARM64 results and an unranked x86-64 reference."""

from hashlib import sha256
import json
import math
from pathlib import Path
from xml.sax.saxutils import escape

BASE = Path(__file__).resolve().parent
ASSETS = BASE.parents[1] / "docs/assets"
ENGINES = {"fyrun": "FyRun JIT", "rootstock": "Rootstock WHP", "qemu": "QEMU TCG"}
# Each comparison uses one complete, sealed fixture. Only the first fixture
# contributes the boot observation, since archive size affects startup time.
FIXTURES = {
    "gcc,process,blas": "3c80ad5d211a35c47a028460ead662e23a30fa21bb0cfe2738d54b99fcdde0e7",
    "sqlite,git": "aec9cc2e33fe130d2378e3ef0acdec8303f30ea9511a7a49a5948c49a8234b05",
    "zstd,faults,cow,jit": "83d18f60bf99ae7f18b85fb3b0ecef89dbe2a7ba1ba9f09eff6117cbaf8510ad",
    "service,tcp": "a8ed2e694bf8de88926c06276d0236193cc20308a2037572da5fff2983b74df2",
}
# Use the published Quick groups in the same order as ARM64. Unqualified
# observations live outside the baseline directory and must keep their marker.
X86_REFERENCES = {
    "gcc,process,blas": "baselines/5ead05492226aed781a75ac7f5b2e641e2fd225f2ac76fd47042346c2e4e61ba/fyrun.json",
    "sqlite,git": "baselines/14d079b86157762b303840e45546045e9f7b5b73728231882551118d2a1f24c2/fyrun.json",
    "zstd,faults,cow,jit": "baselines/09dd0ed6a2bac7d3c50b3bfab0cd609e05d897acd847c7cc7b77daa3e2c6d5e2/fyrun.json",
    "service,tcp": "baselines/957f11cc41dce95e46d060eaa70f12568a453291793b11015abedad941399188/fyrun.json",
}
ROWS = {
    "boot": "Linux boot",
    "sqlite_main": "SQLite",
    "git_checkout": "Git checkout",
    "gcc": "GCC",
    "zstd_compress": "Zstd",
    "openblas_sgemm": "OpenBLAS",
    "hackbench_pipe": "hackbench",
    "linux_faults": "Page faults",
    "linux_cow": "Fork CoW",
    "luajit_mandelbrot": "LuaJIT",
    "http_ready": "HTTP startup",
    "tcp_fetch": "TCP loopback",
}


def read_result(path, engine, arch, signature=None):
    item = json.loads(path.read_text("utf8"))
    identity = {k: item[k] for k in ("protocol", "host", "fixture", "level")}
    payload = json.dumps(
        identity, sort_keys=True, ensure_ascii=False, separators=(",", ":")
    ).encode()
    noisy = (
        item["noisy_samples"] > 0
        or item["preflight_cpu_pct"] > 15
        or item["peak_background_cpu_pct"] > 15
    )
    if (
        item["signature"] != sha256(payload).hexdigest()
        or (signature is not None and item["signature"] != signature)
        or item.get("arch", "arm64") != arch
        or item["status"] != ("NOISY" if noisy else "OK")
        or (noisy and arch != "x86_64")
        or not 0 <= item["noisy_samples"] <= item["noise_samples"]
        or item["noise_samples"] <= 0
        or not 0 <= item["peak_background_cpu_pct"] <= 100
        or not 0 <= item["preflight_cpu_pct"] <= 100
        or item["engine"] != engine
        or item["rounds"] != 1
        or item["warmup"]
        or item["cores"] != 1
        or item["rotation"]
        or item["level"] != "quick"
        or not all(math.isfinite(t) and t > 0 for t in item["times"].values())
    ):
        raise ValueError(f"incompatible measurement: {path}")
    return item


def references():
    rows = {}
    for group, signature in FIXTURES.items():
        arm = read_result(
            BASE / "baselines" / signature / "fyrun.json", "fyrun", "arm64", signature
        )
        path = BASE / X86_REFERENCES[group]
        ref = read_result(
            path, "fyrun", "x86_64", path.parent.name if path.name == "fyrun.json" else None
        )
        if (
            ref["times"].keys() != arm["times"].keys()
            or any(ref[k] != arm[k] for k in ("host", "artifacts", "protocol"))
            or (ref["status"] == "NOISY") != (path.parent.name == "references")
        ):
            raise ValueError(f"incompatible reference: {path}")
        for key, time in ref["times"].items():
            if key != "boot" or group == "gcc,process,blas":
                rows[key] = (time, ref["status"])
    return rows


def measurements(directory=BASE / "baselines"):
    rows = {}
    artifacts = {}
    host = None
    for signature in FIXTURES.values():
        records = []
        for engine in ENGINES:
            path = directory / signature / (engine + ".json")
            item = read_result(path, engine, "arm64", signature)
            if (
                (host is not None and host != item["host"])
                or artifacts.setdefault(engine, item["artifacts"]) != item["artifacts"]
                or (
                    records
                    and (
                        records[0]["sources"] != item["sources"]
                        or records[0]["times"].keys() != item["times"].keys()
                    )
                )
            ):
                raise ValueError(f"incompatible measurement: {signature}/{engine}")
            host = item["host"]
            records.append(item)
        for key in records[0]["times"]:
            if key == "boot" and key in rows:
                continue
            if key in rows:
                raise ValueError("duplicate workload: " + key)
            rows[key] = [r["times"][key] for r in records]
    if rows.keys() != ROWS.keys():
        raise ValueError("incomplete README workload set")
    return rows


GROUPS = (
    ("系统与网络", "System & network", ("boot", "http_ready", "tcp_fetch")),
    ("开发与数据", "Build & data", ("git_checkout", "gcc", "sqlite_main")),
    ("计算与运行时", "Compute & runtime", ("zstd_compress", "openblas_sgemm", "luajit_mandelbrot")),
    ("进程与内存", "Processes & memory", ("hackbench_pipe", "linux_faults", "linux_cow")),
)
ZH = {
    "boot": "Linux 启动",
    "http_ready": "HTTP 就绪",
    "tcp_fetch": "TCP 回环",
    "git_checkout": "Git 检出",
    "gcc": "GCC 编译",
    "zstd_compress": "Zstd 压缩",
    "linux_faults": "重映射缺页",
    "linux_cow": "写时复制",
}
INK, BLUE, RULE = "#121a30", "#2462f5", "#dce1ea"
BEST, SECOND = "#a9c6ff", "#e0ebff"


def asset_name(compact, zh):
    return "bench-linux" + ("-compact" if compact else "") + (".zh-CN" if zh else "") + ".svg"


def wordmark(zh):
    # Reuse the project's outlined lettering so the lockup needs no installed font.
    svg = (ASSETS / "fyrun-wordmark-light.svg").read_text("utf8")
    paths = svg[svg.index("<g ") : svg.index("</svg>")]
    if not zh:
        paths = paths[: paths.index('<path d="M424 ')] + "</g>"
    return paths


def render(compact=False, zh=False):
    data = measurements()
    refs = references()
    pad, category, workload, cell, row = (
        (10, 0, 157, 108, 47) if compact else (22, 192, 176, 164, 46)
    )
    ref_w = 125 if compact else 174
    table_w = category + workload + 3 * cell + ref_w
    width = table_w + pad * 2
    header = pad + 57
    body = header + 49
    end = body + len(ROWS) * row
    x0 = pad + category + workload
    right = width - pad
    ref_x = right - ref_w
    muted = "#505b70"
    height = end + (85 if compact else 65)
    title = "Linux · i7-12700K · 1 vCPU · 1 GiB"
    description = (
        "耗时越低越好。深蓝和浅蓝分别表示 ARM64 最短和次短耗时。x86-64 仅供参考，星号表示受后台干扰。"
        if zh
        else "Lower is better. Dark and light blue mark the two fastest ARM64 times. "
        "x86-64 is unranked. Asterisks mark background noise."
    )
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" '
        'role="img" aria-labelledby="title description">',
        f'<title id="title">{title}</title><desc id="description">{description}</desc>',
        '<rect width="100%" height="100%" fill="#fff"/>',
        '<g font-family="Inter,Segoe UI,Arial,PingFang SC,Microsoft YaHei,sans-serif" '
        'style="font-variant-numeric:tabular-nums" text-anchor="middle">',
    ]

    def rect(x, y, w, h, fill, radius=0, stroke="none", weight=1):
        out.append(
            f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{radius}" '
            f'fill="{fill}" stroke="{stroke}" stroke-width="{weight}"/>'
        )

    def line(x, y, dx, dy, color=RULE, weight=1):
        out.append(f'<path d="M{x} {y}l{dx} {dy}" stroke="{color}" stroke-width="{weight}"/>')

    def label(x, cy, t, size=19, weight=500, color=INK, anchor="middle"):
        out.append(
            f'<text x="{x}" y="{cy}" dy=".35em" font-size="{size}" '
            f'font-weight="{weight}" fill="{color}" text-anchor="{anchor}">{escape(t)}</text>'
        )

    # Merge the brand header and the category cells. Round the outside corners only.
    out.append(
        f'<clipPath id="bounds"><rect x="{pad}" y="{pad}" width="{table_w}" '
        f'height="{end - pad}" rx="13"/></clipPath>'
    )
    out.append('<g clip-path="url(#bounds)">')
    rect(pad + category, body, table_w - category, end - body, "#f5f6f8")
    rect(ref_x, pad, ref_w, end - pad, "#eef1f5")
    line(ref_x, pad, 0, end - pad, "#c4cbd7", 1.5)
    line(x0, pad, 0, end - pad)
    line(pad if compact else x0, header, right - (pad if compact else x0), 0)
    if category:
        line(pad + category, body, 0, end - body)
    for n in [1, 2]:
        line(x0 + n * cell, header, 0, end - header)
    scale = (0.235 if zh else 0.30) if compact else (0.355 if zh else 0.392)
    logo_x = pad + (14 if compact else 21)
    logo_y = pad + (28 if compact else 36) - 60 * scale
    out.append(f'<g transform="translate({logo_x} {logo_y}) scale({scale})">{wordmark(zh)}</g>')
    if compact:
        label(pad + workload / 2, header + 24, "测试项目" if zh else "Workload", 20, 600)
    else:
        label(pad + 27, pad + 79, title, 16, 500, "#505b70", "start")
    metric = "ARM64 · 耗时（毫秒）↓" if zh else "ARM64 · Time (ms) ↓"
    label(x0 + cell * 1.5, pad + 28, metric, 21, 650)
    ref_header = "x86-64 参考" if zh else ("x86-64 Ref." if compact else "x86-64 Reference")
    label(ref_x + ref_w / 2, pad + 28, ref_header, 18 if compact else 19, 600, muted)
    label(ref_x + ref_w / 2, header + 24, "FyRun WHP", 18 if compact else 20, 600, muted)
    names = ("FyRun", "Rootstock", "QEMU") if compact else tuple(ENGINES.values())
    for i, name in enumerate(names):
        label(
            x0 + cell * (i + 0.5),
            header + 24,
            name,
            18 if compact else 20,
            700 if i == 0 else 600,
            BLUE if i == 0 else INK,
        )

    y = body
    for cn, en, keys in GROUPS:
        line(pad, y, table_w, 0, RULE, 1.6 if compact else 1)
        if category:
            label(
                pad + category / 2,
                y + row * len(keys) / 2,
                cn if zh else en,
                19 if zh else 17,
                600,
                "#184ec9",
            )
        for pos, key in enumerate(keys):
            if pos:
                line(pad + category, y, table_w - category, 0, "#fff", 2)
            name = ZH.get(key, ROWS[key]) if zh else ROWS[key]
            out.append(f'<g id="{key}">')
            label(
                pad + category + (12 if compact else 18),
                y + row / 2,
                name,
                19 if compact else 18,
                550,
                INK,
                "start",
            )
            values = data[key]
            # Rank the same precision the reader sees. Give equal times equal emphasis.
            times = [round(t, 2) for t in values]
            ordered = sorted(set(times))
            for i, t in enumerate(times):
                x = x0 + i * cell
                rank = ordered.index(t)
                out.append(f'<g data-engine="{list(ENGINES)[i]}" data-rank="{rank + 1}">')
                if rank < 2:
                    rect(x + 7, y + 5, cell - 14, row - 10, (BEST, SECOND)[rank], 6)
                label(
                    x + cell / 2,
                    y + row / 2,
                    f"{t:.2f}",
                    21 if compact else 19,
                    700 if rank == 0 else 500,
                )
                out.append("</g>")
            # References never enter the rank calculation or inherit a winner fill.
            ref, status = refs[key]
            out.append(f'<g data-reference="x86_64" data-status="{status}">')
            label(ref_x + ref_w / 2, y + row / 2, f"{ref:.2f}", 20 if compact else 19, 500, muted)
            if status == "NOISY":
                label(right - (12 if compact else 23), y + row / 2 - 4, "*", 18, 700, muted)
            out.append("</g>")
            out.append("</g>")
            y += row
    out.append("</g>")
    rect(pad, pad, table_w, end - pad, "none", 13, RULE, 1.2)
    rect(x0, header, cell, end - header, "none", 12, BLUE, 2)
    labels = ("耗时最短", "耗时次短") if zh else ("Fastest", "Second fastest")
    x = pad + 5
    for i, t in enumerate(labels):
        rect(x, end + 22, 30, 19, (BEST, SECOND)[i], 4)
        label(x + 39, end + 31, t, 18 if compact else 16, 550, "#37425b", "start")
        x += 139 if zh else 132
    note = "x86-64 不参与排名" if zh else "x86-64 is unranked"
    noise = "* 受后台干扰" if zh else "* Background noise"
    if compact:
        label(pad + 5, end + 61, note, 18, 500, muted, "start")
        label(right - 5, end + 61, noise, 18, 500, muted, "end")
    else:
        label(right - (132 if zh else 174), end + 31, note, 16, 500, muted, "end")
        label(right - 5, end + 31, noise, 16, 500, muted, "end")
    return "\n".join([*out, "</g>", "</svg>", ""])


if __name__ == "__main__":
    for zh in (False, True):
        for compact in (False, True):
            (ASSETS / asset_name(compact, zh)).write_text(
                render(compact, zh), encoding="utf8", newline="\n"
            )
