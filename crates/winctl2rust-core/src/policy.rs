use std::path::{Component, Path};

use guap_mcp::{ActionRiskLevel, McpToolError, RollbackSnapshot, RollbackStore};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{WinctlError, WinctlResult};

pub const R4_FORBIDDEN_IDENTIFIERS: &[&str] = &[
    "runasdate",
    "cred2rust",
    "creddump",
    "sniffpass",
    "lsass",
    "samdump",
    "mimikatz",
    "createremotethread",
    "ntcreatethreadex",
    "queueuserapc",
    "setwindowshookex",
    "socketsniff",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionOptions {
    pub dry_run: bool,
    pub allow_mutating: bool,
    pub confirm_destructive: bool,
}

impl ExecutionOptions {
    pub fn read_only() -> Self {
        Self::default()
    }

    pub fn dry_run_only() -> Self {
        Self {
            dry_run: true,
            allow_mutating: false,
            confirm_destructive: false,
        }
    }

    pub fn allow_all_mutating() -> Self {
        Self {
            dry_run: false,
            allow_mutating: true,
            confirm_destructive: true,
        }
    }

    pub fn can_mutate(self) -> bool {
        !self.dry_run && self.allow_mutating && self.confirm_destructive
    }

    pub fn validate_action(self, action_id: &str, risk: ActionRiskLevel) -> WinctlResult<()> {
        if risk == ActionRiskLevel::ReadOnly || self.dry_run {
            return Ok(());
        }
        if !self.allow_mutating {
            return Err(WinctlError::PolicyDenied(format!(
                "action '{action_id}' is mutating ({risk:?}) and requires allow_mutating=true or dry_run=true"
            )));
        }
        if !self.confirm_destructive {
            return Err(WinctlError::PolicyDenied(format!(
                "action '{action_id}' is mutating ({risk:?}) and requires confirm_destructive=true"
            )));
        }
        Ok(())
    }
}

pub fn validate_r4_compliance(program_or_verb: &str, args: &[String]) -> WinctlResult<()> {
    check_r4_token("target", program_or_verb)?;
    for (idx, arg) in args.iter().enumerate() {
        check_r4_token(&format!("arg[{idx}]"), arg)?;
    }
    Ok(())
}

pub fn validate_safe_path(raw: &str, field_name: &str) -> WinctlResult<String> {
    if raw.contains('\0') {
        return Err(WinctlError::InvalidInput(format!(
            "{field_name} must not contain NUL bytes"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(WinctlError::InvalidInput(format!("{field_name} must not be empty")));
    }
    let normalized = trimmed.replace('/', "\\");
    if normalized.starts_with(r"\\") || normalized.starts_with(r"\??\") {
        return Err(WinctlError::InvalidInput(format!(
            "{field_name} must not use UNC network shares or Windows device/verbatim prefixes"
        )));
    }
    let p = Path::new(trimmed);
    if guap_table::path_guard::has_reserved_windows_device_prefix(p)
        || guap_table::path_guard::has_ntfs_ads(p)
        || guap_table::path_guard::has_reserved_windows_device_name(p)
    {
        return Err(WinctlError::InvalidInput(format!(
            "{field_name} must not use NTFS ADS, device namespace prefixes, or reserved Windows device names"
        )));
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) || trimmed.split(['/', '\\']).any(|seg| seg == "..") {
        return Err(WinctlError::InvalidInput(format!(
            "{field_name} must not contain parent-directory ('..') traversal"
        )));
    }
    Ok(trimmed.to_string())
}

fn is_windows_reparse_point(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

/// Rejects symlinks and Windows reparse points on any existing component of `path`.
pub fn ensure_no_symlink_components(path: &Path, field_name: &str) -> WinctlResult<()> {
    let mut prefix = std::path::PathBuf::new();
    for comp in path.components() {
        prefix.push(comp);
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => continue,
            Component::ParentDir => {
                return Err(WinctlError::InvalidInput(format!(
                    "{field_name} must not contain parent-directory ('..') traversal"
                )));
            }
            Component::Normal(_) => match std::fs::symlink_metadata(&prefix) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || is_windows_reparse_point(&meta) {
                        #[cfg(target_os = "macos")]
                        if matches!(prefix.as_os_str().to_str(), Some("/var" | "/tmp" | "/etc")) {
                            continue;
                        }
                        return Err(WinctlError::PolicyDenied(format!(
                            "refusing symlink or reparse point in {field_name}: {}",
                            prefix.display()
                        )));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(WinctlError::Io(err)),
            },
        }
    }
    Ok(())
}

/// Atomically writes `bytes` to `path` via a `create_new` sibling temporary file,
/// rejecting symlinks and Windows reparse points on ancestors and target.
pub fn write_bytes_atomic_no_symlink(path: &Path, bytes: &[u8], field_name: &str) -> WinctlResult<()> {
    use std::io::Write as _;

    ensure_no_symlink_components(path, field_name)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    ensure_no_symlink_components(path, field_name)?;

    let parent_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("out");
    let pid = std::process::id();
    let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let mut temp_path = parent_dir.join(format!(".{file_name}.{pid}.{nanos}.tmp"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = match opts.open(&temp_path) {
        Ok(f) => f,
        Err(_) => {
            temp_path = parent_dir.join(format!(".{file_name}.{pid}.{nanos}.1.tmp"));
            opts.open(&temp_path)?
        }
    };
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&temp_path);
        return Err(WinctlError::Io(err));
    }
    if let Err(err) = ensure_no_symlink_components(path, field_name) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(WinctlError::Io(err));
    }
    Ok(())
}

fn check_r4_token(field: &str, value: &str) -> WinctlResult<()> {
    let lower = value.to_ascii_lowercase();
    for forbidden in R4_FORBIDDEN_IDENTIFIERS {
        if lower.contains(forbidden) {
            return Err(WinctlError::PolicyDenied(format!(
                "R4 compliance violation in {field}: prohibited identifier '{forbidden}' detected"
            )));
        }
    }
    Ok(())
}

pub fn dry_run_preview(command_id: &str, description: &str, planned_steps: Value) -> Value {
    json!({
        "dry_run": true,
        "applied": false,
        "command_id": command_id,
        "description": description,
        "plan": planned_steps,
    })
}

pub fn dry_run_preview_with_snapshot(
    command_id: &str,
    description: &str,
    planned_steps: Value,
    snapshot: RollbackSnapshot,
) -> Value {
    json!({
        "dry_run": true,
        "applied": false,
        "command_id": command_id,
        "description": description,
        "plan": planned_steps,
        "rollback_snapshot": snapshot,
    })
}

/// Records a pre-mutation [`RollbackSnapshot`] in the given [`RollbackStore`] and
/// attaches it as `"rollback_snapshot"` to a JSON object response.
pub fn record_and_attach_rollback_snapshot(
    store: &RollbackStore,
    mut response: Value,
    snapshot: RollbackSnapshot,
) -> Result<Value, McpToolError> {
    let recorded = store.record(snapshot)?;
    if let Some(obj) = response.as_object_mut() {
        obj.insert(
            "rollback_snapshot".to_string(),
            serde_json::to_value(&recorded).unwrap_or(Value::Null),
        );
    }
    Ok(response)
}

#[cfg(test)]
mod security_tests {
    use super::*;

    #[test]
    fn validate_safe_path_rejects_unc_device_ads_reserved_and_traversal() {
        for bad in [
            "",
            "   ",
            "foo\0bar",
            r"\\server\share\file.ini",
            "//server/share/file.ini",
            r"\\.\PhysicalDrive0",
            r"\\?\C:\Windows\win.ini",
            r"\??\C:\Windows\win.ini",
            r"C:\safe\file.ini:ads",
            r"C:\safe\CON.txt",
            r"C:\safe\..\escape.ini",
        ] {
            assert!(
                validate_safe_path(bad, "test_path").is_err(),
                "expected rejection: {bad:?}"
            );
        }
        assert!(validate_safe_path(r"C:\safe\app.ini", "test_path").is_ok());
        assert!(validate_safe_path("relative/app.ini", "test_path").is_ok());
    }
}
