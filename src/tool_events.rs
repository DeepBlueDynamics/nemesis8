//! Tool-call events for the fleet feed — WHO called WHAT with WHICH params.
//!
//! Agents' session transcripts (the JSONL most providers write) carry every
//! `tool_use` block: tool name + full arguments. This tailer follows each
//! running container's resolved session file (the same container→session
//! correlation the fleet's tok/s uses) and synthesizes a `tool_call` event
//! per invocation into the normal event pipeline — ring, lume store, SSE —
//! so the dashboard/kind-filter/search treat them like any other event.
//!
//! Host-side only: no container or monitor changes, works for sessions that
//! are already running.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// How much of a fresh file to replay on first sight, so the feed seeds with
/// RECENT calls instead of starting empty (or flooding with megabytes).
const SEED_BYTES: u64 = 64 * 1024;
/// Argument preview cap in the summary line.
const ARGS_PREVIEW: usize = 220;
/// Full-arguments cap stored on the event (raw JSON string).
const ARGS_FULL_CAP: usize = 4_000;

#[derive(Default)]
pub struct ToolCallTailer {
    offsets: HashMap<PathBuf, u64>,
}

impl ToolCallTailer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Tail newly-appended lines of `session_path`, returning one synthesized
    /// `tool_call` event per tool invocation, parsed with the provider's
    /// declared `dialect` engine, attributed to `agent_id`.
    pub fn poll(
        &mut self,
        session_path: &Path,
        dialect: &str,
        agent_id: &str,
    ) -> Vec<serde_json::Value> {
        let Ok(meta) = std::fs::metadata(session_path) else {
            return Vec::new();
        };
        let size = meta.len();
        let start = match self.offsets.get(session_path).copied() {
            Some(prev) if prev <= size => prev,
            // First sight (or truncation): seed from the recent tail only.
            _ => size.saturating_sub(SEED_BYTES),
        };
        self.offsets.insert(session_path.to_path_buf(), size);
        if size <= start {
            return Vec::new();
        }
        let Ok(chunk) = read_range(session_path, start, size) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        for line in chunk.lines() {
            // If we started mid-file the first line may be partial — a failed
            // JSON parse just skips it.
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                continue;
            };
            extract_tool_calls(&v, dialect, agent_id, &mut out);
        }
        out
    }
}

