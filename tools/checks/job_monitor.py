"""Contained process trees and net-background CPU sampling.

`run_tree` runs a command with all of its descendants contained and leaves none of them running.
`CpuSampler` splits host CPU into the contained tree and everything else.
"""
import math
import os
import threading
import time
from contextlib import nullcontext
from dataclasses import dataclass

if os.name == "nt":
    from win_job import JobTree as _PlatformTree, host_times, is_alive, process_times
else:
    from posix_tree import SessionTree as _PlatformTree, host_times, is_alive, process_times

__all__ = [
    "BackgroundMonitor", "CpuSampler", "ProcessTree", "TreeResult", "is_alive", "run_tree",
    "validate_max_bg_cpu",
]

EXEC_TIMEOUT_EXIT = 124
CONTAMINATION_CPU_PCT = 15.0
TOP_PROCESS_COUNT = 5
MIN_SAMPLE_WINDOW_S = 0.1  # Host CPU counters advance in 15.6 ms steps on Windows.
WAIT_SLICE_S = 0.2
KILL_TIMEOUT_S = 30.0  # A killed process can need several seconds to exit on a saturated host.
DRAIN_TIMEOUT_S = 5.0
MONITOR_STOP_TIMEOUT_S = 10.0


def validate_max_bg_cpu(max_bg_cpu):
    if isinstance(max_bg_cpu, bool) or not isinstance(max_bg_cpu, (int, float)):
        raise ValueError("--max-bg-cpu must be a number")
    if not 0.0 < max_bg_cpu <= 50.0 or not math.isfinite(max_bg_cpu):
        raise ValueError("--max-bg-cpu must be finite and in (0, 50] percent")
    return float(max_bg_cpu)


class ProcessTree(_PlatformTree):
    """A command plus all descendants; leaving the context kills whatever is still running."""

    def __init__(self, cmd, cwd, env=None, cleanup_deadline=float("inf")):
        self._cleanup_deadline = cleanup_deadline
        self._kill_attempted = False
        super().__init__(cmd, cwd, env)

    def __enter__(self):
        return self

    def detach_streams(self):
        """Hand pipe ownership to a caller that closes them, leaving close() with none to block on."""
        out, err = self.stdout, self.stderr
        self.stdout = self.stderr = None
        return out, err

    def __exit__(self, *exc_info):
        try:
            self.kill()
        finally:
            self.close()

    def wait(self, deadline):
        """Return the root exit code, or None once the absolute monotonic deadline has passed.

        Waiting is sliced so that Ctrl+C is honoured on Windows.
        """
        while True:
            remaining = max(0.0, deadline - time.monotonic())
            code = self.root_exit_code(min(WAIT_SLICE_S, remaining))
            if code is not None or remaining <= WAIT_SLICE_S:
                return code

    def kill(self):
        """Terminate every member and prove it dead, or raise; later calls do nothing."""
        if not self._kill_attempted:
            self._kill_attempted = True
            self.terminate(min(self._cleanup_deadline, time.monotonic() + KILL_TIMEOUT_S))


class CpuSampler:
    """Interval sampler of host CPU, contained-tree CPU and the difference (net background)."""

    def __init__(self):
        self.tree = None  # Set once launched: the baseline precedes the tree, whose CPU starts at zero.
        self._prev = self._read()

    def _read(self):
        idle, total = host_times()
        child = self.tree.cpu_ticks() if self.tree else 0
        members = self.tree.pids() if self.tree else frozenset()
        return idle, total, child, members, process_times()

    def sample(self):
        """Return unrounded percentages: callers compare first and round only what they display."""
        idle0, total0, child0, members0, procs0 = self._prev
        self._prev = idle1, total1, child1, members1, procs1 = self._read()
        elapsed = total1 - total0
        if elapsed <= 0:
            raise RuntimeError("host CPU counters did not advance between samples")
        busy = min(100.0, max(0.0, 100.0 * (elapsed - (idle1 - idle0)) / elapsed))
        child = 100.0 * max(0, child1 - child0) / elapsed
        ours = members0 | members1
        usage = [
            (ticks - procs0.get(key, ("", 0))[1], key[0], name)
            for key, (name, ticks) in procs1.items()
            if key[0] not in ours
        ]
        return {
            "host_cpu_pct": busy,
            "child_tree_cpu_pct": child,
            "net_background_cpu_pct": max(0.0, busy - child),
            "top_processes": [
                {"name": name, "pid": pid, "cpu_pct": round(100.0 * ticks / elapsed, 2)}
                for ticks, pid, name in sorted(usage, reverse=True)[:TOP_PROCESS_COUNT]
                if ticks > 0
            ],
        }


