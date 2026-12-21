# Vendored crates

This directory contains vendored copies of the `rsraw` crates so LowLab can
carry a small build-script patch without forking on a git host.

| Crate | Version | Source | Vendored | License |
|---|---|---|---|---|
| `rsraw-sys` | 0.1.1 | crates.io | 2026-08-27 | MIT (bundles LibRaw, see below) |
| `rsraw` | 0.1.1 | crates.io | 2026-08-27 | MIT |

The dependency chain is wired with path dependencies (`code/Cargo.toml` →
`vendor/rsraw` → `vendor/rsraw-sys`); nothing is fetched from crates.io for
these two crates.

## Patches applied (search for "LowLab vendor patch")

1. **`rsraw-sys/build.rs` — static C++ runtime linking.**
   Suppresses cc's automatic dynamic `-lstdc++` and links `stdc++`,
   `gcc_eh`, `gcc` statically after `libraw`. Result: the final binary
   depends only on glibc. Recipe validated in the Phase 0 spike
   (`project/DECISIONS.md`, "Phase 0 spike results").

2. **`rsraw-sys/build.rs` — checked-in bindings opt-in.**
   `RSRAW_SYS_CHECKED_IN_BINDINGS=1` skips bindgen and uses the crate's
   checked-in `src/bindings.rs` (generated from the bundled LibRaw headers,
   target-independent). Needed on machines without libclang. The LowLab repo
   sets this via `code/.cargo/config.toml`; delete it there to force bindgen
   regeneration (requires libclang).

3. **`rsraw/Cargo.toml` — path dependency on the vendored `rsraw-sys`.**

4. **`rsraw-sys/src/lib.rs` — suppress `suspicious_runtime_symbol_definitions` lint.**
   Adds `unknown_lints` and `suspicious_runtime_symbol_definitions` to the
   crate-level `#![allow(...)]` block to silence rustc 1.95+ warnings on
   transitive libc declarations (`memcpy`, `memmove`, `memset`, `memcmp`,
   `strlen`, `bcmp`) emitted by bindgen in `src/bindings.rs`.

5. **`rsraw/src/raw.rs` — file-backed `RawImage::open_file` and error-path cleanup.**
   Adds `RawImage::open_file(&Path)` wrapping `rsraw_sys::libraw_open_file` so
   thumbnail and metadata indexing can seek directly to headers/previews without
   reading full 10–100 MB RAW payloads into RAM, and calls `libraw_close` when
   `libraw_open_buffer` / `libraw_open_file` fails.

No changes were made to the LibRaw sources.

## Licenses

- `rsraw` / `rsraw-sys`: MIT (see crate metadata).
- Bundled LibRaw 0.21.3 (`rsraw-sys/LibRaw/`): dual-licensed
  **LGPL-2.1 / CDDL-1.0** (see `LibRaw/LICENSE.LGPL`, `LibRaw/LICENSE.CDDL`).
  Legal review of the distribution route is tracked in `project/TASKS.md`
  (pre-release, not blocking development).

## Upstream

- Repository: <https://github.com/hexilee/rsraw>
- When GitHub access is available, the static-linking patch should be
  submitted as an upstream PR. If it is merged and released, vendoring can be
  dropped: delete this directory and depend on `rsraw = "0.1"` from crates.io.

## Upgrading

1. Download the new `.crate` from crates.io, extract, replace the vendored
   copy (strip the version suffix from the directory name).
2. Re-apply the patches above (they are small and clearly marked).
3. Re-run: `cargo build` and the static-link check
   (`ldd target/release/lowlab` must show only glibc-family libraries).
