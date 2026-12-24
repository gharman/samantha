"""Constrained in-memory actuation."""

from __future__ import annotations

from typing import Any

# The modes in which she can change the program. "hack" is "act", and she can also
# replace a function with code that the model wrote (hack.py).
ACTING = frozenset({"act", "hack"})


def acts(config: Any) -> bool:
    return getattr(config, "mode", None) in ACTING
