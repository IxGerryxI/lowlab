//! Background slippy-map tile fetcher and XDG disk cache for the GPS stage.
//!
//! Uses `ureq` with pure-Rust `rustls` TLS (no `tokio`, no OpenSSL runtime
//! dependency), caps concurrency to 2 HTTP workers in compliance with the
//! OpenStreetMap Tile Usage Policy, and drops stale off-screen viewport
//! requests whenever the user pans or zooms.

use std::collections::{HashSet, VecDeque};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

const USER_AGENT: &str = "LowLab/0.1 (non-destructive RAW image editor)";
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const FETCH_WORKERS: usize = 2;

/// Allowed disk-cache expiration options (in days) exposed in Settings.
pub const ALLOWED_TILE_TTL_DAYS: [u16; 4] = [7, 14, 30, 90];
pub const DEFAULT_TILE_TTL_DAYS: u16 = 14;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Runtime network and cache-retention policy shared with `MapTileWorker`
/// threads (small config struct behind a mutex — AGENTS.md concurrency rules).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapTilePolicy {
    pub offline_only: bool,
    pub ttl_days: u16,
}

impl Default for MapTilePolicy {
    fn default() -> Self {
        Self {
            offline_only: false,
            ttl_days: DEFAULT_TILE_TTL_DAYS,
        }
    }
}

impl MapTilePolicy {
    pub fn ttl_duration(self) -> Duration {
        Duration::from_secs(u64::from(normalize_tile_ttl_days(self.ttl_days)) * 86_400)
    }
}

/// Snaps/clamps persisted tile TTL days to one of `ALLOWED_TILE_TTL_DAYS`.
pub fn normalize_tile_ttl_days(days: u16) -> u16 {
    if ALLOWED_TILE_TTL_DAYS.contains(&days) {
        return days;
    }
    if days == 0 {
        return DEFAULT_TILE_TTL_DAYS;
    }
    *ALLOWED_TILE_TTL_DAYS
        .iter()
        .min_by_key(|&&allowed| allowed.abs_diff(days))
        .unwrap_or(&DEFAULT_TILE_TTL_DAYS)
}

/// Summary of the on-disk map tile cache under `$XDG_CACHE_HOME/lowlab/tiles/`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MapTileCacheStats {
    pub tile_count: usize,
    pub total_bytes: u64,
    pub cache_dir: Option<PathBuf>,
}

/// Supported XYZ slippy-map tile providers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TileProvider {
    #[default]
    OsmStandard,
    OpenTopoMap,
}

impl TileProvider {
    pub const ALL: [Self; 2] = [Self::OsmStandard, Self::OpenTopoMap];

    pub const fn id(self) -> &'static str {
        match self {
            Self::OsmStandard => "osm",
            Self::OpenTopoMap => "opentopomap",
        }
    }

    pub const fn as_db_value(self) -> &'static str {
        self.id()
    }

    pub fn parse_db_value(value: &str) -> Option<Self> {
        match value {
            "osm" => Some(Self::OsmStandard),
            "opentopomap" => Some(Self::OpenTopoMap),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::OsmStandard => "OpenStreetMap",
            Self::OpenTopoMap => "OpenTopoMap",
        }
    }

    pub const fn attribution(self) -> &'static str {
        match self {
            Self::OsmStandard => "© OpenStreetMap contributors",
            Self::OpenTopoMap => "© OpenStreetMap contributors · OpenTopoMap (CC-BY-SA)",
        }
    }

    pub const fn max_zoom(self) -> u8 {
        match self {
            Self::OsmStandard => 18,
            Self::OpenTopoMap => 17,
        }
    }

    pub fn tile_url(self, z: u8, x: u32, y: u32) -> String {
        match self {
            Self::OsmStandard => format!("https://tile.openstreetmap.org/{z}/{x}/{y}.png"),
            Self::OpenTopoMap => format!("https://a.tile.opentopomap.org/{z}/{x}/{y}.png"),
        }
    }
}

/// Unique XYZ tile key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub provider: TileProvider,
    pub z: u8,
    pub x: u32,
    pub y: u32,
}

/// Decoded 8-bit sRGB tile pixels (256×256 typically).
pub struct TileImage {
    pub rgb8: Vec<u8>,
    pub size: [usize; 2],
}

