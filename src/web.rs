use crate::{
    agents::{Agents, Setting, Start, Task},
    apiprov,
    cms::{self, Cms, Confirm, Credentials, Update},
    error::{Error, Result},
    materials,
    photo_review,
    photos,
    program_reply,
    program_submission,
    scenarios::{RunOptions, ScenarioInput, Scenarios, ScheduleInput},
    store::{DraftInput, Store},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    net::SocketAddr,
    path::{Path as FsPath, PathBuf},
    sync::Arc,
};
use tokio_stream::wrappers::WatchStream;
use tower_http::services::{ServeDir, ServeFile};

#[derive(Clone)]
struct App {
    store: Arc<Store>,
    cms: Arc<Cms>,
    agents: Arc<Agents>,
    scenarios: Arc<Scenarios>,
    photo_jobs: Arc<crate::program_photos::Jobs>,
    editorial_photo_jobs: Arc<crate::program_photos::EditorialJobs>,
    data: PathBuf,
    port: u16,
}

pub async fn serve() -> Result<()> {
    let data = absolute(
        std::env::var_os("PROGULKI_DATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| "data".into()),
    )?;
    create_data_dir(&data)?;
    std::fs::create_dir_all(data.join("images")).map_err(Error::internal)?;
    let address = std::env::var("PROGULKI_BIND")
        .unwrap_or_else(|_| "127.0.0.1:4310".into())
        .parse::<SocketAddr>()
        .map_err(|_| Error::bad("Неверный адрес PROGULKI_BIND"))?;
    let distribution = std::env::var_os("PROGULKI_WEB")
        .map(PathBuf::from)
        .unwrap_or_else(|| "web/dist".into());
    if !distribution.join("index.html").is_file() {
        return Err(Error::bad(
            "Сначала соберите интерфейс командой npm --prefix web run build",
        ));
    }
    let store = Arc::new(Store::open(&data.join("progulki.sqlite3"))?);
    let cms = Arc::new(Cms::new()?);
    let agents = Arc::new(
        Agents::new(data.join("agents"), Arc::clone(&store))
            .with_local_api(format!("http://127.0.0.1:{}/api", address.port())),
    );
    let scenarios = Arc::new(Scenarios::new(
        Arc::clone(&store),
        Arc::clone(&agents),
        Arc::clone(&cms),
        data.clone(),
    ));
    scenarios.recover()?;
    scenarios.spawn_scheduler();
    let app = App {
        store: Arc::clone(&store),
        cms,
        agents,
        scenarios,
        photo_jobs: Arc::default(),
        editorial_photo_jobs: Arc::default(),
        data: data.clone(),
        port: address.port(),
    };
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(Error::internal)?;
    program_submission::recover(&store)?;
    println!("Прогулки · http://127.0.0.1:{}", address.port());
    axum::serve(listener, router(app, distribution))
        .await
        .map_err(Error::internal)
}

fn router(app: App, distribution: PathBuf) -> Router {
    let api = Router::new()
        .route("/status", get(status))
        .route("/cms/session", post(connect).delete(disconnect))
        .route("/cms/programs/{kind}", get(catalog))
        .route(
            "/cms/programs/{kind}/{id}",
            get(program).patch(update_program).delete(delete_program),
        )
        .route(
            "/cms/programs/{kind}/{id}/refresh-page",
            post(refresh_program_page),
        )
        .route(
            "/cms/programs/{kind}/{parent}/sections/{id}",
            get(program_section).patch(update_program_section),
        )
        .route(
            "/cms/tours/{parent}/schedules/{id}/details",
            get(tour_schedule_details),
        )
        .route("/cms/programs/create/{draft}", post(create_program))
        .route(
            "/cms/assistant/programs/{kind}",
            get(assistant_catalog).post(assistant_create_program),
        )
        .route(
            "/cms/assistant/excursions/{id}/routes",
            post(assistant_create_route),
        )
        .route("/cms/assistant/photos", post(assistant_import_photo))
        .route(
            "/cms/assistant/program-submissions/{id}",
            post(start_program_submission).get(program_submission_status),
        )
        .route("/assistant/document", post(assistant_document))
        .route("/cms/pages", get(pages))
        .route("/cms/articles", get(articles))
        .route("/cms/articles/options", get(article_options))
        .route("/cms/articles/{id}", get(article))
        .route("/cms/articles/create/{draft}", post(create_article))
        .route("/cms/changes", get(writes))
        .route("/cms/photos", get(gallery))
        .route("/cms/photos/{id}", get(photo).patch(update_photo))
        .route("/cms/photos/upload/{section}", post(upload_cms))
        .route("/photos/search", get(photo_search))
        .route("/photos/review", post(photo_review_handler))
        .route("/photos/enhance", post(enhance_photo))
        .route("/photos/program-selection", post(program_photo_selection))
        .route("/photos/program-selection/jobs/{id}", post(start_program_photo_job).get(program_photo_job))
        .route("/photos/editorial-selection/jobs/{id}", post(start_editorial_photo_job).get(editorial_photo_job))
        .route("/photos/local", post(upload_local))
        .route("/drafts", get(drafts).post(new_draft))
        .route(
            "/drafts/{id}",
            get(draft).put(save_draft).delete(delete_draft),
        )
        .route("/drafts/{id}/history", get(history))
        .route("/materials/brief", post(import_brief))
        .route("/materials/report", post(report))
        .route("/materials/sources", post(source_check))
        .route("/materials/preview", post(preview_html))
        .route("/agents", get(agents))
        .route("/mcp/settings", get(mcp_settings).put(mcp_save))
        .route("/agents/api/settings", get(api_settings).put(api_save))
        .route("/agents/api/models", get(api_models))
        .route("/agents/program-reply/validate", post(validate_program_reply))
        .route("/agents/{agent}/models", get(agent_models))
        .route("/agents/sessions", post(agent_start))
        .route("/agents/sessions/{id}/events", get(agent_events))
        .route("/agents/sessions/{id}/options", post(agent_options))
        .route("/agents/sessions/{id}/prompt", post(agent_prompt))
        .route("/agents/sessions/{id}/cancel", post(agent_cancel))
        .route("/agents/sessions/{id}", get(agent_snapshot).delete(agent_close))
        .route("/scenarios", get(scenario_list).post(scenario_new))
        .route("/scenarios/nodes", get(scenario_nodes))
        .route("/scenarios/templates", get(scenario_templates))
        .route("/scenarios/validate", post(scenario_validate))
        .route(
            "/scenarios/{id}",
            get(scenario_get).put(scenario_save).delete(scenario_delete),
        )
        .route("/scenarios/{id}/run", post(run_start))
        .route("/scenarios/{id}/schedule", post(scenario_schedule))
        .route("/runs", get(run_list))
        .route("/runs/{id}", get(run_get))
        .route("/runs/{id}/history", get(run_history_steps))
        .route("/runs/{id}/history/{seq}", get(run_history_step))
        .route("/runs/{id}/events", get(run_events))
        .route("/runs/{id}/cancel", post(run_cancel))
        .route("/runs/{id}/approve", post(run_approve))
        .route("/runs/{id}/steps/{node}/retry", post(run_retry))
        .route("/runs/{id}/files/{name}", get(run_file))
        .fallback(|| async { Error::missing("Маршрут не найден") })
        .layer(DefaultBodyLimit::max(6 * 1024 * 1024))
        .layer(middleware::from_fn(api_guard));
    Router::new()
        .nest("/api", api)
        .nest_service("/media", ServeDir::new(app.data.join("images")))
        .fallback_service(
            ServeDir::new(&distribution)
                .not_found_service(ServeFile::new(distribution.join("index.html"))),
        )
        .layer(middleware::from_fn_with_state(app.port, host_guard))
        .with_state(app)
}

async fn host_guard(State(port): State<u16>, request: Request, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if host != format!("127.0.0.1:{port}") && host != format!("localhost:{port}") {
        return Error::blocked("Откройте приложение через локальный адрес").into_response();
    }
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(header::CONTENT_SECURITY_POLICY,HeaderValue::from_static(
        "default-src 'self'; img-src 'self' https: data:; style-src 'self' 'unsafe-inline'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
    ));
    response
}

async fn api_guard(request: Request, next: Next) -> Response {
    let headers = request.headers();
    if let Some(origin) = headers.get(header::ORIGIN) {
        let host = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if origin.to_str().ok() != Some(format!("http://{host}").as_str()) {
            return Error::blocked("Запрос должен исходить из локального редактора")
                .into_response();
        }
    }
    if !matches!(*request.method(), Method::GET | Method::HEAD)
        && headers
            .get("x-progulki-request")
            .and_then(|v| v.to_str().ok())
            != Some("1")
    {
        return Error::blocked("Запрос должен исходить из локального редактора").into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn mcp_settings(State(app): State<App>) -> Json<Value> {
    Json(crate::mcp::public(&crate::mcp::settings(&app.store)))
}

async fn mcp_save(State(app): State<App>, Json(input): Json<crate::mcp::Settings>) -> Result<Json<Value>> {
    Ok(Json(crate::mcp::save(&app.store, input)?))
}

async fn status(State(app): State<App>) -> Json<Value> {
    Json(app.cms.capabilities().await)
}

async fn connect(State(app): State<App>, Json(input): Json<Credentials>) -> Result<StatusCode> {
    app.cms.connect(input).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn disconnect(State(app): State<App>) -> StatusCode {
    app.cms.disconnect().await;
    StatusCode::NO_CONTENT
}

async fn catalog(State(app): State<App>, Path(kind): Path<String>) -> Result<Json<Value>> {
    cms::validate_program(&kind)?;
    Ok(Json(app.cms.list(&kind).await?))
}

async fn program(
    State(app): State<App>,
    Path((kind, id)): Path<(String, u64)>,
) -> Result<Json<Value>> {
    Ok(Json(app.cms.program(&kind, id).await?))
}

async fn update_program(
    State(app): State<App>,
    Path((kind, id)): Path<(String, u64)>,
    Json(input): Json<Update>,
) -> Result<Json<Value>> {
    Ok(Json(
        app.cms.update_program(&app.store, &kind, id, input).await?,
    ))
}

async fn program_section(
    State(app): State<App>,
    Path((kind, parent, id)): Path<(String, u64, u64)>,
) -> Result<Json<Value>> {
    Ok(Json(app.cms.program_section(&kind, parent, id).await?))
}

async fn update_program_section(
    State(app): State<App>,
    Path((kind, parent, id)): Path<(String, u64, u64)>,
    Json(input): Json<Update>,
) -> Result<Json<Value>> {
    Ok(Json(
        app.cms
            .update_program_section(&app.store, &kind, parent, id, input)
            .await?,
    ))
}

async fn tour_schedule_details(
    State(app): State<App>,
    Path((parent, id)): Path<(u64, u64)>,
) -> Result<Json<Value>> {
    Ok(Json(app.cms.tour_schedule_details(parent, id).await?))
}

async fn create_program(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Value>> {
    Ok(Json(
        app.cms
            .create_program(&app.store, app.store.get(&id)?)
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssistantCreate {
    request_id: uuid::Uuid,
    fields: serde_json::Map<String, Value>,
}

async fn assistant_catalog(
    State(app): State<App>,
    Path(kind): Path<String>,
) -> Result<Json<Value>> {
    Ok(Json(app.cms.assistant_catalog(&kind).await?))
}

async fn assistant_create_program(
    State(app): State<App>,
    Path(kind): Path<String>,
    Json(input): Json<AssistantCreate>,
) -> Result<Json<Value>> {
    let title = input
        .fields
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(Json(
        app.cms
            .create_program_fields(
                &app.store,
                &kind,
                &input.request_id.to_string(),
                title,
                &input.fields,
            )
            .await?,
    ))
}

async fn assistant_create_route(
    State(app): State<App>,
    Path(id): Path<u64>,
    Json(input): Json<AssistantCreate>,
) -> Result<Json<Value>> {
    Ok(Json(
        app.cms
            .create_excursion_route(&app.store, id, &input.request_id.to_string(), input.fields)
            .await?,
    ))
}

#[derive(Deserialize)]
struct AssistantPhoto {
    url: String,
    title: String,
    thumbnail: Option<String>,
}

async fn assistant_import_photo(
    State(app): State<App>,
    Json(input): Json<AssistantPhoto>,
) -> Result<Json<Value>> {
    Ok(Json(
        app.cms
            .import_photo(&app.store, &input.url, input.thumbnail.as_deref(), &input.title)
            .await?,
    ))
}

async fn start_program_submission(
    State(app): State<App>,
    Path(id): Path<uuid::Uuid>,
    Json(input): Json<program_submission::Submission>,
) -> Result<Json<program_submission::Progress>> {
    Ok(Json(program_submission::start(app.store, app.cms, app.data, id, input).await?))
}

async fn program_submission_status(
    State(app): State<App>,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<program_submission::Progress>> {
    Ok(Json(program_submission::status(&app.store, id)?))
}

async fn assistant_document(multipart: Multipart) -> Result<Json<Value>> {
    let (name, bytes) = file(multipart).await?;
    let text = materials::tour_document(&name, bytes).await?;
    Ok(Json(json!({"name":name,"text":text})))
}

async fn refresh_program_page(
    State(app): State<App>,
    Path((kind, id)): Path<(String, u64)>,
    Json(input): Json<Confirm>,
) -> Result<StatusCode> {
    app.cms
        .refresh_program_page(&app.store, &kind, id, input)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_program(
    State(app): State<App>,
    Path((kind, id)): Path<(String, u64)>,
    Json(input): Json<Confirm>,
) -> Result<StatusCode> {
    app.cms.delete_program(&app.store, &kind, id, input).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn pages(State(app): State<App>) -> Result<Json<Value>> {
    Ok(Json(app.cms.pages().await?))
}
async fn articles(State(app): State<App>) -> Result<Json<Value>> {
    Ok(Json(app.cms.list("page").await?))
}
async fn article_options(State(app): State<App>) -> Result<Json<Value>> {
    Ok(Json(app.cms.article_fields().await?))
}
async fn article(State(app): State<App>, Path(id): Path<u64>) -> Result<Json<Value>> {
    Ok(Json(app.cms.get("page", id, json!([])).await?))
}

async fn create_article(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Value>> {
    Ok(Json(
        app.cms
            .create_article(&app.store, app.store.get(&id)?)
            .await?,
    ))
}

async fn writes(State(app): State<App>) -> Result<Json<Value>> {
    Ok(Json(json!(app.store.writes()?)))
}

#[derive(Deserialize)]
struct GalleryQuery {
    page: Option<u32>,
    q: Option<String>,
}

async fn gallery(State(app): State<App>, Query(query): Query<GalleryQuery>) -> Result<Json<Value>> {
    Ok(Json(
        app.cms
            .gallery(
                query.page.unwrap_or(1),
                query.q.as_deref().unwrap_or_default(),
            )
            .await?,
    ))
}

async fn photo(State(app): State<App>, Path(id): Path<u64>) -> Result<Json<Value>> {
    Ok(Json(app.cms.photo(id).await?))
}
async fn update_photo(
    State(app): State<App>,
    Path(id): Path<u64>,
    Json(input): Json<Update>,
) -> Result<Json<Value>> {
    Ok(Json(app.cms.update_photo(&app.store, id, input).await?))
}

async fn upload_cms(
    State(app): State<App>,
    Path(section): Path<String>,
    multipart: Multipart,
) -> Result<Json<Value>> {
    let (filename, bytes) = file(multipart).await?;
    Ok(Json(
        app.cms
            .upload_photo(&app.store, &section, &filename, bytes)
            .await?,
    ))
}

async fn upload_local(State(app): State<App>, multipart: Multipart) -> Result<Json<Value>> {
    let (name, bytes) = file(multipart).await?;
    Ok(Json(photos::save_local(&app.data, &name, bytes).await?))
}

#[derive(Deserialize)]
struct PhotoQuery {
    q: String,
    platform: String,
    source: Option<String>,
    page: Option<u32>,
}

async fn photo_search(Query(query): Query<PhotoQuery>) -> Result<Json<Value>> {
    let page = photos::search_page(
        &query.q,
        &query.platform,
        query.source.as_deref().unwrap_or("commons"),
        query.page.unwrap_or(1),
    )
    .await?;
    Ok(Json(if query.page.is_some() { json!(page) } else { json!(page.photos) }))
}

#[derive(Deserialize)]
struct ReviewInput {
    #[serde(default)]
    query: String,
    #[serde(default)]
    photos: Vec<photo_review::ReviewPhoto>,
    #[serde(default)]
    season: photo_review::Season,
}

/// Визуальная проверка кадров: модель подтверждает, что на фото нужное место.
async fn photo_review_handler(
    State(app): State<App>,
    Json(input): Json<ReviewInput>,
) -> Result<Json<Value>> {
    Ok(Json(
        photo_review::review(&app.agents, &input.query, input.season, &input.photos).await?,
    ))
}

#[derive(Deserialize)]
struct PhotoEnhancement {
    url: String,
    thumbnail: Option<String>,
}

async fn enhance_photo(State(app): State<App>, Json(input): Json<PhotoEnhancement>) -> Result<Json<Value>> {
    let id = photos::enhance_for_cms(&app.data, &input.url, input.thumbnail.as_deref()).await?;
    Ok(Json(json!({"id":id})))
}

async fn program_photo_selection(
    State(app): State<App>,
    Json(input): Json<crate::program_photos::Request>,
) -> Result<Json<crate::program_photos::Selection>> {
    Ok(Json(crate::program_photos::select(&app.agents, input).await?))
}

async fn start_program_photo_job(
    State(app): State<App>,
    Path(id): Path<uuid::Uuid>,
    Json(input): Json<crate::program_photos::Request>,
) -> Result<StatusCode> {
    app.photo_jobs.start(id, app.agents, input).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn program_photo_job(State(app): State<App>, Path(id): Path<uuid::Uuid>) -> Result<Json<Value>> {
    Ok(Json(app.photo_jobs.status(id).await?))
}

async fn start_editorial_photo_job(
    State(app): State<App>,
    Path(id): Path<uuid::Uuid>,
    Json(input): Json<crate::program_photos::EditorialRequest>,
) -> Result<StatusCode> {
    app.editorial_photo_jobs.start(id, app.agents, app.store, input).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn editorial_photo_job(State(app): State<App>, Path(id): Path<uuid::Uuid>) -> Result<Json<Value>> {
    Ok(Json(app.editorial_photo_jobs.status(&app.store, id).await?))
}
#[derive(Deserialize)]
struct DraftQuery {
    kind: Option<String>,
}

async fn drafts(State(app): State<App>, Query(query): Query<DraftQuery>) -> Result<Json<Value>> {
    Ok(Json(json!(app.store.list(query.kind.as_deref())?)))
}
async fn draft(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Value>> {
    Ok(Json(json!(app.store.get(&id)?)))
}
async fn new_draft(State(app): State<App>, Json(input): Json<DraftInput>) -> Result<Json<Value>> {
    Ok(Json(json!(app.store.save(None, input)?)))
}
async fn save_draft(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<DraftInput>,
) -> Result<Json<Value>> {
    Ok(Json(json!(app.store.save(Some(&id), input)?)))
}

#[derive(Deserialize)]
struct Revision {
    revision: i64,
}

async fn delete_draft(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<Revision>,
) -> Result<StatusCode> {
    app.store.delete(&id, query.revision)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn history(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Value>> {
    Ok(Json(json!(app.store.history(&id)?)))
}

async fn import_brief(multipart: Multipart) -> Result<Json<Value>> {
    let (filename, bytes) = file(multipart).await?;
    Ok(Json(
        tokio::task::spawn_blocking(move || materials::brief(&filename, bytes))
            .await
            .map_err(Error::internal)??,
    ))
}

async fn report(Json(input): Json<Value>) -> Result<Json<Value>> {
    if input["content"]
        .as_str()
        .is_some_and(|text| text.len() > 350_000)
    {
        return Err(Error::bad("Текст слишком большой для отчёта"));
    }
    Ok(Json(materials::report(&input)))
}

#[derive(Deserialize)]
struct Html {
    content: String,
}

async fn preview_html(Json(input): Json<Html>) -> Json<Value> {
    Json(json!({"html":materials::sanitize_html(&input.content)}))
}

async fn agents(State(app): State<App>) -> Json<Value> {
    Json(app.agents.providers())
}

async fn agent_models(State(app): State<App>, Path(agent): Path<String>) -> Result<Json<Value>> {
    Ok(Json(app.agents.models(agent).await?))
}

/// Настройки провайдера по API-токену: токен в ответ не попадает.
async fn api_settings(State(app): State<App>) -> Json<Value> {
    Json(json!(apiprov::view(&app.store)))
}

async fn api_save(
    State(app): State<App>,
    Json(input): Json<apiprov::Update>,
) -> Result<Json<Value>> {
    Ok(Json(json!(apiprov::save(&app.store, input)?)))
}

async fn api_models(State(app): State<App>) -> Result<Json<Value>> {
    let config = apiprov::config(&app.store);
    let token = apiprov::token(&app.store)
        .ok_or_else(|| Error::bad("Сначала сохраните API-токен, затем загрузите список моделей"))?;
    let models = apiprov::models(&config, &token).await?;
    apiprov::save(
        &app.store,
        apiprov::Update {
            base_url: None,
            model: None,
            models: Some(models.clone()),
            filter: None,
            token: None,
            clear_token: false,
        },
    )?;
    Ok(Json(json!({"models": models})))
}
async fn agent_start(State(app): State<App>, Json(input): Json<Start>) -> Result<Json<Value>> {
    Ok(Json(json!(app.agents.start(input).await?)))
}

#[derive(Deserialize)]
struct ProgramReplyInput {
    answer: String,
    action: Option<String>,
}

async fn validate_program_reply(Json(input): Json<ProgramReplyInput>) -> Result<Json<Value>> {
    program_reply::validate(&input.answer, input.action.as_deref())
        .map(Json)
        .map_err(|_| Error::bad("Старое предложение не удалось восстановить. Можно попросить Прогула подготовить его заново."))
}

async fn agent_snapshot(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Value>> {
    let events = app.agents.events(&id).await?;
    let snapshot = events.borrow().clone();
    Ok(Json(json!(snapshot)))
}

async fn agent_events(
    State(app): State<App>,
    Path(id): Path<String>,
) -> Result<Sse<impl futures_util::Stream<Item = std::result::Result<Event, Infallible>>>> {
    let events = WatchStream::new(app.agents.events(&id).await?).map(|view| {
        Ok(Event::default()
            .json_data(&view)
            .unwrap_or_else(|_| Event::default().data("{}")))
    });
    Ok(Sse::new(events).keep_alive(KeepAlive::default()))
}

async fn agent_options(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<Setting>,
) -> Result<StatusCode> {
    app.agents.set(&id, input).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn agent_prompt(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<Task>,
) -> Result<StatusCode> {
    app.agents.generate(&id, input).await?;
    Ok(StatusCode::ACCEPTED)
}

async fn agent_cancel(State(app): State<App>, Path(id): Path<String>) -> Result<StatusCode> {
    app.agents.cancel(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn agent_close(State(app): State<App>, Path(id): Path<String>) -> Result<StatusCode> {
    app.agents.close(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn scenario_list(State(app): State<App>) -> Result<Json<Value>> {
    Ok(Json(json!(app.scenarios.list()?)))
}

async fn scenario_new(
    State(app): State<App>,
    Json(input): Json<ScenarioInput>,
) -> Result<Json<Value>> {
    Ok(Json(app.scenarios.create(input)?))
}

async fn scenario_nodes() -> Json<Value> {
    Json(Scenarios::registry())
}

async fn scenario_templates() -> Json<Value> {
    Json(Scenarios::templates())
}

async fn scenario_validate(
    State(app): State<App>,
    Json(input): Json<Value>,
) -> Response {
    match app.scenarios.validate_detailed(&input["graph"]) {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(body) => (StatusCode::BAD_REQUEST, Json(body)).into_response(),
    }
}

async fn scenario_get(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Value>> {
    Ok(Json(app.scenarios.get(&id)?))
}

async fn scenario_save(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<ScenarioInput>,
) -> Result<Json<Value>> {
    Ok(Json(app.scenarios.save(&id, input)?))
}

async fn scenario_delete(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<Revision>,
) -> Result<StatusCode> {
    app.scenarios.delete(&id, query.revision)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn run_start(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(options): Json<RunOptions>,
) -> Result<Json<Value>> {
    let run = app.scenarios.start(&id, options).await?;
    Ok(Json(json!({"runId": run})))
}

#[derive(Deserialize)]
struct RunQuery {
    scenario: Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
}

async fn run_list(State(app): State<App>, Query(query): Query<RunQuery>) -> Result<Json<Value>> {
    Ok(Json(json!(app.scenarios.runs(
        query.scenario.as_deref(),
        query.limit.unwrap_or(20),
        query.offset.unwrap_or_default()
    )?)))
}

async fn run_get(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Value>> {
    Ok(Json(app.scenarios.snapshot(&id)?))
}

async fn run_history_steps(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Value>> {
    Ok(Json(app.scenarios.history_steps(&id)?))
}

async fn run_history_step(State(app): State<App>, Path((id, seq)): Path<(String, i64)>) -> Result<Json<Value>> {
    Ok(Json(app.scenarios.history_step(&id, seq)?))
}

async fn run_events(
    State(app): State<App>,
    Path(id): Path<String>,
) -> Result<Sse<impl futures_util::Stream<Item = std::result::Result<Event, Infallible>>>> {
    let events = WatchStream::new(app.scenarios.events(&id).await?).map(|view| {
        Ok(Event::default()
            .json_data(&view)
            .unwrap_or_else(|_| Event::default().data("{}")))
    });
    Ok(Sse::new(events).keep_alive(KeepAlive::default()))
}

async fn run_cancel(State(app): State<App>, Path(id): Path<String>) -> Result<StatusCode> {
    app.scenarios.cancel(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Decision {
    decision: String,
    seq: Option<i64>,
}

async fn run_approve(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<Decision>,
) -> Result<Json<Value>> {
    app.scenarios.approve(&id, &input.decision, input.seq).await?;
    Ok(Json(app.scenarios.snapshot(&id)?))
}

async fn run_retry(
    State(app): State<App>,
    Path((id, node)): Path<(String, String)>,
) -> Result<Json<Value>> {
    let run = app.scenarios.retry(&id, &node).await?;
    Ok(Json(json!({"runId": run})))
}

async fn run_file(
    State(app): State<App>,
    Path((id, name)): Path<(String, String)>,
) -> Result<Response> {
    let (path, kind) = app.scenarios.file(&id, &name)?;
    let bytes = tokio::fs::read(&path).await.map_err(Error::internal)?;
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!(
            "attachment; filename=\"{}\"",
            name.replace('"', "")
        ))
        .map_err(Error::internal)?,
    );
    Ok(response)
}

async fn scenario_schedule(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<ScheduleInput>,
) -> Result<Json<Value>> {
    Ok(Json(app.scenarios.set_schedule(&id, input)?))
}

async fn file(mut multipart: Multipart) -> Result<(String, Vec<u8>)> {
    let field = multipart
        .next_field()
        .await
        .map_err(|_| Error::bad("Не удалось прочитать файл"))?
        .filter(|field| field.name() == Some("file"))
        .ok_or_else(|| Error::bad("Выберите файл"));
    let field = field?;
    let filename = field
        .file_name()
        .unwrap_or("file")
        .chars()
        .take(200)
        .collect();
    let bytes = field
        .bytes()
        .await
        .map_err(|_| Error::bad("Не удалось прочитать файл или превышен размер"))?;
    Ok((filename, bytes.to_vec()))
}

fn absolute(path: PathBuf) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(std::env::current_dir().map_err(Error::internal)?.join(path))
    }
}

fn create_data_dir(path: &FsPath) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(Error::internal)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(path).map_err(Error::internal)?;
    Ok(())
}

async fn source_check(Json(input): Json<Vec<String>>) -> Result<Json<Value>> {
    Ok(Json(json!(crate::sources::check(input).await?)))
}
