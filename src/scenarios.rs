//! Сценарии: визуальные цепочки узлов и их прогоны.
//!
//! Сценарий — это граф из узлов `source → template → agent → export`. Движок исполняет
//! узлы последовательно, перенося между ними конверт (`Envelope`), и пишет каждый шаг
//! в SQLite до его выполнения, чтобы прогон читался даже после падения процесса.
//! У узлов записи подтверждение привязано к снимку карточки и набору правок.

use crate::{
    agents::Agents,
    cms::{Cms, Confirm, Update},
    cron::{self, Schedule},
    error::{Error, Result},
    materials,
    store::Store,
};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, oneshot, watch},
    task::JoinHandle,
    time::Instant,
};
use uuid::Uuid;

const ENVELOPE_LIMIT: usize = 5 * 1024 * 1024;
const TEXT_LIMIT: usize = 1_000_000;
const LOG_LIMIT: usize = 200;
const STEP_TIMEOUT: Duration = Duration::from_secs(60);
const CMS_STEP_TIMEOUT: Duration = Duration::from_secs(180);
const AGENT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DEFAULT_PROGRAM_CONCURRENCY: usize = 4;
const MAX_PROGRAM_CONCURRENCY: usize = 8;
const PROGRAM_EACH_TITLE: &str = "Перебор программ";
const PAUSED_PREFETCH_TTL: Duration = Duration::from_secs(60);
const MAX_NODES: usize = 20;
const KEEP_RUNS: i64 = 200;
const STORE_PREVIEW: usize = 20_000;
/// Шаги храним только у последних прогонов сценария: по ним видно, как шёл последний запуск.
const KEEP_STEP_RUNS: i64 = 10;
/// Сколько знаков текста шага пишем в историю.
const STEP_PREVIEW: usize = 2_000;
/// Потолок на всю запись шага: история прогона не должна весить мегабайты.
const STEP_INPUT_LIMIT: usize = 32 * 1024;
/// Шаги давно законченных прогонов удаляем, даже если сценарий больше не запускают.
const STEP_DAYS: i64 = 7;
const MAX_PHOTOS: usize = 12;
/// Планировщик просыпается раз в полминуты: минута не проскочит, а пропущенное не догоняем.
const SCHEDULE_TICK: Duration = Duration::from_secs(30);
const KINDS: &[&str] = &[
    "source",
    "program_each",
    "program_data",
    "program_write",
    "template",
    "variables",
    "agent",
    "condition",
    "approval",
    "photo",
    "draft",
    "export",
];

/// Конверт — то, что узлы передают друг другу.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Envelope {
    pub meta: Value,
    pub text: String,
    pub html: String,
    pub prompt: String,
    pub vars: HashMap<String, String>,
    pub photos: Vec<Value>,
    pub files: Vec<Value>,
    pub log: Vec<String>,
    #[serde(skip)]
    step_logs: Vec<String>,
    #[serde(deserialize_with = "read_outputs")]
    outputs: NodeOutputs,
    program: Value,
    program_details: Value,
    condition_result: Value,
    batch: Option<Box<ProgramBatch>>,
    write: Option<ProgramWrite>,
}

/// Steps often carry forward the same text, HTML, and metadata. Keep a single
/// copy of each value while keeping the full snapshot addressable by node ID.
#[derive(Clone, Default, Deserialize, Serialize)]
struct NodeOutputs {
    nodes: BTreeMap<String, BTreeMap<String, usize>>,
    values: Vec<Option<OutputValue>>,
}

// A JSON null is a valid field value. Wrap it so it can also survive a checkpoint.
#[derive(Clone, Deserialize, Serialize)]
struct OutputValue {
    value: Value,
}

impl NodeOutputs {
    fn insert(&mut self, id: &str, output: Map<String, Value>) {
        let fields = output
            .into_iter()
            .map(|(key, value)| {
                let existing = self
                    .values
                    .iter()
                    .position(|saved| saved.as_ref().is_some_and(|saved| saved.value == value));
                let index = if let Some(index) = existing {
                    index
                } else if let Some(index) = self.values.iter().position(Option::is_none) {
                    self.values[index] = Some(OutputValue { value });
                    index
                } else {
                    self.values.push(Some(OutputValue { value }));
                    self.values.len() - 1
                };
                (key, index)
            })
            .collect();
        self.nodes.insert(id.to_owned(), fields);
        self.discard_unused();
    }

    fn discard_unused(&mut self) {
        let used: HashSet<_> = self
            .nodes
            .values()
            .flat_map(|fields| fields.values().copied())
            .collect();
        for (index, value) in self.values.iter_mut().enumerate() {
            if !used.contains(&index) {
                *value = None;
            }
        }
        while self.values.last().is_some_and(Option::is_none) {
            self.values.pop();
        }
    }

    fn expand(&self, copy: impl Fn(&Value) -> Value) -> Value {
        Value::Object(
            self.nodes
                .iter()
                .map(|(id, fields)| {
                    let output = fields
                        .iter()
                        .filter_map(|(key, index)| {
                            let value = self.values.get(*index)?.as_ref()?;
                            Some((key.clone(), copy(&value.value)))
                        })
                        .collect();
                    (id.clone(), Value::Object(output))
                })
                .collect(),
        )
    }
}

