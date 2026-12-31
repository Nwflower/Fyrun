# Linux 虚拟内存 · 实际缺页和 fork 写时复制

固定档选择 faults 和 cow。轮换内存项时只替换 faults。两项使用 [Linux v6.12 kselftest](https://github.com/torvalds/linux/tree/v6.12/tools/testing/selftests/mm) 的独立测试核心。上游会探测不同内核配置并运行多种内存场景，直接运行完整套件时可能跳过目标操作。这里固定私有匿名映射和基础页，保留原版校验逻辑并加上目标操作前后的 getrusage(RUSAGE_SELF).ru_minflt。两项都标为 adapted，不能作为完整 kselftest 成绩。

## faults · linux_faults

来源为 [mremap_dontunmap.c](https://github.com/torvalds/linux/blob/v6.12/tools/testing/selftests/mm/mremap_dontunmap.c) 中的 mremap_dontunmap_simple 与逐页检查函数，Brian Geffon，GPL-2.0。

1. 建立匿名可写私有映射，在所有字节写入 a。记录首次写入引发的轻微缺页。
2. 使用 MREMAP_DONTUNMAP 与 MREMAP_MAYMOVE 将原页迁移到新地址，保留源虚拟地址范围。逐字节验证新地址的内容。
3. 重新读取旧地址并验证所有页均为零。读取必须发生实际缺页，独立记录第二段计数。最后 munmap 新旧两段，任意失败都拒绝成绩。

输出 VMEM remap，包含 pages、page_bytes、write_minflt 和 refill_minflt。两段增量均须至少等于指定页数。该项包含首次写入、重映射、重访、数据验证和释放成本，不能换算单次缺页延迟。

## cow · linux_cow

来源为 [cow.c](https://github.com/torvalds/linux/blob/v6.12/tools/testing/selftests/mm/cow.c) 中的 test_cow_in_parent、do_test_cow_in_parent、child_memcmp_fn 和双管道同步，David Hildenbrand / Red Hat，GPL-2.0-only。复用前项的逐页比较辅助函数。

在父进程写满 0x31 后 fork 一次。子进程先验证继承内容，完整改写为 0x5a，验证每个字节并保留一份本地快照，然后通过管道通知父进程。此时父进程仍持有原始页面。父进程必须仍读到 0x31，随后改写为 0xff 并自行读回。子进程收到通知后对快照逐字节比较，任何父写入泄漏、子异常退出或同步失败都拒绝成绩。

输出 VMEM child 中的 cow_minflt 是子进程覆盖继承区域期间的轻微缺页增量。它必须至少达到映射页数。父子进程都成功并输出 ok 1 parent and child isolated 才通过。该项包含 fork、双向同步和数据校验，不据此单独推断每次 CoW 的开销。

## 负载、执行与证据

| 档位 | 每项页数 | 4 KiB 基础页对应的单映射大小 |
|---|---:|---:|
| quick | 256 | 1 MiB |
| standard | 1024 | 4 MiB |
| full | 4096 | 16 MiB |

从系统读取实际页大小，尽量禁用该映射的透明大页。内核计数可能包含少量其他页，因此采用下限校验。以宿主串口起止标志间的墙钟计时，包含进程执行、测试及结果写入内存盘。日志在结束标志后回传串口，要求原版 TAP 统计中恰有一个通过且无失败、跳过或其他结果。每个用例只有一次进程调用，没有自动重试。

使用已有 Alpine musl sysroot，在 tools/bench/suite 目录执行 python -B prepare_vmemory.py。上游归档为三个锁定 SHA-256 的独立源码文件，含原版 [kselftest.h](https://github.com/torvalds/linux/blob/v6.12/tools/testing/selftests/kselftest.h)。本地保留原始来源和授权头、改编后的完整 C 源码、静态 AArch64 ELF 及 cache/vmemory/manifest.json。缓存命中后离线构建，装配前再次核验 ELF 架构和内容散列。python -B -m unittest test_vmemory 可离线验证适配、选择与篡改拒绝，不启动客体。
