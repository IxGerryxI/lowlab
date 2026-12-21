//! Disposable, rebuildable local SQLite Library Index (`$XDG_CACHE_HOME/lowlab/index.sqlite3`).
//!
//! Architectural invariants (ADR-0004):
//! - Strictly derived from image files and `.lowlab` sidecars on disk.
//! - Deleting this file never loses user edits, ratings, cull flags, GPS
//!   overrides, Image Groups, static Collections, or Smart Collections.
//! - Always stored locally in `$XDG_CACHE_HOME/lowlab/` (never on NAS/cloud).
//! - Sidecar Supremacy: any `(mtime, size)` mismatch between disk and SQLite
//!   silently overwrites the cached row from disk.
//! - Corrupt or schema-mismatched cache DBs are automatically deleted and
//!   recreated cleanly.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::env;
use std::fmt;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use image::codecs::jpeg::JpegEncoder;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, ErrorCode, OptionalExtension};
use uuid::Uuid;

use crate::core::gps::GpsCoordinates;
use crate::core::library_query::{
    CullFlagFilter, EditedFilter, FileTypeFilter, GpsFilter, IndexScope, LibraryFilter,
};
use crate::core::loader::{self, ImageMetadata};
use crate::core::settings::{path_from_bytes, path_to_bytes, LibrarySort};
use crate::core::sidecar::{self, CullFlag, GpsOverride, ImageSidecar};
use crate::core::thumb_worker::{self, FileThumbData, ThumbImage};

pub const INDEX_SCHEMA_VERSION: i64 = 1;
pub const DEFAULT_THUMB_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;
const THUMB_EVICT_WATERMARK_NUM: u64 = 85;
const THUMB_EVICT_WATERMARK_DEN: u64 = 100;
const THUMB_JPEG_QUALITY: u8 = 82;

const SCHEMA_SQL: &str = "
CREATE TABLE roots (
    path BLOB PRIMARY KEY,
    is_online INTEGER NOT NULL DEFAULT 1,
    last_scanned_at INTEGER
);

CREATE TABLE images (
    path BLOB PRIMARY KEY,
    root_path BLOB NOT NULL,
    parent_dir BLOB NOT NULL,
    filename_lower TEXT NOT NULL,
    file_size INTEGER NOT NULL,
    file_mtime_ns INTEGER NOT NULL,
    sidecar_size INTEGER,
    sidecar_mtime_ns INTEGER,
    is_raw INTEGER NOT NULL,
    make TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL DEFAULT '',
    lens_make TEXT NOT NULL DEFAULT '',
    lens_name TEXT NOT NULL DEFAULT '',
    lens_spec TEXT,
    captured_at TEXT,
    sort_timestamp INTEGER,
    capture_tz_offset_secs INTEGER,
    embedded_rating INTEGER,
    embedded_lat REAL,
    embedded_lon REAL,
    embedded_alt REAL,
    rating_override INTEGER,
    cull_flag TEXT NOT NULL DEFAULT 'none',
    has_edits INTEGER NOT NULL DEFAULT 0,
    gps_override_kind TEXT NOT NULL DEFAULT 'none',
    gps_override_lat REAL,
    gps_override_lon REAL,
    gps_override_alt REAL,
    effective_rating INTEGER,
    has_gps INTEGER NOT NULL DEFAULT 0,
    group_id TEXT,
    group_cover INTEGER NOT NULL DEFAULT 0,
    indexed_at INTEGER NOT NULL
);

CREATE INDEX idx_images_parent_dir ON images (parent_dir);
CREATE INDEX idx_images_root_path ON images (root_path);
CREATE INDEX idx_images_sort_ts ON images (sort_timestamp DESC);
CREATE INDEX idx_images_facets
    ON images (cull_flag, has_edits, has_gps, effective_rating, is_raw);
CREATE INDEX idx_images_camera_lens ON images (model, lens_name);

CREATE TABLE thumbnails (
    path BLOB PRIMARY KEY REFERENCES images(path) ON DELETE CASCADE,
    width INTEGER NOT NULL,
    height INTEGER NOT NULL,
    jpeg BLOB NOT NULL,
    byte_len INTEGER NOT NULL,
    last_accessed INTEGER NOT NULL
);

CREATE INDEX idx_thumbnails_lru ON thumbnails (last_accessed ASC);
";

#[derive(Debug)]
pub enum IndexError {
    Io(std::io::Error),
    Sql(rusqlite::Error),
    Invalid(String),
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Sql(e) => write!(f, "{e}"),
            Self::Invalid(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for IndexError {}

impl From<std::io::Error> for IndexError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for IndexError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

/// Compact filesystem metadata used for Sidecar-Supremacy change detection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStat {
    pub size: i64,
    pub mtime_ns: i64,
}

/// Stored `(file, sidecar)` stat pair for fast Phase-1 crawl diffing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredFileStat {
    pub file_size: i64,
    pub file_mtime_ns: i64,
    pub sidecar_size: Option<i64>,
    pub sidecar_mtime_ns: Option<i64>,
}

impl StoredFileStat {
    pub fn matches_disk(self, file: FileStat, sidecar: Option<FileStat>) -> bool {
        self.file_size == file.size
            && self.file_mtime_ns == file.mtime_ns
            && self.sidecar_size == sidecar.map(|s| s.size)
            && self.sidecar_mtime_ns == sidecar.map(|s| s.mtime_ns)
    }
}

/// Sidecar-derived summary fields written on index extraction or direct
/// `SidecarWorker` write-through.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SidecarIndexSummary {
    pub rating_override: Option<u8>,
    pub cull_flag: CullFlag,
    pub has_edits: bool,
    pub gps_override: Option<GpsOverride>,
    pub group_id: Option<Uuid>,
    pub group_cover: bool,
}

impl SidecarIndexSummary {
    pub fn from_sidecar(sc: &ImageSidecar) -> Self {
        Self {
            rating_override: sc.metadata.rating_override,
            cull_flag: sc.metadata.cull_flag,
            has_edits: sc.has_edits(),
            gps_override: sc.metadata.gps_override.clone(),
            group_id: sc.metadata.group_id,
            group_cover: sc.metadata.group_cover,
        }
    }
}

/// Full indexed row written to `images`.
#[derive(Clone, Debug)]
pub struct IndexedImageWrite {
    pub path: PathBuf,
    pub root_path: PathBuf,
    pub file_stat: FileStat,
    pub sidecar_stat: Option<FileStat>,
    pub is_raw: bool,
    pub metadata: ImageMetadata,
    pub sidecar: SidecarIndexSummary,
    pub indexed_at: i64,
}

/// Row returned by `LibraryIndex::query_scope`.
#[derive(Clone, Debug)]
pub struct IndexedImageRow {
    pub path: PathBuf,
    pub metadata: ImageMetadata,
    pub rating_override: Option<u8>,
    pub cull_flag: CullFlag,
    pub has_edits: bool,
    pub gps_override: Option<GpsOverride>,
    pub group_id: Option<Uuid>,
    pub group_cover: bool,
    pub has_gps: bool,
    pub is_offline: bool,
}

/// Encoded 256 px JPEG thumbnail ready for `thumbnails` table storage.
#[derive(Clone, Debug)]
pub struct EncodedThumb {
    pub width: u32,
    pub height: u32,
    pub jpeg: Vec<u8>,
}

/// Source-level shoot readiness counts computed over the full unfiltered scope
/// (mirrors `ui::library::ReadinessCounts`, ADR-0002).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndexReadinessCounts {
    pub total_images: usize,
    pub scanned: usize,
    pub unflagged: usize,
    pub green: usize,
    pub yellow: usize,
    pub red: usize,
    pub edited: usize,
    pub with_gps: usize,
}

/// Complete output of `LibraryIndex::query_scope`.
#[derive(Clone, Debug, Default)]
pub struct IndexQueryResult {
    pub rows: Vec<IndexedImageRow>,
    pub offline_paths: HashSet<PathBuf>,
    pub readiness: IndexReadinessCounts,
    pub camera_choices: BTreeSet<String>,
    pub lens_choices: BTreeSet<String>,
    pub total_indexed_count: usize,
}

