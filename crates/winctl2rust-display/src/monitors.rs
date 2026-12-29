use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use guap_mcp::{ActionCommand, ActionRiskLevel, McpToolError, RollbackSnapshot, RollbackStore};
use guap_table::{
    CellValue, ColumnDef, ColumnType, Row, TableData, TableError, TableProvider, TableQuery, TableSchema, apply_query,
};
use serde::Deserialize;
use serde_json::{Value, json};
use winctl2rust_core::{
    WinctlError, WinctlResult, dry_run_preview_with_snapshot, record_and_attach_rollback_snapshot,
    validate_r4_compliance, validate_safe_path,
};

use crate::backend::{
    DisplayBackend, MonitorApplyOp, MonitorConfigEntry, MonitorConfigProfile, MonitorOrientation, MonitorTopologyInfo,
    topology_to_config_entries,
};

fn monitor_section_sort_key(sec: &str, insertion_idx: usize) -> (u8, usize, usize) {
    let lower = sec.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("monitor")
        && let Ok(num) = rest.trim().parse::<usize>()
    {
        return (0, num, insertion_idx);
    }
    (1, 0, insertion_idx)
}

pub fn parse_monitor_config_ini(text: &str) -> WinctlResult<MonitorConfigProfile> {
    let mut sections: Vec<(String, BTreeMap<String, String>)> = Vec::new();
    let mut current_idx: Option<usize> = None;

    for (line_idx, raw_line) in text.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let sec_name = trimmed[1..trimmed.len() - 1].trim().to_string();
            if sec_name.is_empty() {
                return Err(WinctlError::ParseError(format!(
                    "empty INI section header at line {}",
                    line_idx + 1
                )));
            }
            if let Some(existing) = sections.iter().position(|(s, _)| s.eq_ignore_ascii_case(&sec_name)) {
                current_idx = Some(existing);
            } else {
                sections.push((sec_name, BTreeMap::new()));
                current_idx = Some(sections.len() - 1);
            }
            continue;
        }
        let Some(sec_idx) = current_idx else {
            return Err(WinctlError::ParseError(format!(
                "key=value before any [MonitorN] section at line {}",
                line_idx + 1
            )));
        };
        let (k, v) = trimmed
            .split_once('=')
            .ok_or_else(|| WinctlError::ParseError(format!("expected Key=Value at line {}", line_idx + 1)))?;
        sections[sec_idx]
            .1
            .insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }

    let mut indexed: Vec<(usize, String, BTreeMap<String, String>)> = sections
        .into_iter()
        .enumerate()
        .filter(|(_, (sec, _))| sec.to_ascii_lowercase().starts_with("monitor"))
        .map(|(idx, (sec, map))| (idx, sec, map))
        .collect();
    indexed.sort_by_key(|(idx, sec, _)| monitor_section_sort_key(sec, *idx));

    let mut monitors = Vec::new();
    for (_, sec, map) in indexed {
        let name = map
            .get("name")
            .cloned()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| WinctlError::ParseError(format!("[{sec}] missing Name")))?;
        let monitor_id = map.get("monitorid").cloned().unwrap_or_else(|| name.clone());
        let friendly_name = map.get("friendlyname").cloned().unwrap_or_else(|| name.clone());
        let active = parse_ini_bool(map.get("active").map(String::as_str).unwrap_or("1"))?;
        let primary = parse_ini_bool(map.get("primary").map(String::as_str).unwrap_or("0"))?;
        let width = parse_ini_u32(map.get("width").map(String::as_str).unwrap_or("1920"), "Width")?;
        let height = parse_ini_u32(map.get("height").map(String::as_str).unwrap_or("1080"), "Height")?;
        let bpp = parse_ini_u32(map.get("bitsperpel").map(String::as_str).unwrap_or("32"), "BitsPerPel")?;
        let display_frequency = parse_ini_u32(
            map.get("displayfrequency").map(String::as_str).unwrap_or("60"),
            "DisplayFrequency",
        )?;
        let position_x = parse_ini_i32(map.get("positionx").map(String::as_str).unwrap_or("0"), "PositionX")?;
        let position_y = parse_ini_i32(map.get("positiony").map(String::as_str).unwrap_or("0"), "PositionY")?;
        let orientation_deg = parse_ini_u32(map.get("orientation").map(String::as_str).unwrap_or("0"), "Orientation")?;
        let orientation = MonitorOrientation::from_degrees(orientation_deg)?;

        monitors.push(MonitorConfigEntry {
            monitor_id,
            name,
            friendly_name,
            active,
            primary,
            width,
            height,
            bpp,
            display_frequency,
            position_x,
            position_y,
            orientation,
        });
    }

    if monitors.is_empty() {
        return Err(WinctlError::ParseError(
            "INI monitor profile contained no [MonitorN] sections".to_string(),
        ));
    }
    Ok(MonitorConfigProfile { monitors })
}

