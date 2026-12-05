//! MCP для Прогула.
//!
//! Встроенный сервер `progulki mcp` даёт агенту инструменты приложения только на чтение:
//! поиск программ и карточки админки, фото с Wikimedia Commons, черновики. Агент запускает
//! его отдельным процессом по stdio, а тот обращается к локальному API приложения. Поэтому
//! логин и пароль админки не попадают ни агенту, ни в MCP-вызовы.
//!
//! Внешние MCP-серверы задаются в «Подключениях» и передаются агенту в `session/new`
//! вместе со встроенным. Значения заголовков и переменных окружения считаются секретами:
//! в интерфейс возвращаются только их имена.

use crate::{
    error::{Error, Result},
    store::Store,
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

const SETTINGS_KEY: &str = "mcp.settings";
/// Адрес локального API приложения для встроенного сервера.
pub const LOCAL_API_ENV: &str = "PROGULKI_MCP_API";
pub const BUILTIN_NAME: &str = "progulki";
const MAX_SERVERS: usize = 12;
const MAX_PAIRS: usize = 16;
const RESULT_LIMIT: usize = 60_000;
const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const INSTRUCTIONS: &str = "Инструменты приложения «Прогулки» (excurspb.ru), только чтение. \
Программы и карточки админки доступны, когда админка подключена в приложении. \
Фото ищутся только на Wikimedia Commons. Изменения на сайте вносит человек в приложении.";

// ── Настройки ───────────────────────────────────────────────────────────────

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    /// Встроенные инструменты приложения.
    #[serde(default = "enabled")]
    pub builtin: bool,
    #[serde(default)]
    pub servers: Vec<Server>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { builtin: true, servers: Vec::new() }
    }
}

