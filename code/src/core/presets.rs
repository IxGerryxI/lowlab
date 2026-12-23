//! Preset definitions, layered neutral-slider composition (`neutral + preset +
//! user`), built-in preset catalog, and user preset TOML persistence under
//! `$XDG_CONFIG_HOME/lowlab/presets/`.
//!
//! Presets strictly own Steps 3 (`ColorGradingState`) and 5 (`EffectsState`).
//! Steps 1 (Technical), 2 (Exposure & WB), and 4 (Masks) remain per-photo
//! normalization and are never overwritten by presets (DECISIONS.md 2026-12-03).

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::core::sidecar::{
    AdjustmentState, AppliedPreset, ChannelMixerState, ColorGradingState, CurvesState,
    EffectsState, GrainState, HslBand, HslState, SharpeningState, SplitToningState, ToneCurve,
    ToneTint, VignetteState, DEFAULT_GRAIN_ROUGHNESS, DEFAULT_GRAIN_SIZE, DEFAULT_SHARP_RADIUS,
    DEFAULT_VIGNETTE_FEATHER, DEFAULT_VIGNETTE_MIDPOINT, GRAIN_AMOUNT_MAX, GRAIN_AMOUNT_MIN,
    GRAIN_ROUGHNESS_MAX, GRAIN_ROUGHNESS_MIN, GRAIN_SIZE_MAX, GRAIN_SIZE_MIN, MIXER_MAX, MIXER_MIN,
    SHARP_AMOUNT_MAX, SHARP_AMOUNT_MIN, SHARP_MASKING_MAX, SHARP_MASKING_MIN, SHARP_RADIUS_MAX,
    SHARP_RADIUS_MIN, SLIDER_MAX, SLIDER_MIN, TONE_SAT_MAX, VIGNETTE_FEATHER_MAX,
    VIGNETTE_FEATHER_MIN, VIGNETTE_MIDPOINT_MAX, VIGNETTE_MIDPOINT_MIN,
};
use crate::pipeline;

pub const PRESET_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetCategory {
    #[default]
    User,
    Color,
    BlackAndWhite,
}

impl PresetCategory {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Color => "Color",
            Self::BlackAndWhite => "B&W",
            Self::User => "User",
        }
    }
}

/// A built-in or user-saved preset entry.
#[derive(Clone, Debug, PartialEq)]
pub struct PresetDefinition {
    pub id: String,
    pub name: String,
    pub category: PresetCategory,
    pub builtin: bool,
    pub path: Option<PathBuf>,
    pub color: ColorGradingState,
    pub effects: EffectsState,
}

impl PresetDefinition {
    /// Creates an immutable frozen snapshot to store inside an image's sidecar.
    pub fn to_applied_preset(&self) -> AppliedPreset {
        AppliedPreset {
            id: self.id.clone(),
            name: self.name.clone(),
            color: self.color.clone(),
            effects: self.effects.clone(),
        }
    }
}

/// On-disk TOML representation of a user preset file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PresetFile {
    schema_version: u32,
    id: String,
    name: String,
    #[serde(default)]
    category: PresetCategory,
    #[serde(default, skip_serializing_if = "ColorGradingState::is_neutral")]
    color: ColorGradingState,
    #[serde(default, skip_serializing_if = "EffectsState::is_neutral")]
    effects: EffectsState,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PresetError {
    Io(String),
    Parse(String),
    Invalid(String),
}

