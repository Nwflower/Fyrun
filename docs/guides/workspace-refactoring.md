# FyRun 工作区与执行架构重构方案

## 实施结果与北极星指标

以 `2b06820` 为迁移基线。工作区现有 18 个包，保留一个用户命令 `fyrun`。日常维护请先读[当前系统架构](../ARCHITECTURE.md)。下文第 1 至 12 节保留最初的判断依据、取舍和验收方法，其中备选结构与后续硬件 MMU 设想不代表当前实现。

**北极星指标为基线行为保留率，目标 100%。** 固定宿主和 Cargo 特性后，对照迁移前的每个测试名及出现次数。按明确的模块迁移关系还原名称，逐项核对原先可运行的测试是否通过。忽略项单列，新增测试不能抵消丢失的旧测试。这个指标只衡量已有行为的保留程度，无法证明未覆盖的场景。

| 验收项 | 目标 | 核对方法 |
| --- | --- | --- |
| Windows 默认特性 | 基线 1,692 个用例全部可追踪，原有 13 个忽略项不得增加 | 分别运行 `cargo test --locked --workspace -- --list` 与 `-- --ignored --list`，对照完整测试日志 |
| 结构 | 54 个集成测试入口全部有归属，禁止的生产路径为零 | `check_test_targets.py` 核对迁移与预算，`check_dependencies.py` 检查 Cargo 元数据、直接依赖和传递路径 |
| 可检测性 | 5 个定向变异全部被对应测试检出 | `python -B tools/checks/test_audit.py mutation-audit --apply-temp` 在临时副本中运行 |
| 对外兼容 | 选定样本中 CLI、JSON、旧磁盘和旧快照的不兼容项为零 | 对比同一输入的输出与退出码，用两种执行器恢复旧快照并校验串口结果，检查两种打包入口 |
| 性能 | 关键场景耗时中位数增加超过 5% 即复测 | 同机交错配对，先校验工作量和输出，短负载至少七对，整机至少三对，波动较大时保留不确定性 |

### 迁移验证记录

在 Windows x86-64 默认特性下，原来可执行的 1,679 个用例均通过，13 个忽略项的名称和数量未变。新增 7 项覆盖快照发布冲突、启动失败清理、重复启动和 x86 启动资源。最终共 1,686 项通过，54 个集成测试入口名称全部保留。五项变异均被检出。26 个外部依赖的版本和校验值保持一致。

用旧版生成的 ARM64 快照分别恢复解释与 JIT 执行，两者均输出预期串口内容。旧 QCOW2 的信息与检查输出一致。控制通道对比了 13 条消息，包括暂停、恢复、无效请求和关机。进程号按实际子进程核验，运行时间与退出计数按类型及单调性核验，其他字段和事件顺序逐项比较。`fyrun` 与 `reims-vmm` 两种运行包均可生成。

WHP 在 Windows 本机验证。Linux 宿主只完成交叉 Clippy，KVM 实机、依赖外部资产的 GPU 和 Apple 客体整机验收仍需对应环境。ARM64 Linux 客体测试与 Linux 宿主验证分开记录。

### 同机性能复核

在 i7-12700K 的 P 核上，使用相同的 release 构建参数、输入和 JIT 选项，交替交换基线与候选的先后顺序。每项各预热一次，记录含进程启动在内的总耗时。比较对象是本次迁移前后的 FyRun。

- 六项计算、两项调用链、16-ASID 切换、DC ZVA 清零与双核独立写各七对。11 项串口输出逐次一致，耗时中位数变化范围为 −1.51% 至 +0.97%。
- Alpine Linux 6.12.115 单核三对的耗时中位数增加 1.11%。四核首轮三对增加 7.61%，与工作区测试并行，触发复测。停止其他测试后，四核七对的中位数从 5,634.7 ms 变为 5,541.5 ms，变化 −1.66%。
- 两轮整机运行均核对内核版本、上线核数、用户态校验结果与关机状态。四核变化方向不一致，无法认定存在稳定提速或回退。上述样本不支持对外部引擎排名作新判断。

### 实际落点与迁移差异

- `fyrun_memory` 直接导出内存管理器和租约，内部按 `manager`、`backing`、`lease` 分工。`fyrun_control` 按 `protocol`、`session`、`server` 分工。协议和会话可关闭服务端单独构建。
- `vmm-runtime` 已移除。适配器归 `fyrun_host::adapters`，后端契约归 `fyrun_types`，报文解析和队列仍由设备处理。
- JIT 从 `fyrun_jit` 根导入，生产直接依赖为 CPU、宿主与类型包。它仅在测试中直接使用内存包。机型保留客户端需要的配置和执行结果，测试直接导入 CPU 和 JIT。
- 原 JIT 单测路径移除 `jit::` 前缀。两项并发原子测试迁至机型的 `atomic_tests`，内存租约测试迁至内存包，PCM 测试移入适配器。协议事件及会话单测分别进入 `protocol::events`、`session`。
- CPU、JIT 和 ARM64 机型只通过开发依赖开启 `fyrun-testkit/arm64-fixtures`。单改夹具也会选中三个消费包。验证包不进入 CLI 生产依赖树。
- 继续使用软件 MMU 和已有执行路由，未建立空的监控器包。真实的硬件后端须先满足第 7.4 节的条件。

## 原始方案与决策依据

## 1. 决策摘要

