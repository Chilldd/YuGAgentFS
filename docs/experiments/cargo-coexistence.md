# Cargo 透明共存

[四组原始命令](../../benchmarks/results/generic/rust-8500fe47/events.jsonl) · [中位数与范围](../../benchmarks/results/generic/summary.csv) · [脚本](../../benchmarks/scripts/cow_lab.py)

本机默认 C:\Users\EDY\.cargo\bin\cargo.exe 为 huacnlee/cargo 0.103.0-5（Cargo 1.102.0）。rustup which cargo 返回 stable-x86_64-pc-windows-msvc 的官方 1.96.0。普通项目 rustc 1.96.0。使用相同 ReFS 仓库 fd0d646536de2f61d7848c72fec8b8f79b283d0d、默认 debug、一个可执行 crate 与一个本地路径依赖。各用绝对路径调用，没有重定向常规构建环境。

|组别|创建 ms|首次 build ms|重复 ms|第二次单 crate 修改 ms|
|---|---:|---:|---:|---:|
|A 原生、官方|42.5|218.3|23.8|170.2|
|B 继承、官方|53.4|216.3|21.5|160.2|
|C 原生、默认|44.1|75.7|74.3|180.3|
|D 继承、默认|81.4|81.1|88.5|210.8|

每组 3 次，中间一轮反序。首次指新工作树第一次运行，种子预先构建。独立新包首次种子 build -vv 为官方 891 ms、默认 933 ms，未清空系统页缓存或已有依赖，不能称为全局冷启动。官方 target 共 39 文件、3,095,047 字节，6 个多链接名字，闭合拆分克隆 3,059,712、写 35,335 字节。默认 target 共 6 文件、1,444,245 字节，无硬链接或 Junction。默认全局目录为用户 .cargo/targets，新增 trial8500fe47-f9dce804 子树，出现硬链接和 Junction。早期遍历可能重复计入 Junction，容量请用后续并行组剪枝后的 cache 记录。没有把全局内容复制进工作树。

D 比 C 首次多 5.4 ms，重复多 14.2 ms，增量多 30.5 ms。首次范围分别 72.1–97.2 和 57.1–94.8 ms，重复范围 65.0–100.5 和 68.8–84.6 ms。超过 5% 调查线，波动重叠，不能归因为持续的构建减速。创建多 37.3 ms，包含预检和 CLI 启动。另见[并行复测](parallel-storage-benefits.md)。

每树运行 build、test、run，直接执行 exe 校验两次修改后的不同数字，再同时修改主程序和库，改路径依赖版本后输出仍为 33。删除目标后种子输出仍为 1。独立 clean 试验仅在子进程指定一次性 CARGO_HOME，官方删除 39 文件、默认删除 60 文件，重建均输出 1，原种子仍运行。未用真实共享缓存做破坏性清理。并行覆盖默认 Cargo，未做官方多树并行矩阵、远程依赖换版或 sccache 接入。真实 NSH 调用链不同，见[跨栈](cross-stack-compatibility.md)。
