use crate::event_index::EventIndex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Per-file tail cursor tracking the last observed metadata alongside the byte
/// offset actually consumed (`consumed_len <= observed_len`). Separating
/// `observed_len` from `consumed_len` keeps truncation/replacement checks
/// anchored to actual file size while incremental reads resume from `consumed_len`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCursor {
    pub mtime: Option<std::time::SystemTime>,
    pub observed_len: u64,
    pub consumed_len: u64,
}

#[derive(Clone)]
pub struct TelemetryState {
    pub index: Arc<Mutex<EventIndex>>,
    /// The `.monitor` directory re-scanned each refresh for every event file.
    /// Containers no longer share one `events.jsonl`: each writes its own
    /// `events.<agent_id>.jsonl` (set via `NEMESIS8_EVENTS_FILE`) so concurrent
    /// cross-container appends can't interleave into corrupt "glued" lines.
    pub monitor_dir: PathBuf,
    /// The legacy shared file + its rotation. Kept as the health label and the
    /// first-load ordering anchor; still tailed for any non-containerised or
    /// pre-upgrade writer that targets it.
    pub events_path: PathBuf,
    pub sibling_path: PathBuf,
    /// `FileCursor` (mtime, observed size, consumed offset) of every event file
    /// seen last refresh, keyed by path. Replaces the four fixed main/sibling
    /// guards: change detection, first-load flag (`is_empty`), and per-file
    /// cursors all key off this map uniformly across per-agent files.
    pub file_states: Arc<Mutex<std::collections::HashMap<PathBuf, FileCursor>>>,
    pub cap: usize,
    pub broadcast_tx: tokio::sync::broadcast::Sender<serde_json::Value>,
    pub token_cache: Arc<Mutex<std::collections::HashMap<String, (std::time::SystemTime, u64)>>>,
    pub net_cache: Arc<Mutex<std::collections::HashMap<String, (u64, u64, u64)>>>,
    /// Lume-backed SEARCH corpus (#79). The ring above serves the live jobs;
    /// any query with `q` routes here for ranked, full-history retrieval.
    pub event_store: Arc<Mutex<crate::event_store::EventStore>>,
    /// Session-transcript tailer synthesizing `tool_call` events (who called
    /// what, with which params) into the pipeline. Polled with the fleet join.
    pub tool_tailer: Arc<Mutex<crate::tool_events::ToolCallTailer>>,
    /// Tool-call tailer for providers whose transcript is a shared sqlite db
    /// (opencode, hermes) rather than JSONL. Polled alongside `tool_tailer`.
    pub sqlite_tool_tailer: Arc<Mutex<crate::tool_events::SqliteToolTailer>>,
    /// Host-synthesized events that are NOT in events.jsonl (tool_call from the
    /// tailer). refresh() rebuilds the ring from disk every ~1s, which would
    /// wipe anything not on disk — so these are buffered here and re-injected
    /// into the ring after every rebuild. Bounded (last SYNTHETIC_CAP).
    pub synthetic: Arc<Mutex<std::collections::VecDeque<serde_json::Value>>>,
    /// Recently-seen ids of externally-PUSHED events (Hyperia's host-pane
    /// sidecar via `POST /telemetry/ingest`), per agent, so a retry after a
    /// gateway-down buffer flush can't double-write. Best-effort within a
    /// session: memory-only, lost on gateway restart. Bounded (INGEST_SEEN_CAP
    /// ids/agent); the HashSet is membership, the VecDeque is FIFO eviction.
    pub ingest_seen: Arc<
        Mutex<
            std::collections::HashMap<
                String,
                (
                    std::collections::VecDeque<String>,
                    std::collections::HashSet<String>,
                ),
            >,
        >,
    >,
}

/// Cap on the retained synthetic-event buffer (tool_call events survive ring
/// rebuilds up to this many).
const SYNTHETIC_CAP: usize = 2000;

/// Per-agent cap on retained pushed-event ids for dedup.
const INGEST_SEEN_CAP: usize = 8192;

