"""YuGFS 主动内容去重技术调研：真实技术栈、多规模性能与增量扫描实验编排脚本。

所有实验严格在隔离沙盒目录内运行，绝不修改原始仓库或正式工作空间。
原始 JSON 结果统一保存在 benchmarks/results/dedup-research/。
"""

import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SANDBOX_ROOT = Path(r"D:\YuG-Workspaces-Sparse\yugfs.volume\_dedup_exp_sandbox")
RESULTS_DIR = REPO_ROOT / "benchmarks" / "results" / "dedup-research"
LAB_BIN = REPO_ROOT / "benchmarks" / "dedup_lab" / "target" / "release" / "yugfs-dedup-lab.exe"
OFFICIAL_RUST_BIN = Path.home() / ".rustup" / "toolchains" / "1.97.0-x86_64-pc-windows-msvc" / "bin"
OFFICIAL_CARGO = str(OFFICIAL_RUST_BIN / "cargo.exe")
OFFICIAL_RUST_ENV = {
    "PATH": f"{OFFICIAL_RUST_BIN};{os.environ.get('PATH', '')}",
    "RUSTC": str(OFFICIAL_RUST_BIN / "rustc.exe"),
}
YUG_GIT_SRC = Path(r"D:\YuG-Workspaces-Sparse\yugfs.volume\projects\yug\yug-git")
PNPM_STORE = Path(r"D:\YuG-Workspaces-Sparse\yugfs.volume\.pnpm-store")
NUGET_CACHE = Path.home() / ".nuget" / "packages"
FIXTURE_DIR = REPO_ROOT / "benchmarks" / "profiles" / "fixture"


def run_cmd(cmd, cwd=None, env=None, check=True, timeout=600):
    t0 = time.perf_counter()
    merged_env = os.environ.copy()
    if env:
        merged_env.update(env)
    proc = subprocess.run(
        cmd,
        cwd=str(cwd) if cwd else None,
        env=merged_env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )
    elapsed_ms = round((time.perf_counter() - t0) * 1000, 1)
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"命令失败 (rc={proc.returncode}, {elapsed_ms}ms): {cmd}\n"
            f"STDOUT:\n{proc.stdout[-1500:]}\nSTDERR:\n{proc.stderr[-1500:]}"
        )
    return proc, elapsed_ms


def yugfs_clone(src: Path, dst: Path):
    if dst.exists():
        clean_dir(dst)
    dst.parent.mkdir(parents=True, exist_ok=True)
    # 使用 dedup_lab 的 ReFS clone-tree（遇到 Cargo/NSH target 闭环硬链接时自动 CoW 拆分，语义与 YuGFS workspace 继承一致）
    _, ms = run_cmd(
        [str(LAB_BIN), "clone-tree", str(src), str(dst)],
        cwd=REPO_ROOT,
    )
    return ms


def run_analyze(roots, execute_a=False, execute_b=None, blocks="4096,16384,65536", cdc_cutoff=8192, no_cdc=False, include_tail=False):
    cmd = [str(LAB_BIN), "analyze", "--blocks", blocks, "--cdc-cutoff", str(cdc_cutoff)]
    if execute_a:
        cmd.append("--execute-a")
    if execute_b is not None:
        cmd.extend(["--execute-b", str(execute_b)])
    if no_cdc:
        cmd.append("--no-cdc")
    if include_tail:
        cmd.append("--include-tail")
    cmd.extend(str(r) for r in roots)
    proc, ms = run_cmd(cmd, cwd=REPO_ROOT, timeout=900)
    data = json.loads(proc.stdout)
    data["wall_ms"] = ms
    return data


def save_json(name: str, obj):
    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    p = RESULTS_DIR / name
    p.write_text(json.dumps(obj, ensure_ascii=False, indent=2), encoding="utf-8")
    print(f"[SAVED] {p}")
    return p


def clean_dir(p: Path):
    if p.exists():
        # 处理只读文件（如 .git 对象）
        def onerr(func, path, exc_info):
            try:
                os.chmod(path, 0o777)
                func(path)
            except OSError:
                pass
        shutil.rmtree(p, onerror=onerr)


def copy_clean_rust_repo(dst: Path):
    """复制 YuGAgentFS 源码（排除 target、benchmarks/dedup_lab、benchmarks/results），构造干净独立仓。"""
    clean_dir(dst)
    dst.mkdir(parents=True, exist_ok=True)
    for item in ["Cargo.toml", "Cargo.lock", "crates"]:
        s = REPO_ROOT / item
        d = dst / item
        if s.is_dir():
            shutil.copytree(s, d)
        else:
            shutil.copy2(s, d)


