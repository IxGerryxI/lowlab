# LowLab Tasks

## Waiting on user

- None. All scope and foundation decisions are resolved.

## Ready

- **Phase 2 — Adjustments pipeline:** nine adjustment stages on f32 linear buffers; latest-wins preview rendering; preview texture discipline. Open design item: viewport-resolution preview strategy (spike showed half-size is 1–2s, too slow for live sliders).
- **Sidecar schema v1 design:** TOML layout with schema version; global metadata vs. per-edit state; frozen preset-parameter block; reserved mask-definition section; reserved crop/rotate parameters; multi-edit collection keyed by stable ids. Design doc before code.

## Open design items (for their phases, not actionable yet)

- **Phase 2 — interactive preview strategy:** spike showed half-size decode+process is 1.1–1.8s on 45–60MP files; live slider feedback needs viewport-resolution rendering (candidate: half-size + downscale, or reduced-size pipeline). Decide when Phase 2 starts.
- **License review before public release:** LibRaw dual license (LGPL-2.1/CDDL-1.0); pick compliance route (CDDL is the common choice for proprietary static bundling). Not blocking development.

## Deferred until phases begin

- Implementation task breakdown per phase will be added when each phase starts — not invented in advance.

## Done

- Project setup and documentation scaffolding (2026-08-26).
- MVP scope confirmation (2026-08-26).
- Bindings-crate research + decision: `rsraw` approved, AGENTS.md updated (2026-08-26).
- Phase 0 spike: all acceptance gates passed; integration point decided (2026-08-26). Spike code lives in /tmp/opencode/lowlab-spike (scratch area; recipe preserved in DECISIONS.md).
- **Phase 1 — Scaffold + load + view** (2026-08-27):
  - Vendored rsraw + rsraw-sys with static-linking patch (gcc-lib-dir search path, checked-in bindings fallback).
  - Cargo project scaffold: `src/ui`, `src/core`, `src/pipeline` per AGENTS.md.
  - RAW loader: camera-linear RGB integration point (`output_color=0`, `gamm=[1,1]`, `no_auto_bright=1`, WB/matrix off).
  - Background worker: latest-wins request dispatch, generation-based stale-response filtering.
  - Pipeline: f32 linear RGB buffer, WB normalization + application, sRGB display encoding.
  - UI: eframe app with status bar, viewport with zoom/pan (wheel + drag + double-click fit), texture upload only on content change.
  - All unit tests pass (11/11); smoke decode on real NEF passes (1.77s debug, 0.9s release).
  - Release binary: 26MB, static-linked (glibc-only: libc/libm/ld/vdso).
  - GUI verified: window opens, NEF decodes and displays with correct colors and zoom/pan.
