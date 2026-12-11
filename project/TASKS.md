# LowLab Tasks

## Waiting on user

- None. All scope and foundation decisions are resolved.

## Ready

- **Phase 6 (In progress) — Export, shell polish & packaging:**
  - [x] Full-resolution RAW decode (`src/core/loader.rs`) and ownership-taking 5-step export render stage (`src/pipeline/preview.rs`, `src/pipeline/mod.rs`) dropping intermediate buffers immediately for 45–60 MP RAM efficiency.
  - [x] Background export planner & worker (`src/core/export.rs`): full-res sRGB JPEG encoding (`image::codecs::jpeg::JpegEncoder`, zero new crates), quality `1–100`, configurable collision policy (`AutoRename` default / `Skip` / `Overwrite` with source-overwrite protection), atomic temp-file writes, Lensfun DB reuse, and in-memory active sidecar override.
  - [x] Settings schema v3 migration (`src/core/settings.rs`): persists `export_dir`, `export_quality`, and `export_collision` with v1/v2 → v3 migrations.
  - [x] Export modal & sidebar inline progress button (`src/ui/export_dialog.rs`, `src/ui/sidebar.rs`, `src/ui/library.rs`, `src/ui/app.rs`): Export button directly below Import, 3-column 90%-viewport modal (Library folders tree, multi-folder thumbnail grid with Select all / Deselect folder / Clear all, JPEG quality/collision/mounted-drives destination panel), immediate close on Export click with disabled Export button showing live progress bar + current-file tooltip, and completion summary in footer.
  - [x] Automated verification (WSL Ubuntu): `cargo build` (0 warnings), `cargo test` (185 passed, 0 failed, 2 ignored), `cargo clippy --all-targets` (0 warnings in touched/new files).
  - [x] Manual GUI check on real RAW images (2026-12-08: multi-folder selection, dialog close + disabled progress bar button, full-res edit parity, collision policies, preference persistence).
  - [x] Export presets, metadata/GPS stripping & same-as-original destination (2026-12-10): built-in `Web` (`2048 px`, `72 DPI`, Q82, Remove GPS) & `Print` (Full res, `300 DPI`, Q95, Keep EXIF) + user `.toml` presets in `$XDG_CONFIG_HOME/lowlab/export-presets/` via `PresetWorker` (`src/core/export_presets.rs`, `src/core/preset_worker.rs`); parallel linear downscaling & Lanczos3 non-RAW resize (`src/pipeline/downsample.rs`, `src/pipeline/preview.rs`, `src/core/export.rs`); pure-Rust EXIF preservation + LibRaw fallback + Remove Metadata / Remove GPS (`src/core/export_metadata.rs`); `ExportDestination::SameAsOriginal` + optional per-source subfolder; settings schema v5 persistence (`src/core/settings.rs`); Export dialog UI (`src/ui/export_dialog.rs`, `src/ui/app.rs`); verified in WSL Ubuntu (`cargo build` 0 warnings, `cargo test` 212 passed, 0 failed, 2 ignored, `cargo clippy --all-targets` 0 warnings in touched files).
  - [x] Async culling flag & OS-trash I/O (2026-12-11): extracted pure `src/core/trash.rs`, extended `SidecarWorker` (`src/core/sidecar_worker.rs`) with wake callbacks and serialized `SetCullFlag` / `TrashImages` (preventing debounced sidecar resurrection races and preserving corrupt sidecars), converted `CullDialog` (`src/ui/cull_dialog.rs`) to pure UI emitting `CullDialogOutcome` with dimmed cards + `"Moving N to trash…"` spinner, and wired `SidebarState`, `LibraryState`, and `LowLabApp`; verified in WSL Ubuntu (`cargo build` 0 warnings, `cargo test` 217 passed, 0 failed, 2 ignored, `cargo clippy --all-targets` 0 warnings in touched/new files).
  - [ ] Remaining Phase 6 items: complete Settings dialog polish, standalone binary / AppImage packaging, pre-release LibRaw license review.
