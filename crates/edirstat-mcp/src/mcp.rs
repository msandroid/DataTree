use std::sync::Arc;

use parking_lot::Mutex;
use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    schemars, tool, tool_handler, tool_router,
    transport::stdio,
};
use serde::Deserialize;

use crate::error::ApiError;
use crate::model::{
    CONFIRM_PERMANENT, CONFIRM_TRASH, DeleteModeArg, PERMANENT_DELETE_ENV, READ_ONLY_ENV, SortKey,
    json_error, json_ok,
};
use crate::session::Session;

/// Returns `true` when `DATATREE_READ_ONLY` is set to a truthy value.
#[must_use]
pub fn read_only_from_env() -> bool {
    std::env::var(READ_ONLY_ENV)
        .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
}

#[derive(Clone)]
pub struct DataTreeMcp {
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
    session: Arc<Mutex<Session>>,
    read_only: bool,
}

impl DataTreeMcp {
    #[must_use]
    pub fn new() -> Self {
        Self::new_with_options(false)
    }

    #[must_use]
    pub fn new_with_options(read_only: bool) -> Self {
        let mut tool_router = Self::tool_router();
        if read_only {
            // Protocol-level lock: remove delete tools from the advertised & callable
            // router so AI agents cannot discover or invoke any destructive action.
            tool_router.remove_route("plan_delete");
            tool_router.remove_route("confirm_delete");
        }
        Self {
            tool_router,
            session: Session::shared_with_options(read_only),
            read_only,
        }
    }

    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    #[must_use]
    pub fn list_tool_names(&self) -> Vec<String> {
        self.tool_router
            .list_all()
            .into_iter()
            .map(|t| t.name.into_owned())
            .collect()
    }
}

impl Default for DataTreeMcp {
    fn default() -> Self {
        Self::new()
    }
}

