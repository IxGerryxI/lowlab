# LowLab

**Status:** In active development (synced 2026-12-21) — Core 5-stage workflow, 5-step Develop pipeline, HDR/Focus Stacking, Scanned Negative Inversion, and Rebuildable Library Index implemented; Phase 7 (Pre-v1.0 features) & Phase 8 (v1.0 packaging/compliance) next. See [ROADMAP.md](ROADMAP.md).

## Destination

A simple, fast RAW image editor for Linux with a preset-first, non-destructive editing workflow that requires minimal user effort.

Success looks like: a user opens a camera RAW file, applies a preset and a few adjustments, and exports the result — quickly, without learning a complex tool.

## Problem

Existing RAW editors (Lightroom, Capture One, Darktable) carry professional-grade workflow complexity that many users do not need. LowLab is deliberately a lightweight alternative: speed and simplicity over feature completeness.

## Target Users

Photographers and hobbyists who want fast RAW development without heavyweight workflow complexity — explicitly including users of **full-spectrum converted cameras** (user-stated goal: give them a great experience).

## Full-Spectrum Design Consideration

Full-spectrum cameras decode like normal RAWs; the issue is color. Standard camera color matrices assume the original IR-cut filter and are wrong for converted cameras. Therefore:

- White balance must be built on channel-level multipliers, not locked to preset WB values.
- Camera→working-space color matrices must be configurable/swappable, never hardcoded assumptions.
- Future candidates (post-MVP): custom WB picker (sample neutral from image), custom camera profiles. These are tracked as design constraints, not MVP features.

## Core Goals

- Fast workflow
- Preset-first editing
- Minimal user effort
- Non-destructive editing
- High image quality
- Small, maintainable codebase

## Constraints (from AGENTS.md & DECISIONS.md)

- Language: Rust
- GUI: egui (`eframe` + `egui_extras` for SVG icons)
- RAW decoding: LibRaw 0.21.3 via vendored `rsraw`/`rsraw-sys`, compiled from source and linked statically — verified by the Phase 0 spike (2026-08-26): final binary needs only glibc; end users install nothing. Build machines need a C++ compiler (checked-in bindings default via `.cargo/config.toml`; `libclang-dev` optional, no cmake).
- Display-only image viewing: JPEG, PNG, WebP, BMP, GIF, TIFF via `image` crate (EXIF orientation applied; no `f32` processing pipeline).
- Linux-first; self-contained distribution (standalone binary or AppImage)
- Fully non-destructive pipeline; `f32` linear RGB working format
- Background worker threads; egui update loop never blocks
- Sidecar persistence (`image.<ext>.lowlab`), TOML + serde, mandatory `schema_version`, multiple edits per sidecar
- Two-database persistence split ([ADR-0004](adr/0004-disposable-library-index-and-smart-collections.md)): canonical app preferences, library roots, recent import history, static Collections, and Smart Collection queries live in `$XDG_CONFIG_HOME/lowlab/settings.sqlite3`; a strictly disposable, rebuildable local SQLite Library Index (`$XDG_CACHE_HOME/lowlab/index.sqlite3`) caches derived EXIF/sidecar summaries and LRU thumbnails with Sidecar Supremacy (zero mandatory import; deleting the cache loses zero user work).

## Current Scope

Confirmed and updated (2026-12-02). See [MVP.md](MVP.md): multi-root folder browsing with live watching, Library thumbnail grid (sort/filter by date, camera, lens, rating), non-RAW display viewing, optional Import modal (from mounted drives with paired sidecars), Culling modal (Red/Yellow/Green flags + OS trash), right-sidebar file/EXIF/GPS inspector & ratings, 9 adjustments (exposure, white balance, contrast, saturation, vibrance, highlights, shadows, whites, blacks), preset-first editing with neutral sliders, sidecar auto-save (multi-edit schema-ready), JPEG export (full-res sRGB), masking backend-readiness without UI.

## Out of Scope (established)

- Being a Lightroom / Capture One / Darktable replacement
- Photoshop-style layer stacks, blend-mode graphs, compositing systems (LowLab is mask-centric, not layer-centric)
- Mandatory-import, database-canonical DAM catalogs (like Lightroom Classic / digiKam) and general IPTC/XMP DAM metadata suites — per-image state remains canonical in `.lowlab` sidecars, with SQLite limited to user config (`settings.sqlite3`) and a strictly disposable local index cache (`index.sqlite3`)
- Windows/macOS (Linux-first; deferred)

## Success Criteria

See [MVP.md](MVP.md) § Success Criteria.

## Documents

- [CONTEXT.md](CONTEXT.md)
- [adr/](adr/)
- [MVP.md](MVP.md)
- [ROADMAP.md](ROADMAP.md)
- [DECISIONS.md](DECISIONS.md)
- [CHANGELOG.md](CHANGELOG.md)
- [TASKS.md](TASKS.md)
- Coding agent guidelines: [../code/AGENTS.md](../code/AGENTS.md)
