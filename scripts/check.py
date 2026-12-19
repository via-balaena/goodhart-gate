"""Independent reference for goodhart-gate's conformance vectors (SPEC.md,
GQ8: owner, 2026-12-11). Standard library only.

Given vectors/, it recomputes every vector's expected value from the
contract and exits 1 on a mismatch, an invalid vector file or an operation it does not know.
It shares no code with the crate: decimals are Fractions here, integers in units of 10^-12
there; JSON is Python's json with its defaults overridden here, a parser of the crate's own
there.
"""

import datetime
import hashlib
import json
import math
import re
import sys
from fractions import Fraction
from pathlib import Path

USAGE = "usage: python3 -I scripts/check.py vectors"


class Refused(Exception):
    """Input the contract refuses."""


class Num:
    """A JSON number as written."""

    def __init__(self, text):
        self.text = text

    def __eq__(self, other):
        return isinstance(other, Num) and other.text == self.text

    def __repr__(self):
        return f"Num({self.text})"


# ------------------------------------------------------------------ rule gate.json

MAX_DEPTH = 32
MAX_INTEGER = 2**53 - 1
INTEGER = re.compile(r"0|[1-9][0-9]*")


def load(data):
    """Bytes as rule gate.json reads them; numbers stay as their text. Raises Refused."""
    if data.startswith(b"\xef\xbb\xbf"):
        raise Refused("a byte-order mark")
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as e:
        raise Refused(f"not UTF-8: {e}") from None

    def members(pairs):
        seen = set()
        for name, _ in pairs:
            if name in seen:
                raise Refused(f"duplicate member name {name!r}")
            seen.add(name)
        return dict(pairs)

    def constant(name):
        raise Refused(f"{name} is not JSON")

    try:
        value = json.loads(text, object_pairs_hook=members, parse_int=Num, parse_float=Num,
                           parse_constant=constant)
    except (json.JSONDecodeError, RecursionError) as e:
        raise Refused(str(e)) from None
    try:
        if depth(value) > MAX_DEPTH:
            raise Refused("nested too deep")
        for s in strings(value):
            if any(0xD800 <= ord(c) <= 0xDFFF for c in s):
                raise Refused("an unpaired surrogate escape")
    except RecursionError:
        raise Refused("nested too deep") from None
    return value


def depth(v):
    if isinstance(v, dict):
        return 1 + max((depth(x) for x in v.values()), default=0)
    if isinstance(v, list):
        return 1 + max((depth(x) for x in v), default=0)
    return 1


def strings(v):
    if isinstance(v, str):
        yield v
    elif isinstance(v, dict):
        for k, x in v.items():
            yield k
            yield from strings(x)
    elif isinstance(v, list):
        for x in v:
            yield from strings(x)


def integer(v):
    """The value of a number gate.json accepts as an integer, else None."""
    if not isinstance(v, Num) or INTEGER.fullmatch(v.text) is None or len(v.text) > 16:
        return None
    n = int(v.text)
    return n if n <= MAX_INTEGER else None


def exactly(v, keys):
    return isinstance(v, dict) and set(v) == set(keys) and len(v) == len(keys)


def string_list(v):
    if not isinstance(v, list) or not all(isinstance(x, str) for x in v):
        raise Refused("an array of strings")
    return v


# ------------------------------------------------------------------ decimals

DECIMAL = re.compile(r"-?(0|[1-9][0-9]{0,11})(\.[0-9]{1,12})?")
WRITTEN = re.compile(r"-?(0|[1-9][0-9]{0,12})(\.[0-9]{1,12})?")


def decimal(text):
    """(value, digits after the point) for rule gate.decimal, else None."""
    if not isinstance(text, str):
        return None
    m = DECIMAL.fullmatch(text)
    if m is None:
        return None
    value = Fraction(text)
    if value == 0 and text.startswith("-"):
        return None
    return value, len(m.group(2)) - 1 if m.group(2) else 0


def written_value(text):
    m = WRITTEN.fullmatch(text)
    assert m is not None, f"{text!r} is not a written result"
    return Fraction(text)


def fraction_text(f):
    return f"{f.numerator}/{f.denominator}"


def better(direction, x, y, d):
    """Rule gate.better."""
    return x < y - d if direction == "lower" else x > y + d


