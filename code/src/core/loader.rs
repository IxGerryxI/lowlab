//! RAW file loading on top of rsraw/LibRaw.
//!
//! Integration point — decided in the Phase 0 spike
//! (project/DECISIONS.md, "Phase 0 spike results"): LowLab consumes
//! **camera-linear RGB** from LibRaw and owns all color processing in
//! `crate::pipeline`. The LibRaw processing parameters used here:
//!
//! - `output_color = 0` — no output color space, no camera matrix applied
//! - `gamm = [1, 1]` — linear gamma, no toe curve
//! - `no_auto_bright = 1` — no automatic brightness scaling
//! - `use_camera_wb = 0`, `use_auto_wb = 0`, neutral `user_mul` — no white
//!   balance baked in by LibRaw; the pipeline applies as-shot multipliers
//!   itself (channel-level control is also the full-spectrum requirement)
//! - camera matrix disabled — LibRaw's built-in tables proved incomplete
//!   (spike: no Nikon Z 8 entry)
//!
//! As-shot white-balance multipliers (`cam_mul`) are read from metadata and
//! handed to the pipeline as data.
//!
//! Two content kinds reach the UI:
//!
//! - Camera RAW files (see `RAW_EXTENSIONS`) decode through LibRaw into the
//!   pipeline-owned f32 camera-linear buffer (`LoadedRaw`).
//! - Everything else decodes through the `image` crate into final 8-bit
//!   sRGB display bytes (`DecodedImage`) — LowLab is a *viewer* for those
//!   files this phase: no processing, no f32 pipeline, embedded ICC profiles
//!   are not interpreted (sRGB assumed). EXIF orientation is applied.
//!   `ponytail:` full-size JPEGs upload full-size textures; downscale if
//!   huge files ever hitch the preview.

use std::fmt;
use std::fs;
use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use exif::{In, Reader as ExifReader, Tag, Value};
use rsraw::{RawImage, BIT_DEPTH_16};

use crate::core::dng;
use crate::core::gps::{self, GpsCoordinates};
use crate::pipeline::{ColorMatrix, ExportPixels, Histogram, LinearRgbImage};

/// Camera/image metadata needed by the pipeline and the UI.
#[derive(Debug, Clone)]
pub struct RawMetadata {
    pub image: ImageMetadata,
    /// Full sensor dimensions (the decoded preview can be smaller).
    pub sensor_width: u32,
    pub sensor_height: u32,
    /// As-shot white-balance channel multipliers (RGB) recorded by the
    /// camera; degenerate values are normalized by the pipeline.
    pub camera_wb: [f32; 3],
    /// Camera-linear RGB -> working linear Rec.709/sRGB matrix extracted
    /// from LibRaw `color.rgb_cam`, falling back to `ColorMatrix::IDENTITY`
    /// when absent (e.g., cameras missing from LibRaw's built-in tables).
    pub camera_to_srgb: ColorMatrix,
    // Exposure block for the right sidebar. Zero values mean "not
    // recorded by the camera" and render as "—" (see `ui::file_info`).
    pub iso_speed: u32,
    /// Shutter speed in seconds (0.01 = 1/100 s).
    pub shutter: f32,
    /// Aperture as f-number (f/2.8 -> 2.8).
    pub aperture: f32,
    /// Focal length in mm.
    pub focal_len: f32,
    /// 35-mm-format equivalent focal length, when the camera recorded one.
    pub focal_len_35mm_equiv: Option<u16>,
    /// Subject/focus distance in meters when recorded in EXIF; `None` lets
    /// Lensfun vignetting fall back to its standard 1000 m infinity default.
    pub focus_distance: Option<f32>,
    /// True for floating-point LinearRaw DNGs (e.g. HDR/Focus stacks) that
    /// carry genuine unclipped HDR headroom (`> 1.0`) rather than integer
    /// sensor saturation at `1.0`.
    pub is_hdr_float: bool,
    /// Per-channel `[R, G, B]` sensor linearity / saturation ceiling in
    /// LowLab's decoded `f32` camera-linear buffer (`0.65..=1.0`), derived from
    /// LibRaw's `linear_max`, `black`/`cblack`, and post-process `maximum`.
    pub sensor_clip: [f32; 3],
    /// GPS coordinates extracted by LibRaw; `None` when the file has no
    /// GPS data.
    pub gps: Option<rsraw::GpsInfo>,
}

/// Embedded camera/lens metadata used by the Library filters and file info.
#[derive(Debug, Clone, Default)]
pub struct ImageMetadata {
    pub make: String,
    pub model: String,
    pub lens_make: String,
    pub lens_name: String,
    pub lens_spec: Option<String>,
    pub captured_at: Option<String>,
    /// Unix seconds for ordering. EXIF's timezone-free local timestamps are
    /// interpreted as UTC; filesystem timestamps are absolute Unix time.
    pub sort_timestamp: Option<i64>,
    /// EXIF `OffsetTimeOriginal` in seconds east of UTC when recorded by the
    /// camera (e.g. `+7200` for `+02:00`), or `None` when absent.
    pub capture_tz_offset_secs: Option<i64>,
    /// Camera rating from LibRaw maker notes only (not EXIF or XMP).
    pub rating: Option<u8>,
    /// Embedded WGS-84 coordinates parsed from EXIF or LibRaw when valid.
    pub gps: Option<GpsCoordinates>,
    /// True when valid non-zero GPS coordinates are present in EXIF/LibRaw
    /// metadata (mirrors `gps.is_some()`).
    pub has_gps: bool,
}

/// True when LibRaw parsed at least one finite non-zero latitude or longitude
/// component (LibRaw may emit all-zero placeholders when GPS tags are empty).
pub(crate) fn has_gps_coordinates(gps: &rsraw::GpsInfo) -> bool {
    gps.latitude
        .iter()
        .chain(gps.longitude.iter())
        .any(|&v| v.is_finite() && v != 0.0)
}

impl ImageMetadata {
    pub fn has_displayable_info(&self) -> bool {
        !self.make.is_empty()
            || !self.model.is_empty()
            || !self.lens_make.is_empty()
            || !self.lens_name.is_empty()
            || self.captured_at.is_some()
            || self.gps.is_some()
    }

