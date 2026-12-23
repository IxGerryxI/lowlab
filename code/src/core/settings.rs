//! Global preferences persisted in a small SQLite database.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::core::collections::{self, CollectionRecord, SmartCollectionRecord};
use crate::core::export::{
    ExportCollisionPolicy, DEFAULT_JPEG_QUALITY, MAX_EXPORT_DPI, MAX_JPEG_QUALITY,
    MAX_MAX_LONG_EDGE, MIN_EXPORT_DPI, MIN_JPEG_QUALITY, MIN_MAX_LONG_EDGE,
};
use crate::core::import::ImportMode;
use crate::core::import_history::{current_unix_secs, ImportHistoryEntry, RECENT_WINDOW_SECS};
use crate::core::library_query::SmartCollectionQuery;
use crate::core::sidecar::{ColorProfile, WbRange};

const DATABASE_SCHEMA_VERSION: i64 = 9;
const SAVE_DEBOUNCE: Duration = Duration::from_millis(250);
const CAMERA_DEFAULTS_SCHEMA_SQL: &str = "CREATE TABLE IF NOT EXISTS camera_defaults (
        make TEXT NOT NULL,
        model TEXT NOT NULL,
        color_profile TEXT NOT NULL,
        wb_range TEXT NOT NULL,
        PRIMARY KEY (make, model)
    );";
const IMPORT_HISTORY_SCHEMA_SQL: &str = "CREATE TABLE IF NOT EXISTS import_history (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        batch_id TEXT NOT NULL,
        path BLOB NOT NULL,
        imported_at INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_import_history_imported_at
        ON import_history (imported_at DESC);";
const COLLECTIONS_SCHEMA_SQL: &str = "CREATE TABLE IF NOT EXISTS collections (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL COLLATE NOCASE UNIQUE,
        created_at INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS collection_items (
        collection_id INTEGER NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
        path BLOB NOT NULL,
        added_at INTEGER NOT NULL,
        PRIMARY KEY (collection_id, path)
    );
    CREATE INDEX IF NOT EXISTS idx_collection_items_path
        ON collection_items (path);";
const SMART_COLLECTIONS_SCHEMA_SQL: &str = "CREATE TABLE IF NOT EXISTS smart_collections (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL COLLATE NOCASE UNIQUE,
        query_toml TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LibrarySort {
    #[default]
    CaptureDate,
    Rating,
    Filename,
    CullFlag,
}

impl LibrarySort {
    fn as_db_value(self) -> &'static str {
        match self {
            Self::CaptureDate => "capture_date",
            Self::Rating => "rating",
            Self::Filename => "filename",
            Self::CullFlag => "cull_flag",
        }
    }

    fn parse(value: &str) -> Result<Self, SettingsError> {
        match value {
            "capture_date" => Ok(Self::CaptureDate),
            "rating" => Ok(Self::Rating),
            "filename" => Ok(Self::Filename),
            "cull_flag" => Ok(Self::CullFlag),
            _ => Err(SettingsError::Invalid(format!(
                "unknown Library sort value {value:?}"
            ))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPreferences {
    pub library_roots: Vec<PathBuf>,
    pub folders_only: bool,
    pub include_subfolders: bool,
    pub separate_by_folder: bool,
    pub show_only_images: bool,
    pub import_mode: ImportMode,
    pub import_include_subfolders: bool,
    pub import_raw_only: bool,
    pub library_sort: LibrarySort,
    pub library_sort_asc: bool,
    /// Optional user directory containing additional Lensfun XML profile files.
    pub lensfun_dir: Option<PathBuf>,
    /// Last directory used in the Export dialog.
    pub export_dir: Option<PathBuf>,
    /// Whether the Export dialog targets each image's original folder.
    pub export_same_as_original: bool,
    /// Last JPEG quality (`1..=100`) used in the Export dialog.
    pub export_quality: u8,
    /// Last optional resize cap (max long edge in pixels) used in Export.
    pub export_max_long_edge: Option<u32>,
    /// Last optional DPI written on Export.
    pub export_dpi: Option<u16>,
    /// Whether Export strips all EXIF metadata.
    pub export_remove_metadata: bool,
    /// Whether Export strips GPS EXIF metadata.
    pub export_remove_gps: bool,
    /// Last filename collision policy used in the Export dialog.
    pub export_collision: ExportCollisionPolicy,
}

impl Default for AppPreferences {
    fn default() -> Self {
        Self {
            library_roots: Vec::new(),
            folders_only: false,
            include_subfolders: true,
            separate_by_folder: true,
            show_only_images: true,
            import_mode: ImportMode::Move,
            import_include_subfolders: false,
            import_raw_only: false,
            library_sort: LibrarySort::CaptureDate,
            library_sort_asc: false,
            lensfun_dir: None,
            export_dir: None,
            export_same_as_original: false,
            export_quality: DEFAULT_JPEG_QUALITY,
            export_max_long_edge: None,
            export_dpi: None,
            export_remove_metadata: false,
            export_remove_gps: false,
            export_collision: ExportCollisionPolicy::default(),
        }
    }
}

/// Per-camera Step 2 default (`ColorProfile` + `WbRange`) keyed by trimmed
/// `(make, model)` EXIF strings, persisted in `settings.sqlite3` (`v9`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraDefaultRecord {
    pub make: String,
    pub model: String,
    pub color_profile: ColorProfile,
    pub wb_range: WbRange,
}

impl CameraDefaultRecord {
    pub fn display_name(&self) -> String {
        let make = self.make.trim();
        let model = self.model.trim();
        if make.is_empty()
            || model
                .to_ascii_lowercase()
                .starts_with(&make.to_ascii_lowercase())
        {
            model.to_string()
        } else {
            format!("{make} {model}")
        }
    }
}

/// Looks up a configured per-camera default by trimmed `(make, model)`
/// (case-insensitive). Returns `None` when `model` is empty or unmatched.
pub fn find_camera_default<'a>(
    defaults: &'a [CameraDefaultRecord],
    make: &str,
    model: &str,
) -> Option<&'a CameraDefaultRecord> {
    let make = make.trim();
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    defaults
        .iter()
        .find(|d| d.make.eq_ignore_ascii_case(make) && d.model.eq_ignore_ascii_case(model))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadedSettings {
    pub preferences: AppPreferences,
    pub import_history: Vec<ImportHistoryEntry>,
    pub collections: Vec<CollectionRecord>,
    pub smart_collections: Vec<SmartCollectionRecord>,
    pub camera_defaults: Vec<CameraDefaultRecord>,
}

enum Request {
    Save(AppPreferences),
    RecordImport {
        batch_id: String,
        imported_at: i64,
        paths: Vec<PathBuf>,
    },
    RemoveTrashedPaths(Vec<PathBuf>),
    PruneImportHistory {
        now_secs: i64,
    },
    CreateCollection {
        name: String,
        initial_paths: Vec<PathBuf>,
        created_at: i64,
    },
    RenameCollection {
        id: i64,
        name: String,
    },
    DeleteCollection {
        id: i64,
    },
    AddToCollection {
        id: i64,
        paths: Vec<PathBuf>,
        added_at: i64,
    },
    RemoveFromCollection {
        id: i64,
        paths: Vec<PathBuf>,
    },
    CreateSmartCollection {
        name: String,
        query: SmartCollectionQuery,
        created_at: i64,
    },
    UpdateSmartCollection {
        id: i64,
        query: SmartCollectionQuery,
    },
    RenameSmartCollection {
        id: i64,
        name: String,
    },
    DeleteSmartCollection {
        id: i64,
    },
    SetCameraDefault(CameraDefaultRecord),
    RemoveCameraDefault {
        make: String,
        model: String,
    },
    Shutdown,
}

#[derive(Debug)]
pub enum SettingsUpdate {
    SaveFailed(String),
    CollectionsUpdated {
        collections: Vec<CollectionRecord>,
        created_id: Option<i64>,
    },
    CollectionError(String),
    SmartCollectionsUpdated {
        smart_collections: Vec<SmartCollectionRecord>,
        created_id: Option<i64>,
    },
    SmartCollectionError(String),
    CameraDefaultsUpdated(Vec<CameraDefaultRecord>),
    CameraDefaultError(String),
}

/// A SQLite connection owned by a background thread. UI preference mutations
/// enqueue complete snapshots that coalesce before writing; import-history
/// writes, deletions, and prunes commit immediately in their own transactions.
pub struct SettingsWorker {
    requests: mpsc::Sender<Request>,
    updates: mpsc::Receiver<SettingsUpdate>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SettingsWorker {
    pub fn open() -> Result<(Self, LoadedSettings), SettingsError> {
        Self::open_at_with_time(&database_path()?, current_unix_secs())
    }

    #[cfg(test)]
    fn open_at(path: &Path) -> Result<(Self, LoadedSettings), SettingsError> {
        Self::open_at_with_time(path, current_unix_secs())
    }

    fn open_at_with_time(
        path: &Path,
        now_secs: i64,
    ) -> Result<(Self, LoadedSettings), SettingsError> {
        let parent = path
            .parent()
            .ok_or_else(|| SettingsError::Invalid("database path has no parent".to_string()))?;
        fs::create_dir_all(parent)?;
        let connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(2))?;
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        initialize_schema(&connection)?;
        prune_expired_import_history(&connection, now_secs)?;
        let preferences = load_preferences(&connection)?;
        let import_history = load_import_history(&connection, now_secs)?;
        let collections = load_collections(&connection)?;
        let smart_collections = load_smart_collections(&connection)?;
        let camera_defaults = load_camera_defaults(&connection)?;
        let (requests, request_rx) = mpsc::channel();
        let (update_tx, updates) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("lowlab-settings".to_string())
            .spawn(move || settings_worker(connection, request_rx, update_tx))?;
        Ok((
            Self {
                requests,
                updates,
                thread: Some(thread),
            },
            LoadedSettings {
                preferences,
                import_history,
                collections,
                smart_collections,
                camera_defaults,
            },
        ))
    }

    pub fn save(&self, preferences: AppPreferences) {
        let _ = self.requests.send(Request::Save(preferences));
    }

    pub fn record_import(&self, batch_id: String, imported_at: i64, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let _ = self.requests.send(Request::RecordImport {
            batch_id,
            imported_at,
            paths,
        });
    }

    /// Removes trashed paths from both `import_history` and `collection_items`
    /// in a single transaction, emitting `CollectionsUpdated` when collections
    /// changed.
    pub fn remove_trashed_paths(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let _ = self.requests.send(Request::RemoveTrashedPaths(paths));
    }

    pub fn prune_import_history(&self, now_secs: i64) {
        let _ = self
            .requests
            .send(Request::PruneImportHistory { now_secs });
    }

    pub fn create_collection(&self, name: String, initial_paths: Vec<PathBuf>) {
        let _ = self.requests.send(Request::CreateCollection {
            name,
            initial_paths,
            created_at: current_unix_secs(),
        });
    }

    pub fn rename_collection(&self, id: i64, name: String) {
        let _ = self.requests.send(Request::RenameCollection { id, name });
    }

    pub fn delete_collection(&self, id: i64) {
        let _ = self.requests.send(Request::DeleteCollection { id });
    }

    pub fn add_to_collection(&self, id: i64, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let _ = self.requests.send(Request::AddToCollection {
            id,
            paths,
            added_at: current_unix_secs(),
        });
    }

    pub fn remove_from_collection(&self, id: i64, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let _ = self
            .requests
            .send(Request::RemoveFromCollection { id, paths });
    }

    pub fn create_smart_collection(&self, name: String, query: SmartCollectionQuery) {
        let _ = self.requests.send(Request::CreateSmartCollection {
            name,
            query,
            created_at: current_unix_secs(),
        });
    }

    pub fn update_smart_collection(&self, id: i64, query: SmartCollectionQuery) {
        let _ = self
            .requests
            .send(Request::UpdateSmartCollection { id, query });
    }

    pub fn rename_smart_collection(&self, id: i64, name: String) {
        let _ = self
            .requests
            .send(Request::RenameSmartCollection { id, name });
    }

    pub fn delete_smart_collection(&self, id: i64) {
        let _ = self.requests.send(Request::DeleteSmartCollection { id });
    }

    pub fn set_camera_default(&self, record: CameraDefaultRecord) {
        let _ = self.requests.send(Request::SetCameraDefault(record));
    }

    pub fn remove_camera_default(&self, make: String, model: String) {
        let _ = self
            .requests
            .send(Request::RemoveCameraDefault { make, model });
    }

    pub fn drain_updates(&self) -> Vec<SettingsUpdate> {
        self.updates.try_iter().collect()
    }
}

impl Drop for SettingsWorker {
    fn drop(&mut self) {
        let _ = self.requests.send(Request::Shutdown);
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                eprintln!("[lowlab] settings worker panicked");
            }
        }
    }
}

