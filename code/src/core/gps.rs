//! Pure-Rust GPS coordinates, GPX 1.0/1.1 XML parsing (via `roxmltree`),
//! timestamp interpolation with timezone/clock-offset adjustment, and Web
//! Mercator slippy-map projection math.
//!
//! Zero `egui` dependency so all geotagging logic is independently testable
//! (AGENTS.md).

use std::fmt;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const LAT_MIN: f64 = -90.0;
pub const LAT_MAX: f64 = 90.0;
pub const LON_MIN: f64 = -180.0;
pub const LON_MAX: f64 = 180.0;
pub const ALT_MIN: f64 = -1_000.0;
pub const ALT_MAX: f64 = 100_000.0;

pub const TILE_SIZE: f64 = 256.0;
pub const MIN_MAP_ZOOM: f64 = 2.0;
pub const MAX_MAP_ZOOM: f64 = 18.0;
pub const MAX_MERCATOR_LAT: f64 = 85.051_128_78;

/// WGS-84 geographic coordinates in signed decimal degrees with optional
/// elevation in meters above sea level.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct GpsCoordinates {
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub altitude: Option<f64>,
}

impl GpsCoordinates {
    pub fn new(latitude: f64, longitude: f64, altitude: Option<f64>) -> Self {
        Self {
            latitude,
            longitude,
            altitude,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.latitude.is_finite() || !(LAT_MIN..=LAT_MAX).contains(&self.latitude) {
            return Err(format!(
                "GPS latitude must be finite and between {LAT_MIN} and {LAT_MAX}"
            ));
        }
        if !self.longitude.is_finite() || !(LON_MIN..=LON_MAX).contains(&self.longitude) {
            return Err(format!(
                "GPS longitude must be finite and between {LON_MIN} and {LON_MAX}"
            ));
        }
        if let Some(alt) = self.altitude {
            if !alt.is_finite() || !(ALT_MIN..=ALT_MAX).contains(&alt) {
                return Err(format!(
                    "GPS altitude must be finite and between {ALT_MIN} and {ALT_MAX} m"
                ));
            }
        }
        Ok(())
    }

    /// Converts LibRaw's signed `[deg, min, sec]` GPS block into decimal
    /// degrees. Returns `None` for all-zero / non-finite no-fix blocks.
    pub fn from_libraw(gps: &rsraw::GpsInfo) -> Option<Self> {
        let has_nonzero = gps
            .latitude
            .iter()
            .chain(gps.longitude.iter())
            .any(|&v| v.is_finite() && v != 0.0);
        if !has_nonzero {
            return None;
        }
        if gps
            .latitude
            .iter()
            .chain(gps.longitude.iter())
            .any(|v| !v.is_finite())
        {
            return None;
        }
        let latitude = dms_f32_to_decimal(gps.latitude);
        let longitude = dms_f32_to_decimal(gps.longitude);
        let altitude = (gps.altitude.is_finite()
            && (ALT_MIN..=ALT_MAX).contains(&f64::from(gps.altitude)))
        .then_some(f64::from(gps.altitude));
        let coords = Self {
            latitude,
            longitude,
            altitude,
        };
        coords.validate().ok()?;
        Some(coords)
    }

    /// Short decimal readout, e.g. `"48.2096° N, 16.3694° E"`.
    pub fn format_short(&self) -> String {
        let lat_hemi = if self.latitude < 0.0 { 'S' } else { 'N' };
        let lon_hemi = if self.longitude < 0.0 { 'W' } else { 'E' };
        format!(
            "{:.4}° {}, {:.4}° {}",
            self.latitude.abs(),
            lat_hemi,
            self.longitude.abs(),
            lon_hemi
        )
    }
}

fn dms_f32_to_decimal(parts: [f32; 3]) -> f64 {
    let sign = if parts.iter().any(|&v| v < 0.0) {
        -1.0
    } else {
        1.0
    };
    let deg = f64::from(parts[0].abs());
    let min = f64::from(parts[1].abs());
    let sec = f64::from(parts[2].abs());
    sign * (deg + min / 60.0 + sec / 3600.0)
}

/// Decomposes signed decimal degrees into `(is_negative, deg, min, sec)`.
pub fn decimal_to_dms(value: f64) -> (bool, u32, u32, f64) {
    let negative = value < 0.0;
    let abs = value.abs();
    let deg = abs.floor() as u32;
    let rem_min = (abs - f64::from(deg)) * 60.0;
    let min = rem_min.floor() as u32;
    let sec = ((rem_min - f64::from(min)) * 60.0).clamp(0.0, 59.999_999);
    (negative, deg, min, sec)
}

/// Formats decimal degrees as `"48° 12' 34.5\" N (48.2096°)"`.
pub fn format_coordinate_dms(value: f64, positive: char, negative: char) -> String {
    let (is_neg, deg, min, sec) = decimal_to_dms(value);
    let hemisphere = if is_neg { negative } else { positive };
    format!("{deg}° {min}' {sec:.1}\" {hemisphere} ({value:.4}°)")
}

pub fn format_latitude(lat: f64) -> String {
    format_coordinate_dms(lat, 'N', 'S')
}

pub fn format_longitude(lon: f64) -> String {
    format_coordinate_dms(lon, 'E', 'W')
}

pub fn format_altitude(meters: f64) -> String {
    format!("{meters:.0} m")
}

/// Axis-aligned latitude/longitude bounding box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeoBounds {
    pub min_lat: f64,
    pub max_lat: f64,
    pub min_lon: f64,
    pub max_lon: f64,
}

