//! Folder-backed Library browser. Directory scans, metadata reads, and
//! thumbnail generation are handled by the background thumbnail worker.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use eframe::egui;

use crate::core::gps::GpsCoordinates;
use crate::core::loader::{self, ImageMetadata};
use crate::core::settings::LibrarySort;
use crate::core::sidecar::{self, CullFlag, GpsOverride};
use crate::core::thumb_worker::{ListingOptions, ThumbResponse, ThumbWorker};
use crate::ui::icons;
use crate::ui::working_set_chip::WorkingSetSummary;

const MIN_CELL_EDGE: f32 = 148.0;
const MAX_CELL_EDGE: f32 = 210.0;
const LABEL_HEIGHT: f32 = 34.0;

#[derive(Default)]
enum ListingState {
    #[default]
    NoFolder,
    Loading,
    Ready,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortBy {
    Date,
    Rating,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CullFlagFilter {
    #[default]
    Any,
    Unflagged,
    Green,
    Yellow,
    Red,
    GreenOrYellow,
}

impl CullFlagFilter {
    pub const ALL: [Self; 6] = [
        Self::Any,
        Self::Unflagged,
        Self::Green,
        Self::Yellow,
        Self::Red,
        Self::GreenOrYellow,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Any => "Any",
            Self::Unflagged => "Unflagged",
            Self::Green => "Green",
            Self::Yellow => "Yellow",
            Self::Red => "Red",
            Self::GreenOrYellow => "Green + Yellow",
        }
    }

    pub fn matches(self, flag: Option<CullFlag>) -> bool {
        match self {
            Self::Any => true,
            Self::Unflagged => flag == Some(CullFlag::None),
            Self::Green => flag == Some(CullFlag::Green),
            Self::Yellow => flag == Some(CullFlag::Yellow),
            Self::Red => flag == Some(CullFlag::Red),
            Self::GreenOrYellow => matches!(flag, Some(CullFlag::Green | CullFlag::Yellow)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EditedFilter {
    #[default]
    Any,
    Edited,
    Unedited,
}

impl EditedFilter {
    pub const ALL: [Self; 3] = [Self::Any, Self::Edited, Self::Unedited];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Any => "Any",
            Self::Edited => "Edited",
            Self::Unedited => "Unedited",
        }
    }

    pub fn matches(self, has_edits: Option<bool>) -> bool {
        match self {
            Self::Any => true,
            Self::Edited => has_edits == Some(true),
            Self::Unedited => has_edits == Some(false),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GpsFilter {
    #[default]
    Any,
    Tagged,
    Untagged,
}

impl GpsFilter {
    pub const ALL: [Self; 3] = [Self::Any, Self::Tagged, Self::Untagged];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Any => "Any",
            Self::Tagged => "Tagged",
            Self::Untagged => "Untagged",
        }
    }

    pub fn matches(self, has_gps: Option<bool>) -> bool {
        match self {
            Self::Any => true,
            Self::Tagged => has_gps == Some(true),
            Self::Untagged => has_gps == Some(false),
        }
    }
}

/// Source-level shoot readiness counts computed purely from EXIF and sidecar
/// data over the whole active Library Source (never narrowed by filters).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadinessCounts {
    pub total_images: usize,
    pub scanned: usize,
    pub unflagged: usize,
    pub green: usize,
    pub yellow: usize,
    pub red: usize,
    pub edited: usize,
    pub with_gps: usize,
}

/// Adaptive suggested next workflow action shown on the right of the
/// Readiness Strip (ADR-0002).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadinessNextAction {
    CullUnflagged { count: usize },
    Develop,
    ExportEdited { count: usize },
}

pub fn suggested_next_action(counts: &ReadinessCounts) -> Option<ReadinessNextAction> {
    if counts.total_images == 0 {
        return None;
    }
    if counts.unflagged > 0 {
        Some(ReadinessNextAction::CullUnflagged {
            count: counts.unflagged,
        })
    } else if counts.edited == 0 {
        Some(ReadinessNextAction::Develop)
    } else {
        Some(ReadinessNextAction::ExportEdited {
            count: counts.edited,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum LibrarySource {
    #[default]
    None,
    Folder(PathBuf),
    RecentImports(Vec<PathBuf>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum LibraryAction {
    SelectFile(PathBuf),
    OpenFile(PathBuf),
    EnterCullUnflagged,
    EnterDevelop,
    EnterExport,
}

/// Borrowed snapshot returned by [`LibraryState::filmstrip_items`].
pub struct FilmstripItems<'a> {
    pub files: &'a [PathBuf],
    pub thumbs: &'a HashMap<PathBuf, Option<egui::TextureHandle>>,
    pub has_gps: &'a HashMap<PathBuf, bool>,
}

/// Summary of state changes drained during one `LibraryState::poll` call so
/// embedded stages (`Cull`, `Export`) can sync freshly scanned sidecar state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LibraryPollOutcome {
    pub listing_changed: bool,
    pub cull_flags_changed: bool,
    pub edits_changed: bool,
    pub gps_changed: bool,
}

pub struct LibraryState {
    worker: Option<ThumbWorker>,
    source: LibrarySource,
    generation: u64,
    status: ListingState,
    metadata_complete: bool,
    files: Vec<PathBuf>,
    metadata: HashMap<PathBuf, ImageMetadata>,
    sidecar_rating_overrides: HashMap<PathBuf, Option<u8>>,
    sidecar_cull_overrides: HashMap<PathBuf, CullFlag>,
    sidecar_has_edits: HashMap<PathBuf, bool>,
    sidecar_gps_overrides: HashMap<PathBuf, Option<GpsOverride>>,
    has_gps: HashMap<PathBuf, bool>,
    sidecar_errors: HashMap<PathBuf, String>,
    thumbs: HashMap<PathBuf, Option<egui::TextureHandle>>,
    pending_deletes: HashSet<PathBuf>,
    visible_files: Vec<PathBuf>,
    files_dirty: bool,
    camera_choices: BTreeSet<String>,
    lens_choices: BTreeSet<String>,
    include_subfolders: bool,
    separate_by_folder: bool,
    show_only_images: bool,
    sort_by: SortBy,
    cull_filter: CullFlagFilter,
    edited_filter: EditedFilter,
    gps_filter: GpsFilter,
    camera_filter: Option<String>,
    lens_filter: Option<String>,
    minimum_rating: Option<u8>,
}

impl LibraryState {
    pub fn new(
        include_subfolders: bool,
        separate_by_folder: bool,
        show_only_images: bool,
        sort_by: LibrarySort,
    ) -> Self {
        let worker = match ThumbWorker::spawn() {
            Ok(worker) => Some(worker),
            Err(error) => {
                eprintln!("[lowlab] Library thumbnails unavailable: {error}");
                None
            }
        };
        Self {
            worker,
            source: LibrarySource::None,
            generation: 0,
            status: ListingState::NoFolder,
            metadata_complete: true,
            files: Vec::new(),
            metadata: HashMap::new(),
            sidecar_rating_overrides: HashMap::new(),
            sidecar_cull_overrides: HashMap::new(),
            sidecar_has_edits: HashMap::new(),
            sidecar_gps_overrides: HashMap::new(),
            has_gps: HashMap::new(),
            sidecar_errors: HashMap::new(),
            thumbs: HashMap::new(),
            pending_deletes: HashSet::new(),
            visible_files: Vec::new(),
            files_dirty: false,
            camera_choices: BTreeSet::new(),
            lens_choices: BTreeSet::new(),
            include_subfolders,
            separate_by_folder,
            show_only_images,
            sort_by: match sort_by {
                LibrarySort::CaptureDate => SortBy::Date,
                LibrarySort::Rating => SortBy::Rating,
            },
            cull_filter: CullFlagFilter::Any,
            edited_filter: EditedFilter::Any,
            gps_filter: GpsFilter::Any,
            camera_filter: None,
            lens_filter: None,
            minimum_rating: None,
        }
    }

    pub fn request_folder(&mut self, folder: PathBuf) {
        self.source = LibrarySource::Folder(folder);
        self.request_listing();
    }

    pub fn request_recent_imports(&mut self, files: Vec<PathBuf>) {
        self.source = LibrarySource::RecentImports(files);
        self.request_listing();
    }

    pub fn is_recent_imports(&self) -> bool {
        matches!(self.source, LibrarySource::RecentImports(_))
    }

    pub fn has_source(&self) -> bool {
        !matches!(self.source, LibrarySource::None)
    }

    pub fn cull_filter(&self) -> CullFlagFilter {
        self.cull_filter
    }

    pub fn clear_cull_filter(&mut self) {
        if self.cull_filter != CullFlagFilter::Any {
            self.cull_filter = CullFlagFilter::Any;
            self.files_dirty = true;
        }
    }

    pub fn has_any_images(&self) -> bool {
        self.files
            .iter()
            .any(|path| loader::is_importable_image(path))
    }

    pub fn thumbs(&self) -> &HashMap<PathBuf, Option<egui::TextureHandle>> {
        &self.thumbs
    }

    pub fn pending_deletes_snapshot(&self) -> HashSet<PathBuf> {
        self.pending_deletes.clone()
    }

    pub fn mark_pending_delete(&mut self, path: PathBuf) -> bool {
        self.pending_deletes.insert(path)
    }

    pub fn has_active_filters(&self) -> bool {
        self.cull_filter != CullFlagFilter::Any
            || self.edited_filter != EditedFilter::Any
            || self.gps_filter != GpsFilter::Any
            || self.camera_filter.is_some()
            || self.lens_filter.is_some()
            || self.minimum_rating.is_some()
    }

    pub fn clear_filters(&mut self) {
        if self.has_active_filters() {
            self.cull_filter = CullFlagFilter::Any;
            self.edited_filter = EditedFilter::Any;
            self.gps_filter = GpsFilter::Any;
            self.camera_filter = None;
            self.lens_filter = None;
            self.minimum_rating = None;
            self.files_dirty = true;
        }
    }

    /// Applies `Flag: Unflagged` cleanly (clearing competing filters so the
    /// resulting Working Set matches the Readiness Strip's unflagged count).
    pub fn apply_unflagged_cull_filter(&mut self) {
        self.cull_filter = CullFlagFilter::Unflagged;
        self.edited_filter = EditedFilter::Any;
        self.gps_filter = GpsFilter::Any;
        self.camera_filter = None;
        self.lens_filter = None;
        self.minimum_rating = None;
        self.visible_files = self.filtered_sorted_files();
        self.files_dirty = false;
    }

    fn filter_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.cull_filter != CullFlagFilter::Any {
            parts.push(self.cull_filter.label().to_string());
        }
        if self.edited_filter != EditedFilter::Any {
            parts.push(self.edited_filter.label().to_string());
        }
        if self.gps_filter != GpsFilter::Any {
            parts.push(format!("GPS: {}", self.gps_filter.label()));
        }
        if let Some(camera) = self.camera_filter.as_deref() {
            parts.push(camera.to_string());
        }
        if let Some(lens) = self.lens_filter.as_deref() {
            parts.push(lens.to_string());
        }
        if let Some(min_rating) = self.minimum_rating {
            parts.push(format!("{min_rating}+★"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    fn ensure_visible_fresh(&mut self) {
        if self.files_dirty {
            self.visible_files = self.filtered_sorted_files();
            self.files_dirty = false;
        }
    }

    /// Ordered list of importable images currently in the Working Set.
    pub fn working_set_images(&mut self) -> Vec<PathBuf> {
        self.ensure_visible_fresh();
        self.visible_files
            .iter()
            .filter(|path| loader::is_importable_image(path))
            .cloned()
            .collect()
    }

    /// 0-based index of `path` within the ordered Working Set images, if present.
    pub fn working_set_index(&mut self, path: &Path) -> Option<usize> {
        self.ensure_visible_fresh();
        self.visible_files
            .iter()
            .filter(|candidate| loader::is_importable_image(candidate))
            .position(|candidate| candidate.as_path() == path)
    }

    /// Next importable image in the Working Set after `current`.
    /// When `current` left the Working Set mid-edit (e.g., editing a photo
    /// while `Edited: Unedited` is active), `fallback_index` selects the next
    /// remaining photo at that slot so Step 5 `[ Next photo → ]` stays fluid.
    pub fn next_working_set_image(
        &mut self,
        current: &Path,
        fallback_index: Option<usize>,
    ) -> Option<PathBuf> {
        let images = self.working_set_images();
        if let Some(pos) = images.iter().position(|path| path.as_path() == current) {
            return images.get(pos + 1).cloned();
        }
        let fallback = fallback_index?;
        images
            .get(fallback)
            .filter(|path| path.as_path() != current)
            .cloned()
    }

    /// Snapshot of the current Library Source, filters, and counts for the
    /// reusable Working Set chip and empty-Working-Set recovery screens.
    pub fn working_set_summary(&mut self) -> WorkingSetSummary {
        self.ensure_visible_fresh();
        let (source_label, source_tooltip, is_recent_imports) = match &self.source {
            LibrarySource::None => (None, None, false),
            LibrarySource::Folder(folder) => {
                let label = folder
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| folder.display().to_string());
                (Some(label), Some(folder.display().to_string()), false)
            }
            LibrarySource::RecentImports(_) => (
                Some("Recently Imported".to_string()),
                Some("Files imported in the last 24 hours".to_string()),
                true,
            ),
        };
        let total_count = self
            .files
            .iter()
            .filter(|path| loader::is_importable_image(path))
            .count();
        let visible_count = self
            .visible_files
            .iter()
            .filter(|path| loader::is_importable_image(path))
            .count();
        let is_loading = matches!(self.status, ListingState::Loading)
            || (!self.metadata_complete && visible_count == 0 && self.has_active_filters());

        WorkingSetSummary {
            source_label,
            source_tooltip,
            filter_summary: self.filter_summary(),
            visible_count,
            total_count,
            is_loading,
            is_recent_imports,
        }
    }

    /// Source-level readiness counts across all importable images in the
    /// active Library Source (never narrowed by active filters).
    pub fn readiness_counts(&self) -> ReadinessCounts {
        let mut counts = ReadinessCounts::default();
        for path in &self.files {
            if !loader::is_importable_image(path) {
                continue;
            }
            counts.total_images += 1;
            if let Some(flag) = self.sidecar_cull_overrides.get(path).copied() {
                counts.scanned += 1;
                match flag {
                    CullFlag::None => counts.unflagged += 1,
                    CullFlag::Green => counts.green += 1,
                    CullFlag::Yellow => counts.yellow += 1,
                    CullFlag::Red => counts.red += 1,
                }
            }
            if self.sidecar_has_edits.get(path).copied() == Some(true) {
                counts.edited += 1;
            }
            if self.has_gps.get(path).copied() == Some(true) {
                counts.with_gps += 1;
            }
        }
        counts
    }

    pub fn folder(&self) -> Option<&Path> {
        match &self.source {
            LibrarySource::Folder(folder) => Some(folder.as_path()),
            LibrarySource::None | LibrarySource::RecentImports(_) => None,
        }
    }

    /// Ensures the Library listing covers `file` (e.g. when opening a photo
    /// via CLI or directly from the folder tree without first clicking its
    /// folder), so the Develop filmstrip always shows its siblings.
    pub fn ensure_folder_for_file(&mut self, file: &Path) {
        let Some(parent) = file.parent() else {
            return;
        };
        let covered = match &self.source {
            LibrarySource::None => false,
            LibrarySource::Folder(folder) => {
                if self.include_subfolders {
                    file.starts_with(folder)
                } else {
                    parent == folder
                }
            }
            LibrarySource::RecentImports(requested) => {
                requested.iter().any(|path| path == file)
                    || self.files.iter().any(|path| path == file)
            }
        };
        if !covered {
            self.request_folder(parent.to_path_buf());
        }
    }

    /// Returns the sorted/filtered files, thumbnail textures, and effective GPS
    /// presence map for the Develop filmstrip, refreshing the visible list if
    /// pending metadata or rating updates marked it dirty.
    pub fn filmstrip_items(&mut self) -> FilmstripItems<'_> {
        if self.files_dirty {
            self.visible_files = self.filtered_sorted_files();
            self.files_dirty = false;
        }
        FilmstripItems {
            files: &self.visible_files,
            thumbs: &self.thumbs,
            has_gps: &self.has_gps,
        }
    }

    pub fn all_metadata(&self) -> &HashMap<PathBuf, ImageMetadata> {
        &self.metadata
    }

    pub fn all_gps_overrides(&self) -> &HashMap<PathBuf, Option<GpsOverride>> {
        &self.sidecar_gps_overrides
    }

    pub fn apply_sidecar_gps(&mut self, path: &Path, gps_override: Option<GpsOverride>) {
        let embedded = self.metadata.get(path).and_then(|m| m.gps);
        let effective_has_gps =
            sidecar::resolve_effective_gps(embedded, gps_override.as_ref()).is_some();
        self.sidecar_gps_overrides
            .insert(path.to_path_buf(), gps_override);
        let prev = self.has_gps.insert(path.to_path_buf(), effective_has_gps);
        if prev != Some(effective_has_gps) && self.gps_filter != GpsFilter::Any {
            self.files_dirty = true;
        }
    }

    pub fn effective_gps(&self, path: &Path) -> Option<(GpsCoordinates, bool)> {
        let embedded = self.metadata.get(path).and_then(|m| m.gps);
        let override_ = self.sidecar_gps_overrides.get(path).and_then(Option::as_ref);
        let coords = sidecar::resolve_effective_gps(embedded, override_)?;
        let is_override = matches!(override_, Some(GpsOverride::Set { .. }));
        Some((coords, is_override))
    }

    pub fn has_effective_gps(&self, path: &Path) -> bool {
        self.has_gps.get(path).copied().unwrap_or(false)
    }

    pub fn snapshot_gps_overrides_for(
        &self,
        paths: &[PathBuf],
    ) -> HashMap<PathBuf, Option<GpsOverride>> {
        let mut out = HashMap::new();
        for path in paths {
            if let Some(override_) = self.sidecar_gps_overrides.get(path) {
                out.insert(path.clone(), override_.clone());
            }
        }
        out
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.status, ListingState::Loading)
    }

    pub fn is_metadata_complete(&self) -> bool {
        self.metadata_complete
    }

    pub fn persistent_settings(&self) -> (bool, bool, bool, LibrarySort) {
        (
            self.include_subfolders,
            self.separate_by_folder,
            self.show_only_images,
            match self.sort_by {
                SortBy::Date => LibrarySort::CaptureDate,
                SortBy::Rating => LibrarySort::Rating,
            },
        )
    }

    pub fn image_metadata(&self, path: &Path) -> Option<&ImageMetadata> {
        self.metadata.get(path)
    }

    pub fn apply_sidecar_rating(&mut self, path: &Path, rating_override: Option<u8>) {
        self.sidecar_rating_overrides
            .insert(path.to_path_buf(), rating_override);
        self.files_dirty = true;
    }

    pub fn apply_sidecar_cull(&mut self, path: &Path, flag: CullFlag) {
        self.sidecar_cull_overrides.insert(path.to_path_buf(), flag);
        self.files_dirty = true;
    }

    pub fn apply_sidecar_edited(&mut self, path: &Path, has_edits: bool) {
        let previous = self.sidecar_has_edits.insert(path.to_path_buf(), has_edits);
        if previous != Some(has_edits) {
            self.files_dirty = true;
        }
    }

    pub fn cull_flag(&self, path: &Path) -> CullFlag {
        self.sidecar_cull_overrides
            .get(path)
            .copied()
            .unwrap_or(CullFlag::None)
    }

    pub fn is_edited(&self, path: &Path) -> bool {
        self.sidecar_has_edits.get(path).copied() == Some(true)
    }

    /// Subset of the active Working Set whose sidecars currently record edits.
    pub fn working_set_edited_paths(&mut self) -> HashSet<PathBuf> {
        self.ensure_visible_fresh();
        self.visible_files
            .iter()
            .filter(|path| loader::is_importable_image(path) && self.is_edited(path))
            .cloned()
            .collect()
    }

    #[allow(dead_code)]
    pub fn thumb_texture(&self, path: &Path) -> Option<egui::TextureHandle> {
        self.thumbs.get(path).and_then(Clone::clone)
    }

    /// Drains pending thumbnail and metadata responses, reporting which
    /// Working Set facets updated so embedded stages can stay in sync.
    pub fn poll(&mut self, ctx: &egui::Context) -> LibraryPollOutcome {
        let Some(worker) = self.worker.as_ref() else {
            return LibraryPollOutcome::default();
        };
        let responses = worker.drain_responses();
        let changed = !responses.is_empty();
        let mut outcome = LibraryPollOutcome::default();
        for response in responses {
            match response {
                ThumbResponse::Listing {
                    generation,
                    folder,
                    files,
                    error,
                } if generation == self.generation && self.matches_listing_folder(folder.as_deref()) =>
                {
                    self.files = files;
                    self.files_dirty = true;
                    self.metadata_complete = false;
                    self.status = match error {
                        Some(error) => ListingState::Failed(error),
                        None => ListingState::Ready,
                    };
                    outcome.listing_changed = true;
                }
                ThumbResponse::Thumb {
                    generation,
                    path,
                    image,
                } if generation == self.generation => {
                    self.thumbs.entry(path.clone()).or_insert_with(|| {
                        image.map(|image| {
                            ctx.load_texture(
                                format!("lowlab-library-thumb:{}", path.display()),
                                egui::ColorImage::from_rgb(image.size, &image.rgb8),
                                egui::TextureOptions::LINEAR,
                            )
                        })
                    });
                }
                ThumbResponse::Metadata {
                    generation,
                    path,
                    metadata,
                    sidecar_rating_override,
                    sidecar_cull,
                    sidecar_has_edits,
                    sidecar_gps_override,
                    has_gps,
                    sidecar_error,
                } if generation == self.generation => {
                    if let Some(metadata) = metadata {
                        let camera = joined_metadata(&metadata.make, &metadata.model);
                        let lens = joined_metadata(&metadata.lens_make, &metadata.lens_name);
                        if !camera.is_empty() {
                            self.camera_choices.insert(camera);
                        }
                        if !lens.is_empty() {
                            self.lens_choices.insert(lens);
                        }
                        self.metadata.insert(path.clone(), *metadata);
                    }
                    if let Some(rating_override) = sidecar_rating_override {
                        self.sidecar_rating_overrides
                            .insert(path.clone(), rating_override);
                    }
                    if let Some(flag) = sidecar_cull {
                        self.sidecar_cull_overrides.insert(path.clone(), flag);
                        outcome.cull_flags_changed = true;
                    }
                    if let Some(edited) = sidecar_has_edits {
                        self.sidecar_has_edits.insert(path.clone(), edited);
                        outcome.edits_changed = true;
                    }
                    if let Some(gps_override) = sidecar_gps_override {
                        // Preserve any fresher in-memory override set by the
                        // user before the background scan finished.
                        self.sidecar_gps_overrides
                            .entry(path.clone())
                            .or_insert(gps_override);
                    }
                    let effective_gps = sidecar::resolve_effective_gps(
                        self.metadata.get(&path).and_then(|m| m.gps),
                        self.sidecar_gps_overrides
                            .get(&path)
                            .and_then(Option::as_ref),
                    )
                    .is_some()
                        || (has_gps
                            && !matches!(
                                self.sidecar_gps_overrides.get(&path).and_then(Option::as_ref),
                                Some(GpsOverride::Cleared)
                            ));
                    self.has_gps.insert(path.clone(), effective_gps);
                    outcome.gps_changed = true;
                    if let Some(error) = sidecar_error {
                        self.sidecar_errors.insert(path.clone(), error.clone());
                        eprintln!(
                            "[lowlab] sidecar unavailable for {}: {error}",
                            path.display()
                        );
                    }
                    if self.has_active_filters() {
                        self.files_dirty = true;
                    }
                }
                ThumbResponse::Complete { generation } if generation == self.generation => {
                    self.metadata_complete = true;
                    self.files_dirty = true;
                    outcome.listing_changed = true;
                }
                _ => {}
            }
        }
        if changed {
            ctx.request_repaint();
        }
        outcome
    }

    /// Returns a file selection, open, or suggested-next-stage action.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        selected_file: Option<&Path>,
        export_running: bool,
    ) -> Option<LibraryAction> {
        let mut strip_action = None;
        match &self.source {
            LibrarySource::Folder(folder) => {
                ui.heading(folder.display().to_string());
            }
            LibrarySource::RecentImports(_) => {
                ui.heading("Recently Imported");
            }
            LibrarySource::None => {}
        }

        if matches!(self.status, ListingState::Ready) {
            self.ensure_visible_fresh();
            strip_action = self.readiness_strip(ui, export_running);
        }

        let old_include_subfolders = self.include_subfolders;
        let old_show_only_images = self.show_only_images;
        let old_filters = (
            self.sort_by,
            self.cull_filter,
            self.edited_filter,
            self.gps_filter,
            self.camera_filter.clone(),
            self.lens_filter.clone(),
            self.minimum_rating,
        );
        self.toolbar(ui);
        if old_filters
            != (
                self.sort_by,
                self.cull_filter,
                self.edited_filter,
                self.gps_filter,
                self.camera_filter.clone(),
                self.lens_filter.clone(),
                self.minimum_rating,
            )
        {
            self.files_dirty = true;
        }
        let needs_relist = match &self.source {
            LibrarySource::Folder(_) => {
                old_include_subfolders != self.include_subfolders
                    || old_show_only_images != self.show_only_images
            }
            LibrarySource::RecentImports(_) => old_show_only_images != self.show_only_images,
            LibrarySource::None => false,
        };
        if needs_relist {
            self.request_listing();
        }
        ui.separator();

        match &self.status {
            ListingState::NoFolder => {
                empty_hint(ui, "Select a folder in the Folders panel.");
                return strip_action;
            }
            ListingState::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    let message = if self.is_recent_imports() {
                        "Loading recently imported files…"
                    } else {
                        "Scanning folder…"
                    };
                    ui.label(message);
                });
                return strip_action;
            }
            ListingState::Failed(error) => {
                ui.colored_label(egui::Color32::LIGHT_RED, error);
                return strip_action;
            }
            ListingState::Ready => {}
        }

        self.ensure_visible_fresh();
        if self.visible_files.is_empty() && !self.metadata_complete {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading image metadata…");
            });
            return strip_action;
        }
        if self.visible_files.is_empty() {
            let hint = if self.is_recent_imports() && self.files.is_empty() {
                "No files imported in the last 24 hours."
            } else {
                "No files match these filters."
            };
            empty_hint(ui, hint);
            return strip_action;
        }
        if !self.metadata_complete {
            ui.label(
                egui::RichText::new("Reading image metadata…")
                    .weak()
                    .small(),
            );
        }

        if self
            .visible_files
            .iter()
            .any(|path| !self.thumbs.contains_key(path))
        {
            // Keep per-cell loading spinners animating while thumbnails stream
            // in.
            ui.ctx().request_repaint();
        }

        let mut action = strip_action;
        egui::ScrollArea::vertical()
            .id_salt("library-grid-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let grid_action = if self.separate_by_folder {
                    let mut grouped_action = None;
                    match &self.source {
                        LibrarySource::Folder(folder) => {
                            let (direct, groups) = group_files(folder, &self.visible_files);
                            grouped_action =
                                self.show_file_group(ui, direct.iter().copied(), selected_file);
                            for (path, group) in groups {
                                ui.add_space(10.0);
                                ui.heading(
                                    path.strip_prefix(folder)
                                        .map(|relative| relative.display().to_string())
                                        .unwrap_or_else(|_| path.display().to_string()),
                                );
                                if let Some(group_action) =
                                    self.show_file_group(ui, group.iter().copied(), selected_file)
                                {
                                    if grouped_action.is_none() {
                                        grouped_action = Some(group_action);
                                    }
                                }
                            }
                        }
                        LibrarySource::RecentImports(_) => {
                            let groups = group_files_by_parent(&self.visible_files);
                            for (index, (parent, group)) in groups.into_iter().enumerate() {
                                if index > 0 {
                                    ui.add_space(10.0);
                                }
                                ui.heading(parent.display().to_string());
                                if let Some(group_action) =
                                    self.show_file_group(ui, group.iter().copied(), selected_file)
                                {
                                    if grouped_action.is_none() {
                                        grouped_action = Some(group_action);
                                    }
                                }
                            }
                        }
                        LibrarySource::None => {}
                    }
                    grouped_action
                } else {
                    self.show_file_group(ui, self.visible_files.iter(), selected_file)
                };
                if action.is_none() {
                    action = grid_action;
                }
            });
        action
    }

    /// Single-line shoot Readiness Strip rendered at the top of Library.
    /// Counts always reflect the full active Library Source; clicking a
    /// segment toggles or switches its filter cleanly.
    fn readiness_strip(
        &mut self,
        ui: &mut egui::Ui,
        export_running: bool,
    ) -> Option<LibraryAction> {
        let counts = self.readiness_counts();
        if counts.total_images == 0 {
            return None;
        }
        let visible_images = self
            .visible_files
            .iter()
            .filter(|path| loader::is_importable_image(path))
            .count();
        let filtered = self.has_active_filters();
        let next_action = self
            .metadata_complete
            .then(|| suggested_next_action(&counts))
            .flatten();

        let mut action = None;
        let visuals = ui.visuals().clone();

        ui.add_space(2.0);
        egui::Frame::NONE
            .fill(visuals.widgets.noninteractive.weak_bg_fill)
            .stroke(visuals.widgets.noninteractive.bg_stroke)
            .corner_radius(egui::CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    // Source total or "Showing X of Y" when filtered.
                    if filtered {
                        ui.label(
                            egui::RichText::new(format!(
                                "Showing {visible_images} of {}",
                                counts.total_images
                            ))
                            .strong()
                            .small()
                            .color(visuals.selection.stroke.color),
                        );
                        if readiness_segment_button(
                            ui,
                            "× Clear",
                            false,
                            None,
                            "Clear all active filters",
                        ) {
                            self.clear_filters();
                        }
                    } else {
                        let noun = if counts.total_images == 1 {
                            "photo"
                        } else {
                            "photos"
                        };
                        ui.label(
                            egui::RichText::new(format!("{} {noun}", counts.total_images))
                                .strong()
                                .small(),
                        );
                    }

                    ui.label(egui::RichText::new("·").weak());

                    // Clickable Cull segments.
                    if counts.unflagged > 0
                        || self.cull_filter == CullFlagFilter::Unflagged
                        || (counts.green + counts.yellow + counts.red == 0)
                    {
                        let active = self.cull_filter == CullFlagFilter::Unflagged;
                        if readiness_segment_button(
                            ui,
                            &format!("{} unflagged", counts.unflagged),
                            active,
                            None,
                            "Filter Working Set to unflagged photos",
                        ) {
                            self.toggle_readiness_cull_filter(CullFlagFilter::Unflagged);
                        }
                    }

                    for (count, filter, flag, tip) in [
                        (
                            counts.green,
                            CullFlagFilter::Green,
                            CullFlag::Green,
                            "Filter Working Set to Green-flagged photos",
                        ),
                        (
                            counts.yellow,
                            CullFlagFilter::Yellow,
                            CullFlag::Yellow,
                            "Filter Working Set to Yellow-flagged photos",
                        ),
                        (
                            counts.red,
                            CullFlagFilter::Red,
                            CullFlag::Red,
                            "Filter Working Set to Red-flagged photos",
                        ),
                    ] {
                        if count > 0 {
                            let active = self.cull_filter == filter;
                            if readiness_segment_button(
                                ui,
                                &count.to_string(),
                                active,
                                Some(flag_dot_color(flag)),
                                tip,
                            ) {
                                self.toggle_readiness_cull_filter(filter);
                            }
                        }
                    }

                    ui.label(egui::RichText::new("·").weak());

                    // Clickable GPS segment (ADR-0002).
                    let gps_active = self.gps_filter == GpsFilter::Tagged;
                    if readiness_segment_button(
                        ui,
                        &format!("{} geotagged", counts.with_gps),
                        gps_active,
                        None,
                        "Filter Working Set to geotagged photos",
                    ) {
                        self.toggle_readiness_gps_filter(GpsFilter::Tagged);
                    }

                    ui.label(egui::RichText::new("·").weak());

                    // Clickable Edited segment.
                    let edited_active = self.edited_filter == EditedFilter::Edited;
                    if readiness_segment_button(
                        ui,
                        &format!("{} edited", counts.edited),
                        edited_active,
                        None,
                        "Filter Working Set to edited photos",
                    ) {
                        self.toggle_readiness_edited_filter(EditedFilter::Edited);
                    }

                    if !self.metadata_complete {
                        ui.add_space(4.0);
                        ui.add(egui::Spinner::new().size(12.0));
                        ui.label(
                            egui::RichText::new(format!(
                                "Scanning {}/{}…",
                                counts.scanned, counts.total_images
                            ))
                            .weak()
                            .small(),
                        );
                    }

                    // Right-aligned adaptive suggested next action.
                    if let Some(suggested) = next_action {
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                let (label, enabled, tooltip, target) = match suggested {
                                    ReadinessNextAction::CullUnflagged { count } => (
                                        format!("Cull {count} unflagged →"),
                                        true,
                                        "Filter to unflagged photos and open Cull",
                                        LibraryAction::EnterCullUnflagged,
                                    ),
                                    ReadinessNextAction::Develop => (
                                        "Develop →".to_string(),
                                        true,
                                        "Open Working Set in Develop",
                                        LibraryAction::EnterDevelop,
                                    ),
                                    ReadinessNextAction::ExportEdited { count } => (
                                        format!("Export {count} edited →"),
                                        !export_running,
                                        if export_running {
                                            "Export already in progress"
                                        } else {
                                            "Open Export for edited photos"
                                        },
                                        LibraryAction::EnterExport,
                                    ),
                                };
                                let prev_pad = ui.spacing().button_padding;
                                ui.spacing_mut().button_padding = egui::vec2(10.0, 3.0);
                                let button = egui::Button::new(
                                    egui::RichText::new(label).small().strong(),
                                )
                                .fill(if enabled {
                                    visuals.selection.bg_fill
                                } else {
                                    visuals.widgets.noninteractive.bg_fill
                                });
                                let resp = ui
                                    .add_enabled(enabled, button)
                                    .on_hover_text(tooltip)
                                    .on_disabled_hover_text(tooltip);
                                ui.spacing_mut().button_padding = prev_pad;
                                if resp.clicked() {
                                    action = Some(target);
                                }
                            },
                        );
                    }
                });
            });
        ui.add_space(4.0);
        action
    }

    fn toggle_readiness_cull_filter(&mut self, filter: CullFlagFilter) {
        if self.cull_filter == filter {
            self.cull_filter = CullFlagFilter::Any;
        } else {
            self.cull_filter = filter;
            self.edited_filter = EditedFilter::Any;
            self.gps_filter = GpsFilter::Any;
        }
        self.files_dirty = true;
    }

    fn toggle_readiness_gps_filter(&mut self, filter: GpsFilter) {
        if self.gps_filter == filter {
            self.gps_filter = GpsFilter::Any;
        } else {
            self.gps_filter = filter;
            self.cull_filter = CullFlagFilter::Any;
            self.edited_filter = EditedFilter::Any;
        }
        self.files_dirty = true;
    }

    fn toggle_readiness_edited_filter(&mut self, filter: EditedFilter) {
        if self.edited_filter == filter {
            self.edited_filter = EditedFilter::Any;
        } else {
            self.edited_filter = filter;
            self.cull_filter = CullFlagFilter::Any;
            self.gps_filter = GpsFilter::Any;
        }
        self.files_dirty = true;
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::horizontal()
            .id_salt("library-toolbar-scroll")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    icons::vertical_dots_menu(ui, |ui| {
                        ui.checkbox(&mut self.include_subfolders, "Include subfolders");
                        ui.checkbox(&mut self.separate_by_folder, "Separate by folder");
                        ui.checkbox(&mut self.show_only_images, "Show only images");
                    });
                    ui.vertical(|ui| {
                        ui.label("Sort");
                        egui::ComboBox::from_id_salt("library-sort")
                            .selected_text(match self.sort_by {
                                SortBy::Date => "Capture date",
                                SortBy::Rating => "Rating",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.sort_by,
                                    SortBy::Date,
                                    "Capture date",
                                );
                                ui.selectable_value(&mut self.sort_by, SortBy::Rating, "Rating");
                            })
                            .response
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                    });

                    ui.vertical(|ui| {
                        ui.label("Cull Flag");
                        egui::ComboBox::from_id_salt("library-cull-flag")
                            .selected_text(self.cull_filter.label())
                            .show_ui(ui, |ui| {
                                for option in CullFlagFilter::ALL {
                                    ui.selectable_value(
                                        &mut self.cull_filter,
                                        option,
                                        option.label(),
                                    );
                                }
                            })
                            .response
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                    });

                    ui.vertical(|ui| {
                        ui.label("Edited");
                        egui::ComboBox::from_id_salt("library-edited")
                            .selected_text(self.edited_filter.label())
                            .show_ui(ui, |ui| {
                                for option in EditedFilter::ALL {
                                    ui.selectable_value(
                                        &mut self.edited_filter,
                                        option,
                                        option.label(),
                                    );
                                }
                            })
                            .response
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                    });

                    ui.vertical(|ui| {
                        ui.label("GPS");
                        egui::ComboBox::from_id_salt("library-gps")
                            .selected_text(self.gps_filter.label())
                            .show_ui(ui, |ui| {
                                for option in GpsFilter::ALL {
                                    ui.selectable_value(
                                        &mut self.gps_filter,
                                        option,
                                        option.label(),
                                    );
                                }
                            })
                            .response
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                    });

                    choice_filter(ui, "Camera", &self.camera_choices, &mut self.camera_filter);
                    choice_filter(ui, "Lens", &self.lens_choices, &mut self.lens_filter);
                    ui.vertical(|ui| {
                        ui.label("Min rating");
                        egui::ComboBox::from_id_salt("library-min-rating")
                            .selected_text(self.minimum_rating.map_or_else(
                                || "Any".to_string(),
                                |rating| format!("{rating}+ stars"),
                            ))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.minimum_rating, None, "Any");
                                for rating in 1..=5 {
                                    ui.selectable_value(
                                        &mut self.minimum_rating,
                                        Some(rating),
                                        format!("{rating}+ stars"),
                                    );
                                }
                            })
                            .response
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                    });
                    if self.has_active_filters() {
                        ui.vertical(|ui| {
                            ui.label(" ");
                            if ui
                                .button("Clear filters")
                                .on_hover_text("Reset all active Library filters")
                                .clicked()
                            {
                                self.clear_filters();
                            }
                        });
                    }
                });
            });
    }

    pub fn cull_flag_override(&self, path: &Path) -> Option<CullFlag> {
        self.sidecar_cull_overrides.get(path).copied()
    }

    pub fn has_pending_deletes(&self) -> bool {
        !self.pending_deletes.is_empty()
    }

    pub fn apply_trashed_file(&mut self, path: &Path, result: &Result<(), String>) {
        self.pending_deletes.remove(path);
        if result.is_err() {
            return;
        }
        self.files.retain(|file| file != path);
        self.visible_files.retain(|file| file != path);
        self.thumbs.remove(path);
        self.metadata.remove(path);
        self.sidecar_rating_overrides.remove(path);
        self.sidecar_cull_overrides.remove(path);
        self.sidecar_has_edits.remove(path);
        self.sidecar_gps_overrides.remove(path);
        self.has_gps.remove(path);
        self.sidecar_errors.remove(path);
        self.files_dirty = true;
        if let LibrarySource::RecentImports(requested) = &mut self.source {
            requested.retain(|file| file != path);
        }
    }

    fn filtered_sorted_files(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = self
            .files
            .iter()
            .filter(|path| {
                self.cull_filter
                    .matches(self.sidecar_cull_overrides.get(*path).copied())
                    && self
                        .edited_filter
                        .matches(self.sidecar_has_edits.get(*path).copied())
                    && self.gps_filter.matches(self.has_gps.get(*path).copied())
                    && matches_metadata_filters(
                        self.metadata.get(*path),
                        self.camera_filter.as_deref(),
                        self.lens_filter.as_deref(),
                        self.minimum_rating,
                        self.effective_rating(path),
                    )
            })
            .cloned()
            .collect();
        files.sort_by(|a, b| {
            let ordering = match self.sort_by {
                SortBy::Date => compare_desc(
                    self.metadata
                        .get(a)
                        .and_then(|metadata| metadata.sort_timestamp),
                    self.metadata
                        .get(b)
                        .and_then(|metadata| metadata.sort_timestamp),
                ),
                SortBy::Rating => compare_desc(self.effective_rating(a), self.effective_rating(b)),
            };
            ordering.then_with(|| a.cmp(b))
        });
        files
    }

    fn show_file_group<'a>(
        &self,
        ui: &mut egui::Ui,
        files: impl Iterator<Item = &'a PathBuf>,
        selected_file: Option<&Path>,
    ) -> Option<LibraryAction> {
        let files: Vec<&PathBuf> = files.collect();
        let mut action = None;
        let spacing = 8.0;
        let available_width = ui.available_width().max(1.0);
        let columns =
            (((available_width + spacing) / (MIN_CELL_EDGE + spacing)).floor() as usize).max(1);
        let edge = ((available_width - spacing * columns.saturating_sub(1) as f32)
            / columns as f32)
            .clamp(MIN_CELL_EDGE.min(available_width), MAX_CELL_EDGE);

        for row in files.chunks(columns) {
            ui.horizontal(|ui| {
                for path in row {
                    let selected = selected_file == Some(path.as_path());
                    if let Some(cell_action) = self.file_cell(ui, path, selected, edge) {
                        if action.is_none() {
                            action = Some(cell_action);
                        }
                    }
                }
            });
        }
        action
    }

    fn file_cell(
        &self,
        ui: &mut egui::Ui,
        path: &Path,
        selected: bool,
        edge: f32,
    ) -> Option<LibraryAction> {
        let id = egui::Id::new(("library-file", path));
        let cell_size = egui::vec2(edge, edge + LABEL_HEIGHT + ui.spacing().item_spacing.y);
        ui.push_id(id, |ui| {
            ui.allocate_ui_with_layout(
                cell_size,
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    let (rect, response) =
                        ui.allocate_exact_size(egui::vec2(edge, edge), egui::Sense::click());
                    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
                    let painter = ui.painter();
                    let thumbnail = self.thumbs.get(path);
                    match thumbnail {
                        Some(Some(texture)) => {
                            let size = texture.size_vec2();
                            let scale = (edge / size.x).min(edge / size.y);
                            let image_rect = egui::Rect::from_center_size(
                                rect.center(),
                                egui::vec2(size.x * scale, size.y * scale),
                            );
                            painter.rect_filled(rect, 2.0, ui.visuals().widgets.inactive.bg_fill);
                            painter.image(
                                texture.id(),
                                image_rect,
                                full_uv(),
                                egui::Color32::WHITE,
                            );
                        }
                        Some(None) => {
                            painter.rect_filled(
                                rect,
                                2.0,
                                ui.visuals().widgets.noninteractive.weak_bg_fill,
                            );
                            painter.text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "no preview",
                                egui::FontId::proportional(12.0),
                                ui.visuals().weak_text_color(),
                            );
                        }
                        None => {
                            painter.rect_filled(
                                rect,
                                2.0,
                                ui.visuals().widgets.noninteractive.weak_bg_fill,
                            );
                        }
                    }
                    if response.hovered() && !selected {
                        painter.rect_stroke(
                            rect,
                            2.0,
                            ui.visuals().widgets.hovered.bg_stroke,
                            egui::StrokeKind::Middle,
                        );
                    }
                    if selected {
                        painter.rect_stroke(
                            rect,
                            2.0,
                            egui::Stroke::new(2.5, ui.visuals().selection.stroke.color),
                            egui::StrokeKind::Middle,
                        );
                    }
                    if thumbnail.is_none() {
                        // Thumbnail still being extracted.
                        ui.put(
                            rect,
                            egui::Spinner::new()
                                .size((edge * 0.25).max(16.0))
                                .color(ui.visuals().weak_text_color()),
                        );
                    }
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    let label_response = ui
                        .add_sized(
                            egui::vec2(edge, LABEL_HEIGHT),
                            egui::Label::new(egui::RichText::new(&name).small())
                                .sense(egui::Sense::click())
                                .truncate(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(name);
                    if response.double_clicked() || label_response.double_clicked() {
                        Some(LibraryAction::OpenFile(path.to_path_buf()))
                    } else if response.clicked() || label_response.clicked() {
                        Some(LibraryAction::SelectFile(path.to_path_buf()))
                    } else {
                        None
                    }
                },
            )
            .inner
        })
        .inner
    }

    fn matches_listing_folder(&self, response_folder: Option<&Path>) -> bool {
        match (&self.source, response_folder) {
            (LibrarySource::Folder(folder), Some(response)) => folder.as_path() == response,
            (LibrarySource::RecentImports(_), None) => true,
            _ => false,
        }
    }

    fn request_listing(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.files.clear();
        self.metadata.clear();
        self.sidecar_rating_overrides.clear();
        self.sidecar_cull_overrides.clear();
        self.sidecar_has_edits.clear();
        self.sidecar_gps_overrides.clear();
        self.has_gps.clear();
        self.sidecar_errors.clear();
        self.visible_files.clear();
        self.files_dirty = false;
        self.camera_choices.clear();
        self.lens_choices.clear();

        let options = ListingOptions {
            include_subfolders: self.include_subfolders,
            images_only: self.show_only_images,
            raw_only: false,
            include_metadata: true,
        };
        match &self.source {
            LibrarySource::None => {
                self.status = ListingState::NoFolder;
                self.metadata_complete = true;
            }
            LibrarySource::RecentImports(files) if files.is_empty() => {
                self.status = ListingState::Ready;
                self.metadata_complete = true;
            }
            LibrarySource::Folder(folder) => {
                self.status = ListingState::Loading;
                self.metadata_complete = false;
                if let Some(worker) = self.worker.as_ref() {
                    worker.request_with_options(folder.clone(), self.generation, options);
                } else {
                    self.status = ListingState::Failed("Library worker unavailable".to_string());
                }
            }
            LibrarySource::RecentImports(files) => {
                self.status = ListingState::Loading;
                self.metadata_complete = false;
                if let Some(worker) = self.worker.as_ref() {
                    worker.request_files(files.clone(), self.generation, options);
                } else {
                    self.status = ListingState::Failed("Library worker unavailable".to_string());
                }
            }
        }
    }

    fn effective_rating(&self, path: &Path) -> Option<u8> {
        match self.sidecar_rating_overrides.get(path) {
            Some(Some(rating)) => Some(*rating),
            Some(None) | None => self.metadata.get(path).and_then(|metadata| metadata.rating),
        }
    }
}

