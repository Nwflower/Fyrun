# 嵌套虚拟化候选 · 尚未启用

触发条件为明确需要在 ARM64 客体内运行 KVM、Android 模拟器或虚拟化 CI，且首层 Linux 已能创建并运行第二层虚拟机。当前 [ARM64 CPU 能力](../../../../crates/fyrun-arm64/src/state.rs) 的 ID_AA64PFR0_EL1 只有 EL0 和 EL1。宿主 WHP 或 KVM 可用、普通容器可运行、客体里能运行纯软件 QEMU，都不足以证明这条路径。暂不纳入固定档、滚动池或现有 OS 评分。

若实现了客体 EL2、二阶段地址转换、异常路由和相应虚拟中断、定时器，首层使用启用了 KVM 的 Linux。先核查 /dev/kvm、创建 VM/vCPU 和实际进入 L2 的能力。缺失时记 UNSUPPORTED，禁止回退到 TCG 后计分。

1. 首先复用 [Linux v6.12 KVM aarch64/hypercalls](https://github.com/torvalds/linux/blob/v6.12/tools/testing/selftests/kvm/aarch64/hypercalls.c) 做功能验收。要求在首层创建的虚拟机内执行客体代码并收到正确完成事件。检查跳过与失败，不给该功能门槛单独打性能分。
2. 再用 [KVM demand_paging_test](https://github.com/torvalds/linux/blob/v6.12/tools/testing/selftests/kvm/demand_paging_test.c) 固定一种客体模式、一个 vCPU 和固定内存范围，记录一次触页与回到首层的端到端时间。锁定页粒度及是否启用 userfaultfd，避开依赖多轮的驱动。只比较同一 L1 内核和 L2 工作量。

若产品仅需在虚拟机宿主中运行 FyRun，应把宿主是否为虚拟机列入基线环境，复用固定工作量。该问题与让 ARM64 客体自身再托管虚拟机分开评估。
