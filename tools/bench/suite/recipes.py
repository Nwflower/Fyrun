"""Fixture building, lookup and replay. An explicit recipe is trusted guest code."""

import re
import policy
from pathlib import Path

from fixture import (
    CACHE,
    DATA,
    HERE,
    Plan,
    canonical,
    describe,
    digest,
    load,
    save,
    seal,
    sha,
)


def recipe(path, level, cores):
    path = Path(path).resolve()
    doc = load(path)
    if doc.get("schema") != 1 or not doc.get("cases"):
        raise ValueError("empty or invalid recipe")
    p = Plan(level, cores)
    p.current = "custom"
    p.packages(*doc.get("packages", []))
    for item in doc.get("files", []):
        src = (path.parent / item["path"]).resolve()
        if not src.is_relative_to(path.parent) or digest(src) != item["sha256"]:
            raise ValueError("untrusted or changed input: " + str(src))
        p.file(item["guest"], src.read_bytes(), 0o755 if item.get("executable") else 0o644)
    for action in doc.get("setup", []):
        p.setup(action)
    for j in doc["cases"]:
        p.case(**j)
    policy.check_budget(p.jobs)
    return p


def build(
    level, cores, only=(), custom=None, refresh=False, cycle=None, profile="auto", arch="arm64"
):
    if arch == "x86_64" and (custom or profile == "rpi"):
        raise ValueError("x86_64 requires built-in Linux virt workloads")
    if custom:
        if only:
            raise ValueError("select a custom recipe or built-in groups")
        return seal(recipe(custom, level, cores), profile)
    # Cache the immutable manifest and initramfs together. A hit never rebuilds a Git tree.
    deps = [
        HERE / n
        for n in ("fixture.py", "recipes.py", "policy.py", "guest.sh", "packages.lock.json")
    ]
    deps += sorted((HERE / "workloads").glob("*.py"))
    cache = CACHE / arch if arch == "x86_64" else CACHE
    if arch == "x86_64":
        deps.append(HERE / "x86_64.lock.json")
    deps += [
        cache / n for n in ("speedtest", "osbench/hackbench", "osbench/memtester", "sqlite3.c")
    ]
    deps += sorted(cache.glob("*.whl"))
    deps += [HERE / "platform.lock.json", *sorted(cache.glob("*/manifest.json"))]
    key = sha(
        canonical(
            [
                arch,
                level,
                cores,
                sorted(only),
                profile,
                cycle % len(policy.ROTATION) if cycle is not None else None,
                [
                    (
                        str(f.relative_to(HERE if f.is_relative_to(HERE) else DATA).as_posix()),
                        digest(f),
                    )
                    for f in deps
                    if f.is_file()
                ],
            ]
        )
    )
    index = CACHE / "indexes" / (key + ".json")
    if not refresh and index.exists():
        return find(load(index)["fixture"])
    d = seal(describe(level, cores, only, cycle, arch), profile)
    save(index, dict(fixture=d.name))
    return d


def find(prefix):
    if not re.fullmatch("[0-9a-f]{8,64}", prefix):
        raise ValueError("expected fixture ID")
    matches = list((DATA / "fixtures").glob(prefix + "*"))
    if len(matches) != 1:
        raise ValueError("unknown or ambiguous fixture")
    return matches[0]
