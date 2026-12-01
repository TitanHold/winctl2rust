use std::sync::Arc;

use guap_mcp::{ActionCommand, ActionRiskLevel, McpToolError, RollbackSnapshot, RollbackStore};
use guap_table::{
    CellValue, ColumnDef, ColumnType, Row, TableData, TableError, TableProvider, TableQuery, TableSchema, apply_query,
};
use serde::Deserialize;
use serde_json::{Value, json};
use winctl2rust_core::{dry_run_preview_with_snapshot, record_and_attach_rollback_snapshot, validate_r4_compliance};

use crate::backend::{DesktopBackend, TopWindowInfo, WindowListerOp, format_hwnd, parse_hwnd};

pub fn windows_table_schema() -> TableSchema {
    TableSchema::new(
        "desktop_windows",
        "Open Windows",
        vec![
            ColumnDef::new("hwnd", "HWND", ColumnType::Hex).with_width_hint(110),
            ColumnDef::new("title", "Title", ColumnType::Text).with_width_hint(240),
            ColumnDef::new("class_name", "Class Name", ColumnType::Text).with_width_hint(160),
            ColumnDef::new("pid", "PID", ColumnType::Uint).with_width_hint(70),
            ColumnDef::new("process_name", "Process", ColumnType::Text).with_width_hint(150),
            ColumnDef::new("state", "State", ColumnType::Text).with_width_hint(90),
            ColumnDef::new("bounds", "Bounds", ColumnType::Text).with_width_hint(150),
            ColumnDef::new("width", "Width", ColumnType::Uint).with_width_hint(75),
            ColumnDef::new("height", "Height", ColumnType::Uint).with_width_hint(75),
            ColumnDef::new("visible", "Visible", ColumnType::Bool).with_width_hint(70),
            ColumnDef::new("minimized", "Minimized", ColumnType::Bool).with_width_hint(80),
            ColumnDef::new("maximized", "Maximized", ColumnType::Bool).with_width_hint(80),
        ],
    )
}

pub fn top_window_to_row(id: u64, w: &TopWindowInfo) -> Row {
    let width = u64::try_from(w.right.saturating_sub(w.left).max(0)).unwrap_or(0);
    let height = u64::try_from(w.bottom.saturating_sub(w.top).max(0)).unwrap_or(0);
    Row::new(
        id,
        vec![
            CellValue::Text(format_hwnd(w.hwnd)),
            CellValue::Text(w.title.clone()),
            CellValue::Text(w.class_name.clone()),
            CellValue::Uint(u64::from(w.pid)),
            CellValue::Text(w.process_name.clone()),
            CellValue::Text(w.state.clone()),
            CellValue::Text(format!("{},{},{},{}", w.left, w.top, w.right, w.bottom)),
            CellValue::Uint(width),
            CellValue::Uint(height),
            CellValue::Bool(w.visible),
            CellValue::Bool(w.minimized),
            CellValue::Bool(w.maximized),
        ],
    )
    .with_detail_json(serde_json::to_value(w).unwrap_or(Value::Null))
}

pub struct WindowsTableProvider {
    backend: Arc<dyn DesktopBackend>,
}

impl WindowsTableProvider {
    pub fn new(backend: Arc<dyn DesktopBackend>) -> Self {
        Self { backend }
    }
}