pub fn serialize_monitor_config_ini(profile: &MonitorConfigProfile) -> String {
    let mut out = String::new();
    for (idx, m) in profile.monitors.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format!("[Monitor{idx}]\n"));
        out.push_str(&format!("MonitorID={}\n", m.monitor_id));
        out.push_str(&format!("Name={}\n", m.name));
        out.push_str(&format!("FriendlyName={}\n", m.friendly_name));
        out.push_str(&format!("Active={}\n", i32::from(m.active)));
        out.push_str(&format!("Primary={}\n", i32::from(m.primary)));
        out.push_str(&format!("Width={}\n", m.width));
        out.push_str(&format!("Height={}\n", m.height));
        out.push_str(&format!("BitsPerPel={}\n", m.bpp));
        out.push_str(&format!("DisplayFrequency={}\n", m.display_frequency));
        out.push_str(&format!("PositionX={}\n", m.position_x));
        out.push_str(&format!("PositionY={}\n", m.position_y));
        out.push_str(&format!("Orientation={}\n", m.orientation.degrees()));
    }
    out
}

pub fn parse_monitor_config_auto(text: &str) -> WinctlResult<MonitorConfigProfile> {
    let trimmed = text.trim();
    if trimmed.starts_with('{') {
        serde_json::from_str::<MonitorConfigProfile>(trimmed)
            .map_err(|e| WinctlError::ParseError(format!("invalid JSON monitor profile: {e}")))
    } else {
        parse_monitor_config_ini(trimmed)
    }
}

fn parse_ini_bool(raw: &str) -> WinctlResult<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Ok(true),
        "0" | "false" | "no" => Ok(false),
        other => Err(WinctlError::ParseError(format!("invalid INI boolean '{other}'"))),
    }
}

fn parse_ini_u32(raw: &str, field: &str) -> WinctlResult<u32> {
    raw.trim()
        .parse::<u32>()
        .map_err(|_| WinctlError::ParseError(format!("invalid integer '{raw}' for {field}")))
}

fn parse_ini_i32(raw: &str, field: &str) -> WinctlResult<i32> {
    raw.trim()
        .parse::<i32>()
        .map_err(|_| WinctlError::ParseError(format!("invalid signed integer '{raw}' for {field}")))
}

pub fn monitors_table_schema() -> TableSchema {
    TableSchema::new(
        "display_monitors",
        "Multi-Monitor Topology",
        vec![
            ColumnDef::new("monitor_id", "Monitor ID", ColumnType::Text).with_width_hint(220),
            ColumnDef::new("device_name", "Device Name", ColumnType::Text).with_width_hint(140),
            ColumnDef::new("friendly_name", "Friendly Name", ColumnType::Text).with_width_hint(200),
            ColumnDef::new("primary", "Primary", ColumnType::Bool).with_width_hint(70),
            ColumnDef::new("active", "Active", ColumnType::Bool).with_width_hint(70),
            ColumnDef::new("resolution", "Resolution", ColumnType::Text).with_width_hint(120),
            ColumnDef::new("position_xy", "Position", ColumnType::Text).with_width_hint(110),
            ColumnDef::new("orientation", "Orientation", ColumnType::Text).with_width_hint(100),
            ColumnDef::new("bpp", "BPP", ColumnType::Uint).with_width_hint(60),
            ColumnDef::new("refresh_hz", "Refresh Hz", ColumnType::Uint).with_width_hint(90),
            ColumnDef::new("scale_pct", "Scale %", ColumnType::Uint).with_width_hint(80),
        ],
    )
}

