//! Pure-Rust DNG 1.4 Floating-Point LinearRaw writer and fast-path reader
//! (zero new crates — reuses `flate2` pure-Rust Zlib/Deflate and `image` JPEG
//! encoder).
//!
//! Layout of written Linear DNGs (Adobe DNG 1.4 compliant):
//! - **IFD0**: Reduced-resolution 8-bit sRGB thumbnail (`NewSubfileType = 1`,
//!   `<= 256 px`), global camera/DNG tags (`DNGVersion = 1.4.0.0`,
//!   `DNGBackwardVersion = 1.4.0.0`, `UniqueCameraModel`, `ColorMatrix1` D65,
//!   `AsShotNeutral`, `BaselineExposure = 0`), `ExifIFD`, optional `GPSIFD`,
//!   and `SubIFDs = [SubIFD0, SubIFD1]`.
//! - **SubIFD0**: Full-resolution tiled (`256×256`) floating-point `LinearRaw`
//!   (`NewSubfileType = 0`, `PhotometricInterpretation = 34892`,
//!   `SampleFormat = [3, 3, 3]`, `BitsPerSample = 16` or `32`,
//!   `Compression = 8` Deflate, `Predictor = 3` IEEE FP horizontal delta).
//! - **SubIFD1**: Larger sRGB JPEG preview (`NewSubfileType = 1`,
//!   `Compression = 7`, `<= 1600 px`) for crisp Library/external previews.
//!
//! Reader (`try_decode_float_linear_dng`):
//! - Invoked by `loader.rs` on `.dng` files before LibRaw's 16-bit integer
//!   `process()` path so Deflate-compressed and uncompressed floating-point
//!   Linear DNGs (both LowLab's own stacks and external tools like Lightroom
//!   HDR DNGs) preserve exact unbounded `f32` HDR headroom (`> 1.0`) without
//!   linking C `zlib` into LibRaw.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;

use crate::core::gps::{decimal_to_dms, GpsCoordinates};
use crate::core::loader::RawMetadata;
use crate::pipeline::{downscale_linear_to_max_edge, ColorMatrix, LinearRgbImage};

/// Floating-point bit depth for written Linear DNG files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DngBitDepth {
    /// 16-bit IEEE half-float (`f16`): full HDR range up to `65504.0`, ~40–60%
    /// smaller than `f32` (matches Adobe Lightroom HDR DNG default).
    #[default]
    Float16,
    /// 32-bit IEEE single-precision float (`f32`): maximum linear precision.
    Float32,
}

impl DngBitDepth {
    pub const fn bits_per_sample(self) -> u16 {
        match self {
            Self::Float16 => 16,
            Self::Float32 => 32,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Float16 => "16-bit Float (Compact)",
            Self::Float32 => "32-bit Float (Max)",
        }
    }
}

/// Metadata carried into a written Linear DNG (typically copied from the stack
/// reference frame).
#[derive(Clone, Debug)]
pub struct LinearDngMetadata {
    pub make: String,
    pub model: String,
    pub lens_make: String,
    pub lens_name: String,
    pub captured_at: Option<String>,
    pub camera_wb: [f32; 3],
    pub camera_to_srgb: ColorMatrix,
    pub iso_speed: u32,
    pub shutter: f32,
    pub aperture: f32,
    pub focal_len: f32,
    pub focal_len_35mm_equiv: Option<u16>,
    pub focus_distance: Option<f32>,
    pub gps: Option<GpsCoordinates>,
}

impl LinearDngMetadata {
    pub fn from_raw_metadata(meta: &RawMetadata, effective_gps: Option<GpsCoordinates>) -> Self {
        Self {
            make: meta.image.make.clone(),
            model: meta.image.model.clone(),
            lens_make: meta.image.lens_make.clone(),
            lens_name: meta.image.lens_name.clone(),
            captured_at: meta.image.captured_at.clone(),
            camera_wb: meta.camera_wb,
            camera_to_srgb: meta.camera_to_srgb,
            iso_speed: meta.iso_speed,
            shutter: meta.shutter,
            aperture: meta.aperture,
            focal_len: meta.focal_len,
            focal_len_35mm_equiv: meta.focal_len_35mm_equiv,
            focus_distance: meta.focus_distance,
            gps: effective_gps.or(meta.image.gps),
        }
    }
}

const TILE_SIZE: usize = 256;
const IFD0_THUMB_MAX_EDGE: usize = 256;
const SUBIFD1_PREVIEW_MAX_EDGE: usize = 1600;

/// Standard CIE XYZ (D65) -> Linear Rec.709 / sRGB 3×3 matrix.
const XYZ_D65_TO_SRGB: [[f32; 3]; 3] = [
    [3.240_454_2, -1.537_138_5, -0.498_531_4],
    [-0.969_266, 1.876_010_8, 0.041_556],
    [0.055_643_4, -0.204_025_9, 1.057_225_2],
];

// TIFF / DNG Tag IDs
const TAG_NEW_SUBFILE_TYPE: u16 = 254;
const TAG_IMAGE_WIDTH: u16 = 256;
const TAG_IMAGE_LENGTH: u16 = 257;
const TAG_BITS_PER_SAMPLE: u16 = 258;
const TAG_COMPRESSION: u16 = 259;
const TAG_PHOTOMETRIC: u16 = 262;
const TAG_MAKE: u16 = 271;
const TAG_MODEL: u16 = 272;
const TAG_STRIP_OFFSETS: u16 = 273;
const TAG_ORIENTATION: u16 = 274;
const TAG_SAMPLES_PER_PIXEL: u16 = 277;
const TAG_ROWS_PER_STRIP: u16 = 278;
const TAG_STRIP_BYTE_COUNTS: u16 = 279;
const TAG_PLANAR_CONFIG: u16 = 284;
const TAG_SOFTWARE: u16 = 305;
const TAG_DATE_TIME: u16 = 306;
const TAG_PREDICTOR: u16 = 317;
const TAG_TILE_WIDTH: u16 = 322;
const TAG_TILE_LENGTH: u16 = 323;
const TAG_TILE_OFFSETS: u16 = 324;
const TAG_TILE_BYTE_COUNTS: u16 = 325;
const TAG_SUB_IFDS: u16 = 330;
const TAG_SAMPLE_FORMAT: u16 = 339;
const TAG_EXIF_IFD: u16 = 34665;
const TAG_GPS_IFD: u16 = 34853;

// DNG 1.4 Tag IDs
const TAG_DNG_VERSION: u16 = 50706;
const TAG_DNG_BACKWARD_VERSION: u16 = 50707;
const TAG_UNIQUE_CAMERA_MODEL: u16 = 50708;
const TAG_BLACK_LEVEL: u16 = 50714;
const TAG_WHITE_LEVEL: u16 = 50717;
const TAG_DEFAULT_SCALE: u16 = 50718;
const TAG_COLOR_MATRIX_1: u16 = 50721;
const TAG_AS_SHOT_NEUTRAL: u16 = 50728;
const TAG_BASELINE_EXPOSURE: u16 = 50730;
const TAG_CALIBRATION_ILLUMINANT_1: u16 = 50778;
const TAG_BEST_QUALITY_SCALE: u16 = 50780;

// EXIF SubIFD Tags
const TAG_EXPOSURE_TIME: u16 = 33434;
const TAG_F_NUMBER: u16 = 33437;
const TAG_ISO_SPEED: u16 = 34855;
const TAG_DATE_TIME_ORIGINAL: u16 = 36867;
const TAG_SUBJECT_DISTANCE: u16 = 37382;
const TAG_FOCAL_LENGTH: u16 = 37386;
const TAG_FOCAL_LEN_35MM: u16 = 41989;
const TAG_LENS_MAKE: u16 = 42035;
const TAG_LENS_MODEL: u16 = 42036;

// GPS SubIFD Tags
const TAG_GPS_VERSION_ID: u16 = 0;
const TAG_GPS_LATITUDE_REF: u16 = 1;
const TAG_GPS_LATITUDE: u16 = 2;
const TAG_GPS_LONGITUDE_REF: u16 = 3;
const TAG_GPS_LONGITUDE: u16 = 4;
const TAG_GPS_ALTITUDE_REF: u16 = 5;
const TAG_GPS_ALTITUDE: u16 = 6;

// TIFF Field Types
const TYPE_BYTE: u16 = 1;
const TYPE_ASCII: u16 = 2;
const TYPE_SHORT: u16 = 3;
const TYPE_LONG: u16 = 4;
const TYPE_RATIONAL: u16 = 5;
const TYPE_SRATIONAL: u16 = 10;

