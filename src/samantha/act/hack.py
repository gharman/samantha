"""Replace a live project function with model-written source (SAMANTHA=hack only).

The new function is compiled in the place of the old one: the same module globals, the
same closure cells (so super() and nonlocal names work), the same class for private
names. Nothing of it runs at the swap; it runs when the program calls it. The old
function object is not changed, so putting it back restores it exactly.

These checks catch mistakes. They are not a sandbox: once the program calls the new
function, it can do all that the program can do.
"""

from __future__ import annotations

import __future__
import ast
import difflib
import inspect
import linecache
import sys
import textwrap
import types
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from samantha.observe.source import IGNORED_DIRS

from .introspect import LiveNode, RuntimeGraph

MAX_SOURCE = 20_000
_FACTORY, _FAILED = "_samantha_factory", "_samantha_failed"
Definition = ast.FunctionDef | ast.AsyncFunctionDef


class HackError(ValueError):
    """Why a function cannot be replaced, or not with this source."""


class ClassSlot(LiveNode):
    """An entry of a class body. getattr() would unwrap a staticmethod or a
    classmethod; the undo must put the same object back."""

    def read(self) -> Any:
        return vars(self.parent)[self.key]


@dataclass
class Target:
    """A function of the project, and the place where the program looks it up."""

    place: LiveNode
    raw: Any  # what is in the place: the function, or its staticmethod/classmethod
    function: types.FunctionType
    owner: type | None  # the class that defines it

    @property
    def name(self) -> str:
        module = sys.modules.get(self.function.__module__)
        filename = getattr(module, "__file__", None) or self.function.__module__
        stem = Path(filename).stem if module else self.function.__module__
        return f"{stem}.{self.function.__qualname__}"

    def wrap(self, function: types.FunctionType) -> Any:
        if isinstance(self.raw, (staticmethod, classmethod)):
            return type(self.raw)(function)
        return function


@dataclass
class Source:
    text: str
    file: str
    line: int
    # The file changed after the program loaded it, so this is not what runs.
    stale: bool = False


# --- find the function ----------------------------------------------------------


def find(graph: RuntimeGraph, node: LiveNode, written: dict[int, Source]) -> Target:
    """The project function at a live path. written: her own replacements so far, by
    the id of the function."""
    if node.access not in {"attr", "item"}:
        raise HackError(
            "this path is not a place that the program looks a function up in; use "
            "module:<module>::<function> or module:<module>::<Class>/<method>"
        )
    place, owner = node, None
    if node.access == "attr" and not isinstance(node.parent, types.ModuleType):
        is_class = isinstance(node.parent, type)
        cls = node.parent if is_class else type(node.parent)
        if is_class or node.key not in getattr(node.parent, "__dict__", {}):
            owner = next((c for c in cls.__mro__ if node.key in vars(c)), None)
            if owner is None:
                raise HackError(f"{cls.__name__} has no {node.key} of its own")
            inside = owner.__qualname__.replace(".", "/")
            path = f"module:{owner.__module__}::{inside}/{node.key}"
            place = ClassSlot(path, vars(owner)[node.key], owner, node.key, "attr", True)
    raw = place.read()
    function = raw.__func__ if isinstance(raw, (staticmethod, classmethod)) else raw
    if getattr(function, "_samantha_interceptor", False):
        raise HackError("an interceptor of mine is on this function; revert it first")
    if isinstance(function, types.MethodType):
        raise HackError("this is a bound method; replace it on its class")
    if not isinstance(function, types.FunctionType):
        raise HackError(
            f"a {type(function).__name__} is not a function that is written in Python"
        )
    if function.__name__ == "<lambda>":
        raise HackError("a lambda has no source of its own to replace")
    if hasattr(function, "__wrapped__"):
        raise HackError(
            "a decorator wraps this function; a replacement would drop the decorator"
        )
    if id(function) not in written and not _in_project(graph, function):
        raise HackError(
            f"{function.__module__}.{function.__qualname__} is not this project's code"
        )
    if not place.mutable:
        raise HackError("this place is not assignable")
    return Target(place, raw, function, owner)


