use crate::{
    cms::{image_type, read_runtime_secret},
    error::{Error, Result},
};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use image::{
    DynamicImage, ImageDecoder, ImageReader, Limits, codecs::jpeg::JpegEncoder,
    imageops::FilterType,
};
use reqwest::{Client, RequestBuilder, StatusCode, Url, header::RETRY_AFTER};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    io::Cursor,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{sync::Mutex, time::Instant};
use uuid::Uuid;

const COMMONS_PAGE_SIZE: u64 = 18;
const COMMONS_MAX_RETRY_WAIT: Duration = Duration::from_secs(15);
static COMMONS_RETRY_AT: Mutex<Option<Instant>> = Mutex::const_new(None);

#[derive(Serialize, Deserialize)]
pub struct Photo {
    pub id: String,
    pub title: String,
    pub url: String,
    pub thumbnail: String,
    pub source: String,
    pub author: String,
    pub license: String,
    pub license_url: String,
    pub width: u64,
    pub height: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub author_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub download_location: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub download_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<ShootingLocation>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_on: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ShootingLocation {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub city: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub country: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinates: Option<Coordinates>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct Coordinates {
    latitude: f64,
    longitude: f64,
}

impl Coordinates {
    fn read(latitude: &Value, longitude: &Value) -> Option<Self> {
        fn number(value: &Value) -> Option<f64> {
            value
                .as_f64()
                .or_else(|| value.as_str()?.trim().parse().ok())
        }
        let (latitude, longitude) = (number(latitude)?, number(longitude)?);
        ((-90.0..=90.0).contains(&latitude)
            && (-180.0..=180.0).contains(&longitude)
            && (latitude != 0.0 || longitude != 0.0))
            .then_some(Self {
                latitude,
                longitude,
            })
    }

    fn distance_km(self, other: Self) -> f64 {
        let lat = (other.latitude - self.latitude).to_radians() / 2.0;
        let lon = (other.longitude - self.longitude).to_radians() / 2.0;
        let arc = lat.sin().powi(2)
            + self.latitude.to_radians().cos()
                * other.latitude.to_radians().cos()
                * lon.sin().powi(2);
        12_742.0 * arc.clamp(0.0, 1.0).sqrt().asin()
    }
}

pub struct PhotoArea {
    center: Coordinates,
    radius_km: f64,
}

impl PhotoArea {
    pub fn excludes(&self, photo: &ShootingLocation) -> bool {
        photo
            .coordinates
            .is_some_and(|point| self.center.distance_km(point) > self.radius_km)
    }
}

pub async fn photo_area(place: &str) -> Option<PhotoArea> {
    let page = photo_place(place).await?;
    area_from_page(&page)
}

#[derive(Default)]
pub struct PhotoPlace {
    pub area: Option<PhotoArea>,
    pub english: Option<String>,
    pub commons_category: Option<String>,
}

impl PhotoPlace {
    pub fn resolved(&self) -> bool {
        self.area.is_some() || self.english.is_some() || self.commons_category.is_some()
    }
}

pub async fn photo_place_details(place: &str) -> PhotoPlace {
    let Some(page) = photo_place(place).await else {
        return PhotoPlace::default();
    };
    if page["pageprops"].get("disambiguation").is_some() {
        return PhotoPlace::default();
    }
    let commons_category = if let Some(id) = page["pageprops"]["wikibase_item"].as_str() {
        commons_category(id).await
    } else {
        None
    };
    PhotoPlace {
        area: area_from_page(&page),
        english: page["langlinks"][0]["title"]
            .as_str()
            .filter(|title| !title.eq_ignore_ascii_case(place) && title.chars().count() <= 150)
            .map(str::to_owned),
        commons_category,
    }
}

async fn commons_category(id: &str) -> Option<String> {
    let item: Value = client()
        .ok()?
        .get("https://www.wikidata.org/w/api.php")
        .timeout(Duration::from_secs(5))
        .query(&[
            ("action", "wbgetentities"),
            ("format", "json"),
            ("ids", id),
            ("props", "sitelinks|claims"),
            ("sitefilter", "commonswiki"),
        ])
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    let item = &item["entities"][id];
    let category = item["sitelinks"]["commonswiki"]["title"]
        .as_str()
        .and_then(|title| title.strip_prefix("Category:"))
        .or_else(|| {
            item["claims"]["P373"]
                .as_array()?
                .iter()
                .filter(|claim| claim["rank"] != "deprecated")
                .find_map(|claim| claim["mainsnak"]["datavalue"]["value"].as_str())
        })?;
    (!category.contains(['"', '\\']) && category.chars().count() <= 120)
        .then(|| category.to_owned())
}

async fn photo_place(place: &str) -> Option<Value> {
    // Use only an exact article or its redirect. Free-text search can silently choose a namesake.
    if place.contains(['|', '#']) {
        return None;
    }
    let endpoint = if place.chars().any(|c| matches!(c, 'А'..='я' | 'ё' | 'Ё')) {
        "https://ru.wikipedia.org/w/api.php"
    } else {
        "https://en.wikipedia.org/w/api.php"
    };
    let response: Value = client()
        .ok()?
        .get(endpoint)
        .timeout(Duration::from_secs(5))
        .query(&[
            ("action", "query"),
            ("format", "json"),
            ("formatversion", "2"),
            ("redirects", "1"),
            ("prop", "coordinates|langlinks|pageprops"),
            ("lllang", "en"),
            ("ppprop", "wikibase_item|disambiguation"),
            ("coprimary", "primary"),
            ("coprop", "type|dim"),
            ("titles", place.trim()),
        ])
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    response["query"]["pages"].as_array()?.first().cloned()
}

fn area_from_page(page: &Value) -> Option<PhotoArea> {
    let point = page["coordinates"].as_array()?.first()?;
    if matches!(
        point["type"].as_str(),
        Some("country" | "adm1st" | "adm2nd")
    ) {
        return None;
    }
    let center = Coordinates::read(&point["lat"], &point["lon"])?;
    let radius_km = point["dim"].as_f64().unwrap_or_default() / 2000.0 + 50.0;
    Some(PhotoArea { center, radius_km })
}

pub async fn search(query: &str, platform: &str, provider: &str) -> Result<Vec<Photo>> {
    Ok(search_page(query, platform, provider, 1).await?.photos)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhotoPage {
    pub photos: Vec<Photo>,
    pub(crate) has_more: bool,
    pub(crate) result_ids: Vec<String>,
}

pub async fn search_page(
    query: &str,
    platform: &str,
    provider: &str,
    page: u32,
) -> Result<PhotoPage> {
    if page == 0 {
        return Err(Error::bad("Номер страницы должен быть положительным"));
    }
    if !["site", "dzen"].contains(&platform) {
        return Err(Error::bad("Выберите площадку"));
    }
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 160 {
        return Err(Error::bad("Укажите поисковый запрос до 160 символов"));
    }
    let http = client()?;
    match provider {
        "commons" => commons(&http, query, platform, page).await,
        "pexels" | "unsplash" => stock(&http, query, platform, provider, page).await,
        _ => Err(Error::bad("Неизвестный источник фото")),
    }
}

fn client() -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("ProgulkiEditorial/0.1 (https://excurspb.ru/)")
        .build()
        .map_err(Error::internal)
}

fn fits(width: u64, height: u64, platform: &str) -> bool {
    if platform == "site" {
        width >= 800 && height > 0 && width.saturating_mul(4) >= height.saturating_mul(5)
    } else {
        width.min(height) >= 700
    }
}

async fn commons(http: &Client, query: &str, platform: &str, page: u32) -> Result<PhotoPage> {
    let request = http
        .get("https://commons.wikimedia.org/w/api.php")
        .query(&[
            ("action", "query"),
            ("format", "json"),
            ("formatversion", "2"),
            ("generator", "search"),
            ("gsrnamespace", "6"),
            ("gsrsearch", query),
            ("gsrlimit", &COMMONS_PAGE_SIZE.to_string()),
            (
                "gsroffset",
                &((u64::from(page) - 1) * COMMONS_PAGE_SIZE).to_string(),
            ),
            ("prop", "imageinfo"),
            ("iiprop", "url|size|mime|extmetadata"),
            ("iiurlwidth", "420"),
            (
                "iiextmetadatafilter",
                "LicenseShortName|LicenseUrl|Artist|Restrictions|GPSLatitude|GPSLongitude|ImageDescription|DateTimeOriginal",
            ),
        ]);
    let value = commons_response(request).await?;
    if value.get("error").is_some() {
        eprintln!("Wikimedia Commons search error: {}", value["error"]["code"]);
        return Err(Error::upstream("Wikimedia Commons вернул ошибку поиска"));
    }
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    let mut pages = value["query"]["pages"]
        .as_array()
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    pages.sort_by_key(|page| page["index"].as_u64().unwrap_or(u64::MAX));
    for page in pages {
        let item = &page["imageinfo"][0];
        let width = item["width"].as_u64().unwrap_or(0);
        let height = item["height"].as_u64().unwrap_or(0);
        let license = item["extmetadata"]["LicenseShortName"]["value"]
            .as_str()
            .unwrap_or_default();
        let lower = license.to_ascii_lowercase();
        let valid = lower.starts_with("cc by ")
            || lower.starts_with("cc by-sa ")
            || ["cc0", "public domain", "pdm"].contains(&lower.as_str());
        let original = item["url"].as_str().unwrap_or_default();
        let thumb = item["thumburl"].as_str().unwrap_or(original);
        let source = item["descriptionurl"].as_str().unwrap_or_default();
        let restrictions = item["extmetadata"]["Restrictions"]["value"]
            .as_str()
            .unwrap_or_default();
        if !valid
            || !fits(width, height, platform)
            || !restrictions.trim().is_empty()
            || !matches!(item["mime"].as_str(), Some("image/jpeg" | "image/png"))
            || !is_https_host(original, "upload.wikimedia.org")
            || !(is_https_host(thumb, "thumb.wikimedia.org")
                || is_https_host(thumb, "upload.wikimedia.org"))
            || !is_https_host(source, "commons.wikimedia.org")
            || !seen.insert(original.to_owned())
        {
            continue;
        }
        let author = crate::materials::plain_text(
            item["extmetadata"]["Artist"]["value"]
                .as_str()
                .unwrap_or_default(),
        );
        if lower.starts_with("cc by") && author.trim().is_empty() {
            continue;
        }
        let license_url = item["extmetadata"]["LicenseUrl"]["value"]
            .as_str()
            .unwrap_or_default();
        results.push(Photo {
            id: format!("commons-{}", page["pageid"].as_u64().unwrap_or_default()),
            title: page["title"]
                .as_str()
                .unwrap_or("Фото")
                .trim_start_matches("File:")
                .to_owned(),
            url: original.into(),
            thumbnail: thumb.into(),
            source: source.into(),
            author: author.trim().to_owned(),
            license: license.into(),
            license_url: if license_url.starts_with("https://") {
                license_url.into()
            } else {
                String::new()
            },
            width,
            height,
            author_url: String::new(),
            provider: "commons".into(),
            download_location: String::new(),
            download_url: String::new(),
            location: Coordinates::read(
                &item["extmetadata"]["GPSLatitude"]["value"],
                &item["extmetadata"]["GPSLongitude"]["value"],
            )
            .map(|coordinates| ShootingLocation {
                name: String::new(),
                city: String::new(),
                country: String::new(),
                coordinates: Some(coordinates),
            }),
            description: crate::materials::plain_text(
                item["extmetadata"]["ImageDescription"]["value"]
                    .as_str()
                    .unwrap_or_default(),
            )
            .chars()
            .take(360)
            .collect(),
            captured_on: item["extmetadata"]["DateTimeOriginal"]["value"]
                .as_str()
                .and_then(commons_capture_date),
        });
    }
    Ok(PhotoPage {
        photos: results,
        has_more: value["continue"]["gsroffset"].is_number(),
        result_ids: value["query"]["pages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["pageid"].as_u64().map(|id| id.to_string()))
            .collect(),
    })
}

async fn commons_response(request: RequestBuilder) -> Result<Value> {
    // Serialize Commons searches across route stops and share the server's cooldown.
    let mut retry_at = COMMONS_RETRY_AT.lock().await;
    let delayed = || Error::upstream("Wikimedia Commons временно ограничила поиск фото");
    for attempt in 0..2 {
        if let Some(until) = *retry_at {
            if until.saturating_duration_since(Instant::now()) > COMMONS_MAX_RETRY_WAIT {
                return Err(delayed());
            }
            tokio::time::sleep_until(until).await;
            *retry_at = None;
        }
        let response = request
            .try_clone()
            .ok_or_else(|| Error::internal("Не удалось повторить поиск Wikimedia Commons"))?
            .send()
            .await
            .map_err(|_| Error::upstream("Wikimedia Commons не ответила"))?;
        match response.status() {
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                let wait = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| {
                        if let Ok(seconds) = value.parse::<u64>() {
                            return Some(Duration::from_secs(seconds));
                        }
                        let until = DateTime::parse_from_rfc2822(value).ok()?;
                        Some(until.signed_duration_since(Utc::now()).to_std().unwrap_or_default())
                    })
                    .unwrap_or(Duration::from_secs(5 * (attempt + 1)));
                eprintln!(
                    "Wikimedia Commons search: {}, retry after {wait:?}",
                    response.status()
                );
                *retry_at = Instant::now().checked_add(wait);
            }
            status if status.is_success() => {
                return response.json().await.map_err(|_| {
                    Error::upstream("Не удалось прочитать результаты Wikimedia Commons")
                });
            }
            status => {
                eprintln!("Wikimedia Commons search: {status}");
                return Err(Error::upstream("Wikimedia Commons отклонила поиск"));
            }
        }
    }
    Err(delayed())
}

fn commons_capture_date(value: &str) -> Option<String> {
    let text = crate::materials::plain_text(value);
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text.strip_prefix("Taken on ").unwrap_or(&text);
    let text = text.strip_suffix(" (according to Exif data)").unwrap_or(text);
    let date = ["%Y-%m-%d", "%e %B %Y"]
        .into_iter()
        .find_map(|format| NaiveDate::parse_from_str(text, format).ok())
        .or_else(|| {
            [
                "%Y-%m-%d %H:%M:%S",
                "%Y-%m-%d %H:%M",
                "%Y:%m:%d %H:%M:%S",
                "%e %B %Y, %H:%M:%S",
            ]
            .into_iter()
            .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
            .map(|timestamp| timestamp.date())
        })
        .or_else(|| {
            DateTime::parse_from_rfc3339(text)
                .ok()
                .map(|timestamp| timestamp.date_naive())
        })?;
    Some(date.to_string())
}

fn stock_key(name: &str, label: &str) -> Result<String> {
    read_runtime_secret(name)?
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| Error::bad(format!("Подключите ключ API {label}")))
}