const PHOTOMETRIC_RGB: u16 = 2;
const PHOTOMETRIC_YCBCR: u16 = 6;
const PHOTOMETRIC_LINEAR_RAW: u16 = 34892;

const COMPRESSION_NONE: u16 = 1;
const COMPRESSION_JPEG: u16 = 7;
const COMPRESSION_DEFLATE: u16 = 8;
const COMPRESSION_DEFLATE_LEGACY: u16 = 32946;

const SAMPLE_FORMAT_FLOAT: u16 = 3;

/// Writes a camera-linear `f32` `LinearRgbImage` to `dest` as a floating-point
/// DNG 1.4 LinearRaw file via an atomic temporary file rename.
pub fn write_linear_dng(
    dest: &Path,
    image: &LinearRgbImage,
    meta: &LinearDngMetadata,
    bit_depth: DngBitDepth,
) -> Result<(), String> {
    let bytes = encode_linear_dng_bytes(image, meta, bit_depth)?;

    let parent = dest
        .parent()
        .ok_or_else(|| format!("destination has no parent directory: {}", dest.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;

    let stem = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "stack.dng".to_string());
    let tmp = parent.join(format!(".{stem}.{}.tmp", std::process::id()));

    let write_res = (|| -> io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {err}", dest.display()));
    }
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {err}", dest.display()));
    }
    Ok(())
}

/// Encodes a floating-point DNG 1.4 LinearRaw file completely in memory.
pub fn encode_linear_dng_bytes(
    image: &LinearRgbImage,
    meta: &LinearDngMetadata,
    bit_depth: DngBitDepth,
) -> Result<Vec<u8>, String> {
    if image.width == 0 || image.height == 0 {
        return Err("cannot write empty Linear DNG".to_string());
    }
    let width = u32::try_from(image.width).map_err(|_| "image width overflows u32".to_string())?;
    let height =
        u32::try_from(image.height).map_err(|_| "image height overflows u32".to_string())?;

    // 1. Compress SubIFD0 tiles in parallel across CPU cores.
    let tiles_x = image.width.div_ceil(TILE_SIZE);
    let tiles_y = image.height.div_ceil(TILE_SIZE);
    let tile_count = tiles_x * tiles_y;
    let compressed_tiles = compress_linear_tiles(image, tiles_x, tiles_y, bit_depth)?;

    // 2. Render embedded sRGB previews (using camera WB + color matrix + soft
    //    HDR rolloff so Library thumbnails & external viewers look natural).
    let (thumb_w, thumb_h, thumb_rgb8) =
        render_embedded_preview_rgb8(image, meta, IFD0_THUMB_MAX_EDGE);
    let (prev_w, prev_h, prev_rgb8) =
        render_embedded_preview_rgb8(image, meta, SUBIFD1_PREVIEW_MAX_EDGE);
    let prev_jpeg = encode_jpeg_rgb8(&prev_rgb8, prev_w, prev_h, 85)?;

    // 3. Assemble Classic Little-Endian TIFF file.
    let mut writer = TiffWriter::new();

    // Write SubIFD0 tile payloads first and record offsets/lengths.
    let mut tile_offsets = Vec::with_capacity(tile_count);
    let mut tile_counts = Vec::with_capacity(tile_count);
    for tile in &compressed_tiles {
        let off = writer.push_bytes(tile)?;
        tile_offsets.push(off);
        tile_counts.push(
            u32::try_from(tile.len()).map_err(|_| "tile size overflows u32".to_string())?,
        );
    }

    // Write IFD0 thumbnail payload and SubIFD1 JPEG preview payload.
    let thumb_offset = writer.push_bytes(&thumb_rgb8)?;
    let thumb_byte_count =
        u32::try_from(thumb_rgb8.len()).map_err(|_| "thumbnail size overflows u32".to_string())?;
    let prev_jpeg_offset = writer.push_bytes(&prev_jpeg)?;
    let prev_jpeg_byte_count =
        u32::try_from(prev_jpeg.len()).map_err(|_| "preview JPEG size overflows u32".to_string())?;

    // Build SubIFD0 (full-resolution float LinearRaw).
    let bps = bit_depth.bits_per_sample();
    let mut subifd0 = IfdBuilder::new();
    subifd0.add_long(TAG_NEW_SUBFILE_TYPE, &[0]);
    subifd0.add_long(TAG_IMAGE_WIDTH, &[width]);
    subifd0.add_long(TAG_IMAGE_LENGTH, &[height]);
    subifd0.add_short(TAG_BITS_PER_SAMPLE, &[bps, bps, bps]);
    subifd0.add_short(TAG_COMPRESSION, &[COMPRESSION_DEFLATE]);
    subifd0.add_short(TAG_PHOTOMETRIC, &[PHOTOMETRIC_LINEAR_RAW]);
    subifd0.add_short(TAG_SAMPLES_PER_PIXEL, &[3]);
    subifd0.add_short(TAG_PLANAR_CONFIG, &[1]);
    subifd0.add_short(TAG_PREDICTOR, &[3]);
    subifd0.add_long(TAG_TILE_WIDTH, &[TILE_SIZE as u32]);
    subifd0.add_long(TAG_TILE_LENGTH, &[TILE_SIZE as u32]);
    subifd0.add_long(TAG_TILE_OFFSETS, &tile_offsets);
    subifd0.add_long(TAG_TILE_BYTE_COUNTS, &tile_counts);
    subifd0.add_short(
        TAG_SAMPLE_FORMAT,
        &[SAMPLE_FORMAT_FLOAT, SAMPLE_FORMAT_FLOAT, SAMPLE_FORMAT_FLOAT],
    );
    subifd0.add_rational(TAG_BLACK_LEVEL, &[(0, 1), (0, 1), (0, 1)]);
    subifd0.add_long(TAG_WHITE_LEVEL, &[1, 1, 1]);
    subifd0.add_rational(TAG_DEFAULT_SCALE, &[(1, 1), (1, 1)]);
    subifd0.add_rational(TAG_BEST_QUALITY_SCALE, &[(1, 1)]);
    let subifd0_offset = writer.write_ifd(&mut subifd0)?;

    // Build SubIFD1 (medium JPEG sRGB preview).
    let mut subifd1 = IfdBuilder::new();
    subifd1.add_long(TAG_NEW_SUBFILE_TYPE, &[1]);
    subifd1.add_long(TAG_IMAGE_WIDTH, &[prev_w]);
    subifd1.add_long(TAG_IMAGE_LENGTH, &[prev_h]);
    subifd1.add_short(TAG_BITS_PER_SAMPLE, &[8, 8, 8]);
    subifd1.add_short(TAG_COMPRESSION, &[COMPRESSION_JPEG]);
    subifd1.add_short(TAG_PHOTOMETRIC, &[PHOTOMETRIC_YCBCR]);
    subifd1.add_long(TAG_STRIP_OFFSETS, &[prev_jpeg_offset]);
    subifd1.add_short(TAG_SAMPLES_PER_PIXEL, &[3]);
    subifd1.add_long(TAG_ROWS_PER_STRIP, &[prev_h]);
    subifd1.add_long(TAG_STRIP_BYTE_COUNTS, &[prev_jpeg_byte_count]);
    subifd1.add_short(TAG_PLANAR_CONFIG, &[1]);
    let subifd1_offset = writer.write_ifd(&mut subifd1)?;

    // Build ExifIFD (camera exposure & lens metadata for downstream HDR/Lensfun).
    let exif_offset = build_exif_ifd(meta)
        .map(|mut ifd| writer.write_ifd(&mut ifd))
        .transpose()?;

    // Build optional GPSIFD.
    let gps_offset = meta
        .gps
        .map(|coords| {
            let mut ifd = build_gps_ifd(coords);
            writer.write_ifd(&mut ifd)
        })
        .transpose()?;

    // Build IFD0 (thumbnail + global DNG 1.4 tags + SubIFD pointers).
    let mut ifd0 = IfdBuilder::new();
    ifd0.add_long(TAG_NEW_SUBFILE_TYPE, &[1]);
    ifd0.add_long(TAG_IMAGE_WIDTH, &[thumb_w]);
    ifd0.add_long(TAG_IMAGE_LENGTH, &[thumb_h]);
    ifd0.add_short(TAG_BITS_PER_SAMPLE, &[8, 8, 8]);
    ifd0.add_short(TAG_COMPRESSION, &[COMPRESSION_NONE]);
    ifd0.add_short(TAG_PHOTOMETRIC, &[PHOTOMETRIC_RGB]);
    if !meta.make.is_empty() {
        ifd0.add_ascii(TAG_MAKE, &meta.make);
    }
    if !meta.model.is_empty() {
        ifd0.add_ascii(TAG_MODEL, &meta.model);
    }
    ifd0.add_long(TAG_STRIP_OFFSETS, &[thumb_offset]);
    ifd0.add_short(TAG_ORIENTATION, &[1]);
    ifd0.add_short(TAG_SAMPLES_PER_PIXEL, &[3]);
    ifd0.add_long(TAG_ROWS_PER_STRIP, &[thumb_h]);
    ifd0.add_long(TAG_STRIP_BYTE_COUNTS, &[thumb_byte_count]);
    ifd0.add_short(TAG_PLANAR_CONFIG, &[1]);
    ifd0.add_ascii(TAG_SOFTWARE, "LowLab");
    if let Some(dt) = meta.captured_at.as_deref() {
        let exif_dt = format_exif_datetime(dt);
        ifd0.add_ascii(TAG_DATE_TIME, &exif_dt);
    }
    ifd0.add_long(TAG_SUB_IFDS, &[subifd0_offset, subifd1_offset]);
    if let Some(off) = exif_offset {
        ifd0.add_long(TAG_EXIF_IFD, &[off]);
    }
    if let Some(off) = gps_offset {
        ifd0.add_long(TAG_GPS_IFD, &[off]);
    }

    // DNG 1.4 mandatory & color calibration tags.
    ifd0.add_byte(TAG_DNG_VERSION, &[1, 4, 0, 0]);
    ifd0.add_byte(TAG_DNG_BACKWARD_VERSION, &[1, 4, 0, 0]);
    let unique_model = unique_camera_model(&meta.make, &meta.model);
    ifd0.add_ascii(TAG_UNIQUE_CAMERA_MODEL, &unique_model);

    let color_matrix_1 = compute_dng_color_matrix_1(&meta.camera_to_srgb);
    let cm_rationals: Vec<(i32, i32)> = color_matrix_1
        .iter()
        .flatten()
        .map(|&v| float_to_srational(v, 10_000))
        .collect();
    ifd0.add_srational(TAG_COLOR_MATRIX_1, &cm_rationals);
    ifd0.add_short(TAG_CALIBRATION_ILLUMINANT_1, &[21]); // D65

    let neutral = compute_as_shot_neutral(meta.camera_wb);
    let neutral_rationals: Vec<(u32, u32)> = neutral
        .iter()
        .map(|&v| float_to_rational(v, 1_000_000))
        .collect();
    ifd0.add_rational(TAG_AS_SHOT_NEUTRAL, &neutral_rationals);
    ifd0.add_srational(TAG_BASELINE_EXPOSURE, &[(0, 1)]);

    let ifd0_offset = writer.write_ifd(&mut ifd0)?;
    writer.patch_first_ifd_offset(ifd0_offset);
    Ok(writer.into_bytes())
}

