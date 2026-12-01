use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use compact_str::CompactString;
use crossbeam::{
    channel::Sender,
    deque::{Injector, Worker},
};
use parking_lot::{Condvar, Mutex};
use smallvec::SmallVec;

pub use edirstat_core::{
    file_id::get_file_id,
    state::TraversalStats,
    state::{SCAN_ENGINE_MFT, SCAN_ENGINE_WALK},
};

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct LocalId(pub u32);

#[derive(Clone)]
pub struct ScanTask {
    pub path: PathBuf,
    pub parent_id: LocalId,
    pub worker_id: u8,
    pub ancestors: SmallVec<[(u64, u64); 16]>,
}

/// Pre-built snapshot produced directly by a bulk engine (such as the NTFS MFT
/// scanner), bypassing per-entry channel serialization and string re-interning.
pub struct DirectScanSnapshot {
    pub snapshot: crate::arena::FileArenaSnapshot,
    pub extension_stats: Vec<(CompactString, u64, u32)>,
}

pub enum ScanEvent {
    DirDiscovered {
        parent_worker_id: u8,
        child_worker_id: u8,
        local_parent_id: LocalId,
        local_child_id: LocalId,
        name: CompactString,
        modified_timestamp: u32,
        created_timestamp: u32,
        no_permission: bool,
    },
    FileDiscovered {
        parent_worker_id: u8,
        local_parent_id: LocalId,
        name: CompactString,
        size: u64,
        allocated: u64,
        is_symlink: bool,
        is_dataless: bool,
        is_special: bool,
        modified_timestamp: u32,
        created_timestamp: u32,
        no_permission: bool,
    },
    PermissionDenied {
        worker_id: u8,
        local_id: LocalId,
    },
    DirectSnapshot(Box<DirectScanSnapshot>),
}

pub struct TraversalEngine {
    num_threads: usize,
    stats: TraversalStats,
}

impl Default for TraversalEngine {
    fn default() -> Self {
        Self::new(TraversalStats::default())
    }
}

impl TraversalEngine {
    #[must_use]
    pub fn new(stats: TraversalStats) -> Self {
        let cores = thread::available_parallelism().map_or(4, std::num::NonZero::get);
        // On Windows, NTFS kernel directory-enumeration locks and filesystem
        // minifilters saturate around 8 concurrent walkers; spawning 16-32 threads
        // triggers heavy kernel lock contention and thread-spawn overhead.
        #[cfg(target_os = "windows")]
        let num_threads = cores.clamp(4, 8);
        #[cfg(not(target_os = "windows"))]
        let num_threads = cores;
        Self { num_threads, stats }
    }

    #[must_use]
    pub const fn stats(&self) -> &TraversalStats {
        &self.stats
    }

    #[must_use]
    pub const fn num_threads(&self) -> usize {
        self.num_threads
    }

