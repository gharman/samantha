"""SAMANTHA=hack: a live project function is replaced with model-written source."""

import asyncio
import json
import sys
import threading
import traceback
import types
from pathlib import Path
from types import SimpleNamespace

import pytest

import samantha
from samantha._boot import Config
from samantha.act import acts
from samantha.act.controller import ActController
from samantha.act.directives import Limits
from samantha.act.ledger import Ledger
from samantha.act.runtime import RuntimeOperator
from samantha.cognition.llm import _action_plan_format
from samantha.state import Journal

sys.path.insert(0, str(Path(__file__).parent / "stories"))
from small_host import SmallHost, answers, operation, plan

APP = '''
import functools
from os.path import basename

LIMIT = 10
rate = 0.5

def half(value, *, floor=0):
    """Half of the value."""
    return value // 2

def spaced(text="a"):
    return """
    keep this indent
""" + text

def numbers(count):
    for number in range(count):
        yield number

async def fetch(value):
    return value

def make_counter(start):
    seen = [start]
    def count(step=1):
        seen.append(seen[-1] + step)
        return seen[-1]
    return count

counter = make_counter(5)
other = make_counter(100)

@functools.lru_cache
def cached(value):
    return value

def traced(function):
    @functools.wraps(function)
    def wrapper(*args):
        return function(*args)
    return wrapper

@traced
def wrapped(value):
    return value

double = lambda value: value * 2

class Base:
    def name(self):
        return "base"

class Shop(Base):
    markup = 2

    def __init__(self):
        self.__secret = 7
        self.lr = 0.1

    def name(self):
        """The name.

        With an indented line."""
        return super().name() + "/shop"

    def price(self, cost):
        return cost * self.markup

    def secret(self):
        return self.__secret

    @staticmethod
    def tax(value):
        return value + 1

    @classmethod
    def build(cls, *args):
        return cls()

class Uneven:
    """`==` gives no truth value, as with a numpy array."""
    def __eq__(self, other):
        return self
    def __bool__(self):
        raise ValueError("ambiguous")
    __hash__ = None

shop = Shop()
uneven = Uneven()
handlers = {"half": half, "price": shop.price}
'''
USER = "from hack_app import half\n\ndef use(value):\n    return half(value)\n"
M = "module:hack_app::"


def load(name: str, file: Path, text: str, monkeypatch) -> types.ModuleType:
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_text(text)
    module = types.ModuleType(name)
    module.__file__ = str(file)
    monkeypatch.setitem(sys.modules, name, module)
    exec(compile(text, str(file), "exec"), module.__dict__)
    return module


