# 原始证据审计 · 2026-12-24

**结论**　保留同卷克隆和缓存继承方向。原工具仅可作为受控夹具，不能直接接入用户目录。历史实测下表按原始口径保存，正式设计以本轮受控结果为准。

在项目根运行 `python -B benchmarks/scripts/audit.py`。脚本只读 R:\refs-poc，解析 12 份 JSON，复制到[审计快照](../../../benchmarks/results/audit-161257)，记录 12 份 ps1、626 行 main.rs、exe 和数据文件的 SHA256。代码及原脚本路径见 [hashes.json](../../../benchmarks/results/audit-161257/hashes.json)，复算见 [check.json](../../../benchmarks/results/audit-161257/check.json)。没有历史构建指纹能证明当前 exe 与每次运行源码完全一致。旧脚本会清空固定目录、部分会强制移除或 prune，**不要原地重放**。首轮和补充报告保留原文。

| 来源 | 核查结果与限度 |
|---|---|
| phase2 | 从混合文本数组最后的 runs 复算默认、MT8、API 1/8 线程中位数为 2385.56、1982.56、539.26、208.60 ms。1,619,890,284 B 是 1544.85 MiB。默认复制第三轮仅 +69.17 MiB，不能逐次归因。/NOCLONE 退出 16。脚本 195–220 行仅对第三轮 8 线程抽样，10/10 匹配，非全量。三份 +40.12 MiB 未见独立原始序列，不能推出过程无尖峰。 |
| phase3、4 | 文件改写、截断、删除及源删除用指定样本断言，保留已有隔离证据。phase4 的 different_commit_after_reset 仍有 only_in_c2.txt，dirty_base_inherited_status 有 untracked_temp.txt。read-tree 路线淘汰。 |
| phase5 两套 | 默认 cargo 的 Standard 与克隆均 5.96 s，目标目录统计为 0。官方 60.70、8.49、8.51 s 均 exit 0。脚本 43–58 行按秒轮询、统计 Compiling 文本，峰值是采样系统内存。152–154 行使用 no-checkout 和 read-tree。第二批三并发复用前两棵树，三份 Standard 空间是外推。不能据此认定三次都是首次构建。 |
| phase6 | 三分支结果不同，C 先 101 后 0。1169.78 / 1173.85 约 99.65%，来自短期卷差。强删和 prune 仅说明实验清场成功。 |
| suppl1 | 创建 4480.96 ms、首次 8.51 s。逐目录合计 44086 文件、43526 cloned、0 fallback。脚本 87–108 行没保存 empty、failed 和各进程退出码，差额 560 不能独立判定。日志写 Built 而 compiling_crates 为 0，不能认定 Rust 未构建。 |
| suppl2、3 | 两次持锁克隆 exit 1，11/2 个失败，错误 2/3，后续 Cargo 能构建。跨分支有 marker 测试，feature、flags、工具链记录重编 2/27/27，不能由此证明所有 ABI 正确或锁文件内容必然变化。 |
| suppl4 | 7142 个残留可信。脚本 22–34 行仅校验一个源文件，重试使用另一组 10 文件。32、5、跨卷 1 有样本，112 来自单独 SetEndOfFile 探针。 |
| suppl5 | 三次 8 线程中位数 6388.89 ms，43864 cloned + 560 空文件 = 44424。16 线程只有一次，125.46 s 种子准备跨卷。 |
| suppl6 | 原 JSON 四个 first3/last3 汇总字段均为 0，直接从 cycles 复算创建 354.30/340.97 ms，构建 8.477/8.543 s，删除 268.27/305.81 ms。原报告的均值可复算。卷净增 0.86 MiB，宿主增长 480 MiB。每轮脚本 36–55 行只留 build_exit，不能确认克隆和移除全部严格成功。 |

所有历史 MB/GB 按脚本 PowerShell 1MB/1GB 解释为 MiB/GiB。只读复查不重复长周期、脏源码全复制和并发破坏实验。
