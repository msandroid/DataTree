//! "Common cleanups" heuristics: a rulepack evaluated over an already-scanned
//! tree that flags well-known reclaimable build artifacts and caches, tracking
//! both logical `size` and disk `allocated` bytes.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

use crate::{
    arena::{FileArenaSnapshot, FileNode, NO_INDEX, StringPool, clean_unc_path},
    time_utils::system_time_to_unix_timestamp,
};

/// Findings smaller than 1 MiB (logical or allocated) are omitted as noise.
const MIN_FINDING_SIZE: u64 = 1_048_576;

/// Staleness multiplier reaches its cap (+3.0, total 4.0x) at 270 days of age.
const STALENESS_CAP_DAYS: u32 = 270;

/// How reversible deleting a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupTier {
    /// Rebuilt or re-downloaded automatically on demand; safe to send to Trash.
    Regenerable,
    /// Managed by an external package/container tool; display-only with a recommended command.
    ToolMediated,
}

impl CleanupTier {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Regenerable => "regenerable",
            Self::ToolMediated => "tool_mediated",
        }
    }

    #[must_use]
    const fn weight(self) -> f64 {
        match self {
            Self::Regenerable => 1.0,
            Self::ToolMediated => 0.8,
        }
    }
}

/// How a rule decides whether a directory is a cleanup target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleMatcher {
    /// Well-known absolute path; a leading `~/` expands against [`CleanupContext::home_dir`].
    Path(&'static str),
    /// A directory with this base name whose parent contains `marker`.
    DirWithParentMarker {
        dir: &'static str,
        marker: &'static str,
    },
    /// A directory with this base name whose parent contains a file ending with `.ext`.
    DirWithParentExt {
        dir: &'static str,
        ext: &'static str,
    },
    /// A directory that itself contains `marker`.
    DirWithChildMarker { marker: &'static str },
    /// Any directory with this exact unambiguous cache name.
    DirExactName(&'static str),
}

/// One entry in the static cleanup rulepack.
#[derive(Debug)]
pub struct CleanupRule {
    /// Stable kebab-case identifier.
    pub id: &'static str,
    pub tier: CleanupTier,
    matcher: RuleMatcher,
    /// Short human-readable category title.
    pub title: &'static str,
    /// Cost/method to restore the data after cleanup.
    pub restore_hint: &'static str,
    /// Recommended tool command when [`CleanupTier::ToolMediated`].
    pub command: Option<&'static str>,
}

macro_rules! tier1 {
    ($id:literal, $matcher:expr, $title:literal, $hint:literal) => {
        CleanupRule {
            id: $id,
            tier: CleanupTier::Regenerable,
            matcher: $matcher,
            title: $title,
            restore_hint: $hint,
            command: None,
        }
    };
}

macro_rules! tier2 {
    ($id:literal, $path:literal, $title:literal, $hint:literal, $command:literal) => {
        CleanupRule {
            id: $id,
            tier: CleanupTier::ToolMediated,
            matcher: RuleMatcher::Path($path),
            title: $title,
            restore_hint: $hint,
            command: Some($command),
        }
    };
}

static RULES: &[CleanupRule] = &[
    // ---- Regenerable: project fingerprint rules ----
    tier1!(
        "rust-target",
        RuleMatcher::DirWithParentMarker {
            dir: "target",
            marker: "Cargo.toml",
        },
        "Rust build artifacts",
        "Rebuilt with `cargo build`."
    ),
    tier1!(
        "node-modules",
        RuleMatcher::DirWithParentMarker {
            dir: "node_modules",
            marker: "package.json",
        },
        "Node.js dependencies",
        "Restored with `npm install` (or pnpm/yarn/bun install)."
    ),
    tier1!(
        "nextjs-build",
        RuleMatcher::DirWithParentMarker {
            dir: ".next",
            marker: "package.json",
        },
        "Next.js build cache",
        "Rebuilt with `next build` or `next dev`."
    ),
    tier1!(
        "nuxt-build",
        RuleMatcher::DirWithParentMarker {
            dir: ".nuxt",
            marker: "package.json",
        },
        "Nuxt build output",
        "Rebuilt with `nuxt prepare` or `nuxt build`."
    ),
    tier1!(
        "turbo-cache",
        RuleMatcher::DirWithParentMarker {
            dir: ".turbo",
            marker: "package.json",
        },
        "Turborepo local cache",
        "Rebuilt on the next `turbo run`."
    ),
    tier1!(
        "gradle-project-cache",
        RuleMatcher::DirWithParentMarker {
            dir: ".gradle",
            marker: "settings.gradle",
        },
        "Gradle project cache",
        "Rebuilt on the next Gradle invocation."
    ),
    tier1!(
        "gradle-kts-project-cache",
        RuleMatcher::DirWithParentMarker {
            dir: ".gradle",
            marker: "settings.gradle.kts",
        },
        "Gradle Kotlin project cache",
        "Rebuilt on the next Gradle invocation."
    ),
    tier1!(
        "unity-library",
        RuleMatcher::DirWithParentMarker {
            dir: "Library",
            marker: "ProjectSettings",
        },
        "Unity imported asset Library",
        "Re-imported automatically when Unity opens the project."
    ),
    tier1!(
        "unreal-intermediate",
        RuleMatcher::DirWithParentExt {
            dir: "Intermediate",
            ext: "uproject",
        },
        "Unreal Engine Intermediate build files",
        "Regenerated when opening or building the Unreal project."
    ),
    tier1!(
        "unreal-ddc",
        RuleMatcher::DirWithParentExt {
            dir: "DerivedDataCache",
            ext: "uproject",
        },
        "Unreal Engine DerivedDataCache",
        "Recompiled on demand when shaders and assets load."
    ),
    tier1!(
        "python-venv",
        RuleMatcher::DirWithChildMarker {
            marker: "pyvenv.cfg",
        },
        "Python virtual environment",
        "Recreated from `pyproject.toml` or `requirements.txt`."
    ),
    tier1!(
        "python-pycache",
        RuleMatcher::DirExactName("__pycache__"),
        "Python bytecode cache",
        "Regenerated automatically by Python."
    ),
    tier1!(
        "pytest-cache",
        RuleMatcher::DirExactName(".pytest_cache"),
        "pytest cache",
        "Regenerated on the next `pytest` run."
    ),
    tier1!(
        "ruff-cache",
        RuleMatcher::DirExactName(".ruff_cache"),
        "Ruff linter cache",
        "Regenerated on the next `ruff` run."
    ),
    tier1!(
        "mypy-cache",
        RuleMatcher::DirExactName(".mypy_cache"),
        "mypy type-checker cache",
        "Regenerated on the next `mypy` run."
    ),
    // ---- Regenerable: well-known home/user cache paths ----
    tier1!(
        "cargo-registry",
        RuleMatcher::Path("~/.cargo/registry"),
        "Cargo crate registry cache",
        "Crate archives are re-downloaded on demand."
    ),
    tier1!(
        "cargo-git",
        RuleMatcher::Path("~/.cargo/git"),
        "Cargo git dependency checkouts",
        "Git dependencies are re-fetched on demand."
    ),
    tier1!(
        "pip-cache",
        RuleMatcher::Path("~/.cache/pip"),
        "pip wheel cache",
        "Wheels are re-downloaded on demand."
    ),
    tier1!(
        "pip-cache-win",
        RuleMatcher::Path("~/AppData/Local/pip/Cache"),
        "pip wheel cache (Windows)",
        "Wheels are re-downloaded on demand."
    ),
    tier1!(
        "uv-cache",
        RuleMatcher::Path("~/.cache/uv"),
        "uv package cache",
        "Re-downloaded on demand, or clear with `uv cache clean`."
    ),
    tier1!(
        "uv-cache-win",
        RuleMatcher::Path("~/AppData/Local/uv/cache"),
        "uv package cache (Windows)",
        "Re-downloaded on demand, or clear with `uv cache clean`."
    ),
    tier1!(
        "npm-cache",
        RuleMatcher::Path("~/.npm/_cacache"),
        "npm content cache",
        "Re-downloaded on demand, or clear with `npm cache clean --force`."
    ),
    tier1!(
        "npm-cache-win",
        RuleMatcher::Path("~/AppData/Local/npm-cache"),
        "npm content cache (Windows)",
        "Re-downloaded on demand, or clear with `npm cache clean --force`."
    ),
    tier1!(
        "yarn-cache",
        RuleMatcher::Path("~/.cache/yarn"),
        "Yarn cache",
        "Packages are re-downloaded on demand."
    ),
    tier1!(
        "yarn-cache-win",
        RuleMatcher::Path("~/AppData/Local/Yarn/Cache"),
        "Yarn cache (Windows)",
        "Packages are re-downloaded on demand."
    ),
    tier1!(
        "pnpm-store",
        RuleMatcher::Path("~/.local/share/pnpm/store"),
        "pnpm content-addressable store",
        "Pruned with `pnpm store prune`; packages re-download on demand."
    ),
    tier1!(
        "pnpm-store-win",
        RuleMatcher::Path("~/AppData/Local/pnpm/store"),
        "pnpm content-addressable store (Windows)",
        "Pruned with `pnpm store prune`; packages re-download on demand."
    ),
    tier1!(
        "gradle-cache",
        RuleMatcher::Path("~/.gradle/caches"),
        "Gradle global cache",
        "Dependencies are re-downloaded on the next build."
    ),
    tier1!(
        "maven-cache",
        RuleMatcher::Path("~/.m2/repository"),
        "Maven repository cache",
        "Artifacts are re-downloaded on the next build."
    ),
    tier1!(
        "nuget-packages",
        RuleMatcher::Path("~/.nuget/packages"),
        "NuGet global packages cache",
        "Restored with `dotnet restore`."
    ),
    tier1!(
        "nuget-http-cache-win",
        RuleMatcher::Path("~/AppData/Local/NuGet/v3-cache"),
        "NuGet HTTP cache (Windows)",
        "Re-downloaded automatically during `dotnet restore`."
    ),
    tier1!(
        "huggingface-cache",
        RuleMatcher::Path("~/.cache/huggingface"),
        "Hugging Face model & dataset cache",
        "Model weights and datasets re-download from Hugging Face Hub."
    ),
    tier1!(
        "go-build-cache",
        RuleMatcher::Path("~/.cache/go-build"),
        "Go build cache",
        "Rebuilt on the next `go build`."
    ),
    tier1!(
        "go-build-cache-win",
        RuleMatcher::Path("~/AppData/Local/go-build"),
        "Go build cache (Windows)",
        "Rebuilt on the next `go build`."
    ),
    tier1!(
        "go-module-cache",
        RuleMatcher::Path("~/go/pkg/mod"),
        "Go module cache",
        "Restored with `go mod download`."
    ),
    tier1!(
        "ccache",
        RuleMatcher::Path("~/.cache/ccache"),
        "ccache compiler cache",
        "Rebuilt on subsequent compiles."
    ),
    tier1!(
        "thumbnail-cache",
        RuleMatcher::Path("~/.cache/thumbnails"),
        "Thumbnail cache",
        "Regenerated by the desktop file manager."
    ),
    tier1!(
        "xcode-derived-data",
        RuleMatcher::Path("~/Library/Developer/Xcode/DerivedData"),
        "Xcode DerivedData",
        "Regenerated on the next Xcode build."
    ),
    tier1!(
        "windows-crash-dumps",
        RuleMatcher::Path("~/AppData/Local/CrashDumps"),
        "Windows user-mode crash dumps",
        "Diagnostic `.dmp` files from past application crashes."
    ),
    // ---- Tool-mediated: display-only with recommended command ----
    tier2!(
        "docker-wsl-data",
        "~/AppData/Local/Docker/wsl",
        "Docker Desktop WSL2 virtual disks",
        "Prunes unused containers, images, and build cache inside Docker.",
        "docker system prune -a"
    ),
    tier2!(
        "pacman-cache",
        "/var/cache/pacman/pkg",
        "pacman package cache",
        "Keeps only currently installed package versions.",
        "sudo pacman -Sc"
    ),
    tier2!(
        "paru-cache",
        "~/.cache/paru",
        "paru AUR cache",
        "Cleans built AUR packages no longer installed.",
        "paru -Sc"
    ),
    tier2!(
        "yay-cache",
        "~/.cache/yay",
        "yay AUR cache",
        "Cleans built AUR packages no longer installed.",
        "yay -Sc"
    ),
    tier2!(
        "apt-cache",
        "/var/cache/apt/archives",
        "APT package cache",
        "Downloaded .deb files are refetched when needed.",
        "sudo apt clean"
    ),
    tier2!(
        "dnf-cache",
        "/var/cache/dnf",
        "DNF package cache",
        "Downloaded packages are refetched when needed.",
        "sudo dnf clean all"
    ),
    tier2!(
        "systemd-journal",
        "/var/log/journal",
        "systemd journal logs",
        "Vacuums journal files down to 100 MB.",
        "sudo journalctl --vacuum-size=100M"
    ),
];

/// Returns the static cleanup rulepack.
#[must_use]
pub fn rules() -> &'static [CleanupRule] {
    RULES
}

/// Environment inputs for cleanup analysis, injectable for deterministic tests.
#[derive(Debug, Clone)]
pub struct CleanupContext {
    /// Current Unix timestamp in seconds.
    pub now_unix: u32,
    /// User home directory (`$HOME` / `%USERPROFILE%`), used to expand `~/`.
    pub home_dir: Option<PathBuf>,
}

impl CleanupContext {
    #[must_use]
    pub fn current() -> Self {
        Self {
            now_unix: system_time_to_unix_timestamp(SystemTime::now()),
            home_dir: detect_home_dir(),
        }
    }
}

#[cfg(target_os = "windows")]
fn detect_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(not(target_os = "windows"))]
fn detect_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// A single matched cleanup candidate in the snapshot.
#[derive(Debug, Clone)]
pub struct CleanupFinding {
    /// Arena index of the flagged directory.
    pub node_index: u32,
    /// Rule that matched this directory.
    pub rule: &'static CleanupRule,
    /// Logical directory size in bytes.
    pub size: u64,
    /// Disk allocated bytes (falls back to `size` if zero).
    pub allocated: u64,
    /// Ranking score (`metric_bytes * staleness * tier_weight`).
    pub score: f64,
    /// Days since the directory was last modified (`None` if unknown/future).
    pub age_days: Option<u32>,
}

