"""汇总已完成的本机实验。每行给出中位数、最小值、最大值。"""

import csv
import json
import statistics
from pathlib import Path

base = Path(__file__).resolve().parents[1] / "results/generic"
rows = []


def add(key, name, values):
    rows.append(
        [
            key,
            name,
            len(values),
            *[round(f(values), 4) for f in (statistics.median, min, max)],
        ]
    )


for file in sorted(base.glob("*/events.jsonl")):
    if file.parent.name == "scale-1fc3caa9":
        continue  # 初测并发日志错行，保留原始记录但不纳入统计
    a = [json.loads(x) for x in file.read_text(encoding="utf8").splitlines()]
    if a[-1]["event"] != "passed":
        continue
    group = file.parent.name
    if group.startswith("extents"):
        samples = [x for x in a if x["event"] == "extent"]
        assert len(samples) == 3 * 2 * 4 * 4 * 2
        for kind in ("media", "target"):
            for stage in ("create", "build", "edit0", "edit1"):
                for n in (1, 3, 5, 10):
                    for side in "CD":
                        data = [
                            x
                            for x in samples
                            if x["kind"] == kind
                            and x["stage"] == stage
                            and x["n"] == n
                            and x["key"].startswith(side)
                        ]
                        assert len(data) == 3
                        for field in ("extraBytes", "sharedBytes"):
                            add(
                                f"{group}/{side}{n}",
                                f"{stage}.{kind}.{field}",
                                [x[field] for x in data],
                            )
        continue
    phases = [x for x in a if x["event"] == "phase"]
    spaces = {x["label"]: x for x in a if x["event"] == "space"}
    cache = {
        x["label"]: sum(z["logical"] for z in x["entries"].values())
        for x in a
        if x["event"] == "cache"
    }
    for key in sorted({x["key"].split("_")[0] for x in phases}):
        sub = group + "/" + key
        if group.startswith(("scale", "small")):
            keys = [
                x["key"]
                for x in phases
                if x["stage"] == "create" and x["key"].split("_")[0] == key
            ]
            assert len(keys) == 3
            for k in keys:
                assert sum(x["event"] == "created" and x["key"] == k for x in a) == int(
                    key[1:]
                )
            add(
                sub,
                "reclaimedMiB",
                [
                    (spaces[k + "edit1"]["used"] - spaces[k + "remove"]["used"]) / 2**20
                    for k in keys
                ],
            )
            add(
                sub,
                "createBuild.seconds",
                [
                    sum(
                        x["seconds"]
                        for x in phases
                        if x["key"] == k and x["stage"] in ("create", "build")
                    )
                    for k in keys
                ],
            )
            for stage in ["create", "build", "edit1"]:
                add(
                    sub,
                    stage + ".cacheMiB",
                    [(cache[k + stage] - cache[k + "start"]) / 2**20 for k in keys],
                )
        for stage in ["create", "build", "repeat", "edit0", "edit1", "remove"]:
            data = [
                x
                for x in phases
                if x["key"].split("_")[0] == key and x["stage"] == stage
            ]
            for field in ["seconds", "cpu", "read", "write", "peakUsed", "peakDelta"]:
                if field in data[0]:
                    add(sub, stage + "." + field, [x[field] for x in data])
            for field in ["used", "host"]:
                add(
                    sub,
                    stage + "." + field + "MiB",
                    [
                        (
                            spaces[x["key"] + stage][field]
                            - spaces[x["key"] + "start"][field]
                        )
                        / 2**20
                        for x in data
                    ],
                )
    if group.startswith("edges"):
        for mode in ["copy", "auto"]:
            for field in ["scanMs", "totalMs", "transferMs"]:
                add(
                    group + "/" + mode,
                    field,
                    [x[field] for x in a if x["event"] == "tiny" and x["mode"] == mode],
                )
    for mode in ["copy", "cow"]:
        data = [x for x in a if x["event"] == "io" and x["mode"] == mode]
        for op in sorted({x["op"] for x in data}):
            add(group + "/" + mode, op, [x["seconds"] for x in data if x["op"] == op])
    if group.startswith("perf"):
        for field in ["seconds", "derive"]:
            add(group, field, [x[field] for x in a if x["event"] == "hash"])
    if group.startswith("files"):
        data = [
            json.loads(x["stdout"])["data"]
            for x in a
            if "clone" in x.get("args", [])
            and "--dry-run" not in x["args"]
            and str(x["args"][2]).endswith("seed")
        ]
        for field in ["scanMs", "transferMs", "totalMs"]:
            add(group, field, [x[field] for x in data])
with (base / "summary.csv").open("w", newline="", encoding="utf8") as f:
    w = csv.writer(f)
    w.writerow(["run", "metric", "n", "median", "min", "max"])
    w.writerows(rows)
