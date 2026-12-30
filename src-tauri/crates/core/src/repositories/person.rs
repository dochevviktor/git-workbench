//! Who made a commit and when, as the history, the commit view and the rebase plan show it.

use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, UtcOffset};

/// Makes `%ad` and `%cd` print `<seconds> <offset>`, whatever `log.date` says.
pub(crate) const RAW_DATES: &str = "--date=raw";
/// What Git shows for a date it cannot interpret.
pub(super) const EPOCH: &str = "1970-01-01T00:00:00Z";

/// `repositoryHistoryPersonSchema`. The date is strict ISO 8601 with the person's own offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHistoryPerson {
    pub name: String,
    pub email: String,
    pub date: String,
}

/// The contract's text of a raw Git date: strict ISO 8601 with the person's own offset, as `%aI`
/// prints an ordinary date.
///
/// `raw` is `<seconds> <offset>`, which `%ad` and `%cd` print with [`RAW_DATES`]. Commands that read
/// commits use that form, because for some dates `%aI` prints no date or ends the whole command.
///
/// The contract knows years of four digits and offsets below 24 hours. A date outside those years,
/// or one Git finds none in, becomes the epoch, which is also what `git log` shows when it cannot
/// interpret a date. An offset that is no time of day leaves the instant, shown in UTC.
pub(crate) fn contract_date(raw: &str) -> String {
    let Some(date) = parse_date(raw) else {
        return EPOCH.to_owned();
    };
    let mut text = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute(),
        date.second()
    );
    let offset = date.offset();
    if offset.is_utc() {
        text.push('Z');
    } else {
        let sign = if offset.is_negative() { '-' } else { '+' };
        let (hours, minutes, _) = offset.as_hms();
        text.push_str(&format!(
            "{sign}{:02}:{:02}",
            hours.unsigned_abs(),
            minutes.unsigned_abs()
        ));
    }
    text
}

/// The earliest of some raw Git dates, as [`contract_date`] shows it. That is not the smallest of
/// the texts: they are in the time zones of their authors.
pub(crate) fn earliest_contract_date<'a>(raw: impl Iterator<Item = &'a str>) -> Option<String> {
    raw.map(|raw| {
        (
            parse_date(raw).unwrap_or(OffsetDateTime::UNIX_EPOCH),
            contract_date(raw),
        )
    })
    .min()
    .map(|(_, date)| date)
}

fn parse_date(raw: &str) -> Option<OffsetDateTime> {
    let in_contract = |date: &OffsetDateTime| (0..=9_999).contains(&date.year());
    let (seconds, offset) = raw.split_once(' ')?;
    let instant = OffsetDateTime::from_unix_timestamp(seconds.parse().ok()?).ok()?;
    parse_offset(offset)
        .and_then(|offset| instant.checked_to_offset(offset))
        .filter(in_contract)
        .or(Some(instant).filter(in_contract))
}

/// `+hhmm` or `-hhmm`, if that is less than a day.
fn parse_offset(value: &str) -> Option<UtcOffset> {
    let (sign, digits) = match value.split_at_checked(1)? {
        ("+", digits) => (1, digits),
        ("-", digits) => (-1, digits),
        _ => return None,
    };
    let number: i32 = digits.parse().ok()?;
    let (hours, minutes) = (number / 100, number % 100);
    if !(0..24).contains(&hours) || !(0..60).contains(&minutes) {
        return None;
    }
    UtcOffset::from_whole_seconds(sign * (hours * 60 + minutes) * 60).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_earliest_date_is_the_earliest_moment_and_not_the_smallest_text() {
        // 01:00 on the 2nd at +14:00 is an hour before noon on the 1st at UTC.
        let (kiribati, utc) = ("1735729200 +1400", "1735732800 +0000");
        assert!(contract_date(kiribati) > contract_date(utc));
        assert_eq!(
            earliest_contract_date([utc, kiribati].into_iter()).as_deref(),
            Some("2025-01-02T01:00:00+14:00")
        );
        // A date Git cannot read counts as the epoch it is shown as.
        assert_eq!(earliest_contract_date([utc, ""].into_iter()).as_deref(), Some(EPOCH));
        assert_eq!(earliest_contract_date(std::iter::empty()), None);
    }
}