/// Result of evaluating the cleanup rulepack over a snapshot.
#[derive(Debug, Default, Clone)]
pub struct CleanupReport {
    /// Matched findings ordered by descending `score`.
    pub findings: Vec<CleanupFinding>,
    /// Total logical bytes across [`CleanupTier::Regenerable`] findings.
    pub regenerable_bytes: u64,
    /// Total allocated bytes across [`CleanupTier::Regenerable`] findings.
    pub regenerable_allocated_bytes: u64,
    /// Total logical bytes across [`CleanupTier::ToolMediated`] findings.
    pub tool_mediated_bytes: u64,
    /// Total allocated bytes across [`CleanupTier::ToolMediated`] findings.
    pub tool_mediated_allocated_bytes: u64,
}

impl CleanupReport {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.findings.is_empty()
    }
}

/// Evaluate the cleanup rulepack over `snapshot`.
#[allow(clippy::cast_precision_loss)]
#[must_use]
pub fn analyze(snapshot: &FileArenaSnapshot, ctx: &CleanupContext) -> CleanupReport {
    if snapshot.nodes.is_empty() {
        return CleanupReport::default();
    }

    let nodes: &[FileNode] = &snapshot.nodes;
    let pool = &snapshot.string_pool;
    let mut matches: Vec<(u32, usize)> = Vec::new();
    let mut matched_set: HashSet<u32> = HashSet::new();

    // 1. Path rules: resolve well-known paths against the scanned snapshot root.
    for (rule_idx, rule) in RULES.iter().enumerate() {
        if let RuleMatcher::Path(raw) = rule.matcher
            && let Some(expanded) = expand_rule_path(raw, ctx.home_dir.as_deref())
            && let Some(node_idx) = resolve_rule_path_index(snapshot, &expanded)
            && nodes
                .get(node_idx as usize)
                .is_some_and(FileNode::is_directory)
            && matched_set.insert(node_idx)
        {
            matches.push((node_idx, rule_idx));
        }
    }

    // 2. Fingerprint rules: single top-down traversal from root 0.
    let parent_marker_rules: Vec<(usize, &'static str, &'static str)> = RULES
        .iter()
        .enumerate()
        .filter_map(|(idx, rule)| match rule.matcher {
            RuleMatcher::DirWithParentMarker { dir, marker } => Some((idx, dir, marker)),
            _ => None,
        })
        .collect();
    let parent_ext_rules: Vec<(usize, &'static str, &'static str)> = RULES
        .iter()
        .enumerate()
        .filter_map(|(idx, rule)| match rule.matcher {
            RuleMatcher::DirWithParentExt { dir, ext } => Some((idx, dir, ext)),
            _ => None,
        })
        .collect();
    let child_marker_rules: Vec<(usize, &'static str)> = RULES
        .iter()
        .enumerate()
        .filter_map(|(idx, rule)| match rule.matcher {
            RuleMatcher::DirWithChildMarker { marker } => Some((idx, marker)),
            _ => None,
        })
        .collect();
    let exact_name_rules: Vec<(usize, &'static str)> = RULES
        .iter()
        .enumerate()
        .filter_map(|(idx, rule)| match rule.matcher {
            RuleMatcher::DirExactName(dir) => Some((idx, dir)),
            _ => None,
        })
        .collect();

    let mut stack: Vec<u32> = vec![0];
    while let Some(idx) = stack.pop() {
        let Some(node) = nodes.get(idx as usize) else {
            continue;
        };
        if !node.is_directory() || node.is_symlink() || node.is_special() {
            continue;
        }
        if matched_set.contains(&idx) {
            continue; // Already matched by a path rule; prune subtree.
        }

        let Some(name) = pool.get(node.name_id) else {
            continue;
        };

        let mut matched_rule = parent_marker_rules
            .iter()
            .filter(|(_, dir, _)| names_match(name, dir))
            .find_map(|(rule_idx, _, marker)| {
                let parent = node.parent_opt()?;
                has_child_named(nodes, pool, parent, marker).then_some(*rule_idx)
            });

        if matched_rule.is_none() {
            matched_rule = parent_ext_rules
                .iter()
                .filter(|(_, dir, _)| names_match(name, dir))
                .find_map(|(rule_idx, _, ext)| {
                    let parent = node.parent_opt()?;
                    has_child_with_ext(nodes, pool, parent, ext).then_some(*rule_idx)
                });
        }

        if matched_rule.is_none() {
            matched_rule = exact_name_rules
                .iter()
                .find(|(_, dir)| names_match(name, dir))
                .map(|(rule_idx, _)| *rule_idx);
        }

        if matched_rule.is_none() && !child_marker_rules.is_empty() {
            let mut child = node.first_child;
            while child != NO_INDEX {
                let Some(child_node) = nodes.get(child as usize) else {
                    break;
                };
                if let Some(child_name) = pool.get(child_node.name_id)
                    && let Some((rule_idx, _)) = child_marker_rules
                        .iter()
                        .find(|(_, marker)| names_match(child_name, marker))
                {
                    matched_rule = Some(*rule_idx);
                    break;
                }
                child = child_node.next_sibling;
            }
        }

        if let Some(rule_idx) = matched_rule {
            if matched_set.insert(idx) {
                matches.push((idx, rule_idx));
            }
            continue; // Prune: nested build caches belong to the outer finding.
        }

        let mut child = node.first_child;
        while child != NO_INDEX {
            let Some(child_node) = nodes.get(child as usize) else {
                break;
            };
            if child_node.is_directory() {
                stack.push(child);
            }
            child = child_node.next_sibling;
        }
    }

    // Drop any finding whose strict ancestor is also a finding.
    matches.retain(|(idx, _)| !has_matched_ancestor(nodes, *idx, &matched_set));

    let mut findings: Vec<CleanupFinding> = matches
        .into_iter()
        .filter_map(|(node_idx, rule_idx)| {
            let node = nodes.get(node_idx as usize)?;
            let effective_allocated = if node.allocated > 0 {
                node.allocated
            } else {
                node.size
            };
            if node.size.max(effective_allocated) < MIN_FINDING_SIZE {
                return None;
            }
            let rule = &RULES[rule_idx];
            let age = compute_age_days(node.modified_timestamp, ctx.now_unix);
            let score = effective_allocated as f64 * staleness_factor(age) * rule.tier.weight();
            Some(CleanupFinding {
                node_index: node_idx,
                rule,
                size: node.size,
                allocated: effective_allocated,
                score,
                age_days: age,
            })
        })
        .collect();

    findings.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.rule.id.cmp(b.rule.id))
    });

    let mut report = CleanupReport::default();
    for finding in &findings {
        match finding.rule.tier {
            CleanupTier::Regenerable => {
                report.regenerable_bytes += finding.size;
                report.regenerable_allocated_bytes += finding.allocated;
            }
            CleanupTier::ToolMediated => {
                report.tool_mediated_bytes += finding.size;
                report.tool_mediated_allocated_bytes += finding.allocated;
            }
        }
    }
    report.findings = findings;
    report
}

