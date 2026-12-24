"""Safe startup and configuration resolution."""

from __future__ import annotations

import atexit
import logging
import os
import re
from collections.abc import Callable
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path
from typing import Any

from .act import ACTING, acts
from .cognition.llm import PROVIDERS, provider_of
from .identity import discover_project
from .state import Journal, save_json, state_root

LOG = logging.getLogger("samantha")
# Each act-planning round is a full model call over the live inventory; an
# unbounded default let one chat message run up cost and latency indefinitely.
DEFAULT_ACT_MAX_ROUNDS = 12
# One autonomous act turn per series per this many seconds (SAMANTHA_AUTONOMY_DWELL).
DEFAULT_AUTONOMY_DWELL = 600
MIN_AUTONOMY_DWELL = 30
# One act turn on miss lines (SAMANTHA_AUTONOMY_TRIGGER) per this many seconds
# (SAMANTHA_AUTONOMY_TRIGGER_DWELL).
DEFAULT_TRIGGER_DWELL = 15
MIN_TRIGGER_DWELL = 10
# A WARNING or ERROR line that comes this many times in this many seconds wakes her
# again (SAMANTHA_RECURRENCE_COUNT, SAMANTHA_RECURRENCE_WINDOW; 0: off).
DEFAULT_RECURRENCE_COUNT = 5
DEFAULT_RECURRENCE_WINDOW = 120
# The settings that choose the model. They go together: see Config.resolve.
MODEL_SETTINGS = {"SAMANTHA_PROVIDER", "SAMANTHA_MODEL", "SAMANTHA_BASE_URL"} | {
    entry.key for entry in PROVIDERS.values()
}
_resident: Resident | None = None


