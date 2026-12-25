# pnpm 离线安装与依赖树恢复对照 · 2026-12-24

**已验证范围**。固定依赖、已准备基线和热 Store 时，恢复依赖树并重建 Junction 在三组夹具中都更快。首次准备基线有成本。样本并未验证任意 pnpm 项目可安全跳过安装。

## 计时

Windows 现有 R: ReFS 实验卷，4096 B 簇，Node 24.18.0、pnpm 10.27.0。每组包含根、site、ui 三个 workspace 项目，site 引用本地 ui 和本地压缩包。后两组各有 48 个包，每包加入 48 个内容可区分的文件，分别为 256 B 和 8193 B。输入为合成夹具，无网络、原生模块或生命周期脚本。每轮从同一组源码及锁文件的新副本开始，三种方法循环轮换顺序，各 6 次。以下为毫秒中位数（最小至最大），不含源码准备、事后校验和清场。

| 普通文件 / Junction | 恢复文件、重建链接及修正路径 | pnpm hardlink | pnpm copy | 基线准备一次 |
|---|---:|---:|---:|---:|
| 极小 5 / 5 | 51.5（44–70） | 363.0（345–402） | 353.5（339–388） | 3.3 |
| 小文件 2403 / 99 | 141.5（130–173） | 587.7（573–734） | 695.3（637–747） | 707.3 |
| 混合 2403 / 99 | 131.4（123–177） | 565.8（530–610） | 631.9（609–648） | 650.6 |

- 两种原生安装均使用已填充的独立临时 Store，运行 pnpm install，指定 offline、frozen-lockfile、ignore-scripts 和对应 package-import-method。结果包括进程启动。hardlink 组抽检的 index.js 与 Store 是同一文件，未对其原地写入。copy 组作为写入隔离对照。
- 用已安装且停写的 seed 生成基线，记录目录联接的项目内相对目标，普通文件逐个校验并复制到独立目录，断开外部硬链接。准备时间只测一次，未含生成 seed 的安装。恢复使用原有 8 线程 Rust 探针分别处理两个 node_modules 根，启动 Node 批量重建联接，在本次工作空间内修正 pnpm 元数据。未测生产级锁、发布及故障恢复。
- 每轮探针成功克隆的整簇字节 / 初始逻辑字节依次为 0 / 2362、20480 / 618372、18894848 / 18905195。后续元数据重写可能减少共享。极小组全部为读写，不能称为块克隆成功。跳过安装流程也能减少耗时，未单独分离 CoW 的时间贡献。
- 混合组按上述数据估算，已有 seed 时首次准备并恢复约 782 ms，高于直接安装的 566 ms。两次恢复约 913 ms，低于两次安装的 1132 ms。这是估算，非通用阈值。若需要每次再跑 pnpm 安装确认，实际收益会变小。

## 正确性与边界

[初次对照](../../../benchmarks/results/linkbench-182124-f799ba/samples.jsonl)重建链接后能运行，但发现 .modules.yaml 的 virtualStoreDir 和 .pnpm-workspace-state-v1.json 的 projects 键含原工作空间绝对路径。初次扫描未识别 JSON 转义路径。保留[初版脚本](../../../benchmarks/results/linkbench-182124-f799ba/script.py)，不混入修正批次。更早的[探针准备记录](../../../benchmarks/results/linkbench-182115-22c2f9)未生成有效样本，原因是仅含链接的目录没有随普通文件生成。

修正批次逐轮核对锁文件、除两份元数据外的文件哈希、全部链接目标，改动本地 ui 并由 Node 加载所有直接依赖，检查标记和真实解析路径。恢复与 copy 组原地改写抽检依赖文件，混合组另改写 8193 B 文件的首块。seed、基线和抽检 Store 文件保持不变。每组最后一次恢复后额外执行冻结离线安装，分别耗时 369、360、357 ms，均报告 Already up to date，复查运行和链接通过。这一步未计入恢复耗时。

**建议**。保留原生安装作为通用路径。仅在固定版本、依赖和布局，且可验证全部链接终点及路径字段时继续试验恢复。pnpm 元数据处理应留在 Profile。尚未覆盖真正的符号链接、内部多硬链接关系、依赖更新、真实大型仓库、构建脚本和并发换链。不得将本次结果作为默认启用依据。

## 复现

在具备 M0 工具链及实验卷的项目根执行。新运行写入独立批次，复核默认读取本次数据，也可传新批次目录。

```powershell
python -X utf8 -B benchmarks/scripts/pnpm_compare.py
python -X utf8 -B benchmarks/scripts/check_pnpm_compare.py
```

[实验脚本](../../../benchmarks/scripts/pnpm_compare.py) · [复核脚本](../../../benchmarks/scripts/check_pnpm_compare.py) · [环境与夹具](../../../benchmarks/results/linkbench-182222-101f03) · [54 条原始记录](../../../benchmarks/results/linkbench-182222-101f03/samples.jsonl) · [分组汇总](../../../benchmarks/results/linkbench-182222-101f03/summary.json)
