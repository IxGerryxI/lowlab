# LowLab Changelog

## 2026-08-27 — Phase 1 complete

- **Vendored rsraw + rsraw-sys** into `code/vendor/` with static-linking patch (gcc-lib-dir search path via `-print-file-name=libstdc++.a`, checked-in bindings fallback via `RSRAW_SYS_CHECKED_IN_BINDINGS=1`). Decision recorded in DECISIONS.md.
- **Cargo project scaffold** in `code/`: binary crate `lowlab`, modules `src/ui`, `src/core`, `src/pipeline` per AGENTS.md.
- **RAW loader** (`core/loader.rs`): camera-linear RGB integration point (`output_color=0`, `gamm=[1,1]`, `no_auto_bright=1`, WB/matrix off); half-size preview decode (provisional Phase 1 strategy).
- **Background worker** (`core/worker.rs`): latest-wins request dispatch, generation-based stale-response filtering, non-blocking drain.
- **Pipeline** (`pipeline/preview.rs`): WB normalization (headroom-preserving), in-place WB application, sRGB display encoding; all unit tests pass (11/11).
- **UI** (`ui/app.rs`, `ui/viewport.rs`): eframe app with status bar, viewport with zoom/pan (wheel + drag + double-click fit), texture upload only on content change.
- **Verification**: release binary 26MB, static-linked (glibc-only: libc/libm/ld/vdso); GUI verified on real NEF (Nikon D7500 5600×3728, half-size preview 2800×1864, decoded in 0.9s, correct colors, zoom/pan functional).
- **Documentation**: `code/README.md` (build prerequisites), `code/vendor/VENDORING.md` (patches + upgrade procedure).

## 2026-08-26 (night) — Phase 0 spike completed

- Spike validated `rsraw`/LibRaw 0.21.3 on Nikon Z 8 (NEF, 45MP) and Sony A7RM4 (ARW, 60MP): decode, metadata, embedded thumbnails, raw-sensor access, channel-level WB multipliers, camera-matrix override + bypass to camera-linear RGB.
- **Integration point decided:** LowLab consumes camera-linear RGB from LibRaw and owns all color processing in its own pipeline. Trigger: LibRaw's built-in matrix tables proved incomplete (no Nikon Z 8 entry) — relying on them was never safe.
- **Static linking achieved:** release binary links only glibc; LibRaw + C++ runtime embedded. Requires a small rsraw-sys build.rs patch (recipe recorded in DECISIONS.md); carrying mechanism (PR/fork/vendor) decided in Phase 1.
- Performance baselines recorded: open+metadata ~1ms; thumbnails ≤5ms; decode 0.5–1.4s; full-res process 5–7s (export); half-size 1.1–1.8s (too slow for live previews → Phase 2 design item).
- License noted: LibRaw dual LGPL-2.1/CDDL-1.0; legal review flagged for pre-release, not blocking.
- Roadmap: Phase 0 complete; Phase 1 (scaffold + load + view) is current.

## 2026-08-26 (evening)

- **MVP scope confirmed** by user: folder browsing; 9 adjustments; preset-first editing with neutral sliders (layered adjustments); sidecar auto-save with multi-edit-ready schema (single-edit frontend); JPEG-only export (full-res sRGB, quality slider); masking backend-readiness without UI.
- **Preset-switching semantics confirmed:** user slider corrections persist across preset switch.
- **Crop/rotate confirmed:** out of MVP, but early post-MVP (Phase 5.5).
- **Full-spectrum design constraint recorded:** WB built on channel-level multipliers, color matrices swappable. No new MVP features.
- Recorded decisions: preset model (layered adjustments, frozen preset snapshots); MVP scope; crop/rotate timing; full-spectrum design constraint.
- **Escalated contradiction with AGENTS.md:** named crate `libraw-rs` is dormant since 2021 ("work in progress", LibRaw 0.20.1). Recommended `rsraw` (actively maintained, compiles LibRaw from source + static linking, satisfies AGENTS.md's own bundling requirements).
- **`rsraw` approved by user** as the RAW bindings crate. Decision recorded; AGENTS.md updated to name `rsraw` (file stays authoritative for the coding agent). Phase 0 spike unblocked.
- User mentioned full-spectrum camera support as a product goal; noted as pipeline design consideration (flexible color processing, custom color matrices).

## 2026-08-26

- Project initialized in `/home/gerry/Projects/lowlab`.
- User-provided coding-agent guidelines stored as `code/AGENTS.md` (authoritative for implementation; contradictions must be escalated to the user).
- Created project documentation: PROJECT.md, MVP.md (draft), DECISIONS.md (recorded AGENTS.md-derived decisions), ROADMAP.md, TASKS.md.
- Scope/MVP discussion started; nothing implementation-related decided yet.
