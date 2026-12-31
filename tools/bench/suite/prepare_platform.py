"""Pinned Alpine executables. No package installation or networking at run time."""

from pathlib import Path
from fetch import fetch
from fixture import HERE, CACHE, load


def prepare():
    (CACHE / "platform").mkdir(exist_ok=True, parents=True)
    for pkg in load(HERE / "platform.lock.json").values():
        fetch(pkg["url"], CACHE / "platform" / Path(pkg["url"]).name, pkg["sha256"])


if __name__ == "__main__":
    prepare()
