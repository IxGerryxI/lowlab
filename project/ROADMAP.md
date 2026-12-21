# LowLab Roadmap

## Completed

- Project initialized; AGENTS.md placed in `code/` (2026-08-26).
- MVP scope confirmed with user (2026-08-26) — see MVP.md.
- **Phase 0 — Bindings spike with `rsraw`** (2026-08-26): all gates passed — decode, metadata, thumbnails, raw-data access, channel-level WB control, color-matrix bypass to camera-linear RGB, static linking (glibc-only deps), performance baselines. See DECISIONS.md "Phase 0 spike results".
- **Phase 1 — Scaffold + load + view** (2026-08-27): vendored rsraw with static-linking patch; Cargo project with `src/ui`, `src/core`, `src/pipeline`; RAW decode on worker with camera-linear RGB integration point; viewport with zoom/pan; texture discipline; release binary 26MB glibc-only.
- **Library, browsing, import, culling, metadata & persistence foundation** (synced 2026-12-02, built ahead of Phases 2 & 3):
  - Multi-panel app shell (header tabs, footer status, left `Folders`/placeholder `Collections`/`Import` sidebar, right metadata + rating sidebar, placeholder Settings dialog).
  - Multi-root folder tree with live recursive filesystem watching (`notify-debouncer-mini`).
  - Async Library thumbnail grid (`ThumbWorker`) with subfolder/grouping/images-only toggles, sorting (capture date / rating), and filtering (camera, lens, min rating).
  - Non-RAW display viewing (JPEG/PNG/WebP/BMP/GIF/TIFF with EXIF orientation) and right-sidebar File/Camera/EXIF/GPS inspector (`kamadak-exif` + LibRaw + Nikon lens table).
  - Modal Import workflow from Linux `/proc/mounts` with live mount watching, thumbnail selection, destination tree + safe subfolder creation, Move/Copy worker, collision skipping, and paired `.lowlab` sidecar transfer.
  - Modal Culling dialog with background preview decoding, Red/Yellow/Green/Clear flags, keyboard shortcuts, filmstrip, grouped drag-and-drop summary, and OS trash deletion.
  - Sidecar v1 foundation (`schema_version = 1`, atomic TOML writes, global `rating_override`/`cull_flag`, UUID-keyed multi-edit `VirtualEdit` backend, debounced async `SidecarWorker`) and right-sidebar 0–5★ rating controls.
  - Global app preferences persisted in bundled SQLite (`rusqlite`, `settings.sqlite3` on a debounced background worker).

