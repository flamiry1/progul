use std::{collections::HashSet, fmt::Write, sync::LazyLock, time::Duration};

use chrono::{Datelike, NaiveDate, Utc};
use futures_util::{StreamExt, stream};
use regex::Regex;
use reqwest::{Client, Url};
use scraper::{Html, Selector};
use serde_json::Value;
use tokio::{
    sync::Mutex,
    time::{Instant, interval, sleep_until},
};

use crate::error::{Error, Result};

const DOMAIN: &str = "excurspb.ru";
const SITEMAP: &str = "https://excurspb.ru/excursions-sitemap.xml";

pub struct Report {
    pub summary: String,
    pub csv: String,
}

/// Одна находка на странице программы.
pub struct Hit {
    pub reason: &'static str,
    pub end: Option<NaiveDate>,
    pub quote: String,
}

impl Hit {
    pub fn end_text(&self) -> String {
        self.end
            .map(|date| date.format("%d.%m.%Y").to_string())
            .unwrap_or_default()
    }
}

/// Результат проверки одной опубликованной страницы.
pub struct PageAudit {
    pub url: String,
    pub hits: Vec<Hit>,
}

/// Распознанная карточка: тип, ID, название и находки.
struct Card {
    kind: &'static str,
    id: String,
    title: String,
    hits: Vec<Hit>,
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

/// Ссылка карточки из админки бывает и полной, и относительной («/walk/nevskiy/»).
fn page_url(text: &str) -> Option<Url> {
    let text = text.trim();
    public_url(text).or_else(|| {
        text.strip_prefix('/')
            .filter(|path| !path.starts_with('/'))
            .and_then(|path| public_url(&format!("https://{DOMAIN}/{path}")))
    })
}

pub fn validate_url(text: &str) -> Result<()> {
    if !text.trim().is_empty() && public_url(text).is_none() {
        return Err(Error::bad("Укажите ссылку HTTPS на карточку excurspb.ru"));
    }
    Ok(())
}

fn client() -> Result<&'static Client> {
    static CLIENT: LazyLock<std::result::Result<Client, String>> = LazyLock::new(|| {
        Client::builder()
            .timeout(Duration::from_secs(12))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() < 5 && public_url(attempt.url().as_str()).is_some() {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .map_err(|error| error.to_string())
    });
    CLIENT.as_ref().map_err(Error::internal)
}

fn today() -> NaiveDate {
    Utc::now()
        .with_timezone(&chrono_tz::Europe::Moscow)
        .date_naive()
}

/// Страница, прочитанная заранее: «Перебор программ» открывает её параллельно с
/// чтением следующих карточек, чтобы проверка не ждала сайт по одной странице.
pub struct FetchedPage {
    pub url: String,
    pub html: Result<String>,
}

const PAGE_GAP: Duration = Duration::from_millis(210);

/// Общий темп для всех страниц сайта: не больше пяти запросов в секунду.
async fn pace_pages() {
    static NEXT: Mutex<Option<Instant>> = Mutex::const_new(None);
    let at = {
        let mut next = NEXT.lock().await;
        let now = Instant::now();
        let at = next.map_or(now, |next| next.max(now));
        *next = Some(at + PAGE_GAP);
        at
    };
    sleep_until(at).await;
}

/// Читает страницу программы заранее. `None`, если это не ссылка на excurspb.ru:
/// тогда ошибку получит сама проверка.
pub async fn fetch_page(page: &str) -> Option<FetchedPage> {
    let url = page_url(page)?;
    pace_pages().await;
    let html = match client() {
        Ok(client) => fetch(client, url.clone()).await,
        Err(error) => Err(error),
    };
    Some(FetchedPage { url: url.to_string(), html })
}

/// Проверяет одну страницу программы. Её ссылку обычно даёт «Перебор программ»
/// через `{{ meta.siteUrl }}`, поэтому своего обхода каталога здесь нет.
/// `prefetched` подходит, только если это та же страница.
pub async fn check_page(page: &str, phrases: &str, prefetched: Option<FetchedPage>) -> Result<PageAudit> {
    let url = page_url(page).ok_or_else(|| {
        Error::bad(format!(
            "Ссылка «{}» не ведёт на страницу excurspb.ru",
            page.trim()
        ))
    })?;
    let html = match prefetched.filter(|fetched| fetched.url == url.as_str()) {
        Some(fetched) => fetched.html?,
        None => {
            pace_pages().await;
            fetch(client()?, url.clone()).await?
        }
    };
    let card = inspect(&html, &search_phrases(phrases), today())?
        .ok_or_else(|| Error::bad("Страница не распознана как тур или экскурсия"))?;
    Ok(PageAudit {
        url: url.to_string(),
        hits: card.hits,
    })
}

/// Отчёт по одной ссылке или по всей карте сайта: для запуска без «Перебора программ».
pub async fn scan(page: &str, phrases: &str) -> Result<Report> {
    validate_url(page)?;
    let client = client()?;
    let urls = if let Some(url) = public_url(page) {
        vec![url]
    } else {
        sitemap_urls(&fetch(client, Url::parse(SITEMAP).unwrap()).await?)?
    };
    let total = urls.len();
    let today = today();
    let phrases = search_phrases(phrases);
    let mut pacing = interval(Duration::from_millis(210));
    pacing.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let pacing = Mutex::new(pacing);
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
    let (mut checked, mut skipped, mut matches, mut errors) = (0, 0, 0, 0);
    while let Some((url, result)) = pages.next().await {
        match result {
            Ok(Some(card)) => {
                checked += 1;
                matches += usize::from(!card.hits.is_empty());
                for hit in &card.hits {
                    csv_row(
                        &mut csv,
                        &[
                            card.kind,
                            &card.id,
                            &card.title,
                            url.as_str(),
                            hit.reason,
                            &hit.end_text(),
                            &hit.quote,
                        ],
                    );
                }
            }
            // В карте сайта есть статьи и разделы: это не ошибка, просто не программа.
            Ok(None) if total > 1 => skipped += 1,
            Ok(None) => {
                return Err(Error::bad("Страница не распознана как тур или экскурсия"));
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
    let skipped = if skipped > 0 {
        format!(" Страниц без программы пропущено — {skipped}.")
    } else {
        String::new()
    };
    Ok(Report {
        summary: format!(
            "Проверено программ — {checked}. С результатами — {matches}. Ошибок загрузки или разбора — {errors}.{skipped} Подробности в CSV."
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
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|error| Error::bad(format!("Не удалось открыть страницу: {error}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::bad(format!("Сайт вернул HTTP {status}")));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| Error::bad(format!("Страница загрузилась не полностью: {error}")))?
    {
        if bytes.len() + chunk.len() > 5_000_000 {
            return Err(Error::bad("Слишком большой ответ сайта"));
        }
        bytes.extend(chunk);
    }
    String::from_utf8(bytes).map_err(|_| Error::bad("Страница пришла не в UTF-8"))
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

/// `Ok(None)` — страница открылась, но это не тур и не экскурсия (статья, раздел).
fn inspect(html: &str, phrases: &[String], today: NaiveDate) -> Result<Option<Card>> {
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
    let Some(data) = document
        .select(&DATA)
        .next()
        .and_then(|element| serde_json::from_str::<Value>(&element.text().collect::<String>()).ok())
    else {
        return Ok(None);
    };
    let kind = match data["type"].as_str() {
        Some("tour") => "Тур",
        Some("excursion") => "Экскурсия",
        _ => return Ok(None),
    };
    let title = document
        .select(&TITLE)
        .next()
        .map(element_text)
        .ok_or_else(|| Error::bad("Отсутствует название программы"))?;
    let mut hits = Vec::new();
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
                let before = hits.len();
                hits.extend(deadlines(&text, today).into_iter().map(|(reason, end)| Hit {
                    quote: quote.clone(),
                    reason,
                    end,
                }));
                if !phrases.is_empty() && hits.len() == before {
                    hits.push(Hit {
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
    let id = crate::cms::id_value(&data["id"])
        .map(|id| id.to_string())
        .unwrap_or_default();
    Ok(Some(Card {
        kind,
        id,
        title,
        hits,
    }))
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

const MONTHS: [&str; 12] = [
    "января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября",
    "октября", "ноября", "декабря",
];

static DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?P<day>0?[1-9]|[12]\d|3[01])(?: (?:",
        r"(?P<month>января|февраля|марта|апреля|мая|июня|июля|августа|сентября|октября|ноября|декабря)",
        r")(?: (?P<year>20\d{2}))?|[./](?P<num>0?[1-9]|1[0-2])[./](?P<yearnum>20\d{2}))\b"
    ))
    .unwrap()
});
// Слова-признаки ищем с начала слова: иначе «цена» находится в «меценатах»,
// «сцене» и «оценке».
static OFFER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:акци[яиюей]|скидк|спецпредложен|промокод|бонус|подар(?:ок|к)|предложени[ея]|тариф|цен[аыеу]|(?:пред)?оплат|доплат|стоимост|(?:за)?бронир|при покупк|действу|срок)"
    ).unwrap()
});
static HISTORY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:действовал[аио]?|проходил[аио]?|проводил[аио]сь|был[аио]?|прошлогодн\w*|прошедш\w*)\b",
    )
    .unwrap()
});
/// Год, записанный слитно с «г»: «2024г.» → «2024 г.», иначе он не видится как год.
static GLUED_YEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(20\d{2})г").unwrap());
static BARE_YEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b20\d{2}\b").unwrap());

/// Кусок текста перед совпадением в пределах фразы.
fn clause(prefix: &str, sentence_dots: bool) -> &str {
    let clause = prefix.rsplit(['!', '?', ';', '\n']).next().unwrap_or(prefix);
    if sentence_dots {
        clause.rsplit(". ").next().unwrap_or(clause)
    } else {
        clause
    }
}

/// «2000 ₽», «2000 руб.» — это сумма, а не год.
fn is_money(after: &str) -> bool {
    let after = after.trim_start();
    ["₽", "руб", "р.", "р ", "тыс", "$", "€", "у.е"].iter().any(|unit| after.starts_with(unit))
        || after == "р"
}

/// Последний год, названный раньше в той же фразе: «Даты выезда в 2025 году: 22-23 февраля».
fn year_in(context: &str) -> Option<i32> {
    BARE_YEAR
        .find_iter(context)
        .filter(|year| !is_money(&context[year.end()..]))
        .last()
        .and_then(|year| year.as_str().parse().ok())
}

fn deadlines(text: &str, today: NaiveDate) -> Vec<(&'static str, Option<NaiveDate>)> {
    const TRIP_OVER: &str = "Указанный период выездов завершился";
    const OFFER_OVER: &str = "Срок предложения истёк";
    static END: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?:\b(?:по|до|вплоть до|не позднее)\s+|[-–—]\s*|(?:заканчивается|завершается|истекает)\s+)$"
    ).unwrap()
    });
    static TRIP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"даты поезд|даты выезд|период выезд|(?:выезды|заезды)\s+(?:с |до |по )|(?:тур|экскурсия) проводится"
    ).unwrap()
    });
    let text = GLUED_YEAR.replace_all(text, "$1 г");
    let text = text.as_ref();
    // Самый поздний срок по каждой причине. Список выездов, где часть дат ещё
    // впереди, не устарел: смотрим на последнюю дату, а не на каждую.
    let mut latest: Vec<(&'static str, NaiveDate)> = Vec::new();
    let mut unclear = false;
    for date in DATE.captures_iter(text) {
        let span = date.get(0).unwrap();
        let context = clause(&text[..span.start()], false);
        if !END.is_match(context) || HISTORY.is_match(context) {
            continue;
        }
        let reason = if TRIP.is_match(context) && !OFFER.is_match(context) {
            TRIP_OVER
        } else if OFFER.is_match(context) {
            OFFER_OVER
        } else {
            continue;
        };
        let day = date["day"].parse().unwrap();
        let month = date
            .name("num")
            .map(|m| m.as_str().parse().unwrap())
            .or_else(|| {
                MONTHS
                    .iter()
                    .position(|month| *month == &date["month"])
                    .map(|index| index as u32 + 1)
            })
            .unwrap();
        let year = date
            .name("year")
            .or_else(|| date.name("yearnum"))
            .and_then(|year| year.as_str().parse().ok())
            .or_else(|| year_in(context));
        match year.and_then(|year| NaiveDate::from_ymd_opt(year, month, day)) {
            Some(end) => match latest.iter_mut().find(|(known, _)| *known == reason) {
                Some((_, known)) => *known = (*known).max(end),
                None => latest.push((reason, end)),
            },
            // Без года «с 1 мая по 30 сентября» — обычный ежегодный сезон. Сомнение
            // вызывает только акция без года, срок которой в этом году уже прошёл.
            None if reason == OFFER_OVER => {
                unclear |= NaiveDate::from_ymd_opt(today.year(), month, day)
                    .is_some_and(|end| end < today);
            }
            None => {}
        }
    }
    let mut results: Vec<_> = latest
        .into_iter()
        .filter(|(_, end)| *end < today)
        .map(|(reason, end)| (reason, Some(end)))
        .collect();
    if unclear && !results.iter().any(|(reason, _)| *reason == OFFER_OVER) {
        results.push(("Уточнить год окончания", None));
    }
    if let Some(hit) = past_year(text, today)
        && results.is_empty()
    {
        results.push(hit);
    }
    results
}

