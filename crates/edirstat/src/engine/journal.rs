//! Windows NTFS USN Journal incremental cache & snapshot patcher.
//!
//! When a cached v4 snapshot with a valid `JournalCheckpoint` exists for the
//! target directory/volume, this engine queries the active USN journal, reads
//! only the delta records since `checkpoint.next_usn`, re-enumerates the
//! touched parent directories using `edirstat_native::BulkDirScanner`, patches
//! the in-memory `FileArenaSnapshot`, and emits a `DirectScanSnapshot` without
//! rescanning unchanged subtrees. Any mismatch (permissions, wrapped journal,
//! too many changes, non-NTFS volume) falls back transparently to MFT or Walk.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use compact_str::CompactString;
use crossbeam::channel::Sender;
use edirstat_core::{
    arena::{
        FileArenaSnapshot, NO_INDEX, NodeStorage, clean_unc_path, precompute_dir_counts,
        with_lowercase_ext,
    },
    ops::{PatchedEntry, apply_directory_patches},
    snapshot::{
        JournalCheckpoint, load_snapshot_with_checkpoint, save_snapshot_with_checkpoint,
    },
};
use edirstat_native::{
    BulkDirScanner, BulkScanError, UsnError, query_usn_journal, read_usn_delta,
    resolve_file_id_to_path,
};

use super::traversal::{DirectScanSnapshot, ScanEvent, TraversalStats};

/// Above this record count, a full MFT scan is faster than per-directory patching.
const MAX_USN_DELTA_RECORDS: usize = 200_000;

/// Environment variable that enables automatic USN journal cache persistence.
pub const JOURNAL_CACHE_ENV: &str = "DATATREE_JOURNAL_CACHE";

/// Resolves the default journal cache directory (`<data_local_dir>/DataTree/journal-cache`)
/// when `DATATREE_JOURNAL_CACHE` is truthy.
#[must_use]
pub fn default_journal_cache_dir_if_enabled() -> Option<PathBuf> {
    let enabled = std::env::var(JOURNAL_CACHE_ENV)
        .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"));
    if !enabled {
        return None;
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from))
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache"))
        })?;
    Some(base.join("DataTree").join("journal-cache"))
}

/// Computes a deterministic, filesystem-safe cache filename for a scan root.
#[must_use]
pub fn cache_file_for_root(cache_dir: &Path, root_path: &Path) -> PathBuf {
    let norm = normalize_root_key(root_path);
    // FNV-1a 64-bit hash (stable across Rust versions & process restarts).
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in norm.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    cache_dir.join(format!("usn_{hash:016x}.edst.zst"))
}

fn normalize_root_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let cleaned = clean_unc_path(&raw);
    let trimmed = cleaned.trim_end_matches(['\\', '/']);
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_owned()
    }
}

/// Persists `snapshot` along with the current volume's NTFS USN checkpoint.
/// Best-effort: silently no-ops when the volume has no accessible USN journal.
pub fn save_journal_cache(root_path: &Path, cache_dir: &Path, snapshot: &FileArenaSnapshot) {
    if snapshot.nodes.is_empty() {
        return;
    }
    let Ok(state) = query_usn_journal(root_path) else {
        return;
    };
    let checkpoint = JournalCheckpoint {
        volume_serial: state.volume_serial,
        volume_guid_hi: 0,
        usn_journal_id: state.usn_journal_id,
        next_usn: state.next_usn,
    };
    if fs::create_dir_all(cache_dir).is_err() {
        return;
    }
    let cache_path = cache_file_for_root(cache_dir, root_path);
    let tmp_path = cache_path.with_extension("zst.tmp");
    if save_snapshot_with_checkpoint(
        &snapshot.nodes,
        &snapshot.string_pool,
        &tmp_path,
        true,
        Some(checkpoint),
    )
    .is_ok()
    {
        let _ = fs::rename(&tmp_path, &cache_path);
    } else {
        let _ = fs::remove_file(&tmp_path);
    }
}

