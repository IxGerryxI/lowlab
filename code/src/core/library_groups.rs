//! Pure, egui-free Library Image Group layout, manual grouping planners, and
//! multi-selection state machine (ADR-0003).
//!
//! All grouping is explicitly user-created and persisted via `group_id` and
//! `group_cover` in each image's `.lowlab` sidecar. `Working Set` remains flat
//! across workflow stages; this module transforms a filtered, sorted Working Set
//! into Library display slots (single tiles, collapsed Group Covers, or
//! inline-expanded Group runs anchored at their Cover's sorted position).

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::core::loader::{self, ImageMetadata};

/// Sidecar-backed manual Image Group membership for one image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupMembership {
    pub group_id: Uuid,
    pub is_cover: bool,
}

/// One visual tile rendered in the Library grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplaySlot {
    Single(PathBuf),
    CollapsedGroup {
        group_id: Uuid,
        cover: PathBuf,
        members: Vec<PathBuf>,
    },
    ExpandedGroupMember {
        group_id: Uuid,
        path: PathBuf,
        is_cover: bool,
        index_in_group: usize,
        group_len: usize,
    },
}

impl DisplaySlot {
    /// Primary image path represented by this grid cell (the `Group Cover` for
    /// a collapsed group, or the tile's own path otherwise).
    pub fn path(&self) -> &Path {
        match self {
            Self::Single(path)
            | Self::CollapsedGroup { cover: path, .. }
            | Self::ExpandedGroupMember { path, .. } => path.as_path(),
        }
    }

    pub fn group_id(&self) -> Option<Uuid> {
        match self {
            Self::Single(_) => None,
            Self::CollapsedGroup { group_id, .. }
            | Self::ExpandedGroupMember { group_id, .. } => Some(*group_id),
        }
    }

    pub fn is_collapsed_group(&self) -> bool {
        matches!(self, Self::CollapsedGroup { .. })
    }
}

/// One sidecar group update to apply in memory and dispatch to `SidecarWorker`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupMutation {
    pub path: PathBuf,
    pub group_id: Option<Uuid>,
    pub group_cover: bool,
}

/// Projects the filtered, sorted `visible_files` into Library grid slots:
/// - Groups with only 1 matching member render as `DisplaySlot::Single`.
/// - Groups with >= 2 matching members choose the stored `Group Cover` if it
///   matched the active filters (otherwise the first matching member in
///   `visible_files` order), anchor at the Cover's sorted position, and emit
///   either a `CollapsedGroup` or contiguous `ExpandedGroupMember` slots.
pub fn build_display_slots(
    visible_files: &[PathBuf],
    groups: &HashMap<PathBuf, GroupMembership>,
    expanded: &HashSet<Uuid>,
    metadata: &HashMap<PathBuf, ImageMetadata>,
) -> Vec<DisplaySlot> {
    let mut members_by_group: HashMap<Uuid, Vec<(usize, &PathBuf, bool)>> = HashMap::new();
    for (idx, path) in visible_files.iter().enumerate() {
        if let Some(membership) = groups.get(path) {
            members_by_group.entry(membership.group_id).or_default().push((
                idx,
                path,
                membership.is_cover,
            ));
        }
    }

    // Resolve each active (>= 2 matching members) group's effective cover and
    // anchor index (the cover's index in `visible_files`).
    struct ResolvedGroup {
        group_id: Uuid,
        cover: PathBuf,
        ordered_members: Vec<PathBuf>,
    }

    let mut anchor_to_group: HashMap<usize, ResolvedGroup> = HashMap::new();
    let mut active_group_ids: HashSet<Uuid> = HashSet::new();

    for (group_id, entries) in members_by_group {
        if entries.len() < 2 {
            continue;
        }
        active_group_ids.insert(group_id);
        let (cover_idx, cover_path) = entries
            .iter()
            .find(|(_, _, is_cover)| *is_cover)
            .or_else(|| entries.first())
            .map(|(idx, path, _)| (*idx, (*path).clone()))
            .unwrap_or_else(|| (entries[0].0, entries[0].1.clone()));

        let mut rest: Vec<PathBuf> = entries
            .iter()
            .filter(|(_, path, _)| **path != cover_path)
            .map(|(_, path, _)| (*path).clone())
            .collect();
        rest.sort_by(|a, b| compare_intra_group(a, b, metadata));

        let mut ordered_members = Vec::with_capacity(rest.len() + 1);
        ordered_members.push(cover_path.clone());
        ordered_members.extend(rest);

        anchor_to_group.insert(
            cover_idx,
            ResolvedGroup {
                group_id,
                cover: cover_path,
                ordered_members,
            },
        );
    }

    let mut slots = Vec::with_capacity(visible_files.len());
    for (idx, path) in visible_files.iter().enumerate() {
        if let Some(resolved) = anchor_to_group.remove(&idx) {
            if expanded.contains(&resolved.group_id) {
                let len = resolved.ordered_members.len();
                for (member_idx, member_path) in resolved.ordered_members.into_iter().enumerate() {
                    slots.push(DisplaySlot::ExpandedGroupMember {
                        group_id: resolved.group_id,
                        path: member_path,
                        is_cover: member_idx == 0,
                        index_in_group: member_idx,
                        group_len: len,
                    });
                }
            } else {
                slots.push(DisplaySlot::CollapsedGroup {
                    group_id: resolved.group_id,
                    cover: resolved.cover,
                    members: resolved.ordered_members,
                });
            }
            continue;
        }
        if groups
            .get(path)
            .is_some_and(|membership| active_group_ids.contains(&membership.group_id))
        {
            // Emitted under its group's Cover anchor.
            continue;
        }
        slots.push(DisplaySlot::Single(path.clone()));
    }
    slots
}

