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

## Current

- **Phase 3 — Steps 3 & 5 + Presets + WB Pipette & Full-Spectrum Support (2026-12-07):** Camera-linear 5×5 WB Pipette (`wb_custom_mul`), Full-Spectrum & Color Profile controls (`Raw Sensor Identity`, `Wide` WB range, direct R/G/B channel gains), Step 3 Color Grading (Channel Mixer + 1-click `R ↔ B` swap, 8-band HSL, 3-way Split Toning with tint wheel, Master + R/G/B monotone cubic Tone Curves), Step 5 Output Effects (Sharpening & Masking, deterministic Film Grain, Creative Vignette), and the Step 3 modal Presets dialog (layered neutral-slider model, frozen preset snapshots in sidecar v1, 9 built-in Color/B&W presets, user `.toml` presets in `$XDG_CONFIG_HOME/lowlab/presets/`).

## Next — implementation phases (order = dependency order, detail in TASKS.md)

- **Phase 5 — Step 4 (Local Adjustments / Masks):** Radial & linear gradients and brush/luminance masks on the prepared `MaskView` pipeline interfaces (Subject/Sky AI masking deferred as an optional later add-on).
- **Phase 6 — Export, shell polish & packaging:** Full-res sRGB JPEG export with quality slider; complete Settings dialog; move remaining synchronous culling flag/trash I/O off the UI thread; standalone binary / AppImage; pre-release LibRaw license compliance review.

## Later

- Multiple-edits (virtual copies) UI.
- Optional AI Subject/Sky masking add-on (on-demand models).
- Additional export formats.

## Blocked

- None. All pre-implementation decisions resolved.

## Deferred

- Windows/macOS.
- Catalog/database features.
