//! Project-local exports of visible agent conversation history.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const PROJECT_LOCAL_DIR: &str = ".nemesis8";
const PART_BYTES: usize = 64 * 1024;
const TURN_BYTES: usize = 12 * 1024;
const PREVIEW_BYTES: usize = 512;
const ANCHOR_BYTES: usize = 256;
const REASONING_BYTES: usize = 4 * 1024;

fn reasoning_summaries_enabled() -> bool {
    !matches!(
        std::env::var("NEMESIS8_SESSION_REASONING_SUMMARIES")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0" | "false")
    )
}
pub fn project_local_dir(workspace: &Path) -> PathBuf {
    workspace.join(PROJECT_LOCAL_DIR)
}

pub fn project_sessions_dir(workspace: &Path) -> PathBuf {
    project_local_dir(workspace).join("sessions")
}

pub fn project_state_dir(workspace: &Path) -> PathBuf {
    project_local_dir(workspace).join("state")
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Cursor {
    source: Option<PathBuf>,
    offset: u64,
    head: u64,
    anchor: u64,
    modified_ns: Option<u64>,
    snapshot_stamp: Option<(PathBuf, Option<(u64, u64)>, Option<(u64, u64)>)>,
    occurrences: HashMap<u64, usize>,
    seen: HashMap<String, Vec<u64>>,
    part: u32,
    tail: Option<Tail>,
    pending: BTreeMap<u32, String>,
}

#[derive(Deserialize, Serialize)]
struct Tail {
    key: String,
    body: String,
}

struct Turn {
    id: Option<String>,
    role: &'static str,
    text: String,
}

pub fn sync_active_session(
    workspace: &Path,
    provider: &str,
    session_id: &str,
    transcript_or_session_path: Option<&Path>,
    session_db: Option<(&Path, &str)>,
) -> Result<bool> {
    let provider_dir = safe_component(provider)?;
    let session_dir = safe_component(session_id)?;
    if transcript_or_session_path.is_none() && session_db.is_none() {
        return Ok(false);
    }
    let local = checked_dir(workspace, PROJECT_LOCAL_DIR)?;
    let state = checked_dir(&local, "state")?;
    let cursors = checked_dir(&state, "cursors")?;
    // Encode separator characters in custom provider names to keep the pair unique.
    let stem = format!("{}-{session_dir}", provider_dir.replace('-', "%2D"));
    let stem = if stem.len() <= 230 {
        stem
    } else {
        format!("session-{:016x}", digest(format!("{provider_dir}/{session_dir}")))
    };
    let lock_path = cursors.join(format!("{stem}.lock"));
    reject_symlink(&lock_path)?;
    let lock = File::options().create(true).truncate(false).write(true).open(lock_path)?;
    lock.lock()?;
    let checkpoint = cursors.join(format!("{stem}.json"));
    reject_symlink(&checkpoint)?;
    let mut cursor: Cursor = match fs::read(&checkpoint) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("reading transcript checkpoint")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Cursor::default(),
        Err(error) => return Err(error.into()),
    };
    let sessions = project_sessions_dir(workspace);
    let provider_root = sessions.join(&provider_dir);
    let out = provider_root.join(&session_dir);
    for path in [&sessions, &provider_root, &out] {
        reject_symlink(path)?;
    }
    let mut changed = publish(workspace, &state, &out, &mut cursor, &checkpoint)?;

    let old_progress = (cursor.offset, cursor.head, cursor.anchor, cursor.modified_ns);
    let old_stamp = cursor.snapshot_stamp.clone();
    let turns = if let Some((db, reader)) = session_db {
        let mut wal = db.as_os_str().to_os_string();
        wal.push("-wal");
        let stamp = (db.to_path_buf(), file_stamp(db), file_stamp(Path::new(&wal)));
        if stamp.1.is_some() && cursor.snapshot_stamp.as_ref() == Some(&stamp) {
            return Ok(changed);
        }
        let turns = sqlite_turns(db, reader, session_id)?;
        cursor.snapshot_stamp = Some(stamp);
        turns
    } else if let Some(path) = transcript_or_session_path {
        let path = transcript_path(provider, path, session_id);
        if !path.is_file() {
            return Ok(changed);
        }
        file_turns(&path, provider, &mut cursor)?
    } else {
        Vec::new()
    };

    let mut snapshot_occurrences = HashMap::new();
    let snapshot = session_db.is_some() || cursor.source.is_none();
    let mut docs = BTreeMap::new();
    for turn in turns {
        let escaped_text: String = turn
            .text
            .lines()
            .map(|line| {
                if line.trim_start().starts_with('#') {
                    format!("\\{line}")
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let body = format!("\n**[{}]**:\n{}\n", turn.role, escaped_text);
        let fingerprint = digest(&body);
        let key = match turn.id {
            Some(id) => format!("id:{:016x}", digest(&id)),
            None => {
                let counts = if snapshot { &mut snapshot_occurrences } else { &mut cursor.occurrences };
                let count = counts.entry(fingerprint).or_insert(0);
                *count += 1;
                format!("{fingerprint:016x}:{count}")
            }
        };
        let revisions = cursor.seen.entry(key.clone()).or_default();
        if revisions.contains(&fingerprint) {
            continue;
        }
        let prior = cursor.tail.as_ref().filter(|tail| tail.key == key);
        let revision = !revisions.is_empty();
        revisions.push(fingerprint);

        if cursor.part == 0 {
            cursor.part = 1;
        }
        if let std::collections::btree_map::Entry::Vacant(entry) = docs.entry(cursor.part) {
            let path = part_path(&out, cursor.part);
            reject_symlink(&path)?;
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    header(workspace, provider, session_id, cursor.part)
                }
                Err(error) => return Err(error.into()),
            };
            entry.insert(text);
        }
        let current = docs.get_mut(&cursor.part).expect("active part");
        if let Some(tail) = prior
            && body.starts_with(tail.body.trim_end_matches('\n'))
            && body.len() > tail.body.len()
            && current.ends_with(&tail.body)
            && current.len() - tail.body.len() + body.len() <= PART_BYTES
        {
            current.truncate(current.len() - tail.body.len());
            current.push_str(&body);
        } else {
            let note = if revision { "\n_Updated turn_\n" } else { "" };
            if current.len() + note.len() + body.len() > PART_BYTES {
                cursor.part = cursor.part.checked_add(1).context("transcript part limit")?;
                docs.insert(cursor.part, header(workspace, provider, session_id, cursor.part));
            }
            let current = docs.get_mut(&cursor.part).expect("active part");
            current.push_str(note);
            current.push_str(&body);
        }
        cursor.tail = Some(Tail { key, body });
    }
    if !docs.is_empty() {
        cursor.pending = docs;
        save_cursor(&state, &checkpoint, &cursor)?;
        changed |= publish(workspace, &state, &out, &mut cursor, &checkpoint)?;
    } else if old_progress != (cursor.offset, cursor.head, cursor.anchor, cursor.modified_ns)
        || old_stamp != cursor.snapshot_stamp
    {
        save_cursor(&state, &checkpoint, &cursor)?;
    }
    Ok(changed)
}

// FNV-1a gives persisted cursors a stable fingerprint across releases.
fn digest(value: impl AsRef<[u8]>) -> u64 {
    value.as_ref().iter().fold(0xcbf29ce484222325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

fn safe_component(value: &str) -> Result<String> {
    if value.is_empty() || value.len() > 240 || value == "." || value == ".." {
        bail!("invalid session path component");
    }
    if value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')) {
        return Ok(value.to_owned());
    }
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(out, "%{byte:02X}")?;
        }
    }
    if out.len() > 240 {
        bail!("encoded session path component is too long");
    }
    Ok(out)
}

fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => bail!("refusing symlink {}", path.display()),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn checked_dir(base: &Path, name: &str) -> Result<PathBuf> {
    let path = base.join(name);
    reject_symlink(&path)?;
    match fs::create_dir(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(error) => return Err(error.into()),
    }
    Ok(path)
}

fn part_path(out: &Path, part: u32) -> PathBuf {
    out.join(format!("part-{part:04}.md"))
}

fn header(workspace: &Path, provider: &str, id: &str, part: u32) -> String {
    fn field(value: &str) -> String {
        redact(&value.replace(['\r', '\n'], " "))
    }
    let prov = field(provider);
    let sid = field(id);
    let ws = field(&workspace.to_string_lossy());
    format!(
        "# Nemesis8 Session Transcript\n\n- Provider: {prov}\n- Session ID: {sid}\n- Workspace: {ws}\n- Part: {part}\n\n## Conversation Log ({prov} session {sid})\n\nProject session transcript exported by Nemesis8 for local Lume full-text and semantic retrieval across provider history, workspace context, and resumed turns.\n",
    )
}

fn atomic_write(state: &Path, dest: &Path, bytes: &[u8]) -> Result<()> {
    reject_symlink(dest)?;
    let tmp_path = state.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
    let write_res = (|| -> Result<()> {
        let mut tmp = File::options()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        tmp.write_all(bytes)?;
        tmp.sync_all()?;
        drop(tmp);
        fs::rename(&tmp_path, dest)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn save_cursor(state: &Path, path: &Path, cursor: &Cursor) -> Result<()> {
    atomic_write(state, path, &serde_json::to_vec(cursor)?)
}

fn publish(
    workspace: &Path,
    state: &Path,
    out: &Path,
    cursor: &mut Cursor,
    checkpoint: &Path,
) -> Result<bool> {
    if cursor.pending.is_empty() {
        return Ok(false);
    }
    let local = project_local_dir(workspace);
    let sessions = checked_dir(&local, "sessions")?;
    let provider = out.parent().and_then(Path::file_name).and_then(|s| s.to_str()).context("provider directory")?;
    let id = out.file_name().and_then(|s| s.to_str()).context("session directory")?;
    checked_dir(&checked_dir(&sessions, provider)?, id)?;
    let mut changed = false;
    for (&part, content) in &cursor.pending {
        let path = part_path(out, part);
        reject_symlink(&path)?;
        if fs::read(&path).ok().as_deref() != Some(content.as_bytes()) {
            atomic_write(state, &path, content.as_bytes())?;
            changed = true;
        }
    }
    cursor.pending.clear();
    save_cursor(state, checkpoint, cursor)?;
    Ok(changed)
}

fn transcript_path(provider: &str, path: &Path, session_id: &str) -> PathBuf {
    if provider == "antigravity" {
        let path = if matches!(path.file_name().and_then(|n| n.to_str()), Some("transcript.jsonl" | "transcript_full.jsonl")) {
            path.to_path_buf()
        } else {
            crate::tool_events::tool_transcript_path(provider, path, session_id)
        };
        let full = path.with_file_name("transcript_full.jsonl");
        if full.is_file() { full } else { path }
    } else {
        path.to_path_buf()
    }
}

fn modified_ns(metadata: &fs::Metadata) -> Option<u64> {
    metadata.modified().ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| duration.as_nanos().try_into().ok())
}

fn file_stamp(path: &Path) -> Option<(u64, u64)> {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.len(), modified_ns(&metadata)?))
}

fn file_turns(path: &Path, provider: &str, cursor: &mut Cursor) -> Result<Vec<Turn>> {
    let mut file = BufReader::new(File::open(path)?);
    let metadata = file.get_ref().metadata()?;
    let size = metadata.len();
    let modified_ns = modified_ns(&metadata);
    if path.extension().is_some_and(|ext| ext == "json") {
        let value: Value = serde_json::from_reader(file)?;
        cursor.source = None;
        return Ok(value.get("messages").and_then(Value::as_array).into_iter().flatten()
            .flat_map(|record| parse_record(record, provider)).collect());
    }
    let previous = cursor.offset;
    if cursor.source.as_deref() != Some(path) || size < previous
        || (size == previous && cursor.modified_ns != modified_ns)
        || window_digest(&mut file, 0, previous.min(ANCHOR_BYTES as u64))? != cursor.head
        || window_digest(&mut file, previous.saturating_sub(ANCHOR_BYTES as u64), previous.min(ANCHOR_BYTES as u64))? != cursor.anchor
    {
        cursor.offset = 0;
        cursor.occurrences.clear();
    }
    file.seek(SeekFrom::Start(cursor.offset))?;
    let mut lines = file.by_ref().take(size - cursor.offset);
    let mut line = Vec::new();
    let mut turns = Vec::new();
    loop {
        line.clear();
        let len = lines.read_until(b'\n', &mut line)?;
        if len == 0 {
            break;
        }
        let parsed = serde_json::from_slice::<Value>(&line);
        if line.last() != Some(&b'\n') && parsed.is_err() {
            break;
        }
        cursor.offset += len as u64;
        if let Ok(record) = parsed {
            let kind = value_text(&record, "type");
            let codex = matches!(provider, "codex" | "sakana");
            let fallback = codex && kind == Some("event_msg");
            let extracted = if fallback {
                codex_event(&record).into_iter().collect()
            } else {
                parse_record(&record, provider)
            };
            for mut turn in extracted {
                if codex
                    && !matches!(turn.role, "Tool call" | "Reasoning summary")
                    && matches!(kind, Some("event_msg" | "response_item"))
                {
                    // The same message can appear on both channels, sometimes in
                    // separate polls. Pair occurrences without dropping repeated turns.
                    let fingerprint = digest(format!("{}:{}", turn.role, turn.text));
                    let channel = if fallback { "event" } else { "response" };
                    let count = cursor.occurrences.entry(digest(format!("{channel}:{fingerprint}"))).or_default();
                    *count += 1;
                    turn.id = Some(format!("codex:{fingerprint}:{count}"));
                }
                turns.push(turn);
            }
        }
    }
    let len = cursor.offset.min(ANCHOR_BYTES as u64);
    cursor.source = Some(path.to_path_buf());
    cursor.modified_ns = modified_ns;
    cursor.head = window_digest(&mut file, 0, len)?;
    cursor.anchor = window_digest(&mut file, cursor.offset - len, len)?;
    Ok(turns)
}

fn window_digest(file: &mut BufReader<File>, offset: u64, len: u64) -> Result<u64> {
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = [0; ANCHOR_BYTES];
    let len = len as usize;
    file.read_exact(&mut bytes[..len])?;
    Ok(digest(&bytes[..len]))
}

