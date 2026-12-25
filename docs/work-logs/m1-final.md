# M1 补充验收 · 2026-12-24

**本机可信测试目录范围内通过。** [交接清单](../archive/milestones/m1-handoff.md)以[首轮证据](m1-acceptance.md)和本次复核共同验收。Windows 10.0.22631，Rust 1.96.0，官方 Cargo，Release，进程内隔离缓存。新增测试未改变产品的卷创建、分离或存储逻辑。

## 自动化验证

```powershell
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --workspace --release --locked
```

格式、Clippy 和 14 项常规测试通过。5 项真实卷测试默认忽略，独立执行全部通过。以下是当次命令，执行前必须单独取得目标镜像授权。登记 ID 和虚拟磁盘 ID 必须来自同一块专用镜像，不能照搬到其他机器。

```powershell
$env:YUGFS_HOME = "$PWD\target\m1-final-registry"
$exe = "$PWD\.build\out\release\yugfs.exe"
& $exe volume create "$PWD\target\m1-final" --size 52GiB --json
$env:YUGFS_TEST_ID = "bc0c-18f43a2edfa0ccc4-1"
$env:YUGFS_DETACH_VIRTUAL_ID = "38D1A3F0-A183-4BF4-989D-1F22E48CC332"
cargo test --release --test refs -- --ignored --test-threads=1
cargo test --release --lib remount -- --ignored
# 复核外部数据后，最后一轮重挂测试结束时安全分离
$env:YUGFS_LEAVE_DETACHED = "1"
cargo test --release --lib remount -- --ignored
```

## 结果与审查

| 项目 | 实际证据 |
|---|---|
| 新建与查询 | 第二块 52 GiB 动态镜像一次完成初始化、GPT 分区、格式化、挂载、登记和跨句柄重开。卷 GUID 为 841781ab-c515-4a2e-a50c-2d3cd9a65b83，4 KiB 簇。再次创建同一镜像返回 TARGET_EXISTS，已执行步骤为空。list、info、mount 均能识别。 |
| 权限与特殊语义 | [受限令牌测试](../../crates/core/tests/security.rs)在专用线程禁用管理员组和额外权限，创建预检返回 ACCESS_DENIED，同名哨兵不变。真实 ReFS 上，保护 DACL、启用完整性流的文件均在 Auto 扫描时拒绝。失效符号链接占用目标，返回 TARGET_EXISTS，链接保留。 |
| 换链与清理 | [NTFS 回归](../../crates/core/tests/storage.rs)在扫描后将源子目录换成指向外部哨兵的 Junction，又在发布或取消清理前将外来 Junction 放入暂存树。无目标发布，外部内容未变，清理保留外来项并报告残留。 |
| 在线替换 | [ReFS 专项](../../crates/core/tests/refs.rs)在计划完成、传输前后、校验和发布回调内尝试改名目标父目录及独占锁卷，系统均拒绝，锁卷返回 5。随后取消，无临时残留。未绕过锁强制分离。 |
| 恢复与错误入口 | [重挂回归](../../crates/core/src/volume/mod.rs)先核验 ID、区段和占用，安全分离后，Auto 无宿主写入。替换为同名目录时 PATH_UNSAFE，原入口非空时 TARGET_EXISTS，哨兵保持原样。恢复入口后重挂成功。错误虚拟磁盘 ID 与 GUID 使用内存错误记录测试。 |
| 竞争与隔离 | 同一实例并发写入同名目标只成功一次。并行取消不影响另一副本，分段、混合计数、删除源后读取和跨卷策略均复测通过。 |
| 控制台 | 在独立隐藏控制台用 1024 个 8 KiB 文件，收到传输首项进度后分别发送 CTRL_C_EVENT 和 CTRL_BREAK_EVENT。两次均退出 130，stdout 可解析为单个 cancelled 对象，未发布，cleanup.errors 为空，无残留。 |
| 空间不足 | 仅在第二块动态卷打开 DeleteOnClose 临时文件，预分配至余 96 MiB，显式 Copy 256 MiB。处理 99,614,720 B 后 Windows 返回 112，CLI 退出 1，DISK_FULL、failed=1、成功字节 0、无目标、清理成功。关闭预留句柄后重试成功。可用空间计数延迟恢复，未按该读数提前拒绝复制。 |
| 重挂后校验 | 256 MiB 源和重试副本在重挂前后 SHA-256 均为 5C5985428191F98876BA8874ECB0836D56BD5A127EFCE0D3A286DAC3ED0FDEC8。 |

## 外部工具路径兼容性

在新卷入口内创建独立临时 Git 仓库和两个 detached Worktree。将主仓下的 65,536 B 夹具克隆到独立基线，再分别克隆到两个 Worktree，三次均共享 65,536 B。改写 A 后，源、基线和 B 逐字节不变，主仓受跟踪文件无修改。

两份 Worktree 分别植入 SPACE_A 和 SPACE_B。Rust 用 cargo run --offline，.NET 用 SDK 构建 net10.0 并执行 Sample.dll，前端使用现有 fixture 锁文件、Node 24.18.0、npm ci --ignore-scripts 和 Vite 6.4.1 build。两份程序输出和前端产物均包含对应标记。第一次运行 Cargo 因目录入口位于外层 Cargo Workspace 内而被拒绝，夹具加入独立 [workspace] 后通过。未修改外层工作区成员或全局工具配置。此验证只覆盖路径兼容性，不代表所有构建缓存可复用。

对 A 的真实 node_modules 用默认 Clone 克隆三次，每次 314 个文件、克隆 26,857,472 B、写入 427,014 B。扫描中位 10 ms（10–12），首项 19 ms（17–20），传输 32 ms（32–33），总耗时 46 ms（45–47）。清单容量 76,374 B，轮询进程峰值工作集最大 6,582,272 B。原始观测见[性能数据](m1-performance.csv)的 web 行，单位同首轮。

## 收尾与边界

两块隔离镜像最终均由 Get-DiskImage 确认 Attached=False。第二块镜像长度 2,353,004,544 B，首块 2,789,212,160 B，均保留在被 Git 忽略的 target 下。清理默认 target 会删除镜像和登记记录。

未测试断电、真实重启、其他 Windows 版本、独立普通用户登录或强制在线换卷。权限结论限实际受限令牌。运行中换卷的证据是系统拒绝锁卷，未将内存错配测试视为真实磁盘互换。不承诺恶意同权限进程沙箱或源目录原子快照。稀疏文件继续按不支持处理，M2 及后续功能未开发。
