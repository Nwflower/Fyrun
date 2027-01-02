# FyRun（符译）命令行与控制协议参考

本文档提供 **FyRun（符译）v0.1.0** 的完整命令接口、退出码约定、JSON 行控制通道（v1）、声明式调优配置以及进程外硬件扩展边界参考。

## 1. 顶层命令

| 命令 | 说明 |
| --- | --- |
| `fyrun [probe]` | 检测宿主机虚拟化能力（Windows WHP / Linux KVM），无需外部镜像 |
| `fyrun probe suspend --gpu-dylib <路径>` | 只读探测原生 `reims_vgpu` 库的持久化挂起能力，输出 JSON `{"supported": <bool>, "reason"?: "<原因>"}` |
| `fyrun boot [选项]` | 在 Windows x64（WHP）上通过 Q35 平台启动 Linux 内核或 UEFI 固件 |
| `fyrun run [--arch x86_64\|arm64] [选项]` | 跨平台虚拟机运行入口（默认 x86-64 Q35；`arm64` 自动转发至 `fyrun arm64`） |
| `fyrun arm64 [选项]` | 启动 ARM64 虚拟机（通用 Linux 平台与实验性 Apple 虚拟化兼容平台） |
| `fyrun img <子命令> [选项]` | 纯 Rust RAW / QCOW2 v3 镜像管理工具 |
| `fyrun hub <类型> [选项]` | 启动多虚拟机本地二层交换机、虚拟 USB-C 线缆或无线电总线 |
| `fyrun --version` / `-V` | 打印版本号并退出 |
| `fyrun --help` / `-h` | 打印帮助信息并退出 |

## 2. 退出码约定

| 退出码 | 含义 |
| --- | --- |
| `0` | 正常停止（客机关机、匹配 `--expect` 输出、显示帮助或主动关闭） |
| `1` | 运行时错误（例如设备故障、I/O 失败或 `img` 拒绝覆盖已有文件） |
| `2` | 命令行参数、配置或格式错误 |
| `3` | 宿主机虚拟化接口（WHP / KVM）不可用，或 `boot` 到达 `--timeout-secs` 超时 |
| `10` | 客体请求重启 |

## 3. 子命令选项概览

### 3.1 `fyrun boot`（Windows x64 WHP）

- **引导与计算**：`--kernel` 或 `--firmware-code`（二者互斥，后者可配 `--firmware-vars`）、`--initrd`、`--bootconfig`、`--bootconfig-param`、`--cmdline`、`--cpus`（1–8）、`--memory-mib`。
- **存储与初始化**：`--disk <路径>[,ro|,rw]`（最多 4 个 VirtIO 块设备，计入 cloud-init）、`--nvme <路径>`、`--cloud-init-user-data`、`--cloud-init-meta-data`、`--cloud-init-network-config`。
- **网络与外设**：`--net`、`--mac`、`--port-forward <[127.0.0.1:]宿主端口:客体端口>`、`--no-rng`、`--virtio-transport pci`。
- **显示与窗口**：`--gpu`、`--display <宽x高>`、`--gpu-backend <auto|2d|virgl>`、`--window`、`--window-title`、`--native-fullscreen`、`--exit-hotkey`、`--screenshot-out`。
- **快照与内存**：`--load-state`、`--save-state-on-exit`、`--prefault-limit-mib`（1–65536）。
- **控制与自动化**：`--control`、`--serial-log`、`--quiet-serial`、`--timeout-secs`、`--expect`、`--send`、`--send-after <模式=文本>`、`--send-delay-ms`、`--non-interactive`、`--verbose`。

### 3.2 `fyrun run`（跨平台 x86-64 / ARM64）

- **架构与引导**：`--arch x86_64|arm64`；x86-64 模式下在 `--firmware-code`（可选 `--firmware-vars`）与 `--kernel`（可选 `--initrd`、`--cmdline`）之间二选一。
- **计算与内存**：`--cpus`（1–64）、`--memory-mib`、`--mmio64-gib`、`--pool-mib`（偶数，2–65536）、`--bootorder`。
- **设备与平台特征**：`--nvme <路径>[,ro]`、`--virtio-blk <路径>[,ro]`、`--xhci`、`--virtio-net`、`--virtio-sound`、`--port-forward`、`--vsock-cid`、`--vsock-socket`、`--apple-profile`、`--applesmc-osk`。
- **图形与控制**：`--display <宽x高>`、`--window`、`--native-fullscreen`、`--exit-hotkey`、`--screenshot-out`、`--gpu-dylib`、`--gpu-rom`、`--control`、`--profile`、`--plugin-spec`。
- **状态与串口**：`--load-state`、`--save-state-on-exit`、`--serial-log`、`--quiet-serial`、`--expect`、`--timeout-secs`。

