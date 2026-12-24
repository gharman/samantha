"""Model providers: which one is used, what each request looks like, and what a
bad reply does. The scripted server (tests/stories/scripted.py) speaks the three
protocols over real HTTP and refuses requests that the real APIs refuse."""

import json
import logging
import sys
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import pytest

from samantha import cli
from samantha._boot import Config
from samantha.cognition.llm import (
    AnthropicLLM,
    LocalLLM,
    ModelClient,
    OpenAILLM,
    _action_plan_format,
    connect,
    schema_mismatch,
)
from samantha.state import redact

sys.path.insert(0, str(Path(__file__).resolve().parent / "stories"))
import scripted  # noqa: E402
from small_host import SmallHost, answers, operation, plan  # noqa: E402

ASK = [{"role": "user", "content": "x"}]
each_provider = pytest.mark.parametrize("provider", scripted.PROVIDERS)


@pytest.fixture
def server(monkeypatch: pytest.MonkeyPatch) -> Iterator[Callable[..., Any]]:
    """server(respond, provider): a scripted model, and its settings in the
    environment, with every provider's key set."""
    started = []

    def start(respond: Callable, provider: str) -> Any:
        started.append(scripted.serve(respond, provider))
        for key, value in scripted.scripted_env(started[-1]).items():
            monkeypatch.setenv(key, value)
        return started[-1]

    yield start
    for one in started:
        one.shutdown()
        one.server_close()


# --- which provider ----------------------------------------------------------


def resolve(monkeypatch: pytest.MonkeyPatch, tmp_path: Path, **env: str) -> Config:
    monkeypatch.chdir(tmp_path)
    for key, value in env.items():
        monkeypatch.setenv(key, value)
    return Config.resolve()


