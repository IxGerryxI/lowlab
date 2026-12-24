//! The right sidebar: metadata of the currently selected file.
//!
//! Pure presentation: `FileInfo` snapshots `std::fs::metadata` once, at
//! selection time (a stat call is microsecond-cheap; never stat per
//! frame). Camera/lens/exposure/GPS rows come from the decoded RAW's
//! `RawMetadata` — the shell passes it in only when the currently decoded
//! file is the currently selected one, so data and display never drift
//! apart. Non-RAW display images carry no camera metadata in our pipeline
//! and show the file section only.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use eframe::egui;

use crate::core::gps::{self, GpsCoordinates};
use crate::core::loader::{ImageMetadata, RawMetadata};

/// File metadata shown in the right sidebar. All fields are owned so this
/// survives independently of the file system.
pub struct FileInfo {
    /// The selected path (matched against the decoded image to decide
    /// whether camera rows apply).
    pub path: PathBuf,
    name: String,
    folder: String,
    /// Extension without the dot ("—" when the file has none).
    kind: String,
    size_bytes: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    readonly: bool,
}

impl FileInfo {
    /// Snapshots the file's metadata. `None` when the path cannot be stat'ed
    /// (e.g. the file disappeared); callers show the empty state then.
    pub fn from_path(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            folder: path
                .parent()
                .map(|parent| parent.display().to_string())
                .unwrap_or_default(),
            kind: path
                .extension()
                .map(|ext| ext.to_string_lossy().into_owned())
                .unwrap_or_else(|| "—".to_string()),
            size_bytes: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            readonly: metadata.permissions().readonly(),
        })
    }
}

const SECTION_CONTENT_INDENT: i8 = 10;

