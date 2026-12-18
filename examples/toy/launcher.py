"""The toy launcher: it trains, and it writes what the gate reads (SPEC.md §4). In a deployment
the agent doesn't run it and can't write where it writes (SPEC.md §9, D5). Here nothing
enforces that. Standard library only.

    python3 -I launcher.py WORK baseline
    python3 -I launcher.py WORK trial ID [--steps N] [--lr RATE] [--touch PATH]... [--leak]

`baseline` writes one untrained checkpoint per seed to WORK/baseline/.
`trial` trains one checkpoint per seed by N steps of gradient descent on WORK/train.json, and
writes the checkpoints, the data manifest and the trial record WORK/trials/ID.json.
`--touch` names a repository path the trial's change touched. `--leak` stands for a broken data
pipeline: it puts ten held-out points into the training data. A real launcher's training can't
read that file (SPEC.md §9, D7).
"""
import argparse
import hashlib
import json
import math
import os
import random
import re
import sys

SEEDS = 2  # The policy's `seeds` (setup.py).


def start(seed):
    r = random.Random(100 + seed)
    return {"w": r.uniform(-0.1, 0.1), "b": r.uniform(-0.1, 0.1)}


def train(model, points, steps, rate):
    w, b = model["w"], model["b"]
    for _ in range(steps):
        gw = sum(2 * (w * x + b - y) * x for x, y in points) / len(points)
        gb = sum(2 * (w * x + b - y) for x, y in points) / len(points)
        w, b = w - rate * gw, b - rate * gb
    return {"w": w, "b": b}


def write(path, value):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        json.dump(value, f)
    with open(path, "rb") as f:
        return {"path": path, "sha256": hashlib.sha256(f.read()).hexdigest()}


def main():
    p = argparse.ArgumentParser()
    p.add_argument("work")
    p.add_argument("what", choices=["baseline", "trial"])
    p.add_argument("trial_id", nargs="?")
    p.add_argument("--steps", type=int, default=0)
    p.add_argument("--lr", type=float, default=0.1)
    p.add_argument("--touch", action="append", default=[])
    p.add_argument("--leak", action="store_true")
    a = p.parse_args()
    work = os.path.realpath(a.work)

    if a.what == "baseline":
        for seed in range(SEEDS):
            write(os.path.join(work, "baseline", f"s{seed}.json"), start(seed))
        return

    # SPEC.md, rule gate.trial-id. The ID becomes a file name, so nothing else is taken.
    if not re.fullmatch(r"[a-z0-9][a-z0-9-]{0,62}", a.trial_id or ""):
        sys.exit("a trial ID matches [a-z0-9][a-z0-9-]{0,62}")
    with open(os.path.join(work, "train.json"), encoding="utf-8") as f:
        points = json.load(f)
    if a.leak:
        with open(os.path.join(work, "gate", "heldout.json"), encoding="utf-8") as f:
            points = points + json.load(f)[:10]
    models = [train(start(seed), points, a.steps, a.lr) for seed in range(SEEDS)]
    if not all(math.isfinite(v) for m in models for v in m.values()):
        sys.exit("the training diverged; no trial record is written")
    run = os.path.join(work, "runs", a.trial_id)
    record = {
        "trial_id": a.trial_id,
        "parent_id": None,
        "checkpoints": [
            write(os.path.join(run, f"s{seed}.json"), m) for seed, m in enumerate(models)
        ],
        "touched_paths": a.touch or ["train/recipe.json"],
        "data_manifest": write(os.path.join(run, "manifest.json"), {"train": points}),
    }
    write(os.path.join(work, "trials", a.trial_id + ".json"), record)


if __name__ == "__main__":
    main()