/// Message sent from the background tile workers back to the GPS map widget.
pub enum TileResponse {
    Loaded { key: TileKey, image: TileImage },
    /// Emitted when offline-only mode is active and the requested tile is not
    /// present in the local disk cache (not treated as a network error).
    OfflineMiss { key: TileKey },
    Failed { key: TileKey, message: String },
}

/// Small metadata-only request queue shared with the 2 HTTP fetch threads
/// (never holds image buffers — AGENTS.md concurrency rules).
#[derive(Default)]
struct TileQueue {
    generation: u64,
    pending: VecDeque<TileKey>,
    queued_set: HashSet<TileKey>,
    in_flight: HashSet<TileKey>,
    shutdown: bool,
}

/// UI-side handle to the background map tile workers. Dropping immediately
/// signals shutdown without blocking the UI thread.
pub struct MapTileWorker {
    queue: Arc<(Mutex<TileQueue>, Condvar)>,
    policy: Arc<Mutex<MapTilePolicy>>,
    responses: mpsc::Receiver<TileResponse>,
}

impl MapTileWorker {
    #[allow(dead_code)]
    pub fn spawn_with_wake<F>(wake: F) -> Result<Self, io::Error>
    where
        F: Fn() + Send + Sync + 'static,
    {
        Self::spawn_with_wake_and_policy(MapTilePolicy::default(), wake)
    }

    pub fn spawn_with_wake_and_policy<F>(policy: MapTilePolicy, wake: F) -> Result<Self, io::Error>
    where
        F: Fn() + Send + Sync + 'static,
    {
        let cache_root = default_tile_cache_dir();
        Self::spawn_with_cache_and_policy(cache_root, policy, Arc::new(wake))
    }

    fn spawn_with_cache_and_policy(
        cache_root: Option<PathBuf>,
        policy: MapTilePolicy,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, io::Error> {
        let queue = Arc::new((Mutex::new(TileQueue::default()), Condvar::new()));
        let policy = Arc::new(Mutex::new(policy));
        let (tx, rx) = mpsc::channel();

        for idx in 0..FETCH_WORKERS {
            let queue_bg = Arc::clone(&queue);
            let policy_bg = Arc::clone(&policy);
            let tx_bg = tx.clone();
            let wake_bg = Arc::clone(&wake);
            let cache_bg = cache_root.clone();
            thread::Builder::new()
                .name(format!("lowlab-map-tiles-{idx}"))
                .spawn(move || fetch_worker_loop(queue_bg, policy_bg, tx_bg, wake_bg, cache_bg))?;
        }

        Ok(Self {
            queue,
            policy,
            responses: rx,
        })
    }

    /// Updates offline-only / cache-TTL policy live for all background tile
    /// worker threads.
    pub fn update_policy(&self, policy: MapTilePolicy) {
        if let Ok(mut guard) = self.policy.lock() {
            *guard = policy;
        }
    }

    /// Replaces the pending queue with the current viewport's missing tiles
    /// (latest-wins: obsolete off-screen tiles are dropped immediately).
    pub fn request_viewport_tiles(&self, generation: u64, tiles: Vec<TileKey>) {
        let (lock, cvar) = &*self.queue;
        let Ok(mut state) = lock.lock() else {
            return;
        };
        if generation < state.generation {
            return;
        }
        state.generation = generation;
        state.pending.clear();
        state.queued_set.clear();
        for key in tiles {
            if !state.in_flight.contains(&key) && state.queued_set.insert(key) {
                state.pending.push_back(key);
            }
        }
        cvar.notify_all();
    }

    /// Non-blocking drain of decoded tiles and errors (called once per frame).
    pub fn drain_responses(&self) -> Vec<TileResponse> {
        self.responses.try_iter().collect()
    }
}

impl Drop for MapTileWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            state.shutdown = true;
            state.pending.clear();
            state.queued_set.clear();
            cvar.notify_all();
        }
    }
}