impl TableProvider for WindowsTableProvider {
    fn tool_id(&self) -> &'static str {
        "desktop_windows"
    }

    fn description(&self) -> &'static str {
        "List open top-level windows with placement state and bounds"
    }

    fn schema(&self) -> TableSchema {
        windows_table_schema()
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn query(&self, req: &TableQuery) -> Result<TableData, TableError> {
        let windows = self
            .backend
            .list_top_windows()
            .map_err(|e| TableError::Provider(e.to_string()))?;
        let rows: Vec<Row> = windows
            .iter()
            .enumerate()
            .map(|(idx, w)| top_window_to_row(idx as u64 + 1, w))
            .collect();
        apply_query(&self.schema(), &rows, req)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct WindowsControlInput {
    operation: String,
    hwnd: String,
}

pub struct WindowsControlAction {
    backend: Arc<dyn DesktopBackend>,
    rollback_store: Arc<RollbackStore>,
}

impl WindowsControlAction {
    pub fn new(backend: Arc<dyn DesktopBackend>) -> Self {
        Self::with_rollback_store(backend, Arc::new(RollbackStore::in_memory()))
    }

    pub fn with_rollback_store(backend: Arc<dyn DesktopBackend>, rollback_store: Arc<RollbackStore>) -> Self {
        Self {
            backend,
            rollback_store,
        }
    }

    pub fn rollback_store(&self) -> &Arc<RollbackStore> {
        &self.rollback_store
    }
}

impl ActionCommand for WindowsControlAction {
    fn command_id(&self) -> &'static str {
        "desktop_windows_control"
    }

    fn description(&self) -> &'static str {
        "Minimize, maximize, restore, focus, or close an open window"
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
                    "enum": ["minimize", "maximize", "restore", "close", "focus"]
                },
                "hwnd": {
                    "type": "string",
                    "description": "Target top-level HWND (hex '0x...' or decimal)"
                }
            },
            "required": ["operation", "hwnd"]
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
        let win_val = snapshot
            .before_state
            .get("window")
            .cloned()
            .filter(|v| !v.is_null())
            .ok_or_else(|| McpToolError::InvalidParams("snapshot missing 'before_state.window'".to_string()))?;
        let prev: TopWindowInfo = serde_json::from_value(win_val)
            .map_err(|e| McpToolError::InvalidParams(format!("invalid 'before_state.window': {e}")))?;

        let inverse_op = if prev.minimized {
            WindowListerOp::Minimize
        } else if prev.maximized {
            WindowListerOp::Maximize
        } else if prev.state == "Focused" {
            WindowListerOp::Focus
        } else {
            WindowListerOp::Restore
        };

        let current = self
            .backend
            .list_top_windows()
            .map_err(McpToolError::from)?
            .into_iter()
            .find(|w| w.hwnd == prev.hwnd);

        if dry_run {
            return Ok(json!({
                "dry_run": true,
                "applied": false,
                "rolled_back": false,
                "action": self.command_id(),
                "snapshot_id": snapshot.snapshot_id,
                "target": snapshot.target,
                "plan": {
                    "hwnd": format_hwnd(prev.hwnd),
                    "inverse_op": inverse_op,
                    "current_window": current,
                    "previous_window": prev,
                }
            }));
        }

        let res = self
            .backend
            .control_top_window(prev.hwnd, &inverse_op)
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
        let input: WindowsControlInput = serde_json::from_value(args.clone())
            .map_err(|e| McpToolError::InvalidParams(format!("invalid desktop_windows_control request: {e}")))?;

        let r4_args = vec![input.hwnd.clone()];
        validate_r4_compliance(&input.operation, &r4_args).map_err(McpToolError::from)?;

        let hwnd = parse_hwnd(&input.hwnd).map_err(McpToolError::from)?;
        let op_norm = input.operation.trim().to_ascii_lowercase();
        let parsed_op = match op_norm.as_str() {
            "minimize" => WindowListerOp::Minimize,
            "maximize" => WindowListerOp::Maximize,
            "restore" => WindowListerOp::Restore,
            "close" => WindowListerOp::Close,
            "focus" => WindowListerOp::Focus,
            other => {
                return Err(McpToolError::InvalidParams(format!(
                    "unsupported desktop_windows_control operation '{other}'"
                )));
            }
        };

        let before_window = self
            .backend
            .list_top_windows()
            .ok()
            .and_then(|list| list.into_iter().find(|w| w.hwnd == hwnd));
        let restorable = !matches!(parsed_op, WindowListerOp::Close) && before_window.is_some();
        let hwnd_hex = format_hwnd(hwnd);
        let restore_hint = if matches!(parsed_op, WindowListerOp::Close) {
            format!("Closing top-level window {hwnd_hex} is irreversible; relaunch owning process if needed")
        } else {
            format!("Restore window {hwnd_hex} placement from before_state.window via desktop_windows_control")
        };
        let snapshot = RollbackSnapshot::new(
            self.command_id(),
            hwnd_hex.clone(),
            json!({
                "operation": op_norm,
                "window": before_window,
            }),
            restore_hint,
            restorable,
        );

        if dry_run {
            return Ok(dry_run_preview_with_snapshot(
                self.command_id(),
                "Preview window placement/state change without modifying live HWND",
                json!({
                    "hwnd": hwnd_hex,
                    "operation": op_norm,
                    "parsed_op": parsed_op,
                }),
                snapshot,
            ));
        }

        let res = self
            .backend
            .control_top_window(hwnd, &parsed_op)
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