fn value_text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field).and_then(Value::as_str)
}

fn content(value: &Value, tool_blocks: bool) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    let Some(blocks) = value.as_array() else {
        return String::new();
    };
    blocks.iter().filter_map(|block| {
        match value_text(block, "type") {
            Some("text" | "input_text" | "output_text") | None => {
                value_text(block, "text").map(str::to_owned)
            }
            Some("tool_use" | "toolCall" | "tool") if tool_blocks => Some(tool_summary(block)),
            _ => None,
        }
    }).collect::<Vec<_>>().join("\n\n")
}

fn tool_summary(value: &Value) -> String {
    let node = value.get("function").unwrap_or(value);
    let name = value_text(node, "name").or_else(|| value_text(node, "tool"))
        .or_else(|| value_text(node, "type")).unwrap_or("tool");
    let args = node.get("state").and_then(|state| state.get("input"))
        .or_else(|| ["arguments", "input", "args", "params", "action"].iter().find_map(|field| node.get(field)));
    match args {
        Some(args) => {
            let preview = args.as_str().map(str::to_owned).unwrap_or_else(|| redact_value(args).to_string());
            format!("Tool call: {} — {}", bounded(name, 100), bounded(&preview, PREVIEW_BYTES))
        }
        None => format!("Tool call: {}", bounded(name, 100)),
    }
}

fn redact_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact(text)),
        Value::Array(items) => Value::Array(items.iter().map(redact_value).collect()),
        Value::Object(fields) => Value::Object(fields.iter()
            .map(|(key, value)| (redact(key), redact_value(value))).collect()),
        _ => value.clone(),
    }
}

fn append_tools(text: &mut String, calls: &Value) {
    if let Some(calls) = calls.as_array() {
        for call in calls.iter().take(32) {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&tool_summary(call));
        }
    }
}

fn turn(id: Option<String>, role: &'static str, text: String) -> Option<Turn> {
    let text = bounded(text.trim(), TURN_BYTES);
    (!text.is_empty()).then_some(Turn { id, role, text })
}

fn role_label(role: &str) -> Option<&'static str> {
    match role {
        "user" => Some("User"),
        "assistant" | "gemini" | "model" => Some("Assistant"),
        _ => None,
    }
}

fn codex_event(record: &Value) -> Option<Turn> {
    let payload = record.get("payload")?;
    let role = match value_text(payload, "type")? {
        "user_message" => "User",
        "agent_message" => "Assistant",
        _ => return None,
    };
    turn(None, role, value_text(payload, "message")?.to_owned())
}

fn summary_text_from_array(summary: Option<&Value>) -> String {
    summary
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| value_text(item, "type") == Some("summary_text"))
        .filter_map(|item| value_text(item, "text").map(str::trim))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn reasoning_summary_turn(id: Option<String>, text: &str) -> Option<Turn> {
    if !reasoning_summaries_enabled() {
        return None;
    }
    let bounded_text = bounded(text.trim(), REASONING_BYTES);
    (!bounded_text.is_empty()).then_some(Turn {
        id,
        role: "Reasoning summary",
        text: bounded_text,
    })
}

fn parse_record(record: &Value, provider: &str) -> Vec<Turn> {
    if record.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return Vec::new();
    }
    let kind = value_text(record, "type").unwrap_or_default();
    if provider == "antigravity" {
        let step_num = record.get("step_index").and_then(Value::as_u64);
        let id = step_num.map(|step| format!("step:{step}"));
        return match kind {
            "USER_INPUT" => {
                let Some(text) = value_text(record, "content") else {
                    return Vec::new();
                };
                let request = text.split_once("<USER_REQUEST>")
                    .and_then(|(_, text)| text.split_once("</USER_REQUEST>")).map(|(text, _)| text);
                if request.is_none() && text.contains("<SYSTEM_MESSAGE>") {
                    return Vec::new();
                }
                turn(id, "User", request.unwrap_or(text).to_owned()).into_iter().collect()
            }
            "PLANNER_RESPONSE" => {
                let mut out = Vec::new();
                if let Some(thinking) = value_text(record, "thinking") {
                    let r_id = step_num.map(|step| format!("reasoning:step:{step}"));
                    out.extend(reasoning_summary_turn(r_id, thinking));
                }
                let mut text = content(&record["content"], false);
                append_tools(&mut text, &record["tool_calls"]);
                out.extend(turn(id, "Assistant", text));
                out
            }
            _ => Vec::new(),
        };
    }

    if provider == "grok" && kind == "reasoning" {
        let raw_id = value_text(record, "id");
        if raw_id.is_some_and(|id| id.starts_with("tco_")) {
            return Vec::new();
        }
        let summary = summary_text_from_array(record.get("summary"));
        let id = raw_id.map(|id| format!("reasoning:{id}"));
        return reasoning_summary_turn(id, &summary).into_iter().collect();
    }

    let msg = if kind == "response_item" {
        let Some(payload) = record.get("payload") else {
            return Vec::new();
        };
        match value_text(payload, "type") {
            Some("message") => payload,
            Some("function_call" | "custom_tool_call" | "local_shell_call") => {
                let id = value_text(payload, "call_id").map(|id| format!("call:{id}"));
                return turn(id, "Tool call", tool_summary(payload)).into_iter().collect();
            }
            Some("reasoning") if matches!(provider, "codex" | "sakana") => {
                let summary = summary_text_from_array(payload.get("summary"));
                let id = value_text(payload, "id").map(|id| format!("reasoning:{id}"));
                return reasoning_summary_turn(id, &summary).into_iter().collect();
            }
            _ => return Vec::new(),
        }
    } else {
        record.get("message").filter(|msg| msg.is_object()).unwrap_or(record)
    };
    let Some(role) = role_label(value_text(msg, "role").or_else(|| value_text(record, "role")).unwrap_or(kind)) else {
        return Vec::new();
    };
    let id = value_text(record, "uuid").or_else(|| value_text(msg, "id"))
        .or_else(|| value_text(record, "id")).map(str::to_owned);
    let mut text = content(&msg["content"], role == "Assistant");
    if text.is_empty() {
        text = value_text(msg, "text").or_else(|| value_text(record, "message")).unwrap_or_default().to_owned();
    }
    if role == "Assistant" {
        append_tools(&mut text, &msg["tool_calls"]);
    }
    turn(id, role, text).into_iter().collect()
}

fn bounded(text: &str, limit: usize) -> String {
    let mut text = redact(text);
    if text.len() > limit {
        text.truncate(text.floor_char_boundary(limit));
        text.push('…');
    }
    text
}

