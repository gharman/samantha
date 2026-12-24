"""Audited generic runtime operations and intervention groups."""

from __future__ import annotations

import asyncio
import builtins
import gc
import inspect
import logging
import queue
import sys
import threading
import time
import types
import uuid
from dataclasses import dataclass, field
from itertools import islice
from typing import Any

from . import hack
from .directives import _slot
from .introspect import LiveNode, RuntimeGraph, _preview
from .onthread import owner_thread, run_on_thread


@dataclass
class OperationResult:
    op: str
    path: str
    ok: bool
    detail: str
    verified: bool = False
    value: Any = None

    def as_dict(self) -> dict[str, Any]:
        return {
            "op": self.op,
            "path": self.path,
            "ok": self.ok,
            "detail": self.detail,
            "verified": self.verified,
            "value": _json_safe(self.value),
        }


@dataclass
class InterventionGroup:
    id: str
    intent: str
    lifetime: str
    results: list[OperationResult] = field(default_factory=list)
    undo: list[tuple[LiveNode, Any]] = field(default_factory=list)
    rewrites: list[str] = field(default_factory=list)
    # Write operations with no inverse (append, enqueue, a call): "op path".
    permanent: list[str] = field(default_factory=list)
    status: str = "active"
    expires_at: float | None = None
    # Observer.position() just before the first operation ran: it splits the program
    # output into before and after the change. None: no observer.
    output_position: int | None = None
    # Functions that this group replaced (SAMANTHA=hack), for the journal: the old and
    # new source, the diff, the reason, and the evidence.
    code: list[dict[str, Any]] = field(default_factory=list)

    def summary(self) -> dict[str, Any]:
        summary = {
            "id": self.id,
            "intent": self.intent,
            "lifetime": self.lifetime,
            "status": self.status,
            "changes": [f"{r.op} {r.path}" for r in self.results if r.ok],
        }
        if self.expires_at is not None:
            summary["expires_in_s"] = max(0, round(self.expires_at - time.time()))
        return summary


DEFAULT_TEMPORARY_S = 120.0
STALE = "the file changed after the program loaded it, so its source is not what ran"
# How long leave() waits for an operation that is still running.
LEAVE_WAIT_S = 20.0