/// Fast-path reader for floating-point `LinearRaw` DNG files (`SampleFormat=3`,
/// `PhotometricInterpretation=34892`, 3-channel RGB, `f16`/`f24`/`f32`,
/// uncompressed or Deflate with FP predictor `1/3/34894/34895`, striped or tiled).
///
/// Returns `Ok(None)` for non-float / Bayer / non-LinearRaw DNGs so the caller
/// falls through to LibRaw's standard decode path.
pub fn try_decode_float_linear_dng(
    bytes: &[u8],
    half_size: bool,
) -> Result<Option<LinearRgbImage>, String> {
    let Some(reader) = TiffReader::open(bytes) else {
        return Ok(None);
    };
    let Some(first_ifd_offset) = reader.first_ifd_offset() else {
        return Ok(None);
    };

    // Inspect IFD0 and any SubIFDs referenced by IFD0.
    let Ok(ifd0) = reader.parse_ifd(first_ifd_offset) else {
        return Ok(None);
    };
    let mut candidates = Vec::new();
    candidates.push(ifd0.clone());
    if let Some(sub_offsets) = reader.read_u32_list(&ifd0, TAG_SUB_IFDS) {
        for off in sub_offsets {
            if let Ok(sub) = reader.parse_ifd(off) {
                candidates.push(sub);
            }
        }
    }

    // Select the primary full-resolution float LinearRaw IFD (`NewSubfileType == 0`).
    let target = candidates.into_iter().find(|ifd| {
        let subfile = reader.read_u32_first(ifd, TAG_NEW_SUBFILE_TYPE).unwrap_or(0);
        let photo = reader.read_u32_first(ifd, TAG_PHOTOMETRIC).unwrap_or(0);
        let samples = reader.read_u32_first(ifd, TAG_SAMPLES_PER_PIXEL).unwrap_or(0);
        let sample_fmt = reader.read_u32_first(ifd, TAG_SAMPLE_FORMAT).unwrap_or(1);
        subfile == 0
            && photo == u32::from(PHOTOMETRIC_LINEAR_RAW)
            && samples == 3
            && sample_fmt == u32::from(SAMPLE_FORMAT_FLOAT)
    });

    let Some(ifd) = target else {
        return Ok(None);
    };

    let width = reader
        .read_u32_first(&ifd, TAG_IMAGE_WIDTH)
        .ok_or_else(|| "Linear DNG missing ImageWidth".to_string())? as usize;
    let height = reader
        .read_u32_first(&ifd, TAG_IMAGE_LENGTH)
        .ok_or_else(|| "Linear DNG missing ImageLength".to_string())? as usize;
    if width == 0 || height == 0 {
        return Err("Linear DNG has zero dimensions".to_string());
    }

    let bps = reader
        .read_u32_first(&ifd, TAG_BITS_PER_SAMPLE)
        .ok_or_else(|| "Linear DNG missing BitsPerSample".to_string())? as usize;
    if bps != 16 && bps != 24 && bps != 32 {
        return Err(format!("unsupported float Linear DNG bit depth: {bps}"));
    }
    let bytes_per_sample = bps / 8;

    let compression = reader
        .read_u32_first(&ifd, TAG_COMPRESSION)
        .unwrap_or(u32::from(COMPRESSION_NONE)) as u16;
    if compression != COMPRESSION_NONE
        && compression != COMPRESSION_DEFLATE
        && compression != COMPRESSION_DEFLATE_LEGACY
    {
        return Err(format!(
            "unsupported float Linear DNG compression: {compression}"
        ));
    }

    let predictor = reader.read_u32_first(&ifd, TAG_PREDICTOR).unwrap_or(1) as u16;
    let planar = reader.read_u32_first(&ifd, TAG_PLANAR_CONFIG).unwrap_or(1);
    if planar != 1 {
        return Err(format!("unsupported PlanarConfiguration: {planar}"));
    }

    let pixel_count = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| "Linear DNG dimensions overflow".to_string())?;
    let mut output = vec![0.0_f32; pixel_count];

    if let (Some(tw), Some(th), Some(offsets), Some(counts)) = (
        reader.read_u32_first(&ifd, TAG_TILE_WIDTH),
        reader.read_u32_first(&ifd, TAG_TILE_LENGTH),
        reader.read_u32_list(&ifd, TAG_TILE_OFFSETS),
        reader.read_u32_list(&ifd, TAG_TILE_BYTE_COUNTS),
    ) {
        let tile_w = tw as usize;
        let tile_h = th as usize;
        if tile_w == 0 || tile_h == 0 || offsets.len() != counts.len() {
            return Err("malformed Linear DNG tile table".to_string());
        }
        decode_tiles_parallel(
            bytes,
            reader.big_endian,
            width,
            height,
            tile_w,
            tile_h,
            bytes_per_sample,
            compression,
            predictor,
            &offsets,
            &counts,
            &mut output,
        )?;
    } else if let (Some(offsets), Some(counts)) = (
        reader.read_u32_list(&ifd, TAG_STRIP_OFFSETS),
        reader.read_u32_list(&ifd, TAG_STRIP_BYTE_COUNTS),
    ) {
        let rows_per_strip = reader
            .read_u32_first(&ifd, TAG_ROWS_PER_STRIP)
            .map(|r| r as usize)
            .unwrap_or(height)
            .max(1);
        if offsets.len() != counts.len() {
            return Err("malformed Linear DNG strip table".to_string());
        }
        decode_strips(
            bytes,
            reader.big_endian,
            width,
            height,
            rows_per_strip,
            bytes_per_sample,
            compression,
            predictor,
            &offsets,
            &counts,
            &mut output,
        )?;
    } else {
        return Err("Linear DNG has neither tile nor strip offsets".to_string());
    }

    let full = LinearRgbImage::new(width, height, output)
        .ok_or_else(|| "Linear DNG buffer size mismatch".to_string())?;
    if half_size && width >= 4 && height >= 4 {
        Ok(Some(box_downscale_half(&full)))
    } else {
        Ok(Some(full))
    }
}

