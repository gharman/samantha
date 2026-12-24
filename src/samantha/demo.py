"""Run a Samantha demo: `samantha-demo aliens` or `python -m samantha.demo aliens`.

    aliens      pygame's alien shooter: Samantha helps you win
    training    a small training run: Samantha fixes a starved region

Samantha runs in act mode and acts by herself when a goal stays unmet
(SAMANTHA_AUTONOMY=goal; another try every 90 s while it stays unmet). In the
aliens demo the goal is a fun band of hits per minute. The game prints "too
hard" at the first hit and at each hit above the band (SAMANTHA_AUTONOMY_TRIGGER):
she plans her first move before you press P, applies it at your first hit, and
makes the game easier again at most every 10 s. It prints "too easy" after 30 s
of play with no hit (SAMANTHA_AUTONOMY_SLACK): she makes the game a notch harder,
never harder than at the start.
Add --wait to make her wait for you: then talk to her with `samantha` in a
second terminal.

In a git checkout the demos run in place, from examples/. An installed package
has them as data files, and copies them to ~/.samantha/demos/<version> first:
Samantha does not treat code in site-packages as your program.
"""

# No import of samantha here at the top: that would start her in this process.
from __future__ import annotations

import argparse
import importlib.util
import os
import shlex
import shutil
import sys
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent
CHECKOUT = PACKAGE.parents[1]  # <checkout>/src/samantha
# The demo files, relative to a checkout. pyproject.toml puts the same files in the
# wheel, under samantha/_demos/.
FILES = (
    "examples/aliens/play.py",
    "examples/aliens/game/aliens.py",
    "examples/aliens/game/pyproject.toml",
    "examples/training-run/distill/train.py",
    "examples/training-run/distill/pyproject.toml",
)
# The command, and the modules that the "demos" extra installs.
DEMOS = {
    "aliens": (["examples/aliens/play.py"], ["pygame"]),
    "training": (
        [
            "examples/training-run/distill/train.py",
            "--window",
            "--out",
            "examples/training-run/out",
        ],
        ["numpy", "matplotlib"],
    ),
}
# Settings for one demo, when Samantha acts by herself (not with --wait). The
# environment wins. Aliens: the game prints "too hard: ..." at the first hit and
# at each hit above its fun band (a miss: she makes the game easier, at once at
# the first hit), and "too easy: ..." after 30 s of play with no hit (slack: she
# makes it a notch harder, back toward the starting values).
AUTONOMY = {
    "aliens": {
        "SAMANTHA_AUTONOMY_TRIGGER": r"^too hard\b",
        "SAMANTHA_AUTONOMY_SLACK": r"^too easy\b",
        "SAMANTHA_AUTONOMY_TRIGGER_DWELL": "10",
    },
}


def settings(demo: str, wait: bool = False, hack: bool = False) -> dict[str, str]:
    """The Samantha settings of a demo (the story tests use them too)."""
    values = {
        "SAMANTHA": "hack" if hack else "act",
        "SAMANTHA_AUTONOMY": "off" if wait else "goal",
        # A change that falls short gets another try within the demo (default 600 s).
        "SAMANTHA_AUTONOMY_DWELL": "90",
    }
    if not wait:
        values.update(AUTONOMY.get(demo, {}))
    return values


def work_folder(state_dir: str | None = None) -> Path:
    """The folder that has examples/: the checkout, or a copy of the packaged files.
    A file that is already there stays as it is, so your edits to a demo stay."""
    packaged = PACKAGE / "_demos"
    if not packaged.is_dir():
        return CHECKOUT
    from samantha import __version__

    base = Path(state_dir) if state_dir else Path.home() / ".samantha"
    folder = base.resolve() / "demos" / __version__
    for name in FILES:
        if not (folder / name).exists():
            (folder / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(packaged / name, folder / name)
    return folder


def main(argv: list[str] | None = None) -> int:
    program = "samantha-demo"
    parser = argparse.ArgumentParser(
        prog=program,
        description="Run a Samantha demo.",
        epilog="The model key comes from .env in this folder, or from the environment.",
    )
    parser.add_argument("demo", choices=sorted(DEMOS), help="the demo to run")
    parser.add_argument(
        "--wait",
        action="store_true",
        help="Samantha changes nothing by herself; talk to her with `samantha` in a "
        "second terminal",
    )
    parser.add_argument(
        "--hack",
        action="store_true",
        help="SAMANTHA=hack: Samantha can also replace the demo's functions with code "
        "that the model writes",
    )
    args = parser.parse_args(argv)
    script, modules = DEMOS[args.demo]
    missing = [name for name in modules if importlib.util.find_spec(name) is None]
    if missing:
        print(f"Missing: {', '.join(missing)}. Install the demo packages:")
        python = shlex.quote(sys.executable)
        if (PACKAGE / "_demos").is_dir():
            print(f"  {python} -m pip install 'samantha[demos]'")
            print(f"or: uvx --from 'samantha[demos]' {program} {args.demo}")
        else:
            print(f"  {python} -m pip install -e '{CHECKOUT}[demos]'")
        return 2
    child = dict(os.environ)
    # Read the settings the way Samantha does, without starting her in this process.
    os.environ["SAMANTHA"] = "off"
    from samantha._boot import Config, _load_dotenv

    here = Path.cwd()
    config = Config.resolve(_dotenv_start=here)
    if not config.can_think:
        print(f"No model for Samantha: {config.model_problem}.")
        print("For example:")
        print("  export OPENAI_API_KEY=sk-...      # or ANTHROPIC_API_KEY")
        print(f"or put that setting in .env in this folder ({here}):")
        if (here / ".env.example").is_file():
            print("  cp .env.example .env      # then edit .env")
        else:
            print("  OPENAI_API_KEY=sk-...")
        return 2
    try:
        folder = work_folder(config.state_dir)
    except OSError as exc:
        print(f"The demo files could not be copied: {exc}")
        return 2
    if folder != here:
        # The demo runs in its own folder, so it would not find this folder's .env.
        # A SAMANTHA_STATE_DIR that is relative means relative to this folder.
        for key, value in _load_dotenv(here)[1].items():
            child.setdefault(key, value)
        if config.state_dir:
            child["SAMANTHA_STATE_DIR"] = str(here / config.state_dir)
        print(f"The demo runs in {folder}", flush=True)
    os.chdir(folder)
    for key, value in settings(args.demo, args.wait, args.hack).items():
        if key in ("SAMANTHA", "SAMANTHA_AUTONOMY"):
            child[key] = value
        else:
            child.setdefault(key, value)
    child["PYGAME_HIDE_SUPPORT_PROMPT"] = "1"
    os.execve(sys.executable, [sys.executable, *script], child)
    return 0  # not reached


if __name__ == "__main__":
    sys.exit(main())
