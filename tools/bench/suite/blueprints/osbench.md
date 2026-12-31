# Linux 调度与内存专项

hackbench 为固定项，memtester 为滚动替补。两项都运行未经改写的上游程序，使用共用客体串口边界测量进程墙钟。启动、安装、结果匹配在计时段外，进程创建、执行、子进程回收和向内存盘写日志在计时段内。每项仅启动一次，不用客体内报告的时间排名。

## process · hackbench_pipe

采用 [rt-tests 2.10 发布源包](https://cdn.kernel.org/pub/linux/utils/rt-tests/rt-tests-2.10.tar.xz) 中的 src/hackbench/hackbench.c，GPL-2.0-or-later，静态链接 musl。只选进程和管道模式。每个发送者向组内各接收者传输 100 字节的消息。检查原版退出状态、标准错误为空、进程模式、组数、工作进程数、消息数、大小和完成行。

| 档位 | 选项 | 子进程数 | 总消息数 |
|---|---|---:|---:|
| quick | -P -p -g 1 -f 4 -l 16 -s 100 | 8 | 256 |
| standard | -P -p -g 2 -f 8 -l 64 -s 100 | 32 | 8192 |
| full | -P -p -g 4 -f 16 -l 128 -s 100 | 128 | 131072 |

组数 × 每组发送者数 × 每组接收者数 × 每对传输次数决定工作量。此项覆盖 fork、调度和管道 IPC，不据此推算一次 exec 的延迟。上游按照消息长度收发，未提供逐字节内容摘要。

## memory · memtester

使用 [memtester](https://pkgs.alpinelinux.org/package/v3.22/community/aarch64/memtester) 原版 [Alpine 3.22 ARM64 包 4.7.1-r0](https://dl-cdn.alpinelinux.org/alpine/v3.22/community/aarch64/memtester-4.7.1-r0.apk)，GPL-2.0-or-later。命令依档位分别是 `memtester 64K 1`、`memtester 1024K 1` 和 `memtester 4096K 1`。最后的 1 保证只执行一次完整图样序列。必须成功退出并通过内置校验，还需匹配请求的字节数、轮次、地址和块模式、完成标识，拒绝降级分配、未锁页及校验失败。

反映内存模式读写、运算和比较成本。快速档工作集很小，常会驻留缓存。不能将此值解读为缺页处理时间、CoW 耗时、峰值带宽或纯 MMU 开销。选择显式固定工作量的工具可避免上游自动标定和多轮采样。

## 复现

先在 tools/bench/suite 目录准备公共 musl sysroot，再以 `python -B prepare_osbench.py` 获取和校验两个 SHA-256 锁定的上游归档。CLANG_BIN 指向 clang.exe、ld.lld.exe 所在目录。hackbench 沿用上游源码，为上游 IPv4 分支的指针类型兼容提示提供 Clang 编译选项，实测路径只走管道。memtester 保留原版二进制。准备产物只存入 cache/osbench，镜像按最终内容签名。若刷新版本，需同步更新下载哈希、运行校验和蓝图。