impl TelemetryState {
    pub fn new(cap: usize) -> Self {
        let home = crate::paths::data_home();
        let monitor_dir = home.join(".monitor");
        let events_path = monitor_dir.join("events.jsonl");
        let sibling_path = monitor_dir.join("events.jsonl.1");
        let (tx, _) = tokio::sync::broadcast::channel(1024);
        Self {
            index: Arc::new(Mutex::new(EventIndex::new(cap))),
            monitor_dir,
            events_path,
            sibling_path,
            file_states: Arc::new(Mutex::new(std::collections::HashMap::new())),
            cap,
            broadcast_tx: tx,
            token_cache: Arc::new(Mutex::new(std::collections::HashMap::new())),
            net_cache: Arc::new(Mutex::new(std::collections::HashMap::new())),
            event_store: Arc::new(Mutex::new(crate::event_store::EventStore::new())),
            tool_tailer: Arc::new(Mutex::new(crate::tool_events::ToolCallTailer::new())),
            sqlite_tool_tailer: Arc::new(Mutex::new(crate::tool_events::SqliteToolTailer::new())),
            synthetic: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            ingest_seen: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Append externally-pushed events to this agent's OWN events file — the
    /// same `events.<agent_id>.jsonl` a container would write — so the existing
    /// multi-file tail ingests them into the ring, the lume store, and the SSE
    /// broadcast exactly like container telemetry. This is the write side of
    /// `POST /telemetry/ingest`: Hyperia's sidecar watches host (non-n8) panes
    /// and pushes their file activity here, making the gateway the server of
    /// record for host-native agents too.
    ///
    /// Each event is stamped with `agent_id` when it lacks one, then written as
    /// one JSON line (serde never emits an interior newline). Events carrying an
    /// `id` are deduped against the per-agent ring so a retried batch is not
    /// double-written. Returns `(accepted, deduped)`. The caller is responsible
    /// for validating `agent_id` (filesystem-safe, not the `n8-` container
    /// namespace) and the per-event shape before calling.
    pub fn append_pushed_events(
        &self,
        agent_id: &str,
        events: &[serde_json::Value],
    ) -> std::io::Result<(usize, usize)> {
        use std::io::Write;
        let path = self.monitor_dir.join(format!("events.{agent_id}.jsonl"));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let mut seen = self.ingest_seen.lock().unwrap_or_else(|p| p.into_inner());
        let (order, members) = seen.entry(agent_id.to_string()).or_default();

        let mut out = String::new();
        let mut accepted = 0usize;
        let mut deduped = 0usize;
        let mut batch_seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut batch_ids: Vec<String> = Vec::new();
        for ev in events {
            let ev_id = ev.get("id").and_then(|v| v.as_str());
            if let Some(id) = ev_id {
                if members.contains(id) || batch_seen.contains(id) {
                    deduped += 1;
                    continue;
                }
            }
            let mut obj = ev.clone();
            if let Some(map) = obj.as_object_mut() {
                map.entry("agent_id")
                    .or_insert_with(|| serde_json::Value::String(agent_id.to_string()));
            }
            if let Ok(line) = serde_json::to_string(&obj) {
                if let Some(id) = ev_id {
                    batch_seen.insert(id);
                    batch_ids.push(id.to_string());
                }
                out.push_str(&line);
                out.push('\n');
                accepted += 1;
            }
        }

        if !out.is_empty() {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)?;
            file.write_all(out.as_bytes())?;
        }

        // Only record accepted IDs in the dedup ring AFTER the disk write
        // succeeds, so a failed write (503) never poisons a caller's retry.
        for id in batch_ids {
            members.insert(id.clone());
            order.push_back(id);
            while order.len() > INGEST_SEEN_CAP {
                if let Some(evicted) = order.pop_front() {
                    members.remove(&evicted);
                }
            }
        }
        Ok((accepted, deduped))
    }
    /// Ingest events synthesized host-side (not written to events.jsonl) — the
    /// tailer's `tool_call` events. Adds each to the live ring, the search
    /// store, and the SSE broadcast ONCE, and buffers it so refresh() can
    /// re-inject it into the ring after the next disk rebuild. Lock order
    /// index → store → synthetic (matches refresh()).
    pub fn ingest_synthetic(&self, events: Vec<serde_json::Value>) {
        if events.is_empty() {
            return;
        }
        let mut ring = self.index.lock().unwrap_or_else(|p| p.into_inner());
        let mut store = self.event_store.lock().unwrap_or_else(|p| p.into_inner());
        let mut buf = self.synthetic.lock().unwrap_or_else(|p| p.into_inner());
        for e in events {
            ring.ingest_value(e.clone());
            store.ingest_value(e.clone());
            let _ = self.broadcast_tx.send(e.clone());
            buf.push_back(e);
            while buf.len() > SYNTHETIC_CAP {
                buf.pop_front();
            }
        }
    }

    pub fn refresh(&self) {
        // Every event file in the monitor dir: the legacy shared file + its
        // rotation, plus one `events.<agent_id>.jsonl` (+`.1`) per container.
        // Siblings (`.1`, the OLDER events) are ordered before their live file
        // so, when the total exceeds the ring cap, the newer events win.
        let files = discover_event_files(&self.monitor_dir, &self.events_path, &self.sibling_path);

        // Current (mtime, size) for each file; absent files read as (None, 0).
        let current: Vec<(PathBuf, Option<std::time::SystemTime>, u64)> = files
            .iter()
            .map(|p| {
                let (mt, sz) = std::fs::metadata(p)
                    .map(|m| (Some(m.modified().unwrap_or(std::time::UNIX_EPOCH)), m.len()))
                    .unwrap_or((None, 0));
                (p.clone(), mt, sz)
            })
            .collect();

        let mut states = self.file_states.lock().unwrap_or_else(|p| p.into_inner());
        let first_load = states.is_empty();
        let is_sibling = |p: &Path| p.to_string_lossy().ends_with(".jsonl.1");

        // Detect change and collect per-file read ranges for incremental ring +
        // search-store ingestion and SSE broadcast. Full rebuilds only run on
        // initial load, truncation/rotation, equal-size replacement, file
        // disappearance, or rotated sibling updates.
        let mut changed = false;
        let mut needs_full_rebuild = first_load;
        let mut growth: Vec<(PathBuf, u64, u64)> = Vec::new();
        for (p, mt, sz) in &current {
            match states.get(p) {
                Some(prev) => {
                    if prev.mtime != *mt || prev.observed_len != *sz {
                        changed = true;
                    }
                    if prev.mtime.is_some() && mt.is_none() {
                        needs_full_rebuild = true;
                    } else if *sz > prev.observed_len {
                        if is_sibling(p) {
                            needs_full_rebuild = true;
                        }
                        growth.push((p.clone(), prev.consumed_len, *sz));
                    } else if *sz < prev.observed_len {
                        // Rotation/truncation: rebuild and re-stream new file from 0.
                        needs_full_rebuild = true;
                        if *sz > 0 {
                            growth.push((p.clone(), 0, *sz));
                        }
                    } else if prev.mtime != *mt && *sz > 0 {
                        if prev.consumed_len < *sz {
                            // Trailing fragment edited/completed in place at equal size.
                            if is_sibling(p) {
                                needs_full_rebuild = true;
                            }
                            growth.push((p.clone(), prev.consumed_len, *sz));
                        } else {
                            // Equal-size replacement of a complete file.
                            needs_full_rebuild = true;
                            growth.push((p.clone(), 0, *sz));
                        }
                    }
                }
                None => {
                    changed = true;
                    if mt.is_some() && is_sibling(p) {
                        needs_full_rebuild = true;
                    }
                    if *sz > 0 && !first_load {
                        growth.push((p.clone(), 0, *sz));
                    }
                }
            }
        }
        // A file that disappeared (dir pruned) also counts as a change so the
        // ring and search store rebuild without it.
        if states.keys().any(|k| !current.iter().any(|(p, _, _)| p == k)) {
            changed = true;
            needs_full_rebuild = true;
        }

        if !changed {
            return;
        }

        let mut partial_cursors: std::collections::HashMap<PathBuf, u64> =
            std::collections::HashMap::new();
        let mut incremental_events: Vec<serde_json::Value> = Vec::new();
        if !first_load && !growth.is_empty() {
            for (p, start, end) in &growth {
                match read_growth_events(p, *start, *end) {
                    Ok((events, consumed_end)) => {
                        incremental_events.extend(events);
                        partial_cursors.insert(p.clone(), consumed_end);
                    }
                    Err(_) => {
                        // Transient read failure or mid-read shrink: fall back to full rebuild.
                        needs_full_rebuild = true;
                    }
                }
            }
        }

        if needs_full_rebuild {
            let rebuilt_cursors = self.rebuild_from_disk(&current, &states, first_load);
            if !first_load {
                for v in incremental_events {
                    let _ = self.broadcast_tx.send(v);
                }
            }
            *states = current
                .into_iter()
                .map(|(p, _, _)| {
                    let cursor = rebuilt_cursors
                        .get(&p)
                        .cloned()
                        .unwrap_or_else(|| {
                            states.get(&p).cloned().unwrap_or(FileCursor {
                                mtime: None,
                                observed_len: 0,
                                consumed_len: 0,
                            })
                        });
                    (p, cursor)
                })
                .collect();
            return;
        }

        if !incremental_events.is_empty() {
            let mut index_guard = self.index.lock().unwrap_or_else(|p| p.into_inner());
            let mut store = self.event_store.lock().unwrap_or_else(|p| p.into_inner());
            for v in &incremental_events {
                index_guard.ingest_value(v.clone());
                store.ingest_value(v.clone());
            }
            drop(store);
            drop(index_guard);
            for v in incremental_events {
                let _ = self.broadcast_tx.send(v);
            }
        }

        *states = current
            .into_iter()
            .map(|(p, mt, sz)| {
                let cursor = if let Some(&consumed_len) = partial_cursors.get(&p) {
                    FileCursor {
                        mtime: mt,
                        observed_len: sz,
                        consumed_len,
                    }
                } else if sz == 0 {
                    FileCursor {
                        mtime: mt,
                        observed_len: 0,
                        consumed_len: 0,
                    }
                } else if let Some(prev) = states.get(&p) {
                    prev.clone()
                } else {
                    FileCursor {
                        mtime: mt,
                        observed_len: sz,
                        consumed_len: sz,
                    }
                };
                (p, cursor)
            })
            .collect();
    }

    /// Rebuild `index` and `event_store` from `&current`, skipping any
    /// incomplete trailing bytes beyond `consumed_len`, and re-inject
    /// `synthetic` into both. Files that fail to read preserve `prev_states`.
    fn rebuild_from_disk(
        &self,
        current: &[(PathBuf, Option<std::time::SystemTime>, u64)],
        prev_states: &std::collections::HashMap<PathBuf, FileCursor>,
        first_load: bool,
    ) -> std::collections::HashMap<PathBuf, FileCursor> {
        let is_sibling = |p: &Path| p.to_string_lossy().ends_with(".jsonl.1");
        let empty_cursor = || FileCursor {
            mtime: None,
            observed_len: 0,
            consumed_len: 0,
        };
        let preserve_prev = |p: &Path| prev_states.get(p).cloned().unwrap_or_else(empty_cursor);

        let mut cursors: std::collections::HashMap<PathBuf, FileCursor> =
            std::collections::HashMap::new();
        let mut failed_reads: std::collections::HashSet<PathBuf> =
            std::collections::HashSet::new();

        for (p, mt, _) in current {
            if mt.is_none() {
                cursors.insert(p.clone(), empty_cursor());
                continue;
            }
            match compute_file_cursor(p) {
                Ok(c) => {
                    cursors.insert(p.clone(), c);
                }
                Err(_) => {
                    failed_reads.insert(p.clone());
                    cursors.insert(p.clone(), preserve_prev(p));
                }
            }
        }

        // Rebuild the bounded ring from every readable file's tail up to its
        // `consumed_len`, oldest file first so newest events win.
        let mut new_index = EventIndex::new(self.cap);
        for p in ring_load_order(current, &self.events_path, std::time::SystemTime::now()) {
            if failed_reads.contains(&p) {
                continue;
            }
            let limit = cursors.get(&p).map(|c| c.consumed_len).unwrap_or(0);
            if read_tail_into_index(&mut new_index, &p, self.cap, limit).is_err() {
                failed_reads.insert(p.clone());
                cursors.insert(p.clone(), preserve_prev(&p));
            }
        }

        // Rebuild the search store across siblings first, then live files,
        // respecting each file's `consumed_len`.
        let mut new_store = crate::event_store::EventStore::new();
        let mut loaded = 0usize;
        for want_sibling in [true, false] {
            for (p, mt, _) in current {
                if mt.is_none()
                    || is_sibling(p) != want_sibling
                    || failed_reads.contains(p)
                {
                    continue;
                }
                let (consumed_len, observed_len) = cursors
                    .get(p)
                    .map(|c| (c.consumed_len, c.observed_len))
                    .unwrap_or((0, 0));
                match ingest_file_prefix_into_store(&mut new_store, p, consumed_len, observed_len) {
                    Ok(n) => loaded += n,
                    Err(_) => {
                        failed_reads.insert(p.clone());
                        cursors.insert(p.clone(), preserve_prev(p));
                    }
                }
            }
        }
        // Swap index + store atomically in documented lock order (index → store → synthetic)
        // and re-inject host-synthesized tool_call events into both.
        let mut index_guard = self.index.lock().unwrap_or_else(|p| p.into_inner());
        let mut store_guard = self.event_store.lock().unwrap_or_else(|p| p.into_inner());
        let buf = self.synthetic.lock().unwrap_or_else(|p| p.into_inner());

        *index_guard = new_index;
        for e in buf.iter() {
            index_guard.ingest_value(e.clone());
        }

        *store_guard = new_store;
        for e in buf.iter() {
            store_guard.ingest_value(e.clone());
        }

        if first_load && loaded > 0 {
            tracing::info!(docs = loaded, "event search store loaded (lume)");
        }

        cursors
    }
}

/// Every event file the gateway should tail: the legacy shared `events.jsonl`
/// (+ its `.1` rotation) plus one `events.<agent_id>.jsonl` (+`.1`) per
/// container. `main`/`sibling` are always included even when absent so a
/// freshly-started gateway behaves exactly as before until containers appear.
/// Event files untouched this long belong to stopped containers; they stay on
/// disk but no longer feed the ring.
const RING_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(48 * 3600);

/// The order files load into the bounded ring, which evicts the oldest
/// insertions: rotated siblings first, then live files, each group oldest
/// mtime first. Loading by name let a stopped container that sorts late
/// (`events.n8-witty-*`) evict a running one's events entirely. Stale files
/// are skipped; the legacy main file always loads.
fn ring_load_order(
    current: &[(PathBuf, Option<std::time::SystemTime>, u64)],
    main: &Path,
    now: std::time::SystemTime,
) -> Vec<PathBuf> {
    let is_sibling = |p: &Path| p.to_string_lossy().ends_with(".jsonl.1");
    let mut v: Vec<(bool, std::time::SystemTime, PathBuf)> = current
        .iter()
        .filter_map(|(p, mt, _)| {
            let mt = (*mt)?;
            let stale = now.duration_since(mt).map(|d| d > RING_STALE_AFTER).unwrap_or(false);
            (p.as_path() == main || !stale).then(|| (!is_sibling(p), mt, p.clone()))
        })
        .collect();
    v.sort();
    v.into_iter().map(|(_, _, p)| p).collect()
}

fn discover_event_files(dir: &Path, main: &Path, sibling: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = vec![main.to_path_buf(), sibling.to_path_buf()];
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("events") && (name.ends_with(".jsonl") || name.ends_with(".jsonl.1"))
            {
                let p = entry.path();
                if !v.contains(&p) {
                    v.push(p);
                }
            }
        }
    }
    v.sort();
    v.dedup();
    v
}

