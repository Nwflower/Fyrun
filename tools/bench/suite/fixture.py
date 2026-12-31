"""A sealed, content-addressed guest fixture shared by every engine."""

import gzip
import hashlib
import io
import json
import os
import re
import stat
import tarfile
import tempfile
from pathlib import Path, PurePosixPath

HERE = Path(__file__).resolve().parent
DEBUG = HERE.parents[2] / ".debug"
DATA = DEBUG / "bench"
CACHE = DATA / "cache"
IMAGE = CACHE / "Image-rpi"
INIT = CACHE / "initramfs-virt"
IMAGE_HASH = "f6639db0315df5c3b80b46cdb20c305c72ed6959559a76f8da2a7bc1a1125126"
INIT_HASH = "0f7da92ca19e6b87b8f0a250e3ce84cc8335c16b2369b18d96f68cc486d638b8"
CMDLINE = "console=ttyAMA0 loglevel=3 nokaslr rdinit=/bin/sh -- /suite/init"
BOOT = dict(
    name="boot",
    source="https://dl-cdn.alpinelinux.org/alpine/v3.22/releases/aarch64/netboot/vmlinuz-rpi",
    version="Alpine 6.12.115-0-rpi",
    variant="adapted",
)
GROUPS = {"boot", "sqlite", "python", "zstd", "git", "gcc", "busybox", "process", "memory"}


EXTENSIONS = {
    "platforms": {"service", "tcp", "idle", "disk"},
    "vmemory": {"faults", "cow"},
    "numerics": {"blas"},
    "dynamic": {"runtime", "jit"},
}
GROUPS.update(*EXTENSIONS.values())
VIRT_HASH = "ee66670649107e2efe319a436c9b9caf84b093d471f73577d54292e5c081b80b"


def sha(data):
    return hashlib.sha256(data).hexdigest()


