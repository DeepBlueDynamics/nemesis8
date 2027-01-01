use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

/// Session metadata
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SessionInfo {
    pub id: String,
    pub path: String,
    pub created: Option<String>,
    pub modified: Option<String>,
    pub size_bytes: u64,
    pub line_count: usize,
    pub workspace: Option<String>,
    /// Provider that owns this session's directory (codex, gemini,
    /// antigravity, etc.). Populated after listing by matching path
    /// against the registry's per-provider session_dirs. Older clients
    /// reading the JSON form will tolerate it via serde(default).
    #[serde(default)]
    pub provider: Option<String>,
    /// The remote gateway this session was listed from (`[[remotes]]` name);
    /// `None` for a session on this machine. Set by the lister, never on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// Tag each session with the provider whose session_dir contains its path.
/// Caller-side step (kept out of list_sessions itself so session.rs doesn't
/// have to know about the provider registry layout).
pub fn annotate_providers(sessions: &mut [SessionInfo], dir_to_provider: &[(String, String)]) {
    for s in sessions.iter_mut() {
        if s.provider.is_some() {
            continue;
        }
        let s_path = Path::new(&s.path);
        for (dir, provider) in dir_to_provider {
            if s_path.starts_with(Path::new(dir)) {
                s.provider = Some(provider.clone());
                break;
            }
        }
    }
}

/// List all sessions from the given directories
pub fn list_sessions(session_dirs: &[&str]) -> Result<Vec<SessionInfo>> {
    // Fold in any workspace markers the container-side entry left for sessions
    // whose host recorder was killed before it could stamp them (antigravity).
    reconcile_workspace_markers();

    let mut sessions = Vec::new();

    for dir in session_dirs {
        let dir_path = Path::new(dir);
        if !dir_path.is_dir() {
            continue;
        }
        collect_sessions(dir_path, &mut sessions)?;
    }

    // Sort by modified time (newest first), preferring per-container isolated DBs
    // on timestamp ties, then deduplicate by session ID so a session resumed into
    // a container-local SQLite clone never appears twice alongside its older source DB.
    sessions.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| {
                let a_isolated = a.path.contains("/containers/") || a.path.contains("\\containers\\");
                let b_isolated = b.path.contains("/containers/") || b.path.contains("\\containers\\");
                b_isolated.cmp(&a_isolated)
            })
    });
    let mut seen = std::collections::HashSet::new();
    sessions.retain(|s| seen.insert(s.id.clone()));

    Ok(sessions)
}

/// The set of session ids currently present in `session_dirs`. Snapshot this
/// before launching a container and diff it after the container exits to find
/// exactly which session(s) the run created — so the workspace gets recorded
/// for *those*, not every unindexed session. Critical for binary providers
/// (antigravity `.pb`/`.db`) whose workspace comes only from the index, never
/// the file.
pub fn session_id_set(session_dirs: &[&str]) -> std::collections::HashSet<String> {
    list_sessions(session_dirs)
        .map(|v| v.into_iter().map(|s| s.id).collect())
        .unwrap_or_default()
}

/// Find a session by ID. Accepts:
///   - The full UUID (exact match wins).
///   - A suffix — typically the last 5 chars of the UUID.
///   - A prefix — typically the first 5 chars of the UUID.
///
/// If both prefix and suffix match the same session, that's the result.
/// If they match different sessions, prefix wins (since prefixes are the
/// more conventional short-ID form). Ambiguous matches return the most
/// recent session with a warning.
pub fn find_session(id: &str, session_dirs: &[&str]) -> Result<Option<SessionInfo>> {
    let all = list_sessions(session_dirs)?;

    // Try exact match first
    if let Some(s) = all.iter().find(|s| s.id == id) {
        return Ok(Some(s.clone()));
    }

    let needle = id.to_lowercase();

    // Try prefix match (first N chars)
    let prefix_matches: Vec<_> = all
        .iter()
        .filter(|s| s.id.to_lowercase().starts_with(&needle))
        .collect();

    if !prefix_matches.is_empty() {
        if prefix_matches.len() > 1 {
            tracing::warn!(
                matches = prefix_matches.len(),
                prefix = %needle,
                "ambiguous session ID prefix, returning most recent"
            );
        }
        return Ok(Some(prefix_matches[0].clone()));
    }

    // Try suffix match (last N chars)
    let suffix_matches: Vec<_> = all
        .iter()
        .filter(|s| s.id.to_lowercase().ends_with(&needle))
        .collect();

    match suffix_matches.len() {
        0 => Ok(None),
        1 => Ok(Some(suffix_matches[0].clone())),
        n => {
            tracing::warn!(
                matches = n,
                suffix = %needle,
                "ambiguous session ID suffix, returning most recent"
            );
            Ok(Some(suffix_matches[0].clone()))
        }
    }
}

/// Recursively collect session files from a directory. Recognizes:
///   .jsonl  — codex / gemini
///   .pb     — antigravity (legacy protobuf-encoded conversations)
///   .db     — antigravity (newer SQLite conversation store; replaced .pb ~2026-06)
fn collect_sessions(dir: &Path, sessions: &mut Vec<SessionInfo>) -> Result<()> {
    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("reading session dir {}", dir.display()))?;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_sessions(&path, sessions)?;
        } else if path.extension().is_some_and(|ext| ext == "jsonl" || ext == "pb" || ext == "db") {
            let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if let Some(decl) = session_layout().dbs.iter().find(|d| {
                d.file == filename
                    && (d.parent.is_empty()
                        || path
                            .parent()
                            .and_then(|p| p.file_name())
                            .is_some_and(|n| n == d.parent.as_str()))
            }) {
                let read = match decl.reader.as_str() {
                    "opencode" => read_opencode_db_sessions(&path, sessions),
                    "hermes" => read_hermes_db_sessions(&path, &decl.provider, sessions),
                    other => {
                        tracing::warn!("unknown session_db_reader {other:?} for {}", decl.provider);
                        Ok(())
                    }
                };
                if let Err(e) = read {
                    tracing::warn!("Failed to read {} sessions from {}: {}", decl.provider, path.display(), e);
                }
            } else if let Some(info) = parse_session_file(&path) {
                sessions.push(info);
            }
        }
    }

    Ok(())
}

/// Session-file layouts DECLARED by provider TOMLs (hooks.session_canonical_
/// file / session_db_*). No provider names or file layouts live in this file —
/// only the generic walkers and the schema engines the TOMLs dispatch to.
struct SessionDbDecl {
    file: String,
    parent: String,
    reader: String,
    provider: String,
}
struct SessionLayout {
    canonical_files: Vec<String>,
    dbs: Vec<SessionDbDecl>,
}
fn session_layout() -> &'static SessionLayout {
    use std::sync::OnceLock;
    static LAYOUT: OnceLock<SessionLayout> = OnceLock::new();
    LAYOUT.get_or_init(|| {
        let reg = crate::provider_registry::ProviderRegistry::load();
        let mut canonical_files = Vec::new();
        let mut dbs = Vec::new();
        for def in reg.all() {
            let h = &def.provider.hooks;
            if !h.session_canonical_file.is_empty() {
                canonical_files.push(h.session_canonical_file.clone());
            }
            if !h.session_db_file.is_empty() {
                dbs.push(SessionDbDecl {
                    file: h.session_db_file.clone(),
                    parent: h.session_db_parent.clone(),
                    reader: h.session_db_reader.clone(),
                    provider: def.provider.name.clone(),
                });
            }
        }
        SessionLayout { canonical_files, dbs }
    })
}

/// Extract session info from a .jsonl file path
fn parse_session_file(path: &Path) -> Option<SessionInfo> {
    let filename = path.file_name()?.to_str()?;

    // Session files are named like:
    // Codex:  rollout-2026-02-21T00-02-09-019c7d80-f629-7452-b38c-ac4ab228d44d.jsonl
    // Gemini: session-2026-04-28T08-24-df09c16b.jsonl
    // Providers may DECLARE a canonical per-session file living inside a
    // uuid-named dir (hooks.session_canonical_file — grok): the id is the
    // parent dir; sibling state files fall through to extract_session_id
    // and are rejected by its wordy-stem gate.
    let raw_id = if session_layout().canonical_files.iter().any(|c| c == filename) {
        match path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .filter(|n| is_uuid_format(n))
        {
            Some(parent_uuid) => parent_uuid.to_string(),
            None => extract_session_id(filename)?,
        }
    } else {
        extract_session_id(filename)?
    };

    // For Gemini short IDs (8 hex chars), resolve the full UUID from tool-outputs sibling
    let session_id = if raw_id.len() == 8 && raw_id.chars().all(|c| c.is_ascii_hexdigit()) {
        resolve_full_gemini_uuid(path, &raw_id).unwrap_or(raw_id)
    } else {
        raw_id
    };

    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()
        .map(|t| {
            let dt: chrono::DateTime<chrono::Utc> = t.into();
            dt.to_rfc3339()
        });
    let created = metadata
        .created()
        .ok()
        .map(|t| {
            let dt: chrono::DateTime<chrono::Utc> = t.into();
            dt.to_rfc3339()
        });

    let size_bytes = metadata.len();

    // Count lines without reading entire file into memory.
    // Skip for binary (.pb protobuf / .db SQLite) files — line count is meaningless.
    let line_count = if path.extension().is_some_and(|ext| ext == "pb" || ext == "db") {
        0
    } else {
        count_lines(path).unwrap_or(0)
    };

    // Read workspace — index first, then session file
    let workspace = read_session_workspace(path, &session_id);

    Some(SessionInfo {
        id: session_id,
        path: path.to_string_lossy().to_string(),
        created,
        modified,
        size_bytes,
        line_count,
        workspace,
        provider: None,
        host: None,
    })
}

/// Extract UUID from a session filename.
///
/// Handles three formats:
///   Codex:        rollout-2026-02-21T00-02-09-019c7d80-f629-7452-b38c-ac4ab228d44d.jsonl
///   Gemini:       session-2026-04-28T08-24-df09c16b.jsonl  (only 8-char prefix stored in name)
///   Antigravity:  29f0caa1-dda9-41e5-91c3-f2176bd9bd6e.pb / .db  (filename IS the UUID)
fn extract_session_id(filename: &str) -> Option<String> {
    let stripped = filename
        .trim_end_matches(".jsonl")
        .trim_end_matches(".pb")
        .trim_end_matches(".db");

    // Full UUID at end (Codex format)
    if stripped.len() >= 36 {
        let candidate = &stripped[stripped.len() - 36..];
        if is_uuid_format(candidate) {
            return Some(candidate.to_string());
        }
    }

    // Any filename ending in -<8hex> carries a short ID (provider-agnostic heuristic)
    if let Some((_, short_id)) = stripped.rsplit_once('-') {
        if short_id.len() == 8 && short_id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(short_id.to_string());
        }
    }

    // Fallback: the whole filename stem — but ONLY when it plausibly IS an id.
    // Providers keep internal state files alongside sessions (grok ≥ Aug 2026:
    // prompt_history.jsonl, events, updates, rewind_points, hunk_records in the
    // same tree), and an unconditional fallback turned every one of them into a
    // phantom session in the picker. Real ids that reach this fallback are
    // machine-generated (long, digit-bearing); plain English words are state
    // files, not sessions.
    if stripped.len() >= 12 && stripped.chars().any(|c| c.is_ascii_digit()) {
        return Some(stripped.to_string());
    }
    None
}