建议保留单一 Cargo 工作区、扁平 `crates/` 目录和唯一的用户命令 `fyrun`。内部库改用 `fyrun-领域[-实现]`。先让名称能准确指向职责，再用 Cargo 依赖限制保证边界长期有效。

本轮优先交付三个可观察的结果。

1. 修改 ARM64 指令或单步解释器时，可以独立构建、测试，依赖树中没有窗口、音频、GPU、虚拟磁盘或具体机型。
2. 两套机型各有一个装配入口。添加设备时，协议实现只写一次，板级地址、中断与启动配置分别由机型负责。CLI 只把输入转换成请求并呈现结果。
3. 修改内部包名后，用户仍能用同一条命令、同一份配置和旧快照启动。Reims-Go 不需要配合更改可执行名、控制报文或分发清单。

**推荐落点为 18 个工作区包。** 在现有 15 个包上抽出内存、控制、ARM64 机型和 JIT 四个包，拆解并退役 runtime。第 19 个包 `fyrun-monitor` 属于后续硬件 MMU 项目，只在具备可运行后端时建立。若拆包必须暴露大量内部状态，或撤掉 runtime 会引入反向依赖，则停在已经验证的边界。包数是上述决策的结果。

当前架构说明见 [系统架构](../ARCHITECTURE.md)。本文仅描述拟议变更。所有“原路径”均指基线提交，迁移时同步更新长期文档。

## 2. 盘点与判断依据

基线由 `cargo metadata --locked --no-deps --format-version 1` 与 Git 跟踪文件得出。有 15 个工作区成员、892 个 Rust 文件、54 个 Cargo 集成测试目标。一个 Cargo 包可以有多个编译目标，后文用“包”指一个成员，用“模块”指包内的 Rust 代码组织单元。54 是测试入口数量，不能代表测试覆盖率。

| 现状 | 判断 | 如何验证改善 |
| --- | --- | --- |
| `vmm-arm64-exec/src` 有 158 个文件、47,144 行，包含 JIT、GIC、Linux、Apple 平台和多核调度 | 名称只描述执行，实际承担完整机型。当前有 9 条直接工作区生产依赖 | 新 `fyrun-arm64` 的生产依赖只需要架构类型和必要的客体内存访问 |
| `vmm-core` 同时提供总线、内存租约、控制协议、状态管理和摘要实现 | 内存和控制分别有独立使用者与测试边界 | 两个新包可独立测试，控制协议不依赖机型或设备，内存管理不依赖宿主窗口 |
| `vmm-runtime` 有 4 个源文件、449 行，提供控制服务器与音频、网络、随机数适配 | 两组代码的依赖和变化原因不同。直接并入 host 会产生 host 到 devices 的依赖 | 宿主和设备均依赖窄接口，二者生产依赖图互不可达 |
| `vmm-machine-x86` 已独立，ARM64 板级代码散在执行器及 CLI | 机型边界不对称，导致启动路径难以定位 | 两个机型分别接受类型化配置，并独立拥有启动失败清理 |
| `vmm-reims-gpu` 负责 PCI 传输，`vmm-gpu-native` 负责宿主库与回调 | 职责值得分开，命名需要同一语序 | 查找 `fyrun-gpu-` 即可定位两端，设备包没有宿主动态库依赖 |
| `vmm-oracle` 同时涵盖差分、实机、进程管理和长稳测试 | oracle 只是其中一个能力 | 验证设施集中在 `fyrun-testkit`，发布二进制的生产依赖树中没有该包 |

行数含注释、空行和内嵌测试，仅用于评估迁移量。小而稳定的虚拟化接口仍值得保留。文件大但内部职责一致时，先用模块组织。

### 判断是否独立成包

优先寻找能交给编译器强制执行的边界，例如隔离宿主系统调用、避免机型反向依赖、独立验证算法、提供可替换的后端。随后检查核心类型的归属、接口的使用者，以及移出后是否需要双向引用。只要必须把内部状态整体公开、引入循环或复制相同实现，先停留在模块层解决接口问题。

## 3. 目标工作区

```text
fyrun/
├── Cargo.toml                    工作区成员、共享依赖与元数据
├── Cargo.lock                    统一锁文件
├── crates/
│   ├── fyrun/                    用户命令
│   ├── fyrun-types/              跨领域类型与小型接口
│   ├── fyrun-core/               总线、机器蓝图、状态事务
│   ├── fyrun-memory/             物理内存、映射、租约
│   ├── fyrun-control/            控制协议、会话、服务
│   ├── fyrun-host/               宿主原语与资源适配
│   ├── fyrun-hypervisor/         虚拟化接口与确定性替身
│   ├── fyrun-hypervisor-whp/     Windows 后端
│   ├── fyrun-hypervisor-kvm/     Linux 后端
│   ├── fyrun-storage/            块存储和镜像格式
│   ├── fyrun-devices/            可复用虚拟硬件
│   ├── fyrun-gpu-reims/          Reims GPU 设备和传输
│   ├── fyrun-gpu-native/         宿主渲染库与 ABI
│   ├── fyrun-arm64/              CPU 语义、解码、解释器
│   ├── fyrun-jit/                AArch64 到 x86-64 的动态翻译
│   ├── fyrun-machine-x86/        Q35 机型
│   ├── fyrun-machine-arm64/      Linux Virt 和 Apple 机型
│   └── fyrun-testkit/            差分、实机与长稳验证
├── docs/
│   ├── ARCHITECTURE.md           已落地的依赖与调用路径
│   ├── guides/                   开发、使用和迁移流程
│   ├── reference/                CLI、控制、格式与基准口径
│   └── assets/                   公开图表和品牌素材
└── tools/
    ├── checks/                   结构检查、测试审计与统一验证
    ├── bench/                    性能运行、统计和报告
    └── release/                  分发打包与兼容检查
```