/// Diagnostics shown in the Settings dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexStats {
    pub indexed_photos: usize,
    pub cached_thumbnails: usize,
    pub thumb_bytes: u64,
    pub thumb_cap_bytes: u64,
    pub db_bytes: u64,
    pub db_path: Option<PathBuf>,
    pub in_memory_fallback: bool,
}

/// Default `$XDG_CACHE_HOME/lowlab/index.sqlite3` location.
pub fn default_index_path() -> Option<PathBuf> {
    if let Some(cache_home) = env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(cache_home).join("lowlab/index.sqlite3"));
    }
    let home = env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".cache/lowlab/index.sqlite3"))
}

pub fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn stat_file(path: &Path) -> Option<FileStat> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = meta.len().min(i64::MAX as u64) as i64;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    Some(FileStat { size, mtime_ns })
}

pub fn stat_sidecar_for_image(image_path: &Path) -> Option<FileStat> {
    let sc_path = sidecar::sidecar_path(image_path);
    stat_file(&sc_path)
}

/// Extracts metadata, sidecar summary, and JPEG-encoded thumbnail for `path`
/// using the shared `thumb_worker::extract_file_data` pipeline.
pub fn extract_for_index(
    path: &Path,
    root_path: &Path,
    now_secs: i64,
) -> Option<(IndexedImageWrite, Option<EncodedThumb>)> {
    let file_stat = stat_file(path)?;
    let sidecar_stat = stat_sidecar_for_image(path);
    let FileThumbData {
        image,
        metadata,
        sidecar,
        has_gps: _,
    } = thumb_worker::extract_file_data(path, true);
    let mut meta = metadata.unwrap_or_default();
    if meta.sort_timestamp.is_none() {
        loader::apply_filesystem_date_fallback(path, &mut meta);
    }
    let sc_summary = SidecarIndexSummary {
        rating_override: sidecar.rating_override.flatten(),
        cull_flag: sidecar.cull_flag.unwrap_or(CullFlag::None),
        has_edits: sidecar.has_edits.unwrap_or(false),
        gps_override: sidecar.gps_override.flatten(),
        group_id: sidecar.group_id.flatten(),
        group_cover: sidecar.group_cover.unwrap_or(false),
    };
    let encoded_thumb = image.as_ref().and_then(encode_thumb_jpeg);
    let write = IndexedImageWrite {
        path: path.to_path_buf(),
        root_path: root_path.to_path_buf(),
        file_stat,
        sidecar_stat,
        is_raw: loader::is_raw_path(path),
        metadata: meta,
        sidecar: sc_summary,
        indexed_at: now_secs,
    };
    Some((write, encoded_thumb))
}

pub fn encode_thumb_jpeg(thumb: &ThumbImage) -> Option<EncodedThumb> {
    let width = u32::try_from(thumb.size[0]).ok()?;
    let height = u32::try_from(thumb.size[1]).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let mut buf = Vec::with_capacity(8 * 1024);
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, THUMB_JPEG_QUALITY);
    encoder
        .encode(&thumb.rgb8, width, height, image::ExtendedColorType::Rgb8)
        .ok()?;
    Some(EncodedThumb {
        width,
        height,
        jpeg: buf,
    })
}

pub fn decode_thumb_jpeg(jpeg: &[u8]) -> Option<ThumbImage> {
    let dyn_img = image::load(Cursor::new(jpeg), image::ImageFormat::Jpeg).ok()?;
    let rgb = dyn_img.to_rgb8();
    let size = [rgb.width() as usize, rgb.height() as usize];
    Some(ThumbImage {
        rgb8: rgb.into_raw(),
        size,
    })
}

pub struct LibraryIndex {
    conn: Connection,
    db_path: Option<PathBuf>,
    in_memory_fallback: bool,
    thumb_cap_bytes: u64,
}

impl LibraryIndex {
    /// Opens `$XDG_CACHE_HOME/lowlab/index.sqlite3`, auto-rebuilding on
    /// corruption/version mismatch and falling back to an in-memory DB if
    /// `$XDG_CACHE_HOME` is unavailable or unwritable.
    pub fn open_default() -> Result<Self, IndexError> {
        if let Some(path) = default_index_path() {
            match Self::open_at(&path) {
                Ok(index) => return Ok(index),
                Err(error) => {
                    eprintln!(
                        "[lowlab] failed to open cache index at {}: {error}; falling back to in-memory index",
                        path.display()
                    );
                }
            }
        }
        let mut mem = Self::open_in_memory()?;
        mem.in_memory_fallback = true;
        Ok(mem)
    }

