"""`samantha attach` as an unattended story (Python 3.14): the training demo runs
without Samantha, and the operator brings her in at round 20.

The training program starts with SAMANTHA=off and no key, and its output goes to
run.log, as with nohup. At round 20, `samantha attach PID --log run.log` starts her
there. The log gives her the first 20 rounds, so she flags the starved rare region at
the next one, and fixes it. Then `samantha detach PID` takes her out, and the training
goes on to its last round with her fix.

  python attach_story.py              # about 40 s
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from scripted import PROVIDERS, scripted_env, serve  # noqa: E402
from training_story import EXAMPLE, respond, worth_showing  # noqa: E402

ATTACH_ROUND = 20
ROUNDS = 75


class LogFile:
    """Wait for patterns in a file that a program writes."""

    def __init__(self, path: Path, host: subprocess.Popen) -> None:
        self.path, self.host = path, host

    @property
    def text(self) -> str:
        return self.path.read_text(errors="replace")

    def wait_for(self, pattern: str, timeout: float) -> re.Match[str] | None:
        regex, deadline = re.compile(pattern, re.M), time.monotonic() + timeout
        while True:
            ended = self.host.poll() is not None
            if (match := regex.search(self.text)) or ended:
                return match
            if time.monotonic() > deadline:
                return None
            time.sleep(0.1)


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--live", action="store_true",
                   help="the real model: the provider, key, and model from the "
                        "environment (default: the scripted model)")
    p.add_argument("--provider", choices=PROVIDERS, default="openai",
                   help="the protocol of the scripted model (default openai)")
    p.add_argument("--round-seconds", type=float, default=0.3,
                   help="minimum time per round (default 0.3)")
    p.add_argument("--out", default=str(EXAMPLE / "out" / "attach-story"),
                   help="directory for run.log, history.json, and Samantha's state")
    p.add_argument("--timeout", type=float, default=120, help="seconds to wait for each step")
    args = p.parse_args(argv)
    if not hasattr(sys, "remote_exec"):
        print("samantha attach needs Python 3.14")
        return 2

    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    operator = dict(os.environ, SAMANTHA="act", SAMANTHA_AUTONOMY="goal",
                    SAMANTHA_STATE_DIR=str(out / "state"), PYTHONIOENCODING="utf-8")
    server = None
    if not args.live:
        server = serve(respond, args.provider)
        operator.update(scripted_env(server))
    # The program knows nothing of all this.
    env = {k: v for k, v in os.environ.items()
           if not k.startswith("SAMANTHA") and not k.endswith("_API_KEY")}
    env.update(SAMANTHA="off", PYTHONUNBUFFERED="1", PYTHONIOENCODING="utf-8")

    def samantha(*words: str) -> subprocess.CompletedProcess[str]:
        print(f"$ samantha {' '.join(words)}", flush=True)
        done = subprocess.run(
            [sys.executable, "-m", "samantha", *words], cwd=out, env=operator, text=True,
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        print(done.stdout, flush=True)
        return done

    log = out / "run.log"
    with log.open("w") as stream:
        host = subprocess.Popen(
            [sys.executable, "distill/train.py", "--rounds", str(ROUNDS), "--no-plot",
             "--out", str(out), "--round-seconds", str(args.round_seconds)],
            cwd=EXAMPLE, env=env, stdout=stream, stderr=subprocess.STDOUT)
    program = LogFile(log, host)
    checks: dict[str, bool] = {}
    try:
        started = program.wait_for(rf"^round {ATTACH_ROUND:03d}  fidelity", args.timeout)
        checks["the training runs without Samantha"] = bool(started) and (
            "[samantha]" not in program.text)
        attached = samantha("attach", str(host.pid), "--log", str(log))
        checks["samantha attach started her in the running program"] = (
            attached.returncode == 0
            and f"Connected to Samantha in process {host.pid}" in attached.stdout)
        finding = program.wait_for(r"^\[samantha\] flag: .*fidelity\.rare|"
                                   r"^\[samantha\] (flag|proposal): ", args.timeout)
        checks["she flagged the rare region"] = bool(finding)
        change = program.wait_for(r"^round (\d+)  sampling_weights\.rare changed live",
                                  args.timeout)
        checks["she fixed it in the running program"] = bool(change)
        left = samantha("detach", str(host.pid))
        checks["samantha detach took her out, and her fix stays"] = (
            left.returncode == 0 and "My changes that stay:" in left.stdout)
        gone = program.wait_for(r"^\[samantha\] left: ", 10)
        host.wait(timeout=args.timeout)
        after = program.text[gone.end():] if gone else ""
        checks["the training went on without her to its last round"] = (
            host.returncode == 0 and "\ndone after round" in after
            and "[samantha]" not in after)
    finally:
        if host.poll() is None:
            host.kill()
            host.wait()
        if server:
            server.shutdown()
        print("\n".join(f"host | {x}" for x in program.text.splitlines()
                        if worth_showing(x)), flush=True)

    history = json.loads((out / "history.json").read_text())
    rare = history["fidelity"]["rare"]
    print(f"fidelity/rare: {rare[ATTACH_ROUND]:.3f} at round {ATTACH_ROUND}, "
          f"{rare[-1]:.3f} at the end", flush=True)
    if server:
        checks["fidelity/rare passed 0.9"] = max(rare) >= 0.9
        checks["the scripted model refused no request"] = not server.refused
        print("\n".join(f"refused: {reason}" for reason in server.refused), flush=True)
    for name, ok in checks.items():
        print(f"{'PASS' if ok else 'FAIL'}: {name}", flush=True)
    return 0 if checks and all(checks.values()) else 1


if __name__ == "__main__":
    sys.exit(main())
