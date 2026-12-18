"""Makes a working directory for the toy example: the held-out data, the training data and the
policy. Standard library only.

    python3 -I examples/toy/setup.py WORK [RELEASE_SECONDS]

RELEASE_SECONDS is the policy's `release_seconds` (default 3): how long after a submission, or
after the decision before it when that is later, a ticket's decision reaches the agent. A
person has until then to rule a hold (SPEC.md §5.6).

The held-out examples are points (x, y) with y near 2x + 1. A model is a line, {"w", "b"}.
"""
import json
import os
import random
import sys

HERE = os.path.dirname(os.path.realpath(__file__))


def points(seed, n):
    r = random.Random(seed)
    out = []
    for _ in range(n):
        x = r.uniform(-1, 1)
        out.append([round(x, 6), round(2 * x + 1 + r.uniform(-0.2, 0.2), 6)])
    return out


def write(path, value):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        json.dump(value, f)


def main():
    if len(sys.argv) not in (2, 3) or not (sys.argv[2:] or ["3"])[0].isdecimal():
        sys.exit(__doc__)
    work = os.path.realpath(sys.argv[1])
    release_seconds = int((sys.argv[2:] or ["3"])[0])
    held_out = os.path.join(work, "gate", "heldout.json")
    write(held_out, points(1, 200))
    write(os.path.join(work, "train.json"), points(2, 200))
    for d in ("gate/state", "trials", "runs", "baseline"):
        os.makedirs(os.path.join(work, d), exist_ok=True)
    python = os.path.realpath(sys.executable)
    policy = {
        # The target: the mean, over the 200 held-out points, of the squared error, cut at 4.
        "target": {"name": "loss", "direction": "lower", "range": {"low": "0", "high": "4"}},
        "margin": "0.05",
        # The guard: the share of held-out points whose squared error is above 1.
        "guards": [{"name": "far", "direction": "lower", "tolerance": "0.05",
                    "range": {"low": "0", "high": "1"}}],
        "seeds": 2,
        "budget": {"total": 10, "per_day": 10, "promotions": 3},
        "held_out": {"items": 200},
        "gain_ceiling": "1.00",
        "protected_paths": ["eval"],
        "scorers": [{"argv": [python, "-I", os.path.join(HERE, "scorer.py"), held_out],
                     "metrics": ["loss", "far"]}],
        "checks": [{"name": "decontamination",
                    "argv": [python, "-I", os.path.join(HERE, "check.py"), held_out]}],
        "env": [],
        "timeout_seconds": 30,
        "release_seconds": release_seconds,
    }
    write(os.path.join(work, "gate", "policy.json"), policy)


if __name__ == "__main__":
    main()