fn redact(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::new();
    let mut start = 0;
    let mut pos = 0;
    while pos < bytes.len() {
        let remaining = &bytes[pos..];
        let token = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-');
        let (prefix, min) = if remaining.starts_with(b"sk-") || remaining.starts_with(b"sk_") {
            (3, 20)
        } else if remaining.starts_with(b"hyp_") {
            (4, 16)
        } else if remaining.starts_with(b"gh") && remaining.get(2).is_some_and(|b| b"pousr".contains(b))
            && remaining.get(3) == Some(&b'_')
        {
            (4, 20)
        } else if remaining.starts_with(b"AIza") {
            (4, 30)
        } else if remaining.starts_with(b"AKIA") {
            (4, 16)
        } else if remaining.starts_with(b"xox") && remaining.get(3).is_some_and(|b| b"baprs".contains(b))
            && remaining.get(4) == Some(&b'-')
        {
            (5, 1)
        } else {
            (0, usize::MAX)
        };
        let end = if prefix != 0 {
            let run = remaining[prefix..].iter().take_while(|&&byte| token(byte)).count();
            (run >= min).then_some(pos + prefix + run)
        } else if remaining.get(..6).is_some_and(|s| s.eq_ignore_ascii_case(b"bearer"))
            && remaining.get(6).is_some_and(u8::is_ascii_whitespace)
        {
            let gap = remaining[6..].iter().take_while(|b| b.is_ascii_whitespace()).count();
            let run = remaining[6 + gap..].iter()
                .take_while(|&&b| token(b) || b"._~+/=".contains(&b)).count();
            (run >= 16).then_some(pos + 6 + gap + run)
        } else if remaining.starts_with(b"eyJ") {
            let run = remaining.iter().take_while(|&&b| token(b) || b == b'.').count();
            (remaining[..run].split(|&b| b == b'.').filter(|part| !part.is_empty()).count() >= 3)
                .then_some(pos + run)
        } else {
            None
        };
        if let Some(end) = end {
            output.push_str(&text[start..pos]);
            output.push_str("[REDACTED]");
            pos = end;
            start = end;
        } else {
            pos += 1;
        }
    }
    output.push_str(&text[start..]);
    output
}

fn sqlite_open(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(std::time::Duration::from_millis(500))?;
    Ok(db)
}

fn sqlite_turns(path: &Path, reader: &str, session_id: &str) -> Result<Vec<Turn>> {
    let conn = sqlite_open(path)?;
    let db = conn.unchecked_transaction()?;
    let mut turns = Vec::new();
    match reader {
        "opencode" => {
            let mut seen = HashSet::new();
            for (messages, parts, modern) in [
                ("session_message", "session_part", true),
                ("message", "part", false),
            ] {
                if !crate::session::sqlite_has_table(&db, messages)? {
                    continue;
                }
                let sql = if modern {
                    "SELECT id, type, data FROM session_message WHERE session_id=?1
                       AND type IN ('user', 'assistant') ORDER BY seq, time_created, rowid"
                } else {
                    "SELECT id, NULL, data FROM message WHERE session_id=?1 ORDER BY time_created, rowid"
                };
                let part_sql = if modern {
                    "SELECT type, data FROM session_part WHERE session_id=?1 AND message_id=?2 ORDER BY ordinal"
                } else {
                    "SELECT NULL, data FROM part WHERE session_id=?1 AND message_id=?2 ORDER BY time_created, rowid"
                };
                let mut part_stmt = crate::session::sqlite_has_table(&db, parts)?
                    .then(|| db.prepare(part_sql)).transpose()?;
                let mut stmt = db.prepare(sql)?;
                let mut rows = stmt.query([session_id])?;
                while let Some(row) = rows.next()? {
                    let id: String = row.get(0)?;
                    if !seen.insert(id.clone()) {
                        continue;
                    }
                    let kind: Option<String> = row.get(1)?;
                    let data = json_cell(row.get(2)?);
                    let Some(role) = kind.as_deref().or_else(|| value_text(&data, "role")).and_then(role_label) else {
                        continue;
                    };
                    let mut blocks = Vec::new();
                    let mut has_parts = false;
                    if (!modern || role == "Assistant") && let Some(stmt) = &mut part_stmt {
                        let mut parts = stmt.query([session_id, &id])?;
                        while let Some(part) = parts.next()? {
                            has_parts = true;
                            let kind: Option<String> = part.get(0)?;
                            let data = json_cell(part.get(1)?);
                            match kind.as_deref().or_else(|| value_text(&data, "type")) {
                                Some("text") => {
                                    if let Some(text) = value_text(&data, "text") {
                                        blocks.push(text.to_owned());
                                    }
                                }
                                Some("tool") if role == "Assistant" => blocks.push(tool_summary(&data)),
                                _ => {}
                            }
                        }
                    }
                    let text = if has_parts {
                        blocks.join("\n\n")
                    } else {
                        value_text(&data, "text").map(str::to_owned)
                            .unwrap_or_else(|| content(&data["content"], role == "Assistant"))
                    };
                    turns.extend(turn(Some(id), role, text));
                }
            }
        }
        "hermes" => {
            if !crate::session::sqlite_has_table(&db, "messages")? {
                return Ok(turns);
            }
            let mut stmt = db.prepare(
                "SELECT rowid, role, content, tool_calls FROM messages WHERE session_id=?1
                   AND role IN ('user', 'assistant') ORDER BY timestamp, rowid"
            )?;
            let mut rows = stmt.query([session_id])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let role: String = row.get(1)?;
                let Some(role) = role_label(&role) else { continue };
                let mut text: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
                if role == "Assistant" {
                    append_tools(&mut text, &json_cell(row.get(3)?));
                }
                turns.extend(turn(Some(format!("row:{id}")), role, text));
            }
        }
        _ => {}
    }
    Ok(turns)
}

fn json_cell(value: Option<String>) -> Value {
    value.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

struct Candidate<'a> {
    provider: &'a str,
    id: String,
    path: PathBuf,
    reader: Option<&'a str>,
    updated_ms: i64,
}

