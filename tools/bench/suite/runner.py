"""One process tree per boot. Line timestamps use the host monotonic clock."""

import os
import platform
import re
import shutil
import sys
import threading
import time
from pathlib import Path

from fixture import CACHE, DEBUG, HERE, IMAGE

sys.path.insert(0, str(HERE.parent))
sys.path.insert(0, str(HERE.parents[1] / "checks"))
from job_monitor import BackgroundMonitor, CpuSampler, ProcessTree
from pcore_affinity import current_mask, inherited_affinity, parse_affinity_mode as parse_affinity_mode


def engine_files(engine, linux=True):
    ext = DEBUG / "target-rootstock"
    return {
        "fyrun": [
            Path(
                os.getenv(
                    "FYRUN_BIN",
                    DEBUG / "target/release" / ("fyrun.exe" if os.name == "nt" else "fyrun"),
                )
            ).resolve()
        ],
        "rootstock": [
            (CACHE / "rs" if linux else ext) / "release/rootstock-cli.exe",
            ext / "x86_64-unknown-none/release/monitor",
        ],
        "qemu": [
            Path(
                os.getenv(
                    "FYRUN_QEMU_AARCH64",
                    shutil.which("qemu-system-aarch64") or "qemu-system-aarch64",
                )
            ).resolve()
        ],
        "native": [DEBUG / "target-bench/release/native-bench.exe"],
    }[engine]


def host(mask):
    cpu = platform.processor()
    if os.name == "nt":
        import winreg

        with winreg.OpenKey(
            winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"
        ) as k:
            cpu = winreg.QueryValueEx(k, "ProcessorNameString")[0].strip()
    elif sys.platform == "linux" and not cpu:
        # platform.processor() can be empty on Linux even on x86 hosts.
        with Path("/proc/cpuinfo").open(encoding="utf8") as info:
            cpu = next((line.partition(":")[2].strip() for line in info if line.startswith("model name")), "")
    return dict(
        cpu=cpu,
        system=platform.platform(),
        logical=os.cpu_count(),
        mask=hex(mask if mask is not None else current_mask()),
    )


def cpu_hz():
    return 10000000 if os.name == "nt" else os.sysconf("SC_CLK_TCK")


def parse_jit_stats(stderr_text):
    stats = None
    for line in stderr_text.splitlines():
        if "[fyrun] jit_stats " not in line:
            continue
        parsed = {}
        for key, raw in re.findall(r"([a-z0-9_]+)=([0-9]+(?:\.[0-9]+)?)", line):
            parsed[key] = float(raw) if "." in raw else int(raw)
        if parsed:
            stats = parsed
    return stats


def structural_metrics(jit_stats, cpu_ms=None):
    if not jit_stats:
        return None
    insns = jit_stats.get("guest_insns", 0)
    entries = jit_stats.get("native_entries", 0)
    slow = jit_stats.get("slow_steps", 0)
    blocks = jit_stats.get("compiled_blocks", 0)
    emitted = jit_stats.get("emitted_code_bytes", 0)
    hits = jit_stats.get("fast_tlb_hits", 0)
    misses = jit_stats.get("fast_tlb_misses", 0)
    resets = jit_stats.get("arena_resets", 0)
    compile_ms = jit_stats.get("compile_ms", 0.0)
    tlb_total = hits + misses
    out = dict(
        guest_insns=insns,
        insns_per_entry=round(insns / entries, 2) if entries else None,
        slow_per_1k_insns=round(slow * 1e3 / insns, 4) if insns else None,
        compiled_per_1b_insns=round(blocks * 1e9 / insns, 1) if insns else None,
        bytes_per_block=round(emitted / blocks, 1) if blocks else None,
        fast_tlb_miss_pct=round(misses * 100.0 / tlb_total, 4) if tlb_total else None,
        arena_resets_per_1b_insns=round(resets * 1e9 / insns, 3) if insns else None,
        compile_ms=round(compile_ms, 3),
    )
    if cpu_ms is not None and cpu_ms > 0:
        out["compile_pct_of_cpu"] = round(compile_ms * 100.0 / cpu_ms, 2)
    return out


