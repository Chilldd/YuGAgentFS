# 构建缓存因果对照 · 2026-12-24

**结论**　官方 Cargo 禁用 wrapper 后，两个目标都能从已完成构建的 target 复用依赖。普通复制得到相同的 Cargo 命中数。块克隆的独立收益体现在创建成本和数据写入，不能把热构建节省的全部时间归给 ReFS。

## 控制变量与证据

在项目根用 Python 3.14 运行下表命令，均以 `python -B benchmarks/scripts/` 为前缀。固定 af51d362a49303d2afeee24e391f9751043af26d，从 R: 实验副本 git clone --no-local，验证仓库根，原生 worktree add --detach。每批独立 CARGO_HOME，仅按锁文件装入本地镜像索引及 crate，离线 fetch 后计时。编译器固定为 rustup which cargo 同目录的 rustc 1.97.0，清除继承的 Cargo/Rust wrapper 配置，显式空 wrapper，E/F 仅开启独立 sccache。Git 用户和系统配置隔离。[环境](../../../benchmarks/results/audit-161257/env.json)记录 PATH、各级配置哈希和环境变量名。采集时无相关变量，用户配置只有 USTC 镜像，仓库配置为 dev 依赖 opt-level 0。启动前未发现 sccache 进程，不启动默认服务读取全局统计。

| 命令及原始目录 | 目的 |
|---|---|
| [build.py ab](../../../benchmarks/results/cache-161219-2c9b16) | 扩展主对照。实跑参数 ab cd ef，在 cd 前触发容量检查。 |
| [build.py core ab](../../../benchmarks/results/cache-162015-75ed13) | 同一 core 目标官方对照 |
| [build.py core cd](../../../benchmarks/results/cache-161542-a4b5f1) | fork 冷、热。实跑 core cd ef，ef 首次启动失败，另批修正。 |
| [build.py core ef](../../../benchmarks/results/cache-161601-035060) | 官方 + sccache 冷、热 |
| [nsh.py](../../../benchmarks/results/nsh-161736-a4b7e2) | 实际 node scripts/nsh.mjs build 三组 |

执行 `cargo build --locked --offline --manifest-path <目标>/Cargo.toml --message-format=json -v`。各组 JSON 有 argv、进程退出、阶段空间、创建耗时及本地指纹摘要，jsonl 保存 Cargo 消息，log 保存实际编译命令。按 compiler-artifact 的 fresh=false 统计单元与去重 package_id，包含构建脚本等，不能直接等同 rustc 进程数。每行一次，全部 exit 0。创建含 Git 检出及必要的继承，省略 .cargo-lock。此处克隆用原 PoC 加 --no-fallback 及数量核对，只用于受控空目标。Copy 使用 Python 3.14 copytree，物理读写结论另见[显式读写实验](performance.md)。

| 目标与模式 | 创建 s | 构建 s | 非 fresh 单元 / 总单元 | 涉及包 |
|---|---:|---:|---:|---:|
| 扩展基线 Seed |0.106|68.48|202/202|156|
| A Standard |0.160|62.44|202/202|156|
| B Lightweight |0.523|8.53|2/202|2|
| Copy |2.994|6.52|2/202|2|
| core 基线 Seed |0.088|8.26|35/35|27|
| core A |0.099|8.14|35/35|27|
| core B |0.202|3.76|1/35|1|
| core Copy |0.279|4.06|1/35|1|
| core fork 冷 Cold |0.086|7.34|35/35|27|
| core C 热 Standard |0.106|0.070|0/35|0|
| core D 热 Lightweight |0.101|0.069|0/35|0|
| core sccache 冷填充 Hot |0.100|11.19|35/35|27|
| core E 热 Standard |0.105|7.63|35/35|27|
| core F 热 Lightweight |0.165|11.95|1/35|1|

- 扩展 B、Copy 均只重编 yug-git-core 和 yug-git-native。基线 229 个指纹 JSON 都保留，另多 2 个。A 重编后也有 227 个与基线同路径同哈希，故不能靠事后哈希判断是否编译。以上不含发布基线的额外副本和 manifest 成本。
- [huacnlee/cargo](https://huacnlee.github.io/cargo/) 0.103.0-5，已关闭自动更新。Cold.log 的 rustc 输出指向独立 home/targets/shared-deps。Cold 后 home/targets 120613118 B，本地 target 仅 177 B，D 只继承这 177 B。C 无继承也全 Fresh。fork 日志显示 partial debuginfo，不能把跨 Cargo 时间差全归因于缓存。未采集共享目录逐文件指纹，依赖 JSON 和实际参数判断。
- [sccache](https://github.com/mozilla/sccache) 0.21.0 使用随机本地端口、空配置及独立 sc，逐组 --show-stats --stats-format=json。冷填充 Rust 命中/未命中增量 0/27，E 为 24/3，F 为 0/0、不可缓存请求增加 1。F 与另一轮 NSH 有重叠，耗时不做独立排名。各批工具热组共用对应冷填充，未交叉组合所有冷热顺序。
- 卷差有明显干扰，例如扩展 B 构建期间可用空间反增约 4533 MiB。保留 C/D/R 和宿主原值，禁止以此估算单个工作空间独占容量。工具配置参见 [Cargo 配置](https://doc.rust-lang.org/cargo/reference/config.html)。

## NSH 真实链路

隔离仓库公共目录只预置 .nsh/toolchain，三棵树均复用该 CLI。Standard 无编译产物，后两组只继承其实际生成的 .nsh 与根 target。CIM 按父 PID 采样，三份 jsonl 都捕获 node 子进程 nsh.exe → 官方 1.97.0 cargo.exe → 同工具链 rustc.exe。实际参数含 .nsh/rust-describe/Cargo.toml、-p nsh-app-yug-git-native-describe、--profile describe。未观察到 wrapper，采样不能排除所有极短进程，也不能追溯旧 AGY 运行。

| 模式 | 创建 s | build s | 合计 s | Git 状态 |
|---|---:|---:|---:|---|
| Standard |0.105|65.338|65.443|干净|
| Lightweight |0.322|7.008|7.330|干净|
| 显式读写 |2.012|6.619|8.631|干净|

冷构建生成根 target 913777396 B、.nsh 6152516 B，两处独立 Rust target 均为零。继承量约 877 MiB，证明这个 build 无需预置历史 37.79 GiB 全集。未隔离 .nsh 与根 target 的各自贡献，不据此省略某一项。未覆盖 package、发布、不同版本工具链或多 NSH 并发。
