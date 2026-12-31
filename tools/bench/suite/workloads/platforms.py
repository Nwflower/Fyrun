"""Server, loopback, idle and real block-device workloads for the common harness."""

import gzip
import re
import tarfile
from pathlib import Path

from fixture import HERE, INIT, INIT_HASH, load, sha, digest

HTTP = "https://pkgs.alpinelinux.org/package/v3.22/main/aarch64/busybox-extras"
BUSYBOX = "https://busybox.net/downloads/BusyBox.html"
DISK_BYTES = 64 << 20


def binary(p, pkg, member, target=None):
    item = load(HERE / "platform.lock.json")[pkg]
    path = p.cache / "platform" / Path(item["url"]).name
    if digest(path) != item["sha256"]:
        raise ValueError("unverified Alpine package " + pkg)
    with tarfile.open(path, ignore_zeros=True) as archive:
        p.file(target or "/" + member, archive.extractfile(member).read(), 0o755)


def network(p):
    if p.arch == "x86_64":
        p.packages("busybox-extras")
    else:
        binary(p, "busybox-extras", "bin/busybox-extras")
    p.file("/srv/health", "ready-fyrun\n")
    p.setup("ip link set lo up")
    start = "/bin/busybox-extras httpd -p 127.0.0.1:8173 -h /srv"
    if p.want("service"):
        p.case(
            "http_ready",
            start + "\nwget -q -O /tmp/health http://127.0.0.1:8173/health",
            check="grep -Fxq ready-fyrun /tmp/health",
            group="service",
            source=HTTP.replace("aarch64", "x86_64") if p.arch == "x86_64" else HTTP,
            version="BusyBox httpd 1.37.0-r24",
            variant="adapted",
        )
    if p.want("tcp"):
        data = (p.cache / "sqlite3.c").read_bytes()
        if sha(data) != "e3f5d6901e7492af4a1fc8c4d745cae84c264942524c3fbfc02b82a5ca8818c8":
            raise ValueError("unverified SQLite payload")
        p.file("/srv/data", data)
        p.case(
            "tcp_fetch",
            "wget -q -O /tmp/fetched http://127.0.0.1:8173/data",
            before=":" if "service" in p.only else start,
            check=f'echo "{sha(data)}  /tmp/fetched" | sha256sum -c -',
            group="tcp",
            source=BUSYBOX,
            version="BusyBox wget + httpd 1.37",
            variant="adapted",
            input_bytes=len(data),
            input_sha256=sha(data),
            input_source="https://www.sqlite.org/2025/sqlite-amalgamation-3500400.zip",
        )


def block(p):
    if p.only != {"disk"}:
        raise ValueError("disk requires a dedicated --only disk run")
    raw = INIT.read_bytes()
    if sha(raw) != INIT_HASH:
        raise ValueError("unknown Alpine modules")
    data = gzip.decompress(raw)
    for module in ("virtio_mmio", "virtio_blk"):
        name = module + ".ko"
        match = re.search(
            rb"070701.{104}lib/modules/6\.12\.115-0-virt/kernel/drivers/[^\0]+/"
            + name.encode()
            + rb"\0",
            data,
        )
        if not match:
            raise ValueError("missing guest driver " + name)
        pos = (match.end() + 3) & ~3
        p.file("/drivers/" + name, data[pos : pos + int(match[0][54:62], 16)])
    binary(p, "fio", "usr/bin/fio")
    binary(p, "libaio", "usr/lib/libaio.so.1.0.2", "/usr/lib/libaio.so.1")
    binary(p, "numactl", "usr/lib/libnuma.so.1.0.0", "/usr/lib/libnuma.so.1")
    p.packages("zlib")
    p.setup("""insmod /drivers/virtio_mmio.ko
insmod /drivers/virtio_blk.ko
test -b /dev/vda
test "$(blockdev --getsize64 /dev/vda)" = 67108864""")
    # One write pass followed by fio's own read/verify. No time-based loops.
    p.case(
        "fio_verify",
        """fio --name=fy --filename=/dev/vda --rw=write --ioengine=psync --size=4m --bs=64k --iodepth=1 --direct=1 --end_fsync=1 --verify=crc32c --do_verify=1 --verify_fatal=1 --randrepeat=1 --eta=never --output-format=json --output=/tmp/fio.json""",
        check="""grep -E '"error"|"io_bytes"|"total_ios"' /tmp/fio.json
test "$(grep -Ec '"error" *: *0,' /tmp/fio.json)" -eq 1
test "$(grep -Ec '"io_bytes" *: *4194304,' /tmp/fio.json)" -eq 2""",
        group="disk",
        source="https://github.com/axboe/fio/tree/fio-3.39",
        version="fio 3.39",
        variant="upstream",
        device="virtio-blk",
        size_mib=64,
        write_bytes=4194304,
        verify_bytes=4194304,
    )


def register(p):
    if p.only & {"service", "tcp"}:
        network(p)
    if p.want("idle"):
        p.case(
            "idle_window",
            "sleep 5",
            check="test -r /proc/uptime; cat /proc/uptime",
            group="idle",
            source=BUSYBOX,
            version="BusyBox sleep 5 s + host CPU",
            variant="adapted",
            observe="host_cpu",
            seconds=5,
        )
    if p.want("disk"):
        block(p)