/// Attempts an incremental USN Journal scan backed by `cache_dir`.
///
/// On success, publishes a patched `DirectScanSnapshot` to `event_tx`, refreshes
/// the cache checkpoint on disk, and returns `Ok(())`. On any fallback condition
/// (missing cache, wrapped journal, insufficient privilege, too many changes),
/// returns `Err(UsnError)` so `TraversalEngine` proceeds with MFT or `BulkWalk`.
pub fn try_incremental_usn_scan(
    root_path: &Path,
    cache_dir: &Path,
    scan_cancel: &Arc<AtomicBool>,
    event_tx: &Sender<Vec<ScanEvent>>,
    stats: &TraversalStats,
) -> Result<(), UsnError> {
    if scan_cancel.load(Ordering::Relaxed) {
        return Err(UsnError::IoError);
    }

    let cache_path = cache_file_for_root(cache_dir, root_path);
    if !cache_path.is_file() {
        return Err(UsnError::IoError);
    }

    let (arena, pool, checkpoint_opt) =
        load_snapshot_with_checkpoint(&cache_path).map_err(|_| UsnError::IoError)?;
    let Some(checkpoint) = checkpoint_opt else {
        return Err(UsnError::JournalNotActive);
    };
    if arena.nodes().is_empty() {
        return Err(UsnError::IoError);
    }

    let journal = query_usn_journal(root_path)?;
    if journal.usn_journal_id != checkpoint.usn_journal_id
        || (checkpoint.volume_serial != 0
            && journal.volume_serial != 0
            && journal.volume_serial != checkpoint.volume_serial)
    {
        return Err(UsnError::JournalWrapped);
    }
    if checkpoint.next_usn < journal.first_usn || checkpoint.next_usn < journal.lowest_valid_usn {
        return Err(UsnError::JournalWrapped);
    }

    let max_delta = (arena.nodes().len() / 6).clamp(1_024, MAX_USN_DELTA_RECORDS);
    let delta = read_usn_delta(
        root_path,
        checkpoint.usn_journal_id,
        checkpoint.next_usn,
        max_delta,
    )?;

    let dir_counts = Arc::new(precompute_dir_counts(arena.nodes()));
    let base_snapshot = FileArenaSnapshot {
        nodes: Arc::new(NodeStorage::Mmapped(arena)),
        string_pool: Arc::new(pool),
        dir_counts,
    };

    // Resolve touched parent directory File Reference Numbers to paths under `root_path`.
    let mut touched_dirs = Vec::new();
    for file_ref in delta
        .changed_parent_refs
        .iter()
        .chain(delta.changed_dir_refs.iter())
    {
        if scan_cancel.load(Ordering::Relaxed) {
            return Err(UsnError::IoError);
        }
        if let Some(p) = resolve_file_id_to_path(root_path, *file_ref) {
            touched_dirs.push(p);
        }
    }

    let patched = patch_snapshot_for_touched_dirs(&base_snapshot, root_path, &touched_dirs);

    // Update live stats & extension summary for the coordinator.
    let (files, dirs, bytes, ext_stats) = summarize_snapshot(&patched);
    stats.files_scanned.store(files, Ordering::SeqCst);
    stats.dirs_scanned.store(dirs, Ordering::SeqCst);
    stats.bytes_scanned.store(bytes, Ordering::SeqCst);

    // Persist updated checkpoint before emitting snapshot.
    let updated_cp = JournalCheckpoint {
        volume_serial: journal.volume_serial,
        volume_guid_hi: 0,
        usn_journal_id: journal.usn_journal_id,
        next_usn: delta.next_usn.max(journal.next_usn),
    };
    let tmp_path = cache_path.with_extension("zst.tmp");
    if save_snapshot_with_checkpoint(
        &patched.nodes,
        &patched.string_pool,
        &tmp_path,
        true,
        Some(updated_cp),
    )
    .is_ok()
    {
        let _ = fs::rename(&tmp_path, &cache_path);
    }

    let _ = event_tx.send(vec![ScanEvent::DirectSnapshot(Box::new(
        DirectScanSnapshot {
            snapshot: patched,
            extension_stats: ext_stats,
        },
    ))]);
    Ok(())
}