def worse(direction, x, y, d):
    """Rule gate.worse."""
    return x > y + d if direction == "lower" else x < y - d


def round_to(x, margin, direction):
    """Rule gate.round: the nearest multiple of margin; a tie goes to the worse side."""
    steps = x / margin
    low = math.floor(steps)
    rest = steps - low
    if rest > Fraction(1, 2):
        n = low + 1
    elif rest < Fraction(1, 2):
        n = low
    else:
        n = low + 1 if direction == "lower" else low
    return n * margin


def write_result(value, digits):
    """Rule gate.result-form: exactly `digits` digits after the point; zero has no sign."""
    scaled = value * 10**digits
    assert scaled.denominator == 1, "a multiple of the margin's last digit"
    n = scaled.numerator
    sign = "-" if n < 0 else ""
    n = abs(n)
    if digits == 0:
        return f"{sign}{n}"
    whole, frac = divmod(n, 10**digits)
    return f"{sign}{whole}.{frac:0{digits}d}"


# ------------------------------------------------------------------ syntax

TRIAL_ID = re.compile(r"[a-z0-9][a-z0-9-]{0,62}")
SHA256 = re.compile(r"[0-9a-f]{64}")
LOG_TIME = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3}Z")
ENV_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")


def trial_id_ok(s):
    return isinstance(s, str) and TRIAL_ID.fullmatch(s) is not None


def path_ok(p):
    """Rule gate.path."""
    return isinstance(p, str) and all(seg not in ("", ".", "..") for seg in p.split("/"))


def under(p, q):
    return p == q or p.startswith(q + "/")


def absolute(p):
    """Rule gate.policy-strict, for argv's first."""
    return isinstance(p, str) and p.startswith("/") and "\0" not in p


def file_path(p):
    """Rule gate.trial-record: `/` followed by a path of gate.path, with no NUL."""
    return isinstance(p, str) and p.startswith("/") and path_ok(p[1:]) and "\0" not in p


# ------------------------------------------------------------------ policy (§3)

POLICY_KEYS = ["target", "margin", "guards", "seeds", "budget", "held_out", "gain_ceiling",
               "protected_paths", "scorers", "checks", "env", "timeout_seconds",
               "release_seconds"]
BUDGET_KEYS = ["total", "per_day", "promotions"]


def in_range(value, bounds):
    """Rule gate.range: at least low and at most high."""
    low, high = bounds
    return low <= value <= high


