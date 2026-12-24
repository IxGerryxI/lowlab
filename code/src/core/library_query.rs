//! Pure Library filter, date-range, scope, and Smart Collection query models.
//!
//! Kept strictly in `src/core/` with zero `egui` dependency so both SQLite
//! indexing (`library_index.rs`) and UI controls (`ui/library.rs`) share one
//! deterministic source of truth.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::loader;
use crate::core::sidecar::CullFlag;

pub const SMART_QUERY_SCHEMA_VERSION: u32 = 1;

const SECS_PER_DAY: i64 = 86_400;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileTypeFilter {
    #[default]
    Any,
    RawOnly,
    NonRawOnly,
}

impl FileTypeFilter {
    pub const ALL: [Self; 3] = [Self::Any, Self::RawOnly, Self::NonRawOnly];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Any => "Any",
            Self::RawOnly => "RAW",
            Self::NonRawOnly => "Non-RAW",
        }
    }

    pub fn matches(self, path: &Path) -> bool {
        match self {
            Self::Any => true,
            Self::RawOnly => loader::is_raw_path(path),
            Self::NonRawOnly => !loader::is_raw_path(path),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CullFlagFilter {
    #[default]
    Any,
    Unflagged,
    Green,
    Yellow,
    Red,
    GreenOrYellow,
}

impl CullFlagFilter {
    pub const ALL: [Self; 6] = [
        Self::Any,
        Self::Unflagged,
        Self::Green,
        Self::Yellow,
        Self::Red,
        Self::GreenOrYellow,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Any => "Any",
            Self::Unflagged => "Unflagged",
            Self::Green => "Green",
            Self::Yellow => "Yellow",
            Self::Red => "Red",
            Self::GreenOrYellow => "Green + Yellow",
        }
    }

    pub fn matches(self, flag: Option<CullFlag>) -> bool {
        match self {
            Self::Any => true,
            Self::Unflagged => flag == Some(CullFlag::None),
            Self::Green => flag == Some(CullFlag::Green),
            Self::Yellow => flag == Some(CullFlag::Yellow),
            Self::Red => flag == Some(CullFlag::Red),
            Self::GreenOrYellow => matches!(flag, Some(CullFlag::Green | CullFlag::Yellow)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditedFilter {
    #[default]
    Any,
    Edited,
    Unedited,
    MultipleEdits,
}

impl EditedFilter {
    pub const ALL: [Self; 4] = [
        Self::Any,
        Self::Edited,
        Self::Unedited,
        Self::MultipleEdits,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Any => "Any",
            Self::Edited => "Edited",
            Self::Unedited => "Unedited",
            Self::MultipleEdits => "Multiple Edits",
        }
    }

    pub fn matches(self, has_edits: Option<bool>, edit_count: Option<usize>) -> bool {
        match self {
            Self::Any => true,
            Self::Edited => has_edits == Some(true),
            Self::Unedited => has_edits == Some(false),
            Self::MultipleEdits => edit_count.is_some_and(|count| count > 1),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpsFilter {
    #[default]
    Any,
    Tagged,
    Untagged,
}

impl GpsFilter {
    pub const ALL: [Self; 3] = [Self::Any, Self::Tagged, Self::Untagged];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Any => "Any",
            Self::Tagged => "Tagged",
            Self::Untagged => "Untagged",
        }
    }

    pub fn matches(self, has_gps: Option<bool>) -> bool {
        match self {
            Self::Any => true,
            Self::Tagged => has_gps == Some(true),
            Self::Untagged => has_gps == Some(false),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TagMatchMode {
    #[default]
    All,
    Any,
}

impl TagMatchMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Any => "Any",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TagFilter {
    #[default]
    Any,
    Untagged,
    Tags {
        #[serde(default)]
        mode: TagMatchMode,
        #[serde(default)]
        tags: Vec<String>,
    },
}

impl TagFilter {
    pub fn is_any(&self) -> bool {
        match self {
            Self::Any => true,
            Self::Untagged => false,
            Self::Tags { tags, .. } => tags.is_empty(),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Any => "Any".to_string(),
            Self::Untagged => "Untagged".to_string(),
            Self::Tags { tags, .. } if tags.is_empty() => "Any".to_string(),
            Self::Tags { tags, .. } if tags.len() == 1 => tags[0].clone(),
            Self::Tags { mode, tags } => format!("{} tags ({})", tags.len(), mode.label()),
        }
    }

    pub fn matches(&self, image_tags: &[String]) -> bool {
        match self {
            Self::Any => true,
            Self::Untagged => image_tags.is_empty(),
            Self::Tags { tags, .. } if tags.is_empty() => true,
            Self::Tags {
                mode: TagMatchMode::All,
                tags,
            } => tags.iter().all(|wanted| {
                let wanted_lower = wanted.to_lowercase();
                image_tags.iter().any(|t| t.to_lowercase() == wanted_lower)
            }),
            Self::Tags {
                mode: TagMatchMode::Any,
                tags,
            } => tags.iter().any(|wanted| {
                let wanted_lower = wanted.to_lowercase();
                image_tags.iter().any(|t| t.to_lowercase() == wanted_lower)
            }),
        }
    }

    /// Returns normalized lowercase tag list when filtering by explicit tags.
    pub fn normalized_tags_lower(&self) -> Vec<String> {
        match self {
            Self::Tags { tags, .. } => {
                let mut seen = Vec::with_capacity(tags.len());
                for t in tags {
                    let lower = t.trim().to_lowercase();
                    if !lower.is_empty() && !seen.contains(&lower) {
                        seen.push(lower);
                    }
                }
                seen
            }
            Self::Any | Self::Untagged => Vec::new(),
        }
    }
}

/// One distinct tag with its photo count (used for toolbar filter & autocomplete).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagChoice {
    pub tag: String,
    pub tag_lower: String,
    pub count: usize,
}

/// Timeline navigation bucket derived from indexed local capture timestamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TimelineScope {
    Year(i32),
    Month { year: i32, month: u32 },
    Undated,
}

impl TimelineScope {
    pub fn label(self) -> String {
        match self {
            Self::Year(year) => year.to_string(),
            Self::Month { year, month } => format!("{} {year}", month_name(month)),
            Self::Undated => "Undated".to_string(),
        }
    }

    /// Inclusive `(min_secs, max_secs)` bounds in local-offset-adjusted Unix
    /// seconds for `Year` and `Month`; `None` for `Undated`.
    pub fn resolve_bounds(self) -> Option<(i64, i64)> {
        match self {
            Self::Year(year) => {
                let start = ymd_to_unix_secs(year, 1, 1)?;
                let end = ymd_to_unix_secs(year + 1, 1, 1)? - 1;
                Some((start, end))
            }
            Self::Month { year, month } => {
                let start = ymd_to_unix_secs(year, month, 1)?;
                let last_day = days_in_month(year, month);
                let end = ymd_to_unix_secs(year, month, last_day)?.saturating_add(SECS_PER_DAY - 1);
                Some((start, end))
            }
            Self::Undated => None,
        }
    }

    /// Converts a Year/Month bucket into an equivalent `DateRangeFilter::Custom`
    /// so saving a Timeline view as a Smart Collection preserves the date scope.
    pub fn to_date_range_filter(self) -> DateRangeFilter {
        match self {
            Self::Year(year) => DateRangeFilter::Custom {
                from: Some(format!("{year:04}-01-01")),
                to: Some(format!("{year:04}-12-31")),
            },
            Self::Month { year, month } => {
                let last_day = days_in_month(year, month).max(1);
                DateRangeFilter::Custom {
                    from: Some(format!("{year:04}-{month:02}-01")),
                    to: Some(format!("{year:04}-{month:02}-{last_day:02}")),
                }
            }
            Self::Undated => DateRangeFilter::Any,
        }
    }
}

pub const fn month_name(month: u32) -> &'static str {
    match month {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "Unknown",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineMonth {
    pub month: u32,
    pub count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineYear {
    pub year: i32,
    pub count: usize,
    pub months: Vec<TimelineMonth>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimelineSummary {
    pub years: Vec<TimelineYear>,
    pub undated_count: usize,
}

impl TimelineSummary {
    pub fn is_empty(&self) -> bool {
        self.years.is_empty() && self.undated_count == 0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DateRangeFilter {
    #[default]
    Any,
    LastDays {
        days: u32,
    },
    CurrentYear,
    /// Inclusive ISO dates (`YYYY-MM-DD`); either bound may be omitted.
    Custom {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
    },
}

impl DateRangeFilter {
    pub fn label(&self) -> String {
        match self {
            Self::Any => "Any".to_string(),
            Self::LastDays { days: 7 } => "Last 7 days".to_string(),
            Self::LastDays { days: 30 } => "Last 30 days".to_string(),
            Self::LastDays { days } => format!("Last {days} days"),
            Self::CurrentYear => "This year".to_string(),
            Self::Custom { .. } => "Custom…".to_string(),
        }
    }

    pub fn is_any(&self) -> bool {
        match self {
            Self::Any => true,
            Self::Custom { from, to } => {
                from.as_deref().is_none_or(|s| s.trim().is_empty())
                    && to.as_deref().is_none_or(|s| s.trim().is_empty())
            }
            Self::LastDays { .. } | Self::CurrentYear => false,
        }
    }

    /// Resolves inclusive `(min_secs, max_secs)` Unix timestamp bounds against
    /// `now_secs`. Invalid or empty custom date strings resolve to `None` so
    /// partial typing in the UI never errors.
    pub fn resolve_bounds(&self, now_secs: i64) -> (Option<i64>, Option<i64>) {
        match self {
            Self::Any => (None, None),
            Self::LastDays { days } => {
                let span = i64::from(*days).saturating_mul(SECS_PER_DAY);
                (Some(now_secs.saturating_sub(span)), None)
            }
            Self::CurrentYear => {
                let (year, _, _) = unix_secs_to_ymd(now_secs);
                let start = ymd_to_unix_secs(year, 1, 1);
                let end = ymd_to_unix_secs(year + 1, 1, 1).map(|s| s - 1);
                (start, end)
            }
            Self::Custom { from, to } => {
                let min_secs = from
                    .as_deref()
                    .and_then(parse_iso_date_ymd)
                    .and_then(|(y, m, d)| ymd_to_unix_secs(y, m, d));
                let max_secs = to
                    .as_deref()
                    .and_then(parse_iso_date_ymd)
                    .and_then(|(y, m, d)| ymd_to_unix_secs(y, m, d))
                    .map(|start| start.saturating_add(SECS_PER_DAY - 1));
                (min_secs, max_secs)
            }
        }
    }

    pub fn matches_timestamp(&self, sort_timestamp: Option<i64>, now_secs: i64) -> bool {
        let (min_secs, max_secs) = self.resolve_bounds(now_secs);
        if min_secs.is_none() && max_secs.is_none() {
            return true;
        }
        let Some(ts) = sort_timestamp else {
            return false;
        };
        if let Some(min) = min_secs {
            if ts < min {
                return false;
            }
        }
        if let Some(max) = max_secs {
            if ts > max {
                return false;
            }
        }
        true
    }
}

/// Complete set of active Library filters shared by the UI toolbar, the
/// SQLite index query engine, and persisted Smart Collections.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryFilter {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filename_query: String,
    #[serde(default)]
    pub file_type: FileTypeFilter,
    #[serde(default)]
    pub cull_flag: CullFlagFilter,
    #[serde(default)]
    pub edited: EditedFilter,
    #[serde(default)]
    pub gps: GpsFilter,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_rating: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_rating: Option<u8>,
    #[serde(default)]
    pub date_range: DateRangeFilter,
    #[serde(default)]
    pub tag_filter: TagFilter,
}

impl LibraryFilter {
    pub fn is_empty(&self) -> bool {
        self.filename_query.trim().is_empty()
            && self.file_type == FileTypeFilter::Any
            && self.cull_flag == CullFlagFilter::Any
            && self.edited == EditedFilter::Any
            && self.gps == GpsFilter::Any
            && self.camera.is_none()
            && self.lens.is_none()
            && self.minimum_rating.is_none()
            && self.maximum_rating.is_none()
            && self.date_range.is_any()
            && self.tag_filter.is_any()
    }

    pub fn normalized_filename_query(&self) -> Option<String> {
        let trimmed = self.filename_query.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_ascii_lowercase())
        }
    }
}

/// Versioned TOML payload stored in `settings.sqlite3` for each Smart Collection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmartCollectionQuery {
    #[serde(default = "default_smart_query_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub filter: LibraryFilter,
}

const fn default_smart_query_schema_version() -> u32 {
    SMART_QUERY_SCHEMA_VERSION
}

impl SmartCollectionQuery {
    pub fn new(filter: LibraryFilter) -> Self {
        Self {
            schema_version: SMART_QUERY_SCHEMA_VERSION,
            filter,
        }
    }

    pub fn to_toml(&self) -> Result<String, String> {
        toml::to_string(self).map_err(|error| format!("failed to serialize smart query: {error}"))
    }

    pub fn from_toml(raw: &str) -> Result<Self, String> {
        let parsed: Self = toml::from_str(raw)
            .map_err(|error| format!("failed to parse smart query: {error}"))?;
        if parsed.schema_version > SMART_QUERY_SCHEMA_VERSION {
            return Err(format!(
                "smart query schema version {} is newer than supported {}",
                parsed.schema_version, SMART_QUERY_SCHEMA_VERSION
            ));
        }
        Ok(parsed)
    }
}

/// Backing scope passed to `LibraryIndex::query_scope`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexScope {
    AllPhotos,
    Folder {
        path: PathBuf,
        include_subfolders: bool,
    },
    ExplicitFiles(Vec<PathBuf>),
    Timeline(TimelineScope),
}

/// Parses an ISO-8601 calendar date (`YYYY-MM-DD`).
pub fn parse_iso_date_ymd(raw: &str) -> Option<(i32, u32, u32)> {
    let trimmed = raw.trim();
    let mut parts = trimmed.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    if !(1900..=2999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if !(1..=max_day).contains(&day) {
        return None;
    }
    Some((year, month, day))
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's proleptic Gregorian civil-to-days conversion (UTC midnight).
pub fn ymd_to_unix_secs(year: i32, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    let y = i64::from(year) - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400; // [0, 399]
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * SECS_PER_DAY)
}

/// Howard Hinnant's days-to-civil conversion for UTC timestamps.
pub fn unix_secs_to_ymd(secs: i64) -> (i32, u32, u32) {
    let z = secs.div_euclid(SECS_PER_DAY) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_date_round_trip_matches_known_epochs() {
        assert_eq!(ymd_to_unix_secs(1970, 1, 1), Some(0));
        assert_eq!(unix_secs_to_ymd(0), (1970, 1, 1));
        assert_eq!(ymd_to_unix_secs(2024, 2, 29), Some(1_709_164_800));
        assert_eq!(unix_secs_to_ymd(1_709_164_800), (2024, 2, 29));
        assert_eq!(ymd_to_unix_secs(2025, 2, 29), None);
        assert_eq!(parse_iso_date_ymd("2026-12-21"), Some((2026, 12, 21)));
        assert_eq!(parse_iso_date_ymd("2026-02-30"), None);
        assert_eq!(parse_iso_date_ymd("not-a-date"), None);
    }

    #[test]
    fn date_range_filter_resolves_all_variants() {
        let now = ymd_to_unix_secs(2026, 12, 21).unwrap_or(0) + 3600;
        let last_7 = DateRangeFilter::LastDays { days: 7 };
        assert_eq!(last_7.resolve_bounds(now), (Some(now - 7 * SECS_PER_DAY), None));

        let this_year = DateRangeFilter::CurrentYear;
        assert_eq!(
            this_year.resolve_bounds(now),
            (
                ymd_to_unix_secs(2026, 1, 1),
                ymd_to_unix_secs(2027, 1, 1).map(|s| s - 1)
            )
        );

        let custom = DateRangeFilter::Custom {
            from: Some("2026-06-01".to_string()),
            to: Some("2026-06-30".to_string()),
        };
        let (min_s, max_s) = custom.resolve_bounds(now);
        assert_eq!(min_s, ymd_to_unix_secs(2026, 6, 1));
        assert_eq!(
            max_s,
            ymd_to_unix_secs(2026, 6, 30).map(|s| s + SECS_PER_DAY - 1)
        );
        assert!(custom.matches_timestamp(ymd_to_unix_secs(2026, 6, 15), now));
        assert!(!custom.matches_timestamp(ymd_to_unix_secs(2026, 7, 1), now));
        assert!(!custom.matches_timestamp(None, now));
    }

    #[test]
    fn smart_collection_query_toml_round_trip_and_version_guard() {
        let filter = LibraryFilter {
            filename_query: "DSC_".to_string(),
            file_type: FileTypeFilter::RawOnly,
            cull_flag: CullFlagFilter::Green,
            edited: EditedFilter::Edited,
            gps: GpsFilter::Tagged,
            camera: Some("Nikon Z 8".to_string()),
            lens: Some("NIKKOR Z 35mm f/1.8 S".to_string()),
            minimum_rating: Some(4),
            maximum_rating: Some(5),
            date_range: DateRangeFilter::Custom {
                from: Some("2026-01-01".to_string()),
                to: None,
            },
            tag_filter: TagFilter::Tags {
                mode: TagMatchMode::All,
                tags: vec!["Infrared".to_string(), "720nm".to_string()],
            },
        };
        let query = SmartCollectionQuery::new(filter.clone());
        let raw = query.to_toml().expect("serialize");
        let parsed = SmartCollectionQuery::from_toml(&raw).expect("parse");
        assert_eq!(parsed, query);
        assert!(!parsed.filter.is_empty());

        // Older Smart Collection TOMLs without `tag_filter` or `maximum_rating` still parse cleanly.
        let legacy = "schema_version = 1\n[filter]\nminimum_rating = 4\n";
        let legacy_parsed = SmartCollectionQuery::from_toml(legacy).expect("legacy parse");
        assert_eq!(legacy_parsed.filter.minimum_rating, Some(4));
        assert_eq!(legacy_parsed.filter.maximum_rating, None);
        assert!(legacy_parsed.filter.tag_filter.is_any());

        let future = "schema_version = 99\n";
        assert!(SmartCollectionQuery::from_toml(future).is_err());
    }

    #[test]
    fn tag_filter_matches_all_any_and_untagged_case_insensitively() {
        let photo_tags = vec!["Infrared".to_string(), "720nm".to_string()];
        assert!(TagFilter::Any.matches(&photo_tags));
        assert!(TagFilter::Any.matches(&[]));
        assert!(TagFilter::Untagged.matches(&[]));
        assert!(!TagFilter::Untagged.matches(&photo_tags));

        let all_match = TagFilter::Tags {
            mode: TagMatchMode::All,
            tags: vec!["infrared".to_string(), "720NM".to_string()],
        };
        assert!(all_match.matches(&photo_tags));

        let all_miss = TagFilter::Tags {
            mode: TagMatchMode::All,
            tags: vec!["infrared".to_string(), "portrait".to_string()],
        };
        assert!(!all_miss.matches(&photo_tags));

        let any_match = TagFilter::Tags {
            mode: TagMatchMode::Any,
            tags: vec!["portrait".to_string(), "720nm".to_string()],
        };
        assert!(any_match.matches(&photo_tags));
        assert!(!any_match.matches(&[]));
    }

    #[test]
    fn timeline_scope_resolves_bounds_including_leap_years() {
        let feb_leap = TimelineScope::Month {
            year: 2024,
            month: 2,
        };
        assert_eq!(
            feb_leap.resolve_bounds(),
            Some((
                ymd_to_unix_secs(2024, 2, 1).unwrap(),
                ymd_to_unix_secs(2024, 2, 29).unwrap() + SECS_PER_DAY - 1,
            ))
        );
        assert_eq!(
            feb_leap.to_date_range_filter(),
            DateRangeFilter::Custom {
                from: Some("2024-02-01".to_string()),
                to: Some("2024-02-29".to_string()),
            }
        );
        assert_eq!(TimelineScope::Undated.resolve_bounds(), None);
        assert_eq!(TimelineScope::Month { year: 2026, month: 12 }.label(), "December 2026");
    }

    #[test]
    fn edited_filter_multiple_edits_matches_and_round_trips_in_smart_query() {
        assert!(!EditedFilter::MultipleEdits.matches(Some(true), Some(1)));
        assert!(!EditedFilter::MultipleEdits.matches(Some(false), None));
        assert!(EditedFilter::MultipleEdits.matches(Some(false), Some(2)));
        assert!(EditedFilter::MultipleEdits.matches(Some(true), Some(3)));
        assert!(EditedFilter::Edited.matches(Some(true), Some(1)));
        assert!(EditedFilter::Unedited.matches(Some(false), Some(2)));

        let query = SmartCollectionQuery::new(LibraryFilter {
            edited: EditedFilter::MultipleEdits,
            ..LibraryFilter::default()
        });
        let raw = query.to_toml().expect("serialize");
        let parsed = SmartCollectionQuery::from_toml(&raw).expect("parse");
        assert_eq!(parsed.filter.edited, EditedFilter::MultipleEdits);
    }
}
