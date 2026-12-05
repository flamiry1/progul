use crate::{
    agents::Agents,
    error::{Error, Result},
    photo_review::{Fingerprint, PHOTO_LIMIT, Reviewer, Season},
    photos::{self, Photo},
    store::{DraftInput, Store},
};
use futures_util::{StreamExt, future::join_all, stream};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, Semaphore},
    time::{Instant, timeout_at},
};
use uuid::Uuid;

const CONCURRENT_STOPS: usize = 6;
const PHOTOS_PER_STOP: usize = 6;
const BANKS: [&str; 1] = ["commons"];
/// Фотобанки, которые больше не используются. В старых запросах их просто пропускаем.
const RETIRED_BANKS: [&str; 2] = ["pexels", "unsplash"];
static SEARCH_SLOTS: Semaphore = Semaphore::const_new(12);
const STOP_TIMEOUT: Duration = Duration::from_secs(8 * 60);
const JOB_RETENTION: Duration = Duration::from_secs(3600);

fn default_sources() -> HashSet<String> {
    BANKS.into_iter().map(str::to_owned).collect()
}

/// Отбрасывает Pexels и Unsplash из сохранённых в браузере настроек и старых проверок.
/// Если других источников не осталось, ищем на Wikimedia Commons.
fn usable_sources<'de, D: serde::Deserializer<'de>>(input: D) -> std::result::Result<HashSet<String>, D::Error> {
    let mut sources = <HashSet<String> as serde::Deserialize>::deserialize(input)?;
    let before = sources.len();
    sources.retain(|source| !RETIRED_BANKS.contains(&source.as_str()));
    if sources.is_empty() && before > 0 {
        sources = default_sources();
    }
    Ok(sources)
}

fn validate_sources(sources: &HashSet<String>) -> Result<()> {
    if sources.is_empty()
        || sources
            .iter()
            .any(|source| !BANKS.contains(&source.as_str()))
    {
        return Err(Error::bad("Выберите хотя бы один фотобанк из списка"));
    }
    Ok(())
}

#[derive(Default)]
pub struct Jobs(Mutex<HashMap<Uuid, Arc<Job>>>);

struct Job {
    created: Instant,
    total: usize,
    completed: AtomicUsize,
    result: Mutex<Option<Selection>>,
    stops: Vec<Mutex<StopProgress>>,
}

#[derive(Clone, Serialize)]
struct StopProgress {
    name: String,
    stage: &'static str,
    checked: usize,
    matched: usize,
}

async fn report_stop(
    progress: Option<&Mutex<StopProgress>>,
    stage: &'static str,
    checked: usize,
    matched: usize,
) {
    if let Some(progress) = progress {
        let mut stop = progress.lock().await;
        stop.stage = stage;
        stop.checked = checked;
        stop.matched = matched;
    }
}

impl Jobs {
    pub async fn start(&self, id: Uuid, agents: Arc<Agents>, input: Request) -> Result<()> {
        validate(&input)?;
        let mut jobs = self.0.lock().await;
        jobs.retain(|_, job| {
            job.created.elapsed() < JOB_RETENTION
                || job.completed.load(Ordering::Relaxed) < job.total
        });
        if jobs.contains_key(&id) {
            return Ok(());
        }
        if jobs
            .values()
            .filter(|job| job.completed.load(Ordering::Relaxed) < job.total)
            .count()
            >= 4
            || jobs.len() >= 256
        {
            return Err(Error::conflict(
                "Слишком много подборов фото. Повторите позже.",
            ));
        }
        let job = Arc::new(Job {
            created: Instant::now(),
            total: input.subjects.len(),
            completed: AtomicUsize::new(0),
            result: Mutex::new(None),
            stops: input
                .subjects
                .iter()
                .map(|subject| {
                    Mutex::new(StopProgress {
                        name: subject.name.clone(),
                        stage: "queued",
                        checked: 0,
                        matched: 0,
                    })
                })
                .collect(),
        });
        jobs.insert(id, Arc::clone(&job));
        tokio::spawn(async move {
            let result = collect_selection(&agents, input, Some(&job)).await;
            *job.result.lock().await = Some(result);
        });
        Ok(())
    }

