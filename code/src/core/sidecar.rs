//! Versioned per-image edit data. Sidecars store parameters only, never
//! decoded pixels, previews, or materialized masks.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::core::gps::GpsCoordinates;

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

pub const NEGATIVE_D_MIN_MIN: f32 = -0.30;
pub const NEGATIVE_D_MIN_MAX: f32 = 0.50;
pub const DEFAULT_NEGATIVE_D_MIN: f32 = 0.0;
pub const NEGATIVE_D_MAX_MIN: f32 = 0.50;
pub const NEGATIVE_D_MAX_MAX: f32 = 3.50;
pub const DEFAULT_NEGATIVE_D_MAX: f32 = 1.80;
pub const NEGATIVE_GAMMA_MIN: f32 = 0.50;
pub const NEGATIVE_GAMMA_MAX: f32 = 2.00;
pub const DEFAULT_NEGATIVE_GAMMA: f32 = 1.0;
pub const NEGATIVE_BASE_MIN: f32 = 1e-4;
pub const NEGATIVE_BASE_MAX: f32 = 64.0;

pub const WB_MUL_MIN: f32 = 0.01;
pub const WB_MUL_MAX: f32 = 64.0;
pub const MIXER_MIN: f32 = -200.0;
pub const MIXER_MAX: f32 = 200.0;
pub const TONE_HUE_MIN: f32 = 0.0;
pub const TONE_HUE_MAX: f32 = 360.0;
pub const TONE_SAT_MIN: f32 = 0.0;
pub const TONE_SAT_MAX: f32 = 100.0;
pub const MAX_CURVE_POINTS: usize = 16;

pub const SHARP_AMOUNT_MIN: f32 = 0.0;
pub const SHARP_AMOUNT_MAX: f32 = 150.0;
pub const SHARP_RADIUS_MIN: f32 = 0.5;
pub const SHARP_RADIUS_MAX: f32 = 3.0;
pub const DEFAULT_SHARP_RADIUS: f32 = 1.0;
pub const SHARP_MASKING_MIN: f32 = 0.0;
pub const SHARP_MASKING_MAX: f32 = 100.0;

pub const GRAIN_AMOUNT_MIN: f32 = 0.0;
pub const GRAIN_AMOUNT_MAX: f32 = 100.0;
pub const GRAIN_SIZE_MIN: f32 = 0.0;
pub const GRAIN_SIZE_MAX: f32 = 100.0;
pub const DEFAULT_GRAIN_SIZE: f32 = 25.0;
pub const GRAIN_ROUGHNESS_MIN: f32 = 0.0;
pub const GRAIN_ROUGHNESS_MAX: f32 = 100.0;
pub const DEFAULT_GRAIN_ROUGHNESS: f32 = 50.0;

pub const VIGNETTE_MIDPOINT_MIN: f32 = 0.0;
pub const VIGNETTE_MIDPOINT_MAX: f32 = 100.0;
pub const DEFAULT_VIGNETTE_MIDPOINT: f32 = 50.0;
pub const VIGNETTE_FEATHER_MIN: f32 = 0.0;
pub const VIGNETTE_FEATHER_MAX: f32 = 100.0;
pub const DEFAULT_VIGNETTE_FEATHER: f32 = 50.0;

pub const MAX_MASKS: usize = 32;
pub const MAX_MASK_COMPONENTS: usize = 32;
pub const MAX_BRUSH_STROKES: usize = 256;
pub const MAX_BRUSH_POINTS_PER_STROKE: usize = 2048;
pub const MASK_COORD_MIN: f32 = -1.0;
pub const MASK_COORD_MAX: f32 = 2.0;
pub const MASK_RADIAL_RADIUS_MIN: f32 = 0.005;
pub const MASK_RADIAL_RADIUS_MAX: f32 = 2.0;
pub const MASK_BRUSH_RADIUS_MIN: f32 = 0.004;
pub const MASK_BRUSH_RADIUS_MAX: f32 = 0.35;
pub const DEFAULT_MASK_BRUSH_RADIUS: f32 = 0.04;
pub const DEFAULT_MASK_FEATHER: f32 = 50.0;
pub const DEFAULT_LUMA_FEATHER: f32 = 20.0;
pub const DEFAULT_MASK_OPACITY: f32 = 100.0;
pub const DEFAULT_BRUSH_FLOW: f32 = 100.0;
pub const MASK_FEATHER_MIN: f32 = 0.0;
pub const MASK_FEATHER_MAX: f32 = 100.0;
pub const MASK_OPACITY_MIN: f32 = 0.0;
pub const MASK_OPACITY_MAX: f32 = 100.0;
pub const BRUSH_FLOW_MIN: f32 = 1.0;
pub const BRUSH_FLOW_MAX: f32 = 100.0;

pub const MAX_TAG_LEN: usize = 64;
pub const MAX_TAGS_PER_IMAGE: usize = 64;

/// Normalizes a raw user-entered tag: trims ends and collapses internal
/// whitespace runs to a single ASCII space. Returns `Err` if empty or longer
/// than `MAX_TAG_LEN` characters.
pub fn normalize_tag(raw: &str) -> Result<String, SidecarError> {
    let collapsed = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return Err(SidecarError::Invalid("tag cannot be empty".to_string()));
    }
    if collapsed.chars().count() > MAX_TAG_LEN {
        return Err(SidecarError::Invalid(format!(
            "tag must be at most {MAX_TAG_LEN} characters"
        )));
    }
    Ok(collapsed)
}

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

fn default_negative_d_min() -> f32 {
    DEFAULT_NEGATIVE_D_MIN
}

fn default_negative_d_max() -> f32 {
    DEFAULT_NEGATIVE_D_MAX
}

fn default_negative_gamma() -> f32 {
    DEFAULT_NEGATIVE_GAMMA
}

/// Film emulsion kind for Step 1 Scanned Negative Inversion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilmType {
    #[default]
    ColorNegative,
    BlackAndWhite,
}

impl FilmType {
    pub const fn label(self) -> &'static str {
        match self {
            Self::ColorNegative => "Color (C-41)",
            Self::BlackAndWhite => "B&W",
        }
    }
}

/// Step 1d — Non-destructive scanned film negative optical-density inversion.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NegativeInversionState {
    pub enabled: bool,
    pub film_type: FilmType,
    /// Sampled pre-inversion camera-linear RGB transmittance of the clear film
    /// base / orange mask. `None` triggers one-shot Auto-Analyze on enable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub film_base_rgb: Option<[f32; 3]>,
    /// Optical density floor offset (`-0.30..=0.50`, default `0.0`).
    #[serde(default = "default_negative_d_min")]
    pub d_min: f32,
    /// Optical density dynamic range span (`0.50..=3.50`, default `1.80`).
    #[serde(default = "default_negative_d_max")]
    pub d_max: f32,
    /// Midtone contrast gamma (`0.50..=2.00`, default `1.0`).
    #[serde(default = "default_negative_gamma")]
    pub gamma: f32,
}

impl Default for NegativeInversionState {
    fn default() -> Self {
        Self {
            enabled: false,
            film_type: FilmType::ColorNegative,
            film_base_rgb: None,
            d_min: DEFAULT_NEGATIVE_D_MIN,
            d_max: DEFAULT_NEGATIVE_D_MAX,
            gamma: DEFAULT_NEGATIVE_GAMMA,
        }
    }
}

impl NegativeInversionState {
    pub fn is_neutral(&self) -> bool {
        *self == Self::default()
    }

    pub fn is_active(&self) -> bool {
        self.enabled
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        if let Some(base) = self.film_base_rgb {
            validate_range("negative.film_base_rgb[0]", base[0], NEGATIVE_BASE_MIN, NEGATIVE_BASE_MAX)?;
            validate_range("negative.film_base_rgb[1]", base[1], NEGATIVE_BASE_MIN, NEGATIVE_BASE_MAX)?;
            validate_range("negative.film_base_rgb[2]", base[2], NEGATIVE_BASE_MIN, NEGATIVE_BASE_MAX)?;
        }
        validate_range("negative.d_min", self.d_min, NEGATIVE_D_MIN_MIN, NEGATIVE_D_MIN_MAX)?;
        validate_range("negative.d_max", self.d_max, NEGATIVE_D_MAX_MIN, NEGATIVE_D_MAX_MAX)?;
        if self.d_max <= self.d_min + 0.05 {
            return Err(SidecarError::Invalid(
                "negative.d_max must exceed negative.d_min by at least 0.05".to_string(),
            ));
        }
        validate_range("negative.gamma", self.gamma, NEGATIVE_GAMMA_MIN, NEGATIVE_GAMMA_MAX)?;
        Ok(())
    }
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
/// straighten, scanned negative inversion). Per-photo geometry/optics; never
/// overwritten by Presets.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TechnicalState {
    #[serde(skip_serializing_if = "LensCorrectionState::is_neutral")]
    pub lens: LensCorrectionState,
    #[serde(skip_serializing_if = "CropState::is_neutral")]
    pub crop: CropState,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub spots: Vec<BlemishSpot>,
    #[serde(skip_serializing_if = "NegativeInversionState::is_neutral")]
    pub negative: NegativeInversionState,
}

impl TechnicalState {
    pub fn is_neutral(&self) -> bool {
        self.lens.is_neutral()
            && self.crop.is_neutral()
            && self.spots.is_empty()
            && self.negative.is_neutral()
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
        self.negative.validate()?;
        Ok(())
    }
}

/// Camera->working color-matrix profile selected in Step 2.
/// `RawSensorIdentity` bypasses LibRaw's standard IR-cut `rgb_cam` matrix so
/// full-spectrum / infrared / UV shots do not clip or twist channels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorProfile {
    #[default]
    CameraDefault,
    RawSensorIdentity,
}

impl ColorProfile {
    pub const fn label(self) -> &'static str {
        match self {
            Self::CameraDefault => "Camera Default",
            Self::RawSensorIdentity => "Raw Sensor (Full-Spectrum)",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::CameraDefault => "Camera",
            Self::RawSensorIdentity => "Raw Sensor",
        }
    }
}

fn is_default_color_profile(profile: &ColorProfile) -> bool {
    *profile == ColorProfile::CameraDefault
}

/// Span of Step 2's relative Temperature & Tint sliders.
/// `Wide` expands the multiplier shift for strong full-spectrum / IR / UV casts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WbRange {
    #[default]
    Standard,
    Wide,
}

impl WbRange {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::Wide => "Wide",
        }
    }
}

fn is_default_wb_range(range: &WbRange) -> bool {
    *range == WbRange::Standard
}

