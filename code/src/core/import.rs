//! Import execution: pure planning plus a background thread that copies or
//! moves files into the destination.
//!
//! Planning is a pure function (unit-tested): it resolves the destination
//! folder and pairs each selected file with its target path, skipping
//! missing sources and name collisions up front. Running applies the plan
//! with `std::fs` on a dedicated thread — copy/move latencies must never
//! sit in the egui loop — and reports progress through a channel the UI
//! drains per frame (never blocking, latest state wins).
//!
//! Overwrites never happen: collisions are skipped at plan time and
//! re-checked per file before the transfer (paths can change between
//! planning and execution).

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;
use std::thread;

use crate::core::fingerprint::{self, ContentFingerprint};
use crate::core::loader;
use crate::core::sidecar;

/// Whether the import copies or moves its files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImportMode {
    #[default]
    Move,
    Copy,
}

/// Where and how the selected files should be imported.
#[derive(Clone, Debug)]
pub struct ImportSettings {
    /// Configured Library root containing the selected destination.
    pub library_root: PathBuf,
    /// Existing folder selected beneath `library_root`.
    pub dest_root: PathBuf,
    /// Optional subfolder, created on import when missing.
    pub subfolder: Option<String>,
    pub mode: ImportMode,
    /// Skip files whose partial content fingerprint already exists in the
    /// Library Index (or earlier in the same import batch).
    pub skip_duplicates: bool,
}

impl ImportSettings {
    /// The folder all files land in: the selected existing destination,
    /// plus one optional new child. Reject traversal at this core boundary.
    pub fn destination_folder(&self) -> Result<PathBuf, &'static str> {
        if !self.dest_root.starts_with(&self.library_root) {
            return Err("destination folder must be inside the selected Library root");
        }
        match self
            .subfolder
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(subfolder) if is_safe_subfolder(subfolder) => Ok(self.dest_root.join(subfolder)),
            Some(_) => Err("new subfolder must be one relative folder name"),
            None => Ok(self.dest_root.clone()),
        }
    }
}

/// True when `name` is one ordinary relative path component, not a path or
/// traversal instruction. Reject both separators for consistent behavior
/// across platforms.
pub fn is_safe_subfolder(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && matches!(
            Path::new(name).components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(_)]
        )
}

