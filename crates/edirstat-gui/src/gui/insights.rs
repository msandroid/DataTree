//! Cleanups tab, Snapshot Diff tab, Volume Space Breakdown (`<Free Space>` &
//! `<Unaccounted / System>`), and Windows non-admin UAC Elevated `$MFT` scan
//! bridge.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use eframe::egui;
use prettier_bytes::ByteFormatter;

use super::GuiApp;
use crate::{
    arena::{FileArenaSnapshot, clean_unc_path},
    cleanup::{self, CleanupContext, CleanupReport, CleanupTier},
    diff::{
        self, DiffChangeKind, DiffOptions, DiffSortOrder, DiffTreemapAreaMode,
        SnapshotDiffReport, build_diff_treemap_items,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CleanupTierFilter {
    #[default]
    All,
    RegenerableOnly,
    ToolMediatedOnly,
}

#[derive(Debug, Default)]
pub struct CleanupUiState {
    pub cached_snapshot_ptr: usize,
    pub report: CleanupReport,
    pub selected_nodes: HashSet<u32>,
    pub tier_filter: CleanupTierFilter,
}

#[derive(Debug, Clone)]
pub struct VolumeBreakdown {
    pub mount_point: String,
    pub fs_type: String,
    pub total_bytes: u64,
    pub scanned_allocated: u64,
    pub unaccounted_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffViewMode {
    #[default]
    Table,
    Treemap,
    Split,
}

#[derive(Default)]
pub struct DiffUiState {
    pub baseline_path: Option<PathBuf>,
    pub baseline_snapshot: Option<Arc<FileArenaSnapshot>>,
    pub cached_snapshot_ptr: usize,
    pub report: Option<SnapshotDiffReport>,
    pub include_dirs: bool,
    pub include_files: bool,
    pub sort: DiffSortOrder,
    pub view_mode: DiffViewMode,
    pub area_mode: DiffTreemapAreaMode,
}

#[derive(Default)]
pub struct InsightsState {
    pub cleanups: CleanupUiState,
    pub diff: DiffUiState,
    pub volume_cache_ptr: usize,
    pub volume_breakdown: Option<VolumeBreakdown>,
    pub elevated_scan_running: bool,
}

impl InsightsState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            cleanups: CleanupUiState::default(),
            diff: DiffUiState {
                baseline_path: None,
                baseline_snapshot: None,
                cached_snapshot_ptr: 0,
                report: None,
                include_dirs: true,
                include_files: true,
                sort: DiffSortOrder::LargestGrowth,
                view_mode: DiffViewMode::Table,
                area_mode: DiffTreemapAreaMode::DeltaMagnitude,
            },
            volume_cache_ptr: 0,
            volume_breakdown: None,
            elevated_scan_running: false,
        }
    }

    pub fn reset_for_new_scan(&mut self) {
        self.cleanups.cached_snapshot_ptr = 0;
        self.cleanups.report = CleanupReport::default();
        self.cleanups.selected_nodes.clear();
        self.diff.cached_snapshot_ptr = 0;
        self.diff.report = None;
        self.volume_cache_ptr = 0;
        self.volume_breakdown = None;
    }
}

fn format_signed_bytes(delta: i64) -> String {
    let abs_str = ByteFormatter::new()
        .format(delta.unsigned_abs())
        .to_string();
    match delta.cmp(&0) {
        std::cmp::Ordering::Greater => format!("+{abs_str}"),
        std::cmp::Ordering::Less => format!("-{abs_str}"),
        std::cmp::Ordering::Equal => "0 B".to_string(),
    }
}

impl GuiApp {
    pub(crate) fn ensure_cleanups_cache(&mut self, snapshot: &FileArenaSnapshot) {
        let ptr = Arc::as_ptr(&snapshot.nodes) as usize;
        if self.insights.cleanups.cached_snapshot_ptr == ptr {
            return;
        }
        self.insights.cleanups.cached_snapshot_ptr = ptr;
        self.insights.cleanups.selected_nodes.clear();
        let ctx = CleanupContext::current();
        self.insights.cleanups.report = cleanup::analyze(snapshot, &ctx);
    }

    pub(crate) fn render_cleanups_header(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &FileArenaSnapshot,
    ) {
        ui.heading(
            egui::RichText::new("Cleanups")
                .strong()
                .color(ui.visuals().strong_text_color()),
        );
        if snapshot.nodes.is_empty() {
            return;
        }
        self.ensure_cleanups_cache(snapshot);
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);