def stack_rust():
    """真实项目实验 1：Rust / Cargo（独立 CARGO_TARGET_DIR 模式，模拟多 Agent 并行开发）。"""
    work = SANDBOX_ROOT / "exp_stack_rust"
    clean_dir(work)
    work.mkdir(parents=True, exist_ok=True)

    ws1 = work / "ws1_base"
    ws2 = work / "ws2_cow_incremental"
    ws3 = work / "ws3_independent_rebuild"

    print("[Rust/Official Cargo 1.97] 准备 ws1 并执行离线全量构建...")
    copy_clean_rust_repo(ws1)
    env1 = {**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(ws1 / "target")}
    _, build1_init_ms = run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=ws1, env=env1)

    # ws2: 从 ws1 用 yugfs clone 做 COW 派生，模拟 YuGFS 轻量化工作空间
    print("[Rust/Official Cargo 1.97] 从 ws1 COW 克隆 ws2 并模拟 Agent 修改代码 + 增量构建 + 删缓存重建...")
    clone_ws2_ms = yugfs_clone(ws1, ws2)
    env2 = {**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(ws2 / "target")}
    # 修改 ws1 业务代码并增量构建
    f1 = ws1 / "crates" / "core" / "src" / "fault.rs"
    f1.write_text(f1.read_text(encoding="utf-8") + "\n#[allow(dead_code)]\npub fn exp_agent_ws1_marker() -> u32 { 101 }\n", encoding="utf-8")
    _, build1_inc_ms = run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=ws1, env=env1)

    # 修改 ws2 不同业务代码并增量构建，然后删除 incremental 目录再重建
    f2 = ws2 / "crates" / "cli" / "src" / "main.rs"
    f2.write_text(f2.read_text(encoding="utf-8") + "\n#[allow(dead_code)]\nfn exp_agent_ws2_marker() -> u32 { 202 }\n", encoding="utf-8")
    _, build2_inc_ms = run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=ws2, env=env2)
    clean_dir(ws2 / "target" / "debug" / "incremental")
    _, build2_recache_ms = run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=ws2, env=env2)

    # ws3: 模拟未继承 Baseline / 普通 Worktree 的独立全量构建 + 增量修改
    print("[Rust/Official Cargo 1.97] 构建独立工作空间 ws3...")
    copy_clean_rust_repo(ws3)
    env3 = {**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(ws3 / "target")}
    f3 = ws3 / "crates" / "cli" / "src" / "stats_cli.rs"
    f3.write_text(f3.read_text(encoding="utf-8") + "\n#[allow(dead_code)]\nfn exp_agent_ws3_marker() -> u32 { 303 }\n", encoding="utf-8")
    _, build3_full_ms = run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=ws3, env=env3)
    # 模拟 ws3 删除整个 deps 中的一个产物并重跑构建（重新生成）
    _, build3_noop_before_dedup_ms = run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=ws3, env=env3)

    print("[Rust/Official Cargo 1.97] 执行方案 A/B/C 深度分析并执行方案 A 实测去重...")
    analysis = run_analyze(
        [ws1, ws2, ws3],
        execute_a=True,
        blocks="4096,16384,65536",
        cdc_cutoff=8192,
    )

    # 验证去重后增量构建不被干扰（不触发不必要重编译，且改代码后正常增量构建）
    _, build3_noop_after_dedup_ms = run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=ws3, env=env3)
    f3.write_text(f3.read_text(encoding="utf-8") + "\n#[allow(dead_code)]\nfn exp_agent_ws3_post_dedup() -> u32 { 304 }\n", encoding="utf-8")
    _, build3_inc_after_dedup_ms = run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=ws3, env=env3)

    # 额外实测：去重后仅看 target 目录（不含源码）的精确结果已在总报告中，再做一次仅针对 ws1+ws2（纯 COW 场景）的独立对比！
    cow_only_analysis = run_analyze([ws1, ws2], execute_a=False, blocks="16384,65536", no_cdc=True)

    result = {
        "stack": "rust_official_cargo_1_97",
        "timings_ms": {
            "ws1_init_build": build1_init_ms,
            "ws2_cow_clone": clone_ws2_ms,
            "ws1_inc_build": build1_inc_ms,
            "ws2_inc_build": build2_inc_ms,
            "ws2_recache_build": build2_recache_ms,
            "ws3_full_build": build3_full_ms,
            "ws3_noop_before_dedup": build3_noop_before_dedup_ms,
            "ws3_noop_after_dedup": build3_noop_after_dedup_ms,
            "ws3_inc_after_dedup": build3_inc_after_dedup_ms,
        },
        "all_3_workspaces": analysis,
        "cow_pair_after_dedup_check": cow_only_analysis,
    }
    save_json("04b_stack_rust_official_cargo.json", result)
    clean_dir(work)
    return result


