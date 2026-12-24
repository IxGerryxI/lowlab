//! Format-specific atomic export encoders for JPEG, TIFF (8/16-bit,
//! Deflate/LZW/Uncompressed with native IFD0 + ExifIFD + GPSIFD), PNG
//! (8/16-bit streaming with `pHYs`, `sRGB`, and `eXIf` chunks), and WebP
//! (lossy VP8 or lossless VP8L via statically linked `libwebp` + pure-Rust
//! RIFF `VP8X`/`EXIF` muxing).

use std::borrow::Cow;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use exif::{Context, Field, Value};
use image::codecs::jpeg::{JpegEncoder, PixelDensity};
use image::{ExtendedColorType, ImageEncoder};
use tiff::encoder::colortype::{RGB16, RGB8};
use tiff::encoder::{
    Compression as TiffLibCompression, DeflateLevel, DirectoryEncoder, Predictor,
    Rational as TiffRational, SRational as TiffSRational, TiffEncoder, TiffKindStandard,
    TiffValue,
};
use tiff::tags::{Tag as TiffTag, Type as TiffType};

use crate::core::export::{ExportFormat, TiffCompression};
use crate::pipeline::ExportPixels;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Encoding parameters and pre-collected metadata for one exported image.
pub struct ExportEncodeOptions {
    pub format: ExportFormat,
    pub jpeg_quality: u8,
    pub tiff_compression: TiffCompression,
    pub webp_lossless: bool,
    pub webp_quality: u8,
    pub dpi: Option<u16>,
    pub remove_metadata: bool,
    /// Filtered TIFF/EXIF/GPS fields (used directly by the TIFF encoder).
    pub exif_fields: Vec<Field>,
    /// Serialized TIFF EXIF payload (used by JPEG APP1, PNG `eXIf`, WebP `EXIF`).
    pub exif_bytes: Option<Vec<u8>>,
}

/// Atomically creates a temporary file inside `destination_folder`, encodes
/// `pixels` in the requested format, flushes & syncs to disk, and returns the
/// temporary path ready to be renamed/linked to its final filename.
pub fn write_export_temp_file(
    destination_folder: &Path,
    pixels: &ExportPixels,
    width: u32,
    height: u32,
    options: &ExportEncodeOptions,
) -> Result<PathBuf, String> {
    if width == 0 || height == 0 {
        return Err("image has zero dimensions".to_string());
    }

    let (tmp_path, file) = create_unique_temp_file(destination_folder)?;
    let encode_result = (|| -> Result<(), String> {
        let mut writer = BufWriter::new(file);
        match options.format {
            ExportFormat::Jpeg => {
                let rgb8 = require_rgb8(pixels, "JPEG")?;
                encode_jpeg(
                    &mut writer,
                    rgb8,
                    width,
                    height,
                    options.jpeg_quality,
                    options.dpi,
                    options.exif_bytes.clone(),
                )?;
            }
            ExportFormat::Tiff => {
                encode_tiff(
                    &mut writer,
                    pixels,
                    width,
                    height,
                    options.tiff_compression,
                    options.dpi,
                    options.remove_metadata,
                    &options.exif_fields,
                )?;
            }
            ExportFormat::Png => {
                encode_png(
                    &mut writer,
                    pixels,
                    width,
                    height,
                    options.dpi,
                    options.exif_bytes.as_deref(),
                )?;
            }
            ExportFormat::Webp => {
                let rgb8 = require_rgb8(pixels, "WebP")?;
                encode_webp(
                    &mut writer,
                    rgb8,
                    width,
                    height,
                    options.webp_lossless,
                    options.webp_quality,
                    options.exif_bytes.as_deref(),
                )?;
            }
        }
        let file = writer
            .into_inner()
            .map_err(|error| format!("flush failed: {}", error.error()))?;
        file.sync_all()
            .map_err(|error| format!("sync failed: {error}"))?;
        Ok(())
    })();

    if let Err(error) = encode_result {
        remove_temp_if_present(&tmp_path);
        return Err(error);
    }
    Ok(tmp_path)
}

fn create_unique_temp_file(destination_folder: &Path) -> Result<(PathBuf, fs::File), String> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = destination_folder.join(format!(".lowlab-export-{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(opened) => return Ok((candidate, opened)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "could not create temporary file in {}: {error}",
                    destination_folder.display()
                ));
            }
        }
    }
    Err("could not allocate temporary export file".to_string())
}

fn remove_temp_if_present(path: &Path) {
    if let Err(error) = fs::remove_file(path) {
        if error.kind() != io::ErrorKind::NotFound {
            eprintln!(
                "[lowlab] could not remove temporary export {}: {error}",
                path.display()
            );
        }
    }
}

