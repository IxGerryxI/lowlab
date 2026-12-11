//! Pure import-history windowing and session-gap selection rules.
//!
//! Business logic stays independent of SQLite, the filesystem, and egui so all
//! boundary conditions (24-hour retention window, 11-hour consecutive session
//! gap, deduplication, and expiry timestamps) are deterministically unit-tested.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum age of imports eligible for "Recently Imported" (24 hours).
pub const RECENT_WINDOW_SECS: i64 = 24 * 60 * 60;

/// Minimum gap between consecutive import batches that starts a new session
/// (11 hours). Batches older than a gap of `>= SESSION_GAP_SECS` are excluded.
pub const SESSION_GAP_SECS: i64 = 11 * 60 * 60;

/// One persisted import-history record for a single imported destination file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportHistoryEntry {
    pub batch_id: String,
    pub path: PathBuf,
    /// UTC Unix timestamp (seconds) shared by all files in the batch.
    pub imported_at: i64,
}

/// Resolved "Recently Imported" file list plus the earliest timestamp at which
/// the visible set can age out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecentImportsSelection {
    /// Deduplicated destination paths in the active recent session, newest
    /// batch first and deterministically sorted within each batch.
    pub files: Vec<PathBuf>,
    /// Earliest Unix timestamp at which the oldest included batch crosses the
    /// 24-hour boundary (`oldest_included_imported_at + RECENT_WINDOW_SECS + 1`).
    pub next_expiry_at: Option<i64>,
}

/// Current wall-clock UTC Unix timestamp in seconds.
pub fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

/// Drops entries strictly older than `RECENT_WINDOW_SECS` relative to `now_secs`.
pub fn prune_entries_in_memory(entries: &mut Vec<ImportHistoryEntry>, now_secs: i64) {
    let cutoff = now_secs.saturating_sub(RECENT_WINDOW_SECS);
    entries.retain(|entry| entry.imported_at >= cutoff);
}

struct BatchGroup {
    batch_id: String,
    imported_at: i64,
    paths: Vec<PathBuf>,
}

/// Selects the active "Recently Imported" files from `entries` at `now_secs`:
/// - Only imports within the last 24 hours (`imported_at >= now_secs - 24h`)
///   are eligible.
/// - Walking backwards from the most recent batch, any gap of `>= 11 hours`
///   between consecutive batches cuts off all older batches.
/// - Paths within each batch are sorted deterministically by lowercase file
///   name (then full path), and duplicates across batches keep the newest
///   occurrence.
pub fn select_recent_imports(
    entries: &[ImportHistoryEntry],
    now_secs: i64,
) -> RecentImportsSelection {
    let cutoff = now_secs.saturating_sub(RECENT_WINDOW_SECS);
    let mut grouped: HashMap<&str, BatchGroup> = HashMap::new();
    for entry in entries {
        if entry.imported_at < cutoff {
            continue;
        }
        let batch = grouped
            .entry(entry.batch_id.as_str())
            .or_insert_with(|| BatchGroup {
                batch_id: entry.batch_id.clone(),
                imported_at: entry.imported_at,
                paths: Vec::new(),
            });
        batch.imported_at = batch.imported_at.max(entry.imported_at);
        batch.paths.push(entry.path.clone());
    }

    if grouped.is_empty() {
        return RecentImportsSelection::default();
    }

    let mut batches: Vec<BatchGroup> = grouped.into_values().collect();
    batches.sort_by(|left, right| {
        right
            .imported_at
            .cmp(&left.imported_at)
            .then_with(|| right.batch_id.cmp(&left.batch_id))
    });

    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let mut prev_imported_at: Option<i64> = None;

    for mut batch in batches {
        if let Some(previous) = prev_imported_at {
            if previous.saturating_sub(batch.imported_at) >= SESSION_GAP_SECS {
                break;
            }
        }
        prev_imported_at = Some(batch.imported_at);
        batch.paths.sort_by(|left, right| compare_paths(left, right));
        for path in batch.paths {
            if seen.insert(path.clone()) {
                files.push(path);
            }
        }
    }

    let next_expiry_at = prev_imported_at.map(|oldest| {
        oldest
            .saturating_add(RECENT_WINDOW_SECS)
            .saturating_add(1)
    });

    RecentImportsSelection {
        files,
        next_expiry_at,
    }
}

