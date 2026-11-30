# LowLab

**Status:** MVP confirmed (2026-08-26) — implementation not yet started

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

## Constraints (from AGENTS.md)

- Language: Rust
- GUI: egui
- RAW decoding: LibRaw 0.21.3 via the `rsraw` Rust bindings, compiled from source and linked statically — verified by the Phase 0 spike (2026-08-26): final binary needs only glibc; end users install nothing. Build machines need a C++ compiler + libclang-dev (no cmake).
- Linux-first; self-contained distribution (standalone binary or AppImage)
- Fully non-destructive pipeline; f32 linear RGB working format
- Background worker threads; egui update loop never blocks
- Sidecar persistence (`image.NEF.lowlab`), TOML + serde, multiple edits per sidecar

## Current Scope

Confirmed. See [MVP.md](MVP.md): folder browsing, 9 adjustments (exposure, white balance, contrast, saturation, vibrance, highlights, shadows, whites, blacks), preset-first editing with neutral sliders, sidecar auto-save (multi-edit schema-ready), JPEG export (full-res sRGB), masking backend-readiness without UI.

## Out of Scope (established)

- Being a Lightroom / Capture One / Darktable replacement
- Photoshop-style layer stacks, blend-mode graphs, compositing systems (LowLab is mask-centric, not layer-centric)
- Catalog/library database, ratings, metadata management
- Masking UI and multiple-edits UI in the MVP (backend/schema prepared)
- Crop/rotate — pending user confirmation (flagged in MVP.md open questions)
- Windows/macOS (Linux-first)

## Success Criteria

See [MVP.md](MVP.md) § Success Criteria.

## Documents

- [MVP.md](MVP.md)
- [ROADMAP.md](ROADMAP.md)
- [DECISIONS.md](DECISIONS.md)
- [CHANGELOG.md](CHANGELOG.md)
- [TASKS.md](TASKS.md)
- Coding agent guidelines: [../code/AGENTS.md](../code/AGENTS.md)
