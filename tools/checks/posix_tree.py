"""Linux process trees contained in their own session, and /proc CPU accounting."""
import os
import signal
import subprocess
import time
from pathlib import Path

_PROC = Path("/proc")
_CLK_TCK = os.sysconf("SC_CLK_TCK")
MAX_SNAPSHOT_ATTEMPTS = 5


def host_times():
    """Return cumulative (idle, total) host CPU ticks summed over all processors."""
    fields = (_PROC / "stat").read_text(encoding="utf-8").splitlines()[0].split()[1:]
    vals = [int(x) for x in fields[:8]]
    return vals[3] + vals[4], sum(vals)


def _proc_rows():
    for path in _PROC.glob("[0-9]*/stat"):
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except (FileNotFoundError, ProcessLookupError):
            continue
        head, _, tail = text.rpartition(")")
        yield int(path.parent.name), head.partition("(")[2], tail.split()


def _stat_fields(pid):
    text = (_PROC / str(pid) / "stat").read_text(encoding="utf-8", errors="replace")
    return text.rpartition(")")[2].split()


def process_times():
    """Return {(pid, create_time): (name, cpu_ticks)} for every process on the host."""
    return {
        (pid, int(stat[19])): (name, int(stat[11]) + int(stat[12])) for pid, name, stat in _proc_rows()
    }


def is_alive(pid):
    return any(row == pid and stat[0] not in "ZX" for row, _, stat in _proc_rows())


class SessionTree:
    """A command and its descendants; they stay members unless they call setsid themselves."""

    def __init__(self, cmd, cwd, env=None):
        self._peak_ticks = 0
        self._reaped_ticks = 0
        self._proc = subprocess.Popen(
            cmd,
            cwd=cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            encoding="utf-8",
            errors="replace",
            start_new_session=True,
        )
        self.pid = self.sid = self._proc.pid
        self.stdout, self.stderr = self._proc.stdout, self._proc.stderr

    def _reap_root_locked(self, flags):
        """Reap the root with wait4; caller holds _waitpid_lock so /proc and rusage never overlap."""
        if self._proc.returncode is not None:
            return self._proc.returncode
        try:
            pid, status, usage = os.wait4(self.pid, flags)
        except ChildProcessError:
            return self._proc.returncode
        if pid == 0:
            return None
        self._reaped_ticks += int((usage.ru_utime + usage.ru_stime) * _CLK_TCK)
        self._proc.returncode = os.waitstatus_to_exitcode(status)
        return self._proc.returncode

    def _reap_root(self, flags):
        with self._proc._waitpid_lock:
            return self._reap_root_locked(flags)

    def _session(self):
        return ((pid, stat) for pid, _, stat in _proc_rows() if int(stat[3]) == self.sid)

    def _scan_session(self, skip_root):
        rows = []
        for pid, stat in self._session():
            if stat[0] not in "ZX" and (not skip_root or pid != self.pid):
                rows.append((pid, int(stat[19]), sum(map(int, stat[11:15]))))
        return rows

    @staticmethod
    def _rows_still_live(rows):
        for pid, starttime, _ticks in rows:
            try:
                fields = _stat_fields(pid)
            except (FileNotFoundError, ProcessLookupError):
                return False
            if int(fields[19]) != starttime or fields[0] in "ZX":
                return False
        return True

    def cpu_ticks(self):
        """Live session CPU plus reaped root usage; /proc scans run outside _waitpid_lock."""
        for _attempt in range(MAX_SNAPSHOT_ATTEMPTS):
            with self._proc._waitpid_lock:
                self._reap_root_locked(os.WNOHANG)
                was_reaped = self._proc.returncode is not None
                reaped = self._reaped_ticks
            rows = self._scan_session(was_reaped)
            if not self._rows_still_live(rows):
                continue
            with self._proc._waitpid_lock:
                if not was_reaped and self._proc.returncode is not None:
                    continue
                self._peak_ticks = max(self._peak_ticks, reaped + sum(row[2] for row in rows))
                return self._peak_ticks
        with self._proc._waitpid_lock:
            self._reap_root_locked(os.WNOHANG)
            if self._proc.returncode is not None:
                self._peak_ticks = max(self._peak_ticks, self._reaped_ticks)
            return self._peak_ticks

    def pids(self):
        return frozenset(pid for pid, stat in self._session() if stat[0] not in "ZX")

    def root_exit_code(self, timeout_s):
        """Wait up to timeout_s for the root process; None while it is still running."""
        deadline = time.monotonic() + max(0.0, timeout_s)
        while True:
            code = self._reap_root(os.WNOHANG)
            remaining = deadline - time.monotonic()
            if code is not None or remaining <= 0:
                return code
            time.sleep(min(0.01, remaining))

    def terminate(self, deadline):
        """Kill until the session is empty, so members forked meanwhile are caught too.

        The deadline limits only the proof of death: SIGKILL is sent even if it has already passed.
        """
        while members := self.pids():
            for pid in members:
                try:
                    os.kill(pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    continue  # Gone, or still listed below and reported as a survivor.
            if time.monotonic() >= deadline and (survivors := self.pids()):
                raise RuntimeError(f"cannot prove process tree {self.pid} dead: {sorted(survivors)} remain")
            time.sleep(0.005)
        end = max(deadline, time.monotonic() + 0.1)
        while self._reap_root(os.WNOHANG) is None:
            if time.monotonic() >= end:
                raise RuntimeError(f"cannot reap root process {self.pid} of session {self.pid}")
            time.sleep(0.005)

    def close(self):
        """Reap the root if already dead and close only pipes still owned by this tree."""
        try:
            self._reap_root(os.WNOHANG)
        finally:
            for stream in (self.stdout, self.stderr):
                if stream is not None:
                    stream.close()