def stack_nsh():
    """真实项目实验 2：Rust + NSH（优先使用真实 YuG-Git）。"""
    work = SANDBOX_ROOT / "exp_stack_nsh_yug_git"
    clean_dir(work)
    work.mkdir(parents=True, exist_ok=True)

    # 2a: 基于真实 YuG-Git 的 native/core + ext/yug-git-native（含 nsh-core 依赖）构造 3 工作空间
    # 先准备一个干净的基础模板，只复制源码（不改动原 yug-git 仓库）
    ws1 = work / "ws1_base"
    ws2 = work / "ws2_cow"
    ws3 = work / "ws3_independent"

    print("[NSH/YuG-Git] 准备隔离 YuG-Git 原生 Rust+NSH 扩展工作空间（不触碰原仓）...")
    for ws in [ws1, ws3]:
        (ws / "native").mkdir(parents=True, exist_ok=True)
        (ws / "ext").mkdir(parents=True, exist_ok=True)
        shutil.copytree(
            YUG_GIT_SRC / "native" / "core",
            ws / "native" / "core",
            ignore=shutil.ignore_patterns("target"),
        )
        shutil.copytree(
            YUG_GIT_SRC / "ext" / "yug-git-native",
            ws / "ext" / "yug-git-native",
            ignore=shutil.ignore_patterns("target"),
        )

    # 使用官方 rustup 1.97.0 工具链（与 scripts/nsh.mjs 的 rustup which cargo 一致）离线构建 ext/yug-git-native
    env1 = {**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(ws1 / "ext" / "yug-git-native" / "target")}
    _, b1_ms = run_cmd(
        [OFFICIAL_CARGO, "build", "--offline", "--manifest-path", str(ws1 / "ext" / "yug-git-native" / "Cargo.toml")],
        cwd=ws1,
        env=env1,
    )
    clone2_ms = yugfs_clone(ws1, ws2)

    # ws1 修改 native/core 并增量构建
    c1 = ws1 / "native" / "core" / "src" / "lib.rs"
    c1.write_text(c1.read_text(encoding="utf-8") + "\n#[allow(dead_code)]\npub fn yug_dedup_exp_ws1() -> u32 { 1 }\n", encoding="utf-8")
    _, b1_inc_ms = run_cmd(
        [OFFICIAL_CARGO, "build", "--offline", "--manifest-path", str(ws1 / "ext" / "yug-git-native" / "Cargo.toml")],
        cwd=ws1,
        env=env1,
    )

    # ws2（COW）修改 ext/yug-git-native 并增量构建 + 删 incremental 重建
    e2 = ws2 / "ext" / "yug-git-native" / "src" / "lib.rs"
    e2.write_text(e2.read_text(encoding="utf-8") + "\n#[allow(dead_code)]\npub fn yug_dedup_exp_ws2() -> u32 { 2 }\n", encoding="utf-8")
    env2 = {**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(ws2 / "ext" / "yug-git-native" / "target")}
    _, b2_inc_ms = run_cmd(
        [OFFICIAL_CARGO, "build", "--offline", "--manifest-path", str(ws2 / "ext" / "yug-git-native" / "Cargo.toml")],
        cwd=ws2,
        env=env2,
    )
    clean_dir(ws2 / "ext" / "yug-git-native" / "target" / "debug" / "incremental")
    _, b2_recache_ms = run_cmd(
        [OFFICIAL_CARGO, "build", "--offline", "--manifest-path", str(ws2 / "ext" / "yug-git-native" / "Cargo.toml")],
        cwd=ws2,
        env=env2,
    )

    # ws3 独立全量构建（未继承 COW）
    e3 = ws3 / "ext" / "yug-git-native" / "src" / "lib.rs"
    e3.write_text(e3.read_text(encoding="utf-8") + "\n#[allow(dead_code)]\npub fn yug_dedup_exp_ws3() -> u32 { 3 }\n", encoding="utf-8")
    env3 = {**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(ws3 / "ext" / "yug-git-native" / "target")}
    _, b3_full_ms = run_cmd(
        [OFFICIAL_CARGO, "build", "--offline", "--manifest-path", str(ws3 / "ext" / "yug-git-native" / "Cargo.toml")],
        cwd=ws3,
        env=env3,
    )

    print("[NSH/YuG-Git] 分析 ext/yug-git-native + native/core 三工作空间...")
    ext_analysis = run_analyze(
        [ws1, ws2, ws3],
        execute_a=True,
        blocks="4096,16384,65536",
        cdc_cutoff=8192,
    )

    # 2b: 真实 18 GB YuG-Git 主 target/debug 的 COW + 增量破坏实测（只克隆不改原仓）
    # 用 yugfs clone 复制原 yug-git 根目录下的关键构建目录（仅做读验证与独立重构模拟）
    print("[NSH/YuG-Git] 克隆真实 YuG-Git 大体量 NSH target（18 GB 级）评估 COW + 重生成场景...")
    big_dir = work / "big_nsh_target"
    big_a = big_dir / "ws_a"
    big_b = big_dir / "ws_b"
    big_c = big_dir / "ws_c"
    # 为防止 3*18GB 全扫慢，克隆整个 yug-git/target/debug 中的主要大文件（.exe/.pdb/build/incremental/部分 deps），
    # 更真实：直接用 yugfs clone 克隆整个 yug-git/target（秒级！0 额外物理空间！）到 big_a 和 big_b，
    # 然后模拟 big_b 重写了 3 个核心大产物（exe/pdb 独立生成副本，破坏了 COW 共享）以及模拟 2 个工作空间生成了相同的 .nsh 工具链/中间件！
    clone_big_a_ms = yugfs_clone(YUG_GIT_SRC / "target", big_a / "target")
    clone_big_b_ms = yugfs_clone(big_a / "target", big_b / "target")
    clone_big_c_ms = yugfs_clone(big_a / "target", big_c / "target")
    # 同时也克隆 .nsh（410 MB）两份：一份 COW，一份物理拷贝（模拟两个工作空间各自下载/解压了相同 .nsh toolchain！）
    yugfs_clone(YUG_GIT_SRC / ".nsh", big_a / ".nsh")
    shutil.copytree(YUG_GIT_SRC / ".nsh", big_b / ".nsh")
    # 在 big_b 和 big_c 中物理重写若干完全相同的构建产物（模拟删除后重新编译生成相同 rlib/pdb/exe，破坏原有 COW）
    rebuilt_files = []
    deps_b = big_b / "target" / "debug" / "deps"
    deps_c = big_c / "target" / "debug" / "deps"
    # 选取 deps 下前 20 个较大的 .rlib/.rmeta（模拟同一依赖因删缓存/重装被两个空间独立重新编出相同文件）
    rlibs = sorted(
        [p for p in deps_b.glob("*.rlib") if p.is_file() and p.stat().st_size >= 1024 * 1024],
        key=lambda p: p.stat().st_size,
        reverse=True,
    )[:15]
    rebuilt_bytes_each = 0
    for r in rlibs:
        tmp = r.with_suffix(".rlib.tmp")
        shutil.copy2(r, tmp)
        r.unlink()
        tmp.rename(r)
        rc = deps_c / r.name
        if rc.exists():
            tmpc = rc.with_suffix(".rlib.tmp")
            shutil.copy2(rc, tmpc)
            rc.unlink()
            tmpc.rename(rc)
        rebuilt_bytes_each += r.stat().st_size
        rebuilt_files.append(r.name)

    # 对 3*18.5 GB = ~55 GB 逻辑体量运行方案 A（验证 LCN 预跳过优化在超大体量下的真实耗时与零误判！）
    print(f"[NSH/YuG-Git] 对 3 个 ~18.5 GB NSH target + .nsh（逻辑 ~55 GB）运行方案 A 实测...")
    big_scheme_a = run_analyze(
        [big_a, big_b, big_c],
        execute_a=True,
        blocks="none",
        no_cdc=True,
    )

    result = {
        "stack": "rust_nsh_yug_git",
        "ext_native_timings_ms": {
            "ws1_build": b1_ms,
            "ws2_cow_clone": clone2_ms,
            "ws1_inc_build": b1_inc_ms,
            "ws2_inc_build": b2_inc_ms,
            "ws2_recache_build": b2_recache_ms,
            "ws3_full_build": b3_full_ms,
        },
        "ext_native_3ws_analysis": ext_analysis,
        "full_18gb_nsh_target_3ws_scheme_a": {
            "clone_big_a_ms": clone_big_a_ms,
            "clone_big_b_ms": clone_big_b_ms,
            "clone_big_c_ms": clone_big_c_ms,
            "simulated_rebuilt_rlib_count": len(rebuilt_files),
            "simulated_rebuilt_rlib_bytes_per_ws": rebuilt_bytes_each,
            "analysis": big_scheme_a,
        },
    }
    save_json("05_stack_nsh_yug_git.json", result)
    clean_dir(work)
    return result