树中省略现有许可证、说明、格式配置和 CI 文件。保留当前工作区根路径和仓库身份。保留 `.cargo/`、`.github/`，不迁移本地调试目录、外部源码、磁盘或镜像。目录整理不改写历史，不更换远端。

### 命名规则

- 目录名与 Cargo 包名一致。清单用 `fyrun-machine-arm64`，Rust 代码用 `fyrun_machine_arm64`。二进制包和命令继续叫 `fyrun`。`fyrun-*` 是本项目的统一选择。
- 领域在前，实现或架构在后。同级使用 `machine-x86` 和 `machine-arm64`、`hypervisor-whp` 和 `hypervisor-kvm`。保留 GPU、JIT、WHP、KVM、MMU 等通用术语。Rust 目标名 `x86_64`、`aarch64` 维持工具链拼写。
- 包内按领域使用 `snake_case`。例如 `fyrun_memory::RegionLease`、`fyrun_machine_arm64::Machine`。有歧义时在调用处使用模块名或导入别名。不要给已有类型逐个加产品前缀。
- 单文件模块用 `name.rs`。新建多文件模块采用 `name/mod.rs` 与同目录子模块。`lib.rs` 说明职责、允许的扩展点、主要导出和不变量。单独迁移时才整理旧模块，避免大范围格式噪声。
- 禁止用研发批次、机器代号、`new`、`old`、`misc` 组织长期目录。历史阶段注释改为“本段保护的行为、原因、对应测试”。协议版本、硬件型号和兼容别名保留原始含义。

## 4. 全部现有包的去向

| 基线包 | 目标包或归属 | 处理方式 |
| --- | --- | --- |
| `fyrun` | `fyrun` | 保留用户入口。收回架构相关的共享代码，下沉机型装配 |
| `vmm-contracts` | `fyrun-types` | 先机械改名。保留跨域数据与接口，按所有权迁出仅一个领域使用的配置 |
| `vmm-core` | `fyrun-core`、`fyrun-memory`、`fyrun-control` | 先分模块和测试，再逐一抽包。状态事务、总线和蓝图留在 core |
| `vmm-hv` | `fyrun-hypervisor` | 保留虚拟机、vCPU、取消与映射接口及确定性替身 |
| `vmm-hv-whp` | `fyrun-hypervisor-whp` | 保持 Windows 条件依赖和 WHP 专属资源所有权 |
| `vmm-hv-kvm` | `fyrun-hypervisor-kvm` | 保持 Linux 条件依赖和 KVM 专属资源所有权 |
| `vmm-host` | `fyrun-host` | 保留 OS 原语，新增明确划分的安全适配模块 |
| `vmm-storage` | `fyrun-storage` | RAW、QCOW2、异步 I/O 与镜像操作保留在同一包 |
| `vmm-devices` | `fyrun-devices` | 虚拟设备协议、寄存器、队列和设备状态。物理地址分配与接线归机型 |
| `vmm-reims-gpu` | `fyrun-gpu-reims` | 保留客体 PCI 标识、传输、共享池与快照 |
| `vmm-gpu-native` | `fyrun-gpu-native` | 保留外部库加载、回调、FFI 和 VirGL。统一内部模块入口 |
| `vmm-runtime` | `fyrun-control`、`fyrun-host` | 服务器与设备适配分开迁移。剩余依赖清零后删包 |
| `vmm-machine-x86` | `fyrun-machine-x86` | 保留 Q35 平台，收回 x86 启动资源组装 |
| `vmm-arm64-exec` | `fyrun-arm64`、`fyrun-machine-arm64`、`fyrun-jit` | 先拆机型，再拆 JIT。解释器始终能作为独立参考 |
| `vmm-oracle` | `fyrun-testkit` | 验证包保留 Rust 负载和执行断言，统计及图表仍由 Python 工具负责 |

## 5. 目标依赖合同

以下表格列出拟允许的**直接生产依赖上限**，省略 `fyrun-` 前缀，`fyrun` 指 CLI。上限不要求把列出的包全部加入清单。开发依赖、构建依赖和特定平台依赖分别核查。发布二进制禁止通过任何间接依赖引入 testkit。

| 包 | 允许的直接工作区依赖 |
| --- | --- |
| `types` | 无 |
| `core` | types |
| `memory` | types |
| `host` | types, core |
| `control` | types, host |
| `hypervisor` | types |
| `hypervisor-whp` | types, hypervisor |
| `hypervisor-kvm` | types, hypervisor |
| `storage` | types, host |
| `devices` | types |
| `gpu-reims` | types, core, memory, hypervisor |
| `gpu-native` | types, memory, host, gpu-reims, devices |
| `arm64` | types, memory |
| `jit` | types, memory, host, arm64 |
| `machine-x86` | types, core, memory, control, host, hypervisor, hypervisor-whp, hypervisor-kvm, storage, devices, gpu-reims, gpu-native |
| `machine-arm64` | types, core, memory, control, host, hypervisor, storage, devices, gpu-reims, gpu-native, arm64, jit |
| `testkit` | types, core, memory, control, host, hypervisor, hypervisor-whp, hypervisor-kvm, storage, devices, arm64, jit, machine-x86, machine-arm64 |
| `fyrun` | types, control, host, hypervisor-whp, hypervisor-kvm, storage, devices, machine-x86, machine-arm64 |

