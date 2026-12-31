use std::sync::Arc;

use guap_mcp::{ActionCommand, ActionRiskLevel, McpToolError, RollbackSnapshot, RollbackStore};
use guap_table::{
    CellValue, ColumnDef, ColumnType, Row, TableData, TableError, TableProvider, TableQuery, TableSchema, apply_query,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use winctl2rust_core::{
    WinctlError, WinctlResult, dry_run_preview_with_snapshot, record_and_attach_rollback_snapshot,
    validate_r4_compliance,
};

use crate::backend::{
    AudioBackend, ListenerOptions, MuteAction, PointerWheelEvent, ScreenEdgeKind, WheelCondition, WheelRule,
    resolve_audio_target,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WheelEvalMatch {
    pub rule_id: String,
    pub target_device: String,
    pub previous_percent: f32,
    pub new_percent: f32,
    pub wheel_delta: i16,
    pub consume_wheel: bool,
}

pub fn default_wheel_rules() -> Vec<WheelRule> {
    vec![
        WheelRule {
            rule_id: "ctrl_alt_fine".to_string(),
            enabled: true,
            priority: 200,
            conditions: vec![WheelCondition::Ctrl, WheelCondition::Alt],
            target_device: "DefaultRenderDevice".to_string(),
            step_percent: 1.0,
            min_percent: 0.0,
            max_percent: 100.0,
            consume_wheel: false,
            invert_direction: false,
        },
        WheelRule {
            rule_id: "alt_wheel_master".to_string(),
            enabled: true,
            priority: 100,
            conditions: vec![WheelCondition::Alt],
            target_device: "DefaultRenderDevice".to_string(),
            step_percent: 5.0,
            min_percent: 0.0,
            max_percent: 100.0,
            consume_wheel: false,
            invert_direction: false,
        },
        WheelRule {
            rule_id: "over_taskbar_wheel".to_string(),
            enabled: true,
            priority: 80,
            conditions: vec![WheelCondition::OverTaskbar],
            target_device: "DefaultRenderDevice".to_string(),
            step_percent: 2.0,
            min_percent: 10.0,
            max_percent: 80.0,
            consume_wheel: false,
            invert_direction: false,
        },
        WheelRule {
            rule_id: "left_edge_headphones".to_string(),
            enabled: true,
            priority: 60,
            conditions: vec![WheelCondition::ScreenEdge(ScreenEdgeKind::Left)],
            target_device: "Headphones (USB Audio)".to_string(),
            step_percent: 4.0,
            min_percent: 0.0,
            max_percent: 100.0,
            consume_wheel: false,
            invert_direction: false,
        },
    ]
}

pub fn validate_rule(rule: &WheelRule) -> WinctlResult<()> {
    if rule.rule_id.trim().is_empty() {
        return Err(WinctlError::InvalidInput("rule_id must not be empty".to_string()));
    }
    validate_r4_compliance(&rule.rule_id, std::slice::from_ref(&rule.target_device))?;
    if !rule.step_percent.is_finite() || rule.step_percent <= 0.0 || rule.step_percent > 100.0 {
        return Err(WinctlError::InvalidInput(format!(
            "rule '{}' step_percent {} must be in (0.0, 100.0]",
            rule.rule_id, rule.step_percent
        )));
    }
    if !rule.min_percent.is_finite()
        || !rule.max_percent.is_finite()
        || rule.min_percent < 0.0
        || rule.max_percent > 100.0
        || rule.min_percent > rule.max_percent
    {
        return Err(WinctlError::InvalidInput(format!(
            "rule '{}' min/max bounds [{}, {}] invalid (must satisfy 0 <= min <= max <= 100)",
            rule.rule_id, rule.min_percent, rule.max_percent
        )));
    }
    Ok(())
}

pub fn condition_matches(cond: &WheelCondition, ev: &PointerWheelEvent) -> bool {
    match cond {
        WheelCondition::Any => true,
        WheelCondition::Alt => ev.alt,
        WheelCondition::Ctrl => ev.ctrl,
        WheelCondition::Shift => ev.shift,
        WheelCondition::Win => ev.win,
        WheelCondition::LeftButton => ev.left_button,
        WheelCondition::RightButton => ev.right_button,
        WheelCondition::MiddleButton => ev.middle_button,
        WheelCondition::OverTaskbar => ev.over_taskbar,
        WheelCondition::OverDesktop => ev.over_desktop,
        WheelCondition::OverWindowTitle => ev.over_window_title,
        WheelCondition::ScreenEdge(edge) => ev.screen_edge == Some(*edge),
        WheelCondition::WindowClassContains(needle) => {
            !needle.is_empty()
                && ev
                    .window_class
                    .to_ascii_lowercase()
                    .contains(&needle.to_ascii_lowercase())
        }
    }
}

pub fn sort_rules_by_priority(rules: &[WheelRule]) -> Vec<WheelRule> {
    let mut sorted = rules.to_vec();
    sorted.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.conditions.len().cmp(&a.conditions.len()))
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });
    sorted
}