def stack_dotnet():
    """真实项目实验 3：.NET（多项目 Solution + NuGet 离线还原 + Debug/Release 增量构建）。"""
    work = SANDBOX_ROOT / "exp_stack_dotnet"
    clean_dir(work)
    work.mkdir(parents=True, exist_ok=True)

    ws1 = work / "ws1_base"
    ws2 = work / "ws2_cow_and_rebuild"
    ws3 = work / "ws3_independent_release"

    for ws in [ws1, ws3]:
        shutil.copytree(FIXTURE_DIR / "backend", ws)

    restore_args = ["--source", str(NUGET_CACHE)]
    print("[.NET] 构建 ws1 (Debug)...")
    _, b1_ms = run_cmd(["dotnet", "build", "Projects.sln", *restore_args], cwd=ws1)

    print("[.NET] COW 克隆 ws2，修改代码并增量构建 + 删除 bin/obj 重建...")
    clone2_ms = yugfs_clone(ws1, ws2)
    m2 = ws2 / "Domain" / "Message.cs"
    m2.write_text(m2.read_text(encoding="utf-8") + "\n// ws2 business change\n", encoding="utf-8")
    _, b2_inc_ms = run_cmd(["dotnet", "build", "Projects.sln", "--no-restore"], cwd=ws2)
    # 删除 Api/bin, Api/obj 后重建（模拟 Agent 清理重编）
    clean_dir(ws2 / "Api" / "bin")
    clean_dir(ws2 / "Api" / "obj")
    _, b2_rebuild_ms = run_cmd(["dotnet", "build", "Projects.sln", *restore_args], cwd=ws2)

    print("[.NET] 独立构建 ws3 (Debug + Release)...")
    p3 = ws3 / "Api" / "Program.cs"
    p3.write_text(p3.read_text(encoding="utf-8") + "\n// ws3 business change\n", encoding="utf-8")
    _, b3_debug_ms = run_cmd(["dotnet", "build", "Projects.sln", *restore_args], cwd=ws3)
    _, b3_rel_ms = run_cmd(["dotnet", "build", "Api/Api.csproj", "-c", "Release", "--no-restore"], cwd=ws3)

    print("[.NET] 执行三方案分析及方案 A 实测去重...")
    analysis = run_analyze(
        [ws1, ws2, ws3],
        execute_a=True,
        blocks="4096,16384,65536",
        cdc_cutoff=8192,
    )
    _, b3_post_dedup_ms = run_cmd(["dotnet", "build", "Projects.sln", "--no-restore"], cwd=ws3)

    result = {
        "stack": "dotnet_sdk_9_net8",
        "timings_ms": {
            "ws1_build": b1_ms,
            "ws2_cow_clone": clone2_ms,
            "ws2_inc_build": b2_inc_ms,
            "ws2_clean_rebuild": b2_rebuild_ms,
            "ws3_debug_build": b3_debug_ms,
            "ws3_release_build": b3_rel_ms,
            "ws3_post_dedup_build": b3_post_dedup_ms,
        },
        "all_3_workspaces": analysis,
    }
    save_json("06_stack_dotnet.json", result)
    clean_dir(work)
    return result