fn compare_paths(left: &Path, right: &Path) -> std::cmp::Ordering {
    let left_name = left
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let right_name = right
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    left_name.cmp(&right_name).then_with(|| left.cmp(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600;

    fn entry(batch: &str, path: &str, imported_at: i64) -> ImportHistoryEntry {
        ImportHistoryEntry {
            batch_id: batch.to_string(),
            path: PathBuf::from(path),
            imported_at,
        }
    }

    #[test]
    fn empty_and_expired_entries_yield_empty_selection() {
        let now = 1_000_000;
        assert_eq!(
            select_recent_imports(&[], now),
            RecentImportsSelection::default()
        );

        let expired = vec![entry("b1", "/photos/a.nef", now - RECENT_WINDOW_SECS - 1)];
        assert_eq!(
            select_recent_imports(&expired, now),
            RecentImportsSelection::default()
        );
    }

    #[test]
    fn exact_24_hour_boundary_is_included_and_one_second_past_is_excluded() {
        let now = 1_000_000;
        let imported_at = now - RECENT_WINDOW_SECS;
        let entries = vec![entry("b1", "/photos/a.nef", imported_at)];

        let at_boundary = select_recent_imports(&entries, now);
        assert_eq!(at_boundary.files, vec![PathBuf::from("/photos/a.nef")]);
        assert_eq!(at_boundary.next_expiry_at, Some(now + 1));

        let past_boundary = select_recent_imports(&entries, now + 1);
        assert!(past_boundary.files.is_empty());
        assert_eq!(past_boundary.next_expiry_at, None);
    }

    #[test]
    fn session_gap_merges_under_11h_and_cuts_off_at_or_above_11h() {
        let now = 1_000_000;
        let newest = now - HOUR;

        // 10h 59m 59s apart -> both included.
        let within_gap = vec![
            entry("old", "/photos/old.nef", newest - (SESSION_GAP_SECS - 1)),
            entry("new", "/photos/new.nef", newest),
        ];
        let selection = select_recent_imports(&within_gap, now);
        assert_eq!(
            selection.files,
            vec![
                PathBuf::from("/photos/new.nef"),
                PathBuf::from("/photos/old.nef"),
            ]
        );
        assert_eq!(
            selection.next_expiry_at,
            Some(newest - (SESSION_GAP_SECS - 1) + RECENT_WINDOW_SECS + 1)
        );

        // Exactly 11h apart -> only newest included.
        let exact_gap = vec![
            entry("old", "/photos/old.nef", newest - SESSION_GAP_SECS),
            entry("new", "/photos/new.nef", newest),
        ];
        let selection = select_recent_imports(&exact_gap, now);
        assert_eq!(selection.files, vec![PathBuf::from("/photos/new.nef")]);
        assert_eq!(
            selection.next_expiry_at,
            Some(newest + RECENT_WINDOW_SECS + 1)
        );

        // 14h apart -> only newest included.
        let wide_gap = vec![
            entry("old", "/photos/old.nef", newest - 14 * HOUR),
            entry("new", "/photos/new.nef", newest),
        ];
        let selection = select_recent_imports(&wide_gap, now);
        assert_eq!(selection.files, vec![PathBuf::from("/photos/new.nef")]);
    }

    #[test]
    fn three_batches_follow_consecutive_session_gap_rule() {
        let now = 1_000_000;

        // 0h, -6h, -12h -> consecutive gaps are 6h and 6h (< 11h), all included.
        let chained = vec![
            entry("b3", "/photos/c.nef", now - 12 * HOUR),
            entry("b2", "/photos/b.nef", now - 6 * HOUR),
            entry("b1", "/photos/a.nef", now),
        ];
        let selection = select_recent_imports(&chained, now);
        assert_eq!(
            selection.files,
            vec![
                PathBuf::from("/photos/a.nef"),
                PathBuf::from("/photos/b.nef"),
                PathBuf::from("/photos/c.nef"),
            ]
        );

        // 0h, -2h, -14h -> gap b1..b2 is 2h (< 11h), gap b2..b3 is 12h (>= 11h) -> b3 excluded.
        let split = vec![
            entry("b3", "/photos/c.nef", now - 14 * HOUR),
            entry("b2", "/photos/b.nef", now - 2 * HOUR),
            entry("b1", "/photos/a.nef", now),
        ];
        let selection = select_recent_imports(&split, now);
        assert_eq!(
            selection.files,
            vec![
                PathBuf::from("/photos/a.nef"),
                PathBuf::from("/photos/b.nef"),
            ]
        );
    }

    #[test]
    fn sorts_within_batch_and_deduplicates_keeping_newest_batch_order() {
        let now = 1_000_000;
        let entries = vec![
            entry("older", "/photos/b.nef", now - 2 * HOUR),
            entry("older", "/photos/shared.nef", now - 2 * HOUR),
            entry("newer", "/photos/Zeta.nef", now - HOUR),
            entry("newer", "/photos/alpha.nef", now - HOUR),
            entry("newer", "/photos/shared.nef", now - HOUR),
        ];

        let selection = select_recent_imports(&entries, now);
        assert_eq!(
            selection.files,
            vec![
                PathBuf::from("/photos/alpha.nef"),
                PathBuf::from("/photos/shared.nef"),
                PathBuf::from("/photos/Zeta.nef"),
                PathBuf::from("/photos/b.nef"),
            ]
        );
    }

    #[test]
    fn expiry_steps_down_from_oldest_batch_to_newest() {
        let t_old = 100_000;
        let t_new = t_old + 4 * HOUR;
        let entries = vec![
            entry("old", "/photos/old.nef", t_old),
            entry("new", "/photos/new.nef", t_new),
        ];

        let first = select_recent_imports(&entries, t_new + HOUR);
        assert_eq!(first.files.len(), 2);
        let expiry1 = first.next_expiry_at.unwrap();
        assert_eq!(expiry1, t_old + RECENT_WINDOW_SECS + 1);

        // At expiry1, the old batch drops out and the new batch remains.
        let second = select_recent_imports(&entries, expiry1);
        assert_eq!(second.files, vec![PathBuf::from("/photos/new.nef")]);
        let expiry2 = second.next_expiry_at.unwrap();
        assert_eq!(expiry2, t_new + RECENT_WINDOW_SECS + 1);

        // At expiry2, nothing remains.
        let third = select_recent_imports(&entries, expiry2);
        assert!(third.files.is_empty());
        assert_eq!(third.next_expiry_at, None);
    }

    #[test]
    fn prune_entries_in_memory_removes_only_expired_rows() {
        let now = 1_000_000;
        let mut entries = vec![
            entry("expired", "/photos/old.nef", now - RECENT_WINDOW_SECS - 1),
            entry("exact", "/photos/exact.nef", now - RECENT_WINDOW_SECS),
            entry("fresh", "/photos/fresh.nef", now - HOUR),
        ];
        prune_entries_in_memory(&mut entries, now);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|item| item.batch_id != "expired"));
    }
}
