#!/usr/bin/env python3
"""Сквозная проверка сценариев: граф, ветки, подтверждение, файлы, повтор, ревизии."""
import json
import os
from datetime import datetime, timedelta, timezone
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from zoneinfo import ZoneInfo

ROOT = Path(__file__).resolve().parents[1]


def request(base, path, method="GET", body=None):
    headers = {"X-Progulki-Request": "1"}
    if body is not None:
        body = json.dumps(body, ensure_ascii=False).encode()
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(base + path, body, headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=15) as response:
            raw = response.read()
            if not raw:
                return None
            return json.loads(raw)
    except urllib.error.HTTPError as error:
        return {"status": error.code, "error": json.loads(error.read() or b"{}").get("error")}


def wait_server(base):
    for _ in range(80):
        try:
            return request(base, "/api/status")
        except (OSError, urllib.error.URLError):
            time.sleep(.1)
    raise RuntimeError("Сервер не запустился")


def await_run(base, run_id, timeout=30):
    """Читает SSE прогона до финального статуса."""
    deadline = time.time() + timeout
    with urllib.request.urlopen(base + "/api/runs/" + run_id + "/events", timeout=timeout) as stream:
        while time.time() < deadline:
            line = stream.readline()
            if not line:
                break
            if not line.startswith(b"data: "):
                continue
            view = json.loads(line[6:])
            if view.get("status") in {"done", "error", "cancelled"}:
                return view
    raise RuntimeError("Прогон не завершился")


def wait_status(base, run_id, statuses, timeout=45):
    """Ждёт, пока прогон дойдёт до одного из статусов."""
    deadline = time.time() + timeout
    view = None
    while time.time() < deadline:
        view = request(base, "/api/runs/" + run_id)
        if isinstance(view, dict) and view.get("status") in statuses:
            return view
        time.sleep(.1)
    raise RuntimeError("Прогон не дошёл до " + str(statuses) + ": " + json.dumps(view, ensure_ascii=False))


def fetch(base, path):
    """Скачивает файл без разбора JSON: статус, тип, тело."""
    req = urllib.request.Request(base + path, headers={"X-Progulki-Request": "1"})
    try:
        with urllib.request.urlopen(req, timeout=15) as response:
            return response.status, response.headers.get("Content-Type", ""), response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.headers.get("Content-Type", ""), error.read()


def branch_graph(draft_id, value="5", export_format="md"):
    """Ветка «да» ведёт к агенту и подтверждению, «нет» — сразу к файлу."""
    return {
        "nodes": [
            {"id": "s1", "type": "source", "title": "Источник", "config": {"from": "draft", "draftId": draft_id}},
            {"id": "t1", "type": "template", "title": "Текст", "config": {"target": "text", "template": "Дом учёных"}},
            {"id": "c1", "type": "condition", "title": "Условие", "config": {"field": "text.length", "op": "gt", "value": value}},
            {"id": "a1", "type": "agent", "title": "Агент", "config": {"agent": "codex", "taskKind": "dzen"}},
            {"id": "ap1", "type": "approval", "title": "Подтверждение", "config": {"message": "Сохранить «{{ meta.name }}»?"}},
            {"id": "d1", "type": "draft", "title": "Черновик", "config": {"kind": "dzen", "title": "{{ meta.name }} — сценарий", "body": {"content": "{{ text }}"}}},
            {"id": "e1", "type": "export", "title": "Файл", "config": {"format": export_format, "filename": "{{ meta.name }} — материал"}},
        ],
        "edges": [
            {"from": "s1", "to": "t1"},
            {"from": "t1", "to": "c1"},
            {"from": "c1", "to": "a1", "port": "true"},
            {"from": "a1", "to": "ap1"},
            {"from": "ap1", "to": "d1"},
            {"from": "c1", "to": "e1", "port": "false"},
        ],
        "limits": {"steps": 12, "minutes": 5},
    }


