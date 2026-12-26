"""Brain text I/O names UTF-8 instead of the platform's default encoding.

On Windows the default text encoding is the ANSI code page (cp1252, cp936,
...), not UTF-8, so a file or tool output with non-ASCII text fails to decode
unless the call names the encoding (public #2334). These tests check the
runtime calls that read text on Windows, and they also run on macOS and Linux.
"""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

from freefall import cli, update
from freefall.catalog import _read_cache
from freefall.providers import chatgpt


def _spy_read_text(monkeypatch):
    """Record the encoding every Path.read_text call names."""
    seen: list[str | None] = []
    real = Path.read_text

    def spy(self, *args, **kwargs):
        seen.append(kwargs.get("encoding"))
        return real(self, *args, **kwargs)

    monkeypatch.setattr(Path, "read_text", spy)
    return seen


def test_a_cached_catalog_with_non_ascii_text_is_read_as_utf8(tmp_path, monkeypatch):
    path = tmp_path / "openrouter.json"
    path.write_text(
        '{"fetched_at": 1700000000.0, "models": ['
        '{"id": "vendor/modele", "name": "M\u00e9lodie \u4e2d\u6587", "vision": false, "tools": false, "context": 1}]}',
        encoding="utf-8",
    )
    seen = _spy_read_text(monkeypatch)
    cached = _read_cache(path)
    assert cached is not None and cached[1][0].name == "M\u00e9lodie \u4e2d\u6587"
    assert seen == ["utf-8"]


def test_the_update_key_file_is_read_as_utf8(tmp_path, monkeypatch):
    path = tmp_path / "update_keys.json"
    path.write_text('{"schema": 1, "keys": []}', encoding="utf-8")
    seen = _spy_read_text(monkeypatch)
    assert update.load_keys(path) == []
    assert seen == ["utf-8"]


def test_codex_output_is_decoded_as_utf8_with_replacement(monkeypatch):
    # Codex writes UTF-8; on Windows a cp1252 or C-locale default would fail
    # to decode some of its lines and kill the reader thread.
    calls: list[dict] = []

    def fake_run(argv, **kwargs):
        calls.append(kwargs)
        return subprocess.CompletedProcess(argv, 0, stdout="ok", stderr="")

    monkeypatch.setattr(chatgpt, "child_env", lambda argv0: {})
    monkeypatch.setattr(subprocess, "run", fake_run)
    assert chatgpt._run(["codex", "--version"]) is not None
    assert calls[0]["text"] is True
    assert calls[0]["encoding"] == "utf-8"
    assert calls[0]["errors"] == "replace"


def test_doctor_tool_output_is_decoded_as_utf8_with_replacement(monkeypatch):
    calls: list[dict] = []

    def fake_run(argv, **kwargs):
        calls.append(kwargs)
        return subprocess.CompletedProcess(argv, 0, stdout="", stderr="")

    monkeypatch.setattr(subprocess, "run", fake_run)
    result = cli._run_quiet([sys.executable, "-c", "pass"])
    assert result is not None and result.returncode == 0
    assert calls[0]["encoding"] == "utf-8"
    assert calls[0]["errors"] == "replace"
