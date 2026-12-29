# 主动内容去重 Phase 0 工作记录

## 范围与安全边界

- 仅在现有 YuGAgentFS 工作树完成 Phase 0 的只读测量、统计复核、隔离安全回归与故障注入；未对现有工作空间、原始实验数据或业务文件执行去重，未创建、格式化或挂载卷，未填充磁盘。
- 原有两份设计/导航文档 `docs/README.md`、`docs/active-deduplication-plan.md` 未由本轮修改；原始 09 样本 JSON 和 `benchmarks/dedup_lab` 原资产保留不动。
- 本轮启动前已先修复 `crates/core/examples/phase0_fault_harness.rs` 与 `crates/core/tests/dedup_phase0.rs` 对 `YUGFS_PHASE0_SANDBOX` 路径/固定子目录的直接 `remove_dir_all` 危险：二者现在要求环境变量指向已存在的隔离实验父目录，只用 `tempfile::tempdir_in` 创建全新唯一子目录，只清理本次创建子目录，父目录及其既有内容一律不删除；集成测试加入父目录哨兵保留验证。
- 本轮新增的 Phase 1A 公开原型（`crates/core/src/dedup/mod.rs`、`crates/cli/src/dedup_cli.rs`、CLI `dedup` 路由、JSON Schema `dedup`/`DedupPlan`/`DedupMode`、契约枚举）已从正式接口移出并删除仓库内文件；原型副本保存在专用临时文件：
  `D:\YuG-Workspaces-Sparse\yugfs.volume\_phase0_tmp\phase1a-dedup-prototype-df2dea5ab92e4d268eb2e943b6bcba8e.rs`（SHA-256 `1B82C84BF323674A89A20EA62FDF2A8A3F4D9A5371A6146D3A8D16B0BD3F7598`）。未在正式 CLI/schema 发布任意根目录扫描、`hybrid-64k`、`--recompute` 或 `--execute`；复算与 09 复现入口为独立脚本。

## 环境