    pub fn start_traversal(
        &self,
        root_path: PathBuf,
        same_filesystem: bool,
        scan_cancel: Arc<AtomicBool>,
        event_tx: Sender<Vec<ScanEvent>>,
    ) -> Result<thread::JoinHandle<()>, crate::EdirstatError> {
        let num_threads = self.num_threads;
        let stats = self.stats.clone();

        let handle = thread::spawn(move || {
            // Run MFT parser directly if target is a file named "$MFT" (case-insensitive)
            let is_mft_file = root_path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("$mft"));

            if is_mft_file {
                match super::mft::try_scan_mft(&root_path, &scan_cancel.clone(), &event_tx, &stats)
                {
                    Ok(()) => {
                        stats.scan_engine.store(SCAN_ENGINE_MFT, Ordering::SeqCst);
                        return;
                    }
                    Err(_) => {
                        stats.reset();
                    }
                }
            }

            // Attempt raw MFT parsing on Windows directly (opening `\\.\X:` fails in microseconds
            // without admin rights, avoiding an expensive `sysinfo::Disks` refresh on every scan;
            // the NTFS signature is verified from the boot sector inside `try_scan_mft`).
            #[cfg(target_os = "windows")]
            {
                match super::mft::try_scan_mft(&root_path, &scan_cancel, &event_tx, &stats) {
                    Ok(()) => {
                        stats.scan_engine.store(SCAN_ENGINE_MFT, Ordering::SeqCst);
                        return;
                    }
                    Err(_) => {
                        stats.reset();
                    }
                }
            }

            // Attempt raw MFT parsing on Linux only if partition is detected as NTFS
            #[cfg(target_os = "linux")]
            {
                if super::mft::is_ntfs(&root_path) {
                    match super::mft::try_scan_mft(&root_path, &scan_cancel, &event_tx, &stats) {
                        Ok(()) => {
                            stats.scan_engine.store(SCAN_ENGINE_MFT, Ordering::SeqCst);
                            return;
                        }
                        Err(_) => {
                            stats.reset();
                        }
                    }
                }
            }

            stats.scan_engine.store(SCAN_ENGINE_WALK, Ordering::SeqCst);

            // Setup global injector for starting task
            let injector = Arc::new(Injector::new());

            // Build initial scan task
            let root_id = (0, 0);
            let root_metadata = fs::metadata(&root_path);
            let root_file_id = root_metadata
                .as_ref()
                .map_or(root_id, |m| get_file_id(&root_path, m));
            let (expected_device_id, allowed_secondary_device_id) = if same_filesystem {
                (
                    root_metadata
                        .as_ref()
                        .map(|m| get_device_id(&root_path, m))
                        .ok(),
                    get_secondary_device_id(&root_path),
                )
            } else {
                (None, None)
            };

            let mut initial_ancestors = SmallVec::new();
            if root_file_id != (0, 0) {
                initial_ancestors.push(root_file_id);
            }

            let initial_task = ScanTask {
                path: root_path,
                parent_id: LocalId(0),
                worker_id: 0,
                ancestors: initial_ancestors,
            };
            injector.push(initial_task);

            // Create local worker queues (LIFO for depth-first locality, peers steal shallowest FIFO end)
            let mut workers = Vec::with_capacity(num_threads);
            let mut stealers = Vec::with_capacity(num_threads);
            for _ in 0..num_threads {
                let w = Worker::new_lifo();
                let s = w.stealer();
                workers.push(w);
                stealers.push(s);
            }

            let stealers = Arc::new(stealers);
            // In-flight task count: number of tasks currently queued in `injector`
            // or any `local_worker`, plus tasks currently owned by an active worker
            // (which may expand into its thread-private stack before decrementing).
            // Incremented *before* publishing tasks to `local_worker`, decremented
            // only once the worker finishes its task and drains its private stack.
            let in_flight_tasks = Arc::new(AtomicUsize::new(1)); // the root task
            let done = Arc::new(AtomicBool::new(false));
            let idle_workers = Arc::new(AtomicUsize::new(0));
            let wake_mutex = Arc::new(Mutex::new(()));
            let wake_cvar = Arc::new(Condvar::new());

            let mut thread_handles = Vec::with_capacity(num_threads);

            for (worker_idx, local_worker) in workers.into_iter().enumerate() {
                let stealers = stealers.clone();
                let injector = injector.clone();
                let in_flight_tasks = in_flight_tasks.clone();
                let done = done.clone();
                let idle_workers = idle_workers.clone();
                let wake_mutex = wake_mutex.clone();
                let wake_cvar = wake_cvar.clone();
                let event_tx = event_tx.clone();
                let scan_cancel = scan_cancel.clone();
                let stats = stats.clone();

                thread_handles.push(thread::spawn(move || {
                    let mut ctx = WorkerContext::new(
                        worker_idx as u8,
                        &event_tx,
                        &local_worker,
                        &stats,
                        &scan_cancel,
                        &in_flight_tasks,
                        &idle_workers,
                        &wake_cvar,
                        expected_device_id,
                        allowed_secondary_device_id,
                    );

                    let num_stealers = stealers.len();
                    let mut steal_start = (worker_idx + 1) % num_stealers.max(1);

                    loop {
                        if ctx.scan_cancel.load(Ordering::Relaxed) {
                            done.store(true, Ordering::Release);
                            let _g = wake_mutex.lock();
                            wake_cvar.notify_all();
                            break;
                        }
                        if done.load(Ordering::Acquire) {
                            break;
                        }

                        // Find a task from local deque, global injector, or peer stealers
                        let task_opt = ctx.local_worker.pop().or_else(|| {
                            loop {
                                match injector.steal_batch_and_pop(ctx.local_worker) {
                                    crossbeam::deque::Steal::Success(t) => return Some(t),
                                    crossbeam::deque::Steal::Empty => break,
                                    crossbeam::deque::Steal::Retry => {}
                                }
                            }

                            for offset in 0..num_stealers {
                                let idx = (steal_start + offset) % num_stealers;
                                if idx == worker_idx {
                                    continue;
                                }
                                loop {
                                    match stealers[idx].steal_batch_and_pop(ctx.local_worker) {
                                        crossbeam::deque::Steal::Success(t) => {
                                            steal_start = (idx + 1) % num_stealers;
                                            return Some(t);
                                        }
                                        crossbeam::deque::Steal::Empty => break,
                                        crossbeam::deque::Steal::Retry => {}
                                    }
                                }
                            }
                            None
                        });

                        if let Some(task) = task_opt {
                            ctx.private_stack.push(task);
                            while let Some(curr_task) = ctx.private_stack.pop() {
                                if ctx.scan_cancel.load(Ordering::Relaxed) {
                                    ctx.private_stack.clear();
                                    done.store(true, Ordering::Release);
                                    let _g = wake_mutex.lock();
                                    wake_cvar.notify_all();
                                    break;
                                }
                                scan_directory(&curr_task, &mut ctx);
                                ctx.maybe_share_private_work();
                            }

                            if in_flight_tasks.fetch_sub(1, Ordering::AcqRel) == 1 {
                                done.store(true, Ordering::Release);
                                let _g = wake_mutex.lock();
                                wake_cvar.notify_all();
                            }
                        } else {
                            if in_flight_tasks.load(Ordering::Acquire) == 0 {
                                done.store(true, Ordering::Release);
                                let _g = wake_mutex.lock();
                                wake_cvar.notify_all();
                                break;
                            }

                            // Brief spin/yield before parking on the condvar to avoid
                            // OS timer quantum latency (~15.6 ms sleep on Windows).
                            let mut found_hint = false;
                            for spin in 0..10 {
                                if done.load(Ordering::Acquire)
                                    || in_flight_tasks.load(Ordering::Acquire) == 0
                                    || !injector.is_empty()
                                {
                                    found_hint = true;
                                    break;
                                }
                                if spin < 6 {
                                    std::hint::spin_loop();
                                } else {
                                    thread::yield_now();
                                }
                            }
                            if found_hint {
                                continue;
                            }

                            idle_workers.fetch_add(1, Ordering::AcqRel);
                            {
                                let mut guard = wake_mutex.lock();
                                if !done.load(Ordering::Acquire)
                                    && in_flight_tasks.load(Ordering::Acquire) > 0
                                    && injector.is_empty()
                                {
                                    let _ =
                                        wake_cvar.wait_for(&mut guard, Duration::from_micros(500));
                                }
                            }
                            idle_workers.fetch_sub(1, Ordering::AcqRel);
                        }
                    }

                    // Flush remaining stats and events
                    ctx.flush_stats();
                    ctx.flush();
                }));
            }

            // Wait for all worker threads to finish
            for handle in thread_handles {
                let _ = handle.join();
            }
        });

        Ok(handle)
    }
}

const WALK_BATCH_SIZE: usize = 1024;
const WALK_INITIAL_BATCH_CAP: usize = 256;
const LOCAL_FILES_STAT_FLUSH: usize = 512;
const LOCAL_DIRS_STAT_FLUSH: usize = 64;

struct WorkerContext<'a> {
    worker_id: u8,
    local_id_counter: u32,
    event_buffer: Vec<ScanEvent>,
    private_stack: Vec<ScanTask>,
    local_files: usize,
    local_dirs: usize,
    local_bytes: usize,
    event_tx: &'a Sender<Vec<ScanEvent>>,
    local_worker: &'a Worker<ScanTask>,
    stats: &'a TraversalStats,
    scan_cancel: &'a Arc<AtomicBool>,
    in_flight_tasks: &'a AtomicUsize,
    idle_workers: &'a AtomicUsize,
    wake_cvar: &'a Condvar,
    expected_device_id: Option<u64>,
    allowed_secondary_device_id: Option<u64>,
}

