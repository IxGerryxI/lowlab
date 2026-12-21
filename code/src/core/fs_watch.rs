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
use std::io::ErrorKind as IoErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;
use notify_debouncer_mini::{
    new_debouncer,
    notify::{Error, ErrorKind, RecommendedWatcher, RecursiveMode},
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
    #[allow(dead_code)]
    pub fn new(ctx: egui::Context) -> Result<Self, Error> {
        Self::new_with_callback(ctx, |_| {})
    }

    /// Watches root folders and forwards deduplicated debounced filesystem
    /// event paths to `on_paths` (used by `IndexWorker`) before requesting a
    /// repaint.
    pub fn new_with_callback<F>(ctx: egui::Context, on_paths: F) -> Result<Self, Error>
    where
        F: Fn(Vec<PathBuf>) + Send + 'static,
    {
        let debouncer = new_debouncer(
            DEBOUNCE_WINDOW,
            move |events: notify_debouncer_mini::DebounceEventResult| {
                if let Ok(events) = events {
                    let mut seen = HashSet::new();
                    let mut paths = Vec::new();
                    for event in events {
                        if seen.insert(event.path.clone()) {
                            paths.push(event.path);
                        }
                    }
                    if !paths.is_empty() {
                        on_paths(paths);
                    }
                }
                ctx.request_repaint();
            },
        )?;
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

struct MountRoot {
    path: &'static str,
    watch_child_dirs: bool,
}

/// Standard Linux removable-media mount roots.
///
/// Desktop automounters (`udisks2`) mount under `/media/$USER/<label>` or
/// `/run/media/$USER/<label>`, so non-mounted direct children of those two
/// roots are also watched. Direct children of `/mnt` are mounted filesystems
/// themselves (e.g. `/mnt/usb`, WSL `/mnt/c`), not per-user mount parents.
const MOUNT_ROOTS: &[MountRoot] = &[
    MountRoot {
        path: "/media",
        watch_child_dirs: true,
    },
    MountRoot {
        path: "/run/media",
        watch_child_dirs: true,
    },
    MountRoot {
        path: "/mnt",
        watch_child_dirs: false,
    },
];

/// Watches common removable-media mount parents while the Import or Export
/// dialog is open. Watches are non-recursive so mounting a drive does not
/// register all files on that drive; newly created per-user mount directories
/// under `/media` and `/run/media` are watched as parents after creation.
pub struct MountWatcher {
    debouncer: Debouncer<RecommendedWatcher>,
    changed: Arc<AtomicBool>,
    watched: HashSet<PathBuf>,
    failed: HashSet<PathBuf>,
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
            failed: HashSet::new(),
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

        let mounted = current_mount_points();
        let roots: Vec<(&Path, bool)> = MOUNT_ROOTS
            .iter()
            .map(|root| (Path::new(root.path), root.watch_child_dirs))
            .collect();
        let targets = collect_watch_targets(&roots, &mounted);
        let active_targets: HashSet<&Path> = targets.iter().map(PathBuf::as_path).collect();

        // Forget stale failure records once a path disappears or becomes a
        // mount point, so a cleanly recreated directory can be watched later.
        self.failed
            .retain(|path| active_targets.contains(path.as_path()));

        // Drop watches for paths no longer targeted (e.g., `/run` once
        // `/run/media` is created, or a deleted `/media/$USER` directory).
        let obsolete: Vec<PathBuf> = self
            .watched
            .iter()
            .filter(|path| !active_targets.contains(path.as_path()))
            .cloned()
            .collect();
        for path in obsolete {
            self.watched.remove(&path);
            let _ = self.debouncer.watcher().unwatch(&path);
        }

        for path in targets {
            self.watch_non_recursive(path);
        }
    }

    fn watch_non_recursive(&mut self, path: PathBuf) {
        if self.watched.contains(&path) || self.failed.contains(&path) {
            return;
        }
        match self
            .debouncer
            .watcher()
            .watch(&path, RecursiveMode::NonRecursive)
        {
            Ok(()) => {
                self.watched.insert(path);
            }
            Err(error) => {
                self.failed.insert(path.clone());
                if should_log_watch_error(&error) {
                    eprintln!(
                        "[lowlab] failed to watch mount parent {}: {error}",
                        path.display()
                    );
                }
            }
        }
    }
}

fn current_mount_points() -> HashSet<PathBuf> {
    let contents = if cfg!(target_os = "linux") {
        std::fs::read_to_string("/proc/mounts").unwrap_or_default()
    } else {
        String::new()
    };
    parse_mount_points(&contents)
}

/// Extracts every mount point listed in `/proc/mounts` across all filesystem
/// types (including `9p`, `autofs`, `nfs`, `cifs`, `fuse.*`, `tmpfs`, etc.).
fn parse_mount_points(contents: &str) -> HashSet<PathBuf> {
    contents
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .map(|field| PathBuf::from(unescape_mount_field(field)))
        .collect()
}

/// Resolves `/proc/mounts` octal escapes (`\040`, `\011`, `\012`, `\134`).
fn unescape_mount_field(field: &str) -> String {
    let mut result = String::with_capacity(field.len());
    let chars: Vec<char> = field.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '\\'
            && index + 3 < chars.len()
            && chars[index + 1..=index + 3]
                .iter()
                .all(|digit| matches!(digit, '0'..='7'))
        {
            let octal: String = chars[index + 1..=index + 3].iter().collect();
            if let Ok(byte) = u8::from_str_radix(&octal, 8) {
                result.push(byte as char);
                index += 4;
                continue;
            }
        }
        result.push(chars[index]);
        index += 1;
    }
    result
}