/// Pull tool calls out of one transcript line using the provider's declared
/// `dialect` engine (selected by FORMAT, from hooks.tool_dialect): `anthropic`
/// (tool_use content), `openai` (tool_calls[]), `omp` (assistant `message`
/// content[] `toolCall` items — the shared omp/pi session format), `codex`
/// (response_item function_call/custom_tool_call), `antigravity`
/// (PLANNER_RESPONSE lines' tool_calls[], reached via tool_transcript_path
/// since agy's own .db is protobuf). Sqlite stores (opencode/hermes) go through
/// SqliteToolTailer instead. Adding a
/// provider that shares a format is pure TOML; a genuinely new format is the
/// only case that needs a new engine here.
fn extract_tool_calls(
    v: &serde_json::Value,
    dialect: &str,
    agent_id: &str,
    out: &mut Vec<serde_json::Value>,
) {
    let ts = v
        .get("timestamp")
        .or_else(|| v.get("created_at")) // antigravity brain transcript
        .and_then(|t| t.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp() as u64)
        .unwrap_or(0);

    match dialect {
        // ── anthropic: assistant message with `tool_use` content blocks
        //    (structured `input`). claude, qwen, gemini-family. ──
        "anthropic" => {
            if v.get("type").and_then(|t| t.as_str()) != Some("assistant") {
                return;
            }
            if let Some(items) = v
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for item in items {
                    if item.get("type").and_then(|t| t.as_str()) != Some("tool_use") {
                        continue;
                    }
                    if let Some(name) = item.get("name").and_then(|n| n.as_str()) {
                        out.push(tool_call_event(agent_id, ts, name, &args_of(item)));
                    }
                }
            }
        }
        // ── openai: a `tool_calls` array (name + arguments string), on the
        //    line or under `message`. grok. ──
        "openai" => {
            for holder in [Some(v), v.get("message")].into_iter().flatten() {
                if let Some(calls) = holder.get("tool_calls").and_then(|c| c.as_array()) {
                    for c in calls {
                        if let Some(name) = c.get("name").and_then(|n| n.as_str()) {
                            out.push(tool_call_event(agent_id, ts, name, &args_of(c)));
                        }
                    }
                }
            }
        }
        // ── omp / pi (shared DeepBlue agent session format): a `message` line
        //    whose assistant `content[]` carries `toolCall` items (`name` +
        //    `arguments` object), mixed in with thinking/text blocks. ──
        "omp" => {
            let msg = v.get("message");
            if v.get("type").and_then(|t| t.as_str()) != Some("message")
                || msg.and_then(|m| m.get("role")).and_then(|r| r.as_str()) != Some("assistant")
            {
                return;
            }
            if let Some(items) = msg
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for item in items {
                    if item.get("type").and_then(|t| t.as_str()) != Some("toolCall") {
                        continue;
                    }
                    if let Some(name) = item.get("name").and_then(|n| n.as_str()) {
                        out.push(tool_call_event(agent_id, ts, name, &args_of(item)));
                    }
                }
            }
        }
        // ── codex: response_item whose payload is a function_call (`arguments`
        //    string) or custom_tool_call/local_shell_call (`input`). The
        //    custom_tool_call form is the exec/shell majority. codex, sakana. ──
        "codex" => {
            if v.get("type").and_then(|t| t.as_str()) != Some("response_item") {
                return;
            }
            if let Some(p) = v.get("payload") {
                let is_call = matches!(
                    p.get("type").and_then(|t| t.as_str()),
                    Some("function_call") | Some("custom_tool_call") | Some("local_shell_call")
                );
                if is_call {
                    if let Some(name) = p.get("name").and_then(|n| n.as_str()) {
                        out.push(tool_call_event(agent_id, ts, name, &args_of(p)));
                    }
                }
            }
        }
        // ── antigravity brain transcript (Antigravity CLI ≥1.3): tool calls
        //    ride on `PLANNER_RESPONSE` lines under a `tool_calls` array, each
        //    `{ name, args }`. `name` is the native tool (view_file,
        //    run_command, …) except `call_mcp_tool`, where the real tool is
        //    `args.ToolName` and the server `args.ServerName` — both stored as
        //    JSON-quoted strings, so strip the embedded quotes. The whole `args`
        //    object (toolSummary, the MCP Arguments, paths) rides along as the
        //    searchable args blob. GENERIC/USER_INPUT turns are not calls. ──
        "antigravity" => {
            if v.get("type").and_then(|t| t.as_str()) != Some("PLANNER_RESPONSE") {
                return;
            }
            let Some(calls) = v.get("tool_calls").and_then(|c| c.as_array()) else {
                return;
            };
            for c in calls {
                let Some(raw) = c.get("name").and_then(|n| n.as_str()) else {
                    continue;
                };
                let args = c.get("args");
                let name = if raw == "call_mcp_tool" {
                    args.and_then(|a| a.get("ToolName"))
                        .and_then(|n| n.as_str())
                        .map(|s| s.trim_matches('"').to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| raw.to_string())
                } else {
                    raw.to_string()
                };
                let args_json = args
                    .map(|a| serde_json::to_string(a).unwrap_or_default())
                    .unwrap_or_default();
                out.push(tool_call_event(agent_id, ts, &name, &args_json));
            }
        }
        _ => {}
    }
}