在 x86-64 上同时指定 `--apple-profile` 和 `--virtio-sound` 时，FyRun 在 `00:1b.0` 提供 ICH9 HD Audio，供 OpenCore 的 AudioDxe 播放启动声。固件控制静音和音量，macOS 26 进入系统后仍通过 VirtIO Sound 播放和录音。挂起时会丢弃宿主尚未播放的启动声。旧版快照若缺少 `ich9-hda` 设备段，恢复时会报错。请用原版本恢复并正常关机，再用新版冷启动。

### 3.3 `fyrun arm64`

- **引导与平台**：`--image`（别名 `--kernel`）、`--machine-profile <linux-virt|vmapple>`、`--firmware`、`--load-addr`、`--entry`、`--initrd`、`--cmdline`、`--dtb-out`、`--load-blob <路径>@<物理地址>`。
- **Apple 兼容平台专用**：`--vmapple-aux <路径>[,ro]`、`--ecid <十六进制>`、`--serial <字符串>`、`--xnu-boot`、`--xnu-ramdisk`、`--xnu-trustcache`、`--boot-fb-ppm`。
- **执行与调度**支持 `--cpus`（1–64，兼容平台上限 32）、`--memory-mib`（至少 16）、`--engine <auto|jit|interp|whp|monitor>`、`--monitor <路径>`、`--pauth <full|impdef|null>`、`--slice-budget`、`--budget`、`--realtime`。
  省略 `--slice-budget` 时使用机型默认值。使用 `--control` 或 `--vsock-socket` 会启用实时时钟等待。未指定 `--budget` 时，只有 `--timeout-secs` 或 `--control` 会解除默认总步数限制。
  冷启动和恢复快照时，显式指定的执行器不可用会报错退出。省略 `--engine` 或指定 `--engine auto` 时按宿主机能力、可用镜像与选项兼容性自动选择，并在标准错误输出中打印请求引擎、选中引擎与选择原因：在默认开启 `rootstock` 特性的 Windows x64 构建上，宿主机具备 WHP 且找到合格的 `rootstock.bin` 镜像时默认优先选择 Rootstock Monitor，否则选择 JIT；遇到 Monitor 不支持的选项（如 `--load-state`、调试跟踪或步数预算）时 `auto` 也会选择 JIT 并说明原因。
  Rootstock Monitor 后端支持 Linux 与 VMApple 平台以及控制通道、窗口键鼠输入、截图、暂停/恢复、网络、端口转发和声音。默认按可执行文件旁的 `../share/rootstock.bin`、`rootstock.bin` 顺序查找镜像，也可用 `--monitor <路径>` 显式指定；显式指定 `--engine monitor` 或 `--engine jit` 时不会静默回退，Monitor 启动后发生错误亦不会中途切换引擎。Monitor 后端当前不支持快照恢复与保存，运行中收到 `vm.snapshot.save` 时返回 `E_UNSUPPORTED` 且不在能力列表中声明 `vm.load_state`。
  实验选项 `--engine whp` 仅支持已启用 Windows Hypervisor Platform 的 Windows x64 宿主、`--machine-profile linux-virt` 和 `--cpus 1`。自动选择不会启用 WHP。分区创建失败、硬件执行失败或全程没有硬件执行的客体指令时，命令返回非零退出码。
  验证时检查 `actual_engine=whp` 和 `hardware_retired`。后者只统计硬件完成的 ARM64 指令。`hardware_pct` 是它占已完成客体指令总数 `guest_retired` 的百分比。`blocks` 统计完成的翻译块，`refills`、`loads`、`stores` 统计影子页填充和硬件访存，`slow_steps` 统计解释器步数，包括异常步骤。每块都要返回宿主，当前以正确性验证为主。
