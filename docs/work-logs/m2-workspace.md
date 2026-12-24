# M2 工作空间首轮验证 · 2026-12-25

Windows 本地 Release 构建，复用已授权的第二块 52 GiB 动态镜像。由 volume info 核对虚拟磁盘身份，volume mount 恢复原入口。没有创建或格式化卷。测试仓库用独立目录和本地提交身份，不推送。产品仓库未提交。

## 验证结果

- cargo fmt --all -- --check、cargo clippy --workspace --all-targets --locked -- -D warnings、cargo build --release --locked 通过。cargo test --workspace --release --locked 常规 16 项通过。全平台离线元数据解析缺少 r-efi 7.2.0，Windows 目标解析和构建通过。
- [真实 Git 与 ReFS 测试](../../crates/cli/tests/workspace.rs)使用 cargo test --release --test workspace real_workspace -- --ignored。传入独立 YUGFS_HOME、YUGFS_TEST_ID 和 YUGFS_DETACH_VIRTUAL_ID，确认登记、虚拟磁盘、入口卷和临时仓库根后才提交夹具。该用例会在专用镜像内留下创建记录和工作树，需单独授权。
- 验证只读预览、默认初始化、独立登记目录下的自定义初始化及重复执行、拒绝换根、关联 Worktree 同一项目身份、detached HEAD、新分支、已有分支、占用拒绝、显式中文路径和未提交源码隔离。验证目标提交切换前后发现的项目不同，覆盖 Cargo、NSH、npm、pnpm、Yarn、.NET。使用小型声明和缓存夹具，未对这些工具链逐一验证实际增量编译命中。
- 可信配置选中 Cargo 任务，8193 B 文件实际块克隆 8192 B，排除 .cargo-lock，改写副本不改变源。纯小 npm 树验证 Auto 放弃继承和显式授权的 CachedCopy。敏感文件、跨提交来源、目标树受控冲突和跨卷目标被拒绝，检查拒绝前后 Git 登记。
- 首轮发现显式路径检查越过挂载入口误命中宿主 Git 仓库，已改成按卷和祖先句柄检查。测试曾把夹具新提交造成的 HEAD 变化计入冲突比较，现分开断言。隔离登记副本须位于挂载入口外，避免读取入口时循环依赖。
- M1 的真实混合目录、跨卷、忙卷与父目录固定、重挂测试通过。未重复写入 1 GiB 分段夹具。最终通过 YUGFS_LEAVE_DETACHED=1 的重挂测试安全卸载，volume info 返回 mounted=false，Get-DiskImage 返回 Attached=False。

## 适用边界

正式 Workspace 接口仍要求可信仓库、可信本机 Git 配置和稳定来源。模式与摘要校验不证明来源曾经构建成功，不能替代构建工具对产物的检查。只做本地 Git 操作，不自动初始化子模块。Git 检出过程仍受本地过滤器影响。工作树创建失败时保留现场，不强删工作树、分支或其他数据。登记信息用于标识创建对象，未实现 M3 基线、租约、恢复或删除。

## 2026-12-25 修复后复验

沿用第二块 52 GiB 动态测试镜像和独立登记目录。挂载前核对镜像路径、虚拟磁盘 ID 和分离状态，挂载后核对 ReFS 卷标识和唯一入口。所有 Git 写入都在本轮新建的镜像内临时仓库。保留隔离现场，未创建或格式化镜像，未提交产品仓库。

### 结果

- 使用本机官方 stable MSVC Cargo、rustc、Clippy 1.96.0，仅调整验证进程的 PATH。默认 Cargo 1.102 与 rustc 1.96 混用会产生未知 lint 警告。最终 fmt 检查、Release Clippy 全目标检查（-D warnings）、Release 构建和工作区常规测试通过，21 项通过，6 项需单独授权的测试默认忽略。构建与测试使用 --offline --locked。
- 单独运行其中 5 项，real_workspace、refs_tree、refs_cross_volume、busy_volume_and_pinned_parent、volume::tests::remount 全部通过。未重跑写入约 1 GiB 的 refs_segments。
- 新增管理根嵌入已有工作树拒绝、四进程首次初始化、登记发布冲突保留原记录并清理空根、Windows 文件目录冲突、任务入口与 NSH 范围测试。并发测试在镜像内创建新管理根，登记发布冲突用临时目录测试。对未登记的已存在根仍拒绝接管，未模拟断电。
- 在 npm 夹具中加入两份各 8192 B 的运行时缓存，排除后仍仅复制 3 B，Auto 无授权时回退 Standard。继承后提示人工核实，缺锁、声明冲突和未知包管理器不生成空命令。
- 第一份 Cargo 缓存发布后，在第二份 npm 缓存校验阶段取消。已创建的 Git 工作树与第一份缓存保留，第二份未发布，状态和磁盘一致。另向独立 CLI 进程组发送 Ctrl+Break，收到 128 文件进度后触发，退出码 130，transfer 阶段取消，清理已执行，无残留。未单独模拟键盘 Ctrl+C。
- 复验发现夹具与宿主 Git 换行设置不同造成状态断言误报，已在临时仓库固定 core.autocrlf=false。换根拒绝先比较登记路径，避免误报目标不存在。
- 本地 clean 过滤器原本可在预览期间写出标记。修复后同一夹具未更新标记，自动化用例也验证预览不写标记、正式检出仍触发 smudge 并通过原生状态校验。未测试联网 LFS。预检按原始内容保守判断，忽略子模块内部工作目录修改。
- 实际离线构建无依赖 Cargo 库，默认产物中两个 .rlib 名称指向同一文件。产品按多硬链接策略拒绝，拒绝前后 Worktree 登记相同。仅在测试夹具内把这两个名称分别转为普通文件后，无单文件达到整簇，Lightweight 拒绝。显式 CachedCopy 复制 12508 B，目标 cargo build --offline 成功且发生重新编译。没有证明原生多硬链接树可继承或增量编译命中。npm 与 NSH 未执行真实安装和构建。
- 缓存签名改为排序固定长度的逐项摘要，未做大规模内存峰值测量。未改变多硬链接、未知重解析点和敏感路径的拒绝策略。
- 安全分离后 volume info 返回 mounted=false，Get-DiskImage 返回 Attached=False。宿主镜像分配从 2353004544 B 增至 2386558976 B，增加 32 MiB。该差值不能折算为 SSD 物理写入量。

## 后续处理清单

### 已确认的兼容性限制

- [ ] Cargo 原生 target 中的多硬链接会触发 UNSUPPORTED_FILE。当前可用 Standard 重新构建。后续先区分缓存树内外的链接，验证工作空间改写不会影响来源、其他工作空间或树外文件，再评估支持范围。单独核对增量编译是否命中。

### 待补验证

- [ ] 用真实 npm 与 NSH 项目验证依赖可用性、构建结果和缓存隔离。
- [ ] 用大文件数依赖树测量预览和执行时的峰值内存。
- [ ] 用隔离的 Git LFS 夹具核对预览与检出的过滤器行为及网络访问。
- [ ] 补测键盘 Ctrl+C 和初始化意外中断，核对取消结果、登记完整性与残留对象归属。
