use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use guap_mcp::{ActionCommand, ActionRiskLevel, McpToolError, RollbackSnapshot, RollbackStore};
use guap_table::{
    CellValue, ColumnDef, ColumnType, Row, TableData, TableError, TableProvider, TableQuery, TableSchema, apply_query,
};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use winctl2rust_core::{
    WinctlError, WinctlResult, dry_run_preview_with_snapshot, record_and_attach_rollback_snapshot,
    validate_r4_compliance,
};

use crate::backend::{ClipHistEntry, DesktopBackend, validate_safe_path};
use crate::clipboard::{format_clipboard_preview, sha256_hex};

pub fn default_archive_path() -> PathBuf {
    let base = dirs::data_local_dir().unwrap_or_else(std::env::temp_dir);
    base.join("winctl2rust").join("clipboard_history.db")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardJsonArchive {
    pub schema_version: u32,
    pub entries: Vec<ClipboardJsonEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardJsonEntry {
    pub entry_id: u64,
    pub timestamp: String,
    pub format_id: u32,
    pub format: String,
    pub size_bytes: u64,
    pub text_preview: String,
    pub sha256: String,
    pub payload_hex: String,
    #[serde(default)]
    pub source_app: String,
}

pub fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn decode_hex(hex: &str) -> WinctlResult<Vec<u8>> {
    let trimmed = hex.trim();
    if !trimmed.len().is_multiple_of(2) {
        return Err(WinctlError::ParseError(format!(
            "hex payload has odd length {}",
            trimmed.len()
        )));
    }
    let mut out = Vec::with_capacity(trimmed.len() / 2);
    for pair in trimmed.as_bytes().as_chunks::<2>().0 {
        let s = std::str::from_utf8(pair)
            .map_err(|_| WinctlError::ParseError("non-UTF-8 byte in hex payload".to_string()))?;
        let byte = u8::from_str_radix(s, 16).map_err(|_| WinctlError::ParseError(format!("invalid hex byte '{s}'")))?;
        out.push(byte);
    }
    Ok(out)
}

pub struct ClipboardArchive {
    conn: Connection,
}

/// Maximum size (128 MiB) of a clipboard JSON archive read during `import_json`.
pub const MAX_CLIP_IMPORT_JSON_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum raw byte preview prefix attached to `desktop_clip_hist` table rows.
const MAX_ROW_RAW_BYTES_PREVIEW: usize = 4096;

impl ClipboardArchive {
    pub fn open(path: &Path) -> WinctlResult<Self> {
        winctl2rust_core::ensure_no_symlink_components(path, "db_path")?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        winctl2rust_core::ensure_no_symlink_components(path, "db_path")?;
        let conn = Connection::open(path)
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite open '{}': {e}", path.display()))))?;
        Self::init_schema(&conn)?;
        Ok(Self { conn })
    }

    pub fn open_read_only(path: &Path) -> WinctlResult<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags).map_err(|e| {
            WinctlError::Io(std::io::Error::other(format!(
                "sqlite read-only open '{}': {e}",
                path.display()
            )))
        })?;
        Ok(Self { conn })
    }

    pub fn has_entries_table(&self) -> WinctlResult<bool> {
        let exists: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'clipboard_entries')",
                [],
                |row| row.get(0),
            )
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite schema probe: {e}"))))?;
        Ok(exists)
    }

    pub fn open_in_memory() -> WinctlResult<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite in-memory open: {e}"))))?;
        Self::init_schema(&conn)?;
        Ok(Self { conn })
    }

    fn init_schema(conn: &Connection) -> WinctlResult<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            INSERT OR IGNORE INTO schema_meta (key, value) VALUES ('schema_version', '1');

            CREATE TABLE IF NOT EXISTS clipboard_entries (
                entry_id     INTEGER PRIMARY KEY AUTOINCREMENT,
                captured_at  TEXT NOT NULL,
                format_id    INTEGER NOT NULL,
                format_name  TEXT NOT NULL,
                size_bytes   INTEGER NOT NULL,
                text_preview TEXT NOT NULL,
                sha256       TEXT NOT NULL,
                payload      BLOB NOT NULL,
                source_app   TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_clipboard_captured_at ON clipboard_entries(captured_at DESC, entry_id DESC);
            CREATE INDEX IF NOT EXISTS idx_clipboard_sha256 ON clipboard_entries(sha256);",
        )
        .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite schema init: {e}"))))?;
        Ok(())
    }

    pub fn insert_entry(
        &self,
        format_id: u32,
        format_name: &str,
        payload: &[u8],
        source_app: &str,
    ) -> WinctlResult<ClipHistEntry> {
        let captured_at = Utc::now();
        let captured_str = captured_at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
        let sha256 = sha256_hex(payload);
        let (text_preview, _) = format_clipboard_preview(format_id, format_name, payload);
        let size_bytes = payload.len() as u64;

        self.conn
            .execute(
                "INSERT INTO clipboard_entries
                 (captured_at, format_id, format_name, size_bytes, text_preview, sha256, payload, source_app)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    captured_str,
                    i64::from(format_id),
                    format_name,
                    size_bytes as i64,
                    text_preview,
                    sha256,
                    payload,
                    source_app,
                ],
            )
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite insert: {e}"))))?;

        let entry_id = self.conn.last_insert_rowid() as u64;
        Ok(ClipHistEntry {
            entry_id,
            captured_at,
            format_id,
            format_name: format_name.to_string(),
            size_bytes,
            sha256,
            text_preview,
            payload: payload.to_vec(),
            source_app: source_app.to_string(),
        })
    }

    pub fn insert_entry_with_timestamp(
        &self,
        captured_at_rfc3339: Option<&str>,
        format_id: u32,
        format_name: &str,
        payload: &[u8],
        source_app: &str,
    ) -> WinctlResult<ClipHistEntry> {
        let captured_at = captured_at_rfc3339
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);
        let captured_str = captured_at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
        let sha256 = sha256_hex(payload);
        let (text_preview, _) = format_clipboard_preview(format_id, format_name, payload);
        let size_bytes = payload.len() as u64;

        self.conn
            .execute(
                "INSERT INTO clipboard_entries
                 (captured_at, format_id, format_name, size_bytes, text_preview, sha256, payload, source_app)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    captured_str,
                    i64::from(format_id),
                    format_name,
                    size_bytes as i64,
                    text_preview,
                    sha256,
                    payload,
                    source_app,
                ],
            )
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite insert: {e}"))))?;

        let entry_id = self.conn.last_insert_rowid() as u64;
        Ok(ClipHistEntry {
            entry_id,
            captured_at,
            format_id,
            format_name: format_name.to_string(),
            size_bytes,
            sha256,
            text_preview,
            payload: payload.to_vec(),
            source_app: source_app.to_string(),
        })
    }

    pub fn insert_entries_atomic(&self, items: &[(u32, &str, &[u8], &str)]) -> WinctlResult<Vec<ClipHistEntry>> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite begin tx: {e}"))))?;
        let mut inserted = Vec::with_capacity(items.len());
        for &(format_id, format_name, payload, source_app) in items {
            if format_id == 0 {
                return Err(WinctlError::InvalidInput(
                    "clipboard capture item has invalid format_id 0".to_string(),
                ));
            }
            if format_name.trim().is_empty() {
                return Err(WinctlError::InvalidInput(
                    "clipboard capture item has empty format_name".to_string(),
                ));
            }
            let captured_at = Utc::now();
            let captured_str = captured_at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
            let sha256 = sha256_hex(payload);
            let (text_preview, _) = format_clipboard_preview(format_id, format_name, payload);
            let size_bytes = payload.len() as u64;

            tx.execute(
                "INSERT INTO clipboard_entries
                 (captured_at, format_id, format_name, size_bytes, text_preview, sha256, payload, source_app)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    captured_str,
                    i64::from(format_id),
                    format_name,
                    size_bytes as i64,
                    text_preview,
                    sha256,
                    payload,
                    source_app,
                ],
            )
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite atomic insert: {e}"))))?;
            let entry_id = tx.last_insert_rowid() as u64;
            inserted.push(ClipHistEntry {
                entry_id,
                captured_at,
                format_id,
                format_name: format_name.to_string(),
                size_bytes,
                sha256,
                text_preview,
                payload: payload.to_vec(),
                source_app: source_app.to_string(),
            });
        }
        tx.commit()
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite commit tx: {e}"))))?;
        Ok(inserted)
    }

    pub fn delete_entries_atomic(&self, entry_ids: &[u64]) -> WinctlResult<usize> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite begin tx: {e}"))))?;
        let mut removed = 0usize;
        for &entry_id in entry_ids.iter().rev() {
            let entry_id_i64 = i64::try_from(entry_id).map_err(|_| {
                WinctlError::InvalidInput(format!("clipboard history entry_id {entry_id} exceeds i64::MAX"))
            })?;
            removed += tx
                .execute(
                    "DELETE FROM clipboard_entries WHERE entry_id = ?1",
                    params![entry_id_i64],
                )
                .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite delete: {e}"))))?;
        }
        tx.commit()
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite commit tx: {e}"))))?;
        Ok(removed)
    }

    /// Lists clipboard archive entry metadata without materializing full BLOB payloads.
    pub fn list_entry_summaries(&self) -> WinctlResult<Vec<ClipHistEntry>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT entry_id, captured_at, format_id, format_name, size_bytes, text_preview, sha256, source_app
                 FROM clipboard_entries
                 ORDER BY entry_id DESC",
            )
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite prepare: {e}"))))?;

        let rows = stmt
            .query_map([], |row| {
                let entry_id_i: i64 = row.get(0)?;
                let captured_s: String = row.get(1)?;
                let format_id_i: i64 = row.get(2)?;
                let format_name: String = row.get(3)?;
                let size_i: i64 = row.get(4)?;
                let text_preview: String = row.get(5)?;
                let sha256: String = row.get(6)?;
                let source_app: String = row.get(7)?;
                Ok((
                    entry_id_i,
                    captured_s,
                    format_id_i,
                    format_name,
                    size_i,
                    text_preview,
                    sha256,
                    source_app,
                ))
            })
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite query: {e}"))))?;

        let mut out = Vec::new();
        for item in rows {
            let (entry_id_i, captured_s, format_id_i, format_name, size_i, text_preview, sha256, source_app) =
                item.map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite row: {e}"))))?;
            let captured_at = DateTime::parse_from_rfc3339(&captured_s)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
            out.push(ClipHistEntry {
                entry_id: entry_id_i.max(0) as u64,
                captured_at,
                format_id: u32::try_from(format_id_i.clamp(0, i64::from(u32::MAX))).unwrap_or(u32::MAX),
                format_name,
                size_bytes: size_i.max(0) as u64,
                text_preview,
                sha256,
                payload: Vec::new(),
                source_app,
            });
        }
        Ok(out)
    }

    pub fn list_entries(&self) -> WinctlResult<Vec<ClipHistEntry>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT entry_id, captured_at, format_id, format_name, size_bytes, text_preview, sha256, payload, source_app
                 FROM clipboard_entries
                 ORDER BY entry_id DESC",
            )
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite prepare: {e}"))))?;

        let rows = stmt
            .query_map([], |row| {
                let entry_id_i: i64 = row.get(0)?;
                let captured_s: String = row.get(1)?;
                let format_id_i: i64 = row.get(2)?;
                let format_name: String = row.get(3)?;
                let size_i: i64 = row.get(4)?;
                let text_preview: String = row.get(5)?;
                let sha256: String = row.get(6)?;
                let payload: Vec<u8> = row.get(7)?;
                let source_app: String = row.get(8)?;
                Ok((
                    entry_id_i,
                    captured_s,
                    format_id_i,
                    format_name,
                    size_i,
                    text_preview,
                    sha256,
                    payload,
                    source_app,
                ))
            })
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite query: {e}"))))?;

        let mut out = Vec::new();
        for item in rows {
            let (entry_id_i, captured_s, format_id_i, format_name, size_i, text_preview, sha256, payload, source_app) =
                item.map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite row: {e}"))))?;
            let captured_at = DateTime::parse_from_rfc3339(&captured_s)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            out.push(ClipHistEntry {
                entry_id: entry_id_i.max(0) as u64,
                captured_at,
                format_id: u32::try_from(format_id_i.max(0)).unwrap_or(u32::MAX),
                format_name,
                size_bytes: size_i.max(0) as u64,
                sha256,
                text_preview,
                payload,
                source_app,
            });
        }
        Ok(out)
    }

    pub fn get_entry(&self, entry_id: u64) -> WinctlResult<Option<ClipHistEntry>> {
        let entry_id_i64 = i64::try_from(entry_id).map_err(|_| {
            WinctlError::InvalidInput(format!("clipboard history entry_id {entry_id} exceeds i64::MAX"))
        })?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT entry_id, captured_at, format_id, format_name, size_bytes, text_preview, sha256, payload, source_app
                 FROM clipboard_entries
                 WHERE entry_id = ?1",
            )
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite prepare: {e}"))))?;
        let mut rows = stmt
            .query(params![entry_id_i64])
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite query: {e}"))))?;
        if let Some(row) = rows
            .next()
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite next: {e}"))))?
        {
            let entry_id_i: i64 = row
                .get(0)
                .map_err(|e| WinctlError::Io(std::io::Error::other(e.to_string())))?;
            let captured_s: String = row
                .get(1)
                .map_err(|e| WinctlError::Io(std::io::Error::other(e.to_string())))?;
            let format_id_i: i64 = row
                .get(2)
                .map_err(|e| WinctlError::Io(std::io::Error::other(e.to_string())))?;
            let format_name: String = row
                .get(3)
                .map_err(|e| WinctlError::Io(std::io::Error::other(e.to_string())))?;
            let size_i: i64 = row
                .get(4)
                .map_err(|e| WinctlError::Io(std::io::Error::other(e.to_string())))?;
            let text_preview: String = row
                .get(5)
                .map_err(|e| WinctlError::Io(std::io::Error::other(e.to_string())))?;
            let sha256: String = row
                .get(6)
                .map_err(|e| WinctlError::Io(std::io::Error::other(e.to_string())))?;
            let payload: Vec<u8> = row
                .get(7)
                .map_err(|e| WinctlError::Io(std::io::Error::other(e.to_string())))?;
            let source_app: String = row
                .get(8)
                .map_err(|e| WinctlError::Io(std::io::Error::other(e.to_string())))?;
            let captured_at = DateTime::parse_from_rfc3339(&captured_s)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            return Ok(Some(ClipHistEntry {
                entry_id: entry_id_i.max(0) as u64,
                captured_at,
                format_id: u32::try_from(format_id_i.max(0)).unwrap_or(u32::MAX),
                format_name,
                size_bytes: size_i.max(0) as u64,
                sha256,
                text_preview,
                payload,
                source_app,
            }));
        }
        Ok(None)
    }

    pub fn delete_entry(&self, entry_id: u64) -> WinctlResult<bool> {
        let entry_id_i64 = i64::try_from(entry_id).map_err(|_| {
            WinctlError::InvalidInput(format!("clipboard history entry_id {entry_id} exceeds i64::MAX"))
        })?;
        let affected = self
            .conn
            .execute(
                "DELETE FROM clipboard_entries WHERE entry_id = ?1",
                params![entry_id_i64],
            )
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite delete: {e}"))))?;
        Ok(affected > 0)
    }

    pub fn clear(&self) -> WinctlResult<usize> {
        let affected = self
            .conn
            .execute("DELETE FROM clipboard_entries", [])
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite clear: {e}"))))?;
        Ok(affected)
    }

    pub fn export_json(&self) -> WinctlResult<ClipboardJsonArchive> {
        let entries = self.list_entries()?;
        let json_entries = entries
            .into_iter()
            .map(|e| ClipboardJsonEntry {
                entry_id: e.entry_id,
                timestamp: e.captured_at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                format_id: e.format_id,
                format: e.format_name,
                size_bytes: e.size_bytes,
                text_preview: e.text_preview,
                sha256: e.sha256,
                payload_hex: encode_hex_lower(&e.payload),
                source_app: e.source_app,
            })
            .collect();
        Ok(ClipboardJsonArchive {
            schema_version: 1,
            entries: json_entries,
        })
    }

    pub fn import_json(&self, archive: &ClipboardJsonArchive) -> WinctlResult<usize> {
        self.import_json_returning_ids(archive).map(|ids| ids.len())
    }

    pub fn import_json_returning_ids(&self, archive: &ClipboardJsonArchive) -> WinctlResult<Vec<u64>> {
        if archive.schema_version != 1 {
            return Err(WinctlError::ParseError(format!(
                "unsupported clipboard JSON schema_version {} (expected 1)",
                archive.schema_version
            )));
        }

        // Validate and insert one entry at a time inside a single transaction so invalid entries
        // roll back atomically without buffering every decoded BLOB simultaneously in memory.
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite begin tx: {e}"))))?;
        let mut inserted_ids = Vec::with_capacity(archive.entries.len());
        for item in &archive.entries {
            if item.format_id == 0 {
                return Err(WinctlError::ParseError(format!(
                    "clipboard JSON entry {} has invalid format_id 0",
                    item.entry_id
                )));
            }
            if item.format.trim().is_empty() {
                return Err(WinctlError::ParseError(format!(
                    "clipboard JSON entry {} has empty format name",
                    item.entry_id
                )));
            }
            if item.timestamp.trim().is_empty() {
                return Err(WinctlError::ParseError(format!(
                    "clipboard JSON entry {} has empty timestamp",
                    item.entry_id
                )));
            }
            let expected_sha = item.sha256.trim();
            if expected_sha.is_empty() {
                return Err(WinctlError::ParseError(format!(
                    "clipboard JSON entry {} is missing required sha256",
                    item.entry_id
                )));
            }
            let payload = decode_hex(&item.payload_hex)?;
            if item.size_bytes != payload.len() as u64 {
                return Err(WinctlError::ParseError(format!(
                    "clipboard JSON entry {} size_bytes mismatch (declared {}, decoded {})",
                    item.entry_id,
                    item.size_bytes,
                    payload.len()
                )));
            }
            let actual_sha = sha256_hex(&payload);
            if !actual_sha.eq_ignore_ascii_case(expected_sha) {
                return Err(WinctlError::ParseError(format!(
                    "clipboard JSON entry {} SHA-256 mismatch (expected {expected_sha}, got {actual_sha})",
                    item.entry_id
                )));
            }
            let (preview, _) = format_clipboard_preview(item.format_id, &item.format, &payload);
            let text_preview = if item.text_preview.is_empty() {
                preview
            } else {
                item.text_preview.clone()
            };
            tx.execute(
                "INSERT INTO clipboard_entries
                 (captured_at, format_id, format_name, size_bytes, text_preview, sha256, payload, source_app)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    item.timestamp.trim(),
                    i64::from(item.format_id),
                    item.format.trim(),
                    payload.len() as i64,
                    text_preview,
                    actual_sha,
                    payload,
                    item.source_app,
                ],
            )
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite import: {e}"))))?;
            inserted_ids.push(tx.last_insert_rowid() as u64);
        }
        tx.commit()
            .map_err(|e| WinctlError::Io(std::io::Error::other(format!("sqlite commit tx: {e}"))))?;
        Ok(inserted_ids)
    }
}

