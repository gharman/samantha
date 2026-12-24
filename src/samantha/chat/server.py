"""Nonblocking-to-host Unix socket chat server."""

from __future__ import annotations
import json
import logging
import os
import re
import socket
import threading
from pathlib import Path
from typing import Any
from ..act import acts
from .protocol import decode, encode

# Commands that need no model: the answer must not wait for one, or depend on it.
_REVERT_ALL = re.compile(
    r"\s*/?(?:please\s+)?(?:revert|undo)\s+(?:all|everything)"
    r"(?:\s+(?:of\s+)?(?:the\s+|your\s+)?(?:changes|interventions))?\s*[.!]*\s*",
    re.I,
)

_LEAVE = re.compile(r"\s*/?leave\s*[.!]*\s*", re.I)


class ChatServer:
    def __init__(self, resident: Any, runtime: Path) -> None:
        self.resident, self.runtime = resident, runtime
        self.path = runtime / f"{os.getpid()}.sock"
        self.sock: socket.socket | None = None
        self.thread: threading.Thread | None = None
        self.running = False
        # Several terminals may attach at once; their requests take turns.
        self._turn = threading.Lock()
        self._clients: set[socket.socket] = set()

    def start(self) -> None:
        self.runtime.mkdir(parents=True, exist_ok=True, mode=0o700)
        if self.runtime.stat().st_mode & 0o077:
            raise PermissionError("unsafe runtime directory permissions")
        self.sock = socket.socket(socket.AF_UNIX)
        # A crashed earlier process with this reused PID may have left its socket.
        self.path.unlink(missing_ok=True)
        self.sock.bind(str(self.path))
        os.chmod(self.path, 0o600)
        self.sock.listen()
        (self.runtime / f"{os.getpid()}.pid").write_text(
            json.dumps({"pid": os.getpid(), "project": self.resident.key})
        )
        self.running = True
        self.thread = threading.Thread(
            target=self._serve, name="samantha-sock", daemon=True
        )
        self.thread.start()

    def _serve(self) -> None:
        assert self.sock
        while self.running:
            try:
                client, _ = self.sock.accept()
            except OSError as exc:
                if self.running:
                    logging.getLogger("samantha").warning("chat disabled: %s", exc)
                return
            if not self.running:  # stop() connected, only to end this wait
                client.close()
                return
            threading.Thread(
                target=self._session,
                args=(client,),
                name="samantha-chat-client",
                daemon=True,
            ).start()

    def _session(self, client: socket.socket) -> None:
        # One operator's failure or disconnect must never end the chat plane.
        self._clients.add(client)
        with client:
            try:
                self._client(client)
            except OSError:
                pass
            except Exception as exc:
                logging.getLogger("samantha").warning("chat client failed: %s", exc)
            finally:
                self._clients.discard(client)

    def _client(self, client: socket.socket) -> None:
        client.sendall(
            encode(
                "hello",
                mode=self.resident.config.mode,
                project=self.resident.key,
                pid=os.getpid(),
                root=str(self.resident.root),
                provider=getattr(self.resident.config, "provider", None),
                model=self.resident.config.model,
            )
        )
        for line in client.makefile("rb"):
            try:
                message = decode(line)
            except (ValueError, json.JSONDecodeError):
                continue
            self.resident.journal.write(
                "chat", direction="in", text=json.dumps(message)
            )
            try:
                if _REVERT_ALL.fullmatch(str(message.get("text", ""))):
                    # Not behind another terminal's request, which can take minutes.
                    response = self._revert_all()
                elif _LEAVE.fullmatch(str(message.get("text", ""))):
                    response = self._leave(client)
                else:
                    with self._turn:
                        response = self._handle(message)
            except Exception as exc:
                logging.getLogger("samantha").warning("chat request failed: %s", exc)
                response = {
                    "ok": False,
                    "mode": self.resident.config.mode,
                    "error": f"Samantha could not answer: {type(exc).__name__}: {exc}",
                }
            self.resident.journal.write(
                "chat", direction="out", text=json.dumps(response)
            )
            client.sendall(encode("status", **response))
            if response.get("left"):
                self.resident.journal.close()
                break
            if message["type"] == "bye":
                break

    def _handle(self, message: dict[str, Any]) -> dict[str, Any]:
        text = str(message.get("text", ""))
        # An explicit command, so questions like "goal of this app?" reach the model.
        if text == "/goal" or text.startswith("/goal "):
            goal = text[len("/goal") :].strip()
            if not goal:
                current = self.resident.config.goal or "not set"
                return {
                    "ok": True,
                    "mode": self.resident.config.mode,
                    "reply": f"Current goal: {current}",
                }
            self.resident.config.goal = goal
            if message.get("persist"):
                with (self.resident.state / "goals.md").open("a") as stream:
                    stream.write(goal + "\n")
            return {
                "ok": True,
                "mode": self.resident.config.mode,
                "reply": f"Goal updated: {goal}",
            }
        if text == "/resolve" or text.startswith("/resolve "):
            return self._resolve(text[len("/resolve") :].strip())
        if text and (cognition := getattr(self.resident, "cognition", None)):
            reply = cognition.chat(text)
            drain = getattr(cognition, "drain_notices", None)
            return {
                "ok": True,
                "mode": self.resident.config.mode,
                "reply": reply,
                "notices": drain() if drain else [],
            }
        if self.resident.config.mode in {"observe", "off"}:
            reply = (
                f"Samantha is in {self.resident.config.mode} mode, which has no "
                "conversation; set SAMANTHA=advise (or act) and restart the host."
            )
        else:
            problem = getattr(self.resident.config, "model_problem", None)
            reply = "Cognition is dormant: " + (problem or "see the terminal") + "."
        return {"ok": True, "mode": self.resident.config.mode, "reply": reply}

    def _revert_all(self) -> dict[str, Any]:
        """'revert all' or 'undo everything': back to the values at the start."""
        mode = self.resident.config.mode
        actuator = getattr(self.resident, "actuator", None)
        if actuator is None:
            reply = f"Nothing to revert: Samantha changes nothing in {mode} mode."
            if acts(self.resident.config):
                reply = f"Nothing to revert: {mode} mode is not running (see the terminal)."
        else:
            reply = actuator.revert_all()
        return {"ok": True, "mode": mode, "reply": reply}

    def _leave(self, client: socket.socket) -> dict[str, Any]:
        """'leave': she goes out of the program, and the program keeps running."""
        self._clients.discard(client)  # this one gets the answer from _client()
        return self._goodbye(self.resident.leave())

    @staticmethod
    def _goodbye(reply: str) -> dict[str, Any]:
        return {"ok": True, "mode": "off", "reply": reply, "left": True}

    def _resolve(self, target: str) -> dict[str, Any]:
        """Operator closes open flags: '/resolve <id>' or '/resolve all'."""
        cognition = getattr(self.resident, "cognition", None)
        flags = getattr(cognition, "open_flags", {})
        if not target:
            listing = "\n".join(
                f"{key}: {flag.get('summary')}" for key, flag in flags.items()
            )
            reply = listing or "No open flags."
        else:
            ids = list(flags) if target == "all" else target.split()
            closed = [i for i in ids if cognition.resolve_flag(i, "operator")]
            reply = f"Resolved: {', '.join(closed)}" if closed else "No such open flag."
        return {"ok": True, "mode": self.resident.config.mode, "reply": reply}

    def stop(self, goodbye: str | None = None) -> None:
        """goodbye: what the other terminals get at their next line, when she leaves a
        program that goes on."""
        self.running = False
        if self.sock:
            # Closing a socket does not wake a thread that waits in accept(); a
            # connection does.
            with socket.socket(socket.AF_UNIX) as wake:
                wake.settimeout(1)
                try:
                    wake.connect(str(self.path))
                except OSError:
                    pass
            if self.thread and self.thread is not threading.current_thread():
                self.thread.join(timeout=1)
            self.sock.close()
        for client in list(self._clients):
            try:
                if goodbye:
                    client.sendall(encode("status", **self._goodbye(goodbye)))
                client.shutdown(socket.SHUT_RD)
            except OSError:
                pass
        self.path.unlink(missing_ok=True)
        (self.runtime / f"{os.getpid()}.pid").unlink(missing_ok=True)