fn box_downscale_half(src: &LinearRgbImage) -> LinearRgbImage {
    let dst_w = (src.width / 2).max(1);
    let dst_h = (src.height / 2).max(1);
    let mut dst = vec![0.0_f32; dst_w * dst_h * 3];
    for y in 0..dst_h {
        let sy0 = y * 2;
        let sy1 = (sy0 + 1).min(src.height - 1);
        let row0 = sy0 * src.width;
        let row1 = sy1 * src.width;
        let drow = y * dst_w;
        for x in 0..dst_w {
            let sx0 = x * 2;
            let sx1 = (sx0 + 1).min(src.width - 1);
            let i00 = (row0 + sx0) * 3;
            let i10 = (row0 + sx1) * 3;
            let i01 = (row1 + sx0) * 3;
            let i11 = (row1 + sx1) * 3;
            let di = (drow + x) * 3;
            for c in 0..3 {
                dst[di + c] = 0.25
                    * (src.data[i00 + c]
                        + src.data[i10 + c]
                        + src.data[i01 + c]
                        + src.data[i11 + c]);
            }
        }
    }
    LinearRgbImage {
        width: dst_w,
        height: dst_h,
        data: dst,
    }
}

fn compress_linear_tiles(
    image: &LinearRgbImage,
    tiles_x: usize,
    tiles_y: usize,
    bit_depth: DngBitDepth,
) -> Result<Vec<Vec<u8>>, String> {
    let tile_count = tiles_x * tiles_y;
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 16))
        .unwrap_or(1)
        .min(tile_count.max(1));

    let mut results: Vec<Result<Vec<u8>, String>> = (0..tile_count).map(|_| Ok(Vec::new())).collect();

    if threads <= 1 {
        for (idx, slot) in results.iter_mut().enumerate() {
            let tx = idx % tiles_x;
            let ty = idx / tiles_x;
            *slot = encode_single_tile(image, tx, ty, bit_depth);
        }
    } else {
        let chunk = tile_count.div_ceil(threads).max(1);
        std::thread::scope(|scope| {
            for (chunk_idx, slice) in results.chunks_mut(chunk).enumerate() {
                let start = chunk_idx * chunk;
                scope.spawn(move || {
                    for (local, slot) in slice.iter_mut().enumerate() {
                        let idx = start + local;
                        let tx = idx % tiles_x;
                        let ty = idx / tiles_x;
                        *slot = encode_single_tile(image, tx, ty, bit_depth);
                    }
                });
            }
        });
    }

    results.into_iter().collect()
}

fn encode_single_tile(
    image: &LinearRgbImage,
    tx: usize,
    ty: usize,
    bit_depth: DngBitDepth,
) -> Result<Vec<u8>, String> {
    let bps = match bit_depth {
        DngBitDepth::Float16 => 2usize,
        DngBitDepth::Float32 => 4usize,
    };
    let row_samples = TILE_SIZE * 3;
    let row_bytes = row_samples * bps;
    let mut raw_tile = vec![0u8; TILE_SIZE * row_bytes];
    let mut row_scratch = vec![0u8; row_bytes];

    let x0 = tx * TILE_SIZE;
    let y0 = ty * TILE_SIZE;
    let copy_w = (image.width - x0).min(TILE_SIZE);
    let copy_h = (image.height - y0).min(TILE_SIZE);

    for row in 0..TILE_SIZE {
        let dst_row = &mut raw_tile[row * row_bytes..(row + 1) * row_bytes];
        row_scratch.fill(0);
        if row < copy_h {
            let src_y = y0 + row;
            let src_start = (src_y * image.width + x0) * 3;
            let src_slice = &image.data[src_start..src_start + copy_w * 3];
            match bit_depth {
                DngBitDepth::Float16 => {
                    for (i, &val) in src_slice.iter().enumerate() {
                        let bits = f32_to_f16_bits(val);
                        let be = bits.to_be_bytes();
                        row_scratch[i * 2] = be[0];
                        row_scratch[i * 2 + 1] = be[1];
                    }
                }
                DngBitDepth::Float32 => {
                    for (i, &val) in src_slice.iter().enumerate() {
                        let clamped = if val.is_finite() && val > 0.0 {
                            val
                        } else {
                            0.0
                        };
                        let be = clamped.to_be_bytes();
                        let off = i * 4;
                        row_scratch[off..off + 4].copy_from_slice(&be);
                    }
                }
            }
        }
        encode_fp_predictor_row(&row_scratch, dst_row, TILE_SIZE, 3, bps);
    }

    let mut encoder = ZlibEncoder::new(Vec::with_capacity(raw_tile.len() / 2), Compression::fast());
    encoder
        .write_all(&raw_tile)
        .map_err(|e| format!("DNG deflate compression failed: {e}"))?;
    encoder
        .finish()
        .map_err(|e| format!("DNG deflate finish failed: {e}"))
}

/// TIFF Technical Note 3 floating-point horizontal differencing predictor
/// (`Predictor = 3`): splits big-endian sample bytes into byte planes
/// (MSB plane first, LSB plane last) and applies horizontal delta coding with
/// stride `channels`.
pub(crate) fn encode_fp_predictor_row(
    src_be: &[u8],
    dst: &mut [u8],
    cols: usize,
    channels: usize,
    bytes_per_sample: usize,
) {
    let row_samples = cols * channels;
    debug_assert_eq!(src_be.len(), row_samples * bytes_per_sample);
    debug_assert_eq!(dst.len(), row_samples * bytes_per_sample);

    // 1. De-interleave big-endian bytes into byte planes.
    for s in 0..row_samples {
        let base = s * bytes_per_sample;
        for b in 0..bytes_per_sample {
            dst[b * row_samples + s] = src_be[base + b];
        }
    }

    // 2. Horizontal byte differencing in reverse with stride `channels`.
    let total = dst.len();
    for i in (channels..total).rev() {
        dst[i] = dst[i].wrapping_sub(dst[i - channels]);
    }
}

