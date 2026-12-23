//! Built-in and user-saved Full-Spectrum / IR Filter Presets for Develop Step 2.
//!
//! Deliberately decoupled from Step 3/5 creative presets (`$XDG_CONFIG_HOME/lowlab/presets/`)
//! and persisted as atomic TOML files under `$XDG_CONFIG_HOME/lowlab/ir_profiles/`.
//! Applying an IR profile writes one-shot into Step 2 `NormalizationState` and
//! Step 3 `ChannelMixerState` without changing `.lowlab` sidecar schema v1.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::core::sidecar::{
    AdjustmentState, ChannelMixerState, ColorProfile, WbRange, SLIDER_MAX, SLIDER_MIN, WB_MUL_MAX,
    WB_MUL_MIN,
};

pub const IR_PROFILE_SCHEMA_VERSION: u32 = 1;

pub const BUILTIN_VISIBLE_ID: &str = "builtin:ir-visible-standard";
pub const BUILTIN_IR_FALSE_COLOR_RB_ID: &str = "builtin:ir-false-color-rb";
pub const BUILTIN_IR_DIRECT_CHROME_ID: &str = "builtin:ir-direct-chrome";

/// White-balance strategy stored inside a Step 2 IR / Filter Preset.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum IrWbMode {
    #[default]
    AsShot,
    Auto,
    Custom {
        multipliers: [f32; 3],
        #[serde(default)]
        temperature: f32,
        #[serde(default)]
        tint: f32,
    },
}

/// Optional Channel Mixer swap / mapping stored inside a Step 2 IR / Filter Preset.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IrChannelSwap {
    #[default]
    None,
    RedBlue,
    RedGreen,
    GreenBlue,
    Custom {
        mixer: ChannelMixerState,
    },
}

impl IrChannelSwap {
    pub fn from_mixer(mixer: &ChannelMixerState) -> Self {
        if mixer.is_neutral() {
            Self::None
        } else if *mixer == ChannelMixerState::rb_swap() {
            Self::RedBlue
        } else if *mixer == ChannelMixerState::rg_swap() {
            Self::RedGreen
        } else if *mixer == ChannelMixerState::gb_swap() {
            Self::GreenBlue
        } else {
            Self::Custom {
                mixer: mixer.clone(),
            }
        }
    }

    pub fn to_mixer(&self) -> ChannelMixerState {
        match self {
            Self::None => ChannelMixerState::default(),
            Self::RedBlue => ChannelMixerState::rb_swap(),
            Self::RedGreen => ChannelMixerState::rg_swap(),
            Self::GreenBlue => ChannelMixerState::gb_swap(),
            Self::Custom { mixer } => mixer.clone(),
        }
    }
}

/// Input payload sent from Develop Step 2 when saving a custom IR / Filter Preset.
#[derive(Clone, Debug, PartialEq)]
pub struct IrProfileSaveInput {
    pub name: String,
    pub color_profile: ColorProfile,
    pub wb_range: WbRange,
    pub wb: IrWbMode,
    pub channel_swap: IrChannelSwap,
}

/// Built-in or user-saved Full-Spectrum / IR Filter Preset entry.
#[derive(Clone, Debug, PartialEq)]
pub struct IrProfileDefinition {
    pub id: String,
    pub name: String,
    pub builtin: bool,
    pub path: Option<PathBuf>,
    pub color_profile: ColorProfile,
    pub wb_range: WbRange,
    pub wb: IrWbMode,
    pub channel_swap: IrChannelSwap,
}