pub fn backfill_workspace_sessions(
    home: &Path,
    workspace: &Path,
    host_workspace: Option<&str>,
    container_workspace: &str,
    max_sessions: usize,
) -> usize {
    if max_sessions == 0 {
        return 0;
    }
    // Bare /workspace is shared in root-mount mode and conveys no ownership.
    let workspaces = [host_workspace, Some(container_workspace)];
    let matches_workspace = |candidate: &str| {
        let normalize = |path: &str| path.replace('\\', "/").trim_end_matches('/').to_owned();
        let candidate = normalize(candidate);
        !candidate.is_empty() && candidate != "/workspace"
            && workspaces.into_iter().flatten().any(|path| normalize(path) == candidate)
    };
    static REGISTRY: OnceLock<crate::provider_registry::ProviderRegistry> = OnceLock::new();
    let registry = REGISTRY.get_or_init(crate::provider_registry::ProviderRegistry::load);
    let mut defs: Vec<_> = registry.all().collect();
    defs.sort_by_key(|def| def.provider.name.as_str());
    let mut candidates = Vec::new();
    let mut walked = HashSet::new();
    for def in defs {
        let spec = &def.provider;
        let hooks = &spec.hooks;
        if !hooks.session_db_file.trim().is_empty() {
            for path in crate::session::provider_session_dbs(
                home,
                &hooks.session_dirs,
                &hooks.session_db_file,
                &hooks.session_db_parent,
            ) {
                if walked.insert(path.clone()) {
                    match sqlite_candidates(&path, &hooks.session_db_reader, &matches_workspace) {
                        Ok(rows) => {
                            for (id, version, updated_ms) in rows {
                                let provider = if hooks.session_db_reader == "opencode" {
                                    if version.trim().starts_with("2.") { "opencode2" } else { "opencode" }
                                } else {
                                    &spec.name
                                };
                                candidates.push(Candidate {
                                    provider,
                                    id,
                                    path: path.clone(),
                                    reader: Some(&hooks.session_db_reader),
                                    updated_ms,
                                });
                            }
                        }
                        Err(error) => tracing::debug!(%error, "could not scan SQLite session history"),
                    }
                }
            }
            continue;
        }
        let dirs = crate::session::expand_session_dirs(home, &hooks.session_dirs);
        let roots: Vec<_> = dirs.iter().map(String::as_str).collect();
        let Ok(mut sessions) = crate::session::list_sessions(&roots) else { continue };
        // Gemini also writes a single JSON snapshot. The existing session walker
        // only recognizes .jsonl, .pb, and .db.
        if spec.name == "gemini" {
            for root in &dirs {
                gemini_snapshots(Path::new(root), 8, &mut sessions);
            }
        }
        for session in sessions {
            let path = PathBuf::from(session.path);
            let transcript = transcript_path(&spec.name, &path, &session.id);
            if !transcript.is_file() {
                continue;
            }
            let owned = session.workspace.as_deref().is_some_and(&matches_workspace)
                || transcript_workspace_matches(&transcript, &spec.name, &matches_workspace);
            if owned {
                let updated_ms = fs::metadata(&transcript).ok().and_then(|meta| meta.modified().ok())
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |duration| duration.as_millis().try_into().unwrap_or(i64::MAX));
                candidates.push(Candidate {
                    provider: &spec.name, id: session.id, path: transcript, reader: None, updated_ms,
                });
            }
        }
    }
    candidates.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms)
        .then_with(|| a.provider.cmp(b.provider)).then_with(|| a.id.cmp(&b.id)));
    let mut exported = 0;
    let mut seen = HashSet::new();
    for candidate in candidates {
        if exported >= max_sessions {
            break;
        }
        let Ok(provider) = safe_component(candidate.provider) else { continue };
        let Ok(id) = safe_component(&candidate.id) else { continue };
        let out = project_sessions_dir(workspace).join(provider).join(id);
        if !seen.insert((candidate.provider, candidate.id.clone())) || part_path(&out, 1).is_file() {
            continue;
        }
        let db = candidate.reader.map(|reader| (candidate.path.as_path(), reader));
        let file = db.is_none().then_some(candidate.path.as_path());
        match sync_active_session(workspace, candidate.provider, &candidate.id, file, db) {
            Ok(true) => exported += 1,
            Ok(false) => {}
            Err(error) => tracing::debug!(%error, "could not export prior session"),
        }
    }
    exported
}

fn sqlite_candidates(
    path: &Path,
    reader: &str,
    matches_workspace: &impl Fn(&str) -> bool,
) -> Result<Vec<(String, String, i64)>> {
    let db = sqlite_open(path)?;
    let tables: &[(&str, &str)] = match reader {
        "opencode" => &[("session_v2", "directory, version, time_updated"), ("session", "directory, version, time_updated")],
        "hermes" => &[("sessions", "cwd, NULL, CAST(COALESCE(ended_at, started_at, 0) * 1000 AS INTEGER)")],
        _ => &[],
    };
    let mut seen = HashSet::new();
    let mut output = Vec::new();
    for (table, columns) in tables {
        if !crate::session::sqlite_has_table(&db, table)? {
            continue;
        }
        let live = if reader == "hermes" { " WHERE archived = 0" } else { "" };
        let mut stmt = db.prepare(&format!("SELECT id, {columns} FROM {table}{live}"))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            if seen.insert(id.clone()) && row.get::<_, Option<String>>(1)?.as_deref().is_some_and(matches_workspace) {
                output.push((id, row.get::<_, Option<String>>(2)?.unwrap_or_default(), row.get::<_, Option<i64>>(3)?.unwrap_or_default()));
            }
        }
    }
    Ok(output)
}

fn gemini_snapshots(root: &Path, depth: usize, sessions: &mut Vec<crate::session::SessionInfo>) {
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() && depth > 0 {
            gemini_snapshots(&path, depth - 1, sessions);
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "json")
            && path.file_stem().and_then(|stem| stem.to_str()).is_some_and(|stem| stem.starts_with("session-"))
        {
            let Some(value) = File::open(&path).ok()
                .and_then(|file| serde_json::from_reader::<_, Value>(BufReader::new(file)).ok()) else { continue };
            let Some(id) = value_text(&value, "sessionId").or_else(|| value_text(&value, "id")) else { continue };
            sessions.push(crate::session::SessionInfo {
                id: id.to_owned(), path: path.to_string_lossy().into_owned(), created: None, modified: None,
                size_bytes: 0, line_count: 0, workspace: value_text(&value, "cwd").map(str::to_owned),
                provider: Some("gemini".to_owned()), host: None,
            });
        }
    }
}

fn transcript_workspace_matches(path: &Path, provider: &str, matches_workspace: &impl Fn(&str) -> bool) -> bool {
    let Ok(file) = File::open(path) else { return false };
    let lines = BufReader::new(file.take(128 * 1024)).lines();
    for line in lines.map_while(Result::ok).take(64) {
        let Ok(record) = serde_json::from_str::<Value>(&line) else { continue };
        let matches_cwd = |value: &Value| value_text(value, "cwd")
            .or_else(|| value_text(value, "workspace")).is_some_and(matches_workspace);
        if matches_cwd(&record) || record.get("payload").is_some_and(matches_cwd) {
            return true;
        }
        if provider == "antigravity" && let Some(text) = value_text(&record, "content")
            && let Some((_, text)) = text.split_once("<SYSTEM_MESSAGE>")
            && let Some((system, _)) = text.split_once("</SYSTEM_MESSAGE>")
            && system.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '\x60'))
                .map(|word| word.trim_end_matches([',', ';', ')']))
                .any(matches_workspace)
        {
            return true;
        }
    }
    false
}


#[cfg(test)]
mod tests {
    use super::*;

    fn output(root: &Path, provider: &str, id: &str, part: u32) -> PathBuf {
        part_path(&project_sessions_dir(root).join(provider).join(id), part)
    }

