use std::{collections::HashSet, fmt::Write, sync::LazyLock, time::Duration};

use chrono::{NaiveDate, Utc};
use futures_util::{StreamExt, stream};
use regex::Regex;
use reqwest::{Client, Url};
use scraper::{Html, Selector};
use serde_json::Value;
use tokio::{sync::Mutex, time::interval};

use crate::error::{Error, Result};

const DOMAIN: &str = "excurspb.ru";
const SITEMAP: &str = "https://excurspb.ru/excursions-sitemap.xml";

pub struct Report {
    pub summary: String,
    pub csv: String,
}

struct Finding {
    reason: &'static str,
    end: Option<NaiveDate>,
    quote: String,
}

fn public_url(text: &str) -> Option<Url> {
    let mut url = Url::parse(text.trim()).ok()?;
    if url.scheme() != "https"
        || url.host_str() != Some(DOMAIN)
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    url.set_fragment(None);
    url.set_query(None);
    Some(url)
}

pub fn validate_url(text: &str) -> Result<()> {
    if !text.trim().is_empty() && public_url(text).is_none() {
        return Err(Error::bad("Укажите ссылку HTTPS на карточку excurspb.ru"));
    }
    Ok(())
}

pub async fn scan(page: &str, phrases: &str) -> Result<Report> {
    validate_url(page)?;
    let client = Client::builder()
        .timeout(Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 5 && public_url(attempt.url().as_str()).is_some() {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .map_err(Error::internal)?;
    let urls = if let Some(url) = public_url(page) {
        vec![url]
    } else {
        sitemap_urls(&fetch(&client, Url::parse(SITEMAP).unwrap()).await?)?
    };
    let total = urls.len();
    let today = Utc::now()
        .with_timezone(&chrono_tz::Europe::Moscow)
        .date_naive();
    let phrases = search_phrases(phrases);
    let mut pacing = interval(Duration::from_millis(210));
    pacing.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let pacing = Mutex::new(pacing);
    let client = &client;
    let pacing = &pacing;
    let phrases = phrases.as_slice();
    let mut pages = stream::iter(urls.into_iter().map(|url| async move {
        pacing.lock().await.tick().await;
        let result = fetch(client, url.clone())
            .await
            .and_then(|html| inspect(&html, phrases, today));
        (url, result)
    }))
    .buffered(4);
    let mut csv = "\u{feff}Тип,ID,Программа,Ссылка,Результат,Срок,Фрагмент\r\n".to_owned();
    let (mut checked, mut matches, mut errors) = (0, 0, 0);
    while let Some((url, result)) = pages.next().await {
        match result {
            Ok((kind, id, title, findings)) => {
                checked += 1;
                matches += usize::from(!findings.is_empty());
                for hit in findings {
                    let end = hit
                        .end
                        .map(|date| date.format("%d.%m.%Y").to_string())
                        .unwrap_or_default();
                    csv_row(
                        &mut csv,
                        &[
                            kind,
                            &id,
                            &title,
                            url.as_str(),
                            hit.reason,
                            &end,
                            &hit.quote,
                        ],
                    );
                }
            }
            Err(error) => {
                if total == 1 {
                    return Err(error);
                }
                errors += 1;
                csv_row(
                    &mut csv,
                    &[
                        "",
                        "",
                        "",
                        url.as_str(),
                        "Страница не проверена",
                        "",
                        &error.1,
                    ],
                );
            }
        }
    }
    if checked == 0 {
        return Err(Error::bad(
            "Не удалось прочитать ни одной карточки из карты сайта",
        ));
    }
    Ok(Report {
        summary: format!(
            "Проверено программ — {checked} из {total}. С результатами — {matches}. Ошибок загрузки или разбора — {errors}. Подробности в CSV."
        ),
        csv,
    })
}

fn csv_row(csv: &mut String, cells: &[&str]) {
    let line = cells
        .iter()
        .map(|cell| crate::scenarios::csv_cell(cell))
        .collect::<Vec<_>>()
        .join(",");
    let _ = write!(csv, "{line}\r\n");
}

async fn fetch(client: &Client, url: Url) -> Result<String> {
    let mut response = client.get(url).send().await.map_err(Error::internal)?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::bad(format!("Сайт вернул HTTP {status}")));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Error::internal)? {
        if bytes.len() + chunk.len() > 5_000_000 {
            return Err(Error::bad("Слишком большой ответ сайта"));
        }
        bytes.extend(chunk);
    }
    String::from_utf8(bytes).map_err(Error::internal)
}

