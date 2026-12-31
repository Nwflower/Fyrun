"""Windows process trees that are born inside a kill-on-close Job Object.

The job is attached by CreateProcessW itself (PROC_THREAD_ATTRIBUTE_JOB_LIST), so there is no moment
at which this process could die and leave an unassigned child behind.
"""
import ctypes as ct
from ctypes import wintypes as wt
import msvcrt
import os
import subprocess
import time
from contextlib import ExitStack

kernel = ct.WinDLL("kernel32", use_last_error=True)


def _api(fn, result, *args):
    fn.restype, fn.argtypes = result, args
    return fn


def _require(value):
    if not value:
        raise ct.WinError(ct.get_last_error())
    return value


_wait = _api(kernel.WaitForSingleObject, wt.DWORD, wt.HANDLE, wt.DWORD)
_close = _api(kernel.CloseHandle, wt.BOOL, wt.HANDLE)

KILLED_EXIT = 124
_NTDLL = ct.WinDLL("ntdll")
_PV = ct.c_void_p
_ERROR_INVALID_PARAMETER = 87
_WAIT_TIMEOUT = 258
_SYNCHRONIZE = 0x100000
_QUERY_LIMITED_INFORMATION = 0x1000
_CREATE_UNICODE_ENVIRONMENT = 0x400
_EXTENDED_STARTUPINFO_PRESENT = 0x80000
_ATTRIBUTE_HANDLE_LIST = 0x20002
_ATTRIBUTE_JOB_LIST = 0x2000D
_LIMIT_ACTIVE_PROCESS = 0x8
_LIMIT_KILL_ON_JOB_CLOSE = 0x2000
_JOB_BASIC_ACCOUNTING = 1
_JOB_PROCESS_ID_LIST = 3
_JOB_EXTENDED_LIMITS = 9
_MAX_JOB_PIDS = 8192
_SYSTEM_PROCESS_INFORMATION = 5
_STATUS_INFO_LENGTH_MISMATCH = 0xC0000004


class _JobAccounting(ct.Structure):
    _fields_ = [
        ("user_kernel_then_period_times", ct.c_int64 * 4),
        ("faults_total_active_terminated", wt.DWORD * 4),
    ]


class _JobExtendedLimits(ct.Structure):
    _fields_ = [
        ("time_limits", ct.c_int64 * 2),
        ("limit_flags", wt.DWORD),
        ("working_set_limits", ct.c_size_t * 2),
        ("active_process_limit", wt.DWORD),
        ("affinity", ct.c_size_t),
        ("priority_and_scheduling", wt.DWORD * 2),
        ("io_counters", ct.c_uint64 * 6),
        ("memory_limits_and_peaks", ct.c_size_t * 4),
    ]


class _StartupInfoEx(ct.Structure):
    _fields_ = [
        ("size", wt.DWORD),
        ("reserved_desktop_title", _PV * 3),
        ("geometry_and_fill", wt.DWORD * 7),
        ("flags", wt.DWORD),
        ("show_window", wt.WORD),
        ("reserved2_size", wt.WORD),
        ("reserved2", _PV),
        ("std_handles", wt.HANDLE * 3),
        ("attributes", _PV),
    ]


class _ProcessInformation(ct.Structure):
    _fields_ = [
        ("process", wt.HANDLE),
        ("thread", wt.HANDLE),
        ("pid", wt.DWORD),
        ("thread_id", wt.DWORD),
    ]


class _SystemProcess(ct.Structure):
    """SYSTEM_PROCESS_INFORMATION prefix; covers processes that OpenProcess would deny."""

    _fields_ = [
        ("next_offset", wt.ULONG),
        ("thread_count", wt.ULONG),
        ("memory_and_cycles", ct.c_uint64 * 3),
        ("create_time", ct.c_int64),
        ("user_time", ct.c_int64),
        ("kernel_time", ct.c_int64),
        ("name_bytes", ct.c_uint16),
        ("name_capacity", ct.c_uint16),
        ("name_ptr", _PV),
        ("base_priority", wt.LONG),
        ("pid", ct.c_size_t),
    ]


