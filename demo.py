"""Run a Samantha demo from a git checkout, with .env in this folder.

    python demo.py aliens      pygame's alien shooter: Samantha helps you win
    python demo.py training    a small training run: Samantha fixes a starved region

The same as `samantha-demo aliens` (src/samantha/demo.py has the details).
"""

import importlib.util
import os
import sys
from pathlib import Path


def main() -> int:
    if sys.version_info < (3, 12):
        print(f"Samantha needs Python 3.12 or newer; this is {sys.version.split()[0]}.")
        return 2
    os.chdir(Path(__file__).resolve().parent)
    if importlib.util.find_spec("samantha") is None:
        print("Missing: samantha. In this folder, with the venv active, run:")
        print('  python -m pip install -e ".[demos]"')
        return 2
    os.environ["SAMANTHA"] = "off"  # she starts in the demo, not here
    from samantha.demo import main as run

    return run()


if __name__ == "__main__":
    sys.exit(main())
