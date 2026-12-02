use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use clap::Parser;

use crate::{
    arena::{FileArenaSnapshot, NodeStorage, clean_unc_path, precompute_dir_counts},
    cleanup,
    coordinator::{Coordinator, SharedState},
    csv, diff,
    engine::scanner::EngineScanController,
    gui::{self, GuiApp},
    snapshot,
    traversal::TraversalEngine,
};

#[allow(clippy::struct_excessive_bools)]
#[derive(Parser, Debug)]
#[command(
    name = "datatree",
    author,
    version,
    about = "DataTree — disk usage analyzer (eDirStat engine)"
)]
struct Args {
    /// Directory to scan or snapshot file to load
    path: Option<PathBuf>,

    /// Run in headless benchmark mode to measure scan time on the target directory and exit
    #[arg(long)]
    benchmark: bool,

    /// Measure scan, treemap layout, and time-to-interactive; print JSON and exit
    #[arg(long)]
    bench_ui: bool,

    /// Destination path or directory to save the scanned snapshot file (no-GUI/headless)
    #[arg(long)]
    to: Option<PathBuf>,

    /// Export a WizTree-like CSV of the scan and exit
    #[arg(long)]
    export: Option<PathBuf>,

    /// CSV export lists files only (File View)
    #[arg(long)]
    files_only: bool,

    /// Analyze developer build caches and reclaimable directories; print JSON and exit
    #[arg(long)]
    cleanups: bool,

    /// Optional TOML file providing custom cleanup rules and disabled built-in rule IDs (used with --cleanups)
    #[arg(long)]
    rules: Option<PathBuf>,

    /// Compare the target directory or snapshot against a baseline snapshot (.edst/.edst.zst); print JSON and exit
    #[arg(long)]
    diff: Option<PathBuf>,

    /// Disable Zstd compression for the output snapshot file (saves as uncompressed .edst)
    #[arg(long)]
    no_compression: bool,

    /// Restrict directory traversal to the same filesystem/device boundary
    #[arg(long, short = 'x', alias = "one-file-system")]
    same_filesystem: bool,

    /// Skip raw NTFS MFT scanning and force the user-mode bulk directory walker
    #[arg(long)]
    no_mft: bool,
}

fn run_benchmark(
    path_opt: Option<PathBuf>,
    same_filesystem: bool,
    allow_mft: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = path_opt.ok_or("Error: A path must be provided for benchmarking.")?;
    let is_ssh = is_ssh_uri(&path);
    if !is_ssh && !path.exists() {
        return Err(format!("Error: Path does not exist: {}", path.display()).into());
    }
    let path = if is_ssh {
        path
    } else {
        std::fs::canonicalize(&path)?
    };

    let is_mft = !is_ssh
        && path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("$mft"));

    if !is_ssh && !is_mft && !path.is_dir() {
        return Err(format!("Error: Path is not a directory: {}", path.display()).into());
    }

    println!(
        "Running edirstat benchmark on {}: {}",
        if is_ssh {
            "ssh"
        } else if is_mft {
            "mft"
        } else {
            "dir"
        },
        path.display()
    );

    let shared_state = Arc::new(SharedState::new());
    let traversal_engine = Arc::new(
        TraversalEngine::new(shared_state.scan_stats.clone()).with_allow_mft(allow_mft),
    );
    let (tx, rx) = crossbeam::channel::unbounded();

    let start = std::time::Instant::now();
    let handle = traversal_engine.start_traversal(
        path.clone(),
        same_filesystem,
        shared_state.scan_cancel.clone(),
        tx,
    )?;

    let mut coordinator = Coordinator::new_headless(rx, shared_state);
    coordinator.run_coordinator_loop(&path.to_string_lossy());

    let _ = handle.join();
    let duration = start.elapsed();

    let stats = traversal_engine.stats();
    let files = stats
        .files_scanned
        .load(std::sync::atomic::Ordering::SeqCst);
    let dirs = stats.dirs_scanned.load(std::sync::atomic::Ordering::SeqCst);
    let bytes = stats
        .bytes_scanned
        .load(std::sync::atomic::Ordering::SeqCst);

    println!("----------------------------------------");
    println!("Time elapsed: {duration:?}");
    println!("Directories scanned: {dirs}");
    println!("Files scanned: {files}");
    println!("Total bytes: {bytes}");
    println!("----------------------------------------");
    Ok(())
}