impl GeoBounds {
    pub fn from_point(lat: f64, lon: f64) -> Self {
        Self {
            min_lat: lat,
            max_lat: lat,
            min_lon: lon,
            max_lon: lon,
        }
    }

    pub fn extend(&mut self, lat: f64, lon: f64) {
        self.min_lat = self.min_lat.min(lat);
        self.max_lat = self.max_lat.max(lat);
        self.min_lon = self.min_lon.min(lon);
        self.max_lon = self.max_lon.max(lon);
    }

    pub fn from_iter(iter: impl IntoIterator<Item = (f64, f64)>) -> Option<Self> {
        let mut iter = iter.into_iter();
        let (lat, lon) = iter.next()?;
        let mut bounds = Self::from_point(lat, lon);
        for (lat, lon) in iter {
            bounds.extend(lat, lon);
        }
        Some(bounds)
    }
}

/// One point along a GPX track segment.
#[derive(Clone, Debug, PartialEq)]
pub struct GpxPoint {
    pub latitude: f64,
    pub longitude: f64,
    pub altitude: Option<f64>,
    pub timestamp_utc: Option<i64>,
}

/// One continuous recorded segment of a GPX track.
#[derive(Clone, Debug, PartialEq)]
pub struct GpxSegment {
    pub points: Vec<GpxPoint>,
    /// Indices into `points` that carry valid UTC timestamps, sorted by time.
    timed_indices: Vec<usize>,
}

impl GpxSegment {
    fn from_points(points: Vec<GpxPoint>) -> Self {
        let mut timed_indices: Vec<usize> = points
            .iter()
            .enumerate()
            .filter_map(|(idx, pt)| pt.timestamp_utc.map(|_| idx))
            .collect();
        timed_indices.sort_by_key(|&idx| points[idx].timestamp_utc.unwrap_or(i64::MIN));
        Self {
            points,
            timed_indices,
        }
    }
}

/// Parsed GPX track (one or more continuous segments).
#[derive(Clone, Debug, PartialEq)]
pub struct GpxTrack {
    pub name: Option<String>,
    pub segments: Vec<GpxSegment>,
    pub bounds: Option<GeoBounds>,
    pub time_span_utc: Option<(i64, i64)>,
    pub total_points: usize,
    pub timed_points: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpxError {
    Io(String),
    Xml(String),
    NoPoints,
}

impl fmt::Display for GpxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "Could not read GPX file: {msg}"),
            Self::Xml(msg) => write!(f, "Invalid GPX XML: {msg}"),
            Self::NoPoints => write!(f, "GPX file contains no valid track points"),
        }
    }
}

impl std::error::Error for GpxError {}

/// Reads and parses a `.gpx` file from disk.
pub fn load_gpx_file(path: &Path) -> Result<GpxTrack, GpxError> {
    let xml = fs::read_to_string(path).map_err(|err| GpxError::Io(err.to_string()))?;
    parse_gpx_str(&xml)
}

