//! Global preferences persisted in a small SQLite database.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::core::export::{
    ExportCollisionPolicy, DEFAULT_JPEG_QUALITY, MAX_EXPORT_DPI, MAX_JPEG_QUALITY,
    MAX_MAX_LONG_EDGE, MIN_EXPORT_DPI, MIN_JPEG_QUALITY, MIN_MAX_LONG_EDGE,
};
use crate::core::import::ImportMode;
use crate::core::import_history::{current_unix_secs, ImportHistoryEntry, RECENT_WINDOW_SECS};

const DATABASE_SCHEMA_VERSION: i64 = 6;
const SAVE_DEBOUNCE: Duration = Duration::from_millis(250);
const IMPORT_HISTORY_SCHEMA_SQL: &str = "CREATE TABLE IF NOT EXISTS import_history (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        batch_id TEXT NOT NULL,
        path BLOB NOT NULL,
        imported_at INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_import_history_imported_at
        ON import_history (imported_at DESC);";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LibrarySort {
    #[default]
    CaptureDate,
    Rating,
}

impl LibrarySort {
    fn as_db_value(self) -> &'static str {
        match self {
            Self::CaptureDate => "capture_date",
            Self::Rating => "rating",
        }
    }

    fn parse(value: &str) -> Result<Self, SettingsError> {
        match value {
            "capture_date" => Ok(Self::CaptureDate),
            "rating" => Ok(Self::Rating),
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadedSettings {
    pub preferences: AppPreferences,
    pub import_history: Vec<ImportHistoryEntry>,
}

enum Request {
    Save(AppPreferences),
    RecordImport {
        batch_id: String,
        imported_at: i64,
        paths: Vec<PathBuf>,
    },
    RemoveImportedPaths(Vec<PathBuf>),
    PruneImportHistory {
        now_secs: i64,
    },
    Shutdown,
}

#[derive(Debug)]
pub enum SettingsUpdate {
    SaveFailed(String),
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
        initialize_schema(&connection)?;
        prune_expired_import_history(&connection, now_secs)?;
        let preferences = load_preferences(&connection)?;
        let import_history = load_import_history(&connection, now_secs)?;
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

    pub fn remove_imported_paths(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let _ = self.requests.send(Request::RemoveImportedPaths(paths));
    }

    pub fn prune_import_history(&self, now_secs: i64) {
        let _ = self
            .requests
            .send(Request::PruneImportHistory { now_secs });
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
        transaction.execute_batch("PRAGMA user_version = 6;")?;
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
        transaction.execute_batch("PRAGMA user_version = 6;")?;
    }
    transaction.commit()?;
    Ok(())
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

fn remove_import_history_paths(
    connection: &mut Connection,
    paths: &[PathBuf],
) -> Result<(), SettingsError> {
    let transaction = connection.transaction()?;
    {
        let mut delete = transaction.prepare("DELETE FROM import_history WHERE path = ?1")?;
        for path in paths {
            delete.execute(params![path_to_bytes(path)])?;
        }
    }
    transaction.commit()?;
    Ok(())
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
                    import_raw_only, library_sort, lensfun_dir,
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
                    lensfun_dir_bytes: row.get(8)?,
                    export_dir_bytes: row.get(9)?,
                    export_same_as_original: row.get(10)?,
                    export_quality_raw: row.get(11)?,
                    export_max_long_edge_raw: row.get(12)?,
                    export_dpi_raw: row.get(13)?,
                    export_remove_metadata: row.get(14)?,
                    export_remove_gps: row.get(15)?,
                    export_collision_raw: row.get(16)?,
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
             import_raw_only, library_sort, lensfun_dir,
             export_dir, export_same_as_original, export_quality,
             export_max_long_edge, export_dpi, export_remove_metadata,
             export_remove_gps, export_collision)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
         ON CONFLICT(singleton) DO UPDATE SET
            folders_only=excluded.folders_only,
            include_subfolders=excluded.include_subfolders,
            separate_by_folder=excluded.separate_by_folder,
            show_only_images=excluded.show_only_images,
            import_mode=excluded.import_mode,
            import_include_subfolders=excluded.import_include_subfolders,
            import_raw_only=excluded.import_raw_only,
            library_sort=excluded.library_sort,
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
            Request::RemoveImportedPaths(paths) => {
                report_write(
                    remove_import_history_paths(&mut connection, &paths),
                    &updates,
                );
            }
            Request::PruneImportHistory { now_secs } => {
                report_write(prune_expired_import_history(&connection, now_secs), &updates);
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
fn path_to_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_to_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().as_bytes().to_vec()
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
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
            library_sort: LibrarySort::Rating,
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
        worker.remove_imported_paths(vec![PathBuf::from("/photos/delete_me.nef")]);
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
}
