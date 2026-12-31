"""Prepare a private, pinned Alpine ARM64 OpenBLAS SGEMM adapter."""

import argparse
from toolchain import llvm
import re
import subprocess
import tarfile

from fixture import CACHE, HERE, atomic, digest, load, save
from fetch import fetch

OUT = CACHE / "numerics"
APKS = {
    "openblas-0.3.28-r0.apk": (
        "community",
        "bf19ba1d7fe529d5f0a92fe6ff5438d894db3f099fce8915c2dfa0554c228606",
    ),
    "openblas-dev-0.3.28-r0.apk": (
        "community",
        "d5305648f5c6ef73a5d2aec81590bc3509aaac373a327d1df76768f92e46e020",
    ),
    "libgfortran-14.2.0-r6.apk": (
        "main",
        "43d3f3d4d0e09cfd6739761356f62b7e87aed5600c2b0dffef1af263441cef97",
    ),
}
BASE = "https://mirrors.tuna.tsinghua.edu.cn/alpine/v3.22/"
# Pinned musl ELF ABI and OpenBLAS 0.3.28 ARMV8 kernel signature. The thin
# trampoline forwards every call, counting distinct threads, never GEMM data.
INCLUDES = r"""
#define _GNU_SOURCE
#include "cblas.h"
#include <dlfcn.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
"""
ARM_HOOK = r"""static _Atomic int workers;
static _Thread_local int seen;
typedef int kernel_fn(long,long,long,float,float*,float*,float*,long);
static kernel_fn *original;
int sgemm_kernel(long m,long n,long k,float a,float *x,float *y,float *z,long ld){
    if (!seen && m >= 8 && n >= 8 && k >= 8) {
        seen = 1;
        atomic_fetch_add_explicit(&workers,1,memory_order_relaxed);
    }
    return original(m,n,k,a,x,y,z,ld);
}
"""
MAIN = r"""int main(int argc,char **argv){
    if(argc != 3) return 1;
    int n=atoi(argv[1]), threads=atoi(argv[2]);
    if(n<8 || n>2048 || threads<1 || threads>64) return 2;
    size_t count=(size_t)n*n;
    float *a=malloc(count*sizeof(float)), *b=malloc(count*sizeof(float)), *c=malloc(count*sizeof(float));
    if(!a || !b || !c || fread(a,4,count,stdin)!=count || fread(b,4,count,stdin)!=count || fgetc(stdin)!=EOF) return 3;
"""
ARM_CHECK = r"""    original=(kernel_fn*)dlsym(RTLD_NEXT,"sgemm_kernel");
    Dl_info lib;
    if(!original || !dladdr((void*)original,&lib) || !strstr(lib.dli_fname,"libopenblas.so.3")) return 4;
    if(!(getauxval(AT_HWCAP)&HWCAP_ASIMD)) return 5;
"""
GEMM = r"""    openblas_set_num_threads(threads);
    cblas_sgemm(CblasRowMajor,CblasNoTrans,CblasNoTrans,n,n,n,1.0f,a,n,b,n,0.0f,c,n);
"""
ARM_REPORT = r"""    printf("BLAS %s core=%s n=%d threads=%d workers=%d ASIMD=1 lib=%s\n",
        openblas_get_config(), openblas_get_corename(),n,openblas_get_num_threads(),
        atomic_load(&workers),lib.dli_fname);
    if(openblas_get_num_threads()!=threads || atomic_load(&workers)!=threads) return 6;
"""
OUTPUT = r"""    FILE *f=fopen("/tmp/sgemm.out","wb");
    if(!f || fwrite(c,4,count,f)!=count || fclose(f))return 7;
    return 0;
}
"""


ADAPTER = INCLUDES + ARM_HOOK + MAIN + ARM_CHECK + GEMM + ARM_REPORT + OUTPUT
X86_ADAPTER = (
    INCLUDES
    + MAIN
    + GEMM
    + r"""
    printf("BLAS %s core=%s n=%d threads=%d\n", openblas_get_config(),
           openblas_get_corename(),n,openblas_get_num_threads());
    if(threads!=1 || openblas_get_num_threads()!=threads) return 6;
"""
    + OUTPUT
)


def extract(path, source, name):
    with tarfile.open(path, ignore_zeros=True) as f:
        atomic(OUT / name, f.extractfile(source).read())


def prepare(offline):
    OUT.mkdir(parents=True, exist_ok=True)
    apks = {}
    for name, (section, expected) in APKS.items():
        url = BASE + section + "/aarch64/" + name
        path = OUT / name
        if offline and not path.is_file():
            raise FileNotFoundError(path)
        fetch(url, path, expected)
        apks[name] = {"url": url, "sha256": expected}
    extract(
        OUT / "openblas-0.3.28-r0.apk", "usr/lib/libopenblas_armv8p-r0.3.28.so", "libopenblas.so.3"
    )
    extract(OUT / "libgfortran-14.2.0-r6.apk", "usr/lib/libgfortran.so.5.0.0", "libgfortran.so.5")
    for h in ("openblas_config.h", "cblas.h"):
        extract(OUT / "openblas-dev-0.3.28-r0.apk", "usr/include/" + h, h)
    pkg = load(HERE / "packages.lock.json")["musl"]
    path = CACHE / ("musl-" + pkg["V"] + ".apk")
    if digest(path) != pkg["sha256"]:
        raise ValueError(path)
    extract(path, "lib/ld-musl-aarch64.so.1", "libc.so")
    atomic(OUT / "bridge.c", ADAPTER.encode())
    subprocess.run(
        [
            llvm("clang"),
            "--target=aarch64-linux-musl",
            "--sysroot=" + str(CACHE / "sys"),
            "-O2",
            "-mno-outline-atomics",
            "-c",
            "bridge.c",
            "-o",
            "bridge.o",
        ],
        cwd=OUT,
        check=True,
    )
    subprocess.run(
        [
            llvm("ld.lld"),
            "-m",
            "aarch64elf",
            "--dynamic-linker=/lib/ld-musl-aarch64.so.1",
            "--export-dynamic-symbol=sgemm_kernel",
            "-o",
            "sgemm",
            CACHE / "sys/usr/lib/crt1.o",
            "bridge.o",
            "libopenblas.so.3",
            "libc.so",
        ],
        cwd=OUT,
        check=True,
    )
    asm = subprocess.check_output(
        [llvm("llvm-objdump"), "-d", "--disassemble-symbols=sgemm_kernel", "libopenblas.so.3"],
        cwd=OUT,
        text=True,
    )
    ops = [line.strip() for line in asm.splitlines() if re.search(r"\bfmla\s+v\d+\.4s", line)]
    if not ops:
        raise RuntimeError("OpenBLAS SGEMM kernel lacks AArch64 NEON FMLA")
    save(
        OUT / "manifest.json",
        dict(
            sources=apks,
            kernel="sgemm_kernel",
            neon_instructions=len(ops),
            first_fmla=ops[0],
            files={
                name: digest(OUT / name)
                for name in ("bridge.c", "libopenblas.so.3", "libgfortran.so.5", "sgemm")
            },
        ),
    )


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--offline", action="store_true")
    prepare(ap.parse_args().offline)
