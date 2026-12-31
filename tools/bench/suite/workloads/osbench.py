"""Single-pass Linux IPC and memory diagnostics from unmodified upstream tools."""

from hashlib import sha256
import fixture


def _tool(plan, name):
    binary = (plan.cache / "osbench" / name).read_bytes()
    if not fixture.guest_elf(plan, binary):
        raise ValueError(f"Expected a matching guest ELF for {name}. Run prepare_osbench.py.")
    if name == "memtester" and sha256(binary).hexdigest() != (
        "fc2d3d650793fe2ed86a111acd74821f6aff7cc78034442296cdae6bb8705ff4"
    ):
        raise ValueError("Wrong memtester build. Run prepare_osbench.py.")
    plan.file("/bench/" + name, binary, mode=0o755)


def register(plan):
    if plan.want("process"):
        _tool(plan, "hackbench")
        groups, fds, loops = {
            "quick": (1, 4, 16),
            "standard": (2, 8, 64),
            "full": (4, 16, 128),
        }[plan.level]
        tasks = groups * 2 * fds
        plan.case(
            "hackbench_pipe",
            f"/bench/hackbench -P -p -g {groups} -f {fds} -l {loops} -s 100 "
            "> /tmp/ipc.log 2> /tmp/ipc.err",
            check=f"""test ! -s /tmp/ipc.err
grep -Fxq 'Running in process mode with {groups} groups using {2 * fds} file descriptors each (== {tasks} tasks)' /tmp/ipc.log
grep -Fxq 'Each sender will pass {loops} messages of 100 bytes' /tmp/ipc.log
grep -Eq '^Time: [0-9]+[.][0-9]+$' /tmp/ipc.log""",
            source="https://cdn.kernel.org/pub/linux/utils/rt-tests/rt-tests-2.10.tar.xz",
            version="rt-tests 2.10",
            variant="upstream",
        )
    if plan.want("memory"):
        _tool(plan, "memtester")
        kib = {"quick": 64, "standard": 1024, "full": 4096}[plan.level]
        plan.case(
            "memtester",
            f"/bench/memtester {kib}K 1 > /tmp/mem.log 2>&1",
            check=f"""grep -Fq 'got  {kib // 1024}MB ({kib * 1024} bytes)' /tmp/mem.log
grep -Fq 'Loop 1/1' /tmp/mem.log
grep -Fq 'Stuck Address' /tmp/mem.log
grep -Fq 'Block Sequential' /tmp/mem.log
grep -Fxq 'Done.' /tmp/mem.log
if grep -Eiq 'FAILURE|reducing|unlocked' /tmp/mem.log; then exit 1; fi""",
            source="https://pkgs.alpinelinux.org/package/v3.22/community/aarch64/memtester",
            version="4.7.1-r0 (Alpine 3.22)",
            variant="upstream",
        )
