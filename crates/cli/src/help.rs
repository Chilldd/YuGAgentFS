use super::{dedup_cli, invalid, snapshot_cli, stats_cli, workspace_cli};
use serde_json::{Value, json};
use yugfs_core::Result;

pub(super) const ROOT: &str = "用法：yugfs <命令> [子命令] [选项]

  doctor      检查环境或探测源和目标的卷能力
  volume      管理工作卷、开机挂载和恢复
  init        初始化管理根
  workspace   创建、查询、移除和恢复工作空间
  snapshot    创建、校验和恢复快照
  clone       克隆或复制文件和目录
  dedup       分析重复文件，显式执行离线去重
  stats       查看空间占用和历史统计

  -h, --help      查看帮助，例如 yugfs workspace create --help
  -V, --version   查看版本和构建信息
      --json      输出结构化结果（stats export 使用 --format）";

const TOPICS: &[(&str, &str)] = &[
    ("doctor", "用法：yugfs doctor [源 目标]"),
    (
        "clone",
        "用法：yugfs clone <源> <目标> [--mode clone|clone-only|copy|auto] [--threads N] [--dry-run]",
    ),
    ("dedup", dedup_cli::USAGE),
    ("volume list", "用法：yugfs volume list"),
    ("volume info", "用法：yugfs volume info <卷ID>"),
    (
        "volume mount",
        "用法：yugfs volume mount <卷ID> [--home 登记目录]",
    ),
    (
        "volume create",
        "用法：yugfs volume create <宿主目录> --size <容量GB或GiB> [--auto-mount] [--sparse | --no-sparse]",
    ),
    (
        "volume recover",
        "用法：yugfs volume recover [卷ID] [--home 登记目录] [--dry-run]",
    ),
    (
        "volume compact-preflight",
        "用法：yugfs volume compact-preflight <卷ID> [--home 登记目录]",
    ),
    (
        "volume automount enable",
        "用法：yugfs volume automount enable <卷ID>",
    ),
    (
        "volume automount disable",
        "用法：yugfs volume automount disable <卷ID>",
    ),
    (
        "volume automount status",
        "用法：yugfs volume automount status <卷ID>",
    ),
    ("stats", "用法：yugfs stats [--repo 路径] [--all] [--deep]"),
    ("init", workspace_cli::USAGE_INIT),
    ("workspace create", workspace_cli::USAGE_CREATE),
    ("workspace derive", workspace_cli::USAGE_DERIVE),
    ("workspace apply", workspace_cli::USAGE_APPLY),
    ("workspace settle", workspace_cli::USAGE_SETTLE),
    ("workspace stats", workspace_cli::USAGE_STATS),
    ("workspace list", workspace_cli::USAGE_LIST),
    ("workspace info", workspace_cli::USAGE_INFO),
    ("workspace remove", workspace_cli::USAGE_REMOVE),
    ("workspace recover", workspace_cli::USAGE_RECOVER),
    ("workspace prune-git", workspace_cli::USAGE_PRUNE_GIT),
    (
        "workspace lease acquire",
        workspace_cli::USAGE_LEASE_ACQUIRE,
    ),
    (
        "workspace lease release",
        workspace_cli::USAGE_LEASE_RELEASE,
    ),
    ("workspace lease list", workspace_cli::USAGE_LEASE_LIST),
    ("snapshot create", snapshot_cli::USAGE_CREATE),
    ("snapshot list", snapshot_cli::USAGE_LIST),
    ("snapshot info", snapshot_cli::USAGE_INFO),
    ("snapshot restore", snapshot_cli::USAGE_RESTORE),
    ("snapshot remove", snapshot_cli::USAGE_REMOVE),
    ("snapshot prune", snapshot_cli::USAGE_PRUNE),
    ("snapshot recover", snapshot_cli::USAGE_RECOVER),
    ("stats summary", stats_cli::USAGE_SUMMARY),
    ("stats dedup", stats_cli::USAGE_DEDUP),
    ("stats history", stats_cli::USAGE_HISTORY),
    ("stats versions", stats_cli::USAGE_VERSIONS),
    ("stats compare", stats_cli::USAGE_COMPARE),
    ("stats capacity", stats_cli::USAGE_CAPACITY),
    ("stats sample", stats_cli::USAGE_SAMPLE),
    ("stats export", stats_cli::USAGE_EXPORT),
    ("stats status", stats_cli::USAGE_STATUS),
    ("stats prune", stats_cli::USAGE_PRUNE),
];

// 帮助优先于操作分派，尤其不能触发删除、挂载或流式导出。
pub(super) fn render(args: &[String]) -> Result<Value> {
    let mut words = args
        .iter()
        .map(String::as_str)
        .take_while(|s| !s.starts_with('-'));
    let Some(first) = words.next() else {
        return Ok(json!({"topic": "", "usage": ROOT}));
    };
    let mut topic = first.to_owned();
    loop {
        let prefix = format!("{topic} ");
        let mut children = Vec::new();
        for (name, _) in TOPICS {
            if let Some(rest) = name.strip_prefix(&prefix) {
                let child = rest.split_once(' ').map_or(rest, |(head, _)| head);
                if !children.contains(&child) {
                    children.push(child);
                }
            }
        }
        let usage = TOPICS
            .iter()
            .find_map(|&(name, usage)| (name == topic).then_some(usage));
        if children.is_empty() {
            let mut usage = usage.ok_or_else(invalid)?.to_owned();
            if topic != "stats export" {
                usage.push_str("\n\n--json 输出结构化结果。");
            }
            return Ok(json!({"topic":topic, "usage":usage}));
        }
        if let Some(sub) = words.next() {
            topic = prefix + sub;
            continue;
        }
        let base = usage.map(|s| format!("{s}\n")).unwrap_or_default();
        let usage = format!(
            "{base}用法：yugfs {topic} <子命令> [选项]\n\n{}\n\n使用 yugfs {topic} <子命令> --help 查看参数。",
            children.join("  ")
        );
        return Ok(json!({"topic":topic, "usage":usage}));
    }
}
