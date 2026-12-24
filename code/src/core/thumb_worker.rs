//! Async thumbnail generation for the import dialog's file grid.
//!
//! One worker thread per dialog session. The UI requests a folder; the
//! worker replies with the folder's recursive listing first,
//! then one thumbnail per file as it is produced. Like the decode worker,
//! requests are latest-wins: navigating away abandons the stale folder in
//! flight. The handle is dropped when the dialog closes — the channels
//! disconnect and the thread exits after its current file. No joins, no
//! locks, buffers move through channels only.
//!
//! Thumbnails are display-only 8-bit sRGB data (AGENTS.md bit-depth rules
//! apply to the processing pipeline, not to previews): RAWs use the
//! embedded thumbnails LibRaw extracts without unpacking the RAW; display
//! images are decoded through the regular display loader (which applies
//! EXIF orientation) and then downscaled.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;

use uuid::Uuid;

use crate::core::fingerprint::{self, ContentFingerprint};
use crate::core::loader::{self, ImageMetadata};
use crate::core::sidecar::{self, VirtualEditSummary};

/// Longest edge of a generated thumbnail. Displayed cells are smaller;
/// the headroom covers hi-dpi screens.
pub const THUMB_MAX_DIM: u32 = 256;

/// One generated thumbnail: 8-bit sRGB rows plus its size.
#[derive(Clone, Debug)]
pub struct ThumbImage {
    pub rgb8: Vec<u8>,
    pub size: [usize; 2],
}

/// Source of files requested from the grid.
enum RequestSource {
    Folder(PathBuf),
    Files(Vec<PathBuf>),
}

/// A folder or explicit file list requested from the grid.
struct Request {
    generation: u64,
    source: RequestSource,
    options: ListingOptions,
}

#[derive(Clone, Copy, Debug)]
pub struct ListingOptions {
    pub include_subfolders: bool,
    pub images_only: bool,
    pub raw_only: bool,
    pub include_metadata: bool,
    pub compute_fingerprints: bool,
}

impl ListingOptions {
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn import() -> Self {
        Self {
            include_subfolders: true,
            images_only: true,
            raw_only: false,
            include_metadata: false,
            compute_fingerprints: false,
        }
    }

    pub const fn import_with(include_subfolders: bool, raw_only: bool) -> Self {
        Self {
            include_subfolders,
            images_only: true,
            raw_only,
            include_metadata: false,
            compute_fingerprints: true,
        }
    }
}

/// Messages from the worker to the UI.
pub enum ThumbResponse {
    /// The full file list of the requested folder (`Some(folder)`) or explicit
    /// file set (`None`). Sent once per request, before any thumbs; the UI
    /// resets its grid to it.
    Listing {
        generation: u64,
        folder: Option<PathBuf>,
        files: Vec<PathBuf>,
        /// Paths requested via `request_files` that no longer exist on disk
        /// (empty for folder scans). Used by Collections to render the
        /// non-destructive `"N files unavailable"` banner off the UI thread.
        missing_files: Vec<PathBuf>,
        error: Option<String>,
    },
    /// One produced thumbnail for `path` (`None` = no preview possible).
    /// May trail behind a newer `Listing` when the user navigated.
    Thumb {
        generation: u64,
        path: PathBuf,
        image: Option<ThumbImage>,
        fingerprint: Option<ContentFingerprint>,
    },
    /// Metadata and sidecar summary for `path`, sent after its `Thumb` when
    /// the request asked for metadata. Kept separate so thumbnails stream at
    /// the Import dialog's speed and metadata follows.
    Metadata {
        generation: u64,
        path: PathBuf,
        metadata: Option<Box<ImageMetadata>>,
        sidecar_rating_override: Option<Option<u8>>,
        sidecar_cull: Option<sidecar::CullFlag>,
        sidecar_has_edits: Option<bool>,
        sidecar_edits: Option<Vec<VirtualEditSummary>>,
        sidecar_gps_override: Option<Option<sidecar::GpsOverride>>,
        sidecar_group_id: Option<Option<Uuid>>,
        sidecar_group_cover: Option<bool>,
        sidecar_tags: Option<Vec<String>>,
        has_gps: bool,
        sidecar_error: Option<String>,
    },
    Complete {
        generation: u64,
    },
}