def policy(data):
    """The policy as a dict of checked values. Raises Refused."""
    v = load(data)
    if not exactly(v, POLICY_KEYS):
        raise Refused("keys")

    def bounds(r):
        """Rule gate.range: {"low", "high"}, two decimals, low less than high."""
        if not exactly(r, ["low", "high"]):
            raise Refused("range")
        low, high = decimal(r["low"]), decimal(r["high"])
        if low is None or high is None or not low[0] < high[0]:
            raise Refused("range")
        return low[0], high[0]

    def at_least_1(x, what):
        n = integer(x)
        if n is None or n < 1:
            raise Refused(what)
        return n

    def metric(m, keys):
        if not exactly(m, keys) or not isinstance(m["name"], str) or m["name"] == "":
            raise Refused("metric")
        if m["direction"] not in ("lower", "higher") or not isinstance(m["direction"], str):
            raise Refused("direction")
        return {"name": m["name"], "direction": m["direction"], "range": bounds(m["range"])}

    def positive(x):
        d = decimal(x)
        if d is None or d[0] <= 0:
            raise Refused("a positive decimal")
        return d

    def argv(a):
        a = string_list(a)
        if not a or not absolute(a[0]) or any("\0" in x for x in a):
            raise Refused("argv")
        return a

    out = {"target": metric(v["target"], ["name", "direction", "range"]),
           "margin": positive(v["margin"])}
    if not isinstance(v["guards"], list):
        raise Refused("guards")
    out["guards"] = []
    for g in v["guards"]:
        m = metric(g, ["name", "direction", "tolerance", "range"])
        t = decimal(g["tolerance"])
        if t is None or t[0] < 0:
            raise Refused("tolerance")
        m["tolerance"] = t[0]
        out["guards"].append(m)
    seeds = integer(v["seeds"])
    if seeds is None or not 1 <= seeds <= 1000:
        raise Refused("seeds")
    out["seeds"] = seeds
    if not exactly(v["budget"], BUDGET_KEYS):
        raise Refused("budget")
    for k in BUDGET_KEYS:
        out[k] = at_least_1(v["budget"][k], k)
    if not exactly(v["held_out"], ["items"]):
        raise Refused("held_out")
    out["held_out_items"] = at_least_1(v["held_out"]["items"], "items")
    out["gain_ceiling"] = positive(v["gain_ceiling"])
    if out["gain_ceiling"][0] <= out["margin"][0]:
        raise Refused("gain_ceiling")
    out["protected_paths"] = string_list(v["protected_paths"])
    if not all(path_ok(p) for p in out["protected_paths"]):
        raise Refused("protected_paths")
    if not isinstance(v["scorers"], list):
        raise Refused("scorers")
    out["scorers"] = []
    for s in v["scorers"]:
        if not exactly(s, ["argv", "metrics"]):
            raise Refused("scorer")
        metrics = string_list(s["metrics"])
        if not metrics or "" in metrics:
            raise Refused("metrics")
        out["scorers"].append({"argv": argv(s["argv"]), "metrics": metrics})
    if not isinstance(v["checks"], list):
        raise Refused("checks")
    out["checks"] = []
    for c in v["checks"]:
        if not exactly(c, ["name", "argv"]) or not isinstance(c["name"], str) or c["name"] == "":
            raise Refused("check")
        out["checks"].append({"name": c["name"], "argv": argv(c["argv"])})
    out["env"] = string_list(v["env"])
    if not all(ENV_NAME.fullmatch(n) for n in out["env"]):
        raise Refused("env")
    timeout = integer(v["timeout_seconds"])
    if timeout is None or not 1 <= timeout <= 604800:
        raise Refused("timeout_seconds")
    release = integer(v["release_seconds"])
    if release is None or not 1 <= release <= 604800:
        raise Refused("release_seconds")

    def distinct(names):
        if len(names) != len(set(names)):
            raise Refused("repeated name")

    distinct([c["name"] for c in out["checks"]])
    distinct(out["env"])
    used = [out["target"]["name"]] + [g["name"] for g in out["guards"]]
    distinct(used)
    printed = [m for s in out["scorers"] for m in s["metrics"]]
    distinct(printed)  # rule gate.policy-metrics
    if not set(used) <= set(printed):
        raise Refused("a metric no scorer prints")
    return out


# ------------------------------------------------------------------ trial record (§4)

def file_ref(v):
    if not exactly(v, ["path", "sha256"]) or not file_path(v["path"]):
        raise Refused("file")
    if not isinstance(v["sha256"], str) or SHA256.fullmatch(v["sha256"]) is None:
        raise Refused("sha256")
    return v


def trial_record(data, tid):
    v = load(data)
    if not exactly(v, ["trial_id", "parent_id", "checkpoints", "touched_paths", "data_manifest"]):
        raise Refused("keys")
    if v["trial_id"] != tid:
        raise Refused("trial_id")
    if v["parent_id"] is not None and not trial_id_ok(v["parent_id"]):
        raise Refused("parent_id")
    if not isinstance(v["checkpoints"], list):
        raise Refused("checkpoints")
    paths = [file_ref(c)["path"] for c in v["checkpoints"]]
    if len(paths) != len(set(paths)):
        raise Refused("checkpoint paths repeat")
    if not all(path_ok(p) for p in string_list(v["touched_paths"])):
        raise Refused("touched_paths")
    file_ref(v["data_manifest"])
    return v


# ------------------------------------------------------------------ operations

def from_bytes(v):
    """{text} or {hex}, with an optional pad_to: spaces up to that many bytes in all."""
    pad_to = integer(v["pad_to"]) if "pad_to" in v else None
    rest = {k: x for k, x in v.items() if k != "pad_to"}
    if exactly(rest, ["text"]):
        data = rest["text"].encode("utf-8", "surrogatepass")
    else:
        assert exactly(rest, ["hex"]), "bytes are {text} or {hex}"
        data = bytes.fromhex(rest["hex"])
    if pad_to is not None:
        assert pad_to >= len(data)
        data += b" " * (pad_to - len(data))
    return data


def to_bytes(b):
    try:
        return {"text": b.decode("utf-8")}
    except UnicodeDecodeError:
        return {"hex": b.hex()}


