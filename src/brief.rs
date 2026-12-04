use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefRules {
    pub metrics: Vec<Metric>,
    pub keywords: Vec<Keyword>,
    pub questions: Vec<String>,
    pub competitors: Vec<String>,
}

#[derive(Serialize)]
pub struct Metric {
    pub label: String,
    pub min: Option<u64>,
    pub max: Option<u64>,
}

#[derive(Serialize)]
pub struct Keyword {
    pub phrase: String,
    pub min: Option<u64>,
    pub max: Option<u64>,
    pub fields: Vec<&'static str>,
}

impl BriefRules {
    pub fn add_sheet(&mut self, sheet: &str, rows: &[Vec<String>]) {
        let sheet = normalize(sheet);
        if sheet.contains("параметры контента") {
            self.metrics = ranges(rows);
        } else if sheet.contains("слова для использования") {
            self.keywords = keywords(rows);
        } else if sheet.contains("faq") || sheet.contains("вопросы") {
            self.questions = collect_cells(rows, |cell| cell.ends_with('?'));
        } else if sheet.contains("конкурент") {
            self.competitors = collect_cells(rows, |cell| {
                reqwest::Url::parse(cell).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https") && url.host().is_some()
                })
            });
        }
    }
}

fn normalize(value: &str) -> String {
    value
        .to_lowercase()
        .replace('ё', "е")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn collect_cells(rows: &[Vec<String>], include: impl Fn(&str) -> bool) -> Vec<String> {
    let mut seen = BTreeSet::new();
    rows.iter()
        .flatten()
        .map(|cell| cell.trim())
        .filter(|cell| include(cell) && seen.insert(*cell))
        .take(100)
        .map(str::to_owned)
        .collect()
}

fn min_or_max(cell: &str, english: &str, russian: &str) -> bool {
    normalize(cell)
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word == english || word.starts_with(russian))
}

fn column(rows: &[Vec<String>], matches: impl Fn(&str) -> bool) -> Option<usize> {
    rows.iter()
        .take(2)
        .find_map(|row| row.iter().position(|cell| matches(cell)))
}

fn value(row: &[String], column: usize) -> Option<u64> {
    row.get(column)?
        .trim()
        .replace([' ', '\u{a0}', '\u{202f}'], "")
        .parse()
        .ok()
}

fn ranges(rows: &[Vec<String>]) -> Vec<Metric> {
    let min_column = column(rows, |cell| min_or_max(cell, "min", "мин")).unwrap_or(1);
    let max_column = column(rows, |cell| min_or_max(cell, "max", "макс")).unwrap_or(2);
    rows.iter()
        .filter_map(|row| {
            let label = row.first()?.trim();
            let (min, max) = (value(row, min_column), value(row, max_column));
            if label.is_empty() || (min.is_none() && max.is_none()) {
                return None;
            }
            Some(Metric {
                label: label.to_owned(),
                min,
                max,
            })
        })
        .take(30)
        .collect()
}

fn keywords(rows: &[Vec<String>]) -> Vec<Keyword> {
    let min_column = column(rows, |cell| min_or_max(cell, "min", "мин")).unwrap_or(1);
    let max_column = column(rows, |cell| min_or_max(cell, "max", "макс")).unwrap_or(2);
    let width = rows.iter().take(2).map(Vec::len).max().unwrap_or_default();
    let flags: Vec<_> = (0..width)
        .filter_map(|index| {
            let labels = rows
                .iter()
                .take(2)
                .filter_map(|row| row.get(index))
                .map(|label| normalize(label))
                .collect::<Vec<_>>();
            labels
                .iter()
                .find_map(|label| field_name(label))
                .map(|field| (index, field))
        })
        .collect();
    let mut seen = BTreeSet::new();
    rows.iter()
        .skip(2)
        .filter_map(|row| {
            let phrase = row.first()?.trim();
            if phrase.is_empty() || !seen.insert(normalize(phrase)) {
                return None;
            }
            let fields = flags
                .iter()
                .filter(|(index, _)| {
                    row.get(*index).is_some_and(|value| {
                        matches!(
                            normalize(value).as_str(),
                            "1" | "true" | "да" | "yes" | "+" | "x" | "v" | "х" | "✓" | "✔"
                        )
                    })
                })
                .map(|(_, field)| *field)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            Some(Keyword {
                phrase: phrase.to_owned(),
                min: value(row, min_column),
                max: value(row, max_column),
                fields,
            })
        })
        .take(100)
        .collect()
}

fn field_name(label: &str) -> Option<&'static str> {
    let compact = label.replace([' ', '–', '—', '-'], "");
    if compact.contains("description")
        || compact.contains("метаописание")
        || compact.ends_with("desc")
    {
        Some("description")
    } else if compact.contains("title") {
        Some("title")
    } else if compact.contains("h2")
        || compact.contains("h3")
        || compact.contains("н2")
        || compact.contains("н3")
    {
        Some("headings")
    } else if compact.contains("h1") || compact.contains("н1") {
        Some("h1")
    } else if compact.contains("анкор") || compact == "anchor" {
        Some("anchor")
    } else if compact == "текст" || compact == "text" || compact == "втексте" {
        Some("content")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sheet_headers_even_when_placement_columns_move() {
        let rows = [
            ["Фраза", "Min", "Max", "Meta Description", "H2–H3", "Анкор"],
            ["", "", "", "", "", ""],
            ["музей Петербурга", "2", "4", "+", "Да", "0"],
        ]
        .map(|row| row.map(str::to_owned).to_vec());
        let mut brief = BriefRules::default();
        brief.add_sheet("Слова для использования", &rows);
        assert_eq!(brief.keywords[0].phrase, "музей Петербурга");
        assert_eq!(brief.keywords[0].min, Some(2));
        assert_eq!(brief.keywords[0].max, Some(4));
        assert_eq!(brief.keywords[0].fields, ["description", "headings"]);
    }
}
