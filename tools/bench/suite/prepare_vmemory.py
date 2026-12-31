"""Pin and build the Linux v6.12 MM kselftest selections for a Linux guest."""

import hashlib
import json
from build import compile_static
import urllib.request
from pathlib import Path

from fixture import CACHE

ROOT = CACHE / "vmemory"
RAW = "https://raw.githubusercontent.com/torvalds/linux/v6.12/tools/testing/selftests/"
SOURCES = {
    "mm/mremap_dontunmap.c": "9796ea11348a2f40b8875655901163fe6ede92444c0c7d37b49430c765656c14",
    "mm/cow.c": "71ec1730dd6cae5d9406242ba6aba76032dbadc3677dc2e6f80c0351f266a2ee",
    "kselftest.h": "5d5720da5593490c7260d867904531b48230a4868798dcb4b34df8039a7be609",
}


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def pinned(name):
    path = ROOT / Path(name).name
    if path.exists():
        data = path.read_bytes()
    else:
        with urllib.request.urlopen(RAW + name, timeout=45) as response:
            data = response.read()
    if hashlib.sha256(data).hexdigest() != SOURCES[name]:
        raise ValueError(f"Upstream hash mismatch: {name}")
    if not path.exists():
        path.write_bytes(data)
    return data.decode("utf-8")


def change(source, old, new):
    if source.count(old) != 1:
        raise ValueError(f"Unexpected kselftest source at {old}")
    return source.replace(old, new)


def section(source, start, stop):
    first = source.index(start)
    return source[first : source.index(stop, first)]


# The upstream programs are functional suites. Select one fixed mapping per case.
# Keep all data and kernel counters in guest memory until the test has completed.
COUNTERS = r"""
#include <stdbool.h>
#include <sys/resource.h>
#include <sys/wait.h>

static long faults(void)
{
    struct rusage usage;
    if (getrusage(RUSAGE_SELF, &usage)) ksft_exit_fail_msg("getrusage failed\n");
    return usage.ru_minflt;
}

static void base_pages(void *addr, size_t size)
{
    /* EINVAL is expected if the kernel lacks transparent huge pages. */
    if (madvise(addr, size, MADV_NOHUGEPAGE) < 0 && errno != EINVAL)
        ksft_exit_fail_msg("MADV_NOHUGEPAGE failed\n");
}
"""
MAIN = r"""
int main(int argc, char **argv)
{
    if (argc != 2) return 1;
    unsigned long n = strtoul(argv[1], NULL, 10);
    if (!n || n > 8192) return 1;
    page_size = sysconf(_SC_PAGESIZE);
    if (page_size < 4096 || page_size > 65536) return 1;
    page_buffer = mmap(NULL, page_size, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    BUG_ON(page_buffer == MAP_FAILED, "page_buffer");
    ksft_print_header();
    ksft_set_plan(1);
    fflush(stdout);
    RUN_CASE
    BUG_ON(munmap(page_buffer, page_size), "page_buffer unmap");
    ksft_finished();
}
"""


