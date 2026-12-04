use crate::{
    error::{Error, Result},
    store::Store,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::LazyLock, time::Duration};

/// Провайдер без ACP-адаптера: OpenAI-совместимый адрес, токен и идентификатор модели.
pub const AGENT_ID: &str = "api";
pub const AGENT_NAME: &str = "API-токен";

const DEFAULT_BASE: &str = "https://routerai.ru/api/v1";
/// Модели по умолчанию повторяют рабочую настройку RouterAI: их можно заменить в интерфейсе.
const DEFAULT_MODELS: &[&str] = &["deepseek/deepseek-v4.1-flash-1017@provider=sail-research"];
const BASE_KEY: &str = "api.base_url";
const MODEL_KEY: &str = "api.model";
const MODELS_KEY: &str = "api.models";
const TOKEN_KEY: &str = "api.token";
const FILTER_KEY: &str = "api.models_filter";
/// Каталог шлюза большой, а редакции нужны текстовые модели нескольких семейств.
const DEFAULT_FILTER: &str = "deepseek,openai,anthropic,google";
/// Из каталога выкидываем неразговорные модели: картинки, звук, эмбеддинги.
const NOISE: &[&str] = &[
    "embedding",
    "embed-",
    "rerank",
    "moderation",
    "tts",
    "transcribe",
    "whisper",
    "speech",
    "audio",
    "realtime",
    "image",
    "veo",
    "lyria",
    "chirp",
    "sora",
    "dall-e",
    "imagen",
];
const MODEL_LIMIT: usize = 200;
const FILTER_LIMIT: usize = 200;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(REQUEST_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
});

#[derive(Clone)]
pub struct Config {
    pub base_url: String,
    pub model: String,
    pub models: Vec<String>,
    /// Семейства моделей, которые оставляем из каталога шлюза.
    pub filter: Vec<String>,
    pub token_source: String,
}

/// Настройки для браузера: токен наружу не отдаём, только его источник.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Public {
    pub base_url: String,
    pub model: String,
    pub models: Vec<String>,
    pub filter: String,
    pub token_source: String,
    pub configured: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub models: Option<Vec<String>>,
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub clear_token: bool,
}

pub fn view(store: &Store) -> Public {
    let config = config(store);
    let configured = configured(store, &config);
    Public {
        base_url: config.base_url,
        model: config.model,
        models: config.models,
        filter: config.filter.join(","),
        token_source: config.token_source,
        configured,
    }
}

pub fn config(store: &Store) -> Config {
    let base_url = env("PROGULKI_API_BASE")
        .or_else(|| stored(store, BASE_KEY))
        .map(|value| clean_base(&value))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_BASE.to_owned());
    let models = stored(store, MODELS_KEY)
        .map(|value| split_models(&value))
        .filter(|values| !values.is_empty())
        .unwrap_or_else(|| {
            DEFAULT_MODELS
                .iter()
                .map(|value| value.to_string())
                .collect()
        });
    let model = env("PROGULKI_API_MODEL")
        .or_else(|| stored(store, MODEL_KEY))
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| models.first().cloned().unwrap_or_default());
    let filter = stored(store, FILTER_KEY).unwrap_or_else(|| DEFAULT_FILTER.to_owned());
    Config {
        base_url,
        model,
        models,
        filter: split_filter(&filter),
        token_source: token_source(store).to_owned(),
    }
}

/// Токен берём из окружения контейнера, иначе из локальных настроек.
pub fn token(store: &Store) -> Option<String> {
    env("PROGULKI_API_KEY").or_else(|| stored(store, TOKEN_KEY))
}

fn token_source(store: &Store) -> &'static str {
    if env("PROGULKI_API_KEY").is_some() {
        "env"
    } else if stored(store, TOKEN_KEY).is_some() {
        "stored"
    } else {
        "none"
    }
}