impl std::fmt::Display for PresetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(msg) | Self::Parse(msg) | Self::Invalid(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for PresetError {}

/// Composes `preset` and `user` Step 3 color grading parameters according to
/// the neutral-slider model (`effective = neutral + preset + user`), keeping
/// user sliders neutral when a preset is applied.
pub fn compose_color_grading(
    preset: Option<&ColorGradingState>,
    user: &ColorGradingState,
) -> ColorGradingState {
    let Some(p) = preset else {
        return user.clone();
    };

    ColorGradingState {
        monochrome: p.monochrome || user.monochrome,
        vibrance: (p.vibrance + user.vibrance).clamp(SLIDER_MIN, SLIDER_MAX),
        saturation: (p.saturation + user.saturation).clamp(SLIDER_MIN, SLIDER_MAX),
        channel_mixer: compose_channel_mixer(&p.channel_mixer, &user.channel_mixer),
        hsl: compose_hsl(&p.hsl, &user.hsl),
        split_toning: compose_split_toning(&p.split_toning, &user.split_toning),
        curves: compose_curves_state(&p.curves, &user.curves),
    }
}

/// Composes `preset` and `user` Step 5 output effects around each parameter's
/// neutral default (`effective = default + (preset - default) + (user - default)`).
pub fn compose_effects(preset: Option<&EffectsState>, user: &EffectsState) -> EffectsState {
    let Some(p) = preset else {
        return user.clone();
    };

    EffectsState {
        sharpening: SharpeningState {
            amount: compose_offset(
                0.0,
                p.sharpening.amount,
                user.sharpening.amount,
                SHARP_AMOUNT_MIN,
                SHARP_AMOUNT_MAX,
            ),
            radius: compose_offset(
                DEFAULT_SHARP_RADIUS,
                p.sharpening.radius,
                user.sharpening.radius,
                SHARP_RADIUS_MIN,
                SHARP_RADIUS_MAX,
            ),
            masking: compose_offset(
                0.0,
                p.sharpening.masking,
                user.sharpening.masking,
                SHARP_MASKING_MIN,
                SHARP_MASKING_MAX,
            ),
        },
        grain: GrainState {
            amount: compose_offset(
                0.0,
                p.grain.amount,
                user.grain.amount,
                GRAIN_AMOUNT_MIN,
                GRAIN_AMOUNT_MAX,
            ),
            size: compose_offset(
                DEFAULT_GRAIN_SIZE,
                p.grain.size,
                user.grain.size,
                GRAIN_SIZE_MIN,
                GRAIN_SIZE_MAX,
            ),
            roughness: compose_offset(
                DEFAULT_GRAIN_ROUGHNESS,
                p.grain.roughness,
                user.grain.roughness,
                GRAIN_ROUGHNESS_MIN,
                GRAIN_ROUGHNESS_MAX,
            ),
        },
        vignette: VignetteState {
            amount: compose_offset(
                0.0,
                p.vignette.amount,
                user.vignette.amount,
                SLIDER_MIN,
                SLIDER_MAX,
            ),
            midpoint: compose_offset(
                DEFAULT_VIGNETTE_MIDPOINT,
                p.vignette.midpoint,
                user.vignette.midpoint,
                VIGNETTE_MIDPOINT_MIN,
                VIGNETTE_MIDPOINT_MAX,
            ),
            roundness: compose_offset(
                0.0,
                p.vignette.roundness,
                user.vignette.roundness,
                SLIDER_MIN,
                SLIDER_MAX,
            ),
            feather: compose_offset(
                DEFAULT_VIGNETTE_FEATHER,
                p.vignette.feather,
                user.vignette.feather,
                VIGNETTE_FEATHER_MIN,
                VIGNETTE_FEATHER_MAX,
            ),
        },
    }
}

/// Resolves the effective Steps 3 & 5 look (for saving a new user preset or
/// inspecting the final composed state).
pub fn compose_effective_look(adjustments: &AdjustmentState) -> (ColorGradingState, EffectsState) {
    let preset_color = adjustments.preset.as_ref().map(|p| &p.color);
    let preset_effects = adjustments.preset.as_ref().map(|p| &p.effects);
    let mut color = compose_color_grading(preset_color, &adjustments.color);
    if adjustments.normalization.monochrome {
        color.monochrome = true;
    }
    (color, compose_effects(preset_effects, &adjustments.effects))
}

#[inline]
fn compose_offset(neutral: f32, preset_val: f32, user_val: f32, min: f32, max: f32) -> f32 {
    (neutral + (preset_val - neutral) + (user_val - neutral)).clamp(min, max)
}

fn compose_channel_mixer(
    preset: &ChannelMixerState,
    user: &ChannelMixerState,
) -> ChannelMixerState {
    fn add_row(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
        [
            (a[0] + b[0]).clamp(MIXER_MIN, MIXER_MAX),
            (a[1] + b[1]).clamp(MIXER_MIN, MIXER_MAX),
            (a[2] + b[2]).clamp(MIXER_MIN, MIXER_MAX),
        ]
    }
    ChannelMixerState {
        red: add_row(preset.red, user.red),
        green: add_row(preset.green, user.green),
        blue: add_row(preset.blue, user.blue),
    }
}

fn compose_hsl(preset: &HslState, user: &HslState) -> HslState {
    let p_bands = preset.bands();
    let u_bands = user.bands();
    let mut out = [HslBand::default(); 8];
    for i in 0..8 {
        out[i] = HslBand {
            hue: (p_bands[i].hue + u_bands[i].hue).clamp(SLIDER_MIN, SLIDER_MAX),
            saturation: (p_bands[i].saturation + u_bands[i].saturation)
                .clamp(SLIDER_MIN, SLIDER_MAX),
            luminance: (p_bands[i].luminance + u_bands[i].luminance).clamp(SLIDER_MIN, SLIDER_MAX),
        };
    }
    HslState::from_bands(out)
}

/// Composes two polar `(hue_deg, saturation)` tints via 2D Cartesian vector
/// addition so user tint adjustments starting at neutral `(0, 0)` smoothly
/// reinforce, shift, or cancel a preset's split-toning tint.
pub fn compose_tone_tint(preset: ToneTint, user: ToneTint) -> ToneTint {
    if preset.is_neutral() {
        return user;
    }
    if user.is_neutral() {
        return preset;
    }
    let p_rad = preset.hue.to_radians();
    let u_rad = user.hue.to_radians();
    let x = preset.saturation * p_rad.cos() + user.saturation * u_rad.cos();
    let y = preset.saturation * p_rad.sin() + user.saturation * u_rad.sin();
    let sat = (x * x + y * y).sqrt().clamp(0.0, TONE_SAT_MAX);
    if sat < 1e-3 {
        return ToneTint::default();
    }
    let hue = y.atan2(x).to_degrees().rem_euclid(360.0);
    ToneTint {
        hue,
        saturation: sat,
    }
}

fn compose_split_toning(preset: &SplitToningState, user: &SplitToningState) -> SplitToningState {
    SplitToningState {
        shadows: compose_tone_tint(preset.shadows, user.shadows),
        midtones: compose_tone_tint(preset.midtones, user.midtones),
        highlights: compose_tone_tint(preset.highlights, user.highlights),
        balance: (preset.balance + user.balance).clamp(SLIDER_MIN, SLIDER_MAX),
    }
}

fn compose_curves_state(preset: &CurvesState, user: &CurvesState) -> CurvesState {
    CurvesState {
        master: pipeline::compose_curves(&preset.master, &user.master),
        red: pipeline::compose_curves(&preset.red, &user.red),
        green: pipeline::compose_curves(&preset.green, &user.green),
        blue: pipeline::compose_curves(&preset.blue, &user.blue),
    }
}

/// Curated built-in presets shipped inside the binary (Color & B&W).
pub fn builtin_presets() -> Vec<PresetDefinition> {
    vec![
        PresetDefinition {
            id: "builtin:natural-punch".to_string(),
            name: "Natural Punch".to_string(),
            category: PresetCategory::Color,
            builtin: true,
            path: None,
            color: ColorGradingState {
                vibrance: 18.0,
                saturation: 4.0,
                curves: CurvesState {
                    master: ToneCurve {
                        points: vec![[0.0, 0.0], [0.25, 0.22], [0.75, 0.79], [1.0, 1.0]],
                    },
                    ..CurvesState::default()
                },
                ..ColorGradingState::default()
            },
            effects: EffectsState {
                sharpening: SharpeningState {
                    amount: 35.0,
                    radius: 1.0,
                    masking: 25.0,
                },
                vignette: VignetteState {
                    amount: -10.0,
                    ..VignetteState::default()
                },
                ..EffectsState::default()
            },
        },
        PresetDefinition {
            id: "builtin:warm-film".to_string(),
            name: "Warm Film".to_string(),
            category: PresetCategory::Color,
            builtin: true,
            path: None,
            color: ColorGradingState {
                vibrance: 8.0,
                saturation: -6.0,
                hsl: HslState {
                    green: HslBand {
                        hue: -12.0,
                        saturation: -18.0,
                        luminance: -6.0,
                    },
                    yellow: HslBand {
                        hue: -10.0,
                        saturation: 8.0,
                        luminance: 4.0,
                    },
                    ..HslState::default()
                },
                split_toning: SplitToningState {
                    shadows: ToneTint {
                        hue: 210.0,
                        saturation: 10.0,
                    },
                    midtones: ToneTint {
                        hue: 38.0,
                        saturation: 8.0,
                    },
                    highlights: ToneTint {
                        hue: 44.0,
                        saturation: 18.0,
                    },
                    balance: 10.0,
                },
                curves: CurvesState {
                    master: ToneCurve {
                        points: vec![[0.0, 0.03], [0.25, 0.23], [0.75, 0.78], [1.0, 0.96]],
                    },
                    ..CurvesState::default()
                },
                ..ColorGradingState::default()
            },
            effects: EffectsState {
                grain: GrainState {
                    amount: 18.0,
                    size: 30.0,
                    roughness: 55.0,
                },
                vignette: VignetteState {
                    amount: -16.0,
                    feather: 65.0,
                    ..VignetteState::default()
                },
                ..EffectsState::default()
            },
        },
        PresetDefinition {
            id: "builtin:cool-matte".to_string(),
            name: "Cool Matte".to_string(),
            category: PresetCategory::Color,
            builtin: true,
            path: None,
            color: ColorGradingState {
                vibrance: -8.0,
                saturation: -14.0,
                split_toning: SplitToningState {
                    shadows: ToneTint {
                        hue: 218.0,
                        saturation: 22.0,
                    },
                    midtones: ToneTint::default(),
                    highlights: ToneTint {
                        hue: 200.0,
                        saturation: 8.0,
                    },
                    balance: -15.0,
                },
                curves: CurvesState {
                    master: ToneCurve {
                        points: vec![[0.0, 0.06], [0.25, 0.24], [0.75, 0.76], [1.0, 0.93]],
                    },
                    ..CurvesState::default()
                },
                ..ColorGradingState::default()
            },
            effects: EffectsState {
                grain: GrainState {
                    amount: 14.0,
                    size: 25.0,
                    roughness: 45.0,
                },
                vignette: VignetteState {
                    amount: -18.0,
                    feather: 70.0,
                    ..VignetteState::default()
                },
                ..EffectsState::default()
            },
        },
        PresetDefinition {
            id: "builtin:golden-hour".to_string(),
            name: "Golden Hour".to_string(),
            category: PresetCategory::Color,
            builtin: true,
            path: None,
            color: ColorGradingState {
                vibrance: 20.0,
                saturation: 6.0,
                hsl: HslState {
                    orange: HslBand {
                        hue: -6.0,
                        saturation: 18.0,
                        luminance: 8.0,
                    },
                    yellow: HslBand {
                        hue: -18.0,
                        saturation: 16.0,
                        luminance: 6.0,
                    },
                    blue: HslBand {
                        hue: -8.0,
                        saturation: -14.0,
                        luminance: -8.0,
                    },
                    ..HslState::default()
                },
                split_toning: SplitToningState {
                    shadows: ToneTint {
                        hue: 25.0,
                        saturation: 10.0,
                    },
                    midtones: ToneTint::default(),
                    highlights: ToneTint {
                        hue: 42.0,
                        saturation: 28.0,
                    },
                    balance: 20.0,
                },
                ..ColorGradingState::default()
            },
            effects: EffectsState {
                vignette: VignetteState {
                    amount: -12.0,
                    feather: 60.0,
                    ..VignetteState::default()
                },
                ..EffectsState::default()
            },
        },
        PresetDefinition {
            id: "builtin:teal-orange".to_string(),
            name: "Teal & Orange".to_string(),
            category: PresetCategory::Color,
            builtin: true,
            path: None,
            color: ColorGradingState {
                vibrance: 14.0,
                saturation: 0.0,
                hsl: HslState {
                    orange: HslBand {
                        hue: -4.0,
                        saturation: 16.0,
                        luminance: 6.0,
                    },
                    yellow: HslBand {
                        hue: -22.0,
                        saturation: -10.0,
                        luminance: 0.0,
                    },
                    green: HslBand {
                        hue: 28.0,
                        saturation: -25.0,
                        luminance: -6.0,
                    },
                    aqua: HslBand {
                        hue: -10.0,
                        saturation: 18.0,
                        luminance: -4.0,
                    },
                    blue: HslBand {
                        hue: -24.0,
                        saturation: 12.0,
                        luminance: -10.0,
                    },
                    ..HslState::default()
                },
                split_toning: SplitToningState {
                    shadows: ToneTint {
                        hue: 196.0,
                        saturation: 24.0,
                    },
                    midtones: ToneTint::default(),
                    highlights: ToneTint {
                        hue: 34.0,
                        saturation: 18.0,
                    },
                    balance: -5.0,
                },
                curves: CurvesState {
                    master: ToneCurve {
                        points: vec![[0.0, 0.02], [0.25, 0.21], [0.75, 0.80], [1.0, 0.98]],
                    },
                    ..CurvesState::default()
                },
                ..ColorGradingState::default()
            },
            effects: EffectsState {
                sharpening: SharpeningState {
                    amount: 30.0,
                    radius: 1.0,
                    masking: 35.0,
                },
                vignette: VignetteState {
                    amount: -20.0,
                    feather: 60.0,
                    ..VignetteState::default()
                },
                ..EffectsState::default()
            },
        },
        PresetDefinition {
            id: "builtin:faded-analog".to_string(),
            name: "Faded Analog".to_string(),
            category: PresetCategory::Color,
            builtin: true,
            path: None,
            color: ColorGradingState {
                vibrance: -12.0,
                saturation: -18.0,
                split_toning: SplitToningState {
                    shadows: ToneTint {
                        hue: 155.0,
                        saturation: 12.0,
                    },
                    midtones: ToneTint::default(),
                    highlights: ToneTint {
                        hue: 48.0,
                        saturation: 16.0,
                    },
                    balance: 0.0,
                },
                curves: CurvesState {
                    master: ToneCurve {
                        points: vec![[0.0, 0.08], [0.28, 0.27], [0.75, 0.77], [1.0, 0.92]],
                    },
                    ..CurvesState::default()
                },
                ..ColorGradingState::default()
            },
            effects: EffectsState {
                grain: GrainState {
                    amount: 32.0,
                    size: 42.0,
                    roughness: 60.0,
                },
                vignette: VignetteState {
                    amount: -14.0,
                    feather: 75.0,
                    ..VignetteState::default()
                },
                ..EffectsState::default()
            },
        },
        PresetDefinition {
            id: "builtin:classic-bw".to_string(),
            name: "Classic B&W".to_string(),
            category: PresetCategory::BlackAndWhite,
            builtin: true,
            path: None,
            color: ColorGradingState {
                monochrome: true,
                curves: CurvesState {
                    master: ToneCurve {
                        points: vec![[0.0, 0.0], [0.25, 0.21], [0.75, 0.80], [1.0, 1.0]],
                    },
                    ..CurvesState::default()
                },
                ..ColorGradingState::default()
            },
            effects: EffectsState {
                sharpening: SharpeningState {
                    amount: 40.0,
                    radius: 1.0,
                    masking: 20.0,
                },
                grain: GrainState {
                    amount: 16.0,
                    size: 28.0,
                    roughness: 50.0,
                },
                vignette: VignetteState {
                    amount: -15.0,
                    ..VignetteState::default()
                },
            },
        },
        PresetDefinition {
            id: "builtin:high-contrast-bw".to_string(),
            name: "High Contrast B&W".to_string(),
            category: PresetCategory::BlackAndWhite,
            builtin: true,
            path: None,
            color: ColorGradingState {
                monochrome: true,
                // Slight red-filter emphasis (dramatic skies, bright skin/foliage).
                channel_mixer: ChannelMixerState {
                    red: [-55.0, 40.0, 15.0],
                    green: [45.0, -60.0, 15.0],
                    blue: [45.0, 40.0, -85.0],
                },
                curves: CurvesState {
                    master: ToneCurve {
                        points: vec![[0.0, 0.0], [0.22, 0.14], [0.78, 0.88], [1.0, 1.0]],
                    },
                    ..CurvesState::default()
                },
                ..ColorGradingState::default()
            },
            effects: EffectsState {
                sharpening: SharpeningState {
                    amount: 55.0,
                    radius: 1.1,
                    masking: 30.0,
                },
                grain: GrainState {
                    amount: 24.0,
                    size: 35.0,
                    roughness: 60.0,
                },
                vignette: VignetteState {
                    amount: -28.0,
                    feather: 55.0,
                    ..VignetteState::default()
                },
            },
        },
        PresetDefinition {
            id: "builtin:soft-film-bw".to_string(),
            name: "Soft Film B&W".to_string(),
            category: PresetCategory::BlackAndWhite,
            builtin: true,
            path: None,
            color: ColorGradingState {
                monochrome: true,
                curves: CurvesState {
                    master: ToneCurve {
                        points: vec![[0.0, 0.05], [0.25, 0.25], [0.75, 0.78], [1.0, 0.94]],
                    },
                    ..CurvesState::default()
                },
                ..ColorGradingState::default()
            },
            effects: EffectsState {
                grain: GrainState {
                    amount: 34.0,
                    size: 45.0,
                    roughness: 58.0,
                },
                vignette: VignetteState {
                    amount: -14.0,
                    feather: 75.0,
                    ..VignetteState::default()
                },
                ..EffectsState::default()
            },
        },
    ]
}

/// Resolves `$XDG_CONFIG_HOME/lowlab/presets` (falling back to
/// `~/.config/lowlab/presets`).
pub fn user_presets_dir() -> Result<PathBuf, PresetError> {
    let base = match env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            let home = env::var_os("HOME")
                .or_else(|| env::var_os("USERPROFILE"))
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    PresetError::Invalid(
                        "neither XDG_CONFIG_HOME nor HOME is set for presets directory".to_string(),
                    )
                })?;
            PathBuf::from(home).join(".config")
        }
    };
    Ok(base.join("lowlab").join("presets"))
}