fn names_match(actual: &str, expected: &str) -> bool {
    if cfg!(windows) {
        actual.eq_ignore_ascii_case(expected)
    } else {
        actual == expected
    }
}

/// Resolve a path against `snapshot`, tolerating Windows UNC prefixes (`\\?\`)
/// and `/` vs `\` separators.
fn resolve_rule_path_index(snapshot: &FileArenaSnapshot, target_path: &str) -> Option<u32> {
    if snapshot.nodes.is_empty() {
        return None;
    }
    if let Some(exact) = snapshot.resolve_path_index(target_path) {
        return Some(exact);
    }

    let root_raw = snapshot.get_full_path(0);
    let root_clean = clean_unc_path(&root_raw).replace('\\', "/");
    let root_trimmed = root_clean.trim_end_matches('/');

    let target_clean = clean_unc_path(target_path).replace('\\', "/");
    let target_trimmed = target_clean.trim_end_matches('/');

    let relative = if root_trimmed.is_empty() {
        target_trimmed.strip_prefix('/')?
    } else if target_trimmed.len() >= root_trimmed.len() {
        let (head, tail) = target_trimmed.split_at(root_trimmed.len());
        let root_matches = if cfg!(windows) || root_trimmed.contains(':') {
            head.eq_ignore_ascii_case(root_trimmed)
        } else {
            head == root_trimmed
        };
        if !root_matches {
            return None;
        }
        if tail.is_empty() {
            return Some(0);
        }
        tail.strip_prefix('/')?
    } else {
        return None;
    };

    let case_insensitive = cfg!(windows) || root_trimmed.contains(':');
    let mut curr = 0u32;
    for component in relative.split('/') {
        if component.is_empty() {
            continue;
        }
        curr = find_child_component(snapshot, curr, component, case_insensitive)?;
    }
    Some(curr)
}

