//! Snapshot comparison (`Snapshot Diff` / disk growth analysis).
//!
//! Compares an older (`baseline`) [`FileArenaSnapshot`] against a newer
//! (`current`) [`FileArenaSnapshot`] by relative path from each snapshot's root
//! (`node 0`), surfacing directories and files that grew, shrank, were added,
//! or were removed.

use ahash::AHashMap;
use serde::{Deserialize, Serialize};

use crate::arena::{FileArenaSnapshot, FileNode, NO_INDEX, clean_unc_path};

/// How an entry changed between the baseline snapshot and the current snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffChangeKind {
    Added,
    Removed,
    Grew,
    Shrank,
}

impl DiffChangeKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Removed => "removed",
            Self::Grew => "grew",
            Self::Shrank => "shrank",
        }
    }
}

/// Sort order for snapshot diff entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffSortOrder {
    /// Largest positive `delta_allocated` first (best for finding what filled the disk).
    #[default]
    LargestGrowth,
    /// Most negative `delta_allocated` first (largest reclaimed/deleted space).
    LargestShrink,
    /// Largest `|delta_allocated|` first regardless of sign.
    LargestAbsDelta,
}

impl DiffSortOrder {
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::to_ascii_lowercase).as_deref() {
            Some("shrink" | "largest_shrink" | "reclaimed") => Self::LargestShrink,
            Some("abs" | "largest_abs" | "largest_abs_delta") => Self::LargestAbsDelta,
            _ => Self::LargestGrowth,
        }
    }
}

/// Filter and ranking options for [`diff_snapshots`].
#[derive(Debug, Clone)]
pub struct DiffOptions {
    /// Include directory entries in `entries`.
    pub include_dirs: bool,
    /// Include file entries in `entries`.
    pub include_files: bool,
    /// Minimum `max(|delta_allocated|, |delta_size|)` in bytes to include in `entries`.
    pub min_abs_delta: u64,
    /// Sort order for `entries`.
    pub sort: DiffSortOrder,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            include_dirs: true,
            include_files: true,
            min_abs_delta: 1,
            sort: DiffSortOrder::LargestGrowth,
        }
    }
}

/// High-level root comparison totals between two snapshots.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiffSummary {
    pub old_root: String,
    pub new_root: String,
    pub old_size: u64,
    pub new_size: u64,
    pub delta_size: i64,
    pub old_allocated: u64,
    pub new_allocated: u64,
    pub delta_allocated: i64,
    pub old_files: u64,
    pub new_files: u64,
    pub delta_files: i64,
    pub added_count: u64,
    pub removed_count: u64,
    pub grew_count: u64,
    pub shrank_count: u64,
}

/// One changed file or directory between `baseline` and `current`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffEntry {
    /// Relative path from the snapshot root (uses `/` separators).
    pub rel_path: String,
    /// Display path in `current` (or `baseline` for removed items).
    pub full_path: String,
    pub is_dir: bool,
    pub kind: DiffChangeKind,
    pub old_size: u64,
    pub new_size: u64,
    pub delta_size: i64,
    pub old_allocated: u64,
    pub new_allocated: u64,
    pub delta_allocated: i64,
    /// Arena index in the `current` snapshot (`None` when `Removed`).
    pub new_node_index: Option<u32>,
}

/// Complete diff report returned by [`diff_snapshots`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnapshotDiffReport {
    pub summary: DiffSummary,
    pub entries: Vec<DiffEntry>,
}

/// Area sizing mode for the 4-color Snapshot Diff treemap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffTreemapAreaMode {
    /// Block area proportional to `|delta_allocated|` (highlights largest movers).
    #[default]
    DeltaMagnitude,
    /// Block area proportional to current footprint (or baseline footprint for removed items).
    CurrentFootprint,
}

/// One leaf-most changed item prepared for 4-color Snapshot Diff treemap layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffTreemapItem {
    /// Index into `SnapshotDiffReport::entries`.
    pub entry_idx: usize,
    pub kind: DiffChangeKind,
    pub weight: u64,
    pub new_node_index: Option<u32>,
}

