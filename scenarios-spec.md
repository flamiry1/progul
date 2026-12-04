# Сценарии — ТЗ v0.1

Актуальный формат импорта описан в [спецификации JSON-графа](scenario-graph-json.md). Ниже сохранено исходное ТЗ v0.1.

Пятая вкладка приложения: визуальный конструктор автоматизаций в духе n8n, но только для
внутренних задач «Прогулок» и только на своих узлах.

## Зафиксированные решения

| Вопрос | Решение |
|---|---|
| Где хранятся сценарии | Локально, в SQLite рядом с черновиками. Экспорт/импорт JSON вручную |
| Что может делать выход | Только черновики и файлы. Запись в CMS из сценария запрещена |
| Расписание | Cron внутри процесса, без отдельного сервиса |
| Название вкладки | «Сценарии» |
| Редактор | Canvas (React Flow / `@xyflow/react`) с первого этапа |

## Границы

Умеет:

- собирать цепочки из узлов: источник → шаблон → агент → условие → фото → черновик/экспорт;
- запускать вручную, с выбранного шага, в «сухом» режиме и по cron;
- останавливаться на подтверждении человека перед сохранением результата;
- показывать прогресс и историю прогонов по шагам.

Не умеет (сознательно):

- исполнять произвольный код и ходить по произвольным URL;
- писать в CMS, публиковать, загружать фото на сайт;
- ветвиться назад (циклы рёбрами запрещены; перебор списка — отдельный узел позже);
- работать с секретами внутри сценария (только env/секреты compose);
- запускать параллельные ветки (MVP — последовательно).

## Модель сценария

```json
{
  "id": "0b6c…",
  "name": "Тур → карточка",
  "revision": 3,
  "schedule": "0 9 * * 1-5",
  "enabled": false,
  "limits": { "steps": 40, "minutes": 30 },
  "nodes": [
    { "id": "src",  "type": "source",   "title": "Программа", "position": {"x": 80,  "y": 160},
      "config": { "from": "program", "kind": "tour", "id": 2748 } },
    { "id": "prompt","type": "template", "title": "Промпт",    "position": {"x": 360, "y": 160},
      "config": { "target": "instruction",
                  "template": "Перепиши программу тура «{{ meta.name }}» в фирменном стиле…" } },
    { "id": "ai",   "type": "agent",    "title": "Агент",     "position": {"x": 640, "y": 160},
      "config": { "agent": "codex", "taskKind": "program", "model": "draft-long" } },
    { "id": "out",  "type": "draft",    "title": "Черновик",  "position": {"x": 920, "y": 160},
      "config": { "kind": "tour", "title": "{{ meta.name }} — черновик",
                  "body": { "description": "{{ text }}", "seo.title": "{{ meta.name }}" } } }
  ],
  "edges": [
    { "from": "src",    "to": "prompt" },
    { "from": "prompt", "to": "ai" },
    { "from": "ai",     "to": "out" }
  ]
}
```

Правила:

- `id` узла — строка, уникальна в сценарии; `position` — для canvas, движок её игнорирует;
- ребро имеет необязательный порт выхода (`"port": "true" | "false"`) — для `condition`;
- граф валидируется: нет циклов, у каждого узла есть вход (кроме первого), все обязательные
  порты подключены, неизвестных типов нет, лимиты соблюдены (≤ 20 узлов);
- `revision` растёт при каждом сохранении; прогон помнит ревизию, по которой шёл.

## Конверт

Между узлами ходит один объект. Никаких произвольных структур.

```json
{
  "meta":   { "kind": "tour", "programId": 2748, "name": "Петербургские особняки", "keys": [] },
  "text":   "…",
  "html":   "…",
  "prompt": "…",
  "photos": [{ "id": 12, "url": "…", "title": "…", "license": "CC BY-SA 4.0" }],
  "files":  [{ "name": "tour.md", "path": "/var/lib/progulki/exports/…" }],
  "log":    ["агент: 4 200 знаков"]
}
```

Ограничения: конверт ≤ 5 МБ, `log` ≤ 200 строк, агентский `text` ≤ 1 МБ (уже есть
`OUTPUT_LIMIT`). HTML из агента проходит `ammonia` перед сохранением в черновик.

## Узлы

| `type` | Вход | Конфиг | Выход |
|---|---|---|---|
| `source` | — | `from`: `program` \| `draft` \| `file`; `kind`, `id` / `draftId`; `nameTemplate` | конверт с `meta`, `text`, `html` |
| `template` | конверт | `target`: `instruction` \| `text` \| `html` \| `title`; `template` | конверт с подставленным полем |
| `agent` | конверт | `agent`: `codex` \| `gemini`; `taskKind`: `dzen` \| `article` \| `program`; `model?` | `text`/`html` из ответа, `log` |
| `condition` | конверт | `field` (`text.length`, `photos.count`, `meta.kind`, `text.contains`), `op`, `value` | два порта: `true`, `false` |
| `photo` | конверт | `source`: `commons` \| `local`; `query` (шаблон), `limit` (≤ 12), `license?` | `photos[]` |
| `approval` | конверт | `message` (шаблон) | пауза прогона до решения человека |
| `draft` | конверт | `kind`: `excursion` \| `tour` \| `dzen` \| `article`; `title`, `body` (маппинг полей шаблонами) | `meta.draftId`, `meta.revision` |
| `export` | конверт | `format`: `md` \| `html` \| `docx`; `filename` (шаблон) | `files[]` |

