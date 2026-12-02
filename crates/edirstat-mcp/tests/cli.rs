#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{path::PathBuf, process::Command};

fn fresh_temp_dir(name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let dir = std::env::current_dir()?.join("target").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn mcp_cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_datatree-mcp"))
}

fn parse_json(
    output: &std::process::Output,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())?;
    Ok(parsed)
}

#[test]
fn test_scan_json_summary() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = fresh_temp_dir("mcp_cli_scan")?;
    std::fs::write(temp_dir.join("a.txt"), b"hello")?;
    std::fs::write(temp_dir.join("b.bin"), b"world!")?;

    let output = mcp_cli()
        .arg("scan")
        .arg(&temp_dir)
        .arg("--json")
        .output()?;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = parse_json(&output)?;
    assert!(json["files"].as_u64().unwrap_or(0) >= 2, "{json}");
    assert!(json["engine"].as_str().is_some(), "{json}");
    assert!(json.get("allocated").is_some(), "{json}");

    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(())
}

#[test]
fn test_search_json() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = fresh_temp_dir("mcp_cli_search")?;
    std::fs::write(temp_dir.join("report.txt"), b"abc")?;
    std::fs::write(temp_dir.join("skip.log"), b"xyz")?;

    let output = mcp_cli()
        .arg("search")
        .arg("report")
        .arg("--path")
        .arg(&temp_dir)
        .arg("--json")
        .output()?;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = parse_json(&output)?;
    let items = json["items"].as_array().cloned().unwrap_or_default();
    assert!(
        items
            .iter()
            .any(|item| item["name"].as_str() == Some("report.txt")),
        "{json}"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(())
}

#[test]
fn test_plan_delete_rejects_volume_root() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = fresh_temp_dir("mcp_cli_plan_root")?;
    std::fs::write(temp_dir.join("keep.txt"), b"x")?;

    #[cfg(windows)]
    let root = "C:\\";
    #[cfg(not(windows))]
    let root = "/";

    let output = mcp_cli()
        .arg("plan-delete")
        .arg("--path")
        .arg(&temp_dir)
        .arg("--targets")
        .arg(root)
        .arg("--json")
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("volume root") || stderr.contains("error"),
        "stderr: {stderr}"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(())
}

#[test]
fn test_session_confirm_requires_token() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = fresh_temp_dir("mcp_session_delete")?;
    let target = temp_dir.join("gone.txt");
    std::fs::write(&target, b"delete me")?;

    let mut session = edirstat_mcp::Session::new();
    session.scan(&temp_dir, false)?;
    let plan = session.plan_delete(
        &[target.to_string_lossy().into_owned()],
        edirstat_mcp::model::DeleteModeArg::Trash,
    )?;
    let err = session.confirm_delete(&plan.plan_id, "wrong-token", "TRASH");
    assert!(err.is_err(), "wrong token must fail: {err:?}");
    assert!(target.exists(), "file must still exist without confirm");

    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(())
}

#[test]
#[cfg(windows)]
fn test_session_trash_deletes_file() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = fresh_temp_dir("mcp_session_trash")?;
    let target = temp_dir.join("gone.txt");
    std::fs::write(&target, b"delete me")?;

    let mut session = edirstat_mcp::Session::new();
    session.scan(&temp_dir, false)?;
    let plan = session.plan_delete(
        &[target.to_string_lossy().into_owned()],
        edirstat_mcp::model::DeleteModeArg::Trash,
    )?;
    let result = session.confirm_delete(&plan.plan_id, &plan.confirm_token, "TRASH")?;
    assert_eq!(result.failed.len(), 0, "{result:?}");
    assert!(!target.exists(), "file should be in trash");

    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(())
}

#[test]
fn test_cleanups_and_duplicates_cli() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = fresh_temp_dir("mcp_cli_cleanups_dups")?;
    std::fs::write(temp_dir.join("Cargo.toml"), b"[package]\nname = \"demo\"\n")?;
    let target_dir = temp_dir.join("target");
    std::fs::create_dir_all(&target_dir)?;
    let big_payload = vec![b'A'; 1_200_000];
    std::fs::write(target_dir.join("artifact_a.bin"), &big_payload)?;
    std::fs::write(temp_dir.join("artifact_copy.bin"), &big_payload)?;

    let clean_out = mcp_cli()
        .arg("cleanups")
        .arg("--path")
        .arg(&temp_dir)
        .arg("--json")
        .output()?;
    assert!(
        clean_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&clean_out.stderr)
    );
    let clean_json = parse_json(&clean_out)?;
    assert!(
        clean_json["total"].as_u64().unwrap_or(0) >= 1,
        "{clean_json}"
    );
    assert_eq!(
        clean_json["items"][0]["rule_id"].as_str(),
        Some("rust-target")
    );

    let dup_out = mcp_cli()
        .arg("duplicates")
        .arg("--path")
        .arg(&temp_dir)
        .arg("--min-size")
        .arg("100000")
        .arg("--json")
        .output()?;
    assert!(
        dup_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dup_out.stderr)
    );
    let dup_json = parse_json(&dup_out)?;
    assert_eq!(dup_json["total_groups"].as_u64(), Some(1), "{dup_json}");

    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(())
}

#[test]
fn test_diff_snapshots_session_and_cli() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = fresh_temp_dir("mcp_cli_diff")?;
    let scan_dir = temp_dir.join("tree");
    std::fs::create_dir_all(&scan_dir)?;
    std::fs::write(scan_dir.join("a.bin"), vec![1u8; 4096])?;

    let base_snap = temp_dir.join("base.edst.zst");
    let mut session = edirstat_mcp::Session::new();
    session.scan(&scan_dir, false)?;
    session.save_snapshot_file(&base_snap, true)?;

    std::fs::write(scan_dir.join("added.bin"), vec![2u8; 16_384])?;

    let diff_out = mcp_cli()
        .arg("diff")
        .arg("--baseline")
        .arg(&base_snap)
        .arg("--path")
        .arg(&scan_dir)
        .arg("--json")
        .output()?;
    assert!(
        diff_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&diff_out.stderr)
    );
    let diff_json = parse_json(&diff_out)?;
    assert_eq!(
        diff_json["summary"]["added_count"].as_u64(),
        Some(1),
        "{diff_json}"
    );
    assert!(
        diff_json["summary"]["delta_size"].as_i64().unwrap_or(0) >= 16_384,
        "{diff_json}"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(())
}
