---
status: accepted
date: 2026-12-21
---

# Disposable Library Index with Sidecar Supremacy and Smart Collections

LowLab's pure folder-and-sidecar Library hit two scaling limits: switching folders or restarting cleared all scanned metadata and thumbnails (forcing repeated RAW reads and live `.lowlab` parsing), and cross-folder search or dynamic filtering across `library_roots` was impossible without recursively walking every root on disk (as already noted in [ADR-0003](0003-sidecar-groups-and-sqlite-collections.md)).

We decided to introduce a **two-database persistence split** while preserving LowLab's zero-import **Library** workflow:

1. **Canonical user configuration (`$XDG_CONFIG_HOME/lowlab/settings.sqlite3`, `schema_version = 8`):** Continues to hold preferences, `library_roots`, 24-hour `import_history`, static `Collection`s, and now adds `smart_collections` (versioned TOML-serialized `SmartCollectionQuery` definitions).
2. **Disposable local Library Index (`$XDG_CACHE_HOME/lowlab/index.sqlite3`, WAL mode):** Holds derived per-image EXIF/file metadata, `.lowlab` sidecar summaries, root online/offline status, and a 512 MiB LRU-capped 256 px JPEG thumbnail cache.

## Core Invariants

- **Zero mandatory import:** Users continue browsing folders directly or dropping files into watched roots from any file manager. Live `RootWatcher` events, a non-blocking two-phase startup `stat()` diff, instant on-open folder verification, and direct write-through from `Import` and `SidecarWorker` keep the index current automatically.
- **Sidecar Supremacy:** `.lowlab` sidecars remain the sole canonical store of per-image edits, ratings, cull flags, GPS overrides, and `Image Group` membership. On any `(mtime, size)` mismatch between disk and `index.sqlite3`, the disk file and `.lowlab` sidecar silently overwrite the cached row — no dual-authority conflict prompts. Deleting `$XDG_CACHE_HOME/lowlab/index.sqlite3` loses zero user work and simply triggers a clean background rebuild.
- **Always local:** `index.sqlite3` always lives under local `$XDG_CACHE_HOME/lowlab/`, never on network shares or cloud-sync folders, avoiding SQLite locking/corruption hazards even when `library_roots` point to external USB drives or NAS mounts.
- **Offline Root Preservation:** When a configured root folder is absent/unmounted during startup or background scans, its cached rows and thumbnails are kept intact and marked offline rather than pruned, until the drive reconnects or the user explicitly removes the root.

## Considered Options

- **Database-canonical mandatory-import catalog (Lightroom Classic / digiKam model):** Rejected — contradicts LowLab's fast, minimal-effort philosophy, introduces import friction, and creates lock-in/sync-conflict complexity.
- **Store index tables inside `settings.sqlite3`:** Rejected — conflates small canonical user configuration with a large rebuildable cache, complicating backups and safe cache deletion.
- **Loose thumbnail files on disk (`~/.cache/lowlab/thumbs/<hash>.jpg`):** Rejected — creates tens of thousands of tiny files/inodes and complicates atomic LRU eviction compared to a dedicated `thumbnails` table inside `index.sqlite3`.

## Consequences

- `ReadinessCounts` and Library filters now query `index.sqlite3` for instant cold-open rendering across `Folder`, `Recent Import Session`, static `Collection`, `All Photos`, and `Smart Collection` sources while preserving ADR-0002's sidecar-only readiness semantics (derived strictly from files and `.lowlab` sidecars, never export history).
- Corrupt or schema-mismatched `index.sqlite3` files are deleted and recreated automatically on startup; if `$XDG_CACHE_HOME` is unwritable, the worker degrades cleanly to an in-memory SQLite index.
- `Smart Collection`s sit alongside static `Collection`s in the left sidebar's `Collections` section (sharing case-insensitive name uniqueness) and feed into the same flat `Working Set` carried across `Cull › GPS › Develop › Export` (`ADR-0001`).