pub fn monitor_to_row(id: u64, m: &MonitorTopologyInfo) -> Row {
    Row::new(
        id,
        vec![
            CellValue::Text(m.monitor_id.clone()),
            CellValue::Text(m.device_name.clone()),
            CellValue::Text(m.friendly_name.clone()),
            CellValue::Bool(m.primary),
            CellValue::Bool(m.active),
            CellValue::Text(format!("{}x{}", m.width, m.height)),
            CellValue::Text(format!("{},{}", m.position_x, m.position_y)),
            CellValue::Text(m.orientation.to_string()),
            CellValue::Uint(u64::from(m.bpp)),
            CellValue::Uint(u64::from(m.refresh_hz)),
            CellValue::Uint(u64::from(m.scale_pct)),
        ],
    )
    .with_detail_json(serde_json::to_value(m).unwrap_or(Value::Null))
}

pub struct MonitorsTableProvider {
    backend: Arc<dyn DisplayBackend>,
}

impl MonitorsTableProvider {
    pub fn new(backend: Arc<dyn DisplayBackend>) -> Self {
        Self { backend }
    }
}

impl TableProvider for MonitorsTableProvider {
    fn tool_id(&self) -> &'static str {
        "display_monitors"
    }

    fn description(&self) -> &'static str {
        "Enumerate multi-monitor topology, resolution, DPI scale, orientation, and primary display"
    }

    fn schema(&self) -> TableSchema {
        monitors_table_schema()
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn query(&self, req: &TableQuery) -> Result<TableData, TableError> {
        let monitors = self
            .backend
            .list_monitors()
            .map_err(|e| TableError::Provider(e.to_string()))?;
        let rows: Vec<Row> = monitors
            .iter()
            .enumerate()
            .map(|(idx, m)| monitor_to_row(idx as u64 + 1, m))
            .collect();
        apply_query(&self.schema(), &rows, req)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct MonitorsApplyInput {
    operation: String,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    x: Option<i32>,
    #[serde(default)]
    y: Option<i32>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    refresh_hz: Option<u32>,
    #[serde(default)]
    bpp: Option<u32>,
    #[serde(default)]
    orientation: Option<u32>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    profile_text: Option<String>,
    #[serde(default)]
    profile: Option<MonitorConfigProfile>,
}

pub struct MonitorsApplyAction {
    backend: Arc<dyn DisplayBackend>,
    rollback_store: Arc<RollbackStore>,
}

impl MonitorsApplyAction {
    pub fn new(backend: Arc<dyn DisplayBackend>) -> Self {
        Self::with_rollback_store(backend, Arc::new(RollbackStore::in_memory()))
    }

    pub fn with_rollback_store(backend: Arc<dyn DisplayBackend>, rollback_store: Arc<RollbackStore>) -> Self {
        Self {
            backend,
            rollback_store,
        }
    }

    pub fn rollback_store(&self) -> &Arc<RollbackStore> {
        &self.rollback_store
    }
}

impl ActionCommand for MonitorsApplyAction {
    fn command_id(&self) -> &'static str {
        "display_monitors_apply"
    }

    fn description(&self) -> &'static str {
        "Apply multi-monitor display topology changes (primary, enable/disable, move, resolution, orientation, save/load profile)"
    }

    fn risk_level(&self) -> ActionRiskLevel {
        ActionRiskLevel::Mutating
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "operation": {
                    "type": "string",
                    "enum": [
                        "set_primary",
                        "enable",
                        "disable",
                        "move",
                        "set_resolution",
                        "set_orientation",
                        "save_config",
                        "load_config"
                    ]
                },
                "target": { "type": "string", "description": "Device name (\\\\.\\DISPLAY1), Monitor ID, or friendly name" },
                "x": { "type": "integer" },
                "y": { "type": "integer" },
                "width": { "type": "integer", "minimum": 1 },
                "height": { "type": "integer", "minimum": 1 },
                "refresh_hz": { "type": "integer", "minimum": 1 },
                "bpp": { "type": "integer", "minimum": 8 },
                "orientation": { "type": "integer", "enum": [0, 90, 180, 270] },
                "path": { "type": "string", "description": "Optional profile file path for save_config/load_config" },
                "format": { "type": "string", "enum": ["json", "ini"] },
                "profile_text": { "type": "string" },
                "profile": { "type": "object" }
            },
            "required": ["operation"]
        })
    }

    fn supports_rollback(&self) -> bool {
        true
    }

    fn rollback(&self, snapshot: &RollbackSnapshot, dry_run: bool) -> Result<Value, McpToolError> {
        if snapshot.action != self.command_id() {
            return Err(McpToolError::InvalidParams(format!(
                "snapshot action '{}' does not match '{}'",
                snapshot.action,
                self.command_id()
            )));
        }
        if !snapshot.restorable {
            return Err(McpToolError::InvalidParams(format!(
                "rollback snapshot '{}' for '{}' is not restorable",
                snapshot.snapshot_id, snapshot.action
            )));
        }
        let op = snapshot
            .before_state
            .get("operation")
            .and_then(Value::as_str)
            .ok_or_else(|| McpToolError::InvalidParams("snapshot missing 'before_state.operation'".to_string()))?;

        if op == "save_config" {
            let prior_file = snapshot.before_state.get("prior_file");
            let Some(pf_obj) = prior_file.and_then(Value::as_object) else {
                return Ok(json!({
                    "dry_run": dry_run,
                    "applied": false,
                    "rolled_back": true,
                    "action": self.command_id(),
                    "snapshot_id": snapshot.snapshot_id,
                    "target": snapshot.target,
                    "restored": { "operation": "save_config", "note": "stdout serialization modified no file" },
                }));
            };
            let raw_path = pf_obj
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| McpToolError::InvalidParams("prior_file missing 'path'".to_string()))?;
            let path = validate_safe_path(raw_path, "path").map_err(McpToolError::from)?;
            validate_r4_compliance(op, std::slice::from_ref(&path)).map_err(McpToolError::from)?;
            let existed_before = pf_obj.get("existed_before").and_then(Value::as_bool).unwrap_or(false);
            let prior_truncated = pf_obj.get("prior_truncated").and_then(Value::as_bool).unwrap_or(false);
            if prior_truncated {
                return Err(McpToolError::InvalidParams(
                    "prior monitor config file exceeded 64 KiB and cannot be automatically restored".to_string(),
                ));
            }
            if dry_run {
                return Ok(json!({
                    "dry_run": true,
                    "applied": false,
                    "rolled_back": false,
                    "action": self.command_id(),
                    "snapshot_id": snapshot.snapshot_id,
                    "target": snapshot.target,
                    "plan": {
                        "operation": if existed_before { "restore_saved_config" } else { "remove_saved_config" },
                        "path": path,
                        "currently_exists": Path::new(&path).exists(),
                    }
                }));
            }
            if existed_before {
                let content = pf_obj
                    .get("prior_content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| McpToolError::InvalidParams("prior_file missing 'prior_content'".to_string()))?;
                winctl2rust_core::write_bytes_atomic_no_symlink(Path::new(&path), content.as_bytes(), "path")
                    .map_err(McpToolError::from)?;
                return Ok(json!({
                    "dry_run": false,
                    "applied": true,
                    "rolled_back": true,
                    "action": self.command_id(),
                    "snapshot_id": snapshot.snapshot_id,
                    "target": snapshot.target,
                    "restored": { "operation": "restore_saved_config", "path": path },
                }));
            }
            winctl2rust_core::ensure_no_symlink_components(Path::new(&path), "path").map_err(McpToolError::from)?;
            let removed = match fs::remove_file(Path::new(&path)) {
                Ok(()) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => {
                    return Err(McpToolError::ExecutionFailed(format!("failed removing '{path}': {e}")));
                }
            };
            return Ok(json!({
                "dry_run": false,
                "applied": removed,
                "rolled_back": true,
                "action": self.command_id(),
                "snapshot_id": snapshot.snapshot_id,
                "target": snapshot.target,
                "restored": { "operation": "remove_saved_config", "path": path, "already_absent": !removed },
            }));
        }

        let profile_val = snapshot
            .before_state
            .get("profile")
            .cloned()
            .filter(|v| !v.is_null())
            .ok_or_else(|| McpToolError::InvalidParams("snapshot missing 'before_state.profile'".to_string()))?;
        let profile: MonitorConfigProfile = serde_json::from_value(profile_val)
            .map_err(|e| McpToolError::InvalidParams(format!("invalid 'before_state.profile': {e}")))?;
        let current_mons = self.backend.list_monitors().map_err(McpToolError::from)?;

        if dry_run {
            return Ok(json!({
                "dry_run": true,
                "applied": false,
                "rolled_back": false,
                "action": self.command_id(),
                "snapshot_id": snapshot.snapshot_id,
                "target": snapshot.target,
                "plan": {
                    "operation": "load_config",
                    "source_operation": op,
                    "restore_monitor_count": profile.monitors.len(),
                    "current_monitors": topology_to_config_entries(&current_mons),
                }
            }));
        }

        let res = self
            .backend
            .apply_monitor_action(&MonitorApplyOp::LoadConfig { profile })
            .map_err(McpToolError::from)?;
        Ok(json!({
            "dry_run": false,
            "applied": true,
            "rolled_back": true,
            "action": self.command_id(),
            "snapshot_id": snapshot.snapshot_id,
            "target": snapshot.target,
            "restored": res,
        }))
    }

    fn execute(&self, args: &Value, dry_run: bool) -> Result<Value, McpToolError> {
        let input: MonitorsApplyInput = serde_json::from_value(args.clone())
            .map_err(|e| McpToolError::InvalidParams(format!("invalid display_monitors_apply request: {e}")))?;

        let validated_path = match input.path.as_deref() {
            Some(raw) => Some(validate_safe_path(raw, "path").map_err(McpToolError::from)?),
            None => None,
        };

        let mut r4_args = Vec::new();
        if let Some(ref t) = input.target {
            r4_args.push(t.clone());
        }
        if let Some(ref p) = validated_path {
            r4_args.push(p.clone());
        }
        validate_r4_compliance(&input.operation, &r4_args).map_err(McpToolError::from)?;

        let op_norm = input.operation.trim().to_ascii_lowercase();
        let require_target = || -> Result<String, McpToolError> {
            let t = input
                .target
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| McpToolError::InvalidParams(format!("operation '{op_norm}' requires 'target'")))?;
            Ok(t.to_string())
        };

        let parsed_op = match op_norm.as_str() {
            "set_primary" => MonitorApplyOp::SetPrimary {
                target: require_target()?,
            },
            "enable" => MonitorApplyOp::Enable {
                target: require_target()?,
            },
            "disable" => MonitorApplyOp::Disable {
                target: require_target()?,
            },
            "move" => {
                let target = require_target()?;
                let x = input
                    .x
                    .ok_or_else(|| McpToolError::InvalidParams("move requires 'x'".to_string()))?;
                let y = input
                    .y
                    .ok_or_else(|| McpToolError::InvalidParams("move requires 'y'".to_string()))?;
                MonitorApplyOp::Move { target, x, y }
            }
            "set_resolution" => {
                let target = require_target()?;
                let width = input.width.filter(|&w| w > 0).ok_or_else(|| {
                    McpToolError::InvalidParams("set_resolution requires positive 'width'".to_string())
                })?;
                let height = input.height.filter(|&h| h > 0).ok_or_else(|| {
                    McpToolError::InvalidParams("set_resolution requires positive 'height'".to_string())
                })?;
                MonitorApplyOp::SetResolution {
                    target,
                    width,
                    height,
                    refresh_hz: input.refresh_hz,
                    bpp: input.bpp,
                }
            }
            "set_orientation" => {
                let target = require_target()?;
                let deg = input.orientation.ok_or_else(|| {
                    McpToolError::InvalidParams("set_orientation requires 'orientation' (0|90|180|270)".to_string())
                })?;
                let orientation = MonitorOrientation::from_degrees(deg).map_err(McpToolError::from)?;
                MonitorApplyOp::SetOrientation { target, orientation }
            }
            "save_config" => MonitorApplyOp::SaveConfig {
                path: validated_path.clone(),
                format: input.format.clone(),
            },
            "load_config" => {
                let profile = if let Some(p) = input.profile {
                    p
                } else if let Some(ref text) = input.profile_text {
                    parse_monitor_config_auto(text).map_err(McpToolError::from)?
                } else if let Some(ref path) = validated_path {
                    const MAX_MONITOR_CONFIG_BYTES: usize = 1024 * 1024;
                    let content = read_bounded_utf8_file(Path::new(path), MAX_MONITOR_CONFIG_BYTES)
                        .map_err(|e| McpToolError::ExecutionFailed(format!("failed to read '{path}': {e}")))?;
                    parse_monitor_config_auto(&content).map_err(McpToolError::from)?
                } else {
                    return Err(McpToolError::InvalidParams(
                        "load_config requires 'profile', 'profile_text', or 'path'".to_string(),
                    ));
                };
                if profile.monitors.is_empty() || !profile.monitors.iter().any(|m| m.active) {
                    return Err(McpToolError::from(WinctlError::InvalidInput(
                        "monitor profile must contain at least one active monitor".to_string(),
                    )));
                }
                MonitorApplyOp::LoadConfig { profile }
            }
            other => {
                return Err(McpToolError::InvalidParams(format!(
                    "unsupported display_monitors_apply operation '{other}'"
                )));
            }
        };

        if let MonitorApplyOp::SaveConfig { ref path, ref format } = parsed_op {
            let (prior_file, save_restorable) = capture_save_config_prior_file(path.as_deref(), !dry_run);
            let target_label = path.clone().unwrap_or_else(|| "save_config:stdout".to_string());
            let restore_hint = match path {
                Some(p) if save_restorable => {
                    format!("Restore or delete monitor profile file '{p}' using captured before_state")
                }
                Some(_) if dry_run => {
                    "Dry-run omits pre-existing file contents; execute with dry_run=false to capture a restorable snapshot"
                        .to_string()
                }
                Some(p) => {
                    format!("Existing monitor profile file '{p}' exceeded 64 KiB or was unreadable; restore manually")
                }
                None => "In-memory serialization only; no OS or file state modified".to_string(),
            };
            let snapshot = RollbackSnapshot::new(
                self.command_id(),
                target_label,
                json!({
                    "operation": "save_config",
                    "prior_file": prior_file,
                }),
                restore_hint,
                save_restorable,
            );
            if dry_run {
                return Ok(dry_run_preview_with_snapshot(
                    self.command_id(),
                    "Preview multi-monitor display configuration without calling ChangeDisplaySettingsExW/SetDisplayConfig",
                    json!({
                        "operation": op_norm,
                        "parsed_op": parsed_op,
                    }),
                    snapshot,
                ));
            }
            let monitors = self.backend.list_monitors().map_err(McpToolError::from)?;
            let profile = MonitorConfigProfile {
                monitors: topology_to_config_entries(&monitors),
            };
            let fmt_norm = format.as_deref().unwrap_or("ini").trim().to_ascii_lowercase();
            let serialized = match fmt_norm.as_str() {
                "json" => {
                    serde_json::to_string_pretty(&profile).map_err(|e| McpToolError::ExecutionFailed(e.to_string()))?
                }
                "ini" => serialize_monitor_config_ini(&profile),
                other => {
                    return Err(McpToolError::InvalidParams(format!(
                        "unsupported save_config format '{other}' (expected json or ini)"
                    )));
                }
            };
            if let Some(p) = path {
                winctl2rust_core::write_bytes_atomic_no_symlink(Path::new(p), serialized.as_bytes(), "path")
                    .map_err(McpToolError::from)?;
            }
            return record_and_attach_rollback_snapshot(
                &self.rollback_store,
                json!({
                    "dry_run": false,
                    "applied": true,
                    "operation": "save_config",
                    "format": fmt_norm,
                    "path": path,
                    "profile": profile,
                    "serialized": serialized,
                }),
                snapshot,
            );
        }

        let before_profile = self.backend.list_monitors().ok().map(|mons| MonitorConfigProfile {
            monitors: topology_to_config_entries(&mons),
        });
        let target_label = input.target.clone().unwrap_or_else(|| op_norm.clone());
        let snapshot = RollbackSnapshot::new(
            self.command_id(),
            target_label,
            json!({
                "operation": op_norm,
                "profile": before_profile,
            }),
            "Restore prior display topology via display_monitors_apply with operation='load_config' and before_state.profile",
            before_profile.is_some(),
        );

        if dry_run {
            return Ok(dry_run_preview_with_snapshot(
                self.command_id(),
                "Preview multi-monitor display configuration without calling ChangeDisplaySettingsExW/SetDisplayConfig",
                json!({
                    "operation": op_norm,
                    "parsed_op": parsed_op,
                }),
                snapshot,
            ));
        }

        let res = self
            .backend
            .apply_monitor_action(&parsed_op)
            .map_err(McpToolError::from)?;
        record_and_attach_rollback_snapshot(
            &self.rollback_store,
            json!({
                "dry_run": false,
                "applied": true,
                "result": res,
            }),
            snapshot,
        )
    }
}

