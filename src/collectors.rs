//! LOGPANE EPIC 1 — collectors. The observability data plane: turn the container
//! into a stream of structured events. Runs inside `nemesis8-monitor` alongside
//! the filesystem watcher and the pulse sampler. Two collectors live here:
//!
//!   • [`MetricsCollector`] — periodic host/container metrics (CPU / memory /
//!     load) read from `/proc`, emitted as `MonitorEvent::Metric`.
//!   • [`LogTailer`] — Splunk-style ingest: discover `*.log` files under the
//!     workspace and emit each newly-appended line as `MonitorEvent::LogLine`.
//!
//! Output flows through the monitor's existing sink fan-out (durable JSONL +
//! the Hyperia HTTP sink), so later epics (event index, search UI) consume one
//! unified stream. Everything here is pure `std` — no new dependencies — and the
//! parsers take `&str` so they're unit-testable off a real container.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// ── metrics ──────────────────────────────────────────────────────────────────

/// A point-in-time host/container metrics snapshot.
#[derive(Debug, Clone, Copy, Default)]
pub struct Metrics {
    /// Whole-container CPU busy % over the sample interval.
    pub cpu_pct: f64,
    pub mem_used_kb: u64,
    pub mem_total_kb: u64,
    /// 1-minute load average.
    pub load1: f64,
    /// Network throughput over the interval, bytes/sec, summed across all
    /// non-loopback interfaces.
    pub net_rx_bps: u64,
    pub net_tx_bps: u64,
}

/// Samples CPU / memory / load / network from `/proc`. Holds previous CPU jiffies
/// and network byte counters (plus the sample instant) so percentages and
/// throughput are deltas over the interval — construct once (reads the baseline),
/// then call [`sample`](Self::sample) on each tick.
pub struct MetricsCollector {
    prev_idle: u64,
    prev_total: u64,
    prev_rx: u64,
    prev_tx: u64,
    prev_usage_usec: u64,
    last: std::time::Instant,
}

impl Default for MetricsCollector {
    fn default() -> Self {
        let (idle, total) = read_cpu_jiffies().unwrap_or((0, 0));
        let (rx, tx) = read_net_bytes();
        let prev_usage_usec = read_cgroup_usage_usec().unwrap_or(0);
        Self {
            prev_idle: idle,
            prev_total: total,
            prev_rx: rx,
            prev_tx: tx,
            prev_usage_usec,
            last: std::time::Instant::now(),
        }
    }
}

impl MetricsCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sample(&mut self) -> Metrics {
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(self.last).as_secs_f64().max(0.001);
        let elapsed_usec = now.duration_since(self.last).as_micros() as f64;

        let cpu_pct = match read_cgroup_usage_usec() {
            Some(usage_usec) => {
                let d_usage = usage_usec.saturating_sub(self.prev_usage_usec);
                self.prev_usage_usec = usage_usec;
                if elapsed_usec > 0.0 {
                    (d_usage as f64 / elapsed_usec) * 100.0
                } else {
                    0.0
                }
            }
            None => match read_cpu_jiffies() {
                Some((idle, total)) => {
                    let d_total = total.saturating_sub(self.prev_total);
                    let d_idle = idle.saturating_sub(self.prev_idle);
                    self.prev_idle = idle;
                    self.prev_total = total;
                    if d_total > 0 {
                        (d_total.saturating_sub(d_idle) as f64 / d_total as f64) * 100.0
                    } else {
                        0.0
                    }
                }
                None => 0.0,
            },
        };

        // Network throughput = byte-counter delta / elapsed.
        let (rx, tx) = read_net_bytes();
        let net_rx_bps = (rx.saturating_sub(self.prev_rx) as f64 / elapsed) as u64;
        let net_tx_bps = (tx.saturating_sub(self.prev_tx) as f64 / elapsed) as u64;
        self.prev_rx = rx;
        self.prev_tx = tx;
        self.last = now;

        let (mem_total_kb, mem_used_kb) = if let Some((total, used)) = read_cgroup_memory() {
            (total, used)
        } else {
            read_meminfo().unwrap_or((0, 0))
        };
        let load1 = read_loadavg().unwrap_or(0.0);
        Metrics {
            cpu_pct,
            mem_used_kb,
            mem_total_kb,
            load1,
            net_rx_bps,
            net_tx_bps,
        }
    }
}

