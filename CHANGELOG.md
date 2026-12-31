# Changelog

All notable changes to `winctl2rust` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and releases follow **GUAP Policy G10** (`YYYY.MM.DD-<h4>` Git tags; Cargo SemVer `YYYY.M.D+<h4>`).

## [Unreleased]

### Removed
- **Win32 Desktop UI Retirement (`winctl2rust-win32`, `guap-gui-win32`)**: Removed `crates/winctl2rust-win32` and the `guap-gui-win32` dependency, consolidating desktop launching (`winctl2rust gui`, keeping `--iced` as a compatibility flag), packaging manifests, and CI/release workflows onto `winctl2rust-iced` (`iced 0.14` with `tiny-skia` software rendering, `#![forbid(unsafe_code)]`). Non-GUI Win32 backends in `winctl2rust-{audio,cmd,desktop,display}` remain intact.

### Added & Changed
- **MSRV Alignment (`1.92`)**: Aligned declared `rust-version` and current docs from `1.89` to `1.92` to match resolved `rfd 0.18.0` (`rust-version = "1.92"`).
- **Schema Parity, `guap/rollback` & Mid-Flight Recovery**:
  - Added `--rollback-dir <PATH>` on both `winctl2rust-mcp` and `winctl2rust mcp` for persistent `RollbackSnapshot` JSON receipts, advertised `capabilities.experimental.guapRollback = true`, and enforced `-32003` policy precedence ahead of `-32602` JSON Schema validation.
  - Aligned MCP schemas and parsers for flat `LaunchProfile` keys (`cmd_run`, `cmd_run_validate`), structured `run_at` objects without `when` (`cmd_atnow`), and mixed audio control arguments (`audio_view_control`, `audio_ctl`).
  - Implemented **14** compensating `ActionCommand::rollback()` handlers across `audio` (4), `cmd` (`cmd_script`, `cmd_atnow`), `display` (2), and `desktop` (6), while **2** irreversible actions (`cmd_run`, `cmd_from_proc`) emit `restorable: false` snapshots.
  - Added **4** mid-flight batch recovery paths on partial failure: `cmd_script` and `audio_wheel` (reverse-order rollback of completed steps), `desktop_clip_hist_control` `capture_current` (atomic multi-format SQLite insert via `insert_entries_atomic`), and `display_monitors_apply` (`apply_staged_display_sequence` rollback on stage/commit failure).
- **Automated Security Scanning & Policy G10 Releases**: Added `.github/workflows/codeql.yml` (CodeQL static analysis for Rust and GitHub Actions), enforced `cargo-deny` (`advisories bans licenses sources`), initially standardized workspace MSRV to Rust `1.89` (subsequently raised to `1.92` for `rfd 0.18.0`), and aligned `.github/workflows/release.yml` to Policy G10 (`YYYY.MM.DD-<h4>`) tags with protected `release-approval` environments.

## [0.1.0] - 2026-11-23

### Added
- **Workspace Scaffold**: Root `Cargo.toml` (Edition 2024, `resolver = "2"`, initial `rust-version = "1.89"` -> `1.92`, Apache-2.0, `guap-kit` integration, `sha2 = "0.11"`, `windows = "0.62"`), `.cargo/config.toml` (16 MiB stack for GNU & MSVC), `rustfmt.toml`, `deny.toml`, `mcp.json`, `smithery.yaml`, `metadata.json`, `packaging/` (WinGet + Homebrew), and Apache-2.0 governance docs.
- **`winctl2rust-core` (`#![forbid(unsafe_code)]`)**: `WinctlError` / `WinctlResult`, `ExecutionOptions` (`dry_run`, `allow_mutating`, `confirm_destructive`), `validate_r4_compliance`, `dry_run_preview`, `PrivilegeProbe`, 22-tool `builtin_suite_catalog()`, `ToolBundle`, and `stderr` tracing initialization.
- **`winctl2rust-report` (`#![forbid(unsafe_code)]`)**: `guap-export` wrapper supporting all 7 export formats (CSV with formula neutralization, TSV, JSON, JSONL, HTML, vertical HTML, Markdown), SHA-256/SHA-512 Merkle `CustodyManifest` sidecars, multi-table `write_report_bundle`, and `ActionAuditRecord` JSONL audit trails.
- **`winctl2rust-cmd` (M3.1)**: 4 non-hooking command execution & scheduling tools behind `CmdBackend` with pure-Rust offline parsers/validators, `MockCmdBackend`, deterministic `dry_run` previews, `guap-mcp` policy gates, and `#[cfg(windows)]` Win32/COM implementations (`cmd script`, `cmd run`, `cmd from-proc`, `cmd atnow`).
- **`winctl2rust-audio` (M3.2)**: 4 CoreAudio & wheel-rule tools behind `AudioBackend` (`audio view`, `audio ctl`, `audio app-config` `PROPVARIANT` + `1SPS` `SERIALIZEDPROPSTORAGE` binary codecs, and `audio wheel` in-process `WH_MOUSE_LL`/`WM_INPUT` engine).
- **`winctl2rust-display` (M3.2)**: 4 display, DDC/CI, and EDID tools behind `DisplayBackend` (`display monitors` CCD + INI/JSON profiles, `display ddc` `dxva2.dll` + MCCS 2.2a dictionary, `display info`, and `display edid` pure-Rust VESA EDID 1.3/1.4 + CEA-861 parser).
- **`winctl2rust-desktop` (M3.3)**: 10 desktop, window, clipboard, input, font, and webcam tools behind `DesktopBackend` (`desktop props`, `desktop windows`, `desktop tree`, `desktop ctrl-export` non-injecting `LVM_GETITEMW`/`TVM_GETITEMW`, `desktop clipboard`, `desktop clip-hist` SQLite + JSON archive, `desktop hotkeys` + `[MS-SHLLINK]` `.lnk` parser, `desktop keys`, `desktop fonts` + pure-Rust OpenType `name`/`OS/2` parser, and `desktop webcam` Media Foundation + 24-bit BMP/P6 PPM encoder).
- **`winctl2rust-mcp` (M3.4, `#![forbid(unsafe_code)]`)**: Policy-gated JSON-RPC `2024-11-05` `stdio` server (`winctl2rust-mcp`) exposing all 22 `TableProvider`s and 18 `ActionCommand`s (40 MCP endpoints) with `PolicyMode::ReadOnlyOnly` default (`-32003`) and `confirm_destructive: true` enforcement.
- **`winctl2rust-cli` (M3.4, `#![forbid(unsafe_code)]`)**: Unified `clap 4.6` CLI (`winctl2rust`) supporting `cmd`, `audio`, `display`, `desktop`, `export`, `mcp`, `gui`, and `catalog` subcommands, `GuapQuery` filtering/sorting/pagination, offline EDID/`.lnk`/font inspection, and Merkle custody sidecars.
- **`winctl2rust-win32` & `winctl2rust-iced` (M3.4, `#![forbid(unsafe_code)]`)**: Dual desktop GUIs powered by `guap-gui-win32` (`winsafe` virtual `SysListView32`, Common-Controls v6 + `PerMonitorV2` manifest via GNU `windres` / MSVC `embed-resource`) and `guap-gui-iced` (`iced 0.14` data-grid + inspector pane).