fn flag_dot_color(flag: CullFlag) -> egui::Color32 {
    match flag {
        CullFlag::Red => egui::Color32::from_rgb(220, 60, 60),
        CullFlag::Yellow => egui::Color32::from_rgb(220, 180, 40),
        CullFlag::Green => egui::Color32::from_rgb(70, 170, 80),
        CullFlag::None => egui::Color32::GRAY,
    }
}

fn readiness_segment_button(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    dot_color: Option<egui::Color32>,
    tooltip: &str,
) -> bool {
    let font_id = egui::TextStyle::Small.resolve(ui.style());
    let text_color = if active {
        ui.visuals().strong_text_color()
    } else {
        ui.visuals().text_color()
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font_id, text_color);
    let dot_space = if dot_color.is_some() { 12.0 } else { 0.0 };
    let size = egui::vec2(galley.size().x + dot_space + 12.0, 20.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let response = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);

    let visuals = ui.visuals();
    let (fill, stroke) = if active {
        (
            visuals.selection.bg_fill.gamma_multiply(0.65),
            egui::Stroke::new(1.0, visuals.selection.stroke.color),
        )
    } else if response.hovered() {
        (visuals.widgets.hovered.bg_fill, visuals.widgets.hovered.bg_stroke)
    } else {
        (egui::Color32::TRANSPARENT, egui::Stroke::NONE)
    };
    let painter = ui.painter();
    if fill != egui::Color32::TRANSPARENT {
        painter.rect_filled(rect, 3.0, fill);
    }
    if stroke != egui::Stroke::NONE {
        painter.rect_stroke(rect, 3.0, stroke, egui::StrokeKind::Inside);
    }

    let mut x = rect.left() + 6.0;
    if let Some(color) = dot_color {
        painter.circle_filled(egui::pos2(x + 3.5, rect.center().y), 3.5, color);
        x += 11.0;
    }
    let text_pos = egui::pos2(x, rect.center().y - galley.size().y * 0.5);
    painter.galley(text_pos, galley, text_color);
    response.clicked()
}

