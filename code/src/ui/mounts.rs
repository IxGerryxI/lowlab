//! Drive listing for the import dialog.
//!
//! Linux `/proc/mounts` parsing — no external tools or crates. Only real
//! filesystems are listed (whitelist); pseudo filesystems (proc, sysfs,
//! tmpfs, overlays, …) and duplicates (bind mounts) are skipped. Parsed
//! fresh each time the dialog opens — plugged-in drives appear after
//! reopening the dialog.
//!
//! ponytail: network shares (nfs/cifs) are not listed — they are not
//! "drives" per the import spec (and the notify-based live updates would
//! be blind on them anyway). Non-Linux targets return an empty list for
//! now; swap in a platform abstraction if LowLab ships beyond Linux.

use std::collections::HashSet;
use std::path::PathBuf;

/// Filesystems shown as drives.
const INTERESTING_FS: &[&str] = &[
    "ext2", "ext3", "ext4", "btrfs", "xfs", "f2fs", "vfat", "exfat", "ntfs", "ntfs3", "fuseblk",
    "udf", "iso9660", "hfsplus", "nilfs2", "zfs",
];

/// One mounted drive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drive {
    pub device: String,
    pub mount_point: PathBuf,
    pub fs_type: String,
}

/// Lists all mounted drives, sorted by mount point.
pub fn drives() -> Vec<Drive> {
    // Linux-first: no /proc/mounts elsewhere, no drives listed.
    let contents = if cfg!(target_os = "linux") {
        std::fs::read_to_string("/proc/mounts").unwrap_or_default()
    } else {
        String::new()
    };
    parse_mounts(&contents)
}

/// Parses `/proc/mounts` content: `device mountpoint fstype options…`,
/// fields whitespace-separated with octal escapes in paths (`\040` etc.).
pub fn parse_mounts(contents: &str) -> Vec<Drive> {
    let mut seen = HashSet::new();
    let mut drives = Vec::new();
    for line in contents.lines() {
        let mut fields = line.split_whitespace();
        let (device, mount_point, fs_type) = match (fields.next(), fields.next(), fields.next()) {
            (Some(device), Some(mount_point), Some(fs_type)) => (device, mount_point, fs_type),
            _ => continue,
        };
        if !INTERESTING_FS.contains(&fs_type) {
            continue;
        }
        let mount_point = unescape_mount_point(mount_point);
        // Bind mounts and double listings (same point twice) — keep first.
        if !seen.insert(mount_point.clone()) {
            continue;
        }
        drives.push(Drive {
            device: unescape_mount_point(device),
            mount_point: PathBuf::from(mount_point),
            fs_type: fs_type.to_string(),
        });
    }
    // Stable sort by mount path for a predictable tree order.
    drives.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
    drives
}

/// Resolves `/proc/mounts` octal escapes: `\040` (space), `\011` (tab),
/// `\012` (newline), `\134` (backslash). Anything else passes through.
fn unescape_mount_point(field: &str) -> String {
    let mut result = String::with_capacity(field.len());
    let bytes: Vec<char> = field.chars().collect();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == '\\'
            && index + 3 < bytes.len()
            && bytes[index + 1..=index + 3]
                .iter()
                .all(|digit| digit.is_ascii_digit() && (*digit as u8) < b'8')
        {
            let octal: String = bytes[index + 1..=index + 3].iter().collect();
            if let Ok(byte) = u8::from_str_radix(&octal, 8) {
                result.push(byte as char);
                index += 4;
                continue;
            }
        }
        result.push(bytes[index]);
        index += 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive_of(line: &str) -> Drive {
        let drives = parse_mounts(line);
        assert_eq!(drives.len(), 1, "expected exactly one drive from: {line}");
        drives.into_iter().next().unwrap()
    }

    #[test]
    fn parses_keeps_interesting_filesystems() {
        let drive = drive_of("/dev/sda1 /media/usb exfat rw,relatime 0 0\n");
        assert_eq!(drive.mount_point, PathBuf::from("/media/usb"));
        assert_eq!(drive.device, "/dev/sda1");
        assert_eq!(drive.fs_type, "exfat");

        let btrfs = drive_of("/dev/nvme0n1p2 / btrfs rw 0 0");
        assert_eq!(btrfs.mount_point, PathBuf::from("/"));
        assert_eq!(btrfs.fs_type, "btrfs");

        let loop_ntfs = drive_of("/dev/sdb1 /data ntfs3 rw 0 0");
        assert_eq!(loop_ntfs.fs_type, "ntfs3");

        let fuse = drive_of("/dev/loop0 /misc fuseblk rw 0 0");
        assert_eq!(fuse.fs_type, "fuseblk");
    }

    #[test]
    fn skips_pseudo_filesystems_and_stray_lines() {
        let contents = "\
/dev/sda1 / ext4 rw 0 0
proc /proc proc defaults 0 0
sysfs /sys sysfs defaults 0 0
tmpfs /run tmpfs defaults 0 0
overlay /var/lib/docker overlay 0 0
squashfs /snap/core/snap squashfs 0 0
nfs /mnt/nas nfs defaults 0 0
";
        let drives = parse_mounts(contents);
        assert_eq!(drives.len(), 1);
        assert_eq!(drives[0].mount_point, PathBuf::from("/"));

        assert!(parse_mounts("not-enough-fields\n\n").is_empty());
    }

    #[test]
    fn dedupes_repeated_mount_points() {
        let contents = "\
/dev/sda1 /media/one ext4 rw 0 0
/dev/sdb1 /media/one ext4 rw 0 0
/dev/sdc1 /media/two vfat rw 0 0
";
        let drives = parse_mounts(contents);
        assert_eq!(drives.len(), 2);
        assert_eq!(drives[0].device, "/dev/sda1", "first listing wins");
        assert_eq!(drives[1].mount_point, PathBuf::from("/media/two"));
    }

    #[test]
    fn unescapes_octal_escapes() {
        assert_eq!(unescape_mount_point("with\\040space"), "with space");
        assert_eq!(unescape_mount_point("tab\\011here"), "tab\there");
        assert_eq!(unescape_mount_point("newline\\012"), "newline\n");
        assert_eq!(unescape_mount_point("back\\134slash"), "back\\slash");
        assert_eq!(unescape_mount_point("plain/path"), "plain/path");
    }
}
