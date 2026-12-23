# LowLab Tasks

## Waiting on user

- None. All scope and foundation decisions are resolved.

## Ready

- **Phase 7 — Pre-v1.0 Feature Completion (in priority order):**
  - [ ] **Phase 7.1 — Step 2 Polish (Monochrome & Auto Exposure) & Creative Preset Cleanup (`src/core/sidecar.rs`, `src/core/worker.rs`, `src/pipeline/preview.rs`, `src/core/presets.rs`, `src/ui/develop.rs`, `src/ui/preset_dialog.rs`):**
    - [x] Add `Color | Monochrome` toggle at the top of Step 2 (`Exposure & WB`), backed by `normalization.monochrome` and unified preset `color.monochrome` (`effective_monochrome = normalization.monochrome || color.monochrome || preset.color.monochrome`, noting preset-driven Monochrome in Step 2).
    - [x] Collapse to Rec.709 linear luminance inside Step 3 (`apply_color_grading_stage`) after Channel Mixer & HSL and before Split Toning & Curves (keeping Step 2 & `post_step2` cache full RGB); adapt Step 3 UI (hide Vibrance & Saturation, show 8-band Luminance-only `B&W Mix`) and Step 4 Masks UI & pipeline (hide and gate local WB, Vibrance, Saturation).
    - [x] Add off-UI-thread **Auto Exposure & Tone** in Step 2 (`Exposure & WB`) alongside the completed `Auto` WB button (tuning Exposure, Contrast, Highlights, Shadows, Whites, and Blacks as normal editable Step 2 sliders, non-destructive and reversible via `Reset step`).
    - [x] Migrate built-in B&W presets (`Classic B&W`, `High Contrast B&W`, `Soft Film B&W`) from `saturation = -100` to `color.monochrome = true`.
    - [ ] Review all 9 existing built-in Step 3/5 creative presets live in the Presets gallery one by one with the user to decide whether each stays, gets refined, or gets removed (optical IR / Filter Presets stay decoupled in Step 2).
  - [x] **Phase 7.2 — Multiple Edits (`VirtualEdit`) UI (Library, Develop & Export) (`src/core/sidecar.rs`, `src/core/library_query.rs`, `src/core/library_index.rs`, `src/core/thumb_worker.rs`, `src/core/sidecar_worker.rs`, `src/core/export.rs`, `src/ui/virtual_edits.rs`, `src/ui/library.rs`, `src/ui/library_inspector.rs`, `src/ui/library_dialogs.rs`, `src/ui/export.rs`, `src/ui/app.rs`):**
    - [x] Extended `ImageSidecar` (`schema_version = 1`, file-level `SidecarMetadata` preserved) with any-edit `has_edits()` + active-edit `has_active_edits()`, `VirtualEditSummary`, case-insensitive unique naming, smart auto-naming (`Edit N` / `<base> copy [N]`), fresh mask UUIDs on duplicate, and wrapping `cycle_edit()`.
    - [x] Bumped disposable `index.sqlite3` to schema v2 (`edit_count`, `active_edit_name`, `image_edits` table) with `SidecarWorker` serialized edit ops (`SelectEdit`, `CreateEdit`, `DuplicateActiveEdit`, `RenameEdit`, `DeleteEdit`) and added `EditedFilter::MultipleEdits` (including Smart Collections).
    - [x] Added Library single-tile bottom-left clickable edit-count pill + quick-switch popover, single-selection right-sidebar `Virtual Edits` CRUD inspector (RAW-only), context menu submenus, and batch `"New Virtual Edit…"` / `"Duplicate Active Edit…"` modal with shared-name collision suffixing.
    - [x] Added pinned Develop Virtual Edit bar below the Histogram (RAW-only) with 1-click create/duplicate + inline rename, non-neutral delete confirmation (last edit protected), `◀ / ▶` cycle buttons + `Alt+[` / `Alt+]` shortcuts, per-camera default inheritance on blank edits, and fast `RenderAdjustments` switching preserving step & zoom/pan.
    - [x] Extended Export with per-photo edit cherry-picking (`"N/M edits ▾"` popover with `All / Edited / Active`), scope-aware default edit selection, `<stem>_<sanitized_edit_name>.jpg` naming on all edits of multi-edit photos (single-edit photos stay `<stem>.jpg`), `in_memory_sidecars`, and single-decode-per-RAW multi-edit rendering.
  - [ ] **Phase 7.3 — Additional Export Formats (`src/core/export.rs`, `src/core/export_presets.rs`, `src/ui/export.rs`):**
    - [ ] Extend export pipeline, UI, and export presets beyond sRGB JPEG (e.g., 16-bit TIFF, PNG, WebP).
  - [ ] **Phase 7.4 — Library Index Phase C (`src/core/library_index.rs`, `src/core/sidecar.rs`, `src/ui/library.rs`, `src/ui/gps_map.rs`):**
    - [ ] Sidecar-canonical Keywords/Tags (`metadata.tags`) mirrored into an indexed `image_tags` table.
    - [ ] Timeline (Year/Month) navigation & Global Photo Map view across all library roots.
    - [ ] Partial content fingerprinting for cross-folder duplicate-import detection and auto-healing externally moved `Collection` paths.
  - [ ] **Phase 7.5 — Settings Dialog Polish (`src/ui/settings.rs`):**
    - [ ] Review and polish Settings sections (app defaults, Library Index & thumbnail cache controls, map tile cache/provider controls, Lensfun XML config).
  - [ ] **Phase 7.6 — Copy & Paste Adjustments in Develop Filmstrip (`src/ui/filmstrip.rs`, `src/ui/library_dialogs.rs`, `src/ui/app.rs`):**
    - [ ] Add right-click context menu on Develop filmstrip thumbnails (`Copy Adjustments`, `Paste Adjustments`, `Paste Adjustments…` step picker), reusing the shared `adjustment_clipboard` / `AdjustmentPasteMask` with Library (RAW-only) and triggering live preview re-render when pasting onto the active Develop photo.