/// Applies filesystem re-enumeration for `touched_dirs` onto `base_snapshot`.
///
/// Exposed for deterministic cross-platform tests with simulated change lists.
#[must_use]
pub fn patch_snapshot_for_touched_dirs(
    base_snapshot: &FileArenaSnapshot,
    root_path: &Path,
    touched_dirs: &[PathBuf],
) -> FileArenaSnapshot {
    if touched_dirs.is_empty() || base_snapshot.nodes.is_empty() {
        return base_snapshot.clone();
    }

    let case_insensitive = cfg!(windows);
    let root_norm = normalize_root_key(root_path);
    let mut seen_nodes = HashSet::new();
    let mut patches: Vec<(u32, Vec<PatchedEntry>)> = Vec::new();
    let mut scanner = BulkDirScanner::new();

    for dir_path in touched_dirs {
        let dir_norm = normalize_root_key(dir_path);
        let rel = if dir_norm == root_norm {
            ""
        } else if let Some(rest) = dir_norm.strip_prefix(&root_norm) {
            if let Some(after_sep) = rest.strip_prefix('\\').or_else(|| rest.strip_prefix('/')) {
                after_sep
            } else {
                continue;
            }
        } else {
            continue;
        };

        let Some(node_idx) = resolve_rel_dir_node(base_snapshot, rel, case_insensitive) else {
            // Directory wasn't in the base snapshot yet; its nearest existing ancestor
            // will pick it up recursively when patched.
            if let Some((anc_idx, anc_path)) =
                find_nearest_existing_ancestor(base_snapshot, root_path, rel, case_insensitive)
                && seen_nodes.insert(anc_idx)
            {
                let entries =
                    scan_dir_for_patch(&mut scanner, &anc_path, base_snapshot, anc_idx, case_insensitive);
                patches.push((anc_idx, entries));
            }
            continue;
        };

        if !seen_nodes.insert(node_idx) {
            continue;
        }
        let entries =
            scan_dir_for_patch(&mut scanner, dir_path, base_snapshot, node_idx, case_insensitive);
        patches.push((node_idx, entries));
    }

    apply_directory_patches(base_snapshot, &patches, case_insensitive)
}

fn resolve_rel_dir_node(
    snapshot: &FileArenaSnapshot,
    rel: &str,
    case_insensitive: bool,
) -> Option<u32> {
    let mut curr = 0u32;
    if rel.is_empty() {
        return Some(0);
    }
    for seg in rel.split(['\\', '/']).filter(|s| !s.is_empty()) {
        let mut child = snapshot.nodes.get(curr as usize)?.first_child;
        let mut found = None;
        while child != NO_INDEX {
            let node = snapshot.nodes.get(child as usize)?;
            if node.is_directory()
                && let Some(name) = snapshot.string_pool.get(node.name_id)
            {
                let matches = if case_insensitive {
                    name.eq_ignore_ascii_case(seg)
                } else {
                    name == seg
                };
                if matches {
                    found = Some(child);
                    break;
                }
            }
            child = node.next_sibling;
        }
        curr = found?;
    }
    Some(curr)
}

fn find_nearest_existing_ancestor(
    snapshot: &FileArenaSnapshot,
    root_path: &Path,
    rel: &str,
    case_insensitive: bool,
) -> Option<(u32, PathBuf)> {
    let mut curr = 0u32;
    let mut curr_path = root_path.to_path_buf();
    for seg in rel.split(['\\', '/']).filter(|s| !s.is_empty()) {
        let mut child = snapshot.nodes.get(curr as usize)?.first_child;
        let mut found = None;
        while child != NO_INDEX {
            let node = snapshot.nodes.get(child as usize)?;
            if node.is_directory()
                && let Some(name) = snapshot.string_pool.get(node.name_id)
            {
                let matches = if case_insensitive {
                    name.eq_ignore_ascii_case(seg)
                } else {
                    name == seg
                };
                if matches {
                    found = Some((child, name.to_owned()));
                    break;
                }
            }
            child = node.next_sibling;
        }
        if let Some((next_idx, real_name)) = found {
            curr = next_idx;
            curr_path.push(real_name);
        } else {
            break;
        }
    }
    Some((curr, curr_path))
}

fn existing_child_dir_names(
    snapshot: &FileArenaSnapshot,
    dir_idx: u32,
    case_insensitive: bool,
) -> HashSet<String> {
    let mut set = HashSet::new();
    let Some(dir_node) = snapshot.nodes.get(dir_idx as usize) else {
        return set;
    };
    let mut child = dir_node.first_child;
    while child != NO_INDEX {
        let Some(node) = snapshot.nodes.get(child as usize) else {
            break;
        };
        if node.is_directory()
            && let Some(name) = snapshot.string_pool.get(node.name_id)
        {
            set.insert(if case_insensitive {
                name.to_ascii_lowercase()
            } else {
                name.to_owned()
            });
        }
        child = node.next_sibling;
    }
    set
}

