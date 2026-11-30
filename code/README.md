# LowLab

Simple, fast, preset-first RAW image editor for Linux.

Project documentation lives in `../project/` (PROJECT.md, MVP.md, ROADMAP.md, DECISIONS.md, TASKS.md, CHANGELOG.md). Coding guidelines: `AGENTS.md`.

## Build prerequisites

- **Rust toolchain** (stable)
- **C++ compiler** (g++) — LibRaw is compiled from vendored sources at build time
- **libclang-dev** — only if regenerating FFI bindings; the repo defaults to checked-in bindings via `.cargo/config.toml` (`RSRAW_SYS_CHECKED_IN_BINDINGS=1`)
- **cmake is NOT required** (rsraw-sys uses the `cc` crate, not cmake)

## Build & run

```bash
cargo build --release
cargo run --release -- /path/to/photo.NEF
```

## Tests

```bash
cargo test                      # unit tests (pure pipeline logic, worker latest-wins)
cargo test -- --ignored         # decode smoke tests on real RAW files
```

## Vendored crates

`vendor/` contains patched copies of rsraw + rsraw-sys — see `vendor/VENDORING.md` for patch details, license notes, and upgrade procedure.

## Architecture

- `src/ui/` — egui presentation (app shell, viewport, UI state)
- `src/core/` — application state, image loading, orchestration, worker management
- `src/pipeline/` — non-destructive image processing (buffers, color transforms, previews)

Heavy work runs on background worker threads; the egui update loop never blocks.