- `host → core` 是受限例外。现有宿主 RDBP 使用 core 的摘要实现。先保留单份实现并限制导入，避免把总线和状态管理引入宿主业务逻辑。若实际编译代价显著，再单独评估提取。
- `control → host` 仅服务端传输需要。协议解析和会话以关闭服务端特性的方式独立测试。具体 OS 调用仍由 host 负责。禁止 `host → control`。
- CLI 最终通过机型配置选择引擎、读取统计。在转换完成前允许原有 ARM64 直连，并登记移除批次。`fyrun → testkit` 只准开发依赖。
- 后续 `monitor` 由 ARM64 机型选择。优先注入虚拟化接口，避免把 WHP/KVM 直接放入 CPU 或发码器。按实测需要为机型新增受平台条件限制的工厂依赖。
- 表中的边需要与 Cargo 元数据自动对比，包括重命名后的实际包名。禁止 CPU 到机型、机型之间、devices 到 host、host 到 devices的传递路径。新依赖必须说明用途和替代方案，禁止用现有依赖树反向生成允许表。

## 6. 基础设施与宿主侧重构

### 6.1 先拆物理内存，保留地址语义

| 原位置 | 目标位置 | 必须保持的行为 |
| --- | --- | --- |
| `vmm-core/src/memory.rs` | `fyrun-memory/src/manager.rs` | GPA 区间校验、低高内存布局、映射和解除映射 |
| `vmm-core/src/memory_backing.rs` | `fyrun-memory/src/backing.rs` | 后备内存、对齐与所有权 |
| `vmm-core/src/memory_lease.rs` | `fyrun-memory/src/lease.rs` | 存在 DMA 或 GPU 租约时不得释放后备内存 |
| `vmm-contracts/src/{memory,guest_memory,guest_mem_ops}.rs` | 首轮留在 `fyrun-types` | 只依赖抽象的设备无需链接具体分配器。单独审阅裸指针辅助函数及其安全约束 |
| `vmm-core/src/{bus,vmstate}/` | `fyrun-core` | 保留总线事务、快照校验、暂停和失败回滚 |

将具体实现移到 memory 后，过渡期可由 core 单向重导出旧路径。按 GPU、两种机型、JIT、验证包顺序切换调用者，最后移除重导出和临时依赖。迁移期间不变更锁粒度、内存序或映射算法。RAM 租约属于物理内存管理，ARM 页表遍历属于 CPU，FastTLB 属于 JIT，虚拟化映射属于后端，四者不可合并成一个“大内存模块”。

**独立条件**　memory 只需 types，能独立验证租约、越界和并发解绑，core 的生产图最终不再需要 memory。若出现循环，优先让 bus 使用已有 `GuestMemory` 接口。

### 6.2 控制面与运行时的去向

按顺序迁移，避免 `core → control → host → core`。

1. 从 `vmm-core/src/control.rs`、`control/` 和 `control_session.rs` 提取 `fyrun-control` 的 `protocol/`、`events.rs`、`session.rs`。先只依赖 types 和序列化库。保留协议版本、事件顺序、行长限制、退出行为和失败回复。
2. 切换 CLI、两种机型、旧 runtime 和测试的导入。删除 core 的控制面重导出。确认 core 对 control 无生产依赖，再将 `vmm-runtime/src/control_server.rs` 移到 `fyrun-control/src/server.rs`。
3. 由 `server` 特性开启可选 host 依赖，按现有目标配置启用。命名管道、Unix 套接字、标准输入输出继续由 host 提供。机型实现 `ControlHandler`，协议包不能持有机型实例。验证标准输入关闭、单个 IPC 客户端断连、并发连接和关闭唤醒。
4. 处理 `host_backends.rs` 与 `host_pcm.rs`。音频已使用公共接口。`NetBackend`、`RngBackend` 仍归 VirtIO，先抽离不含设备状态的帧收发、卸载描述和随机源接口到 `types` 的独立模块。`TcpSegmentation::parse` 等具体报文解析改为设备侧函数，避免跨包给外部类型添加固有方法。保持队列、描述符和 VirtIO 校验在 devices。
5. 将适配器迁入 `fyrun-host/src/adapters/`，延续原安全 Rust 限制，保留整帧发送、部分批次返回、背压、关停、PCM 对齐和随机缓冲区写满的测试。核实无生产调用者后删除 runtime 的清单、成员、锁文件记录与检查条目。

**保留方案**　若公共接口开始暴露 VirtIO 私有状态，或宿主必须依赖设备实现才能工作，留下独立的 `fyrun-adapters`，只允许它依赖 types、host、devices。由机型消费适配器。此时工作区比首选方案多一个包，不能为了凑数污染 types 或破坏依赖方向。

### 6.3 缩小 CLI，统一机型生命周期

建议让两套机型都提供配置校验、资源准备、运行、停止和快照入口。名称与错误模型尽量一致，保留不同机型自己的拓扑和配置。第二套实现完成前不抽象统一的整机 trait。