fn ok_or_err<T: serde::Serialize>(result: Result<T, ApiError>) -> String {
    match result {
        Ok(value) => json_ok(&value).unwrap_or_else(|e| json_error(&e)),
        Err(err) => json_error(&err),
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ScanParams {
    path: String,
    #[serde(default)]
    same_filesystem: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct PathParams {
    path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SaveSnapshotParams {
    path: String,
    #[serde(default)]
    no_compression: bool,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
struct ChildrenParams {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    offset: u32,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    sort: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SearchParams {
    query: String,
    #[serde(default)]
    offset: u32,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    files_only: bool,
    #[serde(default)]
    sort: Option<String>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
struct TopParams {
    #[serde(default)]
    n: Option<u32>,
    #[serde(default)]
    files: bool,
    #[serde(default)]
    dirs: bool,
    #[serde(default)]
    sort: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ExportCsvParams {
    path: String,
    #[serde(default)]
    files_only: bool,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
struct OpenGuiParams {
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
struct CleanupsParams {
    #[serde(default)]
    offset: u32,
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DiffSnapshotsParams {
    /// Path to the older baseline `.edst` or `.edst.zst` snapshot file.
    baseline_path: String,
    /// Optional path to the newer `.edst` or `.edst.zst` snapshot file; defaults to the currently loaded session snapshot.
    #[serde(default)]
    target_path: Option<String>,
    #[serde(default)]
    offset: u32,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    dirs_only: bool,
    #[serde(default)]
    files_only: bool,
    /// Minimum absolute byte delta to report (default: 1).
    #[serde(default)]
    min_delta: Option<u64>,
    /// `growth` (default), `shrink`, or `abs`.
    #[serde(default)]
    sort: Option<String>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
struct DuplicatesParams {
    /// Minimum file size in bytes to consider (default: 1048576 = 1 MiB).
    #[serde(default)]
    min_size: Option<u64>,
    #[serde(default)]
    offset: u32,
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct PlanDeleteParams {
    paths: Vec<String>,
    /// `trash` (default) or `permanent` (requires DATATREE_ALLOW_PERMANENT_DELETE=1)
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ConfirmDeleteParams {
    plan_id: String,
    confirm_token: String,
    /// Exactly `TRASH` or `DELETE PERMANENTLY`
    confirm: String,
}

#[tool_router]
impl DataTreeMcp {
    #[tool(
        description = "List mounted disks/volumes with size and filesystem type.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn list_volumes(&self) -> String {
        ok_or_err(Ok(Session::list_volumes()))
    }

    #[tool(
        description = "Scan a directory. Returns a summary only (engine, files, dirs, size, allocated, plus volume free/unaccounted bytes on root mounts). Does not dump the tree.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn scan(&self, Parameters(params): Parameters<ScanParams>) -> String {
        let mut session = self.session.lock();
        ok_or_err(session.scan(std::path::Path::new(&params.path), params.same_filesystem))
    }

    #[tool(
        description = "Return live scan progress (engine, files, dirs, bytes).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn scan_status(&self) -> String {
        let session = self.session.lock();
        ok_or_err(Ok(session.scan_status()))
    }

    #[tool(
        description = "Request cancellation of an in-progress scan.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn cancel_scan(&self) -> String {
        self.session.lock().cancel_scan();
        "{\"cancelled\":true}".to_owned()
    }

    #[tool(
        description = "Load a DataTree/eDirStat snapshot file (.edst or .edst.zst).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn load_snapshot(&self, Parameters(params): Parameters<PathParams>) -> String {
        let mut session = self.session.lock();
        ok_or_err(session.load_snapshot_file(std::path::Path::new(&params.path)))
    }

    #[tool(
        description = "Save the current snapshot to an .edst / .edst.zst file.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn save_snapshot(&self, Parameters(params): Parameters<SaveSnapshotParams>) -> String {
        let session = self.session.lock();
        match session.save_snapshot_file(std::path::Path::new(&params.path), !params.no_compression)
        {
            Ok(()) => format!("{{\"saved\":\"{}\"}}", params.path.replace('\\', "\\\\")),
            Err(err) => json_error(&err),
        }
    }

    #[tool(
        description = "Summary of the current snapshot: path, engine, totals, and volume breakdown when scanning a mount root.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn summary(&self) -> String {
        let session = self.session.lock();
        ok_or_err(session.summary())
    }

    #[tool(
        description = "Details for one path in the current snapshot.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn path_info(&self, Parameters(params): Parameters<PathParams>) -> String {
        let session = self.session.lock();
        ok_or_err(session.path_info(&params.path))
    }

    #[tool(
        description = "List immediate children of a path. Paginated. sort=allocated|size|name.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn children(&self, Parameters(params): Parameters<ChildrenParams>) -> String {
        let session = self.session.lock();
        ok_or_err(session.children(
            params.path.as_deref(),
            params.offset,
            params.limit,
            SortKey::parse(params.sort.as_deref()),
        ))
    }

    #[tool(
        description = "Search the snapshot with DataTree filter syntax: name, *.iso, <100m, a>=1g. Paginated.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn search(&self, Parameters(params): Parameters<SearchParams>) -> String {
        let session = self.session.lock();
        ok_or_err(session.search(
            &params.query,
            params.offset,
            params.limit,
            params.files_only,
            SortKey::parse(params.sort.as_deref()),
        ))
    }

    #[tool(
        description = "Largest files and/or directories in the snapshot (never the full tree).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn top(&self, Parameters(params): Parameters<TopParams>) -> String {
        let session = self.session.lock();
        ok_or_err(session.top(
            params.n,
            params.files,
            params.dirs,
            SortKey::parse(params.sort.as_deref()),
        ))
    }

    #[tool(
        description = "Extension statistics (extension, total size, file count).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn extensions(&self) -> String {
        let session = self.session.lock();
        ok_or_err(Ok(session.extensions()))
    }

    #[tool(
        description = "Suggest safe developer build artifact and cache cleanups (target/, node_modules/, .venv, uv/pip/npm/Cargo/HuggingFace caches) with allocated byte totals and restore hints. Paginated.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn suggest_cleanups(&self, Parameters(params): Parameters<CleanupsParams>) -> String {
        let session = self.session.lock();
        ok_or_err(session.suggest_cleanups(params.offset, params.limit))
    }

    #[tool(
        description = "Compare an older baseline snapshot (.edst / .edst.zst) against a target snapshot or the currently loaded scan to see which folders and files grew or shrank. Paginated.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn diff_snapshots(&self, Parameters(params): Parameters<DiffSnapshotsParams>) -> String {
        let session = self.session.lock();
        ok_or_err(session.diff_snapshots(
            std::path::Path::new(&params.baseline_path),
            params.target_path.as_deref().map(std::path::Path::new),
            params.offset,
            params.limit,
            params.dirs_only,
            params.files_only,
            params.min_delta,
            params.sort.as_deref(),
        ))
    }

    #[tool(
        description = "Find exact duplicate files in the current snapshot using 3-phase BLAKE3 hashing while skipping unhydrated OneDrive/cloud placeholders and deduplicating hardlinks. Paginated.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn find_duplicates(&self, Parameters(params): Parameters<DuplicatesParams>) -> String {
        let session = self.session.lock();
        ok_or_err(session.find_duplicates(params.min_size, params.offset, params.limit))
    }

    #[tool(
        description = "Export the current snapshot as CSV (WizTree-like columns).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn export_csv(&self, Parameters(params): Parameters<ExportCsvParams>) -> String {
        let session = self.session.lock();
        match session.export_csv(std::path::Path::new(&params.path), params.files_only) {
            Ok(()) => format!("{{\"exported\":\"{}\"}}", params.path.replace('\\', "\\\\")),
            Err(err) => json_error(&err),
        }
    }

    #[tool(
        description = "Open the DataTree GUI on a path or the current snapshot (human bridge).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn open_gui(&self, Parameters(params): Parameters<OpenGuiParams>) -> String {
        let session = self.session.lock();
        match session.open_gui(params.path.as_deref().map(std::path::Path::new)) {
            Ok(msg) => serde_json::json!({"ok": true, "message": msg}).to_string(),
            Err(err) => json_error(&err),
        }
    }

    #[tool(
        description = "Prepare a delete plan. mode=trash (default) or permanent. Does not delete. Show the item list to the user, then call confirm_delete.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn plan_delete(&self, Parameters(params): Parameters<PlanDeleteParams>) -> String {
        let mode = params
            .mode
            .as_deref()
            .and_then(DeleteModeArg::parse)
            .unwrap_or(DeleteModeArg::Trash);
        let mut session = self.session.lock();
        ok_or_err(session.plan_delete(&params.paths, mode))
    }

    #[tool(
        description = "Execute a previously returned delete plan. confirm must be TRASH or DELETE PERMANENTLY. Permanent delete also requires DATATREE_ALLOW_PERMANENT_DELETE=1.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn confirm_delete(&self, Parameters(params): Parameters<ConfirmDeleteParams>) -> String {
        let _ = (CONFIRM_TRASH, CONFIRM_PERMANENT, PERMANENT_DELETE_ENV);
        let mut session = self.session.lock();
        ok_or_err(session.confirm_delete(&params.plan_id, &params.confirm_token, &params.confirm))
    }
}

