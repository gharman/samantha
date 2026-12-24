"""'# daemon:' directives that the code checks: ranges and hands-off names.

Two forms are checked by the act executor, the same way as expose() bounds:

    # daemon: <name>[, <name> and <name>] ... within A-B
    # daemon: <name>[, <name> and <name>] ... hands off    (or: hands off <name>)

The parser is strict on purpose. A directive that it does not read whole (a
condition, a negation, a percentage, a second name in the middle) stays an
instruction to the model, and the startup report lists it as not enforced. A
half-read limit that looks enforced would be worse than none.
"""

from __future__ import annotations

import ast
import json
import re
import types
from collections.abc import Iterable, Iterator
from dataclasses import dataclass
from fnmatch import fnmatchcase
from typing import Any

from .introspect import LiveNode, _safe_vars, _scalar

_NAME = r"`?[A-Za-z_]\w*\*?(?:\.\w+\*?)*`?"
_NAMES = rf"{_NAME}(?:(?:\s*,\s*(?:(?:and|or)\s+)?|\s+(?:and|or)\s+){_NAME})*"
_NUMBER = r"[-+]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][-+]?\d+)?"
_LEAD = r"\s*(?:(?:keep|leave)\s+)?(?:the\s+)?"
_RANGE = re.compile(
    rf"{_LEAD}(?P<names>{_NAMES})(?P<fill>.*?)\bwithin\s+(?P<low>{_NUMBER})"
    rf"\s*(?:-|\u2013|\u2014|\.\.|\bto\b)\s*(?P<high>{_NUMBER})\s*[.;]?\s*",
    re.I,
)
_HANDS_OFF = re.compile(
    rf"{_LEAD}(?P<names>{_NAMES})(?P<fill>.*?)\bhands[ -]off\s*[.;!]?\s*", re.I
)
_HANDS_OFF_FIRST = re.compile(
    rf"\s*hands[ -]off\s*:?\s*(?:the\s+)?(?P<names>{_NAMES})(?P<fill>)\s*[.;!]?\s*",
    re.I,
)
# The word after the names must start a statement about them. "loss weights are ..."
# names neither `loss` nor `weights`.
_STATEMENT = re.compile(
    r"\s*(?:$|[,:;(\u2013\u2014-]|(?:is|are|can|may|must|should|will|has|have|stays?|"
    r"needs?|moves?|fair|allowed|ok|live|only|always)\b)",
    re.I,
)
_CONDITION = re.compile(
    r"\b(?:if|when|while|unless|until|except|but|before|after|outside|without)\b", re.I
)
_NEGATION = re.compile(r"\b(?:not|never|no|cannot)\b|n't\b", re.I)
# Another code name in the middle: the directive says more than the parser reads.
_CODE = re.compile(r"[`*\d]|\w_\w|\w\.\w|\b[A-Z][A-Z0-9]{2,}\b")
_NOT_NAMES = {
    "a", "all", "always", "an", "any", "anything", "do", "everything", "hands", "it",
    "its", "keep", "leave", "never", "no", "not", "only", "please", "that", "the",
    "these", "they", "this", "those", "we", "which", "within", "you", "your",
}  # fmt: skip


@dataclass(frozen=True)
class Limit:
    """One readable directive. bounds is None: hands off."""

    directive: str
    names: tuple[str, ...]
    bounds: tuple[float, float] | None

    def describe(self) -> str:
        names = ", ".join(self.names)
        if self.bounds is None:
            return f"{names}: hands off"
        return f"{names} within {self.bounds[0]:g} to {self.bounds[1]:g}"

    def matches(self, chain: list[str]) -> bool:
        """True when a chain of names (outermost first) ends with a limited name."""
        return any(_ends_with(chain, name.split(".")) for name in self.names)

    def reason(self, detail: str) -> str:
        return f"{detail} (# daemon: {self.directive})"