def digest(path):
    with Path(path).open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def canonical(obj):
    return json.dumps(obj, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode()


def atomic(path, data):
    path = Path(path)
    path.parent.mkdir(exist_ok=True, parents=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as fp:
        fp.write(data)
    os.replace(fp.name, path)


def save(path, obj):
    atomic(path, json.dumps(obj, ensure_ascii=False, indent=2).encode())


def load(path):
    return json.loads(Path(path).read_text("utf8"))


def cpio(files):
    buf = io.BytesIO()

    def entry(name, data, mode, i):
        name = name.encode() + b"\0"
        fields = (i, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(name), 0)
        buf.write(b"070701" + b"".join(b"%08x" % x for x in fields) + name)
        buf.write(b"\0" * (-buf.tell() % 4))
        buf.write(data)
        buf.write(b"\0" * (-buf.tell() % 4))

    for i, (name, (mode, data)) in enumerate(sorted(files.items()), 1):
        entry(name, data, mode, i)
    entry("TRAILER!!!", b"", 0, 0)
    return buf.getvalue()


def guest_elf(plan, data):
    machine = 62 if getattr(plan, "arch", "arm64") == "x86_64" else 183
    return data[:6] == b"\x7fELF\x02\x01" and data[18:20] == machine.to_bytes(2, "little")


def extract_busybox(path=INIT, expected=INIT_HASH):
    data = path.read_bytes()
    if sha(data) != expected:
        raise ValueError("Unrecognized Alpine initrd")
    body = gzip.decompress(data)
    m = re.search(rb"070701.{104}bin/busybox\0", body)
    size = int(m[0][54:62], 16)
    start = (m.end() + 3) & ~3
    return body[start : start + size]


def add_packages(plan):
    lock = (
        load(HERE / "x86_64.lock.json")["packages"]
        if plan.arch == "x86_64"
        else load(HERE / "packages.lock.json")
    )
    todo = set(plan.pkgs) | {"musl"}
    used = {}
    while todo:
        pkg = min(todo)
        todo.remove(pkg)
        if pkg in used:
            continue
        obj = lock[pkg]
        path = plan.cache / (pkg + "-" + obj["V"] + ".apk")
        if digest(path) != obj["sha256"]:
            raise ValueError("package changed " + pkg)
        used[pkg] = obj
        todo.update(obj["requires"])
        with tarfile.open(path, ignore_zeros=True) as arc:
            for m in arc:
                name = m.name
                if name.startswith((".", "usr/share/man/", "usr/share/doc/", "usr/share/locale/")):
                    continue
                if m.isdir():
                    continue
                if pkg == "gcc" and name.endswith(("/lto1", "/lto-dump")):
                    continue
                if pkg == "git" and name.startswith("usr/libexec/git-core/"):
                    continue
                if m.issym():
                    plan.add(name, m.linkname.encode(), stat.S_IFLNK | 0o777)
                elif m.isfile() or m.islnk():
                    plan.file("/" + name, arc.extractfile(m).read(), m.mode & 0o777)
    return used


class Plan:
    def __init__(self, level, cores, only=(), arch="arm64"):
        self.level, self.cores, self.arch = level, cores, arch
        self.cache = CACHE / arch if arch == "x86_64" else CACHE
        self.only = set(only)
        if self.only - GROUPS:
            raise ValueError("unknown groups: " + str(self.only - GROUPS))
        self.jobs = []
        self.pkgs = set()
        self.files = {}
        self.prepare = []
        self.selected = set()

    def want(self, key):
        if key not in GROUPS:
            raise ValueError(key)
        self.current = key
        return not self.only or key in self.only

    def packages(self, *names):
        self.pkgs.update(names)

    def setup(self, command):
        self.prepare.append(command)

    def add(self, key, data, mode):
        p = PurePosixPath(key)
        if ".." in p.parts or p.is_absolute() or str(p) != key or not p.parts:
            raise ValueError(key)
        for d in p.parents:
            if str(d) != ".":
                self.directory(str(d))
        if key in self.files and self.files[key] != (mode, data):
            raise ValueError("duplicate " + key)
        self.files[key] = (mode, data)

    def directory(self, key):
        if key in self.files and not stat.S_ISDIR(self.files[key][0]):
            raise ValueError(key)
        self.files[key] = (stat.S_IFDIR | 0o755, b"")

    def file(self, path, data, mode=0o644):
        if isinstance(data, str):
            data = data.encode()
        self.add(path.removeprefix("/"), data, stat.S_IFREG | mode)

    def case(
        self, name, command, *, check, source, version, variant, before=":", group=None, **details
    ):
        if (
            not re.fullmatch("[a-z][a-z0-9_]*", name)
            or name in ["boot", "setup", "init", "cores", "jobs"]
            or any(j["name"] == name for j in self.jobs)
        ):
            raise ValueError("bad job " + name)
        if (
            not source.startswith("https://")
            or not version
            or variant not in ["upstream", "adapted"]
            or not check.strip()
            or not command.strip()
        ):
            raise ValueError("incomplete provenance or check: " + name)
        self.jobs.append(
            dict(
                name=name,
                run=command,
                check=check,
                before=before or ":",
                source=source,
                version=version,
                variant=variant,
                group=group or self.current,
                **details,
            )
        )


def describe(level, cores, only, cycle=None, arch="arm64"):
    import policy

    only = policy.choose(level, only, cycle)
    from workloads import apps, builds, osbench

    if arch == "x86_64" and (
        level != "quick"
        or cores != 1
        or cycle is not None
        or set(only) - set(policy.CORE) - {"boot", "service", "tcp"}
    ):
        raise ValueError("x86_64 supports single-vCPU Quick groups plus service,tcp")
    p = Plan(level, cores, only, arch)
    if set(only) != {"boot"}:
        for mod in [apps, builds, osbench]:
            mod.register(p)
    from importlib import import_module

    for module, groups in EXTENSIONS.items():
        if groups & p.only:
            import_module("workloads." + module).register(p)
    missing = p.only - {"boot"} - {j["group"] for j in p.jobs}
    if missing:
        raise ValueError("groups unavailable in " + level + ": " + str(missing))
    policy.select(p, cycle)
    return p


def kernel_profile(cores, groups, requested="auto"):
    require_virt = cores > 4 or "disk" in groups
    if requested == "rpi" and require_virt:
        raise ValueError("Alpine rpi supports at most four CPUs and no benchmark disk")
    return "virt" if require_virt or requested == "virt" else "rpi"


def seal(plan, profile="auto"):
    p = plan
    x86 = p.arch == "x86_64"
    boot_files = load(HERE / "x86_64.lock.json")["boot"] if x86 else {}
    init_hash = boot_files.get("initramfs-virt", INIT_HASH)
    if not x86 and digest(IMAGE) != IMAGE_HASH:
        raise ValueError("unexpected Alpine kernel")
    used = add_packages(p)
    for name in ["dev", "proc", "tmp", "sys", "etc", "root", "sbin", "usr", "usr/bin", "usr/sbin"]:
        p.directory(name)
    p.file("/bin/busybox", extract_busybox(p.cache / "initramfs-virt", init_hash), 0o755)
    p.add("bin/sh", b"busybox", stat.S_IFLNK | 0o777)
    p.file("/etc/passwd", "root:x:0:0:root:/root:/bin/sh\n")
    p.file("/etc/group", "root:x:0:\n")
    init = (HERE / "guest.sh").read_text("utf8")
    kernel = IMAGE_HASH
    boot = BOOT
    if x86 or kernel_profile(p.cores, p.only, profile) == "virt":
        init = init.replace("6.12.115-0-rpi", "6.12.115-0-virt")
        kernel = VIRT_HASH
        boot = dict(
            BOOT,
            version="Alpine 6.12.115-0-virt",
            source=BOOT["source"].replace("vmlinuz-rpi", "vmlinuz-virt"),
        )
    if x86:
        kernel = boot_files["vmlinuz-virt"]
        boot["source"] = boot["source"].replace("aarch64", "x86_64")
        init = init.replace(
            'echo "FYBENCH READY"', 'test "$(uname -m)" = x86_64\necho "FYBENCH READY"'
        )
    p.file("/suite/init", init)
    p.file("/suite/cores", str(p.cores))
    p.file("/suite/jobs", "\n".join(j["name"] for j in p.jobs) + "\n")
    p.file("/suite/setup", "\n".join(p.prepare or [":"]) + "\n")
    for job in p.jobs:
        for step in ("before", "run", "check"):
            p.file("/suite/" + job["name"] + "/" + step, job[step] + "\n")
    payload = cpio(p.files)
    spec = dict(
        schema=2,
        level=p.level,
        cores=p.cores,
        memory_mib=1024,
        kernel=kernel,
        busybox_initrd=init_hash,
        cmdline=CMDLINE.replace("ttyAMA0", "ttyS0,115200") if x86 else CMDLINE,
        archive=sha(payload),
        setup=p.prepare,
        boot=boot,
        jobs=p.jobs,
        packages=used,
    )
    if x86:
        spec["arch"] = p.arch
    if hasattr(p, "rotation"):
        spec["rotation"] = p.rotation
    directory = DATA / "fixtures" / sha(canonical(spec))
    archive = directory / "guest.cpio"
    if not archive.exists():
        atomic(archive, payload)
    if not (directory / "fixture.json").exists():
        save(directory / "fixture.json", spec)
    return directory


def verify(directory):
    spec = load(directory / "fixture.json")
    if (
        sha(canonical(spec)) != directory.name
        or spec["archive"] != digest(directory / "guest.cpio")
        or digest(kernel_for(spec)) != spec["kernel"]
    ):
        raise ValueError("fixture identity mismatch")
    return spec


def kernel_for(spec):
    if spec.get("arch") == "x86_64":
        if spec["kernel"] != load(HERE / "x86_64.lock.json")["boot"]["vmlinuz-virt"]:
            raise ValueError("unknown x86_64 kernel")
        return CACHE / "x86_64/vmlinuz-virt"
    if spec["kernel"] == IMAGE_HASH:
        return IMAGE
    if spec["kernel"] != VIRT_HASH:
        raise ValueError("unknown kernel")
    return CACHE / "Image-virt"