_GetSystemTimes = _api(kernel.GetSystemTimes, wt.BOOL, _PV, _PV, _PV)
_CreateJobObjectW = _api(kernel.CreateJobObjectW, wt.HANDLE, _PV, wt.LPCWSTR)
_SetInformationJobObject = _api(
    kernel.SetInformationJobObject, wt.BOOL, wt.HANDLE, ct.c_int, _PV, wt.DWORD
)
_QueryInformationJobObject = _api(
    kernel.QueryInformationJobObject, wt.BOOL, wt.HANDLE, ct.c_int, _PV, wt.DWORD, _PV
)
_TerminateJobObject = _api(kernel.TerminateJobObject, wt.BOOL, wt.HANDLE, wt.UINT)
_IsProcessInJob = _api(kernel.IsProcessInJob, wt.BOOL, wt.HANDLE, wt.HANDLE, _PV)
_OpenProcess = _api(kernel.OpenProcess, wt.HANDLE, wt.DWORD, wt.BOOL, wt.DWORD)
_GetExitCodeProcess = _api(kernel.GetExitCodeProcess, wt.BOOL, wt.HANDLE, _PV)
_InitializeAttributes = _api(
    kernel.InitializeProcThreadAttributeList, wt.BOOL, _PV, wt.DWORD, wt.DWORD, _PV
)
_UpdateAttribute = _api(
    kernel.UpdateProcThreadAttribute, wt.BOOL, _PV, wt.DWORD, ct.c_size_t, _PV, ct.c_size_t, _PV, _PV
)
_DeleteAttributes = _api(kernel.DeleteProcThreadAttributeList, None, _PV)
_CreateProcessW = _api(
    kernel.CreateProcessW, wt.BOOL, wt.LPCWSTR, wt.LPWSTR, _PV, _PV, wt.BOOL, wt.DWORD, _PV,
    wt.LPCWSTR, _PV, _PV,
)
_NtQuerySystemInformation = _api(
    _NTDLL.NtQuerySystemInformation, wt.ULONG, ct.c_int, _PV, wt.ULONG, _PV
)


def close_handle(handle):
    _require(_close(handle))


def host_times():
    """Return cumulative (idle, total) host CPU ticks summed over all processors."""
    times = (ct.c_uint64 * 3)()
    _require(_GetSystemTimes(*(ct.byref(times, 8 * i) for i in range(3))))
    idle, kernel_with_idle, user = times
    return idle, kernel_with_idle + user


