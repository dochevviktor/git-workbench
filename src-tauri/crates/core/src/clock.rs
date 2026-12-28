//! Time as the IPC contract writes it.

use std::sync::Arc;

use time::format_description::FormatItem;
use time::macros::format_description;
use time::OffsetDateTime;

/// A source of the current time. Tests substitute a fixed one.
pub type Clock = Arc<dyn Fn() -> OffsetDateTime + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(OffsetDateTime::now_utc)
}

const ISO_FORMAT: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");

/// Formats like JavaScript's `Date.prototype.toISOString`: UTC with millisecond precision.
pub fn iso_timestamp(moment: OffsetDateTime) -> String {
    moment
        .to_offset(time::UtcOffset::UTC)
        .format(ISO_FORMAT)
        .unwrap_or_else(|_| "1970-01-01T00:00:00.000Z".to_owned())
}

pub fn now_iso() -> String {
    iso_timestamp(OffsetDateTime::now_utc())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_like_javascript() {
        let moment = OffsetDateTime::from_unix_timestamp_nanos(1_798_374_896_789_000_000).unwrap();
        assert_eq!(iso_timestamp(moment), "2026-12-27T12:34:56.789Z");
        assert_eq!(iso_timestamp(OffsetDateTime::UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        let offset = moment.to_offset(time::UtcOffset::from_hms(2, 0, 0).unwrap());
        assert_eq!(iso_timestamp(offset), "2026-12-27T12:34:56.789Z");
    }
}
