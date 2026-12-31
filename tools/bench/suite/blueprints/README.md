# ARM64 客体基准蓝图

## 约束
客体资源独立于主仓构建产物。优先直接采用上游程序和负载。自写代码限于适配、固定数据、校验和计时。适配过的子集具名，禁止声称上游套件总分。每轮一次调用，不预热、不校准重跑、不因噪声自动补跑。不同项目共享同一台已启动的无外网 Alpine 虚拟机，并行度和套件顺序进入指纹。默认单核，四核和八核单独测试，比较时整套条件匹配。安装和生成数据在计时之外。上游工具内部固定工作量允许，禁止多样本求均值充当单轮。

## 逐项验收清单

执行清单由[选择策略](../policy.py)生成，以下列出可用配方。固定项和替补互斥。见[预先定义的权重及修订](coverage-01.md)、[轮换规则](../../README.md)和[验收记录](../../baselines/README.md)。[嵌套虚拟化候选](nested.md) 暂未启用。

|ID / 模块|上游与固定输入|计时起止与验证|快速目标 / 标准 / 完整|
|---|---|---|---|
|boot / 主|Alpine 6.12.115，八核和块盘用 virt，其余默认 rpi，每组共用 cpio，禁 KASLR|创建进程到 init 完成挂载、核数与内核校验、串口 READY。含镜像装载，报告同档冷启|单次 / 单次 / 单次|
|sqlite / apps|SQLite 3.50.4 speedtest1 --testset main --memdb --verify|从 exec 到进程结束，匹配独立原生校验散列|size 1 / 5 / 20|
|python / apps 替补|pyperformance 1.12.0 json_loads，CPython 3.12|进程启动到真实负载完成。使用上游固定数据和执行函数，跳过 pyperf 多轮调度，验证解码数据，披露子集|1 个 / 扩大 / 扩大|
|zstd / apps|Zstandard CLI、固定真实 SQLite 源码|固定压缩，滚动可换解压，二选一，SHA-256 在计时外核验。固定单线程|约 1 MiB / 4 MiB / 全量|
|git / builds|Git CLI，固定上游源码树生成的离线仓库|空工作区 checkout 或索引 grep 二选一，校验树和命中内容，准备仓库不计时|小仓 / 中仓 / 全量|
|gcc / builds|Alpine GCC 14 + SQLite 官方源码|编译开始到产物完成，验证目标格式或链接并执行。明确子集和优化参数|最小真实源码 / 中型模块 / amalgamation|
|busybox / builds|BusyBox 1.37.0 原版源码 + make|预配置在计时外，构建目标到生成结果，校验目标。多核用 -j 等于核数|跳过 / 目标子集 / clean build，支持 1、4、8 核|
|process / os|rt-tests 2.10 hackbench 管道进程模式|一次实际 OS 进程或 IPC 任务，核验退出和输出。不调用多轮自动标定，必要时用另一原版上游测试并记录原因|小 / 中 / 大|
|memory / os 替补|Alpine memtester 4.7.1 原版内存模式测试|一次程序、核验结果，仅检查内存读写与比较，不推断缺页或 CoW|小 / 中 / 大|
|jit / [dynamic](dynamic.md)|LuaJIT，AWFY Mandelbrot|匹配上游答案和已执行 ARM64 机器码轨迹|130 / 500 / 1000|
|runtime / [dynamic](dynamic.md)|CPython，pip help install|首次进程加载到完整帮助，核对命令与选项|仅 full 默认|
|blas / [numerics](numerics.md)|OpenBLAS SGEMM|核验完整矩阵、实际工作线程和 ASIMD|256 / 384 / 512|
|faults、cow / [vmemory](vmemory.md)|Linux v6.12 自测子集|缺页重映射和父子写时复制分别核对实际计数与隔离|256 / 1024 / 4096 页|
|service、tcp / [platforms](platforms.md)|BusyBox httpd、wget|首次健康响应与后续独立文件下载，核验内容|standard 与 full 默认|
|idle / [platforms](platforms.md)|BusyBox sleep|5 秒宿主进程树 CPU 计量与存活验证|仅 full 默认|
|disk / [platforms](platforms.md)|fio 3.39|4 MiB 直写及读验，独立 RAW 盘|仅显式选择|
|micro / 主|已有 Suite A、B 共享 ARM64 镜像，系统负载按 RAM 基址区分|进程墙钟与输出摘要校验，内部诊断，不给 OS 打分。原生仅计算|独立运行|
|macos / 主|26B131，独立 overlay 和 AUX，4 核|独立长测，按真实启动事件记录时间。首帧不得写成交互完成|单独显式启动|

## 工作负载模块接口 v1
workloads 下模块各导出 register(plan)。标准库 Python 3.13，宿主 Windows。模块级复现命令在 tools/bench/suite 下执行，缓存路径均相对于 .debug/bench。每个模块附 blueprints/同名.md，说明上游版本、来源、裁剪、命令、许可证、验证和未覆盖项。详细配方见 [应用](apps.md)、[构建](builds.md)、[系统](osbench.md)。
- plan.level 为 quick / standard / full，plan.cores 为 int，plan.cache 为绝对 Path。用 if plan.want("sqlite"): ... 支持按组选择，选择组名见表首列。不适用档位应跳过并在文档说明。plan.packages("git",...) 自动加入对应 APK 和共享库依赖。基础环境已含 /bin/busybox --install -s /bin 及 /bin/sh、/lib/ld-musl-aarch64.so.1、proc、devtmpfs，根目录可写，HOME=/tmp，PATH=/usr/bin:/bin:/usr/sbin:/sbin。无外网。
- plan.file("/absolute/guest/path", bytes_or_str, mode=0o644) 添加普通文件，自动父目录。plan.setup("shell") 在所有项目计时前执行。plan.case("unique_name","shell command",check="shell assertion",before="shell preparation",source="https://...",version="...",variant="upstream")，name 仅小写字母数字下划线。BusyBox ash set -eu -o pipefail，三个片段在同一子 shell，起始 cwd=/，before 在开始标志前，check 在结束标志后，非零触发失败。重定向大输出，避免 UART 干扰。每个 check 必需，测试逻辑不得自行计时或发送标志。