/// Provider-declared workspace probes (hooks.workspace_probes): each provider
/// TOML names where IT records a session's workspace — path templates
/// relative to the session file's dir, `{id}` substituted (e.g. antigravity's
/// brain transcript). NO provider layouts are known to this file; session.rs
/// only runs the generic engine: first existing probe file, 16 KB scan for a
/// `/workspace/<dir>` mention, mapped to a host path where possible.
fn probe_workspace(path: &Path, session_id: &str) -> Option<String> {
    use std::sync::OnceLock;
    static PROBES: OnceLock<Vec<String>> = OnceLock::new();
    let probes = PROBES.get_or_init(|| {
        crate::provider_registry::ProviderRegistry::load()
            .all()
            .flat_map(|d| d.provider.hooks.workspace_probes.clone())
            .collect()
    });
    let base = path.parent()?;
    let read_head = |p: &Path| -> Option<String> {
        use std::io::Read;
        let mut f = std::fs::File::open(p).ok()?;
        let mut buf = vec![0u8; 16384];
        let n = f.read(&mut buf).unwrap_or(0);
        Some(String::from_utf8_lossy(&buf[..n]).into_owned())
    };
    for template in probes {
        let rel = template.replace("{id}", session_id);
        // Exact templated path first; then tolerate a filename PREFIX — omp names
        // its sessions `<timestamp>_<id>.jsonl`, so a plain `{id}` template can't
        // hit the file. Fall back to globbing the session dir for an entry whose
        // name contains the id (and matches the template's extension).
        let text = read_head(&base.join(&rel)).or_else(|| {
            let want_ext = Path::new(&rel).extension().map(|e| e.to_os_string());
            std::fs::read_dir(base).ok()?.flatten().find_map(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                let ext_ok = want_ext
                    .as_ref()
                    .map_or(true, |w| Path::new(&*name).extension() == Some(w.as_os_str()));
                if name.contains(session_id) && ext_ok && e.path().is_file() {
                    read_head(&e.path())
                } else {
                    None
                }
            })
        });
        if let Some(text) = text {
            if let Some(ws) = first_workspace_mention(&text) {
                return resolve_container_workspace(&ws).or(Some(ws));
            }
        }
    }
    None
}

/// First `/workspace/<name>` token in a text blob.
fn first_workspace_mention(s: &str) -> Option<String> {
    let i = s.find("/workspace/")?;
    let name: String = s[i + "/workspace/".len()..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    (!name.is_empty()).then(|| format!("/workspace/{name}"))
}

/// For Gemini-format files (8-char UUID prefix in name), look for the full UUID in the
/// sibling tool-outputs directory: `../tool-outputs/session-<full-uuid>`.
fn resolve_full_gemini_uuid(path: &Path, short_prefix: &str) -> Option<String> {
    let chats_dir = path.parent()?;
    let tool_outputs = chats_dir.parent()?.join("tool-outputs");
    if !tool_outputs.is_dir() {
        return None;
    }
    for entry in std::fs::read_dir(&tool_outputs).ok()?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // e.g. session-df09c16b-3dbc-4e31-8e17-06f9b6cd552c
        if let Some(rest) = name.strip_prefix("session-") {
            if rest.starts_with(short_prefix) && is_uuid_format(rest) {
                return Some(rest.to_string());
            }
        }
    }
    None
}

fn is_uuid_format(s: &str) -> bool {
    if s.len() != 36 {
        return false;
    }
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let expected_lens = [8, 4, 4, 4, 12];
    for (part, &expected) in parts.iter().zip(&expected_lens) {
        if part.len() != expected || !part.chars().all(|c| c.is_ascii_hexdigit()) {
            return false;
        }
    }
    true
}

/// Path to the session workspace index
fn workspace_index_path() -> std::path::PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".nemesis8")
        .join("session-workspaces.json")
}

/// Load the session workspace index: session_id -> host_workspace
fn load_workspace_index() -> HashMap<String, String> {
    let path = workspace_index_path();
    if let Ok(data) = std::fs::read_to_string(&path) {
        serde_json::from_str(&data).unwrap_or_default()
    } else {
        HashMap::new()
    }
}

/// Record a session's host workspace in the index
pub fn record_session_workspace(session_id: &str, host_workspace: &str) {
    let path = workspace_index_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let mut index = load_workspace_index();

    // WRITE-ONCE for real paths. A session's origin workspace is immutable, but
    // the session lives in a SHARED provider dir (~/.gemini/…, ~/.codex/…), so
    // every concurrent n8 instance's recorder sees a newly-created session and
    // would stamp its OWN workspace onto it — last writer wins, misattributing
    // a sibling's session (observed: a session born in `dspy` overwritten to
    // `research` by another pane). Refuse to overwrite an existing REAL host
    // path with a different one; only fill in a missing/placeholder record.
    // (Not a full cure — the first writer under a tight race can still be a
    // sibling — but it stops the far more common post-hoc clobber. The complete
    // fix needs per-container session-id correlation; see the tracking issue.)
    if let Some(existing) = index.get(session_id) {
        let is_placeholder = existing.is_empty() || existing == "/workspace";
        if !is_placeholder && existing != host_workspace {
            return;
        }
    }

    index.insert(session_id.to_string(), host_workspace.to_string());
    if let Ok(json) = serde_json::to_string_pretty(&index) {
        std::fs::write(&path, json).ok();
    }
}

/// Recursively collect session ids from files under `dir` (same `extract_session_id`
/// the listing uses, so keys match). Used by the container-side `nemesis8-entry`
/// to snapshot a provider's session dir before/after a run and attribute the
/// workspace to the id(s) that appeared. Filename-only (no content read) — fast.
pub fn scan_session_ids(dir: &Path) -> std::collections::HashSet<String> {
    fn walk(dir: &Path, ids: &mut std::collections::HashSet<String>, depth: u8) {
        if depth > 6 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, ids, depth + 1);
            } else if let Some(id) = scan_id_for_path(&p) {
                ids.insert(id);
            }
        }
    }
    let mut ids = std::collections::HashSet::new();
    walk(dir, &mut ids, 0);
    ids
}

/// The session id a file under a provider's session dir stands for, by the
/// same rules the listing uses: a declared canonical per-session file (grok's
/// `chat_history.jsonl`) names its uuid parent dir; otherwise the id is read
/// from the file name. Only `.jsonl` / `.pb` / `.db` files count (not agy's
/// `cli-<ts>.log`), and only ids that look like session ids are returned —
/// grok's `memtrace/1790270046-43.jsonl` passed the loose digit fallback and
/// was announced to the terminal as the session.
fn scan_id_for_path(p: &Path) -> Option<String> {
    let name = p.file_name()?.to_str()?;
    let id = if session_layout().canonical_files.iter().any(|c| c == name) {
        p.parent()?
            .file_name()?
            .to_str()
            .filter(|n| is_uuid_format(n))
            .map(str::to_string)?
    } else {
        let is_session_file = name.ends_with(".jsonl") || name.ends_with(".pb") || name.ends_with(".db");
        if !is_session_file {
            return None;
        }
        extract_session_id(name)?
    };
    looks_like_session_id(&id).then_some(id)
}

/// Does `id` look like something a provider would call a session id? A UUID,
/// gemini's 8-hex short id, or a long machine id with at least one letter
/// (opencode's `ses_…`). Rejects state-file stems such as `1790270046-43`.
pub fn looks_like_session_id(id: &str) -> bool {
    if is_uuid_format(id) {
        return true;
    }
    if id.len() == 8 && id.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    id.len() >= 16
        && id.chars().any(|c| c.is_ascii_alphabetic())
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The sqlite session store a provider declares (`session_db_file` under one
/// of its `session_dirs`, with the guard that its parent dir is named
/// `session_db_parent`), if it exists under `home`.
pub fn provider_session_db(
    home: &Path,
    session_dirs: &[String],
    db_file: &str,
    db_parent: &str,
) -> Option<std::path::PathBuf> {
    if db_file.trim().is_empty() {
        return None;
    }
    session_dirs
        .iter()
        .map(|d| home.join(d.trim()).join(db_file))
        .find(|p| {
            p.is_file()
                && (db_parent.is_empty()
                    || p.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str()) == Some(db_parent))
        })
}

fn sqlite_effective_mtime(db: &Path) -> std::time::SystemTime {
    let base = std::fs::metadata(db)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::UNIX_EPOCH);
    let mut wal_os = db.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal = std::fs::metadata(Path::new(&wal_os))
        .and_then(|m| m.modified())
        .unwrap_or(std::time::UNIX_EPOCH);
    base.max(wal)
}

/// All sqlite session stores matching a provider's declaration under `home`:
/// both isolated per-container `<session_dir>/containers/<agent>/<db_parent>/<db_file>`
/// stores and the legacy shared `<session_dir>/<db_file>`, ordered newest-write first
/// (consulting `.db-wal` mtime as well, with per-container DBs winning ties).
pub fn provider_session_dbs(
    home: &Path,
    session_dirs: &[String],
    db_file: &str,
    db_parent: &str,
) -> Vec<std::path::PathBuf> {
    if db_file.trim().is_empty() {
        return Vec::new();
    }
    let matches_parent = |p: &Path| {
        db_parent.is_empty()
            || p.parent()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                == Some(db_parent)
    };
    let mut found: Vec<(std::time::SystemTime, bool, std::path::PathBuf)> = Vec::new();
    for dir in session_dirs {
        let root_dir = home.join(dir.trim());
        let containers_dir = root_dir.join("containers");
        if let Ok(entries) = std::fs::read_dir(&containers_dir) {
            for entry in entries.flatten() {
                let slot = entry.path();
                if !slot.is_dir() {
                    continue;
                }
                let candidate = if db_parent.is_empty() {
                    slot.join(db_file)
                } else {
                    slot.join(db_parent).join(db_file)
                };
                if candidate.is_file() && matches_parent(&candidate) {
                    found.push((sqlite_effective_mtime(&candidate), true, candidate));
                }
            }
        }
        let legacy = root_dir.join(db_file);
        if legacy.is_file() && matches_parent(&legacy) {
            found.push((sqlite_effective_mtime(&legacy), false, legacy));
        }
    }
    found.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    found.into_iter().map(|(_, _, p)| p).collect()
}