def photo_graph(draft_id):
    """Локальные фото без сети: фото → условие по количеству → файл."""
    return {
        "nodes": [
            {"id": "s1", "type": "source", "title": "Источник", "config": {"from": "draft", "draftId": draft_id}},
            {"id": "p1", "type": "photo", "title": "Фото", "config": {"source": "local", "limit": 12}},
            {"id": "c1", "type": "condition", "title": "Условие", "config": {"field": "photos.count", "op": "gt", "value": "0"}},
            {"id": "d1", "type": "draft", "title": "Черновик", "config": {"kind": "dzen", "title": "{{ meta.name }} — фото", "body": {"content": "{{ text }}"}}},
            {"id": "e1", "type": "export", "title": "Файл", "config": {"format": "md", "filename": "{{ meta.name }} — фото"}},
        ],
        "edges": [
            {"from": "s1", "to": "p1"},
            {"from": "p1", "to": "c1"},
            {"from": "c1", "to": "d1", "port": "true"},
            {"from": "c1", "to": "e1", "port": "false"},
        ],
        "limits": {"steps": 10, "minutes": 5},
    }


def retry_graph(draft_id, op="gt"):
    """Условие падает на прогоне: подстановка даёт слово, а для «больше» нужно число."""
    field, value = ("text.length", "{{ meta.name }}") if op == "gt" else ("text", "учёных")
    return {
        "nodes": [
            {"id": "s1", "type": "source", "title": "Источник", "config": {"from": "draft", "draftId": draft_id}},
            {"id": "c1", "type": "condition", "title": "Условие", "config": {"field": field, "op": op, "value": value}},
            {"id": "d1", "type": "draft", "title": "Черновик", "config": {"kind": "dzen", "title": "{{ meta.name }} — повтор", "body": {"content": "{{ text }}"}}},
        ],
        "edges": [{"from": "s1", "to": "c1"}, {"from": "c1", "to": "d1", "port": "true"}],
        "limits": {"steps": 10, "minutes": 5},
    }


def graph(draft_id, kind="dzen"):
    return {
        "nodes": [
            {"id": "s1", "type": "source", "title": "Источник", "config": {"from": "draft", "draftId": draft_id}, "position": {"x": 0, "y": 0}},
            {"id": "t1", "type": "template", "title": "Шаблон", "config": {"target": "instruction", "template": "Перепиши: {{ text }}"}},
            {"id": "a1", "type": "agent", "title": "Агент", "config": {"agent": "codex", "taskKind": "dzen"}},
            {"id": "d1", "type": "draft", "title": "Черновик", "config": {"kind": kind, "title": "{{ meta.name }} — сценарий", "body": {"content": "{{ text }}"}}},
        ],
        "edges": [{"from": "s1", "to": "t1"}, {"from": "t1", "to": "a1"}, {"from": "a1", "to": "d1"}],
        "limits": {"steps": 10, "minutes": 5},
    }


def check(base):
    assert wait_server(base)["connected"] is False
    assert request(base, "/api/scenarios") == []
    nodes = request(base, "/api/scenarios/nodes")
    assert [item["type"] for item in nodes] == ["source", "program_each", "program_data", "program_audit", "program_write", "template", "variables", "agent", "condition", "switch", "transform", "stop", "photo", "approval", "export", "draft"], nodes

    source = request(base, "/api/drafts", "POST", {"kind": "dzen", "title": "Исходник", "body": {"content": "Дом учёных, парадные залы"}})
    before = request(base, "/api/drafts")

    assert request(base, "/api/scenarios/validate", "POST", {"graph": {"nodes": [], "edges": []}})["status"] == 400
    broken = graph(source["id"])
    broken["edges"].append({"from": "d1", "to": "t1"})
    assert request(base, "/api/scenarios/validate", "POST", {"graph": broken})["status"] == 400
    good = request(base, "/api/scenarios/validate", "POST", {"graph": graph(source["id"])})
    assert good == {"ok": True, "steps": 4, "order": [{"id": "s1", "type": "source"}, {"id": "t1", "type": "template"}, {"id": "a1", "type": "agent"}, {"id": "d1", "type": "draft"}]}, good

    scenario = request(base, "/api/scenarios", "POST", {"name": "Проверка сценария", "graph": graph(source["id"])})
    assert scenario["revision"] == 1 and len(scenario["graph"]["nodes"]) == 4, scenario
    assert scenario["graph"]["nodes"][0]["position"] == {"x": 0, "y": 0}
    assert request(base, "/api/scenarios")[0]["nodes"] == 4

    dry = request(base, "/api/scenarios/" + scenario["id"] + "/run", "POST", {"dryRun": True})
    view = await_run(base, dry["runId"])
    assert view["status"] == "done", view
    assert [step["status"] for step in view["steps"]] == ["done"] * 4, view
    assert view["text"].startswith("[dry-run] Перепиши: content: Дом учёных"), view["text"]
    history = request(base, "/api/runs/" + dry["runId"] + "/history")
    assert [step["kind"] for step in history] == ["source", "template", "agent", "draft"], history
    step = request(base, "/api/runs/" + dry["runId"] + "/history/2")
    assert step["node"]["title"] == "Шаблон" and "Дом учёных" in step["input"]["text"], step
    assert "Дом учёных" in step["output"]["dataPreview"]["prompt"], step
    assert len(request(base, "/api/drafts")) == len(before), "холостой прогон не должен сохранять черновик"

    real = request(base, "/api/scenarios/" + scenario["id"] + "/run", "POST", {"dryRun": False})
    view = await_run(base, real["runId"], timeout=60)
    assert view["status"] == "done", view
    assert view["text"] == "Ответ локального агента", view["text"]
    # Узел «Черновик» стал устаревшим: прогон его пропускает и черновики не плодит.
    assert len(request(base, "/api/drafts")) == len(before), "устаревший шаг черновика ничего не сохраняет"

    runs = request(base, "/api/runs?scenario=" + scenario["id"])
    assert [run["status"] for run in runs] == ["done", "done"], runs
    assert request(base, "/api/runs/" + real["runId"])["steps"][1]["nodeId"] == "t1"

    saved = request(base, "/api/scenarios/" + scenario["id"], "PUT", {"name": "Проверка сценария 2", "graph": graph(source["id"]), "revision": 1})
    assert saved["revision"] == 2, saved
    stale = request(base, "/api/scenarios/" + scenario["id"], "PUT", {"name": "Старая", "graph": graph(source["id"]), "revision": 1})
    assert stale["status"] == 409, stale

    assert request(base, "/api/scenarios/" + scenario["id"] + "?revision=2", "DELETE") is None
    assert request(base, "/api/scenarios") == []
    assert request(base, "/api/runs?scenario=" + scenario["id"]) == []
    check_engine(base)
    check_logic(base)
    check_schedule(base)


