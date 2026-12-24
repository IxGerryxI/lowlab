//! Built-in (`Web`, `Print`, `Archive`) and user-saved export presets
//! persisted as atomic TOML files under `$XDG_CONFIG_HOME/lowlab/export-presets/`.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::core::export::{
    ExportBitDepth, ExportCollisionPolicy, ExportDestination, ExportFormat, ExportFormats,
    TiffCompression, DEFAULT_JPEG_QUALITY, DEFAULT_PNG_BIT_DEPTH, DEFAULT_TIFF_BIT_DEPTH,
    DEFAULT_WEBP_QUALITY, MAX_EXPORT_DPI, MAX_JPEG_QUALITY, MAX_MAX_LONG_EDGE, MAX_WEBP_QUALITY,
    MIN_EXPORT_DPI, MIN_JPEG_QUALITY, MIN_MAX_LONG_EDGE, MIN_WEBP_QUALITY,
};
use crate::core::import::is_safe_subfolder;

pub const EXPORT_PRESET_SCHEMA_VERSION: u32 = 1;
pub const BUILTIN_WEB_ID: &str = "builtin:web";
pub const BUILTIN_PRINT_ID: &str = "builtin:print";
pub const BUILTIN_ARCHIVE_ID: &str = "builtin:archive";

const fn default_jpeg_quality() -> u8 {
    DEFAULT_JPEG_QUALITY
}

const fn default_tiff_bit_depth() -> ExportBitDepth {
    DEFAULT_TIFF_BIT_DEPTH
}

const fn default_png_bit_depth() -> ExportBitDepth {
    DEFAULT_PNG_BIT_DEPTH
}

const fn default_webp_quality() -> u8 {
    DEFAULT_WEBP_QUALITY
}

/// Optional destination section stored inside a user export preset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportPresetDestination {
    #[serde(flatten)]
    pub mode: ExportDestination,
    /// Optional relative subfolder applied beneath the chosen destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subfolder: Option<String>,
}

/// Export settings captured inside a preset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportPresetValues {
    pub formats: ExportFormats,
    pub jpeg_quality: u8,
    pub tiff_bit_depth: ExportBitDepth,
    pub tiff_compression: TiffCompression,
    pub png_bit_depth: ExportBitDepth,
    pub webp_lossless: bool,
    pub webp_quality: u8,
    pub max_long_edge: Option<u32>,
    pub dpi: Option<u16>,
    pub remove_metadata: bool,
    pub remove_gps: bool,
    pub collision: ExportCollisionPolicy,
    /// `None` on built-in presets (leaves user's current destination untouched).
    /// `Some(...)` on user presets (recalls destination mode & subfolder).
    pub destination: Option<ExportPresetDestination>,
}

impl ExportPresetValues {
    /// Returns a normalized copy with clamped numeric bounds and trimmed subfolder.
    pub fn normalized(&self) -> Result<Self, ExportPresetError> {
        let destination = match &self.destination {
            Some(dest) => {
                let subfolder = match dest
                    .subfolder
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(sub) if is_safe_subfolder(sub) => Some(sub.to_string()),
                    Some(_) => {
                        return Err(ExportPresetError::Invalid(
                            "subfolder must be one relative folder name".to_string(),
                        ));
                    }
                    None => None,
                };
                Some(ExportPresetDestination {
                    mode: dest.mode.clone(),
                    subfolder,
                })
            }
            None => None,
        };
        Ok(Self {
            formats: self.formats,
            jpeg_quality: self.jpeg_quality.clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY),
            tiff_bit_depth: self.tiff_bit_depth,
            tiff_compression: self.tiff_compression,
            png_bit_depth: self.png_bit_depth,
            webp_lossless: self.webp_lossless,
            webp_quality: self.webp_quality.clamp(MIN_WEBP_QUALITY, MAX_WEBP_QUALITY),
            max_long_edge: self
                .max_long_edge
                .map(|px| px.clamp(MIN_MAX_LONG_EDGE, MAX_MAX_LONG_EDGE)),
            dpi: self.dpi.map(|d| d.clamp(MIN_EXPORT_DPI, MAX_EXPORT_DPI)),
            remove_metadata: self.remove_metadata,
            remove_gps: self.remove_gps,
            collision: self.collision,
            destination,
        })
    }
}