    /// Capture timestamp in seconds used as the base for GPX correlation:
    /// when EXIF `OffsetTimeOriginal` was recorded, returns true UTC Unix
    /// seconds; otherwise returns the camera's wall-clock time as naive Unix
    /// seconds so the user's GPX offset adjusts cleanly from it.
    pub fn gpx_base_timestamp_secs(&self) -> Option<i64> {
        let naive = self
            .captured_at
            .as_deref()
            .and_then(gps::parse_captured_at_secs)?;
        match self.capture_tz_offset_secs {
            Some(tz_offset) => Some(naive - tz_offset),
            None => Some(naive),
        }
    }
}

/// A decoded RAW file: metadata plus an f32 RGB buffer.
///
/// Color-space ownership: directly after `load_preview` the buffer is
/// camera-linear RGB (see module docs). The caller takes full ownership and
/// documents any color-space change it applies (the Phase 1 preview render
/// applies white balance in place — see `crate::core::worker`).
pub struct LoadedRaw {
    pub path: PathBuf,
    pub metadata: RawMetadata,
    pub image: LinearRgbImage,
}

/// A decoded display image (JPEG/PNG/WebP/BMP/GIF/TIFF): final 8-bit sRGB
/// bytes, ready for the texture. `rgb8` doubles as the display preview;
/// the decoding worker renders nothing on top of it (module docs).
pub struct DecodedImage {
    pub path: PathBuf,
    /// Short format label for the UI, e.g. "JPEG".
    pub format: &'static str,
    pub width: u32,
    pub height: u32,
    pub metadata: ImageMetadata,
    /// sRGB display bytes (RGB, row-major).
    pub rgb8: Vec<u8>,
    /// Precomputed 256-bin sRGB + luma histogram (computed off the UI thread).
    pub histogram: Histogram,
}

/// What a finished load hands to the UI, for both content kinds.
pub enum LoadedContent {
    /// A camera RAW's metadata plus its rendered 8-bit sRGB preview bytes.
    /// The immutable `f32` linear preview buffer remains owned by the worker.
    Raw {
        path: PathBuf,
        metadata: RawMetadata,
        preview_rgb: Vec<u8>,
        preview_size: [usize; 2],
        /// Dimensions of the pre-crop `<=2048 px` working preview base (used
        /// by Step 1 crop/spot coordinate transforms).
        pre_crop_size: [usize; 2],
        /// Matched/applied Lensfun profile label when lens correction ran.
        applied_lens_label: Option<String>,
        histogram: Histogram,
    },
    /// A display image; `rgb8`/dimensions are the preview payload.
    Display(DecodedImage),
}

/// File extensions routed to the LibRaw pipeline (case-insensitive,
/// compared without the leading dot). Unknown extensions are treated as
/// display images and fail in `load_display_image` if undecodable.
const RAW_EXTENSIONS: &[&str] = &[
    "3fr", "arw", "cr2", "cr3", "crw", "dcr", "dng", "erf", "fff", "iiq", "kdc", "mef", "mrw",
    "nef", "nrw", "orf", "pef", "raf", "raw", "rw2", "rwl", "sr2", "srf", "srw", "x3f",
];

/// True when `path` must take the LibRaw decode path.
pub fn is_raw_path(path: &Path) -> bool {
    path.extension()
        .map(|ext| {
            RAW_EXTENSIONS
                .iter()
                .any(|raw| ext.to_string_lossy().eq_ignore_ascii_case(raw))
        })
        .unwrap_or(false)
}

/// File extensions the non-RAW display loader accepts (case-insensitive,
/// compared without the leading dot). Mirrors the codec features enabled
/// on the `image` dependency.
const DISPLAY_EXTENSIONS: &[&str] = &["jpeg", "jpg", "png", "webp", "bmp", "gif", "tiff", "tif"];

/// True when `path` decodes through the display-image path.
pub fn is_display_image_path(path: &Path) -> bool {
    path.extension()
        .map(|ext| {
            DISPLAY_EXTENSIONS
                .iter()
                .any(|display| ext.to_string_lossy().eq_ignore_ascii_case(display))
        })
        .unwrap_or(false)
}

/// True when `path` is any image LowLab can decode — the filter for the
/// import dialog's file list.
pub fn is_importable_image(path: &Path) -> bool {
    is_raw_path(path) || is_display_image_path(path)
}

/// Decodes a non-RAW image file into display bytes, applying the EXIF
/// orientation recorded in the file so camera/phone JPEGs show upright.
/// Animated formats decode their first frame.
pub fn load_display_image(path: &Path) -> Result<DecodedImage, LoadError> {
    load_display_image_with_metadata(path, true)
}

