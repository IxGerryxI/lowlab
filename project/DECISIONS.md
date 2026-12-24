# LowLab Decision Log

Decisions below originate from the user-provided AGENTS.md (2026-08-26) and are recorded as accepted. AGENTS.md is authoritative for the coding agent; any future decision contradicting it must be flagged to the user first.

---

## Technology stack: Rust + egui + LibRaw bindings

**Date:** 2026-08-26
**Status:** Accepted (source: AGENTS.md)

### Context

LowLab needs a language, GUI framework, and RAW decoding library.

### Decision

Rust as the language, egui as the GUI framework, LibRaw (via Rust bindings; AGENTS.md names `libraw-rs`) for camera RAW decoding.

### Rationale

Rust gives memory safety and performance for image processing; egui is lightweight, immediate-mode, and fits the "small and maintainable" goal; LibRaw is the mature standard for RAW decoding across camera formats.

### Alternatives considered

Other GUI toolkits (GTK, Qt, Iced), other RAW loaders (rawloader, dcraw-based tooling).

### Consequences

- The exact bindings crate must be verified for existence, maintenance status, and static-linking support before implementation starts (see ROADMAP spike). If `libraw-rs` is not viable, the decoding-crate decision must be revisited — this would contradict AGENTS.md and must be escalated to the user.
- egui constraints (immediate mode, texture handles) shape the rendering architecture.

---

## Platform and distribution: Linux-first, self-contained

**Date:** 2026-08-26
**Status:** Accepted (source: AGENTS.md)

### Context

Where LowLab runs and how it is distributed.

### Decision

Linux-first. Prefer static linking, avoid runtime dependencies, distribute as standalone binary or AppImage. Users must not need to install LibRaw manually.

### Rationale

Simplicity of distribution; matches the target audience and the small-codebase goal.

### Alternatives considered

Cross-platform from day one; dynamic linking against system LibRaw.

### Consequences

- Build toolchain must support static linking of LibRaw (verify early).
- Packaging must not drive architectural decisions.

---

## Architecture: ui / core / pipeline separation with worker concurrency

**Date:** 2026-08-26
**Status:** Accepted (source: AGENTS.md)

### Context

How the codebase is organized and how heavy processing coexists with a responsive UI.

### Decision

Three-way separation: `/src/ui/` (egui presentation), `/src/core/` (state, orchestration, workers), `/src/pipeline/` (non-destructive processing). Background worker threads do all heavy work; message passing with "latest adjustment state wins"; egui update loop never blocks; large buffers never behind locks.

### Rationale

Keeps the UI responsive, keeps business logic testable outside egui, keeps the codebase maintainable.

### Alternatives considered

Synchronous processing in the UI loop; shared mutable state with locks on image buffers.

### Consequences

- All processing requests need a latest-wins dispatch mechanism (e.g., channel with replacement semantics).
- Pipeline must be designed as independently testable stages.

---

## Editing model: fully non-destructive pipeline in f32 linear RGB

**Date:** 2026-08-26
**Status:** Accepted (source: AGENTS.md)

### Context

How edits are represented and at what precision.

### Decision

Original RAW data stays immutable; adjustments are pipeline operations. Working buffers are f32 linear RGB (or u16 high-bit-depth). 8-bit conversion only at the final step for egui preview or export. Color space transitions are explicit: Camera RAW RGB → Linear RGB → Working Color Space → sRGB display output.

### Rationale

High image quality is a core goal; early 8-bit conversion destroys precision.

### Alternatives considered

Processing in u8/8-bit display space; implicit color management.

### Consequences

- Every pipeline stage must declare its color space in/out.
- Previews are derived artifacts, never processing inputs.

---

## Persistence: one sidecar per RAW file, multiple edits inside

**Date:** 2026-08-26
**Status:** Accepted (source: AGENTS.md)

### Context

How edits are stored without touching original RAW files.

### Decision

One sidecar file per source RAW (e.g., `image.NEF.lowlab`), containing all edits for that file. Sidecars store only parameters/geometry/mask definitions — never rendered pixels. Multiple independent edits ("virtual copies") per file, each with a stable UUID/slug identity. TOML via serde with a mandatory schema version field; global metadata separated from per-edit state. Debounced async auto-save.

### Rationale

Non-destructive storage, small file footprint, forward compatibility via versioned schema.

### Alternatives considered

Database/catalog storage; one sidecar per edit; JSON/YAML formats.

### Consequences

- Sidecar schema must be designed before or alongside the MVP editing features.
- Active edit referenced by stable id, never by index.

---

## Local adjustments: mask-centric, not layer-centric

**Date:** 2026-08-26
**Status:** Accepted (source: AGENTS.md; masking itself is a future phase)

### Context

How local adjustments will eventually work.

### Decision

Masks are f32 spatial weight maps in [0.0, 1.0], non-destructive, generated at preview resolution for interaction and full resolution for export. Pipeline consumes abstract mask weights, agnostic to mask source (brush, gradient, luminance, color range, AI). No layer stacks or blend-mode graphs.

### Rationale

Local adjustments without Photoshop-style complexity.

### Alternatives considered

Full layer/compositing model.

### Consequences

- Pipeline operations should be designed from the start to accept optional mask weights (or the interface should anticipate it) to avoid painful retrofits.
- Masking itself is explicitly future work, not MVP.

---

## MVP scope confirmed

**Date:** 2026-08-26
**Status:** Accepted (user-confirmed)

### Context

The MVP boundary needed to be defined before implementation.

### Decision

MVP = folder browsing + RAW viewing + exactly nine adjustments (exposure, white balance, contrast, saturation, vibrance, highlights, shadows, whites, blacks) + presets (built-in and user-created) + sidecar auto-save (multi-edit schema-ready, single-edit frontend) + JPEG export (full-res, sRGB, quality slider). Masking and multiple-edits UI are excluded from the MVP but prepared for in backend/schema. See MVP.md.

### Rationale

User answers to the scope questions (2026-08-26). Nine adjustments cover the essential tonal/color toolkit; everything else defers without blocking the core loop.

### Alternatives considered

Including masking or multi-edit UI in the MVP (rejected: both are larger features; backend readiness satisfies the "no future refactor" requirement instead).

### Consequences

- Any new feature request against the MVP is now a scope change and must go through this log.
- Crop/rotate is NOT in the confirmed MVP list; deferred to early post-MVP (Phase 5.5).

---

## Crop/rotate deferred to early post-MVP

**Date:** 2026-08-26
**Status:** Accepted (user-confirmed)

### Context

Crop/rotate was not in the user's MVP adjustment list, but AGENTS.md mentions crop settings as example per-edit state.

### Decision

Crop/rotate is excluded from the MVP but will be built immediately after the MVP is complete (Phase 5.5 in ROADMAP.md).

### Rationale

User confirmed it's not MVP-essential but should follow quickly.

### Consequences

- Sidecar schema v1 should reserve crop/rotate parameters (or be designed to accommodate them without migration).
- Pipeline stages should be designed to accept spatial transforms (or anticipate them) to avoid painful retrofits.

---

## Preset model: layered adjustments, neutral sliders, frozen preset snapshot

**Date:** 2026-08-26
**Status:** Accepted (user requirement + derived design)

### Context

User requirement: applying a preset must not change slider positions; sliders remain neutral so the user can correct the preset.

### Decision

- Adjustment state has two layers: preset base parameters and user slider corrections.
- Effective value per parameter = neutral value + preset offset + user slider offset.
- UI displays only the user correction layer; the image reflects the effective value.
- Sidecar stores a frozen copy of the applied preset's parameters (plus preset id/name for display), never just a reference to a mutable preset definition.
- "Create preset" snapshots the current effective state as the new preset's parameters.

### Rationale

Frozen snapshots keep old edits rendering identically even if built-in or user presets change between app versions. Additive composition keeps the model simple, deterministic, and unit-testable, and matches the "sliders correct the preset" intent.

### Alternatives considered

- Presets write directly into slider values (rejected: contradicts user requirement).
- Storing only a preset reference in the sidecar (rejected: edits would silently change when preset definitions change).

### Consequences

- Pipeline consumes effective (composed) parameters; composition is a small, testable core module.
- Switching presets keeps user corrections (confirmed 2026-08-26).

---

## RAW bindings crate: rsraw adopted

**Date:** 2026-08-26
**Status:** Accepted (user-approved 2026-08-26; supersedes AGENTS.md literal wording, which was updated accordingly)

### Context

AGENTS.md names `libraw-rs` as the core crate and simultaneously requires: verify crate capabilities, prefer mature/actively maintained crates, static linking, no user-installed LibRaw.

### Findings (crates.io, 2026-08-26)