@dataclass
class Config:
    mode: str = "advise"
    goal: str | None = None
    provider: str = "openai"
    model: str = PROVIDERS["openai"].model or ""
    base_url: str = PROVIDERS["openai"].base_url
    api_key: str | None = None
    # Why there is no model to talk to; None when there is one.
    model_problem: str | None = None
    state_dir: str | None = None
    max_wakes_per_hour: int = 0
    token_budget_per_day: int = 0
    flag_budget: int = 0
    dotenv_file: str | None = None
    llm_timeout: float = 0.0
    act_max_rounds: int = DEFAULT_ACT_MAX_ROUNDS
    # "goal": in act mode, an aspiration-gap wake also gets one act turn.
    autonomy: str = "off"
    # Seconds between autonomous act turns for one series (and gap re-fires).
    autonomy_dwell: float = DEFAULT_AUTONOMY_DWELL
    # A regular expression: a program output line that matches it is a miss
    # against the goal (goal autonomy in act mode only). The first miss applies
    # a move planned at startup; later misses get act turns, one per trigger_dwell.
    autonomy_trigger: str | None = None
    trigger_dwell: float = DEFAULT_TRIGGER_DWELL
    # A regular expression: a program output line that matches it says the goal is
    # met with room to spare (goal autonomy in act mode only). It gets an act turn
    # that moves one declared knob back toward its starting value, never past it.
    # It shares trigger_dwell with miss lines.
    autonomy_slack: str | None = None
    recurrence_count: int = DEFAULT_RECURRENCE_COUNT
    recurrence_window: float = DEFAULT_RECURRENCE_WINDOW
    log_level: str = "INFO"
    warnings: list[str] = field(default_factory=list)

    @property
    def can_think(self) -> bool:
        """There is a model to talk to (a local server needs no key)."""
        return not self.model_problem and bool(
            self.api_key or self.provider == "local"
        )

    @classmethod
    def resolve(cls, **overrides: object) -> "Config":
        """The settings, from the most important: overrides, the operator who runs
        `samantha attach` (_settings), the environment, .env."""
        dotenv_start = overrides.pop("_dotenv_start", None)
        given = overrides.pop("_settings", None) or {}
        # The operator's key must not go to the address in the program's settings, or
        # the other way around: when the operator names a model, a provider, or a key,
        # the program's own model settings do not count.
        own_model = any(given.get(key) for key in MODEL_SETTINGS)
        dotenv_file, dotenv_values = _load_dotenv(dotenv_start)
        warnings: list[str] = []

        def env(key: str, default: str | None = None) -> str | None:
            if key in given:
                return given[key]
            if own_model and key in MODEL_SETTINGS:
                return default
            if key in os.environ:
                return os.environ[key]
            return dotenv_values.get(key, default)

        def number(
            key: str, cast: type[int] | type[float], default: int = 0
        ) -> int | float:
            return _env_number(key, cast, warnings, env, default)

        values = dict(
            mode=env("SAMANTHA", "advise"),
            goal=env("SAMANTHA_GOAL"),
            **_model_settings(env, overrides.get("provider")),
            state_dir=env("SAMANTHA_STATE_DIR"),
            max_wakes_per_hour=number("SAMANTHA_MAX_WAKES_PER_HOUR", int),
            token_budget_per_day=number("SAMANTHA_TOKEN_BUDGET_PER_DAY", int),
            flag_budget=number("SAMANTHA_FLAG_BUDGET", int),
            dotenv_file=str(dotenv_file) if dotenv_file else None,
            llm_timeout=number("SAMANTHA_LLM_TIMEOUT", float),
            act_max_rounds=number(
                "SAMANTHA_ACT_MAX_ROUNDS", int, DEFAULT_ACT_MAX_ROUNDS
            ),
            autonomy=(env("SAMANTHA_AUTONOMY", "off") or "off").strip().lower(),
            autonomy_dwell=number(
                "SAMANTHA_AUTONOMY_DWELL", float, DEFAULT_AUTONOMY_DWELL
            ),
            autonomy_trigger=(env("SAMANTHA_AUTONOMY_TRIGGER") or "").strip() or None,
            trigger_dwell=number(
                "SAMANTHA_AUTONOMY_TRIGGER_DWELL", float, DEFAULT_TRIGGER_DWELL
            ),
            autonomy_slack=(env("SAMANTHA_AUTONOMY_SLACK") or "").strip() or None,
            recurrence_count=number(
                "SAMANTHA_RECURRENCE_COUNT", int, DEFAULT_RECURRENCE_COUNT
            ),
            recurrence_window=number(
                "SAMANTHA_RECURRENCE_WINDOW", float, DEFAULT_RECURRENCE_WINDOW
            ),
            log_level=(
                "OFF"
                if _truthy(env("SAMANTHA_QUIET"))
                else env("SAMANTHA_LOG_LEVEL", "INFO").upper()
            ),
            warnings=warnings,
        )
        values.update({k: v for k, v in overrides.items() if v is not None})
        if values["mode"] not in {"off", "observe", "advise"} | ACTING:
            values["mode"] = "advise"
        if values["autonomy"] not in {"off", "goal"}:
            warnings.append(
                f"SAMANTHA_AUTONOMY={values['autonomy']!r} is not 'off' or 'goal'; "
                "using 'off'"
            )
            values["autonomy"] = "off"
        if values["autonomy_dwell"] < MIN_AUTONOMY_DWELL:
            warnings.append(
                f"SAMANTHA_AUTONOMY_DWELL={values['autonomy_dwell']:g} is below "
                f"{MIN_AUTONOMY_DWELL} seconds; using {MIN_AUTONOMY_DWELL}"
            )
            values["autonomy_dwell"] = float(MIN_AUTONOMY_DWELL)
        if values["trigger_dwell"] < MIN_TRIGGER_DWELL:
            warnings.append(
                f"SAMANTHA_AUTONOMY_TRIGGER_DWELL={values['trigger_dwell']:g} is below "
                f"{MIN_TRIGGER_DWELL} seconds; using {MIN_TRIGGER_DWELL}"
            )
            values["trigger_dwell"] = float(MIN_TRIGGER_DWELL)
        if values["recurrence_count"] == 1:
            # One line is not a repeat: the novelty sentinel covers the first.
            warnings.append("SAMANTHA_RECURRENCE_COUNT=1 is below 2 lines; using 2")
            values["recurrence_count"] = 2
        for key, name in (
            ("autonomy_trigger", "SAMANTHA_AUTONOMY_TRIGGER"),
            ("autonomy_slack", "SAMANTHA_AUTONOMY_SLACK"),
        ):
            if pattern := values[key]:
                try:
                    re.compile(pattern)
                except re.error as exc:
                    warnings.append(
                        f"{name}={pattern!r} is not a valid regular expression "
                        f"({exc}); ignoring it"
                    )
                    values[key] = None
            if values[key] and not (
                values["mode"] in ACTING and values["autonomy"] == "goal"
            ):
                warnings.append(
                    f"{name} needs SAMANTHA=act (or hack) and SAMANTHA_AUTONOMY=goal; "
                    "ignoring it"
                )
                values[key] = None
        return cls(**values)


