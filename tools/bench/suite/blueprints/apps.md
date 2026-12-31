# 客体应用负载

[workloads/apps.py](../workloads/apps.py) 只注册上游应用和固定输入。每项在同一次 Linux 启动中执行一次，统计进程启动到结束的墙钟时间，包含输出重定向。SHA-256 比对在结束标记之后。快速档会覆盖较多冷启动成本，请单独比较同档、同顺序、同客体镜像的结果。

| 注册名 | quick | standard | full | 结果校验 |
|---|---|---|---|---|
| sqlite_main | size 1 | size 5 | size 20 | 对照独立 x86-64 SQLite 的字节数与验证散列 |
| python_json_loads（替补） | 1 组 | 64 组 | 512 组 | 核验三种输入解码后规范化输出的 SHA-256 |
| zstd_compress | 1 MiB | 4 MiB | 9,282,866 字节 | 检查成功退出与非空结果，还原后校验 SHA-256 |
| zstd_decompress（替补） | 上项产物 | 上项产物 | 上项产物 | 还原文件与宿主输入的 SHA-256 比对 |

## SQLite

原版 [SQLite 3.50.4 speedtest1](https://github.com/sqlite/sqlite/blob/version-3.50.4/test/speedtest1.c)，公有领域。[源码包](https://www.sqlite.org/2025/sqlite-src-3500400.zip) 与 [amalgamation](https://www.sqlite.org/2025/sqlite-amalgamation-3500400.zip) 通过本地 build.py 生成静态 AArch64 ELF。执行 `speedtest1 --size N --testset main --memdb --verify`，按最后一行完整的 Verification Hash 验收。独立参照使用 GCC 在 x86-64 Linux 上编译同版源码，逐档取一次校验输出。只评价内存数据库的 main 测试集，不含 WAL、fsync 和虚拟磁盘持久化。

## Python

[pyperformance 1.12.0](https://pypi.org/project/pyperformance/1.12.0/) 的 json_loads 子项采用 MIT 许可证，保留 wheel 中的 COPYING 和 AUTHORS。CPython 3.12.16-r0 来自 Alpine，PSF-2.0。适配范围为移除 pyperf 调度器及其导入，改成一次 bench_json_loads 调用。上游固定种子生成的字典、元组和字典组构成一组，使用原函数内每个对象 20 次解析的固定工作量，不按耗时重新选取规模。由 `PYTHONHASHSEED=0 python3 -B -S` 执行，计时包含解释器、输入构造和输出三种输入的复核结果。上游函数丢弃解析返回值，复核取相同的三种样例，不能保证每次解析的中间结果都正确。这里记录应用耗时，不计算 pyperformance 套件分数。

## Zstandard

[Zstandard](https://github.com/facebook/zstd) Alpine 1.6.0-r1，BSD-3-Clause 或 GPL-2.0-or-later。使用上述原版 sqlite3.c 的字节前缀或全文，三档均核验完整源文件哈希。执行 `zstd --single-thread -3` 和 `zstd --single-thread -d`，只计其中一个操作。固定档在计时后解压核对，滚动解压档在计时前压缩。目标路径位于客体内存文件系统。只进行一次实际解压，配对的还原校验失败时压缩成绩同样无效。数据可压缩性只代表此份 C 源码。

## 本地验证

在本目录执行 `python -B -m unittest -v test_apps`。单测检查三个档位、选择过滤、原生 Python 摘要和损坏输入拒绝。整机结果由统一执行器另行记录。