        let regen_str = ByteFormatter::new()
            .format(self.insights.cleanups.report.regenerable_allocated_bytes)
            .to_string();
        let tool_str = ByteFormatter::new()
            .format(self.insights.cleanups.report.tool_mediated_allocated_bytes)
            .to_string();
        ui.label(format!(
            "Regenerable: {regen_str}  |  Tool-Mediated: {tool_str}"
        ));
    }

    pub(crate) fn render_cleanups_tab(&mut self, ui: &mut egui::Ui, snapshot: &FileArenaSnapshot) {
        if snapshot.nodes.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label("Run a scan or load a snapshot to inspect reclaimable caches and build artifacts.");
            });
            return;
        }
        self.ensure_cleanups_cache(snapshot);

        // Toolbar row: tier filter + select-all regenerable + Move Selected to Trash
        let mut trigger_trash = false;
        ui.horizontal(|ui| {
            ui.label("Show:");
            ui.selectable_value(
                &mut self.insights.cleanups.tier_filter,
                CleanupTierFilter::All,
                "All",
            );
            ui.selectable_value(
                &mut self.insights.cleanups.tier_filter,
                CleanupTierFilter::RegenerableOnly,
                "Regenerable Only",
            );
            ui.selectable_value(
                &mut self.insights.cleanups.tier_filter,
                CleanupTierFilter::ToolMediatedOnly,
                "Tool-Mediated",
            );

            ui.separator();
            if ui.button("Select All Regenerable").clicked() {
                self.insights.cleanups.selected_nodes.clear();
                for f in &self.insights.cleanups.report.findings {
                    if f.rule.tier == CleanupTier::Regenerable {
                        self.insights.cleanups.selected_nodes.insert(f.node_index);
                    }
                }
            }
            if !self.insights.cleanups.selected_nodes.is_empty()
                && ui.button("Clear Selection").clicked()
            {
                self.insights.cleanups.selected_nodes.clear();
            }

            if crate::IS_NATIVE {
                let sel_count = self.insights.cleanups.selected_nodes.len();
                let sel_alloc: u64 = self
                    .insights
                    .cleanups
                    .report
                    .findings
                    .iter()
                    .filter(|f| {
                        self.insights
                            .cleanups
                            .selected_nodes
                            .contains(&f.node_index)
                    })
                    .map(|f| f.allocated)
                    .sum();
                let btn_label = if sel_count > 0 {
                    format!(
                        "Move {sel_count} Selected to Trash ({})",
                        ByteFormatter::new().format(sel_alloc)
                    )
                } else {
                    "Move Selected to Trash".to_string()
                };
                if ui
                    .add_enabled(sel_count > 0, egui::Button::new(btn_label))
                    .clicked()
                {
                    trigger_trash = true;
                }
            }
        });
        ui.separator();

        if trigger_trash {
            let mut indices: Vec<u32> = self
                .insights
                .cleanups
                .selected_nodes
                .iter()
                .copied()
                .collect();
            indices.sort_unstable();
            self.delete_node_indices.clone_from(&indices);
            if self.trash_confirmation {
                self.active_modal = Some(super::ActiveModal::Trash);
                self.delete_confirm_checked = false;
                self.remember_confirmation = false;
            } else {
                self.execute_deletion(&indices, true, ui.ctx());
                self.delete_node_indices.clear();
            }
        }

        let filter = self.insights.cleanups.tier_filter;
        let filtered: Vec<usize> = self
            .insights
            .cleanups
            .report
            .findings
            .iter()
            .enumerate()
            .filter(|(_, f)| match filter {
                CleanupTierFilter::All => true,
                CleanupTierFilter::RegenerableOnly => f.rule.tier == CleanupTier::Regenerable,
                CleanupTierFilter::ToolMediatedOnly => f.rule.tier == CleanupTier::ToolMediated,
            })
            .map(|(i, _)| i)
            .collect();

        if filtered.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label("No build caches or developer cleanup targets (>= 1 MiB) detected in this snapshot.");
            });
            return;
        }

        ui.columns(5, |cols| {
            cols[0].strong("Category");
            cols[1].strong("Path");
            cols[2].strong("Allocated / Logical");
            cols[3].strong("Age");
            cols[4].strong("Restore / Action");
        });
        ui.separator();

        let row_height = 24.0;
        let mut focus_target: Option<u32> = None;
        let mut copy_cmd: Option<String> = None;

        egui::ScrollArea::both()
            .id_salt("cleanups_scroll_area")
            .auto_shrink([false, false])
            .show_rows(ui, row_height, filtered.len(), |ui, row_range| {
                for row in row_range {
                    let finding_idx = filtered[row];
                    let finding = self.insights.cleanups.report.findings[finding_idx].clone();
                    let full_raw = snapshot.get_full_path(finding.node_index);
                    let path_clean = clean_unc_path(&full_raw);

                    ui.horizontal(|ui| {
                        ui.set_min_height(row_height);
                        ui.columns(5, |cols| {
                            cols[0].horizontal(|ui| {
                                if finding.rule.tier == CleanupTier::Regenerable {
                                    let mut checked = self
                                        .insights
                                        .cleanups
                                        .selected_nodes
                                        .contains(&finding.node_index);
                                    if ui.checkbox(&mut checked, "").changed() {
                                        if checked {
                                            self.insights
                                                .cleanups
                                                .selected_nodes
                                                .insert(finding.node_index);
                                        } else {
                                            self.insights
                                                .cleanups
                                                .selected_nodes
                                                .remove(&finding.node_index);
                                        }
                                    }
                                } else {
                                    ui.add_space(20.0);
                                }
                                ui.label(finding.rule.title.as_ref())
                                    .on_hover_text(finding.rule.restore_hint.as_ref());
                            });

                            if cols[1]
                                .selectable_label(false, path_clean.as_ref())
                                .on_hover_text("Click to focus in Explorer")
                                .clicked()
                            {
                                focus_target = Some(finding.node_index);
                            }

                            cols[2].label(format!(
                                "{} ({})",
                                ByteFormatter::new().format(finding.allocated),
                                ByteFormatter::new().format(finding.size)
                            ));

                            let age_text = finding
                                .age_days
                                .map_or_else(|| "recent".to_string(), |d| format!("{d} d"));
                            cols[3].label(age_text);

                            if let Some(cmd) = finding.rule.command.as_deref() {
                                cols[4].horizontal(|ui| {
                                    if ui.small_button("Copy Cmd").clicked() {
                                        copy_cmd = Some(cmd.to_owned());
                                    }
                                    ui.monospace(cmd);
                                });
                            } else {
                                cols[4].weak(finding.rule.restore_hint.as_ref());
                            }
                        });
                    });
                }
            });

        if let Some(cmd) = copy_cmd {
            ui.ctx().copy_text(cmd.clone());
            super::toast_info(format!("Copied command: {cmd}"));
        }
        if let Some(idx) = focus_target {
            self.focus_tree_node(snapshot, idx);
        }
    }

    pub(crate) fn prompt_select_diff_baseline(&mut self) {
        #[cfg(not(target_family = "wasm"))]
        {
            let picked = rfd::FileDialog::new()
                .add_filter(
                    "DataTree / eDirStat Snapshot (*.edst.zst, *.edst)",
                    &["edst.zst", "edst", "zst"],
                )
                .add_filter("All Files (*)", &["*"])
                .pick_file();
            if let Some(path) = picked {
                match crate::snapshot::load_snapshot(&path) {
                    Ok((arena, pool)) => {
                        let dir_counts =
                            Arc::new(crate::arena::precompute_dir_counts(arena.nodes()));
                        let snap = Arc::new(FileArenaSnapshot {
                            nodes: Arc::new(crate::arena::NodeStorage::Mmapped(arena)),
                            string_pool: Arc::new(pool),
                            dir_counts,
                        });
                        self.insights.diff.baseline_path = Some(path.clone());
                        self.insights.diff.baseline_snapshot = Some(snap);
                        self.insights.diff.cached_snapshot_ptr = 0;
                        self.insights.diff.report = None;
                        self.vis_mode = super::VisMode::Diff;
                        super::toast_success(format!(
                            "Loaded baseline snapshot: {}",
                            path.display()
                        ));
                    }
                    Err(e) => {
                        super::toast_error(format!("Failed to load baseline snapshot: {e}"));
                    }
                }
            }
        }
    }

    fn recompute_diff_if_needed(&mut self, current: &FileArenaSnapshot) {
        let Some(ref baseline) = self.insights.diff.baseline_snapshot else {
            self.insights.diff.report = None;
            return;
        };
        let ptr = Arc::as_ptr(&current.nodes) as usize;
        if self.insights.diff.cached_snapshot_ptr == ptr && self.insights.diff.report.is_some() {
            return;
        }
        self.insights.diff.cached_snapshot_ptr = ptr;
        let opts = DiffOptions {
            include_dirs: self.insights.diff.include_dirs,
            include_files: self.insights.diff.include_files,
            min_abs_delta: 1,
            sort: self.insights.diff.sort,
        };
        self.insights.diff.report = Some(diff::diff_snapshots(baseline, current, &opts));
    }

    pub(crate) fn render_diff_header(&mut self, ui: &mut egui::Ui, snapshot: &FileArenaSnapshot) {
        ui.heading(
            egui::RichText::new("Snapshot Diff")
                .strong()
                .color(ui.visuals().strong_text_color()),
        );
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);
        if crate::IS_NATIVE && ui.button("Select Baseline Snapshot...").clicked() {
            self.prompt_select_diff_baseline();
        }
        if !snapshot.nodes.is_empty() {
            self.recompute_diff_if_needed(snapshot);
            if let Some(ref rep) = self.insights.diff.report {
                ui.label(format!(
                    "Net Allocated Delta: {}  (+{} added, -{} removed, {} grew)",
                    format_signed_bytes(rep.summary.delta_allocated),
                    rep.summary.added_count,
                    rep.summary.removed_count,
                    rep.summary.grew_count
                ));
            }
        }
    }

    pub(crate) fn render_diff_tab(&mut self, ui: &mut egui::Ui, snapshot: &FileArenaSnapshot) {
        if snapshot.nodes.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label("Scan a directory or load a current snapshot first, then select a baseline snapshot to compare.");
            });
            return;
        }
        if self.insights.diff.baseline_snapshot.is_none() {
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                ui.label("Select an older .edst / .edst.zst snapshot to see which folders and files grew or shrank.");
                ui.add_space(10.0);
                if crate::IS_NATIVE && ui.button("Select Baseline Snapshot...").clicked() {
                    self.prompt_select_diff_baseline();
                }
            });
            return;
        }

        let mut invalidate = false;
        ui.horizontal(|ui| {
            if let Some(ref p) = self.insights.diff.baseline_path {
                ui.weak(format!("Baseline: {}", p.display()));
                ui.separator();
            }
            if ui
                .checkbox(&mut self.insights.diff.include_dirs, "Folders")
                .changed()
            {
                invalidate = true;
            }
            if ui
                .checkbox(&mut self.insights.diff.include_files, "Files")
                .changed()
            {
                invalidate = true;
            }
            ui.separator();
            ui.label("Sort:");
            if ui
                .selectable_value(
                    &mut self.insights.diff.sort,
                    DiffSortOrder::LargestGrowth,
                    "Largest Growth",
                )
                .changed()
            {
                invalidate = true;
            }
            if ui
                .selectable_value(
                    &mut self.insights.diff.sort,
                    DiffSortOrder::LargestShrink,
                    "Largest Reclaimed",
                )
                .changed()
            {
                invalidate = true;
            }
            if ui
                .selectable_value(
                    &mut self.insights.diff.sort,
                    DiffSortOrder::LargestAbsDelta,
                    "Largest |Delta|",
                )
                .changed()
            {
                invalidate = true;
            }
            ui.separator();
            ui.label("View:");
            ui.selectable_value(&mut self.insights.diff.view_mode, DiffViewMode::Table, "Table");
            ui.selectable_value(
                &mut self.insights.diff.view_mode,
                DiffViewMode::Treemap,
                "Diff Treemap",
            );
            ui.selectable_value(&mut self.insights.diff.view_mode, DiffViewMode::Split, "Split");
            if self.insights.diff.view_mode != DiffViewMode::Table {
                ui.separator();
                ui.label("Area:");
                ui.selectable_value(
                    &mut self.insights.diff.area_mode,
                    DiffTreemapAreaMode::DeltaMagnitude,
                    "|Delta|",
                );
                ui.selectable_value(
                    &mut self.insights.diff.area_mode,
                    DiffTreemapAreaMode::CurrentFootprint,
                    "Footprint",
                );
            }
        });
        ui.separator();

        if invalidate {
            self.insights.diff.report = None;
        }
        self.recompute_diff_if_needed(snapshot);

        let Some(ref report) = self.insights.diff.report else {
            return;
        };
        if report.entries.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label("No size or allocation differences found between baseline and current snapshot.");
            });
            return;
        }

        let mut focus_target: Option<u32> = None;
        let view_mode = self.insights.diff.view_mode;
        let area_mode = self.insights.diff.area_mode;

        if view_mode == DiffViewMode::Treemap || view_mode == DiffViewMode::Split {
            render_diff_legend(ui);
            let avail = ui.available_size();
            let tm_height = if view_mode == DiffViewMode::Split {
                (avail.y * 0.45).clamp(160.0, 420.0)
            } else {
                avail.y.max(180.0)
            };
            let (tm_rect, tm_response) = ui.allocate_exact_size(
                egui::vec2((avail.x - 4.0).max(1.0), tm_height),
                egui::Sense::click(),
            );
            if let Some(clicked_idx) =
                render_diff_treemap_canvas(ui, tm_rect, &tm_response, report, area_mode)
            {
                focus_target = Some(clicked_idx);
            }
            if view_mode == DiffViewMode::Split {
                ui.separator();
            }
        }

        if view_mode == DiffViewMode::Table || view_mode == DiffViewMode::Split {
            ui.columns(5, |cols| {
                cols[0].strong("Change");
                cols[1].strong("Relative Path");
                cols[2].strong("Delta Allocated");
                cols[3].strong("Current Allocated");
                cols[4].strong("Baseline Allocated");
            });
            ui.separator();

            let entries_len = report.entries.len();
            let row_height = 22.0;

            egui::ScrollArea::both()
                .id_salt("diff_scroll_area")
                .auto_shrink([false, false])
                .show_rows(ui, row_height, entries_len, |ui, row_range| {
                    let Some(ref rep) = self.insights.diff.report else {
                        return;
                    };
                    for row in row_range {
                        let entry = &rep.entries[row];
                        let color = diff_kind_color(entry.kind);
                        let badge = match entry.kind {
                            DiffChangeKind::Added => "NEW",
                            DiffChangeKind::Removed => "REMOVED",
                            DiffChangeKind::Grew => "GREW",
                            DiffChangeKind::Shrank => "SHRANK",
                        };
                        let kind_tag = if entry.is_dir { "[Dir]" } else { "[File]" };

                        ui.horizontal(|ui| {
                            ui.set_min_height(row_height);
                            ui.columns(5, |cols| {
                                cols[0].colored_label(color, format!("{badge} {kind_tag}"));
                                if let Some(node_idx) = entry.new_node_index {
                                    if cols[1]
                                        .selectable_label(false, &entry.rel_path)
                                        .on_hover_text(&entry.full_path)
                                        .clicked()
                                    {
                                        focus_target = Some(node_idx);
                                    }
                                } else {
                                    cols[1]
                                        .weak(&entry.rel_path)
                                        .on_hover_text(&entry.full_path);
                                }
                                cols[2].colored_label(
                                    color,
                                    format_signed_bytes(entry.delta_allocated),
                                );
                                cols[3].label(
                                    ByteFormatter::new().format(entry.new_allocated).to_string(),
                                );
                                cols[4].label(
                                    ByteFormatter::new().format(entry.old_allocated).to_string(),
                                );
                            });
                        });
                    }
                });
        }

        if let Some(idx) = focus_target {
            self.focus_tree_node(snapshot, idx);
        }
    }

    pub(crate) fn focus_tree_node(&mut self, snapshot: &FileArenaSnapshot, idx: u32) {
        if idx as usize >= snapshot.nodes.len() {
            return;
        }
        self.table_state.selected_rows.clear();
        self.table_state.selected_rows.insert(idx);
        self.focus_node_idx = Some(idx);
        self.scroll_to_selected = true;
        let mut curr = Some(idx);
        while let Some(c) = curr {
            if let Some(parent) = snapshot.nodes[c as usize].parent_opt() {
                self.table_state.expanded_rows.insert(parent);
                curr = Some(parent);
            } else {
                break;
            }
        }
    }

    pub(crate) fn update_and_draw_volume_status(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &FileArenaSnapshot,
        is_scanning: bool,
        engine_code: u8,
    ) {
        if is_scanning || snapshot.nodes.is_empty() {
            return;
        }
        let ptr = Arc::as_ptr(&snapshot.nodes) as usize;
        if self.insights.volume_cache_ptr != ptr {
            self.insights.volume_cache_ptr = ptr;
            self.insights.volume_breakdown = compute_volume_breakdown(snapshot);
        }

        if let Some(ref vb) = self.insights.volume_breakdown {
            ui.separator();
            let free_str = ByteFormatter::new().format(vb.free_bytes).to_string();
            let unacc_str = ByteFormatter::new()
                .format(vb.unaccounted_bytes)
                .to_string();
            let total_str = ByteFormatter::new().format(vb.total_bytes).to_string();
            let scanned_str = ByteFormatter::new()
                .format(vb.scanned_allocated)
                .to_string();
            ui.label(format!("Free: {free_str} | System/VSS: {unacc_str}"))
                .on_hover_text(format!(
                    "Volume {} ({})\nTotal Capacity: {total_str}\nScanned Allocated: {scanned_str}\nUnaccounted (System Volume Information / VSS Shadow Copies / FS Metadata): {unacc_str}\nFree Space: {free_str}",
                    vb.mount_point, vb.fs_type
                ));
        }

        #[cfg(target_os = "windows")]
        if engine_code == crate::state::SCAN_ENGINE_WALK && !self.insights.elevated_scan_running {
            let root_raw = snapshot.get_full_path(0);
            let root_clean = clean_unc_path(&root_raw);
            let candidate = PathBuf::from(root_clean.as_ref());
            if candidate.is_dir() {
                ui.separator();
                if ui
                    .small_button("Elevate to MFT (UAC)")
                    .on_hover_text(
                        "Run a fast one-shot Administrator $MFT scan in a helper process while keeping this GUI window non-elevated (preserves Explorer drag-and-drop).",
                    )
                    .clicked()
                {
                    self.start_elevated_mft_scan(candidate, ui.ctx().clone());
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        let _ = engine_code;
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn start_elevated_mft_scan(&mut self, target_dir: PathBuf, ctx: egui::Context) {
        if self.insights.elevated_scan_running {
            return;
        }
        let Ok(exe_path) = std::env::current_exe() else {
            super::toast_error("Unable to resolve current executable path for UAC helper.");
            return;
        };

        self.insights.elevated_scan_running = true;
        self.shared_state.is_scanning.store(true, Ordering::SeqCst);
        self.scan_start_time = Some(std::time::Instant::now());
        self.total_scan_duration = None;

        let tx = self.command_tx.clone();
        let same_fs = self.same_filesystem;
        let state = self.shared_state.clone();

        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let tmp_dir = std::env::temp_dir().join("datatree-uac");
            let _ = std::fs::create_dir_all(&tmp_dir);
            let snap_file = tmp_dir.join(format!("mft_uac_{}.edst.zst", std::process::id()));
            let _ = std::fs::remove_file(&snap_file);

            let ps_escape = |s: &str| s.replace('\'', "''");
            let exe_ps = ps_escape(&exe_path.to_string_lossy());
            let target_ps = ps_escape(&target_dir.to_string_lossy());
            let snap_ps = ps_escape(&snap_file.to_string_lossy());
            let same_flag = if same_fs { ", '-x'" } else { "" };

            let script = format!(
                "$p = Start-Process -FilePath '{exe_ps}' -ArgumentList @('{target_ps}', '--to', '{snap_ps}'{same_flag}) -Verb RunAs -WindowStyle Hidden -Wait -PassThru; if ($null -eq $p) {{ exit 1223 }}; exit $p.ExitCode"
            );

            let status_res = std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    &script,
                ])
                .status();

            state.is_scanning.store(false, Ordering::SeqCst);
            let elapsed: Duration = start.elapsed();

            match status_res {
                Ok(status) if status.success() && snap_file.is_file() => {
                    match std::fs::read(&snap_file) {
                        Ok(bytes) => {
                            let _ = std::fs::remove_file(&snap_file);
                            let _ = tx.send(
                                crate::gui::operations::AppCommand::ElevatedScanCompleted {
                                    root_path: target_dir,
                                    bytes,
                                    elapsed,
                                },
                            );
                        }
                        Err(e) => {
                            let _ = std::fs::remove_file(&snap_file);
                            let _ =
                                tx.send(crate::gui::operations::AppCommand::ElevatedScanFailed(
                                    format!("Failed to read elevated snapshot: {e}"),
                                ));
                        }
                    }
                }
                Ok(status) => {
                    let _ = std::fs::remove_file(&snap_file);
                    let code = status.code().unwrap_or(-1);
                    let msg = if code == 1223 {
                        "UAC elevation prompt was cancelled.".to_string()
                    } else {
                        format!("Elevated MFT helper exited with code {code}.")
                    };
                    let _ = tx.send(crate::gui::operations::AppCommand::ElevatedScanFailed(msg));
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&snap_file);
                    let _ = tx.send(crate::gui::operations::AppCommand::ElevatedScanFailed(
                        format!("Failed to launch PowerShell UAC helper: {e}"),
                    ));
                }
            }
            ctx.request_repaint();
        });
    }
}