fn run_headless_scan_and_save(
    scan_path: &Path,
    mut to_path: PathBuf,
    no_compression: bool,
    same_filesystem: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let is_ssh = is_ssh_uri(scan_path);
    if !is_ssh && !scan_path.exists() {
        return Err(format!("Error: Scan path does not exist: {}", scan_path.display()).into());
    }
    let scan_path = if is_ssh {
        scan_path.to_path_buf()
    } else {
        std::fs::canonicalize(scan_path)?
    };

    let is_mft = !is_ssh
        && scan_path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("$mft"));

    if !is_ssh && !is_mft && !scan_path.is_dir() {
        return Err(format!(
            "Error: Scan path is not a directory: {}",
            scan_path.display()
        )
        .into());
    }

    let ext = if no_compression { "edst" } else { "edst.zst" };
    if to_path.extension().is_none_or(|s| s != ext) {
        to_path = to_path.with_added_extension(ext);
    }

    println!("Headless scanning started for: {}", scan_path.display());

    let shared_state = Arc::new(SharedState::new());
    let traversal_engine = Arc::new(TraversalEngine::new(shared_state.scan_stats.clone()));
    let (tx, rx) = crossbeam::channel::unbounded();

    let handle = traversal_engine.start_traversal(
        scan_path.clone(),
        same_filesystem,
        shared_state.scan_cancel.clone(),
        tx,
    )?;

    let mut coordinator = Coordinator::new_headless(rx, shared_state.clone());
    coordinator.run_coordinator_loop(&scan_path.to_string_lossy());

    let _ = handle.join();

    let snapshot = shared_state.current_snapshot.load();
    if snapshot.nodes.is_empty() {
        return Err("Error: The completed scan resulted in an empty snapshot.".into());
    }

    let mut dest_path = to_path;
    if dest_path.is_dir() {
        let folder_name = scan_path
            .file_name()
            .map_or_else(|| "root".to_string(), |s| s.to_string_lossy().into_owned());
        dest_path.push(format!("{folder_name}.{ext}"));
    }

    println!("Saving snapshot to: {}", dest_path.display());
    snapshot::save_snapshot(
        &snapshot.nodes,
        &snapshot.string_pool,
        &dest_path,
        !no_compression,
    )?;
    println!("Snapshot saved successfully.");

    Ok(())
}

fn is_ssh_uri(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|s| crate::engine::ssh::SshTarget::parse(s).is_some())
}

fn scan_directory(
    path: &Path,
    same_filesystem: bool,
) -> Result<Arc<SharedState>, Box<dyn std::error::Error>> {
    scan_directory_with_opts(path, same_filesystem, true)
}

fn scan_directory_with_opts(
    path: &Path,
    same_filesystem: bool,
    allow_mft: bool,
) -> Result<Arc<SharedState>, Box<dyn std::error::Error>> {
    let path = if is_ssh_uri(path) {
        path.to_path_buf()
    } else {
        let canonical = std::fs::canonicalize(path)?;
        let is_mft = canonical
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("$mft"));
        if !is_mft && !canonical.is_dir() {
            return Err(format!("Error: Path is not a directory: {}", canonical.display()).into());
        }
        canonical
    };

    let shared_state = Arc::new(SharedState::new());
    let traversal_engine = Arc::new(
        TraversalEngine::new(shared_state.scan_stats.clone()).with_allow_mft(allow_mft),
    );
    let (tx, rx) = crossbeam::channel::unbounded();
    let handle = traversal_engine.start_traversal(
        path.clone(),
        same_filesystem,
        shared_state.scan_cancel.clone(),
        tx,
    )?;
    let mut coordinator = Coordinator::new_headless(rx, shared_state.clone());
    coordinator.run_coordinator_loop(&path.to_string_lossy());
    let _ = handle.join();
    Ok(shared_state)
}

