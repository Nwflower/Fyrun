"""FyRun single-pass driver. Run 'python -B tools/bench --help'."""

import argparse
import os
import re
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

import policy
import recipes
import results
import runner
from fixture import DEBUG, HERE, canonical, digest, kernel_for, load, save, sha, verify

ENGINES = ("fyrun", "rootstock", "qemu", "native")


def affected(paths):
    groups = {"sqlite"}
    for name in paths:
        low = name.lower()
        if "smp" in low or "sched" in low:
            groups.update(("process", "gcc", "blas"))
        elif any(s in low for s in ("tlb", "mmu", "mem", "addr", "page")):
            groups.update(("faults", "cow", "process", "gcc"))
        elif any(s in low for s in ("regalloc", "branch", "lower", "jit", "emit", "ir.rs")):
            groups.update(("jit", "gcc", "zstd"))
        elif any(s in low for s in ("fs", "block", "storage", "git")):
            groups.add("git")
        elif not low.endswith((".md", ".svg")):
            return []
    return sorted(groups)


def artifacts(e, linux):
    return {str(p): digest(p) for p in runner.engine_files(e, linux)}


def check_artifacts(files):
    if any(digest(p) != val for p, val in files.items()):
        raise ValueError("binary changed during execution")


def linux_run(e, folder, spec, directory, timeout, mask, r, jit_stats=False):
    x86 = spec.get("arch") == "x86_64"
    if x86 and e != "fyrun":
        r.update(status="UNSUPPORTED", error="x86_64 Linux requires FyRun WHP")
        return
    if e == "native":
        r.update(
            status="UNSUPPORTED", error="Native x86 cannot execute this ARM64 Linux image directly."
        )
        return
    disk = any(j.get("group") == "disk" for j in spec["jobs"])
    if disk and e not in ("fyrun", "qemu"):
        r.update(status="UNSUPPORTED", error="engine has no independent disk adapter")
        return
    r["artifacts"] = artifacts(e, True)
    cmd = runner.command(
        e, spec, directory / "guest.cpio", timeout, kernel=kernel_for(spec), jit_stats=jit_stats
    )
    if disk:
        path = runner.attach_disk(e, cmd, folder)
    runner.preflight(r)
    data = runner.execute(cmd, folder, timeout, mask)
    r.update(data, peak=data["noise"]["peak_net_background_cpu_pct"])
    check_artifacts(r["artifacts"])
    stderr_text = (folder / "stderr.log").read_text("utf8")
    r["execution"] = runner.execution(e, spec, cmd, stderr_text)
    if data["rc"] != 0:
        if e == "rootstock" and "bits of address" in stderr_text:
            r.update(
                status="UNSUPPORTED",
                error="Rootstock refused the guest virtual address width. See stderr.log.",
            )
            return
        raise ValueError(
            "timeout" if data["rc"] is None else f"exit {data['rc']}: {stderr_text[-360:]}"
        )
    shutdown = "[fyrun] Q35 Shutdown" if x86 else "stop=guest"
    if e == "fyrun" and shutdown not in stderr_text:
        raise ValueError("missing clean guest shutdown")
    r["times"] = runner.validate(spec, data["events"])
    cpu_times = runner.validate_cpu(spec, data.get("event_cpu_ms", []))
    if cpu_times:
        r["cpu_times"] = cpu_times
    parsed_jit = runner.parse_jit_stats(stderr_text)
    if parsed_jit:
        r["jit_stats"] = parsed_jit
        r["structural"] = runner.structural_metrics(parsed_jit, data.get("process_cpu_ms"))
    if disk:
        with path.open("rb") as f:
            payload = f.read(4 << 20)
            if len(payload) != 4 << 20 or not any(payload) or any(f.read(4096)):
                raise ValueError("unexpected scratch image contents")
            r["disk_payload_sha256"] = sha(payload)
    for job in spec["jobs"]:
        if job.get("observe") == "host_cpu":
            r["idle"] = runner.idle_cpu(data, job["seconds"])
    r["status"] = results.quality(r["preflight"], data["noise"])