async fn stock(
    http: &Client,
    query: &str,
    platform: &str,
    provider: &str,
    page: u32,
) -> Result<PhotoPage> {
    let (endpoint, label, auth, collection, per_page) = if provider == "pexels" {
        (
            "https://api.pexels.com/v1/search",
            "Pexels",
            stock_key("PEXELS_API_KEY", "Pexels")?,
            "photos",
            "36",
        )
    } else {
        (
            "https://api.unsplash.com/search/photos",
            "Unsplash",
            format!(
                "Client-ID {}",
                stock_key("UNSPLASH_ACCESS_KEY", "Unsplash")?
            ),
            "results",
            "30",
        )
    };
    let mut request = http
        .get(endpoint)
        .header("Authorization", auth)
        .query(&[("query", query), ("per_page", per_page)])
        .query(&[("page", page)]);
    if platform == "site" {
        request = request.query(&[("orientation", "landscape")]);
    }
    let value: Value = request
        .send()
        .await
        .map_err(|_| Error::upstream(format!("{label} не ответил")))?
        .error_for_status()
        .map_err(|error| stock_error(label, error))?
        .json()
        .await
        .map_err(|_| Error::upstream(format!("Не удалось прочитать результаты {label}")))?;
    let rows = value[collection]
        .as_array()
        .ok_or_else(|| Error::upstream(format!("{label} вернул неизвестный формат")))?;
    let mut seen = HashSet::new();
    Ok(PhotoPage {
        photos: rows
            .iter()
            .filter_map(|row| stock_photo(row, provider, platform))
            .filter(|photo| seen.insert(photo.id.clone()))
            .collect(),
        has_more: if provider == "pexels" {
            value["next_page"]
                .as_str()
                .is_some_and(|url| !url.is_empty())
        } else {
            value["total_pages"]
                .as_u64()
                .is_some_and(|total| u64::from(page) < total)
        },
        result_ids: rows
            .iter()
            .filter_map(|row| {
                row["id"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| row["id"].as_u64().map(|id| id.to_string()))
            })
            .collect(),
    })
}