/// Locate the most recently updated SQLite session DB in `dbs` containing `target_id`
/// (exact match first across all `dbs`, then case-insensitive prefix match, then
/// suffix match, mirroring `find_session`).
pub fn find_session_db_containing_id(
    dbs: &[std::path::PathBuf],
    reader: &str,
    target_id: &str,
) -> Option<std::path::PathBuf> {
    let needle = target_id.trim();
    if needle.is_empty() {
        return None;
    }
    let per_db: Vec<(&std::path::PathBuf, std::collections::HashSet<String>)> = dbs
        .iter()
        .map(|db| (db, scan_db_session_ids(db, reader, None)))
        .collect();
    if let Some((db, _)) = per_db.iter().find(|(_, ids)| ids.contains(needle)) {
        return Some((*db).clone());
    }
    let lower = needle.to_lowercase();
    if let Some((db, _)) = per_db
        .iter()
        .find(|(_, ids)| ids.iter().any(|id| id.to_lowercase().starts_with(&lower)))
    {
        return Some((*db).clone());
    }
    per_db
        .iter()
        .find(|(_, ids)| ids.iter().any(|id| id.to_lowercase().ends_with(&lower)))
        .map(|(db, _)| (*db).clone())
}

/// Session ids in a provider's sqlite store (`session_db_reader`: "opencode" or
/// "hermes"), optionally only those the provider recorded for `directory` —
/// the container workspace, so a shared db doesn't hand one container another
/// container's new session. Read-only; any error yields an empty set, so a
/// poller can call it every tick.
pub fn scan_db_session_ids(db_path: &Path, reader: &str, directory: Option<&str>) -> std::collections::HashSet<String> {
    let mut ids = std::collections::HashSet::new();
    if !matches!(reader, "opencode" | "hermes") {
        return ids;
    }
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return ids;
    };
    if reader == "opencode" {
        let want = directory.map(|dir| dir.trim_end_matches('/'));
        return read_opencode_rows(&conn)
            .unwrap_or_default()
            .into_iter()
            .filter(|row| {
                want.is_none() || row.directory.as_deref().map(|dir| dir.trim_end_matches('/')) == want
            })
            .map(|row| row.id)
            .collect();
    }
    let Ok(mut stmt) = conn.prepare("SELECT id, cwd FROM sessions WHERE archived = 0") else { return ids };
    let Ok(mut rows) = stmt.query([]) else { return ids };
    let want = directory.map(|d| d.trim_end_matches('/'));
    while let Ok(Some(row)) = rows.next() {
        let Ok(Some(id)) = row.get::<_, Option<String>>(0) else { continue };
        if let Some(want) = want {
            let dir: Option<String> = row.get(1).ok().flatten();
            if dir.as_deref().map(|d| d.trim_end_matches('/')) != Some(want) {
                continue;
            }
        }
        ids.insert(id);
    }
    ids
}

/// Directory holding container-written workspace markers (host view).
/// The container writes `<its $HOME>/.n8/session-workspaces/<id>`; its `$HOME`
/// (`/opt/nemesis8`) is the SAME mounted volume as the host's `data_home()`, so
/// both sides address one physical dir.
fn workspace_marker_dir() -> std::path::PathBuf {
    crate::paths::data_home().join(".n8").join("session-workspaces")
}

/// Write a per-session workspace marker under `base`/.n8/session-workspaces/<id>.
/// The container-side entry calls this with `base = $HOME` after its agent exits
/// — it outlives the host attach that a pane-kill destroys, so binary-session
/// providers (antigravity) whose workspace lives ONLY in the index still get one.
/// Best-effort; refuses the bare `/workspace` placeholder.
pub fn write_workspace_marker(base: &Path, session_id: &str, workspace: &str) {
    let ws = workspace.trim();
    if ws.is_empty() || ws == "/workspace" {
        return;
    }
    let safe: String = session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if safe.is_empty() {
        return;
    }
    let dir = base.join(".n8").join("session-workspaces");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let _ = std::fs::write(dir.join(safe), ws);
}

/// Promote container-written workspace markers into the persistent index, then
/// delete them. `record_session_workspace` keeps its write-once guard, so a
/// marker never clobbers a real recorded path. Called once at listing time.
pub fn reconcile_workspace_markers() {
    let dir = workspace_marker_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    for e in rd.flatten() {
        let path = e.path();
        if !path.is_file() {
            continue;
        }
        let Some(id) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
            continue;
        };
        if let Ok(ws) = std::fs::read_to_string(&path) {
            let ws = ws.trim();
            if !ws.is_empty() {
                record_session_workspace(&id, ws);
            }
        }
        // Consumed (promoted or redundant/unreadable) — clear it either way.
        let _ = std::fs::remove_file(&path);
    }
}

/// Read workspace path — checks index first, then session file metadata
fn read_session_workspace(path: &Path, session_id: &str) -> Option<String> {
    // Provider self-recorded truth BEFORE the index (see hooks.workspace_probes
    // in providers/*.toml): racing host-side recorders can poison the index —
    // every live n8 instance claims each new session for ITS OWN workspace.
    if let Some(ws) = probe_workspace(path, session_id) {
        return Some(ws);
    }

    // Check the workspace index (host paths)
    let index = load_workspace_index();
    if let Some(ws) = index.get(session_id) {
        return Some(ws.clone());
    }

    // Fall back to extracting workspace from path segments
    if let Some(ws) = resolve_workspace_from_path(path) {
        return Some(ws);
    }

    // Fall back to reading cwd from session_meta
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let first_line = reader.lines().next()?.ok()?;
    let v: serde_json::Value = serde_json::from_str(&first_line).ok()?;
    v.get("payload")
        .and_then(|p| p.get("cwd"))
        .and_then(|c| c.as_str())
        .map(|s| s.to_string())
}

fn count_lines(path: &Path) -> Result<usize> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path)?;
    let reader = BufReader::new(file);
    Ok(reader.lines().count())
}

/// Print sessions in a human-readable table format, with optional filter.
/// `query` matches (case-insensitively) against session ID or workspace path.
pub fn print_sessions(sessions: &[SessionInfo], query: Option<&str>) {
    let filtered: Vec<&SessionInfo> = match query {
        Some(q) => {
            let q = q.to_lowercase();
            sessions
                .iter()
                .filter(|s| {
                    s.id.to_lowercase().contains(&q)
                        || s.workspace
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&q)
                })
                .collect()
        }
        None => sessions.iter().collect(),
    };

    if filtered.is_empty() {
        println!("No sessions found.");
        return;
    }

    println!(
        "{:<38}  {:<12}  {:<19}  {:>8}  {:>6}  {}",
        "SESSION ID", "PROVIDER", "MODIFIED", "SIZE", "LINES", "WORKSPACE"
    );
    println!("{}", "-".repeat(110));

    for s in &filtered {
        let modified = s
            .modified
            .as_deref()
            .map(|m| &m[..m.len().min(19)])
            .unwrap_or("unknown");
        let size = format_size(s.size_bytes);
        let ws = s.workspace.as_deref().unwrap_or("");
        let provider = s.provider.as_deref().unwrap_or("-");
        println!(
            "{:<38}  {:<12}  {:<19}  {:>8}  {:>6}  {}",
            s.id, provider, modified, size, s.line_count, ws
        );
    }

    println!("  ({} sessions)", filtered.len());
}

pub fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Normalize a recorded workspace for DISPLAY to the container mount path
/// `/workspace/<name>`. The index stores host paths (needed to remount on
/// resume), and codex sessions carry a `/workspace/...` cwd — this collapses
/// both to one consistent form. Empty/`/workspace` → "—".
pub fn display_workspace(ws: Option<&str>) -> String {
    let raw = ws.unwrap_or("").trim();
    if raw.is_empty() || raw == "/workspace" {
        return "—".to_string();
    }
    if raw.starts_with("/workspace/") {
        return raw.to_string();
    }
    // Host path (Windows or POSIX) → /workspace/<basename>.
    let base = raw
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(raw);
    format!("/workspace/{base}")
}

/// Compact `MM-DD HH:MM` for a session table cell, from an RFC3339 timestamp.
/// Empty string when absent/unparseable.
pub fn compact_time(rfc3339: Option<&str>) -> String {
    rfc3339
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.format("%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// How long a session ran (`created` → `modified`), humanized: `8s` / `12m` /
/// `1h4m` / `2d3h`. "—" when either bound is missing.
pub fn duration_str(created: Option<&str>, modified: Option<&str>) -> String {
    let parse = |s: Option<&str>| {
        s.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp())
    };
    let (Some(a), Some(b)) = (parse(created), parse(modified)) else {
        return "—".to_string();
    };
    let secs = (b - a).max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

/// Expand session dir patterns relative to `base`.
///
/// Patterns are relative to the data home (`~/.nemesis8/home`) and may contain one `*` wildcard
/// that matches a single directory level:
/// - `".codex/sessions"` → one concrete dir
/// - `".gemini/tmp/*/chats"` → one dir per workspace subdir
pub fn expand_session_dirs(base: &Path, patterns: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    for pattern in patterns {
        if let Some((prefix, suffix)) = pattern.split_once("/*/") {
            let parent = base.join(prefix);
            if let Ok(entries) = std::fs::read_dir(&parent) {
                for entry in entries.flatten() {
                    let candidate = entry.path().join(suffix);
                    if candidate.is_dir() {
                        result.push(candidate.to_string_lossy().to_string());
                    }
                }
            }
        } else {
            let candidate = base.join(pattern);
            if candidate.is_dir() {
                result.push(candidate.to_string_lossy().to_string());
            }
        }
    }
    result
}

fn format_epoch_ms(ms: i64) -> Option<String> {
    use chrono::TimeZone;
    match chrono::Utc.timestamp_millis_opt(ms) {
        chrono::LocalResult::Single(dt) => Some(dt.to_rfc3339()),
        chrono::LocalResult::Ambiguous(dt, _) => Some(dt.to_rfc3339()),
        chrono::LocalResult::None => None,
    }
}

fn format_epoch_secs(secs: f64) -> Option<String> {
    use chrono::TimeZone;
    let ms = (secs * 1000.0) as i64;
    match chrono::Utc.timestamp_millis_opt(ms) {
        chrono::LocalResult::Single(dt) => Some(dt.to_rfc3339()),
        chrono::LocalResult::Ambiguous(dt, _) => Some(dt.to_rfc3339()),
        chrono::LocalResult::None => None,
    }
}

fn find_host_workspace_for_name(name: &str) -> Option<String> {
    // 1. Current workspace parent
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(name)) {
            return Some(cwd.to_string_lossy().to_string());
        }
        if let Some(parent) = cwd.parent() {
            let candidate = parent.join(name);
            if candidate.is_dir() {
                return Some(candidate.to_string_lossy().to_string());
            }
        }
    }

    // 2. Parents of workspaces in session-workspaces.json
    let index = load_workspace_index();
    for ws_path in index.values() {
        let p = Path::new(ws_path);
        if p.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(name)) {
            if p.is_dir() {
                return Some(p.to_string_lossy().to_string());
            }
        }
        if let Some(parent) = p.parent() {
            let candidate = parent.join(name);
            if candidate.is_dir() {
                return Some(candidate.to_string_lossy().to_string());
            }
        }
    }

    // 3. Home directory
    if let Some(home) = dirs::home_dir() {
        let candidate = home.join(name);
        if candidate.is_dir() {
            return Some(candidate.to_string_lossy().to_string());
        }
    }

    None
}

