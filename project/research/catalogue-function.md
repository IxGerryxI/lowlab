# Research: Should LowLab Include a Catalogue Function?

**Date:** 2026-12-21  
**Question:** *Would it be beneficial to include a catalogue function in `lowlab`? What would be the benefits?*  
**Scope:** Grounded in `lowlab`'s repository docs, ADRs, and Rust source code, alongside first-party documentation of comparable RAW workflow applications (Adobe Lightroom Classic, Capture One, darktable, DxO PhotoLab, RawTherapee, and digiKam).

---

## 1. Executive Verdict

**Yes — *provided* it is built as a rebuildable, sidecar-canonical hybrid index ("catalogue-lite"), and *not* as a mandatory-import, database-canonical catalog (like Adobe Lightroom Classic or digiKam).**

"Catalogue" is not a binary feature; photo applications sit along a three-tier architectural spectrum:

1. **Database-canonical mandatory-import catalog** (Lightroom Classic, Capture One Catalogs, digiKam): A central database is the source of truth for edits, metadata, and file locations; images must be imported before use. Maximizes archive-scale DAM features, but introduces import friction, path fragility, backup obligations, and perceived lock-in.
2. **Hybrid index with sidecars as source of truth** (DxO PhotoLab with `.dop`/`.xmp` enabled; darktable's XMP-synced model; or a strictly disposable cache/index DB where sidecars always win): Users browse filesystem folders directly with zero mandatory import, while a local SQLite index caches EXIF, sidecar summaries, and thumbnail references for instant revisiting and cross-folder search.
3. **Pure folder + sidecar browser** (RawTherapee, Capture One Sessions, current `lowlab`): Zero import friction and trivially portable folders, but scales poorly past a few thousand RAWs and cannot search, filter, or summarize readiness across folders without full disk rescans.

**Why this matters specifically for `lowlab` right now:**

- **Building a mandatory-import catalog would contradict `lowlab`'s core identity.** `lowlab` is deliberately a fast, lightweight, Linux-first alternative to Lightroom, Capture One, and darktable, favoring *"simplicity over feature completeness"* (`project/PROJECT.md:11-13`, `code/AGENTS.md:17-34`).
- **Yet `lowlab` has already hit the limits of a pure folder+sidecar model:**
  - `lowlab` already bundles SQLite (`rusqlite = "0.37"`, `features = ["bundled"]`, `code/Cargo.toml:32`) and broadened `settings.sqlite3` (`user_version = 7`) in **ADR-0003** to persist cross-folder `Collection`s explicitly because *"opening a Collection without an index DB would require recursively scanning every library root on disk"* (`project/adr/0003-sidecar-groups-and-sqlite-collections.md:13`).
  - Today `lowlab` has **no persistent thumbnail or metadata cache**: switching folders or restarting clears all scanned metadata (`code/src/ui/library.rs:2775-2793`), and `ThumbWorker` sequentially calls `fs::read(path)` on **entire 10–100 MB RAW files** plus parses every `.lowlab` TOML sidecar on every visit (`code/src/core/thumb_worker.rs:132-134, 417-450`).
- **Net verdict:** Introducing a **disposable, rebuildable SQLite index under `$XDG_CACHE_HOME/lowlab/`** (keeping `.lowlab` sidecars strictly canonical) would deliver the highest-value catalogue benefits — instant cold-open speed, global cross-folder search/filtering, Smart Collections, timeline/gear/map browsing, and resilient collection tracking — while preserving `lowlab`'s zero-import simplicity and portability.

---

## 2. Where `lowlab` Stands Today

Verified directly from project documentation and `code/src/`:

### Philosophy, Domain Language & Stated Boundaries
- **Core goals:** Fast workflow, preset-first editing, minimal user effort, non-destructive editing, high image quality, and a small, maintainable codebase (`project/PROJECT.md:27-35`, `code/AGENTS.md:19-34`).
- **Explicit non-goals / deferred scope:** `PROJECT.md:52-59` and `MVP.md:18, 68` exclude *"Image catalog/library database and general EXIF/IPTC/XMP metadata editing."* `ROADMAP.md:54-57` lists `Catalog/database features` under `## Deferred` (deferred rather than permanently impossible). `CONTEXT.md:9-11` deliberately names the home workbench **Library** (`_Avoid_: Catalog, gallery, browser tab`).
- **Five-stage workflow around a flat `Working Set`:** `Library` selects a `Library Source` (single folder, rolling 24-hour `Recent Import Session`, or static `Collection`), applies filters/sort to produce a flat `Working Set`, and carries it across embedded stages: `Import › Cull › GPS › Develop › Export` (`project/CONTEXT.md:13-35`, `project/adr/0001-embedded-workflow-stages-and-shared-working-set.md`).

### Current Storage & Persistence Split
- **Canonical per-image state (`.lowlab` TOML sidecars):** One sidecar per image (`image.<ext>.lowlab`, `schema_version = 1`, `code/src/core/sidecar.rs:1-14`, `project/DECISIONS.md:119-144`) stores 5-step adjustments, frozen preset snapshots, UUID-keyed `VirtualEdit`s (multi-edit backend ready), `rating_override`, `cull_flag`, `gps_override`, and manual `Image Group` membership (`group_id`, `group_cover`, `project/adr/0003-sidecar-groups-and-sqlite-collections.md:8, 19`).
- **Existing bundled SQLite (`$XDG_CONFIG_HOME/lowlab/settings.sqlite3`, `user_version = 7`):** Managed by a dedicated debounced background thread (`SettingsWorker`, `code/src/core/settings.rs:20-42, 189-238`) storing:
  - `AppPreferences` & `library_roots` (raw Unix path `BLOB`s)
  - `import_history` (24-hour rolling window with 11-hour consecutive batch gap, `code/src/core/import_history.rs:11-16`)
  - `collections` and `collection_items` (flat static cross-folder path lists, `code/src/core/collections.rs:1-16`, `project/adr/0003-sidecar-groups-and-sqlite-collections.md:8, 20`)
- **Explicit non-catalog line (ADR-0002 & ADR-0003):** SQLite currently stores *no* EXIF, thumbnails, ratings, cull flags, edit state, or folder readiness summaries (`project/adr/0002-sidecar-only-readiness-without-export-tracking.md:8, 13`, `project/adr/0003-sidecar-groups-and-sqlite-collections.md:8`).

### Current Browsing, Scanning & Scaling Bottlenecks
- **Single-source scope:** `LibrarySource` (`code/src/ui/library.rs:248-258`) only holds one `Folder(PathBuf)`, `RecentImports(Vec<PathBuf>)`, or static `Collection`. Filters (`FileTypeFilter`, `CullFlagFilter`, `EditedFilter`, `GpsFilter`, camera, lens, minimum rating — `code/src/ui/library.rs:79-205, 385-391`) only run over the currently open source.
- **Zero persistent cache:** `LibraryState::request_listing()` (`code/src/ui/library.rs:2775-2793`) clears `self.metadata`, `self.sidecar_*`, `self.camera_choices`, and `self.lens_choices` on every folder switch. Thumbnail GPU textures (`self.thumbs`) live only in process RAM (`code/src/ui/library.rs:1100-1103`) and vanish on restart.
- **Heavy per-file scan cost:** `ThumbWorker` spawns a single sequential thread (`lowlab-thumbs`, `code/src/core/thumb_worker.rs:132-134, 214-254`). Because `rsraw::RawImage::open(&file_bytes)` takes an in-memory slice, `raw_thumbnail()` calls `fs::read(path)` — reading the **entire 10–100 MB RAW file into RAM** just to extract its embedded JPEG preview and LibRaw metadata, and then parses the `.lowlab` TOML sidecar (`code/src/core/thumb_worker.rs:417-450`).
- **Coarse filesystem watching:** `RootWatcher` (`code/src/core/fs_watch.rs:1-69`) uses `notify-debouncer-mini` (1 s debounce) solely to call `ctx.request_repaint()`. It does not interpret individual path events, and its own module comment notes that Linux `inotify` emits nothing on NFS/SMB and can hit `ENOSPC` on large trees (`code/src/core/fs_watch.rs:8-11`).
- **Incomplete readiness until scan finishes:** `ReadinessCounts` (`code/src/ui/library.rs:209-219`, `ADR-0002`) can only report accurate cull/GPS/edit totals after `ThumbWorker` finishes scanning every file in the active source.

---

## 3. Concrete Benefits of a Catalogue Function

| # | Benefit | Why Pure Folder Browsing Struggles | How It Maps to `lowlab`'s Users & Workflow |
|---|---|---|---|
| **1** | **Instant Cold-Open & Scaling to 10k–100k+ Photos** | Revisiting a 1,000-RAW folder (~50 GB) forces `ThumbWorker` to re-read tens of gigabytes via `fs::read` (`code/src/core/thumb_worker.rs:422`) and re-parse hundreds of TOML sidecars before sorting, filtering, or `Readiness Strip` totals complete. | Cached `(path, mtime, size, sidecar_mtime)` metadata + disk thumbnail cache makes switching folders and restarting `lowlab` feel instantaneous, directly serving the *"Fast workflow"* goal (`PROJECT.md:29`). |
| **2** | **Cross-Folder Global Search & Multi-Facet Filtering** | `Library` filters (`code/src/ui/library.rs:385-391`) are trapped inside one `Library Source`. Finding *"all 4★+ Green-flagged photos shot with a 35mm lens in 2026"* across shoots requires recursively scanning every root on disk. | Indexed SQLite columns (`captured_at`, `camera_model`, `lens_name`, `effective_rating`, `cull_flag`, `has_edits`, `has_gps`, `is_raw`, filename, optional tags) answer queries across all `library_roots` in milliseconds. Especially valuable for `lowlab`'s target full-spectrum photographers filtering by converted body, lens, or IR workflow (`PROJECT.md:17-25`). |
| **3** | **Smart (Dynamic) Collections & Saved Workflow Queries** | Static `Collection`s (`ADR-0003`) require manually adding/removing every photo. They cannot stay up to date as you cull, geotag, or develop shoots. | Saved query predicates (*"All Unflagged RAWs"*, *"Untagged GPS photos"*, *"5★ Edited Portfolio"*, *"Red-flagged photos awaiting trash"*) become live `Library Source`s that feed straight into `lowlab`'s existing flat `Working Set` and `Cull › GPS › Develop › Export` rail (`ADR-0001`). |
| **4** | **Timeline, Gear, and Global Map Views** | Filesystem trees force a single physical hierarchy (usually by date *or* event, never both). `lowlab`'s `GPS` stage (`code/src/ui/gps.rs`) currently only maps photos inside the active `Working Set`. | Indexed capture timestamps unlock Year/Month calendar navigation independent of folder naming; indexed EXIF unlocks Camera/Lens/Focal-Length facets; indexed effective GPS coordinates unlock a **global photo map** across all roots (reusing `code/src/ui/gps_map.rs` and `code/src/core/map_tiles.rs`). |
| **5** | **Offline Browsing (and Optional Proxy Previews) for Archived Drives** | When an external USB drive or NAS is disconnected, `ThumbWorker` flags collection paths as `missing_files` (`code/src/core/thumb_worker.rs:193-194`), leaving an empty `"N files unavailable"` banner. | A catalogue with cached thumbnails lets users browse, search, and inspect EXIF of photos on disconnected archive drives (as in Capture One Catalogs and Lightroom Classic). Adding optional downscaled proxy previews (Lightroom Classic's Smart Previews model) could even allow offline culling/editing, though proxies carry substantial complexity. |
| **6** | **Move/Rename Resilience & Duplicate Detection** | Moving a folder outside `lowlab` silently orphans static `collection_items` path `BLOB`s (`ADR-0003:20`). `import.rs` only skips destination filename collisions (`DECISIONS.md:412`), not identical files already imported into another folder. | Storing lightweight file fingerprints (e.g., partial content hash + `(size, captured_at, camera)`) enables detecting externally moved files to auto-heal `Collection` links, preventing duplicate SD-card imports across folders, and surfacing duplicate photos across roots (cf. digiKam's fingerprint/similarity index). |
| **7** | **Cross-Shoot Readiness & Multi-Edit (`VirtualEdit`) Visibility** | `ADR-0002`'s `Readiness Strip` only summarizes the single currently open folder. And once the deferred multi-edit (`VirtualEdit`) UI lands (`ROADMAP.md:46`, `code/AGENTS.md:356-364`), discovering edited variants across folders would require parsing every `.lowlab` file. | An index can power a lightweight *"Unfinished shoots"* overview (folders with unflagged, un-geotagged, or unedited photos) and index per-sidecar virtual edit counts/names without live TOML parsing. |

---

## 4. Trade-offs, Risks & Architectural Tensions

A catalogue is not free. Official documentation from mature photo apps consistently highlights five structural costs:

### 1. Database vs. Filesystem / Sidecar Drift
The single hardest problem in every photo catalogue is keeping the database synchronized with external changes (moving/renaming folders in a file manager, syncing RAW+sidecars across machines, or editing metadata in another app):
- **darktable** warns that once imported, `library.db` takes precedence over XMP sidecars; external XMP edits are ignored or overwritten unless the user enables *"look for updated XMP files on startup"* and resolves conflict prompts (`docs.darktable.org`).
- **DxO PhotoLab** documents that moving or renaming image folders outside PhotoLab breaks database path consistency (`userguides.dxo.com`).
- **Adobe Lightroom Classic** disables automatic XMP sidecar writing by default because continuous sidecar writes create background disk I/O overhead on large shoots (`helpx.adobe.com`), leaving `.lrcat` as a single point of truth unless the user manually syncs (`Ctrl+S`).

### 2. Import Friction & User Fear of Lock-In
Mandatory-import catalogs add a mental and operational gate before a user can simply open a folder and develop a photo — directly conflicting with `lowlab`'s stated success criterion (*"a user opens a camera RAW file, applies a preset and a few adjustments, and exports the result — quickly, without learning a complex tool"*, `project/PROJECT.md:9`). Users migrating away from Lightroom often explicitly seek folder-based tools to avoid database lock-in.

### 3. Local-Storage Constraints, Corruption & Cache Maintenance
Official documentation across **Lightroom Classic**, **Capture One**, and **digiKam** all explicitly prohibit or warn against placing active SQLite catalog databases on network shares (SMB/NFS) or live cloud-sync folders (Dropbox, iCloud, OneDrive) due to SQLite locking/corruption hazards (`helpx.adobe.com`, `support.captureone.com`, `docs.digikam.org`). Thumbnail and preview caches also grow unbounded over time, requiring explicit eviction, pruning, and vacuuming (cf. digiKam's *Maintenance -> Perform Database Cleaning* and darktable's `purge_non_existing_images.sh`).

### 4. Codebase & Concurrency Complexity
A full catalogue requires:
- A background incremental crawler that throttles I/O so interactive Develop rendering (`<=2048 px` linear previews at 10–25 ms, `project/DECISIONS.md:477`) never stalls.
- Reconciling missed Linux `inotify` events (`ENOSPC`, unmounted drives, network shares — `code/src/core/fs_watch.rs:8-11`).
- Schema migrations, stale-row cleanup, corrupt-DB auto-rebuild, and cache size limits.
This competes directly with `lowlab`'s *"Small, maintainable codebase"* constraint (`project/PROJECT.md:34`, `code/AGENTS.md:26`).

### 5. Tension with Existing `lowlab` Decisions & ADRs
Adopting even a hybrid index touches four explicit documented boundaries:
- `project/PROJECT.md:46, 56` and `project/MVP.md:18, 68` — *"never an image catalog database."*
- `project/CONTEXT.md:9-11` — reserves **Library** and explicitly avoids **Catalog**.
- `project/adr/0002-sidecar-only-readiness-without-export-tracking.md:13` — rejected caching folder readiness in SQLite to keep SQLite limited to preferences and short-term import history.
- `project/adr/0003-sidecar-groups-and-sqlite-collections.md:8` — kept `settings.sqlite3` strictly non-catalog (no EXIF, thumbnails, ratings, flags, or edits).

Any move toward indexing must therefore be an explicit, user-approved architectural decision (a new **ADR-0004**), not silent scope creep.

---

## 5. Comparative Primary-Source Matrix

How six established photo workflow applications navigate the catalog vs. sidecar trade-off (verified from official first-party documentation):

| Application | Architectural Model | Canonical Source of Truth | Mandatory Import? | Sidecar Strategy | Offline / Preview Model | Key Trade-off Noted by Official Docs |
|---|---|---|---|---|---|---|
| **Adobe Lightroom Classic** | Full DAM Catalog (`.lrcat` SQLite DB) | `.lrcat` database | **Yes** (references files on disk) | Optional `.xmp` sidecars (off by default to avoid continuous disk I/O; manual `Ctrl+S` or opt-in auto-write) | Standard previews + **Smart Previews** (`.lrdata` lossy DNG proxies, ~2–5% of RAW size) enable full offline Develop editing | Highest search/archive/offline power, but `.lrcat` must stay on local storage, requires regular backups, and breaks if files are moved outside Lightroom. |
| **Capture One** | **Dual Model:** Catalogs *and* Sessions | Catalog DB (Catalogs) / per-folder `CaptureOne` settings (Sessions) | **Yes** for Catalogs (referenced or managed); **No** for Sessions | Session adjustments live in local `CaptureOne` subfolder beside images | Catalogs support offline viewing/editing via previews + built-in backup reminders; Sessions rely on manual folder backups | Explicitly separates single-shoot/tethered portability (**Sessions**) from multi-year cross-shoot search/Smart Albums (**Catalogs**). Both require fast local storage (no live NAS/cloud sync). |
| **darktable** | Hybrid Database-First (`library.db` SQLite) + Sidecars | `library.db` takes precedence once imported (unless `:memory:` mode is used) | **Yes** (into `library.db`), unless invoked with `--library :memory:` | Automatic `.xmp` sidecars (plus `.dtdata` for heavy raster/AI masks); startup crawler (*"look for updated XMP files on startup"*) prompts on conflicts | On-disk mipmap/thumbnail cache (`darktable-generate-cache`); `--library :memory:` discards DB on exit and reads XMPs live | Strong balance of fast search and XMP portability, but dual-authority sync requires conflict resolution and cleanup tools (`purge_non_existing_images.sh`). |
| **DxO PhotoLab** | Hybrid Folder-First + Internal SQLite Index | SQLite DB for Projects/Keywords/History; mirrored to `.dop` & `.xmp` | **No** (direct folder browsing in PhotoLibrary; folders indexed on browse or explicit index) | Automatic `.dop` (edits) + `.xmp` (ratings/IPTC metadata); deleting DB rebuilds edits from `.dop` files | Database indexes folders for PhotoLibrary search; Projects & global Keywords live exclusively in DB | Eliminates mandatory import friction while keeping cross-folder search; moving folders outside PhotoLab can still desync DB paths, and Projects are DB-only. |
| **RawTherapee** | Pure File Browser + Sidecars | `.pp3` sidecar files on disk | **No** (direct filesystem browser) | Automatic plain-text `.pp3` sidecars beside RAWs (plus XMP metadata read/write) | Local thumbnail/profile disk cache only; no metadata/edit catalog database | Zero DB corruption or lock-in; moving RAW+`.pp3` in OS file manager always works. No cross-folder search, smart albums, or offline archive browsing. |
| **digiKam** | Full Multi-DB DAM Suite | SQLite (`digikam4.db`, `thumbnails-digikam.db`, `similarity.db`, `recognition.db`) or MariaDB/PostgreSQL | **Yes** (monitored Collection roots) | Optional `.xmp` sidecars; advanced data (face regions, similarity fingerprints, internal hashes) stay DB-only | Dedicated `thumbnails-digikam.db` + Maintenance tools (*Scan*, *Clean*, *Rebuild Thumbnails/Fingerprints*) | Richest DAM feature set (timeline, map, boolean/natural-language search, duplicate/similarity search, face recognition), but heavyweight DB maintenance and strictly local SQLite storage required. |
| **`lowlab` (Current)** | Folder + Sidecar Browser with Static SQLite Collections | `.lowlab` TOML sidecars (`settings.sqlite3` v7 for prefs, 24h imports, static `Collection` path lists) | **No** (browse roots directly; optional `Import` stage) | Automatic debounced atomic `.lowlab` sidecars (`schema_version = 1`) | **None on disk** — RAM-only thumbnails; `ThumbWorker` re-reads whole RAWs + sidecars on every folder visit | Maximum simplicity and zero lock-in, but slow cold-opens on large RAW folders and no cross-folder search, smart collections, or move-resilient collections. |

---

## 6. Recommended Path for `lowlab`

### What **Not** to Build
Do **not** build a Lightroom Classic / digiKam-style mandatory-import, database-canonical catalog:
- It clashes directly with `lowlab`'s *"simple, fast, minimal user effort"* positioning (`PROJECT.md:7-13`, `code/AGENTS.md:15-35`).
- It introduces database-vs-sidecar conflict dialogs, mandatory catalog backup UX, and fear of lock-in.
- Features like face recognition, AI visual similarity, managed-copy file vaults, and full IPTC/XMP DAM editing are better left to dedicated DAMs (e.g., digiKam) while `lowlab` stays focused on fast ingest → cull → GPS → develop → export.

### What **To** Build: A Phased, Disposable Hybrid Index ("Catalogue-Lite")

Adopt **DxO PhotoLab's folder-first usability** combined with an even stricter **Sidecar-Supremacy invariant** — splitting persistence cleanly into two SQLite files with different lifecycles:

1. **Canonical user config (`$XDG_CONFIG_HOME/lowlab/settings.sqlite3`)** — stays small and backed up: preferences, `library_roots`, `import_history`, static `Collection`s, and (later) saved Smart Collection query definitions.
2. **Disposable rebuildable index (`$XDG_CACHE_HOME/lowlab/index.sqlite3` + thumbnail blob/file cache)** — strictly derived from files + `.lowlab` sidecars on disk. **Deleting `$XDG_CACHE_HOME/lowlab/` loses zero user edits, ratings, flags, GPS overrides, groups, or collections** — it only triggers a clean background re-index.

#### Core Invariants (Avoiding Catalog Pitfalls)
- **Zero mandatory import:** Users continue browsing any folder under `library_roots` immediately.
- **Sidecars always win:** On any `(mtime, size)` mismatch between disk and `index.sqlite3`, the `.lowlab` sidecar and image file silently overwrite the cached DB row — eliminating darktable-style conflict prompts.
- **Always local:** `$XDG_CACHE_HOME/lowlab/` always lives on the user's local Linux filesystem, even when `library_roots` point to external drives or NAS mounts (avoiding SQLite-over-NFS corruption).
- **Zero new dependencies:** `rusqlite` (bundled), `rsraw`, `kamadak-exif`, `toml`, and `notify-debouncer-mini` are already in `code/Cargo.toml`.

#### Phased Rollout (Post-Phase 6)

- **Phase A — Persistent Metadata & Thumbnail Cache (Highest ROI, Lowest Risk)**
  - **Pre-requisite / companion fix:** Replace whole-file `fs::read(path)` in `code/src/core/thumb_worker.rs:422` with file-backed LibRaw open (or byte-range preview extraction) so initial scans stop pulling 50–100 MB per RAW into RAM.
  - Cache extracted 256 px thumbnails (JPEG-compressed blobs or XDG cache files with LRU size cap) + `ImageMetadata` + `.lowlab` summary (`rating_override`, `cull_flag`, `has_edits`, `has_gps`, `effective_lat/lon`, `group_id`, `group_cover`) in `$XDG_CACHE_HOME/lowlab/index.sqlite3`, keyed by `(path, file_mtime, file_size, sidecar_mtime, sidecar_size)`.
  - Update the cache synchronously inside `SidecarWorker` whenever `lowlab` itself modifies ratings, flags, GPS, groups, or edits.
  - **User win:** Instant folder switching, instant restart, instant `Readiness Strip` counts — with zero UI complexity added.

- **Phase B — Background Root Indexing, Global Search & Smart Collections (Core Catalogue Benefits)**
  - Add an opt-in (or low-priority background) scanner that walks configured `library_roots` to populate `index.sqlite3` without starving `Develop` worker threads.
  - Add a new `LibrarySource::Search` / **"All Photos"** view allowing instant cross-folder filtering with `lowlab`'s existing toolbar facets (date range, camera, lens, file type, cull flag, rating, edited, GPS, filename search).
  - Add **Smart Collections** (saved filter predicates stored in `settings.sqlite3` alongside static `Collection`s) that resolve against `index.sqlite3` into the exact same flat `Working Set` carried across `Cull › GPS › Develop › Export` (`ADR-0001`).
  - Optionally add lightweight **Keywords/Tags** persisted in `.lowlab` sidecar `metadata.tags: Vec<String>` (canonical) and mirrored into an indexed `image_tags` table in `index.sqlite3`.

- **Phase C — Selective Power Views (Only If Validated by Real Use)**
  - **Timeline navigation** (Year → Month counts from indexed `sort_timestamp`) and **Global Map view** (plotting indexed `effective_lat/lon` on the existing `ui/gps_map.rs` slippy map).
  - **Content fingerprinting** (fast partial hash of header + tail + file size) to detect duplicate imports across folders and auto-heal static `Collection` paths after external moves/renames.
  - **Offline drive browsing** (retaining cached rows/thumbnails for unmounted roots with a clear `"Offline"` badge instead of immediately purging missing roots).
  - Keep **out of scope**: mandatory import, database-only edits, face recognition, perceptual similarity search, and offline Smart Preview DNG proxies (revisit only if offline laptop editing becomes a primary user need).

#### Required Governance Step Before Implementation
Because this refines `PROJECT.md:46, 56`, `ADR-0002`, and `ADR-0003`, record a short **ADR-0004 ("Disposable XDG Metadata/Thumbnail Index with Sidecar Supremacy")** clarifying the split between canonical `$XDG_CONFIG_HOME/lowlab/settings.sqlite3` and disposable `$XDG_CACHE_HOME/lowlab/index.sqlite3`, and move `Catalog/database features` in `project/ROADMAP.md` from `## Deferred` to `## Later` (scoped explicitly as *Rebuildable Library Index*).

---

## 7. Sources

### Repository Primary Sources
- `project/PROJECT.md` (lines 5–60): Destination, problem statement, target/full-spectrum users, core goals, constraints, out-of-scope items.
- `project/CONTEXT.md` (lines 1–67): Domain vocabulary (`Library`, `Library Source`, `Working Set`, `Readiness Strip`, `Collection`, `Image Group`, `Sidecar`, `Virtual Edit`).
- `project/DECISIONS.md` (lines 119–145, 397–457, 459–484): Sidecar persistence model, Library/Import/Culling expansion, bundled SQLite global preferences decision, preview cache strategy.
- `project/MVP.md` (lines 11–18, 42–48, 62–69): Confirmed MVP scope and explicit exclusion of an image catalog database.
- `project/ROADMAP.md` (lines 9–57): Completed milestones, Phase 6/6.5 status, `## Later`, and `## Deferred` (`Catalog/database features`).
- `project/adr/0001-embedded-workflow-stages-and-shared-working-set.md`: Five embedded workflow stages sharing a flat `Working Set`.
- `project/adr/0002-sidecar-only-readiness-without-export-tracking.md`: Sidecar-only shoot readiness calculation and rejection of readiness caching in `settings.sqlite3`.
- `project/adr/0003-sidecar-groups-and-sqlite-collections.md`: Rationale for sidecar-backed manual `Image Group`s and SQLite-backed static `Collection`s (`settings.sqlite3` v7), explicitly noting the scanning limitation of sidecar-only collections.
- `code/AGENTS.md` (lines 15–35, 232–247, 352–364): Project philosophy, dependency policy, sidecar & multi-edit requirements.
- `code/Cargo.toml` (lines 9–42): Existing dependencies (`rsraw`, `rusqlite` bundled, `kamadak-exif`, `notify-debouncer-mini`, `serde`, `toml`, `uuid`, `ureq`).
- `code/src/core/settings.rs` (lines 1–43, 186–238): `DATABASE_SCHEMA_VERSION = 7`, `import_history` and `collections`/`collection_items` SQLite schemas, `SettingsWorker`.
- `code/src/core/collections.rs` (lines 1–42): Flat static `CollectionRecord` design.
- `code/src/core/import_history.rs` (lines 1–37): 24-hour / 11-hour rolling `Recent Import Session` rules.
- `code/src/core/sidecar.rs` (lines 1–14): Versioned parameter-only TOML sidecars (`CURRENT_SCHEMA_VERSION = 1`).
- `code/src/core/thumb_worker.rs` (lines 1–266, 323–450): Single-threaded sequential `ThumbWorker`, `raw_thumbnail()` whole-file `fs::read(path)` note, live sidecar parsing per scan, missing-file handling for Collections.
- `code/src/core/fs_watch.rs` (lines 1–69): `RootWatcher` repaint-only watching and `inotify` NFS/SMB/`ENOSPC` caveats.
- `code/src/core/loader.rs` (lines 44–100): `RawMetadata` and `ImageMetadata` structures.
- `code/src/ui/library.rs` (lines 79–259, 352–392, 1100–1103, 2775–2820): `LibrarySource`, filter/sort enums, `ReadinessCounts`, RAM-only `thumbs`, and `request_listing()` clearing all metadata on source switches.

### External Official Primary Documentation
- **Adobe Lightroom Classic:**
  - *How Lightroom Classic catalogs work:* https://helpx.adobe.com/lightroom-classic/help/lightroom-catalog-basics.html
  - *Lightroom Classic catalog FAQ:* https://helpx.adobe.com/lightroom-classic/kb/catalog-faq-lightroom.html
  - *Smart Previews:* https://helpx.adobe.com/lightroom-classic/help/smart-previews.html
- **Capture One:**
  - *Sessions vs Catalogs in Capture One: how they work and where to store them:* https://support.captureone.com/hc/en-us/articles/360002664978-Sessions-vs-Catalogs-in-CaptureOne-how-they-work-and-where-to-store-them
- **darktable:**
  - *User Manual — Sidecar Files (`.xmp` & `.dtdata`) and `library.db` interaction:* https://docs.darktable.org/usermanual/en/overview/sidecar-files/sidecar/
  - *User Manual — Program Invocation (`--library :memory:`, `darktable-generate-cache`, `purge_non_existing_images.sh`):* https://docs.darktable.org/usermanual/en/special-topics/program-invocation/darktable/
- **DxO PhotoLab:**
  - *Official DxO PhotoLab User Guide (PhotoLibrary, internal SQLite database, `.dop` & `.xmp` sidecar files):* https://userguides.dxo.com/photolab/en/
- **RawTherapee (RawPedia):**
  - *Sidecar Files - Processing Profiles (`.pp3`):* https://rawpedia.rawtherapee.com/Sidecar_Files_-_Processing_Profiles
  - *File Browser:* https://rawpedia.rawtherapee.com/File_Browser
  - *File Paths:* https://rawpedia.rawtherapee.com/File_Paths
- **digiKam:**
  - *Manual — Database Settings (`digikam4.db`, `thumbnails-digikam.db`, `similarity.db`, `recognition.db`, local storage constraints, maintenance):* https://docs.digikam.org/en/setup_application/database_settings.html
  - *Manual — Search View:* https://docs.digikam.org/en/main_window/search_view.html
  - *Manual — Similarity View (duplicates & fingerprints):* https://docs.digikam.org/en/main_window/similarity_view.html
