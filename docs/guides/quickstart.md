# FyRun（符译）快速上手指南

本指南面向首次使用 **FyRun（符译）v0.1.0** 的用户，介绍如何从源码构建、检测宿主机虚拟化环境、启动 x86-64 与 ARM64 Linux 客体、管理本地虚拟磁盘，以及为 `Reims-Go` 等外部前端打包便携运行时归档。

> 所有操作系统内核、初始化内存盘、固件和虚拟磁盘镜像均需由用户自行准备，并置于代码仓库之外。

## 1. 环境要求

- **操作系统与虚拟化接口**：
  - **Windows x64**：启用「Windows 虚拟机监控程序平台」（Windows Hypervisor Platform，WHP）。
  - **Linux x64**：启用 KVM 并确保当前用户可访问 `/dev/kvm`。
- **构建工具**：stable Rust 工具链（`cargo` 与 `rustc`）。
- **可选运行期组件**：如需开启外部图形加速后端（例如 `reims-vgpu` 或 VirGL 3D），可在启动时通过显式参数指定用户自备的渲染库路径。

## 2. 从源码构建

在仓库根目录执行锁定依赖的发布模式构建：

```bash
cargo build --locked --release --bin fyrun
```

构建完成后，可执行文件位于：

- Windows：`target/release/fyrun.exe`
- Linux：`target/release/fyrun`

建议将上述目录加入系统环境变量 `PATH`，或使用完整路径调用 `fyrun`。

## 3. 探测宿主机虚拟化能力

无需准备任何客体镜像即可验证版本与宿主机虚拟化状态：

```bash
fyrun --version
fyrun probe
```

- 返回退出码 `0` 并输出 WHP 或 KVM 能力摘要，表示宿主机已就绪。
- 返回退出码 `3`，表示当前环境未开启或无法访问虚拟化接口。

## 4. 启动 Linux 客体

### 4.1 x86-64 Linux（Windows WHP）

使用 `fyrun boot` 通过标准 PC（Q35）平台直接引导 Linux `bzImage` 内核：

```powershell
fyrun boot `
  --kernel path\to\bzImage `
  --initrd path\to\initrd.img `
  --cmdline "console=ttyS0,115200n8 earlycon=uart8250,io,0x3f8,115200n8" `
  --cpus 2 `
  --memory-mib 2048 `
  --disk path\to\rootfs.qcow2 `
  --net
```

也可以将 `--kernel` 替换为 `--firmware-code path\to\OVMF_CODE_4M.fd`（可选搭配 `--firmware-vars`）以 UEFI 方式启动。如需使用跨平台 Q35 入口，可在 Windows 或 Linux 上改用 `fyrun run --arch x86_64`。

### 4.2 ARM64 Linux（Windows / Linux）

使用 `fyrun arm64`（等价于 `fyrun run --arch arm64`）启动 ARM64 Linux 内核（如 Alpine Linux 6.12）：

```bash
fyrun arm64 \
  --image path/to/Image \
  --initrd path/to/initramfs-virt \
  --cmdline "console=ttyAMA0 earlycon=pl011,0x09000000" \
  --cpus 4 \
  --memory-mib 1024 \
  --engine jit \
  --pauth full \
  --virtio-blk path/to/disk.qcow2 \
  --net-nat
```

常用调试选项：

- `--engine jit|interp`：选择即时编译引擎（x86-64 宿主默认）或参考解释器。
- `--pauth full|impdef|null`：设置指针认证策略（默认 `full`）。
- `--serial-log <路径>`：将串口输出写入新文件；搭配 `--expect <文本>` 可在看到预期关键字后自动正常退出。
- `--timeout-secs <秒>`：设定运行超时上限（超时退出码为 `3`）。

如需运行实验性的 Apple 虚拟化兼容平台，请指定 `--machine-profile vmapple` 并提供相应固件或引导参数。

## 5. 创建与管理磁盘镜像

`fyrun img` 提供原生的纯 Rust 磁盘管理工具，不依赖外部 `qemu-img`。

```bash
# 创建 20 GiB QCOW2 v3 虚拟磁盘（默认格式为 qcow2，簇位数 16）
fyrun img create disk.qcow2 20G

# 创建基于只读基础镜像的写时复制覆盖层，并限定基础镜像目录
fyrun img create --backing base.qcow2 --backing-root . overlay.qcow2 20G

# 查看镜像格式、虚拟容量、实际占用与快照信息（支持 --json）
fyrun img info --json disk.qcow2

# 校验镜像完整性
fyrun img check disk.qcow2

# 在线前扩展虚拟容量（支持 +delta 增量写法）
fyrun img resize disk.qcow2 +10G

# 内部快照管理
fyrun img snapshot create clean-install disk.qcow2
fyrun img snapshot list disk.qcow2
fyrun img snapshot apply clean-install disk.qcow2
fyrun img snapshot delete clean-install disk.qcow2

# 格式转换与空间压缩
fyrun img convert -O raw disk.qcow2 disk.raw
fyrun img compact disk.qcow2
```

所有写入目标路径的操作都会先在临时文件完成同步，再原子发布到目标位置，默认拒绝覆盖已有文件（需显式指定 `--overwrite`）。

## 6. 多虚拟机本地互联

`fyrun hub` 可在本地启动独立的互联枢纽，供多台虚拟机通过同一本地命名管道（Windows）或 Unix 套接字（Linux）互通：

```bash
# 启动带用户态 NAT 上联的虚拟二层交换机
fyrun hub net-switch --listen my-switch --nat

# 启动虚拟 USB-C 线缆或无线电总线
fyrun hub usb-cable --listen my-usb
fyrun hub wireless-bus --listen my-radio
```

启动完成后会向标准输出打印一行 JSON 就绪事件；输入 `quit`、关闭标准输入或按 `Ctrl-C` 即可优雅停止。

## 7. 为 Reims-Go 打包便携运行时

仓库发布工具目录提供了便携运行时打包脚本，可将编译后的 `fyrun` 可执行文件封装为 `Reims-Go` 兼容的归档包（支持 `zip` 与 `tar.zst` 格式）：

- 归档内包含 `bin/fyrun`（在兼容模式下同时附带 `bin/reims-vmm` 别名）、`LICENSE`、`THIRD_PARTY_NOTICES.md` 以及描述平台、提交号、能力列表与文件 SHA-256 的 `manifest.json` 清单。
- 同目录会一并生成单包 `.sha256` 校验文件、汇总的 `SHA256SUMS.txt` 以及对应的源码归档（可用 `--no-source` 跳过）。
- 外部前端通过**独立操作系统进程边界**调用归档内的可执行文件，并通过命令行与 JSON 行控制通道协作，不改变外部前端自身的许可证。

如需了解全部命令行参数、退出码、控制通道方法、调优配置与扩展边界，请继续阅读[命令行与控制协议参考](../reference/cli-and-control.md)。
