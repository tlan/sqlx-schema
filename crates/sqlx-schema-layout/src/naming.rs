//! Migration ids: `<prefix>_<description>`, where the prefix follows the
//! project's [`NamingScheme`] and orders the migrations of one folder.
//!
//! ```text
//! 0012_add_phone                  sequence: a number of at least 4 digits
//! 20261129143005_add_phone        timestamp: YYYYMMDDHHmmSS in UTC
//! ```

use std::time::{SystemTime, UNIX_EPOCH};

/// How migration ids start, set by `naming` in the settings file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NamingScheme {
    /// A number of at least 4 digits: `0012_add_phone`.
    #[default]
    Sequence,
    /// The creation time `YYYYMMDDHHmmSS` in UTC: `20261129143005_add_phone`,
    /// so two people adding migrations on the same day do not collide.
    Timestamp,
}

/// Longest migration id: ids are directory names, database values and Rust
/// string literals.
pub const MAX_MIGRATION_ID_LENGTH: usize = 100;

impl NamingScheme {
    /// The scheme named `text` in the settings file (`sequence` or `timestamp`).
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "sequence" => Some(NamingScheme::Sequence),
            "timestamp" => Some(NamingScheme::Timestamp),
            _ => None,
        }
    }

    /// The name the settings file uses.
    pub fn as_str(self) -> &'static str {
        match self {
            NamingScheme::Sequence => "sequence",
            NamingScheme::Timestamp => "timestamp",
        }
    }

    /// The prefix of `id` as a number, used to order a folder's migrations,
    /// or what is wrong with the id.
    pub fn order_key(self, id: &str) -> Result<u64, String> {
        let example = match self {
            NamingScheme::Sequence => "0012_add_phone",
            NamingScheme::Timestamp => "20261129143005_add_phone",
        };
        let invalid = |reason: &str| {
            format!("migration id `{id}` {reason} (naming = \"{}\" expects e.g. `{example}`)", self.as_str())
        };
        if id.len() > MAX_MIGRATION_ID_LENGTH {
            return Err(invalid(&format!("is longer than {MAX_MIGRATION_ID_LENGTH} characters")));
        }
        let Some((prefix, description)) = id.split_once('_') else {
            return Err(invalid("has no `_` between its prefix and description"));
        };
        if description.is_empty() || !description.chars().all(is_description_character) {
            return Err(invalid("needs a description of lowercase letters, digits and `_` after the prefix"));
        }
        if prefix.is_empty() || !prefix.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid("must start with digits"));
        }
        match self {
            NamingScheme::Sequence if prefix.len() < 4 => Err(invalid("needs a prefix of at least 4 digits")),
            NamingScheme::Sequence if prefix.len() > 18 => Err(invalid("has a prefix of more than 18 digits")),
            NamingScheme::Timestamp if prefix.len() != 14 || !is_timestamp(prefix) => {
                Err(invalid("needs a YYYYMMDDHHmmSS prefix"))
            }
            _ => prefix.parse().map_err(|_| invalid("has a prefix that is not a number")),
        }
    }

    /// New ids for `descriptions`, in that order, after every id in
    /// `existing`: for `sequence` the numbers after the highest prefix there;
    /// for `timestamp` `now`, one second apart, later than every existing
    /// prefix. Ids in `existing` that do not follow the scheme are ignored.
    pub fn new_ids<'id>(
        self,
        existing: impl IntoIterator<Item = &'id str>,
        descriptions: &[&str],
        now: SystemTime,
    ) -> Vec<String> {
        let highest = existing.into_iter().filter_map(|id| self.order_key(id).ok()).max();
        let first = match self {
            NamingScheme::Sequence => highest.map_or(1, |highest| highest + 1),
            NamingScheme::Timestamp => {
                let now = timestamp_number(now);
                highest.map_or(now, |highest| now.max(next_second(highest)))
            }
        };
        let mut prefix = first;
        descriptions
            .iter()
            .map(|description| {
                let id = match self {
                    NamingScheme::Sequence => format!("{prefix:04}_{description}"),
                    NamingScheme::Timestamp => format!("{prefix:014}_{description}"),
                };
                prefix = match self {
                    NamingScheme::Sequence => prefix + 1,
                    NamingScheme::Timestamp => next_second(prefix),
                };
                id
            })
            .collect()
    }
}

/// `add_phone` from `0012_add_phone` (or from an id of an older layout,
/// `dev_0001_add_phone`): the id without its leading prefix.
pub fn description_of(id: &str) -> &str {
    let mut parts = id.splitn(3, '_');
    let (first, second, rest) = (parts.next(), parts.next(), parts.next());
    let is_number = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    match (first, second, rest) {
        (Some(first), Some(_), _) if is_number(first) => &id[first.len() + 1..],
        (Some(_), Some(second), Some(rest)) if is_number(second) => rest,
        _ => id,
    }
}

fn is_description_character(character: char) -> bool {
    character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
}