fn compare_intra_group(
    a: &Path,
    b: &Path,
    metadata: &HashMap<PathBuf, ImageMetadata>,
) -> Ordering {
    let ts_a = metadata.get(a).and_then(|m| m.sort_timestamp);
    let ts_b = metadata.get(b).and_then(|m| m.sort_timestamp);
    match (ts_a, ts_b) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
    .then_with(|| a.cmp(b))
}

/// Partitions `slots` into direct children of `folder` and subfolder sections.
/// Contiguous `ExpandedGroupMember` runs stay together inside their Cover's
/// folder section so cross-folder groups never split visually.
pub fn partition_slots_by_folder<'a>(
    folder: &Path,
    slots: &'a [DisplaySlot],
) -> (Vec<&'a DisplaySlot>, BTreeMap<PathBuf, Vec<&'a DisplaySlot>>) {
    let mut direct = Vec::new();
    let mut subdirs: BTreeMap<PathBuf, Vec<&'a DisplaySlot>> = BTreeMap::new();
    let mut current_group_parent: Option<(Uuid, PathBuf)> = None;

    for slot in slots {
        let parent = resolve_slot_section_parent(slot, folder, &mut current_group_parent);
        if parent == folder {
            direct.push(slot);
        } else {
            subdirs.entry(parent).or_default().push(slot);
        }
    }
    (direct, subdirs)
}

/// Partitions `slots` by parent directory (for `RecentImports` and `Collection`
/// sources when `Separate by folder` is active), anchoring expanded group runs
/// in their Cover's parent folder.
pub fn partition_slots_by_parent(slots: &[DisplaySlot]) -> BTreeMap<PathBuf, Vec<&DisplaySlot>> {
    let mut sections: BTreeMap<PathBuf, Vec<&DisplaySlot>> = BTreeMap::new();
    let mut current_group_parent: Option<(Uuid, PathBuf)> = None;
    let empty = Path::new("");

    for slot in slots {
        let parent = resolve_slot_section_parent(slot, empty, &mut current_group_parent);
        sections.entry(parent).or_default().push(slot);
    }
    sections
}

fn resolve_slot_section_parent(
    slot: &DisplaySlot,
    fallback: &Path,
    current_group_parent: &mut Option<(Uuid, PathBuf)>,
) -> PathBuf {
    match slot {
        DisplaySlot::ExpandedGroupMember {
            group_id,
            path,
            index_in_group: 0,
            ..
        } => {
            let parent = path.parent().unwrap_or(fallback).to_path_buf();
            *current_group_parent = Some((*group_id, parent.clone()));
            parent
        }
        DisplaySlot::ExpandedGroupMember { group_id, path, .. } => {
            if let Some((active_gid, active_parent)) = current_group_parent.as_ref() {
                if active_gid == group_id {
                    return active_parent.clone();
                }
            }
            path.parent().unwrap_or(fallback).to_path_buf()
        }
        DisplaySlot::Single(path) | DisplaySlot::CollapsedGroup { cover: path, .. } => {
            *current_group_parent = None;
            path.parent().unwrap_or(fallback).to_path_buf()
        }
    }
}

