"""Compare independent Linux boots without changing their timing protocol."""

import math
from statistics import median

from fixture import canonical
from runner import validate

METRICS = ("compile_ms", "slow_exits", "exit_count")


def valid_counter(value):
    return type(value) in (int, float) and math.isfinite(value) and value >= 0


def identity(record, engine, data):
    host = record.get("host") or {}
    guest = record.get("guest") or {}
    execution = data.get("execution") or {}
    artifacts = (data.get("artifacts") or {}).values()
    return dict(
        engine=engine,
        protocol=record.get("protocol"),
        level=record.get("level"),
        arch=record.get("arch"),
        cpu=host.get("cpu"),
        system=host.get("system"),
        logical=host.get("logical"),
        mask=host.get("mask"),
        cores=record.get("cores"),
        memory_mib=guest.get("memory_mib"),
        kernel_sha256=guest.get("kernel_sha256"),
        guest_sha256=guest.get("guest_sha256"),
        fixture=record.get("fixture"),
        workloads=guest.get("workloads"),
        artifacts=sorted(artifacts) if all(isinstance(x, str) and x for x in artifacts) else None,
        requested=execution.get("requested"),
        actual=execution.get("actual"),
        pauth=execution.get("pauth"),
        cache=execution.get("cache"),
        profiled=execution.get("profiled"),
        simd_cap=execution.get("simd_cap", "unspecified"),
    )


def rejection(record, data, key):
    noise = data.get("noise") or {}
    if data.get("status") == "NOISY":
        peak = noise.get("peak_net_background_cpu_pct")
        return f"NOISY (preflight={data.get('preflight')}%, peak={peak}%, samples={noise.get('samples')})"
    if data.get("status") != "OK":
        return f"{data.get('status', 'missing status')} · {data.get('error', 'not scored')}"
    missing = [k for k, v in key.items() if v is None or v in ("", "unknown", "none", [], {})]
    if missing:
        return "unknown " + ", ".join(missing)
    for field in ("cores", "logical", "memory_mib"):
        if type(key[field]) is not int or key[field] <= 0:
            return "invalid " + field
    if key["cache"] not in ("cold", "warm", "persisted"):
        return "unknown cache"
    if key["cache"] == "cold" and record.get("warmup"):
        return "cold cache with warmup"
    execution = data["execution"]
    if execution.get("fallback"):
        return "backend fallback: " + str(execution["fallback"])
    selected = execution.get("selected", key["actual"])
    if selected != key["actual"] or key["requested"] not in ("auto", key["actual"]):
        return f"backend fallback {key['requested']} / {selected} / {key['actual']}"
    for name in METRICS:
        value = execution.get(name)
        if value is not None and not valid_counter(value):
            return "invalid " + name
    if record.get("rounds") != 1 or data.get("rc") != 0:
        return "missing or failed single-run exit"
    samples = noise.get("samples")
    loads = (data.get("preflight"), noise.get("peak_net_background_cpu_pct"))
    if (
        noise.get("contaminated") is not False
        or noise.get("contaminated_samples") != 0
        or type(samples) is not int or samples <= 0
        or any(type(v) not in (int, float) or not 0 <= v <= 15 for v in loads)
    ):
        return "noise or incomplete sampling"
    cases = record.get("cases", [])
    if not cases or cases[0].get("name") != "boot":
        return "missing Linux workload"
    # Check the original PASS markers as well as the derived measurements.
    try:
        times = validate(dict(arch=key["arch"], jobs=cases[1:]), data.get("events", []))
    except (ValueError, TypeError, KeyError) as error:
        return f"output validation: {error}"
    if times != data.get("times") or any(not math.isfinite(t) or t <= 0 for t in times.values()):
        return "invalid or inconsistent timing"
    return None


def spread(values):
    center = median(values)
    return dict(
        n=len(values), median=center, min=min(values), max=max(values),
        mad=median(abs(x - center) for x in values),
    )


