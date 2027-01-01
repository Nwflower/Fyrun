"""Enforce crate license isolation, Rootstock PROVENANCE.md table, GPLv3 text, and notices."""
import re
import tomllib
from pathlib import PurePosixPath

ROOTSTOCK_DIR = "crates/fyrun-rootstock"
ROOTSTOCK_SRC = f"{ROOTSTOCK_DIR}/src/"
ROOTSTOCK_LICENSE = f"{ROOTSTOCK_DIR}/LICENSE"
PROVENANCE_PATH = f"{ROOTSTOCK_DIR}/PROVENANCE.md"
NOTICES_PATH = "THIRD_PARTY_NOTICES.md"

REQUIRED_COLUMNS = (
    "本地路径",
    "来源仓库/路径",
    "完整提交",
    "实验代码原始声明",
    "参考加速器许可",
    "本次采用许可",
    "状态",
    "改动或独立实现证据",
)
ALLOWED_STATUS = {"引入", "改写", "已独立重写"}
ALLOWED_DECL_TOKENS = (
    "AGPL-3.0-only",
    "GPL-2.0-or-later OR LGPL-3.0-or-later",
    "N/A",
)
ALLOWED_REF_TOKENS = (
    "GPL-2.0-or-later OR LGPL-3.0-or-later",
    "GPL-2.0-or-later",
    "无",
)
HEX40 = re.compile(r"^[0-9a-f]{40}$")
FORBIDDEN_SPDX = re.compile(
    r"SPDX-License-Identifier:\s*(?:GPL-2\.0-only|LGPL-2\.[01]-only|APSL)",
    re.IGNORECASE,
)
OUTSIDE_GPL_SPDX = re.compile(
    r"SPDX-License-Identifier:\s*(?:GPL|LGPL)-",
    re.IGNORECASE,
)
FORBIDDEN_QEMU_MARKERS = (
    "qemu/osdep.h",
    "qemu/main-loop.h",
    "QEMU_COPYRIGHT",
)
REQUIRED_NOTICE_TOKENS = (
    "fyrun-rootstock",
    "GPL-3.0-only",
    "Copyright (C) 2026 Anees Iqbal",
    "GPL-2.0-or-later OR LGPL-3.0-or-later",
    "accel/rootstock",
    "rootstock-lab",
)
GPLV3_REQUIRED_MARKERS = (
    "GNU GENERAL PUBLIC LICENSE",
    "Version 3, 29 June 2007",
    "END OF TERMS AND CONDITIONS",
)


def _strip_ticks(value):
    text = value.strip()
    if len(text) >= 2 and text[0] == "`" and text[-1] == "`":
        return text[1:-1].strip()
    return text


def _parse_provenance_table(text):
    rows = []
    header = None
    for lineno, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line.startswith("|") or not line.endswith("|"):
            continue
        cells = [cell.strip() for cell in line.strip("|").split("|")]
        if header is None:
            header = tuple(cells)
            continue
        if all(set(cell) <= {"-", ":", " "} and "-" in cell for cell in cells):
            continue
        rows.append((lineno, cells))
    return header, rows


def _check_manifests(ws):
    for name in ws.files:
        path = PurePosixPath(name)
        if len(path.parts) != 3 or path.parts[0] != "crates" or path.name != "Cargo.toml":
            continue
        disk = ws.root / name
        if not disk.is_file():
            continue
        try:
            data = tomllib.loads(disk.read_text(encoding="utf-8-sig"))
        except tomllib.TOMLDecodeError as exc:
            yield f"{name}: invalid TOML: {exc}"
            continue
        pkg = data.get("package", {})
        crate = path.parts[1]
        lic = pkg.get("license")
        if crate == "fyrun-rootstock":
            if lic != "GPL-3.0-only":
                yield f'{name}: fyrun-rootstock must declare license = "GPL-3.0-only"'
            if pkg.get("publish") is not False:
                yield f"{name}: fyrun-rootstock must declare publish = false"
        elif lic is not None and lic != "AGPL-3.0-only" and lic != {"workspace": True}:
            yield f"{name}: crate outside fyrun-rootstock must use workspace AGPL-3.0-only license"


def _check_outside_sources(ws):
    for name in ws.files:
        if not name.endswith(".rs") or name.startswith(ROOTSTOCK_SRC):
            continue
        disk = ws.root / name
        if not disk.is_file():
            continue
        head = "\n".join(disk.read_text(encoding="utf-8-sig").splitlines()[:15])
        if OUTSIDE_GPL_SPDX.search(head):
            yield f"{name}: GPL/LGPL SPDX header is forbidden outside {ROOTSTOCK_DIR}"


def _check_rootstock_license_file(ws):
    lic_disk = ws.root / ROOTSTOCK_LICENSE
    if ROOTSTOCK_LICENSE not in ws.files or not lic_disk.is_file():
        yield f"{ROOTSTOCK_LICENSE}: missing full GPLv3 license text for {ROOTSTOCK_DIR}"
        return
    text = lic_disk.read_text(encoding="utf-8-sig")
    if len(text) < 30000 or not all(marker in text for marker in GPLV3_REQUIRED_MARKERS):
        yield f"{ROOTSTOCK_LICENSE}: must contain complete verbatim GNU GPLv3 license text"