/// Plans sidecar updates to group `selection` into a single `Image Group`:
/// - Any collapsed group whose Cover is in `selection` contributes all of its
///   members so grouping a collapsed group with another photo merges cleanly.
/// - Any existing group whose members are all touched merges into the target
///   group; any partially-split source group left with 1 member is dissolved.
/// - Default Cover: `primary` if RAW, else first RAW in target set, else
///   `primary` (if in set), else first item.
pub fn plan_group_selection(
    selection: &[PathBuf],
    primary: Option<&Path>,
    collapsed_groups_in_selection: &HashSet<Uuid>,
    all_groups: &HashMap<PathBuf, GroupMembership>,
) -> Vec<GroupMutation> {
    let mut target_set: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for path in selection {
        if seen.insert(path.clone()) {
            target_set.push(path.clone());
        }
        if let Some(membership) = all_groups.get(path) {
            if collapsed_groups_in_selection.contains(&membership.group_id) {
                let mut siblings: Vec<PathBuf> = all_groups
                    .iter()
                    .filter(|(_, m)| m.group_id == membership.group_id)
                    .map(|(p, _)| p.clone())
                    .collect();
                siblings.sort();
                for sibling in siblings {
                    if seen.insert(sibling.clone()) {
                        target_set.push(sibling);
                    }
                }
            }
        }
    }
    if target_set.len() < 2 {
        return Vec::new();
    }

    // Reuse primary's group_id if already grouped, else the first existing group
    // in selection, else allocate a new UUID.
    let target_gid = primary
        .and_then(|p| all_groups.get(p))
        .map(|m| m.group_id)
        .or_else(|| {
            target_set
                .iter()
                .find_map(|p| all_groups.get(p).map(|m| m.group_id))
        })
        .unwrap_or_else(Uuid::new_v4);

    // Choose default Cover: primary if RAW, else first RAW in target_set,
    // else primary (if in target_set), else first item.
    let cover = primary
        .filter(|p| seen.contains(*p) && loader::is_raw_path(p))
        .map(Path::to_path_buf)
        .or_else(|| {
            target_set
                .iter()
                .find(|p| loader::is_raw_path(p))
                .cloned()
        })
        .or_else(|| primary.filter(|p| seen.contains(*p)).map(Path::to_path_buf))
        .unwrap_or_else(|| target_set[0].clone());

    let mut mutations: Vec<GroupMutation> = target_set
        .iter()
        .map(|path| GroupMutation {
            path: path.clone(),
            group_id: Some(target_gid),
            group_cover: path == &cover,
        })
        .collect();

    // Check whether any source group outside `target_set` was left with a single
    // member or without a cover.
    let mut remaining_by_gid: HashMap<Uuid, Vec<(&PathBuf, bool)>> = HashMap::new();
    for (path, membership) in all_groups {
        if !seen.contains(path) {
            remaining_by_gid
                .entry(membership.group_id)
                .or_default()
                .push((path, membership.is_cover));
        }
    }
    for (gid, mut leftovers) in remaining_by_gid {
        if gid == target_gid {
            // Remaining un-selected members of `target_gid` stay in the group;
            // ensure their stale cover flag is cleared if `cover` moved.
            for (path, was_cover) in leftovers {
                if was_cover {
                    mutations.push(GroupMutation {
                        path: path.clone(),
                        group_id: Some(target_gid),
                        group_cover: false,
                    });
                }
            }
            continue;
        }
        if leftovers.len() == 1 {
            mutations.push(GroupMutation {
                path: leftovers[0].0.clone(),
                group_id: None,
                group_cover: false,
            });
        } else if !leftovers.iter().any(|(_, is_cover)| *is_cover) {
            leftovers.sort_by(|a, b| a.0.cmp(b.0));
            let promoted = leftovers
                .iter()
                .find(|(p, _)| loader::is_raw_path(p))
                .unwrap_or(&leftovers[0]);
            mutations.push(GroupMutation {
                path: promoted.0.clone(),
                group_id: Some(gid),
                group_cover: true,
            });
        }
    }

    mutations
}

