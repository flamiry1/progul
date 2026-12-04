use crate::{
    error::{Error, Result},
    materials,
};
use reqwest::{Client, Url};
use serde_json::{Value, json};
use std::time::Duration;

pub async fn check(inputs: Vec<String>) -> Result<Vec<Value>> {
    if inputs.len() > 12 {
        return Err(Error::bad("За один раз можно проверить до 12 ссылок"));
    }
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(12))
        .user_agent("Mozilla/5.0 ProgulkiEditor/0.1")
        .build()
        .map_err(Error::internal)?;
    let results = futures_util::future::join_all(inputs.into_iter().map(|input| {
        let client = client.clone();
        async move {
            match inspect(&client, &input).await {
                Ok(value) => value,
                Err(error) => json!({"url":input,"status":"error","message":error.1}),
            }
        }
    }))
    .await;
    Ok(results)
}

async fn inspect(client: &Client, input: &str) -> Result<Value> {
    let mut url =
        Url::parse(input.trim()).map_err(|_| Error::bad("Укажите полный публичный адрес"))?;
    for _ in 0..4 {
        if url.scheme() != "https"
            || !matches!(url.host_str(), Some("excurspb.ru" | "www.excurspb.ru"))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
        {
            return Err(Error::bad(
                "Этот источник нужно проверить вручную. Поддерживаются публичные страницы excurspb.ru",
            ));
        }
        if url.path().starts_with("/ajax/") || url.path().starts_with("/site-excurspb-manage/") {
            return Err(Error::bad("Укажите публичную страницу"));
        }
        let mut response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|_| Error::upstream("Сайт не ответил"))?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| Error::upstream("Сайт вернул перенаправление без адреса"))?;
            url = url
                .join(location)
                .map_err(|_| Error::upstream("Неверный адрес перенаправления"))?;
            continue;
        }
        let status = response.status().as_u16();
        if !response.status().is_success() {
            return Ok(json!({"url":input,"status":"error","message":format!("HTTP {status}")}));
        }
        let mut data = Vec::new();
        let limit = 2 * 1024 * 1024;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Error::upstream("Не удалось прочитать страницу"))?
        {
            let available = limit - data.len();
            data.extend_from_slice(&chunk[..chunk.len().min(available)]);
            if data.len() == limit {
                break;
            }
        }
        let html = String::from_utf8_lossy(&data);
        let low = html.to_ascii_lowercase();
        let heading = low.find("<h1").and_then(|start| {
            let offset = low[start..].find('>')?;
            let title = start + offset + 1;
            let end = low[title..].find("</h1>")?;
            Some(
                materials::plain_text(&html[title..title + end])
                    .trim()
                    .to_owned(),
            )
        });
        let id = low.find("data-excursion-id=").and_then(|start| {
            let origin = start + "data-excursion-id=".len();
            let candidate = low[origin..]
                .trim_start_matches(|c: char| c == '"' || c == '\'' || c.is_ascii_whitespace());
            let digits = candidate.bytes().take_while(u8::is_ascii_digit).count();
            candidate[..digits].parse::<u64>().ok()
        });
        return Ok(
            json!({"url":input,"resolved":url.as_str(),"status":"checked","h1":heading,"excursionId":id,"httpStatus":status}),
        );
    }
    Err(Error::upstream("Слишком много перенаправлений"))
}