fn resolve_container_workspace(container_ws: &str) -> Option<String> {
    if container_ws.is_empty() {
        return None;
    }
    let name = container_ws
        .split('/')
        .last()?
        .split('\\')
        .last()?;
    if name.is_empty() || name == "workspace" {
        return None;
    }
    find_host_workspace_for_name(name)
}

fn resolve_workspace_from_path(path: &Path) -> Option<String> {
    // Traverse parent directories to look for workspace indicators
    let mut current = path.parent();
    while let Some(p) = current {
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            // Check for URL-encoded paths (e.g. grok: %2Fworkspace%2Fweber_moe_quant)
            if name.contains("%2F") || name.contains("%2f") {
                let decoded = name.replace("%2F", "/").replace("%2f", "/");
                if let Some(last_seg) = decoded.split('/').last() {
                    if !last_seg.is_empty() {
                        if let Some(host_path) = find_host_workspace_for_name(last_seg) {
                            return Some(host_path);
                        }
                    }
                }
            }
            
            // Check for Claude: -workspace-blender
            if let Some(ws_name) = name.strip_prefix("-workspace-") {
                if let Some(host_path) = find_host_workspace_for_name(ws_name) {
                    return Some(host_path);
                }
            }
        }
        current = p.parent();
    }
    None
}

pub(crate) fn sqlite_has_table(conn: &rusqlite::Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )
}

struct OpenCodeRow {
    id: String,
    directory: Option<String>,
    version: Option<String>,
    updated: Option<i64>,
    created: Option<i64>,
}

fn read_opencode_rows(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<OpenCodeRow>> {
    let mut seen = std::collections::HashSet::new();
    let mut sessions = Vec::new();
    for table in ["session_v2", "session"] {
        if !sqlite_has_table(conn, table)? {
            continue;
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT id, directory, version, time_updated, time_created FROM {table}"
        ))?;
        let rows = stmt.query_map([], |row| {
            Ok(OpenCodeRow {
                id: row.get(0)?,
                directory: row.get(1)?,
                version: row.get(2)?,
                updated: row.get(3)?,
                created: row.get(4)?,
            })
        })?;
        for row in rows {
            let row = row?;
            // Prefer the migrated row even if it belongs to another workspace.
            if seen.insert(row.id.clone()) {
                sessions.push(row);
            }
        }
    }
    Ok(sessions)
}

fn opencode_provider(
    version: Option<&str>,
    configured: &[String],
    has_oc1: bool,
    has_oc2: bool,
) -> &'static str {
    let has_provider = |name| configured.iter().any(|provider| provider == name);
    match (has_provider("opencode"), has_provider("opencode2")) {
        (true, false) => return "opencode",
        (false, true) => return "opencode2",
        _ => {}
    }
    match (has_oc1, has_oc2) {
        (true, false) => "opencode",
        (false, true) => "opencode2",
        _ if version.is_some_and(|value| value.trim().starts_with("2.")) => "opencode2",
        _ => "opencode",
    }
}

fn opencode_binaries() -> (bool, bool) {
    static BINARIES: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    *BINARIES.get_or_init(|| {
        use std::fs::Metadata;

        let Some(path) = std::env::var_os("PATH") else {
            return (false, false);
        };
        let executable = |metadata: Metadata| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            metadata.is_file()
        };
        let has_binary = |name: &str| {
            #[cfg(windows)]
            let extensions = [".exe", ".cmd", ".bat", ".com"];
            #[cfg(not(windows))]
            let extensions = [""];
            std::env::split_paths(&path).any(|dir| {
                extensions.iter().any(|ext| {
                    dir.join(format!("{name}{ext}")).metadata().is_ok_and(executable)
                })
            })
        };
        (has_binary("opencode"), has_binary("opencode2"))
    })
}

// BuildPrefs fills in a default provider list even when the file has no
// providers key. Only an explicitly saved list should override row versions.
fn configured_opencode_providers() -> Vec<String> {
    let global = crate::paths::global_config_path();
    let path = if global.is_file() { global } else { crate::paths::legacy_global_config_path() };
    let Some(config) = std::fs::read_to_string(path).ok()
        .and_then(|contents| toml::from_str::<toml::Table>(&contents).ok())
    else {
        return Vec::new();
    };
    config.get("providers").and_then(toml::Value::as_array)
        .into_iter().flatten().filter_map(toml::Value::as_str)
        .map(str::to_owned).collect()
}

fn read_opencode_db_sessions(db_path: &Path, sessions: &mut Vec<SessionInfo>) -> Result<()> {
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let index = load_workspace_index();
    let configured = configured_opencode_providers();
    let (has_oc1, has_oc2) = opencode_binaries();

    for row in read_opencode_rows(&conn)? {
        // The provider's directory takes precedence over the shared-db index.
        let workspace = row.directory.as_deref().and_then(resolve_container_workspace)
            .or_else(|| index.get(&row.id).cloned());
        let provider = opencode_provider(row.version.as_deref(), &configured, has_oc1, has_oc2);
        sessions.push(SessionInfo {
            id: row.id,
            path: db_path.to_string_lossy().to_string(),
            created: row.created.and_then(format_epoch_ms),
            modified: row.updated.and_then(format_epoch_ms),
            size_bytes: 0,
            line_count: 0,
            workspace,
            provider: Some(provider.to_string()),
            host: None,
        });
    }
    Ok(())
}