    pub async fn status(&self, id: Uuid) -> Result<serde_json::Value> {
        let job = self
            .0
            .lock()
            .await
            .get(&id)
            .cloned()
            .ok_or_else(|| Error::missing("Подбор фото истёк. Запустите его заново."))?;
        let stops = join_all(
            job.stops
                .iter()
                .map(|stop| async { stop.lock().await.clone() }),
        )
        .await;
        let result = job.result.lock().await;
        Ok(serde_json::json!({
            "completed": job.completed.load(Ordering::Relaxed), "total": job.total, "stops": stops, "result": &*result,
        }))
    }
}

#[derive(Default)]
pub struct EditorialJobs(Mutex<HashMap<Uuid, Arc<EditorialJob>>>);

struct EditorialJob {
    created: Instant,
    progress: Mutex<serde_json::Value>,
}

#[derive(Deserialize)]
pub struct EditorialRequest {
    title: String,
    chat_id: String,
    queries: Vec<String>,
    platform: String,
    limit: usize,
    season: Season,
    #[serde(default = "default_sources", deserialize_with = "usable_sources")]
    sources: HashSet<String>,
    #[serde(default)]
    retry: bool,
}

impl EditorialJobs {
    pub async fn start(
        &self,
        id: Uuid,
        agents: Arc<Agents>,
        store: Arc<Store>,
        input: EditorialRequest,
    ) -> Result<()> {
        validate_sources(&input.sources)?;
        if input.title.trim().is_empty()
            || input.title.chars().count() > 240
            || input.chat_id.is_empty()
            || input.chat_id.len() > 100
            || input.queries.is_empty()
            || input.queries.len() > 3
            || input
                .queries
                .iter()
                .any(|q| q.trim().is_empty() || q.chars().count() > 150)
            || !["site", "dzen"].contains(&input.platform.as_str())
            || !(1..=18).contains(&input.limit)
        {
            return Err(Error::bad("Проверьте параметры подбора фото"));
        }
        let request_id = id.to_string();
        if store.photo_selection_deleted(&request_id)? {
            return Ok(());
        }
        let mut jobs = self.0.lock().await;
        jobs.retain(|_, job| {
            job.created.elapsed() < JOB_RETENTION
                || job
                    .progress
                    .try_lock()
                    .map_or(true, |progress| progress["status"] == "running")
        });
        if let Some(job) = jobs.get(&id) {
            if !input.retry || job.progress.lock().await["status"] != "failed" {
                return Ok(());
            }
            jobs.remove(&id);
        }
        let saved = store
            .list(Some("photos"))?
            .into_iter()
            .find(|draft| draft.body["assistantRequest"] == request_id);
        let mut running = 0;
        for job in jobs.values() {
            if job.progress.lock().await["status"] == "running" {
                running += 1;
            }
        }
        if (saved.is_none() && running >= 4) || jobs.len() >= 256 {
            return Err(Error::conflict(
                "Слишком много подборов фото. Повторите позже.",
            ));
        }
        let progress = if let Some(draft) = saved {
            serde_json::json!({"status":"done","draftId":draft.id})
        } else {
            serde_json::json!({"status":"running","phase":"locating","stage":"Прогул уточняет, где искать…"})
        };
        let job = Arc::new(EditorialJob {
            created: Instant::now(),
            progress: Mutex::new(progress),
        });
        jobs.insert(id, Arc::clone(&job));
        if job.progress.lock().await["status"] == "done" {
            return Ok(());
        }
        tokio::spawn(async move {
            let result = async {
                let photos = editorial_search(&agents, &job, &input).await?;
                *job.progress.lock().await = serde_json::json!({"status":"running","phase":"saving","stage":"Прогул собирает подборку…","count":photos.len(),"limit":input.limit});
                store.save(None, DraftInput {
                    kind:"photos".into(),
                    title:input.title,
                    body:serde_json::json!({
                        "assistantChat":input.chat_id, "assistantRequest":request_id,
                        "platform":input.platform, "requestedPhotos":input.limit,
                        "photos":photos, "content":input.queries.join("\n"),
                    }),
                    revision:None,
                })
            }.await;
            *job.progress.lock().await = match result {
                Ok(draft) => serde_json::json!({"status":"done","draftId":draft.id}),
                Err(error) => serde_json::json!({"status":"failed","error":error.1}),
            };
        });
        Ok(())
    }

