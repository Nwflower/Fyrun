"""Linux v6.12 MM kselftest cases, with fixed page counts and guest fault evidence."""

import fixture
import hashlib
import json


SOURCE = "https://github.com/torvalds/linux/blob/v6.12/tools/testing/selftests/mm/"
PAGES = {"quick": 256, "standard": 1024, "full": 4096}
CASES = {
    "faults": (
        "mremap_dontunmap.c",
        "mremap_dontunmap_simple",
        "remap",
        "write_minflt refill_minflt",
    ),
    "cow": ("cow.c", "parent and child isolated", "child", "cow_minflt"),
}


def register(plan):
    for group, (filename, result, label, counters) in CASES.items():
        if not plan.want(group):
            continue
        pages = PAGES[plan.level]
        root = plan.cache / "vmemory"
        manifest = json.loads((root / "manifest.json").read_text("utf8"))
        hashes = manifest["artifacts"][group]
        data = (root / group).read_bytes()
        if (
            not fixture.guest_elf(plan, data)
            or hashlib.sha256(data).hexdigest() != hashes["sha256"]
        ):
            raise ValueError("Invalid MM executable. Run prepare_vmemory.py.")
        exe = f"/opt/vmemory/{group}"
        plan.file(exe, data, mode=0o755)
        log = f"/tmp/vmemory_{group}.log"
        pattern = f"^VMEM {label} pages={pages} page_bytes=[1-9][0-9]*"
        pattern += "".join(f" {key}=[1-9][0-9]*" for key in counters.split())
        plan.case(
            "linux_" + group,
            f"{exe} {pages} > {log} 2>&1 || {{ cat {log}; exit 1; }}",
            check=f"""cat {log}
grep -Eq '{pattern}$' {log}
grep -Fxq 'ok 1 {result}' {log}
grep -Fxq '# Totals: pass:1 fail:0 xfail:0 xpass:0 skip:0 error:0' {log}""",
            source=SOURCE + filename,
            version="Linux v6.12 kselftest mm",
            variant="adapted",
            group=group,
            pages=pages,
            upstream_sha256=manifest["sources"]["mm/" + filename],
            adapter_sha256=hashes["source_sha256"],
        )
