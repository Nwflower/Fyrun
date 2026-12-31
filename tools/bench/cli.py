"""Build release cards from recorded data. Never launches a VM or a benchmark."""
import argparse
from pathlib import Path
import sys
import tomllib

from ingest import ingest
from metrics import HYPERVISOR, METRICS, USER
import render_md
import render_svg
from schema import HOST, LOCAL, SAME, load, validate

DEVICES = {
    "m5": ("MacBook Air M5 24GB", "Apple M5 · 24 GB · Metal · SSD · macOS",
           "sw_vers && system_profiler SPHardwareDataType SPDisplaysDataType",
           "7zz", "posixaio", "Safari / Metal"),
    "oppo-pad-4-pro": ("OPPO Pad 4 Pro", "Snapdragon 8 Elite · Vulkan · UFS · ColorOS/Android",
                       "adb shell getprop ro.product.model  # Run benchmarks inside Termux",
                       "7zz", "libaio", "Chrome / Vulkan"),
    "same-host": ("FyRun x86-64 WHP + reims-vgpu", HOST,
                  "Get-ComputerInfo | Select-Object WindowsProductName,OsBuildNumber",
                  "7z", "windowsaio", "Edge / Vulkan"),
}


def template(device):
    name, hardware, probe, tool, engine, browser = DEVICES[device]
    same = device == "same-host"
    lines = [
        "# Run each separately. Stop at budget and omit incomplete measurements.",
        f"# [ ] {probe}",
        f"# [ ] {tool} b 1 -mmt1    and    {tool} b 1 -mmt    (total rating in MIPS)",
        f"# [ ] {browser}: https://browserbench.org/MotionMark1.3.1/ , FP32 GEMM 2048²",
        "# [ ] Record display Hz, 1000 / P99 frame interval (ms), cold boot to login.",
        "# [ ] In an empty scratch directory with a NEW disposable file only:",
        f"# fio --name=bench --filename=bench.tmp --size=256M --ioengine={engine} --direct=1 "
        "--rw=randrw --rwmixread=50 --bs=4k --iodepth=32 --time_based --runtime=15",
        "# Record read + write IOPS only if asynchronous direct I/O and QD32 are supported.",
    ]
    if same:
        lines += ["# [ ] Check host load and record a quiet-window sample for each run.",
                  '# Replace unquiet_warning with verdict = "CLEAN" only for verified runs.']
    lines += ["", "[[targets]]", f'name = "{name}"', f'hardware = "{hardware}"',
              f'provenance = "{SAME if same else LOCAL}"']
    if same:
        lines += ["unquiet_warning = true", "flagship = true"]
    lines += ['# note = "Record date, build, power, display Hz and run details"', "[targets.values]"]
    keys = [k for k, m in METRICS.items() if same or m.card == USER]
    lines.extend(f"# {k} =   # {METRICS[k].unit}, <= {METRICS[k].wall_budget_s} s" for k in keys)
    lines.append("[targets.wall_s]")
    lines.extend(f"# {k} =   # elapsed seconds" for k in keys)
    return "\n".join(lines) + "\n"


def write(path, content):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")


def render(targets, folder):
    files = {}
    for card, stem in ((USER, "card1-user-perf"), (HYPERVISOR, "card2-hypervisor")):
        files[stem + ".md"] = render_md.render(targets, card)
        files[stem + ".svg"] = render_svg.render(targets, card)
    files["pareto-plots.svg"] = render_svg.pareto(targets)
    files["release-cards.md"] = "\n".join((
        "# FyRun benchmarks\n", files["card1-user-perf.md"], files["card2-hypervisor.md"],
        "![Same-host performance and cost](pareto-plots.svg)\n",
    ))
    for name, content in files.items():
        write(folder / name, content)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    subs = parser.add_subparsers(dest="command", required=True)
    subs.add_parser("validate").add_argument("manifest", type=Path)
    card = subs.add_parser("render")
    card.add_argument("manifest", type=Path)
    card.add_argument("--out-dir", type=Path, required=True)
    imp = subs.add_parser("ingest-e005")
    imp.add_argument("report", type=Path)
    form = subs.add_parser("template")
    form.add_argument("--device", choices=DEVICES, required=True)
    for sub in (imp, form):
        sub.add_argument("--out", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        if args.command in ("validate", "render"):
            targets = load(args.manifest)
            if args.command == "render":
                render(targets, args.out_dir)
            print(f"Validated {len(targets)} targets, {sum(len(t.values) for t in targets)} values")
        else:
            if args.command == "ingest-e005":
                if args.out.resolve() == args.report.resolve():
                    raise ValueError("output must differ from input")
                content = ingest(args.report)
            else:
                content = template(args.device)
            validate(tomllib.loads(content))
            write(args.out, content)
        return 0
    except (OSError, ValueError) as exc:
        print(f"fyrun-bench: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
