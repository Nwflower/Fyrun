# FyRun 基准测试

统一入口为 `python -B tools/bench`，以下命令在仓库根目录运行。日常用 **Quick**，排查改动用 **affected** 或 **--only**。[基准记录](baselines/README.md) · [负载蓝图](suite/blueprints/README.md) · [选择规则](suite/policy.py)

## 首次准备

需要 Git、Python 3.12 以上、Clang、LLD 和 llvm-objdump。工具从 PATH 查找，也可设置 CLANG_BIN。正式采集环境为 Windows x64。Rust 工具链配置见[构建指南](../../docs/guides/quickstart.md)。在需要 MinGW Clang 链接器的主机上将其目录加入 PATH。

~~~powershell
cargo build --release --locked -p fyrun
python -B tools/bench prepare
python -B tools/bench quick --plan
python -B tools/bench quick
~~~

prepare 按[源码锁](suite/sources.lock.json)、[包锁](suite/packages.lock.json)和[设备依赖锁](suite/platform.lock.json)下载并校验上游资源，交叉编译客体程序，封装 Quick。依赖缺失时需要联网，上游下架时须恢复同摘要的缓存或明确更新依赖。只向仓库的 `.debug/bench/` 写入缓存、夹具、运行日志和本机基线。不会自动编译主仓。FYRUN_BIN 可指定独立 Release 二进制。

## x86-64 Linux

在启用 WHP 的 Windows x64 宿主上，FyRun 用 Q35 启动 Alpine x86-64。默认架构仍为 ARM64。x86-64 支持单核 Quick 和单独选择的 service、tcp，使用 [独立的内核与软件包锁](suite/x86_64.lock.json)，沿用 Quick 的工作量和输出检查。架构、内核和客体程序均进入夹具签名。重放时由夹具选择架构。

~~~powershell
python -B tools/bench prepare --arch x86_64
python -B tools/bench quick --arch x86_64
~~~

上面的 Quick 启动一次，包含 10 项。要复现 [x86-64 的 12 项分组测量](baselines/x86_64.md)，准备后改用以下四条命令。每组只启动一次，启动时间取第一组。加上 `--wait-quiet 180` 可以在启动前等待空闲。

~~~powershell
python -B tools/bench quick --arch x86_64 --only gcc,process,blas
python -B tools/bench quick --arch x86_64 --only sqlite,git
python -B tools/bench quick --arch x86_64 --only zstd,faults,cow,jit
python -B tools/bench quick --arch x86_64 --only service,tcp
~~~

## 固定档与轮换

每个引擎每项执行一次，不预热、不取平均、不自动补跑。各档独立运行，只启动一次 Linux，默认 FyRun、1 vCPU、1 GiB RAM。下列数量包含启动，空闲项只观察 CPU 时间。

| 命令 | 项数 | 主要负载 |
|---|---:|---|
| quick | 10 | Linux 启动、SQLite speedtest1、Zstd 压缩、Git checkout、GCC、hackbench、Linux 缺页与 CoW、OpenBLAS、LuaJIT |
| standard | 13 | 放大固定输入，增加 BusyBox 辅助程序构建、HTTP 就绪和回环 TCP |
| full | 15 | 完整 SQLite amalgamation、BusyBox 干净构建，增加 CPython 首次加载 pip 和空闲观察 |

每方向最多两项，默认档均排除滚动候补。显式 rolling 用同方向的一个候补替换一个固定项目，顺序及其余项目不变。UTC 日期序数对 4 取余，也可指定 --epoch 固定选择。0 为 Git 索引检索替换检出，1 为 Zstd 解压替换压缩，2 为 pyperformance JSON 替换 LuaJIT，3 为 memtester 替换重映射。轮换不能与 --only 或自定义配方叠加。不同夹具单独建基线。

~~~powershell
python -B tools/bench affected --changed crates/fyrun-jit/src/lower/mem.rs
python -B tools/bench quick --cores 8
python -B tools/bench quick --only process,blas --cores 4 --kernel virt
python -B tools/bench rolling --level quick --epoch 2
python -B tools/bench full --cores 4 --plan
python -B tools/bench quick --only disk
python -B tools/bench pack --recipe tools/bench/suite/examples/sqlite-cli.json
~~~