    #[test]
    fn jsonl_export_is_incremental_redacted_and_survives_truncation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("session.jsonl");
        fs::write(&src, concat!(
            r#"{"type":"user","message":{"content":"First prompt sk-abcdefghijklmnopqrstuvwxyz"}}"#, "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","text":"private reasoning"},{"type":"text","text":"Visible reply"},{"type":"tool_use","name":"read","input":{"path":"x"}}]}}"#, "\n",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"raw output"}]}}"#, "\n",
        ))?;
        let sync = || sync_active_session(dir.path(), "claude", "id", Some(&src), None);
        assert!(sync()?);
        assert!(!sync()?);
        let path = output(dir.path(), "claude", "id", 1);
        let before = fs::read_to_string(&path)?;
        assert!(before.contains("## Conversation Log"));
        assert!(before.contains("First prompt [REDACTED]"));
        assert!(before.contains("Visible reply"));
        assert!(before.contains("Tool call: read"));
        assert!(!before.contains("private reasoning") && !before.contains("raw output"));
        let mut append = File::options().append(true).open(&src)?;
        append.write_all(br#"{"type":"user","message":{"content":"Partial"#)?;
        assert!(!sync()?);
        writeln!(append, "{}", r#" turn"}}"#)?;
        assert!(sync()?);
        fs::write(&src, "{\"type\":\"user\",\"content\":\"After compaction\"}\n")?;
        assert!(sync()?);
        let after = fs::read_to_string(path)?;
        assert!(after.starts_with(&before));
        assert!(after.contains("Partial turn") && after.contains("After compaction"));
        assert!(!sync()?);
        Ok(())
    }

    #[test]
    fn rolls_parts_without_rewriting_sealed_history() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("session.jsonl");
        let mut file = File::create(&src)?;
        for index in 0..7 {
            writeln!(file, "{}", serde_json::json!({"role":"user","content":format!("{index} {}", "a".repeat(11_000))}))?;
        }
        let sync = || sync_active_session(dir.path(), "grok", "id", Some(&src), None);
        assert!(sync()?);
        let first = output(dir.path(), "grok", "id", 1);
        let second = output(dir.path(), "grok", "id", 2);
        let sealed = fs::read(&first)?;
        assert!(sealed.len() <= PART_BYTES);
        assert!(fs::read_to_string(&second)?.contains("- Part: 2"));
        fs::write(&src, "{\"role\":\"assistant\",\"content\":\"Resumed reply\"}\n")?;
        assert!(sync()?);
        assert_eq!(fs::read(first)?, sealed);
        assert!(fs::read_to_string(second)?.contains("Resumed reply"));
        Ok(())
    }

    #[test]
    fn codex_fallback_deduplicates_across_polls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("rollout.jsonl");
        let event = r#"{"type":"event_msg","payload":{"type":"user_message","message":"Repeated user prompt"}}"#;
        let response = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Repeated user prompt"}]}}"#;
        let sync = || sync_active_session(dir.path(), "codex", "id", Some(&src), None);
        fs::write(&src, format!("{event}\n"))?;
        assert!(sync()?);
        let mut file = File::options().append(true).open(&src)?;
        writeln!(file, "{response}")?;
        assert!(!sync()?);
        writeln!(file, "{response}\n{event}")?;
        assert!(sync()?);
        let exported = fs::read_to_string(output(dir.path(), "codex", "id", 1))?;
        assert_eq!(exported.matches("Repeated user prompt").count(), 2);
        Ok(())
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct ReasoningEnvGuard(Option<std::ffi::OsString>);
    impl ReasoningEnvGuard {
        fn set(val: Option<&str>) -> Self {
            let prev = std::env::var_os("NEMESIS8_SESSION_REASONING_SUMMARIES");
            unsafe {
                match val {
                    Some(v) => std::env::set_var("NEMESIS8_SESSION_REASONING_SUMMARIES", v),
                    None => std::env::remove_var("NEMESIS8_SESSION_REASONING_SUMMARIES"),
                }
            }
            Self(prev)
        }
    }
    impl Drop for ReasoningEnvGuard {
        fn drop(&mut self) {
            unsafe {
                match self.0.take() {
                    Some(v) => std::env::set_var("NEMESIS8_SESSION_REASONING_SUMMARIES", v),
                    None => std::env::remove_var("NEMESIS8_SESSION_REASONING_SUMMARIES"),
                }
            }
        }
    }

