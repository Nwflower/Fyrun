"""Alpine staging, containment guards, serial/stderr parsers, and ProcessTree runner."""
from dataclasses import dataclass
import hashlib
import json
import math
import os
from pathlib import Path
import re
import sys
import threading
import time

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
ORACLE_ROOT = (REPO_ROOT / ".debug" / "oracle").resolve()
CHECKS_DIR = REPO_ROOT / "tools" / "checks"
for _p in (str(HERE), str(CHECKS_DIR)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

from schema import ALPINE_RESULT, FIDELITY_POLICIES  # noqa: E402
from pcore_affinity import inherited_affinity, query_process_cycles  # noqa: E402

ALPINE_RELEASE = "6.12.115-0-virt"
ALPINE_IMAGE_SHA256 = "ee66670649107e2efe319a436c9b9caf84b093d471f73577d54292e5c081b80b"
ALPINE_INITRD_SHA256 = "0f7da92ca19e6b87b8f0a250e3ce84cc8335c16b2369b18d96f68cc486d638b8"
ALPINE_DIGEST = "bb9f8df61474d25e71fa00722318cd387396ca1736605e1248821cc0de3d3af8"
ALPINE_CMDLINE = "console=ttyAMA0 loglevel=3 rdinit=/bin/sh -- /bench.sh"
REQ_INT_FIELDS = (
    "guest_insns", "native_retired", "slow_exits", "fast_tlb_hits", "fast_tlb_misses",
    "chained_transitions", "compiled_blocks", "tlb_invalidations", "cache_flushes",
    "arena_resets",
)
OPT_INT_FIELDS = (
    "native_entries", "emitted_code_bytes", "host_cycles", "smp_guarded_entries",
)
OPT_FLOAT_FIELDS = ("compile_ms", "total_ms")
_SAFE_TAG_RE = re.compile(r"^[A-Za-z0-9._-]+$")
_UNSAFE_SLUG_RE = re.compile(r"[^A-Za-z0-9._-]+")
_REIMS_SUMMARY_RE = re.compile(
    r"^\[fyrun\] ARM64 cpus=\d+ engine=(\S+) (\S+) PL011=\d+ "
    r"matched=(?:true|false) stop=(\S+)$"
)
_FORBIDDEN_STOP_RE = re.compile(r"\bstop=(?:timeout|expect|window|error)\b")
ALPINE_PHASE_SCRIPT = r"""set -e
trap 'rc=$?; printf "\nMARK_%s %s\n" FAIL "$rc"; /bin/busybox poweroff -f' EXIT
set -o pipefail
release=$(/bin/busybox uname -r)
printf '\nMARK_%s %s\n' BOOT "$release"
/bin/busybox --install -s /bin
export PATH=/bin
mkdir -p /dev /proc /tmp
mount -t proc proc /proc
mount -t devtmpfs devtmpfs /dev || grep -q ' /dev devtmpfs ' /proc/mounts
cores=$(grep -c '^processor' /proc/cpuinfo)
printf 'MARK_%s %s\n' INIT "$cores"
i=0
while [ "$i" -lt 120 ]; do
    (exec /bin/true)
    i=$((i+1))
done
printf 'MARK_%s %s\n' FORK_EXEC "$i"
sum=$(seq 1 10000 | awk '{s+=$1} END {print s}')
test "$sum" = 50005000
printf 'MARK_%s %s\n' AWK "$sum"
line=$(dd if=/dev/zero bs=1048576 count=4 | gzip -c | gunzip -c | sha256sum)
test "$line" = '@DIGEST@  -'
printf 'MARK_%s %s\n' PIPELINE "$line"
printf 'MARK_%s %s %s %s\n' DONE "$i" "$sum" "$line"
trap - EXIT
exec /bin/busybox poweroff -f
"""


@dataclass(frozen=True)
class RunCapture:
    engine: str
    cmd: list[str]
    returncode: int
    elapsed_ms: float
    serial_events: list[tuple[str, float]]
    stderr_text: str
    timed_out: bool = False
    host_cycles: int | None = None


def load_qemu_anchor(path, policy, specs):
    """R3 stores one reference time per (workload, cores), separate from the A/B medians."""
    report = json.loads(Path(path).read_text(encoding="utf-8-sig"))
    if (not isinstance(report, dict) or report.get("suite") != "phase-r3-ab"
            or type(report.get("schema_version")) is not int or report["schema_version"] != 1):
        raise ValueError("expected an R3 phase-r3-ab v1 QEMU anchor")
    if report.get("pauth_policy") != policy:
        raise ValueError("QEMU anchor pauth_policy mismatch")
    version = report.get("qemu_version")
    if version is not None and (not isinstance(version, str) or not re.search(r"\b11\.1\.90\b", version)):
        raise ValueError("expected QEMU 11.1.90")
    if report.get("qemu_accel", "tcg") != "tcg":
        raise ValueError("expected QEMU TCG")
    rows = report.get("workloads")
    if not isinstance(rows, list):
        raise ValueError("missing QEMU anchor workloads")
    anchors = {}
    for row in rows:
        if not isinstance(row, dict):
            raise ValueError("invalid QEMU anchor row")
        name, cores = row.get("workload"), row.get("cores")
        if not isinstance(name, str) or type(cores) is not int or cores < 1:
            raise ValueError("invalid QEMU anchor workload or cores")
        key = name, cores
        if key in anchors:
            raise ValueError(f"duplicate QEMU anchor for {key}")
        anchors[key] = row.get("qemu_anchor_ms")
    for spec in specs:
        ms = anchors.get((spec.name, spec.cores))
        if type(ms) not in (int, float) or not 0 < ms < math.inf:
            raise ValueError(f"missing or invalid QEMU anchor for {spec.name} ({spec.cores} cores)")
    return anchors, version


def probe_qemu_version(binary):
    from job_monitor import run_tree

    result = run_tree([str(binary), "--version"], Path.cwd(), timeout=10)
    if result.timed_out or result.returncode or not result.stdout.strip():
        raise RuntimeError(f"failed QEMU version probe: {result.stderr}")
    return result.stdout.splitlines()[0]


def sanitize_slug(name):
    """Sanitize any workload/label into a Windows- and POSIX-safe filename component."""
    cleaned = _UNSAFE_SLUG_RE.sub("_", str(name)).strip("._")
    if not cleaned:
        raise ValueError(f"cannot derive safe filename slug from {name!r}")
    return cleaned


def validate_tag(tag):
    """Reject path separators, traversal, colons, or blank tags."""
    if not isinstance(tag, str) or not tag or ".." in tag or not _SAFE_TAG_RE.match(tag):
        raise ValueError(f"invalid --tag {tag!r}: only [A-Za-z0-9._-] without '..' allowed")
    return tag


def validate_oracle_dir(path, oracle_root=ORACLE_ROOT):
    """Enforce that path resolves strictly inside <repo>/.debug/oracle/ (no traversal)."""
    raw = Path(path)
    if ".." in raw.parts:
        raise ValueError(f"path traversal forbidden in output path: {path}")
    root = Path(oracle_root).resolve()
    resolved = raw.resolve()
    try:
        resolved.relative_to(root)
    except ValueError as exc:
        raise ValueError(f"output path {resolved} must stay inside {root}") from exc
    return resolved


def nonneg_opt(val):
    if val is None:
        return None
    f = float(val)
    if not math.isfinite(f) or f < 0.0:
        raise ValueError(f"expected finite non-negative float, got {val!r}")
    return f


def parse_baremetal_checksum(serial_events, expected_hex):
    """Require exact bare-metal PL011 output including trailing newline."""
    raw = "".join(line for line, _ in serial_events).replace("\r\n", "\n")
    want = f"SUM={expected_hex}\nDONE\n"
    if raw != want:
        raise ValueError(f"bare-metal checksum mismatch: got {raw!r}, want {want!r}")
    return expected_hex


def parse_alpine_phases(serial_events, cores, total_ms, compile_ms=None):
    """Parse 6-phase (or 3-marker E007) Alpine timestamps; never fabricate compile_ms."""
    marks = {}
    for raw_line, ts_ms in serial_events:
        line = raw_line.rstrip("\r\n")
        if not line.startswith("MARK_"):
            continue
        tag, _, payload = line.partition(" ")
        if tag == "MARK_FAIL":
            raise ValueError(f"Alpine guest failed: {line}")
        if tag in marks:
            raise ValueError(f"duplicate Alpine marker: {tag}")
        marks[tag] = (payload, float(ts_ms))
    if "MARK_BOOT" not in marks or "MARK_DONE" not in marks:
        raise ValueError(f"incomplete Alpine markers: {sorted(marks)}")
    if marks["MARK_BOOT"][0] != ALPINE_RELEASE:
        raise ValueError(f"unexpected kernel release: {marks['MARK_BOOT'][0]!r}")
    if marks["MARK_DONE"][0] != ALPINE_RESULT:
        raise ValueError(f"Alpine userland checksum mismatch: {marks['MARK_DONE'][0]!r}")
    boot_t, done_t = marks["MARK_BOOT"][1], marks["MARK_DONE"][1]
    if not (0.0 <= boot_t <= done_t <= total_ms):
        raise ValueError(f"non-monotonic timestamps: boot={boot_t} done={done_t} total={total_ms}")
    comp = nonneg_opt(compile_ms)
    steady = None if comp is None else max(0.0, float(total_ms) - min(comp, float(total_ms)))
    if comp is not None:
        comp = min(comp, float(total_ms))
    phases = {
        "compile_ms": comp, "steady_state_ms": steady, "boot_ms": boot_t,
        "init_ms": None, "fork_exec_ms": None, "awk_ms": None,
        "pipeline_ms": None, "poweroff_ms": max(0.0, float(total_ms) - done_t),
    }
    if "MARK_INIT" in marks:
        if marks["MARK_INIT"][0] != str(cores):
            raise ValueError(f"expected {cores} cores, got {marks['MARK_INIT'][0]!r}")
        for req, want_val in (("MARK_FORK_EXEC", "120"), ("MARK_AWK", "50005000"),
                              ("MARK_PIPELINE", f"{ALPINE_DIGEST}  -")):
            if req not in marks or marks[req][0] != want_val:
                raise ValueError(f"invalid or missing {req}: {marks.get(req)}")
        init_t, fe_t = marks["MARK_INIT"][1], marks["MARK_FORK_EXEC"][1]
        awk_t, pipe_t = marks["MARK_AWK"][1], marks["MARK_PIPELINE"][1]
        if not (boot_t <= init_t <= fe_t <= awk_t <= pipe_t <= done_t):
            raise ValueError("non-monotonic 6-phase Alpine marker timestamps")
        phases.update(init_ms=init_t - boot_t, fork_exec_ms=fe_t - init_t,
                      awk_ms=awk_t - fe_t, pipeline_ms=pipe_t - awk_t)
    elif "MARK_BEGIN" in marks:
        if marks["MARK_BEGIN"][0] != str(cores):
            raise ValueError(f"expected {cores} cores, got {marks['MARK_BEGIN'][0]!r}")
        begin_t = marks["MARK_BEGIN"][1]
        if not (boot_t <= begin_t <= done_t):
            raise ValueError("non-monotonic 3-marker Alpine timestamps")
        phases["init_ms"] = begin_t - boot_t
    else:
        raise ValueError("missing MARK_INIT or MARK_BEGIN marker")
    return phases


def parse_reims_stderr(stderr_text):
    """Strictly verify single PSCI SystemOff stop=guest line and parse optional jit_stats."""
    lines = [ln.strip() for ln in stderr_text.splitlines()]
    summaries = []
    for ln in lines:
        if _FORBIDDEN_STOP_RE.search(ln):
            raise ValueError(f"fyrun reported abnormal stop line: {ln!r}")
        m = _REIMS_SUMMARY_RE.match(ln)
        if m:
            summaries.append(m.groups())
    if len(summaries) != 1:
        raise ValueError(f"expected exactly 1 fyrun summary line, found {len(summaries)}")
    engine, reason, stop = summaries[0]
    if (engine, reason, stop) != ("jit", "SystemOff", "guest"):
        raise ValueError(f"unexpected fyrun exit: engine={engine} reason={reason} stop={stop}")
    counters = None
    for ln in lines:
        if not ln.startswith("[fyrun] jit_stats "):
            continue
        parsed = {k: None for k in OPT_INT_FIELDS + OPT_FLOAT_FIELDS}
        kv_count = 0
        for tok in ln.split()[2:]:
            if "=" not in tok:
                continue
            kv_count += 1
            key, val = tok.split("=", 1)
            if key in REQ_INT_FIELDS or key in OPT_INT_FIELDS:
                iv = int(val)
                if iv < 0:
                    raise ValueError(f"negative jit_stats counter {key}={iv}")
                parsed[key] = iv
            elif key in OPT_FLOAT_FIELDS:
                fv = float(val)
                if not math.isfinite(fv) or fv < 0.0:
                    raise ValueError(f"invalid jit_stats float {key}={val!r}")
                parsed[key] = fv
        if kv_count == 0:
            counters = None
            continue
        missing = [k for k in REQ_INT_FIELDS if k not in parsed]
        if missing:
            raise ValueError(f"incomplete jit_stats line missing {missing}")
        counters = parsed
    return counters


def _append_cpio(buf, name, data):
    while len(buf) % 4:
        buf.append(0)
    fields = (1, 0o100755, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(name) + 1, 0)
    buf.extend(b"070701" + "".join(f"{v:08x}" for v in fields).encode("ascii"))
    buf.extend(name.encode("ascii") + b"\0")
    while len(buf) % 4:
        buf.append(0)
    buf.extend(data)
    while len(buf) % 4:
        buf.append(0)


def _atomic_write_bytes(dest, data):
    tmp = dest.with_name(f".{dest.name}.{os.getpid()}.tmp")
    try:
        tmp.write_bytes(data)
        os.replace(tmp, dest)
    except BaseException:
        if tmp.exists():
            tmp.unlink()
        raise


def stage_alpine(source_dir, stage_dir, oracle_root=ORACLE_ROOT):
    """Read once, verify SHA-256 on exact bytes BEFORE writing, and replace atomically."""
    safe_stage = validate_oracle_dir(stage_dir, oracle_root=oracle_root)
    src_img = Path(source_dir) / "Image"
    src_initrd = Path(source_dir) / "initramfs-virt"
    if not src_img.is_file() or not src_initrd.is_file():
        raise FileNotFoundError(f"missing Alpine Image or initramfs-virt in {source_dir}")
    img_bytes = src_img.read_bytes()
    initrd_bytes = src_initrd.read_bytes()
    img_hash = hashlib.sha256(img_bytes).hexdigest()
    initrd_hash = hashlib.sha256(initrd_bytes).hexdigest()
    if img_hash != ALPINE_IMAGE_SHA256 or initrd_hash != ALPINE_INITRD_SHA256:
        raise ValueError("Alpine 6.12 SHA-256 mismatch against pinned arm64-linux-boot-v1 hashes")
    buf = bytearray(initrd_bytes)
    script = ALPINE_PHASE_SCRIPT.replace("@DIGEST@", ALPINE_DIGEST).encode("utf-8")
    _append_cpio(buf, "bench.sh", script)
    _append_cpio(buf, "TRAILER!!!", b"")
    safe_stage.mkdir(parents=True, exist_ok=True)
    image, initrd = safe_stage / "Image", safe_stage / "initramfs-virt"
    _atomic_write_bytes(image, img_bytes)
    _atomic_write_bytes(initrd, bytes(buf))
    return image, initrd


def resolve_kernel(spec, engine, baremetal_dir, alpine_assets, dry_run=False):
    """Resolve engine-specific kernel image (separate RAM bases for Reims vs QEMU)."""
    if spec.is_linux:
        if dry_run:
            return Path("<alpine>/Image"), Path("<alpine>/initramfs-virt")
        return alpine_assets[0], alpine_assets[1]
    suffix = "Reims" if engine == "reims" else "Qemu"
    stem = f"{sanitize_slug(spec.kind)}_{sanitize_slug(spec.variant)}-{suffix}.img"
    if dry_run:
        return Path(f"<baremetal>/{stem}"), None
    if baremetal_dir is None:
        raise ValueError(f"--baremetal-dir required for bare-metal workload {spec.name}")
    img = Path(baremetal_dir).resolve() / stem
    if not img.is_file():
        raise FileNotFoundError(f"missing {suffix} bare-metal image for {spec.name}: {img}")
    return img, None


def build_command(engine, binary, policy, spec, kernel_path, initrd_path=None, serial_log=None):
    reims_pauth, qemu_cpu = FIDELITY_POLICIES[policy]
    if Path(binary).is_file():
        binary = Path(binary).resolve()
    if engine == "reims":
        cmd = [
            str(binary), "arm64", "--engine", "jit", "--pauth", reims_pauth,
            "--memory-mib", "256", "--cpus", str(spec.cores),
            "--budget", "100000000000", "--kernel", str(kernel_path),
        ]
        if spec.is_linux:
            cmd.extend(["--realtime", "--cmdline", ALPINE_CMDLINE, "--initrd", str(initrd_path)])
        return cmd
    cmd = [
        str(binary), "-M", "virt", "-cpu", qemu_cpu, "-accel", "tcg,thread=multi",
        "-m", "256M", "-smp", str(spec.cores), "-display", "none", "-monitor", "none",
        "-serial", f"file:{serial_log}", "-kernel", str(kernel_path),
    ]
    if spec.is_linux:
        cmd.extend(["-append", ALPINE_CMDLINE, "-initrd", str(initrd_path)])
    return cmd


class LiveExecutor:
    """Zero-zombie RAII executor backed by tools/checks/job_monitor.ProcessTree."""

    def __init__(self, work_dir, timeout_s=180.0, tree_factory=None, affinity=("auto", None)):
        self.work_dir = Path(work_dir)
        self.timeout_s = float(timeout_s)
        self._tree_factory = tree_factory
        self.affinity_mode, self.affinity_mask = affinity

    def _spawn_tree(self, cmd):
        if self._tree_factory is not None:
            return self._tree_factory(cmd, self.work_dir)
        from job_monitor import ProcessTree

        return ProcessTree(cmd, self.work_dir)

    def run(self, engine, cmd, serial_log=None):
        self.work_dir.mkdir(parents=True, exist_ok=True)
        # Establish placement before timing or spawning, including for very short-lived guests.
        with inherited_affinity(self.affinity_mask):
            return self._run_inherited(engine, cmd, serial_log)

    def _run_inherited(self, engine, cmd, serial_log):
        events, stderr_chunks, thread_errors = [], [], []
        t0 = time.perf_counter()
        deadline = time.monotonic() + self.timeout_s
        if engine == "qemu" and serial_log is not None:
            Path(serial_log).write_bytes(b"")
        with self._spawn_tree(cmd) as tree:
            out_stream, err_stream = tree.detach_streams()
            stop_poll = threading.Event()

            def _guarded(fn):
                def _wrap():
                    try:
                        fn()
                    except BaseException as exc:
                        thread_errors.append(exc)
                return _wrap

            def drain_err():
                with err_stream:
                    stderr_chunks.append(err_stream.read())

            def drain_stdout():
                with out_stream:
                    for line in out_stream:
                        if engine == "reims":
                            events.append((line, (time.perf_counter() - t0) * 1000.0))

            def poll_qemu():
                pos, pending = 0, ""
                while not stop_poll.is_set():
                    if serial_log and Path(serial_log).exists():
                        data = Path(serial_log).read_bytes()
                        if len(data) > pos:
                            pending += data[pos:].decode("utf-8", errors="replace")
                            pos = len(data)
                            while "\n" in pending:
                                ln, pending = pending.split("\n", 1)
                                events.append((ln + "\n", (time.perf_counter() - t0) * 1000.0))
                    stop_poll.wait(0.002)
                if serial_log and Path(serial_log).exists():
                    tail = Path(serial_log).read_bytes()[pos:].decode("utf-8", errors="replace")
                    ts = (time.perf_counter() - t0) * 1000.0
                    for ln in (pending + tail).splitlines(keepends=True):
                        events.append((ln, ts))

            threads = [
                threading.Thread(target=_guarded(drain_err), daemon=True),
                threading.Thread(target=_guarded(drain_stdout), daemon=True),
            ]
            if engine == "qemu":
                threads.append(threading.Thread(target=_guarded(poll_qemu), daemon=True))
            started = []
            try:
                for th in threads:
                    th.start()
                    started.append(th)
                code = tree.wait(deadline)
            finally:
                try:
                    tree.kill()
                finally:
                    stop_poll.set()
                    for th in started:
                        th.join(5.0)
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            if any(th.is_alive() for th in started):
                raise RuntimeError("LiveExecutor reader/poll thread failed to stop cleanly")
            if thread_errors:
                err = thread_errors[0]
                raise RuntimeError(f"LiveExecutor I/O thread failed: {err}") from err
            # JobTree still owns the process handle here, preventing PID reuse after exit.
            cycles = query_process_cycles(tree.pid) if engine == "reims" and hasattr(tree, "pid") else None
        return RunCapture(
            engine, list(cmd), 124 if code is None else int(code),
            elapsed_ms, events, "".join(stderr_chunks), code is None, cycles,
        )
