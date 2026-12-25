# Project Profiles 与任务继承计划

> [!NOTE]
> 本文档保留了 M2 阶段确立的 Project Profiles 设计模型与合并规则。目前 M3 阶段已进一步落地**不可变 Baseline**、**完整 `.yug-workspace.toml`**（含 `exclude` / `compatibility` / `activity` / 自定义 `--target-dir`）、**BuildFacts 校验**与**受控 pnpm 依赖树恢复**；现行配置语法与命令用法请参见 [配置规范与 Rust Library 集成](../guides/configuration.md) 与 [功能清单](../features.md)。

**M2 原始设计基线**。从目标提交自动识别子项目，按用户显式选择的任务决定继承。无配置和未知项目均可用 Standard。可选的 `.yug-workspace.toml` 仅声明数据，显式参数优先于受信配置、检测及内置默认值。未经信任的分支配置不授予任何权限。第 3 节完整示例包含后续基线与租约设计，并非 M2 全部字段。

优先支持 Rust、NSH、npm、.NET 和混合仓库。Cargo 和 NSH 仅继承已验证任务产物，npm 安装树须显式验证，Vite、React、Vue 不默认继承框架缓存。pnpm、Yarn 建议原生安装，.NET 建议 Restore 和重建。创建结果分别报告源码、缓存、准备状态和可供调用方选择的后续命令，不自动执行。

正式基线在 M3 引入。M2 允许调用方明确指定可信、停止写入的来源并保证整个读取期稳定，检查来源版本、任务兼容性、活动证据及路径冲突。无法确认时拒绝继承，检查锁不能代替停写保证。已验证部分见[构建缓存](../archive/experiments/cache-control.md)、[跨栈实验](../archive/experiments/cross-stack.md)和[合并样本](../../benchmarks/results/plan-163619-ddcc52.json)。

## 1. 最小边界

Profiles 是 core 内部的有限规则集。输入为目标树文件清单、明确任务、受信配置、已采集的工具与输出事实、基线摘要。输出为逐项决策及依据。识别阶段不执行仓库脚本，不求值任意 MSBuild 项目，不安装依赖，不读取凭据。初版内置静态声明表与少量专用检查函数，不加载外部插件。新增技术栈只需先增加检测和候选，未验证的动作保持关闭。

| 数据 | 内容 | 责任方 |
|---|---|---|
| Project | 相对根、技术栈集合、包管理器、工作区根、子项目、依赖边、命中证据 | Profiles 从 Git 提供的目标树发现 |
| Task | 稳定 ID、工作目录、实际命令参数、目标、配置、依赖任务 | 用户显式选择，Profiles 解释 |
| BuildFacts | 解析后的可执行文件及版本、工具链、平台与 ABI、有效参数、锁文件和配置摘要、实际输出根、全局存储、活跃证据及采集时点 | 可信构建记录或显式提供；未知保留 unknown |
| Candidate | 项目与任务、来源版本及相对路径、目标路径、类别、必要性、兼容性、排除、原因、逻辑量或未知 | Profiles 生成 |
| Workspace Inheritance Plan | 目标 OID、规则摘要、基线版本、任务、互不重叠的发布单元、禁止项、预计方式、降级条件、后续动作 | Workspace 汇入 Git、Baseline、Storage 事实后冻结 |
| Transfer | 源和空目标、文件范围、元数据要求、允许的数据操作、取消与并发预算 | 交给 Storage，不带技术栈语义 |

只记录影响兼容性的非敏感参数。对参数按白名单提取，凭据、环境全集及带令牌 URL 不进入日志或摘要。事实区分已观察、显式声明、推断和未知。冲突或未知不能提升为已验证。基线存原始版本、来源仓库和提交、任务事实摘要、文件清单、信任来源与构建结果。摘要用于比较，不构成内容仓库。

## 2. 发现和选择

1. 从目标 OID 的受控文件发现所有根，按相对路径排序。解决方案和 workspace 是分组节点，成员可另有独立任务。排除 .git、已知产物树、未授权子模块与重解析点，禁止在 node_modules 内继续发现项目。无法确定嵌套关系时列出候选，请求显式映射。
2. package.json 只说明有 Node 项目。按所属 workspace、packageManager、锁文件与实际调用区分 npm、pnpm、Yarn。同一范围出现互斥锁文件且无法确定使用者，返回 AmbiguousManager。框架标签来自依赖和任务，不能直接打开目录继承。
3. 先选任务及其明确依赖闭包，再看输出。未选任务、工具全局目录和历史累积目录不加入传输。优先用该命令已验证的输出；自定义路径必须在允许的根下。输出重定向到工作空间外时仅提示依赖工具自身机制，不自动复制或写入。
4. 检查工具分发、版本、平台、配置、锁文件及依赖图、构建参数、路径绑定和活跃状态。兼容判断为 eligible、rebuild、blocked 或 unknown。不同 OID 可复用同一任务的兼容部分，不能仅凭相同分支、相同目录名或相同 OID 放行。
5. 直接取活跃目录时要求可靠停写或参与式写锁。文件锁探测只提供忙碌证据。优先选择已发布可信版本，持读租约直到验证结束。基线版本缺失、来源不可信或选项变化需要重新规划，禁止从正在写入的源补齐缺失项。