fn find_child_component(
    snapshot: &FileArenaSnapshot,
    parent: u32,
    component: &str,
    case_insensitive: bool,
) -> Option<u32> {
    let node = snapshot.nodes.get(parent as usize)?;
    let mut curr = node.first_child;
    while curr != NO_INDEX {
        let child = snapshot.nodes.get(curr as usize)?;
        if let Some(name) = snapshot.string_pool.get(child.name_id) {
            let matched = if case_insensitive {
                name.eq_ignore_ascii_case(component)
            } else {
                name == component
            };
            if matched {
                return Some(curr);
            }
        }
        curr = child.next_sibling;
    }
    None
}

fn has_matched_ancestor(nodes: &[FileNode], idx: u32, matched: &HashSet<u32>) -> bool {
    let mut curr = nodes.get(idx as usize).and_then(FileNode::parent_opt);
    while let Some(ancestor) = curr {
        if matched.contains(&ancestor) {
            return true;
        }
        curr = nodes.get(ancestor as usize).and_then(FileNode::parent_opt);
    }
    false
}

fn has_child_named(nodes: &[FileNode], pool: &StringPool, parent: u32, name: &str) -> bool {
    let Some(parent_node) = nodes.get(parent as usize) else {
        return false;
    };
    let mut child = parent_node.first_child;
    while child != NO_INDEX {
        let Some(child_node) = nodes.get(child as usize) else {
            break;
        };
        if pool
            .get(child_node.name_id)
            .is_some_and(|n| names_match(n, name))
        {
            return true;
        }
        child = child_node.next_sibling;
    }
    false
}