/// Inverse of [`encode_fp_predictor_row`], matching LibRaw `fp_dng.cpp`
/// `DecodeFPDelta` for `Predictor = 3` (`x_factor = 1`), `34894` (`2`), and
/// `34895` (`4`). Writes decoded big-endian sample bytes into `dst_be`.
pub(crate) fn decode_fp_predictor_row(
    src_mut: &mut [u8],
    dst_be: &mut [u8],
    cols: usize,
    channels: usize,
    bytes_per_sample: usize,
    x_factor: usize,
) {
    let stride = channels * x_factor;
    let total = src_mut.len();
    for i in stride..total {
        src_mut[i] = src_mut[i].wrapping_add(src_mut[i - stride]);
    }

    let row_samples = cols * channels;
    for s in 0..row_samples {
        let base = s * bytes_per_sample;
        for b in 0..bytes_per_sample {
            dst_be[base + b] = src_mut[b * row_samples + s];
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_tiles_parallel(
    file_bytes: &[u8],
    big_endian: bool,
    width: usize,
    height: usize,
    tile_w: usize,
    tile_h: usize,
    bytes_per_sample: usize,
    compression: u16,
    predictor: u16,
    offsets: &[u32],
    counts: &[u32],
    output: &mut [f32],
) -> Result<(), String> {
    let tiles_x = width.div_ceil(tile_w);
    let tiles_y = height.div_ceil(tile_h);
    let expected = tiles_x * tiles_y;
    if offsets.len() < expected {
        return Err("Linear DNG has fewer tiles than required".to_string());
    }

    let decode_tile = |tile_idx: usize| -> Result<Vec<f32>, String> {
        let off = offsets[tile_idx] as usize;
        let len = counts[tile_idx] as usize;
        let end = off
            .checked_add(len)
            .ok_or_else(|| "Linear DNG tile offset overflow".to_string())?;
        if end > file_bytes.len() {
            return Err("Linear DNG tile extends past EOF".to_string());
        }
        let tile_data = decompress_block(&file_bytes[off..end], compression)?;
        let ty = tile_idx / tiles_x;
        let rows_in_tile = (height - ty * tile_h).min(tile_h);
        decode_float_block(
            &tile_data,
            tile_w,
            rows_in_tile,
            bytes_per_sample,
            big_endian,
            compression,
            predictor,
        )
    };

    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 16))
        .unwrap_or(1)
        .min(expected.max(1));

    let mut decoded_tiles: Vec<Result<Vec<f32>, String>> = (0..expected).map(|_| Ok(Vec::new())).collect();
    if threads <= 1 {
        for (idx, slot) in decoded_tiles.iter_mut().enumerate() {
            *slot = decode_tile(idx);
        }
    } else {
        let chunk = expected.div_ceil(threads).max(1);
        std::thread::scope(|scope| {
            for (chunk_idx, slice) in decoded_tiles.chunks_mut(chunk).enumerate() {
                let start = chunk_idx * chunk;
                let decode_ref = &decode_tile;
                scope.spawn(move || {
                    for (local, slot) in slice.iter_mut().enumerate() {
                        *slot = decode_ref(start + local);
                    }
                });
            }
        });
    }

    for (tile_idx, res) in decoded_tiles.into_iter().enumerate() {
        let tile_floats = res?;
        let tx = tile_idx % tiles_x;
        let ty = tile_idx / tiles_x;
        let x0 = tx * tile_w;
        let y0 = ty * tile_h;
        let copy_w = (width - x0).min(tile_w);
        let copy_h = (height - y0).min(tile_h);
        for row in 0..copy_h {
            let src_start = row * tile_w * 3;
            let dst_start = ((y0 + row) * width + x0) * 3;
            output[dst_start..dst_start + copy_w * 3]
                .copy_from_slice(&tile_floats[src_start..src_start + copy_w * 3]);
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_strips(
    file_bytes: &[u8],
    big_endian: bool,
    width: usize,
    height: usize,
    rows_per_strip: usize,
    bytes_per_sample: usize,
    compression: u16,
    predictor: u16,
    offsets: &[u32],
    counts: &[u32],
    output: &mut [f32],
) -> Result<(), String> {
    let strips = height.div_ceil(rows_per_strip);
    if offsets.len() < strips {
        return Err("Linear DNG has fewer strips than required".to_string());
    }
    for strip_idx in 0..strips {
        let y0 = strip_idx * rows_per_strip;
        let rows = (height - y0).min(rows_per_strip);
        let off = offsets[strip_idx] as usize;
        let len = counts[strip_idx] as usize;
        let end = off
            .checked_add(len)
            .ok_or_else(|| "Linear DNG strip offset overflow".to_string())?;
        if end > file_bytes.len() {
            return Err("Linear DNG strip extends past EOF".to_string());
        }
        let strip_data = decompress_block(&file_bytes[off..end], compression)?;
        let floats = decode_float_block(
            &strip_data,
            width,
            rows,
            bytes_per_sample,
            big_endian,
            compression,
            predictor,
        )?;
        let dst_start = y0 * width * 3;
        output[dst_start..dst_start + rows * width * 3].copy_from_slice(&floats);
    }
    Ok(())
}

fn decompress_block(raw: &[u8], compression: u16) -> Result<Vec<u8>, String> {
    if compression == COMPRESSION_NONE {
        return Ok(raw.to_vec());
    }
    let mut decoder = ZlibDecoder::new(raw);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|e| format!("Linear DNG zlib decompression failed: {e}"))?;
    Ok(out)
}

fn decode_float_block(
    block: &[u8],
    cols: usize,
    rows: usize,
    bytes_per_sample: usize,
    big_endian: bool,
    compression: u16,
    predictor: u16,
) -> Result<Vec<f32>, String> {
    let row_samples = cols * 3;
    let row_bytes = row_samples * bytes_per_sample;
    let needed = rows * row_bytes;
    if block.len() < needed {
        return Err("Linear DNG block shorter than expected".to_string());
    }

    let uses_fp_predictor = compression != COMPRESSION_NONE
        && matches!(predictor, 3 | 34894 | 34895);
    let x_factor = match predictor {
        34894 => 2usize,
        34895 => 4usize,
        _ => 1usize,
    };

    let mut out = vec![0.0_f32; rows * row_samples];
    let mut row_src = vec![0u8; row_bytes];
    let mut row_be = vec![0u8; row_bytes];

    for r in 0..rows {
        let slice = &block[r * row_bytes..(r + 1) * row_bytes];
        let dst = &mut out[r * row_samples..(r + 1) * row_samples];
        if uses_fp_predictor {
            row_src.copy_from_slice(slice);
            decode_fp_predictor_row(&mut row_src, &mut row_be, cols, 3, bytes_per_sample, x_factor);
            // Decoded FP predictor bytes are always in big-endian byte order.
            expand_float_samples(&row_be, dst, bytes_per_sample, true);
        } else {
            expand_float_samples(slice, dst, bytes_per_sample, big_endian);
        }
    }
    Ok(out)
}

fn expand_float_samples(src: &[u8], dst: &mut [f32], bytes_per_sample: usize, big_endian: bool) {
    match bytes_per_sample {
        2 => {
            for (slot, chunk) in dst.iter_mut().zip(src.as_chunks::<2>().0) {
                let bits = if big_endian {
                    u16::from_be_bytes(*chunk)
                } else {
                    u16::from_le_bytes(*chunk)
                };
                let val = f16_bits_to_f32(bits);
                *slot = if val.is_finite() { val.max(0.0) } else { 0.0 };
            }
        }
        3 => {
            for (slot, chunk) in dst.iter_mut().zip(src.as_chunks::<3>().0) {
                let be = if big_endian {
                    *chunk
                } else {
                    [chunk[2], chunk[1], chunk[0]]
                };
                let val = f24_be_to_f32(be);
                *slot = if val.is_finite() { val.max(0.0) } else { 0.0 };
            }
        }
        4 => {
            for (slot, chunk) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                let val = if big_endian {
                    f32::from_be_bytes(*chunk)
                } else {
                    f32::from_le_bytes(*chunk)
                };
                *slot = if val.is_finite() { val.max(0.0) } else { 0.0 };
            }
        }
        _ => {}
    }
}

/// Converts a non-negative `f32` linear radiance value to IEEE-754 binary16
/// (`f16`) bits with round-to-nearest-even, clamping negatives to `0.0` and
/// overflow to max finite `f16` (`65504.0`, `0x7BFF`).
pub fn f32_to_f16_bits(value: f32) -> u16 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    if value >= 65504.0 {
        return 0x7BFF;
    }
    let bits = value.to_bits();
    let exp = ((bits >> 23) & 0xFF) as i32;
    let mant = bits & 0x007F_FFFF;

    let half_exp = exp - 127 + 15;
    if half_exp <= 0 {
        // Subnormal or underflow to zero.
        if half_exp < -10 {
            return 0;
        }
        let full_mant = mant | 0x0080_0000;
        let shift = (14 - half_exp) as u32;
        let half_mant = full_mant >> shift;
        let remainder = full_mant & ((1u32 << shift) - 1);
        let halfway = 1u32 << (shift - 1);
        let rounded = if remainder > halfway || (remainder == halfway && (half_mant & 1) != 0) {
            half_mant + 1
        } else {
            half_mant
        };
        return rounded as u16;
    }
    if half_exp >= 31 {
        return 0x7BFF;
    }
    let half_mant = mant >> 13;
    let remainder = mant & 0x1FFF;
    let rounded = if remainder > 0x1000 || (remainder == 0x1000 && (half_mant & 1) != 0) {
        ((half_exp as u32) << 10) + half_mant + 1
    } else {
        ((half_exp as u32) << 10) | half_mant
    };
    (rounded.min(0x7BFF)) as u16
}

/// Converts IEEE-754 binary16 (`f16`) bits back to `f32`.
pub fn f16_bits_to_f32(half: u16) -> f32 {
    let sign = u32::from((half >> 15) & 1) << 31;
    let exp = i32::from((half >> 10) & 0x1F);
    let mut mant = u32::from(half & 0x03FF);

    let bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut e = -14i32;
            while (mant & 0x0400) == 0 {
                mant <<= 1;
                e -= 1;
            }
            mant &= !0x0400;
            sign | (((e + 127) as u32) << 23) | (mant << 13)
        }
    } else if exp == 31 {
        if mant == 0 {
            sign | (0xFF << 23)
        } else {
            0 // NaN -> 0
        }
    } else {
        sign | (((exp + (127 - 15)) as u32) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

/// Converts Adobe DNG 24-bit big-endian floating-point (`1+7+16`) to `f32`.
fn f24_be_to_f32(be: [u8; 3]) -> f32 {
    let sign = u32::from((be[0] >> 7) & 1) << 31;
    let mut exp = i32::from(be[0] & 0x7F);
    let mut mant = (u32::from(be[1]) << 8) | u32::from(be[2]);

    let bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            while (mant & 0x0001_0000) == 0 {
                mant <<= 1;
                exp -= 1;
            }
            exp += 1;
            mant &= !0x0001_0000;
            sign | (((exp + (128 - 64)) as u32) << 23) | (mant << 7)
        }
    } else if exp == 127 {
        if mant == 0 {
            sign | (0xFF << 23)
        } else {
            0
        }
    } else {
        sign | (((exp + (128 - 64)) as u32) << 23) | (mant << 7)
    };
    f32::from_bits(bits)
}