| 任务 | 实际判据 | 本版动作 |
|---|---|---|
| cargo build | 实际 cargo/rustc、wrapper、manifest、profile、target triple、flags、target-dir、build-dir、Cargo.lock | 普通 Cargo 可选已验证 target。fork 的 home/targets、registry、sccache 交给原工具。不同输出根分别判定 |
| node scripts/nsh.mjs build | 记录 NSH 版本、子进程、describe 参数与实际输出 | 候选为该版本生成的根 target 和 .nsh 可写子集。共用工具链单独识别，不能推到 package |
| npm + Vite | Node ABI、OS、架构、npm 版本、安装选项、workspace 成员与锁图、生命周期及原生二进制 | 仅对受信且已验证的安装树显式开启。变化即重新安装，禁止用过期依赖验证新锁。生产 build 不自动带入 .vite 和自定义 dist |
| dotnet build | SDK、TFM、RID、配置、项目引用、包版本、生成器、输出重定向 | 默认在目标 Restore 和重建，保留原生 NuGet 缓存，拒绝整树继承 bin/obj |
| pnpm workspace | linker、导入方式、Store、workspace 依赖及链接终点 | MVP 默认不继承 node_modules，提示调用方使用 pnpm 原生安装。不得逐个跳过链接后发布残缺依赖树 |

### pnpm 依赖树恢复（候选优化）

[离线安装与链接重建实验](../archive/experiments/pnpm-restore.md)中，pnpm 10.27.0 混合夹具包含 2,403 个普通文件和 99 个 Junction。已有基线时，恢复及修正路径的中位数为 131 ms，热 Store 离线硬链接安装为 566 ms。准备基线另耗时约 651 ms。极小样本没有整簇共享，不能把全部加速归因于块克隆。

若后续采用该方案，由 Storage 提供独立文件副本和经验证的内部链接重建能力，Profile 识别布局并处理 `.modules.yaml` 的 `virtualStoreDir` 和 `.pnpm-workspace-state-v1.json` 的 `projects`。仅重建 Junction 后即使 Node 能运行，这些字段仍可能指向源目录。原生 hardlink 安装也可能与 Store 共用文件，不能承诺依赖文件的原地写入隔离。

实现时再评估真实项目收益、版本兼容性、依赖变更及写入隔离。首版不要求实现上述优化，也不自动执行安装脚本。

## 3. 声明与优先级

M2 从目标提交读取配置，须显式传入 `--trust-config`。当前支持 version、workspace.tasks 和 task 的 id、root、command、inherit、required。未知字段拒绝。CLI 显式任务覆盖默认任务。最小示例如下。

```toml
version = 1
[workspace]
tasks = ["build"]

[[task]]
id = "build"
root = "."
command = ["cargo", "build"]
inherit = ["target"]
required = true
```

当前 command 仅匹配支持的任务入口，不授予执行权限。支持 cargo build（可加 --release）、node scripts/nsh.mjs build、npm ci 或 npm run build、pnpm install 或 pnpm run build、yarn install 或 yarn build、dotnet build 或 restore（可带项目或解决方案文件名）。Cargo 和 npm 继承分别要求受控的普通 Cargo.lock 和 package-lock.json。NSH 要求受控的 scripts/nsh.mjs，仅允许 target、.nsh/out 和 .nsh/rust-describe。扫描排除 .cargo-lock、.vite 和 .cache 及其子树。未实现任意目录白名单、完整依赖图分析、工具版本自动核验、跨提交产物兼容推导或下方完整配置的所有字段。调用方负责核实所选任务的产物来源与兼容条件。

建议项目文件为 `.yug-workspace.toml`，只描述数据。下例展示显式任务和可选目录。命令用于匹配已知调用，不授予执行权限。

```toml
version = 1
[workspace]
profiles = ["nodejs", "dotnet", "rust"]
tasks = ["web", "api"]
[storage]
mode = "auto"
fallback = ["standard"]
allow_data_copy = true
[baseline]
selection = "explicit"
version = "local-42"
[exclude]
paths = ["**/.env", "**/.env.*", "**/logs/**", "**/.vite/**"]

[[task]]
id = "web"
root = "frontend"
command = ["npm", "run", "build"]
inherit = ["node_modules"]
required = false
compatibility = ["toolchain", "lock_graph", "platform", "install_options"]
activity = ["managed_writer"]

[[task]]
id = "api"
root = "backend"
command = ["dotnet", "build", "Projects.sln"]
inherit = []
compatibility = ["sdk", "tfm", "project_graph"]
activity = ["managed_writer"]

[[task]]
id = "tool"
root = "tools"
command = ["cargo", "build", "--target-dir", "custom-cache"]
inherit = ["custom-cache"]
exclude = ["**/.cargo-lock"]
activity = ["managed_writer", "cargo_profile_lock"]
compatibility = ["toolchain", "flags", "lock_graph"]
```