fn fetch_worker_loop(
    queue: Arc<(Mutex<TileQueue>, Condvar)>,
    policy: Arc<Mutex<MapTilePolicy>>,
    tx: mpsc::Sender<TileResponse>,
    wake: Arc<dyn Fn() + Send + Sync>,
    cache_root: Option<PathBuf>,
) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .user_agent(USER_AGENT)
        .build()
        .into();

    loop {
        let key = {
            let (lock, cvar) = &*queue;
            let Ok(mut state) = lock.lock() else {
                return;
            };
            while !state.shutdown && state.pending.is_empty() {
                match cvar.wait(state) {
                    Ok(guard) => state = guard,
                    Err(_) => return,
                }
            }
            if state.shutdown {
                return;
            }
            let Some(key) = state.pending.pop_front() else {
                continue;
            };
            state.queued_set.remove(&key);
            state.in_flight.insert(key);
            key
        };

        let active_policy = policy.lock().map(|g| *g).unwrap_or_default();
        let response = fetch_or_load_tile(&agent, cache_root.as_deref(), key, active_policy);

        {
            let (lock, _) = &*queue;
            if let Ok(mut state) = lock.lock() {
                state.in_flight.remove(&key);
            }
        }

        if tx.send(response).is_err() {
            return;
        }
        wake();
    }
}

fn fetch_or_load_tile(
    agent: &ureq::Agent,
    cache_root: Option<&Path>,
    key: TileKey,
    policy: MapTilePolicy,
) -> TileResponse {
    let cache_path = cache_root.map(|root| tile_cache_path(root, key));
    let ttl = policy.ttl_duration();

    if policy.offline_only {
        if let Some(path) = cache_path.as_deref() {
            if let Some(cached_bytes) = read_cached_tile(path, None) {
                if let Ok(image) = decode_tile_bytes(&cached_bytes) {
                    return TileResponse::Loaded { key, image };
                }
            }
        }
        return TileResponse::OfflineMiss { key };
    }

    if let Some(path) = cache_path.as_deref() {
        if let Some(fresh_bytes) = read_cached_tile(path, Some(ttl)) {
            if let Ok(image) = decode_tile_bytes(&fresh_bytes) {
                return TileResponse::Loaded { key, image };
            }
        }
    }

    let url = key.provider.tile_url(key.z, key.x, key.y);
    match fetch_tile_http(agent, &url) {
        Ok(bytes) => match decode_tile_bytes(&bytes) {
            Ok(image) => {
                if let Some(path) = cache_path.as_deref() {
                    let _ = write_cached_tile_atomic(path, &bytes);
                }
                TileResponse::Loaded { key, image }
            }
            Err(message) => TileResponse::Failed { key, message },
        },
        Err(http_err) => {
            // Offline fallback: serve a stale cached tile if present.
            if let Some(path) = cache_path.as_deref() {
                if let Some(stale_bytes) = read_cached_tile(path, None) {
                    if let Ok(image) = decode_tile_bytes(&stale_bytes) {
                        return TileResponse::Loaded { key, image };
                    }
                }
            }
            TileResponse::Failed {
                key,
                message: http_err,
            }
        }
    }
}

fn fetch_tile_http(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
    let response = agent.get(url).call().map_err(|err| err.to_string())?;
    response
        .into_body()
        .read_to_vec()
        .map_err(|err| err.to_string())
}

fn decode_tile_bytes(bytes: &[u8]) -> Result<TileImage, String> {
    let dynamic = image::load_from_memory(bytes).map_err(|err| err.to_string())?;
    let rgb = dynamic.to_rgb8();
    let size = [rgb.width() as usize, rgb.height() as usize];
    if size[0] == 0 || size[1] == 0 {
        return Err("decoded tile has zero dimensions".to_string());
    }
    Ok(TileImage {
        rgb8: rgb.into_raw(),
        size,
    })
}

pub fn default_tile_cache_dir() -> Option<PathBuf> {
    if let Some(xdg) = env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("lowlab").join("tiles"));
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(home)
                .join(".cache")
                .join("lowlab")
                .join("tiles"),
        );
    }
    if let Some(local) = env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(local).join("lowlab").join("tiles"));
    }
    None
}

pub fn tile_cache_path(cache_root: &Path, key: TileKey) -> PathBuf {
    cache_root
        .join(key.provider.id())
        .join(key.z.to_string())
        .join(key.x.to_string())
        .join(format!("{}.png", key.y))
}

fn read_cached_tile(path: &Path, max_age: Option<Duration>) -> Option<Vec<u8>> {
    let metadata = fs::metadata(path).ok()?;
    if let Some(ttl) = max_age {
        let modified = metadata.modified().ok()?;
        let age = SystemTime::now().duration_since(modified).ok()?;
        if age > ttl {
            return None;
        }
    }
    fs::read(path).ok()
}

