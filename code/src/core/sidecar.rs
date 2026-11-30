//! Versioned per-image edit data. Sidecars store parameters only, never
//! decoded pixels, previews, or materialized masks.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const CURRENT_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdjustmentState {
    pub exposure_ev: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VirtualEdit {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub adjustments: AdjustmentState,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CullFlag {
    #[default]
    None,
    Red,
    Yellow,
    Green,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SidecarMetadata {
    /// `None` means use an embedded rating when available; `Some(0)` means
    /// explicitly unrated; `Some(1..=5)` is the user's rating.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating_override: Option<u8>,
    #[serde(default, skip_serializing_if = "is_default_cull")]
    pub cull_flag: CullFlag,
}

fn is_default_cull(flag: &CullFlag) -> bool {
    *flag == CullFlag::None
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageSidecar {
    // Deliberately not serde-defaulted: a missing schema version is invalid.
    pub schema_version: u32,
    #[serde(default)]
    pub metadata: SidecarMetadata,
    pub active_edit_id: Uuid,
    pub edits: Vec<VirtualEdit>,
}

// The virtual-copy edit controls were removed from the UI, but the edit
// model below is retained (and covered by tests) for the upcoming edit UI.
#[allow(dead_code)]
impl ImageSidecar {
    pub fn new() -> Self {
        let edit = VirtualEdit {
            id: Uuid::new_v4(),
            name: "Default".to_string(),
            adjustments: AdjustmentState::default(),
        };
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            metadata: SidecarMetadata::default(),
            active_edit_id: edit.id,
            edits: vec![edit],
        }
    }

    pub fn active_edit(&self) -> Option<&VirtualEdit> {
        self.edits
            .iter()
            .find(|edit| edit.id == self.active_edit_id)
    }

    pub fn select_edit(&mut self, id: Uuid) -> Result<(), SidecarError> {
        if !self.edits.iter().any(|edit| edit.id == id) {
            return Err(SidecarError::Invalid("edit ID does not exist".to_string()));
        }
        self.active_edit_id = id;
        Ok(())
    }

    pub fn create_edit(&mut self, name: impl Into<String>) -> Result<Uuid, SidecarError> {
        let name = valid_name(name.into())?;
        let edit = VirtualEdit {
            id: Uuid::new_v4(),
            name,
            adjustments: AdjustmentState::default(),
        };
        let id = edit.id;
        self.edits.push(edit);
        self.active_edit_id = id;
        Ok(id)
    }

    pub fn duplicate_active(&mut self) -> Result<Uuid, SidecarError> {
        let mut duplicate = self
            .active_edit()
            .cloned()
            .ok_or_else(|| SidecarError::Invalid("active edit is missing".to_string()))?;
        duplicate.id = Uuid::new_v4();
        duplicate.name = valid_name(format!("{} copy", duplicate.name))?;
        let id = duplicate.id;
        self.edits.push(duplicate);
        self.active_edit_id = id;
        Ok(id)
    }

    pub fn rename_edit(&mut self, id: Uuid, name: impl Into<String>) -> Result<(), SidecarError> {
        let name = valid_name(name.into())?;
        let edit = self
            .edits
            .iter_mut()
            .find(|edit| edit.id == id)
            .ok_or_else(|| SidecarError::Invalid("edit ID does not exist".to_string()))?;
        edit.name = name;
        Ok(())
    }

    pub fn delete_edit(&mut self, id: Uuid) -> Result<(), SidecarError> {
        if self.edits.len() <= 1 {
            return Err(SidecarError::Invalid(
                "the last edit cannot be deleted".to_string(),
            ));
        }
        let index = self
            .edits
            .iter()
            .position(|edit| edit.id == id)
            .ok_or_else(|| SidecarError::Invalid("edit ID does not exist".to_string()))?;
        self.edits.remove(index);
        if self.active_edit_id == id {
            self.active_edit_id = self.edits[0].id;
        }
        Ok(())
    }

    pub fn set_cull_flag(&mut self, flag: CullFlag) {
        self.metadata.cull_flag = flag;
    }

    pub fn set_rating_override(&mut self, rating: Option<u8>) -> Result<(), SidecarError> {
        if rating.is_some_and(|rating| rating > 5) {
            return Err(SidecarError::Invalid(
                "rating must be between 0 and 5".to_string(),
            ));
        }
        self.metadata.rating_override = rating;
        Ok(())
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        if self.schema_version != CURRENT_SCHEMA_VERSION {
            return Err(SidecarError::UnsupportedVersion(self.schema_version));
        }
        if self.edits.is_empty() {
            return Err(SidecarError::Invalid(
                "sidecar must contain an edit".to_string(),
            ));
        }
        if self
            .metadata
            .rating_override
            .is_some_and(|rating| rating > 5)
        {
            return Err(SidecarError::Invalid(
                "rating must be between 0 and 5".to_string(),
            ));
        }
        let mut ids = std::collections::HashSet::with_capacity(self.edits.len());
        for edit in &self.edits {
            if !ids.insert(edit.id) {
                return Err(SidecarError::Invalid("duplicate edit ID".to_string()));
            }
            valid_name(edit.name.clone())?;
            if !edit.adjustments.exposure_ev.is_finite() {
                return Err(SidecarError::Invalid(
                    "exposure adjustment must be finite".to_string(),
                ));
            }
        }
        if !ids.contains(&self.active_edit_id) {
            return Err(SidecarError::Invalid(
                "active edit ID is not in the edit collection".to_string(),
            ));
        }
        Ok(())
    }
}

impl Default for ImageSidecar {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SidecarError {
    Io(String),
    Parse(String),
    Invalid(String),
    UnsupportedVersion(u32),
}

impl std::fmt::Display for SidecarError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) | Self::Parse(error) | Self::Invalid(error) => {
                write!(formatter, "{error}")
            }
            Self::UnsupportedVersion(version) => {
                write!(formatter, "sidecar schema {version} is not supported")
            }
        }
    }
}