    pub fn open_at(path: &Path) -> Result<Self, IndexError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        match Self::try_open_existing_or_create(path) {
            Ok(conn) => Ok(Self {
                conn,
                db_path: Some(path.to_path_buf()),
                in_memory_fallback: false,
                thumb_cap_bytes: DEFAULT_THUMB_CACHE_MAX_BYTES,
            }),
            Err(error) if is_recoverable_cache_error(&error) => {
                eprintln!(
                    "[lowlab] rebuilding disposable index {} after cache error: {error}",
                    path.display()
                );
                remove_sqlite_files(path);
                let conn = Self::create_fresh_at(path)?;
                Ok(Self {
                    conn,
                    db_path: Some(path.to_path_buf()),
                    in_memory_fallback: false,
                    thumb_cap_bytes: DEFAULT_THUMB_CACHE_MAX_BYTES,
                })
            }
            Err(error) => Err(error),
        }
    }

    pub fn open_in_memory() -> Result<Self, IndexError> {
        let conn = Connection::open_in_memory()?;
        configure_connection(&conn, false)?;
        create_schema(&conn)?;
        Ok(Self {
            conn,
            db_path: None,
            in_memory_fallback: false,
            thumb_cap_bytes: DEFAULT_THUMB_CACHE_MAX_BYTES,
        })
    }

    #[cfg(test)]
    pub(crate) fn set_thumb_cap_bytes(&mut self, max_bytes: u64) {
        self.thumb_cap_bytes = max_bytes;
    }

    fn try_open_existing_or_create(path: &Path) -> Result<Connection, IndexError> {
        let conn = Connection::open(path)?;
        configure_connection(&conn, true)?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version == 0 {
            create_schema(&conn)?;
            return Ok(conn);
        }
        if version != INDEX_SCHEMA_VERSION {
            return Err(IndexError::Invalid(format!(
                "index schema version mismatch ({version} != {INDEX_SCHEMA_VERSION})"
            )));
        }
        // Quick structural sanity check on required tables.
        let _: i64 = conn.query_row("SELECT COUNT(*) FROM images", [], |row| row.get(0))?;
        let _: i64 = conn.query_row("SELECT COUNT(*) FROM thumbnails", [], |row| row.get(0))?;
        let _: i64 = conn.query_row("SELECT COUNT(*) FROM roots", [], |row| row.get(0))?;
        Ok(conn)
    }

    fn create_fresh_at(path: &Path) -> Result<Connection, IndexError> {
        let conn = Connection::open(path)?;
        configure_connection(&conn, true)?;
        create_schema(&conn)?;
        Ok(conn)
    }

    /// Synchronizes configured `library_roots`. Roots removed by the user have
    /// their rows and cached thumbnails purged; newly added roots are inserted.
    pub fn sync_roots(&mut self, roots: &[PathBuf]) -> Result<(), IndexError> {
        let desired: HashSet<Vec<u8>> = roots.iter().map(|r| path_to_bytes(r)).collect();
        let existing: Vec<Vec<u8>> = {
            let mut stmt = self.conn.prepare("SELECT path FROM roots")?;
            let mapped = stmt
                .query_map([], |row| row.get::<_, Vec<u8>>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            mapped
        };
        let tx = self.conn.transaction()?;
        {
            let mut del_root = tx.prepare("DELETE FROM roots WHERE path = ?1")?;
            let mut del_images = tx.prepare("DELETE FROM images WHERE root_path = ?1")?;
            for old in existing {
                if !desired.contains(&old) {
                    del_images.execute(params![&old])?;
                    del_root.execute(params![&old])?;
                }
            }
            let mut ins_root =
                tx.prepare("INSERT OR IGNORE INTO roots (path, is_online) VALUES (?1, 1)")?;
            for root in roots {
                ins_root.execute(params![path_to_bytes(root)])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_root_online(
        &mut self,
        root: &Path,
        online: bool,
        scanned_at: Option<i64>,
    ) -> Result<(), IndexError> {
        let bytes = path_to_bytes(root);
        self.conn.execute(
            "INSERT INTO roots (path, is_online, last_scanned_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(path) DO UPDATE SET
                 is_online = excluded.is_online,
                 last_scanned_at = COALESCE(excluded.last_scanned_at, roots.last_scanned_at)",
            params![bytes, i64::from(online), scanned_at],
        )?;
        Ok(())
    }

    pub fn offline_roots(&self) -> Result<HashSet<PathBuf>, IndexError> {
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM roots WHERE is_online = 0")?;
        let rows = stmt
            .query_map([], |row| row.get::<_, Vec<u8>>(0))?
            .map(|res| res.map(path_from_bytes))
            .collect::<Result<HashSet<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_stats_under_root(
        &self,
        root: &Path,
    ) -> Result<HashMap<PathBuf, StoredFileStat>, IndexError> {
        let mut stmt = self.conn.prepare(
            "SELECT path, file_size, file_mtime_ns, sidecar_size, sidecar_mtime_ns
             FROM images WHERE root_path = ?1",
        )?;
        let rows = stmt.query_map(params![path_to_bytes(root)], |row| {
            Ok((
                path_from_bytes(row.get::<_, Vec<u8>>(0)?),
                StoredFileStat {
                    file_size: row.get(1)?,
                    file_mtime_ns: row.get(2)?,
                    sidecar_size: row.get(3)?,
                    sidecar_mtime_ns: row.get(4)?,
                },
            ))
        })?;
        let mut map = HashMap::new();
        for entry in rows {
            let (p, s) = entry?;
            map.insert(p, s);
        }
        Ok(map)
    }

    pub fn list_stats_in_folder(
        &self,
        folder: &Path,
        recursive: bool,
    ) -> Result<HashMap<PathBuf, StoredFileStat>, IndexError> {
        let mut map = HashMap::new();
        if recursive {
            let (lo, hi) = folder_prefix_range(folder);
            let mut stmt = self.conn.prepare(
                "SELECT path, file_size, file_mtime_ns, sidecar_size, sidecar_mtime_ns
                 FROM images
                 WHERE parent_dir = ?1 OR (path >= ?2 AND path < ?3)",
            )?;
            let rows = stmt.query_map(params![path_to_bytes(folder), lo, hi], |row| {
                Ok((
                    path_from_bytes(row.get::<_, Vec<u8>>(0)?),
                    StoredFileStat {
                        file_size: row.get(1)?,
                        file_mtime_ns: row.get(2)?,
                        sidecar_size: row.get(3)?,
                        sidecar_mtime_ns: row.get(4)?,
                    },
                ))
            })?;
            for entry in rows {
                let (p, s) = entry?;
                map.insert(p, s);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT path, file_size, file_mtime_ns, sidecar_size, sidecar_mtime_ns
                 FROM images WHERE parent_dir = ?1",
            )?;
            let rows = stmt.query_map(params![path_to_bytes(folder)], |row| {
                Ok((
                    path_from_bytes(row.get::<_, Vec<u8>>(0)?),
                    StoredFileStat {
                        file_size: row.get(1)?,
                        file_mtime_ns: row.get(2)?,
                        sidecar_size: row.get(3)?,
                        sidecar_mtime_ns: row.get(4)?,
                    },
                ))
            })?;
            for entry in rows {
                let (p, s) = entry?;
                map.insert(p, s);
            }
        }
        Ok(map)
    }

    pub fn upsert_batch(
        &mut self,
        batch: &[(IndexedImageWrite, Option<EncodedThumb>)],
    ) -> Result<(), IndexError> {
        if batch.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut upsert_img = tx.prepare(
                "INSERT INTO images (
                    path, root_path, parent_dir, filename_lower,
                    file_size, file_mtime_ns, sidecar_size, sidecar_mtime_ns,
                    is_raw, make, model, lens_make, lens_name, lens_spec,
                    captured_at, sort_timestamp, capture_tz_offset_secs,
                    embedded_rating, embedded_lat, embedded_lon, embedded_alt,
                    rating_override, cull_flag, has_edits,
                    gps_override_kind, gps_override_lat, gps_override_lon, gps_override_alt,
                    effective_rating, has_gps, group_id, group_cover, indexed_at
                ) VALUES (
                    ?1, ?2, ?3, ?4,
                    ?5, ?6, ?7, ?8,
                    ?9, ?10, ?11, ?12, ?13, ?14,
                    ?15, ?16, ?17,
                    ?18, ?19, ?20, ?21,
                    ?22, ?23, ?24,
                    ?25, ?26, ?27, ?28,
                    ?29, ?30, ?31, ?32, ?33
                )
                ON CONFLICT(path) DO UPDATE SET
                    root_path = excluded.root_path,
                    parent_dir = excluded.parent_dir,
                    filename_lower = excluded.filename_lower,
                    file_size = excluded.file_size,
                    file_mtime_ns = excluded.file_mtime_ns,
                    sidecar_size = excluded.sidecar_size,
                    sidecar_mtime_ns = excluded.sidecar_mtime_ns,
                    is_raw = excluded.is_raw,
                    make = excluded.make,
                    model = excluded.model,
                    lens_make = excluded.lens_make,
                    lens_name = excluded.lens_name,
                    lens_spec = excluded.lens_spec,
                    captured_at = excluded.captured_at,
                    sort_timestamp = excluded.sort_timestamp,
                    capture_tz_offset_secs = excluded.capture_tz_offset_secs,
                    embedded_rating = excluded.embedded_rating,
                    embedded_lat = excluded.embedded_lat,
                    embedded_lon = excluded.embedded_lon,
                    embedded_alt = excluded.embedded_alt,
                    rating_override = excluded.rating_override,
                    cull_flag = excluded.cull_flag,
                    has_edits = excluded.has_edits,
                    gps_override_kind = excluded.gps_override_kind,
                    gps_override_lat = excluded.gps_override_lat,
                    gps_override_lon = excluded.gps_override_lon,
                    gps_override_alt = excluded.gps_override_alt,
                    effective_rating = excluded.effective_rating,
                    has_gps = excluded.has_gps,
                    group_id = excluded.group_id,
                    group_cover = excluded.group_cover,
                    indexed_at = excluded.indexed_at",
            )?;
            let mut upsert_thumb = tx.prepare(
                "INSERT INTO thumbnails (path, width, height, jpeg, byte_len, last_accessed)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(path) DO UPDATE SET
                    width = excluded.width,
                    height = excluded.height,
                    jpeg = excluded.jpeg,
                    byte_len = excluded.byte_len,
                    last_accessed = excluded.last_accessed",
            )?;
            for (item, thumb) in batch {
                let path_bytes = path_to_bytes(&item.path);
                let root_bytes = path_to_bytes(&item.root_path);
                let parent_bytes = item
                    .path
                    .parent()
                    .map(path_to_bytes)
                    .unwrap_or_default();
                let filename_lower = item
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                let effective_rating = compute_effective_rating(
                    item.sidecar.rating_override,
                    item.metadata.rating,
                );
                let has_gps = sidecar::resolve_effective_gps(
                    item.metadata.gps,
                    item.sidecar.gps_override.as_ref(),
                )
                .is_some();
                let (emb_lat, emb_lon, emb_alt) = match item.metadata.gps {
                    Some(g) => (Some(g.latitude), Some(g.longitude), g.altitude),
                    None => (None, None, None),
                };
                let (ov_kind, ov_lat, ov_lon, ov_alt) =
                    encode_gps_override(item.sidecar.gps_override.as_ref());
                upsert_img.execute(params![
                    &path_bytes,
                    &root_bytes,
                    &parent_bytes,
                    &filename_lower,
                    item.file_stat.size,
                    item.file_stat.mtime_ns,
                    item.sidecar_stat.map(|s| s.size),
                    item.sidecar_stat.map(|s| s.mtime_ns),
                    i64::from(item.is_raw),
                    &item.metadata.make,
                    &item.metadata.model,
                    &item.metadata.lens_make,
                    &item.metadata.lens_name,
                    item.metadata.lens_spec.as_deref(),
                    item.metadata.captured_at.as_deref(),
                    item.metadata.sort_timestamp,
                    item.metadata.capture_tz_offset_secs,
                    item.metadata.rating.map(i64::from),
                    emb_lat,
                    emb_lon,
                    emb_alt,
                    item.sidecar.rating_override.map(i64::from),
                    cull_flag_to_db(item.sidecar.cull_flag),
                    i64::from(item.sidecar.has_edits),
                    ov_kind,
                    ov_lat,
                    ov_lon,
                    ov_alt,
                    effective_rating.map(i64::from),
                    i64::from(has_gps),
                    item.sidecar.group_id.map(|id| id.to_string()),
                    i64::from(item.sidecar.group_cover),
                    item.indexed_at,
                ])?;
                if let Some(t) = thumb {
                    upsert_thumb.execute(params![
                        &path_bytes,
                        i64::from(t.width),
                        i64::from(t.height),
                        &t.jpeg,
                        t.jpeg.len() as i64,
                        item.indexed_at,
                    ])?;
                }
            }
        }
        tx.commit()?;
        self.evict_thumbnails_if_needed()?;
        Ok(())
    }

    /// Direct write-through from `SidecarWorker` — updates only the sidecar
    /// columns without re-reading the RAW file or thumbnail. Returns `true` if
    /// an indexed row existed and was updated.
    pub fn update_sidecar_summary(
        &mut self,
        path: &Path,
        sidecar_stat: Option<FileStat>,
        summary: &SidecarIndexSummary,
    ) -> Result<bool, IndexError> {
        let path_bytes = path_to_bytes(path);
        struct EmbeddedGpsRow {
            rating: Option<i64>,
            lat: Option<f64>,
            lon: Option<f64>,
            alt: Option<f64>,
        }
        let existing: Option<EmbeddedGpsRow> = self
            .conn
            .query_row(
                "SELECT embedded_rating, embedded_lat, embedded_lon, embedded_alt FROM images WHERE path = ?1",
                params![&path_bytes],
                |row| {
                    Ok(EmbeddedGpsRow {
                        rating: row.get(0)?,
                        lat: row.get(1)?,
                        lon: row.get(2)?,
                        alt: row.get(3)?,
                    })
                },
            )
            .optional()?;
        let Some(EmbeddedGpsRow {
            rating: emb_rating,
            lat: emb_lat,
            lon: emb_lon,
            alt: emb_alt,
        }) = existing
        else {
            return Ok(false);
        };
        let embedded_rating = emb_rating.and_then(|v| u8::try_from(v).ok());
        let embedded_gps = match (emb_lat, emb_lon) {
            (Some(latitude), Some(longitude)) => Some(GpsCoordinates {
                latitude,
                longitude,
                altitude: emb_alt,
            }),
            _ => None,
        };
        let effective_rating = compute_effective_rating(summary.rating_override, embedded_rating);
        let has_gps =
            sidecar::resolve_effective_gps(embedded_gps, summary.gps_override.as_ref()).is_some();
        let (ov_kind, ov_lat, ov_lon, ov_alt) = encode_gps_override(summary.gps_override.as_ref());
        let updated = self.conn.execute(
            "UPDATE images SET
                sidecar_size = ?2,
                sidecar_mtime_ns = ?3,
                rating_override = ?4,
                cull_flag = ?5,
                has_edits = ?6,
                gps_override_kind = ?7,
                gps_override_lat = ?8,
                gps_override_lon = ?9,
                gps_override_alt = ?10,
                effective_rating = ?11,
                has_gps = ?12,
                group_id = ?13,
                group_cover = ?14
             WHERE path = ?1",
            params![
                &path_bytes,
                sidecar_stat.map(|s| s.size),
                sidecar_stat.map(|s| s.mtime_ns),
                summary.rating_override.map(i64::from),
                cull_flag_to_db(summary.cull_flag),
                i64::from(summary.has_edits),
                ov_kind,
                ov_lat,
                ov_lon,
                ov_alt,
                effective_rating.map(i64::from),
                i64::from(has_gps),
                summary.group_id.map(|id| id.to_string()),
                i64::from(summary.group_cover),
            ],
        )?;
        Ok(updated > 0)
    }

    pub fn remove_paths(&mut self, paths: &[PathBuf]) -> Result<usize, IndexError> {
        if paths.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut removed = 0usize;
        {
            let mut stmt = tx.prepare("DELETE FROM images WHERE path = ?1")?;
            for path in paths {
                removed += stmt.execute(params![path_to_bytes(path)])?;
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    pub fn load_thumbnail(
        &mut self,
        path: &Path,
        now_secs: i64,
    ) -> Result<Option<ThumbImage>, IndexError> {
        let path_bytes = path_to_bytes(path);
        let jpeg: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT jpeg FROM thumbnails WHERE path = ?1",
                params![&path_bytes],
                |row| row.get(0),
            )
            .optional()?;
        let Some(jpeg) = jpeg else {
            return Ok(None);
        };
        let _ = self.conn.execute(
            "UPDATE thumbnails SET last_accessed = ?2 WHERE path = ?1",
            params![&path_bytes, now_secs],
        );
        Ok(decode_thumb_jpeg(&jpeg))
    }

    pub fn store_thumbnail(
        &mut self,
        path: &Path,
        thumb: &EncodedThumb,
        now_secs: i64,
    ) -> Result<(), IndexError> {
        let path_bytes = path_to_bytes(path);
        let exists: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM images WHERE path = ?1",
                params![&path_bytes],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !exists {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO thumbnails (path, width, height, jpeg, byte_len, last_accessed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(path) DO UPDATE SET
                width = excluded.width,
                height = excluded.height,
                jpeg = excluded.jpeg,
                byte_len = excluded.byte_len,
                last_accessed = excluded.last_accessed",
            params![
                &path_bytes,
                i64::from(thumb.width),
                i64::from(thumb.height),
                &thumb.jpeg,
                thumb.jpeg.len() as i64,
                now_secs,
            ],
        )?;
        self.evict_thumbnails_if_needed()?;
        Ok(())
    }

    pub fn evict_thumbnails_if_needed(&mut self) -> Result<usize, IndexError> {
        let total: i64 = self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(byte_len), 0) FROM thumbnails",
                [],
                |row| row.get(0),
            )?;
        let total_u64 = total.max(0) as u64;
        if total_u64 <= self.thumb_cap_bytes {
            return Ok(0);
        }
        let target = self
            .thumb_cap_bytes
            .saturating_mul(THUMB_EVICT_WATERMARK_NUM)
            / THUMB_EVICT_WATERMARK_DEN;
        let to_reclaim = total_u64.saturating_sub(target);

        let victims: Vec<Vec<u8>> = {
            let mut stmt = self
                .conn
                .prepare("SELECT path, byte_len FROM thumbnails ORDER BY last_accessed ASC")?;
            let mut rows = stmt.query([])?;
            let mut collected = Vec::new();
            let mut reclaimed = 0u64;
            while let Some(row) = rows.next()? {
                let path: Vec<u8> = row.get(0)?;
                let len = row.get::<_, i64>(1)?.max(0) as u64;
                collected.push(path);
                reclaimed = reclaimed.saturating_add(len);
                if reclaimed >= to_reclaim {
                    break;
                }
            }
            collected
        };
        if victims.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        {
            let mut del = tx.prepare("DELETE FROM thumbnails WHERE path = ?1")?;
            for v in &victims {
                del.execute(params![v])?;
            }
        }
        tx.commit()?;
        Ok(victims.len())
    }

    pub fn total_indexed_count(&self) -> Result<usize, IndexError> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM images", [], |row| row.get(0))?;
        Ok(count.max(0) as usize)
    }

    pub fn stats(&self) -> Result<IndexStats, IndexError> {
        let indexed_photos = self.total_indexed_count()?;
        let (cached_thumbnails, thumb_bytes): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(byte_len), 0) FROM thumbnails",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let db_bytes = self
            .db_path
            .as_deref()
            .and_then(|p| fs::metadata(p).ok().map(|m| m.len()))
            .unwrap_or(0);
        Ok(IndexStats {
            indexed_photos,
            cached_thumbnails: cached_thumbnails.max(0) as usize,
            thumb_bytes: thumb_bytes.max(0) as u64,
            thumb_cap_bytes: self.thumb_cap_bytes,
            db_bytes,
            db_path: self.db_path.clone(),
            in_memory_fallback: self.in_memory_fallback,
        })
    }

    pub fn clear_all(&mut self) -> Result<(), IndexError> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM thumbnails", [])?;
        tx.execute("DELETE FROM images", [])?;
        tx.execute("UPDATE roots SET last_scanned_at = NULL", [])?;
        tx.commit()?;
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        Ok(())
    }

    /// Evaluates `scope` + `filter` + `sort` against SQLite, also returning
    /// unfiltered source-level `ReadinessCounts` and camera/lens filter choices.
    pub fn query_scope(
        &self,
        scope: &IndexScope,
        filter: &LibraryFilter,
        sort: LibrarySort,
        sort_asc: bool,
        now_secs: i64,
    ) -> Result<IndexQueryResult, IndexError> {
        let total_indexed_count = self.total_indexed_count()?;

        // Build scope WHERE clause + bound parameters.
        let mut scope_clauses = Vec::new();
        let mut scope_params: Vec<SqlValue> = Vec::new();
        match scope {
            IndexScope::AllPhotos => {}
            IndexScope::Folder {
                path,
                include_subfolders,
            } => {
                if *include_subfolders {
                    let (lo, hi) = folder_prefix_range(path);
                    scope_clauses.push(
                        "(i.parent_dir = ? OR (i.path >= ? AND i.path < ?))".to_string(),
                    );
                    scope_params.push(SqlValue::Blob(path_to_bytes(path)));
                    scope_params.push(SqlValue::Blob(lo));
                    scope_params.push(SqlValue::Blob(hi));
                } else {
                    scope_clauses.push("i.parent_dir = ?".to_string());
                    scope_params.push(SqlValue::Blob(path_to_bytes(path)));
                }
            }
            IndexScope::ExplicitFiles(paths) => {
                if paths.is_empty() {
                    return Ok(IndexQueryResult {
                        total_indexed_count,
                        ..IndexQueryResult::default()
                    });
                }
                // SQLite supports up to 32766 bind variables; chunk if needed,
                // or use temp table for very large lists.
                if paths.len() <= 900 {
                    let placeholders = vec!["?"; paths.len()].join(", ");
                    scope_clauses.push(format!("i.path IN ({placeholders})"));
                    for p in paths {
                        scope_params.push(SqlValue::Blob(path_to_bytes(p)));
                    }
                } else {
                    return self.query_large_explicit_files(
                        paths,
                        filter,
                        sort,
                        sort_asc,
                        now_secs,
                        total_indexed_count,
                    );
                }
            }
        }

        let scope_where = if scope_clauses.is_empty() {
            "1 = 1".to_string()
        } else {
            scope_clauses.join(" AND ")
        };

        // 1. Source-level ReadinessCounts (unfiltered over scope, ADR-0002).
        let readiness_sql = format!(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN i.cull_flag = 'none' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN i.cull_flag = 'green' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN i.cull_flag = 'yellow' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN i.cull_flag = 'red' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN i.has_edits != 0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN i.has_gps != 0 THEN 1 ELSE 0 END), 0)
             FROM images i
             WHERE {scope_where}"
        );
        let readiness = self.conn.query_row(
            &readiness_sql,
            params_from_iter(scope_params.iter()),
            |row| {
                let total = row.get::<_, i64>(0)?.max(0) as usize;
                Ok(IndexReadinessCounts {
                    total_images: total,
                    scanned: total,
                    unflagged: row.get::<_, i64>(1)?.max(0) as usize,
                    green: row.get::<_, i64>(2)?.max(0) as usize,
                    yellow: row.get::<_, i64>(3)?.max(0) as usize,
                    red: row.get::<_, i64>(4)?.max(0) as usize,
                    edited: row.get::<_, i64>(5)?.max(0) as usize,
                    with_gps: row.get::<_, i64>(6)?.max(0) as usize,
                })
            },
        )?;

        // 2. Distinct camera & lens choices across the unfiltered scope.
        let mut camera_choices = BTreeSet::new();
        {
            let cam_sql = format!(
                "SELECT DISTINCT i.make, i.model FROM images i WHERE {scope_where}"
            );
            let mut stmt = self.conn.prepare(&cam_sql)?;
            let mut rows = stmt.query(params_from_iter(scope_params.iter()))?;
            while let Some(row) = rows.next()? {
                let make: String = row.get(0)?;
                let model: String = row.get(1)?;
                if let Some(label) = format_camera_choice(&make, &model) {
                    camera_choices.insert(label);
                }
            }
        }
        let mut lens_choices = BTreeSet::new();
        {
            let lens_sql = format!(
                "SELECT DISTINCT i.lens_make, i.lens_name, i.lens_spec FROM images i WHERE {scope_where}"
            );
            let mut stmt = self.conn.prepare(&lens_sql)?;
            let mut rows = stmt.query(params_from_iter(scope_params.iter()))?;
            while let Some(row) = rows.next()? {
                let lmake: String = row.get(0)?;
                let lname: String = row.get(1)?;
                let lspec: Option<String> = row.get(2)?;
                if let Some(label) = format_lens_choice(&lmake, &lname, lspec.as_deref()) {
                    lens_choices.insert(label);
                }
            }
        }

        // 3. Filtered + sorted rows.
        let mut where_clauses = scope_clauses;
        let mut query_params = scope_params;
        append_filter_clauses(filter, now_secs, &mut where_clauses, &mut query_params);

        let full_where = if where_clauses.is_empty() {
            "1 = 1".to_string()
        } else {
            where_clauses.join(" AND ")
        };
        let order_sql = build_order_by(sort, sort_asc);
        let select_sql = format!(
            "SELECT
                i.path, i.make, i.model, i.lens_make, i.lens_name, i.lens_spec,
                i.captured_at, i.sort_timestamp, i.capture_tz_offset_secs,
                i.embedded_rating, i.embedded_lat, i.embedded_lon, i.embedded_alt,
                i.rating_override, i.cull_flag, i.has_edits,
                i.gps_override_kind, i.gps_override_lat, i.gps_override_lon, i.gps_override_alt,
                i.has_gps, i.group_id, i.group_cover,
                COALESCE(r.is_online, 1)
             FROM images i
             LEFT JOIN roots r ON r.path = i.root_path
             WHERE {full_where}
             ORDER BY {order_sql}"
        );

        let mut stmt = self.conn.prepare(&select_sql)?;
        let mut db_rows = stmt.query(params_from_iter(query_params.iter()))?;
        let mut rows = Vec::new();
        let mut offline_paths = HashSet::new();

        while let Some(row) = db_rows.next()? {
            let item = decode_indexed_row(row)?;
            // Camera and lens choices are formatted identically to `ui::library.rs`
            // (combining make + model / lens_make + lens_name + lens_spec), so
            // apply exact label match when set.
            if let Some(target_cam) = filter.camera.as_deref() {
                if format_camera_choice(&item.metadata.make, &item.metadata.model).as_deref()
                    != Some(target_cam)
                {
                    continue;
                }
            }
            if let Some(target_lens) = filter.lens.as_deref() {
                if format_lens_choice(
                    &item.metadata.lens_make,
                    &item.metadata.lens_name,
                    item.metadata.lens_spec.as_deref(),
                )
                .as_deref()
                    != Some(target_lens)
                {
                    continue;
                }
            }
            if item.is_offline {
                offline_paths.insert(item.path.clone());
            }
            rows.push(item);
        }

        Ok(IndexQueryResult {
            rows,
            offline_paths,
            readiness,
            camera_choices,
            lens_choices,
            total_indexed_count,
        })
    }

    fn query_large_explicit_files(
        &self,
        paths: &[PathBuf],
        filter: &LibraryFilter,
        sort: LibrarySort,
        sort_asc: bool,
        now_secs: i64,
        total_indexed_count: usize,
    ) -> Result<IndexQueryResult, IndexError> {
        // Fallback for >900 explicit files: chunk lookups and aggregate in Rust.
        let mut all_rows = Vec::new();
        let mut readiness = IndexReadinessCounts::default();
        let mut camera_choices = BTreeSet::new();
        let mut lens_choices = BTreeSet::new();
        let mut offline_paths = HashSet::new();
        for chunk in paths.chunks(900) {
            let partial = self.query_scope(
                &IndexScope::ExplicitFiles(chunk.to_vec()),
                filter,
                sort,
                sort_asc,
                now_secs,
            )?;
            readiness.total_images += partial.readiness.total_images;
            readiness.scanned += partial.readiness.scanned;
            readiness.unflagged += partial.readiness.unflagged;
            readiness.green += partial.readiness.green;
            readiness.yellow += partial.readiness.yellow;
            readiness.red += partial.readiness.red;
            readiness.edited += partial.readiness.edited;
            readiness.with_gps += partial.readiness.with_gps;
            camera_choices.extend(partial.camera_choices);
            lens_choices.extend(partial.lens_choices);
            offline_paths.extend(partial.offline_paths);
            all_rows.extend(partial.rows);
        }
        sort_rows_in_memory(&mut all_rows, sort, sort_asc);
        Ok(IndexQueryResult {
            rows: all_rows,
            offline_paths,
            readiness,
            camera_choices,
            lens_choices,
            total_indexed_count,
        })
    }
}