/// Parse one physical line into the JSON objects it holds. Normally that's
/// exactly one, but concurrent appends to a bind-mounted file can glue two
/// objects onto a single line (`{..}{..}`); a streaming deserializer pulls each
/// out so neither is dropped. Stops at the first unparseable remainder.
fn parse_jsonl_fragment(line: &str) -> Vec<serde_json::Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let de = serde_json::Deserializer::from_str(trimmed).into_iter::<serde_json::Value>();
    for v in de {
        match v {
            Ok(val) => out.push(val),
            Err(_) => break,
        }
    }
    out
}

const MAX_PARTIAL_TRAILING_BYTES: usize = 1024 * 1024;

/// Split `buf` (starting at byte offset `base_offset`) into
/// `(consumed_slice, consumed_end_offset)`. Holds back an incomplete trailing
/// line without `\n` within `MAX_PARTIAL_TRAILING_BYTES` so the next refresh
/// completes it instead of dropping or half-parsing a torn concurrent write.
fn split_consumed_prefix(base_offset: u64, buf: &[u8]) -> (&[u8], u64) {
    let end = base_offset + buf.len() as u64;
    let rem_start = match buf.iter().rposition(|&b| b == b'\n') {
        Some(idx) => idx + 1,
        None => 0,
    };
    let rem = &buf[rem_start..];
    if rem.is_empty() {
        return (buf, end);
    }
    let rem_str = String::from_utf8_lossy(rem);
    let trimmed = rem_str.trim();
    if trimmed.is_empty()
        || serde_json::from_str::<serde_json::Value>(trimmed).is_ok()
        || rem.len() > MAX_PARTIAL_TRAILING_BYTES
    {
        (buf, end)
    } else {
        (&buf[..rem_start], base_offset + rem_start as u64)
    }
}

/// Inspect `path` on disk to determine `(mtime, observed_len, consumed_len)`
/// using `split_consumed_prefix` on the trailing bytes.
fn compute_file_cursor(path: &Path) -> std::io::Result<FileCursor> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let meta = f.metadata()?;
    let mtime = Some(meta.modified().unwrap_or(std::time::UNIX_EPOCH));
    let size = meta.len();
    if size == 0 {
        return Ok(FileCursor {
            mtime,
            observed_len: 0,
            consumed_len: 0,
        });
    }

    // Fast path: files ending with `\n` consume all bytes without scanning up to 1 MiB.
    f.seek(SeekFrom::Start(size - 1))?;
    let mut probe = Vec::new();
    f.read_to_end(&mut probe)?;
    if probe.as_slice() == b"\n" {
        return Ok(FileCursor {
            mtime,
            observed_len: size,
            consumed_len: size,
        });
    }

    let meta = f.metadata()?;
    let mut mtime = Some(meta.modified().unwrap_or(std::time::UNIX_EPOCH));
    let size = meta.len();
    if size == 0 {
        return Ok(FileCursor {
            mtime,
            observed_len: 0,
            consumed_len: 0,
        });
    }
    let tail_start = size.saturating_sub((MAX_PARTIAL_TRAILING_BYTES + 1) as u64);
    f.seek(SeekFrom::Start(tail_start))?;
    let mut tail = Vec::new();
    f.read_to_end(&mut tail)?;
    let observed_len = tail_start + tail.len() as u64;
    if observed_len < size {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "event file shrunk while inspecting cursor",
        ));
    }
    if observed_len != size {
        if let Ok(m) = f.metadata() {
            mtime = Some(m.modified().unwrap_or(std::time::UNIX_EPOCH));
        }
    }
    let (_, consumed_len) = split_consumed_prefix(tail_start, &tail);
    Ok(FileCursor {
        mtime,
        observed_len,
        consumed_len,
    })
}

/// Bulk-load `[0..consumed_len)` of `path` into `store` (using `ingest_file`
/// for single-pass BM25 base build when there is no unconsumed trailing fragment).
fn ingest_file_prefix_into_store(
    store: &mut crate::event_store::EventStore,
    path: &Path,
    consumed_len: u64,
    observed_len: u64,
) -> std::io::Result<usize> {
    use std::io::{BufRead, Read};
    if consumed_len == 0 {
        return Ok(0);
    }
    let f = std::fs::File::open(path)?;
    if consumed_len == observed_len && f.metadata()?.len() == observed_len {
        return store.ingest_file(path);
    }
    let before = store.len();
    let reader = std::io::BufReader::new(f.take(consumed_len));
    for line in reader.lines() {
        let line = line?;
        for v in parse_jsonl_fragment(&line) {
            store.ingest_value(v);
        }
    }
    Ok(store.len().saturating_sub(before))
}