- **存储、网络与图形**：`--nvme <路径>[,ro]`、`--virtio-blk <路径>[,ro]`、`--net-nat`、`--net-mac`、`--vsock-cid`、`--vsock-socket`、`--window`、`--native-fullscreen`、`--exit-hotkey`、`--display <宽x高>`、`--reims-gpu-ram-import <on|off>`、`--display-width`、`--display-height`。
  - `--reims-gpu-ram-import <on|off>`（默认 `on`，须搭配 `--reims-gpu-lib`）控制是否使用共享内存后备并将客体 RAM 布局与句柄导入原生 Reims 图形库。仅在启用原生图形库且取值为 `on` 时分配共享内存，其余配置（未传 `--reims-gpu-lib` 或取值为 `off`）均保持匿名内存后备。创建或共享内存分配失败时不做自动重试，可显式改为 `--reims-gpu-ram-import off` 重试（代价为关闭硬件视频解码且显示/表面拷贝变多）。
  - `--port-forward <[127.0.0.1:]宿主端口:客体端口>` 可重复使用，须显式指定 `--net-nat` 或 `--net-mode nat`。例如 `127.0.0.1:0:22` 让系统分配本机 TCP 端口。可从 `ready` 事件、`status`、`port_forwards` 或 `forward.list` 的 `forwards` 字段读取实际地址。
  - `--window-title <标题>` 需要启用窗口。XNU 启动画面使用指定标题，默认值为 `FyRun ARM64 · BootArgs.Video`。原生 Reims vGPU 的窗口标题由渲染库管理，当前 ABI 没有设置标题的接口。
  - `--screenshot-out <路径>` 在退出时将 VirtIO-GPU 的第 0 路画面原子写入新 PNG 文件。该通道未激活时命令报错，原生 Reims 窗口的首帧事件不代表该通道已激活。XNU 启动画面可用 `--boot-fb-ppm` 导出。
  - `--pool-mib <N>`（别名 `--gpu-pool-mib`）指定 RAM 之后的 GPU 共享池地址空间，取值为 2 至 65536 之间的偶数，单位为 MiB。vmapple 的起点按 1 GiB 向上对齐，默认可用空间延伸至 1 TiB 边界。linux-virt 的起点按 2 MiB 对齐，默认不预留。
- **快照、控制与观测**：`--load-state`、`--save-state-on-exit`、`--control`、`--profile`、`--plugin-spec`、`--serial-log`、`--quiet-serial`、`--expect`、`--send`、`--send-after`、`--send-delay-ms`、`--timeout-secs`、`--emit-jit-stats`、`--telemetry-log`、`--trace-pc`、`--trace-el0-svc`。

在支持 WHP 的 Windows x64 宿主上，可直接运行以下验收用例，无需外部镜像。第一组验证串口、快照恢复和失败退出，第二组对照解释器验证 TLBI 后的重映射和写保护异常。

```powershell
cargo test --locked -p fyrun --test cli_arm64 whp -- --include-ignored
cargo test --locked -p fyrun-machine-arm64 --test arm64_smp whp -- --ignored
```

### 3.4 共享可选外设选项

适用于 `fyrun run` 与 `fyrun arm64`：

- `--net-mode nat|switch:<地址>[:nat]|bridge:<接口>`：选择网络模式（与 `--virtio-net` 或 `--net-nat` 互斥）。
- `--backing-root <目录>`：将 QCOW2 基础镜像链限制在指定规范目录下。
- 在 ARM64 的 `vmapple` 上，`--virtio-sound` 开启 VirtIO 扬声器。Reims-Go 已使用的 `--usb-uac` 具有相同效果。两者都不启用麦克风，录音需单独指定 `--microphone`。两项都关闭时，冷启动不会提供声卡。该机型未启用固件启动声。
- 请使用保存时的声音选项恢复快照。新版可以恢复旧版 `RVMMAR64` v1 快照，并保留原有 PCI 和 USB 布局直至冷启动。旧 USB 输入在未指定 `--microphone` 时只返回静音。新冷启动的 `vmapple` 保存 v2 快照，旧版 FyRun 无法读取。
- 在其他机型上，`--usb-uac` 仍挂载 USB 音频输入和输出。`--usb-trackpad` 挂载 USB 多点触控板。
- `--usb-cable <地址>` / `--wireless-bus <地址>`：连接本地 `fyrun hub` 提供的虚拟 USB-C 线缆或无线电总线。
- `--virtio-fs <标签>=<宿主目录>[:ro]`：向客体导出共享目录（默认可写）。
- `--virtio-console <端口名>`：挂载命名串口通道。
- `--reims-gpu-lib <路径>`：显式指定外部受信任的原生图形渲染库路径。

### 3.5 `fyrun img`

- `create [-f <qcow2|raw>] [--cluster-bits <9..=21>] [--backing <路径> [--backing-root <目录>]] [--overwrite] <路径> <容量>`
- `info [--json] <路径>`
- `check [--json] [-q] <路径>`
- `resize <路径> <容量|+增量>`
- `convert [-f <raw|qcow2>] -O <raw|qcow2> [--cluster-bits <9..=21>] [--overwrite] [--compact] <源> <目标>`
- `compact <路径>`
- `rebase -u -b <基础镜像> [-F <raw|qcow2>] <路径>`
- `snapshot list [--json] <路径>` / `snapshot <create|-c|apply|-a|delete|-d> <名称> <路径>`
  - Windows 上旧快照名可按系统代码页读取。显示名相同时，用 `snapshot apply --id <ID> <路径>` 或 `snapshot delete --id <ID> <路径>`。无法解码的名称和控制字符显示为 `\x{十六进制字节}`，原始字节随快照目录保留。

