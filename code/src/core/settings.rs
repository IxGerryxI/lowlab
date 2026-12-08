//! Global preferences persisted in a small SQLite database.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::core::export::{
    ExportCollisionPolicy, DEFAULT_JPEG_QUALITY, MAX_JPEG_QUALITY, MIN_JPEG_QUALITY,
};
use crate::core::import::ImportMode;

const DATABASE_SCHEMA_VERSION: i64 = 3;
const SAVE_DEBOUNCE: Duration = Duration::from_millis(250);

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
    pub library_sort: LibrarySort,
    /// Optional user directory containing additional Lensfun XML profile files.
    pub lensfun_dir: Option<PathBuf>,
    /// Last directory used in the Export dialog.
    pub export_dir: Option<PathBuf>,
    /// Last JPEG quality (`1..=100`) used in the Export dialog.
    pub export_quality: u8,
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
            library_sort: LibrarySort::CaptureDate,
            lensfun_dir: None,
            export_dir: None,
            export_quality: DEFAULT_JPEG_QUALITY,
            export_collision: ExportCollisionPolicy::default(),
        }
    }
}

enum Request {
    Save(AppPreferences),
    Shutdown,
}

#[derive(Debug)]
pub enum SettingsUpdate {
    SaveFailed(String),
}

/// A SQLite connection owned by a background thread. UI mutations enqueue
/// complete preference snapshots; the worker coalesces them before writing.
pub struct SettingsWorker {
    requests: mpsc::Sender<Request>,
    updates: mpsc::Receiver<SettingsUpdate>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SettingsWorker {
    pub fn open() -> Result<(Self, AppPreferences), SettingsError> {
        Self::open_at(&database_path()?)
    }

    fn open_at(path: &Path) -> Result<(Self, AppPreferences), SettingsError> {
        let parent = path
            .parent()
            .ok_or_else(|| SettingsError::Invalid("database path has no parent".to_string()))?;
        fs::create_dir_all(parent)?;
        let connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(2))?;
        initialize_schema(&connection)?;
        let preferences = load_preferences(&connection)?;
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
            preferences,
        ))
    }

    pub fn save(&self, preferences: AppPreferences) {
        let _ = self.requests.send(Request::Save(preferences));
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
                library_sort TEXT NOT NULL,
                lensfun_dir BLOB,
                export_dir BLOB,
                export_quality INTEGER NOT NULL DEFAULT 90,
                export_collision TEXT NOT NULL DEFAULT 'auto_rename'
            );
            CREATE TABLE IF NOT EXISTS library_roots (
                position INTEGER PRIMARY KEY,
                path BLOB NOT NULL UNIQUE
            );
            PRAGMA user_version = 3;",
        )?;
    } else if version == 1 {
        transaction.execute_batch(
            "ALTER TABLE app_preferences ADD COLUMN lensfun_dir BLOB;
            ALTER TABLE app_preferences ADD COLUMN export_dir BLOB;
            ALTER TABLE app_preferences ADD COLUMN export_quality INTEGER NOT NULL DEFAULT 90;
            ALTER TABLE app_preferences ADD COLUMN export_collision TEXT NOT NULL DEFAULT 'auto_rename';
            PRAGMA user_version = 3;",
        )?;
    } else if version == 2 {
        transaction.execute_batch(
            "ALTER TABLE app_preferences ADD COLUMN export_dir BLOB;
            ALTER TABLE app_preferences ADD COLUMN export_quality INTEGER NOT NULL DEFAULT 90;
            ALTER TABLE app_preferences ADD COLUMN export_collision TEXT NOT NULL DEFAULT 'auto_rename';
            PRAGMA user_version = 3;",
        )?;
    }
    transaction.commit()?;
    Ok(())
}