const MAX_SAVE_CONFIG_SNAPSHOT_BYTES: usize = 65_536;

fn read_bounded_utf8_file(path: &Path, max_bytes: usize) -> Result<String, String> {
    winctl2rust_core::ensure_no_symlink_components(path, "path").map_err(|e| e.to_string())?;
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!("refusing non-regular file '{}'", path.display()));
    }
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    let opened_meta = file.metadata().map_err(|e| e.to_string())?;
    if opened_meta.file_type().is_symlink() || !opened_meta.file_type().is_file() {
        return Err(format!("refusing non-regular file '{}'", path.display()));
    }
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > max_bytes {
        return Err(format!("file exceeds maximum size limit ({max_bytes} bytes)"));
    }
    String::from_utf8(buf).map_err(|e| format!("file is not valid UTF-8: {e}"))
}

fn capture_save_config_prior_file(path: Option<&str>, capture_file_contents: bool) -> (Option<Value>, bool) {
    let Some(p) = path else {
        return (None, true);
    };
    let target = Path::new(p);
    let existed = match fs::symlink_metadata(target) {
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => {
            return (
                Some(json!({
                    "path": p,
                    "existed_before": true,
                    "prior_content": Value::Null,
                    "prior_truncated": true,
                })),
                false,
            );
        }
    };
    if !existed {
        return (
            Some(json!({
                "path": p,
                "existed_before": false,
                "prior_content": Value::Null,
                "prior_truncated": false,
            })),
            true,
        );
    }
    let (prior_content, prior_truncated) =
        if !capture_file_contents || winctl2rust_core::ensure_no_symlink_components(target, "path").is_err() {
            (None, true)
        } else {
            match read_bounded_utf8_file(target, MAX_SAVE_CONFIG_SNAPSHOT_BYTES) {
                Ok(s) => (Some(s), false),
                Err(_) => (None, true),
            }
        };
    let restorable = prior_content.is_some();
    (
        Some(json!({
            "path": p,
            "existed_before": true,
            "prior_content": prior_content,
            "prior_truncated": prior_truncated,
        })),
        restorable,
    )
}