/// Provider → JSONL tool-call dialect engine, from the declared `tool_dialect`.
/// Empty when the provider has no JSONL tool parsing (sqlite, or unmapped).
pub fn tool_dialect(provider: &str) -> Option<&'static str> {
    use std::sync::OnceLock;
    static MAP: OnceLock<HashMap<String, String>> = OnceLock::new();
    let map = MAP.get_or_init(|| {
        crate::provider_registry::ProviderRegistry::load()
            .all()
            .filter(|d| !d.provider.hooks.tool_dialect.is_empty())
            .map(|d| (d.provider.name.clone(), d.provider.hooks.tool_dialect.clone()))
            .collect()
    });
    map.get(provider).map(|s| match s.as_str() {
        "anthropic" => "anthropic",
        "openai" => "openai",
        "antigravity" => "antigravity",
        "omp" => "omp",
        _ => "codex",
    })
}


/// Provider → sqlite tool-call reader dialect (opencode / hermes), from the
/// same `session_db_reader` the session listing declares. Some(reader) means
/// this provider's tool calls come from the sqlite `SqliteToolTailer`, not the
/// JSONL `ToolCallTailer`.
pub fn sqlite_tool_reader(provider: &str) -> Option<&'static str> {
    use std::sync::OnceLock;
    static MAP: OnceLock<HashMap<String, String>> = OnceLock::new();
    let map = MAP.get_or_init(|| {
        crate::provider_registry::ProviderRegistry::load()
            .all()
            .filter(|d| !d.provider.hooks.session_db_reader.is_empty())
            .map(|d| (d.provider.name.clone(), d.provider.hooks.session_db_reader.clone()))
            .collect()
    });
    map.get(provider).map(|s| match s.as_str() {
        "hermes" => "hermes",
        _ => "opencode",
    })
}

/// Resolve the path the tailer should poll for a session: the provider's
/// declared `tool_transcript` (relative to the session file's dir, `{id}`
/// substituted) when set, else the session file itself. Registry-driven — no
/// provider layouts live in this file.
pub fn tool_transcript_path(provider: &str, session_path: &Path, session_id: &str) -> PathBuf {
    use std::sync::OnceLock;
    static MAP: OnceLock<HashMap<String, String>> = OnceLock::new();
    let map = MAP.get_or_init(|| {
        crate::provider_registry::ProviderRegistry::load()
            .all()
            .filter(|d| !d.provider.hooks.tool_transcript.is_empty())
            .map(|d| (d.provider.name.clone(), d.provider.hooks.tool_transcript.clone()))
            .collect()
    });
    match map.get(provider) {
        Some(tmpl) => session_path
            .parent()
            .map(|dir| dir.join(tmpl.replace("{id}", session_id)))
            .unwrap_or_else(|| session_path.to_path_buf()),
        None => session_path.to_path_buf(),
    }
}

/// Best-effort args JSON string from a tool-call node, whichever field it uses:
/// `arguments` (already a string — codex/grok), `input` (object or string —
/// claude/custom_tool_call), else a serialized fallback. Never panics.
fn args_of(node: &serde_json::Value) -> String {
    for key in ["arguments", "input", "args", "params"] {
        if let Some(val) = node.get(key) {
            return match val.as_str() {
                Some(s) => s.to_string(),
                None => serde_json::to_string(val).unwrap_or_default(),
            };
        }
    }
    "{}".to_string()
}