- `libraw-rs` v0.0.4: exists, but last published 2021-02, self-described "work in progress", ~200 lines, wraps LibRaw 0.20.1 (outdated). Dormant.
- `rsraw`/`rsraw-sys` v0.1.1: updated 2026-03; comprehensive LibRaw wrapper; **compiles LibRaw from source (submodule) and links it statically**; 400+ camera models; demosaicing, white balance, metadata, thumbnail extraction (useful for folder browsing); needs cmake + C++ compiler at build time only.
- `rawler` (dnglab, pure Rust, very active): confirmed via docs.rs — it delivers RAW sensor data + metadata only; demosaicing is left to the consumer (its own doc example hand-rolls a crude demosaic). Pre-1.0 (0.7.x), API still moving. License is LGPL-2.1, which adds compliance constraints for a statically linked self-contained binary. Fallback only; not the right time for MVP.

### Decision

Adopt `rsraw` (with `rsraw-sys` for lower-level access where needed) as the bindings crate, approved by the user ("a solid choice to build on"). LibRaw remains the decoding engine; it is compiled from source and linked statically via the crate. Final confirmation comes from the Phase 0 spike: static link check, decode a real RAW, thumbnail extraction, u16/f32 handoff, WB/color-matrix control point.

### Alternatives considered

- Stay on `libraw-rs` (AGENTS.md literal): rejected — dormant since 2021, unclear static/vendored build story, conflicts with AGENTS.md's own dependency policy.
- `rawler`: pure-Rust fallback if the LibRaw-based options fail the spike.

### Consequences

- AGENTS.md updated to name `rsraw` (keeping the file authoritative for the coding agent).
- Spike must confirm: static linking works, no runtime deps, acceptable decode speed, u16/f32 handoff into our pipeline, control over WB/color-matrix stage.
- Build-time requirements: cmake + C++ compiler (dev machines / CI only, never the end user).

---

## Full-spectrum support: channel-level WB control, swappable color matrices

**Date:** 2026-08-26
**Status:** Accepted (design constraint, no MVP scope change)

### Context

User goal: give full-spectrum camera users a great experience. Full-spectrum cameras decode normally, but standard camera color matrices (which assume the original IR-cut filter) produce wrong colors.

### Decision

- White balance is built on **channel-level multipliers**, never locked to preset WB values.
- Camera→working color matrices are **swappable/configurable**, never hardcoded assumptions.
- MVP WB UI shape is decided in Phase 2; no new MVP features added.

### Rationale

Full-spectrum support is primarily a color-pipeline design issue, not a decoder issue. By keeping WB and matrix control flexible, we enable full-spectrum users to correct color without adding new features.

### Consequences

- Pipeline's WB stage must accept arbitrary channel multipliers (not just kelvin/tint presets).
- Color matrix application must be a configurable stage, not baked into the decoder output.
- Future candidates (post-MVP): custom WB picker (sample neutral from image), custom camera profiles. These are tracked as design constraints, not MVP features.

---

## Phase 0 spike results & RAW integration point

**Date:** 2026-08-26
**Status:** Accepted (spike verified empirically on Nikon Z 8 NEF 45MP and Sony A7RM4 ARW 60MP)

### Context

The rsraw/LibRaw foundation had to be proven before implementation: decode, thumbnails, WB/matrix control (full-spectrum), static linking, performance, license.

### Verified results (all gates passed)

| Gate | Result |
|---|---|
| Decode + metadata | open+metadata ~1ms; full decode (unpack) 0.5–1.4s |
| Embedded thumbnails | 0.2–5ms; up to full-size JPEG previews → folder-browser strategy validated |
| Raw sensor access | Bayer data reachable after unpack, pre-WB/pre-demosaic |
| Channel-level WB | `params.user_mul` applies as channel multipliers (auto/camera WB off) — full-spectrum requirement met |
| Color matrix control | `color.rgb_cam` override works where a matrix exists; `output_color=0` + linear gamma (`gamm=[1,1]`) + `no_auto_bright=1` yields camera-linear RGB on both test cameras |
| Static linking | Achieved: final binary links only glibc (libc/libm/ld); LibRaw + C++ runtime embedded; 1.8MB release binary runs clean |
| Performance | Full-res 16-bit process: 5–7s, 274–366MB buffer (export path). Half-size: 1.1–1.8s (too slow for live sliders) |

### Key finding

LibRaw's built-in camera-matrix tables are INCOMPLETE: Nikon Z 8 has no matrix in LibRaw 0.21.3 (rgb_cam left at identity). Therefore LowLab must NOT rely on LibRaw for color conversion. This empirically confirms the AGENTS.md explicit-color-pipeline rule.

### Decision (integration point)

LowLab consumes **camera-linear RGB** from LibRaw (`output_color=0`, `gamm=[1,1]`, `no_auto_bright=1`) and owns all color processing (WB multipliers, camera→working matrix, tone mapping) in `/src/pipeline/`. Camera WB multipliers for "as-shot" rendering are read from LibRaw metadata (`cam_mul`) and applied by us, not by LibRaw.

### Additional findings

- rsraw-sys compiles LibRaw 0.21.3 from source via the `cc` crate — **cmake is NOT required** (README is wrong); build needs a C++ compiler and libclang (for bindgen). The crates.io package includes the LibRaw sources (verified `include` list).
- Zero-non-glibc linking required a small build.rs change in rsraw-sys: suppress cc's automatic dynamic `-lstdc++` (`cpp_link_stdlib(None)`), emit a `cargo:rustc-link-search=native=<gcc-lib-dir>` (queried via `-print-file-name=libstdc++.a`), and link static `stdc++`/`gcc_eh`/`gcc` after `libraw` (link order matters). → Requires upstream PR, fork, or vendoring; decision deferred to Phase 1.
- Sandbox-only workaround used here: skip bindgen via the crate's checked-in bindings (no libclang available). Real dev machines just install `libclang-dev`.
- License: LibRaw is dual-licensed **LGPL-2.1 / CDDL-1.0**. Both are well-trodden for bundled photo apps; CDDL (file-level copyleft) is the common choice for proprietary static distribution, LGPL static linking requires relinking provisions. **Flag for legal review before public release.**

### Consequences / follow-ups

- Phase 1 decides how the rsraw-sys build.rs patch is carried (upstream PR vs. fork vs. vendored copy in our workspace).
- Phase 2 must solve interactive preview speed: half-size is still 1–2s; viewport-resolution rendering strategy is an open design item.
- Export path runs the full-res 5–7s process on a background worker with prompt buffer release (274–366MB per image).

---

## rsraw-sys patch carrying: vendored

**Date:** 2026-08-27
**Status:** Accepted

### Context

Phase 0 spike required a small build.rs patch to rsraw-sys to achieve glibc-only static linking. The patch needed to be carried forward into the actual project.

### Decision

Vendor rsraw-sys (and rsraw) into `code/vendor/` with the static-linking patch applied. The repo's `.cargo/config.toml` sets `RSRAW_SYS_CHECKED_IN_BINDINGS=1` so builds work without libclang (the checked-in bindings are generated from the bundled LibRaw headers and are target-independent).

### Rationale

