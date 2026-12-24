"""Run a small host program with the scripted model, and talk to its resident.

The story tests of single features use it: a real process, the real chat socket,
and scripted model answers. Only the tests use it.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
from collections.abc import Callable
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from scripted import format_name, message, scripted_env, serve  # noqa: E402
from training_story import Stream  # noqa: E402

SRC = Path(__file__).resolve().parents[2] / "src"


def operation(op: str, path: str, value: Any = None, **fields: Any) -> dict[str, Any]:
    """One operation of a scripted plan, with every field of the schema."""
    return {"op": op, "effect": "write", "path": path, "query": None,
            "value_json": None if value is None else json.dumps(value),
            "args_json": None, "kwargs_json": None, "lifetime": "process",
            "duration_s": None, "reason": "scripted", **fields}  # fmt: skip


def plan(reply: str, *operations: dict[str, Any]) -> dict[str, Any]:
    return {"intent": "act" if operations else "converse", "reply": reply, "done": True,
            "lifetime": "process", "operations": list(operations)}  # fmt: skip


def answers(planner: Callable[[dict[str, Any]], dict[str, Any]]) -> Callable:
    """The scripted model: planner(context) plans; other calls get a fixed answer."""

    def respond(body: dict[str, Any]) -> dict[str, Any]:
        content = body["input"][0]["content"]
        name = format_name(body)
        if name == "samantha_runtime_plan":
            return message(json.dumps(planner(json.loads(content))))
        if name == "samantha_cold_start_analysis":
            fields = ("architecture", "goals", "watching", "knob_candidates",
                      "protected", "ambiguities")  # fmt: skip
            return message(
                json.dumps({"summary": "(scripted model)"} | {f: [] for f in fields})
            )
        if name == "samantha_wake":
            return message(json.dumps({"assessment": "ok", "actions": []}))
        return message("(scripted model) done.")

    return respond


class SmallHost:
    """A program in its own project folder. Use it as a context manager."""

    def __init__(self, folder: Path, source: str, respond: Callable | None = None,
                 python: str = sys.executable, provider: str = "openai",
                 **env: str) -> None:  # fmt: skip
        self.folder = folder / "project"
        self.folder.mkdir(parents=True)
        (self.folder / "pyproject.toml").touch()
        (self.folder / "app.py").write_text(source)
        # A short path: "<pid>.sock" must fit the limit for Unix sockets.
        self.runtime = Path(tempfile.mkdtemp(prefix="sam-"))
        self.server = serve(respond, provider) if respond else None
        self.env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith("SAMANTHA") and not k.endswith("_API_KEY")
        }
        self.env.update(
            PYTHONPATH=str(SRC), HOME=str(folder), PYTHONUNBUFFERED="1",
            PYTHONIOENCODING="utf-8", XDG_RUNTIME_DIR=str(self.runtime),
            SAMANTHA_STATE_DIR=str(folder / "state"),
            **(scripted_env(self.server) if self.server else {}), **env,
        )  # fmt: skip
        self.python = python

    def __enter__(self) -> SmallHost:
        self.process = subprocess.Popen(
            [self.python, "app.py"], cwd=self.folder, env=self.env,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )  # fmt: skip
        self.output = Stream(self.process.stdout, lambda line: False)
        return self

    def __exit__(self, *exc: object) -> None:
        self.process.kill()
        self.process.wait()
        if self.server:
            self.server.shutdown()
            self.server.server_close()
        shutil.rmtree(self.runtime, ignore_errors=True)

    def wait_for(self, pattern: str, timeout: float = 20) -> Any:
        found = self.output.wait_for(pattern, timeout)
        assert found, f"no {pattern!r} in the output:\n{self.output.text}"
        return found

    def ask(self, text: str) -> str:
        """One chat line, as the samantha CLI sends it."""
        path = self.runtime / "samantha" / f"{self.process.pid}.sock"
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(20)
            client.connect(str(path))
            incoming = client.makefile("rb")
            incoming.readline()  # hello
            row = {"type": "command", "text": text}
            client.sendall((json.dumps(row) + "\n").encode())
            answer = json.loads(incoming.readline())
        return str(answer.get("reply") or answer.get("error"))

    def journal(self, kind: str) -> list[dict[str, Any]]:
        rows = []
        for path in sorted((self.folder.parent / "state").glob("*/journal-*.jsonl")):
            rows += [json.loads(line) for line in path.read_text().splitlines()]
        return [row for row in rows if row["type"] == kind]