fn enabled() -> bool {
    true
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Server {
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// `http`, `sse` или `stdio`.
    pub transport: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub headers: Vec<Secret>,
    #[serde(default)]
    pub env: Vec<Secret>,
}

/// Пара «имя — значение». Без значения при сохранении остаётся прежнее.
#[derive(Clone, Serialize, Deserialize)]
pub struct Secret {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

pub fn settings(store: &Store) -> Settings {
    store
        .setting(SETTINGS_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Настройки для интерфейса: значения секретов не отдаём, только отметку, что они заданы.
pub fn public(settings: &Settings) -> Value {
    let pairs = |items: &[Secret]| {
        items
            .iter()
            .map(|item| json!({"name": item.name, "set": item.value.as_deref().is_some_and(|value| !value.is_empty())}))
            .collect::<Vec<_>>()
    };
    json!({
        "builtin": settings.builtin,
        "servers": settings.servers.iter().map(|server| json!({
            "id": server.id,
            "name": server.name,
            "transport": server.transport,
            "enabled": server.enabled,
            "url": server.url,
            "command": server.command,
            "args": server.args,
            "headers": pairs(&server.headers),
            "env": pairs(&server.env),
        })).collect::<Vec<_>>(),
        "tools": TOOLS.iter().map(|tool| json!({"name": tool.name, "title": tool.title})).collect::<Vec<_>>(),
    })
}

pub fn save(store: &Store, input: Settings) -> Result<Value> {
    let previous = settings(store);
    let settings = merge(&previous, input)?;
    store.put_setting(
        SETTINGS_KEY,
        &serde_json::to_string(&settings).map_err(Error::internal)?,
    )?;
    Ok(public(&settings))
}

/// Проверяет ввод и подставляет сохранённые значения секретов, которые не меняли.
fn merge(previous: &Settings, input: Settings) -> Result<Settings> {
    if input.servers.len() > MAX_SERVERS {
        return Err(Error::bad(format!("Можно подключить не больше {MAX_SERVERS} MCP-серверов")));
    }
    let mut names = std::collections::HashSet::new();
    let mut servers = Vec::new();
    for mut server in input.servers {
        server.name = server.name.trim().to_owned();
        if server.name.is_empty()
            || server.name.chars().count() > 40
            || !server.name.chars().all(|symbol| symbol.is_ascii_alphanumeric() || symbol == '-' || symbol == '_')
        {
            return Err(Error::bad("Имя MCP-сервера: латинские буквы, цифры, - и _, до 40 знаков"));
        }
        if server.name.eq_ignore_ascii_case(BUILTIN_NAME) {
            return Err(Error::bad("Имя progulki занято встроенными инструментами приложения"));
        }
        if !names.insert(server.name.to_ascii_lowercase()) {
            return Err(Error::bad(format!("MCP-сервер «{}» уже есть в списке", server.name)));
        }
        let old = previous.servers.iter().find(|old| !server.id.is_empty() && old.id == server.id);
        if server.id.is_empty() || old.is_none() {
            server.id = Uuid::new_v4().to_string();
        }
        match server.transport.as_str() {
            "http" | "sse" => {
                server.url = server.url.trim().to_owned();
                check_url(&server.url)?;
                server.command.clear();
                server.args.clear();
                server.env.clear();
            }
            "stdio" => {
                server.command = server.command.trim().to_owned();
                if server.command.is_empty() || server.command.len() > 300 {
                    return Err(Error::bad(format!("Укажите команду запуска для «{}»", server.name)));
                }
                server.args.retain(|arg| !arg.trim().is_empty());
                if server.args.len() > 32 || server.args.iter().any(|arg| arg.len() > 500) {
                    return Err(Error::bad("У команды слишком много или слишком длинные аргументы"));
                }
                server.url.clear();
                server.headers.clear();
            }
            _ => return Err(Error::bad("Тип MCP-сервера: HTTP, SSE или stdio")),
        }
        server.headers = secrets(server.headers, old.map(|old| old.headers.as_slice()), valid_header)?;
        server.env = secrets(server.env, old.map(|old| old.env.as_slice()), valid_env)?;
        servers.push(server);
    }
    Ok(Settings { builtin: input.builtin, servers })
}

fn check_url(url: &str) -> Result<()> {
    let parsed = Url::parse(url).map_err(|_| Error::bad("Адрес MCP-сервера указан неверно"))?;
    let local = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "host.docker.internal"));
    let fine = match parsed.scheme() {
        "https" => true,
        "http" => local,
        _ => false,
    };
    if !fine || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(Error::bad(
            "Адрес MCP-сервера должен начинаться с https:// (http:// — только для localhost), без логина и пароля в адресе",
        ));
    }
    Ok(())
}

fn valid_header(name: &str) -> bool {
    !name.is_empty() && name.len() <= 100 && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

fn valid_env(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|symbol| symbol.is_ascii_alphanumeric() || symbol == '_')
        && name.len() <= 100
}

fn secrets(items: Vec<Secret>, old: Option<&[Secret]>, valid: fn(&str) -> bool) -> Result<Vec<Secret>> {
    if items.len() > MAX_PAIRS {
        return Err(Error::bad(format!("Не больше {MAX_PAIRS} заголовков или переменных у одного сервера")));
    }
    items
        .into_iter()
        .filter(|item| !item.name.trim().is_empty())
        .map(|item| {
            let name = item.name.trim().to_owned();
            if !valid(&name) {
                return Err(Error::bad(format!("Имя «{name}» указано неверно")));
            }
            let value = match item.value {
                Some(value) => value,
                None => old
                    .and_then(|old| old.iter().find(|saved| saved.name == name))
                    .and_then(|saved| saved.value.clone())
                    .ok_or_else(|| Error::bad(format!("Укажите значение для «{name}»")))?,
            };
            if value.len() > 4096 || value.contains(['\r', '\n']) {
                return Err(Error::bad(format!("Значение «{name}» слишком длинное или многострочное")));
            }
            Ok(Secret { name, value: Some(value) })
        })
        .collect()
}

// ── Серверы для сессии агента ───────────────────────────────────────────────

/// Что агент умеет подключать, кроме stdio: берётся из ответа `initialize`.
#[derive(Clone, Copy, Default)]
pub struct Capabilities {
    pub http: bool,
    pub sse: bool,
}

impl Capabilities {
    pub fn from_initialize(response: &Value) -> Self {
        let caps = &response["agentCapabilities"]["mcpCapabilities"];
        Self { http: caps["http"] == true, sse: caps["sse"] == true }
    }
}

/// MCP-серверы для `session/new` в формате ACP. Встроенный сервер идёт первым.
pub fn session_servers(settings: &Settings, local_api: Option<&str>) -> Vec<(String, Value)> {
    let mut servers = Vec::new();
    if settings.builtin
        && let Some(api) = local_api
        && let Ok(exe) = std::env::current_exe()
    {
        servers.push(("stdio".into(), json!({
            "name": BUILTIN_NAME,
            "command": exe,
            "args": ["mcp"],
            "env": [{"name": LOCAL_API_ENV, "value": api}],
        })));
    }
    for server in settings.servers.iter().filter(|server| server.enabled) {
        let pairs = |items: &[Secret]| {
            items
                .iter()
                .map(|item| json!({"name": item.name, "value": item.value.clone().unwrap_or_default()}))
                .collect::<Vec<_>>()
        };
        let value = if server.transport == "stdio" {
            json!({"name": server.name, "command": server.command, "args": server.args, "env": pairs(&server.env)})
        } else {
            json!({"type": server.transport, "name": server.name, "url": server.url, "headers": pairs(&server.headers)})
        };
        servers.push((server.transport.clone(), value));
    }
    servers
}

/// Оставляет серверы, которые агент умеет подключать.
pub fn supported(servers: Vec<(String, Value)>, capabilities: Capabilities) -> (Vec<Value>, Vec<String>) {
    let mut kept = Vec::new();
    let mut skipped = Vec::new();
    for (transport, server) in servers {
        let fits = match transport.as_str() {
            "stdio" => true,
            "http" => capabilities.http,
            "sse" => capabilities.sse,
            _ => false,
        };
        if fits {
            kept.push(server);
        } else {
            skipped.push(server["name"].as_str().unwrap_or_default().to_owned());
        }
    }
    (kept, skipped)
}

// ── Встроенный stdio-сервер ─────────────────────────────────────────────────

struct Tool {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    schema: fn() -> Value,
    open_world: bool,
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "find_programs",
        title: "Поиск программ",
        description: "Ищет экскурсии и туры в админке excurspb.ru по части названия. Возвращает ID, тип, название и признак публикации.",
        schema: || json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Часть названия, от 2 знаков"},
                "kind": {"type": "string", "enum": ["all", "excursion", "tour"], "default": "all"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 20}
            },
            "required": ["query"],
            "additionalProperties": false
        }),
        open_world: false,
    },
    Tool {
        name: "get_program",
        title: "Карточка программы",
        description: "Читает карточку экскурсии или тура из админки: описание, цена от, SEO, программа по дням и ссылка на сайте.",
        schema: || json!({
            "type": "object",
            "properties": {
                "kind": {"type": "string", "enum": ["excursion", "tour"]},
                "id": {"type": "integer", "minimum": 1}
            },
            "required": ["kind", "id"],
            "additionalProperties": false
        }),
        open_world: false,
    },
    Tool {
        name: "search_photos",
        title: "Фото с Wikimedia Commons",
        description: "Ищет фотографии на Wikimedia Commons. Других фотобанков «Прогулки» не используют.",
        schema: || json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Что должно быть в кадре"},
                "platform": {"type": "string", "enum": ["site", "dzen"], "default": "site"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 12, "default": 8}
            },
            "required": ["query"],
            "additionalProperties": false
        }),
        open_world: true,
    },
    Tool {
        name: "list_drafts",
        title: "Черновики",
        description: "Список черновиков приложения: ID, тип, название и время изменения.",
        schema: || json!({"type": "object", "properties": {}, "additionalProperties": false}),
        open_world: false,
    },
    Tool {
        name: "get_draft",
        title: "Черновик",
        description: "Читает черновик приложения целиком по ID из list_drafts.",
        schema: || json!({
            "type": "object",
            "properties": {"id": {"type": "string"}},
            "required": ["id"],
            "additionalProperties": false
        }),
        open_world: false,
    },
];