fn require_rgb8<'a>(pixels: &'a ExportPixels, format_name: &str) -> Result<&'a [u8], String> {
    match pixels {
        ExportPixels::Rgb8(buf) => Ok(buf),
        ExportPixels::Rgb16(_) => Err(format!("{format_name} export requires 8-bit sRGB pixels")),
    }
}

fn encode_jpeg<W: Write>(
    writer: &mut W,
    rgb8: &[u8],
    width: u32,
    height: u32,
    quality: u8,
    dpi: Option<u16>,
    exif_bytes: Option<Vec<u8>>,
) -> Result<(), String> {
    let mut encoder = JpegEncoder::new_with_quality(writer, quality);
    if let Some(dpi) = dpi {
        encoder.set_pixel_density(PixelDensity::dpi(dpi));
    }
    if let Some(exif) = exif_bytes {
        let _ = encoder.set_exif_metadata(exif);
    }
    encoder
        .encode(rgb8, width, height, ExtendedColorType::Rgb8)
        .map_err(|error| format!("JPEG encoding failed: {error}"))
}

fn encode_png<W: Write>(
    writer: &mut W,
    pixels: &ExportPixels,
    width: u32,
    height: u32,
    dpi: Option<u16>,
    exif_bytes: Option<&[u8]>,
) -> Result<(), String> {
    let mut info = png::Info::with_size(width, height);
    info.srgb = Some(png::SrgbRenderingIntent::Perceptual);
    if let Some(dpi) = dpi.filter(|&d| d > 0) {
        let ppu = (f64::from(dpi) / 0.0254).round().clamp(1.0, f64::from(u32::MAX)) as u32;
        info.pixel_dims = Some(png::PixelDimensions {
            xppu: ppu,
            yppu: ppu,
            unit: png::Unit::Meter,
        });
    }
    if let Some(exif) = exif_bytes {
        info.exif_metadata = Some(Cow::Borrowed(exif));
    }

    let mut encoder =
        png::Encoder::with_info(writer, info).map_err(|e| format!("PNG header failed: {e}"))?;
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_compression(png::Compression::Balanced);
    encoder.set_filter(png::Filter::Adaptive);

    match pixels {
        ExportPixels::Rgb8(rgb8) => {
            encoder.set_depth(png::BitDepth::Eight);
            let mut png_writer = encoder
                .write_header()
                .map_err(|e| format!("PNG header write failed: {e}"))?;
            png_writer
                .write_image_data(rgb8)
                .map_err(|e| format!("PNG encoding failed: {e}"))?;
            png_writer
                .finish()
                .map_err(|e| format!("PNG finish failed: {e}"))?;
        }
        ExportPixels::Rgb16(rgb16) => {
            encoder.set_depth(png::BitDepth::Sixteen);
            let mut png_writer = encoder
                .write_header()
                .map_err(|e| format!("PNG header write failed: {e}"))?;
            // Stream row-by-row in big-endian order so 45-60 MP 16-bit exports
            // never allocate a second full-frame byte buffer.
            let samples_per_row = (width as usize) * 3;
            let mut row_be = vec![0u8; samples_per_row * 2];
            let mut stream = png_writer
                .stream_writer()
                .map_err(|e| format!("PNG stream init failed: {e}"))?;
            for row in rgb16.chunks_exact(samples_per_row) {
                for (dst, &sample) in row_be.as_chunks_mut::<2>().0.iter_mut().zip(row.iter()) {
                    *dst = sample.to_be_bytes();
                }
                stream
                    .write_all(&row_be)
                    .map_err(|e| format!("PNG encoding failed: {e}"))?;
            }
            stream
                .finish()
                .map_err(|e| format!("PNG finish failed: {e}"))?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn encode_tiff<W: Write + Seek>(
    writer: &mut W,
    pixels: &ExportPixels,
    width: u32,
    height: u32,
    compression: TiffCompression,
    dpi: Option<u16>,
    remove_metadata: bool,
    exif_fields: &[Field],
) -> Result<(), String> {
    let (lib_comp, predictor) = match compression {
        TiffCompression::Deflate => (
            TiffLibCompression::Deflate(DeflateLevel::Balanced),
            Predictor::Horizontal,
        ),
        TiffCompression::Lzw => (TiffLibCompression::Lzw, Predictor::Horizontal),
        TiffCompression::None => (TiffLibCompression::Uncompressed, Predictor::None),
    };

    let mut encoder = TiffEncoder::new(writer)
        .map_err(|e| format!("TIFF init failed: {e}"))?
        .with_compression(lib_comp)
        .with_predictor(predictor);

    let mut ifd0_fields: Vec<&Field> = Vec::new();
    let mut exif_ifd_fields: Vec<&Field> = Vec::new();
    let mut gps_ifd_fields: Vec<&Field> = Vec::new();

    if !remove_metadata {
        for field in exif_fields {
            match field.tag.0 {
                Context::Tiff => {
                    if !is_tiff_structural_tag(field.tag.1) {
                        ifd0_fields.push(field);
                    }
                }
                Context::Exif => exif_ifd_fields.push(field),
                Context::Gps => gps_ifd_fields.push(field),
                _ => {}
            }
        }
    }

    // Write unchained sub-IFDs first so IFD0 can point directly to their offsets.
    let exif_offset: Option<u32> = if !exif_ifd_fields.is_empty() {
        let mut dir = encoder
            .extra_directory()
            .map_err(|e| format!("TIFF ExifIFD failed: {e}"))?;
        for field in &exif_ifd_fields {
            let _ = write_exif_field_to_tiff_dir(&mut dir, field);
        }
        let dir_offset = dir
            .finish_with_offsets()
            .map_err(|e| format!("TIFF ExifIFD finish failed: {e}"))?;
        Some(dir_offset.offset)
    } else {
        None
    };

    let gps_offset: Option<u32> = if !gps_ifd_fields.is_empty() {
        let mut dir = encoder
            .extra_directory()
            .map_err(|e| format!("TIFF GPSIFD failed: {e}"))?;
        for field in &gps_ifd_fields {
            let _ = write_exif_field_to_tiff_dir(&mut dir, field);
        }
        let dir_offset = dir
            .finish_with_offsets()
            .map_err(|e| format!("TIFF GPSIFD finish failed: {e}"))?;
        Some(dir_offset.offset)
    } else {
        None
    };

    let write_ifd0_metadata =
        |dir: &mut DirectoryEncoder<'_, &mut W, TiffKindStandard>| -> Result<(), String> {
            dir.write_tag(TiffTag::Orientation, 1u16)
                .map_err(|e| format!("TIFF Orientation tag failed: {e}"))?;
            if let Some(dpi) = dpi.filter(|&d| d > 0) {
                let rat = TiffRational {
                    n: u32::from(dpi),
                    d: 1,
                };
                dir.write_tag(TiffTag::XResolution, rat.clone())
                    .map_err(|e| format!("TIFF XResolution tag failed: {e}"))?;
                dir.write_tag(TiffTag::YResolution, rat)
                    .map_err(|e| format!("TIFF YResolution tag failed: {e}"))?;
                dir.write_tag(TiffTag::ResolutionUnit, 2u16)
                    .map_err(|e| format!("TIFF ResolutionUnit tag failed: {e}"))?;
            }
            for field in &ifd0_fields {
                // Skip tags already written explicitly above.
                if matches!(
                    field.tag.1,
                    274 | 282 | 283 | 296 // Orientation, XResolution, YResolution, ResolutionUnit
                ) {
                    continue;
                }
                let _ = write_exif_field_to_tiff_dir(dir, field);
            }
            if let Some(offset) = exif_offset {
                // EXIF 2.3 requires ExifIFDPointer (34665) to use Type::LONG (u32), not Type::IFD.
                dir.write_tag(TiffTag::ExifDirectory, offset)
                    .map_err(|e| format!("TIFF ExifIFD pointer failed: {e}"))?;
            }
            if let Some(offset) = gps_offset {
                // EXIF 2.3 requires GPSInfoIFDPointer (34853) to use Type::LONG (u32).
                dir.write_tag(TiffTag::GpsDirectory, offset)
                    .map_err(|e| format!("TIFF GPSIFD pointer failed: {e}"))?;
            }
            Ok(())
        };

    match pixels {
        ExportPixels::Rgb8(rgb8) => {
            let mut img = encoder
                .new_image::<RGB8>(width, height)
                .map_err(|e| format!("TIFF image header failed: {e}"))?;
            write_ifd0_metadata(img.encoder())?;
            img.write_data(rgb8)
                .map_err(|e| format!("TIFF encoding failed: {e}"))?;
        }
        ExportPixels::Rgb16(rgb16) => {
            let mut img = encoder
                .new_image::<RGB16>(width, height)
                .map_err(|e| format!("TIFF image header failed: {e}"))?;
            write_ifd0_metadata(img.encoder())?;
            img.write_data(rgb16)
                .map_err(|e| format!("TIFF encoding failed: {e}"))?;
        }
    }
    Ok(())
}

fn is_tiff_structural_tag(tag_id: u16) -> bool {
    matches!(
        tag_id,
        254 | 255
            | 256
            | 257
            | 258
            | 259
            | 262
            | 273
            | 277
            | 278
            | 279
            | 284
            | 317
            | 322
            | 323
            | 324
            | 325
            | 330
            | 338
            | 339
            | 34665
            | 34853
    )
}

/// Newtype writing raw `Type::UNDEFINED` bytes into a TIFF IFD entry.
struct UndefinedBytes<'a>(&'a [u8]);

impl TiffValue for UndefinedBytes<'_> {
    const BYTE_LEN: u8 = 1;
    const FIELD_TYPE: TiffType = TiffType::UNDEFINED;

    fn count(&self) -> usize {
        self.0.len()
    }

    fn data(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(self.0)
    }
}