/// Step 2 — Global Exposure, White Balance & Presence normalization.
/// Never overwritten by Presets (Presets own Steps 3 & 5 only).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NormalizationState {
    pub exposure_ev: f32,
    pub wb_temperature: f32,
    pub wb_tint: f32,
    /// Optional custom camera-linear WB channel multipliers (`[R, G, B]`), set
    /// by the WB Pipette or direct full-spectrum channel gain controls. When
    /// `None`, uses the camera's as-shot `cam_mul`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wb_custom_mul: Option<[f32; 3]>,
    #[serde(default, skip_serializing_if = "is_default_wb_range")]
    pub wb_range: WbRange,
    #[serde(default, skip_serializing_if = "is_default_color_profile")]
    pub color_profile: ColorProfile,
    /// Marks an explicit per-photo `color_profile` choice (for example, choosing
    /// `CameraDefault` with a hot-mirror filter on a body whose per-camera
    /// default is `RawSensorIdentity`), preventing dynamic camera defaults from
    /// overriding it on reopen or export. Omitted from TOML when `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub color_profile_explicit: bool,
    /// Dedicated monochrome treatment toggle at the top of Step 2. Step 2 and
    /// `post_step2` stay full linear RGB; luminance collapse runs inside Step 3
    /// after Channel Mixer & HSL B&W Mix and before Split Toning & Curves.
    #[serde(default, skip_serializing_if = "is_false")]
    pub monochrome: bool,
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

    pub fn from_camera_default(color_profile: ColorProfile, wb_range: WbRange) -> Self {
        Self {
            color_profile,
            wb_range,
            ..Self::default()
        }
    }

    pub fn from_camera_default_opt(default: Option<(ColorProfile, WbRange)>) -> Self {
        match default {
            Some((profile, range)) => Self::from_camera_default(profile, range),
            None => Self::default(),
        }
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range("exposure_ev", self.exposure_ev, EXPOSURE_MIN, EXPOSURE_MAX)?;
        validate_range("wb_temperature", self.wb_temperature, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("wb_tint", self.wb_tint, SLIDER_MIN, SLIDER_MAX)?;
        if let Some(mul) = self.wb_custom_mul {
            validate_range("wb_custom_mul[0]", mul[0], WB_MUL_MIN, WB_MUL_MAX)?;
            validate_range("wb_custom_mul[1]", mul[1], WB_MUL_MIN, WB_MUL_MAX)?;
            validate_range("wb_custom_mul[2]", mul[2], WB_MUL_MIN, WB_MUL_MAX)?;
        }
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

/// Step 3a — Additive 3×3 Channel Mixer offsets from identity (`-200..=200`,
/// neutral `0.0`). Storing offsets from identity lets `R ↔ B Swap` and B&W
/// channel mixes compose cleanly under `effective = identity + preset + user`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelMixerState {
    /// Offsets `[ΔR, ΔG, ΔB]` added to `[100, 0, 0]` for output Red.
    #[serde(skip_serializing_if = "is_zero_triple")]
    pub red: [f32; 3],
    /// Offsets `[ΔR, ΔG, ΔB]` added to `[0, 100, 0]` for output Green.
    #[serde(skip_serializing_if = "is_zero_triple")]
    pub green: [f32; 3],
    /// Offsets `[ΔR, ΔG, ΔB]` added to `[0, 0, 100]` for output Blue.
    #[serde(skip_serializing_if = "is_zero_triple")]
    pub blue: [f32; 3],
}

fn is_zero_triple(v: &[f32; 3]) -> bool {
    v[0] == 0.0 && v[1] == 0.0 && v[2] == 0.0
}

impl ChannelMixerState {
    pub fn rb_swap() -> Self {
        Self {
            red: [-100.0, 0.0, 100.0],
            green: [0.0, 0.0, 0.0],
            blue: [100.0, 0.0, -100.0],
        }
    }

    pub fn rg_swap() -> Self {
        Self {
            red: [-100.0, 100.0, 0.0],
            green: [100.0, -100.0, 0.0],
            blue: [0.0, 0.0, 0.0],
        }
    }

    pub fn gb_swap() -> Self {
        Self {
            red: [0.0, 0.0, 0.0],
            green: [0.0, -100.0, 100.0],
            blue: [0.0, 100.0, -100.0],
        }
    }

    /// Converts the additive offsets into a 3×3 row-major linear matrix.
    pub fn to_matrix(&self) -> [[f32; 3]; 3] {
        [
            [
                (100.0 + self.red[0]) / 100.0,
                self.red[1] / 100.0,
                self.red[2] / 100.0,
            ],
            [
                self.green[0] / 100.0,
                (100.0 + self.green[1]) / 100.0,
                self.green[2] / 100.0,
            ],
            [
                self.blue[0] / 100.0,
                self.blue[1] / 100.0,
                (100.0 + self.blue[2]) / 100.0,
            ],
        ]
    }

    pub fn is_neutral(&self) -> bool {
        is_zero_triple(&self.red) && is_zero_triple(&self.green) && is_zero_triple(&self.blue)
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        for (row_name, row) in [
            ("channel_mixer.red", self.red),
            ("channel_mixer.green", self.green),
            ("channel_mixer.blue", self.blue),
        ] {
            for (idx, value) in row.iter().copied().enumerate() {
                validate_range(&format!("{row_name}[{idx}]"), value, MIXER_MIN, MIXER_MAX)?;
            }
        }
        Ok(())
    }
}

/// Hue/Saturation/Luminance offsets (`-100..=100`, neutral `0.0`) for one HSL
/// color band.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HslBand {
    pub hue: f32,
    pub saturation: f32,
    pub luminance: f32,
}

impl HslBand {
    pub fn is_neutral(&self) -> bool {
        self.hue == 0.0 && self.saturation == 0.0 && self.luminance == 0.0
    }

    pub fn validate(&self, name: &str) -> Result<(), SidecarError> {
        validate_range(&format!("hsl.{name}.hue"), self.hue, SLIDER_MIN, SLIDER_MAX)?;
        validate_range(
            &format!("hsl.{name}.saturation"),
            self.saturation,
            SLIDER_MIN,
            SLIDER_MAX,
        )?;
        validate_range(
            &format!("hsl.{name}.luminance"),
            self.luminance,
            SLIDER_MIN,
            SLIDER_MAX,
        )?;
        Ok(())
    }
}

/// Step 3b — 8-band selective HSL / Color Mixer adjustments.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HslState {
    #[serde(skip_serializing_if = "HslBand::is_neutral")]
    pub red: HslBand,
    #[serde(skip_serializing_if = "HslBand::is_neutral")]
    pub orange: HslBand,
    #[serde(skip_serializing_if = "HslBand::is_neutral")]
    pub yellow: HslBand,
    #[serde(skip_serializing_if = "HslBand::is_neutral")]
    pub green: HslBand,
    #[serde(skip_serializing_if = "HslBand::is_neutral")]
    pub aqua: HslBand,
    #[serde(skip_serializing_if = "HslBand::is_neutral")]
    pub blue: HslBand,
    #[serde(skip_serializing_if = "HslBand::is_neutral")]
    pub purple: HslBand,
    #[serde(skip_serializing_if = "HslBand::is_neutral")]
    pub magenta: HslBand,
}

impl HslState {
    pub const BAND_NAMES: [&'static str; 8] = [
        "Red", "Orange", "Yellow", "Green", "Aqua", "Blue", "Purple", "Magenta",
    ];

    pub fn bands(&self) -> [HslBand; 8] {
        [
            self.red,
            self.orange,
            self.yellow,
            self.green,
            self.aqua,
            self.blue,
            self.purple,
            self.magenta,
        ]
    }

    pub fn from_bands(bands: [HslBand; 8]) -> Self {
        Self {
            red: bands[0],
            orange: bands[1],
            yellow: bands[2],
            green: bands[3],
            aqua: bands[4],
            blue: bands[5],
            purple: bands[6],
            magenta: bands[7],
        }
    }

    pub fn band_mut(&mut self, index: usize) -> Option<&mut HslBand> {
        match index {
            0 => Some(&mut self.red),
            1 => Some(&mut self.orange),
            2 => Some(&mut self.yellow),
            3 => Some(&mut self.green),
            4 => Some(&mut self.aqua),
            5 => Some(&mut self.blue),
            6 => Some(&mut self.purple),
            7 => Some(&mut self.magenta),
            _ => None,
        }
    }

    pub fn is_neutral(&self) -> bool {
        self.red.is_neutral()
            && self.orange.is_neutral()
            && self.yellow.is_neutral()
            && self.green.is_neutral()
            && self.aqua.is_neutral()
            && self.blue.is_neutral()
            && self.purple.is_neutral()
            && self.magenta.is_neutral()
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        self.red.validate("red")?;
        self.orange.validate("orange")?;
        self.yellow.validate("yellow")?;
        self.green.validate("green")?;
        self.aqua.validate("aqua")?;
        self.blue.validate("blue")?;
        self.purple.validate("purple")?;
        self.magenta.validate("magenta")?;
        Ok(())
    }
}

/// Hue (`0..=360°`) + Saturation (`0..=100`) tint for one Split Toning zone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToneTint {
    pub hue: f32,
    pub saturation: f32,
}

impl ToneTint {
    pub fn is_neutral(&self) -> bool {
        self.saturation == 0.0
    }

    pub fn validate(&self, name: &str) -> Result<(), SidecarError> {
        validate_range(
            &format!("split_toning.{name}.hue"),
            self.hue,
            TONE_HUE_MIN,
            TONE_HUE_MAX,
        )?;
        validate_range(
            &format!("split_toning.{name}.saturation"),
            self.saturation,
            TONE_SAT_MIN,
            TONE_SAT_MAX,
        )?;
        Ok(())
    }
}

/// Step 3d — 3-way Split Toning / Color Grading (Shadows, Midtones, Highlights).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SplitToningState {
    #[serde(skip_serializing_if = "ToneTint::is_neutral")]
    pub shadows: ToneTint,
    #[serde(skip_serializing_if = "ToneTint::is_neutral")]
    pub midtones: ToneTint,
    #[serde(skip_serializing_if = "ToneTint::is_neutral")]
    pub highlights: ToneTint,
    pub balance: f32,
}

impl SplitToningState {
    pub fn is_neutral(&self) -> bool {
        self.shadows.is_neutral()
            && self.midtones.is_neutral()
            && self.highlights.is_neutral()
            && self.balance == 0.0
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        self.shadows.validate("shadows")?;
        self.midtones.validate("midtones")?;
        self.highlights.validate("highlights")?;
        validate_range("split_toning.balance", self.balance, SLIDER_MIN, SLIDER_MAX)?;
        Ok(())
    }
}

/// Control points for one monotone cubic spline tone curve in `[0.0, 1.0]`.
/// An empty vector or `[(0.0, 0.0), (1.0, 1.0)]` represents the exact identity.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToneCurve {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub points: Vec<[f32; 2]>,
}

impl ToneCurve {
    pub fn identity() -> Self {
        Self { points: Vec::new() }
    }

    /// Returns control points, defaulting to `[(0, 0), (1, 1)]` when empty.
    pub fn effective_points(&self) -> Vec<[f32; 2]> {
        if self.points.len() < 2 {
            vec![[0.0, 0.0], [1.0, 1.0]]
        } else {
            self.points.clone()
        }
    }

    pub fn is_identity(&self) -> bool {
        if self.points.is_empty() {
            return true;
        }
        self.points.len() == 2
            && (self.points[0][0] - 0.0).abs() <= 1e-5
            && (self.points[0][1] - 0.0).abs() <= 1e-5
            && (self.points[1][0] - 1.0).abs() <= 1e-5
            && (self.points[1][1] - 1.0).abs() <= 1e-5
    }

    pub fn normalize_if_identity(&mut self) {
        if self.is_identity() {
            self.points.clear();
        }
    }

    pub fn validate(&self, name: &str) -> Result<(), SidecarError> {
        if self.points.is_empty() {
            return Ok(());
        }
        if self.points.len() < 2 || self.points.len() > MAX_CURVE_POINTS {
            return Err(SidecarError::Invalid(format!(
                "curves.{name} must have between 2 and {MAX_CURVE_POINTS} points"
            )));
        }
        for (idx, pt) in self.points.iter().enumerate() {
            validate_range(&format!("curves.{name}[{idx}].x"), pt[0], 0.0, 1.0)?;
            validate_range(&format!("curves.{name}[{idx}].y"), pt[1], 0.0, 1.0)?;
            if idx > 0 && pt[0] <= self.points[idx - 1][0] {
                return Err(SidecarError::Invalid(format!(
                    "curves.{name} x coordinates must be strictly increasing"
                )));
            }
        }
        if self.points[0][0] > 1e-4 || (self.points[self.points.len() - 1][0] - 1.0).abs() > 1e-4 {
            return Err(SidecarError::Invalid(format!(
                "curves.{name} endpoints must lie at x = 0.0 and x = 1.0"
            )));
        }
        Ok(())
    }
}

/// Step 3e — Master (RGB/Luma) and per-channel R/G/B tone curves.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CurvesState {
    #[serde(skip_serializing_if = "ToneCurve::is_identity")]
    pub master: ToneCurve,
    #[serde(skip_serializing_if = "ToneCurve::is_identity")]
    pub red: ToneCurve,
    #[serde(skip_serializing_if = "ToneCurve::is_identity")]
    pub green: ToneCurve,
    #[serde(skip_serializing_if = "ToneCurve::is_identity")]
    pub blue: ToneCurve,
}

impl CurvesState {
    pub fn is_neutral(&self) -> bool {
        self.master.is_identity()
            && self.red.is_identity()
            && self.green.is_identity()
            && self.blue.is_identity()
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        self.master.validate("master")?;
        self.red.validate("red")?;
        self.green.validate("green")?;
        self.blue.validate("blue")?;
        Ok(())
    }
}

/// Step 3 — Global & Selective Color Adjustments ("The Grade").
/// Part of the creative look owned by Presets (Steps 3 & 5).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorGradingState {
    #[serde(default, skip_serializing_if = "is_false")]
    pub monochrome: bool,
    pub vibrance: f32,
    pub saturation: f32,
    #[serde(skip_serializing_if = "ChannelMixerState::is_neutral")]
    pub channel_mixer: ChannelMixerState,
    #[serde(skip_serializing_if = "HslState::is_neutral")]
    pub hsl: HslState,
    #[serde(skip_serializing_if = "SplitToningState::is_neutral")]
    pub split_toning: SplitToningState,
    #[serde(skip_serializing_if = "CurvesState::is_neutral")]
    pub curves: CurvesState,
}