fn configure_connection(conn: &Connection, enable_wal: bool) -> Result<(), IndexError> {
    conn.busy_timeout(Duration::from_secs(2))?;
    if enable_wal {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )?;
    } else {
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    }
    Ok(())
}

fn create_schema(conn: &Connection) -> Result<(), IndexError> {
    conn.execute_batch(SCHEMA_SQL)?;
    conn.execute_batch(&format!("PRAGMA user_version = {INDEX_SCHEMA_VERSION};"))?;
    Ok(())
}

fn is_recoverable_cache_error(error: &IndexError) -> bool {
    match error {
        IndexError::Invalid(_) => true,
        IndexError::Sql(rusqlite::Error::SqliteFailure(err, _)) => matches!(
            err.code,
            ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase | ErrorCode::SchemaChanged
        ),
        IndexError::Sql(rusqlite::Error::QueryReturnedNoRows) => false,
        IndexError::Sql(_) => true,
        IndexError::Io(_) => false,
    }
}

fn remove_sqlite_files(path: &Path) {
    let _ = fs::remove_file(path);
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    let _ = fs::remove_file(PathBuf::from(wal));
    let mut shm = path.as_os_str().to_os_string();
    shm.push("-shm");
    let _ = fs::remove_file(PathBuf::from(shm));
}

