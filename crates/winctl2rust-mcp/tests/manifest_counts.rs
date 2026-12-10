//! Keeps `metadata.json` and the README in step with the tools the MCP server
//! actually lists, so hand-typed tool counts cannot drift again.

use std::collections::BTreeSet;
use std::path::PathBuf;

use guap_mcp::PolicyMode;
use serde_json::Value;

fn repo_file(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").join(name)
}

fn listed_tool_names() -> BTreeSet<String> {
    let listed = winctl2rust_mcp::get_tools_manifest(PolicyMode::ReadOnlyOnly);
    let tools = listed
        .get("tools")
        .and_then(Value::as_array)
        .or_else(|| listed.as_array())
        .expect("tools/list result has a tools array");
    tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool has a name").to_string())
        .filter(|name| name != "guap/rollback")
        .collect()
}

#[test]
fn metadata_json_matches_tools_list() {
    let raw = std::fs::read_to_string(repo_file("metadata.json")).expect("read metadata.json");
    let meta: Value = serde_json::from_str(&raw).expect("parse metadata.json");
    let meta_tools = meta["tools"].as_array().expect("metadata.json tools array");
    let meta_names: BTreeSet<String> = meta_tools
        .iter()
        .map(|t| t["id"].as_str().or_else(|| t["name"].as_str()).unwrap().to_string())
        .collect();

    let listed = listed_tool_names();
    assert_eq!(meta_names, listed, "metadata.json tools differ from tools/list");
    assert_eq!(
        meta["mcp_tools_count"].as_u64(),
        Some(listed.len() as u64),
        "metadata.json mcp_tools_count is stale"
    );
}

#[test]
fn readme_tool_counts_match_tools_list() {
    let readme = std::fs::read_to_string(repo_file("README.md")).expect("read README.md");
    let total = listed_tool_names().len();
    for phrase in [
        format!("**{total} tools**"),
        format!("{total} MCP Endpoints"),
        format!("{total} MCP tools"),
    ] {
        assert!(readme.contains(&phrase), "README.md should say \"{phrase}\"");
    }
}

#[test]
fn readme_read_only_split_matches_metadata() {
    let raw = std::fs::read_to_string(repo_file("metadata.json")).expect("read metadata.json");
    let meta: Value = serde_json::from_str(&raw).expect("parse metadata.json");
    let tools = meta["tools"].as_array().expect("metadata.json tools array");
    let read_only = tools.iter().filter(|t| t["readOnly"].as_bool() == Some(true)).count();
    let mutating = tools.len() - read_only;
    let readme = std::fs::read_to_string(repo_file("README.md")).expect("read README.md");
    let phrase = format!("**{read_only}** read-only + **{mutating}** mutating");
    assert!(readme.contains(&phrase), "README.md should say \"{phrase}\"");
}