/// Parses GPX 1.0/1.1 XML into a [`GpxTrack`]. Reads `<trk>/<trkseg>/<trkpt>`
/// first and falls back to `<rte>/<rtept>` when no track segments exist.
pub fn parse_gpx_str(xml: &str) -> Result<GpxTrack, GpxError> {
    let doc = roxmltree::Document::parse(xml).map_err(|err| GpxError::Xml(err.to_string()))?;
    let root = doc.root_element();

    let mut name: Option<String> = None;
    let mut segments: Vec<GpxSegment> = Vec::new();

    for node in root.descendants() {
        if !node.is_element() {
            continue;
        }
        let tag = node.tag_name().name();
        if tag == "trk" {
            if name.is_none() {
                name = child_text(node, "name");
            }
            for seg_node in node
                .children()
                .filter(|c| c.is_element() && c.tag_name().name() == "trkseg")
            {
                let pts = parse_point_children(seg_node, "trkpt");
                if !pts.is_empty() {
                    segments.push(GpxSegment::from_points(pts));
                }
            }
        }
    }

    // Fallback to `<rte>/<rtept>` if the GPX contains routes without tracks.
    if segments.is_empty() {
        for node in root.descendants() {
            if node.is_element() && node.tag_name().name() == "rte" {
                if name.is_none() {
                    name = child_text(node, "name");
                }
                let pts = parse_point_children(node, "rtept");
                if !pts.is_empty() {
                    segments.push(GpxSegment::from_points(pts));
                }
            }
        }
    }

    if name.is_none() {
        name = root
            .children()
            .find(|c| c.is_element() && c.tag_name().name() == "metadata")
            .and_then(|meta| child_text(meta, "name"));
    }

    if segments.is_empty() {
        return Err(GpxError::NoPoints);
    }

    let mut bounds: Option<GeoBounds> = None;
    let mut min_t: Option<i64> = None;
    let mut max_t: Option<i64> = None;
    let mut total_points = 0usize;
    let mut timed_points = 0usize;

    for seg in &segments {
        total_points += seg.points.len();
        timed_points += seg.timed_indices.len();
        for pt in &seg.points {
            match bounds.as_mut() {
                Some(b) => b.extend(pt.latitude, pt.longitude),
                None => bounds = Some(GeoBounds::from_point(pt.latitude, pt.longitude)),
            }
            if let Some(t) = pt.timestamp_utc {
                min_t = Some(min_t.map_or(t, |cur| cur.min(t)));
                max_t = Some(max_t.map_or(t, |cur| cur.max(t)));
            }
        }
    }

    Ok(GpxTrack {
        name,
        segments,
        bounds,
        time_span_utc: min_t.zip(max_t),
        total_points,
        timed_points,
    })
}

fn child_text(parent: roxmltree::Node<'_, '_>, tag: &str) -> Option<String> {
    parent
        .children()
        .find(|c| c.is_element() && c.tag_name().name() == tag)
        .and_then(|c| c.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_point_children(parent: roxmltree::Node<'_, '_>, point_tag: &str) -> Vec<GpxPoint> {
    let mut points = Vec::new();
    for pt_node in parent
        .children()
        .filter(|c| c.is_element() && c.tag_name().name() == point_tag)
    {
        let Some(lat) = pt_node
            .attribute("lat")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && (LAT_MIN..=LAT_MAX).contains(v))
        else {
            continue;
        };
        let Some(lon) = pt_node
            .attribute("lon")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && (LON_MIN..=LON_MAX).contains(v))
        else {
            continue;
        };
        let altitude = child_text(pt_node, "ele")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && (ALT_MIN..=ALT_MAX).contains(v));
        let timestamp_utc = child_text(pt_node, "time").and_then(|v| parse_iso8601_utc(&v));
        points.push(GpxPoint {
            latitude: lat,
            longitude: lon,
            altitude,
            timestamp_utc,
        });
    }
    points
}

/// Result of correlating one photo's timestamp against a [`GpxTrack`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GpxMatchStatus {
    Matched {
        coords: GpsCoordinates,
        interpolated: bool,
        nearest_delta_secs: i64,
    },
    OutOfRange {
        nearest_delta_secs: i64,
    },
    NoTimestamp,
}

impl GpxMatchStatus {
    pub fn matched_coords(self) -> Option<GpsCoordinates> {
        match self {
            Self::Matched { coords, .. } => Some(coords),
            Self::OutOfRange { .. } | Self::NoTimestamp => None,
        }
    }
}

