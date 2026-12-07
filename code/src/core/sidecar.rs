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
pub const STRAIGHTEN_MIN: f32 = -45.0;
pub const STRAIGHTEN_MAX: f32 = 45.0;
pub const MIN_CROP_SPAN: f32 = 0.02;
pub const CUSTOM_ASPECT_MIN: f32 = 0.1;
pub const CUSTOM_ASPECT_MAX: f32 = 1000.0;
pub const DEFAULT_CUSTOM_ASPECT_W: f32 = 3.0;
pub const DEFAULT_CUSTOM_ASPECT_H: f32 = 2.0;
pub const SPOT_RADIUS_MIN: f32 = 0.001;
pub const SPOT_RADIUS_MAX: f32 = 0.15;
pub const DEFAULT_SPOT_FEATHER: f32 = 0.35;
pub const DEFAULT_SPOT_OPACITY: f32 = 1.0;
pub const MAX_BLEMISH_SPOTS: usize = 512;

fn default_true() -> bool {
    true
}

fn default_one() -> f32 {
    1.0
}

fn default_custom_aspect_w() -> f32 {
    DEFAULT_CUSTOM_ASPECT_W
}

fn default_custom_aspect_h() -> f32 {
    DEFAULT_CUSTOM_ASPECT_H
}

fn is_default_custom_aspect_w(value: &f32) -> bool {
    (*value - DEFAULT_CUSTOM_ASPECT_W).abs() <= f32::EPSILON
}

fn is_default_custom_aspect_h(value: &f32) -> bool {
    (*value - DEFAULT_CUSTOM_ASPECT_H).abs() <= f32::EPSILON
}

fn default_spot_feather() -> f32 {
    DEFAULT_SPOT_FEATHER
}

fn default_spot_opacity() -> f32 {
    DEFAULT_SPOT_OPACITY
}

/// Identifies a Lensfun XML lens profile by maker and model string.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LensProfileId {
    pub maker: String,
    pub model: String,
}

impl LensProfileId {
    pub fn validate(&self) -> Result<(), SidecarError> {
        if self.maker.trim().is_empty() || self.model.trim().is_empty() {
            return Err(SidecarError::Invalid(
                "lens profile override requires non-empty maker and model".to_string(),
            ));
        }
        Ok(())
    }
}

/// Step 1a — Pure-Rust Lensfun XML lens correction settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LensCorrectionState {
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub distortion: bool,
    #[serde(default = "default_true")]
    pub tca: bool,
    #[serde(default = "default_true")]
    pub vignetting: bool,
    #[serde(default = "default_true")]
    pub auto_scale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_override: Option<LensProfileId>,
}

impl Default for LensCorrectionState {
    fn default() -> Self {
        Self {
            enabled: false,
            distortion: true,
            tca: true,
            vignetting: true,
            auto_scale: true,
            profile_override: None,
        }
    }
}

impl LensCorrectionState {
    pub fn is_neutral(&self) -> bool {
        *self == Self::default()
    }

    pub fn is_active(&self) -> bool {
        self.enabled && (self.distortion || self.tca || self.vignetting)
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        if let Some(profile) = self.profile_override.as_ref() {
            profile.validate()?;
        }
        Ok(())
    }
}

/// Aspect-ratio lock options for the Step 1 Crop tool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CropAspectRatio {
    #[default]
    Original,
    Free,
    Square,
    Ratio3x2,
    Ratio4x3,
    Ratio16x9,
    Custom,
}

impl CropAspectRatio {
    pub const ALL: [Self; 7] = [
        Self::Original,
        Self::Free,
        Self::Square,
        Self::Ratio3x2,
        Self::Ratio4x3,
        Self::Ratio16x9,
        Self::Custom,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::Free => "Free",
            Self::Square => "1:1",
            Self::Ratio3x2 => "3:2",
            Self::Ratio4x3 => "4:3",
            Self::Ratio16x9 => "16:9",
            Self::Custom => "Custom",
        }
    }
}