/// Counts cached `.png` map tiles and total disk bytes under `cache_dir`.
/// Safe to run off the UI thread even when `cache_dir` does not yet exist.
pub fn scan_tile_cache(cache_dir: Option<&Path>) -> MapTileCacheStats {
    let mut stats = MapTileCacheStats {
        tile_count: 0,
        total_bytes: 0,
        cache_dir: cache_dir.map(Path::to_path_buf),
    };
    let Some(root) = cache_dir else {
        return stats;
    };
    if !root.is_dir() {
        return stats;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
            {
                stats.tile_count += 1;
                if let Ok(meta) = entry.metadata() {
                    stats.total_bytes = stats.total_bytes.saturating_add(meta.len());
                }
            }
        }
    }
    stats
}

/// Clears all provider subdirectories (`osm`, `opentopomap`) inside `cache_dir`
/// and returns refreshed cache stats.
pub fn clear_tile_cache(cache_dir: Option<&Path>) -> io::Result<MapTileCacheStats> {
    if let Some(root) = cache_dir {
        if root.is_dir() {
            for provider in TileProvider::ALL {
                let provider_dir = root.join(provider.id());
                if provider_dir.is_dir() {
                    fs::remove_dir_all(&provider_dir)?;
                }
            }
        }
    }
    Ok(scan_tile_cache(cache_dir))
}

/// Scans the default map tile cache directory on a one-shot background thread.
pub fn spawn_tile_cache_scan<F>(wake: F) -> mpsc::Receiver<Result<MapTileCacheStats, String>>
where
    F: FnOnce() + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let dir = default_tile_cache_dir();
    let spawn_res = thread::Builder::new()
        .name("lowlab-tile-cache-scan".to_string())
        .spawn(move || {
            let stats = scan_tile_cache(dir.as_deref());
            let _ = tx.send(Ok(stats));
            wake();
        });
    if let Err(err) = spawn_res {
        let (err_tx, err_rx) = mpsc::channel();
        let _ = err_tx.send(Err(err.to_string()));
        return err_rx;
    }
    rx
}

/// Clears the default map tile cache directory on a one-shot background thread.
pub fn spawn_tile_cache_clear<F>(wake: F) -> mpsc::Receiver<Result<MapTileCacheStats, String>>
where
    F: FnOnce() + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let dir = default_tile_cache_dir();
    let spawn_res = thread::Builder::new()
        .name("lowlab-tile-cache-clear".to_string())
        .spawn(move || {
            let res = clear_tile_cache(dir.as_deref()).map_err(|e| e.to_string());
            let _ = tx.send(res);
            wake();
        });
    if let Err(err) = spawn_res {
        let (err_tx, err_rx) = mpsc::channel();
        let _ = err_tx.send(Err(err.to_string()));
        return err_rx;
    }
    rx
}