/// Correlates a photo capture timestamp against `track`.
///
/// `effective_utc = photo_base_secs + offset_secs`.
/// - When `effective_utc` lies between two timed points in the same segment
///   separated by at most `max_gap_secs` (or any span when `max_gap_secs` is
///   `None`), linearly interpolates latitude, longitude (antimeridian-safe),
///   and elevation.
/// - Otherwise snaps to the closest trackpoint if within `max_gap_secs`.
pub fn correlate_photo(
    photo_base_secs: Option<i64>,
    offset_secs: i64,
    max_gap_secs: Option<i64>,
    track: &GpxTrack,
) -> GpxMatchStatus {
    let Some(base) = photo_base_secs else {
        return GpxMatchStatus::NoTimestamp;
    };
    let target_t = base.saturating_add(offset_secs);
    let max_gap = max_gap_secs.map(|g| g.max(0));

    let mut best_match: Option<(GpsCoordinates, bool, i64)> = None;
    let mut best_miss: Option<i64> = None;

    for seg in &track.segments {
        let timed = &seg.timed_indices;
        if timed.is_empty() {
            continue;
        }
        let pos = timed.partition_point(|&idx| seg.points[idx].timestamp_utc.unwrap_or(0) < target_t);

        // Exact hit at `pos`.
        if pos < timed.len() {
            let p = &seg.points[timed[pos]];
            let pt_t = p.timestamp_utc.unwrap_or(0);
            if pt_t == target_t {
                return GpxMatchStatus::Matched {
                    coords: GpsCoordinates::new(p.latitude, p.longitude, p.altitude),
                    interpolated: false,
                    nearest_delta_secs: 0,
                };
            }
        }

        // Bracketed between `pos - 1` and `pos` within the same segment.
        if pos > 0 && pos < timed.len() {
            let p0 = &seg.points[timed[pos - 1]];
            let p1 = &seg.points[timed[pos]];
            let t0 = p0.timestamp_utc.unwrap_or(0);
            let t1 = p1.timestamp_utc.unwrap_or(0);
            let span = t1.saturating_sub(t0);
            let d0 = target_t.saturating_sub(t0);
            let d1 = t1.saturating_sub(target_t);
            let nearest = d0.min(d1);

            if max_gap.is_none_or(|limit| span <= limit) && span > 0 {
                let frac = (d0 as f64) / (span as f64);
                let lat = p0.latitude + (p1.latitude - p0.latitude) * frac;
                let lon = interpolate_longitude(p0.longitude, p1.longitude, frac);
                let alt = match (p0.altitude, p1.altitude) {
                    (Some(a0), Some(a1)) => Some(a0 + (a1 - a0) * frac),
                    _ => None,
                };
                let coords = GpsCoordinates::new(lat, lon, alt);
                let replace = best_match.is_none_or(|(_, _, prev_d)| nearest < prev_d);
                if replace {
                    best_match = Some((coords, true, nearest));
                }
                continue;
            }
            // Gap exceeded: still allow snapping to whichever endpoint is within `max_gap`.
            let (snap_pt, snap_delta) = if d0 <= d1 { (p0, d0) } else { (p1, d1) };
            consider_endpoint(snap_pt, snap_delta, max_gap, &mut best_match, &mut best_miss);
        } else if pos == 0 {
            let p = &seg.points[timed[0]];
            let delta = p.timestamp_utc.unwrap_or(0).saturating_sub(target_t).abs();
            consider_endpoint(p, delta, max_gap, &mut best_match, &mut best_miss);
        } else {
            let p = &seg.points[timed[timed.len() - 1]];
            let delta = target_t.saturating_sub(p.timestamp_utc.unwrap_or(0)).abs();
            consider_endpoint(p, delta, max_gap, &mut best_match, &mut best_miss);
        }
    }

    if let Some((coords, interpolated, nearest_delta_secs)) = best_match {
        GpxMatchStatus::Matched {
            coords,
            interpolated,
            nearest_delta_secs,
        }
    } else {
        GpxMatchStatus::OutOfRange {
            nearest_delta_secs: best_miss.unwrap_or(i64::MAX),
        }
    }
}

fn consider_endpoint(
    point: &GpxPoint,
    delta: i64,
    max_gap: Option<i64>,
    best_match: &mut Option<(GpsCoordinates, bool, i64)>,
    best_miss: &mut Option<i64>,
) {
    if max_gap.is_none_or(|limit| delta <= limit) {
        let coords = GpsCoordinates::new(point.latitude, point.longitude, point.altitude);
        let replace = match best_match {
            None => true,
            Some((_, prev_interp, prev_delta)) => !*prev_interp && delta < *prev_delta,
        };
        if replace {
            *best_match = Some((coords, false, delta));
        }
    } else {
        *best_miss = Some(best_miss.map_or(delta, |prev| prev.min(delta)));
    }
}