| 现有入口 | 处理 |
| --- | --- |
| `fyrun/src/main.rs` | 探测移到 `cmd/probe.rs`，保留分发、版本与进程退出处理 |
| `shared/device_resources.rs` | 分开 ARM64 后端、MAC 设置与 Q35 设备接线。共享部分只保存跨机型的选项和资源请求 |
| `shared/native_mode.rs`、`shared/cli_args.rs` | `prefault` 归 x86 启动，`GpuBackendKind` 从定义它的设备包导入 |
| `arm64/run.rs` | 窗口与 GPU 接线、控制服务生命周期、次核启停进入机型。CLI 继续处理用户超时策略、输出格式和退出码 |
| `x86/boot_run.rs` | 启动介质、固件变量、磁盘装配下沉到 x86 的 `boot/`。路径提示和参数错误留给 CLI |
| `cmd/img*.rs`、`cmd/hub.rs`、`cmd/usb_cable.rs` | 保留独立命令，禁止为镜像或互联操作构造整机 |

按“准备磁盘 → 创建机型 → 启动控制服务 → 运行 → 停止并回收”的实际资源关系补失败注入测试。失败时按逆序收尾，验证线程、端口、文件、窗口和映射都能再次使用。两种机型均可在无 CLI 参数解析器的测试中创建最小配置。

## 7. ARM64 执行边界

### 7.1 最终所有权

下面的路径均相对现有 `vmm-arm64-exec/src/`。先在包内完成分组和接口收缩，再让 Cargo 边界生效。

| 原始模块 | 新归属 | 关键处理 |
| --- | --- | --- |
| `decode/`、`state.rs`、`exec/`、`interp/`、`neon/`、`pauth*.rs` | `fyrun-arm64` | 架构状态、指令语义、单步与异常归参考执行器 |
| `mmu.rs`、`softtlb.rs`、`atomic*.rs` | `fyrun-arm64` | 保留架构权限、异常优先级、独占与原子行为。当前租约 CAS 使用 memory |
| `platform_trait.rs` | `fyrun-arm64/src/platform.rs` | 定义 CPU 需要的总线、系统寄存器、中断与时钟接口，移除板级类型 |
| `jit/{ir,lower,emit,tlb}/`、`jit/*.rs` | `fyrun-jit` | IR、寄存器分配、发码、缓存、跳板及快速访存归 JIT |
| `platform/vcpu_plat.rs`、`jit/ram.rs` | 三方拆分 | 通用租约读写归 memory，ARM 原子操作归 arm64，设备分发与机型上下文归 machine-arm64。JIT 只保留其访问窗口 |
| `smp/tlbi.rs` | `fyrun-arm64/src/coherence/` 与机型 `smp/` | 失效事件、代次和日志供解释器与 JIT 共用。唤醒线程和调度归机型 |
| `smp/telemetry.rs`、`exit_profile.rs`、`trace.rs` | 按数据生产者拆分 | 执行统计、退出原因、跟踪归 arm64，JIT 专用计数归 jit，发布和聚合归机型。解释器独立构建时不依赖 JIT 计数实现 |
| `smp/{runner,startup,vcpu_exec,idle,pause}.rs` | `fyrun-machine-arm64/src/smp/` | 机型选择引擎，拥有线程、启动、暂停、取消和多核回收 |
| `gic/`、`platform/{irq,timer,hv_adapter}.rs` | `fyrun-machine-arm64` | 中断控制器、计时器、PCI 中断路由归机型 |
| `platform/{linux,apple,control,gpu}/` | `fyrun-machine-arm64/src/` 下同名领域 | 保留板级引导、设备树、控制、图形和固件。共用 PSCI 服务从 Linux 子目录提升到机型公共层 |
| `platform/mod.rs`、`platform/machine.rs`、`platform/layout.rs` 等 | `fyrun-machine-arm64` 的 `lib.rs`、`config.rs`、`machine.rs`、`layout.rs` 等 | 配置校验、地址布局、接线和资源所有权分离。清点旧扁平导出并逐一迁移 |

### 7.2 必须先处理的反向引用

| 现有证据 | 拆法 | 阻止错误迁移的测试 |
| --- | --- | --- |
| `jit/fast_traps.rs` 的 `core_regs<P>()` 按类型名称判断平台 | 改为显式能力声明，默认关闭。先做这一步再改 ARM 包名 | 自定义平台仍可截获系统寄存器写入，内置平台快路径计数不丢 |
| `platform_trait.rs`、`jit/abi.rs`、`jit/probe.rs`、`jit/lower/sys.rs` 和跳板持有 `GenericTimer` | 以窄读取接口或只读时间数据代替具体计时器。寄存器编号归 CPU | 确定性时间、真实时钟、访问被拒绝、暂停恢复、定时器中断一致 |
| `state.rs` 借用 GIC 的 MPIDR 映射，平台默认方法读取 GIC 特定寄存器 | 提供统一 CPU 拓扑映射，实际中断查询由机型实现 | 每核 MPIDR、SGI 目标、IRQ/FIQ 优先级一致 |
| `interp/mod.rs` 直接创建 PSCI 的 `CpuOnGuard` | 显式传递本次调用的必要上下文，由机型消费。保留 HVC 与 SMC 的不同语义 | 次核首次启动、重复启动、并发启动和失败回滚 |
| `jit/ram.rs` 的 `LeasedRam` 回调板级 RAM 辅助函数 | 共享租约访问实现，禁止裸指针越过租约，区分主 RAM 与固件取指窗口 | 跨页、对齐、原子、只读固件、MMIO、DMA 失效 |
| 解释器和 JIT 从 `smp` 导入事件及统计，线程调度又构造两种引擎 | 事件先下沉，线程后迁移。由机型维护引擎分派和退出聚合 | 广播队列溢出、休眠核重入、停止与最终统计一致 |