/// Read newly appended bytes `[start..end)` from `path`, returning parsed JSON
/// events and the byte offset actually consumed. If the slice ends mid-line
/// with an incomplete JSON fragment (< 1 MiB), holds the cursor at the start of
/// that trailing line so the next refresh completes it instead of dropping a
/// torn concurrent write.
fn read_growth_events(
    path: &Path,
    start: u64,
    end: u64,
) -> std::io::Result<(Vec<serde_json::Value>, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    if end <= start {
        return Ok((Vec::new(), start));
    }
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(start))?;
    let expected = (end - start) as usize;
    let mut buf = Vec::with_capacity(expected);
    f.take(end - start).read_to_end(&mut buf)?;
    if buf.len() < expected {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "event file truncated during incremental read",
        ));
    }

    let (consumed, consumed_end) = split_consumed_prefix(start, &buf);
    let mut events = Vec::new();
    if !consumed.is_empty() {
        let chunk = String::from_utf8_lossy(consumed);
        for line in chunk.lines() {
            events.extend(parse_jsonl_fragment(line));
        }
    }
    Ok((events, consumed_end))
}

fn read_tail_into_index(
    index: &mut EventIndex,
    path: &Path,
    cap: usize,
    max_len: u64,
) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    if max_len == 0 {
        return Ok(());
    }
    let mut f = std::fs::File::open(path)?;
    let size = f.metadata()?.len().min(max_len);
    if size == 0 {
        return Ok(());
    }
    let window = (cap as u64).saturating_mul(256).min(32 * 1024 * 1024);
    let start = size.saturating_sub(window);
    f.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((size - start) as usize);
    f.take(size - start).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let body: &str = if start > 0 {
        text.find('\n').map(|i| &text[i + 1..]).unwrap_or("")
    } else {
        &text
    };
    for line in body.lines() {
        for v in parse_jsonl_fragment(line) {
            index.ingest_value(v);
        }
    }
    Ok(())
}

/// One agent's current + recent network throughput, derived from the index.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentNet {
    pub agent_id: String,
    pub rx_bps: u64,       // latest sample
    pub tx_bps: u64,       // latest sample
    pub history: Vec<u64>, // last N (rx+tx) totals, oldest→newest, for the sparkline
    pub last_ts: u64,      // newest sample ts (for stale detection)
}