/// Shortest-arc linear interpolation across the ±180° antimeridian.
fn interpolate_longitude(lon0: f64, lon1: f64, frac: f64) -> f64 {
    let mut delta = lon1 - lon0;
    if delta > 180.0 {
        delta -= 360.0;
    } else if delta < -180.0 {
        delta += 360.0;
    }
    let mut out = lon0 + delta * frac;
    if out > 180.0 {
        out -= 360.0;
    } else if out < -180.0 {
        out += 360.0;
    }
    out
}

/// Searches standard 30-minute timezone steps (`-14:00`..=`+14:00`) and returns
/// the offset (in seconds) that maximizes matched photos (preferring in-segment
/// interpolated hits over endpoint snaps) against `track`.
pub fn suggest_timezone_offset(
    photo_base_secs: &[i64],
    max_gap_secs: Option<i64>,
    track: &GpxTrack,
) -> Option<i64> {
    if photo_base_secs.is_empty() || track.timed_points == 0 {
        return None;
    }
    // (matched_count, interpolated_count, total_delta, offset_secs)
    let mut best: Option<(usize, usize, i128, i64)> = None;
    for half_hours in -28..=28 {
        let offset = half_hours * 1_800;
        let mut matched = 0usize;
        let mut interpolated_count = 0usize;
        let mut total_delta = 0i128;
        for &t in photo_base_secs {
            if let GpxMatchStatus::Matched {
                interpolated,
                nearest_delta_secs,
                ..
            } = correlate_photo(Some(t), offset, max_gap_secs, track)
            {
                matched += 1;
                if interpolated {
                    interpolated_count += 1;
                }
                total_delta += i128::from(nearest_delta_secs.abs());
            }
        }
        if matched == 0 {
            continue;
        }
        let is_better = match best {
            None => true,
            Some((best_m, best_i, best_d, best_off)) => {
                matched > best_m
                    || (matched == best_m && interpolated_count > best_i)
                    || (matched == best_m
                        && interpolated_count == best_i
                        && total_delta < best_d)
                    || (matched == best_m
                        && interpolated_count == best_i
                        && total_delta == best_d
                        && offset.abs() < best_off.abs())
            }
        };
        if is_better {
            best = Some((matched, interpolated_count, total_delta, offset));
        }
    }
    best.map(|(_, _, _, offset)| offset)
}

/// Parses an RFC 3339 / ISO 8601 timestamp (e.g. `"2026-08-15T12:30:05.4Z"` or
/// `"2026-08-15T14:30:05+02:00"`) into UTC Unix seconds.
pub fn parse_iso8601_utc(input: &str) -> Option<i64> {
    let s = input.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let parse_slice = |r: std::ops::Range<usize>| std::str::from_utf8(&bytes[r]).ok()?.parse::<i64>().ok();
    let (year, month, day) = (parse_slice(0..4)?, parse_slice(5..7)?, parse_slice(8..10)?);
    let (hour, minute, second) = (parse_slice(11..13)?, parse_slice(14..16)?, parse_slice(17..19)?);
    if !is_valid_civil_hms(year, month, day, hour, minute, second) {
        return None;
    }

    let mut rest = &s[19..];
    let mut round_up = 0i64;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            return None;
        }
        if after_dot.as_bytes()[0] >= b'5' {
            round_up = 1;
        }
        rest = &after_dot[digits_len..];
    }

    let tz_offset = if rest.is_empty() || rest.eq_ignore_ascii_case("Z") {
        0i64
    } else {
        parse_tz_offset(rest)?
    };

    let days = days_from_civil(year, month, day);
    let naive_secs = days * 86_400 + hour * 3_600 + minute * 60 + second + round_up;
    Some(naive_secs - tz_offset)
}

fn parse_tz_offset(rest: &str) -> Option<i64> {
    let bytes = rest.as_bytes();
    if bytes.is_empty() || !matches!(bytes[0], b'+' | b'-') {
        return None;
    }
    let sign = if bytes[0] == b'+' { 1 } else { -1 };
    let (h_str, m_str) = match bytes.len() {
        6 if bytes[3] == b':' => (&rest[1..3], &rest[4..6]),
        5 => (&rest[1..3], &rest[3..5]),
        _ => return None,
    };
    let hours = h_str.parse::<i64>().ok()?;
    let minutes = m_str.parse::<i64>().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3_600 + minutes * 60))
}

