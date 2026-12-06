use crate::{
    apiprov,
    error::{Error, Result},
    materials, program_reply,
    store::Store,
};
use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, ErrorCode,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo,
        schema::{
            CancelNotification, ContentBlock, ImageContent, InitializeRequest, McpServer, NewSessionRequest, PromptRequest,
            RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
            SessionConfigOption, SessionConfigOptionValue, SessionConfigValueId, SessionId,
            SessionNotification, SessionUpdate, SetSessionConfigOptionRequest, StopReason,
            TextContent,
        },
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use uuid::Uuid;

const MAX_SESSIONS: usize = 6;
const OUTPUT_LIMIT: usize = 1_000_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const PROMPT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy)]
struct Profile {
    id: &'static str,
    name: &'static str,
    command: &'static str,
    override_key: &'static str,
    args: &'static [&'static str],
    /// Собственные каталоги настроек агента внутри его профиля.
    dirs: &'static [&'static str],
    /// Переменные, которыми агент заменяет XDG-пути.
    env: &'static [(&'static str, &'static str)],
}

/// Каталоги, которые нужны любому агенту, независимо от его идентификатора.
const SHARED_DIRS: &[&str] = &[".config", ".local/share", ".cache"];

const PROFILES: &[Profile] = &[
    Profile {
        id: "codex",
        name: "Codex",
        command: "codex-acp",
        override_key: "PROGULKI_CODEX_COMMAND",
        args: &[],
        dirs: &[".codex"],
        env: &[("CODEX_HOME", ".codex")],
    },
    Profile {
        id: "gemini",
        name: "Gemini",
        command: "gemini",
        override_key: "PROGULKI_GEMINI_COMMAND",
        args: &["--acp"],
        dirs: &[".gemini"],
        env: &[],
    },
];

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub id: String,
    pub agent: String,
    pub status: String,
    pub options: Vec<Value>,
    pub text: String,
    pub turn_model: Option<String>,
    pub error: Option<String>,
    pub auth_methods: Vec<String>,
}

#[derive(Clone)]
struct Session {
    tx: mpsc::Sender<Command>,
    state: watch::Sender<View>,
    started: std::time::Instant,
}

/// Освобождает место под новую сессию. Закрытые сессии убираются сразу. Если лимит
/// всё равно достигнут, закрывается самая давняя сессия, за которой никто не следит
/// и которая не пишет ответ: обычно это чат из закрытой или перезагруженной вкладки.
/// Такой чат при возврате сам откроет новую сессию.
fn make_room(sessions: &mut HashMap<String, Session>) -> Result<()> {
    sessions.retain(|_, session| !session.tx.is_closed());
    if sessions.len() < MAX_SESSIONS {
        return Ok(());
    }
    let idle = sessions
        .iter()
        .filter(|(_, session)| {
            session.state.receiver_count() == 0
                && !matches!(session.state.borrow().status.as_str(), "connecting" | "generating" | "stopping")
        })
        .min_by_key(|(_, session)| session.started)
        .map(|(id, _)| id.clone());
    let Some(id) = idle else {
        return Err(Error::conflict("Закройте одну из сессий ассистента"));
    };
    if let Some(session) = sessions.remove(&id) {
        let _ = session.tx.try_send(Command::Close);
    }
    Ok(())
}

struct CloseSessionOnDrop(mpsc::Sender<Command>);

impl Drop for CloseSessionOnDrop {
    fn drop(&mut self) {
        let _ = self.0.try_send(Command::Close);
    }
}

pub struct Agents {
    sessions: Mutex<HashMap<String, Session>>,
    home: PathBuf,
    store: Arc<Store>,
    /// Адрес локального API для встроенного MCP-сервера.
    local_api: Option<String>,
}

#[derive(Deserialize)]
pub struct Start {
    pub agent: String,
}

#[derive(Deserialize)]
pub struct Setting {
    pub id: String,
    pub value: String,
}

#[derive(Clone, Deserialize)]
pub struct Selection {
    pub agent: String,
    pub model: Option<String>,
}

#[derive(Deserialize)]
pub struct Task {
    pub kind: String,
    pub instruction: String,
    #[serde(default)]
    pub context: String,
}

enum Command {
    Set(Setting, bool, oneshot::Sender<Result<()>>),
    Prompt(Prompt, oneshot::Sender<Result<()>>),
    Cancel,
    Close,
}

struct Prompt {
    text: String,
    structured: bool,
    action: Option<String>,
    images: Vec<ImageContent>,
}

