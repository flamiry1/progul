use jsonschema::{ValidationError, Validator, error::ValidationErrorKind};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::{collections::HashSet, sync::LazyLock};

const SCHEMA: &str = include_str!("program-reply.schema.json");
static FORMAT: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(SCHEMA).expect("Invalid program reply schema JSON"));
static VALIDATOR: LazyLock<Validator> =
    LazyLock::new(|| jsonschema::validator_for(&FORMAT).expect("Invalid program reply schema"));
static HOURS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?xi)^\s*(~\s*|(?:около|примерно|приблизительно)\s+)?(?:от\s+)?([0-9]+(?:[,.][0-9]+)?)\s*(?:ч\.?|час(?:а|ов)?)?\s*(?:(?:[-–—]\s*|до\s+)([0-9]+(?:[,.][0-9]+)?)\s*(?:ч\.?|час(?:а|ов)?)?)?\s*$",
    )
    .expect("Invalid hours pattern")
});

pub(crate) fn normalize_duration(fields: &mut Map<String, Value>) {
    let Some(duration) = fields.get_mut("duration") else {
        return;
    };
    let Some(hours) = duration.as_str().and_then(|value| HOURS.captures(value)) else {
        return;
    };
    let start = hours[2].replace('.', ",");
    let formatted = if let Some(end) = hours.get(3) {
        format!("{start}-{} ч.", end.as_str().replace('.', ","))
    } else if hours.get(1).is_some() {
        format!("~ {start} ч.")
    } else {
        format!("{start} ч.")
    };
    *duration = json!(formatted);
}

pub fn schema() -> String {
    FORMAT.to_string()
}

pub fn validate(raw: &str, action: Option<&str>) -> Result<Value, String> {
    let raw = raw.trim();
    let json = raw
        .strip_prefix("```")
        .and_then(|block| block.strip_suffix("```"))
        .map_or(raw, |block| {
            block
                .strip_prefix("json")
                .or_else(|| block.strip_prefix("JSON"))
                .unwrap_or(block)
        });
    let mut reply: Value = serde_json::from_str(json)
        .map_err(|error| format!("Ожидается один JSON-объект. {error}"))?;

    normalize(&mut reply);
    if let Err(error) = VALIDATOR.validate(&reply) {
        return Err(describe(error));
    }
    if let (Some(expected), Some(actual)) = (action, reply["action"].as_str())
        && expected != actual
    {
        return Err(format!(
            "Для выбранной операции требуется action: {expected}."
        ));
    }
    for key in ["sections", "photoMeta"] {
        if let Some(rows) = reply[key].as_array() {
            let mut ids = HashSet::new();
            if rows
                .iter()
                .any(|row| !ids.insert(row["id"].as_f64().unwrap_or_default() as u64))
            {
                return Err(format!("/{key}: ID записей должны быть уникальными."));
            }
        }
    }
    Ok(reply)
}

fn normalize(reply: &mut Value) {
    let Some(reply) = reply.as_object_mut() else {
        return;
    };
    let create = matches!(
        reply.get("action").and_then(Value::as_str),
        Some("create_excursion" | "create_tour")
    );
    let excursion = reply.get("action").and_then(Value::as_str) == Some("create_excursion");
    let mut duration = None;
    if let Some(fields) = reply.get_mut("fields").and_then(Value::as_object_mut) {
        // Старые ответы использовали title для названия карточки. SEO-ключ остаётся seo.title.
        if let Some(title) = fields.remove("title")
            && title.as_str().is_some_and(|s| !s.trim().is_empty())
        {
            fields.entry("name").or_insert(title);
        }
        if create {
            for key in ["pageId", "excursionTypeId"] {
                if fields.get(key).is_some_and(|value| {
                    value.is_null() || value.as_i64() == Some(0) || value.as_str() == Some("")
                }) {
                    fields.remove(key);
                }
            }
        }
        if excursion && fields.get("duration").is_some_and(Value::is_string) {
            duration = fields.remove("duration");
        }
    }
    for key in ["photoQueries", "sections", "photoMeta"] {
        if reply
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            reply.remove(key);
        }
    }
    for key in ["route", "fields"] {
        if reply
            .get(key)
            .and_then(Value::as_object)
            .is_some_and(|fields| fields.is_empty())
        {
            reply.remove(key);
        }
    }
    if let Some(duration) = duration
        && let Some(route) = reply
            .entry("route")
            .or_insert_with(|| json!({}))
            .as_object_mut()
    {
        route.entry("duration").or_insert(duration);
    }
    if let Some(route) = reply.get_mut("route").and_then(Value::as_object_mut) {
        normalize_duration(route);
    }
    if reply.get("action").and_then(Value::as_str) == Some("update_excursion")
        && let Some(sections) = reply.get_mut("sections").and_then(Value::as_array_mut)
    {
        for section in sections {
            if let Some(changes) = section.get_mut("changes").and_then(Value::as_object_mut) {
                normalize_duration(changes);
            }
        }
    }
}