### 7.3 何时独立 JIT

现有 `Tier1JitEngine<P>` 持有 `Interpreter<P>` 并使用解释器内部的 `Trap`、状态和慢路径。抽包前先列出所有跨边界访问，将读取解码结果和块上下文、提交可见 CPU 状态、回到参考执行器处理单步或异常、同步失效与中断分别封装。保留 `jit/cache.rs` 通过 host 获得可执行代码区的边界。

**放行条件**　解释器可独立构建。JIT 仅单向使用 CPU 接口。快速退出与慢路径交接后 PC、寄存器、向量状态、异常和已执行指令数一致。禁用统计时不引入每条指令的虚调用或锁。只有测试依赖私有机型时，改用最小平台或把该用例上移。

**暂缓条件**　若需要把整个解释器内部、所有异常表示和 JIT 上下文公开，暂留 `fyrun-arm64::jit`，用模块可见性和特性开关继续收缩接口。不得新增只有重导出的 JIT 空包。当前翻译方向明确为 AArch64 到 x86-64，暂不设计多语言通用编译框架。

### 7.4 为硬件 MMU 留出接入位置

本轮保留现有解释器与宿主态 JIT 的默认选择，保留现有序列化路由值。后续由机型在创建执行会话时选择可用后端。确认可读取能力、启动、运行一个有界执行片段、暂停、同步状态、失效、停止和释放资源后，再固定共享接口。

`fyrun-monitor` 的成立条件是能使用真实翻译后的代码，跑通受控单核工作负载并与现有后端比较执行结果。已有 WHP 探针留在 testkit。设备中断适配器继续用于设备接线。两者都不能代替生产执行后端。后续依次验证权限和异常、4K/16K 映射、设备访问、多核一致性、Linux 与 Apple 客体。性能比较必须固定翻译器与构建配置，避免把 JIT 优化收益记到地址转换上。

## 8. 改名与兼容策略

### 8.1 每个包按同一个清单迁移

1. 记录原包、目录、库导入名、特性、平台条件、测试目标、公开导出和全部调用者。检查仓外路径依赖，`publish = false` 不能证明没有调用方。
2. 先更新测试预算的历史映射与结构检查，再移动目录，修改成员路径、`[package].name`、工作区依赖、调用方依赖、特性转发和源码导入。每次只动一个领域。版本锁定的外部包不得借机升级。
3. 迁移时可短期使用 Cargo 依赖别名减少多包同时变化。每个别名必须有删除批次。禁止通过复制实现、空门面包、跨目录路径属性或把测试代码暴露给生产来维持旧导入。
4. 更新脚本中的 `cargo -p` 参数、日志解析、测试筛选、文档、CI 和打包测试。重新生成必要的锁文件条目，检查外部名称、版本、来源和校验和是否变化。
5. 运行受影响包及逆向依赖测试，比较迁移前后用例清单。检查 Git 的移动识别结果。纯移动尽量不混入格式化、逻辑变化或性能优化。

### 8.2 四类兼容对象

| 对象 | 约束与验证 |
| --- | --- |
| Rust 源码 | 提供旧到新导入对照。`vmm_core::memory::RegionLease` 迁到 `fyrun_memory::RegionLease`，整机入口从 `vmm_arm64_exec::platform` 迁到 `fyrun_machine_arm64`。执行器不反向导出机型 |
| CLI 与进程协议 | 固定 `probe`、`boot`、`run`、`arm64`、`img`、`hub` 的参数和退出码。比较 JSON 行 v1 的字段、事件顺序、断连语义和错误类型 |
| 状态与二进制 | 固定快照魔数、章节名、枚举表示、设备标识、GPU ABI、磁盘格式及配置默认值。基线创建样本，新构建恢复并执行一次可观察操作，原样本保留只读 |
| 外部兼容名 | `tools/release/package_runtime.py` 的 `reims-vmm` 与 `fyrun` 两种打包入口都验收。保留 Reims-Go、Reims GPU、外部库文件名及历史基准键 `reims`。新结果的展示层可统一为 FyRun |

## 9. 工具与测试迁移

### 9.1 先修正治理工具

