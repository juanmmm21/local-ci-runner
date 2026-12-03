//! Fechas `google.protobuf.Timestamp` en JSON (RFC 3339 en UTC) sin traer una crate de fechas:
//! solo hacen falta para `expires_at` y `created_at` de los artefactos.

const MILLIS_PER_DAY: i64 = 86_400_000;

/// Milisegundos desde 1970 como `2026-12-03T10:15:30.250Z`.
pub fn format_rfc3339(millis: u64) -> String {
    let millis = i64::try_from(millis).unwrap_or(i64::MAX);
    let days = millis.div_euclid(MILLIS_PER_DAY);
    let in_day = millis.rem_euclid(MILLIS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let seconds = in_day / 1000;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        in_day % 1000
    )
}

/// Lee `AAAA-MM-DDTHH:MM:SS[.fracción](Z|±HH:MM)`. Las fechas anteriores a 1970 dan `None`:
/// una caducidad en el pasado lejano no tiene sentido aquí.
pub fn parse_rfc3339(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[13] != b':' {
        return None;
    }
    if !matches!(bytes[10], b'T' | b't' | b' ') || bytes[16] != b':' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        if part.bytes().all(|byte| byte.is_ascii_digit()) {
            part.parse().ok()
        } else {
            None
        }
    };
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut rest = text.get(19..)?;
    let mut millis = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let padded = format!("{:0<3}", &fraction[..digits.min(3)]);
        millis = padded.parse::<i64>().ok()?;
        rest = &fraction[digits..];
    }
    let offset_minutes = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let offset = rest.get(1..)?;
            if offset.len() != 5 || offset.as_bytes()[2] != b':' {
                return None;
            }
            let hours: i64 = offset.get(0..2)?.parse().ok()?;
            let minutes: i64 = offset.get(3..5)?.parse().ok()?;
            sign * (hours * 60 + minutes)
        }
    };
    let total = days_from_civil(year, month, day) * MILLIS_PER_DAY
        + ((hour * 60 + minute - offset_minutes) * 60 + second) * 1000
        + millis;
    u64::try_from(total).ok()
}

fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

// Algoritmos de Howard Hinnant («chrono-Compatible Low-Level Date Algorithms»): exactos para todo
// el calendario gregoriano proléptico, sin tablas.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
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
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc_timestamps_with_milliseconds() {
        assert_eq!(format_rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_rfc3339(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(
            format_rfc3339(1_796_292_930_250),
            "2026-12-03T10:15:30.250Z"
        );
    }

    #[test]
    fn parses_what_protobuf_timestamps_look_like() {
        assert_eq!(
            parse_rfc3339("2026-12-03T10:15:30.250Z"),
            Some(1_796_292_930_250)
        );
        assert_eq!(
            parse_rfc3339("2026-12-03T10:15:30Z"),
            Some(1_796_292_930_000)
        );
        assert_eq!(
            parse_rfc3339("2026-12-03T11:15:30.25+01:00"),
            Some(1_796_292_930_250)
        );
        assert_eq!(
            parse_rfc3339("2026-12-03T10:15:30.123456789Z"),
            Some(1_796_292_930_123)
        );
        for millis in [0, 951_782_400_000, 1_796_292_930_250, 4_102_444_800_000] {
            assert_eq!(parse_rfc3339(&format_rfc3339(millis)), Some(millis));
        }
    }

    #[test]
    fn rejects_malformed_dates() {
        for text in [
            "",
            "2026-12-03",
            "2026-13-03T10:15:30Z",
            "2026-02-30T10:15:30Z",
            "2026-12-03T25:15:30Z",
            "2026-12-03T10:15:30",
            "2026-12-03T10:15:30.Z",
            "2026-12-03T10:15:30+0100",
            "1969-12-31T23:59:59Z",
            "２０26-12-03T10:15:30Z",
        ] {
            assert_eq!(parse_rfc3339(text), None, "{text}");
        }
    }
}