/// A built-in or user-saved export preset entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportPresetDefinition {
    pub id: String,
    pub name: String,
    pub builtin: bool,
    pub path: Option<PathBuf>,
    pub values: ExportPresetValues,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ExportPresetFile {
    schema_version: u32,
    id: String,
    name: String,
    /// Legacy Phase 7.3 single-format key read for backward compatibility.
    #[serde(default, skip_serializing)]
    format: Option<ExportFormat>,
    /// Multi-format list written by current presets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    formats: Option<Vec<ExportFormat>>,
    #[serde(default = "default_jpeg_quality")]
    jpeg_quality: u8,
    #[serde(default = "default_tiff_bit_depth")]
    tiff_bit_depth: ExportBitDepth,
    #[serde(default)]
    tiff_compression: TiffCompression,
    #[serde(default = "default_png_bit_depth")]
    png_bit_depth: ExportBitDepth,
    #[serde(default)]
    webp_lossless: bool,
    #[serde(default = "default_webp_quality")]
    webp_quality: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_long_edge: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dpi: Option<u16>,
    #[serde(default)]
    remove_metadata: bool,
    #[serde(default)]
    remove_gps: bool,
    #[serde(default)]
    collision: ExportCollisionPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<ExportPresetDestination>,
}

impl ExportPresetFile {
    fn from_values(id: String, name: String, values: &ExportPresetValues) -> Self {
        Self {
            schema_version: EXPORT_PRESET_SCHEMA_VERSION,
            id,
            name,
            format: None,
            formats: Some(values.formats.to_vec()),
            jpeg_quality: values.jpeg_quality,
            tiff_bit_depth: values.tiff_bit_depth,
            tiff_compression: values.tiff_compression,
            png_bit_depth: values.png_bit_depth,
            webp_lossless: values.webp_lossless,
            webp_quality: values.webp_quality,
            max_long_edge: values.max_long_edge,
            dpi: values.dpi,
            remove_metadata: values.remove_metadata,
            remove_gps: values.remove_gps,
            collision: values.collision,
            destination: values.destination.clone(),
        }
    }