- **Phase 2 — Adjustments pipeline & Develop polish** (2026-12-02): 12 mask-ready `f32` linear adjustment stages (Exposure, WB Temp/Tint, Contrast, Highlights, Shadows, Whites, Blacks, Texture, Clarity, Dehaze, Vibrance, Saturation) with swappable `ColorMatrix`; worker-owned `<=2048 px` linear cache + scratch reuse; worker-computed RGB + Luma histogram; gradient slider tracks; Develop bottom filmstrip.
- **Phase 2.5 — Thin 5-Step Develop Workflow Structure** (2026-12-03): 5-chevron workflow bar above the Develop viewport (`Technical → Exposure & WB → Color Grading → Masks → Effects`), step-aware right sidebar, step-grouped sidecar v1 schema (`normalization` + `color`), and step-structured pipeline.
- **Phase 4 — Step 1 (Technical Corrections)** (2026-12-04): Pure-Rust Lensfun XML loader & optical corrections (`poly3`/`poly5`/`ptlens`/`acm` distortion, `linear`/`poly3`/`acm` TCA, `pa` vignetting via `roxmltree`, zero C++/`glib-2.0` dep), Crop & Straighten (`RenderMode::CropPreview` 60 FPS overlay, horizon line leveling, 90°/flip, aspect lock, rotated-bounds clamping), Sensor Dust/Blemish Removal (seamless Poisson `Heal` + `Clone` with auto-donor & draggable donor pins), and a two-tier post-Step-1 worker cache so Steps 2–5 stay fast.
- **Phase 3 — Steps 3 & 5 + Presets + WB Pipette & Full-Spectrum Support** (2026-12-07): Camera-linear 5×5 WB Pipette (`wb_custom_mul`), Full-Spectrum & Color Profile controls (`Raw Sensor Identity`, `Wide` WB range, direct R/G/B channel gains), Step 3 Color Grading (Channel Mixer + 1-click `R ↔ B` swap, 8-band HSL, 3-way Split Toning with tint wheel, Master + R/G/B monotone cubic Tone Curves), Step 5 Output Effects (Sharpening & Masking, deterministic Film Grain, Creative Vignette), Step 3 modal Presets gallery (layered neutral-slider model, frozen preset snapshots in sidecar v1, 9 built-in Color/B&W presets, user `.toml` presets in `$XDG_CONFIG_HOME/lowlab/presets/`), plus pipeline LUT/parallelism/`post_step2` cache optimizations.
- **Phase 5 — Step 4 (Local Adjustments / Masks)** (2026-12-07; UI adjusted & GUI verified 2026-12-08): Pure-Rust composable masks (`Add` / `Subtract` / `Intersect`) supporting Linear Gradients, aspect-correct rotatable Radial Gradients, Paint/Erase Brush strokes, and perceptual Luminance Range masks; 14 local adjustments through `MaskView` (with masked fused tone LUT); lazy `post_step3` worker cache + reusable mask buffers; worker-evaluated translucent ruby-lith overlay (`O` + auto-show while editing); interactive viewport handles; all 5 Develop workflow chevrons enabled.

## Current

- **Phase 6 — Export, shell polish & packaging (In progress):**
  - Done & GUI-verified (2026-12-08): full-res sRGB JPEG export (`load_full_raw`, `render_full_export_srgb`, background `ExportHandle`, quality slider, collision policies, settings v3 persistence, 3-column Export modal + sidebar inline progress bar).
  - Done (2026-12-10): export presets (built-in `Web` & `Print` + user TOML presets via `PresetWorker`), optional long-edge resize & DPI, default EXIF preservation with **Remove metadata** & **Remove GPS** options (`export_metadata.rs`, zero new crates), **Same as original folder** destination (+ optional subfolder), and settings schema v5 persistence.
  - Done (2026-12-11): async culling flag writes & OS-trash deletion off the UI thread (`core/trash.rs` + serialized `SidecarWorker` `SetCullFlag` / `TrashImages`, pure-UI `CullDialog` with pending-delete feedback, and stale-selection cleanup).
  - Remaining: complete Settings dialog polish; standalone binary / AppImage packaging; pre-release LibRaw license compliance review.

