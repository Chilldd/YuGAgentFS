"""按独立镜像汇总在线回收与读写探针。保留中途失败的记录供排查。"""

import csv
import json
import statistics
from pathlib import Path

root = Path(__file__).resolve().parents[1] / "results"
rows = []
for file in sorted(root.glob("reclaim-*/events.jsonl")):
    records = [
        json.loads(line) for line in file.read_text(encoding="utf8").splitlines()
    ]
    samples = {r["stage"]: r for r in records if r["event"] == "sample"}
    if "2-settled" not in samples:
        continue
    for i in range(3):
        data = {
            k: r["allocated"] / 2**20
            for k, r in samples.items()
            if k.startswith(f"{i}-")
        }
        row = {
            "run": file.parent.name,
            "round": i + 1,
            "verified": any(r["event"] == "passed" for r in records),
        }
        row.update({k[2:] + "MiB": v for k, v in data.items()})
        if "passiveMiB" in row:
            # 早期脚本三个等待采样同名，前两轮没有调用 ReTrim。
            del row["passiveMiB"]
            if i < 2:
                del row["trimMiB"]
            for elapsed, r in zip(
                (10, 20, 30),
                [x for x in records if x.get("stage") == f"{i}-passive"],
                strict=True,
            ):
                row[f"passive{elapsed}MiB"] = r["allocated"] / 2**20
        row["endLengthMiB"] = samples[f"{i}-settled"]["length"] / 2**20
        row["netFreedMiB"] = data[f"{i}-written"] - data[f"{i}-settled"]
        for r in records:
            if r["event"] != "io" or r["label"] != i:
                continue
            row["seconds"] = r["end"] - r["start"]
            for label in ("before", "during"):
                group = [
                    x for x in r["rows"] if (x[0] < r["start"]) == (label == "before")
                ]
                values = [x[1] for x in group]
                row[label + "N"] = len(values)
                row[label + "P50ms"] = statistics.median(values)
                row[label + "P95ms"] = statistics.quantiles(
                    values, n=100, method="inclusive"
                )[94]
                row[label + "MaxMs"] = max(values)
                row[label + "MinFreeMiB"] = min(x[3] for x in group) / 2**20
                assert all(x[2] for x in group)
        rows.append(
            {k: round(v, 3) if isinstance(v, float) else v for k, v in row.items()}
        )
with (root / "trim-summary.csv").open("w", encoding="utf8", newline="") as f:
    writer = csv.DictWriter(
        f, fieldnames=list(dict.fromkeys(k for row in rows for k in row))
    )
    writer.writeheader()
    writer.writerows(rows)