/// UI-side handle.
pub struct ThumbWorker {
    requests: mpsc::Sender<Request>,
    responses: mpsc::Receiver<ThumbResponse>,
}

impl ThumbWorker {
    pub fn spawn() -> Result<Self, io::Error> {
        let (requests_tx, requests_rx) = mpsc::channel();
        let (responses_tx, responses_rx) = mpsc::channel();
        thread::Builder::new()
            .name("lowlab-thumbs".to_string())
            .spawn(move || worker_loop(requests_rx, responses_tx))?;
        Ok(Self {
            requests: requests_tx,
            responses: responses_rx,
        })
    }

    /// Asks for a folder's listing followed by its thumbnails (latest
    /// wins). Sending fails only when the worker thread is gone; the
    /// dialog then shows whatever it has.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn request(&self, folder: PathBuf, generation: u64) {
        self.request_with_options(folder, generation, ListingOptions::import());
    }

    pub fn request_with_options(&self, folder: PathBuf, generation: u64, options: ListingOptions) {
        if let Err(error) = self.requests.send(Request {
            source: RequestSource::Folder(folder),
            generation,
            options,
        }) {
            eprintln!("[lowlab] thumbnail worker failed to accept request: {error}");
        }
    }

    /// Asks for thumbnails and optional metadata for an explicit list of files
    /// (filtering out missing paths on the worker thread).
    pub fn request_files(&self, files: Vec<PathBuf>, generation: u64, options: ListingOptions) {
        if let Err(error) = self.requests.send(Request {
            source: RequestSource::Files(files),
            generation,
            options,
        }) {
            eprintln!("[lowlab] thumbnail worker failed to accept file-list request: {error}");
        }
    }

    /// Non-blocking drain of pending responses (called once per frame).
    pub fn drain_responses(&self) -> Vec<ThumbResponse> {
        let mut drained = Vec::new();
        while let Ok(response) = self.responses.try_recv() {
            drained.push(response);
        }
        drained
    }
}

fn worker_loop(requests: mpsc::Receiver<Request>, responses: mpsc::Sender<ThumbResponse>) {
    while let Ok(first) = requests.recv() {
        let mut pending = Some(first);
        while let Some(request) = pending.take() {
            let (folder, files, missing_files, error) = match request.source {
                RequestSource::Folder(folder) => match list_files(&folder, request.options) {
                    Ok(files) => (Some(folder), files, Vec::new(), None),
                    Err(error) => (Some(folder), Vec::new(), Vec::new(), Some(error)),
                },
                RequestSource::Files(paths) => {
                    let mut files = Vec::new();
                    let mut missing_files = Vec::new();
                    for path in paths {
                        if !path.is_file() {
                            missing_files.push(path);
                        } else if matches_file_filter(&path, request.options) {
                            files.push(path);
                        }
                    }
                    (None, files, missing_files, None)
                }
            };
            if responses
                .send(ThumbResponse::Listing {
                    generation: request.generation,
                    folder,
                    files: files.clone(),
                    missing_files,
                    error,
                })
                .is_err()
            {
                return; // UI side is gone
            }
            for path in files {
                // Latest-wins: a newer folder request abandons this one.
                match requests.try_recv() {
                    Ok(newer) => {
                        pending = Some(newer);
                        break;
                    }
                    Err(TryRecvError::Disconnected) => return,
                    Err(TryRecvError::Empty) => {}
                }
                let file_data = generate_file_data(&path, request.options.include_metadata);
                let fingerprint = if request.options.compute_fingerprints {
                    fingerprint::compute_partial_fingerprint(&path).ok()
                } else {
                    None
                };
                if responses
                    .send(ThumbResponse::Thumb {
                        generation: request.generation,
                        path: path.clone(),
                        image: file_data.image,
                        fingerprint,
                    })
                    .is_err()
                {
                    return;
                }
                if request.options.include_metadata
                    && responses
                        .send(ThumbResponse::Metadata {
                            generation: request.generation,
                            path,
                            metadata: file_data.metadata.map(Box::new),
                            sidecar_rating_override: file_data.sidecar.rating_override,
                            sidecar_cull: file_data.sidecar.cull_flag,
                            sidecar_has_edits: file_data.sidecar.has_edits,
                            sidecar_edits: file_data.sidecar.edits,
                            sidecar_gps_override: file_data.sidecar.gps_override,
                            sidecar_group_id: file_data.sidecar.group_id,
                            sidecar_group_cover: file_data.sidecar.group_cover,
                            sidecar_tags: file_data.sidecar.tags,
                            has_gps: file_data.has_gps,
                            sidecar_error: file_data.sidecar.error,
                        })
                        .is_err()
                {
                    return;
                }
            }
            if pending.is_none()
                && responses
                    .send(ThumbResponse::Complete {
                        generation: request.generation,
                    })
                    .is_err()
            {
                return;
            }
        }
    }
}

