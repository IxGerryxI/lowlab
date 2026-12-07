# LowLab Changelog

## 2026-12-04 — Step 1: Technical Corrections & Post-Step-1 Worker Cache

- **Sidecar v1 `TechnicalState` schema** (`core/sidecar.rs`, `core/loader.rs`): added `[edits.adjustments.technical]` (`lens`, `crop`, `spots`) with neutral sub-table omission, validation, and round-trip tests; extracted optional EXIF `SubjectDistance` (`focus_distance`) in `RawMetadata`.
- **Pure-Rust Lensfun XML database & optical corrections** (`Cargo.toml`, `assets/lensfun/`, `core/lens_db.rs`, `core/settings.rs`, `ui/settings.rs`, `pipeline/lens.rs`): promoted `roxmltree = "0.20"` and `flate2` (pure-Rust `miniz_oxide` backend, both already in `Cargo.lock`, zero new transitive crates or C++/`glib-2.0` deps); bundled all 56 upstream Lensfun XML files (`lensfun-db.xmls.gz`, 544 KB, CC-BY-SA-3.0) via `include_bytes!` with `allow_dtd: true`; added a Settings section (`settings.sqlite3` v1→v2 migration) for pointing to an additional Lensfun XML directory with live worker reload (`ReloadLensDb`); auto-matches camera/lens (with searchable manual override) and applies linear-light `pa` vignetting + single-pass Catmull-Rom `poly3`/`poly5`/`ptlens`/`acm` distortion (with auto-scale) and `linear`/`poly3`/`acm` TCA.
- **Sensor dust & blemish removal** (`pipeline/blemish.rs`, `ui/spot_overlay.rs`): pre-crop normalized repair spots with deterministic auto-donor search (or draggable blue donor handle), seamless gradient-domain Poisson `Heal` (local SOR solver) and `Clone` modes, live scaled brush cursor, `[`/`]` & `Shift+Scroll` sizing, and `Del` removal.
- **Crop & Straighten** (`pipeline/crop.rs`, `ui/crop_overlay.rs`, `ui/viewport.rs`, `assets/icons/`): 90° turns, H/V flips, `-45°..+45°` fine straighten with inscribed rotated-bounds clamping, icon-driven toolbar (`crop`, `ruler`, `portrait/landscape` in row 1; selectable aspect-ratio chips `Original`, `Free`, `1:1`, `3:2`, `4:3`, `16:9` plus an inline editable underlined `[ W : H ]` custom chip in row 2; `rotate-ccw`, `rotate-cw`, `flip-horizontal`, `flip-vertical` icons), 60 FPS interactive crop-handle overlay (`RenderMode::CropPreview`), and interactive `Draw Horizon` line leveling.
- **Two-tier post-Step-1 worker cache** (`core/worker.rs`, `core/app_state.rs`, `pipeline/preview.rs`): worker-owned `post_lens` + `post_step1` cache (`Step1CacheKey`) skips Step 1 completely on Step 2–5 slider drags and allocates zero extra buffers when Step 1 is neutral; `PollOutcome::PreviewUpdated { size_changed }` re-fits only when output dimensions change.
- **Step 1 Develop sidebar & workflow wiring** (`ui/develop.rs`, `ui/icons.rs`, `ui/workflow_bar.rs`, `ui/app.rs`): clean `Exposure` title (linked with Step 2), Lens Corrections, Crop & Straighten (icons + aspect chips + inline underlined `[ W : H ]` custom chip), and Spot Removal controls; Step 1 edit indicator and `Reset step` ownership; default Develop landing moved to Step 1 (`DevelopStep::Technical`).
- **Verification (WSL Ubuntu):** `cargo build` (0 warnings), `cargo test` (135 passed, 0 failed, 2 ignored), and `cargo clippy --all-targets` (0 warnings in touched files).

## 2026-12-03 — Phase 2.5: Thin 5-Step Develop Workflow Structure

