# LowLab Tasks

## Waiting on user

- None. All scope and foundation decisions are resolved.

## Ready

- **Phase 2 — Adjustments pipeline:** nine adjustment stages on f32 linear buffers; latest-wins preview rendering; preview texture discipline. Open design item: viewport-resolution preview strategy (spike showed half-size is 1–2s, too slow for live sliders).
- **Sidecar schema v1 completion (partially done):** core TOML v1 layout, `schema_version = 1`, global `metadata` (`rating_override`, `cull_flag`), multi-edit `VirtualEdit` collection keyed by stable UUIDs, and debounced async worker are implemented (`src/core/sidecar.rs`, `src/core/sidecar_worker.rs`). Still remaining: all 9 adjustment fields (currently only `exposure_ev`), frozen preset-parameter block, reserved mask-definition section, reserved crop/rotate parameters, and design doc (if still desired).

## Open design items (for their phases, not actionable yet)

- **Phase 2 — interactive preview strategy:** spike showed half-size decode+process is 1.1–1.8s on 45–60MP files; live slider feedback needs viewport-resolution rendering (candidate: half-size + downscale, or reduced-size pipeline). Decide when Phase 2 starts.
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