def parse(directive: str) -> Limit | None:
    """The limit that a directive states, or None when it is not a readable one."""
    text = directive.strip()
    if len(text) > 500:
        return None
    if found := _RANGE.fullmatch(text):
        bounds = float(found["low"]), float(found["high"])
        if bounds[0] > bounds[1] or _NEGATION.search(found["fill"]):
            return None
    elif found := _HANDS_OFF_FIRST.fullmatch(text) or _HANDS_OFF.fullmatch(text):
        bounds = None
        # "seed must not change, hands off" is clear; "seed is not hands off" is not.
        if _NEGATION.search(" ".join(found["fill"].split()[-2:]).rpartition(",")[2]):
            return None
    else:
        return None
    fill = found["fill"]
    if not _STATEMENT.match(fill) or _CONDITION.search(fill) or _CODE.search(fill):
        return None
    names = tuple(
        name.strip("`")
        for name in re.split(r"\s*,\s*(?:(?:and|or)\s+)?|\s+(?:and|or)\s+", found["names"])
    )
    if any(name.lower() in _NOT_NAMES for name in names):
        return None
    return Limit(text, names, bounds)


class Limits:
    """The limits of a project, and the directives that only the model reads."""

    def __init__(
        self, directives: Iterable[str] = (), sources: Iterable[str] | None = None
    ) -> None:
        self.enforced: list[Limit] = []
        self.not_enforced: list[str] = []
        texts = [str(text).strip() for text in directives]
        for text in dict.fromkeys(texts):
            if re.match(r"goal\b", text, re.I):
                continue  # a goal is not a limit
            if limit := parse(text):
                self.enforced.append(limit)
            else:
                self.not_enforced.append(text)
        if self.enforced and sources is not None:
            self._report_unknown_names(sources)

    def _report_unknown_names(self, sources: Iterable[str]) -> None:
        """A limit on a name that the source never uses checks nothing (a typo, or a
        word that is not a name). It stays, for names made at run time, but the
        report must not count it as enforced."""
        known = _identifiers(sources)
        for limit in self.enforced:
            for name in limit.names:
                if not all(
                    any(fnmatchcase(word, part) for word in known)
                    for part in name.split(".")
                ):
                    self.not_enforced.append(
                        f"{limit.directive} [no name {name!r} in the source]"
                    )

    def report(self) -> list[str]:
        """Which directives the code checks, for the startup lines and model.md."""
        lines = []
        if self.enforced:
            limits = "; ".join(limit.describe() for limit in self.enforced)
            lines.append(f"directives enforced by the code: {limits}")
        if self.not_enforced:
            texts = " | ".join(text[:160] for text in self.not_enforced)
            lines.append(
                f"directives not enforced (instructions to the model only): {texts}"
            )
        return lines

    def refusal(
        self, nodes: dict[str, LiveNode], node: LiveNode, op: str, operation: dict
    ) -> str | None:
        """Why a write operation on this node is refused; None when it is allowed.

        One live value has many paths (a local, a module global, an attribute of
        another object), so a name is resolved to the objects it reaches now, and
        the operation is checked against those objects, not against its path.
        """
        for limit in sorted(self.enforced, key=lambda item: item.bounds is not None):
            if reason := self._check(limit, nodes, node, op, operation):
                return limit.reason(reason)
        return None

    def code_refusal(
        self,
        module: types.ModuleType | None,
        qualname: str,
        sets: dict[tuple[str, ...], list[Any]],
    ) -> str | None:
        """Why a function may not be replaced (SAMANTHA=hack): it, its class, or its
        module is hands off, or the new code sets a limited name (sets: what the old
        code did not set, with the constants, or ... for other values). This reads
        the code; it cannot follow what the code does through other names."""
        inside = [part for part in qualname.split(".") if part != "<locals>"]
        chain = [*(_module_names(module) if module else []), *inside]
        for limit in self.enforced:
            if limit.bounds is None:
                for end in range(1, len(chain) + 1):
                    if limit.matches(chain[:end]):
                        return limit.reason(f"{'.'.join(chain[:end])}: hands off")
            for name, values in sets.items():
                if not limit.matches(list(name)):
                    continue
                text = ".".join(name)
                if limit.bounds is None:
                    return limit.reason(f"the new code sets {text}: hands off")
                for leaf in (leaf for value in values for leaf in _leaves(value)):
                    if not _within(leaf, limit.bounds):
                        low, high = limit.bounds
                        shown = "a value that is not a constant" if leaf is ... else leaf
                        return limit.reason(
                            f"the new code sets {text} to {shown}, and the limit is "
                            f"{low:g} to {high:g}"
                        )
        return None

    def _check(
        self,
        limit: Limit,
        nodes: dict[str, LiveNode],
        node: LiveNode,
        op: str,
        operation: dict,
    ) -> str | None:
        slots, owners = _governed(limit, nodes)
        slot = _slot(node)
        value = operation.get("value")
        governed = slot in slots or (slot is not None and slot[0] in owners)
        if op != "set":  # append, enqueue, call, intercept act on the object itself
            governed = governed or id(_read(node)) in owners
        if limit.bounds is None:
            if governed:
                return "hands off"
            if op == "set":
                inside: set[int] = set()
                _reach(_read(node), inside, None)
                if any(owner in inside for owner, _ in slots):
                    return f"replaces an object that holds {', '.join(limit.names)}"
        elif governed and op in {"set", "append", "enqueue"}:
            for leaf in _leaves(value):
                if not _within(leaf, limit.bounds):
                    low, high = limit.bounds
                    return f"{leaf!r} is outside {low:g} to {high:g}"
            return None
        for name, leaf in _named_values(limit, _names(node), op, operation):
            if limit.bounds is None:
                return f"{name}: hands off"
            for item in _leaves(leaf):
                if not _within(item, limit.bounds):
                    low, high = limit.bounds
                    return f"{name}={item!r} is outside {low:g} to {high:g}"
        return None