def micro_run(e, folder, jobs, timeout, mask, r, jit_stats=False):
    r["artifacts"] = artifacts(e, False)
    runner.preflight(r)
    r.update(rows=[], wall_ms=0, process_cpu_ms=0, peak=0, skips={})
    times = {}
    cpu_times = {}
    for job in jobs:
        n = job["name"]
        img = job["images"]
        if e == "native" and "shared" not in img:
            r["skips"][n] = "UNSUPPORTED"
            continue
        info = img.get("shared") or img["fyrun" if e == "fyrun" else "other"]
        kernel = DEBUG / "oracle" / info["path"]
        if digest(kernel) != info["sha256"]:
            raise ValueError("image mismatch " + n)
        cmd = runner.command(e, dict(job, memory_mib=512), None, timeout, kernel, jit_stats=jit_stats)
        data = runner.execute(cmd, folder / n, timeout, mask)
        r["rows"].append(dict(name=n, **data))
        r["wall_ms"] += data["wall_ms"]
        r["process_cpu_ms"] = round(r["process_cpu_ms"] + data.get("process_cpu_ms", 0.0), 4)
        r["peak"] = max(r["peak"], data["noise"]["peak_net_background_cpu_pct"])
        if data["rc"] != 0 or digest(folder / n / "serial.log") != job["expected"]:
            raise ValueError("exit or checksum mismatch: " + n)
        times[n] = data["wall_ms"]
        if "process_cpu_ms" in data:
            cpu_times[n] = data["process_cpu_ms"]
    check_artifacts(r["artifacts"])
    r["times"] = times
    if cpu_times:
        r["cpu_times"] = cpu_times
    r["status"] = (
        (
            "NOISY"
            if r["preflight"] > 15 or any(j["noise"]["contaminated"] for j in r["rows"])
            else "OK"
        )
        if times
        else "UNSUPPORTED"
    )


def parser():
    p = argparse.ArgumentParser(
        description=__doc__,
        epilog="Prepare guest assets with python -B tools/bench prepare [--rootstock].",
    )
    p.add_argument(
        "action",
        choices=[
            "rolling",
            "quick",
            "standard",
            "full",
            "micro",
            "affected",
            "pack",
            "replay",
            "pin",
            "compare",
            "macos",
        ],
    )
    p.add_argument(
        "--engines", default="fyrun", help="comma-separated subset of " + ",".join(ENGINES)
    )
    p.add_argument(
        "--arch",
        choices=["arm64", "x86_64"],
        help="Linux guest ISA (default arm64, replay uses the sealed ISA)",
    )
    p.add_argument("--level", choices=["quick", "standard", "full"], default="quick")
    p.add_argument(
        "--kernel",
        choices=["auto", "rpi", "virt"],
        default="auto",
        help="Linux kernel profile (8 vCPUs and disk require virt)",
    )
    p.add_argument("--cores", type=int, choices=[1, 4, 8], default=1)
    p.add_argument("--only", help="comma-separated workload groups, or exact micro names")
    p.add_argument("--epoch", type=int, help="rolling slot index (default UTC calendar day)")
    p.add_argument("--changed", nargs="+", help="changed paths for affected; default git diff HEAD")
    p.add_argument("--recipe", type=Path, help="trusted local guest recipe, JSON v1")
    p.add_argument("--fixture", help="fixture hash or unique prefix for replay")
    p.add_argument(
        "--refresh", action="store_true", help="reassemble the fixture from verified sources"
    )
    p.add_argument("--affinity", default="pcore" if os.name == "nt" else "auto")
    p.add_argument(
        "--wait-quiet",
        type=int,
        default=0,
        metavar="SECONDS",
        help="wait for 10 consecutive quiet seconds before launch, never repeat a benchmark",
    )
    p.add_argument("--timeout", type=int, help="positive seconds per external launch")
    p.add_argument("--run", nargs="+", help="one archived run to pin, one or more to compare")
    p.add_argument("--plan", action="store_true", help="prepare and inspect without executing")
    p.add_argument(
        "--jit-stats",
        action="store_true",
        help="enable FyRun ARM64 --emit-jit-stats to record noise-free normalized structural metrics",
    )
    return p