- --plan 只装配并核验输入。affected 默认读 git diff HEAD，未跟踪文件请用 --changed 显式传入。--only 使用[注册组名](suite/blueprints/README.md)。
- --cores 可选 1、4、8。默认 auto 为 1、4 核选 rpi 内核，该内核最多启用 4 个 CPU。8 核自动选 virt。比较核数时，三个配置都传 --kernel virt，使用相同输入。核数由客体 /proc/cpuinfo 复核，OpenBLAS 另验进入计算内核的工作线程数。
- fio 显式独立运行，专用 virt 内核与每次新建的 64 MiB RAW 文件。对照引擎暂限 QEMU。HTTP 与 TCP 只使用客体回环。
- micro 为独立诊断，默认 11 项，依赖 .debug/oracle，native 仅支持纯计算对照。macos 依赖本机独立镜像，详见[适配器](suite/macos.py)。两者均不纳入 Full。
- [上游来源与校验](suite/blueprints/README.md)随项目进入夹具。新负载通过 [Plan](suite/fixture.py) 注册或使用[可信本地 JSON 配方](suite/examples/sqlite-cli.json)。before 和 check 分别在计时窗前后执行。upstream 表示运行原版程序，adapted 表示本地适配或上游子集，链接指向上游实现。

## 采集与比较

