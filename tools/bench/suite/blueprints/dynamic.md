# 动态运行时基准

适用于 [扩展蓝图 01](coverage-01.md) 中的 runtime 和 jit。两项分开计时，固定工作量，均不预热、不做同一程序的多轮统计。对应上游链接会写入夹具和成绩。

## runtime · CPython 首次启动与加载 pip

使用 [Alpine 3.22 aarch64 的 python3](https://pkgs.alpinelinux.org/package/v3.22/main/aarch64/python3) 3.12.16-r0（PSF License）和它随 ensurepip 所带的 [pip 25.0.1](https://github.com/pypa/pip/tree/25.0.1/src/pip/_internal/commands)（MIT，附带依赖另有各自许可）。包与共享库由 packages.lock.json 锁定。检查 ELF 的 PT_INTERP 为 /lib/ld-musl-aarch64.so.1，动态链接 libpython3.12.so.1.0。离线测试也验证上游 pip wheel 的 SHA-256。

命令为 PYTHONPATH 指向该 wheel 后运行 python3 -B -S -m pip help install。无包安装和联网，无预编译缓存写入。计时从 Python 启动到 CLI 完成，含动态链接、模块装载与帮助文本生成。程序退出码必须为 0，在计时外检查 pip install、--upgrade-strategy、--no-deps 三个标志。此项使用未改动的上游命令，标注 upstream。不同档位使用同一命令。

按冷启动指标解释时，应让 runtime 在该次启动里先于其他 CPython 任务，或显式单独运行。若 CPU 翻译缓存或页缓存已由另一 Python 项填充，该结果仅代表新进程启动。该项不包含软件安装和网络访问。

## jit · LuaJIT 执行上游 Mandelbrot

- 运行时采用 [OpenResty LuaJIT](https://github.com/openresty/luajit2) 的 [Alpine 原版 ARM64 2.1_p20240815-r1 包](https://pkgs.alpinelinux.org/package/v3.22/main/aarch64/luajit)，MIT 许可。二进制直接读取自 APK，使用已锁定的 musl 和 libgcc。
- 负载采用 [Are We Fast Yet 的 Mandelbrot](https://github.com/smarr/are-we-fast-yet/blob/18be3568b637d26f84fb6b2d2aa108436cd7cfb9/benchmarks/Lua/mandelbrot.lua)，依赖同一提交的 benchmark.lua 与 mandelbrot-fn.lua。上游代码不作修改，保留原文件内的 MIT 与 BSD-3-Clause 声明。三档边长为 130、500、1000，使用上游自身的校验逻辑，预期结果为 232154、3233055、12761391。
- 驱动只调用一次上游 inner_benchmark_loop。计时包括 LuaJIT 启动、编译、负载和取证回调，故标注 adapted，不声称 AWFY 全套成绩。驱动自身和观测函数禁用 JIT，原版计算函数保持正常编译。
- 检查 JIT 已开启、架构为 arm64、上游结果正确。通过 trace start 关联原计算函数和 trace ID。只接受同一 trace 发生 texit 实际退出事件且 jit.util.tracemc 有非空机器码。串口记下边长、架构、trace ID、代码字节数和 texit。只生成代码但没有执行证据，或解释执行得到正确答案都不能通过。
- 该证据说明客体 LuaJIT 编译并执行了生成的 ARM64 指令，不能说明全部指令都走了 trace，也不能推断宿主 JIT 每条指令都已优化。

## 离线复现

python -B prepare_dynamic.py 只在缺文件时获取固定版本上游文件，校验后生成 cache/dynamic/manifest.json。CPython 依赖复用主夹具。python -B -m unittest test_dynamic -v 在宿主核对原版 wheel、ELF、输入锁和任务注册，不代替 ARM64 整机验收。