fn sitemap_urls(xml: &str) -> Result<Vec<Url>> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    loop {
        match reader.read_event().map_err(Error::internal)? {
            quick_xml::events::Event::Start(tag) if tag.local_name().as_ref() == b"loc" => {
                let text = reader.read_text(tag.name()).map_err(Error::internal)?;
                if let Some(url) = public_url(&text)
                    && seen.insert(url.clone())
                {
                    urls.push(url);
                }
            }
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
    }
    if urls.is_empty() {
        return Err(Error::bad("Карта сайта не содержит ссылок на программы"));
    }
    Ok(urls)
}

type Card = (&'static str, String, String, Vec<Finding>);

fn inspect(html: &str, phrases: &[String], today: NaiveDate) -> Result<Card> {
    static DATA: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("script#page_data").unwrap());
    static TITLE: LazyLock<Selector> = LazyLock::new(|| Selector::parse("main h1").unwrap());
    static BLOCKS: LazyLock<Selector> = LazyLock::new(|| {
        Selector::parse(
        ".event__header, #section_description, .tour__program-by-days, #section_booking, .excursion__booking, #section_faq, #section_info_useful, .excursion__services"
    ).unwrap()
    });
    static PARAGRAPHS: LazyLock<Selector> = LazyLock::new(|| {
        Selector::parse("p, li, dt, dd, td, h2, h3, h4, .event-header__price").unwrap()
    });
    let document = Html::parse_document(html);
    let data: Value = document
        .select(&DATA)
        .next()
        .and_then(|element| serde_json::from_str(&element.text().collect::<String>()).ok())
        .ok_or_else(|| Error::bad("На странице нет данных карточки"))?;
    let kind = match data["type"].as_str() {
        Some("tour") => "Тур",
        Some("excursion") => "Экскурсия",
        _ => return Err(Error::bad("Страница не распознана как тур или экскурсия")),
    };
    let title = document
        .select(&TITLE)
        .next()
        .map(element_text)
        .ok_or_else(|| Error::bad("Отсутствует название программы"))?;
    let mut findings = Vec::new();
    let mut seen = HashSet::new();
    let mut readable = false;
    for block in document.select(&BLOCKS) {
        for paragraph in block.select(&PARAGRAPHS) {
            if paragraph.select(&PARAGRAPHS).next().is_some() {
                continue;
            }
            let quote = element_text(paragraph);
            let text = normalize(&quote);
            if text.is_empty() || !seen.insert(text.clone()) {
                continue;
            }
            readable = true;
            if phrases.is_empty() || phrases.iter().any(|phrase| text.contains(phrase)) {
                let before = findings.len();
                findings.extend(
                    deadlines(&text, today)
                        .into_iter()
                        .map(|(reason, end)| Finding {
                            quote: quote.clone(),
                            reason,
                            end,
                        }),
                );
                if !phrases.is_empty() && findings.len() == before {
                    findings.push(Finding {
                        reason: "Совпадение по фразе",
                        end: None,
                        quote,
                    });
                }
            }
        }
    }
    if !readable {
        return Err(Error::bad("Не удалось извлечь текст карточки"));
    }
    Ok((kind, data["id"].to_string(), title, findings))
}

