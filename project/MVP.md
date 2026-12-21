# LowLab MVP

**Status:** CONFIRMED (2026-08-26); historical MVP baseline now fulfilled and superseded by post-MVP workflow, stacking, and Library Index milestones ([ADR-0001](adr/0001-embedded-workflow-stages-and-shared-working-set.md)–[ADR-0004](adr/0004-disposable-library-index-and-smart-collections.md)). Active v1.0 release planning lives in [ROADMAP.md](ROADMAP.md) and [TASKS.md](TASKS.md).

## MVP Goal

The user selects one or more folders (or imports files from mounted drives), browses/culls/rates photos in the Library, opens a RAW file, applies a preset and/or adjusts nine sliders, and exports a full-resolution sRGB JPEG. Every edit, rating, and cull flag is auto-saved non-destructively into a sidecar file. The original RAW is never modified.

## Essential Capabilities

### 1. Folder browsing, Library, Import & Culling *(implemented)*
- User configures one or more persistent root folders and browses them via a live-watched folder tree and async Library thumbnail grid.
- Supports RAW files (25 extensions via LibRaw) and display-only viewing of common non-RAW formats (JPEG, PNG, WebP, BMP, GIF, TIFF with EXIF orientation).
- Library grid supports subfolder inclusion/grouping, images-only toggle, sorting (capture date, rating), and filtering (camera, lens, minimum rating).
- Right sidebar displays file stats, camera/lens/exposure/GPS metadata (LibRaw + `kamadak-exif`), and 0–5★ rating controls.
- Optional Import modal copies or moves selected images (with paired `.lowlab` sidecars) from Linux mounted drives into a Library destination folder.
- Modal Culling dialog provides single-image review with Red/Yellow/Green/Clear flags, keyboard shortcuts, clickable filmstrip, grouped drag-and-drop summary, and move-to-OS-trash.
- No image catalog database — folders on disk and per-file sidecars remain the source of truth.

### 2. Viewport & Develop workspace
- Image viewport is the primary component (per AGENTS.md): zoom/pan, live preview.
- Preview updates while adjusting, driven by background workers (latest-state-wins), always rendering the full composite edit (`1 → 2 → 3 → 4 → 5 → sRGB`).
- Develop tab includes a slim horizontal **5-step workflow chevron bar** above the viewport (`Technical Corrections → Exposure & WB → Color Grading → Masks → Effects`), a top-right RGB + Luminance histogram (computed off the UI thread), visual gradient slider tracks (Exposure, Temperature, Tint), and a bottom horizontal scrollable folder filmstrip for single-click image switching.

### 3. Adjustments — organized across the 5-step workflow
- **Step 1 (Technical):** Linked Exposure aid (shared with Step 2 for spotting dust/blemishes), pure-Rust Lensfun XML lens corrections, Crop & Straighten, and sensor dust/blemish removal.
- **Step 2 (Exposure & WB):** White Balance (Temperature, Tint, camera-linear 5×5 WB Pipette, plus collapsible Full-Spectrum & Profile controls: Camera Default vs Raw Sensor Identity matrix, Standard/Wide WB range, direct R/G/B gains), Exposure, Contrast, Highlights, Shadows, Whites, Blacks, Texture, Clarity, Dehaze.
- **Step 3 (Color Grading):** Presets dialog button (top of sidebar), Vibrance, Saturation, Channel Mixer (with 1-click `R ↔ B` / `R ↔ G` / `G ↔ B` swaps), 8-band HSL / Color Mixer, 3-way Split Toning (with 2D tint wheel), and Master + R/G/B monotone cubic Tone Curves.
- **Step 4 (Masks):** Multi-component (`Add` / `Subtract` / `Intersect`) Linear Gradients, aspect-correct rotatable Radial Gradients, Paint/Erase Brush strokes, and perceptual Luminance Range masks driving 14 local adjustments (`Exposure`, `Contrast`, `Highlights`, `Shadows`, `Whites`, `Blacks`, `Temp`, `Tint`, `Texture`, `Clarity`, `Dehaze`, `Vibrance`, `Saturation`, `Sharpening`) with a toggleable ruby-lith overlay (`O` + Auto).
- **Step 5 (Effects):** Sharpening & Edge Masking, deterministic Film Grain, and Creative Vignette.