impl<'a> WorkerContext<'a> {
    #[expect(clippy::too_many_arguments)]
    fn new(
        worker_id: u8,
        event_tx: &'a Sender<Vec<ScanEvent>>,
        local_worker: &'a Worker<ScanTask>,
        stats: &'a TraversalStats,
        scan_cancel: &'a Arc<AtomicBool>,
        in_flight_tasks: &'a AtomicUsize,
        idle_workers: &'a AtomicUsize,
        wake_cvar: &'a Condvar,
        expected_device_id: Option<u64>,
        allowed_secondary_device_id: Option<u64>,
    ) -> Self {
        Self {
            worker_id,
            local_id_counter: 1, // Root is 0, workers start generating local child IDs
            event_buffer: Vec::with_capacity(WALK_INITIAL_BATCH_CAP),
            private_stack: Vec::with_capacity(64),
            local_files: 0,
            local_dirs: 0,
            local_bytes: 0,
            event_tx,
            local_worker,
            stats,
            scan_cancel,
            in_flight_tasks,
            idle_workers,
            wake_cvar,
            expected_device_id,
            allowed_secondary_device_id,
        }
    }

    #[inline]
    fn emit_event(&mut self, event: ScanEvent) {
        self.event_buffer.push(event);
        if self.event_buffer.len() >= WALK_BATCH_SIZE {
            let batch = std::mem::replace(
                &mut self.event_buffer,
                Vec::with_capacity(WALK_INITIAL_BATCH_CAP),
            );
            let _ = self.event_tx.send(batch);
        }
    }

    #[inline]
    fn flush(&mut self) {
        if !self.event_buffer.is_empty() {
            let batch = std::mem::replace(
                &mut self.event_buffer,
                Vec::with_capacity(WALK_INITIAL_BATCH_CAP),
            );
            let _ = self.event_tx.send(batch);
        }
    }

    #[inline]
    fn flush_stats(&mut self) {
        if self.local_files > 0 {
            self.stats
                .files_scanned
                .fetch_add(self.local_files, Ordering::Relaxed);
            self.stats
                .bytes_scanned
                .fetch_add(self.local_bytes, Ordering::Relaxed);
            self.local_files = 0;
            self.local_bytes = 0;
        }
        if self.local_dirs > 0 {
            self.stats
                .dirs_scanned
                .fetch_add(self.local_dirs, Ordering::Relaxed);
            self.local_dirs = 0;
        }
    }

    /// Publishes tasks to the shared work-stealing deque.
    ///
    /// Flushes `event_buffer` *before* pushing so that every shared task's
    /// `DirDiscovered` event is guaranteed to precede its children in `event_tx`.
    /// Increments `in_flight_tasks` *before* pushing so peers cannot race the
    /// termination counter down to zero.
    fn publish_shared_tasks<I>(&mut self, tasks: I, count: usize)
    where
        I: IntoIterator<Item = ScanTask>,
    {
        if count == 0 {
            return;
        }
        self.flush();
        self.in_flight_tasks.fetch_add(count, Ordering::AcqRel);
        for task in tasks {
            self.local_worker.push(task);
        }
        if self.idle_workers.load(Ordering::Relaxed) > 0 {
            if count == 1 {
                self.wake_cvar.notify_one();
            } else {
                self.wake_cvar.notify_all();
            }
        }
    }

    /// If peer workers are idle while we have accumulated work on our private
    /// stack, offload the shallowest half (bottom of stack = largest subtrees)
    /// to our stealable deque.
    #[inline]
    fn maybe_share_private_work(&mut self) {
        let len = self.private_stack.len();
        if len > 1 && self.idle_workers.load(Ordering::Relaxed) > 0 {
            let share_count = len / 2;
            self.flush();
            self.in_flight_tasks
                .fetch_add(share_count, Ordering::AcqRel);
            for task in self.private_stack.drain(..share_count) {
                self.local_worker.push(task);
            }
            if share_count == 1 {
                self.wake_cvar.notify_one();
            } else {
                self.wake_cvar.notify_all();
            }
        }
    }

    #[inline]
    const fn next_local_id(&mut self) -> LocalId {
        let id = LocalId(self.local_id_counter);
        self.local_id_counter += 1;
        id
    }
}

