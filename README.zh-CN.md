<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/fyrun-wordmark-dark.svg" />
    <img src="docs/assets/fyrun-wordmark-light.svg" width="390" alt="FyRun · 符译" />
  </picture>
</p>

<p align="center">
  在一台电脑上运行 x86-64 和 ARM64 虚拟机。
</p>

<p align="center">
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-2024-d86338?logo=rust&amp;style=flat" alt="Rust 2024" /></a>
  <a href="docs/guides/quickstart.md#1-环境要求"><img src="https://img.shields.io/badge/platform-Windows%20%7C%20Linux-2874ce?style=flat" alt="Windows 与 Linux" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-168470?style=flat" alt="AGPL-3.0-only" /></a>
  <a href="https://github.com/Nwflower/Fyrun/stargazers"><img src="https://img.shields.io/github/stars/Nwflower/Fyrun?style=flat&amp;logo=github&amp;color=2874ce" alt="GitHub Stars" /></a>
</p>

<p align="center">
  <a href="docs/guides/quickstart.md">使用指南</a> &nbsp;·&nbsp;
  <a href="docs/reference/cli-and-control.md">命令参考</a> &nbsp;·&nbsp;
  <a href="docs/ARCHITECTURE.md">系统架构</a> &nbsp;·&nbsp;
  <a href="README.md" lang="en">English</a>
</p>

## 快速开始

支持 Windows x64 和 Linux x64。安装稳定版 Rust 后，在仓库根目录[编译并查看帮助](docs/guides/quickstart.md#2-从源码构建)。

```sh
cargo run --locked --release -- --help
```

已安装 FyRun？直接运行 `fyrun --help`。

## 常用命令

| 命令 | 用法与示例 |
| :--- | :--- |
| `fyrun probe` | [检查虚拟化环境](docs/guides/quickstart.md#3-探测宿主机虚拟化能力) |
| `fyrun run` | [启动 x86-64 Linux](docs/guides/quickstart.md#41-x86-64-linux) |
| `fyrun arm64` | [启动 ARM64 Linux](docs/guides/quickstart.md#42-arm64-linux) |
| `fyrun img` | [创建磁盘、扩容或恢复快照](docs/guides/quickstart.md#5-创建与管理磁盘镜像) |
| `fyrun hub` | [连接多台虚拟机](docs/guides/quickstart.md#6-多虚拟机本地互联) |

查看帮助和检查环境无需镜像。启动系统所需的镜像和固件请自行准备。

Windows x64 上可用 `fyrun arm64 --engine whp --cpus 1` 试用硬件辅助翻译。当前仅支持单核 `linux-virt`，默认执行器保持不变。适用范围和验证方法见[命令参考](docs/reference/cli-and-control.md)。

## ARM64 Linux 性能对比

在 i7-12700K 上用单个 vCPU 测试了 12 项负载。同一项目的三个 ARM64 引擎共用内核与客体镜像，各取一次通过校验和噪声检查的结果。

**表中耗时以毫秒为单位。同一行内，数值越小越快。** 仅 ARM64 三列参与排名。灰色列为 FyRun 通过 WHP 运行 x86-64 的参考耗时，所有 ARM64 与 x86-64 分组均已通过 15% 后台 CPU 噪声门槛。

<picture>
  <source media="(max-width: 700px)" srcset="docs/assets/bench-linux-compact.zh-CN.svg" />
  <img src="docs/assets/bench-linux.zh-CN.svg" width="100%" alt="12 项 Linux 负载的 ARM64 耗时排名，含 FyRun、Rootstock 和 QEMU，另列不参与排名的 FyRun x86-64 参考耗时" />
</picture>

[ARM64 数据与来源](tools/bench/baselines/README.md) · [x86-64 参考数据](tools/bench/baselines/x86_64.md) · [复现方法](tools/bench/README.md)

---

[贡献指南](CONTRIBUTING.md) · [第三方声明](THIRD_PARTY_NOTICES.md) · [许可证](LICENSE)

## 下一版更新

- 读取旧版 Windows QEMU 使用本地代码页写入的 QCOW2 快照，重写目录时保留原始名称和 ID。显示名相同时，恢复或删除可用 `--id` 指定快照。
- 随运行时提供与图形库匹配的 x86 macOS 驱动，供 Reims-Go 迁移标准 OpenCore 时更新。
- ARM64 macOS 的音频开关会将默认 VirtIO 扬声器接到宿主播放设备。录音需要显式指定 `--microphone`。
- 修复 WASAPI 32 位音频格式，诊断日志区分播放和录音端点。