pub fn is_rule_valid_for_eval(rule: &WheelRule) -> bool {
    rule.step_percent.is_finite()
        && rule.step_percent > 0.0
        && rule.min_percent.is_finite()
        && rule.max_percent.is_finite()
        && rule.min_percent <= rule.max_percent
}

pub fn find_matching_rule(rules: &[WheelRule], event: &PointerWheelEvent) -> Option<WheelRule> {
    if event.wheel_delta == 0 {
        return None;
    }
    let ordered = sort_rules_by_priority(rules);
    for rule in ordered {
        if !rule.enabled || rule.conditions.is_empty() || !is_rule_valid_for_eval(&rule) {
            continue;
        }
        if rule.conditions.iter().all(|c| condition_matches(c, event)) {
            return Some(rule);
        }
    }
    None
}

pub fn apply_wheel_rule(
    rule: &WheelRule,
    event: &PointerWheelEvent,
    current_volume_percent: f32,
) -> Option<WheelEvalMatch> {
    if event.wheel_delta == 0 || !current_volume_percent.is_finite() || !is_rule_valid_for_eval(rule) {
        return None;
    }
    let notches = f32::from(event.wheel_delta) / 120.0;
    let sign = if rule.invert_direction { -1.0 } else { 1.0 };
    let raw_next = current_volume_percent + sign * notches * rule.step_percent;
    if !raw_next.is_finite() {
        return None;
    }
    let new_percent = raw_next.clamp(rule.min_percent, rule.max_percent);
    let rounded = (new_percent * 100.0).round() / 100.0;
    Some(WheelEvalMatch {
        rule_id: rule.rule_id.clone(),
        target_device: rule.target_device.clone(),
        previous_percent: current_volume_percent,
        new_percent: rounded,
        wheel_delta: event.wheel_delta,
        consume_wheel: rule.consume_wheel,
    })
}

pub fn evaluate_wheel_event(
    rules: &[WheelRule],
    event: &PointerWheelEvent,
    current_volume_percent: f32,
) -> Option<WheelEvalMatch> {
    if !current_volume_percent.is_finite() {
        return None;
    }
    let rule = find_matching_rule(rules, event)?;
    apply_wheel_rule(&rule, event, current_volume_percent)
}

pub fn evaluate_event_stream(
    rules: &[WheelRule],
    events: &[PointerWheelEvent],
    initial_volume_percent: f32,
) -> Vec<WheelEvalMatch> {
    if !initial_volume_percent.is_finite() {
        return Vec::new();
    }
    let mut current = initial_volume_percent.clamp(0.0, 100.0);
    let mut out = Vec::new();
    for ev in events {
        if let Some(m) = evaluate_wheel_event(rules, ev, current) {
            current = m.new_percent;
            out.push(m);
        }
    }
    out
}

pub struct WheelRulesTableProvider {
    rules: Vec<WheelRule>,
}

impl Default for WheelRulesTableProvider {
    fn default() -> Self {
        Self {
            rules: default_wheel_rules(),
        }
    }
}

impl WheelRulesTableProvider {
    pub fn with_rules(rules: Vec<WheelRule>) -> Self {
        Self { rules }
    }
}

