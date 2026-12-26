#![forbid(unsafe_code)]

pub mod error;
pub mod logging;
pub mod policy;
pub mod privilege;
pub mod registry;

pub use error::{WinctlError, WinctlResult};
pub use guap_mcp::{RollbackSnapshot, RollbackStore};
pub use logging::init_logging;
pub use policy::{
    ExecutionOptions, R4_FORBIDDEN_IDENTIFIERS, dry_run_preview, dry_run_preview_with_snapshot,
    ensure_no_symlink_components, record_and_attach_rollback_snapshot, validate_r4_compliance, validate_safe_path,
    write_bytes_atomic_no_symlink,
};
pub use privilege::{DefaultPrivilegeProbe, PrivilegeProbe, PrivilegeStatus};
pub use registry::{SuiteToolInfo, ToolBundle, ToolCategory, builtin_suite_catalog};