/// Renders a tone-mapped 8-bit sRGB preview for embedding in IFD0 / SubIFD1
/// using the reference frame's camera WB and color matrix plus gentle HDR
/// shoulder compression so highlights > 1.0 still look clean in thumbnails.
fn render_embedded_preview_rgb8(
    image: &LinearRgbImage,
    meta: &LinearDngMetadata,
    max_edge: usize,
) -> (u32, u32, Vec<u8>) {
    let scaled = downscale_linear_to_max_edge(image, max_edge);
    let wb = normalize_wb_for_preview(meta.camera_wb);
    let m = meta.camera_to_srgb.0;
    let mut rgb8 = vec![0u8; scaled.width * scaled.height * 3];

    for (dst, src) in rgb8
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(scaled.data.as_chunks::<3>().0)
    {
        let r0 = src[0].max(0.0) * wb[0];
        let g0 = src[1].max(0.0) * wb[1];
        let b0 = src[2].max(0.0) * wb[2];

        let r = (m[0][0] * r0 + m[0][1] * g0 + m[0][2] * b0).max(0.0);
        let g = (m[1][0] * r0 + m[1][1] * g0 + m[1][2] * b0).max(0.0);
        let b = (m[2][0] * r0 + m[2][1] * g0 + m[2][2] * b0).max(0.0);

        // Smooth Reinhard shoulder above 0.8 so HDR stacks preview nicely
        // without clipping the sky to flat white.
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        let scale = if y > 0.8 {
            let excess = y - 0.8;
            let mapped = 0.8 + 0.2 * (excess / (excess + 0.5));
            mapped / y
        } else {
            1.0
        };
        dst[0] = linear_to_srgb_u8(r * scale);
        dst[1] = linear_to_srgb_u8(g * scale);
        dst[2] = linear_to_srgb_u8(b * scale);
    }

    (scaled.width as u32, scaled.height as u32, rgb8)
}

fn normalize_wb_for_preview(wb: [f32; 3]) -> [f32; 3] {
    if wb.iter().all(|&v| v.is_finite() && v > 0.0) {
        let max = wb[0].max(wb[1]).max(wb[2]);
        [wb[0] / max, wb[1] / max, wb[2] / max]
    } else {
        [1.0, 1.0, 1.0]
    }
}

#[inline]
fn linear_to_srgb_u8(v: f32) -> u8 {
    let c = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    let enc = if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (enc * 255.0 + 0.5) as u8
}

fn encode_jpeg_rgb8(rgb8: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .encode(rgb8, width, height, ExtendedColorType::Rgb8)
        .map_err(|e| format!("failed to encode DNG preview JPEG: {e}"))?;
    Ok(out)
}

/// Computes DNG `ColorMatrix1` (`XYZ_D65 -> CameraLinear`) from LowLab's
/// `camera_to_srgb` (`CameraLinear -> LinearSRGB`).
fn compute_dng_color_matrix_1(camera_to_srgb: &ColorMatrix) -> [[f32; 3]; 3] {
    let inv = invert_3x3(camera_to_srgb.0).unwrap_or(ColorMatrix::IDENTITY.0);
    mul_3x3(inv, XYZ_D65_TO_SRGB)
}

fn invert_3x3(m: [[f32; 3]; 3]) -> Option<[[f32; 3]; 3]> {
    let c00 = m[1][1] * m[2][2] - m[1][2] * m[2][1];
    let c01 = -(m[1][0] * m[2][2] - m[1][2] * m[2][0]);
    let c02 = m[1][0] * m[2][1] - m[1][1] * m[2][0];
    let det = m[0][0] * c00 + m[0][1] * c01 + m[0][2] * c02;
    if !det.is_finite() || det.abs() < 1e-6 {
        return None;
    }
    let inv_det = 1.0 / det;
    let c10 = -(m[0][1] * m[2][2] - m[0][2] * m[2][1]);
    let c11 = m[0][0] * m[2][2] - m[0][2] * m[2][0];
    let c12 = -(m[0][0] * m[2][1] - m[0][1] * m[2][0]);
    let c20 = m[0][1] * m[1][2] - m[0][2] * m[1][1];
    let c21 = -(m[0][0] * m[1][2] - m[0][2] * m[1][0]);
    let c22 = m[0][0] * m[1][1] - m[0][1] * m[1][0];
    Some([
        [c00 * inv_det, c10 * inv_det, c20 * inv_det],
        [c01 * inv_det, c11 * inv_det, c21 * inv_det],
        [c02 * inv_det, c12 * inv_det, c22 * inv_det],
    ])
}

fn mul_3x3(a: [[f32; 3]; 3], b: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let mut out = [[0.0_f32; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c];
        }
    }
    out
}

fn compute_as_shot_neutral(camera_wb: [f32; 3]) -> [f32; 3] {
    if !camera_wb.iter().all(|&v| v.is_finite() && v > 0.0) {
        return [1.0, 1.0, 1.0];
    }
    let inv = [1.0 / camera_wb[0], 1.0 / camera_wb[1], 1.0 / camera_wb[2]];
    let max = inv[0].max(inv[1]).max(inv[2]).max(1e-6);
    [inv[0] / max, inv[1] / max, inv[2] / max]
}

fn unique_camera_model(make: &str, model: &str) -> String {
    let make = make.trim();
    let model = model.trim();
    if make.is_empty() && model.is_empty() {
        return "LowLab Linear DNG".to_string();
    }
    if make.is_empty() {
        return model.to_string();
    }
    if model.is_empty() {
        return make.to_string();
    }
    if model.to_ascii_lowercase().starts_with(&make.to_ascii_lowercase()) {
        model.to_string()
    } else {
        format!("{make} {model}")
    }
}

fn format_exif_datetime(raw: &str) -> String {
    // Convert "YYYY-MM-DD HH:MM:SS" to EXIF "YYYY:MM:DD HH:MM:SS".
    if raw.len() >= 19 && raw.as_bytes()[4] == b'-' && raw.as_bytes()[7] == b'-' {
        let mut s = raw[..19].to_string();
        s.replace_range(4..5, ":");
        s.replace_range(7..8, ":");
        s
    } else {
        raw.to_string()
    }
}

fn float_to_srational(value: f32, denom: i32) -> (i32, i32) {
    if !value.is_finite() {
        return (0, 1);
    }
    let num = (f64::from(value) * f64::from(denom))
        .round()
        .clamp(f64::from(i32::MIN + 1), f64::from(i32::MAX - 1)) as i32;
    (num, denom)
}

fn float_to_rational(value: f32, denom: u32) -> (u32, u32) {
    if !value.is_finite() || value <= 0.0 {
        return (0, 1);
    }
    let num = (f64::from(value) * f64::from(denom))
        .round()
        .clamp(0.0, f64::from(u32::MAX - 1)) as u32;
    (num, denom)
}

fn build_exif_ifd(meta: &LinearDngMetadata) -> Option<IfdBuilder> {
    let mut ifd = IfdBuilder::new();
    let mut any = false;

    if meta.shutter.is_finite() && meta.shutter > 0.0 {
        let rat = if meta.shutter >= 1.0 {
            float_to_rational(meta.shutter, 1_000)
        } else {
            let denom = (1.0 / f64::from(meta.shutter))
                .round()
                .clamp(1.0, 1_000_000.0) as u32;
            (1, denom)
        };
        ifd.add_rational(TAG_EXPOSURE_TIME, &[rat]);
        any = true;
    }
    if meta.aperture.is_finite() && meta.aperture > 0.0 {
        ifd.add_rational(TAG_F_NUMBER, &[float_to_rational(meta.aperture, 100)]);
        any = true;
    }
    if meta.iso_speed > 0 && meta.iso_speed <= u32::from(u16::MAX) {
        ifd.add_short(TAG_ISO_SPEED, &[meta.iso_speed as u16]);
        any = true;
    }
    if let Some(dt) = meta.captured_at.as_deref() {
        let exif_dt = format_exif_datetime(dt);
        ifd.add_ascii(TAG_DATE_TIME_ORIGINAL, &exif_dt);
        any = true;
    }
    if let Some(dist) = meta.focus_distance.filter(|d| d.is_finite() && *d > 0.0) {
        ifd.add_rational(TAG_SUBJECT_DISTANCE, &[float_to_rational(dist, 1_000)]);
        any = true;
    }
    if meta.focal_len.is_finite() && meta.focal_len > 0.0 {
        ifd.add_rational(TAG_FOCAL_LENGTH, &[float_to_rational(meta.focal_len, 100)]);
        any = true;
    }
    if let Some(fl35) = meta.focal_len_35mm_equiv.filter(|&v| v > 0) {
        ifd.add_short(TAG_FOCAL_LEN_35MM, &[fl35]);
        any = true;
    }
    if !meta.lens_make.is_empty() {
        ifd.add_ascii(TAG_LENS_MAKE, &meta.lens_make);
        any = true;
    }
    if !meta.lens_name.is_empty() {
        ifd.add_ascii(TAG_LENS_MODEL, &meta.lens_name);
        any = true;
    }

    any.then_some(ifd)
}