fn configured(store: &Store, config: &Config) -> bool {
    token(store).is_some() && !config.model.trim().is_empty() && !config.base_url.is_empty()
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn stored(store: &Store, key: &str) -> Option<String> {
    store
        .setting(key)
        .ok()
        .flatten()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub fn save(store: &Store, update: Update) -> Result<Public> {
    if let Some(base) = update.base_url {
        let base = clean_base(&base);
        if base.is_empty() {
            return Err(Error::bad(
                "Адрес API должен начинаться с https:// (для локального шлюза — http://localhost)",
            ));
        }
        store.put_setting(BASE_KEY, &base)?;
    }
    if let Some(filter) = update.filter {
        let filter = filter.trim();
        if filter.len() > FILTER_LIMIT {
            return Err(Error::bad("Фильтр каталога слишком длинный"));
        }
        if filter.is_empty() {
            store.remove_setting(FILTER_KEY)?;
        } else {
            store.put_setting(FILTER_KEY, &split_filter(filter).join(","))?;
        }
    }
    if let Some(models) = update.models {
        let models = models
            .into_iter()
            .map(|model| model.trim().to_owned())
            .filter(|model| !model.is_empty() && model.len() <= MODEL_LIMIT)
            .collect::<Vec<_>>();
        if models.is_empty() {
            return Err(Error::bad("Список моделей пуст"));
        }
        store.put_setting(MODELS_KEY, &models.join(","))?;
    }
    if let Some(model) = update.model {
        let model = check_model(&model)?;
        store.put_setting(MODEL_KEY, &model)?;
        remember_model(store, &model)?;
    }
    if let Some(token) = update.token {
        let token = token.trim();
        if !token.is_empty() {
            if token.len() < 8 || token.len() > 400 || token.chars().any(char::is_whitespace) {
                return Err(Error::bad(
                    "Проверьте API-токен: он без пробелов, от 8 до 400 символов",
                ));
            }
            store.put_setting(TOKEN_KEY, token)?;
        }
    }
    if update.clear_token {
        store.remove_setting(TOKEN_KEY)?;
    }
    Ok(view(store))
}

/// Запоминает модель в списке, чтобы выбор остался в интерфейсе.
pub fn remember_model(store: &Store, model: &str) -> Result<()> {
    let mut models = stored(store, MODELS_KEY)
        .map(|value| split_models(&value))
        .unwrap_or_default();
    if models.is_empty() {
        models = DEFAULT_MODELS
            .iter()
            .map(|value| value.to_string())
            .collect();
    }
    if !models.iter().any(|item| item == model) {
        models.insert(0, model.to_owned());
    }
    // Каталог шлюза может быть большим: не обрезаем его, чтобы выбор не терялся.
    models.truncate(1000);
    store.put_setting(MODELS_KEY, &models.join(","))
}

pub async fn models(config: &Config, token: &str) -> Result<Vec<String>> {
    let url = format!("{}/models", config.base_url);
    let response = CLIENT
        .get(&url)
        .bearer_auth(token)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(transport)?;
    let status = response.status();
    if !status.is_success() {
        return Err(failure(status.as_u16()));
    }
    let body = response.text().await.map_err(transport)?;
    let value: Value = serde_json::from_str(&body)
        .map_err(|_| Error::upstream("Не удалось загрузить список моделей. Проверьте адрес API в настройках"))?;
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .or_else(|| value.as_array());
    let mut models = items
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .or_else(|| item.as_str())
                .map(str::to_owned)
        })
        .filter(|model| !model.is_empty() && model.len() <= MODEL_LIMIT)
        .collect::<Vec<_>>();
    models.sort();
    models.dedup();
    if models.is_empty() {
        return Err(Error::upstream("Список моделей недоступен. Проверьте настройки подключения"));
    }
    let models = models
        .into_iter()
        .filter(|model| relevant(model, &config.filter))
        .collect::<Vec<_>>();
    if models.is_empty() {
        return Err(Error::bad(
            "В каталоге нет моделей по фильтру. Измените фильтр в настройках ассистента",
        ));
    }
    Ok(models)
}

/// Стримит ответ провайдера и отдаёт куски текста в `on_text`.
pub async fn stream(
    config: &Config,
    token: &str,
    model: &str,
    prompt: &str,
    on_text: impl FnMut(&str),
) -> Result<()> {
    completions(
        config,
        token,
        model,
        Value::String(prompt.to_owned()),
        None,
        on_text,
    )
    .await
}

/// Запрос с картинками: та же стрим-схема, но content — массив частей.
/// Ссылки передаются как data URL, чтобы шлюз не зависел от внешних хостов.
async fn vision(
    config: &Config,
    token: &str,
    model: &str,
    prompt: &str,
    images: &[String],
    reasoning_effort: Option<&str>,
    mut on_text: impl FnMut(&str),
) -> Result<()> {
    if images.is_empty() {
        return Err(Error::bad("Нет картинок для проверки"));
    }
    let mut content = vec![json!({"type": "text", "text": prompt})];
    for image in images {
        content.push(json!({"type": "image_url", "image_url": {"url": image}}));
    }
    completions(config, token, model, Value::Array(content), reasoning_effort, &mut on_text).await
}

