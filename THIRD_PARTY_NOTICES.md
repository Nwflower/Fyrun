# Third-Party Notices

**FyRun（符译）** (`fyrun`) is licensed under **`AGPL-3.0-only`** (see
[LICENSE](LICENSE)) with contributor licensing governed by
[CONTRIBUTING.md](CONTRIBUTING.md).

## Direct Third-Party Rust Dependencies

All direct third-party dependencies used by FyRun are permissive open-source
libraries:

| Library | License | Purpose |
| --- | --- | --- |
| `serde` / `serde_json` | `MIT OR Apache-2.0` | Control plane messages, declarative JSON tuning profiles, and structured reports |
| `smoltcp` | `0BSD` | User-mode IPv4/IPv6, DHCP, DNS, and NAT networking stack |
| `windows-sys` | `MIT OR Apache-2.0` | Windows hypervisor, asynchronous I/O, windowing, audio, and OS primitives |

Exact versions and checksums for all transitive dependencies are pinned in the
workspace lockfile.

## Optional Runtime Graphics Libraries (External ABI Boundary)

FyRun contains no vendored third-party GPL, LGPL, APSL, or proprietary source
code and does not statically link external GPU renderers. Optional host graphics
acceleration libraries are loaded dynamically only when explicitly selected by
the user at runtime:

- **External `reims-vgpu` runtime library** (`LGPL-3.0-or-later`, separate
  project): loaded dynamically only when explicitly supplied via the runtime
  configuration option for `reims-vgpu`.
- **VirGL 3D renderer** (`virglrenderer`): loaded dynamically only when the
  VirGL graphics backend is explicitly requested (or available in automatic
  selection mode).

## Clean-Room & External Extension Policy

- Third-party GPL-only, AGPL-only, LGPL-only, APSL, proprietary, or unlicensed
  source code may not be copied into FyRun.
- Community hardware extensions integrate strictly out of process or through
  declarative JSON tuning profiles rather than in-process core plugins.