/// Collects mount-parent directories to watch non-recursively.
///
/// For roots with `watch_child_dirs == true`, direct child directories are
/// included only when they are not already listed in `mounted` (checked before
/// querying entry metadata so stale mounts and lazy automounts are untouched).
fn collect_watch_targets(
    roots: &[(&Path, bool)],
    mounted: &HashSet<PathBuf>,
) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    let mut push_unique = |path: PathBuf| {
        if seen.insert(path.clone()) {
            targets.push(path);
        }
    };

    for &(target, watch_child_dirs) in roots {
        if target.is_dir() {
            push_unique(target.to_path_buf());
            if watch_child_dirs {
                if let Ok(entries) = std::fs::read_dir(target) {
                    for entry in entries.flatten() {
                        let child_path = entry.path();
                        if mounted.contains(&child_path) {
                            continue;
                        }
                        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                            push_unique(child_path);
                        }
                    }
                }
            }
        } else if let Some(parent) = nearest_existing_parent(target) {
            push_unique(parent);
        }
    }

    targets
}

fn should_log_watch_error(error: &Error) -> bool {
    match &error.kind {
        ErrorKind::PathNotFound => false,
        ErrorKind::Io(io_error) => !matches!(
            io_error.kind(),
            IoErrorKind::NotFound | IoErrorKind::PermissionDenied
        ),
        _ => true,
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

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "lowlab-fs-watch-{label}-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn parse_mount_points_includes_all_filesystems_and_unescapes() {
        let contents = "\
C:\\134 /mnt/c 9p rw,noatime 0 0
G:\\134 /mnt/g 9p rw,noatime 0 0
systemd-1 /media/nas autofs rw 0 0
/dev/sdb1 /media/My\\040Drive exfat rw 0 0
invalid-line
";
        let mounted = parse_mount_points(contents);
        assert!(mounted.contains(Path::new("/mnt/c")));
        assert!(mounted.contains(Path::new("/mnt/g")));
        assert!(mounted.contains(Path::new("/media/nas")));
        assert!(mounted.contains(Path::new("/media/My Drive")));
        assert_eq!(mounted.len(), 4);
    }

    #[test]
    fn collect_watch_targets_does_not_descend_into_one_level_roots() {
        let dir = TempDir::new("one-level");
        let mnt = dir.path.join("mnt");
        std::fs::create_dir_all(mnt.join("c")).expect("create /mnt/c");
        std::fs::create_dir_all(mnt.join("g")).expect("create /mnt/g");

        let targets = collect_watch_targets(&[(&mnt, false)], &HashSet::new());
        assert_eq!(targets, vec![mnt]);
    }

    #[test]
    fn collect_watch_targets_skips_mounted_children_in_two_level_roots() {
        let dir = TempDir::new("two-level");
        let media = dir.path.join("media");
        let user_dir = media.join("alice");
        let direct_mount = media.join("usb");
        let stray_file = media.join("note.txt");
        std::fs::create_dir_all(&user_dir).expect("create user dir");
        std::fs::create_dir_all(&direct_mount).expect("create mounted child");
        std::fs::write(&stray_file, b"hi").expect("create stray file");

        let mounted = HashSet::from([direct_mount.clone()]);
        let targets = collect_watch_targets(&[(&media, true)], &mounted);

        assert!(targets.contains(&media));
        assert!(targets.contains(&user_dir));
        assert!(!targets.contains(&direct_mount));
        assert!(!targets.contains(&stray_file));
        assert_eq!(targets.len(), 2);
    }

    #[test]
    fn collect_watch_targets_falls_back_to_nearest_existing_parent() {
        let dir = TempDir::new("missing-root");
        let run = dir.path.join("run");
        std::fs::create_dir_all(&run).expect("create run dir");
        let missing_media = run.join("media");

        let targets = collect_watch_targets(&[(&missing_media, true)], &HashSet::new());
        assert_eq!(targets, vec![run]);
    }

    #[test]
    fn should_log_watch_error_filters_expected_errors() {
        assert!(!should_log_watch_error(&Error::path_not_found()));
        assert!(!should_log_watch_error(&Error::io(std::io::Error::new(
            IoErrorKind::NotFound,
            "gone",
        ))));
        assert!(!should_log_watch_error(&Error::io(std::io::Error::new(
            IoErrorKind::PermissionDenied,
            "denied",
        ))));
        assert!(should_log_watch_error(&Error::new(
            ErrorKind::MaxFilesWatch
        )));
        assert!(should_log_watch_error(&Error::io(std::io::Error::other(
            "unexpected"
        ))));
    }
}
