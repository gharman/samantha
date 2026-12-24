"""`samantha attach`, `samantha detach`, and the chat command `leave`."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent / "stories"))
from scripted import LABEL  # noqa: E402
from small_host import SmallHost, answers, operation, plan  # noqa: E402

from samantha import _attach  # noqa: E402
from samantha._boot import Config  # noqa: E402

needs_remote_exec = pytest.mark.skipif(
    not hasattr(sys, "remote_exec"), reason="attach needs Python 3.14"
)

# It prints its state on each line, so that a test can see what is left in it.
PROGRAM = """
import logging, os, sys, threading, time

# daemon: speed is fair game within 1-10
speed = 1
OUT, ERR, HANDLERS = sys.stdout, sys.stderr, logging.Logger.callHandlers
log = logging.getLogger("app")


def shout(text):
    return text.upper()


def main():
    n = 0
    while True:
        n += 1
        clean = (sys.stdout is OUT and sys.stderr is ERR
                 and logging.Logger.callHandlers is HANDLERS)
        hers = sorted(t.name for t in threading.enumerate() if "samantha" in t.name)
        env = sorted(k for k in os.environ if k.startswith("SAMANTHA") or k.endswith("_API_KEY"))
        print(f"tick {n} speed={speed} {shout('hey')} clean={clean} "
              f"hers={hers} env={env}", flush=True)
        time.sleep(0.05)


