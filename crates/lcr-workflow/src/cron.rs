//! Las expresiones cron de `on.schedule`, con la sintaxis POSIX que acepta GitHub: cinco campos
//! (minuto, hora, día del mes, mes y día de la semana) en UTC, con `*`, listas `,`, rangos `-` y
//! pasos `/`, y los nombres `JAN`–`DEC` y `SUN`–`SAT`. Lógica pura: no sabe qué hora es.

use std::fmt;

use thiserror::Error;

const SECONDS_PER_MINUTE: u64 = 60;
const MINUTES_PER_DAY: u64 = 24 * 60;

const MONTH_NAMES: &[&str] = &[
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];
const WEEKDAY_NAMES: &[&str] = &["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("`{expression}`: {message}")]
pub struct CronError {
    pub expression: String,
    pub message: String,
}

/// Una expresión cron ya leída. Cada campo es un mapa de bits de los valores que acepta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    expression: String,
    minutes: u64,
    hours: u32,
    days: u32,
    months: u16,
    weekdays: u8,
    /// Como en cron de Vixie (y en GitHub): si el día del mes o el de la semana empiezan por
    /// `*`, tienen que cumplirse los dos; si los dos están acotados, basta con uno.
    any_day: bool,
    any_weekday: bool,
}

impl fmt::Display for CronSchedule {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.expression)
    }
}

/// Un campo: su nombre para los errores, los límites y los nombres que admite.
struct Field {
    name: &'static str,
    min: u32,
    max: u32,
    names: &'static [&'static str],
    /// Primer valor que corresponde al primer nombre (`JAN` es 1, `SUN` es 0).
    names_from: u32,
}

const MINUTE: Field = Field {
    name: "minute",
    min: 0,
    max: 59,
    names: &[],
    names_from: 0,
};
const HOUR: Field = Field {
    name: "hour",
    min: 0,
    max: 23,
    names: &[],
    names_from: 0,
};
const DAY: Field = Field {
    name: "day of the month",
    min: 1,
    max: 31,
    names: &[],
    names_from: 0,
};
const MONTH: Field = Field {
    name: "month",
    min: 1,
    max: 12,
    names: MONTH_NAMES,
    names_from: 1,
};
// El 7 también es domingo, como en la mayoría de crons; se pliega al 0 al leerlo.
const WEEKDAY: Field = Field {
    name: "day of the week",
    min: 0,
    max: 7,
    names: WEEKDAY_NAMES,
    names_from: 0,
};

impl CronSchedule {
    pub fn parse(expression: &str) -> Result<Self, CronError> {
        let error = |message: String| CronError {
            expression: expression.to_owned(),
            message,
        };
        let fields: Vec<&str> = expression.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields.as_slice() else {
            return Err(error(format!(
                "expected 5 fields (minute, hour, day of the month, month, day of the week), \
                 found {}",
                fields.len()
            )));
        };
        let mut weekdays = parse_field(weekday, &WEEKDAY).map_err(error)?;
        if weekdays & (1 << 7) != 0 {
            weekdays = (weekdays & !(1 << 7)) | 1;
        }
        Ok(Self {
            expression: fields.join(" "),
            minutes: parse_field(minute, &MINUTE).map_err(error)?,
            hours: narrow(parse_field(hour, &HOUR).map_err(error)?),
            days: narrow(parse_field(day, &DAY).map_err(error)?),
            months: narrow(parse_field(month, &MONTH).map_err(error)?),
            weekdays: narrow(weekdays),
            any_day: day.starts_with('*'),
            any_weekday: weekday.starts_with('*'),
        })
    }

    /// La expresión con los espacios normalizados.
    pub fn expression(&self) -> &str {
        &self.expression
    }

    /// Si toca en el minuto que contiene `unix_seconds` (UTC).
    pub fn matches(&self, unix_seconds: u64) -> bool {
        let minute_of_epoch = unix_seconds / SECONDS_PER_MINUTE;
        let day = minute_of_epoch / MINUTES_PER_DAY;
        let minute_of_day = minute_of_epoch % MINUTES_PER_DAY;
        self.matches_day(day)
            && bit(u64::from(self.hours), minute_of_day / 60)
            && bit(self.minutes, minute_of_day % 60)
    }