fn compute_volume_breakdown(snapshot: &FileArenaSnapshot) -> Option<VolumeBreakdown> {
    if snapshot.nodes.is_empty() {
        return None;
    }
    let root_raw = snapshot.get_full_path(0);
    let root_clean = clean_unc_path(&root_raw);
    let norm = |s: &str| {
        let r = clean_unc_path(s).replace('\\', "/");
        let t = r.trim_end_matches('/');
        if t.is_empty() {
            "/".to_string()
        } else {
            t.to_ascii_lowercase()
        }
    };
    let target = norm(&root_clean);
    let drives = super::modals::get_detected_drives(false);
    let matched = drives
        .into_iter()
        .find(|d| norm(&d.mount_point.to_string_lossy()) == target)?;

    let root = &snapshot.nodes[0];
    let scanned_allocated = if root.allocated > 0 {
        root.allocated
    } else {
        root.size
    };
    let used = matched.total_bytes.saturating_sub(matched.available_bytes);
    let unaccounted = used.saturating_sub(scanned_allocated);
    Some(VolumeBreakdown {
        mount_point: matched.mount_point.to_string_lossy().into_owned(),
        fs_type: matched.fs_type,
        total_bytes: matched.total_bytes,
        scanned_allocated,
        unaccounted_bytes: unaccounted,
        free_bytes: matched.available_bytes,
    })
}