fn folder_prefix_range(folder: &Path) -> (Vec<u8>, Vec<u8>) {
    let sep = std::path::MAIN_SEPARATOR as u8;
    let mut lo = path_to_bytes(folder);
    while lo.len() > 1 && lo.last() == Some(&sep) {
        lo.pop();
    }
    if lo.last() != Some(&sep) {
        lo.push(sep);
    }
    let mut hi = lo.clone();
    if let Some(last) = hi.last_mut() {
        *last = last.saturating_add(1);
    }
    (lo, hi)
}

fn compute_effective_rating(
    rating_override: Option<u8>,
    embedded_rating: Option<u8>,
) -> Option<u8> {
    rating_override.or(embedded_rating)
}

fn cull_flag_to_db(flag: CullFlag) -> &'static str {
    match flag {
        CullFlag::None => "none",
        CullFlag::Green => "green",
        CullFlag::Yellow => "yellow",
        CullFlag::Red => "red",
    }
}

fn cull_flag_from_db(raw: &str) -> CullFlag {
    match raw {
        "green" => CullFlag::Green,
        "yellow" => CullFlag::Yellow,
        "red" => CullFlag::Red,
        _ => CullFlag::None,
    }
}

fn append_filter_clauses(
    filter: &LibraryFilter,
    now_secs: i64,
    clauses: &mut Vec<String>,
    params: &mut Vec<SqlValue>,
) {
    if let Some(query) = filter.normalized_filename_query() {
        let escaped = escape_like_pattern(&query);
        clauses.push("i.filename_lower LIKE ? ESCAPE '\\'".to_string());
        params.push(SqlValue::Text(format!("%{escaped}%")));
    }
    match filter.file_type {
        FileTypeFilter::Any => {}
        FileTypeFilter::RawOnly => clauses.push("i.is_raw = 1".to_string()),
        FileTypeFilter::NonRawOnly => clauses.push("i.is_raw = 0".to_string()),
    }
    match filter.cull_flag {
        CullFlagFilter::Any => {}
        CullFlagFilter::Unflagged => clauses.push("i.cull_flag = 'none'".to_string()),
        CullFlagFilter::Green => clauses.push("i.cull_flag = 'green'".to_string()),
        CullFlagFilter::Yellow => clauses.push("i.cull_flag = 'yellow'".to_string()),
        CullFlagFilter::Red => clauses.push("i.cull_flag = 'red'".to_string()),
        CullFlagFilter::GreenOrYellow => {
            clauses.push("i.cull_flag IN ('green', 'yellow')".to_string())
        }
    }
    match filter.edited {
        EditedFilter::Any => {}
        EditedFilter::Edited => clauses.push("i.has_edits != 0".to_string()),
        EditedFilter::Unedited => clauses.push("i.has_edits = 0".to_string()),
    }
    match filter.gps {
        GpsFilter::Any => {}
        GpsFilter::Tagged => clauses.push("i.has_gps != 0".to_string()),
        GpsFilter::Untagged => clauses.push("i.has_gps = 0".to_string()),
    }
    if let Some(min_rating) = filter.minimum_rating {
        clauses.push("i.effective_rating IS NOT NULL AND i.effective_rating >= ?".to_string());
        params.push(SqlValue::Integer(i64::from(min_rating)));
    }
    let (min_ts, max_ts) = filter.date_range.resolve_bounds(now_secs);
    if let Some(min) = min_ts {
        clauses.push("i.sort_timestamp IS NOT NULL AND i.sort_timestamp >= ?".to_string());
        params.push(SqlValue::Integer(min));
    }
    if let Some(max) = max_ts {
        clauses.push("i.sort_timestamp IS NOT NULL AND i.sort_timestamp <= ?".to_string());
        params.push(SqlValue::Integer(max));
    }
}