fn scan_directory(task: &ScanTask, ctx: &mut WorkerContext<'_>) {
    if ctx.scan_cancel.load(Ordering::Relaxed) {
        return;
    }
    let dir_path = &task.path;
    let parent_local_id = task.parent_id;

    // Try reading directory entries (single syscall on error path)
    let entries = match fs::read_dir(dir_path) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                ctx.emit_event(ScanEvent::PermissionDenied {
                    worker_id: task.worker_id,
                    local_id: parent_local_id,
                });
            }
            return;
        }
    };

    ctx.local_dirs += 1;
    if ctx.local_dirs >= LOCAL_DIRS_STAT_FLUSH {
        ctx.stats
            .dirs_scanned
            .fetch_add(ctx.local_dirs, Ordering::Relaxed);
        ctx.local_dirs = 0;
    }

    let mut subdirs: SmallVec<[ScanTask; 8]> = SmallVec::new();

    for (entry_idx, entry_res) in entries.enumerate() {
        if entry_idx % 256 == 0 && ctx.scan_cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(entry) = entry_res else { continue };

        let Some(meta) = crate::arena::EntryMetadata::from_dir_entry(&entry) else {
            continue;
        };

        // Check if directory
        if meta.is_dir {
            // Skip virtual filesystems, device nodes, network mounts, and macOS APFS
            // sub-volume mirror mount points when scanning the system root.
            #[cfg(unix)]
            if should_skip_root_entry(&task.path, meta.name.as_str()) {
                continue;
            }

            // Mount Point / Device boundary safety protection check
            if ctx.expected_device_id.is_some()
                && is_device_boundary_crossed(
                    ctx.expected_device_id,
                    ctx.allowed_secondary_device_id,
                    meta.file_id.0,
                )
            {
                continue;
            }

            // Cycle Detection
            if meta.file_id != (0, 0) && task.ancestors.contains(&meta.file_id) {
                continue;
            }

            // Assign new local ID
            let child_local_id = ctx.next_local_id();

            // Buffer directory discovery event (flushed only if shared with peers)
            ctx.emit_event(ScanEvent::DirDiscovered {
                parent_worker_id: task.worker_id,
                child_worker_id: ctx.worker_id,
                local_parent_id: parent_local_id,
                local_child_id: child_local_id,
                name: meta.name,
                modified_timestamp: meta.modified_timestamp,
                created_timestamp: meta.created_timestamp,
                no_permission: meta.no_permission,
            });

            // Build child task (avoid cloning ancestors when empty)
            let new_ancestors = if meta.file_id != (0, 0) {
                let mut a = task.ancestors.clone();
                a.push(meta.file_id);
                a
            } else if task.ancestors.is_empty() {
                SmallVec::new()
            } else {
                task.ancestors.clone()
            };

            subdirs.push(ScanTask {
                path: entry.path(),
                parent_id: child_local_id,
                worker_id: ctx.worker_id,
                ancestors: new_ancestors,
            });
        } else {
            // It's a file
            ctx.local_files += 1;
            ctx.local_bytes += meta.len as usize;
            if ctx.local_files >= LOCAL_FILES_STAT_FLUSH {
                ctx.stats
                    .files_scanned
                    .fetch_add(ctx.local_files, Ordering::Relaxed);
                ctx.stats
                    .bytes_scanned
                    .fetch_add(ctx.local_bytes, Ordering::Relaxed);
                ctx.local_files = 0;
                ctx.local_bytes = 0;
            }

            ctx.emit_event(ScanEvent::FileDiscovered {
                parent_worker_id: task.worker_id,
                local_parent_id: parent_local_id,
                name: meta.name,
                size: meta.len,
                allocated: meta.allocated,
                is_symlink: meta.is_symlink,
                is_dataless: meta.is_dataless,
                is_special: meta.is_special,
                modified_timestamp: meta.modified_timestamp,
                created_timestamp: meta.created_timestamp,
                no_permission: meta.no_permission,
            });
        }
    }

    // Dispatch discovered subdirectories:
    // - 0 subdirs (leaf): zero flushes, zero queue/atomic overhead.
    // - 1 subdir (chain): stay on private stack (zero flushes, zero stealing races).
    // - 2+ subdirs: keep one on private stack and publish the rest only when peers
    //   are idle or our shared deque is empty; otherwise keep on private stack.
    match subdirs.len() {
        0 => {}
        1 => {
            if let Some(only) = subdirs.pop() {
                ctx.private_stack.push(only);
            }
        }
        _ => {
            if ctx.idle_workers.load(Ordering::Acquire) > 0 || ctx.local_worker.is_empty() {
                if let Some(local_first) = subdirs.pop() {
                    let shared_count = subdirs.len();
                    ctx.publish_shared_tasks(subdirs, shared_count);
                    ctx.private_stack.push(local_first);
                }
            } else {
                ctx.private_stack.extend(subdirs);
            }
        }
    }
}

#[cfg(unix)]
fn get_device_id(_path: &Path, meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt as _;

    meta.dev()
}

#[cfg(windows)]
fn get_device_id(path: &Path, meta: &fs::Metadata) -> u64 {
    get_file_id(path, meta).0
}

#[cfg(not(any(unix, windows)))]
fn get_device_id(_path: &Path, _meta: &fs::Metadata) -> u64 {
    0
}

#[cfg(target_os = "macos")]
fn get_secondary_device_id(root_path: &Path) -> Option<u64> {
    // When scanning root "/" on macOS, the system partition (read-only snapshot)
    // is paired with the Data partition mounted at "/System/Volumes/Data".
    // Firmlinks (such as /Users, /Applications, /Library) reside on this Data volume.
    if root_path == Path::new("/") {
        fs::metadata("/System/Volumes/Data")
            .ok()
            .as_ref()
            .map(|m| get_device_id(Path::new("/System/Volumes/Data"), m))
    } else {
        None
    }
}

#[cfg(not(target_os = "macos"))]
const fn get_secondary_device_id(_root_path: &Path) -> Option<u64> {
    None
}

/// Checks whether a subdirectory crosses outside the allowed filesystem/device boundaries.
#[must_use]
pub(crate) const fn is_device_boundary_crossed(
    expected_dev: Option<u64>,
    secondary_dev: Option<u64>,
    entry_dev: u64,
) -> bool {
    if let Some(expected) = expected_dev
        && entry_dev != 0
        && entry_dev != expected
    {
        return match secondary_dev {
            Some(sec) => sec != entry_dev,
            None => true,
        };
    }
    false
}