/// Extracts non-overlapping changed entries from `report` for 4-color treemap display.
///
/// Any directory that has a more specific descendant entry in `report` is skipped
/// so parent directory totals do not double-count their children's areas.
#[must_use]
pub fn build_diff_treemap_items(
    report: &SnapshotDiffReport,
    mode: DiffTreemapAreaMode,
    max_items: usize,
) -> Vec<DiffTreemapItem> {
    if report.entries.is_empty() || max_items == 0 {
        return Vec::new();
    }

    // Collect every parent directory prefix that has a descendant in `report`.
    let mut dirs_with_children: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for entry in &report.entries {
        let mut path = entry.rel_path.as_str();
        while let Some(slash) = path.rfind('/') {
            path = &path[..slash];
            if !path.is_empty() && !dirs_with_children.insert(path.to_ascii_lowercase()) {
                break;
            }
        }
    }

    let mut items: Vec<DiffTreemapItem> = report
        .entries
        .iter()
        .enumerate()
        .filter_map(|(entry_idx, entry)| {
            if entry.is_dir
                && dirs_with_children.contains(&entry.rel_path.to_ascii_lowercase())
            {
                return None;
            }
            let weight = match mode {
                DiffTreemapAreaMode::DeltaMagnitude => entry.delta_allocated.unsigned_abs(),
                DiffTreemapAreaMode::CurrentFootprint => match entry.kind {
                    DiffChangeKind::Removed => entry.old_allocated.max(entry.old_size),
                    _ => entry.new_allocated.max(entry.new_size),
                },
            };
            if weight == 0 {
                return None;
            }
            Some(DiffTreemapItem {
                entry_idx,
                kind: entry.kind,
                weight,
                new_node_index: entry.new_node_index,
            })
        })
        .collect();

    items.sort_by(|a, b| {
        b.weight
            .cmp(&a.weight)
            .then_with(|| a.entry_idx.cmp(&b.entry_idx))
    });
    if items.len() > max_items {
        items.truncate(max_items);
    }
    items
}

#[derive(Clone)]
struct IndexedNode {
    idx: u32,
    rel_display: String,
    is_dir: bool,
    size: u64,
    allocated: u64,
}

const fn effective_alloc(node: &FileNode) -> u64 {
    if node.allocated > 0 {
        node.allocated
    } else {
        node.size
    }
}

fn signed_delta(old_val: u64, new_val: u64) -> i64 {
    if new_val >= old_val {
        i64::try_from(new_val - old_val).unwrap_or(i64::MAX)
    } else {
        i64::try_from(old_val - new_val).map_or(i64::MIN, |d| -d)
    }
}

fn collect_reachable(
    snapshot: &FileArenaSnapshot,
    case_insensitive: bool,
) -> AHashMap<String, IndexedNode> {
    let mut map = AHashMap::with_capacity(snapshot.nodes.len());
    if snapshot.nodes.is_empty() {
        return map;
    }

    // DFS stack: (node_idx, relative_display_path)
    let mut stack: Vec<(u32, String)> = Vec::new();
    let root = &snapshot.nodes[0];
    let mut root_child = root.first_child;
    while root_child != NO_INDEX {
        if let Some(child_node) = snapshot.nodes.get(root_child as usize)
            && let Some(name) = snapshot.string_pool.get(child_node.name_id)
        {
            stack.push((root_child, name.replace('\\', "/")));
        }
        root_child = snapshot
            .nodes
            .get(root_child as usize)
            .map_or(NO_INDEX, |n| n.next_sibling);
    }

    while let Some((idx, rel_display)) = stack.pop() {
        let Some(node) = snapshot.nodes.get(idx as usize) else {
            continue;
        };
        let key = if case_insensitive {
            rel_display.to_ascii_lowercase()
        } else {
            rel_display.clone()
        };

        if node.is_directory() {
            let mut child = node.first_child;
            while child != NO_INDEX {
                if let Some(child_node) = snapshot.nodes.get(child as usize)
                    && let Some(child_name) = snapshot.string_pool.get(child_node.name_id)
                {
                    let cleaned_child = child_name.replace('\\', "/");
                    stack.push((child, format!("{rel_display}/{cleaned_child}")));
                }
                child = snapshot
                    .nodes
                    .get(child as usize)
                    .map_or(NO_INDEX, |n| n.next_sibling);
            }
        }

        map.insert(
            key,
            IndexedNode {
                idx,
                rel_display,
                is_dir: node.is_directory(),
                size: node.size,
                allocated: effective_alloc(node),
            },
        );
    }

    map
}