def _in_project(graph: RuntimeGraph, function: types.FunctionType) -> bool:
    filename = function.__code__.co_filename
    if not graph._project_file(filename):
        return False
    inside = Path(filename).resolve().relative_to(graph.root)
    return not (IGNORED_DIRS | {"dist-packages"}) & set(inside.parts)


def places(graph: RuntimeGraph, target: Target) -> list[tuple[LiveNode, Any]]:
    """The other places in the project's live state that hold this function, with
    what each holds: `from module import f`, a table of handlers, a stored method."""
    found: dict[tuple[int, Any], tuple[LiveNode, Any]] = {}
    home = (id(target.place.parent), target.place.key)
    for node in list(graph.nodes.values()):
        if node.access not in {"attr", "item"} or not node.mutable:
            continue
        slot = (id(node.parent), node.key)
        if slot == home or slot in found:
            continue
        if isinstance(node.parent, type):
            node = ClassSlot(node.path, None, node.parent, node.key, "attr", True)
        try:
            value = node.read()
        except Exception:
            continue
        # `is` only: `==` on a value of the program can run its code (numpy arrays).
        inner = value.__func__ if isinstance(value, types.MethodType) else value
        if inner is target.function or value is target.raw:
            found[slot] = node, value
    return list(found.values())


def running(function: types.FunctionType) -> bool:
    """A call of this function is active now. That call ends with the old code."""
    for frame in sys._current_frames().values():
        while frame:
            if frame.f_code is function.__code__:
                return True
            frame = frame.f_back
    return False


# --- read its source --------------------------------------------------------------


def read(target: Target, written: dict[int, Source]) -> Source:
    if known := written.get(id(target.function)):
        return known
    try:
        lines, line = inspect.getsourcelines(target.function)
    except (OSError, TypeError, SyntaxError, IndexError) as exc:
        raise HackError(f"its source is not available: {exc}") from exc
    code = target.function.__code__
    source = Source("".join(lines), code.co_filename, line)
    try:
        definition = _definition(source.text)
        same = definition.name == target.function.__name__ and _named(definition, code)
    except (HackError, SyntaxError, ValueError):
        same = False
    if not same:
        raise HackError(
            "its source is not available: the file changed after the program loaded it"
        )
    compiled = _compiled(definition, target, source.file)
    source.stale = _behavior(compiled) != _behavior(code)
    return source


def _named(definition: Definition, code: types.CodeType) -> bool:
    """The definition has the parameters of this code."""
    kinds = ("positional-only", "plain", "keyword-only", "*", "**")
    names = sorted(_parameters(definition), key=lambda item: kinds.index(item[1]))
    count = code.co_argcount + code.co_kwonlyargcount
    count += bool(code.co_flags & inspect.CO_VARARGS)
    count += bool(code.co_flags & inspect.CO_VARKEYWORDS)
    held = code.co_varnames[:count]
    return len(names) == count and all(
        name == other or other.endswith(name)  # a private name has its class in it
        for (name, _), other in zip(names, held)
    )


def _behavior(code: types.CodeType) -> tuple[Any, ...]:
    constants = tuple(
        _behavior(item) if isinstance(item, types.CodeType) else (type(item), item)
        for item in code.co_consts
    )
    return code.co_code, code.co_names, code.co_varnames, constants


def _margin(text: str) -> str:
    """The indentation of the first line that is not empty."""
    line = next((row for row in text.splitlines() if row.strip()), "")
    return line[: len(line) - len(line.lstrip())]


def fitted(text: str, old: Source) -> str:
    """The new source with the indentation of the old one. Text inside strings moves
    with it, so a string that did not change keeps its exact value."""
    text = text.strip("\n") + "\n"
    if _margin(old.text) and not _margin(text):
        text = textwrap.indent(text, _margin(old.text))
    return text


