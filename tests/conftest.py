"""Keep the pytest process itself from arming a Samantha resident.

`import samantha` arms a resident in the importing process. Under pytest that
is the test runner, and with a developer's .env in the repository root it would
start real cognition (and model calls) during the tests. The tests that need a
resident start their own subprocess with an explicit environment.
"""

import os

_saved = os.environ.get("SAMANTHA")
os.environ["SAMANTHA"] = "off"
import samantha  # noqa: E402,F401  (imported once, unarmed)

if _saved is None:
    del os.environ["SAMANTHA"]
else:
    os.environ["SAMANTHA"] = _saved

import pytest  # noqa: E402


@pytest.fixture(autouse=True)
def _no_model_settings(monkeypatch: pytest.MonkeyPatch) -> None:
    """A developer's own keys and model settings must not change a test."""
    for key in ("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "SAMANTHA_LOCAL_API_KEY",
                "SAMANTHA_PROVIDER", "SAMANTHA_MODEL", "SAMANTHA_BASE_URL"):  # fmt: skip
        monkeypatch.delenv(key, raising=False)
