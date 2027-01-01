# Provenance of `crates/fyrun-rootstock`

Per D006 (Rootstock narrow exception), this crate is licensed under **`GPL-3.0-only`** and is excluded from FyRun's CLA relicensing scope together with any binary that enables the `rootstock` feature. No QEMU source file or `GPL-2.0-only` file is imported into this crate.

The table below tracks every source file in `crates/fyrun-rootstock/src/` for audit and eventual clean-room replacement.

| 本地路径 | 上游仓库/路径 | 完整提交 | 原 SPDX | 采用许可 | 状态 | 改动或独立实现证据 |
| --- | --- | --- | --- | --- | --- | --- |
| `crates/fyrun-rootstock/src/abi.rs` | `https://github.com/steelbrain/rootstock :: crates/abi/include/monitor_abi.h` | `40973d97b77df82c697debfa5941440446860b8a` | `GPL-2.0-or-later OR LGPL-3.0-or-later` | `GPL-3.0-only` | 改写 | 按 ABI v8（含 `COUNTS`/`apic_hz`）和实验仓 `be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc` `host/src/abi.rs` 改写为 Rust 结构体、布局静态断言与严格镜像头校验 |
| `crates/fyrun-rootstock/src/boot.rs` | `rootstock-lab :: host/src/main.rs` | `be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc` | `GPL-2.0-or-later` | `GPL-3.0-only` | 改写 | 从实验仓 `main.rs` 拆出 PA 位宽、低内存校验、启动页表、Boot 块安装与前置 vCPU 初始化；实验原型曾参考 `qemu-reims-vgpu` `accel/rootstock`（`c1e550be190bddbf69fcaed5217f54ed2223f513`），未复制 QEMU 源码 |
| `crates/fyrun-rootstock/src/inhibit.rs` | `rootstock-lab :: host/src/mem.rs` | `be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc` | `GPL-2.0-or-later` | `GPL-3.0-only` | 改写 | 从实验仓 `mem.rs`（含 `64899340f4c3de8fff08100f1896ae0864fd403a` 修复）拆出 OS 无关 vCPU 禁入门、取消失败永久停机与超时单测；原型曾参考 `c1e550be190bddbf69fcaed5217f54ed2223f513`，未复制 QEMU 源码 |
| `crates/fyrun-rootstock/src/irq.rs` | `rootstock-lab :: host/src/main.rs` | `be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc` | `GPL-2.0-or-later` | `GPL-3.0-only` | 改写 | 从实验仓 `main.rs` 拆出 `GicV3::set_spi_sink` 电平/脉冲 SPI 注入与中断唤醒；原型曾参考 `c1e550be190bddbf69fcaed5217f54ed2223f513`，未复制 QEMU 源码 |
| `crates/fyrun-rootstock/src/lib.rs` | `rootstock-lab :: host/src/main.rs` | `be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc` | `GPL-2.0-or-later` | `GPL-3.0-only` | 改写 | 封装最小公开接口 `Monitor::{open, pa_limit, run}`、`RunOptions`、`Outcome` 与非 Windows x64 显式不支持桩；原型曾参考 `c1e550be190bddbf69fcaed5217f54ed2223f513`，未复制 QEMU 源码 |
| `crates/fyrun-rootstock/src/mapping.rs` | `rootstock-lab :: host/src/mem.rs` | `be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc` | `GPL-2.0-or-later` | `GPL-3.0-only` | 改写 | 搬运实验仓 `mem.rs` 事务式 `MappingObserver`、租约固定槽位、`plain` 更新、未提交停机与 WHP 单测；原型曾参考 `c1e550be190bddbf69fcaed5217f54ed2223f513`，未复制 QEMU 源码 |
| `crates/fyrun-rootstock/src/mov.rs` | `rootstock-lab :: host/src/mov.rs` | `be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc` | `GPL-2.0-or-later` | `GPL-3.0-only` | 改写 | 搬运纯 Rust x86 `mov` 指令解码器与寄存器合并，增加访存方向一致性检查与单测；原型曾参考 `c1e550be190bddbf69fcaed5217f54ed2223f513`，未复制 QEMU 源码 |
| `crates/fyrun-rootstock/src/stats.rs` | `rootstock-lab :: host/src/stats.rs` | `be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc` | `GPL-2.0-or-later` | `GPL-3.0-only` | 改写 | 搬运退出计数与按 64 KiB 窗口聚合的无锁 MMIO 统计并补单测；原文件为自写实验代码，随实验接线层统一按 GPL-3.0-only 隔离 |
| `crates/fyrun-rootstock/src/vcpu.rs` | `rootstock-lab :: host/src/main.rs` | `be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc` | `GPL-2.0-or-later` | `GPL-3.0-only` | 改写 | 拆出 vCPU 退出派发、PCI 读写锁、外部暂停/恢复集成、外设轮询、错误优先终态记录与取消校验回收；原型曾参考 `c1e550be190bddbf69fcaed5217f54ed2223f513`，未复制 QEMU 源码 |
| `crates/fyrun-rootstock/src/whp.rs` | `rootstock-lab :: host/src/whp.rs` | `be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc` | `GPL-2.0-or-later` | `GPL-3.0-only` | 改写 | 搬运 WHP 分区/内存/寄存器/中断封装，补齐 WHP 可用性探测、`WHvCancelRunVirtualProcessor` 返回值校验、安全注释与 `VmmError` 转换；原型曾参考 `c1e550be190bddbf69fcaed5217f54ed2223f513`，未复制 QEMU 源码 |