fn read_net_bytes() -> (u64, u64) {
    std::fs::read_to_string("/proc/net/dev")
        .map(|s| parse_net_dev_total(&s))
        .unwrap_or((0, 0))
}

/// Sum receive/transmit bytes across every interface except loopback.
/// `/proc/net/dev` rows: `iface: rx_bytes rx_pkts … (8 fields) tx_bytes …`.
fn parse_net_dev_total(net_dev: &str) -> (u64, u64) {
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in net_dev.lines() {
        let Some((iface, rest)) = line.trim_start().split_once(':') else {
            continue;
        };
        if iface.trim() == "lo" {
            continue;
        }
        let f: Vec<u64> = rest.split_whitespace().filter_map(|v| v.parse().ok()).collect();
        if f.len() >= 9 {
            rx = rx.saturating_add(f[0]);
            tx = tx.saturating_add(f[8]);
        }
    }
    (rx, tx)
}

fn read_cpu_jiffies() -> Option<(u64, u64)> {
    parse_cpu_jiffies(&fs::read_to_string("/proc/stat").ok()?)
}

fn read_cgroup_usage_usec() -> Option<u64> {
    parse_cgroup_cpu(&fs::read_to_string("/sys/fs/cgroup/cpu.stat").ok()?)
}

fn parse_cgroup_cpu(cpu_stat: &str) -> Option<u64> {
    for line in cpu_stat.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("usage_usec") {
            return parts.next().and_then(|v| v.parse().ok());
        }
    }
    None
}

fn read_cgroup_memory() -> Option<(u64, u64)> {
    let current_bytes = fs::read_to_string("/sys/fs/cgroup/memory.current")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())?;
    let used_kb = current_bytes / 1024;

    let total_kb = if let Ok(max_str) = fs::read_to_string("/sys/fs/cgroup/memory.max") {
        if let Some(limit_bytes) = parse_cgroup_memory_max(&max_str) {
            limit_bytes / 1024
        } else {
            read_meminfo().map(|(total, _)| total).unwrap_or(0)
        }
    } else {
        read_meminfo().map(|(total, _)| total).unwrap_or(0)
    };

    Some((total_kb, used_kb))
}

fn parse_cgroup_memory_max(memory_max: &str) -> Option<u64> {
    let trimmed = memory_max.trim();
    if trimmed == "max" {
        None
    } else {
        trimmed.parse().ok()
    }
}

/// First `cpu ` line of /proc/stat: `user nice system idle iowait irq softirq
/// steal …`. Returns `(idle_jiffies, total_jiffies)`; idle counts idle+iowait.
fn parse_cpu_jiffies(stat: &str) -> Option<(u64, u64)> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let vals: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3].saturating_add(vals.get(4).copied().unwrap_or(0));
    let total: u64 = vals.iter().sum();
    Some((idle, total))
}

fn read_meminfo() -> Option<(u64, u64)> {
    parse_meminfo(&fs::read_to_string("/proc/meminfo").ok()?)
}

/// Returns `(total_kb, used_kb)` where `used = MemTotal - MemAvailable`.
fn parse_meminfo(info: &str) -> Option<(u64, u64)> {
    let mut total = 0u64;
    let mut avail = 0u64;
    for line in info.lines() {
        if let Some(v) = line.strip_prefix("MemTotal:") {
            total = parse_first_u64(v);
        } else if let Some(v) = line.strip_prefix("MemAvailable:") {
            avail = parse_first_u64(v);
        }
    }
    if total == 0 {
        return None;
    }
    Some((total, total.saturating_sub(avail)))
}

fn read_loadavg() -> Option<f64> {
    parse_loadavg(&fs::read_to_string("/proc/loadavg").ok()?)
}

fn parse_loadavg(la: &str) -> Option<f64> {
    la.split_whitespace().next()?.parse().ok()
}