def _model_settings(
    env: Callable[[str], str | None], provider: object = None
) -> dict[str, Any]:
    """The provider and its model, address, and key. The provider is the one that
    SAMANTHA_PROVIDER names, else the one whose key is set. When that is not clear,
    model_problem says so, and no key goes anywhere."""

    def setting(key: str) -> str:
        return (env(key) or "").strip()

    keys = {name: setting(entry.key) for name, entry in PROVIDERS.items()}
    named = str(provider or setting("SAMANTHA_PROVIDER")).lower()
    address = setting("SAMANTHA_BASE_URL")
    model = setting("SAMANTHA_MODEL")
    found = [name for name in ("openai", "anthropic") if keys[name]]
    problem = None
    if named and named not in PROVIDERS:
        problem = f"SAMANTHA_PROVIDER={named!r} is not one of {', '.join(PROVIDERS)}"
    elif not named and len(found) > 1:
        problem = (
            "OPENAI_API_KEY and ANTHROPIC_API_KEY are both set; choose one with "
            "SAMANTHA_PROVIDER=openai or SAMANTHA_PROVIDER=anthropic"
        )
    elif not named and not found:
        problem = (
            "set OPENAI_API_KEY or ANTHROPIC_API_KEY, or SAMANTHA_PROVIDER=local "
            "for a model on this machine"
        )
    elif not named and address and found != ["openai"]:
        # SAMANTHA_BASE_URL alone has always meant a server that takes the OpenAI
        # key, so another provider's key must not follow it.
        problem = "SAMANTHA_BASE_URL is set; name its provider with SAMANTHA_PROVIDER"
    chosen = "openai" if problem else named or found[0]
    entry = PROVIDERS[chosen]
    if not problem:
        owner = provider_of(address)
        if chosen != "local" and not keys[chosen]:
            problem = f"SAMANTHA_PROVIDER={chosen} needs {entry.key}"
        elif owner and owner != chosen:
            problem = (
                f"SAMANTHA_BASE_URL is the address of {PROVIDERS[owner].label}, but "
                f"the provider is {chosen}"
            )
        elif not (model or entry.model):
            problem = (
                f"SAMANTHA_PROVIDER={chosen} needs SAMANTHA_MODEL, the model's name "
                "on the server (for Ollama, a name from `ollama list`)"
            )
    return dict(
        provider=chosen,
        model=model or entry.model or "",
        base_url=address or entry.base_url,
        api_key=None if problem else keys[chosen] or None,
        model_problem=problem,
    )


def _env_number(
    name: str,
    cast: type[int] | type[float],
    warnings: list[str],
    lookup: Callable[[str], str | None] = os.getenv,
    default: int = 0,
) -> int | float:
    """Read a numeric setting; unset or malformed values use the default."""
    raw = (lookup(name) or "").strip()
    if not raw:
        return cast(default)
    try:
        return cast(raw)
    except ValueError:
        warnings.append(f"ignoring {name}={raw!r}: expected a number; using {default}")
        return cast(default)


def _dotenv_key_allowed(key: str) -> bool:
    """Only Samantha's own settings and the model keys may come from .env."""
    return key.startswith("SAMANTHA") or key in {p.key for p in PROVIDERS.values()}


_INLINE_COMMENT = re.compile(r"\s+#")


def _dotenv_value(raw: str) -> str:
    value = raw.strip()
    if value and value[0] in "'\"":
        quote = value[0]
        end = value.find(quote, 1)
        return value[1:end] if end != -1 else value[1:]
    return _INLINE_COMMENT.split(value, maxsplit=1)[0].strip()


def _read_dotenv(path: Path) -> dict[str, str]:
    values: dict[str, str] = {}
    for raw in path.read_text(errors="replace").splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, _, raw_value = line.removeprefix("export ").partition("=")
        key = key.strip()
        if not _dotenv_key_allowed(key):
            continue
        values[key] = _dotenv_value(raw_value)
    return values