    fn into_values(self) -> Result<ExportPresetValues, ExportPresetError> {
        let formats = match self.formats {
            Some(list) => ExportFormats::try_from_slice(&list).ok_or_else(|| {
                ExportPresetError::Invalid("export preset formats must not be empty".to_string())
            })?,
            None => match self.format {
                Some(single) => ExportFormats::single(single),
                None => ExportFormats::single(ExportFormat::Jpeg),
            },
        };
        ExportPresetValues {
            formats,
            jpeg_quality: self.jpeg_quality,
            tiff_bit_depth: self.tiff_bit_depth,
            tiff_compression: self.tiff_compression,
            png_bit_depth: self.png_bit_depth,
            webp_lossless: self.webp_lossless,
            webp_quality: self.webp_quality,
            max_long_edge: self.max_long_edge,
            dpi: self.dpi,
            remove_metadata: self.remove_metadata,
            remove_gps: self.remove_gps,
            collision: self.collision,
            destination: self.destination,
        }
        .normalized()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportPresetError {
    Io(String),
    Parse(String),
    Invalid(String),
}

impl std::fmt::Display for ExportPresetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(msg) | Self::Parse(msg) | Self::Invalid(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for ExportPresetError {}

/// Built-in export presets compiled into LowLab (`Web`, `Print`, and `Archive`).
pub fn builtin_export_presets() -> Vec<ExportPresetDefinition> {
    vec![
        ExportPresetDefinition {
            id: BUILTIN_WEB_ID.to_string(),
            name: "Web".to_string(),
            builtin: true,
            path: None,
            values: ExportPresetValues {
                formats: ExportFormats::single(ExportFormat::Jpeg),
                jpeg_quality: 82,
                tiff_bit_depth: DEFAULT_TIFF_BIT_DEPTH,
                tiff_compression: TiffCompression::Deflate,
                png_bit_depth: DEFAULT_PNG_BIT_DEPTH,
                webp_lossless: false,
                webp_quality: DEFAULT_WEBP_QUALITY,
                max_long_edge: Some(2048),
                dpi: Some(72),
                remove_metadata: false,
                remove_gps: true,
                collision: ExportCollisionPolicy::AutoRename,
                destination: None,
            },
        },
        ExportPresetDefinition {
            id: BUILTIN_PRINT_ID.to_string(),
            name: "Print".to_string(),
            builtin: true,
            path: None,
            values: ExportPresetValues {
                formats: ExportFormats::single(ExportFormat::Jpeg),
                jpeg_quality: 95,
                tiff_bit_depth: DEFAULT_TIFF_BIT_DEPTH,
                tiff_compression: TiffCompression::Deflate,
                png_bit_depth: DEFAULT_PNG_BIT_DEPTH,
                webp_lossless: false,
                webp_quality: DEFAULT_WEBP_QUALITY,
                max_long_edge: None,
                dpi: Some(300),
                remove_metadata: false,
                remove_gps: false,
                collision: ExportCollisionPolicy::AutoRename,
                destination: None,
            },
        },
        ExportPresetDefinition {
            id: BUILTIN_ARCHIVE_ID.to_string(),
            name: "Archive".to_string(),
            builtin: true,
            path: None,
            values: ExportPresetValues {
                formats: ExportFormats::single(ExportFormat::Tiff),
                jpeg_quality: DEFAULT_JPEG_QUALITY,
                tiff_bit_depth: ExportBitDepth::Bit16,
                tiff_compression: TiffCompression::Deflate,
                png_bit_depth: DEFAULT_PNG_BIT_DEPTH,
                webp_lossless: false,
                webp_quality: DEFAULT_WEBP_QUALITY,
                max_long_edge: None,
                dpi: Some(300),
                remove_metadata: false,
                remove_gps: false,
                collision: ExportCollisionPolicy::AutoRename,
                destination: None,
            },
        },
    ]
}

/// Resolves `$XDG_CONFIG_HOME/lowlab/export-presets` (falling back to
/// `~/.config/lowlab/export-presets`).
pub fn user_export_presets_dir() -> Result<PathBuf, ExportPresetError> {
    let base = match env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            let home = env::var_os("HOME")
                .or_else(|| env::var_os("USERPROFILE"))
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    ExportPresetError::Invalid(
                        "neither XDG_CONFIG_HOME nor HOME is set for export presets directory"
                            .to_string(),
                    )
                })?;
            PathBuf::from(home).join(".config")
        }
    };
    Ok(base.join("lowlab").join("export-presets"))
}