def distributions(records):
    """Group by the complete measurement identity. Never average per-run averages."""
    groups = {}
    rejected = []
    seen = set()
    for record in records:
        run = record["id"]
        if run in seen:
            raise ValueError("duplicate run: " + run)
        seen.add(run)
        if not record.get("engines"):
            rejected.append(dict(run=run, engine="unknown", reason="missing engine evidence"))
            continue
        for engine, data in record["engines"].items():
            key = identity(record, engine, data)
            reason = rejection(record, data, key)
            if reason:
                rejected.append(dict(run=run, engine=engine, reason=reason))
                continue
            group = groups.setdefault(canonical(key), dict(identity=key, runs=[], times={}, metrics={}))
            group["runs"].append(run)
            cpu_times = data.get("cpu_times")
            for name, value in data["times"].items():
                if name == "idle_window":
                    continue
                group["times"].setdefault(name, []).append(value)
                if isinstance(cpu_times, dict) and valid_counter(cpu_times.get(name)):
                    group.setdefault("cpu_times", {}).setdefault(name, []).append(cpu_times[name])
            for name in METRICS:
                value = data["execution"].get(name)
                if value is not None:
                    group["metrics"].setdefault(name, []).append(value)
    rows = list(groups.values())
    for group in rows:
        for field in ("times", "metrics", "cpu_times"):
            if field in group:
                group[field] = {name: spread(values) for name, values in group[field].items()}
    varying = []
    if rows:
        for name, value in rows[0]["identity"].items():
            if any(row["identity"][name] != value for row in rows[1:]):
                varying.append(name)
    return dict(groups=rows, varying=varying, rejected=rejected)


def markdown(summary):
    lines = [
        "# Linux 重复测量", "",
        "每个样本来自一次独立启动。耗时和编译时间单位为 ms，退出次数按整次启动统计。"
        "MAD 表示中位绝对偏差。每项单独计数，缺失计数器不补零。"
        "详见[分组数据](distributions.json)。", "",
    ]
    if summary["varying"]:
        lines += ["分组间不同的字段有 " + "、".join(summary["varying"]) + "。", ""]
    for i, group in enumerate(summary["groups"], 1):
        k = group["identity"]
        profiling = "开启" if k["profiled"] else "关闭"
        lines += [
            f"## {i} · {k['engine']} · {k['artifacts'][0][:12]} · {k['cores']} vCPU · {k['cache']}", "",
            f"请求 `{k['requested']}`，实际 `{k['actual']}`，{k['arch']}，PAuth `{k['pauth']}`，"
            f"SIMD `{k['simd_cap']}`，性能计数{profiling}。", "",
            f"{k['cpu']} · {k['system']} · {k['logical']} 逻辑核 · 掩码 {k['mask']} · "
            f"{k['memory_mib']} MiB · {k['level']} · {k['protocol']}", "",
            f"内核 `{k['kernel_sha256']}`，客体 `{k['guest_sha256']}`，夹具 `{k['fixture']}`。", "",
            "程序摘要 " + "、".join(f"`{v}`" for v in k["artifacts"]), "",
            "原始记录 " + "、".join(f"[{v}](../../{v}/result.json)" for v in group["runs"]), "",
            "| 项目 | 规模 | n | 中位数 | MAD | 最小 | 最大 |", "|---|---|---:|---:|---:|---:|---:|",
        ]
        for section in ("times", "cpu_times", "metrics"):
            for name, row in group.get(section, {}).items():
                sizes = k["workloads"].get(name, {})
                size = ", ".join(f"{a}={v}" for a, v in sizes.items()) or "—"
                label = f"{name} (CPU ms)" if section == "cpu_times" else name
                lines.append(
                    f"| {label} | {size} | {row['n']} | {row['median']:.4f} | "
                    f"{row['mad']:.4f} | {row['min']:.4f} | {row['max']:.4f} |"
                )
        lines.append("")
    lines += [f"## 排除的记录（{len(summary['rejected'])}）", ""]
    for row in summary["rejected"]:
        reason = row["reason"].replace("\n", " ")
        lines.append(f"- [{row['run']}](../../{row['run']}/result.json) · {row['engine']} · {reason}")
    return "\n".join(lines) + "\n"