fn choice_filter(
    ui: &mut egui::Ui,
    label: &str,
    choices: &BTreeSet<String>,
    selected: &mut Option<String>,
) {
    ui.vertical(|ui| {
        ui.label(label);
        egui::ComboBox::from_id_salt(("library-filter", label))
            .selected_text(selected.as_deref().unwrap_or("Any"))
            .show_ui(ui, |ui| {
                ui.selectable_value(selected, None, "Any");
                for choice in choices {
                    ui.selectable_value(selected, Some(choice.clone()), choice);
                }
            })
            .response
            .on_hover_cursor(egui::CursorIcon::PointingHand);
    });
}

fn joined_metadata(make: &str, model: &str) -> String {
    format!("{make} {model}").trim().to_string()
}

fn compare_desc<T: Ord>(left: Option<T>, right: Option<T>) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) => right.cmp(&left),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

#[cfg(test)]
fn matches_minimum_rating(metadata: Option<&ImageMetadata>, minimum: u8) -> bool {
    metadata
        .and_then(|metadata| metadata.rating)
        .is_some_and(|rating| rating >= minimum)
}

fn group_files<'a>(
    folder: &Path,
    files: &'a [PathBuf],
) -> (Vec<&'a PathBuf>, BTreeMap<PathBuf, Vec<&'a PathBuf>>) {
    let mut direct = Vec::new();
    let mut groups = BTreeMap::new();
    for path in files {
        let parent = path.parent().unwrap_or(folder);
        if parent == folder {
            direct.push(path);
        } else {
            groups
                .entry(parent.to_path_buf())
                .or_insert_with(Vec::new)
                .push(path);
        }
    }
    (direct, groups)
}