/// 4-color semantic palette for Snapshot Diff (Added / Grew / Shrank / Removed).
#[must_use]
pub(crate) const fn diff_kind_color(kind: DiffChangeKind) -> egui::Color32 {
    match kind {
        DiffChangeKind::Added => egui::Color32::from_rgb(46, 178, 102),
        DiffChangeKind::Grew => egui::Color32::from_rgb(230, 145, 38),
        DiffChangeKind::Shrank => egui::Color32::from_rgb(45, 165, 220),
        DiffChangeKind::Removed => egui::Color32::from_rgb(215, 72, 82),
    }
}

fn render_diff_legend(ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        for (kind, label) in [
            (DiffChangeKind::Added, "Added"),
            (DiffChangeKind::Grew, "Grew"),
            (DiffChangeKind::Shrank, "Shrank"),
            (DiffChangeKind::Removed, "Removed"),
        ] {
            let color = diff_kind_color(kind);
            let (swatch, _) =
                ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
            ui.painter().rect_filled(swatch, 2.0, color);
            ui.label(label);
            ui.add_space(8.0);
        }
    });
}

#[derive(Debug, Clone, Copy)]
struct DiffTreemapRect {
    rect: egui::Rect,
    entry_idx: usize,
    kind: DiffChangeKind,
    new_node_index: Option<u32>,
}