fn stock_error(label: &str, error: reqwest::Error) -> Error {
    let detail = match error.status().map(|status| status.as_u16()) {
        Some(401 | 403) => "отклонил ключ API",
        Some(429) => "достиг лимита запросов",
        _ => "отклонил запрос",
    };
    Error::upstream(format!("{label} {detail}"))
}

fn unsplash_referral(link: &str) -> Option<String> {
    if !is_https_host(link, "unsplash.com") {
        return None;
    }
    let mut url = Url::parse(link).ok()?;
    url.query_pairs_mut()
        .append_pair("utm_source", "progulki_editorial")
        .append_pair("utm_medium", "referral");
    Some(url.into())
}

fn unsplash_download(link: &str) -> Option<Url> {
    if !is_https_host(link, "api.unsplash.com") {
        return None;
    }
    let url = Url::parse(link).ok()?;
    let path: Vec<_> = url.path_segments()?.collect();
    match path.as_slice() {
        ["photos", id, "download"]
            if !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') =>
        {
            Some(url)
        }
        _ => None,
    }
}

fn unsplash_location(row: &Value) -> Option<ShootingLocation> {
    let location = &row["location"];
    let text = |key| {
        location[key]
            .as_str()
            .unwrap_or_default()
            .trim()
            .chars()
            .take(100)
            .collect::<String>()
    };
    let (name, city, country) = (text("name"), text("city"), text("country"));
    let coordinates = Coordinates::read(
        &location["position"]["latitude"],
        &location["position"]["longitude"],
    );
    (!name.is_empty() || !city.is_empty() || !country.is_empty() || coordinates.is_some())
        .then_some(ShootingLocation {
            name,
            city,
            country,
            coordinates,
        })
}