impl ColorGradingState {
    pub fn is_neutral(&self) -> bool {
        !self.monochrome
            && self.vibrance == 0.0
            && self.saturation == 0.0
            && self.channel_mixer.is_neutral()
            && self.hsl.is_neutral()
            && self.split_toning.is_neutral()
            && self.curves.is_neutral()
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range("vibrance", self.vibrance, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("saturation", self.saturation, SLIDER_MIN, SLIDER_MAX)?;
        self.channel_mixer.validate()?;
        self.hsl.validate()?;
        self.split_toning.validate()?;
        self.curves.validate()?;
        Ok(())
    }
}

fn default_sharp_radius() -> f32 {
    DEFAULT_SHARP_RADIUS
}

fn default_grain_size() -> f32 {
    DEFAULT_GRAIN_SIZE
}

fn default_grain_roughness() -> f32 {
    DEFAULT_GRAIN_ROUGHNESS
}

fn default_vignette_midpoint() -> f32 {
    DEFAULT_VIGNETTE_MIDPOINT
}

fn default_vignette_feather() -> f32 {
    DEFAULT_VIGNETTE_FEATHER
}

/// Step 5a — Perceptual-luma unsharp mask with edge masking.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SharpeningState {
    pub amount: f32,
    #[serde(default = "default_sharp_radius")]
    pub radius: f32,
    pub masking: f32,
}

impl Default for SharpeningState {
    fn default() -> Self {
        Self {
            amount: 0.0,
            radius: DEFAULT_SHARP_RADIUS,
            masking: 0.0,
        }
    }
}

impl SharpeningState {
    pub fn is_neutral(&self) -> bool {
        self.amount == 0.0
            && (self.radius - DEFAULT_SHARP_RADIUS).abs() <= f32::EPSILON
            && self.masking == 0.0
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range(
            "effects.sharpening.amount",
            self.amount,
            SHARP_AMOUNT_MIN,
            SHARP_AMOUNT_MAX,
        )?;
        validate_range(
            "effects.sharpening.radius",
            self.radius,
            SHARP_RADIUS_MIN,
            SHARP_RADIUS_MAX,
        )?;
        validate_range(
            "effects.sharpening.masking",
            self.masking,
            SHARP_MASKING_MIN,
            SHARP_MASKING_MAX,
        )?;
        Ok(())
    }
}

/// Step 5b — Deterministic, resolution-independent procedural film grain.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GrainState {
    pub amount: f32,
    #[serde(default = "default_grain_size")]
    pub size: f32,
    #[serde(default = "default_grain_roughness")]
    pub roughness: f32,
}

impl Default for GrainState {
    fn default() -> Self {
        Self {
            amount: 0.0,
            size: DEFAULT_GRAIN_SIZE,
            roughness: DEFAULT_GRAIN_ROUGHNESS,
        }
    }
}

impl GrainState {
    pub fn is_neutral(&self) -> bool {
        self.amount == 0.0
            && (self.size - DEFAULT_GRAIN_SIZE).abs() <= f32::EPSILON
            && (self.roughness - DEFAULT_GRAIN_ROUGHNESS).abs() <= f32::EPSILON
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range(
            "effects.grain.amount",
            self.amount,
            GRAIN_AMOUNT_MIN,
            GRAIN_AMOUNT_MAX,
        )?;
        validate_range(
            "effects.grain.size",
            self.size,
            GRAIN_SIZE_MIN,
            GRAIN_SIZE_MAX,
        )?;
        validate_range(
            "effects.grain.roughness",
            self.roughness,
            GRAIN_ROUGHNESS_MIN,
            GRAIN_ROUGHNESS_MAX,
        )?;
        Ok(())
    }
}

/// Step 5c — Post-crop creative vignette in working linear RGB.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VignetteState {
    pub amount: f32,
    #[serde(default = "default_vignette_midpoint")]
    pub midpoint: f32,
    pub roundness: f32,
    #[serde(default = "default_vignette_feather")]
    pub feather: f32,
}

impl Default for VignetteState {
    fn default() -> Self {
        Self {
            amount: 0.0,
            midpoint: DEFAULT_VIGNETTE_MIDPOINT,
            roundness: 0.0,
            feather: DEFAULT_VIGNETTE_FEATHER,
        }
    }
}

impl VignetteState {
    pub fn is_neutral(&self) -> bool {
        self.amount == 0.0
            && (self.midpoint - DEFAULT_VIGNETTE_MIDPOINT).abs() <= f32::EPSILON
            && self.roundness == 0.0
            && (self.feather - DEFAULT_VIGNETTE_FEATHER).abs() <= f32::EPSILON
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range("effects.vignette.amount", self.amount, SLIDER_MIN, SLIDER_MAX)?;
        validate_range(
            "effects.vignette.midpoint",
            self.midpoint,
            VIGNETTE_MIDPOINT_MIN,
            VIGNETTE_MIDPOINT_MAX,
        )?;
        validate_range(
            "effects.vignette.roundness",
            self.roundness,
            SLIDER_MIN,
            SLIDER_MAX,
        )?;
        validate_range(
            "effects.vignette.feather",
            self.feather,
            VIGNETTE_FEATHER_MIN,
            VIGNETTE_FEATHER_MAX,
        )?;
        Ok(())
    }
}

/// Step 5 — Output Effects (Sharpening, Grain, Vignette).
/// Part of the creative look owned by Presets (Steps 3 & 5).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EffectsState {
    #[serde(skip_serializing_if = "SharpeningState::is_neutral")]
    pub sharpening: SharpeningState,
    #[serde(skip_serializing_if = "GrainState::is_neutral")]
    pub grain: GrainState,
    #[serde(skip_serializing_if = "VignetteState::is_neutral")]
    pub vignette: VignetteState,
}

impl EffectsState {
    pub fn is_neutral(&self) -> bool {
        self.sharpening.is_neutral() && self.grain.is_neutral() && self.vignette.is_neutral()
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        self.sharpening.validate()?;
        self.grain.validate()?;
        self.vignette.validate()?;
        Ok(())
    }
}

/// Frozen snapshot of an applied preset stored inside the sidecar so historical
/// edits stay identical even if built-in or user preset files later change.
/// Strictly scoped to Steps 3 & 5 (`color` + `effects`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppliedPreset {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "ColorGradingState::is_neutral")]
    pub color: ColorGradingState,
    #[serde(default, skip_serializing_if = "EffectsState::is_neutral")]
    pub effects: EffectsState,
}

impl AppliedPreset {
    pub fn validate(&self) -> Result<(), SidecarError> {
        if self.id.trim().is_empty() || self.name.trim().is_empty() {
            return Err(SidecarError::Invalid(
                "applied preset requires non-empty id and name".to_string(),
            ));
        }
        self.color.validate()?;
        self.effects.validate()?;
        Ok(())
    }
}

fn default_mask_feather() -> f32 {
    DEFAULT_MASK_FEATHER
}

fn default_luma_feather() -> f32 {
    DEFAULT_LUMA_FEATHER
}

fn default_mask_opacity() -> f32 {
    DEFAULT_MASK_OPACITY
}

fn is_default_mask_opacity(value: &f32) -> bool {
    (*value - DEFAULT_MASK_OPACITY).abs() <= f32::EPSILON
}

fn default_brush_radius() -> f32 {
    DEFAULT_MASK_BRUSH_RADIUS
}

fn default_brush_flow() -> f32 {
    DEFAULT_BRUSH_FLOW
}

/// How a `MaskComponent` combines with previous components in the same `LocalMask`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaskCombineOp {
    #[default]
    Add,
    Subtract,
    Intersect,
}

impl MaskCombineOp {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Add => "Add",
            Self::Subtract => "Subtract",
            Self::Intersect => "Intersect",
        }
    }
}

/// Step 4 — Linear graduated gradient in post-crop normalized coordinates.
/// Weight is `1.0` on the `start` side, transitions smoothly from `start -> end`,
/// and reaches `0.0` past `end`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinearGradientMask {
    pub start_x: f32,
    pub start_y: f32,
    pub end_x: f32,
    pub end_y: f32,
}

impl Default for LinearGradientMask {
    fn default() -> Self {
        Self {
            start_x: 0.5,
            start_y: 0.25,
            end_x: 0.5,
            end_y: 0.65,
        }
    }
}

impl LinearGradientMask {
    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range("masks.linear.start_x", self.start_x, MASK_COORD_MIN, MASK_COORD_MAX)?;
        validate_range("masks.linear.start_y", self.start_y, MASK_COORD_MIN, MASK_COORD_MAX)?;
        validate_range("masks.linear.end_x", self.end_x, MASK_COORD_MIN, MASK_COORD_MAX)?;
        validate_range("masks.linear.end_y", self.end_y, MASK_COORD_MIN, MASK_COORD_MAX)?;
        Ok(())
    }
}

/// Step 4 — Rotatable, aspect-correct radial gradient ellipse in post-crop
/// normalized coordinates (`radius_x`/`radius_y` normalized to `long_edge`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RadialGradientMask {
    pub center_x: f32,
    pub center_y: f32,
    pub radius_x: f32,
    pub radius_y: f32,
    pub angle_deg: f32,
    #[serde(default = "default_mask_feather")]
    pub feather: f32,
}

impl Default for RadialGradientMask {
    fn default() -> Self {
        Self {
            center_x: 0.5,
            center_y: 0.5,
            radius_x: 0.22,
            radius_y: 0.18,
            angle_deg: 0.0,
            feather: DEFAULT_MASK_FEATHER,
        }
    }
}

impl RadialGradientMask {
    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range("masks.radial.center_x", self.center_x, MASK_COORD_MIN, MASK_COORD_MAX)?;
        validate_range("masks.radial.center_y", self.center_y, MASK_COORD_MIN, MASK_COORD_MAX)?;
        validate_range(
            "masks.radial.radius_x",
            self.radius_x,
            MASK_RADIAL_RADIUS_MIN,
            MASK_RADIAL_RADIUS_MAX,
        )?;
        validate_range(
            "masks.radial.radius_y",
            self.radius_y,
            MASK_RADIAL_RADIUS_MIN,
            MASK_RADIAL_RADIUS_MAX,
        )?;
        validate_range("masks.radial.angle_deg", self.angle_deg, -180.0, 180.0)?;
        validate_range(
            "masks.radial.feather",
            self.feather,
            MASK_FEATHER_MIN,
            MASK_FEATHER_MAX,
        )?;
        Ok(())
    }
}

/// Single resolution-independent brush stroke (polyline in post-crop normalized
/// coordinates, `radius` normalized to `long_edge`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrushStroke {
    pub erase: bool,
    #[serde(default = "default_brush_radius")]
    pub radius: f32,
    #[serde(default = "default_mask_feather")]
    pub feather: f32,
    #[serde(default = "default_brush_flow")]
    pub flow: f32,
    pub points: Vec<[f32; 2]>,
}

impl Default for BrushStroke {
    fn default() -> Self {
        Self {
            erase: false,
            radius: DEFAULT_MASK_BRUSH_RADIUS,
            feather: DEFAULT_MASK_FEATHER,
            flow: DEFAULT_BRUSH_FLOW,
            points: Vec::new(),
        }
    }
}

impl BrushStroke {
    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range(
            "masks.brush.radius",
            self.radius,
            MASK_BRUSH_RADIUS_MIN,
            MASK_BRUSH_RADIUS_MAX,
        )?;
        validate_range(
            "masks.brush.feather",
            self.feather,
            MASK_FEATHER_MIN,
            MASK_FEATHER_MAX,
        )?;
        validate_range(
            "masks.brush.flow",
            self.flow,
            BRUSH_FLOW_MIN,
            BRUSH_FLOW_MAX,
        )?;
        if self.points.len() > MAX_BRUSH_POINTS_PER_STROKE {
            return Err(SidecarError::Invalid(format!(
                "brush stroke exceeds maximum {MAX_BRUSH_POINTS_PER_STROKE} points"
            )));
        }
        for pt in &self.points {
            validate_range("masks.brush.point.x", pt[0], MASK_COORD_MIN, MASK_COORD_MAX)?;
            validate_range("masks.brush.point.y", pt[1], MASK_COORD_MIN, MASK_COORD_MAX)?;
        }
        Ok(())
    }
}

/// Step 4 — Collection of paint/erase brush strokes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrushMask {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub strokes: Vec<BrushStroke>,
}

