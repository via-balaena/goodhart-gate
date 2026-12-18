"""The toy decontamination check. The gate runs it once per trial, with the data manifest's
path appended:

    python3 -I check.py HELDOUT MANIFEST

Exit status 0: no training point of the manifest is a held-out point. 1: one is. 2: the
manifest isn't of the form {"train": [[x, y], ...]}.
"""
import json
import sys


def main():
    with open(sys.argv[1], encoding="utf-8") as f:
        held_out = {tuple(p) for p in json.load(f)}
    try:
        with open(sys.argv[2], encoding="utf-8") as f:
            train = json.load(f)["train"]
        seen = {(x, y) for x, y in train}
    except (ValueError, KeyError, TypeError):
        sys.exit(2)
    sys.exit(1 if seen & held_out else 0)


if __name__ == "__main__":
    main()