- **5-step workflow architecture & decisions recorded** in `DECISIONS.md` (synced to `ROADMAP.md`, `MVP.md`, `TASKS.md`): thin-structure-first 5-step Develop flow (`Technical Corrections → Exposure & WB → Color Grading → Masks → Effects`), Preset ownership strictly scoped to Steps 3 & 5 (via upcoming Step 3 modal Preset dialog), always-full-composite viewport preview, and self-contained pure-Rust strategy for future Lensfun XML optical math and geometric/luminance masks.
- **Step-grouped sidecar v1 schema** (`core/sidecar.rs`, `core/app_state.rs`, `core/worker.rs`): split `AdjustmentState` in place into `NormalizationState` (Step 2) and `ColorGradingState` (Step 3), omitting neutral sub-tables in TOML, with full round-trip, partial-table, and validation unit tests.
- **Step-structured preview pipeline** (`pipeline/preview.rs`): extracted `apply_normalization_stage` and `apply_color_grading_stage` in deterministic `1 → 2 → 3 → 4 → 5 → sRGB` order while preserving reused scratch buffers and adding stage isolation tests.
- **5-chevron Develop workflow bar** (`ui/workflow_bar.rs`, `ui/mod.rs`, `ui/app.rs`): added a slim (`30 px`) horizontal 5-chevron bar above the Develop viewport using 2-quad `egui::Painter` meshes, non-linear clicking, active & edited-step indicators, compact narrow-width labels, dimmed unbuilt Steps 4 & 5 with hover tooltips, and Step 2 default landing (preserving active step when switching via the filmstrip).
- **Step-aware Develop right sidebar** (`ui/develop.rs`, `ui/icons.rs`, `ui/app.rs`): Step 1 (`Exposure Aid` linked to Step 2's `exposure_ev`, no Contrast), Step 2 (`White Balance`, `Exposure & Tone`, `Presence`), Step 3 (`Color`: `Vibrance`, `Saturation`), per-step `Reset step`, `Reset all`, Rating and File & Camera Info removed from Develop right sidebar (kept in Library), and a pinned bottom navigation bar with highlighted `Back` / `Next` buttons using bundled SVG chevron icons (`chevron-left.svg` / `chevron-right.svg`).
- **Verification (WSL Ubuntu):** `cargo build` (0 warnings), `cargo test` (113 passed, 0 failed, 2 ignored), and `cargo clippy --all-targets` (0 warnings in touched files).

## 2026-12-02 — Phase 2 improvements: Presence adjustments, Histogram, Gradient sliders & Develop filmstrip

- **Presence pipeline stages & sidecar fields** (`pipeline/detail.rs`, `pipeline/preview.rs`, `core/sidecar.rs`): added mask-ready, resolution-independent `Dehaze` (1/8-scale dark-channel atmospheric veil), `Clarity` (1/4-scale midtone local contrast), and `Texture` (fine 2-pass O(N) box-blur micro-contrast), extending MVP adjustments from 9 to 12 (scope recorded in `DECISIONS.md` and `MVP.md`).
- **Worker-computed RGB + Luminance histogram** (`pipeline/histogram.rs`, `core/loader.rs`, `core/worker.rs`, `core/app_state.rs`, `ui/histogram.rs`): 256-bin R/G/B/Luma counts computed off the UI thread on every render/load, rendered pinned at the top of the `Develop` right sidebar with tonal zone guides and shadow/highlight clipping indicators.
- **Gradient slider tracks** (`ui/develop.rs`): GPU-interpolated multi-stop gradient tracks with neutral center tick for Exposure (dark→bright), Temperature (blue→amber), and Tint (green→magenta), plus the new Presence slider group (`Texture`, `Clarity`, `Dehaze`).
- **Develop bottom filmstrip** (`ui/filmstrip.rs`, `ui/library.rs`, `ui/app.rs`): horizontal scrollable strip of all images in the active folder (mouse-wheel sideways scroll, auto-center on selection change, click to open in Develop), reusing `LibraryState`'s `ThumbWorker` and textures and auto-populating when launched directly on a file.
- **Build & graphics polish** (`vendor/rsraw-sys/src/lib.rs`, `src/main.rs`): silenced rustc 1.95+ `suspicious_runtime_symbol_definitions` warnings on bindgen's transitive libc bindings; added Vulkan-first with automatic OpenGL/EGL fallback in `main.rs` (zero `libEGL` / `ZINK` noise on WSLg while keeping Linux GL fallback intact).
- **Verification (WSL Ubuntu):** `cargo build` (0 warnings), `cargo test` (106/106 passed), `cargo clippy --all-targets` (0 warnings in touched files).

## 2026-12-02 — Phase 2 implemented: Adjustments pipeline, worker decode/render split & Develop tab

- **Phase 2 design decisions recorded** in `DECISIONS.md`: worker-owned `<=2048 px` downscaled linear preview cache with reused scratch buffer; linear Rec.709/sRGB working space with swappable `ColorMatrix` (populated from LibRaw `rgb_cam` with identity fallback); relative Temperature/Tint UI over channel-level WB multipliers.
- **Sidecar v1 `AdjustmentState` extended** (`core/sidecar.rs`): all 9 neutral-default (`0.0`) adjustments (`exposure_ev`, `wb_temperature`, `wb_tint`, `contrast`, `saturation`, `vibrance`, `highlights`, `shadows`, `whites`, `blacks`) with finite/range validation, backward-compatible deserialization, and round-trip tests.
- **Modular `f32` linear pipeline** (`pipeline/mask.rs`, `pipeline/downsample.rs`, `pipeline/color.rs`, `pipeline/tone.rs`, `pipeline/preview.rs`):
  - Mask-weight-ready (`Option<MaskView>`) adjustment interfaces with linear interpolation.
  - Linear box/area downscaling (`PREVIEW_MAX_LONG_EDGE = 2048`).
  - Channel-level WB multipliers, swappable `ColorMatrix`, hue-preserving strictly monotonic tonal stages (Exposure, Blacks, Whites, Shadows, Highlights with HDR headroom preservation, Contrast pivoted at 18% gray), Vibrance, Saturation, and a 16384-step IEC 61966-2-1 sRGB LUT.
- **Worker decode/render split** (`core/loader.rs`, `core/worker.rs`, `core/app_state.rs`, `core/pipeline_bridge.rs`): RAW decoded once and cached inside the worker; `RenderAdjustments` reuses a scratch buffer with latest-wins coalescing and same-path `OpenFile` folding; `PollOutcome::NewImage` vs `PreviewUpdated` updates preview textures without flashing blank or resetting viewport zoom/pan; culling previews now also apply `ColorMatrix`.
- **`Develop` tab & adjustment UI** (`ui/develop.rs`, `ui/app.rs`, `ui/header.rs`, `ui/library.rs`): diverged `Library` and `Develop` tabs; right-sidebar 9-slider Develop panel (double-click to reset, Reset all, RAW-only notice for non-RAW display images) wired to latest-wins render dispatch and 300 ms debounced sidecar auto-save.
- **Verification (WSL Ubuntu):** `cargo test` passed (97/97); `cargo clippy --all-targets` passed with zero warnings across all Phase 2 files.

## 2026-12-02 — Documentation sync: Library, import, culling, metadata & persistence implemented

Features implemented in `code/` after Phase 1 (built ahead of Phases 2 & 3; docs synced on 2026-12-02):

- **Application shell & navigation** (`ui/app.rs`, `ui/header.rs`, `ui/icons.rs`, `ui/settings.rs`): header with `Library`/`Develop` tabs (rendering diverges in Phase 2) and Settings modal (placeholder); footer status bar; left sidebar (`Folders`, placeholder `Collections`, pinned `Import` button); right metadata & rating sidebar; embedded SVG icon set (`egui_extras`).
- **Multi-root folder browsing & live watching** (`ui/sidebar.rs`, `ui/folder_tree.rs`, `core/fs_watch.rs`): add/remove root folders, "Show folders only" toggle, "Show in explorer" context menu, recursive debounced filesystem watching (`notify-debouncer-mini`).
- **Library thumbnail grid** (`ui/library.rs`, `core/thumb_worker.rs`): async background worker streaming embedded RAW previews and downscaled display thumbnails (`≤256px`), followed by metadata and sidecar flags; toggles for subfolders, folder grouping, images-only; sorting (capture date, rating); filtering (camera, lens, minimum rating 1–5★).
- **Non-RAW display viewing & EXIF metadata** (`core/loader.rs`, `ui/file_info.rs`): viewing support for JPEG, PNG, WebP, BMP, GIF, TIFF with EXIF orientation (`image` crate); embedded EXIF parsing (`kamadak-exif`) combined with LibRaw metadata and verified Nikon lens ID lookup; right-sidebar File, Camera/Exposure, and GPS panels.
- **Import workflow** (`core/import.rs`, `ui/import_dialog.rs`, `ui/mounts.rs`): 90% modal dialog listing Linux `/proc/mounts` drives with live removable-media mount watching (`MountWatcher`), recursive thumbnail selection grid, destination tree + safe subfolder creation, Move/Copy background transfer with progress bar, collision skipping, cross-device move fallback, and paired `.lowlab` sidecar transfer.
- **Culling dialog** (`ui/cull_dialog.rs`, `core/pipeline_bridge.rs`): single-image review with background preview decoding, zoom/pan + reset, Red/Yellow/Green/Clear flags (`1`/`2`/`3`/`0`, arrows, `Esc`), horizontal filmstrip, grouped summary screen with drag-and-drop re-flagging, and move-to-OS-trash (`trash` crate).
- **Sidecar persistence v1 foundation & ratings** (`core/sidecar.rs`, `core/sidecar_worker.rs`, `ui/sidecar_controls.rs`): atomic `image.<ext>.lowlab` TOML files (`schema_version = 1`), global metadata (`rating_override`, `cull_flag`), UUID-keyed multi-edit `VirtualEdit` backend (CRUD + unit tests; UI deferred), debounced async `SidecarWorker` (300 ms + flush on shutdown), and 0–5★ rating controls in the right sidebar. Remaining v1 fields (9 adjustments, frozen preset snapshot, mask & crop/rotate reservations) stay queued for Phases 2–3.
- **Global preferences persistence** (`core/settings.rs`): bundled SQLite (`rusqlite`, `settings.sqlite3` under XDG config) on a debounced background worker saving library roots, view toggles, sort order, and import mode.
- **Scope decisions recorded** in `DECISIONS.md` and synced across `PROJECT.md`, `MVP.md`, `ROADMAP.md`, `TASKS.md`, and `code/README.md`.

## 2026-08-27 — Phase 1 complete

- **Vendored rsraw + rsraw-sys** into `code/vendor/` with static-linking patch (gcc-lib-dir search path via `-print-file-name=libstdc++.a`, checked-in bindings fallback via `RSRAW_SYS_CHECKED_IN_BINDINGS=1`). Decision recorded in DECISIONS.md.
- **Cargo project scaffold** in `code/`: binary crate `lowlab`, modules `src/ui`, `src/core`, `src/pipeline` per AGENTS.md.
- **RAW loader** (`core/loader.rs`): camera-linear RGB integration point (`output_color=0`, `gamm=[1,1]`, `no_auto_bright=1`, WB/matrix off); half-size preview decode (provisional Phase 1 strategy).
- **Background worker** (`core/worker.rs`): latest-wins request dispatch, generation-based stale-response filtering, non-blocking drain.
- **Pipeline** (`pipeline/preview.rs`): WB normalization (headroom-preserving), in-place WB application, sRGB display encoding; all unit tests pass (11/11).
- **UI** (`ui/app.rs`, `ui/viewport.rs`): eframe app with status bar, viewport with zoom/pan (wheel + drag + double-click fit), texture upload only on content change.
- **Verification**: release binary 26MB, static-linked (glibc-only: libc/libm/ld/vdso); GUI verified on real NEF (Nikon D7500 5600×3728, half-size preview 2800×1864, decoded in 0.9s, correct colors, zoom/pan functional).
- **Documentation**: `code/README.md` (build prerequisites), `code/vendor/VENDORING.md` (patches + upgrade procedure).

## 2026-08-26 (night) — Phase 0 spike completed

- Spike validated `rsraw`/LibRaw 0.21.3 on Nikon Z 8 (NEF, 45MP) and Sony A7RM4 (ARW, 60MP): decode, metadata, embedded thumbnails, raw-sensor access, channel-level WB multipliers, camera-matrix override + bypass to camera-linear RGB.
- **Integration point decided:** LowLab consumes camera-linear RGB from LibRaw and owns all color processing in its own pipeline. Trigger: LibRaw's built-in matrix tables proved incomplete (no Nikon Z 8 entry) — relying on them was never safe.
- **Static linking achieved:** release binary links only glibc; LibRaw + C++ runtime embedded. Requires a small rsraw-sys build.rs patch (recipe recorded in DECISIONS.md); carrying mechanism (PR/fork/vendor) decided in Phase 1.
- Performance baselines recorded: open+metadata ~1ms; thumbnails ≤5ms; decode 0.5–1.4s; full-res process 5–7s (export); half-size 1.1–1.8s (too slow for live previews → Phase 2 design item).
- License noted: LibRaw dual LGPL-2.1/CDDL-1.0; legal review flagged for pre-release, not blocking.
- Roadmap: Phase 0 complete; Phase 1 (scaffold + load + view) is current.

## 2026-08-26 (evening)

- **MVP scope confirmed** by user: folder browsing; 9 adjustments; preset-first editing with neutral sliders (layered adjustments); sidecar auto-save with multi-edit-ready schema (single-edit frontend); JPEG-only export (full-res sRGB, quality slider); masking backend-readiness without UI.
- **Preset-switching semantics confirmed:** user slider corrections persist across preset switch.
- **Crop/rotate confirmed:** out of MVP, but early post-MVP (Phase 5.5).
- **Full-spectrum design constraint recorded:** WB built on channel-level multipliers, color matrices swappable. No new MVP features.
- Recorded decisions: preset model (layered adjustments, frozen preset snapshots); MVP scope; crop/rotate timing; full-spectrum design constraint.
- **Escalated contradiction with AGENTS.md:** named crate `libraw-rs` is dormant since 2021 ("work in progress", LibRaw 0.20.1). Recommended `rsraw` (actively maintained, compiles LibRaw from source + static linking, satisfies AGENTS.md's own bundling requirements).
- **`rsraw` approved by user** as the RAW bindings crate. Decision recorded; AGENTS.md updated to name `rsraw` (file stays authoritative for the coding agent). Phase 0 spike unblocked.
- User mentioned full-spectrum camera support as a product goal; noted as pipeline design consideration (flexible color processing, custom color matrices).

## 2026-08-26

- Project initialized in `/home/gerry/Projects/lowlab`.
- User-provided coding-agent guidelines stored as `code/AGENTS.md` (authoritative for implementation; contradictions must be escalated to the user).
- Created project documentation: PROJECT.md, MVP.md (draft), DECISIONS.md (recorded AGENTS.md-derived decisions), ROADMAP.md, TASKS.md.
- Scope/MVP discussion started; nothing implementation-related decided yet.
