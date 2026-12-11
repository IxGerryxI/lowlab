//! Pure-Rust EXIF preservation, GPS stripping, and LibRaw metadata fallback
//! for JPEG exports (using existing `kamadak-exif`, zero new crates).
//!
//! Policy:
//! - `remove_metadata = true` -> emits no EXIF APP1 block at all.
//! - `remove_metadata = false` -> copies an allowlist of standard photographic
//!   TIFF/EXIF/GPS tags from the source file's primary IFD (excluding RAW
//!   structural tags, thumbnail IFDs, and vendor `MakerNote` blocks whose
//!   internal offsets break when re-serialized), supplements missing camera /
//!   lens / exposure / GPS tags from LibRaw [`RawMetadata`] (covering formats
//!   like CR3 that `kamadak-exif` cannot parse directly), strips all
//!   `Context::Gps` tags when `remove_gps = true`, and always normalizes
//!   `Orientation = 1`, exported `PixelXDimension`/`PixelYDimension`,
//!   `ColorSpace = 1` (sRGB), `Software = "LowLab"`, and optional DPI tags.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Cursor};
use std::path::Path;

use exif::experimental::Writer as ExifWriter;
use exif::{Context, Field, In, Rational, Reader as ExifReader, Tag, Value};

use crate::core::loader::RawMetadata;

/// Maximum TIFF EXIF payload that fits inside a single JPEG APP1 segment:
/// `65535 - 2 (segment length) - 6 ("Exif\0\0") = 65527` bytes.
pub const MAX_JPEG_EXIF_BYTES: usize = 65_527;

/// Builds the raw TIFF EXIF payload to pass to `JpegEncoder::set_exif_metadata`.
///
/// Returns `None` when `remove_metadata` is true or if serialization fails.
pub fn build_export_exif(
    source: &Path,
    raw_metadata: Option<&RawMetadata>,
    width: u32,
    height: u32,
    dpi: Option<u16>,
    remove_metadata: bool,
    remove_gps: bool,
) -> Option<Vec<u8>> {
    if remove_metadata {
        return None;
    }

    let source_exif = File::open(source)
        .ok()
        .and_then(|file| ExifReader::new().read_from_container(&mut BufReader::new(file)).ok());

    build_export_exif_from_parsed(
        source_exif.as_ref(),
        raw_metadata,
        width,
        height,
        dpi,
        remove_gps,
    )
}

/// Pure testable core: builds a serialized TIFF EXIF block from an optional
/// already-parsed source `exif::Exif` and optional LibRaw `RawMetadata`.
pub fn build_export_exif_from_parsed(
    source_exif: Option<&exif::Exif>,
    raw_metadata: Option<&RawMetadata>,
    width: u32,
    height: u32,
    dpi: Option<u16>,
    remove_gps: bool,
) -> Option<Vec<u8>> {
    let mut fields = collect_export_fields(
        source_exif,
        raw_metadata,
        width,
        height,
        dpi,
        remove_gps,
    );

    if let Some(bytes) = serialize_fields(&fields) {
        if bytes.len() <= MAX_JPEG_EXIF_BYTES {
            return Some(bytes);
        }
    }

    // Fallback if a huge free-form text/undefined tag pushed past 64 KiB APP1.
    fields.retain(|field| !is_large_optional_tag(field.tag));
    serialize_fields(&fields).filter(|bytes| bytes.len() <= MAX_JPEG_EXIF_BYTES)
}