fn escape_like_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn build_order_by(sort: LibrarySort, sort_asc: bool) -> &'static str {
    match (sort, sort_asc) {
        (LibrarySort::CaptureDate, true) => {
            "i.sort_timestamp IS NULL ASC, i.sort_timestamp ASC, i.path ASC"
        }
        (LibrarySort::CaptureDate, false) => {
            "i.sort_timestamp IS NULL ASC, i.sort_timestamp DESC, i.path ASC"
        }
        (LibrarySort::Rating, true) => {
            "i.effective_rating IS NULL ASC, i.effective_rating ASC, i.path ASC"
        }
        (LibrarySort::Rating, false) => {
            "i.effective_rating IS NULL ASC, i.effective_rating DESC, i.path ASC"
        }
        (LibrarySort::Filename, true) => "i.filename_lower ASC, i.path ASC",
        (LibrarySort::Filename, false) => "i.filename_lower DESC, i.path DESC",
        (LibrarySort::CullFlag, true) => {
            "CASE i.cull_flag WHEN 'green' THEN 3 WHEN 'yellow' THEN 2 WHEN 'none' THEN 1 WHEN 'red' THEN 0 ELSE 1 END ASC, i.path ASC"
        }
        (LibrarySort::CullFlag, false) => {
            "CASE i.cull_flag WHEN 'green' THEN 3 WHEN 'yellow' THEN 2 WHEN 'none' THEN 1 WHEN 'red' THEN 0 ELSE 1 END DESC, i.path ASC"
        }
    }
}

fn encode_gps_override(
    ov: Option<&GpsOverride>,
) -> (&'static str, Option<f64>, Option<f64>, Option<f64>) {
    match ov {
        None => ("none", None, None, None),
        Some(GpsOverride::Cleared) => ("cleared", None, None, None),
        Some(GpsOverride::Set {
            latitude,
            longitude,
            altitude,
        }) => ("set", Some(*latitude), Some(*longitude), *altitude),
    }
}