/// A valid `YYYYMMDDHHmmSS` (14 digits checked by the caller).
fn is_timestamp(prefix: &str) -> bool {
    let field = |range: std::ops::Range<usize>| prefix[range].parse::<u32>().unwrap_or(u32::MAX);
    let (year, month, day) = (field(0..4), field(4..6), field(6..8));
    let (hour, minute, second) = (field(8..10), field(10..12), field(12..14));
    year >= 1970
        && (1..=12).contains(&month)
        && (1..=days_in_month(year, month)).contains(&day)
        && hour < 24
        && minute < 60
        && second < 60
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// `time` as the number `YYYYMMDDHHmmSS` in UTC.
fn timestamp_number(time: SystemTime) -> u64 {
    let seconds = time.duration_since(UNIX_EPOCH).map_or(0, |duration| duration.as_secs());
    from_parts(civil_from_days(seconds / 86_400), seconds % 86_400)
}

fn from_parts((year, month, day): (u64, u64, u64), second_of_day: u64) -> u64 {
    let (hour, minute, second) = (second_of_day / 3600, second_of_day % 3600 / 60, second_of_day % 60);
    ((((year * 100 + month) * 100 + day) * 100 + hour) * 100 + minute) * 100 + second
}

/// The timestamp one second after `timestamp` (a valid `YYYYMMDDHHmmSS`).
fn next_second(timestamp: u64) -> u64 {
    let day_number =
        days_from_civil(timestamp / 10_000_000_000, timestamp / 100_000_000 % 100, timestamp / 1_000_000 % 100);
    let second_of_day = timestamp / 10_000 % 100 * 3600 + timestamp / 100 % 100 * 60 + timestamp % 100;
    let seconds = day_number * 86_400 + second_of_day + 1;
    from_parts(civil_from_days(seconds / 86_400), seconds % 86_400)
}

/// (year, month, day) of a day number since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// The day number since 1970-01-01 of a date from 1970 on.
fn days_from_civil(year: u64, month: u64, day: u64) -> u64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year - era * 400;
    let month_index = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn ids_follow_the_scheme() {
        assert_eq!(NamingScheme::Sequence.order_key("0012_add_phone"), Ok(12));
        assert_eq!(NamingScheme::Sequence.order_key("12345_add_phone"), Ok(12345));
        assert_eq!(NamingScheme::Timestamp.order_key("20261129143005_add_phone"), Ok(20_261_129_143_005));
        for (scheme, id) in [
            (NamingScheme::Sequence, "012_add_phone"),
            (NamingScheme::Sequence, "0012"),
            (NamingScheme::Sequence, "0012_"),
            (NamingScheme::Sequence, "0012_Add_Phone"),
            (NamingScheme::Sequence, "dev_0001_add_phone"),
            (NamingScheme::Timestamp, "0012_add_phone"),
            (NamingScheme::Timestamp, "20261329143005_add_phone"),
            (NamingScheme::Timestamp, "20260230143005_add_phone"),
            (NamingScheme::Timestamp, "20261129246005_add_phone"),
        ] {
            assert!(scheme.order_key(id).is_err(), "{id} should be refused by {scheme:?}");
        }
        let error = NamingScheme::Timestamp.order_key("0012_add_phone").unwrap_err();
        assert!(error.contains("expects e.g. `20261129143005_add_phone`"), "{error}");
    }

    #[test]
    fn new_sequence_ids_follow_the_highest() {
        let ids = NamingScheme::Sequence.new_ids(["0003_a", "0011_b", "r1_old"], &["c", "d"], SystemTime::now());
        assert_eq!(ids, ["0012_c", "0013_d"]);
        assert_eq!(NamingScheme::Sequence.new_ids([], &["first"], SystemTime::now()), ["0001_first"]);
    }

    #[test]
    fn new_timestamp_ids_are_now_and_after_every_existing_one() {
        // 2026-11-29 14:30:05 UTC
        let now = UNIX_EPOCH + Duration::from_secs(1_795_962_605);
        assert_eq!(NamingScheme::Timestamp.new_ids([], &["a", "b"], now), ["20261129143005_a", "20261129143006_b"]);
        let later = NamingScheme::Timestamp.new_ids(["20261231235959_x"], &["a", "b"], now);
        assert_eq!(later, ["20270101000000_a", "20270101000001_b"]);
    }

    #[test]
    fn the_calendar_round_trips() {
        for days in [0, 59, 60, 365, 789, 10_957, 20_421, 30_000] {
            let (year, month, day) = civil_from_days(days);
            assert_eq!(days_from_civil(year, month, day), days, "{year}-{month}-{day}");
        }
        assert_eq!(next_second(20_240_228_235_959), 20_240_229_000_000);
    }

    #[test]
    fn description_drops_the_prefix() {
        assert_eq!(description_of("0012_add_phone"), "add_phone");
        assert_eq!(description_of("20261129143005_add_phone"), "add_phone");
        assert_eq!(description_of("dev_0001_add_phone"), "add_phone");
        assert_eq!(description_of("squashed"), "squashed");
    }
}
