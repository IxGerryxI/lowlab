//! User-curated flat static Collections and dynamic Smart Collections stored
//! in `settings.sqlite3` (ADR-0003, ADR-0004).
//!
//! Static Collections are explicit cross-folder path lists; Smart Collections
//! persist versioned `SmartCollectionQuery` predicates evaluated live against
//! the disposable Library Index (`index.sqlite3`).

use std::collections::HashMap;
use std::path::PathBuf;

use crate::core::fingerprint::ContentFingerprint;
use crate::core::library_query::SmartCollectionQuery;

pub const MAX_COLLECTION_NAME_LEN: usize = 80;

/// One persisted static Collection and its ordered member paths (plus optional
/// partial content fingerprints used for external-move auto-healing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectionRecord {
    pub id: i64,
    pub name: String,
    pub paths: Vec<PathBuf>,
    pub fingerprints: HashMap<PathBuf, ContentFingerprint>,
}

/// One collection member path relocated after an external move/rename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectionRelocation {
    pub collection_id: i64,
    pub old_path: PathBuf,
    pub new_path: PathBuf,
    pub fingerprint: ContentFingerprint,
}

/// One persisted dynamic Smart Collection and its saved filter query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmartCollectionRecord {
    pub id: i64,
    pub name: String,
    pub query: SmartCollectionQuery,
}

/// Validates and normalizes a static Collection name against static Collections
/// (legacy helper preserved for callers with only static records).
pub fn validate_collection_name(
    raw: &str,
    existing: &[CollectionRecord],
    ignore_id: Option<i64>,
) -> Result<String, String> {
    validate_collection_or_smart_name(raw, existing, &[], ignore_id, None)
}

/// Validates and normalizes a Collection or Smart Collection name (trimmed,
/// non-empty, length-capped, and case-insensitively unique across both static
/// and Smart Collections in the sidebar's `Collections` section).
pub fn validate_collection_or_smart_name(
    raw: &str,
    existing_static: &[CollectionRecord],
    existing_smart: &[SmartCollectionRecord],
    ignore_static_id: Option<i64>,
    ignore_smart_id: Option<i64>,
) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Collection name cannot be empty".to_string());
    }
    if trimmed.chars().count() > MAX_COLLECTION_NAME_LEN {
        return Err(format!(
            "Collection name must be at most {MAX_COLLECTION_NAME_LEN} characters"
        ));
    }
    let dup_static = existing_static.iter().any(|col| {
        ignore_static_id != Some(col.id) && col.name.eq_ignore_ascii_case(trimmed)
    });
    let dup_smart = existing_smart.iter().any(|col| {
        ignore_smart_id != Some(col.id) && col.name.eq_ignore_ascii_case(trimmed)
    });
    if dup_static || dup_smart {
        return Err(format!("Collection \"{trimmed}\" already exists"));
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::library_query::LibraryFilter;

    #[test]
    fn validates_trim_empty_length_and_case_insensitive_uniqueness() {
        let existing = vec![CollectionRecord {
            id: 1,
            name: "Portfolio".to_string(),
            paths: Vec::new(),
            fingerprints: HashMap::new(),
        }];
        let smart = vec![SmartCollectionRecord {
            id: 2,
            name: "Five Stars".to_string(),
            query: SmartCollectionQuery::new(LibraryFilter::default()),
        }];
        assert_eq!(
            validate_collection_or_smart_name("  Print 2026  ", &existing, &smart, None, None),
            Ok("Print 2026".to_string())
        );
        assert!(
            validate_collection_or_smart_name("   ", &existing, &smart, None, None).is_err()
        );
        assert!(
            validate_collection_or_smart_name("portfolio", &existing, &smart, None, None).is_err()
        );
        assert!(
            validate_collection_or_smart_name("five stars", &existing, &smart, None, None)
                .is_err()
        );
        assert_eq!(
            validate_collection_or_smart_name("PORTFOLIO", &existing, &smart, Some(1), None),
            Ok("PORTFOLIO".to_string())
        );
        assert_eq!(
            validate_collection_or_smart_name("FIVE STARS", &existing, &smart, None, Some(2)),
            Ok("FIVE STARS".to_string())
        );
        let too_long = "a".repeat(MAX_COLLECTION_NAME_LEN + 1);
        assert!(
            validate_collection_or_smart_name(&too_long, &existing, &smart, None, None).is_err()
        );
    }
}