/// Recursively lists importable files below `folder`. Hidden paths and
/// symlink directories are skipped; an unreadable selected root is
/// surfaced to the UI instead of looking like an empty folder.
#[cfg(test)]
fn list_image_files(folder: &Path) -> Result<Vec<PathBuf>, String> {
    list_files(folder, ListingOptions::import())
}

fn matches_file_filter(path: &Path, options: ListingOptions) -> bool {
    if options.raw_only {
        loader::is_raw_path(path)
    } else if options.images_only {
        loader::is_importable_image(path)
    } else {
        true
    }
}

pub(crate) fn list_files(folder: &Path, options: ListingOptions) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    let mut pending = vec![folder.to_path_buf()];
    let mut root_error = None;
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if directory == folder => {
                root_error = Some(format!("{}: {error}", folder.display()));
                break;
            }
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() && options.include_subfolders {
                // `file_type` does not follow symlinks, so traversal cannot
                // escape the selected tree or enter directory cycles.
                pending.push(path);
            } else if file_type.is_file() && matches_file_filter(&path, options) {
                files.push(path);
            }
        }
    }
    if let Some(error) = root_error {
        return Err(error);
    }
    files.sort();
    Ok(files)
}

#[derive(Default)]
pub(crate) struct SidecarReadSummary {
    pub(crate) rating_override: Option<Option<u8>>,
    pub(crate) cull_flag: Option<sidecar::CullFlag>,
    pub(crate) has_edits: Option<bool>,
    pub(crate) edits: Option<Vec<VirtualEditSummary>>,
    pub(crate) active_edit_id: Option<Uuid>,
    pub(crate) active_edit_is_edited: Option<bool>,
    pub(crate) active_edit_hash: Option<i64>,
    pub(crate) gps_override: Option<Option<sidecar::GpsOverride>>,
    pub(crate) group_id: Option<Option<Uuid>>,
    pub(crate) group_cover: Option<bool>,
    pub(crate) tags: Option<Vec<String>>,
    pub(crate) error: Option<String>,
}

#[derive(Default)]
pub(crate) struct FileThumbData {
    pub(crate) image: Option<ThumbImage>,
    pub(crate) metadata: Option<ImageMetadata>,
    pub(crate) sidecar: SidecarReadSummary,
    pub(crate) has_gps: bool,
}

/// Produces the thumbnail and optional metadata/sidecar summary for one file.
/// Shared by `ThumbWorker` (Import) and `IndexWorker` (Library Index).
pub(crate) fn extract_file_data(path: &Path, include_metadata: bool) -> FileThumbData {
    generate_file_data(path, include_metadata)
}

/// Produces the thumbnail for one file. RAWs read their embedded preview
/// (cheap, no RAW unpack); everything else decodes through the display
/// loader and downscales.
fn generate_file_data(path: &Path, include_metadata: bool) -> FileThumbData {
    if loader::is_raw_path(path) {
        return raw_thumbnail(path, include_metadata);
    }
    if loader::is_display_image_path(path) {
        let Ok(image) = loader::load_display_image_with_metadata(path, include_metadata) else {
            return FileThumbData::default();
        };
        let mut metadata = include_metadata.then_some(image.metadata);
        if let Some(metadata) = metadata.as_mut() {
            loader::apply_filesystem_date_fallback(path, metadata);
        }
        let sidecar = read_sidecar_summary(path, include_metadata);
        let embedded_gps = metadata.as_ref().and_then(|meta| meta.gps);
        let override_ref = sidecar
            .gps_override
            .as_ref()
            .and_then(Option::as_ref);
        let has_gps = sidecar::resolve_effective_gps(embedded_gps, override_ref).is_some();
        let thumbnail = image::RgbImage::from_raw(image.width, image.height, image.rgb8)
            .map(|rgb| downscale(image::DynamicImage::ImageRgb8(rgb)));
        return FileThumbData {
            image: thumbnail,
            metadata,
            sidecar,
            has_gps,
        };
    }
    if include_metadata {
        let mut metadata = ImageMetadata::default();
        loader::apply_filesystem_date_fallback(path, &mut metadata);
        FileThumbData {
            metadata: Some(metadata),
            ..FileThumbData::default()
        }
    } else {
        FileThumbData::default()
    }
}