impl Prompt {
    fn new(kind: &str, instruction: &str, context: &str) -> Result<Self> {
        let structured = kind == "assistant";
        let action = if structured {
            serde_json::from_str::<Value>(context).ok()
                .and_then(|value| value["action"].as_str().map(str::to_owned))
        } else {
            None
        };
        Ok(Self {
            text: materials::prompt(kind, instruction, context)?,
            structured,
            action,
            images: vec![],
        })
    }

    fn validated(&self, raw: &str) -> std::result::Result<String, String> {
        if self.structured {
            program_reply::validate(raw, self.action.as_deref()).map(|value| value.to_string())
        } else {
            Ok(raw.to_owned())
        }
    }

    fn repair(&mut self, reason: &str) {
        self.text.push_str(&format!(
            "\n\nПредыдущий ответ не прошёл проверку JSON Schema. Причина: {reason}\nПовтори исходное задание и верни только один корректный JSON-объект по схеме выше. Сохрани подтверждённые сведения и не дополняй их догадками."
        ));
    }

    /// Возвращает true, если запрос завершён, либо готовит повтор с уточнением.
    fn finish(&mut self, state: &watch::Sender<View>, retried: bool) -> bool {
        let outcome = self.validated(&state.borrow().text);
        match outcome {
            Ok(text) => {
                state.send_modify(|view| {
                    if view.status == "stopping" {
                        view.status = "stopped".into();
                    } else {
                        view.text = text;
                        view.status = "done".into();
                    }
                });
            }
            Err(reason) if !retried && state.borrow().status != "stopping" => {
                self.repair(&reason);
                state.send_modify(|view| view.text.clear());
                return false;
            }
            Err(_) => {
                state.send_modify(|view| {
                    view.text.clear();
                    if view.status == "stopping" {
                        view.status = "stopped".into();
                    } else {
                        view.status = "ready".into();
                        view.error = Some("Прогул не смог подготовить результат. Попробуйте отправить задание ещё раз.".into());
                    }
                });
            }
        }
        true
    }
}

impl Profile {
    fn executable(self) -> Option<PathBuf> {
        let name = std::env::var_os(self.override_key)
            .map(PathBuf::from)
            .unwrap_or_else(|| self.command.into());
        if name.is_absolute() {
            return name.is_file().then_some(name);
        }
        std::env::var_os("PATH").and_then(|value| {
            std::env::split_paths(&value)
                .map(|dir| dir.join(&name))
                .find(|path| path.is_file())
        })
    }

    fn transport(self, path: &Path, home: &Path) -> Result<AcpAgent> {
        let path = path
            .to_str()
            .ok_or_else(|| Error::bad("Не удалось найти программу для подключения Прогула"))?;
        let app_home = home
            .to_str()
            .ok_or_else(|| Error::internal("Invalid agent home"))?;
        let search_path =
            std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
        let lang = std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".into());
        // Keep the agent's login profile and discard the service's environment.
        let config = AcpAgentConfig::new("/usr/bin/env")
            .arg("-i")
            .arg(format!("PATH={search_path}"))
            .arg(format!("LANG={lang}"))
            .arg(format!("HOME={app_home}"))
            .arg(format!("XDG_CONFIG_HOME={app_home}/.config"))
            .arg(format!("XDG_DATA_HOME={app_home}/.local/share"))
            .arg(format!("XDG_CACHE_HOME={app_home}/.cache"));
        // Переменные конкретного агента задаёт его профиль, а не общий список.
        let config = self.env.iter().fold(config, |config, (key, dir)| {
            config.arg(format!("{key}={app_home}/{dir}"))
        });
        let config = config.arg(path).args(self.args.iter().copied());
        Ok(AcpAgent::new(config))
    }
}

