# Contributing to FyRun（符译）

Welcome! Before opening a pull request, please review the licensing,
architecture, quality guidelines, and Contributor License Agreement (CLA) below.

## 1. License & Clean-Room Originality

- **Project License**: **FyRun（符译）** (`fyrun`) is distributed publicly under
  **`AGPL-3.0-only`** ([LICENSE](LICENSE)).
- **Independent Process Boundary**: `Reims-Go` and other external host frontends
  fetch and invoke compiled `fyrun` binaries strictly across an independent OS
  process boundary (CLI, JSON-lines control RPC, virtual sockets, or out-of-process
  device protocols). Such independent-process invocation constitutes mere
  aggregation and does not alter the license of external frontends.
- **Clean-Room Originality**: Do not copy third-party GPL, AGPL, LGPL, APSL,
  proprietary, or unlicensed source code into FyRun. All core engine code must
  be clean-room original Rust, and any permissive third-party dependency must be
  recorded in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- **Zero Binary Assets**: Never commit operating system images, firmware
  binaries, disk images, or prebuilt dynamic libraries and executables.

## 2. Architecture & Quality Guidelines

- Follow the [workspace boundaries](docs/ARCHITECTURE.md). Keep CPU semantics,
  native code generation and board assembly in their owning packages. Put
  host system calls in the host, hypervisor or native graphics implementation.
- Name internal packages `fyrun-<domain>[-<implementation>]` and match the
  directory to the Cargo name. Use underscores in Rust imports. Prefer a
  module until there is a separate dependency boundary and a way to test it.
- Register new members and paths in the root manifest. Review normal and
  development edges in `tools/checks/check_dependencies.py` and test ownership
  in `tools/checks/check_test_targets.py`. Move a test with its behavior and
  update the mutation catalog when its source or exact test name changes.
- Run `python -B tools/checks/verify.py --tier full` before merging. Use
  `--tier l1 --base <commit>` for a focused check during development.
  Report skipped hardware and guest tests separately from compilation.
- For ARM64 performance changes, follow the [experiment checklist](tools/bench/README.md#arm64-架构实验).
  Include the hypothesis, paired results, correctness checks and decision in
  the PR. Keep unproven execution paths opt-in.
- Resolve runtime files from host configuration or OS paths. Production Rust
  sources must work without the build tree. Keep Cargo manifest paths in
  build scripts or test fixtures.
- Keep source files focused and readable, avoid unverified placeholders or
  silent panics in runtime paths, and ensure new features are covered by
  automated tests.
- Community hardware extensions should run strictly out of process, communicating
  over documented control RPC, virtual sockets, or declarative JSON tuning
  profiles rather than loading arbitrary dynamic plugins into the core engine.
- Before opening a pull request, verify formatting, lints, and tests on your
  host platform:

  ```powershell
  cargo fmt --all -- --check
  cargo clippy --locked --workspace --all-targets -- -D warnings
  cargo test --locked --workspace
  ```

---

## 3. Contributor License Agreement (CLA)

Thank you for your interest in contributing to **FyRun（符译）** ("the Project"),
maintained by the FyRun Copyright Holder ("Maintainer"). By submitting a pull
request, patch, issue attachment, or other original work ("Contribution") to
this repository, you agree to the following terms:

### 3.1 Definitions

- **"You"** means the individual or legal entity making a Contribution. If You
  are contributing on behalf of an employer or organization, You represent that
  You have authority to bind that entity to this Agreement.
- **"Contribution"** means any original work of authorship, including code,
  documentation, specifications, tests, or modifications intentionally
  submitted for inclusion in the Project.

### 3.2 Grant of Copyright & Relicensing Rights

Subject to the terms of this Agreement, You hereby grant to the Maintainer and
to recipients of software distributed by the Maintainer a **perpetual,
worldwide, non-exclusive, no-charge, royalty-free, irrevocable copyright
license** to reproduce, prepare derivative works of, publicly display, publicly
perform, sublicense, and distribute Your Contributions and such derivative
works in source or binary form.

Specifically, **You grant the Maintainer the unrestricted right to relicense
and distribute Your Contributions under any future license**, including:
- the GNU Affero General Public License v3.0 (`AGPL-3.0-only`) or any other
  open-source license; and
- alternative commercial, dual-license, or proprietary licensing agreements for
  future releases or enterprise distributions.

You retain full copyright ownership of Your Contributions and remain free to
use Your own Contributions elsewhere without restriction.

### 3.3 Grant of Patent License

Subject to the terms of this Agreement, You hereby grant to the Maintainer and
to recipients of software distributed by the Maintainer a perpetual, worldwide,
non-exclusive, no-charge, royalty-free, irrevocable patent license to make,
have made, use, offer to sell, sell, import, and otherwise transfer the Work,
where such license applies only to those patent claims licensable by You that
are necessarily infringed by Your Contribution(s) alone or by combination of
Your Contribution(s) with the Work to which such Contribution(s) were
submitted.

### 3.4 Originality & Third-Party Code Boundary

You represent that:
1. Each Contribution is Your original creation and You are legally entitled to
   grant the licenses above.
2. Your Contribution does **NOT** include copied third-party source code whose
   license conflicts with the Maintainer's relicensing rights (including any
   third-party GPL-only, AGPL-only, LGPL-only, APSL, proprietary, or unlicensed
   code). Any third-party dependency or permissive reference must be explicitly
   declared and documented in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
3. Your Contribution does **NOT** contain proprietary OS images, firmware
   binaries, virtual disk images, or third-party dynamic libraries.

### 3.5 No Warranty

Unless required by applicable law or agreed to in writing, You provide Your
Contributions on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
KIND, either express or implied.

### 3.6 How to Sign

Include the following line in your pull request description or commit trailer:

```text
I have read and agree to the FyRun CLA (CONTRIBUTING.md).
```