fn squarify_diff_items(
    items: &[diff::DiffTreemapItem],
    bounds: egui::Rect,
) -> Vec<DiffTreemapRect> {
    let mut out = Vec::with_capacity(items.len());
    if items.is_empty() || bounds.width() < 1.0 || bounds.height() < 1.0 {
        return out;
    }

    #[allow(clippy::cast_precision_loss)]
    let total_weight: f64 = items.iter().map(|it| it.weight as f64).sum();
    if total_weight <= 0.0 {
        return out;
    }

    let total_area = f64::from(bounds.width()) * f64::from(bounds.height());
    let areas: Vec<f64> = items
        .iter()
        .map(|it| {
            #[allow(clippy::cast_precision_loss)]
            let w = it.weight as f64;
            (w / total_weight) * total_area
        })
        .collect();

    let mut rem = bounds;
    let mut start = 0usize;
    while start < items.len() {
        let short_side = f64::from(rem.width().min(rem.height()));
        if short_side <= 0.5 {
            break;
        }
        let mut end = start + 1;
        let mut best_ratio = diff_worst_ratio(&areas[start..end], short_side);
        while end < items.len() {
            let candidate = diff_worst_ratio(&areas[start..=end], short_side);
            if candidate <= best_ratio {
                best_ratio = candidate;
                end += 1;
            } else {
                break;
            }
        }

        let row_sum: f64 = areas[start..end].iter().sum();
        let vertical = rem.width() >= rem.height();
        if vertical {
            let avail_h = f64::from(rem.height());
            let thickness = if avail_h > 0.0 {
                (row_sum / avail_h) as f32
            } else {
                0.0
            };
            let mut cursor_y = rem.min.y;
            for idx in start..end {
                let item_h = if row_sum > 0.0 {
                    (avail_h * (areas[idx] / row_sum)) as f32
                } else {
                    0.0
                };
                let cell = egui::Rect::from_min_max(
                    egui::pos2(rem.min.x, cursor_y),
                    egui::pos2(
                        (rem.min.x + thickness).min(rem.max.x),
                        (cursor_y + item_h).min(rem.max.y),
                    ),
                );
                if cell.width() >= 1.0 && cell.height() >= 1.0 {
                    out.push(DiffTreemapRect {
                        rect: cell,
                        entry_idx: items[idx].entry_idx,
                        kind: items[idx].kind,
                        new_node_index: items[idx].new_node_index,
                    });
                }
                cursor_y += item_h;
            }
            rem.min.x = (rem.min.x + thickness).min(rem.max.x);
        } else {
            let avail_w = f64::from(rem.width());
            let thickness = if avail_w > 0.0 {
                (row_sum / avail_w) as f32
            } else {
                0.0
            };
            let mut cursor_x = rem.min.x;
            for idx in start..end {
                let item_w = if row_sum > 0.0 {
                    (avail_w * (areas[idx] / row_sum)) as f32
                } else {
                    0.0
                };
                let cell = egui::Rect::from_min_max(
                    egui::pos2(cursor_x, rem.min.y),
                    egui::pos2(
                        (cursor_x + item_w).min(rem.max.x),
                        (rem.min.y + thickness).min(rem.max.y),
                    ),
                );
                if cell.width() >= 1.0 && cell.height() >= 1.0 {
                    out.push(DiffTreemapRect {
                        rect: cell,
                        entry_idx: items[idx].entry_idx,
                        kind: items[idx].kind,
                        new_node_index: items[idx].new_node_index,
                    });
                }
                cursor_x += item_w;
            }
            rem.min.y = (rem.min.y + thickness).min(rem.max.y);
        }

        start = end;
    }

    out
}