impl Agents {
    pub fn new(home: PathBuf, store: Arc<Store>) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            home,
            store,
            local_api: None,
        }
    }

    /// Включает встроенный MCP-сервер: агент будет обращаться к API приложения по этому адресу.
    pub fn with_local_api(mut self, url: String) -> Self {
        self.local_api = Some(url);
        self
    }

    pub fn providers(&self) -> Value {
        let mut list = PROFILES
            .iter()
            .map(|profile| {
                json!({
                    "id":profile.id,
                    "name":profile.name,
                    "onMac":profile.id == "codex" && codex_on_mac(),
                    "available":profile.executable().is_some(),
                    "preferred":self.store.preference(profile.id).unwrap_or_default()
                })
            })
            .collect::<Vec<_>>();
        // Второй способ работы с моделью: OpenAI-совместимый API без ACP-адаптера.
        let config = apiprov::config(&self.store);
        let settings = apiprov::view(&self.store);
        list.push(json!({
            "id":apiprov::AGENT_ID,
            "name":apiprov::AGENT_NAME,
            "api":true,
            "available":true,
            "onMac":false,
            "configured":settings.configured,
            "baseUrl":config.base_url,
            "models":config.models,
            "tokenSource":config.token_source,
            "preferred":config.model,
        }));
        json!(list)
    }

    pub async fn start(&self, input: Start) -> Result<View> {
        if input.agent == apiprov::AGENT_ID {
            return self.start_api().await;
        }
        let profile = PROFILES
            .iter()
            .find(|profile| profile.id == input.agent)
            .ok_or_else(|| Error::bad("Это подключение недоступно. Выберите другое в настройках"))?;
        let path = profile
            .executable()
            .ok_or_else(|| Error::bad("Это подключение пока недоступно. Выберите другое в настройках"))?;
        let mut sessions = self.sessions.lock().await;
        make_room(&mut sessions)?;
        let id = Uuid::new_v4().to_string();
        let view = View {
            id: id.clone(),
            agent: profile.id.into(),
            status: "connecting".into(),
            options: vec![],
            text: String::new(),
            turn_model: None,
            error: None,
            auth_methods: vec![],
        };
        let home = self.home.join(profile.id);
        let work = self.home.join("sessions").join(&id);
        for location in SHARED_DIRS.iter().chain(profile.dirs.iter()) {
            std::fs::create_dir_all(home.join(location)).map_err(Error::internal)?;
        }
        std::fs::create_dir_all(&work).map_err(Error::internal)?;
        let transport = profile.transport(&path, &home)?;
        // Мост к Codex на Mac сам задаёт список MCP-серверов: процессы из контейнера там не запустить.
        let mcp = if profile.id == "codex" && codex_on_mac() {
            Vec::new()
        } else {
            crate::mcp::session_servers(&crate::mcp::settings(&self.store), self.local_api.as_deref())
        };
        let (state, _) = watch::channel(view.clone());
        let (tx, rx) = mpsc::channel(16);
        sessions.insert(
            id,
            Session {
                tx,
                state: state.clone(),
                started: std::time::Instant::now(),
            },
        );
        let store = Arc::clone(&self.store);
        tokio::spawn(async move {
            run(transport, work.clone(), state, rx, store, mcp).await;
            if let Err(error) = tokio::fs::remove_dir_all(work).await {
                eprintln!(
                    "Не удалось очистить временную папку сессии: {}",
                    error.kind()
                );
            }
        });
        Ok(view)
    }

    /// Сессия провайдера по API-токену: без процесса ACP, ответ приходит по HTTP.
    async fn start_api(&self) -> Result<View> {
        let config = apiprov::config(&self.store);
        if apiprov::token(&self.store).is_none() {
            return Err(Error::bad(
                "Укажите API-токен в настройках ассистента, затем подключитесь снова",
            ));
        }
        if config.model.trim().is_empty() {
            return Err(Error::bad("Укажите идентификатор модели в настройках ассистента"));
        }
        let mut sessions = self.sessions.lock().await;
        make_room(&mut sessions)?;
        let id = Uuid::new_v4().to_string();
        let view = View {
            id: id.clone(),
            agent: apiprov::AGENT_ID.into(),
            status: "ready".into(),
            options: api_options(&config, &config.model),
            text: String::new(),
            turn_model: Some(config.model.clone()),
            error: None,
            auth_methods: vec![],
        };
        let (state, _) = watch::channel(view.clone());
        let (tx, rx) = mpsc::channel(16);
        sessions.insert(
            id,
            Session {
                tx,
                state: state.clone(),
                started: std::time::Instant::now(),
            },
        );
        let store = Arc::clone(&self.store);
        let model = config.model;
        tokio::spawn(async move {
            run_api(store, model, state, rx).await;
        });
        Ok(view)
    }

    async fn session(&self, id: &str) -> Result<Session> {
        self.sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| Error::missing("Связь с Прогулом прервалась. Подключите его снова в настройках"))
    }

    pub async fn events(&self, id: &str) -> Result<watch::Receiver<View>> {
        Ok(self.session(id).await?.state.subscribe())
    }

    pub async fn set(&self, id: &str, setting: Setting) -> Result<()> {
        self.set_model_option(id, setting, true).await
    }

    async fn set_model_option(&self, id: &str, setting: Setting, remember: bool) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.dispatch(id, Command::Set(setting, remember, tx)).await?;
        rx.await
            .map_err(|_| Error::conflict("Связь с Прогулом прервалась. Подключите его снова в настройках"))?
    }

    pub async fn generate(&self, id: &str, task: Task) -> Result<()> {
        let prompt = Prompt::new(&task.kind, &task.instruction, &task.context)?;
        self.send_prompt(id, prompt).await
    }

    async fn send_prompt(&self, id: &str, prompt: Prompt) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.dispatch(id, Command::Prompt(prompt, tx)).await?;
        rx.await
            .map_err(|_| Error::conflict("Связь с Прогулом прервалась. Подключите его снова в настройках"))?
    }

    pub async fn cancel(&self, id: &str) -> Result<()> {
        self.dispatch(id, Command::Cancel).await
    }

    pub async fn close(&self, id: &str) -> Result<()> {
        let mut sessions = self.sessions.lock().await;
        if let Some(session) = sessions.remove(id) {
            let _ = session.tx.try_send(Command::Close);
        }
        Ok(())
    }

    /// Один запрос к агенту без интерфейса: поднять сессию, дождаться ответа, закрыть.
    /// Используется узлом `agent` сценария.
    pub async fn models(&self, agent: String) -> Result<Value> {
        if agent == apiprov::AGENT_ID {
            let config = apiprov::config(&self.store);
            return Ok(api_options(&config, &config.model)
                .into_iter()
                .next()
                .unwrap_or(Value::Null));
        }
        let id = self.start(Start { agent }).await?.id;
        let outcome = async {
            let mut events = self.events(&id).await?;
            let view = wait_status(
                &mut events,
                REQUEST_TIMEOUT + Duration::from_secs(15),
                &["ready"],
            )
            .await?;
            Ok(view
                .options
                .into_iter()
                .find(is_model)
                .unwrap_or(Value::Null))
        }
        .await;
        self.close(&id).await.ok();
        outcome
    }

    pub async fn ask(
        &self,
        agent: &str,
        kind: &str,
        instruction: &str,
        context: &str,
        model: Option<&str>,
    ) -> Result<String> {
        if agent == apiprov::AGENT_ID {
            let config = apiprov::config(&self.store);
            let token = apiprov::token(&self.store).ok_or_else(|| {
                Error::bad("Укажите API-токен в настройках ассистента")
            })?;
            let model = model
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| config.model.clone());
            if model.trim().is_empty() {
                return Err(Error::bad("Укажите идентификатор модели в настройках ассистента"));
            }
            let mut prompt = Prompt::new(kind, instruction, context)?;
            let answer = apiprov::ask(&config, &token, &model, &prompt.text).await?;
            return match prompt.validated(&answer) {
                Ok(answer) => Ok(answer),
                Err(reason) => {
                    prompt.repair(&reason);
                    let answer = apiprov::ask(&config, &token, &model, &prompt.text).await?;
                    prompt.validated(&answer).map_err(Error::upstream)
                }
            };
        }
        let prompt = Prompt::new(kind, instruction, context)?;
        self.ask_acp(agent, model, prompt).await
    }

    pub async fn ask_vision(&self, selection: &Selection, text: &str, images: &[String], reasoning_effort: Option<&str>) -> Result<String> {
        let model = selection.model.as_deref().filter(|model| !model.trim().is_empty());
        if selection.agent == apiprov::AGENT_ID {
            let config = apiprov::config(&self.store);
            let token = apiprov::token(&self.store)
                .ok_or_else(|| Error::bad("Укажите API-токен выбранного подключения"))?;
            return apiprov::ask_vision(&config, &token, model.unwrap_or(&config.model), text, images, reasoning_effort).await;
        }
        let images = images.iter().map(|image| {
            let (mime, data) = image.strip_prefix("data:")
                .and_then(|image| image.split_once(";base64,"))
                .ok_or_else(|| Error::bad("Не удалось подготовить фото для проверки"))?;
            Ok(ImageContent::new(data, mime))
        }).collect::<Result<Vec<_>>>()?;
        self.ask_acp(&selection.agent, model, Prompt {
            text: text.into(), structured: false, action: None, images,
        }).await
    }

    async fn ask_acp(&self, agent: &str, model: Option<&str>, prompt: Prompt) -> Result<String> {
        let view = self
            .start(Start {
                agent: agent.to_owned(),
            })
            .await?;
        let id = view.id;
        let _close_on_drop = CloseSessionOnDrop(self.session(&id).await?.tx);
        let outcome = async {
            let mut events = self.events(&id).await?;
            let ready = wait_status(
                &mut events,
                REQUEST_TIMEOUT + Duration::from_secs(15),
                &["ready"],
            )
            .await?;
            if let Some(model) = model.filter(|value| !value.trim().is_empty())
                && current_model(&ready.options).as_deref() != Some(model)
            {
                let option = ready
                    .options
                    .iter()
                    .find(|option| is_model(option))
                    .and_then(|option| option["id"].as_str())
                    .ok_or_else(|| Error::bad("Агент не предоставил список моделей"))?;
                self.set_model_option(
                    &id,
                    Setting {
                        id: option.into(),
                        value: model.into(),
                    },
                    false,
                )
                .await?;
            }
            self.send_prompt(&id, prompt).await?;
            let view = wait_status(
                &mut events,
                PROMPT_TIMEOUT + Duration::from_secs(60),
                &["done", "stopped"],
            )
            .await?;
            if view.text.trim().is_empty() {
                return Err(Error::upstream("Агент вернул пустой ответ"));
            }
            Ok(view.text)
        }
        .await;
        self.close(&id).await.ok();
        outcome
    }

    async fn dispatch(&self, id: &str, command: Command) -> Result<()> {
        self.session(id)
            .await?
            .tx
            .try_send(command)
            .map_err(|_| Error::conflict("Прогул пока не может принять задание. Подождите немного или подключите его снова"))
    }
}

