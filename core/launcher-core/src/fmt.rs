//! Pure display formatters ported 1:1 from the frontend TypeScript.
//!
//! Source (base b4583ca): `stats.ts:164-180`.

/// `Math.round`: ties go up (toward +inf). `f64::round` goes away from zero,
/// which differs for negative ties, so spell out the JS semantics.
pub(crate) fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// `String(n)`: shortest round-trip, plain notation below 1e21, `-0` as `"0"`.
fn js_num_string(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return format!("{}", value as i128);
    }
    format!("{value}")
}

/// MMR value behind `stats.ts` formatters (`ratedCampaigns` is display-irrelevant).
pub struct StatsMmr {
    pub rating: f64,
    pub rd: f64,
    pub provisional: bool,
}

/// `stats.ts:164` — `"1500"`, `"1500?"`, `"—"`.
pub fn format_mmr(mmr: Option<&StatsMmr>) -> String {
    match mmr {
        Some(mmr) => format!(
            "{}{}",
            js_num_string(js_round(mmr.rating)),
            if mmr.provisional { "?" } else { "" }
        ),
        None => "—".to_owned(),
    }
}

/// `stats.ts:167` — `"1500 ± 100"`, `"—"`.
pub fn format_mmr_range(mmr: Option<&StatsMmr>) -> String {
    match mmr {
        Some(mmr) => format!(
            "{} ± {}",
            format_mmr(Some(mmr)),
            js_num_string(js_round(2.0 * mmr.rd))
        ),
        None => "—".to_owned(),
    }
}

/// `stats.ts:170` — `"5 / 3"`.
pub fn format_kd(kills: i64, deaths: i64) -> String {
    format!("{kills} / {deaths}")
}

/// `stats.ts:172` — score rounded to cents, `"1.23"`, `"100"`.
pub fn format_score(score: f64) -> String {
    js_num_string(js_round(score * 100.0) / 100.0)
}

/// `stats.ts:174` — `"10 / 3"`.
pub fn format_battles(matches: i64, wins: i64) -> String {
    format!("{matches} / {wins}")
}

/// `stats.ts:177` — stored rank or the 1-based position on the page.
pub fn display_rank(rank: Option<i64>, index: i64, page: i64, limit: i64) -> i64 {
    rank.unwrap_or((page - 1) * limit + index + 1)
}

/// `StatsScreen.tsx:69` — `Date(ms).toLocaleString('ru-RU',
/// {dateStyle:'short', timeStyle:'short'})`, i.e. `"24.10.2026, 14:05"`.
/// The TS build renders in the local zone; the offset is explicit here so
/// tests pin a fixed zone instead of the machine default.
/// `tz_offset_minutes` is east-positive (Moscow +180).
pub fn format_stats_time(ms: i64, tz_offset_minutes: i32) -> String {
    let local_ms = ms + i64::from(tz_offset_minutes) * 60_000;
    let days = local_ms.div_euclid(86_400_000);
    let day_ms = local_ms.rem_euclid(86_400_000);
    // Howard Hinnant's days-to-civil (1970-01-01 == day 0 after the shift).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    year += i64::from(month <= 2);
    format!(
        "{day:02}.{month:02}.{year}, {:02}:{:02}",
        day_ms / 3_600_000,
        (day_ms / 60_000) % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_time_matches_ru_short_shape_in_fixed_zones() {
        // Node: Date(1761300000000).toLocaleString('ru-RU', {short,short}, UTC).
        assert_eq!(format_stats_time(0, 0), "01.01.1970, 00:00");
        assert_eq!(format_stats_time(1_761_300_000_000, 0), "24.10.2025, 10:00");
        assert_eq!(
            format_stats_time(1_761_300_000_000, 180),
            "24.10.2025, 13:00"
        );
        assert_eq!(format_stats_time(0, -300), "31.12.1969, 19:00");
    }
}