首页的 12 项数据来自[四组单核夹具](baselines/README.md#复现)，各组独立运行。

~~~powershell
python -B tools/bench quick --wait-quiet 180
python -B tools/bench quick --engines fyrun,rootstock,qemu --wait-quiet 180
python -B tools/bench replay --fixture <夹具指纹前缀>
python -B tools/bench pin --run <合格记录ID> --engines fyrun
python -B tools/bench compare --run <记录ID>
python -B tools/bench compare --run <记录ID1> <记录ID2> <记录ID3>
~~~

尖括号及内容换成命令打印的 ID。Windows 默认绑定 P 核，可用 --affinity 指定掩码。--wait-quiet 以秒为上限，在每个引擎启动前等待连续 10 秒宿主 CPU 不超过 10%，超时跳过启动并报错。等待时间单列。运行中每 0.5 秒检查扣除被测进程树后的后台 CPU，任一采样或启动前 CPU 超过 15% 时标为 NOISY。缺失采样同样不能用于比较。校验失败、缺少标记、超时、未正常关机或二进制变化均使整次引擎结果失效。退出码 0 仍需核对噪声状态，1 表示执行失败，2 表示存在未支持项目或参数错误。

- `.debug/bench/fixtures/<SHA-256>/` 封存 fixture.json 与 guest.cpio。所有引擎复用同一份输入，重放检查清单、内核和镜像摘要。--refresh 从依赖重新装配。
- `.debug/bench/runs/<ID>/` 保存 result.json、report.md、串口及退出日志。measurements.json 提供省略本机路径、进程名和命令行的摘要。启动从创建进程到客体 READY。单项使用宿主单调时钟接收 BEGIN 和 END 的间隔。整机耗时含校验和关机。短任务对串口和系统调度敏感。
- pin 仅接受 OK，保存可移植摘要至 `.debug/bench/baselines/<签名>/`。本机基线优先，其次读取[仓库基线](baselines/README.md)。签名必须匹配宿主、绑核、夹具、协议与档位。新采集自动对照，compare 可离线复核。负百分比表示耗时缩短。历史范围仅用于识别波动，不生成额外轮次。

### 离线汇总多次 Linux 测量

用同一份夹具分别执行多次 `replay`，再把所有运行 ID 传给 `compare --run`。单个 ID 仍与固定基线比较。多个 ID 在第一条记录的 `comparison/` 下生成 `distributions.json` 和 `distributions.md`，保留原始记录和较慢的有效样本。重复 ID 会报错。全部被排除时仍写报告，命令返回 1。

每组固定程序摘要、请求及实际后端、宿主和绑核、内存、vCPU、架构、PAuth、内核和客体摘要、夹具、负载规模、缓存状态及是否启用性能计数。报告列出组间变化的字段。比较 1、4、8 核时固定 `--kernel virt` 并分别采集，每种核数单列。单项报告样本数、中位数、中位绝对偏差（MAD）及范围。编译毫秒、慢退出和退出分析计数按整次启动分别汇总，未输出的计数器不补零。

若记录含有 `cpu_times`，报告另列各项宿主进程 CPU 时间（CPU ms），仅统计有读数的样本。使用 `--jit-stats` 采集的 FyRun ARM64 记录单独分组，即使日志缺少计数器也不会混入普通计时。单轮结构指标仍在各自的 `report.md` 中。

当前采集每次新启进程，`cold` 指翻译缓存冷启动，不代表清空了宿主页缓存。离线报告会把明确标记的 `warm`、`persisted` 记录分别分组。FyRun ARM64 从命令行读取请求，从运行结束的引擎记录读取实际后端。只有选择日志、发生后端回退、身份不全、噪声超标或串口校验失败的记录均列出原因。旧记录缺少这些证据时仍可单独查看。常规冷启动可继续与匹配的旧基线比较。Rootstock 适配器目前没有提供完整的执行和 PAuth 证据。

## ARM64 架构实验

日常诊断沿用单轮。改变默认执行路径、宣称性能提升或验收阶段成果时，按[架构决策标准](../../docs/ARCHITECTURE.md#arm64-北极星目标与验收)执行正式 A/B。在实验记录或 PR 中逐项填写下表。

| 时点 | 必填证据 |
| --- | --- |
| 改动前 | 真实任务、耗时分布、瓶颈假设、唯一变量、预期阈值和停止条件。预先选定主任务、计时起止点和不得回退的项目。 |
| 对照准备 | 记录双方提交和二进制摘要、编译选项、请求与实际后端、客体和夹具指纹、PAuth 模式、vCPU 与宿主线程配置、内存、绑核和缓存状态。除实验变量外保持一致。先核对计算结果、异常与副作用、退出码、关机和进程清理。 |
| 正式计时 | 固定同一组性能核，背景 CPU 不超过 10%，可用内存至少 8 GiB。至少 3 轮有效配对，按 A→B、B→A 交替。保留每轮原始记录、顺序、被排除的样本与原因。干扰或采样缺失使整对失效。 |
| 复测与决策 | 逐项报告中位数、范围、最慢项、绝对差与相对变化。分列冷启、缓存命中、稳态和多核结果。附正确性差分、整机复测、未覆盖项及保留、撤回或待补证的理由。 |

现有命令每次执行一轮。用 `FYRUN_BIN` 选择对应构建，按同一指纹重放，逐轮保存运行 ID。[ARM64 Linux 启动命令](suite/runner.py)显式选择 `jit`，替换二进制不会自动测到 WHP。硬件实验须另存显式选择后端的命令与实际执行日志。正式实验需额外核对后台采样和可用内存，`--wait-quiet` 和单轮 `OK` 只覆盖部分条件。

单独采集带诊断开关的剖析数据，避免将采样开销混入正式计时。按客体 BEGIN/END 标记取计数器增量，启动与关机单列。若只有全程累计值，只能归因到整组。不要混用不同夹具、后端或缓存状态的记录补齐轮次。

## 可选对照与测试

QEMU 从 PATH 或 FYRUN_QEMU_AARCH64 查找。Rootstock 需在 .debug/external/rootstock 准备[对应提交](https://github.com/steelbrain/rootstock/tree/40973d97b77df82c697debfa5941440446860b8a)，另需对应的 .debug/target-rootstock/x86_64-unknown-none/release/monitor 和 Cargo 缓存。运行 `python -B tools/bench prepare --rootstock` 构建独立的 [Linux 启动适配器](suite/root-linux/src/main.rs)，只在对照程序内链接上游。共享 rpi 内核可适配当前 WHP 地址宽度。板级设备树、计时器和监控核实现仍可能不同。

~~~powershell
python -B -m unittest discover -s tools/bench/tests
python -B -m unittest discover -s tools/bench/suite -p "test_protocol.py"
python -B -m unittest discover -s tools/bench/suite
~~~

前两条无需镜像，常规验证和 CI 会运行工具、协议、计划和评分测试。第三条在 prepare 后离线校验完整套件，缺少真实负载或摘要不符时会失败。既有 [发布卡片工具](cli.py) 和 [A/B 计划工具](rolling_bench.py) 保留独立用途，不参与客体默认执行。
