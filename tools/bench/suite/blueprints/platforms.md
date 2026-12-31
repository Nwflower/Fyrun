# 平台负载与验收

共用 [平台适配器](../workloads/platforms.py)、[APK 来源和摘要](../platform.lock.json) 和 [宿主采集器](../runner.py)。三档沿用相同工作量，均单次，准备和校验位于计时窗外。上游 BusyBox 为 GPL-2.0，fio 为 GPL-2.0。仅本地使用。

## service 和 tcp

[Alpine BusyBox extras](https://pkgs.alpinelinux.org/package/v3.22/main/aarch64/busybox-extras) 的 httpd 监听 127.0.0.1，配合 [BusyBox wget](https://busybox.net/downloads/BusyBox.html)。两项标为 adapted，分别测进程启动至健康响应和已启动服务的一次大文件传输。前者校验文本，后者按 [SQLite 3.50.4](https://www.sqlite.org/2025/sqlite-amalgamation-3500400.zip) 中 sqlite3.c 的 9,282,866 字节和原始摘要核验。单测 tcp 时提前启动服务。客体只有 loopback，包含用户态、内核网络栈和内存盘写入成本。

## disk

原版 [fio 3.39](https://github.com/axboe/fio/tree/fio-3.39) 独占每次新建的 64 MiB 空白 RAW 文件。仅通过专用适配器连接，禁止打开已有磁盘。virt 内核与 initramfs 中同版 virtio_mmio、virtio_blk 模块配对。共用 rpi 内核缺少所需驱动，因此该项独立显式执行。FyRun 已验证，QEMU 适配器未实跑，Rootstock 适配器返回 UNSUPPORTED。检查 /dev/vda 类型和容量，单次 4 MiB 顺序直写，64 KiB 块，队列深度 1，结束同步，读回 CRC32c。检查 fio 零错误、读写字节数，宿主再检查首段非空及相邻 4 KiB 未改动，保留首段摘要。计时含验证，不能直接折算成纯写带宽。

## idle

客体执行一次 BusyBox sleep 5 并打印 uptime，宿主在 BEGIN 和 END 取虚拟机进程树 CPU 时间，按实测秒数折算为 ms/s。墙钟超出 4.5 至 6 秒、计数倒退或采样缺失则失败。未观察到增量仅提示分辨率限制。报告不将睡眠窗口长短纳入性能对比。