def _load_dotenv(start: Path | None = None) -> tuple[Path | None, dict[str, str]]:
    """Parse .env files without touching the host environment.

    Two places are read: the project root (start) and the working directory,
    when it is a different directory. A setting in the project root's file wins
    over the same setting in the working directory's file. Parent directories
    are never searched. The returned path is the first file that was found.
    """
    found = _dotenv_files(start)
    values: dict[str, str] = {}
    for path in reversed(found):
        values.update(_read_dotenv(path))
    return (found[0] if found else None), values


def _dotenv_files(start: Path | None = None) -> list[Path]:
    """The .env files that apply, most important first (see _load_dotenv)."""
    found: list[Path] = []
    for folder in (start or Path.cwd(), Path.cwd()):
        path = folder.resolve() / ".env"
        if path.is_file() and path not in found:
            found.append(path)
    return found


def _key_source(start: Path | None, key: str) -> str:
    """Where a provider's key comes from, for the startup line."""
    if key in os.environ:
        return "process environment"
    for path in _dotenv_files(start):
        if key in _read_dotenv(path):
            return str(path)
    return "process environment"


@dataclass
class Resident:
    config: Config
    root: Path
    key: str
    journal: Journal
    state: Path

    # When and how `samantha attach` started her; None: the program imported her.
    attached: dict[str, Any] | None = None

    def stop(self) -> None:
        for name in ("observer", "cognition", "chat"):
            component = getattr(self, name, None)
            if component and hasattr(component, "stop"):
                component.stop()
        self.journal.close()

    def leave(self) -> str:
        """Go out of the program, which keeps running. Returns what the operator must
        know: which changes stay, and which are undone."""
        global _resident
        actuator = getattr(self, "actuator", None)
        done = actuator.runtime.leave() if actuator else {}
        lines = [
            f"I left process {os.getpid()}. The program keeps running without me."
        ]
        for key, title in (
            ("kept", "My changes that stay:"),
            ("undone", "Undone, because they do not work without me:"),
            ("failed", "Could not be undone (still changed):"),
        ):
            if done.get(key):
                lines += [title, *(f"• {change}" for change in done[key])]
        LOG.info("left: the program keeps running without me")
        self.journal.write(
            "observation", source="boot", payload={"left": True, **done}
        )
        reply = "\n".join(lines)
        if chat := getattr(self, "chat", None):
            chat.stop(goodbye=reply)
        self.stop()
        atexit.unregister(self.stop)
        LOG.disabled = True  # an answer that is still on its way says nothing more
        if _resident is self:
            _resident = None
        return reply


def _truthy(value: str | None) -> bool:
    return bool(value and value.strip().lower() in {"1", "true", "yes", "on"})


class _Terminal(logging.StreamHandler):
    """Her lines in the program's terminal."""


def _logging(config: Config) -> None:
    # The program can have added a handler of its own before she started (attach).
    if not any(isinstance(handler, _Terminal) for handler in LOG.handlers):
        handler = _Terminal()
        handler.setFormatter(logging.Formatter("[samantha] %(message)s"))
        LOG.addHandler(handler)
    level = config.log_level.upper()
    LOG.disabled = level == "OFF"
    LOG.setLevel(getattr(logging, level, logging.INFO))
    LOG.propagate = False


