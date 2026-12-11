---
status: accepted
date: 2026-12-11
---

# Embedded Workflow Stages and Shared Working Set

LowLab's macro photographic workflow (`Import › Cull › GPS › Develop › Export`) previously split across disconnected 90% modals (`Import`, `Cull`, `Export`), a sidebar action strip, a Library toolbar icon, and a two-tab header (`Library` / `Develop`). We decided to promote all five stages to first-class embedded shell workspaces arranged in an un-numbered directional header rail (`[ Library ] │ Import › Cull › GPS › Develop › Export`), with `Library` anchored separately as the workbench that builds the single shared `Working Set` carried across stages, and with `GPS` displayed immediately as a muted/disabled placeholder until GPX tagging lands.

## Considered Options

- **Keep Import / Cull / Export as modals over the shell:** Lower short-term refactor cost, but duplicates folder/grid chrome, breaks forward momentum at stage completion, and hides workflow shape.
- **Mirror Develop's 5-chevron numbered bar in the header:** Visual clash between stacked chevron bars and implies rigid linear gating rather than soft rails.
- **Hide `GPS` until built:** Cleaner interim header, but hides the intended five-stage mental model until GPX tagging ships.
- **Auto-filter to `Green` keepers after Culling:** Convenient for flag-only users, but conflicts with LowLab's Cull workflow where users trash `Red` photos directly and continue with the surviving set.

## Consequences

- `Import`, `Cull`, and `Export` drop their transient preview workers and textures immediately on stage exit to preserve memory discipline (`AGENTS.md`).
- Left Folder Sidebar auto-collapses in `Cull` and `Develop` (with a 1-click toggle) to maximize viewport space, and swaps to stage-specific scope panels in `Import` (Mounted Drives) and `Export` (Quick Scope + optional `+ Add from other folders`).
- `Cull` snapshots its file list for the active pass so flagging under `Flag: Unflagged` does not remove images mid-review, and exits without auto-filtering flags or nagging about untrashed `Red` images.
- Contextual bottom-right forward handoffs connect stages (`Import` → `Cull` on `Recently Imported`; `Cull Summary` → `Develop`, shifting to `GPS` once implemented; `Develop` Step 5 → `Next photo` resetting to Step 1).