impl IrProfileDefinition {
    /// Applies this filter preset one-shot into `adjustments` (Step 2
    /// `NormalizationState` + Step 3 `ChannelMixerState`).
    ///
    /// Returns `true` when the preset requests an off-thread `Auto WB` pass.
    pub fn apply_to(
        &self,
        adjustments: &mut AdjustmentState,
        camera_default: Option<(ColorProfile, WbRange)>,
    ) -> bool {
        adjustments.normalization.color_profile = self.color_profile;
        adjustments.normalization.wb_range = self.wb_range;
        // Preserve an explicit Camera (hot-mirror) override on bodies whose
        // per-camera default is RawSensorIdentity.
        adjustments.normalization.color_profile_explicit =
            self.color_profile == ColorProfile::CameraDefault
                && matches!(camera_default, Some((ColorProfile::RawSensorIdentity, _)));
        adjustments.color.channel_mixer = self.channel_swap.to_mixer();

        match &self.wb {
            IrWbMode::AsShot => {
                adjustments.normalization.wb_custom_mul = None;
                adjustments.normalization.wb_temperature = 0.0;
                adjustments.normalization.wb_tint = 0.0;
                false
            }
            IrWbMode::Auto => {
                adjustments.normalization.wb_temperature = 0.0;
                adjustments.normalization.wb_tint = 0.0;
                true
            }
            IrWbMode::Custom {
                multipliers,
                temperature,
                tint,
            } => {
                adjustments.normalization.wb_custom_mul = Some([
                    multipliers[0].clamp(WB_MUL_MIN, WB_MUL_MAX),
                    multipliers[1].clamp(WB_MUL_MIN, WB_MUL_MAX),
                    multipliers[2].clamp(WB_MUL_MIN, WB_MUL_MAX),
                ]);
                adjustments.normalization.wb_temperature =
                    temperature.clamp(SLIDER_MIN, SLIDER_MAX);
                adjustments.normalization.wb_tint = tint.clamp(SLIDER_MIN, SLIDER_MAX);
                false
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct IrProfileFile {
    schema_version: u32,
    id: String,
    name: String,
    #[serde(default)]
    color_profile: ColorProfile,
    #[serde(default)]
    wb_range: WbRange,
    #[serde(default)]
    wb: IrWbMode,
    #[serde(default)]
    channel_swap: IrChannelSwap,
}

#[derive(Clone, Debug, PartialEq)]
pub enum IrProfileError {
    Io(String),
    Parse(String),
    Invalid(String),
}

impl std::fmt::Display for IrProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(msg) | Self::Parse(msg) | Self::Invalid(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for IrProfileError {}

/// Camera-agnostic built-in Full-Spectrum / IR Filter Presets.
pub fn builtin_ir_profiles() -> Vec<IrProfileDefinition> {
    vec![
        IrProfileDefinition {
            id: BUILTIN_VISIBLE_ID.to_string(),
            name: "Visible (Standard)".to_string(),
            builtin: true,
            path: None,
            color_profile: ColorProfile::CameraDefault,
            wb_range: WbRange::Standard,
            wb: IrWbMode::AsShot,
            channel_swap: IrChannelSwap::None,
        },
        IrProfileDefinition {
            id: BUILTIN_IR_FALSE_COLOR_RB_ID.to_string(),
            name: "IR False Color (R↔B)".to_string(),
            builtin: true,
            path: None,
            color_profile: ColorProfile::RawSensorIdentity,
            wb_range: WbRange::Wide,
            wb: IrWbMode::Auto,
            channel_swap: IrChannelSwap::RedBlue,
        },
        IrProfileDefinition {
            id: BUILTIN_IR_DIRECT_CHROME_ID.to_string(),
            name: "IR Direct / Chrome".to_string(),
            builtin: true,
            path: None,
            color_profile: ColorProfile::RawSensorIdentity,
            wb_range: WbRange::Wide,
            wb: IrWbMode::Auto,
            channel_swap: IrChannelSwap::None,
        },
    ]
}

/// Returns `$XDG_CONFIG_HOME/lowlab/ir_profiles` (fallback
/// `$HOME/.config/lowlab/ir_profiles`).
pub fn user_ir_profiles_dir() -> Result<PathBuf, IrProfileError> {
    if let Some(config_home) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(config_home).join("lowlab/ir_profiles"));
    }
    let home = env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| IrProfileError::Io("HOME and XDG_CONFIG_HOME are unset".to_string()))?;
    Ok(PathBuf::from(home).join(".config/lowlab/ir_profiles"))
}

fn validate_wb_mode(wb: &IrWbMode) -> Result<(), IrProfileError> {
    if let IrWbMode::Custom {
        multipliers,
        temperature,
        tint,
    } = wb
    {
        for (idx, val) in multipliers.iter().copied().enumerate() {
            if !val.is_finite() || !(WB_MUL_MIN..=WB_MUL_MAX).contains(&val) {
                return Err(IrProfileError::Invalid(format!(
                    "wb.multipliers[{idx}] must be within {WB_MUL_MIN}..={WB_MUL_MAX}"
                )));
            }
        }
        if !temperature.is_finite() || !(SLIDER_MIN..=SLIDER_MAX).contains(temperature) {
            return Err(IrProfileError::Invalid(format!(
                "wb.temperature must be within {SLIDER_MIN}..={SLIDER_MAX}"
            )));
        }
        if !tint.is_finite() || !(SLIDER_MIN..=SLIDER_MAX).contains(tint) {
            return Err(IrProfileError::Invalid(format!(
                "wb.tint must be within {SLIDER_MIN}..={SLIDER_MAX}"
            )));
        }
    }
    Ok(())
}

fn validate_channel_swap(swap: &IrChannelSwap) -> Result<(), IrProfileError> {
    if let IrChannelSwap::Custom { mixer } = swap {
        mixer
            .validate()
            .map_err(|e| IrProfileError::Invalid(e.to_string()))?;
    }
    Ok(())
}

/// Loads all valid `.toml` IR / Filter Presets from `dir`, skipping unreadable
/// or malformed files with human-readable warnings.
pub fn load_user_ir_profiles_from(dir: &Path) -> (Vec<IrProfileDefinition>, Vec<String>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), Vec::new()),
        Err(err) => {
            return (
                Vec::new(),
                vec![format!("Failed to read IR profiles directory: {err}")],
            );
        }
    };

    let mut profiles = Vec::new();
    let mut warnings = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) => {
                warnings.push(format!("Skipped {}: {err}", path.display()));
                continue;
            }
        };
        let parsed: IrProfileFile = match toml::from_str(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                warnings.push(format!("Skipped invalid IR profile {}: {err}", path.display()));
                continue;
            }
        };
        if parsed.schema_version != IR_PROFILE_SCHEMA_VERSION {
            warnings.push(format!(
                "Skipped {} (unsupported schema_version {})",
                path.display(),
                parsed.schema_version
            ));
            continue;
        }
        let name = parsed.name.trim();
        let id = parsed.id.trim();
        if name.is_empty() || id.is_empty() {
            warnings.push(format!("Skipped {} (missing id or name)", path.display()));
            continue;
        }
        if let Err(err) = validate_wb_mode(&parsed.wb)
            .and_then(|()| validate_channel_swap(&parsed.channel_swap))
        {
            warnings.push(format!("Skipped {}: {err}", path.display()));
            continue;
        }
        profiles.push(IrProfileDefinition {
            id: id.to_string(),
            name: name.to_string(),
            builtin: false,
            path: Some(path),
            color_profile: parsed.color_profile,
            wb_range: parsed.wb_range,
            wb: parsed.wb,
            channel_swap: parsed.channel_swap,
        });
    }
    profiles.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    (profiles, warnings)
}

