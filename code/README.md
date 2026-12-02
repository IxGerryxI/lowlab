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
cargo run --release                         # launch into the Library shell
cargo run --release -- /path/to/photo.NEF   # launch and immediately open a file
```

### Graphics backend (Linux & WSLg)

LowLab probes Vulkan (`wgpu::Backends::PRIMARY`) first and falls back to OpenGL/EGL automatically on Linux systems without Vulkan. This avoids Mesa `libEGL` / `ZINK` probe noise on WSLg while keeping full Linux compatibility. You can override the backend at any time via `WGPU_BACKEND` (e.g. `WGPU_BACKEND=gl GALLIUM_DRIVER=d3d12 cargo run --release`).

## Tests

```bash
cargo test                      # unit tests (pipeline, workers, sidecars, import, settings, UI logic)
cargo test -- --ignored         # decode & thumbnail metadata smoke tests on real RAW files
```

## Vendored crates

`vendor/` contains patched copies of rsraw + rsraw-sys — see `vendor/VENDORING.md` for patch details, license notes, and upgrade procedure.

## Architecture

- `src/ui/` — egui presentation (app shell, header, left folder sidebar, Library grid, viewport, file/EXIF/GPS/rating sidebar, Import modal, Culling dialog, Settings modal)
- `src/core/` — application state, RAW/display image loading & EXIF metadata, sidecar persistence & worker, SQLite preferences worker, import planning/execution, thumbnail worker, filesystem/mount watchers, decode worker
- `src/pipeline/` — non-destructive `f32` linear RGB image processing (buffers, color transforms, previews)

Heavy work runs on background worker threads; the egui update loop never blocks.