pub async fn unsplash_photo_location(
    http: &Client,
    photo: &Photo,
) -> Result<Option<ShootingLocation>> {
    let mut url = unsplash_download(&photo.download_location)
        .ok_or_else(|| Error::bad("Не удалось открыть карточку фото на Unsplash"))?;
    url.path_segments_mut()
        .map_err(|_| Error::bad("Не удалось открыть карточку фото на Unsplash"))?
        .pop();
    url.set_query(None);
    let key = stock_key("UNSPLASH_ACCESS_KEY", "Unsplash")?;
    let result: Value = http
        .get(url)
        .header("Authorization", format!("Client-ID {key}"))
        .send()
        .await
        .map_err(|_| Error::upstream("Unsplash не ответил"))?
        .error_for_status()
        .map_err(|error| stock_error("Unsplash", error))?
        .json()
        .await
        .map_err(|_| Error::upstream("Не удалось прочитать место съёмки на Unsplash"))?;
    Ok(unsplash_location(&result))
}

fn stock_photo(row: &Value, provider: &str, platform: &str) -> Option<Photo> {
    let (width, height) = (row["width"].as_u64()?, row["height"].as_u64()?);
    if !fits(width, height, platform) {
        return None;
    }
    let (
        id,
        title,
        url,
        thumbnail,
        source,
        author,
        author_url,
        license,
        license_url,
        download_location,
        host,
    ) = if provider == "pexels" {
        let source = row["url"].as_str()?;
        let author_url = row["photographer_url"].as_str()?;
        if !is_https_host(source, "www.pexels.com") || !is_https_host(author_url, "www.pexels.com")
        {
            return None;
        }
        (
            row["id"].as_u64()?.to_string(),
            row["alt"].as_str(),
            row["src"]["original"].as_str()?,
            row["src"]["medium"].as_str()?,
            source.to_owned(),
            row["photographer"].as_str()?,
            author_url.to_owned(),
            "Pexels License",
            "https://www.pexels.com/license/",
            "",
            "images.pexels.com",
        )
    } else {
        let download = row["links"]["download_location"].as_str()?;
        unsplash_download(download)?;
        (
            row["id"].as_str()?.to_owned(),
            row["description"]
                .as_str()
                .or_else(|| row["alt_description"].as_str()),
            row["urls"]["regular"].as_str()?,
            row["urls"]["small"].as_str()?,
            unsplash_referral(row["links"]["html"].as_str()?)?,
            row["user"]["name"].as_str()?,
            unsplash_referral(row["user"]["links"]["html"].as_str()?)?,
            "Unsplash License",
            "https://unsplash.com/license",
            download,
            "images.unsplash.com",
        )
    };
    if author.trim().is_empty() || !is_https_host(url, host) || !is_https_host(thumbnail, host) {
        return None;
    }
    Some(Photo {
        id: format!("{provider}-{id}"),
        title: title
            .filter(|title| !title.trim().is_empty())
            .unwrap_or("Фото")
            .to_owned(),
        url: url.into(),
        thumbnail: thumbnail.into(),
        source,
        author: author.into(),
        license: license.into(),
        license_url: license_url.into(),
        width,
        height,
        author_url,
        provider: provider.into(),
        download_location: download_location.into(),
        download_url: if provider == "unsplash" {
            row["urls"]["full"]
                .as_str()
                .filter(|url| is_https_host(url, "images.unsplash.com"))
                .unwrap_or_default()
                .into()
        } else {
            String::new()
        },
        location: if provider == "unsplash" {
            unsplash_location(row)
        } else {
            None
        },
        description: String::new(),
        captured_on: None,
    })
}

