"""Archive and compare single observations, never pool different machines or rules."""

import datetime
import uuid
from pathlib import Path

from distributions import distributions, identity, markdown, rejection, spread
from fixture import HERE, DATA, canonical, load, save, sha

RUNS = DATA / "runs"
REFS = DATA / "baselines"
PUBLIC = HERE.parent / "baselines"


def new_run():
    run = (
        datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ-")
        + uuid.uuid4().hex[:8]
    )
    path = RUNS / run
    path.mkdir(parents=True)
    return path


def quality(pre, noise):
    return "NOISY" if pre is None or pre > 15 or noise["contaminated"] else "OK"


def signature(record):
    return sha(canonical({k: record[k] for k in ("protocol", "host", "fixture", "level")}))


def guest_identity(spec):
    sizes = ("dimensions", "threads", "input_bytes", "size_mib", "pages", "seconds", "write_bytes")
    workloads = {"boot": {}}
    for job in spec["jobs"]:
        workloads[job["name"]] = {k: job[k] for k in sizes if k in job}
    return dict(
        memory_mib=spec["memory_mib"],
        guest_sha256=spec["archive"],
        kernel_sha256=spec["kernel"],
        workloads=workloads,
    )


def compare_runs(ids):
    records = []
    for run in ids:
        record = load(RUNS / run / "result.json")
        if record.get("id") != run:
            raise ValueError("archive ID mismatch: " + run)
        records.append(record)
    summary = distributions(records)
    target = RUNS / ids[0] / "comparison"
    save(target / "distributions.json", summary)
    path = target / "distributions.md"
    path.write_text(markdown(summary), encoding="utf8")
    print(path)
    return 0 if summary["groups"] else 1


def reference_path(record, engine):
    return REFS / signature(record) / (engine + ".json")


def validate_pin(record, engine):
    data = record["engines"][engine]
    if "guest" in record:
        reason = rejection(record, data, identity(record, engine, data))
        if reason:
            raise ValueError(reason)
    if (
        data["status"] != "OK"
        or not data["times"]
        or record.get("warmup")
        or record.get("rounds", 1) != 1
    ):
        raise ValueError("only complete, quiet runs can be pinned: " + engine)
    if data.get("noise") is not None and quality(data.get("preflight"), data["noise"]) != "OK":
        raise ValueError("inconsistent quality indicators")
    if "guest" not in record and record.get("arch") == "x86_64":
        from runner import validate

        spec = dict(arch="x86_64", jobs=record["cases"][1:])
        if validate(spec, data["events"]) != data["times"]:
            raise ValueError("serial events do not match x86_64 measurements")


def promote(record, *engines):
    # Validate every requested engine before replacing any of the existing pins.
    for engine in engines:
        validate_pin(record, engine)
    for engine in engines:
        save(reference_path(record, engine), snapshot(record, engine))


def snapshot(record, engine):
    """Portable evidence. Keep local paths, process names and CLI arguments private."""
    data = record["engines"][engine]
    cores = record.get("cores")
    if cores is None and (record.get("cases") or [{}])[0].get("name") == "boot":
        cores = load(DATA / "fixtures" / record["fixture"] / "fixture.json")["cores"]
    return dict(
        **({"arch": record["arch"]} if record.get("arch") == "x86_64" else {}),
        **({"guest": record["guest"], "execution": data.get("execution")} if "guest" in record else {}),
        run=record["id"],
        status=data["status"],
        engine=engine,
        cores=cores,
        rotation=record.get("rotation"),
        noise_samples=data.get("noise", {}).get("samples"),
        noisy_samples=data.get("noise", {}).get("contaminated_samples"),
        signature=signature(record),
        times=data["times"],
        artifacts={Path(path).name: digest for path, digest in data.get("artifacts", {}).items()},
        protocol=record["protocol"],
        host=record["host"],
        fixture=record["fixture"],
        level=record["level"],
        rounds=record.get("rounds", 1),
        warmup=record.get("warmup", False),
        preflight_cpu_pct=data.get("preflight"),
        peak_background_cpu_pct=data.get("peak"),
        wall_ms=data.get("wall_ms"),
        idle=data.get("idle"),
        sources={
            j["name"]: dict(version=j["version"], source=j.get("source"), variant=j["variant"])
            for j in record.get("cases", [])
        },
    )