@pytest.mark.parametrize(
    ("env", "provider", "model", "address", "key"),
    [
        (
            {"OPENAI_API_KEY": "o"},
            "openai",
            "gpt-5.6-terra",
            "https://api.openai.com",
            "o",
        ),
        (
            {"ANTHROPIC_API_KEY": "a"},
            "anthropic",
            "claude-opus-5-6",
            "https://api.anthropic.com",
            "a",
        ),
        (
            {"OPENAI_API_KEY": "", "ANTHROPIC_API_KEY": "a"},
            "anthropic",
            "claude-opus-5-6",
            "https://api.anthropic.com",
            "a",
        ),
        (
            {
                "OPENAI_API_KEY": "o",
                "ANTHROPIC_API_KEY": "a",
                "SAMANTHA_PROVIDER": "Anthropic",
                "SAMANTHA_MODEL": "claude-haiku-5-5",
            },
            "anthropic",
            "claude-haiku-5-5",
            "https://api.anthropic.com",
            "a",
        ),
        # SAMANTHA_BASE_URL alone: an OpenAI proxy, as before there were providers.
        (
            {"OPENAI_API_KEY": "o", "SAMANTHA_BASE_URL": "http://proxy:1"},
            "openai",
            "gpt-5.6-terra",
            "http://proxy:1",
            "o",
        ),
        # A local model never gets a cloud key.
        (
            {
                "OPENAI_API_KEY": "o",
                "ANTHROPIC_API_KEY": "a",
                "SAMANTHA_PROVIDER": "local",
                "SAMANTHA_MODEL": "qwen3",
            },
            "local",
            "qwen3",
            "http://localhost:11434",
            None,
        ),
        (
            {
                "SAMANTHA_PROVIDER": "local",
                "SAMANTHA_MODEL": "m",
                "SAMANTHA_BASE_URL": "http://gpu:8000/v1",
                "SAMANTHA_LOCAL_API_KEY": "l",
            },
            "local",
            "m",
            "http://gpu:8000/v1",
            "l",
        ),
    ],
)
def test_the_provider_comes_from_the_setting_or_from_the_key(
    env: dict[str, str],
    provider: str,
    model: str,
    address: str,
    key: str | None,
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    config = resolve(monkeypatch, tmp_path, **env)
    assert (config.provider, config.model) == (provider, model)
    assert (config.base_url, config.api_key) == (address, key)
    assert config.can_think and config.model_problem is None


@pytest.mark.parametrize(
    ("env", "problem"),
    [
        ({}, "set OPENAI_API_KEY or ANTHROPIC_API_KEY"),
        (
            {"OPENAI_API_KEY": "o", "ANTHROPIC_API_KEY": "a"},
            "OPENAI_API_KEY and ANTHROPIC_API_KEY are both set",
        ),
        (
            {"OPENAI_API_KEY": "o", "SAMANTHA_PROVIDER": "anthropic"},
            "needs ANTHROPIC_API_KEY",
        ),
        ({"OPENAI_API_KEY": "o", "SAMANTHA_PROVIDER": "gemini"}, "'gemini' is not one"),
        ({"SAMANTHA_PROVIDER": "local"}, "needs SAMANTHA_MODEL"),
        # A server that was set up for the OpenAI key must not get another one.
        (
            {"ANTHROPIC_API_KEY": "a", "SAMANTHA_BASE_URL": "http://proxy:1"},
            "name its provider with SAMANTHA_PROVIDER",
        ),
        (
            {
                "ANTHROPIC_API_KEY": "a",
                "SAMANTHA_PROVIDER": "anthropic",
                "SAMANTHA_BASE_URL": "https://api.openai.com/v1",
            },
            "is the address of OpenAI, but the provider is anthropic",
        ),
    ],
)
def test_an_unclear_provider_is_refused_and_no_key_is_kept(
    env: dict[str, str],
    problem: str,
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    config = resolve(monkeypatch, tmp_path, **env)
    assert not config.can_think and config.api_key is None
    assert problem in str(config.model_problem)


def test_dotenv_can_hold_the_anthropic_key(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    (tmp_path / ".env").write_text("ANTHROPIC_API_KEY=from-file\nOPENAI_API_KEY=\n")
    config = resolve(monkeypatch, tmp_path)
    assert (config.provider, config.api_key) == ("anthropic", "from-file")


# --- the requests ------------------------------------------------------------


@each_provider
def test_every_provider_answers_the_same_calls(
    provider: str, server: Callable, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    seen: list[dict[str, Any]] = []

    def planner(context: dict[str, Any]) -> dict[str, Any]:
        seen.append(context)
        return plan("ok", operation("set", "exposed:x", 2))

    running = server(answers(planner), provider)
    config = resolve(monkeypatch, tmp_path)
    assert config.provider == provider
    client = connect(config)
    assert type(client) is {
        "openai": OpenAILLM,
        "anthropic": AnthropicLLM,
        "local": LocalLLM,
    }[provider]
    client.check()
    assert client.complete(ASK, "cold_start")["summary"] == "(scripted model)"
    assert client.complete(ASK, "wake:gap") == {"assessment": "ok", "actions": []}
    context = {"operator_request": "x to 2"}
    planned = client.plan_action([{"role": "user", "content": json.dumps(context)}])
    assert planned["operations"][0]["value_json"] == "2" and seen == [context]
    assert client.chat(ASK) == "(scripted model) done."
    # Each request had this provider's key only, in its own header (scripted.py).
    assert running.refused == [] and len(running.requests) == 5


@each_provider
def test_another_providers_server_refuses_the_request(
    provider: str, server: Callable, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """The scripted server does check what the test above relies on."""
    other = {"openai": "anthropic", "anthropic": "local", "local": "openai"}[provider]
    server(answers(lambda context: plan("ok")), other)
    monkeypatch.setenv("SAMANTHA_PROVIDER", provider)
    client = connect(resolve(monkeypatch, tmp_path))
    with pytest.raises(RuntimeError, match="HTTP 401: invalid credentials"):
        client.chat(ASK)


def client_with(replies: list[Any], kind: type[ModelClient], model: str = "m") -> Any:
    """A client whose requests get these payloads; .sent has what it sent."""

    class Recording(kind):  # type: ignore[misc,valid-type]
        sent: list[dict[str, Any]] = []

        def _request(self, method: str, path: str, body: Any = None, **_: Any) -> Any:
            self.sent.append(body)
            return replies[min(len(self.sent), len(replies)) - 1]

    address = "https://api.anthropic.com" if kind is AnthropicLLM else "http://x"
    client = Recording("key", model, address)
    client.sent = []
    return client


def anthropic(text: str | None, stop: str = "end_turn", **more: Any) -> dict[str, Any]:
    content = [{"type": "thinking", "thinking": ""}]
    content += [{"type": "text", "text": text}] if text else []
    return {"content": content, "stop_reason": stop, **more}


PLAN = json.dumps(plan("ok", operation("set", "exposed:x", 2)))
WAKE = {"assessment": "ok", "actions": []}


def test_anthropic_request_has_the_schema_without_max_items() -> None:
    client = client_with([anthropic(PLAN)], AnthropicLLM, "claude-opus-5-6")
    assert client.plan_action(ASK)["reply"] == "ok"
    body = client.sent[0]
    operations = body["output_config"]["format"]["schema"]["properties"]["operations"]
    assert "maxItems" not in json.dumps(body)
    assert operations["description"] == "At most 12 items."
    assert _action_plan_format()["schema"]["properties"]["operations"]["maxItems"] == 12
    assert body["max_tokens"] == 16_000 and body["messages"] == ASK


def test_anthropic_fallback_only_for_models_and_servers_that_have_it() -> None:
    def falls_back(model: str, address: str = "https://api.anthropic.com/v1/") -> bool:
        client = AnthropicLLM("k", model, address)
        return "anthropic-beta" in client._headers()

    assert falls_back("claude-opus-5-6") and falls_back("claude-sonnet-5-6")
    assert falls_back("claude-fable-5-2")
    assert not falls_back("claude-haiku-5-5") and not falls_back("claude-opus-4-8")
    assert not falls_back("claude-opus-5-6", "http://gateway:4000")
    client = client_with([anthropic("hi")], AnthropicLLM, "claude-opus-5-6")
    assert client.chat(ASK) == "hi" and client.sent[0]["fallbacks"] == "default"


def test_anthropic_stop_reasons() -> None:
    failed = anthropic('{"assess', "schema_enforcement_failed")
    client = client_with([failed, anthropic(json.dumps(WAKE))], AnthropicLLM)
    assert client.complete(ASK, "wake:gap") == WAKE and len(client.sent) == 2
    client = client_with([failed], AnthropicLLM)
    with pytest.raises(RuntimeError, match="schema_enforcement_failed"):
        client.complete(ASK, "wake:gap")
    assert len(client.sent) == 2  # one more try, not a loop
    refusal = anthropic(None, "refusal", stop_details={"category": "cyber"})
    with pytest.raises(RuntimeError, match=r"refused the response \(category: cyber\)"):
        client_with([refusal], AnthropicLLM).chat(ASK)
    cut = client_with([anthropic(PLAN, "max_tokens")], AnthropicLLM)
    with pytest.raises(RuntimeError, match="not complete .*max_tokens of 16000"):
        cut.plan_action(ASK)
    with pytest.raises(RuntimeError, match="contained no text"):
        client_with([anthropic(None)], AnthropicLLM).chat(ASK)


# --- a reply that does not fit -----------------------------------------------


def local(text: str, finish: str = "stop", **more: Any) -> dict[str, Any]:
    choice = {"message": {"content": text}, "finish_reason": finish}
    return {"choices": [choice], **more}


@pytest.mark.parametrize(
    ("text", "problem"),
    [
        ("I would raise the weight.", "the reply is not a JSON object"),
        ("[]", "the reply is not a JSON object"),
        ('{"intent": "act", "reply": "ok"}', "the reply has no 'done'"),
        (
            PLAN.replace('"set"', '"exec"'),
            r"operations\[0\].op is 'exec', not one of search, inspect",
        ),
        (PLAN.replace('"done": true', '"done": 1'), "done is not boolean"),
        (PLAN[:-1] + ', "code": "x"}', "the reply has an unknown field 'code'"),
    ],
)
def test_a_reply_outside_the_schema_is_an_error_that_says_what_is_wrong(
    text: str, problem: str
) -> None:
    client = client_with([local(text)], LocalLLM, "tiny")
    with pytest.raises(RuntimeError, match=problem) as error:
        client.plan_action(ASK)
    assert "the model tiny did not follow the required JSON schema" in str(error.value)
    assert "Use a larger model" in str(error.value)


def test_a_local_reply_in_a_code_fence_is_accepted_when_it_fits() -> None:
    client = client_with([local(f"Here it is:\n```json\n{PLAN}\n```")], LocalLLM)
    assert client.plan_action(ASK) == json.loads(PLAN)
    body = client.sent[0]
    assert body["response_format"]["json_schema"]["name"] == "samantha_runtime_plan"
    # The schema is in the prompt too: a server can ignore response_format.
    assert '"value_json"' in body["messages"][0]["content"]


def test_more_wake_actions_than_the_limit_are_dropped_and_not_an_error() -> None:
    flag = {"type": "flag", "flag_id": "", "summary": "s", "evidence": "", "prediction": ""}  # fmt: skip
    reply = json.dumps({"assessment": "", "actions": [flag] * 5})
    client = client_with([anthropic(reply)], AnthropicLLM)
    assert len(client.complete(ASK, "wake:gap")["actions"]) == 3
    many = json.dumps(plan("ok", *[operation("set", "exposed:x", 2)] * 13))
    with pytest.raises(RuntimeError, match="operations has 13 items, more than 12"):
        client_with([anthropic(many)], AnthropicLLM).plan_action(ASK)


def test_schema_check_knows_that_true_is_not_a_number() -> None:
    schema = {"type": ["number", "null"]}
    assert schema_mismatch(True, schema) == "the reply is not number or null"
    assert schema_mismatch(1.5, schema) is schema_mismatch(None, schema) is None


def test_local_server_that_cuts_the_prompt_or_the_reply_says_so(
    caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch
) -> None:
    with pytest.raises(RuntimeError, match="cut at a token limit .*CONTEXT_LENGTH"):
        client_with([local(PLAN[:50], "length")], LocalLLM).plan_action(ASK)
    log = logging.getLogger("samantha")
    monkeypatch.setattr(log, "propagate", True)
    long = [{"role": "user", "content": "x" * 70_000}]
    client = client_with([local("ok", usage={"prompt_tokens": 4096})], LocalLLM)
    client.chat(long), client.chat(long)
    assert caplog.text.count("read 4096 tokens of a prompt of 70") == 1
    caplog.clear()
    client = client_with([local("ok", usage={"prompt_tokens": 20_000})], LocalLLM)
    client.chat(long)
    assert caplog.text == ""


# --- what the operator reads -------------------------------------------------


def test_check_of_a_local_server_names_the_models_it_has(
    server: Callable, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    server(answers(lambda context: plan("ok")), "local")
    monkeypatch.setenv("SAMANTHA_MODEL", "missing")
    with pytest.raises(RuntimeError, match="no model 'missing'.*: scripted-model$"):
        connect(resolve(monkeypatch, tmp_path)).check()


def test_a_server_that_is_not_running_is_named() -> None:
    with pytest.raises(RuntimeError, match="cannot reach the local model server at"):
        LocalLLM(None, "m", "http://127.0.0.1:9").check()


def test_keys_of_every_provider_are_redacted_from_the_journal() -> None:
    for key in ("sk-ant-api03-AbC_123-xyz", "sk-proj-abc_DEF-123", "sk-abcdefgh1234"):
        assert redact(f"key {key} end") == "key [REDACTED] end"
    assert redact("a task-scheduler and a risk-assessment") == (
        "a task-scheduler and a risk-assessment"
    )


def test_detached_chat_uses_the_provider_of_the_resident(
    server: Callable,
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    running = server(answers(lambda context: plan("ok")), "anthropic")
    # The terminal names no provider and has both keys; the resident decides.
    monkeypatch.delenv("SAMANTHA_PROVIDER")
    monkeypatch.setenv("SAMANTHA_STATE_DIR", str(tmp_path / "state"))
    monkeypatch.setattr("builtins.input", lambda prompt: "bye")
    hello = {"pid": 1, "root": str(tmp_path), "project": "p", "model": scripted.MODEL}
    cli._continue_detached(hello | {"provider": "anthropic"}, "hello?")
    assert "(scripted model) done." in capsys.readouterr().out
    assert running.requests == [("POST", "/v1/messages")]


APP = '''"""Counts."""
import samantha
import time

limit = 10
while True:
    print(f"limit={limit}")
    time.sleep(0.05)
'''


@each_provider
def test_story_a_change_through_each_provider(provider: str, tmp_path: Path) -> None:
    path = "module:__main__::limit"

    def planner(context: dict[str, Any]) -> dict[str, Any]:
        return plan("Setting limit.", operation("set", path, 20))

    with SmallHost(tmp_path, APP, answers(planner), provider=provider,
                   SAMANTHA="act") as host:  # fmt: skip
        host.wait_for("cold-start analysis ready")
        assert f"set {path}" in host.ask("limit to 20")
        host.wait_for("limit=20")
        assert host.server.refused == []


def test_story_a_local_model_that_ignores_the_schema(tmp_path: Path) -> None:
    """Not a silent no-op: the terminal and the chat say what is wrong."""

    def respond(body: dict[str, Any]) -> dict[str, Any]:
        return scripted.message("Sure! I think everything looks fine.")

    with SmallHost(tmp_path, APP, respond, provider="local", SAMANTHA="act") as host:
        host.wait_for(
            "cold-start analysis failed .*did not follow the required JSON schema"
        )
        reply = host.ask("limit to 20")
        host.wait_for("act planning failed: .*samantha_runtime_plan")
        assert reply.startswith("Nothing was changed: I could not plan the change: ")
        assert "did not follow the required JSON schema" in reply
