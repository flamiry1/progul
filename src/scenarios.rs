//! Сценарии: визуальные цепочки узлов и их прогоны.
//!
//! Сценарий — это граф из узлов `source → template → agent → export`. Движок исполняет
//! узлы последовательно, перенося между ними конверт (`Envelope`), и пишет каждый шаг
//! в SQLite до его выполнения, чтобы прогон читался даже после падения процесса.
//! У узлов записи подтверждение привязано к снимку карточки и набору правок.

use crate::{
    agents::{Agents, Selection},
    cms::{Cms, Confirm, Update},
    cron::{self, Schedule},
    error::{Error, Result},
    materials, photo_review,
    store::Store,
};
use futures_util::{StreamExt, stream};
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
const MAX_LIMIT_STEPS: usize = 1000;
const MAX_LIMIT_MINUTES: u64 = 10_080;
const VALID_AGENTS: &[&str] = &["codex", "gemini", "api"];
const VALID_TASK_KINDS: &[&str] = &[
    "",
    "auto",
    "program",
    "program_text",
    "program_names",
    "program_changes",
    "photo_query",
    "image_matches",
    "dzen",
    "article",
];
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
/// Сколько веток может быть у «Развилки» (плюс ветка «иначе»).
const MAX_CASES: usize = 6;
const CASE_PORTS: [&str; MAX_CASES] = ["case1", "case2", "case3", "case4", "case5", "case6"];
const DEFAULT_PORT: &str = "default";
const TRANSFORM_OPERATIONS: &[&str] = &["strip_html", "collapse", "truncate", "replace", "json_field", "count"];
/// Фотобанки, которые «Прогулки» больше не используют: фото берём только с Wikimedia Commons.
const RETIRED_PHOTO_SOURCES: &[&str] = &["pexels", "unsplash"];