/// Tool-call tailer for providers whose transcript is a SHARED sqlite db
/// (OpenCode `part` or `session_part`, Hermes `messages`) rather than an appendable JSONL file.
/// Polls by rowid cursor per (db, table, session), so it only reads NEW rows. Opens
/// read-only each poll (cheap; sees WAL writes on the real host path).
#[derive(Default)]
pub struct SqliteToolTailer {
    cursors: HashMap<(PathBuf, &'static str, String), i64>,
}

/// How many trailing rows to seed on first sight of a session (recent tail,
/// not the whole history).
const SQLITE_SEED_ROWS: i64 = 200;

impl SqliteToolTailer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Emit `tool_call` events for `session_id` in `db_path`, using the
    /// provider's declared `session_db_reader` dialect. Empty on unknown
    /// reader, unopenable db, or no new rows.
    pub fn poll(
        &mut self,
        db_path: &Path,
        reader: &str,
        session_id: &str,
        agent_id: &str,
    ) -> Vec<serde_json::Value> {
        let conn = match rusqlite::Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        let tables: &[(&str, &str, &str)] = match reader {
            "opencode" => &[
                ("session_part", "time_created", "data"),
                ("part", "time_created", "data"),
            ],
            "hermes" => &[("messages", "timestamp", "tool_calls")],
            _ => return Vec::new(),
        };
        let mut events = Vec::new();
        for &columns in tables {
            if crate::session::sqlite_has_table(&conn, columns.0).unwrap_or(false) {
                events.extend(self.poll_table(&conn, db_path, reader, session_id, agent_id, columns));
            }
        }
        events
    }

