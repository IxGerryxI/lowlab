//! Versioned per-image edit data. Sidecars store parameters only, never
//! decoded pixels, previews, or materialized masks.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const CURRENT_SCHEMA_VERSION: u32 = 1;

pub const EXPOSURE_MIN: f32 = -5.0;
pub const EXPOSURE_MAX: f32 = 5.0;
pub const SLIDER_MIN: f32 = -100.0;
pub const SLIDER_MAX: f32 = 100.0;

/// Step 2 — Global Exposure, White Balance & Presence normalization.
/// Never overwritten by Presets (Presets own Steps 3 & 5 only).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NormalizationState {
    pub exposure_ev: f32,
    pub wb_temperature: f32,
    pub wb_tint: f32,
    pub contrast: f32,
    pub highlights: f32,
    pub shadows: f32,
    pub whites: f32,
    pub blacks: f32,
    pub texture: f32,
    pub clarity: f32,
    pub dehaze: f32,
}

impl NormalizationState {
    pub fn is_neutral(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range("exposure_ev", self.exposure_ev, EXPOSURE_MIN, EXPOSURE_MAX)?;
        validate_range("wb_temperature", self.wb_temperature, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("wb_tint", self.wb_tint, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("contrast", self.contrast, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("highlights", self.highlights, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("shadows", self.shadows, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("whites", self.whites, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("blacks", self.blacks, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("texture", self.texture, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("clarity", self.clarity, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("dehaze", self.dehaze, SLIDER_MIN, SLIDER_MAX)?;
        Ok(())
    }
}

/// Step 3 — Global & Selective Color Adjustments ("The Grade").
/// Part of the creative look owned by Presets (Steps 3 & 5).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorGradingState {
    pub vibrance: f32,
    pub saturation: f32,
}

impl ColorGradingState {
    pub fn is_neutral(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range("vibrance", self.vibrance, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("saturation", self.saturation, SLIDER_MIN, SLIDER_MAX)?;
        Ok(())
    }
}

/// Composite per-edit parameters grouped by workflow step.
/// Future steps (`technical`, `masks`, `effects`) attach as sibling sub-tables.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdjustmentState {
    #[serde(skip_serializing_if = "NormalizationState::is_neutral")]
    pub normalization: NormalizationState,
    #[serde(skip_serializing_if = "ColorGradingState::is_neutral")]
    pub color: ColorGradingState,
}

impl AdjustmentState {
    pub fn is_neutral(&self) -> bool {
        self.normalization.is_neutral() && self.color.is_neutral()
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        self.normalization.validate()?;
        self.color.validate()?;
        Ok(())
    }
}

fn validate_range(name: &str, value: f32, min: f32, max: f32) -> Result<(), SidecarError> {
    if !value.is_finite() {
        return Err(SidecarError::Invalid(format!(
            "{name} adjustment must be finite"
        )));
    }
    if !(min..=max).contains(&value) {
        return Err(SidecarError::Invalid(format!(
            "{name} adjustment must be between {min} and {max}"
        )));
    }
    Ok(())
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

    pub fn active_edit_mut(&mut self) -> Option<&mut VirtualEdit> {
        let active_id = self.active_edit_id;
        self.edits.iter_mut().find(|edit| edit.id == active_id)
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
            edit.adjustments.validate()?;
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
        sidecar.edits[0].adjustments.normalization.exposure_ev = 1.25;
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

    #[test]
    fn round_trips_all_twelve_grouped_adjustments() {
        let directory = temp_dir();
        let path = directory.join("develop.NEF.lowlab");
        let mut sidecar = ImageSidecar::new();
        let adjustments = AdjustmentState {
            normalization: NormalizationState {
                exposure_ev: 1.25,
                wb_temperature: -18.5,
                wb_tint: 9.0,
                contrast: 22.0,
                highlights: -40.0,
                shadows: 28.0,
                whites: 12.0,
                blacks: -8.0,
                texture: 18.0,
                clarity: 24.0,
                dehaze: -12.0,
            },
            color: ColorGradingState {
                vibrance: 35.0,
                saturation: -15.0,
            },
        };
        assert!(!adjustments.is_neutral());
        sidecar.active_edit_mut().unwrap().adjustments = adjustments.clone();
        write_sidecar(&path, &sidecar).unwrap();

        let (loaded, exists) = read_sidecar(&path).unwrap();
        assert!(exists);
        assert_eq!(loaded.active_edit().unwrap().adjustments, adjustments);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn omits_neutral_step_tables_from_serialized_toml() {
        let sidecar = ImageSidecar::new();
        let text = toml::to_string_pretty(&sidecar).unwrap();
        assert!(!text.contains("normalization"));
        assert!(!text.contains("color"));
    }

    #[test]
    fn loads_v1_sidecar_with_partial_step_tables() {
        let directory = temp_dir();
        let path = directory.join("partial.NEF.lowlab");
        let id = Uuid::new_v4();
        let toml_text = format!(
            "schema_version = 1\nactive_edit_id = \"{id}\"\n\n[[edits]]\nid = \"{id}\"\nname = \"Default\"\n\n[edits.adjustments.normalization]\nexposure_ev = 0.75\n\n[edits.adjustments.color]\nvibrance = 20.0\n"
        );
        fs::write(&path, toml_text).unwrap();

        let (loaded, exists) = read_sidecar(&path).unwrap();
        assert!(exists);
        let adjustments = &loaded.active_edit().unwrap().adjustments;
        assert_eq!(adjustments.normalization.exposure_ev, 0.75);
        assert_eq!(adjustments.normalization.wb_temperature, 0.0);
        assert_eq!(adjustments.normalization.wb_tint, 0.0);
        assert_eq!(adjustments.normalization.contrast, 0.0);
        assert_eq!(adjustments.normalization.highlights, 0.0);
        assert_eq!(adjustments.normalization.shadows, 0.0);
        assert_eq!(adjustments.normalization.whites, 0.0);
        assert_eq!(adjustments.normalization.blacks, 0.0);
        assert_eq!(adjustments.normalization.texture, 0.0);
        assert_eq!(adjustments.normalization.clarity, 0.0);
        assert_eq!(adjustments.normalization.dehaze, 0.0);
        assert_eq!(adjustments.color.vibrance, 20.0);
        assert_eq!(adjustments.color.saturation, 0.0);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn rejects_non_finite_and_out_of_range_adjustments() {
        let bad_nan = AdjustmentState {
            normalization: NormalizationState {
                contrast: f32::NAN,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(bad_nan.validate().is_err());

        let bad_inf = AdjustmentState {
            normalization: NormalizationState {
                exposure_ev: f32::INFINITY,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(bad_inf.validate().is_err());

        let bad_exposure = AdjustmentState {
            normalization: NormalizationState {
                exposure_ev: 6.0,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(bad_exposure.validate().is_err());

        let bad_slider = AdjustmentState {
            normalization: NormalizationState {
                highlights: -120.0,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(bad_slider.validate().is_err());

        let bad_dehaze = AdjustmentState {
            normalization: NormalizationState {
                dehaze: 150.0,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(bad_dehaze.validate().is_err());

        let bad_color = AdjustmentState {
            color: ColorGradingState {
                saturation: 110.0,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(bad_color.validate().is_err());

        assert!(AdjustmentState::default().is_neutral());
        assert!(AdjustmentState::default().validate().is_ok());
    }
}