容量后缀不区分大小写：`K`/`KiB`、`M`/`MiB`、`G`/`GiB`、`T`/`TiB`（无后缀表示字节），且必须为非零的 512 字节整数倍。

### 3.6 `fyrun hub`

- `fyrun hub net-switch --listen <地址> [--nat]`：多虚拟机虚拟二层交换机，可选开启 NAT 上联。
- `fyrun hub usb-cable --listen <地址>`：点对点虚拟 USB-C 线缆枢纽。
- `fyrun hub wireless-bus --listen <地址>`：多虚拟机共享虚拟无线电总线。

`<地址>` 在 Windows 上为本地命名管道名，在 Linux 上为 Unix 套接字路径。就绪后向标准输出发送包含 `event`（`"ready"`）、`kind`、`listen`、`pid` 的 JSON 行；向标准输入发送 `quit`、关闭标准输入或触发 `Ctrl-C` 时停止。

## 4. JSON 行控制通道（v1）

通过 `--control` 开启，每行一条 UTF-8 JSON 消息，单行最大 **64 KiB**。

### 4.1 传输地址格式

- `stdio`：使用标准输入与标准输出。
- `pipe:\\.\pipe\<名称>`：Windows 本地命名管道。
- `unix:<路径>`：Linux 本地 Unix 域套接字（路径长度须小于 108 字节）。

### 4.2 主动事件

| 事件名 | 说明与关键字段 |
| --- | --- |
| `ready` | 虚拟机就绪，携带 `protocol`（`1`）、`pid` 与已绑定端口转发列表 `forwards` |
| `state` | 生命周期变化，停止时为 `state: "stopped"` 并携带 `reason` |
| `display.first_frame` | 首帧已呈现，携带 `width`、`height`、`frame_count`、`window_created`、`fullscreen_presented`（重建窗口时附带单调递增的 `window_gen`） |
| `display.window_state` | 原生窗口状态变更，携带 `window_gen`、`window_created`、`fullscreen` 与可选 `hwnd` |
| `input.hotkey` | 用户触发退出快捷键，携带 `action` 与 `hotkey` |

每个连接独立维护事件游标；窗口重建后旧代际的迟到回调会被忽略，即使订阅方短暂落后也能补发尚未看到的最新首帧事件。

### 4.3 请求与响应格式

请求形如 `{"id": 1, "method": "status", "params": {...}}`；成功响应包含 `id` 与 `result`，失败响应包含 `id` 与 `error`（含 `code` 与 `message`）。

| 方法名 | 参数 | 说明 |
| --- | --- | --- |
| `hello` | 无 | 返回协议版本、引擎版本、进程 ID、已实现的能力列表 `capabilities`，以及可选只读字段 `persistent_suspend`（`{"supported": <bool>, "reason"?: "<原因>"}`） |
| `ping` | 无 | 探活检查，返回 `ok`、`pong` 与 `protocol` |
| `info` | 无 | 返回协议版本、引擎版本、客体架构、CPU 数、内存（MiB）、进程 ID、能力列表，以及可选只读字段 `persistent_suspend`（`{"supported": <bool>, "reason"?: "<原因>"}`） |
| `status` | 无 | 返回运行状态、CPU 数、内存（MiB）、运行时长、退出次数与端口转发列表 |
| `power_button` | 无 | 触发 ACPI / 软关机信号 |
| `shutdown` | `{"mode": "acpi"\|"force"}`（可选，默认 `acpi`） | 请求软关机或强制停止 |
| `reboot` | 无 | 请求重启虚拟机 |
| `serial.write`（别名 `serial_write`） | `{"data": "<文本>"}` | 向客体控制台写入字节数据 |
| `forward.list`（别名 `port_forwards`） | 无 | 列出当前生效的本地 TCP 端口转发 |
| `vm_pause`（别名 `vm.pause`） | 无 | 暂停虚拟机执行 |
| `vm_resume`（别名 `vm.resume`） | 无 | 恢复虚拟机执行 |
| `vm_snapshot_save`（别名 `vm.snapshot.save`） | `{"path": "<路径>"}` | 保存虚拟机快照并返回写入字节数 |
| `display.info` | 无 | 返回分辨率、激活状态、帧计数以及当前窗口状态与 `window_gen` |
| `display.screenshot` | `{"path": "<路径>"}` | 保存当前画面截图并返回字节数 |
| `input.key` | `{"code": <整数>, "pressed": <布尔值>}` | 注入键盘按键事件 |
| `input.pointer` | `{"x": <整数>, "y": <整数>, "buttons": <整数>, "scroll": <整数>}` | 注入指针位置、按键位图与滚轮事件 |