    /// El último minuto en que toca dentro de `(after, until]`, en segundos Unix (el principio
    /// de ese minuto). Busca hacia atrás día a día, así que un hueco de meses sigue siendo
    /// barato.
    pub fn latest_in(&self, after: u64, until: u64) -> Option<u64> {
        // Un minuto `m` cuenta si `after < m * 60 <= until`.
        let first = after / SECONDS_PER_MINUTE + 1;
        let last = until / SECONDS_PER_MINUTE;
        if last < first {
            return None;
        }
        let mut day = last / MINUTES_PER_DAY;
        loop {
            if self.matches_day(day) {
                for hour in (0..24u64).rev() {
                    if !bit(u64::from(self.hours), hour) {
                        continue;
                    }
                    for minute in (0..60u64).rev() {
                        if !bit(self.minutes, minute) {
                            continue;
                        }
                        let candidate = day * MINUTES_PER_DAY + hour * 60 + minute;
                        if candidate > last {
                            continue;
                        }
                        if candidate < first {
                            return None;
                        }
                        return Some(candidate * SECONDS_PER_MINUTE);
                    }
                }
            }
            if day == 0 || day * MINUTES_PER_DAY < first {
                return None;
            }
            day -= 1;
        }
    }

    fn matches_day(&self, day_of_epoch: u64) -> bool {
        let (_, month, day) = civil_from_days(day_of_epoch);
        if !bit(u64::from(self.months), u64::from(month)) {
            return false;
        }
        // El 1 de enero de 1970 fue jueves (4, contando desde el domingo).
        let weekday = (day_of_epoch + 4) % 7;
        let day_ok = bit(u64::from(self.days), u64::from(day));
        let weekday_ok = bit(u64::from(self.weekdays), weekday);
        if self.any_day || self.any_weekday {
            day_ok && weekday_ok
        } else {
            day_ok || weekday_ok
        }
    }
}

fn bit(mask: u64, index: u64) -> bool {
    index < 64 && mask & (1 << index) != 0
}

/// Los campos caben en su tipo por construcción (`max` < bits del tipo).
fn narrow<T: TryFrom<u64> + Default>(mask: u64) -> T {
    T::try_from(mask).unwrap_or_default()
}

fn parse_field(text: &str, field: &Field) -> Result<u64, String> {
    let mut mask = 0u64;
    for part in text.split(',') {
        let (base, step) = match part.split_once('/') {
            Some((base, step)) => {
                let step: u32 = step.parse().map_err(|_| {
                    format!("`{part}`: the step of the {} is not a number", field.name)
                })?;
                if step == 0 {
                    return Err(format!("`{part}`: a step of 0 never matches"));
                }
                (base, Some(step))
            }
            None => (part, None),
        };
        let (start, end) = if base == "*" {
            (field.min, field.max)
        } else if let Some((low, high)) = base.split_once('-') {
            let low = value(low, field)?;
            let high = value(high, field)?;
            if low > high {
                return Err(format!(
                    "`{part}`: the range of the {} goes backwards",
                    field.name
                ));
            }
            (low, high)
        } else {
            let single = value(base, field)?;
            // `5/15` es «del 5 al final, de 15 en 15».
            (single, if step.is_some() { field.max } else { single })
        };
        let step = step.unwrap_or(1);
        // `step_by` no suma más allá de `end`: un paso enorme no desborda.
        for current in (start..=end).step_by(usize::try_from(step).unwrap_or(usize::MAX)) {
            mask |= 1 << current;
        }
    }
    Ok(mask)
}

fn value(text: &str, field: &Field) -> Result<u32, String> {
    let upper = text.to_ascii_uppercase();
    let parsed = match field.names.iter().position(|name| *name == upper) {
        Some(index) => u32::try_from(index).unwrap_or(u32::MAX) + field.names_from,
        None => text.parse().map_err(|_| {
            if text.is_empty() {
                format!("an empty value in the {}", field.name)
            } else {
                format!("`{text}` is not a valid {}", field.name)
            }
        })?,
    };
    if parsed < field.min || parsed > field.max {
        return Err(format!(
            "{parsed} is out of range for the {} ({}–{})",
            field.name, field.min, field.max
        ));
    }
    Ok(parsed)
}

/// Un instante como `2026-12-10 05:17 UTC`, para los logs de los `schedule`.
pub fn format_utc_minute(unix_seconds: u64) -> String {
    let minute_of_epoch = unix_seconds / SECONDS_PER_MINUTE;
    let (year, month, day) = civil_from_days(minute_of_epoch / MINUTES_PER_DAY);
    let minute_of_day = minute_of_epoch % MINUTES_PER_DAY;
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        minute_of_day / 60,
        minute_of_day % 60
    )
}