fn read_hermes_db_sessions(db_path: &Path, provider: &str, sessions: &mut Vec<SessionInfo>) -> Result<()> {
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    
    let mut stmt = conn.prepare(
        "SELECT id, cwd, title, started_at, ended_at, message_count FROM sessions WHERE archived = 0"
    )?;
    
    let index = load_workspace_index();
    
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        // Hermes leaves columns NULL for sessions that never had them: a
        // serve-backend / desktop session has no cwd, a just-created one may
        // have no started_at or message_count yet. One such row must not hide
        // every Hermes session (it did: "Invalid column type Null … name: cwd"
        // aborted the whole scan) — read them as options; skip only rows
        // without an id.
        let id: String = match row.get::<_, Option<String>>(0)? {
            Some(id) if !id.is_empty() => id,
            _ => continue,
        };
        let cwd: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
        let _title: Option<String> = row.get(2)?;
        let started_at: f64 = row.get::<_, Option<f64>>(3)?.unwrap_or(0.0);
        let ended_at_opt: Option<f64> = row.get(4)?;
        let message_count: i64 = row.get::<_, Option<i64>>(5)?.unwrap_or(0);
        
        let created = format_epoch_secs(started_at);
        let modified = format_epoch_secs(ended_at_opt.unwrap_or(started_at));
        
        let workspace = if let Some(ws) = index.get(&id) {
            Some(ws.clone())
        } else {
            resolve_container_workspace(&cwd)
        };
        
        sessions.push(SessionInfo {
            id,
            path: db_path.to_string_lossy().to_string(),
            created,
            modified,
            size_bytes: 0,
            line_count: message_count as usize,
            workspace,
            provider: Some(provider.to_string()),
            host: None,
        });
    }
    
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hermes_sessions_survive_null_columns() {
        // A Hermes serve-backend / desktop session has no cwd (NULL); a fresh
        // one may lack started_at / message_count. The reader used to abort the
        // whole scan on the first NULL ("Invalid column type Null … name: cwd"),
        // hiding every Hermes session from the picker.
        let tmp = std::env::temp_dir().join(format!("n8-hermes-null-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = tmp.join("state.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (id TEXT, cwd TEXT, title TEXT, started_at REAL, \
                 ended_at REAL, message_count INTEGER, archived INTEGER DEFAULT 0);
                 INSERT INTO sessions VALUES ('s-full', '/workspace/proj', 't', 1700000000.0, 1700000100.0, 4, 0);
                 INSERT INTO sessions VALUES ('s-null-cwd', NULL, NULL, 1700000200.0, NULL, NULL, 0);
                 INSERT INTO sessions VALUES ('s-bare', NULL, NULL, NULL, NULL, NULL, 0);
                 INSERT INTO sessions VALUES (NULL, '/x', NULL, 1.0, NULL, 0, 0);
                 INSERT INTO sessions VALUES ('s-archived', '/x', NULL, 1.0, NULL, 0, 1);",
            )
            .unwrap();
        }
        let mut sessions = Vec::new();
        read_hermes_db_sessions(&db, "hermes", &mut sessions).expect("NULL columns must not abort the scan");
        let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
        assert!(ids.contains(&"s-full"), "{ids:?}");
        assert!(ids.contains(&"s-null-cwd"), "NULL cwd row must be listed: {ids:?}");
        assert!(ids.contains(&"s-bare"), "all-NULL row (with an id) must be listed: {ids:?}");
        assert!(!ids.contains(&"s-archived"), "archived rows stay hidden: {ids:?}");
        assert_eq!(sessions.len(), 3, "row without an id is skipped, not fatal: {ids:?}");
        let bare = sessions.iter().find(|s| s.id == "s-bare").unwrap();
        assert_eq!(bare.line_count, 0);
        assert_eq!(bare.provider.as_deref(), Some("hermes"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_uuid_format() {
        assert!(is_uuid_format("019c7d80-f629-7452-b38c-ac4ab228d44d"));
        assert!(!is_uuid_format("not-a-uuid"));
        assert!(!is_uuid_format("too-short"));
    }

    #[test]
    fn test_scan_session_ids_finds_antigravity_db_in_subdir() {
        // Mirror antigravity's layout: conversations/<uuid>.db one level down,
        // plus noise files that must NOT be mistaken for sessions.
        let tmp = std::env::temp_dir().join(format!("n8-scan-{}", std::process::id()));
        let conv = tmp.join("conversations");
        std::fs::create_dir_all(&conv).unwrap();
        let uuid = "05e32449-4ce3-4a9e-b8f1-f0befa84ddd1";
        std::fs::write(conv.join(format!("{uuid}.db")), b"x").unwrap();
        std::fs::write(tmp.join("cli.log"), b"x").unwrap();
        std::fs::write(tmp.join("history.jsonl"), b"x").unwrap();
        // Regression: agy's per-session CLI log matched extract_session_id's loose
        // digit fallback and got announced as the OSC session id. A `.log` isn't a
        // session file, so it must be ignored.
        std::fs::write(tmp.join("cli-20260908_102050.log"), b"x").unwrap();
        let ids = scan_session_ids(&tmp);
        assert!(ids.contains(uuid), "expected {uuid} in {ids:?}");
        assert_eq!(ids.len(), 1, "only the .db is a session; noise excluded: {ids:?}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn test_write_workspace_marker_roundtrip() {
        let base = std::env::temp_dir().join(format!("n8-marker-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let id = "05e32449-4ce3-4a9e-b8f1-f0befa84ddd1";
        write_workspace_marker(&base, id, "/workspace/research");
        let got = std::fs::read_to_string(
            base.join(".n8").join("session-workspaces").join(id),
        )
        .unwrap();
        assert_eq!(got, "/workspace/research");
        // The bare placeholder is refused.
        write_workspace_marker(&base, "otherid", "/workspace");
        assert!(!base.join(".n8").join("session-workspaces").join("otherid").exists());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn test_uuid_format_edge_cases() {
        // Empty string
        assert!(!is_uuid_format(""));
        // Right length but wrong separators
        assert!(!is_uuid_format("019c7d80_f629_7452_b38c_ac4ab228d44d"));
        // Right format but non-hex characters
        assert!(!is_uuid_format("019c7d80-f629-7452-b38c-zz4ab228d44d"));
        // All zeros is valid
        assert!(is_uuid_format("00000000-0000-0000-0000-000000000000"));
        // All f's is valid
        assert!(is_uuid_format("ffffffff-ffff-ffff-ffff-ffffffffffff"));
    }

    #[test]
    fn test_extract_session_id() {
        let id = extract_session_id(
            "rollout-2026-02-21T00-02-09-019c7d80-f629-7452-b38c-ac4ab228d44d.jsonl",
        );
        assert_eq!(id.unwrap(), "019c7d80-f629-7452-b38c-ac4ab228d44d");

        let id_pi = extract_session_id(
            "2026-06-16T03-17-00_412e86d0-6bc1-4bd0-833f-cfc2e36f0ea3.jsonl",
        );
        assert_eq!(id_pi.unwrap(), "412e86d0-6bc1-4bd0-833f-cfc2e36f0ea3");
    }

    #[test]
    fn test_extract_session_id_bare_uuid() {
        let id = extract_session_id("019c7d80-f629-7452-b38c-ac4ab228d44d.jsonl");
        assert_eq!(id.unwrap(), "019c7d80-f629-7452-b38c-ac4ab228d44d");
    }

    #[test]
    fn test_extract_session_id_antigravity_pb_and_db() {
        // Antigravity filenames are the bare UUID; both the legacy .pb and the
        // newer SQLite .db must resolve to the same id.
        let pb = extract_session_id("29f0caa1-dda9-41e5-91c3-f2176bd9bd6e.pb");
        let db = extract_session_id("29f0caa1-dda9-41e5-91c3-f2176bd9bd6e.db");
        assert_eq!(pb.unwrap(), "29f0caa1-dda9-41e5-91c3-f2176bd9bd6e");
        assert_eq!(db.unwrap(), "29f0caa1-dda9-41e5-91c3-f2176bd9bd6e");
    }

    #[test]
    fn test_extract_session_id_no_uuid_fallback() {
        // A wordy stem with no digits is provider STATE, not a session — the
        // old return-the-stem fallback turned grok's internal .jsonl files
        // (events, updates, prompt_history, …) into phantom picker entries.
        assert_eq!(extract_session_id("some-random-file.jsonl"), None);
        // Digit-bearing machine-generated stems still pass.
        assert_eq!(
            extract_session_id("task-20260818-run4.jsonl").as_deref(),
            Some("task-20260818-run4")
        );
    }

    #[test]
    fn test_extract_session_id_gemini_short_prefix() {
        let id = extract_session_id("session-2026-04-28T08-24-df09c16b.jsonl");
        assert_eq!(id.unwrap(), "df09c16b");
    }

    #[test]
    fn announce_ids_look_like_session_ids() {
        assert!(looks_like_session_id("019ffbd5-53f1-7ab1-8b38-58ead63a8c55"));
        assert!(looks_like_session_id("df09c16b"));
        assert!(looks_like_session_id("ses_8a1f2b3c4d5e6f7g8h"));
        // grok's memtrace stem — the placeholder Hyperia was handed.
        assert!(!looks_like_session_id("1790270046-43"));
        assert!(!looks_like_session_id("prompt_history"));
        assert!(!looks_like_session_id(""));
    }

    #[test]
    fn scan_finds_grok_uuid_dirs_and_skips_state_files() {
        let root = std::env::temp_dir().join("n8-scan-grok-test");
        let _ = std::fs::remove_dir_all(&root);
        // A grok tree: sessions/<urlencoded ws>/<uuid>/chat_history.jsonl plus
        // state files that must NOT become sessions.
        let ws = root.join("sessions").join("%2Fworkspace%2Fhyperia");
        let sess = ws.join("019ffbd5-53f1-7ab1-8b38-58ead63a8c55");
        std::fs::create_dir_all(&sess).unwrap();
        std::fs::write(sess.join("chat_history.jsonl"), "{}\n").unwrap();
        std::fs::write(sess.join("prompt_history.jsonl"), "{}\n").unwrap();
        std::fs::write(sess.join("rewind_points.jsonl"), "{}\n").unwrap();
        std::fs::create_dir_all(root.join("memtrace")).unwrap();
        std::fs::write(root.join("memtrace").join("1790270046-43.jsonl"), "{}\n").unwrap();
        // A codex-style rollout file still resolves to its uuid.
        std::fs::write(
            root.join("rollout-2026-02-21T00-02-09-019c7d80-f629-7452-b38c-ac4ab228d44d.jsonl"),
            "{}\n",
        )
        .unwrap();
        let ids = scan_session_ids(&root);
        assert!(ids.contains("019ffbd5-53f1-7ab1-8b38-58ead63a8c55"), "{ids:?}");
        assert!(ids.contains("019c7d80-f629-7452-b38c-ac4ab228d44d"), "{ids:?}");
        assert!(!ids.contains("1790270046-43"), "{ids:?}");
        assert!(!ids.iter().any(|i| i.contains("history") || i.contains("rewind")), "{ids:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn opencode_attribution_prefers_the_available_provider() {
        assert_eq!(opencode_provider(Some("1.19.6"), &[], false, false), "opencode");
        assert_eq!(opencode_provider(Some(" 2.4.3 "), &[], true, true), "opencode2");
        assert_eq!(opencode_provider(None, &[], false, true), "opencode2");
        assert_eq!(opencode_provider(Some("2.4.3"), &[], true, false), "opencode");
        assert_eq!(
            opencode_provider(Some("1.19.6"), &["opencode2".into()], true, false),
            "opencode2"
        );
        assert_eq!(
            opencode_provider(Some("2.4.3"), &["opencode".into()], false, true),
            "opencode"
        );
    }

    #[test]
    fn opencode_scan_and_listing_prefer_migrated_rows() {
        let root = std::env::temp_dir().join(format!("n8-opencode-{}", uuid::Uuid::new_v4()));
        let dir = root.join("opencode");
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2 (id TEXT, directory TEXT, title TEXT, version TEXT,
                                      time_updated INTEGER, time_created INTEGER);
             INSERT INTO session_v2 VALUES ('ses_moved', '/workspace/new', NULL, '2.4.3', NULL, NULL);",
        ).unwrap();

        let list = || {
            let mut sessions = Vec::new();
            collect_sessions(&root, &mut sessions).unwrap();
            sessions
        };
        let fresh = list();
        assert_eq!(fresh.len(), 1);
        assert!(fresh[0].modified.is_none());
        assert!(scan_db_session_ids(&db, "opencode", Some("/workspace/new/")).contains("ses_moved"));

        conn.execute_batch(
            "CREATE TABLE session AS SELECT * FROM session_v2 WHERE 0;
             INSERT INTO session VALUES ('ses_moved', '/workspace/old', 'old', '1.19.6', 1000, 1000);
             INSERT INTO session VALUES ('ses_legacy', '/workspace/old', 'legacy', '1.19.6', 1000, 1000);",
        ).unwrap();
        let old = scan_db_session_ids(&db, "opencode", Some("/workspace/old"));
        assert_eq!(old, ["ses_legacy".to_string()].into_iter().collect());
        let upgraded = list();
        assert_eq!(upgraded.len(), 2);
        assert!(upgraded.iter().find(|row| row.id == "ses_moved").unwrap().modified.is_none());
        drop(conn);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn db_scan_reads_opencode_rows_for_one_directory() {
        let root = std::env::temp_dir().join("n8-scan-db-test");
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join(".local").join("share").join("opencode");
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("opencode.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE session (id TEXT, directory TEXT, title TEXT, version TEXT, time_updated INTEGER, time_created INTEGER);
                 INSERT INTO session VALUES ('ses_aaaaaaaaaaaaaaaa', '/workspace/hyperia', 't', '1.19.6', 1, 1);
                 INSERT INTO session VALUES ('ses_bbbbbbbbbbbbbbbb', '/workspace/other', 't', '1.19.6', 1, 1);",
            )
            .unwrap();
        }
        let found = provider_session_db(
            &root,
            &[".local/share/opencode".to_string()],
            "opencode.db",
            "opencode",
        );
        assert_eq!(found.as_deref(), Some(db.as_path()));
        // Wrong parent-dir guard → not found.
        assert!(provider_session_db(&root, &[".local/share/opencode".to_string()], "opencode.db", "elsewhere").is_none());
        let mine = scan_db_session_ids(&db, "opencode", Some("/workspace/hyperia"));
        assert_eq!(mine.into_iter().collect::<Vec<_>>(), vec!["ses_aaaaaaaaaaaaaaaa".to_string()]);
        let all = scan_db_session_ids(&db, "opencode", None);
        assert_eq!(all.len(), 2);
        let mut sessions = Vec::new();
        collect_sessions(&root, &mut sessions).unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(scan_db_session_ids(&db, "unknown-reader", None).is_empty());
        assert!(scan_db_session_ids(&root.join("missing.db"), "opencode", None).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn per_container_opencode_dbs_discover_dedup_and_resolve_by_id() {
        let root = std::env::temp_dir().join(format!("n8-isolated-dbs-{}", uuid::Uuid::new_v4()));
        let share = root.join(".local").join("share").join("opencode");
        std::fs::create_dir_all(&share).unwrap();

        let legacy_db = share.join("opencode.db");
        {
            let conn = rusqlite::Connection::open(&legacy_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE session_v2 (id TEXT, directory TEXT, title TEXT, version TEXT, time_updated INTEGER, time_created INTEGER);
                 INSERT INTO session_v2 VALUES ('ses_legacy_only_123456', '/workspace/old', 'old', '2.4.5', 1700000001000, 1700000000000);
                 INSERT INTO session_v2 VALUES ('ses_resumed_shared_999', '/workspace/nemesis8', 'orig', '2.4.5', 1700000002000, 1700000000000);",
            )
            .unwrap();
        }

        let c1_dir = share.join("containers").join("n8-alpha").join("opencode");
        std::fs::create_dir_all(&c1_dir).unwrap();
        let c1_db = c1_dir.join("opencode.db");
        {
            let conn = rusqlite::Connection::open(&c1_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE session_v2 (id TEXT, directory TEXT, title TEXT, version TEXT, time_updated INTEGER, time_created INTEGER);
                 INSERT INTO session_v2 VALUES ('ses_resumed_shared_999', '/workspace/nemesis8', 'resumed', '2.4.5', 1700000099000, 1700000000000);
                 INSERT INTO session_v2 VALUES ('ses_alpha_fresh_abcdef', '/workspace/nemesis8', 'fresh', '2.4.5', 1700000050000, 1700000040000);",
            )
            .unwrap();
        }

        let dbs = provider_session_dbs(
            &root,
            &[".local/share/opencode".to_string()],
            "opencode.db",
            "opencode",
        );
        assert_eq!(dbs.len(), 2);
        assert!(dbs.contains(&legacy_db));
        assert!(dbs.contains(&c1_db));

        // Exact, prefix, and suffix lookup resolve to the matching container DB.
        assert_eq!(
            find_session_db_containing_id(&dbs, "opencode", "ses_alpha_fresh_abcdef").as_deref(),
            Some(c1_db.as_path())
        );
        assert_eq!(
            find_session_db_containing_id(&dbs, "opencode", "ses_alpha").as_deref(),
            Some(c1_db.as_path())
        );
        assert_eq!(
            find_session_db_containing_id(&dbs, "opencode", "123456").as_deref(),
            Some(legacy_db.as_path())
        );

        let listed = list_sessions(&[share.to_str().unwrap()]).unwrap();
        assert_eq!(listed.len(), 3, "resumed session must appear once: {listed:?}");
        let resumed = listed.iter().find(|s| s.id == "ses_resumed_shared_999").unwrap();
        assert_eq!(
            Path::new(&resumed.path),
            c1_db.as_path(),
            "newest modified timestamp from container clone must win dedup"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_format_size() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.0 KB");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(1048576), "1.0 MB");
        assert_eq!(format_size(1572864), "1.5 MB");
    }

    #[test]
    fn test_display_workspace() {
        // Host paths (Windows + POSIX) collapse to /workspace/<basename>.
        assert_eq!(
            display_workspace(Some(r"C:\Users\kordl\Code\research\psyche\weber_moe_quant")),
            "/workspace/weber_moe_quant"
        );
        assert_eq!(display_workspace(Some("/home/k/Code/charon")), "/workspace/charon");
        // Already a container path → unchanged.
        assert_eq!(display_workspace(Some("/workspace/fathom")), "/workspace/fathom");
        // Empty / bare /workspace / None → dash.
        assert_eq!(display_workspace(Some("")), "—");
        assert_eq!(display_workspace(Some("/workspace")), "—");
        assert_eq!(display_workspace(None), "—");
    }

    #[test]
    fn test_duration_str() {
        let a = "2026-06-27T03:00:00+00:00";
        assert_eq!(duration_str(Some(a), Some("2026-06-27T03:00:08+00:00")), "8s");
        assert_eq!(duration_str(Some(a), Some("2026-06-27T03:12:00+00:00")), "12m");
        assert_eq!(duration_str(Some(a), Some("2026-06-27T04:04:00+00:00")), "1h4m");
        assert_eq!(duration_str(Some(a), None), "—");
    }

    #[test]
    fn test_list_sessions_empty_dir() {
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_str().unwrap();
        let sessions = list_sessions(&[dir_str]).unwrap();
        assert!(sessions.is_empty());
    }

    #[test]
    fn test_list_sessions_nonexistent_dir() {
        let sessions = list_sessions(&["/nonexistent/path"]).unwrap();
        assert!(sessions.is_empty());
    }

    #[test]
    fn test_list_sessions_with_files() {
        let dir = tempfile::tempdir().unwrap();

        // Create session files
        let f1 = "rollout-2026-02-21T00-02-09-019c7d80-f629-7452-b38c-ac4ab228d44d.jsonl";
        let f2 = "rollout-2026-02-22T10-00-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl";

        std::fs::write(
            dir.path().join(f1),
            "{\"type\":\"message\"}\n{\"type\":\"tool\"}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join(f2), "{\"type\":\"message\"}\n").unwrap();

        let dir_str = dir.path().to_str().unwrap();
        let sessions = list_sessions(&[dir_str]).unwrap();
        assert_eq!(sessions.len(), 2);
    }

    #[test]
    fn test_list_sessions_nested_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("2026/02/21");
        std::fs::create_dir_all(&sub).unwrap();

        std::fs::write(
            sub.join("rollout-019c7d80-f629-7452-b38c-ac4ab228d44d.jsonl"),
            "{}\n",
        )
        .unwrap();

        let dir_str = dir.path().to_str().unwrap();
        let sessions = list_sessions(&[dir_str]).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "019c7d80-f629-7452-b38c-ac4ab228d44d");
    }

    #[test]
    fn test_find_session_exact_match() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rollout-019c7d80-f629-7452-b38c-ac4ab228d44d.jsonl"),
            "{}\n",
        )
        .unwrap();

        let dir_str = dir.path().to_str().unwrap();
        let found =
            find_session("019c7d80-f629-7452-b38c-ac4ab228d44d", &[dir_str]).unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().id, "019c7d80-f629-7452-b38c-ac4ab228d44d");
    }

    #[test]
    fn test_find_session_by_suffix() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rollout-019c7d80-f629-7452-b38c-ac4ab228d44d.jsonl"),
            "{}\n",
        )
        .unwrap();

        let dir_str = dir.path().to_str().unwrap();
        let found = find_session("8d44d", &[dir_str]).unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().id, "019c7d80-f629-7452-b38c-ac4ab228d44d");
    }

    #[test]
    fn test_find_session_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_str().unwrap();
        let found = find_session("nonexistent", &[dir_str]).unwrap();
        assert!(found.is_none());
    }

    #[test]
    fn test_session_line_count() {
        let dir = tempfile::tempdir().unwrap();
        let content = "{\"type\":\"a\"}\n{\"type\":\"b\"}\n{\"type\":\"c\"}\n";
        std::fs::write(
            dir.path().join("rollout-019c7d80-f629-7452-b38c-ac4ab228d44d.jsonl"),
            content,
        )
        .unwrap();

        let dir_str = dir.path().to_str().unwrap();
        let sessions = list_sessions(&[dir_str]).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].line_count, 3);
    }

    #[test]
    fn test_multiple_session_dirs() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();

        std::fs::write(
            dir1.path().join("rollout-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl"),
            "{}\n",
        )
        .unwrap();
        std::fs::write(
            dir2.path().join("rollout-11111111-2222-3333-4444-555555555555.jsonl"),
            "{}\n",
        )
        .unwrap();

        let d1 = dir1.path().to_str().unwrap();
        let d2 = dir2.path().to_str().unwrap();
        let sessions = list_sessions(&[d1, d2]).unwrap();
        assert_eq!(sessions.len(), 2);
    }

    #[test]
    fn test_gemini_session_resolves_full_uuid_from_tool_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join(".gemini/tmp/workspace");
        let chats = workspace.join("chats");
        let tool_outputs = workspace.join("tool-outputs");
        let full_uuid = "df09c16b-3dbc-4e31-8e17-06f9b6cd552c";

        std::fs::create_dir_all(&chats).unwrap();
        std::fs::create_dir_all(tool_outputs.join(format!("session-{full_uuid}"))).unwrap();
        std::fs::write(
            chats.join("session-2026-04-28T08-24-df09c16b.jsonl"),
            "{}\n",
        )
        .unwrap();

        let dir_str = chats.to_str().unwrap();
        let sessions = list_sessions(&[dir_str]).unwrap();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, full_uuid);
    }

    #[test]
    fn test_expand_session_dirs_with_literal_and_wildcard_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let codex_sessions = dir.path().join(".codex/sessions");
        let gemini_chats = dir.path().join(".gemini/tmp/ws/chats");

        std::fs::create_dir_all(&codex_sessions).unwrap();
        std::fs::create_dir_all(&gemini_chats).unwrap();
        std::fs::create_dir_all(dir.path().join(".gemini/tmp/ws/not-chats")).unwrap();
        std::fs::create_dir_all(dir.path().join(".gemini/tmp/no-chats")).unwrap();

        let patterns = vec![
            ".codex/sessions".to_string(),
            ".gemini/tmp/*/chats".to_string(),
            ".missing/sessions".to_string(),
        ];
        let mut expanded = expand_session_dirs(dir.path(), &patterns);
        expanded.sort();

        let mut expected = vec![
            codex_sessions.to_string_lossy().to_string(),
            gemini_chats.to_string_lossy().to_string(),
        ];
        expected.sort();

        // Normalize separators for cross-platform comparison
        let norm = |v: Vec<String>| -> Vec<String> { v.into_iter().map(|p| p.replace('\\', "/")).collect() };
        assert_eq!(norm(expanded), norm(expected));
    }

    #[test]
    fn test_extract_session_id_grok_parent() {
        let dir = tempfile::tempdir().unwrap();
        let session_id = "019f10a2-092f-7a42-9b0f-17bbf23bb2b2";
        let parent_dir = dir.path().join(session_id);
        std::fs::create_dir_all(&parent_dir).unwrap();
        let file_path = parent_dir.join("chat_history.jsonl");
        std::fs::write(&file_path, "{}").unwrap();

        let parsed = parse_session_file(&file_path).unwrap();
        assert_eq!(parsed.id, session_id);
    }

    #[test]
    fn test_resolve_workspace_from_path_grok_and_claude() {
        if let Ok(cwd) = std::env::current_dir() {
            if let Some(cwd_name) = cwd.file_name().and_then(|n| n.to_str()) {
                let p = Path::new(".claude/projects").join(format!("-workspace-{}", cwd_name)).join("1d390a2e-8256-4ab2-8a5f-2208f72e7bd0.jsonl");
                let resolved = resolve_workspace_from_path(&p);
                assert!(resolved.is_some());
                assert_eq!(resolved.unwrap(), cwd.to_string_lossy().to_string());
            }
        }
    }
}