- **Phase 8 — v1.0 Release Packaging & Compliance (after Phase 7):**
  - [ ] **Phase 8.1 — Pre-release License & Attribution Compliance:**
    - [ ] Pick LibRaw dual-license compliance route (LGPL-2.1 vs. CDDL-1.0; CDDL-1.0 is the common choice for static bundling).
    - [ ] Bundle third-party license and attribution notices (LibRaw, Lensfun CC-BY-SA-3.0, Rust crate dependencies).
  - [ ] **Phase 8.2 — Standalone Linux Binary & AppImage Packaging:**
    - [ ] Add `.desktop` entry, app icon, and AppImage build script/recipe.
    - [ ] Verify static linking / glibc-only runtime dependencies and run a clean-machine v1.0 smoke test (full `Import → Cull → GPS → Develop → Export` workflow + CLI single-file launch).

## Open design items (for their phases, not actionable yet)

- **License review before v1.0 release (Phase 8.1):** LibRaw dual license (LGPL-2.1/CDDL-1.0); confirm compliance route (CDDL-1.0 is the common choice for static bundling).
- **Focus-stack depth mask (Backlog / To be evaluated):** Evaluate persisting focus-stacking depth maps alongside stacked Linear DNGs and integrating them as a mask source in Develop Step 4 (`Masks`).
- **Optional AI Subject/Sky masking add-on (Backlog / Later):** Evaluate on-demand model packaging without bloating the core self-contained binary.

## Deferred until phases begin

- Implementation task breakdown per phase will be added when each phase starts — not invented in advance.

## Done

- Project setup and documentation scaffolding (2026-08-26).
- MVP scope confirmation (2026-08-26).
- Bindings-crate research + decision: `rsraw` approved, AGENTS.md updated (2026-08-26).
- Phase 0 spike: all acceptance gates passed; integration point decided (2026-08-26). Spike code lives in /tmp/opencode/lowlab-spike (scratch area; recipe preserved in DECISIONS.md).
- **Phase 1 — Scaffold + load + view** (2026-08-27):
  - Vendored rsraw + rsraw-sys with static-linking patch (gcc-lib-dir search path, checked-in bindings fallback).
  - Cargo project scaffold: `src/ui`, `src/core`, `src/pipeline` per AGENTS.md.
  - RAW loader: camera-linear RGB integration point (`output_color=0`, `gamm=[1,1]`, `no_auto_bright=1`, WB/matrix off).
  - Background worker: latest-wins request dispatch, generation-based stale-response filtering.
  - Pipeline: f32 linear RGB buffer, WB normalization + application, sRGB display encoding.
  - UI: eframe app with status bar, viewport with zoom/pan (wheel + drag + double-click fit), texture upload only on content change.
  - All unit tests pass (11/11); smoke decode on real NEF passes (1.77s debug, 0.9s release).
  - Release binary: 26MB, static-linked (glibc-only: libc/libm/ld/vdso).
  - GUI verified: window opens, NEF decodes and displays with correct colors and zoom/pan.