/// A prepared import: `(source, destination)` pairs plus the selections
/// that will not be imported and why (shown in the summary).
#[derive(Debug)]
pub struct ImportPlan {
    pub jobs: Vec<ImportJob>,
    pub skipped: Vec<(PathBuf, &'static str)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportJob {
    pub source: PathBuf,
    pub target: PathBuf,
    pub sidecar: Option<(PathBuf, PathBuf)>,
}

/// Pairs every selected file with its destination path. `settings`
/// contribute the destination folder; the file name is kept as-is. A
/// source that no longer exists, or a file that already exists at the
/// destination, is skipped.
pub fn plan_import(selected: &[PathBuf], settings: &ImportSettings) -> ImportPlan {
    let destination_folder = match settings.destination_folder() {
        Ok(folder) => folder,
        Err(reason) => {
            return ImportPlan {
                jobs: Vec::new(),
                skipped: selected
                    .iter()
                    .cloned()
                    .map(|path| (path, reason))
                    .collect(),
            };
        }
    };
    let mut jobs = Vec::new();
    let mut skipped = Vec::new();
    for source in selected {
        let Some(file_name) = source.file_name() else {
            skipped.push((source.clone(), "no file name"));
            continue;
        };
        if !source.is_file() {
            skipped.push((source.clone(), "missing on disk"));
            continue;
        }
        let target = destination_folder.join(file_name);
        let source_sidecar =
            loader::is_importable_image(source).then(|| sidecar::sidecar_path(source));
        let sidecar_pair =
            source_sidecar
                .filter(|sidecar| sidecar.is_file())
                .map(|source_sidecar| {
                    let target_sidecar = sidecar::sidecar_path(&target);
                    (source_sidecar, target_sidecar)
                });
        let target_sidecar_exists = sidecar::sidecar_path(&target).exists();
        if target.exists() || target_sidecar_exists {
            skipped.push((source.clone(), "already exists at the destination"));
            continue;
        }
        jobs.push(ImportJob {
            source: source.clone(),
            target,
            sidecar: sidecar_pair,
        });
    }
    ImportPlan { jobs, skipped }
}

/// Live updates from the import thread. `Progress` arrives per file,
/// `Finished` exactly once, last.
#[derive(Debug)]
pub enum ImportUpdate {
    Progress {
        done: usize,
        total: usize,
        file: String,
    },
    Finished {
        imported: usize,
        skipped: usize,
        failed: usize,
        /// The folder the files landed in (for the summary line).
        destination: Option<PathBuf>,
        /// Destination paths of files transferred successfully (excludes
        /// skipped, failed, and paired `.lowlab` sidecar files).
        imported_paths: Vec<PathBuf>,
    },
}

/// Handle to a running import: the update channel plus the (detached)
/// thread. Drained per frame; never joined while running (dropping the
/// handle lets the thread finish on its own; sends are ignored errors).
pub struct ImportHandle {
    updates: mpsc::Receiver<ImportUpdate>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ImportHandle {
    /// Non-blocking drain of all pending updates (called once per frame).
    pub fn drain_updates(&self) -> Vec<ImportUpdate> {
        let mut updates = Vec::new();
        while let Ok(update) = self.updates.try_recv() {
            updates.push(update);
        }
        updates
    }

    /// True once the import thread has exited — without a `Finished`
    /// update, only possible if it died unexpectedly. The UI uses this to
    /// give up on crashed imports instead of spinning forever.
    pub fn is_finished(&self) -> bool {
        self.thread
            .as_ref()
            .map(|thread| thread.is_finished())
            .unwrap_or(true)
    }
}

/// Formats a one-line import completion summary for the footer and Import
/// workspace status bar.
pub fn summarize_import(
    imported: usize,
    skipped: usize,
    failed: usize,
    destination: Option<&Path>,
) -> String {
    let noun = if imported == 1 { "file" } else { "files" };
    let mut text = format!("Imported {imported} {noun}");
    if let Some(destination) = destination {
        text.push_str(&format!(" to {}", destination.display()));
    }
    for (what, count) in [("skipped", skipped), ("failed", failed)] {
        if count > 0 {
            text.push_str(&format!(" — {count} {what}"));
        }
    }
    text
}

/// Starts the import on a background thread. Fails only when the thread
/// cannot be spawned (the caller shows the error instead of running).
#[allow(dead_code)]
pub fn run_import(plan: ImportPlan, settings: ImportSettings) -> Result<ImportHandle, io::Error> {
    run_import_with_wake(plan, settings, || {})
}

/// Starts the import on a background thread and invokes `on_update` after
/// every progress or completion message so the UI wakes without polling spin.
#[allow(dead_code)]
pub fn run_import_with_wake<F>(
    plan: ImportPlan,
    settings: ImportSettings,
    on_update: F,
) -> Result<ImportHandle, io::Error>
where
    F: Fn() + Send + 'static,
{
    run_import_with_wake_and_fingerprints(plan, settings, None, on_update)
}

/// Starts the import on a background thread with an optional snapshot of
/// indexed Library fingerprints used to skip cross-folder duplicates when
/// `settings.skip_duplicates` is enabled.
pub fn run_import_with_wake_and_fingerprints<F>(
    plan: ImportPlan,
    settings: ImportSettings,
    known_fingerprints: Option<HashSet<ContentFingerprint>>,
    on_update: F,
) -> Result<ImportHandle, io::Error>
where
    F: Fn() + Send + 'static,
{
    settings
        .destination_folder()
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    let (updates_tx, updates_rx) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("lowlab-import".to_string())
        .spawn(move || {
            execute_import(plan, settings, known_fingerprints, updates_tx, on_update);
        })?;
    Ok(ImportHandle {
        updates: updates_rx,
        thread: Some(thread),
    })
}

fn execute_import<F>(
    plan: ImportPlan,
    settings: ImportSettings,
    known_fingerprints: Option<HashSet<ContentFingerprint>>,
    updates: mpsc::Sender<ImportUpdate>,
    on_update: F,
) where
    F: Fn(),
{
    let total = plan.jobs.len();
    let finish = |imported: usize,
                  skipped: usize,
                  failed: usize,
                  destination: Option<PathBuf>,
                  imported_paths: Vec<PathBuf>| {
        // Send failure means the UI stopped listening (dialog/app closed);
        // the remaining work is still useful, so keep going.
        let _ = updates.send(ImportUpdate::Finished {
            imported,
            skipped,
            failed,
            destination,
            imported_paths,
        });
        on_update();
    };

    // The subfolder may not exist yet; create the full chain in one call.
    let destination_folder = match settings.destination_folder() {
        Ok(folder) => folder,
        Err(error) => {
            eprintln!("[lowlab] invalid import destination: {error}");
            return finish(0, plan.skipped.len(), plan.jobs.len(), None, Vec::new());
        }
    };
    if let Err(error) = fs::create_dir_all(&destination_folder) {
        eprintln!(
            "[lowlab] import destination {} unusable: {error}",
            destination_folder.display()
        );
        return finish(0, plan.skipped.len(), total, None, Vec::new());
    }

    let mut imported = 0usize;
    let mut skipped = plan.skipped.len();
    let mut failed = 0usize;
    let mut imported_paths = Vec::with_capacity(total);
    let mut seen_fingerprints = if settings.skip_duplicates {
        known_fingerprints
    } else {
        None
    };

    for (index, job) in plan.jobs.into_iter().enumerate() {
        // Re-check the collision window between planning and execution.
        if job.target.exists() || sidecar::sidecar_path(&job.target).exists() {
            skipped += 1;
            send_progress(&updates, index, total, &job.source, &on_update);
            continue;
        }
        let source_fp = if let Some(seen) = seen_fingerprints.as_ref() {
            match fingerprint::compute_partial_fingerprint(&job.source) {
                Ok(fp) if seen.contains(&fp) => {
                    skipped += 1;
                    send_progress(&updates, index, total, &job.source, &on_update);
                    continue;
                }
                Ok(fp) => Some(fp),
                Err(_) => None,
            }
        } else {
            None
        };
        let result = transfer_job(&job, settings.mode);
        match result {
            Ok(()) => {
                if let (Some(seen), Some(fp)) = (seen_fingerprints.as_mut(), source_fp) {
                    seen.insert(fp);
                }
                imported += 1;
                imported_paths.push(job.target);
            }
            Err(error) => {
                failed += 1;
                eprintln!(
                    "[lowlab] failed to import {}: {error}",
                    job.source.display()
                );
            }
        }
        send_progress(&updates, index, total, &job.source, &on_update);
    }

    finish(
        imported,
        skipped,
        failed,
        Some(destination_folder),
        imported_paths,
    );
}

fn transfer_job(job: &ImportJob, mode: ImportMode) -> io::Result<()> {
    if job.target.exists()
        || job
            .sidecar
            .as_ref()
            .is_some_and(|(_, target)| target.exists())
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "image or sidecar already exists at destination",
        ));
    }
    match mode {
        ImportMode::Copy => copy_job(job),
        ImportMode::Move => move_job(job),
    }
}