fn diff_worst_ratio(row: &[f64], side: f64) -> f64 {
    let sum: f64 = row.iter().sum();
    if sum <= 0.0 || side <= 0.0 {
        return f64::MAX;
    }
    let s2 = side * side;
    let sum2 = sum * sum;
    let mut worst = 0.0f64;
    for &a in row {
        if a <= 0.0 {
            continue;
        }
        let r = ((s2 * a) / sum2).max(sum2 / (s2 * a));
        if r > worst {
            worst = r;
        }
    }
    worst
}

fn render_diff_treemap_canvas(
    ui: &egui::Ui,
    rect: egui::Rect,
    response: &egui::Response,
    report: &SnapshotDiffReport,
    area_mode: DiffTreemapAreaMode,
) -> Option<u32> {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, egui::Color32::from_rgb(18, 20, 24));

    let items = build_diff_treemap_items(report, area_mode, 2000);
    let blocks = squarify_diff_items(&items, rect);
    let hover_pos = response.hover_pos();
    let mut hovered: Option<DiffTreemapRect> = None;

    for b in &blocks {
        let base = diff_kind_color(b.kind);
        let fill_rect = if b.rect.width() > 2.0 && b.rect.height() > 2.0 {
            b.rect.shrink(0.5)
        } else {
            b.rect
        };
        painter.rect_filled(fill_rect, 1.0, base);
        painter.rect_stroke(
            fill_rect,
            1.0,
            egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(0, 0, 0, 90)),
            egui::StrokeKind::Inside,
        );

        // Inline label for sufficiently large blocks.
        if fill_rect.width() >= 76.0 && fill_rect.height() >= 22.0 {
            let entry = &report.entries[b.entry_idx];
            let leaf_name = entry
                .rel_path
                .rsplit('/')
                .next()
                .unwrap_or(&entry.rel_path);
            let label = format!("{leaf_name} ({})", format_signed_bytes(entry.delta_allocated));
            painter.text(
                fill_rect.left_top() + egui::vec2(4.0, 3.0),
                egui::Align2::LEFT_TOP,
                label,
                egui::FontId::proportional(11.0),
                egui::Color32::from_rgb(15, 17, 20),
            );
        }

        if let Some(pos) = hover_pos
            && b.rect.contains(pos)
        {
            hovered = Some(*b);
        }
    }

    if let Some(h) = hovered {
        painter.rect_stroke(
            h.rect,
            1.0,
            egui::Stroke::new(2.0, egui::Color32::WHITE),
            egui::StrokeKind::Inside,
        );
        let entry = &report.entries[h.entry_idx];
        let kind_label = match entry.kind {
            DiffChangeKind::Added => "Added",
            DiffChangeKind::Grew => "Grew",
            DiffChangeKind::Shrank => "Shrank",
            DiffChangeKind::Removed => "Removed",
        };
        egui::Tooltip::always_open(
            ui.ctx().clone(),
            ui.layer_id(),
            egui::Id::new("diff_treemap_tooltip"),
            egui::PopupAnchor::Pointer,
        )
        .show(|ui| {
            ui.strong(format!("[{kind_label}] {}", entry.rel_path));
            ui.label(format!(
                "Delta: {}  ({} -> {})",
                format_signed_bytes(entry.delta_allocated),
                ByteFormatter::new().format(entry.old_allocated),
                ByteFormatter::new().format(entry.new_allocated),
            ));
            if entry.new_node_index.is_some() {
                ui.weak("Click to focus in Explorer");
            }
        });

        if response.clicked() {
            return h.new_node_index;
        }
    }

    None
}