/// Step 1c — Non-destructive crop rectangle, fine straighten angle, 90° turns,
/// and flips. Stored in normalized `[0.0, 1.0]` coordinates of the oriented
/// and straightened frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CropState {
    pub left: f32,
    pub top: f32,
    #[serde(default = "default_one")]
    pub right: f32,
    #[serde(default = "default_one")]
    pub bottom: f32,
    pub angle_deg: f32,
    pub quarter_turns: u8,
    pub flip_horizontal: bool,
    pub flip_vertical: bool,
    pub aspect_ratio: CropAspectRatio,
    pub aspect_portrait: bool,
    #[serde(
        default = "default_custom_aspect_w",
        skip_serializing_if = "is_default_custom_aspect_w"
    )]
    pub custom_aspect_w: f32,
    #[serde(
        default = "default_custom_aspect_h",
        skip_serializing_if = "is_default_custom_aspect_h"
    )]
    pub custom_aspect_h: f32,
}

impl Default for CropState {
    fn default() -> Self {
        Self {
            left: 0.0,
            top: 0.0,
            right: 1.0,
            bottom: 1.0,
            angle_deg: 0.0,
            quarter_turns: 0,
            flip_horizontal: false,
            flip_vertical: false,
            aspect_ratio: CropAspectRatio::Original,
            aspect_portrait: false,
            custom_aspect_w: DEFAULT_CUSTOM_ASPECT_W,
            custom_aspect_h: DEFAULT_CUSTOM_ASPECT_H,
        }
    }
}

impl CropState {
    /// True when no crop, straighten, rotation, or flip alters pixels.
    pub fn is_neutral(&self) -> bool {
        self.left == 0.0
            && self.top == 0.0
            && self.right == 1.0
            && self.bottom == 1.0
            && self.angle_deg == 0.0
            && self.quarter_turns == 0
            && !self.flip_horizontal
            && !self.flip_vertical
    }

    pub fn has_orientation_or_straighten(&self) -> bool {
        self.angle_deg != 0.0
            || self.quarter_turns != 0
            || self.flip_horizontal
            || self.flip_vertical
    }

    /// Target width/height aspect ratio, or `None` for freeform cropping.
    pub fn target_aspect_ratio(&self, original_aspect: f32) -> Option<f32> {
        if self.aspect_ratio == CropAspectRatio::Custom {
            let w = self.custom_aspect_w.clamp(CUSTOM_ASPECT_MIN, CUSTOM_ASPECT_MAX);
            let h = self.custom_aspect_h.clamp(CUSTOM_ASPECT_MIN, CUSTOM_ASPECT_MAX);
            return Some(w / h);
        }
        let base = match self.aspect_ratio {
            CropAspectRatio::Free => return None,
            CropAspectRatio::Original => original_aspect.max(1e-3),
            CropAspectRatio::Square => 1.0,
            CropAspectRatio::Ratio3x2 => 3.0 / 2.0,
            CropAspectRatio::Ratio4x3 => 4.0 / 3.0,
            CropAspectRatio::Ratio16x9 => 16.0 / 9.0,
            CropAspectRatio::Custom => unreachable!(),
        };
        if self.aspect_portrait && (base - 1.0).abs() > 1e-4 {
            Some(1.0 / base)
        } else {
            Some(base)
        }
    }

    /// True when the active aspect-ratio lock supports toggling between
    /// landscape and portrait orientation.
    pub fn can_toggle_orientation(&self) -> bool {
        match self.aspect_ratio {
            CropAspectRatio::Free | CropAspectRatio::Square => false,
            CropAspectRatio::Custom => {
                (self.custom_aspect_w - self.custom_aspect_h).abs() > 1e-4
            }
            _ => true,
        }
    }

    /// True when the active aspect-ratio lock is currently portrait (`H > W`).
    pub fn is_portrait_orientation(&self) -> bool {
        match self.aspect_ratio {
            CropAspectRatio::Free | CropAspectRatio::Square => false,
            CropAspectRatio::Custom => self.custom_aspect_h > self.custom_aspect_w + 1e-4,
            _ => self.aspect_portrait,
        }
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range("crop.left", self.left, 0.0, 1.0)?;
        validate_range("crop.top", self.top, 0.0, 1.0)?;
        validate_range("crop.right", self.right, 0.0, 1.0)?;
        validate_range("crop.bottom", self.bottom, 0.0, 1.0)?;
        if self.right - self.left < MIN_CROP_SPAN {
            return Err(SidecarError::Invalid(format!(
                "crop horizontal span must be at least {MIN_CROP_SPAN}"
            )));
        }
        if self.bottom - self.top < MIN_CROP_SPAN {
            return Err(SidecarError::Invalid(format!(
                "crop vertical span must be at least {MIN_CROP_SPAN}"
            )));
        }
        validate_range(
            "crop.angle_deg",
            self.angle_deg,
            STRAIGHTEN_MIN,
            STRAIGHTEN_MAX,
        )?;
        if self.quarter_turns > 3 {
            return Err(SidecarError::Invalid(
                "crop.quarter_turns must be between 0 and 3".to_string(),
            ));
        }
        validate_range(
            "crop.custom_aspect_w",
            self.custom_aspect_w,
            CUSTOM_ASPECT_MIN,
            CUSTOM_ASPECT_MAX,
        )?;
        validate_range(
            "crop.custom_aspect_h",
            self.custom_aspect_h,
            CUSTOM_ASPECT_MIN,
            CUSTOM_ASPECT_MAX,
        )?;
        Ok(())
    }
}