fn load_or_scan_snapshot(
    path: &Path,
    same_filesystem: bool,
) -> Result<Arc<FileArenaSnapshot>, Box<dyn std::error::Error>> {
    let is_snap_ext = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("edst") || ext.eq_ignore_ascii_case("zst"));
    if path.is_file() && is_snap_ext {
        let (arena, pool) = snapshot::load_snapshot(path)?;
        let dir_counts = Arc::new(precompute_dir_counts(arena.nodes()));
        return Ok(Arc::new(FileArenaSnapshot {
            nodes: Arc::new(NodeStorage::Mmapped(arena)),
            string_pool: Arc::new(pool),
            dir_counts,
        }));
    }
    let shared = scan_directory(path, same_filesystem)?;
    Ok(shared.current_snapshot.load_full())
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn run_cleanups(
    path: &Path,
    same_filesystem: bool,
    rules_path: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    if !is_ssh_uri(path) && !path.exists() {
        return Err(format!("Error: Path does not exist: {}", path.display()).into());
    }
    let snap = load_or_scan_snapshot(path, same_filesystem)?;
    let ctx = cleanup::CleanupContext::current();
    let report = if let Some(rp) = rules_path {
        let rule_set = cleanup::CleanupRuleSet::from_toml_file(rp)
            .map_err(|e| format!("Error loading cleanup rules {}: {e}", rp.display()))?;
        cleanup::analyze_with_rules(&snap, &ctx, &rule_set)
    } else {
        cleanup::analyze(&snap, &ctx)
    };
    print!(
        "{{\"regenerable_bytes\":{},\"regenerable_allocated_bytes\":{},\"tool_mediated_bytes\":{},\"tool_mediated_allocated_bytes\":{},\"findings\":[",
        report.regenerable_bytes,
        report.regenerable_allocated_bytes,
        report.tool_mediated_bytes,
        report.tool_mediated_allocated_bytes
    );
    for (idx, f) in report.findings.iter().enumerate() {
        if idx > 0 {
            print!(",");
        }
        let raw_full = snap.get_full_path(f.node_index);
        let full = clean_unc_path(&raw_full);
        let cmd_json = f
            .rule
            .command
            .as_deref()
            .map_or_else(|| "null".to_string(), |c| format!("\"{}\"", json_escape(c)));
        let age_json = f
            .age_days
            .map_or_else(|| "null".to_string(), |d| d.to_string());
        print!(
            "{{\"rule_id\":\"{}\",\"tier\":\"{}\",\"title\":\"{}\",\"path\":\"{}\",\"size\":{},\"allocated\":{},\"age_days\":{},\"command\":{}}}",
            json_escape(f.rule.id.as_ref()),
            f.rule.tier.as_str(),
            json_escape(f.rule.title.as_ref()),
            json_escape(&full),
            f.size,
            f.allocated,
            age_json,
            cmd_json
        );
    }
    println!("]}}");
    Ok(())
}

fn run_diff_cli(
    baseline_path: &Path,
    target_path: &Path,
    same_filesystem: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if !baseline_path.exists() {
        return Err(format!(
            "Error: Baseline snapshot does not exist: {}",
            baseline_path.display()
        )
        .into());
    }
    if !is_ssh_uri(target_path) && !target_path.exists() {
        return Err(format!(
            "Error: Target path does not exist: {}",
            target_path.display()
        )
        .into());
    }
    let baseline = load_or_scan_snapshot(baseline_path, same_filesystem)?;
    let current = load_or_scan_snapshot(target_path, same_filesystem)?;
    let report = diff::diff_snapshots(&baseline, &current, &diff::DiffOptions::default());
    let s = &report.summary;
    print!(
        "{{\"summary\":{{\"old_root\":\"{}\",\"new_root\":\"{}\",\"old_size\":{},\"new_size\":{},\"delta_size\":{},\"old_allocated\":{},\"new_allocated\":{},\"delta_allocated\":{},\"added_count\":{},\"removed_count\":{},\"grew_count\":{},\"shrank_count\":{}}},\"entries\":[",
        json_escape(&s.old_root),
        json_escape(&s.new_root),
        s.old_size,
        s.new_size,
        s.delta_size,
        s.old_allocated,
        s.new_allocated,
        s.delta_allocated,
        s.added_count,
        s.removed_count,
        s.grew_count,
        s.shrank_count
    );
    for (idx, e) in report.entries.iter().take(100).enumerate() {
        if idx > 0 {
            print!(",");
        }
        print!(
            "{{\"rel_path\":\"{}\",\"full_path\":\"{}\",\"is_dir\":{},\"kind\":\"{}\",\"delta_size\":{},\"delta_allocated\":{}}}",
            json_escape(&e.rel_path),
            json_escape(&e.full_path),
            e.is_dir,
            e.kind.as_str(),
            e.delta_size,
            e.delta_allocated
        );
    }
    println!("]}}");
    Ok(())
}