/// Ждёт у сессии один из статусов `accept` и возвращает снимок.
async fn wait_status(
    events: &mut watch::Receiver<View>,
    timeout: Duration,
    accept: &[&str],
) -> Result<View> {
    let wait = async {
        loop {
            let view = events.borrow().clone();
            if accept.contains(&view.status.as_str()) {
                return Ok(view);
            }
            if matches!(view.status.as_str(), "error" | "auth_required" | "closed")
                || view.error.is_some()
            {
                return Err(Error::upstream(
                    view.error
                        .unwrap_or_else(|| "Связь с Прогулом прервалась".into()),
                ));
            }
            if events.changed().await.is_err() {
                return Err(Error::conflict("Связь с Прогулом прервалась. Подключите его снова в настройках"));
            }
        }
    };
    tokio::time::timeout(timeout, wait)
        .await
        .map_err(|_| Error::upstream("Прогул не успел ответить. Попробуйте ещё раз"))?
}

fn codex_on_mac() -> bool {
    std::env::var("PROGULKI_CODEX_ON_MAC").as_deref() == Ok("1")
}

async fn run(
    transport: AcpAgent,
    work: PathBuf,
    state: watch::Sender<View>,
    mut rx: mpsc::Receiver<Command>,
    store: Arc<Store>,
    mcp: Vec<(String, Value)>,
) {
    let current = state.clone();
    let notification_state = state.clone();
    let flow = agent_client_protocol::Client.v1().name("Прогулки")
        .on_receive_notification(async move |message: SessionNotification, _connection| {
            match message.update {
                SessionUpdate::AgentMessageChunk(chunk) => {
                    if let ContentBlock::Text(text)=chunk.content {
                        notification_state.send_modify(|state| {
                            if matches!(state.status.as_str(),"generating" | "stopping") && state.text.len()+text.text.len()<=OUTPUT_LIMIT {
                                state.text.push_str(&text.text);
                            }
                        });
                    }
                }
                SessionUpdate::ConfigOptionUpdate(update) => {
                    notification_state.send_modify(|view| view.options=editable_options(update.config_options));
                }
                _=>{}
            }
            Ok(())
        }, agent_client_protocol::on_receive_notification!())
        .on_receive_request(async move |_request: RequestPermissionRequest, responder, _connection| {
            responder.respond(RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled))
        }, agent_client_protocol::on_receive_request!())
        .connect_with(transport, async move |connection: ConnectionTo<Agent>| {
            let initialized=tokio::time::timeout(REQUEST_TIMEOUT,
                connection.send_request(InitializeRequest::new(ProtocolVersion::V1)).block_task()).await;
            let init=match initialized {
                Ok(Ok(value))=>value,
                _=>{ failed(&current,"Не удалось подключить Прогула. Попробуйте ещё раз в настройках"); return Ok(()); }
            };
            if init.protocol_version!=ProtocolVersion::V1 {
                failed(&current,"Это подключение не подходит для Прогула. Выберите другое в настройках");
                return Ok(());
            }
            let methods=init.auth_methods.iter().filter_map(|method| serde_json::to_value(method).ok())
                .filter_map(|value| value["name"].as_str().map(str::to_owned)).collect::<Vec<_>>();
            current.send_modify(|view| view.auth_methods=methods);
            let capabilities=crate::mcp::Capabilities::from_initialize(&serde_json::to_value(&init).unwrap_or_default());
            let (servers,skipped)=crate::mcp::supported(mcp,capabilities);
            if !skipped.is_empty() {
                eprintln!("Прогул: агент не поддерживает HTTP/SSE MCP, пропущены серверы: {}",skipped.join(", "));
            }
            let servers=servers.into_iter().filter_map(|server| serde_json::from_value::<McpServer>(server).ok()).collect::<Vec<_>>();
            let opened=tokio::time::timeout(REQUEST_TIMEOUT,
                connection.send_request(NewSessionRequest::new(work).mcp_servers(servers)).block_task()).await;
            let response=match opened {
                Ok(Ok(value))=>value,
                Ok(Err(error)) if error.code == ErrorCode::AUTH_REQUIRED => {
                    auth_required(&current);
                    return Ok(());
                }
                _=>{ failed(&current,"Не удалось подключить Прогула. Проверьте, что вы вошли в аккаунт, или выберите другое подключение"); return Ok(()); }
            };
            let id=response.session_id;
            current.send_modify(|view| view.options=editable_options(response.config_options.unwrap_or_default()));
            let provider=current.borrow().agent.clone();
            if let Ok(Some(preferred))=store.preference(&provider) {
                let setting=current.borrow().options.iter().find(|option| is_model(option))
                    .and_then(|option| option["id"].as_str().map(|id| Setting {id:id.into(),value:preferred}));
                if let Some(setting)=setting { let _=set_option(&connection,&id,&current,setting).await; }
            }
            current.send_modify(|view| view.status="ready".into());

            while let Ok(Some(command))=tokio::time::timeout(IDLE_TIMEOUT,rx.recv()).await {
                match command {
                    Command::Close=>break,
                    Command::Cancel=>{},
                    Command::Set(input, remember, reply)=>{
                        let result=set_option(&connection,&id,&current,input).await;
                        if remember && result.is_ok() && let Some(model)=current_model(&current.borrow().options) {
                            let _=store.set_preference(&provider,&model);
                        }
                        let _=reply.send(result);
                    }
                    Command::Prompt(mut prompt, reply)=>{
                        if reply.is_closed() { continue; }
                        if !prompt.images.is_empty() && !init.agent_capabilities.prompt_capabilities.image {
                            let _=reply.send(Err(Error::bad("Это подключение не умеет проверять фото. Выберите другое в настройках Прогула.")));
                            continue;
                        }
                        current.send_modify(|view| {
                            view.text.clear();
                            view.error=None;
                            view.status="generating".into();
                            view.turn_model=current_model(&view.options);
                        });
                        let _=reply.send(Ok(()));
                        let deadline=tokio::time::Instant::now() + PROMPT_TIMEOUT;
                        'attempts: for retried in [false, true] {
                          let mut content=vec![ContentBlock::Text(TextContent::new(prompt.text.clone()))];
                          content.extend(std::mem::take(&mut prompt.images).into_iter().map(ContentBlock::Image));
                          let run=connection.send_request(PromptRequest::new(id.clone(), content)).block_task();
                          let answer=tokio::time::timeout_at(deadline,run);
                          tokio::pin!(answer);
                          loop {
                            tokio::select! {
                                result=&mut answer=>{
                                    match result {
                                        Ok(Ok(response))=>{
                                            if response.stop_reason == StopReason::Cancelled {
                                                current.send_modify(|view| view.status="stopped".into());
                                            } else if !prompt.finish(&current, retried) {
                                                continue 'attempts;
                                            }
                                        }
                                        Ok(Err(error)) if error.code == ErrorCode::AUTH_REQUIRED => {
                                            auth_required(&current);
                                            return Ok(());
                                        }
                                        Ok(Err(_))=>{
                                            current.send_modify(|view| {
                                                view.status="ready".into();
                                                view.error=Some("Прогул не смог выполнить задание. Попробуйте ещё раз или выберите другое подключение".into());
                                            });
                                        }
                                        Err(_)=>{
                                            let _=connection.send_notification(CancelNotification::new(id.clone()));
                                            failed(&current,"Прогул не успел выполнить задание. Попробуйте ещё раз");
                                            return Ok(());
                                        }
                                    }
                                    break 'attempts;
                                }
                                command=rx.recv()=>match command {
                                    None | Some(Command::Close)=>{
                                        let _=connection.send_notification(CancelNotification::new(id.clone()));
                                        return Ok(());
                                    }
                                    Some(Command::Cancel)=>{
                                        let _=connection.send_notification(CancelNotification::new(id.clone()));
                                        current.send_modify(|view| view.status="stopping".into());
                                    }
                                    Some(Command::Prompt(_,reply)) | Some(Command::Set(_,_,reply))=>{
                                        let _=reply.send(Err(Error::conflict("Дождитесь завершения ответа")));
                                    }
                                }
                            }
                          }
                        }
                    }
                }
            }
            Ok(())
        });
    let result = flow.await;
    if !matches!(state.borrow().status.as_str(), "error" | "auth_required") {
        if result.is_err() {
            failed(&state, "Связь с Прогулом прервалась. Чтобы продолжить, подключите его снова в настройках");
        } else {
            state.send_modify(|view| view.status = "closed".into());
        }
    }
}