pub fn load_display_image_with_metadata(
    path: &Path,
    include_metadata: bool,
) -> Result<DecodedImage, LoadError> {
    let reader = image::ImageReader::open(path).map_err(|source| LoadError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let reader = reader
        .with_guessed_format()
        .map_err(|source| LoadError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let format = reader.format().map(format_name).unwrap_or("Image");

    let mut decoder = reader.into_decoder().map_err(|error| LoadError::Decode {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    let orientation = image::ImageDecoder::orientation(&mut decoder)
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut dynamic =
        image::DynamicImage::from_decoder(decoder).map_err(|error| LoadError::Decode {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    dynamic.apply_orientation(orientation);

    let rgb = dynamic.to_rgb8();
    let width = rgb.width();
    let height = rgb.height();
    let rgb8 = rgb.into_raw();
    let histogram = if include_metadata {
        Histogram::from_srgb_rgb8(&rgb8)
    } else {
        Histogram::default()
    };
    Ok(DecodedImage {
        path: path.to_path_buf(),
        format,
        width,
        height,
        metadata: if include_metadata {
            read_embedded_metadata(path)
        } else {
            ImageMetadata::default()
        },
        rgb8,
        histogram,
    })
}

/// Decoded non-RAW display image prepared for export (preserving 16-bit
/// precision when exporting to 16-bit TIFF or PNG).
pub struct ExportDisplayImage {
    pub width: u32,
    pub height: u32,
    pub pixels: ExportPixels,
}

/// Decodes a non-RAW image file for export, applying EXIF orientation and
/// converting to 16-bit RGB when `prefer_16bit` is true or 8-bit RGB otherwise.
pub fn load_display_image_for_export(
    path: &Path,
    prefer_16bit: bool,
) -> Result<ExportDisplayImage, LoadError> {
    let reader = image::ImageReader::open(path).map_err(|source| LoadError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let reader = reader
        .with_guessed_format()
        .map_err(|source| LoadError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut decoder = reader.into_decoder().map_err(|error| LoadError::Decode {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    let orientation = image::ImageDecoder::orientation(&mut decoder)
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut dynamic =
        image::DynamicImage::from_decoder(decoder).map_err(|error| LoadError::Decode {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    dynamic.apply_orientation(orientation);

    if prefer_16bit {
        let rgb = dynamic.to_rgb16();
        let width = rgb.width();
        let height = rgb.height();
        Ok(ExportDisplayImage {
            width,
            height,
            pixels: ExportPixels::Rgb16(rgb.into_raw()),
        })
    } else {
        let rgb = dynamic.to_rgb8();
        let width = rgb.width();
        let height = rgb.height();
        Ok(ExportDisplayImage {
            width,
            height,
            pixels: ExportPixels::Rgb8(rgb.into_raw()),
        })
    }
}

/// UI-facing name for a decoded format.
fn format_name(format: image::ImageFormat) -> &'static str {
    use image::ImageFormat;
    match format {
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Png => "PNG",
        ImageFormat::WebP => "WebP",
        ImageFormat::Gif => "GIF",
        ImageFormat::Bmp => "BMP",
        ImageFormat::Tiff => "TIFF",
        _ => "Image",
    }
}

/// Loading errors, always annotated with the file they belong to.
#[derive(Debug)]
pub enum LoadError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Decode {
        path: PathBuf,
        message: String,
    },
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Io { path, source } => write!(f, "{}: {source}", path.display()),
            LoadError::Decode { path, message } => write!(f, "{}: {message}", path.display()),
        }
    }
}

impl std::error::Error for LoadError {}

/// Decodes `path` for on-screen preview at half resolution.
///
/// Half resolution keeps interactive decoding around 1–2 s on 45–60 MP sensors;
/// full-resolution export uses [`load_full_raw`].
pub fn load_preview(path: &Path) -> Result<LoadedRaw, LoadError> {
    load_raw_camera_linear(path, true)
}

/// Decodes `path` at full sensor resolution (`half_size = false`) into
/// camera-linear f32 RGB for high-fidelity export.
pub fn load_full_raw(path: &Path) -> Result<LoadedRaw, LoadError> {
    load_raw_camera_linear(path, false)
}

/// Computes camera exposure value `EV_100 = log2(N^2 / t) - log2(ISO / 100)`
/// when valid shutter, aperture, and ISO metadata were recorded.
pub fn exposure_ev_from_metadata(meta: &RawMetadata) -> Option<f32> {
    if !meta.shutter.is_finite()
        || meta.shutter <= 0.0
        || !meta.aperture.is_finite()
        || meta.aperture <= 0.0
        || meta.iso_speed == 0
    {
        return None;
    }
    let ev = (meta.aperture * meta.aperture / meta.shutter).log2()
        - (meta.iso_speed as f32 / 100.0).log2();
    ev.is_finite().then_some(ev)
}

fn load_raw_camera_linear(path: &Path, half_size: bool) -> Result<LoadedRaw, LoadError> {
    let file_bytes = fs::read(path).map_err(|source| LoadError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    let mut raw = RawImage::open(&file_bytes).map_err(|error| LoadError::Decode {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;

    let exif_metadata = read_exif_metadata_from_bytes(&file_bytes);
    let mut metadata = read_raw_metadata(&raw, exif_metadata);
    metadata.focus_distance = read_exif_focus_distance(&file_bytes);

    // Pure-Rust fast path for floating-point LinearRaw DNGs (e.g. LowLab HDR &
    // Focus stacks and Lightroom HDR DNGs): preserves unbounded f32 HDR headroom
    // (> 1.0) and decodes Deflate+FP predictor without requiring C zlib in LibRaw.
    let is_dng = path
        .extension()
        .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("dng"));
    if is_dng {
        if let Some(image) =
            dng::try_decode_float_linear_dng(&file_bytes, half_size).map_err(|message| {
                LoadError::Decode {
                    path: path.to_path_buf(),
                    message,
                }
            })?
        {
            metadata.is_hdr_float = true;
            return Ok(LoadedRaw {
                path: path.to_path_buf(),
                metadata,
                image,
            });
        }
    }

    configure_camera_linear_output(&mut raw, half_size);
    raw.unpack().map_err(|error| LoadError::Decode {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;

    // Snapshot pre-subtraction black levels and per-channel `linear_max` before
    // `process()` runs `subtract_black_internal()` (which zeroes `black`/`cblack`
    // while leaving `linear_max` in raw pre-subtraction ADC units).
    let (pre_black, linear_max) = snapshot_pre_black_and_linear_max(&raw);

    let processed = raw
        .process::<BIT_DEPTH_16>()
        .map_err(|error| LoadError::Decode {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;

    // After `scale_colors()`, `color.maximum` is the exact denominator LibRaw
    // divided every black-subtracted pixel by (`scale_mul = 65535.0 / maximum`).
    let effective_max = raw.as_ref().color.maximum;
    metadata.sensor_clip = compute_sensor_clip(pre_black, linear_max, effective_max);

    let image = convert_to_linear_rgb(&processed).ok_or_else(|| LoadError::Decode {
        path: path.to_path_buf(),
        message: "unexpected processed image layout".to_string(),
    })?;
    // `raw` and `processed` drop here; only the owned f32 buffer lives on.

    Ok(LoadedRaw {
        path: path.to_path_buf(),
        metadata,
        image,
    })
}

/// Configures LibRaw for camera-linear RGB output (module docs).
fn configure_camera_linear_output(raw: &mut RawImage, half_size: bool) {
    raw.set_use_camera_wb(false);
    raw.set_use_camera_matrix(false);
    // Per rsraw docs: half_size must be set before unpack().
    raw.set_half_size(half_size);

    let data = raw.as_mut();
    let params = &mut data.params;
    params.use_auto_wb = 0;
    params.user_mul = [1.0, 1.0, 1.0, 1.0]; // neutral: no WB baked by LibRaw
    params.output_color = 0; // camera-native, no output-space matrix
    params.gamm[0] = 1.0; // linear gamma
    params.gamm[1] = 1.0;
    params.no_auto_bright = 1;
}

/// Reads metadata that must survive into the pipeline/UI.
pub fn read_raw_metadata(raw: &RawImage, exif: ImageMetadata) -> RawMetadata {
    let data = raw.as_ref();
    let lens = raw.lens_info();
    let makernote_lens = c_char_array_to_string(&data.lens.makernotes.Lens);
    let resolved_nikon_lens = resolve_nikon_lens_name(
        data.lens.nikon.LensIDNumber,
        data.lens.nikon.LensFStops,
        data.lens.nikon.MCUVersion,
        data.lens.nikon.LensType,
    );
    let lens_spec = exif
        .lens_spec
        .clone()
        .or_else(|| {
            format_lens_spec(
                data.lens.MinFocal,
                data.lens.MaxFocal,
                data.lens.MaxAp4MinFocal,
                data.lens.MaxAp4MaxFocal,
            )
        })
        .or_else(|| {
            format_lens_spec(
                data.lens.makernotes.MinFocal,
                data.lens.makernotes.MaxFocal,
                data.lens.makernotes.MaxAp4MinFocal,
                data.lens.makernotes.MaxAp4MaxFocal,
            )
        })
        .or_else(|| {
            format_lens_spec(
                data.lens.dng.MinFocal,
                data.lens.dng.MaxFocal,
                data.lens.dng.MaxAp4MinFocal,
                data.lens.dng.MaxAp4MaxFocal,
            )
        });
    let (lens_make, lens_name) = resolve_lens_label(
        &lens.lens_make,
        &exif.lens_make,
        &lens.lens_name,
        &makernote_lens,
        &exif.lens_name,
        resolved_nikon_lens,
        lens_spec.as_deref(),
        data.lens.nikon.LensIDNumber,
    );
    // LibRaw reports a zero timestamp when it found no date; treat that as
    // absent so the filesystem date fallback can still fill it in.
    let datetime = raw.datetime().filter(|_| data.other.timestamp != 0);
    let rating = u8::try_from(data.makernotes.fuji.Rating)
        .ok()
        .filter(|rating| (1..=5).contains(rating));
    // `Err` means LibRaw found no GPS EXIF block.
    let gps = rsraw::GpsInfo::try_from_raw(data.other.parsed_gps).ok();
    let gps_coords = exif
        .gps
        .or_else(|| gps.as_ref().and_then(GpsCoordinates::from_libraw));
    let has_gps = gps_coords.is_some() || exif.has_gps || gps.as_ref().is_some_and(has_gps_coordinates);
    RawMetadata {
        image: ImageMetadata {
            make: first_nonempty(&raw.make(), &exif.make),
            model: first_nonempty(&raw.model(), &exif.model),
            lens_make,
            lens_name,
            lens_spec,
            captured_at: exif
                .captured_at
                .or_else(|| datetime.map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())),
            sort_timestamp: exif
                .sort_timestamp
                .or_else(|| datetime.map(|dt| dt.timestamp())),
            capture_tz_offset_secs: exif.capture_tz_offset_secs,
            rating,
            gps: gps_coords,
            has_gps,
        },
        sensor_width: raw.width(),
        sensor_height: raw.height(),
        camera_wb: [
            data.color.cam_mul[0],
            data.color.cam_mul[1],
            data.color.cam_mul[2],
        ],
        camera_to_srgb: ColorMatrix::from_libraw_rgb_cam(data.color.rgb_cam),
        iso_speed: raw.iso_speed(),
        shutter: raw.shutter(),
        aperture: raw.aperture(),
        focal_len: raw.focal_len(),
        focal_len_35mm_equiv: match lens.focal_length_in_35mm_format {
            0 => None,
            value => Some(value),
        },
        focus_distance: None,
        is_hdr_float: false,
        sensor_clip: [1.0, 1.0, 1.0],
        gps,
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_lens_label(
    libraw_make: &str,
    exif_make: &str,
    libraw_model: &str,
    makernote_model: &str,
    exif_model: &str,
    resolved_nikon: Option<&str>,
    spec: Option<&str>,
    nikon_lens_id: u8,
) -> (String, String) {
    let raw_make = first_nonempty(libraw_make, exif_make);
    let explicit_model = first_nonempty(
        libraw_model,
        &first_nonempty(makernote_model, exif_model),
    );
    if !explicit_model.is_empty() {
        let lens_name = match spec {
            Some(spec) if !explicit_model.to_ascii_lowercase().contains("mm") => {
                format!("{explicit_model} {spec}")
            }
            _ => explicit_model,
        };
        let lens_make = dedupe_lens_make(&raw_make, &lens_name);
        return (lens_make, lens_name);
    }
    if let Some(nikon_name) = resolved_nikon {
        // Resolved Nikon labels already include the manufacturer.
        return (String::new(), nikon_name.to_string());
    }
    if let Some(spec) = spec {
        let lens_name = spec.to_string();
        let lens_make = dedupe_lens_make(&raw_make, &lens_name);
        return (lens_make, lens_name);
    }
    if nikon_lens_id != 0 && nikon_lens_id != u8::MAX {
        let lens_name = format!("Lens ID 0x{nikon_lens_id:02X}");
        let lens_make = if raw_make.is_empty() {
            "Nikon".to_string()
        } else {
            raw_make
        };
        return (lens_make, lens_name);
    }
    (raw_make, String::new())
}

fn dedupe_lens_make(make: &str, name: &str) -> String {
    let make = make.trim();
    if make.is_empty() {
        return String::new();
    }
    let name_lower = name.trim().to_ascii_lowercase();
    let make_lower = make.to_ascii_lowercase();
    if name_lower.starts_with(&make_lower) {
        String::new()
    } else {
        make.to_string()
    }
}

fn format_lens_spec(
    min_focal: f32,
    max_focal: f32,
    max_ap_min: f32,
    max_ap_max: f32,
) -> Option<String> {
    if !min_focal.is_finite() || min_focal <= 0.0 {
        return None;
    }
    let max_focal = if max_focal.is_finite() && max_focal > 0.0 {
        max_focal
    } else {
        min_focal
    };
    let (min_f, max_f) = if min_focal <= max_focal {
        (min_focal, max_focal)
    } else {
        (max_focal, min_focal)
    };
    let focal = if (max_f - min_f).abs() < 0.5 {
        format!("{}mm", format_spec_number(min_f))
    } else {
        format!(
            "{}-{}mm",
            format_spec_number(min_f),
            format_spec_number(max_f)
        )
    };
    if max_ap_min.is_finite() && max_ap_min > 0.0 {
        let max_ap_max = if max_ap_max.is_finite() && max_ap_max > 0.0 {
            max_ap_max
        } else {
            max_ap_min
        };
        let aperture = if (max_ap_max - max_ap_min).abs() < 0.05 {
            format!("f/{}", format_spec_number(max_ap_min))
        } else {
            format!(
                "f/{}-{}",
                format_spec_number(max_ap_min),
                format_spec_number(max_ap_max)
            )
        };
        Some(format!("{focal} {aperture}"))
    } else {
        Some(focal)
    }
}

fn format_spec_number(value: f32) -> String {
    if (value - value.round()).abs() < 0.05 {
        format!("{}", value.round() as u32)
    } else {
        format!("{value:.1}")
    }
}

fn c_char_array_to_string(chars: &[std::ffi::c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|&&ch| ch != 0)
        .map(|&ch| ch as u8)
        .collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// Exact known Nikon maker-note tuples. LibRaw exposes these four stable
/// bytes; the table intentionally has no single-byte LensIDNumber guesses.
/// The first entry is verified against the local NEF and the published
/// 8-byte Nikon composite `82 34 76 A6 38 40 4B 0E`.
fn resolve_nikon_lens_name(id: u8, f_stops: u8, mcu: u8, lens_type: u8) -> Option<&'static str> {
    match (id, f_stops, mcu, lens_type) {
        (0x81, 0x34, 0x4B, 0x0E) => Some("Sigma 150-600mm F5-6.3 DG OS HSM | S"),
        (0x82, 0x34, 0x4B, 0x0E) => Some("Sigma 150-600mm F5-6.3 DG OS HSM | C"),
        (0x8B, 0x40, 0x8D, 0x0E) => Some("AF-S DX VR Zoom-Nikkor 18-200mm f/3.5-5.6G IF-ED"),
        (0x9E, 0x40, 0xA0, 0x0E) => Some("AF-S DX VR Nikkor 18-105mm f/3.5-5.6G ED"),
        (0x9F, 0x58, 0xA1, 0x06) => Some("AF-S DX Nikkor 35mm f/1.8G"),
        (0xA0, 0x40, 0xBB, 0x0E) => Some("AF-S DX Nikkor 18-140mm f/3.5-5.6G ED VR"),
        (0xA1, 0x40, 0xA3, 0x06) => Some("AF-S DX Nikkor 10-24mm f/3.5-4.5G ED"),
        (0xA2, 0x40, 0xBD, 0x0E) => Some("AF-S DX Nikkor 18-55mm f/3.5-5.6G VR II"),
        _ => None,
    }
}

/// Reads standard embedded EXIF fields supported by the EXIF container
/// reader. EXIF ratings are intentionally ignored; RAW ratings come from
/// LibRaw maker notes in `read_raw_metadata`.
pub fn read_embedded_metadata(path: &Path) -> ImageMetadata {
    let Ok(file) = fs::File::open(path) else {
        return ImageMetadata::default();
    };
    let Ok(exif) = ExifReader::new().read_from_container(&mut BufReader::new(file)) else {
        return ImageMetadata::default();
    };
    let mut metadata = image_metadata_from_exif(&exif);
    let (lens_make, lens_name) = resolve_lens_label(
        "",
        &metadata.lens_make,
        "",
        "",
        &metadata.lens_name,
        None,
        metadata.lens_spec.as_deref(),
        0,
    );
    metadata.lens_make = lens_make;
    metadata.lens_name = lens_name;
    metadata
}

pub(crate) fn read_exif_metadata_from_bytes(bytes: &[u8]) -> ImageMetadata {
    let Ok(exif) = ExifReader::new().read_from_container(&mut Cursor::new(bytes)) else {
        return ImageMetadata::default();
    };
    image_metadata_from_exif(&exif)
}

fn read_exif_focus_distance(bytes: &[u8]) -> Option<f32> {
    let exif = ExifReader::new()
        .read_from_container(&mut Cursor::new(bytes))
        .ok()?;
    let field = exif
        .fields()
        .find(|field| field.tag == Tag::SubjectDistance)?;
    let Value::Rational(values) = &field.value else {
        return None;
    };
    let r = values.first()?;
    if r.denom == 0 || r.num == 0 || r.num == u32::MAX {
        return None;
    }
    let meters = r.to_f32();
    (meters.is_finite() && meters > 0.0).then_some(meters)
}

fn image_metadata_from_exif(exif: &exif::Exif) -> ImageMetadata {
    let make = exif_text(exif, &[Tag::Make]).unwrap_or_default();
    let model = exif_text(exif, &[Tag::Model]).unwrap_or_default();
    let lens_make = exif_text(exif, &[Tag::LensMake]).unwrap_or_default();
    let lens_name = exif_text(exif, &[Tag::LensModel]).unwrap_or_default();
    let lens_spec = exif_lens_spec(exif);
    let date = exif_text(
        exif,
        &[Tag::DateTimeOriginal, Tag::DateTimeDigitized, Tag::DateTime],
    )
    .and_then(|value| parse_exif_datetime(&value));
    let capture_tz_offset_secs =
        exif_text(exif, &[Tag::OffsetTimeOriginal]).and_then(|value| parse_exif_offset(&value));
    let offset = capture_tz_offset_secs.unwrap_or(0);
    let gps = exif_gps_coordinates(exif);
    let has_gps = gps.is_some();
    ImageMetadata {
        make,
        model,
        lens_make,
        lens_name,
        lens_spec,
        captured_at: date.as_ref().map(|(formatted, _)| formatted.clone()),
        sort_timestamp: date.map(|(_, timestamp)| timestamp - offset),
        capture_tz_offset_secs,
        rating: None,
        gps,
        has_gps,
    }
}

fn exif_gps_coordinates(exif: &exif::Exif) -> Option<GpsCoordinates> {
    let lat_field = exif.get_field(Tag::GPSLatitude, In::PRIMARY)?;
    let lon_field = exif.get_field(Tag::GPSLongitude, In::PRIMARY)?;
    let lat_abs = exif_dms_rational(&lat_field.value)?;
    let lon_abs = exif_dms_rational(&lon_field.value)?;
    if lat_abs == 0.0 && lon_abs == 0.0 {
        return None;
    }
    let lat_sign = match exif_text(exif, &[Tag::GPSLatitudeRef]).as_deref() {
        Some(s) if s.eq_ignore_ascii_case("S") => -1.0,
        _ => 1.0,
    };
    let lon_sign = match exif_text(exif, &[Tag::GPSLongitudeRef]).as_deref() {
        Some(s) if s.eq_ignore_ascii_case("W") => -1.0,
        _ => 1.0,
    };
    let altitude = exif
        .get_field(Tag::GPSAltitude, In::PRIMARY)
        .and_then(|field| match &field.value {
            Value::Rational(values) => values.first().and_then(|r| {
                (r.denom != 0).then(|| f64::from(r.num) / f64::from(r.denom))
            }),
            _ => None,
        })
        .map(|alt_abs| {
            let below_sea = exif
                .get_field(Tag::GPSAltitudeRef, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0))
                .is_some_and(|v| v == 1);
            if below_sea { -alt_abs } else { alt_abs }
        });
    let coords = GpsCoordinates::new(lat_sign * lat_abs, lon_sign * lon_abs, altitude);
    coords.validate().ok()?;
    Some(coords)
}

fn exif_dms_rational(value: &Value) -> Option<f64> {
    let Value::Rational(values) = value else {
        return None;
    };
    if values.len() < 3 || values[..3].iter().any(|r| r.denom == 0) {
        return None;
    }
    let deg = f64::from(values[0].num) / f64::from(values[0].denom);
    let min = f64::from(values[1].num) / f64::from(values[1].denom);
    let sec = f64::from(values[2].num) / f64::from(values[2].denom);
    let total = deg + min / 60.0 + sec / 3600.0;
    total.is_finite().then_some(total)
}

fn exif_lens_spec(exif: &exif::Exif) -> Option<String> {
    let field = exif
        .fields()
        .find(|field| field.tag == Tag::LensSpecification)?;
    let Value::Rational(values) = &field.value else {
        return None;
    };
    if values.len() < 4 {
        return None;
    }
    let to_f32 = |r: &exif::Rational| {
        if r.denom != 0 {
            r.to_f32()
        } else {
            0.0
        }
    };
    format_lens_spec(
        to_f32(&values[0]),
        to_f32(&values[1]),
        to_f32(&values[2]),
        to_f32(&values[3]),
    )
}

fn exif_text(exif: &exif::Exif, tags: &[Tag]) -> Option<String> {
    tags.iter().find_map(|tag| {
        exif.fields()
            .find(|field| field.tag == *tag)
            .and_then(|field| match &field.value {
                Value::Ascii(values) => values.first(),
                _ => None,
            })
            .map(|value| String::from_utf8_lossy(value).trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

fn parse_exif_datetime(value: &str) -> Option<(String, i64)> {
    let bytes = value.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b':'
        || bytes[7] != b':'
        || bytes[10] != b' '
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let number = |range: std::ops::Range<usize>| {
        std::str::from_utf8(&bytes[range]).ok()?.parse::<i64>().ok()
    };
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if !(1..=12).contains(&month)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let days_in_month = match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(1..=days_in_month).contains(&day) {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let timestamp = days * 86_400 + hour * 3_600 + minute * 60 + second;
    Some((
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"),
        timestamp,
    ))
}

fn parse_exif_offset(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() != 6 || !matches!(bytes[0], b'+' | b'-') || bytes[3] != b':' {
        return None;
    }
    let hours = std::str::from_utf8(&bytes[1..3])
        .ok()?
        .parse::<i64>()
        .ok()?;
    let minutes = std::str::from_utf8(&bytes[4..6])
        .ok()?
        .parse::<i64>()
        .ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    let sign = if bytes[0] == b'+' { 1 } else { -1 };
    Some(sign * (hours * 3_600 + minutes * 60))
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// Days since 1970-01-01, using the Gregorian civil-calendar conversion.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Adds the filesystem date fallback without replacing a real capture time.
pub fn apply_filesystem_date_fallback(path: &Path, metadata: &mut ImageMetadata) {
    if metadata.sort_timestamp.is_some() {
        return;
    }
    metadata.sort_timestamp = fs::metadata(path)
        .ok()
        .and_then(|metadata| metadata.created().ok().or_else(|| metadata.modified().ok()))
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_secs()).ok());
}

fn first_nonempty(primary: &str, fallback: &str) -> String {
    if primary.trim().is_empty() {
        fallback.trim().to_string()
    } else {
        primary.trim().to_string()
    }
}

/// Copies LibRaw's interleaved u16 RGB output into an owned f32 buffer,
/// normalized to [0, 1] (linear light).
fn convert_to_linear_rgb(
    processed: &rsraw::ProcessedImage<BIT_DEPTH_16>,
) -> Option<LinearRgbImage> {
    use rsraw::ImageFormat;

    if processed.image_format() != ImageFormat::Bitmap {
        return None;
    }
    if processed.colors() != 3 || processed.bits() != 16 {
        return None;
    }

    let width = processed.width() as usize;
    let height = processed.height() as usize;
    let samples: &[u16] = processed;
    if samples.len() != width * height * 3 {
        return None;
    }

    let data: Vec<f32> = samples
        .iter()
        .map(|&value| f32::from(value) / 65535.0)
        .collect();
    LinearRgbImage::new(width, height, data)
}

fn snapshot_pre_black_and_linear_max(raw: &RawImage) -> ([u32; 4], [i64; 4]) {
    let color = &raw.as_ref().color;
    let base_black = color.black;
    let pattern_w = color.cblack[4] as usize;
    let pattern_h = color.cblack[5] as usize;
    let pattern_len = pattern_w.saturating_mul(pattern_h);
    let pattern_avg = if pattern_len > 0 && 6 + pattern_len <= color.cblack.len() {
        let sum: u64 = color.cblack[6..6 + pattern_len]
            .iter()
            .map(|&v| u64::from(v))
            .sum();
        (sum / pattern_len as u64) as u32
    } else {
        0
    };
    let pre_black = [
        base_black
            .saturating_add(color.cblack[0])
            .saturating_add(pattern_avg),
        base_black
            .saturating_add(color.cblack[1])
            .saturating_add(pattern_avg),
        base_black
            .saturating_add(color.cblack[2])
            .saturating_add(pattern_avg),
        base_black
            .saturating_add(color.cblack[3])
            .saturating_add(pattern_avg),
    ];
    let linear_max: [i64; 4] = color.linear_max;
    (pre_black, linear_max)
}

/// Computes the normalized `[0.65..=1.0]` per-channel `[R, G, B]` sensor
/// saturation ceiling in LowLab's decoded `f32` camera-linear buffer from
/// LibRaw's pre-process `(pre_black, linear_max)` and post-process
/// `effective_max` (`color.maximum` after `scale_colors()`).
fn compute_sensor_clip(
    pre_black: [u32; 4],
    linear_max: [i64; 4],
    effective_max: u32,
) -> [f32; 3] {
    if effective_max == 0 {
        return [1.0, 1.0, 1.0];
    }
    let denom = effective_max as f32;
    let chan_clip = |idx: usize| -> f32 {
        let lmax = linear_max[idx];
        let blk = i64::from(pre_black[idx]);
        if lmax > blk {
            ((lmax - blk) as f32 / denom).clamp(0.65, 1.0)
        } else {
            1.0
        }
    };
    let r = chan_clip(0);
    let g1 = chan_clip(1);
    let g = if linear_max[3] > i64::from(pre_black[3]) {
        g1.min(chan_clip(3))
    } else {
        g1
    };
    let b = chan_clip(2);
    [r, g, b]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_path(tag: &str, ext: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "lowlab-loader-{tag}-{}.{}",
            std::process::id(),
            ext
        ));
        let _ = fs::remove_file(&path);
        path
    }

    #[test]
    fn raw_routing_matches_extensions_case_insensitively() {
        assert!(is_raw_path(Path::new("/photos/img.nef")));
        assert!(is_raw_path(Path::new("/photos/IMG.NEF")));
        assert!(is_raw_path(Path::new("/photos/dsc_0001.RW2")));
        assert!(!is_raw_path(Path::new("/photos/img.jpg")));
        assert!(!is_raw_path(Path::new("/photos/img")));
        assert!(!is_raw_path(Path::new("/photos/raw-note.docx")));
    }

    #[test]
    fn display_and_import_filters_match_extensions_case_insensitively() {
        assert!(is_display_image_path(Path::new("/card/IMG_0001.JPG")));
        assert!(is_display_image_path(Path::new("/card/a.png")));
        assert!(is_display_image_path(Path::new("/card/a.tiff")));
        assert!(!is_display_image_path(Path::new("/card/a.txt")));
        assert!(!is_display_image_path(Path::new("/card/IMG_0001.NEF")));
        assert!(!is_display_image_path(Path::new("/card/no-extension")));

        assert!(is_importable_image(Path::new("/card/IMG_0001.jpg")));
        assert!(is_importable_image(Path::new("/card/IMG_0002.NEF")));
        assert!(!is_importable_image(Path::new("/card/notes.txt")));
        assert!(!is_importable_image(Path::new("/card/sidecar.nef.xmp")));
    }

    #[test]
    fn parses_exif_dates_and_rejects_invalid_calendar_dates() {
        let (_, timestamp) = parse_exif_datetime("2024:02:29 12:34:56").unwrap();
        assert_eq!(timestamp, 1_709_210_096);
        assert!(parse_exif_datetime("2023:02:29 12:34:56").is_none());
        assert!(parse_exif_datetime("2024:13:01 00:00:00").is_none());
        assert_eq!(parse_exif_offset("+02:30"), Some(9_000));
        assert_eq!(parse_exif_offset("-05:00"), Some(-18_000));
        assert_eq!(parse_exif_offset("25:00"), None);
    }

    #[test]
    fn resolves_only_the_verified_nikon_tuple() {
        assert_eq!(
            resolve_nikon_lens_name(0x82, 0x34, 0x4B, 0x0E),
            Some("Sigma 150-600mm F5-6.3 DG OS HSM | C")
        );
        assert_eq!(resolve_nikon_lens_name(0x82, 0x34, 0x4B, 0x00), None);
        assert_eq!(resolve_nikon_lens_name(0x82, 0x00, 0x00, 0x00), None);
    }

    #[test]
    fn formats_lens_specifications() {
        assert_eq!(
            format_lens_spec(24.0, 105.0, 4.0, 4.0).as_deref(),
            Some("24-105mm f/4")
        );
        assert_eq!(
            format_lens_spec(18.0, 105.0, 3.5, 5.6).as_deref(),
            Some("18-105mm f/3.5-5.6")
        );
        assert_eq!(
            format_lens_spec(50.0, 50.0, 1.8, 1.8).as_deref(),
            Some("50mm f/1.8")
        );
        assert_eq!(format_lens_spec(85.0, 0.0, 0.0, 0.0).as_deref(), Some("85mm"));
        assert_eq!(format_lens_spec(0.0, 0.0, 0.0, 0.0), None);
    }

    #[test]
    fn resolves_lens_label_from_model_makernote_spec_and_id_fallback() {
        // Unknown Nikon Lens ID 0x92 uses the formatted specification instead of "Lens ID 0x92".
        assert_eq!(
            resolve_lens_label("", "", "", "", "", None, Some("24-105mm f/4"), 0x92),
            (String::new(), "24-105mm f/4".to_string())
        );
        // Preserves LensMake when recorded alongside a specification.
        assert_eq!(
            resolve_lens_label("Sigma", "", "", "", "", None, Some("24-105mm f/4"), 0x92),
            ("Sigma".to_string(), "24-105mm f/4".to_string())
        );
        // MakerNotes lens name takes priority over specification and deduplicates manufacturer.
        assert_eq!(
            resolve_lens_label(
                "Nikon",
                "",
                "",
                "Nikon Z 24-120mm f/4 S",
                "",
                None,
                Some("24-120mm f/4"),
                0x92
            ),
            (String::new(), "Nikon Z 24-120mm f/4 S".to_string())
        );
        // Appends specification when model name omits focal length.
        assert_eq!(
            resolve_lens_label("Canon", "", "RF L IS USM", "", "", None, Some("24-105mm f/4"), 0),
            ("Canon".to_string(), "RF L IS USM 24-105mm f/4".to_string())
        );
        // Verified Nikon tuple takes priority over bare specification when no explicit model exists.
        assert_eq!(
            resolve_lens_label(
                "",
                "",
                "",
                "",
                "",
                Some("Sigma 150-600mm F5-6.3 DG OS HSM | C"),
                Some("150-600mm f/5-6.3"),
                0x82
            ),
            (
                String::new(),
                "Sigma 150-600mm F5-6.3 DG OS HSM | C".to_string()
            )
        );
        // Falls back to Lens ID only when neither model, tuple, nor specification exists.
        assert_eq!(
            resolve_lens_label("", "", "", "", "", None, None, 0x92),
            ("Nikon".to_string(), "Lens ID 0x92".to_string())
        );
    }

    #[test]
    fn decodes_png_display_image() {
        let path = temp_path("png", "png");
        image::RgbImage::from_pixel(2, 1, image::Rgb([255u8, 0, 0]))
            .save_with_format(&path, image::ImageFormat::Png)
            .unwrap_or_else(|error| panic!("test setup failed: {error}"));

        let decoded =
            load_display_image(&path).unwrap_or_else(|error| panic!("decode failed: {error}"));
        assert_eq!(decoded.format, "PNG");
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(decoded.rgb8, vec![255, 0, 0, 255, 0, 0]);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn rejects_undecodable_files_as_errors() {
        let path = temp_path("junk", "txt");
        fs::write(&path, b"definitely not an image")
            .unwrap_or_else(|error| panic!("test setup failed: {error}"));
        assert!(load_display_image(&path).is_err());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn has_gps_coordinates_distinguishes_valid_from_zero_placeholders() {
        let zero = rsraw::GpsInfo {
            latitude: [0.0, 0.0, 0.0],
            longitude: [0.0, 0.0, 0.0],
            gpstimestamp: [0.0, 0.0, 0.0],
            altitude: 0.0,
        };
        assert!(!has_gps_coordinates(&zero));

        let valid = rsraw::GpsInfo {
            latitude: [48.0, 12.0, 30.0],
            longitude: [16.0, 22.0, 10.0],
            gpstimestamp: [0.0, 0.0, 0.0],
            altitude: 200.0,
        };
        assert!(has_gps_coordinates(&valid));
    }

    #[test]
    fn compute_sensor_clip_handles_nikon_canon_sony_and_fallback() {
        // Nikon Z default (open.cpp: maximum / 1.07 = 15311, black = 1008, effective_max = 15375).
        let nikon = compute_sensor_clip([1008; 4], [15311; 4], 15375);
        for c in nikon {
            assert!((c - 0.9303).abs() < 1e-3, "unexpected nikon clip {c}");
        }

        // Canon SpecularWhiteLevel (13500, black = 2048, effective_max = 13152).
        let canon = compute_sensor_clip([2048; 4], [13500; 4], 13152);
        for c in canon {
            assert!((c - 0.8707).abs() < 1e-3, "unexpected canon clip {c}");
        }

        // Sony asymmetric 3-channel + G2 lower than G1 -> takes min(G1, G2).
        let sony = compute_sensor_clip([512; 4], [15000, 15400, 15200, 14900], 15871);
        assert!((sony[0] - (14488.0 / 15871.0)).abs() < 1e-4);
        assert!((sony[1] - (14388.0 / 15871.0)).abs() < 1e-4);
        assert!((sony[2] - (14688.0 / 15871.0)).abs() < 1e-4);

        // Missing linear_max or zero effective_max falls back safely to 1.0.
        assert_eq!(compute_sensor_clip([512; 4], [0; 4], 15871), [1.0, 1.0, 1.0]);
        assert_eq!(compute_sensor_clip([512; 4], [15000; 4], 0), [1.0, 1.0, 1.0]);

        // Clamps absurdly low MakerNote values safely at 0.65.
        assert_eq!(compute_sensor_clip([500; 4], [1000; 4], 15000), [0.65, 0.65, 0.65]);
    }

    /// Smoke test on a real RAW file. Ignored by default (needs the file);
    /// run with: cargo test -- --ignored
    #[test]
    #[ignore = "needs a real RAW file at the path below"]
    fn smoke_decode_real_nef() {
        let path = Path::new("/home/gerry/Pictures/Photography/GE0_4785.NEF");
        if !path.exists() {
            panic!("test RAW not found: {}", path.display());
        }
        let loaded = load_preview(path).unwrap_or_else(|error| panic!("decode failed: {error}"));
        assert!(loaded.image.width >= 1000, "unexpected preview width");
        assert!(loaded.image.height >= 1000, "unexpected preview height");
        assert!(loaded.metadata.camera_wb.iter().all(|v| *v >= 0.0));
        assert!(
            !loaded.metadata.image.lens_name.is_empty(),
            "no lens metadata extracted: {:?}",
            loaded.metadata.image
        );
        assert_eq!(
            loaded.metadata.image.lens_name,
            "Sigma 150-600mm F5-6.3 DG OS HSM | C"
        );
        let max = loaded.image.data.iter().copied().fold(0.0f32, f32::max);
        assert!(max > 0.0, "decoded image is all black");
    }
}