#[cfg(test)]
mod phantom_session_tests {
    use super::extract_session_id;

    #[test]
    fn test_state_files_are_not_sessions() {
        // grok's internal state files must never surface as sessions
        for junk in ["prompt_history.jsonl", "events", "updates", "rewind_points", "hunk_records", "memory.db"] {
            assert_eq!(extract_session_id(junk), None, "{junk} is a state file, not a session");
        }
        // real id shapes keep working
        assert_eq!(
            extract_session_id("01a015d8-89c8-7871-96ad-553765ec0d9d").as_deref(),
            Some("01a015d8-89c8-7871-96ad-553765ec0d9d")
        );
        assert_eq!(
            extract_session_id("rollout-2026-08-18T10-00-00-019876aa-1111-7000-8000-abcdef012345.jsonl").as_deref(),
            Some("019876aa-1111-7000-8000-abcdef012345")
        );
        // digit-bearing machine ids still pass the fallback
        assert_eq!(extract_session_id("ses01j8j2k9x7q4").as_deref(), Some("ses01j8j2k9x7q4"));
    }
}

#[cfg(test)]
mod workspace_probe_tests {
    use super::probe_workspace;

    #[test]
    fn test_declared_probe_resolves_and_absent_probe_falls_through() {
        // antigravity's TOML declares ../brain/{id}/.system_generated/logs/…
        // relative to the conversations dir — build that shape and probe it.
        let dir = std::env::temp_dir().join("n8-ws-probe-test");
        let _ = std::fs::remove_dir_all(&dir);
        let id = "0f648440-1bde-46a5-8755-b45ad7ee6910";
        let conv = dir.join("conversations");
        let logs = dir.join("brain").join(id).join(".system_generated").join("logs");
        std::fs::create_dir_all(&conv).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        let session_file = conv.join(format!("{id}.db"));
        std::fs::write(&session_file, b"").unwrap();
        std::fs::write(
            logs.join("transcript.jsonl"),
            br#"{"text":"banner: workspace is /workspace/Nova3D/ ready"}"#,
        )
        .unwrap();

        let ws = probe_workspace(&session_file, id).expect("probe resolves");
        assert!(ws.ends_with("Nova3D"), "got {ws}");

        // no brain sibling → engine yields None, callers fall through
        let lone = dir.join("conversations").join("11111111-2222-7333-8444-555555555555.db");
        std::fs::write(&lone, b"").unwrap();
        assert_eq!(probe_workspace(&lone, "11111111-2222-7333-8444-555555555555"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Summary of permanently deleted session data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteSessionReport {
    pub id: String,
    pub provider: Option<String>,
    pub removed_paths: Vec<String>,
    pub removed_db_rows: usize,
    pub freed_bytes: u64,
}

/// Resolve a session ID strictly for destructive operations:
/// - Exact ID match wins immediately.
/// - Unique prefix or suffix match succeeds.
/// - Ambiguous prefix/suffix matches return an error listing the colliding IDs
///   so a destructive command can never silently delete the wrong session.
pub fn find_session_unique(id: &str, sessions: &[SessionInfo]) -> Result<SessionInfo> {
    let query = id.trim();
    if query.is_empty() {
        anyhow::bail!("session ID cannot be empty");
    }
    if let Some(exact) = sessions.iter().find(|s| s.id == query) {
        return Ok(exact.clone());
    }
    let needle = query.to_lowercase();
    let prefix: Vec<&SessionInfo> = sessions
        .iter()
        .filter(|s| s.id.to_lowercase().starts_with(&needle))
        .collect();
    if prefix.len() == 1 {
        return Ok(prefix[0].clone());
    }
    if prefix.len() > 1 {
        let preview: Vec<&str> = prefix.iter().take(5).map(|s| s.id.as_str()).collect();
        anyhow::bail!(
            "ambiguous session ID prefix '{}' matches {} sessions ({}{}); specify more characters",
            query,
            prefix.len(),
            preview.join(", "),
            if prefix.len() > 5 { ", …" } else { "" }
        );
    }
    let suffix: Vec<&SessionInfo> = sessions
        .iter()
        .filter(|s| s.id.to_lowercase().ends_with(&needle))
        .collect();
    match suffix.len() {
        0 => anyhow::bail!("no local session found matching '{query}'"),
        1 => Ok(suffix[0].clone()),
        n => {
            let preview: Vec<&str> = suffix.iter().take(5).map(|s| s.id.as_str()).collect();
            anyhow::bail!(
                "ambiguous session ID suffix '{}' matches {} sessions ({}{}); specify more characters",
                query,
                n,
                preview.join(", "),
                if n > 5 { ", …" } else { "" }
            );
        }
    }
}

/// Permanently delete a local session's on-disk data (file, per-session UUID
/// directory, provider SQLite rows, companion probe directories, workspace
/// index entry, and workspace marker). Refuses remote sessions and refuses
/// paths outside `data_home`.
pub fn delete_session(session: &SessionInfo) -> Result<DeleteSessionReport> {
    delete_session_at(session, &crate::paths::data_home(), &workspace_index_path())
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(path) {
        for entry in rd.flatten() {
            total = total.saturating_add(dir_size_bytes(&entry.path()));
        }
    }
    total
}

fn remove_session_workspace_at(index_path: &Path, session_id: &str) {
    let Ok(data) = std::fs::read_to_string(index_path) else {
        return;
    };
    let Ok(mut index) = serde_json::from_str::<HashMap<String, String>>(&data) else {
        return;
    };
    if index.remove(session_id).is_some() {
        if let Ok(json) = serde_json::to_string_pretty(&index) {
            let _ = std::fs::write(index_path, json);
        }
    }
}

fn delete_sqlite_session(db_path: &Path, reader: &str, session_id: &str) -> Result<usize> {
    let mut conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening session database {}", db_path.display()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(3));
    let _ = conn.execute_batch("PRAGMA foreign_keys = ON;");

    let tx = conn.transaction()?;

    // Collect every user table that carries a `session_id` column so child rows
    // (messages, parts, tool calls, etc.) are cleaned up generically without
    // hardcoding provider-internal schema names.
    let tables: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.filter_map(|r| r.ok()).collect()
    };

    let mut total_rows = 0usize;
    for tbl in &tables {
        let escaped = tbl.replace('"', "\"\"");
        let has_session_id = {
            let mut stmt = tx.prepare(&format!("PRAGMA table_info(\"{escaped}\")"))?;
            let cols = stmt.query_map([], |row| row.get::<_, String>(1))?;
            cols.filter_map(|r| r.ok()).any(|c| c == "session_id")
        };
        if has_session_id {
            let deleted = tx.execute(
                &format!("DELETE FROM \"{escaped}\" WHERE session_id = ?1"),
                [session_id],
            )?;
            total_rows += deleted;
        }
    }

    let primary_tables: &[&str] = match reader {
        "opencode" => &["session_v2", "session"],
        "hermes" => &["sessions"],
        other => anyhow::bail!("unsupported session_db_reader '{other}' for deletion"),
    };
    let mut primary_deleted = 0usize;
    for tbl in primary_tables {
        if sqlite_has_table(&tx, tbl)? {
            let deleted = tx.execute(&format!("DELETE FROM \"{tbl}\" WHERE id = ?1"), [session_id])?;
            primary_deleted += deleted;
            total_rows += deleted;
        }
    }

    if primary_deleted == 0 {
        anyhow::bail!(
            "session '{}' was not found in {}",
            session_id,
            db_path.display()
        );
    }

    tx.commit()?;
    Ok(total_rows)
}

fn companion_probe_dirs(session_file: &Path, session_id: &str) -> Vec<std::path::PathBuf> {
    let Some(base) = session_file.parent() else {
        return Vec::new();
    };
    let probes: Vec<String> = crate::provider_registry::ProviderRegistry::load()
        .all()
        .flat_map(|d| d.provider.hooks.workspace_probes.clone())
        .collect();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for template in probes {
        let Some(pos) = template.find("{id}") else {
            continue;
        };
        let end = pos + "{id}".len();
        // Only treat `{id}` as a companion per-session DIRECTORY when it is a
        // complete path component (`.../{id}/...`).
        let before_ok = pos == 0 || matches!(template.as_bytes()[pos - 1], b'/' | b'\\');
        let after_ok = end < template.len() && matches!(template.as_bytes()[end], b'/' | b'\\');
        if !before_ok || !after_ok {
            continue;
        }
        let dir_rel = template[..end].replace("{id}", session_id);
        let candidate = base.join(&dir_rel);
        if candidate.is_dir() && seen.insert(candidate.clone()) {
            out.push(candidate);
        }
    }
    out
}

fn delete_session_at(
    session: &SessionInfo,
    data_home: &Path,
    workspace_index: &Path,
) -> Result<DeleteSessionReport> {
    if let Some(host) = session.host.as_deref() {
        anyhow::bail!("cannot delete remote session on '{host}' from this machine");
    }

    let path = Path::new(&session.path);
    let canon_home = std::fs::canonicalize(data_home)
        .with_context(|| format!("resolving data home {}", data_home.display()))?;
    let canon_path = std::fs::canonicalize(path)
        .with_context(|| format!("session path not found: {}", path.display()))?;
    if !canon_path.starts_with(&canon_home) {
        anyhow::bail!(
            "refusing to delete session path outside {}: {}",
            canon_home.display(),
            canon_path.display()
        );
    }

    let filename = canon_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let mut removed_paths = Vec::new();
    let mut removed_db_rows = 0usize;
    let mut freed_bytes = 0u64;

    // 1. SQLite-backed session store (e.g. opencode.db, hermes state.db)
    if let Some(decl) = session_layout().dbs.iter().find(|d| {
        d.file == filename
            && (d.parent.is_empty()
                || canon_path
                    .parent()
                    .and_then(|p| p.file_name())
                    .is_some_and(|n| n == d.parent.as_str()))
    }) {
        removed_db_rows = delete_sqlite_session(&canon_path, &decl.reader, &session.id)?;
    } else if session_layout().canonical_files.iter().any(|c| c == filename)
        && canon_path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == session.id && is_uuid_format(n))
    {
        // 2. Per-session UUID directory (e.g. grok `<uuid>/chat_history.jsonl`)
        let session_dir = canon_path.parent().unwrap();
        if session_dir.starts_with(&canon_home) && session_dir != canon_home {
            freed_bytes = freed_bytes.saturating_add(dir_size_bytes(session_dir));
            std::fs::remove_dir_all(session_dir).with_context(|| {
                format!("removing session directory {}", session_dir.display())
            })?;
            removed_paths.push(session_dir.to_string_lossy().to_string());
        }
    } else {
        // 3. Single session file (.jsonl, .pb, .db) + optional WAL/SHM + companion probe dirs
        freed_bytes = freed_bytes.saturating_add(dir_size_bytes(&canon_path));
        std::fs::remove_file(&canon_path)
            .with_context(|| format!("removing session file {}", canon_path.display()))?;
        removed_paths.push(canon_path.to_string_lossy().to_string());

        if canon_path.extension().is_some_and(|e| e == "db") {
            let base_str = canon_path.to_string_lossy();
            for suffix in ["-wal", "-shm"] {
                let sidecar = std::path::PathBuf::from(format!("{base_str}{suffix}"));
                if sidecar.is_file() {
                    freed_bytes = freed_bytes.saturating_add(dir_size_bytes(&sidecar));
                    if std::fs::remove_file(&sidecar).is_ok() {
                        removed_paths.push(sidecar.to_string_lossy().to_string());
                    }
                }
            }
        }

        for comp_dir in companion_probe_dirs(&canon_path, &session.id) {
            if let Ok(canon_comp) = std::fs::canonicalize(&comp_dir) {
                if canon_comp.starts_with(&canon_home)
                    && canon_comp != canon_home
                    && canon_comp
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n == session.id)
                {
                    freed_bytes = freed_bytes.saturating_add(dir_size_bytes(&canon_comp));
                    if std::fs::remove_dir_all(&canon_comp).is_ok() {
                        removed_paths.push(canon_comp.to_string_lossy().to_string());
                    }
                }
            }
        }
    }

    // 4. Clean up workspace index & marker
    remove_session_workspace_at(workspace_index, &session.id);
    let safe_id: String = session
        .id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if !safe_id.is_empty() {
        let marker = canon_home.join(".n8").join("session-workspaces").join(safe_id);
        if marker.is_file() {
            let _ = std::fs::remove_file(&marker);
        }
    }

    Ok(DeleteSessionReport {
        id: session.id.clone(),
        provider: session.provider.clone(),
        removed_paths,
        removed_db_rows,
        freed_bytes,
    })
}

#[cfg(test)]
mod delete_session_tests {
    use super::*;

