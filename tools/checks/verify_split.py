"""Verification timings and the opt-in compile / run / doctest schedule."""
from concurrent.futures import ThreadPoolExecutor
import glob
import json
import os
import re
import sys
import tempfile
import time
import tomllib
from dataclasses import asdict, dataclass
from datetime import datetime, timezone
from pathlib import Path
from urllib.parse import unquote

import job_monitor
from job_monitor import EXEC_TIMEOUT_EXIT

WORKSPACE_TEST = ["cargo", "test", "--locked", "--workspace"]
COMPILE = [*WORKSPACE_TEST, "--no-run", "--message-format=json-render-diagnostics"]
DOC = [*WORKSPACE_TEST, "--doc"]
SUMMARY = re.compile(
    r"^test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored(?:;|$)", re.MULTILINE
)
COUNT_FIELDS = ("passed", "failed", "ignored")


def resolve_target_dir(root, env):
    """Resolve Cargo target dir from CARGO_TARGET_DIR, .cargo/config.toml, or default."""
    if env.get("CARGO_TARGET_DIR"):
        return Path(env["CARGO_TARGET_DIR"]).resolve()
    config = root / ".cargo/config.toml"
    if config.is_file():
        data = tomllib.loads(config.read_text(encoding="utf-8"))
        configured = data.get("build", {}).get("target-dir")
        if isinstance(configured, str) and configured:
            path = Path(configured)
            return (path if path.is_absolute() else root / path).resolve()
    return (root / "target").resolve()


def run_check_files(root, env, folder, pattern, timeout, log):
    """Run isolated discovery per top-level file, reporting in stable filename order."""
    suite = root / folder
    files = sorted(suite.glob(pattern))
    # Keep unittest's recursive discovery and package load_tests hooks intact.
    if not files or any(suite.glob("*/__init__.py")):
        return None
    label = f"unittest {folder}"
    print(f"==> {label}: {len(files)} files, up to 4 workers", flush=True)
    utc, started = utc_now(), time.monotonic()

    def execute(path):
        cmd = [sys.executable, "-B", "-m", "unittest", "discover", "-s", folder,
               "-p", glob.escape(path.name)]
        try:
            with tempfile.TemporaryDirectory(dir=env["TMPDIR"], prefix="verify-") as tmp:
                child = dict(env, TEMP=tmp, TMP=tmp, TMPDIR=tmp)
                remaining = timeout - (time.monotonic() - started)
                if remaining <= 0:
                    return job_monitor.TreeResult(EXEC_TIMEOUT_EXIT, "", "", timed_out=True)
                return job_monitor.run_tree(cmd, root, child, remaining)
        except OSError as exc:
            return job_monitor.TreeResult(1, "", str(exc))

    code = 0
    with ThreadPoolExecutor(max_workers=4) as pool:
        for path, result in zip(files, pool.map(execute, files)):
            print(f"==> {path.name}", flush=True)
            if result.stdout.strip():
                print(result.stdout.strip())
            if result.stderr.strip():
                print(result.stderr.strip(), file=sys.stderr)
            if result.timed_out:
                print(f"FAIL {path.name} (suite timed out after {timeout:g}s)", file=sys.stderr)
                code = EXEC_TIMEOUT_EXIT
            elif result.returncode:
                print(f"FAIL {path.name} (exit {result.returncode})", file=sys.stderr)
                code = code or 1
    log.emit(label, utc, 0, time.monotonic() - started, code, files=len(files))
    return code


def utc_now():
    return datetime.now(timezone.utc).isoformat()


class TimingLog:
    def __init__(self, path=None):
        self.path = path
        if path:
            path.parent.mkdir(parents=True, exist_ok=True)

    def emit(self, step, start_utc, queue_wait_s, exec_s, exit_code, *,
             end_utc=None, event="step", **details):
        record = dict(
            event=event, step=step, start_utc=start_utc, end_utc=end_utc or utc_now(),
            queue_wait_s=round(queue_wait_s, 6), exec_s=round(exec_s, 6), exit_code=exit_code, **details,
        )
        line = json.dumps(record)
        print(f"TIMING {line}", flush=True)
        if self.path:
            with self.path.open("a", encoding="utf-8", newline="\n") as stream:
                stream.write(line + "\n")


@dataclass(frozen=True)
class TestBinary:
    package_id: str
    package_name: str
    target_name: str
    target_kind: list[str]
    manifest_dir: str
    executable: str


