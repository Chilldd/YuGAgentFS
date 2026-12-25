# 块克隆语义与审查 · 2026-12-24

**原实现未通过严格模式验收。** 受控文件探针通过下列样本。项目根运行 `python -B benchmarks/scripts/storage.py` 和 `python -B benchmarks/scripts/faults.py`。[完整样本](../../../benchmarks/results/files-162045-2ce163/cases.json)及[失败和重试](../../../benchmarks/results/fault-162054-e0f49a/faults.json)对应 Windows 22631、R: ReFS 4096 B 簇、x64。原实现行号对应 `R:/refs-poc/tools/refs-clone/src/main.rs`，新实验见 [probe.rs](../../../benchmarks/scripts/probe.rs)。

## API 契约

[微软 ReFS 限制](https://learn.microsoft.com/en-us/windows-server/storage/refs/block-cloning)和[Win32 说明](https://learn.microsoft.com/en-us/windows/win32/fileio/block-cloning)要求同 ReFS 卷、范围两端簇对齐、单次小于 4 GB、目标 EOF 足够、同文件范围不重叠、完整性设置一致，源稀疏则目标也稀疏。ReFS 文档列出每物理区最多 8175 个引用区域、会打破共享机会锁、格式化版本及群集级别限制。未测引用上限、集群或其他系统版本。[请求布局](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-duplicate_extents_data)是 HANDLE 加三个 LARGE_INTEGER；[控制码](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_duplicate_extents_to_file)发给目标句柄。原 repr(C) 与本机布局相符，探针编译期断言 32 B 和最后字段偏移 24，实际多段 IOCTL 成功。只对测试配置下结论。

## 已证实缺陷及取舍

| 位置 | 触发与影响 | 实验与决策 |
|---|---|---|
| 230、260 | 源句柄允许改删，目标 CREATE_ALWAYS。--no-fallback 仍覆盖已有文件，嵌套目标也返回成功。同文件样本退出 1。 | 新建独占目标，源只共享读。写句柄已打开时失败 32，持读锁时另开写和删除均 32。目录一致性另由租约保障。 |
| 274–311、348–404 | 时间、稀疏设置的结果未检查，空稀疏文件提前返回，属性从 544 变 32。EOF 向上取整可能超过真实长度，加法未检查溢出。 | 保持精确 EOF，整簇向下取整，每段最多 1 GiB，余数显式读写。检查稀疏开关、mtime 和失败清理。0、1、4095、4096、4097、8 MiB+377、长 Unicode、空稀疏、1 GiB+8189 稀疏共 9 件全部逐一核对长度、SHA256、属性、mtime、链接数，读写尾部共 8570 B。未测多 TiB、稀疏孔物理分布或断电落盘。 |
| 约 140–210、420–510 | 路径按盘符推导，失败默认 R:，扩展路径经过有损字符串，能力只报告。子重解析点计数跳过，根和目标祖先缺少保护。 | 同源、嵌套、目标 Junction、已存在均被新探针拒绝。旧跨卷非空样本失败且无残留。静态检查不能防止检查后换链、盘符别名或并发替换父目录。正式实现须按打开句柄确认卷和身份。 |
| 约 270–410 | 只复制默认数据流。样本 ADS 丢失、只读 33→32、硬链接数 2→1、受保护 ACL 变为继承、符号链接跳过。 | [独立预检夹具](../../../benchmarks/scripts/policy.ps1)识别六类输入，必要缓存拒绝。ACL 只测禁止继承，不代表覆盖任意 DACL。完整性开关不匹配实测错误 50，失败文件不存在，恢复一致后重试通过。 |
| 470、591、结尾 | 默认回退，线程 join 结果被丢弃，收尾只看 failed。线程异常存在漏计风险，未复现 panic。参数缺值还可能索引越界。 | 基准强制 --no-fallback、核对总数和跳过。新探针传播线程和 IO 错误。旧 HandleGuard 正常返回会关闭句柄，早期定位或扩展失败仍可能留文件。 |

探针只供脚本生成的可信树。特殊类型策略、路径检查、批量存储与恢复分开验证，未组合为可面对不可信目录的通用工具。默认拒绝未知元数据；小于一簇的文件全部记为读写，不能计作块克隆。
