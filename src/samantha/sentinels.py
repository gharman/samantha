"""Deterministic watchers over bounded telemetry."""

from __future__ import annotations
import math
import re
import threading
import time
from collections import OrderedDict, deque
from collections.abc import Callable
from itertools import islice
from dataclasses import dataclass, field
from typing import Any

# Line templates whose repeats are counted; the least recently seen goes first.
MAX_TEMPLATES = 500


@dataclass
class WakeEvent:
    sentinel: str
    evidence: dict[str, Any]
    at: float = field(default_factory=time.time)


class Sentinels:
    def __init__(
        self,
        metrics: Any,
        rearm: dict[str, float] | None = None,
        recurrence: tuple[int, float] = (0, 0.0),
        clock: Callable[[], float] = time.time,
    ) -> None:
        self.metrics, self.seen_templates = metrics, set()
        # Sentinel and series -> when it last fired. Each fires once, unless rearm
        # names its sentinel: then it fires again that many seconds later.
        self.fired: dict[str, float] = {}
        self.rearm = rearm or {}
        # A line template seen `count` times in `window` seconds is one
        # log-recurrence event (either is 0: off).
        self.recurrence_count, self.recurrence_window = recurrence
        self.clock = clock
        # Template -> the times of its last `count` lines. An RLock: any host thread
        # can print, and a signal handler can print inside inspect_line().
        self.repeats: OrderedDict[str, deque[float]] = OrderedDict()
        self._repeats_lock = threading.RLock()

    def inspect_line(self, text: str) -> list[WakeEvent]:
        events: list[WakeEvent] = []
        if re.search(r"\b(?:ERROR|WARNING)\b", text, re.I):
            template = re.sub(r"(?:0x)?[0-9a-f]{4,}|\d+", "#", text.lower())
            if template not in self.seen_templates:
                self.seen_templates.add(template)
                events.append(
                    WakeEvent("log-novelty", {"line": text, "template": template})
                )
            if event := self._recurrence(text, template):
                events.append(event)
        return self._once(events)

    def _recurrence(self, text: str, template: str) -> WakeEvent | None:
        """An event when this template came `count` times within the window."""
        count, window = self.recurrence_count, self.recurrence_window
        if count <= 0 or window <= 0:
            return None
        now = self.clock()
        with self._repeats_lock:
            times = self.repeats.setdefault(template, deque(maxlen=count))
            self.repeats.move_to_end(template)
            while len(self.repeats) > MAX_TEMPLATES:
                self.repeats.popitem(last=False)
            times.append(now)
            span = now - times[0]
            if len(times) < count or span > window:
                return None
        evidence = {
            "line": text,
            "template": template,
            "count": count,
            "window": window,
            "span": round(span, 1),
        }
        return WakeEvent("log-recurrence", evidence, at=now)

    def inspect_metrics(self) -> list[WakeEvent]:
        events: list[WakeEvent] = []
        for name, values in self.metrics.series.items():
            # Series hold up to 4,096 points; copy only the tail on every line.
            window = list(islice(reversed(values), 25))[::-1]
            if any(not math.isfinite(value) for value in window):
                events.append(
                    WakeEvent("nan-inf", {"series": name, "values": window[-3:]})
                )
            ref = self.metrics.references.get(name)
            gap = (
                ref is not None
                and len(window) >= 20
                and ref - window[-1] > 0.05
                and abs(window[-1] - window[0]) < 0.005
            )
            # A flat series below its target is one problem: the gap wake covers
            # it, so it does not also cost a stall wake (and a model call).
            if not gap and len(window) >= 20 and max(window) - min(window) < 1e-6:
                events.append(WakeEvent("stall", {"series": name, "window": window}))
            if gap:
                evidence = {"series": name, "value": window[-1], "reference": ref}
                if line := getattr(self.metrics, "last_line", {}).get(name):
                    evidence["line"] = line
                events.append(WakeEvent("gap", evidence))
        return self._once(events)

    def _once(self, events: list[WakeEvent]) -> list[WakeEvent]:
        fresh = []
        for e in events:
            key = e.sentinel + str(
                e.evidence.get("series", e.evidence.get("template", ""))
            )
            last = self.fired.get(key)
            after = self.rearm.get(e.sentinel)
            if last is None or (after is not None and e.at - last >= after):
                self.fired[key] = e.at
                fresh.append(e)
        return fresh