def _package_name(package_id, fallback):
    # Cargo URL IDs can omit the name when it matches the last path component.
    url, sep, fragment = package_id.partition("#")
    if sep and fragment[:1].isdigit() and "@" not in fragment:
        return unquote(url.partition("?")[0].rstrip("/").split("/")[-1]) or fallback
    name = fragment if sep else package_id.partition(" ")[0]
    return name.partition("@")[0].partition(":")[0] or fallback


def _cargo_artifacts(stdout):
    """Scan to the end even on corrupt input so later diagnostics remain visible."""
    artifacts = []
    finished = False
    error = None
    for number, line in enumerate(stdout.split("\n"), 1):
        if not line.strip():
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            print(line, file=sys.stderr)
            error = error or f"malformed Cargo JSON on line {number}"
            continue
        if not isinstance(msg, dict):
            error = error or f"expected a Cargo JSON object on line {number}"
            continue
        if finished:
            error = error or f"unexpected output after build-finished on line {number}"
        reason = msg.get("reason")
        if reason == "compiler-message":
            message = msg.get("message")
            rendered = message.get("rendered") if isinstance(message, dict) else None
            if isinstance(rendered, str) and rendered:
                print(rendered.rstrip(), file=sys.stderr)
        elif reason == "build-finished":
            finished = True
            if msg.get("success") is not True:
                error = error or "Cargo build-finished did not report success"
        elif reason == "compiler-artifact":
            artifacts.append(msg)
    if error or not finished:
        raise ValueError(error or "missing Cargo build-finished")
    return artifacts


def parse_manifest(stdout, root):
    binaries = {}
    for msg in _cargo_artifacts(stdout):
        profile = msg.get("profile")
        if not isinstance(profile, dict) or profile.get("test") is not True:
            continue
        exe = msg.get("executable")
        if not isinstance(exe, str) or not exe.strip() or exe in binaries:
            continue
        target = msg.get("target") or {}
        if not isinstance(target, dict):
            raise ValueError("invalid Cargo test target")
        name = target.get("name", "")
        package_id = msg.get("package_id") or ""
        manifest = msg.get("manifest_path") or ""
        if not all(isinstance(value, str) for value in (package_id, name, manifest)):
            raise ValueError("invalid Cargo test artifact metadata")
        directory = Path(manifest).parent if manifest else root
        binaries[exe] = TestBinary(
            package_id, _package_name(package_id, name), name, target.get("kind", []), str(directory), exe
        )
    return list(binaries.values())


def _library_path(env, target_dir, executable):
    key = "DYLD_FALLBACK_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
    if os.name == "nt":
        key = "PATH"
    debug = target_dir / "debug"
    paths = [str(debug / "deps"), str(debug)]
    if parent := os.path.dirname(executable):
        paths.append(parent)
    if env.get(key):
        paths.extend(env[key].split(os.pathsep))
    ordered = {}
    for path in paths:
        ordered.setdefault(os.path.normcase(path), path)
    env[key] = os.pathsep.join(ordered.values())


def _sum_counts(results):
    totals = dict.fromkeys(COUNT_FIELDS, 0)
    for counts in results:
        for key in COUNT_FIELDS:
            if counts[key] is None:
                return dict.fromkeys(COUNT_FIELDS)
            totals[key] += counts[key]
    return totals


def _test_counts(stdout):
    summaries = SUMMARY.findall(stdout)
    if not summaries or len(summaries) != len(re.findall(r"^test result:", stdout, re.MULTILINE)):
        raise ValueError("missing or unparseable test summary")
    return _sum_counts(dict(zip(COUNT_FIELDS, map(int, values))) for values in summaries)


def checked_counts(stdout, code, label):
    try:
        counts = _test_counts(stdout)
    except ValueError as exc:
        if not code:
            print(f"FAIL {label}: {exc}", file=sys.stderr)
        return code or 1, dict.fromkeys(COUNT_FIELDS)
    if not code and (counts["failed"] or re.search(r"^test result: FAILED", stdout, re.MULTILINE)):
        print(f"FAIL {label}: test summary reports failure despite exit 0", file=sys.stderr)
        code = 1
    return code, counts