- **Phase 6.5 — Workflow Shaping (Implemented 2026-12-11; awaiting manual GUI check):** Replaced disconnected modals (`Import`, `Cull`, `Export`) with first-class embedded workspaces under a directional header rail (`[ Library ] │ Import › Cull › GPS › Develop › Export`, plus `Ctrl+0..5`), unified all stages around a shared `Working Set` with `Cull Flag` & `Edited` Library filters, auto-collapsed the left sidebar in `Cull` & `Develop`, added the sidecar-only `Readiness Strip` in `Library`, and wired contextual stage handoffs (`Import → Cull`, `Cull Summary → Develop` — later updated to `GPS` below — and `Develop Step 5 → Next photo`). See [CONTEXT.md](CONTEXT.md), [ADR-0001](adr/0001-embedded-workflow-stages-and-shared-working-set.md), and [ADR-0002](adr/0002-sidecar-only-readiness-without-export-tracking.md).
- **Geo-tagging & Embedded `GPS` Stage (Implemented 2026-12-14):** Enabled the `GPS` stage (`Ctrl+3`) and `Cull Summary` `[ GPS → ]` handoff with an embedded interactive slippy map (`OpenStreetMap` / `OpenTopoMap` via background `ureq` + `rustls` tile fetcher and 14-day XDG disk cache), filmstrip drag-and-drop geotagging, draggable map pins, pure-Rust GPX 1.0/1.1 import (`roxmltree`) with timestamp interpolation and timezone/clock-offset controls, non-destructive `.lowlab` sidecar `GpsOverride` persistence, Library `GpsFilter` & pin badges, right-sidebar GPS inspector, and EXIF GPS embedding on JPEG export.
- **Library Module Expansion — Image Grouping, Collections & Batch Workflows (Implemented 2026-12-14):** Added user-created manual `Image Group`s persisted in `.lowlab` sidecars (`group_id` + `group_cover`, expand/collapse inline anchored to Cover, collapsed cover-only safe default with cover-vs-group Trash prompt, flat `Working Set` preserved), flat static cross-folder `Collection`s persisted in `settings.sqlite3` v7 (`collections` + `collection_items`, left-sidebar CRUD, unavailable-files banner + `Remove missing`, auto-cleanup on Trash), multi-select (`Click`/`Ctrl`/`Shift`/`Ctrl+A`/`Esc`) with Multi-Selection right-sidebar inspector and right-click context menu (`Cull Flag`, `Rating`, `Copy/Paste Adjustments` with step picker, `Apply Preset…`, `Reset Edits`, `Group/Ungroup/Set Cover`, `Collections`, `Trash`), Export `"Library selection"` Quick Scope, compact grid cell badges, file-type filter / 4-key Asc/Desc sorting in a wrapping toolbar, and Library keyboard navigation (`Arrows`, `0–5` rating, `Space`, `Enter`, `Ctrl+C/V/G`, `Delete`). See [CONTEXT.md](CONTEXT.md) and [ADR-0003](adr/0003-sidecar-groups-and-sqlite-collections.md).
- **Rebuildable Library Index & Smart Collections (Implemented 2026-12-21; awaiting manual GUI check):** Disposable local SQLite metadata/sidecar/thumbnail cache (`$XDG_CACHE_HOME/lowlab/index.sqlite3`, 512 MiB LRU) with Sidecar Supremacy, file-backed `RawImage::open_file`, live `RootWatcher` + non-blocking startup `stat()` crawl with offline-root preservation, `"All Photos"` cross-folder search/filter view, `Smart Collection`s in `settings.sqlite3` v8, footer indexing progress/pause controls, Settings cache management, and post-import `"Go to Library"` → `Recently Imported` handoff. See [CONTEXT.md](CONTEXT.md) and [ADR-0004](adr/0004-disposable-library-index-and-smart-collections.md).

## Next — implementation phases (order = dependency order, detail in TASKS.md)

- Post-MVP items under `## Later` (to be prioritized once Phase 6 / 6.5 wrap up).

## Later

- **Full-spectrum presets:** Curated built-in presets tailored for full-spectrum / IR photography (e.g., false-color channel-swap grades, high-contrast IR B&W, Aerochrome-inspired looks).
- **Image Stacking (Exposure / HDR Stacking & Focus Stacking):** Post-Export (reuses Phase 6 full-res RAW decode). Library multi-select → modal preview/merge dialog on a background worker → pure-Rust alignment (Ward MTB + affine/scale for focus breathing) and camera-linear `f32` merging (exposure/HDR radiance merge + deghosting; Laplacian-pyramid / depth-map focus stacking) → saves floating-point **Linear DNG** (`f16`/`f32` Deflate) and adds a LibRaw `float3_image` read path so stacked files open directly in the full 5-step Develop pipeline; also evaluate generating/exposing a **depth mask** from focus stacks for Step 4 `Masks` (to be evaluated).
- **Scanned Negative Inversion (Develop Step 1 — Technical):** Non-destructive color inversion in Step 1 (`Technical`) so users can develop scanned film negatives into positives and continue normally through Steps 2–5 (`Exposure & WB`, `Color Grading`, `Masks`, `Effects`).
- Multiple-edits (virtual copies) UI.
- Optional AI Subject/Sky masking add-on (on-demand models).
- Additional export formats.

## Blocked

- None. All pre-implementation decisions resolved.

## Deferred

- Windows/macOS.
