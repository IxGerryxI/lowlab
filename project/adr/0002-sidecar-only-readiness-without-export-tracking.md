---
status: accepted
date: 2026-12-11
---

# Sidecar-Only Shoot Readiness Without Export Tracking

To provide ambient soft-rail guidance without introducing a catalog database or polluting image sidecars, LowLab computes shoot readiness (`Cull` unflagged/flagged, `GPS` presence once built, and `Develop` edited counts) purely from EXIF and existing `.lowlab` sidecar data during `ThumbWorker` scans, rendered solely in a 1-line `Readiness Strip` in `Library` (keeping the header rail clean except for live background job progress). We explicitly exclude export history from `.lowlab` sidecars and SQLite.

## Considered Options

- **Persist `last_exported_at` / edit fingerprint in `.lowlab` sidecars:** Enables "modified since last export" cues across sessions, but mixes transient delivery history into non-destructive image-state sidecars.
- **Cache folder readiness in SQLite:** Faster cold folder summaries, but violates LowLab's filesystem + sidecar-first architecture (SQLite holds global preferences and short-term import history only).
- **Show micro-counts on header stage tabs as well:** Constant visibility from any stage, but adds visual noise to the primary navigation rail.

## Consequences

- `.lowlab` sidecars remain strictly pure non-destructive image parameters, ratings, and cull flags (`schema_version = 1` unchanged).
- The `Readiness Strip` counts against the whole active `Library Source` (displaying `Showing X of Y` when filtered) so clicking a readiness segment switches filters reliably without vanishing counts.
- Suggested next actions in the strip adapt from earliest incomplete state (`Cull N unflagged →`, then `GPS` once built, then `Develop →`, then `Export N edited →`), applying `Flag: Unflagged` transparently when entering `Cull` from the unflagged cue.