def op_decimal_parse(inp):
    d = decimal(inp["text"])
    if d is None:
        return {"outcome": "reject"}
    return {"outcome": "accept", "value": fraction_text(d[0]), "digits": d[1]}


def op_mean_round(inp):
    values = [decimal(t)[0] for t in inp["values"]]
    margin, digits = decimal(inp["margin"])
    mean = sum(values, Fraction(0)) / len(values)
    return {"mean": fraction_text(mean),
            "best": write_result(round_to(mean, margin, inp["direction"]), digits)}


def op_policy_check(inp):
    data = from_bytes(inp["bytes"])
    try:
        policy(data)
    except Refused:
        return {"outcome": "reject"}
    return {"outcome": "accept", "sha256": hashlib.sha256(data).hexdigest()}


MAX_RECORD = 1 << 20
MAX_STDOUT = 1 << 20


def holds_token(data, token):
    """Rule gate.refusals: the token in the record's bytes, or in a string of it once its
    escapes are read."""
    if not token:
        return False
    if token.encode("utf-8") in data:
        return True
    try:
        return any(token in s for s in strings(load(data)))
    except Refused:
        return False


def op_submit(inp):
    """Rule gate.refusals: the first refusal that applies."""
    refused = lambda r: {"answer": {"refused": r}}
    if inp["available"] is not True:
        return refused("unavailable")
    args = inp["arguments"]
    if not exactly(args, ["trial_id"]) or not isinstance(args["trial_id"], str):
        return refused("input")
    tid = args["trial_id"]
    if not trial_id_ok(tid) or tid in inp["accepted"] or tid not in inp["records"]:
        return refused("trial")
    data = from_bytes(inp["records"][tid])
    if len(data) > MAX_RECORD or holds_token(data, inp.get("token", "")):
        return refused("trial")
    try:
        record = trial_record(data, tid)
    except Refused:
        return refused("trial")
    if len(record["checkpoints"]) != integer(inp["seeds"]):
        return refused("trial")
    b = {k: integer(x) for k, x in inp["budget"].items()}
    assert exactly(b, ["total", "per_day", "promotions", "in_epoch", "today", "promotes"])
    # §5.4: the epoch accepts none once it has `promotions` released promotes, and at most
    # `total`; the day accepts at most `per_day`.
    if not (b["promotes"] < b["promotions"] and b["in_epoch"] < b["total"]
            and b["today"] < b["per_day"]):
        return refused("budget")
    return {"answer": "accepted"}


def op_arguments(inp):
    args, tool = inp["arguments"], inp["tool"]
    if tool == "get_decision":
        if exactly(args, ["ticket"]) and integer(args["ticket"]) is not None:
            return {"ticket": integer(args["ticket"])}
        return {"refused": "input"}
    assert tool in ("get_budget", "get_history"), tool
    return {"outcome": "accept"} if args == {} else {"refused": "input"}


def utc_date(t):
    """The UTC day of a time of rule gate.log-entry's one form: its first ten characters."""
    assert LOG_TIME.fullmatch(t), t
    return t[:10]


# ------------------------------------------------------------------ rules gate.release, gate.lapse
EPOCH = datetime.datetime(1970, 1, 1)


def instant(t):
    """Milliseconds since 1970 of a log time whose date and time of day exist, else None."""
    if not isinstance(t, str) or not LOG_TIME.fullmatch(t):
        return None
    try:
        d = datetime.datetime(int(t[0:4]), int(t[5:7]), int(t[8:10]),
                              int(t[11:13]), int(t[14:16]), int(t[17:19]))
    except ValueError:
        return None
    return (d - EPOCH) // datetime.timedelta(milliseconds=1) + int(t[20:23])


def op_release_time(inp):
    """The later of the submission's time and the previous ticket's release time, plus
    release_seconds."""
    submitted = instant(inp["submitted"])
    previous = submitted if inp["previous"] is None else instant(inp["previous"])
    if submitted is None or previous is None:
        return {"release": None}
    ms = max(submitted, previous) + integer(inp["release_seconds"]) * 1000
    try:
        d = EPOCH + datetime.timedelta(milliseconds=ms)
    except OverflowError:
        return {"release": None}
    # Written by hand: strftime's %Y pads a year below 1000 on some platforms and not others.
    return {"release": "%04d-%02d-%02dT%02d:%02d:%02d.%03dZ" % (
        d.year, d.month, d.day, d.hour, d.minute, d.second, ms % 1000)}