### 4. Presets
- Opened via a **Presets** button at the top of Step 3's sidebar (modal preset dialog).
- Presets strictly own **Steps 3 & 5 (Color Grading + Output Effects)** so Steps 1 & 2 normalization and Step 4 masks are never overwritten when choosing or switching presets (see `DECISIONS.md` 2026-12-03).
- **Applying a preset does NOT move the sliders.** Sliders remain neutral.
- Sliders are the user's corrections on top of the preset:
  `effective value = neutral + preset offset + user slider offset` (per parameter).
- Built-in preset set ships with the app.
- User can create own presets (snapshot of current effective Step 3 & 5 look).
- Sidecar stores a frozen copy of the applied preset's parameters (edits must stay stable across app versions), plus preset id/name for display.

### 5. Persistence *(foundation implemented; Develop/Preset/Mask schema fields pending)*
- One sidecar per image (`image.<ext>.lowlab`), TOML via serde, mandatory `schema_version = 1`, atomic temp-file writes.
- Debounced async auto-save (`SidecarWorker`); original RAW never modified.
- Global sidecar metadata stores `rating_override` and `cull_flag`; per-edit collection (`edits: Vec<VirtualEdit>`, keyed by stable UUID) supports multiple edits ("virtual copies") per sidecar.
- MVP frontend exposes single-edit development — multi-edit UI is deferred (backend model already built and unit-tested).
- Global application preferences (library roots, view toggles, sort order, import mode) persist in a bundled SQLite database (`settings.sqlite3` under XDG config).

### 6. Export
- JPEG only, full resolution, sRGB output.
- Compression/quality slider.

### 7. Masking readiness (backend only, no UI)
- Pipeline stages accept optional mask weight buffers from day one (abstract weights per AGENTS.md), so masking can land later without refactoring pipeline internals.
- Sidecar schema reserves storage for mask definitions.

### 8. Performance requirements (from AGENTS.md)
- egui update loop never blocks; decoding/rendering on worker threads.
- Latest-wins request dispatch; no backlog of obsolete renders during slider drags.
- Textures uploaded only when image content changes.

## Explicit Exclusions

- Masking UI (backend readiness only).
- Multiple-edits UI (schema/backend only).
- Non-JPEG export (TIFF/PNG/16-bit); non-sRGB output.
- Crop/rotate — deferred to early post-MVP (Phase 5.5; see DECISIONS.md).
- Image catalog/library database and general EXIF/IPTC/XMP metadata editing (star ratings and cull flags in `.lowlab` sidecars and global SQLite app preferences are included).
- Windows/macOS.

## Success Criteria

- A RAW opened from a browsed folder displays correctly; decoding happens fully off the UI thread.
- All nine adjustments and preset application update the preview fluidly; no slider lag or render backlog.
- Applying a preset leaves all sliders at neutral.
- Quitting and reopening restores the exact edit from the sidecar.
- Export produces a full-resolution sRGB JPEG at the selected quality.
- The original RAW file remains byte-identical through every workflow.
- Runs as a standalone Linux binary/AppImage with no user-installed dependencies.

## Known Assumptions

- Folder-browser thumbnails use embedded RAW previews when available (validated in the bindings spike).
- RAW format coverage = what the chosen bindings crate supports; MVP smoke-tests a few common formats (at minimum the user's own camera).
- "Create preset" snapshots the current effective adjustment state as the new preset's parameters.
- White-balance stage is implemented on channel-level multipliers (full-spectrum friendly; see PROJECT.md). MVP WB UI shape is decided in Phase 2; no MVP scope addition.

## Open Questions

None — all MVP open questions were resolved in [DECISIONS.md](DECISIONS.md):
1. Switching presets: user slider corrections persist (2026-08-26).
2. Crop/rotate: out of MVP, scheduled as early post-MVP Phase 5.5 (2026-08-26).
3. RAW bindings crate: `rsraw` adopted and vendored (2026-08-26 / 2026-08-27).
