use crate::{
    cms::{self, Cms, Update},
    error::{Error, Result},
    store::Store,
};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, path::{Path, PathBuf}, sync::Arc};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Submission {
    kind: String,
    target: Option<Target>,
    #[serde(default)]
    photos_only: bool,
    retry_from: Option<Uuid>,
    fields: Map<String, Value>,
    route: Option<Map<String, Value>>,
    attachments: Option<Vec<Attachment>>,
    photos: Vec<Photo>,
    operations: Vec<Operation>,
}

#[derive(Deserialize)]
struct Target {
    id: u64,
    base: Map<String, Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Attachment {
    id: u64,
    is_show_on_page: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Photo {
    url: String,
    thumbnail: Option<String>,
    title: String,
    file_title: String,
    credit: String,
    source: String,
    label: String,
    enhancement_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Operation {
    Section { id: u64, update: Update },
    Photo { id: u64, update: Update },
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Running,
    Sent,
    Partial,
    Failed,
    Interrupted,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    status: Status,
    stage: String,
    detail: Option<String>,
    details: Vec<String>,
    completed_steps: usize,
    program_id: Option<u64>,
    entity: Option<Map<String, Value>>,
    #[serde(default)]
    card_created: bool,
    #[serde(default)]
    route_saved: bool,
    uploaded_photo_ids: Vec<u64>,
    #[serde(default)]
    prepared_photos: usize,
    #[serde(default)]
    failed_photos: usize,
    attached_photos: usize,
    #[serde(default)]
    photo_results: BTreeMap<String, PhotoResult>,
    #[serde(default)]
    retry_from: Option<Uuid>,
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PhotoResult {
    id: Option<u64>,
    attached: bool,
    upload_key: Option<Uuid>,
}

pub fn recover(store: &Store) -> Result<()> {
    store.connection()?.execute(
        "UPDATE program_submissions SET finished=1,
         state=json_set(json_insert(state, '$.details[#]', ?1), '$.status', 'interrupted')
         WHERE finished=0",
        ["Отправка прервалась на сервере. Проверьте карточку в админке."],
    )?;
    Ok(())
}

fn lookup(store: &Store, id: Uuid) -> Result<Option<Progress>> {
    let data: Option<String> = store
        .connection()?
        .query_row(
            "SELECT state FROM program_submissions WHERE id=?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    data.map(|state| serde_json::from_str(&state).map_err(Error::internal))
        .transpose()
}

pub fn status(store: &Store, id: Uuid) -> Result<Progress> {
    lookup(store, id)?.ok_or_else(|| Error::missing("Отправка карточки ещё не началась"))
}

pub async fn start(
    store: Arc<Store>,
    cms: Arc<Cms>,
    data: PathBuf,
    id: Uuid,
    input: Submission,
) -> Result<Progress> {
    if let Some(state) = lookup(&store, id)? {
        return Ok(state);
    }
    if let Err(error) = input.validate(&cms).await {
        return lookup(&store, id)?.ok_or(error);
    }
    let previous = if let Some(previous_id) = input.retry_from {
        let previous = status(&store, previous_id)?;
        let target = input.target.as_ref().filter(|target| Some(target.id) == previous.program_id);
        if target.is_none() || previous.kind.as_ref().is_some_and(|kind| *kind != input.kind)
            || previous.status == Status::Running
        {
            return Err(Error::bad("Сначала дождитесь результата предыдущей отправки этой карточки"));
        }
        Some(previous)
    } else {
        None
    };
    let state = Progress {
        status: Status::Running,
        stage: "Готовлю отправку в админку…".into(),
        detail: None,
        details: Vec::new(),
        completed_steps: 0,
        program_id: input.target.as_ref().map(|target| target.id),
        entity: None,
        card_created: false,
        route_saved: false,
        uploaded_photo_ids: previous.as_ref().map(|state| state.uploaded_photo_ids.clone()).unwrap_or_default(),
        prepared_photos: 0,
        failed_photos: 0,
        attached_photos: 0,
        photo_results: previous.map(|state| state.photo_results).unwrap_or_default(),
        retry_from: input.retry_from,
        kind: Some(input.kind.clone()),
    };
    let inserted = store.connection()?.execute(
        "INSERT INTO program_submissions (id,state)
         SELECT ?1,?2 WHERE ?3 IS NULL OR NOT EXISTS (
             SELECT 1 FROM program_submissions WHERE json_extract(state,'$.retryFrom')=?3
         ) ON CONFLICT(id) DO NOTHING",
        rusqlite::params![
            id.to_string(),
            serde_json::to_string(&state).map_err(Error::internal)?,
            input.retry_from.map(|id| id.to_string()),
        ],
    )?;
    if inserted == 1 {
        let worker_store = Arc::clone(&store);
        tokio::spawn(async move {
            let mut job = Job {
                store: &worker_store,
                data: &data,
                id,
                state,
            };
            if let Err(error) = job.run(&cms, input).await {
                eprintln!("Не удалось продолжить отправку карточки {id}: {}", error.1);
                job.state.status = Status::Interrupted;
                job.state
                    .details
                    .push("Отправка прервалась. Проверьте карточку в админке.".into());
                if let Err(error) = job.save() {
                    eprintln!("Не удалось сохранить статус отправки {id}: {}", error.1);
                }
            }
        });
    }
    lookup(&store, id)?.ok_or_else(|| Error::conflict("Повтор этой отправки уже запущен"))
}

impl Submission {
    async fn validate(&self, cms: &Cms) -> Result<()> {
        let creating = self.target.is_none();
        let excursion = self.kind == "excursion";
        cms::validate_program(&self.kind)?;
        if self.retry_from.is_some()
            && (!self.photos_only || self.attachments.is_some() || !self.operations.is_empty() || self.photos.is_empty())
        {
            return Err(Error::bad("Повторная отправка принимает только выбранные новые фото"));
        }
        if self.photos_only {
            if creating
                || !self.fields.is_empty()
                || self.route.is_some()
                || self
                    .operations
                    .iter()
                    .any(|operation| matches!(operation, Operation::Section { .. }))
            {
                return Err(Error::bad(
                    "В режиме «Только фото» можно менять только фотографии существующей карточки",
                ));
            }
            if self.attachments.is_none() && self.photos.is_empty() && self.operations.is_empty() {
                return Err(Error::bad(
                    "Выберите фото или предложите правки к прикреплённым кадрам",
                ));
            }
        }
        let mut fields = self.fields.clone();
        if creating && excursion {
            fields.remove("faqsId");
        }
        cms::validate_program_fields(&self.kind, &fields)?;
        if creating
            && (fields.get("name").is_none()
                || fields.get("pageId").is_none()
                || (excursion && fields.get("excursionTypeId").is_none()))
        {
            return Err(Error::bad(
                "Заполните название, раздел сайта и тип программы",
            ));
        }
        if self.target.as_ref().is_some_and(|target| target.id == 0) {
            return Err(Error::bad("Выберите карточку для записи"));
        }
        if let Some(route) = &self.route {
            if !creating || !excursion {
                return Err(Error::bad(
                    "Новый маршрут добавляется при создании экскурсии",
                ));
            }
            cms::validate_program_section("excursion", route)?;
        }
        let mut needs_update = !creating
            || self.route.is_some()
            || self.attachments.is_some()
            || !self.photos.is_empty();
        let mut needs_metadata = !self.photos.is_empty();
        for operation in &self.operations {
            match operation {
                Operation::Section { id, update } if *id > 0 && !creating => {
                    cms::validate_program_section(&self.kind, &update.changes)?;
                    needs_update = true;
                }
                Operation::Photo { id, .. } if *id > 0 => needs_metadata = true,
                _ => return Err(Error::bad("Проверьте выбранные записи для обновления")),
            }
        }
        let capabilities = cms.capabilities().await;
        if capabilities["connected"] != true {
            return Err(Error::blocked("Подключите админку в настройках"));
        }
        let allows = |operation: &str| {
            capabilities["writes"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|entry| entry.as_str() == Some(operation))
        };
        if (creating && !allows("program.create")) || (needs_update && !allows("program.update")) {
            return Err(Error::blocked("Запись программ в админку отключена"));
        }
        if (self.attachments.is_some()
            || !self.photos.is_empty()
            || fields.contains_key("photosId"))
            && !allows("program.photos")
        {
            return Err(Error::blocked("Запись привязок фото отключена"));
        }
        if (needs_metadata && !allows("photo.update"))
            || (!self.photos.is_empty() && capabilities["upload"] != true)
        {
            return Err(Error::blocked(
                "Для этих кадров нужны разрешения загрузки фото и записи подписей",
            ));
        }
        Ok(())
    }
}

struct Job<'a> {
    store: &'a Store,
    data: &'a Path,
    id: Uuid,
    state: Progress,
}

impl Job<'_> {
    fn save(&self) -> Result<()> {
        self.store.connection()?.execute(
            "UPDATE program_submissions SET state=?2, finished=?3 WHERE id=?1",
            (
                self.id.to_string(),
                serde_json::to_string(&self.state).map_err(Error::internal)?,
                self.state.status != Status::Running,
            ),
        )?;
        Ok(())
    }

    fn stage(&mut self, stage: &str, detail: Option<String>) -> Result<()> {
        self.state.stage = stage.into();
        self.state.detail = detail;
        self.save()
    }

    fn issue(&mut self, message: &str, error: Error) {
        eprintln!("Отправка карточки {}: {}", self.id, error.1);
        if !self.state.details.iter().any(|detail| detail == message) {
            self.state.details.push(message.into());
        }
    }

    fn finish(&mut self, base: Option<Map<String, Value>>) -> Result<()> {
        self.state.status = if self.state.details.is_empty() {
            Status::Sent
        } else if self.state.completed_steps == 0 {
            Status::Failed
        } else {
            Status::Partial
        };
        self.state.entity = base;
        self.save()
    }

    async fn run(&mut self, cms: &Cms, input: Submission) -> Result<()> {
        let Submission {
            kind,
            target,
            fields,
            route,
            attachments,
            photos,
            operations,
            retry_from,
            ..
        } = input;
        let creating = target.is_none();
        let title = fields
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (id, mut base) = if let Some(target) = target {
            let base = if retry_from.is_some() || (!photos.is_empty() && attachments.is_none()) {
                self.stage("Сверяю галерею в админке…", None)?;
                match cms.scenario_program(&kind, target.id, false).await {
                    Ok(card) if retry_from.is_some() => card["entity"].as_object().cloned()
                        .ok_or_else(|| Error::upstream("Админка не вернула карточку"))?,
                    Ok(card) => {
                        let mut base = target.base;
                        base.insert("photosId".into(), card["entity"]["photosId"].clone());
                        base
                    }
                    Err(error) => {
                        self.issue("Не удалось сверить галерею в админке.", error);
                        return self.finish(None);
                    }
                }
            } else {
                target.base
            };
            (target.id, base)
        } else {
            self.stage("Создаю карточку в админке…", None)?;
            let created = cms
                .create_program_fields(self.store, &kind, &self.id.to_string(), title, &fields)
                .await
                .and_then(|result| {
                    result
                        .get("id")
                        .and_then(cms::id_value)
                        .zip(result["entity"].as_object().cloned())
                        .ok_or_else(|| Error::upstream("Админка не вернула созданную карточку"))
                });
            match created {
                Ok((id, base)) => {
                    self.state.program_id = Some(id);
                    self.state.card_created = true;
                    self.state.completed_steps += 1;
                    self.save()?;
                    (id, base)
                }
                Err(error) => {
                    self.issue(
                        "Не удалось подтвердить создание карточки. Проверьте админку.",
                        error,
                    );
                    if route.is_some() {
                        self.state.details.push("Маршрут не сохранился.".into());
                    }
                    self.record_missing_photos(photos.iter().collect());
                    return self.finish(None);
                }
            }
        };

        if let Some(route) = route {
            self.stage("Сохраняю маршрут…", None)?;
            match cms
                .create_excursion_route(self.store, id, &self.id.to_string(), route)
                .await
            {
                Ok(_) => {
                    self.state.route_saved = true;
                    self.state.completed_steps += 1;
                }
                Err(error) => self.issue("Не удалось подтвердить сохранение маршрута.", error),
            }
            self.save()?;
        }

        let mut program = base.clone();
        program.extend(fields.clone());
        let program = Value::Object(program);
        let replace_photos = attachments.is_some();
        let mut linked = attachments.unwrap_or_else(|| existing_attachments(&base));
        let cover = if kind == "excursion"
            && !photos.is_empty()
            && linked.iter().all(|photo| !photo.is_show_on_page)
        {
            self.stage("Готовлю обложку карточки…", None)?;
            let format = excursion_cover_type(cms, &program).await;
            let name = normalized_text(&program["name"]);
            Some(if name.is_empty() {
                format
            } else {
                format!("{name} – {format}")
            })
        } else {
            None
        };

        let mut ready = Vec::new();
        let mut missed = Vec::new();
        let legacy = if retry_from.is_some() && photos.iter().any(|photo| !self.state.photo_results.contains_key(&photo.url)) {
            self.legacy_photos(cms).await
        } else {
            Vec::new()
        };
        for (index, photo) in photos.iter().enumerate() {
            let recovered = legacy_photo_id(&legacy, photo).filter(|id| {
                !self.state.photo_results.iter().any(|(url,result)| url != &photo.url && result.id == Some(*id))
            });
            let entry = self.state.photo_results.entry(photo.url.clone()).or_default();
            if entry.id.is_none() {
                entry.id = recovered;
            }
            if entry.id.is_some_and(|id| linked.iter().any(|photo| photo.id == id)) {
                entry.attached = true;
                self.save()?;
                continue;
            }
            entry.attached = false;
            let position = format!("Фото {} из {}", index + 1, photos.len());
            self.stage("Загружаю фотографии…", Some(position.clone()))?;
            let cover_title = cover.as_deref().filter(|_| ready.is_empty());
            match self
                .prepare_photo(cms, photo, cover_title, position)
                .await?
            {
                Some(id) => {
                    linked.push(Attachment {
                        id,
                        is_show_on_page: true,
                    });
                    ready.push(photo);
                    self.state.prepared_photos += 1;
                }
                None => {
                    missed.push(photo);
                    self.state.failed_photos += 1;
                }
            }
            self.save()?;
        }

        let mut changes = if creating { Map::new() } else { fields };
        if replace_photos || !ready.is_empty() {
            changes.insert("photosId".into(), json!(linked));
        }
        if !changes.is_empty() {
            self.stage("Сохраняю изменения в карточке…", None)?;
            let updated = cms
                .update_program(
                    self.store,
                    &kind,
                    id,
                    Update {
                        base: base.clone(),
                        changes,
                    },
                )
                .await
                .and_then(|value| {
                    value
                        .as_object()
                        .cloned()
                        .ok_or_else(|| Error::upstream("Админка не вернула карточку"))
                });
            match updated {
                Ok(updated) => {
                    base = updated;
                    self.state.attached_photos = ready.len();
                    for photo in &ready {
                        self.state.photo_results.entry(photo.url.clone()).or_default().attached = true;
                    }
                    self.state.completed_steps += 1;
                }
                Err(error) => {
                    self.issue(
                        "Не удалось подтвердить сохранение изменений карточки.",
                        error,
                    );
                    if replace_photos {
                        self.state
                            .details
                            .push("Не удалось подтвердить обновление подборки в карточке.".into());
                    }
                    missed.extend(ready);
                    self.record_missing_photos(missed);
                    if !operations.is_empty() {
                        self.state
                            .details
                            .push("Дополнительные правки не отправлены.".into());
                    }
                    return self.finish(Some(base));
                }
            }
            self.save()?;
        }
        self.record_missing_photos(missed);
        for operation in operations {
            let (result, message) = match operation {
                Operation::Photo { id, update } => {
                    self.stage("Сохраняю подписи к фото…", None)?;
                    (
                        cms.update_photo(self.store, id, update).await,
                        "Не удалось сохранить изменения подписей к фото.",
                    )
                }
                Operation::Section {
                    id: section,
                    update,
                } => {
                    let (stage, message) = if kind == "tour" {
                        (
                            "Обновляю расписание…",
                            "Не удалось сохранить изменения расписания.",
                        )
                    } else {
                        (
                            "Обновляю маршрут…",
                            "Не удалось сохранить изменения маршрута.",
                        )
                    };
                    self.stage(stage, None)?;
                    (
                        cms.update_program_section(self.store, &kind, id, section, update)
                            .await,
                        message,
                    )
                }
            };
            match result {
                Ok(_) => self.state.completed_steps += 1,
                Err(error) => self.issue(message, error),
            }
            self.save()?;
        }
        self.finish(Some(base))
    }

    async fn prepare_photo(
        &mut self,
        cms: &Cms,
        photo: &Photo,
        cover: Option<&str>,
        position: String,
    ) -> Result<Option<u64>> {
        let file_title = cover.unwrap_or(&photo.file_title);
        let entry = self.state.photo_results.entry(photo.url.clone()).or_default();
        let existing = entry.id;
        let key = *entry.upload_key.get_or_insert_with(Uuid::new_v4);
        self.save()?;
        let uploaded = async {
            if let Some(id) = existing {
                return cms.photo(id).await;
            }
            if let Some(remote) = cms.resume_photo_upload(self.store, key).await? {
                return Ok(remote);
            }
            let bytes = if let Some(id) = photo.enhancement_id {
                crate::photos::read_enhanced_photo(self.data, id).await?
            } else {
                crate::photos::download_for_cms(&photo.url, photo.thumbnail.as_deref(), false).await?
            };
            cms.upload_submission_photo(self.store, file_title, bytes, key).await
        }.await;
        let remote = match uploaded {
            Ok(remote) => remote,
            Err(error) => {
                eprintln!("Фото для карточки {}: {}", self.id, error.1);
                return Ok(None);
            }
        };
        let Some((id, base)) = remote
            .get("id")
            .and_then(cms::id_value)
            .zip(remote.as_object().cloned())
        else {
            return Ok(None);
        };
        if !self.state.uploaded_photo_ids.contains(&id) {
            self.state.uploaded_photo_ids.push(id);
        }
        self.state.photo_results.entry(photo.url.clone()).or_default().id = Some(id);
        self.stage("Сохраняю подпись к фотографии…", Some(position))?;
        let title = cover.unwrap_or(&photo.title);
        let source_public = if photo.credit.is_empty() {
            title.into()
        } else {
            format!("{title} – {}", photo.credit)
        };
        let changes = Map::from_iter([
            (
                "meta".into(),
                json!({"title":title,"alt":title,"source":photo.source,"sourcePublic":source_public}),
            ),
            ("isActive".into(), json!(true)),
        ]);
        if let Err(error) = cms
            .update_photo(self.store, id, Update { base, changes })
            .await
        {
            eprintln!("Подпись фото для карточки {}: {}", self.id, error.1);
            return Ok(None);
        }
        Ok(Some(id))
    }

    async fn legacy_photos(&self, cms: &Cms) -> Vec<Value> {
        let mut photos = Vec::new();
        let known = &self.state.uploaded_photo_ids;
        // A create response may have been lost. Only reuse missing IDs between
        // confirmed uploads when the returned file also matches an uncertain audit.
        let ids = match (known.iter().min(), known.iter().max()) {
            (Some(min), Some(max)) if max - min < 24 => (*min..=*max).collect(),
            _ => known.clone(),
        };
        for id in ids {
            if let Ok(photo) = cms.photo(id).await
                && (known.contains(&id) || self.has_legacy_upload_audit(&photo))
            {
                photos.push(photo);
            }
        }
        photos
    }

    fn has_legacy_upload_audit(&self, photo: &Value) -> bool {
        let Some(src) = photo["src"].as_str() else { return false };
        let Ok(connection) = self.store.connection() else { return false };
        connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM writes WHERE target=?1 AND status='uncertain'
                 AND json_extract(expected_json,'$.uploadKey') IS NULL)",
            [format!("photo/{src}")],
            |row| row.get::<_, bool>(0),
        ).unwrap_or(false)
    }

    fn record_missing_photos(&mut self, photos: Vec<&Photo>) {
        if photos.is_empty() {
            return;
        }
        let mut names = Vec::new();
        for photo in &photos {
            if !photo.label.is_empty() && !names.contains(&photo.label.as_str()) {
                names.push(photo.label.as_str());
            }
        }
        let examples = names
            .iter()
            .take(3)
            .map(|name| format!("«{name}»"))
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if examples.is_empty() {
            String::new()
        } else {
            let more = if names.len() > 3 {
                " и другие"
            } else {
                ""
            };
            format!(" — {examples}{more}")
        };
        self.state.details.push(format!(
            "Не удалось прикрепить {} фото{suffix}.",
            photos.len()
        ));
    }
}

fn legacy_photo_id(available: &[Value], photo: &Photo) -> Option<u64> {
    let stem = crate::photos::editorial_photo_stem(&photo.file_title);
    let mut matching = available.iter().filter(|item| {
        let source = item["meta"]["source"].as_str().unwrap_or_default();
        (!photo.source.is_empty() && source == photo.source)
            || (source.is_empty() && item["src"].as_str()
                .and_then(|src| src.rsplit('/').next()?.rsplit_once('.')?.0.rsplit_once('-'))
                .is_some_and(|(name, suffix)| name == stem && suffix.len() == 8
                    && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())))
    });
    let id = cms::id_value(&matching.next()?["id"])?;
    matching.next().is_none().then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_retry_recovers_an_uploaded_photo_without_a_caption() {
        let photo: Photo = serde_json::from_value(json!({
            "url":"https://upload.wikimedia.org/photo.jpg",
            "title":"Водопад Тобот", "fileTitle":"Водопад Тобот в каньоне",
            "source":"https://commons.wikimedia.org/wiki/File:Photo.jpg",
            "credit":"", "label":"Водопад Тобот"
        })).unwrap();
        let registered = json!({"id":13,"src":"/upload/img/photos/vodopad-tobot-v-kanone-519166f5.jpg","meta":{}});
        let other = json!({"id":14,"src":"/upload/img/photos/vodopad-tobot-v-kanone-zimoy-519166f5.jpg","meta":{}});
        assert_eq!(legacy_photo_id(&[registered.clone(), other], &photo), Some(13));
        assert_eq!(legacy_photo_id(&[registered.clone(), registered], &photo), None);
    }
}

