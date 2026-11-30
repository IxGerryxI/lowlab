//! Live root-folder watching.
//!
//! The sidebar re-scans every expanded folder on each repaint, so watching
//! only needs to *cause* repaints: any debounced filesystem event under a
//! watched root triggers `Context::request_repaint()` and the next frame
//! shows the new state. No events are interpreted or forwarded.
//!
//! ponytail: the recommended watcher (inotify on Linux) emits nothing for
//! network mounts (NFS/SMB) and `add_root` can fail with ENOSPC on very
//! large trees — both degrade to interaction-driven updates only. Upgrade
//! path: swap in `notify::PollWatcher` if network roots ever matter.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;
use notify_debouncer_mini::{
    new_debouncer,
    notify::{Error, RecommendedWatcher, RecursiveMode},
    Debouncer,
};

/// How long events are coalesced before a repaint is requested. Large
/// enough to absorb import/copy bursts, small enough to feel instant.
const DEBOUNCE_WINDOW: Duration = Duration::from_secs(1);

/// Watches the user-added root folders recursively; dropped with the
/// sidebar state that owns it.
pub struct RootWatcher {
    debouncer: Debouncer<RecommendedWatcher>,
}

impl RootWatcher {
    /// `Err` on watcher-thread/initialization failure; the caller keeps the
    /// app alive without live updates (sidebar still refreshes on any
    /// interaction-driven repaint).
    pub fn new(ctx: egui::Context) -> Result<Self, Error> {
        let debouncer = new_debouncer(DEBOUNCE_WINDOW, move |_events| {
            // Any event under any root: repaint. The next frame re-scans the
            // expanded tree — errors are logged by the debouncer loop itself.
            ctx.request_repaint();
        })?;
        Ok(Self { debouncer })
    }

    /// Watches `path` and everything below it. Errors (nonexistent path,
    /// inotify limits) are logged; the folder stays browsable either way.
    pub fn add_root(&mut self, path: &Path) {
        if let Err(error) = self
            .debouncer
            .watcher()
            .watch(path, RecursiveMode::Recursive)
        {
            eprintln!("[lowlab] failed to watch {}: {error}", path.display());
        }
    }

    /// Stops watching `path`. Unwatching a path that is not watched (or
    /// whose watch already vanished with a deleted folder) is harmless.
    pub fn remove_root(&mut self, path: &Path) {
        if let Err(error) = self.debouncer.watcher().unwatch(path) {
            eprintln!("[lowlab] failed to unwatch {}: {error}", path.display());
        }
    }
}

/// Watches common removable-media mount parents while the Import dialog is
/// open. Watches are non-recursive so mounting a drive does not register all
/// files on that drive; newly created user mount directories are watched as
/// parents after their creation event.
pub struct MountWatcher {
    debouncer: Debouncer<RecommendedWatcher>,
    changed: Arc<AtomicBool>,
    watched: HashSet<PathBuf>,
}

impl MountWatcher {
    pub fn new(ctx: egui::Context) -> Result<Self, Error> {
        let changed = Arc::new(AtomicBool::new(false));
        let changed_in_handler = Arc::clone(&changed);
        let debouncer = new_debouncer(DEBOUNCE_WINDOW, move |_events| {
            changed_in_handler.store(true, Ordering::Release);
            ctx.request_repaint();
        })?;
        let mut watcher = Self {
            debouncer,
            changed,
            watched: HashSet::new(),
        };
        watcher.refresh_watch_paths();
        Ok(watcher)
    }

    /// Returns true after a debounced filesystem event and adds watches for
    /// any mount-parent directories created since the last event.
    pub fn take_changed(&mut self) -> bool {
        let changed = self.changed.swap(false, Ordering::AcqRel);
        if changed {
            self.refresh_watch_paths();
        }
        changed
    }

    /// Rechecks mount-parent paths, used by the periodic mount-table
    /// fallback when a directory was created without a usable event.
    pub fn refresh_paths(&mut self) {
        self.refresh_watch_paths();
    }

    fn refresh_watch_paths(&mut self) {
        if !cfg!(target_os = "linux") {
            return;
        }

        for target in ["/media", "/run/media", "/mnt"] {
            let target = PathBuf::from(target);
            let parent = nearest_existing_parent(&target);
            if let Some(parent) = parent {
                self.watch_non_recursive(parent);
            }
            if target.is_dir() {
                self.watch_non_recursive(target.clone());
                // Desktop automounters commonly create /media/$USER or
                // /run/media/$USER, then mount the device below it.
                if let Ok(entries) = std::fs::read_dir(&target) {
                    for entry in entries.flatten() {
                        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                            self.watch_non_recursive(entry.path());
                        }
                    }
                }
            }
        }
    }

    fn watch_non_recursive(&mut self, path: PathBuf) {
        if !self.watched.insert(path.clone()) {
            return;
        }
        if let Err(error) = self
            .debouncer
            .watcher()
            .watch(&path, RecursiveMode::NonRecursive)
        {
            // A failed path is retried after the next successful event or by
            // the mount-table fallback in the dialog.
            self.watched.remove(&path);
            eprintln!(
                "[lowlab] failed to watch mount parent {}: {error}",
                path.display()
            );
        }
    }
}

fn nearest_existing_parent(path: &Path) -> Option<PathBuf> {
    let mut candidate = path;
    loop {
        if candidate.is_dir() {
            return Some(candidate.to_path_buf());
        }
        candidate = candidate.parent()?;
    }
}