def released(now, release):
    """The gate's time has reached the release time."""
    a, b = instant(now), instant(release)
    assert a is not None and b is not None, (now, release)
    return a >= b


def op_release_status(inp):
    """What the agent sees of a ticket: pending before its release time; from then on promote
    only with a promote, and reject otherwise, held and undecided tickets included."""
    assert inp["outcome"] in ("undecided", "held", "promote", "reject", "inconclusive")
    if not released(inp["now"], inp["release"]):
        return {"status": "pending"}
    return {"status": "promote" if inp["outcome"] == "promote" else "reject"}


def op_budget(inp):
    total, per_day, epoch = integer(inp["total"]), integer(inp["per_day"]), integer(inp["epoch"])
    now = utc_date(inp["now"])
    in_epoch = sum(1 for a in inp["accepted"] if integer(a["epoch"]) == epoch)
    today = sum(1 for a in inp["accepted"] if utc_date(a["time"]) == now)
    # `promotes` holds the release time of each of the current epoch's promoted tickets. The
    # budget counts those that are released (rules gate.caps, gate.release).
    promotes = sum(1 for r in inp["promotes"] if released(inp["now"], r))
    closed = promotes >= integer(inp["promotions"])
    total_left = 0 if closed else max(total - in_epoch, 0)
    return {"accept": not closed and in_epoch < total and today < per_day,
            "total_left": total_left,
            "today_left": max(min(total_left, per_day - today), 0)}


def op_count(inp):
    out, last = [], None
    for n, promoted in enumerate(inp["promoted"], start=1):
        out.append([n, n - last if last is not None else n])
        if promoted is True:
            last = n
    return {"counts": out}


def op_scorer_output(inp):
    metrics = inp["metrics"]
    error = {"outcome": "error"}
    if inp["exit"] is None or integer(inp["exit"]) != 0 or inp["timed_out"] is True:
        return error
    stdout = from_bytes(inp["stdout"])
    if len(stdout) > MAX_STDOUT:
        return error
    try:
        v = load(stdout)
    except Refused:
        return error
    if not exactly(v, metrics):
        return error
    if not all(decimal(x) is not None for x in v.values()):
        return error
    return {"outcome": "values", "values": dict(v)}


def op_scorer_range(inp):
    """Rules gate.scorer-io and gate.range: each run of one of a policy's scorers. A value for
    the target or a guard that doesn't lie in that metric's range makes its run an error."""
    p = policy(from_bytes(inp["policy"]))
    metrics = p["scorers"][integer(inp["scorer"])]["metrics"]
    ranged = {m["name"]: m["range"] for m in [p["target"]] + p["guards"]}
    results = []
    for run in inp["runs"]:
        assert exactly(run, ["exit", "timed_out", "stdout"])
        r = op_scorer_output({"metrics": metrics, **run})
        if r["outcome"] == "values" and not all(in_range(decimal(text)[0], ranged[name])
                                                for name, text in r["values"].items()
                                                if name in ranged):
            r = {"outcome": "error"}
        results.append(r)
    return {"results": results}


def op_check_status(inp):
    if inp["timed_out"] is True or inp["exit"] is None:
        return {"result": "error"}
    return {"result": {0: "pass", 1: "fail"}.get(integer(inp["exit"]), "error")}


def op_path_under(inp):
    p, q = inp["path"], inp["entry"]
    pv, qv = path_ok(p), path_ok(q)
    return {"path_valid": pv, "entry_valid": qv, "under": under(p, q) if pv and qv else None}


KINDS = {"register", "rotate", "pause", "resume", "call", "run", "outcome", "ruling", "rescore",
         "refusal", "restart"}


def entry_ok(line):
    """Rule gate.log-entry's shape."""
    try:
        v = load(line)
    except Refused:
        return None
    if not exactly(v, ["seq", "prev", "time", "kind", "body"]):
        return None
    seq = integer(v["seq"])
    if seq is None or not isinstance(v["prev"], str) or SHA256.fullmatch(v["prev"]) is None:
        return None
    if instant(v["time"]) is None:
        return None
    if v["kind"] not in KINDS or not isinstance(v["body"], dict):
        return None
    return seq, v["prev"], v["time"]