async fn completions(
    config: &Config,
    token: &str,
    model: &str,
    content: Value,
    reasoning_effort: Option<&str>,
    mut on_text: impl FnMut(&str),
) -> Result<()> {
    let url = format!("{}/chat/completions", config.base_url);
    let mut payload = json!({
        "model": model,
        "stream": true,
        "messages": [{"role": "user", "content": content}],
    });
    if let Some(effort) = reasoning_effort {
        payload["reasoning_effort"] = json!(effort);
    }
    let response = CLIENT
        .post(&url)
        .bearer_auth(token)
        .header("Accept", "text/event-stream")
        .json(&payload)
        .send()
        .await
        .map_err(transport)?;
    let status = response.status();
    if !status.is_success() {
        return Err(failure(status.as_u16()));
    }
    let mut chunks = response.bytes_stream();
    // Держим байты, а не текст: многобайтовый символ может прийти частями,
    // и построчное декодирование не разрывает кириллицу на «�».
    let mut buffer: Vec<u8> = Vec::new();
    let mut produced = false;
    while let Some(chunk) = chunks.next().await {
        let bytes = chunk.map_err(transport)?;
        buffer.extend_from_slice(&bytes);
        while let Some(index) = buffer.iter().position(|byte| *byte == b'\n') {
            let line = String::from_utf8_lossy(&buffer[..index])
                .trim_end_matches('\r')
                .to_owned();
            buffer.drain(..=index);
            if let Some(text) = read_line(&line)? {
                produced = true;
                on_text(&text);
            }
        }
    }
    let tail = String::from_utf8_lossy(&buffer).into_owned();
    if let Some(text) = read_line(tail.trim())? {
        produced = true;
        on_text(&text);
    }
    // Некоторые шлюзы отвечают одним JSON вместо потока.
    if !produced && let Some(text) = whole_answer(tail.trim())? {
        on_text(&text);
    }
    Ok(())
}

pub async fn ask(config: &Config, token: &str, model: &str, prompt: &str) -> Result<String> {
    let mut answer = String::new();
    stream(config, token, model, prompt, |text| answer.push_str(text)).await?;
    if answer.trim().is_empty() {
        return Err(Error::upstream("Прогул не получил ответ. Попробуйте отправить задание ещё раз"));
    }
    Ok(answer)
}

/// Ответ на запрос с картинками одним куском текста.
pub async fn ask_vision(
    config: &Config,
    token: &str,
    model: &str,
    prompt: &str,
    images: &[String],
    reasoning_effort: Option<&str>,
) -> Result<String> {
    let mut answer = String::new();
    vision(config, token, model, prompt, images, reasoning_effort, |text| {
        answer.push_str(text)
    })
    .await?;
    if answer.trim().is_empty() {
        return Err(Error::upstream("Прогул не получил ответ. Попробуйте отправить задание ещё раз"));
    }
    Ok(answer)
}

fn read_line(line: &str) -> Result<Option<String>> {
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(None);
    };
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return Ok(None);
    }
    let value: Value = match serde_json::from_str(data) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    if let Some(error) = error_text(&value) {
        return Err(Error::upstream(error));
    }
    Ok(answer_text(&value))
}

fn whole_answer(body: &str) -> Result<Option<String>> {
    if body.is_empty() {
        return Ok(None);
    }
    let value: Value = match serde_json::from_str(body) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    if let Some(error) = error_text(&value) {
        return Err(Error::upstream(error));
    }
    Ok(answer_text(&value))
}

fn answer_text(value: &Value) -> Option<String> {
    let choice = value.get("choices").and_then(Value::as_array)?.first()?;
    for key in ["delta", "message"] {
        if let Some(text) = choice
            .get(key)
            .and_then(|part| part.get("content"))
            .and_then(content_text)
        {
            return Some(text);
        }
    }
    choice.get("text").and_then(content_text)
}