fn tool_list() -> Value {
    Value::Array(
        TOOLS
            .iter()
            .map(|tool| json!({
                "name": tool.name,
                "title": tool.title,
                "description": tool.description,
                "inputSchema": (tool.schema)(),
                "annotations": {"title": tool.title, "readOnlyHint": true, "openWorldHint": tool.open_world}
            }))
            .collect(),
    )
}

struct LocalApi {
    http: reqwest::Client,
    base: String,
}

/// Запуск встроенного MCP-сервера: `progulki mcp`. Сообщения JSON-RPC идут построчно по stdio.
pub async fn serve_stdio() -> Result<()> {
    let base = std::env::var(LOCAL_API_ENV)
        .map_err(|_| Error::bad(format!("Не задан {LOCAL_API_ENV}: встроенный MCP запускает Прогул")))?;
    let api = LocalApi {
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()
            .map_err(Error::internal)?,
        base: base.trim_end_matches('/').to_owned(),
    };
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut out = tokio::io::stdout();
    while let Some(line) = lines.next_line().await.map_err(Error::internal)? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(message) => api.handle(message).await,
            Err(_) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}})),
        };
        if let Some(reply) = reply {
            let mut text = reply.to_string();
            text.push('\n');
            out.write_all(text.as_bytes()).await.map_err(Error::internal)?;
            out.flush().await.map_err(Error::internal)?;
        }
    }
    Ok(())
}

