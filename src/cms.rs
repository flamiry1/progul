use crate::error::{Error, Result};
use crate::store::{Draft, Store};
use axum::http::StatusCode;
use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::{Client, RequestBuilder, Response, header::RETRY_AFTER};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use rusqlite::OptionalExtension;
use std::{collections::{BTreeSet, HashMap}, path::Path, time::Duration};
use tokio::{
    sync::{Mutex, RwLock, Semaphore, SemaphorePermit},
    time::{Instant, sleep_until, timeout_at},
};

const CMS_URL: &str = "https://excurspb.ru";
const CONCURRENT_REQUESTS: usize = 4;
const REQUEST_GAP: Duration = Duration::from_millis(125);
const MAX_REQUEST_GAP: Duration = Duration::from_secs(2);
const RATE_LIMIT_WAIT: Duration = Duration::from_secs(120);
const READ_RETRIES: u32 = 3;
const RESPONSE_LIMIT: usize = 16 * 1024 * 1024;
const PROGRAM_FIELDS: &[&str] = &[
    "name",
    "description",
    "shortDescription",
    "productCard",
    "duration",
    "programByDays",
    "priceFrom",
    "comment",
    "age",
    "pageId",
    "pagesAdditionalId",
    "excursionTypeId",
    "isActive",
    "isArchive",
    "tagsId",
    "seo",
    "photosId",
];

#[derive(Clone, Deserialize)]
pub struct Credentials {
    username: String,
    password: String,
}

pub struct Cms {
    client: Client,
    root: String,
    credentials: RwLock<Option<Credentials>>,
    permissions: BTreeSet<String>,
    upload_type: Option<String>,
    mutation: Mutex<()>,
    request_slots: Semaphore,
    pace: Mutex<RequestPace>,
}

struct RequestPace {
    next_request: Instant,
    cooldown: Instant,
    gap: Duration,
}

impl RequestPace {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            next_request: now,
            cooldown: now,
            gap: REQUEST_GAP,
        }
    }

    fn slow_down(&mut self, response: &Response, attempt: u32) {
        let now = Instant::now();
        let delay = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|header| header.to_str().ok())
            .and_then(|value| {
                let value = value.trim();
                if let Ok(seconds) = value.parse::<u64>() {
                    return Some(Duration::from_secs(seconds));
                }
                let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
                Some(date.signed_duration_since(chrono::Utc::now())
                    .to_std().unwrap_or_default())
            })
            .unwrap_or_else(|| Duration::from_secs(2_u64.pow(attempt + 1)));
        self.cooldown = self.cooldown.max(
            now.checked_add(delay).unwrap_or(now + Duration::from_secs(24 * 60 * 60)),
        );
        self.gap = (self.gap * 2).min(MAX_REQUEST_GAP);
    }
}

#[derive(Deserialize)]
pub struct Update {
    pub base: Map<String, Value>,
    pub changes: Map<String, Value>,
}

#[derive(Deserialize)]
pub struct Confirm {
    pub confirm: String,
}

