<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/fyrun-wordmark-dark.svg" />
    <img src="docs/assets/fyrun-wordmark-light.svg" width="390" alt="FyRun · 符译" />
  </picture>
</p>

<p align="center">
  Run x86-64 and ARM64 virtual machines on the same computer.
</p>

<p align="center">
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-2024-d86338?logo=rust&amp;style=flat" alt="Rust 2024" /></a>
  <a href="#quickstart"><img src="https://img.shields.io/badge/platform-Windows%20%7C%20Linux-2874ce?style=flat" alt="Windows and Linux" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-168470?style=flat" alt="AGPL-3.0-only" /></a>
  <a href="https://github.com/Nwflower/Fyrun/stargazers"><img src="https://img.shields.io/github/stars/Nwflower/Fyrun?style=flat&amp;logo=github&amp;color=2874ce" alt="GitHub Stars" /></a>
</p>

<p align="center">
  <a href="#quickstart">Quickstart</a> &nbsp;·&nbsp;
  <a href="#commands">Commands</a> &nbsp;·&nbsp;
  <a href="CONTRIBUTING.md">Contribute</a> &nbsp;·&nbsp;
  <a href="README.zh-CN.md" lang="zh-CN">简体中文</a>
</p>

## Quickstart

On Windows x64 or Linux x64, install stable Rust and run this command from the repository root to build FyRun and view its help.

```sh
cargo run --locked --release -- --help
```

If FyRun is already on your `PATH`, run `fyrun --help`.

## Commands

| Command | What it does |
| :--- | :--- |
| `fyrun probe` | Check whether hardware virtualization is available |
| `fyrun run` | Start an x86-64 virtual machine |
| `fyrun arm64` | Run an ARM64 system on your x64 computer |
| `fyrun img` | Create and resize virtual disks or restore snapshots |
| `fyrun hub` | Connect virtual machines over a local network |

You can check your setup without a disk image. To boot a system, supply your own images and any required firmware.

On Windows x64, `fyrun arm64 --engine whp --cpus 1` opts into experimental hardware-assisted translation for single-vCPU `linux-virt` guests. The default engine is unchanged. See the [CLI reference](docs/reference/cli-and-control.md) for limits and verification steps.

Guides in Chinese · [Setup and examples](docs/guides/quickstart.md) · [CLI and control protocol](docs/reference/cli-and-control.md) · [Architecture](docs/ARCHITECTURE.md)

## ARM64 Linux benchmarks

We tested 12 workloads on an i7-12700K with one vCPU. The three ARM64 engines used the same kernel and guest image for each workload. Each ranked time comes from one validated run that passed the noise check.

**Times are in milliseconds. Lower is better within each row.** Only the ARM64 columns are ranked. The gray column shows FyRun on x86-64 with WHP for reference. All ARM64 and x86-64 groups passed the 15% background CPU limit.

<picture>
  <source media="(max-width: 700px)" srcset="docs/assets/bench-linux-compact.svg" />
  <img src="docs/assets/bench-linux.svg" width="100%" alt="12 Linux workloads ranked across FyRun, Rootstock and QEMU on ARM64, with unranked FyRun x86-64 times" />
</picture>

[ARM64 measurements and sources](tools/bench/baselines/README.md) · [x86-64 reference](tools/bench/baselines/x86_64.md) · [Reproduce](tools/bench/README.md)

---

[Contributing](CONTRIBUTING.md) · [Third-party notices](THIRD_PARTY_NOTICES.md) · [License](LICENSE)

## Changes for the next release

- Preserve original QCOW2 snapshot IDs and names during directory rewrites. Older Windows QEMU snapshots with local code-page names can be opened, listed, restored and deleted. Use `--id` to select a snapshot when displayed names collide.
- Ship matching x86 macOS graphics drivers with the runtime. Reims-Go can update standard OpenCore images when migrating from QEMU.
- On ARM64 macOS, the existing audio switch connects the default VirtIO speaker to host playback. Microphone capture requires `--microphone`.
- Correct 32-bit WASAPI sample handling and identify playback and capture separately in endpoint diagnostics.