/// Plans sidecar updates to dissolve every group touched by `targets`.
pub fn plan_ungroup(
    targets: &[PathBuf],
    all_groups: &HashMap<PathBuf, GroupMembership>,
) -> Vec<GroupMutation> {
    let touched_gids: HashSet<Uuid> = targets
        .iter()
        .filter_map(|path| all_groups.get(path).map(|m| m.group_id))
        .collect();
    if touched_gids.is_empty() {
        return Vec::new();
    }
    let mut mutations: Vec<GroupMutation> = all_groups
        .iter()
        .filter(|(_, m)| touched_gids.contains(&m.group_id))
        .map(|(path, _)| GroupMutation {
            path: path.clone(),
            group_id: None,
            group_cover: false,
        })
        .collect();
    mutations.sort_by(|a, b| a.path.cmp(&b.path));
    mutations
}

/// Plans sidecar updates to designate `target` as the sole `Group Cover` of its
/// existing group.
pub fn plan_set_cover(
    target: &Path,
    all_groups: &HashMap<PathBuf, GroupMembership>,
) -> Vec<GroupMutation> {
    let Some(membership) = all_groups.get(target) else {
        return Vec::new();
    };
    let gid = membership.group_id;
    let mut mutations = Vec::new();
    for (path, m) in all_groups {
        if m.group_id != gid {
            continue;
        }
        let want_cover = path.as_path() == target;
        if m.is_cover != want_cover {
            mutations.push(GroupMutation {
                path: path.clone(),
                group_id: Some(gid),
                group_cover: want_cover,
            });
        }
    }
    mutations.sort_by(|a, b| a.path.cmp(&b.path));
    mutations
}

/// Returns cleanup mutations for any group reduced to a single member (e.g.
/// after Trash), and promotes a new cover if a multi-member group lost its
/// designated cover.
pub fn plan_single_member_cleanup(
    all_groups: &HashMap<PathBuf, GroupMembership>,
) -> Vec<GroupMutation> {
    let mut by_gid: HashMap<Uuid, Vec<(&PathBuf, bool)>> = HashMap::new();
    for (path, m) in all_groups {
        by_gid.entry(m.group_id).or_default().push((path, m.is_cover));
    }
    let mut mutations = Vec::new();
    for (gid, mut members) in by_gid {
        if members.len() == 1 {
            mutations.push(GroupMutation {
                path: members[0].0.clone(),
                group_id: None,
                group_cover: false,
            });
        } else if !members.iter().any(|(_, is_cover)| *is_cover) {
            members.sort_by(|a, b| a.0.cmp(b.0));
            let promoted = members
                .iter()
                .find(|(p, _)| loader::is_raw_path(p))
                .unwrap_or(&members[0]);
            mutations.push(GroupMutation {
                path: promoted.0.clone(),
                group_id: Some(gid),
                group_cover: true,
            });
        }
    }
    mutations.sort_by(|a, b| a.path.cmp(&b.path));
    mutations
}

/// Multi-selection state machine for the Library grid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibrarySelection {
    selected: HashSet<PathBuf>,
    primary: Option<PathBuf>,
    anchor: Option<PathBuf>,
}

impl LibrarySelection {
    pub fn len(&self) -> usize {
        self.selected.len()
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.selected.contains(path)
    }

    pub fn primary(&self) -> Option<&Path> {
        self.primary.as_deref()
    }

    pub fn clear(&mut self) {
        self.selected.clear();
        self.primary = None;
        self.anchor = None;
    }

    pub fn select_single(&mut self, path: PathBuf) {
        self.selected.clear();
        self.selected.insert(path.clone());
        self.primary = Some(path.clone());
        self.anchor = Some(path);
    }

    pub fn toggle(&mut self, path: PathBuf) {
        if self.selected.remove(&path) {
            if self.primary.as_deref() == Some(path.as_path()) {
                self.primary = self.selected.iter().next().cloned();
            }
            if self.anchor.as_deref() == Some(path.as_path()) {
                self.anchor = self.primary.clone();
            }
        } else {
            self.selected.insert(path.clone());
            self.primary = Some(path.clone());
            self.anchor = Some(path);
        }
    }