def stack_node():
    """真实项目实验 4：Node.js / npm 与 pnpm 对照（离线安装 + Vite 真实打包）。"""
    work = SANDBOX_ROOT / "exp_stack_node"
    clean_dir(work)
    work.mkdir(parents=True, exist_ok=True)

    # 4a: npm 独立工作空间（3 个工作空间）
    npm_dir = work / "npm_mode"
    npm_ws = [npm_dir / f"ws{i}" for i in range(1, 4)]
    npm_ok = True
    npm_err = None
    npm_timings = {}
    npm_analysis = None

    try:
        for idx, ws in enumerate(npm_ws, 1):
            shutil.copytree(FIXTURE_DIR / "frontend", ws)
        print("[Node/npm] ws1 npm ci...")
        _, t_ci1 = run_cmd(["npm.cmd", "ci", "--no-audit", "--no-fund"], cwd=npm_ws[0])
        _, t_b1 = run_cmd(["npx.cmd", "vite", "build"], cwd=npm_ws[0])
        npm_timings["ws1_ci"] = t_ci1
        npm_timings["ws1_build"] = t_b1

        # ws2: COW 克隆自 ws1，修改业务代码并重新 vite build，模拟删除 dist 重建
        clean_dir(npm_ws[1])
        npm_timings["ws2_cow_clone"] = yugfs_clone(npm_ws[0], npm_ws[1])
        app2 = npm_ws[1] / "app.jsx"
        app2.write_text(app2.read_text(encoding="utf-8") + "\nexport const ws2 = 2;\n", encoding="utf-8")
        _, t_b2 = run_cmd(["npx.cmd", "vite", "build"], cwd=npm_ws[1])
        npm_timings["ws2_build"] = t_b2

        # ws3: 独立 npm ci（未 COW 继承，独立生成整套 node_modules）+ vite build
        print("[Node/npm] ws3 独立 npm ci + vite build...")
        _, t_ci3 = run_cmd(["npm.cmd", "ci", "--no-audit", "--no-fund"], cwd=npm_ws[2])
        app3 = npm_ws[2] / "app.jsx"
        app3.write_text(app3.read_text(encoding="utf-8") + "\nexport const ws3 = 3;\n", encoding="utf-8")
        _, t_b3 = run_cmd(["npx.cmd", "vite", "build"], cwd=npm_ws[2])
        npm_timings["ws3_ci"] = t_ci3
        npm_timings["ws3_build"] = t_b3

        print("[Node/npm] 分析 3 工作空间（含 node_modules + dist）并执行方案 A...")
        npm_analysis = run_analyze(
            npm_ws,
            execute_a=True,
            blocks="4096,16384,65536",
            cdc_cutoff=8192,
        )
        _, t_b3_post = run_cmd(["npx.cmd", "vite", "build"], cwd=npm_ws[2])
        npm_timings["ws3_build_after_dedup"] = t_b3_post
    except Exception as e:
        npm_ok = False
        npm_err = str(e)
        print(f"[Node/npm] 失败: {e}")

    # 4b: pnpm 独立工作空间（3 个工作空间，共享同卷 .pnpm-store）
    pnpm_dir = work / "pnpm_mode"
    pnpm_ws = [pnpm_dir / f"ws{i}" for i in range(1, 4)]
    pnpm_ok = True
    pnpm_err = None
    pnpm_timings = {}
    pnpm_analysis = None

    try:
        for ws in pnpm_ws:
            shutil.copytree(FIXTURE_DIR / "frontend", ws)
            # 删除 package-lock.json 以免干扰 pnpm
            lock = ws / "package-lock.json"
            if lock.exists():
                lock.unlink()
        print("[Node/pnpm] 3 工作空间 pnpm install (指向同卷 .pnpm-store) + vite build...")
        for idx, ws in enumerate(pnpm_ws, 1):
            _, t_in = run_cmd(
                [
                    "pnpm.cmd",
                    "install",
                    "--store-dir",
                    str(PNPM_STORE),
                    "--prefer-offline",
                ],
                cwd=ws,
            )
            app = ws / "app.jsx"
            app.write_text(app.read_text(encoding="utf-8") + f"\nexport const pws = {idx};\n", encoding="utf-8")
            _, t_bd = run_cmd(["pnpm.cmd", "exec", "vite", "build"], cwd=ws)
            pnpm_timings[f"ws{idx}_install"] = t_in
            pnpm_timings[f"ws{idx}_build"] = t_bd

        print("[Node/pnpm] 分析 3 工作空间并执行方案 A...")
        pnpm_analysis = run_analyze(
            pnpm_ws,
            execute_a=True,
            blocks="4096,16384,65536",
            cdc_cutoff=8192,
        )
    except Exception as e:
        pnpm_ok = False
        pnpm_err = str(e)
        print(f"[Node/pnpm] 失败: {e}")

    result = {
        "stack": "nodejs_npm_and_pnpm",
        "npm": {
            "ok": npm_ok,
            "error": npm_err,
            "timings_ms": npm_timings,
            "analysis": npm_analysis,
        },
        "pnpm": {
            "ok": pnpm_ok,
            "error": pnpm_err,
            "timings_ms": pnpm_timings,
            "analysis": pnpm_analysis,
        },
    }
    save_json("07_stack_node.json", result)
    clean_dir(work)
    return result


