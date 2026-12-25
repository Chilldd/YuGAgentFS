# 并发一致性、恢复与 Git · 2026-12-24

项目根运行 `python -B benchmarks/scripts/recovery.py`、`python -B benchmarks/scripts/retry.py`、`python -B benchmarks/scripts/faults.py`、`python -B benchmarks/scripts/git_cases.py`。同一 Windows 22631 / ReFS / Cargo 1.97.0 环境，每轮新建隔离仓库或目录。**合作式并发和保守恢复样本通过，未证明目录原子快照。**

## 实测

1. [锁竞争](../../../benchmarks/results/recover-161528-3dece2/race.json)用最小 build.rs 屏障固定时序。先独占探测 debug/.cargo-lock 成功，随后启动真实 Cargo，构建暂停时探测错误 32，外部克隆却 exit 0，33 克隆、4 空，构建结束再次可开。对照旧实验中临时文件消失导致 exit 1，成功码和事前探测均不能证明构建结束。仅测此 debug 位置。
2. [恢复记录](../../../benchmarks/results/recover-161528-3dece2/recovery.json)从完成构建的 target 排除 .cargo-lock，克隆到 preparing，生成相对路径与 SHA256 清单，改名为 v1。读者共享打开外部版本锁，更新与退休要求独占。持锁时三进程各建独立 Worktree，三个 target 都匹配清单，同名创建退出 3，独占失败 32。仅约束参与协议者。清单用于小型正确性测试，未把全量哈希成本算进性能数据。
3. 每次先写临时日志、flush、fsync、同目录 replace，再在 Creating、Registered、Cloning、Validated、Published、Ready 各强杀一次。Cloning 停在进入阶段处，实际复制中断另见原 suppl4 与下列取消。活跃时恢复均 Busy，被杀的进程均未输出路径。先 dry-run 再执行两次，创建前 Retry，注册后四阶段 KeepForReview，Ready 后 KeepReady。保留 App.tsx 修改、未跟踪 private、外部 master Worktree 文件和分支指向。破损 JSON 返回 Unknown。测试结束清除隔离夹具与恢复行为分离。
4. [补测](../../../benchmarks/results/recover-retry-162115-fd27d8/retry.json)中无目录的 Creating 经 Retry 实际到 Ready。持读租约时更新、删除在独占步骤均失败 32，释放后移走旧版本，已发布副本哈希不变。运行中取消 2048 文件任务，实测 staging 残留 22 件，退出 130，无成功发布。残留数随时序变化。
5. [故障注入](../../../benchmarks/results/fault-162054-e0f49a/faults.json)在 journal replace 注入 5、112、21，均保留原 Cloning，恢复标记 Unavailable。旧 suppl4 有真实权限及超容量 EOF 证据。本轮未实际填满磁盘、卸载卷或断电，不证明写回耐久性。未覆盖 git 子进程仍存活、多个缓存发布之间或移除过程被杀。禁止据此自动清场。
6. [Git 数据](../../../benchmarks/results/git-161818-fb033f/git.json)在独立仓库修改源 App.tsx 和新增文件，检出 master 与另一提交 283c2b7，两个目标均触发 smudge 标记且 status 干净。用隔离索引放入 target/conflict 及 160000 gitlink，ls-files 能看到两者。LFS 仅验证本地 19 B clean/smudge 跨 Worktree 往返。未做子模块递归检出、远程 LFS、跨分支真实跟踪 target 的端到端拒绝。此类缓存冲突按目标索引预检，未支持场景显式拒绝。

正式接口依据见[模块决策](decision-log.md)。恢复不得从目录名、单个状态或 PID 推断删除权限。[Git Worktree 文档](https://git-scm.com/docs/git-worktree)说明 prune 作用于失效管理项，恢复不调用仓库级 prune。