/// Newtype writing NUL-terminated `Type::ASCII` bytes into a TIFF IFD entry
/// (supports multiple NUL-separated strings as carried by `exif::Value::Ascii`).
struct RawAsciiBytes<'a>(&'a [u8]);

impl TiffValue for RawAsciiBytes<'_> {
    const BYTE_LEN: u8 = 1;
    const FIELD_TYPE: TiffType = TiffType::ASCII;

    fn count(&self) -> usize {
        self.0.len()
    }

    fn data(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(self.0)
    }
}

fn write_exif_field_to_tiff_dir<W: Write + Seek>(
    dir: &mut DirectoryEncoder<'_, W, TiffKindStandard>,
    field: &Field,
) -> Result<(), tiff::TiffError> {
    let tag = TiffTag::from_u16_exhaustive(field.tag.1);
    match &field.value {
        Value::Byte(v) if !v.is_empty() => dir.write_tag(tag, v.as_slice()),
        Value::SByte(v) if !v.is_empty() => dir.write_tag(tag, v.as_slice()),
        Value::Short(v) if !v.is_empty() => dir.write_tag(tag, v.as_slice()),
        Value::SShort(v) if !v.is_empty() => dir.write_tag(tag, v.as_slice()),
        Value::Long(v) if !v.is_empty() => dir.write_tag(tag, v.as_slice()),
        Value::SLong(v) if !v.is_empty() => dir.write_tag(tag, v.as_slice()),
        Value::Float(v) if !v.is_empty() => dir.write_tag(tag, v.as_slice()),
        Value::Double(v) if !v.is_empty() => dir.write_tag(tag, v.as_slice()),
        Value::Rational(v) if !v.is_empty() => {
            let rats: Vec<TiffRational> = v
                .iter()
                .map(|r| TiffRational {
                    n: r.num,
                    d: r.denom,
                })
                .collect();
            dir.write_tag(tag, rats.as_slice())
        }
        Value::SRational(v) if !v.is_empty() => {
            let rats: Vec<TiffSRational> = v
                .iter()
                .map(|r| TiffSRational {
                    n: r.num,
                    d: r.denom,
                })
                .collect();
            dir.write_tag(tag, rats.as_slice())
        }
        Value::Undefined(bytes, _) if !bytes.is_empty() => {
            dir.write_tag(tag, UndefinedBytes(bytes.as_slice()))
        }
        Value::Ascii(strings) if !strings.is_empty() => {
            let mut raw = Vec::new();
            for s in strings {
                // Strip any embedded NUL bytes to keep TIFF ASCII well-formed.
                raw.extend(s.iter().copied().filter(|&b| b != 0));
                raw.push(0);
            }
            dir.write_tag(tag, RawAsciiBytes(&raw))
        }
        _ => Ok(()),
    }
}