/// Loads all valid `.toml` user presets from `dir`, returning `(presets, warnings)`.
/// Missing directory is treated as an empty user preset set.
pub fn load_user_presets_from(dir: &Path) -> (Vec<PresetDefinition>, Vec<String>) {
    let mut presets = Vec::new();
    let mut warnings = Vec::new();

    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (presets, warnings);
        }
        Err(error) => {
            warnings.push(format!("could not read presets directory: {error}"));
            return (presets, warnings);
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
        {
            continue;
        }
        match read_preset_file(&path) {
            Ok(preset) => presets.push(preset),
            Err(error) => warnings.push(format!(
                "skipped {}: {error}",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string())
            )),
        }
    }

    presets.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    (presets, warnings)
}

fn read_preset_file(path: &Path) -> Result<PresetDefinition, PresetError> {
    let text = fs::read_to_string(path).map_err(|e| PresetError::Io(e.to_string()))?;
    let parsed: PresetFile =
        toml::from_str(&text).map_err(|e| PresetError::Parse(e.to_string()))?;
    if parsed.schema_version != PRESET_SCHEMA_VERSION {
        return Err(PresetError::Invalid(format!(
            "unsupported preset schema_version {}",
            parsed.schema_version
        )));
    }
    let name = validate_preset_name(&parsed.name)?;
    if parsed.id.trim().is_empty() {
        return Err(PresetError::Invalid("preset id must not be empty".to_string()));
    }
    parsed
        .color
        .validate()
        .map_err(|e| PresetError::Invalid(e.to_string()))?;
    parsed
        .effects
        .validate()
        .map_err(|e| PresetError::Invalid(e.to_string()))?;

    Ok(PresetDefinition {
        id: parsed.id,
        name,
        category: PresetCategory::User,
        builtin: false,
        path: Some(path.to_path_buf()),
        color: parsed.color,
        effects: parsed.effects,
    })
}