- 普通值从低到高为内置默认、自动检测、受信项目配置、显式 CLI。高层显式数组替换低层同名候选，空数组表示停用。排除取并集，强制检查不能被移除。未知键、无效路径、未支持的活动检查或版本直接报配置错误。
- 内置安全限制高于所有来源。仓库声明不能自行授权执行、信任基线、越界访问、覆盖已有数据或放宽操作者禁止复制的约束。新分支配置经可信调用方采纳前只提供候选。命令行只能在已获准范围内选策略。
- task 的路径相对 root，全局路径相对仓库。使用 /，* 匹配一个路径分量内的字符，独立 ** 匹配零或多个分量。禁止盘符、设备路径、UNC、..、ADS、保留名与不明确的尾点或空格。先检查原始输入，再做目标文件系统规范化和身份验证。规则匹配不能替代句柄校验。

## 4. 分类与合并

| 类别 | 默认处理 |
|---|---|
| 受 Git 跟踪 | 由 Git 检出，任何覆盖冲突都中止该计划 |
| 可继承缓存 | 仅从被选任务的可信版本建立独立副本 |
| 全局共享 | 只记录由工具管理，不新建共享可写链接 |
| 临时文件和进程锁 | 排除，不能误排 package-lock.json、Cargo.lock 等依赖描述 |
| 不兼容或需重建 | 提示安装、还原或重建，保留原因 |
| 敏感信息 | 缓存通道硬拒绝，含密钥、认证配置、.env 系列和未知凭据流 |
| 未知 | 默认不选，可由受信配置重新分类，仍需安全与兼容验证 |

合并顺序为目标路径分量归一、按任务筛选、强制检查、应用排除、兼容性判断、按发布根归并。相同来源版本、映射和动作的重复项只计一次，保留所有规则来源。子项的排除或不兼容必须下推到父项的实际文件集合。父目录不能安全裁剪时拒绝整个发布单元。来源版本、映射、复制约束不相容时报告 Conflict，不按命中顺序覆盖。目标树中的同名、文件祖先、受控后代、gitlink 或大小写碰撞均阻止发布。Git 检出后还要复查工作目录已有内容。跨子项目链接不能靠排除链接后宣称依赖完整，相关单元一起交回工具还原。

Workspace 先检查 MVP 同一 ReFS 卷约束，配置、自定义继承路径和 Auto 均不得绕过。构建工具自行管理的全局缓存不参与继承，可保留在原位置。

必要缓存无法满足时停止创建。可选缓存不兼容时在预览中显式移除并报告后续动作。权限、路径或未知语义失败不可转普通复制。未指定模式用 Standard，Auto 只在能力不足或没有可共享范围时按已授权列表选择。用户明确禁止物理复制时，连尾部读写和 CachedCopy 都不能选。运行中失败停止发布，不在半成品上切换策略。

## 5. 预览示例与执行

以下是基于样本的**设计示例**，未运行正式 CLI。选 web 和 api，另有 tools/Cargo.toml。假定 npm 安装树和来源已经过完整验证，且目标卷支持本机已测的 4 KiB 克隆。

| 路径 | 计划 | 理由 |
|---|---|---|
| frontend/node_modules | ReFS，预计 314 文件、27,284,486 B | 锁图一致，已确认无待处理链接；其中预计 427,014 B 读写 |
| frontend/node_modules/.vite | 排除 | 开发预构建未纳入此任务 |
| frontend/custom-web | 不继承 | 由本次构建产生 |
| backend 下两个项目 bin、obj | Restore + 重建 | 文件清单和生成文件有残留风险 |
| NuGet 全局包 | 工具管理 | 非工作空间副本 |
| tools/custom-cache | 未选 | 本次无 tool 任务 |

预览至少输出 schema、目标 OID、任务、版本、预计后端、允许的回退、逐项来源和排除理由、文件数、去重后逻辑量、预计整簇与读写量、风险与后续动作。无法估算用 null，不能填零。预览只读，不能调用会写入的能力探针，缺少已验证能力时标记待探测。执行时重新核对 OID、配置和清单摘要、版本租约、真实卷、路径与目标索引。任何会扩大范围的变化要求重新规划。执行结果另报实际方式。Ready 仅表示约定的发布完成，依赖待还原与任务可运行状态分别返回。

[13 个合并断言](../../benchmarks/scripts/plan_cases.py)只验证固定路径的去重、任务过滤、父子冲突、排除和拒绝判定。未实现完整 TOML 解析、递归发现、链接修复或通用规划器。