def validate_request(args):
    engines = args.engines.split(",")
    if len(set(engines)) != len(engines) or set(engines) - set(ENGINES):
        raise ValueError("unknown or repeated engine")
    a = args.action
    if args.arch and a not in ("quick", "pack", "standard", "full", "affected", "rolling"):
        raise ValueError("--arch requires a Linux profile")
    if args.arch == "x86_64" and a not in ("quick", "pack"):
        raise ValueError("x86_64 supports Quick only")
    if args.kernel != "auto" and a not in (
        "quick",
        "standard",
        "full",
        "rolling",
        "pack",
        "affected",
    ):
        raise ValueError("kernel selection requires a Linux profile")
    if args.recipe and a not in ("quick", "standard", "full", "pack"):
        raise ValueError("custom recipes require a Linux profile")
    if args.epoch is not None and a != "rolling":
        raise ValueError("--epoch is for rolling only")
    cycle = (policy.epoch() if args.epoch is None else args.epoch) if a == "rolling" else None
    if a == "rolling" and args.only:
        raise ValueError("rolling cannot add --only groups")
    if a == "macos" and args.only:
        raise ValueError("fixed macOS profile")
    return engines, cycle


def archived_run(args, engines):
    a = args.action
    if not args.run or any(not re.fullmatch(r"[0-9]+T[0-9]+Z-[a-f0-9]+", v) for v in args.run):
        raise ValueError("provide --run ID")
    if len(args.run) > 1:
        if a == "pin":
            raise ValueError("pin accepts exactly one run")
        return results.compare_runs(args.run)
    d = results.RUNS / args.run[0]
    record = load(d / "result.json")
    if a == "pin":
        for e in engines:
            if e not in record["engines"] or record["engines"][e]["status"] != "OK":
                raise ValueError("only a quiet completed run can be pinned: " + e)
        results.promote(record, *engines)
        print("Pinned", args.run[0], *engines)
    else:
        results.comparisons(record)
        target = d / "comparison"
        target.mkdir(exist_ok=True)
        record["manifest"] = "../" + record["manifest"]
        save(target / "result.json", record)
        results.report(record, target)
        print(target / "report.md")
    return 0


@dataclass(frozen=True)
class RunPlan:
    level: str
    only: list[str]
    mask: int | None
    cycle: int | None


def plan_run(args, cycle):
    a = args.action
    _, mask = runner.parse_affinity_mode(args.affinity)
    if args.wait_quiet and args.wait_quiet < 11:
        raise ValueError("--wait-quiet needs at least 11 seconds")
    if args.timeout is not None and args.timeout < 1:
        raise ValueError("positive timeout required")
    only = args.only.split(",") if args.only else []
    level = a if a in ["quick", "standard", "full", "micro", "macos"] else args.level
    if a == "affected":
        changed = (
            args.changed
            or subprocess.check_output(
                ["git", "diff", "HEAD", "--name-only"], cwd=DEBUG.parent, text=True
            ).splitlines()
        )
        only = affected(changed)
    if a == "replay" and (only or args.recipe or not args.fixture):
        raise ValueError("use replay --fixture ID without overrides")
    if args.fixture and a != "replay":
        raise ValueError("use replay --fixture ID")
    return RunPlan(level, only, mask, cycle)


@dataclass(frozen=True)
class Prepared:
    level: str
    spec: dict | list
    cases: list
    fixture: str
    manifest: str
    directory: Path | None