fn read_sidecar_summary(path: &Path, include_metadata: bool) -> SidecarReadSummary {
    if !include_metadata || !loader::is_importable_image(path) {
        return SidecarReadSummary::default();
    }
    match sidecar::read_for_image(path) {
        Ok((sidecar, exists)) => {
            let (active_id, active_edited, active_hash) = sidecar.active_edit_fingerprint();
            SidecarReadSummary {
                rating_override: Some(sidecar.metadata.rating_override),
                cull_flag: Some(sidecar.metadata.cull_flag),
                has_edits: Some(sidecar.has_edits()),
                edits: exists.then(|| sidecar.edit_summaries()),
                active_edit_id: exists.then_some(active_id),
                active_edit_is_edited: Some(active_edited),
                active_edit_hash: Some(active_hash),
                gps_override: Some(sidecar.metadata.gps_override),
                group_id: Some(sidecar.metadata.group_id),
                group_cover: Some(sidecar.metadata.group_cover),
                tags: Some(sidecar.metadata.tags),
                error: None,
            }
        }
        Err(error) => SidecarReadSummary {
            rating_override: Some(None),
            cull_flag: Some(sidecar::CullFlag::None),
            has_edits: Some(false),
            edits: None,
            active_edit_id: None,
            active_edit_is_edited: Some(false),
            active_edit_hash: Some(0),
            gps_override: Some(None),
            group_id: Some(None),
            group_cover: Some(false),
            tags: Some(Vec::new()),
            error: Some(error.to_string()),
        },
    }
}

/// Thumbnail from a RAW's embedded preview list: JPEG thumbs decode with
/// the image crate, bitmap thumbs (interleaved RGB8) are used directly,
/// anything else yields no preview. Picks the smallest thumb that still
/// fills a cell — decoding a camera's full-size embedded JPEG for every
/// grid cell would dominate generation time.
///
/// Opens via `RawImage::open_file` (`libraw_open_file`) so LibRaw seeks
/// straight to headers and embedded previews without reading the full
/// 10–100 MB RAW pixel payload into RAM.
fn raw_thumbnail(path: &Path, include_metadata: bool) -> FileThumbData {
    let Ok(mut raw) = rsraw::RawImage::open_file(path) else {
        return FileThumbData::default();
    };
    let sidecar = read_sidecar_summary(path, include_metadata);
    let (metadata, has_gps) = if include_metadata {
        // LibRaw already parsed make/model/lens/date/GPS during `open`; the
        // separate EXIF pass over the whole RAW buffer is skipped here (it
        // dominates per-file cost) and stays on the full-decode path only.
        let mut metadata = loader::read_raw_metadata(&raw, ImageMetadata::default()).image;
        loader::apply_filesystem_date_fallback(path, &mut metadata);
        let override_ref = sidecar
            .gps_override
            .as_ref()
            .and_then(Option::as_ref);
        let has_gps = sidecar::resolve_effective_gps(metadata.gps, override_ref).is_some();
        (Some(metadata), has_gps)
    } else {
        (None, false)
    };
    let Ok(thumbs) = raw.extract_thumbs() else {
        return FileThumbData {
            image: None,
            metadata,
            sidecar,
            has_gps,
        };
    };
    let usable: Vec<_> = thumbs
        .into_iter()
        .filter(|thumb| {
            matches!(thumb.format, rsraw::ThumbFormat::Jpeg)
                || (matches!(thumb.format, rsraw::ThumbFormat::Bitmap) && thumb.colors == 3)
        })
        .collect();
    // `Thumbnails` sorts by height ascending; prefer a crisp-enough small
    // one, else fall back to the largest.
    let Some(pick) = usable
        .iter()
        .find(|thumb| thumb.height >= THUMB_MAX_DIM || thumb.width >= THUMB_MAX_DIM)
        .or_else(|| usable.last())
    else {
        return FileThumbData {
            image: None,
            metadata,
            sidecar,
            has_gps,
        };
    };

    let thumbnail = match pick.format {
        rsraw::ThumbFormat::Jpeg => image::load_from_memory(&pick.data).ok().map(downscale),
        rsraw::ThumbFormat::Bitmap => {
            image::RgbImage::from_raw(pick.width, pick.height, pick.data.clone())
                .map(|rgb| downscale(image::DynamicImage::ImageRgb8(rgb)))
        }
        _ => None,
    };
    FileThumbData {
        image: thumbnail,
        metadata,
        sidecar,
        has_gps,
    }
}

