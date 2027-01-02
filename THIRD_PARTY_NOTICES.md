# Third-Party Notices

**FyRun（符译）** (`fyrun`) core engine is licensed under **`AGPL-3.0-only`**
(see [LICENSE](LICENSE)) with contributor licensing governed by
[CONTRIBUTING.md](CONTRIBUTING.md).

## Direct Third-Party Rust Dependencies

All direct third-party crates depended on by FyRun are permissive open-source
libraries:

| Library | License | Purpose |
| --- | --- | --- |
| `serde` / `serde_json` | `MIT OR Apache-2.0` | Control plane messages, declarative JSON tuning profiles, and structured reports |
| `smoltcp` | `0BSD` | User-mode IPv4/IPv6, DHCP, DNS, and NAT networking stack |
| `windows-sys` | `MIT OR Apache-2.0` | Windows hypervisor, asynchronous I/O, windowing, audio, and OS primitives |

Exact versions and checksums for all transitive dependencies are pinned in the
workspace lockfile.

## Optional Rootstock Monitor Backend (`GPL-3.0-only` Exception)

Under the narrow, temporary Rootstock exception in D006, the isolated workspace
crate `crates/fyrun-rootstock` is licensed under **`GPL-3.0-only`** and is
excluded from FyRun's CLA relicensing scope.

- **Build & Licensing Boundary**: `crates/fyrun-rootstock` is linked into the
  `fyrun` CLI only on Windows x86-64 when the `rootstock` Cargo feature is
  enabled (enabled by default on Windows x86-64; disable with
  `--no-default-features` to build and run pure `AGPL-3.0-only` binaries
  without `fyrun-rootstock`). Full GNU GPLv3 text is stored in
  [crates/fyrun-rootstock/LICENSE](crates/fyrun-rootstock/LICENSE). Any binary
  built with the `rootstock` feature is distributed under the combined mixed
  license **`AGPL-3.0-only AND GPL-3.0-only`** and is excluded from CLA
  relicensing.
- **Rootstock ABI Definition**: `crates/fyrun-rootstock/src/abi.rs` is derived
  from Rootstock `0.1.0-beta.7` (`include/monitor_abi.h`, ABI v8, commit
  `5078370405c78cb8b994d14d507a5378e6e9f34a`), `Copyright (C) 2026 Anees Iqbal`,
  originally dual-licensed under `GPL-2.0-or-later OR LGPL-3.0-or-later` and
  adopted here under `GPL-3.0-only`.
- **Lab & Reference Accelerator Provenance**: The Windows WHP host wiring in
  `crates/fyrun-rootstock` was adapted from project-owned lab code
  (`rootstock-lab`, commit `be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc`, package
  license originally declared `AGPL-3.0-only`) and placed into this crate under
  `GPL-3.0-only` without copying QEMU source code. Because the initial lab
  prototype consulted local `accel/rootstock` reference files licensed under
  `GPL-2.0-or-later` (upstream commit unverified offline / 未核实), the entire
  crate is isolated under `GPL-3.0-only` and tracked file-by-file in
  `crates/fyrun-rootstock/PROVENANCE.md`.
- **External Monitor Binary (`rootstock.bin`)**: No `rootstock.bin` binary is
  committed to this repository. Users supply a trusted binary at runtime via
  `--monitor <path>` or via runtime bundles packaged with license, version, and
  corresponding source information.

## Optional Runtime Graphics Libraries (External ABI Boundary)

FyRun does not statically link external GPU renderers. Optional host graphics
acceleration libraries are loaded dynamically only when explicitly selected by
the user at runtime:

- **External `reims-vgpu` runtime library** (`LGPL-3.0-or-later`, separate
  project): loaded dynamically only when explicitly supplied via the runtime
  configuration option for `reims-vgpu`.
- **VirGL 3D renderer** (`virglrenderer`): loaded dynamically only when the
  VirGL graphics backend is explicitly requested (or available in automatic
  selection mode).

A Q35 runtime also distributes the x86 guest graphics bundles Graft,
ReimsGraphics and RgfxGate from the same reims-go/reims-vgpu revision as the
host DLL. These separate guest components are GPL-2.0-or-later OR
LGPL-3.0-or-later. See share/x86/SOURCE.txt for the exact source revision,
share/x86/LICENSE, share/x86/guest/graft/LICENSE and share/x86/LICENSES for
the notices and terms. The FyRun source archive covers FyRun itself.

## Clean-Room & External Extension Policy

- Except for the narrow, audited `crates/fyrun-rootstock` crate documented
  above, third-party GPL-only, AGPL-only, LGPL-only, APSL, proprietary, or
  unlicensed source code may not be copied into FyRun.
- Community hardware extensions integrate strictly out of process or through
  declarative JSON tuning profiles rather than in-process core plugins.