/// Compare `baseline` (`old`) and `current` (`new`) snapshots.
#[must_use]
pub fn diff_snapshots(
    baseline: &FileArenaSnapshot,
    current: &FileArenaSnapshot,
    options: &DiffOptions,
) -> SnapshotDiffReport {
    if baseline.nodes.is_empty() && current.nodes.is_empty() {
        return SnapshotDiffReport::default();
    }

    let old_root = if baseline.nodes.is_empty() {
        String::new()
    } else {
        clean_unc_path(&baseline.get_full_path(0)).into_owned()
    };
    let new_root = if current.nodes.is_empty() {
        String::new()
    } else {
        clean_unc_path(&current.get_full_path(0)).into_owned()
    };

    let case_insensitive = cfg!(windows) || old_root.contains(':') || new_root.contains(':');

    let (old_size, old_allocated, old_files) = baseline.nodes.first().map_or((0, 0, 0), |r| {
        (r.size, effective_alloc(r), u64::from(r.file_count))
    });
    let (new_size, new_allocated, new_files) = current.nodes.first().map_or((0, 0, 0), |r| {
        (r.size, effective_alloc(r), u64::from(r.file_count))
    });

    let mut summary = DiffSummary {
        old_root,
        new_root,
        old_size,
        new_size,
        delta_size: signed_delta(old_size, new_size),
        old_allocated,
        new_allocated,
        delta_allocated: signed_delta(old_allocated, new_allocated),
        old_files,
        new_files,
        delta_files: signed_delta(old_files, new_files),
        added_count: 0,
        removed_count: 0,
        grew_count: 0,
        shrank_count: 0,
    };

    let mut old_map = collect_reachable(baseline, case_insensitive);
    let new_map = collect_reachable(current, case_insensitive);

    let mut entries = Vec::new();

    for (key, new_item) in &new_map {
        if let Some(old_item) = old_map.remove(key) {
            let delta_size = signed_delta(old_item.size, new_item.size);
            let delta_allocated = signed_delta(old_item.allocated, new_item.allocated);
            if delta_size == 0 && delta_allocated == 0 {
                continue;
            }
            let primary_delta = if delta_allocated != 0 {
                delta_allocated
            } else {
                delta_size
            };
            let kind = if primary_delta > 0 {
                summary.grew_count += 1;
                DiffChangeKind::Grew
            } else {
                summary.shrank_count += 1;
                DiffChangeKind::Shrank
            };

            if !passes_filter(new_item.is_dir, delta_size, delta_allocated, options) {
                continue;
            }
            entries.push(DiffEntry {
                rel_path: new_item.rel_display.clone(),
                full_path: clean_unc_path(&current.get_full_path(new_item.idx)).into_owned(),
                is_dir: new_item.is_dir,
                kind,
                old_size: old_item.size,
                new_size: new_item.size,
                delta_size,
                old_allocated: old_item.allocated,
                new_allocated: new_item.allocated,
                delta_allocated,
                new_node_index: Some(new_item.idx),
            });
        } else {
            summary.added_count += 1;
            let delta_size = signed_delta(0, new_item.size);
            let delta_allocated = signed_delta(0, new_item.allocated);
            if !passes_filter(new_item.is_dir, delta_size, delta_allocated, options) {
                continue;
            }
            entries.push(DiffEntry {
                rel_path: new_item.rel_display.clone(),
                full_path: clean_unc_path(&current.get_full_path(new_item.idx)).into_owned(),
                is_dir: new_item.is_dir,
                kind: DiffChangeKind::Added,
                old_size: 0,
                new_size: new_item.size,
                delta_size,
                old_allocated: 0,
                new_allocated: new_item.allocated,
                delta_allocated,
                new_node_index: Some(new_item.idx),
            });
        }
    }

    for old_item in old_map.into_values() {
        summary.removed_count += 1;
        let delta_size = signed_delta(old_item.size, 0);
        let delta_allocated = signed_delta(old_item.allocated, 0);
        if !passes_filter(old_item.is_dir, delta_size, delta_allocated, options) {
            continue;
        }
        entries.push(DiffEntry {
            rel_path: old_item.rel_display,
            full_path: clean_unc_path(&baseline.get_full_path(old_item.idx)).into_owned(),
            is_dir: old_item.is_dir,
            kind: DiffChangeKind::Removed,
            old_size: old_item.size,
            new_size: 0,
            delta_size,
            old_allocated: old_item.allocated,
            new_allocated: 0,
            delta_allocated,
            new_node_index: None,
        });
    }

    sort_entries(&mut entries, options.sort);

    SnapshotDiffReport { summary, entries }
}

