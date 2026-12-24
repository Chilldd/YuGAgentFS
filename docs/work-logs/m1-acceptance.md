# M1 首轮验收 · 2026-12-24

**结论**　Windows 独立存储、Rust 库、CLI 和受管卷已在本机做分阶段验证。常规测试 13 项、显式磁盘专项 4 项通过。保留可信测试目录限制，暂不放行任意用户路径。新建卷首次命令在最后的重开核验失败，修正后复核了同一镜像，尚缺修正后全新镜像一次性成功的证据。

## 范围与复核入口

- Windows 10.0.22631，管理员令牌，官方 Rust/Cargo 1.96.0，windows 0.62.2。C: 和 D: 为 NTFS，已有 R: 仅查询。测试镜像为当次授权的单块动态 VHDX，最大 55,834,574,848 B，目录入口无独立盘符，实测 ReFS 4,096 B 簇。
- 产品工作区只有 [Core](../../crates/core/Cargo.toml) 和 [CLI](../../crates/cli/Cargo.toml)。另用 cargo metadata --no-deps 确认 volume_lab 仍以自身为工作区根。未运行旧 PoC，未修改实验目录和原项目。当前目录无 Git 元数据，未进行 Git 差异或提交操作。
- 本次用 rustup which cargo 所在目录优先，进程内设置 CARGO_HOME 为 .build/home，CARGO_TARGET_DIR 为 .build/out，禁用 wrapper，复制本机已有 registry 索引和压缩包后离线构建。常规构建无需复制缓存。测试登记目录为 target/m1-registry，镜像为 target/m1-lab/storage.vhdx。

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --release
cargo build --release
```

以上均通过。常规测试不做创建、格式化、卸载或分离磁盘。专项由操作者单独指定获授权的隔离卷，不能对任意已登记卷直接运行。以下为本次执行顺序，ID 由登记记录核对，测试卷最后已分离。

```powershell
$env:YUGFS_HOME = "$PWD\target\m1-registry"
# 仅本次新镜像创建时执行一次
yugfs volume create "$PWD\target\m1-lab" --size 52GiB --json
yugfs volume list --json
$env:YUGFS_TEST_ID = "4a2c-18f43968b8d2d4b4-1"
yugfs volume info $env:YUGFS_TEST_ID --json
yugfs volume mount $env:YUGFS_TEST_ID --json
cargo test --locked --release --test refs -- --ignored --test-threads=1
$env:YUGFS_DETACH_VIRTUAL_ID = "771B11A0-B45F-4566-A9DC-2DF03077DD40"
$env:YUGFS_LEAVE_DETACHED = "1"
cargo test --release --lib remount -- --ignored
```

## 阶段一 · 只读探测与计划

- [路径和语义](../../crates/core/src/storage/platform.rs) 逐级按句柄打开，不沿树内重解析点递归。用卷 GUID、卷序列号和 128 位文件 ID 校验身份。预览不写探针文件，能力标志与实际成功分开显示。R: 与受管入口同为 ReFS，实际 GUID 不同。D: 到入口虽盘符相同，实际跨卷。
- [存储回归](../../crates/core/tests/storage.rs) 覆盖同源、双向嵌套、已有目录、大小写冲突、Unicode、长路径、设备名、流、硬链接、Junction、稀疏拒绝、锁定写者和过期计划。符号链接用例取决于本机创建权限。小文件默认拒绝，Auto 解释切换原因。对不支持的语义遇首个错误即停止，scanComplete 为 false。
- 审查发现只申请属性权限无法阻止目录改名，已增加目录读取权限且不共享删除。测试在计划、传输、校验和发布回调尝试改名，系统均拒绝。已测真实 Junction 与外部哨兵，未逐阶段成功注入卷替换。

## 阶段二 · 传输与安全发布

- [真实 ReFS 测试](../../crates/core/tests/refs.rs) 验证 0、1、C−1、C、C+1 和 1 GiB−1、1 GiB、1 GiB+4097 的内容、长度及整簇分段。大文件逐份比对 SHA-256。0、1000、8192、10000 B 四文件分别为空、纯读写、纯克隆、混合，实际克隆 16,384 B，写入 2,808 B，逻辑 19,192 B。CloneOnly 预检列出两项阻断。验证改名、截断、改写、删除、删除源及另一副本保持可读。
- [执行器](../../crates/core/src/storage/execute.rs) 共享实例线程额度，按文件领取，缓冲区按需增长至每线程 1 MiB。验证空目录 0 线程、单文件 1 线程、上限 2 和默认上限、并发争抢、取消及额度归还。模拟能力判断后在 NTFS 发出真实克隆请求，IOCTL 失败未回退。此用例不代表真实 ReFS 故障注入。
- 单文件和目录在重命名前后分别强杀子进程，重试没有清扫旧暂存对象或替换已发布对象。新增外来对象会阻止发布，取消后外来文件仍在，主错误与清理残留分列。回调异常不会发布。已验证只读空文件复制及取消清理。稀疏文件在预检拒绝，未宣称保留稀疏孔。

## 阶段三 · 卷管理与集成

- [原生卷管理](../../crates/core/src/volume/mod.rs) 在 VHDX 句柄、文件型总线、容量、RAW、零分区、GPT、分区类型、关联卷和磁盘区段核验后完成格式化与目录挂载。首次 create 在登记落盘后查询物理路径返回系统码 5，原报告阶段为 register。补齐查询所需句柄权限，区分 reopen 阶段。未重新初始化或重新格式化。后续独立进程 info、list、mount、整树读写均通过。
- 并发争抢曾因同时打开镜像收到系统码 5，测试中另一任务等待同步点超时前被终止。测试改为有界等待，产品仅对只读打开的 5/32 错误在 500 ms 内重试。复测两个任务均进入发布阶段，只有一个成功，另一方未清理成功方数据。
- 虚拟磁盘 ID 和卷 GUID 不匹配使用内存错误记录验证。持有打开文件时锁卷失败；关闭后依次刷新、锁卷、卸载文件系统、移除入口、释放卷句柄和分离。脱挂时 Auto 拒绝写入宿主，重挂后逐字节核对 65,539 B 标记。最终 volume info 返回 mounted=false、capabilities=null，Get-DiskImage 返回 Attached=False。保留已分离镜像及登记记录，镜像长度和宿主分配均为 2,789,212,160 B。该镜像包含当次夹具和测试中断现场，清理默认 target 会一并移除。
- [CLI 契约测试](../../crates/cli/tests/contract.rs) 覆盖六个命令的 JSON 外层、成功或错误分支、退出码 0–5、进度分流与预览执行统计一致。取消在库测试验证，未通过控制台真实发送 Ctrl+C 验证退出码 130。

## 性能记录

[三轮原始数据](m1-performance.csv) 来自 Release 独立 CLI 进程。在相同无盘符入口，依次对四个 64 MiB 文件、两万个 256 B 文件及本次开发中复制的 crates 源码快照执行 clone --mode auto --json，目标每轮新建，不清系统缓存。下表为中位数及范围，单位 ms。首项从请求开始算至首个文件完成，传输列包括执行期复核及发布。短于 1 ms 的观测显示 0。

| 分组 | 扫描 | 首项 | 传输 | 总耗时 | 每轮克隆 / 写入 B |
|---|---:|---:|---:|---:|---:|
| 4 大文件 | 0 (0–0) | 10 (8–15) | 9 (7–31) | 13 (10–35) | 268435456 / 0 |
| 20000 小文件 | 544 (538–548) | 551 (545–554) | 1894 (1886–1970) | 2437 (2436–2518) | 0 / 5120000 |
| 11 文件混合目录 | 1 (0–2) | 8 (7–9) | 7 (7–8) | 12 (11–13) | 49152 / 12815 |

plan 为清单容量估算，三组分别 928、3,830,464、3,053 B。peak 为约 1 ms 轮询进程峰值工作集所得最大观测，三组最高 6,172,672、11,239,424、6,119,424 B。未单独采集分配器峰值，不能把清单容量当作扫描峰值或把克隆字节当作物理节省。此轮没有真实大型构建树、冷缓存或设备写入对照。

## 尚未放行的场景

未在修正后的全新镜像复测 create 成功终态，未实测非管理员、磁盘满、断电、跨 Windows 版本、两块可写 ReFS 互换、操作中成功脱挂、全部 ACL 和完整性组合。未做 Git Worktree 及各构建工具路径兼容性专项。尚无对抗同权限恶意进程的保证，递归复制不是快照。仅用于可信、已停写来源，M2 及后续功能未实现。
