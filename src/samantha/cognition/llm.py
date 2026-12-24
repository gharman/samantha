"""Model providers (OpenAI, Anthropic, a local server) and a deterministic fake.

Every provider is a ModelClient: the same four calls (complete, chat, plan_action,
check), the same strict schemas, and the same check of each structured reply
against its schema. A reply that does not fit its schema raises an error, so a
model that cannot follow it is never a silent no-op.
"""

from __future__ import annotations
import copy
import json
import logging
import re
from dataclasses import dataclass
from typing import Any
from urllib.parse import urlsplit


@dataclass(frozen=True)
class Provider:
    """One value of SAMANTHA_PROVIDER, and its defaults."""

    label: str
    key: str  # the setting that holds its key; never sent to another provider
    base_url: str
    model: str | None  # None: SAMANTHA_MODEL is required


PROVIDERS = {
    "openai": Provider(
        "OpenAI", "OPENAI_API_KEY", "https://api.openai.com", "gpt-5.6-terra"
    ),
    "anthropic": Provider(
        "Anthropic", "ANTHROPIC_API_KEY", "https://api.anthropic.com", "claude-opus-5-6"
    ),
    # Most local servers need no key. The default address is Ollama's.
    "local": Provider(
        "the local model server",
        "SAMANTHA_LOCAL_API_KEY",
        "http://localhost:11434",
        None,
    ),
}

JSON_ONLY = "Return a single valid JSON object and no markdown."
CONVERSE = (
    "You are Samantha, the resident intelligence in this program. "
    "Respond naturally and directly to the operator. You can have an "
    "ordinary conversation as well as discuss the supplied project context."
)
PLAN = (
    "Plan a direct response or audited operations over the supplied live "
    "runtime paths. Never invent a path or claim an operation succeeded."
)


class FakeLLM:
    def __init__(
        self, scripts: dict[str, dict[str, Any]] | list[dict[str, Any]] | None = None
    ) -> None:
        self.scripts, self.calls = scripts or {}, 0

    def complete(
        self, messages: list[dict[str, str]], signature: str = "default"
    ) -> dict[str, Any]:
        self.calls += 1
        if isinstance(self.scripts, list):
            return self.scripts[min(self.calls - 1, len(self.scripts) - 1)]
        fallback = self.scripts.get("default", {"assessment": "healthy", "actions": []})
        return self.scripts.get(
            signature, self.scripts.get(signature.removeprefix("wake:"), fallback)
        )

    def chat(self, messages: list[dict[str, str]]) -> str:
        response = self.complete(messages, "chat")
        return str(response.get("answer") or response.get("assessment") or response)


