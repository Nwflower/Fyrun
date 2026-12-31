"""One real OpenBLAS call with exact results and actual kernel-worker evidence."""

import json
import struct
from hashlib import sha256

SIZES = {"quick": 256, "standard": 384, "full": 512}
SOURCE = "https://github.com/OpenMathLib/OpenBLAS/tree/v0.3.28"
VERSION = "OpenBLAS 0.3.28-r0 ARMV8 pthreads"


def matrices(n):
    # Periodic dense rows/columns enable an integer oracle for every output.
    # Values lie on a dyadic grid. All intermediate sums are exact binary32.
    a = [[(7 * i + 17 * k + 3 * i * k) % 23 - 11 for k in range(n)] for i in range(23)]
    b = [[(7 * k + 19 * j + 5 * k * j) % 29 - 14 for k in range(n)] for j in range(29)]
    ref = [[sum(x * y for x, y in zip(row, col)) for col in b] for row in a]

    def pack(xs):
        return struct.pack(f"<{n}f", *xs)

    left = b"".join(pack(v / 16 for v in a[i % 23]) for i in range(n))
    right = b"".join(pack(b[j % 29][k] / 16 for j in range(n)) for k in range(n))
    output = b"".join(pack(ref[i % 23][j % 29] / 256 for j in range(n)) for i in range(n))
    return left + right, sha256(output).hexdigest()


def register(plan):
    if not plan.want("blas"):
        return
    path = plan.cache / "numerics"
    manifest = json.loads((path / "manifest.json").read_text("utf8"))
    x86 = plan.arch == "x86_64"
    files = ("sgemm", "bridge.c")
    if x86:
        if manifest["target"] != "x86_64-linux-musl" or plan.cores != 1:
            raise ValueError("unverified x86_64 OpenBLAS configuration")
        plan.packages("openblas")
    elif manifest["kernel"] != "sgemm_kernel" or manifest["neon_instructions"] < 1:
        raise ValueError("unverified ARMV8 kernel")
    else:
        plan.packages("libgcc")
        files = ("libopenblas.so.3", "libgfortran.so.5", *files)
    for name in files:
        data = (path / name).read_bytes()
        if sha256(data).hexdigest() != manifest["files"][name]:
            raise ValueError("numerics payload changed: " + name)
        plan.file("/opt/blas/" + name, data, mode=0o755 if name == "sgemm" else 0o644)
    n, threads = SIZES[plan.level], plan.cores
    inputs, expected = matrices(n)
    plan.file("/opt/blas/matrices.f32", inputs)
    evidence = "" if x86 else f" workers={threads} ASIMD=1"
    plan.case(
        "openblas_sgemm",
        f"LD_LIBRARY_PATH=/opt/blas OPENBLAS_NUM_THREADS={threads} "
        f"/opt/blas/sgemm {n} {threads} </opt/blas/matrices.f32 >/tmp/sgemm.log "
        "|| { cat /tmp/sgemm.log; exit 1; }",
        check=(
            f'cat /tmp/sgemm.log\ngrep -Fq "n={n} threads={threads}{evidence}" '
            f'/tmp/sgemm.log\ntest "$(sha256sum /tmp/sgemm.out)" = "{expected}  /tmp/sgemm.out"'
        ),
        group="blas",
        source=SOURCE,
        version="OpenBLAS 0.3.28-r0 x86_64 pthreads" if x86 else VERSION,
        variant="adapted",
        dimensions=[n, n, n],
        input_sha256=sha256(inputs).hexdigest(),
        result_sha256=expected,
        threads=threads,
        provenance=manifest,
    )
