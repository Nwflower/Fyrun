# ARM64 Linux · 单轮基线

README 图表右侧的 [FyRun x86-64 Linux 参考列](x86_64.md)使用 WHP 硬件虚拟化，不参与下方的 ARM64 排名。星号标出受后台干扰的参考值。

## README 的 12 项测量

Intel Core i7-12700K，Windows x64，P 核掩码 0xffff，1 个 vCPU、1 GiB 内存，Alpine 6.12.115-0-rpi。每个项目在三个引擎上使用同一份封存夹具。四组分别启动，每项取一个完成全部校验且通过噪声检查的观测，不预热、不平均。仅第一组展示启动时间，避免把不同镜像的启动时间混在一起。组间耗时不能相加推算整套用时。

单位为宿主墙钟毫秒。启动从创建进程到客体 READY，其他项目从 BEGIN 到 END，包含程序启动和串口开销，不含计时外准备与输出校验。桌面和窄屏均保留两位小数。蓝框标识 FyRun 列，深浅蓝底分别表示该项目耗时最短和次短的结果。排名按显示精度计算，同值并列。

| 测试与上游来源 | 夹具组 | FyRun JIT | Rootstock WHP | QEMU TCG |
|---|---|---:|---:|---:|
| [Linux boot](https://dl-cdn.alpinelinux.org/alpine/v3.22/releases/aarch64/netboot/vmlinuz-rpi) | `gcc,process,blas` | 2182.11 | 1202.73 | 4511.20 |
| [SQLite](https://github.com/sqlite/sqlite/blob/version-3.50.4/test/speedtest1.c) | `sqlite,git` | 3741.33 | 3262.78 | 382.09 |
| [Git checkout](https://git-scm.com/docs/git) | `sqlite,git` | 5265.15 | 5051.63 | 5226.46 |
| [GCC](https://gcc.gnu.org/gcc-14/) | `gcc,process,blas` | 1841.02 | 464.23 | 1159.59 |
| [Zstd](https://github.com/facebook/zstd) | `zstd,faults,cow,jit` | 133.49 | 26.38 | 155.59 |
| [OpenBLAS](https://github.com/OpenMathLib/OpenBLAS/tree/v0.3.28) | `gcc,process,blas` | 139.84 | 12.80 | 458.32 |
| [hackbench](https://cdn.kernel.org/pub/linux/utils/rt-tests/rt-tests-2.10.tar.xz) | `gcc,process,blas` | 56.60 | 6.65 | 40.11 |
| [Page faults](https://github.com/torvalds/linux/blob/v6.12/tools/testing/selftests/mm/mremap_dontunmap.c) | `zstd,faults,cow,jit` | 105.92 | 6.08 | 34.21 |
| [Fork CoW](https://github.com/torvalds/linux/blob/v6.12/tools/testing/selftests/mm/cow.c) | `zstd,faults,cow,jit` | 119.61 | 8.57 | 67.24 |
| [LuaJIT](https://github.com/smarr/are-we-fast-yet/blob/18be3568b637d26f84fb6b2d2aa108436cd7cfb9/benchmarks/Lua/mandelbrot.lua) | `zstd,faults,cow,jit` | 3454.68 | 3233.59 | 75.71 |
| [HTTP startup](https://pkgs.alpinelinux.org/package/v3.22/main/aarch64/busybox-extras) | `service,tcp` | 87.16 | 35.66 | 68.45 |
| [TCP loopback](https://busybox.net/downloads/BusyBox.html) | `service,tcp` | 350.49 | 22.21 | 218.48 |

**Git 旧记录含约 5 秒的主机名解析等待，不能用于判断检出性能。** 现行夹具固定仓库内的提交者身份，已在三个 ARM64 引擎和 x86-64 上确认消除等待。修正后的 ARM64 组未通过噪声检查，表中仍保留原始记录。下面的命令会生成修正后的 `sqlite,git` 夹具，其签名与旧记录不同。

### 复现

在[准备依赖和对照引擎](../README.md)后，从仓库根目录执行。

~~~powershell
python -B tools/bench quick --only gcc,process,blas --engines fyrun,rootstock,qemu
python -B tools/bench quick --only sqlite,git --engines fyrun,rootstock,qemu
python -B tools/bench quick --only zstd,faults,cow,jit --engines fyrun,rootstock,qemu
python -B tools/bench quick --only service,tcp --engines fyrun,rootstock,qemu
~~~

- [构建](../suite/blueprints/builds.md)与[并行](../suite/blueprints/numerics.md)组包含 GCC 编译链接 SQLite varint 工具、8 个进程的 [hackbench](../suite/blueprints/osbench.md) 与 256 阶单精度矩阵乘法。
- [SQLite 主测试](../suite/blueprints/apps.md)使用内存数据库，Git 从离线仓库检出 12 个文件。
- [Zstd](../suite/blueprints/apps.md) 压缩 1 MiB 源码，[内核自测](../suite/blueprints/vmemory.md)覆盖 256 页的重映射缺页与写时复制，[LuaJIT](../suite/blueprints/dynamic.md) 运行 AWFY Mandelbrot，核验实际执行的 ARM64 机器码。动态运行时的进程启动和初始化均计时。
- [网络](../suite/blueprints/platforms.md)组先启动 BusyBox httpd 至首个正确响应，再通过回环 TCP 下载并校验 9,282,866 字节的源码文件。结果不代表外部网卡性能。

FyRun 使用本次工作树的 release 构建，主仓有未提交的重构，以二进制摘要标识版本。Rootstock 使用[上游源码](https://github.com/steelbrain/rootstock/tree/40973d97b77df82c697debfa5941440446860b8a)及[独立 Linux 适配器](../suite/root-linux/src/main.rs)。QEMU 11.1.90 使用 TCG。四组均为单核 Quick 规模。构建组和含 LuaJIT 的组中，QEMU 初次测量受到干扰，采用同夹具的另一次合格记录。整套单核 Quick 的 FyRun 记录受扰，未用于图表。

## 可复核记录

点击运行 ID 可查看完整精度、来源、CPU 掩码、噪声采样、夹具及程序摘要。只收录通过启动检查、全部项目验证和 15% 后台噪声门槛的引擎记录。不同配置分开匹配，不能用不同档位、核数或项目组合拼出一套对比。

| 配置 | 引擎 | vCPU | 运行 ID | 后台峰值 |
|---|---|---:|---|---:|
| `gcc,process,blas` | fyrun | 1 | [20261231T142246Z-16bb69b0](3c80ad5d211a35c47a028460ead662e23a30fa21bb0cfe2738d54b99fcdde0e7/fyrun.json) | 10.256% |
| `gcc,process,blas` | rootstock | 1 | [20261231T142246Z-16bb69b0](3c80ad5d211a35c47a028460ead662e23a30fa21bb0cfe2738d54b99fcdde0e7/rootstock.json) | 4.505% |
| `gcc,process,blas` | qemu | 1 | [20261231T142305Z-a29ec4d8](3c80ad5d211a35c47a028460ead662e23a30fa21bb0cfe2738d54b99fcdde0e7/qemu.json) | 9.706% |
| `sqlite,git` | fyrun | 1 | [20261231T142800Z-29ea29d4](5d4fee9afd27bce513612e3d224109c58bdbfb0e7c980caf797ed36c2574c984/fyrun.json) | 8.855% |
| `sqlite,git` | rootstock | 1 | [20261231T142800Z-29ea29d4](5d4fee9afd27bce513612e3d224109c58bdbfb0e7c980caf797ed36c2574c984/rootstock.json) | 8.892% |
| `sqlite,git` | qemu | 1 | [20261231T142800Z-29ea29d4](5d4fee9afd27bce513612e3d224109c58bdbfb0e7c980caf797ed36c2574c984/qemu.json) | 10.938% |
| `zstd,faults,cow,jit` | fyrun | 1 | [20261231T142744Z-fc5eb798](83d18f60bf99ae7f18b85fb3b0ecef89dbe2a7ba1ba9f09eff6117cbaf8510ad/fyrun.json) | 7.492% |
| `zstd,faults,cow,jit` | rootstock | 1 | [20261231T142744Z-fc5eb798](83d18f60bf99ae7f18b85fb3b0ecef89dbe2a7ba1ba9f09eff6117cbaf8510ad/rootstock.json) | 8.918% |
| `zstd,faults,cow,jit` | qemu | 1 | [20261231T142838Z-a22a0fd5](83d18f60bf99ae7f18b85fb3b0ecef89dbe2a7ba1ba9f09eff6117cbaf8510ad/qemu.json) | 10.784% |
| `service,tcp` | fyrun | 1 | [20261231T142727Z-5b6a13ab](a8ed2e694bf8de88926c06276d0236193cc20308a2037572da5fff2983b74df2/fyrun.json) | 8.270% |
| `service,tcp` | rootstock | 1 | [20261231T142727Z-5b6a13ab](a8ed2e694bf8de88926c06276d0236193cc20308a2037572da5fff2983b74df2/rootstock.json) | 7.761% |
| `service,tcp` | qemu | 1 | [20261231T142727Z-5b6a13ab](a8ed2e694bf8de88926c06276d0236193cc20308a2037572da5fff2983b74df2/qemu.json) | 9.050% |
| 固定 Quick | fyrun | 4 | [20261231T141218Z-51cac603](2f30be304cbb4d34598f9a73c672275fde9fa232eb99a88bdbeab8db24a35528/fyrun.json) | 12.595% |
| 固定 Quick | qemu | 1 | [20261231T141143Z-25a74b71](334ee9e938a9d0118dd599d89100946dcc6c8c248277b6e65107517d6b4c5c50/qemu.json) | 13.725% |
| 固定 Quick | rootstock | 1 | [20261231T135939Z-dbef7577](334ee9e938a9d0118dd599d89100946dcc6c8c248277b6e65107517d6b4c5c50/rootstock.json) | 10.804% |
| 管道与矩阵专项 · virt | fyrun | 4 | [20261231T141756Z-8f9c9bcf](602d22d4858fbd8cd35208b996a893e7a91980e88429acd85794978383f12ae5/fyrun.json) | 14.222% |
| 管道与矩阵专项 · virt | fyrun | 1 | [20261231T141835Z-cd1b022a](c23eb07cecc53806909b6e3bc3949820cebeea10baddd5b07aac78854608865c/fyrun.json) | 4.930% |

8 核需要 virt 内核，已验证 CPU 数量与 8 个 SGEMM 工作线程。该配置本轮受后台任务干扰，暂不纳入基线。单核和四核的并行专项都使用 virt。完整 Quick 与 README 子集分别建档。

## 更新

按[操作说明](../README.md)复测，核对串口、状态和噪声，使用 pin 固定合格运行。按签名目录复制对应的引擎 JSON 到本目录。[生成器](../render_guest.py)逐组验证签名、宿主、程序、项目和噪声状态。更新 ARM64 的 FIXTURES 或 x86-64 的 X86_REFERENCES 后执行 `python -B tools/bench/render_guest.py` 生成中英文桌面版与窄屏版 SVG，同步更新本表或 [x86-64 参考表](x86_64.md)。不要提交原始日志、可执行文件和镜像。