/// Fast box/area downscaler for already-rendered sRGB 8-bit buffers to fit
/// within `THUMB_MAX_DIM` (`<=256 px` long edge, aspect preserved, never
/// upscales). Used by Develop preview capture and `EditThumbWorker`.
pub fn downscale_rgb8_to_thumb(rgb8: &[u8], size: [usize; 2]) -> Option<ThumbImage> {
    let [src_w, src_h] = size;
    if src_w == 0 || src_h == 0 || rgb8.len() < src_w.saturating_mul(src_h).saturating_mul(3) {
        return None;
    }
    let max_dim = THUMB_MAX_DIM as usize;
    if src_w.max(src_h) <= max_dim {
        return Some(ThumbImage {
            rgb8: rgb8[..src_w * src_h * 3].to_vec(),
            size: [src_w, src_h],
        });
    }
    let (dst_w, dst_h) = if src_w >= src_h {
        let h = ((src_h * max_dim) as f64 / src_w as f64).round().max(1.0) as usize;
        (max_dim, h)
    } else {
        let w = ((src_w * max_dim) as f64 / src_h as f64).round().max(1.0) as usize;
        (w, max_dim)
    };
    let mut out = vec![0u8; dst_w * dst_h * 3];
    for dy in 0..dst_h {
        let y0 = dy * src_h / dst_h;
        let y1 = ((dy + 1) * src_h / dst_h).max(y0 + 1).min(src_h);
        for dx in 0..dst_w {
            let x0 = dx * src_w / dst_w;
            let x1 = ((dx + 1) * src_w / dst_w).max(x0 + 1).min(src_w);
            let mut sum_r = 0u64;
            let mut sum_g = 0u64;
            let mut sum_b = 0u64;
            let count = ((y1 - y0) * (x1 - x0)) as u64;
            for sy in y0..y1 {
                let row = sy * src_w * 3;
                for sx in x0..x1 {
                    let idx = row + sx * 3;
                    sum_r += u64::from(rgb8[idx]);
                    sum_g += u64::from(rgb8[idx + 1]);
                    sum_b += u64::from(rgb8[idx + 2]);
                }
            }
            let dst_idx = (dy * dst_w + dx) * 3;
            out[dst_idx] = ((sum_r + count / 2) / count) as u8;
            out[dst_idx + 1] = ((sum_g + count / 2) / count) as u8;
            out[dst_idx + 2] = ((sum_b + count / 2) / count) as u8;
        }
    }
    Some(ThumbImage {
        rgb8: out,
        size: [dst_w, dst_h],
    })
}