fn read_outputs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<NodeOutputs, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Compact(NodeOutputs),
        Legacy(BTreeMap<String, Map<String, Value>>),
    }
    match Saved::deserialize(deserializer)? {
        Saved::Compact(outputs) => Ok(outputs),
        Saved::Legacy(nodes) => {
            let mut outputs = NodeOutputs::default();
            for (id, fields) in nodes {
                outputs.insert(&id, fields);
            }
            Ok(outputs)
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct ProgramRef {
    kind: String,
    id: u64,
}

type ProgramCatalog = Vec<(String, ProgramRef)>;

#[derive(Clone, Deserialize, Serialize)]
struct ProgramBatch {
    node: String,
    pending: VecDeque<ProgramRef>,
    seed: Envelope,
}

#[derive(Clone, Copy)]
struct ProgramDataScope {
    photos: bool,
    sections: bool,
}

impl ProgramDataScope {
    fn from_node(node: &Node) -> Self {
        Self {
            photos: node.config["scope"] != "sections",
            sections: node.config["scope"] != "photos",
        }
    }

    async fn read(self, cms: &Cms, kind: &str, program: &Value) -> Result<Map<String, Value>> {
        cms.scenario_program_details(kind, program, self.photos, self.sections)
            .await
    }
}

struct PrefetchedProgram {
    card: oneshot::Receiver<Result<Value>>,
    details: Option<oneshot::Receiver<Result<Map<String, Value>>>>,
    task: JoinHandle<()>,
}

impl PrefetchedProgram {
    fn start(cms: Arc<Cms>, program: ProgramRef, scope: Option<ProgramDataScope>, site_url: bool) -> Self {
        let (send_card, card) = oneshot::channel();
        let (send_details, details) = oneshot::channel();
        let task = tokio::spawn(async move {
            let card = cms.scenario_program(&program.kind, program.id, site_url).await;
            let entity = scope
                .and_then(|_| card.as_ref().ok())
                .map(|card| card["entity"].clone());
            if send_card.send(card).is_ok()
                && let (Some(scope), Some(entity)) = (scope, entity)
            {
                let result = scope.read(&cms, &program.kind, &entity).await;
                let _ = send_details.send(result);
            }
        });
        Self {
            card,
            details: scope.map(|_| details),
            task,
        }
    }
}

impl Drop for PrefetchedProgram {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Read ahead while applying results through the normal, ordered scenario steps.
struct ProgramPrefetch {
    concurrency: usize,
    scope: Option<ProgramDataScope>,
    catalog: Option<ProgramCatalog>,
    site_url: bool,
    queued: VecDeque<PrefetchedProgram>,
    current: Option<PrefetchedProgram>,
}

impl ProgramPrefetch {
    fn new(plan: &Plan) -> Self {
        let mut concurrency = 1;
        let mut scope = None;
        if let Some(node) = plan.order.iter().find(|node| node.kind == "program_each")
            && let Some(next) = plan.next(&node.id, None)
        {
            concurrency = program_concurrency(&node.config).unwrap_or(DEFAULT_PROGRAM_CONCURRENCY);
            scope = (next.kind == "program_data").then(|| ProgramDataScope::from_node(next));
        }
        Self {
            concurrency,
            scope,
            catalog: None,
            site_url: plan.order.iter().any(|node| uses_site_url(&node.config)),
            queued: VecDeque::new(),
            current: None,
        }
    }

    async fn card(
        &mut self,
        cms: &Arc<Cms>,
        target: &ProgramRef,
        pending: &VecDeque<ProgramRef>,
    ) -> Result<Value> {
        self.current = None;
        if self.concurrency == 1 {
            return cms.scenario_program(&target.kind, target.id, self.site_url).await;
        }
        let queued = self.queued.len();
        // The queue is the already scheduled prefix of the remaining programs.
        for program in std::iter::once(target)
            .chain(pending)
            .skip(queued)
            .take(self.concurrency - queued)
        {
            self.queued
                .push_back(PrefetchedProgram::start(cms.clone(), program.clone(), self.scope, self.site_url));
        }
        let mut job = self.queued.pop_front()
            .ok_or_else(|| Error::internal("Очередь карточек пуста"))?;
        let data = (&mut job.card).await.map_err(Error::internal)??;
        self.current = Some(job);
        Ok(data)
    }

    async fn details(&mut self) -> Option<Result<Map<String, Value>>> {
        let mut job = self.current.take()?;
        Some(match job.details.take()?.await {
            Ok(result) => result,
            Err(error) => Err(Error::internal(error)),
        })
    }
}

struct PausedProgramPrefetch {
    expires: Instant,
    prefetch: ProgramPrefetch,
}

#[derive(Clone, Deserialize, Serialize)]
struct ProgramWrite {
    node: String,
    target: ProgramRef,
    base: serde_json::Map<String, Value>,
    changes: Option<serde_json::Map<String, Value>>,
    approved: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Node {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub config: Value,
    /// Координаты на холсте. Хранятся как есть, движок их не читает.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<Value>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
    /// Порт выхода узла `condition`: `true` или `false`. У остальных узлов пусто.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Limits {
    #[serde(default = "default_steps")]
    pub steps: usize,
    #[serde(default = "default_minutes")]
    pub minutes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            steps: default_steps(),
            minutes: default_minutes(),
        }
    }
}

fn default_steps() -> usize {
    40
}

fn default_minutes() -> u64 {
    30
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Graph {
    #[serde(default)]
    pub nodes: Vec<Node>,
    #[serde(default)]
    pub edges: Vec<Edge>,
    #[serde(default)]
    pub limits: Limits,
}

/// Проверенная цепочка: узлы в порядке обхода, связи с портами и лимиты прогона.
pub struct Plan {
    /// Узлы в порядке обхода — для показа шагов и проверок.
    pub order: Vec<Node>,
    /// Связи как есть, вместе с портами `condition`.
    pub edges: Vec<Edge>,
    pub limits: Limits,
}

impl Plan {
    pub fn start(&self) -> &Node {
        &self.order[0]
    }

    pub fn node(&self, id: &str) -> Option<&Node> {
        self.order.iter().find(|node| node.id == id)
    }

    /// Следующий узел: у `condition` — по порту, у остальных — единственная связь.
    pub fn next(&self, id: &str, port: Option<&str>) -> Option<&Node> {
        self.edges
            .iter()
            .find(|edge| edge.from == id && edge.port.as_deref() == port)
            .and_then(|edge| self.node(&edge.to))
    }

    pub fn next_id(&self, id: &str, port: Option<&str>) -> Option<String> {
        self.next(id, port).map(|node| node.id.clone())
    }
}

fn uses_site_url(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.values().any(uses_site_url),
        Value::Array(items) => items.iter().any(uses_site_url),
        Value::String(template) => {
            let mut rest = template.as_str();
            while let Some((_, after)) = rest.split_once("{{") {
                let Some((path, tail)) = after.split_once("}}") else { break };
                let mut parts = path.trim().split('.').filter(|part| !part.is_empty());
                let reads_meta = |key| matches!(key, None | Some("siteUrl"));
                let needs_url = match parts.next() {
                    None => true, // An empty path renders the entire envelope.
                    Some("meta") => reads_meta(parts.next()),
                    Some("outputs") => match (parts.next(), parts.next()) {
                        (_, None) => true, // All outputs, or the entire output of one node.
                        (_, Some("meta")) => reads_meta(parts.next()),
                        _ => false,
                    },
                    _ => false,
                };
                if needs_url {
                    return true;
                }
                rest = tail;
            }
            false
        }
        _ => false,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScenarioInput {
    pub name: String,
    pub graph: Value,
    #[serde(default)]
    pub revision: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RunOptions {
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleInput {
    #[serde(default)]
    pub schedule: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub revision: Option<i64>,
}

#[derive(Clone)]
struct Ctx {
    store: Arc<Store>,
    agents: Arc<Agents>,
    cms: Arc<Cms>,
    data: PathBuf,
}

#[derive(Clone)]
struct Handle {
    state: watch::Sender<Value>,
    cancel: Arc<AtomicBool>,
    prefetch: Arc<Mutex<Option<PausedProgramPrefetch>>>,
}

impl Handle {
    fn discard_prefetch(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Ok(mut prefetch) = self.prefetch.try_lock() {
            prefetch.take();
        }
    }
}

pub struct Scenarios {
    ctx: Ctx,
    runs: Mutex<HashMap<String, Handle>>,
}

impl Scenarios {
    pub fn new(store: Arc<Store>, agents: Arc<Agents>, cms: Arc<Cms>, data: PathBuf) -> Self {
        Self {
            ctx: Ctx {
                store,
                agents,
                cms,
                data,
            },
            runs: Mutex::new(HashMap::new()),
        }
    }

    /// Прогоны, прерванные остановкой процесса, помечаются ошибкой.
    pub fn recover(&self) -> Result<()> {
        {
            self.ctx.store.connection()?.execute(
                "UPDATE runs SET status='error', error='Прогон прерван рестартом',
                 finished=strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE status IN ('queued','running')",
                [],
            )?;
        }
        // Стартовая уборка: подчищаем шаги, накопленные прошлыми версиями.
        self.prune_history();
        Ok(())
    }

    /// Убираем шаги старых прогонов по всем сценариям сразу.
    fn prune_history(&self) {
        let ids: Vec<String> = self
            .ctx
            .store
            .connection()
            .ok()
            .and_then(|connection| {
                let mut statement =
                    connection.prepare("SELECT id FROM scenarios").ok()?;
                let rows = statement
                    .query_map([], |row| row.get::<_, String>(0))
                    .ok()?;
                rows.collect::<rusqlite::Result<Vec<_>>>().ok()
            })
            .unwrap_or_default();
        for id in ids {
            prune_steps(&self.ctx, Some(&id));
        }
        prune_steps(&self.ctx, None);
    }

    // ── Сценарии ────────────────────────────────────────────────────────────

    pub fn list(&self) -> Result<Vec<Value>> {
        let tz = cron::timezone().ok();
        let connection = self.ctx.store.connection()?;
        let mut statement = connection.prepare(
            "SELECT id,name,schedule,enabled,revision,updated,graph,
                    (SELECT status FROM runs WHERE scenario_id=scenarios.id ORDER BY started DESC LIMIT 1),
                    (SELECT started FROM runs WHERE scenario_id=scenarios.id ORDER BY started DESC LIMIT 1),
                    (SELECT error FROM runs WHERE scenario_id=scenarios.id ORDER BY started DESC LIMIT 1)
             FROM scenarios ORDER BY updated DESC",
        )?;
        let rows = statement.query_map([], |row| {
            let graph: String = row.get(6)?;
            let nodes = serde_json::from_str::<Value>(&graph)
                .ok()
                .and_then(|graph| graph["nodes"].as_array().map(Vec::len))
                .unwrap_or(0);
            let schedule: Option<String> = row.get(2)?;
            let enabled = row.get::<_, i64>(3)? != 0;
            let next = match (enabled, schedule.as_deref(), tz) {
                (true, Some(schedule), Some(tz)) => cron::next_run(schedule, tz),
                _ => None,
            };
            let last_status: Option<String> = row.get(7)?;
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?,
                "schedule": schedule,
                "enabled": enabled,
                "revision": row.get::<_, i64>(4)?,
                "updated": row.get::<_, String>(5)?,
                "nodes": nodes,
                "nextRun": next,
                "lastRun": last_status.map(|status| json!({
                    "status": status,
                    "started": row.get::<_, Option<String>>(8).ok().flatten(),
                    "error": row.get::<_, Option<String>>(9).ok().flatten()
                }))
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get(&self, id: &str) -> Result<Value> {
        let connection = self.ctx.store.connection()?;
        let mut scenario = lookup(&connection, id)?;
        let enabled = scenario["enabled"].as_bool().unwrap_or(false);
        let next = scenario["schedule"]
            .as_str()
            .filter(|_| enabled)
            .zip(cron::timezone().ok())
            .and_then(|(schedule, tz)| cron::next_run(schedule, tz));
        scenario["nextRun"] = json!(next);
        Ok(scenario)
    }

    pub fn create(&self, input: ScenarioInput) -> Result<Value> {
        let mut graph = checked_graph(&input.graph)?;
        if graph.nodes.is_empty() {
            graph.nodes.push(Node {
                id: format!("source-{}", Uuid::new_v4()),
                kind: "source".into(),
                title: "Админка".into(),
                config: json!({}),
                position: Some(json!({"x": 45, "y": 85})),
            });
        }
        let name = clean_name(&input.name)?;
        let id = Uuid::new_v4().to_string();
        self.ctx.store.connection()?.execute(
            "INSERT INTO scenarios VALUES (?1,?2,?3,NULL,0,1,strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            rusqlite::params![
                id,
                name,
                serde_json::to_string(&graph).map_err(Error::internal)?
            ],
        )?;
        self.get(&id)
    }

    pub fn save(&self, id: &str, input: ScenarioInput) -> Result<Value> {
        let graph = checked_graph(&input.graph)?;
        let name = clean_name(&input.name)?;
        let revision = input
            .revision
            .ok_or_else(|| Error::bad("Не указана версия сценария"))?;
        let updated = self.ctx.store.connection()?.execute(
            "UPDATE scenarios SET name=?2, graph=?3, revision=revision+1,
             updated=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1 AND revision=?4 AND (?5=0 OR enabled=0)",
            rusqlite::params![
                id,
                name,
                serde_json::to_string(&graph).map_err(Error::internal)?,
                revision,
                graph.nodes.is_empty()
            ],
        )?;
        if updated == 0 {
            return Err(Error::conflict(if graph.nodes.is_empty() {
                "Проверьте версию сценария и выключите автозапуск перед сохранением пустого графа"
            } else {
                "Сценарий изменился. Перечитайте его перед сохранением"
            }));
        }
        self.get(id)
    }

    pub fn delete(&self, id: &str, revision: i64) -> Result<()> {
        {
            let connection = self.ctx.store.connection()?;
            if connection
                .query_row(
                    "SELECT 1 FROM runs WHERE scenario_id=?1 AND status IN ('queued','running','waiting') LIMIT 1",
                    [id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some()
            {
                return Err(Error::conflict("Сценарий сейчас выполняется"));
            }
            let removed = connection.execute(
                "DELETE FROM scenarios WHERE id=?1 AND revision=?2",
                rusqlite::params![id, revision],
            )?;
            if removed == 0 {
                return Err(Error::conflict("Версия сценария изменилась"));
            }
        }
        Ok(())
    }

    pub fn validate(&self, graph: &Value) -> Result<Value> {
        let graph = checked_graph(graph)?;
        let plan = plan(&graph)?;
        Ok(json!({
            "ok": true,
            "order": plan.order.iter().map(|node| json!({"id": node.id, "type": node.kind})).collect::<Vec<_>>(),
            "steps": plan.order.len()
        }))
    }

    /// Каталог узлов: фронт строит по нему формы инспектора.
    pub fn registry() -> Value {
        json!([
            {
                "type": "source", "title": "Админка", "icon": "inbox",
                "summary": "Загружает каталог экскурсий и туров из админки",
                "config": []
            },
            {
                "type": "program_each", "title": PROGRAM_EACH_TITLE, "icon": "inbox",
                "summary": "Загружает карточки из админки по названиям или из всего каталога. Описание, цена, SEO и ID тегов доступны в следующих нодах через «Вставить данные».",
                "config": [
                    {"key":"selection","label":"Какие карточки","type":"select","default":"names",
                     "options":[{"value":"names","label":"По названиям"},{"value":"catalog","label":"Весь каталог"}]},
                    {"key": "kind", "label": "Тип программы", "type": "select", "default": "all",
                     "options": [{"value": "all", "label": "Экскурсии и туры"},
                                 {"value": "excursion", "label": "Экскурсии"},
                                 {"value": "tour", "label": "Туры"}]},
                    {"key":"concurrency","label":"Карточек одновременно","type":"select",
                     "default":DEFAULT_PROGRAM_CONCURRENCY.to_string(),
                     "options":(1..=MAX_PROGRAM_CONCURRENCY).map(|count| json!({"value":count.to_string(),"label":count.to_string()})).collect::<Vec<_>>(),
                     "hint":"Ускоряет чтение карточек. Изменения сохраняются по очереди после подтверждения."},
                    {"key": "names", "label": "Названия программ", "type": "template", "rows": 4,
                     "default": "{{ text }}", "when":{"selection":"names"}, "hint": "Одно точное название на строку или JSON-массив названий из ноды «Агент»."}
                ]
            },
            {
                "type": "program_data", "title": "Данные программы", "icon": "inbox",
                "summary": "Читает данные прикреплённых фото, маршруты экскурсий и расписания туров",
                "config": [{"key":"scope","label":"Что загрузить дополнительно","type":"select","default":"all",
                    "hint":"Описание, SEO и ID тегов доступны сразу после «Перебора программ». В следующей ноде найдите их в меню «Вставить данные».",
                    "options":[{"value":"all","label":"Фото, маршруты и расписания"},
                               {"value":"photos","label":"Только прикреплённые фото"},
                               {"value":"sections","label":"Только маршруты и расписания"}]}]
            },
            {
                "type": "program_write", "title": "Изменить программу в админке", "icon": "shield",
                "summary": "Показывает точную карточку и запрашивает подтверждение перед записью",
                "config": [
                    {"key": "operation", "label": "Действие", "type": "select", "default": "update",
                     "options": [{"value": "update", "label": "Обновить поля"},
                                 {"value": "delete", "label": "Удалить карточку"}]},
                    {"key": "changes", "label": "Правки в JSON", "type": "template", "rows": 5,
                     "default": "{{ text }}", "when": {"operation":"update"},
                     "hint": "Ответ агента или JSON с изменёнными полями, например {\"priceFrom\":2500}."}
                ]
            },
            {
                "type": "template", "title": "Шаблон", "icon": "braces",
                "summary": "Подставляет поля конверта в текст задания",
                "config": [
                    {"key": "target", "label": "Куда писать", "type": "select", "default": "instruction",
                     "options": [{"value": "instruction", "label": "Задание агенту"},
                                 {"value": "text", "label": "Текст"},
                                 {"value": "html", "label": "HTML"},
                                 {"value": "title", "label": "Заголовок"}]},
                    {"key": "template", "label": "Шаблон", "type": "template",
                     "hint": "Поля: {{ meta.name }}, {{ text }}, {{ html }}, {{ prompt }}",
                     "rows": 5}
                ]
            },
            {
                "type": "variables", "title": "Переменные", "icon": "variable",
                "summary": "Сохраняет значения для следующих нод",
                "config": [{"key": "values", "label": "Переменные", "type": "map", "default": {"summary": "{{ text }}"},
                            "hint": "Сохраните {{ text }} как summary и вставляйте {{ vars.summary }} в следующих нодах."}]
            },
            {
                "type": "agent", "title": "Агент", "icon": "bot",
                "summary": "ACP-агент переписывает материалы по заданию",
                "config": [
                    {"key": "agent", "label": "Агент", "type": "agent", "default": "codex"},
                    {"key": "taskKind", "label": "Тип задачи", "type": "select", "default": "auto",
                     "options": [{"value": "auto", "label": "Авто · по следующей ноде"},
                                 {"value": "program", "label": "Текст программы"},
                                 {"value": "program_names", "label": "Названия программ для поиска"},
                                 {"value": "program_changes", "label": "Правки полей админки (JSON)"},
                                 {"value": "photo_query", "label": "Поисковый запрос для фото"},
                                 {"value": "dzen", "label": "Статья для Дзена"},
                                 {"value": "article", "label": "Статья для сайта"}]},
                    {"key": "model", "label": "Модель", "type": "model"},
                    {"key": "instruction", "label": "Задание", "type": "template", "rows": 3,
                     "placeholder": "Например, подготовь короткое описание экскурсии",
                     "hint": "Если оставить пустым, агент возьмёт задание из предыдущей ноды «Шаблон», когда оно задано."},
                    {"key": "context", "label": "Данные для агента", "type": "template", "rows": 4, "default": "{{ text }}",
                     "placeholder": "{{ text }}",
                     "hint": "{{ text }} — текущий текст из цепочки, {{ vars.summary }} — переменная summary, {{ meta.name }} — название. Можно объединять их в одном поле."}
                ]
            },
            {
                "type": "condition", "title": "Условие", "icon": "split",
                "summary": "Делит цепочку на две ветки: true и false",
                "config": [
                    {"key":"field","label":"Что проверяем","type":"select","default":"program.description",
                     "options": condition_fields().iter().map(|(value,label,_)| json!({"value":value,"label":label}))
                         .chain([json!({"value":"custom","label":"Любое поле по пути"})]).collect::<Vec<_>>()},
                    {"key":"path","label":"Путь к полю","type":"text","when":{"field":"custom"},
                     "hint":"Например, program.seo.h1 или programDetails.schedules.*.prices.*.value. Звёздочка означает каждый элемент списка."},
                    {"key":"valueType","label":"Тип значения","type":"select","default":"text","when":{"field":"custom"},
                     "options":[{"value":"text","label":"Текст"},{"value":"number","label":"Число"},{"value":"bool","label":"Да / нет"}]},
                    {"key":"quantifier","label":"Для элементов списка","type":"select","default":"any",
                     "when":{"field": condition_fields().iter().filter_map(|(path,_,_)| path.contains(".*.").then_some(*path)).chain(["custom"]).collect::<Vec<_>>()},
                     "options":[{"value":"any","label":"Хотя бы один"},{"value":"all","label":"Все"},{"value":"none","label":"Ни один"}]},
                    {"key":"op","label":"Условие","type":"select","default":"not_empty",
                     "options": condition_operators()},
                    {"key":"value","label":"С чем сравниваем","type":"template","rows":1,
                     "when":{"op":["gt","gte","lt","lte","eq","ne","contains","contains_any","not_contains","equals","not_equals"]},
                     "hint":"Введите значение или вставьте данные предыдущей ноды."}
                ]
            },
            {
                "type": "photo", "title": "Фото", "icon": "camera",
                "summary": "Подбирает фотографии по запросу и кладёт в конверт",
                "config": [
                    {"key": "source", "label": "Откуда", "type": "select", "default": "commons",
                     "options": [{"value": "commons", "label": "Wikimedia Commons"},
                                 {"value": "pexels", "label": "Pexels"},
                                 {"value": "unsplash", "label": "Unsplash"},
                                 {"value": "local", "label": "Локальные загрузки"}]},
                    {"key": "query", "label": "Запрос", "type": "template", "rows": 2,
                     "hint": "{{ text }} подставит запрос от агента. Для поиска прямо по названию программы используйте {{ meta.name }}.", "when": {"source": ["commons", "pexels"]}},
                    {"key": "platform", "label": "Площадка", "type": "select", "default": "site",
                     "options": [{"value": "site", "label": "Сайт"}, {"value": "dzen", "label": "Дзен"}],
                     "when": {"source": ["commons", "pexels", "unsplash"]}},
                    {"key": "photos", "label": "Кадры Unsplash", "type": "photos", "when": {"source": "unsplash"}},
                    {"key": "limit", "label": "Сколько фото", "type": "number", "default": 6,
                     "hint": "До 12 штук"}
                ]
            },
            {
                "type": "approval", "title": "Подтверждение", "icon": "shield",
                "summary": "Останавливает прогон и ждёт решения человека",
                "config": [
                    {"key": "message", "label": "Что спросить", "type": "template", "rows": 3,
                     "hint": "Например: продолжить обработку «{{ meta.name }}»?"}
                ]
            },
            {
                "type": "export", "title": "Файл", "icon": "download",
                "summary": "Сохраняет результат файлом: markdown, HTML или DOCX",
                "config": [
                    {"key": "format", "label": "Формат", "type": "select", "default": "md",
                     "options": [{"value": "md", "label": "Markdown"},
                                 {"value": "html", "label": "HTML"},
                                 {"value": "docx", "label": "DOCX"},
                                 {"value":"csv","label":"CSV со списком программ"}]},
                    {"key": "filename", "label": "Имя файла", "type": "template",
                     "hint": "Без расширения: {{ meta.name }} — материал"},
                    {"key":"csvColumns","label":"Дополнительные колонки CSV","type":"map","when":{"format":"csv"}}
                ]
            },
            {
                "type": "draft", "title": "Устаревший шаг", "icon": "file",
                "summary": "Пропускается при запуске. Его можно удалить из цепочки.",
                "legacy": true, "config": []
            }
        ])
    }

    // ── Прогоны ─────────────────────────────────────────────────────────────

    pub async fn start(&self, id: &str, options: RunOptions) -> Result<String> {
        let scenario = self.get(id)?;
        let plan = graph_plan(&scenario)?;
        let start = match options
            .from
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(from) => plan
                .node(from)
                .ok_or_else(|| Error::bad("В сценарии нет такого шага"))?
                .id
                .clone(),
            None => plan.start().id.clone(),
        };
        self.spawn(
            &scenario,
            plan,
            start,
            "manual",
            Envelope::default(),
            options.dry_run,
        )
        .await
    }

    /// Автозапуск по расписанию: тот же путь, что и ручной, но с другим триггером.
    async fn start_scheduled(&self, id: &str) -> Result<String> {
        let scenario = self.get(id)?;
        let plan = graph_plan(&scenario)?;
        let start = plan.start().id.clone();
        self.spawn(
            &scenario,
            plan,
            start,
            "schedule",
            Envelope::default(),
            false,
        )
        .await
    }

    /// Планировщик расписаний: живёт внутри процесса и просыпается раз в 30 секунд.
    ///
    /// Сравниваем текущую минуту с расписанием. Пропущенные минуты (контейнер спал)
    /// сознательно не догоняем: иначе после долгой паузы побежала бы пачка прогонов.
    pub fn spawn_scheduler(self: &Arc<Self>) {
        let scenarios = Arc::clone(self);
        let tz = match cron::timezone() {
            Ok(tz) => tz,
            Err(error) => {
                eprintln!("Сценарии: расписание выключено — {}", error.1);
                return;
            }
        };
        // Интервал можно сократить для проверок: PROGULKI_SCHEDULE_TICK=2.
        let tick = std::env::var("PROGULKI_SCHEDULE_TICK")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map(|seconds| Duration::from_secs(seconds.clamp(1, 3600)))
            .unwrap_or(SCHEDULE_TICK);
        tokio::spawn(async move {
            println!("Сценарии: расписание включено, часовой пояс {tz}");
            let mut fired: HashMap<String, String> = HashMap::new();
            loop {
                if let Err(error) = scenarios.schedule_tick(tz, &mut fired).await {
                    eprintln!("Сценарии: расписание — {}", error.1);
                }
                tokio::time::sleep(tick).await;
            }
        });
    }

    async fn schedule_tick(
        &self,
        tz: chrono_tz::Tz,
        fired: &mut HashMap<String, String>,
    ) -> Result<()> {
        let now = chrono::Utc::now().with_timezone(&tz);
        let minute = now.format("%Y-%m-%dT%H:%M").to_string();
        let due: Vec<(String, String)> = {
            let connection = self.ctx.store.connection()?;
            let mut statement = connection.prepare(
                "SELECT id,schedule FROM scenarios WHERE enabled=1 AND schedule IS NOT NULL",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        // Расписания выключенных и удалённых сценариев больше не нужны.
        fired.retain(|id, _| due.iter().any(|(row_id, _)| row_id == id));
        for (id, text) in due {
            let schedule = match Schedule::parse(&text) {
                Ok(schedule) => schedule,
                Err(error) => {
                    eprintln!(
                        "Сценарии: у {id} неверное расписание «{text}» — {}",
                        error.1
                    );
                    continue;
                }
            };
            if !schedule.matches(&now) || fired.get(&id) == Some(&minute) {
                continue;
            }
            // Отмечаем минуту до запуска: второй попытки в неё же не будет.
            fired.insert(id.clone(), minute.clone());
            match self.start_scheduled(&id).await {
                Ok(run_id) => println!("Сценарии: {id} запущен по расписанию, прогон {run_id}"),
                Err(error) => {
                    println!("Сценарии: {id} не запустился по расписанию — {}", error.1)
                }
            }
        }
        Ok(())
    }

    /// Общая запускалка: и ручной пуск, и повтор с шага идут через неё.
    async fn spawn(
        &self,
        scenario: &Value,
        plan: Plan,
        start: String,
        trigger: &str,
        envelope: Envelope,
        dry: bool,
    ) -> Result<String> {
        let scenario_id = scenario["id"]
            .as_str()
            .ok_or_else(|| Error::missing("Сценарий не найден"))?
            .to_owned();
        let revision = scenario["revision"].as_i64().unwrap_or(1);
        let run_id = Uuid::new_v4().to_string();
        let stored =
            serde_json::to_string(&step_envelope(&envelope)).unwrap_or_else(|_| "null".into());
        {
            let connection = self.ctx.store.connection()?;
            if connection
                .query_row(
                    "SELECT 1 FROM runs WHERE scenario_id=?1 AND status IN ('queued','running','waiting') LIMIT 1",
                    [&scenario_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some()
            {
                return Err(Error::conflict("Сценарий уже выполняется"));
            }
            connection.execute(
                "DELETE FROM runs WHERE scenario_id=?1 AND id NOT IN (
                     SELECT id FROM runs WHERE scenario_id=?1 ORDER BY started DESC LIMIT ?2
                 )",
                rusqlite::params![scenario_id, KEEP_RUNS],
            )?;
            connection.execute(
                "INSERT INTO runs (id,scenario_id,scenario_revision,trigger,status,envelope,cursor,error,started,finished,dry)
                 VALUES (?1,?2,?3,?4,'running',?5,?6,NULL,strftime('%Y-%m-%dT%H:%M:%fZ','now'),NULL,?7)",
                rusqlite::params![run_id, scenario_id, revision, trigger, stored, start, i64::from(dry)],
            )?;
        }
        // Перед новым прогоном оставляем шаги только у последних запусков.
        prune_steps(&self.ctx, Some(&scenario_id));
        let handle = self.handle(&run_id).await?;
        handle.cancel.store(false, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        let spawned = run_id.clone();
        tokio::spawn(async move {
            engine(ctx, handle, spawned, plan, Some(start), dry, envelope).await
        });
        Ok(run_id)
    }

    /// Канал событий прогона: переиспользуем открытый, иначе создаём по снимку.
    async fn handle(&self, run_id: &str) -> Result<Handle> {
        let mut runs = self.runs.lock().await;
        if let Some(handle) = runs.get(run_id) {
            return Ok(handle.clone());
        }
        let (state, _) = watch::channel(snapshot(&self.ctx.store, run_id, true)?);
        let handle = Handle {
            state,
            cancel: Arc::new(AtomicBool::new(false)),
            prefetch: Arc::new(Mutex::new(None)),
        };
        runs.insert(run_id.to_owned(), handle.clone());
        Ok(handle)
    }

    /// Решение по подтверждению: `approve` продолжает прогон, `reject` его отменяет.
    pub async fn approve(&self, id: &str, decision: &str, seq: Option<i64>) -> Result<()> {
        let decision = match decision.trim() {
            "approve" => "approve",
            "reject" => "reject",
            _ => return Err(Error::bad("Решение по подтверждению: approve или reject")),
        };
        let (resume_plan, cursor, stored, dry) = {
            let connection = self.ctx.store.connection()?;
            let run = connection
                .query_row(
                    "SELECT scenario_id,status,cursor,envelope,dry,scenario_revision FROM runs WHERE id=?1",
                    [id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, i64>(4)? != 0,
                            row.get::<_, i64>(5)?,
                        ))
                    },
                )
                .optional()?
                .ok_or_else(|| Error::missing("Прогон не найден"))?;
            if run.1 != "waiting" {
                return Err(Error::conflict("Прогон не ждёт подтверждения"));
            }
            let pending = connection
                .query_row(
                    "SELECT node_id FROM approvals WHERE run_id=?1 AND decided IS NULL
                     ORDER BY created, rowid LIMIT 1",
                    [id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            let node_id = pending.ok_or_else(|| Error::conflict("Прогон не ждёт подтверждения"))?;
            let current_seq: i64 = connection.query_row(
                "SELECT MAX(seq) FROM run_steps WHERE run_id=?1 AND node_id=?2 AND status='waiting'",
                rusqlite::params![id,node_id], |row| row.get(0),
            )?;
            let mutation = envelope_from(run.3.as_deref()).write.is_some();
            if seq.is_some_and(|seq| seq != current_seq) || (mutation && seq != Some(current_seq)) {
                return Err(Error::conflict("Запрос подтверждения изменился. Откройте текущий шаг."));
            }
            let resume_plan = if decision == "approve" && let Some(next) = run.2.as_deref() {
                let scenario = lookup(&connection, &run.0)?;
                if scenario["revision"].as_i64() != Some(run.5) {
                    return Err(Error::conflict("Сценарий изменился. Отклоните этот прогон и запустите новый."));
                }
                let plan = graph_plan(&scenario)?;
                if plan.node(next).is_none() {
                    return Err(Error::bad("Шаг продолжения отсутствует в сценарии"));
                }
                Some(plan)
            } else {
                None
            };
            if connection.execute(
                "UPDATE approvals SET decided=strftime('%Y-%m-%dT%H:%M:%fZ','now'), decision=?2
                 WHERE run_id=?1 AND node_id=?3 AND decided IS NULL",
                rusqlite::params![id, decision, node_id],
            )? != 1 {
                return Err(Error::conflict("Подтверждение уже обработано"));
            }
            if decision == "reject" {
                connection.execute(
                    "UPDATE run_steps SET status='skipped', finished=strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                     output=?3 WHERE run_id=?1 AND node_id=?2 AND status='waiting'",
                    rusqlite::params![id, node_id, json!({"decision": decision}).to_string()],
                )?;
                connection.execute(
                    "UPDATE runs SET status='cancelled', cursor=NULL,
                     finished=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1",
                    [id],
                )?;
            } else {
                connection.execute(
                    "UPDATE run_steps SET status='done', finished=strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                     output=?3 WHERE run_id=?1 AND node_id=?2 AND status='waiting'",
                    rusqlite::params![id, node_id, json!({"decision": decision}).to_string()],
                )?;
            }
            if resume_plan.is_some() {
                connection.execute("UPDATE runs SET status='running' WHERE id=?1", [id])?;
            }
            (resume_plan, run.2, run.3, run.4)
        };
        if decision == "reject" {
            if let Some(handle) = self.runs.lock().await.get(id) {
                handle.discard_prefetch();
                broadcast(&self.ctx, handle, id);
            }
            return Ok(());
        }
        let next = match cursor.filter(|value| !value.is_empty()) {
            Some(next) => next,
            None => {
                persist(&self.ctx, id, "done", None, &envelope_from(stored.as_deref()), None);
                if let Ok(connection) = self.ctx.store.connection() {
                    let _ = connection.execute(
                        "UPDATE runs SET finished=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1",
                        [id],
                    );
                }
                if let Some(handle) = self.runs.lock().await.get(id) {
                    broadcast(&self.ctx, handle, id);
                }
                return Ok(());
            }
        };
        let plan = resume_plan.ok_or_else(|| Error::bad("Нет плана продолжения"))?;
        let handle = self.handle(id).await?;
        let ctx = self.ctx.clone();
        let run_id = id.to_owned();
        let mut envelope = envelope_from(stored.as_deref());
        if let Some(write) = envelope.write.as_mut().filter(|write| write.node == next) {
            write.approved = true;
        }
        tokio::spawn(
            async move { engine(ctx, handle, run_id, plan, Some(next), dry, envelope).await },
        );
        Ok(())
    }

    /// Повтор с шага: новый прогон от выбранного узла с тем же конвертом.
    pub async fn retry(&self, id: &str, node_id: &str) -> Result<String> {
        let (scenario_id, stored, dry) = {
            let connection = self.ctx.store.connection()?;
            let (scenario_id, dry) = connection
                .query_row("SELECT scenario_id,dry FROM runs WHERE id=?1", [id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
                })
                .optional()?
                .ok_or_else(|| Error::missing("Прогон не найден"))?;
            let stored = connection
                .query_row(
                    "SELECT input FROM run_steps WHERE run_id=?1 AND node_id=?2
                     ORDER BY seq DESC, rowid DESC LIMIT 1",
                    rusqlite::params![id, node_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            (scenario_id, stored, dry)
        };
        let stored = stored.ok_or_else(|| {
            Error::bad("Шаги этого прогона уже удалены — запустите сценарий заново")
        })?;
        let scenario = self.get(&scenario_id)?;
        let plan = graph_plan(&scenario)?;
        if plan.node(node_id).is_none() {
            return Err(Error::bad("В сценарии больше нет такого шага"));
        }
        let mut envelope = envelope_from(Some(&stored));
        envelope.write = None;
        if stored.contains("\"shortened\":true") {
            envelope.log.push(
                "повтор с шага: конверт сохранён в сокращённом виде, длинный текст мог обрезаться"
                    .into(),
            );
            let snapshot: Value = serde_json::from_str(&stored).unwrap_or_default();
            let photos = snapshot["reloadProgramDetails"]["photos"] == true;
            let sections = snapshot["reloadProgramDetails"]["sections"] == true;
            let condition_needs_card = plan.node(node_id).is_some_and(|node| {
                node.kind == "condition" && condition_field(&node.config).is_ok_and(|(path, _)| path.starts_with("program."))
            });
            if (photos || sections || condition_needs_card)
                && let (Some(kind), Some(id)) = (envelope.meta["kind"].as_str(), envelope.meta["programId"].as_u64())
            {
                envelope.program = self.ctx.cms.scenario_program(kind, id, false).await?["entity"].clone();
                if photos || sections {
                    read_program_details(
                        &self.ctx, &mut envelope, ProgramDataScope { photos, sections }, None,
                    ).await?;
                }
            }
        }
        self.spawn(
            &scenario,
            plan,
            node_id.to_owned(),
            "retry",
            envelope,
            dry,
        )
        .await
    }

    /// Файл экспорта прогона: отдаём только из своего каталога.
    pub fn file(&self, id: &str, name: &str) -> Result<(PathBuf, &'static str)> {
        if id.is_empty()
            || !id
                .chars()
                .all(|symbol| symbol.is_ascii_alphanumeric() || symbol == '-')
        {
            return Err(Error::bad("Прогон указан неверно"));
        }
        if name.is_empty()
            || name.starts_with('.')
            || name.contains("..")
            || name.contains('/')
            || name.contains('\\')
        {
            return Err(Error::bad("Имя файла указано неверно"));
        }
        {
            let connection = self.ctx.store.connection()?;
            connection
                .query_row("SELECT 1 FROM runs WHERE id=?1", [id], |_| Ok(()))
                .optional()?
                .ok_or_else(|| Error::missing("Прогон не найден"))?;
        }
        let path = self.ctx.data.join("exports").join(id).join(name);
        if !path.is_file() {
            return Err(Error::missing("Файл не найден"));
        }
        let content_type = match name
            .rsplit('.')
            .next()
            .unwrap_or_default()
            .to_lowercase()
            .as_str()
        {
            "md" => "text/markdown; charset=utf-8",
            "csv" => "text/csv; charset=utf-8",
            "html" => "text/html; charset=utf-8",
            "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            _ => "application/octet-stream",
        };
        Ok((path, content_type))
    }

    /// Расписание сценария: cron и переключатель автозапуска.
    pub fn set_schedule(&self, id: &str, input: ScheduleInput) -> Result<Value> {
        let schedule = input
            .schedule
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if let Some(schedule) = schedule.as_deref() {
            Schedule::parse(schedule)?;
        }
        if input.enabled && schedule.is_none() {
            return Err(Error::bad("Чтобы включить автозапуск, задайте расписание"));
        }
        {
            let connection = self.ctx.store.connection()?;
            let scenario = lookup(&connection, id)?;
            let revision = scenario["revision"].as_i64();
            if let Some(expected) = input.revision {
                if Some(expected) != revision {
                    return Err(Error::conflict("Сценарий уже изменили"));
                }
            }
            if input.enabled {
                graph_plan(&scenario)?;
            }
            connection.execute(
                "UPDATE scenarios SET schedule=?2, enabled=?3, revision=revision+1,
                 updated=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1",
                rusqlite::params![id, schedule, i64::from(input.enabled)],
            )?;
        }
        self.get(id)
    }

    pub fn runs(&self, scenario: Option<&str>, limit: u32, offset: u32) -> Result<Vec<Value>> {
        let connection = self.ctx.store.connection()?;
        let mut statement = connection.prepare(
            "SELECT r.id,r.scenario_id,r.scenario_revision,r.trigger,r.status,r.error,r.started,r.finished,s.name,r.dry
             FROM runs r JOIN scenarios s ON s.id=r.scenario_id
             WHERE (?1 IS NULL OR r.scenario_id=?1) ORDER BY r.started DESC,r.rowid DESC LIMIT ?2 OFFSET ?3",
        )?;
        let rows =
            statement.query_map(rusqlite::params![scenario, limit.clamp(1, 200), offset], |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "scenarioId": row.get::<_, String>(1)?,
                    "scenarioRevision": row.get::<_, i64>(2)?,
                    "trigger": row.get::<_, String>(3)?,
                    "status": row.get::<_, String>(4)?,
                    "error": row.get::<_, Option<String>>(5)?,
                    "started": row.get::<_, String>(6)?,
                    "finished": row.get::<_, Option<String>>(7)?,
                    "scenarioName": row.get::<_, String>(8)?,
                    "dry": row.get::<_, bool>(9)?
                }))
            })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn snapshot(&self, id: &str) -> Result<Value> {
        snapshot(&self.ctx.store, id, false)
    }

    pub fn history_steps(&self, id: &str) -> Result<Value> {
        let connection = self.ctx.store.connection()?;
        let graph: String = connection.query_row(
            "SELECT s.graph FROM runs r JOIN scenarios s ON s.id=r.scenario_id WHERE r.id=?1", [id], |row| row.get(0),
        ).optional()?.ok_or_else(|| Error::missing("Прогон не найден"))?;
        let graph = serde_json::from_str::<Graph>(&graph).ok();
        let mut query = connection.prepare(
            "SELECT node_id,seq,status,error,started,finished,json_extract(node,'$.type'),json_extract(node,'$.title'),
                    COALESCE(json_extract(output,'$.meta.programId'),json_extract(input,'$.meta.programId')),
                    COALESCE(json_extract(output,'$.meta.name'),json_extract(input,'$.meta.name')),
                    COALESCE(json_extract(output,'$.meta.kind'),json_extract(input,'$.meta.kind')),
                    json_extract(output,'$.port')
             FROM run_steps WHERE run_id=?1 ORDER BY seq,rowid",
        )?;
        let rows = query.query_map([id], |row| {
            let node_id: String = row.get(0)?;
            let fallback = graph.as_ref().and_then(|graph| graph.nodes.iter().find(|node| node.id == node_id));
            Ok(json!({
                "nodeId":node_id,"seq":row.get::<_,i64>(1)?,"status":row.get::<_,String>(2)?,
                "error":row.get::<_,Option<String>>(3)?,"started":row.get::<_,String>(4)?,"finished":row.get::<_,Option<String>>(5)?,
                "kind":row.get::<_,Option<String>>(6)?.or_else(|| fallback.map(|node| node.kind.clone())),
                "title":row.get::<_,Option<String>>(7)?.or_else(|| fallback.map(node_name)),
                "programId":row.get::<_,Option<i64>>(8)?,"programName":row.get::<_,Option<String>>(9)?,
                "programKind":row.get::<_,Option<String>>(10)?,"port":row.get::<_,Option<String>>(11)?
            }))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!(rows))
    }

    pub fn history_step(&self, id: &str, seq: i64) -> Result<Value> {
        let connection = self.ctx.store.connection()?;
        connection.query_row(
            "SELECT node,input,output FROM run_steps WHERE run_id=?1 AND seq=?2", rusqlite::params![id, seq], |row| {
                let read = |index| -> rusqlite::Result<Value> {
                    Ok(row.get::<_,Option<String>>(index)?.and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default())
                };
                let mut input = read(1)?;
                if let Some(fields) = input.as_object_mut() {
                    for key in ["batch", "log"] { fields.remove(key); }
                }
                Ok(json!({"node":read(0)?,"input":input,"output":read(2)?}))
            },
        ).optional()?.ok_or_else(|| Error::missing("Детали шага не найдены"))
    }
}

fn snapshot(store: &Store, id: &str, live: bool) -> Result<Value> {
    {
        let connection = store.connection()?;
        let mut run = connection
            .query_row(
                "SELECT id,scenario_id,scenario_revision,trigger,status,cursor,error,started,finished,
                        CASE WHEN json_valid(envelope) THEN envelope ->> '$.text' END,dry,
                        CASE WHEN json_valid(envelope) THEN envelope -> '$.files' END
                 FROM runs WHERE id=?1",
                [id],
                |row| {
                    let raw_files: Option<String> = row.get(11)?;
                    let files = raw_files
                        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                        .unwrap_or(Value::Null);
                    Ok(json!({
                        "id": row.get::<_, String>(0)?,
                        "scenarioId": row.get::<_, String>(1)?,
                        "scenarioRevision": row.get::<_, i64>(2)?,
                        "trigger": row.get::<_, String>(3)?,
                        "status": row.get::<_, String>(4)?,
                        "cursor": row.get::<_, Option<String>>(5)?,
                        "error": row.get::<_, Option<String>>(6)?,
                        "started": row.get::<_, String>(7)?,
                        "finished": row.get::<_, Option<String>>(8)?,
                        "dry": row.get::<_, i64>(10)? != 0,
                        "text": row.get::<_, Option<String>>(9)?,
                        "files": files
                    }))
                },
            )
            .optional()?
            .ok_or_else(|| Error::missing("Прогон не найден"))?;
        // Walk distinct node IDs via the (run_id, node_id, seq) primary key.
        // The live editor needs only the most recent step of each node.
        let step_query = if live {
            "WITH RECURSIVE nodes(node_id) AS (
                SELECT MIN(node_id) FROM run_steps WHERE run_id=?1
                UNION ALL
                SELECT (SELECT MIN(s.node_id) FROM run_steps s WHERE s.run_id=?1 AND s.node_id>nodes.node_id)
                FROM nodes WHERE nodes.node_id IS NOT NULL
             )
             SELECT s.node_id,s.seq,s.status,s.error,s.started,s.finished,
                    json_remove(s.output,'$.dataPreview','$.stepLogs')
             FROM nodes JOIN run_steps s ON s.rowid=(
                SELECT t.rowid FROM run_steps t WHERE t.run_id=?1 AND t.node_id=nodes.node_id
                ORDER BY t.seq DESC LIMIT 1
             ) ORDER BY s.seq,s.rowid"
        } else {
            "SELECT node_id,seq,status,error,started,finished,json_remove(output,'$.dataPreview','$.stepLogs')
             FROM run_steps WHERE run_id=?1 ORDER BY seq, rowid"
        };
        let mut statement = connection.prepare(step_query)?;
        let steps = statement
            .query_map([id], |row| {
                let output: Option<String> = row.get(6)?;
                Ok(json!({
                    "nodeId": row.get::<_, String>(0)?,
                    "seq": row.get::<_, i64>(1)?,
                    "status": row.get::<_, String>(2)?,
                    "error": row.get::<_, Option<String>>(3)?,
                    "started": row.get::<_, String>(4)?,
                    "finished": row.get::<_, Option<String>>(5)?,
                    "output": output.and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut approvals = connection.prepare(
            "SELECT a.node_id,a.message,a.created,a.decided,a.decision,
             (SELECT CASE WHEN s.status='waiting' THEN s.seq END FROM run_steps s
              WHERE s.run_id=a.run_id AND s.node_id=a.node_id ORDER BY s.seq DESC LIMIT 1)
             FROM approvals a WHERE a.run_id=?1 ORDER BY a.created, a.rowid",
        )?;
        let approvals = approvals
            .query_map([id], |row| {
                Ok(json!({
                    "nodeId": row.get::<_, String>(0)?,
                    "message": row.get::<_, String>(1)?,
                    "created": row.get::<_, String>(2)?,
                    "decided": row.get::<_, Option<String>>(3)?,
                    "decision": row.get::<_, Option<String>>(4)?,
                    "seq": row.get::<_, Option<i64>>(5)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        run["steps"] = json!(steps);
        run["approvals"] = json!(approvals);
        Ok(run)
    }
}

impl Scenarios {
    pub async fn events(&self, id: &str) -> Result<watch::Receiver<Value>> {
        if let Some(handle) = self.runs.lock().await.get(id) {
            return Ok(handle.state.subscribe());
        }
        let snapshot = snapshot(&self.ctx.store, id, true)?;
        let (state, receiver) = watch::channel(snapshot);
        self.runs.lock().await.insert(
            id.to_owned(),
            Handle {
                state,
                cancel: Arc::new(AtomicBool::new(true)),
                prefetch: Arc::new(Mutex::new(None)),
            },
        );
        Ok(receiver)
    }

    pub async fn cancel(&self, id: &str) -> Result<()> {
        let handle = self.runs.lock().await.get(id).cloned();
        if let Some(handle) = &handle {
            handle.discard_prefetch();
        }
        {
            let connection = self.ctx.store.connection()?;
            let cancelled = connection.execute(
                "UPDATE runs SET status='cancelled', cursor=NULL, finished=strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE id=?1 AND (status='waiting' OR (?2=0 AND status IN ('queued','running')))",
                rusqlite::params![id,handle.is_some()],
            )?;
            if cancelled > 0 {
                connection.execute(
                    "UPDATE approvals SET decided=strftime('%Y-%m-%dT%H:%M:%fZ','now'), decision='reject'
                     WHERE run_id=?1 AND decided IS NULL", [id],
                )?;
                connection.execute(
                    "UPDATE run_steps SET status='skipped', finished=strftime('%Y-%m-%dT%H:%M:%fZ','now')
                     WHERE run_id=?1 AND status='waiting'", [id],
                )?;
            }
        }
        // Отменённый прогон считается брошенным: историю шагов подрезаем сразу.
        prune_run_steps(&self.ctx, id);
        if let Some(handle) = &handle {
            broadcast(&self.ctx, handle, id);
        }
        Ok(())
    }
}

// ── Проверка графа ──────────────────────────────────────────────────────────

fn checked_graph(value: &Value) -> Result<Graph> {
    let graph: Graph = serde_json::from_value(value.clone())
        .map_err(|_| Error::bad("Граф сценария записан неверно: ожидаются ноды и связи"))?;
    if !graph.nodes.is_empty() || !graph.edges.is_empty() {
        plan(&graph)?;
    }
    Ok(graph)
}

/// Граф сохранённого сценария, разобранный в проверенную цепочку.
fn graph_plan(scenario: &Value) -> Result<Plan> {
    let graph: Graph = serde_json::from_value(scenario["graph"].clone())
        .map_err(|_| Error::bad("Сценарий повреждён: не удалось прочитать граф"))?;
    plan(&graph)
}

/// Конверт из сохранённого JSON: так повтор с шага продолжает с того же места.
fn envelope_from(stored: Option<&str>) -> Envelope {
    let mut value: Value = stored
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or(Value::Null);
    let outputs = value
        .get_mut("outputs")
        .and_then(|output| read_outputs(output.take()).ok())
        .unwrap_or_default();
    let list = |key: &str| value[key].as_array().cloned().unwrap_or_default();
    Envelope {
        meta: match value["meta"].clone() {
            Value::Object(map) => Value::Object(map),
            _ => json!({}),
        },
        text: value["text"].as_str().unwrap_or_default().to_owned(),
        html: value["html"].as_str().unwrap_or_default().to_owned(),
        prompt: value["prompt"].as_str().unwrap_or_default().to_owned(),
        vars: serde_json::from_value(value["vars"].clone()).unwrap_or_default(),
        outputs,
        program: value["program"].clone(),
        program_details: value["programDetails"].clone(),
        condition_result: value["condition"].clone(),
        batch: serde_json::from_value(value["batch"].clone()).unwrap_or_default(),
        write: serde_json::from_value(value["write"].clone()).unwrap_or_default(),
        photos: list("photos"),
        files: list("files"),
        step_logs: Vec::new(),
        log: value["log"]
            .as_array()
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(|line| line.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Конверт для повтора с шага: храним целиком, чтобы шаг получил те же данные.
fn step_envelope(envelope: &Envelope) -> Value {
    let mut value = fields_with_outputs(envelope, &envelope.outputs);
    value["log"] = json!(envelope.log);
    value["batch"] = json!(envelope.batch);
    value["write"] = json!(envelope.write);
    value
}

/// Конверт для шага истории: те же поля, но тяжёлые куски урезаны.
/// Полная карточка программы и весь каталог в базе не нужны — с ними прогон на 470 шагов весил гигабайт.
fn step_input(envelope: &Envelope) -> String {
    let details_to_reload = json!({
        "photos":envelope.program_details.get("photos").is_some(),
        "sections":envelope.program_details.get("routes").is_some()
    });
    // History retains the first five pending cards. Avoid serializing the rest just to trim it.
    let batch = envelope.batch.as_deref().map(|batch| {
        let mut seed = json!(batch.seed);
        seed["outputs"] = batch.seed.outputs.expand(|value| shorten(value, STEP_PREVIEW));
        json!({
            "node": batch.node,
            "pending": batch.pending.iter().take(5).collect::<Vec<_>>(),
            "seed": seed,
        })
    });
    let preview = json!({
        "meta": envelope.meta,
        "text": take_chars(&envelope.text, STEP_PREVIEW),
        "html": take_chars(&envelope.html, STEP_PREVIEW),
        "prompt": take_chars(&envelope.prompt, STEP_PREVIEW),
        "vars": envelope.vars,
        "outputs": envelope.outputs.expand(|value| shorten(value, STEP_PREVIEW)),
        "program": shorten(&envelope.program, STEP_PREVIEW),
        "reloadProgramDetails": details_to_reload,
        "condition": envelope.condition_result,
        "batch": shorten(&batch.unwrap_or(Value::Null), STEP_PREVIEW),
        "photos": shorten(&json!(envelope.photos), STEP_PREVIEW),
        "files": shorten(&json!(envelope.files), STEP_PREVIEW),
        "log": envelope.log,
        "write": envelope.write,
        "shortened": true
    });
    let text = serde_json::to_string(&preview).unwrap_or_else(|_| "null".into());
    if text.len() <= STEP_INPUT_LIMIT {
        return text;
    }
    // Совсем тяжёлый случай: оставляем только то, без чего историю шага не прочитать.
    serde_json::to_string(&json!({
        "meta": envelope.meta,
        "text": take_chars(&envelope.text, STEP_PREVIEW),
        "log": envelope.log,
        "reloadProgramDetails": details_to_reload,
        "shortened": true,
        "cut": true
    }))
    .unwrap_or_else(|_| "null".into())
}

/// Рекурсивно урезает строки и длинные массивы: в истории шага нужен смысл, а не весь ответ админки.
fn shorten(value: &Value, limit: usize) -> Value {
    match value {
        Value::String(text) => json!(take_chars(text, limit)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .take(5)
                .map(|item| shorten(item, limit))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .take(24)
                .map(|(key, item)| (key.clone(), shorten(item, limit)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Чистим шаги прогонов, которые больше не нужны.
/// Сценарий задан — держим KEEP_STEP_RUNS последних прогонов, остальное удаляем сразу.
fn prune_steps(ctx: &Ctx, scenario_id: Option<&str>) {
    let Ok(connection) = ctx.store.connection() else {
        return;
    };
    // Шаги без прогона: сценарий удалили или историю подрезали.
    let _ = connection.execute(
        "DELETE FROM run_steps WHERE run_id NOT IN (SELECT id FROM runs)",
        [],
    );
    if let Some(scenario_id) = scenario_id {
        let _ = connection.execute(
            "DELETE FROM run_steps WHERE run_id IN (
                 SELECT id FROM runs WHERE scenario_id=?1 AND id NOT IN (
                     SELECT id FROM runs WHERE scenario_id=?1 ORDER BY started DESC LIMIT ?2
                 )
             )",
            rusqlite::params![scenario_id, KEEP_STEP_RUNS],
        );
    }
    // Хвосты давно законченных прогонов — даже у сценариев, которые больше не запускают.
    let _ = connection.execute(
        "DELETE FROM run_steps WHERE run_id IN (
             SELECT id FROM runs
             WHERE finished IS NOT NULL AND finished < strftime('%Y-%m-%dT%H:%M:%fZ','now',?1)
         )",
        rusqlite::params![format!("-{STEP_DAYS} days")],
    );
}

/// То же, но сценарий берём по прогону: движок знает только идентификатор прогона.
fn prune_run_steps(ctx: &Ctx, run_id: &str) {
    let scenario_id = ctx
        .store
        .connection()
        .ok()
        .and_then(|connection| {
            connection
                .query_row("SELECT scenario_id FROM runs WHERE id=?1", [run_id], |row| {
                    row.get::<_, String>(0)
                })
                .ok()
        });
    prune_steps(ctx, scenario_id.as_deref());
}

fn plan(graph: &Graph) -> Result<Plan> {
    if graph.nodes.is_empty() {
        return Err(Error::bad("В сценарии нет ни одной ноды"));
    }
    if graph.nodes.iter().filter(|node| node.kind == "program_each").count() > 1 {
        return Err(Error::bad("В сценарии поддерживается один перебор программ"));
    }
    if graph.nodes.len() > MAX_NODES {
        return Err(Error::bad(format!(
            "В одном сценарии пока не больше {MAX_NODES} нод"
        )));
    }
    let mut index: HashMap<&str, &Node> = HashMap::new();
    for node in &graph.nodes {
        if node.id.trim().is_empty() {
            return Err(Error::bad("У ноды пустой идентификатор"));
        }
        if !KINDS.contains(&node.kind.as_str()) {
            return Err(Error::bad(format!(
                "Неизвестная нода сценария: {}",
                node.kind
            )));
        }
        validate_node(node)?;
        if index.insert(node.id.as_str(), node).is_some() {
            return Err(Error::bad("Идентификаторы нод повторяются"));
        }
    }
    let mut outgoing: HashMap<&str, Vec<&Edge>> = HashMap::new();
    let mut incoming: HashMap<&str, &str> = HashMap::new();
    for edge in &graph.edges {
        let from = index
            .get(edge.from.as_str())
            .ok_or_else(|| Error::bad("Связь ссылается на несуществующую ноду"))?;
        if !index.contains_key(edge.to.as_str()) {
            return Err(Error::bad("Связь ссылается на несуществующую ноду"));
        }
        if edge.from == edge.to {
            return Err(Error::bad("Нода не может ссылаться на саму себя"));
        }
        if let Some(port) = edge.port.as_deref() {
            if from.kind != "condition" {
                return Err(Error::bad("Порт выхода бывает только у ноды «Условие»"));
            }
            if !["true", "false"].contains(&port) {
                return Err(Error::bad("У условия только два выхода: true и false"));
            }
        } else if from.kind == "condition" {
            return Err(Error::bad(
                "У связи из условия выберите ветку: true или false",
            ));
        }
        let exits = outgoing.entry(edge.from.as_str()).or_default();
        if from.kind == "condition" {
            if exits.iter().any(|done| done.port == edge.port) {
                return Err(Error::bad("У условия этот выход уже подключён"));
            }
        } else if !exits.is_empty() {
            return Err(Error::bad(
                "Из одной ноды можно вести только одну связь — ветвление делает «Условие»",
            ));
        }
        exits.push(edge);
        if incoming
            .insert(edge.to.as_str(), edge.from.as_str())
            .is_some()
        {
            return Err(Error::bad("К ноде можно подключить только один вход"));
        }
    }
    for node in &graph.nodes {
        if node.kind == "program_each" && !outgoing.contains_key(node.id.as_str()) {
            return Err(Error::bad("Подключите действия после перебора программ"));
        }
        if node.kind == "condition" && !outgoing.contains_key(node.id.as_str()) {
            return Err(Error::bad(format!(
                "У условия «{}» не подключён ни один выход",
                node_name(node)
            )));
        }
    }
    let mut starts = graph
        .nodes
        .iter()
        .filter(|node| !incoming.contains_key(node.id.as_str()));
    let start = starts
        .next()
        .ok_or_else(|| Error::bad("В сценарии все ноды замкнуты в цикл"))?;
    if starts.next().is_some() {
        return Err(Error::bad("В цепочке должен быть ровно одна первая нода"));
    }
    if start.kind != "source" {
        return Err(Error::bad("Сценарий должен начинаться с источника"));
    }
    // Обход в глубину: у ветки true приоритет, чтобы порядок шагов читался сверху вниз.
    let mut order: Vec<Node> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = vec![start.id.as_str()];
    while let Some(current) = stack.pop() {
        if !seen.insert(current) {
            return Err(Error::bad("В сценарии есть цикл"));
        }
        order.push(index[current].clone());
        let mut nexts: Vec<&str> = outgoing
            .get(current)
            .map(|exits| {
                let mut exits = exits.clone();
                exits.sort_by_key(|edge| u8::from(edge.port.as_deref() == Some("false")));
                exits
                    .iter()
                    .map(|edge| edge.to.as_str())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        nexts.reverse();
        stack.extend(nexts);
    }
    if order.len() != graph.nodes.len() {
        return Err(Error::bad("В цепочке есть ноды, не связанные с первой"));
    }
    if order.len() > graph.limits.steps.max(1) {
        return Err(Error::bad(format!(
            "Цепочка длиннее лимита в {} шагов",
            graph.limits.steps
        )));
    }
    Ok(Plan {
        order,
        edges: graph.edges.clone(),
        limits: graph.limits.clone(),
    })
}

fn node_name(node: &Node) -> String {
    let title = node.title.trim();
    if node.kind == "program_each" && matches!(title, "" | "Программы по названиям") {
        return PROGRAM_EACH_TITLE.into();
    }
    match title {
        "" => node.kind.clone(),
        title => title.to_owned(),
    }
}

fn program_concurrency(config: &Value) -> Result<usize> {
    let Some(value) = config.get("concurrency") else {
        return Ok(DEFAULT_PROGRAM_CONCURRENCY);
    };
    value.as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        .filter(|value| (1..=MAX_PROGRAM_CONCURRENCY).contains(value))
        .ok_or_else(|| Error::bad(format!("Выберите от 1 до {MAX_PROGRAM_CONCURRENCY} карточек одновременно")))
}

fn validate_node(node: &Node) -> Result<()> {
    let text = |key: &str| node.config[key].as_str().unwrap_or_default().to_owned();
    match node.kind.as_str() {
        "source" => {
            if !["", "cms", "draft", "program", "text"].contains(&text("from").as_str()) {
                return Err(Error::bad(
                    "У источника выберите текст, черновик или программу админки",
                ));
            }
        }
        "template" => {
            if text("template").trim().is_empty() {
                return Err(Error::bad(format!(
                    "У шаблона «{}» пустое содержимое",
                    node.title
                )));
            }
        }
        "variables" => {
            variable_values(&node.config)?;
        }
        "agent" => {
            if text("agent").trim().is_empty() {
                return Err(Error::bad("У ноды агента не выбран ACP-агент"));
            }
        }
        "condition" => {
            let (_, kind) = condition_field(&node.config)?;
            let op = text("op");
            if !supports_condition(kind, &op) {
                return Err(Error::bad("Выберите сравнение, подходящее для этого поля"));
            }
            let value = text("value");
            if !["empty","not_empty","yes","no"].contains(&op.as_str()) && value.trim().is_empty() {
                return Err(Error::bad("Укажите значение для сравнения"));
            }
            if numeric_condition(&op) && !value.contains("{{") && condition_number(&value).is_none() {
                return Err(Error::bad("Для сравнения укажите число"));
            }
            if !matches!(text("quantifier").as_str(), "" | "any" | "all" | "none") {
                return Err(Error::bad("Выберите, сколько элементов списка должны пройти проверку"));
            }
        }
        "program_data" if !matches!(text("scope").as_str(), "" | "all" | "photos" | "sections") => {
            return Err(Error::bad("Выберите, какие данные программы загрузить"));
        }
        "program_each" => {
            if !["all", "excursion", "tour"].contains(&text("kind").as_str()) {
                return Err(Error::bad("Выберите тип программ для поиска"));
            }
            program_concurrency(&node.config)?;
        }
        "program_write" => {
            if !["update", "delete"].contains(&text("operation").as_str()) {
                return Err(Error::bad("Выберите действие с программой админки"));
            }
        }
        "approval" => {}
        "photo" => {
            let source = text("source");
            if !["commons", "pexels", "unsplash", "local"].contains(&source.as_str()) {
                return Err(Error::bad("У ноды фото выберите источник"));
            }
            if ["commons", "pexels"].contains(&source.as_str()) && text("query").trim().is_empty() {
                return Err(Error::bad(format!(
                    "У ноды фото «{}» пустой запрос",
                    node_name(node)
                )));
            }
            if source == "unsplash"
                && !node.config["photos"].as_array().is_some_and(|photos| {
                    !photos.is_empty()
                        && photos.len() <= MAX_PHOTOS
                        && photos.iter().all(crate::photos::valid_unsplash_selection)
                })
            {
                return Err(Error::bad(
                    "Выберите от 1 до 12 кадров Unsplash в настройках ноды",
                ));
            }
            let limit = node.config["limit"].as_u64().unwrap_or(6);
            if limit == 0 || limit > MAX_PHOTOS as u64 {
                return Err(Error::bad(format!(
                    "У ноды фото лимит от 1 до {MAX_PHOTOS}"
                )));
            }
        }
        "export" => {
            if !["md", "html", "docx", "csv"].contains(&text("format").as_str()) {
                return Err(Error::bad(
                    "У ноды файла выберите формат: md, html, docx или csv",
                ));
            }
            if let Some(columns) = node.config.get("csvColumns")
                && !columns.as_object().is_some_and(|columns| columns.len() <= 12 && columns.iter().all(|(name, value)| {
                    !name.trim().is_empty() && name.len() <= 120 && !name.contains(['\n', '\r']) && value.is_string()
                }))
            {
                return Err(Error::bad("Укажите до 12 дополнительных колонок CSV со строковыми шаблонами"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn clean_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 120 {
        return Err(Error::bad("Название сценария: от 1 до 120 знаков"));
    }
    Ok(name.to_owned())
}

fn lookup(connection: &rusqlite::Connection, id: &str) -> Result<Value> {
    connection
        .query_row(
            "SELECT id,name,graph,schedule,enabled,revision,updated FROM scenarios WHERE id=?1",
            [id],
            |row| {
                let graph: String = row.get(2)?;
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "name": row.get::<_, String>(1)?,
                    "graph": serde_json::from_str::<Value>(&graph).unwrap_or_else(|_| json!({"nodes":[],"edges":[]})),
                    "schedule": row.get::<_, Option<String>>(3)?,
                    "enabled": row.get::<_, i64>(4)? != 0,
                    "revision": row.get::<_, i64>(5)?,
                    "updated": row.get::<_, String>(6)?
                }))
            },
        )
        .optional()?
        .ok_or_else(|| Error::missing("Сценарий не найден"))
}

// ── Движок ──────────────────────────────────────────────────────────────────

async fn engine(
    ctx: Ctx,
    handle: Handle,
    run_id: String,
    plan: Plan,
    start: Option<String>,
    dry: bool,
    mut envelope: Envelope,
) {
    let mut status = "done";
    let mut failure: Option<String> = None;
    // Keep approval and resume from racing over the next programs already being read.
    let mut saved_prefetch = handle.prefetch.lock().await;
    let mut prefetch = saved_prefetch.take()
        .filter(|saved| saved.expires > Instant::now())
        .map(|saved| saved.prefetch)
        .unwrap_or_else(|| ProgramPrefetch::new(&plan));
    let deadline = Instant::now() + Duration::from_secs(plan.limits.minutes * 60);
    // Продолжение после паузы нумерует шаги дальше по истории прогона.
    let mut seq = ctx
        .store
        .connection()
        .ok()
        .and_then(|connection| {
            connection
                .query_row(
                    "SELECT COALESCE(MAX(seq),0) FROM run_steps WHERE run_id=?1",
                    [&run_id],
                    |row| row.get::<_, i64>(0),
                )
                .ok()
        })
        .unwrap_or_default() as usize;
    let mut current = start;
    let mut last_broadcast = None::<Instant>;

    while let Some(node_id) = current.take() {
        let Some(node) = plan.node(&node_id) else {
            status = "error";
            failure = Some("Шаг сценария не найден".into());
            break;
        };
        if handle.cancel.load(Ordering::Relaxed) {
            status = "cancelled";
            break;
        }
        if Instant::now() >= deadline {
            status = "error";
            failure = Some("Прогон превысил лимит времени".into());
            break;
        }
        seq += 1;
        envelope.step_logs.clear();
        if let Err(error) = step_start(&ctx, &run_id, node, seq, &envelope) {
            status = "error";
            failure = Some(error.1);
            break;
        }
        // History records every step. The editor only needs periodic snapshots.
        if last_broadcast.is_none_or(|last| last.elapsed() >= Duration::from_millis(250)) {
            broadcast(&ctx, &handle, &run_id);
            last_broadcast = Some(Instant::now());
        }

        // Подтверждение не выполняется как шаг: прогон встаёт и ждёт человека.
        if node.kind == "approval" {
            let next = plan.next_id(&node.id, None).or_else(|| batch_next(&envelope));
            match pause(&ctx, &run_id, node, seq, &envelope, next.as_deref()) {
                Ok(()) => status = "waiting",
                Err(error) => {
                    status = "error";
                    failure = Some(error.1);
                }
            }
            break;
        }

        let mut skip_write = false;
        if node.kind == "program_write" && !dry && !envelope.write.as_ref().is_some_and(|write| write.approved && write.node == node.id) {
            match prepare_program_write(node, &mut envelope).and_then(|message|
                message.map(|message| pause_message(&ctx, &run_id, node, seq, &envelope, Some(&node.id), &message)).transpose()) {
                Ok(Some(())) => {
                    status = "waiting";
                    break;
                }
                Ok(None) => skip_write = true,
                Err(error) => {
                    let _ = step_finish(&ctx, &run_id, seq, "error", &json!({}), Some(&error.1));
                    status = "error";
                    failure = Some(error.1);
                    break;
                }
            }
        }

        let limit = match node.kind.as_str() {
            "agent" => AGENT_TIMEOUT,
            "source" | "program_each" | "program_data" => CMS_STEP_TIMEOUT,
            _ => STEP_TIMEOUT,
        };
        let next = plan.next(&node.id, None);
        let outcome = if skip_write {
            Ok(Ok(None))
        } else {
            let step = execute(&ctx, &run_id, node, next, &mut envelope, dry, &mut prefetch);
            if node.kind == "program_write" {
                // The admin API request and readback own their deadlines and record the resulting audit.
                Ok(step.await)
            } else {
                tokio::time::timeout_at(deadline.min(Instant::now() + limit), step).await
            }
        };
        match outcome {
            Ok(Ok(port)) => {
                envelope.outputs.insert(&node.id, node_output(&envelope));
                if serde_json::to_vec(&envelope.outputs)
                    .map_or(true, |value| value.len() > ENVELOPE_LIMIT)
                {
                    let message = "Выходы нод слишком объёмные. Сократите исходные данные.";
                    let _ = step_finish(&ctx, &run_id, seq, "error", &json!({}), Some(message));
                    envelope.outputs.nodes.remove(&node.id);
                    envelope.outputs.discard_unused();
                    status = "error";
                    failure = Some(message.into());
                    break;
                }
                let output = step_output(node, &envelope, port);
                let _ = step_finish(&ctx, &run_id, seq, "done", &output, None);
                current = match port {
                    Some(port) => plan.next_id(&node.id, Some(port)),
                    None => plan.next_id(&node.id, None),
                };
                if port.is_some() && current.is_none() {
                    let label = port.unwrap_or_default();
                    push_log(
                        &mut envelope,
                        format!("ветка «{label}» не подключена — прогон закончен"),
                    );
                }
                if current.is_none() {
                    current = batch_next(&envelope);
                }
                if let Some(next) = current.as_deref() {
                    persist_progress(&ctx, &run_id, next, &envelope);
                }
            }
            Ok(Err(error)) => {
                let _ = step_finish(&ctx, &run_id, seq, "error", &json!({}), Some(&error.1));
                status = "error";
                failure = Some(error.1);
                break;
            }
            Err(_) => {
                let message = if Instant::now() >= deadline {
                    "Прогон превысил лимит времени"
                } else {
                    match node.kind.as_str() {
                        "agent" => "Агент не уложился в 10 минут",
                        "source" | "program_each" | "program_data" => "Не удалось дождаться ответа админки. Попробуйте позже.",
                        _ => "Шаг выполнялся дольше минуты",
                    }
                };
                let _ = step_finish(&ctx, &run_id, seq, "error", &json!({}), Some(message));
                status = "error";
                failure = Some(message.into());
                break;
            }
        }
    }
    if status == "waiting" {
        if !prefetch.queued.is_empty() && !handle.cancel.load(Ordering::Relaxed) {
            prefetch.current = None;
            let expires = Instant::now() + PAUSED_PREFETCH_TTL;
            *saved_prefetch = Some(PausedProgramPrefetch { expires, prefetch });
            let saved = Arc::downgrade(&handle.prefetch);
            tokio::spawn(async move {
                tokio::time::sleep_until(expires).await;
                if let Some(saved) = saved.upgrade() {
                    let mut state = saved.lock().await;
                    if state.as_ref().is_some_and(|state| state.expires <= Instant::now()) {
                        state.take();
                    }
                }
            });
        }
        broadcast(&ctx, &handle, &run_id);
        return;
    }
    drop(prefetch);
    persist(&ctx, &run_id, status, None, &envelope, failure.as_deref());
    if let Ok(connection) = ctx.store.connection() {
        let _ = connection.execute(
            "UPDATE runs SET finished=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1",
            [&run_id],
        );
    }
    // Прогон закончился (успехом, ошибкой или отменой) — лишние шаги больше не нужны.
    prune_run_steps(&ctx, &run_id);
    broadcast(&ctx, &handle, &run_id);
}

fn persist_progress(ctx: &Ctx, run_id: &str, next: &str, envelope: &Envelope) {
    let progress = json!({
        "text": take_chars(&envelope.text, STORE_PREVIEW),
        "files": envelope.files,
    });
    if let Ok(connection) = ctx.store.connection() {
        let _ = connection.execute(
            "UPDATE runs SET envelope=?2, cursor=?3 WHERE id=?1 AND status='running'",
            rusqlite::params![run_id, progress.to_string(), next],
        );
    }
}

/// Store the final result after the engine stops.
fn persist(
    ctx: &Ctx,
    run_id: &str,
    status: &str,
    cursor: Option<&str>,
    envelope: &Envelope,
    error: Option<&str>,
) {
    let Ok(connection) = ctx.store.connection() else {
        return;
    };
    let snapshot = stored_envelope(envelope);
    let stored = serde_json::to_string(&snapshot).unwrap_or_else(|_| "null".into());
    let _ = connection.execute(
        "UPDATE runs SET status=?2, envelope=?3, cursor=?4, error=?5 WHERE id=?1",
        rusqlite::params![run_id, status, stored, cursor, error],
    );
}

async fn execute(
    ctx: &Ctx,
    run_id: &str,
    node: &Node,
    next: Option<&Node>,
    envelope: &mut Envelope,
    dry: bool,
    prefetch: &mut ProgramPrefetch,
) -> Result<Option<&'static str>> {
    match node.kind.as_str() {
        "source" => source(ctx, &node.config, envelope, prefetch).await?,
        "program_each" => each_program(ctx, node, envelope, dry, prefetch).await?,
        "program_data" => {
            let prefetched = prefetch.details().await;
            read_program_details(ctx, envelope, ProgramDataScope::from_node(node), prefetched).await?;
        }
        "program_write" => apply_program_write(ctx, envelope, dry).await?,
        "template" => template(&node.config, envelope)?,
        "variables" => set_variables(&node.config, envelope)?,
        "agent" => {
            agent(
                ctx,
                &node.config,
                agent_task(&node.config, next),
                envelope,
                dry,
            )
            .await?
        }
        "photo" => photo(ctx, &node.config, envelope).await?,
        "draft" => push_log(envelope, "Устаревший шаг сохранения черновика пропущен".into()),
        "export" => export(ctx, run_id, &node.config, envelope, dry)?,
        "condition" => return Ok(Some(condition(&node.config, envelope)?)),
        "approval" => return Err(Error::bad("Подтверждение обрабатывается движком")),
        other => return Err(Error::bad(format!("Неизвестная нода сценария: {other}"))),
    }
    Ok(None)
}

async fn source(ctx: &Ctx, config: &Value, envelope: &mut Envelope, prefetch: &mut ProgramPrefetch) -> Result<()> {
    match config["from"].as_str().unwrap_or("cms") {
        "cms" => {
            let catalog = program_catalog(ctx, &["excursion","tour"]).await?;
            let rows: Vec<_> = catalog.iter().map(|(name,target)| json!({"name":name,"id":target.id,"kind":target.kind})).collect();
            envelope.text = serde_json::to_string(&rows).map_err(Error::internal)?;
            envelope.meta = json!({"kind":"cms"});
            push_log(envelope, format!("Админка: загружено программ — {}", catalog.len()));
            if envelope.text.len() > TEXT_LIMIT {
                return Err(Error::bad("Каталог админки слишком большой для конверта сценария"));
            }
            prefetch.catalog = Some(catalog);
        }
        "text" => {
            envelope.text = config["text"].as_str().unwrap_or_default().to_owned();
            envelope.meta = json!({"kind":"text"});
        }
        "draft" => {
            let id = config["draftId"]
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| Error::bad("У источника не выбран черновик"))?;
            let draft = ctx.store.get(id)?;
            let mut text = String::new();
            collect_text(&draft.body, "", &mut text);
            envelope.meta = json!({
                "kind": draft.kind,
                "draftId": draft.id,
                "name": draft.title
            });
            envelope.text = text;
            push_log(envelope, format!("источник: черновик «{}»", draft.title));
        }
        "program" => {
            let kind = config["kind"].as_str().unwrap_or("excursion");
            let id = config["id"]
                .as_u64()
                .ok_or_else(|| Error::bad("У источника не указан ID программы"))?;
            let data = ctx.cms.scenario_program(kind, id, prefetch.site_url).await?;
            set_program(&ProgramRef { kind:kind.into(), id }, envelope, data);
        }
        other => return Err(Error::bad(format!("Неизвестный источник: {other}"))),
    }
    if envelope.text.len() > TEXT_LIMIT {
        envelope.text = take_chars(&envelope.text, TEXT_LIMIT);
    }
    Ok(())
}

fn set_program(target: &ProgramRef, envelope: &mut Envelope, data: Value) {
    let kind = target.kind.as_str();
    let id = target.id;
    let entity = &data["entity"];
    let name = entity["name"].as_str().unwrap_or_default().to_owned();
    let mut text = String::new();
    for key in ["shortDescription", "description"] {
        if let Some(value) = entity[key]
            .as_str()
            .filter(|value| !value.trim().is_empty())
        {
            text.push_str(&materials::plain_text(value));
            text.push_str("\n\n");
        }
    }
    if let Some(days) = entity["programByDays"].as_array() {
        text.push_str("Программа по дням:\n");
        for (position, day) in days.iter().enumerate() {
            if let Some(day) = day.as_str() {
                text.push_str(&format!(
                    "{}. {}\n",
                    position + 1,
                    materials::plain_text(day)
                ));
            }
        }
    }
    envelope.meta = json!({"kind": kind, "programId": id, "name": name});
    envelope.meta["siteUrl"] = data["siteUrl"].clone();
    envelope.program_details = Value::Null;
    envelope.html = entity["description"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    envelope.text = text;
    push_log(envelope, format!("источник: программа #{id} «{name}»"));
    envelope.program = entity.clone();
    envelope.text = take_chars(&envelope.text, TEXT_LIMIT);
}

async fn read_program_details(
    ctx: &Ctx,
    envelope: &mut Envelope,
    scope: ProgramDataScope,
    prefetched: Option<Result<Map<String, Value>>>,
) -> Result<()> {
    let kind = envelope.meta["kind"].as_str().filter(|kind| ["tour", "excursion"].contains(kind))
        .filter(|_| envelope.program.is_object())
        .ok_or_else(|| Error::bad("Перед чтением данных загрузите карточку через «Перебор программ»"))?;
    let data = match prefetched {
        Some(result) => result?,
        None => scope.read(&ctx.cms, kind, &envelope.program).await?,
    };
    let mut read = Vec::new();
    for (key, label) in [("photos", "фото"), if kind == "tour" { ("schedules", "расписаний") } else { ("routes", "маршрутов") }] {
        if let Some(rows) = data.get(key).and_then(Value::as_array) {
            read.push(format!("{label} — {}", rows.len()));
        }
    }
    for (key, rows) in data {
        envelope.program_details[&key] = rows;
    }
    push_log(envelope, format!("Данные программы · {}", read.join(", ")));
    Ok(())
}

fn batch_next(envelope: &Envelope) -> Option<String> {
    envelope.batch.as_ref().filter(|batch| !batch.pending.is_empty()).map(|batch| batch.node.clone())
}

fn response_json(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix("```json").or_else(|| text.strip_prefix("```"))
        .and_then(|text| text.strip_suffix("```")).map(str::trim).unwrap_or(text)
}

fn normalized_name(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

async fn program_catalog(ctx: &Ctx, kinds: &[&str]) -> Result<ProgramCatalog> {
    let mut catalog = Vec::new();
    for kind in kinds {
        let list = ctx.cms.list(kind).await?;
        for row in list.as_array().into_iter().flatten() {
            if let (Some(name), Some(id)) = (row["name"].as_str(), crate::cms::id_value(&row["id"])) {
                catalog.push((name.to_owned(), ProgramRef {kind:(*kind).into(),id}));
            }
        }
    }
    Ok(catalog)
}

async fn each_program(ctx: &Ctx, node: &Node, envelope: &mut Envelope, dry: bool, prefetch: &mut ProgramPrefetch) -> Result<()> {
    let mut batch = if let Some(batch) = envelope.batch.take().filter(|batch| batch.node == node.id) {
        batch
    } else {
        let kinds: &[&str] = match node.config["kind"].as_str() {
            Some("excursion") => &["excursion"],
            Some("tour") => &["tour"],
            _ => &["excursion", "tour"],
        };
        let catalog = match prefetch.catalog.take() {
            Some(mut catalog) => {
                catalog.retain(|(_, target)| kinds.contains(&target.kind.as_str()));
                catalog
            }
            None => program_catalog(ctx, kinds).await?,
        };
        let mut pending = VecDeque::new();
        let mut seen = HashSet::new();
        if node.config["selection"] == "catalog" {
            for (_, target) in catalog {
                if seen.insert((target.kind.clone(), target.id)) {
                    pending.push_back(target);
                }
            }
        } else {
            let source = render(node.config["names"].as_str().unwrap_or("{{ text }}"), &fields(envelope));
            if dry && source.contains("[dry-run]") {
                return Err(Error::bad("Для холостого перебора укажите названия напрямую. В холостом режиме агент не запускается."));
            }
            let source = response_json(&source);
            let names = if source.starts_with('[') {
                serde_json::from_str::<Vec<String>>(source).map_err(|_| Error::bad("Ожидался JSON-массив названий программ"))?
            } else {
                source.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect()
            };
            if names.is_empty() { return Err(Error::bad("Нет названий для поиска программ")); }
            let mut index: HashMap<String, Vec<ProgramRef>> = HashMap::new();
            for (name, target) in catalog {
                index.entry(normalized_name(&name)).or_default().push(target);
            }
            for name in names {
                match index.get(&normalized_name(&name)).map(Vec::as_slice) {
                    Some([target]) => {
                        if seen.insert((target.kind.clone(),target.id)) { pending.push_back(target.clone()); }
                    }
                    Some(_) => return Err(Error::bad(format!("Несколько карточек с названием «{name}». Уточните тип или выберите карточку по ID."))),
                    None => return Err(Error::bad(format!("Программа «{name}» не найдена в админке"))),
                }
            }
        }
        Box::new(ProgramBatch {node:node.id.clone(),pending,seed:envelope.clone()})
    };
    let target = batch.pending.pop_front().ok_or_else(|| Error::bad("Нет программ для перебора"))?;
    let files = std::mem::take(&mut envelope.files);
    let log = std::mem::take(&mut envelope.log);
    *envelope = batch.seed.clone();
    envelope.files = files;
    envelope.log = log;
    let data = prefetch.card(&ctx.cms, &target, &batch.pending).await?;
    set_program(&target, envelope, data);
    envelope.batch = Some(batch);
    Ok(())
}

fn prepare_program_write(node: &Node, envelope: &mut Envelope) -> Result<Option<String>> {
    let kind = envelope.meta["kind"].as_str().filter(|kind| ["tour","excursion"].contains(kind))
        .ok_or_else(|| Error::bad("Сначала загрузите карточку админки в сценарий"))?;
    let id = envelope.meta["programId"].as_u64().ok_or_else(|| Error::bad("У карточки админки нет ID"))?;
    let base = envelope.program.as_object().filter(|entity| entity.get("id").and_then(crate::cms::id_value) == Some(id))
        .ok_or_else(|| Error::bad("Нет исходного снимка карточки админки"))?.clone();
    let title = base.get("name").and_then(Value::as_str).unwrap_or_default();
    let (message, changes) = if node.config["operation"] == "delete" {
        (format!("Удалить карточку «{title}» ({kind}/{id}) из админки?"), None)
    } else {
        let rendered = render(node.config["changes"].as_str().unwrap_or("{{ text }}"), &fields(envelope));
        let mut changes: serde_json::Map<String, Value> = serde_json::from_str(response_json(&rendered))
            .map_err(|_| Error::bad("Ожидался JSON-объект с правками админки"))?;
        if changes.len() == 1 && changes.contains_key("fields") {
            changes = serde_json::from_value(changes.remove("fields").unwrap_or_default())
                .map_err(|_| Error::bad("Поле fields должно содержать объект правок"))?;
        }
        crate::cms::validate_program_fields(kind, &changes)?;
        changes.retain(|key,value| base.get(key) != Some(value));
        if changes.is_empty() {
            push_log(envelope, format!("Админка: поля карточки {kind}/{id} уже совпадают"));
            return Ok(None);
        }
        let diff: Vec<_> = changes.iter().map(|(key, value)| json!({
            "поле":key, "было":base.get(key), "станет":value
        })).collect();
        (format!("Обновить карточку «{title}» ({kind}/{id})?\n{}", serde_json::to_string_pretty(&diff).unwrap_or_default()), Some(changes))
    };
    envelope.write = Some(ProgramWrite {node:node.id.clone(),target:ProgramRef {kind:kind.into(),id},base,changes,approved:false});
    Ok(Some(message))
}

async fn apply_program_write(ctx: &Ctx, envelope: &mut Envelope, dry: bool) -> Result<()> {
    if dry {
        push_log(envelope,"Админка: запись пропущена в холостом прогоне".into());
        return Ok(());
    }
    let write = envelope.write.take().filter(|write| write.approved)
        .ok_or_else(|| Error::bad("Нет подтверждения записи в админке"))?;
    let ProgramRef {kind,id} = write.target;
    let result = if let Some(changes) = write.changes {
        envelope.program = ctx.cms.update_program_checked(&ctx.store, &kind, id, Update {base:write.base,changes}).await?;
        envelope.meta["name"] = envelope.program["name"].clone();
        format!("Админка: карточка {kind}/{id} обновлена")
    } else {
        ctx.cms.delete_program_checked(&ctx.store, &kind, id, Confirm {confirm:format!("{kind}/{id}")}, Some(&write.base)).await?;
        envelope.program = Value::Null;
        format!("Админка: карточка {kind}/{id} удалена")
    };
    envelope.text = result.clone();
    push_log(envelope,result);
    Ok(())
}

fn template(config: &Value, envelope: &mut Envelope) -> Result<()> {
    let target = config["target"].as_str().unwrap_or("instruction");
    let source = config["template"]
        .as_str()
        .ok_or_else(|| Error::bad("У шаблона нет содержимого"))?;
    let rendered = render(source, &fields(envelope));
    match target {
        "instruction" => envelope.prompt = rendered.clone(),
        "text" => envelope.text = rendered.clone(),
        "html" => envelope.html = materials::sanitize_html(&rendered),
        "title" => {
            if !envelope.meta.is_object() {
                envelope.meta = json!({});
            }
            envelope.meta["title"] = json!(rendered);
        }
        other => return Err(Error::bad(format!("Неизвестное поле шаблона: {other}"))),
    }
    push_log(
        envelope,
        format!("шаблон → {target}: {} знаков", rendered.chars().count()),
    );
    Ok(())
}

fn variable_values(config: &Value) -> Result<&serde_json::Map<String, Value>> {
    let values = config["values"]
        .as_object()
        .filter(|values| !values.is_empty() && values.len() <= 12)
        .ok_or_else(|| Error::bad("Укажите от 1 до 12 переменных"))?;
    for (name, value) in values {
        let mut chars = name.bytes();
        if name.len() > 48
            || !chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
            || !chars.all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || !value.is_string()
        {
            return Err(Error::bad(
                "Имя переменной должно начинаться с латинской буквы или _ и содержать только латинские буквы, цифры и _",
            ));
        }
    }
    Ok(values)
}

fn set_variables(config: &Value, envelope: &mut Envelope) -> Result<()> {
    let values = variable_values(config)?;
    let input = fields(envelope);
    for (name, value) in values {
        envelope.vars.insert(
            name.clone(),
            take_chars(
                &render(value.as_str().unwrap_or_default(), &input),
                STORE_PREVIEW,
            ),
        );
    }
    push_log(
        envelope,
        format!(
            "переменные: {}",
            values.keys().cloned().collect::<Vec<_>>().join(", ")
        ),
    );
    Ok(())
}

fn agent_input(config: &Value, envelope: &Envelope) -> (String, String) {
    let data = fields(envelope);
    let configured = |key: &str| {
        config[key]
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .map(|template| render(template, &data))
    };
    let mut instruction = configured("instruction")
        .filter(|value| !value.trim().is_empty())
        .or_else(|| (!envelope.prompt.trim().is_empty()).then(|| envelope.prompt.clone()))
        .unwrap_or_else(|| {
            "Обработай исходные материалы по правилам редакции и верни готовый текст.".into()
        });
    let mut context = configured("context").unwrap_or_else(|| envelope.text.clone());
    instruction.truncate(instruction.floor_char_boundary(16_000));
    context.truncate(context.floor_char_boundary(180_000));
    (instruction, context)
}

fn agent_task<'a>(config: &'a Value, next: Option<&Node>) -> &'a str {
    match config["taskKind"].as_str().unwrap_or("auto") {
        "auto"
            if next.is_some_and(|node| {
                node.kind == "photo"
                    && node.config["query"].as_str().is_some_and(|query| {
                        query.trim() == "{{ text }}" || query.trim() == "{{text}}"
                    })
                    && matches!(node.config["source"].as_str(), Some("commons" | "pexels"))
            }) =>
        {
            "photo_query"
        }
        "auto" if next.is_some_and(|node| node.kind == "program_each") => "program_names",
        "auto" if next.is_some_and(|node| node.kind == "program_write"
            && node.config["operation"] == "update") => "program_changes",
        "auto" | "program" => "program_text",
        other => other,
    }
}

async fn agent(
    ctx: &Ctx,
    config: &Value,
    task: &str,
    envelope: &mut Envelope,
    dry: bool,
) -> Result<()> {
    let provider = config["agent"].as_str().unwrap_or("codex");
    let (instruction, context) = agent_input(config, envelope);
    if dry {
        envelope.text = format!("[dry-run] {instruction}");
        push_log(envelope, "агент: пропущен в сухом режиме".into());
        return Ok(());
    }
    let started = std::time::Instant::now();
    let answer = ctx
        .agents
        .ask(
            provider,
            task,
            &instruction,
            &context,
            config["model"].as_str(),
        )
        .await?;
    envelope.text = if task == "photo_query" {
        take_chars(answer.trim(), 160)
    } else {
        take_chars(&answer, TEXT_LIMIT)
    };
    push_log(
        envelope,
        format!(
            "агент {provider}: {} знаков за {} с",
            envelope.text.chars().count(),
            started.elapsed().as_secs()
        ),
    );
    Ok(())
}

/// Условие решает, по какому выходу идти дальше. Возвращает имя порта.
fn condition_fields() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        ("program.name", "Название программы", "text"),
        ("program.description", "Описание", "text"),
        ("program.shortDescription", "Краткое описание", "text"),
        ("program.tagsId.*", "Теги · ID тега", "number"),
        ("program.priceFrom", "Цена от, ₽", "number"),
        ("program.photosCount", "Фото в карточке, шт.", "number"),
        ("program.productCard", "Текст карточки продукта", "text"),
        ("program.extraPay", "Дополнительные расходы тура", "text"),
        ("program.programFile", "Файл программы тура", "text"),
        ("program.comment", "Комментарий к карточке", "text"),
        ("program.seo.title", "SEO · заголовок", "text"),
        ("program.seo.h1", "SEO · H1", "text"),
        ("program.seo.description", "SEO · описание", "text"),
        ("program.seo.keywords", "SEO · ключевые слова", "text"),
        ("program.programByDays", "Программа по дням", "text"),
        ("program.daysCount", "Заполненных дней, шт.", "number"),
        ("program.duration", "Продолжительность", "text"),
        ("program.isActive", "Опубликована", "bool"),
        ("program.isArchive", "В архиве", "bool"),
        ("programDetails.photos.*.meta.title", "Фото · заголовок", "text"),
        ("programDetails.photos.*.meta.alt", "Фото · alt", "text"),
        ("programDetails.photos.*.meta.source", "Фото · источник", "text"),
        ("programDetails.photos.*.meta.sourcePublic", "Фото · отображаемый источник", "text"),
        ("programDetails.photos.*.meta.uploader", "Фото · кто загрузил", "text"),
        ("programDetails.photos.*.isActive", "Фото · активно", "bool"),
        ("programDetails.photos.*.isShowOnPage", "Фото · показывается на странице", "bool"),
        ("programDetails.routes.*.description", "Маршрут экскурсии · описание", "text"),
        ("programDetails.routes.*.duration", "Маршрут экскурсии · длительность", "text"),
        ("programDetails.routes.*.extraPay", "Маршрут экскурсии · доплаты", "text"),
        ("programDetails.schedules.*.dates.*.date", "Расписание тура · дата", "text"),
        ("programDetails.schedules.*.prices.*.value", "Расписание тура · цена тарифа", "number"),
        ("meta.kind", "Тип материала", "text"),
        ("meta.name", "Название из цепочки", "text"),
        ("text", "Текст на входе ноды", "text"),
        ("text.length", "Длина текста на входе", "number"),
        ("photos.count", "Фото из предыдущих нод, шт.", "number"),
    ]
}

const CONDITION_OPERATORS: &[(&str,&str,&[&str])] = &[
    ("not_empty","заполнено",&["text","number","bool"]),
    ("empty","не заполнено",&["text","number","bool"]),
    ("gt","больше",&["number"]),
    ("gte","не меньше",&["number"]),
    ("lt","меньше",&["number"]),
    ("lte","не больше",&["number"]),
    ("eq","равно",&["number"]),
    ("ne","не равно",&["number"]),
    ("contains","содержит",&["text"]),
    ("contains_any","содержит хотя бы один фрагмент (через запятую)",&["text"]),
    ("not_contains","не содержит",&["text"]),
    ("equals","совпадает",&["text"]),
    ("not_equals","не совпадает",&["text"]),
    ("yes","да",&["bool"]),
    ("no","нет",&["bool"]),
];

fn condition_operators() -> Vec<Value> {
    CONDITION_OPERATORS.iter().flat_map(|(value,label,kinds)| [
        json!({"value":value,"label":label,"when":{"field":condition_fields().iter()
            .filter_map(|(field,_,kind)| kinds.contains(kind).then_some(field)).collect::<Vec<_>>()}}),
        json!({"value":value,"label":label,"when":{"field":"custom","valueType":kinds}}),
    ]).collect()
}

fn condition_field(config: &Value) -> Result<(&str, &str)> {
    let field = config["field"].as_str().unwrap_or("text.length");
    if field == "custom" {
        let path = config["path"].as_str().unwrap_or_default().trim();
        let valid = path.len() <= 240 && path.split_once('.').is_some_and(|(root, tail)| {
            matches!(root, "program" | "programDetails") && tail.split('.').all(|part| {
                part == "*" || (!part.is_empty() && part.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c,b'_' | b'-')))
            })
        });
        if !valid {
            return Err(Error::bad("Укажите путь к полю начиная с program или programDetails"));
        }
        let kind = config["valueType"].as_str().unwrap_or("text");
        if !matches!(kind, "text" | "number" | "bool") {
            return Err(Error::bad("Выберите тип значения поля"));
        }
        return Ok((path, kind));
    }
    condition_fields().iter().find_map(|(key,_,kind)| (*key == field).then_some((field,*kind)))
        .ok_or_else(|| Error::bad("У условия не выбрано, что проверять"))
}

fn supports_condition(kind: &str, op: &str) -> bool {
    CONDITION_OPERATORS.iter().any(|(value,_,kinds)| *value == op && kinds.contains(&kind))
}

fn numeric_condition(op: &str) -> bool {
    matches!(op, "gt" | "gte" | "lt" | "lte" | "eq" | "ne")
}

fn condition_number(value: &str) -> Option<f64> {
    value.trim().replace(',', ".").parse::<f64>().ok().filter(|number| number.is_finite())
}

fn condition(config: &Value, envelope: &mut Envelope) -> Result<&'static str> {
    let (field, kind) = condition_field(config)?;
    let op = config["op"].as_str().unwrap_or("gt");
    if !supports_condition(kind, op) {
        return Err(Error::bad("Сравнение не подходит для поля"));
    }
    let expected = config["value"].as_str().unwrap_or_default();
    let expected = if expected.contains("{{") {
        render(expected, &fields(envelope))
    } else {
        expected.to_owned()
    };
    let card = &envelope.program;
    if field.starts_with("program.") && !card.is_object() {
        return Err(Error::bad("Перед условием загрузите карточку через «Перебор программ»"));
    }
    let details_path = field.strip_prefix("programDetails.");
    if let Some((collection, _)) = details_path.map(|path| path.split_once('.').unwrap_or((path, "")))
        && envelope.program_details.get(collection).is_none()
    {
        return Err(Error::bad("Перед условием загрузите нужный раздел через ноду «Данные программы»"));
    }
    let plain = |value: &Value| materials::plain_text(value.as_str().unwrap_or_default()).trim().to_owned();
    let days = || card["programByDays"].as_array().into_iter().flatten()
        .map(plain).filter(|day| !day.is_empty());
    let actual = match field {
        "program.programByDays" => json!(days().collect::<Vec<_>>().join("\n")),
        "program.daysCount" => json!(days().count()),
        "program.photosCount" => json!(card["photosId"].as_array().map_or(0, Vec::len)),
        "program.priceFrom" => json!(card["priceFrom"].as_f64()
            .or_else(|| card["priceFrom"].as_str().and_then(condition_number))),
        "program.description" | "program.shortDescription" | "program.productCard" => json!(plain(&card[&field[8..]])),
        "text.length" => json!(envelope.text.chars().count()),
        "photos.count" => json!(envelope.photos.len()),
        "text" => json!(envelope.text),
        _ => Value::Null,
    };
    let expected = expected.trim().to_lowercase();
    let fragments: Vec<_> = if op == "contains_any" {
        let fragments: Vec<_> = expected.split(',').map(str::trim).filter(|fragment| !fragment.is_empty()).collect();
        if fragments.is_empty() {
            return Err(Error::bad("Укажите хотя бы один фрагмент для поиска"));
        }
        fragments
    } else {
        Vec::new()
    };
    let number = if numeric_condition(op) {
        Some(condition_number(&expected).ok_or_else(|| Error::bad("В условии нужно числовое значение"))?)
    } else {
        if matches!(op, "contains" | "not_contains" | "equals" | "not_equals") && expected.is_empty() {
            return Err(Error::bad("Значение для сравнения пустое"));
        }
        None
    };
    let compare = |actual: &Value| {
        let filled = match actual {
            _ if matches!(field, "program.photosCount" | "program.daysCount") => actual.as_u64().is_some_and(|count| count > 0),
            Value::Null => false,
            Value::String(text) => !text.trim().is_empty(),
            Value::Array(values) => !values.is_empty(),
            Value::Object(entries) => !entries.is_empty(),
            _ => true,
        };
        match op {
            "empty" => !filled,
            "not_empty" => filled,
            "yes" => actual.as_bool() == Some(true),
            "no" => actual.as_bool() == Some(false),
            _ if let Some(right) = number => actual.as_f64().or_else(|| actual.as_str().and_then(condition_number)).is_some_and(|left| match op {
                "gt" => left > right,
                "gte" => left >= right,
                "lt" => left < right,
                "lte" => left <= right,
                "eq" => (left - right).abs() < f64::EPSILON,
                _ => (left - right).abs() >= f64::EPSILON,
            }),
            _ => {
                let left = actual.as_str().unwrap_or_default().trim().to_lowercase();
                match op {
                    "contains" => left.contains(&expected),
                    "contains_any" => fragments.iter().any(|fragment| left.contains(fragment)),
                    "not_contains" => !left.contains(&expected),
                    "equals" => left == expected,
                    _ => left != expected,
                }
            }
        }
    };
    let mut values = Vec::new();
    let (root, path) = field.split_once('.').unwrap_or((field, ""));
    match (root, path) {
        ("programDetails", _) => condition_values(&envelope.program_details, &path.split('.').collect::<Vec<_>>(), None, &mut values),
        ("program", _) if config["field"] == "custom" || !matches!(path,
            "programByDays" | "daysCount" | "photosCount" | "priceFrom" | "description" | "shortDescription" | "productCard") =>
            condition_values(card, &path.split('.').collect::<Vec<_>>(), None, &mut values),
        ("meta", "kind" | "name") => values.push((&envelope.meta[path], None)),
        _ => values.push((&actual, None)),
    }
    let mut matched = 0;
    let mut ids = Vec::new();
    for (value, id) in &values {
        if compare(value) {
            matched += 1;
            if let Some(id) = id { ids.push(*id); }
        }
    }
    let collection = field.split('.').any(|part| part == "*");
    let verdict = match config["quantifier"].as_str().filter(|_| collection) {
        Some("all") => !values.is_empty() && matched == values.len(),
        Some("none") => matched == 0,
        _ => matched > 0,
    };
    ids.sort_unstable();
    ids.dedup();
    envelope.condition_result = json!({"field":field,"checked":values.len(),"matched":matched,"ids":ids,"result":verdict});
    let port = if verdict { "true" } else { "false" };
    let label = condition_fields().iter().find(|(key,_,_)| *key == field).map_or(field, |(_,label,_)| *label);
    let comparison = CONDITION_OPERATORS.iter().find(|(key,_,_)| *key == op).map_or(op, |(_,label,_)| *label);
    let summary = if collection { format!(" · совпало {matched} из {}", values.len()) } else { String::new() };
    push_log(envelope, format!("Условие: {label} {comparison} {expected} → {}{summary}", if verdict {"да"} else {"нет"}));
    Ok(port)
}

fn condition_values<'a>(value: &'a Value, path: &[&str], id: Option<u64>, out: &mut Vec<(&'a Value, Option<u64>)>) {
    let Some((part, tail)) = path.split_first() else {
        out.push((value,id));
        return;
    };
    if *part == "*" {
        for item in value.as_array().into_iter().flatten() {
            let item_id = item.get("id").and_then(crate::cms::id_value).or(id);
            condition_values(item, tail, item_id, out);
        }
    } else {
        condition_values(walk(value, part).unwrap_or(&Value::Null), tail, id, out);
    }
}

async fn photo(ctx: &Ctx, config: &Value, envelope: &mut Envelope) -> Result<()> {
    let limit = (config["limit"].as_u64().unwrap_or(6) as usize).clamp(1, MAX_PHOTOS);
    match config["source"].as_str().unwrap_or("commons") {
        source @ ("commons" | "pexels") => {
            let query = render(
                config["query"].as_str().unwrap_or_default(),
                &fields(envelope),
            );
            let query = query.trim();
            if query.is_empty() {
                return Err(Error::bad("У ноды фото пустой запрос"));
            }
            let platform = config["platform"].as_str().unwrap_or("site");
            let found = crate::photos::search(query, platform, source).await?;
            let mut photos = Vec::new();
            for item in found.into_iter().take(limit) {
                photos.push(serde_json::to_value(item).map_err(Error::internal)?);
            }
            let count = photos.len();
            envelope.photos = photos;
            push_log(envelope, format!("фото: «{query}» — {count} шт."));
        }
        "unsplash" => {
            envelope.photos = config["photos"]
                .as_array()
                .into_iter()
                .flatten()
                .take(limit)
                .cloned()
                .collect();
            push_log(
                envelope,
                format!(
                    "фото: выбранные кадры Unsplash — {} шт.",
                    envelope.photos.len()
                ),
            );
        }
        "local" => {
            let photos = local_photos(&ctx.data, limit);
            let count = photos.len();
            envelope.photos = photos;
            push_log(envelope, format!("фото: локальные загрузки — {count} шт."));
        }
        other => return Err(Error::bad(format!("Неизвестный источник фото: {other}"))),
    }
    Ok(())
}

/// Локальные фото: последние загруженные файлы из каталога изображений.
fn local_photos(data: &Path, limit: usize) -> Vec<Value> {
    let directory = data.join("images");
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files: Vec<(std::time::SystemTime, String)> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            let extension = name.rsplit('.').next()?.to_lowercase();
            if !["jpg", "jpeg", "png", "webp", "gif"].contains(&extension.as_str()) {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, name))
        })
        .collect();
    files.sort_by(|left, right| right.0.cmp(&left.0));
    files
        .into_iter()
        .take(limit)
        .map(|(_, name)| {
            json!({
                "id": name,
                "title": name,
                "url": format!("/media/{name}"),
                "thumbnail": format!("/media/{name}"),
                "source": "local",
                "license": ""
            })
        })
        .collect()
}

fn export(
    ctx: &Ctx,
    run_id: &str,
    config: &Value,
    envelope: &mut Envelope,
    dry: bool,
) -> Result<()> {
    let format = config["format"].as_str().unwrap_or("md");
    let fields = fields(envelope);
    const TITLE_FALLBACK: &str = "Материал";
    let title = {
        let rendered = render(config["filename"].as_str().unwrap_or_default(), &fields);
        let name = if rendered.trim().is_empty() {
            envelope.meta["name"].as_str().unwrap_or(TITLE_FALLBACK)
        } else {
            rendered.trim()
        };
        take_chars(name, 120)
    };
    let mut filename = safe_filename(&title, format);
    if format == "csv" {
        return export_program_csv(&ctx.data, run_id, &filename, &config["csvColumns"], &fields, envelope, dry);
    }
    let body = match format {
        "md" => format!("# {title}\n\n{}\n", envelope.text),
        "html" => {
            let html = if envelope.html.trim().is_empty() {
                materials::sanitize_html(&markdown_to_html(&envelope.text))
            } else {
                materials::sanitize_html(&envelope.html)
            };
            format!(
                "<!doctype html><html lang=\"ru\"><head><meta charset=\"utf-8\"><title>{title}</title></head><body><h1>{title}</h1>{html}</body></html>\n",
                title = escape_html(&title)
            )
        }
        "docx" => String::new(),
        other => return Err(Error::bad(format!("Неизвестный формат файла: {other}"))),
    };
    if dry {
        push_log(
            envelope,
            format!("файл «{filename}»: пропущен в сухом режиме"),
        );
        return Ok(());
    }
    let directory = ctx.data.join("exports").join(run_id);
    std::fs::create_dir_all(&directory).map_err(Error::internal)?;
    if directory.join(&filename).exists() {
        let stem = filename.trim_end_matches(&format!(".{format}")).to_owned();
        let mut number = 2;
        while directory.join(&filename).exists() {
            filename = format!("{stem}-{number}.{format}");
            number += 1;
        }
    }
    let path = directory.join(&filename);
    let bytes = if format == "docx" {
        docx_bytes(&title, &envelope.text)?
    } else {
        body.into_bytes()
    };
    let size = bytes.len();
    std::fs::write(&path, bytes).map_err(Error::internal)?;
    envelope.files.push(json!({
        "name": filename,
        "runId": run_id,
        "format": format,
        "size": size
    }));
    push_log(envelope, format!("файл сохранён: {filename} · {size} байт"));
    Ok(())
}

fn export_program_csv(data: &Path, run_id: &str, filename: &str, columns: &Value, fields: &Value, envelope: &mut Envelope, dry: bool) -> Result<()> {
    let id = envelope.meta["programId"].as_u64()
        .ok_or_else(|| Error::bad("Перед CSV загрузите карточку программы"))?;
    if dry {
        return Ok(());
    }
    let kind = match envelope.meta["kind"].as_str() {
        Some("excursion") => "Экскурсия",
        Some("tour") => "Тур",
        _ => return Err(Error::bad("Неизвестный тип программы")),
    };
    let name = envelope.program["name"].as_str().unwrap_or_default();
    let price = envelope.program["priceFrom"].as_f64()
        .or_else(|| envelope.program["priceFrom"].as_str().and_then(condition_number))
        .map(|price| price.to_string()).unwrap_or_default();
    let directory = data.join("exports").join(run_id);
    std::fs::create_dir_all(&directory).map_err(Error::internal)?;
    let mut file = std::fs::OpenOptions::new().create(true).read(true).append(true)
        .open(directory.join(filename)).map_err(Error::internal)?;
    let mut size = file.metadata().map_err(Error::internal)?.len();
    let mut header = "\u{feff}Тип,ID,Название,Цена от (₽)".to_owned();
    let mut row = format!("{kind},{id},{},{price}", csv_cell(name));
    for (name, value) in columns.as_object().into_iter().flatten() {
        header.push(',');
        header.push_str(&csv_cell(name));
        row.push(',');
        row.push_str(&csv_cell(&render(value.as_str().unwrap_or_default(), fields)));
    }
    header.push_str("\r\n");
    row.push_str("\r\n");
    if size == 0 {
        row.insert_str(0, &header);
    } else {
        use std::io::BufRead;
        let mut existing = String::new();
        std::io::BufReader::new(&file).read_line(&mut existing).map_err(Error::internal)?;
        if existing != header {
            return Err(Error::bad("У CSV с одинаковым именем должны совпадать колонки"));
        }
    }
    std::io::Write::write_all(&mut file, row.as_bytes()).map_err(Error::internal)?;
    size += row.len() as u64;
    if let Some(entry) = envelope.files.iter_mut().find(|entry| entry["runId"] == run_id && entry["name"] == filename) {
        entry["size"] = json!(size);
    } else {
        envelope.files.push(json!({"name":filename,"runId":run_id,"format":"csv","size":size}));
    }
    push_log(envelope, format!("CSV: добавлена программа #{id}"));
    Ok(())
}

fn csv_cell(value: &str) -> String {
    let prefix = if value.trim_start().starts_with(['=', '+', '-', '@']) { "'" } else { "" };
    format!("\"{prefix}{}\"", value.replace('"', "\"\""))
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn markdown_to_html(text: &str) -> String {
    let mut html = String::new();
    pulldown_cmark::html::push_html(&mut html, pulldown_cmark::Parser::new(text));
    html
}

/// Имя файла без каталогов и запрещённых знаков: пишем только в свой каталог.
fn safe_filename(title: &str, format: &str) -> String {
    let mut name = String::with_capacity(title.len());
    for symbol in title.chars() {
        match symbol {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\n' | '\r' | '\t' => {
                name.push('-');
            }
            other if other.is_control() => {}
            other => name.push(other),
        }
    }
    let name = name.trim().trim_matches('.').trim().to_owned();
    let name = if name.is_empty() {
        "material".to_owned()
    } else {
        name
    };
    let name = take_chars(&name, 90);
    format!("{name}.{format}")
}

/// Минимальный DOCX: заголовок и абзацы. Хватает, чтобы файл открылся в Word.
fn docx_bytes(title: &str, text: &str) -> Result<Vec<u8>> {
    let mut document = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>",
    );
    document.push_str(&docx_paragraph(title, true));
    for line in text.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            document.push_str("<w:p/>");
        } else {
            document.push_str(&docx_paragraph(line, false));
        }
    }
    document.push_str(
        "<w:sectPr><w:pgSz w:w=\"11906\" w:h=\"16838\"/><w:pgMar w:top=\"1134\" w:right=\"1134\" w:bottom=\"1134\" w:left=\"1134\"/></w:sectPr></w:body></w:document>",
    );
    let types = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/></Types>";
    let rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/></Relationships>";
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, content) in [
        ("[Content_Types].xml", types),
        ("_rels/.rels", rels),
        ("word/document.xml", document.as_str()),
    ] {
        zip.start_file(name, options).map_err(Error::internal)?;
        std::io::Write::write_all(&mut zip, content.as_bytes()).map_err(Error::internal)?;
    }
    let cursor = zip.finish().map_err(Error::internal)?;
    Ok(cursor.into_inner())
}

fn docx_paragraph(text: &str, bold: bool) -> String {
    let run_props = if bold {
        "<w:rPr><w:b/><w:sz w:val=\"32\"/></w:rPr>"
    } else {
        ""
    };
    format!(
        "<w:p><w:r>{run_props}<w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
        escape_html(text)
    )
}

/// Прогон встаёт на подтверждении: пишем вопрос и ждём решения человека.
fn pause(
    ctx: &Ctx,
    run_id: &str,
    node: &Node,
    seq: usize,
    envelope: &Envelope,
    next: Option<&str>,
) -> Result<()> {
    let rendered = render(
        node.config["message"].as_str().unwrap_or_default(),
        &fields(envelope),
    );
    let message = if rendered.trim().is_empty() {
        format!("Продолжить прогон после шага «{}»?", node_name(node))
    } else {
        rendered.trim().to_owned()
    };
    pause_message(ctx, run_id, node, seq, envelope, next, &message)
}

fn pause_message(ctx: &Ctx, run_id: &str, node: &Node, seq: usize, envelope: &Envelope, next: Option<&str>, message: &str) -> Result<()> {
    let checkpoint = serde_json::to_string(&step_envelope(envelope)).map_err(Error::internal)?;
    let mut connection = ctx.store.connection()?;
    let transaction = connection.transaction()?;
    transaction.execute(
        "INSERT INTO approvals (run_id,node_id,message,created) VALUES (?1,?2,?3,strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         ON CONFLICT(run_id,node_id) DO UPDATE SET message=?3, created=strftime('%Y-%m-%dT%H:%M:%fZ','now'), decided=NULL, decision=NULL",
        rusqlite::params![run_id, node.id, message],
    )?;
    transaction.execute(
        "UPDATE run_steps SET status='waiting', output=?3 WHERE run_id=?1 AND seq=?2 AND status='running'",
        rusqlite::params![run_id, seq as i64, json!({"text": message}).to_string()],
    )?;
    transaction.execute(
        "UPDATE runs SET status='waiting', envelope=?2, cursor=?3 WHERE id=?1",
        rusqlite::params![run_id, checkpoint, next],
    )?;
    transaction.commit()?;
    println!("Сценарии: прогон {run_id} ждёт подтверждения — {message}");
    Ok(())
}

fn step_start(ctx: &Ctx, run_id: &str, node: &Node, seq: usize, envelope: &Envelope) -> Result<()> {
    let input = step_input(envelope);
    ctx.store.connection()?.execute(
        "INSERT INTO run_steps (run_id,node_id,seq,status,input,started,node)
         VALUES (?1,?2,?3,'running',?4,strftime('%Y-%m-%dT%H:%M:%fZ','now'),?5)",
        rusqlite::params![run_id, node.id, seq as i64, input, json!({"type":node.kind,"title":node_name(node),"config":node.config}).to_string()],
    )?;
    Ok(())
}

fn step_finish(
    ctx: &Ctx,
    run_id: &str,
    seq: usize,
    status: &str,
    output: &Value,
    error: Option<&str>,
) -> Result<()> {
    ctx.store.connection()?.execute(
        "UPDATE run_steps SET status=?3, output=?4, error=?5,
         finished=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE run_id=?1 AND seq=?2 AND status='running'",
        rusqlite::params![run_id, seq as i64, status, output.to_string(), error],
    )?;
    Ok(())
}

fn broadcast(ctx: &Ctx, handle: &Handle, run_id: &str) {
    if let Ok(view) = snapshot(&ctx.store, run_id, true) {
        handle.state.send_replace(view);
    }
}

fn step_output(node: &Node, envelope: &Envelope, port: Option<&'static str>) -> Value {
    let mut output = json!({
        "port": port,
        "condition": port.map(|_| &envelope.condition_result),
        "text": take_chars(&envelope.text, 600),
        "meta": envelope.meta,
        "photos": envelope.photos.len(),
        "files": envelope.files,
        "log": envelope.log.iter().rev().take(4).rev().collect::<Vec<_>>(),
        "stepLogs": envelope.step_logs,
    });
    match node.kind.as_str() {
        "program_data" => output["dataPreview"] = shorten(&envelope.program_details, 300),
        "photo" => output["dataPreview"] = shorten(&json!(envelope.photos), 300),
        "template" => output["dataPreview"] = json!({"text":take_chars(&envelope.text, STEP_PREVIEW),"prompt":take_chars(&envelope.prompt, STEP_PREVIEW),"html":take_chars(&envelope.html, STEP_PREVIEW)}),
        "variables" => output["dataPreview"] = shorten(&json!(envelope.vars), STEP_PREVIEW),
        _ => {}
    }
    output
}

/// В базу пишем укороченный конверт: прогон нужен для истории, а не для хранения мегабайтов.
fn stored_envelope(envelope: &Envelope) -> Value {
    json!({
        "meta": envelope.meta,
        "text": take_chars(&envelope.text, STORE_PREVIEW),
        "html": take_chars(&envelope.html, STORE_PREVIEW),
        "prompt": take_chars(&envelope.prompt, STORE_PREVIEW),
        "vars": envelope.vars,
        "outputs": envelope.outputs,
        "program": envelope.program,
        "programDetails": envelope.program_details,
        "condition": envelope.condition_result,
        "batch": envelope.batch,
        "write": envelope.write,
        "photos": envelope.photos,
        "files": envelope.files,
        "log": envelope.log
    })
}

// ── Работа с конвертом ──────────────────────────────────────────────────────

fn node_output(envelope: &Envelope) -> Map<String, Value> {
    Map::from_iter([
        ("text".into(), json!(envelope.text)),
        ("html".into(), json!(envelope.html)),
        ("prompt".into(), json!(envelope.prompt)),
        ("meta".into(), envelope.meta.clone()),
        ("vars".into(), json!(envelope.vars)),
        ("photos".into(), json!(envelope.photos)),
        ("condition".into(), envelope.condition_result.clone()),
        ("files".into(), json!(envelope.files)),
    ])
}

fn fields(envelope: &Envelope) -> Value {
    fields_with_outputs(envelope, &envelope.outputs.expand(Value::clone))
}

fn fields_with_outputs(envelope: &Envelope, outputs: &impl Serialize) -> Value {
    json!({
        "meta": envelope.meta,
        "text": envelope.text,
        "html": envelope.html,
        "prompt": envelope.prompt,
        "vars": envelope.vars,
        "outputs": outputs,
        "program": envelope.program,
        "programDetails": envelope.program_details,
        "condition": envelope.condition_result,
        "photos": envelope.photos,
        "files": envelope.files
    })
}

fn render(source: &str, fields: &Value) -> String {
    let mut output = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(start) = rest.find("{{") {
        output.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            output.push_str(&rest[start..]);
            return output;
        };
        let path = after[..end].trim();
        if let Some(value) = walk(fields, path) {
            match value {
                Value::Null => {}
                Value::String(text) => output.push_str(text),
                other => output.push_str(&other.to_string()),
            }
        }
        rest = &after[end + 2..];
    }
    output.push_str(rest);
    output
}

fn walk<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = root;
    for part in path.split('.').filter(|part| !part.is_empty()) {
        current = match current {
            Value::Object(map) => map.get(part)?,
            Value::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn collect_text(value: &Value, label: &str, output: &mut String) {
    match value {
        Value::String(text) if !text.trim().is_empty() => {
            let text = materials::plain_text(text);
            if !label.is_empty() {
                output.push_str(label);
                output.push_str(": ");
            }
            output.push_str(text.trim());
            output.push_str("\n\n");
        }
        Value::Array(items) => {
            for item in items {
                collect_text(item, label, output);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                collect_text(item, key, output);
            }
        }
        _ => {}
    }
}

fn push_log(envelope: &mut Envelope, line: String) {
    envelope.step_logs.push(line.clone());
    envelope.log.push(line);
    while envelope.log.len() > LOG_LIMIT {
        envelope.log.remove(0);
    }
    let compact = fields_with_outputs(envelope, &envelope.outputs);
    if serde_json::to_string(&compact).map_or(0, |value| value.len()) > ENVELOPE_LIMIT {
        envelope.text = take_chars(&envelope.text, TEXT_LIMIT / 2);
        envelope
            .log
            .push("конверт превысил лимит: текст укорочен".into());
    }
}

fn take_chars(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(nodes: Value, edges: Value) -> Value {
        json!({"nodes": nodes, "edges": edges})
    }

    fn node(id: &str, kind: &str, config: Value) -> Value {
        json!({"id": id, "type": kind, "title": id, "config": config})
    }

    #[test]
    fn csv_joins_programs_from_different_branches_with_photo_ids() {
        let data = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let mut envelope = Envelope {
            meta: json!({"kind":"tour","programId":1}),
            program: json!({"name":"Первый"}),
            ..Default::default()
        };
        let first = json!({"Фото":"{{ source.ids }}"});
        let second = json!({"Фото":"{{ public.ids }}"});
        export_program_csv(&data, "run", "photos.csv", &first, &json!({"source":{"ids":[11]}}), &mut envelope, false).unwrap();
        envelope.meta["programId"] = json!(2);
        envelope.program["name"] = json!("Второй");
        export_program_csv(&data, "run", "photos.csv", &second, &json!({"public":{"ids":[22,23]}}), &mut envelope, false).unwrap();
        let csv = std::fs::read_to_string(data.join("exports/run/photos.csv")).unwrap();
        std::fs::remove_dir_all(&data).unwrap();
        assert_eq!(envelope.files.len(), 1);
        assert_eq!(csv.lines().count(), 3);
        assert!(csv.contains("Тур,1,\"Первый\",,\"[11]\""));
        assert!(csv.contains("Тур,2,\"Второй\",,\"[22,23]\""));
    }

    #[test]
    fn checks_metadata_of_all_attached_photos_and_identifies_matches() {
        let mut envelope = Envelope {
            program_details: json!({"photos":[
                {"id":1,"meta":{"alt":"Город"}}, {"id":2,"meta":{"alt":"  "}},
                {"id":3,"meta":null}, {"id":4,"meta":{"alt":"Парк"}},
                {"id":5,"meta":{"alt":"Дворец"}}, {"id":"6","meta":{}}
            ]}), ..Default::default()
        };
        let mut config = json!({"field":"programDetails.photos.*.meta.alt","op":"empty","quantifier":"any"});
        assert_eq!(condition(&config, &mut envelope).unwrap(), "true");
        assert_eq!(envelope.condition_result["checked"], 6);
        assert_eq!(envelope.condition_result["ids"], json!([2,3,6]));
        let mut restored = envelope_from(Some(&stored_envelope(&envelope).to_string()));
        config["quantifier"] = json!("all");
        assert_eq!(condition(&config, &mut restored).unwrap(), "false");
        restored.program_details["photos"] = json!([]);
        assert_eq!(condition(&config, &mut restored).unwrap(), "false");
        config["quantifier"] = json!("none");
        assert_eq!(condition(&config, &mut restored).unwrap(), "true");
        restored.program_details = Value::Null;
        assert!(condition(&config, &mut restored).is_err());
    }

    #[test]
    fn imported_stock_photo_scenario_matches_both_providers_in_either_source_field() {
        let scenario: Value = serde_json::from_str(include_str!("../photos-unsplash-pexels.json")).unwrap();
        let graph = checked_graph(&scenario["graph"]).unwrap();
        let mut envelope = Envelope {
            program_details: json!({"photos":[
                {"id":1,"meta":{"source":"https://Unsplash.com/photos/one","sourcePublic":"Архив"}},
                {"id":2,"meta":{"source":"Фото с Pexels","sourcePublic":"PEXELS.COM"}},
                {"id":3,"meta":{"sourcePublic":"Автор / unsplash"}},
                {"id":4,"meta":{"source":"Архив","alt":"Unsplash"}}
            ]}),
            ..Default::default()
        };
        for node in graph.nodes.iter().filter(|node| node.kind == "condition") {
            assert_eq!(condition(&node.config, &mut envelope).unwrap(), "true");
            let expected = if node.id == "source_match" { json!([1, 2]) } else { json!([2, 3]) };
            assert_eq!(envelope.condition_result["ids"], expected);
        }
    }

    #[test]
    fn checks_custom_paths_in_cards_and_nested_tour_prices() {
        let mut envelope = Envelope {
            program: json!({"seo":{"h1":"Тур по Карелии"},"servicesId":["38"]}),
            program_details: json!({"schedules":[{"id":11,"prices":[{"id":21,"value":"2990"},{"id":22,"value":3500}]}]}),
            ..Default::default()
        };
        for config in [
            json!({"field":"custom","path":"program.seo.h1","op":"contains","value":"карелии"}),
            json!({"field":"custom","path":"program.servicesId.*","valueType":"number","op":"eq","value":"38"}),
            json!({"field":"custom","path":"programDetails.schedules.*.prices.*.value","valueType":"number","op":"gt","value":"3000"})
        ] {
            assert_eq!(condition(&config, &mut envelope).unwrap(), "true");
        }
        assert_eq!(render("{{ condition.ids }}", &fields(&envelope)), "[22]");
    }

    #[test]
    fn step_input_keeps_history_small() {
        // Карточка программы и каталог в шаге истории обрезаются: иначе прогон на 470 шагов весит гигабайт.
        let programs: Vec<Value> = (0..6000)
            .map(|index| json!({"id": index, "name": format!("Программа {index}"), "description": "д".repeat(4000)}))
            .collect();
        let envelope = Envelope {
            text: "т".repeat(50_000),
            html: "х".repeat(50_000),
            vars: HashMap::from([("name".to_string(), "Летний сад".to_string())]),
            ..Default::default()
        };
        let mut envelope = Envelope {
            program: json!({"id": 42, "name": "Летний сад", "description": "о".repeat(200_000)}),
            ..envelope
        };
        envelope.batch = serde_json::from_value(json!(programs)).ok();
        let stored = step_input(&envelope);
        assert!(stored.len() <= STEP_INPUT_LIMIT, "шаг весит {} байт", stored.len());
        assert!(stored.contains("Летний сад"));
        assert!(stored.contains("\"shortened\":true"));
        // Урезанный шаг читается обратно: повтор с шага не падает на разборе.
        let restored = envelope_from(Some(&stored));
        assert_eq!(restored.vars["name"], "Летний сад");
        assert!(restored.text.chars().count() <= STEP_PREVIEW);
    }

    #[test]
    fn named_outputs_survive_later_nodes_and_resume() {
        let mut envelope = Envelope {text:"Первый текст".into(), ..Default::default()};
        envelope.outputs.insert("agent-1", node_output(&envelope));
        envelope.text = "Другой текст".into();
        let restored = envelope_from(Some(&stored_envelope(&envelope).to_string()));
        assert_eq!(render("{{ outputs.agent-1.text }} / {{ text }}", &fields(&restored)),
            "Первый текст / Другой текст");
    }

    #[test]
    fn repeated_program_html_fits_output_limit_and_survives_checkpoint() {
        let mut envelope = Envelope {
            html: "x".repeat(1_540_000),
            ..Default::default()
        };
        for id in ["program", "attached", "source_match", "public_match"] {
            envelope.outputs.insert(id, node_output(&envelope));
        }
        let expanded = envelope.outputs.expand(Value::clone);
        assert!(expanded.to_string().len() > ENVELOPE_LIMIT);
        assert!(serde_json::to_vec(&envelope.outputs).unwrap().len() < ENVELOPE_LIMIT);

        let checkpoint = step_envelope(&envelope).to_string();
        let restored = envelope_from(Some(&checkpoint));
        assert_eq!(restored.outputs.expand(Value::clone), expanded);

        let legacy = json!({"outputs":expanded}).to_string();
        let mut restored = envelope_from(Some(&legacy));
        assert_eq!(restored.outputs.expand(Value::clone), expanded);
        envelope.html = "Новое описание".into();
        restored.outputs.insert("program", node_output(&envelope));
        let updated = restored.outputs.expand(Value::clone);
        assert_eq!(updated["program"]["html"], "Новое описание");
        assert_eq!(updated["attached"]["html"], expanded["attached"]["html"]);
    }

    #[test]
    fn cms_write_confirmation_is_bound_to_target_and_diff() {
        let mut envelope = Envelope {
            meta:json!({"kind":"tour","programId":42}),
            program:json!({"id":"42","name":"Тест","priceFrom":1000}),
            text:r#"{"priceFrom":2500}"#.into(),
            ..Default::default()
        };
        let node: Node = serde_json::from_value(json!({
            "id":"write","type":"program_write","config":{"operation":"update"}
        })).unwrap();
        let message = prepare_program_write(&node, &mut envelope).unwrap().unwrap();
        assert!(message.contains("tour/42") && message.contains("2500") && message.contains("1000"));
        let restored = envelope_from(Some(&stored_envelope(&envelope).to_string()));
        let write = restored.write.unwrap();
        assert!(!write.approved);
        assert_eq!(write.target.id, 42);
        assert_eq!(write.changes.unwrap()["priceFrom"], json!(2500));
    }

    #[test]
    fn detects_site_url_in_templates_and_in_objects_that_include_it() {
        assert!(!uses_site_url(&json!({
            "filename":"{{ meta.name }}",
            "csvColumns":{"Описание":"{{ outputs.card.text }}"}
        })));
        for expression in [
            "{{ meta.siteUrl }}", "{{ meta }}", "{{ }}",
            "{{ outputs.card.meta.siteUrl }}", "{{ outputs.card.meta }}",
            "{{ outputs.card }}", "{{ outputs }}",
        ] {
            assert!(uses_site_url(&json!({"csvColumns":{"Ссылка":expression}})), "{expression}");
        }
    }

    #[test]
    fn renders_placeholders_from_envelope() {
        let fields = json!({"meta": {"name": "Дом учёных"}, "text": "Текст"});
        assert_eq!(
            render("Перепиши «{{ meta.name }}»: {{text}}", &fields),
            "Перепиши «Дом учёных»: Текст"
        );
        assert_eq!(
            render("{{ missing }}·{{ meta.name }}", &fields),
            "·Дом учёных"
        );
        assert_eq!(render("без полей", &fields), "без полей");
    }

    #[test]
    fn photo_search_uses_its_own_prompt() {
        let photo: Node = serde_json::from_value(node(
            "photos",
            "photo",
            json!({"source":"pexels","query":"{{ text }}"}),
        ))
        .unwrap();
        assert_eq!(
            agent_task(&json!({"taskKind":"auto"}), Some(&photo)),
            "photo_query"
        );
        assert_eq!(
            agent_task(&json!({"taskKind":"program"}), Some(&photo)),
            "program_text"
        );
        let config = json!({"taskKind":"photo_query"});
        let prompt = materials::prompt(
            agent_task(&config, None),
            "Подбери фото",
            "Невский проспект",
        )
        .unwrap();
        assert!(prompt.contains("один короткий поисковый запрос"));
        assert!(!prompt.contains("правки карточки"));
    }

    #[test]
    fn agent_resolves_inputs_and_preserves_previous_node_defaults() {
        let envelope = Envelope {
            meta: json!({"name":"Дом учёных"}),
            text: "Текущий текст".into(),
            prompt: "Задание из шаблона".into(),
            vars: HashMap::from([("summary".into(), "Сохранённый текст".into())]),
            ..Default::default()
        };
        assert_eq!(
            agent_input(&json!({}), &envelope),
            (envelope.prompt.clone(), envelope.text.clone())
        );
        assert_eq!(
            agent_input(
                &json!({
                    "instruction":"Перепиши {{ meta.name }}", "context":"{{ vars.summary }} / {{ text }}"
                }),
                &envelope
            ),
            (
                "Перепиши Дом учёных".into(),
                "Сохранённый текст / Текущий текст".into()
            )
        );
    }

    #[test]
    fn accepts_linear_chain() {
        let source = node("a", "source", json!({"from": "draft"}));
        let agent = node("b", "agent", json!({"agent": "codex"}));
        let draft = node("c", "draft", json!({"kind": "dzen"}));
        let value = graph(
            json!([source, agent, draft]),
            json!([{"from": "a", "to": "b"}, {"from": "b", "to": "c"}]),
        );
        let graph: Graph = serde_json::from_value(value).unwrap();
        let plan = plan(&graph).unwrap();
        assert_eq!(
            plan.order
                .iter()
                .map(|node| node.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
    }

    #[test]
    fn rejects_cycles_and_branches() {
        let source = node("a", "source", json!({"from": "draft"}));
        let agent = node("b", "agent", json!({"agent": "codex"}));
        let cycle = graph(
            json!([source.clone(), agent.clone()]),
            json!([{"from": "a", "to": "b"}, {"from": "b", "to": "a"}]),
        );
        assert!(serde_json::from_value::<Graph>(cycle).is_ok_and(|graph| plan(&graph).is_err()));

        let draft = node("c", "draft", json!({"kind": "dzen"}));
        let branch = graph(
            json!([source, agent, draft]),
            json!([{"from": "a", "to": "b"}, {"from": "a", "to": "c"}]),
        );
        assert!(serde_json::from_value::<Graph>(branch).is_ok_and(|graph| plan(&graph).is_err()));
    }

    #[test]
    fn rejects_unknown_node_type() {
        let value = graph(json!([node("a", "http", json!({}))]), json!([]));
        assert!(serde_json::from_value::<Graph>(value).is_ok_and(|graph| plan(&graph).is_err()));
    }
}