impl TableProvider for WheelRulesTableProvider {
    fn tool_id(&self) -> &'static str {
        "audio_wheel_rules"
    }

    fn description(&self) -> &'static str {
        "Inspect mouse wheel and modifier volume rules (in-process WM_INPUT engine)"
    }

    fn schema(&self) -> TableSchema {
        TableSchema::new(
            "audio_wheel_rules",
            "Mouse Wheel Volume Rules",
            vec![
                ColumnDef::new("rule_id", "Rule ID", ColumnType::Text).with_width_hint(160),
                ColumnDef::new("enabled", "Enabled", ColumnType::Bool).with_width_hint(70),
                ColumnDef::new("priority", "Priority", ColumnType::Int).with_width_hint(80),
                ColumnDef::new("conditions", "Conditions", ColumnType::Text).with_width_hint(220),
                ColumnDef::new("target_device", "Target Device", ColumnType::Text).with_width_hint(200),
                ColumnDef::new("step_percent", "Step %", ColumnType::Float).with_width_hint(80),
                ColumnDef::new("min_percent", "Min %", ColumnType::Float).with_width_hint(80),
                ColumnDef::new("max_percent", "Max %", ColumnType::Float).with_width_hint(80),
                ColumnDef::new("invert_direction", "Invert", ColumnType::Bool).with_width_hint(70),
            ],
        )
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn query(&self, req: &TableQuery) -> Result<TableData, TableError> {
        let sorted = sort_rules_by_priority(&self.rules);
        let rows: Vec<Row> = sorted
            .into_iter()
            .enumerate()
            .map(|(idx, r)| {
                let cond_str = r
                    .conditions
                    .iter()
                    .map(|c| format!("{c:?}"))
                    .collect::<Vec<_>>()
                    .join(" + ");
                Row::new(
                    idx as u64 + 1,
                    vec![
                        CellValue::Text(r.rule_id.clone()),
                        CellValue::Bool(r.enabled),
                        CellValue::Int(i64::from(r.priority)),
                        CellValue::Text(cond_str),
                        CellValue::Text(r.target_device.clone()),
                        CellValue::Float(f64::from(r.step_percent)),
                        CellValue::Float(f64::from(r.min_percent)),
                        CellValue::Float(f64::from(r.max_percent)),
                        CellValue::Bool(r.invert_direction),
                    ],
                )
                .with_detail_json(serde_json::to_value(&r).unwrap_or(Value::Null))
            })
            .collect();
        apply_query(&self.schema(), &rows, req)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct WheelRequest {
    #[serde(default = "default_mode")]
    mode: String,
    #[serde(default)]
    rules: Option<Vec<WheelRule>>,
    #[serde(default)]
    events: Vec<PointerWheelEvent>,
    #[serde(default)]
    initial_volume_percent: Option<f32>,
    #[serde(default)]
    apply_to_backend: bool,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    max_events: Option<usize>,
}

fn default_mode() -> String {
    "evaluate_events".to_string()
}

pub struct WheelAction {
    backend: Arc<dyn AudioBackend>,
    rollback_store: Arc<RollbackStore>,
}

impl WheelAction {
    pub fn new(backend: Arc<dyn AudioBackend>) -> Self {
        Self::with_rollback_store(backend, Arc::new(RollbackStore::in_memory()))
    }

    pub fn with_rollback_store(backend: Arc<dyn AudioBackend>, rollback_store: Arc<RollbackStore>) -> Self {
        Self {
            backend,
            rollback_store,
        }
    }

    pub fn rollback_store(&self) -> &Arc<RollbackStore> {
        &self.rollback_store
    }

    fn capture_endpoints_before(&self, mode: &str, restorable: bool) -> RollbackSnapshot {
        let endpoints: Vec<Value> = self
            .backend
            .list_audio_items()
            .unwrap_or_default()
            .into_iter()
            .map(|item| {
                json!({
                    "item_id": item.item_id,
                    "name": item.name,
                    "volume_percent": item.volume_percent,
                    "muted": item.muted,
                })
            })
            .collect();
        RollbackSnapshot::new(
            self.command_id(),
            format!("audio_wheel:{mode}"),
            json!({
                "mode": mode,
                "endpoints_before": endpoints,
            }),
            "Restore affected audio endpoint volumes to captured before_state.endpoints_before via audio_view_control",
            restorable,
        )
    }
}

impl ActionCommand for WheelAction {
    fn command_id(&self) -> &'static str {
        "audio_wheel"
    }

    fn description(&self) -> &'static str {
        "Evaluate or apply mouse wheel and modifier volume rules via in-process WM_INPUT (no DLL injection)"
    }

    fn risk_level(&self) -> ActionRiskLevel {
        ActionRiskLevel::Mutating
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["evaluate_events", "apply_rule", "start_listener", "validate_rules"],
                    "default": "evaluate_events"
                },
                "rules": { "type": "array" },
                "events": { "type": "array" },
                "initial_volume_percent": { "type": "number", "minimum": 0.0, "maximum": 100.0 },
                "apply_to_backend": { "type": "boolean", "default": false },
                "duration_ms": { "type": "integer", "minimum": 1, "maximum": 60000 },
                "max_events": { "type": "integer", "minimum": 1, "maximum": 1000 }
            }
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
        let endpoints = snapshot
            .before_state
            .get("endpoints_before")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                McpToolError::InvalidParams("snapshot missing 'before_state.endpoints_before' array".to_string())
            })?;

        let current_items = self.backend.list_audio_items().map_err(McpToolError::from)?;

        if dry_run {
            let plan: Vec<Value> = endpoints
                .iter()
                .filter_map(|ep| {
                    let id = ep.get("item_id").and_then(Value::as_str)?;
                    let prev_pct = ep.get("volume_percent").and_then(Value::as_f64)?;
                    let prev_muted = ep.get("muted").and_then(Value::as_bool)?;
                    let cur = current_items.iter().find(|i| i.item_id == id);
                    Some(json!({
                        "item_id": id,
                        "current_volume_percent": cur.map(|c| c.volume_percent),
                        "restore_volume_percent": prev_pct,
                        "current_muted": cur.map(|c| c.muted),
                        "restore_muted": prev_muted,
                    }))
                })
                .collect();
            return Ok(json!({
                "dry_run": true,
                "applied": false,
                "rolled_back": false,
                "action": self.command_id(),
                "snapshot_id": snapshot.snapshot_id,
                "target": snapshot.target,
                "plan": plan,
            }));
        }

        let mut restored = Vec::new();
        for ep in endpoints {
            let id = ep
                .get("item_id")
                .and_then(Value::as_str)
                .ok_or_else(|| McpToolError::InvalidParams("endpoints_before entry missing 'item_id'".to_string()))?;
            if !current_items.iter().any(|i| i.item_id == id) {
                continue;
            }
            #[allow(clippy::cast_possible_truncation)]
            let prev_pct = ep.get("volume_percent").and_then(Value::as_f64).ok_or_else(|| {
                McpToolError::InvalidParams("endpoints_before entry missing 'volume_percent'".to_string())
            })? as f32;
            let prev_muted = ep
                .get("muted")
                .and_then(Value::as_bool)
                .ok_or_else(|| McpToolError::InvalidParams("endpoints_before entry missing 'muted'".to_string()))?;
            let vol_snap = self
                .backend
                .set_volume_scalar(id, prev_pct / 100.0)
                .map_err(McpToolError::from)?;
            let mute_snap = self
                .backend
                .set_mute(
                    id,
                    if prev_muted {
                        MuteAction::Mute
                    } else {
                        MuteAction::Unmute
                    },
                )
                .map_err(McpToolError::from)?;
            restored.push(json!({
                "item_id": id,
                "volume_percent": vol_snap.volume_percent,
                "muted": mute_snap.muted,
            }));
        }

        Ok(json!({
            "dry_run": false,
            "applied": !restored.is_empty(),
            "rolled_back": true,
            "action": self.command_id(),
            "snapshot_id": snapshot.snapshot_id,
            "target": snapshot.target,
            "restored": restored,
        }))
    }

    fn execute(&self, args: &Value, dry_run: bool) -> Result<Value, McpToolError> {
        let req: WheelRequest = serde_json::from_value(args.clone())
            .map_err(|e| McpToolError::InvalidParams(format!("invalid audio_wheel request: {e}")))?;
        let rules = req.rules.unwrap_or_else(default_wheel_rules);
        for r in &rules {
            validate_rule(r).map_err(McpToolError::from)?;
        }

        let mode = req.mode.trim().to_ascii_lowercase();
        match mode.as_str() {
            "validate_rules" => {
                let mut out = json!({
                    "dry_run": dry_run,
                    "applied": false,
                    "valid": true,
                    "rule_count": rules.len(),
                });
                if dry_run {
                    let preview_snapshot = RollbackSnapshot::non_restorable(
                        self.command_id(),
                        "audio_wheel:validate_rules",
                        json!({ "mode": "validate_rules", "rule_count": rules.len() }),
                        "Rule validation only; no audio state modified",
                    );
                    out["rollback_snapshot"] = serde_json::to_value(preview_snapshot).unwrap_or(Value::Null);
                }
                Ok(out)
            }
            "evaluate_events" | "apply_rule" => {
                let init_vol = req.initial_volume_percent.unwrap_or(50.0);
                let matches = evaluate_event_stream(&rules, &req.events, init_vol);
                let should_apply = mode == "apply_rule" || req.apply_to_backend;
                if dry_run {
                    let preview_snapshot = self.capture_endpoints_before(&mode, should_apply && !matches.is_empty());
                    return Ok(dry_run_preview_with_snapshot(
                        self.command_id(),
                        "Preview wheel volume rule evaluation without mutating CoreAudio endpoints",
                        json!({
                            "mode": mode,
                            "initial_volume_percent": init_vol,
                            "matches": matches,
                        }),
                        preview_snapshot,
                    ));
                }
                if !should_apply {
                    return Ok(json!({
                        "dry_run": false,
                        "applied": false,
                        "matches": matches,
                    }));
                }

                let snapshot = self.capture_endpoints_before(&mode, true);
                let mut applied_results = Vec::new();
                let mut rollback_steps: Vec<(String, f32)> = Vec::new();
                for m in &matches {
                    let target = if m.target_device.is_empty() {
                        "DefaultRenderDevice"
                    } else {
                        m.target_device.as_str()
                    };
                    let pre_target = self
                        .backend
                        .list_audio_items()
                        .ok()
                        .and_then(|items| resolve_audio_target(&items, target).ok().cloned());
                    match self.backend.set_volume_scalar(target, m.new_percent / 100.0) {
                        Ok(snap) => {
                            if let Some(prev) = pre_target {
                                rollback_steps.push((prev.item_id, prev.volume_percent));
                            }
                            applied_results.push(json!({
                                "rule_id": m.rule_id,
                                "target_device": target,
                                "new_percent": snap.volume_percent,
                                "muted": snap.muted,
                            }));
                        }
                        Err(err) => {
                            let mut revert_errors = Vec::new();
                            for (prev_id, prev_pct) in rollback_steps.into_iter().rev() {
                                if let Err(rb_err) = self.backend.set_volume_scalar(&prev_id, prev_pct / 100.0) {
                                    revert_errors.push(format!("{prev_id}: {rb_err}"));
                                }
                            }
                            if revert_errors.is_empty() {
                                return Err(McpToolError::from(err));
                            }
                            return Err(McpToolError::ExecutionFailed(format!(
                                "{err}; mid-flight audio_wheel rollback errors: {}",
                                revert_errors.join("; ")
                            )));
                        }
                    }
                }
                record_and_attach_rollback_snapshot(
                    &self.rollback_store,
                    json!({
                        "dry_run": false,
                        "applied": !applied_results.is_empty(),
                        "matches": matches,
                        "applied_results": applied_results,
                    }),
                    snapshot,
                )
            }
            "start_listener" => {
                let opts = ListenerOptions {
                    duration_ms: req.duration_ms.unwrap_or(1000).clamp(1, 60_000),
                    max_events: req.max_events.unwrap_or(16).clamp(1, 1000),
                };
                if dry_run {
                    let preview_snapshot = self.capture_endpoints_before(&mode, true);
                    return Ok(dry_run_preview_with_snapshot(
                        self.command_id(),
                        "Preview in-process WM_INPUT wheel listener startup",
                        json!({
                            "listener_api": "WM_INPUT (RegisterRawInputDevices RIDEV_INPUTSINK)",
                            "duration_ms": opts.duration_ms,
                            "max_events": opts.max_events,
                            "rule_count": rules.len(),
                        }),
                        preview_snapshot,
                    ));
                }
                let snapshot = self.capture_endpoints_before(&mode, true);
                let results = self
                    .backend
                    .run_wheel_listener(&rules, &opts)
                    .map_err(McpToolError::from)?;
                record_and_attach_rollback_snapshot(
                    &self.rollback_store,
                    json!({
                        "dry_run": false,
                        "applied": !results.is_empty(),
                        "events_handled": results.len(),
                        "results": results,
                    }),
                    snapshot,
                )
            }
            other => Err(McpToolError::InvalidParams(format!(
                "unsupported audio_wheel mode '{other}'"
            ))),
        }
    }
}