fn build_gps_ifd(coords: GpsCoordinates) -> IfdBuilder {
    let mut ifd = IfdBuilder::new();
    ifd.add_byte(TAG_GPS_VERSION_ID, &[2, 3, 0, 0]);

    let (lat_neg, lat_d, lat_m, lat_s) = decimal_to_dms(coords.latitude);
    let (lon_neg, lon_d, lon_m, lon_s) = decimal_to_dms(coords.longitude);
    let lat_ref = if lat_neg { "S" } else { "N" };
    let lon_ref = if lon_neg { "W" } else { "E" };

    ifd.add_ascii(TAG_GPS_LATITUDE_REF, lat_ref);
    ifd.add_rational(
        TAG_GPS_LATITUDE,
        &[
            (lat_d, 1),
            (lat_m, 1),
            ((lat_s * 10_000.0).round() as u32, 10_000),
        ],
    );
    ifd.add_ascii(TAG_GPS_LONGITUDE_REF, lon_ref);
    ifd.add_rational(
        TAG_GPS_LONGITUDE,
        &[
            (lon_d, 1),
            (lon_m, 1),
            ((lon_s * 10_000.0).round() as u32, 10_000),
        ],
    );
    if let Some(alt) = coords.altitude.filter(|a| a.is_finite()) {
        let alt_ref = if alt < 0.0 { 1u8 } else { 0u8 };
        ifd.add_byte(TAG_GPS_ALTITUDE_REF, &[alt_ref]);
        ifd.add_rational(
            TAG_GPS_ALTITUDE,
            &[((alt.abs() * 1_000.0).round() as u32, 1_000)],
        );
    }
    ifd
}

// ============================================================================
// Minimal Little-Endian Classic TIFF Writer
// ============================================================================

struct IfdEntry {
    tag: u16,
    field_type: u16,
    count: u32,
    data: Vec<u8>,
}

struct IfdBuilder {
    entries: Vec<IfdEntry>,
}

impl IfdBuilder {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    fn add_byte(&mut self, tag: u16, values: &[u8]) {
        self.entries.push(IfdEntry {
            tag,
            field_type: TYPE_BYTE,
            count: values.len() as u32,
            data: values.to_vec(),
        });
    }

    fn add_ascii(&mut self, tag: u16, text: &str) {
        let mut data = text.as_bytes().to_vec();
        data.push(0);
        self.entries.push(IfdEntry {
            tag,
            field_type: TYPE_ASCII,
            count: data.len() as u32,
            data,
        });
    }

    fn add_short(&mut self, tag: u16, values: &[u16]) {
        let mut data = Vec::with_capacity(values.len() * 2);
        for &v in values {
            data.extend_from_slice(&v.to_le_bytes());
        }
        self.entries.push(IfdEntry {
            tag,
            field_type: TYPE_SHORT,
            count: values.len() as u32,
            data,
        });
    }

    fn add_long(&mut self, tag: u16, values: &[u32]) {
        let mut data = Vec::with_capacity(values.len() * 4);
        for &v in values {
            data.extend_from_slice(&v.to_le_bytes());
        }
        self.entries.push(IfdEntry {
            tag,
            field_type: TYPE_LONG,
            count: values.len() as u32,
            data,
        });
    }

    fn add_rational(&mut self, tag: u16, values: &[(u32, u32)]) {
        let mut data = Vec::with_capacity(values.len() * 8);
        for &(num, den) in values {
            data.extend_from_slice(&num.to_le_bytes());
            data.extend_from_slice(&den.to_le_bytes());
        }
        self.entries.push(IfdEntry {
            tag,
            field_type: TYPE_RATIONAL,
            count: values.len() as u32,
            data,
        });
    }

    fn add_srational(&mut self, tag: u16, values: &[(i32, i32)]) {
        let mut data = Vec::with_capacity(values.len() * 8);
        for &(num, den) in values {
            data.extend_from_slice(&num.to_le_bytes());
            data.extend_from_slice(&den.to_le_bytes());
        }
        self.entries.push(IfdEntry {
            tag,
            field_type: TYPE_SRATIONAL,
            count: values.len() as u32,
            data,
        });
    }
}

struct TiffWriter {
    buf: Vec<u8>,
}