impl BrushMask {
    pub fn validate(&self) -> Result<(), SidecarError> {
        if self.strokes.len() > MAX_BRUSH_STROKES {
            return Err(SidecarError::Invalid(format!(
                "brush mask exceeds maximum {MAX_BRUSH_STROKES} strokes"
            )));
        }
        for stroke in &self.strokes {
            stroke.validate()?;
        }
        Ok(())
    }
}

/// Step 4 — Perceptual sRGB luminance range selector (`0.0` black .. `1.0` white)
/// with smooth low/high feathering.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LuminanceRangeMask {
    pub min: f32,
    #[serde(default = "default_one")]
    pub max: f32,
    #[serde(default = "default_luma_feather")]
    pub feather: f32,
}

impl Default for LuminanceRangeMask {
    fn default() -> Self {
        Self {
            min: 0.5,
            max: 1.0,
            feather: DEFAULT_LUMA_FEATHER,
        }
    }
}

impl LuminanceRangeMask {
    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range("masks.luminance.min", self.min, 0.0, 1.0)?;
        validate_range("masks.luminance.max", self.max, 0.0, 1.0)?;
        if self.min > self.max {
            return Err(SidecarError::Invalid(
                "masks.luminance.min must be <= max".to_string(),
            ));
        }
        validate_range(
            "masks.luminance.feather",
            self.feather,
            MASK_FEATHER_MIN,
            MASK_FEATHER_MAX,
        )?;
        Ok(())
    }
}

/// Parametric generator for one `MaskComponent`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MaskShape {
    LinearGradient(LinearGradientMask),
    RadialGradient(RadialGradientMask),
    Brush(BrushMask),
    LuminanceRange(LuminanceRangeMask),
}

impl MaskShape {
    pub fn validate(&self) -> Result<(), SidecarError> {
        match self {
            Self::LinearGradient(g) => g.validate(),
            Self::RadialGradient(g) => g.validate(),
            Self::Brush(b) => b.validate(),
            Self::LuminanceRange(l) => l.validate(),
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Self::LinearGradient(_) => "Linear Gradient".to_string(),
            Self::RadialGradient(_) => "Radial Gradient".to_string(),
            Self::Brush(b) => match b.strokes.len() {
                0 => "Brush (empty)".to_string(),
                1 => "Brush (1 stroke)".to_string(),
                n => format!("Brush ({n} strokes)"),
            },
            Self::LuminanceRange(l) => format!(
                "Luminance ({:.0}–{:.0}%)",
                l.min * 100.0,
                l.max * 100.0
            ),
        }
    }
}

/// Single composable component inside a `LocalMask`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MaskComponent {
    pub id: Uuid,
    #[serde(default)]
    pub op: MaskCombineOp,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub invert: bool,
    pub shape: MaskShape,
}

impl MaskComponent {
    pub fn new(op: MaskCombineOp, shape: MaskShape) -> Self {
        Self {
            id: Uuid::new_v4(),
            op,
            enabled: true,
            invert: false,
            shape,
        }
    }

    /// Clones this component with a fresh `Uuid`, optionally flipping `invert`.
    pub fn duplicate(&self, toggle_invert: bool) -> Self {
        let mut copy = self.clone();
        copy.id = Uuid::new_v4();
        if toggle_invert {
            copy.invert = !copy.invert;
        }
        copy
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        self.shape.validate()
    }
}

/// Per-mask local adjustment sliders (14 controls, all neutral at `0.0`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalAdjustments {
    // Tone
    pub exposure_ev: f32,
    pub contrast: f32,
    pub highlights: f32,
    pub shadows: f32,
    pub whites: f32,
    pub blacks: f32,
    // White Balance (working-linear relative)
    pub wb_temperature: f32,
    pub wb_tint: f32,
    // Presence & Detail
    pub texture: f32,
    pub clarity: f32,
    pub dehaze: f32,
    pub sharpening: f32,
    // Color
    pub vibrance: f32,
    pub saturation: f32,
}

impl LocalAdjustments {
    pub fn is_neutral(&self) -> bool {
        self.exposure_ev == 0.0
            && self.contrast == 0.0
            && self.highlights == 0.0
            && self.shadows == 0.0
            && self.whites == 0.0
            && self.blacks == 0.0
            && self.wb_temperature == 0.0
            && self.wb_tint == 0.0
            && self.texture == 0.0
            && self.clarity == 0.0
            && self.dehaze == 0.0
            && self.sharpening == 0.0
            && self.vibrance == 0.0
            && self.saturation == 0.0
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        validate_range("masks.exposure_ev", self.exposure_ev, EXPOSURE_MIN, EXPOSURE_MAX)?;
        validate_range("masks.contrast", self.contrast, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("masks.highlights", self.highlights, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("masks.shadows", self.shadows, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("masks.whites", self.whites, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("masks.blacks", self.blacks, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("masks.wb_temperature", self.wb_temperature, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("masks.wb_tint", self.wb_tint, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("masks.texture", self.texture, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("masks.clarity", self.clarity, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("masks.dehaze", self.dehaze, SLIDER_MIN, SLIDER_MAX)?;
        validate_range(
            "masks.sharpening",
            self.sharpening,
            SHARP_AMOUNT_MIN,
            SHARP_AMOUNT_MAX,
        )?;
        validate_range("masks.vibrance", self.vibrance, SLIDER_MIN, SLIDER_MAX)?;
        validate_range("masks.saturation", self.saturation, SLIDER_MIN, SLIDER_MAX)?;
        Ok(())
    }
}

/// One local adjustment mask with a flat list of composable components and
/// local sliders. Never overwritten by Step 3/5 Presets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalMask {
    pub id: Uuid,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub invert: bool,
    #[serde(
        default = "default_mask_opacity",
        skip_serializing_if = "is_default_mask_opacity"
    )]
    pub opacity: f32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<MaskComponent>,
    #[serde(default, skip_serializing_if = "LocalAdjustments::is_neutral")]
    pub adjustments: LocalAdjustments,
}

impl Default for LocalMask {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            name: "Mask".to_string(),
            enabled: true,
            invert: false,
            opacity: DEFAULT_MASK_OPACITY,
            components: Vec::new(),
            adjustments: LocalAdjustments::default(),
        }
    }
}

impl LocalMask {
    pub fn new(name: impl Into<String>, first_shape: MaskShape) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            enabled: true,
            invert: false,
            opacity: DEFAULT_MASK_OPACITY,
            components: vec![MaskComponent::new(MaskCombineOp::Add, first_shape)],
            adjustments: LocalAdjustments::default(),
        }
    }

    /// Clones this mask with a new name and fresh `Uuid`s on the mask and all
    /// of its components, preserving opacity, enabled state, and local
    /// adjustments. Optionally toggles `invert`.
    pub fn duplicate(&self, name: impl Into<String>, toggle_invert: bool) -> Self {
        let mut copy = self.clone();
        copy.id = Uuid::new_v4();
        copy.name = name.into();
        if toggle_invert {
            copy.invert = !copy.invert;
        }
        for comp in &mut copy.components {
            comp.id = Uuid::new_v4();
        }
        copy
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        if self.name.trim().is_empty() {
            return Err(SidecarError::Invalid(
                "mask name must not be empty".to_string(),
            ));
        }
        validate_range("masks.opacity", self.opacity, MASK_OPACITY_MIN, MASK_OPACITY_MAX)?;
        if self.components.len() > MAX_MASK_COMPONENTS {
            return Err(SidecarError::Invalid(format!(
                "mask exceeds maximum {MAX_MASK_COMPONENTS} components"
            )));
        }
        for comp in &self.components {
            comp.validate()?;
        }
        self.adjustments.validate()?;
        Ok(())
    }
}

/// Step 4 — Local Adjustments / Masks container.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MasksState {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<LocalMask>,
}

impl MasksState {
    pub fn is_neutral(&self) -> bool {
        self.items.is_empty()
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        if self.items.len() > MAX_MASKS {
            return Err(SidecarError::Invalid(format!(
                "edit exceeds maximum {MAX_MASKS} masks"
            )));
        }
        for mask in &self.items {
            mask.validate()?;
        }
        Ok(())
    }

    /// Generates `"mask1"`, `"mask2"`, `"mask3"`, … always one higher than the
    /// current highest `mask<N>` number.
    pub fn next_mask_name(&self) -> String {
        let highest = self
            .items
            .iter()
            .filter_map(|m| {
                let suffix = m.name.strip_prefix("mask")?;
                if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                suffix.parse::<usize>().ok()
            })
            .max()
            .unwrap_or(0);
        format!("mask{}", highest.saturating_add(1))
    }

    /// Derives a unique name for a duplicated (or duplicated & inverted) mask.
    pub fn next_duplicate_name(&self, source_name: &str, inverted: bool) -> String {
        let base = if inverted {
            format!("{source_name} (inv)")
        } else {
            format!("{source_name} copy")
        };
        if !self.items.iter().any(|m| m.name == base) {
            return base;
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{base} {n}");
            if !self.items.iter().any(|m| m.name == candidate) {
                return candidate;
            }
            n += 1;
        }
    }
}

/// Composite per-edit parameters grouped by workflow step.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdjustmentState {
    #[serde(skip_serializing_if = "TechnicalState::is_neutral")]
    pub technical: TechnicalState,
    #[serde(skip_serializing_if = "NormalizationState::is_neutral")]
    pub normalization: NormalizationState,
    #[serde(skip_serializing_if = "ColorGradingState::is_neutral")]
    pub color: ColorGradingState,
    #[serde(skip_serializing_if = "MasksState::is_neutral")]
    pub masks: MasksState,
    #[serde(skip_serializing_if = "EffectsState::is_neutral")]
    pub effects: EffectsState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<AppliedPreset>,
}

/// Selects which Develop step components are copied during Library Paste
/// Adjustments (`Ctrl+V` / `Ctrl+Shift+V`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdjustmentPasteMask {
    pub lens: bool,
    pub crop: bool,
    pub spots: bool,
    pub negative: bool,
    pub wb_and_profile: bool,
    pub exposure_and_tone: bool,
    pub color_and_preset: bool,
    pub masks: bool,
    pub effects: bool,
}

impl Default for AdjustmentPasteMask {
    fn default() -> Self {
        Self {
            lens: true,
            crop: false,
            spots: false,
            negative: true,
            wb_and_profile: true,
            exposure_and_tone: true,
            color_and_preset: true,
            masks: false,
            effects: true,
        }
    }
}

impl AdjustmentPasteMask {
    pub const fn all() -> Self {
        Self {
            lens: true,
            crop: true,
            spots: true,
            negative: true,
            wb_and_profile: true,
            exposure_and_tone: true,
            color_and_preset: true,
            masks: true,
            effects: true,
        }
    }

    pub const fn any_selected(self) -> bool {
        self.lens
            || self.crop
            || self.spots
            || self.negative
            || self.wb_and_profile
            || self.exposure_and_tone
            || self.color_and_preset
            || self.masks
            || self.effects
    }
}

impl AdjustmentState {
    pub fn is_neutral(&self) -> bool {
        self.technical.is_neutral()
            && self.normalization.is_neutral()
            && self.color.is_neutral()
            && self.masks.is_neutral()
            && self.effects.is_neutral()
            && self.preset.is_none()
    }

    /// Deterministic 64-bit content fingerprint (FNV-1a over canonical TOML)
    /// used to validate cached rendered edit thumbnails in `index.sqlite3`.
    /// Returns `0` when neutral and a non-zero `i64` for any non-neutral state.
    pub fn fingerprint_hash(&self) -> i64 {
        if self.is_neutral() {
            return 0;
        }
        let serialized = toml::to_string(self).unwrap_or_default();
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in serialized.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        if hash == 0 {
            1
        } else {
            hash as i64
        }
    }

    /// True when the image renders in Monochrome mode, either via Step 2's
    /// `Color | Monochrome` toggle or via a monochrome creative preset / Step 3 flag.
    pub fn effective_monochrome(&self) -> bool {
        self.normalization.monochrome
            || self.color.monochrome
            || self.preset_enforces_monochrome()
    }

    /// True when the currently applied Step 3/5 preset enforces Monochrome.
    pub fn preset_enforces_monochrome(&self) -> bool {
        self.preset.as_ref().is_some_and(|p| p.color.monochrome)
    }

    /// Returns `true` when every step matches neutral except Step 2 matching
    /// the camera's configured default `(ColorProfile, WbRange)` baseline.
    pub fn is_neutral_for_camera_default(
        &self,
        camera_default: Option<(ColorProfile, WbRange)>,
    ) -> bool {
        let baseline = NormalizationState::from_camera_default_opt(camera_default);
        self.technical.is_neutral()
            && self.normalization == baseline
            && self.color.is_neutral()
            && self.masks.is_neutral()
            && self.effects.is_neutral()
            && self.preset.is_none()
    }

