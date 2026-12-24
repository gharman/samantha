"""The built package, as people install it: a clean venv, no checkout.

    python -m build
    SAMANTHA_WHEEL=dist/samantha-X.Y.Z-py3-none-any.whl pytest tests/test_package.py

These tests need the network (pip) and take about 2 minutes, so they are skipped
without SAMANTHA_WHEEL. The release workflow runs them for each Python on Linux and
macOS.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tomllib
import venv
from collections.abc import Callable
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent / "stories"))
import aliens_story  # noqa: E402
import training_story  # noqa: E402
from scripted import scripted_env, serve  # noqa: E402

REPO = Path(__file__).resolve().parents[1]
WHEEL = os.getenv("SAMANTHA_WHEEL")
needs_wheel = pytest.mark.skipif(not WHEEL, reason="set SAMANTHA_WHEEL to a built wheel")


def test_the_wheel_has_the_files_that_the_demo_command_copies() -> None:
    from samantha.demo import DEMOS, FILES

    config = tomllib.loads((REPO / "pyproject.toml").read_text())
    included = config["tool"]["hatch"]["build"]["targets"]["wheel"]["force-include"]
    assert included == {name: f"samantha/_demos/{name}" for name in FILES}
    assert all((REPO / name).is_file() for name in FILES)
    assert {script[0] for script, _ in DEMOS.values()} <= set(FILES)


def test_packaged_demo_files_are_copied_once(tmp_path: Path, monkeypatch) -> None:
    from samantha import __version__, demo

    package = tmp_path / "site-packages" / "samantha"
    for name in demo.FILES:
        (package / "_demos" / name).parent.mkdir(parents=True, exist_ok=True)
        (package / "_demos" / name).write_text(name)
    monkeypatch.setattr(demo, "PACKAGE", package)
    folder = demo.work_folder(str(tmp_path / "state"))
    assert folder == tmp_path / "state" / "demos" / __version__
    assert [(folder / name).read_text() for name in demo.FILES] == list(demo.FILES)
    (folder / demo.FILES[0]).write_text("edited by the operator")
    demo.work_folder(str(tmp_path / "state"))
    assert (folder / demo.FILES[0]).read_text() == "edited by the operator"


@pytest.fixture(scope="module")
def installed(tmp_path_factory: pytest.TempPathFactory) -> Path:
    """The bin folder of a clean venv with the wheel and the "demos" extra."""
    folder = tmp_path_factory.mktemp("installed") / "env"
    venv.create(folder, with_pip=True)
    subprocess.run(
        [folder / "bin" / "python", "-m", "pip", "install", "-q",
         f"{Path(str(WHEEL)).resolve()}[demos]"], check=True)  # fmt: skip
    return folder / "bin"


@needs_wheel
@pytest.mark.parametrize(
    ("demo", "respond", "entry", "last"),
    [
        ("aliens", aliens_story.respond, "aliens.py", r"first move ready: BOMB_ODDS"),
        ("training", training_story.respond, "train.py",
         r"^round \d+  sampling_weights\.rare changed live"),
    ],
)  # fmt: skip
def test_demo_and_chat_from_the_installed_package(
    demo: str, respond: Callable, entry: str, last: str, installed: Path, tmp_path: Path
) -> None:
    here = tmp_path / "anywhere"
    here.mkdir()
    server = serve(respond)
    # The settings are in .env in the folder where the operator runs the command.
    lines = [f"{key}={value}" for key, value in scripted_env(server).items()]
    (here / ".env").write_text("\n".join(lines))
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("SAMANTHA", "PYTHON")) and not key.endswith("_API_KEY")}
    env.update(HOME=str(tmp_path), PYTHONUNBUFFERED="1", PYTHONIOENCODING="utf-8",
               SDL_VIDEODRIVER="dummy", SDL_AUDIODRIVER="dummy", MPLBACKEND="Agg")  # fmt: skip
    env.pop("XDG_RUNTIME_DIR", None)
    host = subprocess.Popen([installed / "samantha-demo", demo], cwd=here, env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)  # fmt: skip
    stream = training_story.Stream(host.stdout, lambda line: False)
    try:
        assert stream.wait_for(r"cold-start analysis ready", 60), stream.text
        assert re.search(rf"^The demo runs in {tmp_path}/\.samantha/demos/", stream.text, re.M)
        assert f"source: {entry} · files inventoried: 2" in stream.text
        assert stream.wait_for(last, 90), stream.text
        chat = subprocess.run([installed / "samantha", "--pid", str(host.pid)],
                              cwd=here, env=env, input="help\nbye\n", text=True,
                              capture_output=True, timeout=60)  # fmt: skip
        assert chat.returncode == 0, chat.stderr
        assert f"Connected to Samantha in process {host.pid}" in chat.stdout
        assert "(scripted model)" in chat.stdout
    finally:
        host.kill()
        host.wait()
        server.shutdown()
        server.server_close()
    assert server.refused == []
