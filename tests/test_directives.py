"""'# daemon:' ranges and hands-off names are checked by the act executor."""

import json
import sys
import threading
import types
from pathlib import Path
from types import SimpleNamespace

import pytest

import samantha
from samantha.act.controller import SUPERSEDED, ActController
from samantha.act.directives import Limits, parse
from samantha.act.ledger import Ledger
from samantha.act.runtime import RuntimeOperator
from samantha.state import Journal

APP = """
class Weights:
    def __init__(self):
        self.common = 1.0
        self.rare = 1.0

class Bomb:
    speed = 9

class Trainer:
    def __init__(self, weights):
        self.w = weights
        self.steps = 0
    def step(self):
        self.steps += 1

sampling_weights = Weights()
trainer = Trainer(sampling_weights)
bomb = Bomb()
bomb.speed = 9
cfg = {"lr": 0.01, "salt_value": 11, "layers": [1.0, 2.0]}
BIG = 50.0
log = []

def train(lr=0.01):
    return lr

def run(weights, work):
    return work()
"""


@pytest.fixture
def app(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> types.ModuleType:
    source = tmp_path / "limits_app.py"
    source.write_text(APP)
    module = types.ModuleType("limits_app")
    module.__file__ = str(source)
    monkeypatch.setitem(sys.modules, module.__name__, module)
    exec(compile(APP, str(source), "exec"), module.__dict__)
    monkeypatch.setattr(samantha, "_exposures", {})
    return module


def resident(tmp_path: Path, *directives: str) -> SimpleNamespace:
    return SimpleNamespace(
        root=tmp_path,
        state=tmp_path,
        config=SimpleNamespace(mode="act", act_max_rounds=4),
        journal=Journal(tmp_path, "run"),
        ledger=Ledger(tmp_path / "ledger.json"),
        limits=Limits(directives, [APP]),
    )


def attempt(operator: RuntimeOperator, op: str, path: str, **fields: object):
    (result,) = operator.execute("try", [{"op": op, "path": path, **fields}]).results
    return result


M = "module:limits_app::"


@pytest.mark.parametrize(
    "text, names, bounds",
    [
        ("sampling_weights are fair game within 0.1-5.0", ["sampling_weights"], (0.1, 5)),
        ("sampling_weights are fair game within 0.1\u20135.0", ["sampling_weights"], (0.1, 5)),
        ("lr stays within 1e-5-0.1", ["lr"], (1e-5, 0.1)),
        ("keep the lr within 1e-5 to 0.1.", ["lr"], (1e-5, 0.1)),
        ("bias within -1--0.5", ["bias"], (-1, -0.5)),
        ("rare, common and edge are fair game within 0..1", ["rare", "common", "edge"], (0, 1)),
        ("Bomb.speed within 3-9", ["Bomb.speed"], (3, 9)),
        ("eval_* is fixed, hands off", ["eval_*"], None),
        ("seed must not change, hands off", ["seed"], None),
        ("max_wait is load-bearing, hands off!", ["max_wait"], None),
        ("hands off: SCORE, SCREENRECT, or FUN_BAND", ["SCORE", "SCREENRECT", "FUN_BAND"], None),
    ],
)  # fmt: skip
def test_readable_directives(text: str, names: list[str], bounds: object) -> None:
    limit = parse(text)
    assert limit is not None
    assert (list(limit.names), limit.bounds) == (names, bounds)


@pytest.mark.parametrize(
    "text",
    [
        "this timeout is load-bearing, hands off",  # which timeout?
        "seed is not hands off",
        "seed is no longer hands off",
        "lr must not stay within 0-1",
        "loss weights are fair game within 0-1",  # neither `loss` nor `weights`
        "load within 10-20% of the default",  # relative
        "lr is fair game within 0-1 unless the loss is NaN",
        "lr, if the loss is flat, may move within 0-1",
        "lr hands off until round 50",
        "MAX_SHOTS 2-8, ALIEN_ODDS within 22-100",
        "lr within 5-1",
        "never touch the seed, the teacher, or the probe sets",
        "keep queue lag below 20",
        "a, " * 5_000 + "within 0-1",
    ],
)
def test_directives_with_more_than_the_parser_reads_are_not_enforced(text: str) -> None:
    limits = Limits([text])
    assert limits.enforced == []
    assert limits.not_enforced == [text]


def test_report_lists_what_is_and_what_is_not_enforced() -> None:
    limits = Limits(
        [
            "goal: every region reaches 0.95",
            "sampling_weights are fair game within 0.1-5.0",
            "learning_rate is fixed, hands off",
            "never touch the seed",
        ],
        [APP],
    )
    enforced, not_enforced = limits.report()
    assert "sampling_weights within 0.1 to 5" in enforced
    assert "learning_rate: hands off" in enforced
    assert "never touch the seed" in not_enforced
    assert "[no name 'learning_rate' in the source]" in not_enforced
    assert "goal" not in enforced + not_enforced
    assert Limits(["goal: win"]).report() == []


def test_range_holds_on_every_path_to_the_value(
    app: types.ModuleType, tmp_path: Path
) -> None:
    samantha.expose("rare_weight", obj=app.sampling_weights, attr="rare")
    operator = RuntimeOperator(
        resident(tmp_path, "sampling_weights are fair game within 0.1-5.0")
    )

    def work() -> None:
        operator.inventory()
        shared = app.sampling_weights
        paths = [n.path for n in operator.graph.nodes.values() if n.value is shared]
        # One object, four names: the local of run(), the global, trainer.w, by class.
        assert {p.partition(":")[0] for p in paths} == {"frame", "module", "object"}
        assert any(p.endswith("trainer/w") for p in paths)
        for path in [*(f"{p}/rare" for p in paths), "exposed:rare_weight"]:
            for bad in (9.0, 0.0, float("nan"), True, "high", None):
                refused = attempt(operator, "set", path, value=bad)
                assert not refused.ok, path
                assert "is outside 0.1 to 5" in refused.detail
                assert "# daemon: sampling_weights are fair" in refused.detail
            assert shared.rare == 1.0
            assert attempt(operator, "set", path, value=4.0).ok, path
            shared.rare = 1.0

    app.run(app.sampling_weights, work)
    # The trainer links to the weights; its own numbers are not in the range.
    assert attempt(operator, "set", f"{M}trainer/steps", value=700).ok


def test_range_cannot_be_passed_through_a_container_a_reference_or_an_argument(
    app: types.ModuleType, tmp_path: Path
) -> None:
    operator = RuntimeOperator(
        resident(tmp_path, "lr within 0-0.1", "layers within 0-5")
    )
    big = {"$ref": f"{M}BIG"}
    for op, path, fields in [
        ("set", f'{M}cfg/"lr"', {"value": big}),
        ("set", f"{M}cfg", {"value": {"lr": 5}}),
        ("set", f"{M}cfg", {"value": {"nested": [{"lr": 5}]}}),
        ("set", f'{M}cfg/"layers"/[0]', {"value": 9}),
        ("set", f'{M}cfg/"layers"', {"value": [1.0, 9.0]}),
        ("append", f'{M}cfg/"layers"', {"value": 9}),
        ("call", f"{M}train", {"kwargs": {"lr": 5}}),
        ("intercept", f"{M}train", {"kwargs": {"lr": 5}}),
        ("intercept", f"{M}train", {"value": {"argument_update": {"cfg": {"lr": 5}}}}),
    ]:
        result = attempt(operator, op, path, **fields)
        assert not result.ok, (op, path, fields)
        assert "is outside 0 to" in result.detail
    assert app.cfg == {"lr": 0.01, "salt_value": 11, "layers": [1.0, 2.0]}
    assert attempt(operator, "call", f"{M}train", kwargs={"lr": 0.05}).value == 0.05
    assert attempt(operator, "append", f'{M}cfg/"layers"', value=3.0).ok
    when = {"when": {"lr": 5}, "result_update": {}}  # a condition changes nothing
    assert attempt(operator, "intercept", f"{M}train", value=when).ok


def test_class_attribute_range_covers_instances(
    app: types.ModuleType, tmp_path: Path
) -> None:
    operator = RuntimeOperator(resident(tmp_path, "Bomb.speed within 3-9"))
    for path in (f"{M}Bomb/speed", f"{M}bomb/speed"):
        assert not attempt(operator, "set", path, value=20).ok
        assert attempt(operator, "set", path, value=5).ok
    assert (app.Bomb.speed, app.bomb.speed) == (5, 5)


def test_hands_off_refuses_every_write_to_the_named_object(
    app: types.ModuleType, tmp_path: Path
) -> None:
    operator = RuntimeOperator(
        resident(tmp_path, "trainer is fixed, hands off", "salt_* hands off")
    )
    for op, path, fields in [
        ("set", f"{M}trainer/steps", {"value": 3}),
        ("set", f"{M}trainer", {"value": None}),
        ("call", f"{M}trainer/step", {}),
        ("set", f"{M}sampling_weights/rare", {"value": 2.0}),  # trainer.w
        ("set", f'{M}cfg/"salt_value"', {"value": 3}),
        ("set", f"{M}cfg", {"value": {"lr": 0.02}}),  # drops salt_value
    ]:
        result = attempt(operator, op, path, **fields)
        assert not result.ok, (op, path)
        assert "# daemon:" in result.detail
    assert app.trainer.steps == 0 and app.sampling_weights.rare == 1.0
    assert app.cfg["salt_value"] == 11
    assert attempt(operator, "set", f'{M}cfg/"lr"', value=0.02).ok
    assert attempt(operator, "inspect", f"{M}trainer/steps").ok


def test_first_move_drops_values_that_a_directive_refuses(
    app: types.ModuleType, tmp_path: Path
) -> None:
    samantha.expose("rare", obj=app.sampling_weights, attr="rare", bounds=(0, 100))

    class LLM:
        def plan_action(self, messages: list[dict]) -> dict:
            context = json.loads(messages[0]["content"])
            assert context["enforced_limits"] == ["sampling_weights within 0.1 to 5"]
            return {"reply": "", "lifetime": "process", "operations": [
                {"op": "set", "path": "exposed:rare", "value_json": "50"}]}  # fmt: skip

    current = resident(tmp_path, "sampling_weights within 0.1-5")
    move = ActController(current, LLM()).prepare("plan")
    assert move["operations"] == []
    assert "50 is outside 0.1 to 5" in move["refused"][0]


# --- revert all ------------------------------------------------------------------


def rows(current: SimpleNamespace) -> list[dict]:
    lines = current.journal.path.read_text().splitlines()
    return [row for row in map(json.loads, lines) if row["type"] == "revert"]


def test_revert_all_restores_the_start_and_reports_the_rest(
    app: types.ModuleType, tmp_path: Path
) -> None:
    current = resident(tmp_path)
    controller = ActController(current, SimpleNamespace())
    runtime, original = controller.runtime, app.train
    rare = f"{M}sampling_weights/rare"
    for value in (2.0, 3.0, 4.0):
        assert attempt(runtime, "set", rare, value=value).ok
    assert attempt(runtime, "set", f'{M}cfg/"lr"', value=0.5).ok
    assert attempt(runtime, "intercept", f"{M}train", kwargs={"lr": 9}).ok
    assert attempt(runtime, "append", f"{M}log", value="x").ok
    assert attempt(runtime, "call", f"{M}trainer/step", effect="write").ok
    assert attempt(runtime, "call", f"{M}train", effect="read").ok
    assert app.train() == 9

    reply = controller.revert_all()
    assert app.sampling_weights.rare == 1.0
    assert app.cfg["lr"] == 0.01
    assert app.train is original
    assert reply.startswith("Reverted 5 change(s), newest first:")
    assert reply.index("intercept") < reply.index('cfg/"lr"') < reply.index(rare)
    _, _, tail = reply.partition("Has no inverse")
    assert f"append {M}log" in tail and f"call {M}trainer/step" in tail
    assert f"call {M}train\n" not in tail + "\n"
    (row,) = rows(current)  # one journal entry for all of it
    assert row["intervention_id"] == "all" and row["verified"]
    assert len(row["groups"]) == 5
    assert "Nothing to revert" in controller.revert_all()


def test_revert_all_says_what_is_still_changed(
    app: types.ModuleType, tmp_path: Path
) -> None:
    controller = ActController(resident(tmp_path), SimpleNamespace())
    attempt(controller.runtime, "set", f'{M}cfg/"lr"', value=0.5)
    attempt(controller.runtime, "set", f"{M}trainer/steps", value=5)

    class Frozen(app.Trainer):
        def __setattr__(self, name: str, value: object) -> None:
            raise AttributeError("frozen")

    app.trainer.__class__ = Frozen
    reply = controller.revert_all()
    assert app.cfg["lr"] == 0.01
    _, _, tail = reply.partition("Could not be reverted (still changed):")
    assert f"{M}trainer/steps: AttributeError: frozen" in tail
    object.__setattr__(app.trainer, "__class__", app.Trainer)  # thawed: try again
    assert "Reverted 1 change(s)" in controller.revert_all()
    assert app.trainer.steps == 0


def test_undoing_an_older_change_first_still_ends_at_the_start(
    app: types.ModuleType, tmp_path: Path
) -> None:
    samantha.expose("rare", obj=app.sampling_weights, attr="rare")
    controller = ActController(resident(tmp_path), SimpleNamespace())
    runtime = controller.runtime

    def change(path: str, value: float) -> str:
        return runtime.execute("x", [{"op": "set", "path": path, "value": value}]).id

    first = change("exposed:rare", 3.0)
    change(f"{M}sampling_weights/rare", 5.0)  # the same place, under another path
    assert runtime.revert(first)
    controller.revert_all()
    assert app.sampling_weights.rare == 1.0


def test_revert_all_cancels_a_turn_that_is_still_planning(
    app: types.ModuleType, tmp_path: Path
) -> None:
    planning, go = threading.Event(), threading.Event()

    class SlowLLM:
        def plan_action(self, messages: object) -> dict:
            planning.set()
            assert go.wait(5)
            return {"reply": "", "lifetime": "process", "operations": [
                {"op": "set", "path": f"{M}sampling_weights/rare", "value_json": "4"}]}  # fmt: skip

    controller = ActController(resident(tmp_path), SlowLLM())
    attempt(controller.runtime, "set", f'{M}cfg/"lr"', value=0.5)
    replies: list[str] = []
    turn = threading.Thread(target=lambda: replies.append(controller.handle("go on")))
    turn.start()
    assert planning.wait(5)
    assert "Reverted 1 change(s)" in controller.revert_all()  # does not wait for go
    go.set()
    turn.join(5)
    assert replies == [SUPERSEDED]
    assert app.sampling_weights.rare == 1.0 and app.cfg["lr"] == 0.01


def test_the_planner_can_revert_everything(
    app: types.ModuleType, tmp_path: Path
) -> None:
    operator = RuntimeOperator(resident(tmp_path))
    attempt(operator, "set", f'{M}cfg/"lr"', value=0.5)
    attempt(operator, "set", f"{M}trainer/steps", value=5)
    result = attempt(operator, "revert", "all")
    assert result.ok and result.detail == "reverted 2 change(s)"
    assert (app.cfg["lr"], app.trainer.steps) == (0.01, 0)