fn failed(state: &watch::Sender<View>, message: &str) {
    state.send_modify(|view| {
        view.status = "error".into();
        view.error = Some(message.into());
    });
}

fn auth_required(state: &watch::Sender<View>) {
    state.send_modify(|view| {
        view.status = "auth_required".into();
        view.error = Some("Войдите в аккаунт агента, затем подключите его снова".into());
    });
}

async fn set_option(
    connection: &ConnectionTo<Agent>,
    id: &SessionId,
    state: &watch::Sender<View>,
    setting: Setting,
) -> Result<()> {
    let valid = state.borrow().options.iter().any(|option| {
        option["id"] == setting.id
            && option["options"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item["value"] == setting.value
                        || item["options"].as_array().is_some_and(|choices| {
                            choices
                                .iter()
                                .any(|choice| choice["value"] == setting.value)
                        })
                })
            })
    });
    if !valid {
        return Err(Error::bad("Этот вариант недоступен. Выберите другой"));
    }
    let value = SessionConfigOptionValue::from(SessionConfigValueId::new(setting.value));
    let response = tokio::time::timeout(
        REQUEST_TIMEOUT,
        connection
            .send_request(SetSessionConfigOptionRequest::new(
                id.clone(),
                setting.id,
                value,
            ))
            .block_task(),
    )
    .await
    .map_err(|_| Error::upstream("Прогул не успел сохранить настройку. Попробуйте ещё раз"))?
    .map_err(|_| Error::upstream("Эту настройку не удалось применить. Выберите другой вариант"))?;
    state.send_modify(|view| view.options = editable_options(response.config_options));
    Ok(())
}

