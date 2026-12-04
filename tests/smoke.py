#!/usr/bin/env python3
"""Exercise the app and a deterministic ACP subprocess with disposable data."""
import io
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
import zipfile

ROOT = Path(__file__).resolve().parents[1]

def request(base, path, method="GET", body=None, content_type=None, headers=None):
    request_headers = {"X-Progulki-Request": "1", **(headers or {})}
    if body is not None and not isinstance(body, bytes):
        body = json.dumps(body, ensure_ascii=False).encode()
        content_type = "application/json"
    if content_type:
        request_headers["Content-Type"] = content_type
    with urllib.request.urlopen(urllib.request.Request(base + path, body, request_headers, method=method), timeout=10) as response:
        result = response.read()
        return json.loads(result) if "application/json" in response.headers.get("Content-Type", "") else result

def wait_server(base):
    for _ in range(80):
        try:
            return request(base, "/api/status")
        except (OSError, urllib.error.URLError):
            time.sleep(.1)
    raise RuntimeError("Сервер не запустился")

def await_state(stream, expected):
    while line := stream.readline().decode():
        if line.startswith("data: ") and expected(state := json.loads(line[6:])):
            return state
    raise RuntimeError("Поток ACP завершился раньше ожидаемого состояния")

def check(base):
    assert wait_server(base) == {"connected": False, "upload": False, "writes": []}
    assert b'id="root"' in request(base, "/")
    assert request(base, "/demo/p1.jpg").startswith(b"\xff\xd8\xff")
    try:
        request(base, "/api/drafts", "POST", {}, headers={"Origin": "http://example.invalid"})
        raise AssertionError("Expected origin guard")
    except urllib.error.HTTPError as error:
        assert error.code == 403
    initial = {"kind": "tour", "title": "Тестовый тур", "body": {"fields": {"programByDays": ["Первый день"]}}}
    created = request(base, "/api/drafts", "POST", initial)
    path = "/api/drafts/" + created["id"]
    updated = request(base, path, "PUT", {**initial, "title": "Версия тура", "revision": 1})
    assert updated["revision"] == 2
    assert len(request(base, path + "/history")) == 2
    try:
        request(base, path, "PUT", {**initial, "revision": 1})
        raise AssertionError("Expected stale revision rejection")
    except urllib.error.HTTPError as error:
        assert error.code == 409
    request(base, path + "?revision=2", "DELETE")
    assert request(base, "/api/drafts") == []

    docx = io.BytesIO()
    with zipfile.ZipFile(docx, "w", zipfile.ZIP_DEFLATED) as package:
        package.writestr("word/document.xml", '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Требования &amp; FAQ</w:t></w:r></w:p></w:body></w:document>')
    boundary = "ProgulkiTestBoundary"
    multipart = (f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="test.docx"\r\n\r\n'.encode()
                 + docx.getvalue() + f"\r\n--{boundary}--\r\n".encode())
    brief = request(base, "/api/materials/brief", "POST", multipart, "multipart/form-data; boundary=" + boundary)
    assert "Требования & FAQ" in brief["text"]
    report = request(base, "/api/materials/report", "POST", {"content": "<h2>Город</h2><p>Прогулка по городу</p>", "keyPhrases": "прогулка"})
    assert report["h2"] == 1 and report["keywords"][0]["content"] == 1

    providers = request(base, "/api/agents")
    assert next(item for item in providers if item["id"] == "codex")["available"]
    session = request(base, "/api/agents/sessions", "POST", {"agent": "codex"})
    prefix = "/api/agents/sessions/" + session["id"]
    with urllib.request.urlopen(base + prefix + "/events", timeout=12) as stream:
        view = await_state(stream, lambda state: state["status"] in {"ready", "error"})
        assert view["status"] == "ready", view
        assert view["options"][0]["options"][0]["group"] == "local"
        request(base, prefix + "/options", "POST", {"id": "model", "value": "draft-long"})
        await_state(stream, lambda state: state["options"][0]["currentValue"] == "draft-long")
        request(base, prefix + "/prompt", "POST", {"kind": "dzen", "instruction": "Подготовь тест"})
        view = await_state(stream, lambda state: state["status"] == "done")
        assert view["turnModel"] == "draft-long", view
        assert view["text"] == "Ответ локального агента", view
    request(base, prefix, "DELETE")

def main():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    with tempfile.TemporaryDirectory(prefix="progulki-check-") as directory:
        env = {**os.environ, "PROGULKI_DATA": directory, "PROGULKI_BIND": f"127.0.0.1:{port}",
               "PROGULKI_CODEX_COMMAND": str(ROOT / "tests" / "acp-fixture.py"), "OPENAI_API_KEY": "test-sentinel"}
        for key in ("PROGULKI_CMS_USER_FILE","PROGULKI_CMS_PASSWORD_FILE","PROGULKI_CMS_USER","PROGULKI_CMS_PASSWORD","PROGULKI_CMS_WRITE","PROGULKI_PHOTO_FILE_TYPE","PROGULKI_WEB"):
            env.pop(key, None)
        app = subprocess.Popen([str(ROOT / "target" / "debug" / "progulki")], cwd=ROOT, env=env)
        try:
            check(f"http://127.0.0.1:{port}")
            print("OK: интерфейс, SQLite, DOCX, отчёт, ограничения localhost, ACP и смена модели")
        finally:
            app.terminate()
            app.wait(timeout=15)

if __name__ == "__main__":
    main()