/// Saves a user preset atomically into `dir` as `<slug>-<short_id>.toml`.
pub fn save_user_preset_in(
    dir: &Path,
    name: &str,
    color: ColorGradingState,
    effects: EffectsState,
) -> Result<PresetDefinition, PresetError> {
    let name = validate_preset_name(name)?;
    color
        .validate()
        .map_err(|e| PresetError::Invalid(e.to_string()))?;
    effects
        .validate()
        .map_err(|e| PresetError::Invalid(e.to_string()))?;

    fs::create_dir_all(dir).map_err(|e| PresetError::Io(e.to_string()))?;

    let uuid = Uuid::new_v4();
    let id = format!("user:{uuid}");
    let slug = slugify(&name);
    let short_id = &uuid.simple().to_string()[..8];
    let file_path = dir.join(format!("{slug}-{short_id}.toml"));

    let file = PresetFile {
        schema_version: PRESET_SCHEMA_VERSION,
        id: id.clone(),
        name: name.clone(),
        category: PresetCategory::User,
        color: color.clone(),
        effects: effects.clone(),
    };
    let content =
        toml::to_string_pretty(&file).map_err(|e| PresetError::Parse(e.to_string()))?;

    write_atomic(&file_path, content.as_bytes())?;

    Ok(PresetDefinition {
        id,
        name,
        category: PresetCategory::User,
        builtin: false,
        path: Some(file_path),
        color,
        effects,
    })
}