fn editable_options(options: Vec<SessionConfigOption>) -> Vec<Value> {
    options
        .into_iter()
        .filter_map(|option| serde_json::to_value(option).ok())
        .filter(|option| {
            option["type"] == "select"
                && !matches!(
                    option["id"].as_str(),
                    Some("fast-mode" | "fast_mode" | "fastMode" | "speed" | "service_tier")
                )
                && (is_model(option)
                    || matches!(
                        option["category"].as_str(),
                        Some("model_config" | "thought_level")
                    ))
        })
        .collect()
}

fn is_model(option: &Value) -> bool {
    option["category"] == "model" || option["id"] == "model"
}

fn current_model(options: &[Value]) -> Option<String> {
    options
        .iter()
        .find(|option| is_model(option))
        .and_then(|option| option["currentValue"].as_str().map(str::to_owned))
}

/// Вариант выбора модели для провайдера по API-токену.
fn api_options(config: &apiprov::Config, current: &str) -> Vec<Value> {
    let mut models = config.models.clone();
    if !current.trim().is_empty() && !models.iter().any(|model| model == current) {
        models.insert(0, current.to_owned());
    }
    let choices = models
        .iter()
        .map(|model| json!({"value":model,"name":model}))
        .collect::<Vec<_>>();
    vec![json!({
        "id":"model",
        "name":"Модель",
        "type":"select",
        "category":"model",
        "currentValue":current,
        "options":choices,
    })]
}