会话层兼容旧客户端的 `cmd` 和 `args` 字段，分别对应 `method` 和 `params`，不能重复提供。新客户端请使用上表中的正式方法。以下短名仅由会话层按字面量处理，字段名或方法名使用转义时不要依赖短名展开。

- `snapshot.save` 兼容 `vm.snapshot.save`。
- `stop` 在参数省略、为 null 或空对象时请求强制关机。
- `quit` 仅接受空参数，在应答后结束本连接。IPC 服务可以继续接受新连接。ARM64 的唯一 stdio 会话正常退出或遇到 EOF 时，若虚拟机仍在运行，服务会请求停止。x86 控制服务未启用此断连策略。

### 4.4 控制通道错误码

| 错误码 | 含义 |
| --- | --- |
| `E_INVALID_JSON` | 请求不是合法的 JSON 对象 |
| `E_LINE_TOO_LONG` | 请求行超过 64 KiB |
| `E_UNKNOWN_METHOD` | 未识别的方法名 |
| `E_INVALID_PARAMS` | 缺少必填字段、类型不匹配或存在未知参数字段 |
| `E_UNSUPPORTED` | 当前机型或运行模式未实现该方法 |
| `E_NO_DISPLAY` | 未启用显示设备 |
| `E_NO_INPUT` | 未启用键盘或指针输入设备 |
| `E_INTERNAL` | 内部请求转换或响应序列化失败 |
| `E_VM_STATE` | 当前虚拟机状态不允许执行该操作 |

## 5. 声明式 JSON 调优配置（`--profile`）

`--profile <路径>` 接受最大 **64 KiB** 的普通 JSON 文件。校验器严格拒绝未知字段，并且**不会**改变任何客体可见的架构特征、内存布局或指针认证语义。

| 字段 | 类型与取值范围 | 说明 |
| --- | --- | --- |
| `schema` | 整数（固定为 `1`） | 必填，配置架构版本 |
| `id` | 字符串（1–96 字节，仅限字母、数字、`.`、`-`、`_`） | 必填，配置标识 |
| `vcpu_affinity` | `auto` / `performance-preferred` / `efficiency-preferred` / `numa-local` | 可选，虚拟 CPU 线程的宿主核心调度倾向 |
| `io_affinity` | 同上 | 可选，I/O 工作线程的宿主核心调度倾向 |
| `host_simd_cap` | `auto` / `sse2` / `avx2` / `avx512` | 可选，宿主 SIMD 代码生成上限（实际受宿主机能力约束） |
| `jit_code_cache_mib` | 整数（16–2048） | 可选，即时编译代码缓存大小（MiB） |
| `tlb_entries_per_vcpu` | 整数（256–65536，须为 2 的幂） | 可选，每个虚拟 CPU 的快表条目数 |
| `audio_period_frames` | 整数（64–8192） | 可选，音频缓冲区周期帧数 |
| `gpu_quirks` | 字符串数组（最多 64 项，每项 1–64 字节） | 可选，已知图形兼容性开关标识 |

## 6. 进程外硬件扩展边界（`--plugin-spec`）

社区及第三方硬件扩展只能通过**进程外协议（RDBP v1）**接入：

- **通信机制**：独立工作进程通过本地 IPC（命名管道或 Unix 套接字）握手，数据通路采用私有共享内存副本区、单生产者单消费者环形队列与系统事件通知；协议版本固定为 `1.0`，单条描述符固定为 `64` 字节。
- **支持的设备类别**：音频输出、音频输入、网络、USB、无线局域网、蓝牙、块存储、虚拟套接字与只读画面输出。
- **安全与隔离原则**：
  - 严禁向引擎核心动态加载第三方进程内扩展插件。
  - 扩展进程永远无法获取客体物理内存裸指针，也无法挂钩即时编译器、内存管理单元或中断控制器内部路径。
  - 每个插件的状态快照节体积上限为 **64 KiB**。
  - 如需使用外部图形渲染后端（例如用户自备的 `reims-vgpu` 或 VirGL 渲染库），必须由用户通过显式路径参数开启，且所有跨语言调用都收口在独立的图形隔离边界中。