fn collect_export_fields(
    source_exif: Option<&exif::Exif>,
    raw_metadata: Option<&RawMetadata>,
    width: u32,
    height: u32,
    dpi: Option<u16>,
    remove_gps: bool,
) -> Vec<Field> {
    let mut fields: Vec<Field> = Vec::new();
    let mut seen: HashSet<Tag> = HashSet::new();

    // 1. Authoritative output tags for the exported sRGB JPEG always take priority.
    push_unique(
        &mut fields,
        &mut seen,
        Field {
            tag: Tag::Orientation,
            ifd_num: In::PRIMARY,
            value: Value::Short(vec![1]),
        },
    );
    push_unique(
        &mut fields,
        &mut seen,
        Field {
            tag: Tag::Software,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"LowLab".to_vec()]),
        },
    );
    push_unique(
        &mut fields,
        &mut seen,
        Field {
            tag: Tag::ColorSpace,
            ifd_num: In::PRIMARY,
            value: Value::Short(vec![1]),
        },
    );
    push_unique(
        &mut fields,
        &mut seen,
        Field {
            tag: Tag::PixelXDimension,
            ifd_num: In::PRIMARY,
            value: Value::Long(vec![width]),
        },
    );
    push_unique(
        &mut fields,
        &mut seen,
        Field {
            tag: Tag::PixelYDimension,
            ifd_num: In::PRIMARY,
            value: Value::Long(vec![height]),
        },
    );

    if let Some(dpi) = dpi.filter(|&d| d > 0) {
        let rational = Rational::from((u32::from(dpi), 1));
        push_unique(
            &mut fields,
            &mut seen,
            Field {
                tag: Tag::XResolution,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![rational]),
            },
        );
        push_unique(
            &mut fields,
            &mut seen,
            Field {
                tag: Tag::YResolution,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![rational]),
            },
        );
        push_unique(
            &mut fields,
            &mut seen,
            Field {
                tag: Tag::ResolutionUnit,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![2]), // Inches
            },
        );
    }

    // 2. Copy allowlisted primary-IFD tags from the source container.
    if let Some(exif) = source_exif {
        for field in exif.fields() {
            if field.ifd_num != In::PRIMARY {
                continue;
            }
            if !is_allowed_tag(field.tag, remove_gps) {
                continue;
            }
            if !is_writable_value(&field.value) {
                continue;
            }
            push_unique(&mut fields, &mut seen, field.clone());
        }
    }

    // 3. Supplement missing camera/lens/exposure/GPS tags from LibRaw metadata.
    if let Some(raw) = raw_metadata {
        supplement_from_raw_metadata(&mut fields, &mut seen, raw, remove_gps);
    }

    fields
}

fn supplement_from_raw_metadata(
    fields: &mut Vec<Field>,
    seen: &mut HashSet<Tag>,
    raw: &RawMetadata,
    remove_gps: bool,
) {
    push_ascii_if_nonempty(fields, seen, Tag::Make, &raw.image.make);
    push_ascii_if_nonempty(fields, seen, Tag::Model, &raw.image.model);
    push_ascii_if_nonempty(fields, seen, Tag::LensMake, &raw.image.lens_make);
    push_ascii_if_nonempty(fields, seen, Tag::LensModel, &raw.image.lens_name);

    if let Some(captured) = raw.image.captured_at.as_deref() {
        if let Some(exif_dt) = format_exif_datetime(captured) {
            push_ascii_if_nonempty(fields, seen, Tag::DateTimeOriginal, &exif_dt);
            push_ascii_if_nonempty(fields, seen, Tag::DateTimeDigitized, &exif_dt);
        }
    }

    if let Some(exposure) = f32_to_exposure_rational(raw.shutter) {
        push_unique(
            fields,
            seen,
            Field {
                tag: Tag::ExposureTime,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![exposure]),
            },
        );
    }
    if let Some(fnumber) = f32_to_rational(raw.aperture, 10) {
        push_unique(
            fields,
            seen,
            Field {
                tag: Tag::FNumber,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![fnumber]),
            },
        );
    }
    if raw.iso_speed > 0 {
        let iso = u16::try_from(raw.iso_speed).unwrap_or(u16::MAX);
        push_unique(
            fields,
            seen,
            Field {
                tag: Tag::PhotographicSensitivity,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![iso]),
            },
        );
    }
    if let Some(focal) = f32_to_rational(raw.focal_len, 10) {
        push_unique(
            fields,
            seen,
            Field {
                tag: Tag::FocalLength,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![focal]),
            },
        );
    }
    if let Some(equiv) = raw.focal_len_35mm_equiv.filter(|&v| v > 0) {
        push_unique(
            fields,
            seen,
            Field {
                tag: Tag::FocalLengthIn35mmFilm,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![equiv]),
            },
        );
    }

    if !remove_gps {
        if let Some(gps) = raw.gps.as_ref().filter(|g| has_gps_coordinates(g)) {
            supplement_gps(fields, seen, gps);
        }
    }
}