main()
"""


def planner(context: dict[str, Any]) -> dict[str, Any]:
    request = context["operator_request"]
    if context.get("prior_tool_results"):
        return plan("done")
    if "faster" in request:
        return plan("Faster.", operation("set", "module:__main__::speed", 5))
    if "quiet" in request:
        value = {"result_replace": {"HEY": "hush"}}
        return plan("Quiet.", operation("intercept", "module:__main__::shout", value))
    return plan(f"{LABEL} hello")


def host(tmp_path: Path, source: str = PROGRAM, **options: Any) -> SmallHost:
    return SmallHost(tmp_path, source, answers(planner), **options)


def cli(target: SmallHost, *args: str, say: str = "", env: dict[str, str] | None = None,
        python: str = sys.executable) -> subprocess.CompletedProcess[str]:  # fmt: skip
    """The samantha command, in a folder of its own, with the scripted model."""
    cwd = target.folder.parent
    return subprocess.run([python, "-m", "samantha", *args], cwd=cwd, input=say, text=True,
                          env=target.env | (env or {}), capture_output=True, timeout=60)  # fmt: skip


def bare(target: SmallHost) -> SmallHost:
    """The program starts with no Samantha setting and no model key."""
    operator, target.env = target.env, {
        k: v for k, v in target.env.items()
        if not k.startswith("SAMANTHA") and not k.endswith("_KEY")
    }  # fmt: skip
    target.__enter__()
    target.env = operator | {"SAMANTHA": "act"}
    return target


@needs_remote_exec
def test_attach_act_and_leave(tmp_path: Path) -> None:
    target = bare(host(tmp_path))
    try:
        target.wait_for(r"^tick 5 speed=1 HEY clean=True hers=\[\] env=\[\]")
        pid = str(target.process.pid)
        chat = subprocess.Popen(
            [sys.executable, "-u", "-m", "samantha", "attach", pid], cwd=tmp_path,
            env=target.env, text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        )  # fmt: skip
        assert chat.stdin and chat.stdout
        chat.stdin.write("go faster\nbe quiet\n")
        chat.stdin.flush()
        target.wait_for(r"^tick \d+ speed=5 hush clean=False hers=\[.+\] env=\[\]")
        said, _ = chat.communicate("leave\n", timeout=30)
        assert chat.returncode == 0, said
        assert f"Connected to Samantha in process {pid}" in said
        assert "Mode: act" in said
        assert "I left process" in said
        stay, undone = said.split("Undone, because they do not work without me:")
        assert "set module:__main__::speed" in stay.split("My changes that stay:")[1]
        assert "intercept module:__main__::shout" in undone
        target.wait_for(r"source: app\.py · files inventoried: 2")
        target.wait_for(r"credentials: from samantha attach")
        # And she is gone, with the value that she set still there.
        target.wait_for(r"left: the program keeps running")
        target.wait_for(r"^tick \d+ speed=5 HEY clean=True hers=\[\] env=\[\]")
        assert target.process.poll() is None
        assert not list((target.runtime / "samantha").iterdir())
        # A second time, in the same process, and out with the other command.
        again = cli(target, "attach", pid, say="hello\n")
        assert again.returncode == 0, again.stdout + again.stderr
        assert f"{LABEL} hello" in again.stdout
        assert f"already in process {pid}" in cli(target, "attach", pid).stdout
        out = cli(target, "detach", pid)
        assert out.returncode == 0 and "I left process" in out.stdout, out.stdout
        seen = len(target.output.text)
        time.sleep(0.5)
        assert "clean=True hers=[] env=[]" in target.output.text[seen:]
        assert cli(target, "detach", pid).returncode == 1
    finally:
        target.__exit__()
    assert target.server.refused == []


@needs_remote_exec
def test_attach_reads_the_log_and_the_live_state(tmp_path: Path) -> None:
    source = PROGRAM.replace("def main():", "def main(batch=32):")
    prompts: list[str] = []

    def respond(body: dict[str, Any]) -> dict[str, Any]:
        prompts.append(body["input"][0]["content"])
        return answers(planner)(body)

    target = bare(SmallHost(tmp_path, source, respond))
    log = tmp_path / "run.log"
    # 25 flat points under their target: with the next line, that is a gap.
    log.write_text("".join(f"step {i} score: 0.5 (target 0.9)\n" for i in range(25)))
    try:
        target.wait_for(r"^tick 3 ")
        done = cli(target, "attach", str(target.process.pid), "--log", "run.log")
        assert done.returncode == 0, done.stdout + done.stderr
        target.wait_for(r"history: 25 lines from .*run\.log")
        target.wait_for("cold-start analysis ready")
    finally:
        target.__exit__()
    cold = next(p for p in prompts if "cold_start_program_analysis" in p)
    late = json.loads(cold[cold.index('{"task"') :])["joined_late"]
    assert late["end_of_log_file"][-1] == "step 24 score: 0.5 (target 0.9)"
    batch = next(row for row in late["live_state"] if row["path"].endswith("::batch"))
    assert batch["path"].startswith("frame:") and "32" in str(batch)
    assert any('{"event": "gap"' in p for p in prompts)
    theory = next((tmp_path / "state").glob("*/model.md")).read_text()
    assert "Samantha was attached at" in theory and "run.log" in theory


@needs_remote_exec
def test_attach_waits_for_the_main_thread(tmp_path: Path) -> None:
    busy = "import time\nprint('busy', flush=True)\ntime.sleep(6)\nprint('awake', flush=True)\ntime.sleep(60)\n"
    target = bare(host(tmp_path, busy))
    try:
        target.wait_for("busy")
        pid = str(target.process.pid)
        done = cli(target, "attach", pid, "--wait", "1")
        assert done.returncode == 1
        assert "its main thread is in a long call" in done.stdout
        # Nobody waits for her now, so she does not start when the sleep is over.
        target.wait_for("awake")
        time.sleep(1)
        assert "[samantha]" not in target.output.text
    finally:
        target.__exit__()


@needs_remote_exec
def test_attach_refusals(tmp_path: Path) -> None:
    target = host(tmp_path)
    target.env["PYTHON_DISABLE_REMOTE_DEBUG"] = "1"
    bare(target)
    del target.env["PYTHON_DISABLE_REMOTE_DEBUG"]
    sleeper = subprocess.Popen(["sleep", "60"])
    try:
        target.wait_for(r"^tick 2 ")
        pid = str(target.process.pid)
        cases = [
            ((pid,), {}, "remote debugging off (PYTHON_DISABLE_REMOTE_DEBUG"),
            ((str(sleeper.pid),), {}, "it is not a Python 3."),
            (("999999999",), {}, "there is no process 999999999"),
            ((pid, "--log", "none.log"), {}, "no such file"),
            ((pid,), {"SAMANTHA": "off"}, "SAMANTHA=off in your settings"),
        ]
        for args, env, expected in cases:
            done = cli(target, "attach", *args, env=env)
            assert done.returncode == 1 and expected in done.stdout, done.stdout + done.stderr
        assert "[samantha]" not in target.output.text
    finally:
        sleeper.kill()
        sleeper.wait()
        target.__exit__()


@needs_remote_exec
def test_attach_says_how_to_install_samantha_in_the_program(tmp_path: Path) -> None:
    # -S -E: this interpreter without its site-packages and PYTHONPATH.
    target = host(tmp_path)
    program = subprocess.Popen([sys.executable, "-S", "-E", "-c",
                                "import time\nwhile True: time.sleep(0.05)"])  # fmt: skip
    try:
        time.sleep(0.5)
        done = cli(target, "attach", str(program.pid))
        assert done.returncode == 1, done.stdout + done.stderr
        assert "cannot import samantha" in done.stdout
        assert "-m pip install samantha" in done.stdout
        assert program.poll() is None
    finally:
        program.kill()
        program.wait()
        target.server.shutdown()


def test_attach_needs_python_3_14(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delattr(sys, "remote_exec", raising=False)
    with pytest.raises(_attach.AttachError, match="needs Python 3.14 or newer"):
        _attach.attach(os.getpid())


def test_attach_is_for_the_programs_own_user(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("HOME", "/nowhere")
    monkeypatch.setattr(os, "geteuid", lambda: 1000)
    assert _attach._operator_for(1, owner=1000) is None
    with pytest.raises(_attach.AttachError, match="another user"):
        _attach._operator_for(1, owner=0)
    # root is another user too, unless it is the program's user with sudo.
    monkeypatch.setattr(os, "geteuid", lambda: 0)
    monkeypatch.delenv("SUDO_UID", raising=False)
    with pytest.raises(_attach.AttachError, match="another user"):
        _attach._operator_for(1, owner=1)
    monkeypatch.setenv("SUDO_UID", "1")
    assert _attach._operator_for(1, owner=1) == 1
    assert os.environ["HOME"] != "/nowhere"


def test_a_refused_attach_names_sudo(monkeypatch: pytest.MonkeyPatch) -> None:
    def refuse(pid: int, script: str) -> None:
        raise PermissionError(1, "Operation not permitted")

    monkeypatch.setattr(sys, "remote_exec", refuse, raising=False)
    with pytest.raises(_attach.AttachError, match=r"ptrace_scope=1.*sudo -E .* attach 42"):
        _attach._remote_exec(42, Path("boot.py"))


def test_the_operators_model_settings_go_together(monkeypatch: pytest.MonkeyPatch) -> None:
    # The program's own key and address are not mixed with the operator's.
    monkeypatch.setenv("OPENAI_API_KEY", "sk-of-the-program")
    monkeypatch.setenv("SAMANTHA_BASE_URL", "https://proxy.example/v1")
    monkeypatch.setenv("SAMANTHA_GOAL", "of the program")
    given = {"SAMANTHA": "act", "ANTHROPIC_API_KEY": "sk-ant-of-the-operator"}
    config = Config.resolve(_settings=given)
    assert (config.provider, config.api_key) == ("anthropic", "sk-ant-of-the-operator")
    assert config.base_url == "https://api.anthropic.com"
    assert (config.mode, config.goal) == ("act", "of the program")
    # An operator with no model settings uses the program's.
    config = Config.resolve(_settings={"SAMANTHA": "advise"})
    assert config.api_key == "sk-of-the-program"
    assert config.base_url == "https://proxy.example/v1"


def test_leave_after_an_import_and_a_stream_that_the_program_replaced(tmp_path: Path) -> None:
    # No attach here, so this runs on every Python. The program wraps stdout after her
    # tap, and keeps a logging handler on the tapped stream: both must still work.
    source = """
