# LowLab MVP

**Status:** CONFIRMED (2026-08-26). Changes to this scope are scope changes and go through DECISIONS.md + CHANGELOG.md.

## MVP Goal

The user selects one or more folders, opens a RAW file, applies a preset and/or adjusts nine sliders, and exports a full-resolution sRGB JPEG. Every edit is auto-saved non-destructively into a sidecar file. The original RAW is never modified.

## Essential Capabilities

### 1. Folder browsing & file access
- User selects one or more folders and browses the RAW files inside them.
- Selecting a file opens it in the editor.
- No catalog, no database, no import step.

### 2. Viewport
- Image viewport is the primary component (per AGENTS.md): zoom/pan, live preview.
- Preview updates while adjusting, driven by background workers (latest-state-wins).

### 3. Adjustments — exactly these nine
Exposure, white balance, contrast, saturation, vibrance, highlights, shadows, whites, blacks.

### 4. Presets
- A preset is a saved set of adjustment parameters.
- **Applying a preset does NOT move the sliders.** Sliders remain neutral.
- Sliders are the user's corrections on top of the preset:
  `effective value = neutral + preset offset + user slider offset` (per parameter).
- Built-in preset set ships with the app.
- User can create own presets (snapshot of current effective adjustment state).
- Sidecar stores a frozen copy of the applied preset's parameters (edits must stay stable across app versions), plus preset id/name for display.

### 5. Persistence
- One sidecar per RAW file (`image.NEF.lowlab`), TOML via serde, mandatory schema version.
- Debounced async auto-save; original RAW never modified.
- Schema supports multiple edits ("virtual copies") per sidecar.
- MVP frontend exposes exactly one edit per file — multi-edit UI is deferred but tracked.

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
- Crop/rotate — not in the user's adjustment list (flagged as open question).
- Catalog/database, ratings, metadata editing.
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

## Open Questions (small, non-blocking)

1. Switching presets: do user slider corrections persist or reset? Default assumption: they persist.
2. Crop/rotate intentionally left out of the adjustment list? AGENTS.md mentions crop settings as example per-edit state.
3. RAW bindings crate choice (libraw-rs vs. rsraw) — escalated decision, see DECISIONS.md.