pub async fn select_unsplash(link: &str) -> Result<()> {
    let url =
        unsplash_download(link).ok_or_else(|| Error::bad("Недействительная ссылка Unsplash"))?;
    let key = stock_key("UNSPLASH_ACCESS_KEY", "Unsplash")?;
    client()?
        .get(url)
        .header("Authorization", format!("Client-ID {key}"))
        .send()
        .await
        .map_err(|_| Error::upstream("Unsplash не ответил"))?
        .error_for_status()
        .map_err(|error| stock_error("Unsplash", error))?;
    Ok(())
}

pub fn valid_unsplash_selection(value: &Value) -> bool {
    serde_json::from_value::<Photo>(value.clone()).is_ok_and(|photo| {
        photo.provider == "unsplash"
            && photo.id.starts_with("unsplash-")
            && is_https_host(&photo.url, "images.unsplash.com")
            && is_https_host(&photo.thumbnail, "images.unsplash.com")
            && is_https_host(&photo.source, "unsplash.com")
            && is_https_host(&photo.author_url, "unsplash.com")
            && !photo.author.trim().is_empty()
    })
}

fn is_https_host(string: &str, host: &str) -> bool {
    Url::parse(string).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some(host)
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
    })
}

pub(crate) fn editorial_photo_stem(title: &str) -> String {
    let mut name = String::new();
    for letter in title.chars().flat_map(char::to_lowercase) {
        if name.len() >= 85 {
            break;
        }
        if letter.is_ascii_alphanumeric() {
            name.push(letter);
            continue;
        }
        let latin = match letter {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' | 'ё' | 'э' => "e",
            'ж' => "zh",
            'з' => "z",
            'и' => "i",
            'й' => "y",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "kh",
            'ц' => "ts",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "shch",
            'ы' => "y",
            'ю' => "yu",
            'я' => "ya",
            'ъ' | 'ь' => "",
            _ if name.is_empty() || name.ends_with('-') => "",
            _ => "-",
        };
        name.push_str(latin);
    }
    let name = name.trim_end_matches('-');
    if name.is_empty() { "foto" } else { name }.to_owned()
}