fn set_api_model(
    store: &Store,
    state: &watch::Sender<View>,
    model: &mut String,
    setting: &Setting,
    remember: bool,
) -> Result<()> {
    if setting.id != "model" {
        return Err(Error::bad("API-провайдер поддерживает только выбор модели"));
    }
    let value = setting.value.trim();
    if value.is_empty() || value.len() > 200 || value.chars().any(char::is_whitespace) {
        return Err(Error::bad("Проверьте идентификатор модели"));
    }
    *model = value.to_owned();
    if remember {
        apiprov::remember_model(store, value)?;
    }
    let options = api_options(&apiprov::config(store), value);
    state.send_modify(|view| {
        view.turn_model = Some(value.to_owned());
        view.options = options;
    });
    Ok(())
}

/// Сессия провайдера по API-токену: тот же протокол команд и снимков, что у ACP.
async fn run_api(
    store: Arc<Store>,
    mut model: String,
    state: watch::Sender<View>,
    mut rx: mpsc::Receiver<Command>,
) {
    loop {
        let command = match tokio::time::timeout(IDLE_TIMEOUT, rx.recv()).await {
            Ok(Some(command)) => command,
            _ => break,
        };
        match command {
            Command::Close => break,
            Command::Cancel => {}
            Command::Set(setting, remember, reply) => {
                let result = set_api_model(&store, &state, &mut model, &setting, remember);
                let _ = reply.send(result);
            }
            Command::Prompt(mut prompt, reply) => {
                if reply.is_closed() {
                    continue;
                }
                let Some(token) = apiprov::token(&store) else {
                    state.send_modify(|view| {
                        view.status = "error".into();
                        view.error = Some("Укажите API-токен в настройках ассистента".into());
                    });
                    let _ = reply.send(Err(Error::bad(
                        "Укажите API-токен в настройках ассистента",
                    )));
                    continue;
                };
                let config = apiprov::config(&store);
                state.send_modify(|view| {
                    view.text.clear();
                    view.error = None;
                    view.status = "generating".into();
                    view.turn_model = Some(model.clone());
                });
                let _ = reply.send(Ok(()));
                for retried in [false, true] {
                    let mut stopped = false;
                    let request = apiprov::stream(&config, &token, &model, &prompt.text, |text| {
                        state.send_modify(|view| {
                            if matches!(view.status.as_str(), "generating" | "stopping")
                                && view.text.len() + text.len() <= OUTPUT_LIMIT
                            {
                                view.text.push_str(text);
                            }
                        });
                    });
                    let outcome = {
                        tokio::pin!(request);
                        loop {
                            tokio::select! {
                                result = &mut request => break result,
                                command = rx.recv() => match command {
                                    None | Some(Command::Close) => return,
                                    Some(Command::Cancel) => { stopped = true; break Ok(()); }
                                    Some(Command::Prompt(_, other)) | Some(Command::Set(_, _, other)) => {
                                        let _ = other.send(Err(Error::conflict("Дождитесь завершения ответа")));
                                    }
                                }
                            }
                        }
                    };
                    match outcome {
                        Ok(()) if stopped => state.send_modify(|view| view.status = "stopped".into()),
                        Ok(()) => {
                            if !prompt.finish(&state, retried) {
                                continue;
                            }
                        }
                        Err(error) => state.send_modify(|view| {
                            view.status = "ready".into();
                            view.error = Some(error.1);
                        }),
                    }
                    break;
                }
            }
        }
    }
    state.send_modify(|view| view.status = "closed".into());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(status: &str, age: u64) -> (Session, mpsc::Receiver<Command>) {
        let (tx, rx) = mpsc::channel(4);
        let (state, _) = watch::channel(View {
            id: String::new(), agent: "codex".into(), status: status.into(), options: vec![],
            text: String::new(), turn_model: None, error: None, auth_methods: vec![],
        });
        let started = std::time::Instant::now() - Duration::from_secs(age);
        (Session { tx, state, started }, rx)
    }

    #[test]
    fn full_pool_closes_the_oldest_unwatched_idle_session() {
        let mut sessions = HashMap::new();
        let mut receivers = Vec::new();
        let mut watchers = Vec::new();
        for index in 0..MAX_SESSIONS {
            let status = if index == 0 { "generating" } else { "ready" };
            let (entry, rx) = session(status, 100 - index as u64);
            if index == 1 { watchers.push(entry.state.subscribe()); }
            receivers.push(rx);
            sessions.insert(format!("s{index}"), entry);
        }
        make_room(&mut sessions).unwrap();
        // s0 пишет ответ, за s1 следит вкладка, поэтому закрывается самая давняя из остальных — s2.
        assert!(!sessions.contains_key("s2"));
        assert_eq!(sessions.len(), MAX_SESSIONS - 1);
        assert!(matches!(receivers[2].try_recv(), Ok(Command::Close)));

        let busy: HashMap<_, _> = (0..MAX_SESSIONS).map(|index| {
            let (entry, rx) = session("generating", 0);
            receivers.push(rx);
            (format!("b{index}"), entry)
        }).collect();
        let mut busy = busy;
        assert!(make_room(&mut busy).is_err());
        drop(watchers);
    }
}
