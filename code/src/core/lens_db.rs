//! Pure-Rust Lensfun XML profile database loader and camera/lens matcher.
//!
//! Responsibilities (AGENTS.md):
//! - Lives in `/src/core/` (filesystem I/O and metadata matching); all optical
//!   pixel math lives in `crate::pipeline::lens`.
//! - Loads Lensfun v1 & v2 XML files from standard Linux / XDG / portable
//!   directories using `roxmltree` (zero C++ or `glib-2.0` runtime deps).
//! - Built once off the UI thread and shared read-only via `Arc<LensDatabase>`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;

use crate::core::loader::RawMetadata;
use crate::core::sidecar::LensProfileId;
use crate::pipeline::{
    interpolate_distortion, interpolate_tca, interpolate_vignetting, DistortionCalib,
    DistortionModel, ResolvedLensProfile, TcaCalib, TcaModel, VignettingCalib, VignettingModel,
};

/// Bundled upstream Lensfun XML database (NUL-separated XML files, gzipped).
const BUNDLED_LENSFUN_GZ: &[u8] = include_bytes!("../../assets/lensfun/lensfun-db.xmls.gz");

#[derive(Clone, Debug)]
struct MountEntry {
    name: String,
    compat: Vec<String>,
}

#[derive(Clone, Debug)]
struct CameraEntry {
    maker: String,
    model: String,
    mount: String,
    cropfactor: f32,
}

#[derive(Clone, Debug)]
pub struct LensProfileSummary {
    pub id: LensProfileId,
    pub label: String,
}

#[derive(Clone, Debug)]
struct LensEntry {
    maker: String,
    model: String,
    mounts: Vec<String>,
    cropfactor: f32,
    aspect_ratio: f32,
    center_x: f32,
    center_y: f32,
    distortion: Vec<DistortionCalib>,
    tca: Vec<TcaCalib>,
    vignetting: Vec<VignettingCalib>,
}

impl LensEntry {
    fn id(&self) -> LensProfileId {
        LensProfileId {
            maker: self.maker.clone(),
            model: self.model.clone(),
        }
    }

    fn display_label(&self) -> String {
        let maker_lower = self.maker.to_ascii_lowercase();
        if self.model.to_ascii_lowercase().starts_with(&maker_lower) {
            self.model.clone()
        } else {
            format!("{} · {}", self.maker, self.model)
        }
    }
}

/// Immutable, thread-safe Lensfun XML profile database.
#[derive(Clone, Debug, Default)]
pub struct LensDatabase {
    mounts: Vec<MountEntry>,
    cameras: Vec<CameraEntry>,
    lenses: Vec<LensEntry>,
    summaries: Vec<LensProfileSummary>,
    bundled_lens_count: usize,
    extra_dir_files_loaded: usize,
}

impl LensDatabase {
    /// Loads the bundled Lensfun XML database plus standard system, portable,
    /// and user directories (later sources override duplicate `(maker, model)`).
    #[cfg(test)]
    pub fn load_default() -> Self {
        Self::load_with_extra_dir(None)
    }

    /// Loads bundled Lensfun XML profiles, standard system/user directories,
    /// and an optional user-configured extra XML directory (highest precedence).
    pub fn load_with_extra_dir(extra_dir: Option<&Path>) -> Self {
        let mut db = Self::default();
        let mut lens_index: HashMap<(String, String), usize> = HashMap::new();
        let mut camera_index: HashMap<(String, String), usize> = HashMap::new();
        let mut mount_index: HashMap<String, usize> = HashMap::new();

        db.load_bundled_into(&mut mount_index, &mut camera_index, &mut lens_index);
        db.bundled_lens_count = db.lenses.len();

        for dir in default_search_dirs() {
            let _ = db.load_dir_into(&dir, &mut mount_index, &mut camera_index, &mut lens_index);
        }

        if let Some(extra) = extra_dir {
            db.extra_dir_files_loaded =
                db.load_dir_into(extra, &mut mount_index, &mut camera_index, &mut lens_index);
        }

        db.rebuild_summaries();
        db
    }