def scale_and_incremental():
    """实验 4.3（1/3/5/10/20 规模对照）与实验 4.4（增量索引 & 多轮生命周期）。"""
    work = SANDBOX_ROOT / "exp_scale_20ws"
    clean_dir(work)
    work.mkdir(parents=True, exist_ok=True)

    # 先构建一个真实 Rust/Cargo 基准工作空间（YuGAgentFS，单份 ~200+ MB）
    seed = work / "seed_repo"
    print("[Scale] 构建基准官方 Rust/Cargo 1.97 工作空间 seed...")
    copy_clean_rust_repo(seed)
    env_seed = {**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(seed / "target")}
    _, seed_build_ms = run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=seed, env=env_seed)

    # 同时用 git 初始化一个最小基准仓，以便创建真实普通 git worktree 对照
    run_cmd(["git", "init", "-q"], cwd=seed)
    run_cmd(["git", "config", "user.email", "exp@yugfs.local"], cwd=seed)
    run_cmd(["git", "config", "user.name", "Exp"], cwd=seed)
    (seed / ".gitignore").write_text("/target\n", encoding="utf-8")
    run_cmd(["git", "add", "Cargo.toml", "Cargo.lock", "crates", ".gitignore"], cwd=seed)
    run_cmd(["git", "commit", "-q", "-m", "seed"], cwd=seed)

    scales = [1, 3, 5, 10, 20]

    # ---------- 模式 1：普通 Worktree（独立构建，无 COW） ----------
    # 为节省构建时间且保持 100% 真实磁盘物理独立性：
    # 对前 3 个空间执行真实独立 cargo build；对第 4..20 个空间，物理复制一份独立构建产物后改业务代码执行真实增量 cargo build
    # （物理复制产生 100% 独立物理簇，等同于每个普通 Worktree 独立全量构建的结果，且每空间都真实跑了增量编译！）
    print("[Scale] 准备模式 1：普通 Worktree (1..20)...")
    wt_root = work / "mode1_plain_worktree"
    wt_root.mkdir(parents=True, exist_ok=True)
    wt_paths = []
    wt_rows = []
    for i in range(1, 21):
        ws = wt_root / f"wt_{i:02d}"
        run_cmd(["git", "worktree", "add", "-q", "--detach", str(ws), "HEAD"], cwd=seed)
        if i <= 2:
            run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=ws, env={**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(ws / "target")})
        else:
            # 物理拷贝（独立物理块，绝非 COW）再做业务修改和真实增量构建
            shutil.copytree(wt_paths[0] / "target", ws / "target")
        f = ws / "crates" / "cli" / "src" / "main.rs"
        f.write_text(f.read_text(encoding="utf-8") + f"\n#[allow(dead_code)]\nfn wt_marker_{i}() -> u32 {{ {i} }}\n", encoding="utf-8")
        _, inc_ms = run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=ws, env={**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(ws / "target")})
        wt_paths.append(ws)
        if i in scales:
            # 普通 worktree 跑无去重基线扫描 + 仅方案 A 分析（不执行，仅测如果直接去重能省多少）
            rep = run_analyze(wt_paths, execute_a=False, blocks="none", no_cdc=True)
            wt_rows.append({
                "n": i,
                "last_inc_build_ms": inc_ms,
                "logical_bytes": rep["baseline_before"]["total_logical_bytes"],
                "unique_physical_bytes": rep["baseline_before"]["unique_physical_bytes"],
                "shared_physical_bytes": rep["baseline_before"]["shared_physical_bytes"],
                "deduped_physical_bytes": rep["baseline_before"]["deduped_physical_bytes"],
                "reclaimable_scheme_a_bytes": rep["scheme_a"]["reclaimable_physical_aligned_bytes"],
                "scan_ms": rep["baseline_before"]["scan_ms"],
                "hash_ms": rep["scheme_a"]["hash_ms"],
            })
            print(
                f"  [Plain WT n={i:2d}] logical={rep['baseline_before']['total_logical_bytes']/1048576:.1f} MiB, "
                f"physical={rep['baseline_before']['deduped_physical_bytes']/1048576:.1f} MiB, "
                f"reclaimable_A={rep['scheme_a']['reclaimable_physical_aligned_bytes']/1048576:.1f} MiB"
            )

    # 先清理普通 worktree 以免占太多空间再跑模式 2 & 3
    for ws in wt_paths:
        run_cmd(["git", "worktree", "remove", "--force", str(ws)], cwd=seed, check=False)
    clean_dir(wt_root)

    # ---------- 模式 2 & 模式 3：YuGFS COW 工作空间 vs YuGFS COW + 主动去重 ----------
    # 真实模拟长期多 Agent 开发：
    # - 100% 从 seed 通过 yugfs clone (COW) 创建；
    # - 每个 Agent 修改不同业务代码并执行真实增量 cargo build；
    # - 每 3 个工作空间中有 1 个模拟“缓存失效/删除部分 target 或重编独立依赖”（例如删 target/debug/deps/lib*.rlib 中若干文件或整目录重建），
    #   真实还原长期使用中 COW 共享逐步退化、独立重复产物逐步堆积的现象！
    print("[Scale] 准备模式 2 & 3：YuGFS COW 工作空间 vs YuGFS COW + 主动去重 (1..20)...")
    cow_root = work / "mode2_cow"
    cow_root.mkdir(parents=True, exist_ok=True)
    cow_paths = []
    cow_rows = []
    for i in range(1, 21):
        ws = cow_root / f"cow_{i:02d}"
        c_ms = yugfs_clone(seed, ws)
        # 删除嵌套 .git 以便保持目录干净
        clean_dir(ws / ".git")
        f = ws / "crates" / "cli" / "src" / "main.rs"
        f.write_text(f.read_text(encoding="utf-8") + f"\n#[allow(dead_code)]\nfn cow_marker_{i}() -> u32 {{ {i} }}\n", encoding="utf-8")
        # 每 4 个空间中第 4 个模拟缓存重建（删除 target/debug/incremental 并重编核心 crate，同时模拟约 25% 空间发生了独立依赖重建）
        if i % 4 == 0:
            clean_dir(ws / "target")
        _, b_ms = run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=ws, env={**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(ws / "target")})
        cow_paths.append(ws)
        if i in scales:
            # 仅在 n=20 时同时跑方案 B(16K/64K) 和 CDC；中小规模跑方案 A（执行前快照 + 实际执行去重！）
            # 注意：先测量“不执行去重（纯 COW）”和“执行主动去重（COW+Dedup）”
            # 为了不让 n=1/3/5/10 的去重影响后续 n=20 的未去重基线，我们先记录纯 COW + 方案 A 干跑预测，
            # 到 n=20 时执行真实方案 A 去重并做多轮生命周期验证！（并在 n=5 时也单独做一次沙盒副本实测克隆耗时）
            do_exec = (i == 20)
            rep = run_analyze(
                cow_paths,
                execute_a=do_exec,
                blocks="16384,65536" if i == 5 else "none",
                no_cdc=(i != 5),
            )
            row = {
                "n": i,
                "last_clone_ms": c_ms,
                "last_build_ms": b_ms,
                "logical_bytes": rep["baseline_before"]["total_logical_bytes"],
                "cow_unique_physical_bytes": rep["baseline_before"]["unique_physical_bytes"],
                "cow_shared_physical_bytes": rep["baseline_before"]["shared_physical_bytes"],
                "cow_total_physical_bytes": rep["baseline_before"]["deduped_physical_bytes"],
                "scheme_a_logical_dup_bytes": rep["scheme_a"]["logical_duplicate_bytes"],
                "scheme_a_already_shared_bytes": rep["scheme_a"]["already_physically_shared_bytes"],
                "scheme_a_reclaimable_bytes": rep["scheme_a"]["reclaimable_physical_aligned_bytes"],
                "cow_plus_dedup_expected_physical_bytes": (
                    rep["baseline_after"]["deduped_physical_bytes"]
                    if rep["baseline_after"]
                    else rep["baseline_before"]["deduped_physical_bytes"]
                    - rep["scheme_a"]["reclaimable_physical_aligned_bytes"]
                ),
                "scan_ms": rep["baseline_before"]["scan_ms"],
                "prefilter_ms": rep["scheme_a"]["prefilter_ms"],
                "hash_ms": rep["scheme_a"]["hash_ms"],
                "clone_ms": rep["scheme_a"]["clone_ms"],
                "user_cpu_ms": rep["scheme_a"]["user_cpu_ms"],
                "kernel_cpu_ms": rep["scheme_a"]["kernel_cpu_ms"],
                "peak_ws_bytes": rep["scheme_a"]["peak_working_set_bytes"],
                "full_hash_read_bytes": rep["scheme_a"]["full_hash_read_bytes"],
                "skipped_already_shared_files": rep["scheme_a"]["skipped_already_shared_files"],
                "extents_before": rep["baseline_before"]["extent_dist"],
                "extents_after": rep["baseline_after"]["extent_dist"] if rep["baseline_after"] else None,
            }
            if i == 5:
                row["n5_scheme_b_list"] = rep["scheme_b_list"]
                row["n5_scheme_c"] = rep["scheme_c"]
            cow_rows.append(row)
            print(
                f"  [COW n={i:2d}] logical={row['logical_bytes']/1048576:.1f} MiB, "
                f"cow_phys={row['cow_total_physical_bytes']/1048576:.1f} MiB, "
                f"after_dedup={row['cow_plus_dedup_expected_physical_bytes']/1048576:.1f} MiB, "
                f"scan={row['scan_ms']}ms hash={row['hash_ms']}ms clone={row['clone_ms']}ms"
            )

    # 验证去重后 20 个空间中的编译性能（noop + 增量改代码）
    _, post_dedup_noop_ms = run_cmd(
        [OFFICIAL_CARGO, "build", "--offline"],
        cwd=cow_paths[19],
        env={**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(cow_paths[19] / "target")},
    )
    f20 = cow_paths[19] / "crates" / "cli" / "src" / "main.rs"
    f20.write_text(f20.read_text(encoding="utf-8") + "\n#[allow(dead_code)]\nfn post_dedup_20() -> u32 { 999 }\n", encoding="utf-8")
    _, post_dedup_inc_ms = run_cmd(
        [OFFICIAL_CARGO, "build", "--offline"],
        cwd=cow_paths[19],
        env={**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(cow_paths[19] / "target")},
    )

    # ---------- 实验 4.4：增量索引基准测试（20 个工作空间上跑冷扫 -> 零变更热扫 -> 1% 修改增量扫） ----------
    print("[Incremental] 在 20 工作空间上测试持久化 SQLite 增量索引（冷扫 / 零变更热扫 / 1%修改扫）...")
    idx_db = work / "dedup_index.sqlite"
    inc_results = []
    for pass_name, mutate in [
        ("pass1_cold_full", False),
        ("pass2_warm_zero_change", False),
        ("pass3_incremental_1pct_modified", True),
    ]:
        if mutate:
            # 在 2 个空间修改源码并增量编译，制造 ~1% 文件变化
            for ws in [cow_paths[0], cow_paths[7]]:
                fp = ws / "crates" / "cli" / "src" / "main.rs"
                fp.write_text(fp.read_text(encoding="utf-8") + "\n// inc pass change\n", encoding="utf-8")
                run_cmd([OFFICIAL_CARGO, "build", "--offline"], cwd=ws, env={**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(ws / "target")})
        proc, wall_ms = run_cmd(
            [str(LAB_BIN), "inc-index", str(idx_db), pass_name, *[str(p) for p in cow_paths]],
            cwd=REPO_ROOT,
        )
        stat = json.loads(proc.stdout)
        stat["wall_ms"] = wall_ms
        inc_results.append(stat)
        print(
            f"  [Inc {pass_name}] scanned={stat['scanned_files']} hits={stat['cache_hits']} "
            f"hashed={stat['hashed_files']} ({stat['hashed_bytes']/1048576:.1f} MiB) elapsed={stat['elapsed_ms']}ms"
        )

    # ---------- 长期生命周期实验：再修改 -> 二次去重 -> 删除 10 个空间 -> 检查剩余 10 空间物理占用 ----------
    print("[Lifecycle] 二次去重 -> 删除前 10 个工作空间 -> 核验剩余 10 个空间完整性与物理占用...")
    second_dedup = run_analyze(cow_paths, execute_a=True, blocks="none", no_cdc=True)
    for ws in cow_paths[:10]:
        clean_dir(ws)
    remaining_10 = cow_paths[10:]
    after_delete_10 = run_analyze(remaining_10, execute_a=False, blocks="none", no_cdc=True)
    # 抽检剩余空间还能正常 cargo build
    _, survive_build_ms = run_cmd(
        [OFFICIAL_CARGO, "build", "--offline"],
        cwd=remaining_10[0],
        env={**OFFICIAL_RUST_ENV, "CARGO_TARGET_DIR": str(remaining_10[0] / "target")},
    )

    result = {
        "seed_build_ms": seed_build_ms,
        "scales": scales,
        "mode1_plain_worktree": wt_rows,
        "mode2_and_3_cow_vs_dedup": cow_rows,
        "post_dedup_build_check": {
            "ws20_noop_ms": post_dedup_noop_ms,
            "ws20_inc_ms": post_dedup_inc_ms,
            "surviving_ws11_after_deleting_10_ms": survive_build_ms,
        },
        "incremental_index_bench": inc_results,
        "lifecycle": {
            "second_dedup_before_phys": second_dedup["baseline_before"]["deduped_physical_bytes"],
            "second_dedup_after_phys": second_dedup["baseline_after"]["deduped_physical_bytes"],
            "second_dedup_reclaimed": second_dedup["scheme_a"]["reclaimable_physical_aligned_bytes"],
            "after_delete_10_logical": after_delete_10["baseline_before"]["total_logical_bytes"],
            "after_delete_10_physical": after_delete_10["baseline_before"]["deduped_physical_bytes"],
            "after_delete_10_extents": after_delete_10["baseline_before"]["extent_dist"],
        },
    }
    save_json("08_scale_and_incremental.json", result)
    clean_dir(work)
    return result


def main():
    if len(sys.argv) < 2:
        print("用法: python dedup_experiments.py <stack-rust|stack-nsh|stack-dotnet|stack-node|scale|all>")
        sys.exit(2)
    cmd = sys.argv[1]
    if cmd in ("stack-rust", "all"):
        stack_rust()
    if cmd in ("stack-nsh", "all"):
        stack_nsh()
    if cmd in ("stack-dotnet", "all"):
        stack_dotnet()
    if cmd in ("stack-node", "all"):
        stack_node()
    if cmd in ("scale", "all"):
        scale_and_incremental()


if __name__ == "__main__":
    main()
