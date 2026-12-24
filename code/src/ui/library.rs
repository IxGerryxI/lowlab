//! Filesystem- and Collection-backed Library browser. Directory scans, metadata
//! reads, and thumbnail generation are handled by the background thumbnail
//! worker. Manual Image Groups and multi-selection mechanics live in
//! `crate::core::library_groups`.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui;
use uuid::Uuid;

use crate::core::collections::{self, CollectionRecord, SmartCollectionRecord};
use crate::core::gps::{GeoBounds, GpsCoordinates};
use crate::core::index_worker::IndexHandle;
use crate::core::library_groups::{
    self, DisplaySlot, GroupMembership, LibrarySelection,
};
use crate::core::library_index::{
    self, IndexReadinessCounts, IndexedImageRow,
};
pub use crate::core::library_query::{
    CullFlagFilter, DateRangeFilter, EditedFilter, FileTypeFilter, GpsFilter, IndexScope,
    LibraryFilter, SmartCollectionQuery, TagChoice, TagFilter, TagMatchMode, TimelineScope,
};
use crate::core::loader::{self, ImageMetadata};
use crate::core::map_tiles::{MapTilePolicy, TileProvider};
use crate::core::settings::LibrarySort;
use crate::core::sidecar::{self, CullFlag, GpsOverride, VirtualEditSummary};
use crate::core::stack_worker::StackMode;
use crate::core::thumb_worker::{ListingOptions, ThumbImage, ThumbResponse, ThumbWorker};
use crate::ui::filmstrip::{FilmstripState, FILMSTRIP_HEIGHT};
use crate::ui::gps_map::{GpsMapState, MapMarker};
use crate::ui::icons;
use crate::ui::library_dialogs::CollapsedTrashGroup;
use crate::ui::working_set_chip::WorkingSetSummary;

const MIN_CELL_EDGE: f32 = 148.0;
const MAX_CELL_EDGE: f32 = 210.0;
const LABEL_HEIGHT: f32 = 34.0;
const STAR_COLOR: egui::Color32 = egui::Color32::from_rgb(0xE0, 0xB4, 0x00);
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);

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
    Filename,
    CullFlag,
}

impl SortBy {
    const ALL: [Self; 4] = [Self::Date, Self::Rating, Self::Filename, Self::CullFlag];

    const fn label(self) -> &'static str {
        match self {
            Self::Date => "Capture date",
            Self::Rating => "Rating",
            Self::Filename => "Filename",
            Self::CullFlag => "Cull Flag",
        }
    }

    fn from_pref(sort: LibrarySort) -> Self {
        match sort {
            LibrarySort::CaptureDate => Self::Date,
            LibrarySort::Rating => Self::Rating,
            LibrarySort::Filename => Self::Filename,
            LibrarySort::CullFlag => Self::CullFlag,
        }
    }

    fn to_pref(self) -> LibrarySort {
        match self {
            Self::Date => LibrarySort::CaptureDate,
            Self::Rating => LibrarySort::Rating,
            Self::Filename => LibrarySort::Filename,
            Self::CullFlag => LibrarySort::CullFlag,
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

impl From<IndexReadinessCounts> for ReadinessCounts {
    fn from(value: IndexReadinessCounts) -> Self {
        Self {
            total_images: value.total_images,
            scanned: value.scanned,
            unflagged: value.unflagged,
            green: value.green,
            yellow: value.yellow,
            red: value.red,
            edited: value.edited,
            with_gps: value.with_gps,
        }
    }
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
    AllPhotos,
    Folder(PathBuf),
    RecentImports(Vec<PathBuf>),
    Timeline(TimelineScope),
    Collection {
        id: i64,
        name: String,
        files: Vec<PathBuf>,
    },
    SmartCollection {
        id: i64,
        name: String,
        query: SmartCollectionQuery,
    },
}

/// Active Library center view mode (`[ Grid | Map ]`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LibraryViewMode {
    #[default]
    Grid,
    Map,
}

struct SaveSmartDialog {
    input: String,
    error: Option<String>,
    focus: bool,
}

/// Commands emitted by the Library workbench to `LowLabApp`.
#[derive(Debug, PartialEq, Eq)]
pub enum LibraryAction {
    SelectionChanged(Option<PathBuf>),
    OpenFile(PathBuf),
    SetRating {
        paths: Vec<PathBuf>,
        rating: u8,
    },
    SetCullFlag {
        paths: Vec<PathBuf>,
        flag: CullFlag,
    },
    CopyAdjustments(PathBuf),
    PasteAdjustments {
        paths: Vec<PathBuf>,
        open_picker: bool,
    },
    OpenBatchPresetPicker(Vec<PathBuf>),
    RequestResetEdits(Vec<PathBuf>),
    SelectVirtualEdit {
        path: PathBuf,
        edit_id: Uuid,
    },
    OpenVirtualEditInDevelop {
        path: PathBuf,
        edit_id: Uuid,
    },
    CreateVirtualEdit {
        paths: Vec<PathBuf>,
        duplicate: bool,
    },
    OpenStackDialog {
        mode: StackMode,
        paths: Vec<PathBuf>,
    },
    GroupPaths {
        paths: Vec<PathBuf>,
        primary: Option<PathBuf>,
        collapsed_groups: Vec<Uuid>,
    },
    UngroupPaths(Vec<PathBuf>),
    SetGroupCover(PathBuf),
    AddToCollection {
        collection_id: i64,
        paths: Vec<PathBuf>,
    },
    OpenNewCollectionFromSelection(Vec<PathBuf>),
    RemoveFromCollection {
        collection_id: i64,
        paths: Vec<PathBuf>,
    },
    RemoveMissingFromCollection {
        collection_id: i64,
        paths: Vec<PathBuf>,
    },
    CreateSmartCollection {
        name: String,
        query: SmartCollectionQuery,
    },
    UpdateSmartCollection {
        id: i64,
        query: SmartCollectionQuery,
    },
    ShowInFileManager(PathBuf),
    FocusTagEditor,
    RequestTrash {
        paths: Vec<PathBuf>,
        collapsed_groups: Vec<CollapsedTrashGroup>,
    },
    EnterCullUnflagged,
    EnterDevelop,
    EnterExport,
}

/// Aggregated metadata across the active Library multi-selection for the right
/// sidebar inspector.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionStats {
    pub count: usize,
    pub raw_count: usize,
    pub shared_rating: Option<u8>,
    pub shared_cull: Option<CullFlag>,
    pub any_in_group: bool,
    pub tag_counts: Vec<(String, usize)>,
}

/// Borrowed snapshot returned by [`LibraryState::filmstrip_items`].
pub struct FilmstripItems<'a> {
    pub files: &'a [PathBuf],
    pub thumbs: &'a HashMap<PathBuf, Option<egui::TextureHandle>>,
    pub has_gps: &'a HashMap<PathBuf, bool>,
    pub metadata: &'a HashMap<PathBuf, ImageMetadata>,
    pub rating_overrides: &'a HashMap<PathBuf, Option<u8>>,
}

impl FilmstripItems<'_> {
    /// Effective 1–5 star rating for thumbnail badges (`None` when unrated or
    /// explicitly cleared to `0`).
    pub fn display_rating(&self, path: &Path) -> Option<u8> {
        let raw = match self.rating_overrides.get(path) {
            Some(Some(rating)) => Some(*rating),
            Some(None) | None => self.metadata.get(path).and_then(|meta| meta.rating),
        };
        raw.filter(|rating| (1..=5).contains(rating))
    }
}

/// Summary of state changes drained during one `LibraryState::poll` call so
/// embedded stages (`Cull`, `Export`, `GPS`) can sync freshly scanned state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LibraryPollOutcome {
    pub listing_changed: bool,
    pub cull_flags_changed: bool,
    pub edits_changed: bool,
    pub gps_changed: bool,
}

pub struct LibraryState {
    worker: Option<ThumbWorker>,
    index_handle: Option<IndexHandle>,
    source: LibrarySource,
    generation: u64,
    status: ListingState,
    metadata_complete: bool,
    files: Vec<PathBuf>,
    missing_collection_files: Vec<PathBuf>,
    offline_paths: HashSet<PathBuf>,
    /// Source-level readiness counts provided directly by SQLite for
    /// server-filtered sources (`AllPhotos`, `SmartCollection`).
    index_readiness: Option<ReadinessCounts>,
    metadata: HashMap<PathBuf, ImageMetadata>,
    sidecar_rating_overrides: HashMap<PathBuf, Option<u8>>,
    sidecar_cull_overrides: HashMap<PathBuf, CullFlag>,
    sidecar_has_edits: HashMap<PathBuf, bool>,
    sidecar_edits: HashMap<PathBuf, Vec<VirtualEditSummary>>,
    sidecar_gps_overrides: HashMap<PathBuf, Option<GpsOverride>>,
    sidecar_groups: HashMap<PathBuf, GroupMembership>,
    sidecar_tags: HashMap<PathBuf, Vec<String>>,
    expanded_groups: HashSet<Uuid>,
    has_gps: HashMap<PathBuf, bool>,
    sidecar_errors: HashMap<PathBuf, String>,
    thumbs: HashMap<PathBuf, Option<egui::TextureHandle>>,
    /// Desired active-edit thumbnail key per photo (`Some((edit_id, hash))` for
    /// non-neutral active edits, `None` for neutral/base thumbnails).
    active_edit_keys: HashMap<PathBuf, Option<(Uuid, i64)>>,
    /// Thumbnail key currently uploaded in `thumbs` for each photo, enabling
    /// flicker-free refreshes without evicting the old GPU texture first.
    loaded_thumb_keys: HashMap<PathBuf, Option<(Uuid, i64)>>,
    pending_deletes: HashSet<PathBuf>,
    visible_files: Vec<PathBuf>,
    display_slots: Vec<DisplaySlot>,
    ordered_slot_paths: Vec<PathBuf>,
    files_dirty: bool,
    selection: LibrarySelection,
    last_grid_columns: usize,
    scroll_to_primary: bool,
    camera_choices: BTreeSet<String>,
    lens_choices: BTreeSet<String>,
    tag_choices: Vec<TagChoice>,
    tag_filter_search: String,
    include_subfolders: bool,
    separate_by_folder: bool,
    show_only_images: bool,
    sort_by: SortBy,
    sort_asc: bool,
    filename_query: String,
    date_range_filter: DateRangeFilter,
    custom_date_from: String,
    custom_date_to: String,
    tag_filter: TagFilter,
    file_type_filter: FileTypeFilter,
    cull_filter: CullFlagFilter,
    edited_filter: EditedFilter,
    gps_filter: GpsFilter,
    camera_filter: Option<String>,
    lens_filter: Option<String>,
    minimum_rating: Option<u8>,
    maximum_rating: Option<u8>,
    debounced_requery_at: Option<Instant>,
    save_smart_dialog: Option<SaveSmartDialog>,
    index_scanning: bool,
    view_mode: LibraryViewMode,
    map_state: Option<GpsMapState>,
    map_provider: TileProvider,
    map_policy: MapTilePolicy,
    map_filmstrip: FilmstripState,
    map_cluster_paths: Option<Vec<PathBuf>>,
    map_bounds_filter: Option<GeoBounds>,
    map_needs_fit: bool,
}