class ModelClient:
    """The calls that Samantha makes. A provider says how to send one request."""

    provider = ""

    def __init__(
        self, api_key: str | None, model: str, base_url: str, timeout: float = 120.0
    ) -> None:
        self.api_key, self.model, self.timeout = api_key, model, timeout
        # "http://localhost:11434/v1" and "http://localhost:11434" are the same.
        self.base_url = base_url.rstrip("/").removesuffix("/v1")

    @property
    def label(self) -> str:
        return PROVIDERS[self.provider].label

    def _headers(self) -> dict[str, str]:
        raise NotImplementedError

    def _answer(
        self,
        messages: list[dict[str, str]],
        instructions: str,
        output: dict[str, Any] | None = None,
    ) -> str:
        """The text of one reply; output is a schema format, None for free text."""
        raise NotImplementedError

    def complete(
        self, messages: list[dict[str, str]], signature: str = "default"
    ) -> dict[str, Any]:
        if signature == "cold_start":
            return self._structured(messages, JSON_ONLY, _cold_start_format())
        if signature.startswith("wake:"):
            return self._structured(messages, JSON_ONLY, _wake_format(), "actions")
        text = self._answer(messages, JSON_ONLY)
        found = _json_object(text)
        return found or {"assessment": text, "answer": text, "actions": []}

    def chat(self, messages: list[dict[str, str]]) -> str:
        """Return unconstrained conversational text rather than structured actions."""
        return self._answer(messages, CONVERSE)

    def plan_action(
        self, messages: list[dict[str, str]], hack: bool = False
    ) -> dict[str, Any]:
        """hack: the plan can replace a function (SAMANTHA=hack)."""
        """Plan runtime tool use with a strict, non-code schema."""
        return self._structured(messages, PLAN, _action_plan_format(hack))

    def check(self) -> None:
        """Validate credentials, connectivity, and model access without token usage."""
        self._request("GET", f"/v1/models/{self.model}", timeout=self._check_timeout)

    @property
    def _check_timeout(self) -> float:
        return min(self.timeout, 30) if self.timeout > 0 else 30

    def _structured(
        self,
        messages: list[dict[str, str]],
        instructions: str,
        output: dict[str, Any],
        trim: str = "",
    ) -> dict[str, Any]:
        """One reply that fits the schema. trim names a list whose items past the
        limit are dropped; other lists that are too long are an error."""
        text = self._answer(messages, instructions, output)
        value = _json_object(text)
        if value and isinstance(value.get(trim), list):
            del value[trim][output["schema"]["properties"][trim]["maxItems"] :]
        problem = (
            "the reply is not a JSON object"
            if value is None
            else schema_mismatch(value, output["schema"])
        )
        if value is None or problem:
            raise RuntimeError(self._not_followed(output["name"], str(problem), text))
        return value

    def _not_followed(self, name: str, problem: str, text: str) -> str:
        return (
            f"the model {self.model} did not follow the required JSON schema "
            f"({name}): {problem}. The reply starts with {text[:120]!r}"
        )

    def _request(
        self,
        method: str,
        path: str,
        body: dict[str, Any] | None = None,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        import httpx

        timeout = timeout or self.timeout or None
        try:
            response = httpx.request(
                method,
                f"{self.base_url}{path}",
                timeout=timeout,
                headers=self._headers(),
                json=body,
            )
        except httpx.TimeoutException as exc:
            raise RuntimeError(
                f"no answer from {self.label} at {self.base_url} in {timeout:g} s"
            ) from exc
        except httpx.TransportError as exc:
            raise RuntimeError(
                f"cannot reach {self.label} at {self.base_url}: "
                f"{exc or type(exc).__name__}"
            ) from exc
        if not response.is_success:
            raise ProviderError(
                f"{self.label} returned HTTP {response.status_code}: "
                f"{_error_detail(response)}",
                response.status_code,
            )
        try:
            payload = response.json()
        except ValueError:
            payload = None
        if not isinstance(payload, dict):
            raise RuntimeError(
                f"{self.label} at {self.base_url} returned something that is not JSON"
            )
        return payload


class ProviderError(RuntimeError):
    """An HTTP error answer from a provider."""

    def __init__(self, message: str, status: int) -> None:
        super().__init__(message)
        self.status = status


class OpenAILLM(ModelClient):
    """OpenAI's Responses API."""

    provider = "openai"

    def _headers(self) -> dict[str, str]:
        return {"Authorization": f"Bearer {self.api_key}"}

    def _answer(
        self,
        messages: list[dict[str, str]],
        instructions: str,
        output: dict[str, Any] | None = None,
    ) -> str:
        body = {"model": self.model, "input": messages, "instructions": instructions}
        if output:
            body["text"] = {"format": output}
        return _output_text(self._request("POST", "/v1/responses", body))


class AnthropicLLM(ModelClient):
    """Anthropic's Messages API, with structured outputs for the schemas."""

    provider = "anthropic"
    # Thinking counts toward this limit too. More than this needs streaming.
    MAX_TOKENS = 16_000
    # Models that can hand a request which their safety classifiers decline to
    # another Anthropic model, in the same call.
    FALLBACK = re.compile(r"claude-(?:fable-5|opus-5|sonnet-5-[5-9])")

    def _headers(self) -> dict[str, str]:
        headers = {
            "x-api-key": str(self.api_key),
            "anthropic-version": "2026-10-21",
        }
        if self._falls_back():
            headers["anthropic-beta"] = "server-side-fallback-2026-07-01"
        return headers

    def _falls_back(self) -> bool:
        # A gateway in front of the API can refuse the beta header.
        official = self.base_url == PROVIDERS["anthropic"].base_url
        return official and bool(self.FALLBACK.match(self.model))

    def _answer(
        self,
        messages: list[dict[str, str]],
        instructions: str,
        output: dict[str, Any] | None = None,
    ) -> str:
        body: dict[str, Any] = {
            "model": self.model,
            "max_tokens": self.MAX_TOKENS,
            "system": instructions,
            "messages": messages,
        }
        if output:
            body["output_config"] = {
                "format": {
                    "type": "json_schema",
                    "schema": _without_limits(output["schema"]),
                }
            }
        if self._falls_back():
            body["fallbacks"] = "default"
        payload = self._request("POST", "/v1/messages", body)
        if payload.get("stop_reason") == "schema_enforcement_failed":
            # The same request can succeed the second time.
            payload = self._request("POST", "/v1/messages", body)
        stop = payload.get("stop_reason")
        if stop == "refusal":
            category = (payload.get("stop_details") or {}).get("category")
            raise RuntimeError(
                "Anthropic refused the response"
                + (f" (category: {category})" if category else "")
            )
        if output and stop != "end_turn":
            limit = f" of {self.MAX_TOKENS} tokens" if stop == "max_tokens" else ""
            raise RuntimeError(
                f"Anthropic's reply is not complete (stop_reason: {stop}{limit})"
            )
        texts = [
            str(block.get("text"))
            for block in payload.get("content") or []
            if block.get("type") == "text" and block.get("text")
        ]
        if not texts:
            raise RuntimeError(
                f"Anthropic's reply contained no text (stop_reason: {stop})"
            )
        return texts[-1] if output else "".join(texts)


class LocalLLM(ModelClient):
    """A server with OpenAI's Chat Completions API: Ollama, LM Studio, vLLM."""

    provider = "local"
    _warned = False

    def _headers(self) -> dict[str, str]:
        return {"Authorization": f"Bearer {self.api_key}"} if self.api_key else {}

    def check(self) -> None:
        """The server answers, and it has the model."""
        try:
            listed = self._request("GET", "/v1/models", timeout=self._check_timeout)
        except ProviderError as exc:
            if exc.status == 404:
                return  # a server with no list: the first request will tell
            raise
        names = [str(row.get("id")) for row in listed.get("data") or []]
        if self.model not in names and f"{self.model}:latest" not in names:
            raise RuntimeError(
                f"{self.label} at {self.base_url} has no model {self.model!r}; "
                f"SAMANTHA_MODEL can be: {', '.join(names) or '(it lists no models)'}"
            )

    def _answer(
        self,
        messages: list[dict[str, str]],
        instructions: str,
        output: dict[str, Any] | None = None,
    ) -> str:
        body: dict[str, Any] = {"model": self.model, "stream": False}
        if output:
            schema = {key: output[key] for key in ("name", "strict", "schema")}
            body["response_format"] = {"type": "json_schema", "json_schema": schema}
            # A server can ignore response_format, so the prompt has the schema too.
            instructions += (
                "\nAnswer with one JSON object that follows this JSON schema:\n"
                + json.dumps(output["schema"])
            )
        body["messages"] = [{"role": "system", "content": instructions}, *messages]
        payload = self._request("POST", "/v1/chat/completions", body)
        self._check_context(payload, body["messages"])
        choice = (payload.get("choices") or [{}])[0]
        text = (choice.get("message") or {}).get("content")
        if choice.get("finish_reason") == "length" and (output or not text):
            raise RuntimeError(
                f"the reply of {self.model} was cut at a token limit of the server; "
                f"{_CONTEXT_HINT}"
            )
        if not isinstance(text, str) or not text.strip():
            raise RuntimeError(f"the model {self.model} returned no text")
        return text

    def _check_context(self, payload: dict[str, Any], messages: list[Any]) -> None:
        """Say it once when the server read only a part of the prompt."""
        read = (payload.get("usage") or {}).get("prompt_tokens")
        sent = sum(len(message["content"]) for message in messages)
        # Source and JSON have 2 to 5 characters per token.
        if self._warned or not isinstance(read, int) or not 0 < read * 10 < sent:
            return
        self._warned = True
        logging.getLogger("samantha").warning(
            "%s read %s tokens of a prompt of %s characters: the rest was cut; %s",
            self.label,
            read,
            sent,
            _CONTEXT_HINT,
        )

    def _not_followed(self, name: str, problem: str, text: str) -> str:
        return (
            super()._not_followed(name, problem, text)
            + ". Use a larger model, or a server that enforces response_format "
            "json_schema"
        )


_CONTEXT_HINT = (
    "give the model a longer context (for Ollama: OLLAMA_CONTEXT_LENGTH=64000 "
    "ollama serve)"
)

_CLIENTS: dict[str, type[ModelClient]] = {
    client.provider: client for client in (OpenAILLM, AnthropicLLM, LocalLLM)
}


def connect(config: Any, model: str | None = None) -> ModelClient:
    """The client for the provider that Config.resolve() chose."""
    return _CLIENTS[config.provider](
        config.api_key, model or config.model, config.base_url, config.llm_timeout
    )


def provider_of(base_url: str) -> str | None:
    """The provider whose own address this is; None for any other address."""
    host = urlsplit(base_url).hostname
    for name in ("openai", "anthropic"):
        if host == urlsplit(PROVIDERS[name].base_url).hostname:
            return name
    return None


def _json_object(text: str) -> dict[str, Any] | None:
    """The JSON object in a reply, also with text or a code fence around it."""
    for candidate in (text, *re.findall(r"\{.*\}", text, re.S)):
        try:
            value = json.loads(candidate)
        except ValueError:
            continue
        if isinstance(value, dict):
            return value
    return None


_JSON_TYPES: dict[str, Any] = {
    "object": dict,
    "array": list,
    "string": str,
    "number": (int, float),
    "boolean": bool,
    "null": type(None),
}


def schema_mismatch(value: Any, schema: dict[str, Any], where: str = "") -> str | None:
    """The first place where value does not fit the schema, or None. It knows the
    keywords that the schemas in this file use."""
    here = where or "the reply"
    kinds = schema["type"] if isinstance(schema["type"], list) else [schema["type"]]
    if not any(
        isinstance(value, _JSON_TYPES[kind])
        and (kind == "boolean" or not isinstance(value, bool))
        for kind in kinds
    ):
        return f"{here} is not {' or '.join(kinds)}"
    if "enum" in schema and value not in schema["enum"]:
        return f"{here} is {value!r}, not one of {', '.join(schema['enum'])}"
    if isinstance(value, dict):
        fields = schema["properties"]
        for name in schema["required"]:
            if name not in value:
                return f"{here} has no {name!r}"
        for name, item in value.items():
            if name not in fields:
                return f"{here} has an unknown field {name!r}"
            inside = f"{where}.{name}" if where else name
            if problem := schema_mismatch(item, fields[name], inside):
                return problem
    if isinstance(value, list):
        if len(value) > schema.get("maxItems", len(value)):
            return f"{here} has {len(value)} items, more than {schema['maxItems']}"
        for index, item in enumerate(value):
            if problem := schema_mismatch(item, schema["items"], f"{here}[{index}]"):
                return problem
    return None


def _without_limits(schema: dict[str, Any]) -> dict[str, Any]:
    """Anthropic's API has no maxItems: put the limit in the description. The
    reply is still checked against the full schema."""
    schema = copy.deepcopy(schema)
    pending = [schema]
    while pending:
        node = pending.pop()
        if (limit := node.pop("maxItems", None)) is not None:
            node["description"] = f"At most {limit} items."
        pending += node.get("properties", {}).values()
        if "items" in node:
            pending.append(node["items"])
    return schema


def _error_detail(response: Any) -> str:
    try:
        payload = response.json()
        return str(payload.get("error", {}).get("message") or "request rejected")[:500]
    except (ValueError, AttributeError):
        return response.text[:500] or "request rejected"


def _cold_start_format() -> dict[str, Any]:
    fields = (
        "architecture",
        "goals",
        "watching",
        "knob_candidates",
        "protected",
        "ambiguities",
    )
    properties: dict[str, Any] = {"summary": {"type": "string"}}
    properties.update(
        {name: {"type": "array", "items": {"type": "string"}} for name in fields}
    )
    return {
        "type": "json_schema",
        "name": "samantha_cold_start_analysis",
        "strict": True,
        "schema": {
            "type": "object",
            "properties": properties,
            "required": ["summary", *fields],
            "additionalProperties": False,
        },
    }


def _wake_format() -> dict[str, Any]:
    action = {
        "type": "object",
        "properties": {
            "type": {
                "type": "string",
                "enum": ["flag", "question", "proposal", "resolve"],
            },
            "flag_id": {"type": "string"},
            "summary": {"type": "string"},
            "evidence": {"type": "string"},
            "prediction": {"type": "string"},
        },
        "required": ["type", "flag_id", "summary", "evidence", "prediction"],
        "additionalProperties": False,
    }
    return {
        "type": "json_schema",
        "name": "samantha_wake",
        "strict": True,
        "schema": {
            "type": "object",
            "properties": {
                "assessment": {"type": "string"},
                "actions": {"type": "array", "items": action, "maxItems": 3},
            },
            "required": ["assessment", "actions"],
            "additionalProperties": False,
        },
    }


def _action_plan_format(hack: bool = False) -> dict[str, Any]:
    operation = {
        "type": "object",
        "properties": {
            "op": {
                "type": "string",
                "enum": [
                    "search",
                    "inspect",
                    "set",
                    "append",
                    "enqueue",
                    "call",
                    "intercept",
                    "rewrite_output",
                    "emit",
                    "revert",
                ],
            },
            "effect": {"type": "string", "enum": ["read", "write"]},
            "path": {"type": ["string", "null"]},
            "query": {"type": ["string", "null"]},
            "value_json": {"type": ["string", "null"]},
            "args_json": {"type": ["string", "null"]},
            "kwargs_json": {"type": ["string", "null"]},
            "lifetime": {
                "type": "string",
                "enum": [
                    "one_shot",
                    "temporary",
                    "process",
                    "until_failure",
                    "contextual",
                ],
            },
            "duration_s": {"type": ["number", "null"]},
            "reason": {"type": "string"},
        },
        "required": [
            "op",
            "effect",
            "path",
            "query",
            "value_json",
            "args_json",
            "kwargs_json",
            "lifetime",
            "duration_s",
            "reason",
        ],
        "additionalProperties": False,
    }
    if hack:
        # Only here can a model send code; no other mode has a field for it.
        operation["properties"]["op"]["enum"].append("replace")
        operation["properties"]["source"] = {"type": ["string", "null"]}
        operation["required"].append("source")
    return {
        "type": "json_schema",
        "name": "samantha_runtime_plan",
        "strict": True,
        "schema": {
            "type": "object",
            "properties": {
                "intent": {"type": "string", "enum": ["converse", "inspect", "act"]},
                "reply": {"type": "string"},
                "done": {"type": "boolean"},
                "lifetime": {
                    "type": "string",
                    "enum": [
                        "one_shot",
                        "temporary",
                        "process",
                        "until_failure",
                        "contextual",
                    ],
                },
                "operations": {"type": "array", "items": operation, "maxItems": 12},
            },
            "required": ["intent", "reply", "done", "lifetime", "operations"],
            "additionalProperties": False,
        },
    }


def _output_text(payload: dict[str, Any]) -> str:
    """Find text across Responses output items, skipping reasoning/tool records."""
    if isinstance(payload.get("output_text"), str) and payload["output_text"]:
        return payload["output_text"]
    refusals = []
    for item in payload.get("output", []):
        for content in item.get("content", []) or []:
            text = content.get("text")
            if isinstance(text, str) and text:
                return text
            refusal = content.get("refusal")
            if refusal:
                refusals.append(str(refusal))
    if refusals:
        raise RuntimeError(f"OpenAI refused the response: {'; '.join(refusals)}")
    status = payload.get("status", "unknown")
    details = payload.get("incomplete_details") or {}
    suffix = f": {details}" if details else ""
    raise RuntimeError(f"OpenAI response contained no text (status={status}){suffix}")