def reference(record, engine):
    path = reference_path(record, engine)
    if not path.is_file():
        path = PUBLIC / signature(record) / (engine + ".json")
        if not path.is_file():
            return None
    ref = load(path)
    if (
        ref.get("status") != "OK"
        or ref.get("rounds") != 1
        or ref.get("warmup") is not False
        or signature(ref) != signature(record)
        or ref["signature"] != signature(record)
        or ref["engine"] != engine
        # Legacy pins omit ARM64 and rely on the sealed fixture for guest identity.
        or ref.get("arch", "arm64") != record.get("arch", "arm64")
        or ("guest" in ref and ref["guest"] != record.get("guest"))
        or (record.get("cores") is not None and ref.get("cores") != record["cores"])
    ):
        return None
    return ref


def classify(delta):
    a = abs(delta)
    return (
        "flat"
        if a < 3
        else ("weak" if a < 5 else "watch" if a < 10 else "clear" if a < 20 else "large")
        + (" slower" if delta > 0 else " faster")
    )


def history(record, engine):
    """Report spread only across previous runs of the very same binary, never retime it."""
    current = record["engines"][engine]
    key = identity(record, engine, current)
    prev = {}
    for f in sorted(RUNS.glob("*/result.json"), reverse=True):
        if f.parent.name >= record["id"]:
            continue
        old = load(f)
        o = old.get("engines", {}).get(engine)
        if not o or o.get("status") != "OK" or identity(old, engine, o) != key:
            continue
        if "guest" in record and rejection(old, o, key):
            continue
        for k, v in o["times"].items():
            if k == "idle_window":
                continue
            samples = prev.setdefault(k, [])
            if len(samples) < 12:
                samples.append(v)
    return {k: spread(v) for k, v in prev.items() if len(v) >= 3}


def comparisons(record):
    refs = {e: r for e in ("fyrun", "rootstock", "qemu", "native") if (r := reference(record, e))}
    for engine, data in record["engines"].items():
        data["comparisons"] = {}
        data["history"] = {}
        if "guest" in record:
            key = identity(record, engine, data)
            data["excluded"] = rejection(record, data, key)
            if data["excluded"]:
                continue
        if data["status"] != "OK":
            continue
        data["history"] = history(record, engine)
        for e, ref in refs.items():
            if ref["run"] == record["id"]:
                continue
            if "guest" in ref:
                other = identity(ref, e, ref)
                shared = ("cache", "profiled", "pauth")
                if engine == e:
                    shared += ("requested", "actual", "simd_cap")
                if any(key[field] != other[field] for field in shared):
                    continue
            elif "guest" in record and (key["profiled"] or key["cache"] != "cold"):
                continue
            pairs = {}
            for n, val in data["times"].items():
                if n == "idle_window" or n not in ref["times"]:
                    continue
                base = ref["times"][n]
                delta = round((val / base - 1) * 100, 2)
                pairs[n] = dict(base_ms=base, delta_pct=delta, signal=classify(delta))
            if pairs:
                data["comparisons"][e] = dict(run=ref["run"], pairs=pairs)