fn supplement_gps(fields: &mut Vec<Field>, seen: &mut HashSet<Tag>, gps: &rsraw::GpsInfo) {
    let lat_ref = if gps.latitude.iter().any(|&v| v < 0.0) {
        b"S".to_vec()
    } else {
        b"N".to_vec()
    };
    let lon_ref = if gps.longitude.iter().any(|&v| v < 0.0) {
        b"W".to_vec()
    } else {
        b"E".to_vec()
    };

    push_unique(
        fields,
        seen,
        Field {
            tag: Tag::GPSVersionID,
            ifd_num: In::PRIMARY,
            value: Value::Byte(vec![2, 3, 0, 0]),
        },
    );
    push_unique(
        fields,
        seen,
        Field {
            tag: Tag::GPSLatitudeRef,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![lat_ref]),
        },
    );
    push_unique(
        fields,
        seen,
        Field {
            tag: Tag::GPSLatitude,
            ifd_num: In::PRIMARY,
            value: Value::Rational(dms_to_rationals(gps.latitude)),
        },
    );
    push_unique(
        fields,
        seen,
        Field {
            tag: Tag::GPSLongitudeRef,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![lon_ref]),
        },
    );
    push_unique(
        fields,
        seen,
        Field {
            tag: Tag::GPSLongitude,
            ifd_num: In::PRIMARY,
            value: Value::Rational(dms_to_rationals(gps.longitude)),
        },
    );

    if gps.altitude.is_finite() {
        let alt_ref = u8::from(gps.altitude < 0.0);
        if let Some(alt_rat) = f32_to_nonnegative_rational(gps.altitude.abs(), 100) {
            push_unique(
                fields,
                seen,
                Field {
                    tag: Tag::GPSAltitudeRef,
                    ifd_num: In::PRIMARY,
                    value: Value::Byte(vec![alt_ref]),
                },
            );
            push_unique(
                fields,
                seen,
                Field {
                    tag: Tag::GPSAltitude,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![alt_rat]),
                },
            );
        }
    }

    if gps.gpstimestamp.iter().any(|&v| v > 0.0) {
        push_unique(
            fields,
            seen,
            Field {
                tag: Tag::GPSTimeStamp,
                ifd_num: In::PRIMARY,
                value: Value::Rational(dms_to_rationals(gps.gpstimestamp)),
            },
        );
    }
}

fn has_gps_coordinates(gps: &rsraw::GpsInfo) -> bool {
    gps.latitude
        .iter()
        .chain(gps.longitude.iter())
        .any(|&v| v.is_finite() && v != 0.0)
}

fn dms_to_rationals(dms: [f32; 3]) -> Vec<Rational> {
    let deg = dms[0].abs();
    let min = dms[1].abs();
    let sec = dms[2].abs();
    vec![
        f32_to_nonnegative_rational(deg, 1).unwrap_or_else(|| Rational::from((0, 1))),
        f32_to_nonnegative_rational(min, 1).unwrap_or_else(|| Rational::from((0, 1))),
        f32_to_nonnegative_rational(sec, 1000).unwrap_or_else(|| Rational::from((0, 1))),
    ]
}

fn f32_to_rational(value: f32, scale: u32) -> Option<Rational> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    f32_to_nonnegative_rational(value, scale)
}

fn f32_to_nonnegative_rational(value: f32, scale: u32) -> Option<Rational> {
    if !value.is_finite() || value < 0.0 || scale == 0 {
        return None;
    }
    let scaled = (f64::from(value) * f64::from(scale)).round();
    if scaled < 0.0 || scaled > f64::from(u32::MAX) {
        return None;
    }
    let num = scaled as u32;
    let g = gcd(num, scale);
    Some(Rational::from((num / g, scale / g)))
}

fn f32_to_exposure_rational(seconds: f32) -> Option<Rational> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    if seconds < 1.0 {
        let denom = (1.0 / f64::from(seconds)).round();
        if denom >= 1.0 && denom <= f64::from(u32::MAX) {
            return Some(Rational::from((1, denom as u32)));
        }
    }
    f32_to_rational(seconds, 10)
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

/// Converts LowLab's `"YYYY-MM-DD HH:MM:SS"` capture date into EXIF
/// `"YYYY:MM:DD HH:MM:SS"` format.
fn format_exif_datetime(captured_at: &str) -> Option<String> {
    let bytes = captured_at.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let mut out = captured_at[..19].to_string();
    if bytes[4] == b'-' && bytes[7] == b'-' {
        out.replace_range(4..5, ":");
        out.replace_range(7..8, ":");
    }
    Some(out)
}

fn push_unique(fields: &mut Vec<Field>, seen: &mut HashSet<Tag>, field: Field) {
    if seen.insert(field.tag) {
        fields.push(field);
    }
}

fn push_ascii_if_nonempty(
    fields: &mut Vec<Field>,
    seen: &mut HashSet<Tag>,
    tag: Tag,
    value: &str,
) {
    let trimmed = value.trim();
    if !trimmed.is_empty() {
        push_unique(
            fields,
            seen,
            Field {
                tag,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![trimmed.as_bytes().to_vec()]),
            },
        );
    }
}