impl Cms {
    pub fn new() -> Result<Self> {
        let username = read_runtime_secret("PROGULKI_CMS_USER")?;
        let password = read_runtime_secret("PROGULKI_CMS_PASSWORD")?;
        let credentials = match (username, password) {
            (Some(username), Some(password)) => Some(Credentials { username, password }),
            (None, None) => None,
            _ => return Err(Error::bad("Настройте вместе имя пользователя и пароль админки")),
        };
        let permissions = std::env::var("PROGULKI_CMS_WRITE")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let upload_type = std::env::var("PROGULKI_PHOTO_FILE_TYPE").ok().filter(|s| {
            !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_alphanumeric())
        });
        Self::with_config(CMS_URL.into(), credentials, permissions, upload_type)
    }

    /// Админка по другому адресу с готовыми учётными данными — для тестов с подменным сервером.
    #[cfg(test)]
    pub(crate) fn for_tests(root: String) -> Self {
        let credentials = Credentials { username: "test".into(), password: "test".into() };
        Self::with_config(root, Some(credentials), BTreeSet::new(), None).unwrap()
    }

    fn with_config(
        root: String,
        credentials: Option<Credentials>,
        permissions: BTreeSet<String>,
        upload_type: Option<String>,
    ) -> Result<Self> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(40))
            .no_proxy()
            .build()
            .map_err(Error::internal)?;
        Ok(Self {
            client,
            root,
            credentials: RwLock::new(credentials),
            permissions,
            upload_type,
            mutation: Mutex::new(()),
            request_slots: Semaphore::new(CONCURRENT_REQUESTS),
            pace: Mutex::new(RequestPace::new()),
        })
    }

    pub async fn capabilities(&self) -> Value {
        json!({
            "connected": self.credentials.read().await.is_some(),
            "writes": self.permissions, "upload": self.upload_type.is_some() && self.permissions.contains("photo.upload")
        })
    }

    pub async fn connect(&self, credentials: Credentials) -> Result<()> {
        if credentials.username.trim().is_empty()
            || credentials.username.contains(':')
            || credentials.password.is_empty()
            || credentials.username.len() > 400
            || credentials.password.len() > 2000
        {
            return Err(Error::bad("Укажите логин и пароль админки"));
        }
        let response = self
            .post_as(
                "/ajax/admin-old/entity/excursion/2748/get/",
                json!({"joinEntities":[]}),
                &credentials,
                false,
            )
            .await?;
        if response.pointer("/entity/id").and_then(id_value) != Some(2748) {
            return Err(Error::upstream(
                "Админка не подтвердила чтение контрольной карточки",
            ));
        }
        let _guard = self.mutation.lock().await;
        *self.credentials.write().await = Some(credentials);
        Ok(())
    }

    pub async fn disconnect(&self) {
        let _guard = self.mutation.lock().await;
        *self.credentials.write().await = None;
    }

    async fn request_credentials(&self) -> Result<Credentials> {
        self.credentials.read().await.clone().ok_or_else(|| {
            Error(
                StatusCode::UNAUTHORIZED,
                "Подключите админку в настройках".into(),
            )
        })
    }

    fn allow(&self, operation: &str) -> Result<()> {
        if self.permissions.contains(operation) {
            return Ok(());
        }
        Err(Error::blocked(
            "Эта операция записи админки отключена в конфигурации",
        ))
    }

    async fn request_slot(&self) -> Result<SemaphorePermit<'_>> {
        let slot = self.request_slots.acquire().await.map_err(Error::internal)?;
        loop {
            let next_request = {
                let mut pace = self.pace.lock().await;
                let now = Instant::now();
                let ready = pace.next_request.max(pace.cooldown);
                if ready <= now {
                    if now.duration_since(pace.cooldown) >= Duration::from_secs(60) {
                        pace.gap = REQUEST_GAP;
                    }
                    pace.next_request = now + pace.gap;
                    return Ok(slot);
                }
                ready
            };
            sleep_until(next_request).await;
        }
    }

    async fn request_json(&self, mut request: RequestBuilder, read: bool) -> Result<Value> {
        let deadline = Instant::now() + RATE_LIMIT_WAIT;
        let unavailable = || Error::upstream("Админка временно ограничила запросы. Попробуйте позже.");
        let mut attempt = 0;
        loop {
            let retry = if read && attempt < READ_RETRIES {
                request.try_clone()
            } else {
                None
            };
            let _slot = timeout_at(deadline, self.request_slot())
                .await.map_err(|_| unavailable())??;
            let response = request.send().await.map_err(transport_error)?;
            if response.status() != StatusCode::TOO_MANY_REQUESTS {
                return decode_response(response).await;
            }
            self.pace.lock().await.slow_down(&response, attempt);
            let Some(retry) = retry else {
                return Err(unavailable());
            };
            attempt += 1;
            request = retry;
        }
    }

    async fn post_as(
        &self,
        path: &str,
        body: Value,
        credentials: &Credentials,
        text: bool,
    ) -> Result<Value> {
        // The admin API uses POST for reads and mutations alike.
        let read = if path == "/ajax/admin/custom-request/" {
            matches!(
                body["action"].as_str(),
                Some("get" | "get-schedule" | "schedule-dates" | "schedule-prices")
            )
        } else {
            path.starts_with("/ajax/admin/entity-site-url/")
                || matches!(
                    path.trim_end_matches('/').rsplit('/').next(),
                    Some("list" | "get" | "default")
                )
        };
        let request = self
            .client
            .post(format!("{}{path}", self.root))
            .basic_auth(&credentials.username, Some(&credentials.password));
        let request = if text {
            request
                .header("Content-Type", "text/plain;charset=UTF-8")
                .body(body.to_string())
        } else {
            request.json(&body)
        };
        let value = self.request_json(request, read).await?;
        if value.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(Error::upstream("Админка не подтвердила операцию"));
        }
        Ok(value)
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        let credentials = self.request_credentials().await?;
        self.post_as(path, body, &credentials, false).await
    }

    async fn custom(&self, model: &str, action: &str, params: Value) -> Result<Value> {
        let credentials = self.request_credentials().await?;
        self.post_as(
            "/ajax/admin/custom-request/",
            json!({ "model":model,"action":action,"params":params }),
            &credentials,
            true,
        )
        .await
    }

    pub async fn list(&self, kind: &str) -> Result<Value> {
        validate_entity(kind)?;
        let response = self.post(&entity_path(kind, "list/"), json!({})).await?;
        let list = response
            .get("entities")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::upstream("Админка вернула список в неизвестном формате"))?;
        let filtered: Vec<_> = list
            .iter()
            .filter(|entry| kind != "page" || entry.get("pageTypeId").and_then(id_value) == Some(2))
            .collect();
        Ok(json!(filtered))
    }

    pub async fn get(&self, kind: &str, id: u64, joins: Value) -> Result<Value> {
        validate_entity(kind)?;
        self.post(
            &entity_path(kind, &format!("{id}/get/")),
            json!({"joinEntities":joins}),
        )
        .await
    }

    async fn entity(&self, kind: &str, id: u64) -> Result<Value> {
        let response = self.get(kind, id, json!([])).await?;
        require_entity(&response, id)
    }

    pub async fn program(&self, kind: &str, id: u64) -> Result<Value> {
        self.scenario_program(kind, id, true).await
    }

    pub(crate) async fn scenario_program(&self, kind: &str, id: u64, include_site_url: bool) -> Result<Value> {
        validate_program(kind)?;
        let credentials = self.request_credentials().await?;
        let edit_path = entity_path(kind, &format!("{id}/get/"));
        let (response, site_url) = tokio::join!(
            self.post_as(&edit_path, json!({"joinEntities":[]}), &credentials, false),
            async {
                if include_site_url {
                    self.site_url_as(kind, id, &credentials).await
                } else {
                    Value::Null
                }
            }
        );
        let entity = require_entity(&response?, id)?;
        Ok(json!({"entity":entity,"siteUrl":site_url}))
    }

    /// Ссылка карточки на сайте. `null`, если админка её не отдала (например, карточка не опубликована).
    pub(crate) async fn program_site_url(&self, kind: &str, id: u64) -> Result<Value> {
        validate_program(kind)?;
        let credentials = self.request_credentials().await?;
        Ok(self.site_url_as(kind, id, &credentials).await)
    }

    async fn site_url_as(&self, kind: &str, id: u64, credentials: &Credentials) -> Value {
        let path = format!("/ajax/admin/entity-site-url/{kind}/{id}/");
        self.post_as(&path, json!({}), credentials, false).await.ok()
            .and_then(|mut response| response.get_mut("data").map(Value::take))
            .unwrap_or(Value::Null)
    }

    /// Основные поля всех экскурсий одного типа одним запросом. В ответе нет
    /// развёрнутых `photos`, `routes`, `page` и связей типов — только ID связей.
    pub(crate) async fn excursions_by_type(&self, type_id: u64) -> Result<Vec<Value>> {
        let credentials = self.request_credentials().await?;
        let request = self
            .client
            .post(format!("{}/ajax/admin/get-excursion-by-type/{type_id}/", self.root))
            .basic_auth(&credentials.username, Some(&credentials.password))
            .json(&json!({}));
        let value = self.request_json(request, true).await?;
        if value.get("success").and_then(Value::as_bool) == Some(false) {
            return Err(Error::upstream(format!("Админка не отдала экскурсии типа {type_id}")));
        }
        value
            .get("excursions")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| Error::upstream(format!("Админка вернула экскурсии типа {type_id} в неизвестном формате")))
    }

    pub async fn pages(&self) -> Result<Value> {
        Ok(self.custom("page", "get", Value::Null).await?["data"].clone())
    }

    pub async fn article_fields(&self) -> Result<Value> {
        self.post(
            &entity_path("page", "default/"),
            json!({"joinEntities":{"author":[],"faq":[]}}),
        )
        .await
    }

    pub async fn gallery(&self, page: u32, query: &str) -> Result<Value> {
        let mut params =
            json!({"pagination":{"page":page.clamp(1, 10000),"limit":24},"orderBy":"id"});
        if !query.trim().is_empty() {
            params["where"] = json!({"meta->>'title'":{"ilike":format!("%{}%", query.trim().chars().take(120).collect::<String>())}});
        }
        Ok(self.custom("photo", "get", params).await?["data"].clone())
    }

    pub async fn update_program(
        &self,
        store: &Store,
        kind: &str,
        id: u64,
        update: Update,
    ) -> Result<Value> {
        self.update_program_inner(store, kind, id, update, false).await
    }

    pub(crate) async fn update_program_checked(
        &self, store: &Store, kind: &str, id: u64, update: Update,
    ) -> Result<Value> {
        self.update_program_inner(store, kind, id, update, true).await
    }

    async fn update_program_inner(
        &self, store: &Store, kind: &str, id: u64, update: Update, guard_pending: bool,
    ) -> Result<Value> {
        validate_program(kind)?;
        self.allow("program.update")?;
        if update.changes.contains_key("photosId") {
            self.allow("program.photos")?;
        }
        validate_program_fields(kind, &update.changes)?;
        self.update(store, kind, id, update, guard_pending).await
    }

    pub async fn program_section(&self, kind: &str, parent: u64, id: u64) -> Result<Value> {
        self.require_program_section(kind, parent, id).await?;
        self.read_program_section(kind, id).await
    }

    async fn require_program_section(&self, kind: &str, parent: u64, id: u64) -> Result<()> {
        let relation = match kind {
            "excursion" => "routesId",
            "tour" => "schedulesId",
            _ => return Err(Error::bad("Неизвестный тип программы")),
        };
        let program = self.entity(kind, parent).await?;
        if !program[relation]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|value| id_value(value) == Some(id)))
        {
            return Err(Error::missing("Запись не найдена в этой программе"));
        }
        Ok(())
    }

    pub async fn tour_schedule_details(&self, tour: u64, id: u64) -> Result<Value> {
        self.require_program_section("tour", tour, id).await?;
        self.read_tour_schedule_details(id).await
    }

    async fn read_tour_schedule_details(&self, id: u64) -> Result<Value> {
        let (dates, prices) = tokio::try_join!(
            self.custom("tour", "schedule-dates", json!({"scheduleId":id})),
            self.custom("tour", "schedule-prices", json!({"scheduleId":id})),
        )?;
        if !dates["data"].is_array() || !prices["data"].is_array() {
            return Err(Error::upstream(
                "Админка вернула даты или тарифы в неизвестном формате",
            ));
        }
        Ok(json!({"dates":dates["data"],"prices":prices["data"]}))
    }

    pub(crate) async fn scenario_program_details(
        &self, kind: &str, program: &Value, photos: bool, sections: bool,
    ) -> Result<Map<String, Value>> {
        validate_program(kind)?;
        let mut data = Map::new();
        if photos {
            let embedded: HashMap<_, _> = program["photos"]
                .as_array().into_iter().flatten()
                .filter_map(|photo| Some((relation_id(photo)?, photo)))
                .collect();
            let entries: Vec<_> = program_relations(program, "photosId", "photos")?.into_iter()
                .map(|(id, link)| (id, link.get("isShowOnPage").cloned(),
                    embedded.get(&id).filter(|photo| photo["meta"].is_object()).map(|photo| (*photo).clone())))
                .collect();
            let rows: Vec<Value> = stream::iter(entries).map(|(id, show, embedded)| {
                async move {
                    let mut photo = match embedded {
                        Some(photo) => photo,
                        None => self.photo(id).await.map_err(|error| {
                            Error::upstream(format!("Не удалось прочитать фото №{id}. {}", error.1))
                        })?,
                    };
                    if let Some(show) = show {
                        photo["isShowOnPage"] = show;
                    }
                    Ok::<_, Error>(photo)
                }
            }).buffered(4).try_collect().await?;
            data.insert("photos".into(), json!(rows));
        }
        if sections {
            let (ids_key, key) = if kind == "tour" { ("schedulesId", "schedules") } else { ("routesId", "routes") };
            let ids: Vec<_> = program_relations(program, ids_key, key)?.into_iter().map(|(id, _)| id).collect();
            let rows: Vec<Value> = stream::iter(ids)
                .map(|id| async move {
                    let mut row = self.read_program_section(kind, id).await?;
                    if kind == "tour" {
                        let details = self.read_tour_schedule_details(id).await?;
                        row["dates"] = details["dates"].clone();
                        row["prices"] = details["prices"].clone();
                    }
                    Ok::<_, Error>(row)
                }).buffered(2).try_collect().await?;
            data.insert("routes".into(), json!([]));
            data.insert("schedules".into(), json!([]));
            data.insert(key.into(), json!(rows));
        }
        Ok(data)
    }

    async fn read_program_section(&self, kind: &str, id: u64) -> Result<Value> {
        let response = if kind == "excursion" {
            self.post(
                &entity_path("excursion-route", &format!("{id}/get/")),
                json!({"joinEntities":[]}),
            )
            .await?
        } else {
            let response = self
                .custom("tour", "get-schedule", json!({"id":id}))
                .await?;
            json!({"entity":response["data"]})
        };
        require_entity(&response, id)
    }

    pub async fn update_program_section(
        &self,
        store: &Store,
        kind: &str,
        parent: u64,
        id: u64,
        mut update: Update,
    ) -> Result<Value> {
        self.allow("program.update")?;
        validate_program_section(kind, &update.changes)?;
        if kind == "excursion" {
            crate::program_reply::normalize_duration(&mut update.changes);
        }
        let _guard = self.mutation.lock().await;
        let fresh = self.program_section(kind, parent, id).await?;
        let mut payload = overlay(&fresh, &update)?;
        if kind == "tour" {
            payload["tourId"] = json!(parent);
        }
        let section = if kind == "excursion" {
            "excursion-route"
        } else {
            "tour-schedule"
        };
        let target = format!("{kind}/{parent}/{section}/{id}");
        let audit = store.start_write(&target, &fresh, &payload, false)?;
        let result = async {
            if kind == "excursion" {
                self.post(&entity_path(section, "update/"), payload).await?;
            } else {
                self.custom(
                    "tour",
                    "schedule-update",
                    json!({"tourId":parent,"entity":payload}),
                )
                .await?;
            }
            let readback = self.read_program_section(kind, id).await?;
            verify_changes(&readback, update.changes)?;
            Ok(readback)
        }
        .await;
        record_result(store, &audit, &result)?;
        result
    }

    async fn update(&self, store: &Store, kind: &str, id: u64, mut update: Update, guard_pending: bool) -> Result<Value> {
        if update.changes.is_empty() {
            return Err(Error::bad("Нет изменений для сохранения"));
        }
        let _guard = self.mutation.lock().await;
        let fresh = self.entity(kind, id).await?;
        let mut payload = overlay(&fresh, &update)?;
        if kind == "excursion"
            && (update.changes.contains_key("shortDescription") || update.changes.contains_key("productCard"))
        {
            let description = json!(payload["shortDescription"].as_str().unwrap_or_default());
            payload["productCard"] = description.clone();
            update.changes.insert("productCard".into(), description);
        }
        let target = format!("{kind}/{id}");
        if guard_pending {
            store.ensure_write_resolved(&target)?;
        }
        let audit = store.start_write(&target, &fresh, &payload, false)?;
        let result = async {
            self.post(&entity_path(kind, "update/"), payload).await?;
            let readback = self.entity(kind, id).await?;
            verify_changes(&readback, update.changes)?;
            Ok(readback)
        }
        .await;
        record_result(store, &audit, &result)?;
        result
    }

    pub async fn refresh_program_page(
        &self,
        store: &Store,
        kind: &str,
        id: u64,
        confirm: Confirm,
    ) -> Result<()> {
        validate_program(kind)?;
        self.allow("program.refresh_page")?;
        if confirm.confirm != format!("{kind}/{id}") {
            return Err(Error::bad("Подтвердите точную карточку"));
        }
        let _guard = self.mutation.lock().await;
        let entity = self.entity(kind, id).await?;
        let audit = store.start_write(
            &format!("refresh-page/{kind}/{id}"),
            &entity,
            &Value::Null,
            false,
        )?;
        let result = self
            .custom("entity", "update", json!({"entityType":kind,"entityId":id}))
            .await
            .map(|_| json!({"id":id}));
        record_result(store, &audit, &result)?;
        result.map(|_| ())
    }

    pub async fn create_program(&self, store: &Store, draft: Draft) -> Result<Value> {
        let fields = draft
            .body
            .get("fields")
            .and_then(Value::as_object)
            .ok_or_else(|| Error::bad("Заполните поля программы"))?;
        self.create_program_fields(store, &draft.kind, &draft.id, &draft.title, fields)
            .await
    }

    pub async fn create_program_fields(
        &self,
        store: &Store,
        kind: &str,
        request_id: &str,
        title: &str,
        fields: &Map<String, Value>,
    ) -> Result<Value> {
        validate_program(kind)?;
        self.allow("program.create")?;
        let mut fields = fields.clone();
        let faqs = if kind == "excursion" { fields.remove("faqsId") } else { None };
        if faqs.as_ref().is_some_and(|value| {
            !value.as_array().is_some_and(|rows| rows.len() <= 5 && rows.iter().all(|row| row.as_u64().is_some_and(|id| id > 0)))
        }) {
            return Err(Error::bad("Выберите до пяти вопросов из справочника"));
        }
        validate_program_fields(kind, &fields)?;
        if title.trim().is_empty() || title.chars().count() > 240 {
            return Err(Error::bad("Укажите название программы"));
        }
        let _guard = self.mutation.lock().await;
        let joins = if kind == "excursion" {
            json!({"scheduleTypeExcursion":[],"excursionType":[],"faq":[],"service":[],"paymentType":[],"condition":[]})
        } else {
            json!([])
        };
        let defaults = self
            .post(&entity_path(kind, "default/"), json!({"joinEntities":joins}))
            .await?;
        let mut entity = defaults["entity"]
            .as_object()
            .cloned()
            .ok_or_else(|| Error::upstream("Админка не вернула начальные поля программы"))?;
        entity.extend(fields);
        entity.insert("name".into(), json!(title));
        entity.insert("isActive".into(), json!(false));
        if kind == "excursion" {
            let description = json!(entity.get("shortDescription").and_then(Value::as_str).unwrap_or_default());
            entity.insert("productCard".into(), description);
        }
        if entity
            .get("pageId")
            .and_then(id_value)
            .is_none_or(|v| v == 0)
            || (kind == "excursion"
                && entity
                    .get("excursionTypeId")
                    .and_then(id_value)
                    .is_none_or(|v| v == 0))
        {
            return Err(Error::bad("Выберите страницу категории и тип экскурсии"));
        }
        if kind == "excursion" {
            let schedule = defaults["joinEntities"]["scheduleTypeExcursion"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|entry| entry["isActive"] != false)
                .find(|entry| {
                    entry["name"]
                        .as_str()
                        .is_some_and(|name| name.trim().to_lowercase() == "по расписанию")
                })
                .and_then(|entry| id_value(&entry["id"]))
                .filter(|id| *id > 0)
                .ok_or_else(|| Error::upstream("В справочнике админки нет типа «По расписанию»"))?;
            entity.insert("scheduleTypeExcursionId".into(), json!(schedule));
            let tags = self.grouped_tags().await?;
            fill_excursion_options(&mut entity, &defaults["joinEntities"], &tags, faqs.as_ref())?;
        }
        self.create_and_verify(store, kind, request_id, Value::Object(entity))
            .await
    }

    pub async fn assistant_catalog(&self, kind: &str) -> Result<Value> {
        validate_program(kind)?;
        let joins = if kind == "excursion" {
            json!({"excursionType":[],"faq":[]})
        } else {
            json!([])
        };
        let defaults = self
            .post(
                &entity_path(kind, "default/"),
                json!({"joinEntities":joins}),
            )
            .await?;
        let pages = self.pages().await.unwrap_or(Value::Null);
        let mut catalog =
            json!({"pages":pages,"excursionTypes":defaults["joinEntities"]["excursionType"],"defaults":{
                "pageId":defaults["entity"]["pageId"], "excursionTypeId":defaults["entity"]["excursionTypeId"]
            }});
        if kind == "excursion" {
            catalog["faqs"] = json!(active_options(&defaults["joinEntities"]["faq"]).map(|(id, row)| {
                json!({"id":id,"name":row["name"],"description":crate::materials::plain_text(row["description"].as_str().unwrap_or_default())})
            }).collect::<Vec<_>>());
        }
        if let Ok(groups) = self.grouped_tags().await {
            catalog["tags"] = json!(groups.as_array().into_iter().flatten()
                .filter(|group| group["category"]["isActive"] != false)
                .map(|group| json!({
                    "category":group["category"]["name"],
                    "items":active_options(&group["items"])
                        .map(|(id, row)| json!({"id":id,"name":row["name"]}))
                        .collect::<Vec<_>>(),
                })).collect::<Vec<_>>());
        }
        Ok(catalog)
    }

    async fn grouped_tags(&self) -> Result<Value> {
        let credentials = self.request_credentials().await?;
        let request = self.client
            .get(format!("{}/ajax/admin/joined-entity/tags-grouped/", self.root))
            .basic_auth(&credentials.username, Some(&credentials.password));
        let value = self.request_json(request, true).await?;
        if value["success"] != true || !value["data"]["tags"].is_array() {
            return Err(Error::upstream("Админка не вернула справочник тегов"));
        }
        Ok(value["data"]["tags"].clone())
    }

    pub async fn create_excursion_route(
        &self,
        store: &Store,
        parent: u64,
        request_id: &str,
        mut changes: Map<String, Value>,
    ) -> Result<Value> {
        self.allow("program.update")?;
        validate_program_section("excursion", &changes)?;
        crate::program_reply::normalize_duration(&mut changes);
        changes.insert("isActive".into(), json!(true));
        let _guard = self.mutation.lock().await;
        let _ = self.entity("excursion", parent).await?;
        let defaults = self
            .post(
                &entity_path("excursion-route", "default/"),
                json!({"joinEntities":[]}),
            )
            .await?;
        let mut entity = defaults["entity"]
            .as_object()
            .cloned()
            .ok_or_else(|| Error::upstream("Админка не вернула поля нового маршрута"))?;
        entity.remove("id");
        entity.extend(changes.clone());
        let payload = Value::Object(entity);
        let audit = store.start_write(
            &format!("create/excursion-route/{parent}/{request_id}"),
            &Value::Null,
            &payload,
            true,
        )?;
        let result = async {
            let response = self
                .post(
                    &entity_path(
                        "excursion-route",
                        &format!("base-entity-key/excursion/base-entity-id/{parent}/create/"),
                    ),
                    payload,
                )
                .await?;
            let id = response
                .get("id")
                .and_then(id_value)
                .filter(|id| *id > 0)
                .ok_or_else(|| Error::upstream("Админка не вернула номер маршрута"))?;
            store.record_write(&audit, "sending", &json!({"id":id}))?;
            let readback = self.program_section("excursion", parent, id).await?;
            let checked = changes
                .into_iter()
                .filter(|(key, _)| matches!(key.as_str(), "isActive" | "duration"))
                .collect();
            verify_changes(&readback, checked)?;
            Ok(readback)
        }
        .await;
        record_result(store, &audit, &result)?;
        result
    }

    pub async fn delete_program(
        &self,
        store: &Store,
        kind: &str,
        id: u64,
        confirm: Confirm,
    ) -> Result<()> {
        self.delete_program_checked(store, kind, id, confirm, None).await
    }

    pub(crate) async fn delete_program_checked(
        &self,
        store: &Store,
        kind: &str,
        id: u64,
        confirm: Confirm,
        expected: Option<&Map<String, Value>>,
    ) -> Result<()> {
        validate_program(kind)?;
        self.allow("program.delete")?;
        if confirm.confirm != format!("{kind}/{id}") {
            return Err(Error::bad("Подтвердите точную карточку"));
        }
        let _guard = self.mutation.lock().await;
        let fresh = self.entity(kind, id).await?;
        if expected.is_some_and(|base| fresh.as_object() != Some(base)) {
            return Err(Error::conflict("Карточка изменилась после подготовки удаления"));
        }
        let audit =
            store.start_write(&format!("delete/{kind}/{id}"), &fresh, &Value::Null, true)?;
        let result = async {
            self.post(&entity_path(kind, &format!("{id}/delete/")), json!({}))
                .await?;
            let remaining = self.list(kind).await?;
            if remaining
                .as_array()
                .is_some_and(|items| items.iter().any(|item| id_value(&item["id"]) == Some(id)))
            {
                return Err(Error::conflict(
                    "Карточка всё ещё присутствует в списке админки",
                ));
            }
            Ok(json!({"deleted":true,"id":id}))
        }
        .await;
        record_result(store, &audit, &result)?;
        result.map(|_| ())
    }

    pub async fn create_article(&self, store: &Store, draft: Draft) -> Result<Value> {
        self.allow("article.create")?;
        if draft.kind != "article" {
            return Err(Error::bad("Выберите черновик статьи для сайта"));
        }
        let _guard = self.mutation.lock().await;
        let defaults = self
            .post(&entity_path("page", "default/"), json!({"joinEntities":[]}))
            .await?;
        let payload = article_payload(defaults["entity"].clone(), &draft)?;
        self.create_and_verify(store, "page", &draft.id, payload)
            .await
    }

    async fn create_and_verify(
        &self,
        store: &Store,
        kind: &str,
        draft_id: &str,
        payload: Value,
    ) -> Result<Value> {
        let audit = store.start_write(
            &format!("create/{kind}/{draft_id}"),
            &Value::Null,
            &payload,
            true,
        )?;
        let result = async {
            let response = self
                .post(&entity_path(kind, "create/"), payload.clone())
                .await?;
            let id = response
                .get("id")
                .and_then(id_value)
                .filter(|id| *id > 0)
                .ok_or_else(|| {
                    Error::upstream("Админка не вернула ID. Проверьте исходную попытку перед повтором")
                })?;
            store.record_write(&audit, "sending", &json!({"id":id}))?;
            let entity = self.entity(kind, id).await?;
            if entity.get("isActive") != Some(&json!(false))
                || (kind == "page" && entity["pageTypeId"] != 2)
            {
                return Err(Error::conflict(format!(
                    "Админка не подтвердила статус черновика #{id}"
                )));
            }
            let fields: &[&str] = if kind == "page" {
                &[
                    "name",
                    "contentTop",
                    "anons",
                    "parentPageId",
                    "alternativeUrl",
                    "authorId",
                    "photoId",
                    "faqsId",
                    "date",
                ]
            } else {
                &[
                    "name",
                    "pageId",
                    "excursionTypeId",
                    "description",
                    "shortDescription",
                    "priceFrom",
                    "programByDays",
                ]
            };
            let mut different: Vec<_> = fields
                .iter()
                .filter(|key| {
                    let key = **key;
                    payload
                        .get(key)
                        .is_some_and(|value| !value.is_null() && entity.get(key) != Some(value))
                })
                .copied()
                .collect();
            if kind == "excursion"
                && id_value(&payload["scheduleTypeExcursionId"])
                    != id_value(&entity["scheduleTypeExcursionId"])
            {
                different.push("Тип расписания");
            }
            if kind == "excursion" {
                if payload["productCard"].as_str().unwrap_or_default()
                    != entity["productCard"].as_str().unwrap_or_default()
                {
                    different.push("Карточка продукта");
                }
                for field in ["faqsId", "servicesId", "tagsId", "paymentTypesId", "conditionsId"] {
                    if option_ids(&payload[field]) != option_ids(&entity[field]) {
                        different.push(field);
                    }
                }
            }
            if kind == "page" {
                for field in ["title", "h1", "description", "keywords", "meta"] {
                    if payload["seo"].get(field).is_some_and(|value| {
                        !value.is_null() && entity["seo"].get(field) != Some(value)
                    }) {
                        different.push(field);
                    }
                }
            }
            if !different.is_empty() {
                return Err(Error::conflict(format!(
                    "Черновик #{id} создан. Требуется сверка полей: {}",
                    different.join(", ")
                )));
            }
            Ok(json!({"id":id,"entity":entity}))
        }
        .await;
        record_result(store, &audit, &result)?;
        result
    }

    pub async fn photo(&self, id: u64) -> Result<Value> {
        self.entity("photo", id).await
    }

    pub(crate) fn photo_link(&self, path: &str) -> Option<reqwest::Url> {
        let root = reqwest::Url::parse(&self.root).ok()?;
        let url = root.join(path.trim()).ok()?;
        (url.origin() == root.origin() && url.username().is_empty() && url.password().is_none()
            && url.path() != "/" && !path.trim().is_empty()).then_some(url)
    }

    pub async fn import_photo(&self, store: &Store, url: &str, thumbnail: Option<&str>, title: &str) -> Result<Value> {
        let bytes = crate::photos::download_for_cms(url, thumbnail, false).await?;
        self.upload_program_photo(store, title, bytes).await
    }

    pub(crate) async fn upload_program_photo(&self, store: &Store, title: &str, bytes: Vec<u8>) -> Result<Value> {
        let filename = crate::photos::editorial_filename(title);
        self.upload_photo(store, "photos", &filename, bytes).await
    }

    pub async fn update_photo(&self, store: &Store, id: u64, update: Update) -> Result<Value> {
        self.allow("photo.update")?;
        if update.changes.is_empty()
            || update
                .changes
                .iter()
                .any(|(key, value)| match key.as_str() {
                    "isActive" => !value.is_boolean(),
                    "meta" => {
                        !value.is_object()
                            || value.as_object().unwrap().iter().any(|(key, value)| {
                                !["alt", "title", "source", "sourcePublic", "uploader"]
                                    .contains(&key.as_str())
                                    || !value.is_string()
                            })
                    }
                    _ => true,
                })
        {
            return Err(Error::bad("Неверные метаданные фотографии"));
        }
        self.update(store, "photo", id, update, false).await
    }

    pub async fn upload_photo(
        &self,
        store: &Store,
        section: &str,
        filename: &str,
        data: Vec<u8>,
    ) -> Result<Value> {
        self.upload_photo_inner(store, section, filename, data, None).await
    }

    pub(crate) async fn upload_submission_photo(
        &self, store: &Store, title: &str, data: Vec<u8>, key: uuid::Uuid,
    ) -> Result<Value> {
        self.upload_photo_inner(store, "photos", &crate::photos::editorial_filename(title), data, Some(key)).await
    }

    pub(crate) async fn resume_photo_upload(&self, store: &Store, key: uuid::Uuid) -> Result<Option<Value>> {
        let audit = store.connection()?.query_row(
            "SELECT id, json_extract(expected_json,'$.src'), CAST(json_extract(result_json,'$.id') AS INTEGER)
             FROM writes WHERE json_extract(expected_json,'$.uploadKey')=?1 ORDER BY at DESC LIMIT 1",
            [key.to_string()], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<u64>>(2)?)),
        ).optional()?;
        let Some((audit, src, id)) = audit else { return Ok(None) };
        let photo = if let Some(id) = id.filter(|id| *id > 0) {
            self.photo(id).await?
        } else {
            let data = self.custom("photo", "get", json!({
                "pagination":{"page":1,"limit":24}, "where":{"src":{"ilike":src}}
            })).await?;
            let mut matching = data["data"]["items"].as_array().into_iter().flatten()
                .filter(|photo| photo["src"].as_str() == Some(&src));
            let id = matching.next().and_then(|photo| id_value(&photo["id"]))
                .filter(|_| matching.next().is_none())
                .ok_or_else(|| Error::conflict("Не удалось сверить запись загруженного фото в админке"))?;
            self.photo(id).await?
        };
        store.record_write(&audit, "verified", &json!({"id":photo["id"]}))?;
        Ok(Some(photo))
    }

    async fn upload_photo_inner(
        &self, store: &Store, section: &str, filename: &str, data: Vec<u8>, upload_key: Option<uuid::Uuid>,
    ) -> Result<Value> {
        self.allow("photo.upload")?;
        if !["photo", "photos"].contains(&section) {
            return Err(Error::bad("Неизвестный раздел загрузки"));
        }
        let file_type = self
            .upload_type
            .as_ref()
            .ok_or_else(|| Error::blocked("Укажите проверенный сегмент загрузки админки"))?;
        let (ext, mime) = image_type(&data)?;
        let name = Path::new(filename)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("photo")
            .chars()
            .filter(|c| c.is_alphanumeric() || ['-', '_', ' '].contains(c))
            .take(100)
            .collect::<String>();
        let part = reqwest::multipart::Part::bytes(data)
            .file_name(format!("{name}.{ext}"))
            .mime_str(mime)
            .map_err(Error::internal)?;
        let _guard = self.mutation.lock().await;
        let credentials = self.request_credentials().await?;
        let request = self
            .client
            .post(format!(
                "{}/ajax/admin/upload/{file_type}/{section}/",
                self.root
            ))
            .basic_auth(credentials.username, Some(credentials.password))
            .multipart(reqwest::multipart::Form::new().part("file", part));
        let value = self.request_json(request, false).await?;
        let url = value
            .get(0)
            .filter(|entry| entry["success"] == true)
            .and_then(|entry| entry["url"].as_str())
            .filter(|url| !url.is_empty() && url.len() <= 2000)
            .ok_or_else(|| Error::upstream("Админка не вернула адрес загруженного файла"))?;
        let audit = store.start_write(
            &format!("photo/{url}"),
            &Value::Null,
            &json!({"src":url,"uploadKey":upload_key}),
            true,
        )?;
        let result = async {
            let response = self
                .post(&entity_path("photo", "create/"), json!({"src":url}))
                .await?;
            let id = response
                .get("id")
                .and_then(id_value)
                .ok_or_else(|| Error::upstream("Админка не вернула ID фото"))?;
            store.record_write(&audit, "sending", &json!({"id":id}))?;
            self.entity("photo", id).await
        }
        .await;
        if let Err(error) = result {
            store.record_write(&audit, "uncertain", &json!({"url":url,"error":error.1}))?;
            return Err(Error::upstream(
                "Файл загружен. Ссылка и статус записи доступны в журнале админки",
            ));
        }
        record_result(store, &audit, &result)?;
        result
    }
}