class RuntimeOperator:
    """Execute only fixed operations against already-live Python objects."""

    def __init__(self, resident: Any) -> None:
        self.resident = resident
        self.graph = RuntimeGraph(resident.root)
        self.groups: dict[str, InterventionGroup] = {}
        self._locks: dict[str, threading.Lock] = {}
        # One group runs, or everything is reverted, at a time.
        self.running = threading.RLock()
        # True after leave(): nothing changes any more.
        self.closed = False
        # Model-written functions are possible in this mode only.
        self.hack = getattr(getattr(resident, "config", None), "mode", None) == "hack"
        # The functions that she wrote, and the source of each by its id.
        self.made: list[types.FunctionType] = []
        self.written: dict[int, hack.Source] = {}

    def inventory(
        self, query: str | None = None, limit: int = 500
    ) -> list[dict[str, Any]]:
        self.graph.refresh()
        return self.graph.snapshot(query, limit)

    def declared_knobs(self) -> list[dict[str, Any]]:
        """Knobs the host declared with ``samantha.expose``, from the last refresh."""
        knobs = []
        for path, node in list(self.graph.nodes.items()):
            if node.access != "exposure":
                continue
            item = self.graph.describe(node)
            item.update(
                bounds=node.parent.bounds,
                kind=node.parent.kind,
                protected=bool(self._protected(path)),
                # The value when the host declared it (samantha.expose).
                start=_json_safe(getattr(node.parent, "start", None)),
            )
            knobs.append(item)
        return knobs

    def execute(
        self,
        intent: str,
        operations: list[dict[str, Any]],
        lifetime: str = "contextual",
    ) -> InterventionGroup:
        with self.running:
            if self.closed:
                raise RuntimeError("Samantha has left this program")
            return self._execute(intent, operations, lifetime)

    def _execute(
        self, intent: str, operations: list[dict[str, Any]], lifetime: str
    ) -> InterventionGroup:
        self.graph.refresh()
        group = InterventionGroup(uuid.uuid4().hex[:10], intent, lifetime)
        self.groups[group.id] = group
        # After the refresh: it can take long enough for the program to print more.
        observer = getattr(self.resident, "observer", None)
        if observer and hasattr(observer, "position"):
            group.output_position = observer.position()
        for operation in operations:
            result = self._execute_one(group, operation)
            group.results.append(result)
            if result.ok and _has_no_inverse(operation):
                group.permanent.append(f"{result.op} {result.path}")
        if not any(result.ok for result in group.results):
            group.status = "failed"
        elif group.lifetime == "temporary" and (group.undo or group.rewrites):
            self._expire_later(group, operations)
        self.resident.journal.write(
            "intervention",
            id=group.id,
            knob="runtime-group",
            old=None,
            new=[result.as_dict() for result in group.results],
            prediction={"intent": intent, "lifetime": group.lifetime},
            status=group.status,
            **({"code": group.code} if group.code else {}),
        )
        return group

    def revertible(self) -> list[InterventionGroup]:
        """Groups whose changes are still installed, oldest first."""
        return [
            group
            for group in self.groups.values()
            if group.status == "active" and (group.undo or group.rewrites)
        ]

    def _expire_later(
        self, group: InterventionGroup, operations: list[dict[str, Any]]
    ) -> None:
        durations = [
            float(op["duration_s"])
            for op in operations
            if isinstance(op.get("duration_s"), (int, float)) and op["duration_s"] > 0
        ]
        duration = max(durations, default=DEFAULT_TEMPORARY_S)
        group.expires_at = time.time() + duration
        timer = threading.Timer(
            duration,
            self._auto_revert,
            (group.id, f"temporary ({duration:g}s) elapsed"),
        )
        timer.daemon = True
        timer.start()

    def on_failure(self, reason: str) -> list[str]:
        """Revert every active until_failure group; returns the reverted ids."""
        reverted = []
        for group in list(self.groups.values()):
            if group.lifetime == "until_failure" and group.status == "active":
                if self._auto_revert(group.id, f"failure observed: {reason}"):
                    reverted.append(group.id)
        return reverted

    def _auto_revert(self, group_id: str, reason: str) -> bool:
        group = self.groups.get(group_id)
        if not group or group.status != "active":
            return False
        ok = self.revert(group_id, reason)
        logging.getLogger("samantha").info(
            "reverted intervention %s (%s): %s", group_id, group.intent, reason
        )
        return ok

    def revert(self, group_id: str, reason: str = "operator request") -> bool:
        group = self.groups.get(group_id)
        if not group or group.status == "reverted":
            return False
        ok = not self._undo(group)
        self.resident.journal.write(
            "revert", intervention_id=group.id, reason=reason, verified=ok
        )
        return ok

    def revert_all(
        self, reason: str = "operator request", but: InterventionGroup | None = None
    ) -> dict[str, list[str]]:
        """Revert every open change group, newest first, as one journal entry.

        "reverted" has the changes that are undone, "failed" what is still changed,
        and "permanent" the operations of this session that have no inverse."""
        reverted, failed, ids = [], [], []
        with self.running:
            for group in reversed(list(self.groups.values())):
                if group is but or group.status not in {"active", "revert_failed"}:
                    continue
                if not (group.undo or group.rewrites):
                    continue
                problems = self._undo(group)
                ids.append(group.id)
                failed += problems
                if not problems:
                    reverted += group.summary()["changes"]
            permanent = [
                change
                for group in self.groups.values()
                if group is not but
                for change in group.permanent
            ]
            self.resident.journal.write(
                "revert",
                intervention_id="all",
                groups=ids,
                reason=reason,
                verified=not failed,
                reverted=reverted,
                failed=failed,
                permanent=permanent,
            )
        return {"reverted": reverted, "failed": failed, "permanent": permanent}

    def leave(self) -> dict[str, list[str]]:
        """Before she leaves the program: undo what cannot work without her.

        An interceptor and an output rewrite run her code, and temporary and
        until_failure changes wait for her to undo them. Other changes stay, and
        "kept" lists them."""
        undone, failed, kept = [], [], []
        # A call into the program can take long; do not wait for it without end.
        if not self.running.acquire(timeout=LEAVE_WAIT_S):
            raise RuntimeError("a change is still running; try again when it is done")
        try:
            self.closed = True
            for group in reversed(self.revertible()):
                changes = group.summary()["changes"]
                if not (
                    group.lifetime in {"temporary", "until_failure"}
                    or group.rewrites
                    or any(_is_interceptor(node) for node, _ in group.undo)
                ):
                    kept += changes
                elif problems := self._undo(group):
                    failed += problems
                else:
                    undone += changes
            self.resident.journal.write(
                "revert", intervention_id="leave", reason="she left the program",
                verified=not failed, reverted=undone, failed=failed, kept=kept,
            )  # fmt: skip
        finally:
            self.running.release()
        return {"undone": undone, "failed": failed, "kept": kept}

    def _undo(self, group: InterventionGroup) -> list[str]:
        """Write a group's old values back; returns what could not be restored."""
        failed = []
        for node, old in reversed(group.undo):
            try:
                node.write(old)
                if not (node.read() is old or node.read() == old):
                    failed.append(f"{node.path}: the old value did not persist")
            except Exception as exc:
                failed.append(f"{node.path}: {type(exc).__name__}: {exc}")
            else:
                self._inherit(group, node, old)
        observer = getattr(self.resident, "observer", None)
        for rule_id in group.rewrites:
            if observer and hasattr(observer, "remove_output_rewrite"):
                observer.remove_output_rewrite(rule_id)
        group.status = "revert_failed" if failed else "reverted"
        return failed

    def _inherit(self, group: InterventionGroup, node: LiveNode, old: Any) -> None:
        """Give this group's old value to the next open change of the same place.

        That change recorded the value that this group had set. Reverting it later
        would bring this group's value back instead of the one before both."""
        groups = list(self.groups.values())
        slot = _slot(node)
        for later in groups[groups.index(group) + 1 :]:
            if later.status != "active" or slot is None:
                continue
            for index, (other, _) in enumerate(later.undo):
                if _slot(other) == slot:
                    later.undo[index] = (other, old)
                    return

    def _execute_one(
        self, group: InterventionGroup, operation: dict[str, Any]
    ) -> OperationResult:
        op = str(operation.get("op", ""))
        path = str(operation.get("path", ""))
        if error := operation.get("decode_error"):
            return OperationResult(op, path, False, str(error))
        if op in {"search", "inspect"}:
            return self._read_operation(op, path, operation)
        if op == "revert":
            return self._revert_operation(group, path)
        if op == "emit":
            message = str(operation.get("value") or "")
            logging.getLogger("samantha").info("operator receipt: %s", message)
            return OperationResult(
                op, "samantha.logger", True, "receipt emitted", True, message
            )
        if op == "rewrite_output":
            try:
                return self._rewrite_output(group, operation)
            except Exception as exc:
                return OperationResult(
                    op, "stdio", False, f"{type(exc).__name__}: {exc}"
                )
        if op == "replace":
            try:
                return self._replace(group, path, operation)
            except Exception as exc:
                known = isinstance(exc, (hack.HackError, KeyError))
                detail = str(exc) if known else f"{type(exc).__name__}: {exc}"
                return OperationResult(op, path, False, detail)
        try:
            node = self.graph.get(path)
        except KeyError as exc:
            return OperationResult(op, path, False, str(exc))
        if reason := self._protected(path):
            return OperationResult(op, path, False, reason)
        lock = self._locks.setdefault(path, threading.Lock())
        if not lock.acquire(blocking=False):
            return OperationResult(
                op, path, False, "path has a conflicting intervention"
            )
        try:
            if reason := self.limited(node, operation):
                return OperationResult(op, path, False, reason)
            return self._mutate(group, node, operation)
        except Exception as exc:
            return OperationResult(op, path, False, f"{type(exc).__name__}: {exc}")
        finally:
            lock.release()

    def _revert_operation(
        self, group: InterventionGroup, target: str
    ) -> OperationResult:
        if target == "all":
            done = self.revert_all(but=group)
            ok = not done["failed"]
            detail = f"reverted {len(done['reverted'])} change(s)"
            if done["failed"]:
                detail += f"; could not revert {'; '.join(done['failed'])}"
            if done["permanent"]:
                detail += f"; no inverse: {'; '.join(done['permanent'])}"
            return OperationResult("revert", target, ok, detail, ok)
        candidates = [item for item in self.revertible() if item is not group]
        if target in {"", "last"}:
            chosen = candidates[-1] if candidates else None
        else:
            chosen = next((item for item in candidates if item.id == target), None)
        if chosen is None:
            return OperationResult(
                "revert", target, False, "no active intervention matches"
            )
        ok = self.revert(chosen.id)
        detail = f"reverted {chosen.id} ({chosen.intent})" if ok else "revert failed"
        return OperationResult("revert", chosen.id, ok, detail, ok)

    def _read_operation(
        self, op: str, path: str, operation: dict[str, Any]
    ) -> OperationResult:
        if op == "search":
            query = str(operation.get("query") or "")
            found = self.graph.snapshot(query, limit=100, only_matches=True)
            return OperationResult(
                op, path, True, f"found {len(found)} paths", True, found
            )
        try:
            value = self.graph.describe(path)
            if self.hack and value.get("callable"):
                value.update(self._source_of(path))
            return OperationResult(op, path, True, "inspected live path", True, value)
        except KeyError as exc:
            return OperationResult(op, path, False, str(exc))

    def _mutate(
        self, group: InterventionGroup, node: LiveNode, operation: dict[str, Any]
    ) -> OperationResult:
        op, path = str(operation["op"]), node.path
        value = operation.get("value")
        value = self._resolve_refs(value)
        if op == "set":
            old = node.read()
            node.write(value)
            verified = node.read() == value
            if verified:
                group.undo.append((node, old))
            if verified and (shadowing := self.graph.shadowing_instances(node)):
                # The class attribute changed, but these instances carry their own
                # value and never read it; reporting "verified" would be false.
                example = next(iter(self.graph.instance_paths(node)), None)
                hint = f" (e.g. {example})" if example else ""
                return OperationResult(
                    op,
                    path,
                    True,
                    f"class attribute changed but shadowed by {len(shadowing)} live "
                    f"instance(s); set the instance path instead{hint}",
                    False,
                    node.read(),
                )
            return OperationResult(
                op,
                path,
                verified,
                "assignment verified" if verified else "assignment did not persist",
                verified,
                node.read(),
            )
        if op in {"append", "enqueue"}:
            target = node.read()
            before = _length(target)
            if op == "enqueue" and hasattr(target, "put"):
                target.put(value)
            elif hasattr(target, "append"):
                target.append(value)
            else:
                raise TypeError("target supports neither put nor append")
            after = _length(target)
            verified = before is None or after == before + 1
            return OperationResult(op, path, True, "value inserted", verified, value)
        if op == "call":
            target = node.read()
            if not callable(target):
                raise TypeError("target is not callable")
            if not self._callable_allowed(target):
                raise PermissionError(
                    "callable is an explicitly barred execution primitive"
                )
            args = self._resolve_refs(operation.get("args") or [])
            kwargs = self._resolve_refs(operation.get("kwargs") or {})
            detail = "existing callable returned"
            try:
                result = target(*args, **kwargs)
            except Exception as exc:
                # Objects bound to the thread that created them refuse the chat
                # thread; run the call on that thread at its next line instead.
                owner = owner_thread(exc)
                if owner is None or owner == threading.get_ident():
                    raise
                result = run_on_thread(owner, lambda: target(*args, **kwargs))
                detail = f"existing callable returned on its owning thread {owner}"
            if inspect.isawaitable(result):
                result = _await_on_host(result)
            return OperationResult(op, path, True, detail, True, result)
        if op == "intercept":
            return self._intercept(group, node, operation)
        raise ValueError(f"unsupported operation: {op}")

    def _intercept(
        self, group: InterventionGroup, node: LiveNode, operation: dict[str, Any]
    ) -> OperationResult:
        original = node.read()
        if not callable(original) or not node.mutable:
            raise TypeError("interception requires an assignable callable")
        if not self._callable_allowed(original):
            raise PermissionError(
                "callable is an explicitly barred execution primitive"
            )
        overrides = operation.get("kwargs") or {}
        metadata = operation.get("value") or {}
        lifetime = operation.get("lifetime") or group.lifetime
        signature = inspect.signature(original)
        restored = False
        output_rewrite_activated = False
        aliases = self._aliases_of(original, node)

        def wrapper(*args: Any, **kwargs: Any) -> Any:
            nonlocal output_rewrite_activated, restored
            if restored:
                # A fired one-shot is inert even through references taken earlier.
                return original(*args, **kwargs)
            bound = signature.bind_partial(*args, **kwargs)
            condition = metadata.get("when", {}) if isinstance(metadata, dict) else {}
            contains = (
                metadata.get("when_contains", {}) if isinstance(metadata, dict) else {}
            )
            matches = _matches(bound.arguments, condition, contains)
            if matches:
                _patch_arguments(bound.arguments, metadata)
                for name, value in overrides.items():
                    if name in signature.parameters:
                        bound.arguments[name] = value
                    else:
                        var_keyword = next(
                            (
                                name
                                for name, parameter in signature.parameters.items()
                                if parameter.kind is inspect.Parameter.VAR_KEYWORD
                            ),
                            None,
                        )
                        if not var_keyword:
                            raise TypeError(f"callable has no argument named {name}")
                        extras = dict(bound.arguments.get(var_keyword, {}))
                        extras[name] = value
                        bound.arguments[var_keyword] = extras
                rewrite = metadata.get("activate_output_rewrite")
                if isinstance(rewrite, dict) and not output_rewrite_activated:
                    observer = getattr(self.resident, "observer", None)
                    if not observer or not hasattr(observer, "add_output_rewrite"):
                        raise RuntimeError("output observation is unavailable")
                    observer.add_output_rewrite(
                        str(rewrite["match"]),
                        str(rewrite.get("replace", "")),
                        rewrite.get("source"),
                        str(rewrite.get("lifetime", "one_shot")),
                    )
                    output_rewrite_activated = True
            if matches and lifetime == "one_shot" and not restored:
                for target in (node, *aliases):
                    target.write(original)
                restored = True
            try:
                result = original(*bound.args, **bound.kwargs)
            except Exception as exc:
                if lifetime == "until_failure":
                    self._auto_revert(group.id, f"{node.path} raised {exc!r}")
                raise
            if matches and isinstance(metadata, dict):
                result = _transform_result(result, metadata)
            receipt = metadata.get("receipt") if isinstance(metadata, dict) else None
            if matches and receipt:
                logging.getLogger("samantha").info(
                    "operator receipt: %s",
                    str(receipt).replace("{result}", str(result)),
                )
            return result

        # Callers that did `from module import f` hold their own reference; patch
        # those module globals too, or the receipt verifies a change nobody calls.
        for alias in aliases:
            alias.write(wrapper)
            group.undo.append((alias, original))

        wrapper.__name__ = getattr(original, "__name__", "samantha_interceptor")
        # The wrapper stands in for the host's callable: with Samantha's own module
        # name it would drop off the live graph (introspect._samantha_owned).
        wrapper.__module__ = getattr(original, "__module__", None)
        wrapper.__wrapped__ = original
        wrapper._samantha_interceptor = True
        node.write(wrapper)
        # Even one-shot interceptors are revertible until they fire; restoring the
        # original afterwards is a no-op.
        group.undo.append((node, original))
        verified = node.read() is wrapper
        return OperationResult(
            "intercept",
            node.path,
            verified,
            f"installed {lifetime} argument interceptor"
            + (f" (+{len(aliases)} imported references)" if aliases else ""),
            verified,
            {"overrides": overrides, "lifetime": lifetime},
        )

    def _source_of(self, path: str) -> dict[str, Any]:
        """For the planner in hack mode: the source of a function, and whether it can
        be replaced."""
        try:
            target = hack.find(self.graph, self.graph.get(path), self.written)
            source = hack.read(target, self.written)
        except hack.HackError as exc:
            return {"replaceable": f"no: {exc}"}
        found = {"replaceable": "yes", "source": source.text, "file": source.file}
        if source.stale:
            found["source_note"] = STALE
        return found

    def _replace(
        self, group: InterventionGroup, path: str, operation: dict[str, Any]
    ) -> OperationResult:
        """Put model-written source in the place of a project function."""
        if not self.hack:
            raise hack.HackError(
                "replacing a function needs SAMANTHA=hack; in this mode no code from the "
                "model runs"
            )
        lifetime = str(operation.get("lifetime") or group.lifetime)
        if lifetime == "one_shot":
            raise hack.HackError("replace has no one_shot; use temporary or until_failure")
        target = hack.find(self.graph, self.graph.get(path), self.written)
        function, place, name = target.function, target.place, target.name
        inside = function.__qualname__.replace(".", "/")
        for known in (path, place.path, f"module:{function.__module__}::{inside}"):
            if reason := self._protected(known):
                raise hack.HackError(reason)
        if reason := self.limited(place, operation):
            raise hack.HackError(reason)
        if not str(operation.get("source") or "").strip():
            raise hack.HackError("source is empty; it must hold the whole new function")
        old = hack.read(target, self.written)
        text = hack.fitted(str(operation["source"]), old)
        filename = f"<samantha {group.id} {function.__qualname__}>"

        first = threading.Lock()

        def put_back(why: str, wait: float) -> bool:
            if not self.running.acquire(timeout=wait):
                return False
            try:
                self._auto_revert(group.id, why)
            finally:
                self.running.release()
            return True

        def failed(error: BaseException) -> None:
            """until_failure, in the host's thread: the old function is back before the
            exception goes on, unless an operation runs at this moment."""
            if not first.acquire(blocking=False):
                return
            why = f"{name} raised {type(error).__name__}"
            if not put_back(why, 1):
                threading.Thread(target=put_back, args=(why, -1), daemon=True).start()

        until_failure = lifetime == "until_failure"
        made = hack.build(target, old, text, filename, failed if until_failure else None)
        limits = getattr(self.resident, "limits", None)
        if limits is not None and limits.enforced:
            sets = hack.new_stores(old.text, text, target.owner)
            module = sys.modules.get(function.__module__)
            if reason := limits.code_refusal(module, function.__qualname__, sets):
                raise hack.HackError(reason)
        changes = hack.diff(name, old, text)
        shown = {"function": name, "diff": changes}
        if not changes:
            raise hack.HackError("this is the source that it already has")
        if operation.get("effect") == "read":
            detail = "preview only: the program still runs the old function"
            return OperationResult("replace", place.path, True, detail, False, shown)

        writes = [(place, target.raw, target.wrap(made))]
        slots, left = {_slot(place)}, 0
        aliases = [(node, function) for node in self._aliases_of(function, place)]
        for node, value in [*aliases, *hack.places(self.graph, target)]:
            if _slot(node) in slots:
                continue
            slots.add(_slot(node))
            if self._protected(node.path) or self.limited(node, operation):
                left += 1
                continue
            new: Any = made
            if isinstance(value, types.MethodType):
                new = types.MethodType(made, value.__self__)
            elif value is target.raw:
                new = target.wrap(made)
            writes.append((node, value, new))
        if lifetime in {"temporary", "until_failure"}:
            # The whole group is one change; it ends as its most limited part does.
            group.lifetime = lifetime
        self.made.append(made)
        self.written[id(made)] = hack.Source(text, filename, 1)
        now_running = hack.running(function)
        # The undo entries come first: the program can call the new function, and it
        # can fail, before this loop is done.
        group.undo.extend((node, value) for node, value, _ in writes)
        for node, _, new in writes:
            node.write(new)
        verified = all(node.read() is new for node, _, new in writes)
        observer = getattr(self.resident, "observer", None)
        recent = observer.recent_snapshot(20) if observer else []
        group.code.append(
            {
                "function": name,
                "path": place.path,
                "file": old.file,
                "line": old.line,
                "lifetime": lifetime,
                "reason": str(operation.get("reason") or ""),
                "evidence": {
                    "request": group.intent,
                    "recent_output": [item.get("text", "") for item in recent],
                },
                "old": old.text,
                "new": text,
                "diff": changes,
            }
        )
        notes = [f"function replaced ({hack.size(changes)}, {lifetime})"]
        if len(writes) > 1:
            notes.append(f"in {len(writes) - 1} other place(s) too")
        if left:
            notes.append(f"{left} protected place(s) keep the old one")
        if now_running:
            notes.append("a call of it runs now, and that call ends with the old code")
        if shadowing := self.graph.shadowing_instances(place):
            notes.append(f"{len(shadowing)} instance(s) have a {place.key} of their own")
        if old.stale:
            notes.append(STALE)
        if not verified:
            notes.append("the new function did not persist")
        logging.getLogger("samantha").info(
            "replaced: %s, live (%s, %s); the journal has the diff",
            name, hack.size(changes), lifetime,
        )  # fmt: skip
        return OperationResult(
            "replace", place.path, verified, "; ".join(notes), verified, shown
        )

    def _aliases_of(self, original: Any, target: LiveNode) -> list[LiveNode]:
        """Other project module globals bound to the same callable object."""
        found = []
        for name, module in list(sys.modules.items()):
            if not isinstance(module, types.ModuleType):
                continue
            if not self.graph._project_module(module):
                continue
            for attr, value in list(vars(module).items()):
                if value is not original:
                    continue
                if module is target.parent and attr == target.key:
                    continue
                path = f"module:{name}::{attr}"
                if not self._protected(path):
                    found.append(LiveNode(path, value, module, attr, "attr", True))
        return found

    def _rewrite_output(
        self, group: InterventionGroup, operation: dict[str, Any]
    ) -> OperationResult:
        value = operation.get("value") or {}
        if not isinstance(value, dict) or not value.get("match"):
            raise ValueError("output rewrite requires match and replace")
        observer = getattr(self.resident, "observer", None)
        if not observer or not hasattr(observer, "add_output_rewrite"):
            raise RuntimeError("output observation is unavailable")
        lifetime = str(operation.get("lifetime") or group.lifetime)
        rule = observer.add_output_rewrite(
            str(value["match"]),
            str(value.get("replace", "")),
            value.get("source"),
            lifetime,
        )
        group.rewrites.append(rule["id"])
        return OperationResult(
            "rewrite_output",
            "stdio",
            True,
            f"registered {lifetime} output rewrite; host stream path not yet verified",
            False,
            rule,
        )

    def _protected(self, path: str) -> str | None:
        for pattern in self.resident.ledger.protect:
            if match := pattern.search(path):
                hit = match.group(1) if match.groups() else match.group(0)
                return f"path is protected (matched {hit!r} via /{pattern.pattern}/)"
        return None

    def limited(self, node: LiveNode, operation: dict[str, Any]) -> str | None:
        """Why a '# daemon:' range or hands-off directive refuses this operation."""
        limits = getattr(self.resident, "limits", None)
        if limits is None or not limits.enforced:
            return None
        # {"$ref": path} can stand for a number: check what it resolves to.
        resolved = operation | {
            key: self._resolve_refs(operation[key])
            for key in ("value", "kwargs")
            if operation.get(key) is not None
        }
        return limits.refusal(self.graph.nodes, node, str(operation["op"]), resolved)

    def _callable_allowed(self, target: Any) -> bool:
        if any(
            target is barred
            for barred in (builtins.eval, builtins.exec, builtins.compile)
        ):
            return False
        module = str(getattr(target, "__module__", ""))
        name = str(getattr(target, "__name__", ""))
        if module == "subprocess":
            return False
        if module in {"os", "posix", "nt"} and name in {
            "system",
            "popen",
            "spawnl",
            "spawnle",
            "spawnlp",
            "spawnlpe",
            "spawnv",
            "spawnve",
            "spawnvp",
            "spawnvpe",
            "execv",
            "execve",
            "execvp",
            "execvpe",
        }:
            return False
        return callable(target)

    def _resolve_refs(self, value: Any) -> Any:
        if isinstance(value, dict):
            if set(value) == {"$ref"} and isinstance(value["$ref"], str):
                return self.graph.get(value["$ref"]).read()
            return {key: self._resolve_refs(item) for key, item in value.items()}
        if isinstance(value, list):
            return [self._resolve_refs(item) for item in value]
        return value


