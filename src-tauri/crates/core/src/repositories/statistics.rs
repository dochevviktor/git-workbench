//! Bounded, cancellable history statistics.
//!
//! One read answers how many commits each author made, how they spread over months and which
//! files they touched, for the history reachable from `HEAD` within an optional range of author
//! dates. Every stage has a limit that the user can raise in fixed steps; a read that would exceed
//! one fails as a whole instead of publishing partial totals.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, GitError, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::validate::{check, is_ecmascript_whitespace, is_repository_id, Validate, Validation};
use crate::text::{truncate_utf16, utf16_len};

#[cfg(test)]
mod tests;

/// How long a scan of the history and a computed range stay reusable.
const CACHE_LIFETIME: Duration = Duration::from_secs(60);
/// The number of commits the date scan accepts before any date filtering.
const METADATA_COMMIT_LIMIT: usize = 500_000;
/// Range results above this size are computed again rather than kept in memory.
const CACHED_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const MONTH_LIMIT: usize = 12_000;

/// `statisticsLimitScaleSchema`: the factor by which the user raised the computation limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StatisticsLimitScale {
    #[default]
    One,
    Two,
    Five,
    Ten,
}

impl StatisticsLimitScale {
    pub fn factor(self) -> u32 {
        match self {
            StatisticsLimitScale::One => 1,
            StatisticsLimitScale::Two => 2,
            StatisticsLimitScale::Five => 5,
            StatisticsLimitScale::Ten => 10,
        }
    }

    pub fn from_factor(factor: u64) -> Option<Self> {
        match factor {
            1 => Some(StatisticsLimitScale::One),
            2 => Some(StatisticsLimitScale::Two),
            5 => Some(StatisticsLimitScale::Five),
            10 => Some(StatisticsLimitScale::Ten),
            _ => None,
        }
    }
}

impl Serialize for StatisticsLimitScale {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_u32(self.factor())
    }
}

impl<'de> Deserialize<'de> for StatisticsLimitScale {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Factor;

        impl serde::de::Visitor<'_> for Factor {
            type Value = StatisticsLimitScale;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("one of the numbers 1, 2, 5 or 10")
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> std::result::Result<Self::Value, E> {
                StatisticsLimitScale::from_factor(value)
                    .ok_or_else(|| E::invalid_value(serde::de::Unexpected::Unsigned(value), &self))
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> std::result::Result<Self::Value, E> {
                u64::try_from(value)
                    .ok()
                    .and_then(StatisticsLimitScale::from_factor)
                    .ok_or_else(|| E::invalid_value(serde::de::Unexpected::Signed(value), &self))
            }

            fn visit_f64<E: serde::de::Error>(self, value: f64) -> std::result::Result<Self::Value, E> {
                [1_u64, 2, 5, 10]
                    .into_iter()
                    .find(|factor| *factor as f64 == value)
                    .and_then(StatisticsLimitScale::from_factor)
                    .ok_or_else(|| E::invalid_value(serde::de::Unexpected::Float(value), &self))
            }
        }

        deserializer.deserialize_any(Factor)
    }
}

/// The bounds of one statistics read at a given scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatisticsLimits {
    /// Commits in the selected date range.
    pub commits: usize,
    /// Distinct paths touched in the range.
    pub paths: usize,
    /// File changes summed over all commits of the range.
    pub changes: usize,
    /// Output of the log that lists the changed paths.
    pub output_bytes: usize,
    /// The deadline of the whole read, which the caller enforces through the cancellation token.
    pub timeout_ms: u64,
}

/// `statisticsLimits`: the bounds for `scale`, or for the standard scale when none was chosen.
pub fn statistics_limits(scale: Option<StatisticsLimitScale>) -> StatisticsLimits {
    let factor = scale.unwrap_or_default().factor() as usize;
    StatisticsLimits {
        commits: 10_000 * factor,
        paths: 2_000 * factor,
        changes: 100_000 * factor,
        output_bytes: 16 * 1024 * 1024 * factor,
        timeout_ms: 15_000 + 8_000 * factor as u64,
    }
}

