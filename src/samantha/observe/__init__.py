"""Observation plane coordinator."""

from __future__ import annotations

import logging
import os
import threading
from collections import deque
from pathlib import Path
from typing import Any

from .logtap import LogTap, StreamTap
from .metrics import MetricStore

# How much of a log file she reads for history (samantha attach --log).
HISTORY_BYTES = 512 * 1024


class Observer:
    def __init__(self, journal: Any) -> None:
        self.journal = journal
        self.metrics = MetricStore()
        # Each line has a sequence number, so that a reader can split the output at
        # a moment (a change). An RLock: a signal handler can print inside observe().
        self.recent: deque[dict[str, Any]] = deque(maxlen=200)
        self.seq = 0
        self._recent_lock = threading.RLock()
        self.logtap = LogTap(self.observe)
        self.streamtap = StreamTap(self.observe)
        self.disabled = False
        self.on_observation: Any = None

    def start(self) -> None:
        try:
            self.logtap.start()
            self.streamtap.start()
        except Exception as exc:  # non-interference boundary
            logging.getLogger("samantha").warning("observer disabled: %s", exc)
            self.disabled = True

    def observe(self, source: str, text: str) -> None:
        if self.disabled:
            return
        try:
            found = self.metrics.ingest(text)
            event = {"source": source, "text": text[:2_000], "metrics": found}
            with self._recent_lock:
                self.seq += 1
                event["seq"] = self.seq
                self.recent.append(event)
            if found:
                self.journal.write(
                    "observation",
                    source=source,
                    payload={"text": text, "metrics": found},
                )
            if self.on_observation:
                self.on_observation(source, text)
        except Exception as exc:
            logging.getLogger("samantha").warning("observation disabled: %s", exc)
            self.disabled = True

    def stop(self) -> None:
        self.disabled = True
        self.logtap.stop()
        self.streamtap.stop()

    def read_history(self, path: Path) -> int:
        """Take in the end of a log file: what the program printed before she came.
        The numbers count as earlier points of their series; the lines wake nobody.
        Returns the number of lines."""
        with path.open("rb") as stream:
            size = stream.seek(0, os.SEEK_END)
            stream.seek(max(0, size - HISTORY_BYTES))
            text = stream.read().decode("utf-8", errors="replace")
        lines = text.splitlines()
        if size > HISTORY_BYTES:
            del lines[:1]  # it starts in the middle of a line
        lines = [line[:2_000] for line in lines if line.strip()]
        for line in lines:
            found = self.metrics.ingest(line)
            with self._recent_lock:
                self.seq += 1
                self.recent.append(
                    {"source": "log file", "text": line, "metrics": found, "seq": self.seq}
                )
        self.journal.write(
            "observation",
            source="log file",
            payload={"path": str(path), "lines": len(lines),
                     "series": sorted(self.metrics.series)[:100]},
        )
        return len(lines)

    def recent_snapshot(self, limit: int = 50) -> list[dict[str, Any]]:
        with self._recent_lock:
            return list(self.recent)[-limit:]

    def position(self) -> int:
        """The sequence number of the last observed line (0: none yet)."""
        return self.seq

    def since(self, seq: int, limit: int = 50) -> list[dict[str, Any]]:
        """The newest lines observed after position ``seq``, oldest first."""
        return [
            item for item in self.recent_snapshot(len(self.recent)) if item["seq"] > seq
        ][-limit:]

    def until(self, seq: int, limit: int = 10) -> list[dict[str, Any]]:
        """The last retained lines up to position ``seq``, oldest first."""
        return [
            item
            for item in self.recent_snapshot(len(self.recent))
            if item["seq"] <= seq
        ][-limit:]

    def add_output_rewrite(
        self,
        match: str,
        replace: str,
        source: str | None = None,
        lifetime: str = "process",
    ) -> dict[str, Any]:
        return self.streamtap.add_rewrite(match, replace, source, lifetime)

    def remove_output_rewrite(self, rule_id: str) -> bool:
        return self.streamtap.remove_rewrite(rule_id)
