#!/usr/bin/env python3
"""独立复算方案 B 真实执行样本（如 09_scheme_b_real_exec.json）的统计字段。

只读指定 JSON，不修改原始实验资产；默认读取仓库内 09 原始样本并选择 64k 分支。
所有 *Delta* 字段统一为“结束值减开始值”，按计划第 8 节允许负值：物理占用减少为负，卷可用空间增加为正；
估计量和克隆量仍为正值。
用法:
  python benchmarks/scripts/dedup_recompute.py
  python benchmarks/scripts/dedup_recompute.py benchmarks/results/dedup-research/09_scheme_b_real_exec.json --branch 16k
"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_SAMPLE = REPO_ROOT / "benchmarks" / "results" / "dedup-research" / "09_scheme_b_real_exec.json"
MIB = 1_048_576.0


def recompute(sample: dict) -> dict:
    analysis = sample.get("analysis")
    if not isinstance(analysis, dict):
        raise ValueError("缺少 analysis")
    before = analysis.get("baseline_before")
    after = analysis.get("baseline_after")
    if not isinstance(before, dict) or not isinstance(after, dict):
        raise ValueError("缺少 baseline_before/baseline_after")
    block_size = sample.get("block_size")
    if not isinstance(block_size, int):
        raise ValueError("缺少整数 block_size")
    scheme_b = None
    for item in analysis.get("scheme_b_list", []):
        if item.get("block_size") == block_size:
            scheme_b = item
            break
    if scheme_b is None:
        raise ValueError(f"scheme_b_list 缺少 block_size={block_size} 的记录")

    def u(obj: dict, key: str) -> int:
        value = obj.get(key)
        if not isinstance(value, int):
            raise ValueError(f"缺少整数字段 {key}")
        return value

    planned = u(scheme_b, "reclaimable_physical_bytes")
    cloned = u(scheme_b, "cloned_bytes")
    before_phys = u(before, "deduped_physical_bytes")
    after_phys = u(after, "deduped_physical_bytes")
    before_unalloc = u(before, "unallocated_or_delayed_bytes")
    after_unalloc = u(after, "unallocated_or_delayed_bytes")
    before_free = u(before, "volume_free_bytes")
    after_free = u(after, "volume_free_bytes")
    # 变化量统一为结束值减开始值，允许负值；物理占用下降为负，卷可用空间增加为正。
    mapped_delta = after_phys - before_phys
    unalloc_delta = after_unalloc - before_unalloc
    free_delta = after_free - before_free
    return {
        "blockSize": block_size,
        "estimatedReclaimableBytes": planned,
        "estimatedReclaimableMiB": planned / MIB,
        "clonedBytes": cloned,
        "clonedMiB": cloned / MIB,
        "mappedPhysicalDeltaBytes": mapped_delta,
        "mappedPhysicalDeltaMiB": mapped_delta / MIB,
        "unallocatedOrDelayedDeltaBytes": unalloc_delta,
        "unallocatedOrDelayedDeltaMiB": unalloc_delta / MIB,
        "volumeFreeDeltaBytes": free_delta,
        "volumeFreeDeltaMiB": free_delta / MIB,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sample", nargs="?", default=str(DEFAULT_SAMPLE), help="原始样本 JSON 路径")
    parser.add_argument("--branch", default="64k", choices=["64k", "16k"], help="样本顶层分支")
    args = parser.parse_args(argv)
    raw = json.loads(Path(args.sample).read_text(encoding="utf-8"))
    branch = raw.get(args.branch) if isinstance(raw, dict) else None
    if not isinstance(branch, dict):
        raise ValueError(f"缺少顶层分支 {args.branch}")
    print(json.dumps(recompute(branch), ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as exc:  # noqa: BLE001
        print(f"复算失败: {exc}", file=sys.stderr)
        sys.exit(1)