pub fn clip_hist_table_schema() -> TableSchema {
    TableSchema::new(
        "desktop_clip_hist",
        "Local Clipboard Archive",
        vec![
            ColumnDef::new("entry_id", "Entry ID", ColumnType::Uint).with_width_hint(80),
            ColumnDef::new("captured_at", "Captured At", ColumnType::Timestamp).with_width_hint(180),
            ColumnDef::new("format_id", "Format ID", ColumnType::Uint).with_width_hint(85),
            ColumnDef::new("format_name", "Format", ColumnType::Text).with_width_hint(140),
            ColumnDef::new("size_bytes", "Size", ColumnType::BytesSize).with_width_hint(100),
            ColumnDef::new("sha256", "SHA-256", ColumnType::Text).with_width_hint(220),
            ColumnDef::new("text_preview", "Preview", ColumnType::Text).with_width_hint(260),
            ColumnDef::new("source_app", "Source App", ColumnType::Text).with_width_hint(140),
        ],
    )
}

pub fn clip_hist_entry_to_row(id: u64, e: &ClipHistEntry) -> Row {
    Row::new(
        id,
        vec![
            CellValue::Uint(e.entry_id),
            CellValue::Timestamp(e.captured_at),
            CellValue::Uint(u64::from(e.format_id)),
            CellValue::Text(e.format_name.clone()),
            CellValue::Bytes(e.size_bytes),
            CellValue::Text(e.sha256.clone()),
            CellValue::Text(e.text_preview.clone()),
            CellValue::Text(e.source_app.clone()),
        ],
    )
    .with_raw_bytes(e.payload[..e.payload.len().min(MAX_ROW_RAW_BYTES_PREVIEW)].to_vec())
    .with_detail_json(json!({
        "entry_id": e.entry_id,
        "captured_at": e.captured_at,
        "format_id": e.format_id,
        "format_name": e.format_name,
        "size_bytes": e.size_bytes,
        "sha256": e.sha256,
        "text_preview": e.text_preview,
        "source_app": e.source_app,
    }))
}