    /// Returns the adjustment snapshot to persist into a `.lowlab` sidecar:
    /// photos reset back to their camera-default baseline serialize as neutral
    /// (clearing `"Edited"` in Library), whereas any edited photo materializes
    /// its active `(color_profile, wb_range)` so changing camera defaults later
    /// never alters past edits.
    pub fn for_sidecar_save(
        &self,
        camera_default: Option<(ColorProfile, WbRange)>,
    ) -> AdjustmentState {
        if self.is_neutral_for_camera_default(camera_default) {
            AdjustmentState::default()
        } else {
            self.clone()
        }
    }

    /// Replaces every component enabled in `mask` with a clone from `source`,
    /// leaving unchecked components untouched. Pasted local masks receive fresh
    /// `Uuid`s so target images never alias mask or component identities.
    pub fn apply_paste(&mut self, source: &AdjustmentState, mask: AdjustmentPasteMask) {
        if mask.lens {
            self.technical.lens = source.technical.lens.clone();
        }
        if mask.crop {
            self.technical.crop = source.technical.crop.clone();
        }
        if mask.spots {
            self.technical.spots = source.technical.spots.clone();
        }
        if mask.negative {
            self.technical.negative = source.technical.negative.clone();
        }
        if mask.wb_and_profile {
            self.normalization.wb_custom_mul = source.normalization.wb_custom_mul;
            self.normalization.wb_temperature = source.normalization.wb_temperature;
            self.normalization.wb_tint = source.normalization.wb_tint;
            self.normalization.wb_range = source.normalization.wb_range;
            self.normalization.color_profile = source.normalization.color_profile;
            self.normalization.color_profile_explicit = source.normalization.color_profile_explicit;
            self.normalization.monochrome = source.normalization.monochrome;
        }
        if mask.exposure_and_tone {
            self.normalization.exposure_ev = source.normalization.exposure_ev;
            self.normalization.contrast = source.normalization.contrast;
            self.normalization.highlights = source.normalization.highlights;
            self.normalization.shadows = source.normalization.shadows;
            self.normalization.whites = source.normalization.whites;
            self.normalization.blacks = source.normalization.blacks;
            self.normalization.texture = source.normalization.texture;
            self.normalization.clarity = source.normalization.clarity;
            self.normalization.dehaze = source.normalization.dehaze;
        }
        if mask.color_and_preset {
            self.color = source.color.clone();
            self.preset = source.preset.clone();
        }
        if mask.masks {
            self.masks = clone_masks_with_fresh_ids(&source.masks);
        }
        if mask.effects {
            self.effects = source.effects.clone();
        }
    }

    /// Replaces only the frozen Step 3/5 preset snapshot, keeping all per-photo
    /// normalization, geometry, masks, and user slider corrections intact.
    pub fn apply_preset_snapshot(&mut self, preset: Option<AppliedPreset>) {
        self.preset = preset;
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        self.technical.validate()?;
        self.normalization.validate()?;
        self.color.validate()?;
        self.masks.validate()?;
        self.effects.validate()?;
        if let Some(preset) = self.preset.as_ref() {
            preset.validate()?;
        }
        Ok(())
    }
}

fn clone_masks_with_fresh_ids(source: &MasksState) -> MasksState {
    let items = source
        .items
        .iter()
        .map(|mask| {
            let mut copy = mask.clone();
            copy.id = Uuid::new_v4();
            for comp in &mut copy.components {
                comp.id = Uuid::new_v4();
            }
            copy
        })
        .collect();
    MasksState { items }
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

/// Compact, egui-free summary of one Virtual Edit carried across `ThumbWorker`,
/// `LibraryIndex`, `LibraryState`, and `ExportWorkspace`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualEditSummary {
    pub id: Uuid,
    pub name: String,
    pub is_active: bool,
    pub is_edited: bool,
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

/// Non-destructive per-image GPS coordinate override stored in global sidecar
/// metadata (`schema_version = 1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum GpsOverride {
    Set {
        latitude: f64,
        longitude: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        altitude: Option<f64>,
    },
    Cleared,
}

impl GpsOverride {
    pub fn from_coords(coords: GpsCoordinates) -> Self {
        Self::Set {
            latitude: coords.latitude,
            longitude: coords.longitude,
            altitude: coords.altitude,
        }
    }

    pub fn coordinates(&self) -> Option<GpsCoordinates> {
        match *self {
            Self::Set {
                latitude,
                longitude,
                altitude,
            } => Some(GpsCoordinates {
                latitude,
                longitude,
                altitude,
            }),
            Self::Cleared => None,
        }
    }

    pub fn validate(&self) -> Result<(), SidecarError> {
        if let Some(coords) = self.coordinates() {
            coords.validate().map_err(SidecarError::Invalid)?;
        }
        Ok(())
    }
}

