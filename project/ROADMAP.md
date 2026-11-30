# LowLab Roadmap

## Completed

- Project initialized; AGENTS.md placed in `code/` (2026-08-26).
- MVP scope confirmed with user (2026-08-26) — see MVP.md.
- **Phase 0 — Bindings spike with `rsraw`** (2026-08-26): all gates passed — decode, metadata, thumbnails, raw-data access, channel-level WB control, color-matrix bypass to camera-linear RGB, static linking (glibc-only deps), performance baselines. See DECISIONS.md "Phase 0 spike results".
- **Phase 1 — Scaffold + load + view** (2026-08-27): vendored rsraw with static-linking patch; Cargo project with `src/ui`, `src/core`, `src/pipeline`; RAW decode on worker with camera-linear RGB integration point; viewport with zoom/pan; texture discipline; all tests pass (11/11 + real-NEF smoke); release binary 26MB glibc-only.

## Current

- **Phase 2 — Adjustments pipeline:** nine adjustment stages on f32 linear buffers; latest-wins preview rendering; preview texture discipline. Open design item: viewport-resolution preview strategy (spike showed half-size is 1–2s, too slow for live sliders).

## Next — implementation phases (order = dependency order, detail in TASKS.md)

- **Phase 3 — Presets:** layered adjustment model (neutral sliders), built-in set, user preset creation, preset application logic (unit-tested).
- **Phase 4 — Files:** folder browser; sidecar schema v1 (multi-edit ready, mask-definition storage reserved); debounced auto-save.
- **Phase 5 — Export + packaging:** full-res sRGB JPEG export with quality slider; standalone binary / AppImage.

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