#[derive(Debug)]
pub enum SettingsError {
    Io(std::io::Error),
    Sql(rusqlite::Error),
    Invalid(String),
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::Sql(error) => write!(formatter, "{error}"),
            Self::Invalid(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for SettingsError {}

impl From<std::io::Error> for SettingsError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for SettingsError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

pub fn database_path() -> Result<PathBuf, SettingsError> {
    if let Some(config_home) = env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(config_home).join("lowlab/settings.sqlite3"));
    }
    let home = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| SettingsError::Invalid("HOME and XDG_CONFIG_HOME are unset".to_string()))?;
    Ok(PathBuf::from(home).join(".config/lowlab/settings.sqlite3"))
}

fn initialize_schema(connection: &Connection) -> Result<(), SettingsError> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > DATABASE_SCHEMA_VERSION {
        return Err(SettingsError::Invalid(format!(
            "settings database schema {version} is newer than supported {DATABASE_SCHEMA_VERSION}"
        )));
    }
    if version == DATABASE_SCHEMA_VERSION {
        return Ok(());
    }

    let transaction = connection.unchecked_transaction()?;
    if version == 0 {
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS app_preferences (
                singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                folders_only INTEGER NOT NULL,
                include_subfolders INTEGER NOT NULL,
                separate_by_folder INTEGER NOT NULL,
                show_only_images INTEGER NOT NULL,
                import_mode TEXT NOT NULL,
                import_include_subfolders INTEGER NOT NULL DEFAULT 0,
                import_raw_only INTEGER NOT NULL DEFAULT 0,
                library_sort TEXT NOT NULL,
                library_sort_asc INTEGER NOT NULL DEFAULT 0,
                lensfun_dir BLOB,
                export_dir BLOB,
                export_same_as_original INTEGER NOT NULL DEFAULT 0,
                export_quality INTEGER NOT NULL DEFAULT 90,
                export_max_long_edge INTEGER,
                export_dpi INTEGER,
                export_remove_metadata INTEGER NOT NULL DEFAULT 0,
                export_remove_gps INTEGER NOT NULL DEFAULT 0,
                export_collision TEXT NOT NULL DEFAULT 'auto_rename'
            );
            CREATE TABLE IF NOT EXISTS library_roots (
                position INTEGER PRIMARY KEY,
                path BLOB NOT NULL UNIQUE
            );",
        )?;
        transaction.execute_batch(IMPORT_HISTORY_SCHEMA_SQL)?;
        transaction.execute_batch(COLLECTIONS_SCHEMA_SQL)?;
        transaction.execute_batch(SMART_COLLECTIONS_SCHEMA_SQL)?;
        transaction.execute_batch(CAMERA_DEFAULTS_SCHEMA_SQL)?;
        transaction.execute_batch("PRAGMA user_version = 9;")?;
    } else {
        if version < 2 {
            transaction.execute_batch("ALTER TABLE app_preferences ADD COLUMN lensfun_dir BLOB;")?;
        }
        if version < 3 {
            transaction.execute_batch(
                "ALTER TABLE app_preferences ADD COLUMN export_dir BLOB;
                ALTER TABLE app_preferences ADD COLUMN export_quality INTEGER NOT NULL DEFAULT 90;
                ALTER TABLE app_preferences ADD COLUMN export_collision TEXT NOT NULL DEFAULT 'auto_rename';",
            )?;
        }
        if version < 4 {
            transaction.execute_batch(IMPORT_HISTORY_SCHEMA_SQL)?;
        }
        if version < 5 {
            transaction.execute_batch(
                "ALTER TABLE app_preferences ADD COLUMN export_same_as_original INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE app_preferences ADD COLUMN export_max_long_edge INTEGER;
                ALTER TABLE app_preferences ADD COLUMN export_dpi INTEGER;
                ALTER TABLE app_preferences ADD COLUMN export_remove_metadata INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE app_preferences ADD COLUMN export_remove_gps INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        if version < 6 {
            transaction.execute_batch(
                "ALTER TABLE app_preferences ADD COLUMN import_include_subfolders INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE app_preferences ADD COLUMN import_raw_only INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        if version < 7 {
            transaction.execute_batch(
                "ALTER TABLE app_preferences ADD COLUMN library_sort_asc INTEGER NOT NULL DEFAULT 0;",
            )?;
            transaction.execute_batch(COLLECTIONS_SCHEMA_SQL)?;
        }
        if version < 8 {
            transaction.execute_batch(SMART_COLLECTIONS_SCHEMA_SQL)?;
        }
        if version < 9 {
            transaction.execute_batch(CAMERA_DEFAULTS_SCHEMA_SQL)?;
        }
        transaction.execute_batch("PRAGMA user_version = 9;")?;
    }
    transaction.commit()?;
    Ok(())
}

fn color_profile_to_db(profile: ColorProfile) -> &'static str {
    match profile {
        ColorProfile::CameraDefault => "camera_default",
        ColorProfile::RawSensorIdentity => "raw_sensor_identity",
    }
}

fn parse_color_profile_db(value: &str) -> Result<ColorProfile, SettingsError> {
    match value {
        "camera_default" => Ok(ColorProfile::CameraDefault),
        "raw_sensor_identity" => Ok(ColorProfile::RawSensorIdentity),
        other => Err(SettingsError::Invalid(format!(
            "unknown camera default color_profile {other:?}"
        ))),
    }
}

fn wb_range_to_db(range: WbRange) -> &'static str {
    match range {
        WbRange::Standard => "standard",
        WbRange::Wide => "wide",
    }
}