fn is_allowed_tag(tag: Tag, remove_gps: bool) -> bool {
    if tag.0 == Context::Gps {
        return !remove_gps;
    }
    matches!(
        tag,
        // Standard TIFF IFD0 descriptive & camera tags
        Tag::Make
            | Tag::Model
            | Tag::Artist
            | Tag::Copyright
            | Tag::ImageDescription
            | Tag::DateTime
            | Tag::XResolution
            | Tag::YResolution
            | Tag::ResolutionUnit
            // Standard EXIF SubIFD photographic tags
            | Tag::ExposureTime
            | Tag::FNumber
            | Tag::ExposureProgram
            | Tag::PhotographicSensitivity
            | Tag::SensitivityType
            | Tag::RecommendedExposureIndex
            | Tag::ExifVersion
            | Tag::DateTimeOriginal
            | Tag::DateTimeDigitized
            | Tag::OffsetTime
            | Tag::OffsetTimeOriginal
            | Tag::OffsetTimeDigitized
            | Tag::ShutterSpeedValue
            | Tag::ApertureValue
            | Tag::BrightnessValue
            | Tag::ExposureBiasValue
            | Tag::MaxApertureValue
            | Tag::SubjectDistance
            | Tag::MeteringMode
            | Tag::LightSource
            | Tag::Flash
            | Tag::FocalLength
            | Tag::SubSecTime
            | Tag::SubSecTimeOriginal
            | Tag::SubSecTimeDigitized
            | Tag::SensingMethod
            | Tag::FileSource
            | Tag::SceneType
            | Tag::CustomRendered
            | Tag::ExposureMode
            | Tag::WhiteBalance
            | Tag::DigitalZoomRatio
            | Tag::FocalLengthIn35mmFilm
            | Tag::SceneCaptureType
            | Tag::GainControl
            | Tag::Contrast
            | Tag::Saturation
            | Tag::Sharpness
            | Tag::SubjectDistanceRange
            | Tag::BodySerialNumber
            | Tag::LensSpecification
            | Tag::LensMake
            | Tag::LensModel
            | Tag::LensSerialNumber
            | Tag::UserComment
            | Tag::CameraOwnerName
            | Tag::ImageUniqueID
    )
}

fn is_large_optional_tag(tag: Tag) -> bool {
    matches!(
        tag,
        Tag::UserComment | Tag::ImageDescription | Tag::Copyright | Tag::Artist
    )
}

fn is_writable_value(value: &Value) -> bool {
    match value {
        Value::Byte(v) => !v.is_empty(),
        Value::Ascii(v) => !v.is_empty(),
        Value::Short(v) => !v.is_empty(),
        Value::Long(v) => !v.is_empty(),
        Value::Rational(v) => !v.is_empty(),
        Value::SByte(v) => !v.is_empty(),
        Value::Undefined(v, _) => !v.is_empty(),
        Value::SShort(v) => !v.is_empty(),
        Value::SLong(v) => !v.is_empty(),
        Value::SRational(v) => !v.is_empty(),
        Value::Float(v) => !v.is_empty(),
        Value::Double(v) => !v.is_empty(),
        Value::Unknown(_, _, _) => false,
    }
}