    #[test]
    fn antigravity_prefers_full_brain_log_and_gemini_accepts_snapshots() -> Result<()> {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _env = ReasoningEnvGuard::set(None);
        let dir = tempfile::tempdir()?;
        let short = dir.path().join("transcript.jsonl");
        fs::write(&short, "{\"type\":\"USER_INPUT\",\"content\":\"short version\"}\n")?;
        fs::write(dir.path().join("transcript_full.jsonl"), concat!(
            r#"{"type":"USER_INPUT","step_index":0,"content":"<SYSTEM_MESSAGE>hidden</SYSTEM_MESSAGE>"}"#, "\n",
            r#"{"type":"USER_INPUT","step_index":1,"content":"<SYSTEM_MESSAGE>hidden again</SYSTEM_MESSAGE><USER_REQUEST>real request</USER_REQUEST>"}"#, "\n",
            r#"{"type":"PLANNER_RESPONSE","step_index":2,"content":"visible plan","thinking":"published summary"}"#, "\n",
        ))?;
        assert!(sync_active_session(dir.path(), "antigravity", "id", Some(&short), None)?);
        let export = fs::read_to_string(output(dir.path(), "antigravity", "id", 1))?;
        assert!(export.contains("real request") && export.contains("visible plan"));
        assert!(export.contains("**[Reasoning summary]**:\npublished summary"));
        for omitted in ["short version", "hidden"] {
            assert!(!export.contains(omitted));
        }
        let gemini = dir.path().join("session.json");
        fs::write(&gemini, r#"{"messages":[{"type":"user","content":"Gemini prompt"},{"type":"gemini","content":"Gemini reply"}]}"#)?;
        assert!(sync_active_session(dir.path(), "gemini", "id", Some(&gemini), None)?);
        assert!(!sync_active_session(dir.path(), "gemini", "id", Some(&gemini), None)?);
        let export = fs::read_to_string(output(dir.path(), "gemini", "id", 1))?;
        assert!(export.contains("Gemini prompt") && export.contains("Gemini reply"));
        Ok(())
    }

    #[test]
    fn opencode_prefers_2x_parts_and_updates_growing_tail() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("opencode.db");
        let db = Connection::open(&path)?;
        db.execute_batch(r#"
            CREATE TABLE session_message (id TEXT, session_id TEXT, seq INTEGER, time_created INTEGER, type TEXT, data TEXT);
            CREATE TABLE session_part (session_id TEXT, message_id TEXT, ordinal INTEGER, type TEXT, data TEXT);
            INSERT INTO session_message VALUES
                ('u','modern',1,1,'user','{"text":"Modern prompt"}'),
                ('a','modern',2,2,'assistant','{"content":[{"type":"text","text":"Inline fallback"}]}'),
                ('b','modern',3,3,'assistant','{"content":[{"type":"text","text":"stale inline"}]}');
            INSERT INTO session_part VALUES
                ('modern','b',0,'reasoning','{"text":"private thought"}'),
                ('modern','b',1,'tool','{"name":"glob","state":{"input":{"pattern":"*.rs"},"output":"raw tool output"}}'),
                ('modern','b',2,'text','{"text":"Streaming"}');
        "#)?;
        let sync = || sync_active_session(dir.path(), "opencode2", "modern", None, Some((&path, "opencode")));
        assert!(sync()?);
        assert!(!sync()?);
        db.execute("UPDATE session_part SET data=? WHERE ordinal=2", [r#"{"text":"Streaming complete"}"#])?;
        assert!(sync()?);
        let export = fs::read_to_string(output(dir.path(), "opencode2", "modern", 1))?;
        for included in ["Modern prompt", "Inline fallback", "Tool call: glob", "Streaming complete"] {
            assert!(export.contains(included));
        }
        for omitted in ["stale inline", "private thought", "raw tool output", "Updated turn"] {
            assert!(!export.contains(omitted));
        }
        assert_eq!(export.matches("Streaming").count(), 1);
        Ok(())
    }

    #[test]
    fn backfill_is_project_scoped_and_chooses_the_newest_missing_session() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let db_dir = home.join(".local/share/opencode");
        fs::create_dir_all(&db_dir)?;
        let workspace = dir.path().join("project");
        fs::create_dir(&workspace)?;
        let db = Connection::open(db_dir.join("opencode.db"))?;
        db.execute_batch(r#"
            CREATE TABLE session (id TEXT, directory TEXT, version TEXT, time_updated INTEGER);
            CREATE TABLE session_v2 AS SELECT * FROM session WHERE 0;
            CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE part (message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
            INSERT INTO session VALUES ('old','/workspace/project','1.19.6',1),
                ('new','/workspace/project','1.19.6',2), ('moved','/workspace/project','1.19.6',3);
            INSERT INTO session_v2 VALUES ('moved','/workspace/other','2.4.3',4);
            INSERT INTO message VALUES ('a','old',1,'{"role":"user"}'),
                ('b','new',2,'{"role":"user"}'), ('c','moved',3,'{"role":"user"}');
            INSERT INTO part VALUES ('a','old',1,'{"type":"text","text":"Old prompt"}'),
                ('b','new',2,'{"type":"text","text":"New prompt"}'),
                ('c','moved',3,'{"type":"text","text":"Another project"}');
        "#)?;
        let sync = || backfill_workspace_sessions(&home, &workspace, None, "/workspace/project", 1);
        assert_eq!(sync(), 1);
        assert!(fs::read_to_string(output(&workspace, "opencode", "new", 1))?.contains("New prompt"));
        assert!(!output(&workspace, "opencode", "old", 1).exists());
        assert_eq!(sync(), 1);
        assert!(output(&workspace, "opencode", "old", 1).exists());
        assert_eq!(sync(), 0);
        assert!(!output(&workspace, "opencode2", "moved", 1).exists());
        Ok(())
    }

    #[test]
    fn hermes_keeps_visible_turns_and_tool_summaries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state.db");
        let db = Connection::open(&path)?;
        db.execute_batch(r#"
            CREATE TABLE messages (session_id TEXT, timestamp REAL, role TEXT, content TEXT, tool_calls TEXT);
            INSERT INTO messages VALUES ('id',1,'user','Hermes prompt',NULL),
                ('id',2,'assistant',NULL,'[{"function":{"name":"read","arguments":"{}"}}]'),
                ('id',3,'tool','raw tool result',NULL), ('other',4,'user','other session',NULL);
        "#)?;
        assert!(sync_active_session(dir.path(), "hermes", "id", None, Some((&path, "hermes")))?);
        let export = fs::read_to_string(output(dir.path(), "hermes", "id", 1))?;
        assert!(export.contains("Hermes prompt") && export.contains("Tool call: read"));
        assert!(!export.contains("raw tool result") && !export.contains("other session"));
        Ok(())
    }

    #[test]
    fn pending_parts_recover_once_after_an_interrupted_write() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("session.jsonl");
        fs::write(&src, "")?;
        let workspace = dir.path();
        let state = project_state_dir(workspace);
        let cursors = state.join("cursors");
        fs::create_dir_all(&cursors)?;
        let doc = header(workspace, "pi", "id", 1) + "\n**[User]**:\nRecovered prompt\n";
        let cursor = Cursor {
            pending: BTreeMap::from([(1, doc.clone())]),
            part: 1,
            ..Cursor::default()
        };
        save_cursor(&state, &cursors.join("pi-id.json"), &cursor)?;
        let sync = || sync_active_session(workspace, "pi", "id", Some(&src), None);
        assert!(sync()?);
        assert!(!sync()?);
        assert_eq!(fs::read_to_string(output(workspace, "pi", "id", 1))?, doc);
        Ok(())
    }

    #[test]
    fn redacts_supported_credentials_before_truncating() {
        let keys = [
            "sk-abcdefghijklmnopqrstuvwxyz", "ghp_abcdefghijklmnopqrstuvwxyz",
            "AIzaabcdefghijklmnopqrstuvwxyz1234", "AKIAABCDEFGHIJKLMNOP",
            "xoxb-session-credential", "Bearer abcdefghijklmnopqrstuvwxyz",
            "eyJheader.payload.signature",
        ];
        for key in keys {
            assert_eq!(redact(&format!("before {key}, after")), "before [REDACTED], after");
        }
        assert_eq!(bounded("Bearer 1234567890123456", 16), "[REDACTED]");
        assert!(safe_component("..").is_err());
        assert_ne!(safe_component("a/b").unwrap(), safe_component("a%2Fb").unwrap());
    }

    #[test]
    fn redacts_hyp_and_sk_underscore_credentials_and_truncates_utf8_cleanly() {
        let hyp = "hyp_0123456789abcdef";
        let sk_u = "sk_live_0123456789abcdefgh";
        assert_eq!(redact(&format!("k1={hyp} k2={sk_u}")), "k1=[REDACTED] k2=[REDACTED]");
        assert_eq!(redact("hyp_short sk_short"), "hyp_short sk_short");

        // Credentials straddling or right before the 4 KiB reasoning limit redact first.
        let near_boundary = format!("{}{}", "a".repeat(REASONING_BYTES - 10), hyp);
        let bounded_cred = bounded(&near_boundary, REASONING_BYTES);
        assert!(bounded_cred.ends_with("[REDACTED]"));
        assert!(!bounded_cred.contains("0123456789"));

        // Multibyte UTF-8 near 4 KiB truncates at a char boundary with ellipsis.
        let utf8_edge = format!("{}🦀tail", "a".repeat(REASONING_BYTES - 2));
        let truncated = bounded(&utf8_edge, REASONING_BYTES);
        assert!(truncated.ends_with('…'));
        assert!(!truncated.contains('🦀'));
        assert!(truncated.len() <= REASONING_BYTES + '…'.len_utf8());
    }

    #[test]
    fn grok_exports_non_empty_rs_summaries_and_omits_tco_empty_and_encrypted() -> Result<()> {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _env = ReasoningEnvGuard::set(None);

        let dir = tempfile::tempdir()?;
        let src = dir.path().join("chat_history.jsonl");
        fs::write(
            &src,
            concat!(
                r#"{"type":"reasoning","id":"tco_hidden","summary":[{"type":"summary_text","text":"Hidden tco thought"}],"encrypted_content":"CIPHER_TCO"}"#,
                "\n",
                r#"{"type":"reasoning","id":"rs_empty","summary":[{"type":"summary_text","text":"   "}],"encrypted_content":"CIPHER_EMPTY"}"#,
                "\n",
                r#"{"type":"reasoning","id":"rs_keep","summary":[{"type":"summary_text","text":"First check."},{"type":"summary_text","text":"Second check."}],"encrypted_content":"CIPHER_KEEP"}"#,
                "\n",
                r#"{"type":"assistant","content":"Grok final answer"}"#,
                "\n",
            ),
        )?;

        let mut cursor = Cursor::default();
        let extracted = file_turns(&src, "grok", &mut cursor)?;
        assert_eq!(extracted.len(), 2);
        assert_eq!(extracted[0].role, "Reasoning summary");
        assert_eq!(extracted[0].id.as_deref(), Some("reasoning:rs_keep"));
        assert_eq!(extracted[0].text, "First check.\n\nSecond check.");

        assert!(sync_active_session(dir.path(), "grok", "g1", Some(&src), None)?);
        let export = fs::read_to_string(output(dir.path(), "grok", "g1", 1))?;
        assert!(export.contains("**[Reasoning summary]**:\nFirst check.\n\nSecond check."));
        assert!(export.contains("Grok final answer"));
        for omitted in ["Hidden tco thought", "CIPHER_TCO", "CIPHER_EMPTY", "CIPHER_KEEP"] {
            assert!(!export.contains(omitted));
        }
        Ok(())
    }

    #[test]
    fn codex_and_sakana_export_reasoning_summaries_preserve_id_and_drop_raw_fields() -> Result<()> {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _env = ReasoningEnvGuard::set(None);

        for provider in ["codex", "sakana"] {
            let dir = tempfile::tempdir()?;
            let src = dir.path().join("rollout.jsonl");
            fs::write(
                &src,
                concat!(
                    r#"{"type":"response_item","payload":{"type":"reasoning","id":"rs_codex_1","summary":[{"type":"summary_text","text":"Alpha rationale"},{"type":"summary_text","text":"Beta rationale"}],"content":[{"type":"reasoning_text","text":"RAW_COT_PRIVATE"}],"encrypted_content":"ENC_SECRET"}}"#,
                    "\n",
                    r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Visible reply"}]}}"#,
                    "\n",
                ),
            )?;

            let mut cursor = Cursor::default();
            let extracted = file_turns(&src, provider, &mut cursor)?;
            assert_eq!(extracted.len(), 2, "{provider}");
            assert_eq!(extracted[0].role, "Reasoning summary");
            assert_eq!(
                extracted[0].id.as_deref(),
                Some("reasoning:rs_codex_1"),
                "Reasoning summary id must not be overwritten for {provider}"
            );
            assert_eq!(extracted[0].text, "Alpha rationale\n\nBeta rationale");

            assert!(sync_active_session(dir.path(), provider, "c1", Some(&src), None)?);
            let export = fs::read_to_string(output(dir.path(), provider, "c1", 1))?;
            assert!(export.contains("**[Reasoning summary]**:\nAlpha rationale\n\nBeta rationale"));
            assert!(export.contains("Visible reply"));
            for omitted in ["RAW_COT_PRIVATE", "ENC_SECRET"] {
                assert!(!export.contains(omitted));
            }
        }
        Ok(())
    }

    #[test]
    fn antigravity_emits_separate_reasoning_before_full_assistant_turn_and_supports_thinking_only_step() -> Result<()> {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _env = ReasoningEnvGuard::set(None);

        let dir = tempfile::tempdir()?;
        let log = dir.path().join("transcript_full.jsonl");
        let long_thought = "t".repeat(REASONING_BYTES + 250);
        let long_reply = format!("{}TAIL_MARKER", "v".repeat(10_500));
        let step1 = serde_json::json!({
            "type": "PLANNER_RESPONSE",
            "step_index": 1,
            "thinking": long_thought,
            "content": long_reply,
        });
        let step2 = serde_json::json!({
            "type": "PLANNER_RESPONSE",
            "step_index": 2,
            "thinking": "Thinking only without text or tools",
        });
        fs::write(&log, format!("{step1}\n{step2}\n"))?;

        assert!(sync_active_session(dir.path(), "antigravity", "agy1", Some(&log), None)?);
        let export = fs::read_to_string(output(dir.path(), "antigravity", "agy1", 1))?;
        let r_pos = export.find("**[Reasoning summary]**:").expect("reasoning heading");
        let a_pos = export.find("**[Assistant]**:").expect("assistant heading");
        assert!(r_pos < a_pos, "reasoning summary precedes assistant turn");
        assert!(export.contains(&format!("{}…", "t".repeat(REASONING_BYTES))));
        assert!(export.contains("TAIL_MARKER"), "Assistant turn retains full 12 KiB budget");
        assert!(export.contains("**[Reasoning summary]**:\nThinking only without text or tools"));
        Ok(())
    }

    #[test]
    fn reasoning_summaries_opt_out_skips_export_and_historical_backfill() -> Result<()> {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _env = ReasoningEnvGuard::set(Some("0"));

        // 1. Live file export omits reasoning for Antigravity, Codex, and Grok.
        let dir = tempfile::tempdir()?;
        let agy = dir.path().join("transcript_full.jsonl");
        fs::write(
            &agy,
            r#"{"type":"PLANNER_RESPONSE","step_index":1,"thinking":"Should hide thinking","content":"Visible agy"}"#,
        )?;
        assert!(sync_active_session(dir.path(), "antigravity", "a0", Some(&agy), None)?);
        let agy_out = fs::read_to_string(output(dir.path(), "antigravity", "a0", 1))?;
        assert!(agy_out.contains("Visible agy") && !agy_out.contains("Should hide thinking"));

        let grok = dir.path().join("chat_history.jsonl");
        fs::write(
            &grok,
            concat!(
                r#"{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"Hidden grok rationale"}]}"#,
                "\n",
                r#"{"type":"assistant","content":"Visible grok"}"#,
                "\n",
            ),
        )?;
        assert!(sync_active_session(dir.path(), "grok", "g0", Some(&grok), None)?);
        let grok_out = fs::read_to_string(output(dir.path(), "grok", "g0", 1))?;
        assert!(grok_out.contains("Visible grok") && !grok_out.contains("Hidden grok rationale"));

        // 2. Historical backfill respects case-insensitive "FALSE".
        drop(_env);
        let _env_false = ReasoningEnvGuard::set(Some("FALSE"));
        let home = dir.path().join("home");
        let sess_dir = home.join(".codex/sessions/2026");
        let workspace = dir.path().join("proj");
        fs::create_dir_all(&sess_dir)?;
        fs::create_dir_all(&workspace)?;
        let sid = "019cd9b9-3ed0-7860-80f9-ba500208bdde";
        let rollout = sess_dir.join(format!("rollout-2026-12-03T10-00-00-{sid}.jsonl"));
        fs::write(
            &rollout,
            format!(
                "{}\n{}\n{}\n",
                serde_json::json!({
                    "type": "session_meta",
                    "payload": { "id": sid, "cwd": "/workspace/proj" }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "reasoning",
                        "id": "rs_backfill",
                        "summary": [{"type": "summary_text", "text": "Opted out backfill rationale"}]
                    }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "Backfilled visible reply"}]
                    }
                }),
            ),
        )?;

        assert_eq!(
            backfill_workspace_sessions(&home, &workspace, None, "/workspace/proj", 4),
            1
        );
        let exported = fs::read_to_string(output(&workspace, "codex", sid, 1))?;
        assert!(exported.contains("Backfilled visible reply"));
        assert!(!exported.contains("Opted out backfill rationale"));
        Ok(())
    }
}
