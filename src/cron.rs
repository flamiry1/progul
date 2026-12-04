//! Cron для сценариев: пять полей, свой разбор и расчёт следующего запуска.
//!
//! Поддерживаем `*`, числа, списки `1,3`, диапазоны `1-5` и шаг `*/15` (а также
//! `5/15` — «от пятого до конца с шагом 15»). Именованных месяцев и дней нет.
//! Часовой пояс берём из `PROGULKI_TZ`, по умолчанию `Europe/Moscow`.

use crate::error::{Error, Result};
use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use std::collections::BTreeSet;

/// Насколько вперёд ищем срабатывание. Пять лет закрывают даже 29 февраля.
const SEARCH_DAYS: i64 = 366 * 5;

pub const DEFAULT_TIMEZONE: &str = "Europe/Moscow";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schedule {
    minutes: Vec<u32>,
    hours: Vec<u32>,
    days: Vec<u32>,
    months: Vec<u32>,
    weekdays: Vec<u32>,
    /// Поле было `*` — для классического правила «день месяца или день недели».
    day_any: bool,
    weekday_any: bool,
}

impl Schedule {
    pub fn parse(text: &str) -> Result<Self> {
        let parts: Vec<&str> = text.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(Error::bad(
                "Расписание — это пять полей: минуты, часы, день, месяц, день недели",
            ));
        }
        let weekdays = parse_field(parts[4], 0, 7, "день недели")?;
        // 7 — тоже воскресенье, как в классическом cron.
        let weekdays: Vec<u32> = weekdays
            .into_iter()
            .map(|value| if value == 7 { 0 } else { value })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Ok(Self {
            minutes: parse_field(parts[0], 0, 59, "минуты")?,
            hours: parse_field(parts[1], 0, 23, "часы")?,
            days: parse_field(parts[2], 1, 31, "день месяца")?,
            months: parse_field(parts[3], 1, 12, "месяц")?,
            weekdays,
            day_any: parts[2].trim() == "*",
            weekday_any: parts[4].trim() == "*",
        })
    }

    /// Совпадает ли дата с ограничениями по месяцу и дню.
    fn date_matches(&self, date: NaiveDate) -> bool {
        if !self.months.contains(&date.month()) {
            return false;
        }
        let day = self.days.contains(&date.day());
        let weekday = self.weekdays.contains(&date.weekday().num_days_from_sunday());
        match (self.day_any, self.weekday_any) {
            (true, true) => true,
            (true, false) => weekday,
            (false, true) => day,
            // Как в cron: если заданы оба поля, достаточно совпадения любого.
            (false, false) => day || weekday,
        }
    }

    /// Попадает ли момент в расписание (секунды не учитываем).
    pub fn matches(&self, moment: &DateTime<Tz>) -> bool {
        self.date_matches(moment.date_naive())
            && self.minutes.contains(&moment.minute())
            && self.hours.contains(&moment.hour())
    }

    /// Ближайшее срабатывание строго после `after`. `None`, если его нет.
    pub fn next_after(&self, after: DateTime<Tz>) -> Option<DateTime<Tz>> {
        let tz = after.timezone();
        let start = after.date_naive();
        for offset in 0..=SEARCH_DAYS {
            let Some(date) = start.checked_add_signed(Duration::days(offset)) else {
                break;
            };
            if !self.date_matches(date) {
                continue;
            }
            for hour in &self.hours {
                for minute in &self.minutes {
                    let Some(naive) = date.and_hms_opt(*hour, *minute, 0) else {
                        continue;
                    };
                    // В переход на летнее время часть минут не существует — пропускаем.
                    let Some(candidate) = tz.from_local_datetime(&naive).earliest() else {
                        continue;
                    };
                    if candidate > after {
                        return Some(candidate);
                    }
                }
            }
        }
        None
    }
}

fn parse_field(text: &str, min: u32, max: u32, name: &str) -> Result<Vec<u32>> {
    let mut values = BTreeSet::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(Error::bad(format!("Пустое значение в поле «{name}»")));
        }
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step = step
                    .parse::<u32>()
                    .ok()
                    .filter(|value| *value > 0)
                    .ok_or_else(|| Error::bad(format!("Неверный шаг в поле «{name}»")))?;
                (range.trim(), Some(step))
            }
            None => (part, None),
        };
        let (start, end) = if range == "*" {
            (min, max)
        } else if let Some((left, right)) = range.split_once('-') {
            let start = number(left, min, max, name)?;
            let end = number(right, min, max, name)?;
            if start > end {
                return Err(Error::bad(format!(
                    "В поле «{name}» диапазон начинается с большего числа"
                )));
            }
            (start, end)
        } else {
            let value = number(range, min, max, name)?;
            // `5/15` — от пятого до верхней границы с шагом 15.
            (value, if step.is_some() { max } else { value })
        };
        for value in (start..=end).step_by(step.unwrap_or(1) as usize) {
            values.insert(value);
        }
    }
    if values.is_empty() {
        return Err(Error::bad(format!("В поле «{name}» нет значений")));
    }
    Ok(values.into_iter().collect())
}