/// Atomically saves a new user IR / Filter Preset TOML file inside `dir`.
pub fn save_user_ir_profile_in(
    dir: &Path,
    input: IrProfileSaveInput,
) -> Result<IrProfileDefinition, IrProfileError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(IrProfileError::Invalid(
            "Filter preset name cannot be empty.".to_string(),
        ));
    }
    validate_wb_mode(&input.wb)?;
    validate_channel_swap(&input.channel_swap)?;
    fs::create_dir_all(dir)
        .map_err(|err| IrProfileError::Io(format!("Failed to create IR profiles dir: {err}")))?;

    let uuid = Uuid::new_v4();
    let id = format!("user:{uuid}");
    let slug = slugify_name(name);
    let short_uuid = &uuid.simple().to_string()[..8];
    let target = dir.join(format!("{slug}-{short_uuid}.toml"));

    let file_data = IrProfileFile {
        schema_version: IR_PROFILE_SCHEMA_VERSION,
        id: id.clone(),
        name: name.to_string(),
        color_profile: input.color_profile,
        wb_range: input.wb_range,
        wb: input.wb.clone(),
        channel_swap: input.channel_swap.clone(),
    };
    let serialized = toml::to_string_pretty(&file_data)
        .map_err(|err| IrProfileError::Parse(format!("Failed to serialize IR profile: {err}")))?;

    atomic_write(&target, serialized.as_bytes())?;

    Ok(IrProfileDefinition {
        id,
        name: name.to_string(),
        builtin: false,
        path: Some(target),
        color_profile: input.color_profile,
        wb_range: input.wb_range,
        wb: input.wb,
        channel_swap: input.channel_swap,
    })
}

pub fn delete_user_ir_profile(path: &Path) -> Result<(), IrProfileError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(IrProfileError::Io(format!(
            "Failed to delete IR profile: {err}"
        ))),
    }
}