/// `statisticsRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatisticsRequest {
    pub id: String,
    /// Names this read so that the window which started it can cancel it.
    pub read_id: String,
    /// The first author date (UTC, `YYYY-MM-DD`) to include.
    #[serde(deserialize_with = "required_nullable")]
    pub from: Option<String>,
    /// The last author date (UTC, `YYYY-MM-DD`) to include.
    #[serde(deserialize_with = "required_nullable")]
    pub to: Option<String>,
    /// Discards what earlier reads of this history kept.
    pub refresh: bool,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub limit_scale: Option<StatisticsLimitScale>,
}

impl Validate for StatisticsRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_read_id(&self.read_id), "read id")?;
        check(self.from.as_deref().is_none_or(is_day), "from")?;
        check(self.to.as_deref().is_none_or(is_day), "to")?;
        match (&self.from, &self.to) {
            (Some(from), Some(to)) => check(from <= to, "Invalid date range"),
            _ => Ok(()),
        }
    }
}

/// `statisticsCancelSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatisticsCancel {
    pub id: String,
    pub read_id: String,
}

impl Validate for StatisticsCancel {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_read_id(&self.read_id), "read id")
    }
}

/// One commit of the selected range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatisticsCommit {
    pub oid: String,
    /// `Name <email>` exactly as recorded, without mailmap rewriting.
    pub author: String,
    /// The author date in UTC.
    pub date: String,
    pub subject: String,
}

/// The number of commits authored in one calendar month (`YYYY-MM`, UTC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatisticsMonth {
    pub month: String,
    pub count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatisticsAuthor {
    pub author: String,
    pub count: u32,
}

/// A path and the commits that changed it, as indexes into [`Statistics::commits`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatisticsFile {
    pub path: String,
    pub commits: Vec<u32>,
}

/// `statisticsSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Statistics {
    /// The commit the statistics were computed from; `None` on an unborn branch.
    pub head: Option<String>,
    /// History is incomplete: the repository is a shallow clone.
    pub shallow: bool,
    /// The requested first day, or the earliest author date found.
    pub from: Option<String>,
    /// The requested last day, or the latest author date found.
    pub to: Option<String>,
    pub commits: Vec<StatisticsCommit>,
    /// Every month from `from` to `to`, including those without commits.
    pub months: Vec<StatisticsMonth>,
    /// Most commits first.
    pub authors: Vec<StatisticsAuthor>,
    /// Most changes first.
    pub files: Vec<StatisticsFile>,
}

/// One commit as the path log reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatisticsEntry {
    pub oid: String,
    pub author: String,
    /// The author date in UTC, `YYYY-MM-DD`.
    pub date: String,
    pub subject: String,
    /// The changed paths, relative to the first parent.
    pub paths: Vec<String>,
}

/// A field the schema requires but allows to be `null`: an absent key is an error.
fn required_nullable<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// An optional field that may be absent but not `null`.
fn present<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// A calendar date as the contract's `z.iso.date()` accepts it, leap years included.
fn is_day(value: &str) -> bool {
    static DAY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:(?:[0-9][0-9][2468][048]|[0-9][0-9][13579][26]|[0-9][0-9]0[48]|[02468][048]00|[13579][26]00)-02-29",
            r"|[0-9]{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12][0-9]|3[01])",
            r"|(?:0[469]|11)-(?:0[1-9]|[12][0-9]|30)|(?:02)-(?:0[1-9]|1[0-9]|2[0-8])))$",
        ))
        .expect("a valid built-in pattern")
    });
    DAY.is_match(value)
}

/// `YYYY-MM` with a month from 01 to 12.
fn is_month(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 7
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && matches!((bytes[5], bytes[6]), (b'0', b'1'..=b'9') | (b'1', b'0'..=b'2'))
}

/// A UUID as the contract's `z.string().uuid()` accepts it: versions 1 to 8 of the RFC 9562
/// variant, the nil UUID and the max UUID.
fn is_read_id(value: &str) -> bool {
    if value == "00000000-0000-0000-0000-000000000000" || value == "ffffffff-ffff-ffff-ffff-ffffffffffff" {
        return true;
    }
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            14 => (b'1'..=b'8').contains(byte),
            19 => matches!(byte, b'8' | b'9' | b'a' | b'b' | b'A' | b'B'),
            _ => byte.is_ascii_hexdigit(),
        })
}