fn write_cached_tile_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    fs::create_dir_all(parent)?;
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".tile.tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Instant, UNIX_EPOCH};

    fn make_temp_cache(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = env::temp_dir().join(format!("lowlab-tiles-{label}-{nanos}"));
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("temp cache setup failed: {e}"));
        dir
    }

    #[test]
    fn generates_valid_urls_and_cache_paths() {
        let key = TileKey {
            provider: TileProvider::OsmStandard,
            z: 12,
            x: 2234,
            y: 1419,
        };
        assert_eq!(
            key.provider.tile_url(key.z, key.x, key.y),
            "https://tile.openstreetmap.org/12/2234/1419.png"
        );
        assert_eq!(
            TileProvider::OpenTopoMap.tile_url(10, 500, 300),
            "https://a.tile.opentopomap.org/10/500/300.png"
        );
        let path = tile_cache_path(Path::new("/cache"), key);
        assert_eq!(path, PathBuf::from("/cache/osm/12/2234/1419.png"));
    }

    #[test]
    fn worker_serves_cached_tile_offline_and_decodes_rgb8() {
        let cache = make_temp_cache("offline-hit");
        let key = TileKey {
            provider: TileProvider::OsmStandard,
            z: 5,
            x: 16,
            y: 11,
        };
        let path = tile_cache_path(&cache, key);
        let mut png_bytes = Vec::new();
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([30u8, 120, 210]));
        img.write_to(&mut io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap_or_else(|e| panic!("png encode failed: {e}"));
        write_cached_tile_atomic(&path, &png_bytes)
            .unwrap_or_else(|e| panic!("cache write failed: {e}"));

        let worker = MapTileWorker::spawn_with_cache_and_policy(
            Some(cache.clone()),
            MapTilePolicy::default(),
            Arc::new(|| {}),
        )
        .unwrap_or_else(|e| panic!("spawn failed: {e}"));
        worker.request_viewport_tiles(1, vec![key]);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            for response in worker.drain_responses() {
                if let TileResponse::Loaded { key: got, image } = response {
                    assert_eq!(got, key);
                    assert_eq!(image.size, [4, 4]);
                    assert_eq!(&image.rgb8[0..3], &[30, 120, 210]);
                    drop(worker);
                    let _ = fs::remove_dir_all(cache);
                    return;
                }
            }
            assert!(Instant::now() < deadline, "cached tile response timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn offline_mode_emits_offline_miss_without_network_and_serves_cached_tiles() {
        let cache = make_temp_cache("offline-policy");
        let cached_key = TileKey {
            provider: TileProvider::OsmStandard,
            z: 6,
            x: 10,
            y: 20,
        };
        let missing_key = TileKey {
            provider: TileProvider::OpenTopoMap,
            z: 6,
            x: 11,
            y: 21,
        };
        let path = tile_cache_path(&cache, cached_key);
        let mut png_bytes = Vec::new();
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([12u8, 34, 56]));
        img.write_to(&mut io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap_or_else(|e| panic!("png encode failed: {e}"));
        write_cached_tile_atomic(&path, &png_bytes)
            .unwrap_or_else(|e| panic!("cache write failed: {e}"));

        let worker = MapTileWorker::spawn_with_cache_and_policy(
            Some(cache.clone()),
            MapTilePolicy {
                offline_only: true,
                ttl_days: 7,
            },
            Arc::new(|| {}),
        )
        .unwrap_or_else(|e| panic!("spawn failed: {e}"));
        worker.request_viewport_tiles(1, vec![cached_key, missing_key]);

        let mut got_loaded = false;
        let mut got_miss = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(got_loaded && got_miss) {
            for response in worker.drain_responses() {
                match response {
                    TileResponse::Loaded { key, .. } if key == cached_key => got_loaded = true,
                    TileResponse::OfflineMiss { key } if key == missing_key => got_miss = true,
                    TileResponse::Failed { message, .. } => {
                        panic!("offline mode must not emit Failed: {message}");
                    }
                    _ => {}
                }
            }
            assert!(Instant::now() < deadline, "offline policy test timed out");
            thread::sleep(Duration::from_millis(5));
        }

        drop(worker);
        let _ = fs::remove_dir_all(cache);
    }

    #[test]
    fn scan_and_clear_tile_cache_counts_and_removes_provider_tiles() {
        let cache = make_temp_cache("scan-clear");
        let k1 = TileKey {
            provider: TileProvider::OsmStandard,
            z: 4,
            x: 1,
            y: 2,
        };
        let k2 = TileKey {
            provider: TileProvider::OpenTopoMap,
            z: 4,
            x: 3,
            y: 4,
        };
        write_cached_tile_atomic(&tile_cache_path(&cache, k1), &[1, 2, 3, 4])
            .unwrap_or_else(|e| panic!("write k1 failed: {e}"));
        write_cached_tile_atomic(&tile_cache_path(&cache, k2), &[5, 6, 7, 8, 9, 10])
            .unwrap_or_else(|e| panic!("write k2 failed: {e}"));

        let stats = scan_tile_cache(Some(&cache));
        assert_eq!(stats.tile_count, 2);
        assert_eq!(stats.total_bytes, 10);

        let cleared = clear_tile_cache(Some(&cache))
            .unwrap_or_else(|e| panic!("clear tile cache failed: {e}"));
        assert_eq!(cleared.tile_count, 0);
        assert_eq!(cleared.total_bytes, 0);
        assert!(!cache.join("osm").exists());
        assert!(!cache.join("opentopomap").exists());

        let _ = fs::remove_dir_all(cache);
    }

    #[test]
    fn provider_db_round_trip_and_ttl_normalization() {
        for p in TileProvider::ALL {
            assert_eq!(TileProvider::parse_db_value(p.as_db_value()), Some(p));
        }
        assert_eq!(TileProvider::parse_db_value("unknown"), None);
        assert_eq!(normalize_tile_ttl_days(0), DEFAULT_TILE_TTL_DAYS);
        assert_eq!(normalize_tile_ttl_days(7), 7);
        assert_eq!(normalize_tile_ttl_days(30), 30);
        assert_eq!(normalize_tile_ttl_days(28), 30);
    }
}