/// Dust / blemish removal blending mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlemishMode {
    #[default]
    Heal,
    Clone,
}

/// A single circular sensor-dust or blemish repair spot in pre-crop, post-lens
/// normalized image coordinates (`[0.0, 1.0]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlemishSpot {
    pub x: f32,
    pub y: f32,
    /// Radius normalized to the pre-crop image long edge.
    pub radius: f32,
    #[serde(default = "default_spot_feather")]
    pub feather: f32,
    #[serde(default = "default_spot_opacity")]
    pub opacity: f32,
    #[serde(default)]
    pub mode: BlemishMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_x: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_y: Option<f32>,
}

impl BlemishSpot {
    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range("spot.x", self.x, 0.0, 1.0)?;
        validate_range("spot.y", self.y, 0.0, 1.0)?;
        validate_range("spot.radius", self.radius, SPOT_RADIUS_MIN, SPOT_RADIUS_MAX)?;
        validate_range("spot.feather", self.feather, 0.0, 1.0)?;
        validate_range("spot.opacity", self.opacity, 0.0, 1.0)?;
        match (self.source_x, self.source_y) {
            (Some(sx), Some(sy)) => {
                validate_range("spot.source_x", sx, 0.0, 1.0)?;
                validate_range("spot.source_y", sy, 0.0, 1.0)?;
            }
            (None, None) => {}
            _ => {
                return Err(SidecarError::Invalid(
                    "spot.source_x and spot.source_y must both be set or both omitted".to_string(),
                ));
            }
        }
        Ok(())
    }
}

/// Step 1 — Technical Corrections (lens profile, sensor dust/blemishes, crop &
/// straighten). Per-photo geometry/optics; never overwritten by Presets.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TechnicalState {
    #[serde(skip_serializing_if = "LensCorrectionState::is_neutral")]
    pub lens: LensCorrectionState,
    #[serde(skip_serializing_if = "CropState::is_neutral")]
    pub crop: CropState,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub spots: Vec<BlemishSpot>,
}

impl TechnicalState {
    pub fn is_neutral(&self) -> bool {
        self.lens.is_neutral() && self.crop.is_neutral() && self.spots.is_empty()
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        self.lens.validate()?;
        self.crop.validate()?;
        if self.spots.len() > MAX_BLEMISH_SPOTS {
            return Err(SidecarError::Invalid(format!(
                "at most {MAX_BLEMISH_SPOTS} blemish spots are supported"
            )));
        }
        for spot in &self.spots {
            spot.validate()?;
        }
        Ok(())
    }
}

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
/// Future steps (`masks`, `effects`) attach as sibling sub-tables.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdjustmentState {
    #[serde(skip_serializing_if = "TechnicalState::is_neutral")]
    pub technical: TechnicalState,
    #[serde(skip_serializing_if = "NormalizationState::is_neutral")]
    pub normalization: NormalizationState,
    #[serde(skip_serializing_if = "ColorGradingState::is_neutral")]
    pub color: ColorGradingState,
}

