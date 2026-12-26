#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use guap_mcp::{PolicyMode, RollbackStore};
use winctl2rust_core::init_logging;
use winctl2rust_mcp::{get_tools_manifest, run_stdio_server_with_options};

#[derive(Parser, Debug)]
#[command(
    name = "winctl2rust-mcp",
    version,
    about = "Policy-gated JSON-RPC 2.0 stdio MCP server for winctl2rust (22 tools / 40 endpoints)"
)]
struct McpCliArgs {
    /// Print all 40 MCP tool JSON Schemas and exit
    #[arg(long)]
    tools: bool,

    /// Enable mutating and privileged-mutating actions (still requires confirm_destructive=true per call)
    #[arg(long)]
    allow_mutating: bool,

    /// Permit read-only tools and dry-run previews without applying live mutations (wins over --allow-mutating)
    #[arg(long)]
    dry_run_only: bool,

    /// Directory where RollbackSnapshot JSON receipts are persisted across restarts
    #[arg(long, value_name = "PATH")]
    rollback_dir: Option<PathBuf>,

    /// Protected root directory that mutating actions must never write into (repeatable)
    #[arg(long = "protected-root", value_name = "PATH")]
    protected_roots: Vec<PathBuf>,

    /// Logging verbosity written strictly to stderr (error, warn, info, debug, trace)
    #[arg(long, default_value = "warn")]
    log_level: String,
}

fn policy_from_args(args: &McpCliArgs) -> PolicyMode {
    PolicyMode::from_flags(args.allow_mutating, args.dry_run_only)
}

fn main() -> anyhow::Result<()> {
    let args = McpCliArgs::parse();
    init_logging(&args.log_level);
    let policy = policy_from_args(&args);

    if args.tools {
        let manifest = get_tools_manifest(policy);
        println!("{}", serde_json::to_string_pretty(&manifest)?);
        return Ok(());
    }

    let rollback_store = match args.rollback_dir {
        Some(dir) => Arc::new(RollbackStore::with_dir(dir)?),
        None => Arc::new(RollbackStore::in_memory()),
    };

    run_stdio_server_with_options(policy, rollback_store, args.protected_roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_cli_defaults_to_read_only_and_parses_flags() {
        let default_args = McpCliArgs::try_parse_from(["winctl2rust-mcp"]).unwrap();
        assert!(!default_args.tools);
        assert!(!default_args.allow_mutating);
        assert!(!default_args.dry_run_only);
        assert_eq!(default_args.log_level, "warn");
        assert_eq!(policy_from_args(&default_args), PolicyMode::ReadOnlyOnly);

        let mut_args =
            McpCliArgs::try_parse_from(["winctl2rust-mcp", "--tools", "--allow-mutating", "--log-level", "info"])
                .unwrap();
        assert!(mut_args.tools);
        assert!(mut_args.allow_mutating);
        assert!(!mut_args.dry_run_only);
        assert_eq!(mut_args.log_level, "info");
        assert_eq!(policy_from_args(&mut_args), PolicyMode::AllowMutating);

        let dry_args = McpCliArgs::try_parse_from(["winctl2rust-mcp", "--dry-run-only"]).unwrap();
        assert!(dry_args.dry_run_only);
        assert_eq!(policy_from_args(&dry_args), PolicyMode::DryRunOnly);

        let both_args = McpCliArgs::try_parse_from([
            "winctl2rust-mcp",
            "--allow-mutating",
            "--dry-run-only",
            "--rollback-dir",
            "C:\\temp\\rb",
        ])
        .unwrap();
        assert!(both_args.allow_mutating);
        assert!(both_args.dry_run_only);
        assert_eq!(both_args.rollback_dir, Some(PathBuf::from("C:\\temp\\rb")));
        assert_eq!(policy_from_args(&both_args), PolicyMode::DryRunOnly);
    }
}
