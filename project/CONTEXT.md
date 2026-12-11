# LowLab

A fast, non-destructive RAW image processing application organized around a filesystem-backed Library and a five-stage photographic workflow.

## Language

### Workflow & Navigation

**Library**:
The home workbench where the user selects a Library Source, filters images into a Working Set, and inspects shoot readiness before entering a workflow stage.
_Avoid_: Catalog, gallery, browser tab

**Library Source**:
The unfiltered backing scope selected in Library — either a single folder (optionally including subfolders) or the active Recent Import Session.
_Avoid_: Root, working set, active folder

**Working Set**:
The ordered list of images produced by applying Library's active sort and filters to the current Library Source, carried across workflow stages.
_Avoid_: Shoot, active list, selection (reserve selection for individually highlighted images)

**Readiness Strip**:
The single-line summary in Library showing source-level culling, GPS, and edit counts alongside a contextual next-stage action.
_Avoid_: Progress bar, status bar, wizard header

**Stage**:
One of the five top-level workflow workspaces arranged in natural order: Import, Cull, GPS, Develop, and Export.
_Avoid_: Mode, main tab, workflow step

**Develop Step**:
One of the five ordered image-processing panels inside the Develop stage: Technical, Exposure & WB, Color Grading, Masks, and Effects.
_Avoid_: Stage, tab, pipeline pass

**Recent Import Session**:
The rolling set of images imported within the last 24 hours without an 11-hour gap between consecutive import batches.
_Avoid_: Import history, recent folder

### Culling & Edits

**Cull Flag**:
A per-image triage mark stored in the sidecar: Green, Yellow, Red, or Unflagged.
_Avoid_: Color label, tag, pick flag

**Sidecar**:
The single `.lowlab` file paired one-to-one with a source image file that stores its non-destructive edits, ratings, and cull flag.
_Avoid_: Metadata file, preset, catalog entry

**Virtual Edit**:
One named, independent set of development adjustments stored inside an image's sidecar.
_Avoid_: Layer, snapshot, version
