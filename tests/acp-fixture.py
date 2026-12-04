#!/usr/bin/env python3
"""Deterministic ACP v1 agent for the local integration smoke test."""
import json
import os
import sys

assert "OPENAI_API_KEY" not in os.environ
assert "PROGULKI_CMS_PASSWORD" not in os.environ
chosen = "draft-fast"

def options():
    return [{
        "type": "select", "id": "model", "category": "model", "name": "Модель",
        "currentValue": chosen, "options": [{
            "group": "local", "name": "Тестовые модели", "options": [
                {"value": "draft-fast", "name": "Быстрая"},
                {"value": "draft-long", "name": "Расширенная"},
            ],
        }],
    }]

def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}, ensure_ascii=False), flush=True)

for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {}, "authMethods": []}
    elif method == "session/new":
        result = {"sessionId": "test-session", "configOptions": options()}
    elif method == "session/set_config_option":
        chosen = request["params"]["value"]
        result = {"configOptions": options()}
    elif method == "session/prompt":
        for chunk in ("Ответ ", "локального агента"):
            send({
                "method": "session/update",
                "params": {"sessionId": "test-session", "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": chunk},
                }},
            })
        result = {"stopReason": "end_turn"}
    else:
        if "id" in request:
            send({"id": request["id"], "error": {"code": -32601, "message": "Unsupported"}})
        continue
    send({"id": request["id"], "result": result})