- 平台：Windows 11 家庭版 `10.0.22631`；隔离 ReFS 卷 `\\?\Volume{10b9196b-7de6-4229-90a7-20964d78bb40}\`，ReFS 3.10，簇大小 `4096` 字节，块引用计数可用。
- 隔离实验父目录：`D:\YuG-Workspaces-Sparse\yugfs.volume\_phase0_tmp`（原有 `basic`、`fault_final`、`fault_run` 内容全部保留）；每次运行只在其下新建唯一的 `phase0-dedup-*` / `phase0-fault-*` 临时子目录。
- 普通核心库回归使用全新唯一非 Git NTFS 临时目录 `D:\YuG-Workspaces-Sparse\phase0-corelib-ntfs-8db7315f9e7a49cda0c5bc6066627024`，在运行进程中把 `TMP`/`TEMP` 指向该目录（默认用户 TEMP 位于 Git 仓库内）。
- 工具链：默认 Cargo `1.102.0`（`rustc 1.96.0`，huacnlee/cargo 包装）；可用官方 Rust `1.97.0-x86_64-pc-windows-msvc`（09 复现脚本默认使用）；Python `3.14.6`。离线依赖缓存可用。

## 统计与复算

`stats/deep.rs` 本轮修正：
- `normalize_mappings` 对负 LCN 返回 `ExtentKind::Unknown`（不再无条件标为 `Delayed`，因为 FSCTL 无法仅凭负 LCN 区分稀疏洞与延迟分配）；缺段/空映射保留 `Unknown`；
- `query_file_extents` 使用卷实际 `cluster_bytes` 计算逻辑簇数，并以 `mappings_complete` 校验映射必须从 VCN 0 连续覆盖到逻辑末尾（缺段、重叠、空映射、截断均不完整），未知映射文件计入 caveat；
- 修复前一位实现中扫描阶段已乘簇大小再由加权 sweep 重复乘簇大小的问题，恢复基线统计口径（按卷实际簇大小转换字节后扫描）；移除与真实 `sweep_cluster_sharing` 重复的仅单测使用的 `sweep_cluster_sharing_weighted`，相关测试改用真实 `byte_range` + `sweep_cluster_sharing`；
- 新增单元测试覆盖负 LCN→Unknown、缺段/空映射归一化、`mappings_complete` 的空/缺段/重叠/截断，以及乱序 VCN 与不同偏移部分共享判定。

独立复算脚本：`python benchmarks/scripts/dedup_recompute.py`（仅标准库，只读 09 原始 JSON；默认 64k 分支，`--branch 16k` 可切换）。所有 `*Delta*` 字段统一为“结束值减开始值”，按计划第 8 节允许负值：物理占用减少为负，卷可用空间增加为正；估计量与克隆量为正值。64 KiB 分支输出：

| 项目 | 字节 | MiB |
| --- | ---: | ---: |
| 固定块规划预计可去重 | 787,808,256 | 751.3125 |
| 固定块执行克隆字节 | 798,031,872 | 761.0625 |
| 范围内已映射物理簇并集差（结束-开始） | -487,239,680 | -464.66796875 |
| 未分配或延迟分配差（结束-开始） | -300,437,504 | -286.51953125 |
| 卷可用空间即时增加（结束-开始） | +63,737,856 | +60.78515625 |

16 KiB 分支同样可由脚本复算（规划 942,047,232 B、克隆 954,925,056 B、已映射并集差 -632,115,200 B、未分配差 -309,882,880 B、卷可用差 -7,081,984 B，均按结束-开始）。原报告“751 MiB 实测净释放”不是验收基线；物理并集、未分配和卷可用变化必须分别记录，范围外引用、异步回收等会影响读数。

## 09 样本真实复现入口与参数说明

- 入口脚本：`benchmarks/scripts/dedup_repro_09.py`（默认仅打印计划；必须显式 `--execute` 才会在实际隔离父目录下创建全新 uuid 运行目录进行构建/写入，不覆盖原资产）。
- 复现命令（64 KiB）：`python benchmarks/scripts/dedup_repro_09.py --execute --block 65536 --sandbox-parent D:\YuG-Workspaces-Sparse\yugfs.volume\_dedup_exp_sandbox`；16 KiB 用 `--block 16384`。父目录必须预先存在；当前该父目录尚未创建，因此本轮仅验证默认计划输出与 `--execute` 的明确报错，未执行大规模复现实验。脚本调用 `dedup_lab clone-tree <ws1> <ws2>`，ws2 目标目录由 clone-tree 自行创建、不能预先 `mkdir`；复制源码时忽略 `target`。
- 参数与工作负载：官方 Cargo 1.97.0 离线构建的三个工作空间 `ws1`（干净源码复制、改 `fault.rs`、全量构建）、`ws2`（`dedup_lab clone-tree` 同卷 COW 派生，clone-tree 会自行创建目标目录，调用前不预创建空 ws2；改 `main.rs`、增量构建、删除自身 `target/debug/incremental` 重建）、`ws3`（独立复制、改 `stats_cli.rs` 全量构建）；`yugfs-dedup-lab analyze --blocks <block> --execute-b <block> --no-cdc --cdc-cutoff 8192 ws1 ws2 ws3`，方案 A 只读，方案 B 对应块大小实际执行；记录去重前后 ws3 空跑与增量构建耗时和 `yugfs.exe --version`。
- 环境要求见上（Windows 11 10.0.22631 / ReFS 3.10 / 4 KiB / 官方 Rust 1.97.0 / dedup_lab release / Python 3.14）。基线未保留当时 09 的生成脚本，新增入口按原文档和 04b 程序流程重建，并输出新批次 JSON 到新目录；本轮未重复执行高成本构建/去重实验。

## 本轮实际运行的验证

1. **安全清理修复后编译与隔离 ReFS 集成安全测试**：
   `$env:YUGFS_PHASE0_SANDBOX='D:\YuG-Workspaces-Sparse\yugfs.volume\_phase0_tmp'; cargo test -p yugfs-core --test dedup_phase0 --features fault-injection -- --ignored --nocapture --test-threads=1`
   结果：**8 项通过，0 失败，0 忽略**（仅显式 `--ignored` 触发；默认及 `--all-features` 测试运行不会进入实验）：
   - `phase0_sandbox_preserves_sentinel_and_uses_unique_child`：父子目录唯一、父目录哨兵保留；
   - `phase0_query_extents_is_complete_ordered_and_real_partial_share`：真实 4 KiB ReFS 有序映射完整、空文件空映射完整、源 4 KiB→目标 8 KiB 的 8 KiB 不同偏移克隆，映射对应 LCN 相同，深度统计 `sharedPhysicalClusterBytes=8192` 且总物理减少 8192，完整 SHA-256 与快照元数据（FileId、创建/访问/写入/Change 时间、属性、链接数、DACL、逻辑/分配字节）不变；
   - `phase0_writable_mapping_survives_closed_file_handle_and_blocks_share_open`：保留可写 `MapViewOfFile` 并关闭原文件句柄后，以 `share_mode(1)` 受保护打开被拒绝 `ERROR_SHARING_VIOLATION (32)`；经映射写入生效，释放视图后可打开；
   - `phase0_external_writer_and_share_mode_protection`：活跃写者占用时受保护打开被拒绝；受保护句柄期间外部写/改名被拒绝；
   - `phase0_external_hardlink_and_reparse_parent_are_refused_without_outside_change`：外部硬链接使 `nlinks=2`，控制流校验拒绝多硬链接；父目录替换为 junction 后校验识别重解析组件并拒绝，重定向目标哈希全程不变（仅验证控制流与内核句柄行为，未开放正式执行器）；
   - `phase0_same_length_same_time_replacement_has_new_identity_and_old_handle_isolated`：同长度同最后写入时间的替换文件 FileId 改变，控制流复核拒绝；旧句柄仍指向原对象且新旧哈希不同；
   - `phase0_alternate_data_stream_and_metadata_survive_clone`：克隆后主数据 SHA-256、备用数据流内容、完整元数据快照保持一致；
   - `fault_cases::phase0_segment_fault_after_success_and_rescan_and_cancel`：首段成功后注入 `storage.duplicate_range` `DISK_FULL`，内容与元数据保持完整，仅首段映射共享，重扫后继续剩余段全部共享；取消令牌在第一段后停止后续段且内容/元数据不变。
2. **隔离故障注入示例**：`$env:YUGFS_PHASE0_SANDBOX='D:\YuG-Workspaces-Sparse\yugfs.volume\_phase0_tmp'; cargo run -p yugfs-core --features fault-injection --example phase0_fault_harness --offline`：`faithful_range_clone`、`fault_injection_retry` 均 `passed: true`，报告写入新建子目录 `phase0-fault-I5d3gs\phase0-fault-report.json`（路径每次不同），能力矩阵确认 ReFS 4 KiB、`blockRefcounting=true`。默认特性下该 example 仅打印需启用 `fault-injection` 的提示并退出 2，不触碰环境变量或创建实验目录。
3. **普通核心库回归**（新唯一非 Git NTFS 临时目录设进程 `TMP`/`TEMP`）：`cargo test -p yugfs-core --lib --offline` → **145 passed; 0 failed; 1 ignored**（其中包含既有的 `workspace::snapshot` 等回归与本轮新增 `stats::deep::phase0_mapping_tests` 映射测试）。
4. **CLI 契约测试**：`cargo test -p yugfs --test contract --offline` → **6 passed; 0 failed**，确认 schema/命令枚举已移除 dedup 原型后仍与正式 CLI 契约一致。
5. **格式化**：运行 `cargo fmt --all` 后，`cargo fmt --all -- --check` 通过（exit 0）。
6. **本轮复测（特性门控/ignore 修复后）**：
   - `cargo test --offline --locked -p yugfs-core --test dedup_phase0` → 0 项运行（默认特性已门控，不执行实验）；`--all-features` 且不设 `YUGFS_PHASE0_SANDBOX` → 8 ignored，0 失败，不执行实验；
   - 设置 `YUGFS_PHASE0_SANDBOX=_phase0_tmp` + `--features fault-injection -- --ignored --nocapture --test-threads=1` → **8 passed; 0 failed; 0 ignored**；
   - `--features fault-injection --example phase0_fault_harness` 隔离运行通过（faithful_range_clone、fault_injection_retry、capability_matrix 均 passed）；默认特性 example 仅提示并退出 2；
   - `cargo test -p yugfs-core --lib phase0_mapping_tests` → 8 passed；`cargo check --workspace --all-features` 通过；`cargo test -p yugfs --test contract` 6 passed。
   - 环境说明：本机全局 Cargo wrapper 注入的 `-A dead_code_pub_in_binary` 在当前 rustc 报 `unknown_lints`（既有工具链包装现象，非本轮改动引入），除此之外无新增编译警告。

## 能力矩阵与未测项

| 检查项 | 当前结果 | 适用环境/说明 |
| --- | --- | --- |
| ReFS + 块引用计数；4 KiB 簇 | 已验证 | 当前隔离卷 |
| 真实查询有序映射、空文件与空映射、不同偏移部分共享 | 已验证 | 当前隔离卷，集成+单元测试 |
| 克隆后 FileId/创建/访问/写/Change 时间、属性、nlink、DACL | 已验证（隔离小文件） | 元数据未调用恢复，快照前后一致 |
| 不同偏移区间克隆 | 已验证 | `storage::duplicate_range(src_offset,dst_offset)` 仅在 `fault-injection` 特性下编译，禁止作为正式可写 API 使用；无正式执行 CLI |
| 可写内存映射保留视图关闭原句柄的 share_mode 保护 | 已验证 | 拒绝 `share_mode(1)` 打开；正式执行需保持关闭 |
| 外部写者/改名/删除保护 | 已验证 | `share_mode(1)` 句柄保护；只验证锁冲突机制 |
| 多硬链接、父目录 junction 重解析、同长度同时间替换 | 控制流校验已验证；目标文件未改 | 真实 ReFS 句柄/属性行为 + 测试内控制流拒绝；正式执行器未开放 |
| 分段首段后注入失败、取消、重扫剩余 | 已验证 | `fault-injection` 特性；未测真实进程强杀（复用旧 02_concurrency C5 证据） |
| 备用数据流（ADS） | 局部已验证 | 隔离克隆后 ADS 内容与元数据保持；未测所有 ADS 边界/属性 |
| 64 KiB 簇环境 | 未测 | 本机仅有 4 KiB ReFS 卷；未创建、格式化或挂载卷 |
| 限容低空间卷 | 未测 | 未创建/填充磁盘；不把模拟磁盘满等同于真实低空间 |
| 引用上限（8175 次）与进程强杀 | 沿用原始证据，未本轮重跑 | 见 `01_probe_refs.json`、`02_concurrency.json`；需隔离卷复验以开放正式执行 |
| Integrity 属性、其他 Windows/ReFS 版本、所有 ACL/时间自动变化 | 未充分验证 | 不开放未验证环境的写入 |

## 安全结论

正式去重写入能力保持关闭：未发布 `yugfs dedup`、`--execute`、任意根目录扫描、`hybrid-64k` 或 `--recompute` 正式接口。`storage::duplicate_range` 仅在 `fault-injection` 特性下提供测试用受控入口，不作为正式可写 API；`crates/core/tests/dedup_phase0.rs` 同受该特性门控且 8 项测试均 `#[ignore]`，仅在显式 `--ignored` 且指定专用 ReFS 父目录时运行，默认与 `--all-features` 无环境时均不执行实验。Phase 0 的本机隔离测试证明句柄共享保护、身份/元数据复核、分段失败与取消可保持数据完整，但 64 KiB 簇、限容低空间、真实执行器全矩阵等前置条件未全部通过，不得据此开放正式写入。