    fn poll_table(
        &mut self,
        conn: &rusqlite::Connection,
        db_path: &Path,
        reader: &str,
        session_id: &str,
        agent_id: &str,
        (table, time_col, payload_col): (&'static str, &str, &str),
    ) -> Vec<serde_json::Value> {
        let key = (db_path.to_path_buf(), table, session_id.to_string());
        let start = match self.cursors.get(&key).copied() {
            Some(c) => c,
            None => {
                // First sight: seed from the recent tail (max rowid − N).
                let max: i64 = conn
                    .query_row(
                        &format!("SELECT COALESCE(MAX(rowid),0) FROM {table} WHERE session_id=?1"),
                        [session_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                (max - SQLITE_SEED_ROWS).max(0)
            }
        };

        let sql = format!(
            "SELECT rowid, {time_col}, {payload_col} FROM {table} \
             WHERE session_id=?1 AND rowid>?2 ORDER BY rowid LIMIT 500"
        );
        let mut stmt = match conn.prepare(&sql) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map(rusqlite::params![session_id, start], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<f64>>(1).unwrap_or(None),
                r.get::<_, Option<String>>(2).unwrap_or(None),
            ))
        });
        let Ok(rows) = rows else { return Vec::new() };

        let mut out = Vec::new();
        let mut newest = start;
        for (rowid, time, payload) in rows.flatten() {
            newest = newest.max(rowid);
            // Hermes stores fractional Unix seconds; OpenCode stores milliseconds.
            let ts = time.map(|t| {
                let seconds = if reader == "hermes" { t } else { t / 1000.0 };
                seconds.max(0.0) as u64
            }).unwrap_or(0);
            let Some(payload) = payload else { continue };
            match reader {
                // opencode: `data` is one part; emit only type==tool.
                "opencode" => {
                    if let Ok(j) = serde_json::from_str::<serde_json::Value>(&payload) {
                        if j.get("type").and_then(|t| t.as_str()) == Some("tool") {
                            let name = j.get("tool").and_then(|t| t.as_str())
                                .or_else(|| j.get("name").and_then(|t| t.as_str()))
                                .unwrap_or("tool");
                            let args = j
                                .get("state")
                                .and_then(|s| s.get("input"))
                                .map(|i| serde_json::to_string(i).unwrap_or_default())
                                .unwrap_or_else(|| args_of(&j));
                            out.push(tool_call_event(agent_id, ts, name, &args));
                        }
                    }
                }
                // hermes: `tool_calls` is an OpenAI-style array of {name, arguments}.
                "hermes" => {
                    if let Ok(calls) = serde_json::from_str::<serde_json::Value>(&payload) {
                        if let Some(arr) = calls.as_array() {
                            for c in arr {
                                let name = c
                                    .get("name")
                                    .or_else(|| c.get("function").and_then(|f| f.get("name")))
                                    .and_then(|n| n.as_str());
                                if let Some(name) = name {
                                    out.push(tool_call_event(agent_id, ts, name, &args_of(c.get("function").unwrap_or(c))));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        self.cursors.insert(key, newest);
        out
    }
}

fn tool_call_event(agent_id: &str, ts: u64, name: &str, args_json: &str) -> serde_json::Value {
    let preview = truncate_chars(args_json, ARGS_PREVIEW);
    serde_json::json!({
        "kind": "tool_call",
        "agent_id": agent_id,
        "ts": ts,
        "tool": name,
        "summary": format!("{name} {preview}"),
        "args": truncate_chars(args_json, ARGS_FULL_CAP),
    })
}

fn truncate_chars(s: &str, cap: usize) -> String {
    if s.chars().count() <= cap {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(cap).collect();
        t.push('…');
        t
    }
}

fn read_range(path: &Path, start: u64, end: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; (end - start) as usize];
    f.read_exact(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Newest regular file (by modified time) under any of `dirs`, searched
/// recursively down to `max_depth` directory levels. Used in-container to find
/// the agent's own active transcript: the file it is currently appending to is
/// the most recently modified one in its provider's session dirs. The walk is
/// bounded (depth and a visited-entry cap) so a pathological tree can't wander.
/// `None` when no readable file is found.
pub fn newest_file(dirs: &[PathBuf], max_depth: usize) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    let mut stack: Vec<(PathBuf, usize)> = dirs.iter().map(|d| (d.clone(), 0usize)).collect();
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if visited > 20_000 {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                if depth < max_depth {
                    stack.push((entry.path(), depth + 1));
                }
            } else if ft.is_file() {
                if let Ok(m) = entry.metadata().and_then(|md| md.modified()) {
                    if best.as_ref().map_or(true, |(bt, _)| m > *bt) {
                        best = Some((m, entry.path()));
                    }
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn sqlite_hermes_seconds_and_nested_arguments_preserve_opencode_milliseconds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE messages (session_id TEXT, timestamp REAL, tool_calls TEXT);
             CREATE TABLE part (session_id TEXT, time_created INTEGER, data TEXT);"
        ).unwrap();
        let payload = serde_json::json!([{"type": "function", "function": {
            "name": "nemesis8_agent_list", "arguments": "{\"limit\":5}"
        }}]).to_string();
        conn.execute("INSERT INTO messages VALUES (?1, ?2, ?3)",
            rusqlite::params!["hermes-session", 1789474947.9173393_f64, payload]).unwrap();
        conn.execute("INSERT INTO part VALUES (?1, ?2, ?3)", rusqlite::params![
            "opencode-session", 1789474947917_i64,
            r#"{"type":"tool","tool":"read","state":{"input":{"path":"example"}}}"#
        ]).unwrap();
        let mut tailer = SqliteToolTailer::new();
        let hermes = tailer.poll(&path, "hermes", "hermes-session", "agent");
        assert_eq!(hermes.len(), 1);
        assert_eq!(hermes[0]["ts"], 1789474947_u64);
        assert_eq!(hermes[0]["tool"], "nemesis8_agent_list");
        assert_eq!(hermes[0]["args"], "{\"limit\":5}");
        assert!(tailer.poll(&path, "hermes", "hermes-session", "agent").is_empty());
        let opencode = tailer.poll(&path, "opencode", "opencode-session", "agent");
        assert_eq!(opencode.len(), 1);
        assert_eq!(opencode[0]["ts"], 1789474947_u64);
        assert_eq!(opencode[0]["tool"], "read");
    }

    #[test]
    fn sqlite_opencode2_tools_and_legacy_parts_have_independent_cursors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"CREATE TABLE session_part (message_id TEXT, ordinal INTEGER, session_id TEXT,
                                          time_created INTEGER, data TEXT, PRIMARY KEY(message_id, ordinal));
               INSERT INTO session_part VALUES ('msg', 0, 'ses', 1789474947917,
                   '{"type":"tool","name":"glob","state":{"input":{"pattern":"*.rs"}}}');"#,
        ).unwrap();

        let mut tailer = SqliteToolTailer::new();
        let fresh = tailer.poll(&path, "opencode", "ses", "agent");
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0]["tool"], "glob");
        assert_eq!(fresh[0]["args"], r#"{"pattern":"*.rs"}"#);
        assert_eq!(fresh[0]["ts"], 1789474947_u64);

        conn.execute_batch(
            r#"CREATE TABLE part (session_id TEXT, time_created INTEGER, data TEXT);
               INSERT INTO part VALUES ('ses', 1789474947917,
                   '{"type":"tool","tool":"read","input":{"path":"example"}}');
               INSERT INTO session_part VALUES ('msg', 1, 'ses', 1789474948917,
                   '{"type":"tool","name":"write"}');"#,
        ).unwrap();
        let upgraded = tailer.poll(&path, "opencode", "ses", "agent");
        assert_eq!(upgraded.len(), 2);
        assert_eq!(upgraded[0]["tool"], "write");
        assert_eq!(upgraded[1]["tool"], "read");
        assert_eq!(upgraded[1]["args"], r#"{"path":"example"}"#);
        assert!(tailer.poll(&path, "opencode", "ses", "agent").is_empty());
    }

    fn assistant_line(ts: &str, tool: &str, args: &str) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","message":{{"role":"assistant","content":[{{"type":"tool_use","id":"t1","name":"{tool}","input":{args}}}]}}}}"#
        )
    }

    #[test]
    fn emits_tool_calls_with_name_args_and_attribution() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("session.jsonl");
        std::fs::write(&p, "").unwrap();

        let mut tailer = ToolCallTailer::new();
        // First poll on the empty file: seeds offsets, emits nothing.
        assert!(tailer.poll(&p, "anthropic", "n8-noble-otter").is_empty());

        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        writeln!(
            f,
            "{}",
            assistant_line(
                "2026-07-07T14:00:00Z",
                "mcp__hyperia__terminal_run",
                r#"{"command":"ls -la","pane":"abc"}"#
            )
        )
        .unwrap();
        drop(f);

        let events = tailer.poll(&p, "anthropic", "n8-noble-otter");
        assert_eq!(events.len(), 1);
        let e = &events[0];
        assert_eq!(e["kind"], "tool_call");
        assert_eq!(e["agent_id"], "n8-noble-otter");
        assert_eq!(e["tool"], "mcp__hyperia__terminal_run");
        assert!(e["summary"].as_str().unwrap().contains("ls -la"));
        assert!(e["args"].as_str().unwrap().contains("\"pane\":\"abc\""));
        assert!(e["ts"].as_u64().unwrap() > 0);

        // No re-emission on an unchanged file.
        assert!(tailer.poll(&p, "anthropic", "n8-noble-otter").is_empty());
    }

    #[test]
    fn parses_codex_rollout_function_calls() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("rollout.jsonl");
        std::fs::write(&p, "").unwrap();
        let mut tailer = ToolCallTailer::new();
        tailer.poll(&p, "codex", "n8-keen-crow");

        let line = r#"{"timestamp":"2026-07-07T20:32:43.040Z","type":"response_item","payload":{"type":"function_call","id":"fc_1","name":"exec_command","arguments":"{\"cmd\":\"sed -n '1,260p' PLAN.md\",\"workdir\":\"/workspace\"}","call_id":"call_x"}}"#;
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        writeln!(f, "{line}").unwrap();
        drop(f);

        let events = tailer.poll(&p, "codex", "n8-keen-crow");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["tool"], "exec_command");
        assert_eq!(events[0]["agent_id"], "n8-keen-crow");
        assert!(events[0]["summary"].as_str().unwrap().contains("PLAN.md"));
        assert!(events[0]["ts"].as_u64().unwrap() > 0);
    }

    #[test]
    fn parses_grok_openai_tool_calls_array() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("chat_history.jsonl");
        std::fs::write(&p, "").unwrap();
        let mut tailer = ToolCallTailer::new();
        tailer.poll(&p, "openai", "n8-spry-wren");
        // grok: assistant line with a tool_calls array, arguments = JSON string
        let line = r#"{"type":"assistant","content":"scanning","tool_calls":[{"id":"call-1","name":"read_file","arguments":"{\"target_file\":\"/workspace/x.rs\"}"},{"id":"call-2","name":"enter_plan_mode","arguments":"{}"}]}"#;
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        writeln!(f, "{line}").unwrap();
        drop(f);
        let events = tailer.poll(&p, "openai", "n8-spry-wren");
        assert_eq!(events.len(), 2, "both grok tool_calls captured");
        assert_eq!(events[0]["tool"], "read_file");
        assert!(events[0]["args"].as_str().unwrap().contains("/workspace/x.rs"));
        assert_eq!(events[1]["tool"], "enter_plan_mode");
    }

    #[test]
    fn parses_omp_pi_message_tool_calls() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sess.jsonl");
        std::fs::write(&p, "").unwrap();
        let mut tailer = ToolCallTailer::new();
        tailer.poll(&p, "omp", "n8-tiny-finch");
        // omp/pi: a `message` line whose assistant content[] mixes thinking
        // with toolCall items (name + arguments object). A user message and a
        // toolResult carry no toolCall and must be ignored.
        let user = r#"{"type":"message","id":"a","timestamp":"2026-10-01T22:38:00.000Z","message":{"role":"user","content":[{"type":"text","text":"go"}]}}"#;
        let asst = r#"{"type":"message","id":"b","timestamp":"2026-10-01T22:39:44.284Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"..."},{"type":"toolCall","id":"call_1","name":"nuts_tree","arguments":{"path":"/workspace/hn"}},{"type":"toolCall","id":"call_2","name":"scout","arguments":{"pattern":"ollama"}}]}}"#;
        let result = r#"{"type":"message","id":"c","timestamp":"2026-10-01T22:39:45.000Z","message":{"role":"toolResult","content":[{"type":"text","text":"done"}]}}"#;
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        writeln!(f, "{user}").unwrap();
        writeln!(f, "{asst}").unwrap();
        writeln!(f, "{result}").unwrap();
        drop(f);
        let events = tailer.poll(&p, "omp", "n8-tiny-finch");
        assert_eq!(events.len(), 2, "two toolCalls from the assistant message");
        assert_eq!(events[0]["tool"], "nuts_tree");
        assert!(events[0]["args"].as_str().unwrap().contains("/workspace/hn"));
        assert_eq!(events[1]["tool"], "scout");
        assert!(events[0]["ts"].as_u64().unwrap() > 0, "top-level timestamp parsed");
    }

    #[test]
    fn parses_codex_custom_tool_call() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("rollout.jsonl");
        std::fs::write(&p, "").unwrap();
        let mut tailer = ToolCallTailer::new();
        tailer.poll(&p, "codex", "n8-nimble-eel");
        // codex custom_tool_call — the exec-command shape (input, not arguments)
        let line = r#"{"timestamp":"2026-08-20T14:05:24.542Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":"{\"command\":\"cargo build\"}","call_id":"call_e2"}}"#;
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        writeln!(f, "{line}").unwrap();
        drop(f);
        let events = tailer.poll(&p, "codex", "n8-nimble-eel");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["tool"], "exec");
        assert!(events[0]["summary"].as_str().unwrap().contains("cargo build"));
    }

    #[test]
    fn first_sight_seeds_only_the_recent_tail() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("big.jsonl");
        let mut body = String::new();
        for i in 0..3000 {
            body.push_str(&assistant_line(
                "2026-07-07T14:00:00Z",
                "Bash",
                &format!(r#"{{"command":"echo {i}"}}"#),
            ));
            body.push('\n');
        }
        std::fs::write(&p, &body).unwrap();
        let mut tailer = ToolCallTailer::new();
        let events = tailer.poll(&p, "anthropic", "a1");
        // Seeded from the last 64KB — some events, not all 3000.
        assert!(!events.is_empty());
        assert!(events.len() < 3000);
    }

    #[test]
    fn newest_file_finds_most_recent_across_nested_dirs() {
        let dir = tempfile::tempdir().unwrap();
        // Mirror a claude-style nested layout: projects/<slug>/<uuid>.jsonl
        let nested = dir.path().join("projects").join("workspace-slug");
        std::fs::create_dir_all(&nested).unwrap();
        let old = nested.join("old.jsonl");
        let new = nested.join("new.jsonl");
        std::fs::write(&old, "a").unwrap();
        std::fs::write(&new, "b").unwrap();
        // Make `new` strictly newer than `old` (set_modified is stable, no crate).
        let base = std::time::SystemTime::now();
        std::fs::File::options().write(true).open(&old).unwrap()
            .set_modified(base - std::time::Duration::from_secs(60)).unwrap();
        std::fs::File::options().write(true).open(&new).unwrap()
            .set_modified(base).unwrap();

        let found = newest_file(&[dir.path().to_path_buf()], 8).unwrap();
        assert_eq!(found, new, "picks the most recently modified file, recursively");

        // Depth 0 cannot descend into projects/… → nothing found.
        assert!(newest_file(&[dir.path().to_path_buf()], 0).is_none());
    }
}