impl LibraryState {
    pub fn new(
        include_subfolders: bool,
        separate_by_folder: bool,
        show_only_images: bool,
        sort_by: LibrarySort,
        sort_asc: bool,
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
            index_handle: None,
            source: LibrarySource::None,
            generation: 0,
            status: ListingState::NoFolder,
            metadata_complete: true,
            files: Vec::new(),
            missing_collection_files: Vec::new(),
            offline_paths: HashSet::new(),
            index_readiness: None,
            metadata: HashMap::new(),
            sidecar_rating_overrides: HashMap::new(),
            sidecar_cull_overrides: HashMap::new(),
            sidecar_has_edits: HashMap::new(),
            sidecar_edits: HashMap::new(),
            sidecar_gps_overrides: HashMap::new(),
            sidecar_groups: HashMap::new(),
            sidecar_tags: HashMap::new(),
            expanded_groups: HashSet::new(),
            has_gps: HashMap::new(),
            sidecar_errors: HashMap::new(),
            thumbs: HashMap::new(),
            active_edit_keys: HashMap::new(),
            loaded_thumb_keys: HashMap::new(),
            pending_deletes: HashSet::new(),
            visible_files: Vec::new(),
            display_slots: Vec::new(),
            ordered_slot_paths: Vec::new(),
            files_dirty: false,
            selection: LibrarySelection::default(),
            last_grid_columns: 1,
            scroll_to_primary: false,
            camera_choices: BTreeSet::new(),
            lens_choices: BTreeSet::new(),
            tag_choices: Vec::new(),
            tag_filter_search: String::new(),
            include_subfolders,
            separate_by_folder,
            show_only_images,
            sort_by: SortBy::from_pref(sort_by),
            sort_asc,
            filename_query: String::new(),
            date_range_filter: DateRangeFilter::Any,
            custom_date_from: String::new(),
            custom_date_to: String::new(),
            tag_filter: TagFilter::Any,
            file_type_filter: FileTypeFilter::Any,
            cull_filter: CullFlagFilter::Any,
            edited_filter: EditedFilter::Any,
            gps_filter: GpsFilter::Any,
            camera_filter: None,
            lens_filter: None,
            minimum_rating: None,
            maximum_rating: None,
            debounced_requery_at: None,
            save_smart_dialog: None,
            index_scanning: false,
            view_mode: LibraryViewMode::Grid,
            map_state: None,
            map_provider: TileProvider::default(),
            map_policy: MapTilePolicy::default(),
            map_filmstrip: FilmstripState::new(),
            map_cluster_paths: None,
            map_bounds_filter: None,
            map_needs_fit: false,
        }
    }

    pub fn attach_index(&mut self, handle: IndexHandle) {
        self.index_handle = Some(handle);
        // Drop the redundant fallback ThumbWorker once the SQLite IndexWorker
        // is attached.
        self.worker = None;
    }

    pub fn set_index_scanning(&mut self, scanning: bool) {
        self.index_scanning = scanning;
    }

    pub fn is_modal_open(&self) -> bool {
        self.save_smart_dialog.is_some()
    }

    pub fn is_path_offline(&self, path: &Path) -> bool {
        self.offline_paths.contains(path)
    }

    pub fn request_all_photos(&mut self) {
        self.source = LibrarySource::AllPhotos;
        self.selection.clear();
        self.expanded_groups.clear();
        self.reset_transient_map_state();
        self.request_listing();
    }

    pub fn request_timeline(&mut self, scope: TimelineScope) {
        self.source = LibrarySource::Timeline(scope);
        self.selection.clear();
        self.expanded_groups.clear();
        self.reset_transient_map_state();
        self.request_listing();
    }

    pub fn request_smart_collection(&mut self, record: SmartCollectionRecord) {
        self.apply_filter_struct(&record.query.filter);
        self.source = LibrarySource::SmartCollection {
            id: record.id,
            name: record.name,
            query: record.query,
        };
        self.selection.clear();
        self.expanded_groups.clear();
        self.reset_transient_map_state();
        self.request_listing();
    }

    fn reset_transient_map_state(&mut self) {
        self.map_cluster_paths = None;
        self.map_bounds_filter = None;
        if self.view_mode == LibraryViewMode::Map {
            self.map_needs_fit = true;
        }
    }

    /// Drops `GpsMapState` (shutting down `MapTileWorker` and releasing cached
    /// map tile GPU textures) when leaving `Workspace::Library` or switching
    /// back to `Grid` (AGENTS.md).
    pub fn teardown_map(&mut self) {
        self.map_state = None;
        self.map_cluster_paths = None;
    }

    /// Drains pending background map tile responses while Library's Map view is active.
    pub fn poll_map(&mut self, ctx: &egui::Context) {
        if let Some(map) = self.map_state.as_mut() {
            map.poll(ctx);
        }
    }

    pub fn sync_smart_collections(&mut self, smart_collections: &[SmartCollectionRecord]) {
        let LibrarySource::SmartCollection {
            id,
            name: current_name,
            query: current_query,
        } = &self.source
        else {
            return;
        };
        let active_id = *id;
        match smart_collections.iter().find(|sc| sc.id == active_id) {
            Some(updated) => {
                let query_changed = updated.query != *current_query;
                let name_changed = updated.name != *current_name;
                if query_changed {
                    self.apply_filter_struct(&updated.query.filter);
                    self.source = LibrarySource::SmartCollection {
                        id: updated.id,
                        name: updated.name.clone(),
                        query: updated.query.clone(),
                    };
                    self.request_listing();
                } else if name_changed {
                    self.source = LibrarySource::SmartCollection {
                        id: updated.id,
                        name: updated.name.clone(),
                        query: updated.query.clone(),
                    };
                }
            }
            None => {
                self.source = LibrarySource::None;
                self.selection.clear();
                self.request_listing();
            }
        }
    }

    pub fn current_filter(&self) -> LibraryFilter {
        LibraryFilter {
            filename_query: self.filename_query.clone(),
            file_type: self.file_type_filter,
            cull_flag: self.cull_filter,
            edited: self.edited_filter,
            gps: self.gps_filter,
            camera: self.camera_filter.clone(),
            lens: self.lens_filter.clone(),
            minimum_rating: self.minimum_rating,
            maximum_rating: self.maximum_rating,
            date_range: self.date_range_filter.clone(),
            tag_filter: self.tag_filter.clone(),
        }
    }

    fn apply_filter_struct(&mut self, filter: &LibraryFilter) {
        self.filename_query = filter.filename_query.clone();
        self.file_type_filter = filter.file_type;
        self.cull_filter = filter.cull_flag;
        self.edited_filter = filter.edited;
        self.gps_filter = filter.gps;
        self.camera_filter = filter.camera.clone();
        self.lens_filter = filter.lens.clone();
        self.minimum_rating = filter.minimum_rating;
        self.maximum_rating = filter.maximum_rating;
        self.date_range_filter = filter.date_range.clone();
        self.tag_filter = filter.tag_filter.clone();
        match &filter.date_range {
            DateRangeFilter::Custom { from, to } => {
                self.custom_date_from = from.clone().unwrap_or_default();
                self.custom_date_to = to.clone().unwrap_or_default();
            }
            _ => {
                self.custom_date_from.clear();
                self.custom_date_to.clear();
            }
        }
        self.files_dirty = true;
    }

    fn is_server_filtered_source(&self) -> bool {
        matches!(
            self.source,
            LibrarySource::AllPhotos
                | LibrarySource::Timeline(_)
                | LibrarySource::SmartCollection { .. }
        )
    }

    pub fn request_folder(&mut self, folder: PathBuf) {
        self.source = LibrarySource::Folder(folder);
        self.selection.clear();
        self.expanded_groups.clear();
        self.reset_transient_map_state();
        self.request_listing();
    }

    pub fn request_recent_imports(&mut self, files: Vec<PathBuf>) {
        self.source = LibrarySource::RecentImports(files);
        self.selection.clear();
        self.expanded_groups.clear();
        self.reset_transient_map_state();
        self.request_listing();
    }

    pub fn request_collection(&mut self, id: i64, name: String, files: Vec<PathBuf>) {
        self.source = LibrarySource::Collection { id, name, files };
        self.selection.clear();
        self.expanded_groups.clear();
        self.reset_transient_map_state();
        self.request_listing();
    }

    /// Syncs the active Collection source after a `SettingsUpdate::CollectionsUpdated`.
    /// Clears the source if the active Collection was deleted, updates its
    /// display name if renamed, and re-lists if its member paths changed.
    pub fn sync_collections(&mut self, collections: &[CollectionRecord]) {
        let LibrarySource::Collection {
            id,
            name: current_name,
            files: current_files,
        } = &self.source
        else {
            return;
        };
        let active_id = *id;
        match collections.iter().find(|col| col.id == active_id) {
            Some(updated) => {
                let paths_changed = updated.paths != *current_files;
                let name_changed = updated.name != *current_name;
                if paths_changed {
                    self.source = LibrarySource::Collection {
                        id: updated.id,
                        name: updated.name.clone(),
                        files: updated.paths.clone(),
                    };
                    self.request_listing();
                } else if name_changed {
                    self.source = LibrarySource::Collection {
                        id: updated.id,
                        name: updated.name.clone(),
                        files: updated.paths.clone(),
                    };
                }
            }
            None => {
                self.source = LibrarySource::None;
                self.selection.clear();
                self.request_listing();
            }
        }
    }

    pub fn active_collection(&self) -> Option<(i64, &str)> {
        match &self.source {
            LibrarySource::Collection { id, name, .. } => Some((*id, name.as_str())),
            _ => None,
        }
    }

    pub fn is_recent_imports(&self) -> bool {
        matches!(self.source, LibrarySource::RecentImports(_))
    }

    pub fn has_source(&self) -> bool {
        !matches!(self.source, LibrarySource::None)
    }

    pub fn selection_len(&self) -> usize {
        self.selection.len()
    }

    pub fn primary_selected(&self) -> Option<&Path> {
        self.selection.primary()
    }

    pub fn selected_paths(&mut self) -> Vec<PathBuf> {
        self.ensure_visible_fresh();
        self.selection.ordered_paths(&self.ordered_slot_paths)
    }

    pub fn selected_importable_paths(&mut self) -> Vec<PathBuf> {
        self.selected_paths()
            .into_iter()
            .filter(|path| loader::is_importable_image(path))
            .collect()
    }

    pub fn sync_external_selection(&mut self, path: Option<&Path>) {
        match path {
            Some(path) => {
                if self.selection.len() != 1 || self.selection.primary() != Some(path) {
                    self.selection.select_single(path.to_path_buf());
                }
            }
            None => self.selection.clear(),
        }
    }

    pub fn all_groups(&self) -> &HashMap<PathBuf, GroupMembership> {
        &self.sidecar_groups
    }

    pub fn collapsed_groups_in_paths(&self, paths: &[PathBuf]) -> Vec<CollapsedTrashGroup> {
        let selected_set: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
        let mut out = Vec::new();
        for slot in &self.display_slots {
            if let DisplaySlot::CollapsedGroup {
                group_id,
                cover,
                members,
            } = slot
            {
                if selected_set.contains(cover.as_path()) {
                    out.push(CollapsedTrashGroup {
                        group_id: *group_id,
                        cover: cover.clone(),
                        members: members.clone(),
                    });
                }
            }
        }
        out
    }

    /// When `cover_path` currently represents a collapsed `Image Group`
    /// containing at least 2 RAW/DNG members, returns all of its members so
    /// the user can launch HDR or Focus stacking directly on an existing group.
    pub fn collapsed_group_members_for_stack(&self, cover_path: &Path) -> Option<Vec<PathBuf>> {
        for slot in &self.display_slots {
            if let DisplaySlot::CollapsedGroup { cover, members, .. } = slot {
                if cover == cover_path {
                    let raw_count = members.iter().filter(|p| loader::is_raw_path(p)).count();
                    if raw_count >= 2 {
                        return Some(members.clone());
                    }
                }
            }
        }
        None
    }

    /// Reloads the active Library folder/source listing from disk while keeping
    /// the user's current filters and expanded groups intact.
    pub fn refresh_listing(&mut self) {
        self.request_listing();
    }

    pub fn selection_stats(&mut self) -> SelectionStats {
        let paths = self.selected_paths();
        let count = paths.len();
        if count == 0 {
            return SelectionStats::default();
        }
        let raw_count = paths.iter().filter(|p| loader::is_raw_path(p)).count();
        let any_in_group = paths.iter().any(|p| self.sidecar_groups.contains_key(p));

        let first_rating = self.effective_rating(&paths[0]).unwrap_or(0);
        let shared_rating = paths
            .iter()
            .all(|p| self.effective_rating(p).unwrap_or(0) == first_rating)
            .then_some(first_rating);

        let first_cull = self.cull_flag(&paths[0]);
        let shared_cull = paths
            .iter()
            .all(|p| self.cull_flag(p) == first_cull)
            .then_some(first_cull);

        // Aggregate per-tag presence counts across the selection (case-insensitive).
        let mut tag_map: HashMap<String, (String, usize)> = HashMap::new();
        for p in &paths {
            if let Some(tags) = self.sidecar_tags.get(p) {
                let mut seen_in_photo = HashSet::new();
                for tag in tags {
                    let lower = tag.to_lowercase();
                    if seen_in_photo.insert(lower.clone()) {
                        tag_map
                            .entry(lower)
                            .and_modify(|(_, c)| *c += 1)
                            .or_insert_with(|| (tag.clone(), 1));
                    }
                }
            }
        }
        let mut tag_counts: Vec<(String, usize)> = tag_map.into_values().collect();
        tag_counts.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
        });

        SelectionStats {
            count,
            raw_count,
            shared_rating,
            shared_cull,
            any_in_group,
            tag_counts,
        }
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
        !self.current_filter().is_empty() || self.map_bounds_filter.is_some()
    }

    fn active_menu_filter_count(&self) -> usize {
        let mut count = 0;
        if self.file_type_filter != FileTypeFilter::Any {
            count += 1;
        }
        if self.cull_filter != CullFlagFilter::Any {
            count += 1;
        }
        if self.edited_filter != EditedFilter::Any {
            count += 1;
        }
        if self.gps_filter != GpsFilter::Any {
            count += 1;
        }
        if self.camera_filter.is_some() {
            count += 1;
        }
        if self.lens_filter.is_some() {
            count += 1;
        }
        if self.minimum_rating.is_some() {
            count += 1;
        }
        if self.maximum_rating.is_some() {
            count += 1;
        }
        if !self.date_range_filter.is_any() {
            count += 1;
        }
        if !self.tag_filter.is_any() {
            count += 1;
        }
        count
    }

    pub fn clear_filters(&mut self) {
        if self.has_active_filters() {
            self.filename_query.clear();
            self.date_range_filter = DateRangeFilter::Any;
            self.custom_date_from.clear();
            self.custom_date_to.clear();
            self.tag_filter = TagFilter::Any;
            self.file_type_filter = FileTypeFilter::Any;
            self.cull_filter = CullFlagFilter::Any;
            self.edited_filter = EditedFilter::Any;
            self.gps_filter = GpsFilter::Any;
            self.camera_filter = None;
            self.lens_filter = None;
            self.minimum_rating = None;
            self.maximum_rating = None;
            self.map_bounds_filter = None;
            self.files_dirty = true;
            if self.is_server_filtered_source() {
                self.request_index_requery_silent();
            }
        }
    }

    /// Applies `Flag: Unflagged` cleanly (clearing competing filters so the
    /// resulting Working Set matches the Readiness Strip's unflagged count).
    pub fn apply_unflagged_cull_filter(&mut self) {
        self.filename_query.clear();
        self.date_range_filter = DateRangeFilter::Any;
        self.custom_date_from.clear();
        self.custom_date_to.clear();
        self.tag_filter = TagFilter::Any;
        self.file_type_filter = FileTypeFilter::Any;
        self.cull_filter = CullFlagFilter::Unflagged;
        self.edited_filter = EditedFilter::Any;
        self.gps_filter = GpsFilter::Any;
        self.camera_filter = None;
        self.lens_filter = None;
        self.minimum_rating = None;
        self.maximum_rating = None;
        self.map_bounds_filter = None;
        self.files_dirty = true;
        if self.is_server_filtered_source() {
            self.request_index_requery_silent();
        }
        self.ensure_visible_fresh();
    }

    fn filter_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(q) = self.current_filter().normalized_filename_query() {
            parts.push(format!("\"{q}\""));
        }
        if !self.date_range_filter.is_any() {
            parts.push(self.date_range_filter.label());
        }
        if !self.tag_filter.is_any() {
            parts.push(format!("Tags: {}", self.tag_filter.label()));
        }
        if self.file_type_filter != FileTypeFilter::Any {
            parts.push(self.file_type_filter.label().to_string());
        }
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
        match (self.minimum_rating, self.maximum_rating) {
            (Some(min), Some(max)) if min == max => parts.push(format!("{min}★")),
            (Some(min), Some(max)) => parts.push(format!("{min}-{max}★")),
            (Some(min), None) => parts.push(format!("{min}+★")),
            (None, Some(0)) => parts.push("Unrated".to_string()),
            (None, Some(max)) => parts.push(format!("0-{max}★")),
            (None, None) => {}
        }
        if self.map_bounds_filter.is_some() {
            parts.push("Map area".to_string());
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    fn ensure_visible_fresh(&mut self) {
        if self.files_dirty {
            self.visible_files = self.filtered_sorted_files();
            self.display_slots = library_groups::build_display_slots(
                &self.visible_files,
                &self.sidecar_groups,
                &self.expanded_groups,
                &self.metadata,
            );
            self.ordered_slot_paths = self.compute_visual_slot_order();
            self.selection.retain_visible(&self.ordered_slot_paths);
            self.files_dirty = false;
        }
    }

    /// Computes slot primary paths in the exact visual order rendered on screen
    /// (respecting `separate_by_folder`), so Shift+Click and Arrow keys match
    /// the visual grid 1:1.
    fn compute_visual_slot_order(&self) -> Vec<PathBuf> {
        if !self.separate_by_folder {
            return self
                .display_slots
                .iter()
                .map(|slot| slot.path().to_path_buf())
                .collect();
        }
        let mut ordered = Vec::with_capacity(self.display_slots.len());
        match &self.source {
            LibrarySource::Folder(folder) => {
                let (direct, subdirs) =
                    library_groups::partition_slots_by_folder(folder, &self.display_slots);
                for slot in direct {
                    ordered.push(slot.path().to_path_buf());
                }
                for (_, section) in subdirs {
                    for slot in section {
                        ordered.push(slot.path().to_path_buf());
                    }
                }
            }
            LibrarySource::AllPhotos
            | LibrarySource::Timeline(_)
            | LibrarySource::RecentImports(_)
            | LibrarySource::Collection { .. }
            | LibrarySource::SmartCollection { .. } => {
                let sections = library_groups::partition_slots_by_parent(&self.display_slots);
                for (_, section) in sections {
                    for slot in section {
                        ordered.push(slot.path().to_path_buf());
                    }
                }
            }
            LibrarySource::None => {}
        }
        ordered
    }

    /// Ordered list of importable images currently in the flat Working Set
    /// (ADR-0001 / ADR-0003: unaffected by Image Group collapse state).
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
        let (source_label, source_tooltip, is_recent_imports, is_collection) = match &self.source {
            LibrarySource::None => (None, None, false, false),
            LibrarySource::AllPhotos => (
                Some("All Photos".to_string()),
                Some("All indexed photos across configured library roots".to_string()),
                false,
                false,
            ),
            LibrarySource::Folder(folder) => {
                let label = folder
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| folder.display().to_string());
                (Some(label), Some(folder.display().to_string()), false, false)
            }
            LibrarySource::RecentImports(_) => (
                Some("Recently Imported".to_string()),
                Some("Files imported in the last 24 hours".to_string()),
                true,
                false,
            ),
            LibrarySource::Timeline(scope) => (
                Some(scope.label()),
                Some(format!("Timeline: {}", scope.label())),
                false,
                false,
            ),
            LibrarySource::Collection { name, .. } => (
                Some(name.clone()),
                Some(format!("Collection: {name}")),
                false,
                true,
            ),
            LibrarySource::SmartCollection { name, .. } => (
                Some(name.clone()),
                Some(format!("Smart Collection: {name}")),
                false,
                true,
            ),
        };
        let total_count = if let Some(readiness) = self.index_readiness {
            readiness.total_images
        } else {
            self.files
                .iter()
                .filter(|path| loader::is_importable_image(path))
                .count()
        };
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
            is_collection,
        }
    }

    /// Source-level readiness counts across all importable images in the
    /// active Library Source (never narrowed by active filters).
    pub fn readiness_counts(&self) -> ReadinessCounts {
        if let Some(counts) = self.index_readiness {
            return counts;
        }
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
            LibrarySource::None
            | LibrarySource::AllPhotos
            | LibrarySource::Timeline(_)
            | LibrarySource::RecentImports(_)
            | LibrarySource::Collection { .. }
            | LibrarySource::SmartCollection { .. } => None,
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
            LibrarySource::AllPhotos
            | LibrarySource::Timeline(_)
            | LibrarySource::SmartCollection { .. } => {
                self.files.iter().any(|path| path == file)
            }
            LibrarySource::Folder(folder) => {
                if self.include_subfolders {
                    file.starts_with(folder)
                } else {
                    parent == folder
                }
            }
            LibrarySource::RecentImports(requested)
            | LibrarySource::Collection {
                files: requested, ..
            } => {
                requested.iter().any(|path| path == file)
                    || self.files.iter().any(|path| path == file)
            }
        };
        if !covered {
            self.request_folder(parent.to_path_buf());
        }
    }

    /// Returns the flat sorted/filtered files, thumbnail textures, and GPS map
    /// for the Develop filmstrip.
    pub fn filmstrip_items(&mut self) -> FilmstripItems<'_> {
        self.ensure_visible_fresh();
        FilmstripItems {
            files: &self.visible_files,
            thumbs: &self.thumbs,
            has_gps: &self.has_gps,
            metadata: &self.metadata,
            rating_overrides: &self.sidecar_rating_overrides,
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

    pub fn persistent_settings(&self) -> (bool, bool, bool, LibrarySort, bool) {
        (
            self.include_subfolders,
            self.separate_by_folder,
            self.show_only_images,
            self.sort_by.to_pref(),
            self.sort_asc,
        )
    }

    /// Applies browsing preference toggles edited in Settings and refreshes
    /// the current Library view when any toggle changed.
    pub fn apply_browsing_preferences(
        &mut self,
        include_subfolders: bool,
        separate_by_folder: bool,
        show_only_images: bool,
    ) {
        let query_changed = self.include_subfolders != include_subfolders
            || self.show_only_images != show_only_images;
        let layout_changed = self.separate_by_folder != separate_by_folder;
        self.include_subfolders = include_subfolders;
        self.separate_by_folder = separate_by_folder;
        self.show_only_images = show_only_images;
        if query_changed {
            self.request_listing();
        } else if layout_changed {
            self.files_dirty = true;
        }
    }

    /// Drops in-memory Library thumbnail textures (and loaded-key tracking)
    /// after the user clears the Library Index thumbnail cache.
    pub fn clear_thumbnail_textures(&mut self) {
        self.thumbs.clear();
        self.loaded_thumb_keys.clear();
    }

    pub fn map_provider(&self) -> TileProvider {
        self.map_state
            .as_ref()
            .map(GpsMapState::provider)
            .unwrap_or(self.map_provider)
    }

    pub fn set_map_provider(&mut self, provider: TileProvider) {
        self.map_provider = provider;
        if let Some(map) = self.map_state.as_mut() {
            map.set_provider(provider);
        }
    }

    pub fn set_map_policy(&mut self, policy: MapTilePolicy) {
        self.map_policy = policy;
        if let Some(map) = self.map_state.as_mut() {
            map.set_policy(policy);
        }
    }

    pub fn clear_map_tile_textures(&mut self) {
        if let Some(map) = self.map_state.as_mut() {
            map.clear_tile_textures();
        }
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

    pub fn apply_sidecar_edits(
        &mut self,
        path: &Path,
        edits: Vec<VirtualEditSummary>,
        has_edits: bool,
    ) {
        let prev_edited = self.sidecar_has_edits.insert(path.to_path_buf(), has_edits);
        let prev_count = self.edit_count(path);
        let next_count = edits.len().max(1);
        if edits.len() > 1 {
            self.sidecar_edits.insert(path.to_path_buf(), edits);
        } else {
            self.sidecar_edits.remove(path);
        }
        if prev_edited != Some(has_edits) || prev_count != next_count {
            self.files_dirty = true;
        }
    }

    pub fn virtual_edits(&self, path: &Path) -> Option<&[VirtualEditSummary]> {
        self.sidecar_edits
            .get(path)
            .filter(|edits| edits.len() > 1)
            .map(Vec::as_slice)
    }

    pub fn edit_count(&self, path: &Path) -> usize {
        self.sidecar_edits
            .get(path)
            .map_or(1, |edits| edits.len().max(1))
    }

    /// Snapshot of per-photo Virtual Edit summaries (`>1` edit) for `ExportWorkspace`.
    pub fn snapshot_virtual_edits(&self) -> HashMap<PathBuf, Vec<VirtualEditSummary>> {
        self.sidecar_edits
            .iter()
            .filter(|(_, edits)| edits.len() > 1)
            .map(|(path, edits)| (path.clone(), edits.clone()))
            .collect()
    }

    pub fn apply_sidecar_group(
        &mut self,
        path: &Path,
        group_id: Option<Uuid>,
        group_cover: bool,
    ) {
        match group_id {
            Some(gid) => {
                self.sidecar_groups.insert(
                    path.to_path_buf(),
                    GroupMembership {
                        group_id: gid,
                        is_cover: group_cover,
                    },
                );
            }
            None => {
                self.sidecar_groups.remove(path);
            }
        }
        self.files_dirty = true;
    }

    pub fn apply_sidecar_tags(&mut self, path: &Path, tags: Vec<String>) {
        if tags.is_empty() {
            self.sidecar_tags.remove(path);
        } else {
            self.sidecar_tags.insert(path.to_path_buf(), tags);
        }
        if !self.tag_filter.is_any() || !self.filename_query.trim().is_empty() {
            self.files_dirty = true;
        }
    }

    pub fn sidecar_tags(&self, path: &Path) -> &[String] {
        self.sidecar_tags
            .get(path)
            .map(Vec::as_slice)
            .unwrap_or(&[])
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

    pub fn current_generation(&self) -> u64 {
        self.generation
    }

    /// Updates the desired active-edit thumbnail key for `path` without
    /// evicting its existing GPU texture. Returns `true` if the currently
    /// loaded thumbnail key does not match `key` and should be refreshed.
    pub fn set_active_edit_key(&mut self, path: &Path, key: Option<(Uuid, i64)>) -> bool {
        self.active_edit_keys.insert(path.to_path_buf(), key);
        self.loaded_thumb_keys.get(path) != Some(&key)
    }

    /// Uploads a rendered active-edit thumbnail directly into `thumbs` (used by
    /// Develop zero-decode capture and `EditThumbWorker`), guarding against
    /// stale edits when the photo's active edit has already moved on.
    pub fn apply_rendered_edit_thumb(
        &mut self,
        ctx: &egui::Context,
        path: &Path,
        edit_id: Uuid,
        adjustments_hash: i64,
        thumb: &ThumbImage,
    ) {
        let key = Some((edit_id, adjustments_hash));
        if let Some(expected) = self.active_edit_keys.get(path) {
            if *expected != key {
                return;
            }
        }
        let texture = ctx.load_texture(
            format!("lowlab-library-thumb:{}", path.display()),
            egui::ColorImage::from_rgb(thumb.size, &thumb.rgb8),
            egui::TextureOptions::LINEAR,
        );
        self.thumbs.insert(path.to_path_buf(), Some(texture));
        self.loaded_thumb_keys.insert(path.to_path_buf(), key);
        ctx.request_repaint();
    }

    /// Re-requests thumbnails from `IndexWorker` for specific paths in the
    /// current listing without evicting their visible textures first.
    pub fn request_thumb_refresh_for_paths(&self, paths: Vec<PathBuf>) {
        let Some(handle) = self.index_handle.as_ref() else {
            return;
        };
        let relevant: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| self.active_edit_keys.contains_key(p) || self.thumbs.contains_key(p))
            .collect();
        if !relevant.is_empty() {
            handle.request_thumbnails(self.generation, relevant);
        }
    }

    /// Applies an `IndexUpdate::QueryResult` produced by `IndexWorker`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_index_query(
        &mut self,
        generation: u64,
        rows: Vec<IndexedImageRow>,
        non_image_files: Vec<PathBuf>,
        missing_files: Vec<PathBuf>,
        offline_paths: HashSet<PathBuf>,
        readiness: IndexReadinessCounts,
        camera_choices: BTreeSet<String>,
        lens_choices: BTreeSet<String>,
        tag_choices: Vec<TagChoice>,
        error: Option<String>,
    ) -> LibraryPollOutcome {
        if generation != self.generation {
            return LibraryPollOutcome::default();
        }
        if let Some(error) = error {
            self.status = ListingState::Failed(error);
            self.metadata_complete = true;
            return LibraryPollOutcome {
                listing_changed: true,
                ..LibraryPollOutcome::default()
            };
        }

        self.files.clear();
        self.metadata.clear();
        self.sidecar_rating_overrides.clear();
        self.sidecar_cull_overrides.clear();
        self.sidecar_has_edits.clear();
        self.sidecar_edits.clear();
        self.sidecar_gps_overrides.clear();
        self.sidecar_groups.clear();
        self.sidecar_tags.clear();
        self.has_gps.clear();
        self.sidecar_errors.clear();
        self.active_edit_keys.clear();
        self.offline_paths = offline_paths;
        self.missing_collection_files =
            if matches!(self.source, LibrarySource::Collection { .. }) {
                missing_files
            } else {
                Vec::new()
            };
        self.camera_choices = camera_choices;
        self.lens_choices = lens_choices;
        self.tag_choices = tag_choices;
        self.index_readiness = if self.is_server_filtered_source() {
            Some(ReadinessCounts::from(readiness))
        } else {
            None
        };

        let mut thumbs_to_fetch = Vec::new();
        for row in rows {
            let path = row.path;
            let desired_key = match (
                row.active_edit_id,
                row.active_edit_is_edited,
                row.active_edit_hash,
            ) {
                (Some(edit_id), true, hash) if hash != 0 => Some((edit_id, hash)),
                _ => None,
            };
            self.active_edit_keys.insert(path.clone(), desired_key);
            if !self.thumbs.contains_key(&path)
                || self.loaded_thumb_keys.get(&path) != Some(&desired_key)
            {
                thumbs_to_fetch.push(path.clone());
            }
            self.files.push(path.clone());
            self.metadata.insert(path.clone(), row.metadata);
            self.sidecar_rating_overrides
                .insert(path.clone(), row.rating_override);
            self.sidecar_cull_overrides
                .insert(path.clone(), row.cull_flag);
            self.sidecar_has_edits.insert(path.clone(), row.has_edits);
            if row.edits.len() > 1 {
                self.sidecar_edits.insert(path.clone(), row.edits);
            }
            self.sidecar_gps_overrides
                .insert(path.clone(), row.gps_override);
            if let Some(gid) = row.group_id {
                self.sidecar_groups.insert(
                    path.clone(),
                    GroupMembership {
                        group_id: gid,
                        is_cover: row.group_cover,
                    },
                );
            }
            if !row.tags.is_empty() {
                self.sidecar_tags.insert(path.clone(), row.tags);
            }
            self.has_gps.insert(path, row.has_gps);
        }
        for path in non_image_files {
            self.files.push(path);
        }

        self.status = ListingState::Ready;
        self.metadata_complete = true;
        self.files_dirty = true;
        self.ensure_visible_fresh();

        if !thumbs_to_fetch.is_empty() {
            if let Some(handle) = self.index_handle.as_ref() {
                handle.request_thumbnails(self.generation, thumbs_to_fetch);
            }
        }

        LibraryPollOutcome {
            listing_changed: true,
            cull_flags_changed: true,
            edits_changed: true,
            gps_changed: true,
        }
    }

    /// Applies one `IndexUpdate::ThumbnailReady` streamed from `IndexWorker`.
    pub fn apply_index_thumb(
        &mut self,
        ctx: &egui::Context,
        generation: u64,
        path: PathBuf,
        image: Option<ThumbImage>,
        rendered_key: Option<(Uuid, i64)>,
    ) {
        if generation != self.generation {
            return;
        }
        let desired_key = self.active_edit_keys.get(&path).copied().flatten();
        if desired_key.is_some()
            && rendered_key.is_none()
            && self.loaded_thumb_keys.get(&path) == Some(&desired_key)
        {
            // Already displaying the up-to-date rendered edit thumbnail; do
            // not regress to a stale base thumbnail.
            return;
        }
        self.thumbs.insert(
            path.clone(),
            image.map(|image| {
                ctx.load_texture(
                    format!("lowlab-library-thumb:{}", path.display()),
                    egui::ColorImage::from_rgb(image.size, &image.rgb8),
                    egui::TextureOptions::LINEAR,
                )
            }),
        );
        self.loaded_thumb_keys.insert(path, rendered_key);
        ctx.request_repaint();
    }

    /// Called when `IndexWorker` commits new/updated/pruned rows. Silently
    /// re-queries if the active Library Source could be affected.
    pub fn on_index_mutated(&mut self, affected_dirs: &[PathBuf]) {
        let relevant = match &self.source {
            LibrarySource::None => false,
            LibrarySource::AllPhotos
            | LibrarySource::Timeline(_)
            | LibrarySource::SmartCollection { .. } => true,
            LibrarySource::Folder(folder) => affected_dirs.iter().any(|dir| {
                if self.include_subfolders {
                    dir.starts_with(folder) || folder.starts_with(dir)
                } else {
                    dir == folder
                }
            }),
            LibrarySource::RecentImports(paths)
            | LibrarySource::Collection { files: paths, .. } => affected_dirs.iter().any(|dir| {
                paths
                    .iter()
                    .any(|p| p.parent().is_some_and(|parent| parent == dir))
            }),
        };
        if relevant {
            self.request_index_requery_silent();
        }
    }

    /// Flushes any debounced filename/date re-query when due.
    pub fn tick_debounced_query(&mut self, ctx: &egui::Context) {
        if let Some(due) = self.debounced_requery_at {
            let now = Instant::now();
            if now >= due {
                self.debounced_requery_at = None;
                self.request_index_requery_silent();
            } else {
                ctx.request_repaint_after(due.saturating_duration_since(now));
            }
        }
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
                    missing_files,
                    error,
                } if generation == self.generation && self.matches_listing_folder(folder.as_deref()) =>
                {
                    self.files = files;
                    self.missing_collection_files =
                        if matches!(self.source, LibrarySource::Collection { .. }) {
                            missing_files
                        } else {
                            Vec::new()
                        };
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
                    ..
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
                    sidecar_edits,
                    sidecar_gps_override,
                    sidecar_group_id,
                    sidecar_group_cover,
                    sidecar_tags,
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
                    if let Some(edits) = sidecar_edits {
                        if edits.len() > 1 {
                            self.sidecar_edits.insert(path.clone(), edits);
                            outcome.edits_changed = true;
                        } else {
                            self.sidecar_edits.remove(&path);
                        }
                    }
                    if let Some(gps_override) = sidecar_gps_override {
                        self.sidecar_gps_overrides
                            .entry(path.clone())
                            .or_insert(gps_override);
                    }
                    if let Some(group_id) = sidecar_group_id {
                        let is_cover = sidecar_group_cover.unwrap_or(false);
                        match group_id {
                            Some(gid) => {
                                self.sidecar_groups.insert(
                                    path.clone(),
                                    GroupMembership {
                                        group_id: gid,
                                        is_cover,
                                    },
                                );
                                self.files_dirty = true;
                            }
                            None => {
                                if self.sidecar_groups.remove(&path).is_some() {
                                    self.files_dirty = true;
                                }
                            }
                        }
                    }
                    if let Some(tags) = sidecar_tags {
                        if tags.is_empty() {
                            self.sidecar_tags.remove(&path);
                        } else {
                            self.sidecar_tags.insert(path.clone(), tags);
                        }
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

    /// Renders the Library workbench and returns any emitted command.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        collections: &[CollectionRecord],
        smart_collections: &[SmartCollectionRecord],
        has_clipboard: bool,
        modal_open: bool,
        export_running: bool,
    ) -> Option<LibraryAction> {
        let mut action = None;
        ui.horizontal(|ui| {
            match &self.source {
                LibrarySource::AllPhotos => {
                    ui.heading("All Photos");
                }
                LibrarySource::Folder(folder) => {
                    ui.heading(folder.display().to_string());
                }
                LibrarySource::RecentImports(_) => {
                    ui.heading("Recently Imported");
                }
                LibrarySource::Timeline(scope) => {
                    ui.heading(format!("Timeline — {}", scope.label()));
                }
                LibrarySource::Collection { name, .. } => {
                    ui.heading(name);
                }
                LibrarySource::SmartCollection { name, .. } => {
                    ui.heading(name);
                    ui.label(
                        egui::RichText::new("Smart Collection")
                            .small()
                            .weak()
                            .italics(),
                    );
                }
                LibrarySource::None => {}
            }

            if !matches!(self.source, LibrarySource::None) {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let prev_mode = self.view_mode;
                    if ui
                        .selectable_label(self.view_mode == LibraryViewMode::Map, "Map")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Browse geotagged photos on an interactive map")
                        .clicked()
                    {
                        self.view_mode = LibraryViewMode::Map;
                    }
                    if ui
                        .selectable_label(self.view_mode == LibraryViewMode::Grid, "Grid")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Browse photos as a thumbnail grid")
                        .clicked()
                    {
                        self.view_mode = LibraryViewMode::Grid;
                    }
                    if prev_mode != self.view_mode {
                        match self.view_mode {
                            LibraryViewMode::Map => {
                                self.map_cluster_paths = None;
                                self.map_needs_fit = true;
                            }
                            LibraryViewMode::Grid => {
                                self.teardown_map();
                            }
                        }
                    }
                });
            }
        });

        if self.index_scanning && self.is_server_filtered_source() {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(12.0));
                ui.label(
                    egui::RichText::new("Indexing library folders — results are updating…")
                        .small()
                        .weak(),
                );
            });
        }

        let old_include_subfolders = self.include_subfolders;
        let old_separate_by_folder = self.separate_by_folder;
        let old_show_only_images = self.show_only_images;

        if matches!(self.status, ListingState::Ready) {
            self.ensure_visible_fresh();
            action = self.readiness_strip(ui, export_running);
        }

        // Non-destructive unavailable-files banner for Collections (ADR-0003).
        if let LibrarySource::Collection { id, .. } = &self.source {
            if !self.missing_collection_files.is_empty() {
                let col_id = *id;
                let missing_count = self.missing_collection_files.len();
                let visuals = ui.visuals().clone();
                egui::Frame::NONE
                    .fill(visuals.widgets.noninteractive.weak_bg_fill)
                    .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(180, 130, 50)))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(10, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{missing_count} {} unavailable on disk",
                                    if missing_count == 1 { "file" } else { "files" }
                                ))
                                .small()
                                .color(egui::Color32::from_rgb(230, 185, 90)),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .small_button("Remove missing")
                                        .on_hover_text(
                                            "Remove missing file paths from this Collection",
                                        )
                                        .clicked()
                                    {
                                        action = Some(LibraryAction::RemoveMissingFromCollection {
                                            collection_id: col_id,
                                            paths: self.missing_collection_files.clone(),
                                        });
                                    }
                                },
                            );
                        });
                    });
                ui.add_space(4.0);
            }
        }

        let old_filename = self.filename_query.clone();
        let old_date_range = self.date_range_filter.clone();
        let old_filters = (
            self.sort_by,
            self.sort_asc,
            self.file_type_filter,
            self.cull_filter,
            self.edited_filter,
            self.gps_filter,
            self.camera_filter.clone(),
            self.lens_filter.clone(),
            self.minimum_rating,
            self.maximum_rating,
            self.tag_filter.clone(),
            self.map_bounds_filter,
        );
        if let Some(toolbar_action) = self.toolbar(ui) {
            action = Some(toolbar_action);
        }
        let text_filter_changed =
            old_filename != self.filename_query || old_date_range != self.date_range_filter;
        let discrete_filter_changed = old_filters
            != (
                self.sort_by,
                self.sort_asc,
                self.file_type_filter,
                self.cull_filter,
                self.edited_filter,
                self.gps_filter,
                self.camera_filter.clone(),
                self.lens_filter.clone(),
                self.minimum_rating,
                self.maximum_rating,
                self.tag_filter.clone(),
                self.map_bounds_filter,
            );
        if old_separate_by_folder != self.separate_by_folder
            || text_filter_changed
            || discrete_filter_changed
        {
            self.files_dirty = true;
            if self.is_server_filtered_source() {
                if text_filter_changed {
                    self.debounced_requery_at = Some(Instant::now() + SEARCH_DEBOUNCE);
                    ui.ctx().request_repaint_after(SEARCH_DEBOUNCE);
                } else if discrete_filter_changed {
                    self.debounced_requery_at = None;
                    self.request_index_requery_silent();
                }
            }
        }
        let needs_relist = match &self.source {
            LibrarySource::Folder(_) => {
                old_include_subfolders != self.include_subfolders
                    || old_show_only_images != self.show_only_images
            }
            LibrarySource::RecentImports(_) | LibrarySource::Collection { .. } => {
                old_show_only_images != self.show_only_images
            }
            LibrarySource::AllPhotos
            | LibrarySource::Timeline(_)
            | LibrarySource::SmartCollection { .. }
            | LibrarySource::None => false,
        };
        if needs_relist {
            self.request_listing();
        }
        ui.separator();

        if let Some(dialog_action) =
            self.show_save_smart_dialog(ui.ctx(), collections, smart_collections)
        {
            action = Some(dialog_action);
        }

        match &self.status {
            ListingState::NoFolder => {
                empty_hint(ui, "Select a folder or Collection in the sidebar.");
                return action;
            }
            ListingState::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    let message = match &self.source {
                        LibrarySource::AllPhotos => "Loading indexed photos…",
                        LibrarySource::Timeline(_) => "Loading timeline…",
                        LibrarySource::RecentImports(_) => "Loading recently imported files…",
                        LibrarySource::Collection { .. } => "Loading Collection…",
                        LibrarySource::SmartCollection { .. } => "Evaluating Smart Collection…",
                        _ => "Scanning folder…",
                    };
                    ui.label(message);
                });
                return action;
            }
            ListingState::Failed(error) => {
                ui.colored_label(egui::Color32::LIGHT_RED, error);
                return action;
            }
            ListingState::Ready => {}
        }

        self.ensure_visible_fresh();
        if self.visible_files.is_empty() && !self.metadata_complete {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading image metadata…");
            });
            return action;
        }
        if self.view_mode == LibraryViewMode::Map {
            if let Some(map_action) = self.show_map_view(ui) {
                action = Some(map_action);
            }
            return action;
        }

        if self.visible_files.is_empty() {
            let hint = match &self.source {
                LibrarySource::AllPhotos if !self.has_active_filters() => {
                    "No indexed photos yet. Add a root folder in the sidebar."
                }
                LibrarySource::RecentImports(_) if self.files.is_empty() => {
                    "No files imported in the last 24 hours."
                }
                LibrarySource::Collection { .. } if self.files.is_empty() => {
                    "This Collection has no images yet. Right-click photos in a folder to add them."
                }
                LibrarySource::SmartCollection { .. } => {
                    "No indexed photos match this Smart Collection."
                }
                _ => "No files match these filters.",
            };
            empty_hint(ui, hint);
            return action;
        }
        if !self.metadata_complete {
            ui.label(
                egui::RichText::new("Reading image metadata…")
                    .weak()
                    .small(),
            );
        }

        // Keyboard navigation & Library shortcuts (when no modal/text input holds focus).
        if action.is_none() {
            action = self.handle_keyboard(ui.ctx(), has_clipboard, modal_open);
        }

        if self
            .visible_files
            .iter()
            .any(|path| !self.thumbs.contains_key(path))
        {
            ui.ctx().request_repaint();
        }

        let scroll_to_primary = std::mem::take(&mut self.scroll_to_primary);
        let mut toggle_group: Option<Uuid> = None;
        let mut select_group_id: Option<Uuid> = None;
        let mut grid_action: Option<LibraryAction> = None;

        egui::ScrollArea::vertical()
            .id_salt("library-grid-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut ctx_ops = GridFrameOps {
                    collections,
                    has_clipboard,
                    active_collection: self.active_collection().map(|(id, name)| (id, name.to_string())),
                    scroll_to_primary,
                    toggle_group: &mut toggle_group,
                    select_group_id: &mut select_group_id,
                    action: &mut grid_action,
                };
                if self.separate_by_folder {
                    match &self.source {
                        LibrarySource::Folder(folder) => {
                            let folder = folder.clone();
                            let slots = self.display_slots.clone();
                            let (direct, groups) =
                                library_groups::partition_slots_by_folder(&folder, &slots);
                            self.show_slot_section(ui, &direct, &mut ctx_ops);
                            for (path, section) in groups {
                                ui.add_space(10.0);
                                ui.heading(
                                    path.strip_prefix(&folder)
                                        .map(|relative| relative.display().to_string())
                                        .unwrap_or_else(|_| path.display().to_string()),
                                );
                                self.show_slot_section(ui, &section, &mut ctx_ops);
                            }
                        }
                        LibrarySource::AllPhotos
                        | LibrarySource::Timeline(_)
                        | LibrarySource::RecentImports(_)
                        | LibrarySource::Collection { .. }
                        | LibrarySource::SmartCollection { .. } => {
                            let slots = self.display_slots.clone();
                            let sections = library_groups::partition_slots_by_parent(&slots);
                            for (index, (parent, section)) in sections.into_iter().enumerate() {
                                if index > 0 {
                                    ui.add_space(10.0);
                                }
                                ui.heading(parent.display().to_string());
                                self.show_slot_section(ui, &section, &mut ctx_ops);
                            }
                        }
                        LibrarySource::None => {}
                    }
                } else {
                    let slots = self.display_slots.clone();
                    let refs: Vec<&DisplaySlot> = slots.iter().collect();
                    self.show_slot_section(ui, &refs, &mut ctx_ops);
                }
            });

        if let Some(gid) = toggle_group {
            self.toggle_group_expanded(gid);
        }
        if let Some(gid) = select_group_id {
            self.expand_and_select_group(gid);
            if grid_action.is_none() {
                grid_action = Some(LibraryAction::SelectionChanged(
                    self.selection.primary().map(Path::to_path_buf),
                ));
            }
        }
        if action.is_none() {
            action = grid_action;
        }
        action
    }

    fn toggle_group_expanded(&mut self, gid: Uuid) {
        if !self.expanded_groups.remove(&gid) {
            self.expanded_groups.insert(gid);
        }
        self.files_dirty = true;
    }

    fn expand_and_select_group(&mut self, gid: Uuid) {
        self.expanded_groups.insert(gid);
        self.files_dirty = true;
        self.ensure_visible_fresh();
        let members: Vec<PathBuf> = self
            .display_slots
            .iter()
            .filter(|slot| slot.group_id() == Some(gid))
            .map(|slot| slot.path().to_path_buf())
            .collect();
        if !members.is_empty() {
            let primary = members.first().cloned();
            self.selection.select_exact(&members, primary);
        }
    }

    fn handle_keyboard(
        &mut self,
        ctx: &egui::Context,
        has_clipboard: bool,
        modal_open: bool,
    ) -> Option<LibraryAction> {
        if modal_open || ctx.egui_wants_keyboard_input() {
            return None;
        }

        let ordered = self.ordered_slot_paths.clone();
        let cols = self.last_grid_columns.max(1);

        let mut nav_delta: Option<(isize, isize, bool)> = None;
        let mut jump_edge: Option<(bool, bool)> = None;
        let mut select_all = false;
        let mut escape = false;
        let mut rating_key: Option<u8> = None;
        let mut toggle_space = false;
        let mut open_enter = false;
        let mut copy_adj = false;
        let mut paste_adj: Option<bool> = None;
        let mut group_cmd: Option<bool> = None; // false = group, true = ungroup
        let mut delete_key = false;

        ctx.input(|input| {
            let cmd = input.modifiers.command || input.modifiers.ctrl;
            let shift = input.modifiers.shift;
            let alt = input.modifiers.alt;

            if cmd && !alt && !shift && input.key_pressed(egui::Key::A) {
                select_all = true;
                return;
            }
            if cmd && !alt && !shift && input.key_pressed(egui::Key::C) {
                copy_adj = true;
                return;
            }
            if cmd && !alt && input.key_pressed(egui::Key::V) {
                paste_adj = Some(shift);
                return;
            }
            if cmd && !alt && input.key_pressed(egui::Key::G) {
                group_cmd = Some(shift);
                return;
            }
            if cmd || alt {
                return;
            }
            if input.key_pressed(egui::Key::ArrowLeft) {
                nav_delta = Some((0, -1, shift));
            } else if input.key_pressed(egui::Key::ArrowRight) {
                nav_delta = Some((0, 1, shift));
            } else if input.key_pressed(egui::Key::ArrowUp) {
                nav_delta = Some((-1, 0, shift));
            } else if input.key_pressed(egui::Key::ArrowDown) {
                nav_delta = Some((1, 0, shift));
            } else if input.key_pressed(egui::Key::Home) {
                jump_edge = Some((false, shift));
            } else if input.key_pressed(egui::Key::End) {
                jump_edge = Some((true, shift));
            } else if input.key_pressed(egui::Key::Escape) {
                escape = true;
            } else if !shift && input.key_pressed(egui::Key::Space) {
                toggle_space = true;
            } else if !shift && input.key_pressed(egui::Key::Enter) {
                open_enter = true;
            } else if !shift && input.key_pressed(egui::Key::Delete) {
                delete_key = true;
            } else if !shift {
                for (key, stars) in [
                    (egui::Key::Num0, 0u8),
                    (egui::Key::Num1, 1),
                    (egui::Key::Num2, 2),
                    (egui::Key::Num3, 3),
                    (egui::Key::Num4, 4),
                    (egui::Key::Num5, 5),
                ] {
                    if input.key_pressed(key) {
                        rating_key = Some(stars);
                        break;
                    }
                }
            }
        });

        if let Some((dr, dc, extend)) = nav_delta {
            if let Some(target) = self.selection.move_grid(dr, dc, cols, &ordered, extend) {
                self.scroll_to_primary = true;
                return Some(LibraryAction::SelectionChanged(Some(target)));
            }
            return None;
        }
        if let Some((to_end, extend)) = jump_edge {
            if let Some(target) = self.selection.jump_edge(to_end, &ordered, extend) {
                self.scroll_to_primary = true;
                return Some(LibraryAction::SelectionChanged(Some(target)));
            }
            return None;
        }
        if select_all && !ordered.is_empty() {
            self.selection.select_all(&ordered);
            return Some(LibraryAction::SelectionChanged(
                self.selection.primary().map(Path::to_path_buf),
            ));
        }
        if escape && self.selection.collapse_to_primary() {
            return Some(LibraryAction::SelectionChanged(
                self.selection.primary().map(Path::to_path_buf),
            ));
        }
        if toggle_space {
            if let Some(primary) = self.selection.primary() {
                if let Some(slot) = self.display_slots.iter().find(|s| s.path() == primary) {
                    if let Some(gid) = slot.group_id() {
                        self.toggle_group_expanded(gid);
                    }
                }
            }
            return None;
        }
        if open_enter {
            if let Some(primary) = self.selection.primary() {
                return Some(LibraryAction::OpenFile(primary.to_path_buf()));
            }
            return None;
        }
        if let Some(stars) = rating_key {
            let paths = self.selection.ordered_paths(&ordered);
            if !paths.is_empty() {
                return Some(LibraryAction::SetRating {
                    paths,
                    rating: stars,
                });
            }
            return None;
        }
        if copy_adj {
            if let Some(primary) = self.selection.primary() {
                return Some(LibraryAction::CopyAdjustments(primary.to_path_buf()));
            }
            return None;
        }
        if let Some(open_picker) = paste_adj {
            let paths = self.selection.ordered_paths(&ordered);
            if has_clipboard && !paths.is_empty() {
                return Some(LibraryAction::PasteAdjustments { paths, open_picker });
            }
            return None;
        }
        if let Some(ungroup) = group_cmd {
            let paths = self.selection.ordered_paths(&ordered);
            if ungroup {
                if paths.iter().any(|p| self.sidecar_groups.contains_key(p)) {
                    return Some(LibraryAction::UngroupPaths(paths));
                }
            } else if paths.len() >= 2 {
                let collapsed_groups = self
                    .collapsed_groups_in_paths(&paths)
                    .into_iter()
                    .map(|g| g.group_id)
                    .collect();
                return Some(LibraryAction::GroupPaths {
                    paths,
                    primary: self.selection.primary().map(Path::to_path_buf),
                    collapsed_groups,
                });
            }
            return None;
        }
        if delete_key {
            let paths = self.selection.ordered_paths(&ordered);
            if !paths.is_empty() {
                let collapsed_groups = self.collapsed_groups_in_paths(&paths);
                return Some(LibraryAction::RequestTrash {
                    paths,
                    collapsed_groups,
                });
            }
        }
        None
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
        let visible_images = self
            .visible_files
            .iter()
            .filter(|path| loader::is_importable_image(path))
            .count();
        let filtered = self.has_active_filters();
        let next_action = (counts.total_images > 0 && self.metadata_complete)
            .then(|| suggested_next_action(&counts))
            .flatten();

        let mut action = None;
        let visuals = ui.visuals().clone();

        ui.add_space(2.0);
        egui::Frame::NONE
            .fill(visuals.widgets.noninteractive.weak_bg_fill)
            .stroke(visuals.widgets.noninteractive.bg_stroke)
            .corner_radius(egui::CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    if counts.total_images == 0 {
                        ui.label(egui::RichText::new("0 photos").strong().weak());
                    } else {
                        if filtered {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Showing {visible_images} of {}",
                                    counts.total_images
                                ))
                                .strong()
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
                                    .strong(),
                            );
                        }

                        ui.label(egui::RichText::new("·").weak());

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
                            ui.add(egui::Spinner::new().size(14.0));
                            ui.label(
                                egui::RichText::new(format!(
                                    "Scanning {}/{}…",
                                    counts.scanned, counts.total_images
                                ))
                                .weak(),
                            );
                        }
                    }

                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            icons::vertical_dots_menu(ui, |ui| {
                                ui.checkbox(&mut self.include_subfolders, "Include subfolders");
                                ui.checkbox(&mut self.separate_by_folder, "Separate by folder");
                                ui.checkbox(&mut self.show_only_images, "Show only images");
                            });

                            if let Some(suggested) = next_action {
                                let (label, enabled, tooltip, target) = match suggested {
                                    ReadinessNextAction::CullUnflagged { count } => (
                                        format!("Cull {count} unflagged"),
                                        true,
                                        "Filter to unflagged photos and open Cull",
                                        LibraryAction::EnterCullUnflagged,
                                    ),
                                    ReadinessNextAction::Develop => (
                                        "Develop".to_string(),
                                        true,
                                        "Open Working Set in Develop",
                                        LibraryAction::EnterDevelop,
                                    ),
                                    ReadinessNextAction::ExportEdited { count } => (
                                        format!("Export {count} edited"),
                                        !export_running,
                                        if export_running {
                                            "Export already in progress"
                                        } else {
                                            "Open Export for edited photos"
                                        },
                                        LibraryAction::EnterExport,
                                    ),
                                };
                                if icons::readiness_handoff_button(ui, &label, enabled, tooltip) {
                                    action = Some(target);
                                }
                            }
                        },
                    );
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

    fn toolbar(&mut self, ui: &mut egui::Ui) -> Option<LibraryAction> {
        let mut action = None;
        let prev_spacing = ui.spacing().item_spacing;
        let prev_pad = ui.spacing().button_padding;
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
        ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
        ui.with_layout(
            egui::Layout::left_to_right(egui::Align::TOP).with_main_wrap(true),
            |ui| {
                // Unified filename / tag search input.
                toolbar_field(ui, 196.0, |ui| {
                    ui.label("Search");
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        let width = if self.filename_query.is_empty() {
                            188.0
                        } else {
                            162.0
                        };
                        ui.add(
                            egui::TextEdit::singleline(&mut self.filename_query)
                                .hint_text("Filename or tag…")
                                .desired_width(width),
                        );
                        if !self.filename_query.is_empty()
                            && icons::inline_close_button(ui, "Clear search").clicked()
                        {
                            self.filename_query.clear();
                        }
                    });
                });

                // Sort key + Asc/Desc SVG arrow toggle.
                toolbar_field(ui, 152.0, |ui| {
                    ui.label("Sort");
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        egui::ComboBox::from_id_salt("library-sort")
                            .width(120.0)
                            .selected_text(self.sort_by.label())
                            .show_ui(ui, |ui| {
                                for option in SortBy::ALL {
                                    ui.selectable_value(
                                        &mut self.sort_by,
                                        option,
                                        option.label(),
                                    );
                                }
                            })
                            .response
                            .on_hover_cursor(egui::CursorIcon::PointingHand);

                        if icons::sort_direction_button(ui, self.sort_asc).clicked() {
                            self.sort_asc = !self.sort_asc;
                        }
                    });
                });

                // Structured multi-facet Filters popover menu.
                let active_menu_count = self.active_menu_filter_count();
                let filters_btn_width = if active_menu_count > 0 { 112.0 } else { 94.0 };
                toolbar_field(ui, filters_btn_width + 4.0, |ui| {
                    ui.label("Filters");
                    let btn_resp = filters_menu_trigger(ui, active_menu_count, filters_btn_width);
                    egui::Popup::from_toggle_button_response(&btn_resp)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                        .show(|ui| {
                            self.show_filters_popover(ui);
                        });
                });

                if self.map_bounds_filter.is_some() {
                    toolbar_field(ui, 98.0, |ui| {
                        ui.label(" ");
                        if ui
                            .button("Map area ×")
                            .on_hover_text("Clear geographic map-area filter")
                            .clicked()
                        {
                            self.map_bounds_filter = None;
                        }
                    });
                }

                if let LibrarySource::SmartCollection { id, query, .. } = &self.source {
                    if self.current_filter() != query.filter {
                        let smart_id = *id;
                        toolbar_field(ui, 110.0, |ui| {
                            ui.label(" ");
                            if ui
                                .button("Update Smart")
                                .on_hover_text("Save current filters back to this Smart Collection")
                                .clicked()
                            {
                                action = Some(LibraryAction::UpdateSmartCollection {
                                    id: smart_id,
                                    query: SmartCollectionQuery::new(self.current_filter()),
                                });
                            }
                        });
                    }
                }

                if self.has_active_filters() {
                    toolbar_field(ui, 104.0, |ui| {
                        ui.label(" ");
                        if ui
                            .button("Save Smart")
                            .on_hover_text("Save current filters as a dynamic Smart Collection")
                            .clicked()
                        {
                            self.save_smart_dialog = Some(SaveSmartDialog {
                                input: String::new(),
                                error: None,
                                focus: true,
                            });
                        }
                    });
                    toolbar_field(ui, 96.0, |ui| {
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
            },
        );
        ui.spacing_mut().button_padding = prev_pad;
        ui.spacing_mut().item_spacing = prev_spacing;
        action
    }

    fn show_filters_popover(&mut self, ui: &mut egui::Ui) {
        const COL_WIDTH: f32 = 212.0;

        let prev_pad = ui.spacing().button_padding;
        let prev_spacing = ui.spacing().item_spacing;
        ui.spacing_mut().button_padding = egui::vec2(8.0, 4.0);
        ui.spacing_mut().item_spacing = egui::vec2(10.0, 8.0);

        egui::Frame::NONE
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                ui.set_min_width(452.0);

                // Header row with title + Clear all action.
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Filters").strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let any_active = self.has_active_filters();
                        if ui
                            .add_enabled(any_active, egui::Button::new("Clear all"))
                            .on_hover_text("Reset all active Library filters")
                            .clicked()
                        {
                            self.clear_filters();
                        }
                    });
                });
                ui.separator();

                let prev_min = self.minimum_rating;
                let prev_max = self.maximum_rating;

                egui::Grid::new("library-filters-grid")
                    .num_columns(2)
                    .spacing(egui::vec2(16.0, 10.0))
                    .show(ui, |ui| {
                        // Row 1: Type | Cull Flag
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new("Type").small().weak());
                            egui::ComboBox::from_id_salt("library-file-type")
                                .width(COL_WIDTH)
                                .selected_text(self.file_type_filter.label())
                                .show_ui(ui, |ui| {
                                    for option in FileTypeFilter::ALL {
                                        ui.selectable_value(
                                            &mut self.file_type_filter,
                                            option,
                                            option.label(),
                                        );
                                    }
                                })
                                .response
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                        });
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new("Cull Flag").small().weak());
                            egui::ComboBox::from_id_salt("library-cull-flag")
                                .width(COL_WIDTH)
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
                        ui.end_row();

                        // Row 2: Edited | GPS
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new("Edited").small().weak());
                            egui::ComboBox::from_id_salt("library-edited")
                                .width(COL_WIDTH)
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
                            ui.label(egui::RichText::new("GPS").small().weak());
                            egui::ComboBox::from_id_salt("library-gps")
                                .width(COL_WIDTH)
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
                        ui.end_row();

                        // Row 3: Min rating | Max rating
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new("Min rating").small().weak());
                            egui::ComboBox::from_id_salt("library-min-rating")
                                .width(COL_WIDTH)
                                .selected_text(self.minimum_rating.map_or_else(
                                    || "Any".to_string(),
                                    |rating| format!("{rating}+★"),
                                ))
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.minimum_rating, None, "Any");
                                    for rating in 1..=5 {
                                        ui.selectable_value(
                                            &mut self.minimum_rating,
                                            Some(rating),
                                            format!("{rating}+★"),
                                        );
                                    }
                                })
                                .response
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                        });
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new("Max rating").small().weak());
                            let max_text = match self.maximum_rating {
                                None => "Any".to_string(),
                                Some(0) => "0★ (Unrated)".to_string(),
                                Some(rating) => format!("Up to {rating}★"),
                            };
                            egui::ComboBox::from_id_salt("library-max-rating")
                                .width(COL_WIDTH)
                                .selected_text(max_text)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.maximum_rating, None, "Any");
                                    ui.selectable_value(
                                        &mut self.maximum_rating,
                                        Some(0),
                                        "0★ (Unrated)",
                                    );
                                    for rating in 1..=5 {
                                        ui.selectable_value(
                                            &mut self.maximum_rating,
                                            Some(rating),
                                            format!("Up to {rating}★"),
                                        );
                                    }
                                })
                                .response
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                        });
                        ui.end_row();

                        // Row 4: Camera | Lens
                        popover_choice_filter(
                            ui,
                            "Camera",
                            COL_WIDTH,
                            &self.camera_choices,
                            &mut self.camera_filter,
                        );
                        popover_choice_filter(
                            ui,
                            "Lens",
                            COL_WIDTH,
                            &self.lens_choices,
                            &mut self.lens_filter,
                        );
                        ui.end_row();

                        // Row 5: Date | Custom From/To
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new("Date").small().weak());
                            egui::ComboBox::from_id_salt("library-date-range")
                                .width(COL_WIDTH)
                                .selected_text(self.date_range_filter.label())
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.date_range_filter,
                                        DateRangeFilter::Any,
                                        "Any",
                                    );
                                    ui.selectable_value(
                                        &mut self.date_range_filter,
                                        DateRangeFilter::LastDays { days: 7 },
                                        "Last 7 days",
                                    );
                                    ui.selectable_value(
                                        &mut self.date_range_filter,
                                        DateRangeFilter::LastDays { days: 30 },
                                        "Last 30 days",
                                    );
                                    ui.selectable_value(
                                        &mut self.date_range_filter,
                                        DateRangeFilter::CurrentYear,
                                        "This year",
                                    );
                                    let is_custom = matches!(
                                        self.date_range_filter,
                                        DateRangeFilter::Custom { .. }
                                    );
                                    if ui.selectable_label(is_custom, "Custom").clicked()
                                        && !is_custom
                                    {
                                        self.date_range_filter = DateRangeFilter::Custom {
                                            from: (!self.custom_date_from.trim().is_empty())
                                                .then(|| self.custom_date_from.clone()),
                                            to: (!self.custom_date_to.trim().is_empty())
                                                .then(|| self.custom_date_to.clone()),
                                        };
                                    }
                                })
                                .response
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                        });
                        ui.vertical(|ui| {
                            if matches!(self.date_range_filter, DateRangeFilter::Custom { .. }) {
                                ui.label(
                                    egui::RichText::new("From / To (YYYY-MM-DD)")
                                        .small()
                                        .weak(),
                                );
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    let r1 = ui.add(
                                        egui::TextEdit::singleline(&mut self.custom_date_from)
                                            .hint_text("2026-01-01")
                                            .desired_width(100.0),
                                    );
                                    let r2 = ui.add(
                                        egui::TextEdit::singleline(&mut self.custom_date_to)
                                            .hint_text("2026-12-31")
                                            .desired_width(100.0),
                                    );
                                    if r1.changed() || r2.changed() {
                                        self.date_range_filter = DateRangeFilter::Custom {
                                            from: (!self.custom_date_from.trim().is_empty())
                                                .then(|| self.custom_date_from.trim().to_string()),
                                            to: (!self.custom_date_to.trim().is_empty())
                                                .then(|| self.custom_date_to.trim().to_string()),
                                        };
                                    }
                                });
                            }
                        });
                        ui.end_row();
                    });

                // Keep Min/Max rating bounds consistent whenever one crosses the other.
                if prev_min != self.minimum_rating {
                    if let (Some(min), Some(max)) = (self.minimum_rating, self.maximum_rating) {
                        if max < min {
                            self.maximum_rating = Some(min);
                        }
                    }
                } else if prev_max != self.maximum_rating {
                    if let (Some(min), Some(max)) = (self.minimum_rating, self.maximum_rating) {
                        if min > max {
                            self.minimum_rating = (max > 0).then_some(max);
                        }
                    }
                }

                ui.add_space(4.0);
                ui.separator();
                ui.label(egui::RichText::new("Tags").small().weak());
                self.show_tag_filter_popover(ui);
            });

        ui.spacing_mut().button_padding = prev_pad;
        ui.spacing_mut().item_spacing = prev_spacing;
    }

    fn show_save_smart_dialog(
        &mut self,
        ctx: &egui::Context,
        collections: &[CollectionRecord],
        smart_collections: &[SmartCollectionRecord],
    ) -> Option<LibraryAction> {
        let mut current_filter = self.current_filter();
        if let LibrarySource::Timeline(scope) = self.source {
            if current_filter.date_range.is_any() {
                current_filter.date_range = scope.to_date_range_filter();
            }
        }
        let dialog = self.save_smart_dialog.as_mut()?;
        let mut emitted = None;
        let mut close = false;

        let modal =
            egui::Modal::new(egui::Id::new("lowlab-save-smart-collection")).show(ctx, |ui| {
                ui.set_min_width(340.0);
                ui.heading("Save Smart Collection");
                ui.add_space(6.0);
                let mut commit = false;
                let response = ui.add(
                    egui::TextEdit::singleline(&mut dialog.input)
                        .hint_text("Smart Collection name")
                        .desired_width(ui.available_width()),
                );
                if dialog.focus {
                    response.request_focus();
                    dialog.focus = false;
                }
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    commit = true;
                }
                if let Some(err) = dialog.error.as_deref() {
                    ui.colored_label(egui::Color32::LIGHT_RED, err);
                }
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Save").clicked() {
                        commit = true;
                    }
                    if ui.button("Cancel").clicked() {
                        ui.close();
                    }
                });
                if commit {
                    match collections::validate_collection_or_smart_name(
                        &dialog.input,
                        collections,
                        smart_collections,
                        None,
                        None,
                    ) {
                        Ok(valid) => {
                            emitted = Some(LibraryAction::CreateSmartCollection {
                                name: valid,
                                query: SmartCollectionQuery::new(current_filter),
                            });
                            ui.close();
                        }
                        Err(msg) => {
                            dialog.error = Some(msg);
                        }
                    }
                }
            });
        if modal.should_close() || emitted.is_some() {
            close = true;
        }
        if close {
            self.save_smart_dialog = None;
        }
        emitted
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
        self.active_edit_keys.remove(path);
        self.loaded_thumb_keys.remove(path);
        self.metadata.remove(path);
        self.sidecar_rating_overrides.remove(path);
        self.sidecar_cull_overrides.remove(path);
        self.sidecar_has_edits.remove(path);
        self.sidecar_edits.remove(path);
        self.sidecar_gps_overrides.remove(path);
        self.sidecar_groups.remove(path);
        self.sidecar_tags.remove(path);
        self.has_gps.remove(path);
        self.sidecar_errors.remove(path);
        self.files_dirty = true;
        match &mut self.source {
            LibrarySource::RecentImports(requested)
            | LibrarySource::Collection {
                files: requested, ..
            } => {
                requested.retain(|file| file != path);
            }
            _ => {}
        }
    }

    fn filtered_sorted_files(&self) -> Vec<PathBuf> {
        let name_query = self.current_filter().normalized_filename_query();
        let now_secs = library_index::current_unix_secs();
        let mut files: Vec<PathBuf> = self
            .files
            .iter()
            .filter(|path| {
                let tags = self.sidecar_tags(path);
                let matches_search = name_query.as_deref().is_none_or(|q| {
                    file_name_lower(path).contains(q)
                        || tags.iter().any(|t| t.to_lowercase().contains(q))
                });
                let matches_bounds = self.map_bounds_filter.is_none_or(|bounds| {
                    self.effective_gps(path)
                        .is_some_and(|(c, _)| bounds_contains(bounds, c))
                });
                matches_search
                    && matches_bounds
                    && self.tag_filter.matches(tags)
                    && self.date_range_filter.matches_timestamp(
                        self.metadata.get(*path).and_then(|m| m.sort_timestamp),
                        now_secs,
                    )
                    && self.file_type_filter.matches(path)
                    && self
                        .cull_filter
                        .matches(self.sidecar_cull_overrides.get(*path).copied())
                    && self.edited_filter.matches(
                        self.sidecar_has_edits.get(*path).copied(),
                        Some(self.edit_count(path)),
                    )
                    && self.gps_filter.matches(self.has_gps.get(*path).copied())
                    && matches_metadata_filters(
                        self.metadata.get(*path),
                        self.camera_filter.as_deref(),
                        self.lens_filter.as_deref(),
                        self.minimum_rating,
                        self.maximum_rating,
                        self.effective_rating(path),
                    )
            })
            .cloned()
            .collect();

        let asc = self.sort_asc;
        files.sort_by(|a, b| {
            let primary = match self.sort_by {
                SortBy::Date => compare_optional(
                    self.metadata.get(a).and_then(|m| m.sort_timestamp),
                    self.metadata.get(b).and_then(|m| m.sort_timestamp),
                    asc,
                ),
                SortBy::Rating => {
                    compare_optional(self.effective_rating(a), self.effective_rating(b), asc)
                }
                SortBy::Filename => {
                    let na = file_name_lower(a);
                    let nb = file_name_lower(b);
                    if asc { na.cmp(&nb) } else { nb.cmp(&na) }
                }
                SortBy::CullFlag => {
                    let ra = cull_sort_rank(self.cull_flag(a));
                    let rb = cull_sort_rank(self.cull_flag(b));
                    if asc { ra.cmp(&rb) } else { rb.cmp(&ra) }
                }
            };
            primary.then_with(|| a.cmp(b))
        });
        files
    }

    fn show_slot_section(
        &mut self,
        ui: &mut egui::Ui,
        slots: &[&DisplaySlot],
        ops: &mut GridFrameOps<'_>,
    ) {
        if slots.is_empty() {
            return;
        }
        let spacing = 8.0;
        let available_width = ui.available_width().max(1.0);
        let columns =
            (((available_width + spacing) / (MIN_CELL_EDGE + spacing)).floor() as usize).max(1);
        self.last_grid_columns = columns;
        let edge = ((available_width - spacing * columns.saturating_sub(1) as f32)
            / columns as f32)
            .clamp(MIN_CELL_EDGE.min(available_width), MAX_CELL_EDGE);

        for row in slots.chunks(columns) {
            ui.horizontal(|ui| {
                for slot in row {
                    self.slot_cell(ui, slot, edge, ops);
                }
            });
        }
    }

    fn slot_cell(
        &mut self,
        ui: &mut egui::Ui,
        slot: &DisplaySlot,
        edge: f32,
        ops: &mut GridFrameOps<'_>,
    ) {
        let path = slot.path().to_path_buf();
        let selected = self.selection.contains(&path);
        let is_primary = self.selection.primary() == Some(path.as_path());
        let id = egui::Id::new(("library-file", &path));
        let cell_size = egui::vec2(edge, edge + LABEL_HEIGHT + ui.spacing().item_spacing.y);

        ui.push_id(id, |ui| {
            ui.allocate_ui_with_layout(
                cell_size,
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    let (rect, response) =
                        ui.allocate_exact_size(egui::vec2(edge, edge), egui::Sense::click());
                    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
                    if ops.scroll_to_primary && is_primary {
                        ui.scroll_to_rect(rect, None);
                    }

                    let painter = ui.painter();

                    // Collapsed Image Group stacked-card edge cue.
                    if slot.is_collapsed_group() {
                        let back_rect = rect.translate(egui::vec2(3.0, -3.0));
                        painter.rect_stroke(
                            back_rect,
                            2.0,
                            egui::Stroke::new(
                                1.5,
                                ui.visuals().widgets.inactive.fg_stroke.color.gamma_multiply(0.45),
                            ),
                            egui::StrokeKind::Inside,
                        );
                    }

                    let thumbnail = self.thumbs.get(&path);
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

                    // Expanded group member shared accent bar on the top edge.
                    if let DisplaySlot::ExpandedGroupMember { is_cover, .. } = slot {
                        let bar_color = if *is_cover {
                            ui.visuals().selection.stroke.color
                        } else {
                            ui.visuals().selection.stroke.color.gamma_multiply(0.55)
                        };
                        let bar_rect = egui::Rect::from_min_max(
                            rect.left_top(),
                            egui::pos2(rect.right(), rect.top() + 3.0),
                        );
                        painter.rect_filled(bar_rect, 1.0, bar_color);
                    }

                    // Selection / hover border.
                    if response.hovered() && !selected {
                        painter.rect_stroke(
                            rect,
                            2.0,
                            ui.visuals().widgets.hovered.bg_stroke,
                            egui::StrokeKind::Middle,
                        );
                    }
                    if selected {
                        let width = if is_primary { 2.5 } else { 1.8 };
                        let color = if is_primary {
                            ui.visuals().selection.stroke.color
                        } else {
                            ui.visuals().selection.stroke.color.gamma_multiply(0.75)
                        };
                        painter.rect_stroke(
                            rect,
                            2.0,
                            egui::Stroke::new(width, color),
                            egui::StrokeKind::Middle,
                        );
                    }

                    if thumbnail.is_none() {
                        ui.put(
                            rect,
                            egui::Spinner::new()
                                .size((edge * 0.25).max(16.0))
                                .color(ui.visuals().weak_text_color()),
                        );
                    }

                    // Top-left: Cull Flag dot (only when flagged).
                    let flag = self.cull_flag(&path);
                    if flag != CullFlag::None {
                        let painter = ui.painter();
                        let center = egui::pos2(rect.left() + 11.0, rect.top() + 11.0);
                        painter.circle_filled(
                            center,
                            6.0,
                            egui::Color32::from_black_alpha(150),
                        );
                        painter.circle_filled(center, 4.2, flag_dot_color(flag));
                    }

                    // Top-right: clickable Group count pill with painted disclosure triangle.
                    let mut pill_clicked = false;
                    let pill_info: Option<(Uuid, String, Option<bool>, &str)> = match slot {
                        DisplaySlot::CollapsedGroup {
                            group_id, members, ..
                        } => Some((
                            *group_id,
                            members.len().to_string(),
                            Some(false),
                            "Expand Image Group (Space)",
                        )),
                        DisplaySlot::ExpandedGroupMember {
                            group_id,
                            index_in_group: 0,
                            group_len,
                            ..
                        } => Some((
                            *group_id,
                            group_len.to_string(),
                            Some(true),
                            "Collapse Image Group (Space)",
                        )),
                        DisplaySlot::ExpandedGroupMember {
                            group_id,
                            index_in_group,
                            group_len,
                            ..
                        } => Some((
                            *group_id,
                            format!("{}/{group_len}", index_in_group + 1),
                            None,
                            "Collapse Image Group (Space)",
                        )),
                        DisplaySlot::Single(_) => None,
                    };
                    if let Some((gid, text, triangle_expanded, tip)) = pill_info {
                        let font = egui::FontId::proportional(11.0);
                        let galley = ui
                            .painter()
                            .layout_no_wrap(text, font, egui::Color32::WHITE);
                        let tri_space = if triangle_expanded.is_some() { 9.0 } else { 0.0 };
                        let pill_size = egui::vec2(galley.size().x + tri_space + 10.0, 18.0);
                        let pill_rect = egui::Rect::from_min_size(
                            egui::pos2(rect.right() - pill_size.x - 5.0, rect.top() + 5.0),
                            pill_size,
                        );
                        let pill_resp = ui
                            .interact(
                                pill_rect,
                                ui.make_persistent_id(("group-pill", &path)),
                                egui::Sense::click(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(tip);
                        let bg = if pill_resp.hovered() {
                            egui::Color32::from_rgba_unmultiplied(40, 110, 190, 225)
                        } else {
                            egui::Color32::from_black_alpha(175)
                        };
                        let painter = ui.painter();
                        painter.rect_filled(pill_rect, 4.0, bg);
                        let text_x = pill_rect.left() + 5.0;
                        let text_w = galley.size().x;
                        painter.galley(
                            egui::pos2(text_x, pill_rect.center().y - galley.size().y * 0.5),
                            galley,
                            egui::Color32::WHITE,
                        );
                        if let Some(is_expanded) = triangle_expanded {
                            let c = egui::pos2(text_x + text_w + 5.5, pill_rect.center().y);
                            let pts = if is_expanded {
                                vec![
                                    egui::pos2(c.x - 3.0, c.y - 1.5),
                                    egui::pos2(c.x + 3.0, c.y - 1.5),
                                    egui::pos2(c.x, c.y + 2.5),
                                ]
                            } else {
                                vec![
                                    egui::pos2(c.x - 1.5, c.y - 3.0),
                                    egui::pos2(c.x + 2.5, c.y),
                                    egui::pos2(c.x - 1.5, c.y + 3.0),
                                ]
                            };
                            painter.add(egui::Shape::convex_polygon(
                                pts,
                                egui::Color32::WHITE,
                                egui::Stroke::NONE,
                            ));
                        }
                        if pill_resp.clicked() {
                            pill_clicked = true;
                            *ops.toggle_group = Some(gid);
                        }
                    }

                    // Offline badge (for cached photos on disconnected roots).
                    if self.offline_paths.contains(&path) {
                        let painter = ui.painter();
                        let galley = painter.layout_no_wrap(
                            "Offline".to_string(),
                            egui::FontId::proportional(10.0),
                            egui::Color32::from_rgb(235, 195, 110),
                        );
                        let pill_size = egui::vec2(galley.size().x + 8.0, 16.0);
                        let pill_rect = egui::Rect::from_min_size(
                            egui::pos2(rect.left() + 5.0, rect.top() + 20.0),
                            pill_size,
                        );
                        painter.rect_filled(
                            pill_rect,
                            3.0,
                            egui::Color32::from_black_alpha(185),
                        );
                        painter.galley(
                            egui::pos2(
                                pill_rect.left() + 4.0,
                                pill_rect.center().y - galley.size().y * 0.5,
                            ),
                            galley,
                            egui::Color32::from_rgb(235, 195, 110),
                        );
                    }

                    // Bottom-left: icon-only Edited SVG badge + clickable Virtual Edit count pill + Tag SVG badge.
                    // Bottom-right: compact star pill.
                    let edited = self.is_edited(&path);
                    let display_rating = self
                        .effective_rating(&path)
                        .filter(|r| (1..=5).contains(r));
                    let mut bottom_left_x = rect.left() + 4.0;
                    if edited {
                        icons::paint_edited_badge(ui, rect);
                        bottom_left_x += 18.0 + 3.0;
                    }
                    if let Some(edits) = self.virtual_edits(&path).map(|e| e.to_vec()) {
                        let count = edits.len();
                        let active_name = edits
                            .iter()
                            .find(|e| e.is_active)
                            .map(|e| e.name.as_str())
                            .unwrap_or("Default");
                        let tooltip = format!("{count} virtual edits · Active: {active_name}");
                        let font = egui::FontId::proportional(10.5);
                        let galley = ui.painter().layout_no_wrap(
                            count.to_string(),
                            font,
                            egui::Color32::WHITE,
                        );
                        let inset = 4.0;
                        let tri_space = 9.0;
                        let pill_size = egui::vec2(galley.size().x + tri_space + 10.0, 18.0);
                        let pill_rect = egui::Rect::from_min_size(
                            egui::pos2(bottom_left_x, rect.bottom() - pill_size.y - inset),
                            pill_size,
                        );
                        bottom_left_x += pill_size.x + 3.0;
                        let edit_pill_resp = ui
                            .interact(
                                pill_rect,
                                ui.make_persistent_id(("virtual-edits-pill", &path)),
                                egui::Sense::click(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(&tooltip);
                        if edit_pill_resp.clicked() {
                            pill_clicked = true;
                        }
                        let bg = if edit_pill_resp.hovered() {
                            egui::Color32::from_rgba_unmultiplied(40, 110, 190, 230)
                        } else {
                            egui::Color32::from_rgba_unmultiplied(15, 24, 34, 215)
                        };
                        let stroke =
                            egui::Stroke::new(1.0, egui::Color32::from_rgb(110, 175, 235));
                        let painter = ui.painter();
                        painter.rect_filled(pill_rect, 4.0, bg);
                        painter.rect_stroke(pill_rect, 4.0, stroke, egui::StrokeKind::Inside);
                        let text_x = pill_rect.left() + 5.0;
                        let text_w = galley.size().x;
                        painter.galley(
                            egui::pos2(text_x, pill_rect.center().y - galley.size().y * 0.5),
                            galley,
                            egui::Color32::WHITE,
                        );
                        icons::paint_disclosure_triangle(
                            painter,
                            egui::pos2(text_x + text_w + 5.5, pill_rect.center().y),
                            true,
                            egui::Color32::WHITE,
                        );

                        egui::Popup::from_toggle_button_response(&edit_pill_resp)
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                            .show(|ui| {
                                ui.set_min_width(160.0);
                                ui.label(
                                    egui::RichText::new("Virtual Edits").small().strong().weak(),
                                );
                                ui.separator();
                                for edit in &edits {
                                    if crate::ui::virtual_edits::show_edit_menu_row(
                                        ui,
                                        &edit.name,
                                        edit.is_active,
                                        edit.is_edited,
                                    )
                                    .clicked()
                                    {
                                        if !edit.is_active {
                                            *ops.action = Some(LibraryAction::SelectVirtualEdit {
                                                path: path.clone(),
                                                edit_id: edit.id,
                                            });
                                        }
                                        ui.close();
                                    }
                                }
                                ui.separator();
                                let active_id = edits
                                    .iter()
                                    .find(|e| e.is_active)
                                    .or_else(|| edits.first())
                                    .map(|e| e.id);
                                if let Some(active_id) = active_id {
                                    if ui.button("Open in Develop").clicked() {
                                        *ops.action =
                                            Some(LibraryAction::OpenVirtualEditInDevelop {
                                                path: path.clone(),
                                                edit_id: active_id,
                                            });
                                        ui.close();
                                    }
                                }
                                if ui.button("Duplicate Active").clicked() {
                                    *ops.action = Some(LibraryAction::CreateVirtualEdit {
                                        paths: vec![path.clone()],
                                        duplicate: true,
                                    });
                                    ui.close();
                                }
                            });
                    }
                    let tile_tags = self.sidecar_tags(&path);
                    if !tile_tags.is_empty() {
                        let tag_rect = icons::paint_tag_badge(ui, rect, bottom_left_x);
                        let tooltip = format!("Tags: {}", tile_tags.join(", "));
                        ui.interact(
                            tag_rect,
                            ui.make_persistent_id(("tag-badge", &path)),
                            egui::Sense::hover(),
                        )
                        .on_hover_text(tooltip);
                    }
                    if let Some(stars) = display_rating {
                        let star_text = "★".repeat(usize::from(stars));
                        let painter = ui.painter();
                        let galley = painter.layout_no_wrap(
                            star_text,
                            egui::FontId::proportional(11.0),
                            STAR_COLOR,
                        );
                        let inset = 4.0;
                        let pill_size = egui::vec2(galley.size().x + 8.0, 18.0);
                        let pill_rect = egui::Rect::from_min_size(
                            egui::pos2(
                                rect.right() - pill_size.x - inset,
                                rect.bottom() - pill_size.y - inset,
                            ),
                            pill_size,
                        );
                        painter.rect_filled(
                            pill_rect,
                            4.0,
                            egui::Color32::from_rgba_unmultiplied(18, 16, 12, 205),
                        );
                        painter.galley(
                            egui::pos2(
                                pill_rect.center().x - galley.size().x * 0.5,
                                pill_rect.center().y - galley.size().y * 0.5,
                            ),
                            galley,
                            STAR_COLOR,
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
                        .on_hover_text(&name);

                    // Primary click / double-click selection & open.
                    if !pill_clicked {
                        if response.double_clicked() || label_response.double_clicked() {
                            self.selection.select_single(path.clone());
                            if ops.action.is_none() {
                                *ops.action = Some(LibraryAction::OpenFile(path.clone()));
                            }
                        } else if response.clicked() || label_response.clicked() {
                            let mods = ui.input(|i| i.modifiers);
                            if mods.shift {
                                let ordered = self.ordered_slot_paths.clone();
                                self.selection.select_range(&path, &ordered);
                            } else if mods.command || mods.ctrl {
                                self.selection.toggle(path.clone());
                            } else {
                                self.selection.select_single(path.clone());
                            }
                            if ops.action.is_none() {
                                *ops.action = Some(LibraryAction::SelectionChanged(
                                    self.selection.primary().map(Path::to_path_buf),
                                ));
                            }
                        }
                    }

                    // Right-click selects unselected cell (or keeps existing multi-selection).
                    if response.secondary_clicked() || label_response.secondary_clicked() {
                        self.selection.ensure_selected_for_context_menu(path.clone());
                        if ops.action.is_none() {
                            *ops.action = Some(LibraryAction::SelectionChanged(
                                self.selection.primary().map(Path::to_path_buf),
                            ));
                        }
                    }

                    // Context menu attached to both thumbnail and filename label.
                    let menu_target = path.clone();
                    let slot_group_id = slot.group_id();
                    let slot_is_collapsed = slot.is_collapsed_group();
                    let show_menu = |ui: &mut egui::Ui| {
                        self.render_cell_context_menu(
                            ui,
                            &menu_target,
                            slot_group_id,
                            slot_is_collapsed,
                            ops,
                        );
                    };
                    response.context_menu(show_menu);
                    label_response.context_menu(|ui| {
                        self.render_cell_context_menu(
                            ui,
                            &menu_target,
                            slot_group_id,
                            slot_is_collapsed,
                            ops,
                        );
                    });
                },
            );
        });
    }

    fn render_cell_context_menu(
        &self,
        ui: &mut egui::Ui,
        clicked_path: &Path,
        slot_group_id: Option<Uuid>,
        slot_is_collapsed: bool,
        ops: &mut GridFrameOps<'_>,
    ) {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        ui.set_min_width(180.0);
        let selected_paths = {
            let paths = self.selection.ordered_paths(&self.ordered_slot_paths);
            if paths.is_empty() {
                vec![clicked_path.to_path_buf()]
            } else {
                paths
            }
        };
        let multi = selected_paths.len() > 1;
        let has_raw = selected_paths.iter().any(|p| loader::is_raw_path(p));

        if ui.button("Open in Develop").clicked() {
            *ops.action = Some(LibraryAction::OpenFile(clicked_path.to_path_buf()));
            ui.close();
        }

        ui.separator();

        ui.menu_button("Cull Flag", |ui| {
            for (flag, label) in [
                (CullFlag::Green, "Green"),
                (CullFlag::Yellow, "Yellow"),
                (CullFlag::Red, "Red"),
                (CullFlag::None, "Clear flag"),
            ] {
                if ui.button(label).clicked() {
                    *ops.action = Some(LibraryAction::SetCullFlag {
                        paths: selected_paths.clone(),
                        flag,
                    });
                    ui.close();
                }
            }
        });

        ui.menu_button("Rating", |ui| {
            for (stars, label) in [
                (5u8, "★★★★★ (5)"),
                (4, "★★★★ (4)"),
                (3, "★★★ (3)"),
                (2, "★★ (2)"),
                (1, "★ (1)"),
                (0, "Clear rating (0)"),
            ] {
                if ui.button(label).clicked() {
                    *ops.action = Some(LibraryAction::SetRating {
                        paths: selected_paths.clone(),
                        rating: stars,
                    });
                    ui.close();
                }
            }
        });

        if ui.button("Tags").clicked() {
            *ops.action = Some(LibraryAction::FocusTagEditor);
            ui.close();
        }

        ui.separator();

        if ui
            .add_enabled(
                loader::is_raw_path(clicked_path),
                egui::Button::new("Copy Adjustments"),
            )
            .clicked()
        {
            *ops.action = Some(LibraryAction::CopyAdjustments(clicked_path.to_path_buf()));
            ui.close();
        }
        if ui
            .add_enabled(
                ops.has_clipboard && has_raw,
                egui::Button::new("Paste Adjustments"),
            )
            .clicked()
        {
            *ops.action = Some(LibraryAction::PasteAdjustments {
                paths: selected_paths.clone(),
                open_picker: false,
            });
            ui.close();
        }
        if ui
            .add_enabled(
                ops.has_clipboard && has_raw,
                egui::Button::new("Choose Adjustments"),
            )
            .clicked()
        {
            *ops.action = Some(LibraryAction::PasteAdjustments {
                paths: selected_paths.clone(),
                open_picker: true,
            });
            ui.close();
        }
        if ui
            .add_enabled(has_raw, egui::Button::new("Apply Preset"))
            .clicked()
        {
            *ops.action = Some(LibraryAction::OpenBatchPresetPicker(selected_paths.clone()));
            ui.close();
        }
        if ui
            .add_enabled(has_raw, egui::Button::new("Reset Edits"))
            .clicked()
        {
            *ops.action = Some(LibraryAction::RequestResetEdits(selected_paths.clone()));
            ui.close();
        }

        if has_raw {
            ui.menu_button("Virtual Edits", |ui| {
                if !multi && loader::is_raw_path(clicked_path) {
                    if let Some(edits) = self.virtual_edits(clicked_path) {
                        for edit in edits {
                            if crate::ui::virtual_edits::show_edit_menu_row(
                                ui,
                                &edit.name,
                                edit.is_active,
                                edit.is_edited,
                            )
                            .clicked()
                            {
                                if !edit.is_active {
                                    *ops.action = Some(LibraryAction::SelectVirtualEdit {
                                        path: clicked_path.to_path_buf(),
                                        edit_id: edit.id,
                                    });
                                }
                                ui.close();
                            }
                        }
                        ui.separator();
                    }
                    if ui.button("New Blank Edit").clicked() {
                        *ops.action = Some(LibraryAction::CreateVirtualEdit {
                            paths: vec![clicked_path.to_path_buf()],
                            duplicate: false,
                        });
                        ui.close();
                    }
                    if ui.button("Duplicate Active Edit").clicked() {
                        *ops.action = Some(LibraryAction::CreateVirtualEdit {
                            paths: vec![clicked_path.to_path_buf()],
                            duplicate: true,
                        });
                        ui.close();
                    }
                } else {
                    if ui.button("New Virtual Edit").clicked() {
                        *ops.action = Some(LibraryAction::CreateVirtualEdit {
                            paths: selected_paths.clone(),
                            duplicate: false,
                        });
                        ui.close();
                    }
                    if ui.button("Duplicate Active Edit").clicked() {
                        *ops.action = Some(LibraryAction::CreateVirtualEdit {
                            paths: selected_paths.clone(),
                            duplicate: true,
                        });
                        ui.close();
                    }
                }
            });
        }

        // Computational Image Stacking (multi-select RAW/DNG OR single collapsed Image Group).
        let stack_targets: Option<Vec<PathBuf>> = if selected_paths.len() >= 2 {
            let raw_count = selected_paths
                .iter()
                .filter(|p| loader::is_raw_path(p))
                .count();
            (raw_count >= 2).then(|| selected_paths.clone())
        } else if slot_is_collapsed {
            self.collapsed_group_members_for_stack(clicked_path)
        } else {
            None
        };
        ui.separator();
        if let Some(targets) = stack_targets {
            ui.menu_button("Stack", |ui| {
                if ui.button("HDR Stack").clicked() {
                    *ops.action = Some(LibraryAction::OpenStackDialog {
                        mode: StackMode::Hdr,
                        paths: targets.clone(),
                    });
                    ui.close();
                }
                if ui.button("Focus Stack").clicked() {
                    *ops.action = Some(LibraryAction::OpenStackDialog {
                        mode: StackMode::Focus,
                        paths: targets.clone(),
                    });
                    ui.close();
                }
            });
        } else {
            ui.add_enabled(
                false,
                egui::Button::new("Stack")
                    .right_text(egui::containers::menu::SubMenuButton::RIGHT_ARROW),
            )
            .on_disabled_hover_text(
                "Select 2 or more RAW/DNG photos (or a collapsed Image Group with 2+ RAWs) to stack",
            );
        }

        // Image Group commands (only emit a leading separator when at least one
        // group command applies so two separators never appear back-to-back).
        let any_in_group = selected_paths
            .iter()
            .any(|p| self.sidecar_groups.contains_key(p));
        let has_group_commands = slot_group_id.is_some() || multi || any_in_group;
        if has_group_commands {
            ui.separator();
            if let Some(gid) = slot_group_id {
                let toggle_label = if slot_is_collapsed {
                    "Expand Group"
                } else {
                    "Collapse Group"
                };
                if ui.button(toggle_label).clicked() {
                    *ops.toggle_group = Some(gid);
                    ui.close();
                }
                if ui.button("Select All in Group").clicked() {
                    *ops.select_group_id = Some(gid);
                    ui.close();
                }
                if !slot_is_collapsed && !multi {
                    let already_cover = self
                        .sidecar_groups
                        .get(clicked_path)
                        .is_some_and(|m| m.is_cover);
                    if ui
                        .add_enabled(!already_cover, egui::Button::new("Set as Group Cover"))
                        .clicked()
                    {
                        *ops.action = Some(LibraryAction::SetGroupCover(clicked_path.to_path_buf()));
                        ui.close();
                    }
                }
            }
            if multi && ui.button("Group Selected").clicked() {
                let collapsed_groups = self
                    .collapsed_groups_in_paths(&selected_paths)
                    .into_iter()
                    .map(|g| g.group_id)
                    .collect();
                *ops.action = Some(LibraryAction::GroupPaths {
                    paths: selected_paths.clone(),
                    primary: Some(clicked_path.to_path_buf()),
                    collapsed_groups,
                });
                ui.close();
            }
            if any_in_group && ui.button("Ungroup").clicked() {
                *ops.action = Some(LibraryAction::UngroupPaths(selected_paths.clone()));
                ui.close();
            }
        }

        ui.separator();

        // Collections submenu.
        ui.menu_button("Collections", |ui| {
            for col in ops.collections {
                if ui.button(format!("Add to {}", col.name)).clicked() {
                    *ops.action = Some(LibraryAction::AddToCollection {
                        collection_id: col.id,
                        paths: selected_paths.clone(),
                    });
                    ui.close();
                }
            }
            if !ops.collections.is_empty() {
                ui.separator();
            }
            if ui.button("New Collection from Selection").clicked() {
                *ops.action = Some(LibraryAction::OpenNewCollectionFromSelection(
                    selected_paths.clone(),
                ));
                ui.close();
            }
            if let Some((col_id, col_name)) = ops.active_collection.as_ref() {
                ui.separator();
                if ui
                    .button(format!("Remove from \"{col_name}\""))
                    .clicked()
                {
                    *ops.action = Some(LibraryAction::RemoveFromCollection {
                        collection_id: *col_id,
                        paths: selected_paths.clone(),
                    });
                    ui.close();
                }
            }
        });

        ui.separator();

        if !multi && ui.button("Show in File Manager").clicked() {
            *ops.action = Some(LibraryAction::ShowInFileManager(
                clicked_path.to_path_buf(),
            ));
            ui.close();
        }
        if ui
            .button(egui::RichText::new("Move to Trash").color(egui::Color32::LIGHT_RED))
            .clicked()
        {
            let collapsed_groups = self.collapsed_groups_in_paths(&selected_paths);
            *ops.action = Some(LibraryAction::RequestTrash {
                paths: selected_paths,
                collapsed_groups,
            });
            ui.close();
        }
    }

    fn matches_listing_folder(&self, response_folder: Option<&Path>) -> bool {
        match (&self.source, response_folder) {
            (LibrarySource::Folder(folder), Some(response)) => folder.as_path() == response,
            (LibrarySource::RecentImports(_) | LibrarySource::Collection { .. }, None) => true,
            _ => false,
        }
    }

    fn active_index_scope(&self) -> Option<IndexScope> {
        match &self.source {
            LibrarySource::None => None,
            LibrarySource::AllPhotos | LibrarySource::SmartCollection { .. } => {
                Some(IndexScope::AllPhotos)
            }
            LibrarySource::Timeline(scope) => Some(IndexScope::Timeline(*scope)),
            LibrarySource::Folder(folder) => Some(IndexScope::Folder {
                path: folder.clone(),
                include_subfolders: self.include_subfolders,
            }),
            LibrarySource::RecentImports(files) | LibrarySource::Collection { files, .. } => {
                Some(IndexScope::ExplicitFiles(files.clone()))
            }
        }
    }

    fn request_index_requery_silent(&mut self) {
        let Some(handle) = self.index_handle.as_ref() else {
            return;
        };
        let Some(scope) = self.active_index_scope() else {
            return;
        };
        self.generation = self.generation.wrapping_add(1);
        let filter = if self.is_server_filtered_source() {
            self.current_filter()
        } else {
            LibraryFilter::default()
        };
        let include_non_images =
            matches!(self.source, LibrarySource::Folder(_)) && !self.show_only_images;
        handle.query(
            self.generation,
            scope,
            filter,
            self.sort_by.to_pref(),
            self.sort_asc,
            include_non_images,
        );
    }

    fn request_listing(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.files.clear();
        self.missing_collection_files.clear();
        self.offline_paths.clear();
        self.index_readiness = None;
        self.metadata.clear();
        self.sidecar_rating_overrides.clear();
        self.sidecar_cull_overrides.clear();
        self.sidecar_has_edits.clear();
        self.sidecar_edits.clear();
        self.sidecar_gps_overrides.clear();
        self.sidecar_groups.clear();
        self.sidecar_tags.clear();
        self.has_gps.clear();
        self.sidecar_errors.clear();
        self.active_edit_keys.clear();
        self.visible_files.clear();
        self.display_slots.clear();
        self.ordered_slot_paths.clear();
        self.files_dirty = false;
        self.camera_choices.clear();
        self.lens_choices.clear();
        self.tag_choices.clear();
        self.debounced_requery_at = None;

        if matches!(self.source, LibrarySource::None) {
            self.status = ListingState::NoFolder;
            self.metadata_complete = true;
            return;
        }
        if let LibrarySource::RecentImports(files) | LibrarySource::Collection { files, .. } =
            &self.source
        {
            if files.is_empty() {
                self.status = ListingState::Ready;
                self.metadata_complete = true;
                return;
            }
        }

        // Primary path: query the persistent SQLite LibraryIndex (instant
        // cached rows + thumbnails), plus non-blocking on-open `VerifyFolder`
        // for Folder sources so externally dropped files appear immediately.
        if let Some(handle) = self.index_handle.as_ref() {
            if let Some(scope) = self.active_index_scope() {
                self.status = ListingState::Loading;
                self.metadata_complete = false;
                let filter = if self.is_server_filtered_source() {
                    self.current_filter()
                } else {
                    LibraryFilter::default()
                };
                let include_non_images =
                    matches!(self.source, LibrarySource::Folder(_)) && !self.show_only_images;
                handle.query(
                    self.generation,
                    scope,
                    filter,
                    self.sort_by.to_pref(),
                    self.sort_asc,
                    include_non_images,
                );
                if let LibrarySource::Folder(folder) = &self.source {
                    handle.verify_folder(folder.clone(), self.include_subfolders);
                }
                return;
            }
        }

        // Fallback path (tests or if IndexWorker failed to spawn).
        let options = ListingOptions {
            include_subfolders: self.include_subfolders,
            images_only: self.show_only_images,
            raw_only: false,
            include_metadata: true,
            compute_fingerprints: false,
        };
        match &self.source {
            LibrarySource::Folder(folder) => {
                self.status = ListingState::Loading;
                self.metadata_complete = false;
                if let Some(worker) = self.worker.as_ref() {
                    worker.request_with_options(folder.clone(), self.generation, options);
                } else {
                    self.status = ListingState::Failed("Library worker unavailable".to_string());
                }
            }
            LibrarySource::RecentImports(files) | LibrarySource::Collection { files, .. } => {
                self.status = ListingState::Loading;
                self.metadata_complete = false;
                if let Some(worker) = self.worker.as_ref() {
                    worker.request_files(files.clone(), self.generation, options);
                } else {
                    self.status = ListingState::Failed("Library worker unavailable".to_string());
                }
            }
            LibrarySource::AllPhotos
            | LibrarySource::Timeline(_)
            | LibrarySource::SmartCollection { .. } => {
                self.status = ListingState::Failed("Library index unavailable".to_string());
                self.metadata_complete = true;
            }
            LibrarySource::None => {}
        }
    }

    fn effective_rating(&self, path: &Path) -> Option<u8> {
        match self.sidecar_rating_overrides.get(path) {
            Some(Some(rating)) => Some(*rating),
            Some(None) | None => self.metadata.get(path).and_then(|metadata| metadata.rating),
        }
    }

    fn show_tag_filter_popover(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let is_any = matches!(self.tag_filter, TagFilter::Any);
            let is_untagged = matches!(self.tag_filter, TagFilter::Untagged);
            if ui.selectable_label(is_any, "Any").clicked() {
                self.tag_filter = TagFilter::Any;
            }
            if ui.selectable_label(is_untagged, "Untagged").clicked() {
                self.tag_filter = TagFilter::Untagged;
            }
            if let TagFilter::Tags { ref mut mode, .. } = self.tag_filter {
                ui.separator();
                ui.selectable_value(mode, TagMatchMode::All, "Match All");
                ui.selectable_value(mode, TagMatchMode::Any, "Match Any");
            }
        });
        ui.separator();

        if self.tag_choices.is_empty() {
            ui.label(egui::RichText::new("No tags in this view.").weak().small());
            return;
        }

        if self.tag_choices.len() > 8 {
            ui.add(
                egui::TextEdit::singleline(&mut self.tag_filter_search)
                    .hint_text("Filter tags…")
                    .desired_width(ui.available_width()),
            );
            ui.add_space(4.0);
        } else if !self.tag_filter_search.is_empty() {
            self.tag_filter_search.clear();
        }

        let needle = self.tag_filter_search.trim().to_lowercase();
        let choices = self.tag_choices.clone();
        egui::ScrollArea::vertical()
            .id_salt("library-tag-filter-scroll")
            .max_height(160.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for choice in &choices {
                    if !needle.is_empty() && !choice.tag_lower.contains(&needle) {
                        continue;
                    }
                    let mut checked = match &self.tag_filter {
                        TagFilter::Tags { tags, .. } => {
                            tags.iter().any(|t| t.to_lowercase() == choice.tag_lower)
                        }
                        TagFilter::Any | TagFilter::Untagged => false,
                    };
                    let label = format!("{} ({})", choice.tag, choice.count);
                    if ui.checkbox(&mut checked, label).changed() {
                        let (mode, mut tags) = match std::mem::take(&mut self.tag_filter) {
                            TagFilter::Tags { mode, tags } => (mode, tags),
                            TagFilter::Any | TagFilter::Untagged => (TagMatchMode::All, Vec::new()),
                        };
                        if checked {
                            if !tags.iter().any(|t| t.to_lowercase() == choice.tag_lower) {
                                tags.push(choice.tag.clone());
                            }
                        } else {
                            tags.retain(|t| t.to_lowercase() != choice.tag_lower);
                        }
                        self.tag_filter = if tags.is_empty() {
                            TagFilter::Any
                        } else {
                            TagFilter::Tags { mode, tags }
                        };
                    }
                }
            });
    }

    fn show_map_view(&mut self, ui: &mut egui::Ui) -> Option<LibraryAction> {
        let mut action = None;
        let ctx = ui.ctx().clone();
        if self.map_state.is_none() {
            self.map_state = Some(GpsMapState::new_with_config(
                ctx.clone(),
                self.map_provider,
                self.map_policy,
            ));
            self.map_needs_fit = true;
        }

        // Collect all geotagged photos in the current filtered Working Set.
        let mut markers = Vec::new();
        let mut all_coords = Vec::new();
        let primary = self.selection.primary().map(Path::to_path_buf);
        for path in &self.visible_files {
            if let Some((coords, _)) = self.effective_gps(path) {
                all_coords.push(coords);
                markers.push(MapMarker {
                    path: path.clone(),
                    coords,
                    is_selected: self.selection.contains(path),
                    is_primary: primary.as_deref() == Some(path.as_path()),
                    is_preview: false,
                });
            }
        }

        if self.map_needs_fit {
            if let Some(bounds) = GeoBounds::from_iter(all_coords.iter().map(|c| (c.latitude, c.longitude))) {
                if let Some(map) = self.map_state.as_mut() {
                    map.fit_bounds(bounds);
                }
            }
            self.map_needs_fit = false;
        }

        // Determine visible-in-viewport photos for the "Show visible in Grid" button
        // and default bottom thumbnail strip.
        let visible_bounds = self
            .map_state
            .as_ref()
            .and_then(GpsMapState::visible_bounds);
        let in_viewport: Vec<PathBuf> = match visible_bounds {
            Some(bounds) => markers
                .iter()
                .filter(|m| bounds_contains(bounds, m.coords))
                .map(|m| m.path.clone())
                .collect(),
            None => markers.iter().map(|m| m.path.clone()).collect(),
        };

        // Top map utility bar.
        ui.horizontal(|ui| {
            let total_visible = self.visible_files.len();
            let geo_count = markers.len();
            ui.label(
                egui::RichText::new(format!("{geo_count} of {total_visible} geotagged"))
                    .small()
                    .weak(),
            );
            if let Some(map) = self.map_state.as_mut() {
                ui.separator();
                let current_provider = map.provider();
                for provider in TileProvider::ALL {
                    if ui
                        .selectable_label(current_provider == provider, provider.label())
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        map.set_provider(provider);
                        self.map_provider = provider;
                    }
                }
                if !all_coords.is_empty()
                    && ui
                        .small_button("Fit all")
                        .on_hover_text("Zoom map to fit all geotagged photos in this view")
                        .clicked()
                {
                    if let Some(bounds) = GeoBounds::from_iter(all_coords.iter().map(|c| (c.latitude, c.longitude))) {
                        map.fit_bounds(bounds);
                    }
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let can_filter_area = visible_bounds.is_some() && !in_viewport.is_empty();
                if ui
                    .add_enabled(
                        can_filter_area,
                        egui::Button::new(format!("Show visible in Grid ({})", in_viewport.len()))
                            .small(),
                    )
                    .on_hover_text("Switch to Grid filtered to photos inside the current map area")
                    .clicked()
                {
                    self.map_bounds_filter = visible_bounds;
                    self.view_mode = LibraryViewMode::Grid;
                    self.teardown_map();
                    self.files_dirty = true;
                }
            });
        });

        if self.view_mode != LibraryViewMode::Map {
            return action;
        }
        ui.add_space(4.0);

        // Allocate map area leaving space for the compact bottom thumbnail strip.
        let strip_total_h = FILMSTRIP_HEIGHT + 28.0;
        let map_h = (ui.available_height() - strip_total_h).max(160.0);
        let map_outcome = ui
            .allocate_ui_with_layout(
                egui::vec2(ui.available_width(), map_h),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    if let Some(map) = self.map_state.as_mut() {
                        map.show_with_options(ui, &markers, None, true)
                    } else {
                        Default::default()
                    }
                },
            )
            .inner;

        if let Some(clicked_paths) = map_outcome.clicked_paths {
            let first = clicked_paths.first().cloned();
            self.selection.select_exact(&clicked_paths, first.clone());
            self.map_cluster_paths = Some(clicked_paths);
            action = Some(LibraryAction::SelectionChanged(first));
        }
        if let Some(double_paths) = map_outcome.double_clicked_paths {
            if double_paths.len() == 1 {
                action = Some(LibraryAction::OpenFile(double_paths[0].clone()));
            } else {
                let cluster_coords: Vec<GpsCoordinates> = double_paths
                    .iter()
                    .filter_map(|p| self.effective_gps(p).map(|(c, _)| c))
                    .collect();
                if let Some(bounds) = GeoBounds::from_iter(cluster_coords.into_iter().map(|c| (c.latitude, c.longitude))) {
                    if let Some(map) = self.map_state.as_mut() {
                        map.fit_bounds(bounds);
                    }
                }
            }
        }

        ui.add_space(4.0);
        ui.separator();

        // Compact bottom thumbnail strip: clicked cluster (if any) or visible-in-viewport photos.
        let showing_cluster = self.map_cluster_paths.is_some();
        let strip_paths: Vec<PathBuf> = match self.map_cluster_paths.as_ref() {
            Some(cluster) => cluster
                .iter()
                .filter(|p| self.visible_files.contains(p))
                .cloned()
                .collect(),
            None => in_viewport,
        };

        // Ensure thumbnails for the strip are requested if missing.
        let missing_thumbs: Vec<PathBuf> = strip_paths
            .iter()
            .filter(|p| !self.thumbs.contains_key(*p))
            .cloned()
            .collect();
        if !missing_thumbs.is_empty() {
            if let Some(handle) = self.index_handle.as_ref() {
                handle.request_thumbnails(self.generation, missing_thumbs);
            }
        }

        ui.horizontal(|ui| {
            let label = if showing_cluster {
                format!("Cluster ({})", strip_paths.len())
            } else {
                format!("In map area ({})", strip_paths.len())
            };
            ui.label(egui::RichText::new(label).small().strong());
            if showing_cluster
                && ui
                    .small_button("Show all in area")
                    .on_hover_text("Show all photos visible in the current map viewport")
                    .clicked()
            {
                self.map_cluster_paths = None;
            }
        });

        let selected_set: HashSet<PathBuf> = self
            .visible_files
            .iter()
            .filter(|p| self.selection.contains(p))
            .cloned()
            .collect();
        let primary_path = self.selection.primary().map(Path::to_path_buf);
        let thumbs = &self.thumbs;
        let metadata = &self.metadata;
        let rating_overrides = &self.sidecar_rating_overrides;
        let (strip_click, strip_double) = self.map_filmstrip.show_map_browser(
            ui,
            &strip_paths,
            thumbs,
            &selected_set,
            primary_path.as_deref(),
            |p| match rating_overrides.get(p) {
                Some(Some(r)) => Some(*r),
                Some(None) | None => metadata.get(p).and_then(|m| m.rating),
            },
        );
        if let Some(path) = strip_double {
            self.selection.select_single(path.clone());
            action = Some(LibraryAction::OpenFile(path));
        } else if let Some(path) = strip_click {
            self.selection.select_single(path.clone());
            action = Some(LibraryAction::SelectionChanged(Some(path)));
        }

        action
    }
}