def _check_rootstock_provenance(ws):
    rootstock_files = [
        name for name in ws.files
        if name.startswith(f"{ROOTSTOCK_DIR}/") and (ws.root / name).is_file()
    ]
    if not rootstock_files:
        return

    yield from _check_rootstock_license_file(ws)

    for name in rootstock_files:
        if name.lower().endswith((".c", ".h", ".cc", ".cpp")):
            yield f"{name}: C/C++ source files (including QEMU accel files) are forbidden"

    prov_disk = ws.root / PROVENANCE_PATH
    if PROVENANCE_PATH not in ws.files or not prov_disk.is_file():
        yield f"{PROVENANCE_PATH}: missing required provenance table for {ROOTSTOCK_DIR}"
        return

    header, rows = _parse_provenance_table(prov_disk.read_text(encoding="utf-8-sig"))
    if header != REQUIRED_COLUMNS:
        yield f"{PROVENANCE_PATH}: expected columns {list(REQUIRED_COLUMNS)}, got {list(header or ())}"
        return

    src_files = sorted(
        name for name in rootstock_files
        if name.startswith(ROOTSTOCK_SRC) and name.endswith(".rs")
    )
    seen = {}
    for lineno, cells in rows:
        if len(cells) != len(REQUIRED_COLUMNS):
            yield f"{PROVENANCE_PATH}:{lineno}: expected {len(REQUIRED_COLUMNS)} columns"
            continue
        local, upstream, commit, orig_decl, ref_lic, adopted, status, evidence = (
            _strip_ticks(cell) for cell in cells
        )
        if not local.startswith(ROOTSTOCK_SRC) or not local.endswith(".rs"):
            yield f"{PROVENANCE_PATH}:{lineno}: invalid local path {local!r}"
        elif local in seen:
            yield f"{PROVENANCE_PATH}:{lineno}: duplicate provenance entry for {local}"
        else:
            seen[local] = (upstream, orig_decl, status)
        if not HEX40.match(commit):
            yield f"{PROVENANCE_PATH}:{lineno}: commit must be a full 40-char lowercase hex SHA"
        if "GPL-2.0-only" in orig_decl or "LGPL-2.1-only" in orig_decl:
            yield f"{PROVENANCE_PATH}:{lineno}: forbidden original license declaration {orig_decl!r}"
        if not any(token in orig_decl for token in ALLOWED_DECL_TOKENS):
            yield f"{PROVENANCE_PATH}:{lineno}: unrecognized original license declaration {orig_decl!r}"
        if "GPL-2.0-only" in ref_lic or not any(token in ref_lic for token in ALLOWED_REF_TOKENS):
            yield f"{PROVENANCE_PATH}:{lineno}: invalid reference accelerator license {ref_lic!r}"
        if adopted != "GPL-3.0-only":
            yield f"{PROVENANCE_PATH}:{lineno}: adopted license must be GPL-3.0-only"
        if status not in ALLOWED_STATUS:
            yield f"{PROVENANCE_PATH}:{lineno}: invalid status {status!r}"
        if not evidence:
            yield f"{PROVENANCE_PATH}:{lineno}: missing provenance evidence"
        lower_up = upstream.lower()
        if "qemu" in lower_up or "accel/rootstock" in lower_up:
            yield f"{PROVENANCE_PATH}:{lineno}: direct QEMU upstream path is forbidden ({upstream})"
        if status == "引入":
            if "monitor_abi.h" not in lower_up or "GPL-2.0-or-later OR LGPL-3.0-or-later" not in orig_decl:
                yield (
                    f"{PROVENANCE_PATH}:{lineno}: imported files must come from dual-licensed "
                    "Rootstock only"
                )

    for missing in sorted(set(src_files) - set(seen)):
        yield f"{PROVENANCE_PATH}: missing provenance row for {missing}"
    for extra in sorted(set(seen) - set(src_files)):
        yield f"{PROVENANCE_PATH}: stale provenance row for absent file {extra}"

    for name in src_files:
        text = (ws.root / name).read_text(encoding="utf-8-sig")
        head = "\n".join(text.splitlines()[:10])
        if "SPDX-License-Identifier: GPL-3.0-only" not in head:
            yield f"{name}: missing GPL-3.0-only SPDX header in first 10 lines"
        if FORBIDDEN_SPDX.search(text):
            yield f"{name}: forbidden SPDX license identifier"
        for marker in FORBIDDEN_QEMU_MARKERS:
            if marker in text:
                yield f"{name}: forbidden QEMU source marker {marker!r}"
        info = seen.get(name)
        if info and "monitor_abi.h" in info[0].lower():
            if "Copyright (C) 2026 Anees Iqbal" not in head:
                yield f"{name}: must preserve upstream Rootstock copyright notice in header"
            if "GPL-2.0-or-later OR LGPL-3.0-or-later" not in head:
                yield f"{name}: must preserve original dual-license SPDX in header"

    notices_disk = ws.root / NOTICES_PATH
    if NOTICES_PATH not in ws.files or not notices_disk.is_file():
        yield f"{NOTICES_PATH}: missing third-party notices file"
        return
    notices = notices_disk.read_text(encoding="utf-8-sig")
    for token in REQUIRED_NOTICE_TOKENS:
        if token not in notices:
            yield f"{NOTICES_PATH}: missing required Rootstock notice entry {token!r}"


def check(ws):
    yield from _check_manifests(ws)
    yield from _check_outside_sources(ws)
    yield from _check_rootstock_provenance(ws)