impl std::error::Error for SidecarError {}

pub fn sidecar_path(image_path: &Path) -> PathBuf {
    let mut path = image_path.as_os_str().to_os_string();
    path.push(".lowlab");
    PathBuf::from(path)
}

/// Returns a default in-memory sidecar when no sidecar exists. It does not
/// create a file until an actual change is saved.
pub fn read_for_image(image_path: &Path) -> Result<(ImageSidecar, bool), SidecarError> {
    read_sidecar(&sidecar_path(image_path))
}

pub fn read_sidecar(path: &Path) -> Result<(ImageSidecar, bool), SidecarError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((ImageSidecar::new(), false));
        }
        Err(error) => return Err(SidecarError::Io(error.to_string())),
    };
    let document: toml::Value =
        toml::from_str(&text).map_err(|error| SidecarError::Parse(error.to_string()))?;
    let version = document
        .get("schema_version")
        .and_then(toml::Value::as_integer)
        .and_then(|version| u32::try_from(version).ok())
        .ok_or_else(|| SidecarError::Invalid("schema_version is missing or invalid".to_string()))?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(SidecarError::UnsupportedVersion(version));
    }
    let mut sidecar: ImageSidecar =
        toml::from_str(&text).map_err(|error| SidecarError::Parse(error.to_string()))?;
    if version < CURRENT_SCHEMA_VERSION {
        migrate(&mut sidecar)?;
    }
    sidecar.validate()?;
    Ok((sidecar, true))
}

pub fn write_sidecar(path: &Path, sidecar: &ImageSidecar) -> Result<(), SidecarError> {
    sidecar.validate()?;
    let content =
        toml::to_string_pretty(sidecar).map_err(|error| SidecarError::Parse(error.to_string()))?;
    let parent = path
        .parent()
        .ok_or_else(|| SidecarError::Invalid("sidecar path has no parent".to_string()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| SidecarError::Invalid("sidecar path has no name".to_string()))?;
    let mut temporary_name = file_name.to_os_string();
    temporary_name.push(format!(".tmp.{}.{}", std::process::id(), Uuid::new_v4()));
    let temporary = parent.join(temporary_name);
    let result = write_temporary(&temporary, path, content.as_bytes());
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn write_temporary(
    temporary: &Path,
    destination: &Path,
    content: &[u8],
) -> Result<(), SidecarError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)
        .map_err(|error| SidecarError::Io(error.to_string()))?;
    file.write_all(content)
        .and_then(|_| file.sync_all())
        .map_err(|error| SidecarError::Io(error.to_string()))?;
    drop(file);
    fs::rename(temporary, destination).map_err(|error| SidecarError::Io(error.to_string()))?;
    if let Some(parent) = destination.parent() {
        if let Ok(directory) = File::open(parent) {
            let _ = directory.sync_all();
        }
    }
    Ok(())
}