def check_engine(base):
    """Ветки, подтверждение, фото, файлы, повтор с шага, расписание."""
    draft = request(base, "/api/drafts", "POST", {"kind": "dzen", "title": "Материал", "body": {"content": "Дом учёных"}})
    drafts = len(request(base, "/api/drafts"))

    branch = branch_graph(draft["id"])
    good = request(base, "/api/scenarios/validate", "POST", {"graph": branch})
    assert [item["id"] for item in good["order"]] == ["s1", "t1", "c1", "a1", "ap1", "d1", "e1"], good
    no_port = branch_graph(draft["id"])
    no_port["edges"][2] = {"from": "c1", "to": "a1"}
    assert request(base, "/api/scenarios/validate", "POST", {"graph": no_port})["status"] == 400, "ветка без порта"
    stray_port = branch_graph(draft["id"])
    stray_port["edges"][0] = {"from": "s1", "to": "t1", "port": "true"}
    assert request(base, "/api/scenarios/validate", "POST", {"graph": stray_port})["status"] == 400, "порт у обычного шага"
    twice_port = branch_graph(draft["id"])
    twice_port["nodes"].append({"id": "e2", "type": "export", "title": "Файл 2", "config": {"format": "md", "filename": "дубль"}})
    twice_port["edges"].append({"from": "c1", "to": "e2", "port": "true"})
    assert request(base, "/api/scenarios/validate", "POST", {"graph": twice_port})["status"] == 400, "две ветки с одного порта"

    scenario = request(base, "/api/scenarios", "POST", {"name": "Ветки и подтверждение", "graph": branch})
    started = request(base, "/api/scenarios/" + scenario["id"] + "/run", "POST", {"dryRun": True})
    view = wait_status(base, started["runId"], {"waiting"})
    assert view["dry"] is True, view
    steps = {step["nodeId"]: step for step in view["steps"]}
    assert steps["c1"]["output"]["port"] == "true", steps["c1"]
    assert steps["ap1"]["status"] == "waiting" and "d1" not in steps, steps
    assert view["approvals"][0]["message"] == "Сохранить «Материал»?", view["approvals"]
    assert request(base, "/api/scenarios/" + scenario["id"] + "/run", "POST", {"dryRun": True})["status"] == 409, "двойной запуск"

    request(base, "/api/runs/" + started["runId"] + "/approve", "POST", {"decision": "approve"})
    view = wait_status(base, started["runId"], {"done"})
    agreed = {step["nodeId"]: step for step in view["steps"]}
    assert agreed["ap1"]["status"] == "done" and agreed["d1"]["status"] == "done", view["steps"]
    assert "e1" not in agreed, "ветка «нет» не должна выполняться"
    assert len(request(base, "/api/drafts")) == drafts, "холостой прогон не сохраняет черновик"

    again = request(base, "/api/scenarios/" + scenario["id"] + "/run", "POST", {"dryRun": True})
    wait_status(base, again["runId"], {"waiting"})
    rejected = request(base, "/api/runs/" + again["runId"] + "/approve", "POST", {"decision": "reject"})
    assert rejected["status"] == "cancelled", rejected
    assert {step["nodeId"]: step["status"] for step in rejected["steps"]}["ap1"] == "skipped", rejected["steps"]

    files = request(base, "/api/scenarios", "POST", {"name": "Экспорт", "graph": branch_graph(draft["id"], value="50")})
    for export_format, prefix, kind in (
        ("md", b"# ", "text/markdown"),
        ("html", b"<!doctype html>", "text/html"),
        ("docx", b"PK", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
    ):
        if export_format != "md":
            files = request(base, "/api/scenarios/" + files["id"], "PUT", {
                "name": "Экспорт", "revision": files["revision"],
                "graph": branch_graph(draft["id"], value="50", export_format=export_format)})
        run = request(base, "/api/scenarios/" + files["id"] + "/run", "POST", {"dryRun": False})
        view = wait_status(base, run["runId"], {"done"})
        steps = {step["nodeId"]: step for step in view["steps"]}
        assert steps["c1"]["output"]["port"] == "false", steps["c1"]
        assert "a1" not in steps and "ap1" not in steps, steps
        assert len(view["files"]) == 1, view["files"]
        name = view["files"][0]["name"]
        assert name.endswith("." + export_format), name
        status, content_type, body = fetch(base, "/api/runs/" + run["runId"] + "/files/" + urllib.parse.quote(name))
        assert status == 200 and content_type.startswith(kind), (status, content_type)
        assert body.startswith(prefix), body[:40]
        assert len(request(base, "/api/drafts")) == drafts, "ветка файла не сохраняет черновик"

    assert fetch(base, "/api/runs/" + run["runId"] + "/files/" + urllib.parse.quote("../secret", safe=""))[0] == 400
    assert fetch(base, "/api/runs/" + run["runId"] + "/files/" + urllib.parse.quote("нет-такого.md"))[0] == 404

    photo = request(base, "/api/scenarios", "POST", {"name": "Фото", "graph": photo_graph(draft["id"])})
    run = request(base, "/api/scenarios/" + photo["id"] + "/run", "POST", {"dryRun": False})
    view = wait_status(base, run["runId"], {"done"})
    steps = {step["nodeId"]: step for step in view["steps"]}
    assert any("локальные загрузки" in line for line in steps["p1"]["output"]["log"]), steps["p1"]
    assert steps["c1"]["output"]["port"] == "false", steps["c1"]

    retry = request(base, "/api/scenarios", "POST", {"name": "Повтор", "graph": retry_graph(draft["id"])})
    run = request(base, "/api/scenarios/" + retry["id"] + "/run", "POST", {"dryRun": False})
    view = wait_status(base, run["runId"], {"error"})
    assert "число" in (view["error"] or ""), view
    fixed = request(base, "/api/scenarios/" + retry["id"], "PUT", {"name": "Повтор", "revision": retry["revision"], "graph": retry_graph(draft["id"], op="contains")})
    assert fixed["revision"] == 2, fixed
    retried = request(base, "/api/runs/" + run["runId"] + "/steps/c1/retry", "POST")
    view = wait_status(base, retried["runId"], {"done"})
    assert view["id"] != run["runId"] and view["trigger"] == "retry", view
    assert view["steps"][0]["nodeId"] == "c1", view["steps"]
    assert len(request(base, "/api/drafts")) == drafts, "повтор не плодит черновики"
    assert [item["trigger"] for item in request(base, "/api/runs?scenario=" + retry["id"])] == ["retry", "manual"]

    assert request(base, "/api/scenarios/" + retry["id"] + "/schedule", "POST", {"enabled": True})["status"] == 400, "включение без расписания"
    assert request(base, "/api/scenarios/" + retry["id"] + "/schedule", "POST", {"schedule": "* *", "enabled": True})["status"] == 400, "не пять полей"
    scheduled = request(base, "/api/scenarios/" + retry["id"] + "/schedule", "POST", {"schedule": "*/15 9-18 * * 1-5", "enabled": True, "revision": 2})
    assert scheduled["enabled"] is True and scheduled["schedule"] == "*/15 9-18 * * 1-5", scheduled
    stale = request(base, "/api/scenarios/" + retry["id"] + "/schedule", "POST", {"schedule": "* * * * *", "enabled": False, "revision": 2})
    assert stale["status"] == 409, stale


def logic_graph(draft_id, cases, default_action="fail"):
    """Новые ноды: обработка текста, развилка по вариантам и завершение."""
    return {
        "nodes": [
            {"id": "s1", "type": "source", "title": "Источник", "config": {"from": "draft", "draftId": draft_id}},
            {"id": "x1", "type": "transform", "title": "Без HTML", "config": {"operation": "strip_html", "input": "<p>{{ text }}</p>"}},
            {"id": "w1", "type": "switch", "title": "Что за объект", "config": {"value": "{{ text }}", "mode": "contains", "cases": cases}},
            {"id": "x2", "type": "transform", "title": "Слова", "config": {"operation": "count", "unit": "words", "target": "var", "variable": "words"}},
            {"id": "e1", "type": "export", "title": "Файл", "config": {"format": "md", "filename": "{{ vars.words }} слова"}},
            {"id": "z1", "type": "stop", "title": "Не наш объект", "config": {"action": default_action, "message": "нет ветки для «{{ text }}»"}},
        ],
        "edges": [
            {"from": "s1", "to": "x1"}, {"from": "x1", "to": "w1"},
            {"from": "w1", "to": "x2", "port": "case2"}, {"from": "x2", "to": "e1"},
            {"from": "w1", "to": "z1", "port": "default"},
        ],
        "limits": {"steps": 10, "minutes": 2},
    }


def check_logic(base):
    """Развилка ведёт по нужной ветке, обработка текста пишет переменную, «Завершить» останавливает прогон."""
    draft = request(base, "/api/drafts", "POST", {"kind": "dzen", "title": "Логика", "body": {"content": "Дом учёных на набережной"}})
    bad = logic_graph(draft["id"], ["дворец", "дом"])
    bad["edges"].append({"from": "z1", "to": "e1"})
    assert request(base, "/api/scenarios/validate", "POST", {"graph": bad})["status"] == 400, "после «Завершить» цепочка не продолжается"
    scenario = request(base, "/api/scenarios", "POST", {"name": "Логика", "graph": logic_graph(draft["id"], ["дворец", "дом"])})
    run = request(base, "/api/scenarios/" + scenario["id"] + "/run", "POST", {"dryRun": False})
    view = wait_status(base, run["runId"], {"done", "error"})
    assert view["status"] == "done", view
    assert [step["nodeId"] for step in view["steps"]] == ["s1", "x1", "w1", "x2", "e1"], view["steps"]
    # Число слов посчитано нодой «Обработка текста» и попало в имя файла через {{ vars.words }}.
    assert [file["name"] for file in view["files"]] == ["5 слова.md"], view["files"]

    other = request(base, "/api/scenarios", "POST", {"name": "Логика: иначе", "graph": logic_graph(draft["id"], ["дворец", "музей"])})
    run = request(base, "/api/scenarios/" + other["id"] + "/run", "POST", {"dryRun": False})
    view = wait_status(base, run["runId"], {"done", "error"})
    assert view["status"] == "error" and (view["error"] or "").startswith("нет ветки для «") and "Дом учёных" in view["error"], view
    assert view["steps"][-1]["nodeId"] == "z1", view["steps"]

    finish = request(base, "/api/scenarios", "POST", {"name": "Логика: стоп", "graph": logic_graph(draft["id"], ["дворец", "музей"], "finish")})
    run = request(base, "/api/scenarios/" + finish["id"] + "/run", "POST", {"dryRun": False})
    assert wait_status(base, run["runId"], {"done", "error"})["status"] == "done"


def schedule_graph(draft_id):
    """Короткая цепочка без агента: расписание проверяем на быстрых шагах."""
    return {
        "nodes": [
            {"id": "s1", "type": "source", "title": "Источник", "config": {"from": "draft", "draftId": draft_id}},
            {"id": "t1", "type": "template", "title": "Шаблон", "config": {"target": "text", "template": "По расписанию: {{ text }}"}},
            {"id": "d1", "type": "draft", "title": "Черновик", "config": {"kind": "dzen", "title": "{{ meta.name }} — по расписанию", "body": {"content": "{{ text }}"}}},
        ],
        "edges": [{"from": "s1", "to": "t1"}, {"from": "t1", "to": "d1"}],
        "limits": {"steps": 6, "minutes": 2},
    }


def check_schedule(base):
    """Планировщик: ближайший запуск в ответе и реальный пуск по минутному cron."""
    draft = request(base, "/api/drafts", "POST", {"kind": "dzen", "title": "Расписанный материал", "body": {"content": "Летний сад"}})
    scenario = request(base, "/api/scenarios", "POST", {"name": "По расписанию", "graph": schedule_graph(draft["id"])})

    tz = ZoneInfo(os.environ.get("PROGULKI_TZ", "Europe/Moscow"))
    moment = (datetime.now(timezone.utc) + timedelta(minutes=1)).astimezone(tz).replace(second=0, microsecond=0)
    cron = f"{moment.minute} {moment.hour} {moment.day} {moment.month} *"
    saved = request(base, "/api/scenarios/" + scenario["id"] + "/schedule", "POST", {"schedule": cron, "enabled": True, "revision": 1})
    assert saved["enabled"] is True, saved

    # nextRun — это ровно та минута, которую мы заказали.
    assert saved["nextRun"], saved
    planned = datetime.fromisoformat(saved["nextRun"].replace("Z", "+00:00"))
    assert abs((planned - moment.astimezone(timezone.utc)).total_seconds()) <= 60, (saved["nextRun"], moment)

    view = request(base, "/api/scenarios/" + scenario["id"])
    assert view["nextRun"] == saved["nextRun"], view
    listed = next(row for row in request(base, "/api/scenarios") if row["id"] == scenario["id"])
    assert listed["nextRun"] == saved["nextRun"] and listed["enabled"] is True, listed

    # Ждём минуту: тик сокращён до секунды через PROGULKI_SCHEDULE_TICK.
    deadline = time.time() + 100
    fired = None
    while time.time() < deadline:
        runs = request(base, "/api/runs?scenario=" + scenario["id"])
        if runs and runs[0]["trigger"] == "schedule":
            fired = runs[0]
            break
        time.sleep(.5)
    assert fired, "планировщик не запустил сценарий: " + json.dumps(request(base, "/api/runs?scenario=" + scenario["id"]), ensure_ascii=False)
    done = wait_status(base, fired["id"], {"done", "error"}, timeout=60)
    assert done["status"] == "done", done
    assert [step["nodeId"] for step in done["steps"]] == ["s1", "t1", "d1"], done["steps"]

    # Выключенное расписание больше не запускает.
    current = request(base, "/api/scenarios/" + scenario["id"])
    off = request(base, "/api/scenarios/" + scenario["id"] + "/schedule", "POST", {"schedule": cron, "enabled": False, "revision": current["revision"]})
    assert off["enabled"] is False and off["nextRun"] is None, off


def main():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    with tempfile.TemporaryDirectory(prefix="progulki-scenarios-") as directory:
        env = {**os.environ, "PROGULKI_DATA": directory, "PROGULKI_BIND": f"127.0.0.1:{port}",
               "PROGULKI_CODEX_COMMAND": str(ROOT / "tests" / "acp-fixture.py"), "OPENAI_API_KEY": "test-sentinel",
               "PROGULKI_SCHEDULE_TICK": "1", "PROGULKI_TZ": "Europe/Moscow"}
        for key in ("PROGULKI_CMS_USER_FILE", "PROGULKI_CMS_PASSWORD_FILE", "PROGULKI_CMS_USER", "PROGULKI_CMS_PASSWORD", "PROGULKI_CMS_WRITE", "PROGULKI_PHOTO_FILE_TYPE", "PROGULKI_WEB"):
            env.pop(key, None)
        app = subprocess.Popen([str(ROOT / "target" / "debug" / "progulki")], cwd=ROOT, env=env)
        try:
            check(f"http://127.0.0.1:{port}")
            print("OK: сценарии, ветки, развилка, обработка текста, завершение, подтверждение, фото, файлы, повтор с шага, cron и планировщик")
        finally:
            app.terminate()
            app.wait(timeout=15)


if __name__ == "__main__":
    main()