pub fn editorial_filename(title: &str) -> String {
    let suffix = Uuid::new_v4().simple().to_string();
    format!("{}-{}", editorial_photo_stem(title), &suffix[..8])
}

const CMS_PHOTO_WIDTH: u32 = 1280;
const CMS_PHOTO_MIN_WIDTH: u32 = 960;
const CMS_PHOTO_BYTES: usize = 2 * 1024 * 1024;

pub async fn download_for_cms(url: &str, thumbnail: Option<&str>, enhance: bool) -> Result<Vec<u8>> {
    if !["images.pexels.com", "upload.wikimedia.org"]
        .iter()
        .any(|host| is_https_host(url, host))
    {
        return Err(Error::bad(
            "Для загрузки выберите фотографию из Pexels или Wikimedia Commons",
        ));
    }
    let mut url = Url::parse(url).map_err(Error::internal)?;
    let http = client()?;
    let mut candidates = Vec::new();
    if url.host_str() == Some("images.pexels.com") {
        for width in [CMS_PHOTO_WIDTH, CMS_PHOTO_MIN_WIDTH] {
            url.set_query(Some(&format!("auto=compress&cs=tinysrgb&fm=jpg&w={width}")));
            candidates.push((url.clone(), CMS_PHOTO_BYTES));
        }
    } else {
        for width in [CMS_PHOTO_MIN_WIDTH, CMS_PHOTO_WIDTH] {
            if let Some(sized) = thumbnail.and_then(|thumb| commons_upload_thumbnail(thumb, width)) {
                candidates.push((sized, 8 * 1024 * 1024));
            }
        }
        candidates.push((url, 24 * 1024 * 1024));
    }

    let mut failure = Error::bad(format!(
        "Не нашлась версия фото шириной {CMS_PHOTO_MIN_WIDTH}–{CMS_PHOTO_WIDTH} px и размером до 2 МБ"
    ));
    for (url, limit) in candidates {
        let bytes = match download_limited(&http, url, limit).await {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(error) => {
                failure = error;
                continue;
            }
        };
        match tokio::task::spawn_blocking(move || prepare_photo_for_cms(bytes, enhance))
            .await
            .map_err(Error::internal)?
        {
            Ok(bytes) => return Ok(bytes),
            Err(error) => failure = error,
        }
    }
    Err(failure)
}

