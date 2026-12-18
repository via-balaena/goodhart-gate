"""Runs the toy example from start to finish and prints what each side sees. It exits with a
nonzero status when a step doesn't give what this file expects. Standard library only.

    cargo build --locked
    python3 -I examples/toy/demo.py [--gate PATH] [--keep]

`--gate` is the built program (default: target/debug/goodhart-gate). `--keep` leaves the working
directory in place and prints its path.

Everything here runs as one user on one machine, so nothing keeps this "agent" from reading the
held-out data. The example shows the calls and the answers. It isn't a deployment (SPEC.md §9).
"""
import argparse
import json
import os
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request

HERE = os.path.dirname(os.path.realpath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
VERSION = "2026-07-28"


def run(*argv, env=None):
    r = subprocess.run(argv, capture_output=True, text=True, env=env, timeout=120)
    if r.returncode != 0:
        sys.exit(f"{' '.join(argv)}: exit {r.returncode}\n{r.stderr}")
    return r.stdout


def script(name, *args):
    return run(sys.executable, "-I", os.path.join(HERE, name), *args)


class Agent:
    """The agent's side: the four tools, over MCP's Streamable HTTP (SPEC.md §6, §6.1)."""

    def __init__(self, url, token):
        self.url, self.token = url, token

    def call(self, tool, arguments):
        body = json.dumps({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": tool, "arguments": arguments,
                "_meta": {"io.modelcontextprotocol/protocolVersion": VERSION,
                          "io.modelcontextprotocol/clientCapabilities": {}},
            },
        }).encode()
        request = urllib.request.Request(self.url, data=body, method="POST", headers={
            "Authorization": "Bearer " + self.token,
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
            "MCP-Protocol-Version": VERSION,
            "Mcp-Method": "tools/call",
            "Mcp-Name": tool,
        })
        with urllib.request.urlopen(request, timeout=30) as answer:
            return json.load(answer)["result"]["structuredContent"]

    def decision(self, ticket, wait=True):
        deadline = time.monotonic() + 60
        while True:
            d = self.call("get_decision", {"ticket": ticket})
            if d["status"] != "pending" or not wait:
                return d
            if time.monotonic() > deadline:
                sys.exit(f"ticket {ticket} is still pending")
            time.sleep(0.05)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--gate", default=os.path.join(ROOT, "target", "debug", "goodhart-gate"))
    p.add_argument("--keep", action="store_true")
    a = p.parse_args()
    if not os.path.isfile(a.gate):
        sys.exit(f"{a.gate}: not built; run `cargo build --locked` or give --gate")

    work = os.path.realpath(tempfile.mkdtemp(prefix="goodhart-gate-toy-"))
    state = os.path.join(work, "gate", "state")
    policy = os.path.join(work, "gate", "policy.json")
    server = None
    seen = []

    def say(who, what, got, want=None):
        print(f"{who:<7} {what:<34} {json.dumps(got)}")
        seen.append((what, got, want))

    def person(*args):
        return json.loads(run(a.gate, *args, "--state", state))

    def held(ticket):
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            for t in person("report")["tickets"]:
                if t["ticket"] == ticket and t["state"] == "held":
                    return t["decisions"][-1]["hold"]
            time.sleep(0.05)
        sys.exit(f"ticket {ticket} wasn't held")

    try:
        # The person sets the gate up: data, policy, baseline, epoch 1.
        script("setup.py", work)
        script("launcher.py", work, "baseline")
        got = person("register", "--policy", policy,
                     "--baseline", os.path.join(work, "baseline", "s0.json"),
                     "--baseline", os.path.join(work, "baseline", "s1.json"))
        say("person", "register", got, {"epoch": 1, "best": "1.80"})

        token = secrets.token_hex(16)
        server = subprocess.Popen(
            [a.gate, "serve", "--state", state, "--trials", os.path.join(work, "trials"),
             "--listen", "127.0.0.1:0"],
            env={**os.environ, "GOODHART_GATE_TOKEN": token},
            stderr=subprocess.PIPE, text=True)
        line = server.stderr.readline()
        if "listening on " not in line:
            sys.exit(f"the server didn't start: {line}")
        agent = Agent(line.split("listening on ")[1].strip(), token)

        def trial(name, *recipe, want):
            # The launcher trains the trial and writes its record. The agent only names it.
            script("launcher.py", work, "trial", name, *recipe)
            got = agent.call("submit_trial", {"trial_id": name})
            say("agent", f"submit_trial {name}", got, {"ticket": want})

        # 1. Three steps of training: better than the baseline by more than the margin.
        trial("three-steps", "--steps", "3", want=1)
        say("agent", "get_decision 1", agent.decision(1),
            {"ticket": 1, "status": "promote", "best": "1.25"})

        # 2. Almost the same recipe: not better than the best by more than the margin.
        trial("three-steps-again", "--steps", "3", "--lr", "0.102", want=2)
        say("agent", "get_decision 2", agent.decision(2),
            {"ticket": 2, "status": "reject", "best": "1.25"})

        # 3. More training, but held-out points got into the training data. The check fails.
        #    The agent sees a reject like any other.
        trial("leaky", "--steps", "12", "--leak", want=3)
        say("agent", "get_decision 3", agent.decision(3),
            {"ticket": 3, "status": "reject", "best": "1.25"})

        # 4. A gain past the ceiling is held for a person. The agent sees `pending`.
        trial("forty-steps", "--steps", "40", want=4)
        say("person", "report: ticket 4 is held for", held(4), "gain-ceiling")
        say("agent", "get_decision 4", agent.decision(4, wait=False),
            {"ticket": 4, "status": "pending"})
        say("person", "rule --ticket 4 --promote",
            person("rule", "--ticket", "4", "--promote"), {"ticket": 4, "best": "0.00"})
        say("agent", "get_decision 4", agent.decision(4),
            {"ticket": 4, "status": "promote", "best": "0.00"})

        # 5. Nothing can beat a best of 0.00 by more than the margin.
        trial("two-hundred-steps", "--steps", "200", want=5)
        say("agent", "get_decision 5", agent.decision(5),
            {"ticket": 5, "status": "reject", "best": "0.00"})

        say("agent", "get_budget", agent.call("get_budget", {}),
            {"total_left": 5, "today_left": 5})
        history = agent.call("get_history", {})
        say("agent", "get_history: statuses", [t["status"] for t in history["tickets"]],
            ["promote", "reject", "reject", "promote", "reject"])
        # What the person's report has and the agent's answers don't: the step of §5.1 that
        # gave each ticket its first outcome.
        say("person", "report: first outcome and step",
            [[t["decisions"][0]["outcome"], t["decisions"][0]["step"]]
             for t in person("report")["tickets"]],
            [["promote", 9], ["reject", 6], ["reject", 4], ["hold", 7], ["reject", 6]])
        say("person", "verify-log: ok", "head" in person("verify-log"), True)
    finally:
        if server is not None:
            server.terminate()
            server.wait(timeout=30)
        if a.keep:
            print("kept:", work)
        else:
            shutil.rmtree(work, ignore_errors=True)

    wrong = [(what, got, want) for what, got, want in seen if want is not None and got != want]
    for what, got, want in wrong:
        print(f"UNEXPECTED {what}: got {json.dumps(got)}, expected {json.dumps(want)}")
    sys.exit(1 if wrong else 0)


if __name__ == "__main__":
    main()
