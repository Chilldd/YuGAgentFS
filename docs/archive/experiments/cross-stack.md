# 混合仓库与跨技术栈实测 · 2026-12-24

**结论**　可信 npm 安装树有条件可用。依赖图变化必须重装。.NET 7/8 本例不宜默认继承 bin/obj。pnpm 样本应使用自身安装机制。均为小样本，不能泛化到生产工程。

## 方法与复跑

原始批次链接见下表，所有命令在项目根执行，脚本名之前加 `python -B benchmarks/scripts/`。使用现有 Windows 22631、R: 4 KiB ReFS、D: 宿主 VHDX、Python 3.14 和已安装工具。每次使用独立临时根，复用上轮 [probe.rs](../../../benchmarks/scripts/probe.rs) 编译的实验程序，C 显式 Read/Write，D 整簇克隆加尾部读写。未调用 AGY 复制程序。实验在已知可信源上预选目录，未集成正式安全预检。

只读复核运行 `python -B benchmarks/scripts/check_stacks.py`，标准输出应与 [108 条阶段数据](../../../benchmarks/results/stack-metrics.csv)一致。另运行 `python -B benchmarks/scripts/verify.py` 核对历史证据、链接与清场。不要使用 -O。需要重测时先核对[本机前提与预算](device-writes.md)，再选下表入口。脚本依赖 [Lab](../../../benchmarks/scripts/lab.py) 所列本机目录、既有镜像、指定 SDK/包和已缓存的 pnpm 入口。跨栈夹具不含用户代码，npm 初始安装需要访问公共 registry。每批输出独立目录，按实际新批次编号读取，固定复核脚本只检查本报告列出的原始数据。

| 脚本及原始数据 | 范围 |
|---|---|
| [stacks.py](../../../benchmarks/results/mixed-163308-5e8997) | .NET 8 与 npm 同树四组、两工作区并行前端构建 |
| [stacks.py net7](../../../benchmarks/results/net7-163508-812988) | 同一解决方案目标切换至 net7.0，后端四组 |
| [generator.py](../../../benchmarks/results/generator-163448-119367) | 额外启用 System.Text.Json 生成器，替换类型并 clean |
| [pnpm_links.py](../../../benchmarks/results/pnpm-163430-79ed52) | pnpm 10.27.0 本地 workspace 与压缩依赖 |
| [relocate.py --flush](../../../benchmarks/results/relocate-163556-514e21) | 独立刷写。后续负例因截断日志断言失败，完整输出已保留 |
| [relocate.py](../../../benchmarks/results/relocate-163634-4f969a) | 改用完整日志验证失效依赖、索引树及改名删除隔离 |
| [plan_cases.py](../../../benchmarks/results/plan-163619-ddcc52.json) | 路径合并决策表，非正式解析器 |

[夹具](../../../benchmarks/profiles/fixture)固定 React 18.3.1、Vite 6.4.1、Node 24.18.0、npm 11.16.0，SDK 9.0.306，Domain 引用 Newtonsoft.Json，Api 引用 Domain。使用隔离克隆的原生 detached Worktree，底层提交 af51d36，另将夹具写为独立 Git tree，用 read-tree --prefix=fixture/ -u 检出到空前缀。四组夹具树由 write-tree 比对，.NET 8 混合树为 67619a7ffe43f20ee58e30c5b65328ed7160a310。未提交夹具，索引含刻意暂存的前缀，不是正式产品的干净检出流程。仅对临时树强制移除。没有读写 YuG-Git 原仓。

各批 environment.json 记录工具、源哈希和本机运行时列表。events.json 保留命令、计时、输出、资源计数、开始/结束/延迟样本。A 从无项目缓存构建一次，然后重复；A 已完成的树同时用于 C/D。依赖下载准备在计时外，npm 从公共 registry 按 lock 首次预热，随后 ci --offline --ignore-scripts。NuGet 从本机复制两个 nupkg 到私有离线源，同一批共用独立 packages 目录。正式环境仍由 NuGet 管理全局包。每组一次，执行顺序固定，未测冷系统缓存。

## A–D 结果

单位秒。API 列包括 build --no-restore、实际启动 Kestrel、回环 HTTP 请求和读取产物。Web 列包括客户端构建、SSR 构建和 Node 导入断言。增量列为修改源码后再次执行同一验证。各阶段间等待不计入耗时。