fn encode_webp<W: Write>(
    writer: &mut W,
    rgb8: &[u8],
    width: u32,
    height: u32,
    lossless: bool,
    quality: u8,
    exif_bytes: Option<&[u8]>,
) -> Result<(), String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| "WebP dimensions overflow".to_string())?;
    if rgb8.len() != expected {
        return Err("WebP pixel buffer size mismatch".to_string());
    }
    // WebP VP8/VP8L max dimension is 16383 px.
    if width > 16_383 || height > 16_383 {
        return Err(format!(
            "WebP dimensions {width}x{height} exceed WebP's 16383 px limit"
        ));
    }

    let encoder = webp::Encoder::from_rgb(rgb8, width, height);
    let webp_mem = encoder
        .encode_simple(lossless, if lossless { 75.0 } else { f32::from(quality) })
        .map_err(|err| format!("WebP encoding failed: {err:?}"))?;

    if let Some(exif) = exif_bytes.filter(|b| !b.is_empty()) {
        let muxed = mux_webp_with_exif(&webp_mem, width, height, exif)?;
        writer
            .write_all(&muxed)
            .map_err(|e| format!("WebP write failed: {e}"))?;
    } else {
        writer
            .write_all(&webp_mem)
            .map_err(|e| format!("WebP write failed: {e}"))?;
    }
    Ok(())
}

