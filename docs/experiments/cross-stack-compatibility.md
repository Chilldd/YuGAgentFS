# 跨栈验证

[实验脚本](../../benchmarks/scripts/cow_stack.py)只负责生成已知项目和核对输出。目录选择由测试夹具提供。没有实现通用目录自动准入，也没有在正式代码增加 Adapter。

## YuG-Git 与 NSH

从本机项目读取提交 af51d362a49303d2afeee24e391f9751043af26d 到独立仓库，复制已有工具链，在两个工作树运行 node scripts/nsh.mjs build。[进程与产物日志](../../benchmarks/results/generic/nsh-70cbc7a4/events.jsonl)显示两次均调用 rustup 的 1.97.0-x86_64-pc-windows-msvc/bin/cargo.exe。项目启动器将工具链目录置于 PATH 前面。默认终端的 huacnlee 版本不能代表 NSH。没有证明这条链路使用 huacnlee 全局 targets。

原生首次 88.42 s。继承 .nsh 和 target 后 12.71 s，其中 target 原始 1807 文件、909,962,675 字节、112 个多链接名字。拆分传输 2.82 s，克隆 908,517,376、写入 1,445,299 字节。两次 Git 状态干净，app.json、bundle.js、bundle.js.map、bundle.nshc 的 SHA-256 全相同。未运行 GUI 或比较原生库行为。单次且有并行负载，不能用差值作加速承诺。[旧实验](../../benchmarks/results/nsh-161736-a4b7e2/cow.json)同样成功，但使用受控缓存与旧工具，只作旁证。

## .NET

[net7.0](../../benchmarks/results/generic/net7-939fd8ba/events.jsonl) 和 [net8.0](../../benchmarks/results/generic/net8-1dd046c0/events.jsonl) 分别生成类库和引用它的 xUnit 测试项目。使用本机已装 SDK 和目标运行时，未限定 SDK 为 7/8。NuGet 使用用户 .nuget/packages。源先 restore、build、test，两份工作树均继承两项目的 bin/obj，project.assets.json 中确实残留源路径。分别将返回值与期望改为 2 和 3，并行 restore 后断言 projectPath 指向目标，build --no-restore、test --no-build 通过。删除第一份后再测第二份和源（期望 1）通过。

这验证了样本经 restore 可恢复。更强的回归测试还应让期望来自工作树外并校验实际载入程序集，避免测试本身与被测库同时过期。不能保证直接 --no-restore、其他生成器或跨提交继承安全。未跟踪 NuGet 逐包读命中。

## Node.js

- [npm](../../benchmarks/results/generic/npm-fba69dbb/events.jsonl) 使用 is-number 7.0.0。node_modules 有 5 文件、10,070 字节，无链接。继承后 build 验证运行结果 42，文件身份独立。删除目标后源构建和新树离线安装、构建通过。
- [pnpm](../../benchmarks/results/generic/pnpm-a7ab2b79/events.jsonl) 有 7 文件、11,215 字节、4 个多链接名字、1 个 Junction。克隆被拒绝后由 pnpm 安装。首次要求 samefile 为假失败，[原始记录](../../benchmarks/results/generic/pnpm-57aef3cb/events.jsonl)保留。复测 hardlink list 确认两个工作树和卷根 .pnpm-store/v10 共享 index.js，未试写。删除一树后源正常，新增工作树离线安装和构建通过。工具自身安装可能引入共享写风险，不能把整个依赖树标记为独立可写。要求严格隔离时拒绝该继承操作。
- 两组均禁用安装脚本，未覆盖含原生扩展、postinstall 或生产规模的多包应用。Rust 详见 [Cargo 实验](cargo-coexistence.md)。