Реестр отдаёт сервер: `GET /api/scenarios/nodes` → список типов с человекочитаемым описанием
конфига. Инспектор во фронте рисует форму по этому описанию, поэтому фронт и бэк не расходятся.

Узлы `agent` переиспользуют существующий ACP-контур (`AcpAgent` + `Agents::start`): тот же
изолированный `HOME`, те же таймауты `REQUEST_TIMEOUT` 45 с и `PROMPT_TIMEOUT` 10 мин.
Узел `draft` пишет через `Store::save`, поэтому черновик сразу виден в «Программах → Черновики»
и в «Материалах».

## SQLite

Дополнение к текущей схеме (те же `Connection`, `PRAGMA WAL`):

```sql
CREATE TABLE IF NOT EXISTS scenarios (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    graph TEXT NOT NULL,              -- JSON {nodes, edges, limits}
    schedule TEXT,                    -- cron, NULL = только вручную
    enabled INTEGER NOT NULL DEFAULT 0,
    revision INTEGER NOT NULL DEFAULT 1,
    updated TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS runs (
    id TEXT PRIMARY KEY,
    scenario_id TEXT NOT NULL REFERENCES scenarios(id) ON DELETE CASCADE,
    scenario_revision INTEGER NOT NULL,
    trigger TEXT NOT NULL,            -- manual | schedule | retry
    status TEXT NOT NULL,             -- queued | running | waiting | done | error | cancelled
    envelope TEXT,                    -- текущий конверт, чтобы возобновить прогон
    cursor TEXT,                      -- узел, на котором остановились
    error TEXT,
    started TEXT NOT NULL,
    finished TEXT
);

CREATE TABLE IF NOT EXISTS run_steps (
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    node_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    status TEXT NOT NULL,             -- running | done | error | skipped | waiting
    input TEXT, output TEXT, error TEXT,
    started TEXT NOT NULL,
    finished TEXT,
    PRIMARY KEY (run_id, node_id, seq)
);

CREATE TABLE IF NOT EXISTS approvals (
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    node_id TEXT NOT NULL,
    message TEXT NOT NULL,
    created TEXT NOT NULL,
    decided TEXT,
    decision TEXT,                    -- approve | reject
    PRIMARY KEY (run_id, node_id)
);

CREATE INDEX IF NOT EXISTS runs_scenario ON runs(scenario_id, started DESC);
CREATE INDEX IF NOT EXISTS run_steps_order ON run_steps(run_id, seq);
```

Ретенция: храним последние 200 прогонов на сценарий и их шаги; старые удаляем при старте
прогона. Экспорт файлов лежит в `/var/lib/progulki/exports/<runId>/`.

## HTTP API

| Метод | Путь | Назначение |
|---|---|---|
| GET | `/api/scenarios` | список сценариев (id, name, enabled, schedule, updated) |
| POST | `/api/scenarios` | создать (`name`, `graph`) |
| GET | `/api/scenarios/{id}` | сценарий целиком |
| PUT | `/api/scenarios/{id}` | сохранить (`name`, `graph`, `revision`) — 409 при устаревшей ревизии |
| DELETE | `/api/scenarios/{id}?revision=N` | удалить (без активных прогонов) |
| POST | `/api/scenarios/{id}/schedule` | включить/выключить и задать cron |
| GET | `/api/scenarios/nodes` | каталог типов узлов и их конфигов |
| POST | `/api/scenarios/validate` | проверить граф без сохранения |
| POST | `/api/scenarios/{id}/run` | запуск: `{ from?: nodeId, dryRun?: bool }` → `{ runId }` |
| GET | `/api/runs?scenario={id}&limit=` | история прогонов |
| GET | `/api/runs/{id}` | прогон + шаги + ожидающее подтверждение |
| GET | `/api/runs/{id}/events` | SSE: `step`, `status`, `waiting`, `done`, `error` |
| POST | `/api/runs/{id}/cancel` | остановить |
| POST | `/api/runs/{id}/steps/{node}/retry` | повторить с шага (новый прогон от этого узла) |
| POST | `/api/runs/{id}/approve` | `{ decision: "approve" \| "reject" }` |
| GET | `/api/runs/{id}/files/{name}` | скачать экспорт |