    pub fn select_range(&mut self, target: &Path, ordered_visible: &[PathBuf]) {
        let Some(target_idx) = ordered_visible.iter().position(|p| p == target) else {
            self.select_single(target.to_path_buf());
            return;
        };
        let anchor_idx = self
            .anchor
            .as_deref()
            .or(self.primary.as_deref())
            .and_then(|a| ordered_visible.iter().position(|p| p == a))
            .unwrap_or(target_idx);
        let (lo, hi) = if anchor_idx <= target_idx {
            (anchor_idx, target_idx)
        } else {
            (target_idx, anchor_idx)
        };
        self.selected.clear();
        for path in &ordered_visible[lo..=hi] {
            self.selected.insert(path.clone());
        }
        self.primary = Some(ordered_visible[target_idx].clone());
        if self.anchor.is_none() {
            self.anchor = Some(ordered_visible[anchor_idx].clone());
        }
    }

    pub fn select_all(&mut self, ordered_visible: &[PathBuf]) {
        self.selected.clear();
        for path in ordered_visible {
            self.selected.insert(path.clone());
        }
        if self
            .primary
            .as_deref()
            .is_none_or(|p| !self.selected.contains(p))
        {
            self.primary = ordered_visible.first().cloned();
        }
        if self.anchor.is_none() {
            self.anchor = self.primary.clone();
        }
    }

    pub fn select_exact(&mut self, paths: &[PathBuf], primary: Option<PathBuf>) {
        self.selected.clear();
        for path in paths {
            self.selected.insert(path.clone());
        }
        self.primary = primary
            .filter(|p| self.selected.contains(p))
            .or_else(|| paths.first().cloned());
        self.anchor = self.primary.clone();
    }

    /// Collapses a multi-selection down to just the primary image. Returns true
    /// if the selection actually changed.
    pub fn collapse_to_primary(&mut self) -> bool {
        if self.selected.len() <= 1 {
            return false;
        }
        if let Some(primary) = self.primary.clone() {
            self.select_single(primary);
            true
        } else {
            self.clear();
            true
        }
    }

    /// Right-click selection rule: if `path` is not selected, replace selection
    /// with `path`; if it is already selected, preserve the multi-selection and
    /// make `path` the primary item.
    pub fn ensure_selected_for_context_menu(&mut self, path: PathBuf) {
        if !self.selected.contains(&path) {
            self.select_single(path);
        } else {
            self.primary = Some(path);
        }
    }

    /// Moves primary selection across the 2D grid (`delta_row`, `delta_col`).
    /// Returns the newly focused path when selection changed.
    pub fn move_grid(
        &mut self,
        delta_row: isize,
        delta_col: isize,
        columns: usize,
        ordered_visible: &[PathBuf],
        extend_range: bool,
    ) -> Option<PathBuf> {
        if ordered_visible.is_empty() {
            return None;
        }
        let cols = columns.max(1) as isize;
        let current_idx = self
            .primary
            .as_deref()
            .and_then(|p| ordered_visible.iter().position(|c| c == p));
        let next_idx = match current_idx {
            Some(idx) => {
                let step = delta_row * cols + delta_col;
                (idx as isize + step).clamp(0, ordered_visible.len().saturating_sub(1) as isize)
                    as usize
            }
            None => 0,
        };
        let target = ordered_visible[next_idx].clone();
        if extend_range {
            self.select_range(&target, ordered_visible);
        } else {
            self.select_single(target.clone());
        }
        Some(target)
    }

    pub fn jump_edge(
        &mut self,
        to_end: bool,
        ordered_visible: &[PathBuf],
        extend_range: bool,
    ) -> Option<PathBuf> {
        if ordered_visible.is_empty() {
            return None;
        }
        let target = if to_end {
            ordered_visible.last()?.clone()
        } else {
            ordered_visible.first()?.clone()
        };
        if extend_range {
            self.select_range(&target, ordered_visible);
        } else {
            self.select_single(target.clone());
        }
        Some(target)
    }

