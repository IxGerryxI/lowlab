//! User-curated flat static Collections stored in `settings.sqlite3` (ADR-0003).
//!
//! Collections are lightweight cross-folder path lists that act as a Library
//! Source — never an image metadata/EXIF/edit catalog.

use std::path::PathBuf;

pub const MAX_COLLECTION_NAME_LEN: usize = 80;

/// One persisted Collection and its ordered member paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectionRecord {
    pub id: i64,
    pub name: String,
    pub paths: Vec<PathBuf>,
}

/// Validates and normalizes a Collection name (trimmed, non-empty, length-capped,
/// and case-insensitively unique against `existing`).
pub fn validate_collection_name(
    raw: &str,
    existing: &[CollectionRecord],
    ignore_id: Option<i64>,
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
    let duplicate = existing.iter().any(|col| {
        ignore_id != Some(col.id) && col.name.eq_ignore_ascii_case(trimmed)
    });
    if duplicate {
        return Err(format!("Collection \"{trimmed}\" already exists"));
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_trim_empty_length_and_case_insensitive_uniqueness() {
        let existing = vec![CollectionRecord {
            id: 1,
            name: "Portfolio".to_string(),
            paths: Vec::new(),
        }];
        assert_eq!(
            validate_collection_name("  Print 2026  ", &existing, None),
            Ok("Print 2026".to_string())
        );
        assert!(validate_collection_name("   ", &existing, None).is_err());
        assert!(validate_collection_name("portfolio", &existing, None).is_err());
        assert_eq!(
            validate_collection_name("PORTFOLIO", &existing, Some(1)),
            Ok("PORTFOLIO".to_string())
        );
        let too_long = "a".repeat(MAX_COLLECTION_NAME_LEN + 1);
        assert!(validate_collection_name(&too_long, &existing, None).is_err());
    }
}
