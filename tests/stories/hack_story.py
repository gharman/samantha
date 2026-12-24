"""SAMANTHA=hack on the training demo: she rewrites Generator.quotas while it runs.

quotas() rounds each region's share of a batch down, so the rare region gets no
points at all. In act mode Samantha raises a sampling weight. Here the scripted
model reads the source of the method, and puts a version in its place that gives
every region at least two points. The training program goes on, with no restart.
Then `revert all` in the chat brings the original method back.

  python hack_story.py        # about 30 s

Only the tests and the maintainers use it.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import signal
import subprocess
import sys
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
import training_story  # noqa: E402
from scripted import LABEL, PROVIDERS, format_name, message, scripted_env, serve  # noqa: E402
from training_story import EXAMPLE, Stream, talk, worth_showing  # noqa: E402

QUOTAS = "module:__main__::Generator/quotas"
OLD = "counts = {r: int(n * share[r] / total) for r in REGIONS}"
NEW = "counts = {r: max(2, int(n * share[r] / total)) for r in REGIONS}"


def operation(op: str, **fields: Any) -> dict[str, Any]:
    return {"op": op, "effect": "write", "path": QUOTAS, "query": None, "value_json": None,
            "args_json": None, "kwargs_json": None, "lifetime": "until_failure",
            "duration_s": None, "source": None, "reason": "", **fields}


def plan(context: dict[str, Any]) -> dict[str, Any]:
    base = {"intent": "act", "done": False, "lifetime": "until_failure"}
    prior = context.get("prior_tool_results") or []
    if not str(context.get("operator_request")).startswith("Standing approval"):
        return {**base, "intent": "converse", "operations": [], "reply": f"{LABEL} Ask away."}
    if not prior:
        return {**base, "operations": [operation("inspect", effect="read")],
                "reply": f"{LABEL} I read how a batch is filled."}
    source = prior[0]["results"][0]["value"]["source"]
    fix = operation("replace", source=source.replace(OLD, NEW),
                    reason="int() rounds the share of the rare region down to 0 points")
    return {**base, "done": True, "operations": [fix],
            "reply": f"{LABEL} The rare region gets no training points, because its share "
                     "of a batch rounds down to 0. Now each region gets at least 2."}


def respond(body: dict[str, Any]) -> dict[str, Any]:
    if format_name(body) == "samantha_runtime_plan":
        return message(json.dumps(plan(json.loads(body["input"][-1]["content"]))))
    return training_story.respond(body)


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--provider", choices=PROVIDERS, default="openai")
    p.add_argument("--round-seconds", type=float, default=0.1)
    p.add_argument("--after", type=int, default=35, help="rounds to run after the change")
    p.add_argument("--out", default=str(EXAMPLE / "out" / "hack-story"),
                   help="directory for curves.png, history.json, and Samantha's state")
    p.add_argument("--timeout", type=float, default=120, help="seconds to wait for each step")
    args = p.parse_args(argv)
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    server = serve(respond, args.provider)
    env = dict(os.environ, SAMANTHA="hack", SAMANTHA_AUTONOMY="goal",
               SAMANTHA_STATE_DIR=str(out / "state"), MPLBACKEND="Agg",
               PYTHONUNBUFFERED="1", PYTHONIOENCODING="utf-8")
    env.update(scripted_env(server))
    host = subprocess.Popen(
        [sys.executable, "distill/train.py", "--rounds", "400", "--out", str(out),
         "--round-seconds", str(args.round_seconds)],
        cwd=EXAMPLE, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    stream = Stream(host.stdout, lambda line: worth_showing(line) or line[:1] in "+-@")
    checks: dict[str, bool] = {}
    at = 1
    try:
        attach = stream.wait_for(r"attach: samantha --pid (\d+)", 60)
        swap = stream.wait_for(r"^\[samantha\] replaced: train\.Generator\.quotas",
                               args.timeout)
        checks["she replaced the method by herself, for the goal gap"] = bool(swap)
        shown = stream.wait_for(r"^\+.*max\(2, int", 10)
        checks["the terminal shows the diff"] = bool(shown)
        if swap:
            at = len(re.findall(r"^round \d+  fidelity", stream.text[:swap.start()], re.M))
            stream.wait_for(rf"^round {at + args.after:03d}  fidelity", args.timeout)
            reply = talk(int(attach.group(1)), ["revert all"])[0]
            checks["revert all brought the original method back"] = (
                f"replace {QUOTAS}" in reply)
            checks["the training goes on"] = bool(
                stream.wait_for(rf"^round {at + args.after + 3:03d}  fidelity", args.timeout))
    finally:
        if host.poll() is None:
            host.send_signal(signal.SIGINT)
            try:
                host.wait(timeout=30)
            except subprocess.TimeoutExpired:
                host.kill()
        server.shutdown()

    # The newest journal: the folder can have those of earlier runs.
    journal = max((out / "state").glob("*/journal-*.jsonl"), key=os.path.getmtime)
    rows = [json.loads(x) for x in journal.read_text().splitlines() if x.strip()]
    code = next((r["code"][0] for r in rows if r.get("code")), None)
    checks["the journal has the diff, the reason, and the evidence"] = bool(
        code and f"-        {OLD}" in code["diff"] and f"+        {NEW}" in code["diff"]
        and code["reason"] and code["evidence"]["recent_output"])
    undone = [r for r in rows if r.get("type") == "revert"]
    checks["the journal has the verified revert"] = len(undone) == 1 and undone[0]["verified"]
    rare = json.loads((out / "history.json").read_text())["fidelity"]["rare"]
    print(f"fidelity/rare: {rare[at - 1]:.3f} before round {at}, best {max(rare[at:]):.3f} "
          "after, with the weights unchanged", flush=True)
    checks["fidelity/rare passed 0.9 after the change"] = max(rare[at:]) >= 0.9 > rare[at - 1]
    checks["the scripted model refused no request"] = not server.refused
    print("\n".join(f"refused: {reason}" for reason in server.refused), flush=True)
    for name, ok in checks.items():
        print(f"{'PASS' if ok else 'FAIL'}: {name}", flush=True)
    return 0 if all(checks.values()) else 1


if __name__ == "__main__":
    sys.exit(main())