fn decode_gps_override(
    kind: &str,
    lat: Option<f64>,
    lon: Option<f64>,
    alt: Option<f64>,
) -> Option<GpsOverride> {
    match kind {
        "cleared" => Some(GpsOverride::Cleared),
        "set" => match (lat, lon) {
            (Some(latitude), Some(longitude)) => Some(GpsOverride::Set {
                latitude,
                longitude,
                altitude: alt,
            }),
            _ => None,
        },
        _ => None,
    }
}

fn decode_indexed_row(row: &rusqlite::Row<'_>) -> Result<IndexedImageRow, rusqlite::Error> {
    let path = path_from_bytes(row.get::<_, Vec<u8>>(0)?);
    let make: String = row.get(1)?;
    let model: String = row.get(2)?;
    let lens_make: String = row.get(3)?;
    let lens_name: String = row.get(4)?;
    let lens_spec: Option<String> = row.get(5)?;
    let captured_at: Option<String> = row.get(6)?;
    let sort_timestamp: Option<i64> = row.get(7)?;
    let capture_tz_offset_secs: Option<i64> = row.get(8)?;
    let embedded_rating = row
        .get::<_, Option<i64>>(9)?
        .and_then(|v| u8::try_from(v).ok());
    let emb_lat: Option<f64> = row.get(10)?;
    let emb_lon: Option<f64> = row.get(11)?;
    let emb_alt: Option<f64> = row.get(12)?;
    let embedded_gps = match (emb_lat, emb_lon) {
        (Some(latitude), Some(longitude)) => Some(GpsCoordinates {
            latitude,
            longitude,
            altitude: emb_alt,
        }),
        _ => None,
    };
    let rating_override = row
        .get::<_, Option<i64>>(13)?
        .and_then(|v| u8::try_from(v).ok());
    let cull_raw: String = row.get(14)?;
    let has_edits = row.get::<_, i64>(15)? != 0;
    let ov_kind: String = row.get(16)?;
    let ov_lat: Option<f64> = row.get(17)?;
    let ov_lon: Option<f64> = row.get(18)?;
    let ov_alt: Option<f64> = row.get(19)?;
    let gps_override = decode_gps_override(&ov_kind, ov_lat, ov_lon, ov_alt);
    let has_gps = row.get::<_, i64>(20)? != 0;
    let group_id = row
        .get::<_, Option<String>>(21)?
        .and_then(|s| Uuid::parse_str(&s).ok());
    let group_cover = row.get::<_, i64>(22)? != 0;
    let is_online = row.get::<_, i64>(23)? != 0;

    let metadata = ImageMetadata {
        make,
        model,
        lens_make,
        lens_name,
        lens_spec,
        captured_at,
        sort_timestamp,
        capture_tz_offset_secs,
        rating: embedded_rating,
        gps: embedded_gps,
        has_gps: embedded_gps.is_some(),
    };
    Ok(IndexedImageRow {
        path,
        metadata,
        rating_override,
        cull_flag: cull_flag_from_db(&cull_raw),
        has_edits,
        gps_override,
        group_id,
        group_cover,
        has_gps,
        is_offline: !is_online,
    })
}

/// Formats a camera filter choice identically to `ui/library.rs::joined_metadata`.
pub fn format_camera_choice(make: &str, model: &str) -> Option<String> {
    let joined = format!("{make} {model}").trim().to_string();
    (!joined.is_empty()).then_some(joined)
}

/// Formats a lens filter choice identically to `ui/library.rs::joined_metadata`.
pub fn format_lens_choice(
    lens_make: &str,
    lens_name: &str,
    _lens_spec: Option<&str>,
) -> Option<String> {
    let joined = format!("{lens_make} {lens_name}").trim().to_string();
    (!joined.is_empty()).then_some(joined)
}