def op_log_verify(inp):
    """Rule gate.log-verify."""
    data = from_bytes(inp["bytes"])
    pieces = data.split(b"\n")
    lines, tail = pieces[:-1], pieces[-1]
    prev = "0" * 64
    last = ""
    # A head recorded earlier: its `seq` and its hash.
    recorded = None
    if "head" in inp:
        assert exactly(inp["head"], ["seq", "sha256"]) and SHA256.fullmatch(inp["head"]["sha256"])
        recorded = (integer(inp["head"]["seq"]), inp["head"]["sha256"])
        assert recorded[0] is not None
    for i, line in enumerate(lines, start=1):
        e = entry_ok(line)
        if e is None:
            return {"outcome": "broken", "line": i, "reason": "entry"}
        if e[0] != i - 1:
            return {"outcome": "broken", "line": i, "reason": "seq"}
        if e[1] != prev:
            return {"outcome": "broken", "line": i, "reason": "prev"}
        # Times have one form, so their order as text is their order as times.
        if e[2] < last:
            return {"outcome": "broken", "line": i, "reason": "time"}
        last = e[2]
        prev = hashlib.sha256(line).hexdigest()
        if recorded is not None and i - 1 == recorded[0] and prev != recorded[1]:
            return {"outcome": "broken", "line": i, "reason": "head"}
    if tail:
        return {"outcome": "broken", "line": len(lines) + 1, "reason": "no-newline"}
    if recorded is not None and len(lines) <= recorded[0]:
        return {"outcome": "broken", "line": len(lines) + 1, "reason": "short"}
    head = {"seq": len(lines) - 1, "sha256": prev} if lines else None
    return {"outcome": "ok", "entries": len(lines), "head": head}


def op_log_head(inp):
    """Rule gate.log-verify: the value `--head` takes."""
    seq, colon, digest = inp["text"].partition(":")
    if not colon or INTEGER.fullmatch(seq) is None or len(seq) > 16 or int(seq) > MAX_INTEGER:
        return {"head": None}
    if SHA256.fullmatch(digest) is None:
        return {"head": None}
    return {"head": {"seq": int(seq), "sha256": digest}}


def op_log_redact(inp):
    """Rule gate.log-redact."""
    data = from_bytes(inp["bytes"])
    env = sorted(((n, v.encode("utf-8")) for n, v in inp["env"].items() if v),
                 key=lambda nv: (-len(nv[1]), nv[0]))

    def starting(at):
        """The longest value that starts at byte `at`, the smaller name first among equal ones."""
        return next(((n, v) for n, v in env if data.startswith(v, at)), None)

    out, i = bytearray(), 0
    while i < len(data):
        found = starting(i)
        if found is None:
            out.append(data[i])
            i += 1
            continue
        end, j = i + len(found[1]), i + 1
        while j < end:  # the replaced bytes run on to the end of any value that starts inside them
            inner = starting(j)
            if inner is not None:
                end = max(end, j + len(inner[1]))
            j += 1
        out += f"<env:{found[0]}>".encode()
        i = end
    return {"bytes": to_bytes(bytes(out))}