def command(engine, spec, archive, timeout, kernel=IMAGE, jit_stats=False):
    linux = archive is not None
    files = engine_files(engine, linux)
    args = [str(f) for f in files]
    cores = str(spec["cores"])
    mem = str(spec["memory_mib"])
    if spec.get("arch") == "x86_64":
        if not linux or engine != "fyrun":
            raise ValueError("x86_64 requires FyRun Linux")
        return args + [
            "run",
            "--cpus",
            cores,
            "--memory-mib",
            mem,
            "--kernel",
            str(kernel),
            "--initrd",
            str(archive),
            "--cmdline",
            spec["cmdline"],
            "--timeout-secs",
            str(timeout),
        ]
    if engine == "fyrun":
        args += [
            "arm64",
            "--engine",
            "jit",
            "--pauth",
            "full",
            "--cpus",
            cores,
            "--memory-mib",
            mem,
            "--budget",
            "10000000000000",
            "--kernel",
            str(kernel),
        ]
        if linux:
            args += ["--realtime", "--cmdline", spec["cmdline"], "--initrd", str(archive)]
        if jit_stats:
            args += ["--emit-jit-stats"]
    elif engine == "rootstock":
        if linux:
            args += [str(kernel), str(archive), spec["cmdline"], cores, mem, str(timeout)]
        else:
            args.insert(1, "--monitor")
            args += ["--kernel", str(kernel), "--cpus", cores, "--memory-mib", mem]
    elif engine == "qemu":
        args += [
            "-M",
            "virt",
            "-cpu",
            "max,pauth-qarma5=on",
            "-accel",
            "tcg,thread=multi",
            "-smp",
            cores,
            "-m",
            mem + "M",
            "-display",
            "none",
            "-monitor",
            "none",
            "-serial",
            "stdio",
            "-kernel",
            str(kernel),
        ]
        if linux:
            args += ["-append", spec["cmdline"], "-initrd", str(archive)]
    elif engine == "native":
        args += [spec["name"]]
    return args


def execution(engine, spec, cmd, stderr):
    """Match the launch request to evidence from the process that actually ran."""
    # Each Linux launch starts a new process with an empty translation cache.
    info = dict(cache="cold", profiled="--emit-jit-stats" in cmd or "--jit-stats" in cmd)
    if spec.get("arch") == "x86_64":
        backend = "whp" if os.name == "nt" else "kvm"
        completed = "[fyrun] Q35 Shutdown" in stderr
        return dict(info, requested=backend, actual=backend if completed else None, pauth="n/a")
    if engine == "qemu":
        # The single -accel option has no fallback. Only a validated run can be scored.
        accel = cmd[cmd.index("-accel") + 1].split(",")[0]
        return dict(info, requested=accel, actual=accel, pauth="qarma5")
    if engine == "rootstock":
        # The external adapter does not report the guest PAuth configuration.
        return dict(info, requested="whp", actual=None, pauth=None)
    info.update(requested=cmd[cmd.index("--engine") + 1], pauth=cmd[cmd.index("--pauth") + 1])
    actual = set()
    for line in stderr.splitlines():
        if not line.startswith("[fyrun] "):
            continue
        if line.startswith("[fyrun] ARM64 automatic selection:"):
            info["fallback"] = line.partition(":")[2].strip()
        fields = dict(re.findall(r"(\w+)=([^\s]+)", line))
        if line.startswith("[fyrun] ARM64 "):
            if "actual_engine" in fields:
                actual.add(fields["actual_engine"])
            if "engine" in fields and "stop" in fields:
                actual.add(fields["engine"])
            if "selected_engine" in fields:
                info["selected"] = fields["selected_engine"]
            if "simd_cap" in fields:
                info["simd_cap"] = fields["simd_cap"]
        elif line.startswith("[fyrun] jit_stats "):
            info["profiled"] = True
            if "compile_ms" in fields:
                info["compile_ms"] = float(fields["compile_ms"])
            if "slow_exits" in fields:
                info["slow_exits"] = int(fields["slow_exits"])
        elif line.startswith("[fyrun] exit_profile "):
            info["profiled"] = True
            if "total" in fields:
                info["exit_count"] = int(fields["total"])
    info["actual"] = actual.pop() if len(actual) == 1 else None
    return info


def preflight(record):
    """Only gate the unstarted guest. A noisy result never triggers a rerun."""
    limit = record.get("quiet_limit_s", 0)
    start = time.monotonic()
    probe = CpuSampler()
    streak = 0
    while True:
        time.sleep(0.5 if limit else 0.25)
        load = probe.sample()["host_cpu_pct"]
        if not limit:
            break
        elapsed = time.monotonic() - start
        record["quiet_wait_s"] = round(elapsed, 3)
        if elapsed > limit:
            raise TimeoutError("quiet window unavailable, guest not started")
        streak = streak + 1 if load <= 10 else 0
        if streak >= 20:
            break
    record["preflight"] = round(load, 2)