- **Library, browsing, import, culling, metadata & persistence (post-Phase 1, ahead of Phase 2/3):**
  - App shell layout: top header (`Library` / `Develop` tabs + placeholder Settings modal), footer status line, collapsible left sidebar (`Folders`, placeholder `Collections`, pinned `Import` button), right metadata & rating sidebar.
  - Multi-root folder browsing (`src/ui/sidebar.rs`, `src/ui/folder_tree.rs`): add/remove root folders, "Show folders only" toggle, "Show in explorer" context menu, live recursive filesystem watching (`src/core/fs_watch.rs`).
  - Library thumbnail grid (`src/ui/library.rs`, `src/core/thumb_worker.rs`): async embedded-RAW and display-image thumbnail streaming, subfolder inclusion/grouping toggles, images-only toggle, sorting (capture date / rating), filtering (camera, lens, minimum rating).
  - Non-RAW display image viewing (`src/core/loader.rs`): JPEG, PNG, WebP, BMP, GIF, TIFF with EXIF orientation, plus embedded EXIF/LibRaw metadata extraction (including verified Nikon lens ID table) and right-sidebar File/Camera/GPS inspector (`src/ui/file_info.rs`).
  - Import dialog & worker (`src/ui/import_dialog.rs`, `src/ui/mounts.rs`, `src/core/import.rs`): Linux `/proc/mounts` drive tree with live mount watching, thumbnail selection grid, destination tree + safe subfolder creation, Move/Copy background transfer with progress bar, collision skipping, and paired `.lowlab` sidecar transfer.
  - Culling dialog (`src/ui/cull_dialog.rs`, `src/core/pipeline_bridge.rs`): single-image review with background preview decoding, zoom/pan, Red/Yellow/Green/Clear flags with keyboard shortcuts, horizontal filmstrip, and grouped summary view with drag-and-drop re-flagging and OS trash deletion.
  - Sidecar persistence v1 foundation (`src/core/sidecar.rs`, `src/core/sidecar_worker.rs`, `src/ui/sidecar_controls.rs`): `image.<ext>.lowlab` TOML with `schema_version = 1`, global `rating_override` & `cull_flag`, UUID-keyed multi-edit `VirtualEdit` backend (CRUD + unit tests; UI deferred), atomic writes, debounced async worker (300ms + flush on shutdown), and 0–5 star rating controls in the right sidebar.
  - Global preferences persistence (`src/core/settings.rs`): bundled SQLite database (`settings.sqlite3`) on a debounced background worker storing library roots, sidebar/library toggles, sort order, and import mode.
- **Phase 2 — Adjustments pipeline & Develop polish (2026-12-02):**
  - Modular `f32` linear pipeline (`src/pipeline/mask.rs`, `downsample.rs`, `color.rs`, `tone.rs`, `detail.rs`, `histogram.rs`, `preview.rs`) with 12 mask-ready stages, swappable `ColorMatrix`, worker-owned `<=2048 px` cache + scratch reuse, worker-computed RGB + Luma histogram, gradient slider tracks, and Develop bottom filmstrip.
- **Phase 2.5 — Thin 5-Step Develop Workflow Structure (2026-12-03; GUI verified 2026-12-07):**
  - [x] Step-grouped sidecar v1 schema (`src/core/sidecar.rs`): split `AdjustmentState` into `NormalizationState` (Step 2) and `ColorGradingState` (Step 3) with neutral sub-table omission, validation, and unit tests.
  - [x] Step-structured preview pipeline (`src/pipeline/preview.rs`): extracted `apply_normalization_stage` and `apply_color_grading_stage` in fixed `1 → 2 → 3 → 4 → 5 → sRGB` order with stage tests; documented post-Step-1 worker cache seam (`src/core/worker.rs`).
  - [x] 5-chevron Develop workflow bar (`src/ui/workflow_bar.rs`): `DevelopStep` enum, interlocking 2-quad mesh chevrons above viewport, active/edited indicators, dimmed unbuilt Steps 4 & 5, compact narrow-width labels, and unit tests.
  - [x] Step-aware Develop right sidebar & shell wiring (`src/ui/develop.rs`, `src/ui/app.rs`): Step 1 linked Exposure aid (no Contrast), Step 2 White Balance / Exposure & Tone / Presence, Step 3 Color (Vibrance, Saturation), per-step `Reset step`, `← Back` / `Next →`, `Reset all`, and Step 2 default landing.
  - [x] Project docs synced (`DECISIONS.md`, `ROADMAP.md`, `MVP.md`, `TASKS.md`, `CHANGELOG.md`).
  - [x] Automated verification: `cargo build` (0 warnings), `cargo test` (113 passed, 0 failed, 2 ignored), and `cargo clippy --all-targets` (0 warnings in touched files) verified in WSL Ubuntu.
  - [x] Manual GUI check on real RAW + non-RAW images across Steps 1–5.