/// Deletes a user preset `.toml` file on disk.
pub fn delete_user_preset(path: &Path) -> Result<(), PresetError> {
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        return Err(PresetError::Invalid(
            "refusing to delete non-toml preset file".to_string(),
        ));
    }
    fs::remove_file(path).map_err(|e| PresetError::Io(e.to_string()))
}

fn validate_preset_name(raw: &str) -> Result<String, PresetError> {
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return Err(PresetError::Invalid(
            "preset name must be 1 to 64 characters".to_string(),
        ));
    }
    Ok(trimmed)
}

fn slugify(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "preset".to_string()
    } else {
        trimmed.chars().take(40).collect()
    }
}

fn write_atomic(destination: &Path, content: &[u8]) -> Result<(), PresetError> {
    let parent = destination
        .parent()
        .ok_or_else(|| PresetError::Invalid("preset path has no parent".to_string()))?;
    let file_name = destination
        .file_name()
        .ok_or_else(|| PresetError::Invalid("preset path has no name".to_string()))?;
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(format!(".tmp.{}.{}", std::process::id(), Uuid::new_v4()));
    let temporary = parent.join(tmp_name);

    let write_res = (|| -> Result<(), PresetError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|e| PresetError::Io(e.to_string()))?;
        file.write_all(content)
            .and_then(|_| file.sync_all())
            .map_err(|e| PresetError::Io(e.to_string()))?;
        drop(file);
        fs::rename(&temporary, destination).map_err(|e| PresetError::Io(e.to_string()))?;
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_presets_dir() -> PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("lowlab-presets-{suffix}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn all_builtin_presets_are_valid_and_unique() {
        let presets = builtin_presets();
        assert!(presets.len() >= 6);
        let mut ids = std::collections::HashSet::new();
        for preset in &presets {
            assert!(preset.builtin);
            assert!(ids.insert(preset.id.clone()), "duplicate id {}", preset.id);
            assert!(preset.color.validate().is_ok());
            assert!(preset.effects.validate().is_ok());
            assert!(preset.to_applied_preset().validate().is_ok());
        }
    }

    #[test]
    fn neutral_user_sliders_compose_to_exact_preset_and_persist_across_switch() {
        let presets = builtin_presets();
        let warm = presets[1].to_applied_preset();
        let cool = presets[2].to_applied_preset();

        // Neutral user sliders yield exact preset values.
        let mut adj = AdjustmentState {
            preset: Some(warm.clone()),
            ..AdjustmentState::default()
        };
        let (eff_color, eff_effects) = compose_effective_look(&adj);
        assert_eq!(eff_color, warm.color);
        assert_eq!(eff_effects, warm.effects);

        // User corrects on top of preset without mutating preset snapshot.
        adj.color.vibrance = 15.0;
        adj.effects.vignette.amount = -10.0;
        let (eff_color_2, eff_effects_2) = compose_effective_look(&adj);
        assert_eq!(eff_color_2.vibrance, warm.color.vibrance + 15.0);
        assert_eq!(
            eff_effects_2.vignette.amount,
            warm.effects.vignette.amount - 10.0
        );

        // Switching presets keeps user corrections intact.
        adj.preset = Some(cool.clone());
        let (eff_color_3, eff_effects_3) = compose_effective_look(&adj);
        assert_eq!(eff_color_3.vibrance, cool.color.vibrance + 15.0);
        assert_eq!(
            eff_effects_3.vignette.amount,
            cool.effects.vignette.amount - 10.0
        );
    }

    #[test]
    fn split_toning_composes_additively_in_2d_chroma_space() {
        let preset = ToneTint {
            hue: 0.0,
            saturation: 30.0,
        };
        let opposite = ToneTint {
            hue: 180.0,
            saturation: 30.0,
        };
        let cancelled = compose_tone_tint(preset, opposite);
        assert!(cancelled.is_neutral());

        let boosted = compose_tone_tint(
            preset,
            ToneTint {
                hue: 0.0,
                saturation: 20.0,
            },
        );
        assert!((boosted.saturation - 50.0).abs() < 1e-3);
        assert!(boosted.hue.abs() < 1e-2 || (boosted.hue - 360.0).abs() < 1e-2);
    }

    #[test]
    fn saves_loads_and_deletes_user_presets_while_skipping_corrupt_files() {
        let dir = temp_presets_dir();
        let color = ColorGradingState {
            vibrance: 22.0,
            channel_mixer: ChannelMixerState::rb_swap(),
            ..ColorGradingState::default()
        };
        let effects = EffectsState {
            grain: GrainState {
                amount: 25.0,
                size: 40.0,
                roughness: 55.0,
            },
            ..EffectsState::default()
        };

        let saved = save_user_preset_in(&dir, "My IR Swap!", color.clone(), effects.clone()).unwrap();
        assert!(!saved.builtin);
        let saved_path = saved.path.clone().unwrap();
        assert!(saved_path.exists());

        // Write a corrupt sibling TOML; loader must skip it cleanly with a warning.
        fs::write(dir.join("broken.toml"), "not = [ valid").unwrap();

        let (loaded, warnings) = load_user_presets_from(&dir);
        assert_eq!(loaded.len(), 1);
        assert_eq!(warnings.len(), 1);
        assert_eq!(loaded[0].name, "My IR Swap!");
        assert_eq!(loaded[0].color, color);
        assert_eq!(loaded[0].effects, effects);

        delete_user_preset(&saved_path).unwrap();
        assert!(!saved_path.exists());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn builtin_bw_presets_use_unified_monochrome_flag() {
        let presets = builtin_presets();
        let bw: Vec<&PresetDefinition> = presets
            .iter()
            .filter(|p| p.category == PresetCategory::BlackAndWhite)
            .collect();
        assert_eq!(bw.len(), 3);
        for preset in bw {
            assert!(
                preset.color.monochrome,
                "{} must set color.monochrome = true",
                preset.name
            );
            assert_eq!(
                preset.color.saturation, 0.0,
                "{} should not rely on saturation = -100",
                preset.name
            );
        }
    }

    #[test]
    fn compose_effective_look_propagates_step2_monochrome_for_user_preset_save() {
        let mut adj = AdjustmentState::default();
        adj.normalization.monochrome = true;
        adj.color.hsl.blue.luminance = -35.0;
        let (eff_color, _) = compose_effective_look(&adj);
        assert!(eff_color.monochrome);
        assert_eq!(eff_color.hsl.blue.luminance, -35.0);
    }
}
