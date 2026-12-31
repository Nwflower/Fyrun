"""Unmodified AWFY workloads, and cold CPython launching the bundled pip."""

from hashlib import sha256
import io
import tarfile

REV = "18be3568b637d26f84fb6b2d2aa108436cd7cfb9"
SOURCE = f"https://github.com/smarr/are-we-fast-yet/blob/{REV}/benchmarks/Lua/"
APK = "luajit-2.1_p20240815-r1.apk"
APK_URL = f"https://dl-cdn.alpinelinux.org/alpine/v3.22/main/aarch64/{APK}"
LOCK = {
    "luajit.apk": "38b662d81f13205a9136c624de34ac212f48b5aa9194ea228b813591d7d36a58",
    "benchmark.lua": "f854c782efb9513bd60805e6e833e4df268b997ea9ff95744de0ad6d00733e63",
    "mandelbrot.lua": "5c1dd2412343a9e2a632f2fbd00f2d36a9cb302072c681e1c7c1cde2d3bd21bc",
    "mandelbrot-fn.lua": "6058dadddbe5b920e68dc20cb91abad69f5053631c3684cdf8be9074f94ca193",
}
PIP = "/usr/lib/python3.12/ensurepip/_bundled/pip-25.0.1-py3-none-any.whl"
# Attach only around the original, single upstream invocation. Do not count
# compilation alone. An actual side exit from that trace is also required.
DRIVER = r"""
jit.off(true)
assert(jit.arch == "arm64" and jit.status(), "ARM64 JIT not enabled")
local util = require("jit.util")
local suite = require("mandelbrot")
local fn = require("mandelbrot-fn")
local size = assert(tonumber(arg[1]))
local started, executed = {}, {}
local function observer(what, id, func)
    if what == "start" then started[id] = func == fn end
end
local function onexit(id)
    if started[id] then executed[id] = true end
end
jit.off(observer, true)
jit.off(onexit, true)
jit.attach(observer, "trace")
jit.attach(onexit, "texit")
assert(suite:inner_benchmark_loop(size), "AWFY answer mismatch")
jit.attach(onexit)
jit.attach(observer)
for id in pairs(executed) do
    local machine = util.tracemc(id)
    if machine and #machine > 0 then
        print(("AWFY OK size=%d arch=arm64 trace=%d code=%d texit=yes"):format(size,id,#machine))
        return
    end
end
error("no executed ARM64 machine trace in mandelbrot-fn")
"""


def verified(folder, name):
    data = (folder / name).read_bytes()
    if sha256(data).hexdigest() != LOCK[name]:
        raise ValueError("Unexpected input digest for " + name)
    return data


def register(plan):
    if plan.want("runtime"):
        plan.packages("python3")
        plan.case(
            "python_pip_start",
            f"PYTHONPATH={PIP} /usr/bin/python3 -B -S -m pip help install >/tmp/pip.out",
            before="test -s /usr/lib/libpython3.12.so.1.0; test -f " + PIP,
            check="""grep -Fq 'pip install' /tmp/pip.out
grep -Fq -- '--upgrade-strategy' /tmp/pip.out
grep -Fq -- '--no-deps' /tmp/pip.out
echo 'CPython 3.12.16 pip 25.0.1 install help OK'""",
            source="https://github.com/pypa/pip/tree/25.0.1/src/pip/_internal/commands",
            version="CPython 3.12.16 / pip 25.0.1",
            group="runtime",
            variant="upstream",
        )
    if plan.want("jit"):
        size = {"quick": 130, "standard": 500, "full": 1000}[plan.level]
        plan.packages("libgcc")
        folder = plan.cache / "dynamic"
        arch = "x64" if plan.arch == "x86_64" else "arm64"
        executable = "./luajit"
        if arch == "x64":
            plan.packages("luajit")
            executable = "/usr/bin/luajit-2.1.1723681758"
        else:
            with tarfile.open(
                fileobj=io.BytesIO(verified(folder, "luajit.apk")), ignore_zeros=True
            ) as arc:
                binary = arc.extractfile("usr/bin/luajit-2.1.1723681758").read()
            plan.file("/opt/dynamic/luajit", binary, mode=0o755)
        for name in LOCK:
            if name.endswith(".lua"):
                plan.file("/opt/dynamic/" + name, verified(folder, name))
        plan.file(
            "/opt/dynamic/driver.lua", DRIVER.replace("arm64", arch).replace("ARM64", arch.upper())
        )
        plan.case(
            "luajit_mandelbrot",
            f"LUA_PATH='./?.lua' {executable} driver.lua {size} >/tmp/jit.out",
            before="cd /opt/dynamic",
            check=f"""cat /tmp/jit.out
grep -Eq '^AWFY OK size={size} arch={arch} trace=[1-9][0-9]* code=[1-9][0-9]* texit=yes$' /tmp/jit.out""",
            source=SOURCE + "mandelbrot.lua",
            version=f"Are We Fast Yet {REV[:12]} / OpenResty LuaJIT 2.1_p20240815-r1",
            group="jit",
            variant="adapted",
        )