#[cfg(test)]
mod antigravity_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parses_antigravity_planner_response_tool_calls() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("transcript.jsonl");
        std::fs::write(&p, "").unwrap();
        let mut tailer = ToolCallTailer::new();
        tailer.poll(&p, "antigravity", "n8-vivid-crow");
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        // Real Antigravity CLI 1.3.5 shapes. USER_INPUT, a thinking-only
        // PLANNER_RESPONSE, and a GENERIC result line are NOT tool calls; the
        // tool calls ride on the tool_calls[] of a PLANNER_RESPONSE — one
        // native (view_file) and one MCP (call_mcp_tool → ToolName ti_query,
        // both the MCP tool and server stored as JSON-quoted strings).
        let user = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-10-14T04:29:10Z","content":"do the thing"}"#;
        let think = r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-10-14T04:29:11Z","thinking":"no tools here"}"#;
        let calls = r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-10-14T04:29:12Z","tool_calls":[{"name":"view_file","args":{"AbsolutePath":"\"/x\"","toolSummary":"\"Read x\""}},{"name":"call_mcp_tool","args":{"Arguments":"{\"sql\":\"SELECT 1\"}","ServerName":"\"lume-mcp\"","ToolName":"\"ti_query\"","toolSummary":"\"Query\""}}]}"#;
        let generic = r#"{"step_index":3,"source":"MODEL","type":"GENERIC","created_at":"2026-10-14T04:29:13Z","content":"File Path: ..."}"#;
        writeln!(f, "{user}").unwrap();
        writeln!(f, "{think}").unwrap();
        writeln!(f, "{calls}").unwrap();
        writeln!(f, "{generic}").unwrap();
        drop(f);
        let ev = tailer.poll(&p, "antigravity", "n8-vivid-crow");
        assert_eq!(ev.len(), 2, "two tool calls from the PLANNER_RESPONSE, nothing else");
        assert_eq!(ev[0]["tool"], "view_file");
        assert_eq!(ev[1]["tool"], "ti_query"); // MCP ToolName wins, quotes stripped
        assert!(
            ev[1]["args"].as_str().unwrap().contains("SELECT 1"),
            "mcp Arguments ride along in the args blob"
        );
        assert!(ev[0]["ts"].as_u64().unwrap() > 0, "created_at parsed as ts");
    }
}
