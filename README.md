<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/fyrun-wordmark-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/fyrun-wordmark-light.svg" />
    <img src="docs/assets/fyrun-wordmark-light.svg" alt="FyRun（符译）— Cross-Host Virtualization &amp; Execution Engine" width="680" />
  </picture>
</p>

<p align="center">
  <strong>FyRun（符译）v0.1.0</strong> — 跨宿主、双架构纯 Rust 虚拟化与执行引擎
</p>

<p align="center">
  零 QEMU 依赖 · Windows WHP / Linux KVM · x86-64 与 ARM64 客体 · 纯 Rust 镜像工具
</p>

---

**FyRun（符译）** 是一个从零构建的纯 Rust 虚拟化与跨架构执行引擎，面向 **Windows（WHP）** 与 **Linux（KVM）** 宿主，同时支持 **x86-64** 与 **ARM64** 客体系统的全系统启动与运行。它不依赖 QEMU 或 `qemu-img`，所有操作系统镜像、固件与虚拟磁盘均由用户自行准备并与代码仓库完全分离。

> 名称寓意：**符**（指令与字节码符文）· **译**（高效翻译与原生执行）。

## 核心能力

- **跨宿主虚拟化与原生系统集成**：同时支持 Windows Hypervisor Platform（WHP）与 Linux KVM，提供统一的原生窗口（Win32 / Wayland / X11）、音频（WASAPI / PipeWire）、用户态网络与二层桥接、USB 设备透传以及多虚拟机无线互联原语。
- **完整虚拟硬件与纯 Rust 存储栈**：内置 PCIe 配置空间、NVMe 存储、VirtIO 全家桶（块设备、网络、图形、共享文件、控制台、输入、随机数、进程通信）、USB 主机控制器与常用外设、平台固件表、虚拟无线网卡与蓝牙控制器，以及原生图形设备。镜像子命令提供原生的 RAW 与 QCOW2 v3 创建、检查、扩容、压缩、转换与内部快照能力，完全摆脱 `qemu-img`。
- **x86-64 客体全系统支持**：面向现代 PC 平台（Q35 + UEFI / OpenCore）实现多核启动、Linux 桌面（如 Debian 6.12，含软件与 VirGL 3D 加速路径）以及 macOS 图形登录环境。
- **ARM64 跨架构执行引擎**：内置洁净室 AArch64 解码器、参考解释器以及面向 x86-64 宿主的即时编译（JIT）引擎，支持硬件加密指令加速、指针认证、分层快表与间接分支缓存、通用中断控制器与多核调度；已支持 Linux 6.12（含 Alpine Linux 6.12）以及实验性的 Apple 虚拟化兼容平台与图形管线。
- **清晰的控制面与进程边界**：通过基于 JSON 行的标准控制通道（标准输入输出、命名管道或 Unix 套接字）对外协作；支持声明式 JSON 调优配置、独立进程硬件扩展以及多虚拟机二层交换机、虚拟 USB-C 线缆与无线总线互联。需要图形加速时，可在运行期按用户显式配置动态加载外部可选的 `reims-vgpu` 或 VirGL 渲染库。

## 基准性能（v0.1.0）

以下跨架构与虚拟化基准均在 **Intel Core i7-12700K P-Core（Windows x64）** 同机实测（3 轮中位数，剔除预热），同场对比 **FyRun 0.1.0**、**Rootstock WHP**、**QEMU 11.1.90** 与原生 x86-64 基线：

<p align="center">
  <img src="docs/assets/bench-overview.svg" alt="FyRun 0.1.0 基准性能对照表" width="960" />
</p>

### 如实的优势与权衡

- **纯计算领先 QEMU TCG**：在全部 6 项计算负载上，FyRun 0.1.0 均快于 QEMU 11.1.90 TCG（**1.42×–2.34×**），其中浮点矩阵（`2.34×`）、哈希探测（`1.95×`）与递归调用树（`1.92×`）优势最明显。
- **系统与地址空间切换优势突出**：在 16-ASID 上下文切换（**17.17×**）、16K/4K 页表切换（**11.96× / 9.98×**）、零页填充（**5.28×**）以及双核访存测试（**2.99× / 2.93×**）中，FyRun 0.1.0 显著领先 QEMU TCG 与 Rootstock WHP。
- **当前差距（坦诚说明）**：在整数密集型纯计算项（如 `sha256_mix`：`631.3 ms` 对比 `245.8 ms`，`call_tree`：`382.6 ms` 对比 `170.9 ms`）上，Rootstock WHP 仍快于 FyRun 0.1.0；这是当前 JIT 代码生成优化的重点方向。
- **更多实机亮点**：ARM64 客体已实机运行 **Alpine Linux 6.12**；在 x86-64 Windows WHP 场景下，静默空闲 CPU 占用低至 **`0.52 ms/s`**，VirtIO 块设备随机 I/O 达 **`43.8k IOPS`**（约为 QEMU WHPX 的 **`2.70×`**），NVMe 存储达 **`27.0k IOPS`**（约为 QEMU WHPX 的 **`2.58×`**）。

## 构建与快速上手

需要 stable Rust 工具链（Windows x64 或 Linux x64）：

```powershell
cargo build --locked --release --bin fyrun
```

常用命令：

```powershell
fyrun --version
fyrun probe
```

- `fyrun probe`：检测当前宿主机虚拟化能力（Windows WHP / Linux KVM）是否就绪，无需任何外部镜像。
- `fyrun boot` / `fyrun run`：启动 x86-64 虚拟机（支持 Linux 内核直启或 Q35 + UEFI/OpenCore 引导）。
- `fyrun arm64`：启动 ARM64 虚拟机（支持通用 Linux 平台与实验性 Apple 虚拟化兼容平台，可选解释执行或 JIT 引擎、图形窗口与外部 `reims-vgpu` 运行库路径）。
- `fyrun img`：纯 Rust RAW / QCOW2 v3 镜像管理（创建、查看信息、完整性检查、扩容、快照、重建基底、压缩与格式转换）。
- `fyrun hub`：启动多虚拟机共享虚拟二层交换机、虚拟 USB-C 线缆或无线电总线。

## 退出码约定

| 退出码 | 含义 |
| --- | --- |
| `0` | 正常停止（客机关机、匹配预期输出或主动关闭） |
| `1` | 运行时错误 |
| `2` | 命令行参数或配置错误 |
| `3` | 宿主机虚拟化接口（WHP / KVM）不可用 |
| `10` | 客体请求重启 |

## 文档导航

- 分层架构与设计边界：[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- 构建与快速上手指南：[docs/guides/quickstart.md](docs/guides/quickstart.md)
- 命令行与控制协议参考：[docs/reference/cli-and-control.md](docs/reference/cli-and-control.md)
- 贡献指南与贡献者许可协议（CLA）：[CONTRIBUTING.md](CONTRIBUTING.md)
- 第三方组件与运行期库说明：[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)

## 许可证与边界

FyRun（符译）以 **`AGPL-3.0-only` + `CLA`** 公开发布，完整条款见 [LICENSE](LICENSE) 与 [CONTRIBUTING.md](CONTRIBUTING.md)。

- **与 Reims-Go 及外部客户端的边界**：`Reims-Go` 与其他外部宿主前端通过**独立操作系统进程边界**调用编译后的 `fyrun` 可执行文件（通过标准命令行、JSON 行控制通道、虚拟套接字或独立进程设备协议通信），属于单纯聚合，不改变外部前端自身的许可证。
- **仓库清洁声明**：所有操作系统镜像、固件、虚拟磁盘与预编译动态库均不得提交至本仓库。