fn bounds_contains(bounds: GeoBounds, coords: GpsCoordinates) -> bool {
    coords.latitude >= bounds.min_lat
        && coords.latitude <= bounds.max_lat
        && coords.longitude >= bounds.min_lon
        && coords.longitude <= bounds.max_lon
}

struct GridFrameOps<'a> {
    collections: &'a [CollectionRecord],
    has_clipboard: bool,
    active_collection: Option<(i64, String)>,
    scroll_to_primary: bool,
    toggle_group: &'a mut Option<Uuid>,
    select_group_id: &'a mut Option<Uuid>,
    action: &'a mut Option<LibraryAction>,
}

fn flag_dot_color(flag: CullFlag) -> egui::Color32 {
    match flag {
        CullFlag::Red => egui::Color32::from_rgb(220, 60, 60),
        CullFlag::Yellow => egui::Color32::from_rgb(220, 180, 40),
        CullFlag::Green => egui::Color32::from_rgb(70, 170, 80),
        CullFlag::None => egui::Color32::GRAY,
    }
}

fn cull_sort_rank(flag: CullFlag) -> u8 {
    match flag {
        CullFlag::Green => 3,
        CullFlag::Yellow => 2,
        CullFlag::None => 1,
        CullFlag::Red => 0,
    }
}