    fn load_bundled_into(
        &mut self,
        mount_index: &mut HashMap<String, usize>,
        camera_index: &mut HashMap<(String, String), usize>,
        lens_index: &mut HashMap<(String, String), usize>,
    ) {
        let mut decoder = GzDecoder::new(BUNDLED_LENSFUN_GZ);
        let mut unpacked = String::new();
        if let Err(error) = decoder.read_to_string(&mut unpacked) {
            eprintln!("[lowlab] failed to decompress bundled Lensfun database: {error}");
            return;
        }
        for xml in unpacked.split('\0') {
            if xml.trim().is_empty() {
                continue;
            }
            if let Err(error) = self.parse_xml_into(xml, mount_index, camera_index, lens_index) {
                eprintln!("[lowlab] skipped bundled Lensfun XML chunk: {error}");
            }
        }
    }

    fn load_dir_into(
        &mut self,
        dir: &Path,
        mount_index: &mut HashMap<String, usize>,
        camera_index: &mut HashMap<(String, String), usize>,
        lens_index: &mut HashMap<(String, String), usize>,
    ) -> usize {
        if !dir.is_dir() {
            return 0;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return 0;
        };
        let mut xml_files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
            })
            .collect();
        xml_files.sort();

        let mut loaded_count = 0usize;
        for file in xml_files {
            match fs::read_to_string(&file) {
                Ok(xml) => {
                    if self
                        .parse_xml_into(&xml, mount_index, camera_index, lens_index)
                        .is_ok()
                    {
                        loaded_count += 1;
                    } else {
                        eprintln!(
                            "[lowlab] skipped malformed Lensfun XML: {}",
                            file.display()
                        );
                    }
                }
                Err(error) => {
                    eprintln!(
                        "[lowlab] could not read Lensfun XML {}: {error}",
                        file.display()
                    );
                }
            }
        }
        loaded_count
    }

    /// Parses one or more Lensfun XML strings directly (used in unit tests).
    #[cfg(test)]
    pub fn from_xml_slices(xml_docs: &[&str]) -> Result<Self, String> {
        let mut db = Self::default();
        let mut lens_index = HashMap::new();
        let mut camera_index = HashMap::new();
        let mut mount_index = HashMap::new();
        for xml in xml_docs {
            db.parse_xml_into(xml, &mut mount_index, &mut camera_index, &mut lens_index)?;
        }
        db.rebuild_summaries();
        Ok(db)
    }

    pub fn is_empty(&self) -> bool {
        self.lenses.is_empty()
    }

    pub fn lens_count(&self) -> usize {
        self.lenses.len()
    }

    pub fn bundled_lens_count(&self) -> usize {
        self.bundled_lens_count
    }

    pub fn extra_dir_files_loaded(&self) -> usize {
        self.extra_dir_files_loaded
    }

    pub fn summaries(&self) -> &[LensProfileSummary] {
        &self.summaries
    }

    /// Resolves the best matching lens profile (explicit override if set, else
    /// auto-matched against camera/lens metadata) and interpolates its optical
    /// parameters for the shot's focal length, aperture, and focus distance.
    pub fn resolve_for_shot(
        &self,
        metadata: &RawMetadata,
        override_id: Option<&LensProfileId>,
    ) -> Option<ResolvedLensProfile> {
        let camera = self.match_camera(&metadata.image.make, &metadata.image.model);
        let camera_cropfactor = camera
            .map(|c| c.cropfactor)
            .or_else(|| {
                let eq = metadata.focal_len_35mm_equiv? as f32;
                (eq > 0.0 && metadata.focal_len > 0.0).then_some(eq / metadata.focal_len)
            })
            .filter(|c| c.is_finite() && *c > 0.1 && *c < 20.0)
            .unwrap_or(1.0);

        let compatible_mounts = camera
            .map(|c| self.compatible_mounts(&c.mount))
            .unwrap_or_default();

        let lens = match override_id {
            Some(id) => self.find_exact_lens(id),
            None => self.match_lens(metadata, &compatible_mounts),
        }?;

        let focal_len = if metadata.focal_len.is_finite() && metadata.focal_len > 0.0 {
            metadata.focal_len
        } else {
            lens.distortion
                .first()
                .map(|c| c.focal)
                .or_else(|| lens.vignetting.first().map(|c| c.focal))
                .or_else(|| lens.tca.first().map(|c| c.focal))
                .unwrap_or(50.0)
        };
        let aperture = if metadata.aperture.is_finite() && metadata.aperture > 0.0 {
            metadata.aperture
        } else {
            4.0
        };
        let distance = metadata.focus_distance.unwrap_or(1000.0);

        let lens_cropfactor = if lens.cropfactor.is_finite() && lens.cropfactor > 0.0 {
            lens.cropfactor
        } else {
            camera_cropfactor
        };

        Some(ResolvedLensProfile {
            label: lens.display_label(),
            focal_len,
            aperture,
            distance,
            camera_cropfactor,
            lens_cropfactor,
            aspect_ratio: lens.aspect_ratio,
            center_x: lens.center_x,
            center_y: lens.center_y,
            distortion: interpolate_distortion(&lens.distortion, focal_len),
            tca: interpolate_tca(&lens.tca, focal_len),
            vignetting: interpolate_vignetting(&lens.vignetting, focal_len, aperture, distance),
        })
    }

    fn find_exact_lens(&self, id: &LensProfileId) -> Option<&LensEntry> {
        let target_maker = normalize_maker(&id.maker);
        let target_model = id.model.trim().to_ascii_lowercase();
        self.lenses.iter().find(|lens| {
            normalize_maker(&lens.maker) == target_maker
                && lens.model.trim().to_ascii_lowercase() == target_model
        })
    }

    fn match_camera(&self, make: &str, model: &str) -> Option<&CameraEntry> {
        let target_maker = normalize_maker(make);
        let target_model = normalize_model_key(model, &target_maker);
        if target_model.is_empty() {
            return None;
        }
        let mut best: Option<(&CameraEntry, i32)> = None;
        for cam in &self.cameras {
            let cam_maker = normalize_maker(&cam.maker);
            if !target_maker.is_empty() && !cam_maker.is_empty() && cam_maker != target_maker {
                continue;
            }
            let cam_model = normalize_model_key(&cam.model, &cam_maker);
            let score = if cam_model == target_model {
                100
            } else if cam_model.replace(' ', "") == target_model.replace(' ', "") {
                90
            } else {
                continue;
            };
            if best.is_none_or(|(_, best_score)| score > best_score) {
                best = Some((cam, score));
            }
        }
        best.map(|(cam, _)| cam)
    }

    fn compatible_mounts(&self, camera_mount: &str) -> HashSet<String> {
        let mut set = HashSet::new();
        let norm = camera_mount.trim().to_ascii_lowercase();
        if norm.is_empty() {
            return set;
        }
        set.insert(norm.clone());
        for mount in &self.mounts {
            if mount.name.trim().to_ascii_lowercase() == norm {
                for compat in &mount.compat {
                    set.insert(compat.trim().to_ascii_lowercase());
                }
            }
        }
        set
    }

    fn match_lens(
        &self,
        metadata: &RawMetadata,
        compatible_mounts: &HashSet<String>,
    ) -> Option<&LensEntry> {
        let raw_name = metadata.image.lens_name.trim();
        let raw_make = metadata.image.lens_make.trim();
        if raw_name.is_empty() {
            return None;
        }

        let query_full = if raw_make.is_empty()
            || raw_name
                .to_ascii_lowercase()
                .starts_with(&raw_make.to_ascii_lowercase())
        {
            raw_name.to_string()
        } else {
            format!("{raw_make} {raw_name}")
        };
        let query_tokens = tokenize_lens_name(&query_full);
        let query_numbers = extract_lens_numbers(&query_full);
        let query_maker = normalize_maker(raw_make);
        let query_lower = raw_name.to_ascii_lowercase();

        let mut best: Option<(&LensEntry, i32)> = None;
        for lens in &self.lenses {
            if lens.distortion.is_empty() && lens.tca.is_empty() && lens.vignetting.is_empty() {
                continue;
            }
            let mount_ok = compatible_mounts.is_empty()
                || lens.mounts.is_empty()
                || lens
                    .mounts
                    .iter()
                    .any(|m| compatible_mounts.contains(&m.trim().to_ascii_lowercase()));

            let lens_full = format!("{} {}", lens.maker, lens.model);
            let lens_lower = lens.model.trim().to_ascii_lowercase();
            let lens_maker = normalize_maker(&lens.maker);

            // Exact model string match wins immediately (preferring matching mount).
            if lens_lower == query_lower || lens_full.trim().eq_ignore_ascii_case(&query_full) {
                let score = if mount_ok { 1000 } else { 850 };
                if best.is_none_or(|(_, b)| score > b) {
                    best = Some((lens, score));
                }
                continue;
            }

            let lens_numbers = extract_lens_numbers(&lens.model);
            // Focal / aperture numbers must not contradict each other if both specify them.
            if !query_numbers.is_empty() && !lens_numbers.is_empty() {
                let matched_nums = query_numbers
                    .iter()
                    .filter(|n| lens_numbers.contains(*n))
                    .count();
                if matched_nums == 0 {
                    continue;
                }
            }

            let lens_tokens = tokenize_lens_name(&lens_full);
            let common_tokens = query_tokens
                .iter()
                .filter(|t| lens_tokens.contains(*t))
                .count();
            if common_tokens < 2 {
                continue;
            }

            let num_matches = query_numbers
                .iter()
                .filter(|n| lens_numbers.contains(*n))
                .count();
            let num_mismatch = lens_numbers
                .iter()
                .filter(|n| !query_numbers.contains(*n))
                .count();

            let mut score = (common_tokens as i32) * 18 + (num_matches as i32) * 28
                - (num_mismatch as i32) * 22;
            if mount_ok {
                score += 20;
            } else {
                score -= 40;
            }
            if !query_maker.is_empty() && lens_maker == query_maker {
                score += 18;
            }
            let extra_tokens = lens_tokens.len().saturating_sub(common_tokens);
            score -= (extra_tokens as i32) * 3;

            // Require a solid confidence floor to avoid applying the wrong lens.
            if score >= 75 && best.is_none_or(|(_, b)| score > b) {
                best = Some((lens, score));
            }
        }

        best.map(|(lens, _)| lens)
    }

    fn parse_xml_into(
        &mut self,
        xml: &str,
        mount_index: &mut HashMap<String, usize>,
        camera_index: &mut HashMap<(String, String), usize>,
        lens_index: &mut HashMap<(String, String), usize>,
    ) -> Result<(), String> {
        let options = roxmltree::ParsingOptions {
            allow_dtd: true,
            ..roxmltree::ParsingOptions::default()
        };
        let doc = roxmltree::Document::parse_with_options(xml, options)
            .map_err(|e| e.to_string())?;
        let root = doc.root_element();
        if !root.has_tag_name("lensdatabase") {
            return Err("root element is not <lensdatabase>".to_string());
        }

        for node in root.children().filter(|n| n.is_element()) {
            match node.tag_name().name() {
                "mount" => {
                    if let Some(entry) = parse_mount(node) {
                        let key = entry.name.to_ascii_lowercase();
                        if let Some(&idx) = mount_index.get(&key) {
                            self.mounts[idx] = entry;
                        } else {
                            let idx = self.mounts.len();
                            self.mounts.push(entry);
                            mount_index.insert(key, idx);
                        }
                    }
                }
                "camera" => {
                    if let Some(entry) = parse_camera(node) {
                        let key = (
                            normalize_maker(&entry.maker),
                            entry.model.to_ascii_lowercase(),
                        );
                        if let Some(&idx) = camera_index.get(&key) {
                            self.cameras[idx] = entry;
                        } else {
                            let idx = self.cameras.len();
                            self.cameras.push(entry);
                            camera_index.insert(key, idx);
                        }
                    }
                }
                "lens" => {
                    if let Some(entry) = parse_lens(node) {
                        let key = (
                            normalize_maker(&entry.maker),
                            entry.model.to_ascii_lowercase(),
                        );
                        if let Some(&idx) = lens_index.get(&key) {
                            self.lenses[idx] = entry;
                        } else {
                            let idx = self.lenses.len();
                            self.lenses.push(entry);
                            lens_index.insert(key, idx);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn rebuild_summaries(&mut self) {
        let mut summaries: Vec<LensProfileSummary> = self
            .lenses
            .iter()
            .filter(|l| !l.distortion.is_empty() || !l.tca.is_empty() || !l.vignetting.is_empty())
            .map(|l| LensProfileSummary {
                id: l.id(),
                label: l.display_label(),
            })
            .collect();
        summaries.sort_by_key(|a| a.label.to_ascii_lowercase());
        self.summaries = summaries;
    }
}

/// Standard Lensfun XML directory search order (later directories override earlier).
pub fn default_search_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/lensfun"),
        PathBuf::from("/usr/share/lensfun/version_1"),
        PathBuf::from("/usr/share/lensfun/version_2"),
        PathBuf::from("/usr/local/share/lensfun"),
        PathBuf::from("/usr/local/share/lensfun/version_1"),
        PathBuf::from("/usr/local/share/lensfun/version_2"),
    ];

    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            dirs.push(parent.join("lensfun"));
        }
    }

    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".local/share"))
        });

    if let Some(base) = data_home {
        dirs.push(base.join("lensfun"));
        dirs.push(base.join("lensfun/updates/version_1"));
        dirs.push(base.join("lensfun/updates/version_2"));
        dirs.push(base.join("lowlab/lensfun"));
    }

    if let Some(override_dir) = env::var_os("LOWLAB_LENSFUN_DIR").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(override_dir));
    }

    dirs
}