/// A full object ID as Git prints it: 40 to 64 lower-case hexadecimal digits.
fn is_statistics_oid(value: &[u8]) -> bool {
    (40..=64).contains(&value.len()) && value.iter().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// JavaScript's `Number(text)`: surrounding white space is ignored, an empty string is zero, and
/// anything that is not a complete numeric literal is NaN.
fn js_number(text: &str) -> f64 {
    let text = text.trim_matches(is_ecmascript_whitespace);
    if text.is_empty() {
        return 0.0;
    }
    match text {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefixes, radix) in [(["0x", "0X"], 16), (["0o", "0O"], 8), (["0b", "0B"], 2)] {
        if let Some(digits) = prefixes.iter().find_map(|prefix| text.strip_prefix(prefix)) {
            if digits.is_empty() {
                return f64::NAN;
            }
            return digits
                .chars()
                .try_fold(0.0, |total, digit| {
                    Some(total * f64::from(radix) + f64::from(digit.to_digit(radix)?))
                })
                .unwrap_or(f64::NAN);
        }
    }
    if text
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b'e' | b'E' | b'+' | b'-'))
    {
        text.parse().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    }
}

/// JavaScript's `String(number)` for the whole numbers and NaN that date arithmetic produces.
fn js_string(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else if value.is_infinite() {
        (if value > 0.0 { "Infinity" } else { "-Infinity" }).to_owned()
    } else if value == value.trunc() && value.abs() < 1e21 {
        format!("{}", value as i128)
    } else {
        format!("{value}")
    }
}

/// `value.slice(start, end)` counted in UTF-16 code units, never splitting a character.
fn utf16_slice(value: &str, start: usize, end: usize) -> &str {
    let tail = &value[truncate_utf16(value, start).len()..];
    truncate_utf16(tail, end.saturating_sub(start))
}

/// The proleptic Gregorian date of a day counted from 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// The first ten characters of the ISO timestamp JavaScript prints for `seconds` after the epoch:
/// the UTC date for the years 0 to 9999, and the start of the sign-prefixed six-digit form outside
/// them. `None` where JavaScript has no date (beyond 8.64e15 milliseconds, or not a number).
fn utc_day(seconds: f64) -> Option<String> {
    let milliseconds = seconds * 1000.0;
    if !milliseconds.is_finite() || milliseconds.abs() > 8.64e15 {
        return None;
    }
    let days = (milliseconds.trunc() / 86_400_000.0).floor() as i64;
    let (year, month, day) = civil_from_days(days);
    let text = if (0..=9999).contains(&year) {
        format!("{year:04}-{month:02}-{day:02}")
    } else {
        format!(
            "{}{:06}-{month:02}-{day:02}",
            if year < 0 { '-' } else { '+' },
            year.abs()
        )
    };
    Some(text[..10].to_owned())
}

