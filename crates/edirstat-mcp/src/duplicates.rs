//! Headless 3-phase BLAKE3 duplicate detector for `datatree-mcp`.
//!
//! Strictly skips dataless cloud placeholders (`FLAG_DATALESS`), symlinks,
//! special files, and permission-denied entries so cloud files are never
//! hydrated on disk.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use edirstat_core::{
    arena::{FileArenaSnapshot, NO_INDEX, clean_unc_path},
    file_id::get_file_id,
};
use rayon::prelude::*;

use crate::model::{DuplicateGroupView, DuplicatesPageView, clamp_limit};

const PARTIAL_EDGE_BYTES: u64 = 4096;

fn collect_reachable_files(snapshot: &FileArenaSnapshot, min_size: u64) -> Vec<u32> {
    let mut out = Vec::new();
    if snapshot.nodes.is_empty() {
        return out;
    }
    let mut stack = vec![0u32];
    while let Some(idx) = stack.pop() {
        let Some(node) = snapshot.nodes.get(idx as usize) else {
            continue;
        };
        if node.is_symlink() || node.is_special() || node.has_no_permission() {
            continue;
        }
        if node.is_directory() {
            let mut child = node.first_child;
            while child != NO_INDEX {
                stack.push(child);
                child = snapshot
                    .nodes
                    .get(child as usize)
                    .map_or(NO_INDEX, |n| n.next_sibling);
            }
        } else if !node.is_dataless() && node.size >= min_size && node.size > 0 {
            out.push(idx);
        }
    }
    out
}

fn partial_hash(path: &Path, expected_size: u64) -> Option<blake3::Hash> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() != expected_size {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 4096];

    if expected_size <= PARTIAL_EDGE_BYTES * 2 {
        loop {
            let n = file.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        return Some(hasher.finalize());
    }

    let head_len = usize::try_from(PARTIAL_EDGE_BYTES).unwrap_or(4096);
    file.read_exact(&mut buf[..head_len]).ok()?;
    hasher.update(&buf[..head_len]);

    file.seek(SeekFrom::End(
        -i64::try_from(PARTIAL_EDGE_BYTES).unwrap_or(4096),
    ))
    .ok()?;
    file.read_exact(&mut buf[..head_len]).ok()?;
    hasher.update(&buf[..head_len]);
    Some(hasher.finalize())
}

type FileId = (u64, u64);
type FullHashedItem = (u64, u32, String, blake3::Hash, FileId);
type FullHashMember = (u32, String, FileId);

fn full_hash_and_id(path: &Path, expected_size: u64) -> Option<(blake3::Hash, FileId)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() != expected_size {
        return None;
    }
    let file_id = get_file_id(path, &meta);
    let mut file = File::open(path).ok()?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some((hasher.finalize(), file_id))
}