fn describe(error: ValidationError<'_>) -> String {
    let path = error.instance_path.to_string();
    let location = if path.is_empty() {
        "В ответе"
    } else {
        &path
    };
    let expected = match error.kind {
        ValidationErrorKind::AdditionalProperties { unexpected } => {
            format!("недопустимые поля {}", unexpected.join(", "))
        }
        ValidationErrorKind::Required { property } => format!("обязательно поле {property}"),
        ValidationErrorKind::OneOfNotValid { .. } => {
            "ожидается answer, question или action с данными предложения".into()
        }
        _ => format!("проверь тип и ограничения по схеме ({})", error.schema_path),
    };
    format!("{location}: {expected}.")
        .chars()
        .take(400)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_photo_metadata_for_all_stops_of_a_long_route() {
        let names = [
            "Исаакиевский собор",
            "Юсуповский дворец",
            "Эрмитаж",
            "Музей Фаберже",
            "Царское Село",
            "Павловск",
            "Петергоф",
        ];
        let descriptions = names
            .into_iter()
            .map(|name| (name.into(), json!("Санкт-Петербург")))
            .collect::<Map<String, Value>>();
        let reply = json!({
            "action":"update_tour", "photoQueries":names, "photoDescriptions":descriptions,
            "photoSearchNames":{"Петергоф":"Петергоф (дворцово-парковый ансамбль)"}
        });
        assert_eq!(
            validate(&reply.to_string(), Some("update_tour")).unwrap(),
            reply
        );
    }

    #[test]
    fn normalizes_old_excursion_reply_and_checks_the_contract() {
        let raw = r#"```json
        {"action":"create_excursion","fields":{"title":"Век Елизаветы","pageId":null,"duration":"3,5 часа","seo":{"title":"Экскурсия по Петербургу","h1":"Век Елизаветы","description":"История елизаветинского Петербурга","keywords":"экскурсия по Петербургу, Век Елизаветы"}}}
        ```"#;
        let validated = validate(raw, Some("create_excursion")).unwrap();
        assert_eq!(
            validated,
            json!({
                "action":"create_excursion",
                "fields":{"name":"Век Елизаветы","seo":{
                    "title":"Экскурсия по Петербургу","h1":"Век Елизаветы",
                    "description":"История елизаветинского Петербурга",
                    "keywords":"экскурсия по Петербургу, Век Елизаветы"
                }},
                "route":{"duration":"3,5 ч."}
            })
        );
        assert!(validate(raw, Some("update_excursion")).is_err());
        assert!(
            validate(
                r#"{"action":"create_excursion","fields":{"priceFrom":1000}}"#,
                None
            )
            .is_err()
        );
        assert!(
            validate(
                r#"{"action":"update_tour","fields":{"priceFrom":"1000 рублей"}}"#,
                None
            )
            .is_err()
        );
        assert!(validate(r#"{"answer":"Стоимость от 1000 ₽."}"#, Some("update_tour")).is_ok());
    }
}