/// A count with thousands separators, as `toLocaleString('en-US')` prints it.
fn grouped(value: usize) -> String {
    let digits = value.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

fn limit(kind: &str, maximum: usize) -> Error {
    Error::unavailable(format!(
        "Statistics exceed the {} {kind} limit for this date range. Narrow the range or increase the Computation limit.",
        grouped(maximum)
    ))
}

fn cancelled() -> Error {
    GitError::Cancelled.into()
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Orders arbitrary text without regard to case, then by code point so that the order is total.
fn compare_text(left: &str, right: &str) -> Ordering {
    left.chars()
        .flat_map(char::to_lowercase)
        .cmp(right.chars().flat_map(char::to_lowercase))
        .then_with(|| left.cmp(right))
}

/// Parses the log that lists each selected commit with the paths it changed.
///
/// Headers and paths are NUL-delimited; only Git's one separator line feed is removed, never
/// white space that belongs to a file name. The limits of `scale` apply to the number of commits
/// and to the number of file changes, and the work stops when `cancel` is cancelled.
pub async fn parse_statistics_log(
    output: &[u8],
    cancel: &CancellationToken,
    scale: Option<StatisticsLimitScale>,
) -> Result<Vec<StatisticsEntry>> {
    let limits = statistics_limits(scale);
    let mut tokens: Vec<&[u8]> = output.split(|byte| *byte == 0).collect();
    let mut entries: Vec<StatisticsEntry> = Vec::new();
    let mut index = 0;
    let mut touches = 0;
    while index + 1 < tokens.len() {
        if !tokens[index].is_empty() {
            return Err(Error::internal("Invalid statistics header"));
        }
        let field = |offset: usize| tokens.get(index + offset).copied();
        let (oid, name, email, timestamp, subject) = (field(1), field(2), field(3), field(4), field(5));
        index += 6;
        let timestamp = timestamp.map_or(f64::NAN, |token| js_number(&String::from_utf8_lossy(token)));
        let (Some(oid), Some(name), Some(email), Some(subject)) = (oid, name, email, subject) else {
            return Err(Error::internal("Invalid statistics commit"));
        };
        if !is_statistics_oid(oid) || !timestamp.is_finite() {
            return Err(Error::internal("Invalid statistics commit"));
        }
        let date = utc_day(timestamp).ok_or_else(|| Error::internal("Invalid statistics commit date"))?;
        let mut paths = Vec::new();
        if let Some(first) = tokens.get(index).copied().and_then(|token| token.strip_prefix(b"\n")) {
            tokens[index] = first;
            while index < tokens.len() && !tokens[index].is_empty() {
                paths.push(lossy(tokens[index]));
                index += 1;
            }
        }
        touches += paths.len();
        entries.push(StatisticsEntry {
            oid: lossy(oid),
            author: format!("{} <{}>", String::from_utf8_lossy(name), String::from_utf8_lossy(email)),
            date,
            subject: lossy(subject),
            paths,
        });
        if entries.len() > limits.commits {
            return Err(limit("commit", limits.commits));
        }
        if touches > limits.changes {
            return Err(limit("file-change", limits.changes));
        }
        if entries.len() % 128 == 0 {
            tokio::task::yield_now().await;
        }
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
    }
    Ok(entries)
}

/// The author date of one commit of the scanned history.
struct DatedCommit {
    oid: String,
    date: String,
}

#[derive(Clone, PartialEq, Eq)]
struct HistoryKey {
    cwd: PathBuf,
    head: Option<String>,
    shallow: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct RangeKey {
    history: HistoryKey,
    from: Option<String>,
    to: Option<String>,
    scale: StatisticsLimitScale,
}

struct HistoryScan {
    time: Instant,
    commits: Arc<Vec<DatedCommit>>,
}

struct RangeResult {
    time: Instant,
    entries: Arc<Vec<StatisticsEntry>>,
}

/// The two most recently added values, oldest first.
struct Recent<K, V> {
    entries: Vec<(K, V)>,
}

impl<K, V> Default for Recent<K, V> {
    fn default() -> Self {
        Self { entries: Vec::new() }
    }
}

impl<K: PartialEq, V> Recent<K, V> {
    fn get(&self, key: &K) -> Option<&V> {
        self.entries
            .iter()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| value)
    }

    /// Makes room by dropping the oldest value when two are held, then stores `value`. A key that
    /// is still present keeps its age.
    fn insert(&mut self, key: K, value: V) {
        if self.entries.len() >= 2 {
            self.entries.remove(0);
        }
        match self.entries.iter_mut().find(|(existing, _)| *existing == key) {
            Some(entry) => entry.1 = value,
            None => self.entries.push((key, value)),
        }
    }

    fn remove(&mut self, key: &K) {
        self.entries.retain(|(existing, _)| existing != key);
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

#[derive(Default)]
struct Caches {
    /// Author dates of whole histories, so that changing the range does not scan again.
    metadata: Recent<HistoryKey, HistoryScan>,
    /// Small range results, so that reopening the same view is immediate.
    ranges: Recent<RangeKey, RangeResult>,
}

/// Computes statistics and remembers recent work for one minute.
///
/// Reads may run concurrently; each one is bounded by its own limits and cancellation token.
#[derive(Default)]
pub struct StatisticsService {
    caches: Mutex<Caches>,
}

impl StatisticsService {
    pub fn new() -> Self {
        Self::default()
    }

    fn caches(&self) -> MutexGuard<'_, Caches> {
        self.caches.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets every remembered scan and range.
    pub fn clear(&self) {
        let mut caches = self.caches();
        caches.ranges.clear();
        caches.metadata.clear();
    }

    /// Reads the statistics of the history reachable from `HEAD` in `cwd`.
    ///
    /// Fails with an expected `UNAVAILABLE` error when a limit of the request's scale is exceeded,
    /// and with a cancellation when `cancel` is cancelled. The caller owns the overall deadline
    /// ([`StatisticsLimits::timeout_ms`]) and enforces it through `cancel`.
    pub async fn read(
        &self,
        runner: &dyn GitRun,
        cwd: &Path,
        request: &StatisticsRequest,
        cancel: &CancellationToken,
    ) -> Result<Statistics> {
        let limits = statistics_limits(request.limit_scale);
        let scale = request.limit_scale.unwrap_or_default();
        let options = || {
            RunOptions::new(cwd)
                .cancel(Some(cancel.clone()))
                .timeout_ms(2_000)
                .max_output_bytes(1024 * 1024)
        };
        let resolved = runner
            .run(
                &git_args!["--no-replace-objects", "rev-parse", "--verify", "HEAD^{commit}"],
                options(),
            )
            .await;
        let head = match resolved {
            Ok(result) => Some(result.text().trim().to_owned()),
            Err(error) if error.is_git_command() => {
                // Only an unborn symbolic HEAD is empty; missing/corrupt objects remain errors.
                let reference = runner
                    .run(&git_args!["symbolic-ref", "-q", "HEAD"], options())
                    .await?
                    .text()
                    .trim()
                    .to_owned();
                let failure = match runner
                    .run(&git_args!["show-ref", "--verify", "--quiet", reference], options())
                    .await
                {
                    Ok(_) => error,
                    Err(missing) => missing,
                };
                if failure.git_command().is_none_or(|command| command.exit_code != Some(1)) {
                    return Err(failure);
                }
                None
            }
            Err(error) => return Err(error),
        };
        let shallow = runner
            .run(&git_args!["rev-parse", "--is-shallow-repository"], options())
            .await?
            .text()
            .trim()
            == "true";
        let history_key = HistoryKey {
            cwd: cwd.to_owned(),
            head: head.clone(),
            shallow,
        };
        let range_key = RangeKey {
            history: history_key.clone(),
            from: request.from.clone(),
            to: request.to.clone(),
            scale,
        };
        let in_range = |date: &str| {
            request
                .from
                .as_deref()
                .is_none_or(|from| from.is_empty() || date >= from)
                && request.to.as_deref().is_none_or(|to| to.is_empty() || date <= to)
        };
        let cached = self
            .caches()
            .ranges
            .get(&range_key)
            .filter(|range| range.time.elapsed() < CACHE_LIFETIME)
            .map(|range| Arc::clone(&range.entries));
        let mut entries: Arc<Vec<StatisticsEntry>> = Arc::default();
        if let Some(head) = head.as_deref().filter(|head| !head.is_empty()) {
            if let Some(known) = cached.filter(|_| !request.refresh) {
                entries = known;
            } else {
                if request.refresh {
                    let mut caches = self.caches();
                    caches.ranges.clear();
                    caches.metadata.remove(&history_key);
                }
                let scanned = self
                    .caches()
                    .metadata
                    .get(&history_key)
                    .filter(|scan| scan.time.elapsed() < CACHE_LIFETIME)
                    .map(|scan| Arc::clone(&scan.commits));
                let commits = match scanned {
                    Some(commits) => commits,
                    None => {
                        // Author dates can be out of order and differ from committer dates. Git --since
                        // would prune valid commits, so scan compact metadata without reading any diffs.
                        let result = runner
                            .run(
                                &git_args![
                                    "--no-replace-objects",
                                    "-c",
                                    "log.showSignature=false",
                                    "log",
                                    "--no-notes",
                                    "--no-color",
                                    "--format=%H%x00%at",
                                    "--no-patch",
                                    "-z",
                                    "--max-count=500001",
                                    head,
                                    "--"
                                ],
                                options().timeout_ms(10_000).max_output_bytes(40 * 1024 * 1024),
                            )
                            .await?;
                        let commits = Arc::new(scan_author_dates(&result.stdout, cancel).await?);
                        self.caches().metadata.insert(
                            history_key.clone(),
                            HistoryScan {
                                time: Instant::now(),
                                commits: Arc::clone(&commits),
                            },
                        );
                        commits
                    }
                };
                let matching: Vec<&DatedCommit> = commits.iter().filter(|commit| in_range(&commit.date)).collect();
                if matching.len() > limits.commits {
                    return Err(limit("commit", limits.commits));
                }
                if !matching.is_empty() {
                    let mut selection = String::with_capacity(matching.len() * 65);
                    for commit in &matching {
                        selection.push_str(&commit.oid);
                        selection.push('\n');
                    }
                    let result = runner
                        .run(
                            &git_args![
                                "--no-replace-objects",
                                "-c",
                                "log.showSignature=false",
                                "log",
                                "--no-use-mailmap",
                                "--no-notes",
                                "--no-color",
                                "--encoding=UTF-8",
                                "--format=%x00%H%x00%an%x00%ae%x00%at%x00%s",
                                "--name-only",
                                "-z",
                                "--no-renames",
                                "--no-ext-diff",
                                "--no-textconv",
                                "--diff-merges=first-parent",
                                "--no-walk=unsorted",
                                "--stdin",
                                "--"
                            ],
                            options()
                                .timeout_ms(8_000 * u64::from(scale.factor()))
                                .max_output_bytes(limits.output_bytes)
                                .stdin(selection),
                        )
                        .await?;
                    let parsed = parse_statistics_log(&result.stdout, cancel, request.limit_scale).await?;
                    if parsed.len() != matching.len() {
                        return Err(Error::internal("Incomplete statistics history"));
                    }
                    entries = Arc::new(parsed);
                    // Keep only small range snapshots; increasing a limit must not pin large results in memory.
                    if String::from_utf8_lossy(&result.stdout).len() <= CACHED_OUTPUT_LIMIT {
                        self.caches().ranges.insert(
                            range_key,
                            RangeResult {
                                time: Instant::now(),
                                entries: Arc::clone(&entries),
                            },
                        );
                    }
                }
            }
        }

        let selected: Vec<&StatisticsEntry> = entries.iter().filter(|entry| in_range(&entry.date)).collect();
        let mut author_positions: HashMap<&str, usize> = HashMap::new();
        let mut authors: Vec<StatisticsAuthor> = Vec::new();
        let mut months: HashMap<&str, u32> = HashMap::new();
        let mut file_positions: HashMap<&str, usize> = HashMap::new();
        let mut files: Vec<StatisticsFile> = Vec::new();
        for (index, entry) in selected.iter().enumerate() {
            let position = *author_positions.entry(entry.author.as_str()).or_insert_with(|| {
                authors.push(StatisticsAuthor {
                    author: entry.author.clone(),
                    count: 0,
                });
                authors.len() - 1
            });
            authors[position].count += 1;
            *months.entry(truncate_utf16(&entry.date, 7)).or_default() += 1;
            let mut seen: HashSet<&str> = HashSet::new();
            for path in &entry.paths {
                if !seen.insert(path.as_str()) {
                    continue;
                }
                let position = *file_positions.entry(path.as_str()).or_insert_with(|| {
                    files.push(StatisticsFile {
                        path: path.clone(),
                        commits: Vec::new(),
                    });
                    files.len() - 1
                });
                files[position].commits.push(u32::try_from(index).unwrap_or(u32::MAX));
            }
            if files.len() > limits.paths {
                return Err(limit("path", limits.paths));
            }
            if index % 128 == 0 {
                tokio::task::yield_now().await;
            }
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
        }
        let earliest = selected.iter().map(|entry| entry.date.as_str()).min();
        let latest = selected.iter().map(|entry| entry.date.as_str()).max();
        let from = request.from.clone().or_else(|| earliest.map(str::to_owned));
        let to = request.to.clone().or_else(|| latest.map(str::to_owned));
        let mut buckets: Vec<StatisticsMonth> = Vec::new();
        if let (Some(from), Some(to)) = (
            from.as_deref().filter(|day| !day.is_empty()),
            to.as_deref().filter(|day| !day.is_empty()),
        ) {
            // The arithmetic is JavaScript's, on numbers and their decimal text: a date outside the
            // years 0 to 9999 does not have the `YYYY-MM-DD` shape, and must run into the month limit
            // below exactly as it always has rather than fail in some other way.
            let mut year = js_number(utf16_slice(from, 0, 4));
            let mut month = js_number(utf16_slice(from, 5, 7));
            let last = utf16_slice(to, 0, 7);
            loop {
                let label = format!("{:0>4}-{:0>2}", js_string(year), js_string(month));
                if label.as_str() > last {
                    break;
                }
                buckets.push(StatisticsMonth {
                    count: months.get(label.as_str()).copied().unwrap_or(0),
                    month: label,
                });
                if buckets.len() > MONTH_LIMIT {
                    return Err(Error::unavailable(
                        "The date range exceeds the 12,000-month safety limit. Narrow the date range.",
                    ));
                }
                month += 1.0;
                if month == 13.0 {
                    month = 1.0;
                    year += 1.0;
                }
            }
        }
        authors.sort_by(|left, right| {
            right
                .count
                .cmp(&left.count)
                .then_with(|| compare_text(&left.author, &right.author))
        });
        files.sort_by(|left, right| {
            right
                .commits
                .len()
                .cmp(&left.commits.len())
                .then_with(|| compare_text(&left.path, &right.path))
        });
        let statistics = Statistics {
            head,
            shallow,
            from,
            to,
            commits: selected
                .iter()
                .map(|entry| StatisticsCommit {
                    oid: entry.oid.clone(),
                    author: entry.author.clone(),
                    date: entry.date.clone(),
                    subject: entry.subject.clone(),
                })
                .collect(),
            months: buckets,
            authors,
            files,
        };
        check_contract(&statistics)?;
        Ok(statistics)
    }
}

/// Parses the compact `<commit>NUL<author time>NUL` scan of a whole history.
async fn scan_author_dates(output: &[u8], cancel: &CancellationToken) -> Result<Vec<DatedCommit>> {
    let tokens: Vec<&[u8]> = output.split(|byte| *byte == 0).collect();
    let mut commits = Vec::with_capacity(tokens.len() / 2);
    let mut index = 0;
    while index + 1 < tokens.len() {
        let oid = tokens[index];
        if !is_statistics_oid(oid) {
            return Err(Error::internal("Invalid statistics commit"));
        }
        let date = utc_day(js_number(&String::from_utf8_lossy(tokens[index + 1])))
            .ok_or_else(|| Error::internal("Invalid statistics commit date"))?;
        commits.push(DatedCommit { oid: lossy(oid), date });
        if commits.len() > METADATA_COMMIT_LIMIT {
            return Err(Error::unavailable(
                "Statistics metadata scan exceeds the 500,000-commit safety limit. This limit applies before date filtering.",
            ));
        }
        if index % 256 == 0 {
            tokio::task::yield_now().await;
        }
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        index += 2;
    }
    Ok(commits)
}

/// Refuses a result the contract's schema would reject, so that an inconsistent or oversized
/// answer is a backend failure and never reaches the renderer.
fn check_contract(statistics: &Statistics) -> Result<()> {
    let oid = |value: &str| is_statistics_oid(value.as_bytes());
    let text = |value: &str| utf16_len(value) <= 4096;
    let shape = statistics.head.as_deref().is_none_or(oid)
        && statistics.from.as_deref().is_none_or(is_day)
        && statistics.to.as_deref().is_none_or(is_day)
        && statistics.commits.len() <= 100_000
        && statistics
            .commits
            .iter()
            .all(|commit| oid(&commit.oid) && text(&commit.author) && is_day(&commit.date) && text(&commit.subject))
        && statistics.months.len() <= 12_000
        && statistics.months.iter().all(|month| is_month(&month.month))
        && statistics.authors.len() <= 100_000
        && statistics.authors.iter().all(|author| text(&author.author))
        && statistics.files.len() <= 20_000
        && statistics
            .files
            .iter()
            .all(|file| !file.path.is_empty() && text(&file.path) && file.commits.len() <= 100_000);
    if !shape {
        return Err(Error::internal("Statistics exceed the bounds of the contract."));
    }
    let total = statistics.commits.len();
    let references = statistics
        .files
        .iter()
        .all(|file| file.commits.iter().all(|index| (*index as usize) < total));
    let changes: usize = statistics.files.iter().map(|file| file.commits.len()).sum();
    let by_author: u64 = statistics.authors.iter().map(|author| u64::from(author.count)).sum();
    let by_month: u64 = statistics.months.iter().map(|month| u64::from(month.count)).sum();
    if !references || changes > 1_000_000 || by_author != total as u64 || by_month != total as u64 {
        return Err(Error::internal("Inconsistent statistics totals or file references"));
    }
    Ok(())
}