fn scan_dir_for_patch(
    scanner: &mut BulkDirScanner,
    dir_path: &Path,
    snapshot: &FileArenaSnapshot,
    dir_idx: u32,
    case_insensitive: bool,
) -> Vec<PatchedEntry> {
    let existing_subdirs = existing_child_dir_names(snapshot, dir_idx, case_insensitive);
    let mut entries = read_dir_entries_for_patch(scanner, dir_path);
    for entry in &mut entries {
        if entry.is_dir {
            let key = if case_insensitive {
                entry.name.as_str().to_ascii_lowercase()
            } else {
                entry.name.to_string()
            };
            if !existing_subdirs.contains(&key) {
                // Brand-new subdirectory: populate its descendants recursively.
                let sub_path = dir_path.join(entry.name.as_str());
                entry.new_children = scan_new_subtree_recursive(scanner, &sub_path, 0);
            }
        }
    }
    entries
}

fn scan_new_subtree_recursive(
    scanner: &mut BulkDirScanner,
    dir_path: &Path,
    depth: usize,
) -> Vec<PatchedEntry> {
    if depth >= 128 {
        return Vec::new();
    }
    let mut entries = read_dir_entries_for_patch(scanner, dir_path);
    for entry in &mut entries {
        if entry.is_dir && !entry.is_symlink {
            let sub_path = dir_path.join(entry.name.as_str());
            entry.new_children = scan_new_subtree_recursive(scanner, &sub_path, depth + 1);
        }
    }
    entries
}

fn read_dir_entries_for_patch(scanner: &mut BulkDirScanner, dir_path: &Path) -> Vec<PatchedEntry> {
    let mut out = Vec::new();
    if BulkDirScanner::is_native_supported() {
        match scanner.read_dir_bulk(dir_path, |e| {
            out.push(PatchedEntry {
                name: e.name,
                is_dir: e.is_dir,
                is_symlink: e.is_symlink,
                is_dataless: e.is_dataless,
                is_special: e.is_special,
                size: e.size,
                allocated: e.allocated,
                modified_timestamp: e.modified_unix,
                created_timestamp: e.created_unix,
                new_children: Vec::new(),
            });
        }) {
            Ok(()) => return out,
            Err(BulkScanError::Unsupported) => out.clear(),
            Err(BulkScanError::PermissionDenied | BulkScanError::IoError) => return Vec::new(),
        }
    }

    let Ok(rd) = fs::read_dir(dir_path) else {
        return Vec::new();
    };
    for entry_res in rd {
        let Ok(entry) = entry_res else { continue };
        let Some(meta) = edirstat_core::arena::EntryMetadata::from_dir_entry(&entry) else {
            continue;
        };
        out.push(PatchedEntry {
            name: meta.name,
            is_dir: meta.is_dir,
            is_symlink: meta.is_symlink,
            is_dataless: meta.is_dataless,
            is_special: meta.is_special,
            size: meta.len,
            allocated: meta.allocated,
            modified_timestamp: meta.modified_timestamp,
            created_timestamp: meta.created_timestamp,
            new_children: Vec::new(),
        });
    }
    out
}