def _definition(text: str) -> Definition:
    # Source from the middle of a class is indented. Dedenting it would also change
    # the text of the strings in it, so give it a block to be in.
    inside = bool(_margin(text))
    try:
        body = ast.parse(f"if True:\n{text}" if inside else text).body
    except SyntaxError as exc:
        if inside and exc.lineno:
            exc.lineno -= 1
        raise
    if inside and len(body) == 1:
        body = ast.increment_lineno(body[0], -1).body
    if len(body) != 1 or not isinstance(body[0], Definition):
        raise HackError("the source must be one function definition and nothing else")
    return body[0]


# --- write the replacement --------------------------------------------------------


def build(
    target: Target,
    old: Source,
    text: str,
    filename: str,
    failed: Callable[[BaseException], None] | None = None,
) -> types.FunctionType:
    """The new function, ready for the target's place, from fitted() source. failed:
    called with each exception that leaves the new function (until_failure)."""
    if len(text) > MAX_SOURCE:
        raise HackError(f"the source is longer than {MAX_SOURCE} characters")
    function = target.function
    try:
        new, before = _definition(text), _definition(old.text)
        _check(new, before, function)
        defaults = _defaults(new, before, function)
        code = _compiled(new, target, filename, hook=failed is not None)
    except SyntaxError as exc:
        raise HackError(f"the source does not compile: {exc}") from exc
    cells = dict(zip(function.__code__.co_freevars, function.__closure__ or ()))
    if target.owner is not None:
        cells.setdefault("__class__", types.CellType(target.owner))
    if failed is not None:
        cells[_FAILED] = types.CellType(failed)
    made = types.FunctionType(
        code.replace(co_qualname=function.__code__.co_qualname),
        function.__globals__,
        function.__name__,
        defaults[0],
        tuple(cells[name] for name in code.co_freevars),
    )
    made.__kwdefaults__ = defaults[1]
    made.__qualname__, made.__module__ = function.__qualname__, function.__module__
    if hasattr(function, "__annotate__"):  # Python 3.14: evaluated when asked for
        made.__annotate__ = function.__annotate__
    else:
        made.__annotations__ = dict(function.__annotations__)
    made.__dict__.update(function.__dict__)
    # Tracebacks and debuggers show the new lines. No file has them.
    linecache.cache[filename] = (len(text), None, text.splitlines(True), filename)
    return made


def _check(new: Definition, old: Definition, function: types.FunctionType) -> None:
    """The callers of the old function must be able to call the new one."""
    if new.name != function.__name__:
        raise HackError(f"the source defines {new.name}, not {function.__name__}")
    if [ast.dump(d) for d in new.decorator_list] not in (
        [],
        [ast.dump(d) for d in old.decorator_list],
    ):
        raise HackError("a replacement cannot add or change decorators")
    new.decorator_list = []
    if getattr(new, "type_params", None):
        raise HackError("a replacement cannot have type parameters")
    if type(new) is not type(old) or _yields(new) != _yields(old):
        raise HackError(
            "a replacement must stay what the function is: a plain function, a "
            "generator, or a coroutine"
        )
    had, has = _parameters(old), _parameters(new)
    if has[: len(had)] != had:
        raise HackError(
            f"its parameters must stay as they are: ({ast.unparse(old.args)}). New ones "
            "go at the end and need a default"
        )
    required = {name for name, _ in has[len(had) :]} - set(_default_expressions(new))
    if required:
        raise HackError(f"new parameters need a default: {', '.join(sorted(required))}")


