"""Optional CPU placement for single-group Windows hosts and explicit masks on Linux."""
from contextlib import contextmanager
import ctypes as ct
import os
import re
import struct

_QUERY = 0x1000  # PROCESS_QUERY_LIMITED_INFORMATION
_SET = 0x0200  # PROCESS_SET_INFORMATION
_WINDOWS = os.name == "nt"
# SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX header, PROCESSOR_RELATIONSHIP and one GROUP_AFFINITY.
_CORE = struct.Struct("<IIBB20xH" + ("Q" if ct.sizeof(ct.c_size_t) == 8 else "I") + "H6x")


def _api(name, result, *args):
    fn = getattr(ct.WinDLL("kernel32", use_last_error=True), name)
    fn.argtypes = args
    fn.restype = result
    return fn


def _core_mask(data):
    offset = 0
    classes = {}
    while offset < len(data):
        if len(data) - offset < _CORE.size:
            return None
        relation, size, _, efficiency, count, mask, group = _CORE.unpack_from(data, offset)
        if relation != 0 or size < _CORE.size or offset + size > len(data):
            return None
        # SetProcessAffinityMask cannot express a union across processor groups.
        if count != 1 or group != 0 or not mask:
            return None
        classes[efficiency] = classes.get(efficiency, 0) | mask
        offset += size
    return classes[max(classes)] if classes else None


def detect_pcore_mask() -> int | None:
    """Select the highest EfficiencyClass, including SMT siblings. One class means all cores."""
    if not _WINDOWS:
        return None
    try:
        query = _api("GetLogicalProcessorInformationEx", ct.c_int, ct.c_int, ct.c_void_p,
                     ct.POINTER(ct.c_uint32))
        size = ct.c_uint32()
        if query(0, None, ct.byref(size)) or not size.value:
            return None
        buf = ct.create_string_buffer(size.value)
        if query(0, buf, ct.byref(size)) and size.value <= len(buf):
            return _core_mask(buf.raw[:size.value])
    except (AttributeError, OSError, OverflowError, ct.ArgumentError):
        return None
    return None


def parse_affinity_mode(spec: str) -> tuple[str, int | None]:
    value = spec.strip().lower()
    if value == "auto":
        return "auto", None
    if value == "pcore":
        mask = detect_pcore_mask()
        if not mask:
            raise ValueError("cannot detect a single-group P-core mask; use auto or an explicit mask")
        return "pcore", mask
    if re.fullmatch(r"(?:0x[0-9a-f]+|[0-9]+)", value):
        mask = int(value, 16 if value.startswith("0x") else 10)
        if mask > 0 and (not _WINDOWS or mask.bit_length() <= 8 * ct.sizeof(ct.c_size_t)):
            return "mask", mask
    raise ValueError("--affinity expects auto, pcore, or a positive decimal/hex CPU mask")


@contextmanager
def _process(pid, access):
    open_process = _api("OpenProcess", ct.c_void_p, ct.c_uint32, ct.c_int, ct.c_uint32)
    close = _api("CloseHandle", ct.c_int, ct.c_void_p)
    handle = open_process(access, False, pid)
    if not handle:
        raise ct.WinError(ct.get_last_error())
    try:
        yield handle
    finally:
        if not close(handle):
            raise ct.WinError(ct.get_last_error())


def apply_process_affinity(pid: int, mask: int) -> bool:
    """False means the requested placement could not be established."""
    if type(mask) is not int or mask <= 0 or type(pid) is not int or not 0 < pid <= 0xffffffff:
        return False
    try:
        if _WINDOWS:
            if mask.bit_length() > ct.sizeof(ct.c_size_t) * 8:
                return False
            set_mask = _api("SetProcessAffinityMask", ct.c_int, ct.c_void_p, ct.c_size_t)
            with _process(pid, _SET | _QUERY) as handle:
                return bool(set_mask(handle, mask))
        cpus = {i for i in range(mask.bit_length()) if mask & (1 << i)}
        os.sched_setaffinity(pid, cpus)
        return os.sched_getaffinity(pid) == cpus
    except (AttributeError, OSError, OverflowError, ct.ArgumentError):
        return False


def query_process_cycles(handle_or_pid) -> int | None:
    """Accept an integer PID or a borrowed ctypes.c_void_p process handle."""
    borrowed = isinstance(handle_or_pid, ct.c_void_p)
    valid_pid = type(handle_or_pid) is int and 0 < handle_or_pid <= 0xffffffff
    if not _WINDOWS or not (borrowed or valid_pid):
        return None
    try:
        query = _api("QueryProcessCycleTime", ct.c_int, ct.c_void_p, ct.POINTER(ct.c_uint64))
        cycles = ct.c_uint64()
        if borrowed:
            ok = query(handle_or_pid, ct.byref(cycles))
        else:
            with _process(handle_or_pid, _QUERY) as handle:
                ok = query(handle, ct.byref(cycles))
        return cycles.value if ok else None
    except (AttributeError, OSError, OverflowError, ct.ArgumentError):
        return None


def _current_mask(pid):
    if not _WINDOWS:
        # Linux sets affinity per thread. Children inherit the launching thread's CPU set.
        return sum(1 << i for i in os.sched_getaffinity(pid))
    get_mask = _api("GetProcessAffinityMask", ct.c_int, ct.c_void_p,
                    ct.POINTER(ct.c_size_t), ct.POINTER(ct.c_size_t))
    mask, system = ct.c_size_t(), ct.c_size_t()
    with _process(pid, _QUERY) as handle:
        if not get_mask(handle, ct.byref(mask), ct.byref(system)) or not mask.value:
            raise RuntimeError("cannot save current CPU affinity")
    return mask.value


@contextmanager
def inherited_affinity(mask):
    """Pin the parent before process creation and restore it after the contained run."""
    if mask is None:
        yield
        return
    if not _WINDOWS and not hasattr(os, "sched_getaffinity"):
        raise RuntimeError("CPU affinity unavailable on this platform")
    if _WINDOWS:
        pid = os.getpid()
    else:
        import threading
        pid = threading.get_native_id()
    original = _current_mask(pid)
    try:
        if not apply_process_affinity(pid, mask):
            raise RuntimeError(f"failed to apply CPU mask {mask:#x}")
        yield
    finally:
        if not apply_process_affinity(pid, original):
            raise RuntimeError(f"failed to restore CPU mask {original:#x}")