def report(record, dest):
    lines = [
        "# FyRun · "
        + record["level"]
        + (" · x86_64" if record.get("arch") == "x86_64" else ""),
        "",
        f"单轮，无预热，无自动补跑。宿主 {record['host']['cpu']}，绑核 {record['host']['mask']}。",
        "",
        f"夹具 [{record['fixture'][:12]}]({record['manifest']}) · [完整记录](result.json)",
        "",
        "单位为宿主墙钟毫秒。upstream 为原版程序，adapted 为本地配方或子集。NOISY 仅供排查，不参与基线比较。失败或未支持的测试不计分。",
        "",
    ]
    if record.get("rotation"):
        epoch = record.get("epoch")
        lines += [
            f"轮换替补 `{record['rotation']}`，周期 {epoch if epoch is not None else '按夹具重放'}。只与相同夹具比较。",
            "",
        ]
    back = "../../" if dest.name == "comparison" else "../"
    if record.get("prepare_s") is not None:
        lines += [
            f"准备 {record['prepare_s']:.2f} 秒，含启动前检查的端到端耗时 {record['elapsed_s']:.2f} 秒。",
            "",
        ]
    for engine, r in record["engines"].items():
        lines += ["## " + engine + " · " + r["status"], ""]
        if info := r.get("execution"):
            lines += [
                f"请求后端 `{info['requested']}`，实际后端 `{info['actual'] or 'unknown'}`，"
                f"PAuth `{info['pauth'] or 'unknown'}`，缓存 `{info['cache']}`。", "",
            ]
        if r.get("excluded") and not r.get("error"):
            lines += ["未纳入比较，原因是 " + r["excluded"], ""]
        for file, identity in r.get("artifacts", {}).items():
            lines += [f"`{Path(file).name}` SHA-256 `{identity}`", ""]
        if r.get("error"):
            lines += [r["error"].replace("\n", " ")[:340], ""]
        if "quiet_wait_s" in r:
            lines += [
                f"启动前等待空闲 {r['quiet_wait_s']:.2f} 秒，单项与虚拟机总耗时均不含等待。",
                "",
            ]
        if "wall_ms" in r:
            cpu_part = (
                f"，进程 CPU 时间 {r['process_cpu_ms'] / 1000:.2f} 秒"
                if r.get("process_cpu_ms") is not None
                else ""
            )
            lines += [
                f"总耗时 {r['wall_ms'] / 1000:.2f} 秒{cpu_part}，运行前宿主 CPU {r.get('preflight')}%，运行中后台 CPU 峰值 {r.get('peak')}%。",
                "",
            ]
        if "idle" in r:
            idle = r["idle"]
            value = (
                f"为 {idle['ms_per_s']:.3f} ms/s"
                if idle["cpu_ms"]
                else "未检出计数增量，低于当前计量分辨率，无法推断零占用"
            )
            lines += [
                f"空闲窗口 {idle['wall_ms']:.1f} ms，宿主虚拟机进程树 CPU 时间{value}。观察窗时长不参与快慢比较。",
                "",
            ]
        if "disk_payload_sha256" in r:
            lines += [f"独立临时盘前 4 MiB SHA-256 `{r['disk_payload_sha256']}`。", ""]
        refs = r.get("comparisons", {})
        has_cpu = bool(r.get("cpu_times"))
        cols = (
            ["项目", "版本与来源", "类别", "ms"]
            + (["CPU ms"] if has_cpu else [])
            + ["历史中位数 [范围]（ms）"]
            + [
                (
                    f"[{k}]({back}{v['run']}/report.md) 耗时变化"
                    if (RUNS / v["run"] / "report.md").exists()
                    else f"{k} 耗时变化"
                )
                for k, v in refs.items()
            ]
        )
        lines += ["| " + " | ".join(cols) + " |", "|" + "---|" * len(cols)]
        for j in record["cases"]:
            n = j["name"]
            value = None if n == "idle_window" else r.get("times", {}).get(n)
            cpu_val = None if n == "idle_window" else r.get("cpu_times", {}).get(n)
            label = j["version"].replace("|", "/")
            source = j.get("source")
            if source:
                label = f"[{label}]({source})"
            h = r.get("history", {}).get(n)
            row = [
                n,
                label,
                j["variant"],
                f"{value:.2f}" if value is not None else r.get("skips", {}).get(n, "—"),
            ]
            if has_cpu:
                row.append(f"{cpu_val:.2f}" if cpu_val is not None else "—")
            row.append(
                f"{h['median']:.2f} [{h['min']:.2f}–{h['max']:.2f}] (n={h['n']})" if h else "—"
            )
            for comp in refs.values():
                a = comp["pairs"].get(n)
                row.append(f"{a['delta_pct']:+.2f}% {a['signal']}" if a else "—")
            lines += ["| " + " | ".join(row) + " |"]
        if r.get("structural"):
            st = r["structural"]
            lines += [
                "",
                "无噪音结构指标（跨机器统一）："
                f" `guest_insns={st.get('guest_insns')}`"
                f" · `insns/entry={st.get('insns_per_entry')}`"
                f" · `slow/1K={st.get('slow_per_1k_insns')}`"
                f" · `blocks/1B={st.get('compiled_per_1b_insns')}`"
                f" · `bytes/block={st.get('bytes_per_block')}`"
                f" · `fastTLB_miss={st.get('fast_tlb_miss_pct')}%`"
                f" · `resets/1B={st.get('arena_resets_per_1b_insns')}`"
                f" · `compile_ms={st.get('compile_ms')}`",
            ]
        lines += [""]
    (dest / "report.md").write_text("\n".join(lines) + "\n", encoding="utf8")


def archive(record, dest):
    comparisons(record)
    save(dest / "result.json", record)
    save(dest / "measurements.json", {e: snapshot(record, e) for e in record["engines"]})
    report(record, dest)
