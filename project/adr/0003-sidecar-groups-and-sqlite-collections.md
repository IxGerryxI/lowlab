---
status: accepted
date: 2026-12-14
---

# Sidecar-Backed Manual Groups and SQLite Collections

Expanding LowLab's Library with `Image Group`s and cross-folder `Collection`s required persisting two distinct relationships without introducing an image catalog database. We decided to store manual `Image Group` membership in per-image `.lowlab` sidecars (`metadata.group_id` + `metadata.group_cover`, `schema_version = 1`, no auto-grouping) and to store flat static `Collection` path lists in `settings.sqlite3` (`schema_version = 7`), deliberately broadening SQLite's boundary beyond global preferences and 24-hour import history while keeping it strictly non-catalog (no EXIF, thumbnails, ratings, flags, or edits in SQLite).

## Considered Options

- **One TOML file per Collection in `$XDG_CONFIG_HOME/lowlab/collections/`:** Keeps `settings.sqlite3` untouched, but requires manual atomic-write management and UTF-8 path escaping/encoding for arbitrary Unix paths.
- **Collection tags inside per-image `.lowlab` sidecars:** Survives external file moves automatically, but opening a Collection without an index DB would require recursively scanning every library root on disk.
- **Per-folder `.lowlab-groups.toml` dotfiles:** Avoids creating `.lowlab` sidecars for unedited grouped photos, but breaks on cross-folder moves and adds a second on-disk format inside photo folders.
- **Live heuristic auto-grouping (bursts/brackets) + separate RAW+JPEG Pair concept:** Convenient on ingest, but introduces false-positive burst exclusions/tombstones and two overlapping grouping concepts.

## Consequences

- `.lowlab` sidecars remain the sole store of per-image metadata and edits (`group_id` and `group_cover` are optional, omitted when ungrouped, preserving `schema_version = 1` compatibility and automatic transfer via `import.rs` / `trash.rs`).
- `settings.sqlite3` (`user_version = 7`) stores `collections` and `collection_items` with raw Unix path `BLOB`s (matching `library_roots` and `import_history`), automatically removing paths trashed inside LowLab and surfacing externally missing files via a non-destructive `"N files unavailable"` banner with a manual `Remove missing` action.
- `Image Group`s are strictly user-created and act as a Library browsing lens only; `Working Set` remains flat and consistent across all workflow stages (`ADR-0001`).