/// Downscales to fit within `THUMB_MAX_DIM` (aspect preserved, never
/// upscaled — `DynamicImage::thumbnail` would enlarge small inputs) and
/// returns sRGB 8-bit rows.
fn downscale(dynamic: image::DynamicImage) -> ThumbImage {
    let (width, height) = (dynamic.width(), dynamic.height());
    let scale = (f64::from(THUMB_MAX_DIM) / f64::from(width.max(height))).min(1.0);
    let target_width = ((f64::from(width) * scale) as u32).max(1);
    let target_height = ((f64::from(height) * scale) as u32).max(1);
    let rgb = dynamic.thumbnail(target_width, target_height).to_rgb8();
    let size = [rgb.width() as usize, rgb.height() as usize];
    ThumbImage {
        rgb8: rgb.into_raw(),
        size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fresh_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lowlab-thumbs-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|error| panic!("test setup failed: {error}"));
        dir
    }

    #[test]
    fn listing_filters_images_and_respects_recursion() {
        let dir = fresh_dir("list");
        fs::create_dir_all(dir.join("sub/deeper")).unwrap();
        fs::create_dir_all(dir.join(".hidden")).unwrap();
        for name in [
            "a.nef",
            "b.JPG",
            "c.png",
            "notes.txt",
            ".quiet.jpg",
            "sub/d.nef",
            "sub/other.txt",
            "sub/deeper/e.arw",
            ".hidden/f.jpg",
        ] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let external = fresh_dir("outside-list");
            fs::write(external.join("outside.nef"), b"x").unwrap();
            symlink(&external, dir.join("linked-directory")).unwrap();
            // Kept alive until after the listing assertions.
            assert!(external.exists());
        }

        let files = list_image_files(&dir).unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["a.nef", "b.JPG", "c.png", "d.nef", "e.arw"],
            "include nested folders, skip hidden and unsupported files"
        );
        assert!(files.iter().all(|path| path.starts_with(&dir)));
        assert!(files
            .iter()
            .all(|path| !path.to_string_lossy().contains("linked-directory")));

        let direct_files = list_files(
            &dir,
            ListingOptions {
                include_subfolders: false,
                images_only: true,
                raw_only: false,
                include_metadata: false,
                compute_fingerprints: false,
            },
        )
        .unwrap();
        assert_eq!(direct_files.len(), 3);

        let direct_raw_files = list_files(&dir, ListingOptions::import_with(false, true)).unwrap();
        let direct_raw_names: Vec<String> = direct_raw_files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(direct_raw_names, vec!["a.nef"]);

        let recursive_raw_files =
            list_files(&dir, ListingOptions::import_with(true, true)).unwrap();
        let recursive_raw_names: Vec<String> = recursive_raw_files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(recursive_raw_names, vec!["a.nef", "d.nef", "e.arw"]);

        let all_files = list_files(
            &dir,
            ListingOptions {
                include_subfolders: false,
                images_only: false,
                raw_only: false,
                include_metadata: false,
                compute_fingerprints: false,
            },
        )
        .unwrap();
        assert_eq!(all_files.len(), 4);
        assert!(all_files.iter().any(|path| path.ends_with("notes.txt")));

        let _ = fs::remove_dir_all(&dir);
        #[cfg(unix)]
        let _ = fs::remove_dir_all(
            std::env::temp_dir().join(format!("lowlab-thumbs-outside-list-{}", std::process::id())),
        );
    }

    #[test]
    fn worker_reports_listings_and_a_display_thumbnail() {
        let dir = fresh_dir("worker");
        let png = dir.join("pic.png");
        image::RgbImage::from_pixel(64, 32, image::Rgb([255u8, 0, 0]))
            .save_with_format(&png, image::ImageFormat::Png)
            .unwrap();

        let worker = ThumbWorker::spawn().unwrap();
        worker.request(dir.clone(), 1);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut saw_listing = false;
        let mut saw_thumb = false;
        let mut saw_complete = false;
        while !(saw_listing && saw_thumb && saw_complete) {
            for response in worker.drain_responses() {
                match response {
                    ThumbResponse::Listing {
                        generation,
                        folder,
                        files,
                        missing_files,
                        error,
                    } => {
                        assert_eq!(generation, 1);
                        assert_eq!(folder, Some(dir.clone()));
                        assert_eq!(files, vec![png.clone()]);
                        assert!(missing_files.is_empty());
                        assert_eq!(error, None);
                        saw_listing = true;
                    }
                    ThumbResponse::Thumb {
                        generation,
                        path,
                        image,
                        ..
                    } => {
                        assert_eq!(generation, 1);
                        assert_eq!(path, png);
                        let thumb = image.expect("PNG must produce a thumbnail");
                        assert_eq!(thumb.size, [64, 32], "aspect preserved");
                        assert_eq!(thumb.rgb8.len(), 64 * 32 * 3);
                        saw_thumb = true;
                    }
                    ThumbResponse::Complete { generation } => {
                        assert_eq!(generation, 1);
                        saw_complete = true;
                    }
                    ThumbResponse::Metadata { .. } => {
                        panic!("import options must not request metadata");
                    }
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not respond in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_streams_the_thumbnail_before_metadata() {
        let dir = fresh_dir("worker-metadata");
        let png = dir.join("pic.png");
        image::RgbImage::from_pixel(8, 8, image::Rgb([0u8, 128, 0]))
            .save_with_format(&png, image::ImageFormat::Png)
            .unwrap();

        let worker = ThumbWorker::spawn().unwrap();
        worker.request_with_options(
            dir.clone(),
            7,
            ListingOptions {
                include_subfolders: true,
                images_only: true,
                raw_only: false,
                include_metadata: true,
                compute_fingerprints: false,
            },
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut order = Vec::new();
        let mut saw_complete = false;
        while !saw_complete {
            for response in worker.drain_responses() {
                match response {
                    ThumbResponse::Thumb {
                        generation, path, ..
                    } => {
                        assert_eq!(generation, 7);
                        assert_eq!(path, png);
                        order.push("thumb");
                    }
                    ThumbResponse::Metadata {
                        generation, path, ..
                    } => {
                        assert_eq!(generation, 7);
                        assert_eq!(path, png);
                        order.push("metadata");
                    }
                    ThumbResponse::Complete { generation } => {
                        assert_eq!(generation, 7);
                        saw_complete = true;
                    }
                    ThumbResponse::Listing { .. } => {}
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not respond in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        assert_eq!(
            order,
            vec!["thumb", "metadata"],
            "the thumbnail must be emitted before its metadata"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_handles_explicit_file_lists_filtering_missing_and_non_images() {
        let dir = fresh_dir("worker-files");
        let png = dir.join("pic.png");
        let txt = dir.join("note.txt");
        let missing = dir.join("missing.png");
        image::RgbImage::from_pixel(16, 12, image::Rgb([10u8, 20, 30]))
            .save_with_format(&png, image::ImageFormat::Png)
            .unwrap();
        fs::write(&txt, b"notes").unwrap();

        let missing_expected = missing.clone();
        let worker = ThumbWorker::spawn().unwrap();
        worker.request_files(
            vec![png.clone(), txt.clone(), missing],
            3,
            ListingOptions {
                include_subfolders: false,
                images_only: true,
                raw_only: false,
                include_metadata: true,
                compute_fingerprints: false,
            },
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut saw_listing = false;
        let mut saw_thumb = false;
        let mut saw_metadata = false;
        let mut saw_complete = false;
        while !saw_complete {
            for response in worker.drain_responses() {
                match response {
                    ThumbResponse::Listing {
                        generation,
                        folder,
                        files,
                        missing_files,
                        error,
                    } => {
                        assert_eq!(generation, 3);
                        assert_eq!(folder, None);
                        assert_eq!(files, vec![png.clone()]);
                        assert_eq!(missing_files, vec![missing_expected.clone()]);
                        assert_eq!(error, None);
                        saw_listing = true;
                    }
                    ThumbResponse::Thumb {
                        generation,
                        path,
                        image,
                        ..
                    } => {
                        assert_eq!(generation, 3);
                        assert_eq!(path, png);
                        assert!(image.is_some());
                        saw_thumb = true;
                    }
                    ThumbResponse::Metadata {
                        generation,
                        path,
                        metadata,
                        ..
                    } => {
                        assert_eq!(generation, 3);
                        assert_eq!(path, png);
                        assert!(metadata.is_some());
                        saw_metadata = true;
                    }
                    ThumbResponse::Complete { generation } => {
                        assert_eq!(generation, 3);
                        saw_complete = true;
                    }
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not respond in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        assert!(saw_listing && saw_thumb && saw_metadata);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn listing_reports_an_unreadable_or_missing_root() {
        let missing = std::env::temp_dir().join(format!(
            "lowlab-thumbs-missing-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        assert!(list_image_files(&missing).is_err());
    }

    #[test]
    fn worker_reports_sidecar_has_edits_and_gps_readiness_hooks() {
        let dir = fresh_dir("worker-readiness");
        let unedited = dir.join("a_unedited.png");
        let edited = dir.join("b_edited.png");
        for path in [&unedited, &edited] {
            image::RgbImage::from_pixel(8, 8, image::Rgb([40u8, 80, 120]))
                .save_with_format(path, image::ImageFormat::Png)
                .unwrap();
        }
        // Cull flag & rating alone should NOT set has_edits = true; GPS
        // override sets has_gps = true without marking Develop as edited.
        let mut flag_only = sidecar::ImageSidecar::new();
        flag_only.set_cull_flag(sidecar::CullFlag::Green);
        flag_only.set_rating_override(Some(4)).unwrap();
        flag_only
            .set_gps_override(Some(sidecar::GpsOverride::Set {
                latitude: 48.2,
                longitude: 16.3,
                altitude: None,
            }))
            .unwrap();
        sidecar::write_sidecar(&sidecar::sidecar_path(&unedited), &flag_only).unwrap();

        let mut with_edit = sidecar::ImageSidecar::new();
        with_edit
            .active_edit_mut()
            .unwrap()
            .adjustments
            .normalization
            .exposure_ev = 0.8;
        sidecar::write_sidecar(&sidecar::sidecar_path(&edited), &with_edit).unwrap();

        let worker = ThumbWorker::spawn().unwrap();
        worker.request_with_options(
            dir.clone(),
            9,
            ListingOptions {
                include_subfolders: false,
                images_only: true,
                raw_only: false,
                include_metadata: true,
                compute_fingerprints: false,
            },
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut seen = std::collections::HashMap::new();
        let mut saw_complete = false;
        while !saw_complete {
            for response in worker.drain_responses() {
                match response {
                    ThumbResponse::Metadata {
                        generation,
                        path,
                        sidecar_cull,
                        sidecar_has_edits,
                        has_gps,
                        ..
                    } => {
                        assert_eq!(generation, 9);
                        seen.insert(path, (sidecar_cull, sidecar_has_edits, has_gps));
                    }
                    ThumbResponse::Complete { generation } => {
                        assert_eq!(generation, 9);
                        saw_complete = true;
                    }
                    _ => {}
                }
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        assert_eq!(
            seen.get(&unedited),
            Some(&(Some(sidecar::CullFlag::Green), Some(false), true))
        );
        assert_eq!(
            seen.get(&edited),
            Some(&(Some(sidecar::CullFlag::None), Some(true), false))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "needs the local Nikon NEF sample used by loader smoke tests"]
    fn raw_thumbnail_scan_exposes_nikon_lens_metadata() {
        let path = Path::new("/home/gerry/Pictures/Photography/GE0_4785.NEF");
        let data = raw_thumbnail(path, true);
        assert!(data.image.is_some(), "NEF should have an embedded preview");
        let metadata = data.metadata.expect("LibRaw should parse the NEF metadata");
        assert_eq!(metadata.make, "Nikon");
        assert_eq!(metadata.lens_name, "Sigma 150-600mm F5-6.3 DG OS HSM | C");
        assert!(metadata.captured_at.is_some());
    }

    #[test]
    fn downscale_rgb8_to_thumb_respects_max_dim_aspect_and_no_upscale() {
        // Small input never upscales.
        let small = vec![120u8; 64 * 32 * 3];
        let out_small = downscale_rgb8_to_thumb(&small, [64, 32]).unwrap();
        assert_eq!(out_small.size, [64, 32]);
        assert_eq!(out_small.rgb8.len(), 64 * 32 * 3);

        // Landscape input caps long edge at THUMB_MAX_DIM preserving 2:1 aspect.
        let large = vec![200u8; 1024 * 512 * 3];
        let out_large = downscale_rgb8_to_thumb(&large, [1024, 512]).unwrap();
        assert_eq!(out_large.size, [256, 128]);
        assert!(out_large.rgb8.iter().all(|&v| v == 200));

        // Portrait input caps height at THUMB_MAX_DIM.
        let portrait = vec![90u8; 400 * 800 * 3];
        let out_port = downscale_rgb8_to_thumb(&portrait, [400, 800]).unwrap();
        assert_eq!(out_port.size, [128, 256]);
        assert!(out_port.rgb8.iter().all(|&v| v == 90));

        // Invalid dimensions / truncated buffer return None.
        assert!(downscale_rgb8_to_thumb(&[], [0, 10]).is_none());
        assert!(downscale_rgb8_to_thumb(&[0u8; 10], [10, 10]).is_none());
    }
}