/// Año, mes y día del calendario gregoriano de un día contado desde 1970-01-01 (algoritmo
/// `civil_from_days` de Howard Hinnant, sin bucles).
fn civil_from_days(days: u64) -> (u64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Segundos Unix de una fecha UTC, para que las pruebas se lean.
    fn at(year: u64, month: u64, day: u64, hour: u64, minute: u64) -> u64 {
        // Días desde 1970 con el inverso de `civil_from_days` (Hinnant, `days_from_civil`).
        let year = if month <= 2 { year - 1 } else { year };
        let era = year / 400;
        let year_of_era = year - era * 400;
        let month_index = if month > 2 { month - 3 } else { month + 9 };
        let day_of_year = (153 * month_index + 2) / 5 + day - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        let days = era * 146_097 + day_of_era - 719_468;
        days * 86_400 + hour * 3600 + minute * 60
    }

    fn cron(expression: &str) -> CronSchedule {
        CronSchedule::parse(expression).expect("valid cron")
    }

    #[test]
    fn dates_round_trip_through_the_calendar() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(at(2026, 12, 10, 0, 0) / 86_400, 20_797);
        assert_eq!(civil_from_days(20_797), (2026, 12, 10));
        assert_eq!(
            civil_from_days(at(2024, 2, 29, 0, 0) / 86_400),
            (2024, 2, 29)
        );
        assert_eq!(civil_from_days(at(2000, 3, 1, 0, 0) / 86_400), (2000, 3, 1));
    }

    #[test]
    fn instants_are_written_in_utc() {
        assert_eq!(
            format_utc_minute(at(2026, 12, 10, 5, 17) + 42),
            "2026-12-10 05:17 UTC"
        );
        assert_eq!(format_utc_minute(0), "1970-01-01 00:00 UTC");
    }

    #[test]
    fn the_portfolio_cron_fires_once_a_day_at_five_seventeen_utc() {
        let daily = cron("17 5 * * *");
        assert!(daily.matches(at(2026, 12, 10, 5, 17)));
        assert!(daily.matches(at(2026, 12, 10, 5, 17) + 59));
        assert!(!daily.matches(at(2026, 12, 10, 5, 18)));
        assert!(!daily.matches(at(2026, 12, 10, 6, 17)));
        assert_eq!(daily.expression(), "17 5 * * *");
    }

    #[test]
    fn examples_from_the_github_documentation() {
        // «At 5:30 and 17:30 UTC every day».
        let twice = cron("30 5,17 * * *");
        assert!(twice.matches(at(2026, 12, 10, 5, 30)));
        assert!(twice.matches(at(2026, 12, 10, 17, 30)));
        assert!(!twice.matches(at(2026, 12, 10, 12, 30)));
        // «Every 15 minutes».
        let quarter = cron("*/15 * * * *");
        for minute in [0, 15, 30, 45] {
            assert!(quarter.matches(at(2026, 12, 10, 3, minute)));
        }
        assert!(!quarter.matches(at(2026, 12, 10, 3, 20)));
        // «At 5:30 UTC on Monday and Thursday» (2026-12-10 is a Thursday).
        let weekly = cron("30 5 * * 1,4");
        assert!(weekly.matches(at(2026, 12, 10, 5, 30)));
        assert!(weekly.matches(at(2026, 12, 7, 5, 30)));
        assert!(!weekly.matches(at(2026, 12, 8, 5, 30)));
        // «Every Monday to Friday» with names.
        let workdays = cron("0 9 * * mon-FRI");
        assert!(workdays.matches(at(2026, 12, 11, 9, 0)));
        assert!(!workdays.matches(at(2026, 12, 12, 9, 0)));
    }

    #[test]
    fn steps_ranges_months_and_sunday_as_seven() {
        let odd = cron("5/20 1-3 * jan,Dec 7");
        // 2026-12-13 is a Sunday.
        assert!(odd.matches(at(2026, 12, 13, 2, 45)));
        assert!(odd.matches(at(2026, 12, 13, 1, 5)));
        assert!(!odd.matches(at(2026, 12, 13, 2, 15)));
        assert!(
            !odd.matches(at(2026, 11, 15, 2, 45)),
            "November is not listed"
        );
        assert!(
            !odd.matches(at(2026, 12, 14, 2, 45)),
            "Monday is not listed"
        );
        let huge_step = cron("5/4294967295 * * * *");
        assert!(huge_step.matches(at(2026, 12, 10, 3, 5)));
        assert!(!huge_step.matches(at(2026, 12, 10, 3, 0)));
        let range_step = cron("0 0-12/6 * * *");
        assert!(range_step.matches(at(2026, 12, 10, 12, 0)));
        assert!(!range_step.matches(at(2026, 12, 10, 18, 0)));
    }

    #[test]
    fn day_of_month_and_weekday_are_either_when_both_are_restricted() {
        // The 1st of the month or any Friday, as in POSIX cron.
        let either = cron("0 0 1 * 5");
        assert!(either.matches(at(2026, 12, 1, 0, 0)), "the 1st, a Tuesday");
        assert!(either.matches(at(2026, 12, 11, 0, 0)), "a Friday");
        assert!(!either.matches(at(2026, 12, 10, 0, 0)));
        // With one of them starting with `*`, both must match.
        let both = cron("0 0 */2 * 5");
        assert!(both.matches(at(2026, 12, 11, 0, 0)), "the 11th, a Friday");
        assert!(!both.matches(at(2026, 12, 4, 0, 0)), "the 4th, a Friday");
        assert!(!both.matches(at(2026, 12, 1, 0, 0)), "the 1st, a Tuesday");
    }

    #[test]
    fn latest_in_finds_the_last_slot_of_a_window() {
        let daily = cron("17 5 * * *");
        let slot = at(2026, 12, 10, 5, 17);
        assert_eq!(daily.latest_in(slot - 60, slot), Some(slot));
        assert_eq!(daily.latest_in(slot - 1, slot + 30), Some(slot));
        assert_eq!(
            daily.latest_in(slot, slot + 3600),
            None,
            "the slot is not after `after`"
        );
        assert_eq!(daily.latest_in(slot - 3600, slot - 1), None);
        // Three days with the PC off: one run, the latest slot.
        let later = at(2026, 12, 13, 9, 0);
        assert_eq!(
            daily.latest_in(slot - 60, later),
            Some(at(2026, 12, 13, 5, 17))
        );
        // Months off still give an answer without walking minute by minute.
        assert_eq!(
            daily.latest_in(at(2025, 1, 1, 0, 0), later),
            Some(at(2026, 12, 13, 5, 17))
        );
        assert_eq!(daily.latest_in(later, later), None);
        assert_eq!(daily.latest_in(later, later - 10), None);
    }

    #[test]
    fn latest_in_skips_days_that_do_not_match() {
        // The 29th of February: only in leap years.
        let leap = cron("0 12 29 2 *");
        assert_eq!(
            leap.latest_in(at(2024, 3, 1, 0, 0), at(2028, 3, 1, 0, 0)),
            Some(at(2028, 2, 29, 12, 0))
        );
        assert_eq!(
            leap.latest_in(at(2024, 3, 1, 0, 0), at(2027, 12, 31, 0, 0)),
            None
        );
    }

    #[test]
    fn mistakes_are_explained() {
        let problem = |expression: &str| {
            CronSchedule::parse(expression)
                .expect_err("invalid cron")
                .to_string()
        };
        assert_eq!(
            problem("17 5 * *"),
            "`17 5 * *`: expected 5 fields (minute, hour, day of the month, month, day of the \
             week), found 4"
        );
        assert_eq!(
            problem("60 5 * * *"),
            "`60 5 * * *`: 60 is out of range for the minute (0–59)"
        );
        assert_eq!(
            problem("0 0 0 * *"),
            "`0 0 0 * *`: 0 is out of range for the day of the month (1–31)"
        );
        assert_eq!(
            problem("*/0 * * * *"),
            "`*/0 * * * *`: `*/0`: a step of 0 never matches"
        );
        assert_eq!(
            problem("0 9-5 * * *"),
            "`0 9-5 * * *`: `9-5`: the range of the hour goes backwards"
        );
        assert_eq!(
            problem("0 0 * * funday"),
            "`0 0 * * funday`: `funday` is not a valid day of the week"
        );
        assert_eq!(
            problem("@daily"),
            "`@daily`: expected 5 fields (minute, hour, day of the month, month, day of the \
             week), found 1"
        );
        assert_eq!(
            problem("0,,1 * * * *"),
            "`0,,1 * * * *`: an empty value in the minute"
        );
    }
}