const fn passes_filter(
    is_dir: bool,
    delta_size: i64,
    delta_allocated: i64,
    options: &DiffOptions,
) -> bool {
    if is_dir && !options.include_dirs {
        return false;
    }
    if !is_dir && !options.include_files {
        return false;
    }
    let abs_alloc = delta_allocated.unsigned_abs();
    let abs_size = delta_size.unsigned_abs();
    let abs_max = if abs_alloc >= abs_size {
        abs_alloc
    } else {
        abs_size
    };
    abs_max >= options.min_abs_delta
}

fn sort_entries(entries: &mut [DiffEntry], order: DiffSortOrder) {
    match order {
        DiffSortOrder::LargestGrowth => {
            entries.sort_by(|a, b| {
                b.delta_allocated
                    .cmp(&a.delta_allocated)
                    .then_with(|| b.delta_size.cmp(&a.delta_size))
                    .then_with(|| a.rel_path.cmp(&b.rel_path))
            });
        }
        DiffSortOrder::LargestShrink => {
            entries.sort_by(|a, b| {
                a.delta_allocated
                    .cmp(&b.delta_allocated)
                    .then_with(|| a.delta_size.cmp(&b.delta_size))
                    .then_with(|| a.rel_path.cmp(&b.rel_path))
            });
        }
        DiffSortOrder::LargestAbsDelta => {
            entries.sort_by(|a, b| {
                b.delta_allocated
                    .unsigned_abs()
                    .cmp(&a.delta_allocated.unsigned_abs())
                    .then_with(|| {
                        b.delta_size
                            .unsigned_abs()
                            .cmp(&a.delta_size.unsigned_abs())
                    })
                    .then_with(|| a.rel_path.cmp(&b.rel_path))
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::arena::{NodeStorage, StringPool, precompute_dir_counts};

    fn build_snapshot(
        root: &str,
        items: &[(&str, bool, Option<u32>, u64, u64)],
    ) -> FileArenaSnapshot {
        let mut pool = StringPool::new();
        let root_id = pool.get_or_insert(root.as_bytes());
        let mut nodes = vec![FileNode::new(root_id, None, true, false, 0, 0)];

        for &(name, is_dir, parent, size, alloc) in items {
            let id = pool.get_or_insert(name.as_bytes());
            let idx = nodes.len() as u32;
            let p = parent.unwrap_or(0);
            let mut node = FileNode::new(id, Some(p), is_dir, false, 0, 0);
            node.size = size;
            node.allocated = alloc;
            let prev = nodes[p as usize].first_child;
            node.next_sibling = prev;
            nodes[p as usize].first_child = idx;
            nodes.push(node);
        }

        // Compute root totals from direct children
        let mut root_size = 0u64;
        let mut root_alloc = 0u64;
        let mut file_count = 0u32;
        for node in nodes.iter().skip(1) {
            if !node.is_directory() {
                file_count += 1;
            }
            if node.parent_opt() == Some(0) {
                root_size += node.size;
                root_alloc += node.allocated;
            }
        }
        nodes[0].size = root_size;
        nodes[0].allocated = root_alloc;
        nodes[0].file_count = file_count;

        let dir_counts = precompute_dir_counts(&nodes);
        FileArenaSnapshot {
            nodes: Arc::new(NodeStorage::Owned(nodes)),
            string_pool: Arc::new(pool),
            dir_counts: Arc::new(dir_counts),
        }
    }

    #[test]
    fn test_diff_snapshots_detects_growth_addition_and_removal() {
        let old_snap = build_snapshot(
            "C:\\Work",
            &[
                ("target", true, Some(0), 1000, 1024),
                ("old.log", false, Some(0), 500, 512),
                ("same.txt", false, Some(0), 100, 100),
            ],
        );
        let new_snap = build_snapshot(
            "\\\\?\\C:\\Work",
            &[
                ("target", true, Some(0), 5000, 5120),
                ("same.txt", false, Some(0), 100, 100),
                ("model.bin", false, Some(0), 2000, 2048),
            ],
        );

        let report = diff_snapshots(&old_snap, &new_snap, &DiffOptions::default());
        assert_eq!(
            report.summary.delta_allocated,
            (5120 + 100 + 2048) - (1024 + 512 + 100)
        );
        assert_eq!(report.summary.added_count, 1);
        assert_eq!(report.summary.removed_count, 1);
        assert_eq!(report.summary.grew_count, 1);
        assert_eq!(report.entries.len(), 3);

        // Largest growth first: target (+4096), model.bin (+2048), old.log (-512)
        assert_eq!(report.entries[0].rel_path, "target");
        assert_eq!(report.entries[0].kind, DiffChangeKind::Grew);
        assert_eq!(report.entries[0].delta_allocated, 4096);

        assert_eq!(report.entries[1].rel_path, "model.bin");
        assert_eq!(report.entries[1].kind, DiffChangeKind::Added);
        assert_eq!(report.entries[1].delta_allocated, 2048);

        assert_eq!(report.entries[2].rel_path, "old.log");
        assert_eq!(report.entries[2].kind, DiffChangeKind::Removed);
        assert_eq!(report.entries[2].delta_allocated, -512);
    }

    #[test]
    fn test_build_diff_treemap_items_skips_parent_dirs_and_classifies_four_kinds() {
        let old_snap = build_snapshot(
            "C:\\Work",
            &[
                ("src", true, Some(0), 2000, 2048),
                ("big.rs", false, Some(1), 1500, 1536),
                ("shrink.rs", false, Some(1), 500, 512),
                ("gone.tmp", false, Some(0), 800, 1024),
            ],
        );
        let new_snap = build_snapshot(
            "C:\\Work",
            &[
                ("src", true, Some(0), 4200, 4608),
                ("big.rs", false, Some(1), 4000, 4096),
                ("shrink.rs", false, Some(1), 200, 512 - 256),
                ("added.bin", false, Some(0), 3000, 3072),
            ],
        );

        let report = diff_snapshots(&old_snap, &new_snap, &DiffOptions::default());
        let items = build_diff_treemap_items(&report, DiffTreemapAreaMode::DeltaMagnitude, 100);

        // Parent dir "src" must be excluded because its child files are present.
        assert!(
            !items
                .iter()
                .any(|it| report.entries[it.entry_idx].rel_path == "src"),
            "Parent directory should not double-count descendant file areas"
        );
        assert_eq!(items.len(), 4);
        assert!(items.iter().any(|i| i.kind == DiffChangeKind::Added));
        assert!(items.iter().any(|i| i.kind == DiffChangeKind::Grew));
        assert!(items.iter().any(|i| i.kind == DiffChangeKind::Shrank));
        assert!(items.iter().any(|i| i.kind == DiffChangeKind::Removed));
        // Descending weight order: added.bin (+3072), big.rs (+2560), gone.tmp (-1024), shrink.rs (-256)
        assert_eq!(report.entries[items[0].entry_idx].rel_path, "added.bin");
        assert_eq!(items[0].weight, 3072);
        assert_eq!(items[3].weight, 256);
    }
}