def execute(cmd, out, timeout, mask, on_line=None):
    out.mkdir(parents=True, exist_ok=True)
    samples = {}
    events = []
    event_cpu_ms = []
    errors = []
    hz = cpu_hz()

    def drain(stream, filename, serial):
        try:
            with stream, (out / filename).open("w", encoding="utf8", newline="\n") as dest:
                for line in stream:
                    ms = (time.perf_counter_ns() - start) * 1e-6
                    if serial and line.strip() in (
                        "FYBENCH BEGIN idle_window",
                        "FYBENCH END idle_window",
                    ):
                        samples[line.split()[1]] = dict(ms=ms, ticks=tree.cpu_ticks())
                    if serial and (line.startswith("FYBENCH ") or on_line):
                        if not on_line or on_line(line, ms):
                            stripped = line.strip()
                            events.append([stripped, round(ms, 4)])
                            event_cpu_ms.append([stripped, round(tree.cpu_ticks() * 1000 / hz, 4)])
                    dest.write(line)
                    if serial:
                        dest.flush()
        except Exception as e:
            errors.append(e)

    with inherited_affinity(mask):
        monitor = BackgroundMonitor(0.5)
        start = time.perf_counter_ns()
        deadline = time.monotonic() + timeout
        with ProcessTree(cmd, out) as tree:
            stdout, stderr = tree.detach_streams()
            readers = [
                threading.Thread(target=drain, args=(s, f, flag), daemon=True)
                for s, f, flag in [(stdout, "serial.log", True), (stderr, "stderr.log", False)]
            ]
            with monitor.attach(tree):
                for t in readers:
                    t.start()
                rc = tree.wait(deadline)
                elapsed = (time.perf_counter_ns() - start) * 1e-6
                final_cpu_ms = round(tree.cpu_ticks() * 1000 / hz, 4)
                tree.kill()
            for t in readers:
                t.join(5)
                if t.is_alive():
                    raise RuntimeError("pipe not drained")
    if errors:
        raise errors[0]
    return dict(
        cmd=cmd,
        rc=rc,
        wall_ms=round(elapsed, 4),
        process_cpu_ms=final_cpu_ms,
        events=events,
        event_cpu_ms=event_cpu_ms,
        noise=monitor.summary(),
        cpu_samples=samples,
    )


def idle_cpu(data, seconds):
    samples = data.get("cpu_samples", {})
    if samples.keys() != {"BEGIN", "END"}:
        raise ValueError("incomplete idle window")
    dt = samples["END"]["ms"] - samples["BEGIN"]["ms"]
    ticks = samples["END"]["ticks"] - samples["BEGIN"]["ticks"]
    if not seconds * 900 <= dt <= seconds * 1200 or ticks < 0:
        raise ValueError("unreliable idle window")
    hz = 10000000 if os.name == "nt" else os.sysconf("SC_CLK_TCK")
    return dict(
        wall_ms=round(dt, 4), cpu_ms=ticks * 1000 / hz, ms_per_s=round(ticks * 1000000 / hz / dt, 3)
    )


def attach_disk(e, cmd, folder):
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / "scratch.raw"
    with path.open("xb") as f:
        f.truncate(64 << 20)
    if e == "fyrun":
        cmd += ["--virtio-blk", str(path)]
    elif e == "qemu":
        cmd += [
            "-drive",
            "if=none,file=scratch.raw,format=raw,id=bench",
            "-device",
            "virtio-blk-device,drive=bench",
        ]
    else:
        raise ValueError("no scratch-disk adapter for " + e)
    return path


def validate(spec, events):
    """One ordered BEGIN/END/PASS per job, no partial successes."""
    queue = iter(events)

    def expect(tag):
        line, t = next(queue, ("missing", None))
        if line != "FYBENCH " + tag:
            raise ValueError(f"expected {tag}, received {line}")
        return t

    ready = expect("READY")
    if ready <= 0:
        raise ValueError("invalid boot timestamp")
    result = {"boot": ready}
    last = ready
    for j in spec["jobs"]:
        n = j["name"]
        begin = expect("BEGIN " + n)
        end = expect("END " + n)
        passed = expect("PASS " + n)
        if not last <= begin < end <= passed:
            raise ValueError("non-monotonic or buffered serial: " + n)
        # In x86 Quick a job launches a process and then checks its output.
        # Three markers arriving within 100 us indicate buffered host delivery.
        if spec.get("arch") == "x86_64" and passed - begin < 0.1:
            raise ValueError("unresolved x86 serial timing: " + n)
        result[n] = round(end - begin, 4)
        last = passed
    if expect("DONE") < last or next(queue, None):
        raise ValueError("unexpected completion")
    return result


def validate_cpu(spec, event_cpu_ms):
    """Per-job host process CPU time (GetProcessTimes / Job accounting), resistant to preemption."""
    if not event_cpu_ms:
        return {}
    queue = iter(event_cpu_ms)

    def expect(tag):
        line, t = next(queue, ("missing", None))
        if line != "FYBENCH " + tag:
            return None
        return t

    ready = expect("READY")
    if ready is None:
        return {}
    result = {"boot": round(max(0.0, ready), 4)}
    for j in spec["jobs"]:
        n = j["name"]
        begin = expect("BEGIN " + n)
        end = expect("END " + n)
        passed = expect("PASS " + n)
        if begin is None or end is None or passed is None:
            return {}
        result[n] = round(max(0.0, end - begin), 4)
    return result
