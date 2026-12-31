"""One invocation of each selected upstream application; no adaptive harness."""

import fixture
import hashlib
import io
from zipfile import ZipFile

WHEEL = "pyperformance-1.12.0-py3-none-any.whl"
WHEEL_SHA = "adfacb7efa8e05d4fc9015fea94060ff019a73f7dad090de3b74bece355e9bc2"
SOURCE_SHA = "e3f5d6901e7492af4a1fc8c4d745cae84c264942524c3fbfc02b82a5ca8818c8"
JSON_SHA = "f5a2b322f54492bb661f372ae650e93d496dc3493a7834586e9a39ede0e2e553"

# One independent native SQLite 3.50.4 reference for each testset size.
SQL_HASH = {
    1: "111130 1e792c9db61996c477b8ab5ce2d690052e8dae74824a430a",
    5: "826556 2ef302098d252181c4cb98b84a8a332a8e98506910393697",
    20: "3807866 2738af78e6eaae28c03f3766bc00b9defffe6fac85355c4d",
}
# SQLite size, number of pyperformance input triples, bytes of source text
SCALES = {
    "quick": (1, 1, 1 << 20),
    "standard": (5, 64, 4 << 20),
    "full": (20, 512, None),
}


def _verified(path, expected):
    data = path.read_bytes()
    if hashlib.sha256(data).hexdigest() != expected:
        raise ValueError(f"{path.name} does not match the pinned SHA256")
    return data


def _python(plan, triples):
    with ZipFile(io.BytesIO(_verified(plan.cache / WHEEL, WHEEL_SHA))) as z:
        src = z.read("pyperformance/data-files/benchmarks/bm_json_loads/run_benchmark.py")
        for notice in ("AUTHORS", "COPYING"):
            plan.file(
                "/apps/" + notice, z.read("pyperformance-1.12.0.dist-info/licenses/" + notice)
            )
    # Preserve upstream fixtures and bench_json_loads verbatim, skip pyperf's
    # multiprocess runner, calibration and warmups. Scale *input*, not trials.
    module, sep, _ = src.partition(b'if __name__ == "__main__":')
    if not sep or b"import pyperf\n" not in module:
        raise ValueError("unrecognized pyperformance layout")
    runner = f"""
objs = tuple(json.dumps(item) for item in (DICT, TUPLE, DICT_GROUP))
bench_json_loads(objs * {triples})
sys.stdout.write(json.dumps([json.loads(obj) for obj in objs], sort_keys=True))
"""
    plan.packages("python3")
    plan.file("/apps/json_loads.py", module.replace(b"import pyperf\n", b"") + runner.encode())
    plan.case(
        "python_json_loads",
        "PYTHONHASHSEED=0 /usr/bin/python3 -B -S /apps/json_loads.py >/tmp/json.out",
        source="https://pypi.org/project/pyperformance/1.12.0/",
        version="pyperformance 1.12.0 (CPython 3.12.16)",
        variant="adapted",
        check=f'test "$(sha256sum /tmp/json.out)" = "{JSON_SHA}  /tmp/json.out"',
    )


def register(plan):
    size, triples, limit = SCALES[plan.level]
    if plan.want("sqlite"):
        binary = (plan.cache / "speedtest").read_bytes()
        if not fixture.guest_elf(plan, binary):
            raise ValueError("expected a matching guest speedtest1 executable")
        plan.file("/apps/speedtest1", binary, mode=0o755)
        plan.case(
            "sqlite_main",
            f"/apps/speedtest1 --size {size} --testset main --memdb --verify >/tmp/sql.out",
            source="https://github.com/sqlite/sqlite/blob/version-3.50.4/test/speedtest1.c",
            version="3.50.4",
            variant="upstream",
            check=f'test "$(tail -n 1 /tmp/sql.out)" = "Verification Hash: {SQL_HASH[size]}"',
        )
    if plan.want("python"):
        _python(plan, triples)
    if plan.want("zstd"):
        data = _verified(plan.cache / "sqlite3.c", SOURCE_SHA)[:limit]
        expected = hashlib.sha256(data).hexdigest()
        plan.packages("zstd")
        plan.file("/apps/input.c", data)
        plan.case(
            "zstd_compress",
            "/usr/bin/zstd -q --single-thread -3 /apps/input.c -o /tmp/source.zst",
            source="https://github.com/facebook/zstd",
            version="1.6.0-r1",
            variant="upstream",
            check="test -s /tmp/source.zst",
        )
        plan.case(
            "zstd_decompress",
            "/usr/bin/zstd -q --single-thread -d /tmp/source.zst -o /tmp/restored.c",
            source="https://github.com/facebook/zstd",
            version="1.6.0-r1",
            variant="upstream",
            check=f'test "$(sha256sum /tmp/restored.c)" = "{expected}  /tmp/restored.c"',
        )