fn has_child_with_ext(nodes: &[FileNode], pool: &StringPool, parent: u32, ext: &str) -> bool {
    let Some(parent_node) = nodes.get(parent as usize) else {
        return false;
    };
    let mut child = parent_node.first_child;
    while child != NO_INDEX {
        let Some(child_node) = nodes.get(child as usize) else {
            break;
        };
        if !child_node.is_directory()
            && let Some(name) = pool.get(child_node.name_id)
            && let Some((_, actual_ext)) = name.rsplit_once('.')
            && actual_ext.eq_ignore_ascii_case(ext)
        {
            return true;
        }
        child = child_node.next_sibling;
    }
    false
}

fn expand_rule_path(raw: &str, home: Option<&Path>) -> Option<String> {
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = home?.to_string_lossy();
        let home = home.trim_end_matches(['/', '\\']);
        Some(format!("{home}/{rest}"))
    } else {
        Some(raw.to_string())
    }
}

const fn compute_age_days(modified_timestamp: u32, now_unix: u32) -> Option<u32> {
    if modified_timestamp == 0 || modified_timestamp >= now_unix {
        return None;
    }
    Some((now_unix - modified_timestamp) / 86_400)
}

fn staleness_factor(age_days: Option<u32>) -> f64 {
    age_days.map_or(1.0, |days| {
        1.0 + f64::from(days.min(STALENESS_CAP_DAYS)) / 90.0
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::arena::{NodeStorage, precompute_dir_counts};

    const NOW: u32 = 1_800_000_000;
    const MIB: u64 = 1_048_576;

    struct TreeBuilder {
        pool: StringPool,
        nodes: Vec<FileNode>,
    }

    impl TreeBuilder {
        fn new(root_name: &str) -> Self {
            let mut pool = StringPool::new();
            let root_id = pool.get_or_insert(root_name.as_bytes());
            let root = FileNode::new(root_id, None, true, false, NOW, NOW);
            Self {
                pool,
                nodes: vec![root],
            }
        }

        fn link(&mut self, parent: u32, child: u32) {
            let prev = self.nodes[parent as usize].first_child;
            self.nodes[child as usize].next_sibling = prev;
            self.nodes[parent as usize].first_child = child;
        }

        fn dir(&mut self, parent: u32, name: &str, mtime: u32) -> u32 {
            let name_id = self.pool.get_or_insert(name.as_bytes());
            let idx = self.nodes.len() as u32;
            self.nodes.push(FileNode::new(
                name_id,
                Some(parent),
                true,
                false,
                mtime,
                mtime,
            ));
            self.link(parent, idx);
            idx
        }

        fn file(&mut self, parent: u32, name: &str, size: u64, mtime: u32) -> u32 {
            let name_id = self.pool.get_or_insert(name.as_bytes());
            let idx = self.nodes.len() as u32;
            let mut node = FileNode::new(name_id, Some(parent), false, false, mtime, mtime);
            node.size = size;
            node.allocated = size;
            self.nodes.push(node);
            self.link(parent, idx);
            idx
        }

        fn set_sizes(&mut self, idx: u32, size: u64, allocated: u64) {
            self.nodes[idx as usize].size = size;
            self.nodes[idx as usize].allocated = allocated;
        }

        fn build(self) -> FileArenaSnapshot {
            let dir_counts = precompute_dir_counts(&self.nodes);
            FileArenaSnapshot {
                nodes: Arc::new(NodeStorage::Owned(self.nodes)),
                string_pool: Arc::new(self.pool),
                dir_counts: Arc::new(dir_counts),
            }
        }
    }

    const fn days_ago(days: u32) -> u32 {
        NOW - days * 86_400
    }

    #[test]
    fn every_rule_has_metadata_and_tier_consistency() {
        for rule in rules() {
            assert_ne!(rule.id, "");
            assert_ne!(rule.title, "");
            assert_ne!(rule.restore_hint, "");
            match rule.tier {
                CleanupTier::Regenerable => assert!(rule.command.is_none()),
                CleanupTier::ToolMediated => assert!(rule.command.is_some()),
            }
        }
    }

    #[test]
    fn target_with_cargo_toml_and_allocated_matches() {
        let mut tree = TreeBuilder::new("\\\\?\\C:\\Users\\dev");
        let project = tree.dir(0, "DataTree", days_ago(5));
        tree.file(project, "Cargo.toml", 512, days_ago(5));
        let target = tree.dir(project, "target", days_ago(90));
        tree.file(target, "datatree.exe", 40 * MIB, days_ago(90));
        tree.set_sizes(target, 40 * MIB, 48 * MIB);

        let ctx = CleanupContext {
            now_unix: NOW,
            home_dir: Some(PathBuf::from("C:\\Users\\dev")),
        };
        let report = analyze(&tree.build(), &ctx);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule.id, "rust-target");
        assert_eq!(report.findings[0].size, 40 * MIB);
        assert_eq!(report.findings[0].allocated, 48 * MIB);
        assert_eq!(report.regenerable_bytes, 40 * MIB);
        assert_eq!(report.regenerable_allocated_bytes, 48 * MIB);
    }

    #[test]
    fn windows_unc_home_path_rule_matches_and_prunes_nested() {
        let mut tree = TreeBuilder::new("\\\\?\\C:\\Users\\dev");
        let appdata = tree.dir(0, "AppData", days_ago(30));
        let local = tree.dir(appdata, "Local", days_ago(30));
        let uv = tree.dir(local, "uv", days_ago(30));
        let cache = tree.dir(uv, "cache", days_ago(180));
        let nested_venv = tree.dir(cache, "env", days_ago(180));
        tree.file(nested_venv, "pyvenv.cfg", 128, days_ago(180));
        tree.set_sizes(nested_venv, 10 * MIB, 10 * MIB);
        tree.set_sizes(cache, 120 * MIB, 128 * MIB);

        let ctx = CleanupContext {
            now_unix: NOW,
            home_dir: Some(PathBuf::from("C:\\Users\\dev")),
        };
        let report = analyze(&tree.build(), &ctx);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule.id, "uv-cache-win");
        assert_eq!(report.findings[0].allocated, 128 * MIB);
    }

    #[test]
    fn unreal_project_ext_rule_matches() {
        let mut tree = TreeBuilder::new("/projects");
        let game = tree.dir(0, "MyGame", days_ago(10));
        tree.file(game, "MyGame.uproject", 1024, days_ago(10));
        let ddc = tree.dir(game, "DerivedDataCache", days_ago(60));
        tree.set_sizes(ddc, 200 * MIB, 200 * MIB);

        let ctx = CleanupContext {
            now_unix: NOW,
            home_dir: None,
        };
        let report = analyze(&tree.build(), &ctx);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule.id, "unreal-ddc");
    }
}