    fn mk_info(id: &str, path: &Path, provider: &str) -> SessionInfo {
        SessionInfo {
            id: id.to_string(),
            path: path.to_string_lossy().to_string(),
            created: None,
            modified: None,
            size_bytes: 0,
            line_count: 0,
            workspace: Some("/workspace/proj".to_string()),
            provider: Some(provider.to_string()),
            host: None,
        }
    }

    #[test]
    fn delete_jsonl_file_removes_file_index_and_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions_dir = tmp.path().join(".codex").join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let id = "019c7d80-f629-7452-b38c-ac4ab228d44d";
        let file = sessions_dir.join(format!("rollout-2026-02-21-{id}.jsonl"));
        std::fs::write(&file, b"{\"hello\":\"world\"}\n").unwrap();

        let idx = tmp.path().join("session-workspaces.json");
        std::fs::write(
            &idx,
            format!("{{\"{id}\":\"/proj\",\"other-id\":\"/other\"}}"),
        )
        .unwrap();
        write_workspace_marker(tmp.path(), id, "/workspace/proj");

        let report = delete_session_at(&mk_info(id, &file, "codex"), tmp.path(), &idx).unwrap();
        assert!(!file.exists());
        assert_eq!(report.removed_paths.len(), 1);
        assert!(report.freed_bytes > 0);
        assert!(!tmp.path().join(".n8").join("session-workspaces").join(id).exists());