pub struct ClipHistTableProvider {
    backend: Arc<dyn DesktopBackend>,
    archive_path_override: Option<PathBuf>,
}

impl ClipHistTableProvider {
    pub fn new(backend: Arc<dyn DesktopBackend>) -> Self {
        Self {
            backend,
            archive_path_override: None,
        }
    }

    pub fn with_archive_path(backend: Arc<dyn DesktopBackend>, path: PathBuf) -> Self {
        Self {
            backend,
            archive_path_override: Some(path),
        }
    }

    fn resolved_db_path(&self) -> PathBuf {
        self.archive_path_override
            .clone()
            .or_else(|| self.backend.default_clip_hist_db_path())
            .unwrap_or_else(default_archive_path)
    }
}

impl TableProvider for ClipHistTableProvider {
    fn tool_id(&self) -> &'static str {
        "desktop_clip_hist"
    }

    fn description(&self) -> &'static str {
        "Browse local SQLite clipboard history archive"
    }

    fn schema(&self) -> TableSchema {
        clip_hist_table_schema()
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn query(&self, req: &TableQuery) -> Result<TableData, TableError> {
        let db_path = self.resolved_db_path();
        if !db_path.exists() {
            return apply_query(&self.schema(), &[], req);
        }
        let archive = ClipboardArchive::open_read_only(&db_path).map_err(|e| TableError::Provider(e.to_string()))?;
        if !archive
            .has_entries_table()
            .map_err(|e| TableError::Provider(e.to_string()))?
        {
            return apply_query(&self.schema(), &[], req);
        }
        let entries = archive
            .list_entry_summaries()
            .map_err(|e| TableError::Provider(e.to_string()))?;
        let rows: Vec<Row> = entries
            .iter()
            .enumerate()
            .map(|(idx, e)| clip_hist_entry_to_row(idx as u64 + 1, e))
            .collect();
        apply_query(&self.schema(), &rows, req)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct ClipHistControlInput {
    operation: String,
    #[serde(default)]
    entry_id: Option<u64>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    db_path: Option<String>,
    #[serde(default)]
    wait_for_update: Option<bool>,
    #[serde(default)]
    timeout_ms: Option<u32>,
}

enum ParsedClipHistOp {
    CaptureCurrent { wait_for_update: bool, timeout_ms: u32 },
    Restore { entry_id: u64 },
    Delete { entry_id: u64 },
    Clear,
    ExportJson { path: String },
    ImportJson { path: String },
}

pub struct ClipHistControlAction {
    backend: Arc<dyn DesktopBackend>,
    archive_path_override: Option<PathBuf>,
    rollback_store: Arc<RollbackStore>,
}

impl ClipHistControlAction {
    pub fn new(backend: Arc<dyn DesktopBackend>) -> Self {
        Self::with_rollback_store(backend, Arc::new(RollbackStore::in_memory()))
    }

    pub fn with_rollback_store(backend: Arc<dyn DesktopBackend>, rollback_store: Arc<RollbackStore>) -> Self {
        Self {
            backend,
            archive_path_override: None,
            rollback_store,
        }
    }

    pub fn with_archive_path(backend: Arc<dyn DesktopBackend>, path: PathBuf) -> Self {
        Self {
            backend,
            archive_path_override: Some(path),
            rollback_store: Arc::new(RollbackStore::in_memory()),
        }
    }

    pub fn rollback_store(&self) -> &Arc<RollbackStore> {
        &self.rollback_store
    }

    fn resolved_db_path(&self, req_db_path: Option<&str>) -> PathBuf {
        req_db_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.archive_path_override.clone())
            .or_else(|| self.backend.default_clip_hist_db_path())
            .unwrap_or_else(default_archive_path)
    }
}

impl ActionCommand for ClipHistControlAction {
    fn command_id(&self) -> &'static str {
        "desktop_clip_hist_control"
    }

    fn description(&self) -> &'static str {
        "Capture, restore, delete, clear, or export/import local SQLite/JSON clipboard history"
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
                    "enum": ["capture_current", "restore", "delete", "clear", "export_json", "import_json"]
                },
                "entry_id": { "type": "integer", "minimum": 1 },
                "path": { "type": "string", "description": "JSON file path for export_json/import_json" },
                "db_path": { "type": "string", "description": "Optional override SQLite archive path" },
                "wait_for_update": { "type": "boolean", "description": "When true during capture_current, listen for WM_CLIPBOARDUPDATE via AddClipboardFormatListener" },
                "timeout_ms": { "type": "integer", "minimum": 0, "maximum": 60000 }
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

        match op {
            "capture_current" | "import_json" => {
                let raw_db_path = snapshot
                    .before_state
                    .get("db_path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        McpToolError::InvalidParams("snapshot missing 'before_state.db_path'".to_string())
                    })?;
                let db_path_str = validate_safe_path(raw_db_path, "db_path").map_err(McpToolError::from)?;
                validate_r4_compliance(op, std::slice::from_ref(&db_path_str)).map_err(McpToolError::from)?;
                let ids: Vec<u64> = snapshot
                    .before_state
                    .get("inserted_entry_ids")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        McpToolError::InvalidParams("snapshot missing 'before_state.inserted_entry_ids'".to_string())
                    })?
                    .iter()
                    .map(|v| {
                        v.as_u64().ok_or_else(|| {
                            McpToolError::InvalidParams("inserted_entry_ids entries must be integers".to_string())
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let db_path = Path::new(&db_path_str);
                if dry_run {
                    return Ok(json!({
                        "dry_run": true,
                        "applied": false,
                        "rolled_back": false,
                        "action": self.command_id(),
                        "snapshot_id": snapshot.snapshot_id,
                        "target": snapshot.target,
                        "plan": {
                            "operation": "delete_inserted_entries",
                            "source_operation": op,
                            "db_path": db_path_str,
                            "db_exists": db_path.exists(),
                            "entry_ids": ids,
                        }
                    }));
                }
                let archive = ClipboardArchive::open(db_path).map_err(McpToolError::from)?;
                let removed = archive.delete_entries_atomic(&ids).map_err(McpToolError::from)?;
                Ok(json!({
                    "dry_run": false,
                    "applied": removed > 0,
                    "rolled_back": true,
                    "action": self.command_id(),
                    "snapshot_id": snapshot.snapshot_id,
                    "target": snapshot.target,
                    "restored": {
                        "operation": "delete_inserted_entries",
                        "source_operation": op,
                        "db_path": db_path_str,
                        "removed_count": removed,
                        "entry_ids": ids,
                    }
                }))
            }
            "delete" => {
                let raw_db_path = snapshot
                    .before_state
                    .get("db_path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        McpToolError::InvalidParams("snapshot missing 'before_state.db_path'".to_string())
                    })?;
                let db_path_str = validate_safe_path(raw_db_path, "db_path").map_err(McpToolError::from)?;
                validate_r4_compliance("delete", std::slice::from_ref(&db_path_str)).map_err(McpToolError::from)?;
                let deleted_entry = snapshot
                    .before_state
                    .get("deleted_entry")
                    .filter(|v| v.is_object())
                    .ok_or_else(|| {
                        McpToolError::InvalidParams("snapshot missing 'before_state.deleted_entry'".to_string())
                    })?;
                if deleted_entry
                    .get("payload_truncated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    return Err(McpToolError::InvalidParams(
                        "deleted clipboard entry payload was truncated (> 64 KiB)".to_string(),
                    ));
                }
                let format_id = deleted_entry
                    .get("format_id")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0)
                    .ok_or_else(|| {
                        McpToolError::InvalidParams("deleted_entry missing valid 'format_id'".to_string())
                    })?;
                let format_name = deleted_entry
                    .get("format_name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| McpToolError::InvalidParams("deleted_entry missing 'format_name'".to_string()))?;
                let payload_hex = deleted_entry
                    .get("payload_hex")
                    .and_then(Value::as_str)
                    .ok_or_else(|| McpToolError::InvalidParams("deleted_entry missing 'payload_hex'".to_string()))?;
                let payload = decode_hex(payload_hex).map_err(McpToolError::from)?;
                let source_app = deleted_entry.get("source_app").and_then(Value::as_str).unwrap_or("");
                let captured_at = deleted_entry.get("captured_at").and_then(Value::as_str);

                if dry_run {
                    return Ok(json!({
                        "dry_run": true,
                        "applied": false,
                        "rolled_back": false,
                        "action": self.command_id(),
                        "snapshot_id": snapshot.snapshot_id,
                        "target": snapshot.target,
                        "plan": {
                            "operation": "reinsert_deleted_entry",
                            "db_path": db_path_str,
                            "format_id": format_id,
                            "format_name": format_name,
                            "size_bytes": payload.len(),
                        }
                    }));
                }

                let archive = ClipboardArchive::open(Path::new(&db_path_str)).map_err(McpToolError::from)?;
                let reinserted = archive
                    .insert_entry_with_timestamp(captured_at, format_id, format_name, &payload, source_app)
                    .map_err(McpToolError::from)?;
                Ok(json!({
                    "dry_run": false,
                    "applied": true,
                    "rolled_back": true,
                    "action": self.command_id(),
                    "snapshot_id": snapshot.snapshot_id,
                    "target": snapshot.target,
                    "restored": {
                        "operation": "reinsert_deleted_entry",
                        "db_path": db_path_str,
                        "entry_id": reinserted.entry_id,
                        "format_id": reinserted.format_id,
                        "size_bytes": reinserted.size_bytes,
                    }
                }))
            }
            "restore" => {
                let prior_formats = snapshot
                    .before_state
                    .get("prior_clipboard_formats")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        McpToolError::InvalidParams(
                            "snapshot missing 'before_state.prior_clipboard_formats' array".to_string(),
                        )
                    })?;
                let mut decoded = Vec::with_capacity(prior_formats.len());
                for fmt in prior_formats {
                    if fmt.get("payload_truncated").and_then(Value::as_bool).unwrap_or(false) {
                        return Err(McpToolError::InvalidParams(
                            "prior clipboard snapshot contains truncated (> 64 KiB) format payload".to_string(),
                        ));
                    }
                    let format_id = fmt
                        .get("format_id")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok())
                        .filter(|&v| v > 0)
                        .ok_or_else(|| {
                            McpToolError::InvalidParams("prior_clipboard_formats missing valid 'format_id'".to_string())
                        })?;
                    let hex = fmt.get("payload_hex").and_then(Value::as_str).ok_or_else(|| {
                        McpToolError::InvalidParams("prior_clipboard_formats missing 'payload_hex'".to_string())
                    })?;
                    let bytes = decode_hex(hex).map_err(McpToolError::from)?;
                    decoded.push((format_id, bytes));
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
                            "operation": if decoded.is_empty() { "clear_clipboard" } else { "restore_prior_clipboard" },
                            "format_count": decoded.len(),
                        }
                    }));
                }
                let res = if decoded.is_empty() {
                    self.backend.clear_clipboard().map_err(McpToolError::from)?
                } else {
                    self.backend
                        .set_clipboard_formats(&decoded)
                        .map_err(McpToolError::from)?
                };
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
            "export_json" => {
                let existed_before = snapshot
                    .before_state
                    .get("existed_before")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if existed_before {
                    return Err(McpToolError::InvalidParams(
                        "cannot restore overwritten pre-existing export_json file".to_string(),
                    ));
                }
                let raw_path = snapshot
                    .before_state
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| McpToolError::InvalidParams("snapshot missing 'before_state.path'".to_string()))?;
                let path = validate_safe_path(raw_path, "path").map_err(McpToolError::from)?;
                validate_r4_compliance("export_json", std::slice::from_ref(&path)).map_err(McpToolError::from)?;
                if dry_run {
                    return Ok(json!({
                        "dry_run": true,
                        "applied": false,
                        "rolled_back": false,
                        "action": self.command_id(),
                        "snapshot_id": snapshot.snapshot_id,
                        "target": snapshot.target,
                        "plan": {
                            "operation": "remove_exported_json",
                            "path": path,
                            "currently_exists": Path::new(&path).exists(),
                        }
                    }));
                }
                winctl2rust_core::ensure_no_symlink_components(Path::new(&path), "path").map_err(McpToolError::from)?;
                let removed = match fs::remove_file(Path::new(&path)) {
                    Ok(()) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    Err(e) => {
                        return Err(McpToolError::ExecutionFailed(format!(
                            "failed removing exported JSON '{path}': {e}"
                        )));
                    }
                };
                Ok(json!({
                    "dry_run": false,
                    "applied": removed,
                    "rolled_back": true,
                    "action": self.command_id(),
                    "snapshot_id": snapshot.snapshot_id,
                    "target": snapshot.target,
                    "restored": {
                        "operation": "remove_exported_json",
                        "path": path,
                        "already_absent": !removed,
                    }
                }))
            }
            other => Err(McpToolError::InvalidParams(format!(
                "desktop_clip_hist_control operation '{other}' does not support automated rollback"
            ))),
        }
    }

    fn execute(&self, args: &Value, dry_run: bool) -> Result<Value, McpToolError> {
        let input: ClipHistControlInput = serde_json::from_value(args.clone())
            .map_err(|e| McpToolError::InvalidParams(format!("invalid desktop_clip_hist_control request: {e}")))?;

        let mut r4_args = Vec::new();
        if let Some(ref p) = input.path {
            r4_args.push(p.clone());
        }
        if let Some(ref db) = input.db_path {
            r4_args.push(db.clone());
        }
        validate_r4_compliance(&input.operation, &r4_args).map_err(McpToolError::from)?;

        let validated_path = match input.path.as_deref() {
            Some(raw_path) => Some(validate_safe_path(raw_path, "path").map_err(McpToolError::from)?),
            None => None,
        };
        let validated_db_path = match input.db_path.as_deref() {
            Some(raw_db) => Some(validate_safe_path(raw_db, "db_path").map_err(McpToolError::from)?),
            None => None,
        };

        let op_norm = input.operation.trim().to_ascii_lowercase();
        let parsed_op = match op_norm.as_str() {
            "capture_current" => {
                const MAX_CLIPBOARD_WAIT_TIMEOUT_MS: u32 = 60_000;
                let timeout_ms = input.timeout_ms.unwrap_or(2000);
                if timeout_ms > MAX_CLIPBOARD_WAIT_TIMEOUT_MS {
                    return Err(McpToolError::from(WinctlError::InvalidInput(format!(
                        "timeout_ms {timeout_ms} exceeds maximum safe bound ({MAX_CLIPBOARD_WAIT_TIMEOUT_MS}ms)"
                    ))));
                }
                ParsedClipHistOp::CaptureCurrent {
                    wait_for_update: input.wait_for_update.unwrap_or(false),
                    timeout_ms,
                }
            }
            "clear" => ParsedClipHistOp::Clear,
            "restore" => {
                let entry_id = input.entry_id.filter(|&v| v > 0).ok_or_else(|| {
                    McpToolError::InvalidParams("operation 'restore' requires positive 'entry_id'".to_string())
                })?;
                ParsedClipHistOp::Restore { entry_id }
            }
            "delete" => {
                let entry_id = input.entry_id.filter(|&v| v > 0).ok_or_else(|| {
                    McpToolError::InvalidParams("operation 'delete' requires positive 'entry_id'".to_string())
                })?;
                ParsedClipHistOp::Delete { entry_id }
            }
            "export_json" => {
                let path = validated_path.clone().ok_or_else(|| {
                    McpToolError::InvalidParams("operation 'export_json' requires 'path'".to_string())
                })?;
                ParsedClipHistOp::ExportJson { path }
            }
            "import_json" => {
                let path = validated_path.clone().ok_or_else(|| {
                    McpToolError::InvalidParams("operation 'import_json' requires 'path'".to_string())
                })?;
                ParsedClipHistOp::ImportJson { path }
            }
            other => {
                return Err(McpToolError::InvalidParams(format!(
                    "unsupported desktop_clip_hist_control operation '{other}'"
                )));
            }
        };

        let db_path = self.resolved_db_path(validated_db_path.as_deref());
        if dry_run {
            let (preview_target, preview_before, preview_hint, preview_restorable) = match &parsed_op {
                ParsedClipHistOp::CaptureCurrent { .. } => (
                    db_path.display().to_string(),
                    json!({
                        "operation": "capture_current",
                        "db_path": db_path,
                        "inserted_entry_ids": [],
                    }),
                    "Delete captured entry_ids via desktop_clip_hist_control(operation='delete') to roll back"
                        .to_string(),
                    true,
                ),
                ParsedClipHistOp::Restore { entry_id } => {
                    let (prior_clipboard, any_truncated) = capture_prior_clipboard_formats(self.backend.as_ref());
                    (
                        format!("entry:{entry_id}"),
                        json!({
                            "operation": "restore",
                            "entry_id": entry_id,
                            "prior_clipboard_formats": prior_clipboard,
                        }),
                        "Restore previous clipboard contents from captured before_state.prior_clipboard_formats"
                            .to_string(),
                        !any_truncated,
                    )
                }
                ParsedClipHistOp::Delete { entry_id } => (
                    format!("entry:{entry_id}"),
                    json!({
                        "operation": "delete",
                        "db_path": db_path,
                        "deleted_entry": Value::Null,
                    }),
                    "Dry-run omits clipboard archive entry contents; execute with dry_run=false to capture a restorable snapshot"
                        .to_string(),
                    false,
                ),
                ParsedClipHistOp::Clear => (
                    db_path.display().to_string(),
                    json!({
                        "operation": "clear",
                        "db_path": db_path,
                    }),
                    "Restore cleared archive entries from a prior export_json backup".to_string(),
                    false,
                ),
                ParsedClipHistOp::ExportJson { path } => {
                    let existed_before = Path::new(path).exists();
                    (
                        path.clone(),
                        json!({
                            "operation": "export_json",
                            "path": path,
                            "existed_before": existed_before,
                        }),
                        format!("Remove exported JSON file '{path}' or restore previous file backup"),
                        !existed_before,
                    )
                }
                ParsedClipHistOp::ImportJson { path } => (
                    db_path.display().to_string(),
                    json!({
                        "operation": "import_json",
                        "db_path": db_path,
                        "source_path": path,
                        "inserted_entry_ids": [],
                    }),
                    "Delete newly imported entry IDs from the clipboard archive".to_string(),
                    true,
                ),
            };
            let preview_snapshot = RollbackSnapshot::new(
                self.command_id(),
                preview_target,
                preview_before,
                preview_hint,
                preview_restorable,
            );
            return Ok(dry_run_preview_with_snapshot(
                self.command_id(),
                "Preview SQLite/JSON archive or clipboard restore operation",
                json!({
                    "operation": op_norm,
                    "db_path": db_path,
                    "entry_id": input.entry_id,
                    "path": validated_path,
                }),
                preview_snapshot,
            ));
        }

        let archive = ClipboardArchive::open(&db_path).map_err(McpToolError::from)?;
        match parsed_op {
            ParsedClipHistOp::CaptureCurrent {
                wait_for_update,
                timeout_ms,
            } => {
                let entry_count_before = archive.list_entries().map(|e| e.len()).unwrap_or(0);
                let captured = if wait_for_update {
                    match self
                        .backend
                        .monitor_clipboard_update(timeout_ms)
                        .map_err(McpToolError::from)?
                    {
                        Some(entry) => vec![entry],
                        None => Vec::new(),
                    }
                } else {
                    self.backend.inspect_clipboard().map_err(McpToolError::from)?
                };
                let batch: Vec<(u32, &str, &[u8], &str)> = captured
                    .iter()
                    .map(|item| (item.format_id, item.format_name.as_str(), item.raw_bytes.as_slice(), ""))
                    .collect();
                let inserted_rows = archive.insert_entries_atomic(&batch).map_err(McpToolError::from)?;
                let mut stored = Vec::with_capacity(inserted_rows.len());
                let mut inserted_ids = Vec::with_capacity(inserted_rows.len());
                for row in inserted_rows {
                    inserted_ids.push(row.entry_id);
                    stored.push(json!({
                        "entry_id": row.entry_id,
                        "format_id": row.format_id,
                        "format_name": row.format_name,
                        "size_bytes": row.size_bytes,
                        "sha256": row.sha256,
                    }));
                }
                let snapshot = RollbackSnapshot::new(
                    self.command_id(),
                    db_path.display().to_string(),
                    json!({
                        "operation": "capture_current",
                        "db_path": db_path,
                        "entry_count_before": entry_count_before,
                        "inserted_entry_ids": inserted_ids,
                    }),
                    "Delete captured entry_ids via desktop_clip_hist_control(operation='delete') to roll back",
                    true,
                );
                record_and_attach_rollback_snapshot(
                    &self.rollback_store,
                    json!({
                        "dry_run": false,
                        "applied": true,
                        "operation": "capture_current",
                        "db_path": db_path,
                        "captured_count": stored.len(),
                        "entries": stored,
                    }),
                    snapshot,
                )
            }
            ParsedClipHistOp::Restore { entry_id } => {
                let entry = archive
                    .get_entry(entry_id)
                    .map_err(McpToolError::from)?
                    .ok_or_else(|| {
                        McpToolError::from(WinctlError::InvalidInput(format!(
                            "clipboard history entry {entry_id} not found"
                        )))
                    })?;
                let (prior_clipboard, any_truncated) = capture_prior_clipboard_formats(self.backend.as_ref());
                let res = self
                    .backend
                    .set_clipboard_payload(entry.format_id, &entry.payload)
                    .map_err(McpToolError::from)?;
                let snapshot = RollbackSnapshot::new(
                    self.command_id(),
                    format!("entry:{entry_id}"),
                    json!({
                        "operation": "restore",
                        "entry_id": entry_id,
                        "prior_clipboard_formats": prior_clipboard,
                    }),
                    "Restore previous clipboard contents from captured before_state or archive entry",
                    !any_truncated,
                );
                record_and_attach_rollback_snapshot(
                    &self.rollback_store,
                    json!({
                        "dry_run": false,
                        "applied": true,
                        "operation": "restore",
                        "entry_id": entry_id,
                        "result": res,
                    }),
                    snapshot,
                )
            }
            ParsedClipHistOp::Delete { entry_id } => {
                let prior_entry = archive.get_entry(entry_id).map_err(McpToolError::from)?;
                let deleted = archive.delete_entry(entry_id).map_err(McpToolError::from)?;
                if !deleted {
                    return Err(McpToolError::from(WinctlError::InvalidInput(format!(
                        "clipboard history entry {entry_id} not found"
                    ))));
                }
                let restorable = prior_entry.as_ref().is_some_and(|e| e.payload.len() <= 65_536);
                let prior_json = prior_entry.as_ref().map(deleted_entry_to_json);
                let snapshot = RollbackSnapshot::new(
                    self.command_id(),
                    format!("entry:{entry_id}"),
                    json!({
                        "operation": "delete",
                        "db_path": db_path,
                        "deleted_entry": prior_json,
                    }),
                    "Re-import deleted clipboard entry from before_state.deleted_entry via desktop_clip_hist_control(operation='import_json')",
                    restorable,
                );
                record_and_attach_rollback_snapshot(
                    &self.rollback_store,
                    json!({
                        "dry_run": false,
                        "applied": true,
                        "operation": "delete",
                        "entry_id": entry_id,
                        "deleted": true,
                    }),
                    snapshot,
                )
            }
            ParsedClipHistOp::Clear => {
                let prior_entries: Vec<Value> = archive
                    .list_entries()
                    .unwrap_or_default()
                    .into_iter()
                    .take(256)
                    .map(|e| {
                        json!({
                            "entry_id": e.entry_id,
                            "format_id": e.format_id,
                            "format_name": e.format_name,
                            "size_bytes": e.size_bytes,
                            "sha256": e.sha256,
                            "text_preview": e.text_preview,
                        })
                    })
                    .collect();
                let removed = archive.clear().map_err(McpToolError::from)?;
                let snapshot = RollbackSnapshot::new(
                    self.command_id(),
                    db_path.display().to_string(),
                    json!({
                        "operation": "clear",
                        "db_path": db_path,
                        "removed_count": removed,
                        "entries_before_summary": prior_entries,
                    }),
                    "Restore cleared archive entries from a prior export_json backup via desktop_clip_hist_control(operation='import_json')",
                    false,
                );
                record_and_attach_rollback_snapshot(
                    &self.rollback_store,
                    json!({
                        "dry_run": false,
                        "applied": true,
                        "operation": "clear",
                        "removed_count": removed,
                    }),
                    snapshot,
                )
            }
            ParsedClipHistOp::ExportJson { path: path_str } => {
                let out_path = Path::new(&path_str);
                winctl2rust_core::ensure_no_symlink_components(out_path, "path").map_err(McpToolError::from)?;
                let existed_before = fs::symlink_metadata(out_path).is_ok();
                let prior_len = fs::symlink_metadata(out_path).ok().map(|m| m.len());
                let json_archive = archive.export_json().map_err(McpToolError::from)?;
                let body = serde_json::to_string_pretty(&json_archive)
                    .map_err(|e| McpToolError::ExecutionFailed(e.to_string()))?;
                winctl2rust_core::write_bytes_atomic_no_symlink(out_path, body.as_bytes(), "path")
                    .map_err(McpToolError::from)?;
                let snapshot = RollbackSnapshot::new(
                    self.command_id(),
                    path_str.clone(),
                    json!({
                        "operation": "export_json",
                        "path": path_str,
                        "existed_before": existed_before,
                        "prior_size_bytes": prior_len,
                    }),
                    format!("Remove exported JSON file '{path_str}' or restore previous file backup"),
                    !existed_before,
                );
                record_and_attach_rollback_snapshot(
                    &self.rollback_store,
                    json!({
                        "dry_run": false,
                        "applied": true,
                        "operation": "export_json",
                        "path": path_str,
                        "entry_count": json_archive.entries.len(),
                    }),
                    snapshot,
                )
            }
            ParsedClipHistOp::ImportJson { path: path_str } => {
                let entry_count_before = archive.list_entry_summaries().map(|e| e.len()).unwrap_or(0);
                let import_path = Path::new(&path_str);
                winctl2rust_core::ensure_no_symlink_components(import_path, "path").map_err(McpToolError::from)?;
                let meta = fs::symlink_metadata(import_path)
                    .map_err(|e| McpToolError::ExecutionFailed(format!("failed to stat '{path_str}': {e}")))?;
                if !meta.file_type().is_file() || meta.len() > MAX_CLIP_IMPORT_JSON_BYTES {
                    return Err(McpToolError::InvalidParams(format!(
                        "import JSON '{path_str}' must be a regular file <= {MAX_CLIP_IMPORT_JSON_BYTES} bytes"
                    )));
                }
                let file = fs::File::open(import_path)
                    .map_err(|e| McpToolError::ExecutionFailed(format!("failed to open '{path_str}': {e}")))?;
                let opened_meta = file
                    .metadata()
                    .map_err(|e| McpToolError::ExecutionFailed(format!("failed to stat '{path_str}': {e}")))?;
                if opened_meta.file_type().is_symlink()
                    || !opened_meta.file_type().is_file()
                    || opened_meta.len() > MAX_CLIP_IMPORT_JSON_BYTES
                {
                    return Err(McpToolError::InvalidParams(format!(
                        "import JSON '{path_str}' must be a regular file <= {MAX_CLIP_IMPORT_JSON_BYTES} bytes"
                    )));
                }
                let mut raw_bytes = Vec::new();
                file.take(MAX_CLIP_IMPORT_JSON_BYTES.saturating_add(1))
                    .read_to_end(&mut raw_bytes)
                    .map_err(|e| McpToolError::ExecutionFailed(format!("failed to read '{path_str}': {e}")))?;
                if (raw_bytes.len() as u64) > MAX_CLIP_IMPORT_JSON_BYTES {
                    return Err(McpToolError::InvalidParams(format!(
                        "import JSON '{path_str}' exceeds {MAX_CLIP_IMPORT_JSON_BYTES} byte limit"
                    )));
                }
                let raw = String::from_utf8(raw_bytes).map_err(|e| {
                    McpToolError::InvalidParams(format!("import JSON '{path_str}' is not valid UTF-8: {e}"))
                })?;
                let parsed: ClipboardJsonArchive = serde_json::from_str(&raw)
                    .map_err(|e| McpToolError::from(WinctlError::ParseError(format!("invalid clipboard JSON: {e}"))))?;
                let inserted_ids = archive.import_json_returning_ids(&parsed).map_err(McpToolError::from)?;
                let imported = inserted_ids.len();
                let snapshot = RollbackSnapshot::new(
                    self.command_id(),
                    db_path.display().to_string(),
                    json!({
                        "operation": "import_json",
                        "db_path": db_path,
                        "source_path": path_str,
                        "entry_count_before": entry_count_before,
                        "imported_count": imported,
                        "inserted_entry_ids": inserted_ids,
                    }),
                    "Delete newly imported entry IDs from the clipboard archive via desktop_clip_hist_control(operation='delete')",
                    true,
                );
                record_and_attach_rollback_snapshot(
                    &self.rollback_store,
                    json!({
                        "dry_run": false,
                        "applied": true,
                        "operation": "import_json",
                        "path": path_str,
                        "imported_count": imported,
                    }),
                    snapshot,
                )
            }
        }
    }
}

