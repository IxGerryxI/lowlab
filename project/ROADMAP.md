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

## Current

- **Phase 2 — Adjustments pipeline:** nine adjustment stages on `f32` linear buffers (with mask-weight-ready stage interfaces and swappable camera→working color matrix); latest-wins interactive preview rendering; wire `Develop` tab UI; extend sidecar v1 `AdjustmentState` beyond `exposure_ev`. Open design item: viewport-resolution preview strategy (spike showed half-size is 1–2s, too slow for live sliders).

## Next — implementation phases (order = dependency order, detail in TASKS.md)

- **Phase 3 — Presets:** layered adjustment model (neutral sliders), built-in set, user preset creation, preset application logic (unit-tested), frozen preset-parameter block in sidecar v1.
- **Phase 4 — Remaining sidecar & shell polish:** reserve mask-definition and crop/rotate blocks in sidecar v1 (if not completed in Phases 2–3); complete Settings dialog; move synchronous culling flag/trash I/O off the UI thread.
- **Phase 5 — Export + packaging:** full-res sRGB JPEG export with quality slider; standalone binary / AppImage; pre-release LibRaw license compliance review.

## Later

- Multiple-edits (virtual copies) UI.
- Masking UI on the prepared pipeline interfaces.
- Additional export formats.

## Post-MVP (Phase 5.5)

- Crop/rotate (user-confirmed: early post-MVP, immediately after MVP completion).

## Blocked

- None. All pre-implementation decisions resolved.

## Deferred

- Windows/macOS.
- Catalog/database features.