fn migrate(sidecar: &mut ImageSidecar) -> Result<(), SidecarError> {
    // No previous schema has shipped. Keep explicit rejection instead of
    // guessing at fields from an unknown older format.
    Err(SidecarError::UnsupportedVersion(sidecar.schema_version))
}

fn valid_name(name: String) -> Result<String, SidecarError> {
    let name = name.trim().to_string();
    if name.is_empty() || name.chars().count() > 128 {
        return Err(SidecarError::Invalid(
            "edit name must contain 1 to 128 characters".to_string(),
        ));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("lowlab-sidecar-{suffix}"));
        fs::create_dir_all(&directory).unwrap_or_else(|error| panic!("test setup failed: {error}"));
        directory
    }

    #[test]
    fn sidecar_path_appends_without_replacing_image_extension() {
        assert_eq!(
            sidecar_path(Path::new("frame.NEF")),
            PathBuf::from("frame.NEF.lowlab")
        );
        assert_eq!(
            sidecar_path(Path::new("frame.JPG")),
            PathBuf::from("frame.JPG.lowlab")
        );
    }

    #[test]
    fn round_trips_rating_and_stable_multiple_edits() {
        let directory = temp_dir();
        let path = directory.join("image.NEF.lowlab");
        let mut sidecar = ImageSidecar::new();
        let first = sidecar.active_edit_id;
        sidecar.edits[0].adjustments.exposure_ev = 1.25;
        sidecar.set_rating_override(Some(4)).unwrap();
        let second = sidecar.duplicate_active().unwrap();
        assert_ne!(first, second);
        sidecar.rename_edit(second, "Web version").unwrap();
        sidecar.select_edit(first).unwrap();
        write_sidecar(&path, &sidecar).unwrap();

        let (loaded, exists) = read_sidecar(&path).unwrap();
        assert!(exists);
        assert_eq!(loaded, sidecar);
        assert_eq!(loaded.active_edit_id, first);
        assert_eq!(loaded.edits.len(), 2);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn rejects_malformed_and_newer_sidecars_without_replacing_them() {
        let directory = temp_dir();
        let path = directory.join("image.JPG.lowlab");
        fs::write(&path, "schema_version = 999\n").unwrap();
        assert!(matches!(
            read_sidecar(&path),
            Err(SidecarError::UnsupportedVersion(999))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "schema_version = 999\n");
        fs::write(&path, "not = [ valid").unwrap();
        assert!(matches!(read_sidecar(&path), Err(SidecarError::Parse(_))));
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn supports_edit_lifecycle_and_protects_last_edit() {
        let mut sidecar = ImageSidecar::new();
        let first = sidecar.active_edit_id;
        assert!(sidecar.delete_edit(first).is_err());
        let second = sidecar.create_edit("Portrait").unwrap();
        assert!(sidecar.active_edit().is_some_and(|edit| edit.id == second));
        sidecar.rename_edit(second, "  Portrait final  ").unwrap();
        assert_eq!(sidecar.active_edit().unwrap().name, "Portrait final");
        sidecar.delete_edit(second).unwrap();
        assert_eq!(sidecar.active_edit_id, first);
        assert!(sidecar.edits.iter().all(|edit| edit.id != second));
    }

    #[test]
    fn distinguishes_unrated_override_from_no_override() {
        let mut sidecar = ImageSidecar::new();
        sidecar.set_rating_override(Some(0)).unwrap();
        assert_eq!(sidecar.metadata.rating_override, Some(0));
        sidecar.set_rating_override(None).unwrap();
        assert_eq!(sidecar.metadata.rating_override, None);
        assert!(sidecar.set_rating_override(Some(6)).is_err());
    }

    #[test]
    fn cull_flag_round_trips_independently_of_rating() {
        let directory = temp_dir();
        let path = directory.join("cull.NEF.lowlab");
        let mut sidecar = ImageSidecar::new();
        sidecar.set_rating_override(Some(4)).unwrap();
        sidecar.set_cull_flag(CullFlag::Green);
        write_sidecar(&path, &sidecar).unwrap();

        let (loaded, exists) = read_sidecar(&path).unwrap();
        assert!(exists);
        assert_eq!(loaded.metadata.cull_flag, CullFlag::Green);
        assert_eq!(loaded.metadata.rating_override, Some(4));
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn cull_flag_defaults_to_none_and_omits_from_toml() {
        let sidecar = ImageSidecar::new();
        assert_eq!(sidecar.metadata.cull_flag, CullFlag::None);
        let text = toml::to_string_pretty(&sidecar).unwrap();
        assert!(!text.contains("cull_flag"));
    }
}