impl LocalApi {
    async fn handle(&self, message: Value) -> Option<Value> {
        let method = message["method"].as_str()?;
        // Уведомления (без id) ответа не требуют.
        let id = message.get("id")?.clone();
        let result = match method {
            "initialize" => {
                let requested = message["params"]["protocolVersion"].as_str().unwrap_or_default();
                let version = PROTOCOL_VERSIONS.iter().find(|version| **version == requested).unwrap_or(&PROTOCOL_VERSIONS[0]);
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": BUILTIN_NAME, "title": "Прогулки", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tool_list()})),
            "tools/call" => self.call(&message["params"]).await,
            _ => Err((-32601, "Method not found".to_owned())),
        };
        Some(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, text)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}}),
        })
    }

    async fn call(&self, params: &Value) -> std::result::Result<Value, (i64, String)> {
        let name = params["name"].as_str().unwrap_or_default();
        let empty = Value::Object(Map::new());
        let args = params.get("arguments").filter(|args| args.is_object()).unwrap_or(&empty);
        let outcome = match name {
            "find_programs" => self.find_programs(args).await,
            "get_program" => self.get_program(args).await,
            "search_photos" => self.search_photos(args).await,
            "list_drafts" => self.list_drafts().await,
            "get_draft" => self.get_draft(args).await,
            _ => return Err((-32602, format!("Unknown tool: {name}"))),
        };
        Ok(match outcome {
            Ok(value) => tool_result(&value, false),
            Err(error) => tool_result(&json!(error.1), true),
        })
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        let response = self
            .http
            .get(format!("{}{path}", self.base))
            .query(query)
            .header("X-Progulki-Request", "1")
            .send()
            .await
            .map_err(|_| Error::upstream("Приложение «Прогулки» не отвечает. Проверьте, что оно запущено"))?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(Error::upstream(
                body["error"].as_str().unwrap_or("Приложение не выполнило запрос").to_owned(),
            ));
        }
        Ok(body)
    }

    async fn find_programs(&self, args: &Value) -> Result<Value> {
        let query = normalize(args["query"].as_str().unwrap_or_default());
        if query.chars().count() < 2 {
            return Err(Error::bad("Укажите в query хотя бы 2 знака названия"));
        }
        let kinds: &[&str] = match args["kind"].as_str().unwrap_or("all") {
            "excursion" => &["excursion"],
            "tour" => &["tour"],
            "all" => &["excursion", "tour"],
            _ => return Err(Error::bad("kind: all, excursion или tour")),
        };
        let limit = args["limit"].as_u64().unwrap_or(20).clamp(1, 50) as usize;
        let mut found = Vec::new();
        let mut total = 0;
        for kind in kinds {
            let rows = self.get(&format!("/cms/programs/{kind}"), &[]).await?;
            for row in rows.as_array().into_iter().flatten() {
                let name = row["name"].as_str().unwrap_or_default();
                if normalize(name).contains(&query) {
                    total += 1;
                    if found.len() < limit {
                        found.push(json!({"kind": kind, "id": row["id"], "name": name, "isActive": row["isActive"]}));
                    }
                }
            }
        }
        Ok(json!({"total": total, "programs": found}))
    }

    async fn get_program(&self, args: &Value) -> Result<Value> {
        let kind = args["kind"].as_str().filter(|kind| ["excursion", "tour"].contains(kind))
            .ok_or_else(|| Error::bad("kind: excursion или tour"))?;
        let id = args["id"].as_u64().filter(|id| *id > 0).ok_or_else(|| Error::bad("Укажите id программы"))?;
        let data = self.get(&format!("/cms/programs/{kind}/{id}"), &[]).await?;
        let mut entity = data.get("entity").cloned().unwrap_or(data.clone());
        compact(&mut entity);
        Ok(json!({"kind": kind, "id": id, "siteUrl": data.get("siteUrl"), "entity": entity}))
    }

    async fn search_photos(&self, args: &Value) -> Result<Value> {
        let query = args["query"].as_str().map(str::trim).filter(|query| !query.is_empty())
            .ok_or_else(|| Error::bad("Укажите в query, что должно быть в кадре"))?;
        let platform = match args["platform"].as_str().unwrap_or("site") {
            platform @ ("site" | "dzen") => platform,
            _ => return Err(Error::bad("platform: site или dzen")),
        };
        let limit = args["limit"].as_u64().unwrap_or(8).clamp(1, 12) as usize;
        let photos = self
            .get("/photos/search", &[("q", query.to_owned()), ("platform", platform.to_owned()), ("source", "commons".to_owned())])
            .await?;
        let photos: Vec<_> = photos.as_array().into_iter().flatten().take(limit).cloned().collect();
        Ok(json!({"source": "Wikimedia Commons", "photos": photos}))
    }

    async fn list_drafts(&self) -> Result<Value> {
        let drafts = self.get("/drafts", &[]).await?;
        Ok(Value::Array(
            drafts
                .as_array()
                .into_iter()
                .flatten()
                .map(|draft| json!({"id": draft["id"], "kind": draft["kind"], "title": draft["title"], "updated": draft["updated"]}))
                .collect(),
        ))
    }

    async fn get_draft(&self, args: &Value) -> Result<Value> {
        let id = args["id"].as_str().filter(|id| !id.is_empty() && id.chars().all(|symbol| symbol.is_ascii_alphanumeric() || symbol == '-'))
            .ok_or_else(|| Error::bad("Укажите id черновика из list_drafts"))?;
        self.get(&format!("/drafts/{id}"), &[]).await
    }
}