fn copy_job(job: &ImportJob) -> io::Result<()> {
    copy_new(&job.source, &job.target)?;
    if let Some((source_sidecar, target_sidecar)) = &job.sidecar {
        if let Err(error) = copy_new(source_sidecar, target_sidecar) {
            remove_if_present(&job.target);
            return Err(error);
        }
    }
    Ok(())
}

fn move_job(job: &ImportJob) -> io::Result<()> {
    match fs::hard_link(&job.source, &job.target) {
        Ok(()) => {
            if let Some((source_sidecar, target_sidecar)) = &job.sidecar {
                if let Err(error) = fs::hard_link(source_sidecar, target_sidecar) {
                    remove_if_present(&job.target);
                    if error.kind() == io::ErrorKind::AlreadyExists {
                        return Err(error);
                    }
                    return move_via_copy(job);
                }
            }
            remove_move_sources(job);
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(error),
        // Cross-device moves and filesystems without hard-link support use
        // create-new copies. Sources are removed only after both copies work.
        Err(_) => move_via_copy(job),
    }
}

fn move_via_copy(job: &ImportJob) -> io::Result<()> {
    copy_job(job)?;
    remove_move_sources(job);
    Ok(())
}

fn remove_move_sources(job: &ImportJob) {
    if let Err(error) = fs::remove_file(&job.source) {
        eprintln!(
            "[lowlab] imported {} but could not remove the source: {error}",
            job.source.display()
        );
        return;
    }
    if let Some((source_sidecar, _)) = &job.sidecar {
        if let Err(error) = fs::remove_file(source_sidecar) {
            eprintln!(
                "[lowlab] imported sidecar for {} but could not remove its source: {error}",
                job.source.display()
            );
        }
    }
}

fn copy_new(source: &Path, target: &Path) -> io::Result<()> {
    let mut input = fs::File::open(source)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    let result = io::copy(&mut input, &mut output)
        .and_then(|_| output.flush())
        .and_then(|_| output.sync_all());
    if let Err(error) = result {
        drop(output);
        remove_if_present(target);
        return Err(error);
    }
    drop(output);
    let permissions = match fs::metadata(source) {
        Ok(metadata) => metadata.permissions(),
        Err(error) => {
            remove_if_present(target);
            return Err(error);
        }
    };
    if let Err(error) = fs::set_permissions(target, permissions) {
        remove_if_present(target);
        return Err(error);
    }
    Ok(())
}

fn remove_if_present(path: &Path) {
    if let Err(error) = fs::remove_file(path) {
        if error.kind() != io::ErrorKind::NotFound {
            eprintln!(
                "[lowlab] could not remove partial import {}: {error}",
                path.display()
            );
        }
    }
}

fn send_progress<F>(
    updates: &mpsc::Sender<ImportUpdate>,
    index: usize,
    total: usize,
    source: &Path,
    on_update: &F,
) where
    F: Fn(),
{
    let _ = updates.send(ImportUpdate::Progress {
        done: index + 1,
        total,
        file: source
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| source.display().to_string()),
    });
    on_update();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lowlab-import-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|error| panic!("test setup failed: {error}"));
        dir
    }

    fn touch(path: &Path) {
        fs::write(path, b"lowlab").unwrap_or_else(|error| panic!("test setup failed: {error}"));
    }

    #[test]
    fn default_import_mode_moves_files() {
        assert_eq!(ImportMode::default(), ImportMode::Move);
    }

    #[test]
    fn destination_folder_joins_subfolders() {
        let settings = ImportSettings {
            library_root: PathBuf::from("/photos"),
            dest_root: PathBuf::from("/photos"),
            subfolder: Some("2026-10-10".to_string()),
            mode: ImportMode::Copy,
            skip_duplicates: false,
        };
        assert_eq!(
            settings.destination_folder().unwrap(),
            PathBuf::from("/photos/2026-10-10")
        );

        let nested_existing = ImportSettings {
            library_root: PathBuf::from("/photos"),
            dest_root: PathBuf::from("/photos/2025/wedding"),
            subfolder: Some("selected-child".to_string()),
            mode: ImportMode::Move,
            skip_duplicates: false,
        };
        assert_eq!(
            nested_existing.destination_folder().unwrap(),
            PathBuf::from("/photos/2025/wedding/selected-child")
        );

        let without = ImportSettings {
            library_root: PathBuf::from("/photos"),
            dest_root: PathBuf::from("/photos"),
            subfolder: None,
            mode: ImportMode::Move,
            skip_duplicates: false,
        };
        assert_eq!(
            without.destination_folder().unwrap(),
            PathBuf::from("/photos")
        );

        let blank = ImportSettings {
            library_root: PathBuf::from("/photos"),
            dest_root: PathBuf::from("/photos"),
            subfolder: Some("   ".to_string()),
            mode: ImportMode::Copy,
            skip_duplicates: false,
        };
        assert_eq!(
            blank.destination_folder().unwrap(),
            PathBuf::from("/photos")
        );
    }

    #[test]
    fn rejects_destination_traversal_and_path_separators() {
        for name in [
            "..",
            ".",
            "../outside",
            "/absolute",
            "nested/child",
            "nested\\child",
        ] {
            assert!(!is_safe_subfolder(name), "accepted unsafe name {name:?}");
            let settings = ImportSettings {
                library_root: PathBuf::from("/photos"),
                dest_root: PathBuf::from("/photos"),
                subfolder: Some(name.to_string()),
                mode: ImportMode::Move,
                skip_duplicates: false,
            };
            assert!(settings.destination_folder().is_err());
        }
        assert!(is_safe_subfolder("2026-10-10"));
        assert!(is_safe_subfolder(".archive"));

        let outside_root = ImportSettings {
            library_root: PathBuf::from("/photos"),
            dest_root: PathBuf::from("/outside"),
            subfolder: None,
            mode: ImportMode::Move,
            skip_duplicates: false,
        };
        assert!(outside_root.destination_folder().is_err());

        let invalid_plan = plan_import(
            &[PathBuf::from("/source/photo.nef")],
            &ImportSettings {
                library_root: PathBuf::from("/photos"),
                dest_root: PathBuf::from("/photos"),
                subfolder: Some("../outside".to_string()),
                mode: ImportMode::Move,
                skip_duplicates: false,
            },
        );
        assert!(invalid_plan.jobs.is_empty());
        assert_eq!(invalid_plan.skipped.len(), 1);
    }

    #[test]
    fn planning_pairs_targets_and_skips_collisions_and_missing_sources() {
        let source_dir = temp_dir("plan-src");
        let dest_root = temp_dir("plan-dst");
        let a = source_dir.join("a.nef");
        let b = source_dir.join("b.jpg");
        let gone = source_dir.join("gone.nef");
        touch(&a);
        touch(&b);
        // Collision: a file with the target name already exists — inside
        // the subfolder the import goes to.
        fs::create_dir_all(dest_root.join("shoot")).unwrap();
        touch(&dest_root.join("shoot/b.jpg"));

        let settings = ImportSettings {
            library_root: dest_root.clone(),
            dest_root: dest_root.clone(),
            subfolder: Some("shoot".to_string()),
            mode: ImportMode::Copy,
            skip_duplicates: false,
        };
        let selected = vec![a.clone(), b.clone(), gone.clone()];
        let plan = plan_import(&selected, &settings);

        assert_eq!(
            plan.jobs,
            vec![ImportJob {
                source: a.clone(),
                target: dest_root.join("shoot").join("a.nef"),
                sidecar: None,
            }],
            "existing file goes to root/subfolder, collision skipped"
        );
        assert_eq!(plan.skipped.len(), 2);
        assert!(plan.skipped.iter().any(|(path, _)| path == &b));
        assert!(plan
            .skipped
            .iter()
            .any(|(path, reason)| path == &gone && !reason.is_empty()));
        assert_eq!(plan.jobs.first().map(|job| &job.source), Some(&a));

        let _ = fs::remove_dir_all(&source_dir);
        let _ = fs::remove_dir_all(&dest_root);
    }

    #[test]
    fn running_a_copy_import_writes_files() {
        let source_dir = temp_dir("run-src");
        let dest_root = temp_dir("run-dst");
        let a = source_dir.join("a.nef");
        let b = source_dir.join("b.jpg");
        touch(&a);
        touch(&b);

        let settings = ImportSettings {
            library_root: dest_root.clone(),
            dest_root: dest_root.clone(),
            subfolder: Some("new-sub".to_string()),
            mode: ImportMode::Copy,
            skip_duplicates: false,
        };
        let plan = plan_import(&[a, b], &settings);
        assert_eq!(plan.jobs.len(), 2);

        let handle = run_import(plan, settings).unwrap();
        // Drain until Finished; the import is a couple of file copies, but
        // wait bounded so a hang fails the test instead of the CI machine.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut finished = None;
        while finished.is_none() {
            for update in handle.drain_updates() {
                if let ImportUpdate::Finished { .. } = update {
                    finished = Some(update);
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "import did not finish in time"
            );
        }
        match finished {
            Some(ImportUpdate::Finished {
                imported,
                skipped,
                failed,
                destination,
                imported_paths,
            }) => {
                assert_eq!((imported, skipped, failed), (2, 0, 0));
                assert_eq!(destination, Some(dest_root.join("new-sub")));
                assert_eq!(
                    imported_paths,
                    vec![
                        dest_root.join("new-sub/a.nef"),
                        dest_root.join("new-sub/b.jpg"),
                    ]
                );
            }
            _ => unreachable!("checked Some above"),
        }
        assert!(dest_root.join("new-sub/a.nef").exists());
        assert!(dest_root.join("new-sub/b.jpg").exists());

        let _ = fs::remove_dir_all(&source_dir);
        let _ = fs::remove_dir_all(&dest_root);
    }

    #[test]
    fn running_a_move_import_removes_sources() {
        let source_dir = temp_dir("move-src");
        let dest_root = temp_dir("move-dst");
        let a = source_dir.join("a.nef");
        touch(&a);

        let settings = ImportSettings {
            library_root: dest_root.clone(),
            dest_root: dest_root.clone(),
            subfolder: None,
            mode: ImportMode::Move,
            skip_duplicates: false,
        };
        let plan = plan_import(std::slice::from_ref(&a), &settings);
        let handle = run_import(plan, settings).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if handle
                .drain_updates()
                .iter()
                .any(|update| matches!(update, ImportUpdate::Finished { .. }))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "import did not finish in time"
            );
        }
        assert!(!a.exists(), "moved file must be gone from the source");
        assert!(dest_root.join("a.nef").exists());

        let _ = fs::remove_dir_all(&source_dir);
        let _ = fs::remove_dir_all(&dest_root);
    }

    #[test]
    fn copy_and_move_keep_image_sidecars_paired() {
        let source_dir = temp_dir("pair-src");
        let copy_root = temp_dir("pair-copy");
        let move_root = temp_dir("pair-move");
        let source = source_dir.join("frame.JPG");
        let source_sidecar = sidecar::sidecar_path(&source);
        touch(&source);
        fs::write(&source_sidecar, b"ratings and edits")
            .unwrap_or_else(|error| panic!("test setup failed: {error}"));

        let copy_transfer = ImportJob {
            source: source.clone(),
            target: copy_root.join("frame.JPG"),
            sidecar: Some((
                source_sidecar.clone(),
                sidecar::sidecar_path(&copy_root.join("frame.JPG")),
            )),
        };
        copy_job(&copy_transfer).unwrap();
        assert!(source.exists());
        assert_eq!(fs::read(&copy_transfer.target).unwrap(), b"lowlab");
        assert_eq!(
            fs::read(&copy_transfer.sidecar.as_ref().unwrap().1).unwrap(),
            b"ratings and edits"
        );

        let move_transfer = ImportJob {
            source: source.clone(),
            target: move_root.join("frame.JPG"),
            sidecar: Some((
                source_sidecar.clone(),
                sidecar::sidecar_path(&move_root.join("frame.JPG")),
            )),
        };
        move_job(&move_transfer).unwrap();
        assert!(!source.exists());
        assert!(!source_sidecar.exists());
        assert!(move_transfer.target.exists());
        assert!(move_transfer.sidecar.as_ref().unwrap().1.exists());

        let _ = fs::remove_dir_all(source_dir);
        let _ = fs::remove_dir_all(copy_root);
        let _ = fs::remove_dir_all(move_root);
    }

    #[test]
    fn a_sidecar_collision_skips_the_image_as_a_pair() {
        let source_dir = temp_dir("pair-collision-src");
        let destination = temp_dir("pair-collision-dst");
        let source = source_dir.join("frame.nef");
        let target = destination.join("frame.nef");
        touch(&source);
        touch(&sidecar::sidecar_path(&source));
        touch(&sidecar::sidecar_path(&target));
        let plan = plan_import(
            std::slice::from_ref(&source),
            &ImportSettings {
                library_root: destination.clone(),
                dest_root: destination.clone(),
                subfolder: None,
                mode: ImportMode::Copy,
                skip_duplicates: false,
            },
        );
        assert!(plan.jobs.is_empty());
        assert_eq!(plan.skipped.len(), 1);
        assert!(source.exists());
        assert!(!target.exists());
        let _ = fs::remove_dir_all(source_dir);
        let _ = fs::remove_dir_all(destination);
    }

    #[test]
    fn failed_sidecar_transfer_leaves_the_source_image_and_no_partial_target() {
        let source_dir = temp_dir("pair-failure-src");
        let destination = temp_dir("pair-failure-dst");
        let source = source_dir.join("frame.jpg");
        let target = destination.join("frame.jpg");
        let source_sidecar = sidecar::sidecar_path(&source);
        touch(&source);
        fs::create_dir(&source_sidecar)
            .unwrap_or_else(|error| panic!("test setup failed: {error}"));
        let job = ImportJob {
            source: source.clone(),
            target: target.clone(),
            sidecar: Some((source_sidecar.clone(), sidecar::sidecar_path(&target))),
        };

        assert!(transfer_job(&job, ImportMode::Move).is_err());
        assert!(source.is_file());
        assert!(source_sidecar.is_dir());
        assert!(!target.exists());
        assert!(!sidecar::sidecar_path(&target).exists());

        let _ = fs::remove_dir_all(source_dir);
        let _ = fs::remove_dir_all(destination);
    }

    #[test]
    fn cross_device_move_fallback_copies_the_pair_before_removing_sources() {
        let source_dir = temp_dir("pair-xdev-src");
        let destination = temp_dir("pair-xdev-dst");
        let source = source_dir.join("frame.nef");
        let source_sidecar = sidecar::sidecar_path(&source);
        touch(&source);
        fs::write(&source_sidecar, b"edit data")
            .unwrap_or_else(|error| panic!("test setup failed: {error}"));
        let target = destination.join("frame.nef");
        let job = ImportJob {
            source: source.clone(),
            target: target.clone(),
            sidecar: Some((source_sidecar.clone(), sidecar::sidecar_path(&target))),
        };

        move_via_copy(&job).unwrap();
        assert!(!source.exists());
        assert!(!source_sidecar.exists());
        assert_eq!(fs::read(&target).unwrap(), b"lowlab");
        assert_eq!(
            fs::read(job.sidecar.as_ref().unwrap().1.clone()).unwrap(),
            b"edit data"
        );

        let _ = fs::remove_dir_all(source_dir);
        let _ = fs::remove_dir_all(destination);
    }

    #[test]
    fn imported_paths_record_only_succeeded_images_not_skipped_or_sidecars() {
        let source_dir = temp_dir("paths-src");
        let dest_root = temp_dir("paths-dst");
        let ok_file = source_dir.join("ok.nef");
        let skipped_file = source_dir.join("exists.jpg");
        let missing_file = source_dir.join("missing.nef");
        touch(&ok_file);
        touch(&sidecar::sidecar_path(&ok_file));
        touch(&skipped_file);
        touch(&dest_root.join("exists.jpg"));

        let settings = ImportSettings {
            library_root: dest_root.clone(),
            dest_root: dest_root.clone(),
            subfolder: None,
            mode: ImportMode::Copy,
            skip_duplicates: false,
        };
        let plan = plan_import(&[ok_file, skipped_file, missing_file], &settings);
        let handle = run_import(plan, settings).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut finished = None;
        while finished.is_none() {
            for update in handle.drain_updates() {
                if let ImportUpdate::Finished { .. } = update {
                    finished = Some(update);
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "import did not finish in time"
            );
        }
        match finished {
            Some(ImportUpdate::Finished {
                imported,
                skipped,
                failed,
                imported_paths,
                ..
            }) => {
                assert_eq!((imported, skipped, failed), (1, 2, 0));
                assert_eq!(imported_paths, vec![dest_root.join("ok.nef")]);
            }
            _ => unreachable!("checked Some above"),
        }
        assert!(sidecar::sidecar_path(&dest_root.join("ok.nef")).exists());

        let _ = fs::remove_dir_all(&source_dir);
        let _ = fs::remove_dir_all(&dest_root);
    }

    #[test]
    fn summarize_import_formats_counts_and_destination() {
        assert_eq!(
            summarize_import(1, 0, 0, Some(Path::new("/photos/day1"))),
            "Imported 1 file to /photos/day1"
        );
        assert_eq!(
            summarize_import(4, 2, 1, Some(Path::new("/photos/day1"))),
            "Imported 4 files to /photos/day1 — 2 skipped — 1 failed"
        );
        assert_eq!(summarize_import(0, 3, 0, None), "Imported 0 files — 3 skipped");
    }

    #[test]
    fn run_import_with_wake_notifies_on_progress_and_finish() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let source_dir = temp_dir("wake-src");
        let dest_root = temp_dir("wake-dst");
        let a = source_dir.join("a.nef");
        touch(&a);

        let settings = ImportSettings {
            library_root: dest_root.clone(),
            dest_root: dest_root.clone(),
            subfolder: None,
            mode: ImportMode::Copy,
            skip_duplicates: false,
        };
        let plan = plan_import(std::slice::from_ref(&a), &settings);
        let wakes = Arc::new(AtomicUsize::new(0));
        let wake_counter = Arc::clone(&wakes);
        let handle = run_import_with_wake(plan, settings, move || {
            wake_counter.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if handle
                .drain_updates()
                .iter()
                .any(|update| matches!(update, ImportUpdate::Finished { .. }))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "import did not finish in time"
            );
        }
        assert!(wakes.load(Ordering::SeqCst) >= 2);

        let _ = fs::remove_dir_all(&source_dir);
        let _ = fs::remove_dir_all(&dest_root);
    }

    #[test]
    fn duplicate_fingerprints_are_skipped_by_default_and_overridable() {
        let source_dir = temp_dir("dup-src");
        let dest_root = temp_dir("dup-dst");
        let already = source_dir.join("already.nef");
        let fresh_a = source_dir.join("fresh_a.nef");
        let fresh_b_same_content = source_dir.join("fresh_b.nef");
        fs::write(&already, b"existing-library-raw-bytes").unwrap();
        fs::write(&fresh_a, b"brand-new-photo-bytes").unwrap();
        fs::write(&fresh_b_same_content, b"brand-new-photo-bytes").unwrap();

        let existing_fp = fingerprint::compute_partial_fingerprint(&already).unwrap();
        let mut known = HashSet::new();
        known.insert(existing_fp);

        // With skip_duplicates = true: skips `already` (in Library) AND
        // `fresh_b` (intra-batch duplicate of `fresh_a`).
        let settings = ImportSettings {
            library_root: dest_root.clone(),
            dest_root: dest_root.clone(),
            subfolder: None,
            mode: ImportMode::Copy,
            skip_duplicates: true,
        };
        let plan = plan_import(
            &[already.clone(), fresh_a.clone(), fresh_b_same_content.clone()],
            &settings,
        );
        let handle =
            run_import_with_wake_and_fingerprints(plan, settings, Some(known.clone()), || {})
                .unwrap();
        let mut finished = None;
        while finished.is_none() {
            for upd in handle.drain_updates() {
                if let ImportUpdate::Finished {
                    imported, skipped, failed, ..
                } = upd
                {
                    finished = Some((imported, skipped, failed));
                }
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(finished, Some((1, 2, 0)));
        assert!(dest_root.join("fresh_a.nef").is_file());
        assert!(!dest_root.join("already.nef").is_file());
        assert!(!dest_root.join("fresh_b.nef").is_file());

        // With skip_duplicates = false: allows importing `already` into a new subfolder.
        let override_settings = ImportSettings {
            library_root: dest_root.clone(),
            dest_root: dest_root.clone(),
            subfolder: Some("override".to_string()),
            mode: ImportMode::Copy,
            skip_duplicates: false,
        };
        let plan2 = plan_import(std::slice::from_ref(&already), &override_settings);
        let handle2 =
            run_import_with_wake_and_fingerprints(plan2, override_settings, Some(known), || {})
                .unwrap();
        let mut finished2 = None;
        while finished2.is_none() {
            for upd in handle2.drain_updates() {
                if let ImportUpdate::Finished {
                    imported, skipped, failed, ..
                } = upd
                {
                    finished2 = Some((imported, skipped, failed));
                }
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(finished2, Some((1, 0, 0)));
        assert!(dest_root.join("override/already.nef").is_file());

        let _ = fs::remove_dir_all(&source_dir);
        let _ = fs::remove_dir_all(&dest_root);
    }
}
