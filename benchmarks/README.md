# Windows 实验复跑与历史数据说明

项目正式文档入口见 [文档中心](../docs/README.md)，历史测试数据总说明见 [历史测试数据归档](../docs/archive/README.md)。优先阅读已有实测记录。以下三条命令只复核历史数据，使用原始本机环境和固定批次，不执行磁盘管理或重跑构建。

```powershell
python -X utf8 -B benchmarks/scripts/verify.py
python -X utf8 -B benchmarks/scripts/check_stacks.py
python -X utf8 -B benchmarks/scripts/check_pnpm_compare.py
```

补充实验单独维护。[pnpm 对照](../docs/archive/experiments/pnpm-restore.md)使用合成 workspace 和独立 Store。[原生工作卷](../docs/archive/experiments/native-volume.md)使用独立 Rust 实验包，无参数只做离线编译，追加 `run` 会创建、格式化并挂载新镜像，不能加入默认测试。下文的 R 盘前提和资源记录适用于早期实验。

## M0 历史实验

从项目根用 PowerShell 7 执行。仅在现有 R: ReFS 4 KiB 实验卷及原有 AGY 资产可用时运行，依赖 Python 3.14、Git for Windows、Git LFS、rustup 1.97.0 MSVC 工具链、Node、原有 USTC 离线 registry 及相应可选工具。无需安装依赖。日志路径见各报告，原始结果按批次存放在 [results](results)，原始 PoC 资产存放在 [legacy-refs-poc](legacy-refs-poc)。

不要加 `python -O`，实验脚本使用 `assert`。

仅按需要选取下列独立入口。`audit` 会创建新快照，`contract` 会从固定样本重新生成 `contract.json`。其他脚本使用 R: 下唯一子目录，Git 仅操作隔离克隆，实验结束清除该夹具。原始工具存在覆盖风险，禁止直接对用户路径调用。不要从此处运行旧 PoC 脚本。

```powershell
python -B benchmarks/scripts/audit.py
python -B benchmarks/scripts/build.py ab
python -B benchmarks/scripts/build.py core ab
python -B benchmarks/scripts/build.py core cd
python -B benchmarks/scripts/build.py core ef
python -B benchmarks/scripts/nsh.py
python -B benchmarks/scripts/storage.py
python -B benchmarks/scripts/faults.py
python -B benchmarks/scripts/recovery.py
python -B benchmarks/scripts/retry.py
python -B benchmarks/scripts/git_cases.py
python -B benchmarks/scripts/perf.py
pwsh.exe -NoProfile -File benchmarks/scripts/contract.ps1
```

## 资源及失败批次

每个 Lab 入口检查 D: 至少 50 GiB、R: 至少 12 GiB 可用，构建和性能组间检查相对该批开始的 VHDX 增长，超过 2 GiB 停止后续组。它是阶段检查，不是硬配额或累计上限。运行前另核对宿主容量。空间快照 C/D/R 是可用字节，`hostSize` 是 VHDX 文件长度。首次 before 到最后 retry 的 after，宿主从 93,621,059,584 增至 97,144,274,944 B（+3360 MiB），R: 可用减少约 34.1 MiB。差值混有后台活动。没有压缩或卸载卷。

保留未完成批次，不能当作有效样本。`cache-161209` 首次配置比较受换行影响，Git 只读包清场失败，已按确切路径清理。`cache-161219` 完成扩展主对照后宿主增长触发中止。`cache-161542` 完成 C/D 后 sccache 在隔离 profile 中找不到配置目录，随后恢复子进程 profile 并指定独立空配置、目录与端口。`files-161418` 普通路径创建超长目录失败，改用扩展路径。`fault-161732`、`161740` 的 Python 异常未提供预期 winerror，改用直接 Win32 调用。`nsh-161620` 冷构建退出 0 后采集器误用 `Popen.check_returncode`，重建同批基线后以 `nsh-161736` 为准。原始 stdout/stderr 以结果目录现存文件为限，失败启动的终端异常未全部落盘。

更多背景请查看 [M0 设计与验证基线归档](../docs/archive/milestones/m0-design-and-validation-baseline.md) 与 [现行系统架构设计](../docs/design/architecture.md)。