| 位置 | 要做的事 |
| --- | --- |
| `tools/checks/workspace.py`、`check_layout.py` | 统一读取工作区成员、路径和包名。保留显式成员清单，独立扫描未知目录，避免新增包绕过审阅。无 Cargo 模式从清单取值，完整模式再与 metadata 比对 |
| `check_dependencies.py` | 按第 5 节检查允许边和禁止路径。分别处理 normal、dev、build、重命名依赖和目标条件。覆盖 CLI 的 `shared/`，同时检查两个机型方向 |
| `check_test_targets.py` | 对工作树、索引、HEAD、父提交及显式基线分别应用精确迁移映射。现有包名和目录同时变化时历史额度会变成零，必须先解决 |
| `test_audit.py` | 将变异条目改为“源码包、准确路径、测试包、测试目标、用例名”。删除递归猜测旧路径的逻辑。找不到源、命中多处或运行零个目标用例均失败 |
| `check_size.py`、`check_stubs.py`、错误与命名检查 | 核对按旧包名识别的限制和例外。逐项迁移必要规则，不为通过检查放宽全局阈值 |
| `verify.py`、`run_static_gates.py`、`verify_split.py` | 确保新增包被 Linux 交叉检查、定向测试建议、拆分测试模式与超时逻辑覆盖。更改根清单或锁文件时运行工作区验证 |
| `tools/bench/`、`tools/release/`、CI | 更新验证包命令与构建路径，使用旧报告回读、两类分发和两宿主构建测试。保留当前公开 CI 不携带私有镜像的边界 |

历史映射以“旧包 + 旧测试目标 → 新包 + 新测试目标”为单位。目标只能有一个当前所有者，纯改名按原名称继承。只接受源消失且目标唯一存在的迁移。测试须覆盖重复、缺失、篡改额度、只暂存一半、跨多个提交和浅克隆。工作区总额保持基线。迁移完成且所有受支持基线越过切换提交后删除过渡映射。

### 9.2 54 个集成测试入口如何继承

| 基线目标 | 首选归属 | 数量 |
| --- | --- | --- |
| `arm64_isa` | `fyrun-arm64` | 1 |
| `arm64_jit_core`、`arm64_jit_memory` | `fyrun-jit` | 2 |
| `arm64_devices`、`arm64_platform`、`arm64_smp`、`arm64_linux`、`arm64_macos` | `fyrun-machine-arm64` | 5 |
| `control_session`、`control_native_mode` | `fyrun-control` | 2 |
| `bus_atomic_replace`、`core_concurrency`、`core_safety_regressions` | `fyrun-core` | 3 |
| 其余现有入口 | 随各自包原名迁移 | 41 |

`core_concurrency` 和 `core_safety_regressions` 同时测试总线、内存、控制或快照。按用例拆出纯内存用例到 memory 单元测试，组合场景保留在 core 集成测试，按需显式声明开发依赖。避免开发依赖形成重复实例，确需完整宿主时将场景送往 testkit。原 ARM64 的公共夹具按最小总线和真实机型拆分。不能因为移动夹具而让 CPU 单元测试依赖整机。

比较清单按“包、目标、完整用例、特性、平台、是否忽略”记录。任何减少均要有旧用例到新用例的映射及断言复核。基线 54 是此次搬迁的约束，新增独立功能可以另行说明新入口的必要性。

## 10. 建议交付顺序

每批结束后应可独立编译和验证。纯改名提交与行为修改提交分离。下表中的批次按依赖排列，任一批失败时只撤回该批的代码与配套清单，不触碰用户数据和其他工作。

| 批次 | 修改范围 | 出口条件与回退位置 |
| --- | --- | --- |
| 01 冻结基线 | 固定提交、工具链、工作区成员、目标条件、用例清单、CLI 样例、旧快照、打包清单和同机性能 | 记录未覆盖平台和已有失败。先核对实施分支与本文基线的差异 |
| 02 工具准备 | 包发现、依赖种类、历史预算映射、审计目录定位、工具测试 | 旧工作区全通过，模拟改名、拆包与非法依赖均有正反例。可单独撤回 |
| 03 消除隐式耦合 | 拆 CLI 共享目录中的机型引用，将 JIT 类型名判断改为能力声明 | 以旧包名完成行为比对，失败时直接还原对应小改动 |
| 04 命名试点 | 先迁 `vmm-storage`，跑镜像 CLI 与测试。再迁虚拟化接口、WHP/KVM、GPU、devices、host、x86 和 testkit | 一组一个可回退提交。校验导入、平台条件、测试及发布产物 |
| 05 基础设施 | 分别迁 types 与 core，抽 memory，迁移具体内存消费者 | 验证 memory 独立构建、租约与 GPU 回归。删除临时内存导出后再继续 |
| 06 控制与适配 | 依次完成控制协议、服务器、设备接口、宿主适配和 runtime 退役 | 控制协议独立测试，旧客户端可用，设备与宿主无反向路径。失败停在独立适配器 |
| 07 ARM64 预拆分 | 按第 7 节解除计时器、GIC、PSCI、租约、统计、一致性和测试夹具依赖 | 原包内完成，先确认解释、JIT、SMP 与两种客体行为不变 |
| 08 拆出机型 | 新建 `fyrun-machine-arm64`，迁移板级实现和 5 个测试入口。其余执行代码归 `fyrun-arm64` | CLI、testkit 与新导入同批切换。失败时恢复到包内分组完成的版本 |
| 09 独立 JIT | 先收窄解释器接口，再提取 `fyrun-jit` 和 2 个测试入口，维护特性转发 | 无机型反向引用，差分与性能通过。达不到条件就保留包内模块 |
| 10 整机入口 | 先 ARM64 后 x86，下沉资源和会话管理。收回 CLI 对执行器的直接依赖 | 两机型启动与失败清理均通过。按入口独立回退 |
| 11 收尾验收 | 清点临时别名、旧路径、锁文件、打包与文档。更新架构页、使用指南与贡献说明 | 全量验证、受控实机和基准复测完成。按实际结果记录仍保留的边界与原因 |
| 后续独立项目 | `fyrun-monitor` 原型与同翻译器对照 | 不作为本轮完成条件，不在本轮改变默认执行路线 |