/// Loads all valid `.toml` user export presets from `dir`, returning
/// `(presets, warnings)`. Missing directory yields an empty list.
pub fn load_user_export_presets_from(dir: &Path) -> (Vec<ExportPresetDefinition>, Vec<String>) {
    let mut presets = Vec::new();
    let mut warnings = Vec::new();

    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (presets, warnings);
        }
        Err(error) => {
            warnings.push(format!("could not read export presets directory: {error}"));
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
        match read_export_preset_file(&path) {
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

fn read_export_preset_file(path: &Path) -> Result<ExportPresetDefinition, ExportPresetError> {
    let text = fs::read_to_string(path).map_err(|e| ExportPresetError::Io(e.to_string()))?;
    let parsed: ExportPresetFile =
        toml::from_str(&text).map_err(|e| ExportPresetError::Parse(e.to_string()))?;
    if parsed.schema_version != EXPORT_PRESET_SCHEMA_VERSION {
        return Err(ExportPresetError::Invalid(format!(
            "unsupported export preset schema_version {}",
            parsed.schema_version
        )));
    }
    let name = validate_export_preset_name(&parsed.name)?;
    if parsed.id.trim().is_empty() {
        return Err(ExportPresetError::Invalid(
            "export preset id must not be empty".to_string(),
        ));
    }
    let id = parsed.id.clone();
    let values = parsed.into_values()?;

    Ok(ExportPresetDefinition {
        id,
        name,
        builtin: false,
        path: Some(path.to_path_buf()),
        values,
    })
}

/// Saves a user export preset atomically into `dir`. When `existing` is `Some`,
/// updates that user preset's file in place while preserving its stable ID.
pub fn save_user_export_preset_in(
    dir: &Path,
    name: &str,
    values: ExportPresetValues,
    existing: Option<(&str, &Path)>,
) -> Result<ExportPresetDefinition, ExportPresetError> {
    let name = validate_export_preset_name(name)?;
    if is_builtin_name(&name) {
        return Err(ExportPresetError::Invalid(format!(
            "'{name}' is a built-in preset name; choose another name"
        )));
    }
    let values = values.normalized()?;
    fs::create_dir_all(dir).map_err(|e| ExportPresetError::Io(e.to_string()))?;

    let (id, file_path) = match existing {
        Some((existing_id, existing_path))
            if existing_path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("toml")) =>
        {
            (existing_id.to_string(), existing_path.to_path_buf())
        }
        _ => {
            let uuid = Uuid::new_v4();
            let id = format!("user:{uuid}");
            let slug = slugify(&name);
            let short_id = &uuid.simple().to_string()[..8];
            (id, dir.join(format!("{slug}-{short_id}.toml")))
        }
    };

    let file = ExportPresetFile::from_values(id.clone(), name.clone(), &values);
    let content =
        toml::to_string_pretty(&file).map_err(|e| ExportPresetError::Parse(e.to_string()))?;

    write_atomic(&file_path, content.as_bytes())?;

    Ok(ExportPresetDefinition {
        id,
        name,
        builtin: false,
        path: Some(file_path),
        values,
    })
}

/// Deletes a user export preset `.toml` file on disk.
pub fn delete_user_export_preset(path: &Path) -> Result<(), ExportPresetError> {
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        return Err(ExportPresetError::Invalid(
            "refusing to delete non-toml export preset file".to_string(),
        ));
    }
    fs::remove_file(path).map_err(|e| ExportPresetError::Io(e.to_string()))
}

pub fn is_builtin_name(name: &str) -> bool {
    let trimmed = name.trim();
    builtin_export_presets()
        .iter()
        .any(|preset| preset.name.eq_ignore_ascii_case(trimmed))
}