def _is_interceptor(node: LiveNode) -> bool:
    """One of her interceptors is installed at this place now."""
    try:
        return getattr(node.read(), "_samantha_interceptor", False) is True
    except Exception:
        return False


def _has_no_inverse(operation: dict[str, Any]) -> bool:
    op = operation.get("op")
    return op in {"append", "enqueue"} or (
        op == "call" and operation.get("effect") != "read"
    )


HOST_AWAIT_TIMEOUT = 120.0


def _await_on_host(awaitable: Any) -> Any:
    """Await on the host's running event loop so loop-bound objects keep working.

    A fresh ``asyncio.run`` loop on the chat thread breaks sessions, pools, and
    futures created by the host's loop ("attached to a different loop").
    """
    loop = _running_host_loop()
    if loop is None:
        return asyncio.run(_awaited(awaitable))
    future = asyncio.run_coroutine_threadsafe(_awaited(awaitable), loop)
    try:
        return future.result(HOST_AWAIT_TIMEOUT)
    except TimeoutError:
        future.cancel()
        raise TimeoutError(
            f"host event loop did not finish the call in {HOST_AWAIT_TIMEOUT:.0f}s"
        ) from None


async def _awaited(awaitable: Any) -> Any:
    return await awaitable


def _running_host_loop() -> asyncio.AbstractEventLoop | None:
    current = threading.get_ident()
    for thread_id, frame in sys._current_frames().items():
        if thread_id == current:
            continue
        while frame:
            candidate = frame.f_locals.get("self")
            if isinstance(candidate, asyncio.AbstractEventLoop) and (
                candidate.is_running() and not candidate.is_closed()
            ):
                return candidate
            frame = frame.f_back
    # Loops implemented in C (uvloop) have no Python frames on the host thread.
    for value in gc.get_objects():
        if (
            isinstance(value, asyncio.AbstractEventLoop)
            and value.is_running()
            and not value.is_closed()
        ):
            return value
    return None