fn slugify_name(name: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 40 {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "ir-profile".to_string()
    } else {
        slug
    }
}

fn atomic_write(target: &Path, bytes: &[u8]) -> Result<(), IrProfileError> {
    let parent = target.parent().ok_or_else(|| {
        IrProfileError::Io("IR profile path has no parent directory".to_string())
    })?;
    let tmp = parent.join(format!(
        ".ir-profile-{}-{}.tmp",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file: File = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(IrProfileError::Io(format!(
            "Failed to write IR profile temp file: {err}"
        )));
    }
    if let Err(err) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(IrProfileError::Io(format!(
            "Failed to commit IR profile file: {err}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("lowlab-ir-profiles-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn builtin_ir_profiles_validate_and_apply_cleanly() {
        let profiles = builtin_ir_profiles();
        assert_eq!(profiles.len(), 3);

        let false_color = profiles
            .iter()
            .find(|p| p.id == BUILTIN_IR_FALSE_COLOR_RB_ID)
            .unwrap();
        let mut adj = AdjustmentState::default();
        let needs_auto = false_color.apply_to(&mut adj, None);
        assert!(needs_auto);
        assert_eq!(adj.normalization.color_profile, ColorProfile::RawSensorIdentity);
        assert_eq!(adj.normalization.wb_range, WbRange::Wide);
        assert_eq!(adj.color.channel_mixer, ChannelMixerState::rb_swap());

        // Switching to Visible on a RawSensor-default body sets color_profile_explicit.
        let visible = profiles
            .iter()
            .find(|p| p.id == BUILTIN_VISIBLE_ID)
            .unwrap();
        let needs_auto = visible.apply_to(
            &mut adj,
            Some((ColorProfile::RawSensorIdentity, WbRange::Wide)),
        );
        assert!(!needs_auto);
        assert_eq!(adj.normalization.color_profile, ColorProfile::CameraDefault);
        assert_eq!(adj.normalization.wb_range, WbRange::Standard);
        assert!(adj.normalization.color_profile_explicit);
        assert!(adj.color.channel_mixer.is_neutral());
    }

    #[test]
    fn user_ir_profiles_save_load_and_delete_round_trip() {
        let dir = temp_dir("roundtrip");
        let saved_custom = save_user_ir_profile_in(
            &dir,
            IrProfileSaveInput {
                name: "Sony A6000 · Kolari 590nm".to_string(),
                color_profile: ColorProfile::RawSensorIdentity,
                wb_range: WbRange::Wide,
                wb: IrWbMode::Custom {
                    multipliers: [0.18, 1.0, 2.35],
                    temperature: 12.0,
                    tint: -6.0,
                },
                channel_swap: IrChannelSwap::RedBlue,
            },
        )
        .unwrap();

        let saved_auto = save_user_ir_profile_in(
            &dir,
            IrProfileSaveInput {
                name: "720nm Auto".to_string(),
                color_profile: ColorProfile::RawSensorIdentity,
                wb_range: WbRange::Wide,
                wb: IrWbMode::Auto,
                channel_swap: IrChannelSwap::RedBlue,
            },
        )
        .unwrap();

        let (loaded, warnings) = load_user_ir_profiles_from(&dir);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].name, "720nm Auto");
        assert_eq!(loaded[0].wb, IrWbMode::Auto);
        assert_eq!(loaded[1].name, "Sony A6000 · Kolari 590nm");
        assert_eq!(loaded[1].wb, saved_custom.wb);
        assert_eq!(loaded[1].channel_swap, IrChannelSwap::RedBlue);

        // Apply custom profile and verify WB + mixer.
        let mut adj = AdjustmentState::default();
        assert!(!loaded[1].apply_to(&mut adj, None));
        assert_eq!(adj.normalization.wb_custom_mul, Some([0.18, 1.0, 2.35]));
        assert_eq!(adj.normalization.wb_temperature, 12.0);
        assert_eq!(adj.normalization.wb_tint, -6.0);
        assert_eq!(adj.color.channel_mixer, ChannelMixerState::rb_swap());

        delete_user_ir_profile(saved_auto.path.as_deref().unwrap()).unwrap();
        let (after_delete, _) = load_user_ir_profiles_from(&dir);
        assert_eq!(after_delete.len(), 1);
        assert_eq!(after_delete[0].id, saved_custom.id);

        let _ = fs::remove_dir_all(dir);
    }
}