fn validate_export_preset_name(raw: &str) -> Result<String, ExportPresetError> {
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return Err(ExportPresetError::Invalid(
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
        "export-preset".to_string()
    } else {
        trimmed.chars().take(40).collect()
    }
}

fn write_atomic(destination: &Path, content: &[u8]) -> Result<(), ExportPresetError> {
    let parent = destination
        .parent()
        .ok_or_else(|| ExportPresetError::Invalid("preset path has no parent".to_string()))?;
    let file_name = destination
        .file_name()
        .ok_or_else(|| ExportPresetError::Invalid("preset path has no name".to_string()))?;
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(format!(".tmp.{}.{}", std::process::id(), Uuid::new_v4()));
    let temporary = parent.join(tmp_name);

    let write_res = (|| -> Result<(), ExportPresetError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|e| ExportPresetError::Io(e.to_string()))?;
        file.write_all(content)
            .and_then(|_| file.sync_all())
            .map_err(|e| ExportPresetError::Io(e.to_string()))?;
        drop(file);
        fs::rename(&temporary, destination).map_err(|e| ExportPresetError::Io(e.to_string()))?;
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

    fn temp_presets_dir(tag: &str) -> PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "lowlab-export-presets-{tag}-{}-{suffix}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn builtin_web_print_and_archive_presets_have_expected_defaults() {
        let presets = builtin_export_presets();
        assert_eq!(presets.len(), 3);

        let web = presets.iter().find(|p| p.id == BUILTIN_WEB_ID).unwrap();
        assert_eq!(web.name, "Web");
        assert!(web.builtin);
        assert_eq!(web.values.formats, ExportFormats::single(ExportFormat::Jpeg));
        assert_eq!(web.values.jpeg_quality, 82);
        assert_eq!(web.values.max_long_edge, Some(2048));
        assert_eq!(web.values.dpi, Some(72));
        assert!(!web.values.remove_metadata);
        assert!(web.values.remove_gps);
        assert_eq!(web.values.collision, ExportCollisionPolicy::AutoRename);
        assert_eq!(web.values.destination, None);

        let print = presets.iter().find(|p| p.id == BUILTIN_PRINT_ID).unwrap();
        assert_eq!(print.name, "Print");
        assert!(print.builtin);
        assert_eq!(print.values.formats, ExportFormats::single(ExportFormat::Jpeg));
        assert_eq!(print.values.jpeg_quality, 95);
        assert_eq!(print.values.max_long_edge, None);
        assert_eq!(print.values.dpi, Some(300));
        assert!(!print.values.remove_metadata);
        assert!(!print.values.remove_gps);
        assert_eq!(print.values.collision, ExportCollisionPolicy::AutoRename);
        assert_eq!(print.values.destination, None);

        let archive = presets.iter().find(|p| p.id == BUILTIN_ARCHIVE_ID).unwrap();
        assert_eq!(archive.name, "Archive");
        assert!(archive.builtin);
        assert_eq!(
            archive.values.formats,
            ExportFormats::single(ExportFormat::Tiff)
        );
        assert_eq!(archive.values.tiff_bit_depth, ExportBitDepth::Bit16);
        assert_eq!(archive.values.tiff_compression, TiffCompression::Deflate);
        assert_eq!(archive.values.max_long_edge, None);
        assert_eq!(archive.values.dpi, Some(300));
        assert!(!archive.values.remove_metadata);
        assert!(!archive.values.remove_gps);
        assert_eq!(archive.values.collision, ExportCollisionPolicy::AutoRename);
        assert_eq!(archive.values.destination, None);
    }

    #[test]
    fn saves_updates_loads_and_deletes_user_export_presets() {
        let dir = temp_presets_dir("roundtrip");

        let client_values = ExportPresetValues {
            formats: ExportFormats::from_iter_or_default([ExportFormat::Jpeg, ExportFormat::Webp]),
            jpeg_quality: 88,
            tiff_bit_depth: ExportBitDepth::Bit16,
            tiff_compression: TiffCompression::Deflate,
            png_bit_depth: ExportBitDepth::Bit8,
            webp_lossless: false,
            webp_quality: 84,
            max_long_edge: Some(3000),
            dpi: Some(150),
            remove_metadata: true,
            remove_gps: true,
            collision: ExportCollisionPolicy::Skip,
            destination: Some(ExportPresetDestination {
                mode: ExportDestination::SameAsOriginal,
                subfolder: Some("client".to_string()),
            }),
        };
        let saved =
            save_user_export_preset_in(&dir, "Client Delivery", client_values.clone(), None)
                .unwrap();
        assert!(!saved.builtin);
        let saved_path = saved.path.clone().unwrap();
        assert!(saved_path.is_file());

        // Second preset with explicit folder destination and 16-bit PNG + TIFF.
        let master_values = ExportPresetValues {
            formats: ExportFormats::from_iter_or_default([ExportFormat::Tiff, ExportFormat::Png]),
            jpeg_quality: 98,
            tiff_bit_depth: ExportBitDepth::Bit16,
            tiff_compression: TiffCompression::Lzw,
            png_bit_depth: ExportBitDepth::Bit16,
            webp_lossless: true,
            webp_quality: 90,
            max_long_edge: None,
            dpi: Some(300),
            remove_metadata: false,
            remove_gps: false,
            collision: ExportCollisionPolicy::Overwrite,
            destination: Some(ExportPresetDestination {
                mode: ExportDestination::Folder {
                    path: PathBuf::from("/exports/master"),
                },
                subfolder: None,
            }),
        };
        let master =
            save_user_export_preset_in(&dir, "Master PNG", master_values.clone(), None).unwrap();

        // Corrupt sibling TOML is skipped cleanly with a warning.
        fs::write(dir.join("broken.toml"), "not = [valid").unwrap();

        let (loaded, warnings) = load_user_export_presets_from(&dir);
        assert_eq!(warnings.len(), 1);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].name, "Client Delivery");
        assert_eq!(loaded[0].values, client_values);
        assert_eq!(loaded[1].name, "Master PNG");
        assert_eq!(loaded[1].values, master_values);

        // Update existing user preset in place.
        let updated_values = ExportPresetValues {
            webp_quality: 75,
            ..client_values
        };
        let updated = save_user_export_preset_in(
            &dir,
            "Client Delivery",
            updated_values.clone(),
            Some((&saved.id, &saved_path)),
        )
        .unwrap();
        assert_eq!(updated.id, saved.id);
        assert_eq!(updated.path.as_deref(), Some(saved_path.as_path()));

        let (reloaded, _) = load_user_export_presets_from(&dir);
        let found = reloaded.iter().find(|p| p.id == saved.id).unwrap();
        assert_eq!(found.values, updated_values);

        delete_user_export_preset(&saved_path).unwrap();
        delete_user_export_preset(master.path.as_deref().unwrap()).unwrap();
        assert!(!saved_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_legacy_v1_jpeg_only_and_single_format_export_presets() {
        let dir = temp_presets_dir("legacy-v1");
        let legacy_path = dir.join("legacy-web.toml");
        fs::write(
            &legacy_path,
            r#"
schema_version = 1
id = "user:legacy-1"
name = "Legacy Web"
jpeg_quality = 80
max_long_edge = 1600
dpi = 72
remove_metadata = false
remove_gps = true
collision = "auto_rename"
"#,
        )
        .unwrap();

        let single_format_path = dir.join("single-tiff.toml");
        fs::write(
            &single_format_path,
            r#"
schema_version = 1
id = "user:single-tiff"
name = "Single TIFF"
format = "tiff"
tiff_bit_depth = "16_bit"
tiff_compression = "lzw"
"#,
        )
        .unwrap();

        let (loaded, warnings) = load_user_export_presets_from(&dir);
        assert!(warnings.is_empty());
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].name, "Legacy Web");
        assert_eq!(
            loaded[0].values.formats,
            ExportFormats::single(ExportFormat::Jpeg)
        );
        assert_eq!(loaded[0].values.jpeg_quality, 80);
        assert_eq!(loaded[0].values.tiff_bit_depth, DEFAULT_TIFF_BIT_DEPTH);
        assert_eq!(loaded[0].values.tiff_compression, TiffCompression::Deflate);
        assert_eq!(loaded[0].values.png_bit_depth, DEFAULT_PNG_BIT_DEPTH);
        assert!(!loaded[0].values.webp_lossless);
        assert_eq!(loaded[0].values.webp_quality, DEFAULT_WEBP_QUALITY);

        assert_eq!(loaded[1].name, "Single TIFF");
        assert_eq!(
            loaded[1].values.formats,
            ExportFormats::single(ExportFormat::Tiff)
        );
        assert_eq!(loaded[1].values.tiff_compression, TiffCompression::Lzw);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_builtin_name_collisions_blank_names_and_unsafe_subfolders() {
        let dir = temp_presets_dir("validate");
        let base_values = builtin_export_presets()[0].values.clone();

        for bad_name in ["", "   ", "web", "WEB", "Print", "archive", "ARCHIVE"] {
            assert!(
                save_user_export_preset_in(&dir, bad_name, base_values.clone(), None).is_err(),
                "expected rejection for name {bad_name:?}"
            );
        }

        let bad_sub = ExportPresetValues {
            destination: Some(ExportPresetDestination {
                mode: ExportDestination::SameAsOriginal,
                subfolder: Some("../escape".to_string()),
            }),
            ..base_values
        };
        assert!(save_user_export_preset_in(&dir, "Bad Sub", bad_sub, None).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