fn capture_prior_clipboard_formats(backend: &dyn DesktopBackend) -> (Vec<Value>, bool) {
    let mut any_truncated = false;
    let list = backend
        .inspect_clipboard()
        .unwrap_or_default()
        .into_iter()
        .map(|c| {
            let payload_hex = if c.raw_bytes.len() <= 65_536 {
                Some(encode_hex_lower(&c.raw_bytes))
            } else {
                any_truncated = true;
                None
            };
            json!({
                "format_id": c.format_id,
                "format_name": c.format_name,
                "size_bytes": c.size_bytes,
                "sha256": c.sha256,
                "text_preview": c.text_preview,
                "payload_hex": payload_hex,
                "payload_truncated": payload_hex.is_none(),
            })
        })
        .collect();
    (list, any_truncated)
}

fn deleted_entry_to_json(e: &ClipHistEntry) -> Value {
    let payload_hex = if e.payload.len() <= 65_536 {
        Some(encode_hex_lower(&e.payload))
    } else {
        None
    };
    json!({
        "entry_id": e.entry_id,
        "captured_at": e.captured_at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
        "format_id": e.format_id,
        "format_name": e.format_name,
        "size_bytes": e.size_bytes,
        "sha256": e.sha256,
        "text_preview": e.text_preview,
        "source_app": e.source_app,
        "payload_hex": payload_hex,
        "payload_truncated": payload_hex.is_none(),
    })
}

