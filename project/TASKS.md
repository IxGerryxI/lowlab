# LowLab Tasks

## Waiting on user

- None. All scope and foundation decisions are resolved.

## Ready

- **Phase 2 — Adjustments pipeline (implemented; pending user GUI smoke test on real RAWs):**
  - [x] Sidecar v1 `AdjustmentState`: extended to all 9 neutral-default (`0.0`) adjustments (`exposure_ev`, `wb_temperature`, `wb_tint`, `contrast`, `saturation`, `vibrance`, `highlights`, `shadows`, `whites`, `blacks`) with finite/bounds validation and round-trip tests (`src/core/sidecar.rs`).
  - [x] Modular `f32` linear pipeline (`src/pipeline/`): `mask.rs` (`MaskView` + linear interpolation), `downsample.rs` (`<=2048 px` linear box/area filter), `color.rs` (channel-multiplier WB + swappable `ColorMatrix` + saturation + vibrance), `tone.rs` (exposure, blacks, whites, shadows, highlights, contrast), fast sRGB LUT + `render_preview_into` (`preview.rs`), and unit tests for all stages.
  - [x] Worker decode/render split (`src/core/loader.rs`, `src/core/worker.rs`, `src/core/app_state.rs`, `src/core/pipeline_bridge.rs`): extract `camera_to_srgb` from LibRaw `rgb_cam`, cache downscaled linear preview + reused scratch buffer on worker, latest-wins `RenderAdjustments` with `OpenFile` folding, and `PollOutcome::NewImage` vs `PreviewUpdated` to preserve viewport zoom/pan.
  - [x] `Develop` tab & right-sidebar adjustment UI (`src/ui/develop.rs`, `src/ui/app.rs`, `src/ui/header.rs`): diverged `Library` / `Develop` tabs, 9 sliders + double-click reset + Reset All, latest-wins render + 300 ms debounced sidecar auto-save, display-only notice for non-RAW files.
  - [x] Phase 2 improvements (implemented):
    - [x] Presence adjustments (`texture`, `clarity`, `dehaze`) in `src/core/sidecar.rs` and `src/pipeline/detail.rs` (mask-ready, resolution-independent, unit-tested).
    - [x] Worker-computed 256-bin RGB + Luma histogram (`src/pipeline/histogram.rs`, propagated via `worker.rs`/`app_state.rs`) pinned at top of Develop right sidebar (`src/ui/histogram.rs`).
    - [x] GPU-interpolated gradient slider tracks for Exposure, Temperature, and Tint (`src/ui/develop.rs`).
    - [x] Bottom horizontal scrollable folder filmstrip in Develop (`src/ui/filmstrip.rs`, reusing `LibraryState` thumbnails).
  - [x] Automated verification: `cargo build` (0 warnings), `cargo test` (106/106 passed), and `cargo clippy --all-targets` (0 warnings in Phase 2 code) verified in WSL Ubuntu.
  - [ ] Manual GUI check on real RAW + non-RAW + culling dialog.
- **Sidecar schema v1 remaining (Phase 3–4):** frozen preset-parameter block (Phase 3), reserved mask-definition section, and reserved crop/rotate parameters.

## Open design items (for their phases, not actionable yet)

- **License review before public release:** LibRaw dual license (LGPL-2.1/CDDL-1.0); pick compliance route (CDDL is the common choice for proprietary static bundling). Not blocking development.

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