#[tool_handler]
impl ServerHandler for DataTreeMcp {}

/// Speak MCP over stdin/stdout. Logs must go to stderr only.
pub async fn serve_stdio(read_only: bool) -> anyhow::Result<()> {
    let effective_read_only = read_only || read_only_from_env();
    let server = DataTreeMcp::new_with_options(effective_read_only);
    let running = server.serve(stdio()).await?;
    running.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_router_exposes_delete_tools() {
        let server = DataTreeMcp::new();
        assert!(!server.is_read_only());
        let names = server.list_tool_names();
        assert!(names.iter().any(|n| n == "scan"));
        assert!(names.iter().any(|n| n == "plan_delete"));
        assert!(names.iter().any(|n| n == "confirm_delete"));
    }

    #[test]
    fn test_read_only_router_hides_delete_tools_and_blocks_session() {
        let server = DataTreeMcp::new_with_options(true);
        assert!(server.is_read_only());
        let names = server.list_tool_names();
        assert!(names.iter().any(|n| n == "scan"));
        assert!(names.iter().any(|n| n == "suggest_cleanups"));
        assert!(
            !names.iter().any(|n| n == "plan_delete"),
            "plan_delete must be excluded in read-only mode"
        );
        assert!(
            !names.iter().any(|n| n == "confirm_delete"),
            "confirm_delete must be excluded in read-only mode"
        );

        let (plan_res, confirm_res) = {
            let mut session = server.session.lock();
            (
                session.plan_delete(&["C:\\tmp".to_owned()], DeleteModeArg::Trash),
                session.confirm_delete("plan-1", "tok-1", CONFIRM_TRASH),
            )
        };
        assert!(plan_res.is_err());
        assert!(confirm_res.is_err());
    }
}
