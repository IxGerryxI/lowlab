//! Moving images and their paired `.lowlab` sidecars to the OS trash.
//!
//! Pure filesystem helpers (no `egui` dependency) intended to run exclusively
//! on background worker threads.

use std::path::Path;

use crate::core::sidecar;

/// Moves a single path to the OS trash.
pub fn trash_path(path: &Path) -> Result<(), String> {
    trash::delete(path).map_err(|error| error.to_string())
}

/// Deletes an image and, if present, its paired `.lowlab` sidecar using
/// `delete_file`. If deleting the image fails, the sidecar is left untouched.
pub fn delete_image_with_sidecar<F>(path: &Path, mut delete_file: F) -> Result<(), String>
where
    F: FnMut(&Path) -> Result<(), String>,
{
    delete_file(path)?;
    let sidecar = sidecar::sidecar_path(path);
    if std::fs::symlink_metadata(&sidecar).is_ok() {
        delete_file(&sidecar)?;
    }
    Ok(())
}

/// Moves an image and its paired `.lowlab` sidecar (if present) to the OS
/// trash.
pub fn trash_image_with_sidecar(path: &Path) -> Result<(), String> {
    delete_image_with_sidecar(path, trash_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn delete_image_with_sidecar_deletes_paired_sidecar_when_present() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let folder = std::env::temp_dir().join(format!("lowlab-trash-sidecar-del-{suffix}"));
        if let Err(error) = std::fs::create_dir_all(&folder) {
            panic!("test setup failed: {error}");
        }
        let with_sidecar = folder.join("shot_a.nef");
        let sidecar_file = sidecar::sidecar_path(&with_sidecar);
        let without_sidecar = folder.join("shot_b.nef");
        std::fs::write(&with_sidecar, b"raw").unwrap_or_else(|e| panic!("write failed: {e}"));
        std::fs::write(&sidecar_file, b"schema_version = 1\n")
            .unwrap_or_else(|e| panic!("write failed: {e}"));
        std::fs::write(&without_sidecar, b"raw").unwrap_or_else(|e| panic!("write failed: {e}"));

        let mut deleted = Vec::new();
        assert_eq!(
            delete_image_with_sidecar(&with_sidecar, |path| {
                deleted.push(path.to_path_buf());
                Ok(())
            }),
            Ok(())
        );
        assert_eq!(deleted, vec![with_sidecar.clone(), sidecar_file.clone()]);

        deleted.clear();
        assert_eq!(
            delete_image_with_sidecar(&without_sidecar, |path| {
                deleted.push(path.to_path_buf());
                Ok(())
            }),
            Ok(())
        );
        assert_eq!(deleted, vec![without_sidecar]);

        // If deleting the image fails, the sidecar must not be touched.
        deleted.clear();
        let failed = delete_image_with_sidecar(&with_sidecar, |path| {
            deleted.push(path.to_path_buf());
            Err("permission denied".to_string())
        });
        assert!(failed.is_err());
        assert_eq!(deleted, vec![with_sidecar]);

        if let Err(error) = std::fs::remove_dir_all(&folder) {
            panic!("test cleanup failed: {error}");
        }
    }
}