/// Parses LowLab's `"YYYY-MM-DD HH:MM:SS"` capture timestamp into naive Unix
/// seconds (wall-clock time interpreted as UTC).
pub fn parse_captured_at_secs(captured_at: &str) -> Option<i64> {
    let bytes = captured_at.trim().as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b' '
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let parse_slice = |r: std::ops::Range<usize>| std::str::from_utf8(&bytes[r]).ok()?.parse::<i64>().ok();
    let (year, month, day) = (parse_slice(0..4)?, parse_slice(5..7)?, parse_slice(8..10)?);
    let (hour, minute, second) = (parse_slice(11..13)?, parse_slice(14..16)?, parse_slice(17..19)?);
    if !is_valid_civil_hms(year, month, day, hour, minute, second) {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Formats UTC Unix seconds as `"YYYY-MM-DD HH:MM:SS"`.
pub fn format_utc_seconds(total_seconds: i64) -> String {
    let days = total_seconds.div_euclid(86_400);
    let secs_of_day = total_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        secs_of_day / 3_600,
        (secs_of_day % 3_600) / 60,
        secs_of_day % 60
    )
}

/// Formats a signed offset in seconds as `"+HH:MM:SS"` or `"-HH:MM:SS"`.
pub fn format_offset_hms(offset_secs: i64) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = offset_secs.unsigned_abs();
    let hours = abs / 3_600;
    let minutes = (abs % 3_600) / 60;
    let seconds = abs % 60;
    format!("{sign}{hours:02}:{minutes:02}:{seconds:02}")
}

