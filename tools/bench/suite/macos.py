"""Optional real-OS diagnostic. No writes to the APFS base or original auxiliary data."""

import re
import shutil
from pathlib import Path

import results
import runner
from fixture import DEBUG, digest

VM = DEBUG / "vm-26b131"
DISK = VM / "disk.img"
AUX = Path("\\\\?\\" + str(VM / "aux.img.trimmed"))
FW = DEBUG / "tmp/ambrosia-0.1.5.bin"
GPU = DEBUG / "target/reims-vgpu-dll/x86_64-pc-windows-gnullvm/release/reims_vgpu_c.dll"
CONFIG = VM / "Config-full-serial.cpio"
CASES = [
    dict(name=s, variant="diagnostic", version="26B131 · local")
    for s in ["launchd", "first_present", "fourth_present"]
]


def profile():
    stat = DISK.stat()
    return dict(
        assets={str(f): digest(f) for f in (AUX, FW, GPU, CONFIG)},
        base=str(DISK),
        disk_size=stat.st_size,
        disk_mtime_ns=stat.st_mtime_ns,
        cores=4,
        memory_mib=4096,
        display="1280x720",
        stop="fixed observation window",
    )


def event(line, ms):
    return (
        "load_init_program: attempting to load /sbin/launchd" in line
        or bool(re.search(r"ReimsGraphics: present \d+ shown, status 0\b", line))
        or bool(re.search(r"panic\(cpu|Kernel panic", line, re.I))
    )


def milestones(events):
    if any("panic" in line.lower() for line, _ in events):
        raise ValueError("guest panic")
    launches = [ts for line, ts in events if "load_init_program:" in line]
    frames = [ts for line, ts in events if "ReimsGraphics: present " in line]
    if not launches or len(frames) < 4 or launches[0] >= frames[0]:
        raise ValueError("incomplete boot milestones")
    return dict(launchd=launches[0], first_present=frames[0], fourth_present=frames[3])


def run(folder, spec, timeout, mask, r):
    exe = runner.engine_files("fyrun")[0]
    r["artifacts"] = {str(exe): digest(exe)}
    folder.mkdir(parents=True, exist_ok=False)
    aux = folder / "aux-copy.img"
    overlay = folder / "overlay.qcow2"
    shutil.copyfile(AUX, aux)
    result = runner.execute(
        [
            str(exe),
            "img",
            "create",
            "-f",
            "qcow2",
            "--backing",
            str(DISK),
            "--backing-root",
            str(DEBUG),
            str(overlay),
            str(spec["disk_size"]),
        ],
        folder / "create",
        30,
        mask,
    )
    if result["rc"] != 0 or not overlay.is_file():
        raise ValueError("could not create private overlay")
    cmd = [
        str(exe),
        "arm64",
        "--machine-profile",
        "vmapple",
        "--firmware",
        str(FW),
        "--ecid",
        "0xbef438ead01a47b6",
        "--cpus",
        "4",
        "--memory-mib",
        "4096",
        "--engine",
        "jit",
        "--pauth",
        "full",
        "--realtime",
        "--load-blob",
        str(CONFIG) + "@0x120000000",
        "--vmapple-aux",
        str(aux),
        "--virtio-blk",
        str(overlay),
        "--backing-root",
        str(DEBUG),
        "--reims-gpu-lib",
        str(GPU),
        "--display",
        spec["display"],
        "--timeout-secs",
        str(timeout),
    ]
    runner.preflight(r)
    try:
        data = runner.execute(cmd, folder, timeout + 30, mask, event)
        r.update(data, peak=data["noise"]["peak_net_background_cpu_pct"])
    finally:
        if spec != profile():
            raise ValueError("macOS original media or asset identity changed")
    if data["rc"] != 0 or digest(exe) != r["artifacts"][str(exe)]:
        raise ValueError("run failed or binary changed")
    r["times"] = milestones(data["events"])
    r["status"] = results.quality(r["preflight"], data["noise"])