/// Убирает пустые поля карточки: агенту нужен смысл, а не сотни null.
fn compact(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, item| {
                compact(item);
                !matches!(item, Value::Null)
                    && !matches!(item, Value::Array(items) if items.is_empty())
                    && !matches!(item, Value::Object(fields) if fields.is_empty())
                    && !matches!(item, Value::String(text) if text.is_empty())
            });
        }
        Value::Array(items) => items.iter_mut().for_each(compact),
        _ => {}
    }
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase().replace('ё', "е")
}

fn tool_result(value: &Value, error: bool) -> Value {
    let mut text = match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    if text.len() > RESULT_LIMIT {
        text.truncate(text.floor_char_boundary(RESULT_LIMIT));
        text.push_str("\n…ответ сокращён");
    }
    json!({"content": [{"type": "text", "text": text}], "isError": error})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, transport: &str) -> Server {
        Server {
            id: String::new(),
            name: name.into(),
            transport: transport.into(),
            enabled: true,
            url: "https://mcp.example.com/mcp".into(),
            command: "npx".into(),
            args: vec!["-y".into(), "tool".into()],
            headers: vec![Secret { name: "Authorization".into(), value: Some("Bearer one".into()) }],
            env: vec![Secret { name: "TOKEN".into(), value: Some("two".into()) }],
        }
    }

    #[test]
    fn keeps_saved_secrets_and_hides_them_from_the_interface() {
        let saved = merge(&Settings::default(), Settings { builtin: true, servers: vec![server("seranking", "http")] }).unwrap();
        let id = saved.servers[0].id.clone();
        assert!(!id.is_empty());
        let view = public(&saved).to_string();
        assert!(!view.contains("Bearer one") && view.contains("\"set\":true"));
        // Интерфейс присылает заголовок без значения: остаётся сохранённое.
        let mut edit = server("seranking", "http");
        edit.id = id.clone();
        edit.headers = vec![Secret { name: "Authorization".into(), value: None }];
        let merged = merge(&saved, Settings { builtin: false, servers: vec![edit] }).unwrap();
        assert_eq!(merged.servers[0].id, id);
        assert_eq!(merged.servers[0].headers[0].value.as_deref(), Some("Bearer one"));
        assert!(merged.servers[0].env.is_empty(), "у HTTP-сервера нет переменных окружения");
        assert!(!merged.builtin);
    }

    #[test]
    fn rejects_unsafe_or_ambiguous_servers() {
        let empty = Settings::default();
        let check = |server: Server| merge(&empty, Settings { builtin: true, servers: vec![server] });
        let mut plain = server("remote", "http");
        plain.url = "http://example.com/mcp".into();
        assert!(check(plain).is_err());
        let mut local = server("local", "http");
        local.url = "http://127.0.0.1:9000/mcp".into();
        assert!(check(local).is_ok());
        assert!(check(server("progulki", "stdio")).is_err());
        assert!(check(server("bad name", "stdio")).is_err());
        assert!(check(server("ok", "ftp")).is_err());
        let mut secret = server("new", "stdio");
        secret.env = vec![Secret { name: "TOKEN".into(), value: None }];
        assert!(check(secret).is_err(), "у нового сервера значение обязательно");
        assert!(merge(&empty, Settings { builtin: true, servers: vec![server("a", "stdio"), server("A", "http")] }).is_err());
    }

    #[test]
    fn passes_only_transports_the_agent_supports() {
        let settings = merge(&Settings::default(), Settings {
            builtin: true,
            servers: vec![server("web", "http"), server("feed", "sse"), server("cli", "stdio")],
        }).unwrap();
        let servers = session_servers(&settings, Some("http://127.0.0.1:4310/api"));
        assert_eq!(servers[0].1["name"], BUILTIN_NAME);
        assert_eq!(servers[0].1["env"][0]["value"], "http://127.0.0.1:4310/api");
        let (kept, skipped) = supported(servers.clone(), Capabilities::default());
        assert_eq!(kept.len(), 2);
        assert_eq!(skipped, vec!["web", "feed"]);
        let (kept, _) = supported(servers, Capabilities { http: true, sse: false });
        assert_eq!(kept.len(), 3);
        for server in &kept {
            serde_json::from_value::<agent_client_protocol::v1::schema::McpServer>(server.clone()).unwrap();
        }
    }

    #[tokio::test]
    async fn answers_mcp_handshake_and_lists_read_only_tools() {
        let api = LocalApi { http: reqwest::Client::new(), base: "http://127.0.0.1:9".into() };
        let init = api.handle(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}})).await.unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(api.handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await.is_none());
        let tools = api.handle(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await.unwrap();
        let tools = tools["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), TOOLS.len());
        assert!(tools.iter().all(|tool| tool["annotations"]["readOnlyHint"] == true));
        let unknown = api.handle(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"write_card"}})).await.unwrap();
        assert_eq!(unknown["error"]["code"], -32602);
        let short = api.handle(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"find_programs","arguments":{"query":"а"}}})).await.unwrap();
        assert_eq!(short["result"]["isError"], true);
    }
}