def _governed(
    limit: Limit, nodes: dict[str, LiveNode]
) -> tuple[set[tuple[int, Any]], set[int]]:
    """The slots (owner id, key) that a limit's names point at, and the ids of the
    objects under them."""
    slots: set[tuple[int, Any]] = set()
    owners: set[int] = set()
    for node in nodes.values():
        chain = _names(node)
        hit = limit.matches(chain) or _class_attribute_of(limit, node)
        if not hit and node.access == "exposure":
            # `sampling_weights` also covers the knob "sampling_weights.rare".
            hit = any(limit.matches(chain[:end]) for end in range(1, len(chain)))
        if hit:
            if slot := _slot(node):
                slots.add(slot)
            _reach(_read(node), owners, 0 if limit.bounds else None)
        elif limit.bounds is None and isinstance(node.parent, types.ModuleType):
            if limit.matches(_module_names(node.parent)):
                owners.add(id(node.parent))
    return slots, owners


def _reach(value: Any, found: set[int], objects: int | None, depth: int = 5) -> None:
    """Collect the ids of a value and of what it contains.

    objects: how many levels of attribute objects to enter below this one. A range
    on a weights object covers its numbers, but not all of a trainer that it links
    back to; hands off (None) covers everything that the map can reach.
    """
    if _scalar(value) or id(value) in found or len(found) > 20_000:
        return
    if isinstance(value, (tuple, frozenset)) and not value:
        return  # one shared object for all empty tuples
    found.add(id(value))
    if depth <= 0 or isinstance(value, types.ModuleType):
        return
    if isinstance(value, dict):
        children = list(value.values())
    elif isinstance(value, (list, tuple, set, frozenset)):
        children = list(value)
    else:
        if objects is not None:
            if objects < 0:
                found.discard(id(value))
                return
            objects -= 1
        if isinstance(value, (type, types.FunctionType, types.MethodType)):
            return
        children = list(_safe_vars(value).values())
    for child in children[:1_000]:
        _reach(child, found, objects, depth - 1)


def _slot(node: LiveNode) -> tuple[int, Any] | None:
    """The place a write to this node changes: (id of the owner, attribute or key)."""
    if node.access == "exposure":
        # A knob declared with obj and attr is that attribute, under another path.
        target = getattr(node.parent, "target", None)
        return (id(target[0]), target[1]) if target else (id(node.parent), "exposure")
    if node.access in {"attr", "item"}:
        return id(node.parent), node.key
    return None


def _read(node: LiveNode) -> Any:
    try:
        return node.read()
    except Exception:
        return node.value


_SEGMENT = re.compile(r'/(?:("(?:[^"\\]|\\.)*")|\[(\d+)\]|([^/]+))')


