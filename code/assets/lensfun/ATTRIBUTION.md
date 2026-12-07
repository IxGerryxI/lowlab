# Bundled Lensfun Lens Profile Database

`lensfun-db.xmls.gz` contains a NUL-separated, gzip-compressed snapshot of the
upstream Lensfun camera and lens calibration XML files (`data/db/*.xml`).

- **Upstream repository:** https://github.com/lensfun/lensfun
- **Snapshot commit:** `698cc51ba21a6a5e8c1bee8179b7ce4a5c900364` (2026-12-04)
- **Files bundled:** 56 XML files (5,224,817 bytes uncompressed -> 544,919 bytes gzip)
- **License:** Creative Commons Attribution-ShareAlike 3.0 Unported (CC-BY-SA-3.0)
  https://creativecommons.org/licenses/by-sa/3.0/

LowLab parses these XML profiles with clean-room pure-Rust code (`roxmltree` +
`src/pipeline/lens.rs`) and does not link against `liblensfun` or `glib-2.0`.
Users can extend or override bundled profiles via Settings (additional Lensfun
XML directory), `/usr/share/lensfun`, `~/.local/share/lensfun`,
`~/.local/share/lowlab/lensfun`, or `LOWLAB_LENSFUN_DIR`.