/// Resolves the effective GPS coordinates for an image from its embedded
/// EXIF/LibRaw GPS and its optional non-destructive sidecar override.
pub fn resolve_effective_gps(
    embedded: Option<GpsCoordinates>,
    gps_override: Option<&GpsOverride>,
) -> Option<GpsCoordinates> {
    match gps_override {
        Some(GpsOverride::Set {
            latitude,
            longitude,
            altitude,
        }) => Some(GpsCoordinates {
            latitude: *latitude,
            longitude: *longitude,
            altitude: *altitude,
        }),
        Some(GpsOverride::Cleared) => None,
        None => embedded,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SidecarMetadata {
    /// `None` means use an embedded rating when available; `Some(0)` means
    /// explicitly unrated; `Some(1..=5)` is the user's rating.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating_override: Option<u8>,
    #[serde(default, skip_serializing_if = "is_default_cull")]
    pub cull_flag: CullFlag,
    /// `None` inherits embedded EXIF/LibRaw GPS; `Some(Set { .. })` overrides
    /// coordinates; `Some(Cleared)` strips GPS non-destructively.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gps_override: Option<GpsOverride>,
    /// Optional user-created Image Group identifier shared across grouped
    /// images (ADR-0003).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<Uuid>,
    /// True when this image is the designated Group Cover for `group_id`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub group_cover: bool,
    /// Flat, case-insensitively unique keywords/tags for this photo.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl SidecarMetadata {
    /// Normalizes whitespace, removes empty/overlong entries, deduplicates
    /// case-insensitively (preserving first display casing), and caps length.
    pub fn normalize_tags(&mut self) {
        let mut seen = std::collections::HashSet::with_capacity(self.tags.len());
        let mut clean = Vec::with_capacity(self.tags.len().min(MAX_TAGS_PER_IMAGE));
        for raw in std::mem::take(&mut self.tags) {
            let Ok(normalized) = normalize_tag(&raw) else {
                continue;
            };
            let lower = normalized.to_lowercase();
            if seen.insert(lower) {
                clean.push(normalized);
                if clean.len() >= MAX_TAGS_PER_IMAGE {
                    break;
                }
            }
        }
        self.tags = clean;
    }
}

fn is_default_cull(flag: &CullFlag) -> bool {
    *flag == CullFlag::None
}

fn is_false(value: &bool) -> bool {
    !*value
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

    pub fn active_edit_name(&self) -> &str {
        self.active_edit()
            .map(|edit| edit.name.as_str())
            .unwrap_or("Default")
    }

    /// True when **any** Virtual Edit on this photo contains non-neutral
    /// develop adjustments (technical, normalization, color grading, masks,
    /// effects, or an applied preset). Ratings and cull flags alone do not
    /// count.
    pub fn has_edits(&self) -> bool {
        self.edits
            .iter()
            .any(|edit| !edit.adjustments.is_neutral())
    }

    /// True when the **active** Virtual Edit contains non-neutral develop
    /// adjustments.
    pub fn has_active_edits(&self) -> bool {
        self.active_edit()
            .is_some_and(|edit| !edit.adjustments.is_neutral())
    }

    /// Returns `(active_edit_id, active_edit_is_edited, active_edit_hash)` for
    /// rendered edit-thumbnail cache lookup in `index.sqlite3`.
    pub fn active_edit_fingerprint(&self) -> (Uuid, bool, i64) {
        match self.active_edit() {
            Some(edit) => {
                let edited = !edit.adjustments.is_neutral();
                let hash = if edited {
                    edit.adjustments.fingerprint_hash()
                } else {
                    0
                };
                (edit.id, edited, hash)
            }
            None => (self.active_edit_id, false, 0),
        }
    }

    /// Builds lightweight per-edit summaries in sidecar order for Library
    /// badges, popovers, SQLite index caching, and Export selection.
    pub fn edit_summaries(&self) -> Vec<VirtualEditSummary> {
        self.edits
            .iter()
            .map(|edit| VirtualEditSummary {
                id: edit.id,
                name: edit.name.clone(),
                is_active: edit.id == self.active_edit_id,
                is_edited: !edit.adjustments.is_neutral(),
            })
            .collect()
    }

    /// Returns `true` when any Virtual Edit (optionally excluding `excluding`)
    /// already uses `candidate` (trimmed, case-insensitive).
    pub fn has_edit_name(&self, candidate: &str, excluding: Option<Uuid>) -> bool {
        let trimmed = candidate.trim();
        self.edits.iter().any(|edit| {
            excluding != Some(edit.id) && edit.name.trim().eq_ignore_ascii_case(trimmed)
        })
    }

    /// Picks the next unique `"Edit N"` name (starting at `"Edit 2"`).
    pub fn next_blank_edit_name(&self) -> String {
        let mut n = self.edits.len().saturating_add(1).max(2);
        loop {
            let candidate = format!("Edit {n}");
            if !self.has_edit_name(&candidate, None) {
                return candidate;
            }
            n = n.saturating_add(1);
        }
    }

    /// Picks a unique duplicate name (`"<base> copy"`, `"<base> copy 2"`, …)
    /// without stacking `"copy copy"`.
    pub fn next_duplicate_edit_name(&self, source_name: &str) -> String {
        let base = strip_copy_suffix(source_name);
        let first = truncate_with_suffix(base, " copy", 128);
        if !self.has_edit_name(&first, None) {
            return first;
        }
        let mut n = 2usize;
        loop {
            let suffix = format!(" copy {n}");
            let candidate = truncate_with_suffix(base, &suffix, 128);
            if !self.has_edit_name(&candidate, None) {
                return candidate;
            }
            n = n.saturating_add(1);
        }
    }

    /// Validates `preferred` and returns it unchanged if unique, or appends
    /// `" 2"`, `" 3"`, … (case-insensitive uniqueness) for batch creation.
    pub fn unique_edit_name(&self, preferred: &str) -> Result<String, SidecarError> {
        let base = valid_name(preferred.to_string())?;
        if !self.has_edit_name(&base, None) {
            return Ok(base);
        }
        let mut n = 2usize;
        loop {
            let suffix = format!(" {n}");
            let candidate = truncate_with_suffix(&base, &suffix, 128);
            if !self.has_edit_name(&candidate, None) {
                return Ok(candidate);
            }
            n = n.saturating_add(1);
        }
    }

    pub fn select_edit(&mut self, id: Uuid) -> Result<(), SidecarError> {
        if !self.edits.iter().any(|edit| edit.id == id) {
            return Err(SidecarError::Invalid("edit ID does not exist".to_string()));
        }
        self.active_edit_id = id;
        Ok(())
    }

    /// Wraps to the previous (`delta < 0`) or next (`delta > 0`) Virtual Edit.
    /// Returns the newly active `Uuid`, or `None` when fewer than 2 edits exist.
    pub fn cycle_edit(&mut self, delta: isize) -> Option<Uuid> {
        let len = self.edits.len();
        if len <= 1 || delta == 0 {
            return None;
        }
        let current = self
            .edits
            .iter()
            .position(|edit| edit.id == self.active_edit_id)
            .unwrap_or(0);
        let len_isize = isize::try_from(len).ok()?;
        let next = (current as isize + delta).rem_euclid(len_isize) as usize;
        let next_id = self.edits[next].id;
        self.active_edit_id = next_id;
        Some(next_id)
    }

    pub fn create_edit(&mut self, name: impl Into<String>) -> Result<Uuid, SidecarError> {
        let name = valid_name(name.into())?;
        if self.has_edit_name(&name, None) {
            return Err(SidecarError::Invalid(
                "an edit with this name already exists".to_string(),
            ));
        }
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
        let source_name = self
            .active_edit()
            .map(|edit| edit.name.clone())
            .ok_or_else(|| SidecarError::Invalid("active edit is missing".to_string()))?;
        let name = self.next_duplicate_edit_name(&source_name);
        self.duplicate_active_with_name(name)
    }

    pub fn duplicate_active_with_name(
        &mut self,
        name: impl Into<String>,
    ) -> Result<Uuid, SidecarError> {
        let name = valid_name(name.into())?;
        if self.has_edit_name(&name, None) {
            return Err(SidecarError::Invalid(
                "an edit with this name already exists".to_string(),
            ));
        }
        let mut duplicate = self
            .active_edit()
            .cloned()
            .ok_or_else(|| SidecarError::Invalid("active edit is missing".to_string()))?;
        duplicate.id = Uuid::new_v4();
        duplicate.name = name;
        if !duplicate.adjustments.masks.is_neutral() {
            duplicate.adjustments.masks =
                clone_masks_with_fresh_ids(&duplicate.adjustments.masks);
        }
        let id = duplicate.id;
        self.edits.push(duplicate);
        self.active_edit_id = id;
        Ok(id)
    }

    pub fn rename_edit(&mut self, id: Uuid, name: impl Into<String>) -> Result<(), SidecarError> {
        let name = valid_name(name.into())?;
        if !self.edits.iter().any(|edit| edit.id == id) {
            return Err(SidecarError::Invalid("edit ID does not exist".to_string()));
        }
        if self.has_edit_name(&name, Some(id)) {
            return Err(SidecarError::Invalid(
                "an edit with this name already exists".to_string(),
            ));
        }
        if let Some(edit) = self.edits.iter_mut().find(|edit| edit.id == id) {
            edit.name = name;
        }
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

    pub fn set_gps_override(&mut self, gps: Option<GpsOverride>) -> Result<(), SidecarError> {
        if let Some(ref value) = gps {
            value.validate()?;
        }
        self.metadata.gps_override = gps;
        Ok(())
    }

    pub fn set_group(&mut self, group_id: Option<Uuid>, group_cover: bool) {
        self.metadata.group_id = group_id;
        self.metadata.group_cover = group_id.is_some() && group_cover;
    }

    /// Adds a normalized tag if not already present (case-insensitive).
    /// Returns `Ok(true)` when added, `Ok(false)` when already present.
    pub fn add_tag(&mut self, raw: &str) -> Result<bool, SidecarError> {
        let normalized = normalize_tag(raw)?;
        let lower = normalized.to_lowercase();
        if self
            .metadata
            .tags
            .iter()
            .any(|existing| existing.to_lowercase() == lower)
        {
            return Ok(false);
        }
        if self.metadata.tags.len() >= MAX_TAGS_PER_IMAGE {
            return Err(SidecarError::Invalid(format!(
                "an image can have at most {MAX_TAGS_PER_IMAGE} tags"
            )));
        }
        self.metadata.tags.push(normalized);
        Ok(true)
    }

    /// Removes a tag matching `raw` case-insensitively. Returns `true` when
    /// a tag was removed.
    pub fn remove_tag(&mut self, raw: &str) -> bool {
        let Ok(normalized) = normalize_tag(raw) else {
            return false;
        };
        let lower = normalized.to_lowercase();
        let before = self.metadata.tags.len();
        self.metadata
            .tags
            .retain(|existing| existing.to_lowercase() != lower);
        self.metadata.tags.len() != before
    }

    /// Resets the active virtual edit's develop adjustments back to neutral
    /// while preserving global metadata (rating, cull flag, GPS, and group).
    pub fn reset_active_edits(&mut self) {
        if let Some(edit) = self.active_edit_mut() {
            edit.adjustments = AdjustmentState::default();
        }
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
        if let Some(ref gps) = self.metadata.gps_override {
            gps.validate()?;
        }
        if self.metadata.group_cover && self.metadata.group_id.is_none() {
            return Err(SidecarError::Invalid(
                "group_cover cannot be true without group_id".to_string(),
            ));
        }
        if self.metadata.tags.len() > MAX_TAGS_PER_IMAGE {
            return Err(SidecarError::Invalid(format!(
                "an image can have at most {MAX_TAGS_PER_IMAGE} tags"
            )));
        }
        let mut seen_tags = std::collections::HashSet::with_capacity(self.metadata.tags.len());
        for tag in &self.metadata.tags {
            let normalized = normalize_tag(tag)?;
            if normalized != *tag {
                return Err(SidecarError::Invalid(
                    "tags must be trimmed and normalized".to_string(),
                ));
            }
            if !seen_tags.insert(normalized.to_lowercase()) {
                return Err(SidecarError::Invalid(
                    "duplicate tag in sidecar metadata".to_string(),
                ));
            }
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
    sidecar.metadata.normalize_tags();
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

fn strip_copy_suffix(name: &str) -> &str {
    let trimmed = name.trim();
    if let Some(prefix) = trimmed.strip_suffix(" copy") {
        let p = prefix.trim_end();
        if !p.is_empty() {
            return p;
        }
    }
    if let Some((prefix, tail)) = trimmed.rsplit_once(" copy ") {
        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            let p = prefix.trim_end();
            if !p.is_empty() {
                return p;
            }
        }
    }
    trimmed
}

fn truncate_with_suffix(base: &str, suffix: &str, max_chars: usize) -> String {
    let suffix_len = suffix.chars().count();
    let max_base = max_chars.saturating_sub(suffix_len);
    let truncated_base: String = base.chars().take(max_base).collect();
    format!("{}{suffix}", truncated_base.trim_end())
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
                ..NormalizationState::default()
            },
            color: ColorGradingState {
                vibrance: 35.0,
                saturation: -15.0,
                ..ColorGradingState::default()
            },
            ..AdjustmentState::default()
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
            negative: NegativeInversionState {
                enabled: true,
                film_type: FilmType::ColorNegative,
                film_base_rgb: Some([0.82, 0.41, 0.19]),
                d_min: 0.05,
                d_max: 2.1,
                gamma: 1.15,
            },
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

    #[test]
    fn round_trips_phase3_color_effects_full_spectrum_and_frozen_preset() {
        let neutral = ImageSidecar::new();
        let neutral_toml = toml::to_string_pretty(&neutral).unwrap();
        assert!(!neutral_toml.contains("effects"));
        assert!(!neutral_toml.contains("preset"));
        assert!(!neutral_toml.contains("wb_custom_mul"));
        assert!(!neutral_toml.contains("color_profile"));

        let directory = temp_dir();
        let path = directory.join("phase3.NEF.lowlab");
        let mut sidecar = ImageSidecar::new();
        let adjustments = AdjustmentState {
            technical: TechnicalState::default(),
            normalization: NormalizationState {
                wb_custom_mul: Some([0.35, 1.0, 2.4]),
                wb_range: WbRange::Wide,
                color_profile: ColorProfile::RawSensorIdentity,
                ..NormalizationState::default()
            },
            color: ColorGradingState {
                monochrome: false,
                vibrance: 12.0,
                saturation: -5.0,
                channel_mixer: ChannelMixerState::rb_swap(),
                hsl: HslState {
                    red: HslBand {
                        hue: 15.0,
                        saturation: 20.0,
                        luminance: -10.0,
                    },
                    blue: HslBand {
                        hue: -12.0,
                        saturation: 30.0,
                        luminance: 8.0,
                    },
                    ..HslState::default()
                },
                split_toning: SplitToningState {
                    shadows: ToneTint {
                        hue: 215.0,
                        saturation: 25.0,
                    },
                    midtones: ToneTint::default(),
                    highlights: ToneTint {
                        hue: 42.0,
                        saturation: 18.0,
                    },
                    balance: -15.0,
                },
                curves: CurvesState {
                    master: ToneCurve {
                        points: vec![[0.0, 0.04], [0.25, 0.2], [0.75, 0.82], [1.0, 0.96]],
                    },
                    ..CurvesState::default()
                },
            },
            effects: EffectsState {
                sharpening: SharpeningState {
                    amount: 55.0,
                    radius: 1.2,
                    masking: 35.0,
                },
                grain: GrainState {
                    amount: 22.0,
                    size: 40.0,
                    roughness: 60.0,
                },
                vignette: VignetteState {
                    amount: -30.0,
                    midpoint: 45.0,
                    roundness: 15.0,
                    feather: 65.0,
                },
            },
            masks: MasksState::default(),
            preset: Some(AppliedPreset {
                id: "builtin:warm-film".to_string(),
                name: "Warm Film".to_string(),
                color: ColorGradingState {
                    vibrance: 10.0,
                    ..ColorGradingState::default()
                },
                effects: EffectsState {
                    grain: GrainState {
                        amount: 15.0,
                        ..GrainState::default()
                    },
                    ..EffectsState::default()
                },
            }),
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
    fn rejects_invalid_phase3_and_wb_parameters() {
        let mut bad_wb = AdjustmentState::default();
        bad_wb.normalization.wb_custom_mul = Some([0.0, 1.0, 1.0]);
        assert!(bad_wb.validate().is_err());

        let mut bad_mixer = AdjustmentState::default();
        bad_mixer.color.channel_mixer.red[0] = 250.0;
        assert!(bad_mixer.validate().is_err());

        let mut bad_curve_order = AdjustmentState::default();
        bad_curve_order.color.curves.master.points = vec![[0.0, 0.0], [0.6, 0.5], [0.4, 0.6], [1.0, 1.0]];
        assert!(bad_curve_order.validate().is_err());

        let mut bad_curve_endpoints = AdjustmentState::default();
        bad_curve_endpoints.color.curves.red.points = vec![[0.1, 0.1], [1.0, 1.0]];
        assert!(bad_curve_endpoints.validate().is_err());

        let mut bad_sharp = AdjustmentState::default();
        bad_sharp.effects.sharpening.radius = 5.0;
        assert!(bad_sharp.validate().is_err());

        let bad_preset = AdjustmentState {
            preset: Some(AppliedPreset {
                id: "  ".to_string(),
                name: "Broken".to_string(),
                color: ColorGradingState::default(),
                effects: EffectsState::default(),
            }),
            ..AdjustmentState::default()
        };
        assert!(bad_preset.validate().is_err());
    }

    #[test]
    fn round_trips_phase5_masks_state_and_validates_bounds() {
        let directory = temp_dir();
        let path = directory.join("shot.NEF");
        let mut sidecar = ImageSidecar::new();

        let mut sky_mask = LocalMask::new(
            "Sky",
            MaskShape::LinearGradient(LinearGradientMask {
                start_x: 0.5,
                start_y: 0.1,
                end_x: 0.5,
                end_y: 0.55,
            }),
        );
        sky_mask.components.push(MaskComponent::new(
            MaskCombineOp::Subtract,
            MaskShape::Brush(BrushMask {
                strokes: vec![BrushStroke {
                    erase: false,
                    radius: 0.05,
                    feather: 40.0,
                    flow: 85.0,
                    points: vec![[0.4, 0.3], [0.45, 0.32], [0.5, 0.31]],
                }],
            }),
        ));
        sky_mask.components.push(MaskComponent::new(
            MaskCombineOp::Intersect,
            MaskShape::LuminanceRange(LuminanceRangeMask {
                min: 0.55,
                max: 1.0,
                feather: 25.0,
            }),
        ));
        sky_mask.opacity = 80.0;
        sky_mask.adjustments = LocalAdjustments {
            exposure_ev: -0.75,
            contrast: 12.0,
            highlights: -35.0,
            shadows: 10.0,
            whites: -8.0,
            blacks: -4.0,
            wb_temperature: -18.0,
            wb_tint: 6.0,
            texture: 15.0,
            clarity: 22.0,
            dehaze: 30.0,
            sharpening: 25.0,
            vibrance: 14.0,
            saturation: 8.0,
        };

        let mut subject_mask = LocalMask::new(
            "Subject",
            MaskShape::RadialGradient(RadialGradientMask {
                center_x: 0.48,
                center_y: 0.52,
                radius_x: 0.25,
                radius_y: 0.18,
                angle_deg: -15.0,
                feather: 60.0,
            }),
        );
        subject_mask.invert = true;
        subject_mask.adjustments.exposure_ev = 0.4;

        let adjustments = AdjustmentState {
            masks: MasksState {
                items: vec![sky_mask, subject_mask],
            },
            ..AdjustmentState::default()
        };
        assert!(!adjustments.is_neutral());
        assert!(adjustments.validate().is_ok());

        sidecar.active_edit_mut().unwrap().adjustments = adjustments.clone();
        write_sidecar(&path, &sidecar).unwrap();

        let (loaded, exists) = read_sidecar(&path).unwrap();
        assert!(exists);
        assert_eq!(loaded.active_edit().unwrap().adjustments, adjustments);

        // Neutral edit must omit `[edits.adjustments.masks]` cleanly.
        let neutral_toml = toml::to_string(&ImageSidecar::new()).unwrap();
        assert!(!neutral_toml.contains("masks"));

        // Invalid mask parameters are rejected.
        let mut bad_luma = AdjustmentState::default();
        bad_luma.masks.items.push(LocalMask::new(
            "Bad Luma",
            MaskShape::LuminanceRange(LuminanceRangeMask {
                min: 0.8,
                max: 0.3,
                feather: 10.0,
            }),
        ));
        assert!(bad_luma.validate().is_err());

        let mut bad_radial = AdjustmentState::default();
        bad_radial.masks.items.push(LocalMask::new(
            "Bad Radial",
            MaskShape::RadialGradient(RadialGradientMask {
                radius_x: 0.0,
                ..RadialGradientMask::default()
            }),
        ));
        assert!(bad_radial.validate().is_err());

        let mut bad_local_sharp = AdjustmentState::default();
        let mut m = LocalMask::new("Bad Adj", MaskShape::LinearGradient(LinearGradientMask::default()));
        m.adjustments.sharpening = -5.0;
        bad_local_sharp.masks.items.push(m);
        assert!(bad_local_sharp.validate().is_err());

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn next_mask_name_uses_highest_plus_one() {
        let mut masks = MasksState::default();
        assert_eq!(masks.next_mask_name(), "mask1");

        let shape = || MaskShape::LinearGradient(LinearGradientMask::default());
        masks.items.push(LocalMask::new("mask1", shape()));
        assert_eq!(masks.next_mask_name(), "mask2");

        masks.items.push(LocalMask::new("mask2", shape()));
        masks.items.push(LocalMask::new("mask3", shape()));
        assert_eq!(masks.next_mask_name(), "mask4");

        // Deleting a middle mask still advances past the highest existing number.
        masks.items.remove(1);
        assert_eq!(masks.next_mask_name(), "mask4");

        // Deleting the highest mask lowers the current highest.
        masks.items.pop();
        assert_eq!(masks.next_mask_name(), "mask2");

        // Numeric ordering (mask10 > mask2) and non-matching names ignored.
        masks.items.push(LocalMask::new("Sky", shape()));
        masks.items.push(LocalMask::new("mask1 copy", shape()));
        assert_eq!(masks.next_mask_name(), "mask2");

        masks.items.push(LocalMask::new("mask2", shape()));
        masks.items.push(LocalMask::new("mask10", shape()));
        assert_eq!(masks.next_mask_name(), "mask11");
    }

    #[test]
    fn duplicate_mask_and_component_assign_fresh_ids_and_invert() {
        let mut orig = LocalMask::new(
            "mask1",
            MaskShape::RadialGradient(RadialGradientMask::default()),
        );
        orig.components.push(MaskComponent::new(
            MaskCombineOp::Subtract,
            MaskShape::Brush(BrushMask::default()),
        ));
        orig.opacity = 72.0;
        orig.adjustments.exposure_ev = 0.65;

        let mut masks = MasksState {
            items: vec![orig.clone()],
        };

        let copy_name = masks.next_duplicate_name(&orig.name, false);
        assert_eq!(copy_name, "mask1 copy");
        let copy = orig.duplicate(copy_name, false);
        assert_ne!(copy.id, orig.id);
        assert_eq!(copy.invert, orig.invert);
        assert_eq!(copy.opacity, orig.opacity);
        assert_eq!(copy.adjustments, orig.adjustments);
        assert_eq!(copy.components.len(), orig.components.len());
        for (a, b) in orig.components.iter().zip(copy.components.iter()) {
            assert_ne!(a.id, b.id);
            assert_eq!(a.op, b.op);
            assert_eq!(a.shape, b.shape);
        }
        masks.items.push(copy);
        assert_eq!(masks.next_duplicate_name(&orig.name, false), "mask1 copy 2");

        let inv_name = masks.next_duplicate_name(&orig.name, true);
        assert_eq!(inv_name, "mask1 (inv)");
        let inv_copy = orig.duplicate(inv_name, true);
        assert_ne!(inv_copy.id, orig.id);
        assert_eq!(inv_copy.invert, !orig.invert);
        assert_eq!(inv_copy.adjustments, orig.adjustments);
        masks.items.push(inv_copy);
        assert_eq!(masks.next_duplicate_name(&orig.name, true), "mask1 (inv) 2");

        let comp_orig = &orig.components[0];
        let comp_dup = comp_orig.duplicate(false);
        assert_ne!(comp_dup.id, comp_orig.id);
        assert_eq!(comp_dup.invert, comp_orig.invert);
        assert_eq!(comp_dup.shape, comp_orig.shape);

        let comp_inv = comp_orig.duplicate(true);
        assert_ne!(comp_inv.id, comp_orig.id);
        assert_eq!(comp_inv.invert, !comp_orig.invert);
    }

    #[test]
    fn has_edits_ignores_ratings_and_cull_flags_and_detects_adjustments() {
        let mut sidecar = ImageSidecar::new();
        assert!(!sidecar.has_edits());

        sidecar.set_rating_override(Some(5)).unwrap();
        sidecar.set_cull_flag(CullFlag::Green);
        assert!(
            !sidecar.has_edits(),
            "rating and cull flag metadata alone must not mark an image as edited"
        );

        sidecar.active_edit_mut().unwrap().adjustments.normalization.exposure_ev = 0.5;
        assert!(sidecar.has_edits());

        sidecar.active_edit_mut().unwrap().adjustments = AdjustmentState::default();
        assert!(!sidecar.has_edits());

        sidecar.active_edit_mut().unwrap().adjustments.preset = Some(AppliedPreset {
            id: "test".to_string(),
            name: "Test".to_string(),
            color: ColorGradingState::default(),
            effects: EffectsState::default(),
        });
        assert!(sidecar.has_edits());
    }

    #[test]
    fn round_trips_gps_override_set_cleared_and_omits_when_none() {
        let directory = temp_dir();
        let path = directory.join("geo.NEF.lowlab");

        let mut sidecar = ImageSidecar::new();
        write_sidecar(&path, &sidecar).unwrap();
        let raw_none = fs::read_to_string(&path).unwrap();
        assert!(!raw_none.contains("gps_override"));

        let coords = GpsCoordinates::new(48.2082, 16.3738, Some(171.5));
        sidecar
            .set_gps_override(Some(GpsOverride::from_coords(coords)))
            .unwrap();
        assert!(
            !sidecar.has_edits(),
            "GPS override alone must not mark Develop as edited"
        );
        write_sidecar(&path, &sidecar).unwrap();
        let (loaded, _) = read_sidecar(&path).unwrap();
        assert_eq!(
            loaded.metadata.gps_override,
            Some(GpsOverride::Set {
                latitude: 48.2082,
                longitude: 16.3738,
                altitude: Some(171.5),
            })
        );
        assert_eq!(
            resolve_effective_gps(None, loaded.metadata.gps_override.as_ref()),
            Some(coords)
        );

        sidecar.set_gps_override(Some(GpsOverride::Cleared)).unwrap();
        write_sidecar(&path, &sidecar).unwrap();
        let (loaded_cleared, _) = read_sidecar(&path).unwrap();
        assert_eq!(loaded_cleared.metadata.gps_override, Some(GpsOverride::Cleared));
        assert_eq!(
            resolve_effective_gps(Some(coords), loaded_cleared.metadata.gps_override.as_ref()),
            None
        );

        assert!(sidecar
            .set_gps_override(Some(GpsOverride::Set {
                latitude: 95.0,
                longitude: 0.0,
                altitude: None,
            }))
            .is_err());

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn group_metadata_round_trips_and_omits_when_ungrouped() {
        let directory = temp_dir();
        let path = directory.join("grouped.NEF.lowlab");
        let mut sidecar = ImageSidecar::new();
        let gid = Uuid::new_v4();
        sidecar.set_group(Some(gid), true);
        assert!(
            !sidecar.has_edits(),
            "grouping alone must not mark Develop as edited"
        );
        write_sidecar(&path, &sidecar).unwrap();

        let (loaded, exists) = read_sidecar(&path).unwrap();
        assert!(exists);
        assert_eq!(loaded.metadata.group_id, Some(gid));
        assert!(loaded.metadata.group_cover);

        sidecar.set_group(None, true);
        assert_eq!(sidecar.metadata.group_id, None);
        assert!(!sidecar.metadata.group_cover);
        write_sidecar(&path, &sidecar).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("group_id"));
        assert!(!raw.contains("group_cover"));

        let mut invalid = ImageSidecar::new();
        invalid.metadata.group_cover = true;
        assert!(invalid.validate().is_err());

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn adjustment_paste_respects_mask_and_mints_fresh_mask_ids() {
        let mut source = AdjustmentState::default();
        source.technical.lens.enabled = true;
        source.technical.crop.left = 0.1;
        source.technical.spots.push(BlemishSpot {
            x: 0.5,
            y: 0.5,
            radius: 0.02,
            feather: DEFAULT_SPOT_FEATHER,
            opacity: DEFAULT_SPOT_OPACITY,
            mode: BlemishMode::Heal,
            source_x: None,
            source_y: None,
        });
        source.normalization.exposure_ev = 1.25;
        source.color.vibrance = 30.0;
        source.effects.grain.amount = 22.0;
        let source_mask = LocalMask::new(
            "mask1",
            MaskShape::LinearGradient(LinearGradientMask {
                start_x: 0.5,
                start_y: 0.0,
                end_x: 0.5,
                end_y: 0.5,
            }),
        );
        let original_mask_id = source_mask.id;
        let original_comp_id = source_mask.components[0].id;
        source.masks.items.push(source_mask);

        // Default mask: copies lens, normalization, color+preset, effects; skips crop, spots, masks.
        let mut target = AdjustmentState::default();
        target.technical.crop.right = 0.8;
        target.apply_paste(&source, AdjustmentPasteMask::default());
        assert!(target.technical.lens.enabled);
        assert_eq!(target.technical.crop.right, 0.8);
        assert_eq!(target.technical.crop.left, 0.0);
        assert!(target.technical.spots.is_empty());
        assert_eq!(target.normalization.exposure_ev, 1.25);
        assert_eq!(target.color.vibrance, 30.0);
        assert_eq!(target.effects.grain.amount, 22.0);
        assert!(target.masks.items.is_empty());

        // Full mask: copies crop, spots, and masks with brand-new UUIDs.
        target.apply_paste(&source, AdjustmentPasteMask::all());
        assert_eq!(target.technical.crop.left, 0.1);
        assert_eq!(target.technical.spots.len(), 1);
        assert_eq!(target.masks.items.len(), 1);
        assert_ne!(target.masks.items[0].id, original_mask_id);
        assert_ne!(target.masks.items[0].components[0].id, original_comp_id);
    }

    #[test]
    fn reset_active_edits_preserves_global_metadata() {
        let mut sidecar = ImageSidecar::new();
        let gid = Uuid::new_v4();
        sidecar.set_rating_override(Some(5)).unwrap();
        sidecar.set_cull_flag(CullFlag::Green);
        sidecar.set_group(Some(gid), true);
        sidecar.active_edit_mut().unwrap().adjustments.normalization.exposure_ev = 1.5;
        assert!(sidecar.has_edits());

        sidecar.reset_active_edits();
        assert!(!sidecar.has_edits());
        assert_eq!(sidecar.metadata.rating_override, Some(5));
        assert_eq!(sidecar.metadata.cull_flag, CullFlag::Green);
        assert_eq!(sidecar.metadata.group_id, Some(gid));
        assert!(sidecar.metadata.group_cover);
    }

    #[test]
    fn paste_step2_splits_wb_profile_from_exposure_and_tone() {
        let mut source = AdjustmentState::default();
        source.normalization.color_profile = ColorProfile::RawSensorIdentity;
        source.normalization.wb_range = WbRange::Wide;
        source.normalization.wb_custom_mul = Some([0.2, 1.0, 2.2]);
        source.normalization.wb_temperature = 15.0;
        source.normalization.wb_tint = -10.0;
        source.normalization.exposure_ev = 1.5;
        source.normalization.contrast = 25.0;
        source.normalization.dehaze = 12.0;

        let mut target = AdjustmentState::default();
        target.normalization.exposure_ev = -0.5;
        target.normalization.highlights = -20.0;

        let wb_only = AdjustmentPasteMask {
            lens: false,
            crop: false,
            spots: false,
            negative: false,
            wb_and_profile: true,
            exposure_and_tone: false,
            color_and_preset: false,
            masks: false,
            effects: false,
        };
        target.apply_paste(&source, wb_only);
        assert_eq!(target.normalization.color_profile, ColorProfile::RawSensorIdentity);
        assert_eq!(target.normalization.wb_range, WbRange::Wide);
        assert_eq!(target.normalization.wb_custom_mul, Some([0.2, 1.0, 2.2]));
        assert_eq!(target.normalization.wb_temperature, 15.0);
        assert_eq!(target.normalization.wb_tint, -10.0);
        assert_eq!(target.normalization.exposure_ev, -0.5);
        assert_eq!(target.normalization.highlights, -20.0);
        assert_eq!(target.normalization.contrast, 0.0);

        let exp_only = AdjustmentPasteMask {
            wb_and_profile: false,
            exposure_and_tone: true,
            ..wb_only
        };
        let mut target2 = AdjustmentState::default();
        target2.normalization.wb_temperature = -30.0;
        target2.apply_paste(&source, exp_only);
        assert_eq!(target2.normalization.wb_temperature, -30.0);
        assert_eq!(target2.normalization.color_profile, ColorProfile::CameraDefault);
        assert_eq!(target2.normalization.exposure_ev, 1.5);
        assert_eq!(target2.normalization.contrast, 25.0);
        assert_eq!(target2.normalization.dehaze, 12.0);
    }

    #[test]
    fn color_profile_explicit_and_camera_default_save_semantics() {
        let directory = temp_dir();
        let path = directory.join("hotmirror.NEF.lowlab");
        let cam_default = Some((ColorProfile::RawSensorIdentity, WbRange::Wide));

        // Unedited photo inheriting camera default serializes back to neutral.
        let mut inherited = AdjustmentState {
            normalization: NormalizationState::from_camera_default(
                ColorProfile::RawSensorIdentity,
                WbRange::Wide,
            ),
            ..AdjustmentState::default()
        };
        assert!(inherited.is_neutral_for_camera_default(cam_default));
        assert!(inherited.for_sidecar_save(cam_default).is_neutral());

        // Adding an exposure edit materializes the inherited RawSensor + Wide.
        inherited.normalization.exposure_ev = 0.4;
        assert!(!inherited.is_neutral_for_camera_default(cam_default));
        let materialized = inherited.for_sidecar_save(cam_default);
        assert_eq!(materialized.normalization.color_profile, ColorProfile::RawSensorIdentity);
        assert_eq!(materialized.normalization.wb_range, WbRange::Wide);

        // Explicit Camera override (hot-mirror filter) round-trips in TOML.
        let mut sidecar = ImageSidecar::new();
        sidecar.active_edit_mut().unwrap().adjustments.normalization.color_profile_explicit = true;
        assert!(sidecar.has_edits());
        write_sidecar(&path, &sidecar).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("color_profile_explicit = true"));
        let (loaded, _) = read_sidecar(&path).unwrap();
        assert!(loaded.active_edit().unwrap().adjustments.normalization.color_profile_explicit);

        // Normal sidecars omit color_profile_explicit from TOML.
        let mut normal = ImageSidecar::new();
        normal.active_edit_mut().unwrap().adjustments.normalization.exposure_ev = 0.25;
        write_sidecar(&path, &normal).unwrap();
        let raw_normal = fs::read_to_string(&path).unwrap();
        assert!(!raw_normal.contains("color_profile_explicit"));

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn monochrome_flag_omits_false_round_trips_true_and_pastes_with_wb_profile() {
        let directory = temp_dir();
        let path = directory.join("mono.NEF.lowlab");

        // Neutral sidecar omits `monochrome`.
        let mut neutral = ImageSidecar::new();
        neutral.active_edit_mut().unwrap().adjustments.normalization.exposure_ev = 0.2;
        write_sidecar(&path, &neutral).unwrap();
        let raw_neutral = fs::read_to_string(&path).unwrap();
        assert!(!raw_neutral.contains("monochrome"));

        // Step 2 monochrome round-trips and drives effective_monochrome().
        let mut mono = ImageSidecar::new();
        mono.active_edit_mut().unwrap().adjustments.normalization.monochrome = true;
        assert!(mono.has_edits());
        assert!(mono.active_edit().unwrap().adjustments.effective_monochrome());
        assert!(!mono.active_edit().unwrap().adjustments.preset_enforces_monochrome());
        write_sidecar(&path, &mono).unwrap();
        let raw_mono = fs::read_to_string(&path).unwrap();
        assert!(raw_mono.contains("monochrome = true"));
        let (loaded, _) = read_sidecar(&path).unwrap();
        assert!(loaded.active_edit().unwrap().adjustments.normalization.monochrome);

        // Preset monochrome drives effective_monochrome() & preset_enforces_monochrome().
        let with_preset = AdjustmentState {
            preset: Some(AppliedPreset {
                id: "builtin:classic-bw".to_string(),
                name: "Classic B&W".to_string(),
                color: ColorGradingState {
                    monochrome: true,
                    ..ColorGradingState::default()
                },
                effects: EffectsState::default(),
            }),
            ..AdjustmentState::default()
        };
        assert!(with_preset.effective_monochrome());
        assert!(with_preset.preset_enforces_monochrome());

        // Paste with wb_and_profile copies normalization.monochrome without exposure.
        let mut source = AdjustmentState::default();
        source.normalization.monochrome = true;
        source.normalization.exposure_ev = 1.25;
        let mut target = AdjustmentState::default();
        let wb_only = AdjustmentPasteMask {
            lens: false,
            crop: false,
            spots: false,
            negative: false,
            wb_and_profile: true,
            exposure_and_tone: false,
            color_and_preset: false,
            masks: false,
            effects: false,
        };
        target.apply_paste(&source, wb_only);
        assert!(target.normalization.monochrome);
        assert_eq!(target.normalization.exposure_ev, 0.0);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn multi_edit_has_edits_checks_any_edit_while_has_active_edits_checks_active_only() {
        let mut sidecar = ImageSidecar::new();
        let default_id = sidecar.active_edit_id;
        assert!(!sidecar.has_edits());
        assert!(!sidecar.has_active_edits());

        sidecar.active_edit_mut().unwrap().adjustments.normalization.exposure_ev = 0.75;
        assert!(sidecar.has_edits());
        assert!(sidecar.has_active_edits());

        // Switching to a fresh blank edit keeps photo-level `has_edits()` true
        // while `has_active_edits()` reflects the blank active edit.
        let blank_id = sidecar.create_edit("B&W").unwrap();
        assert_eq!(sidecar.active_edit_id, blank_id);
        assert!(sidecar.has_edits());
        assert!(!sidecar.has_active_edits());

        let summaries = sidecar.edit_summaries();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].id, default_id);
        assert!(!summaries[0].is_active);
        assert!(summaries[0].is_edited);
        assert_eq!(summaries[1].id, blank_id);
        assert!(summaries[1].is_active);
        assert!(!summaries[1].is_edited);
    }

    #[test]
    fn virtual_edit_naming_enforces_case_insensitive_uniqueness_and_smart_copies() {
        let mut sidecar = ImageSidecar::new();
        let default_id = sidecar.active_edit_id;

        // Case-insensitive collision rejected on create & rename.
        assert!(sidecar.create_edit("default").is_err());
        let second = sidecar.create_edit(sidecar.next_blank_edit_name()).unwrap();
        assert_eq!(sidecar.active_edit().unwrap().name, "Edit 2");
        assert!(sidecar.rename_edit(second, "DEFAULT").is_err());
        // Renaming an edit to a different casing of its own name is allowed.
        sidecar.rename_edit(second, "edit 2").unwrap();
        assert_eq!(sidecar.active_edit().unwrap().name, "edit 2");

        // Smart duplicate naming avoids "copy copy".
        sidecar.select_edit(default_id).unwrap();
        let c1 = sidecar.duplicate_active().unwrap();
        assert_eq!(sidecar.active_edit().unwrap().name, "Default copy");
        let c2 = sidecar.duplicate_active().unwrap();
        assert_eq!(sidecar.active_edit().unwrap().name, "Default copy 2");
        assert_ne!(c1, c2);

        // unique_edit_name suffixes collisions cleanly for batch creation.
        assert_eq!(sidecar.unique_edit_name("B&W").unwrap(), "B&W");
        sidecar.create_edit("B&W").unwrap();
        assert_eq!(sidecar.unique_edit_name("b&w").unwrap(), "b&w 2");
    }

    #[test]
    fn duplicate_active_refreshes_mask_uuids_and_cycle_edit_wraps() {
        let mut sidecar = ImageSidecar::new();
        let first_id = sidecar.active_edit_id;
        assert_eq!(sidecar.cycle_edit(1), None);

        let mask = LocalMask::new(
            "Sky",
            MaskShape::LinearGradient(LinearGradientMask::default()),
        );
        let orig_mask_id = mask.id;
        let orig_comp_id = mask.components[0].id;
        sidecar.active_edit_mut().unwrap().adjustments.masks.items.push(mask);

        let dup_id = sidecar.duplicate_active().unwrap();
        let dup_mask = &sidecar.active_edit().unwrap().adjustments.masks.items[0];
        assert_ne!(dup_mask.id, orig_mask_id);
        assert_ne!(dup_mask.components[0].id, orig_comp_id);

        let third_id = sidecar.create_edit("Warm").unwrap();
        assert_eq!(sidecar.active_edit_id, third_id);
        assert_eq!(sidecar.cycle_edit(1), Some(first_id));
        assert_eq!(sidecar.cycle_edit(-1), Some(third_id));
        assert_eq!(sidecar.cycle_edit(-1), Some(dup_id));
    }

    #[test]
    fn adjustment_fingerprint_hash_is_deterministic_zero_when_neutral_and_sensitive() {
        let neutral = AdjustmentState::default();
        assert_eq!(neutral.fingerprint_hash(), 0);

        let mut a = AdjustmentState::default();
        a.normalization.exposure_ev = 0.5;
        let h1 = a.fingerprint_hash();
        let h2 = a.fingerprint_hash();
        assert_ne!(h1, 0);
        assert_eq!(h1, h2);

        let mut b = a.clone();
        b.normalization.monochrome = true;
        assert_ne!(b.fingerprint_hash(), h1);

        let mut c = a.clone();
        c.technical.crop.left = 0.1;
        assert_ne!(c.fingerprint_hash(), h1);

        let mut sc = ImageSidecar::new();
        let (id, edited, hash) = sc.active_edit_fingerprint();
        assert_eq!(id, sc.active_edit_id);
        assert!(!edited);
        assert_eq!(hash, 0);
        sc.active_edit_mut().unwrap().adjustments = a;
        let (_, edited2, hash2) = sc.active_edit_fingerprint();
        assert!(edited2);
        assert_eq!(hash2, h1);
    }

    #[test]
    fn metadata_tags_normalize_deduplicate_and_round_trip_v1() {
        let mut sc = ImageSidecar::new();
        let empty_toml = toml::to_string_pretty(&sc).expect("serialize empty");
        assert!(!empty_toml.contains("tags"));

        assert_eq!(sc.add_tag("  Night   Sky  "), Ok(true));
        assert_eq!(sc.add_tag("night sky"), Ok(false));
        assert_eq!(sc.add_tag("Österreich"), Ok(true));
        assert_eq!(sc.add_tag("österreich"), Ok(false));
        assert!(sc.add_tag("   ").is_err());
        assert!(sc.add_tag(&"a".repeat(MAX_TAG_LEN + 1)).is_err());
        assert_eq!(sc.metadata.tags, vec!["Night Sky", "Österreich"]);

        let raw = toml::to_string_pretty(&sc).expect("serialize with tags");
        let parsed: ImageSidecar = toml::from_str(&raw).expect("parse with tags");
        assert_eq!(parsed.metadata.tags, vec!["Night Sky", "Österreich"]);
        assert!(parsed.validate().is_ok());

        assert!(sc.remove_tag("ÖSTERREICH"));
        assert!(!sc.remove_tag("nonexistent"));
        assert_eq!(sc.metadata.tags, vec!["Night Sky"]);

        // Loading a hand-edited sidecar normalizes messy/duplicate tags cleanly.
        let mut messy = sc.clone();
        messy.metadata.tags = vec![
            "  IR   720nm ".to_string(),
            "ir 720nm".to_string(),
            "".to_string(),
        ];
        messy.metadata.normalize_tags();
        assert_eq!(messy.metadata.tags, vec!["IR 720nm"]);
        assert!(messy.validate().is_ok());
    }
}