/// «Цены на 2025 год», «акция «Лето 2025»», «расписание на 2025»: прошедший год
/// в нескольких словах после цены, акции или расписания. Годы внутри полных дат
/// разбирает `deadlines`.
fn past_year(text: &str, today: NaiveDate) -> Option<(&'static str, Option<NaiveDate>)> {
    /// Сколько слов перед годом смотреть: «программа действует с мая по сентябрь 2024».
    const WINDOW: usize = 6;
    static YEAR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?P<first>20\d{2})(?:\s*[/–—-]\s*(?P<last>20\d{2}))?\b").unwrap()
    });
    static SCHEDULE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b(?:расписани|навигаци|выезд|заезд)").unwrap());
    // «с 2010 года», «основан в 2015», «в 2010-х» — история, а не условия.
    static SINCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:\bс|\bначиная с|основан\w*(?: в)?)\s+$").unwrap());
    let dates: Vec<_> = DATE.find_iter(text).map(|date| date.range()).collect();
    for year in YEAR.captures_iter(text) {
        let span = year.get(0).unwrap();
        let after = &text[span.end()..];
        if dates
            .iter()
            .any(|date| date.start < span.end() && span.start() < date.end)
            || after.starts_with("-х")
            || after.starts_with("х ")
            || is_money(after)
        {
            continue;
        }
        let context = clause(&text[..span.start()], true);
        let words: Vec<_> = context.split_whitespace().collect();
        let near = words[words.len().saturating_sub(WINDOW)..].join(" ");
        if !(OFFER.is_match(&near) || SCHEDULE.is_match(&near))
            || HISTORY.is_match(context)
            || SINCE.is_match(context)
        {
            continue;
        }
        let last: i32 = year
            .name("last")
            .unwrap_or_else(|| year.name("first").unwrap())
            .as_str()
            .parse()
            .unwrap();
        if last < today.year() {
            return Some(("Указан прошедший год", None));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    #[tokio::test]
    async fn prefetched_page_is_used_for_the_same_url_without_a_new_request() {
        let html = r#"<script id="page_data">{"type":"excursion","id":7}</script>
        <main><h1>Парк</h1><section id="section_description"><p>Кормим альпаки.</p></section></main>"#;
        let fetched = |url: &str, html: Result<String>| FetchedPage { url: url.into(), html };
        // Относительная ссылка из админки сводится к тому же адресу, что и у заранее прочитанной страницы.
        let page = check_page("/walk/park/", "альпаки", Some(fetched("https://excurspb.ru/walk/park/", Ok(html.into()))))
            .await
            .unwrap();
        assert_eq!(page.url, "https://excurspb.ru/walk/park/");
        assert_eq!(page.hits[0].reason, "Совпадение по фразе");
        // Ошибка заранее прочитанной страницы доходит до проверки, а не теряется.
        let failed = check_page("/walk/park/", "", Some(fetched("https://excurspb.ru/walk/park/", Err(Error::bad("Сайт вернул HTTP 503")))))
            .await;
        assert!(failed.is_err_and(|error| error.1.contains("503")));
    }

    #[test]
    fn distinguishes_booking_deadline_from_future_departures() {
        let today = day(2026, 12, 6);
        let html = r#"<script id="page_data">{"type":"tour","id":1836}</script>
        <main><h1>Зимние водопады</h1><section id="section_description">
        <p>Даты выездов: с 15 октября 2026 по 14 апреля 2027.</p>
        <p>Цены указаны по акции — при бронировании с 16 сентября 2026 по 31 октября 2026.</p>
        <p>Скидки детям до 7 лет. Выезд в 09:00.</p>
        </section><section id="section_reviews"><p>Скидка до 5 марта 2025</p></section></main>"#;
        let card = inspect(html, &[], today).unwrap().unwrap();
        assert_eq!(card.id, "1836");
        assert_eq!(card.hits.len(), 1);
        assert_eq!(card.hits[0].end, Some(day(2026, 10, 31)));
        assert!(
            inspect(html, &search_phrases("альпаки"), today)
                .unwrap()
                .unwrap()
                .hits
                .is_empty()
        );
        assert_eq!(
            inspect(html, &search_phrases("  АЛЬПАКИ  \n\nДЕТЯМ ДО 7"), today)
                .unwrap()
                .unwrap()
                .hits[0]
                .reason,
            "Совпадение по фразе"
        );
        assert!(deadlines("промокод действует по 6 декабря 2026", today).is_empty());
    }

    #[test]
    fn date_without_year_is_flagged_only_once_it_has_passed_this_year() {
        let today = day(2026, 12, 6);
        assert_eq!(
            deadlines("спецпредложение до 1 апреля", today),
            vec![("Уточнить год окончания", None)]
        );
        assert!(deadlines("скидка 10% до 31 декабря", today).is_empty());
    }

    #[test]
    fn flags_past_years_next_to_prices_and_seasons_only() {
        let today = day(2026, 12, 6);
        let flagged = [
            "цены на 2025 год: 3500 ₽",
            "акция «лето 2025» для школьников",
            "расписание на сезон 2025",
        ];
        for text in flagged {
            assert_eq!(
                deadlines(text, today),
                vec![("Указан прошедший год", None)],
                "{text}"
            );
        }
        let clean = [
            "цены на сезон 2026/2027",
            "сезон 2025/2026 открыт, цены прежние",
            "мы работаем с 2010 года, цены доступные",
            "скидка действовала в 2025 году",
            "тарифы как в 2010-х",
            "дворец построен в 1754 году, цена билета 900 ₽",
            "скидка до 31 декабря 2025",
        ];
        for text in clean[..6].iter() {
            assert!(deadlines(text, today).is_empty(), "{text}");
        }
        // Полная дата даёт свою причину, а не «прошедший год».
        assert_eq!(
            deadlines(clean[6], today),
            vec![("Срок предложения истёк", Some(day(2025, 12, 31)))]
        );
    }

    /// Ложные срабатывания из выгрузки 6 декабря 2026 года.
    #[test]
    fn ignores_history_amounts_and_words_that_only_contain_a_trigger() {
        let today = day(2026, 12, 6);
        let clean = [
            // «цена» внутри «меценатами»
            "doc art gallery основана меценатами борисом и людмилой ошкуковыми в 2021 году.",
            // сумма, а не год
            "доплата за иностранного туриста — 2000 ₽.",
            "доплата для иностранных туристов — 2000 руб.",
            "до 15 декабря скидка 2000 руб. на всё за ранний выкуп!",
            "скидка на дополнительное место – 2000 руб. (3 человек в номере).",
            // история театра
            "это первый в россии профессиональный театр кукол с почти вековой богатой историей (в театральном сезоне 2018-2019 гг. ему исполнится 100 лет).",
            // ежегодный сезон без года
            "внимание! экскурсия проводится с период с 1 мая по 30 сентября.",
            "внимание! на заезды с 5 мая по 30 сентября вместо посещения музея будет прогулка по волге.",
            // часть выездов ещё впереди
            "даты выезда в 2026 году: 8-9 февраля, 5-6 апреля, 11-12 октября, 13-14 декабря.",
        ];
        for text in clean {
            assert!(deadlines(text, today).is_empty(), "{text}");
        }
    }

    #[test]
    fn real_outdated_conditions_from_the_export_are_still_found() {
        let today = day(2026, 12, 6);
        let cases: [(&str, (&str, Option<NaiveDate>)); 7] = [
            ("✨ актуальные цены на 2024 год уточняйте у менеджеров.", ("Указан прошедший год", None)),
            ("программа действует с мая по сентябрь 2024 г.", ("Указан прошедший год", None)),
            ("предложения по встрече нового 2024 года (оплачивается отдельно, стоимость уточняйте при бронировании):", ("Указан прошедший год", None)),
            // «2024г.» слитно
            ("тур проводится с 6 июля 2024 г. по 16 ноября 2024г.", ("Указанный период выездов завершился", Some(day(2024, 11, 16)))),
            // год назван в начале фразы
            ("даты выезда в 2025 году: 22-23 февраля, 19-20 апреля, 15-16 ноября.", ("Указанный период выездов завершился", Some(day(2025, 11, 16)))),
            // из нескольких сроков берём самый поздний
            ("доплата за одноместное размещение: 20/05-10/07/2023 – 7500 рублей, 09/10-22/12/2023 & 11/01-31/03/2024 – 3700 рублей.", ("Срок предложения истёк", Some(day(2024, 3, 31)))),
            ("(период действия цены - заказ до 15.02.2026)", ("Срок предложения истёк", Some(day(2026, 2, 15)))),
        ];
        for (text, expected) in cases {
            assert_eq!(deadlines(text, today), vec![expected], "{text}");
        }
    }

    #[test]
    fn sitemap_pages_without_program_data_are_not_programs() {
        let today = day(2026, 12, 6);
        let article = "<main><h1>Куда сходить зимой</h1><p>Скидка до 1 мая 2025</p></main>";
        assert!(inspect(article, &[], today).unwrap().is_none());
        let section = r#"<script id="page_data">{"type":"section"}</script><main><h1>Пешие</h1></main>"#;
        assert!(inspect(section, &[], today).unwrap().is_none());
    }

    #[test]
    fn accepts_relative_and_absolute_card_links() {
        assert_eq!(
            page_url("/walk/nevskiy/").unwrap().as_str(),
            "https://excurspb.ru/walk/nevskiy/"
        );
        assert_eq!(
            page_url(" https://excurspb.ru/walk/nevskiy/?utm=1#top ").unwrap().as_str(),
            "https://excurspb.ru/walk/nevskiy/"
        );
        assert!(page_url("//evil.example/x").is_none());
        assert!(page_url("https://evil.example/walk/").is_none());
        assert!(page_url("").is_none());
    }
}