fn parse_first_u64(s: &str) -> u64 {
    s.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

// ── log tailer ───────────────────────────────────────────────────────────────

/// How often `LogTailer` re-walks the workspace to discover newly-created
/// `*.log` files. Walking `/workspace` over a WSL2 9P bind mount every 3 s
/// across many containers floods the Plan 9 bridge with `getdents`/`statx`
/// RPCs, so discovery runs on a slower cadence while already-known log files
/// are still tailed on every poll (and newly-created `.log` files can be
/// registered immediately via [`LogTailer::note_log_file`]).
const LOG_DISCOVERY_INTERVAL: Duration = Duration::from_secs(30);
/// Maximum directory depth descended by `discover_logs` below the root.
const MAX_WALK_DEPTH: usize = 6;
/// Hard cap on directories visited in a single discovery walk so a huge
/// unpruned tree cannot stall the 9P bridge.
const MAX_DIRS_PER_WALK: usize = 256;

/// Splunk-style log ingest: discovers `*.log` files under a root and emits each
/// newly-appended line. Tracks a byte offset per file; on truncation/rotation
/// (file smaller than the saved offset) it re-reads from the start.
pub struct LogTailer {
    root: PathBuf,
    offsets: HashMap<PathBuf, u64>,
    max_files: usize,
    max_line_bytes: usize,
    /// Files that turned out to be binary wearing a .log extension — tailed
    /// once, produced soup, never read again (one notice line is emitted).
    binary_blacklist: std::collections::HashSet<PathBuf>,
    /// Cached list of discovered `*.log` files, refreshed every
    /// `discovery_interval`.
    discovered: Vec<PathBuf>,
    last_discovery: Option<Instant>,
    discovery_interval: Duration,
}

impl LogTailer {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            offsets: HashMap::new(),
            max_files: 128,
            max_line_bytes: 16 * 1024,
            binary_blacklist: std::collections::HashSet::new(),
            discovered: Vec::new(),
            last_discovery: None,
            discovery_interval: LOG_DISCOVERY_INTERVAL,
        }
    }

    /// Register a newly-observed `*.log` file (e.g. from the fs watcher) so it
    /// is tailed on the very next poll without waiting for the periodic walk.
    pub fn note_log_file(&mut self, path: PathBuf) {
        if path.extension().is_some_and(|x| x == "log")
            && self.discovered.len() < self.max_files
            && !self.discovered.contains(&path)
        {
            self.discovered.push(path);
        }
    }

    /// Poll once: `(path, line)` for every line appended since the last poll,
    /// across all `*.log` files under the root.
    pub fn poll(&mut self) -> Vec<(String, String)> {
        let should_discover = self
            .last_discovery
            .map_or(true, |last| last.elapsed() >= self.discovery_interval);
        if should_discover {
            self.discovered = discover_logs(&self.root, self.max_files);
            self.last_discovery = Some(Instant::now());
        }

        let mut out = Vec::new();
        let files = self.discovered.clone();
        for f in files {
            if self.binary_blacklist.contains(&f) {
                continue;
            }
            let Ok(meta) = fs::metadata(&f) else { continue };
            let size = meta.len();
            let start = match self.offsets.get(&f).copied() {
                // Known file: continue where we left off.
                Some(prev) if prev <= size => prev,
                // Truncated / rotated: re-read from the start.
                Some(_) => 0,
                // First sight: start at EOF — only lines appended from now on.
                // Replaying a file's whole history on every container launch
                // pushed 26k lines of a database WAL (`cache/000003.log`) through
                // the gateway at 100+ POSTs/s and exhausted the host's ports.
                None => size,
            };
            if size <= start {
                self.offsets.insert(f.clone(), size);
                continue;
            }
            if let Ok(chunk) = read_range(&f, start, size) {
                let path = f.to_string_lossy().to_string();
                if crate::event_store::looks_binary(&chunk) {
                    self.binary_blacklist.insert(f.clone());
                    self.offsets.insert(f, size);
                    out.push((path, "[log tailer] binary-looking file skipped".to_string()));
                    continue;
                }
                for line in chunk.lines() {
                    let line = truncate_chars(line, self.max_line_bytes);
                    if !line.is_empty() {
                        out.push((path.clone(), line.to_string()));
                    }
                }
            }
            self.offsets.insert(f, size);
        }
        // Bound a burst: every line becomes one event (and one gateway POST).
        // A file that grows by thousands of lines between polls is a machine
        // log, not something a human reads line by line — keep the first N and
        // say how many were dropped.
        if out.len() > MAX_LINES_PER_POLL {
            let dropped = out.len() - MAX_LINES_PER_POLL;
            out.truncate(MAX_LINES_PER_POLL);
            out.push((
                self.root.to_string_lossy().to_string(),
                format!("[log tailer] {dropped} more line(s) this poll not emitted"),
            ));
        }
        out
    }
}

/// Cap on lines emitted per poll (every 3 s) across all tailed files.
const MAX_LINES_PER_POLL: usize = 500;