- **Phase 4 — Step 1 (Technical Corrections) (2026-12-04; GUI verified 2026-12-07):**
  - [x] Sidecar v1 `TechnicalState` schema (`src/core/sidecar.rs`): `LensCorrectionState`, `CropState`, `BlemishSpot` with validation, neutral omission, and round-trip tests; EXIF `focus_distance` extraction (`src/core/loader.rs`).
  - [x] Pure-Rust Lensfun XML loader, bundled DB & optical math (`src/core/lens_db.rs`, `src/pipeline/lens.rs`, `assets/lensfun/`): promoted `roxmltree = "0.20"` + `flate2` (pure-Rust backend), bundled all 56 upstream Lensfun XML files (`lensfun-db.xmls.gz`, 544 KB, CC-BY-SA-3.0), Settings additional Lensfun XML directory (`settings.sqlite3` v2 + live `ReloadLensDb`), camera/lens auto-match + manual override, `poly3`/`poly5`/`ptlens`/`acm` distortion + auto-scale, `linear`/`poly3`/`acm` TCA, and `pa` vignetting in camera-linear RGB.
  - [x] Sensor dust/blemish removal (`src/pipeline/blemish.rs`): deterministic auto-donor concentric-ring search + manual donor override, seamless Poisson `Heal` (local SOR solver) and `Clone` modes.
  - [x] Crop & Straighten (`src/pipeline/crop.rs`, `src/ui/crop_overlay.rs`): 90° turns, H/V flips, `-45°..+45°` straighten, inscribed rotated-bounds clamping, aspect lock, interactive 60 FPS crop overlay, and horizon line leveling.
  - [x] Two-tier post-Step-1 worker cache (`src/core/worker.rs`, `src/core/app_state.rs`): `post_lens` + `post_step1` cache (`Step1CacheKey`), `RenderMode::Final`/`CropPreview`, async Lensfun DB load, and `PollOutcome::PreviewUpdated { size_changed }`.
  - [x] Step 1 Develop UI & overlays (`src/ui/develop.rs`, `src/ui/spot_overlay.rs`, `src/ui/viewport.rs`, `src/ui/workflow_bar.rs`, `src/ui/app.rs`): Exposure Aid, Lens Corrections, Crop & Straighten, Spot Removal controls & overlays, Step 1 default landing.
  - [x] Manual GUI check on real RAW images (Lensfun profile match, interactive crop/horizon, spot heal/clone at 200% zoom, Step 2 slider speed on post-Step-1 cache hit).