fn group_files_by_parent(files: &[PathBuf]) -> BTreeMap<PathBuf, Vec<&PathBuf>> {
    let mut groups: BTreeMap<PathBuf, Vec<&PathBuf>> = BTreeMap::new();
    for path in files {
        let parent = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        groups.entry(parent).or_default().push(path);
    }
    groups
}

fn matches_metadata_filters(
    metadata: Option<&ImageMetadata>,
    camera: Option<&str>,
    lens: Option<&str>,
    minimum_rating: Option<u8>,
    rating: Option<u8>,
) -> bool {
    if let Some(camera) = camera {
        if metadata
            .map(|metadata| joined_metadata(&metadata.make, &metadata.model))
            .as_deref()
            != Some(camera)
        {
            return false;
        }
    }
    if let Some(lens) = lens {
        if metadata
            .map(|metadata| joined_metadata(&metadata.lens_make, &metadata.lens_name))
            .as_deref()
            != Some(lens)
        {
            return false;
        }
    }
    minimum_rating.is_none_or(|minimum| rating.is_some_and(|rating| rating >= minimum))
}

fn full_uv() -> egui::Rect {
    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0))
}

fn empty_hint(ui: &mut egui::Ui, text: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() * 0.4);
        ui.label(egui::RichText::new(text).weak());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_values_sort_after_known_values_descending() {
        assert_eq!(compare_desc(Some(9), Some(3)), Ordering::Less);
        assert_eq!(compare_desc(Some(3), None), Ordering::Less);
        assert_eq!(compare_desc(None, Some(3)), Ordering::Greater);
        assert_eq!(compare_desc(None::<u8>, None), Ordering::Equal);
    }

    #[test]
    fn metadata_join_omits_empty_parts() {
        assert_eq!(joined_metadata("Nikon", "Z 8"), "Nikon Z 8");
        assert_eq!(joined_metadata("", "Z 8"), "Z 8");
        assert_eq!(joined_metadata("", ""), "");
    }

    #[test]
    fn minimum_rating_excludes_unknown_and_lower_ratings() {
        assert!(!matches_minimum_rating(None, 3));
        assert!(!matches_minimum_rating(Some(&ImageMetadata::default()), 1));
        assert!(!matches_minimum_rating(
            Some(&ImageMetadata {
                rating: Some(2),
                ..ImageMetadata::default()
            }),
            3
        ));
        assert!(matches_minimum_rating(
            Some(&ImageMetadata {
                rating: Some(4),
                ..ImageMetadata::default()
            }),
            3
        ));
    }

    #[test]
    fn active_camera_and_lens_filters_exclude_unknown_metadata() {
        let metadata = ImageMetadata {
            make: "Nikon".to_string(),
            model: "D7500".to_string(),
            lens_make: "Nikon".to_string(),
            lens_name: "Lens ID 0x82".to_string(),
            ..ImageMetadata::default()
        };
        assert!(matches_metadata_filters(
            Some(&metadata),
            Some("Nikon D7500"),
            Some("Nikon Lens ID 0x82"),
            None,
            None
        ));
        assert!(!matches_metadata_filters(
            None,
            Some("Nikon D7500"),
            None,
            None,
            None
        ));
    }

    #[test]
    fn groups_direct_files_separately_from_each_subfolder() {
        let folder = PathBuf::from("/photos");
        let files = vec![
            folder.join("a.nef"),
            folder.join("2024/b.nef"),
            folder.join("2024/edited/c.jpg"),
        ];
        let (direct, groups) = group_files(&folder, &files);
        assert_eq!(direct[0].as_path(), folder.join("a.nef"));
        assert_eq!(groups.len(), 2);
        assert_eq!(
            groups[&folder.join("2024")][0].as_path(),
            folder.join("2024/b.nef")
        );
        assert_eq!(
            groups[&folder.join("2024/edited")][0].as_path(),
            folder.join("2024/edited/c.jpg")
        );
    }

    #[test]
    fn library_folder_path_populates_an_image_card_and_texture() {
        use std::fs;
        use std::thread;
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let folder = std::env::temp_dir().join(format!("lowlab-library-grid-{suffix}"));
        fs::create_dir_all(&folder).unwrap_or_else(|error| panic!("test setup failed: {error}"));
        let image_path = folder.join("card.png");
        image::RgbImage::from_pixel(8, 4, image::Rgb([30u8, 120, 220]))
            .save_with_format(&image_path, image::ImageFormat::Png)
            .unwrap_or_else(|error| panic!("test setup failed: {error}"));
        let mut sidecar = crate::core::sidecar::ImageSidecar::new();
        sidecar.set_rating_override(Some(4)).unwrap();
        crate::core::sidecar::write_sidecar(
            &crate::core::sidecar::sidecar_path(&image_path),
            &sidecar,
        )
        .unwrap();

        let context = egui::Context::default();
        let mut library = LibraryState::new(true, true, true, LibrarySort::CaptureDate);
        library.minimum_rating = Some(3);
        library.request_folder(folder.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while (!matches!(library.status, ListingState::Ready)
            || !library.metadata_complete
            || !library.thumbs.contains_key(&image_path))
            && Instant::now() < deadline
        {
            let mut output = context.run_ui(egui::RawInput::default(), |ui| {
                library.poll(ui.ctx());
            });
            output.textures_delta.clear();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(library.status, ListingState::Ready));
        assert!(library.metadata_complete);
        assert!(library.visible_files.is_empty()); // populated by show() below
        assert_eq!(library.effective_rating(&image_path), Some(4));
        assert!(
            library.thumbs[&image_path].is_some(),
            "image thumbnail was not uploaded"
        );

        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            ..Default::default()
        };
        let mut output = context.run_ui(input, |ui| {
            let _ = library.show(ui, None, false);
        });
        output.textures_delta.clear();
        assert_eq!(library.visible_files, vec![image_path.clone()]);
        assert!(library.thumbs[&image_path].is_some());

        drop(library);
        let _ = fs::remove_dir_all(folder);
    }

    #[test]
    fn recent_imports_preserves_filmstrip_source_and_groups_by_parent() {
        let file_a = PathBuf::from("/photos/shoot1/a.nef");
        let file_b = PathBuf::from("/photos/shoot2/b.nef");
        let mut library = LibraryState::new(true, true, true, LibrarySort::CaptureDate);
        library.request_recent_imports(vec![file_a.clone(), file_b.clone()]);
        assert!(library.is_recent_imports());
        assert_eq!(library.folder(), None);

        // Opening one of the recently imported files must keep RecentImports active.
        library.ensure_folder_for_file(&file_a);
        assert!(library.is_recent_imports());

        // Opening an unrelated file switches back to that file's parent folder.
        let other = PathBuf::from("/photos/archive/c.nef");
        library.ensure_folder_for_file(&other);
        assert!(!library.is_recent_imports());
        assert_eq!(library.folder(), Some(Path::new("/photos/archive")));

        let files = [file_a.clone(), file_b.clone()];
        let groups = group_files_by_parent(&files);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[&PathBuf::from("/photos/shoot1")], vec![&file_a]);
        assert_eq!(groups[&PathBuf::from("/photos/shoot2")], vec![&file_b]);
    }

    #[test]
    fn cull_flag_and_edited_filters_match_expected_variants() {
        assert!(CullFlagFilter::Any.matches(None));
        assert!(CullFlagFilter::Unflagged.matches(Some(CullFlag::None)));
        assert!(!CullFlagFilter::Unflagged.matches(None));
        assert!(!CullFlagFilter::Unflagged.matches(Some(CullFlag::Green)));
        assert!(CullFlagFilter::Green.matches(Some(CullFlag::Green)));
        assert!(CullFlagFilter::Yellow.matches(Some(CullFlag::Yellow)));
        assert!(CullFlagFilter::Red.matches(Some(CullFlag::Red)));
        assert!(CullFlagFilter::GreenOrYellow.matches(Some(CullFlag::Green)));
        assert!(CullFlagFilter::GreenOrYellow.matches(Some(CullFlag::Yellow)));
        assert!(!CullFlagFilter::GreenOrYellow.matches(Some(CullFlag::Red)));
        assert!(!CullFlagFilter::GreenOrYellow.matches(Some(CullFlag::None)));

        assert!(EditedFilter::Any.matches(None));
        assert!(EditedFilter::Edited.matches(Some(true)));
        assert!(!EditedFilter::Edited.matches(Some(false)));
        assert!(!EditedFilter::Edited.matches(None));
        assert!(EditedFilter::Unedited.matches(Some(false)));
        assert!(!EditedFilter::Unedited.matches(Some(true)));
        assert!(!EditedFilter::Unedited.matches(None));

        assert!(GpsFilter::Any.matches(None));
        assert!(GpsFilter::Tagged.matches(Some(true)));
        assert!(!GpsFilter::Tagged.matches(Some(false)));
        assert!(!GpsFilter::Tagged.matches(None));
        assert!(GpsFilter::Untagged.matches(Some(false)));
        assert!(!GpsFilter::Untagged.matches(Some(true)));
        assert!(!GpsFilter::Untagged.matches(None));
    }

    #[test]
    fn suggested_next_action_adapts_from_earliest_incomplete_stage() {
        assert_eq!(suggested_next_action(&ReadinessCounts::default()), None);

        let with_unflagged = ReadinessCounts {
            total_images: 10,
            scanned: 10,
            unflagged: 4,
            green: 4,
            yellow: 2,
            red: 0,
            edited: 3,
            with_gps: 0,
        };
        assert_eq!(
            suggested_next_action(&with_unflagged),
            Some(ReadinessNextAction::CullUnflagged { count: 4 })
        );

        let culled_unedited = ReadinessCounts {
            total_images: 10,
            scanned: 10,
            unflagged: 0,
            green: 7,
            yellow: 3,
            red: 0,
            edited: 0,
            with_gps: 0,
        };
        assert_eq!(
            suggested_next_action(&culled_unedited),
            Some(ReadinessNextAction::Develop)
        );

        let culled_edited = ReadinessCounts {
            edited: 5,
            ..culled_unedited
        };
        assert_eq!(
            suggested_next_action(&culled_edited),
            Some(ReadinessNextAction::ExportEdited { count: 5 })
        );
    }

    #[test]
    fn next_working_set_image_advances_and_handles_edited_item_leaving_unedited_filter() {
        let mut library = LibraryState::new(false, false, true, LibrarySort::CaptureDate);
        let a = PathBuf::from("/photos/a.nef");
        let b = PathBuf::from("/photos/b.nef");
        let c = PathBuf::from("/photos/c.nef");
        library.files = vec![a.clone(), b.clone(), c.clone()];
        for path in [&a, &b, &c] {
            library
                .sidecar_cull_overrides
                .insert(path.clone(), CullFlag::Green);
            library.sidecar_has_edits.insert(path.clone(), false);
        }
        library.edited_filter = EditedFilter::Unedited;
        library.files_dirty = true;

        assert_eq!(library.working_set_index(&a), Some(0));
        assert_eq!(library.next_working_set_image(&a, Some(0)), Some(b.clone()));
        assert_eq!(library.next_working_set_image(&c, Some(2)), None);

        // Editing `a` while `Edited: Unedited` is active removes `a` from the
        // Working Set; fallback index 0 should still advance cleanly to `b`.
        library.apply_sidecar_edited(&a, true);
        assert_eq!(library.next_working_set_image(&a, Some(0)), Some(b.clone()));
    }

    #[test]
    fn clear_cull_filter_restores_all_flags_without_clearing_other_filters() {
        let mut library = LibraryState::new(false, false, true, LibrarySort::CaptureDate);
        let a = PathBuf::from("/photos/a.nef");
        let b = PathBuf::from("/photos/b.nef");
        library.files = vec![a.clone(), b.clone()];
        library
            .sidecar_cull_overrides
            .insert(a.clone(), CullFlag::Green);
        library
            .sidecar_cull_overrides
            .insert(b.clone(), CullFlag::Red);
        library.sidecar_has_edits.insert(a.clone(), false);
        library.sidecar_has_edits.insert(b.clone(), false);
        library.cull_filter = CullFlagFilter::Unflagged;
        library.edited_filter = EditedFilter::Unedited;
        library.files_dirty = true;

        assert!(library.working_set_images().is_empty());
        library.clear_cull_filter();
        assert_eq!(library.cull_filter(), CullFlagFilter::Any);
        assert_eq!(library.edited_filter, EditedFilter::Unedited);
        assert_eq!(library.working_set_images(), vec![a, b]);
    }
}