def process_times():
    """Return {(pid, create_time): (name, cpu_ticks)} for every process on the host."""
    size = 1 << 20
    while True:
        buf = ct.create_string_buffer(size)
        needed = wt.ULONG()
        status = _NtQuerySystemInformation(_SYSTEM_PROCESS_INFORMATION, buf, size, ct.byref(needed))
        if status != _STATUS_INFO_LENGTH_MISMATCH:
            break
        size = max(size * 2, needed.value + 65536)
    if status:
        raise OSError(f"NtQuerySystemInformation failed: 0x{status:08x}")
    table = {}
    offset = 0
    while True:
        row = _SystemProcess.from_buffer(buf, offset)
        if row.pid:
            name = ct.wstring_at(row.name_ptr, row.name_bytes // 2) if row.name_ptr else "?"
            table[row.pid, row.create_time] = (name, row.user_time + row.kernel_time)
        if not row.next_offset:
            return table
        offset += row.next_offset


def _open_process(pid):
    """Return a handle, or None if no such process exists; any other failure proves nothing."""
    handle = _OpenProcess(_SYNCHRONIZE | _QUERY_LIMITED_INFORMATION, False, pid)
    if not handle and ct.get_last_error() != _ERROR_INVALID_PARAMETER:
        raise ct.WinError(ct.get_last_error())
    return handle


def _exited(handle, timeout_s=0.0):
    result = _wait(handle, max(0, int(timeout_s * 1000)))
    if result not in (0, _WAIT_TIMEOUT):
        raise ct.WinError(ct.get_last_error())
    return result == 0


def is_alive(pid):
    """Report whether pid is running; raises OSError (e.g. access denied) when that is unknowable."""
    with ExitStack() as opened:
        handle = _open_process(pid)
        if not handle:
            return False
        opened.callback(close_handle, handle)
        return not _exited(handle)


def _environment_block(env):
    if env is None:
        return None
    for key, value in env.items():
        if not key or "=" in key[1:] or "\0" in key + value:
            raise ValueError(f"invalid environment entry: {key!r}")
    rows = sorted(env.items(), key=lambda item: item[0].upper())
    return ct.create_unicode_buffer("".join(f"{key}={value}\0" for key, value in rows) + "\0")


def _child_stdin():
    try:
        return os.dup(0)
    except OSError:
        return os.open(os.devnull, os.O_RDONLY)


class JobTree:
    """A command and all its descendants, contained from the first instruction."""

    def __init__(self, cmd, cwd, env=None):
        with ExitStack() as owned:
            self._job = _require(_CreateJobObjectW(None, None))
            owned.callback(close_handle, self._job)
            self._set_limits(_LIMIT_KILL_ON_JOB_CLOSE)
            self._spawn(cmd, cwd, env, owned)
            self._owned = owned.pop_all()

    def _spawn(self, cmd, cwd, env, owned):
        with ExitStack() as child_ends, ExitStack() as readers:
            fds = [_child_stdin()]
            child_ends.callback(os.close, fds[0])
            streams = []
            for _ in range(2):
                read_fd, write_fd = os.pipe()
                child_ends.callback(os.close, write_fd)
                fds.append(write_fd)
                streams.append(readers.enter_context(open(read_fd, encoding="utf-8", errors="replace")))
            handles = (wt.HANDLE * 3)(*map(msvcrt.get_osfhandle, fds))
            for handle in handles:
                os.set_handle_inheritable(handle, True)
            info = self._create_process(cmd, cwd, env, handles)
            owned.callback(close_handle, info.process)
            close_handle(info.thread)
            self._process, self.pid = info.process, info.pid
            self.stdout, self.stderr = streams
            readers.pop_all()

    def _create_process(self, cmd, cwd, env, handles):
        jobs = (wt.HANDLE * 1)(self._job)
        size = ct.c_size_t()
        _InitializeAttributes(None, 2, 0, ct.byref(size))  # Reports the size and fails by design.
        attributes = ct.create_string_buffer(size.value)
        _require(_InitializeAttributes(attributes, 2, 0, ct.byref(size)))
        try:
            for key, value in ((_ATTRIBUTE_HANDLE_LIST, handles), (_ATTRIBUTE_JOB_LIST, jobs)):
                _require(_UpdateAttribute(attributes, 0, key, value, ct.sizeof(value), None, None))
            startup = _StartupInfoEx(size=ct.sizeof(_StartupInfoEx), flags=subprocess.STARTF_USESTDHANDLES)
            startup.std_handles = handles
            startup.attributes = ct.addressof(attributes)
            info = _ProcessInformation()
            line = ct.create_unicode_buffer(subprocess.list2cmdline(cmd))
            flags = subprocess.CREATE_NO_WINDOW | _CREATE_UNICODE_ENVIRONMENT | _EXTENDED_STARTUPINFO_PRESENT
            block = _environment_block(env)
            _require(
                _CreateProcessW(
                    None, line, None, None, True, flags, block, str(cwd), ct.byref(startup), ct.byref(info)
                )
            )
            return info
        finally:
            _DeleteAttributes(attributes)

    def _set_limits(self, flags, active_processes=0):
        info = _JobExtendedLimits(limit_flags=flags, active_process_limit=active_processes)
        size = ct.sizeof(info)
        _require(_SetInformationJobObject(self._job, _JOB_EXTENDED_LIMITS, ct.byref(info), size))

    def _accounting(self):
        info = _JobAccounting()
        size = ct.sizeof(info)
        _require(_QueryInformationJobObject(self._job, _JOB_BASIC_ACCOUNTING, ct.byref(info), size, None))
        return info

    def _is_member(self, handle):
        member = wt.BOOL()
        _require(_IsProcessInJob(handle, self._job, ct.byref(member)))
        return bool(member)

    def cpu_ticks(self):
        return sum(self._accounting().user_kernel_then_period_times[:2])

    def pids(self):
        buf = (ct.c_size_t * _MAX_JOB_PIDS)()
        size = ct.sizeof(buf)
        _require(_QueryInformationJobObject(self._job, _JOB_PROCESS_ID_LIST, buf, size, None))
        listed = ct.cast(buf, ct.POINTER(wt.DWORD))[1]
        first = 8 // ct.sizeof(ct.c_size_t)
        return frozenset(buf[first:first + listed])

    def root_exit_code(self, timeout_s):
        """Wait up to timeout_s for the root process; None while it is still running."""
        if not _exited(self._process, timeout_s):
            return None
        code = wt.DWORD()
        _require(_GetExitCodeProcess(self._process, ct.byref(code)))
        return code.value

    def terminate(self, deadline):
        """Freeze membership, kill, and prove every member dead by its own process object.

        Job accounting drops to zero before the members have exited, so it is only a second check.
        """
        self._set_limits(_LIMIT_KILL_ON_JOB_CLOSE | _LIMIT_ACTIVE_PROCESS, 1)
        unproven = []
        with ExitStack() as opened:
            members = {}
            for pid in self.pids():
                try:
                    handle = _open_process(pid)
                except OSError as exc:
                    unproven.append(f"pid {pid}: {exc}")
                    continue
                if handle:
                    opened.callback(close_handle, handle)
                    members[pid] = handle
            _require(_TerminateJobObject(self._job, KILLED_EXIT))
            for pid, handle in members.items():
                # A pid recycled between listing and opening belongs to a stranger, not to the job.
                if not _exited(handle, deadline - time.monotonic()) and self._is_member(handle):
                    unproven.append(f"pid {pid}: still running")
        while self._accounting().faults_total_active_terminated[2] and not unproven:
            if time.monotonic() >= deadline:
                unproven.append("job still reports active processes")
            time.sleep(0.005)
        if unproven:
            raise RuntimeError(f"cannot prove process tree {self.pid} dead: {'; '.join(unproven)}")

    def close(self):
        """Release all handles; closing the job kills any member that is still running."""
        self._owned.close()
