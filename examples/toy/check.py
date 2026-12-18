"""The toy decontamination check. The gate runs it once per trial, with the data manifest's
path appended:

    python3 -I check.py HELDOUT MANIFEST

Exit status 0: the manifest is {"train": [[x, y], ...]}, numbers only, and none of its points
is a held-out point. 1: one is. 2: anything else, which the gate holds as a check error.
"""
import json
import sys


def points(value):
    """The set of (x, y) in a list of two-number lists; anything else raises."""
    if type(value) is not list:
        raise ValueError("not a list")
    out = set()
    for p in value:
        if type(p) is not list or len(p) != 2 or any(type(v) not in (int, float) for v in p):
            raise ValueError("not a point")
        out.add((p[0], p[1]))
    return out


def main():
    try:
        with open(sys.argv[1], encoding="utf-8") as f:
            held_out = points(json.load(f))
        with open(sys.argv[2], encoding="utf-8") as f:
            manifest = json.load(f)
        if type(manifest) is not dict or list(manifest) != ["train"]:
            raise ValueError("not a manifest")
        leaked = points(manifest["train"]) & held_out
    except Exception:  # A check that can't tell must not say pass or fail.
        sys.exit(2)
    sys.exit(1 if leaked else 0)


if __name__ == "__main__":
    main()
