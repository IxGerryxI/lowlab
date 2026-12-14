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
const CACHE_TTL: Duration = Duration::from_secs(14 * 86_400);
const FETCH_WORKERS: usize = 2;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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
    responses: mpsc::Receiver<TileResponse>,
}

impl MapTileWorker {
    pub fn spawn_with_wake<F>(wake: F) -> Result<Self, io::Error>
    where
        F: Fn() + Send + Sync + 'static,
    {
        let cache_root = default_tile_cache_dir();
        Self::spawn_with_cache(cache_root, Arc::new(wake))
    }

    fn spawn_with_cache(
        cache_root: Option<PathBuf>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, io::Error> {
        let queue = Arc::new((Mutex::new(TileQueue::default()), Condvar::new()));
        let (tx, rx) = mpsc::channel();

        for idx in 0..FETCH_WORKERS {
            let queue_bg = Arc::clone(&queue);
            let tx_bg = tx.clone();
            let wake_bg = Arc::clone(&wake);
            let cache_bg = cache_root.clone();
            thread::Builder::new()
                .name(format!("lowlab-map-tiles-{idx}"))
                .spawn(move || fetch_worker_loop(queue_bg, tx_bg, wake_bg, cache_bg))?;
        }

        Ok(Self {
            queue,
            responses: rx,
        })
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

        let response = match fetch_or_load_tile(&agent, cache_root.as_deref(), key) {
            Ok(image) => TileResponse::Loaded { key, image },
            Err(message) => TileResponse::Failed { key, message },
        };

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
) -> Result<TileImage, String> {
    let cache_path = cache_root.map(|root| tile_cache_path(root, key));

    if let Some(path) = cache_path.as_deref() {
        if let Some(fresh_bytes) = read_cached_tile(path, true) {
            if let Ok(image) = decode_tile_bytes(&fresh_bytes) {
                return Ok(image);
            }
        }
    }

    let url = key.provider.tile_url(key.z, key.x, key.y);
    match fetch_tile_http(agent, &url) {
        Ok(bytes) => {
            let image = decode_tile_bytes(&bytes)?;
            if let Some(path) = cache_path.as_deref() {
                let _ = write_cached_tile_atomic(path, &bytes);
            }
            Ok(image)
        }
        Err(http_err) => {
            // Offline fallback: serve a stale cached tile if present.
            if let Some(path) = cache_path.as_deref() {
                if let Some(stale_bytes) = read_cached_tile(path, false) {
                    if let Ok(image) = decode_tile_bytes(&stale_bytes) {
                        return Ok(image);
                    }
                }
            }
            Err(http_err)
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

fn read_cached_tile(path: &Path, require_fresh: bool) -> Option<Vec<u8>> {
    let metadata = fs::metadata(path).ok()?;
    if require_fresh {
        let modified = metadata.modified().ok()?;
        let age = SystemTime::now().duration_since(modified).ok()?;
        if age > CACHE_TTL {
            return None;
        }
    }
    fs::read(path).ok()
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

        let worker = MapTileWorker::spawn_with_cache(Some(cache.clone()), Arc::new(|| {}))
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
}