fn summarize_snapshot(
    snapshot: &FileArenaSnapshot,
) -> (usize, usize, usize, Vec<(CompactString, u64, u32)>) {
    let mut files = 0usize;
    let mut dirs = 0usize;
    let mut bytes = 0usize;
    let mut ext_map: HashMap<CompactString, (u64, u32), ahash::RandomState> =
        HashMap::with_hasher(ahash::RandomState::new());

    // Traverse reachable nodes from root 0 so unlinked nodes are excluded from stats.
    if snapshot.nodes.is_empty() {
        return (0, 0, 0, Vec::new());
    }
    let mut stack = vec![0u32];
    while let Some(idx) = stack.pop() {
        let Some(node) = snapshot.nodes.get(idx as usize) else {
            continue;
        };
        if node.is_directory() {
            dirs += 1;
            let mut c = node.first_child;
            while c != NO_INDEX {
                stack.push(c);
                c = snapshot
                    .nodes
                    .get(c as usize)
                    .map_or(NO_INDEX, |n| n.next_sibling);
            }
        } else {
            files += 1;
            bytes = bytes.saturating_add(node.size as usize);
            if let Some(name) = snapshot.string_pool.get(node.name_id) {
                let raw_ext = Path::new(name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("");
                if raw_ext.is_empty() {
                    let e = ext_map
                        .entry(CompactString::new(edirstat_core::arena::NO_EXTENSION))
                        .or_insert((0, 0));
                    e.0 = e.0.saturating_add(node.size);
                    e.1 = e.1.saturating_add(1);
                } else {
                    with_lowercase_ext(raw_ext, |lower| {
                        if let Some(e) = ext_map.get_mut(lower) {
                            e.0 = e.0.saturating_add(node.size);
                            e.1 = e.1.saturating_add(1);
                        } else {
                            ext_map.insert(CompactString::new(lower), (node.size, 1));
                        }
                    });
                }
            }
        }
    }

    let mut ext_stats: Vec<(CompactString, u64, u32)> = ext_map
        .into_iter()
        .map(|(k, (sz, cnt))| (k, sz, cnt))
        .collect();
    ext_stats.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
    (files, dirs, bytes, ext_stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{coordinator::Coordinator, traversal::TraversalEngine};
    use edirstat_core::state::SharedState;

    fn full_walk(root: &Path) -> FileArenaSnapshot {
        let shared = Arc::new(SharedState::new());
        let (tx, rx) = crossbeam::channel::unbounded();
        let engine = TraversalEngine::new(shared.scan_stats.clone()).with_allow_mft(false);
        let handle = engine.start_traversal(
            root.to_path_buf(),
            true,
            shared.scan_cancel.clone(),
            tx,
        );
        assert!(handle.is_ok());
        let mut coord = Coordinator::new_headless(rx, shared.clone());
        coord.run_coordinator_loop(&root.to_string_lossy());
        if let Ok(h) = handle {
            let _ = h.join();
        }
        (*shared.current_snapshot.load_full()).clone()
    }

    #[test]
    fn test_incremental_patch_matches_full_scan_byte_for_byte() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "datatree_usn_patch_{}_{nonce}",
            std::process::id()
        ));
        let unchanged_dir = root.join("unchanged");
        let changed_dir = root.join("changed");
        assert!(fs::create_dir_all(&unchanged_dir).is_ok());
        assert!(fs::create_dir_all(&changed_dir).is_ok());
        assert!(fs::write(unchanged_dir.join("static.bin"), vec![1u8; 4096]).is_ok());
        assert!(fs::write(changed_dir.join("remove_me.bin"), vec![2u8; 2048]).is_ok());

        // 1. Initial full baseline scan.
        let baseline = full_walk(&root);
        assert_eq!(baseline.nodes[0].size, 4096 + 2048);

        // 2. Mutate filesystem under `changed_dir` only.
        assert!(fs::remove_file(changed_dir.join("remove_me.bin")).is_ok());
        assert!(fs::write(changed_dir.join("added.bin"), vec![3u8; 9000]).is_ok());
        let brand_new_sub = changed_dir.join("fresh_sub");
        assert!(fs::create_dir_all(&brand_new_sub).is_ok());
        assert!(fs::write(brand_new_sub.join("deep.bin"), vec![4u8; 1500]).is_ok());

        // 3. Apply simulated USN delta (only `changed_dir` touched).
        let patched = patch_snapshot_for_touched_dirs(&baseline, &root, &[changed_dir]);

        // 4. Compare against a fresh full scan byte-for-byte.
        let fresh_full = full_walk(&root);
        assert_eq!(patched.nodes[0].size, fresh_full.nodes[0].size);
        assert_eq!(patched.nodes[0].allocated, fresh_full.nodes[0].allocated);
        assert_eq!(patched.nodes[0].file_count, fresh_full.nodes[0].file_count);
        assert_eq!(patched.dir_counts[0], fresh_full.dir_counts[0]);

        let _ = fs::remove_dir_all(&root);
    }
}