#[cfg(test)]
mod security_tests {
    use super::*;

    #[test]
    fn clip_hist_export_rejects_oversized_import_and_symlink_targets() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("clip.db");
        let backend = Arc::new(crate::backend::MockDesktopBackend::with_sample_data());
        let cmd = ClipHistControlAction::with_archive_path(backend, db_path);

        let big = dir.path().join("big.json");
        let f = fs::File::create(&big).unwrap();
        f.set_len(MAX_CLIP_IMPORT_JSON_BYTES + 1).unwrap();
        drop(f);
        let err = cmd
            .execute(
                &json!({
                    "operation": "import_json",
                    "path": big.to_string_lossy(),
                    "confirm_destructive": true,
                }),
                false,
            )
            .unwrap_err();
        assert!(matches!(err, McpToolError::InvalidParams(_)), "unexpected err: {err:?}");

        #[cfg(unix)]
        {
            let real = dir.path().join("real.json");
            fs::write(&real, b"keep").unwrap();
            let link = dir.path().join("link.json");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let err = cmd
                .execute(
                    &json!({
                        "operation": "export_json",
                        "path": link.to_string_lossy(),
                        "confirm_destructive": true,
                    }),
                    false,
                )
                .unwrap_err();
            assert!(matches!(err, McpToolError::PolicyDenied(_)), "unexpected err: {err:?}");
            assert_eq!(fs::read(&real).unwrap(), b"keep");
        }
    }
}