    pub async fn status(&self, store: &Store, id: Uuid) -> Result<serde_json::Value> {
        if store.photo_selection_deleted(&id.to_string())? {
            return Ok(serde_json::json!({"status":"deleted"}));
        }
        let job = self
            .0
            .lock()
            .await
            .get(&id)
            .cloned()
            .ok_or_else(|| Error::missing("Подбор фото истёк"))?;
        Ok(job.progress.lock().await.clone())
    }
}

async fn editorial_search(
    agents: &Agents,
    job: &EditorialJob,
    input: &EditorialRequest,
) -> Result<Vec<Photo>> {
    let reviewer = Reviewer::new(agents);
    let mut searches = input
        .queries
        .iter()
        .map(|query| {
            (
                query,
                HashSet::new(),
                BANKS
                    .into_iter()
                    .filter(|source| input.sources.contains(*source))
                    .map(|source| Bank {
                        source,
                        query: query.clone(),
                        more: true,
                        seen: HashSet::new(),
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<Vec<_>>();
    let mut accepted = Vec::<Photo>::new();
    let areas = join_all(input.queries.iter().map(|query| photos::photo_area(query))).await;
    let mut checked = 0;
    let mut found_page = false;
    let mut search_error = None;
    for page in 1.. {
        if !searches
            .iter()
            .any(|(_, _, banks)| banks.iter().any(|bank| bank.more))
        {
            break;
        }
        for ((query, tested, banks), area) in searches.iter_mut().zip(&areas) {
            if !banks.iter().any(|bank| bank.more) {
                continue;
            }
            *job.progress.lock().await = serde_json::json!({"status":"running","phase":"searching","stage":"Прогул заглядывает в фотобанки…","query":query,"checked":checked,"count":accepted.len(),"limit":input.limit});
            let mut pages = Vec::new();
            for result in join_all(
                banks
                    .iter_mut()
                    .filter(|bank| bank.more)
                    .map(|bank| bank.page(page, &input.platform)),
            )
            .await
            {
                match result {
                    Ok(photos) => {
                        pages.push(photos.into_iter());
                        found_page = true;
                    }
                    Err(error) => {
                        search_error.get_or_insert(error);
                    }
                }
            }
            let mut candidates = (0..pages.iter().map(ExactSizeIterator::len).max().unwrap_or(0))
                .flat_map(|_| {
                    pages
                        .iter_mut()
                        .filter_map(Iterator::next)
                        .collect::<Vec<_>>()
                })
                .filter(|photo| {
                    !accepted
                        .iter()
                        .any(|saved| saved.id == photo.id || saved.url == photo.url)
                        && tested.insert(photo.id.clone())
                })
                .collect::<Vec<_>>()
                .into_iter();
            loop {
                let mut batch = candidates.by_ref().take(PHOTO_LIMIT).collect::<Vec<_>>();
                if batch.is_empty() {
                    break;
                }
                *job.progress.lock().await = serde_json::json!({"status":"running","phase":"checking","stage":"Прогул сверяет место съёмки и смотрит кадры…","query":query,"checked":checked,"count":accepted.len(),"limit":input.limit});
                let verdicts = reviewer
                    .check_photos(query, None, input.season, &mut batch, area.as_ref())
                    .await?;
                checked += verdicts.len();
                if verdicts.is_empty() {
                    return Err(Error::upstream(
                        "Прогул не смог открыть найденные фото. Попробуйте ещё раз.",
                    ));
                }
                for photo in batch {
                    if verdicts.iter().any(|item| item.ok && item.id == photo.id)
                        && !accepted.iter().any(|saved| saved.url == photo.url)
                    {
                        accepted.push(photo);
                        if accepted.len() == input.limit {
                            return Ok(accepted);
                        }
                    }
                }
            }
        }
    }
    if let Some(error) = search_error.filter(|_| !found_page) {
        return Err(error);
    }
    Ok(accepted)
}

#[derive(Deserialize)]
pub struct Request {
    subjects: Vec<Subject>,
    #[serde(default)]
    season: Season,
    #[serde(default = "default_sources", deserialize_with = "usable_sources")]
    sources: HashSet<String>,
    #[serde(default)]
    exclude_ids: HashSet<String>,
}

#[derive(Deserialize)]
struct Subject {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    search_name: Option<String>,
}

#[derive(Serialize)]
pub struct Match {
    #[serde(flatten)]
    photo: Photo,
    stop: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    caption: Option<String>,
}

#[derive(Serialize)]
pub struct Selection {
    photos: Vec<Match>,
    missing: Vec<String>,
    incomplete: Vec<String>,
    issues: Vec<Issue>,
}

#[derive(Serialize)]
struct Issue {
    reason: String,
    stops: Vec<String>,
}

fn validate(input: &Request) -> Result<()> {
    validate_sources(&input.sources)?;
    if input.exclude_ids.len() > 720
        || input
            .exclude_ids
            .iter()
            .any(|id| id.is_empty() || id.len() > 200)
    {
        return Err(Error::bad(
            "Не удалось прочитать список уже показанных фото",
        ));
    }
    if input.subjects.is_empty() {
        return Err(Error::bad("Укажите достопримечательности для поиска фото"));
    }
    let mut names = HashSet::new();
    for subject in &input.subjects {
        if subject.name.trim().is_empty()
            || subject.name.chars().count() > 150
            || subject.description.chars().count() > 300
            || subject
                .search_name
                .as_ref()
                .is_some_and(|name| name.chars().count() > 150)
            || !names.insert(subject.name.trim().to_lowercase())
        {
            return Err(Error::bad(
                "Проверьте названия и описания достопримечательностей",
            ));
        }
    }
    Ok(())
}

pub async fn select(agents: &Agents, input: Request) -> Result<Selection> {
    validate(&input)?;
    Ok(collect_selection(agents, input, None).await)
}

async fn collect_selection(agents: &Agents, input: Request, job: Option<&Job>) -> Selection {
    let reviewer = Reviewer::new(agents);
    let reviewer = &reviewer;
    let excluded = &input.exclude_ids;
    let sources = &input.sources;
    let season = input.season;
    let mut results = stream::iter(input.subjects.into_iter().enumerate())
        .map(|(index, subject)| async move {
            let result = collect(
                &subject,
                season,
                reviewer,
                excluded,
                sources,
                job.map(|job| &job.stops[index]),
            )
            .await;
            eprintln!(
                "Подбор фото {:?} · отобрано {} · проверка по источникам: {:?} · замечания: {:?}",
                subject.name,
                result.photos.len(),
                result.outcomes,
                result.errors
            );
            if let Some(job) = job {
                let mut stop = job.stops[index].lock().await;
                stop.stage = if result.errors.is_empty() {
                    "done"
                } else {
                    "incomplete"
                };
                stop.matched = result.photos.len();
                job.completed.fetch_add(1, Ordering::Relaxed);
            }
            (index, subject, result)
        })
        .buffer_unordered(CONCURRENT_STOPS)
        .collect::<Vec<_>>()
        .await;
    results.sort_by_key(|(index, _, _)| *index);

    let mut selection = Selection {
        photos: vec![],
        missing: vec![],
        incomplete: vec![],
        issues: vec![],
    };
    let mut ids = HashSet::new();
    let mut urls = HashSet::new();
    let mut fingerprints = Vec::<Fingerprint>::new();
    for (_, subject, result) in results {
        let start = selection.photos.len();
        selection
            .photos
            .extend(result.photos.into_iter().filter_map(|selected| {
                let SelectedPhoto {
                    photo,
                    fingerprint,
                    caption,
                } = selected;
                if ids.contains(&photo.id)
                    || urls.contains(&photo.url)
                    || fingerprint.as_ref().is_some_and(|candidate| {
                        fingerprints.iter().any(|other| candidate.matches(other))
                    })
                {
                    return None;
                }
                ids.insert(photo.id.clone());
                urls.insert(photo.url.clone());
                fingerprints.extend(fingerprint);
                Some(Match {
                    photo,
                    stop: subject.name.clone(),
                    caption,
                })
            }));
        if !result.errors.is_empty() {
            for reason in result.errors {
                if let Some(issue) = selection
                    .issues
                    .iter_mut()
                    .find(|issue| issue.reason == reason)
                {
                    issue.stops.push(subject.name.clone());
                } else {
                    selection.issues.push(Issue {
                        reason,
                        stops: vec![subject.name.clone()],
                    });
                }
            }
            selection.incomplete.push(subject.name);
        } else if selection.photos.len() == start {
            selection.missing.push(subject.name);
        }
    }
    selection
}

struct Bank {
    source: &'static str,
    query: String,
    more: bool,
    seen: HashSet<String>,
}

impl Bank {
    async fn page(&mut self, page: u32, platform: &str) -> Result<Vec<Photo>> {
        if !self.more {
            return Ok(vec![]);
        }
        let _slot = if self.source == "commons" {
            None
        } else {
            Some(SEARCH_SLOTS.acquire().await.map_err(Error::internal)?)
        };
        let result = photos::search_page(&self.query, platform, self.source, page).await;
        match result {
            Ok(result) => {
                let new_results = result
                    .result_ids
                    .into_iter()
                    .fold(false, |found, id| self.seen.insert(id) || found);
                self.more = result.has_more && new_results;
                Ok(result.photos)
            }
            Err(error) => {
                self.more = false;
                Err(error)
            }
        }
    }
}

#[derive(Default)]
struct StopResult {
    photos: Vec<SelectedPhoto>,
    errors: Vec<String>,
    outcomes: BTreeMap<String, BTreeMap<&'static str, usize>>,
}

struct SelectedPhoto {
    photo: Photo,
    fingerprint: Option<Fingerprint>,
    caption: Option<String>,
}

impl StopResult {
    fn record_error(&mut self, reason: String) {
        if !self.errors.contains(&reason) {
            self.errors.push(reason);
        }
    }

    fn record_outcome(&mut self, provider: &str, outcome: &'static str) {
        *self
            .outcomes
            .entry(provider.to_owned())
            .or_default()
            .entry(outcome)
            .or_default() += 1;
    }
}

async fn collect(
    subject: &Subject,
    season: Season,
    reviewer: &Reviewer<'_>,
    excluded: &HashSet<String>,
    sources: &HashSet<String>,
    progress: Option<&Mutex<StopProgress>>,
) -> StopResult {
    let deadline = Instant::now() + STOP_TIMEOUT;
    let name = subject.name.trim();
    let semimostye = matches!(name.to_lowercase().as_str(), "семимостье" | "семимостие");
    let review_query = if semimostye {
        "Семимостье в Санкт-Петербурге, панорама пересечения Крюкова канала и канала Грибоедова у Пикалова моста"
    } else {
        name
    };
    report_stop(progress, "locating", 0, 0).await;
    let lookup = if semimostye {
        "Пикалов мост"
    } else {
        subject
            .search_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(name)
    };
    let exact = photos::photo_place_details(lookup).await;
    let (search_name, details) = if exact.resolved() {
        (lookup, exact)
    } else if let Some((place, detail)) = lookup
        .split_once(" (")
        .and_then(|(place, detail)| Some((place, detail.strip_suffix(')')?)))
    {
        let (mut specific, place_details) = tokio::join!(
            photos::photo_place_details(detail),
            photos::photo_place_details(place),
        );
        if specific.resolved() {
            specific.area = specific.area.or(place_details.area);
            (detail, specific)
        } else {
            (place, place_details)
        }
    } else {
        (lookup, exact)
    };
    let mut banks = Vec::new();
    for source in BANKS.into_iter().filter(|source| sources.contains(*source)) {
        let query = details
            .english
            .as_deref()
            .filter(|_| source != "commons")
            .unwrap_or(search_name);
        let keyword = match (query != search_name, season) {
            (true, Season::Winter) => "winter",
            (true, Season::Summer) => "summer",
            _ => season.keyword(),
        };
        let seasonal = (!keyword.is_empty()).then(|| format!("{query} {keyword}"));
        let category = details
            .commons_category
            .as_deref()
            .filter(|_| source == "commons")
            .map(|category| format!("incategory:\"{category}\""));
        for query in category
            .as_deref()
            .into_iter()
            .chain(seasonal.as_deref())
            .chain([query])
        {
            banks.push(Bank {
                source,
                query: query.to_owned(),
                more: true,
                seen: HashSet::new(),
            });
        }
    }
    let mut seen = HashSet::new();
    let mut result = StopResult::default();
    let mut checked = 0;
    for page in 1.. {
        if !banks.iter().any(|bank| bank.more) {
            break;
        }
        report_stop(progress, "searching", checked, result.photos.len()).await;
        let Ok(responses) = timeout_at(
            deadline,
            join_all(banks.iter_mut().map(|bank| bank.page(page, "site"))),
        )
        .await
        else {
            result.record_error("Поиск по остановке достиг предельного времени.".into());
            break;
        };
        let mut pages = responses
            .into_iter()
            .filter_map(|response| match response {
                Ok(photos) => Some(photos.into_iter()),
                Err(error) => {
                    result.record_error(format!("Поиск в фотобанке. {}", error.1));
                    None
                }
            })
            .collect::<Vec<_>>();
        let candidates: Vec<Photo> =
            (0..pages.iter().map(ExactSizeIterator::len).max().unwrap_or(0))
                .flat_map(|_| {
                    pages
                        .iter_mut()
                        .filter_map(Iterator::next)
                        .collect::<Vec<_>>()
                })
                .filter(|photo| {
                    photo.width >= 1000
                        && !excluded.contains(&photo.id)
                        && seen.insert(photo.id.clone())
                })
                .collect();
        let mut candidates = candidates.into_iter();
        loop {
            let full = result.photos.len() == PHOTOS_PER_STOP;
            let mut batch = candidates
                .by_ref()
                .filter(|photo| {
                    !full
                        || result
                            .photos
                            .iter()
                            .all(|saved| saved.photo.provider != photo.provider)
                })
                .take(PHOTO_LIMIT)
                .collect::<Vec<_>>();
            if batch.is_empty() {
                break;
            }
            report_stop(progress, "checking", checked, result.photos.len()).await;
            let verdicts = match timeout_at(
                deadline,
                reviewer.check_photos(
                    review_query,
                    Some(&subject.description),
                    season,
                    &mut batch,
                    details.area.as_ref(),
                ),
            )
            .await
            {
                Ok(Ok(verdicts)) => verdicts,
                Ok(Err(error)) => {
                    result.record_error(error.1);
                    return result;
                }
                Err(_) => {
                    result.record_error("Прогул не успел проверить все фото.".into());
                    return result;
                }
            };
            checked += verdicts.len();
            report_stop(progress, "checking", checked, result.photos.len()).await;
            if verdicts.len() < batch.len() {
                result.record_error("Часть превью не удалось загрузить для проверки.".into());
            }
            let mut verdicts = verdicts
                .into_iter()
                .map(|verdict| (verdict.id.clone(), verdict))
                .collect::<HashMap<_, _>>();
            for photo in batch {
                let Some(verdict) = verdicts.remove(&photo.id) else {
                    result.record_outcome(&photo.provider, "превью не проверено");
                    continue;
                };
                if !verdict.ok {
                    result.record_outcome(
                        &photo.provider,
                        verdict.rejection.unwrap_or("кадр отклонён проверкой"),
                    );
                    continue;
                }
                let (fingerprint, caption) = (verdict.fingerprint, verdict.caption);
                if fingerprint.as_ref().is_some_and(|candidate| {
                    result.photos.iter().any(|existing| {
                        existing
                            .fingerprint
                            .as_ref()
                            .is_some_and(|hash| candidate.matches(hash))
                    })
                }) {
                    result.record_outcome(&photo.provider, "дубликат");
                    continue;
                }
                result.record_outcome(&photo.provider, "прошло проверку");
                if result.photos.len() == PHOTOS_PER_STOP {
                    if result
                        .photos
                        .iter()
                        .any(|saved| saved.photo.provider == photo.provider)
                    {
                        continue;
                    }
                    // A verified shot from another source can replace a repeated source.
                    let Some(index) = result.photos.iter().rposition(|saved| {
                        result
                            .photos
                            .iter()
                            .filter(|item| item.photo.provider == saved.photo.provider)
                            .count()
                            > 1
                    }) else {
                        continue;
                    };
                    result.photos.remove(index);
                }
                result.photos.push(SelectedPhoto {
                    photo,
                    fingerprint,
                    caption,
                });
            }
            if full
                || (result.photos.len() == PHOTOS_PER_STOP
                    && result
                        .photos
                        .iter()
                        .any(|photo| photo.photo.provider != result.photos[0].photo.provider))
            {
                break;
            }
        }
        if result.photos.len() == PHOTOS_PER_STOP {
            result.errors.clear();
            break;
        }
    }
    result
}