fn content_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => (!text.is_empty()).then(|| text.clone()),
        Value::Array(items) => {
            let text = items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<String>();
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

fn error_text(value: &Value) -> Option<String> {
    let error = value.get("error")?;
    let message = match error.get("code").and_then(Value::as_str) {
        Some("model_not_found") => "Эта модель недоступна. Выберите другую в настройках Прогула.",
        Some("invalid_api_key") => "Не удалось подключиться. Проверьте ключ API в настройках Прогула.",
        Some("rate_limit_exceeded") => "Слишком много запросов. Попробуйте чуть позже.",
        _ => "Прогул не смог получить ответ. Попробуйте ещё раз.",
    };
    Some(message.into())
}

fn failure(status: u16) -> Error {
    eprintln!("Ошибка подключения к модели, HTTP {status}");
    Error::upstream(match status {
        401 | 403 => "Подключение отклонено. Проверьте ключ API и доступ к модели в настройках Прогула.",
        404 => "Не удалось найти выбранную модель. Проверьте адрес API и название модели в настройках.",
        429 => "Слишком много запросов. Попробуйте чуть позже.",
        _ => "Прогул не смог получить ответ. Попробуйте ещё раз.",
    })
}

fn transport(error: reqwest::Error) -> Error {
    Error::upstream(if error.is_timeout() {
        "Ответ занял слишком много времени. Попробуйте ещё раз."
    } else if error.is_connect() {
        "Не удалось подключиться к модели. Проверьте адрес API в настройках Прогула."
    } else {
        "Связь с моделью прервалась. Попробуйте ещё раз."
    })
}

fn check_model(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > MODEL_LIMIT || value.chars().any(char::is_whitespace) {
        return Err(Error::bad("Укажите идентификатор модели без пробелов"));
    }
    Ok(value.to_owned())
}

fn clean_base(value: &str) -> String {
    let value = value.trim().trim_end_matches('/');
    if value.chars().any(char::is_whitespace) {
        return String::new();
    }
    let valid = value.starts_with("https://")
        || value.starts_with("http://127.0.0.1")
        || value.starts_with("http://localhost");
    if valid {
        value.to_owned()
    } else {
        String::new()
    }
}

fn split_filter(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|token| token.trim().to_lowercase())
        .filter(|token| !token.is_empty() && token.len() <= MODEL_LIMIT)
        .collect()
}

/// Оставляет модели нужных семейств и выбрасывает картинки, звук и эмбеддинги.
fn relevant(model: &str, filter: &[String]) -> bool {
    let name = model.to_lowercase();
    if NOISE.iter().any(|noise| name.contains(noise)) {
        return false;
    }
    filter.is_empty() || filter.iter().any(|token| name.contains(token))
}

fn split_models(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|model| !model.is_empty() && model.len() <= MODEL_LIMIT)
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_stream_delta_and_done() {
        let line = r#"data: {"choices":[{"delta":{"content":"Привет"}}]}"#;
        assert_eq!(read_line(line).unwrap().as_deref(), Some("Привет"));
        assert!(read_line("data: [DONE]").unwrap().is_none());
        assert!(read_line(": keep-alive").unwrap().is_none());
    }

    #[test]
    fn splits_content_parts() {
        let line = r#"data: {"choices":[{"delta":{"content":[{"type":"text","text":"раз"},{"type":"text","text":"два"}]}}]}"#;
        assert_eq!(read_line(line).unwrap().as_deref(), Some("раздва"));
    }

    #[test]
    fn reports_stream_error() {
        let line = r#"data: {"error":{"message":"model not found"}}"#;
        assert!(read_line(line).is_err());
    }

    #[test]
    fn reads_plain_json_answer() {
        let body = r#"{"choices":[{"message":{"content":"Готово"}}]}"#;
        assert_eq!(whole_answer(body).unwrap().as_deref(), Some("Готово"));
        assert!(whole_answer("not json").unwrap().is_none());
    }

    #[test]
    fn validates_addresses_and_models() {
        assert_eq!(
            clean_base(" https://routerai.ru/api/v1/ "),
            "https://routerai.ru/api/v1"
        );
        assert_eq!(
            clean_base("http://localhost:8080/v1"),
            "http://localhost:8080/v1"
        );
        assert_eq!(clean_base("ftp://example.com"), "");
        assert_eq!(clean_base("https://example.com/api v1"), "");
        assert!(check_model("deepseek/deepseek-v4.1-flash-1017@provider=sail-research").is_ok());
        assert!(check_model("две модели").is_err());
        assert_eq!(split_models("a/b, c/d ,,"), vec!["a/b", "c/d"]);
    }

    #[test]
    fn filters_catalog_by_family_and_drops_media() {
        let filter = split_filter(" deepseek, GPT ,claude,gemini ");
        assert_eq!(filter, vec!["deepseek", "gpt", "claude", "gemini"]);
        assert!(relevant("deepseek/deepseek-v4.1-flash", &filter));
        assert!(relevant("openai/gpt-6.1-terra", &filter));
        assert!(relevant("anthropic/claude-sonnet-5", &filter));
        assert!(relevant("google/gemini-4-hydrogen", &filter));
        assert!(!relevant("alibaba/wan-3.0", &filter));
        assert!(!relevant("deepseek/deepseek-embedding-2", &filter));
        assert!(!relevant("openai/gpt-4o-tts", &filter));
        assert!(!relevant("google/gemini-3-pro-image", &filter));
        assert!(relevant("alibaba/wan-3.0", &[]));
        assert!(!relevant("alibaba/wan-3.0-image", &[]));
    }
}
