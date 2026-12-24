"""A WARNING or ERROR line that keeps repeating wakes Samantha again."""

import json
from pathlib import Path
from types import SimpleNamespace

import pytest

from samantha._boot import Config
from samantha.cognition.harness import Cognition
from samantha.observe.metrics import MetricStore
from samantha.sentinels import MAX_TEMPLATES, Sentinels, WakeEvent
from samantha.state import Journal


class Clock:
    def __init__(self) -> None:
        self.now = 1_000.0

    def __call__(self) -> float:
        return self.now


def sentinels(count: int = 5, window: float = 120.0) -> tuple[Sentinels, Clock]:
    clock = Clock()
    made = Sentinels(
        MetricStore(),
        rearm={"log-recurrence": 600.0},
        recurrence=(count, window),
        clock=clock,
    )
    return made, clock


def feed(
    made: Sentinels, clock: Clock, times: int, step: float = 0.0
) -> list[WakeEvent]:
    events = []
    for number in range(times):
        events += made.inspect_line(f"WARNING: player hit, deaths {number}")
        clock.now += step
    return events


def names(events: list[WakeEvent]) -> list[str]:
    return [event.sentinel for event in events]


def test_a_repeating_line_fires_novelty_then_recurrence() -> None:
    made, clock = sentinels()
    events = feed(made, clock, 5, step=2.0)
    assert names(events) == ["log-novelty", "log-recurrence"]
    assert events[1].evidence == {
        "line": "WARNING: player hit, deaths 4",
        "template": "warning: player hit, deaths #",
        "count": 5,
        "window": 120.0,
        "span": 8.0,
    }


def test_a_steady_failure_fires_once_per_rearm_delay() -> None:
    made, clock = sentinels()
    feed(made, clock, 5)
    assert feed(made, clock, 5) == []
    clock.now += 599
    assert feed(made, clock, 5) == []
    clock.now += 1
    assert names(feed(made, clock, 5)) == ["log-recurrence"]


def test_lines_outside_the_window_do_not_count_together() -> None:
    made, clock = sentinels()
    assert names(feed(made, clock, 4)) == ["log-novelty"]
    clock.now += 121
    assert feed(made, clock, 4) == []


@pytest.mark.parametrize("count, window", [(0, 120.0), (5, 0.0)])
def test_recurrence_can_be_turned_off(count: int, window: float) -> None:
    made, clock = sentinels(count, window)
    assert names(feed(made, clock, 50)) == ["log-novelty"]
    assert not made.repeats


def test_template_counts_are_bounded_and_keep_the_line_that_repeats() -> None:
    made, clock = sentinels()
    feed(made, clock, 4)
    for number in range(600):
        word = "".join(chr(ord("g") + int(digit)) for digit in str(number))
        made.inspect_line(f"ERROR in part {word}")
        if number == 300:
            # Seen again: this template is no longer the oldest.
            assert names(feed(made, clock, 1)) == ["log-recurrence"]
    assert len(made.repeats) == MAX_TEMPLATES == 500
    assert "warning: player hit, deaths #" in made.repeats


def test_settings_are_resolved_and_validated(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.chdir(tmp_path)
    default = Config.resolve()
    assert (default.recurrence_count, default.recurrence_window) == (5, 120.0)
    monkeypatch.setenv("SAMANTHA_RECURRENCE_COUNT", "3")
    monkeypatch.setenv("SAMANTHA_RECURRENCE_WINDOW", "30")
    config = Config.resolve()
    assert (config.recurrence_count, config.recurrence_window) == (3, 30.0)
    monkeypatch.setenv("SAMANTHA_RECURRENCE_COUNT", "0")
    assert Config.resolve().recurrence_count == 0
    monkeypatch.setenv("SAMANTHA_RECURRENCE_COUNT", "1")
    config = Config.resolve()
    assert config.recurrence_count == 2
    assert any("SAMANTHA_RECURRENCE_COUNT" in warning for warning in config.warnings)


def test_the_wake_says_how_often_the_line_repeated(tmp_path: Path) -> None:
    prompts: list[str] = []

    class LLM:
        def complete(self, messages: list[dict], signature: str = "") -> dict:
            prompts.append(messages[0]["content"])
            return {"assessment": "ok", "actions": []}

    current = SimpleNamespace(
        config=Config(mode="advise"),
        journal=Journal(tmp_path, "run"),
        state=tmp_path,
    )
    made, clock = sentinels()
    novelty, recurrence = feed(made, clock, 5, step=2.0)
    cognition = Cognition(current, LLM())
    cognition.wake(novelty)
    cognition.wake(recurrence)
    first, second = (json.loads(p[p.index('{"event"') :]) for p in prompts)
    assert "meaning" not in first
    assert second["event"] == "log-recurrence"
    assert "this line repeated 5 times in 8 s" in second["meaning"]