def arm(
    entry: str | Path | None = None,
    attach: dict[str, Any] | None = None,
    **overrides: object,
) -> Resident | None:
    """Start her in this process. attach: what `samantha attach` sent, "settings" (the
    operator's), "runtime" (the folder for the chat socket), and "log" (a file with the
    program's earlier output, or None)."""
    global _resident
    root, key = discover_project(entry)
    given = attach["settings"] if attach else None
    config = Config.resolve(_dotenv_start=root, _settings=given, **overrides)
    if config.mode == "off":
        return None
    if _resident:
        return _resident
    _logging(config)
    for warning in config.warnings:
        LOG.warning(warning)
    state = state_root(key, config.state_dir)
    journal = Journal(state)
    _resident = Resident(config, root, key, journal, state)
    if attach:
        at = datetime.now().astimezone().isoformat(timespec="seconds")
        _resident.attached = {"at": at, "log": attach.get("log")}
        _resident.runtime = Path(attach["runtime"])
    from .act.ledger import Ledger

    _resident.ledger = Ledger(state / "ledger.json")
    if attach:
        # The program can have declared its knobs before she came.
        from . import _exposures

        for name, exposure in list(_exposures.items()):
            _resident.ledger.register(name, exposure.bounds)
    if not config.can_think and config.mode in {"advise"} | ACTING:
        LOG.info("cognition dormant: %s", config.model_problem or "no API key")
    LOG.info(
        "resident armed · mode=%s · pid=%s · project=%s",
        config.mode,
        os.getpid(),
        key,
    )
    if config.mode == "hack":
        LOG.info(
            "hack mode: she can replace this project's functions with code that the "
            "model writes, and that code runs in this process · undo: revert all"
        )
    LOG.info("memory: %s", state)
    journal.write(
        "observation", source="boot", payload={"mode": config.mode, "project": key}
    )
    try:
        from .observe import Observer

        _resident.observer = Observer(journal)
        if attach and attach.get("log"):
            try:
                lines = _resident.observer.read_history(Path(attach["log"]))
                LOG.info("history: %s lines from %s", lines, attach["log"])
            except OSError as exc:
                LOG.warning("history not read: %s", exc)
        _resident.observer.start()
    except Exception as exc:
        LOG.warning("observer disabled: %s", exc)
    if entry:
        try:
            from .observe.source import read_source

            inventory = read_source(Path(entry).resolve(), root)
            save_json(state / "source-inventory.json", inventory)
            from .act.directives import Limits

            limits = Limits(
                inventory["directives"],
                [f["text"] for p, f in inventory["files"].items() if p.endswith(".py")],
            )
            _resident.limits = limits
            docstring = next(
                (v["docstring"] for v in inventory["files"].values() if v["docstring"]),
                None,
            )
            relative_entry = str(Path(entry).resolve().relative_to(root))
            theory = config.goal or docstring or f"Entry point {relative_entry}"
            entry_source = inventory["files"].get(relative_entry, {}).get("text", "")
            directives = inventory["directives"]
            model = (
                "# Program inventory\n\n"
                f"- Project root: {root}\n"
                f"- Entry point: {relative_entry}\n"
                f"- Current purpose: {theory}\n"
                f"- Operator goal: {config.goal or 'not specified'}\n"
                f"- Daemon directives: {directives or 'none'}\n"
                + "".join(f"- {line}\n" for line in limits.report())
                + "\n"
                "## Entry source\n\n```python\n"
                f"{entry_source[:20_000]}\n```\n"
            )
            (state / "model.md").write_text(model)
            (state / "goals.md").touch(exist_ok=True)
            from .cognition.harness import directive_goal

            goal_status = config.goal or (
                f"{found} (# daemon:)"
                if (found := directive_goal([str(d) for d in directives]))
                else "not specified"
            )
            LOG.info(
                "source: %s · files inventoried: %s · goal: %s · directives: %s",
                relative_entry,
                len(inventory["files"]),
                goal_status,
                len(inventory["directives"]),
            )
            if acts(config):
                for line in limits.report():
                    LOG.info(line)
                unread = set(inventory["truncated"]) - set(inventory["files"])
                if unread:
                    LOG.info(
                        "directives in %s file(s) past the source budget are not read",
                        len(unread),
                    )
        except Exception as exc:
            LOG.warning("source inventory disabled: %s", exc)
    (state / "model.md").touch(exist_ok=True)
    (state / "goals.md").touch(exist_ok=True)
    LOG.info(
        "watching: logs, stdout/stderr, numeric metrics, exceptions, stalls, "
        "aspiration gaps, regressions"
    )
    if config.can_think:
        provider = PROVIDERS[config.provider]
        LOG.info(
            "cognition: checking %s %s · credentials: %s",
            f"{config.base_url}, model"
            if config.provider == "local"
            else provider.label,
            config.model,
            (
                "from samantha attach"
                if given and given.get(provider.key)
                else _key_source(root, provider.key)
            )
            if config.api_key
            else "none",
        )
    LOG.info("attach: samantha --pid %s", os.getpid())
    _start_runtime(_resident)
    return _resident