#[cfg(test)]
mod security_tests {
    use super::*;
    use crate::backend::MockDisplayBackend;

    #[test]
    fn save_and_load_config_reject_traversal_and_directory_targets() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(MockDisplayBackend::with_sample_data());
        let cmd = MonitorsApplyAction::new(backend);

        let err = cmd
            .execute(
                &json!({
                    "operation": "save_config",
                    "path": dir.path().join("..").join("escape.ini").to_string_lossy(),
                    "confirm_destructive": true,
                }),
                false,
            )
            .unwrap_err();
        assert!(matches!(err, McpToolError::InvalidParams(_)), "unexpected err: {err:?}");

        let sub = dir.path().join("subdir");
        fs::create_dir(&sub).unwrap();
        assert!(read_bounded_utf8_file(&sub, 1024).is_err());

        #[cfg(unix)]
        {
            let real = dir.path().join("real.ini");
            fs::write(&real, b"orig").unwrap();
            let link = dir.path().join("link.ini");
            std::os::unix::fs::symlink(&real, &link).unwrap();

            let err = cmd
                .execute(
                    &json!({
                        "operation": "save_config",
                        "path": link.to_string_lossy(),
                        "confirm_destructive": true,
                    }),
                    false,
                )
                .unwrap_err();
            assert!(matches!(err, McpToolError::PolicyDenied(_)), "unexpected err: {err:?}");
            assert_eq!(fs::read(&real).unwrap(), b"orig");
            assert!(read_bounded_utf8_file(&link, 1024).is_err());
        }
    }
}