- **Fork/PR not actionable from this environment** (no GitHub access, no `gh` CLI).
- **Vendoring is immediately executable**, self-contained (matches LowLab's own philosophy), and the cost is minimal (2.3MB total including LibRaw 0.21.3 sources).
- The patch is small, well-documented in `vendor/VENDORING.md`, and easy to re-apply when upgrading.

### Alternatives considered

- **Upstream PR**: cleanest long-term, but requires GitHub access and depends on maintainer responsiveness (last release March 2026). Will be submitted as a courtesy when GitHub access is available; if merged, vendoring can be dropped.
- **Fork + git dependency**: full control, easy to revert if PR merges. Also requires a GitHub host — not executable here.

### Consequences

- `code/Cargo.toml` uses path dependencies: `rsraw = { path = "vendor/rsraw" }`.
- `vendor/rsraw/Cargo.toml` patched to use `rsraw-sys = { path = "../rsraw-sys" }`.
- `vendor/rsraw-sys/build.rs` carries two patches: (1) static C++ runtime linking with gcc-lib-dir search path, (2) env-var switch to use checked-in bindings.
- Build prerequisites: g++ required; libclang-dev optional (repo defaults to checked-in bindings).
- When rsraw releases a new version with the patch merged, delete `vendor/` and depend on crates.io.

---

## Scope expansion: Library grid, Import, Culling, Ratings, and Non-RAW viewing

**Date:** 2026-12-02
**Status:** Accepted (implemented; documented retroactively)

### Context

The original MVP scope excluded an import step, ratings, and non-RAW viewing in favor of a minimal folder list opening straight into a RAW viewport. During implementation after Phase 1, practical photo-management workflows (browsing shoots across folders, ingesting cards from removable drives, culling and rating shots, and inspecting companion JPEGs/PNGs alongside RAWs) were built ahead of Phase 2 (Adjustments).

### Decision

Expand the app's Library capabilities while keeping the filesystem + sidecar model (no image catalog database):

- **Folder browsing & Library grid:** multi-root folder tree with live recursive filesystem watching (`notify-debouncer-mini`) and an async thumbnail grid (`ThumbWorker`) supporting subfolder toggles, folder grouping, sorting (capture date / rating), and filtering (camera, lens, minimum rating).
- **Non-RAW display viewing:** JPEG, PNG, WebP, BMP, GIF, and TIFF decode via the `image` crate (with EXIF orientation) as display-only viewers (no `f32` processing pipeline).
- **Import workflow:** modal dialog listing Linux `/proc/mounts` drives with live mount watching, thumbnail selection grid, destination folder tree + optional subfolder creation, Move/Copy background transfer, collision skipping, and paired `.lowlab` sidecar transfer.
- **Culling & ratings:** 0–5 star `rating_override` and `cull_flag` (`none`/`red`/`yellow`/`green`) stored in per-image `.lowlab` sidecar global metadata; modal culling review dialog with background preview decoding, keyboard shortcuts, filmstrip, grouped drag-and-drop summary, and OS trash deletion (`trash` crate).
- **Metadata inspector:** right sidebar showing file stats, camera/lens/exposure/GPS metadata extracted via LibRaw, `kamadak-exif`, and a verified Nikon maker-note lens table.

### Rationale

Gives photographers a complete end-to-end ingest → cull → browse workflow on top of plain folders and sidecars without introducing a heavyweight catalog database.

### Alternatives considered

- Deferring Library grid, import, and culling until after Phase 5 export (rejected in practice — these workflows were prioritized first).

### Consequences

- MVP.md, PROJECT.md, ROADMAP.md, and CHANGELOG.md updated to reflect the expanded Library/Import/Culling scope.
- Additional crates in `Cargo.toml`: `egui_extras` (SVG icons), `image`, `kamadak-exif`, `serde`, `toml`, `uuid`, `notify-debouncer-mini`, `trash`.
- General EXIF/IPTC/XMP editing and an image catalog database remain out of scope.

---

## Global preferences persistence: bundled SQLite (`rusqlite`)

**Date:** 2026-12-02
**Status:** Accepted (implemented; documented retroactively)

### Context

User-added library roots and UI preferences (folders-only toggle, subfolder/grouping/images-only toggles, library sort order, default import mode) needed to persist across restarts without adding runtime dependencies.

### Decision

Store global application preferences in a small SQLite database at `$XDG_CONFIG_HOME/lowlab/settings.sqlite3` (falling back to `~/.config/lowlab/settings.sqlite3`), using `rusqlite` with the `bundled` feature and a debounced background writer (`SettingsWorker`, schema version via `PRAGMA user_version`).

### Rationale

SQLite with `bundled` stays self-contained (no external runtime library), provides atomic transactions and schema versioning, and handles raw non-UTF-8 Unix path bytes cleanly (`BLOB` storage for `library_roots`).

### Alternatives considered

- A TOML config file (simpler, but requires escaping/encoding non-UTF-8 Unix paths and manual atomic-write boilerplate).

### Consequences

- Strictly limited to **global application preferences** — never used as an image catalog or per-photo metadata store. All per-image state (ratings, cull flags, virtual edits, adjustments) lives solely in per-file `.lowlab` TOML sidecars.

---

## Phase 2 preview strategy: worker-owned downscaled linear cache

**Date:** 2026-12-02
**Status:** Accepted (user-approved)

### Context

Phase 0 showed half-size decode+process takes 1.1–1.8s on 45–60 MP RAWs, and Phase 1 re-decoded the RAW on every request and sent the multi-dozen-MB `f32` buffer to the UI. Live slider interaction requires fluid (~10–25 ms) preview updates without blank flashes or viewport zoom/pan resets.

### Decision

- Separate `OpenFile` (decode RAW once) from `RenderAdjustments` (re-render adjustments on the active RAW) in `core/worker.rs`.
- Keep the decoded camera-linear preview buffer owned exclusively by the worker thread (never behind a lock, never sent to the UI).
- Downscale the decoded camera-linear `f32` buffer once on open using a deterministic box/area filter to a `<=2048 px` long-edge working preview base, immediately dropping the larger half-size buffer.
- Reuse a single pre-allocated `Vec<f32>` scratch buffer on the worker for every `RenderAdjustments` pass; return only 8-bit sRGB preview bytes to the UI.

### Rationale

Decoding once removes the 1–2s LibRaw cost from slider drags; capping the working preview at 2048 px long edge keeps 9-stage `f32` processing + fast sRGB LUT encoding around 10–25 ms while maintaining sharp on-screen quality and low RAM footprint.

### Consequences

- `LoadedContent::Raw` carries metadata + 8-bit `preview_rgb` only, not `LinearRgbImage`.
- `AppState::render_adjustments` keeps the current image visible while rendering; `PollOutcome::PreviewUpdated` updates the GPU texture without resetting viewport zoom/pan.
- Export (Phase 5) will run a dedicated full-resolution decode+process pass on demand.

---

## Phase 2 color pipeline: linear Rec.709/sRGB working space & swappable `ColorMatrix`

**Date:** 2026-12-02
**Status:** Accepted (user-approved)

### Context

Phase 0 proved LibRaw's built-in camera matrix tables are incomplete (e.g., Nikon Z 8 has no entry), and full-spectrum converted cameras require swappable camera→working color matrices rather than baked-in assumptions.

### Decision

- Adopt **linear Rec.709 / sRGB** as the MVP working color space, keeping all transitions explicit (`Camera RAW RGB -> White-Balanced Camera Linear -> Working Linear Rec.709/sRGB -> sRGB Display Output`).
- Represent camera→working conversion as an explicit, swappable `ColorMatrix([[f32; 3]; 3])` pipeline stage.
- Populate the default matrix from LibRaw's `data.color.rgb_cam` (populated during `RawImage::open()` even when `output_color = 0`), validating finiteness and positive row sums and falling back cleanly to `ColorMatrix::IDENTITY` when absent.

### Rationale

Matches MVP sRGB-only display and export cleanly, gives accurate out-of-the-box colors for cameras LibRaw supports, and keeps full-spectrum / missing-camera custom profiles trivially pluggable without refactoring pipeline internals.

### Consequences

- `RawMetadata` carries `camera_to_srgb: ColorMatrix`.
- Culling previews (`core/pipeline_bridge.rs`) also apply `ColorMatrix` so neutral colors match Develop.

---

## Phase 2 white balance: relative Temperature/Tint over channel-level multipliers

**Date:** 2026-12-02
**Status:** Accepted (user-approved)

### Context

Full-spectrum support requires the pipeline WB stage to operate on channel-level multipliers (`[f32; 3]`), while Phase 3 requires presets and user sliders to compose additively from neutral (`0.0`).

### Decision

- Keep the pipeline WB stage (`apply_white_balance`) strictly channel-multiplier based (`[f32; 3]`).
- Represent WB adjustments in `AdjustmentState` and the MVP Develop UI as relative `wb_temperature` (`-100..=100`, neutral `0.0`) and `wb_tint` (`-100..=100`, neutral `0.0`) offsets.
- Map `(camera_wb, wb_temperature, wb_tint)` deterministically to `[f32; 3]` multipliers applied on top of headroom-normalized as-shot `cam_mul`, normalized to preserve perceived luminance.

### Rationale

Neutral `0.0` relative offsets compose cleanly with Phase 3's `neutral + preset + user` model and feel intuitive for photographers, while keeping the underlying pipeline stage fully multiplier-driven for future full-spectrum WB pickers or direct channel controls.

### Consequences

- At `(0.0, 0.0)`, multipliers equal normalized as-shot `cam_mul` identically.

---

## Scope expansion: Texture, Clarity, Dehaze, Histogram & Develop Filmstrip

**Date:** 2026-12-02
**Status:** Accepted (user-approved)

### Context

During Phase 2 review, the user requested three additional Presence adjustments (Texture, Clarity, Dehaze), an RGB + Luminance histogram at the top of the Develop right sidebar, gradient slider tracks for Exposure/Temperature/Tint, and a bottom horizontal scrollable filmstrip in Develop mode.

### Decision

- Expand MVP adjustments from 9 to **12**: add **Texture**, **Clarity**, and **Dehaze** (`-100..=100`, neutral `0.0`) as mask-ready (`Option<MaskView>`) `f32` linear pipeline stages (`src/pipeline/detail.rs`) persisted in sidecar v1 (`#[serde(default)]`, backward-compatible).
- Compute the 256-bin RGB + Luminance **Histogram** strictly off the UI thread (`src/pipeline/histogram.rs`) during preview render / display load and render it at the top of the right sidebar in `Develop` (`src/ui/histogram.rs`).
- Add a bottom horizontal scrollable **Filmstrip** in `Develop` (`src/ui/filmstrip.rs`) reusing `LibraryState`'s existing `ThumbWorker` and thumbnail textures.

### Rationale

Presence controls (Texture, Clarity, Dehaze), a live histogram, visual gradient sliders, and single-click filmstrip navigation significantly speed up real-world RAW development while staying small, fast, and non-destructive.

### Consequences

- `MVP.md`, `TASKS.md`, and `CHANGELOG.md` updated to reflect 12 adjustments + histogram + Develop filmstrip.
- Spatial radii for Texture, Clarity, and Dehaze scale proportionally to image long-edge so `<=2048 px` previews match Phase 5 full-resolution exports.

---

## 5-Step Develop Workflow, Preset Scope & Self-Contained Dependency Strategy

**Date:** 2026-12-03
**Status:** Accepted (user-confirmed)

### Context

To organize RAW development cleanly as LowLab grows beyond Phase 2's 12 sliders, the user defined a 5-step development workflow (`Technical Corrections → Exposure & White Balance → Color Grading → Masks → Effects`) and evaluated whether to scaffold the workflow structure first or implement features first.

### Decision

1. **Thin structure first, then vertical slices:** Introduce the lightweight 5-step UI navigation, step-grouped sidecar v1 schema, and step-structured pipeline now without dead placeholder panels or speculative schemas for unbuilt tools, then build remaining steps incrementally.
2. **5-step boundaries & user flow:**
   - **Step 1 (Technical Corrections):** Linked `Exposure` aid slider (bound to the same `exposure_ev` as Step 2 to spot blemishes/dust; no Contrast slider here), plus future Lens Corrections, Crop & Straighten, and Sensor Dust/Blemish Removal.
   - **Step 2 (Exposure & White Balance):** Pure per-photo normalization — White Balance (`Temperature`/`Tint`), Exposure (shared `exposure_ev`), future Auto Exposure, Contrast, Highlights, Shadows, Whites, Blacks, Texture, Clarity, Dehaze.
   - **Step 3 (Color Grading):** Presets button at top of sidebar (opens modal Preset dialog), Vibrance & Saturation (moved from Step 2), plus future HSL/Color Mixer, Split Toning, and RGB/Channel Curves.
   - **Step 4 (Local Adjustments / Masks):** Radial/Linear gradients and local exposure/contrast/color masks.
   - **Step 5 (Output Effects):** Sharpening & Masking, Grain, Vignette.
3. **Preset ownership:** Presets strictly own **Steps 3 & 5 (Color Grading + Output Effects)**, preserving the neutral-slider additive model from 2026-08-26. Steps 1, 2, and 4 remain per-photo normalization/geometry/masking and are never overwritten by presets.
4. **UI & Preview rules:**
   - Slim horizontal 5-chevron bar above the Develop viewport (non-linear clickable, all 5 names visible; unbuilt Steps 4 & 5 dimmed/disabled until their first real controls land; default Step 2 until Step 1's core tools exist).
   - Right sidebar displays only the active step's controls below the pinned Histogram, with per-step reset, Back/Next navigation, and global Reset all.
   - Viewport always renders the full composite edit (`1 → 2 → 3 → 4 → 5 → sRGB`) regardless of active step (except spatial overlays like Crop/Dust in Step 1).
5. **Sidecar v1 in-place grouping:** Group `AdjustmentState` into `normalization` (Step 2) and `color` (Step 3) sub-tables in `schema_version = 1` (pre-release, no v1→v2 migration). Future steps (`technical`, `masks`, `effects`) and frozen `preset` snapshots (`color` + `effects`) attach cleanly alongside them.
6. **Self-contained dependency strategy:** Stay aligned with `AGENTS.md` static-linking / zero-runtime-dependency goals — evaluate Lensfun's optical math in pure Rust against bundled/loaded Lensfun XML profiles (avoiding C++/`glib-2.0` runtime deps), and build Step 4 with pure-Rust geometric/luminance/brush masks first while deferring Subject/Sky AI masking as an optional add-on.
7. **Implementation order:** Thin 5-step structure → Steps 3 & 5 + Step 3 Presets dialog (before Export) → Step 1 (Technical Corrections) → Step 4 (Masks) → Export & Packaging.

### Rationale

Separating normalization (Steps 1–2) from creative grading/effects (Steps 3 & 5) makes presets safe to swap without disturbing exposure or white balance, avoids retrofitting `AdjustmentState` and `develop.rs` later, and keeps the Linux binary self-contained.

### Consequences

- `ROADMAP.md`, `MVP.md`, `TASKS.md`, and `CHANGELOG.md` updated to reflect the 5-step workflow structure and revised milestone order.
- Existing pre-release `.lowlab` sidecars keep ratings/cull flags; legacy flat adjustment keys are ignored in favor of grouped `normalization`/`color` tables.

---

## Step 1 (Technical Corrections): Pure-Rust Lensfun XML, Poisson Dust Healing, Crop & Straighten, and Post-Step-1 Worker Cache

**Date:** 2026-12-04
**Status:** Accepted (user-approved plan, implemented)

### Context

Step 1 needed Crop & Straighten, Lensfun lens profile corrections, sensor dust/blemish removal, and fast interactive Step 2–5 slider performance without introducing C++/`glib-2.0` runtime dependencies.

### Decision

1. **Step 1 execution order (all in camera-linear RGB `f32`, pre-WB/pre-ColorMatrix):**
   `1a. Lens Corrections (Vignetting in linear light -> single-pass Catmull-Rom Distortion + TCA)` → `1b. Sensor Dust / Blemish Removal (pre-crop, post-lens normalized coordinates)` → `1c. Crop & Straighten (90° turns, flips, fine straighten angle, crop rect)`.
2. **Pure-Rust Lensfun XML support:** Promote `roxmltree = "0.20"` and `flate2` (pure-Rust `rust_backend`, both already in `Cargo.lock` with zero new transitive crates) to embed a gzip-compressed snapshot of all 56 upstream Lensfun XML files (`code/assets/lensfun/lensfun-db.xmls.gz`, 544 KB, `CC-BY-SA-3.0` attributed in `ATTRIBUTION.md`) directly into the binary via `include_bytes!`, layered with standard Linux/XDG/portable dirs, `LOWLAB_LENSFUN_DIR`, and an optional user-configured directory in Settings (`settings.sqlite3` v2 `lensfun_dir`, live-reloaded off the UI thread). Enable `roxmltree`'s `allow_dtd: true` option for upstream Lensfun `<!DOCTYPE>` declarations. Support `poly3`/`poly5`/`ptlens`/`acm` distortion, `linear`/`poly3`/`acm` TCA, and `pa` vignetting with focal/aperture/distance interpolation.
3. **Sensor dust / blemish removal:** Deterministic auto-donor concentric-ring search (with optional manual donor override) supporting `Heal` (gradient-domain Laplace/Poisson residual solved via fast local SOR so donor grain is preserved while target illumination gradients match seamlessly) and `Clone` (direct feathered transfer).
4. **Crop & Straighten UX (`RenderMode::CropPreview` vs `Final`):** Interactive crop-handle dragging runs at 60+ FPS purely in egui over the uncropped rotated canvas without dispatching worker renders; committing or leaving Step 1 runs `RenderMode::Final` with Catmull-Rom resampling and re-fits the viewport when output dimensions change (`PollOutcome::PreviewUpdated { size_changed }`).
5. **Two-tier worker cache (`CachedRaw`):** Worker keeps an immutable `preview_base`, an optional `post_lens` buffer (only when lens + dust/crop are both active), and a `post_step1` buffer keyed by `Step1CacheKey`. Step 2–5 slider drags hit `post_step1` (0 ms Step 1 overhead), and zero extra memory is allocated when Step 1 is neutral.
6. **Sidecar v1 schema extension:** Attach `[edits.adjustments.technical]` (`lens`, `crop`, `spots`) alongside `normalization` and `color` in `schema_version = 1`, omitted when neutral. Default Develop landing step moves to Step 1 (`DevelopStep::Technical`).

### Rationale

Keeps the Linux binary completely self-contained, prevents dust coordinates from drifting when cropping/straightening, delivers instant 60 FPS crop handle interaction, and preserves Phase 2's 10–25 ms Step 2–5 slider speed.

### Consequences

- `ROADMAP.md`, `TASKS.md`, `MVP.md`, and `CHANGELOG.md` updated to record Step 1 completion.
- Export (Phase 6) will run the same deterministic `apply_technical_stage` at full sensor resolution.

---

## Phase 3: Color Grading (Step 3), Output Effects (Step 5), Presets, WB Pipette & Full-Spectrum Support

**Date:** 2026-12-07
**Status:** Accepted (user-approved plan, implemented)

### Context

Phase 3 needed to complete Steps 3 & 5 of the 5-step Develop workflow, ship the Step 3 modal Presets dialog honoring the neutral-slider layered composition rule (2026-08-26), and add a White Balance pipette plus practical full-spectrum / infrared photography controls without adding any new crates or runtime dependencies.

### Decision

1. **White Balance Pipette & Full-Spectrum controls (Step 2):**
   - Viewport WB Pipette (`ui/wb_overlay.rs`) dispatches `WorkerRequest::SampleWhiteBalance` to sample a `5×5` trimmed-mean patch directly from the worker-owned `post_step1` camera-linear buffer, computes exact neutralising multipliers anchored at `G = 1.0`, stores them in `normalization.wb_custom_mul`, and resets `wb_temperature` / `wb_tint` to `0.0` for fine-tuning on top.
   - Collapsible `Full-Spectrum & Profile` controls in Step 2 add `ColorProfile` (`CameraDefault` LibRaw `rgb_cam` vs `RawSensorIdentity`), `WbRange` (`Standard` `±0.6/±0.25` stops vs `Wide` `±2.0/±1.0` stops), and direct log-scaled `R / G / B` channel multipliers (`0.05..=16.0`).
2. **Step 3 (Color Grading) execution order in working linear Rec.709/sRGB (all mask-ready):**
   `3a. Channel Mixer (3×3 additive offsets + 1-click R↔B / R↔G / G↔B swaps)` → `3b. 8-band HSL / Color Mixer (raised-cosine hue weights)` → `3c. Vibrance & Saturation` → `3d. 3-way Split Toning (Shadows / Midtones / Highlights + Balance)` → `3e. Master + R/G/B Monotone Cubic Hermite Tone Curves (HDR-preserving)`.
   Running Channel Mixer first ensures IR `R ↔ B` false-color swaps flow naturally into downstream HSL, Split Toning, and Curves.
3. **Step 5 (Output Effects) execution order in working linear Rec.709/sRGB (all resolution-independent & mask-ready):**
   `5a. Perceptual-Luma Unsharp Mask with Gradient Edge Masking` → `5b. Deterministic Procedural Film Grain` → `5c. Post-Crop Super-Elliptical Creative Vignette`. Enables `DevelopStep::Effects` in the workflow bar (skipping unbuilt Step 4 Masks cleanly).
4. **Layered Preset Composition & Storage (`core/presets.rs`, `core/preset_worker.rs`, `ui/preset_dialog.rs`):**
   - Presets strictly own Steps 3 & 5 (`ColorGradingState` + `EffectsState`), stored as a frozen `AppliedPreset` snapshot inside `AdjustmentState` in sidecar v1.
   - Scalar sliders & Channel Mixer offsets compose additively around neutral defaults; Split Toning tints compose via 2D Cartesian vector addition; Tone Curves compose functionally (`f_user(f_preset(x))`) as exact single-LUT lookups during live rendering and resampled knots when saving a preset.
   - User presets persist as individual atomic `.toml` files in `$XDG_CONFIG_HOME/lowlab/presets/` via a non-blocking `PresetWorker` thread; 9 curated Color & B&W built-in presets ship compiled-in.

### Rationale

Keeps the binary completely self-contained with zero new crates, delivers exact full-spectrum / IR white balancing without slider clamping, preserves strict neutral-slider preset semantics across every Step 3 & Step 5 tool, and keeps all disk and linear-buffer operations off the UI thread.

### Consequences

- `ROADMAP.md`, `TASKS.md`, `MVP.md`, and `CHANGELOG.md` updated to record Phase 3 completion.
- Next implementation milestones are Phase 5 (Step 4 Masks) and Phase 6 (Full-res JPEG Export & Packaging).

---

## Phase 5: Step 4 (Local Adjustments / Masks) — Pure-Rust Composable Masks, Post-Step-3 Cache & Worker Overlay

**Date:** 2026-12-07
**Status:** Accepted (user-approved plan, implemented)

### Context

Step 4 needed non-destructive local adjustments across the 5-step Develop workflow while honoring `AGENTS.md` (mask-centric without Photoshop layer stacks, pure Rust with zero new crates, mask evaluation strictly in `/src/pipeline/` with reused buffers, overlay presentation in `/src/ui/`, and strict separation from Step 3/5 Presets).

### Decision

1. **Multi-component flat mask model (`core/sidecar.rs`):**
   - Attach `[edits.adjustments.masks]` (`MasksState { items: Vec<LocalMask> }`, omitted when empty) in `schema_version = 1`.
   - Each `LocalMask` stores a flat list of `MaskComponent`s combined sequentially via `Add`, `Subtract`, or `Intersect` (with per-component `enabled`/`invert`, plus mask-level `enabled`/`invert`/`opacity`), keeping LowLab mask-centric without nested layer trees.
   - Four pure-Rust parametric generators:
     - **Linear Gradient** (`start_x/y`, `end_x/y` in post-crop normalized coords, smoothstep ramp in isotropic pixel space).
     - **Radial Gradient** (`center_x/y`, `radius_x/y` normalized to `long_edge`, `angle_deg`, `feather` — aspect-correct rotatable ellipse).
     - **Brush** (`Vec<BrushStroke>` with `erase`, `radius` normalized to `long_edge`, `feather`, `flow`, distance-decimated `[f32; 2]` polylines evaluated via exact point-to-segment distance + AABB culling).
     - **Luminance Range** (`min`, `max`, `feather` over perceptual sRGB luminance `linear_to_srgb_fast`, preserving pure black at `min = 0` and HDR highlights `> 1.0` at `max = 1`).
2. **Post-crop coordinate space & resolution independence:**
   - Step 4 runs after Step 1 (Crop & Straighten), Step 2 (Normalization), and Step 3 (Color Grading) in working linear Rec.709/sRGB, so mask geometry lives in post-crop normalized `[0.0, 1.0]` coordinates with radii relative to `long_edge` (identical between `<=2048 px` previews and Phase 6 full-resolution exports).
3. **14 Local Adjustments via `MaskView` (`pipeline/mask_eval.rs`, `pipeline/tone.rs`):**
   - Extended `apply_global_tone_fused` to accept `Option<MaskView<'_>>` (skipping zero-weight pixels in a single parallel LUT pass).
   - Each mask drives 14 local adjustments in deterministic order: White Balance (`Temperature`, `Tint` in working linear RGB), `Exposure`, `Dehaze`, fused Tone (`Blacks`, `Whites`, `Shadows`, `Highlights`, `Contrast`), `Clarity`, `Texture`, `Vibrance`, `Saturation`, and `Sharpening`.
4. **Lazy `post_step3` worker cache & worker-evaluated overlay (`core/worker.rs`, `core/app_state.rs`, `ui/mask_overlay.rs`):**
   - `CachedRaw` maintains a lazy `post_step3` cache (allocated only while masks or Step 4 overlay inspection are active, released immediately when unused) plus reusable `mask_buf` / `comp_buf` allocations so mask handle drags, brush painting, and local slider adjustments skip Steps 1–3 completely.
   - When Step 4 overlay inspection is active (`Show Overlay (O)` or `Auto while editing`), the worker packs the selected mask's evaluated weights into compact `u8` alpha bytes (`MaskOverlayData`), which `ui::app` uploads to a dedicated translucent ruby-lith `TextureHandle` only when `mask_overlay_generation` advances.

### Rationale

Keeps the binary self-contained with zero new crates, delivers fluid interactive brush/gradient/luminance editing without recomputing Steps 1–3, evaluates luminance masks accurately on worker `f32` linear data rather than 8-bit previews, and keeps Step 4 strictly isolated from Step 3/5 Presets.

### Consequences

- All 5 workflow chevrons (`1. Technical → 2. Exposure & WB → 3. Color Grading → 4. Masks → 5. Effects`) are now enabled.
- `ROADMAP.md`, `TASKS.md`, `MVP.md`, and `CHANGELOG.md` updated to record Phase 5 completion; Phase 6 (Full-res JPEG Export & Packaging) is next.

---

## Export Presets, EXIF Preservation / Stripping & Same-as-Original Destination

**Date:** 2026-12-10
**Status:** Accepted (user-approved plan, implemented)

### Context

Users needed reusable export presets (including built-in `"Web"` and `"Print"` profiles), privacy controls to remove GPS or all metadata on export, and the ability to export directly into each image's original folder (with an optional subfolder). Previously `core/export.rs` encoded pixel-only JPEGs with no EXIF segment and supported only fixed-folder full-resolution export.

### Decision

1. **Export resize & DPI:** Add optional `max_long_edge` (`100..=20000 px`, never upscales; parallelized linear-light area downscale for RAWs, Lanczos3 for display images) and optional `dpi` (`1..=9999`, written to JFIF `PixelDensity` and EXIF resolution tags).
2. **Built-in & user export presets (`core/export_presets.rs`, `core/preset_worker.rs`):**
   - Ship read-only built-in **`Web`** (`2048 px`, `72 DPI`, Q82, Remove GPS, destination unchanged) and **`Print`** (Full res, `300 DPI`, Q95, Keep EXIF, destination unchanged).
   - Persist user export presets (including destination mode & subfolder) as atomic `schema_version = 1` TOML files in `$XDG_CONFIG_HOME/lowlab/export-presets/` via the existing background `PresetWorker` thread.
3. **EXIF preservation & stripping (`core/export_metadata.rs`):**
   - Preserve EXIF by default using existing `kamadak-exif 0.6.1` `Writer` + `image::ImageEncoder::set_exif_metadata` (zero new crates): copy allowlisted primary-IFD photographic TIFF/EXIF/GPS tags (excluding RAW structural tags, thumbnail IFDs, and `MakerNote` blocks that risk broken offsets or 64 KiB APP1 overflow), supplement missing camera/lens/exposure/GPS fields from LibRaw `RawMetadata` (for CR3 and similar formats), and always normalize `Orientation = 1`, exported dimensions, `ColorSpace = sRGB`, `Software = "LowLab"`, and DPI tags.
   - **Remove GPS** omits all `Context::Gps` tags and skips LibRaw GPS fallback; **Remove all metadata** omits the EXIF APP1 block entirely.
4. **Same-as-original destination & Settings v5:**
   - Replace `dest_folder: PathBuf` with `ExportDestination::{Folder { path }, SameAsOriginal}` so each selected file resolves its own parent directory (with optional relative `subfolder` applied beneath it), preserving `paths_refer_to_same_file` overwrite protection.
   - Persist new export defaults in `settings.sqlite3` schema v5 (`export_same_as_original`, `export_max_long_edge`, `export_dpi`, `export_remove_metadata`, `export_remove_gps`) while preserving v4 `import_history` and retaining `export_dir` when toggling `SameAsOriginal`.

### Rationale

Zero new crates, zero UI-thread disk I/O, safe handling of rotated/cropped exports and multi-folder batches, and practical distinction between Web and Print export workflows.

---

## Monochrome mode: Step 2 UI toggle, Step 3 pipeline collapse & unified B&W presets

**Date:** 2026-12-23
**Status:** Accepted (user-confirmed for Phase 7.1)

### Context

Users need a dedicated one-click way to develop photos in monochrome rather than dragging Saturation to `-100` in Step 3, while preserving color-filter tonal separation, darkroom toning, and clean interaction with B&W presets (including upcoming IR B&W presets).

### Decision

1. **UI placement:** Place a `Color | Monochrome` toggle at the very top of Step 2 (`Exposure & WB`) so photographers choose monochrome before shaping Exposure, Contrast, Highlights, and Shadows.
2. **Pipeline placement:** Keep Step 2 (`Normalization`) and the worker `post_step2` cache in full linear RGB. Perform the Rec.709 linear luminance collapse inside Step 3 (`apply_color_grading_stage`) **after** Channel Mixer & 8-band HSL and **before** Split Toning & Tone Curves (replacing Vibrance & Saturation when monochrome is active).
3. **Downstream UI adaptation:** When effective monochrome is active, Step 3 hides/disables Vibrance & Saturation and presents HSL as an 8-band Luminance-only `B&W Mix`; Step 4 (`Masks`) hides/gates local WB (`Temperature`/`Tint`), `Vibrance`, and `Saturation` so dodging & burning stays pure monochrome.
4. **Unified preset interaction (Option 1):** Add `monochrome: bool` to both `NormalizationState` (Step 2) and `ColorGradingState` (Step 3, used by B&W presets instead of `saturation = -100.0`), composed as `effective_monochrome = normalization.monochrome || preset.color.monochrome`. Step 2 indicates when Monochrome is active via the applied preset.

### Rationale

Keeping full RGB through Step 2, Channel Mixer, and HSL preserves WB tonal shifting, optical color-filter emulation, and 8-band B&W Mix, while running collapse before Split Toning enables sepia/selenium toning. Unifying Step 2 and B&W presets avoids two parallel B&W paths and prevents the neutral Saturation slider from leaking color back into B&W presets.

### Consequences

- Scheduled at the start of Phase 7.1 in `ROADMAP.md` and `TASKS.md` alongside Full-Spectrum / IR built-in presets and the built-in preset audit.

---

## Full-Spectrum & Profile UX Redesign: Decoupled Step 2 IR/Filter Presets, Auto WB & Per-Camera Defaults

**Date:** 2026-12-23
**Status:** Accepted (user-approved design & plan, implemented)

### Context

Phase 3's initial Step 2 `Full-Spectrum & Profile` section tucked `Color Profile`, `WB Slider Range`, and `R/G/B Channel Multipliers` inside a collapsed drawer below `Temperature`/`Tint` with no tooltips, an abrupt `3.33× / 4×` visual jump when toggling `Standard ↔ Wide`, conflicting WB reset buttons, coarse all-or-nothing Step 2 batch pasting, and no per-camera defaults for dedicated converted bodies. Putting IR white-balance setups inside Step 3 creative presets (`$XDG_CONFIG_HOME/lowlab/presets/`) would also violate Step 3/5 preset isolation.

### Decision

1. **Promoted 1-line `Color Profile` row & redesigned Step 2 drawer (`ui/develop.rs`, `pipeline/color.rs`):**
   - Place a compact 1-line `Color Profile` selector (`[Camera]` `[Raw Sensor]` + compact `[⋯]` camera-default menu) directly above `White Balance`, with plain-language tooltips and explicit indicators for silent no-ops (active Step 1d `Film Negative` inversion or missing LibRaw `rgb_cam` matrix).
   - Keep `Standard | Wide` inside `Full-Spectrum & Advanced WB`, auto-enabling `Wide` when switching to `Raw Sensor` (reverting to `Standard` on `Camera` when lossless) and rescaling `wb_temperature`/`wb_tint` proportionally on every toggle so the preview never jumps.
   - Auto-expand `Full-Spectrum & Advanced WB` on `Raw Sensor` (keeping it collapsed for ordinary visible-light `Camera` shots and excluding normal visible-light pipette clicks from the `•` active dot).
   - Unify WB resets into `Reset WB`, align the 3 `Red/Green/Blue Gain` sliders to `WB_MUL_MIN..=WB_MUL_MAX` (`0.01..=64.0`) with a 1-line `Effective: R · G · B` readout, and add the `W` pipette shortcut, IR-specific viewport hint, and clipped/near-black sample warnings.
2. **Off-thread `Auto` WB & Extreme IR Cast Auto-Switch (`pipeline/color.rs`, `core/worker.rs`, `ui/app.rs`):**
   - Add `WorkerRequest::AutoWhiteBalance` running a strided 20%-trimmed midtone camera-linear neutralizer on `post_step1`.
   - When either WB Pipette or `Auto` WB samples an extreme IR/UV cast (`max / min > 4.0`) while `Color Profile` is `Camera` (and the body has a real camera matrix), automatically switch to `Raw Sensor` + `Wide` and offer a one-click **`[Undo]`** button in the footer.
   - Keep `normalize_white_balance_multipliers` highlight-safe and leave `exposure_ev` untouched.
3. **Decoupled Step 2 IR / Filter Presets (`core/ir_profiles.rs`, `core/preset_worker.rs`):**
   - Keep Step 3/5 creative presets strictly Color Grading + Effects (`$XDG_CONFIG_HOME/lowlab/presets/`).
   - Add decoupled Step 2 IR / Filter Presets (`$XDG_CONFIG_HOME/lowlab/ir_profiles/` via the existing `PresetWorker` thread): camera-agnostic built-ins (`Visible (Standard)`, `IR False Color (R↔B)`, `IR Direct / Chrome` using `Auto WB`) plus user-saved TOML filter presets (`Name` + optional `"Use Auto WB instead of fixed channel gains"`).
   - Apply one-shot into Step 2 `NormalizationState` + Step 3 `ChannelMixerState` with zero `.lowlab` sidecar schema version bump.
4. **Per-Camera Defaults (`settings.sqlite3` v9) & Split Step 2 `Paste Adjustments` (`core/settings.rs`, `core/sidecar.rs`, `core/export.rs`, `ui/settings.rs`, `ui/library_dialogs.rs`):**
   - Add `camera_defaults (make, model, color_profile, wb_range)` in `settings.sqlite3` v9, settable from Step 2 `[⋯]` and manageable in `Settings`.
   - Dynamically inherit camera defaults for unedited/culled-only RAWs in both **Develop and Export** without writing sidecars from viewing; materialize `(color_profile, wb_range)` into `.lowlab` on edit; persist explicit `Camera` (hot-mirror) overrides via optional `color_profile_explicit: bool` (omitted from TOML when `false`); reset to camera default on Develop Reset.
   - Split Step 2 in `AdjustmentPasteMask` / Library `Paste Adjustments` into `White Balance & Color Profile` and `Exposure, Tone & Presence` (both checked by default).

### Rationale

Separating optical/sensor calibration (Step 2 IR / Filter Presets + per-camera defaults) from creative looks (Step 3/5 Presets) lets full-spectrum photographers combine any filter setup with any creative grade, eliminates repetitive per-photo setup on converted bodies, and keeps `.lowlab` sidecar schema v1 backward-compatible.

---

## Phase 7.1: Auto Exposure & Tone — Pre-Exposure Working-Linear Analysis Tuning All 6 Tonal Sliders

**Date:** 2026-12-23
**Status:** Accepted (user-confirmed, implemented)

### Context

Step 2 (`Exposure & WB`) needed an off-UI-thread **Auto Exposure & Tone** action alongside `Auto` WB that gives photographers an immediate, editable starting point across standard RAWs, full-spectrum/IR images, unbounded HDR Linear DNGs, and Step 1d inverted film negatives.

### Decision

1. **Slider scope:** `Auto` on Step 2's `Exposure & Tone` header tunes all 6 tonal controls (`exposure_ev`, `contrast`, `highlights`, `shadows`, `whites`, `blacks`) as normal editable sliders (no separate `Reset Tone` button — reversible via double-click or `Reset step`).
2. **Pre-exposure working-linear sampling (`pipeline/tone.rs`, `core/worker.rs`):** Sample ~32,768 strided pixels from worker-owned `post_step1` (`RenderMode::Final`) and apply the photo's active Step 2a White Balance (+ highlight reconstruction when `!negative_inverted`) and Color Profile matrix (bypassing `camera_wb` / `rgb_cam` when Step 1d Film Negative inversion is active). Measuring before Exposure/Tone guarantees idempotence across repeated clicks, excludes cropped borders, and behaves identically on full-spectrum/IR and negative scans with `< 1 ms` latency and zero full-image allocations.
3. **Closed-form calibration against LowLab's exact tone formulas:** Anchor `exposure_ev` (`[-2.5, +2.5]` EV, `0.05` step) using a damped geometric-mean / median midtone key with a highlight headroom cap; invert LowLab's exact `Highlights`, `Shadows`, `Whites`, and `Blacks` equations sequentially on the exposed percentiles so sliders never double-boost; derive `Contrast` (`[-20, +35]`) from the post-endpoint perceptual sRGB mid-spread (`p85 - p15`). Guard all-black and uniform frames cleanly.

### Rationale

Keeping Auto Tone strictly off the UI thread, idempotent, and calibrated to LowLab's own linear tone equations delivers natural results across diverse scenes without adding dependencies or mutating sidecar schema version.

---

## Phase 7.2: Multiple Edits (`VirtualEdit`) UI — Single-Tile Library, Pinned Develop Bar & Per-Photo Export Cherry-Picking

**Date:** 2026-12-23
**Status:** Accepted (user-approved design & plan, implemented)

### Context

LowLab's `.lowlab` sidecar v1 already stored multiple UUID-keyed `VirtualEdit`s per RAW file alongside global `SidecarMetadata`, but only the single active edit was exposed in the UI. Surfacing multiple Virtual Edits required coherent decisions across Library representation, metadata scope, `"Edited"` semantics, indexing, Develop UX, and Export naming/selection.

### Decision

1. **Single-tile Library & file-level metadata (`schema_version = 1` unchanged):**
   - Each RAW file remains one tile in Library, `Working Set`, `Collection`s, and `Image Group`s (`PathBuf`-keyed). Ratings, Cull Flags, GPS overrides, and Image Group membership remain file-level in `SidecarMetadata`.
   - Photos with `>1` Virtual Edit show a compact clickable bottom-left edit-count pill (`N ▾`) alongside the Edited icon opening a quick-switch popover, backed by full CRUD in the Library single-selection right-sidebar `Virtual Edits` section (RAW-only), right-click context menu submenus, and batch `"New Virtual Edit…"` / `"Duplicate Active Edit…"` (with a 1-field shared-name modal that auto-suffixes per-photo collisions).
2. **`Edited` semantics & Library Index v2 (`core/sidecar.rs`, `core/library_index.rs`, `core/library_query.rs`):**
   - `ImageSidecar::has_edits()` returns `true` if **any** Virtual Edit has non-neutral adjustments (while `has_active_edits()` tracks active-edit neutrality for camera-default inheritance and delete confirmation).
   - Bumped disposable `$XDG_CACHE_HOME/lowlab/index.sqlite3` to `schema_version = 2` (auto-rebuilt cleanly per ADR-0004), adding `edit_count`, `active_edit_name`, and a cascading `image_edits` table populated for multi-edit photos so Library badges, popovers, Export checklists, and the new `EditedFilter::MultipleEdits` option (also usable in Smart Collections) run with zero UI-thread disk I/O.
3. **Develop UX (`ui/virtual_edits.rs`, `ui/app.rs`):**
   - Pinned a compact Virtual Edit bar directly below the Histogram in Develop's right sidebar (RAW-only) with 1-click `New Blank` / `Duplicate` (unique case-insensitive naming, fresh mask UUIDs, per-camera default inheritance on blank edits, and auto-focused inline rename), confirmation only when deleting non-neutral edits (last edit protected), and `◀ / ▶` cycle buttons + `Alt+[` / `Alt+]` shortcuts re-rendering via cached `RenderAdjustments` while keeping Develop Step and viewport zoom/pan.
4. **Export cherry-picking & filename convention (`core/export.rs`, `ui/export.rs`):**
   - Multi-edit tiles in Export's preview grid show a clickable `"N/M edits ▾"` pill popover with `All / Edited / Active` quick buttons and per-edit checkboxes. Under `"Edited in Working Set"`, all non-neutral Virtual Edits are pre-checked; under all other scopes and manual clicks, the active Virtual Edit is pre-checked.
   - Single-edit photos export as `<stem>.jpg`; multi-edit photos (`>1` Virtual Edit) always suffix `<stem>_<sanitized_edit_name>.jpg` on every edit including `"Default"`. When exporting multiple edits of the same RAW in one batch, `export.rs` decodes `load_full_raw` once per source file and passes full `in_memory_sidecars` so pending debounced edits export accurately.

### Rationale

Keeping Library single-tile avoids identical-looking embedded RAW duplicate tiles and preserves `Working Set` simplicity, while per-photo Export cherry-picking, single-decode-per-RAW rendering, and unambiguous multi-edit filename suffixing deliver a fast, friction-free multi-look workflow.

---

## Phase 7.3: Additional Export Formats — 8/16-bit TIFF, 8/16-bit PNG, and Lossy/Lossless WebP

**Date:** 2026-12-23
**Status:** Accepted (user-approved plan, implemented & verified)

### Context

LowLab's Export stage only supported 8-bit sRGB JPEG. Photographers needed lossless archival output (16-bit TIFF and PNG) and compact modern web delivery (lossy & lossless WebP) without breaking LowLab's glibc-only static Linux binary, non-destructive `f32` precision, or EXIF/GPS/DPI metadata guarantees.

### Decision

1. **Supported formats (all sRGB, contextual UI):**
   - **JPEG (`.jpg`)**: 8-bit sRGB, quality `1..=100`, APP1 EXIF + JFIF DPI.
   - **TIFF (`.tif`)**: 16-bit (default) or 8-bit sRGB; `Deflate` (default, with `Predictor::Horizontal`), `LZW` (with `Predictor::Horizontal`), or `None` (Uncompressed); native IFD0 tags (`Orientation = 1`, DPI, `Make`, `Model`, `Software = "LowLab"`, etc.) + EXIF 2.3 `Type::LONG` pointers to `ExifIFD` (34665) and `GPSIFD` (34853).
   - **PNG (`.png`)**: 8-bit (default) or 16-bit sRGB; lossless balanced Deflate with streaming row-by-row 16-bit big-endian conversion (zero full-frame copy), `sRGB` chunk, `pHYs` DPI chunk (`Unit::Meter`), and `eXIf` chunk.
   - **WebP (`.webp`)**: 8-bit sRGB; Lossy (`VP8`, quality `1..=100`, default `85`) or Lossless (`VP8L`), with pure-Rust RFC 9649 `VP8X` + `EXIF` RIFF chunk muxing when metadata is kept.
2. **Dependency strategy (`Cargo.toml`):**
   - Promoted `png = "0.18"` and `tiff = "0.11"` (already direct dependencies of `image 0.25.10` in `Cargo.lock`, adding zero new transitive crates) for direct access to PNG `pHYs`/`sRGB`/streaming and TIFF compression/predictor/sub-IFD APIs.
   - Added `webp = { version = "0.3", default-features = false }` (MIT/Apache-2.0 wrapper over Google's BSD-3-Clause `libwebp` compiled statically via `cc`) because pure-Rust `image-webp` only supports lossless encoding. Verified `ldd target/release/lowlab` remains strictly glibc-only (`libc`/`libm`/`ld`/`vdso`). Add `libwebp` to Phase 8.1 attribution notices.
3. **16-bit pipeline & display preservation (`pipeline/preview.rs`, `core/loader.rs`, `core/export.rs`):**
   - Added `ExportPixels::{Rgb8, Rgb16}`, parallel exact IEC 61966-2-1 `encode_srgb_u16`, `render_full_export`, and `load_display_image_for_export` (preserving 16-bit non-RAW PNG/TIFF sources through Lanczos3 resizing when exporting to 16-bit outputs).
4. **Export presets & Settings v10 (`core/export_presets.rs`, `core/settings.rs`):**
   - Kept `ExportPresetValues` at `schema_version = 1` using `#[serde(default)]` for 100% backward compatibility with legacy JPEG-only and single-format user preset `.toml` files, and added a built-in **`Archive`** preset (16-bit TIFF, Deflate, Full resolution, 300 DPI, keep EXIF/GPS).
   - Migrated `settings.sqlite3` from `v9` → `v10` adding 6 persisted export preference columns (`export_format`, `export_tiff_bit_depth`, `export_tiff_compression`, `export_png_bit_depth`, `export_webp_lossless`, `export_webp_quality`).
5. **Simultaneous multi-format export (`ExportFormats`, single-pass rendering):**
   - Replaced single-format selection with non-empty canonical `ExportFormats` (`JPEG`, `TIFF`, `PNG`, `WebP` toggleable simultaneously into the same destination folder, differentiated by file extension; last active format protected against unchecking).
   - Each RAW file decodes once and each Virtual Edit runs `pipeline::render_full_export_linear` once; EXIF is collected once per edit/image; 16-bit formats encode first before dropping the `f32` linear buffer and quantizing `Rgb16 → Rgb8` (`quantize_srgb_u16_to_u8`) so peak RAM never exceeds a single-format 16-bit export.
   - Export presets serialize `formats = [...]` (reading `formats`, legacy `format`, or neither → `[Jpeg]`), and `settings.sqlite3` v10 stores canonical comma-separated format names in `export_format` with zero schema bump.

---

## Phase 7.4: Library Index Phase C — Flat Sidecar Tags, Timeline Source, Read-Only `[Grid | Map]` View & Partial SHA-256 Fingerprinting

**Date:** 2026-12-23
**Status:** Accepted (user-confirmed design & plan, implemented & verified)

### Context

With Phases A & B of the disposable Library Index ([ADR-0004](adr/0004-disposable-library-index-and-smart-collections.md)) in place, Phase 7.4 needed to deliver the three selective power views from [catalogue-function.md](research/catalogue-function.md) without adding external crates, violating Sidecar Supremacy, bloating the UI, or risking accidental sidecar edits while exploring a large library.

### Decision

1. **Flat, sidecar-canonical Keywords / Tags (`core/sidecar.rs`, `core/library_index.rs` v4, `ui/tag_editor.rs`):**
   - Persist flat, file-level tags in `SidecarMetadata.tags: Vec<String>` (`schema_version = 1`, omitted when empty, whitespace-normalized, Unicode case-insensitively deduplicated preserving first display casing, capped at 64 chars / 64 tags per photo).
   - Mirror into `index.sqlite3` v4 `image_tags (path, tag_lower, tag)` with synchronous `SidecarWorker` write-through (`AddTag` / `RemoveTag`).
   - Edit in Library's right sidebar (single- and multi-selection inspectors with shared vs partial `(k/n)` chips, inline `Add tag…` input, frequency-sorted global autocomplete, and `Tags…` context-menu focus shortcut); no extra left-sidebar Tags tree and no grid-tile badge.
   - Filter via a multi-tag toolbar popover (`All` / `Any` + `Untagged`, persisted in `LibraryFilter` / `SmartCollectionQuery`) plus unified `Filename or tag…` search. Keep tags strictly LowLab-internal (no XMP/IPTC export authoring).
2. **Timeline (`Year → Month` + `Undated`) as a `Library Source` (`ui/sidebar.rs`, `core/library_query.rs`, `core/library_index.rs`):**
   - Add a collapsible `Timeline` section in the left sidebar grouping all indexed photos by local capture date (`sort_timestamp + COALESCE(capture_tz_offset_secs, 0)`) newest-first plus `Undated`, emitting `LibrarySource::Timeline(TimelineScope)` so all filters, Readiness Strip counts, and stage handoffs work seamlessly.
3. **Read-only `[ Grid | Map ]` Library View (`ui/gps_map.rs`, `ui/filmstrip.rs`, `ui/library.rs`):**
   - Place Global Photo Map as a `[ Grid | Map ]` toggle in Library (covering `All Photos`, `Timeline`, `Folders`, `Collections`, `Smart Collections`, and active filters) rather than a separate stage or editable map.
   - Keep Library Map strictly read-only (pin dragging & GPX authoring remain in the `GPS` stage); upgrade `gps_map.rs` clustering to O(N) 2D screen-grid bucketing; clicking a pin/cluster selects into the right sidebar and a compact bottom thumbnail strip (double-click photo → `Develop`, double-click cluster → zoom in); offer `"Show visible in Grid"` applying a transient `"Map area ×"` filter chip; tear down `GpsMapState` / `MapTileWorker` / tile GPU textures immediately on switching to `Grid` or leaving `Library`.
4. **Pure-Rust SHA-256 Partial Content Fingerprinting (`core/fingerprint.rs`, `core/settings.rs` v11, `core/import.rs`, `ui/import.rs`):**
   - Compute a pure-Rust FIPS 180-4 SHA-256 digest over `file_size` + 64 KiB head/middle/tail windows (<=192 KiB read per file; full file if <=192 KiB) with zero new crates.
   - Index `(file_size, content_hash)` in disposable `index.sqlite3` v4 and mirror nullable `(file_size, content_hash)` onto `collection_items` in `settings.sqlite3` v11 (lazily backfilled from the index, alongside `app_preferences.import_skip_duplicates = true`) so Collection auto-healing survives cache deletion.
   - **Import duplicate detection:** `ImportWorkspace`'s `ThumbWorker` computes fingerprints off-thread for `"In Library"` badges + existing-path tooltips, and clicking `[ Import ]` with `"Skip already imported"` enabled fetches a snapshot of indexed fingerprints from `IndexWorker` so the background import thread deterministically skips both cross-folder Library duplicates and intra-batch duplicates (with full user override).
   - **Collection auto-healing:** Automatically relocates missing static Collection paths on unique online fingerprint match (filename tie-break on multiple copies, never touching offline roots or genuinely ambiguous copies) with a brief footer notice; no separate Library duplicate-finder UI in 7.4.

### Rationale

Keeps the binary self-contained and glibc-only with zero new dependencies, preserves ADR-0004's disposable-cache & Sidecar Supremacy invariants, reuses existing map/filmstrip/worker infrastructure cleanly, and avoids DAM bloat before v1.0.

---

## Phase 7.5: Settings Dialog Polish & `settings.sqlite3` Schema v12

**Date:** 2026-12-24
**Status:** Accepted (user-confirmed design & plan, implemented & automated tests verified)

### Context

`src/ui/settings.rs` was a full-viewport single-scroll window exposing only Lensfun directory text input, read-only index stats + unconfirmed Rebuild, and read-only Camera Defaults removal. Several user-facing behaviors (Develop landing step, Develop preview resolution cap, Library thumbnail cache cap, Map tile provider / offline mode / TTL, Lensfun reload & search-path visibility, and XDG user-data directory access) were either hardcoded or unpersisted.

### Decision

1. **Centered 5-tab `egui::Modal` (`ui/settings.rs`):** Replace the 90%×90% `egui::Window` with a centered `egui::Modal` (`~800×560`, clamped to viewport) featuring a fixed left category rail (`General`, `Library & Cache`, `Maps`, `Lens & Camera`, `Storage`), right scrollable card layout, live-apply persistence, and inline two-step confirmations for destructive/heavy actions (`Reset Preferences`, `Rebuild Index`).
2. **`settings.sqlite3` v11 → v12 (`core/settings.rs`):** Add 7 backward-compatible columns to `app_preferences` (`develop_landing_step`, `last_develop_step`, `preview_max_long_edge`, `thumb_cache_max_mib`, `map_tile_provider`, `map_offline_mode`, `map_tile_ttl_days`) using `PersistedDevelopStep` in `core` to keep `core` decoupled from `ui`. Keep `.lowlab` sidecar v1 and `index.sqlite3` v4 unchanged.
3. **Live-applied workflow, cache & map controls:**
   - Changing `preview_max_long_edge` (`1600 / 2048 / 3072 px`) updates `WorkerHandle` and immediately re-decodes an open Develop RAW while keeping `pipeline::PREVIEW_MAX_LONG_EDGE` (`2048`) as the fixed resolution-independent reference in `effects.rs`.
   - `LibraryIndex` exposes base vs edited thumbnail breakdown, `set_thumb_cap_and_evict` (`256 MiB – 2 GiB`), and `clear_thumbnails` (preserving EXIF/sidecar/tag/edit rows).
   - `MapTileWorker` accepts a shared `MapTilePolicy` (`offline_only`, `ttl_days` ∈ `{7, 14, 30, 90}`), serves cached tiles past TTL without HTTP in offline mode (`TileResponse::OfflineMiss` suppresses error banners), and provides off-UI-thread `scan_tile_cache` / `clear_tile_cache`.
   - `Lens & Camera` adds a pure-egui in-app folder picker (zero native-dialog runtime deps), `Reload Profiles`, cached `default_search_dirs()` status, and inline-editable `ColorProfile`/`WbRange` Camera Default rows.
   - `Storage` surfaces all 6 XDG config/cache locations with `Copy Path`, `Open` (creating missing preset/config directories on demand), and `Reload User Presets` (`PresetWorker::reload()`).
   - `Reset Preferences` resets workflow/preview/cache/map/import/library/export prefs while preserving `library_roots`, `lensfun_dir`, Collections, Smart Collections, Import History, Camera Defaults, and user preset files.

### Rationale

Completes LowLab's pre-v1.0 configuration and cache-management surface without adding external dependencies, blocking the UI thread, or duplicating Export/Develop controls that already live inline.