fn run_export(
    scan_path: &Path,
    export_path: &Path,
    files_only: bool,
    same_filesystem: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if !is_ssh_uri(scan_path) && !scan_path.exists() {
        return Err(format!("Error: Scan path does not exist: {}", scan_path.display()).into());
    }
    let shared_state = scan_directory(scan_path, same_filesystem)?;
    let snapshot = shared_state.current_snapshot.load();
    if snapshot.nodes.is_empty() {
        return Err("Error: The completed scan resulted in an empty snapshot.".into());
    }
    csv::export_csv(&snapshot, export_path, files_only)?;
    println!("Exported CSV: {}", export_path.display());
    Ok(())
}

fn run_ui_bench(
    path_opt: Option<PathBuf>,
    same_filesystem: bool,
    allow_mft: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = path_opt.ok_or("Error: A path must be provided for --bench-ui.")?;
    if !is_ssh_uri(&path) && !path.exists() {
        return Err(format!("Error: Path does not exist: {}", path.display()).into());
    }

    let mut scan_ms = Vec::new();
    let mut layout_ms = Vec::new();
    let mut engine_code = 0u8;
    let mut files = 0usize;
    let mut dirs = 0usize;
    let mut last_node_count = 0usize;
    let mut settled_mem = None;

    // 2 warmup + 3 measured passes
    for iteration in 0..5 {
        let start_scan = std::time::Instant::now();
        let shared_state = scan_directory_with_opts(&path, same_filesystem, allow_mft)?;
        let scan_elapsed = start_scan.elapsed();

        let snapshot = shared_state.current_snapshot.load();
        let start_layout = std::time::Instant::now();
        let mut chart = gui::stats::treemap::TreemapChart::new();
        let _blocks = chart.bench_layout(&snapshot, 1200.0, 600.0);
        let layout_elapsed = start_layout.elapsed();

        engine_code = shared_state
            .scan_stats
            .scan_engine
            .load(std::sync::atomic::Ordering::SeqCst);
        files = shared_state
            .scan_stats
            .files_scanned
            .load(std::sync::atomic::Ordering::SeqCst);
        dirs = shared_state
            .scan_stats
            .dirs_scanned
            .load(std::sync::atomic::Ordering::SeqCst);
        last_node_count = snapshot.nodes.len();

        if iteration == 4 {
            settled_mem = edirstat_native::current_process_memory();
        }
        if iteration >= 2 {
            scan_ms.push(scan_elapsed.as_secs_f64() * 1000.0);
            layout_ms.push(layout_elapsed.as_secs_f64() * 1000.0);
        }
    }

    let scan_count = f64::from(u32::try_from(scan_ms.len()).unwrap_or(1));
    let layout_count = f64::from(u32::try_from(layout_ms.len()).unwrap_or(1));
    let avg_scan = scan_ms.iter().sum::<f64>() / scan_count;
    let avg_layout = layout_ms.iter().sum::<f64>() / layout_count;
    let tti = avg_scan + avg_layout;
    let engine = match engine_code {
        1 => "MFT",
        2 => "Walk",
        3 => "USN",
        4 => "SSH",
        _ => "none",
    };
    let mem = settled_mem.unwrap_or_default();
    #[expect(clippy::cast_precision_loss)]
    let total_nodes = last_node_count.max(files.saturating_add(dirs)).max(1) as f64;
    #[expect(clippy::cast_precision_loss)]
    let bytes_per_node = mem.working_set_bytes as f64 / total_nodes;
    println!(
        "{{\"scan_ms\":{avg_scan:.3},\"layout_ms\":{avg_layout:.3},\"time_to_interactive_ms\":{tti:.3},\"engine\":\"{engine}\",\"files\":{files},\"dirs\":{dirs},\"nodes\":{last_node_count},\"settled_working_set_bytes\":{},\"peak_working_set_bytes\":{},\"private_commit_bytes\":{},\"bytes_per_node\":{bytes_per_node:.2},\"warmup\":2,\"measured\":3}}",
        mem.working_set_bytes, mem.peak_working_set_bytes, mem.private_commit_bytes
    );
    Ok(())
}