fn parse_mount(node: roxmltree::Node<'_, '_>) -> Option<MountEntry> {
    let name = child_text_default(node, "name")?;
    let compat = node
        .children()
        .filter(|n| n.is_element() && n.has_tag_name("compat"))
        .filter_map(|n| n.text().map(|t| t.trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect();
    Some(MountEntry { name, compat })
}

fn parse_camera(node: roxmltree::Node<'_, '_>) -> Option<CameraEntry> {
    let maker = child_text_default(node, "maker")?;
    let model = child_text_default(node, "model")?;
    let mount = child_text_default(node, "mount").unwrap_or_default();
    let cropfactor = child_text_default(node, "cropfactor")
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|c| c.is_finite() && *c > 0.0)
        .unwrap_or(1.0);
    Some(CameraEntry {
        maker,
        model,
        mount,
        cropfactor,
    })
}

fn parse_lens(node: roxmltree::Node<'_, '_>) -> Option<LensEntry> {
    let maker = child_text_default(node, "maker")?;
    let model = child_text_default(node, "model")?;
    let mounts: Vec<String> = node
        .children()
        .filter(|n| n.is_element() && n.has_tag_name("mount"))
        .filter_map(|n| n.text().map(|t| t.trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect();
    let cropfactor = child_text_default(node, "cropfactor")
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|c| c.is_finite() && *c > 0.0)
        .unwrap_or(1.0);
    let aspect_ratio = child_text_default(node, "aspect-ratio")
        .and_then(|s| parse_aspect_ratio(&s))
        .unwrap_or(1.5);
    let (center_x, center_y) = node
        .children()
        .find(|n| n.is_element() && n.has_tag_name("center"))
        .map(|c| {
            (
                attr_f32(c, "x").unwrap_or(0.0),
                attr_f32(c, "y").unwrap_or(0.0),
            )
        })
        .unwrap_or((0.0, 0.0));

    let mut distortion = Vec::new();
    let mut tca = Vec::new();
    let mut vignetting = Vec::new();

    for calib in node
        .children()
        .filter(|n| n.is_element() && n.has_tag_name("calibration"))
    {
        for item in calib.children().filter(|n| n.is_element()) {
            match item.tag_name().name() {
                "distortion" => {
                    if let Some(d) = parse_distortion(item) {
                        distortion.push(d);
                    }
                }
                "tca" => {
                    if let Some(t) = parse_tca(item) {
                        tca.push(t);
                    }
                }
                "vignetting" => {
                    if let Some(v) = parse_vignetting(item) {
                        vignetting.push(v);
                    }
                }
                _ => {}
            }
        }
    }

    Some(LensEntry {
        maker,
        model,
        mounts,
        cropfactor,
        aspect_ratio,
        center_x,
        center_y,
        distortion,
        tca,
        vignetting,
    })
}

fn parse_distortion(node: roxmltree::Node<'_, '_>) -> Option<DistortionCalib> {
    let focal = attr_f32(node, "focal")?;
    let model = match node.attribute("model")?.trim().to_ascii_lowercase().as_str() {
        "poly3" => DistortionModel::Poly3 {
            k1: attr_f32(node, "k1").unwrap_or(0.0),
        },
        "poly5" => DistortionModel::Poly5 {
            k1: attr_f32(node, "k1").unwrap_or(0.0),
            k2: attr_f32(node, "k2").unwrap_or(0.0),
        },
        "ptlens" => DistortionModel::Ptlens {
            a: attr_f32(node, "a").unwrap_or(0.0),
            b: attr_f32(node, "b").unwrap_or(0.0),
            c: attr_f32(node, "c").unwrap_or(0.0),
        },
        "acm" => DistortionModel::Acm {
            k1: attr_f32(node, "k1").unwrap_or(0.0),
            k2: attr_f32(node, "k2").unwrap_or(0.0),
            k3: attr_f32(node, "k3").unwrap_or(0.0),
            k4: attr_f32(node, "k4").unwrap_or(0.0),
            k5: attr_f32(node, "k5").unwrap_or(0.0),
        },
        _ => return None,
    };
    Some(DistortionCalib { focal, model })
}

fn parse_tca(node: roxmltree::Node<'_, '_>) -> Option<TcaCalib> {
    let focal = attr_f32(node, "focal")?;
    let model = match node.attribute("model")?.trim().to_ascii_lowercase().as_str() {
        "linear" => TcaModel::Linear {
            kr: attr_f32(node, "kr").unwrap_or(1.0),
            kb: attr_f32(node, "kb").unwrap_or(1.0),
        },
        "poly3" => TcaModel::Poly3 {
            br: attr_f32(node, "br").unwrap_or(0.0),
            cr: attr_f32(node, "cr").unwrap_or(0.0),
            vr: attr_f32(node, "vr").unwrap_or(1.0),
            bb: attr_f32(node, "bb").unwrap_or(0.0),
            cb: attr_f32(node, "cb").unwrap_or(0.0),
            vb: attr_f32(node, "vb").unwrap_or(1.0),
        },
        "acm" => TcaModel::Acm {
            alpha: [
                attr_f32(node, "alpha0").unwrap_or(1.0),
                attr_f32(node, "alpha1").unwrap_or(0.0),
                attr_f32(node, "alpha2").unwrap_or(0.0),
                attr_f32(node, "alpha3").unwrap_or(0.0),
            ],
            beta: [
                attr_f32(node, "beta0").unwrap_or(1.0),
                attr_f32(node, "beta1").unwrap_or(0.0),
                attr_f32(node, "beta2").unwrap_or(0.0),
                attr_f32(node, "beta3").unwrap_or(0.0),
            ],
        },
        _ => return None,
    };
    Some(TcaCalib { focal, model })
}

fn parse_vignetting(node: roxmltree::Node<'_, '_>) -> Option<VignettingCalib> {
    let model_name = node.attribute("model")?.trim().to_ascii_lowercase();
    if model_name != "pa" {
        return None;
    }
    let focal = attr_f32(node, "focal")?;
    let aperture = attr_f32(node, "aperture")?;
    let distance = attr_f32(node, "distance").unwrap_or(1000.0);
    Some(VignettingCalib {
        focal,
        aperture,
        distance,
        model: VignettingModel::Pa {
            k1: attr_f32(node, "k1").unwrap_or(0.0),
            k2: attr_f32(node, "k2").unwrap_or(0.0),
            k3: attr_f32(node, "k3").unwrap_or(0.0),
        },
    })
}

fn child_text_default(node: roxmltree::Node<'_, '_>, tag: &str) -> Option<String> {
    // Prefer unlocalized element (no `lang` attribute); fall back to `lang="en"`.
    let mut fallback = None;
    for child in node
        .children()
        .filter(|n| n.is_element() && n.has_tag_name(tag))
    {
        let text = child.text().map(str::trim).unwrap_or("");
        if text.is_empty() {
            continue;
        }
        if child.attribute("lang").is_none() {
            return Some(text.to_string());
        }
        if fallback.is_none() && child.attribute("lang") == Some("en") {
            fallback = Some(text.to_string());
        }
    }
    fallback
}

fn attr_f32(node: roxmltree::Node<'_, '_>, name: &str) -> Option<f32> {
    node.attribute(name)?
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
}

fn parse_aspect_ratio(text: &str) -> Option<f32> {
    let trimmed = text.trim();
    if let Some((a, b)) = trimmed.split_once(':') {
        let num = a.trim().parse::<f32>().ok()?;
        let den = b.trim().parse::<f32>().ok()?;
        if num.is_finite() && den.is_finite() && num > 0.0 && den > 0.0 {
            return Some(num / den);
        }
        return None;
    }
    trimmed
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn normalize_maker(maker: &str) -> String {
    let lower = maker.trim().to_ascii_lowercase();
    for known in [
        "nikon",
        "canon",
        "sony",
        "fujifilm",
        "olympus",
        "om digital",
        "panasonic",
        "leica",
        "pentax",
        "ricoh",
        "sigma",
        "tamron",
        "tokina",
        "zeiss",
        "samyang",
        "viltrox",
        "voigtlander",
        "hasselblad",
    ] {
        if lower.contains(known) {
            return known.to_string();
        }
    }
    lower
        .replace("corporation", "")
        .replace("corp.", "")
        .replace("inc.", "")
        .replace("co., ltd.", "")
        .trim()
        .to_string()
}

fn normalize_model_key(model: &str, normalized_maker: &str) -> String {
    let mut lower = model.trim().to_ascii_lowercase();
    if !normalized_maker.is_empty() {
        if let Some(stripped) = lower.strip_prefix(normalized_maker) {
            lower = stripped.trim().to_string();
        }
    }
    lower.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tokenize_lens_name(name: &str) -> HashSet<String> {
    name.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
        .filter(|token| !token.is_empty() && *token != "f" && *token != "mm")
        .map(|token| {
            token
                .trim_end_matches("mm")
                .trim_start_matches('f')
                .to_string()
        })
        .filter(|token| !token.is_empty())
        .collect()
}

fn extract_lens_numbers(name: &str) -> Vec<String> {
    let mut numbers = Vec::new();
    let lower = name.to_ascii_lowercase();
    for raw in lower.split(|c: char| !c.is_ascii_digit() && c != '.') {
        let trimmed = raw.trim_matches('.');
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = trimmed.parse::<f32>() {
            if val.is_finite() && (0.7..=1200.0).contains(&val) {
                let normalized = if (val - val.round()).abs() < 0.01 {
                    format!("{}", val.round() as u32)
                } else {
                    format!("{val:.1}")
                };
                if !numbers.contains(&normalized) {
                    numbers.push(normalized);
                }
            }
        }
    }
    numbers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::loader::ImageMetadata;
    use crate::pipeline::ColorMatrix;

    const SAMPLE_XML: &str = r#"
<lensdatabase version="2">
    <mount>
        <name>Nikon Z</name>
        <compat>Nikon F AF</compat>
    </mount>
    <camera>
        <maker>Nikon Corporation</maker>
        <model>Nikon D7500</model>
        <mount>Nikon F AF</mount>
        <cropfactor>1.5</cropfactor>
    </camera>
    <camera>
        <maker>Nikon Corporation</maker>
        <model>Nikon Z 8</model>
        <mount>Nikon Z</mount>
        <cropfactor>1.0</cropfactor>
    </camera>
    <lens>
        <maker>Nikon</maker>
        <model>AF-S DX Nikkor 35mm f/1.8G</model>
        <mount>Nikon F AF</mount>
        <cropfactor>1.5</cropfactor>
        <aspect-ratio>3:2</aspect-ratio>
        <calibration>
            <distortion model="ptlens" focal="35" a="0.008" b="-0.032" c="0.002"/>
            <tca model="poly3" focal="35" br="0.0001" cr="-0.0002" vr="1.0003" bb="-0.0001" cb="0.0001" vb="0.9997"/>
            <vignetting model="pa" focal="35" aperture="1.8" distance="1000" k1="-1.2" k2="0.4" k3="0.0"/>
            <vignetting model="pa" focal="35" aperture="4.0" distance="1000" k1="-0.3" k2="0.1" k3="0.0"/>
        </calibration>
    </lens>
    <lens>
        <maker>Nikon</maker>
        <model>NIKKOR Z 24-70mm f/4 S</model>
        <mount>Nikon Z</mount>
        <cropfactor>1.0</cropfactor>
        <calibration>
            <distortion model="acm" focal="24" k1="-0.05" k2="0.01" k3="0.0"/>
            <distortion model="acm" focal="70" k1="0.02" k2="0.0" k3="0.0"/>
            <tca model="acm" focal="24" alpha0="1.0002" alpha1="0.0" alpha2="0.0" alpha3="0.0" beta0="0.9998" beta1="0.0" beta2="0.0" beta3="0.0"/>
        </calibration>
    </lens>
</lensdatabase>
"#;

    fn mock_metadata(make: &str, model: &str, lens: &str, focal: f32, aperture: f32) -> RawMetadata {
        RawMetadata {
            image: ImageMetadata {
                make: make.to_string(),
                model: model.to_string(),
                lens_make: "Nikon".to_string(),
                lens_name: lens.to_string(),
                ..ImageMetadata::default()
            },
            sensor_width: 6000,
            sensor_height: 4000,
            camera_wb: [1.0, 1.0, 1.0],
            camera_to_srgb: ColorMatrix::IDENTITY,
            iso_speed: 100,
            shutter: 0.01,
            aperture,
            focal_len: focal,
            focal_len_35mm_equiv: None,
            focus_distance: None,
            is_hdr_float: false,
            sensor_clip: [1.0, 1.0, 1.0],
            gps: None,
        }
    }

    #[test]
    fn parses_xml_and_auto_matches_camera_and_lens() {
        let db = LensDatabase::from_xml_slices(&[SAMPLE_XML]).unwrap();
        assert_eq!(db.lens_count(), 2);
        assert_eq!(db.summaries().len(), 2);

        let meta = mock_metadata("NIKON CORPORATION", "NIKON D7500", "AF-S DX Nikkor 35mm f/1.8G", 35.0, 2.8);
        let resolved = db.resolve_for_shot(&meta, None).unwrap();
        assert!(resolved.label.contains("35mm"));
        assert!((resolved.camera_cropfactor - 1.5).abs() < 1e-4);
        assert!((resolved.lens_cropfactor - 1.5).abs() < 1e-4);
        assert!(resolved.distortion.is_some());
        assert!(resolved.tca.is_some());
        assert!(resolved.vignetting.is_some());
    }

    #[test]
    fn supports_manual_override_and_acm_interpolation() {
        let db = LensDatabase::from_xml_slices(&[SAMPLE_XML]).unwrap();
        let meta = mock_metadata("Nikon", "Z 8", "Unknown Lens", 47.0, 4.0);
        assert!(db.resolve_for_shot(&meta, None).is_none());

        let override_id = LensProfileId {
            maker: "Nikon".to_string(),
            model: "NIKKOR Z 24-70mm f/4 S".to_string(),
        };
        let resolved = db.resolve_for_shot(&meta, Some(&override_id)).unwrap();
        assert!((resolved.camera_cropfactor - 1.0).abs() < 1e-4);
        match resolved.distortion {
            Some(DistortionModel::Acm { k1, .. }) => assert!((k1 - (-0.015)).abs() < 1e-4),
            other => panic!("expected interpolated ACM distortion, got {other:?}"),
        }
    }

    #[test]
    fn parses_aspect_ratio_formats() {
        assert_eq!(parse_aspect_ratio("3:2"), Some(1.5));
        assert_eq!(parse_aspect_ratio("1.3333"), Some(1.3333));
        assert_eq!(parse_aspect_ratio("0:2"), None);
    }

    #[test]
    fn bundled_database_loads_and_supports_extra_directory_override() {
        let db = LensDatabase::load_default();
        assert!(
            db.bundled_lens_count() > 1000,
            "expected >1000 bundled lenses, got {}",
            db.bundled_lens_count()
        );
        assert!(db.lens_count() >= db.bundled_lens_count());
        assert_eq!(db.extra_dir_files_loaded(), 0);

        let meta = mock_metadata(
            "NIKON CORPORATION",
            "NIKON D7500",
            "AF-S DX Nikkor 35mm f/1.8G",
            35.0,
            2.8,
        );
        let matched = db.resolve_for_shot(&meta, None);
        assert!(matched.is_some(), "expected bundled DB to match Nikon 35mm f/1.8G");

        // Extra directory loads custom XML on top of bundled profiles.
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let extra_dir = std::env::temp_dir().join(format!("lowlab-lensfun-extra-{suffix}"));
        fs::create_dir_all(&extra_dir).unwrap();
        let custom_xml = r#"
<lensdatabase version="2">
    <lens>
        <maker>CustomLab</maker>
        <model>CustomLab 42mm f/1.4 Test</model>
        <cropfactor>1.0</cropfactor>
        <calibration>
            <distortion model="poly3" focal="42" k1="-0.03"/>
        </calibration>
    </lens>
</lensdatabase>
"#;
        fs::write(extra_dir.join("custom.xml"), custom_xml).unwrap();

        let with_extra = LensDatabase::load_with_extra_dir(Some(&extra_dir));
        assert_eq!(with_extra.extra_dir_files_loaded(), 1);
        let override_id = LensProfileId {
            maker: "CustomLab".to_string(),
            model: "CustomLab 42mm f/1.4 Test".to_string(),
        };
        let resolved = with_extra
            .resolve_for_shot(&meta, Some(&override_id))
            .unwrap();
        assert!(resolved.distortion.is_some());

        let _ = fs::remove_dir_all(extra_dir);
    }
}
