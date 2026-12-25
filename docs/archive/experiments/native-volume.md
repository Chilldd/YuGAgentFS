# Windows 原生工作卷实验 · 2026-12-24

**结论**。Windows 10.0.22631、管理员令牌、NTFS 宿主、Rust 1.96.0、windows 0.62.2 下，Rust 可直接完成动态 VHDX 创建、GPT 初始化、ReFS 格式化、无盘符目录挂载、块克隆及重挂。允许进入受控 M1 实现。不能据此开放无人值守的磁盘管理。

## 方法

[Rust 探针](../../../benchmarks/scripts/volume_lab/main.rs)调用 CreateVirtualDisk、AttachVirtualDisk，再通过系统 COM/WMI 调用 MSFT_Disk.Initialize、CreatePartition 和 MSFT_Volume.Format（DevDrive=true，4096 B），最后 SetVolumeMountPointW。仅操作新建 52 GiB 动态镜像。按虚拟磁盘句柄获得盘号，核对文件型虚拟磁盘、容量、RAW 状态和零分区。初始化后检查 GPT，按分区关联定位新卷，核对单个磁盘区段的盘号再格式化。探针不启动外部磁盘命令，仍依赖 Windows 存储提供程序和权限。没有采集系统级进程跟踪。

附加时禁止自动分配盘符并保留挂载，枚举访问路径确认仅有目录入口。通过目录打开测试文件，复用 [M0 单文件探针](../../../benchmarks/scripts/probe.rs)，按字节比较内容，改写副本并删除，再核对源。创建进程退出后另一进程重新打开镜像，核对虚拟磁盘 ID、卷 GUID、区段和原始数据。每轮写入变化的 65539 B 标记，刷新、锁卷、卸载文件系统、移除挂载点、分离，核对宿主目录为空，再附加并重挂，不重新分区或格式化。每次逐字节复核原始文件与标记。

## 证据与修正

| 批次 | 实际结果 |
|---|---|
| [总线类型检查](../../../benchmarks/results/volume-225406-e6d321/native.log) | 原先假设 BusType=14，实际为 15（File Backed Virtual）。在初始化前停止并分离。 |
| [首次完整创建](../../../benchmarks/results/volume-225427-3d0cbb/native.log) | 格式化 2.631 s，目录内克隆及改删隔离通过。 |
| [跨进程身份失败](../../../benchmarks/results/volume-225514-3d5b93/native.log)及[核对后重试](../../../benchmarks/results/volume-225514-3d5b93/resume.log) | GET_VIRTUAL_DISK_INFO_IDENTIFIER 在卷准备前后变化。改查 GET_VIRTUAL_DISK_INFO_VIRTUAL_DISK_ID 后匹配，重新挂载通过。不能仅凭盘号、路径或单一 ID 授权格式化。 |
| [直接分离反例](../../../benchmarks/results/volume-225554-a34c0d/native.log) | 创建进程退出后内容正确，移除目录入口并直接分离再附加后，原文件开头出现零值，逐字节断言失败。未定位唯一根因。 |
| [安全卸载第一批](../../../benchmarks/results/volume-225630-6e94dd/native.log) | 3 轮重挂全部通过，最终镜像长度 484 MiB。 |
| [最终批次](../../../benchmarks/results/volume-225728-8c12d8/native.log) | 初始化 49 ms，分区 50 ms，格式化 2.546 s。初始镜像长度 4 MiB，最终 516 MiB。原生克隆 1048576 B，尾部写入 33 B。文件打开时锁卷失败 0x80070005，关闭后连续 3 轮重挂通过。 |

以上时间为单阶段单次观测，镜像长度不代表设备写入量。两批合计 6 轮通过，不能证明崩溃或断电耐久性。按[微软锁卷说明](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_lock_volume)，系统在锁卷前刷新缓存。若内部清理确需分离，必须先验证身份并成功刷新、锁卷和卸载，失败保留现场。禁止在异常析构中强制分离。首版仍不提供用户卸载命令。

## 复现与限制

项目根执行 `python -X utf8 -B benchmarks/scripts/volume_lab/run.py` 只做离线编译。仅在获授权的隔离环境追加 `run`，会新建并格式化实验镜像。[驱动脚本](../../../benchmarks/scripts/volume_lab/run.py)要求 Python 3.11+、rustup、Windows 编译工具链、本机已有 USTC 镜像缓存和宿主剩余空间超过 64 GiB。Python 负责隔离编译、启动两个进程、记录日志及成功后的夹具清场。历史 source.rs 仅为证据，不运行旧版直接分离路径。失败时先检查对应批次是否仍挂载，禁止按路径强删。此次所有测试镜像已清理。

尚未覆盖普通用户权限、不同 Windows 版本、真实重启、挂载点并发替换、错误卷注入及 Git 和构建工具链。实验使用固定短等待、断言和可信根，不能直接作为产品实现。正式代码应按状态有界等待并返回可诊断错误。挂载入口是受信边界，已有 M0 递归探针会拒绝祖先重解析点，本次单文件验证不代表整树路径安全通过。