impl TiffWriter {
    fn new() -> Self {
        let mut buf = Vec::with_capacity(64 * 1024);
        buf.extend_from_slice(b"II"); // Little-endian
        buf.extend_from_slice(&42u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // Patched with IFD0 offset
        Self { buf }
    }

    fn align2(&mut self) {
        if !self.buf.len().is_multiple_of(2) {
            self.buf.push(0);
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) -> Result<u32, String> {
        self.align2();
        let off = u32::try_from(self.buf.len())
            .map_err(|_| "Linear DNG exceeds 4 GiB Classic TIFF limit".to_string())?;
        self.buf.extend_from_slice(bytes);
        let _ = u32::try_from(self.buf.len())
            .map_err(|_| "Linear DNG exceeds 4 GiB Classic TIFF limit".to_string())?;
        Ok(off)
    }

    fn write_ifd(&mut self, builder: &mut IfdBuilder) -> Result<u32, String> {
        builder.entries.sort_by_key(|e| e.tag);

        // Write out-of-line entry payloads first.
        let mut offsets = Vec::with_capacity(builder.entries.len());
        for entry in &builder.entries {
            if entry.data.len() <= 4 {
                offsets.push(0u32);
            } else {
                offsets.push(self.push_bytes(&entry.data)?);
            }
        }

        self.align2();
        let ifd_offset = u32::try_from(self.buf.len())
            .map_err(|_| "Linear DNG exceeds 4 GiB Classic TIFF limit".to_string())?;
        let count = u16::try_from(builder.entries.len())
            .map_err(|_| "IFD entry count overflows u16".to_string())?;
        self.buf.extend_from_slice(&count.to_le_bytes());

        for (entry, &off) in builder.entries.iter().zip(offsets.iter()) {
            self.buf.extend_from_slice(&entry.tag.to_le_bytes());
            self.buf.extend_from_slice(&entry.field_type.to_le_bytes());
            self.buf.extend_from_slice(&entry.count.to_le_bytes());
            if entry.data.len() <= 4 {
                let mut inline = [0u8; 4];
                inline[..entry.data.len()].copy_from_slice(&entry.data);
                self.buf.extend_from_slice(&inline);
            } else {
                self.buf.extend_from_slice(&off.to_le_bytes());
            }
        }

        // Next IFD offset = 0 (end of chain).
        self.buf.extend_from_slice(&0u32.to_le_bytes());
        Ok(ifd_offset)
    }

    fn patch_first_ifd_offset(&mut self, offset: u32) {
        self.buf[4..8].copy_from_slice(&offset.to_le_bytes());
    }

    fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

// ============================================================================
// Minimal Classic TIFF Reader (Little- or Big-Endian) for Linear DNG fast path
// ============================================================================

struct TiffReader<'a> {
    bytes: &'a [u8],
    big_endian: bool,
}

#[derive(Clone)]
struct ParsedTag {
    tag: u16,
    field_type: u16,
    count: u32,
    raw_val_or_off: [u8; 4],
}

#[derive(Clone)]
struct ParsedIfd {
    tags: Vec<ParsedTag>,
}

impl<'a> TiffReader<'a> {
    fn open(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() < 8 {
            return None;
        }
        let big_endian = match &bytes[0..2] {
            b"II" => false,
            b"MM" => true,
            _ => return None,
        };
        let reader = Self { bytes, big_endian };
        let magic = reader.u16_at(2)?;
        (magic == 42).then_some(reader)
    }

    fn first_ifd_offset(&self) -> Option<u32> {
        self.u32_at(4)
    }

    fn u16_at(&self, off: usize) -> Option<u16> {
        let slice = self.bytes.get(off..off + 2)?;
        Some(if self.big_endian {
            u16::from_be_bytes([slice[0], slice[1]])
        } else {
            u16::from_le_bytes([slice[0], slice[1]])
        })
    }

    fn u32_at(&self, off: usize) -> Option<u32> {
        let slice = self.bytes.get(off..off + 4)?;
        Some(if self.big_endian {
            u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]])
        } else {
            u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
        })
    }

    fn u32_from_inline(&self, raw: [u8; 4]) -> u32 {
        if self.big_endian {
            u32::from_be_bytes(raw)
        } else {
            u32::from_le_bytes(raw)
        }
    }

    fn parse_ifd(&self, offset: u32) -> Result<ParsedIfd, String> {
        let start = offset as usize;
        let count = self
            .u16_at(start)
            .ok_or_else(|| "TIFF IFD offset out of bounds".to_string())? as usize;
        let mut tags = Vec::with_capacity(count);
        for i in 0..count {
            let entry_off = start + 2 + i * 12;
            let tag = self
                .u16_at(entry_off)
                .ok_or_else(|| "TIFF IFD truncated".to_string())?;
            let field_type = self
                .u16_at(entry_off + 2)
                .ok_or_else(|| "TIFF IFD truncated".to_string())?;
            let field_count = self
                .u32_at(entry_off + 4)
                .ok_or_else(|| "TIFF IFD truncated".to_string())?;
            let raw = self
                .bytes
                .get(entry_off + 8..entry_off + 12)
                .ok_or_else(|| "TIFF IFD truncated".to_string())?;
            tags.push(ParsedTag {
                tag,
                field_type,
                count: field_count,
                raw_val_or_off: [raw[0], raw[1], raw[2], raw[3]],
            });
        }
        Ok(ParsedIfd { tags })
    }

    fn read_u32_list(&self, ifd: &ParsedIfd, tag_id: u16) -> Option<Vec<u32>> {
        let entry = ifd.tags.iter().find(|t| t.tag == tag_id)?;
        let elem_size = match entry.field_type {
            TYPE_BYTE => 1usize,
            TYPE_SHORT => 2usize,
            TYPE_LONG | 13 => 4usize, // 13 = IFD offset type
            _ => return None,
        };
        let count = entry.count as usize;
        let total_bytes = count.checked_mul(elem_size)?;
        let data: &[u8] = if total_bytes <= 4 {
            &entry.raw_val_or_off[..total_bytes]
        } else {
            let off = self.u32_from_inline(entry.raw_val_or_off) as usize;
            self.bytes.get(off..off.checked_add(total_bytes)?)?
        };
        let mut out = Vec::with_capacity(count);
        match elem_size {
            1 => {
                for &b in data {
                    out.push(u32::from(b));
                }
            }
            2 => {
                for chunk in data.as_chunks::<2>().0 {
                    let v = if self.big_endian {
                        u16::from_be_bytes(*chunk)
                    } else {
                        u16::from_le_bytes(*chunk)
                    };
                    out.push(u32::from(v));
                }
            }
            4 => {
                for chunk in data.as_chunks::<4>().0 {
                    let v = if self.big_endian {
                        u32::from_be_bytes(*chunk)
                    } else {
                        u32::from_le_bytes(*chunk)
                    };
                    out.push(v);
                }
            }
            _ => return None,
        }
        Some(out)
    }

    fn read_u32_first(&self, ifd: &ParsedIfd, tag_id: u16) -> Option<u32> {
        self.read_u32_list(ifd, tag_id)?.into_iter().next()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::loader;

    fn sample_meta() -> LinearDngMetadata {
        LinearDngMetadata {
            make: "Nikon".to_string(),
            model: "Z 8".to_string(),
            lens_make: "NIKON".to_string(),
            lens_name: "NIKKOR Z 24-70mm f/4 S".to_string(),
            captured_at: Some("2026-12-21 09:30:00".to_string()),
            camera_wb: [1.9, 1.0, 1.4],
            camera_to_srgb: ColorMatrix([
                [1.45, -0.35, -0.10],
                [-0.15, 1.30, -0.15],
                [0.02, -0.22, 1.20],
            ]),
            iso_speed: 100,
            shutter: 1.0 / 250.0,
            aperture: 5.6,
            focal_len: 50.0,
            focal_len_35mm_equiv: Some(50),
            focus_distance: Some(3.5),
            gps: Some(GpsCoordinates::new(48.2082, 16.3738, Some(171.0))),
        }
    }

    #[test]
    fn f16_conversion_handles_zero_subnormals_sdr_and_hdr_headroom() {
        assert_eq!(f32_to_f16_bits(0.0), 0);
        assert_eq!(f32_to_f16_bits(-1.0), 0);
        assert_eq!(f32_to_f16_bits(f32::NAN), 0);
        assert_eq!(f16_bits_to_f32(f32_to_f16_bits(0.0)), 0.0);

        for &v in &[1e-5_f32, 0.001, 0.18, 0.5, 1.0, 2.5, 12.75, 128.0, 1024.0] {
            let rt = f16_bits_to_f32(f32_to_f16_bits(v));
            let rel_err = (rt - v).abs() / v.max(1e-5);
            assert!(rel_err < 2e-3, "f16 roundtrip error for {v}: got {rt}");
        }
        assert_eq!(f16_bits_to_f32(f32_to_f16_bits(1e9)), 65504.0);
    }

    #[test]
    fn fp_predictor_round_trips_both_f16_and_f32_rows() {
        for bps in [2usize, 4] {
            let cols = 17;
            let channels = 3;
            let src_be: Vec<u8> = (0..(cols * channels * bps))
                .map(|i| ((i * 37 + 13) & 0xFF) as u8)
                .collect();
            let mut encoded = vec![0u8; src_be.len()];
            encode_fp_predictor_row(&src_be, &mut encoded, cols, channels, bps);

            let mut decoded = vec![0u8; src_be.len()];
            decode_fp_predictor_row(&mut encoded, &mut decoded, cols, channels, bps, 1);
            assert_eq!(decoded, src_be);
        }
    }

    #[test]
    fn linear_dng_f16_and_f32_preserve_hdr_headroom_and_libraw_metadata_and_thumbs() {
        let w = 64;
        let h = 48;
        let mut data = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                // Span SDR shadows through +4 EV HDR highlights (up to 16.0).
                let r = (x as f32 / (w - 1) as f32) * 16.0;
                let g = (y as f32 / (h - 1) as f32) * 8.0;
                let b = 0.02 + 0.5 * ((x + y) as f32 / (w + h) as f32);
                data.extend_from_slice(&[r, g, b]);
            }
        }
        let orig = LinearRgbImage::new(w, h, data).unwrap();
        let meta = sample_meta();

        for bit_depth in [DngBitDepth::Float16, DngBitDepth::Float32] {
            let bytes = encode_linear_dng_bytes(&orig, &meta, bit_depth).unwrap();

            // 1. Fast-path pure-Rust decode recovers full unbounded HDR float data.
            let decoded = try_decode_float_linear_dng(&bytes, false)
                .unwrap()
                .expect("should match float LinearRaw fast path");
            assert_eq!((decoded.width, decoded.height), (w, h));
            let tol = match bit_depth {
                DngBitDepth::Float16 => 0.02,
                DngBitDepth::Float32 => 1e-6,
            };
            for (i, (&a, &b)) in orig.data.iter().zip(decoded.data.iter()).enumerate() {
                assert!(
                    (a - b).abs() <= tol * a.max(1.0),
                    "{bit_depth:?} mismatch at {i}: orig={a} decoded={b}"
                );
            }
            // Half-size preview decode preserves HDR values at half dimensions.
            let half = try_decode_float_linear_dng(&bytes, true)
                .unwrap()
                .expect("half_size decode");
            assert_eq!((half.width, half.height), (w / 2, h / 2));
            assert!(half.data.iter().copied().fold(0.0_f32, f32::max) > 10.0);

            // 2. LibRaw opens the DNG, parses camera/EXIF/GPS/WB/matrix, and extracts thumbs.
            let mut raw = rsraw::RawImage::open(&bytes).expect("LibRaw should open Linear DNG");
            let exif_meta = loader::read_exif_metadata_from_bytes(&bytes);
            let parsed = loader::read_raw_metadata(&raw, exif_meta);
            assert_eq!(parsed.image.make, "Nikon");
            assert_eq!(parsed.image.model, "Z 8");
            assert_eq!(parsed.iso_speed, 100);
            assert!((parsed.aperture - 5.6).abs() < 0.05);
            assert!((parsed.focal_len - 50.0).abs() < 0.1);
            assert!(parsed.image.has_gps);
            let thumbs = raw.extract_thumbs().expect("LibRaw should extract thumbs");
            assert!(!thumbs.is_empty(), "expected embedded DNG thumbnails");
        }
    }
}