        let remaining: HashMap<String, String> =
            serde_json::from_str(&std::fs::read_to_string(&idx).unwrap()).unwrap();
        assert!(!remaining.contains_key(id));
        assert_eq!(remaining.get("other-id").map(String::as_str), Some("/other"));
    }

    #[test]
    fn delete_canonical_uuid_dir_and_antigravity_companion_brain_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let idx = tmp.path().join("session-workspaces.json");

        // Grok canonical file inside <uuid>/
        let grok_id = "019ffbd5-53f1-7ab1-8b38-58ead63a8c55";
        let grok_dir = tmp.path().join(".grok").join("sessions").join(grok_id);
        std::fs::create_dir_all(&grok_dir).unwrap();
        let chat = grok_dir.join("chat_history.jsonl");
        std::fs::write(&chat, b"{}\n").unwrap();
        std::fs::write(grok_dir.join("meta.json"), b"{}").unwrap();

        let grok_rep = delete_session_at(&mk_info(grok_id, &chat, "grok"), tmp.path(), &idx).unwrap();
        assert!(!grok_dir.exists(), "entire UUID dir should be removed");
        assert!(grok_rep.freed_bytes > 0);

        // Antigravity .db + -wal + ../brain/<id>/
        let agy_id = "0f648440-1bde-46a5-8755-b45ad7ee6910";
        let conv = tmp.path().join(".gemini").join("antigravity-cli").join("conversations");
        let brain = tmp.path().join(".gemini").join("antigravity-cli").join("brain").join(agy_id);
        std::fs::create_dir_all(&conv).unwrap();
        std::fs::create_dir_all(brain.join(".system_generated")).unwrap();
        let db = conv.join(format!("{agy_id}.db"));
        let wal = conv.join(format!("{agy_id}.db-wal"));
        std::fs::write(&db, b"dbbytes").unwrap();
        std::fs::write(&wal, b"walbytes").unwrap();
        std::fs::write(brain.join(".system_generated").join("transcript.jsonl"), b"hi").unwrap();

        let agy_rep = delete_session_at(&mk_info(agy_id, &db, "antigravity"), tmp.path(), &idx).unwrap();
        assert!(!db.exists());
        assert!(!wal.exists());
        assert!(!brain.exists(), "companion brain/<id> dir should be removed");
        assert!(agy_rep.removed_paths.len() >= 3);
    }

    #[test]
    fn delete_sqlite_opencode_and_hermes_preserves_other_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let idx = tmp.path().join("session-workspaces.json");

        // OpenCode DB with session_v2 + session + message child table
        let oc_dir = tmp.path().join(".local").join("share").join("opencode");
        std::fs::create_dir_all(&oc_dir).unwrap();
        let oc_db = oc_dir.join("opencode.db");
        {
            let conn = rusqlite::Connection::open(&oc_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, version TEXT, time_updated INTEGER, time_created INTEGER);
                 CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, version TEXT, time_updated INTEGER, time_created INTEGER);
                 CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, body TEXT);
                 INSERT INTO session_v2 VALUES ('ses_del', '/workspace/a', '2.4.3', 100, 100);
                 INSERT INTO session_v2 VALUES ('ses_keep', '/workspace/a', '2.4.3', 200, 200);
                 INSERT INTO session VALUES ('ses_del', '/workspace/a', '1.0', 100, 100);
                 INSERT INTO message VALUES ('m1', 'ses_del', 'bye');
                 INSERT INTO message VALUES ('m2', 'ses_keep', 'stay');",
            )
            .unwrap();
        }
        let rep = delete_session_at(&mk_info("ses_del", &oc_db, "opencode2"), tmp.path(), &idx).unwrap();
        assert!(rep.removed_db_rows >= 3, "rows={}", rep.removed_db_rows);
        assert!(oc_db.is_file(), "shared sqlite DB must NOT be deleted");
        let conn = rusqlite::Connection::open(&oc_db).unwrap();
        let rem_v2: i64 = conn.query_row("SELECT COUNT(*) FROM session_v2", [], |r| r.get(0)).unwrap();
        let rem_msg: i64 = conn.query_row("SELECT COUNT(*) FROM message", [], |r| r.get(0)).unwrap();
        assert_eq!(rem_v2, 1);
        assert_eq!(rem_msg, 1);

        // Hermes DB
        let h_dir = tmp.path().join(".hermes");
        std::fs::create_dir_all(&h_dir).unwrap();
        let h_db = h_dir.join("state.db");
        {
            let conn = rusqlite::Connection::open(&h_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT, title TEXT, started_at REAL, ended_at REAL, message_count INTEGER, archived INTEGER DEFAULT 0);
                 CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT, content TEXT);
                 INSERT INTO sessions VALUES ('h_del', '/workspace/a', 't', 1.0, 2.0, 1, 0);
                 INSERT INTO sessions VALUES ('h_keep', '/workspace/a', 't', 1.0, 2.0, 1, 0);
                 INSERT INTO messages VALUES (1, 'h_del', 'bye');
                 INSERT INTO messages VALUES (2, 'h_keep', 'stay');",
            )
            .unwrap();
        }
        let hrep = delete_session_at(&mk_info("h_del", &h_db, "hermes"), tmp.path(), &idx).unwrap();
        assert_eq!(hrep.removed_db_rows, 2);
        let hconn = rusqlite::Connection::open(&h_db).unwrap();
        let hrem: i64 = hconn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0)).unwrap();
        assert_eq!(hrem, 1);
    }

    #[test]
    fn delete_refuses_remote_and_outside_data_home_and_ambiguous_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let outside = other.path().join("outside.jsonl");
        std::fs::write(&outside, b"safe").unwrap();
        let idx = tmp.path().join("session-workspaces.json");

        // Refuses path outside data_home
        let err = delete_session_at(&mk_info("s1", &outside, "codex"), tmp.path(), &idx).unwrap_err();
        assert!(err.to_string().contains("outside"), "{err}");
        assert!(outside.exists());

        // Refuses remote session
        let mut remote = mk_info("s1", &outside, "codex");
        remote.host = Some("nemesis".to_string());
        let rerr = delete_session_at(&remote, tmp.path(), &idx).unwrap_err();
        assert!(rerr.to_string().contains("remote"), "{rerr}");

        // find_session_unique refuses ambiguous prefix
        let list = vec![
            mk_info("abcd1111-0000-0000-0000-000000000001", &outside, "codex"),
            mk_info("abcd2222-0000-0000-0000-000000000002", &outside, "codex"),
        ];
        assert!(find_session_unique("abcd", &list).unwrap_err().to_string().contains("ambiguous"));
        assert_eq!(find_session_unique("abcd1111", &list).unwrap().id, list[0].id);
    }
}