import samantha
import io, logging, os, sys, time

class Upper(io.TextIOBase):
    def __init__(self, inner): self.inner = inner
    def write(self, text): return self.inner.write(text.upper())
    def flush(self): self.inner.flush()

logging.basicConfig(stream=sys.stderr, format="%(message)s")
sys.stdout = mine = Upper(sys.stdout)
n = 0
while not os.path.exists("stop"):
    n += 1
    print(f"line {n} mine={sys.stdout is mine}", flush=True)
    logging.warning("logged %d", n)
    time.sleep(0.05)
"""
    with host(tmp_path, source, SAMANTHA="act") as target:
        target.wait_for("cold-start analysis ready")
        reply = target.ask("leave")
        assert reply.startswith(f"I left process {target.process.pid}"), reply
        seen = len(target.output.text)
        time.sleep(0.6)
        after = target.output.text[seen:]
        assert "MINE=TRUE" in after and "logged" in after
        assert target.process.poll() is None
        rows = len(target.journal("observation"))
        time.sleep(0.3)
        assert len(target.journal("observation")) == rows
        (target.folder / "stop").touch()
        assert target.process.wait(timeout=10) == 0  # she is not in its exit either


def test_other_terminals_hear_that_she_left(tmp_path: Path) -> None:
    source = "import samantha, time\nprint('up', flush=True)\ntime.sleep(60)\n"
    with host(tmp_path, source, SAMANTHA="act") as target:
        target.wait_for("cold-start analysis ready")
        other = subprocess.Popen(
            [sys.executable, "-m", "samantha", "--pid", str(target.process.pid)],
            env=target.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        )  # fmt: skip
        time.sleep(1)
        assert cli(target, "detach", str(target.process.pid)).returncode == 0
        out, _ = other.communicate("are you there?\n", timeout=30)
        assert f"I left process {target.process.pid}. The program keeps running" in out
        assert "detached" not in out