fn existing_attachments(base: &Map<String, Value>) -> Vec<Attachment> {
    base.get("photosId")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|photo| {
            let id = photo
                .get("id")
                .and_then(cms::id_value)
                .filter(|id| *id > 0)?;
            Some(Attachment {
                id,
                is_show_on_page: photo["isShowOnPage"].as_bool().unwrap_or(true),
            })
        })
        .collect()
}

fn normalized_text(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn excursion_format(text: &str) -> Option<&'static str> {
    let text = text.to_lowercase();
    if [
        "автобусно-пешеходн",
        "автобусно‑пешеходн",
        "автобусно–пешеходн",
    ]
    .iter()
    .any(|pattern| text.contains(pattern))
    {
        Some("автобусно-пешеходные экскурсии")
    } else if text.contains("автобусн") {
        Some("автобусные экскурсии")
    } else if ["пешеходн", "пешая", "пешае", "пешаю", "пешие"]
        .iter()
        .any(|pattern| text.contains(pattern))
    {
        Some("пешеходные экскурсии")
    } else if text.contains("теплоходн") {
        Some("теплоходные экскурсии")
    } else {
        None
    }
}

async fn excursion_cover_type(cms: &Cms, program: &Value) -> String {
    if let Some(format) = excursion_format(&normalized_text(&program["name"])) {
        return format.into();
    }
    let catalog = cms.assistant_catalog("excursion").await.unwrap_or_default();
    let name = |key: &str, id: &str| {
        let id = cms::id_value(&program[id])?;
        catalog[key]
            .as_array()?
            .iter()
            .find(|row| cms::id_value(&row["id"]) == Some(id))
            .and_then(|row| row.get("name"))
    };
    let category = name("pages", "pageId")
        .map(normalized_text)
        .unwrap_or_default();
    let kind = normalized_text(
        name("excursionTypes", "excursionTypeId").unwrap_or(&program["excursionType"]["name"]),
    )
    .to_lowercase();
    if let Some(format) = [
        &category,
        &kind,
        &normalized_text(&program["seo"]["h1"]),
        &normalized_text(&program["seo"]["title"]),
    ]
    .into_iter()
    .find_map(|value| excursion_format(value))
    {
        return format.into();
    }
    if kind.is_empty() || kind.contains("экскурси") {
        return if kind.is_empty() {
            "экскурсии".into()
        } else {
            kind
        };
    }
    if kind.chars().all(|ch| matches!(ch, 'а'..='я' | 'ё' | '-')) {
        if let Some(stem) = kind.strip_suffix("ая") {
            return format!("{stem}ые экскурсии");
        }
        if let Some(stem) = kind.strip_suffix("яя") {
            return format!("{stem}ие экскурсии");
        }
    }
    kind
}