- **Phase 3 — Steps 3 & 5 + Presets + WB Pipette & Full-Spectrum Support (2026-12-07; GUI verified 2026-12-07):**
  - [x] Sidecar v1 extensions (`src/core/sidecar.rs`): `wb_custom_mul`, `wb_range`, `color_profile` (Step 2); `ChannelMixerState`, `HslState`, `SplitToningState`, `CurvesState` (Step 3); `EffectsState` (`SharpeningState`, `GrainState`, `VignetteState`, Step 5); frozen `AppliedPreset` snapshot with neutral omission, validation, and round-trip tests.
  - [x] Layered preset system & background worker (`src/core/presets.rs`, `src/core/preset_worker.rs`): neutral-slider composition (`neutral + preset + user` for scalars/mixer, 2D Cartesian split-toning, functional curve composition), 9 built-in Color/B&W presets, and atomic user preset `.toml` persistence under `$XDG_CONFIG_HOME/lowlab/presets/`.
  - [x] Camera-linear WB Pipette & Full-Spectrum controls (`src/pipeline/color.rs`, `src/core/worker.rs`, `src/core/app_state.rs`, `src/ui/wb_overlay.rs`, `assets/icons/pipette.svg`): 5×5 trimmed-mean linear sampling off the UI thread, `Raw Sensor (Identity)` matrix toggle, `Wide` WB range, and direct log-scaled R/G/B gain sliders.
  - [x] Step 3 & Step 5 pipeline stages (`src/pipeline/grade.rs`, `src/pipeline/curves.rs`, `src/pipeline/effects.rs`, `src/pipeline/preview.rs`): Channel Mixer (`R ↔ B` / `R ↔ G` / `G ↔ B`), 8-band HSL, 3-way Split Toning, Master + R/G/B monotone cubic Hermite curves, perceptual-luma Sharpening & Edge Masking, deterministic Film Grain, and Creative Vignette (all mask-ready).
  - [x] Step 2, 3, 5 UI, interactive curve widget & Presets modal (`src/ui/curve_widget.rs`, `src/ui/preset_dialog.rs`, `src/ui/develop.rs`, `src/ui/workflow_bar.rs`, `src/ui/app.rs`): enabled Step 5 in workflow bar, live-preview Presets modal with Apply/Cancel/Save/Delete, 2D Split Toning tint wheel, and interactive spline curve editor with preset ghost curves.
  - [x] Manual GUI check on real standard + full-spectrum RAW images (WB pipette neutralization, `Raw Sensor` + `R ↔ B Swap`, HSL/Split Toning/Curves, Presets neutral-slider layering + persistence, Step 5 Sharpening/Grain/Vignette).
- **Phase 5 — Step 4 (Local Adjustments / Masks) (2026-12-07; UI adjusted & GUI verified 2026-12-08):**
  - [x] Sidecar v1 `[edits.adjustments.masks]` schema (`src/core/sidecar.rs`): `MasksState`, `LocalMask`, `MaskComponent` (`Add`/`Subtract`/`Intersect`), `MaskShape` (`LinearGradient`, `RadialGradient`, `Brush`, `LuminanceRange`), and 14-slider `LocalAdjustments` with validation, neutral omission, and round-trip tests.
  - [x] Masked tone fusion & pure-Rust mask evaluation pipeline (`src/pipeline/tone.rs`, `src/pipeline/mask_eval.rs`, `src/pipeline/preview.rs`): `MaskView`-aware `apply_global_tone_fused`, parallelized Linear/Radial/Brush/Luminance mask generation with reusable `Vec<f32>` buffers, `apply_masks_stage`, `apply_color_grading_into`, `render_post_step3_into`, and unit tests.
  - [x] Lazy `post_step3` worker cache & overlay transport (`src/core/worker.rs`, `src/core/app_state.rs`): lazy `PostStep3Cache`, reusable worker `mask_buf`/`comp_buf`, `MaskOverlayData` `u8` alpha delivery, generation-tracked overlay texture state, and worker cache tests.
  - [x] Step 4 Develop UI, icons & interactive viewport overlay (`assets/icons/mask-*.svg`, `eye*.svg`, `src/ui/icons.rs`, `src/ui/workflow_bar.rs`, `src/ui/mask_overlay.rs`, `src/ui/develop.rs`, `src/ui/app.rs`): enabled Step 4 in 5-chevron bar, mask & component lists (`+ Add`/`− Sub`/`∩ Int`), inline mask renaming, interactive Luminance Range bar, 14 local sliders, draggable Linear/Radial handles, live dual-ring Brush cursor (`[`/`]` & `Shift+Scroll`, `Ctrl+Z`), and ruby-lith overlay (`O` + Auto while editing).
  - [x] Automated verification (WSL Ubuntu): `cargo build` (0 warnings), `cargo test` (172 passed, 0 failed, 2 ignored), `cargo clippy --all-targets` (0 warnings in touched/new files).
  - [x] Manual GUI check on real RAW images (2026-12-08: Linear/Radial/Brush/Luminance masks, Add/Subtract/Intersect composition, `O`/Auto red overlay, preset isolation, sidecar reload persistence).