fn parse_wb_range_db(value: &str) -> Result<WbRange, SettingsError> {
    match value {
        "standard" => Ok(WbRange::Standard),
        "wide" => Ok(WbRange::Wide),
        other => Err(SettingsError::Invalid(format!(
            "unknown camera default wb_range {other:?}"
        ))),
    }
}

fn load_camera_defaults(connection: &Connection) -> Result<Vec<CameraDefaultRecord>, SettingsError> {
    let mut stmt = connection.prepare(
        "SELECT make, model, color_profile, wb_range
         FROM camera_defaults
         ORDER BY make COLLATE NOCASE ASC, model COLLATE NOCASE ASC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (make, model, profile_raw, range_raw) in rows {
        out.push(CameraDefaultRecord {
            make,
            model,
            color_profile: parse_color_profile_db(&profile_raw)?,
            wb_range: parse_wb_range_db(&range_raw)?,
        });
    }
    Ok(out)
}

fn set_camera_default_tx(
    connection: &mut Connection,
    record: &CameraDefaultRecord,
) -> Result<Vec<CameraDefaultRecord>, SettingsError> {
    let make = record.make.trim();
    let model = record.model.trim();
    if model.is_empty() {
        return Err(SettingsError::Invalid(
            "camera model cannot be empty".to_string(),
        ));
    }
    let transaction = connection.transaction()?;
    // Remove any case-variant duplicate before inserting canonical trimmed pair.
    transaction.execute(
        "DELETE FROM camera_defaults WHERE lower(make) = lower(?1) AND lower(model) = lower(?2)",
        params![make, model],
    )?;
    transaction.execute(
        "INSERT INTO camera_defaults (make, model, color_profile, wb_range)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            make,
            model,
            color_profile_to_db(record.color_profile),
            wb_range_to_db(record.wb_range),
        ],
    )?;
    transaction.commit()?;
    load_camera_defaults(connection)
}

fn remove_camera_default_tx(
    connection: &mut Connection,
    make: &str,
    model: &str,
) -> Result<Vec<CameraDefaultRecord>, SettingsError> {
    let make = make.trim();
    let model = model.trim();
    connection.execute(
        "DELETE FROM camera_defaults WHERE lower(make) = lower(?1) AND lower(model) = lower(?2)",
        params![make, model],
    )?;
    load_camera_defaults(connection)
}

