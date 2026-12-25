# `.yug-workspace.toml` 配置规范与运维边界

## 1. `.yug-workspace.toml` 完整示例与生效规则

引擎从**目标提交的 Git Blob**（即 `git show <commit>:.yug-workspace.toml`）读取项目配置，未提交的本地磁盘配置不会生效，且**必须显式传入 `--trust-config` 才启用**。配置只声明数据，不授予命令执行权限。

> 启用 `--trust-config` 前，先解析目标提交并用 `git show <commit>:.yug-workspace.toml` 审阅实际将被加载的版本，切勿只看当前工作目录的磁盘文件。

```toml
version = 1

[workspace]
profiles = ["rust", "nodejs", "dotnet"]
tasks = ["rust-custom", "web"]

[storage]
mode = "auto"                # 配置建议（当前不直接驱动 CLI 的 --mode 选择）
fallback = ["standard"]      # 配置建议
allow_data_copy = false      # 为 false 时会收紧 CLI 的 --allow-copy 授权

[baseline]
selection = "explicit"
version = "release-v1"

[exclude]
paths = ["**/logs/**", "**/.vite/**"]

[[task]]
id = "rust-custom"
root = "."
command = ["cargo", "build", "--release", "--target-dir", "custom-target"]
inherit = ["custom-target"]
required = true
exclude = ["**/tmp/**"]
compatibility = ["platform", "lock_graph", "flags"]
activity = ["managed_writer", "cargo_profile_lock"]

[[task]]
id = "web"
root = "frontend"
command = ["pnpm", "install"]
inherit = ["node_modules"]
required = false
```

### 生效与优先级细则

1. **任务与选项生效规则**：
   - 显式 `--task` **替换**配置中的 `[workspace].tasks` 默认集合（不合并）。
   - `storage.mode` 与 `storage.fallback` 当前作为配置建议解析，实际模式仍由 CLI `--mode` 决定。
   - `storage.allow_data_copy = false` 会**收紧**复制授权（即使 CLI 传 `--allow-copy` 也无法放宽）；配置不能放宽用户禁止复制的约束。
   - 排除规则（全局 `[exclude].paths` 与任务级 `exclude`）取并集。
2. **永远硬拒绝（配置不可覆盖）**：`.git`、`.env`、`.env.*`、密钥/凭据路径、盘符/UNC/设备路径/`..`/ADS、配置本身为链接、与目标 Git 受控文件冲突的路径、跨卷路径。
3. **支持匹配的 `[[task]].command` 白名单**：
   - Rust：`cargo build`、`cargo build --release`，以及带有效 `--target-dir` 的 `cargo` 构建命令
   - NSH：`node scripts/nsh.mjs build`
   - Node：`npm ci` / `npm run build`、`pnpm install` / `pnpm run build`、`yarn install` / `yarn build`
   - .NET：`dotnet build` / `dotnet restore`（支持附带与项目识别证据匹配的具体 `.csproj`/`.sln`/`.slnx` 文件名）
   - Java：`mvn compile` / `mvn package`、`gradle build`
   - C/C++：`cmake -B <相对目录>`、`cmake --build <相对目录>`、`cmake --build <相对目录> --config <配置名>`
   - Go：`go build`、`go build <安全包模式>`
4. **多硬链接边界**：仅受控的 Cargo 构建目录（含 `--target-dir`）与 NSH `target` 自动验证树内闭环多硬链接并按 CoW 拆分为独立单链接副本；树外硬链接、其他缓存及独立 `yugfs clone` 保持严格拒绝。
5. **pnpm 显式继承**：默认建议原生 `pnpm install`；仅在受信配置显式声明 `inherit = ["node_modules"]`（且满足锁文件条件）时启用受控内部及跨子包目录 Junction 重建，并自动修正 `.modules.yaml`（`virtualStoreDir`）与 `.pnpm-workspace-state-v1.json`（`projects`）路径，校验零源路径残留。

---

## 2. 受管卷运维与空间管理边界

### 权限分工与建卷限制
- **需要管理员权限（不支持 `--dry-run`）**：`yugfs volume create`（可选 `--auto-mount`）、`yugfs volume mount` 与 `yugfs volume automount enable/disable`。
  - `volume create` 要求容量至少 **50 GiB** 且按 512 B 扇区对齐，宿主目录必须位于可用空间至少 **1 GiB** 的 NTFS 卷，且入口目录为空、尚无 `storage.vhdx`。
- **普通用户可用**：受管卷挂载后，全部 `doctor`、`volume list/info`、`volume automount status`、`clone`、`init`、`workspace *`、`baseline *` 命令均可正常运行。

### Windows 重启后恢复与开机自动挂载
- 动态 VHDX 重启后默认处于未挂载状态，此时 `yugfs` 会通过卷身份核验自动拦截写入，不会回写宿主目录。
- **推荐开启开机自动挂载**：管理员在建卷时加 `--auto-mount`，或对已有卷执行 `yugfs volume automount enable <volume-id>`，原生注册 Windows Task Scheduler 任务 `\YuG-Agents-FS\Mount-<volume-id>`（`SYSTEM` 最高权限、开机自动调用 `yugfs.exe volume mount <id> --home <登记目录>`）。若移动了 `yugfs.exe`，`doctor` 会告警提示重跑 `enable` 更新路径。
- **手动恢复**：提示用户在管理员终端先用 `yugfs volume list --json` 核对卷 ID，再运行 `yugfs volume mount <volume-id>`（仅核验身份并重挂，绝不重新格式化）。

### 动态 VHDX 空间膨胀与压缩
- 删除工作空间或旧基线后，ReFS 卷内空间立即可复用，但宿主 NTFS 上的 `storage.vhdx` 长度不会自动缩小。
- 当 `doctor` 提示宿主剩余空间不足或 VHDX 膨胀时，提示用户按安全顺序手动操作：
  1. 用 `yugfs workspace remove` / `yugfs baseline prune` 清理卷内无用数据；
  2. 关闭所有占用该卷的终端、IDE、构建进程与 Agent；
  3. 管理员 PowerShell 确认安全卸载镜像后执行 `Optimize-VHD -Path <storage.vhdx> -Mode Full`；
  4. 管理员运行 `yugfs volume mount <volume-id>` 恢复挂载。
- **严禁**在挂载状态下压缩、移动或直接删除 `storage.vhdx`，严禁在有进程占用时强制分离镜像。