fn load_preferences(connection: &Connection) -> Result<AppPreferences, SettingsError> {
    let stored = connection
        .query_row(
            "SELECT folders_only, include_subfolders, separate_by_folder,
                    show_only_images, import_mode, library_sort, lensfun_dir,
                    export_dir, export_quality, export_collision
             FROM app_preferences WHERE singleton = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, bool>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<Vec<u8>>>(6)?,
                    row.get::<_, Option<Vec<u8>>>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, String>(9)?,
                ))
            },
        )
        .optional()?;
    let Some((
        folders_only,
        include_subfolders,
        separate_by_folder,
        show_only_images,
        mode,
        sort,
        lensfun_dir_bytes,
        export_dir_bytes,
        export_quality_raw,
        export_collision_raw,
    )) = stored
    else {
        return Ok(AppPreferences::default());
    };

    let mut statement = connection.prepare("SELECT path FROM library_roots ORDER BY position")?;
    let roots = statement
        .query_map([], |row| row.get::<_, Vec<u8>>(0))?
        .map(|path| path.map(path_from_bytes))
        .collect::<Result<Vec<_>, _>>()?;
    let import_mode = match mode.as_str() {
        "move" => ImportMode::Move,
        "copy" => ImportMode::Copy,
        _ => {
            return Err(SettingsError::Invalid(format!(
                "unknown import mode {mode:?}"
            )))
        }
    };
    let export_collision = ExportCollisionPolicy::parse_db_value(&export_collision_raw)
        .ok_or_else(|| {
            SettingsError::Invalid(format!("unknown export collision {export_collision_raw:?}"))
        })?;
    let export_quality = export_quality_raw
        .clamp(i64::from(MIN_JPEG_QUALITY), i64::from(MAX_JPEG_QUALITY))
        as u8;
    Ok(AppPreferences {
        library_roots: roots,
        folders_only,
        include_subfolders,
        separate_by_folder,
        show_only_images,
        import_mode,
        library_sort: LibrarySort::parse(&sort)?,
        lensfun_dir: lensfun_dir_bytes.map(path_from_bytes),
        export_dir: export_dir_bytes.map(path_from_bytes),
        export_quality,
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
    transaction.execute(
        "INSERT INTO app_preferences
            (singleton, folders_only, include_subfolders, separate_by_folder,
             show_only_images, import_mode, library_sort, lensfun_dir,
             export_dir, export_quality, export_collision)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(singleton) DO UPDATE SET
            folders_only=excluded.folders_only,
            include_subfolders=excluded.include_subfolders,
            separate_by_folder=excluded.separate_by_folder,
            show_only_images=excluded.show_only_images,
            import_mode=excluded.import_mode,
            library_sort=excluded.library_sort,
            lensfun_dir=excluded.lensfun_dir,
            export_dir=excluded.export_dir,
            export_quality=excluded.export_quality,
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
            preferences.library_sort.as_db_value(),
            lensfun_dir_bytes,
            export_dir_bytes,
            export_quality,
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
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_database() -> PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let directory = env::temp_dir().join(format!("lowlab-settings-{suffix}"));
        fs::create_dir_all(&directory).unwrap_or_else(|error| panic!("test setup failed: {error}"));
        directory.join("settings.sqlite3")
    }

    #[test]
    fn persists_preferences_and_root_order_between_opens() {
        let path = temporary_database();
        let (worker, defaults) = SettingsWorker::open_at(&path).unwrap();
        assert_eq!(defaults, AppPreferences::default());
        let preferences = AppPreferences {
            library_roots: vec![PathBuf::from("/photos/z"), PathBuf::from("/photos/a")],
            folders_only: true,
            include_subfolders: false,
            separate_by_folder: false,
            show_only_images: false,
            import_mode: ImportMode::Copy,
            library_sort: LibrarySort::Rating,
            lensfun_dir: Some(PathBuf::from("/custom/lensfun")),
            export_dir: Some(PathBuf::from("/exports/web")),
            export_quality: 82,
            export_collision: ExportCollisionPolicy::Overwrite,
        };
        worker.save(preferences.clone());
        drop(worker); // shutdown flushes the latest snapshot

        let (worker, loaded) = SettingsWorker::open_at(&path).unwrap();
        assert_eq!(loaded, preferences);
        drop(worker);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn migrates_v1_database_to_v3_preserving_preferences() {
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
        assert!(loaded.folders_only);
        assert!(!loaded.include_subfolders);
        assert_eq!(loaded.import_mode, ImportMode::Copy);
        assert_eq!(loaded.library_sort, LibrarySort::Rating);
        assert_eq!(loaded.lensfun_dir, None);
        assert_eq!(loaded.export_dir, None);
        assert_eq!(loaded.export_quality, DEFAULT_JPEG_QUALITY);
        assert_eq!(loaded.export_collision, ExportCollisionPolicy::AutoRename);
        drop(worker);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn migrates_v2_database_to_v3_preserving_preferences() {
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
        assert_eq!(loaded.lensfun_dir, Some(PathBuf::from("/lens")));
        assert_eq!(loaded.export_dir, None);
        assert_eq!(loaded.export_quality, DEFAULT_JPEG_QUALITY);
        assert_eq!(loaded.export_collision, ExportCollisionPolicy::AutoRename);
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
