//! O(depth) streaming remote filesystem scanner over the system `ssh` CLI.
//!
//! Reuses the user's existing `~/.ssh/config`, keys, and SSH agent without
//! adding external SSH crates or credential prompts (`BatchMode=yes`).
//! Remote entries are streamed NUL-delimited from GNU `find -printf` and
//! folded into `ScanEvent` batches using only an O(depth) directory stack.

use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use compact_str::CompactString;
use crossbeam::channel::Sender;

use super::traversal::{LocalId, ScanEvent, TraversalStats};

const SSH_BATCH_SIZE: usize = 1024;

/// Parsed `ssh://[user@]host[:port]/remote/path` target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    pub remote_path: String,
}

impl SshTarget {
    /// Parses an `ssh://[user@]host[:port]/path` URI, rejecting control
    /// characters, whitespace, or leading `-` option injection in host/user.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let rest = raw.strip_prefix("ssh://")?;
        let (authority, path_part) = rest
            .find('/')
            .map_or((rest, "/"), |idx| (&rest[..idx], &rest[idx..]));
        if authority.is_empty() {
            return None;
        }

        let (user, host_port) = match authority.rsplit_once('@') {
            Some((u, hp)) => {
                if u.is_empty() || !is_safe_ssh_token(u) {
                    return None;
                }
                (Some(u.to_string()), hp)
            }
            None => (None, authority),
        };

        let (host, port) = match host_port.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => {
                let parsed_port = p.parse::<u16>().ok()?;
                if parsed_port == 0 {
                    return None;
                }
                (h, Some(parsed_port))
            }
            _ => (host_port, None),
        };

        if host.is_empty() || !is_safe_ssh_token(host) {
            return None;
        }

        let remote_path = if path_part.is_empty() {
            "/".to_string()
        } else {
            path_part.to_string()
        };

        Some(Self {
            user,
            host: host.to_string(),
            port,
            remote_path,
        })
    }

    /// Formats the `ssh` destination argument (`user@host` or `host`).
    #[must_use]
    pub fn destination(&self) -> String {
        self.user
            .as_ref()
            .map_or_else(|| self.host.clone(), |u| format!("{u}@{}", self.host))
    }

    /// Formats the display label used as the root node name in the arena.
    #[must_use]
    pub fn display_uri(&self) -> String {
        let mut out = String::from("ssh://");
        if let Some(u) = &self.user {
            out.push_str(u);
            out.push('@');
        }
        out.push_str(&self.host);
        if let Some(p) = self.port {
            out.push(':');
            out.push_str(&p.to_string());
        }
        out.push_str(&self.remote_path);
        out
    }
}

fn is_safe_ssh_token(token: &str) -> bool {
    if token.starts_with('-') {
        return false;
    }
    token.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'[' | b']' | b':')
    })
}

