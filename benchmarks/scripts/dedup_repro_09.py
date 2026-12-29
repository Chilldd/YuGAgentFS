#!/usr/bin/env python3
"""方案 B 真实执行样本（09_scheme_b_real_exec.json）的隔离复现入口。

基线仓库仅保留 09 结果 JSON 与通用实验程序，未提交当时的独立生成脚本；本入口按
文档描述和现有 dedup_lab analyze 参数重建官方 Cargo 1.97.0 三工作空间负载，
并在全新唯一目录中保存新批次结果，绝不覆盖已有实验目录或原始 JSON。

环境：Windows 11 10.0.22631，ReFS 3.10 4 KiB 簇（卷 GUID 10b9196b-7de6-4229-90a7-20964d78bb40），官方 Cargo 1.97.0-x86_64-pc-windows-msvc，
  dedup_lab release 可执行文件，CLI debug 版本 c209ec66e778（原 09 记录），Python 3.14。

复现工作负载：
  run_<64k|16k>/ws1：从当前 YuGAgentFS 源码复制干净仓（仅 Cargo.toml/Cargo.lock/crates，
                    不含 target 与 benchmarks），修改 fault.rs 标记并离线 cargo build。
  ws2：通过 dedup_lab clone-tree 从 ws1 做同卷 COW 克隆（clone-tree 目标目录会自动创建，
       因此不能预先创建空 ws2）；修改 main.rs 并增量构建；删除 ws2 自身
       target/debug/incremental 后再构建。
  ws3：独立干净复制，修改 stats_cli.rs 后离线全量构建，再做无修改空跑构建。
  dedup_lab analyze --blocks <block> --execute-b <block> --no-cdc --cdc-cutoff 8192 ws1 ws2 ws3
  （clone-tree 参数为 <src> <dst>，目标 ws2 由工具自身创建，禁止预先 mkdir；复制源码时忽略 target）
  （64 KiB 分支 block=65536，16 KiB 分支 block=16384；不执行方案 A；记录去重前后快照、
    extent 分布、方案 A 只读估算、方案 B 的 planned/cloned/ioctl 指标及 wall_ms）。
  去重前后分别对 ws3 做官方 Cargo 空跑构建，之后改 main.rs 追加标记做一次增量构建，
  读取 ws3/target/debug/yugfs.exe --version。

安全约束：调用方提供的 sandbox 父目录必须已存在（例如 D:/YuG-Workspaces-Sparse/yugfs.volume/_dedup_exp_sandbox），
脚本只在其下创建全新 uuid 子目录；若目标子目录已存在立即失败，不删除任何既有目录。
本脚本需显式 --execute 才会构建与写入；默认为计划输出。
"""
from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import subprocess
import sys
import time
import uuid
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_SANDBOX_PARENT = Path(r"D:\YuG-Workspaces-Sparse\yugfs.volume\_dedup_exp_sandbox")
DEFAULT_LAB = REPO_ROOT / "benchmarks" / "dedup_lab" / "target" / "release" / "yugfs-dedup-lab.exe"
OFFICIAL_RUST_BIN = Path.home() / ".rustup" / "toolchains" / "1.97.0-x86_64-pc-windows-msvc" / "bin"
OFFICIAL_CARGO = OFFICIAL_RUST_BIN / "cargo.exe"


def run_cmd(cmd: list[str], cwd: Path | None = None, env: dict[str, str] | None = None, timeout: int = 1800):
    merged = os.environ.copy()
    if env:
        merged.update(env)
    t0 = time.perf_counter()
    proc = subprocess.run(
        cmd, cwd=str(cwd) if cwd else None, env=merged, capture_output=True,
        text=True, encoding="utf-8", errors="replace", timeout=timeout,
    )
    ms = round((time.perf_counter() - t0) * 1000, 1)
    if proc.returncode != 0:
        raise RuntimeError(f"command failed rc={proc.returncode} ({ms} ms): {cmd}\nSTDOUT:\n{proc.stdout[-2000:]}\nSTDERR:\n{proc.stderr[-2000:]}")
    return proc, ms