fn launch_datatree_mcp() -> anyhow::Result<()> {
    let extra: Vec<std::ffi::OsString> = std::env::args_os().skip(2).collect();
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("datatree-mcp"));
        candidates.push(dir.join("datatree-mcp.exe"));
    }
    for bin in &candidates {
        if bin.exists() {
            let status = std::process::Command::new(bin).args(&extra).status()?;
            std::process::exit(status.code().unwrap_or(1));
        }
    }
    match std::process::Command::new("datatree-mcp")
        .args(&extra)
        .status()
    {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(err) => Err(anyhow::anyhow!(
            "datatree-mcp was not found next to this executable or on PATH ({err})"
        )),
    }
}

pub fn run_main() -> anyhow::Result<()> {
    #[cfg(feature = "profile-tracy")]
    let _client = tracy_client::Client::start();

    if std::env::args().nth(1).as_deref() == Some("mcp") {
        return launch_datatree_mcp();
    }

    if !cli_or_gui::is_launched_from_terminal() {
        cli_or_gui::hide_console_window();
    }

    let args = Args::parse();

    if args.benchmark {
        run_benchmark(args.path, args.same_filesystem, !args.no_mft)
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        return Ok(());
    }

    if args.bench_ui {
        run_ui_bench(args.path, args.same_filesystem, !args.no_mft)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(());
    }

    if args.cleanups {
        let scan_path = args.path.unwrap_or_else(|| {
            eprintln!("Error: A path or snapshot must be provided with --cleanups.");
            std::process::exit(1);
        });
        run_cleanups(&scan_path, args.same_filesystem, args.rules.as_deref())
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(());
    }

    if let Some(ref baseline_path) = args.diff {
        let target_path = args.path.unwrap_or_else(|| {
            eprintln!("Error: A target directory or snapshot must be provided with --diff.");
            std::process::exit(1);
        });
        run_diff_cli(baseline_path, &target_path, args.same_filesystem)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(());
    }

    if let Some(export_path) = args.export {
        let scan_path = args.path.unwrap_or_else(|| {
            eprintln!("Error: A path to scan must be provided when utilizing the --export option.");
            std::process::exit(1);
        });
        run_export(
            &scan_path,
            &export_path,
            args.files_only,
            args.same_filesystem,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(());
    }

    if let Some(to_path) = args.to {
        let scan_path = args.path.unwrap_or_else(|| {
            eprintln!("Error: A path to scan must be provided when utilizing the --to option.");
            std::process::exit(1);
        });

        run_headless_scan_and_save(
            &scan_path,
            to_path,
            args.no_compression,
            args.same_filesystem,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;

        return Ok(());
    }

    // Create system states
    let shared_state = Arc::new(SharedState::new());
    let traversal_engine = Arc::new(TraversalEngine::new(shared_state.scan_stats.clone()));
    let scanner = Arc::new(EngineScanController::new(
        traversal_engine,
        shared_state.clone(),
    ));

    // Native boot options for eframe
    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("DataTree - Disk Usage Analyzer")
            .with_icon(
                eframe::icon_data::from_png_bytes(
                    &include_bytes!("../assets/img/icon_512x.png")[..],
                )
                .map_err(|e| {
                    eprintln!("Failed to load icon: {e}");
                    eframe::Error::AppCreation(Box::new(e))
                })?,
            )
            .with_inner_size([1200.0, 800.0])
            .with_min_inner_size([800.0, 600.0]),
        ..Default::default()
    };

    let initial_path = args.path;

    eframe::run_native(
        "datatree",
        native_options,
        Box::new(move |_cc| {
            Ok(Box::new(GuiApp::new(
                shared_state,
                Some(scanner),
                initial_path,
                args.same_filesystem,
            )))
        }),
    )?;

    Ok(())
}