- **Phase 6 (Core Export & Async Culling) (2026-12-08 – 2026-12-11):**
  - [x] Full-resolution RAW decode (`src/core/loader.rs`) and ownership-taking 5-step export render stage (`src/pipeline/preview.rs`, `src/pipeline/mod.rs`), background sRGB JPEG export worker (`src/core/export.rs`), collision policies, atomic temp writes, and settings v3 persistence (GUI-verified 2026-12-08).
  - [x] Export presets (built-in `Web` & `Print` + user TOML presets via `PresetWorker`), linear downscaling & DPI, pure-Rust EXIF preservation + Remove Metadata / Remove GPS (`src/core/export_metadata.rs`), `SameAsOriginal` destination + subfolder, and settings v5 persistence (2026-12-10).
  - [x] Async culling flag writes & OS-trash deletion off the UI thread (`src/core/trash.rs`, serialized `SidecarWorker` `SetCullFlag` / `TrashImages`, pure-UI `CullDialog` feedback) (2026-12-11).
- **Phase 6.5 — Workflow Shaping (Soft-Rail Stages, Embedded Workspaces & Readiness Strip) (2026-12-11):**
  - [x] Slice 1: Directional header rail (`[ Library ] │ Import › Cull › GPS › Develop › Export`, `Ctrl+0..5`), `Cull Flag` & `Edited` Library filters, 1-line `Readiness Strip`, auto-collapsed left sidebar in `Cull`/`Develop`, Working Set chip & recovery states, and Develop Step 5 `[ Next photo → ]`.
  - [x] Slice 2: Embedded `Cull` (`src/ui/cull.rs`) & `Import` (`src/ui/import.rs`) workspaces, `Import → Cull` and `Cull Summary → Develop` (later `GPS`) handoffs, and stage worker/texture teardown.
  - [x] Slice 3: Embedded `Export` (`src/ui/export.rs`) workspace with smart Quick Scope defaults, live job status / completion summary, and CLI relative-path normalization.
- **Geo-tagging & Embedded `GPS` Stage (2026-12-14, commit `1985797`):**
  - [x] Pure-Rust GPX 1.0/1.1 parsing (`roxmltree`), timestamp interpolation with timezone/clock-offset & max-gap controls, and Web Mercator projection math (`src/core/gps.rs`).
  - [x] Background slippy-map tile fetcher (`src/core/map_tiles.rs`, `ureq` + pure-Rust `rustls`, OpenStreetMap & OpenTopoMap, 2-worker cap, 14-day XDG disk cache) and interactive map widget with draggable pins (`src/ui/gps_map.rs`).
  - [x] Embedded `GPS` workspace (`src/ui/gps.rs`, `src/ui/filmstrip.rs`) with filmstrip drag-and-drop geotagging, GPX file picker & live offset preview, and worker/texture teardown on stage exit.
  - [x] Non-destructive sidecar `GpsOverride::{Set, Cleared}` + `resolve_effective_gps` (`src/core/sidecar.rs`, `src/core/sidecar_worker.rs`) and JPEG EXIF GPS embedding on export honoring `remove_gps` (`src/core/export.rs`, `src/core/export_metadata.rs`).
  - [x] Workflow integration: enabled `GPS` header stage & `Ctrl+3` (`src/ui/header.rs`), updated `Cull Summary` handoff to `[ GPS → ]` (`src/ui/cull.rs`), added Library `GpsFilter` & pin badges (`src/ui/library.rs`, `src/ui/icons.rs`), and effective GPS display in right-sidebar inspector (`src/ui/file_info.rs`).
- **Develop Rating Controls & Edited-RAW Open Race Fix (2026-12-14):**
  - [x] Fixed `OpenFile` / `RenderAdjustments` generation race in `src/core/worker.rs` and `src/core/app_state.rs`; added centered 0–5★ rating row, `0`–`5` shortcuts, and Develop filmstrip star badges (`src/ui/sidecar_controls.rs`, `src/ui/filmstrip.rs`, `src/ui/app.rs`).
- **Library Module Expansion — Manual Image Groups, Collections & Batch Workflows (2026-12-14):**
  - [x] User-created manual `Image Group`s in `.lowlab` sidecar v1 (`src/core/library_groups.rs`, `src/core/sidecar.rs`, [ADR-0003](adr/0003-sidecar-groups-and-sqlite-collections.md)), flat static `Collection`s in `settings.sqlite3` v7 (`src/core/collections.rs`, `src/core/settings.rs`), serialized batch sidecar ops & copy/paste step picker (`src/core/sidecar_worker.rs`, `src/ui/library_dialogs.rs`, `src/ui/library_inspector.rs`), and Library grid badges, wrapping filter/sort toolbar, context menu, keyboard nav, and Export `"Library selection"` Quick Scope (`src/ui/library.rs`, `src/ui/export.rs`).