def copy_repo(dst: Path) -> None:
    if dst.exists():
        raise FileExistsError(f"拒绝覆盖已有目录: {dst}")
    dst.mkdir(parents=True)
    for item in ["Cargo.toml", "Cargo.lock", "crates"]:
        src = REPO_ROOT / item
        target = dst / item
        if src.is_dir():
            shutil.copytree(src, target, ignore=shutil.ignore_patterns("target"))
        else:
            shutil.copy2(src, target)


def fresh_run_root(parent: Path) -> Path:
    if not parent.is_dir():
        raise FileNotFoundError(f"沙盒父目录不存在（不会自动创建）: {parent}")
    root = parent / f"exp_scheme_b_real_exec_repro_{uuid.uuid4().hex[:12]}"
    root.mkdir(exist_ok=False)
    return root


def analyze(lab: Path, roots: list[Path], block: int) -> tuple[dict, float]:
    cmd = [str(lab), "analyze", "--blocks", str(block), "--execute-b", str(block), "--no-cdc", "--cdc-cutoff", "8192", *[str(r) for r in roots]]
    proc, ms = run_cmd(cmd, cwd=REPO_ROOT)
    report = json.loads(proc.stdout)
    report["wall_ms"] = ms
    return report, ms


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--execute", action="store_true", help="实际执行构建和方案 B 去重（默认仅打印计划）")
    ap.add_argument("--block", type=int, choices=[65536, 16384], default=65536, help="固定块字节数")
    ap.add_argument("--sandbox-parent", type=Path, default=DEFAULT_SANDBOX_PARENT, help="已存在的隔离实验父目录（只创建唯一子目录）")
    ap.add_argument("--lab-bin", type=Path, default=DEFAULT_LAB, help="dedup_lab release 可执行文件")
    ap.add_argument("--cargo", type=Path, default=OFFICIAL_CARGO, help="官方 Rust 1.97.0 Cargo")
    ap.add_argument("--output", type=Path, default=None, help="新批次 JSON（必须位于新建运行目录内；默认运行目录/report.json）")
    args = ap.parse_args(argv)

    plan = {
        "execute": args.execute,
        "block": args.block,
        "sandbox_parent": str(args.sandbox_parent),
        "lab_bin": str(args.lab_bin),
        "cargo": str(args.cargo),
        "env": {"os": platform.platform(), "python": sys.version.split()[0], "cargo": str(args.cargo)},
        "steps": ["fresh_run_dir", "copy ws1 + official cargo build", "clone-tree ws1 -> ws2 + edit/build + recache", "independent ws3 + edit/build + noop", "ws3 noop build before", "dedup_lab analyze execute-b", "ws3 noop/inc build after", "record json"],
    }
    if not args.execute:
        print(json.dumps(plan, ensure_ascii=False, indent=2))
        return 0
    if not args.lab_bin.is_file():
        raise FileNotFoundError(f"缺少 dedup_lab 可执行文件: {args.lab_bin}")
    if not args.cargo.is_file():
        raise FileNotFoundError(f"缺少官方 Cargo: {args.cargo}")
    root = fresh_run_root(args.sandbox_parent)
    tag = "64k" if args.block == 65536 else "16k"
    run_dir = root / f"run_{tag}"
    run_dir.mkdir()
    output = args.output or (root / f"09_repro_{tag}.json")
    output_resolved = output.resolve()
    if root.resolve() not in output_resolved.parents:
        raise ValueError(f"输出必须位于本次新建运行目录内，拒绝写入已有资产: {output}")
    env_cargo = {"PATH": f"{args.cargo.parent};{os.environ.get('PATH', '')}", "RUSTC": str(args.cargo.parent / "rustc.exe")}
    lab = args.lab_bin.resolve()
    ws1, ws2, ws3 = [run_dir / n for n in ("ws1", "ws2", "ws3")]
    try:
        copy_repo(ws1)
        env1 = {**env_cargo, "CARGO_TARGET_DIR": str(ws1 / "target")}
        run_cmd([str(args.cargo), "build", "--offline"], cwd=ws1, env=env1)
        # COW ws2 from ws1 (clone-tree keeps Cargo hardlink layout as independent COW files).
        # clone-tree 内部会创建 dst 目录，调用前不能 pre-create 空 ws2；否则克隆会与
        # 本轮新建的 ws2 目录冲突并覆盖已有目录。
        run_cmd([str(lab), "clone-tree", str(ws1), str(ws2)], cwd=REPO_ROOT)
        env2 = {**env_cargo, "CARGO_TARGET_DIR": str(ws2 / "target")}
        f1 = ws1 / "crates" / "core" / "src" / "fault.rs"
        f1.write_text(f1.read_text(encoding="utf-8") + "\n#[allow(dead_code)]\npub fn exp_agent_ws1_marker() -> u32 { 101 }\n", encoding="utf-8")
        run_cmd([str(args.cargo), "build", "--offline"], cwd=ws1, env=env1)
        f2 = ws2 / "crates" / "cli" / "src" / "main.rs"
        f2.write_text(f2.read_text(encoding="utf-8") + "\n#[allow(dead_code)]\nfn exp_agent_ws2_marker() -> u32 { 202 }\n", encoding="utf-8")
        run_cmd([str(args.cargo), "build", "--offline"], cwd=ws2, env=env2)
        inc_dir = ws2 / "target" / "debug" / "incremental"
        if inc_dir.exists():
            shutil.rmtree(inc_dir)
        run_cmd([str(args.cargo), "build", "--offline"], cwd=ws2, env=env2)
        copy_repo(ws3)
        env3 = {**env_cargo, "CARGO_TARGET_DIR": str(ws3 / "target")}
        f3 = ws3 / "crates" / "cli" / "src" / "stats_cli.rs"
        f3.write_text(f3.read_text(encoding="utf-8") + "\n#[allow(dead_code)]\nfn exp_agent_ws3_marker() -> u32 { 303 }\n", encoding="utf-8")
        run_cmd([str(args.cargo), "build", "--offline"], cwd=ws3, env=env3)
        _, noop_before_ms = run_cmd([str(args.cargo), "build", "--offline"], cwd=ws3, env=env3)
        report, wall_ms = analyze(lab, [ws1, ws2, ws3], args.block)
        post_version_proc, _ = run_cmd([str(ws3 / "target" / "debug" / "yugfs.exe"), "--version"], cwd=ws3)
        _, noop_after_ms = run_cmd([str(args.cargo), "build", "--offline"], cwd=ws3, env=env3)
        f3.write_text(f3.read_text(encoding="utf-8") + "\n#[allow(dead_code)]\nfn exp_agent_ws3_post_dedup() -> u32 { 304 }\n", encoding="utf-8")
        _, inc_after_ms = run_cmd([str(args.cargo), "build", "--offline"], cwd=ws3, env=env3)
        sample = {
            "block_size": args.block,
            "noop_before_ms": noop_before_ms,
            "noop_after_ms": noop_after_ms,
            "inc_after_ms": inc_after_ms,
            "post_dedup_exe_version": post_version_proc.stdout.strip(),
            "analysis": report,
            "wall_ms": wall_ms,
            "repro_environment": {
                "os": platform.platform(),
                "python": sys.version.split()[0],
                "cargo": str(args.cargo),
                "lab_bin": str(lab),
                "command": f"dedup_lab analyze --blocks {args.block} --execute-b {args.block} --no-cdc --cdc-cutoff 8192 ws1 ws2 ws3",
                "fresh_root": str(root),
            },
        }
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(json.dumps({tag: sample}, ensure_ascii=False, indent=2), encoding="utf-8")
        print(json.dumps({"saved": str(output), "fresh_root": str(root), "block_size": args.block}, ensure_ascii=False, indent=2))
        return 0
    except Exception:
        print(f"复现失败，现场保留在全新目录以便排查: {root}", file=sys.stderr)
        raise


if __name__ == "__main__":
    sys.exit(main())
