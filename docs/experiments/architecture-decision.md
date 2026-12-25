# YuGFS 通用工作空间决策

2026-12-25，实验结论，未修改正式实现。**建议推进分阶段重构。默认优先尝试安全的文件级 COW，暂不将现有 Lightweight 设为全局默认。** 本轮通过了受控目录的独立派生，未通过无条件性能验收。无须配置文件、项目识别或提前发布 Baseline 即可完成实验，仍需明确允许继承的状态。

## 决策依据

1. [通用目录](generic-workspace-cow.md)已验证隔离、尾部复制、稀疏文件、外链拒绝及硬链接拆分。文件可克隆并不能说明它在新路径仍有效。
2. [Git](git-cow-compatibility.md)必须区分指定版本与保留当前修改。指定版本以 Git 生成的 Index 和工作树为准。复制当前状态需要明确选择修改、未跟踪文件与删除，不默认带入 ignored 内容。
3. [Cargo](cargo-coexistence.md)默认工具链可直接运行。缓存是否全局化无需参与工作空间模式选择。[跨栈](cross-stack-compatibility.md)表明 NSH 实际用官方 Cargo，.NET 有残留绝对路径，pnpm 有外部硬链接。不能承诺任意工具产物都可直接移植。
4. [并行测量](parallel-storage-benefits.md)中十份稳定资源少占 320 MiB 数据簇，首次构建后本地 target 的大文件共享为零。十树带资源创建加首构由 0.493 s 增至 1.019 s。宿主镜像净增 15.34 GiB，删树不能保证宿主回收。
5. [性能](performance-overhead.md)中顺序读和整体写入有明显负向样本。24 GiB 全读约 22 s。[Snapshot](snapshot-feasibility.md)适合有重复派生需求的稳定版本，不能替代停写协议。

## 建议的职责

```text
CLI / Rust Library / Agent Skill
              |
       Workspace Engine
       /       |       \
     Git    Snapshot   Lifecycle
       \       |       /
         Storage Engine
              |
        Volume Manager
              |
           ReFS
```

Statistics 贯穿每层，分别记逻辑字节、实际克隆范围、复制写入、稀疏空洞、跳过原因、阶段耗时、实测卷增量、镜像分配和测量窗口。只有进行簇核对或有效对照后才能报告相应范围的物理收益。

|模块|处理|
|---|---|
|Storage、Volume|保留探测、同卷约束、句柄安全、暂存、错误与容量管理。按文件语义选择克隆、部分复制、复制或拒绝，不依赖语言|
|Workspace、Git|新增派生入口，保留现有 create 的默认和参数契约。建议 derive --ref 与 derive --current 互斥，均为提案。先做安全计划再执行，不运行构建、不修改环境、无常驻服务|
|Lifecycle|沿用所有权、记录、租约、清理和恢复。失败后必须能识别并仅清理本次新建内容|
|Baseline|现名与旧数据继续可用。抽取发布、锁与校验，另建版本化 Snapshot 清单，区分原始只读属性和发布保护属性|
|Profiles、BuildFacts|保留现有命令兼容。降为可选建议、解释和已验证缓存扩展，暂停为启用通用派生而扩充语言表。暂不删除任何模块|
|Standard|继续可显式选择，也用作指定版本的安全回退。在覆盖面和性能通过前保留原默认。当前状态无法完整保留时必须中止或报告待选项|

无可靠停写、路径越界、嵌套、敏感数据、非闭合链接、未知重解析类型、链接语义不明、目标跟踪冲突或来源身份失效时拒绝相关继承。不能依赖扩展名猜测文件是否可执行、可移植或安全。跨卷和无块克隆能力时报告复制成本，不能将普通复制标为 COW。无需改造外部工具，但工具自己的共享存储与失效决定仍由它们控制。

## 正式实施顺序

1. 新增独立派生计划和统计契约，复用底层执行器。先实现指定版本原生检出及当前状态显式覆盖。验收含 Git 转换、子模块、大小写、敏感文件、并发换链与中断恢复。已有命令的 JSON 和退出码保持兼容。
2. 将允许继承的稳定普通文件批量派生，避免每文件启动 CLI。对已验证可拆分的闭合链接组提供内部策略。对照三类项目做交错重复实验，检查构建前后簇映射、源码一致性和宿主增长。连续复测超过 5% 时调查绝对耗时与波动。
3. 在保留 Baseline 校验的前提下实现可选 Snapshot，加入篡改、读删并发、断电恢复和回收验证。未证明可信边界前不开放快速校验。
4. 以真实大项目、不同分支和长周期多 Agent 使用再作默认决策。优先验证覆盖写、目录扫描、sccache、官方 Cargo 并发、pnpm 多包、.NET 过期产物和多日宿主增长。通过后再考虑将 Standard 降为兼容选项。

## 环境与复核

仓库 3af02d67690ae1f6ddb287a2430673540187629a。Windows 11，Python 3.14.6，Git 2.55.0.windows.3，已挂载 150 GiB ReFS，4 KiB 簇。开始卷与宿主可用约 147 和 380 GiB。PATH 中 yugfs 与本地 target/release/yugfs.exe 的 SHA-256 均为 0beff6a71ffe82471a8def1ff55542922527959ccfe88cc0d057f6869de23cab，未重新编译。使用本地 NSH 源和工具链，其他均为独立夹具。工作卷根下 lab- 加实验名和随机标识独占，每次检查容量，未操作真实项目索引或用户全局配置。

从仓库根运行下列 PowerShell 命令可分别复测。会在现有卷产生临时文件、正常工具缓存及宿主镜像增长。仅汇总已有数据运行最后一行即可。脚本有意保留实验根供排查，确认日志中的 root 与实际绝对路径、所有权、重解析属性和进程退出后才能单独清理。本轮 17 个实验根已清理，保留原始日志。

```powershell
python benchmarks/scripts/cow_files.py files
python benchmarks/scripts/cow_edges.py edges
python benchmarks/scripts/cow_git.py git
foreach ($case in 'rust','small','scale','extents') { python benchmarks/scripts/cow_lab.py $case }
foreach ($case in 'net7','net8','npm','pnpm','nsh') { python benchmarks/scripts/cow_stack.py $case }
python benchmarks/scripts/cow_files.py perf
python benchmarks/scripts/cow_summary.py
```

[汇总表](../../benchmarks/results/generic/summary.csv)含样本数、最小值、中位数、最大值。各目录 events.jsonl 记录进程参数、输出、阶段采样与结果。未结束于 passed 的试验不参与汇总。files-11518fb4 遇严格模式小文件，pnpm-57aef3cb 暴露原生共享，extents-dd67a1b3 遇未刷盘映射。scale-1fc3caa9 初次并发日志错行，保留为 interrupted-lines.log，加锁后重跑。首轮 rust 使用严格 clone 和旧遍历，后续脚本改为 auto、剪枝重解析目录、核实稀疏源，历史命令以日志为准。