fn truncate_chars(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn discover_logs(root: &Path, max: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut dirs_visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if out.len() >= max || dirs_visited >= MAX_DIRS_PER_WALK {
            break;
        }
        dirs_visited += 1;
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name();
            let name_str = name.to_string_lossy();
            let is_log = Path::new(name.as_os_str())
                .extension()
                .is_some_and(|x| x == "log");
            // Check the directory name BEFORE calling `file_type()` / `stat`:
            // on a WSL2 9P mount every `stat` is a synchronous Plan 9 RPC.
            if !is_log && is_pruned_dir(&name_str) {
                continue;
            }
            // Use `file_type()` (d_type when available, never follows symlinks)
            // instead of `p.is_dir()` which always issues a `stat` RPC.
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if depth < MAX_WALK_DEPTH && !is_pruned_dir(&name_str) {
                    stack.push((e.path(), depth + 1));
                }
            } else if ft.is_file() && is_log {
                out.push(e.path());
                if out.len() >= max {
                    break;
                }
            }
        }
    }
    out
}

/// Directories the log walker and filesystem watcher never enter: hidden ones
/// (`.git`, `.cache`, `.venv`, `.hermes`, …), Cargo/build outputs including
/// suffixed target dirs (`target`, `target-linux`, `target-win`, …), and
/// high-cardinality index/cache/shard trees (`lume-ti`, `crawl_cache`, etc.).
pub fn is_pruned_dir(name: &str) -> bool {
    name.starts_with('.')
        || name.starts_with("target-")
        || matches!(
            name,
            "node_modules"
                | "target"
                | "cache"
                | "crawl_cache"
                | "dist"
                | "build"
                | "out"
                | "__pycache__"
                | "venv"
                | "virtualenv"
                | "vendor"
                | "tmp"
                | "temp"
                | "lume-ti"
                | "lume_index"
                | "shards"
                | "incremental"
                | "deps"
                | "coverage"
                | "DerivedData"
                | "Pods"
        )
}