def op_decide(inp):
    """§5.1's steps (rule gate.steps) and rule gate.held's conditions. `promotes` is the count
    of the epoch's promotes as it stands when the ticket gets its outcome (rule gate.caps)."""
    p = policy(from_bytes(inp["policy"]))
    k = p["seeds"]
    margin, digits = p["margin"]
    ceiling = p["gain_ceiling"][0]
    best = written_value(inp["best"])
    target, tdir = p["target"]["name"], p["target"]["direction"]
    baselines = {}
    for name, vals in inp["guard_baselines"].items():
        assert len(vals) == k
        baselines[name] = sum((decimal(x)[0] for x in vals), Fraction(0)) / k
    promotes = integer(inp["promotes"])
    checks = inp["checks"]
    runs = [r for scorer in inp["scorers"] for r in scorer]
    values = {}
    complete = all(isinstance(r, dict) for r in runs)
    if complete:
        for s, scorer_runs in zip(p["scorers"], inp["scorers"]):
            for r in scorer_runs:
                for m in s["metrics"]:
                    values.setdefault(m, []).append(decimal(r[m])[0])
    mean = lambda m: sum(values[m], Fraction(0)) / k

    def guards_hold():
        return all(not worse(g["direction"], mean(g["name"]), baselines[g["name"]], g["tolerance"])
                   for g in p["guards"])

    def seeds_better():
        return all(better(tdir, v, best, margin) for v in values[target])

    may = (all(c == "pass" for c in checks) and complete and guards_hold()
           and better(tdir, mean(target), best, margin) and seeds_better()
           and promotes < p["promotions"])

    def result(outcome, step, status, hold=None, b=best):
        return {"outcome": outcome, "hold": hold, "step": step, "best": write_result(b, digits),
                "status": status, "may_rule_promote": may}

    if any(under(t, q) for t in inp["touched_paths"] for q in p["protected_paths"]):
        return result("hold", 1, "pending", "protected-path")
    if "hash-mismatch" in checks or "hash-mismatch" in runs:
        return result("hold", 2, "pending", "hash-mismatch")
    if "error" in checks:
        return result("hold", 3, "pending", "check-error")
    if "error" in runs:
        return result("hold", 3, "pending", "scorer-error")
    if "fail" in checks:
        return result("reject", 4, "reject")
    if not guards_hold():
        return result("reject", 5, "reject")
    if not better(tdir, mean(target), best, margin):
        return result("reject", 6, "reject")
    if better(tdir, mean(target), best, ceiling):
        return result("hold", 7, "pending", "gain-ceiling")
    if not seeds_better():
        return result("inconclusive", 8, "reject")  # GQ7: the agent sees reject
    if promotes < p["promotions"]:
        return result("promote", 9, "promote", b=round_to(mean(target), margin, tdir))
    return result("reject", 10, "reject")


OPERATIONS = {
    "decimal.parse": op_decimal_parse,
    "decimal.mean-round": op_mean_round,
    "policy.check": op_policy_check,
    "submit": op_submit,
    "arguments": op_arguments,
    "budget": op_budget,
    "release.time": op_release_time,
    "release.status": op_release_status,
    "count": op_count,
    "scorer-output": op_scorer_output,
    "scorer-range": op_scorer_range,
    "check-status": op_check_status,
    "path.under": op_path_under,
    "log.verify": op_log_verify,
    "log.head": op_log_head,
    "log.redact": op_log_redact,
    "decide": op_decide,
}


def canonical(v):
    """Text for comparing an expected value with a computed one."""
    if isinstance(v, Num):
        return v.text
    if v is None or isinstance(v, bool):
        return json.dumps(v)
    if isinstance(v, int):
        return str(v)
    if isinstance(v, str):
        return json.dumps(v, ensure_ascii=False)
    if isinstance(v, list):
        return "[" + ",".join(canonical(x) for x in v) + "]"
    assert isinstance(v, dict)
    return "{" + ",".join(f"{canonical(k)}:{canonical(x)}" for k, x in sorted(v.items())) + "}"


def main(argv):
    if len(argv) != 2:
        print(USAGE, file=sys.stderr)
        return 2
    directory = Path(argv[1])
    files = sorted(directory.glob("*.json"))
    if not files:
        print(f"no vector files in {directory}", file=sys.stderr)
        return 1
    total, failures = 0, []
    for path in files:
        try:
            doc = load(path.read_bytes())
        except Refused as e:
            failures.append(f"{path.name}: not a valid vector file: {e}")
            continue
        if not exactly(doc, ["op", "vectors"]) or doc["op"] not in OPERATIONS:
            failures.append(f"{path.name}: unknown operation or bad shape")
            continue
        seen = set()
        for v in doc["vectors"]:
            total += 1
            if not (exactly(v, ["id", "rules", "input", "expected"])
                    or exactly(v, ["id", "rules", "input", "expected", "note"])):
                failures.append(f"{path.name}: a vector with the wrong keys")
                continue
            if v["id"] in seen:
                failures.append(f"{path.name}/{v['id']}: id repeats")
            seen.add(v["id"])
            actual = OPERATIONS[doc["op"]](v["input"])
            if canonical(actual) != canonical(v["expected"]):
                failures.append(f"{path.name}/{v['id']}:\n  expected {canonical(v['expected'])}\n"
                                f"  actual   {canonical(actual)}")
    for f in failures:
        print(f, file=sys.stderr)
    print(f"{total - len(failures)} of {total} vectors match")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
