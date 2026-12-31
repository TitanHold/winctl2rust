#![forbid(unsafe_code)]

use std::fs;
use std::sync::Arc;

use guap_mcp::{JsonRpcError, McpServerRegistry, PolicyMode, RollbackSnapshot, RollbackStore};
use guap_table::TableProvider;
use serde_json::{Value, json};
use tempfile::tempdir;
use winctl2rust_audio::app_config::{
    FMTID_AUDIO_POLICY_BAG, PropertyKeyId, SerializedPropertyEntry, SerializedPropertyStorage, SerializedPropertyValue,
    VT_BOOL, VT_R4, decode_raw_record, encode_propvar_r4, encode_serialized_prop_storage,
};
use winctl2rust_audio::backend::RawAppPropertyStoreRecord;
use winctl2rust_audio::{AudioBackend, MockAudioBackend};
use winctl2rust_cmd::{CmdBackend, MockCmdBackend};
use winctl2rust_core::ToolBundle;
use winctl2rust_desktop::clip_hist::{ClipboardArchive, ClipboardJsonArchive, ClipboardJsonEntry};
use winctl2rust_desktop::clipboard::sha256_hex;
use winctl2rust_desktop::{DesktopBackend, MockDesktopBackend};
use winctl2rust_display::backend::{
    MonitorConfigEntry, MonitorConfigProfile, MonitorOrientation, apply_staged_display_sequence,
    topology_to_config_entries,
};
use winctl2rust_display::{DisplayBackend, MockDisplayBackend};
use winctl2rust_mcp::build_registry_from_bundle;

struct TestHarness {
    cmd: Arc<MockCmdBackend>,
    audio: Arc<MockAudioBackend>,
    display: Arc<MockDisplayBackend>,
    desktop: Arc<MockDesktopBackend>,
    _temp_dir: tempfile::TempDir,
    root: std::path::PathBuf,
    db_path: std::path::PathBuf,
    bmp_path: std::path::PathBuf,
    bundle: ToolBundle,
}

fn setup_harness_with_store(rollback_store: Arc<RollbackStore>) -> TestHarness {
    let temp_dir = tempdir().unwrap();
    let root = temp_dir.path().to_path_buf();
    let db_path = root.join("clip_hist.db");
    let bmp_path = root.join("webcam.bmp");

    let cmd = Arc::new(MockCmdBackend::with_sample_data());
    let audio = Arc::new(MockAudioBackend::with_sample_data());
    let display = Arc::new(MockDisplayBackend::with_sample_data());
    let desktop = Arc::new(MockDesktopBackend::with_sample_data().with_clip_hist_db_path(db_path.clone()));

    let mut bundle = ToolBundle::with_rollback_store(Arc::clone(&rollback_store));
    bundle.merge(winctl2rust_cmd::bundle_with_rollback_store(
        Arc::clone(&cmd) as Arc<dyn CmdBackend>,
        Arc::clone(&rollback_store),
    ));
    bundle.merge(winctl2rust_audio::bundle_with_rollback_store(
        Arc::clone(&audio) as Arc<dyn AudioBackend>,
        Arc::clone(&rollback_store),
    ));
    bundle.merge(winctl2rust_display::bundle_with_rollback_store(
        Arc::clone(&display) as Arc<dyn DisplayBackend>,
        Arc::clone(&rollback_store),
    ));
    bundle.merge(winctl2rust_desktop::bundle_with_rollback_store(
        Arc::clone(&desktop) as Arc<dyn DesktopBackend>,
        rollback_store,
    ));

    TestHarness {
        cmd,
        audio,
        display,
        desktop,
        _temp_dir: temp_dir,
        root,
        db_path,
        bmp_path,
        bundle,
    }
}

fn setup_harness() -> TestHarness {
    setup_harness_with_store(Arc::new(RollbackStore::in_memory()))
}

fn call_tool_jsonrpc(reg: &McpServerRegistry, name: &str, args: Value) -> Value {
    let resp = reg
        .handle_jsonrpc_request(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": args
            }
        }))
        .expect("tools/call yields response");
    assert!(resp.get("error").is_none(), "unexpected error for '{name}': {resp:?}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

fn call_rollback_jsonrpc(reg: &McpServerRegistry, snapshot: &Value, dry_run: bool, confirm_destructive: bool) -> Value {
    reg.handle_jsonrpc_request(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "guap/rollback",
        "params": {
            "snapshot": snapshot,
            "dry_run": dry_run,
            "confirm_destructive": confirm_destructive
        }
    }))
    .expect("guap/rollback yields response")
}

#[test]
fn phase_1c_schema_parity_accepts_flat_run_atnow_run_at_and_mixed_audio_args() {
    let h = setup_harness();
    let reg = build_registry_from_bundle(PolicyMode::DryRunOnly, &h.bundle);

    // 1. Flat LaunchProfile keys on cmd_run_validate and cmd_run
    let flat_args = json!({
        "name": "flat-test",
        "exe_path": "C:\\Windows\\System32\\cmd.exe",
        "args": ["/c", "echo", "ok"],
        "working_dir": "C:\\Windows",
        "run_as_mode": "CurrentUser",
        "priority_class": "AboveNormal",
        "affinity_mask": 3,
        "window_state": "Hidden",
        "env_overrides": { "GUAP_TEST": "1" },
        "inherit_env": true,
        "compatibility_layer": ["HIGHDPIAWARE"],
        "new_console": false,
        "no_window": true,
        "detached": false,
        "wait_for_exit": false
    });
    let val_res = reg.dispatch("cmd_run_validate", &flat_args).unwrap();
    assert_eq!(val_res["valid"], json!(true));

    let mut run_args = flat_args.clone();
    run_args["dry_run"] = json!(true);
    let run_res = reg.dispatch("cmd_run", &run_args).unwrap();
    assert_eq!(run_res["dry_run"], json!(true));

    // Invalid affinity_mask: 0 violates schema minimum: 1 -> -32602
    let mut bad_run = flat_args;
    bad_run["affinity_mask"] = json!(0);
    let err = reg.dispatch("cmd_run_validate", &bad_run).unwrap_err();
    assert_eq!(err.code, JsonRpcError::INVALID_PARAMS);

    // 2. cmd_atnow accepts structured run_at without requiring when
    let atnow_res = reg
        .dispatch(
            "cmd_atnow",
            &json!({
                "task_name": "StructuredRunAt",
                "command": "notepad.exe",
                "run_at": { "kind": "offset_seconds", "value": 120 },
                "dry_run": true
            }),
        )
        .unwrap();
    assert_eq!(atnow_res["dry_run"], json!(true));

    // Missing required 'command' -> -32602
    let bad_atnow = reg
        .dispatch(
            "cmd_atnow",
            &json!({ "task_name": "MissingCmd", "when": "+5m", "dry_run": true }),
        )
        .unwrap_err();
    assert_eq!(bad_atnow.code, JsonRpcError::INVALID_PARAMS);

    // 3. audio_ctl allows string | number | boolean items in args
    let ctl_num = reg
        .dispatch(
            "audio_ctl",
            &json!({
                "verb": "SetVolume",
                "target": "Speakers",
                "args": [35],
                "dry_run": true
            }),
        )
        .unwrap();
    assert_eq!(ctl_num["dry_run"], json!(true));

    let ctl_schema = h.bundle.find_action("audio_ctl").unwrap().input_schema();
    guap_mcp::schema::validate_against_schema(
        &ctl_schema,
        &json!({ "verb": "SetVolume", "target": "Speakers", "args": [35, true, "str"] }),
    )
    .unwrap();

    let bad_ctl = reg
        .dispatch(
            "audio_ctl",
            &json!({
                "verb": "SetVolume",
                "target": "Speakers",
                "args": [{ "nested": 1 }],
                "dry_run": true
            }),
        )
        .unwrap_err();
    assert_eq!(bad_ctl.code, JsonRpcError::INVALID_PARAMS);
}

