"""Stories of single features: a real host process, chat over its socket, and a
scripted model on 127.0.0.1 (tests/stories/small_host.py)."""

import sys
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent / "stories"))
from small_host import SmallHost, answers, operation, plan  # noqa: E402

LIMITS_APP = '''"""Serves requests with three live settings."""
import samantha
import time

# daemon: goal: keep the queue short
# daemon: sampling_weights are fair game within 0.1-5.0
# daemon: timeout is load-bearing, hands off
# daemon: never touch the seed


class Weights:
    rare = 1.0


sampling_weights = Weights()
sampling_weights.rare = 1.0
workers = 2
timeout = 30


def label():
    return "plain"


while True:
    print(f"rare={sampling_weights.rare} workers={workers} timeout={timeout} "
          f"label={label()}")
    time.sleep(0.05)
'''
RARE = "module:__main__::sampling_weights/rare"


def test_story_limits_and_revert_all(tmp_path: Path) -> None:
    refused: list[str] = []

    def planner(context: dict[str, Any]) -> dict[str, Any]:
        request, done = context["operator_request"], context["prior_tool_results"]
        if done:  # the executor refused the operation: tell the operator why
            refused.append(done[-1]["results"][0]["detail"])
            return plan(f"Refused: {refused[-1]}")
        if request == "help the rare region":
            return plan("", operation("set", RARE, 4.0))
        if request == "more workers and a new label":
            return plan(
                "",
                operation("set", "module:__main__::workers", 8),
                operation("intercept", "module:__main__::label",
                          {"result_replace": {"plain": "fancy"}}),
            )  # fmt: skip
        if request == "even more":
            return plan("", operation("set", RARE, 5.0))
        if request == "set it to 9":
            return plan("", operation("set", RARE, 9.0))
        assert request == "wait longer"
        return plan("", operation("set", "module:__main__::timeout", 60))

    with SmallHost(tmp_path, LIMITS_APP, answers(planner), SAMANTHA="act") as host:
        enforced = host.wait_for(r"^\[samantha\] directives enforced by the code: (.+)$")
        assert enforced[1] == "sampling_weights within 0.1 to 5; timeout: hands off"
        listed = host.wait_for(r"^\[samantha\] directives not enforced .+: (.+)$")
        assert listed[1] == "never touch the seed"
        host.wait_for(r"cold-start analysis ready")
        start = "rare=1.0 workers=2 timeout=30 label=plain"
        host.wait_for(start)

        assert "outside 0.1 to 5" in host.ask("set it to 9")
        assert "hands off" in host.ask("wait longer")
        assert len(refused) == 2

        for request in ("help the rare region", "more workers and a new label",
                        "even more"):  # fmt: skip
            assert "Applied runtime intervention" in host.ask(request)
        host.wait_for("rare=5.0 workers=8 timeout=30 label=fancy")

        reply = host.ask("Undo everything.")
        assert reply.startswith("Reverted 4 change(s), newest first:")
        # Every value is back at the start, in the running program.
        seen = len(host.output.text)
        host.wait_for(rf"(?s)\A.{{{seen}}}.*{start}\n{start}")
        assert "Nothing to revert" in host.ask("revert all")
        first, second = host.journal("revert")
        assert (first["intervention_id"], len(first["groups"])) == ("all", 3)
        assert second["groups"] == []
        theory = next((tmp_path / "state").glob("*/model.md")).read_text()
        assert "directives not enforced" in theory and "never touch the seed" in theory