def _parameters(definition: Definition) -> list[tuple[str, str]]:
    args = definition.args
    found = [(a.arg, "positional-only") for a in args.posonlyargs]
    found += [(a.arg, "plain") for a in args.args]
    found += [(args.vararg.arg, "*")] if args.vararg else []
    found += [(a.arg, "keyword-only") for a in args.kwonlyargs]
    found += [(args.kwarg.arg, "**")] if args.kwarg else []
    return found


def _default_expressions(definition: Definition) -> dict[str, ast.expr]:
    args = definition.args
    plain = [*args.posonlyargs, *args.args]
    found = {a.arg: d for a, d in zip(reversed(plain), reversed(args.defaults))}
    pairs = zip(args.kwonlyargs, args.kw_defaults)
    return found | {a.arg: d for a, d in pairs if d is not None}


def _defaults(
    new: Definition, old: Definition, function: types.FunctionType
) -> tuple[tuple[Any, ...] | None, dict[str, Any] | None]:
    """The default values. One that did not change is the same object as before; a
    new one is a literal, so no code runs at the swap."""
    before = _default_expressions(old)
    code = function.__code__
    plain = code.co_varnames[: code.co_argcount]
    values = dict(zip(reversed(plain), reversed(function.__defaults__ or ())))
    values |= function.__kwdefaults__ or {}
    result = {}
    for name, expression in _default_expressions(new).items():
        same = name in before and ast.dump(before[name]) == ast.dump(expression)
        if same and name in values:
            result[name] = values[name]
            continue
        try:
            result[name] = ast.literal_eval(expression)
        except ValueError:
            raise HackError(
                f"the new default of {name} must be a literal value"
            ) from None
    if missing := [name for name in before if name not in result]:
        raise HackError(f"these parameters need their default: {', '.join(missing)}")
    names = [a.arg for a in [*new.args.posonlyargs, *new.args.args]]
    positional = tuple(result[name] for name in names if name in result)
    keywords = {a.arg: result[a.arg] for a in new.args.kwonlyargs if a.arg in result}
    return positional or None, keywords or None


def _yields(definition: Definition) -> bool:
    """A yield of this function's own, not of a function inside it."""
    pending: list[ast.AST] = list(definition.body)
    while pending:
        item = pending.pop()
        if isinstance(item, (ast.Yield, ast.YieldFrom)):
            return True
        if not isinstance(item, (Definition, ast.Lambda, ast.ClassDef)):
            pending.extend(ast.iter_child_nodes(item))
    return False


def _compiled(
    definition: Definition, target: Target, filename: str, hook: bool = False
) -> types.CodeType:
    """Compile the definition in the scope of the function that it replaces: inside a
    function that has its closure names, and inside its class."""
    function = target.function
    definition.decorator_list, definition.type_params = [], []
    # Defaults and annotations are set on the function object; see build().
    if hook:
        _report_failures(definition)
    body: ast.stmt = definition
    names = [n for n in function.__code__.co_freevars if n != "__class__"]
    if target.owner is not None:
        body = ast.ClassDef(target.owner.__name__, [], [], [definition], [], type_params=[])
    names += [_FAILED] if hook else []
    arguments = ast.arguments([], [ast.arg(n) for n in names], None, [], [], None, [])
    factory = ast.FunctionDef(_FACTORY, arguments, [body], [], type_params=[])
    tree = ast.fix_missing_locations(ast.Module([factory], []))
    flags = function.__code__.co_flags & __future__.annotations.compiler_flag
    code = compile(tree, filename, "exec", flags=flags, dont_inherit=True)
    path = [_FACTORY, *([target.owner.__name__] if target.owner else []), definition.name]
    for name in path:
        code = next(
            item
            for item in code.co_consts
            if isinstance(item, types.CodeType) and item.co_name == name
        )
    return code