/// Determines if a directory entry should be skipped when traversing the system root.
///
/// Prevents recursion into virtual filesystems, device nodes, transient mounts,
/// and macOS APFS volume mirrors (`/Volumes`, `/System/Volumes`).
#[cfg(any(unix, test))]
#[must_use]
pub(crate) fn should_skip_root_entry(task_path: &Path, name: &str) -> bool {
    // 1. Direct children of the system root ("/")
    if task_path == Path::new("/") {
        // Universal / Linux virtual filesystems, device nodes, and transient mounts
        if matches!(
            name,
            "proc" | "sys" | "dev" | "run" | "tmp" | "mnt" | "media" | "lost+found"
        ) {
            return true;
        }

        // macOS / Darwin root mounts, virtual filesystems, and index stores
        #[cfg(any(target_os = "macos", test))]
        if matches!(
            name,
            "Volumes"
                | "volumes"
                | "Network"
                | "network"
                | "cores"
                | ".vol"
                | ".file"
                | ".Spotlight-V100"
                | ".spotlight-v100"
                | ".fseventsd"
                | ".DocumentRevisions-V100"
                | ".documentrevisions-v100"
                | ".MobileBackups"
                | ".mobilebackups"
                | ".PKInstallSandboxManager"
                | ".PKInstallSandboxManager-SystemSoftware"
                | ".cleverfiles"
                | ".Trashes"
                | ".trashes"
        ) {
            return true;
        }
    }

    // 2. macOS /System sub-mounts: /System/Volumes contains /System/Volumes/Data
    // (which mirrors /Users, /Applications, etc. via firmlinks) plus Preboot, Recovery, and VM.
    #[cfg(any(target_os = "macos", test))]
    if (task_path == Path::new("/System")
        || (task_path
            .file_name()
            .is_some_and(|f| f.eq_ignore_ascii_case("System"))
            && task_path.parent() == Some(Path::new("/"))))
        && (name == "Volumes" || name == "volumes")
    {
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::{FileArenaSnapshot, NO_EXTENSION};
    use crate::coordinator::{Coordinator, SharedState};

    fn node_index(snapshot: &FileArenaSnapshot, name: &str) -> Option<usize> {
        snapshot
            .nodes
            .iter()
            .position(|n| snapshot.string_pool.get(n.name_id) == Some(name))
    }

    #[test]
    fn test_traversal_and_coordinator() -> Result<(), crate::EdirstatError> {
        // Create a temporary directory structure in target/
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal");
        let subdir = temp_dir.join("subdir");
        let _ = std::fs::remove_dir_all(&temp_dir); // Clean old
        std::fs::create_dir_all(&subdir)?;

        // Write files
        let file1_path = subdir.join("file1.txt");
        let file2_path = temp_dir.join("file2.txt");
        std::fs::write(&file1_path, vec![0u8; 100])?;
        std::fs::write(&file2_path, vec![0u8; 200])?;

        // Initialize state
        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();

        // Launch traversal
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;

        // Run coordinator in this thread (blocks until tx is dropped and all events processed)
        let mut coordinator = Coordinator::new(rx, shared_state.clone());
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());

        // Wait for traversal thread to finish
        let _ = handle.join();

        // Verify stats
        let stats = engine.stats();
        assert_eq!(stats.files_scanned.load(Ordering::SeqCst), 2);
        assert_eq!(stats.dirs_scanned.load(Ordering::SeqCst), 2); // temp_dir and subdir
        assert_eq!(stats.bytes_scanned.load(Ordering::SeqCst), 300);

        // Verify snapshot tree structure
        let snapshot = shared_state.current_snapshot.load();
        assert!(!snapshot.nodes.is_empty());

        // Root node
        let root = &snapshot.nodes[0];
        assert!(root.is_directory());
        assert_eq!(root.size, 300);

        // Clean up
        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn test_traversal_permission_denied() -> Result<(), crate::EdirstatError> {
        use std::os::unix::fs::PermissionsExt as _;

        // If running as root skip this test.
        let is_root = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .and_then(|s| s.trim().parse::<u32>().ok())
            .is_some_and(|uid| uid == 0);

        if is_root {
            return Ok(());
        }

        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_perm");
        let subdir = temp_dir.join("noperm_subdir");
        let _ = std::fs::remove_dir_all(&temp_dir); // Clean old
        std::fs::create_dir_all(&subdir)?;

        // Set the subdirectory to no permissions
        let mut perms = std::fs::metadata(&subdir)?.permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&subdir, perms)?;

        // Initialize state
        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();

        // Launch traversal
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;

        // Run coordinator
        let mut coordinator = Coordinator::new(rx, shared_state.clone());
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());

        // Wait for traversal thread to finish
        let _ = handle.join();

        // Restore permissions so we can clean up
        let mut restore_perms = std::fs::metadata(&subdir)?.permissions();
        restore_perms.set_mode(0o755);
        let _ = std::fs::set_permissions(&subdir, restore_perms);
        let _ = std::fs::remove_dir_all(&temp_dir);

        // Verify that the restricted subdirectory node exists and has FLAG_NO_PERMISSION
        let snapshot = shared_state.current_snapshot.load();
        assert!(!snapshot.nodes.is_empty());

        let mut found_noperm = false;
        for node in snapshot.nodes.iter() {
            let name = snapshot.string_pool.get(node.name_id).unwrap_or("");
            if name == "noperm_subdir" {
                assert!(node.has_no_permission());
                found_noperm = true;
            }
        }
        assert!(
            found_noperm,
            "Subdirectory with restricted permissions should be present in the snapshot with FLAG_NO_PERMISSION flag set"
        );

        Ok(())
    }

    #[test]
    fn test_traversal_same_filesystem() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_same_fs");
        let subdir = temp_dir.join("subdir");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&subdir)?;

        let file1_path = subdir.join("file1.txt");
        std::fs::write(&file1_path, vec![0u8; 50])?;

        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();

        // Launch traversal with same_filesystem = true
        let handle =
            engine.start_traversal(temp_dir.clone(), true, shared_state.scan_cancel.clone(), tx)?;

        let mut coordinator = Coordinator::new(rx, shared_state);
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());

        let _ = handle.join();

        let stats = engine.stats();
        assert_eq!(stats.files_scanned.load(Ordering::SeqCst), 1);
        assert_eq!(stats.dirs_scanned.load(Ordering::SeqCst), 2); // temp_dir and subdir
        assert_eq!(stats.bytes_scanned.load(Ordering::SeqCst), 50);

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_traversal_empty_directory() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_empty");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir)?;

        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;
        let mut coordinator = Coordinator::new(rx, shared_state.clone());
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
        let _ = handle.join();

        let stats = engine.stats();
        assert_eq!(stats.dirs_scanned.load(Ordering::SeqCst), 1);
        assert_eq!(stats.files_scanned.load(Ordering::SeqCst), 0);
        assert_eq!(stats.bytes_scanned.load(Ordering::SeqCst), 0);

        let snapshot = shared_state.current_snapshot.load();
        assert_eq!(snapshot.nodes.len(), 1);
        let root = &snapshot.nodes[0];
        assert!(root.is_directory());
        assert_eq!(root.size, 0);
        assert_eq!(root.file_count, 0);
        assert!(shared_state.extension_stats.load().is_empty());

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_traversal_nested_size_propagation() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_nested_sizes");
        let subdir = temp_dir.join("sub");
        let deepdir = subdir.join("deep");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&deepdir)?;

        std::fs::write(temp_dir.join("a.txt"), vec![0u8; 100])?;
        std::fs::write(subdir.join("b.txt"), vec![0u8; 200])?;
        std::fs::write(deepdir.join("c.txt"), vec![0u8; 50])?;

        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;
        let mut coordinator = Coordinator::new(rx, shared_state.clone());
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
        let _ = handle.join();

        let snapshot = shared_state.current_snapshot.load();
        assert_eq!(snapshot.nodes.len(), 6);
        // Sizes propagate bottom-up into every ancestor directory
        assert_eq!(snapshot.nodes[0].size, 350);
        assert_eq!(
            node_index(&snapshot, "sub").map(|i| snapshot.nodes[i].size),
            Some(250)
        );
        assert_eq!(
            node_index(&snapshot, "deep").map(|i| snapshot.nodes[i].size),
            Some(50)
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_traversal_same_filesystem_false_allows_subdirectories()
    -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_same_fs_false");
        let subdir = temp_dir.join("subvol_mock");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&subdir)?;

        std::fs::write(subdir.join("file.txt"), vec![0u8; 123])?;

        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();

        // Launch traversal with same_filesystem = false (should traverse all subdirectories)
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;

        let mut coordinator = Coordinator::new(rx, shared_state);
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
        let _ = handle.join();

        let stats = engine.stats();
        assert_eq!(stats.files_scanned.load(Ordering::SeqCst), 1);
        assert_eq!(stats.dirs_scanned.load(Ordering::SeqCst), 2);
        assert_eq!(stats.bytes_scanned.load(Ordering::SeqCst), 123);

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_traversal_file_count_and_dir_counts() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_counts");
        let subdir = temp_dir.join("sub");
        let deepdir = subdir.join("deep");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&deepdir)?;

        std::fs::write(temp_dir.join("a.txt"), vec![0u8; 100])?;
        std::fs::write(subdir.join("b.txt"), vec![0u8; 200])?;
        std::fs::write(deepdir.join("c.txt"), vec![0u8; 50])?;

        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;
        let mut coordinator = Coordinator::new(rx, shared_state.clone());
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
        let _ = handle.join();

        let snapshot = shared_state.current_snapshot.load();
        assert_eq!(snapshot.nodes.len(), 6);
        // file_count counts files recursively, directories excluded
        assert_eq!(snapshot.nodes[0].file_count, 3);
        assert_eq!(
            node_index(&snapshot, "sub").map(|i| snapshot.nodes[i].file_count),
            Some(2)
        );
        assert_eq!(
            node_index(&snapshot, "deep").map(|i| snapshot.nodes[i].file_count),
            Some(1)
        );
        // dir_counts counts subdirectories recursively
        assert_eq!(snapshot.dir_counts[0], 2);
        assert_eq!(
            node_index(&snapshot, "sub").map(|i| snapshot.dir_counts[i]),
            Some(1)
        );
        assert_eq!(
            node_index(&snapshot, "deep").map(|i| snapshot.dir_counts[i]),
            Some(0)
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn test_traversal_symlinks_not_followed() -> Result<(), crate::EdirstatError> {
        let base_dir = std::env::current_dir()?.join("target");
        let temp_dir = base_dir.join("test_traversal_symlinks");
        let outside_target = base_dir.join("test_traversal_symlinks_target");
        let _ = std::fs::remove_dir_all(&temp_dir);
        let _ = std::fs::remove_dir_all(&outside_target);
        std::fs::create_dir_all(&temp_dir)?;
        std::fs::create_dir_all(&outside_target)?;

        // A directory outside the scanned tree, only reachable through a symlink
        std::fs::write(outside_target.join("secret.txt"), vec![0u8; 40])?;
        std::fs::write(temp_dir.join("real_file.txt"), vec![0u8; 10])?;
        std::os::unix::fs::symlink(&outside_target, temp_dir.join("dir_link"))?;
        std::os::unix::fs::symlink(temp_dir.join("real_file.txt"), temp_dir.join("file_link"))?;

        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;
        let mut coordinator = Coordinator::new(rx, shared_state.clone());
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
        let _ = handle.join();

        let snapshot = shared_state.current_snapshot.load();
        // root + real_file.txt + dir_link + file_link; nothing through the links
        assert_eq!(snapshot.nodes.len(), 4);
        assert!(node_index(&snapshot, "dir_link").is_some_and(|i| {
            let node = &snapshot.nodes[i];
            node.is_symlink() && !node.is_directory() && node.first_child_opt().is_none()
        }));
        assert!(node_index(&snapshot, "file_link").is_some_and(|i| {
            let node = &snapshot.nodes[i];
            node.is_symlink() && !node.is_directory()
        }));
        assert!(node_index(&snapshot, "real_file.txt").is_some());
        // The symlinked directory's contents must not appear in the snapshot
        assert!(node_index(&snapshot, "secret.txt").is_none());

        let _ = std::fs::remove_dir_all(&temp_dir);
        let _ = std::fs::remove_dir_all(&outside_target);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn test_traversal_symlink_cycle_terminates() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_symlink_cycle");
        let loop_dir = temp_dir.join("loop");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&loop_dir)?;

        std::fs::write(loop_dir.join("f.txt"), vec![0u8; 10])?;
        // Symlink back to the scan root: a traversal cycle if it were followed
        std::os::unix::fs::symlink(&temp_dir, loop_dir.join("up"))?;

        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;
        let mut coordinator = Coordinator::new(rx, shared_state.clone());
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
        let _ = handle.join();

        // Completing at all proves termination; the tree stays minimal
        let snapshot = shared_state.current_snapshot.load();
        assert_eq!(snapshot.nodes.len(), 4);
        assert!(node_index(&snapshot, "loop").is_some_and(|i| snapshot.nodes[i].is_directory()));
        assert!(node_index(&snapshot, "up").is_some_and(|i| snapshot.nodes[i].is_symlink()));

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_traversal_hidden_files_included() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_hidden");
        let hidden_dir = temp_dir.join(".hiddendir");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&hidden_dir)?;

        std::fs::write(temp_dir.join(".hidden"), vec![0u8; 60])?;
        std::fs::write(hidden_dir.join("inner.txt"), vec![0u8; 40])?;

        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;
        let mut coordinator = Coordinator::new(rx, shared_state.clone());
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
        let _ = handle.join();

        // The engine has no hidden-file filtering: everything contributes size
        let snapshot = shared_state.current_snapshot.load();
        assert_eq!(snapshot.nodes[0].size, 100);
        assert!(node_index(&snapshot, ".hidden").is_some());
        assert!(node_index(&snapshot, ".hiddendir").is_some());
        assert!(node_index(&snapshot, "inner.txt").is_some());

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_traversal_extension_stats_aggregation() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_ext_stats");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir)?;

        std::fs::write(temp_dir.join("a.txt"), vec![0u8; 10])?;
        std::fs::write(temp_dir.join("b.txt"), vec![0u8; 20])?;
        std::fs::write(temp_dir.join("c.rs"), vec![0u8; 5])?;
        std::fs::write(temp_dir.join("d.rs"), vec![0u8; 7])?;

        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;
        let mut coordinator = Coordinator::new(rx, shared_state.clone());
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
        let _ = handle.join();

        // (ext, total_size, file_count) sorted descending by total size
        let stats = shared_state.extension_stats.load();
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].0.as_str(), "txt");
        assert_eq!(stats[0].1, 30);
        assert_eq!(stats[0].2, 2);
        assert_eq!(stats[1].0.as_str(), "rs");
        assert_eq!(stats[1].1, 12);
        assert_eq!(stats[1].2, 2);

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_traversal_no_extension_bucket() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_no_extension");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir)?;

        // No dot, trailing dot, and leading dot only all count as no-extension
        std::fs::write(temp_dir.join("Makefile"), vec![0u8; 100])?;
        std::fs::write(temp_dir.join("LICENSE"), vec![0u8; 50])?;
        std::fs::write(temp_dir.join("foo."), vec![0u8; 10])?;
        std::fs::write(temp_dir.join(".gitignore"), vec![0u8; 5])?;

        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;
        let mut coordinator = Coordinator::new(rx, shared_state.clone());
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
        let _ = handle.join();

        let stats = shared_state.extension_stats.load();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].0.as_str(), NO_EXTENSION);
        assert_eq!(stats[0].1, 165);
        assert_eq!(stats[0].2, 4);

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_traversal_unicode_names() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_unicode");
        let unicode_dir = temp_dir.join("日本語");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&unicode_dir)?;

        std::fs::write(temp_dir.join("héllo wörld-✓.txt"), vec![0u8; 10])?;
        std::fs::write(unicode_dir.join("内部.txt"), vec![0u8; 20])?;

        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;
        let mut coordinator = Coordinator::new(rx, shared_state.clone());
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
        let _ = handle.join();

        let snapshot = shared_state.current_snapshot.load();
        assert_eq!(snapshot.nodes[0].size, 30);
        assert!(node_index(&snapshot, "héllo wörld-✓.txt").is_some());
        assert!(node_index(&snapshot, "日本語").is_some());
        assert!(node_index(&snapshot, "内部.txt").is_some());

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_traversal_deep_nesting_terminates() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_deep_nesting");
        let mut deepest = temp_dir.clone();
        for depth in 0..64 {
            deepest = deepest.join(format!("d{depth}"));
        }
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&deepest)?;
        std::fs::write(deepest.join("bottom.txt"), vec![0u8; 25])?;

        let shared_state = Arc::new(SharedState::new());
        let engine = TraversalEngine::new(shared_state.scan_stats.clone());
        let (tx, rx) = crossbeam::channel::unbounded();
        let handle = engine.start_traversal(
            temp_dir.clone(),
            false,
            shared_state.scan_cancel.clone(),
            tx,
        )?;
        let mut coordinator = Coordinator::new(rx, shared_state.clone());
        coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
        let _ = handle.join();

        let stats = engine.stats();
        assert_eq!(stats.files_scanned.load(Ordering::SeqCst), 1);
        assert_eq!(stats.dirs_scanned.load(Ordering::SeqCst), 65); // root + 64 nested dirs

        let snapshot = shared_state.current_snapshot.load();
        assert_eq!(snapshot.nodes[0].file_count, 1);
        assert_eq!(snapshot.nodes[0].size, 25);
        assert_eq!(snapshot.dir_counts[0], 64);

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_traversal_deep_nesting_multithreaded_termination() -> Result<(), crate::EdirstatError> {
        // Regression test for a work-stealing termination race: an idle worker
        // could observe a "no work left" state in the window between a
        // subdirectory task being queued to a local worker queue and that task
        // being picked up, terminating the scan early. A serial 64-deep chain
        // forces one task handoff per level — the maximal exposure case.
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_deep_nesting_stress");
        let mut deepest = temp_dir.clone();
        for depth in 0..64 {
            deepest = deepest.join(format!("d{depth}"));
        }
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&deepest)?;
        std::fs::write(deepest.join("bottom.txt"), vec![0u8; 25])?;

        for iteration in 0..25 {
            let shared_state = Arc::new(SharedState::new());
            let engine = TraversalEngine {
                num_threads: 32,
                stats: shared_state.scan_stats.clone(),
            };
            let (tx, rx) = crossbeam::channel::unbounded();
            let handle = engine.start_traversal(
                temp_dir.clone(),
                false,
                shared_state.scan_cancel.clone(),
                tx,
            )?;
            let mut coordinator = Coordinator::new(rx, shared_state.clone());
            coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
            let _ = handle.join();

            let stats = engine.stats();
            assert_eq!(
                stats.dirs_scanned.load(Ordering::SeqCst),
                65,
                "iteration {iteration}: scan truncated early (termination race)"
            );
            assert_eq!(
                stats.files_scanned.load(Ordering::SeqCst),
                1,
                "iteration {iteration}: bottom file missed"
            );
            let snapshot = shared_state.current_snapshot.load();
            assert_eq!(snapshot.nodes.len(), 66, "iteration {iteration}");
            assert_eq!(snapshot.nodes[0].size, 25, "iteration {iteration}");
            assert_eq!(snapshot.nodes[0].file_count, 1, "iteration {iteration}");
            assert_eq!(snapshot.dir_counts[0], 64, "iteration {iteration}");
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_traversal_wide_tree_multithreaded_termination() -> Result<(), crate::EdirstatError> {
        // Same termination-race coverage with work spread across every queue:
        // 32 independent 8-deep chains so tasks constantly migrate between the
        // injector and local worker queues while other workers sit idle.
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_traversal_wide_stress");
        let _ = std::fs::remove_dir_all(&temp_dir);
        for chain in 0..32 {
            let mut dir = temp_dir.join(format!("chain{chain}"));
            for depth in 0..8 {
                dir = dir.join(format!("d{depth}"));
            }
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join("leaf.txt"), vec![0u8; 7])?;
        }

        for iteration in 0..10 {
            let shared_state = Arc::new(SharedState::new());
            let engine = TraversalEngine {
                num_threads: 32,
                stats: shared_state.scan_stats.clone(),
            };
            let (tx, rx) = crossbeam::channel::unbounded();
            let handle = engine.start_traversal(
                temp_dir.clone(),
                false,
                shared_state.scan_cancel.clone(),
                tx,
            )?;
            let mut coordinator = Coordinator::new(rx, shared_state.clone());
            coordinator.run_coordinator_loop(&temp_dir.to_string_lossy());
            let _ = handle.join();

            let stats = engine.stats();
            // root + 32 chain dirs + 32*8 nested dirs
            assert_eq!(
                stats.dirs_scanned.load(Ordering::SeqCst),
                289,
                "iteration {iteration}: scan truncated early (termination race)"
            );
            assert_eq!(
                stats.files_scanned.load(Ordering::SeqCst),
                32,
                "iteration {iteration}: leaf files missed"
            );
            let snapshot = shared_state.current_snapshot.load();
            assert_eq!(snapshot.nodes[0].size, 32 * 7, "iteration {iteration}");
            assert_eq!(snapshot.nodes[0].file_count, 32, "iteration {iteration}");
            assert_eq!(snapshot.dir_counts[0], 288, "iteration {iteration}");
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_should_skip_root_entry_universal_and_linux() {
        let root = Path::new("/");
        let linux_skips = [
            "proc",
            "sys",
            "dev",
            "run",
            "tmp",
            "mnt",
            "media",
            "lost+found",
        ];
        for name in linux_skips {
            assert!(
                should_skip_root_entry(root, name),
                "expected root skip for '{name}'"
            );
        }

        // Standard user and system dirs at root must NOT be skipped
        let allowed = ["home", "etc", "var", "usr", "opt", "bin", "boot", "srv"];
        for name in allowed {
            assert!(
                !should_skip_root_entry(root, name),
                "expected '{name}' at root to be allowed"
            );
        }
    }

    #[test]
    fn test_should_skip_root_entry_macos() {
        let root = Path::new("/");
        let macos_root_skips = [
            "Volumes",
            "volumes",
            "Network",
            "network",
            "cores",
            ".vol",
            ".file",
            ".Spotlight-V100",
            ".spotlight-v100",
            ".fseventsd",
            ".DocumentRevisions-V100",
            ".documentrevisions-v100",
            ".MobileBackups",
            ".mobilebackups",
            ".PKInstallSandboxManager",
            ".PKInstallSandboxManager-SystemSoftware",
            ".cleverfiles",
            ".Trashes",
            ".trashes",
        ];
        for name in macos_root_skips {
            assert!(
                should_skip_root_entry(root, name),
                "expected macOS root skip for '{name}'"
            );
        }

        // macOS standard firmlinks and root directories must NOT be skipped
        let macos_allowed = ["Users", "Applications", "Library", "System", "private"];
        for name in macos_allowed {
            assert!(
                !should_skip_root_entry(root, name),
                "expected '{name}' at root to be allowed"
            );
        }

        // macOS /System/Volumes sub-mount must be skipped to avoid double-counting
        let sys_path = Path::new("/System");
        assert!(should_skip_root_entry(sys_path, "Volumes"));
        assert!(should_skip_root_entry(sys_path, "volumes"));
        assert!(!should_skip_root_entry(sys_path, "Library"));
        assert!(!should_skip_root_entry(sys_path, "Applications"));
        assert!(!should_skip_root_entry(sys_path, "Cryptexes"));

        // With trailing slash on /System/
        let sys_trailing = Path::new("/System/");
        assert!(should_skip_root_entry(sys_trailing, "Volumes"));
        assert!(should_skip_root_entry(sys_trailing, "volumes"));
        assert!(!should_skip_root_entry(sys_trailing, "Library"));
    }

    #[test]
    fn test_should_skip_root_entry_non_root_paths() {
        // When scanning non-root folders, directories with names like "Volumes", "proc",
        // or "tmp" must NOT be skipped.
        let user_path = Path::new("/home/tux/Volumes");
        assert!(!should_skip_root_entry(user_path, "Volumes"));
        assert!(!should_skip_root_entry(user_path, "proc"));
        assert!(!should_skip_root_entry(user_path, "tmp"));

        let mac_user_path = Path::new("/Users/tux/Projects");
        assert!(!should_skip_root_entry(mac_user_path, "Volumes"));
        assert!(!should_skip_root_entry(mac_user_path, "cores"));
        assert!(!should_skip_root_entry(mac_user_path, "media"));

        let ext_drive = Path::new("/Volumes/External/Data");
        assert!(!should_skip_root_entry(ext_drive, "Volumes"));
        assert!(!should_skip_root_entry(ext_drive, "proc"));
    }

    #[test]
    fn test_is_device_boundary_crossed() {
        // When same_filesystem is false (expected_dev is None), never consider crossed
        assert!(!is_device_boundary_crossed(None, None, 100));
        assert!(!is_device_boundary_crossed(None, Some(200), 300));

        let root_dev = Some(100);
        let data_dev = Some(200);

        // Same filesystem as root
        assert!(!is_device_boundary_crossed(root_dev, None, 100));
        assert!(!is_device_boundary_crossed(root_dev, data_dev, 100));

        // Unknown device ID (0) should not trigger boundary check
        assert!(!is_device_boundary_crossed(root_dev, None, 0));
        assert!(!is_device_boundary_crossed(root_dev, data_dev, 0));

        // Different filesystem without secondary device allowed -> boundary crossed
        assert!(is_device_boundary_crossed(root_dev, None, 200));

        // Paired secondary device (e.g. APFS Data volume paired with System root) -> NOT crossed
        assert!(!is_device_boundary_crossed(root_dev, data_dev, 200));

        // Third filesystem (e.g. external volume or disk image) -> boundary crossed
        assert!(is_device_boundary_crossed(root_dev, data_dev, 300));
    }
}
