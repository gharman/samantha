"""Start Samantha in a program that is already running, and take her out again.

`samantha attach PID` runs attach() in the operator's terminal. It writes two files in
a private folder, BOOT and the operator's settings, and asks Python to run BOOT in the
target (sys.remote_exec, Python 3.14). BOOT imports samantha there and calls join().
After that she is the same resident as after `import samantha`.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any

# How long to wait for the target to run BOOT, and when to say what it waits for.
WAIT_S = 60.0
SAY_AFTER_S = 3.0

# It runs in the target, in the main thread, between two instructions of the program.
# The program can hold a lock there, so the work is done in a thread of its own. The
# settings can have a key: the file is gone before anything else happens.
BOOT = '''
def _samantha_boot(folder):
    import threading

    def run():
        import importlib, json, os, sys

        try:
            with open(os.path.join(folder, "settings.json")) as stream:
                request = json.load(stream)
        except OSError:
            import shutil

            shutil.rmtree(folder, ignore_errors=True)
            return  # the operator did not wait for this
        os.unlink(os.path.join(folder, "settings.json"))
        report = {"python": sys.executable}
        sys._samantha_attach = True  # samantha/__init__.py: do not start by import
        try:
            importlib.invalidate_caches()
            from samantha._attach import join

            report.update(join(request))
        except ModuleNotFoundError as error:
            report.update(missing=error.name, error=str(error))
        except BaseException as error:
            report.update(error=f"{type(error).__name__}: {error}")
        finally:
            del sys._samantha_attach
        path = os.path.join(folder, "report.json")
        with open(path + ".tmp", "w") as stream:
            json.dump(report, stream)
        os.replace(path + ".tmp", path)

    threading.Thread(target=run, name="samantha-attach", daemon=True).start()
'''


class AttachError(Exception):
    """Why she is not in the program, for the operator."""


# --- in the target ------------------------------------------------------------


def join(request: dict[str, Any]) -> dict[str, Any]:
    """Start the resident in this process, with the operator's settings."""
    from . import _boot

    already = _boot.resident()
    current = already or _boot.arm(_entry(), attach=request)
    if current is None:
        return {"error": "SAMANTHA=off"}
    chat = getattr(current, "chat", None)
    if chat is None or not chat.running:
        return {"error": "her chat did not start; see the program's terminal"}
    return {"already": already is not None, "socket": str(chat.path)}


def _entry() -> str | None:
    """The program's own code: its main file. When that is a tool in an environment
    (`gunicorn app`), the first project file that the main thread runs."""
    from . import _application_entry, _in_environment

    main = getattr(sys.modules.get("__main__"), "__file__", None)
    if main and Path(main).is_file() and not _in_environment(Path(main).resolve()):
        return main
    frame = sys._current_frames().get(threading.main_thread().ident or 0)
    running: list[str] = []
    while frame:
        running.insert(0, frame.f_code.co_filename)
        frame = frame.f_back
    return _application_entry(running)


# --- in the operator's terminal -------------------------------------------------


def attach(pid: int, log: str | None = None, wait: float = WAIT_S) -> Path:
    """Start her in process pid; returns the path of her chat socket."""
    if not hasattr(sys, "remote_exec"):
        version = ".".join(map(str, sys.version_info[:2]))
        raise AttachError(
            f"attach needs Python 3.14 or newer, here and in the program; this is "
            f"Python {version}. In Python 3.12 and 3.13, put `import samantha` in the "
            "program and start it again."
        )
    history = Path(log).expanduser().resolve() if log else None
    if history and not history.is_file():
        raise AttachError(f"--log {log}: no such file")
    owner = _owner(pid)
    become = _operator_for(pid, owner)
    from .cli import runtime_dir

    if become is not None:
        os.seteuid(become)  # each file belongs to the program's user
    runtime = runtime_dir()
    chat = runtime / f"{pid}.sock"
    if _answers(chat):
        print(f"Samantha is already in process {pid}.")
        _stay(become)
        return chat
    request = {
        "settings": _settings(),
        "runtime": str(runtime),
        "log": str(history) if history else None,
    }
    folder = Path(tempfile.mkdtemp(prefix="samantha-attach-"))  # mode 0700
    late = False
    try:
        (folder / "boot.py").write_text(f"{BOOT}\n_samantha_boot({str(folder)!r})\n")
        settings = folder / "settings.json"
        with open(os.open(settings, os.O_CREAT | os.O_WRONLY, 0o600), "w") as stream:
            json.dump(request, stream)
        if become is not None:
            os.seteuid(0)
        _remote_exec(pid, folder / "boot.py")
        _stay(become)
        late = True
        report = _wait_for(pid, folder / "report.json", wait)
        late = False
    finally:
        if late:
            # The program can still run BOOT later. Without settings it does nothing.
            (folder / "settings.json").unlink(missing_ok=True)
        else:
            shutil.rmtree(folder, ignore_errors=True)
    if report.get("missing") in {"samantha", "samantha._attach"}:
        python = report["python"]
        raise AttachError(
            f"the program's Python cannot import samantha ({report['error']}). Install "
            f"this version there: {python} -m pip install samantha. Then attach again; "
            "the program does not have to stop."
        )
    if report.get("error"):
        raise AttachError(f"she did not start in process {pid}: {report['error']}")
    if report["already"]:
        print(f"Samantha is already in process {pid}.")
    return Path(report["socket"])