- **Phase 6.5 (In progress) — Workflow Shaping (Soft-Rail Stages, Embedded Workspaces & Readiness Strip)** ([CONTEXT.md](CONTEXT.md), [ADR-0001](adr/0001-embedded-workflow-stages-and-shared-working-set.md), [ADR-0002](adr/0002-sidecar-only-readiness-without-export-tracking.md)):
  - **Slice 1 — Shell, Header Rail, Working Set Filters & Readiness Strip (Done 2026-12-11):**
    - [x] Replace 2-tab header (`src/ui/header.rs`, `src/ui/app.rs`) with `[ Library ] │ Import › Cull › GPS › Develop › Export` (`GPS` muted/disabled with `"Coming soon"` tooltip), `Ctrl+0..5` shortcuts, and live `Export` (and background-switched `Import`) progress indicator on header tabs; remove stacked Import/Export buttons from `src/ui/sidebar.rs`.
    - [x] Add `Cull Flag` (`Any / Unflagged / Green / Yellow / Red / Green+Yellow`) and `Edited` (`Any / Edited / Unedited`) filters in `src/ui/library.rs`, plus `has_edits` (and `has_gps` readiness hook) on `ThumbResponse::Metadata` in `src/core/thumb_worker.rs`.
    - [x] Add 1-line `Readiness Strip` at top of `Library` (source-level totals + `Showing X of Y` when filtered, clickable filter segments, adaptive right-aligned suggested next action).
    - [x] Auto-collapse Left Folder Sidebar in `Cull` and `Develop` with a 1-click toggle to reopen; add Working Set chip (`source · filter · X/Y [× Clear]`) and empty-Working-Set recovery states across `Cull`, `Develop`, and `Export`.
    - [x] Wire `Develop` Step 5 (`Effects`) bottom-bar `[ Next photo → ]` button (advances in `Working Set` and resets to Step 1 `Technical`; disabled on last photo; filmstrip clicks keep current `Develop Step`).
    - [x] Automated verification (WSL Ubuntu): `cargo build` (0 warnings), `cargo test` (226 passed, 0 failed, 2 ignored), `cargo clippy --all-targets` (0 warnings).
  - **Slice 2 — Embedded `Cull` & `Import` Workspaces + Handoffs (Done 2026-12-11):**
    - [x] Embed `Cull` (`src/ui/cull_dialog.rs` → `src/ui/cull.rs`) in the central shell with `Review | Summary` top-bar toggle, session-frozen file list under `Flag: Unflagged`, `Esc` (`Summary → Review`, no-op in `Review`), silent preservation of untrashed `Red` flags on exit, and transient worker/texture teardown on stage switch.
    - [x] Remove `Done` from `Cull Summary`; add bottom-right `[ Develop → ]` handoff (no auto-filtering by flag; shifts to `[ GPS → ]` once `GPS` is built).
    - [x] Embed `Import` (`src/ui/import_dialog.rs` → `src/ui/import.rs`) using shell Left (Mounted Drives) / Center (Source Grid) / Right (Destination & Mode) panels; stay on `Import` after completion with highlighted bottom-right `[ Cull → ]` button (sets `Working Set` to `Recently Imported` and enters `Cull`); drop workers/textures on stage exit (blocking concurrent imports while running).
    - [x] Automated verification (WSL Ubuntu): `cargo build` (0 warnings), `cargo test` (234 passed, 0 failed, 2 ignored), `cargo clippy --all-targets` (0 warnings).
  - **Slice 3 — Embedded `Export` Workspace & Verification (Implemented 2026-12-11; awaiting manual GUI check):**
    - [x] Embed `Export` (`src/ui/export_dialog.rs` → `src/ui/export.rs`) using shell Left (Quick Scope: `Edited in Working Set`, `All in Working Set`, `Current photo`, plus collapsible `+ Add from other folders`) / Center (Preview Grid reusing `LibraryState` thumbnails + Working Set chip + empty recovery) / Right (Presets & Settings); default pre-check `Edited in Working Set` when `edited > 0`, else `All in Working Set` (with `Current photo` fallback and CLI relative-path normalization).
    - [x] Stay on `Export` showing live job status / completion summary (+ `Show in folder` for single-folder exports) after starting background export (freely switchable via header rail with live progress on `Export` tab); preserve export defaults and drop lazy extra-folder preview worker, mount watcher, and textures on stage exit.
    - [x] Automated verification (WSL Ubuntu): `cargo build` (0 warnings), `cargo test` (238 passed, 0 failed, 2 ignored), `cargo clippy --all-targets` (0 warnings).
    - [ ] Manual GUI verification of the full `Import → Cull → Develop → Export` flow and CLI single-file launch.

## Open design items (for their phases, not actionable yet)

- **License review before public release:** LibRaw dual license (LGPL-2.1/CDDL-1.0); pick compliance route (CDDL is the common choice for proprietary static bundling). Not blocking development.
- **Rating in Develop (Later):** Decide where unobtrusive star-rating controls (plus `0`–`5` shortcuts) live in Develop (e.g., viewport footer/info row or filmstrip) without cluttering the step sidebar.
- **Full-spectrum presets (Later):** Decide whether full-spectrum/IR built-in presets remain strictly Step 3 & Step 5 (Channel Mixer / HSL / Split Toning / Curves / Effects) or can optionally apply/hint Step 2 `ColorProfile` (`RawSensorIdentity`), preserving neutral-slider preset layering.
- **Image Stacking — Exposure / HDR & Focus Stacking (post-Phase 6 / Later):** Evaluate pure-Rust Linear DNG writer (`gamut_dng` / `dng` vs. minimal in-house TIFF/EP+DNG writer), add direct LibRaw `rawdata.float3_image` read path in `loader.rs` to preserve HDR float headroom above `1.0`, and verify Step 2 `Highlights`/`Whites` rolloff on unbounded linear HDR values.
- **Image Grouping & Advanced Library (Later):** Define storage and interaction model for image groups (RAW+JPEG pairs, brackets, manual stacks), Collections, multi-select, and batch operations while keeping the filesystem + `.lowlab` sidecar model (no heavyweight catalog database).
- **Geo-tagging with GPX Import (Later):** Pure-Rust GPX XML parsing (reusing `roxmltree`), timestamp interpolation with timezone/clock-offset controls, non-destructive GPS coordinate overrides in `.lowlab` sidecar global metadata (original RAWs stay untouched), and EXIF GPS embedding on export.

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
