#![forbid(unsafe_code)]

//! Keeps `metadata.json`, `smithery.yaml`, `mcp.json`, and the README in step
//! with the tools the MCP server actually lists, so hand-typed tool counts and
//! manifests cannot drift again.

use std::collections::BTreeSet;
use std::path::PathBuf;

use guap_mcp::PolicyMode;
use serde_json::{Value, json};

fn repo_file(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").join(name)
}

fn listed_tool_names_for(policy: PolicyMode) -> BTreeSet<String> {
    let listed = winctl2rust_mcp::get_tools_manifest(policy);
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

fn listed_tool_names() -> BTreeSet<String> {
    listed_tool_names_for(PolicyMode::ReadOnlyOnly)
}

fn smithery_tool_names() -> BTreeSet<String> {
    let raw = std::fs::read_to_string(repo_file("smithery.yaml")).expect("read smithery.yaml");
    let mut in_tools = false;
    let mut ordered = Vec::new();
    let mut set = BTreeSet::new();
    let mut expect_description_for: Option<String> = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(tool_name) = expect_description_for.take() {
            let desc = trimmed.strip_prefix("description:").map(str::trim).unwrap_or_default();
            assert!(
                !desc.is_empty(),
                "smithery.yaml tool '{tool_name}' is missing a description"
            );
        }
        if trimmed == "tools:" {
            in_tools = true;
            continue;
        }
        if in_tools && let Some(rest) = trimmed.strip_prefix("- name:") {
            let name = rest.trim().to_string();
            assert!(set.insert(name.clone()), "duplicate tool '{name}' in smithery.yaml");
            ordered.push(name.clone());
            expect_description_for = Some(name);
        }
    }
    assert!(
        expect_description_for.is_none(),
        "smithery.yaml ended without description for last tool"
    );
    assert_eq!(ordered.len(), 40, "smithery.yaml should list 40 tools");
    set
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
    assert_eq!(listed.len(), 40, "expected 40 listed MCP tools");
    assert_eq!(meta_names, listed, "metadata.json tools differ from tools/list");
    assert_eq!(
        meta["mcp_tools_count"].as_u64(),
        Some(listed.len() as u64),
        "metadata.json mcp_tools_count is stale"
    );
}

#[test]
fn smithery_yaml_and_mcp_json_match_tools_list() {
    let listed = listed_tool_names();
    assert_eq!(listed.len(), 40, "expected 40 listed MCP tools");

    for policy in [PolicyMode::AllowMutating, PolicyMode::DryRunOnly] {
        assert_eq!(
            listed_tool_names_for(policy),
            listed,
            "tool list differs under {policy:?}"
        );
    }

    let smithery_names = smithery_tool_names();
    assert_eq!(smithery_names, listed, "smithery.yaml tools differ from tools/list");

    let smithery_raw = std::fs::read_to_string(repo_file("smithery.yaml")).expect("read smithery.yaml");
    assert!(
        smithery_raw.contains("command: winctl2rust-mcp"),
        "smithery.yaml entrypoint should reference winctl2rust-mcp"
    );
    assert!(
        smithery_raw.contains("crate: winctl2rust-mcp"),
        "smithery.yaml build should target crate winctl2rust-mcp"
    );

    let mcp_raw = std::fs::read_to_string(repo_file("mcp.json")).expect("read mcp.json");
    let mcp_json: Value = serde_json::from_str(&mcp_raw).expect("parse mcp.json");
    let server = &mcp_json["mcpServers"]["winctl2rust"];
    assert_eq!(server["command"], json!("winctl2rust"), "mcp.json command mismatch");
    assert_eq!(server["args"], json!(["mcp"]), "mcp.json args mismatch");
    if let Some(mcp_tools) = server.get("tools").or_else(|| mcp_json.get("tools")) {
        let mcp_tool_names: BTreeSet<String> = mcp_tools
            .as_array()
            .expect("mcp.json tools must be an array")
            .iter()
            .map(|t| {
                t.as_str()
                    .or_else(|| t["name"].as_str())
                    .or_else(|| t["id"].as_str())
                    .expect("mcp.json tool entry has a name")
                    .to_string()
            })
            .collect();
        assert_eq!(mcp_tool_names, listed, "mcp.json tools differ from tools/list");
    }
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