fn number(text: &str, min: u32, max: u32, name: &str) -> Result<u32> {
    let value = text
        .trim()
        .parse::<u32>()
        .map_err(|_| Error::bad(format!("В поле «{name}» не число: {text}")))?;
    if value < min || value > max {
        return Err(Error::bad(format!(
            "В поле «{name}» допустимы числа от {min} до {max}"
        )));
    }
    Ok(value)
}

/// Часовой пояс расписаний. Неверное значение — ошибка запуска, а не тихий фолбэк.
pub fn timezone() -> Result<Tz> {
    let name = std::env::var("PROGULKI_TZ").unwrap_or_else(|_| DEFAULT_TIMEZONE.into());
    name.parse::<Tz>()
        .map_err(|_| Error::bad(format!("Неизвестный часовой пояс PROGULKI_TZ: {name}")))
}

/// Ближайший запуск в ISO 8601 (UTC) — фронт переводит его в местное время.
pub fn next_run(schedule: &str, tz: Tz) -> Option<String> {
    let parsed = Schedule::parse(schedule).ok()?;
    let now = Utc::now().with_timezone(&tz);
    parsed
        .next_after(now)
        .map(|moment| moment.with_timezone(&Utc).to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(text: &str) -> DateTime<Tz> {
        let tz: Tz = "Europe/Moscow".parse().unwrap();
        tz.from_local_datetime(&text.parse().unwrap()).unwrap()
    }

    #[test]
    fn star_matches_every_minute() {
        let schedule = Schedule::parse("* * * * *").unwrap();
        assert!(schedule.matches(&at("2026-11-30T15:34:00")));
        let next = schedule.next_after(at("2026-11-30T15:34:00")).unwrap();
        assert_eq!(next, at("2026-11-30T15:35:00"));
    }

    #[test]
    fn step_and_ranges() {
        let schedule = Schedule::parse("*/15 9-18 * * 1-5").unwrap();
        assert_eq!(schedule.minutes, vec![0, 15, 30, 45]);
        assert_eq!(schedule.hours, (9..=18).collect::<Vec<_>>());
        // 30 ноября 2026 — понедельник.
        assert!(schedule.matches(&at("2026-11-30T09:15:00")));
        assert!(!schedule.matches(&at("2026-11-30T09:10:00")));
        assert!(!schedule.matches(&at("2026-11-30T19:00:00")));
        let friday = schedule.next_after(at("2026-12-04T18:45:00")).unwrap();
        // После вечера пятницы — утро понедельника.
        assert_eq!(friday, at("2026-12-07T09:00:00"));
    }

    #[test]
    fn lists_and_open_step() {
        let schedule = Schedule::parse("1,3,58 5/6 * * *").unwrap();
        assert_eq!(schedule.minutes, vec![1, 3, 58]);
        assert_eq!(schedule.hours, vec![5, 11, 17, 23]);
        assert!(schedule.matches(&at("2026-11-30T05:03:00")));
    }

    #[test]
    fn sunday_as_seven() {
        let schedule = Schedule::parse("0 12 * * 7").unwrap();
        // 6 декабря 2026 — воскресенье.
        assert!(schedule.matches(&at("2026-12-06T12:00:00")));
        assert!(!schedule.matches(&at("2026-12-07T12:00:00")));
    }

    #[test]
    fn day_or_weekday_when_both_set() {
        let schedule = Schedule::parse("0 12 15 * 1").unwrap();
        assert!(schedule.matches(&at("2026-12-15T12:00:00")));
        assert!(schedule.matches(&at("2026-12-07T12:00:00")));
        assert!(!schedule.matches(&at("2026-12-08T12:00:00")));
    }

    #[test]
    fn strict_after_skips_current_minute() {
        let schedule = Schedule::parse("0 9 * * *").unwrap();
        let next = schedule.next_after(at("2026-11-30T09:00:30")).unwrap();
        assert_eq!(next, at("2026-12-01T09:00:00"));
    }

    #[test]
    fn rejected() {
        for text in [
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "*/0 * * * *",
            "5-1 * * * *",
            "1,,2 * * * *",
            "пн * * * *",
        ] {
            assert!(Schedule::parse(text).is_err(), "{text}");
        }
    }
}