def _settings() -> dict[str, str]:
    """The operator's settings: the environment, then .env in the current folder."""
    from ._boot import _dotenv_key_allowed, _load_dotenv

    settings = _load_dotenv(Path.cwd())[1]
    settings.update({k: v for k, v in os.environ.items() if _dotenv_key_allowed(k)})
    mode = settings.setdefault("SAMANTHA", "advise")
    if mode == "off":
        raise AttachError("SAMANTHA=off in your settings; set observe, advise, or act")
    if state := settings.get("SAMANTHA_STATE_DIR"):
        settings["SAMANTHA_STATE_DIR"] = str(Path.cwd() / state)
    return settings


def _owner(pid: int) -> int:
    """The user that process pid runs as."""
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("Uid:"):
                return int(line.split()[2])  # the effective user
    except OSError:
        pass
    if not Path("/proc/self/status").exists():  # macOS
        found = subprocess.run(
            ["ps", "-o", "uid=", "-p", str(pid)], capture_output=True, text=True
        )
        if found.stdout.strip():
            return int(found.stdout)
    raise AttachError(f"there is no process {pid}")


def _operator_for(pid: int, owner: int) -> int | None:
    """Check that the operator may attach: they are the program's user. With sudo,
    which some systems need for remote_exec, returns that user's id."""
    me = os.geteuid()
    if owner == me:
        return None
    if me == 0 and os.getenv("SUDO_UID") == str(owner):
        import pwd

        # sudo can change these; her files belong in the user's own places.
        os.environ["HOME"] = pwd.getpwuid(owner).pw_dir
        session = Path(f"/run/user/{owner}")
        if "XDG_RUNTIME_DIR" not in os.environ and session.is_dir():
            os.environ["XDG_RUNTIME_DIR"] = str(session)
        return owner
    raise AttachError(
        f"process {pid} belongs to another user (uid {owner}, you are {me}). Attach "
        "as the user who runs the program."
    )


def _stay(user: int | None) -> None:
    """After the one step that needed root: be the program's user for good."""
    if user is None:
        return
    os.seteuid(0)
    os.setgroups([])
    os.setgid(int(os.getenv("SUDO_GID") or os.getgid()))
    os.setuid(user)


def _remote_exec(pid: int, script: Path) -> None:
    version = ".".join(map(str, sys.version_info[:2]))
    try:
        sys.remote_exec(pid, str(script))
    except PermissionError as exc:
        command = Path(sys.argv[0]).resolve()
        raise AttachError(
            f"the system does not let you attach to process {pid} ({exc}). macOS "
            "always asks for root, and so does Linux with kernel.yama.ptrace_scope=1 "
            f"(Ubuntu's default). Try: sudo -E {command} attach {pid}"
        ) from exc
    except ProcessLookupError as exc:
        raise AttachError(f"there is no process {pid}") from exc
    except (RuntimeError, OSError) as exc:
        text = str(exc)
        if "not enabled in the remote process" in text:
            why = (
                "it was started with remote debugging off (PYTHON_DISABLE_REMOTE_DEBUG "
                "or -X disable-remote-debug), or its Python was built without it"
            )
        elif "to a Python" in text:
            why = (
                f"it runs another Python version ({text}). Python 3.12 and 3.13 cannot "
                "do this. For 3.14 or newer, run samantha with the program's version"
            )
        elif "PyRuntime" in text:
            why = (
                f"it is not a Python {version} program ({text}). Attach does not work in "
                "Python 3.12 and 3.13"
            )
        else:
            why = text
        raise AttachError(f"cannot attach to process {pid}: {why}") from exc


def _wait_for(pid: int, report: Path, wait: float) -> dict[str, Any]:
    started, said = time.monotonic(), False
    while time.monotonic() - started < wait:
        if report.exists():
            return json.loads(report.read_text())
        try:
            _owner(pid)
        except AttachError:
            raise AttachError(f"process {pid} ended before she started") from None
        if not said and time.monotonic() - started > SAY_AFTER_S:
            said = True
            print(
                f"Waiting for process {pid}: she can start when its main thread runs "
                "Python code again (it is in a long call now). Ctrl-C to stop waiting.",
                flush=True,
            )
        time.sleep(0.05)
    raise AttachError(
        f"process {pid} did not start her in {wait:g} s: its main thread is in a long "
        "call (a sleep, a wait, or C code). Try again, or give more time with --wait."
    )


def _answers(path: Path) -> bool:
    """A resident listens on this socket."""
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(2)
        try:
            client.connect(str(path))
        except OSError:
            return False
    return True


def detach(path: Path) -> int:
    """Ask the resident at this socket to leave its program."""
    with socket.socket(socket.AF_UNIX) as client:
        try:
            client.connect(str(path))
            incoming = client.makefile("rb")
            incoming.readline()  # hello
            row = {"type": "command", "text": "leave"}
            client.sendall((json.dumps(row) + "\n").encode())
            answer = json.loads(incoming.readline() or b"{}")
        except (OSError, json.JSONDecodeError) as exc:
            print(f"Samantha in process {path.stem} does not answer: {exc}")
            return 1
    print(answer.get("reply") or answer.get("error") or "She did not answer.")
    return 0 if answer.get("left") else 1