fn serialize_fields(fields: &[Field]) -> Option<Vec<u8>> {
    if fields.is_empty() {
        return None;
    }
    let mut writer = ExifWriter::new();
    for field in fields {
        writer.push_field(field);
    }
    let mut cursor = Cursor::new(Vec::new());
    writer.write(&mut cursor, false).ok()?;
    Some(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::loader::ImageMetadata;
    use crate::pipeline::ColorMatrix;

    fn sample_source_exif() -> exif::Exif {
        let fields = vec![
            Field {
                tag: Tag::Make,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"Nikon".to_vec()]),
            },
            Field {
                tag: Tag::Model,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"Z 8".to_vec()]),
            },
            // Source has rotated orientation 6 -> must be normalized to 1 on export.
            Field {
                tag: Tag::Orientation,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![6]),
            },
            Field {
                tag: Tag::LensModel,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"NIKKOR Z 24-70mm f/2.8 S".to_vec()]),
            },
            Field {
                tag: Tag::ExposureTime,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![Rational::from((1, 250))]),
            },
            Field {
                tag: Tag::PhotographicSensitivity,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![400]),
            },
            Field {
                tag: Tag::GPSLatitudeRef,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"N".to_vec()]),
            },
            Field {
                tag: Tag::GPSLatitude,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![
                    Rational::from((48, 1)),
                    Rational::from((12, 1)),
                    Rational::from((345, 10)),
                ]),
            },
            Field {
                tag: Tag::GPSLongitudeRef,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"E".to_vec()]),
            },
            Field {
                tag: Tag::GPSLongitude,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![
                    Rational::from((16, 1)),
                    Rational::from((22, 1)),
                    Rational::from((100, 10)),
                ]),
            },
            // Thumbnail IFD1 field must not leak into exported JPEG.
            Field {
                tag: Tag::Make,
                ifd_num: In::THUMBNAIL,
                value: Value::Ascii(vec![b"ThumbMake".to_vec()]),
            },
        ];
        let raw_bytes = serialize_fields(&fields).unwrap();
        ExifReader::new().read_raw(raw_bytes).unwrap()
    }

    fn sample_raw_metadata() -> RawMetadata {
        RawMetadata {
            image: ImageMetadata {
                make: "Canon".to_string(),
                model: "EOS R5".to_string(),
                lens_make: "Canon".to_string(),
                lens_name: "RF 50mm F1.2L".to_string(),
                lens_spec: None,
                captured_at: Some("2026-08-15 14:30:05".to_string()),
                sort_timestamp: None,
                rating: None,
            },
            sensor_width: 8192,
            sensor_height: 5464,
            camera_wb: [2.0, 1.0, 1.5],
            camera_to_srgb: ColorMatrix::IDENTITY,
            iso_speed: 200,
            shutter: 0.005,
            aperture: 2.8,
            focal_len: 50.0,
            focal_len_35mm_equiv: Some(50),
            focus_distance: None,
            gps: Some(rsraw::GpsInfo {
                latitude: [47.0, 36.0, 22.5],
                longitude: [-122.0, -19.0, -55.0],
                gpstimestamp: [12.0, 30.0, 45.0],
                altitude: 356.25,
            }),
        }
    }

    #[test]
    fn preserves_camera_and_gps_and_normalizes_orientation_dimensions_and_dpi() {
        let src = sample_source_exif();
        let bytes = build_export_exif_from_parsed(
            Some(&src),
            None,
            2048,
            1365,
            Some(300),
            false,
        )
        .unwrap();

        let parsed = ExifReader::new().read_raw(bytes).unwrap();
        assert_eq!(
            parsed
                .get_field(Tag::Orientation, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(1)
        );
        assert_eq!(
            parsed
                .get_field(Tag::PixelXDimension, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(2048)
        );
        assert_eq!(
            parsed
                .get_field(Tag::PixelYDimension, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(1365)
        );
        assert_eq!(
            parsed
                .get_field(Tag::XResolution, In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("300".to_string())
        );
        assert_eq!(
            parsed
                .get_field(Tag::ResolutionUnit, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(2)
        );
        assert!(parsed.get_field(Tag::Make, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::LensModel, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::GPSLatitude, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::GPSLongitude, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::Make, In::THUMBNAIL).is_none());
    }

    #[test]
    fn remove_gps_keeps_camera_metadata_and_strips_all_gps_tags() {
        let src = sample_source_exif();
        let bytes =
            build_export_exif_from_parsed(Some(&src), None, 1600, 1200, Some(72), true).unwrap();

        let parsed = ExifReader::new().read_raw(bytes).unwrap();
        assert!(parsed.get_field(Tag::Make, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::Model, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::ExposureTime, In::PRIMARY).is_some());
        assert!(
            parsed.fields().all(|field| field.tag.0 != Context::Gps),
            "expected zero GPS fields after remove_gps=true"
        );
    }

    #[test]
    fn remove_metadata_returns_none() {
        let missing = Path::new("/nonexistent/file.jpg");
        assert!(build_export_exif(missing, None, 100, 100, Some(300), true, false).is_none());
    }

    #[test]
    fn raw_metadata_fallback_synthesizes_camera_and_gps_and_honors_remove_gps() {
        let raw = sample_raw_metadata();

        let with_gps =
            build_export_exif_from_parsed(None, Some(&raw), 4000, 2667, Some(300), false).unwrap();
        let parsed = ExifReader::new().read_raw(with_gps).unwrap();
        assert!(parsed.get_field(Tag::Make, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::Model, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::LensModel, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::DateTimeOriginal, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::ExposureTime, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::FNumber, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::PhotographicSensitivity, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::FocalLength, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::GPSLatitude, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::GPSLongitudeRef, In::PRIMARY).is_some());
        assert!(parsed.get_field(Tag::GPSAltitude, In::PRIMARY).is_some());

        let without_gps =
            build_export_exif_from_parsed(None, Some(&raw), 4000, 2667, None, true).unwrap();
        let parsed_no_gps = ExifReader::new().read_raw(without_gps).unwrap();
        assert!(parsed_no_gps.get_field(Tag::Make, In::PRIMARY).is_some());
        assert!(parsed_no_gps
            .fields()
            .all(|field| field.tag.0 != Context::Gps));
    }
}