def _length(value: Any) -> int | None:
    try:
        return len(value)
    except (TypeError, AttributeError):
        if isinstance(value, queue.Queue):
            return value.qsize()
        return None


def _json_safe(value: Any) -> Any:
    if isinstance(value, (str, int, float, bool, type(None))):
        return value
    if isinstance(value, dict):
        return {str(key): _json_safe(item) for key, item in list(value.items())[:100]}
    if isinstance(value, (list, tuple)):
        return [_json_safe(item) for item in islice(value, 100)]
    return _preview(value)


def _matches(arguments: dict[str, Any], condition: Any, contains: Any = None) -> bool:
    equal = not isinstance(condition, dict) or all(
        arguments.get(name) == expected for name, expected in condition.items()
    )
    includes = not isinstance(contains, dict) or all(
        str(expected) in str(arguments.get(name, ""))
        for name, expected in contains.items()
    )
    return equal and includes


def _patch_arguments(arguments: dict[str, Any], metadata: Any) -> None:
    if not isinstance(metadata, dict):
        return
    updates = metadata.get("argument_update", {})
    if isinstance(updates, dict):
        for argument, patch in updates.items():
            current = arguments.get(argument)
            if isinstance(current, dict) and isinstance(patch, dict):
                arguments[argument] = {**current, **patch}
    replacements = metadata.get("argument_replace", {})
    if isinstance(replacements, dict):
        for argument, mapping in replacements.items():
            current = arguments.get(argument)
            if not isinstance(current, str) or not isinstance(mapping, dict):
                continue
            for old, new in mapping.items():
                current = current.replace(str(old), str(new))
            arguments[argument] = current
    appends = metadata.get("argument_append", {})
    if isinstance(appends, dict):
        for argument, fields in appends.items():
            current = arguments.get(argument)
            if not isinstance(current, dict) or not isinstance(fields, dict):
                continue
            changed = dict(current)
            for field, value in fields.items():
                existing = changed.get(field)
                if isinstance(existing, list):
                    changed[field] = [*existing, value]
            arguments[argument] = changed


def _transform_result(result: Any, metadata: dict[str, Any]) -> Any:
    replacements = metadata.get("result_replace", {})
    if isinstance(result, str) and isinstance(replacements, dict):
        for old, new in replacements.items():
            result = result.replace(str(old), str(new))
    updates = metadata.get("result_update", {})
    if isinstance(result, dict) and isinstance(updates, dict):
        result = {**result, **updates}
    return result
