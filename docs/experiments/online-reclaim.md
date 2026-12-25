# ReFS 工作卷在线回收实验

2026-12-25，Windows 11 22631，D 盘 NTFS。**在独立稀疏 VHDX 上验证了读写挂载期间的自动回收。当前普通 VHDX 没有同样的效果。** 只做实验，未更改正式代码、当前镜像属性或自动挂载配置。

## 当前工作卷

核对 storage.vhdx、卷 GUID 与 ReFS 挂载关系后，只运行了一次 [在线 ReTrim](../../benchmarks/scripts/online-trim.ps1)。150 GiB 动态卷，32 MiB 分配块，4 KiB 簇，支持 TRIM，宿主文件无稀疏属性。维护耗时 2609 ms。[系统报告](../../benchmarks/results/trim-244b90dd/retrim.log) 的 133.95 GB 是处理范围。[采样](../../benchmarks/results/trim-244b90dd/samples.jsonl) 和 [最终检查](../../benchmarks/results/trim-244b90dd/final.json) 显示实际分配一直是 19,465,764,864 字节，回收 0 字节。此前增加的 15.34 GiB 仍在。没有卸载现有卷。

卷内占用从约 2.88 GiB 短暂升至 137.84 GiB，2 秒后仍高，10 秒后恢复。其他镜像也观察到可用量骤降。维护期容量采样会触发低空间告警，不能据此断言真实写入了等量数据。

## 受控对照

[脚本](../../benchmarks/scripts/trim_lab.py) 在 D 盘独立路径创建无自动挂载的 52 GiB 动态测试卷，隔离 YUGFS_HOME。每轮写入并刷盘 768 MiB，再删除。普通组和主动稀疏组等约 6 秒后运行 ReTrim，结束再等 10 秒。自然回收组删除后约 6、10、20、30 秒采样，第三轮 30 秒之后才额外做一次 ReTrim。回收期间从未卸载。镜像分配用 GetCompressedFileSizeW，长度另取文件大小。不同测试卷有同时运行的时段，D 盘总余量与进程延迟可能受其他活动影响。

|镜像与操作|初始 MiB|第一轮 MiB|第二轮 MiB|第三轮 MiB|
|---|---:|---:|---:|---:|
|[普通，主动](../../benchmarks/results/reclaim-normal-4ba5a984/events.jsonl)|452|1348|2180|2980|
|[稀疏，主动](../../benchmarks/results/reclaim-sparse-e0ae8dbe/events.jsonl)|419.06|410.13|457.13|491.06|
|[稀疏，自然回收，20 秒](../../benchmarks/results/reclaim-passive-da04f2f4/events.jsonl)|397.06|392.75|441.19|489.31|

自然组 10 秒时分配分别为 1133.63、1161.00、1209.25 MiB。到 20 秒分别减少 740.88、719.81、719.94 MiB，30 秒时无进一步变化。这里只能确定时间区间。第三轮随后主动维护，10 秒后降到 378.75 MiB，镜像文件长度仍为 2948 MiB。可能含此前积累的空闲块，不能把整个下降量归于本轮。主动组也可能与自然回收重叠，不能当成纯 ReTrim 增益。

普通组卸载测试卷后运行 DiskPart compact vdisk，约 1.86 秒返回成功，分配仍为 2980 MiB。另一普通组也没有减少。未安装 Hyper-V 的 Optimize-VHD，未做填零。这个结果不能外推到其他压缩模式。

## 正确性和兼容性

- 每卷保留 64 MiB 源和块克隆副本，单独覆盖副本开头四字节。每轮及最终重新挂载后比对两份 SHA-256，表中三组均通过。普通卷调用现有 CLI，稀疏卷直接调用 FSCTL_DUPLICATE_EXTENTS_TO_FILE。未验证断电、崩溃、长期碎片化或重启自动挂载。
- 主动维护进程期间并发循环写 4 KiB、fsync、读回，未发现内容错误。主动稀疏组三轮写入及落盘 P95 从 2.34–2.47 ms 变为 2.98–3.90 ms。自然组末次额外维护的单次最高值约 177 ms，卷内可用量最低仅 3.23 GiB。计时含 PowerShell 启动，延迟不含读回。这不能保证重负载构建无影响。
- 对已卸载的**实验镜像**设置稀疏标记后，[现有挂载入口](../../benchmarks/results/reclaim-sparse-a33139e3/events.jsonl) 返回 0xC03A001A。原生 OpenVirtualDisk 显式使用本机 SDK virtdisk.h 的 OPEN_VIRTUAL_DISK_FLAG_SUPPORT_SPARSE_FILES_ANY_FS（0x400）后可读写挂载。但 [CLI 预检](../../benchmarks/results/reclaim-sparse-5214547b/events.jsonl) 仍在 openImage 失败。[现有实现](../../crates/core/src/volume/native.rs) 打开镜像使用默认标记。不能直接给现有镜像打稀疏标记。

## 建议和复核

优先试验新建稀疏卷，统一创建、重新打开、容量探测、自动挂载及恢复路径。先让系统自然回收，再按实际分配量判断是否需要空闲维护。避免每次删除工作树都发起全卷 ReTrim。旧卷保留原样，迁移须单独设计备份和回退。长期验收应包含连续数日大规模并行构建、崩溃恢复、宿主空间耗尽和不同系统版本。

[汇总 CSV](../../benchmarks/results/trim-summary.csv) 可用 python -B benchmarks/scripts/trim_summary.py 重算。netFreedMiB 从 written 至 settled，第三轮自然组含额外维护。比较纯自然回收请看 passive10MiB 与 passive20MiB。原始日志自然组早期脚本的前两轮 trim 标签仅为采样，无对应维护命令。初次普通组 325427f3 的 CLI 重挂失败，另用系统重挂可读取，未计为完整通过。5c6e151d 因进度混入 JSON 中断。部分早期 PowerShell 输出编码异常，数字来自独立采样。

重新实验需管理员权限，分别用 python -B benchmarks/scripts/trim_lab.py 加 normal、sparse 或 passive。实验脚本保留已卸载镜像供核查。本轮已逐一对照日志、完整路径和卸载状态，清理全部七份临时镜像及其独立登记目录。工作卷脚本默认仅采样，显式 -Run 才执行在线维护。