fn load_import_history(
    connection: &Connection,
    now_secs: i64,
) -> Result<Vec<ImportHistoryEntry>, SettingsError> {
    let cutoff = now_secs.saturating_sub(RECENT_WINDOW_SECS);
    let mut statement = connection.prepare(
        "SELECT batch_id, path, imported_at
         FROM import_history
         WHERE imported_at >= ?1
         ORDER BY imported_at DESC, id ASC",
    )?;
    let rows = statement
        .query_map(params![cutoff], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .map(|entry| {
            entry.map(|(batch_id, path_bytes, imported_at)| ImportHistoryEntry {
                batch_id,
                path: path_from_bytes(path_bytes),
                imported_at,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn prune_expired_import_history(
    connection: &Connection,
    now_secs: i64,
) -> Result<(), SettingsError> {
    let cutoff = now_secs.saturating_sub(RECENT_WINDOW_SECS);
    connection.execute(
        "DELETE FROM import_history WHERE imported_at < ?1",
        params![cutoff],
    )?;
    Ok(())
}

fn record_import_batch(
    connection: &mut Connection,
    batch_id: &str,
    imported_at: i64,
    paths: &[PathBuf],
) -> Result<(), SettingsError> {
    let cutoff = imported_at.saturating_sub(RECENT_WINDOW_SECS);
    let transaction = connection.transaction()?;
    transaction.execute(
        "DELETE FROM import_history WHERE imported_at < ?1",
        params![cutoff],
    )?;
    {
        let mut insert = transaction.prepare(
            "INSERT INTO import_history (batch_id, path, imported_at) VALUES (?1, ?2, ?3)",
        )?;
        for path in paths {
            insert.execute(params![batch_id, path_to_bytes(path), imported_at])?;
        }
    }
    transaction.commit()?;
    Ok(())
}

fn remove_trashed_paths_tx(
    connection: &mut Connection,
    paths: &[PathBuf],
) -> Result<bool, SettingsError> {
    let transaction = connection.transaction()?;
    let mut collections_changed = false;
    {
        let mut del_import = transaction.prepare("DELETE FROM import_history WHERE path = ?1")?;
        let mut del_col = transaction.prepare("DELETE FROM collection_items WHERE path = ?1")?;
        for path in paths {
            let bytes = path_to_bytes(path);
            del_import.execute(params![bytes])?;
            if del_col.execute(params![bytes])? > 0 {
                collections_changed = true;
            }
        }
    }
    transaction.commit()?;
    Ok(collections_changed)
}

fn load_collections(connection: &Connection) -> Result<Vec<CollectionRecord>, SettingsError> {
    let mut stmt = connection.prepare(
        "SELECT id, name FROM collections ORDER BY name COLLATE NOCASE ASC, id ASC",
    )?;
    let mut records = stmt
        .query_map([], |row| {
            Ok(CollectionRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                paths: Vec::new(),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut item_stmt = connection.prepare(
        "SELECT path FROM collection_items
         WHERE collection_id = ?1
         ORDER BY added_at ASC, rowid ASC",
    )?;
    for record in &mut records {
        let paths = item_stmt
            .query_map(params![record.id], |row| row.get::<_, Vec<u8>>(0))?
            .map(|res| res.map(path_from_bytes))
            .collect::<Result<Vec<_>, _>>()?;
        record.paths = paths;
    }
    Ok(records)
}

fn create_collection_tx(
    connection: &mut Connection,
    raw_name: &str,
    initial_paths: &[PathBuf],
    created_at: i64,
) -> Result<(i64, Vec<CollectionRecord>), SettingsError> {
    let existing = load_collections(connection)?;
    let existing_smart = load_smart_collections(connection)?;
    let name = collections::validate_collection_or_smart_name(
        raw_name,
        &existing,
        &existing_smart,
        None,
        None,
    )
    .map_err(SettingsError::Invalid)?;
    let transaction = connection.transaction()?;
    transaction.execute(
        "INSERT INTO collections (name, created_at) VALUES (?1, ?2)",
        params![name, created_at],
    )?;
    let id = transaction.last_insert_rowid();
    {
        let mut insert_item = transaction.prepare(
            "INSERT OR IGNORE INTO collection_items (collection_id, path, added_at)
             VALUES (?1, ?2, ?3)",
        )?;
        for path in initial_paths {
            insert_item.execute(params![id, path_to_bytes(path), created_at])?;
        }
    }
    transaction.commit()?;
    Ok((id, load_collections(connection)?))
}

fn rename_collection_tx(
    connection: &mut Connection,
    id: i64,
    raw_name: &str,
) -> Result<Vec<CollectionRecord>, SettingsError> {
    let existing = load_collections(connection)?;
    let existing_smart = load_smart_collections(connection)?;
    let name = collections::validate_collection_or_smart_name(
        raw_name,
        &existing,
        &existing_smart,
        Some(id),
        None,
    )
    .map_err(SettingsError::Invalid)?;
    let updated = connection.execute(
        "UPDATE collections SET name = ?1 WHERE id = ?2",
        params![name, id],
    )?;
    if updated == 0 {
        return Err(SettingsError::Invalid(
            "Collection no longer exists".to_string(),
        ));
    }
    load_collections(connection)
}

fn delete_collection_tx(
    connection: &mut Connection,
    id: i64,
) -> Result<Vec<CollectionRecord>, SettingsError> {
    connection.execute("DELETE FROM collections WHERE id = ?1", params![id])?;
    load_collections(connection)
}

fn add_to_collection_tx(
    connection: &mut Connection,
    id: i64,
    paths: &[PathBuf],
    added_at: i64,
) -> Result<Vec<CollectionRecord>, SettingsError> {
    let transaction = connection.transaction()?;
    {
        let mut insert_item = transaction.prepare(
            "INSERT OR IGNORE INTO collection_items (collection_id, path, added_at)
             VALUES (?1, ?2, ?3)",
        )?;
        for path in paths {
            insert_item.execute(params![id, path_to_bytes(path), added_at])?;
        }
    }
    transaction.commit()?;
    load_collections(connection)
}

fn remove_from_collection_tx(
    connection: &mut Connection,
    id: i64,
    paths: &[PathBuf],
) -> Result<Vec<CollectionRecord>, SettingsError> {
    let transaction = connection.transaction()?;
    {
        let mut del = transaction.prepare(
            "DELETE FROM collection_items WHERE collection_id = ?1 AND path = ?2",
        )?;
        for path in paths {
            del.execute(params![id, path_to_bytes(path)])?;
        }
    }
    transaction.commit()?;
    load_collections(connection)
}

fn load_smart_collections(
    connection: &Connection,
) -> Result<Vec<SmartCollectionRecord>, SettingsError> {
    let mut stmt = connection.prepare(
        "SELECT id, name, query_toml FROM smart_collections ORDER BY name COLLATE NOCASE ASC, id ASC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut records = Vec::with_capacity(rows.len());
    for (id, name, query_toml) in rows {
        match SmartCollectionQuery::from_toml(&query_toml) {
            Ok(query) => records.push(SmartCollectionRecord { id, name, query }),
            Err(error) => {
                eprintln!("[lowlab] skipping unreadable Smart Collection \"{name}\" ({id}): {error}");
            }
        }
    }
    Ok(records)
}

fn create_smart_collection_tx(
    connection: &mut Connection,
    raw_name: &str,
    query: &SmartCollectionQuery,
    created_at: i64,
) -> Result<(i64, Vec<SmartCollectionRecord>), SettingsError> {
    let existing_static = load_collections(connection)?;
    let existing_smart = load_smart_collections(connection)?;
    let name = collections::validate_collection_or_smart_name(
        raw_name,
        &existing_static,
        &existing_smart,
        None,
        None,
    )
    .map_err(SettingsError::Invalid)?;
    let query_toml = query.to_toml().map_err(SettingsError::Invalid)?;
    connection.execute(
        "INSERT INTO smart_collections (name, query_toml, created_at) VALUES (?1, ?2, ?3)",
        params![name, query_toml, created_at],
    )?;
    let id = connection.last_insert_rowid();
    Ok((id, load_smart_collections(connection)?))
}

fn update_smart_collection_tx(
    connection: &mut Connection,
    id: i64,
    query: &SmartCollectionQuery,
) -> Result<Vec<SmartCollectionRecord>, SettingsError> {
    let query_toml = query.to_toml().map_err(SettingsError::Invalid)?;
    let updated = connection.execute(
        "UPDATE smart_collections SET query_toml = ?1 WHERE id = ?2",
        params![query_toml, id],
    )?;
    if updated == 0 {
        return Err(SettingsError::Invalid(
            "Smart Collection no longer exists".to_string(),
        ));
    }
    load_smart_collections(connection)
}

fn rename_smart_collection_tx(
    connection: &mut Connection,
    id: i64,
    raw_name: &str,
) -> Result<Vec<SmartCollectionRecord>, SettingsError> {
    let existing_static = load_collections(connection)?;
    let existing_smart = load_smart_collections(connection)?;
    let name = collections::validate_collection_or_smart_name(
        raw_name,
        &existing_static,
        &existing_smart,
        None,
        Some(id),
    )
    .map_err(SettingsError::Invalid)?;
    let updated = connection.execute(
        "UPDATE smart_collections SET name = ?1 WHERE id = ?2",
        params![name, id],
    )?;
    if updated == 0 {
        return Err(SettingsError::Invalid(
            "Smart Collection no longer exists".to_string(),
        ));
    }
    load_smart_collections(connection)
}

fn delete_smart_collection_tx(
    connection: &mut Connection,
    id: i64,
) -> Result<Vec<SmartCollectionRecord>, SettingsError> {
    connection.execute("DELETE FROM smart_collections WHERE id = ?1", params![id])?;
    load_smart_collections(connection)
}

fn load_preferences(connection: &Connection) -> Result<AppPreferences, SettingsError> {
    struct StoredRow {
        folders_only: bool,
        include_subfolders: bool,
        separate_by_folder: bool,
        show_only_images: bool,
        mode: String,
        import_include_subfolders: bool,
        import_raw_only: bool,
        sort: String,
        sort_asc: bool,
        lensfun_dir_bytes: Option<Vec<u8>>,
        export_dir_bytes: Option<Vec<u8>>,
        export_same_as_original: bool,
        export_quality_raw: i64,
        export_max_long_edge_raw: Option<i64>,
        export_dpi_raw: Option<i64>,
        export_remove_metadata: bool,
        export_remove_gps: bool,
        export_collision_raw: String,
    }

    let stored = connection
        .query_row(
            "SELECT folders_only, include_subfolders, separate_by_folder,
                    show_only_images, import_mode, import_include_subfolders,
                    import_raw_only, library_sort, library_sort_asc, lensfun_dir,
                    export_dir, export_same_as_original, export_quality,
                    export_max_long_edge, export_dpi, export_remove_metadata,
                    export_remove_gps, export_collision
             FROM app_preferences WHERE singleton = 1",
            [],
            |row| {
                Ok(StoredRow {
                    folders_only: row.get(0)?,
                    include_subfolders: row.get(1)?,
                    separate_by_folder: row.get(2)?,
                    show_only_images: row.get(3)?,
                    mode: row.get(4)?,
                    import_include_subfolders: row.get(5)?,
                    import_raw_only: row.get(6)?,
                    sort: row.get(7)?,
                    sort_asc: row.get(8)?,
                    lensfun_dir_bytes: row.get(9)?,
                    export_dir_bytes: row.get(10)?,
                    export_same_as_original: row.get(11)?,
                    export_quality_raw: row.get(12)?,
                    export_max_long_edge_raw: row.get(13)?,
                    export_dpi_raw: row.get(14)?,
                    export_remove_metadata: row.get(15)?,
                    export_remove_gps: row.get(16)?,
                    export_collision_raw: row.get(17)?,
                })
            },
        )
        .optional()?;
    let Some(stored) = stored else {
        return Ok(AppPreferences::default());
    };

    let mut statement = connection.prepare("SELECT path FROM library_roots ORDER BY position")?;
    let roots = statement
        .query_map([], |row| row.get::<_, Vec<u8>>(0))?
        .map(|path| path.map(path_from_bytes))
        .collect::<Result<Vec<_>, _>>()?;
    let import_mode = match stored.mode.as_str() {
        "move" => ImportMode::Move,
        "copy" => ImportMode::Copy,
        _ => {
            return Err(SettingsError::Invalid(format!(
                "unknown import mode {:?}",
                stored.mode
            )))
        }
    };
    let export_collision = ExportCollisionPolicy::parse_db_value(&stored.export_collision_raw)
        .ok_or_else(|| {
            SettingsError::Invalid(format!(
                "unknown export collision {:?}",
                stored.export_collision_raw
            ))
        })?;
    let export_quality = stored
        .export_quality_raw
        .clamp(i64::from(MIN_JPEG_QUALITY), i64::from(MAX_JPEG_QUALITY))
        as u8;
    let export_max_long_edge = stored.export_max_long_edge_raw.map(|raw| {
        raw.clamp(i64::from(MIN_MAX_LONG_EDGE), i64::from(MAX_MAX_LONG_EDGE)) as u32
    });
    let export_dpi = stored
        .export_dpi_raw
        .map(|raw| raw.clamp(i64::from(MIN_EXPORT_DPI), i64::from(MAX_EXPORT_DPI)) as u16);
    Ok(AppPreferences {
        library_roots: roots,
        folders_only: stored.folders_only,
        include_subfolders: stored.include_subfolders,
        separate_by_folder: stored.separate_by_folder,
        show_only_images: stored.show_only_images,
        import_mode,
        import_include_subfolders: stored.import_include_subfolders,
        import_raw_only: stored.import_raw_only,
        library_sort: LibrarySort::parse(&stored.sort)?,
        library_sort_asc: stored.sort_asc,
        lensfun_dir: stored.lensfun_dir_bytes.map(path_from_bytes),
        export_dir: stored.export_dir_bytes.map(path_from_bytes),
        export_same_as_original: stored.export_same_as_original,
        export_quality,
        export_max_long_edge,
        export_dpi,
        export_remove_metadata: stored.export_remove_metadata,
        export_remove_gps: stored.export_remove_gps,
        export_collision,
    })
}

fn write_preferences(
    connection: &mut Connection,
    preferences: &AppPreferences,
) -> Result<(), SettingsError> {
    let transaction = connection.transaction()?;
    write_preferences_transaction(&transaction, preferences)?;
    transaction.commit()?;
    Ok(())
}

fn write_preferences_transaction(
    transaction: &Transaction<'_>,
    preferences: &AppPreferences,
) -> Result<(), SettingsError> {
    let lensfun_dir_bytes = preferences.lensfun_dir.as_deref().map(path_to_bytes);
    let export_dir_bytes = preferences.export_dir.as_deref().map(path_to_bytes);
    let export_quality = i64::from(
        preferences
            .export_quality
            .clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY),
    );
    let export_max_long_edge = preferences
        .export_max_long_edge
        .map(|px| i64::from(px.clamp(MIN_MAX_LONG_EDGE, MAX_MAX_LONG_EDGE)));
    let export_dpi = preferences
        .export_dpi
        .map(|d| i64::from(d.clamp(MIN_EXPORT_DPI, MAX_EXPORT_DPI)));
    transaction.execute(
        "INSERT INTO app_preferences
            (singleton, folders_only, include_subfolders, separate_by_folder,
             show_only_images, import_mode, import_include_subfolders,
             import_raw_only, library_sort, library_sort_asc, lensfun_dir,
             export_dir, export_same_as_original, export_quality,
             export_max_long_edge, export_dpi, export_remove_metadata,
             export_remove_gps, export_collision)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
         ON CONFLICT(singleton) DO UPDATE SET
            folders_only=excluded.folders_only,
            include_subfolders=excluded.include_subfolders,
            separate_by_folder=excluded.separate_by_folder,
            show_only_images=excluded.show_only_images,
            import_mode=excluded.import_mode,
            import_include_subfolders=excluded.import_include_subfolders,
            import_raw_only=excluded.import_raw_only,
            library_sort=excluded.library_sort,
            library_sort_asc=excluded.library_sort_asc,
            lensfun_dir=excluded.lensfun_dir,
            export_dir=excluded.export_dir,
            export_same_as_original=excluded.export_same_as_original,
            export_quality=excluded.export_quality,
            export_max_long_edge=excluded.export_max_long_edge,
            export_dpi=excluded.export_dpi,
            export_remove_metadata=excluded.export_remove_metadata,
            export_remove_gps=excluded.export_remove_gps,
            export_collision=excluded.export_collision",
        params![
            preferences.folders_only,
            preferences.include_subfolders,
            preferences.separate_by_folder,
            preferences.show_only_images,
            match preferences.import_mode {
                ImportMode::Move => "move",
                ImportMode::Copy => "copy",
            },
            preferences.import_include_subfolders,
            preferences.import_raw_only,
            preferences.library_sort.as_db_value(),
            preferences.library_sort_asc,
            lensfun_dir_bytes,
            export_dir_bytes,
            preferences.export_same_as_original,
            export_quality,
            export_max_long_edge,
            export_dpi,
            preferences.export_remove_metadata,
            preferences.export_remove_gps,
            preferences.export_collision.as_db_value(),
        ],
    )?;
    transaction.execute("DELETE FROM library_roots", [])?;
    for (position, path) in preferences.library_roots.iter().enumerate() {
        transaction.execute(
            "INSERT INTO library_roots(position, path) VALUES (?1, ?2)",
            params![position as i64, path_to_bytes(path)],
        )?;
    }
    Ok(())
}

fn settings_worker(
    mut connection: Connection,
    requests: mpsc::Receiver<Request>,
    updates: mpsc::Sender<SettingsUpdate>,
) {
    let mut pending: Option<AppPreferences> = None;
    let mut deadline: Option<Instant> = None;
    loop {
        let request = match deadline {
            Some(until) => match requests
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                Ok(request) => request,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(preferences) = pending.take() {
                        report_write(write_preferences(&mut connection, &preferences), &updates);
                    }
                    deadline = None;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    flush(&mut connection, pending.take(), &updates);
                    return;
                }
            },
            None => match requests.recv() {
                Ok(request) => request,
                Err(_) => return,
            },
        };
        match request {
            Request::Save(preferences) => {
                pending = Some(preferences);
                deadline = Some(Instant::now() + SAVE_DEBOUNCE);
            }
            Request::RecordImport {
                batch_id,
                imported_at,
                paths,
            } => {
                report_write(
                    record_import_batch(&mut connection, &batch_id, imported_at, &paths),
                    &updates,
                );
            }
            Request::RemoveTrashedPaths(paths) => {
                match remove_trashed_paths_tx(&mut connection, &paths) {
                    Ok(true) => match load_collections(&connection) {
                        Ok(collections) => {
                            let _ = updates.send(SettingsUpdate::CollectionsUpdated {
                                collections,
                                created_id: None,
                            });
                        }
                        Err(error) => {
                            let _ = updates.send(SettingsUpdate::SaveFailed(error.to_string()));
                        }
                    },
                    Ok(false) => {}
                    Err(error) => {
                        let _ = updates.send(SettingsUpdate::SaveFailed(error.to_string()));
                    }
                }
            }
            Request::PruneImportHistory { now_secs } => {
                report_write(prune_expired_import_history(&connection, now_secs), &updates);
            }
            Request::CreateCollection {
                name,
                initial_paths,
                created_at,
            } => match create_collection_tx(&mut connection, &name, &initial_paths, created_at) {
                Ok((id, collections)) => {
                    let _ = updates.send(SettingsUpdate::CollectionsUpdated {
                        collections,
                        created_id: Some(id),
                    });
                }
                Err(error) => {
                    let _ = updates.send(SettingsUpdate::CollectionError(error.to_string()));
                }
            },
            Request::RenameCollection { id, name } => {
                match rename_collection_tx(&mut connection, id, &name) {
                    Ok(collections) => {
                        let _ = updates.send(SettingsUpdate::CollectionsUpdated {
                            collections,
                            created_id: None,
                        });
                    }
                    Err(error) => {
                        let _ = updates.send(SettingsUpdate::CollectionError(error.to_string()));
                    }
                }
            }
            Request::DeleteCollection { id } => match delete_collection_tx(&mut connection, id) {
                Ok(collections) => {
                    let _ = updates.send(SettingsUpdate::CollectionsUpdated {
                        collections,
                        created_id: None,
                    });
                }
                Err(error) => {
                    let _ = updates.send(SettingsUpdate::CollectionError(error.to_string()));
                }
            },
            Request::AddToCollection {
                id,
                paths,
                added_at,
            } => match add_to_collection_tx(&mut connection, id, &paths, added_at) {
                Ok(collections) => {
                    let _ = updates.send(SettingsUpdate::CollectionsUpdated {
                        collections,
                        created_id: None,
                    });
                }
                Err(error) => {
                    let _ = updates.send(SettingsUpdate::CollectionError(error.to_string()));
                }
            },
            Request::RemoveFromCollection { id, paths } => {
                match remove_from_collection_tx(&mut connection, id, &paths) {
                    Ok(collections) => {
                        let _ = updates.send(SettingsUpdate::CollectionsUpdated {
                            collections,
                            created_id: None,
                        });
                    }
                    Err(error) => {
                        let _ = updates.send(SettingsUpdate::CollectionError(error.to_string()));
                    }
                }
            }
            Request::CreateSmartCollection {
                name,
                query,
                created_at,
            } => match create_smart_collection_tx(&mut connection, &name, &query, created_at) {
                Ok((id, smart_collections)) => {
                    let _ = updates.send(SettingsUpdate::SmartCollectionsUpdated {
                        smart_collections,
                        created_id: Some(id),
                    });
                }
                Err(error) => {
                    let _ = updates.send(SettingsUpdate::SmartCollectionError(error.to_string()));
                }
            },
            Request::UpdateSmartCollection { id, query } => {
                match update_smart_collection_tx(&mut connection, id, &query) {
                    Ok(smart_collections) => {
                        let _ = updates.send(SettingsUpdate::SmartCollectionsUpdated {
                            smart_collections,
                            created_id: None,
                        });
                    }
                    Err(error) => {
                        let _ = updates
                            .send(SettingsUpdate::SmartCollectionError(error.to_string()));
                    }
                }
            }
            Request::RenameSmartCollection { id, name } => {
                match rename_smart_collection_tx(&mut connection, id, &name) {
                    Ok(smart_collections) => {
                        let _ = updates.send(SettingsUpdate::SmartCollectionsUpdated {
                            smart_collections,
                            created_id: None,
                        });
                    }
                    Err(error) => {
                        let _ = updates
                            .send(SettingsUpdate::SmartCollectionError(error.to_string()));
                    }
                }
            }
            Request::DeleteSmartCollection { id } => {
                match delete_smart_collection_tx(&mut connection, id) {
                    Ok(smart_collections) => {
                        let _ = updates.send(SettingsUpdate::SmartCollectionsUpdated {
                            smart_collections,
                            created_id: None,
                        });
                    }
                    Err(error) => {
                        let _ = updates
                            .send(SettingsUpdate::SmartCollectionError(error.to_string()));
                    }
                }
            }
            Request::SetCameraDefault(record) => {
                match set_camera_default_tx(&mut connection, &record) {
                    Ok(defaults) => {
                        let _ = updates.send(SettingsUpdate::CameraDefaultsUpdated(defaults));
                    }
                    Err(error) => {
                        let _ = updates.send(SettingsUpdate::CameraDefaultError(error.to_string()));
                    }
                }
            }
            Request::RemoveCameraDefault { make, model } => {
                match remove_camera_default_tx(&mut connection, &make, &model) {
                    Ok(defaults) => {
                        let _ = updates.send(SettingsUpdate::CameraDefaultsUpdated(defaults));
                    }
                    Err(error) => {
                        let _ = updates.send(SettingsUpdate::CameraDefaultError(error.to_string()));
                    }
                }
            }
            Request::Shutdown => {
                flush(&mut connection, pending.take(), &updates);
                return;
            }
        }
    }
}

fn flush(
    connection: &mut Connection,
    pending: Option<AppPreferences>,
    updates: &mpsc::Sender<SettingsUpdate>,
) {
    if let Some(preferences) = pending {
        report_write(write_preferences(connection, &preferences), updates);
    }
}

fn report_write(result: Result<(), SettingsError>, updates: &mpsc::Sender<SettingsUpdate>) {
    if let Err(error) = result {
        let _ = updates.send(SettingsUpdate::SaveFailed(error.to_string()));
    }
}

#[cfg(unix)]
pub(crate) fn path_to_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
pub(crate) fn path_to_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().as_bytes().to_vec()
}

#[cfg(unix)]
pub(crate) fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_vec(bytes))
}

#[cfg(not(unix))]
pub(crate) fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_database() -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let directory = env::temp_dir().join(format!("lowlab-settings-{suffix}-{seq}"));
        fs::create_dir_all(&directory).unwrap_or_else(|error| panic!("test setup failed: {error}"));
        directory.join("settings.sqlite3")
    }

    #[test]
    fn persists_preferences_and_root_order_between_opens() {
        let path = temporary_database();
        let (worker, defaults) = SettingsWorker::open_at(&path).unwrap();
        assert_eq!(defaults.preferences, AppPreferences::default());
        assert!(defaults.import_history.is_empty());
        let preferences = AppPreferences {
            library_roots: vec![PathBuf::from("/photos/z"), PathBuf::from("/photos/a")],
            folders_only: true,
            include_subfolders: false,
            separate_by_folder: false,
            show_only_images: false,
            import_mode: ImportMode::Copy,
            import_include_subfolders: true,
            import_raw_only: true,
            library_sort: LibrarySort::Filename,
            library_sort_asc: true,
            lensfun_dir: Some(PathBuf::from("/custom/lensfun")),
            export_dir: Some(PathBuf::from("/exports/web")),
            export_same_as_original: true,
            export_quality: 82,
            export_max_long_edge: Some(2048),
            export_dpi: Some(72),
            export_remove_metadata: false,
            export_remove_gps: true,
            export_collision: ExportCollisionPolicy::Overwrite,
        };
        worker.save(preferences.clone());
        drop(worker); // shutdown flushes the latest snapshot

        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert_eq!(loaded.preferences, preferences);
        drop(worker);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn migrates_v1_database_to_v4_preserving_preferences() {
        let path = temporary_database();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE app_preferences (
                        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                        folders_only INTEGER NOT NULL,
                        include_subfolders INTEGER NOT NULL,
                        separate_by_folder INTEGER NOT NULL,
                        show_only_images INTEGER NOT NULL,
                        import_mode TEXT NOT NULL,
                        library_sort TEXT NOT NULL
                    );
                    CREATE TABLE library_roots (
                        position INTEGER PRIMARY KEY,
                        path BLOB NOT NULL UNIQUE
                    );
                    INSERT INTO app_preferences VALUES (1, 1, 0, 1, 0, 'copy', 'rating');
                    PRAGMA user_version = 1;",
                )
                .unwrap();
        }
        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert!(loaded.preferences.folders_only);
        assert!(!loaded.preferences.include_subfolders);
        assert_eq!(loaded.preferences.import_mode, ImportMode::Copy);
        assert_eq!(loaded.preferences.library_sort, LibrarySort::Rating);
        assert_eq!(loaded.preferences.lensfun_dir, None);
        assert_eq!(loaded.preferences.export_dir, None);
        assert_eq!(loaded.preferences.export_quality, DEFAULT_JPEG_QUALITY);
        assert_eq!(
            loaded.preferences.export_collision,
            ExportCollisionPolicy::AutoRename
        );
        assert!(loaded.import_history.is_empty());
        drop(worker);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn migrates_v2_database_to_v4_preserving_preferences() {
        let path = temporary_database();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE app_preferences (
                        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                        folders_only INTEGER NOT NULL,
                        include_subfolders INTEGER NOT NULL,
                        separate_by_folder INTEGER NOT NULL,
                        show_only_images INTEGER NOT NULL,
                        import_mode TEXT NOT NULL,
                        library_sort TEXT NOT NULL,
                        lensfun_dir BLOB
                    );
                    CREATE TABLE library_roots (
                        position INTEGER PRIMARY KEY,
                        path BLOB NOT NULL UNIQUE
                    );
                    INSERT INTO app_preferences VALUES (1, 0, 1, 0, 1, 'move', 'capture_date', X'2F6C656E73');
                    PRAGMA user_version = 2;",
                )
                .unwrap();
        }
        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert_eq!(loaded.preferences.lensfun_dir, Some(PathBuf::from("/lens")));
        assert_eq!(loaded.preferences.export_dir, None);
        assert_eq!(loaded.preferences.export_quality, DEFAULT_JPEG_QUALITY);
        assert_eq!(
            loaded.preferences.export_collision,
            ExportCollisionPolicy::AutoRename
        );
        assert!(loaded.import_history.is_empty());
        drop(worker);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn migrates_v3_database_to_v4_preserving_preferences_and_creating_import_history() {
        let path = temporary_database();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE app_preferences (
                        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                        folders_only INTEGER NOT NULL,
                        include_subfolders INTEGER NOT NULL,
                        separate_by_folder INTEGER NOT NULL,
                        show_only_images INTEGER NOT NULL,
                        import_mode TEXT NOT NULL,
                        library_sort TEXT NOT NULL,
                        lensfun_dir BLOB,
                        export_dir BLOB,
                        export_quality INTEGER NOT NULL DEFAULT 90,
                        export_collision TEXT NOT NULL DEFAULT 'auto_rename'
                    );
                    CREATE TABLE library_roots (
                        position INTEGER PRIMARY KEY,
                        path BLOB NOT NULL UNIQUE
                    );
                    INSERT INTO app_preferences VALUES (1, 0, 1, 1, 1, 'copy', 'rating', NULL, X'2F6F7574', 85, 'skip');
                    INSERT INTO library_roots VALUES (0, X'2F70686F746F73');
                    PRAGMA user_version = 3;",
                )
                .unwrap();
        }
        let now = 2_000_000;
        let (worker, loaded) = SettingsWorker::open_at_with_time(&path, now).unwrap();
        assert_eq!(loaded.preferences.export_dir, Some(PathBuf::from("/out")));
        assert_eq!(loaded.preferences.export_quality, 85);
        assert_eq!(
            loaded.preferences.export_collision,
            ExportCollisionPolicy::Skip
        );
        assert_eq!(
            loaded.preferences.library_roots,
            vec![PathBuf::from("/photos")]
        );
        assert!(loaded.import_history.is_empty());

        worker.record_import(
            "batch-1".to_string(),
            now,
            vec![PathBuf::from("/photos/a.nef")],
        );
        drop(worker);

        let (worker, reloaded) = SettingsWorker::open_at_with_time(&path, now + 60).unwrap();
        assert_eq!(
            reloaded.import_history,
            vec![ImportHistoryEntry {
                batch_id: "batch-1".to_string(),
                path: PathBuf::from("/photos/a.nef"),
                imported_at: now,
            }]
        );
        drop(worker);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn persists_prunes_and_removes_import_history_rows() {
        let path = temporary_database();
        let t0 = 5_000_000;
        let (worker, _) = SettingsWorker::open_at_with_time(&path, t0).unwrap();
        worker.record_import(
            "batch-old".to_string(),
            t0,
            vec![PathBuf::from("/photos/old.nef")],
        );
        worker.record_import(
            "batch-new".to_string(),
            t0 + 2 * 3_600,
            vec![
                PathBuf::from("/photos/keep.nef"),
                PathBuf::from("/photos/delete_me.nef"),
            ],
        );
        worker.remove_trashed_paths(vec![PathBuf::from("/photos/delete_me.nef")]);
        drop(worker);

        // Within 24h of both: deleted path is gone, old + keep remain.
        let (worker, loaded) = SettingsWorker::open_at_with_time(&path, t0 + 3 * 3_600).unwrap();
        assert_eq!(loaded.import_history.len(), 2);
        assert!(loaded
            .import_history
            .iter()
            .any(|entry| entry.path == Path::new("/photos/keep.nef")));
        assert!(loaded
            .import_history
            .iter()
            .any(|entry| entry.path == Path::new("/photos/old.nef")));
        drop(worker);

        // Past 24h for batch-old, still within 24h for batch-new: batch-old is pruned from DB.
        let prune_time = t0 + RECENT_WINDOW_SECS + 1;
        let (worker, loaded) = SettingsWorker::open_at_with_time(&path, prune_time).unwrap();
        assert_eq!(
            loaded.import_history,
            vec![ImportHistoryEntry {
                batch_id: "batch-new".to_string(),
                path: PathBuf::from("/photos/keep.nef"),
                imported_at: t0 + 2 * 3_600,
            }]
        );
        worker.prune_import_history(t0 + 2 * 3_600 + RECENT_WINDOW_SECS + 1);
        drop(worker);

        // Verify the DB table itself was pruned to zero rows.
        let connection = Connection::open(&path).unwrap();
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM import_history", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
        drop(connection);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn migrates_v4_database_to_v5_preserving_preferences_and_import_history() {
        let path = temporary_database();
        let now = 3_000_000;
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE app_preferences (
                        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                        folders_only INTEGER NOT NULL,
                        include_subfolders INTEGER NOT NULL,
                        separate_by_folder INTEGER NOT NULL,
                        show_only_images INTEGER NOT NULL,
                        import_mode TEXT NOT NULL,
                        library_sort TEXT NOT NULL,
                        lensfun_dir BLOB,
                        export_dir BLOB,
                        export_quality INTEGER NOT NULL DEFAULT 90,
                        export_collision TEXT NOT NULL DEFAULT 'auto_rename'
                    );
                    CREATE TABLE library_roots (
                        position INTEGER PRIMARY KEY,
                        path BLOB NOT NULL UNIQUE
                    );
                    INSERT INTO app_preferences VALUES (1, 0, 1, 1, 1, 'move', 'capture_date', NULL, X'2F657870', 88, 'overwrite');",
                )
                .unwrap();
            connection.execute_batch(IMPORT_HISTORY_SCHEMA_SQL).unwrap();
            connection
                .execute(
                    "INSERT INTO import_history (batch_id, path, imported_at) VALUES (?1, ?2, ?3)",
                    params!["b4", path_to_bytes(Path::new("/photos/shot.nef")), now],
                )
                .unwrap();
            connection
                .execute_batch("PRAGMA user_version = 4;")
                .unwrap();
        }
        let (worker, loaded) = SettingsWorker::open_at_with_time(&path, now + 60).unwrap();
        assert_eq!(loaded.preferences.export_dir, Some(PathBuf::from("/exp")));
        assert_eq!(loaded.preferences.export_quality, 88);
        assert_eq!(
            loaded.preferences.export_collision,
            ExportCollisionPolicy::Overwrite
        );
        assert!(!loaded.preferences.export_same_as_original);
        assert_eq!(loaded.preferences.export_max_long_edge, None);
        assert_eq!(loaded.preferences.export_dpi, None);
        assert!(!loaded.preferences.export_remove_metadata);
        assert!(!loaded.preferences.export_remove_gps);
        assert_eq!(loaded.import_history.len(), 1);
        assert!(!loaded.preferences.import_include_subfolders);
        assert!(!loaded.preferences.import_raw_only);
        drop(worker);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn migrates_v5_database_to_v6_with_import_filter_defaults() {
        let path = temporary_database();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE app_preferences (
                        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                        folders_only INTEGER NOT NULL,
                        include_subfolders INTEGER NOT NULL,
                        separate_by_folder INTEGER NOT NULL,
                        show_only_images INTEGER NOT NULL,
                        import_mode TEXT NOT NULL,
                        library_sort TEXT NOT NULL,
                        lensfun_dir BLOB,
                        export_dir BLOB,
                        export_same_as_original INTEGER NOT NULL DEFAULT 0,
                        export_quality INTEGER NOT NULL DEFAULT 90,
                        export_max_long_edge INTEGER,
                        export_dpi INTEGER,
                        export_remove_metadata INTEGER NOT NULL DEFAULT 0,
                        export_remove_gps INTEGER NOT NULL DEFAULT 0,
                        export_collision TEXT NOT NULL DEFAULT 'auto_rename'
                    );
                    CREATE TABLE library_roots (
                        position INTEGER PRIMARY KEY,
                        path BLOB NOT NULL UNIQUE
                    );
                    INSERT INTO app_preferences VALUES (
                        1, 0, 1, 1, 1, 'copy', 'rating', NULL, NULL, 1, 92, 2048, 300, 0, 1, 'skip'
                    );
                    PRAGMA user_version = 5;",
                )
                .unwrap();
            connection.execute_batch(IMPORT_HISTORY_SCHEMA_SQL).unwrap();
        }
        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert_eq!(loaded.preferences.import_mode, ImportMode::Copy);
        assert!(!loaded.preferences.import_include_subfolders);
        assert!(!loaded.preferences.import_raw_only);
        assert_eq!(loaded.preferences.export_quality, 92);
        drop(worker);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn rejects_newer_database_schemas_without_rewriting_them() {
        let path = temporary_database();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch("PRAGMA user_version = 999;")
            .unwrap();
        drop(connection);
        assert!(SettingsWorker::open_at(&path).is_err());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn migrates_v6_to_v7_and_persists_collections_crud_and_trash_cleanup() {
        let path = temporary_database();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE app_preferences (
                        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                        folders_only INTEGER NOT NULL,
                        include_subfolders INTEGER NOT NULL,
                        separate_by_folder INTEGER NOT NULL,
                        show_only_images INTEGER NOT NULL,
                        import_mode TEXT NOT NULL,
                        import_include_subfolders INTEGER NOT NULL DEFAULT 0,
                        import_raw_only INTEGER NOT NULL DEFAULT 0,
                        library_sort TEXT NOT NULL,
                        lensfun_dir BLOB,
                        export_dir BLOB,
                        export_same_as_original INTEGER NOT NULL DEFAULT 0,
                        export_quality INTEGER NOT NULL DEFAULT 90,
                        export_max_long_edge INTEGER,
                        export_dpi INTEGER,
                        export_remove_metadata INTEGER NOT NULL DEFAULT 0,
                        export_remove_gps INTEGER NOT NULL DEFAULT 0,
                        export_collision TEXT NOT NULL DEFAULT 'auto_rename'
                    );
                    CREATE TABLE library_roots (
                        position INTEGER PRIMARY KEY,
                        path BLOB NOT NULL UNIQUE
                    );
                    INSERT INTO app_preferences VALUES (
                        1, 0, 1, 1, 1, 'move', 1, 1, 'capture_date', NULL, NULL, 0, 90, NULL, NULL, 0, 0, 'auto_rename'
                    );
                    PRAGMA user_version = 6;",
                )
                .unwrap();
            connection.execute_batch(IMPORT_HISTORY_SCHEMA_SQL).unwrap();
        }
        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert!(!loaded.preferences.library_sort_asc);
        assert!(loaded.collections.is_empty());

        let p1 = PathBuf::from("/photos/a.nef");
        let p2 = PathBuf::from("/photos/b.nef");
        worker.create_collection("Portfolio".to_string(), vec![p1.clone()]);
        // Duplicate case-insensitive name should error without clobbering.
        worker.create_collection("portfolio".to_string(), Vec::new());
        drop(worker);

        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert_eq!(loaded.collections.len(), 1);
        let col_id = loaded.collections[0].id;
        assert_eq!(loaded.collections[0].name, "Portfolio");
        assert_eq!(loaded.collections[0].paths, vec![p1.clone()]);

        worker.add_to_collection(col_id, vec![p1.clone(), p2.clone()]);
        worker.rename_collection(col_id, "Best 2026".to_string());
        worker.remove_trashed_paths(vec![p1.clone()]);
        drop(worker);

        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.collections[0].name, "Best 2026");
        assert_eq!(loaded.collections[0].paths, vec![p2]);

        worker.delete_collection(col_id);
        drop(worker);

        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert!(loaded.collections.is_empty());
        drop(worker);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn migrates_v7_to_v8_and_persists_smart_collections_with_shared_name_uniqueness() {
        use crate::core::library_query::{CullFlagFilter, FileTypeFilter, LibraryFilter};

        let path = temporary_database();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE app_preferences (
                        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                        folders_only INTEGER NOT NULL,
                        include_subfolders INTEGER NOT NULL,
                        separate_by_folder INTEGER NOT NULL,
                        show_only_images INTEGER NOT NULL,
                        import_mode TEXT NOT NULL,
                        import_include_subfolders INTEGER NOT NULL DEFAULT 0,
                        import_raw_only INTEGER NOT NULL DEFAULT 0,
                        library_sort TEXT NOT NULL,
                        library_sort_asc INTEGER NOT NULL DEFAULT 0,
                        lensfun_dir BLOB,
                        export_dir BLOB,
                        export_same_as_original INTEGER NOT NULL DEFAULT 0,
                        export_quality INTEGER NOT NULL DEFAULT 90,
                        export_max_long_edge INTEGER,
                        export_dpi INTEGER,
                        export_remove_metadata INTEGER NOT NULL DEFAULT 0,
                        export_remove_gps INTEGER NOT NULL DEFAULT 0,
                        export_collision TEXT NOT NULL DEFAULT 'auto_rename'
                    );
                    CREATE TABLE library_roots (
                        position INTEGER PRIMARY KEY,
                        path BLOB NOT NULL UNIQUE
                    );
                    INSERT INTO app_preferences VALUES (
                        1, 0, 1, 1, 1, 'move', 1, 1, 'capture_date', 1, NULL, NULL, 0, 90, NULL, NULL, 0, 0, 'auto_rename'
                    );
                    PRAGMA user_version = 7;",
                )
                .unwrap();
            connection.execute_batch(IMPORT_HISTORY_SCHEMA_SQL).unwrap();
            connection.execute_batch(COLLECTIONS_SCHEMA_SQL).unwrap();
        }

        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert!(loaded.preferences.library_sort_asc);
        assert!(loaded.smart_collections.is_empty());

        worker.create_collection("Portfolio".to_string(), Vec::new());
        let query = SmartCollectionQuery::new(LibraryFilter {
            file_type: FileTypeFilter::RawOnly,
            cull_flag: CullFlagFilter::Green,
            minimum_rating: Some(4),
            ..LibraryFilter::default()
        });
        // Collides with static Collection "Portfolio" (case-insensitive).
        worker.create_smart_collection("portfolio".to_string(), query.clone());
        worker.create_smart_collection("Green 4+".to_string(), query.clone());
        drop(worker);

        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.smart_collections.len(), 1);
        let smart_id = loaded.smart_collections[0].id;
        assert_eq!(loaded.smart_collections[0].name, "Green 4+");
        assert_eq!(loaded.smart_collections[0].query, query);

        let updated_query = SmartCollectionQuery::new(LibraryFilter {
            minimum_rating: Some(5),
            ..LibraryFilter::default()
        });
        worker.update_smart_collection(smart_id, updated_query.clone());
        worker.rename_smart_collection(smart_id, "Five Stars".to_string());
        drop(worker);

        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert_eq!(loaded.smart_collections[0].name, "Five Stars");
        assert_eq!(loaded.smart_collections[0].query, updated_query);

        worker.delete_smart_collection(smart_id);
        drop(worker);

        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert!(loaded.smart_collections.is_empty());
        drop(worker);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn camera_defaults_migrate_from_v8_and_round_trip() {
        let path = temporary_database();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE app_preferences (
                        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                        folders_only INTEGER NOT NULL,
                        include_subfolders INTEGER NOT NULL,
                        separate_by_folder INTEGER NOT NULL,
                        show_only_images INTEGER NOT NULL,
                        import_mode TEXT NOT NULL,
                        import_include_subfolders INTEGER NOT NULL DEFAULT 0,
                        import_raw_only INTEGER NOT NULL DEFAULT 0,
                        library_sort TEXT NOT NULL,
                        library_sort_asc INTEGER NOT NULL DEFAULT 0,
                        lensfun_dir BLOB,
                        export_dir BLOB,
                        export_same_as_original INTEGER NOT NULL DEFAULT 0,
                        export_quality INTEGER NOT NULL DEFAULT 90,
                        export_max_long_edge INTEGER,
                        export_dpi INTEGER,
                        export_remove_metadata INTEGER NOT NULL DEFAULT 0,
                        export_remove_gps INTEGER NOT NULL DEFAULT 0,
                        export_collision TEXT NOT NULL DEFAULT 'auto_rename'
                    );
                    CREATE TABLE library_roots (
                        position INTEGER PRIMARY KEY,
                        path BLOB NOT NULL UNIQUE
                    );
                    PRAGMA user_version = 8;",
                )
                .unwrap();
            connection.execute_batch(IMPORT_HISTORY_SCHEMA_SQL).unwrap();
            connection.execute_batch(COLLECTIONS_SCHEMA_SQL).unwrap();
            connection.execute_batch(SMART_COLLECTIONS_SCHEMA_SQL).unwrap();
        }

        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert!(loaded.camera_defaults.is_empty());

        worker.set_camera_default(CameraDefaultRecord {
            make: "SONY".to_string(),
            model: "ILCE-6000".to_string(),
            color_profile: ColorProfile::RawSensorIdentity,
            wb_range: WbRange::Wide,
        });
        // Case-variant upsert updates instead of duplicating.
        worker.set_camera_default(CameraDefaultRecord {
            make: "Sony".to_string(),
            model: "ilce-6000".to_string(),
            color_profile: ColorProfile::RawSensorIdentity,
            wb_range: WbRange::Standard,
        });
        drop(worker);

        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert_eq!(loaded.camera_defaults.len(), 1);
        let found = find_camera_default(&loaded.camera_defaults, "SONY", "ILCE-6000").unwrap();
        assert_eq!(found.color_profile, ColorProfile::RawSensorIdentity);
        assert_eq!(found.wb_range, WbRange::Standard);
        assert_eq!(found.display_name(), "Sony ilce-6000");

        worker.remove_camera_default("SONY".to_string(), "ILCE-6000".to_string());
        drop(worker);

        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert!(loaded.camera_defaults.is_empty());
        drop(worker);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