def _names(node: LiveNode) -> list[str]:
    """A node's names, outermost first: module, attribute, keys. A frame's function
    is left out: a limit on `train` is not a limit on the locals of train()."""
    kind, _, rest = node.path.partition(":")
    if node.access == "exposure":
        return str(node.key).split(".")
    if kind in {"object", "exposed"}:
        head, _, tail = rest.partition("/")
        chain = (head.rpartition(":")[0] if kind == "object" else head).split(".")
        tail = f"/{tail}" if tail else ""
    else:
        prefix, _, tail = rest.partition("::")
        root = re.match(r"[^/]*", tail).group()
        chain, tail = [root], tail[len(root) :]
        if kind == "module":
            module = node.parent if isinstance(node.parent, types.ModuleType) else None
            chain = (_module_names(module) if module else prefix.split(".")) + chain
    for text, index, name in _SEGMENT.findall(tail):
        chain.append(str(json.loads(text)) if text else index or name)
    return chain


def _module_names(module: types.ModuleType) -> list[str]:
    if module.__name__ == "__main__":  # run as a script: use the file's name
        filename = str(getattr(module, "__file__", "") or "__main__")
        return [re.split(r"[/\\]", filename)[-1].removesuffix(".py")]
    return module.__name__.split(".")


def _class_attribute_of(limit: Limit, node: LiveNode) -> bool:
    """`Bomb.speed` also names the speed of each Bomb instance."""
    if node.access != "attr" or isinstance(node.parent, (type, types.ModuleType)):
        return False
    for name in limit.names:
        *_, owner, key = ["", *name.split(".")]
        if owner and fnmatchcase(str(node.key), key):
            if any(fnmatchcase(c.__name__, owner) for c in type(node.parent).__mro__):
                return True
    return False


def _named_values(
    limit: Limit, chain: list[str], op: str, operation: dict
) -> Iterator[tuple[str, Any]]:
    """Limited names inside the operation's JSON: a new mapping for `cfg` that has
    an `lr`, or an `lr` argument of a call or an interceptor."""
    value = operation.get("value")
    sources = [value]
    if op in {"call", "intercept"}:
        if isinstance(value, dict):  # conditions only read
            value = {k: v for k, v in value.items() if not str(k).startswith("when")}
        sources = [operation.get("kwargs"), value]
    for source in sources:
        yield from _search(limit, chain, source)


def _search(limit: Limit, chain: list[str], value: Any) -> Iterator[tuple[str, Any]]:
    if isinstance(value, dict):
        for key, item in value.items():
            path = [*chain, str(key)]
            if limit.matches(path):
                yield str(key), item
            else:
                yield from _search(limit, path, item)
    elif isinstance(value, (list, tuple)):
        for item in value:
            yield from _search(limit, chain, item)


def _leaves(value: Any) -> Iterator[Any]:
    if isinstance(value, dict):
        value = list(value.values())
    if isinstance(value, (list, tuple)):
        for item in value:
            yield from _leaves(item)
    else:
        yield value


def _within(value: Any, bounds: tuple[float, float]) -> bool:
    """NaN, booleans, and anything that is not a number are not in a range."""
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return False
    return bounds[0] <= value <= bounds[1]


def _ends_with(chain: list[str], parts: list[str]) -> bool:
    tail = chain[-len(parts) :]
    return len(tail) == len(parts) and all(map(fnmatchcase, tail, parts))


def _identifiers(sources: Iterable[str]) -> set[str]:
    """Names that the project's code uses: variables, attributes, arguments, and
    strings that are names (dictionary keys, expose() names)."""
    known: set[str] = set()
    for text in sources:
        try:
            tree = ast.parse(text)
        except (SyntaxError, ValueError):  # not Python, or cut at the source budget
            known.update(re.findall(r"[A-Za-z_]\w*", re.sub(r"#.*", "", text)))
            continue
        for item in ast.walk(tree):
            for attribute in ("id", "attr", "arg", "name", "asname", "module"):
                if isinstance(word := getattr(item, attribute, None), str):
                    known.update(word.split("."))
            if isinstance(item, ast.Constant) and isinstance(item.value, str):
                if re.fullmatch(r"\w+(?:\.\w+)*", item.value):
                    known.update(item.value.split("."))
    return known