def _binary_result(binary, index, total, env, target_dir, deadline, log):
    child_env = dict(env, CARGO_MANIFEST_DIR=binary.manifest_dir)
    _library_path(child_env, target_dir, binary.executable)
    if binary.package_name:
        child_env["CARGO_PKG_NAME"] = binary.package_name
    utc, started = utc_now(), time.monotonic()
    timeout = deadline - started
    if timeout <= 0:
        return EXEC_TIMEOUT_EXIT, None
    try:
        tree = job_monitor.run_tree([binary.executable], binary.manifest_dir, child_env, timeout=timeout)
    except OSError as exc:
        tree = job_monitor.TreeResult(1, "", str(exc))
    elapsed = time.monotonic() - started
    end_utc = utc_now()
    timed_out = tree.timed_out or elapsed >= timeout
    code = EXEC_TIMEOUT_EXIT if timed_out else tree.returncode
    code, counts = checked_counts(tree.stdout, code, binary.executable)
    log.emit("test-run", utc, 0, elapsed, code, event="binary", index=index, total=total,
             target_name=binary.target_name, target_kind=binary.target_kind,
             executable=binary.executable, timed_out=timed_out, end_utc=end_utc, **counts)
    if tree.stdout.strip():
        print(tree.stdout.strip())
    if tree.stderr.strip():
        print(tree.stderr.strip(), file=sys.stderr)
    if code:
        print(f"FAIL {binary.executable} (exit {code})", file=sys.stderr)
    return (EXEC_TIMEOUT_EXIT if timed_out else int(code != 0)), counts


def _run_binaries(env, target_dir, binaries, budget, log):
    utc, started = utc_now(), time.monotonic()
    deadline = started + budget
    results, code = [], 0
    for index, binary in enumerate(binaries, 1):
        code, counts = _binary_result(binary, index, len(binaries), env, target_dir, deadline, log)
        if counts is not None:
            results.append(counts)
        if code:
            break
    elapsed = time.monotonic() - started
    if not code and time.monotonic() >= deadline:
        code = EXEC_TIMEOUT_EXIT
    log.emit("test-run", utc, 0, elapsed, code,
             end_utc=utc_now(), executed=len(results), total=len(binaries), **_sum_counts(results))
    return code, elapsed


def _cargo_phase(cmd, label, root, env, budget, log):
    print(f"==> {label}: {' '.join(cmd)}", flush=True)
    utc, started = utc_now(), time.monotonic()
    result = job_monitor.run_tree(cmd, root, env, timeout=budget)
    elapsed = time.monotonic() - started
    end_utc = utc_now()
    if result.stderr.strip():
        print(result.stderr.strip(), file=sys.stderr)
    if result.timed_out or elapsed >= budget:
        code = EXEC_TIMEOUT_EXIT
    else:
        code = int(result.returncode != 0)
    binaries, details = [], {}
    if label == "test-compile":
        try:
            binaries = parse_manifest(result.stdout, root)
        except ValueError as exc:
            if not code:
                print(f"FAIL test-compile: {exc}", file=sys.stderr)
                code = 1
        if not code and not binaries:
            print("FAIL test-compile: empty workspace test manifest", file=sys.stderr)
            code = 1
        details = dict(binary_count=len(binaries), manifest=[asdict(b) for b in binaries])
    else:
        code, details = checked_counts(result.stdout, code, label)
        if result.stdout.strip():
            print(result.stdout.strip())
    log.emit(label, utc, 0, elapsed, code, end_utc=end_utc, **details)
    if code:
        print(f"FAIL {label} (exit {code})", file=sys.stderr)
    return code, elapsed, binaries


def run_split(root, env, timeout, log):
    """Run compile, test binaries, and doctests sequentially within one time budget."""
    if timeout <= 0:
        log.emit("test-compile", utc_now(), 0, 0, EXEC_TIMEOUT_EXIT, binary_count=0, manifest=[])
        return EXEC_TIMEOUT_EXIT
    target_dir = resolve_target_dir(root, env)
    code, elapsed, binaries = _cargo_phase(COMPILE, "test-compile", root, env, timeout, log)
    remaining = timeout - elapsed
    if code or remaining <= 0:
        return code or EXEC_TIMEOUT_EXIT
    code, elapsed = _run_binaries(env, target_dir, binaries, remaining, log)
    remaining -= elapsed
    if code or remaining <= 0:
        return code or EXEC_TIMEOUT_EXIT
    code, elapsed, _ = _cargo_phase(DOC, "test-doc", root, env, remaining, log)
    remaining -= elapsed
    return code or (EXEC_TIMEOUT_EXIT if remaining <= 0 else 0)
