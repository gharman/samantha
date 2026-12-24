"""A scripted stand-in for the model APIs, for the offline stories.

Only the tests use it. It answers on 127.0.0.1 with fixed text that starts with
LABEL, so a screen from a story cannot pass for a real model's words.

One server speaks the three protocols that Samantha knows (SAMANTHA_PROVIDER):
OpenAI's Responses API, Anthropic's Messages API, and the Chat Completions API of
local servers. A story writes its answers once, for Responses API requests, and
the server translates. It refuses a request that the real API would refuse, and a
request that carries another provider's key.
"""

from __future__ import annotations

import contextlib
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable

LABEL = "(scripted model)"
MODEL = "scripted-model"
PROVIDERS = ("openai", "anthropic", "local")
# Not keys: the scripted model takes these fixed words only.
KEYS = {"openai": "scripted-openai", "anthropic": "scripted-anthropic"}
# Anthropic's requests have no schema name; a field of each schema tells which it is.
SCHEMAS = {"operations": "samantha_runtime_plan", "actions": "samantha_wake",
           "architecture": "samantha_cold_start_analysis"}
# JSON Schema keywords that the Messages API takes, as far as Samantha needs them.
ANTHROPIC_KEYWORDS = {"type", "properties", "required", "additionalProperties", "items",
                      "enum", "description"}


def message(text: str) -> dict[str, Any]:
    """One Responses API payload with this output text."""
    return {"id": "resp_scripted", "object": "response", "status": "completed",
            "output": [{"type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": text}]}]}


def format_name(body: dict[str, Any]) -> str | None:
    return ((body.get("text") or {}).get("format") or {}).get("name")


class Refused(Exception):
    """The real API would answer this request with an error."""

    def __init__(self, status: int, text: str) -> None:
        super().__init__(text)
        self.status = status


def _text(payload: dict[str, Any]) -> str:
    return payload["output"][0]["content"][0]["text"]


def _check_strict(schema: dict[str, Any], keywords: set[str] | None = None) -> None:
    """Strict schemas: every object is closed, and every field is required."""
    if keywords and (unknown := set(schema) - keywords):
        raise Refused(400, f"schema: {', '.join(sorted(unknown))} is not supported")
    if schema.get("type") == "object":
        if schema.get("additionalProperties") is not False:
            raise Refused(400, "schema: additionalProperties must be false")
        if set(schema["required"]) != set(schema["properties"]):
            raise Refused(400, "schema: every property must be required")
        for item in schema["properties"].values():
            _check_strict(item, keywords)
    if "items" in schema:
        _check_strict(schema["items"], keywords)


def _need(body: dict[str, Any], *fields: str) -> None:
    for name in fields:
        if not body.get(name):
            raise Refused(400, f"{name}: Field required")


def _responses_api(body: dict[str, Any], respond: Callable) -> dict[str, Any]:
    _need(body, "model", "input")
    if output := (body.get("text") or {}).get("format"):
        _check_strict(output["schema"])
    return respond(body)


def _messages_api(body: dict[str, Any], respond: Callable) -> dict[str, Any]:
    _need(body, "model", "max_tokens", "messages")
    if {"temperature", "top_p", "top_k"} & set(body):
        raise Refused(400, "sampling parameters are not supported")
    request: dict[str, Any] = {"input": body["messages"]}
    if output := (body.get("output_config") or {}).get("format"):
        _check_strict(output["schema"], ANTHROPIC_KEYWORDS)
        name = next(n for f, n in SCHEMAS.items() if f in output["schema"]["properties"])
        request["text"] = {"format": {"name": name}}
    text = _text(respond(request))
    return {"id": "msg_scripted", "type": "message", "role": "assistant",
            "model": body["model"], "stop_reason": "end_turn",
            "content": [{"type": "thinking", "thinking": "", "signature": "x"},
                        {"type": "text", "text": text}]}


def _chat_completions(body: dict[str, Any], respond: Callable) -> dict[str, Any]:
    _need(body, "model", "messages")
    request: dict[str, Any] = {
        "input": [m for m in body["messages"] if m["role"] != "system"]}
    if output := (body.get("response_format") or {}).get("json_schema"):
        _check_strict(output["schema"])
        request["text"] = {"format": {"name": output["name"]}}
    text = _text(respond(request))
    return {"id": "chatcmpl-scripted", "object": "chat.completion", "model": body["model"],
            "choices": [{"index": 0, "finish_reason": "stop",
                         "message": {"role": "assistant", "content": text}}]}


ENDPOINTS = {
    "/v1/responses": ("openai", _responses_api),
    "/v1/messages": ("anthropic", _messages_api),
    "/v1/chat/completions": ("local", _chat_completions),
}


def serve(respond: Callable[[dict[str, Any]], dict[str, Any]],
          provider: str = "openai") -> ThreadingHTTPServer:
    """Start the scripted model on a free local port, on a daemon thread.
    respond(body) returns the Responses API payload for one Responses API request.
    Only this provider's protocol works. server.requests has (method, path) of each
    request that was answered, and server.refused the reason of each refusal."""

    class Handler(BaseHTTPRequestHandler):
        def _send(self, code: int, payload: dict[str, Any]) -> None:
            data = json.dumps(payload).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def _check_key(self) -> None:
            bearer, api_key = self.headers.get("Authorization"), self.headers.get("x-api-key")
            expected = {"openai": (f"Bearer {KEYS['openai']}", None),
                        "anthropic": (None, KEYS["anthropic"]),
                        "local": (None, None)}[provider]
            if (bearer, api_key) != expected:
                raise Refused(401, "invalid credentials for this provider")
            if provider == "anthropic" and not self.headers.get("anthropic-version"):
                raise Refused(400, "anthropic-version: header is required")

        def _answer(self, answer: Callable[[], dict[str, Any]]) -> None:
            try:
                self._check_key()
                status, payload = 200, answer()
                server.requests.append((self.command, self.path))
            except Exception as exc:
                status = exc.status if isinstance(exc, Refused) else 500
                payload = {"error": {"message": str(exc) or repr(exc)}}
                server.refused.append(f"{self.command} {self.path}: {exc!r}")
            with contextlib.suppress(ConnectionError):  # the program ended
                self._send(status, payload)

        def do_GET(self) -> None:  # noqa: N802
            def models() -> dict[str, Any]:
                if provider == "local" and self.path == "/v1/models":
                    return {"object": "list", "data": [{"id": MODEL, "object": "model"}]}
                if provider != "local" and self.path == f"/v1/models/{MODEL}":
                    return {"id": MODEL}
                raise Refused(404, "not found")

            self._answer(models)

        def do_POST(self) -> None:  # noqa: N802
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))))

            def reply() -> dict[str, Any]:
                owner, endpoint = ENDPOINTS.get(self.path, (None, None))
                if owner != provider:
                    raise Refused(404, "not found")
                return endpoint(body, respond)

            self._answer(reply)

        def log_message(self, *args: Any) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.provider, server.requests, server.refused = provider, [], []
    threading.Thread(target=server.serve_forever, name="scripted-model", daemon=True).start()
    return server


def scripted_env(server: ThreadingHTTPServer) -> dict[str, str]:
    """The settings that point Samantha at the scripted model. Every key is set, as
    on a machine that has several: only the provider's own may reach the server."""
    return {
        "SAMANTHA_PROVIDER": server.provider,
        "OPENAI_API_KEY": KEYS["openai"],
        "ANTHROPIC_API_KEY": KEYS["anthropic"],
        "SAMANTHA_MODEL": MODEL,
        "SAMANTHA_BASE_URL": f"http://127.0.0.1:{server.server_address[1]}",
    }