**第一组可直接安排的提交**　先建立一次可复核基线，再提交检查工具及反例测试，然后单独完成 CLI 共享目录清理与 JIT 能力声明，最后用 storage 试迁验证整套流程。若试迁导致无关依赖升级、目标漏跑或包名历史无法追踪，先修复工具再继续扩大范围。

## 11. 验收与回归

### 11.1 可执行检查

在仓根运行。以下是未来实施时的检查清单，包含尚未创建的目标。基线结果、命令输出和原始样本保存在本地忽略目录，文档只保留可复核的方法与结论。

```powershell
# 改动前及每次大范围切换后
git rev-parse HEAD
rustc -Vv
cargo metadata --locked --no-deps --format-version 1
cargo test --locked --workspace -- --list
cargo test --locked --workspace -- --ignored --list
python -B tools/checks/verify.py --tier l0

# 第一个改名试点后
cargo test --locked -p fyrun-storage
cargo test --locked -p fyrun --test cli_img

# 对应新包落地后
cargo test --locked -p fyrun-memory
cargo test --locked -p fyrun-control --no-default-features
cargo test --locked -p fyrun-control --features server
cargo test --locked -p fyrun-arm64 --no-default-features
cargo tree --locked -p fyrun-arm64 -e normal --target all
cargo test --locked -p fyrun-jit --features jit-stats
cargo test --locked -p fyrun-machine-arm64 -p fyrun-machine-x86
cargo test --locked -p fyrun-testkit --test arm64_oracle
cargo test --locked -p fyrun --features jit-stats
cargo tree --locked -p fyrun -e normal --target all

# 合并前
cargo build --locked --release --bin fyrun
python -B tools/checks/verify.py --tier full
```

定向验证可用 `python -B tools/checks/verify.py --tier l1 --base <起点提交>`。替换占位符后执行。目录改名时同时测试逆向调用者，不能只依赖变化路径推断。Windows 交叉编译和 Linux 实机运行分别记录。

### 11.2 验收矩阵

| 维度 | 必须提供的结果 | 失败时处理 |
| --- | --- | --- |
| 依赖图 | 第 5 节允许边、传递限制、默认和可选特性均核对，生产无 testkit | 回退最近新增的依赖，重新判断接口归属 |
| 测试 | 迁移前后完整用例对应表，忽略项和条件编译项分开列出，审计命中实际目标 | 查明缺失项，不通过放宽总额或跳过测试解决 |
| 客户端 | 同一请求得到兼容回复，两类分发目录、命令名和退出码符合旧客户端期望 | 恢复兼容名或原协议，单独评审破坏性变更 |
| 存储与状态 | 旧快照恢复、磁盘写入与停止、设备状态和恢复失败回滚 | 保留旧样本，恢复旧编解码路径 |
| 双宿主 | Windows WHP、Linux KVM 分别验证 x86 启停和取消，ARM64 在支持的宿主运行解释与 JIT | 未执行项标记“未验证”，不能用编译通过替代实机结果 |
| 整机 | ARM64 单核及多核 Linux，具备资产时验证 Apple 客体启动、图形、关机与恢复 | 使用只读基底和临时写层，按里程碑定位首个分歧 |
| 工程体验 | 记录冷构建、增量构建、CLI 链接时间和包级测试耗时 | 若额外边界引起明显放大，检查公共重导出、泛型及特性传播 |
| 运行性能 | 相同宿主、核型、构建参数与磁盘初态，报告纯计算、地址转换、调用、存储和真实整机耗时 | 单个关键场景持续回退时先定位提交，再决定是否保留拆分 |

**建议性能判据**　短负载做至少 7 组交错配对，长启动至少 3 组。将冷启动、热缓存和进程启动开销分别标明。记录实际预热次数、原始样本、中位数及波动。关键耗时增加超过 5% 触发复测。波动足以覆盖差异时不下结论。这个阈值是实施建议，尚未形成项目既有门禁。

本轮对照对象是同一工作区重构前后的构建。对外基准另行按同一版本、配置和负载比较。README 每个展示项应能追到原始报告，完整列出同组落后项和缺测项，区分裸机微基准与真实应用。

## 12. 最终交付与维护规则

- `README.md` 只保留产品定位、上手命令、可追溯结果和文档入口。`docs/ARCHITECTURE.md` 按实际依赖图更新，写清 x86 直接虚拟化、ARM64 翻译执行以及两条路径如何共用设备。
- `CONTRIBUTING.md` 说明命名、依赖、测试归属和新增工作区成员的步骤。参考页记录外部兼容名、协议版本与基准方法。过渡迁移清单退出后，将长期规则归入上述文档。
- 新代码优先进入已有领域。只有稳定边界、明确消费者和独立验证方式同时存在时才新增包。禁止把无人认领的逻辑持续堆入 types、core、host 或 shared。
- 结构验收以三项维护任务收尾。增加一条 ARM64 指令无需修改窗口和机型。新增一个 VirtIO 设备无需修改 CPU 翻译器。更换宿主渲染库无需更改设备协议。若其中任何一项仍需跨越无关领域，记录具体耦合和后续处置。