class BackgroundMonitor:
    """Samples net background CPU without gaps, from construction until the context closes.

    Construct it before launching the tree and attach the tree afterwards, so that the first interval
    starts before the child does and even the shortest run lies inside a sample.
    """

    def __init__(self, interval_s, cleanup_deadline=float("inf"), max_bg_cpu=CONTAMINATION_CPU_PCT):
        self._max_bg_cpu = validate_max_bg_cpu(max_bg_cpu)
        self._interval = interval_s
        self._cleanup_deadline = cleanup_deadline
        self._interval_start = time.monotonic()
        self._sampler = CpuSampler()
        self._stop = threading.Event()
        self._error = None
        self._samples = []
        self._thread = threading.Thread(target=self._run, name="net-background-cpu", daemon=True)

    def attach(self, tree):
        self._sampler.tree = tree
        return self

    def _run(self):
        try:
            stopping = False
            while not stopping:
                stopping = self._stop.wait(self._interval)
                # The tail always counts; a very short one is stretched to a measurable window.
                time.sleep(max(0.0, self._interval_start + MIN_SAMPLE_WINDOW_S - time.monotonic()))
                self._interval_start = time.monotonic()
                self._samples.append(self._sampler.sample())
        except Exception as exc:
            self._error = exc

    def __enter__(self):
        self._thread.start()
        return self

    def __exit__(self, exc_type, exc, tb):
        self._stop.set()
        # At most half of the remaining cleanup time; never join past the absolute deadline.
        remaining = max(0.0, self._cleanup_deadline - time.monotonic())
        self._thread.join(min(MONITOR_STOP_TIMEOUT_S, remaining / 2))
        if exc_type is None and (self._error is not None or self._thread.is_alive()):
            state = "failed" if self._error is not None else "did not stop in time"
            raise RuntimeError(f"net-background CPU monitor {state}; run is unverified") from self._error

    def summary(self):
        """Summarize the run; without a single sample it counts as contaminated, never as clean."""
        peak = max(self._samples, key=lambda s: s["net_background_cpu_pct"], default=None)
        dirty = sum(s["net_background_cpu_pct"] > self._max_bg_cpu for s in self._samples)
        child_peak = max((s["child_tree_cpu_pct"] for s in self._samples), default=0.0)
        return {
            "samples": len(self._samples),
            "contaminated_samples": dirty,
            "contaminated": dirty > 0 or peak is None,
            "peak_net_background_cpu_pct": round(peak["net_background_cpu_pct"], 3) if peak else 0.0,
            "peak_child_tree_cpu_pct": round(child_peak, 3),
            "top_processes": peak["top_processes"] if dirty else [],
        }


class _PipeReader:
    def __init__(self, stream):
        self._stream = stream
        self._text = None
        self._thread = threading.Thread(target=self._drain, name="pipe-reader", daemon=True)
        self._thread.start()

    def _drain(self):
        with self._stream:
            self._text = self._stream.read()

    def finish(self, deadline):
        self._thread.join(max(0.0, deadline - time.monotonic()))
        if self._text is None:
            raise RuntimeError("child output pipe is unreadable or still held outside the process tree")
        return self._text


@dataclass(frozen=True)
class TreeResult:
    returncode: int
    stdout: str
    stderr: str
    timed_out: bool = False
    background: dict | None = None


def run_tree(
    cmd,
    cwd,
    env=None,
    timeout=600.0,
    monitor_interval_s=None,
    cleanup_deadline=float("inf"),
    exec_deadline=float("inf"),
    max_bg_cpu=CONTAMINATION_CPU_PCT,
):
    """Run cmd to completion or timeout (exit 124); no descendant outlives this call.

    Execution ends at the earlier of exec_deadline and timeout seconds from now, launch included.
    Killing and output draining must finish by cleanup_deadline, or this raises. Deadlines are
    absolute monotonic times.
    """
    exec_deadline = min(exec_deadline, time.monotonic() + timeout)
    monitor = None
    if monitor_interval_s:
        monitor = BackgroundMonitor(monitor_interval_s, cleanup_deadline, max_bg_cpu=max_bg_cpu)
    else:
        validate_max_bg_cpu(max_bg_cpu)
    with ProcessTree(cmd, cwd, env, cleanup_deadline) as tree:
        readers = [_PipeReader(stream) for stream in tree.detach_streams()]
        with monitor.attach(tree) if monitor else nullcontext():
            try:
                code = tree.wait(exec_deadline)
            finally:
                tree.kill()
        drain_deadline = min(cleanup_deadline, time.monotonic() + DRAIN_TIMEOUT_S)
        out, err = [reader.finish(drain_deadline) for reader in readers]
    timed_out = code is None
    background = monitor.summary() if monitor else None
    return TreeResult(EXEC_TIMEOUT_EXIT if timed_out else code, out, err, timed_out, background)
