# 构建与版本控制负载

接口见 [工作负载约定](README.md)。三项都用上游二进制和上游源码，命令、选材和结果检查由本项目组合，均标为 adapted。成绩衡量离线 Alpine 客体里的操作耗时，不能当作 GCC、Git 或 BusyBox 官方评分。

## Git 检出与检索

- 上游为 [Git 2.49.1](https://git-scm.com/docs/git)、[SQLite 3.50.4 源码包](https://www.sqlite.org/2025/sqlite-src-3500400.zip)。Git 使用 GPL-2.0-only，SQLite 核心在公有领域。保留源文件原有版权说明。
- 固定数据由按路径排序的 SQLite 上游 C 和头文件组成。quick 选前 12 个，standard 选前 100 个，full 含全部 389 个。没有下载、网络传输和提交历史遍历。
- 宿主执行上游 git fast-import，固定提交作者、时间、对象格式和分支，禁用用户与系统配置。在临时目录外只保留快照对象。封装进客体时仅写入对象、HEAD、源引用和最小配置。客体初始没有已检出的文件或索引。仓库配置固定本地用户名和邮箱，避免写 reflog 时自动推断邮箱，让离线客体等待主机名解析超时。
- git_checkout 只计 git checkout -q --detach refs/heads/source。核对 HEAD 并逐文件校验 SHA-256。滚动替补 git_grep 仅用 git read-tree 建立索引，按 vCPU 数指定线程，运行 git grep --cached -l -F sqlite3_。按顺序对比命中文件列表的 SHA-256，参考结果在宿主直接读取原始源码计算。校验时间均在测量区间外。
- 两项互斥。grep 衡量内存盘仓库的索引和对象检索，不能代表冷盘随机读取。

## GCC 编译 SQLite 上游目标

[GCC 14.2.0](https://gcc.gnu.org/gcc-14/) 由 Alpine 提供，许可证为 GPL-3.0-or-later，运行库遵循各自例外条款。使用上述源码包和 [amalgamation 3.50.4](https://www.sqlite.org/2025/sqlite-amalgamation-3500400.zip)。

|档位|直接输入|单次计时命令|计时外验收|
|---|---|---|---|
|quick|tool/varint.c|gcc -O0 编译并链接|运行 300，要求返回 300 = 82 2c|
|standard|tool/lemon.c|gcc -O2 编译并链接|运行 -x，要求返回 Lemon version 1.0|
|full|sqlite3.c|gcc -O2 -c 编译单个翻译单元|目标非空，readelf 确认 AArch64，nm 确认 sqlite3_open 文本符号|

计时从启动编译器前开始，到进程成功结束为止。快速和标准档包含链接，完整档不含链接。不同档位不能用来计算加速比。

## BusyBox 原版 kbuild

[BusyBox 1.37.0](https://busybox.net/downloads/busybox-1.37.0.tar.bz2) 使用 GPL-2.0-only。使用上游 Makefile 和脚本，宿主解包到只包含源文件的内存盘，保留文件模式。每次启动均从新解包的源码开始，make -j 与 vCPU 数一致，需单独建立 1 核、4 核夹具。构建日志留在客体临时目录，错误流供诊断。

- quick 省略。
- standard 只装入 scripts 目录并调用上游 scripts/Makefile.build，构建 scripts/basic 的 fixdep、split-include 和 docproc。三项全部可执行才通过。该项不代表完整编译。
- full 在计时前执行 make defconfig，禁用依赖旧内核网络定义的 TC applet。计时运行 make -jN busybox，要求可执行并使用新生成的程序执行 echo，自检输出必须匹配。不计源包解压和初始配置。
- 该项首次从干净源码构建，无编译缓存。不同内核头、编译器或配置均需单独建基线。

## 复现

源码文件按 workloads/builds.py 中的 LOCK 做 SHA-256 校验。工具链及库使用 packages.lock.json 锁定。宿主需有 Git。离线模块测试命令为 python -B -m unittest test_builds -v，覆盖三个档位、分组、输入变更拒绝、真实离线检出和搜索。整机通过状态以本次夹具报告为准。