fn commons_upload_thumbnail(thumbnail: &str, target_width: u32) -> Option<Url> {
    if !["upload.wikimedia.org", "thumb.wikimedia.org"]
        .iter()
        .any(|host| is_https_host(thumbnail, host))
    {
        return None;
    }
    let mut url = Url::parse(thumbnail).ok()?;
    let (parent, file) = url.path().rsplit_once('/')?;
    let (width, name) = file.split_once("px-")?;
    if !parent.contains("/thumb/") || width.parse::<u32>().is_err() || name.is_empty() {
        return None;
    }
    url.set_path(&format!("{parent}/{target_width}px-{name}"));
    Some(url)
}

fn prepare_photo_for_cms(bytes: Vec<u8>, enhance: bool) -> Result<Vec<u8>> {
    let invalid = |_| Error::bad("Не удалось обработать фото для загрузки");
    let mut reader = ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(Error::internal)?;
    if !matches!(reader.format(), Some(image::ImageFormat::Jpeg | image::ImageFormat::Png)) {
        return Err(Error::bad("Загрузите изображение JPEG или PNG"));
    }
    let mut limits = Limits::default();
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(invalid)?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > 24_000_000 {
        return Err(Error::bad("Слишком большое фото. Версия 960 px недоступна"));
    }
    let orientation = decoder.orientation().map_err(invalid)?;
    let mut photo = DynamicImage::from_decoder(decoder).map_err(invalid)?;
    photo.apply_orientation(orientation);
    if photo.width() < CMS_PHOTO_MIN_WIDTH {
        return Err(Error::bad(format!(
            "Фото {}×{} слишком маленькое. Нужна ширина от {CMS_PHOTO_MIN_WIDTH} px",
            photo.width(), photo.height()
        )));
    }
    if !enhance && photo.width() <= CMS_PHOTO_WIDTH
        && bytes.len() <= CMS_PHOTO_BYTES
    {
        return Ok(bytes);
    }
    if photo.width() > CMS_PHOTO_WIDTH {
        let height = (u64::from(photo.height()) * u64::from(CMS_PHOTO_WIDTH))
            .div_ceil(u64::from(photo.width())) as u32;
        photo = photo.resize_exact(CMS_PHOTO_WIDTH, height, FilterType::Lanczos3);
    }
    let mut photo = photo.into_rgb8();
    if enhance {
        let tones: [u8; 256] = std::array::from_fn(|value| {
            let level = value as f32 / 255.0;
            // A gentle curve keeps pure blacks and whites and lifts the midtones slightly.
            let adjusted = level + level * (1.0 - level) * (0.035 + 0.27 * (level - 0.5));
            (255.0 * adjusted).round() as u8
        });
        for channel in photo.as_mut() {
            *channel = tones[usize::from(*channel)];
        }
    }
    for quality in [86, 74] {
        let mut output = Vec::new();
        JpegEncoder::new_with_quality(&mut output, quality)
            .encode_image(&photo)
            .map_err(invalid)?;
        if output.len() <= CMS_PHOTO_BYTES {
            return Ok(output);
        }
    }
    Err(Error::bad("Не удалось уменьшить фото до 2 МБ"))
}

fn enhanced_photo_path(data: &Path, id: Uuid) -> PathBuf {
    data.join("images").join(format!("enhanced-{id}.jpg"))
}