fn active_options(rows: &Value) -> impl Iterator<Item = (u64, &Value)> {
    rows.as_array().into_iter().flatten().filter_map(|row| {
        let id = id_value(&row["id"]).filter(|id| *id > 0)?;
        (row["isActive"] != false).then_some((id, row))
    })
}

fn option_ids(value: &Value) -> BTreeSet<u64> {
    value.as_array().into_iter().flatten().filter_map(id_value).collect()
}

fn option_name(row: &Value) -> String {
    let name = row["name"].as_str().unwrap_or_default().to_lowercase().replace('ё', "е");
    name.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ")
}

fn fill_excursion_options(
    entity: &mut Map<String, Value>,
    catalog: &Value,
    tag_groups: &Value,
    faqs: Option<&Value>,
) -> Result<()> {
    let selected_faqs = faqs.map(option_ids);
    let mut faq_ids = Vec::new();
    for (id, row) in active_options(&catalog["faq"]) {
        let selected = selected_faqs.as_ref().map_or(row["isDefault"] == true, |ids| ids.contains(&id));
        if selected && !faq_ids.contains(&id) {
            faq_ids.push(id);
        }
    }
    faq_ids.truncate(5);

    let service = active_options(&catalog["service"])
        .find(|(_, row)| option_name(row) == "экскурсионное обслуживание")
        .ok_or_else(|| Error::upstream("В справочнике нет услуги «Экскурсионное обслуживание»"))?.0;
    let payment: BTreeSet<_> = active_options(&catalog["paymentType"]).map(|(id, _)| id).collect();
    if payment.is_empty() {
        return Err(Error::upstream("В справочнике нет доступных способов оплаты"));
    }
    let mut conditions = BTreeSet::new();
    let mut advance = false;
    let mut online_or_office = false;
    for (id, row) in active_options(&catalog["condition"]) {
        let name = option_name(row);
        let tickets = name.contains("билет")
            && (name.contains("заранее") || name.contains("предварительн") || name.contains("заблаговремен"));
        let pay = (name.contains("опла") || tickets) && name.contains("офис")
            && (name.contains("онлайн") || name.contains("на сайте"));
        if tickets || pay {
            conditions.insert(id);
            advance |= tickets;
            online_or_office |= pay;
        }
    }
    if !advance || !online_or_office {
        return Err(Error::upstream("В справочнике нет условий предварительного выкупа и оплаты онлайн или в офисе"));
    }

    let selected_tags = entity.get("tagsId").map(option_ids).unwrap_or_default();
    let type_id = entity.get("excursionTypeId").and_then(id_value);
    let type_name = active_options(&catalog["excursionType"])
        .find(|(id, _)| Some(*id) == type_id)
        .map(|(_, row)| option_name(row)).unwrap_or_default();
    let plural_type = type_name.strip_suffix("ая").map(|stem| format!("{stem}ые экскурсии"));
    let title = entity.get("name").and_then(Value::as_str).unwrap_or_default().to_lowercase();
    let formats = ["автобусн", "пешеходн", "теплоходн"];
    let mut tags = BTreeSet::new();
    for group in tag_groups.as_array().into_iter().flatten().filter(|group| group["category"]["isActive"] != false) {
        for (id, row) in active_options(&group["items"]) {
            let name = option_name(row);
            let typed = (!type_name.is_empty() && name == type_name)
                || plural_type.as_ref() == Some(&name)
                || formats.iter().any(|stem| title.contains(stem) && name.starts_with(stem) && name.contains("экскурси"));
            if selected_tags.contains(&id) || typed {
                tags.insert(id);
            }
        }
    }
    entity.insert("faqsId".into(), json!(faq_ids));
    entity.insert("servicesId".into(), json!([service]));
    entity.insert("tagsId".into(), json!(tags));
    entity.insert("paymentTypesId".into(), json!(payment));
    entity.insert("conditionsId".into(), json!(conditions));
    Ok(())
}