/// Escapes an arbitrary POSIX path with single quotes so the remote shell
/// cannot interpret any metacharacters.
#[must_use]
pub fn posix_shell_quote(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('\'');
    for ch in input.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Builds the remote POSIX shell command that streams NUL-delimited entries
/// (`type\tsize\tblocks\tmtime\trel_path\0`).
#[must_use]
pub fn build_remote_find_command(remote_path: &str, same_filesystem: bool) -> String {
    let quoted = posix_shell_quote(remote_path);
    let xdev = if same_filesystem { " -xdev" } else { "" };
    format!("LC_ALL=C find {quoted}{xdev} -printf '%y\\t%s\\t%b\\t%T@\\t%P\\0'")
}

/// Executes `ssh` against `target` and streams remote entries directly into
/// `event_tx` using O(depth) memory.
pub fn scan_remote_ssh(
    target: &SshTarget,
    same_filesystem: bool,
    scan_cancel: &Arc<AtomicBool>,
    event_tx: &Sender<Vec<ScanEvent>>,
    stats: &TraversalStats,
) -> Result<(), String> {
    let remote_cmd = build_remote_find_command(&target.remote_path, same_filesystem);

    let mut cmd = Command::new("ssh");
    cmd.arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg("ConnectTimeout=15");
    if let Some(port) = target.port {
        cmd.arg("-p").arg(port.to_string());
    }
    cmd.arg("--")
        .arg(target.destination())
        .arg(remote_cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to launch system ssh binary: {e}"))?;

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Failed to capture ssh stdout pipe".to_string());
    };

    let reader = BufReader::with_capacity(64 * 1024, stdout);
    let stream_res = stream_find_records_to_events(reader, scan_cancel, event_tx, stats);

    if scan_cancel.load(Ordering::Relaxed) {
        let _ = child.kill();
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("Failed while waiting for ssh process: {e}"))?;

    stream_res?;

    if !output.status.success() && !scan_cancel.load(Ordering::Relaxed) {
        let stderr_text = String::from_utf8_lossy(&output.stderr);
        let snippet = stderr_text.trim();
        // `find` exits with status 1 when some subdirectories have permission denied
        // while still streaming all readable entries. Only treat as fatal if nothing
        // was scanned at all.
        let scanned_any = stats.files_scanned.load(Ordering::Relaxed) > 0
            || stats.dirs_scanned.load(Ordering::Relaxed) > 0;
        if !scanned_any {
            return Err(if snippet.is_empty() {
                format!("ssh remote scan failed with exit status {}", output.status)
            } else {
                format!("ssh remote scan failed: {snippet}")
            });
        }
    }

    Ok(())
}

/// Streams NUL-delimited `find -printf '%y\t%s\t%b\t%T@\t%P\0'` records into
/// `ScanEvent` batches using only an O(depth) active directory stack.
pub fn stream_find_records_to_events<R: BufRead>(
    mut reader: R,
    scan_cancel: &Arc<AtomicBool>,
    event_tx: &Sender<Vec<ScanEvent>>,
    stats: &TraversalStats,
) -> Result<(), String> {
    let mut record_buf: Vec<u8> = Vec::with_capacity(512);
    let mut event_batch: Vec<ScanEvent> = Vec::with_capacity(SSH_BATCH_SIZE);
    // O(depth) stack of currently active relative path components -> LocalId.
    // Root directory is implicitly LocalId(0) at depth 0.
    let mut dir_stack: Vec<(CompactString, LocalId)> = Vec::with_capacity(32);
    let mut next_local_id: u32 = 1;

    let mut local_files: usize = 0;
    let mut local_dirs: usize = 0;
    let mut local_bytes: usize = 0;

    loop {
        if scan_cancel.load(Ordering::Relaxed) {
            break;
        }
        record_buf.clear();
        let bytes_read = reader
            .read_until(0, &mut record_buf)
            .map_err(|e| format!("Failed reading remote ssh stream: {e}"))?;
        if bytes_read == 0 {
            break;
        }
        if record_buf.last() == Some(&0) {
            record_buf.pop();
        }
        if record_buf.is_empty() {
            continue;
        }

        let line = String::from_utf8_lossy(&record_buf);
        let mut parts = line.splitn(5, '\t');
        let Some(kind) = parts.next() else {
            continue;
        };
        let Some(size_str) = parts.next() else {
            continue;
        };
        let Some(blocks_str) = parts.next() else {
            continue;
        };
        let Some(mtime_str) = parts.next() else {
            continue;
        };
        let Some(rel_path) = parts.next() else {
            continue;
        };

        // Skip root entry itself (empty `%P`).
        let trimmed_path = rel_path.trim_matches('/');
        if trimmed_path.is_empty() {
            local_dirs += 1;
            continue;
        }

        let mut components: Vec<&str> = trimmed_path
            .split('/')
            .filter(|c| !c.is_empty())
            .collect();
        let Some(leaf_name) = components.pop() else {
            continue;
        };

        // Match longest common prefix with `dir_stack` (O(depth)).
        let mut common = 0usize;
        while common < dir_stack.len()
            && common < components.len()
            && dir_stack[common].0.as_str() == components[common]
        {
            common += 1;
        }
        dir_stack.truncate(common);

        // Materialize any intermediate directories not yet on the stack.
        let mut parent_id = dir_stack
            .last()
            .map_or(LocalId(0), |(_, id)| *id);
        for &missing_dir in &components[common..] {
            let dir_id = LocalId(next_local_id);
            next_local_id = next_local_id.saturating_add(1);
            let dir_name = CompactString::new(missing_dir);
            event_batch.push(ScanEvent::DirDiscovered {
                parent_worker_id: 0,
                child_worker_id: 0,
                local_parent_id: parent_id,
                local_child_id: dir_id,
                name: dir_name.clone(),
                modified_timestamp: 0,
                created_timestamp: 0,
                no_permission: false,
            });
            dir_stack.push((dir_name, dir_id));
            parent_id = dir_id;
            local_dirs += 1;
        }

        let modified_unix = parse_find_mtime(mtime_str);

        if kind == "d" {
            let dir_id = LocalId(next_local_id);
            next_local_id = next_local_id.saturating_add(1);
            let dir_name = CompactString::new(leaf_name);
            event_batch.push(ScanEvent::DirDiscovered {
                parent_worker_id: 0,
                child_worker_id: 0,
                local_parent_id: parent_id,
                local_child_id: dir_id,
                name: dir_name.clone(),
                modified_timestamp: modified_unix,
                created_timestamp: 0,
                no_permission: false,
            });
            dir_stack.push((dir_name, dir_id));
            local_dirs += 1;
        } else {
            let size = size_str.parse::<u64>().unwrap_or(0);
            let blocks = blocks_str.parse::<u64>().unwrap_or(0);
            let allocated = blocks.saturating_mul(512);
            let is_symlink = kind == "l";
            let is_special = matches!(kind, "b" | "c" | "p" | "s");

            event_batch.push(ScanEvent::FileDiscovered {
                parent_worker_id: 0,
                local_parent_id: parent_id,
                name: CompactString::new(leaf_name),
                size,
                allocated,
                is_symlink,
                is_dataless: false,
                is_special,
                modified_timestamp: modified_unix,
                created_timestamp: 0,
                no_permission: false,
            });
            local_files += 1;
            local_bytes = local_bytes.saturating_add(size as usize);
        }

        if event_batch.len() >= SSH_BATCH_SIZE {
            let batch = std::mem::replace(&mut event_batch, Vec::with_capacity(SSH_BATCH_SIZE));
            let _ = event_tx.send(batch);
            stats
                .files_scanned
                .fetch_add(local_files, Ordering::Relaxed);
            stats.dirs_scanned.fetch_add(local_dirs, Ordering::Relaxed);
            stats
                .bytes_scanned
                .fetch_add(local_bytes, Ordering::Relaxed);
            local_files = 0;
            local_dirs = 0;
            local_bytes = 0;
        }
    }

    if !event_batch.is_empty() {
        let _ = event_tx.send(event_batch);
    }
    if local_files > 0 {
        stats
            .files_scanned
            .fetch_add(local_files, Ordering::Relaxed);
    }
    if local_dirs > 0 {
        stats.dirs_scanned.fetch_add(local_dirs, Ordering::Relaxed);
    }
    if local_bytes > 0 {
        stats
            .bytes_scanned
            .fetch_add(local_bytes, Ordering::Relaxed);
    }

    Ok(())
}

fn parse_find_mtime(raw: &str) -> u32 {
    let secs_part = raw.split('.').next().unwrap_or(raw);
    secs_part
        .parse::<i64>()
        .ok()
        .filter(|&v| v > 0)
        .map_or(0, |v| u32::try_from(v).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::coordinator::{Coordinator, SharedState};

    #[test]
    fn ssh_target_parses_valid_uris_and_rejects_option_injection() {
        let t1 = SshTarget::parse("ssh://ubuntu@prod-01.example.com:2222/var/log");
        assert_eq!(
            t1,
            Some(SshTarget {
                user: Some("ubuntu".to_string()),
                host: "prod-01.example.com".to_string(),
                port: Some(2222),
                remote_path: "/var/log".to_string(),
            })
        );

        let t2 = SshTarget::parse("ssh://mybox/srv/data");
        assert_eq!(
            t2,
            Some(SshTarget {
                user: None,
                host: "mybox".to_string(),
                port: None,
                remote_path: "/srv/data".to_string(),
            })
        );

        // Security: reject leading '-' option injection and whitespace
        assert_eq!(SshTarget::parse("ssh://-oProxyCommand=evil/tmp"), None);
        assert_eq!(SshTarget::parse("ssh://-user@host/tmp"), None);
        assert_eq!(SshTarget::parse("ssh://host name/tmp"), None);
        assert_eq!(SshTarget::parse("ssh://host:0/tmp"), None);
        assert_eq!(SshTarget::parse("/local/path"), None);
    }

    #[test]
    fn posix_shell_quote_escapes_single_quotes() {
        assert_eq!(posix_shell_quote("/var/log"), "'/var/log'");
        assert_eq!(
            posix_shell_quote("/tmp/it's a dir"),
            "'/tmp/it'\\''s a dir'"
        );
    }

    #[test]
    fn stream_find_records_builds_accurate_tree_with_o_depth_stack() {
        let stream = concat!(
            "d\t4096\t8\t1700000000.0\t\0",
            "d\t4096\t8\t1700000001.5\tapp\0",
            "f\t1024\t8\t1700000002.1\tapp/main.rs\0",
            "f\t2048\t16\t1700000003.9\tapp/sub/deep.bin\0",
            "l\t12\t0\t1700000004.0\tapp/latest\0",
            "f\t512\t8\t1700000005.0\tREADME.md\0",
        );

        let shared_state = Arc::new(SharedState::new());
        let (tx, rx) = crossbeam::channel::unbounded();
        let cancel = Arc::new(AtomicBool::new(false));
        let stats = shared_state.scan_stats.clone();

        let res = stream_find_records_to_events(Cursor::new(stream.as_bytes()), &cancel, &tx, &stats);
        assert!(res.is_ok());
        drop(tx);

        let mut coordinator = Coordinator::new_headless(rx, shared_state.clone());
        coordinator.run_coordinator_loop("ssh://host/srv");

        let snap = shared_state.current_snapshot.load();
        // Root + app + main.rs + sub (synthesized) + deep.bin + latest + README.md = 7 nodes
        assert_eq!(snap.nodes.len(), 7);
        assert_eq!(snap.nodes[0].size, 1024 + 2048 + 12 + 512);
        assert_eq!(snap.nodes[0].allocated, (8 + 16 + 8) * 512);
        assert_eq!(snap.nodes[0].file_count, 4);
    }
}