| .NET 8 + React | 创建 | npm ci | Restore | API | Web | API 增量 | Web 增量 | 删除 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| A 无修改复跑 | — | — |0.602|1.236|0.972|—|—|0.078|
| B Standard |0.161|0.551|0.762|4.527|0.897|2.325|0.866|0.063|
| C CachedCopy |0.229|跳过|0.734|4.274|0.852|2.547|0.916|0.065|
| D Lightweight |0.192|跳过|0.836|4.721|0.916|2.536|0.874|0.070|

首次预热 npm 3.251 s。A 首建另需创建 0.148、ci 0.559、Restore 1.941、API 4.833、Web 0.854 s。C/D 逐文件 SHA256 等同 A，370 文件全部成功，28,464,098 B。D 有 142 文件含整簇，克隆 27,987,968 B，显式写入 476,130 B。C 写入全部内容。目录明细见 [C](../../../benchmarks/results/mixed-163308-5e8997/C-checked.json)和 [D](../../../benchmarks/results/mixed-163308-5e8997/D-checked.json)。本次免去 ci，未观察到跨目录复用能稳定降低 API 构建时间。

| .NET 7 | 创建 | Restore | API | API 增量 | 删除 |
|---|---:|---:|---:|---:|---:|
| A 无修改复跑 |—|0.642|1.120|—|0.050|
| B |0.170|0.762|3.559|2.082|0.047|
| C |0.185|0.763|3.699|2.200|0.047|
| D |0.222|0.784|3.816|2.267|0.049|

仅验证使用 SDK 9 编译并在本机已安装的 7、8 运行时执行相应目标。没有安装或验证 SDK 7/8。测试是脚本内集成断言，没有独立 dotnet test、浏览器交互、生产发布或真实业务服务。

## 正确性与反例

- **当前源码**。各树头次返回 api-seed、front-seed。分别修改 Domain 和 JSX 后得到 api-B/C/D 与 front-B/C/D，客户端 custom-web 目录实际 JS 中有对应标记，SSR 返回准确 HTML。C/D 并行 Web 总计 0.970 s，标记各自正确。A 的 384 文件内容清单保持一致。验证的是 Vite 自定义输出，未证明输出本身值得继承。
- **依赖变更**。两套后端 D 都从 Newtonsoft.Json 13.0.3 改到 13.0.4，重新 Restore 后 Api.deps.json 为新版本且 API 仍返回 api-D。前端反例移除 react-dom 并离线更新锁，保留旧依赖时客户端与 SSR 仍通过。干净 ci 后同一新树构建在 react-dom/server 处失败，符合预期。说明成功退出甚至运行正常也可能掩盖依赖缺失。负例另对 master 与较早提交 283c2b7 使用相同新夹具树，D 改名删除 react/index.js 后 A 哈希不变。没有两个真实业务分支分别提交锁文件的完整对照。
- **绝对路径**。C、D 接收的 project.assets.json 均指向 A，Restore 后 projectPath 指向本树。API 构建后两个项目 FileListAbsolute.txt 仍含 A 路径。扫描普通、JSON 转义及正斜杠形式，未覆盖任意编码和压缩内容。不能推断所有旧路径都会被实际访问。
- **Source Generator**。[单独证据](../../../benchmarks/results/generator-163448-119367/generator.json)中把 Value 替换为 CurrentValue 后生成新文件并返回 api-new。显式 EmitCompilerGeneratedFiles 的目录内旧 Context.Value.g.cs 仍在，clean 后新旧文件并存。A 既有文件未变，未发现旧代码实际参与编译。不能用 clean 成功证明已清除历史产物。
- **pnpm**。A 安装/重复为 0.443/0.366 s，B 安装 0.343 s。指定 hardlink 和外部临时 Store，[链接记录](../../../benchmarks/results/pnpm-163430-79ed52/links.json)中两个依赖入口均为 Junction，非 symlink。workspace 指向 libs/ui；压缩包 index.js 的 nlink 为 2，和 Store 的 v10/files 文件 samefile。v10/projects 下也有重定向路径，不能把所有匹配都算成硬链接。C/D 对链接子树分别拒绝复制和克隆，未发布；显式实验步骤另走冻结锁离线安装 0.410/0.318 s，运行得到 B-data、C-data、D-data，A 仍为 seed-data。不能把这些时间记为成功继承。未覆盖 pnpm 所有 linker、真正符号链接、跨卷 Store、修改共用硬链接的安全性。故暂不对这种依赖树承诺写隔离。
- **边界**。前端禁用了生命周期脚本；没有原生扩展重编、开发服务器 .vite 缓存、并发安装、完整 MSBuild 路径重定向或用户自定义生成器测试。不得据本例启用任意 node_modules。