fn read_range(path: &Path, start: u64, end: u64) -> std::io::Result<String> {
    let mut f = fs::File::open(path)?;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; (end - start) as usize];
    f.read_exact(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cpu_jiffies() {
        let stat = "cpu  100 0 50 800 40 0 10 0 0 0\ncpu0 1 2 3 4\n";
        let (idle, total) = parse_cpu_jiffies(stat).unwrap();
        assert_eq!(idle, 840); // idle 800 + iowait 40
        assert_eq!(total, 1000);
    }

    #[test]
    fn parses_meminfo() {
        let info = "MemTotal:       8000 kB\nMemFree:        1000 kB\nMemAvailable:   3000 kB\n";
        assert_eq!(parse_meminfo(info), Some((8000, 5000))); // used = total - available
    }

    #[test]
    fn parses_loadavg() {
        assert_eq!(parse_loadavg("0.42 0.30 0.25 1/200 1234"), Some(0.42));
    }

    #[test]
    fn sums_net_excluding_loopback() {
        let dev = "\
Inter-|   Receive                    |  Transmit
 face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed
    lo: 10 0 0 0 0 0 0 0 20 0 0 0 0 0 0 0
  eth0: 1000 2 0 0 0 0 0 0 2500 3 0 0 0 0 0 0
  eth1: 500 1 0 0 0 0 0 0 250 1 0 0 0 0 0 0
";
        // rx = 1000+500, tx = 2500+250 (lo excluded)
        assert_eq!(parse_net_dev_total(dev), (1500, 2750));
    }

    #[test]
    fn log_tailer_emits_only_new_lines() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("app.log");
        std::fs::write(&log, "line1\nline2\n").unwrap();

        let mut t = LogTailer::new(dir.path());
        // First sight of a file starts at EOF: its history is NOT replayed
        // (replaying a 26k-line WAL on every launch was the port-exhaustion bug).
        assert!(t.poll().is_empty(), "existing content must not be replayed");

        // No new content → nothing emitted.
        assert!(t.poll().is_empty());

        // Append one line → only that line is emitted.
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(f, "line3").unwrap();
        let next = t.poll();
        assert_eq!(next.len(), 1);
        assert!(next[0].1.contains("line3"));

        // Truncation / rotation: the smaller file is re-read from the start.
        std::fs::write(&log, "fresh\n").unwrap();
        let rotated = t.poll();
        assert_eq!(rotated.len(), 1);
        assert!(rotated[0].1.contains("fresh"));
    }

    #[test]
    fn log_tailer_skips_cache_build_and_hidden_dirs() {
        let dir = tempfile::tempdir().unwrap();
        for sub in [
            "cache",
            "crawl_cache",
            "node_modules",
            "target",
            "target-linux",
            "target-win",
            "lume-ti",
            "shards",
            ".git",
            "dist",
            "src",
        ] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
            std::fs::write(dir.path().join(sub).join("x.log"), "").unwrap();
        }
        let found = discover_logs(dir.path(), 128);
        let names: Vec<String> = found
            .iter()
            .map(|p| p.parent().unwrap().file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["src"], "only non-pruned dirs are walked: {names:?}");
        assert!(is_pruned_dir(".hermes"));
        assert!(is_pruned_dir("target-linux"));
        assert!(is_pruned_dir("lume-ti"));
        assert!(!is_pruned_dir("logs"));
    }

    #[test]
    fn log_tailer_note_log_file_picks_up_new_log_between_walks() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let mut t = LogTailer::new(dir.path());
        // Initial walk sees no files and arms the 30 s discovery cache.
        assert!(t.poll().is_empty());

        let new_log = dir.path().join("late.log");
        std::fs::write(&new_log, "").unwrap();
        t.note_log_file(new_log.clone());
        // First sight starts at EOF.
        assert!(t.poll().is_empty());

        let mut f = std::fs::OpenOptions::new().append(true).open(&new_log).unwrap();
        writeln!(f, "hello from late log").unwrap();
        let lines = t.poll();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].1.contains("hello from late log"));
    }

    #[test]
    fn discover_logs_respects_max_walk_depth() {
        let dir = tempfile::tempdir().unwrap();
        let mut cur = dir.path().to_path_buf();
        for i in 0..=(MAX_WALK_DEPTH + 2) {
            cur = cur.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&cur).unwrap();
        std::fs::write(cur.join("too_deep.log"), "").unwrap();
        let shallow = dir.path().join("d0").join("d1").join("ok.log");
        std::fs::write(&shallow, "").unwrap();

        let found = discover_logs(dir.path(), 128);
        assert_eq!(found, vec![shallow]);
    }

    #[test]
    fn log_tailer_caps_lines_per_poll() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("burst.log");
        std::fs::write(&log, "").unwrap();
        let mut t = LogTailer::new(dir.path());
        assert!(t.poll().is_empty());
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        for i in 0..(MAX_LINES_PER_POLL + 250) {
            writeln!(f, "line {i}").unwrap();
        }
        let out = t.poll();
        assert_eq!(out.len(), MAX_LINES_PER_POLL + 1, "N lines + one 'more not emitted' notice");
        assert!(out.last().unwrap().1.contains("250 more line(s)"), "{:?}", out.last());
    }

    #[test]
    fn parses_cgroup_cpu_valid() {
        let cpu_stat = "usage_usec 123456789\nuser_usec 100000000\nsystem_usec 23456789\n";
        assert_eq!(parse_cgroup_cpu(cpu_stat), Some(123456789));
    }

    #[test]
    fn parses_cgroup_cpu_tabs_and_spaces() {
        let cpu_stat = "usage_usec\t98765\nuser_usec 90000\n";
        assert_eq!(parse_cgroup_cpu(cpu_stat), Some(98765));
    }

    #[test]
    fn parses_cgroup_cpu_missing() {
        let cpu_stat = "user_usec 100000000\nsystem_usec 23456789\n";
        assert_eq!(parse_cgroup_cpu(cpu_stat), None);
    }

    #[test]
    fn parses_cgroup_memory_valid() {
        let memory_current = "14090240\n";
        assert_eq!(memory_current.trim().parse::<u64>().ok(), Some(14090240));
    }

    #[test]
    fn parses_cgroup_memory_max_value() {
        assert_eq!(parse_cgroup_memory_max("max\n"), None);
        assert_eq!(parse_cgroup_memory_max("104857600\n"), Some(104857600));
        assert_eq!(parse_cgroup_memory_max("invalid\n"), None);
    }

    #[test]
    fn test_cgroup_cpu_delta_math() {
        let prev_usage = 1000000;
        let curr_usage = 1500000;
        let elapsed_usec = 500000.0; // 0.5 seconds
        let d_usage = curr_usage - prev_usage;
        let cpu_pct = if elapsed_usec > 0.0 {
            (d_usage as f64 / elapsed_usec) * 100.0
        } else {
            0.0
        };
        assert_eq!(cpu_pct, 100.0);
    }
}