def prepare_run(args, plan, engines):
    a = args.action
    level, only, cycle = plan.level, plan.only, plan.cycle
    directory = None
    if a == "micro":
        spec = policy.micro(load(HERE / "micro.lock.json"), only)
        if set(only) - {j["name"] for j in spec}:
            raise ValueError("unknown micro case")
        fixture = sha(canonical(spec))
        cases = [dict(name=j["name"], version="FyRun local", variant="diagnostic") for j in spec]
        manifest = "micro.json"
    elif a == "macos":
        import macos

        if engines != ["fyrun"]:
            raise ValueError("macos profile currently requires fyrun")
        spec = macos.profile()
        cases = macos.CASES
        fixture = sha(canonical(spec))
        manifest = "macos.json"
    else:
        directory = (
            recipes.find(args.fixture)
            if a == "replay"
            else recipes.build(
                level,
                args.cores,
                only,
                args.recipe,
                args.refresh,
                cycle,
                args.kernel,
                args.arch or "arm64",
            )
        )
        spec = verify(directory)
        fixture = directory.name
        level = spec["level"]
        cases = [spec["boot"]] + spec["jobs"]
        manifest = "../../fixtures/" + fixture + "/fixture.json"
        print(
            directory / "fixture.json",
            spec.get("arch", "arm64"),
            spec["boot"]["version"],
            f"{spec['cores']} vCPU",
            flush=True,
        )
    return Prepared(level, spec, cases, fixture, manifest, directory)


def execute(args):
    start = time.monotonic()
    engines, cycle = validate_request(args)
    a = args.action
    if a in ("pin", "compare"):
        return archived_run(args, engines)
    plan = plan_run(args, cycle)
    prepared = prepare_run(args, plan, engines)
    level, spec, cases = prepared.level, prepared.spec, prepared.cases
    fixture, manifest, mask = prepared.fixture, prepared.manifest, plan.mask
    if isinstance(spec, dict) and spec.get("rotation"):
        print("Rolling replacement:", spec["rotation"])
    print(level, ", ".join(j["name"] for j in cases), flush=True)
    if args.plan or a == "pack":
        return 0
    dest = results.new_run()
    if a in ["micro", "macos"]:
        save(dest / manifest, spec)
    record = dict(
        protocol="fyrun-serial-1",
        id=dest.name,
        host=runner.host(mask),
        fixture=fixture,
        manifest=manifest,
        cores=spec.get("cores") if isinstance(spec, dict) else None,
        level=level,
        cases=cases,
        engines={},
        rotation=spec.get("rotation") if isinstance(spec, dict) else None,
        epoch=cycle,
        warmup=False,
        rounds=1,
        prepare_s=round(time.monotonic() - start, 3),
    )
    if prepared.directory is not None:
        record["arch"] = spec.get("arch", "arm64")
        record["guest"] = results.guest_identity(spec)
    timeout = (
        args.timeout
        or {"quick": 150, "standard": 900, "full": 7200, "micro": 90, "macos": 540}[level]
    )
    print(dest, flush=True)
    for e in engines:
        folder = dest / e
        r = record["engines"][e] = dict(status="FAILED", times={})
        try:
            r["quiet_limit_s"] = args.wait_quiet
            if a == "micro":
                micro_run(e, folder, spec, timeout, mask, r, jit_stats=args.jit_stats)
            elif a == "macos":
                import macos

                macos.run(folder, spec, timeout, mask, r)
            else:
                linux_run(
                    e, folder, spec, prepared.directory, timeout, mask, r, jit_stats=args.jit_stats
                )
        except Exception as ex:
            r.update(status="FAILED", error=str(ex), times={})
        finally:
            record["elapsed_s"] = round(time.monotonic() - start, 3)
            results.archive(record, dest)
        print(e, r["status"], r.get("wall_ms", "-"), "ms", r.get("error", ""), flush=True)
    print(dest / "report.md")
    return (
        1
        if any(r["status"] == "FAILED" for r in record["engines"].values())
        else 2
        if any(r["status"] == "UNSUPPORTED" for r in record["engines"].values())
        else 0
    )


def main():
    try:
        sys.exit(execute(parser().parse_args()))
    except (ValueError, OSError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(str(error))


if __name__ == "__main__":
    main()