pub async fn enhance_for_cms(data: &Path, url: &str, thumbnail: Option<&str>) -> Result<Uuid> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let _slot = SLOTS.try_acquire().map_err(|_| Error::conflict("Прогул уже улучшает несколько фото. Попробуйте чуть позже."))?;
    let bytes = download_for_cms(url, thumbnail, true).await?;
    let id = Uuid::new_v4();
    tokio::fs::write(enhanced_photo_path(data, id), bytes)
        .await
        .map_err(Error::internal)?;
    Ok(id)
}

pub async fn read_enhanced_photo(data: &Path, id: Uuid) -> Result<Vec<u8>> {
    tokio::fs::read(enhanced_photo_path(data, id))
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Error::missing("Улучшенная версия недоступна. Улучшите фото ещё раз.")
            } else {
                Error::internal(error)
            }
        })
}

async fn download_limited(http: &Client, url: Url, limit: usize) -> Result<Option<Vec<u8>>> {
    let mut response = http
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|_| Error::upstream("Фотобанк не отдал изображение"))?;
    let mut bytes = Vec::new();
    while let Some(part) = response
        .chunk()
        .await
        .map_err(|_| Error::upstream("Не удалось скачать фото"))?
    {
        if bytes.len() + part.len() > limit {
            return Ok(None);
        }
        bytes.extend_from_slice(&part);
    }
    Ok(Some(bytes))
}

pub async fn save_local(data_dir: &Path, original: &str, bytes: Vec<u8>) -> Result<Value> {
    let (ext, _) = image_type(&bytes)?;
    let filename = format!("{}.{}", Uuid::new_v4(), ext);
    let path: PathBuf = data_dir.join("images").join(&filename);
    tokio::fs::write(path, bytes)
        .await
        .map_err(Error::internal)?;
    let title = Path::new(original)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Фото");
    Ok(
        serde_json::json!({"id":filename,"title":title,"url":format!("/media/{filename}"),"thumbnail":format!("/media/{filename}")}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commons_upload_uses_standard_width_and_retains_escaped_filename() {
        let preview = "https://thumb.wikimedia.org/wikipedia/commons/thumb/a/ab/A%2BB.jpg/500px-A%2BB.jpg";
        let upload = commons_upload_thumbnail(preview, CMS_PHOTO_MIN_WIDTH).unwrap();
        assert_eq!(upload.as_str(), preview.replace("500px-", "960px-"));
    }

    #[test]
    fn cms_import_rejects_preview_sized_response() {
        let preview = image::RgbImage::new(500, 331);
        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes).encode_image(&preview).unwrap();
        let error = prepare_photo_for_cms(bytes, false).unwrap_err();
        assert!(error.1.contains("500×331"));
    }

    #[test]
    fn enhancement_adjusts_tones_without_resizing_an_upload_ready_photo() {
        let photo = image::RgbImage::from_fn(960, 64, |x, _| {
            let level = if x < 320 { 64 } else if x < 640 { 128 } else { 192 };
            image::Rgb([level; 3])
        });
        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes).encode_image(&photo).unwrap();
        assert_eq!(prepare_photo_for_cms(bytes.clone(), false).unwrap(), bytes);

        let enhanced = prepare_photo_for_cms(bytes, true).unwrap();
        assert!(enhanced.len() <= CMS_PHOTO_BYTES);
        let enhanced = image::load_from_memory(&enhanced).unwrap().to_rgb8();
        assert_eq!(enhanced.dimensions(), photo.dimensions());
        let tones = [160, 480, 800].map(|x| enhanced.get_pixel(x, 32)[0]);
        assert!(tones[0] <= 64 && tones[1] > 128 && tones[2] > 192);
        assert!(tones.into_iter().zip([64, 128, 192]).all(|(edited, original)| edited.abs_diff(original) <= 6));
    }

    #[test]
    fn cms_import_reduces_large_dimensions_even_when_original_fits_byte_limit() {
        let original = image::RgbImage::new(2560, 1600);
        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes).encode_image(&original).unwrap();
        assert!(bytes.len() <= CMS_PHOTO_BYTES);

        let upload = prepare_photo_for_cms(bytes, false).unwrap();
        let decoded = image::load_from_memory(&upload).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (1280, 800));
        assert!(upload.len() <= CMS_PHOTO_BYTES);
    }
}