SSE повторяет формат ACP-событий: `data: {…}` на каждое изменение шага, поэтому фронт
переиспользует `await_state`-подход из `tests/smoke.py`.

## Движок

- Один активный прогон на сценарий; повторный запуск получает 409.
- Последовательное исполнение по графу: узел → следующий по ребру (у `condition` — по порту).
- Шаг пишется в `run_steps` **до** выполнения (`status=running`) и обновляется после — так
  видно, где упало, даже если процесс убили.
- Таймауты: шаг 60 с, агентский шаг 10 мин, весь прогон — `limits.minutes` (по умолчанию 30).
- Ретраи: только сетевые/агентские ошибки, 1 повтор с паузой 3 с; ошибки валидации не ретраятся.
- `approval` переводит прогон в `waiting`, конверт сохраняется; после `approve` движок
  продолжает с того же узла. `reject` → `cancelled`.
- «Сухой прогон»: `source`/`template`/`condition`/`photo` реально выполняются, `agent`
  возвращает заглушку `[dry-run] <instruction>`, `draft`/`export` не пишут.
- Возобновление после рестарта: на старте сервиса прогоны в `running` помечаются `error`
  («прерван рестартом»), `waiting` сохраняются и ждут решения.

## Cron

- 5 полей: `минута час день месяц день_недели`. Поддерживаем `*`, числа, списки `1,3`,
  диапазоны `1-5`, шаг `*/15`. Именованные месяцы/дни — нет.
- Часовой пояс из `PROGULKI_TZ` (по умолчанию `Europe/Moscow`), расчёт через `chrono` +
  `chrono-tz`; парсер свой (~100 строк) с юнит-тестами: без внешнего cron-крейта.
- Планировщик просыпается раз в 30 с, сравнивает минуту и запускает сценарий, если
  `enabled` и нет активного прогона. Пропущенные минуты (контейнер спал) **не** догоняются.
- Расписание видно в списке сценариев как «следующий запуск: пн 09:00».

## Фронт

```
web/src/Scenarios.tsx        список сценариев (как каталог программ) + кнопка «Новый»
web/src/ScenarioEditor.tsx   canvas + инспектор + панель прогона
web/src/scenarioNodes.tsx    карточки узлов React Flow и палитра
web/src/scenarioRun.ts       SSE-подписка и состояние прогона
```

Экран списка: название, расписание, последний прогон (статус, время), кнопки «Открыть»,
«Прогнать», «Выключить». Пустое состояние — «Сценариев пока нет».

Экран сценария: слева палитра узлов, в центре canvas с зумом и миникартой, справа инспектор
выбранного узла (поля из `/api/scenarios/nodes`), снизу панель прогона: список шагов со
статусами, стрим текста агента, кнопки «Прогнать», «Прогнать до узла», «Сухой прогон», «Стоп»,
«Утвердить/Отклонить» для `approval`.

Проверки на клиенте: неподключённые обязательные порты, цикл, пустой промпт, отсутствующий
агент — подсветка узла и баннер; сервер валидирует то же самое повторно.

Зависимость: `@xyflow/react` ^12. Новых серверных крейтов, кроме `chrono` и `chrono-tz`, нет.

## Безопасность

- Вкладка живёт за тем же `host_guard` и заголовком `X-Progulki-Request: 1`.
- Узлы — закрытый enum, никакого eval, shell и произвольных URL.
- Запись в CMS отсутствует как класс: `PROGULKI_CMS_WRITE` не используется узлами вовсе.
- Файлы экспорта — только внутри `/var/lib/progulki/exports`, имя санитизируется, отдача через
  контролируемый эндпоинт (не `ServeDir` по всему тому).
- Контейнер остаётся `read_only`, том — единственное место записи.

## Тесты

- Юнит: парсер cron (граничные случаи, шаг, списки), валидатор графа (цикл, висячий порт,
  лимит узлов), маппинг конверта в черновик.
- Интеграция: прогон «источник → шаблон → агент → черновик» на `tests/acp-fixture.py`
  (уже умеет отдавать детерминированный ответ) + проверка, что черновик появился в `/api/drafts`.
- Smoke: создать сценарий, прогнать, увидеть SSE-шаги, получить черновик, удалить сценарий.

## Этапы

1. **Каркас (≈2 дня)**: таблицы, реестр узлов `source`/`template`/`agent`/`draft`, Движок,
   API прогонов и SSE, вкладка «Сценарии» с canvas и панелью прогона. Проверка — цепочка
   «тур → текст → черновик» на фикстуре.
2. **Ветвление и история (≈2 дня)**: `condition`, `approval`, `photo`, `export`, повтор с шага,
   история прогонов, сухой прогон, импорт/экспорт JSON.
3. **Автоматика (≈1,5 дня)**: cron с UI, ретенция, уведомление о падении в интерфейсе,
   шаблоны сценариев («тур → карточка», «программа → статья + Дзен»).