fn indented_grid(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::NONE
        .inner_margin(egui::Margin {
            left: SECTION_CONTENT_INDENT,
            right: 0,
            top: 0,
            bottom: 0,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

/// Renders the metadata sections, or a placeholder when nothing is
/// selected. `raw` is `Some` only when the decoded RAW is the selected
/// file; `effective_gps` carries resolved coordinates (sidecar override or
/// embedded EXIF) plus whether they come from a sidecar override.
pub fn show(
    ui: &mut egui::Ui,
    info: &Option<FileInfo>,
    image: Option<&ImageMetadata>,
    raw: Option<&RawMetadata>,
    effective_gps: Option<(GpsCoordinates, bool)>,
) {
    let Some(info) = info else {
        ui.label(egui::RichText::new("No file selected.").weak());
        return;
    };

    ui.label(egui::RichText::new("File").small().strong());
    indented_grid(ui, |ui| {
        egui::Grid::new("file-info")
            .num_columns(2)
            .striped(true)
            .min_col_width(72.0)
            .show(ui, |ui| {
                info_row(ui, "Name", &info.name);
                info_row(ui, "Folder", &info.folder);
                info_row(ui, "Type", &info.kind);
                info_row(ui, "Size", &format_size(info.size_bytes));
                info_row(
                    ui,
                    "Modified",
                    &info
                        .modified
                        .map_or_else(|| "unknown".to_string(), format_system_time),
                );
                info_row(
                    ui,
                    "Created",
                    &info
                        .created
                        .map_or_else(|| "unknown".to_string(), format_system_time),
                );
                info_row(ui, "Read-only", if info.readonly { "yes" } else { "no" });
            });
    });

    let Some(metadata) = image else {
        if let Some((coords, is_override)) = effective_gps {
            show_gps_section(ui, coords, is_override);
        }
        return;
    };

    ui.add_space(8.0);
    ui.label(egui::RichText::new("Camera").small().strong());
    indented_grid(ui, |ui| {
        egui::Grid::new("camera-info")
            .num_columns(2)
            .striped(true)
            .min_col_width(72.0)
            .show(ui, |ui| {
                info_row(
                    ui,
                    "Camera",
                    &join_nonempty(&metadata.make, &metadata.model),
                );
                info_row(
                    ui,
                    "Lens",
                    &join_nonempty(&metadata.lens_make, &metadata.lens_name),
                );
                info_row(
                    ui,
                    "Captured",
                    metadata.captured_at.as_deref().unwrap_or("—"),
                );
                if let Some(raw) = raw {
                    info_row(
                        ui,
                        "Focal length",
                        &format_focal_length(raw.focal_len, raw.focal_len_35mm_equiv),
                    );
                    info_row(ui, "Aperture", &format_aperture(raw.aperture));
                    info_row(ui, "Shutter", &format_shutter(raw.shutter));
                    let iso = if raw.iso_speed > 0 {
                        raw.iso_speed.to_string()
                    } else {
                        "—".to_string()
                    };
                    info_row(ui, "ISO", &iso);
                }
            });
    });

    // Effective GPS section: sidecar override takes precedence over embedded
    // EXIF/LibRaw coordinates; works for both RAW and display images.
    let resolved_gps = effective_gps.or_else(|| {
        raw.and_then(|r| r.gps)
            .and_then(|g| GpsCoordinates::from_libraw(&g))
            .or(metadata.gps)
            .map(|c| (c, false))
    });
    if let Some((coords, is_override)) = resolved_gps {
        show_gps_section(ui, coords, is_override);
    }
}

fn show_gps_section(ui: &mut egui::Ui, coords: GpsCoordinates, is_override: bool) {
    ui.add_space(8.0);
    let heading = if is_override {
        "GPS (override)"
    } else {
        "GPS"
    };
    ui.label(egui::RichText::new(heading).small().strong());
    indented_grid(ui, |ui| {
        egui::Grid::new("gps-info")
            .num_columns(2)
            .striped(true)
            .min_col_width(72.0)
            .show(ui, |ui| {
                info_row(ui, "Latitude", &gps::format_latitude(coords.latitude));
                info_row(ui, "Longitude", &gps::format_longitude(coords.longitude));
                if let Some(alt) = coords.altitude {
                    info_row(ui, "Altitude", &gps::format_altitude(alt));
                }
            });
    });
}

/// One grid row: a weak label column and a value column that truncates when
/// the panel is narrow; the full value is available on hover.
fn info_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(egui::RichText::new(label).weak());
    ui.add(egui::Label::new(value).truncate())
        .on_hover_text(value);
    ui.end_row();
}

/// "a b" trimmed; "—" when both parts are empty.
fn join_nonempty(a: &str, b: &str) -> String {
    let joined = format!("{a} {b}").trim().to_string();
    if joined.is_empty() {
        "—".to_string()
    } else {
        joined
    }
}

/// "105 mm (157 mm equiv)" — the 35mm part only when recorded; "—" when
/// the camera did not record a focal length.
fn format_focal_length(mm: f32, equiv_35mm: Option<u16>) -> String {
    if mm <= 0.0 {
        return "—".to_string();
    }
    match equiv_35mm {
        Some(equiv) => format!("{mm:.0} mm ({equiv} mm equiv)"),
        None => format!("{mm:.0} mm"),
    }
}

/// "f/2.8"; "—" when not recorded (0).
fn format_aperture(aperture: f32) -> String {
    if aperture <= 0.0 {
        return "—".to_string();
    }
    // One decimal, trailing ".0" dropped (f/4, f/2.8).
    if (aperture - aperture.round()).abs() < 0.05 {
        format!("f/{}", aperture.round() as u32)
    } else {
        format!("f/{aperture:.1}")
    }
}

/// "1/100 s" below one second, "2 s" / "1.5 s" at or above; "—" when not
/// recorded (0).
fn format_shutter(shutter: f32) -> String {
    if shutter <= 0.0 {
        return "—".to_string();
    }
    if shutter < 1.0 {
        // 1.0/shutter with f32 noise; shutter speeds are standard values,
        // so rounding to the nearest integer denominator is exact enough.
        format!("1/{} s", (1.0 / shutter).round())
    } else if (shutter - shutter.round()).abs() < 0.05 {
        format!("{} s", shutter.round() as u32)
    } else {
        format!("{shutter:.1} s")
    }
}

/// True when any coordinate component is non-zero (LibRaw "parsed" GPS can
/// carry an all-zero no-fix block).
#[cfg(test)]
fn has_coordinates(gps: &rsraw::GpsInfo) -> bool {
    gps.latitude
        .iter()
        .chain(gps.longitude.iter())
        .any(|v| *v != 0.0)
}

/// "48° 12' 34.5\" N (48.2096°)" — signed degrees/minutes/seconds plus the
/// decimal form. `[deg, min, sec]`; a negative component means the
/// southern/western hemisphere.
#[cfg(test)]
fn format_coordinate(parts: [f32; 3], positive: char, negative: char) -> String {
    let south_or_west = parts.iter().any(|v| *v < 0.0);
    let hemisphere = if south_or_west { negative } else { positive };
    let (deg, min, sec) = (parts[0].abs(), parts[1].abs(), parts[2].abs());
    format!(
        "{}° {:.0}' {:.1}\" {} ({:.4}°)",
        deg,
        min,
        sec,
        hemisphere,
        decimal_degrees(parts)
    )
}

/// Signed decimal degrees from a signed `[deg, min, sec]` triple.
#[cfg(test)]
fn decimal_degrees(parts: [f32; 3]) -> f64 {
    let sign = if parts.iter().any(|v| *v < 0.0) {
        -1.0
    } else {
        1.0
    };
    let (deg, min, sec) = (parts[0].abs(), parts[1].abs(), parts[2].abs());
    sign * (f64::from(deg) + f64::from(min) / 60.0 + f64::from(sec) / 3600.0)
}

/// Formats bytes with binary prefixes (B, KiB, MiB, GiB, TiB), one decimal
/// above plain bytes.
fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

/// Formats a system time as UTC "YYYY-MM-DD HH:MM:SS".
fn format_system_time(time: SystemTime) -> String {
    // Pre-epoch timestamps (files can carry them) fall back to the epoch;
    // good enough for a display column.
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    format_unix_seconds(secs)
}

/// UTC timestamp formatting without a date crate: days-to-civil
/// conversion after Howard Hinnant's "chrono-compatible" algorithms.
fn format_unix_seconds(total_seconds: i64) -> String {
    let days = total_seconds.div_euclid(86_400);
    let seconds_of_day = total_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60
    )
}

/// Year/month/day for a count of days since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sizes_with_binary_prefixes() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(1024 * 1024), "1.0 MiB");
        assert_eq!(format_size(1_500_000), "1.4 MiB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn formats_unix_seconds_as_utc_dates() {
        assert_eq!(format_unix_seconds(0), "1970-01-01 00:00:00");
        assert_eq!(format_unix_seconds(1_750_000_000), "2025-06-15 15:06:40");
        // Leap day: 2024-02-29 is day 19782.
        assert_eq!(format_unix_seconds(19_782 * 86_400), "2024-02-29 00:00:00");
    }

    #[test]
    fn formats_exposure_values() {
        assert_eq!(format_shutter(0.01), "1/100 s");
        assert_eq!(format_shutter(1.0 / 500.0), "1/500 s");
        assert_eq!(format_shutter(1.0), "1 s");
        assert_eq!(format_shutter(1.5), "1.5 s");
        assert_eq!(format_shutter(0.0), "—");
        assert_eq!(format_aperture(2.8), "f/2.8");
        assert_eq!(format_aperture(4.0), "f/4");
        assert_eq!(format_aperture(0.0), "—");
        assert_eq!(
            format_focal_length(105.0, Some(157)),
            "105 mm (157 mm equiv)"
        );
        assert_eq!(format_focal_length(40.0, None), "40 mm");
        assert_eq!(format_focal_length(0.0, None), "—");
    }

    #[test]
    fn joins_make_and_model() {
        assert_eq!(join_nonempty("Nikon", "Z 8"), "Nikon Z 8");
        assert_eq!(join_nonempty("", "40mm F1.4"), "40mm F1.4");
        assert_eq!(join_nonempty("", ""), "—");
    }

    #[test]
    fn formats_gps_coordinates() {
        // North, positive components.
        let north = [47.0, 36.0, 22.0];
        assert_eq!(decimal_degrees(north), 47.0 + 36.0 / 60.0 + 22.0 / 3600.0);
        let formatted = format_coordinate(north, 'N', 'S');
        assert!(
            formatted.starts_with("47° 36' 22.0\" N ("),
            "got: {formatted}"
        );

        // West: all components negative.
        let west = [-122.0, -19.0, -55.0];
        assert_eq!(
            decimal_degrees(west),
            -(122.0 + 19.0 / 60.0 + 55.0 / 3600.0)
        );
        let formatted = format_coordinate(west, 'E', 'W');
        assert!(formatted.contains("122° 19' 55.0\" W"), "got: {formatted}");
        assert!(
            formatted.contains("(-122."),
            "decimal negative, got: {formatted}"
        );
    }

    #[test]
    fn detects_all_zero_gps_blocks() {
        let parsed = rsraw::GpsInfo {
            latitude: [0.0; 3],
            longitude: [0.0; 3],
            gpstimestamp: [0.0; 3],
            altitude: 0.0,
        };
        assert!(!has_coordinates(&parsed));
        let real = rsraw::GpsInfo {
            latitude: [48.0, 0.0, 0.0],
            longitude: [11.0, 0.0, 0.0],
            ..parsed
        };
        assert!(has_coordinates(&real));
    }
}