def _report_failures(definition: Definition) -> None:
    """Put the body in `try: ... except Exception as error: failed(error); raise`. It
    works in a coroutine and in a generator too, where a wrapper would not."""
    documented = ast.get_docstring(definition, clean=False) is not None
    start, body = definition.body[:documented], definition.body[documented:]
    if not body:
        return
    handler = ast.parse(
        f"try:\n    pass\nexcept Exception as _samantha_error:\n"
        f"    {_FAILED}(_samantha_error)\n    raise\n"
    ).body[0]
    assert isinstance(handler, ast.Try)
    handler.body = body
    definition.body = [*start, handler]


# --- show the change ----------------------------------------------------------------


def diff(name: str, old: Source, text: str) -> str:
    rows = difflib.unified_diff(
        old.text.splitlines(), text.splitlines(), f"{name} (before)", f"{name} (after)",
        lineterm="",
    )  # fmt: skip
    return "\n".join(rows)


def size(changes: str) -> str:
    rows = changes.splitlines()[2:]
    added = sum(row.startswith("+") for row in rows)
    return f"+{added} -{sum(row.startswith('-') for row in rows)} lines"


# --- what the new code sets (for '# daemon:' directives) ------------------------------


Stores = dict[tuple[str, ...], dict[str, Any]]


def new_stores(old: str, new: str, owner: type | None) -> dict[tuple[str, ...], list[Any]]:
    """What the new code sets that the old code does not set, or not to that value."""
    before, found = stores(old, owner), {}
    for name, values in stores(new, owner).items():
        changed = [v for text, v in values.items() if text not in before.get(name, {})]
        if changed:
            found[name] = changed
    return found


def stores(text: str, owner: type | None) -> Stores:
    """The names outside the function that its code sets, as chains of names. Each has
    the values as {code: constant, or ... for anything else}. Local variables are not
    in it."""
    definition = _definition(text)
    outer: set[str] = set()
    for item in ast.walk(definition):
        if isinstance(item, (ast.Global, ast.Nonlocal)):
            outer.update(item.names)
    found: Stores = {}

    def chain(item: ast.expr) -> list[str]:
        if isinstance(item, ast.Name):
            return [owner.__name__ if owner and item.id in {"self", "cls"} else item.id]
        if isinstance(item, ast.Attribute):
            return [*chain(item.value), item.attr]
        if isinstance(item, ast.Subscript):
            key = item.slice.value if isinstance(item.slice, ast.Constant) else "?"
            return [*chain(item.value), str(key)]
        return ["?"]

    def store(item: ast.expr, how: ast.AST, value: Any = ...) -> None:
        if isinstance(item, (ast.Tuple, ast.List)):
            for part in item.elts:
                store(part, how)
        elif isinstance(item, ast.Starred):
            store(item.value, how)
        elif not isinstance(item, ast.Name) or item.id in outer:
            found.setdefault(tuple(chain(item)), {})[ast.unparse(how)] = value

    for item in ast.walk(definition):
        if isinstance(item, ast.Assign):
            for part in item.targets:
                store(part, item.value, _constant(item.value))
        elif isinstance(item, ast.AnnAssign) and item.value is not None:
            store(item.target, item.value, _constant(item.value))
        elif isinstance(item, (ast.AugAssign, ast.NamedExpr)):
            store(item.target, item)
        elif isinstance(item, (ast.For, ast.AsyncFor)):
            store(item.target, item.iter)
        elif isinstance(item, ast.Delete):
            for part in item.targets:
                store(part, item)
        elif isinstance(item, ast.withitem) and item.optional_vars is not None:
            store(item.optional_vars, item.context_expr)
        elif isinstance(item, ast.Call) and len(item.args) == 3:
            if isinstance(item.func, ast.Name) and item.func.id == "setattr":
                name = _constant(item.args[1])
                key = name if isinstance(name, str) else "?"
                values = found.setdefault((*chain(item.args[0]), key), {})
                values[ast.unparse(item.args[2])] = _constant(item.args[2])
    return found


def _constant(item: ast.expr) -> Any:
    try:
        return ast.literal_eval(item)
    except ValueError:
        return ...