/// Scan the index for `metric` events, group by agent_id, newest-last.
/// `window` = how many recent samples to keep for the sparkline (e.g. 16).
pub fn agent_net_stats(index: &EventIndex, window: usize) -> Vec<AgentNet> {
    use crate::event_index::EventQuery;
    let mut events = index.query(&EventQuery {
        kinds: vec!["metric".into()],
        limit: usize::MAX,
        ..Default::default()
    });
    // query() returns newest-first, so reverse to process oldest-to-newest
    events.reverse();

    let mut map: std::collections::BTreeMap<String, AgentNet> = std::collections::BTreeMap::new();
    for e in events {
        let Some(ref agent_id) = e.agent_id else {
            continue;
        };
        let rx = e
            .raw
            .get("net_rx_bps")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let tx = e
            .raw
            .get("net_tx_bps")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let ts = e.ts;

        if let Some(net) = map.get_mut(agent_id) {
            net.rx_bps = rx;
            net.tx_bps = tx;
            net.last_ts = ts;
            net.history.push(rx + tx);
            if net.history.len() > window {
                net.history.remove(0);
            }
        } else {
            map.insert(
                agent_id.clone(),
                AgentNet {
                    agent_id: agent_id.clone(),
                    rx_bps: rx,
                    tx_bps: tx,
                    history: vec![rx + tx],
                    last_ts: ts,
                },
            );
        }
    }
    map.into_values().collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetContainer {
    pub name: String,
    pub provider: String,
    pub model: String,
    pub workspace: String,
    pub state: String,
    pub uptime: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetRow {
    pub agent_id: String,
    pub provider: String,
    pub model: String,
    pub workspace: String,
    pub state: String,
    pub uptime: u64,
    pub cpu_pct: f64,
    pub mem_used_kb: u64,
    pub net_rx_bps: u64,
    pub net_tx_bps: u64,
    pub tok_s: u64,
    pub last_ts: u64,
    /// Host path to the agent's newest session transcript, when resolvable.
    /// Additive — lets the Hyperia telemetry pusher read cumulative token
    /// usage without re-listing sessions. Clients tolerate the extra field.
    #[serde(default)]
    pub session_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeMetrics {
    pub cpu_pct: f64,
    pub mem_used_kb: u64,
    pub net_rx_bps: u64,
    pub net_tx_bps: u64,
}

pub fn fleet_rows(
    index: &EventIndex,
    containers: &[FleetContainer],
    sessions: &[crate::session::SessionInfo],
    token_cache: &Mutex<std::collections::HashMap<String, (std::time::SystemTime, u64)>>,
    runtime_metrics: &std::collections::HashMap<String, RuntimeMetrics>,
) -> Vec<FleetRow> {
    use crate::event_index::EventQuery;
    let events = index.query(&EventQuery {
        kinds: vec!["metric".into()],
        limit: usize::MAX,
        ..Default::default()
    });

    let mut newest_metrics = std::collections::HashMap::new();
    for e in events {
        if let Some(ref agent_id) = e.agent_id {
            if !newest_metrics.contains_key(agent_id) {
                newest_metrics.insert(agent_id.clone(), e);
            }
        }
    }

    containers
        .iter()
        .map(|c| {
            let metric = newest_metrics.get(&c.name);
            let fallback_cpu = metric
                .and_then(|e| e.raw.get("cpu_pct").and_then(|v| v.as_f64()))
                .unwrap_or(0.0);
            let fallback_mem = metric
                .and_then(|e| e.raw.get("mem_used_kb").and_then(|v| v.as_u64()))
                .unwrap_or(0);
            let fallback_rx = metric
                .and_then(|e| e.raw.get("net_rx_bps").and_then(|v| v.as_u64()))
                .unwrap_or(0);
            let fallback_tx = metric
                .and_then(|e| e.raw.get("net_tx_bps").and_then(|v| v.as_u64()))
                .unwrap_or(0);
            let last_ts = metric.map(|e| e.ts).unwrap_or(0);

            // Use runtime true metrics if present; fallback to events if None/failed
            let (cpu_pct, mem_used_kb, net_rx_bps, net_tx_bps) = if let Some(rm) = runtime_metrics.get(&c.name) {
                (rm.cpu_pct, rm.mem_used_kb, rm.net_rx_bps, rm.net_tx_bps)
            } else {
                (fallback_cpu, fallback_mem, fallback_rx, fallback_tx)
            };

            // Calculate tokens per second (tok_s) from the newest session
            let newest_session = sessions
                .iter()
                .filter(|s| {
                    s.provider.as_deref() == Some(c.provider.as_str())
                        && s.workspace.as_deref() == Some(c.workspace.as_str())
                })
                .max_by(|a, b| a.modified.cmp(&b.modified));

            let mut tok_s = 0;
            if let Some(s) = newest_session {
                let session_path = &s.path;
                if let Ok(meta) = std::fs::metadata(session_path) {
                    if let Ok(mtime) = meta.modified() {
                        let mut cache = token_cache.lock().unwrap_or_else(|p| p.into_inner());
                        if let Some(&(cached_mtime, cached_tok_s)) = cache.get(session_path) {
                            if cached_mtime == mtime {
                                tok_s = cached_tok_s;
                            } else {
                                tok_s = calculate_tokens_per_sec(session_path);
                                cache.insert(session_path.clone(), (mtime, tok_s));
                            }
                        } else {
                            tok_s = calculate_tokens_per_sec(session_path);
                            cache.insert(session_path.clone(), (mtime, tok_s));
                        }
                    }
                }
            }

            FleetRow {
                agent_id: c.name.clone(),
                provider: c.provider.clone(),
                model: c.model.clone(),
                workspace: c.workspace.clone(),
                state: c.state.clone(),
                uptime: c.uptime,
                cpu_pct,
                mem_used_kb,
                net_rx_bps,
                net_tx_bps,
                tok_s,
                last_ts,
                session_path: newest_session.map(|s| s.path.clone()),
            }
        })
        .collect()
}

/// Input/output tokens from turns in `path` strictly newer than `since_epoch`
/// (unix secs), for the Hyperia telemetry push. Returns (new_input, new_output,
/// new_cursor). Reads only the tail — an agent completes few turns per 3s push.
///
/// Handles both transcript dialects (verified against live sessions 2026-08-20):
///   - claude:  {type:assistant, message:{usage:{input_tokens, output_tokens}}}
///   - codex:   {type:event_msg, payload:{type:token_count,
///                info:{last_token_usage:{input_tokens, output_tokens}}}}
/// Both carry PER-TURN usage, so summing new turns is correct for each.
/// Providers with other formats (grok, agy protobuf) still report 0.
pub fn token_delta_since(path: &str, since_epoch: i64) -> (u64, u64, i64) {
    let lines = match crate::transcript::read_tail(path, 200) {
        Ok(l) => l,
        Err(_) => return (0, 0, since_epoch),
    };
    let mut new_in = 0u64;
    let mut new_out = 0u64;
    let mut cursor = since_epoch;
    for line in lines {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        let epoch = val
            .get("timestamp")
            .and_then(|t| t.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp())
            .unwrap_or(0);
        if epoch <= since_epoch {
            continue;
        }
        // claude turn
        let claude = (val.get("type").and_then(|t| t.as_str()) == Some("assistant"))
            .then(|| val.get("message").and_then(|m| m.get("usage")))
            .flatten();
        // codex token_count event
        let codex = (val.get("type").and_then(|t| t.as_str()) == Some("event_msg"))
            .then(|| val.get("payload"))
            .flatten()
            .filter(|p| p.get("type").and_then(|t| t.as_str()) == Some("token_count"))
            .and_then(|p| p.get("info"))
            .and_then(|i| i.get("last_token_usage"));
        if let Some(usage) = claude.or(codex) {
            let i = usage.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
            let o = usage.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
            if i > 0 || o > 0 {
                new_in += i;
                new_out += o;
                cursor = cursor.max(epoch);
            }
        }
    }
    (new_in, new_out, cursor)
}

fn calculate_tokens_per_sec(path: &str) -> u64 {
    let lines = match crate::transcript::read_tail(path, 50) {
        Ok(l) => l,
        Err(_) => return 0,
    };

    let mut sum_tokens = 0u64;
    for line in lines {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
            if val.get("type").and_then(|t| t.as_str()) == Some("assistant") {
                if let Some(ts_str) = val.get("timestamp").and_then(|t| t.as_str()) {
                    if let Some(age_secs) = parse_ts_secs_ago(ts_str) {
                        if age_secs >= 0 && age_secs <= 60 {
                            if let Some(message) = val.get("message") {
                                if let Some(usage) = message.get("usage") {
                                    if let Some(out_tok) =
                                        usage.get("output_tokens").and_then(|o| o.as_u64())
                                    {
                                        sum_tokens += out_tok;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    (sum_tokens as f64 / 60.0).round() as u64
}

fn parse_ts_secs_ago(ts_str: &str) -> Option<i64> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts_str) {
        let now = chrono::Utc::now();
        let diff = now.signed_duration_since(dt.with_timezone(&chrono::Utc));
        return Some(diff.num_seconds());
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryHealth {
    pub events_path: String,
    pub indexed: usize,
    pub newest_ts: u64,
    pub lag_secs: u64,
    pub tagged_ratio: f64,
}

pub fn health(index: &EventIndex, path: &Path) -> TelemetryHealth {
    use crate::event_index::EventQuery;
    let all_events = index.query(&EventQuery {
        limit: usize::MAX,
        ..Default::default()
    });
    let indexed = all_events.len();
    let newest_ts = all_events.first().map(|e| e.ts).unwrap_or(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let lag_secs = if newest_ts == 0 || now < newest_ts {
        0
    } else {
        now - newest_ts
    };
    let tagged = all_events.iter().filter(|e| e.agent_id.is_some()).count();
    let tagged_ratio = if indexed == 0 {
        1.0
    } else {
        tagged as f64 / indexed as f64
    };

    TelemetryHealth {
        events_path: path.to_string_lossy().to_string(),
        indexed,
        newest_ts,
        lag_secs,
        tagged_ratio,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ring_loads_oldest_files_first_and_skips_stale_ones() {
        use std::time::{Duration, SystemTime};
        let now = SystemTime::now();
        let at = |h: u64| Some(now - Duration::from_secs(h * 3600));
        let p = |n: &str| PathBuf::from(format!("/m/{n}"));
        let main = p("events.jsonl");
        let current = vec![
            (main.clone(), at(100), 1),                       // legacy main: always loads
            (p("events.n8-vivid-otter.jsonl"), at(0), 1),     // running, sorts early by name
            (p("events.n8-witty-lynx.jsonl"), at(40), 1),     // stopped, sorts late by name
            (p("events.n8-witty-lynx.jsonl.1"), at(41), 1),   // its rotation
            (p("events.n8-amber-eel.jsonl"), at(90), 1),      // stale: skipped
            (p("events.n8-gone.jsonl"), None, 0),             // absent: skipped
        ];
        let order = ring_load_order(&current, &main, now);
        assert_eq!(
            order,
            vec![
                p("events.n8-witty-lynx.jsonl.1"),
                main.clone(),
                p("events.n8-witty-lynx.jsonl"),
                p("events.n8-vivid-otter.jsonl"),
            ],
            "siblings, then live files oldest first: the running container loads last and wins"
        );
    }

    use super::*;
    use crate::event_index::EventIndex;
    use serde_json::json;

    #[test]
    fn test_agent_net_stats() {
        let mut index = EventIndex::new(10);
        index.ingest_value(json!({
            "kind": "metric",
            "agent_id": "agent-1",
            "net_rx_bps": 100,
            "net_tx_bps": 50,
            "ts": 1000
        }));
        index.ingest_value(json!({
            "kind": "metric",
            "agent_id": "agent-1",
            "net_rx_bps": 120,
            "net_tx_bps": 60,
            "ts": 1005
        }));
        // Untagged event (should be skipped)
        index.ingest_value(json!({
            "kind": "metric",
            "net_rx_bps": 200,
            "net_tx_bps": 100,
            "ts": 1006
        }));
        index.ingest_value(json!({
            "kind": "metric",
            "agent_id": "agent-2",
            "net_rx_bps": 10,
            "net_tx_bps": 20,
            "ts": 1007
        }));

        let stats = agent_net_stats(&index, 2);
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].agent_id, "agent-1");
        assert_eq!(stats[0].rx_bps, 120);
        assert_eq!(stats[0].tx_bps, 60);
        assert_eq!(stats[0].last_ts, 1005);
        assert_eq!(stats[0].history, vec![150, 180]); // 100+50, 120+60

        assert_eq!(stats[1].agent_id, "agent-2");
        assert_eq!(stats[1].rx_bps, 10);
        assert_eq!(stats[1].tx_bps, 20);
        assert_eq!(stats[1].last_ts, 1007);
        assert_eq!(stats[1].history, vec![30]);
    }

    #[test]
    fn test_fleet_rows() {
        let mut index = EventIndex::new(10);
        index.ingest_value(json!({
            "kind": "metric",
            "agent_id": "agent-1",
            "cpu_pct": 5.0,
            "mem_used_kb": 1024,
            "net_rx_bps": 50,
            "net_tx_bps": 50,
            "ts": 1000
        }));
        index.ingest_value(json!({
            "kind": "metric",
            "agent_id": "agent-1",
            "cpu_pct": 10.0,
            "mem_used_kb": 2048,
            "net_rx_bps": 60,
            "net_tx_bps": 60,
            "ts": 1005
        }));

        let containers = vec![
            FleetContainer {
                name: "agent-1".to_string(),
                provider: "docker".to_string(),
                model: "gpt-5.5".to_string(),
                workspace: "/work".to_string(),
                state: "running".to_string(),
                uptime: 100,
            },
            FleetContainer {
                name: "agent-2".to_string(),
                provider: "docker".to_string(),
                model: "".to_string(),
                workspace: "/work2".to_string(),
                state: "stopped".to_string(),
                uptime: 0,
            },
        ];

        let rows = fleet_rows(
            &index,
            &containers,
            &[],
            &Mutex::new(std::collections::HashMap::new()),
            &std::collections::HashMap::new(),
        );
        assert_eq!(rows.len(), 2);

        assert_eq!(rows[0].agent_id, "agent-1");
        assert_eq!(rows[0].model, "gpt-5.5");
        assert_eq!(rows[0].cpu_pct, 10.0);
        assert_eq!(rows[0].mem_used_kb, 2048);
        assert_eq!(rows[0].last_ts, 1005);

        assert_eq!(rows[1].agent_id, "agent-2");
        assert_eq!(rows[1].model, "");
        assert_eq!(rows[1].cpu_pct, 0.0);
        assert_eq!(rows[1].mem_used_kb, 0);
        assert_eq!(rows[1].last_ts, 0);
    }

    #[test]
    fn test_health() {
        let mut index = EventIndex::new(10);
        index.ingest_value(json!({
            "kind": "metric",
            "agent_id": "agent-1",
            "ts": 1000
        }));
        index.ingest_value(json!({
            "kind": "metric",
            "ts": 1005
        }));

        let h = health(&index, Path::new("/dummy/path"));
        assert_eq!(h.events_path, "/dummy/path");
        assert_eq!(h.indexed, 2);
        assert_eq!(h.newest_ts, 1005);
        assert_eq!(h.tagged_ratio, 0.5);
    }

    #[test]
    fn test_limit_bug_regression() {
        let mut index = EventIndex::new(600);
        for i in 0..501 {
            index.ingest_value(json!({
                "kind": "metric",
                "agent_id": "agent-1",
                "net_rx_bps": 10,
                "net_tx_bps": 10,
                "ts": 1000 + i
            }));
        }
        index.ingest_value(json!({
            "kind": "metric",
            "agent_id": "agent-2",
            "net_rx_bps": 20,
            "net_tx_bps": 20,
            "ts": 2000
        }));

        let stats = agent_net_stats(&index, 16);
        assert_eq!(stats.len(), 2);
        assert!(stats.iter().any(|s| s.agent_id == "agent-2"));
    }

    #[test]
    fn test_telemetry_state_poisoning() {
        let state = TelemetryState::new(10);
        let index_clone = state.index.clone();
        let _ = std::panic::catch_unwind(move || {
            let _guard = index_clone.lock().unwrap();
            panic!("poisoning");
        });

        // This call should not panic because it recovers the poisoned lock
        state.refresh();
    }

    #[test]
    fn glued_lines_split_into_each_object() {
        // A clean single line is one object.
        let one = parse_jsonl_fragment(r#"{"kind":"edit","ts":1}"#);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0]["ts"], 1);

        // Two objects glued with no separator (the cross-writer corruption we
        // now tolerate) yield BOTH, in order.
        let glued = parse_jsonl_fragment(r#"{"kind":"edit","ts":1}{"kind":"fs","ts":2}"#);
        assert_eq!(glued.len(), 2, "glued objects must both be recovered");
        assert_eq!(glued[0]["kind"], "edit");
        assert_eq!(glued[1]["kind"], "fs");

        // A separating space is fine too (the stream deserializer skips it).
        let spaced = parse_jsonl_fragment(r#"{"ts":1} {"ts":2}"#);
        assert_eq!(spaced.len(), 2);

        // A good object followed by unparseable bytes keeps the good one.
        let partial = parse_jsonl_fragment(r#"{"ts":1}{"ts":"#);
        assert_eq!(partial.len(), 1);
        assert_eq!(partial[0]["ts"], 1);

        // Blank / whitespace lines contribute nothing.
        assert!(parse_jsonl_fragment("   ").is_empty());
        assert!(parse_jsonl_fragment("").is_empty());
    }

    #[test]
    fn pushed_events_append_stamp_and_dedup() {
        let dir = std::env::temp_dir().join(format!(
            "n8-telemetry-ingest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = TelemetryState::new(100);
        state.monitor_dir = dir.clone();

        // First batch: two events, one WITH an id. agent_id is stamped onto the
        // event that omits it.
        let batch = vec![
            json!({"kind":"fs","ts":1,"path":"/w/a.rs","kind_detail":"modified","size_bytes":10,"delta_bytes":4,"id":"e1"}),
            json!({"kind":"edit","ts":2,"tool":"claude_code","path":"/w/b.rs","lines_added":3,"lines_removed":0,"substitutions":0,"regions":[],"bytes_before":0,"bytes_after":40}),
        ];
        let (accepted, deduped) = state
            .append_pushed_events("hy-pane-42", &batch)
            .unwrap();
        assert_eq!((accepted, deduped), (2, 0));

        // The resend of e1 is deduped; the new event e2 is accepted.
        let retry = vec![
            json!({"kind":"fs","ts":1,"path":"/w/a.rs","kind_detail":"modified","size_bytes":10,"delta_bytes":4,"id":"e1"}),
            json!({"kind":"fs","ts":3,"path":"/w/c.rs","kind_detail":"created","size_bytes":5,"delta_bytes":5,"id":"e2"}),
        ];
        let (accepted, deduped) = state
            .append_pushed_events("hy-pane-42", &retry)
            .unwrap();
        assert_eq!((accepted, deduped), (1, 1));

        // The file is the per-agent file the tail will pick up, and every line
        // carries agent_id (stamped where missing) + its kind.
        let path = dir.join("events.hy-pane-42.jsonl");
        let body = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 3, "2 from first batch + 1 new from retry");
        for line in &lines {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(v["agent_id"], "hy-pane-42", "every line stamped: {line}");
            assert!(v["kind"].is_string());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_pushed_events_failed_write_does_not_poison_retry() {
        let dir = std::env::temp_dir().join(format!(
            "n8-telemetry-retry-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = TelemetryState::new(100);
        state.monitor_dir = dir.clone();

        // Block the target JSONL path with a directory so OpenOptions::open fails.
        let target = dir.join("events.hy-pane-retry.jsonl");
        std::fs::create_dir_all(&target).unwrap();

        let batch = vec![
            json!({"kind":"fs","ts":1,"path":"/w/a.rs","id":"r1"}),
            json!({"kind":"fs","ts":1,"path":"/w/a.rs","id":"r1"}),
            json!({"kind":"fs","ts":2,"path":"/w/b.rs","id":"r2"}),
        ];
        assert!(
            state.append_pushed_events("hy-pane-retry", &batch).is_err(),
            "first attempt must fail while target path is a directory"
        );

        // Clear the fault and retry the exact same batch: r1 and r2 must NOT
        // be treated as already-seen duplicates from the failed write.
        std::fs::remove_dir(&target).unwrap();
        let (accepted, deduped) = state
            .append_pushed_events("hy-pane-retry", &batch)
            .unwrap();
        assert_eq!((accepted, deduped), (2, 1), "r1+r2 accepted, only intra-batch dup r1 deduped");

        let body = std::fs::read_to_string(&target).unwrap();
        assert_eq!(body.lines().count(), 2);

        // Subsequent retry after a successful write IS deduped.
        let (accepted2, deduped2) = state
            .append_pushed_events("hy-pane-retry", &batch)
            .unwrap();
        assert_eq!((accepted2, deduped2), (0, 3));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_finds_per_agent_files_and_keeps_legacy() {
        let dir = std::env::temp_dir().join(format!(
            "n8-telemetry-discover-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let main = dir.join("events.jsonl");
        let sibling = dir.join("events.jsonl.1");
        // A per-agent live file + rotation, and non-event files that must be
        // ignored. Note: `main` itself is NOT written to disk here — it must
        // still appear in the result (freshly-started gateway parity).
        std::fs::write(dir.join("events.n8-bold-finch.jsonl"), b"{}\n").unwrap();
        std::fs::write(dir.join("events.n8-bold-finch.jsonl.1"), b"{}\n").unwrap();
        std::fs::write(dir.join("events.n8-calm-otter.jsonl"), b"{}\n").unwrap();
        std::fs::write(dir.join("notes.md"), b"ignore me\n").unwrap();
        std::fs::write(dir.join("state.json"), b"{}\n").unwrap();

        let found = discover_event_files(&dir, &main, &sibling);

        assert!(found.contains(&main), "legacy main always present");
        assert!(found.contains(&sibling), "legacy sibling always present");
        assert!(found.contains(&dir.join("events.n8-bold-finch.jsonl")));
        assert!(found.contains(&dir.join("events.n8-bold-finch.jsonl.1")));
        assert!(found.contains(&dir.join("events.n8-calm-otter.jsonl")));
        assert!(!found.iter().any(|p| p.ends_with("notes.md")));
        assert!(!found.iter().any(|p| p.ends_with("state.json")));
        // No duplicates even though main/sibling are force-included.
        let mut dedup = found.clone();
        dedup.sort();
        dedup.dedup();
        assert_eq!(dedup.len(), found.len());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn isolated_telemetry_state(label: &str, cap: usize) -> (PathBuf, TelemetryState) {
        let dir = std::env::temp_dir().join(format!(
            "n8-telemetry-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = TelemetryState::new(cap);
        state.monitor_dir = dir.clone();
        state.events_path = dir.join("events.jsonl");
        state.sibling_path = dir.join("events.jsonl.1");
        (dir, state)
    }

    fn append_bytes(path: &Path, data: &[u8]) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        f.write_all(data).unwrap();
    }

    fn drain_broadcast_ts(rx: &mut tokio::sync::broadcast::Receiver<serde_json::Value>) -> Vec<u64> {
        let mut out = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(v) => out.push(v["ts"].as_u64().unwrap()),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(e) => panic!("unexpected broadcast recv error: {e:?}"),
            }
        }
        out
    }

    fn index_timestamps(state: &TelemetryState) -> Vec<u64> {
        let guard = state.index.lock().unwrap();
        guard
            .query(&crate::event_index::EventQuery::default())
            .into_iter()
            .map(|e| e.ts)
            .collect()
    }

    #[test]
    fn refresh_appends_incrementally_across_files_without_rebuilding_ring() {
        let (dir, state) = isolated_telemetry_state("inc", 100);
        let per_agent = dir.join("events.n8-alpha.jsonl");
        std::fs::write(
            &state.events_path,
            b"{\"kind\":\"fs\",\"ts\":1,\"path\":\"/init-main\"}\n",
        )
        .unwrap();
        std::fs::write(
            &per_agent,
            b"{\"kind\":\"fs\",\"ts\":2,\"agent_id\":\"n8-alpha\",\"path\":\"/init-alpha\"}\n",
        )
        .unwrap();

        state.refresh();
        assert_eq!(state.index.lock().unwrap().len(), 2);
        assert_eq!(state.event_store.lock().unwrap().len(), 2);

        state.ingest_synthetic(vec![json!({
            "kind": "tool_call",
            "ts": 3,
            "tool": "synthetic-tool"
        })]);
        // Only survives if refresh() does NOT rebuild *index_guard from disk.
        state.index.lock().unwrap().ingest_value(json!({
            "kind": "fs",
            "ts": 4,
            "path": "/in-memory-marker"
        }));

        let mut rx = state.broadcast_tx.subscribe();
        append_bytes(
            &state.events_path,
            b"{\"kind\":\"fs\",\"ts\":5,\"path\":\"/appended-main\"}\n",
        );
        append_bytes(
            &per_agent,
            b"{\"kind\":\"fs\",\"ts\":6,\"agent_id\":\"n8-alpha\",\"path\":\"/appended-alpha\"}\n",
        );

        state.refresh();

        let mut ts = index_timestamps(&state);
        ts.sort_unstable();
        assert_eq!(ts, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(state.event_store.lock().unwrap().len(), 5);

        let mut bcast = drain_broadcast_ts(&mut rx);
        bcast.sort_unstable();
        assert_eq!(bcast, vec![5, 6]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_holds_partial_trailing_line_until_completed() {
        let (dir, state) = isolated_telemetry_state("partial", 100);
        let line1 = "{\"kind\":\"fs\",\"ts\":10,\"path\":\"/first\"}\n";
        std::fs::write(&state.events_path, line1.as_bytes()).unwrap();

        state.refresh();
        assert_eq!(state.index.lock().unwrap().len(), 1);
        assert_eq!(state.event_store.lock().unwrap().len(), 1);

        let mut rx = state.broadcast_tx.subscribe();
        let complete2 = "{\"kind\":\"fs\",\"ts\":11,\"path\":\"/second\"}\n";
        let partial_head = "{\"kind\":\"fs\",\"ts\":12,";
        let expected_cursor = (line1.len() + complete2.len()) as u64;
        let expected_observed = expected_cursor + partial_head.len() as u64;
        append_bytes(
            &state.events_path,
            format!("{complete2}{partial_head}").as_bytes(),
        );

        state.refresh();
        assert_eq!(state.index.lock().unwrap().len(), 2);
        assert_eq!(state.event_store.lock().unwrap().len(), 2);
        assert_eq!(drain_broadcast_ts(&mut rx), vec![11]);
        let held = state
            .file_states
            .lock()
            .unwrap()
            .get(&state.events_path)
            .cloned();
        assert!(matches!(
            held,
            Some(FileCursor { mtime: Some(_), observed_len, consumed_len })
                if observed_len == expected_observed && consumed_len == expected_cursor
        ));

        // Repeating refresh while trailing line is still incomplete must not
        // duplicate ts=11 or advance the cursor past complete2.
        state.refresh();
        assert_eq!(state.index.lock().unwrap().len(), 2);
        assert_eq!(state.event_store.lock().unwrap().len(), 2);
        assert!(drain_broadcast_ts(&mut rx).is_empty());
        let held_repeat = state
            .file_states
            .lock()
            .unwrap()
            .get(&state.events_path)
            .cloned();
        assert_eq!(held_repeat, held);

        append_bytes(&state.events_path, b"\"path\":\"/third\"}\n");
        state.refresh();
        let mut ts = index_timestamps(&state);
        ts.sort_unstable();
        assert_eq!(ts, vec![10, 11, 12]);
        assert_eq!(state.event_store.lock().unwrap().len(), 3);
        assert_eq!(drain_broadcast_ts(&mut rx), vec![12]);

        let eof_len = std::fs::metadata(&state.events_path).unwrap().len();
        let final_state = state
            .file_states
            .lock()
            .unwrap()
            .get(&state.events_path)
            .cloned();
        assert!(matches!(
            final_state,
            Some(FileCursor { mtime: Some(_), observed_len, consumed_len })
                if observed_len == eof_len && consumed_len == eof_len
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_rebuilds_cleanly_after_truncation_or_rotation() {
        let (dir, state) = isolated_telemetry_state("truncate", 100);
        let initial = concat!(
            "{\"kind\":\"fs\",\"ts\":21,\"path\":\"/pre-truncation-padded-one-00001\"}\n",
            "{\"kind\":\"fs\",\"ts\":22,\"path\":\"/pre-truncation-padded-two-00002\"}\n",
            "{\"kind\":\"fs\",\"ts\":23,\"path\":\"/pre-truncation-padded-three-003\"}\n",
        );
        std::fs::write(&state.events_path, initial.as_bytes()).unwrap();
        state.ingest_synthetic(vec![json!({
            "kind": "tool_call",
            "ts": 99,
            "tool": "keep-me"
        })]);

        state.refresh();
        assert_eq!(state.index.lock().unwrap().len(), 4);

        let mut rx = state.broadcast_tx.subscribe();
        let smaller = "{\"kind\":\"fs\",\"ts\":30,\"path\":\"/post\"}\n";
        assert!(smaller.len() < initial.len());
        std::fs::write(&state.events_path, smaller.as_bytes()).unwrap();

        state.refresh();
        let mut ts = index_timestamps(&state);
        ts.sort_unstable();
        assert_eq!(ts, vec![30, 99]);
        assert_eq!(drain_broadcast_ts(&mut rx), vec![30]);

        // Truncating completely to 0 bytes must rebuild to synthetic-only cleanly.
        std::fs::write(&state.events_path, b"").unwrap();
        state.refresh();
        assert_eq!(index_timestamps(&state), vec![99]);
        assert!(drain_broadcast_ts(&mut rx).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_load_holds_partial_trailing_line_and_completes_on_next_refresh() {
        let (dir, state) = isolated_telemetry_state("first-partial", 100);
        let line1 = "{\"kind\":\"fs\",\"ts\":101,\"path\":\"/first-load-ok\"}\n";
        let partial_head = "{\"kind\":\"fs\",\"ts\":102,";
        std::fs::write(
            &state.events_path,
            format!("{line1}{partial_head}").as_bytes(),
        )
        .unwrap();

        let per_agent = dir.join("events.n8-partial-only.jsonl");
        let solo_head = "{\"kind\":\"fs\",\"ts\":103,";
        std::fs::write(&per_agent, solo_head.as_bytes()).unwrap();

        state.refresh();
        assert_eq!(index_timestamps(&state), vec![101]);
        assert_eq!(state.event_store.lock().unwrap().len(), 1);

        let states = state.file_states.lock().unwrap().clone();
        let main_cursor = states.get(&state.events_path).cloned().unwrap();
        assert!(main_cursor.mtime.is_some());
        assert_eq!(main_cursor.consumed_len, line1.len() as u64);
        assert_eq!(
            main_cursor.observed_len,
            (line1.len() + partial_head.len()) as u64
        );
        assert!(main_cursor.consumed_len < main_cursor.observed_len);

        let solo_cursor = states.get(&per_agent).cloned().unwrap();
        assert!(solo_cursor.mtime.is_some());
        assert_eq!(solo_cursor.consumed_len, 0);
        assert_eq!(solo_cursor.observed_len, solo_head.len() as u64);

        let mut rx = state.broadcast_tx.subscribe();
        append_bytes(&state.events_path, b"\"path\":\"/completed-after-first\"}\n");
        append_bytes(&per_agent, b"\"path\":\"/solo-completed\"}\n");

        state.refresh();
        let mut ts = index_timestamps(&state);
        ts.sort_unstable();
        assert_eq!(ts, vec![101, 102, 103]);

        let store = state.event_store.lock().unwrap();
        assert_eq!(store.len(), 3);
        assert_eq!(
            store
                .search("completed-after-first", &[], None, None, 10)
                .len(),
            1
        );
        assert_eq!(store.search("solo-completed", &[], None, None, 10).len(), 1);
        drop(store);

        let mut bcast = drain_broadcast_ts(&mut rx);
        bcast.sort_unstable();
        assert_eq!(bcast, vec![102, 103]);

        let main_eof = std::fs::metadata(&state.events_path).unwrap().len();
        let solo_eof = std::fs::metadata(&per_agent).unwrap().len();
        let final_states = state.file_states.lock().unwrap();
        assert_eq!(
            final_states.get(&state.events_path).map(|c| (c.observed_len, c.consumed_len)),
            Some((main_eof, main_eof))
        );
        assert_eq!(
            final_states.get(&per_agent).map(|c| (c.observed_len, c.consumed_len)),
            Some((solo_eof, solo_eof))
        );
        drop(final_states);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn equal_size_replacement_updates_index_event_store_and_broadcast() {
        let (dir, state) = isolated_telemetry_state("equal-replace", 100);
        let v1 = "{\"kind\":\"fs\",\"ts\":201,\"path\":\"/oldalpha\"}\n";
        let v2 = "{\"kind\":\"fs\",\"ts\":202,\"path\":\"/newbravo\"}\n";
        assert_eq!(v1.len(), v2.len());

        std::fs::write(&state.events_path, v1.as_bytes()).unwrap();
        state.refresh();
        assert_eq!(index_timestamps(&state), vec![201]);
        assert_eq!(state.event_store.lock().unwrap().len(), 1);
        let mt1 = state
            .file_states
            .lock()
            .unwrap()
            .get(&state.events_path)
            .and_then(|c| c.mtime)
            .unwrap();

        let mut rx = state.broadcast_tx.subscribe();
        std::fs::write(&state.events_path, v2.as_bytes()).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&state.events_path)
            .unwrap()
            .set_modified(mt1 + std::time::Duration::from_secs(5))
            .unwrap();

        state.refresh();
        assert_eq!(index_timestamps(&state), vec![202]);
        let store = state.event_store.lock().unwrap();
        assert_eq!(store.len(), 1);
        assert!(store.search("oldalpha", &[], None, None, 10).is_empty());
        assert_eq!(store.search("newbravo", &[], None, None, 10).len(), 1);
        drop(store);

        assert_eq!(drain_broadcast_ts(&mut rx), vec![202]);
        let cursor = state
            .file_states
            .lock()
            .unwrap()
            .get(&state.events_path)
            .cloned()
            .unwrap();
        assert_eq!(cursor.observed_len, v2.len() as u64);
        assert_eq!(cursor.consumed_len, v2.len() as u64);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_rewrite_between_consumed_and_observed_len_rebuilds_cleanly() {
        let (dir, state) = isolated_telemetry_state("trunc-between", 100);
        let pad_line = |ts: u64, tag: &str, total_len: usize, newline: bool| -> String {
            let suffix = if newline { "\"}\n" } else { "\"" };
            let head = format!("{{\"kind\":\"fs\",\"ts\":{ts},\"path\":\"/{tag}-");
            assert!(head.len() + suffix.len() <= total_len);
            let pad = "a".repeat(total_len - head.len() - suffix.len());
            format!("{head}{pad}{suffix}")
        };

        let prefix = pad_line(301, "old-800", 800, true);
        let partial_head = "{\"kind\":\"fs\",\"ts\":302,\"path\":\"/partial-";
        let partial = format!("{partial_head}{}", "b".repeat(200 - partial_head.len()));
        assert_eq!(prefix.len(), 800);
        assert_eq!(partial.len(), 200);

        std::fs::write(
            &state.events_path,
            format!("{prefix}{partial}").as_bytes(),
        )
        .unwrap();
        state.refresh();

        let init_cursor = state
            .file_states
            .lock()
            .unwrap()
            .get(&state.events_path)
            .cloned()
            .unwrap();
        assert_eq!(init_cursor.observed_len, 1000);
        assert_eq!(init_cursor.consumed_len, 800);
        assert_eq!(index_timestamps(&state), vec![301]);
        assert_eq!(state.event_store.lock().unwrap().len(), 1);

        // Non-synthetic in-memory marker disappears iff refresh() runs full rebuild.
        state.index.lock().unwrap().ingest_value(json!({
            "kind": "fs",
            "ts": 399,
            "path": "/in-memory-marker"
        }));

        let mut rx = state.broadcast_tx.subscribe();
        let rewritten = pad_line(303, "rewritten-900", 900, true);
        assert_eq!(rewritten.len(), 900);
        std::fs::write(&state.events_path, rewritten.as_bytes()).unwrap();

        state.refresh();
        assert_eq!(index_timestamps(&state), vec![303]);

        let store = state.event_store.lock().unwrap();
        assert_eq!(store.len(), 1);
        assert!(store.search("old-800", &[], None, None, 10).is_empty());
        assert_eq!(store.search("rewritten-900", &[], None, None, 10).len(), 1);
        drop(store);

        assert_eq!(drain_broadcast_ts(&mut rx), vec![303]);
        let cursor = state
            .file_states
            .lock()
            .unwrap()
            .get(&state.events_path)
            .cloned()
            .unwrap();
        assert_eq!(cursor.observed_len, 900);
        assert_eq!(cursor.consumed_len, 900);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn in_place_equal_size_partial_completion_appends_incrementally() {
        let (dir, state) = isolated_telemetry_state("equal-partial-complete", 100);
        let line1 = "{\"kind\":\"fs\",\"ts\":401,\"path\":\"/stable\"}\n";
        let partial = "{\"kind\":\"fs\",\"ts\":402,\"path\":\"/pad-aaaa\"";
        let complete = "{\"kind\":\"fs\",\"ts\":402,\"path\":\"/done\"}\n  ";
        assert_eq!(partial.len(), complete.len());

        std::fs::write(
            &state.events_path,
            format!("{line1}{partial}").as_bytes(),
        )
        .unwrap();
        state.refresh();
        let mt1 = state
            .file_states
            .lock()
            .unwrap()
            .get(&state.events_path)
            .and_then(|c| c.mtime)
            .unwrap();

        // Keep an in-memory-only entry to prove we take the incremental path.
        state.index.lock().unwrap().ingest_value(json!({
            "kind": "fs",
            "ts": 499,
            "path": "/in-memory-marker"
        }));

        let mut rx = state.broadcast_tx.subscribe();
        std::fs::write(
            &state.events_path,
            format!("{line1}{complete}").as_bytes(),
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&state.events_path)
            .unwrap()
            .set_modified(mt1 + std::time::Duration::from_secs(5))
            .unwrap();

        state.refresh();
        let mut ts = index_timestamps(&state);
        ts.sort_unstable();
        assert_eq!(ts, vec![401, 402, 499]);
        assert_eq!(state.event_store.lock().unwrap().len(), 2);
        assert_eq!(drain_broadcast_ts(&mut rx), vec![402]);

        let total = (line1.len() + complete.len()) as u64;
        let final_cursor = state
            .file_states
            .lock()
            .unwrap()
            .get(&state.events_path)
            .cloned()
            .unwrap();
        assert_eq!(final_cursor.observed_len, total);
        assert_eq!(final_cursor.consumed_len, total);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