    /// Drops selected paths that are no longer visible (e.g., after filtering,
    /// collapsing a group, or trashing).
    pub fn retain_visible(&mut self, ordered_visible: &[PathBuf]) {
        let visible_set: HashSet<&Path> = ordered_visible.iter().map(PathBuf::as_path).collect();
        self.selected.retain(|p| visible_set.contains(p.as_path()));
        if self
            .primary
            .as_deref()
            .is_some_and(|p| !self.selected.contains(p))
        {
            self.primary = ordered_visible
                .iter()
                .find(|p| self.selected.contains(*p))
                .cloned();
        }
        if self
            .anchor
            .as_deref()
            .is_some_and(|p| !self.selected.contains(p))
        {
            self.anchor = self.primary.clone();
        }
    }

    /// Returns currently selected paths in deterministic `ordered_visible` order.
    pub fn ordered_paths(&self, ordered_visible: &[PathBuf]) -> Vec<PathBuf> {
        ordered_visible
            .iter()
            .filter(|p| self.selected.contains(*p))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta_with_ts(ts: i64) -> ImageMetadata {
        ImageMetadata {
            sort_timestamp: Some(ts),
            ..ImageMetadata::default()
        }
    }

    #[test]
    fn collapsed_and_expanded_groups_anchor_at_cover_position() {
        let gid = Uuid::new_v4();
        let a = PathBuf::from("/p/a.nef");
        let b = PathBuf::from("/p/b.jpg");
        let c = PathBuf::from("/p/c.nef");
        let d = PathBuf::from("/p/d.nef");
        let visible = vec![a.clone(), b.clone(), c.clone(), d.clone()];
        let mut groups = HashMap::new();
        groups.insert(
            c.clone(),
            GroupMembership {
                group_id: gid,
                is_cover: true,
            },
        );
        groups.insert(
            a.clone(),
            GroupMembership {
                group_id: gid,
                is_cover: false,
            },
        );
        let mut metadata = HashMap::new();
        metadata.insert(a.clone(), meta_with_ts(100));
        metadata.insert(c.clone(), meta_with_ts(200));

        // Collapsed: `b` first, then group anchored at `c`'s slot, then `d`.
        let collapsed = build_display_slots(&visible, &groups, &HashSet::new(), &metadata);
        assert_eq!(collapsed.len(), 3);
        assert_eq!(collapsed[0], DisplaySlot::Single(b.clone()));
        assert_eq!(
            collapsed[1],
            DisplaySlot::CollapsedGroup {
                group_id: gid,
                cover: c.clone(),
                members: vec![c.clone(), a.clone()],
            }
        );
        assert_eq!(collapsed[2], DisplaySlot::Single(d.clone()));

        // Expanded: `c` (cover) followed immediately by `a`, anchored at `c`'s slot.
        let expanded_set = HashSet::from([gid]);
        let expanded = build_display_slots(&visible, &groups, &expanded_set, &metadata);
        assert_eq!(expanded.len(), 4);
        assert_eq!(expanded[0], DisplaySlot::Single(b));
        assert_eq!(
            expanded[1],
            DisplaySlot::ExpandedGroupMember {
                group_id: gid,
                path: c,
                is_cover: true,
                index_in_group: 0,
                group_len: 2,
            }
        );
        assert_eq!(
            expanded[2],
            DisplaySlot::ExpandedGroupMember {
                group_id: gid,
                path: a,
                is_cover: false,
                index_in_group: 1,
                group_len: 2,
            }
        );
        assert_eq!(expanded[3], DisplaySlot::Single(d));
    }

    #[test]
    fn filtered_group_falls_back_when_cover_excluded_and_unwraps_singleton() {
        let gid = Uuid::new_v4();
        let a = PathBuf::from("/p/a.nef");
        let b = PathBuf::from("/p/b.nef");
        let c = PathBuf::from("/p/c.nef");
        let mut groups = HashMap::new();
        groups.insert(
            a.clone(),
            GroupMembership {
                group_id: gid,
                is_cover: true,
            },
        );
        groups.insert(
            b.clone(),
            GroupMembership {
                group_id: gid,
                is_cover: false,
            },
        );
        groups.insert(
            c.clone(),
            GroupMembership {
                group_id: gid,
                is_cover: false,
            },
        );

        // Cover `a` filtered out, `b` and `c` match -> `b` becomes effective cover.
        let two_match = build_display_slots(
            &[b.clone(), c.clone()],
            &groups,
            &HashSet::new(),
            &HashMap::new(),
        );
        assert_eq!(
            two_match,
            vec![DisplaySlot::CollapsedGroup {
                group_id: gid,
                cover: b.clone(),
                members: vec![b.clone(), c],
            }]
        );

        // Only `b` matches -> renders as plain Single tile.
        let one_match = build_display_slots(
            std::slice::from_ref(&b),
            &groups,
            &HashSet::new(),
            &HashMap::new(),
        );
        assert_eq!(one_match, vec![DisplaySlot::Single(b)]);
    }

    #[test]
    fn cross_folder_expanded_group_stays_in_cover_folder_section() {
        let gid = Uuid::new_v4();
        let root = PathBuf::from("/photos");
        let cover = PathBuf::from("/photos/a.nef");
        let other = PathBuf::from("/photos/sub/b.jpg");
        let slots = vec![
            DisplaySlot::ExpandedGroupMember {
                group_id: gid,
                path: cover.clone(),
                is_cover: true,
                index_in_group: 0,
                group_len: 2,
            },
            DisplaySlot::ExpandedGroupMember {
                group_id: gid,
                path: other.clone(),
                is_cover: false,
                index_in_group: 1,
                group_len: 2,
            },
        ];
        let (direct, subdirs) = partition_slots_by_folder(&root, &slots);
        assert_eq!(direct.len(), 2);
        assert!(subdirs.is_empty());
    }

    #[test]
    fn plan_group_prefers_raw_cover_and_merges_collapsed_group() {
        let existing_gid = Uuid::new_v4();
        let jpg = PathBuf::from("/p/001.jpg");
        let nef = PathBuf::from("/p/001.nef");
        let extra = PathBuf::from("/p/002.nef");
        let mut all_groups = HashMap::new();
        all_groups.insert(
            jpg.clone(),
            GroupMembership {
                group_id: existing_gid,
                is_cover: true,
            },
        );
        all_groups.insert(
            nef.clone(),
            GroupMembership {
                group_id: existing_gid,
                is_cover: false,
            },
        );

        // Selecting collapsed cover `jpg` + ungrouped `extra` pulls in `nef` and
        // promotes a RAW as Cover.
        let collapsed = HashSet::from([existing_gid]);
        let mutations = plan_group_selection(
            &[jpg.clone(), extra.clone()],
            Some(jpg.as_path()),
            &collapsed,
            &all_groups,
        );
        assert_eq!(mutations.len(), 3);
        assert!(mutations
            .iter()
            .all(|m| m.group_id == Some(existing_gid)));
        let covers: Vec<&PathBuf> = mutations
            .iter()
            .filter(|m| m.group_cover)
            .map(|m| &m.path)
            .collect();
        assert_eq!(covers.len(), 1);
        assert!(loader::is_raw_path(covers[0]));
    }

    #[test]
    fn ungroup_set_cover_and_single_member_cleanup() {
        let gid = Uuid::new_v4();
        let a = PathBuf::from("/p/a.nef");
        let b = PathBuf::from("/p/b.jpg");
        let mut all_groups = HashMap::new();
        all_groups.insert(
            a.clone(),
            GroupMembership {
                group_id: gid,
                is_cover: true,
            },
        );
        all_groups.insert(
            b.clone(),
            GroupMembership {
                group_id: gid,
                is_cover: false,
            },
        );

        let cover_muts = plan_set_cover(&b, &all_groups);
        assert_eq!(
            cover_muts,
            vec![
                GroupMutation {
                    path: a.clone(),
                    group_id: Some(gid),
                    group_cover: false,
                },
                GroupMutation {
                    path: b.clone(),
                    group_id: Some(gid),
                    group_cover: true,
                },
            ]
        );

        let ungroup_muts = plan_ungroup(std::slice::from_ref(&a), &all_groups);
        assert_eq!(ungroup_muts.len(), 2);
        assert!(ungroup_muts
            .iter()
            .all(|m| m.group_id.is_none() && !m.group_cover));

        // Simulate `a` being trashed -> `b` alone dissolves.
        all_groups.remove(&a);
        let cleanup = plan_single_member_cleanup(&all_groups);
        assert_eq!(
            cleanup,
            vec![GroupMutation {
                path: b,
                group_id: None,
                group_cover: false,
            }]
        );
    }

    #[test]
    fn library_selection_supports_range_toggle_grid_arrows_and_context_menu() {
        let files: Vec<PathBuf> = (0..6).map(|i| PathBuf::from(format!("/p/{i}.nef"))).collect();
        let mut sel = LibrarySelection::default();

        sel.select_single(files[1].clone());
        assert_eq!(sel.len(), 1);
        assert_eq!(sel.primary(), Some(files[1].as_path()));

        // Shift+Click range 1..=4
        sel.select_range(&files[4], &files);
        assert_eq!(sel.ordered_paths(&files), files[1..=4].to_vec());

        // Ctrl+Click toggle removes 2
        sel.toggle(files[2].clone());
        assert_eq!(sel.len(), 3);
        assert!(!sel.contains(&files[2]));

        // Right-click inside selection preserves selection, updates primary
        sel.ensure_selected_for_context_menu(files[3].clone());
        assert_eq!(sel.len(), 3);
        assert_eq!(sel.primary(), Some(files[3].as_path()));

        // Right-click outside selection switches to single
        sel.ensure_selected_for_context_menu(files[5].clone());
        assert_eq!(sel.len(), 1);
        assert_eq!(sel.primary(), Some(files[5].as_path()));

        // Grid move up 1 row with 3 columns (5 -> 2)
        assert_eq!(
            sel.move_grid(-1, 0, 3, &files, false),
            Some(files[2].clone())
        );
        // Shift+Right extends range 2..=3
        assert_eq!(
            sel.move_grid(0, 1, 3, &files, true),
            Some(files[3].clone())
        );
        assert_eq!(sel.ordered_paths(&files), vec![files[2].clone(), files[3].clone()]);

        // Escape collapses to primary
        assert!(sel.collapse_to_primary());
        assert_eq!(sel.ordered_paths(&files), vec![files[3].clone()]);

        // Ctrl+A selects all
        sel.select_all(&files);
        assert_eq!(sel.len(), 6);
    }

    #[test]
    fn post_stack_grouping_promotes_new_dng_as_cover_and_reuses_existing_group() {
        let a = PathBuf::from("/shoot/DSC_0001.NEF");
        let b = PathBuf::from("/shoot/DSC_0002.NEF");
        let c = PathBuf::from("/shoot/DSC_0003.NEF");
        let jpg = PathBuf::from("/shoot/DSC_0001.JPG");
        let hdr = PathBuf::from("/shoot/DSC_0001-HDR.dng");
        let empty = HashSet::new();

        // 1. Ungrouped sources -> fresh group with stacked DNG as Cover.
        let muts = plan_group_selection(
            &[hdr.clone(), a.clone(), b.clone(), c.clone()],
            Some(&hdr),
            &empty,
            &HashMap::new(),
        );
        assert_eq!(muts.len(), 4);
        let new_gid = muts[0].group_id.expect("new group id");
        assert!(muts.iter().all(|m| m.group_id == Some(new_gid)));
        assert!(muts.iter().find(|m| m.path == hdr).unwrap().group_cover);
        assert!(!muts.iter().find(|m| m.path == a).unwrap().group_cover);

        // 2. Already-grouped sources (plus companion JPEG) -> reuses existing
        //    group_id, promotes new DNG as Cover, demotes old cover, keeps JPEG.
        let existing_gid = Uuid::new_v4();
        let mut existing = HashMap::new();
        existing.insert(
            a.clone(),
            GroupMembership {
                group_id: existing_gid,
                is_cover: true,
            },
        );
        existing.insert(
            b.clone(),
            GroupMembership {
                group_id: existing_gid,
                is_cover: false,
            },
        );
        existing.insert(
            jpg.clone(),
            GroupMembership {
                group_id: existing_gid,
                is_cover: false,
            },
        );
        let muts2 = plan_group_selection(
            &[hdr.clone(), a.clone(), b.clone()],
            Some(&hdr),
            &empty,
            &existing,
        );
        assert!(muts2.iter().all(|m| m.group_id == Some(existing_gid)));
        assert!(muts2.iter().find(|m| m.path == hdr).unwrap().group_cover);
        assert!(!muts2.iter().find(|m| m.path == a).unwrap().group_cover);
        assert!(muts2.iter().all(|m| m.path != jpg)); // companion JPEG stays in group untouched
    }
}