fn overlay(fresh: &Value, update: &Update) -> Result<Value> {
    let mut payload = fresh
        .as_object()
        .cloned()
        .ok_or_else(|| Error::upstream("Неизвестный формат карточки админки"))?;
    for (key, value) in &update.changes {
        let current = fresh.get(key).unwrap_or(&Value::Null);
        if update.base.get(key).unwrap_or(&Value::Null) != current && current != value {
            return Err(Error::conflict(format!(
                "Поле {key} изменилось на сайте. Перечитайте карточку админки"
            )));
        }
        if key == "meta"
            && let Some(changes) = value.as_object()
        {
            let mut merged = current.as_object().cloned().unwrap_or_default();
            merged.extend(changes.clone());
            payload.insert(key.clone(), Value::Object(merged));
        } else {
            payload.insert(key.clone(), value.clone());
        }
    }
    Ok(Value::Object(payload))
}

fn verify_changes(readback: &Value, changes: Map<String, Value>) -> Result<()> {
    for (field, value) in changes {
        if field == "meta"
            && let Some(expected) = value.as_object()
        {
            for (key, value) in expected {
                let actual = readback["meta"].get(key).and_then(Value::as_str);
                let matches = match (value.as_str(), actual) {
                    (Some(expected), Some(actual)) => expected.trim() == actual.trim(),
                    (Some(expected), None) => {
                        expected.trim().is_empty()
                            && readback["meta"].get(key).is_none_or(Value::is_null)
                    }
                    _ => false,
                };
                if !matches {
                    return Err(Error::conflict(format!(
                        "Админка вернула другое значение метаданных фото ({key}). Сверьте галерею"
                    )));
                }
            }
            continue;
        }
        if readback.get(&field) != Some(&value) {
            return Err(Error::conflict(format!(
                "Админка вернула другое значение поля {field}. Сверьте карточку"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_program_section(kind: &str, changes: &Map<String, Value>) -> Result<()> {
    validate_program(kind)?;
    if changes.is_empty() {
        return Err(Error::bad("Нет изменений для сохранения"));
    }
    for (key, value) in changes {
        let valid = match key.as_str() {
            "name" => value.as_str().is_some_and(|name| {
                name.chars().count() <= 240 && (kind == "excursion" || !name.trim().is_empty())
            }),
            "sort" => value
                .as_i64()
                .is_some_and(|sort| i32::try_from(sort).is_ok()),
            "isActive" => value.is_boolean(),
            "duration" | "description" | "extraPay" => kind == "excursion" && value.is_string(),
            "addressStartId" | "addressEndId" | "guideId" => {
                kind == "excursion" && (value.is_null() || value.as_u64().is_some_and(|id| id > 0))
            }
            _ => false,
        };
        if !valid {
            return Err(Error::bad(format!("Проверьте значение поля {key}")));
        }
    }
    Ok(())
}

fn validate_entity(kind: &str) -> Result<()> {
    match kind {
        "excursion" | "tour" | "page" | "photo" => Ok(()),
        _ => Err(Error::bad("Неизвестный раздел админки")),
    }
}

pub fn validate_program(kind: &str) -> Result<()> {
    match kind {
        "excursion" | "tour" => Ok(()),
        _ => Err(Error::bad("Неизвестный тип программы")),
    }
}

pub(crate) fn validate_program_fields(kind: &str, fields: &Map<String, Value>) -> Result<()> {
    for (key, value) in fields {
        if !PROGRAM_FIELDS.contains(&key.as_str()) {
            return Err(Error::bad(format!(
                "Поле {key} недоступно для редактирования"
            )));
        }
        let valid = match key.as_str() {
            "name" => value
                .as_str()
                .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 240),
            "duration" => kind == "tour" && value.is_string(),
            "programByDays" => {
                kind == "tour"
                    && value
                        .as_array()
                        .is_some_and(|v| v.iter().all(Value::is_string))
            }
            "pageId" | "excursionTypeId" => id_value(value).is_some_and(|id| id > 0),
            "priceFrom" => value.is_null() || value.as_u64().is_some(),
            "age" | "pagesAdditionalId" | "tagsId" => value
                .as_array()
                .is_some_and(|v| v.iter().all(|item| id_value(item).is_some())),
            "seo" => value.is_object(),
            "isArchive" | "isActive" => value.is_boolean(),
            "photosId" => value.as_array().is_some_and(|photos| {
                let mut seen = BTreeSet::new();
                photos.iter().all(|photo| {
                    photo["id"]
                        .as_u64()
                        .is_some_and(|id| id > 0 && seen.insert(id))
                        && photo["isShowOnPage"].is_boolean()
                })
            }),
            _ => value.is_string(),
        };
        if !valid {
            return Err(Error::bad(format!("Проверьте значение поля {key}")));
        }
    }
    Ok(())
}

fn article_payload(mut defaults: Value, draft: &Draft) -> Result<Value> {
    let entity = defaults
        .as_object_mut()
        .ok_or_else(|| Error::upstream("Админка не вернула начальные поля статьи"))?;
    let article = &draft.body;
    let html = article["content"].as_str().unwrap_or_default();
    let html = crate::materials::sanitize_html(html);
    if html
        .split(" src=\"")
        .skip(1)
        .filter_map(|part| part.split_once('"'))
        .any(|(src, _)| {
            src.starts_with("/media/")
                || reqwest::Url::parse(src).is_ok_and(|url| {
                    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
                        && url.path().starts_with("/media/")
                })
        })
    {
        return Err(Error::bad(
            "Замените в HTML адреса локальных файлов на адреса фото для сайта",
        ));
    }
    if crate::materials::plain_text(&html).trim().is_empty() {
        return Err(Error::bad("Добавьте текст статьи"));
    }
    let parent = article
        .get("parentPageId")
        .and_then(id_value)
        .filter(|id| *id > 0)
        .ok_or_else(|| Error::bad("Выберите раздел статьи в админке"))?;
    entity.insert("name".into(), json!(draft.title));
    entity.insert("contentTop".into(), json!(html));
    entity.insert("pageTypeId".into(), json!(2));
    entity.insert("isActive".into(), json!(false));
    entity.insert("parentPageId".into(), json!(parent));
    for key in ["authorId", "photoId"] {
        entity.insert(
            key.into(),
            article
                .get(key)
                .and_then(id_value)
                .filter(|id| *id > 0)
                .map_or(Value::Null, |id| json!(id)),
        );
    }
    for key in ["anons", "date"] {
        if let Some(value) = article
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            entity.insert(key.into(), json!(value));
        }
    }
    let faqs: BTreeSet<_> = article["faqsId"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(id_value)
        .filter(|id| *id > 0)
        .collect();
    entity.insert("faqsId".into(), json!(faqs));
    if let Some(slug) = article["slug"]
        .as_str()
        .map(str::trim)
        .filter(|slug| !slug.is_empty())
    {
        let slug = slug.trim_matches('/');
        if slug.is_empty()
            || !slug
                .chars()
                .all(|c| c.is_alphanumeric() || ['-', '_', '/'].contains(&c))
            || slug.contains("//")
            || slug.chars().count() > 180
        {
            return Err(Error::bad("Укажите корректный ЧПУ"));
        }
        entity.insert("alternativeUrl".into(), json!(format!("/{slug}/")));
    }
    let mut seo = entity
        .get("seo")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for key in ["title", "h1", "description", "keywords"] {
        if let Some(value) = article["seo"].get(key).and_then(Value::as_str) {
            seo.insert(key.into(), json!(value.trim()));
        }
    }
    entity.insert("seo".into(), Value::Object(seo));
    Ok(defaults)
}

fn record_result(store: &Store, audit: &str, result: &Result<Value>) -> Result<()> {
    match result {
        Ok(value) => store.record_write(audit, "verified", &json!({"id":value["id"]})),
        Err(error) => store.record_write(audit, "uncertain", &json!({"error":error.1})),
    }
}

fn entity_path(kind: &str, suffix: &str) -> String {
    format!("/ajax/admin-old/entity/{kind}/{suffix}")
}

fn require_entity(response: &Value, id: u64) -> Result<Value> {
    response
        .get("entity")
        .filter(|v| v.get("id").and_then(id_value) == Some(id))
        .cloned()
        .ok_or_else(|| Error::missing("Карточка с этим ID не найдена в ответе админки"))
}

pub(crate) fn id_value(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

fn relation_id(value: &Value) -> Option<u64> {
    id_value(value).or_else(|| value.get("id").and_then(id_value)).filter(|&id| id > 0)
}

fn program_relations<'a>(program: &'a Value, ids: &str, rows: &str) -> Result<Vec<(u64, &'a Value)>> {
    let entries = if program[ids].is_null() { &program[rows] } else { &program[ids] };
    if entries.is_null() {
        return Ok(vec![]);
    }
    let invalid = || Error::upstream(format!("Админка вернула неверный список {ids}"));
    entries.as_array().ok_or_else(invalid)?.iter()
        .map(|entry| relation_id(entry).map(|id| (id, entry)).ok_or_else(invalid))
        .collect()
}

fn transport_error(error: reqwest::Error) -> Error {
    if error.is_timeout() {
        return Error::upstream(
            "Админка не ответила вовремя. При записи сверьте результат перед повтором",
        );
    }
    Error::upstream("Не удалось установить соединение с админкой")
}

async fn decode_response(mut response: Response) -> Result<Value> {
    match response.status().as_u16() {
        200..=299 => {}
        401 | 403 => {
            return Err(Error(
                StatusCode::UNAUTHORIZED,
                "Админка отклонила учётные данные или доступ к операции".into(),
            ));
        }
        404 => return Err(Error::missing("Запись или маршрут не найдены в админке")),
        status => return Err(Error::upstream(format!("Админка вернула HTTP {status}"))),
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if bytes.len() + chunk.len() > RESPONSE_LIMIT {
            return Err(Error::upstream(
                "Ответ админки превысил размер, допустимый для этой операции",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| Error::upstream("Админка вернула ответ в неизвестном формате"))
}

pub(crate) fn read_runtime_secret(name: &str) -> Result<Option<String>> {
    if let Ok(path) = std::env::var(format!("{name}_FILE")) {
        let content = std::fs::read_to_string(path)
            .map_err(|_| Error::bad(format!("Не удалось прочитать секрет {name}")))?;
        return Ok(Some(content.trim_end_matches(['\r', '\n']).into()));
    }
    Ok(std::env::var(name).ok().filter(|v| !v.is_empty()))
}

pub fn image_type(data: &[u8]) -> Result<(&'static str, &'static str)> {
    if data.len() > 2 * 1024 * 1024 {
        return Err(Error::bad("Файл больше 2 МБ"));
    }
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return Ok(("jpg", "image/jpeg"));
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok(("png", "image/png"));
    }
    Err(Error::bad("Загрузите изображение JPEG или PNG"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        body::Bytes,
        extract::State,
        http::{HeaderMap, Uri},
        routing::post,
    };
    use std::sync::Arc;

    #[test]
    fn full_update_preserves_unrelated_fields_and_detects_conflict() {
        let fresh =
            json!({"id":2748,"name":"Изменено на сайте","comment":"старый","isActive":true});
        let mut update: Update = serde_json::from_value(json!({
            "base":{"comment":"старый"},"changes":{"comment":"новый"}
        }))
        .unwrap();
        assert_eq!(
            overlay(&fresh, &update).unwrap(),
            json!({"id":2748,"name":"Изменено на сайте","comment":"новый","isActive":true})
        );
        update.base.insert("comment".into(), Value::Null);
        assert_eq!(
            overlay(&fresh, &update).unwrap_err().0,
            StatusCode::CONFLICT
        );
    }

    #[test]
    fn article_overrides_active_defaults() {
        let draft = Draft {
            id: "1".into(),
            kind: "article".into(),
            title: "Черновик".into(),
            revision: 1,
            updated: String::new(),
            body: json!({"content":"<p>Текст</p><script>alert(1)</script>","parentPageId":8,"slug":"/article/","isActive":true,"seo":{"description":"Коротко"}}),
        };
        let entity = article_payload(json!({"pageTypeId":3,"isActive":true}), &draft).unwrap();
        assert_eq!(entity["pageTypeId"], 2);
        assert_eq!(entity["isActive"], false);
        assert_eq!(entity["contentTop"], "<p>Текст</p>");
        assert_eq!(entity["seo"]["description"], "Коротко");
    }

    #[derive(Default)]
    struct Fixture {
        program: Value,
        tour: Value,
        retry_photo: Value,
        route: Value,
        schedule: Value,
        article: Value,
        create_calls: usize,
    }

    async fn fixture(
        State(state): State<Arc<Mutex<Fixture>>>,
        uri: Uri,
        headers: HeaderMap,
        raw: Bytes,
    ) -> (StatusCode, Json<Value>) {
        if headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            != Some("Basic dGVzdDp0ZXN0")
        {
            return (StatusCode::UNAUTHORIZED, Json(json!({"success":false})));
        }
        let body: Value = serde_json::from_slice(&raw).unwrap();
        let mut data = state.lock().await;
        let result = match uri.path() {
            "/ajax/admin-old/entity/excursion/2748/get/" => {
                json!({"success":true,"entity":data.program})
            }
            "/ajax/admin-old/entity/excursion/update/" => {
                data.program = body;
                json!({"success":true})
            }
            "/ajax/admin-old/entity/excursion-route/2966/get/" => {
                json!({"success":true,"entity":data.route})
            }
            "/ajax/admin-old/entity/photo/12/get/" => {
                json!({"success":true,"entity":{"id":12,"meta":{"alt":"Вид на город"}}})
            }
            "/ajax/admin-old/entity/photo/13/get/" => {
                json!({"success":true,"entity":data.retry_photo})
            }
            "/ajax/admin-old/entity/photo/update/" if body["id"] == 13 => {
                data.retry_photo = body;
                json!({"success":true})
            }
            "/ajax/admin-old/entity/excursion-route/update/" => {
                data.route = body;
                json!({"success":true})
            }
            "/ajax/admin-old/entity/tour/1702/get/" => {
                json!({"success":true,"entity":data.tour})
            }
            "/ajax/admin-old/entity/tour/update/" => {
                data.tour = body;
                json!({"success":true})
            }
            "/ajax/admin/custom-request/" if body["model"] == "tour" => {
                match body["action"].as_str() {
                    Some("get-schedule") if body["params"]["id"] == 563 => {
                        json!({"success":true,"data":data.schedule})
                    }
                    Some("schedule-update") if body["params"]["tourId"] == 1702 => {
                        data.schedule = body["params"]["entity"].clone();
                        json!({"success":true,"data":data.schedule})
                    }
                    Some("schedule-dates") if body["params"]["scheduleId"] == 563 => {
                        json!({"success":true,"data":[{"id":1,"date":"01.12.2026"}]})
                    }
                    Some("schedule-prices") if body["params"]["scheduleId"] == 563 => {
                        json!({"success":true,"data":[{"id":2,"value":2090}]})
                    }
                    _ => return (StatusCode::BAD_REQUEST, Json(json!({"success":false}))),
                }
            }
            "/ajax/admin-old/entity/page/default/" => {
                json!({"success":true,"entity":{"pageTypeId":3,"isActive":true}})
            }
            "/ajax/admin-old/entity/page/create/" => {
                data.create_calls += 1;
                data.article = body;
                data.article["id"] = json!(9001);
                json!({"success":true,"id":9001})
            }
            "/ajax/admin-old/entity/page/9001/get/" => {
                json!({"success":true,"entity":data.article})
            }
            _ => return (StatusCode::NOT_FOUND, Json(json!({"success":false}))),
        };
        (StatusCode::OK, Json(result))
    }

    #[tokio::test]
    async fn scenario_copies_only_confirmed_public_photo_source() {
        use crate::{agents::Agents, scenarios::{RunOptions, ScenarioInput, Scenarios}};

        let original = json!({"id":13,"src":"/cover.jpg","meta":{"source":"Figma","alt":"Обложка","sourcePublic":""}});
        let target = Arc::new(Mutex::new(original.clone()));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode_image(&image::RgbImage::new(8, 8)).unwrap();
        let model_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let router = Router::new()
            .route("/{file}", axum::routing::get(move || {
                let jpeg = jpeg.clone();
                async move { ([(axum::http::header::CONTENT_TYPE, "image/jpeg")], jpeg) }
            }))
            .route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
                let call = model_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                async move {
                    let content = body["messages"][0]["content"].as_array().unwrap();
                    assert_eq!(content.len(), if matches!(call, 0 | 4) { 4 } else { 3 });
                    assert!(content[1..].iter().all(|image| image["image_url"]["url"].as_str().unwrap()
                        .starts_with("data:image/jpeg;base64,")));
                    let answer = match call {
                        0 => "[1, 99]",
                        1 => "Да, это тот же кадр.",
                        2 => "true",
                        3 => "false",
                        4 => "[2]",
                        5 | 6 => "Не удалось дать ответ.",
                        _ => panic!("Лишний вызов модели"),
                    };
                    let event = json!({"choices":[{"delta":{"content":answer}}]});
                    format!("data: {event}\n\ndata: [DONE]\n\n")
                }
            }))
            .fallback(post(
            |State(target): State<Arc<Mutex<Value>>>, uri: Uri, Json(body): Json<Value>| async move {
                match uri.path() {
                    "/ajax/admin-old/entity/tour/747/get/" => Json(json!({
                        "success":true,"entity":{"id":747,"name":"Классика Петербурга","photosId":[12,13,14,15]}
                    })),
                    "/ajax/admin-old/entity/photo/12/get/" => Json(json!({
                        "success":true,"entity":{"id":12,"src":"/original.jpg","meta":{"sourcePublic":"Автор / Фотобанк"}}
                    })),
                    "/ajax/admin-old/entity/photo/13/get/" => Json(json!({"success":true,"entity":*target.lock().await})),
                    "/ajax/admin-old/entity/photo/14/get/" => Json(json!({
                        "success":true,"entity":{"id":14,"src":"/other.jpg","meta":{}}
                    })),
                    "/ajax/admin-old/entity/photo/15/get/" => Json(json!({
                        "success":true,"entity":{"id":15,"src":"/candidate.jpg","meta":{"sourcePublic":"Другой автор"}}
                    })),
                    "/ajax/admin-old/entity/photo/update/" if body["id"] == 13 => {
                        *target.lock().await = body;
                        Json(json!({"success":true}))
                    }
                    path => panic!("unexpected request: {path}"),
                }
            },
        )).with_state(Arc::clone(&target));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(axum::serve(listener, router).into_future());
        let cms = Arc::new(Cms::with_config(
            format!("http://{address}"),
            Some(Credentials { username: "test".into(), password: "test".into() }),
            BTreeSet::from(["photo.update".into()]),
            None,
        ).unwrap());
        let store = Arc::new(Store::open(Path::new(":memory:")).unwrap());
        crate::apiprov::save(&store, serde_json::from_value(json!({
            "baseUrl":format!("http://{address}/v1"), "token":"test-photo-model"
        })).unwrap()).unwrap();
        let scenarios = Scenarios::new(Arc::clone(&store), Arc::new(Agents::new(std::env::temp_dir(), store)), cms, std::env::temp_dir());
        let scenario = scenarios.create(ScenarioInput {
            name: "Проверка переноса".into(),
            graph: json!({"nodes":[
                {"id":"start","type":"source","config":{"from":"program","kind":"tour","id":747}},
                {"id":"photos","type":"program_data","config":{"scope":"photos"}},
                {"id":"compare","type":"agent","config":{
                    "agent":"api","taskKind":"image_matches","imageGroupBy":"meta.sourcePublic"
                }},
                {"id":"copy","type":"program_write","config":{
                    "operation":"copy_photo_field","photoField":"sourcePublic","matches":"{{ outputs.compare.vars.imageMatches }}"
                }}
            ],"edges":[{"from":"start","to":"photos"},{"from":"photos","to":"compare"},{"from":"compare","to":"copy"}]}),
            revision: None,
        }).unwrap();
        let run = scenarios.start(scenario["id"].as_str().unwrap(), RunOptions::default()).await.unwrap();
        let wait_for = |status: &'static str| {
            let scenarios = &scenarios;
            let run = &run;
            async move {
                tokio::time::timeout(Duration::from_secs(8), async {
                    loop {
                        let snapshot = scenarios.snapshot(run).unwrap();
                        if snapshot["status"] == status {
                            break snapshot;
                        }
                        assert_ne!(snapshot["status"], "error", "{snapshot}");
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }).await.unwrap()
            }
        };
        let pending = wait_for("waiting").await;
        assert_eq!(*target.lock().await, original);
        let message = pending["approvals"][0]["message"].as_str().unwrap();
        assert!(message.contains("Автор / Фотобанк"));
        assert!(message.contains(&format!("Исходное фото: http://{address}/original.jpg")));
        assert!(message.contains(&format!("Целевое фото: http://{address}/cover.jpg")));
        let comparison = pending["steps"].as_array().unwrap().iter().find(|step| step["nodeId"] == "compare").unwrap();
        let report = comparison["output"]["text"].as_str().unwrap();
        assert!(report.contains("Для фото №13 модель вернула некорректный список"));
        assert!(report.contains("Модель не смогла подтвердить сравнение фото №14 и №12"));
        scenarios.approve(&run, "approve", pending["approvals"][0]["seq"].as_i64()).await.unwrap();
        wait_for("done").await;
        let mut expected = original;
        expected["meta"]["sourcePublic"] = json!("Автор / Фотобанк");
        assert_eq!(*target.lock().await, expected);
        server.abort();
    }

    #[tokio::test]
    async fn scenario_writes_automatically_and_reports_each_card_once() {
        use crate::{agents::Agents, scenarios::{RunOptions, ScenarioInput, Scenarios}};

        let target = Arc::new(Mutex::new(json!({"id":13,"src":"/cover.jpg","meta":{}})));
        let router = Router::new().fallback(post(
            |State(target): State<Arc<Mutex<Value>>>, uri: Uri, Json(body): Json<Value>| async move {
                let value = match uri.path() {
                    "/ajax/admin-old/entity/excursion/747/get/" => json!({
                        "success":true,"entity":{"id":747,"name":"Изменённая","photosId":[12,13]}
                    }),
                    "/ajax/admin-old/entity/tour/748/get/" => json!({
                        "success":true,"entity":{"id":748,"name":"Совпадало","photosId":[12,13]}
                    }),
                    "/ajax/admin-old/entity/tour/749/get/" => return (StatusCode::NOT_FOUND, Json(json!({}))),
                    "/ajax/admin-old/entity/photo/12/get/" => json!({
                        "success":true,"entity":{"id":12,"src":"/original.jpg","meta":{"sourcePublic":"Автор"}}
                    }),
                    "/ajax/admin-old/entity/photo/13/get/" => json!({"success":true,"entity":*target.lock().await}),
                    "/ajax/admin-old/entity/photo/update/" if body["id"] == 13 => {
                        assert_ne!(target.lock().await["meta"]["sourcePublic"], "Автор");
                        *target.lock().await = body;
                        json!({"success":true})
                    }
                    path => panic!("unexpected request: {path}"),
                };
                (StatusCode::OK, Json(value))
            },
        )).with_state(Arc::clone(&target));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(axum::serve(listener, router).into_future());
        let cms = Arc::new(Cms::with_config(
            format!("http://{address}"), Some(Credentials { username: "test".into(), password: "test".into() }),
            BTreeSet::from(["photo.update".into()]), None,
        ).unwrap());
        let dir = std::env::temp_dir().join(format!("progulki-scenario-{}", uuid::Uuid::new_v4()));
        let store = Arc::new(Store::open(Path::new(":memory:")).unwrap());
        let scenarios = Scenarios::new(Arc::clone(&store), Arc::new(Agents::new(dir.clone(), store)), cms, dir.clone());
        let selected = json!([
            {"kind":"excursion","id":747,"photoIds":[13]}, {"kind":"tour","id":749,"photoIds":[13]},
            {"kind":"tour","id":748,"photoIds":[13]}
        ]);
        let csv = |filename: &str| json!({
            "format":"csv","filename":filename,"csvEnsure":"Изменено\nБез изменений",
            "csvColumns":{"Ссылка":"/{{ meta.kind }}/{{ meta.programId }}/",
                "Цели":"{{ vars.programPhotoIds }}","Итог":"{{ vars.programError }}{{ outputs.copy.text }}"}
        });
        let scenario = scenarios.create(ScenarioInput {
            name: "Пакетный перенос".into(),
            graph: json!({"nodes":[
                {"id":"start","type":"source","config":{"from":"text"}},
                {"id":"programs","type":"program_each","config":{"kind":"all","selection":"ids","programIds":selected.to_string(),"onError":"branch"}},
                {"id":"copy","type":"program_write","config":{
                    "operation":"copy_photo_field","approval":"automatic","matches":"[{\"from\":12,\"to\":13}]"
                }},
                {"id":"report","type":"export","config":csv("{{ vars.photoWriteStatus }}")},
                {"id":"error","type":"export","config":csv("Без изменений")}
            ],"edges":[{"from":"start","to":"programs"},
                {"from":"programs","to":"copy","port":"program"},{"from":"programs","to":"error","port":"error"},
                {"from":"copy","to":"report"}]}),
            revision: None,
        }).unwrap();
        let run = scenarios.start(scenario["id"].as_str().unwrap(), RunOptions::default()).await.unwrap();
        let finished = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let snapshot = scenarios.snapshot(&run).unwrap();
                if snapshot["status"] == "done" {
                    break snapshot;
                }
                assert!(matches!(snapshot["status"].as_str(), Some("queued" | "running")), "{snapshot}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        assert_eq!(finished["files"].as_array().unwrap().len(), 2);
        assert!(finished["approvals"].as_array().unwrap().is_empty());
        assert_eq!(target.lock().await["meta"]["sourcePublic"], "Автор");
        let read = |file| std::fs::read_to_string(scenarios.file(&run, file).unwrap().0).unwrap();
        let changed = read("Изменено.csv");
        let unchanged = read("Без изменений.csv");
        assert_eq!(changed.matches("/excursion/747/").count(), 1);
        assert!(changed.contains("[13]"));
        assert_eq!(unchanged.matches("/tour/748/").count(), 1);
        assert_eq!(unchanged.matches("/tour/749/").count(), 1);
        assert!(!unchanged.contains("/excursion/747/"));
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn verifies_write_readbacks_and_blocks_duplicate_article_creation() {
        let data = Arc::new(Mutex::new(Fixture {
            program: json!({"id":2748,"name":"Последняя версия","comment":"старый","isActive":true,"priceFrom":1000,"routesId":[2966],"photosId":[{"id":"12","isShowOnPage":true}]}),
            tour: json!({"id":1702,"schedulesId":[563]}),
            route: json!({"id":2966,"duration":"","schedulesId":[5]}),
            schedule: json!({"id":563,"sort":100,"name":"Стандартное","priceCategoriesId":[5]}),
            ..Fixture::default()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(
            axum::serve(
                listener,
                Router::new()
                    .fallback(post(fixture))
                    .with_state(Arc::clone(&data)),
            )
            .into_future(),
        );
        let cms = Cms::with_config(
            format!("http://{address}"),
            None,
            BTreeSet::from(["program.update".into(), "article.create".into()]),
            None,
        )
        .unwrap();
        let store = Store::open(Path::new(":memory:")).unwrap();
        cms.connect(Credentials {
            username: "test".into(),
            password: "test".into(),
        })
        .await
        .unwrap();
        let changes = serde_json::from_value(json!({
            "base":{"name":"Предыдущая версия","comment":"старый","priceFrom":1000},
            "changes":{"comment":"новый","priceFrom":2500}
        }))
        .unwrap();
        let updated = cms
            .update_program(&store, "excursion", 2748, changes)
            .await
            .unwrap();
        assert_eq!(updated["name"], "Последняя версия");
        assert_eq!(updated["photosId"][0]["id"], "12");
        assert_eq!(updated["comment"], "новый");
        assert_eq!(updated["priceFrom"], 2500);

        let route_change = serde_json::from_value(json!({
            "base":{"duration":""},"changes":{"duration":"2 часа"}
        }))
        .unwrap();
        let route = cms
            .update_program_section(&store, "excursion", 2748, 2966, route_change)
            .await
            .unwrap();
        assert_eq!(route["duration"], "2 ч.");
        assert_eq!(route["schedulesId"], json!([5]));
        let schedule_change = serde_json::from_value(json!({
            "base":{"name":"Стандартное"},"changes":{"name":"Летнее"}
        }))
        .unwrap();
        let schedule = cms
            .update_program_section(&store, "tour", 1702, 563, schedule_change)
            .await
            .unwrap();
        assert_eq!(schedule["name"], "Летнее");
        assert_eq!(schedule["priceCategoriesId"], json!([5]));
        let details = cms.tour_schedule_details(1702, 563).await.unwrap();
        assert_eq!(details["dates"][0]["date"], "01.12.2026");
        assert_eq!(details["prices"][0]["value"], 2090);
        let card = json!({"photosId":[{"id":31,"isShowOnPage":false},{"id":"12","isShowOnPage":true}],
            "photos":[{"id":"31","meta":{"source":"Из архива"}}],"routesId":[2966]});
        let related = cms.scenario_program_details("excursion", &card, true, true).await.unwrap();
        assert_eq!(related["photos"][0]["meta"]["source"], "Из архива");
        assert_eq!(related["photos"][0]["isShowOnPage"], false);
        assert_eq!(related["photos"][1]["meta"]["alt"], "Вид на город");
        assert_eq!(related["photos"][1]["isShowOnPage"], true);
        assert_eq!(related["routes"][0]["duration"], "2 ч.");
        let related = cms.scenario_program_details("tour", &json!({"schedulesId":[563]}), false, true).await.unwrap();
        assert_eq!(related["schedules"][0]["dates"][0]["date"], "01.12.2026");
        assert_eq!(related["schedules"][0]["prices"][0]["value"], 2090);
        assert_eq!(
            cms.program_section("tour", 1702, 2966).await.unwrap_err().0,
            StatusCode::NOT_FOUND
        );

        let draft = Draft {
            id: "local-test".into(),
            kind: "article".into(),
            title: "Статья".into(),
            revision: 1,
            updated: String::new(),
            body: json!({"content":"<p>Текст</p>","parentPageId":8,"seo":{"description":"Описание"}}),
        };
        let created = cms.create_article(&store, draft.clone()).await.unwrap();
        assert_eq!(created["id"], 9001);
        assert_eq!(created["entity"]["pageTypeId"], 2);
        assert_eq!(created["entity"]["isActive"], false);
        assert_eq!(created["entity"]["seo"]["description"], "Описание");
        assert_eq!(
            cms.create_article(&store, draft).await.unwrap_err().0,
            StatusCode::CONFLICT
        );
        assert_eq!(data.lock().await.create_calls, 1);
        assert!(
            store
                .writes()
                .unwrap()
                .iter()
                .all(|write| write["status"] == "verified")
        );
        server.abort();
    }

    #[tokio::test]
    async fn photo_only_tour_submission_preserves_other_card_fields() {
        use crate::program_submission::{start, status};

        let fresh = json!({
            "id":1702,"name":"Название тура","description":"Новая версия описания",
            "programByDays":["День первый"],"priceFrom":2500,"seo":{"title":"Заголовок"},
            "isActive":true,"schedulesId":[563],
            "photosId":[{"id":12,"isShowOnPage":false}]
        });
        let data = Arc::new(Mutex::new(Fixture {
            tour: fresh.clone(),
            retry_photo:json!({"id":13,"src":"/upload/photo/retry.jpg","isActive":false,"meta":{}}),
            ..Fixture::default()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new()
            .fallback(post(fixture))
            .with_state(Arc::clone(&data));
        let server = tokio::spawn(axum::serve(listener, router).into_future());
        let cms = Arc::new(
            Cms::with_config(
                format!("http://{address}"),
                Some(Credentials {
                    username: "test".into(),
                    password: "test".into(),
                }),
                BTreeSet::from(["program.update".into(), "program.photos".into(), "photo.update".into(), "photo.upload".into()]),
                Some("test".into()),
            )
            .unwrap(),
        );
        let store = Arc::new(Store::open(Path::new(":memory:")).unwrap());
        let mut stale = fresh.clone();
        stale["description"] = json!("Устаревшее описание");
        let attachments = json!([{"id":12,"isShowOnPage":false},{"id":99,"isShowOnPage":true}]);
        let input = json!({
            "kind":"tour","target":{"id":1702,"base":stale},"photosOnly":true,
            "fields":{},"attachments":attachments,"photos":[],"operations":[]
        });

        for (key, forbidden) in [
            ("fields", json!({"description":"Посторонняя правка"})),
            ("operations", json!([{"type":"section","id":563,"update":{"base":{},"changes":{"sort":2}}}])),
            ("target", Value::Null),
        ] {
            let mut invalid = input.clone();
            invalid[key] = forbidden;
            let error = start(
                store.clone(),
                cms.clone(),
                Default::default(),
                uuid::Uuid::new_v4(),
                serde_json::from_value(invalid).unwrap(),
            )
            .await
            .err()
            .expect("Фото не должны отправляться с правками других полей");
            assert_eq!(error.0, StatusCode::BAD_REQUEST);
        }
        assert!(store.writes().unwrap().is_empty());

        let id = uuid::Uuid::new_v4();
        start(
            store.clone(),
            cms.clone(),
            Default::default(),
            id,
            serde_json::from_value(input).unwrap(),
        )
        .await
        .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let result = json!(status(&store, id).unwrap());
                if result["status"] != "running" {
                    break result;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(result["status"], "sent", "{result}");
        let mut expected = fresh;
        expected["photosId"] = attachments;
        assert_eq!(data.lock().await.tour, expected);

        let url = "https://upload.wikimedia.org/wikipedia/commons/1/13/Neva.jpg";
        let key = uuid::Uuid::new_v4();
        let audit = store.start_write("photo//upload/photo/retry.jpg", &Value::Null,
            &json!({"src":"/upload/photo/retry.jpg","uploadKey":key}), true).unwrap();
        store.record_write(&audit, "uncertain", &json!({"id":13})).unwrap();
        let failed_state = json!({
            "status":"failed","programId":1702,"kind":"tour","stage":"","details":[],"completedSteps":0,
            "uploadedPhotoIds":[],"attachedPhotos":0,"photoResults":{(url):{"id":null,"attached":false,"uploadKey":key}}
        });
        store.connection().unwrap().execute(
            "UPDATE program_submissions SET state=?2 WHERE id=?1", [id.to_string(), failed_state.to_string()],
        ).unwrap();
        let retry = uuid::Uuid::new_v4();
        let mut input = json!({
            "kind":"tour","target":{"id":1702,"base":{"id":1702,"photosId":[]}},
            "photosOnly":true,"retryFrom":id,"fields":{},"operations":[],
            "photos":[{"url":url,"title":"Новое фото","fileTitle":"Новое фото","credit":"Wikimedia Commons","source":"https://commons.wikimedia.org/wiki/File:Neva.jpg","label":""}]
        });
        for (retry_id, previous) in [(retry,id),(uuid::Uuid::new_v4(),retry)] {
            input["retryFrom"] = json!(previous);
            start(store.clone(), cms.clone(), Default::default(), retry_id, serde_json::from_value(input.clone()).unwrap()).await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let result = json!(status(&store, retry_id).unwrap());
                    if result["status"] != "running" {
                        break result;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.unwrap();
            assert_eq!(result["status"], "sent", "{result}");
            assert_eq!(result["photoResults"][url]["attached"], true);
        }
        expected["photosId"].as_array_mut().unwrap().push(json!({"id":13,"isShowOnPage":true}));
        assert_eq!(data.lock().await.tour, expected);
        server.abort();
    }

    #[tokio::test]
    async fn prefetches_programs_across_approvals_and_retries_only_reads() {
        use crate::{agents::Agents, scenarios::{RunOptions, ScenarioInput, Scenarios}};

        struct Admin {
            programs: HashMap<u64, Value>,
            catalogue_reads: Vec<String>,
            site_url_reads: usize,
            first_photo_limited_at: Option<Instant>,
            second_photo_reads: usize,
            writes: Vec<u64>,
            limited_writes: usize,
        }

        let admin = Arc::new(Mutex::new(Admin {
            programs: [1, 2].into_iter().map(|id| {
                let mut card = json!({"id":id,"name":format!("Карточка {id}"),"photosId":[id + 10]});
                if id == 1 {
                    card["photosId"] = json!([11, 99]);
                    card["photos"] = json!([{"id":99,"meta":{"source":"Архив"}}]);
                }
                (id, card)
            }).collect(),
            catalogue_reads: Vec::new(),
            site_url_reads: 0,
            first_photo_limited_at: None,
            second_photo_reads: 0,
            writes: Vec::new(),
            limited_writes: 0,
        }));
        let fixture = Router::new().fallback(post(
            |State(admin): State<Arc<Mutex<Admin>>>, uri: Uri, Json(body): Json<Value>| async move {
                let mut admin = admin.lock().await;
                let rate_limit = |seconds: &'static str| {
                    let mut headers = HeaderMap::new();
                    headers.insert(RETRY_AFTER, seconds.parse().unwrap());
                    (StatusCode::TOO_MANY_REQUESTS, headers, Json(json!({})))
                };
                let response = match uri.path() {
                    "/ajax/admin-old/entity/excursion/list/" => {
                        admin.catalogue_reads.push("excursion".into());
                        json!({"entities":[&admin.programs[&1], &admin.programs[&2]]})
                    }
                    "/ajax/admin-old/entity/tour/list/" => {
                        admin.catalogue_reads.push("tour".into());
                        json!({"entities":[{"id":3,"name":"Тур"}]})
                    }
                    "/ajax/admin-old/entity/excursion/1/get/" => json!({"entity":admin.programs[&1]}),
                    "/ajax/admin-old/entity/excursion/2/get/" => json!({"entity":admin.programs[&2]}),
                    "/ajax/admin/entity-site-url/excursion/1/" | "/ajax/admin/entity-site-url/excursion/2/" => {
                        admin.site_url_reads += 1;
                        json!({"data":"/program/"})
                    }
                    "/ajax/admin-old/entity/photo/11/get/" => {
                        if let Some(limited_at) = admin.first_photo_limited_at {
                            assert!(limited_at.elapsed() >= Duration::from_secs(1));
                        } else {
                            admin.first_photo_limited_at = Some(Instant::now());
                            return rate_limit("1");
                        }
                        json!({"entity":{"id":11,"meta":{"source":"Первое фото"}}})
                    }
                    "/ajax/admin-old/entity/photo/12/get/" => {
                        admin.second_photo_reads += 1;
                        json!({"entity":{"id":12,"meta":{"source":"Второе фото"}}})
                    }
                    "/ajax/admin-old/entity/excursion/update/" if body["probe"] == true => {
                        admin.limited_writes += 1;
                        return rate_limit("0");
                    }
                    "/ajax/admin-old/entity/excursion/update/" => {
                        let id = body["id"].as_u64().unwrap();
                        admin.writes.push(id);
                        admin.programs.insert(id, body);
                        json!({})
                    }
                    _ => return (StatusCode::NOT_FOUND, HeaderMap::new(), Json(json!({}))),
                };
                let mut response = response;
                response["success"] = json!(true);
                (StatusCode::OK, HeaderMap::new(), Json(response))
            },
        )).with_state(Arc::clone(&admin));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(axum::serve(listener, fixture).into_future());
        let cms = Arc::new(Cms::with_config(
            format!("http://{address}"),
            Some(Credentials { username: "test".into(), password: "test".into() }),
            BTreeSet::from(["program.update".into()]),
            None,
        ).unwrap());
        let store = Arc::new(Store::open(Path::new(":memory:")).unwrap());
        let agents = Arc::new(Agents::new(Default::default(), store.clone()));
        let scenarios = Scenarios::new(store, agents, cms.clone(), Default::default());
        let scenario = scenarios.create(ScenarioInput {
            name: "Параллельное чтение с записью".into(),
            revision: None,
            graph: json!({"nodes":[
                {"id":"source","type":"source","config":{"from":"cms"}},
                {"id":"each","type":"program_each","config":{"kind":"excursion","selection":"catalog","concurrency":2}},
                {"id":"photos","type":"program_data","config":{"scope":"photos"}},
                {"id":"write","type":"program_write","config":{"operation":"update","changes":"{\"comment\":\"{{ programDetails.photos.0.meta.source }}\"}"}}
            ],"edges":[{"from":"source","to":"each"},{"from":"each","to":"photos"},{"from":"photos","to":"write"}]}),
        }).unwrap();
        let run = scenarios.start(scenario["id"].as_str().unwrap(), RunOptions::default()).await.unwrap();
        let mut events = scenarios.events(&run).await.unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            for name in ["Карточка 1", "Карточка 2"] {
                let event = events.wait_for(|event| matches!(event["status"].as_str(), Some("waiting" | "error"))).await.unwrap().clone();
                assert_eq!(event["status"], "waiting", "{event}");
                let approval = &event["approvals"][0];
                assert!(approval["message"].as_str().unwrap().contains(name));
                while admin.lock().await.second_photo_reads == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                scenarios.approve(&run, "approve", approval["seq"].as_i64()).await.unwrap();
                // Ignore the previous approval until the resumed engine publishes a new snapshot.
                let seq = approval["seq"].clone();
                events.wait_for(|event| event["status"] != "waiting" || event["approvals"][0]["seq"] != seq).await.unwrap();
            }
            let event = events.wait_for(|event| event["status"] == "done" || event["status"] == "error").await.unwrap();
            assert_eq!(event["status"], "done", "{}", &*event);
        }).await.expect("Сценарий должен завершиться");

        assert!(cms.post(&entity_path("excursion", "update/"), json!({"probe":true})).await.is_err());
        let admin = admin.lock().await;
        assert_eq!(admin.catalogue_reads, ["excursion", "tour"]);
        assert_eq!(admin.site_url_reads, 0);
        assert_eq!(admin.second_photo_reads, 1);
        assert_eq!(admin.writes, [1, 2]);
        assert_eq!(admin.programs[&1]["comment"], "Первое фото");
        assert_eq!(admin.programs[&2]["comment"], "Второе фото");
        assert_eq!(admin.limited_writes, 1);
        server.abort();
    }
}