- **Image Stacking (HDR & Focus Stacking) & Scanned Negative Inversion (2026-12-21, commit `0dd821f`):**
  - [x] Pure-Rust Adobe DNG 1.4 floating-point LinearRaw writer & fast-path reader (`src/core/dng.rs`, `f16`/`f32` Deflate with IEEE FP predictor, embedded sRGB thumbnail & JPEG preview, preserving unbounded `f32` HDR headroom above `1.0`).
  - [x] Background stacking worker & pipeline (`src/core/stack_worker.rs`, `src/pipeline/stack_align.rs`, `src/pipeline/stack_hdr.rs`, `src/pipeline/stack_focus.rs`, `src/ui/stack_dialog.rs`): Ward MTB + affine/scale focus-breathing alignment, HDR exposure/radiance merge + deghosting, Laplacian-pyramid focus stacking with visual depth-map preview, and Library multi-select integration.
  - [x] Step 1 (`Technical`) non-destructive scanned film negative inversion (`src/pipeline/negative.rs`, `src/core/sidecar.rs`, `src/ui/develop.rs`, `src/core/worker.rs`): Beer-Lambert / Hurter-Driffield optical-density inversion, film-base / orange-mask sampling, automatic frame analysis, and post-Step-1 cache integration.
- **Rebuildable Library Index & Smart Collections (2026-12-21, commit `120574a`):**
  - [x] Disposable local SQLite cache (`$XDG_CACHE_HOME/lowlab/index.sqlite3`, 512 MiB LRU 256 px JPEG thumbnails, Sidecar Supremacy, offline-root preservation) and background `IndexWorker` (`src/core/library_index.rs`, `src/core/index_worker.rs`, `src/core/library_query.rs`, [ADR-0004](adr/0004-disposable-library-index-and-smart-collections.md)).
  - [x] File-backed `rsraw::RawImage::open_file` (`vendor/rsraw/src/raw.rs`), live `RootWatcher` + startup `stat()` diff, `"All Photos"` cross-folder view, `Smart Collection`s in `settings.sqlite3` v8, footer indexing progress/pause controls, Settings `Rebuild Index` & cache stats, and post-import `"Go to Library"` → `Recently Imported` handoff.
- **Full-Spectrum & Profile UX Redesign (2026-12-23):**
  - [x] Pipeline WB helpers (`src/pipeline/color.rs`): seamless `Standard ↔ Wide` slider rescaling, `auto_white_balance_from_linear` trimmed-midtone neutralizer, `is_extreme_wb_cast`, `classify_wb_sample` clipped/near-black diagnostics, and `effective_green_normalized_multipliers`.
  - [x] Decoupled Step 2 IR / Filter Presets (`src/core/ir_profiles.rs`, `src/core/preset_worker.rs`): built-ins (`Visible (Standard)`, `IR False Color (R↔B)`, `IR Direct / Chrome`) + atomic user TOML persistence under `$XDG_CONFIG_HOME/lowlab/ir_profiles/` (separate from Step 3 `presets/`).
  - [x] Per-camera defaults (`src/core/settings.rs` v9 `camera_defaults`, `src/core/sidecar.rs` `color_profile_explicit`, `src/core/export.rs`, `src/ui/settings.rs`): dynamic inheritance on unedited/culled-only RAWs in Develop & Export, materialization on edit, hot-mirror override persistence, and Settings management.
  - [x] Granular Step 2 `Paste Adjustments` split (`src/core/sidecar.rs`, `src/ui/library_dialogs.rs`): `White Balance & Color Profile` vs `Exposure, Tone & Presence`.
  - [x] Step 2 UI & app wiring (`src/ui/develop.rs`, `src/ui/app.rs`, `src/core/worker.rs`, `src/core/app_state.rs`): promoted 1-line `Color Profile` row + camera-default `[⋯]` menu, tooltips & silent no-op notes, unified `Reset WB`, off-thread `Auto` WB, extreme-IR auto-switch with footer `[Undo]`, `W` pipette shortcut + IR hint, auto-expanding `Full-Spectrum & Advanced WB` drawer, and `0.01..=64.0` RGB gain sliders + `Effective` readout.