@pytest.fixture
def app(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> types.ModuleType:
    monkeypatch.setattr(samantha, "_exposures", {})
    return load("hack_app", tmp_path / "hack_app.py", APP, monkeypatch)


def resident(tmp_path: Path, *directives: str, mode: str = "hack") -> SimpleNamespace:
    return SimpleNamespace(
        root=tmp_path,
        state=tmp_path,
        config=SimpleNamespace(mode=mode, act_max_rounds=4),
        journal=Journal(tmp_path, "run"),
        ledger=Ledger(tmp_path / "ledger.json"),
        limits=Limits(directives, [APP]),
    )


@pytest.fixture
def operator(app: types.ModuleType, tmp_path: Path) -> RuntimeOperator:
    return RuntimeOperator(resident(tmp_path))


def replace(operator: RuntimeOperator, path: str, source: str, **fields):
    group = operator.execute(
        "fix it",
        [{"op": "replace", "effect": "write", "path": path, "source": source,
          "lifetime": "process", "reason": "a test", **fields}],
        "process",
    )  # fmt: skip
    return group, group.results[0]


def refused(operator: RuntimeOperator, path: str, source: str, **fields) -> str:
    group, result = replace(operator, path, source, **fields)
    assert not result.ok and group.status == "failed" and not group.undo
    return result.detail


HALF = "def half(value, *, floor=0):\n    return max(floor, value / 2)\n"


def test_a_function_is_replaced_everywhere_and_comes_back_by_identity(
    app, operator, tmp_path, monkeypatch
) -> None:
    user = load("hack_user", tmp_path / "hack_user.py", USER, monkeypatch)
    original, method = app.half, app.shop.price
    group, result = replace(operator, M + "half", HALF)
    assert result.ok and result.verified
    assert "+1 -2 lines" in result.detail and "2 other place(s)" in result.detail
    assert (app.half(5), user.use(5), app.handlers["half"](5)) == (2.5, 2.5, 2.5)
    assert app.half.__name__ == "half" and app.half.__module__ == "hack_app"

    row = operator.resident.journal.recent(5)[-1]
    (code,) = row["code"]
    assert code["function"] == "hack_app.half" and code["reason"] == "a test"
    assert code["file"] == str(tmp_path / "hack_app.py") and code["line"] == 8
    assert "    return value // 2\n" in code["old"] and code["new"] == HALF
    assert "-    return value // 2" in code["diff"].splitlines()
    assert "+    return max(floor, value / 2)" in code["diff"].splitlines()
    assert code["evidence"]["request"] == "fix it"

    assert operator.revert(group.id)
    assert app.half is original and user.half is original
    assert app.handlers["half"] is original and app.handlers["price"] == method


def test_methods_keep_self_super_private_names_and_their_kind(app, operator) -> None:
    before = dict(vars(app.Shop))
    path = f"object:hack_app.Shop:{id(app.shop)}/name"
    sources = {
        path: "def name(self):\n    return super().name() + '/new'",
        M + "Shop/price": "def price(self, cost):\n    return cost * self.markup + 1",
        M + "Shop/secret": "def secret(self):\n    return self.__secret + 1",
        M + "Shop/tax": "@staticmethod\ndef tax(value):\n    return value + 2",
        M + "Shop/build": "def build(cls, *args):\n    return cls, args",
    }
    for place, source in sources.items():
        _, result = replace(operator, place, source)
        assert result.ok, result.detail
    shop = app.shop
    assert (shop.name(), shop.price(3), shop.secret()) == ("base/new", 7, 8)
    assert (app.Shop.tax(1), shop.tax(1)) == (3, 3)
    assert app.Shop.build(4) == (app.Shop, (4,))
    # A stored bound method of the same object is replaced too.
    assert app.handlers["price"](3) == 7
    assert operator.revert_all()["failed"] == []
    assert all(vars(app.Shop)[name] is value for name, value in before.items())


def test_closures_defaults_and_strings_stay_what_they_were(app, operator) -> None:
    assert app.counter() == 6
    _, result = replace(
        operator, M + "counter",
        "def count(step=1, twice=True):\n"
        "    seen.append(seen[-1] + step * (1 + twice))\n    return seen[-1]",
    )  # fmt: skip
    assert result.ok, result.detail
    assert app.counter() == 8 and app.other() == 101
    # The planner reads the source as it is in the file, with its indentation.
    (found,) = operator.execute(
        "look", [{"op": "inspect", "path": M + "Shop/name"}]
    ).results
    source = found.value["source"]
    assert found.value["replaceable"] == "yes" and source.startswith("    def name(self)")
    doc = app.Shop.name.__doc__
    _, result = replace(operator, M + "Shop/name", source.replace("/shop", "/x"))
    assert result.ok and app.shop.name() == "base/x" and app.Shop.name.__doc__ == doc
    text = app.spaced("b")
    _, result = replace(
        operator, M + "spaced",
        'def spaced(text="a"):\n    return """\n    keep this indent\n""" + text + text',
    )  # fmt: skip
    assert result.ok and app.spaced("b") == text + "b"


def test_a_failure_shows_the_new_lines_in_the_traceback(app, operator) -> None:
    replace(operator, M + "half", "def half(value, *, floor=0):\n    x = 1\n    return y")
    with pytest.raises(NameError) as caught:
        app.half(1)
    shown = "".join(traceback.format_exception(caught.value))
    assert "<samantha " in shown and "line 3, in half" in shown and "return y" in shown


def test_until_failure_puts_the_function_back_at_the_first_exception(
    app, operator, caplog
) -> None:
    sources = {
        "half": "def half(value, *, floor=0):\n    '''Doc.'''\n    return value / floor",
        "numbers": "def numbers(count):\n    yield 1\n    raise KeyError(count)",
        "fetch": "async def fetch(value):\n    raise KeyError(value)",
    }
    calls = {
        "half": lambda: app.half(1),
        "numbers": lambda: list(app.numbers(1)),
        "fetch": lambda: asyncio.run(app.fetch(1)),
    }
    for name, source in sources.items():
        original = getattr(app, name)
        group, result = replace(operator, M + name, source, lifetime="until_failure")
        assert result.ok and group.lifetime == "until_failure"
        assert getattr(app, name) is not original
        with pytest.raises((ZeroDivisionError, KeyError)):
            calls[name]()
        assert getattr(app, name) is original and group.status == "reverted"
    reasons = [r["reason"] for r in operator.resident.journal.recent(20)
               if r["type"] == "revert"]  # fmt: skip
    assert reasons == [
        "hack_app.half raised ZeroDivisionError",
        "hack_app.numbers raised KeyError",
        "hack_app.fetch raised KeyError",
    ]


def test_until_failure_does_not_wait_for_a_long_operation(app, operator) -> None:
    original = app.half
    _, result = replace(
        operator, M + "half", "def half(value, *, floor=0):\n    raise KeyError(value)",
        lifetime="until_failure",
    )  # fmt: skip
    assert result.ok
    held, release = threading.Event(), threading.Event()

    def hold() -> None:
        with operator.running:
            held.set()
            release.wait(10)

    holder = threading.Thread(target=hold)
    holder.start()
    held.wait(10)
    with pytest.raises(KeyError):
        app.half(1)
    assert app.half is not original
    release.set()
    holder.join(10)
    for _ in range(100):
        if app.half is original:
            break
        threading.Event().wait(0.05)
    assert app.half is original


def test_a_temporary_replacement_ends_by_itself(app, operator) -> None:
    original = app.half
    group, _ = replace(
        operator, M + "half", HALF, lifetime="temporary", duration_s=0.2
    )
    assert app.half is not original and group.expires_at
    for _ in range(100):
        if app.half is original:
            break
        threading.Event().wait(0.05)
    assert app.half is original


def test_a_preview_changes_nothing(app, operator) -> None:
    original = app.half
    group, result = replace(operator, M + "half", HALF, effect="read")
    assert result.ok and not result.verified and "preview" in result.detail
    assert "+    return max(floor, value / 2)" in result.value["diff"]
    assert app.half is original and not group.undo and not group.code


def test_a_second_replacement_builds_on_the_first(app, operator) -> None:
    original = app.half
    first, _ = replace(operator, M + "half", HALF)
    second, result = replace(operator, M + "half", HALF.replace("2)", "4)"))
    assert app.half(8) == 2 and "-    return max(floor, value / 2)" in result.value["diff"]
    assert "already has" in refused(operator, M + "half", HALF.replace("2)", "4)"))
    assert operator.revert(second.id) and app.half(8) == 4
    assert operator.revert(first.id) and app.half is original


@pytest.mark.parametrize(
    ("name", "source", "why"),
    [
        ("half", "def half(value):\n    return 1", "parameters must stay"),
        ("half", "def half(value, floor=0):\n    return 1", "parameters must stay"),
        ("half", "def half(value, *, floor=0, more):\n    return 1", "need a default: more"),
        ("half", "def half(value, *, floor):\n    return 1", "need their default: floor"),
        ("half", "def half(value, *, floor=print(1)):\n    return 1", "a literal value"),
        ("half", "def other(value, *, floor=0):\n    return 1", "defines other"),
        ("half", "@print\ndef half(value, *, floor=0):\n    return 1", "decorators"),
        ("half", "def half(value, *, floor=0):\n    yield 1", "a generator"),
        ("half", "async def half(value, *, floor=0):\n    return 1", "a coroutine"),
        ("half", HALF + "print('now')\n", "nothing else"),
        ("half", "import os\n" + HALF, "nothing else"),
        ("half", "def half(value, *, floor=0):\n    return (", "does not compile"),
        ("half", "", "source is empty"),
        ("half", "def half(value, *, floor=0):\n    return 1\n" + "#" * 20_001, "longer"),
        ("cached", "def cached(value):\n    return 1", "not a function that is written"),
        ("wrapped", "def wrapped(value):\n    return 1", "a decorator wraps"),
        ("double", "def double(value):\n    return 1", "lambda"),
        ("basename", "def basename(p):\n    return 1", "not this project's code"),
        ("LIMIT", "def LIMIT():\n    return 1", "a int is not a function"),
        ("nothing", "def nothing():\n    return 1", "nothing"),
    ],
)
def test_what_cannot_be_replaced(app, operator, name, source, why) -> None:
    held = dict(vars(app))
    assert why in refused(operator, M + name, source)
    assert all(vars(app)[key] is value for key, value in held.items())


def test_code_in_an_installed_package_is_not_replaced(
    app, operator, tmp_path, monkeypatch
) -> None:
    source = "def helper():\n    return 1\n"
    for index, folder in enumerate(("lib/site-packages", "venv/lib")):
        name = f"hack_vendor_{index}"
        vendor = load(name, tmp_path / folder / f"{name}.py", source, monkeypatch)
        setattr(app, name, vendor.helper)
        text = "def helper():\n    return 2\n"
        assert "not this project's code" in refused(operator, M + name, text)


def test_a_project_below_a_folder_named_build_is_still_a_project(
    tmp_path, monkeypatch
) -> None:
    monkeypatch.setattr(samantha, "_exposures", {})
    root = tmp_path / "build" / "project"
    module = load("hack_app", root / "hack_app.py", APP, monkeypatch)
    operator = RuntimeOperator(resident(root))
    assert replace(operator, M + "half", HALF)[1].ok and module.half(1) == 0.5


def test_source_that_changed_on_disk(app, operator, tmp_path) -> None:
    file = tmp_path / "hack_app.py"
    file.write_text(APP.replace("value // 2", "value // 3"))
    _, result = replace(operator, M + "half", HALF)
    assert result.ok and "its source is not what ran" in result.detail
    file.write_text("\n" * 40 + APP)
    assert "changed after the program loaded it" in refused(
        operator, M + "numbers", "def numbers(count):\n    yield 1"
    )


def test_an_interceptor_is_not_replaced(app, operator) -> None:
    operator.execute(
        "x", [{"op": "intercept", "path": M + "half", "value": {"receipt": "called"}}]
    )
    assert "revert it first" in refused(operator, M + "half", HALF)


def test_protected_paths_and_directives_stop_a_replacement(app, tmp_path) -> None:
    def why(directive: str, name: str, source: str) -> str:
        return refused(RuntimeOperator(resident(tmp_path, directive)),
                       M + name, source)  # fmt: skip

    price = "def price(self, cost):\n    return cost\n"
    for directive, name, source in (
        ("half hands off", "half", HALF),
        ("hands off Shop", "Shop/price", price),
        ("Shop.price: hands off", "Shop/price", price),
        ("hack_app: hands off", "half", HALF),
    ):
        reason = why(directive, name, source)
        assert "hands off" in reason and f"(# daemon: {directive})" in reason
    # What the new code sets is read from the code.
    sets = price + "    self.markup = 99\n"
    assert "sets Shop.markup: hands off" in why("markup hands off", "Shop/price", sets)
    ranged = "rate within 0.1-1.0"
    body = "def half(value, *, floor=0):\n    global rate\n    rate = {}\n    return 1\n"
    assert "sets rate to 7" in why(ranged, "half", body.format(7))
    assert "not a constant" in why(ranged, "half", body.format("value"))
    app.seed = types.SimpleNamespace(spaced=app.spaced)
    text = "def spaced(text='a'):\n    return text"
    assert "protected" in why("rate within 0.1-1.0", "seed/spaced", text)
    allowed = RuntimeOperator(resident(tmp_path, ranged))
    assert replace(allowed, M + "half", body.format(0.9))[1].ok
    _, result = replace(allowed, M + "spaced", text)
    assert result.ok and "1 protected place(s) keep the old one" in result.detail


@pytest.mark.parametrize("mode", ["act", "advise", "observe", "off", None])
def test_no_other_mode_reaches_the_swap(app, tmp_path, mode) -> None:
    operator = RuntimeOperator(resident(tmp_path, mode=mode))
    original = app.half
    for effect in ("read", "write"):
        assert "needs SAMANTHA=hack" in refused(
            operator, M + "half", HALF, effect=effect
        )
    assert app.half is original
    (found,) = operator.execute("x", [{"op": "inspect", "path": M + "half"}]).results
    assert "source" not in found.value


def test_only_the_hack_schema_has_a_field_for_code() -> None:
    def operation_schema(**hack: bool) -> dict:
        schema = _action_plan_format(**hack)["schema"]
        return schema["properties"]["operations"]["items"]

    plain, hack = operation_schema(), operation_schema(hack=True)
    assert "source" not in plain["properties"]
    assert "replace" not in plain["properties"]["op"]["enum"]
    assert "source" in hack["required"] and "replace" in hack["properties"]["op"]["enum"]


class Planner:
    """Gives the plans in order, and keeps what it was asked."""

    def __init__(self, *plans: dict) -> None:
        self.plans, self.asked = list(plans), []

    def plan_action(self, messages: list[dict], **options: bool) -> dict:
        self.asked.append((json.loads(messages[0]["content"]), options))
        return self.plans.pop(0)

    def chat(self, messages: list[dict]) -> str:
        return "It is in."


def controller(tmp_path: Path, planner: Planner, mode: str) -> ActController:
    return ActController(resident(tmp_path, mode=mode), planner)


def test_the_operator_sees_the_diff_before_and_after(app, tmp_path) -> None:
    preview = operation("replace", M + "half", source=HALF, effect="read")
    swap = operation("replace", M + "half", source=HALF)
    planner = Planner(plan("Look.", preview), plan("Shall I?"), plan("Now.", swap))
    turns = controller(tmp_path, planner, "hack")
    before = turns.handle("show me the fix first")
    assert "Shall I?" in before and "hack_app.half, not applied yet:" in before
    assert "+    return max(floor, value / 2)" in before and app.half(5) == 2
    after = turns.handle("do it")
    assert "+    return max(floor, value / 2)" in after and app.half(5) == 2.5
    assert all(options == {"hack": True} for _, options in planner.asked)
    context = planner.asked[0][0]
    assert context["mode"] == "hack" and "replace" in context["operation_semantics"]


def test_the_planner_is_not_told_about_code_in_act_mode(app, tmp_path) -> None:
    planner = Planner(plan("No."))
    controller(tmp_path, planner, "act").handle("fix half")
    ((context, options),) = planner.asked
    assert options == {} and context["mode"] == "act"
    assert "replace" not in context["operation_semantics"]
    assert "SAMANTHA=hack" not in json.dumps(context)


def test_the_first_move_and_line_turns_only_set_knobs(app, tmp_path) -> None:
    planner = Planner(plan("No."), plan("No."))
    turns = controller(tmp_path, planner, "hack")
    turns.prepare("prepare a move")
    turns.give_back("too easy")
    assert [options for _, options in planner.asked] == [{}, {}]
    assert "SAMANTHA=hack" not in json.dumps([context for context, _ in planner.asked])


def test_hack_is_a_mode_and_acts(tmp_path, monkeypatch) -> None:
    monkeypatch.setenv("SAMANTHA", "hack")
    config = Config.resolve(_dotenv_start=tmp_path)
    assert config.mode == "hack" and acts(config)
    assert not acts(Config(mode="advise"))


HOST = '''
import samantha
import time

def area(width, height):
    return width + height

first = id(area)  # a second name for the function would be replaced too
while True:
    print("area", area(3, 4), "original", id(area) == first, flush=True)
    time.sleep(0.05)
'''


def test_a_live_program_gets_the_fix_and_the_original_back(tmp_path: Path) -> None:
    fixed = "def area(width, height):\n    return width * height\n"
    path = "module:__main__::area"

    def planner(context: dict) -> dict:
        prior = context["prior_tool_results"]
        if not prior:
            return plan("I read it first.", operation("inspect", path, source=None))
        (found,) = prior[0]["results"]
        assert "return width + height" in found["value"]["source"]
        fix = operation("replace", path, source=fixed, lifetime="until_failure")
        return plan("The area is a product.", fix)

    with SmallHost(tmp_path, HOST, answers(planner), SAMANTHA="hack") as host:
        host.wait_for(r"hack mode: she can replace")
        host.wait_for(r"cold-start analysis ready")
        host.wait_for(r"area 7 original True")
        reply = host.ask("area is wrong, fix the function")
        assert "+    return width * height" in reply
        host.wait_for(r"area 12 original False")
        host.wait_for(r"replaced: app\.area, live \(\+1 -1 lines, until_failure\)")
        at = len(host.output.text)
        assert "replace module:__main__::area" in host.ask("revert all")
        for _ in range(200):
            if "area 7 original True" in host.output.text[at:]:
                break
            threading.Event().wait(0.05)
        assert "area 7 original True" in host.output.text[at:]
        (row,) = [r for r in host.journal("intervention") if r.get("code")]
        assert "-    return width + height" in row["code"][0]["diff"]
        assert not host.server.refused