impl AdjustmentState {
    pub fn is_neutral(&self) -> bool {
        self.technical.is_neutral() && self.normalization.is_neutral() && self.color.is_neutral()
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        self.technical.validate()?;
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
            technical: TechnicalState::default(),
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
    fn round_trips_step1_technical_corrections_and_omits_when_neutral() {
        let sidecar = ImageSidecar::new();
        let text = toml::to_string_pretty(&sidecar).unwrap();
        assert!(!text.contains("technical"));

        let directory = temp_dir();
        let path = directory.join("step1.NEF.lowlab");
        let mut edited = ImageSidecar::new();
        let technical = TechnicalState {
            lens: LensCorrectionState {
                enabled: true,
                distortion: true,
                tca: true,
                vignetting: false,
                auto_scale: true,
                profile_override: Some(LensProfileId {
                    maker: "Nikon".to_string(),
                    model: "Nikkor Z 24-70mm f/4 S".to_string(),
                }),
            },
            crop: CropState {
                left: 0.1,
                top: 0.05,
                right: 0.9,
                bottom: 0.85,
                angle_deg: -2.4,
                quarter_turns: 1,
                flip_horizontal: true,
                flip_vertical: false,
                aspect_ratio: CropAspectRatio::Custom,
                aspect_portrait: false,
                custom_aspect_w: 2.39,
                custom_aspect_h: 1.0,
            },
            spots: vec![
                BlemishSpot {
                    x: 0.25,
                    y: 0.35,
                    radius: 0.012,
                    feather: 0.4,
                    opacity: 0.9,
                    mode: BlemishMode::Heal,
                    source_x: None,
                    source_y: None,
                },
                BlemishSpot {
                    x: 0.62,
                    y: 0.48,
                    radius: 0.02,
                    feather: 0.25,
                    opacity: 1.0,
                    mode: BlemishMode::Clone,
                    source_x: Some(0.58),
                    source_y: Some(0.45),
                },
            ],
        };
        assert!(!technical.is_neutral());
        edited.active_edit_mut().unwrap().adjustments.technical = technical.clone();
        write_sidecar(&path, &edited).unwrap();

        let (loaded, exists) = read_sidecar(&path).unwrap();
        assert!(exists);
        assert_eq!(loaded.active_edit().unwrap().adjustments.technical, technical);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn rejects_invalid_technical_corrections() {
        let mut bad_crop = AdjustmentState::default();
        bad_crop.technical.crop.left = 0.8;
        bad_crop.technical.crop.right = 0.81;
        assert!(bad_crop.validate().is_err());

        let mut bad_angle = AdjustmentState::default();
        bad_angle.technical.crop.angle_deg = 60.0;
        assert!(bad_angle.validate().is_err());

        let mut bad_turns = AdjustmentState::default();
        bad_turns.technical.crop.quarter_turns = 4;
        assert!(bad_turns.validate().is_err());

        let mut bad_spot_source = AdjustmentState::default();
        bad_spot_source.technical.spots.push(BlemishSpot {
            x: 0.5,
            y: 0.5,
            radius: 0.02,
            feather: 0.35,
            opacity: 1.0,
            mode: BlemishMode::Heal,
            source_x: Some(0.4),
            source_y: None,
        });
        assert!(bad_spot_source.validate().is_err());

        let mut bad_profile = AdjustmentState::default();
        bad_profile.technical.lens.profile_override = Some(LensProfileId {
            maker: "   ".to_string(),
            model: "Lens".to_string(),
        });
        assert!(bad_profile.validate().is_err());

        let mut bad_custom_zero = AdjustmentState::default();
        bad_custom_zero.technical.crop.aspect_ratio = CropAspectRatio::Custom;
        bad_custom_zero.technical.crop.custom_aspect_w = 0.0;
        assert!(bad_custom_zero.validate().is_err());

        let mut bad_custom_nan = AdjustmentState::default();
        bad_custom_nan.technical.crop.aspect_ratio = CropAspectRatio::Custom;
        bad_custom_nan.technical.crop.custom_aspect_h = f32::NAN;
        assert!(bad_custom_nan.validate().is_err());
    }

    #[test]
    fn custom_aspect_ratio_computes_target_and_orientation_cleanly() {
        let mut crop = CropState {
            aspect_ratio: CropAspectRatio::Custom,
            custom_aspect_w: 5.0,
            custom_aspect_h: 4.0,
            ..CropState::default()
        };
        assert!((crop.target_aspect_ratio(1.5).unwrap() - 1.25).abs() < 1e-5);
        assert!(crop.can_toggle_orientation());
        assert!(!crop.is_portrait_orientation());

        std::mem::swap(&mut crop.custom_aspect_w, &mut crop.custom_aspect_h);
        assert!((crop.target_aspect_ratio(1.5).unwrap() - 0.8).abs() < 1e-5);
        assert!(crop.is_portrait_orientation());

        crop.custom_aspect_w = 4.0;
        crop.custom_aspect_h = 4.0;
        assert!(!crop.can_toggle_orientation());
        assert!(!crop.is_portrait_orientation());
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