#[test]
fn phase_2a_dry_run_preview_emits_rollback_snapshot_without_persisting() {
    let h = setup_harness();
    let reg = build_registry_from_bundle(PolicyMode::DryRunOnly, &h.bundle);

    let cases: Vec<(&str, Value, bool)> = vec![
        (
            "cmd_script",
            json!({ "script": "inifile setval \"C:\\\\a.ini\" \"S\" \"K\" \"V\"", "dry_run": true }),
            true,
        ),
        ("cmd_run", json!({ "exe_path": "notepad.exe", "dry_run": true }), false),
        (
            "cmd_from_proc",
            json!({ "parent_pid": 1024, "child_exe": "notepad.exe", "dry_run": true }),
            false,
        ),
        (
            "cmd_atnow",
            json!({ "task_name": "NewJob", "command": "notepad.exe", "when": "+5m", "dry_run": true }),
            true,
        ),
        (
            "audio_view_control",
            json!({ "action": "set_volume", "target": "Speakers", "volume_percent": 50.0, "dry_run": true }),
            true,
        ),
        (
            "audio_ctl",
            json!({ "command_line": "/Mute vlc.exe", "dry_run": true }),
            true,
        ),
        (
            "audio_app_config_update",
            json!({ "subkey": "186430e1_0", "volume_percent": 40.0, "dry_run": true }),
            true,
        ),
        (
            "audio_wheel",
            json!({ "mode": "apply_rule", "events": [{ "wheel_delta": 120, "alt": true }], "dry_run": true }),
            true,
        ),
        (
            "display_monitors_apply",
            json!({ "operation": "set_primary", "target": "\\\\.\\DISPLAY2", "dry_run": true }),
            true,
        ),
        (
            "display_ddc_set",
            json!({ "monitor": "GUAP-U27Q", "vcp_code": "0x10", "value": 75, "dry_run": true }),
            true,
        ),
        (
            "desktop_props_control",
            json!({ "operation": "show", "hwnd": "0x00010420", "dry_run": true }),
            true,
        ),
        (
            "desktop_windows_control",
            json!({ "operation": "minimize", "hwnd": "0x00010420", "dry_run": true }),
            true,
        ),
        (
            "desktop_tree_control",
            json!({ "operation": "set_text", "hwnd": "0x00010422", "text": "Hi", "dry_run": true }),
            true,
        ),
        (
            "desktop_clipboard_control",
            json!({ "operation": "set_text", "text": "GUAP", "dry_run": true }),
            true,
        ),
        (
            "desktop_clip_hist_control",
            json!({ "operation": "capture_current", "db_path": h.db_path.display().to_string(), "dry_run": true }),
            true,
        ),
        (
            "desktop_clip_hist_control",
            json!({ "operation": "clear", "db_path": h.db_path.display().to_string(), "dry_run": true }),
            false,
        ),
        (
            "desktop_webcam_capture",
            json!({ "device_index": 0, "output_path": h.bmp_path.display().to_string(), "format": "bmp", "dry_run": true }),
            true,
        ),
    ];

    for (name, args, expected_restorable) in cases {
        let res = reg.dispatch(name, &args).unwrap();
        assert_eq!(res["dry_run"], json!(true));
        assert_eq!(res["applied"], json!(false));
        let snap = &res["rollback_snapshot"];
        assert!(snap.is_object(), "missing rollback_snapshot preview on '{name}'");
        assert_eq!(snap["action"], json!(name));
        assert_eq!(
            snap["restorable"],
            json!(expected_restorable),
            "unexpected dry_run restorable flag for '{name}' with args {args}"
        );
    }

    assert!(h.bundle.rollback_store.is_empty().unwrap());
}