fn element_text(element: scraper::ElementRef<'_>) -> String {
    element
        .text()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn search_phrases(text: &str) -> Vec<String> {
    text.lines()
        .map(normalize)
        .filter(|phrase| !phrase.is_empty())
        .collect()
}

fn normalize(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .replace('ё', "е")
}

fn deadlines(text: &str, today: NaiveDate) -> Vec<(&'static str, Option<NaiveDate>)> {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
        r"\b(?P<day>0?[1-9]|[12]\d|3[01])(?: (?:",
        r"(?P<month>января|февраля|марта|апреля|мая|июня|июля|августа|сентября|октября|ноября|декабря)",
        r")(?: (?P<year>20\d{2}))?|[./](?P<num>0?[1-9]|1[0-2])[./](?P<yearnum>20\d{2}))\b"
    )).unwrap()
    });
    static END: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?:\b(?:по|до|вплоть до|не позднее)\s+|[-–—]\s*|(?:заканчивается|завершается|истекает)\s+)$"
    ).unwrap()
    });
    static OFFER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?i)акци[яиюей]|скидк|спецпредложен|промокод|бонус|подарок|предложени[ея]|тариф|цен[аыеу]|оплат|бронирован|при покупк|действу|срок"
    ).unwrap()
    });
    static TRIP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"даты поезд|даты выезд|период выезд|(?:выезды|заезды)\s+(?:с |до |по )|(?:тур|экскурсия) проводится"
    ).unwrap()
    });
    static HISTORY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\b(?:действовал[аио]?|проходил[аио]?|проводил[аио]сь|прошлогодн\w*|прошедш\w*)\b",
        )
        .unwrap()
    });
    let mut results = Vec::new();
    for date in DATE.captures_iter(text) {
        let span = date.get(0).unwrap();
        let prefix = &text[..span.start()];
        let context = prefix
            .rsplit(['!', '?', ';', '\n'])
            .next()
            .unwrap_or(prefix);
        if !END.is_match(context) || HISTORY.is_match(context) {
            continue;
        }
        let reason = if TRIP.is_match(context) && !OFFER.is_match(context) {
            "Указанный период выездов завершился"
        } else if OFFER.is_match(context) {
            "Срок предложения истёк"
        } else {
            continue;
        };
        let day = date["day"].parse().unwrap();
        let month = date
            .name("num")
            .map(|m| m.as_str().parse().unwrap())
            .or_else(|| {
                [
                    "января",
                    "февраля",
                    "марта",
                    "апреля",
                    "мая",
                    "июня",
                    "июля",
                    "августа",
                    "сентября",
                    "октября",
                    "ноября",
                    "декабря",
                ]
                .iter()
                .position(|month| *month == &date["month"])
                .map(|index| index as u32 + 1)
            })
            .unwrap();
        let year = date.name("year").or_else(|| date.name("yearnum"));
        let hit = match year {
            None if NaiveDate::from_ymd_opt(2024, month, day).is_some() => {
                Some(("Уточнить год окончания", None))
            }
            Some(year) => NaiveDate::from_ymd_opt(year.as_str().parse().unwrap(), month, day)
                .filter(|end| *end < today)
                .map(|end| (reason, Some(end))),
            None => None,
        };
        if let Some(hit) = hit
            && !results.contains(&hit)
        {
            results.push(hit);
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_booking_deadline_from_future_departures() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 6).unwrap();
        let html = r#"<script id="page_data">{"type":"tour","id":1836}</script>
        <main><h1>Зимние водопады</h1><section id="section_description">
        <p>Даты выездов: с 15 октября 2026 по 14 апреля 2027.</p>
        <p>Цены указаны по акции — при бронировании с 16 сентября 2026 по 31 октября 2026.</p>
        <p>Скидки детям до 7 лет. Выезд в 09:00.</p>
        </section><section id="section_reviews"><p>Скидка до 5 марта 2025</p></section></main>"#;
        let (_, _, _, hits) = inspect(html, &[], today).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].end, NaiveDate::from_ymd_opt(2026, 10, 31));
        assert!(
            inspect(html, &search_phrases("альпаки"), today)
                .unwrap()
                .3
                .is_empty()
        );
        assert_eq!(
            inspect(html, &search_phrases("  АЛЬПАКИ  \n\nДЕТЯМ ДО 7"), today)
                .unwrap()
                .3[0]
                .reason,
            "Совпадение по фразе"
        );
        assert!(deadlines("промокод действует по 6 декабря 2026", today).is_empty());
        assert_eq!(
            deadlines("спецпредложение до 1 апреля", today),
            vec![("Уточнить год окончания", None)]
        );
    }
}