fn sort_rows_in_memory(rows: &mut [IndexedImageRow], sort: LibrarySort, sort_asc: bool) {
    use std::cmp::Ordering;
    fn cmp_opt<T: Ord>(l: Option<T>, r: Option<T>, asc: bool) -> Ordering {
        match (l, r) {
            (Some(a), Some(b)) => {
                if asc {
                    a.cmp(&b)
                } else {
                    b.cmp(&a)
                }
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    }
    fn cull_rank(flag: CullFlag) -> u8 {
        match flag {
            CullFlag::Green => 3,
            CullFlag::Yellow => 2,
            CullFlag::None => 1,
            CullFlag::Red => 0,
        }
    }
    rows.sort_by(|a, b| match sort {
        LibrarySort::CaptureDate => {
            cmp_opt(a.metadata.sort_timestamp, b.metadata.sort_timestamp, sort_asc)
                .then_with(|| a.path.cmp(&b.path))
        }
        LibrarySort::Rating => cmp_opt(
            compute_effective_rating(a.rating_override, a.metadata.rating),
            compute_effective_rating(b.rating_override, b.metadata.rating),
            sort_asc,
        )
        .then_with(|| a.path.cmp(&b.path)),
        LibrarySort::Filename => {
            let la = a
                .path
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let lb = b
                .path
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if sort_asc {
                la.cmp(&lb).then_with(|| a.path.cmp(&b.path))
            } else {
                lb.cmp(&la).then_with(|| b.path.cmp(&a.path))
            }
        }
        LibrarySort::CullFlag => {
            let ra = cull_rank(a.cull_flag);
            let rb = cull_rank(b.cull_flag);
            let primary = if sort_asc { ra.cmp(&rb) } else { rb.cmp(&ra) };
            primary.then_with(|| a.path.cmp(&b.path))
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::library_query::{DateRangeFilter, ymd_to_unix_secs};

    #[allow(clippy::too_many_arguments)]
    fn sample_write(
        path: &str,
        root: &str,
        is_raw: bool,
        model: &str,
        lens: &str,
        ts: Option<i64>,
        cull: CullFlag,
        rating: Option<u8>,
        has_edits: bool,
        gps: Option<GpsCoordinates>,
    ) -> IndexedImageWrite {
        IndexedImageWrite {
            path: PathBuf::from(path),
            root_path: PathBuf::from(root),
            file_stat: FileStat {
                size: 1024,
                mtime_ns: 100,
            },
            sidecar_stat: None,
            is_raw,
            metadata: ImageMetadata {
                make: "Nikon".to_string(),
                model: model.to_string(),
                lens_make: String::new(),
                lens_name: lens.to_string(),
                lens_spec: None,
                captured_at: None,
                sort_timestamp: ts,
                capture_tz_offset_secs: None,
                rating,
                gps,
                has_gps: gps.is_some(),
            },
            sidecar: SidecarIndexSummary {
                rating_override: None,
                cull_flag: cull,
                has_edits,
                gps_override: None,
                group_id: None,
                group_cover: false,
            },
            indexed_at: 1_700_000_000,
        }
    }

    #[test]
    fn corrupt_db_recovers_cleanly_by_rebuilding() {
        let dir = env::temp_dir().join(format!(
            "lowlab-index-corrupt-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("index.sqlite3");
        fs::write(&db_path, b"this is definitely not a sqlite database").unwrap();

        let index = LibraryIndex::open_at(&db_path).expect("corrupt cache must auto-rebuild");
        assert_eq!(index.total_indexed_count().unwrap(), 0);
        drop(index);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_scope_respects_prefix_boundaries_filters_sorting_and_readiness() {
        let mut idx = LibraryIndex::open_in_memory().unwrap();
        let root = PathBuf::from("/photos");
        idx.sync_roots(std::slice::from_ref(&root)).unwrap();

        let t1 = ymd_to_unix_secs(2026, 3, 10).unwrap();
        let t2 = ymd_to_unix_secs(2026, 6, 20).unwrap();
        let t3 = ymd_to_unix_secs(2026, 12, 18).unwrap();

        idx.upsert_batch(&[
            (
                sample_write(
                    "/photos/trip/a.nef",
                    "/photos",
                    true,
                    "Z 8",
                    "35mm f/1.8",
                    Some(t1),
                    CullFlag::Green,
                    Some(5),
                    true,
                    Some(GpsCoordinates {
                        latitude: 48.2,
                        longitude: 16.3,
                        altitude: None,
                    }),
                ),
                None,
            ),
            (
                sample_write(
                    "/photos/trip/sub/b.jpg",
                    "/photos",
                    false,
                    "Z 8",
                    "85mm f/1.8",
                    Some(t2),
                    CullFlag::None,
                    Some(3),
                    false,
                    None,
                ),
                None,
            ),
            (
                // Sibling folder whose name shares prefix `/photos/trip`!
                sample_write(
                    "/photos/trip2/c.nef",
                    "/photos",
                    true,
                    "Z f",
                    "35mm f/1.8",
                    Some(t3),
                    CullFlag::Red,
                    Some(1),
                    false,
                    None,
                ),
                None,
            ),
        ])
        .unwrap();

        let now = ymd_to_unix_secs(2026, 12, 21).unwrap();

        // Recursive folder `/photos/trip` must include `a.nef` and `sub/b.jpg`,
        // and MUST NOT leak `/photos/trip2/c.nef`.
        let res = idx
            .query_scope(
                &IndexScope::Folder {
                    path: PathBuf::from("/photos/trip"),
                    include_subfolders: true,
                },
                &LibraryFilter::default(),
                LibrarySort::CaptureDate,
                false,
                now,
            )
            .unwrap();
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0].path, PathBuf::from("/photos/trip/sub/b.jpg"));
        assert_eq!(res.rows[1].path, PathBuf::from("/photos/trip/a.nef"));
        assert_eq!(res.readiness.total_images, 2);
        assert_eq!(res.readiness.green, 1);
        assert_eq!(res.readiness.unflagged, 1);
        assert_eq!(res.readiness.edited, 1);
        assert_eq!(res.readiness.with_gps, 1);

        // Non-recursive folder `/photos/trip` only matches direct child `a.nef`.
        let direct = idx
            .query_scope(
                &IndexScope::Folder {
                    path: PathBuf::from("/photos/trip"),
                    include_subfolders: false,
                },
                &LibraryFilter::default(),
                LibrarySort::Filename,
                true,
                now,
            )
            .unwrap();
        assert_eq!(direct.rows.len(), 1);
        assert_eq!(direct.rows[0].path, PathBuf::from("/photos/trip/a.nef"));

        // AllPhotos + multi-facet filter (RAW + Green + rating >= 4 + filename + date)
        let filtered = idx
            .query_scope(
                &IndexScope::AllPhotos,
                &LibraryFilter {
                    filename_query: "A.NEF".to_string(),
                    file_type: FileTypeFilter::RawOnly,
                    cull_flag: CullFlagFilter::Green,
                    edited: EditedFilter::Edited,
                    gps: GpsFilter::Tagged,
                    camera: Some("Nikon Z 8".to_string()),
                    lens: Some("35mm f/1.8".to_string()),
                    minimum_rating: Some(4),
                    date_range: DateRangeFilter::Custom {
                        from: Some("2026-01-01".to_string()),
                        to: Some("2026-05-01".to_string()),
                    },
                },
                LibrarySort::Rating,
                false,
                now,
            )
            .unwrap();
        assert_eq!(filtered.rows.len(), 1);
        assert_eq!(filtered.rows[0].path, PathBuf::from("/photos/trip/a.nef"));
        // Readiness counts stay unfiltered over the full AllPhotos scope!
        assert_eq!(filtered.readiness.total_images, 3);
        assert_eq!(filtered.total_indexed_count, 3);
    }

    #[test]
    fn sidecar_write_through_updates_effective_rating_and_gps() {
        let mut idx = LibraryIndex::open_in_memory().unwrap();
        idx.sync_roots(&[PathBuf::from("/photos")]).unwrap();
        let p = PathBuf::from("/photos/a.nef");
        idx.upsert_batch(&[(
            sample_write(
                "/photos/a.nef",
                "/photos",
                true,
                "Z 8",
                "35mm",
                Some(100),
                CullFlag::None,
                Some(2),
                false,
                None,
            ),
            None,
        )])
        .unwrap();

        let updated = idx
            .update_sidecar_summary(
                &p,
                Some(FileStat {
                    size: 55,
                    mtime_ns: 200,
                }),
                &SidecarIndexSummary {
                    rating_override: Some(5),
                    cull_flag: CullFlag::Green,
                    has_edits: true,
                    gps_override: Some(GpsOverride::Set {
                        latitude: 48.0,
                        longitude: 16.0,
                        altitude: None,
                    }),
                    group_id: None,
                    group_cover: false,
                },
            )
            .unwrap();
        assert!(updated);

        let res = idx
            .query_scope(
                &IndexScope::AllPhotos,
                &LibraryFilter {
                    cull_flag: CullFlagFilter::Green,
                    edited: EditedFilter::Edited,
                    gps: GpsFilter::Tagged,
                    minimum_rating: Some(5),
                    ..LibraryFilter::default()
                },
                LibrarySort::CaptureDate,
                false,
                1000,
            )
            .unwrap();
        assert_eq!(res.rows.len(), 1);
        assert!(res.rows[0].has_gps);
        assert_eq!(res.rows[0].rating_override, Some(5));
    }

    #[test]
    fn thumbnails_encode_decode_and_evict_lru_under_cap() {
        let mut idx = LibraryIndex::open_in_memory().unwrap();
        idx.sync_roots(&[PathBuf::from("/photos")]).unwrap();

        let img = ThumbImage {
            rgb8: vec![120u8; 16 * 16 * 3],
            size: [16, 16],
        };
        let encoded = encode_thumb_jpeg(&img).expect("jpeg encode");
        assert!(encoded.jpeg.len() > 200);
        // Cap allows 2 thumbnails, so inserting 4 forces LRU eviction of oldest.
        let cap = (encoded.jpeg.len() as u64) * 2 + 16;
        idx.set_thumb_cap_bytes(cap);

        for i in 0..4 {
            let path = format!("/photos/p{i}.jpg");
            let mut w = sample_write(
                &path,
                "/photos",
                false,
                "Z 8",
                "35mm",
                Some(i),
                CullFlag::None,
                None,
                false,
                None,
            );
            w.indexed_at = 1000 + i;
            idx.upsert_batch(&[(w, Some(encoded.clone()))]).unwrap();
        }
        let stats = idx.stats().unwrap();
        assert!(stats.thumb_bytes <= cap, "LRU eviction must enforce cap");
        assert!(stats.cached_thumbnails < 4);
        assert!(stats.cached_thumbnails >= 1);
        // Oldest thumbnail was evicted, newest thumbnail remains cached.
        assert!(idx
            .load_thumbnail(Path::new("/photos/p0.jpg"), 2000)
            .unwrap()
            .is_none());
        let loaded = idx
            .load_thumbnail(Path::new("/photos/p3.jpg"), 2000)
            .unwrap()
            .expect("newest thumbnail remains cached");
        assert_eq!(loaded.size, [16, 16]);
    }

    #[test]
    fn offline_roots_preserve_rows_and_flag_offline_paths_until_removed() {
        let mut idx = LibraryIndex::open_in_memory().unwrap();
        let usb = PathBuf::from("/media/usb");
        idx.sync_roots(std::slice::from_ref(&usb)).unwrap();
        idx.upsert_batch(&[(
            sample_write(
                "/media/usb/shot.nef",
                "/media/usb",
                true,
                "Z 8",
                "35mm",
                Some(500),
                CullFlag::Green,
                Some(4),
                false,
                None,
            ),
            None,
        )])
        .unwrap();

        idx.set_root_online(&usb, false, Some(1000)).unwrap();
        assert!(idx.offline_roots().unwrap().contains(&usb));

        let res = idx
            .query_scope(
                &IndexScope::AllPhotos,
                &LibraryFilter::default(),
                LibrarySort::CaptureDate,
                false,
                2000,
            )
            .unwrap();
        assert_eq!(res.rows.len(), 1);
        assert!(res.rows[0].is_offline);
        assert!(res.offline_paths.contains(Path::new("/media/usb/shot.nef")));

        // Removing the root explicitly purges its rows.
        idx.sync_roots(&[]).unwrap();
        assert_eq!(idx.total_indexed_count().unwrap(), 0);
    }
}