#[test]
fn phase_2a_snapshot_accuracy_script_clip_hist_and_monitors() {
    let h = setup_harness();
    h.cmd
        .apply_ini_to_disk
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);

    // 1. cmd_script >64 KiB INI & >64 KiB .lnk -> restorable=false, prior_truncated=true
    let big_ini = h.root.join("big.ini");
    fs::write(&big_ini, format!("[Main]\nData={}\n", "A".repeat(70_000))).unwrap();
    let big_ini_res = call_tool_jsonrpc(
        &reg,
        "cmd_script",
        json!({
            "script": format!("inifile setval \"{}\" \"Main\" \"Key\" \"Val\"", big_ini.display()),
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert_eq!(big_ini_res["rollback_snapshot"]["restorable"], json!(false));
    assert_eq!(
        big_ini_res["rollback_snapshot"]["before_state"]["steps"][0]["prior_truncated"],
        json!(true)
    );

    let small_lnk = h.root.join("SmallLink.lnk");
    fs::write(&small_lnk, b"ORIG_LNK_BYTES").unwrap();
    let small_lnk_res = call_tool_jsonrpc(
        &reg,
        "cmd_script",
        json!({
            "script": format!("shortcut \"notepad.exe\" \"{}\" \"SmallLink\"", h.root.display()),
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert_eq!(small_lnk_res["rollback_snapshot"]["restorable"], json!(true));
    assert_eq!(
        small_lnk_res["rollback_snapshot"]["before_state"]["steps"][0]["prior_bytes_hex"],
        json!("4f5249475f4c4e4b5f4259544553")
    );

    let big_lnk = h.root.join("BigLink.lnk");
    fs::write(&big_lnk, vec![0xABu8; 70_000]).unwrap();
    let big_lnk_res = call_tool_jsonrpc(
        &reg,
        "cmd_script",
        json!({
            "script": format!("shortcut \"notepad.exe\" \"{}\" \"BigLink\"", h.root.display()),
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert_eq!(big_lnk_res["rollback_snapshot"]["restorable"], json!(false));
    assert_eq!(
        big_lnk_res["rollback_snapshot"]["before_state"]["steps"][0]["prior_truncated"],
        json!(true)
    );

    // 2. display_monitors_apply save_config >64 KiB -> restorable=false
    let big_cfg = h.root.join("big_monitors.ini");
    fs::write(&big_cfg, "X".repeat(70_000)).unwrap();
    let save_res = call_tool_jsonrpc(
        &reg,
        "display_monitors_apply",
        json!({
            "operation": "save_config",
            "path": big_cfg.display().to_string(),
            "format": "ini",
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert_eq!(save_res["rollback_snapshot"]["restorable"], json!(false));
    assert_eq!(
        save_res["rollback_snapshot"]["before_state"]["prior_file"]["prior_truncated"],
        json!(true)
    );

    // 3. desktop_clip_hist_control restore (>64 KiB prior clipboard) & delete (>64 KiB payload) -> restorable=false
    let archive = ClipboardArchive::open(&h.db_path).unwrap();
    let small_entry = archive.insert_entry(1, "CF_TEXT", b"hello\0", "app.exe").unwrap();
    let big_payload = vec![b'Z'; 70_000];
    let big_entry = archive.insert_entry(1, "CF_TEXT", &big_payload, "app.exe").unwrap();

    // Put >64 KiB on live clipboard before restore
    h.desktop.set_clipboard_payload(1, &big_payload).unwrap();
    let restore_res = call_tool_jsonrpc(
        &reg,
        "desktop_clip_hist_control",
        json!({
            "operation": "restore",
            "entry_id": small_entry.entry_id,
            "db_path": h.db_path.display().to_string(),
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert_eq!(restore_res["rollback_snapshot"]["restorable"], json!(false));
    assert_eq!(
        restore_res["rollback_snapshot"]["before_state"]["prior_clipboard_formats"][0]["payload_truncated"],
        json!(true)
    );

    let del_big_res = call_tool_jsonrpc(
        &reg,
        "desktop_clip_hist_control",
        json!({
            "operation": "delete",
            "entry_id": big_entry.entry_id,
            "db_path": h.db_path.display().to_string(),
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert_eq!(del_big_res["rollback_snapshot"]["restorable"], json!(false));
    assert_eq!(
        del_big_res["rollback_snapshot"]["before_state"]["deleted_entry"]["payload_truncated"],
        json!(true)
    );
}

#[test]
fn phase_2a_rollback_dir_persists_snapshots_for_reloaded_rollback() {
    let rb_dir = tempdir().unwrap();
    let h = setup_harness_with_store(Arc::new(RollbackStore::with_dir(rb_dir.path()).unwrap()));
    let reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);
    let orig_vcp = h.display.query_ddc_vcp(Some("GUAP-U27Q")).unwrap()[0]
        .vcp_readings
        .iter()
        .find(|r| r.vcp_code == 0x10)
        .unwrap()
        .current_value;

    let res = call_tool_jsonrpc(
        &reg,
        "display_ddc_set",
        json!({
            "monitor": "GUAP-U27Q",
            "vcp_code": "0x10",
            "value": 99,
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    let snap_id = res["rollback_snapshot"]["snapshot_id"].as_str().unwrap().to_string();

    // Reload store from disk and replay guap/rollback through a fresh registry instance
    let reloaded = RollbackStore::with_dir(rb_dir.path()).unwrap();
    let loaded_snap = reloaded.get(&snap_id).unwrap().expect("snapshot persisted on disk");
    let loaded_val = serde_json::to_value(&loaded_snap).unwrap();

    let rb_resp = call_rollback_jsonrpc(&reg, &loaded_val, false, true);
    assert_eq!(rb_resp["result"]["isError"], json!(false));
    assert_eq!(rb_resp["result"]["structuredContent"]["rolled_back"], json!(true));
    let after_vcp = h.display.query_ddc_vcp(Some("GUAP-U27Q")).unwrap()[0]
        .vcp_readings
        .iter()
        .find(|r| r.vcp_code == 0x10)
        .unwrap()
        .current_value;
    assert_eq!(after_vcp, orig_vcp);
}

#[test]
fn phase_2b_all_14_restorable_actions_roundtrip_via_guap_rollback() {
    let h = setup_harness();
    h.cmd
        .apply_ini_to_disk
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);

    // Initialize advertises guapRollback=true & tools/list == 40
    let init = reg
        .handle_jsonrpc_request(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "test", "version": "1.0" } }
        }))
        .unwrap();
    assert_eq!(
        init["result"]["capabilities"]["experimental"]["guapRollback"],
        json!(true)
    );
    let tools_resp = reg
        .handle_jsonrpc_request(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
        .unwrap();
    assert_eq!(tools_resp["result"]["tools"].as_array().unwrap().len(), 40);

    // Verify 14 restorable + 2 non-restorable + 2 ReadOnly = 18 actions
    let restorable_count = h.bundle.actions.iter().filter(|a| a.supports_rollback()).count();
    let non_restorable_count = h.bundle.actions.iter().filter(|a| !a.supports_rollback()).count();
    assert_eq!(restorable_count, 14);
    assert_eq!(non_restorable_count, 4); // 2 ReadOnly + 2 Irreversible

    // Helper closure for dry_run -> live rollback roundtrip
    let assert_rb_roundtrip = |snap: &Value| {
        assert_eq!(snap["restorable"], json!(true), "expected restorable=true for {snap}");
        let dry = call_rollback_jsonrpc(&reg, snap, true, false);
        assert_eq!(dry["result"]["isError"], json!(false), "dry rollback failed: {dry:?}");
        assert_eq!(dry["result"]["structuredContent"]["dry_run"], json!(true));
        assert_eq!(dry["result"]["structuredContent"]["rolled_back"], json!(false));

        let live = call_rollback_jsonrpc(&reg, snap, false, true);
        assert_eq!(
            live["result"]["isError"],
            json!(false),
            "live rollback failed: {live:?}"
        );
        assert_eq!(live["result"]["structuredContent"]["rolled_back"], json!(true));
    };

    // 1. cmd_atnow
    let atnow_res = call_tool_jsonrpc(
        &reg,
        "cmd_atnow",
        json!({ "task_name": "TempJob", "command": "notepad.exe", "when": "+5m", "dry_run": false, "confirm_destructive": true }),
    );
    assert!(
        h.cmd
            .list_scheduled_tasks("\\")
            .unwrap()
            .iter()
            .any(|t| t.task_name == "TempJob")
    );
    assert_rb_roundtrip(&atnow_res["rollback_snapshot"]);
    assert!(
        !h.cmd
            .list_scheduled_tasks("\\")
            .unwrap()
            .iter()
            .any(|t| t.task_name == "TempJob")
    );

    // 2. cmd_script (existing INI + new INI + new .lnk)
    let existing_ini = h.root.join("existing.ini");
    let created_ini = h.root.join("created.ini");
    fs::write(&existing_ini, "[Main]\nVol=10\n").unwrap();
    let script_res = call_tool_jsonrpc(
        &reg,
        "cmd_script",
        json!({
            "script": format!(
                "inifile setval \"{}\" \"Main\" \"Vol\" \"99\"\ninifile setval \"{}\" \"New\" \"K\" \"V\"\nshortcut \"notepad.exe\" \"{}\" \"TempLink\"",
                existing_ini.display(),
                created_ini.display(),
                h.root.display()
            ),
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert!(fs::read_to_string(&existing_ini).unwrap().contains("Vol=99"));
    assert!(created_ini.exists());
    assert!(h.root.join("TempLink.lnk").exists());
    assert_rb_roundtrip(&script_res["rollback_snapshot"]);
    assert_eq!(fs::read_to_string(&existing_ini).unwrap(), "[Main]\nVol=10\n");
    assert!(!created_ini.exists());
    assert!(!h.root.join("TempLink.lnk").exists());

    // 3. audio_app_config_update (delete existing subkey -> rollback restores it; create new -> rollback deletes it)
    let app_del_res = call_tool_jsonrpc(
        &reg,
        "audio_app_config_update",
        json!({ "subkey": "186430e1_0", "delete_subkey": true, "dry_run": false, "confirm_destructive": true }),
    );
    assert!(h.audio.read_app_audio_configs().unwrap().is_empty());
    assert_rb_roundtrip(&app_del_res["rollback_snapshot"]);
    assert_eq!(h.audio.read_app_audio_configs().unwrap().len(), 1);

    let app_new_res = call_tool_jsonrpc(
        &reg,
        "audio_app_config_update",
        json!({ "subkey": "deadbeef_0", "volume_percent": 25.0, "muted": true, "dry_run": false, "confirm_destructive": true }),
    );
    assert_eq!(h.audio.read_app_audio_configs().unwrap().len(), 2);
    assert_rb_roundtrip(&app_new_res["rollback_snapshot"]);
    assert_eq!(h.audio.read_app_audio_configs().unwrap().len(), 1);

    // 4. audio_ctl (/SetVolume & /SetDefault)
    let ctl_vol_res = call_tool_jsonrpc(
        &reg,
        "audio_ctl",
        json!({ "verb": "SetVolume", "target": "Speakers", "args": [20], "dry_run": false, "confirm_destructive": true }),
    );
    assert!((h.audio.list_audio_items().unwrap()[0].volume_percent - 20.0).abs() < 0.5);
    assert_rb_roundtrip(&ctl_vol_res["rollback_snapshot"]);
    assert!((h.audio.list_audio_items().unwrap()[0].volume_percent - 65.0).abs() < 0.5);

    let ctl_def_res = call_tool_jsonrpc(
        &reg,
        "audio_ctl",
        json!({ "command_line": "/SetDefault Headphones all", "dry_run": false, "confirm_destructive": true }),
    );
    assert!(!h.audio.list_audio_items().unwrap()[1].default_roles.is_empty());
    assert_rb_roundtrip(&ctl_def_res["rollback_snapshot"]);
    assert!(!h.audio.list_audio_items().unwrap()[0].default_roles.is_empty());

    // 5. audio_view_control (set_mute & set_default)
    let view_mute_res = call_tool_jsonrpc(
        &reg,
        "audio_view_control",
        json!({ "action": "set_mute", "target": "Speakers", "mute_mode": "mute", "dry_run": false, "confirm_destructive": true }),
    );
    assert!(h.audio.list_audio_items().unwrap()[0].muted);
    assert_rb_roundtrip(&view_mute_res["rollback_snapshot"]);
    assert!(!h.audio.list_audio_items().unwrap()[0].muted);

    // 6. audio_wheel
    let wheel_res = call_tool_jsonrpc(
        &reg,
        "audio_wheel",
        json!({
            "mode": "apply_rule",
            "initial_volume_percent": 65.0,
            "events": [{ "wheel_delta": -120, "alt": true }],
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert!((h.audio.list_audio_items().unwrap()[0].volume_percent - 60.0).abs() < 0.5);
    assert_rb_roundtrip(&wheel_res["rollback_snapshot"]);
    assert!((h.audio.list_audio_items().unwrap()[0].volume_percent - 65.0).abs() < 0.5);

    // 7. desktop_clipboard_control (multi-format restore!)
    h.desktop
        .set_clipboard_formats(&[(13, b"A\0B\0\0\0".to_vec()), (1, b"ascii".to_vec())])
        .unwrap();
    let clip_res = call_tool_jsonrpc(
        &reg,
        "desktop_clipboard_control",
        json!({ "operation": "set_text", "text": "OVERWRITTEN", "dry_run": false, "confirm_destructive": true }),
    );
    assert_eq!(h.desktop.inspect_clipboard().unwrap().len(), 1);
    assert_rb_roundtrip(&clip_res["rollback_snapshot"]);
    let restored_clip = h.desktop.inspect_clipboard().unwrap();
    assert_eq!(restored_clip.len(), 2);
    assert_eq!(restored_clip[1].raw_bytes, b"ascii");

    // 8. desktop_clip_hist_control (capture_current, import_json, delete, restore, export_json)
    let cap_res = call_tool_jsonrpc(
        &reg,
        "desktop_clip_hist_control",
        json!({ "operation": "capture_current", "db_path": h.db_path.display().to_string(), "dry_run": false, "confirm_destructive": true }),
    );
    assert_eq!(
        ClipboardArchive::open(&h.db_path)
            .unwrap()
            .list_entries()
            .unwrap()
            .len(),
        2
    );
    assert_rb_roundtrip(&cap_res["rollback_snapshot"]);
    assert_eq!(
        ClipboardArchive::open(&h.db_path)
            .unwrap()
            .list_entries()
            .unwrap()
            .len(),
        0
    );

    let import_file = h.root.join("import_clip.json");
    let payload = b"imported_entry\0".to_vec();
    let import_archive = ClipboardJsonArchive {
        schema_version: 1,
        entries: vec![ClipboardJsonEntry {
            entry_id: 1,
            timestamp: "2026-12-01T12:00:00Z".to_string(),
            format_id: 1,
            format: "CF_TEXT".to_string(),
            size_bytes: payload.len() as u64,
            text_preview: "imported_entry".to_string(),
            sha256: sha256_hex(&payload),
            payload_hex: winctl2rust_desktop::clip_hist::encode_hex_lower(&payload),
            source_app: "test.exe".to_string(),
        }],
    };
    fs::write(&import_file, serde_json::to_string(&import_archive).unwrap()).unwrap();
    let imp_res = call_tool_jsonrpc(
        &reg,
        "desktop_clip_hist_control",
        json!({
            "operation": "import_json",
            "path": import_file.display().to_string(),
            "db_path": h.db_path.display().to_string(),
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    let imported_id = imp_res["rollback_snapshot"]["before_state"]["inserted_entry_ids"][0]
        .as_u64()
        .unwrap();
    assert_eq!(
        ClipboardArchive::open(&h.db_path)
            .unwrap()
            .list_entries()
            .unwrap()
            .len(),
        1
    );

    // Restore from imported entry -> rollback restores multi-format clipboard
    let rest_hist_res = call_tool_jsonrpc(
        &reg,
        "desktop_clip_hist_control",
        json!({
            "operation": "restore",
            "entry_id": imported_id,
            "db_path": h.db_path.display().to_string(),
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert_eq!(h.desktop.inspect_clipboard().unwrap().len(), 1);
    assert_rb_roundtrip(&rest_hist_res["rollback_snapshot"]);
    assert_eq!(h.desktop.inspect_clipboard().unwrap().len(), 2);

    // Export JSON -> rollback deletes exported file
    let exp_file = h.root.join("exported_clip.json");
    let exp_res = call_tool_jsonrpc(
        &reg,
        "desktop_clip_hist_control",
        json!({
            "operation": "export_json",
            "path": exp_file.display().to_string(),
            "db_path": h.db_path.display().to_string(),
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert!(exp_file.exists());
    assert_rb_roundtrip(&exp_res["rollback_snapshot"]);
    assert!(!exp_file.exists());

    // Delete entry -> rollback re-inserts entry; then rollback import_json removes it
    let del_res = call_tool_jsonrpc(
        &reg,
        "desktop_clip_hist_control",
        json!({
            "operation": "delete",
            "entry_id": imported_id,
            "db_path": h.db_path.display().to_string(),
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert_eq!(
        ClipboardArchive::open(&h.db_path)
            .unwrap()
            .list_entries()
            .unwrap()
            .len(),
        0
    );
    assert_rb_roundtrip(&del_res["rollback_snapshot"]);
    assert_eq!(
        ClipboardArchive::open(&h.db_path)
            .unwrap()
            .list_entries()
            .unwrap()
            .len(),
        1
    );

    // Clean out via import_json rollback (note: re-inserted row got new ID, so test import_json rollback cleanly on a fresh import)
    let imp_res_2 = call_tool_jsonrpc(
        &reg,
        "desktop_clip_hist_control",
        json!({
            "operation": "import_json",
            "path": import_file.display().to_string(),
            "db_path": h.db_path.display().to_string(),
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert_eq!(
        ClipboardArchive::open(&h.db_path)
            .unwrap()
            .list_entries()
            .unwrap()
            .len(),
        2
    );
    assert_rb_roundtrip(&imp_res_2["rollback_snapshot"]);
    assert_eq!(
        ClipboardArchive::open(&h.db_path)
            .unwrap()
            .list_entries()
            .unwrap()
            .len(),
        1
    );

    // 9. desktop_props_control
    let orig_opacity = h.desktop.list_window_props().unwrap()[0].opacity;
    let props_res = call_tool_jsonrpc(
        &reg,
        "desktop_props_control",
        json!({ "operation": "set_opacity", "hwnd": "0x00010420", "opacity": 128, "dry_run": false, "confirm_destructive": true }),
    );
    assert_eq!(h.desktop.list_window_props().unwrap()[0].opacity, 128);
    assert_rb_roundtrip(&props_res["rollback_snapshot"]);
    assert_eq!(h.desktop.list_window_props().unwrap()[0].opacity, orig_opacity);

    // 10. desktop_tree_control
    let orig_text = h
        .desktop
        .list_window_tree()
        .unwrap()
        .into_iter()
        .find(|n| n.hwnd == 0x0001_0422)
        .unwrap()
        .text;
    let tree_res = call_tool_jsonrpc(
        &reg,
        "desktop_tree_control",
        json!({ "operation": "set_text", "hwnd": "0x00010422", "text": "Changed", "dry_run": false, "confirm_destructive": true }),
    );
    assert_eq!(
        h.desktop
            .list_window_tree()
            .unwrap()
            .into_iter()
            .find(|n| n.hwnd == 0x0001_0422)
            .unwrap()
            .text,
        "Changed"
    );
    assert_rb_roundtrip(&tree_res["rollback_snapshot"]);
    assert_eq!(
        h.desktop
            .list_window_tree()
            .unwrap()
            .into_iter()
            .find(|n| n.hwnd == 0x0001_0422)
            .unwrap()
            .text,
        orig_text
    );

    // 11. desktop_webcam_capture
    let cam_res = call_tool_jsonrpc(
        &reg,
        "desktop_webcam_capture",
        json!({ "device_index": 0, "output_path": h.bmp_path.display().to_string(), "format": "bmp", "dry_run": false, "confirm_destructive": true }),
    );
    assert!(h.bmp_path.exists());
    assert_rb_roundtrip(&cam_res["rollback_snapshot"]);
    assert!(!h.bmp_path.exists());

    // 12. desktop_windows_control
    let orig_minimized = h
        .desktop
        .list_top_windows()
        .unwrap()
        .into_iter()
        .find(|w| w.hwnd == 0x0001_0420)
        .unwrap()
        .minimized;
    let win_res = call_tool_jsonrpc(
        &reg,
        "desktop_windows_control",
        json!({ "operation": "minimize", "hwnd": "0x00010420", "dry_run": false, "confirm_destructive": true }),
    );
    assert!(
        h.desktop
            .list_top_windows()
            .unwrap()
            .into_iter()
            .find(|w| w.hwnd == 0x0001_0420)
            .unwrap()
            .minimized
    );
    assert_rb_roundtrip(&win_res["rollback_snapshot"]);
    assert_eq!(
        h.desktop
            .list_top_windows()
            .unwrap()
            .into_iter()
            .find(|w| w.hwnd == 0x0001_0420)
            .unwrap()
            .minimized,
        orig_minimized
    );

    // 13. display_ddc_set
    let orig_vcp = h.display.query_ddc_vcp(Some("GUAP-U27Q")).unwrap()[0]
        .vcp_readings
        .iter()
        .find(|r| r.vcp_code == 0x10)
        .unwrap()
        .current_value;
    let ddc_res = call_tool_jsonrpc(
        &reg,
        "display_ddc_set",
        json!({ "monitor": "GUAP-U27Q", "vcp_code": "0x10", "value": 42, "dry_run": false, "confirm_destructive": true }),
    );
    assert_eq!(
        h.display.query_ddc_vcp(Some("GUAP-U27Q")).unwrap()[0]
            .vcp_readings
            .iter()
            .find(|r| r.vcp_code == 0x10)
            .unwrap()
            .current_value,
        42
    );
    assert_rb_roundtrip(&ddc_res["rollback_snapshot"]);
    assert_eq!(
        h.display.query_ddc_vcp(Some("GUAP-U27Q")).unwrap()[0]
            .vcp_readings
            .iter()
            .find(|r| r.vcp_code == 0x10)
            .unwrap()
            .current_value,
        orig_vcp
    );

    // 14. display_monitors_apply (set_primary & save_config)
    let mon_before = h.display.list_monitors().unwrap();
    let mon_res = call_tool_jsonrpc(
        &reg,
        "display_monitors_apply",
        json!({ "operation": "set_primary", "target": "\\\\.\\DISPLAY2", "dry_run": false, "confirm_destructive": true }),
    );
    assert!(h.display.list_monitors().unwrap()[1].primary);
    assert_rb_roundtrip(&mon_res["rollback_snapshot"]);
    assert_eq!(h.display.list_monitors().unwrap(), mon_before);

    let cfg_path = h.root.join("monitors.ini");
    let save_res = call_tool_jsonrpc(
        &reg,
        "display_monitors_apply",
        json!({ "operation": "save_config", "path": cfg_path.display().to_string(), "format": "ini", "dry_run": false, "confirm_destructive": true }),
    );
    assert!(cfg_path.exists());
    assert_rb_roundtrip(&save_res["rollback_snapshot"]);
    assert!(!cfg_path.exists());
}

#[test]
fn phase_2b_non_restorable_and_policy_gates_are_enforced() {
    let h = setup_harness();
    let allow_reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);

    // Irreversible cmd_run & cmd_from_proc emit restorable=false and guap/rollback rejects with -32602
    let run_res = call_tool_jsonrpc(
        &allow_reg,
        "cmd_run",
        json!({ "exe_path": "notepad.exe", "dry_run": false, "confirm_destructive": true }),
    );
    assert_eq!(run_res["rollback_snapshot"]["restorable"], json!(false));
    let rb_run = call_rollback_jsonrpc(&allow_reg, &run_res["rollback_snapshot"], false, true);
    assert_eq!(rb_run["error"]["code"], json!(JsonRpcError::INVALID_PARAMS));

    let proc_res = call_tool_jsonrpc(
        &allow_reg,
        "cmd_from_proc",
        json!({ "parent_pid": 1024, "child_exe": "notepad.exe", "dry_run": false, "confirm_destructive": true }),
    );
    assert_eq!(proc_res["rollback_snapshot"]["restorable"], json!(false));
    let rb_proc = call_rollback_jsonrpc(&allow_reg, &proc_res["rollback_snapshot"], false, true);
    assert_eq!(rb_proc["error"]["code"], json!(JsonRpcError::INVALID_PARAMS));

    // Overwriting existing scheduled task -> restorable=false
    let existing_atnow = call_tool_jsonrpc(
        &allow_reg,
        "cmd_atnow",
        json!({ "task_name": "SampleDelayedJob", "command": "notepad.exe", "when": "+5m", "dry_run": false, "confirm_destructive": true }),
    );
    assert_eq!(existing_atnow["rollback_snapshot"]["restorable"], json!(false));

    // Policy gates on guap/rollback
    let valid_res = call_tool_jsonrpc(
        &allow_reg,
        "display_ddc_set",
        json!({ "monitor": "GUAP-U27Q", "vcp_code": "0x10", "value": 55, "dry_run": false, "confirm_destructive": true }),
    );
    let valid_snap = &valid_res["rollback_snapshot"];

    // 1. ReadOnlyOnly -> -32003 (even on non-restorable snapshot!)
    let ro_reg = build_registry_from_bundle(PolicyMode::ReadOnlyOnly, &h.bundle);
    assert_eq!(
        call_rollback_jsonrpc(&ro_reg, valid_snap, true, false)["error"]["code"],
        json!(JsonRpcError::POLICY_DENIED)
    );
    assert_eq!(
        call_rollback_jsonrpc(&ro_reg, &run_res["rollback_snapshot"], true, false)["error"]["code"],
        json!(JsonRpcError::POLICY_DENIED)
    );

    // 2. DryRunOnly -> dry_run=true allowed, dry_run=false denied (-32003)
    let dry_reg = build_registry_from_bundle(PolicyMode::DryRunOnly, &h.bundle);
    assert_eq!(
        call_rollback_jsonrpc(&dry_reg, valid_snap, true, false)["result"]["isError"],
        json!(false)
    );
    assert_eq!(
        call_rollback_jsonrpc(&dry_reg, valid_snap, false, true)["error"]["code"],
        json!(JsonRpcError::POLICY_DENIED)
    );

    // 3. AllowMutating without confirm_destructive -> -32003
    assert_eq!(
        call_rollback_jsonrpc(&allow_reg, valid_snap, false, false)["error"]["code"],
        json!(JsonRpcError::POLICY_DENIED)
    );

    // 4. forensic_lock -> -32003
    let locked_reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle).with_forensic_lock(true);
    assert_eq!(
        call_rollback_jsonrpc(&locked_reg, valid_snap, true, false)["error"]["code"],
        json!(JsonRpcError::POLICY_DENIED)
    );
}

#[test]
fn phase_2c_mid_flight_batch_recovery_all_4_loops() {
    // 1. cmd_script mid-flight failure at step 2 reverts steps 1 & 0 in reverse order
    {
        let h = setup_harness();
        h.cmd
            .apply_ini_to_disk
            .store(true, std::sync::atomic::Ordering::Relaxed);
        *h.cmd.fail_script_on_call.lock().unwrap() = Some(2);
        let reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);

        let ini1 = h.root.join("step1.ini");
        let ini2 = h.root.join("step2_new.ini");
        fs::write(&ini1, "[Sec]\nA=before\n").unwrap();

        let err = reg
            .dispatch(
                "cmd_script",
                &json!({
                    "script": format!(
                        "inifile setval \"{}\" \"Sec\" \"A\" \"after\"\ninifile setval \"{}\" \"Sec\" \"B\" \"new\"\nshortcut \"notepad.exe\" \"{}\" \"FailLink\"",
                        ini1.display(),
                        ini2.display(),
                        h.root.display()
                    ),
                    "dry_run": false,
                    "confirm_destructive": true
                }),
            )
            .unwrap_err();
        assert_eq!(err.code, JsonRpcError::INTERNAL_ERROR);
        assert_eq!(fs::read_to_string(&ini1).unwrap(), "[Sec]\nA=before\n");
        assert!(!ini2.exists());
        assert!(!h.root.join("FailLink.lnk").exists());
    }

    // 2. audio_wheel mid-flight failure on match 2 restores matches 0 & 1 to pre-call volumes
    {
        let h = setup_harness();
        *h.audio.fail_set_volume_on_call.lock().unwrap() = Some(2);
        let reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);

        let err = reg
            .dispatch(
                "audio_wheel",
                &json!({
                    "mode": "apply_rule",
                    "initial_volume_percent": 65.0,
                    "rules": [
                        {
                            "rule_id": "speakers_alt",
                            "enabled": true,
                            "priority": 100,
                            "conditions": [{ "type": "alt" }],
                            "target_device": "Speakers",
                            "step_percent": 5.0,
                            "min_percent": 0.0,
                            "max_percent": 100.0,
                            "consume_wheel": true,
                            "invert_direction": false
                        },
                        {
                            "rule_id": "headphones_ctrl",
                            "enabled": true,
                            "priority": 100,
                            "conditions": [{ "type": "ctrl" }],
                            "target_device": "Headphones",
                            "step_percent": 5.0,
                            "min_percent": 0.0,
                            "max_percent": 100.0,
                            "consume_wheel": true,
                            "invert_direction": false
                        }
                    ],
                    "events": [
                        { "wheel_delta": 120, "alt": true },
                        { "wheel_delta": 120, "ctrl": true },
                        { "wheel_delta": 120, "alt": true }
                    ],
                    "dry_run": false,
                    "confirm_destructive": true
                }),
            )
            .unwrap_err();
        assert_eq!(err.code, JsonRpcError::INTERNAL_ERROR);
        let items = h.audio.list_audio_items().unwrap();
        assert!((items[0].volume_percent - 65.0).abs() < 0.01);
        assert!((items[1].volume_percent - 40.0).abs() < 0.01);
    }

    // 3. desktop_clip_hist_control capture_current SQLite transaction rolls back on item k failure
    {
        let h = setup_harness();
        {
            let mut entries = h.desktop.clipboard_entries.lock().unwrap();
            entries.clear();
            entries.push(winctl2rust_desktop::clipboard::build_clipboard_entry(
                1,
                None,
                b"valid_first\0".to_vec(),
            ));
            // format_id == 0 triggers validation failure on item 2 inside insert_entries_atomic transaction
            entries.push(winctl2rust_desktop::clipboard::build_clipboard_entry(
                0,
                None,
                b"invalid_second\0".to_vec(),
            ));
        }
        let reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);
        let err = reg
            .dispatch(
                "desktop_clip_hist_control",
                &json!({
                    "operation": "capture_current",
                    "db_path": h.db_path.display().to_string(),
                    "dry_run": false,
                    "confirm_destructive": true
                }),
            )
            .unwrap_err();
        assert_eq!(err.code, JsonRpcError::INVALID_PARAMS);
        let archive = ClipboardArchive::open(&h.db_path).unwrap();
        assert!(
            archive.list_entries().unwrap().is_empty(),
            "SQLite transaction must roll back item 0 when item 1 fails"
        );
    }

    // 4. display_monitors_apply staging failure at item k and commit failure both restore prior MonitorConfigProfile
    {
        let h = setup_harness();
        let baseline = h.display.list_monitors().unwrap();
        let reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);

        // 4a. Stage failure on index 1 during set_primary
        *h.display.fail_stage_on_index.lock().unwrap() = Some(1);
        let err = reg
            .dispatch(
                "display_monitors_apply",
                &json!({
                    "operation": "set_primary",
                    "target": "\\\\.\\DISPLAY2",
                    "dry_run": false,
                    "confirm_destructive": true
                }),
            )
            .unwrap_err();
        assert_eq!(err.code, JsonRpcError::INTERNAL_ERROR);
        assert_eq!(h.display.list_monitors().unwrap(), baseline);
        *h.display.fail_stage_on_index.lock().unwrap() = None;

        // 4b. Commit failure during load_config
        let mut modified_entries = topology_to_config_entries(&baseline);
        modified_entries[0].width = 1280;
        modified_entries[0].height = 720;
        h.display.fail_commit.store(true, std::sync::atomic::Ordering::Relaxed);
        let err_commit = reg
            .dispatch(
                "display_monitors_apply",
                &json!({
                    "operation": "load_config",
                    "profile": { "monitors": modified_entries },
                    "dry_run": false,
                    "confirm_destructive": true
                }),
            )
            .unwrap_err();
        assert_eq!(err_commit.code, JsonRpcError::INTERNAL_ERROR);
        assert_eq!(h.display.list_monitors().unwrap(), baseline);
        h.display.fail_commit.store(false, std::sync::atomic::Ordering::Relaxed);

        // 4c. Direct cross-platform apply_staged_display_sequence harness verification
        let prior_profile = MonitorConfigProfile {
            monitors: topology_to_config_entries(&baseline),
        };
        let mut target_profile = prior_profile.clone();
        target_profile.monitors[0].width = 2560;
        target_profile.monitors[1].orientation = MonitorOrientation::Deg90;

        let mut active_state: Vec<MonitorConfigEntry> = prior_profile.monitors.clone();
        let mut rollback_invoked = false;
        let stage_res = apply_staged_display_sequence(
            &mut active_state,
            &target_profile.monitors,
            |state, idx, entry| {
                if idx == 1 {
                    return Err(winctl2rust_core::WinctlError::HardwareUnavailable(
                        "injected stage fault at item 1".to_string(),
                    ));
                }
                state[idx] = entry.clone();
                Ok(false)
            },
            |_| Ok(false),
            |state| {
                rollback_invoked = true;
                *state = prior_profile.monitors.clone();
                Ok(())
            },
        );
        assert!(stage_res.is_err());
        assert!(rollback_invoked);
        assert_eq!(active_state, prior_profile.monitors);
    }
}

#[test]
fn rollback_snapshot_from_another_action_is_rejected() {
    let h = setup_harness();
    let reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);
    let action = h.bundle.find_action("display_ddc_set").unwrap();
    let mismatched = RollbackSnapshot::new("cmd_script", "mismatch", json!({}), "mismatch", true);
    assert!(matches!(
        action.rollback(&mismatched, true),
        Err(guap_mcp::McpToolError::InvalidParams(_))
    ));

    let unknown = RollbackSnapshot::new("nonexistent_tool", "target", json!({}), "hint", true);
    let rpc_unknown = call_rollback_jsonrpc(&reg, &serde_json::to_value(unknown).unwrap(), false, true);
    assert_eq!(rpc_unknown["error"]["code"], json!(JsonRpcError::METHOD_NOT_FOUND));
}

#[test]
fn regression_audio_app_config_delete_subkey_restores_default_value_1sps_and_blobs() {
    let h = setup_harness();
    let encoded_1sps = encode_serialized_prop_storage(&[SerializedPropertyStorage {
        fmtid: FMTID_AUDIO_POLICY_BAG,
        fmtid_guid: "{219ED5A0-9CBF-4F3A-B927-37C9E5C5F14F}".to_string(),
        entries: vec![
            SerializedPropertyEntry {
                key: PropertyKeyId::Pid(3),
                vt: VT_R4,
                value: SerializedPropertyValue::R4(0.42),
            },
            SerializedPropertyEntry {
                key: PropertyKeyId::Pid(5),
                vt: VT_BOOL,
                value: SerializedPropertyValue::Bool(true),
            },
        ],
    }]);
    let sps_rec = RawAppPropertyStoreRecord {
        subkey: "sps_subkey_0".to_string(),
        registry_key: "HKCU\\Software\\Microsoft\\Internet Explorer\\LowRegistry\\Audio\\PolicyConfig\\PropertyStore\\sps_subkey_0".to_string(),
        default_value: "{2}.\\\\?\\hdaudio#func_01\\topo01|\\Device\\HarddiskVolume3\\Apps\\player.exe%b{11111111-2222-3333-4444-555555555555}".to_string(),
        blob_3_volume: None,
        blob_4_channels: None,
        blob_5_mute: None,
        raw_1sps_container: Some(encoded_1sps),
    };
    h.audio.app_configs.lock().unwrap().push(sps_rec);

    let reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);
    let before_records = h.audio.read_app_audio_configs().unwrap();
    assert_eq!(before_records.len(), 2);

    // 1. Delete standard PropertyBag subkey (186430e1_0) -> guap/rollback restores exact default_value, decoded identity, and blobs
    let expected_std = before_records[0].clone();
    let expected_std_decoded = decode_raw_record(&expected_std);
    let del_std = call_tool_jsonrpc(
        &reg,
        "audio_app_config_update",
        json!({ "subkey": "186430e1_0", "delete_subkey": true, "dry_run": false, "confirm_destructive": true }),
    );
    let rb_std = call_rollback_jsonrpc(&reg, &del_std["rollback_snapshot"], false, true);
    assert_eq!(rb_std["result"]["isError"], json!(false));
    assert_eq!(rb_std["result"]["structuredContent"]["rolled_back"], json!(true));

    let restored_std = h
        .audio
        .read_app_audio_configs()
        .unwrap()
        .into_iter()
        .find(|r| r.subkey == "186430e1_0")
        .expect("186430e1_0 restored");
    let restored_std_decoded = decode_raw_record(&restored_std);
    assert_eq!(restored_std.default_value, expected_std.default_value);
    assert_eq!(restored_std_decoded.app_path, expected_std_decoded.app_path);
    assert_eq!(restored_std_decoded.app_name, expected_std_decoded.app_name);
    assert_eq!(restored_std_decoded.device_id, expected_std_decoded.device_id);
    assert_eq!(restored_std_decoded.grouping_guid, expected_std_decoded.grouping_guid);
    assert_eq!(restored_std.raw_1sps_container, expected_std.raw_1sps_container);
    assert_eq!(restored_std.blob_3_volume, expected_std.blob_3_volume);
    assert_eq!(restored_std.blob_4_channels, expected_std.blob_4_channels);
    assert_eq!(restored_std.blob_5_mute, expected_std.blob_5_mute);

    // 2. Delete 1SPS container subkey (sps_subkey_0) -> guap/rollback restores raw_1sps_container without fabricating missing blobs
    let expected_sps = before_records[1].clone();
    let expected_sps_decoded = decode_raw_record(&expected_sps);
    let del_sps = call_tool_jsonrpc(
        &reg,
        "audio_app_config_update",
        json!({ "subkey": "sps_subkey_0", "delete_subkey": true, "dry_run": false, "confirm_destructive": true }),
    );
    let rb_sps = call_rollback_jsonrpc(&reg, &del_sps["rollback_snapshot"], false, true);
    assert_eq!(rb_sps["result"]["isError"], json!(false));
    assert_eq!(rb_sps["result"]["structuredContent"]["rolled_back"], json!(true));

    let restored_sps = h
        .audio
        .read_app_audio_configs()
        .unwrap()
        .into_iter()
        .find(|r| r.subkey == "sps_subkey_0")
        .expect("sps_subkey_0 restored");
    let restored_sps_decoded = decode_raw_record(&restored_sps);
    assert_eq!(restored_sps.default_value, expected_sps.default_value);
    assert_eq!(restored_sps_decoded.app_path, expected_sps_decoded.app_path);
    assert_eq!(restored_sps_decoded.app_name, expected_sps_decoded.app_name);
    assert_eq!(restored_sps_decoded.device_id, expected_sps_decoded.device_id);
    assert_eq!(restored_sps_decoded.grouping_guid, expected_sps_decoded.grouping_guid);
    assert_eq!(restored_sps.raw_1sps_container, expected_sps.raw_1sps_container);
    assert_eq!(restored_sps.blob_3_volume, None);
    assert_eq!(restored_sps.blob_4_channels, None);
    assert_eq!(restored_sps.blob_5_mute, None);
}

#[test]
fn regression_audio_app_config_rollback_clears_newly_added_individual_blobs() {
    let h = setup_harness();
    h.audio.app_configs.lock().unwrap().push(RawAppPropertyStoreRecord {
        subkey: "partial_blobs_0".to_string(),
        registry_key: "HKCU\\Software\\Microsoft\\Internet Explorer\\LowRegistry\\Audio\\PolicyConfig\\PropertyStore\\partial_blobs_0".to_string(),
        default_value: "{2}.\\\\?\\hdaudio#func_01\\topo01|\\Device\\HarddiskVolume3\\Apps\\partial.exe%b{AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}".to_string(),
        blob_3_volume: Some(encode_propvar_r4(0.75).unwrap()),
        blob_4_channels: None,
        blob_5_mute: None,
        raw_1sps_container: None,
    });

    let reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);
    let orig_vol_blob = h
        .audio
        .read_app_audio_configs()
        .unwrap()
        .into_iter()
        .find(|r| r.subkey == "partial_blobs_0")
        .unwrap()
        .blob_3_volume;

    // Add muted & channel_balances when prior blob_4_channels and blob_5_mute were None
    let update_res = call_tool_jsonrpc(
        &reg,
        "audio_app_config_update",
        json!({
            "subkey": "partial_blobs_0",
            "muted": true,
            "channel_balances": [0.25, 0.75],
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    let mutated = h
        .audio
        .read_app_audio_configs()
        .unwrap()
        .into_iter()
        .find(|r| r.subkey == "partial_blobs_0")
        .unwrap();
    assert!(mutated.blob_4_channels.is_some());
    assert!(mutated.blob_5_mute.is_some());

    let rb = call_rollback_jsonrpc(&reg, &update_res["rollback_snapshot"], false, true);
    assert_eq!(rb["result"]["isError"], json!(false));
    assert_eq!(rb["result"]["structuredContent"]["rolled_back"], json!(true));

    let after = h
        .audio
        .read_app_audio_configs()
        .unwrap()
        .into_iter()
        .find(|r| r.subkey == "partial_blobs_0")
        .unwrap();
    assert_eq!(after.blob_3_volume, orig_vol_blob);
    assert_eq!(after.blob_4_channels, None);
    assert_eq!(after.blob_5_mute, None);
}

#[test]
fn regression_cmd_run_and_validate_accept_optional_nulls_via_dispatch() {
    let h = setup_harness();
    let reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);

    let validate_res = reg
        .dispatch(
            "cmd_run_validate",
            &json!({
                "profile": null,
                "ini": null,
                "exe_path": "notepad.exe",
                "args": null,
                "working_dir": null,
                "env_overrides": null
            }),
        )
        .unwrap();
    assert_eq!(validate_res["valid"], json!(true));
    assert_eq!(validate_res["profile"]["exe_path"], json!("notepad.exe"));

    let run_res = reg
        .dispatch(
            "cmd_run",
            &json!({
                "profile": null,
                "exe_path": "notepad.exe",
                "args": null,
                "dry_run": true
            }),
        )
        .unwrap();
    assert_eq!(run_res["dry_run"], json!(true));

    let nested_null_res = reg
        .dispatch(
            "cmd_run_validate",
            &json!({
                "profile": {
                    "exe_path": "notepad.exe",
                    "args": null,
                    "working_dir": null
                }
            }),
        )
        .unwrap();
    assert_eq!(nested_null_res["valid"], json!(true));

    let missing_exe_err = reg
        .dispatch("cmd_run_validate", &json!({ "profile": null, "exe_path": null }))
        .unwrap_err();
    assert_eq!(missing_exe_err.code, JsonRpcError::INVALID_PARAMS);
}

#[test]
fn regression_rollback_rejects_path_traversal_in_before_state() {
    let h = setup_harness();
    let reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);

    let traversal_snapshots = vec![
        (
            "desktop_clip_hist_control",
            RollbackSnapshot::new(
                "desktop_clip_hist_control",
                "evil_db",
                json!({
                    "operation": "capture_current",
                    "db_path": "../../evil.db",
                    "inserted_entry_ids": [1],
                }),
                "hint",
                true,
            ),
        ),
        (
            "desktop_clip_hist_control",
            RollbackSnapshot::new(
                "desktop_clip_hist_control",
                "evil_delete",
                json!({
                    "operation": "delete",
                    "db_path": "sub\\..\\evil.db",
                    "deleted_entry": {
                        "format_id": 1,
                        "format_name": "CF_TEXT",
                        "payload_hex": "6100",
                        "payload_truncated": false
                    },
                }),
                "hint",
                true,
            ),
        ),
        (
            "desktop_clip_hist_control",
            RollbackSnapshot::new(
                "desktop_clip_hist_control",
                "evil_export",
                json!({
                    "operation": "export_json",
                    "path": "../../evil.json",
                    "existed_before": false,
                }),
                "hint",
                true,
            ),
        ),
        (
            "desktop_webcam_capture",
            RollbackSnapshot::new(
                "desktop_webcam_capture",
                "evil_cam",
                json!({
                    "existed_before": false,
                    "output_path": "../../evil.bmp",
                }),
                "hint",
                true,
            ),
        ),
        (
            "display_monitors_apply",
            RollbackSnapshot::new(
                "display_monitors_apply",
                "evil_mon_cfg",
                json!({
                    "operation": "save_config",
                    "prior_file": {
                        "path": "../../evil_monitors.ini",
                        "existed_before": false,
                        "prior_truncated": false,
                    }
                }),
                "hint",
                true,
            ),
        ),
        (
            "cmd_script",
            RollbackSnapshot::new(
                "cmd_script",
                "evil_ini",
                json!({
                    "step_count": 1,
                    "steps": [{
                        "verb": "inifile",
                        "file": "../../evil.ini",
                        "existed_before": false,
                        "prior_truncated": false,
                    }]
                }),
                "hint",
                true,
            ),
        ),
        (
            "cmd_script",
            RollbackSnapshot::new(
                "cmd_script",
                "evil_lnk",
                json!({
                    "step_count": 1,
                    "steps": [{
                        "verb": "shortcut",
                        "lnk_path": "..\\..\\evil.lnk",
                        "existed_before": false,
                        "prior_truncated": false,
                    }]
                }),
                "hint",
                true,
            ),
        ),
    ];

    for (action_id, snap) in traversal_snapshots {
        // 1. Direct ActionCommand::rollback rejection (even on dry_run=true and dry_run=false)
        let action = h.bundle.find_action(action_id).unwrap();
        assert!(
            matches!(
                action.rollback(&snap, true),
                Err(guap_mcp::McpToolError::InvalidParams(_))
            ),
            "direct dry_run rollback must reject traversal for {action_id}: {:?}",
            snap.before_state
        );
        assert!(
            matches!(
                action.rollback(&snap, false),
                Err(guap_mcp::McpToolError::InvalidParams(_))
            ),
            "direct live rollback must reject traversal for {action_id}: {:?}",
            snap.before_state
        );

        // 2. JSON-RPC guap/rollback rejection (either -32003 from validate_write_paths or -32602 from validate_safe_path)
        let snap_val = serde_json::to_value(&snap).unwrap();
        let rpc_err = call_rollback_jsonrpc(&reg, &snap_val, false, true);
        let code = rpc_err["error"]["code"].as_i64().unwrap();
        assert!(
            code == i64::from(JsonRpcError::INVALID_PARAMS) || code == i64::from(JsonRpcError::POLICY_DENIED),
            "expected -32602 or -32003 for traversal snapshot {action_id}, got {rpc_err:?}"
        );
    }
}

#[test]
fn regression_dry_run_never_reads_or_mutates_existing_files_or_sqlite_dbs() {
    let h = setup_harness();
    let dry_reg = build_registry_from_bundle(PolicyMode::DryRunOnly, &h.bundle);
    let allow_reg = build_registry_from_bundle(PolicyMode::AllowMutating, &h.bundle);

    // 1. display_monitors_apply(save_config) dry_run=true must NOT read pre-existing file contents
    let secret_cfg = h.root.join("secret_monitors.ini");
    fs::write(&secret_cfg, "TOP_SECRET_MONITOR_FILE_CONTENT").unwrap();
    let dry_save = dry_reg
        .dispatch(
            "display_monitors_apply",
            &json!({
                "operation": "save_config",
                "path": secret_cfg.display().to_string(),
                "format": "ini",
                "dry_run": true
            }),
        )
        .unwrap();
    assert_eq!(dry_save["dry_run"], json!(true));
    assert_eq!(dry_save["applied"], json!(false));
    assert_eq!(dry_save["rollback_snapshot"]["restorable"], json!(false));
    assert_eq!(
        dry_save["rollback_snapshot"]["before_state"]["prior_file"]["existed_before"],
        json!(true)
    );
    assert!(
        dry_save["rollback_snapshot"]["before_state"]["prior_file"]["prior_content"].is_null(),
        "dry_run save_config must not embed prior_content"
    );
    assert_eq!(
        dry_save["rollback_snapshot"]["before_state"]["prior_file"]["prior_truncated"],
        json!(true)
    );
    assert!(
        !dry_save.to_string().contains("TOP_SECRET_MONITOR_FILE_CONTENT"),
        "dry_run save_config leaked pre-existing file contents"
    );

    // Live save_config still captures prior_content and rolls back cleanly
    let live_save = call_tool_jsonrpc(
        &allow_reg,
        "display_monitors_apply",
        json!({
            "operation": "save_config",
            "path": secret_cfg.display().to_string(),
            "format": "ini",
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert_eq!(live_save["rollback_snapshot"]["restorable"], json!(true));
    assert_eq!(
        live_save["rollback_snapshot"]["before_state"]["prior_file"]["prior_content"],
        json!("TOP_SECRET_MONITOR_FILE_CONTENT")
    );
    let rb_save = call_rollback_jsonrpc(&allow_reg, &live_save["rollback_snapshot"], false, true);
    assert_eq!(rb_save["result"]["isError"], json!(false));
    assert_eq!(
        fs::read_to_string(&secret_cfg).unwrap(),
        "TOP_SECRET_MONITOR_FILE_CONTENT"
    );

    // 2. desktop_webcam_capture dry_run=true must NOT read/hash pre-existing files
    let existing_img = h.root.join("existing_capture.bmp");
    let existing_bytes = b"PREEXISTING_SECRET_BYTES";
    fs::write(&existing_img, existing_bytes).unwrap();
    let expected_sha = sha256_hex(existing_bytes);

    let dry_cam = dry_reg
        .dispatch(
            "desktop_webcam_capture",
            &json!({
                "device_index": 0,
                "output_path": existing_img.display().to_string(),
                "format": "bmp",
                "dry_run": true
            }),
        )
        .unwrap();
    assert_eq!(dry_cam["dry_run"], json!(true));
    assert_eq!(dry_cam["rollback_snapshot"]["restorable"], json!(false));
    assert_eq!(
        dry_cam["rollback_snapshot"]["before_state"]["existed_before"],
        json!(true)
    );
    assert!(
        dry_cam["rollback_snapshot"]["before_state"]["prior_file"].is_null(),
        "dry_run webcam capture must not hash pre-existing file"
    );
    assert!(
        !dry_cam.to_string().contains(&expected_sha),
        "dry_run webcam capture leaked pre-existing file SHA-256"
    );

    // Live webcam capture overwriting an existing file still computes streaming size & SHA-256
    let live_cam = call_tool_jsonrpc(
        &allow_reg,
        "desktop_webcam_capture",
        json!({
            "device_index": 0,
            "output_path": existing_img.display().to_string(),
            "format": "bmp",
            "dry_run": false,
            "confirm_destructive": true
        }),
    );
    assert_eq!(live_cam["rollback_snapshot"]["restorable"], json!(false));
    assert_eq!(
        live_cam["rollback_snapshot"]["before_state"]["prior_file"]["size_bytes"],
        json!(existing_bytes.len())
    );
    assert_eq!(
        live_cam["rollback_snapshot"]["before_state"]["prior_file"]["sha256"],
        json!(expected_sha)
    );

    // 3. desktop_clip_hist_control(delete) dry_run=true must NOT mutate an existing 0-byte file into a SQLite DB
    let untouched_empty = h.root.join("untouched_empty.dat");
    fs::write(&untouched_empty, b"").unwrap();
    let dry_del_empty = dry_reg
        .dispatch(
            "desktop_clip_hist_control",
            &json!({
                "operation": "delete",
                "entry_id": 1,
                "db_path": untouched_empty.display().to_string(),
                "dry_run": true
            }),
        )
        .unwrap();
    assert_eq!(dry_del_empty["dry_run"], json!(true));
    assert_eq!(dry_del_empty["rollback_snapshot"]["restorable"], json!(false));
    assert!(dry_del_empty["rollback_snapshot"]["before_state"]["deleted_entry"].is_null());
    assert_eq!(
        fs::metadata(&untouched_empty).unwrap().len(),
        0,
        "dry_run delete must not initialize or mutate existing target file on disk"
    );

    // 4. desktop_clip_hist_control(delete) dry_run=true must NOT leak entry payloads from an existing archive DB
    let archive = ClipboardArchive::open(&h.db_path).unwrap();
    let secret_entry = archive
        .insert_entry(1, "CF_TEXT", b"TOP_SECRET_CLIPBOARD_TOKEN\0", "vault.exe")
        .unwrap();
    let dry_del_secret = dry_reg
        .dispatch(
            "desktop_clip_hist_control",
            &json!({
                "operation": "delete",
                "entry_id": secret_entry.entry_id,
                "db_path": h.db_path.display().to_string(),
                "dry_run": true
            }),
        )
        .unwrap();
    assert_eq!(dry_del_secret["rollback_snapshot"]["restorable"], json!(false));
    assert!(dry_del_secret["rollback_snapshot"]["before_state"]["deleted_entry"].is_null());
    assert!(
        !dry_del_secret.to_string().contains("TOP_SECRET_CLIPBOARD_TOKEN"),
        "dry_run delete leaked clipboard archive text preview"
    );
    assert!(
        !dry_del_secret
            .to_string()
            .contains(&winctl2rust_desktop::clip_hist::encode_hex_lower(
                b"TOP_SECRET_CLIPBOARD_TOKEN\0"
            )),
        "dry_run delete leaked clipboard archive payload_hex"
    );

    // 5. Read-only desktop_clip_hist TableProvider must NOT mutate an existing 0-byte file
    let ro_provider = winctl2rust_desktop::clip_hist::ClipHistTableProvider::with_archive_path(
        Arc::clone(&h.desktop) as Arc<dyn DesktopBackend>,
        untouched_empty.clone(),
    );
    let rows = ro_provider.query(&guap_table::TableQuery::default()).unwrap();
    assert!(rows.rows.is_empty());
    assert_eq!(
        fs::metadata(&untouched_empty).unwrap().len(),
        0,
        "read-only ClipHistTableProvider::query must not mutate disk"
    );
}