fn retired_photo_source(node: &Node) -> String {
    format!(
        "В ноде «{}» выбран Pexels или Unsplash, они больше не используются. Выберите Wikimedia Commons.",
        node_name(node)
    )
}
/// Планировщик просыпается раз в полминуты: минута не проскочит, а пропущенное не догоняем.
const SCHEDULE_TICK: Duration = Duration::from_secs(30);
const KINDS: &[&str] = &[
    "source",
    "program_each",
    "program_data",
    "program_audit",
    "program_write",
    "template",
    "variables",
    "agent",
    "condition",
    "switch",
    "transform",
    "stop",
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
// Значение общее (Arc): при переборе программ «зерно» пакета копируется на каждую
// карточку, и строки вроде каталога админки не должны дублироваться.
#[derive(Clone, Deserialize, Serialize)]
struct OutputValue {
    value: Arc<Value>,
    /// Длина значения в JSON. Считается один раз: проверка лимита конверта идёт
    /// на каждом шаге и строке журнала, а значения (каталог админки) бывают по мегабайту.
    #[serde(skip)]
    size: std::sync::OnceLock<usize>,
}

impl OutputValue {
    fn new(value: Value) -> Self {
        Self { value: Arc::new(value), size: std::sync::OnceLock::new() }
    }

    fn json_len(&self) -> usize {
        *self.size.get_or_init(|| json_len(&*self.value))
    }
}

/// Точная длина JSON без сборки строки.
fn json_len(value: &impl Serialize) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

impl NodeOutputs {
    fn insert(&mut self, id: &str, output: Map<String, Value>) {
        let fields = output
            .into_iter()
            .map(|(key, value)| {
                let existing = self
                    .values
                    .iter()
                    .position(|saved| saved.as_ref().is_some_and(|saved| *saved.value == value));
                let index = if let Some(index) = existing {
                    index
                } else if let Some(index) = self.values.iter().position(Option::is_none) {
                    self.values[index] = Some(OutputValue::new(value));
                    index
                } else {
                    self.values.push(Some(OutputValue::new(value)));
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

    /// Длина `serde_json::to_string(self)` без повторной сериализации значений.
    fn json_len(&self) -> usize {
        let values: usize = self.values.iter().map(|slot| match slot {
            // {"value":…}
            Some(saved) => 10 + saved.json_len(),
            None => 4,
        }).sum();
        // {"nodes":…,"values":[…]}
        9 + json_len(&self.nodes) + 11 + values + self.values.len().saturating_sub(1) + 2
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SelectedProgram {
    #[serde(flatten)]
    target: ProgramRef,
    #[serde(default)]
    photo_ids: Option<Vec<u64>>,
}

/// Строка списка админки: этого хватает, чтобы отобрать карточки до чтения каждой.
#[derive(Clone)]
struct CatalogEntry {
    name: String,
    target: ProgramRef,
    /// `None`, если в списке нет признака публикации.
    active: Option<bool>,
    /// `excursionTypeId` экскурсии: по нему работает пакетная загрузка.
    type_id: Option<u64>,
}

type ProgramCatalog = Vec<CatalogEntry>;

fn catalog_entry(kind: &str, row: &Value) -> Option<CatalogEntry> {
    let name = row["name"].as_str()?;
    let id = crate::cms::id_value(&row["id"])?;
    // Архивная карточка не опубликована, даже если флаг активности остался.
    let active = match (list_flag(&row["isActive"]), list_flag(&row["isArchive"])) {
        (_, Some(true)) => Some(false),
        (active, _) => active,
    };
    Some(CatalogEntry {
        name: name.to_owned(),
        target: ProgramRef { kind: kind.into(), id },
        active,
        type_id: crate::cms::id_value(&row["excursionTypeId"]),
    })
}

fn list_flag(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_u64().map(|number| number != 0),
        Value::String(text) => match text.trim() {
            "1" | "true" | "Y" => Some(true),
            "0" | "false" | "N" | "" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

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
    /// Страница программы на сайте для «Устаревших условий».
    page: Option<oneshot::Receiver<crate::program_audit::FetchedPage>>,
    task: JoinHandle<()>,
}

impl PrefetchedProgram {
    /// `bulk` — карточка из пакетной выгрузки: тогда из админки читается только ссылка (если нужна).
    fn start(
        cms: Arc<Cms>, program: ProgramRef, scope: Option<ProgramDataScope>, site_url: bool,
        bulk: Option<Value>, page: bool,
    ) -> Self {
        let (send_card, card) = oneshot::channel();
        let (send_details, details) = oneshot::channel();
        let (send_page, page_receiver) = oneshot::channel();
        let task = tokio::spawn(async move {
            let card = match bulk {
                Some(entity) => bulk_card(&cms, &program, entity, site_url).await,
                None => cms.scenario_program(&program.kind, program.id, site_url).await,
            };
            let entity = scope
                .and_then(|_| card.as_ref().ok())
                .map(|card| card["entity"].clone());
            let url = page
                .then(|| card.as_ref().ok().and_then(|card| card["siteUrl"].as_str()).map(str::to_owned))
                .flatten();
            if send_card.send(card).is_err() {
                return;
            }
            if let (Some(scope), Some(entity)) = (scope, entity) {
                let result = scope.read(&cms, &program.kind, &entity).await;
                let _ = send_details.send(result);
            }
            if let Some(url) = url
                && let Some(fetched) = crate::program_audit::fetch_page(&url).await
            {
                let _ = send_page.send(fetched);
            }
        });
        Self {
            card,
            details: scope.map(|_| details),
            page: page.then_some(page_receiver),
            task,
        }
    }
}

impl Drop for PrefetchedProgram {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Карточка из пакетной выгрузки в том же виде, что и `Cms::scenario_program`.
async fn bulk_card(cms: &Cms, program: &ProgramRef, entity: Value, site_url: bool) -> Result<Value> {
    let site_url = if site_url {
        cms.program_site_url(&program.kind, program.id).await?
    } else {
        Value::Null
    };
    Ok(json!({"entity": entity, "siteUrl": site_url}))
}

/// Read ahead while applying results through the normal, ordered scenario steps.
struct ProgramPrefetch {
    concurrency: usize,
    scope: Option<ProgramDataScope>,
    catalog: Option<ProgramCatalog>,
    /// Нужно ли ноде `source` (`from: "cms"`) загружать весь каталог админки.
    load_catalog: bool,
    selected_photos: Option<HashMap<(String, u64), Vec<u64>>>,
    /// Ссылку на сайт читать вместе с карточкой. Иначе её запрашивает только та
    /// нода, которой она нужна (`ensure_site_url`).
    site_url: bool,
    /// Сценарию хватает полей пакетной выгрузки экскурсий.
    bulk_fits: bool,
    /// Страницу сайта читать заранее: каждая карточка идёт в «Устаревшие условия».
    page: bool,
    /// Экскурсии из пакетной выгрузки, которые ещё не дошли до перебора.
    bulk: HashMap<u64, Value>,
    /// С какого числа экскурсий включать пакет.
    bulk_min: usize,
    queued: VecDeque<PrefetchedProgram>,
    current: Option<PrefetchedProgram>,
}

impl ProgramPrefetch {
    fn new(plan: &Plan) -> Self {
        let mut concurrency = 1;
        let mut scope = None;
        if let Some(node) = plan.order.iter().find(|node| node.kind == "program_each")
            && let Some(next) = plan.next(&node.id, program_branch(node))
        {
            concurrency = program_concurrency(&node.config).unwrap_or(DEFAULT_PROGRAM_CONCURRENCY);
            scope = (next.kind == "program_data").then(|| ProgramDataScope::from_node(next));
        }
        Self {
            concurrency,
            scope,
            catalog: None,
            load_catalog: source_needs_catalog(plan),
            selected_photos: None,
            site_url: eager_site_url(plan),
            bulk_fits: bulk_fits(plan),
            page: eager_site_url(plan) && plan.order.iter().any(|node| node.kind == "program_audit"),
            bulk: HashMap::new(),
            bulk_min: BULK_MIN_PROGRAMS,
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
            return match self.take_bulk(target) {
                Some(entity) => bulk_card(cms, target, entity, self.site_url).await,
                None => cms.scenario_program(&target.kind, target.id, self.site_url).await,
            };
        }
        let queued = self.queued.len();
        // The queue is the already scheduled prefix of the remaining programs.
        let upcoming: Vec<ProgramRef> = std::iter::once(target)
            .chain(pending)
            .skip(queued)
            .take(self.concurrency - queued)
            .cloned()
            .collect();
        for program in upcoming {
            let bulk = self.take_bulk(&program);
            self.queued
                .push_back(PrefetchedProgram::start(cms.clone(), program, self.scope, self.site_url, bulk, self.page));
        }
        let mut job = self.queued.pop_front()
            .ok_or_else(|| Error::internal("Очередь карточек пуста"))?;
        let data = (&mut job.card).await.map_err(Error::internal)??;
        self.current = Some(job);
        Ok(data)
    }

    fn take_bulk(&mut self, program: &ProgramRef) -> Option<Value> {
        (program.kind == "excursion").then(|| self.bulk.remove(&program.id)).flatten()
    }

    /// Загружает экскурсии перебора пакетом по типам, если сценарию хватает этих полей
    /// и экскурсий достаточно много. Любая ошибка — откат к чтению по одной карточке.
    async fn load_bulk(
        &mut self,
        cms: &Arc<Cms>,
        pending: &VecDeque<ProgramRef>,
        types: &HashMap<u64, u64>,
        envelope: &mut Envelope,
    ) {
        self.bulk.clear();
        if !self.bulk_fits {
            return;
        }
        let wanted: HashSet<u64> = pending.iter()
            .filter(|program| program.kind == "excursion" && types.contains_key(&program.id))
            .map(|program| program.id)
            .collect();
        if wanted.len() < self.bulk_min {
            return;
        }
        let mut type_ids: Vec<u64> = wanted.iter().filter_map(|id| types.get(id).copied()).collect();
        type_ids.sort_unstable();
        type_ids.dedup();
        let started = Instant::now();
        let mut bulk = HashMap::new();
        for type_id in &type_ids {
            match cms.excursions_by_type(*type_id).await {
                Ok(rows) => {
                    for row in rows {
                        if let Some(id) = crate::cms::id_value(&row["id"]).filter(|id| wanted.contains(id)) {
                            bulk.insert(id, row);
                        }
                    }
                }
                Err(error) => {
                    push_log(envelope, format!("Пакетная загрузка экскурсий не удалась ({}) — читаю карточки по одной", error.1));
                    return;
                }
            }
        }
        push_log(envelope, format!(
            "Пакетная загрузка: экскурсий — {} из {} за {} запр., {} с. Остальные карточки читаются по одной.",
            bulk.len(), pending.len(), type_ids.len(), started.elapsed().as_secs()
        ));
        self.bulk = bulk;
    }

    /// Страница, которую фоновая задача уже открыла. Без неё проверка откроет страницу сама.
    async fn page(&mut self) -> Option<crate::program_audit::FetchedPage> {
        self.current.as_mut()?.page.take()?.await.ok()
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    photo_source: Option<PhotoSourceCopy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    photo_sources: Vec<PendingPhotoSource>,
}

#[derive(Clone, Deserialize, Serialize)]
struct PhotoSourceCopy {
    from: u64,
    to: u64,
    source_image: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct PendingPhotoSource {
    pair: PhotoSourceCopy,
    target_image: String,
    previous_source: String,
    value: String,
    #[serde(default = "default_photo_field")]
    field: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImageMatch {
    from: u64,
    to: u64,
    #[serde(default)]
    source_image: Option<String>,
    #[serde(default)]
    target_image: Option<String>,
}

const COPY_PHOTO_FIELDS: &[(&str, &str)] = &[
    ("sourcePublic", "Источник для отображения на сайте"),
    ("source", "Источник"),
    ("alt", "Alt"),
    ("title", "Заголовок"),
    ("uploader", "Кто загрузил"),
];

fn default_photo_field() -> String {
    COPY_PHOTO_FIELDS[0].0.into()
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

/// Все пути подстановок `{{ … }}` в настройках ноды.
fn template_paths(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => map.values().for_each(|value| template_paths(value, out)),
        Value::Array(items) => items.iter().for_each(|value| template_paths(value, out)),
        Value::String(template) => {
            let mut rest = template.as_str();
            while let Some((_, after)) = rest.split_once("{{") {
                let Some((path, tail)) = after.split_once("}}") else { break };
                out.push(path.trim().to_owned());
                rest = tail;
            }
        }
        _ => {}
    }
}

/// Нужен ли сценарию полный каталог админки на шаге `source` (`from: "cms"`).
/// Если сразу после `source` стоит `program_each` в режиме `ids` и ни одна нода
/// не читает `outputs.<source>.*`, каталог можно не тянуть.
fn source_needs_catalog(plan: &Plan) -> bool {
    let start = plan.start();
    if start.kind != "source" || start.config["from"].as_str().unwrap_or("cms") != "cms" {
        return false;
    }
    let Some(next) = plan.next(&start.id, None) else {
        return true;
    };
    if next.kind != "program_each" || next.config["selection"] != "ids" {
        return true;
    }
    let start_id = start.id.as_str();
    let reads_source = plan.order.iter().any(|node| {
        let mut paths = Vec::new();
        template_paths(&node.config, &mut paths);
        paths.iter().any(|path| {
            let mut parts = path.split('.').filter(|part| !part.is_empty());
            match parts.next() {
                None => true,
                Some("outputs") => match parts.next() {
                    None => true,
                    Some(id) => id == start_id,
                },
                _ => false,
            }
        })
    });
    reads_source
}

/// Когда нужна ссылка карточки на сайте.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SiteUrlNeed {
    No,
    /// Нода читает `meta` текущей карточки: ссылку можно запросить прямо перед ней.
    Current,
    /// Читаются выходы прошлых нод или весь конверт: ссылка нужна сразу при загрузке карточки.
    Eager,
}

fn site_url_need(value: &Value) -> SiteUrlNeed {
    let mut paths = Vec::new();
    template_paths(value, &mut paths);
    let reads_meta = |key: Option<&str>| matches!(key, None | Some("siteUrl"));
    paths.iter().map(|path| {
        let mut parts = path.split('.').filter(|part| !part.is_empty());
        match parts.next() {
            None => SiteUrlNeed::Eager, // An empty path renders the entire envelope.
            Some("meta") if reads_meta(parts.next()) => SiteUrlNeed::Current,
            Some("outputs") => match (parts.next(), parts.next()) {
                (_, None) => SiteUrlNeed::Eager, // All outputs, or the entire output of one node.
                (_, Some("meta")) if reads_meta(parts.next()) => SiteUrlNeed::Eager,
                _ => SiteUrlNeed::No,
            },
            _ => SiteUrlNeed::No,
        }
    }).max().unwrap_or(SiteUrlNeed::No)
}

fn node_site_url_need(node: &Node) -> SiteUrlNeed {
    let need = site_url_need(&node.config);
    // «Устаревшие условия» проверяют страницу карточки, даже если ссылку не вписали явно.
    if node.kind == "program_audit" { need.max(SiteUrlNeed::Current) } else { need }
}

/// Читать ли ссылку на сайт вместе с карточкой, параллельно. Да, если её читают
/// выходы прошлых нод, или если нода с ссылкой идёт сразу после перебора без
/// развилок: тогда она понадобится каждой карточке. Если перед ней стоит
/// «Условие» или «Развилка», ссылку запрашивают только для прошедших карточек.
fn eager_site_url(plan: &Plan) -> bool {
    if plan.order.iter().any(|node| node_site_url_need(node) == SiteUrlNeed::Eager) {
        return true;
    }
    let Some(each) = plan.order.iter().find(|node| node.kind == "program_each") else {
        // Одна карточка из источника: читать сразу, если ссылка вообще нужна.
        return plan.order.iter().any(|node| node_site_url_need(node) != SiteUrlNeed::No);
    };
    let mut current = plan.next(&each.id, program_branch(each));
    while let Some(node) = current {
        if matches!(node.kind.as_str(), "condition" | "switch") {
            return false;
        }
        if node_site_url_need(node) != SiteUrlNeed::No {
            return true;
        }
        current = plan.next(&node.id, None);
    }
    false
}

#[cfg(test)]
fn uses_site_url(value: &Value) -> bool {
    site_url_need(value) != SiteUrlNeed::No
}

/// Поля карточки экскурсии, которых нет в пакетной выгрузке по типу.
const BULK_MISSING: &[&str] = &[
    "page", "pagesAdditional", "photos", "routes", "excursionType", "typesRelation", "typesRelationId",
];
/// Меньше этого числа экскурсий пакет не окупается: он тянет все карточки типа целиком.
const BULK_MIN_PROGRAMS: usize = 40;

/// Хватает ли сценарию полей из пакетной выгрузки экскурсий. Запись, фото из
/// «Данных программы» и обращения к полной карточке читают каждую карточку отдельно.
fn bulk_fits(plan: &Plan) -> bool {
    let full_card = |path: &str| {
        let parts: Vec<_> = path.split('.').filter(|part| !part.is_empty()).collect();
        let card = match parts.as_slice() {
            [] | ["outputs"] | ["outputs", _] => return true,
            ["outputs", _, rest @ ..] => rest,
            rest => rest,
        };
        match card {
            ["program"] => true,
            ["program", field, ..] => BULK_MISSING.contains(field),
            _ => false,
        }
    };
    plan.order.iter().all(|node| {
        let mut paths = Vec::new();
        template_paths(&node.config, &mut paths);
        let custom = (node.kind == "condition" && node.config["field"] == "custom")
            .then(|| node.config["path"].as_str().unwrap_or_default());
        node.kind != "program_write"
            && !(node.kind == "program_data" && node.config["scope"] != "sections")
            && !paths.iter().any(|path| full_card(path))
            && !custom.is_some_and(full_card)
    })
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
    #[serde(default)]
    pub audit_query: String,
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
    async fn wait_until_cancelled(&self) {
        while !self.cancel.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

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
        // Общая уборка один раз, затем лимит последних прогонов по каждому сценарию.
        prune_orphan_steps(&self.ctx);
        prune_steps(&self.ctx, None);
        for id in ids {
            prune_scenario_steps(&self.ctx, &id);
        }
    }

    // ── Сценарии ────────────────────────────────────────────────────────────

    pub fn list(&self) -> Result<Vec<Value>> {
        let tz = cron::timezone().ok();
        let connection = self.ctx.store.connection()?;
        let mut statement = connection.prepare(
            "SELECT s.id,s.name,s.schedule,s.enabled,s.revision,s.updated,
                    COALESCE(CASE WHEN json_valid(s.graph) AND json_type(s.graph,'$.nodes')='array'
                                  THEN json_array_length(s.graph,'$.nodes') END,0),
                    r.status,r.started,r.error
             FROM scenarios s
             LEFT JOIN runs r ON r.rowid=(SELECT rowid FROM runs WHERE scenario_id=s.id ORDER BY started DESC LIMIT 1)
             ORDER BY s.updated DESC",
        )?;
        let rows = statement.query_map([], |row| {
            let nodes = row.get::<_, i64>(6)?;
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

    /// Подробная проверка графа: возвращает ошибки и предупреждения с привязкой к `nodeId`.
    pub fn validate_detailed(&self, graph: &Value) -> std::result::Result<Value, Value> {
        let graph: Graph = match serde_json::from_value(graph.clone()) {
            Ok(graph) => graph,
            Err(_) => {
                let message = "Граф сценария записан неверно: ожидаются ноды и связи";
                return Err(json!({
                    "error": message,
                    "issues": [Diagnostic::error(None, message)]
                }));
            }
        };
        if graph.nodes.is_empty() && graph.edges.is_empty() {
            let message = "В сценарии нет ни одной ноды";
            return Err(json!({
                "error": message,
                "issues": [Diagnostic::error(None, message)]
            }));
        }
        match plan_detailed(&graph) {
            Ok(plan) => {
                let warnings = collect_warnings(&plan);
                let mut body = json!({
                    "ok": true,
                    "order": plan.order.iter().map(|node| json!({"id": node.id, "type": node.kind})).collect::<Vec<_>>(),
                    "steps": plan.order.len()
                });
                if !warnings.is_empty() {
                    body["warnings"] = json!(warnings);
                }
                Ok(body)
            }
            Err(issues) => {
                let first = issues.first().cloned().unwrap_or_else(|| Diagnostic::error(None, "Граф сценария содержит ошибки"));
                Err(json!({
                    "error": first.message,
                    "nodeId": first.node_id,
                    "issues": issues
                }))
            }
        }
    }

    /// Встроенные шаблоны для быстрого создания типовых сценариев.
    pub fn templates() -> Value {
        let parse = |id: &str, description: &str, raw: &str| -> Value {
            let data: Value = serde_json::from_str(raw).unwrap_or_default();
            json!({
                "id": id,
                "name": data["name"],
                "description": description,
                "graph": data["graph"]
            })
        };
        json!([
            parse(
                "ustarevshie-usloviya",
                "Проверяет опубликованные программы на истёкшие акции и даты и собирает два CSV-отчёта.",
                include_str!("../scenario-examples/ustarevshie-usloviya.json")
            ),
            parse(
                "photo-source-restore",
                "Сопоставляет фото карточки через агента и переносит отображаемый источник с подтверждением.",
                include_str!("../scenario-examples/photo-source-tour-747.json")
            ),
            {
                "id": "photo-gallery-audit",
                "name": "Аудит фотогалереи программ",
                "description": "Находит опубликованные карточки, в которых меньше 3 фотографий, и сохраняет список в CSV.",
                "graph": {
                    "nodes": [
                        {"id": "cms", "type": "source", "title": "Админка", "config": {}, "position": {"x": 45, "y": 100}},
                        {"id": "programs", "type": "program_each", "title": "Опубликованные программы", "config": {"selection": "catalog", "kind": "all", "published": "active", "concurrency": "4"}, "position": {"x": 325, "y": 100}},
                        {"id": "check", "type": "condition", "title": "Меньше 3 фото", "config": {"field": "program.photosCount", "op": "lt", "value": "3"}, "position": {"x": 605, "y": 100}},
                        {"id": "report", "type": "export", "title": "CSV: мало фото", "config": {"format": "csv", "filename": "Мало фото", "csvColumns": {"Фото": "{{ program.photosCount }}", "Ссылка": "{{ meta.siteUrl }}"}}, "position": {"x": 885, "y": 100}}
                    ],
                    "edges": [
                        {"from": "cms", "to": "programs"},
                        {"from": "programs", "to": "check"},
                        {"from": "check", "to": "report", "port": "true"}
                    ],
                    "limits": {"steps": 40, "minutes": 60}
                }
            },
            {
                "id": "program-description-agent",
                "name": "Описание программы через агента",
                "description": "Загружает выбранные карточки по названиям, готовит текст через агента и сохраняет в Markdown.",
                "graph": {
                    "nodes": [
                        {"id": "cms", "type": "source", "title": "Админка", "config": {}, "position": {"x": 45, "y": 100}},
                        {"id": "programs", "type": "program_each", "title": "Выбранные программы", "config": {"selection": "names", "kind": "all", "names": "Название программы", "concurrency": "4"}, "position": {"x": 325, "y": 100}},
                        {"id": "writer", "type": "agent", "title": "Подготовка текста", "config": {"agent": "codex", "taskKind": "program", "instruction": "Подготовь краткое продающее описание программы, сохраняя факты.", "context": "{{ text }}"}, "position": {"x": 605, "y": 100}},
                        {"id": "file", "type": "export", "title": "Сохранить Markdown", "config": {"format": "md", "filename": "{{ meta.name }} — описание"}, "position": {"x": 885, "y": 100}}
                    ],
                    "edges": [
                        {"from": "cms", "to": "programs"},
                        {"from": "programs", "to": "writer"},
                        {"from": "writer", "to": "file"}
                    ],
                    "limits": {"steps": 40, "minutes": 30}
                }
            }
        ])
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
                "summary": "Загружает карточки из админки по названиям, по ID или из всего каталога. Описание, цена, SEO и ID тегов доступны в следующих нодах через «Вставить данные».",
                "config": [
                    {"key":"selection","label":"Какие карточки","type":"select","default":"names",
                     "options":[{"value":"names","label":"По названиям"},{"value":"ids","label":"По типу и ID"},{"value":"catalog","label":"Весь каталог"}]},
                    {"key":"programIds","label":"Список программ","type":"template","rows":6,"when":{"selection":"ids"},
                     "hint":"JSON-массив объектов с kind и id. Необязательный photoIds передаёт ID фото для сравнения. Можно загрузить CSV."},
                    {"key":"onError","label":"При ошибке карточки","type":"select","default":"stop",
                     "options":[{"value":"stop","label":"Остановить сценарий"},{"value":"branch","label":"Перейти по ветке ошибки"}]},
                    {"key":"published","label":"Публикация","type":"select","default":"active","when":{"selection":"catalog"},
                     "options":[{"value":"active","label":"Только опубликованные"},{"value":"all","label":"Все, включая снятые и архив"}],
                     "hint":"Снятые с публикации отсеиваются по списку админки, до чтения карточек."},
                    {"key": "kind", "label": "Тип программы", "type": "select", "default": "all",
                     "when": {"selection": ["names", "catalog"]},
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
                "type": "program_audit", "title": "Устаревшие условия", "icon": "inbox",
                "summary": "Ищет истёкшие акции, сроки бронирования и прошедшие даты выездов на странице программы. После «Перебора программ» проверяет текущую карточку и кладёт итог в {{ vars.auditStatus }}: найдено, чисто или ошибка.",
                "config": [
                    {"key":"url","label":"Ссылка на программу","type":"template","rows":1,"default":"{{ meta.siteUrl }}",
                     "hint":"После «Перебора программ» — ссылка текущей карточки. Без перебора пустая ссылка проверит все программы из карты сайта и сразу соберёт CSV."},
                    {"key":"phrases","label":"Фразы для поиска","type":"template","default":"","rows":4,
                     "hint":"Одна фраза на строку. Достаточно совпадения с любой фразой. Оставьте поле пустым для автоматической проверки сроков."}
                ]
            },
            {
                "type": "program_write", "title": "Изменить программу в админке", "icon": "shield",
                "summary": "Показывает точную карточку и запрашивает подтверждение перед записью",
                "config": [
                    {"key": "operation", "label": "Действие", "type": "select", "default": "update",
                     "options": [{"value": "update", "label": "Обновить поля"},
                                 {"value": "delete", "label": "Удалить карточку"},
                                 {"value": "copy_photo_field", "label": "Заполнить поле фото из другого фото"}]},
                    {"key":"photoField","label":"Какое поле заполнить","type":"select","default":COPY_PHOTO_FIELDS[0].0,
                     "options":COPY_PHOTO_FIELDS.iter().map(|(value,label)| json!({"value":value,"label":label})).collect::<Vec<_>>(),
                     "when":{"operation":"copy_photo_field"}},
                    {"key":"matches","label":"Пары фотографий","type":"template","default":"{{ vars.imageMatches }}","rows":3,
                     "when":{"operation":"copy_photo_field"},"hint":"Список пар с ноды «Агент» или JSON с полями from и to. Оба фото должны быть прикреплены к текущей программе."},
                    {"key":"approval","label":"Подтверждение записи","type":"select","default":"required","when":{"operation":"copy_photo_field"},
                     "options":[{"value":"required","label":"Подтверждать вручную"},{"value":"automatic","label":"Заполнять автоматически"}]},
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
                "summary": "Выполняет задания с текстом и изображениями",
                "config": [
                    {"key": "agent", "label": "Агент", "type": "agent", "default": "codex"},
                    {"key": "taskKind", "label": "Тип задачи", "type": "select", "default": "auto",
                     "options": [{"value": "auto", "label": "Авто · по следующей ноде"},
                                 {"value": "program", "label": "Текст программы"},
                                 {"value": "program_names", "label": "Названия программ для поиска"},
                                 {"value": "program_changes", "label": "Правки полей админки (JSON)"},
                                 {"value": "photo_query", "label": "Поисковый запрос для фото"},
                                 {"value": "image_matches", "label": "Сопоставить изображения"},
                                 {"value": "dzen", "label": "Статья для Дзена"},
                                 {"value": "article", "label": "Статья для сайта"}]},
                    {"key": "model", "label": "Модель", "type": "model"},
                    {"key":"images","label":"Список изображений","type":"template","rows":3,"default":"{{ programDetails.photos }}",
                     "when":{"taskKind":"image_matches"},"hint":"Подставьте список фото из «Данные программы» или JSON с полями id и src."},
                    {"key":"imageGroupBy","label":"Разделить фото по заполненности поля","type":"text",
                     "when":{"taskKind":"image_matches"},"hint":"Например, meta.alt. Фото с пустым полем сравнятся с фото, у которых оно заполнено. Пустая настройка сравнит весь список."},
                    {"key":"imageTargetIds","label":"ID целевых фото","type":"template","rows":2,"when":{"taskKind":"image_matches"},
                     "hint":"Необязательный JSON-массив. Ограничивает, для каких фото ищем пары."},
                    {"key": "instruction", "label": "Задание", "type": "template", "rows": 3,
                     "when":{"taskKind":["auto","program","program_text","program_names","program_changes","photo_query","dzen","article"]},
                     "placeholder": "Например, подготовь короткое описание экскурсии",
                     "hint": "Если оставить пустым, агент возьмёт задание из предыдущей ноды «Шаблон», когда оно задано."},
                    {"key": "context", "label": "Данные для агента", "type": "template", "rows": 4, "default": "{{ text }}",
                     "when":{"taskKind":["auto","program","program_text","program_names","program_changes","photo_query","dzen","article"]},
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
                "type": "switch", "title": "Развилка", "icon": "route",
                "summary": "Ведёт цепочку по одной из нескольких веток в зависимости от значения",
                "config": [
                    {"key":"value","label":"Что сравниваем","type":"template","rows":1,"default":"{{ meta.kind }}",
                     "hint":"Например, {{ meta.kind }} — тип программы или {{ vars.season }} — ваша переменная."},
                    {"key":"mode","label":"Как сравниваем","type":"select","default":"equals",
                     "options":[{"value":"equals","label":"Совпадает"},{"value":"contains","label":"Содержит"},
                                {"value":"starts","label":"Начинается с"}]},
                    {"key":"cases","label":"Ветки","type":"cases","default":["excursion","tour"],
                     "hint":"До 6 вариантов, регистр не важен. Если ни один не подошёл, цепочка идёт по ветке «иначе»."}
                ]
            },
            {
                "type": "transform", "title": "Обработка текста", "icon": "wand",
                "summary": "Чистит, обрезает, заменяет или достаёт поле из JSON без агента",
                "config": [
                    {"key":"operation","label":"Что сделать","type":"select","default":"strip_html",
                     "options":[{"value":"strip_html","label":"Убрать HTML-теги"},
                                {"value":"collapse","label":"Убрать лишние пробелы и пустые строки"},
                                {"value":"truncate","label":"Обрезать до N знаков"},
                                {"value":"replace","label":"Найти и заменить"},
                                {"value":"json_field","label":"Взять поле из JSON"},
                                {"value":"count","label":"Посчитать знаки или слова"}]},
                    {"key":"input","label":"Что обрабатываем","type":"template","rows":2,"default":"{{ text }}"},
                    {"key":"limit","label":"Сколько знаков оставить","type":"number","default":160,"when":{"operation":"truncate"},
                     "hint":"Режем по границе слова и ставим «…»."},
                    {"key":"find","label":"Что найти","type":"text","when":{"operation":"replace"}},
                    {"key":"replacement","label":"На что заменить","type":"template","rows":1,"when":{"operation":"replace"}},
                    {"key":"regex","label":"Как искать","type":"select","default":"text","when":{"operation":"replace"},
                     "options":[{"value":"text","label":"Точный текст"},{"value":"regex","label":"Регулярное выражение"}]},
                    {"key":"path","label":"Путь к полю","type":"text","when":{"operation":"json_field"},
                     "hint":"Например, seo.title или items.0.name. Обёртку ```json от агента можно не убирать."},
                    {"key":"unit","label":"Что считать","type":"select","default":"chars","when":{"operation":"count"},
                     "options":[{"value":"chars","label":"Знаки"},{"value":"words","label":"Слова"}]},
                    {"key":"target","label":"Куда записать","type":"select","default":"text",
                     "options":[{"value":"text","label":"В текущий текст"},{"value":"var","label":"В переменную"}]},
                    {"key":"variable","label":"Имя переменной","type":"text","default":"result","when":{"target":"var"},
                     "hint":"Дальше вставляйте как {{ vars.result }}."}
                ]
            },
            {
                "type": "stop", "title": "Завершить", "icon": "flag",
                "summary": "Пропускает программу, заканчивает прогон или останавливает его с ошибкой",
                "config": [
                    {"key":"action","label":"Что сделать","type":"select","default":"skip",
                     "options":[{"value":"skip","label":"Перейти к следующей программе"},
                                {"value":"finish","label":"Закончить прогон"},
                                {"value":"fail","label":"Остановить с ошибкой"}]},
                    {"key":"message","label":"Сообщение","type":"template","rows":2,
                     "placeholder":"Например: у «{{ meta.name }}» нет описания",
                     "hint":"Попадёт в журнал прогона, а при остановке с ошибкой — в текст ошибки."}
                ]
            },
            {
                "type": "photo", "title": "Фото", "icon": "camera",
                "summary": "Подбирает фотографии по запросу и кладёт в конверт",
                "config": [
                    {"key": "source", "label": "Откуда", "type": "select", "default": "commons",
                     "options": [{"value": "commons", "label": "Wikimedia Commons"},
                                 {"value": "local", "label": "Локальные загрузки"}]},
                    {"key": "query", "label": "Запрос", "type": "template", "rows": 2,
                     "hint": "{{ text }} подставит запрос от агента. Для поиска прямо по названию программы используйте {{ meta.name }}.", "when": {"source": "commons"}},
                    {"key": "platform", "label": "Площадка", "type": "select", "default": "site",
                     "options": [{"value": "site", "label": "Сайт"}, {"value": "dzen", "label": "Дзен"}],
                     "when": {"source": "commons"}},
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
                "summary": "Сохраняет результат файлом: Markdown, HTML, DOCX или CSV",
                "config": [
                    {"key": "format", "label": "Формат", "type": "select", "default": "md",
                     "options": [{"value": "md", "label": "Markdown"},
                                 {"value": "html", "label": "HTML"},
                                 {"value": "docx", "label": "DOCX"},
                                 {"value":"csv","label":"CSV со списком программ"}]},
                    {"key": "filename", "label": "Имя файла", "type": "template",
                     "hint": "Без расширения: {{ meta.name }} — материал"},
                    {"key":"csvColumns","label":"Дополнительные колонки CSV","type":"map","when":{"format":"csv"}},
                    {"key":"csvEnsure","label":"Создать CSV даже без строк","type":"template","rows":2,"when":{"format":"csv"},
                     "hint":"Необязательно. По одному имени файла без расширения на строку."}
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
        let mut envelope = Envelope::default();
        if plan.order.iter().any(|node| node.kind == "program_audit") {
            let query = options.audit_query.trim();
            if query.chars().count() > 300 {
                return Err(Error::bad("Фраза для проверки должна быть не длиннее 300 символов"));
            }
            envelope.vars.insert("auditQuery".into(), query.to_owned());
        }
        self.spawn(
            &scenario,
            plan,
            start,
            "manual",
            envelope,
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
            let updated = connection.execute(
                "UPDATE scenarios SET schedule=?2, enabled=?3, revision=revision+1,
                 updated=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1 AND (?4 IS NULL OR revision=?4)",
                rusqlite::params![id, schedule, i64::from(input.enabled), input.revision],
            )?;
            if updated == 0 {
                return Err(Error::conflict("Сценарий уже изменили"));
            }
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
                    json_extract(output,'$.port'),node
             FROM run_steps WHERE run_id=?1 ORDER BY seq,rowid",
        )?;
        let rows = query.query_map([id], |row| {
            let node_id: String = row.get(0)?;
            let fallback = graph.as_ref().and_then(|graph| graph.nodes.iter().find(|node| node.id == node_id));
            let port: Option<String> = row.get(11)?;
            let stored_node: Option<Node> = row
                .get::<_, Option<String>>(12)?
                .and_then(|raw| serde_json::from_str(&raw).ok());
            let port_text = port.as_deref().map(|port| {
                stored_node
                    .as_ref()
                    .or(fallback)
                    .map(|node| port_label(node, port))
                    .unwrap_or_else(|| port.to_owned())
            });
            Ok(json!({
                "nodeId":node_id,"seq":row.get::<_,i64>(1)?,"status":row.get::<_,String>(2)?,
                "error":row.get::<_,Option<String>>(3)?,"started":row.get::<_,String>(4)?,"finished":row.get::<_,Option<String>>(5)?,
                "kind":row.get::<_,Option<String>>(6)?.or_else(|| fallback.map(|node| node.kind.clone())),
                "title":row.get::<_,Option<String>>(7)?.or_else(|| fallback.map(node_name)),
                "programId":row.get::<_,Option<i64>>(8)?,"programName":row.get::<_,Option<String>>(9)?,
                "programKind":row.get::<_,Option<String>>(10)?,"port":port,"portLabel":port_text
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
    // Вход шага нужен истории и «Повтору с шага». Укорачиваем строки постепенно, пока
    // снимок не влезет в лимит: так переменные, выходы нод и очередь перебора сохраняются
    // даже при переборе большого каталога, а не обрезаются до одного текста.
    for limit in [STEP_PREVIEW, 500, 150] {
        let preview = step_preview(envelope, &details_to_reload, limit);
        // Счётчик прерывается на превышении, поэтому слишком большой уровень почти ничего не стоит.
        if !json_exceeds(&preview, STEP_INPUT_LIMIT) {
            return preview.to_string();
        }
    }
    // Совсем тяжёлый случай: оставляем только то, без чего историю шага не прочитать.
    json!({
        "meta": envelope.meta,
        "text": take_chars(&envelope.text, STEP_PREVIEW),
        "log": envelope.log,
        "reloadProgramDetails": details_to_reload,
        "shortened": true,
        "cut": true
    })
    .to_string()
}

fn step_preview(envelope: &Envelope, details_to_reload: &Value, limit: usize) -> Value {
    // History retains the first five pending cards. Avoid serializing the rest just to trim it.
    let batch = envelope.batch.as_deref().map(|batch| {
        let seed = &batch.seed;
        json!({
            "node": batch.node,
            "pending": batch.pending.iter().take(5).collect::<Vec<_>>(),
            "seed": {
                "meta": shorten(&seed.meta, limit),
                "text": take_chars(&seed.text, limit),
                "html": take_chars(&seed.html, limit),
                "prompt": take_chars(&seed.prompt, limit),
                "vars": seed.vars.iter().map(|(key, value)| (key.clone(), json!(take_chars(value, limit)))).collect::<Map<_, _>>(),
                "outputs": seed.outputs.expand(|value| shorten(value, limit)),
                "program": shorten(&seed.program, limit),
                "programDetails": shorten(&seed.program_details, limit),
                "condition": shorten(&seed.condition_result, limit),
                "photos": shorten(&json!(seed.photos), limit),
                "files": [], "log": [],
            },
        })
    });
    json!({
        "meta": envelope.meta,
        "text": take_chars(&envelope.text, limit),
        "html": take_chars(&envelope.html, limit),
        "prompt": take_chars(&envelope.prompt, limit),
        "vars": envelope.vars.iter().map(|(key, value)| (key.clone(), json!(take_chars(value, limit)))).collect::<Map<_, _>>(),
        "outputs": envelope.outputs.expand(|value| shorten(value, limit)),
        "program": shorten(&envelope.program, limit),
        "reloadProgramDetails": details_to_reload,
        "condition": envelope.condition_result,
        "batch": batch.unwrap_or(Value::Null),
        "photos": shorten(&json!(envelope.photos), limit),
        "files": shorten(&json!(envelope.files), limit),
        "log": envelope.log,
        "write": envelope.write,
        "shortened": true
    })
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
    if let Some(scenario_id) = scenario_id {
        prune_scenario_steps(ctx, scenario_id);
    }
    let Ok(connection) = ctx.store.connection() else {
        return;
    };
    // Хвосты давно законченных прогонов — даже у сценариев, которые больше не запускают.
    let _ = connection.execute(
        "DELETE FROM run_steps WHERE run_id IN (
             SELECT id FROM runs
             WHERE finished IS NOT NULL AND finished < strftime('%Y-%m-%dT%H:%M:%fZ','now',?1)
         )",
        rusqlite::params![format!("-{STEP_DAYS} days")],
    );
}

/// Шаги без прогона остаются только от старых версий без каскадного удаления.
/// Это полный проход по таблице, поэтому он выполняется один раз при старте.
fn prune_orphan_steps(ctx: &Ctx) {
    if let Ok(connection) = ctx.store.connection() {
        let _ = connection.execute(
            "DELETE FROM run_steps WHERE run_id NOT IN (SELECT id FROM runs)",
            [],
        );
    }
}

/// Шаги держим только у последних KEEP_STEP_RUNS прогонов сценария.
fn prune_scenario_steps(ctx: &Ctx, scenario_id: &str) {
    let Ok(connection) = ctx.store.connection() else {
        return;
    };
    {
        let _ = connection.execute(
            "DELETE FROM run_steps WHERE run_id IN (
                 SELECT id FROM runs WHERE scenario_id=?1 AND id NOT IN (
                     SELECT id FROM runs WHERE scenario_id=?1 ORDER BY started DESC LIMIT ?2
                 )
             )",
            rusqlite::params![scenario_id, KEEP_STEP_RUNS],
        );
    }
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

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnostic {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub severity: &'static str,
    pub message: String,
}

impl Diagnostic {
    fn error(node_id: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            node_id: node_id.map(str::to_owned),
            severity: "error",
            message: message.into(),
        }
    }

    fn warning(node_id: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            node_id: node_id.map(str::to_owned),
            severity: "warning",
            message: message.into(),
        }
    }
}

fn is_valid_node_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn plan(graph: &Graph) -> Result<Plan> {
    plan_detailed(graph).map_err(|issues| {
        Error::bad(
            issues
                .into_iter()
                .next()
                .map(|issue| issue.message)
                .unwrap_or_else(|| "Граф сценария содержит ошибки".into()),
        )
    })
}

fn plan_detailed(graph: &Graph) -> std::result::Result<Plan, Vec<Diagnostic>> {
    if graph.nodes.is_empty() {
        return Err(vec![Diagnostic::error(None, "В сценарии нет ни одной ноды")]);
    }
    if graph.limits.steps == 0 || graph.limits.steps > MAX_LIMIT_STEPS {
        return Err(vec![Diagnostic::error(
            None,
            format!("Лимит шагов: от 1 до {MAX_LIMIT_STEPS}"),
        )]);
    }
    if graph.limits.minutes == 0 || graph.limits.minutes > MAX_LIMIT_MINUTES {
        return Err(vec![Diagnostic::error(
            None,
            format!("Лимит времени: от 1 до {MAX_LIMIT_MINUTES} минут"),
        )]);
    }
    if let Some(extra) = graph
        .nodes
        .iter()
        .filter(|node| node.kind == "program_each")
        .nth(1)
    {
        return Err(vec![Diagnostic::error(
            Some(&extra.id),
            "В сценарии поддерживается один перебор программ",
        )]);
    }
    if graph.nodes.len() > MAX_NODES {
        return Err(vec![Diagnostic::error(
            None,
            format!("В одном сценарии пока не больше {MAX_NODES} нод"),
        )]);
    }
    let mut index: HashMap<&str, &Node> = HashMap::new();
    let mut issues: Vec<Diagnostic> = Vec::new();
    for node in &graph.nodes {
        if node.id.trim().is_empty() {
            issues.push(Diagnostic::error(None, "У ноды пустой идентификатор"));
            continue;
        }
        if !is_valid_node_id(&node.id) {
            issues.push(Diagnostic::error(
                Some(&node.id),
                format!(
                    "Идентификатор ноды «{}» должен содержать только латиницу, цифры, - и _ (до 64 знаков)",
                    node.id
                ),
            ));
            continue;
        }
        if !KINDS.contains(&node.kind.as_str()) {
            issues.push(Diagnostic::error(
                Some(&node.id),
                format!("Неизвестная нода сценария: {}", node.kind),
            ));
            continue;
        }
        if let Err(error) = validate_node(node) {
            issues.push(Diagnostic::error(Some(&node.id), error.1));
        }
        if index.insert(node.id.as_str(), node).is_some() {
            issues.push(Diagnostic::error(
                Some(&node.id),
                "Идентификаторы нод повторяются",
            ));
        }
    }
    if !issues.is_empty() {
        return Err(issues);
    }
    let mut outgoing: HashMap<&str, Vec<&Edge>> = HashMap::new();
    let mut incoming: HashMap<&str, &str> = HashMap::new();
    for edge in &graph.edges {
        let Some(from) = index.get(edge.from.as_str()) else {
            return Err(vec![Diagnostic::error(
                None,
                "Связь ссылается на несуществующую ноду",
            )]);
        };
        if !index.contains_key(edge.to.as_str()) {
            return Err(vec![Diagnostic::error(
                Some(&edge.from),
                "Связь ссылается на несуществующую ноду",
            )]);
        }
        if edge.from == edge.to {
            return Err(vec![Diagnostic::error(
                Some(&edge.from),
                "Нода не может ссылаться на саму себя",
            )]);
        }
        let ports = node_ports(from);
        match (&ports, edge.port.as_deref()) {
            (None, Some(_)) => {
                return Err(vec![Diagnostic::error(
                    Some(&edge.from),
                    "У этой ноды нет именованного выхода",
                )]);
            }
            (Some(ports), _) if ports.is_empty() => {
                return Err(vec![Diagnostic::error(
                    Some(&edge.from),
                    format!("После «{}» цепочка не продолжается", node_name(from)),
                )]);
            }
            (Some(_), None) => {
                return Err(vec![Diagnostic::error(
                    Some(&edge.from),
                    format!("У связи из «{}» выберите ветку", node_name(from)),
                )]);
            }
            (Some(ports), Some(port)) if !ports.contains(&port) => {
                return Err(vec![Diagnostic::error(
                    Some(&edge.from),
                    format!("У «{}» нет такой ветки", node_name(from)),
                )]);
            }
            _ => {}
        }
        let exits = outgoing.entry(edge.from.as_str()).or_default();
        if ports.is_some() {
            if exits.iter().any(|done| done.port == edge.port) {
                return Err(vec![Diagnostic::error(
                    Some(&edge.from),
                    format!("У «{}» этот выход уже подключён", node_name(from)),
                )]);
            }
        } else if !exits.is_empty() {
            return Err(vec![Diagnostic::error(
                Some(&edge.from),
                "Из одной ноды можно вести только одну связь — ветвление делает «Условие»",
            )]);
        }
        exits.push(edge);
        if incoming
            .insert(edge.to.as_str(), edge.from.as_str())
            .is_some()
        {
            return Err(vec![Diagnostic::error(
                Some(&edge.to),
                "К ноде можно подключить только один вход",
            )]);
        }
    }
    for node in &graph.nodes {
        if node.kind == "program_each" {
            let exits = outgoing.get(node.id.as_str());
            if program_branch(node).is_some() {
                let has_program = exits.is_some_and(|exits| {
                    exits
                        .iter()
                        .any(|edge| edge.port.as_deref() == Some("program"))
                });
                if !has_program {
                    issues.push(Diagnostic::error(
                        Some(&node.id),
                        "Подключите основную ветку «программа» после перебора программ",
                    ));
                }
            } else if exits.is_none() {
                issues.push(Diagnostic::error(
                    Some(&node.id),
                    "Подключите действия после перебора программ",
                ));
            }
        }
        if matches!(node.kind.as_str(), "condition" | "switch")
            && !outgoing.contains_key(node.id.as_str())
        {
            issues.push(Diagnostic::error(
                Some(&node.id),
                format!("У «{}» не подключён ни один выход", node_name(node)),
            ));
        }
    }
    if !issues.is_empty() {
        return Err(issues);
    }
    let mut starts = graph
        .nodes
        .iter()
        .filter(|node| !incoming.contains_key(node.id.as_str()));
    let Some(start) = starts.next() else {
        return Err(vec![Diagnostic::error(
            None,
            "В сценарии все ноды замкнуты в цикл",
        )]);
    };
    if let Some(extra) = starts.next() {
        return Err(vec![Diagnostic::error(
            Some(&extra.id),
            "В цепочке должна быть ровно одна первая нода",
        )]);
    }
    if start.kind != "source" {
        return Err(vec![Diagnostic::error(
            Some(&start.id),
            "Сценарий должен начинаться с источника",
        )]);
    }
    // Обход в глубину: у ветки true приоритет, чтобы порядок шагов читался сверху вниз.
    let mut order: Vec<Node> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = vec![start.id.as_str()];
    while let Some(current) = stack.pop() {
        if !seen.insert(current) {
            return Err(vec![Diagnostic::error(
                Some(current),
                "В сценарии есть цикл",
            )]);
        }
        order.push(index[current].clone());
        let mut nexts: Vec<&str> = outgoing
            .get(current)
            .map(|exits| {
                let mut exits = exits.clone();
                // Ветки идут в порядке выходов ноды: да, нет; варианты развилки, затем «иначе».
                let ports = node_ports(index[current]).unwrap_or_default();
                exits.sort_by_key(|edge| {
                    edge.port
                        .as_deref()
                        .and_then(|port| ports.iter().position(|item| *item == port))
                });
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
        let orphan = graph
            .nodes
            .iter()
            .find(|node| !seen.contains(node.id.as_str()))
            .map(|node| node.id.as_str());
        return Err(vec![Diagnostic::error(
            orphan,
            "В цепочке есть ноды, не связанные с первой",
        )]);
    }
    if order.len() > graph.limits.steps.max(1) {
        return Err(vec![Diagnostic::error(
            None,
            format!("Цепочка длиннее лимита в {} шагов", graph.limits.steps),
        )]);
    }
    // Проверяем совместимость колонок у CSV-экспортов с одинаковым статическим именем файла.
    let mut csv_schemas: HashMap<String, Vec<String>> = HashMap::new();
    for node in &order {
        if node.kind != "export" || node.config["format"] != "csv" {
            continue;
        }
        let raw_name = node.config["filename"].as_str().unwrap_or_default().trim();
        if raw_name.is_empty() || raw_name.contains("{{") {
            continue;
        }
        let file = safe_filename(&take_chars(raw_name, 120), "csv");
        let cols: Vec<String> = node.config["csvColumns"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(key, _)| key.clone())
            .collect();
        if let Some(expected) = csv_schemas.get(&file) {
            if expected != &cols {
                issues.push(Diagnostic::error(
                    Some(&node.id),
                    format!("У CSV «{file}» в разных ветках должны совпадать дополнительные колонки"),
                ));
            }
        } else {
            csv_schemas.insert(file, cols);
        }
    }
    if !issues.is_empty() {
        return Err(issues);
    }
    Ok(Plan {
        order,
        edges: graph.edges.clone(),
        limits: graph.limits.clone(),
    })
}

/// Неблокирующие предупреждения по семантике цепочки (порядок нод и наличие нужных данных).
fn collect_warnings(plan: &Plan) -> Vec<Diagnostic> {
    #[derive(Clone, Copy)]
    struct Scope {
        has_program: bool,
        in_batch: bool,
        has_photos: bool,
        has_sections: bool,
    }
    let mut warnings = Vec::new();
    let start = plan.start();
    let initial = Scope {
        has_program: start.kind == "source" && start.config["from"] == "program",
        in_batch: false,
        has_photos: false,
        has_sections: false,
    };
    let mut stack = vec![(start.id.as_str(), initial)];
    while let Some((id, mut scope)) = stack.pop() {
        let Some(node) = plan.node(id) else { continue };
        match node.kind.as_str() {
            "program_each" => {
                scope.has_program = true;
                scope.in_batch = true;
                scope.has_photos = false;
                scope.has_sections = false;
            }
            "program_data" => {
                if !scope.has_program {
                    warnings.push(Diagnostic::warning(
                        Some(&node.id),
                        "Ноде «Данные программы» нужна карточка: добавьте выше «Перебор программ»",
                    ));
                }
                let data_scope = ProgramDataScope::from_node(node);
                scope.has_photos |= data_scope.photos;
                scope.has_sections |= data_scope.sections;
            }
            "program_write" if !scope.has_program => {
                warnings.push(Diagnostic::warning(
                    Some(&node.id),
                    "Ноде записи нужна карточка: добавьте выше «Перебор программ»",
                ));
            }
            "export" if node.config["format"] == "csv" && !scope.has_program => {
                warnings.push(Diagnostic::warning(
                    Some(&node.id),
                    "CSV со списком программ требует карточку: добавьте выше «Перебор программ»",
                ));
            }
            "condition" => {
                if let Ok((path, _)) = condition_field(&node.config) {
                    if path.starts_with("program.") && !scope.has_program {
                        warnings.push(Diagnostic::warning(
                            Some(&node.id),
                            "Условие проверяет поля карточки, но выше нет «Перебора программ»",
                        ));
                    } else if path.starts_with("programDetails.photos") && !scope.has_photos {
                        warnings.push(Diagnostic::warning(
                            Some(&node.id),
                            "Для проверки фото добавьте выше «Данные программы» (с загрузкой фото)",
                        ));
                    } else if (path.starts_with("programDetails.routes")
                        || path.starts_with("programDetails.schedules"))
                        && !scope.has_sections
                    {
                        warnings.push(Diagnostic::warning(
                            Some(&node.id),
                            "Для проверки маршрутов и расписаний добавьте выше «Данные программы»",
                        ));
                    } else if path.starts_with("programDetails.")
                        && !scope.has_photos
                        && !scope.has_sections
                    {
                        warnings.push(Diagnostic::warning(
                            Some(&node.id),
                            "Условие проверяет данные программы, но выше нет ноды «Данные программы»",
                        ));
                    }
                }
            }
            "agent" if node.config["taskKind"] == "image_matches" => {
                let images = node.config["images"]
                    .as_str()
                    .unwrap_or("{{ programDetails.photos }}");
                if images.contains("programDetails.photos") && !scope.has_photos {
                    warnings.push(Diagnostic::warning(
                        Some(&node.id),
                        "Сравнению изображений нужны фото: добавьте выше «Данные программы» (фото)",
                    ));
                }
            }
            "stop" if node.config["action"].as_str().unwrap_or("skip") == "skip" && !scope.in_batch => {
                warnings.push(Diagnostic::warning(
                    Some(&node.id),
                    "Вне «Перебора программ» действие «Перейти к следующей программе» просто завершит прогон",
                ));
            }
            _ => {}
        }
        for edge in plan.edges.iter().filter(|edge| edge.from == id).rev() {
            stack.push((edge.to.as_str(), scope));
        }
    }
    warnings
}

/// Варианты «Развилки» в порядке веток.
fn switch_cases(config: &Value) -> Vec<String> {
    config["cases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|case| !case.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Именованные выходы ноды. `None` — один обычный выход без имени,
/// пустой список — у ноды выходов нет («Завершить»).
fn node_ports(node: &Node) -> Option<Vec<&'static str>> {
    match node.kind.as_str() {
        "program_each" if program_branch(node).is_some() => Some(vec!["program", "error"]),
        "condition" => Some(vec!["true", "false"]),
        "switch" => {
            let count = switch_cases(&node.config).len().min(MAX_CASES);
            Some(CASE_PORTS[..count].iter().copied().chain([DEFAULT_PORT]).collect())
        }
        "stop" => Some(Vec::new()),
        _ => None,
    }
}

fn program_branch(node: &Node) -> Option<&'static str> {
    (node.config["onError"] == "branch").then_some("program")
}

/// Подпись ветки для журнала: «да», «нет», вариант развилки или «иначе».
fn port_label(node: &Node, port: &str) -> String {
    match (node.kind.as_str(), port) {
        ("program_each", "program") => "программа".into(),
        ("program_each", "error") => "ошибка".into(),
        ("condition", "true") => "да".into(),
        ("condition", "false") => "нет".into(),
        ("switch", DEFAULT_PORT) => "иначе".into(),
        ("switch", port) => CASE_PORTS
            .iter()
            .position(|case| *case == port)
            .and_then(|index| switch_cases(&node.config).get(index).cloned())
            .unwrap_or_else(|| port.to_owned()),
        _ => port.to_owned(),
    }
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
        "program_audit" => {
            let url = text("url");
            if !url.contains("{{") {
                crate::program_audit::validate_url(&url)?;
            }
        }
        "template" => {
            if text("template").trim().is_empty() {
                return Err(Error::bad(format!(
                    "У шаблона «{}» пустое содержимое",
                    node_name(node)
                )));
            }
        }
        "variables" => {
            variable_values(&node.config)?;
        }
        "agent" => {
            let provider = text("agent");
            if provider.trim().is_empty() {
                return Err(Error::bad("У ноды агента не выбран провайдер"));
            }
            if !VALID_AGENTS.contains(&provider.as_str()) {
                return Err(Error::bad(format!("Неизвестный провайдер агента: {provider}")));
            }
            let task = text("taskKind");
            if !VALID_TASK_KINDS.contains(&task.as_str()) {
                return Err(Error::bad(format!("Неизвестный тип задачи агента: {task}")));
            }
            if task == "image_matches" {
                if node
                    .config
                    .get("images")
                    .is_some_and(|value| value.as_str().is_none_or(|raw| raw.trim().is_empty()))
                {
                    return Err(Error::bad("Укажите список изображений для сравнения"));
                }
                let targets = text("imageTargetIds");
                if !targets.trim().is_empty() && !targets.contains("{{") {
                    let parsed: Vec<u64> = serde_json::from_str(&targets)
                        .map_err(|_| Error::bad("Ожидался JSON-массив ID целевых фото"))?;
                    if parsed.contains(&0) {
                        return Err(Error::bad("В списке целевых фото указан неверный ID"));
                    }
                }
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
            let selection = text("selection");
            if !matches!(selection.as_str(), "" | "names" | "ids" | "catalog") {
                return Err(Error::bad("Выберите способ отбора программ"));
            }
            if !matches!(text("onError").as_str(), "" | "stop" | "branch") {
                return Err(Error::bad("Выберите действие при ошибке карточки"));
            }
            if !matches!(text("published").as_str(), "" | "active" | "all") {
                return Err(Error::bad("Выберите режим публикации программ"));
            }
            let kind = text("kind");
            if selection == "ids" {
                if !matches!(kind.as_str(), "" | "all" | "excursion" | "tour") {
                    return Err(Error::bad("Выберите тип программ для поиска"));
                }
                selected_programs(&node.config)?;
            } else {
                if !["all", "excursion", "tour"].contains(&kind.as_str()) {
                    return Err(Error::bad("Выберите тип программ для поиска"));
                }
                if selection != "catalog"
                    && node
                        .config
                        .get("names")
                        .is_some_and(|value| value.as_str().is_none_or(|raw| raw.trim().is_empty()))
                {
                    return Err(Error::bad("Укажите названия программ или подстановку, например {{ text }}"));
                }
            }
            program_concurrency(&node.config)?;
        }
        "program_write" if node.config["operation"] == "copy_photo_source" => {
            legacy_photo_pair(&node.config)?;
        }
        "program_write" if node.config["operation"] == "copy_photo_field" => {
            copy_photo_field(&node.config)?;
            if !matches!(text("approval").as_str(), "" | "required" | "automatic") {
                return Err(Error::bad("Выберите режим подтверждения записи фото"));
            }
        }
        "program_write" => {
            if !["update", "delete"].contains(&text("operation").as_str()) {
                return Err(Error::bad("Выберите действие с программой админки"));
            }
        }
        "approval" => {}
        "switch" => {
            if node.config["value"].as_str().is_none_or(|value| value.trim().is_empty()) {
                return Err(Error::bad(format!("У «{}» укажите, что сравниваем", node_name(node))));
            }
            if !["equals", "contains", "starts"].contains(&node.config["mode"].as_str().unwrap_or("equals")) {
                return Err(Error::bad("Выберите, как сравнивать значение"));
            }
            let cases = switch_cases(&node.config);
            if cases.is_empty() || cases.len() > MAX_CASES {
                return Err(Error::bad(format!("У «{}» укажите от 1 до {MAX_CASES} веток", node_name(node))));
            }
            let mut seen = HashSet::new();
            for case in &cases {
                if case.chars().count() > 200 || !seen.insert(case.to_lowercase()) {
                    return Err(Error::bad(format!("Ветки «{}» должны быть разными и не длиннее 200 знаков", node_name(node))));
                }
            }
        }
        "transform" => {
            let operation = node.config["operation"].as_str().unwrap_or("strip_html");
            if !TRANSFORM_OPERATIONS.contains(&operation) {
                return Err(Error::bad("Выберите, что сделать с текстом"));
            }
            match operation {
                "truncate" if !transform_limit(&node.config).is_some_and(|limit| (1..=100_000).contains(&limit)) => {
                    return Err(Error::bad("Укажите, сколько знаков оставить: от 1 до 100 000"));
                }
                "replace" => {
                    let find = node.config["find"].as_str().unwrap_or_default();
                    if find.is_empty() || find.chars().count() > 500 {
                        return Err(Error::bad("Укажите, что найти (до 500 знаков)"));
                    }
                    if node.config["regex"] == "regex" {
                        transform_regex(find)?;
                    }
                }
                "json_field" if node.config["path"].as_str().is_none_or(|path| path.trim().is_empty()) => {
                    return Err(Error::bad("Укажите путь к полю JSON, например seo.title"));
                }
                _ => {}
            }
            if node.config["target"] == "var" {
                let name = node.config["variable"].as_str().unwrap_or_default();
                variable_values(&json!({"values": {name: ""}}))?;
            }
        }
        "stop" => {
            if !["skip", "finish", "fail"].contains(&node.config["action"].as_str().unwrap_or("skip")) {
                return Err(Error::bad("Выберите, как завершить"));
            }
        }
        "photo" => {
            let source = text("source");
            if RETIRED_PHOTO_SOURCES.contains(&source.as_str()) {
                return Err(Error::bad(retired_photo_source(node)));
            }
            if !["commons", "local"].contains(&source.as_str()) {
                return Err(Error::bad("У ноды фото выберите источник"));
            }
            if source == "commons" && text("query").trim().is_empty() {
                return Err(Error::bad(format!(
                    "У ноды фото «{}» пустой запрос",
                    node_name(node)
                )));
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
            if let Some(ensure) = node.config.get("csvEnsure") {
                let Some(text) = ensure.as_str() else {
                    return Err(Error::bad("Поле «Создать CSV даже без строк» должно быть строкой"));
                };
                let lines: Vec<_> = text
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .collect();
                if lines.len() > 20 || lines.iter().any(|line| line.chars().count() > 120) {
                    return Err(Error::bad("Укажите до 20 имён CSV не длиннее 120 знаков"));
                }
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
    let deadline = Instant::now() + Duration::from_secs(plan.limits.minutes.saturating_mul(60));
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
    // Первый шаг текущей программы перебора: входы прошлых программ сжимаем.
    let mut iteration_from = None::<usize>;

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
        if node.kind == "program_each" {
            if let Some(from) = iteration_from {
                compact_step_inputs(&ctx, &run_id, from, seq);
            }
            iteration_from = Some(seq);
        }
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

        // «Завершить» тоже обрабатывает движок: оно решает, куда идти дальше.
        if node.kind == "stop" {
            let action = node.config["action"].as_str().unwrap_or("skip");
            let message = render(node.config["message"].as_str().unwrap_or_default(), &Fields(&envelope)).trim().to_owned();
            let line = match action {
                "fail" => "остановлено с ошибкой",
                "finish" => "прогон закончен досрочно",
                _ if envelope.batch.as_ref().is_some_and(|batch| !batch.pending.is_empty()) => "программа пропущена",
                _ => "прогон закончен",
            };
            push_log(&mut envelope, if message.is_empty() { format!("«{}»: {line}", node_name(node)) } else { format!("«{}»: {line} — {message}", node_name(node)) });
            envelope.outputs.insert(&node.id, node_output(&envelope));
            let output = step_output(node, &envelope, None);
            if action == "fail" {
                let error = if message.is_empty() { format!("Прогон остановлен нодой «{}»", node_name(node)) } else { message };
                let _ = step_finish(&ctx, &run_id, seq, "error", &output, Some(&error));
                status = "error";
                failure = Some(error);
                break;
            }
            let _ = step_finish(&ctx, &run_id, seq, "done", &output, None);
            if action == "finish" {
                if let Some(batch) = envelope.batch.as_mut() {
                    batch.pending.clear();
                }
                break;
            }
            current = batch_next(&envelope);
            if let Some(next) = current.as_deref() {
                persist_progress(&ctx, &run_id, next, &envelope);
            }
            continue;
        }

        let mut skip_write = false;
        if node.kind == "program_write" && !automatic_photo_copy(node) && !dry && !envelope.write.as_ref().is_some_and(|write| write.approved && write.node == node.id) {
            let prepared = if matches!(node.config["operation"].as_str(), Some("copy_photo_source" | "copy_photo_field")) {
                tokio::select! {
                    outcome = tokio::time::timeout_at(deadline, prepare_photo_source_copy(&ctx, node, &mut envelope)) => {
                        outcome.unwrap_or_else(|_| Err(Error::bad("Сравнение фото превысило лимит времени сценария")))
                    }
                    () = handle.wait_until_cancelled() => {
                        let _ = step_finish(&ctx, &run_id, seq, "skipped", &json!({}), None);
                        status = "cancelled";
                        break;
                    }
                }
            } else {
                prepare_program_write(node, &mut envelope)
            };
            match prepared.and_then(|message|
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
            "program_audit" => Duration::from_secs(plan.limits.minutes.saturating_mul(60)),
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
            } else if node.kind == "program_audit" || (node.kind == "agent" && node.config["taskKind"] == "image_matches") {
                tokio::select! {
                    outcome = tokio::time::timeout_at(deadline.min(Instant::now() + limit), step) => outcome,
                    () = handle.wait_until_cancelled() => {
                        let _ = step_finish(&ctx, &run_id, seq, "skipped", &json!({}), None);
                        status = "cancelled";
                        break;
                    }
                }
            } else {
                tokio::time::timeout_at(deadline.min(Instant::now() + limit), step).await
            }
        };
        match outcome {
            Ok(Ok(port)) => {
                envelope.outputs.insert(&node.id, node_output(&envelope));
                if envelope.outputs.json_len() > ENVELOPE_LIMIT {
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
                if let Some(port) = port.filter(|_| current.is_none()) {
                    let label = port_label(node, port);
                    let end = if batch_next(&envelope).is_some() { "переходим к следующей программе" } else { "прогон закончен" };
                    push_log(&mut envelope, format!("ветка «{label}» не подключена — {end}"));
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
                if let Some(next) = program_error(&plan, node, &mut envelope, &error.1) {
                    persist_progress(&ctx, &run_id, &next, &envelope);
                    current = Some(next);
                    continue;
                }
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
                if Instant::now() < deadline
                    && let Some(next) = program_error(&plan, node, &mut envelope, message)
                {
                    persist_progress(&ctx, &run_id, &next, &envelope);
                    current = Some(next);
                    continue;
                }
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
    if node_site_url_need(node) != SiteUrlNeed::No {
        ensure_site_url(ctx, envelope).await?;
    }
    match node.kind.as_str() {
        "source" => source(ctx, &node.config, envelope, prefetch).await?,
        "program_each" => {
            each_program(ctx, node, envelope, dry, prefetch).await?;
            return Ok(program_branch(node));
        }
        "program_data" => {
            let prefetched = prefetch.details().await;
            read_program_details(ctx, envelope, ProgramDataScope::from_node(node), prefetched).await?;
        }
        "program_audit" => {
            let fetched = prefetch.page().await;
            program_audit(ctx, run_id, node, envelope, dry, fetched).await?
        }
        "program_write" if automatic_photo_copy(node) => write_photo_fields_automatically(ctx, node, envelope, dry).await?,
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
        "switch" => return Ok(Some(switch(node, envelope))),
        "transform" => transform(&node.config, envelope)?,
        "stop" => return Err(Error::bad("Завершение обрабатывается движком")),
        "approval" => return Err(Error::bad("Подтверждение обрабатывается движком")),
        other => return Err(Error::bad(format!("Неизвестная нода сценария: {other}"))),
    }
    Ok(None)
}

/// Ссылка текущей карточки на сайте: запрашивается перед нодой, которой она нужна.
/// Так карточки, отсеянные раньше «Условием», не тратят запрос к админке.
async fn ensure_site_url(ctx: &Ctx, envelope: &mut Envelope) -> Result<()> {
    let kind = envelope.meta["kind"].as_str().filter(|kind| ["tour", "excursion"].contains(kind));
    let id = envelope.meta["programId"].as_u64();
    if let (Some(kind), Some(id)) = (kind, id)
        && envelope.meta["siteUrl"].is_null()
    {
        let kind = kind.to_owned();
        envelope.meta["siteUrl"] = ctx.cms.program_site_url(&kind, id).await?;
    }
    Ok(())
}

async fn source(ctx: &Ctx, config: &Value, envelope: &mut Envelope, prefetch: &mut ProgramPrefetch) -> Result<()> {
    match config["from"].as_str().unwrap_or("cms") {
        "cms" => {
            if !prefetch.load_catalog {
                envelope.text.clear();
                envelope.meta = json!({"kind":"cms"});
                push_log(envelope, "Админка: каталог не требуется для выбора по ID".into());
                return Ok(());
            }
            let catalog = program_catalog(ctx, &["excursion","tour"]).await?;
            let rows: Vec<_> = catalog.iter().map(|entry| json!({"name":entry.name,"id":entry.target.id,"kind":entry.target.kind})).collect();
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

/// Переменные, которые «Устаревшие условия» оставляют для следующих нод в переборе.
pub(crate) const AUDIT_VARS: &[&str] = &[
    "auditStatus", "auditCount", "auditReason", "auditEnd", "auditQuote", "auditUrl", "auditError",
];
const AUDIT_FOUND: &str = "найдено";
const AUDIT_CLEAN: &str = "чисто";
const AUDIT_FAILED: &str = "ошибка";

async fn program_audit(
    ctx: &Ctx, run_id: &str, node: &Node, envelope: &mut Envelope, dry: bool,
    fetched: Option<crate::program_audit::FetchedPage>,
) -> Result<()> {
    let phrases = render(node.config["phrases"].as_str().unwrap_or_default(), &Fields(envelope));
    // Пустое поле в ноде — значит, берём фразу, которую ввели при запуске.
    let phrases = if phrases.trim().is_empty() {
        envelope.vars.get("auditQuery").cloned().unwrap_or_default()
    } else {
        phrases
    };
    let url = render(node.config["url"].as_str().unwrap_or_default(), &Fields(envelope)).trim().to_owned();
    // После «Перебора программ» проверяем только текущую карточку. Своего обхода
    // каталога в переборе нет: иначе карта сайта читалась бы заново на каждой карточке.
    if envelope.meta["programId"].as_u64().is_some() {
        let url = if url.is_empty() {
            envelope.meta["siteUrl"].as_str().unwrap_or_default().trim().to_owned()
        } else {
            url
        };
        return audit_current_program(envelope, &url, &phrases, dry, fetched).await;
    }
    if dry {
        envelope.text = "Холостой прогон проверки сроков".into();
        return Ok(());
    }
    let report = crate::program_audit::scan(&url, &phrases).await?;
    let directory = ctx.data.join("exports").join(run_id);
    std::fs::create_dir_all(&directory).map_err(Error::internal)?;
    let name = format!("audit-{}.csv", Uuid::new_v4());
    std::fs::write(directory.join(&name), &report.csv).map_err(Error::internal)?;
    envelope.files.push(json!({
        "name": name, "runId": run_id, "format": "csv", "size": report.csv.len()
    }));
    envelope.text = report.summary;
    push_log(envelope, envelope.text.clone());
    Ok(())
}

/// Проверка одной карточки внутри перебора. Ошибка страницы не обрывает весь
/// прогон: карточка получает статус «ошибка», а перебор идёт дальше.
async fn audit_current_program(
    envelope: &mut Envelope, url: &str, phrases: &str, dry: bool,
    fetched: Option<crate::program_audit::FetchedPage>,
) -> Result<()> {
    for key in AUDIT_VARS {
        envelope.vars.remove(*key);
    }
    let name = envelope.meta["name"].as_str().unwrap_or_default().to_owned();
    envelope.vars.insert("auditUrl".into(), url.to_owned());
    if dry {
        envelope.vars.insert("auditStatus".into(), AUDIT_CLEAN.into());
        envelope.vars.insert("auditCount".into(), "0".into());
        push_log(envelope, format!("Устаревшие условия: холостой прогон, «{name}» не проверяли"));
        return Ok(());
    }
    let result = if url.is_empty() {
        Err(Error::bad("У карточки нет ссылки на сайт — вероятно, она не опубликована"))
    } else {
        crate::program_audit::check_page(url, phrases, fetched).await
    };
    match result {
        Ok(page) => {
            let mut reasons: Vec<&str> = Vec::new();
            let mut ends: Vec<String> = Vec::new();
            let mut quotes: Vec<&str> = Vec::new();
            for hit in &page.hits {
                if !reasons.contains(&hit.reason) { reasons.push(hit.reason); }
                let end = hit.end_text();
                if !end.is_empty() && !ends.contains(&end) { ends.push(end); }
                if !quotes.contains(&hit.quote.as_str()) { quotes.push(&hit.quote); }
            }
            let count = page.hits.len();
            let status = if count > 0 { AUDIT_FOUND } else { AUDIT_CLEAN };
            envelope.vars.insert("auditUrl".into(), page.url.clone());
            envelope.vars.insert("auditStatus".into(), status.into());
            envelope.vars.insert("auditCount".into(), count.to_string());
            envelope.vars.insert("auditReason".into(), reasons.join("; "));
            envelope.vars.insert("auditEnd".into(), ends.join(", "));
            envelope.vars.insert("auditQuote".into(), take_chars(&quotes.join(" | "), STORE_PREVIEW));
            let found = if count > 0 { format!("находок — {count}: {}", reasons.join("; ")) } else { "всё актуально".into() };
            push_log(envelope, format!("Устаревшие условия · «{name}»: {found}"));
        }
        Err(error) => {
            envelope.vars.insert("auditStatus".into(), AUDIT_FAILED.into());
            envelope.vars.insert("auditCount".into(), "0".into());
            envelope.vars.insert("auditError".into(), error.1.clone());
            push_log(envelope, format!("Устаревшие условия · «{name}»: не проверена — {}", error.1));
        }
    }
    Ok(())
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

fn program_error(plan: &Plan, node: &Node, envelope: &mut Envelope, message: &str) -> Option<String> {
    let batch = envelope.batch.as_ref()?;
    if node.kind == "export" || envelope.vars.contains_key("programError") || envelope.meta["programId"].is_null() {
        return None;
    }
    let next = plan.next_id(&batch.node, Some("error"))?;
    envelope.vars.insert("programError".into(), message.into());
    push_log(envelope, format!("Карточка пропущена: {message}"));
    Some(next)
}

fn response_json(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix("```json").or_else(|| text.strip_prefix("```"))
        .and_then(|text| text.strip_suffix("```")).map(str::trim).unwrap_or(text)
}

fn normalized_name(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Опубликованные карточки и число строк без признака публикации (они остаются).
fn published_only(catalog: ProgramCatalog) -> (ProgramCatalog, usize) {
    let unknown = catalog.iter().filter(|entry| entry.active.is_none()).count();
    (catalog.into_iter().filter(|entry| entry.active != Some(false)).collect(), unknown)
}

async fn program_catalog(ctx: &Ctx, kinds: &[&str]) -> Result<ProgramCatalog> {
    let mut catalog = Vec::new();
    for kind in kinds {
        let list = ctx.cms.list(kind).await?;
        for row in list.as_array().into_iter().flatten() {
            if let Some(entry) = catalog_entry(kind, row) {
                catalog.push(entry);
            }
        }
    }
    Ok(catalog)
}

fn selected_programs(config: &Value) -> Result<Vec<SelectedProgram>> {
    let raw = config["programIds"].as_str().unwrap_or_default();
    let programs: Vec<SelectedProgram> = serde_json::from_str(raw)
        .map_err(|_| Error::bad("Укажите JSON-список программ с полями kind и id"))?;
    let mut keys = HashSet::new();
    if programs.is_empty() || programs.iter().any(|entry| {
        !matches!(entry.target.kind.as_str(), "excursion" | "tour") || entry.target.id == 0
            || !keys.insert((&entry.target.kind, entry.target.id))
            || entry.photo_ids.as_ref().is_some_and(|ids| ids.contains(&0))
    }) {
        return Err(Error::bad("В списке программ есть неверные или повторяющиеся ID либо список пуст"));
    }
    Ok(programs)
}

async fn each_program(ctx: &Ctx, node: &Node, envelope: &mut Envelope, dry: bool, prefetch: &mut ProgramPrefetch) -> Result<()> {
    let by_id = node.config["selection"] == "ids";
    let selected = if by_id && prefetch.selected_photos.is_none() {
        let selected = selected_programs(&node.config)?;
        prefetch.selected_photos = Some(selected.iter().filter_map(|entry|
            Some(((entry.target.kind.clone(), entry.target.id), entry.photo_ids.clone()?))).collect());
        Some(selected)
    } else {
        None
    };
    let mut batch = if let Some(batch) = envelope.batch.take().filter(|batch| batch.node == node.id) {
        batch
    } else if by_id {
        let selected = match selected {
            Some(selected) => selected,
            None => selected_programs(&node.config)?,
        };
        let pending = selected.into_iter().map(|entry| entry.target).collect();
        Box::new(ProgramBatch {node:node.id.clone(),pending,seed:batch_seed(envelope)})
    } else {
        let kinds: &[&str] = match node.config["kind"].as_str() {
            Some("excursion") => &["excursion"],
            Some("tour") => &["tour"],
            _ => &["excursion", "tour"],
        };
        let catalog = match prefetch.catalog.take() {
            Some(mut catalog) => {
                catalog.retain(|entry| kinds.contains(&entry.target.kind.as_str()));
                catalog
            }
            None => program_catalog(ctx, kinds).await?,
        };
        let mut pending = VecDeque::new();
        let mut seen = HashSet::new();
        // Тип экскурсии по ID — для пакетной загрузки.
        let types: HashMap<u64, u64> = catalog.iter()
            .filter(|entry| entry.target.kind == "excursion")
            .filter_map(|entry| Some((entry.target.id, entry.type_id?)))
            .collect();
        if node.config["selection"] == "catalog" {
            let total = catalog.len();
            let catalog = if node.config["published"] == "active" {
                let (kept, unknown) = published_only(catalog);
                let note = if unknown > 0 {
                    format!(". У {unknown} в списке нет признака публикации — оставлены, проверьте их «Условием»")
                } else {
                    String::new()
                };
                push_log(envelope, format!("Перебор: опубликованных — {} из {total}{note}", kept.len()));
                kept
            } else {
                catalog
            };
            for entry in catalog {
                if seen.insert((entry.target.kind.clone(), entry.target.id)) {
                    pending.push_back(entry.target);
                }
            }
            if pending.is_empty() {
                return Err(Error::bad("В каталоге нет опубликованных программ этого типа"));
            }
        } else {
            let source = render(node.config["names"].as_str().unwrap_or("{{ text }}"), &Fields(envelope));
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
            for entry in catalog {
                index.entry(normalized_name(&entry.name)).or_default().push(entry.target);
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
        prefetch.load_bulk(&ctx.cms, &pending, &types, envelope).await;
        Box::new(ProgramBatch {node:node.id.clone(),pending,seed:batch_seed(envelope)})
    };
    let target = batch.pending.pop_front().ok_or_else(|| Error::bad("Нет программ для перебора"))?;
    let files = std::mem::take(&mut envelope.files);
    let log = std::mem::take(&mut envelope.log);
    *envelope = batch.seed.clone();
    envelope.files = files;
    envelope.log = log;
    envelope.meta = json!({"kind":target.kind,"programId":target.id});
    envelope.batch = Some(batch);
    if let Some(ids) = prefetch.selected_photos.as_ref().and_then(|photos| photos.get(&(target.kind.clone(), target.id))) {
        envelope.vars.insert("programPhotoIds".into(), serde_json::to_string(ids).map_err(Error::internal)?);
    }
    let data = prefetch.card(&ctx.cms, &target, &envelope.batch.as_ref().unwrap().pending).await?;
    set_program(&target, envelope, data);
    Ok(())
}

/// «Зерно» пакета: с него начинается каждая программа перебора. Поля, которые
/// `set_program` всё равно перезапишет (текст, HTML, карточка), а также журнал и файлы,
/// которые переносятся отдельно, в зерне не храним: иначе каталог админки (до мегабайта)
/// копировался бы на каждую карточку и попадал в историю каждого шага.
fn batch_seed(envelope: &Envelope) -> Envelope {
    Envelope {
        meta: Value::Null,
        text: String::new(),
        html: String::new(),
        program: Value::Null,
        program_details: Value::Null,
        files: Vec::new(),
        log: Vec::new(),
        step_logs: Vec::new(),
        batch: None,
        write: None,
        prompt: envelope.prompt.clone(),
        vars: envelope.vars.clone(),
        photos: envelope.photos.clone(),
        outputs: envelope.outputs.clone(),
        condition_result: envelope.condition_result.clone(),
    }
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
        let rendered = render(node.config["changes"].as_str().unwrap_or("{{ text }}"), &Fields(envelope));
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
    envelope.write = Some(ProgramWrite {node:node.id.clone(),target:ProgramRef {kind:kind.into(),id},base,changes,approved:false,photo_source:None,photo_sources:vec![]});
    Ok(Some(message))
}

fn legacy_photo_pair(config: &Value) -> Result<Option<(u64, u64)>> {
    if config["sourcePhotoId"].is_null() && config["targetPhotoId"].is_null() {
        return Ok(None);
    }
    let source = config["sourcePhotoId"].as_u64().unwrap_or_default();
    let target = config["targetPhotoId"].as_u64().unwrap_or_default();
    if source == 0 || target == 0 || source == target {
        return Err(Error::bad("Укажите два разных ID фотографий"));
    }
    Ok(Some((source, target)))
}

fn ensure_photo_pair(card: &Value, source: u64, target: u64) -> Result<()> {
    let rows = card["photosId"].as_array().or_else(|| card["photos"].as_array());
    let contains = |id| rows.is_some_and(|photos| photos.iter().any(|photo| {
        crate::cms::id_value(photo).or_else(|| crate::cms::id_value(&photo["id"])) == Some(id)
    }));
    if !contains(source) || !contains(target) {
        return Err(Error::bad(format!("Фото №{source} и №{target} должны быть прикреплены к одной программе")));
    }
    Ok(())
}

fn photo_metadata<'a>(photo: &'a Value, field: &str) -> &'a str {
    photo["meta"][field].as_str().unwrap_or_default()
}

fn copy_photo_field(config: &Value) -> Result<&str> {
    let field = config["photoField"].as_str().unwrap_or(COPY_PHOTO_FIELDS[0].0);
    COPY_PHOTO_FIELDS.iter().any(|(key, _)| *key == field).then_some(field)
        .ok_or_else(|| Error::bad("Выберите поле фото для переноса"))
}

fn photo_field_label(field: &str) -> &str {
    COPY_PHOTO_FIELDS.iter().find(|(key, _)| *key == field).map_or(field, |(_, label)| *label)
}

fn automatic_photo_copy(node: &Node) -> bool {
    node.config["operation"] == "copy_photo_field" && node.config["approval"] == "automatic"
}

async fn write_photo_fields_automatically(ctx: &Ctx, node: &Node, envelope: &mut Envelope, dry: bool) -> Result<()> {
    let updated = if dry {
        envelope.text = "Запись пропущена в холостом прогоне.".into();
        vec![]
    } else if prepare_photo_source_copy(ctx, node, envelope).await?.is_some() {
        let write = envelope.write.take().ok_or_else(|| Error::bad("Нет подготовленных изменений фото"))?;
        let report = copy_photo_sources(ctx, &write.target, &write.photo_sources).await?;
        envelope.text = report.messages.join("\n");
        report.updated
    } else {
        vec![]
    };
    envelope.vars.insert("photoWriteStatus".into(), if updated.is_empty() { "Без изменений" } else { "Изменено" }.into());
    envelope.vars.insert("photoWriteIds".into(), serde_json::to_string(&updated).map_err(Error::internal)?);
    push_log(envelope, envelope.text.clone());
    Ok(())
}

async fn prepare_photo_source_copy(ctx: &Ctx, node: &Node, envelope: &mut Envelope) -> Result<Option<String>> {
    let kind = envelope.meta["kind"].as_str().filter(|kind| ["tour", "excursion"].contains(kind))
        .ok_or_else(|| Error::bad("Сначала загрузите программу админки"))?;
    let id = envelope.meta["programId"].as_u64()
        .ok_or_else(|| Error::bad("У карточки админки нет ID"))?;
    let program = ProgramRef { kind: kind.into(), id };
    let title = envelope.program["name"].as_str().unwrap_or_default();
    let mut notes = Vec::new();
    let field = copy_photo_field(&node.config)?;
    let field_label = photo_field_label(field);
    let matches: Vec<ImageMatch> = if node.config["operation"] == "copy_photo_field" {
        let template = node.config["matches"].as_str().unwrap_or("{{ vars.imageMatches }}");
        serde_json::from_str(response_json(&render(template, &Fields(envelope))))
            .map_err(|_| Error::bad("Ожидался JSON-список пар фото с полями from и to"))?
    } else if let Some((from, to)) = legacy_photo_pair(&node.config)? {
        vec![ImageMatch { from, to, source_image: None, target_image: None }]
    } else {
        let details;
        let photos = if let Some(photos) = envelope.program_details["photos"].as_array() {
            photos
        } else {
            details = ctx.cms.scenario_program_details(kind, &envelope.program, true, false).await?;
            details.get("photos").and_then(Value::as_array)
                .ok_or_else(|| Error::upstream("Админка не вернула список фото"))?
        };
        match_images(ctx, &node.config, photos, "meta.sourcePublic", None, &mut notes).await?
    };
    let mut candidates = BTreeMap::<u64, Vec<ImageMatch>>::new();
    let mut seen = HashSet::new();
    for pair in matches {
        if pair.from == pair.to {
            return Err(Error::bad("В паре должны быть разные фотографии"));
        }
        ensure_photo_pair(&envelope.program, pair.from, pair.to)?;
        if seen.insert((pair.from, pair.to)) {
            candidates.entry(pair.to).or_default().push(pair);
        }
    }

    let mut message = format!("Заполнить поле «{field_label}» у фото в карточке «{title}» ({kind}/{id})?");
    let mut changes = Vec::new();
    for (to, pairs) in candidates {
        let target = ctx.cms.photo(to).await?;
        if !photo_metadata(&target, field).trim().is_empty() {
            notes.push(format!("У фото №{to} поле «{field_label}» уже заполнено."));
            continue;
        }
        let mut photo_sources = Vec::new();
        for pair in pairs {
            let source = ctx.cms.photo(pair.from).await?;
            if pair.source_image.as_deref().is_some_and(|path| path != photo_file(&source))
                || pair.target_image.as_deref().is_some_and(|path| path != photo_file(&target))
            {
                return Err(Error::conflict("Фото изменились после сравнения. Запустите сценарий заново"));
            }
            if !photo_metadata(&source, field).trim().is_empty() {
                photo_sources.push(source);
            }
        }
        let Some(source) = photo_sources.first() else {
            notes.push(format!("Для фото №{to} нет пары с заполненным полем «{field_label}»."));
            continue;
        };
        if photo_sources.iter().any(|candidate| photo_metadata(candidate, field).trim() != photo_metadata(source, field).trim()) {
            notes.push(format!("У совпадений для фото №{to} разные значения поля «{field_label}». Нужна ручная проверка."));
            continue;
        }
        let (proposal, source_url, target_url) = photo_source_proposal(&ctx.cms, source, &target, field)?;
        message.push_str(&format!(
            "\n\nФото №{} → №{to}\nЗначение поля: {}\nИсходное фото: {source_url}\nЦелевое фото: {target_url}",
            proposal.pair.from, proposal.value
        ));
        changes.push(proposal);
    }
    if changes.is_empty() {
        let message = if notes.is_empty() { "Нет пар для заполнения поля фото.".into() } else { notes.join("\n") };
        envelope.text = message.clone();
        push_log(envelope, message);
        return Ok(None);
    }
    if !notes.is_empty() {
        message.push_str("\n\n");
        message.push_str(&notes.join("\n"));
    }
    envelope.write = Some(ProgramWrite {
        node: node.id.clone(),
        target: program,
        base: Map::new(),
        changes: None,
        photo_source: None,
        photo_sources: changes,
        approved: false,
    });
    Ok(Some(message))
}

fn photo_source_proposal(
    cms: &Cms, source: &Value, target: &Value, field: &str,
) -> Result<(PendingPhotoSource, reqwest::Url, reqwest::Url)> {
    let file = |photo: &Value| -> Result<_> {
        let id = crate::cms::id_value(&photo["id"]).ok_or_else(|| Error::bad("У фото отсутствует ID"))?;
        let path = photo_file(photo);
        let url = ["src", "srcBig", "srcSmall"].iter()
            .find_map(|field| cms.photo_link(photo[field].as_str()?))
            .ok_or_else(|| Error::bad(format!("У фото №{id} отсутствует ссылка на изображение")))?;
        Ok((id, path.to_owned(), url))
    };
    let (from, source_image, source_url) = file(source)?;
    let (to, target_image, target_url) = file(target)?;
    let proposal = PendingPhotoSource {
        pair: PhotoSourceCopy { from, to, source_image },
        target_image,
        previous_source: photo_metadata(target, field).into(),
        value: photo_metadata(source, field).into(),
        field: field.into(),
    };
    Ok((proposal, source_url, target_url))
}

fn photo_file(photo: &Value) -> &str {
    ["src", "srcBig", "srcSmall"].iter()
        .filter_map(|field| photo[field].as_str())
        .find(|path| !path.trim().is_empty())
        .unwrap_or_default()
}

async fn agent_image_matches(ctx: &Ctx, config: &Value, envelope: &mut Envelope, dry: bool) -> Result<()> {
    let mut notes = Vec::new();
    let matches = if dry {
        vec![]
    } else {
        let template = config["images"].as_str().unwrap_or("{{ programDetails.photos }}");
        let images: Vec<Value> = serde_json::from_str(response_json(&render(template, &Fields(envelope))))
            .map_err(|_| Error::bad("Ожидался JSON-список изображений. Для фото программы добавьте ноду «Данные программы»."))?;
        let group_by = config["imageGroupBy"].as_str().unwrap_or_default().trim();
        let ids = render(config["imageTargetIds"].as_str().unwrap_or_default(), &Fields(envelope));
        let target_ids = if ids.trim().is_empty() {
            None
        } else {
            Some(serde_json::from_str(&ids).map_err(|_| Error::bad("Ожидался JSON-массив ID целевых фото"))?)
        };
        match_images(ctx, config, &images, group_by, target_ids.as_ref(), &mut notes).await?
    };
    let count = matches.len();
    envelope.vars.insert("imageMatches".into(), serde_json::to_string(&matches).map_err(Error::internal)?);
    let summary = if dry { "Сравнение изображений пропущено в холостом прогоне.".into() }
        else { format!("Найдено пар изображений: {count}.") };
    envelope.text = std::iter::once(summary).chain(notes).collect::<Vec<_>>().join("\n");
    push_log(envelope, envelope.text.clone());
    Ok(())
}

async fn match_images(
    ctx: &Ctx, config: &Value, photos: &[Value], group_by: &str,
    target_ids: Option<&HashSet<u64>>, notes: &mut Vec<String>,
) -> Result<Vec<ImageMatch>> {
    let ids: HashSet<_> = photos.iter().map(|photo| crate::cms::id_value(&photo["id"]).filter(|id| *id != 0))
        .collect();
    if ids.contains(&None) {
        return Err(Error::bad("У каждого изображения должен быть числовой id"));
    }
    let is_candidate = |photo: &Value| {
        !group_by.is_empty() && walk(photo, group_by)
            .is_some_and(|value| !value.is_null() && value.as_str().is_none_or(|text| !text.trim().is_empty()))
    };
    let is_target = |photo: &Value| !is_candidate(photo) && target_ids.is_none_or(|ids|
        crate::cms::id_value(&photo["id"]).is_some_and(|id| ids.contains(&id)));
    if ids.len() < 2 || !photos.iter().any(is_target) || (!group_by.is_empty() && !photos.iter().any(is_candidate)) {
        notes.push("В списке нет двух изображений для сравнения по выбранным условиям.".into());
        return Ok(vec![]);
    }

    let agent = config["agent"].as_str().filter(|name| !name.trim().is_empty())
        .unwrap_or(crate::apiprov::AGENT_ID);
    let model = config["model"].as_str().filter(|name| !name.trim().is_empty())
        .or((agent == crate::apiprov::AGENT_ID).then_some(photo_review::PHOTO_MODEL));
    let selection = Selection { agent: agent.into(), model: model.map(str::to_owned) };
    let client = photo_review::preview_client();
    let images: Vec<_> = photos.iter().filter(|photo| group_by.is_empty() || is_candidate(photo) || is_target(photo)).cloned().collect();
    let mut previews = stream::iter(images).map(|photo| {
        let client = &client;
        async move {
            let id = crate::cms::id_value(&photo["id"]).unwrap_or_default();
            let mut tried = HashSet::new();
            for url in ["src", "srcBig", "srcSmall"].iter()
                .filter_map(|field| ctx.cms.photo_link(photo[field].as_str()?))
            {
                if tried.insert(url.clone())
                    && let Ok(preview) = photo_review::matching_preview(client, url).await
                {
                    return (id, photo, Some(preview));
                }
            }
            (id, photo, None)
        }
    }).buffered(4);
    let mut photos = BTreeMap::new();
    let mut unreadable = Vec::new();
    while let Some((id, photo, preview)) = previews.next().await {
        match preview {
            Some(preview) if id > 0 => {
                photos.insert(id, (photo, preview));
            }
            _ => unreadable.push(id.to_string()),
        }
    }
    if !unreadable.is_empty() {
        notes.push(format!("Не открылись фото №{}.", unreadable.join(", ")));
    }

    let mut matches = Vec::new();
    for (&target_id, (target, (image, fingerprint))) in photos.iter().filter(|(_, (photo, _))| is_target(photo)) {
        let (likely, remaining): (Vec<_>, Vec<_>) = photos.iter()
            .filter(|(id, (photo, _))| if group_by.is_empty() { **id < target_id } else { is_candidate(photo) })
            .partition(|(_, (_, (_, candidate)))| fingerprint.matches_with_overlay(candidate));
        if likely.is_empty() && remaining.is_empty() {
            continue;
        }
        let mut matched = Vec::new();
        let mut incomplete = false;
        for candidates in [likely, remaining] {
            for batch in candidates.chunks(photo_review::PHOTO_LIMIT - 1) {
                let selected = if batch.len() == 1 {
                    None
                } else {
                    let images: Vec<_> = std::iter::once(image.clone())
                        .chain(batch.iter().map(|(_, (_, (preview, _)))| preview.clone())).collect();
                    let positions = select_photo_positions(&ctx.agents, &selection, &images).await?;
                    if positions.is_none() {
                        notes.push(format!("Для фото №{target_id} модель вернула некорректный список. Перепроверяем кадры попарно."));
                    }
                    positions
                };
                for (index, (id, (_, (preview, _)))) in batch.iter().enumerate() {
                    if selected.as_ref().is_some_and(|positions| !positions.contains(&(index + 2))) {
                        continue;
                    }
                    match confirms_same_photo(&ctx.agents, &selection, image, preview).await? {
                        Some(true) => matched.push(**id),
                        Some(false) => {}
                        None => {
                            incomplete = true;
                            notes.push(format!("Модель не смогла подтвердить сравнение фото №{target_id} и №{id}."));
                        }
                    }
                }
            }
            if !matched.is_empty() {
                break;
            }
        }
        matched.sort_unstable();
        matched.dedup();
        if matched.is_empty() && !incomplete {
            notes.push(format!("Для фото №{target_id} не найден тот же кадр."));
        }
        matches.extend(matched.into_iter().map(|id| ImageMatch {
            from: id,
            to: target_id,
            source_image: Some(photo_file(&photos[&id].0).into()),
            target_image: Some(photo_file(target).into()),
        }));
    }
    Ok(matches)
}

async fn select_photo_positions(agents: &Agents, selection: &Selection, images: &[String]) -> Result<Option<HashSet<usize>>> {
    let prompt = format!(
        concat!(
            "Изображение №1 — цель. Сравни его с кандидатами №2–{count} в порядке вложений. ",
            "Выбери те же исходные кадры. Сопоставь положение деталей и перспективу. ",
            "Допустимы обрезка, цветокоррекция и наложенный текст. Другой снимок того же места не подходит. ",
            "Верни только JSON-массив номеров кандидатов от 2 до {count}. При сомнении пропусти кандидат. ",
            "Если совпадений нет, верни [].",
        ),
        count = images.len()
    );
    let answer = agents.ask_vision(selection, &prompt, images, None).await?;
    let positions = serde_json::from_str::<HashSet<usize>>(response_json(&answer)).ok();
    Ok(positions.filter(|positions| positions.iter().all(|position| (2..=images.len()).contains(position))))
}

async fn confirms_same_photo(agents: &Agents, selection: &Selection, target: &str, candidate: &str) -> Result<Option<bool>> {
    let prompt = concat!(
        "Эти два изображения сделаны из одного и того же исходного кадра? ",
        "Сравни положение конкретных деталей и перспективу. Допустимы кадрирование, цветокоррекция и текст поверх фото. ",
        "Если это другой кадр или есть сомнения, ответь false. Верни только JSON-значение true или false.",
    );
    let images = [target.to_owned(), candidate.to_owned()];
    let answer = agents.ask_vision(selection, prompt, &images, None).await?;
    if let Ok(verdict) = serde_json::from_str(response_json(&answer)) {
        return Ok(Some(verdict));
    }
    let retry = format!("{prompt} Ответ должен состоять из одного слова в нижнем регистре.");
    let answer = agents.ask_vision(selection, &retry, &images, None).await?;
    Ok(serde_json::from_str(response_json(&answer)).ok())
}

struct PhotoWriteReport {
    updated: Vec<u64>,
    messages: Vec<String>,
    failed: bool,
}

async fn copy_photo_sources(ctx: &Ctx, program: &ProgramRef, copies: &[PendingPhotoSource]) -> Result<PhotoWriteReport> {
    let card = ctx.cms.scenario_program(&program.kind, program.id, false).await?;
    let mut updated = Vec::new();
    let mut messages = Vec::new();
    let mut errors = Vec::new();
    for copy in copies {
        let PhotoSourceCopy { from, to, ref source_image } = copy.pair;
        let result = async {
            ensure_photo_pair(&card["entity"], from, to)?;
            let (source, target) = tokio::try_join!(ctx.cms.photo(from), ctx.cms.photo(to))?;
            if photo_file(&source) != source_image || photo_metadata(&source, &copy.field) != copy.value
                || photo_file(&target) != copy.target_image
            {
                return Err(Error::conflict("Фото или исходная подпись изменились. Запустите проверку заново"));
            }
            if photo_metadata(&target, &copy.field) == copy.value {
                return Ok(false);
            }
            if photo_metadata(&target, &copy.field) != copy.previous_source {
                return Err(Error::conflict("У целевого фото изменилось значение поля"));
            }
            let base = target.as_object().cloned().ok_or_else(|| Error::bad("Нет снимка целевого фото"))?;
            let changes = Map::from_iter([("meta".into(), json!({(&copy.field):copy.value}))]);
            ctx.cms.update_photo(&ctx.store, to, Update { base, changes }).await?;
            Ok(true)
        }.await;
        match result {
            Ok(true) => {
                updated.push(to);
                messages.push(format!("Поле «{}» фото №{to} заполнено из фото №{from}", photo_field_label(&copy.field)));
            }
            Ok(false) => messages.push(format!("У фото №{to} значение поля уже совпадало.")),
            Err(error) => errors.push(format!("Фото №{to} — {}", error.1)),
        }
    }
    let failed = !errors.is_empty();
    messages.extend(errors);
    Ok(PhotoWriteReport { updated, messages, failed })
}

async fn apply_program_write(ctx: &Ctx, envelope: &mut Envelope, dry: bool) -> Result<()> {
    if dry {
        push_log(envelope,"Админка: запись пропущена в холостом прогоне".into());
        return Ok(());
    }
    let mut write = envelope.write.take().filter(|write| write.approved)
        .ok_or_else(|| Error::bad("Нет подтверждения записи в админке"))?;
    // Старое подтверждение могло быть сохранено до появления обработки нескольких пар.
    if let Some(pair) = write.photo_source.take() {
        let value = write.changes.as_ref().and_then(|changes| changes.get("meta"))
            .and_then(|meta| meta["sourcePublic"].as_str())
            .ok_or_else(|| Error::bad("Нет подтверждённой подписи фото"))?;
        let base = Value::Object(std::mem::take(&mut write.base));
        write.photo_sources.push(PendingPhotoSource {
            pair,
            target_image: photo_file(&base).into(),
            previous_source: photo_metadata(&base, "sourcePublic").into(),
            value: value.into(),
            field: default_photo_field(),
        });
    }
    if !write.photo_sources.is_empty() {
        let report = copy_photo_sources(ctx, &write.target, &write.photo_sources).await?;
        let message = report.messages.join("\n");
        if report.failed {
            return Err(Error::conflict(message));
        }
        envelope.text = message.clone();
        push_log(envelope, message);
        return Ok(());
    }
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
    let rendered = render(source, &Fields(envelope));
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
    // Все значения считаем по входному конверту: переменные одной ноды не видят друг друга.
    let rendered: Vec<_> = values
        .iter()
        .map(|(name, value)| {
            let text = render(value.as_str().unwrap_or_default(), &Fields(envelope));
            (name.clone(), take_chars(&text, STORE_PREVIEW))
        })
        .collect();
    envelope.vars.extend(rendered);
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
    let data = Fields(envelope);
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
                    && node.config["source"].as_str().unwrap_or("commons") == "commons"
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
    if task == "image_matches" {
        return agent_image_matches(ctx, config, envelope, dry).await;
    }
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

/// «Развилка»: первый подошедший вариант выбирает ветку, иначе — ветка «иначе».
fn switch(node: &Node, envelope: &mut Envelope) -> &'static str {
    let value = render(node.config["value"].as_str().unwrap_or_default(), &Fields(envelope));
    let value = value.trim().to_lowercase();
    let mode = node.config["mode"].as_str().unwrap_or("equals");
    let matched = switch_cases(&node.config).iter().take(MAX_CASES).position(|case| {
        let case = case.to_lowercase();
        match mode {
            "contains" => value.contains(&case),
            "starts" => value.starts_with(&case),
            _ => value == case,
        }
    });
    let port = matched.map_or(DEFAULT_PORT, |index| CASE_PORTS[index]);
    let shown = take_chars(&value, 80);
    push_log(envelope, format!("развилка: «{shown}» → {}", port_label(node, port)));
    port
}

fn transform_limit(config: &Value) -> Option<usize> {
    config["limit"].as_u64().map(|limit| limit as usize)
        .or_else(|| config["limit"].as_str().and_then(|limit| limit.trim().parse().ok()))
}

fn transform_regex(pattern: &str) -> Result<regex::Regex> {
    regex::RegexBuilder::new(pattern)
        .size_limit(1 << 20)
        .build()
        .map_err(|_| Error::bad("Регулярное выражение указано неверно"))
}

/// Обрезает по границе слова и ставит «…», если текст длиннее лимита.
fn truncate_words(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let cut: String = text.chars().take(limit.saturating_sub(1)).collect();
    let cut = match cut.rfind(char::is_whitespace) {
        // Не теряем больше пятой части лимита ради целого слова.
        Some(space) if cut[..space].chars().count() * 5 >= limit * 4 => &cut[..space],
        _ => cut.as_str(),
    };
    format!("{}…", cut.trim_end_matches(|symbol: char| symbol.is_whitespace() || ",;:—-".contains(symbol)))
}

/// «Обработка текста»: детерминированные операции без агента.
fn transform(config: &Value, envelope: &mut Envelope) -> Result<()> {
    let operation = config["operation"].as_str().unwrap_or("strip_html");
    let input = render(config["input"].as_str().unwrap_or("{{ text }}"), &Fields(envelope));
    let result = match operation {
        "strip_html" => materials::plain_text(&input),
        "collapse" => input
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        "truncate" => truncate_words(&input, transform_limit(config).unwrap_or(160)),
        "replace" => {
            let find = config["find"].as_str().unwrap_or_default();
            let replacement = render(config["replacement"].as_str().unwrap_or_default(), &Fields(envelope));
            if config["regex"] == "regex" {
                transform_regex(find)?.replace_all(&input, replacement.as_str()).into_owned()
            } else {
                input.replace(find, &replacement)
            }
        }
        "json_field" => {
            let path = config["path"].as_str().unwrap_or_default().trim();
            let parsed: Value = serde_json::from_str(response_json(&input))
                .map_err(|_| Error::bad("На входе «Обработки текста» не JSON"))?;
            match walk(&parsed, path) {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Null) | None => {
                    push_log(envelope, format!("в JSON нет поля «{path}» — пустое значение"));
                    String::new()
                }
                Some(other) => other.to_string(),
            }
        }
        "count" => if config["unit"] == "words" {
            input.split_whitespace().count()
        } else {
            input.chars().count()
        }
        .to_string(),
        _ => return Err(Error::bad("Выберите, что сделать с текстом")),
    };
    let length = result.chars().count();
    if config["target"] == "var" {
        let name = config["variable"].as_str().unwrap_or("result").to_owned();
        push_log(envelope, format!("обработка текста → vars.{name}: {length} знаков"));
        envelope.vars.insert(name, take_chars(&result, STORE_PREVIEW));
    } else {
        push_log(envelope, format!("обработка текста: {length} знаков"));
        envelope.text = take_chars(&result, TEXT_LIMIT);
    }
    Ok(())
}

fn condition(config: &Value, envelope: &mut Envelope) -> Result<&'static str> {
    let (field, kind) = condition_field(config)?;
    let op = config["op"].as_str().unwrap_or("gt");
    if !supports_condition(kind, op) {
        return Err(Error::bad("Сравнение не подходит для поля"));
    }
    let expected = config["value"].as_str().unwrap_or_default();
    let expected = if expected.contains("{{") {
        render(expected, &Fields(envelope))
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
        "commons" => {
            let query = render(config["query"].as_str().unwrap_or_default(), &Fields(envelope));
            let query = query.trim();
            if query.is_empty() {
                return Err(Error::bad("У ноды фото пустой запрос"));
            }
            let platform = config["platform"].as_str().unwrap_or("site");
            let found = crate::photos::search(query, platform, "commons").await?;
            let mut photos = Vec::new();
            for item in found.into_iter().take(limit) {
                photos.push(serde_json::to_value(item).map_err(Error::internal)?);
            }
            let count = photos.len();
            envelope.photos = photos;
            push_log(envelope, format!("фото: «{query}» — {count} шт."));
        }
        source if RETIRED_PHOTO_SOURCES.contains(&source) => {
            return Err(Error::bad("Pexels и Unsplash больше не используются. Выберите в ноде «Фото» Wikimedia Commons."));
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
    const TITLE_FALLBACK: &str = "Материал";
    let title = {
        let rendered = render(config["filename"].as_str().unwrap_or_default(), &Fields(envelope));
        let name = if rendered.trim().is_empty() {
            envelope.meta["name"].as_str().unwrap_or(TITLE_FALLBACK)
        } else {
            rendered.trim()
        };
        take_chars(name, 120)
    };
    let mut filename = safe_filename(&title, format);
    if format == "csv" {
        if !dry {
            let names = render(config["csvEnsure"].as_str().unwrap_or_default(), &Fields(envelope));
            for name in names.lines().map(str::trim).filter(|name| !name.is_empty()) {
                let expected = safe_filename(&take_chars(name, 120), "csv");
                if !envelope.files.iter().any(|file| file["runId"] == run_id && file["name"] == expected) {
                    write_program_csv(&ctx.data, run_id, &expected, &config["csvColumns"], None, &mut envelope.files)?;
                }
            }
        }
        return export_program_csv(&ctx.data, run_id, &filename, &config["csvColumns"], envelope, dry);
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

fn export_program_csv(data: &Path, run_id: &str, filename: &str, columns: &Value, envelope: &mut Envelope, dry: bool) -> Result<()> {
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
    let mut row = format!("{kind},{id},{},{price}", csv_cell(name));
    for (_, value) in columns.as_object().into_iter().flatten() {
        row.push(',');
        row.push_str(&csv_cell(&render(value.as_str().unwrap_or_default(), &Fields(envelope))));
    }
    row.push_str("\r\n");
    write_program_csv(data, run_id, filename, columns, Some(&row), &mut envelope.files)?;
    push_log(envelope, format!("CSV: добавлена программа #{id}"));
    Ok(())
}

fn write_program_csv(
    data: &Path, run_id: &str, filename: &str, columns: &Value, row: Option<&str>, files: &mut Vec<Value>,
) -> Result<()> {
    let directory = data.join("exports").join(run_id);
    std::fs::create_dir_all(&directory).map_err(Error::internal)?;
    let mut file = std::fs::OpenOptions::new().create(true).read(true).append(true)
        .open(directory.join(filename)).map_err(Error::internal)?;
    let mut size = file.metadata().map_err(Error::internal)?.len();
    let mut header = "\u{feff}Тип,ID,Название,Цена от (₽)".to_owned();
    for (name, _) in columns.as_object().into_iter().flatten() {
        header.push(',');
        header.push_str(&csv_cell(name));
    }
    header.push_str("\r\n");
    if size == 0 {
        std::io::Write::write_all(&mut file, header.as_bytes()).map_err(Error::internal)?;
        size += header.len() as u64;
    } else {
        use std::io::BufRead;
        let mut existing = String::new();
        std::io::BufReader::new(&file).read_line(&mut existing).map_err(Error::internal)?;
        if existing != header {
            return Err(Error::bad("У CSV с одинаковым именем должны совпадать колонки"));
        }
    }
    if let Some(row) = row {
        std::io::Write::write_all(&mut file, row.as_bytes()).map_err(Error::internal)?;
        size += row.len() as u64;
    }
    if let Some(entry) = files.iter_mut().find(|entry| entry["runId"] == run_id && entry["name"] == filename) {
        entry["size"] = json!(size);
    } else {
        files.push(json!({"name":filename,"runId":run_id,"format":"csv","size":size}));
    }
    Ok(())
}

pub(crate) fn csv_cell(value: &str) -> String {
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
    let rendered = render(node.config["message"].as_str().unwrap_or_default(), &Fields(envelope));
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

/// Сжимает входы шагов прошлой программы перебора до короткого вида: метаданные,
/// текст и журнал. Полный снимок нужен только последней программе — его берёт
/// «Повтор с шага», а история каталога из тысяч карточек не раздувает базу.
fn compact_step_inputs(ctx: &Ctx, run_id: &str, from: usize, until: usize) {
    compact_inputs(&ctx.store, run_id, from, until);
}

fn compact_inputs(store: &Store, run_id: &str, from: usize, until: usize) {
    if let Ok(connection) = store.connection() {
        let _ = connection.execute(
            "UPDATE run_steps SET input=json_object(
                 'meta', input -> '$.meta', 'text', input ->> '$.text', 'log', input -> '$.log',
                 'reloadProgramDetails', input -> '$.reloadProgramDetails',
                 'shortened', json('true'), 'cut', json('true'))
             WHERE run_id=?1 AND seq>=?2 AND seq<?3 AND json_valid(input)
               AND input ->> '$.cut' IS NOT 1",
            rusqlite::params![run_id, from as i64, until as i64],
        );
    }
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
        "variables" | "transform" => output["dataPreview"] = json!({"text":take_chars(&envelope.text, STEP_PREVIEW),"vars":shorten(&json!(envelope.vars), STEP_PREVIEW)}),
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

/// Поля конверта, видимые шаблонам. Сериализуется по ссылкам, без копии конверта.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EnvelopeFields<'a, O: Serialize> {
    meta: &'a Value,
    text: &'a str,
    html: &'a str,
    prompt: &'a str,
    vars: &'a HashMap<String, String>,
    outputs: O,
    program: &'a Value,
    program_details: &'a Value,
    condition: &'a Value,
    photos: &'a [Value],
    files: &'a [Value],
}

fn envelope_fields<O: Serialize>(envelope: &Envelope, outputs: O) -> EnvelopeFields<'_, O> {
    EnvelopeFields {
        meta: &envelope.meta,
        text: &envelope.text,
        html: &envelope.html,
        prompt: &envelope.prompt,
        vars: &envelope.vars,
        outputs,
        program: &envelope.program,
        program_details: &envelope.program_details,
        condition: &envelope.condition_result,
        photos: &envelope.photos,
        files: &envelope.files,
    }
}

fn fields_with_outputs(envelope: &Envelope, outputs: &impl Serialize) -> Value {
    serde_json::to_value(envelope_fields(envelope, outputs)).unwrap_or(Value::Null)
}

/// Длина JSON полей конверта. Выходы нод берутся из кеша длин, остальное
/// считается на лету (там нет мегабайтного каталога внутри перебора).
fn envelope_json_len(envelope: &Envelope) -> usize {
    // Вместо выходов пишем 0 (один байт) и прибавляем их длину из кеша.
    json_len(&envelope_fields(envelope, 0)) - 1 + envelope.outputs.json_len()
}

/// Превышает ли JSON значения лимит. Байты считаются по ходу записи, строка не собирается,
/// а запись обрывается, как только лимит пройден.
fn json_exceeds(value: &impl Serialize, limit: usize) -> bool {
    struct Counter {
        size: usize,
        limit: usize,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.size += bytes.len();
            if self.size > self.limit {
                return Err(std::io::Error::other("limit"));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(&mut Counter { size: 0, limit }, value).is_err()
}

/// Чтение полей конверта для `{{ … }}` по ссылке: шаблон берёт одно поле,
/// поэтому весь конверт с карточкой и выходами нод не копируется.
struct Fields<'a>(&'a Envelope);

enum Found<'a> {
    Text(&'a str),
    Json(&'a Value),
    Owned(Value),
}

impl<'a> Fields<'a> {
    fn get(&self, path: &str) -> Option<Found<'a>> {
        let envelope = self.0;
        let mut parts = path.split('.').filter(|part| !part.is_empty());
        let Some(head) = parts.next() else {
            // Пустой путь выводит конверт целиком.
            let outputs = envelope.outputs.expand(Value::clone);
            return Some(Found::Owned(fields_with_outputs(envelope, &outputs)));
        };
        // Строковое поле: дальше по пути идти некуда.
        let text = |text: &'a str, mut rest: std::iter::Filter<_, _>| {
            std::iter::Iterator::next(&mut rest).is_none().then_some(Found::Text(text))
        };
        let root: &'a Value = match head {
            "text" => return text(&envelope.text, parts),
            "html" => return text(&envelope.html, parts),
            "prompt" => return text(&envelope.prompt, parts),
            "vars" => {
                return match parts.next() {
                    None => Some(Found::Owned(json!(envelope.vars))),
                    Some(name) => text(envelope.vars.get(name)?, parts),
                };
            }
            "photos" | "files" => {
                let items = if head == "photos" { &envelope.photos } else { &envelope.files };
                match parts.next() {
                    None => return Some(Found::Owned(Value::Array(items.clone()))),
                    Some(index) => items.get(index.parse::<usize>().ok()?)?,
                }
            }
            "outputs" => {
                let outputs = &envelope.outputs;
                let Some(node) = parts.next() else {
                    return Some(Found::Owned(outputs.expand(Value::clone)));
                };
                let fields = outputs.nodes.get(node)?;
                let Some(key) = parts.next() else {
                    return Some(Found::Owned(Value::Object(
                        fields
                            .iter()
                            .filter_map(|(key, index)| {
                                let value = outputs.values.get(*index)?.as_ref()?;
                                Some((key.clone(), (*value.value).clone()))
                            })
                            .collect(),
                    )));
                };
                &outputs.values.get(*fields.get(key)?)?.as_ref()?.value
            }
            "meta" => &envelope.meta,
            "program" => &envelope.program,
            "programDetails" => &envelope.program_details,
            "condition" => &envelope.condition_result,
            _ => return None,
        };
        walk_parts(root, parts).map(Found::Json)
    }
}

fn render(source: &str, fields: &Fields) -> String {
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
        match fields.get(path) {
            Some(Found::Text(text)) => output.push_str(text),
            Some(Found::Json(value)) => push_value(&mut output, value),
            Some(Found::Owned(value)) => push_value(&mut output, &value),
            None => {}
        }
        rest = &after[end + 2..];
    }
    output.push_str(rest);
    output
}

fn push_value(output: &mut String, value: &Value) {
    match value {
        Value::Null => {}
        Value::String(text) => output.push_str(text),
        other => output.push_str(&other.to_string()),
    }
}

fn walk<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    walk_parts(root, path.split('.').filter(|part| !part.is_empty()))
}

fn walk_parts<'a, 'p>(root: &'a Value, parts: impl Iterator<Item = &'p str>) -> Option<&'a Value> {
    let mut current = root;
    for part in parts {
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
    if envelope.log.len() > LOG_LIMIT {
        let extra = envelope.log.len() - LOG_LIMIT;
        envelope.log.drain(..extra);
    }
    if envelope_json_len(envelope) > ENVELOPE_LIMIT {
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

    fn planned(nodes: Value, edges: Value) -> Result<Plan> {
        plan(&serde_json::from_value::<Graph>(graph(nodes, edges)).unwrap())
    }

    #[test]
    fn switch_ports_follow_cases_and_stop_has_no_exits() {
        let text = node("src", "source", json!({"from":"text","text":"x"}));
        let fork = node("fork", "switch", json!({"value":"{{ meta.kind }}","cases":["excursion","tour"]}));
        let stop = node("end", "stop", json!({"action":"skip"}));
        let file = node("file", "export", json!({"format":"md","filename":"x"}));
        let ok = planned(json!([text, fork, file, stop]), json!([
            {"from":"src","to":"fork"}, {"from":"fork","to":"end","port":"default"}, {"from":"fork","to":"file","port":"case2"}]));
        // Ветки идут в порядке выходов: case2 раньше «иначе».
        assert_eq!(ok.unwrap().order.iter().map(|node| node.id.as_str()).collect::<Vec<_>>(), ["src", "fork", "file", "end"]);
        let cases = |edges: Value| planned(json!([text, fork, file, stop]), edges).err().map(|error| error.1);
        assert!(cases(json!([{"from":"src","to":"fork"}, {"from":"fork","to":"file","port":"case3"}, {"from":"fork","to":"end","port":"default"}])).is_some(), "ветки case3 нет");
        assert!(cases(json!([{"from":"src","to":"fork"}, {"from":"fork","to":"file"}, {"from":"fork","to":"end","port":"default"}])).is_some(), "связь без ветки");
        assert!(cases(json!([{"from":"src","to":"fork"}, {"from":"fork","to":"end","port":"default"}, {"from":"end","to":"file"}]))
            .is_some_and(|error| error.contains("не продолжается")));
        let empty = node("fork", "switch", json!({"value":"x","cases":[]}));
        assert!(planned(json!([text, empty]), json!([{"from":"src","to":"fork"}])).is_err());
        let twins = node("fork", "switch", json!({"value":"x","cases":["Тур","тур"]}));
        assert!(planned(json!([text, twins, stop]), json!([{"from":"src","to":"fork"}, {"from":"fork","to":"end","port":"case1"}])).is_err());
    }

    #[test]
    fn switch_picks_first_matching_case_or_default() {
        let fork: Node = serde_json::from_value(node("fork", "switch", json!({"value":"{{ meta.name }}","mode":"contains","cases":["дворец","Дом учёных","дом"]}))).unwrap();
        let mut envelope = Envelope { meta: json!({"name":"Экскурсия в Дом учёных"}), ..Envelope::default() };
        assert_eq!(switch(&fork, &mut envelope), "case2");
        assert!(envelope.log.last().unwrap().contains("Дом учёных"));
        envelope.meta["name"] = json!("Крыши Петербурга");
        assert_eq!(switch(&fork, &mut envelope), DEFAULT_PORT);
        assert!(envelope.log.last().unwrap().ends_with("иначе"));
        let exact: Node = serde_json::from_value(node("fork", "switch", json!({"value":" TOUR ","cases":["excursion","tour"]}))).unwrap();
        assert_eq!(switch(&exact, &mut envelope), "case2");
    }

    #[test]
    fn transform_operations_work_without_an_agent() {
        let run = |config: Value, text: &str| {
            let mut envelope = Envelope { text: text.into(), ..Envelope::default() };
            validate_node(&serde_json::from_value(node("t", "transform", config.clone())).unwrap()).unwrap();
            transform(&config, &mut envelope).unwrap();
            envelope
        };
        assert_eq!(run(json!({"operation":"strip_html"}), "<p>Дом <b>учёных</b></p>").text.trim(), "Дом учёных");
        assert_eq!(run(json!({"operation":"collapse"}), "  Дом   учёных \n\n\n  залы ").text, "Дом учёных\nзалы");
        assert_eq!(run(json!({"operation":"replace","find":"СПб","replacement":"Петербург"}), "Экскурсии по СПб и СПб").text, "Экскурсии по Петербург и Петербург");
        assert_eq!(run(json!({"operation":"replace","find":"\\d+ ₽","regex":"regex","replacement":"по запросу"}), "Цена 2500 ₽").text, "Цена по запросу");
        assert_eq!(run(json!({"operation":"json_field","path":"seo.title"}), "```json\n{\"seo\":{\"title\":\"Дом учёных\"}}\n```").text, "Дом учёных");
        let missing = run(json!({"operation":"json_field","path":"seo.h1"}), "{\"seo\":{}}");
        assert_eq!(missing.text, "");
        assert!(missing.log.iter().any(|line| line.contains("seo.h1")));
        let counted = run(json!({"operation":"count","unit":"words","target":"var","variable":"words"}), "Дом учёных на набережной");
        assert_eq!(counted.vars["words"], "4");
        assert_eq!(counted.text, "Дом учёных на набережной", "переменная не трогает текст");
        assert!(validate_node(&serde_json::from_value(node("t", "transform", json!({"operation":"replace","find":"(","regex":"regex"}))).unwrap()).is_err());
        assert!(validate_node(&serde_json::from_value(node("t", "transform", json!({"operation":"count","target":"var","variable":"1bad"}))).unwrap()).is_err());
    }

    #[test]
    fn truncates_on_word_boundary_with_ellipsis() {
        let text = "Экскурсия по парадным залам Дома учёных на Дворцовой набережной";
        let short = truncate_words(text, 30);
        assert!(short.chars().count() <= 30, "{short}");
        assert!(short.ends_with('…') && !short.ends_with(" …"));
        assert_eq!(short, "Экскурсия по парадным залам…");
        assert_eq!(truncate_words("Коротко", 30), "Коротко");
        assert_eq!(truncate_words("Оченьдлинноесловобезпробелов", 10).chars().count(), 10);
    }

    #[test]
    fn csv_joins_programs_from_different_branches_with_photo_ids() {
        let data = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let mut envelope = Envelope {
            meta: json!({"kind":"tour","programId":1}),
            program: json!({"name":"Первый"}),
            ..Default::default()
        };
        envelope.condition_result = json!({"ids":[11]});
        envelope.outputs.insert("source", node_output(&envelope));
        envelope.condition_result = json!({"ids":[22,23]});
        envelope.outputs.insert("public", node_output(&envelope));
        let first = json!({"Фото":"{{ outputs.source.condition.ids }}"});
        let second = json!({"Фото":"{{ outputs.public.condition.ids }}"});
        export_program_csv(&data, "run", "photos.csv", &first, &mut envelope, false).unwrap();
        envelope.meta["programId"] = json!(2);
        envelope.program["name"] = json!("Второй");
        export_program_csv(&data, "run", "photos.csv", &second, &mut envelope, false).unwrap();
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
        assert_eq!(render("{{ condition.ids }}", &Fields(&envelope)), "[22]");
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
        assert_eq!(render("{{ outputs.agent-1.text }} / {{ text }}", &Fields(&restored)),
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
    fn scenario_examples_import_and_pass_validation() {
        // Готовые сценарии для «Импорт JSON» лежат в scenario-examples/: следим, чтобы не протухали.
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scenario-examples");
        let mut checked = 0;
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let data: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert!(data["name"].as_str().is_some_and(|name| !name.trim().is_empty()), "{}", path.display());
            let graph = checked_graph(&data["graph"]).unwrap_or_else(|error| panic!("{}: {}", path.display(), error.1));
            plan(&graph).unwrap_or_else(|error| panic!("{}: {}", path.display(), error.1));
            checked += 1;
        }
        assert!(checked > 0);
    }

    #[test]
    fn audit_example_runs_over_program_each_and_prefetches_site_url() {
        let data: Value = serde_json::from_str(include_str!("../scenario-examples/ustarevshie-usloviya.json")).unwrap();
        let example: Graph = serde_json::from_value(data["graph"].clone()).unwrap();
        let kinds: Vec<_> = plan(&example).unwrap().order.iter().map(|node| node.kind.clone()).collect();
        assert_eq!(kinds, ["source", "program_each", "program_audit", "switch", "export", "export"]);
        // Ссылка карточки нужна проверке, даже если её не вписали в шаблон явно.
        let mut bare = example.clone();
        bare.nodes.iter_mut().find(|node| node.kind == "program_audit").unwrap().config = json!({});
        assert!(ProgramPrefetch::new(&plan(&bare).unwrap()).site_url);
    }

    #[test]
    fn audit_url_template_is_validated_only_when_typed_by_hand() {
        let text = node("src", "source", json!({"from":"text","text":"x"}));
        for url in ["{{ meta.siteUrl }}", "", "https://excurspb.ru/walk/nevskiy/"] {
            let audit = node("audit", "program_audit", json!({"url": url}));
            assert!(planned(json!([text, audit]), json!([{"from":"src","to":"audit"}])).is_ok(), "{url}");
        }
        let audit = node("audit", "program_audit", json!({"url": "https://example.com/x"}));
        assert!(planned(json!([text, audit]), json!([{"from":"src","to":"audit"}])).is_err());
    }

    #[tokio::test]
    async fn audit_inside_program_batch_checks_only_the_current_card_and_never_fails_the_run() {
        let mut envelope = Envelope {
            meta: json!({"kind":"excursion","programId":2748,"name":"Дом учёных","siteUrl":null}),
            ..Envelope::default()
        };
        envelope.vars.insert("auditReason".into(), "с прошлой карточки".into());
        // Без ссылки на сайт карта сайта не читается: карточка получает статус «ошибка».
        audit_current_program(&mut envelope, "", "", false, None).await.unwrap();
        assert_eq!(envelope.vars["auditStatus"], AUDIT_FAILED);
        assert_eq!(envelope.vars["auditCount"], "0");
        assert!(envelope.vars["auditError"].contains("нет ссылки"));
        assert!(!envelope.vars.contains_key("auditReason"), "итог прошлой карточки не должен протекать");

        audit_current_program(&mut envelope, "https://example.com/x", "", false, None).await.unwrap();
        assert_eq!(envelope.vars["auditStatus"], AUDIT_FAILED);
        assert!(envelope.vars["auditError"].contains("excurspb.ru"));
        assert!(!envelope.vars.contains_key("auditReason"));
    }

    #[test]
    fn published_filter_uses_list_flags_and_keeps_rows_without_them() {
        let rows = [
            json!({"id":1,"name":"Активная","isActive":true,"excursionTypeId":2}),
            json!({"id":2,"name":"Снятая","isActive":false}),
            json!({"id":"3","name":"Архив","isActive":"1","isArchive":"1"}),
            json!({"id":4,"name":"Флаг строкой","isActive":"0"}),
            json!({"id":5,"name":"Без флага"}),
            json!({"name":"Без ID"}),
        ];
        let catalog: ProgramCatalog = rows.iter().filter_map(|row| catalog_entry("excursion", row)).collect();
        assert_eq!(catalog.len(), 5);
        assert_eq!(catalog[0].type_id, Some(2));
        let (kept, unknown) = published_only(catalog);
        assert_eq!(kept.iter().map(|entry| entry.target.id).collect::<Vec<_>>(), [1, 5]);
        assert_eq!(unknown, 1);
    }

    fn audit_plan(between: Option<Value>) -> Plan {
        let mut nodes = vec![
            node("src", "source", json!({"from":"text","text":""})),
            node("each", "program_each", json!({"selection":"catalog","kind":"all","published":"active"})),
        ];
        let mut edges = vec![json!({"from":"src","to":"each"})];
        let mut last = "each";
        if let Some(gate) = between {
            nodes.push(gate);
            edges.push(json!({"from":"each","to":"gate"}));
            last = "gate";
        }
        nodes.push(node("audit", "program_audit", json!({"url":"{{ meta.siteUrl }}"})));
        let mut edge = json!({"from":last,"to":"audit"});
        if last == "gate" { edge["port"] = json!("true"); }
        edges.push(edge);
        planned(json!(nodes), json!(edges)).unwrap()
    }

    #[test]
    fn site_url_is_prefetched_only_when_every_card_needs_it() {
        // Проверка сразу после перебора: ссылка нужна каждой карточке — тянем вместе с ней.
        assert!(eager_site_url(&audit_plan(None)));
        // После «Условия» — только для прошедших карточек, перед самой нодой.
        let gate = node("gate", "condition", json!({"field":"program.isActive","op":"yes"}));
        let plan = audit_plan(Some(gate));
        assert!(!eager_site_url(&plan));
        assert_eq!(node_site_url_need(plan.node("audit").unwrap()), SiteUrlNeed::Current);
        // Выход прошлой ноды с ссылкой: без префетча её там не будет.
        assert_eq!(site_url_need(&json!({"x":"{{ outputs.each.meta.siteUrl }}"})), SiteUrlNeed::Eager);
        assert_eq!(site_url_need(&json!({"x":"{{ meta.siteUrl }}"})), SiteUrlNeed::Current);
        assert_eq!(site_url_need(&json!({"x":"{{ meta.name }}"})), SiteUrlNeed::No);
    }

    #[test]
    fn bulk_load_is_used_only_when_the_scenario_fits_its_fields() {
        let base = |extra: Value, edge: Value| {
            let src = node("src", "source", json!({"from":"text","text":""}));
            let each = node("each", "program_each", json!({"selection":"catalog","kind":"all"}));
            planned(json!([src, each, extra]), json!([{"from":"src","to":"each"}, edge])).unwrap()
        };
        let next = json!({"from":"each","to":"x"});
        let fits = |config: Value, kind: &str| bulk_fits(&base(node("x", kind, config), next.clone()));
        assert!(fits(json!({"format":"csv","filename":"x","csvColumns":{"SEO":"{{ program.seo.title }}","Цена":"{{ program.priceFrom }}"}}), "export"));
        assert!(fits(json!({"scope":"sections"}), "program_data"));
        let gate = node("x", "condition", json!({"field":"custom","path":"program.routes.*.id","valueType":"number","op":"not_empty"}));
        let src = node("src", "source", json!({"from":"text","text":""}));
        let each = node("each", "program_each", json!({"selection":"catalog","kind":"all"}));
        let end = node("end", "stop", json!({"action":"skip"}));
        let gated = planned(json!([src, each, gate, end]), json!([{"from":"src","to":"each"},{"from":"each","to":"x"},{"from":"x","to":"end","port":"true"}])).unwrap();
        assert!(!bulk_fits(&gated));
        assert!(!fits(json!({"scope":"all"}), "program_data"));
        assert!(!fits(json!({"scope":"photos"}), "program_data"));
        assert!(!fits(json!({"operation":"update","changes":"{\"priceFrom\":1}"}), "program_write"));
        assert!(!fits(json!({"format":"md","filename":"{{ program }}"}), "export"));
        assert!(!fits(json!({"format":"md","filename":"{{ program.photos }}"}), "export"));
        assert!(!fits(json!({"format":"md","filename":"{{ outputs.each }}"}), "export"));
        assert!(!fits(json!({"format":"md","filename":"{{ }}"}), "export"));
        let example: Value = serde_json::from_str(include_str!("../scenario-examples/ustarevshie-usloviya.json")).unwrap();
        assert!(bulk_fits(&plan(&serde_json::from_value(example["graph"].clone()).unwrap()).unwrap()));
    }

    #[derive(Default)]
    struct BulkAdmin {
        bulk: usize,
        cards: Vec<u64>,
        site_urls: usize,
    }

    async fn bulk_admin(
        axum::extract::State(state): axum::extract::State<Arc<std::sync::Mutex<BulkAdmin>>>,
        uri: axum::http::Uri,
    ) -> axum::Json<Value> {
        let path = uri.path().to_owned();
        let mut state = state.lock().unwrap();
        if path.starts_with("/ajax/admin/get-excursion-by-type/1/") {
            state.bulk += 1;
            let rows: Vec<_> = (1..=60).map(|id| json!({"id":id,"name":format!("Экскурсия {id}"),"isActive":true,"description":"пакет"})).collect();
            return axum::Json(json!({"success":true,"excursions":rows}));
        }
        if path.starts_with("/ajax/admin/entity-site-url/") {
            state.site_urls += 1;
            return axum::Json(json!({"success":true,"data":"https://excurspb.ru/x/"}));
        }
        let id: u64 = path.trim_end_matches("/get/").rsplit('/').next().unwrap().parse().unwrap();
        state.cards.push(id);
        axum::Json(json!({"success":true,"entity":{"id":id,"name":format!("Карточка {id}"),"description":"по одной"}}))
    }

    #[tokio::test]
    async fn bulk_excursions_skip_per_card_reads_and_keep_order_with_other_cards() {
        let state = Arc::new(std::sync::Mutex::new(BulkAdmin::default()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(axum::routing::post(bulk_admin)).with_state(Arc::clone(&state));
        let server = tokio::spawn(axum::serve(listener, app).into_future());
        let cms = Arc::new(Cms::for_tests(format!("http://{address}")));

        // 12 экскурсий типа 1 вперемешку с турами и экскурсией без типа.
        let mut pending: VecDeque<ProgramRef> = VecDeque::new();
        let mut types = HashMap::new();
        for id in 1..=12u64 {
            pending.push_back(ProgramRef { kind: "excursion".into(), id });
            types.insert(id, 1);
            if id % 3 == 0 {
                pending.push_back(ProgramRef { kind: "tour".into(), id: 900 + id });
            }
        }
        pending.push_back(ProgramRef { kind: "excursion".into(), id: 777 });
        let mut prefetch = ProgramPrefetch {
            concurrency: 4, scope: None, catalog: None, load_catalog: true, selected_photos: None, site_url: false, bulk_fits: true,
            page: false, bulk: HashMap::new(), bulk_min: 5, queued: VecDeque::new(), current: None,
        };
        let mut envelope = Envelope::default();
        prefetch.load_bulk(&cms, &pending, &types, &mut envelope).await;
        assert_eq!(prefetch.bulk.len(), 12);
        assert!(envelope.log.iter().any(|line| line.contains("Пакетная загрузка: экскурсий — 12")), "{:?}", envelope.log);

        while let Some(target) = pending.pop_front() {
            let data = prefetch.card(&cms, &target, &pending).await.unwrap();
            assert_eq!(data["entity"]["id"], json!(target.id), "карточка не совпала с целью перебора");
            let expected = if target.kind == "excursion" && target.id <= 12 { "пакет" } else { "по одной" };
            assert_eq!(data["entity"]["description"], expected, "{}/{}", target.kind, target.id);
        }
        {
            let seen = state.lock().unwrap();
            assert_eq!(seen.bulk, 1);
            let mut cards = seen.cards.clone();
            cards.sort_unstable();
            assert_eq!(cards, [777, 903, 906, 909, 912]);
            assert_eq!(seen.site_urls, 0, "ссылка не нужна — не запрашиваем");
        }

        // Ссылка нужна: для карточек из пакета запрашивается только она, через ту же очередь.
        for concurrency in [1, 4] {
            *state.lock().unwrap() = BulkAdmin::default();
            let mut pending: VecDeque<ProgramRef> = (1..=12).map(|id| ProgramRef { kind: "excursion".into(), id }).collect();
            let mut prefetch = ProgramPrefetch {
                concurrency, scope: None, catalog: None, load_catalog: true, selected_photos: None, site_url: true, bulk_fits: true,
                page: false, bulk: HashMap::new(), bulk_min: 5, queued: VecDeque::new(), current: None,
            };
            prefetch.load_bulk(&cms, &pending, &types, &mut envelope).await;
            while let Some(target) = pending.pop_front() {
                let data = prefetch.card(&cms, &target, &pending).await.unwrap();
                assert_eq!(data["entity"]["id"], json!(target.id));
                assert_eq!(data["siteUrl"], "https://excurspb.ru/x/");
            }
            let seen = state.lock().unwrap();
            assert_eq!((seen.bulk, seen.cards.len(), seen.site_urls), (1, 0, 12), "concurrency {concurrency}");
        }
        server.abort();
    }

    #[tokio::test]
    async fn small_batches_and_unfit_scenarios_do_not_load_the_bulk() {
        let cms = Arc::new(Cms::for_tests("http://127.0.0.1:9".into()));
        let pending: VecDeque<ProgramRef> = (1..=3).map(|id| ProgramRef { kind: "excursion".into(), id }).collect();
        let types: HashMap<u64, u64> = (1..=3).map(|id| (id, 1)).collect();
        let mut prefetch = ProgramPrefetch {
            concurrency: 4, scope: None, catalog: None, load_catalog: true, selected_photos: None, site_url: false, bulk_fits: true,
            page: false, bulk: HashMap::new(), bulk_min: 5, queued: VecDeque::new(), current: None,
        };
        let mut envelope = Envelope::default();
        prefetch.load_bulk(&cms, &pending, &types, &mut envelope).await;
        assert!(prefetch.bulk.is_empty() && envelope.log.is_empty());
        let many: VecDeque<ProgramRef> = (1..=8).map(|id| ProgramRef { kind: "excursion".into(), id }).collect();
        let types: HashMap<u64, u64> = (1..=8).map(|id| (id, 1)).collect();
        prefetch.bulk_fits = false;
        prefetch.load_bulk(&cms, &many, &types, &mut envelope).await;
        assert!(prefetch.bulk.is_empty() && envelope.log.is_empty());
        // Админка недоступна — откат к чтению по одной, без ошибки прогона.
        prefetch.bulk_fits = true;
        prefetch.load_bulk(&cms, &many, &types, &mut envelope).await;
        assert!(prefetch.bulk.is_empty());
        assert!(envelope.log.iter().any(|line| line.contains("читаю карточки по одной")));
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
        let envelope = Envelope {
            meta: json!({"name": "Дом учёных"}),
            text: "Текст".into(),
            ..Envelope::default()
        };
        let fields = Fields(&envelope);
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
            json!({"source":"commons","query":"{{ text }}"}),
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

    /// Прежняя подстановка: весь конверт копировался в JSON и путь искался по нему.
    fn render_copied(source: &str, envelope: &Envelope) -> String {
        let fields = fields_with_outputs(envelope, &envelope.outputs.expand(Value::clone));
        let mut output = String::new();
        let mut rest = source;
        while let Some(start) = rest.find("{{") {
            output.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find("}}") else {
                output.push_str(&rest[start..]);
                return output;
            };
            if let Some(value) = walk(&fields, after[..end].trim()) {
                push_value(&mut output, value);
            }
            rest = &after[end + 2..];
        }
        output.push_str(rest);
        output
    }

    #[test]
    fn borrowed_fields_render_like_a_full_copy() {
        let mut envelope = Envelope {
            meta: json!({"name":"Дом учёных","programId":2748,"kind":"excursion","siteUrl":"https://excurspb.ru/x"}),
            text: "Текст".into(),
            html: "<p>HTML</p>".into(),
            prompt: "Задание".into(),
            vars: HashMap::from([("summary".into(), "Итог".into())]),
            program: json!({"name":"Дом учёных","seo":{"h1":"H1"},"photosId":[{"id":1},{"id":2}],"priceFrom":2500,"empty":null}),
            program_details: json!({"routes":[{"id":5,"duration":"1 ч"}]}),
            condition_result: json!({"ids":[22],"result":true}),
            photos: vec![json!({"id":"a","url":"/media/a.jpg"})],
            files: vec![json!({"name":"x.md"})],
            ..Envelope::default()
        };
        envelope.outputs.insert("agent-1", node_output(&envelope));
        envelope.text = "Второй текст".into();
        envelope.outputs.insert("card", node_output(&envelope));
        let paths = [
            "", "text", "text.length", "html", "prompt", "vars", "vars.summary", "vars.missing", "vars.summary.x",
            "meta", "meta.name", "meta.programId", "meta.siteUrl", "program", "program.seo.h1", "program.photosId.1.id",
            "program.photosId.9", "program.empty", "program.priceFrom", "programDetails.routes.0.duration", "condition",
            "condition.ids", "condition.ids.0", "photos", "photos.0.url", "photos.x", "files", "files.0.name",
            "outputs", "outputs.agent-1", "outputs.agent-1.text", "outputs.card.meta.name", "outputs.card.vars.summary",
            "outputs.missing.text", "outputs.card.nothing", "missing", "..meta..name..",
        ];
        for path in paths {
            let template = format!("[{{{{ {path} }}}}]");
            assert_eq!(render(&template, &Fields(&envelope)), render_copied(&template, &envelope), "{path}");
        }
    }

    #[test]
    fn compacts_only_inputs_of_previous_programs() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let connection = store.connection().unwrap();
        connection.execute_batch("INSERT INTO scenarios (id,name,graph,updated) VALUES ('s','s','{}','now');
            INSERT INTO runs (id,scenario_id,scenario_revision,trigger,status,started) VALUES ('r','s',1,'manual','running','now');").unwrap();
        let mut envelope = Envelope { meta: json!({"name":"Дом учёных"}), text: "Текст".into(), ..Envelope::default() };
        envelope.vars.insert("price".into(), "2500".into());
        envelope.outputs.insert("agent", node_output(&envelope));
        for seq in 1..=4 {
            connection.execute("INSERT INTO run_steps (run_id,node_id,seq,status,input,started) VALUES ('r',?1,?2,'done',?3,'now')",
                rusqlite::params![format!("n{seq}"), seq, step_input(&envelope)]).unwrap();
        }
        drop(connection);
        compact_inputs(&store, "r", 1, 3);
        let connection = store.connection().unwrap();
        let input = |seq: i64| -> Value {
            serde_json::from_str(&connection.query_row("SELECT input FROM run_steps WHERE seq=?1", [seq], |row| row.get::<_, String>(0)).unwrap()).unwrap()
        };
        for seq in [1, 2] {
            let compact = input(seq);
            assert_eq!(compact["cut"], true);
            assert_eq!(compact["meta"]["name"], "Дом учёных");
            assert_eq!(compact["text"], "Текст");
            assert!(compact.get("vars").is_none());
        }
        for seq in [3, 4] {
            let full = input(seq);
            assert!(full.get("cut").is_none());
            let restored = envelope_from(Some(&full.to_string()));
            assert_eq!(restored.vars["price"], "2500", "повтор с шага получает переменные");
        }
    }

    #[test]
    fn cached_json_lengths_are_exact() {
        let mut envelope = Envelope { text: "Дом учёных \"парадные\" залы\n".repeat(50), ..Envelope::default() };
        envelope.outputs.insert("a", node_output(&envelope));
        envelope.vars.insert("price".into(), "2 500 ₽".into());
        envelope.text = "другое".into();
        envelope.outputs.insert("b", node_output(&envelope));
        envelope.outputs.insert("a", node_output(&envelope));
        envelope.outputs.insert("c", Map::from_iter([("empty".into(), Value::Null)]));
        assert_eq!(envelope.outputs.json_len(), serde_json::to_vec(&envelope.outputs).unwrap().len());
        let restored: Envelope = serde_json::from_str(&serde_json::to_string(&envelope).unwrap()).unwrap();
        assert_eq!(restored.outputs.json_len(), serde_json::to_vec(&restored.outputs).unwrap().len());
        assert_eq!(envelope_json_len(&envelope), serde_json::to_vec(&envelope_fields(&envelope, &envelope.outputs)).unwrap().len());
    }

    #[test]
    fn size_limit_matches_full_serialization() {
        let envelope = Envelope { text: "х".repeat(1000), ..Envelope::default() };
        let size = serde_json::to_vec(&fields_with_outputs(&envelope, &envelope.outputs)).unwrap().len();
        let view = envelope_fields(&envelope, &envelope.outputs);
        assert!(!json_exceeds(&view, size));
        assert!(json_exceeds(&view, size - 1));
    }

    #[test]
    fn retired_photo_banks_are_rejected_with_a_clear_message() {
        for source in ["pexels", "unsplash"] {
            let photo: Node = serde_json::from_value(node("photos", "photo", json!({"source":source,"query":"Нева"}))).unwrap();
            let error = validate_node(&photo).err().expect(source);
            assert!(error.1.contains("Wikimedia Commons"), "{}", error.1);
        }
        let commons: Node = serde_json::from_value(node("photos", "photo", json!({"source":"commons","query":"Нева"}))).unwrap();
        assert!(validate_node(&commons).is_ok());
        let sources = Scenarios::registry().as_array().unwrap().iter()
            .find(|spec| spec["type"] == "photo").unwrap()["config"][0]["options"].to_string();
        assert!(!sources.contains("pexels") && !sources.contains("unsplash"));
    }

    #[test]
    fn built_in_templates_all_pass_validation_without_warnings() {
        let templates = Scenarios::templates();
        let list = templates.as_array().unwrap();
        assert!(list.len() >= 4);
        for item in list {
            let name = item["name"].as_str().unwrap();
            assert!(!name.trim().is_empty());
            let graph = checked_graph(&item["graph"]).unwrap_or_else(|e| panic!("{name}: {}", e.1));
            let built = plan(&graph).unwrap_or_else(|e| panic!("{name}: {}", e.1));
            let warnings = collect_warnings(&built);
            assert!(warnings.is_empty(), "{name}: {warnings:?}");
        }
    }

    #[test]
    fn validates_limits_node_ids_program_each_branch_and_csv_columns() {
        let src = node("cms", "source", json!({}));
        // Invalid node ID with dots breaks {{ outputs.<id>.* }} templates.
        let bad_id = node("bad.id", "stop", json!({"action": "finish"}));
        assert!(planned(json!([src, bad_id]), json!([{"from":"cms","to":"bad.id"}])).is_err());

        // Invalid limits (0 or huge minutes) are rejected.
        let ok_end = node("end", "stop", json!({"action": "finish"}));
        let mut g: Graph = serde_json::from_value(json!({
            "nodes": [src, ok_end],
            "edges": [{"from":"cms","to":"end"}],
            "limits": {"steps": 40, "minutes": 0}
        })).unwrap();
        assert!(plan(&g).is_err());
        g.limits.minutes = MAX_LIMIT_MINUTES + 1;
        assert!(plan(&g).is_err());
        g.limits.minutes = 30;
        g.limits.steps = 0;
        assert!(plan(&g).is_err());

        // program_each with onError=branch requires the main `program` branch.
        let each_branch = node("each", "program_each", json!({
            "selection": "ids", "onError": "branch", "programIds": "[{\"kind\":\"excursion\",\"id\":1}]"
        }));
        let err_only = node("err", "export", json!({"format": "csv", "filename": "Ошибки"}));
        let err = plan_detailed(&serde_json::from_value::<Graph>(graph(
            json!([src, each_branch, err_only]),
            json!([{"from":"cms","to":"each"},{"from":"each","to":"err","port":"error"}]),
        )).unwrap()).err().unwrap();
        assert_eq!(err[0].node_id.as_deref(), Some("each"));

        // Static CSV exports with the same filename must have identical columns.
        let each = node("each", "program_each", json!({"selection": "catalog", "kind": "all"}));
        let cond = node("c", "condition", json!({"field": "program.isActive", "op": "yes"}));
        let csv1 = node("e1", "export", json!({"format": "csv", "filename": "Общий", "csvColumns": {"А": "1"}}));
        let csv2 = node("e2", "export", json!({"format": "csv", "filename": "Общий", "csvColumns": {"Б": "2"}}));
        let conflict = plan_detailed(&serde_json::from_value::<Graph>(graph(
            json!([src, each, cond, csv1, csv2]),
            json!([
                {"from":"cms","to":"each"},
                {"from":"each","to":"c"},
                {"from":"c","to":"e1","port":"true"},
                {"from":"c","to":"e2","port":"false"}
            ]),
        )).unwrap()).err().unwrap();
        assert_eq!(conflict[0].node_id.as_deref(), Some("e2"));
    }

    #[test]
    fn semantic_warnings_detect_missing_program_and_data_nodes() {
        let src = node("cms", "source", json!({"from": "text", "text": "x"}));
        let data = node("data", "program_data", json!({"scope": "photos"}));
        let skip = node("stop", "stop", json!({"action": "skip"}));
        let built = planned(
            json!([src, data, skip]),
            json!([{"from":"cms","to":"data"},{"from":"data","to":"stop"}]),
        ).unwrap();
        let warnings = collect_warnings(&built);
        assert!(warnings.iter().any(|w| w.node_id.as_deref() == Some("data")));
        assert!(warnings.iter().any(|w| w.node_id.as_deref() == Some("stop")));
    }

    #[test]
    fn source_skips_catalog_when_followed_by_program_each_ids() {
        let src = node("cms", "source", json!({}));
        let each = node("each", "program_each", json!({
            "selection": "ids",
            "programIds": "[{\"kind\":\"excursion\",\"id\":1}]"
        }));
        let end = node("end", "stop", json!({"action": "finish"}));
        let built = planned(
            json!([src, each, end]),
            json!([{"from":"cms","to":"each"},{"from":"each","to":"end"}]),
        ).unwrap();
        assert!(!source_needs_catalog(&built));

        // If a downstream node reads outputs.cms.text, catalog IS loaded.
        let tpl = node("tpl", "template", json!({"target": "text", "template": "{{ outputs.cms.text }}"}));
        let reads = planned(
            json!([src, each, tpl]),
            json!([{"from":"cms","to":"each"},{"from":"each","to":"tpl"}]),
        ).unwrap();
        assert!(source_needs_catalog(&reads));
    }
}

#[cfg(test)]
mod bench {
    //! Замер одного прохода перебора на реалистичном конверте:
    //! `cargo test --release bench_ -- --ignored --nocapture`.
    use super::*;
    use std::time::Instant;

    pub(super) fn catalog_envelope(programs: usize) -> Envelope {
        let rows: Vec<_> = (0..programs)
            .map(|id| json!({"name": format!("Экскурсия номер {id} по дворцам и паркам Петербурга"), "id": id, "kind": "excursion"}))
            .collect();
        let mut envelope = Envelope {
            text: serde_json::to_string(&rows).unwrap(),
            meta: json!({"kind": "cms"}),
            ..Envelope::default()
        };
        envelope.outputs.insert("source", node_output(&envelope));
        envelope
    }

    pub(super) fn card(id: u64) -> Value {
        let paragraph = "Парадные залы, лестницы и интерьеры особняка на Дворцовой набережной. ".repeat(40);
        json!({"entity": {
            "id": id, "name": format!("Дом учёных {id}"), "shortDescription": paragraph.clone(),
            "description": format!("<p>{paragraph}</p><p>{paragraph}</p>"), "priceFrom": 2500,
            "seo": {"title": "Дом учёных", "h1": "Экскурсия", "description": paragraph.clone()},
            "programByDays": [paragraph.clone(), paragraph.clone()],
            "tagsId": (0..30).collect::<Vec<_>>(), "photosId": (0..12).map(|id| json!({"id": id})).collect::<Vec<_>>()
        }, "siteUrl": "https://excurspb.ru/excursion/x"})
    }

    pub(super) fn batch_of(envelope: &Envelope, programs: usize) -> Box<ProgramBatch> {
        let pending = (0..programs as u64).map(|id| ProgramRef { kind: "excursion".into(), id }).collect();
        Box::new(ProgramBatch { node: "each".into(), pending, seed: batch_seed(envelope) })
    }

    /// Один шаг глазами движка: запись входа в историю, работа ноды, выход.
    fn step(envelope: &mut Envelope, id: &str, work: impl FnOnce(&mut Envelope)) -> usize {
        let input = step_input(envelope);
        work(envelope);
        envelope.outputs.insert(id, node_output(envelope));
        assert!(envelope.outputs.json_len() <= ENVELOPE_LIMIT);
        input.len() + step_output(&serde_json::from_value::<Node>(json!({"id":id,"type":"template","config":{}})).unwrap(), envelope, None).to_string().len()
    }

    #[test]
    #[ignore]
    fn bench_catalog_iteration() {
        let catalog = catalog_envelope(4400);
        let mut envelope = catalog.clone();
        let mut batch = batch_of(&catalog, 400);
        let started = Instant::now();
        let mut bytes = 0;
        for _ in 0..400 {
            let target = batch.pending.pop_front().unwrap();
            let log = std::mem::take(&mut envelope.log);
            envelope = batch.seed.clone();
            envelope.log = log;
            set_program(&target, &mut envelope, card(target.id));
            envelope.batch = Some(batch);
            bytes += step(&mut envelope, "each", |_| {});
            bytes += step(&mut envelope, "tpl", |envelope| {
                envelope.prompt = render("Перепиши «{{ meta.name }}»: {{ text }} SEO: {{ program.seo.h1 }}", &Fields(envelope));
            });
            bytes += step(&mut envelope, "vars", |envelope| {
                let value = render("{{ program.priceFrom }}", &Fields(envelope));
                envelope.vars.insert("price".into(), value);
            });
            bytes += step(&mut envelope, "agent", |envelope| {
                envelope.text = format!("{}\n\nНовая версия текста", envelope.text);
                push_log(envelope, "агент: готово".into());
            });
            bytes += step(&mut envelope, "csv", |envelope| {
                let _ = render("{{ meta.name }};{{ vars.price }};{{ outputs.agent.text }}", &Fields(envelope));
            });
            batch = envelope.batch.take().unwrap();
        }
        let elapsed = started.elapsed();
        println!("BENCH 400 программ × 5 шагов: {:?} ({:?} на программу), записано в историю {} КБ",
            elapsed, elapsed / 400, bytes / 1024);
    }
}
#[cfg(test)]
mod bench_parts {
    use super::*;
    use std::time::Instant;
    fn time(label: &str, runs: u32, mut work: impl FnMut()) {
        let started = Instant::now();
        for _ in 0..runs { work(); }
        println!("PART {label}: {:?}", started.elapsed() / runs);
    }
    #[test]
    #[ignore]
    fn bench_parts_of_a_step() {
        let catalog = super::bench::catalog_envelope(4400);
        let mut batch = super::bench::batch_of(&catalog, 10);
        let target = batch.pending.pop_front().unwrap();
        let card = super::bench::card(target.id);
        let mut envelope = batch.seed.clone();
        set_program(&target, &mut envelope, card.clone());
        envelope.batch = Some(batch);
        for id in ["each", "tpl", "vars", "agent"] { envelope.outputs.insert(id, node_output(&envelope)); }
        time("seed clone", 200, || { let _ = envelope.batch.as_ref().unwrap().seed.clone(); });
        time("set_program", 200, || { let mut e = Envelope::default(); set_program(&target, &mut e, card.clone()); });
        time("step_input", 200, || { let _ = step_input(&envelope); });
        time("node_output", 200, || { let _ = node_output(&envelope); });
        time("outputs.insert", 200, || { let mut o = envelope.outputs.clone(); o.insert("x", node_output(&envelope)); });
        time("outputs.json_len", 200, || { let _ = envelope.outputs.json_len(); });
        time("push_log", 200, || { let mut e = envelope.clone(); push_log(&mut e, "x".into()); });
        time("render", 200, || { let _ = render("{{ meta.name }} {{ text }} {{ program.seo.h1 }}", &Fields(&envelope)); });
        time("envelope clone", 200, || { let _ = envelope.clone(); });
    }
}
