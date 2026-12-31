# OpenBLAS SGEMM 蓝图

## 目标与来源

`blas` 组的 `openblas_sgemm` 使用 [OpenBLAS 0.3.28](https://github.com/OpenMathLib/OpenBLAS/tree/v0.3.28) 的 CBLAS 接口。Alpine 3.22 的 AArch64 [openblas-0.3.28-r0.apk](https://dl-cdn.alpinelinux.org/alpine/v3.22/community/aarch64/openblas-0.3.28-r0.apk) 提供原版 pthreads 动态库，openblas-dev 提供原版头文件，许可证 BSD-3-Clause。libgfortran 14.2.0-r6 和 libgcc 来自同版 Alpine 的 GCC 运行库。仅供本机测试。每项报告保留上游链接、APK 来源和哈希。

标为 adapted。适配器从标准输入读取固定矩阵，调用一次 cblas_sgemm，输出完整结果。原版吞吐量驱动器有循环和计时逻辑，故此处只复用库和真实计算内核。禁止校准、暖机、重试和平均。用例单独启动时的示例为 `python -B bench.py quick --only blas --cores 1`，同内核扩展测试给每档都加 --kernel virt，核数可取 1、4、8。

## 固定输入与验收

| 档位 | M = N = K | 单次乘加工作量，按 2N³ 估算 |
|---|---:|---:|
| quick | 256 | 33,554,432 FLOP |
| standard | 384 | 113,246,208 FLOP |
| full | 512 | 268,435,456 FLOP |

- 输入采用行优先小端 FP32，矩阵 A、B 分别以 23、29 为周期确定性生成，均含正、负、零值，元素为整数除以 16。固定 α = 1、β = 0，执行 C = AB。1、4、8 核采用完全相同的输入和独立校验值，只改变工作线程数量。
- 宿主用整数点积逐一计算每种行与列的组合，展开得到所有元素并编码为小端 FP32。即使用最大尺寸，累加的整数绝对值仍小于 2²⁴，且二进制缩放精确，允许验证全部输出字节。客体在计时后检查完整 SHA-256。输入和预期输出的摘要均写入 fixture。
- 计时覆盖装载动态库、读写内存文件系统、一次矩阵计算、线程管理和适配器成本。宿主生成输入、校验输出和 Linux 启动独立。此项评估客体单次应用调用，不能据此推算纯内核峰值吞吐。
- 构建检查锁定 ELF 的 sgemm_kernel 反汇编，保存 ARM NEON 向量 `fmla ... .4s` 静态计数与首条指令。运行时检查 AT_HWCAP 的 ASIMD，读取 OpenBLAS 配置和 core，使用动态符号转发器统计真正进入至少 8×8×8 内核的不同工作线程。转发器按固定 0.3.28 ARMV8 ABI 原样调用原库，要求实际线程数和库线程配置都等于 vCPU 数。记录的静态指令数不等同于动态指令退休计数，也不证明线程始终同时运行。
- 更换 OpenBLAS 或编译器后重建并重新审查 sgemm_kernel 签名、动态导出与分块阈值。缺少后端、动态符号转发或对应线程数证据时不接受该结果。

## 准备和验证

沿用 tools/bench/suite/build.py 已准备的 cache/sys，CLANG_BIN 指向包含 clang、ld.lld 与 llvm-objdump 的 MSYS2 目录。执行 `python -B prepare_numerics.py`，或已有 APK 时加 `--offline`。缓存限于 cache/numerics，manifest.json 锁定 APK、库、适配器源码与二进制。整个夹具另以主框架归档指纹为准。执行 `python -B -m unittest -v test_numerics` 可离线验证独立矩阵乘积、同档同输入、单次调用、损坏和缺失 SIMD 证据的拒绝逻辑。