def sources():
    pinned("kselftest.h")
    remap = pinned("mm/mremap_dontunmap.c")
    cow = pinned("mm/cow.c")
    header = remap[: remap.index("// Try a simple operation")]
    # The musl sysroot has the Linux mremap flags in sys/mman.h.
    header = header.replace("#include <linux/mman.h>", "").replace("../kselftest.h", "kselftest.h")
    header += COUNTERS
    header += section(remap, "static int check_region_contains_byte", "// this test validates")
    test = section(remap, "static void mremap_dontunmap_simple()", "// This test validates")
    test = change(
        test, "mremap_dontunmap_simple()", "mremap_dontunmap_simple(unsigned long num_pages)"
    )
    test = change(test, "unsigned long num_pages = 5;", "long first, moved, refault;")
    test = change(
        test,
        "memset(source_mapping,",
        """base_pages(source_mapping, num_pages * page_size);
    first = faults();
    memset(source_mapping,""",
    )
    test = change(
        test,
        "// Try to just move",
        """first = faults() - first;
    // Try to just move""",
    )
    test = change(
        test,
        "BUG_ON(check_region_contains_byte\n\t       (source_mapping,",
        "moved = faults();\n    BUG_ON(check_region_contains_byte\n\t       (source_mapping,",
    )
    test = change(
        test,
        "BUG_ON(munmap(dest_mapping,",
        r"""refault = faults() - moved;
    printf("VMEM remap pages=%lu page_bytes=%lu write_minflt=%ld refill_minflt=%ld\n",
           num_pages, page_size, first, refault);
    BUG_ON(first < (long)num_pages || refault < (long)num_pages, "missing page faults");
    BUG_ON(munmap(dest_mapping,""",
    )
    yield "faults", header + test + MAIN.replace("RUN_CASE", "mremap_dontunmap_simple(n);")

    # Preserve the upstream two-pipe handshake and parent-write isolation check.
    # Add a verified child write before acknowledging readiness, so both directions
    # are checked while the other process still owns the original mapping.
    test = section(cow, "struct comm_pipes {", "static int child_vmsplice_memcmp_fn")
    test += section(cow, "typedef int (*child_fn)", "static void test_cow_in_parent_mprotect")
    test = change(
        test,
        "/* Backup the original content. */",
        r"""
    if (!old || check_region_contains_byte(mem, size, 0x31)) return 1;
    long before = faults();
    memset(mem, 0x5a, size);
    long delta = faults() - before;
    if (check_region_contains_byte(mem, size, 0x5a) || delta < (long)(size / page_size))
        return 2;
    printf("VMEM child pages=%zu page_bytes=%lu cow_minflt=%ld\n",
           size / page_size, page_size, delta);
    /* Backup the child's private content. */""",
    )
    test = change(test, "return memcmp(old, mem, size);", "return memcmp(old, mem, size) != 0;")
    test = change(
        test,
        "exit(fn(mem, size, &comm_pipes));",
        """close(comm_pipes.parent_ready[1]);
        exit(fn(mem, size, &comm_pipes));""",
    )
    test = change(
        test,
        "while (read(comm_pipes->parent_ready[0], &buf, 1) != 1)\n\t\t;",
        "if (read(comm_pipes->parent_ready[0], &buf, 1) != 1) return 3;",
    )
    test = change(
        test,
        "while (read(comm_pipes.child_ready[0], &buf, 1) != 1)\n\t\t;",
        r"""
    close(comm_pipes.child_ready[1]);
    if (read(comm_pipes.child_ready[0], &buf, 1) != 1)
        ksft_exit_fail_msg("child failed before isolation check\n");
    if (check_region_contains_byte(mem, size, 0x31))
        ksft_exit_fail_msg("child write leaked into parent\n");""",
    )
    test = change(
        test,
        "memset(mem, 0xff, size);",
        r"""memset(mem, 0xff, size);
    if (check_region_contains_byte(mem, size, (char)0xff))
        ksft_exit_fail_msg("parent write failed\n");""",
    )
    test = change(
        test,
        "\n\twait(&ret);\n\tif (WIFEXITED(ret))",
        r"""
    if (wait(&ret) < 0) ksft_exit_fail_msg("wait failed\n");
    if (WIFEXITED(ret))""",
    )
    test = change(test, "No leak from parent into child", "parent and child isolated")
    run = r"""
    size_t size = n * page_size;
    char *mem = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
    BUG_ON(mem == MAP_FAILED, "mmap");
    base_pages(mem, size);
    memset(mem, 0x31, size);
    test_cow_in_parent(mem, size, false);
    BUG_ON(munmap(mem, size), "munmap");"""
    yield (
        "cow",
        cow[: cow.index("#define _GNU_SOURCE")] + header + test + MAIN.replace("RUN_CASE", run),
    )


def prepare(cache=CACHE, target="aarch64-linux-musl", emulation="aarch64elf"):
    root = cache / "vmemory"
    root.mkdir(exist_ok=True, parents=True)
    ROOT.mkdir(exist_ok=True, parents=True)
    manifest = {"sources": SOURCES, "target": target, "artifacts": {}}
    for group, source in sources():
        src = root / f"{group}_selected.c"
        src.write_bytes(source.encode("utf-8"))
        compile_static(cache, root / group, [src], target, emulation, ["-I", str(ROOT)])
        manifest["artifacts"][group] = dict(source_sha256=digest(src), sha256=digest(root / group))
    (root / "manifest.json").write_text(
        json.dumps(manifest, indent=2, sort_keys=True), encoding="utf-8"
    )


if __name__ == "__main__":
    prepare()