fn file_name_lower(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

fn compare_optional<T: Ord>(left: Option<T>, right: Option<T>, ascending: bool) -> Ordering {
    match (left, right) {
        (Some(l), Some(r)) => {
            if ascending {
                l.cmp(&r)
            } else {
                r.cmp(&l)
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

const TOOLBAR_FIELD_HEIGHT: f32 = 42.0;

fn toolbar_field(ui: &mut egui::Ui, width: f32, add_contents: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, TOOLBAR_FIELD_HEIGHT),
        egui::Layout::top_down(egui::Align::LEFT),
        add_contents,
    );
}

fn readiness_segment_button(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    dot_color: Option<egui::Color32>,
    tooltip: &str,
) -> bool {
    let font_id = egui::TextStyle::Body.resolve(ui.style());
    let text_color = if active {
        ui.visuals().strong_text_color()
    } else {
        ui.visuals().text_color()
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font_id, text_color);
    let dot_space = if dot_color.is_some() { 13.0 } else { 0.0 };
    let size = egui::vec2(galley.size().x + dot_space + 14.0, 24.0);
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

    let mut x = rect.left() + 7.0;
    if let Some(color) = dot_color {
        painter.circle_filled(egui::pos2(x + 4.0, rect.center().y), 4.0, color);
        x += 13.0;
    }
    let text_pos = egui::pos2(x, rect.center().y - galley.size().y * 0.5);
    painter.galley(text_pos, galley, text_color);
    response.clicked()
}

fn filters_menu_trigger(
    ui: &mut egui::Ui,
    active_count: usize,
    width: f32,
) -> egui::Response {
    let label = if active_count > 0 {
        format!("Filters ({active_count})")
    } else {
        "Filters".to_string()
    };
    let size = egui::vec2(width, 22.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let response = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Open filter options (type, flag, rating range, camera, lens, date, tags)");

    let visuals = ui.visuals();
    let active = active_count > 0;
    let (fill, stroke, text_color) = if active {
        (
            visuals.selection.bg_fill.gamma_multiply(0.75),
            egui::Stroke::new(1.0, visuals.selection.stroke.color),
            visuals.strong_text_color(),
        )
    } else if response.hovered() {
        (
            visuals.widgets.hovered.bg_fill,
            visuals.widgets.hovered.bg_stroke,
            visuals.strong_text_color(),
        )
    } else {
        (
            visuals.widgets.inactive.bg_fill,
            visuals.widgets.inactive.bg_stroke,
            visuals.text_color(),
        )
    };
    let radius = visuals.widgets.inactive.corner_radius;
    let painter = ui.painter();
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(rect, radius, stroke, egui::StrokeKind::Inside);

    let font_id = egui::TextStyle::Button.resolve(ui.style());
    let galley = painter.layout_no_wrap(label, font_id, text_color);
    let text_pos = egui::pos2(rect.left() + 9.0, rect.center().y - galley.size().y * 0.5);
    painter.galley(text_pos, galley, text_color);
    icons::paint_disclosure_triangle(
        painter,
        egui::pos2(rect.right() - 10.0, rect.center().y),
        true,
        text_color,
    );
    response
}

fn popover_choice_filter(
    ui: &mut egui::Ui,
    label: &str,
    width: f32,
    choices: &BTreeSet<String>,
    selected: &mut Option<String>,
) {
    ui.vertical(|ui| {
        ui.label(egui::RichText::new(label).small().weak());
        egui::ComboBox::from_id_salt(("library-filter", label))
            .width(width)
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

#[cfg(test)]
fn matches_minimum_rating(metadata: Option<&ImageMetadata>, minimum: u8) -> bool {
    metadata
        .and_then(|metadata| metadata.rating)
        .is_some_and(|rating| rating >= minimum)
}

fn matches_metadata_filters(
    metadata: Option<&ImageMetadata>,
    camera: Option<&str>,
    lens: Option<&str>,
    minimum_rating: Option<u8>,
    maximum_rating: Option<u8>,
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
    let min_ok = minimum_rating.is_none_or(|minimum| rating.is_some_and(|r| r >= minimum));
    let max_ok = maximum_rating.is_none_or(|maximum| rating.unwrap_or(0) <= maximum);
    min_ok && max_ok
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
    fn unknown_values_sort_after_known_values_both_directions() {
        assert_eq!(compare_optional(Some(9), Some(3), false), Ordering::Less);
        assert_eq!(compare_optional(Some(9), Some(3), true), Ordering::Greater);
        assert_eq!(compare_optional(Some(3), None, false), Ordering::Less);
        assert_eq!(compare_optional(Some(3), None, true), Ordering::Less);
        assert_eq!(compare_optional(None, Some(3), false), Ordering::Greater);
        assert_eq!(compare_optional(None::<u8>, None, false), Ordering::Equal);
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
            None,
            None
        ));
        assert!(!matches_metadata_filters(
            None,
            Some("Nikon D7500"),
            None,
            None,
            None,
            None
        ));
    }

    #[test]
    fn maximum_rating_and_rating_range_filter_and_summarize_cleanly() {
        // Max 0 (Unrated) matches None and Some(0), rejects 1..=5.
        assert!(matches_metadata_filters(None, None, None, None, Some(0), None));
        assert!(matches_metadata_filters(None, None, None, None, Some(0), Some(0)));
        assert!(!matches_metadata_filters(None, None, None, None, Some(0), Some(1)));

        // Max 2 includes unrated, 1★, 2★ and rejects 3★.
        assert!(matches_metadata_filters(None, None, None, None, Some(2), None));
        assert!(matches_metadata_filters(None, None, None, None, Some(2), Some(2)));
        assert!(!matches_metadata_filters(None, None, None, None, Some(2), Some(3)));

        // Min 2 + Max 4 excludes unrated, 1★, and 5★.
        assert!(!matches_metadata_filters(None, None, None, Some(2), Some(4), None));
        assert!(!matches_metadata_filters(None, None, None, Some(2), Some(4), Some(1)));
        assert!(matches_metadata_filters(None, None, None, Some(2), Some(4), Some(2)));
        assert!(matches_metadata_filters(None, None, None, Some(2), Some(4), Some(4)));
        assert!(!matches_metadata_filters(None, None, None, Some(2), Some(4), Some(5)));

        let mut library = LibraryState::new(false, false, true, LibrarySort::Filename, true);
        library.maximum_rating = Some(0);
        assert_eq!(library.filter_summary().as_deref(), Some("Unrated"));
        assert_eq!(library.active_menu_filter_count(), 1);

        library.maximum_rating = Some(3);
        assert_eq!(library.filter_summary().as_deref(), Some("0-3★"));

        library.minimum_rating = Some(2);
        assert_eq!(library.filter_summary().as_deref(), Some("2-3★"));
        assert_eq!(library.active_menu_filter_count(), 2);

        library.minimum_rating = Some(3);
        assert_eq!(library.filter_summary().as_deref(), Some("3★"));
    }

    #[test]
    fn file_type_and_sort_options_filter_and_order_correctly() {
        let mut library = LibraryState::new(false, false, true, LibrarySort::Filename, true);
        let a = PathBuf::from("/photos/Alpha_01.NEF");
        let b = PathBuf::from("/photos/beta_02.jpg");
        let c = PathBuf::from("/photos/Gamma_03.ARW");
        library.files = vec![c.clone(), b.clone(), a.clone()];
        library.sidecar_cull_overrides.insert(a.clone(), CullFlag::Red);
        library.sidecar_cull_overrides.insert(b.clone(), CullFlag::Green);
        library.sidecar_cull_overrides.insert(c.clone(), CullFlag::Yellow);
        library.files_dirty = true;

        assert_eq!(library.working_set_images(), vec![a.clone(), b.clone(), c.clone()]);

        library.sort_asc = false;
        library.files_dirty = true;
        assert_eq!(library.working_set_images(), vec![c.clone(), b.clone(), a.clone()]);

        library.sort_by = SortBy::CullFlag;
        library.files_dirty = true;
        assert_eq!(library.working_set_images(), vec![b.clone(), c.clone(), a.clone()]);

        library.file_type_filter = FileTypeFilter::RawOnly;
        library.files_dirty = true;
        assert!(library.has_active_filters());
        assert_eq!(library.working_set_images(), vec![c, a]);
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
        let mut library = LibraryState::new(true, true, true, LibrarySort::CaptureDate, false);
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
            let _ = library.show(ui, &[], &[], false, false, false);
        });
        output.textures_delta.clear();
        assert_eq!(library.visible_files, vec![image_path.clone()]);
        assert!(library.thumbs[&image_path].is_some());

        drop(library);
        let _ = fs::remove_dir_all(folder);
    }

    #[test]
    fn recent_imports_and_collection_preserve_source_for_member_files() {
        let file_a = PathBuf::from("/photos/shoot1/a.nef");
        let file_b = PathBuf::from("/photos/shoot2/b.nef");
        let mut library = LibraryState::new(true, true, true, LibrarySort::CaptureDate, false);
        library.request_recent_imports(vec![file_a.clone(), file_b.clone()]);
        assert!(library.is_recent_imports());
        assert_eq!(library.folder(), None);

        library.ensure_folder_for_file(&file_a);
        assert!(library.is_recent_imports());

        library.request_collection(7, "Portfolio".to_string(), vec![file_a.clone()]);
        assert_eq!(library.active_collection(), Some((7, "Portfolio")));
        library.ensure_folder_for_file(&file_a);
        assert_eq!(library.active_collection(), Some((7, "Portfolio")));

        let other = PathBuf::from("/photos/archive/c.nef");
        library.ensure_folder_for_file(&other);
        assert_eq!(library.active_collection(), None);
        assert_eq!(library.folder(), Some(Path::new("/photos/archive")));
    }

    #[test]
    fn cull_flag_and_edited_filters_match_expected_variants() {
        assert!(CullFlagFilter::Any.matches(None));
        assert!(CullFlagFilter::Unflagged.matches(Some(CullFlag::None)));
        assert!(!CullFlagFilter::Unflagged.matches(None));
        assert!(CullFlagFilter::Green.matches(Some(CullFlag::Green)));
        assert!(CullFlagFilter::Yellow.matches(Some(CullFlag::Yellow)));
        assert!(CullFlagFilter::Red.matches(Some(CullFlag::Red)));
        assert!(CullFlagFilter::GreenOrYellow.matches(Some(CullFlag::Green)));
        assert!(CullFlagFilter::GreenOrYellow.matches(Some(CullFlag::Yellow)));
        assert!(!CullFlagFilter::GreenOrYellow.matches(Some(CullFlag::Red)));

        assert!(EditedFilter::Any.matches(None, None));
        assert!(EditedFilter::Edited.matches(Some(true), Some(1)));
        assert!(EditedFilter::Unedited.matches(Some(false), Some(1)));
        assert!(EditedFilter::MultipleEdits.matches(Some(false), Some(2)));
        assert!(!EditedFilter::MultipleEdits.matches(Some(true), Some(1)));

        assert!(GpsFilter::Any.matches(None));
        assert!(GpsFilter::Tagged.matches(Some(true)));
        assert!(GpsFilter::Untagged.matches(Some(false)));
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
            unflagged: 0,
            edited: 0,
            ..with_unflagged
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
        let mut library = LibraryState::new(false, false, true, LibrarySort::CaptureDate, false);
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

        library.apply_sidecar_edited(&a, true);
        assert_eq!(library.next_working_set_image(&a, Some(0)), Some(b.clone()));
    }

    #[test]
    fn filmstrip_display_rating_resolves_overrides_embedded_and_cleared_zero() {
        let mut library = LibraryState::new(false, false, true, LibrarySort::CaptureDate, false);
        let embedded_only = PathBuf::from("/photos/embedded.raf");
        let overridden = PathBuf::from("/photos/overridden.nef");
        let cleared = PathBuf::from("/photos/cleared.raf");
        let unrated = PathBuf::from("/photos/unrated.nef");

        library.files = vec![
            embedded_only.clone(),
            overridden.clone(),
            cleared.clone(),
            unrated.clone(),
        ];
        library.metadata.insert(
            embedded_only.clone(),
            ImageMetadata {
                rating: Some(3),
                ..ImageMetadata::default()
            },
        );
        library.metadata.insert(
            cleared.clone(),
            ImageMetadata {
                rating: Some(5),
                ..ImageMetadata::default()
            },
        );
        library.apply_sidecar_rating(&overridden, Some(4));
        library.apply_sidecar_rating(&cleared, Some(0));

        let items = library.filmstrip_items();
        assert_eq!(items.display_rating(&embedded_only), Some(3));
        assert_eq!(items.display_rating(&overridden), Some(4));
        assert_eq!(items.display_rating(&cleared), None);
        assert_eq!(items.display_rating(&unrated), None);
    }

    #[test]
    fn toolbar_stays_single_row_at_normal_width_and_wraps_without_overflow_when_narrow() {
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let mut library = LibraryState::new(true, true, true, LibrarySort::CaptureDate, false);
        library.minimum_rating = Some(2);
        library.maximum_rating = Some(4);

        let measure = |width: f32, lib: &mut LibraryState| -> egui::Rect {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 600.0),
                )),
                ..Default::default()
            };
            let mut toolbar_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let resp = ui.vertical(|ui| {
                        lib.toolbar(ui);
                    });
                    toolbar_rect = resp.response.rect;
                });
            });
            output.textures_delta.clear();
            toolbar_rect
        };

        let narrow = measure(380.0, &mut library);
        let wide = measure(900.0, &mut library);
        assert!(
            narrow.height() >= TOOLBAR_FIELD_HEIGHT * 2.0,
            "narrow toolbar should wrap onto at least 2 rows (got height {})",
            narrow.height()
        );
        assert!(
            narrow.max.x <= 380.0 + 1.0,
            "narrow toolbar must not overflow horizontally (max.x = {})",
            narrow.max.x
        );
        assert!(
            wide.height() < narrow.height(),
            "wide toolbar ({}) should stay on a single row compared to narrow ({})",
            wide.height(),
            narrow.height()
        );
    }

    #[test]
    fn active_edit_thumb_keys_refresh_flicker_free_and_guard_against_stale_base_thumbs() {
        let mut library = LibraryState::new(false, false, true, LibrarySort::CaptureDate, false);
        let ctx = egui::Context::default();
        let path = PathBuf::from("/photos/edit_test.nef");
        let edit_a = Uuid::new_v4();
        let edit_b = Uuid::new_v4();
        let red_thumb = ThumbImage {
            rgb8: vec![220, 20, 20, 220, 20, 20, 220, 20, 20, 220, 20, 20],
            size: [2, 2],
        };
        let gray_thumb = ThumbImage {
            rgb8: vec![120, 120, 120, 120, 120, 120, 120, 120, 120, 120, 120, 120],
            size: [2, 2],
        };

        // 1. Base thumbnail loads initially.
        assert!(library.set_active_edit_key(&path, None));
        library.apply_index_thumb(
            &ctx,
            library.current_generation(),
            path.clone(),
            Some(red_thumb.clone()),
            None,
        );
        assert!(library.thumb_texture(&path).is_some());
        assert!(!library.set_active_edit_key(&path, None));

        // 2. Switching to non-neutral edit_a flags refresh WITHOUT evicting texture.
        assert!(library.set_active_edit_key(&path, Some((edit_a, 101))));
        assert!(library.thumb_texture(&path).is_some());

        // 3. Direct rendered edit thumbnail updates loaded key; stale base thumb must not overwrite it.
        library.apply_rendered_edit_thumb(&ctx, &path, edit_a, 101, &gray_thumb);
        assert!(!library.set_active_edit_key(&path, Some((edit_a, 101))));
        library.apply_index_thumb(
            &ctx,
            library.current_generation(),
            path.clone(),
            Some(red_thumb),
            None,
        );
        assert_eq!(
            library.loaded_thumb_keys.get(&path),
            Some(&Some((edit_a, 101)))
        );

        // 4. Stale rendered thumbnail for edit_a is ignored once edit_b is active.
        assert!(library.set_active_edit_key(&path, Some((edit_b, 202))));
        library.apply_rendered_edit_thumb(&ctx, &path, edit_a, 101, &gray_thumb);
        assert_eq!(
            library.loaded_thumb_keys.get(&path),
            Some(&Some((edit_a, 101)))
        );

        // Drain any egui texture deltas before dropping the headless context.
        let mut output = ctx.run_ui(egui::RawInput::default(), |_| {});
        output.textures_delta.clear();
    }

    fn collect_menu_texts_and_separators(
        shape: &egui::Shape,
        texts: &mut Vec<(String, f32)>,
        separators: &mut Vec<f32>,
    ) {
        match shape {
            egui::Shape::Text(text_shape) => {
                texts.push((
                    text_shape.galley.text().to_owned(),
                    text_shape.visual_bounding_rect().center().y,
                ));
            }
            egui::Shape::LineSegment { points, .. } => {
                if (points[0].y - points[1].y).abs() < 0.5
                    && (points[1].x - points[0].x).abs() > 40.0
                {
                    separators.push(points[0].y);
                }
            }
            egui::Shape::Vec(children) => {
                for child in children {
                    collect_menu_texts_and_separators(child, texts, separators);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn context_menu_shows_disabled_stack_and_never_renders_adjacent_separators() {
        let library = LibraryState::new(false, false, true, LibrarySort::CaptureDate, false);
        let ctx = egui::Context::default();
        let path = PathBuf::from("/photos/single_raw.nef");
        let collections: Vec<CollectionRecord> = Vec::new();
        let mut toggle_group = None;
        let mut select_group_id = None;
        let mut action = None;

        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 600.0),
                )),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let mut ops = GridFrameOps {
                        collections: &collections,
                        has_clipboard: false,
                        active_collection: None,
                        scroll_to_primary: false,
                        toggle_group: &mut toggle_group,
                        select_group_id: &mut select_group_id,
                        action: &mut action,
                    };
                    library.render_cell_context_menu(ui, &path, None, false, &mut ops);
                });
            },
        );
        output.textures_delta.clear();

        let mut texts = Vec::new();
        let mut separators = Vec::new();
        for clipped in &output.shapes {
            collect_menu_texts_and_separators(&clipped.shape, &mut texts, &mut separators);
        }

        assert!(
            texts.iter().any(|(text, _)| text == "Stack"),
            "Stack entry should remain visible (greyed out) for a single ungrouped RAW"
        );
        separators.sort_by(|a, b| a.total_cmp(b));
        assert!(
            separators.len() >= 4,
            "expected multiple section separators, got {}",
            separators.len()
        );
        for pair in separators.windows(2) {
            let has_label_between = texts
                .iter()
                .any(|(_, y)| *y > pair[0] + 1.0 && *y < pair[1] - 1.0);
            assert!(
                has_label_between,
                "found two adjacent separators without any menu item between y={} and y={}",
                pair[0],
                pair[1]
            );
        }
    }
}