#[must_use]
pub fn find_duplicates(
    snapshot: &FileArenaSnapshot,
    min_size: u64,
    offset: u32,
    limit: Option<u32>,
) -> DuplicatesPageView {
    let candidates = collect_reachable_files(snapshot, min_size.max(1));

    // Phase 1: group by exact logical size.
    let mut by_size: HashMap<u64, Vec<u32>> = HashMap::new();
    for idx in candidates {
        by_size
            .entry(snapshot.nodes[idx as usize].size)
            .or_default()
            .push(idx);
    }

    let size_groups: Vec<(u64, Vec<u32>)> = by_size
        .into_iter()
        .filter(|(_, group)| group.len() >= 2)
        .collect();

    // Phase 2: parallel partial-hash filter.
    let partial_candidates: Vec<(u64, u32, PathBufAlias, blake3::Hash)> = size_groups
        .par_iter()
        .flat_map_iter(|(size, indices)| {
            let size = *size;
            indices.iter().filter_map(move |&idx| {
                let raw_path = snapshot.get_full_path(idx);
                let hash = partial_hash(Path::new(&raw_path), size)?;
                Some((size, idx, raw_path, hash))
            })
        })
        .collect();

    let mut by_partial: HashMap<(u64, blake3::Hash), Vec<(u32, String)>> = HashMap::new();
    for (size, idx, raw_path, p_hash) in partial_candidates {
        by_partial
            .entry((size, p_hash))
            .or_default()
            .push((idx, raw_path));
    }

    let full_inputs: Vec<(u64, u32, String)> = by_partial
        .into_iter()
        .filter(|(_, list)| list.len() >= 2)
        .flat_map(|((size, _), list)| list.into_iter().map(move |(idx, p)| (size, idx, p)))
        .collect();

    // Phase 3: parallel full BLAKE3 hash + OS file-ID hardlink disambiguation.
    let full_hashed: Vec<FullHashedItem> = full_inputs
        .into_par_iter()
        .filter_map(|(size, idx, raw_path)| {
            let (hash, file_id) = full_hash_and_id(Path::new(&raw_path), size)?;
            Some((size, idx, raw_path, hash, file_id))
        })
        .collect();

    let mut by_full: HashMap<(u64, blake3::Hash), Vec<FullHashMember>> = HashMap::new();
    for (size, idx, raw_path, hash, file_id) in full_hashed {
        by_full
            .entry((size, hash))
            .or_default()
            .push((idx, raw_path, file_id));
    }

    let mut groups: Vec<DuplicateGroupView> = Vec::new();
    for ((size, _), mut members) in by_full {
        if members.len() < 2 {
            continue;
        }
        members.sort_by(|a, b| a.1.cmp(&b.1));

        // Count distinct underlying inodes/file-IDs; `(0, 0)` means unknown -> distinct.
        let mut distinct_inodes = 0u64;
        let mut seen_ids: HashSet<(u64, u64)> = HashSet::new();
        for &(_, _, fid) in &members {
            if fid == (0, 0) || seen_ids.insert(fid) {
                distinct_inodes += 1;
            }
        }
        if distinct_inodes < 2 {
            // Every entry is a hardlink to the exact same physical allocation: 0 wasted bytes.
            continue;
        }

        let first_idx = members[0].0 as usize;
        let alloc_each = {
            let a = snapshot.nodes[first_idx].allocated;
            if a > 0 { a } else { size }
        };
        let reclaimable_copies = distinct_inodes - 1;
        let reclaimable_size = size.saturating_mul(reclaimable_copies);
        let reclaimable_allocated = alloc_each.saturating_mul(reclaimable_copies);

        let files = members
            .into_iter()
            .map(|(_, p, _)| clean_unc_path(&p).into_owned())
            .collect();

        groups.push(DuplicateGroupView {
            size,
            allocated_each: alloc_each,
            distinct_inodes,
            reclaimable_size,
            reclaimable_allocated,
            files,
        });
    }

    groups.sort_by(|a, b| {
        b.reclaimable_allocated
            .cmp(&a.reclaimable_allocated)
            .then_with(|| b.reclaimable_size.cmp(&a.reclaimable_size))
    });

    let total_groups = groups.len() as u64;
    let total_reclaimable_size: u64 = groups.iter().map(|g| g.reclaimable_size).sum();
    let total_reclaimable_allocated: u64 = groups.iter().map(|g| g.reclaimable_allocated).sum();

    let limit = clamp_limit(limit);
    let start = (offset as usize).min(groups.len());
    let end = (start + limit as usize).min(groups.len());

    DuplicatesPageView {
        total_groups,
        total_reclaimable_size,
        total_reclaimable_allocated,
        offset,
        limit,
        groups: groups[start..end].to_vec(),
    }
}

type PathBufAlias = String;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use edirstat_core::arena::{FileNode, NodeStorage, StringPool, precompute_dir_counts};

    use super::*;

    #[test]
    fn test_find_duplicates_skips_dataless_and_finds_real_duplicates() -> std::io::Result<()> {
        let dir = std::env::temp_dir().join("datatree_mcp_dup_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let payload = vec![b'X'; 8192];
        std::fs::write(dir.join("a.bin"), &payload)?;
        std::fs::write(dir.join("b.bin"), &payload)?;
        std::fs::write(dir.join("cloud.bin"), &payload)?;

        let mut pool = StringPool::new();
        let r_id = pool.get_or_insert(dir.to_string_lossy().as_bytes());
        let a_id = pool.get_or_insert(b"a.bin");
        let b_id = pool.get_or_insert(b"b.bin");
        let c_id = pool.get_or_insert(b"cloud.bin");

        let mut root = FileNode::new(r_id, None, true, false, 0, 0);
        root.first_child = 1;
        let mut na = FileNode::new(a_id, Some(0), false, false, 0, 0);
        na.size = 8192;
        na.allocated = 8192;
        na.next_sibling = 2;
        let mut nb = FileNode::new(b_id, Some(0), false, false, 0, 0);
        nb.size = 8192;
        nb.allocated = 8192;
        nb.next_sibling = 3;
        let mut nc = FileNode::new(c_id, Some(0), false, false, 0, 0);
        nc.size = 8192;
        nc.allocated = 0;
        nc.flags |= FileNode::FLAG_DATALESS;

        let nodes = vec![root, na, nb, nc];
        let dir_counts = precompute_dir_counts(&nodes);
        let snap = FileArenaSnapshot {
            nodes: Arc::new(NodeStorage::Owned(nodes)),
            string_pool: Arc::new(pool),
            dir_counts: Arc::new(dir_counts),
        };

        let page = find_duplicates(&snap, 1024, 0, Some(10));
        assert_eq!(page.total_groups, 1);
        assert_eq!(page.groups[0].files.len(), 2);
        assert_eq!(page.total_reclaimable_allocated, 8192);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