#[cfg(test)]
mod diff_treemap_tests {
    use super::*;

    #[test]
    fn test_squarify_diff_items_produces_bounded_rects() {
        let items = vec![
            diff::DiffTreemapItem {
                entry_idx: 0,
                kind: DiffChangeKind::Added,
                weight: 4000,
                new_node_index: Some(1),
            },
            diff::DiffTreemapItem {
                entry_idx: 1,
                kind: DiffChangeKind::Grew,
                weight: 2000,
                new_node_index: Some(2),
            },
            diff::DiffTreemapItem {
                entry_idx: 2,
                kind: DiffChangeKind::Shrank,
                weight: 1000,
                new_node_index: Some(3),
            },
            diff::DiffTreemapItem {
                entry_idx: 3,
                kind: DiffChangeKind::Removed,
                weight: 500,
                new_node_index: None,
            },
        ];
        let bounds = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(800.0, 400.0));
        let rects = squarify_diff_items(&items, bounds);
        assert_eq!(rects.len(), 4);
        for r in &rects {
            assert!(r.rect.min.x >= bounds.min.x - 0.1);
            assert!(r.rect.max.x <= bounds.max.x + 0.1);
            assert!(r.rect.min.y >= bounds.min.y - 0.1);
            assert!(r.rect.max.y <= bounds.max.y + 0.1);
        }
        // Distinct 4-color palette
        let colors: HashSet<_> = [
            DiffChangeKind::Added,
            DiffChangeKind::Grew,
            DiffChangeKind::Shrank,
            DiffChangeKind::Removed,
        ]
        .into_iter()
        .map(diff_kind_color)
        .collect();
        assert_eq!(colors.len(), 4);
    }
}