/// Wraps a simple WebP RIFF bitstream (`VP8 ` or `VP8L`) into an extended WebP
/// container (`VP8X` + bitstream chunk + `EXIF` chunk) per RFC 9649.
pub(crate) fn mux_webp_with_exif(
    simple_webp: &[u8],
    width: u32,
    height: u32,
    exif_bytes: &[u8],
) -> Result<Vec<u8>, String> {
    if simple_webp.len() < 20
        || &simple_webp[0..4] != b"RIFF"
        || &simple_webp[8..12] != b"WEBP"
    {
        return Err("invalid WebP RIFF header".to_string());
    }
    let chunk_fourcc = &simple_webp[12..16];
    if chunk_fourcc != b"VP8 " && chunk_fourcc != b"VP8L" {
        return Err("unexpected WebP bitstream chunk type".to_string());
    }
    let chunk_size = u32::from_le_bytes(
        simple_webp[16..20]
            .try_into()
            .map_err(|_| "invalid WebP chunk size".to_string())?,
    ) as usize;
    let payload_end = 20usize
        .checked_add(chunk_size)
        .filter(|&end| end <= simple_webp.len())
        .ok_or_else(|| "truncated WebP bitstream chunk".to_string())?;
    let bitstream_payload = &simple_webp[20..payload_end];

    let w_minus_1 = width
        .checked_sub(1)
        .filter(|&v| v <= 0x00FF_FFFF)
        .ok_or_else(|| "invalid WebP canvas width".to_string())?;
    let h_minus_1 = height
        .checked_sub(1)
        .filter(|&v| v <= 0x00FF_FFFF)
        .ok_or_else(|| "invalid WebP canvas height".to_string())?;

    let bitstream_pad = bitstream_payload.len() & 1;
    let exif_pad = exif_bytes.len() & 1;
    // RIFF payload size = 4 ("WEBP") + 18 (VP8X) + 8 + bitstream + pad + 8 + exif + pad.
    let riff_payload_len = 4usize
        + 18
        + 8
        + bitstream_payload.len()
        + bitstream_pad
        + 8
        + exif_bytes.len()
        + exif_pad;
    let riff_payload_u32 = u32::try_from(riff_payload_len)
        .map_err(|_| "WebP file exceeds 4 GiB RIFF limit".to_string())?;
    let exif_len_u32 = u32::try_from(exif_bytes.len())
        .map_err(|_| "EXIF payload exceeds RIFF chunk limit".to_string())?;

    let mut out = Vec::with_capacity(8 + riff_payload_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_payload_u32.to_le_bytes());
    out.extend_from_slice(b"WEBP");

    // VP8X chunk: flags (0x08 = EXIF metadata present), 3 reserved bytes, 24-bit W-1, 24-bit H-1.
    out.extend_from_slice(b"VP8X");
    out.extend_from_slice(&10u32.to_le_bytes());
    out.extend_from_slice(&[0x08, 0, 0, 0]);
    out.extend_from_slice(&w_minus_1.to_le_bytes()[..3]);
    out.extend_from_slice(&h_minus_1.to_le_bytes()[..3]);

    // Primary VP8 / VP8L chunk.
    out.extend_from_slice(chunk_fourcc);
    out.extend_from_slice(&(chunk_size as u32).to_le_bytes());
    out.extend_from_slice(bitstream_payload);
    if bitstream_pad == 1 {
        out.push(0);
    }

    // EXIF chunk (raw TIFF header + IFDs, no "Exif\0\0" prefix).
    out.extend_from_slice(b"EXIF");
    out.extend_from_slice(&exif_len_u32.to_le_bytes());
    out.extend_from_slice(exif_bytes);
    if exif_pad == 1 {
        out.push(0);
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    use exif::{In, Rational, Reader as ExifReader, Tag};

    use crate::core::export_metadata;
    use crate::core::gps::GpsCoordinates;
    use crate::core::loader::{ImageMetadata, RawMetadata};
    use crate::pipeline::ColorMatrix;

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "lowlab-encode-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_raw_meta() -> RawMetadata {
        RawMetadata {
            image: ImageMetadata {
                make: "Nikon".to_string(),
                model: "Z 8".to_string(),
                lens_make: "Nikon".to_string(),
                lens_name: "NIKKOR Z 24-70mm f/2.8 S".to_string(),
                lens_spec: None,
                captured_at: Some("2026-09-01 10:15:30".to_string()),
                sort_timestamp: None,
                capture_tz_offset_secs: None,
                rating: None,
                gps: Some(GpsCoordinates::new(48.2082, 16.3738, Some(171.5))),
                has_gps: true,
            },
            sensor_width: 8256,
            sensor_height: 5504,
            iso_speed: 400,
            shutter: 1.0 / 250.0,
            aperture: 2.8,
            focal_len: 50.0,
            focal_len_35mm_equiv: Some(50),
            focus_distance: None,
            camera_wb: [2.0, 1.0, 1.5],
            camera_to_srgb: ColorMatrix::IDENTITY,
            sensor_clip: [1.0, 1.0, 1.0],
            is_hdr_float: false,
            gps: Some(rsraw::GpsInfo {
                latitude: [48.0, 12.0, 29.52],
                longitude: [16.0, 22.0, 25.68],
                gpstimestamp: [10.0, 15.0, 30.0],
                altitude: 171.5,
            }),
        }
    }

    fn gradient_rgb8(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity((width * height * 3) as usize);
        for y in 0..height {
            for x in 0..width {
                out.push(((x * 255) / width.max(1)) as u8);
                out.push(((y * 255) / height.max(1)) as u8);
                out.push((((x + y) * 127) / (width + height).max(1)) as u8);
            }
        }
        out
    }

    fn gradient_rgb16(width: u32, height: u32) -> Vec<u16> {
        let mut out = Vec::with_capacity((width * height * 3) as usize);
        for y in 0..height {
            for x in 0..width {
                out.push(((x * 65535) / width.max(1)) as u16);
                out.push(((y * 65535) / height.max(1)) as u16);
                // Distinct 16-bit codes that would collapse in 8-bit.
                out.push(((x * 13 + y * 29) & 0xFFFF) as u16);
            }
        }
        out
    }

    fn decode_temp_image(path: &Path) -> image::DynamicImage {
        image::ImageReader::open(path)
            .unwrap()
            .with_guessed_format()
            .unwrap()
            .decode()
            .unwrap()
    }

    #[test]
    fn tiff_16bit_all_compressions_preserve_pixels_dpi_and_exif() {
        let dir = temp_dir("tiff16");
        let missing = dir.join("missing.nef");
        let meta = sample_raw_meta();
        let w = 48u32;
        let h = 32u32;
        let rgb16 = gradient_rgb16(w, h);

        for compression in [
            TiffCompression::Deflate,
            TiffCompression::Lzw,
            TiffCompression::None,
        ] {
            let fields = export_metadata::collect_export_fields_for_source(
                &missing,
                Some(&meta),
                None,
                w,
                h,
                Some(300),
                false,
                false,
            );
            let tmp = write_export_temp_file(
                &dir,
                &ExportPixels::Rgb16(rgb16.clone()),
                w,
                h,
                &ExportEncodeOptions {
                    format: ExportFormat::Tiff,
                    jpeg_quality: 90,
                    tiff_compression: compression,
                    webp_lossless: false,
                    webp_quality: 85,
                    dpi: Some(300),
                    remove_metadata: false,
                    exif_fields: fields,
                    exif_bytes: None,
                },
            )
            .unwrap();

            let decoded = decode_temp_image(&tmp);
            assert_eq!(decoded.color(), image::ColorType::Rgb16);
            assert_eq!((decoded.width(), decoded.height()), (w, h));
            assert_eq!(decoded.into_rgb16().into_raw(), rgb16);

            let exif = ExifReader::new()
                .read_from_container(&mut BufReader::new(fs::File::open(&tmp).unwrap()))
                .unwrap();
            assert_eq!(
                exif.get_field(Tag::Make, In::PRIMARY)
                    .map(|f| f.display_value().to_string()),
                Some("\"Nikon\"".to_string())
            );
            assert_eq!(
                exif.get_field(Tag::Software, In::PRIMARY)
                    .map(|f| f.display_value().to_string()),
                Some("\"LowLab\"".to_string())
            );
            assert_eq!(
                exif.get_field(Tag::XResolution, In::PRIMARY)
                    .map(|f| f.display_value().to_string()),
                Some("300".to_string())
            );
            assert_eq!(
                exif.get_field(Tag::PhotographicSensitivity, In::PRIMARY)
                    .and_then(|f| f.value.get_uint(0)),
                Some(400)
            );
            assert!(exif.get_field(Tag::GPSLatitude, In::PRIMARY).is_some());
            let _ = fs::remove_file(&tmp);
        }

        // Remove metadata omits camera/EXIF/GPS tags while preserving DPI & 8-bit pixels.
        let rgb8 = gradient_rgb8(w, h);
        let tmp_stripped = write_export_temp_file(
            &dir,
            &ExportPixels::Rgb8(rgb8.clone()),
            w,
            h,
            &ExportEncodeOptions {
                format: ExportFormat::Tiff,
                jpeg_quality: 90,
                tiff_compression: TiffCompression::Deflate,
                webp_lossless: false,
                webp_quality: 85,
                dpi: Some(150),
                remove_metadata: true,
                exif_fields: Vec::new(),
                exif_bytes: None,
            },
        )
        .unwrap();
        let decoded = decode_temp_image(&tmp_stripped);
        assert_eq!(decoded.color(), image::ColorType::Rgb8);
        assert_eq!(decoded.into_rgb8().into_raw(), rgb8);
        let exif = ExifReader::new()
            .read_from_container(&mut BufReader::new(fs::File::open(&tmp_stripped).unwrap()))
            .unwrap();
        assert!(exif.get_field(Tag::Make, In::PRIMARY).is_none());
        assert!(exif.get_field(Tag::GPSLatitude, In::PRIMARY).is_none());
        assert_eq!(
            exif.get_field(Tag::XResolution, In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("150".to_string())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn png_16bit_and_8bit_preserve_pixels_phys_srgb_and_exif() {
        let dir = temp_dir("png");
        let missing = dir.join("missing.nef");
        let meta = sample_raw_meta();
        let w = 36u32;
        let h = 24u32;
        let rgb16 = gradient_rgb16(w, h);

        let exif_bytes = export_metadata::build_export_exif(
            &missing,
            Some(&meta),
            None,
            w,
            h,
            Some(300),
            false,
            true, // strip GPS
        );
        let tmp = write_export_temp_file(
            &dir,
            &ExportPixels::Rgb16(rgb16.clone()),
            w,
            h,
            &ExportEncodeOptions {
                format: ExportFormat::Png,
                jpeg_quality: 90,
                tiff_compression: TiffCompression::Deflate,
                webp_lossless: false,
                webp_quality: 85,
                dpi: Some(300),
                remove_metadata: false,
                exif_fields: Vec::new(),
                exif_bytes,
            },
        )
        .unwrap();

        // Pixel-exact 16-bit decode.
        let decoded = decode_temp_image(&tmp);
        assert_eq!(decoded.color(), image::ColorType::Rgb16);
        assert_eq!(decoded.into_rgb16().into_raw(), rgb16);

        // Verify pHYs DPI chunk and sRGB chunk via png::Decoder.
        let decoder = png::Decoder::new(BufReader::new(fs::File::open(&tmp).unwrap()));
        let reader = decoder.read_info().unwrap();
        let info = reader.info();
        assert!(info.srgb.is_some());
        let phys = info.pixel_dims.expect("pHYs DPI chunk must be written");
        assert_eq!(phys.unit, png::Unit::Meter);
        assert!((phys.xppu as i64 - 11811).abs() <= 1);

        // Verify eXIf chunk keeps Make/ISO and strips GPS.
        let exif = ExifReader::new()
            .read_from_container(&mut BufReader::new(fs::File::open(&tmp).unwrap()))
            .unwrap();
        assert!(exif.get_field(Tag::Make, In::PRIMARY).is_some());
        assert!(exif.fields().all(|f| f.tag.0 != Context::Gps));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn webp_lossy_and_lossless_encode_and_mux_exif_cleanly() {
        let dir = temp_dir("webp");
        let missing = dir.join("missing.nef");
        let meta = sample_raw_meta();
        let w = 64u32;
        let h = 48u32;
        let rgb8 = gradient_rgb8(w, h);
        let exif_bytes = export_metadata::build_export_exif(
            &missing,
            Some(&meta),
            None,
            w,
            h,
            Some(72),
            false,
            false,
        );

        // 1. Lossless WebP with EXIF -> pixel-exact + readable EXIF & GPS.
        let tmp_lossless = write_export_temp_file(
            &dir,
            &ExportPixels::Rgb8(rgb8.clone()),
            w,
            h,
            &ExportEncodeOptions {
                format: ExportFormat::Webp,
                jpeg_quality: 90,
                tiff_compression: TiffCompression::Deflate,
                webp_lossless: true,
                webp_quality: 85,
                dpi: Some(72),
                remove_metadata: false,
                exif_fields: Vec::new(),
                exif_bytes: exif_bytes.clone(),
            },
        )
        .unwrap();
        let decoded_ll = decode_temp_image(&tmp_lossless);
        assert_eq!((decoded_ll.width(), decoded_ll.height()), (w, h));
        assert_eq!(decoded_ll.into_rgb8().into_raw(), rgb8);
        let exif_ll = ExifReader::new()
            .read_from_container(&mut BufReader::new(fs::File::open(&tmp_lossless).unwrap()))
            .unwrap();
        assert!(exif_ll.get_field(Tag::Make, In::PRIMARY).is_some());
        assert!(exif_ll.get_field(Tag::GPSLatitude, In::PRIMARY).is_some());

        // 2. Lossy WebP Q95 vs Q20 (with EXIF vs stripped).
        let tmp_q95 = write_export_temp_file(
            &dir,
            &ExportPixels::Rgb8(rgb8.clone()),
            w,
            h,
            &ExportEncodeOptions {
                format: ExportFormat::Webp,
                jpeg_quality: 90,
                tiff_compression: TiffCompression::Deflate,
                webp_lossless: false,
                webp_quality: 95,
                dpi: Some(72),
                remove_metadata: false,
                exif_fields: Vec::new(),
                exif_bytes,
            },
        )
        .unwrap();
        let tmp_q20 = write_export_temp_file(
            &dir,
            &ExportPixels::Rgb8(rgb8),
            w,
            h,
            &ExportEncodeOptions {
                format: ExportFormat::Webp,
                jpeg_quality: 90,
                tiff_compression: TiffCompression::Deflate,
                webp_lossless: false,
                webp_quality: 20,
                dpi: None,
                remove_metadata: true,
                exif_fields: Vec::new(),
                exif_bytes: None,
            },
        )
        .unwrap();
        let decoded_q95 = decode_temp_image(&tmp_q95);
        assert_eq!((decoded_q95.width(), decoded_q95.height()), (w, h));
        let exif_q95 = ExifReader::new()
            .read_from_container(&mut BufReader::new(fs::File::open(&tmp_q95).unwrap()))
            .unwrap();
        assert_eq!(
            exif_q95
                .get_field(Tag::Model, In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("\"Z 8\"".to_string())
        );

        let decoded_q20 = decode_temp_image(&tmp_q20);
        assert_eq!((decoded_q20.width(), decoded_q20.height()), (w, h));
        assert!(ExifReader::new()
            .read_from_container(&mut BufReader::new(fs::File::open(&tmp_q20).unwrap()))
            .is_err());

        // Check odd-length EXIF payload padding in muxer.
        let simple = webp::Encoder::from_rgb(&[12u8; 12], 2, 2)
            .encode_simple(false, 80.0)
            .unwrap();
        let odd_exif = vec![0x49, 0x49, 0x2A, 0x00, 0x08]; // 5 bytes (odd)
        let muxed = mux_webp_with_exif(&simple, 2, 2, &odd_exif).unwrap();
        assert_eq!(muxed.len() % 2, 0);
        let declared_size = u32::from_le_bytes(muxed[4..8].try_into().unwrap()) as usize;
        assert_eq!(declared_size + 8, muxed.len());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tiff_writer_handles_rational_and_undefined_exif_values() {
        let dir = temp_dir("tiff-tags");
        let fields = vec![
            Field {
                tag: Tag::ExifVersion,
                ifd_num: In::PRIMARY,
                value: Value::Undefined(b"0232".to_vec(), 0),
            },
            Field {
                tag: Tag::ExposureTime,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![Rational::from((1, 500))]),
            },
        ];
        let tmp = write_export_temp_file(
            &dir,
            &ExportPixels::Rgb8(vec![100u8; 4 * 4 * 3]),
            4,
            4,
            &ExportEncodeOptions {
                format: ExportFormat::Tiff,
                jpeg_quality: 90,
                tiff_compression: TiffCompression::None,
                webp_lossless: false,
                webp_quality: 85,
                dpi: None,
                remove_metadata: false,
                exif_fields: fields,
                exif_bytes: None,
            },
        )
        .unwrap();
        let exif = ExifReader::new()
            .read_from_container(&mut BufReader::new(fs::File::open(&tmp).unwrap()))
            .unwrap();
        assert!(exif.get_field(Tag::ExifVersion, In::PRIMARY).is_some());
        assert!(exif.get_field(Tag::ExposureTime, In::PRIMARY).is_some());
        let _ = fs::remove_dir_all(&dir);
    }
}