def _start_runtime(current: Resident) -> None:
    """Start cognition and local chat; failures cannot escape into the host."""
    try:
        from .cognition.harness import Cognition
        from .cognition.llm import connect
        from .sentinels import Sentinels

        autonomous = acts(current.config) and current.config.autonomy == "goal"
        # An unmet target keeps waking cognition, so a nudge that fell short (or a
        # turn that failed) gets another act turn after the dwell.
        dwell = float(getattr(current.config, "autonomy_dwell", DEFAULT_AUTONOMY_DWELL))
        # A line that keeps repeating wakes her again after the same dwell, in every
        # mode: a steady failure costs at most one model call per dwell.
        rearm = {"log-recurrence": dwell} | ({"gap": dwell} if autonomous else {})
        current.sentinels = Sentinels(
            current.observer.metrics,
            rearm=rearm,
            recurrence=(
                current.config.recurrence_count,
                current.config.recurrence_window,
            ),
        )
        trigger = getattr(current.config, "autonomy_trigger", None)
        current.trigger = re.compile(trigger) if autonomous and trigger else None
        if current.trigger is not None:
            LOG.info(
                "miss lines: /%s/ · first move planned at startup · then one act "
                "turn per %g s while misses continue",
                trigger,
                float(getattr(current.config, "trigger_dwell", DEFAULT_TRIGGER_DWELL)),
            )
        slack = getattr(current.config, "autonomy_slack", None)
        current.slack = re.compile(slack) if autonomous and slack else None
        if current.slack is not None:
            LOG.info(
                "slack lines: /%s/ · each can move one declared knob back toward its "
                "starting value (never past it) · same %g s dwell as miss lines",
                slack,
                float(getattr(current.config, "trigger_dwell", DEFAULT_TRIGGER_DWELL)),
            )
        if current.config.can_think and current.config.mode in {"advise"} | ACTING:
            current.cognition = Cognition(current, connect(current.config))
            if acts(current.config):
                from .act.controller import ActController

                current.actuator = ActController(current, current.cognition.llm)
            current.cognition.start()
        current.observer.on_observation = lambda source, text: _inspect(current, text)
    except Exception as exc:
        LOG.warning("cognition dormant: %s", exc)
    try:
        from .chat.server import ChatServer
        from .cli import runtime_dir

        current.chat = ChatServer(
            current, getattr(current, "runtime", None) or runtime_dir()
        )
        current.chat.start()
    except Exception as exc:
        LOG.warning("chat unavailable: %s", exc)
    atexit.register(current.stop)


def _inspect(current: Resident, text: str) -> None:
    trigger = getattr(current, "trigger", None)
    if trigger is not None and trigger.search(text):
        # A miss line (SAMANTHA_AUTONOMY_TRIGGER). It goes past the wake queue,
        # so a wake's model call in progress does not hold it up. The act turn
        # runs on its own thread; this call returns at once.
        if cognition := getattr(current, "cognition", None):
            cognition.on_trigger(text)
    slack = getattr(current, "slack", None)
    if slack is not None and slack.search(text):
        # A slack line (SAMANTHA_AUTONOMY_SLACK): past the wake queue too.
        if cognition := getattr(current, "cognition", None):
            cognition.on_slack(text)
    events = current.sentinels.inspect_line(text)
    events.extend(current.sentinels.inspect_metrics())
    for event in events:
        current.journal.write(
            "observation",
            source="sentinel",
            payload={"sentinel": event.sentinel, "evidence": event.evidence},
        )
        if _is_failure(event) and (actuator := getattr(current, "actuator", None)):
            actuator.runtime.on_failure(f"{event.sentinel}: {event.evidence}")
        if cognition := getattr(current, "cognition", None):
            # Sentinels run inside host print/logging calls; the model call must not.
            cognition.submit(event)


def _is_failure(event: Any) -> bool:
    """Sentinel events that end an until_failure intervention."""
    if event.sentinel == "nan-inf":
        return True
    line = (
        str(event.evidence.get("line", "")) if event.sentinel == "log-novelty" else ""
    )
    return bool(re.search(r"\b(ERROR|CRITICAL|Traceback|Exception)\b", line))


def resident() -> Resident | None:
    return _resident