/// Parses a signed offset like `"+02:00:00"`, `"-01:30"`, `"+00:00:45"`, or
/// plain seconds (`"-120"`) into signed seconds.
pub fn parse_offset_hms(input: &str) -> Option<i64> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (sign, body) = if let Some(rest) = trimmed.strip_prefix('-') {
        (-1i64, rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix('+') {
        (1i64, rest.trim())
    } else {
        (1i64, trimmed)
    };
    let parts: Vec<&str> = body.split(':').collect();
    let total: i64 = match parts.as_slice() {
        [secs] => secs.parse::<i64>().ok()?,
        [hours, mins] => {
            let h = hours.parse::<i64>().ok()?;
            let m = mins.parse::<i64>().ok()?;
            if m >= 60 {
                return None;
            }
            h.checked_mul(3_600)?.checked_add(m * 60)?
        }
        [hours, mins, secs] => {
            let h = hours.parse::<i64>().ok()?;
            let m = mins.parse::<i64>().ok()?;
            let s = secs.parse::<i64>().ok()?;
            if m >= 60 || s >= 60 {
                return None;
            }
            h.checked_mul(3_600)?
                .checked_add(m * 60)?
                .checked_add(s)?
        }
        _ => return None,
    };
    if !(0..=86_400 * 365).contains(&total) {
        return None;
    }
    Some(sign * total)
}

fn is_valid_civil_hms(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
) -> bool {
    if !(1..=12).contains(&month)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return false;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (1..=days_in_month).contains(&day)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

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

// ---------------------------------------------------------------------------
// Web Mercator slippy-map projection math
// ---------------------------------------------------------------------------

/// Converts `(lat, lon)` to global Web Mercator pixel coordinates at `zoom`.
pub fn lat_lon_to_world_px(lat: f64, lon: f64, zoom: f64) -> (f64, f64) {
    let scale = TILE_SIZE * 2f64.powf(zoom);
    let lat_clamped = lat.clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT);
    let lat_rad = lat_clamped.to_radians();
    let x = ((lon + 180.0) / 360.0) * scale;
    let y = (1.0 - (lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / std::f64::consts::PI) * 0.5 * scale;
    (x, y)
}

/// Inverse of [`lat_lon_to_world_px`]. Wraps longitude into `[-180, 180]`.
pub fn world_px_to_lat_lon(world_x: f64, world_y: f64, zoom: f64) -> (f64, f64) {
    let scale = TILE_SIZE * 2f64.powf(zoom);
    let lon_raw = (world_x / scale) * 360.0 - 180.0;
    let lon = wrap_longitude(lon_raw);
    let n = std::f64::consts::PI * (1.0 - 2.0 * (world_y / scale));
    let lat = n.sinh().atan().to_degrees().clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT);
    (lat, lon)
}

pub fn wrap_longitude(lon: f64) -> f64 {
    let mut wrapped = (lon + 180.0).rem_euclid(360.0) - 180.0;
    if wrapped == -180.0 && lon > 0.0 {
        wrapped = 180.0;
    }
    wrapped
}

/// Computes `(center_lat, center_lon, zoom)` so `bounds` fits inside a
/// `(viewport_w, viewport_h)` pixel rect with `padding` margin on each side.
pub fn fit_bounds_viewport(
    bounds: GeoBounds,
    viewport_w: f64,
    viewport_h: f64,
    padding: f64,
    max_zoom: f64,
) -> (f64, f64, f64) {
    let center_lat = ((bounds.min_lat + bounds.max_lat) * 0.5)
        .clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT);
    let center_lon = wrap_longitude((bounds.min_lon + bounds.max_lon) * 0.5);

    let avail_w = (viewport_w - padding * 2.0).max(32.0);
    let avail_h = (viewport_h - padding * 2.0).max(32.0);

    // Measure span at zoom 0, then solve for exact Mercator zoom.
    let (x0, y_top) = lat_lon_to_world_px(bounds.max_lat, bounds.min_lon, 0.0);
    let (x1, y_bot) = lat_lon_to_world_px(bounds.min_lat, bounds.max_lon, 0.0);
    let span_x = (x1 - x0).abs();
    let span_y = (y_bot - y_top).abs();

    if span_x < 1e-7 && span_y < 1e-7 {
        return (center_lat, center_lon, 14.0_f64.min(max_zoom));
    }

    let zoom_x = if span_x > 1e-9 {
        (avail_w / span_x).log2()
    } else {
        max_zoom
    };
    let zoom_y = if span_y > 1e-9 {
        (avail_h / span_y).log2()
    } else {
        max_zoom
    };
    let zoom = zoom_x
        .min(zoom_y)
        .clamp(MIN_MAP_ZOOM, max_zoom.min(MAX_MAP_ZOOM));
    (center_lat, center_lon, zoom)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_GPX: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<gpx version="1.1" creator="Test" xmlns="http://www.topografix.com/GPX/1/1">
  <trk>
    <name>Alpine Ridge</name>
    <trkseg>
      <trkpt lat="47.0000" lon="11.0000">
        <ele>1200.0</ele>
        <time>2026-08-15T10:00:00Z</time>
      </trkpt>
      <trkpt lat="47.0100" lon="11.0200">
        <ele>1300.0</ele>
        <time>2026-08-15T10:10:00Z</time>
      </trkpt>
    </trkseg>
    <trkseg>
      <trkpt lat="47.0500" lon="11.0500">
        <ele>1500.0</ele>
        <time>2026-08-15T12:00:00+00:00</time>
      </trkpt>
    </trkseg>
  </trk>
</gpx>"#;

    #[test]
    fn validates_coordinates_and_converts_libraw() {
        assert!(GpsCoordinates::new(48.2, 16.3, Some(200.0)).validate().is_ok());
        assert!(GpsCoordinates::new(91.0, 0.0, None).validate().is_err());
        assert!(GpsCoordinates::new(0.0, -181.0, None).validate().is_err());
        assert!(GpsCoordinates::new(f64::NAN, 0.0, None).validate().is_err());
        assert!(GpsCoordinates::new(0.0, 0.0, Some(f64::INFINITY)).validate().is_err());

        let empty = rsraw::GpsInfo::default();
        assert!(GpsCoordinates::from_libraw(&empty).is_none());

        let west = rsraw::GpsInfo {
            latitude: [47.0, 36.0, 22.5],
            longitude: [-122.0, -19.0, -55.0],
            gpstimestamp: [12.0, 0.0, 0.0],
            altitude: 356.25,
        };
        let coords = GpsCoordinates::from_libraw(&west).expect("valid libraw gps");
        assert!((coords.latitude - (47.0 + 36.0 / 60.0 + 22.5 / 3600.0)).abs() < 1e-6);
        assert!((coords.longitude + (122.0 + 19.0 / 60.0 + 55.0 / 3600.0)).abs() < 1e-6);
        assert_eq!(coords.altitude, Some(356.25));
    }

    #[test]
    fn parses_gpx_tracks_timestamps_and_bounds() {
        let track = parse_gpx_str(SAMPLE_GPX).expect("valid GPX");
        assert_eq!(track.name.as_deref(), Some("Alpine Ridge"));
        assert_eq!(track.segments.len(), 2);
        assert_eq!(track.total_points, 3);
        assert_eq!(track.timed_points, 3);
        let bounds = track.bounds.expect("bounds");
        assert!((bounds.min_lat - 47.0).abs() < 1e-9);
        assert!((bounds.max_lat - 47.05).abs() < 1e-9);
        assert!((bounds.min_lon - 11.0).abs() < 1e-9);
        assert!((bounds.max_lon - 11.05).abs() < 1e-9);
        let (t0, t1) = track.time_span_utc.expect("time span");
        assert_eq!(t1 - t0, 7200);
    }

    #[test]
    fn rejects_invalid_or_empty_gpx() {
        assert!(matches!(parse_gpx_str("<not-closed"), Err(GpxError::Xml(_))));
        assert!(matches!(
            parse_gpx_str("<gpx><trk><trkseg/></trk></gpx>"),
            Err(GpxError::NoPoints)
        ));
    }

    #[test]
    fn parses_iso8601_offsets_and_fractional_seconds() {
        let z = parse_iso8601_utc("2026-08-15T10:00:00Z").expect("Z");
        let plus2 = parse_iso8601_utc("2026-08-15T12:00:00+02:00").expect("+02:00");
        assert_eq!(z, plus2);
        let frac = parse_iso8601_utc("2026-08-15T10:00:00.600Z").expect("frac");
        assert_eq!(frac, z + 1);
        let minus = parse_iso8601_utc("2026-08-15T04:30:00-05:30").expect("-05:30");
        assert_eq!(minus, z);
    }

    #[test]
    fn correlates_interpolated_snapped_offset_and_out_of_range() {
        let track = parse_gpx_str(SAMPLE_GPX).expect("valid GPX");
        let t_mid_camera_local = parse_captured_at_secs("2026-08-15 12:05:00").expect("local");

        // Camera is in UTC+2, so offset = -7200s maps 12:05:00 -> 10:05:00 UTC (exact midpoint).
        let status = correlate_photo(Some(t_mid_camera_local), -7_200, Some(900), &track);
        match status {
            GpxMatchStatus::Matched {
                coords,
                interpolated,
                nearest_delta_secs,
            } => {
                assert!(interpolated);
                assert_eq!(nearest_delta_secs, 300);
                assert!((coords.latitude - 47.005).abs() < 1e-6);
                assert!((coords.longitude - 11.01).abs() < 1e-6);
                assert!((coords.altitude.expect("alt") - 1250.0).abs() < 1e-6);
            }
            other => panic!("expected Matched, got {other:?}"),
        }

        // Between segments (11:00 UTC) with 15 min max gap -> OutOfRange.
        let t_gap = parse_captured_at_secs("2026-08-15 11:00:00").expect("gap");
        assert!(matches!(
            correlate_photo(Some(t_gap), 0, Some(900), &track),
            GpxMatchStatus::OutOfRange { .. }
        ));

        // Missing timestamp -> NoTimestamp.
        assert_eq!(
            correlate_photo(None, 0, Some(900), &track),
            GpxMatchStatus::NoTimestamp
        );

        // Auto-suggest timezone finds -02:00 (-7200s).
        let suggested = suggest_timezone_offset(&[t_mid_camera_local], Some(900), &track);
        assert_eq!(suggested, Some(-7_200));
    }

    #[test]
    fn interpolates_across_antimeridian() {
        let lon = interpolate_longitude(179.5, -179.5, 0.5);
        assert!((lon.abs() - 180.0).abs() < 1e-6, "got {lon}");
    }

    #[test]
    fn round_trips_offset_hms_and_mercator_projection() {
        assert_eq!(format_offset_hms(7_265), "+02:01:05");
        assert_eq!(format_offset_hms(-3_645), "-01:00:45");
        assert_eq!(parse_offset_hms("+02:01:05"), Some(7_265));
        assert_eq!(parse_offset_hms("-01:00:45"), Some(-3_645));
        assert_eq!(parse_offset_hms("-02:00"), Some(-7_200));

        let (wx, wy) = lat_lon_to_world_px(48.2082, 16.3738, 12.5);
        let (lat, lon) = world_px_to_lat_lon(wx, wy, 12.5);
        assert!((lat - 48.2082).abs() < 1e-6);
        assert!((lon - 16.3738).abs() < 1e-6);

        let bounds = GeoBounds {
            min_lat: 47.0,
            max_lat: 47.1,
            min_lon: 11.0,
            max_lon: 11.2,
        };
        let (clat, clon, zoom) = fit_bounds_viewport(bounds, 800.0, 600.0, 40.0, 17.0);
        assert!((clat - 47.05).abs() < 1e-6);
        assert!((clon - 11.1).abs() < 1e-6);
        assert!((9.0..=14.0).contains(&zoom), "unexpected zoom {zoom}");
    }
}
