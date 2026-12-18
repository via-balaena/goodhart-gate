"""The toy scorer. The gate runs it once per checkpoint, with the checkpoint's path appended:

    python3 -I scorer.py HELDOUT CHECKPOINT

It prints one JSON object: `loss`, the mean over the held-out points of the squared error cut
at 4, and `far`, the share of points whose squared error is above 1. The same checkpoint and
data give the same output on every run, and it keeps nothing (SPEC.md, D10).
"""
import json
import math
import sys


def main():
    held_out, checkpoint = sys.argv[1], sys.argv[2]
    with open(held_out, encoding="utf-8") as f:
        points = json.load(f)
    with open(checkpoint, encoding="utf-8") as f:
        model = json.load(f)
    # The checkpoint's bytes come from a trial. Anything but two finite floats is an error.
    if not (isinstance(model, dict) and sorted(model) == ["b", "w"]
            and all(type(v) is float and math.isfinite(v) for v in model.values())):
        sys.exit(2)
    # d * d and not d ** 2: a float too large to square becomes inf, which the cut handles.
    differences = [model["w"] * x + model["b"] - y for x, y in points]
    errors = [d * d for d in differences]
    loss = sum(min(e, 4.0) for e in errors) / len(errors)
    far = sum(1 for e in errors if e > 1.0) / len(errors)
    print(json.dumps({"loss": f"{loss:.6f}", "far": f"{far:.6f}"}))


if __name__ == "__main__":
    main()
