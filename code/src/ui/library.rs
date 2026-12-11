//! Folder-backed Library browser. Directory scans, metadata reads, and
//! thumbnail generation are handled by the background thumbnail worker.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use eframe::egui;

use crate::core::loader::ImageMetadata;
use crate::core::settings::LibrarySort;
use crate::core::sidecar::CullFlag;
use crate::core::thumb_worker::{ListingOptions, ThumbResponse, ThumbWorker};
use crate::ui::cull_dialog::CullDialog;
use crate::ui::icons;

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
    sidecar_errors: HashMap<PathBuf, String>,
    thumbs: HashMap<PathBuf, Option<egui::TextureHandle>>,
    cull_dialog: Option<CullDialog>,
    visible_files: Vec<PathBuf>,
    files_dirty: bool,
    camera_choices: BTreeSet<String>,
    lens_choices: BTreeSet<String>,
    include_subfolders: bool,
    separate_by_folder: bool,
    show_only_images: bool,
    sort_by: SortBy,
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
            sidecar_errors: HashMap::new(),
            thumbs: HashMap::new(),
            cull_dialog: None,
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
            camera_filter: None,
            lens_filter: None,
            minimum_rating: None,
        }
    }

    pub fn request_folder(&mut self, folder: PathBuf) {
        self.source = LibrarySource::Folder(folder);
        self.cull_dialog = None;
        self.request_listing();
    }

    pub fn request_recent_imports(&mut self, files: Vec<PathBuf>) {
        self.source = LibrarySource::RecentImports(files);
        self.cull_dialog = None;
        self.request_listing();
    }

    pub fn is_recent_imports(&self) -> bool {
        matches!(self.source, LibrarySource::RecentImports(_))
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

    /// Returns the sorted/filtered files and thumbnail textures for the
    /// Develop filmstrip, refreshing the visible list if pending metadata or
    /// rating updates marked it dirty.
    pub fn filmstrip_items(
        &mut self,
    ) -> (&[PathBuf], &HashMap<PathBuf, Option<egui::TextureHandle>>) {
        if self.files_dirty {
            self.visible_files = self.filtered_sorted_files();
            self.files_dirty = false;
        }
        (&self.visible_files, &self.thumbs)
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.status, ListingState::Loading)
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

    #[allow(dead_code)]
    pub fn apply_sidecar_cull(&mut self, path: &Path, flag: CullFlag) {
        self.sidecar_cull_overrides.insert(path.to_path_buf(), flag);
        if let Some(dialog) = self.cull_dialog.as_mut() {
            dialog.set_flag(path, flag);
        }
    }

    pub fn cull_flag(&self, path: &Path) -> CullFlag {
        self.sidecar_cull_overrides
            .get(path)
            .copied()
            .unwrap_or(CullFlag::None)
    }

    #[allow(dead_code)]
    pub fn thumb_texture(&self, path: &Path) -> Option<egui::TextureHandle> {
        self.thumbs.get(path).and_then(Clone::clone)
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        let responses = worker.drain_responses();
        let changed = !responses.is_empty();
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
                        self.metadata.insert(path.clone(), metadata);
                    }
                    if let Some(rating_override) = sidecar_rating_override {
                        self.sidecar_rating_overrides
                            .insert(path.clone(), rating_override);
                    }
                    if let Some(flag) = sidecar_cull {
                        self.sidecar_cull_overrides.insert(path.clone(), flag);
                    }
                    if let Some(error) = sidecar_error {
                        self.sidecar_errors.insert(path.clone(), error.clone());
                        eprintln!(
                            "[lowlab] sidecar unavailable for {}: {error}",
                            path.display()
                        );
                    }
                }
                ThumbResponse::Complete { generation } if generation == self.generation => {
                    self.metadata_complete = true;
                    self.files_dirty = true;
                }
                _ => {}
            }
        }
        if changed {
            ctx.request_repaint();
        }
    }

    /// Returns a file selection or open action when the user interacts with a cell.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        selected_file: Option<&Path>,
    ) -> Option<LibraryAction> {
        match &self.source {
            LibrarySource::Folder(folder) => {
                ui.heading(folder.display().to_string());
            }
            LibrarySource::RecentImports(_) => {
                ui.heading("Recently Imported");
            }
            LibrarySource::None => {}
        }
        let old_include_subfolders = self.include_subfolders;
        let old_show_only_images = self.show_only_images;
        let old_filters = (
            self.sort_by,
            self.camera_filter.clone(),
            self.lens_filter.clone(),
            self.minimum_rating,
        );
        self.toolbar(ui);
        if old_filters
            != (
                self.sort_by,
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
                return None;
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
                return None;
            }
            ListingState::Failed(error) => {
                ui.colored_label(egui::Color32::LIGHT_RED, error);
                return None;
            }
            ListingState::Ready => {}
        }

        if self.files_dirty {
            self.visible_files = self.filtered_sorted_files();
            self.files_dirty = false;
        }
        if self.visible_files.is_empty() && !self.metadata_complete {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading image metadata…");
            });
            return None;
        }
        if self.visible_files.is_empty() {
            let hint = if self.is_recent_imports() && self.files.is_empty() {
                "No files imported in the last 24 hours."
            } else {
                "No files match these filters."
            };
            empty_hint(ui, hint);
            return None;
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

        let mut action = None;
        egui::ScrollArea::vertical()
            .id_salt("library-grid-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.separate_by_folder {
                    match &self.source {
                        LibrarySource::Folder(folder) => {
                            let (direct, groups) = group_files(folder, &self.visible_files);
                            action = self.show_file_group(ui, direct.iter().copied(), selected_file);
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
                                    if action.is_none() {
                                        action = Some(group_action);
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
                                    if action.is_none() {
                                        action = Some(group_action);
                                    }
                                }
                            }
                        }
                        LibrarySource::None => {}
                    }
                } else {
                    action = self.show_file_group(ui, self.visible_files.iter(), selected_file);
                }
            });
        action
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
                    if icons::cull_button(ui).clicked() {
                        self.open_cull_dialog();
                    }
                });
            });
    }

    fn open_cull_dialog(&mut self) {
        if self.visible_files.is_empty() {
            return;
        }
        let mut flags = HashMap::new();
        for path in &self.visible_files {
            flags.insert(path.clone(), self.cull_flag(path));
        }
        self.cull_dialog = Some(CullDialog::new(self.visible_files.clone(), flags));
    }

    pub fn show_cull_dialog(&mut self, ctx: &egui::Context) -> Vec<PathBuf> {
        let mut finished = false;
        let mut flagged: Vec<(PathBuf, CullFlag)> = Vec::new();
        let mut deleted: Vec<PathBuf> = Vec::new();
        let mut delete_error: Option<String> = None;
        if let Some(dialog) = self.cull_dialog.as_mut() {
            match dialog.show(ctx, &self.thumbs) {
                crate::ui::cull_dialog::CullDialogAction::Open => {}
                crate::ui::cull_dialog::CullDialogAction::Flagged(path, flag) => {
                    flagged.push((path, flag));
                }
                crate::ui::cull_dialog::CullDialogAction::Deleted(paths) => {
                    deleted.extend(paths);
                }
                crate::ui::cull_dialog::CullDialogAction::DeleteFailed(error) => {
                    delete_error = Some(error);
                }
                crate::ui::cull_dialog::CullDialogAction::Close => finished = true,
            }
        }
        for (path, flag) in flagged {
            self.sidecar_cull_overrides.insert(path, flag);
        }
        for path in &deleted {
            self.files.retain(|file| file != path);
            self.visible_files.retain(|file| file != path);
            self.thumbs.remove(path);
            self.metadata.remove(path);
            self.sidecar_rating_overrides.remove(path);
            self.sidecar_cull_overrides.remove(path);
            self.sidecar_errors.remove(path);
        }
        if !deleted.is_empty() {
            if let LibrarySource::RecentImports(requested) = &mut self.source {
                requested.retain(|file| !deleted.contains(file));
            }
        }
        if let Some(error) = delete_error {
            eprintln!("[lowlab] cull delete failed: {error}");
        }
        if finished {
            self.cull_dialog = None;
        }
        deleted
    }

    fn filtered_sorted_files(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = self
            .files
            .iter()
            .filter(|path| {
                matches_metadata_filters(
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
        self.sidecar_errors.clear();
        self.visible_files.clear();
        self.files_dirty = false;
        self.camera_choices.clear();
        self.lens_choices.clear();

        let options = ListingOptions {
            include_subfolders: self.include_subfolders,
            images_only: self.show_only_images,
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
            let mut output = context.run_ui(egui::RawInput::default(), |ui| library.poll(ui.ctx()));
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
            let _ = library.show(ui, None);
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
}
