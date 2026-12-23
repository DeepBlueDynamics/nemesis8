//! Automatic and on-demand cleanup of stale `nemesis8` containers and dangling
//! images when disk space is running low.
//!
//! Because `n8` persists every provider's session history and auth state in
//! `~/.nemesis8/home` (mounted at `/opt/nemesis8`) and tracks workspace paths
//! for `n8 resume`, removing old `n8-*` containers never loses session history:
//! any session can be resumed later via `n8 resume`.
//!
//! Leaving stale containers around causes two concrete failures:
//!   1. Old containers pin previous untagged `nemesis8` image layers so Docker
//!      cannot reclaim them (hundreds of GB of dangling layers over time).
//!   2. Idle containers keep live 9P bind mounts and monitor daemons running.
//!
//! Safety guarantees:
//!   - Only `nemesis8` agent containers (matched by `DockerOps::list_containers`)
//!     are ever considered; non-nemesis8 containers and managed services are
//!     untouched.
//!   - `~/.nemesis8/home` (sessions, transcripts, credentials) is NEVER touched.
//!   - Per-container wrapper dirs under `~/.nemesis8/workspaces/<name>` are only
//!     removed if empty (`fs::remove_dir`, never recursive delete).
//!   - Every Docker stop/remove/prune call is bounded by a timeout so a wedged
//!     container cannot hang `n8`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use futures_util::StreamExt;
use serde::Serialize;

use crate::config::CleanupConfig;
use crate::docker::{DockerOps, LABEL_SESSION_ID};

const GIB: u64 = 1024 * 1024 * 1024;
const DOCKER_OP_TIMEOUT: Duration = Duration::from_secs(15);
/// Options governing a cleanup pass (both explicit `n8 cleanup` and automatic
/// low-disk preflight).
#[derive(Debug, Clone)]
pub struct CleanupOptions {
    /// Report what would be removed without making any changes.
    pub dry_run: bool,
    /// Only run when the lowest free disk is below `min_free_gb`.
    pub if_low: bool,
    /// Low-disk threshold in GiB.
    pub min_free_gb: u64,
    /// Remove stopped/exited `nemesis8` containers older than this many hours.
    pub stopped_max_age_hours: u64,
    /// Also stop & remove running `nemesis8` containers whose start time AND
    /// last container log output are older than `idle_max_age_hours`.
    pub include_idle: bool,
    /// Idle threshold in hours for running containers.
    pub idle_max_age_hours: u64,
    /// Prune dangling images (untagged old layers) after removing containers.
    pub prune_images: bool,
    /// Also prune unused tagged images older than this many hours during
    /// low-space or `--include-idle` cleanup (`0` = dangling only).
    pub unused_image_max_age_hours: u64,
    /// Prune unused container build cache after removing containers.
    pub prune_build_cache: bool,
}

impl CleanupOptions {
    pub fn from_config(cfg: &CleanupConfig) -> Self {
        Self {
            dry_run: false,
            if_low: false,
            min_free_gb: cfg.min_free_gb,
            stopped_max_age_hours: cfg.stopped_max_age_hours,
            include_idle: false,
            idle_max_age_hours: cfg.idle_max_age_hours,
            prune_images: cfg.prune_images,
            unused_image_max_age_hours: cfg.unused_image_max_age_hours,
            prune_build_cache: cfg.prune_build_cache,
        }
    }
}

/// Free-space probe for a monitored filesystem path.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiskProbe {
    pub label: String,
    pub path: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

impl DiskProbe {
    pub fn free_gb(&self) -> f64 {
        self.free_bytes as f64 / GIB as f64
    }

    pub fn total_gb(&self) -> f64 {
        self.total_bytes as f64 / GIB as f64
    }

    pub fn used_pct(&self) -> u8 {
        if self.total_bytes == 0 {
            return 0;
        }
        let used = self.total_bytes.saturating_sub(self.free_bytes);
        ((used as f64 / self.total_bytes as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8
    }

    /// Short drive/mount token for compact TUI badges (e.g. `D:\` or `/var/lib/docker`).
    pub fn short_drive(&self) -> &str {
        self.label
            .split(" (")
            .next()
            .unwrap_or(&self.label)
            .trim()
    }
}

/// Alert level for free disk space relative to the user's configured
/// `min_free_gb` threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskSeverity {
    Ok,
    Warning,
    Critical,
}

/// Classify free space against `min_free_gb`:
/// - `Critical` when free space is below `min_free_gb`
/// - `Warning` when approaching `min_free_gb` (< max(1.5x, +15 GiB))
/// - `Ok` otherwise (or when `min_free_gb == 0`)
pub fn classify_disk_severity(free_bytes: u64, min_free_gb: u64) -> DiskSeverity {
    if min_free_gb == 0 {
        return DiskSeverity::Ok;
    }
    let crit_bytes = min_free_gb.saturating_mul(GIB);
    if free_bytes < crit_bytes {
        return DiskSeverity::Critical;
    }
    let warn_gb = (min_free_gb.saturating_mul(3) / 2).max(min_free_gb.saturating_add(15));
    let warn_bytes = warn_gb.saturating_mul(GIB);
    if free_bytes < warn_bytes {
        DiskSeverity::Warning
    } else {
        DiskSeverity::Ok
    }
}

/// Summarized container runtime `system df` usage & reclaimable bytes.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct RuntimeDiskUsage {
    pub images_count: usize,
    pub unused_images_count: usize,
    pub images_total_bytes: u64,
    pub images_reclaimable_bytes: u64,
    pub containers_total_bytes: u64,
    pub build_cache_total_bytes: u64,
    pub build_cache_reclaimable_bytes: u64,
    pub total_reclaimable_bytes: u64,
}

/// Live storage telemetry snapshot rendered by the Control Room TUI.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DiskTelemetry {
    pub runtime: String,
    pub backend_label: String,
    /// Monitored drives/storage roots sorted lowest free space first.
    pub probes: Vec<DiskProbe>,
    pub lowest: Option<DiskProbe>,
    pub runtime_df: Option<RuntimeDiskUsage>,
}

impl DiskTelemetry {
    pub fn severity(&self, min_free_gb: u64) -> DiskSeverity {
        self.lowest
            .as_ref()
            .map(|p| classify_disk_severity(p.free_bytes, min_free_gb))
            .unwrap_or(DiskSeverity::Ok)
    }
}
#[derive(Debug, Clone)]
pub struct ContainerCandidate {
    pub id: String,
    pub name: String,
    pub running: bool,
    pub created_ts: i64,
    pub started_ts: Option<i64>,
    pub finished_ts: Option<i64>,
    pub last_log_ts: Option<i64>,
    pub session_id: Option<String>,
    pub image: String,
}

/// Reason a container was selected for cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleReason {
    StoppedOlderThanThreshold,
    IdleRunningOlderThanThreshold,
}

/// One container acted on (or planned, in `--dry-run`) during cleanup.
#[derive(Debug, Clone, Serialize)]
pub struct CleanedContainer {
    pub name: String,
    pub id: String,
    pub was_running: bool,
    pub age_hours: u64,
    pub reason: StaleReason,
    pub session_id: Option<String>,
    pub removed: bool,
    pub error: Option<String>,
}

/// Summary returned by [`run_cleanup`].
#[derive(Debug, Clone, Serialize)]
pub struct CleanupReport {
    pub triggered: bool,
    pub dry_run: bool,
    pub min_free_gb: u64,
    pub disk: Option<DiskProbe>,
    pub disk_after: Option<DiskProbe>,
    pub containers: Vec<CleanedContainer>,
    pub images_deleted: usize,
    pub space_reclaimed_bytes: u64,
    pub build_cache_reclaimed_bytes: u64,
    pub skipped_recent: usize,
}

impl CleanupReport {
    pub fn removed_count(&self) -> usize {
        self.containers.iter().filter(|c| c.removed).count()
    }

    pub fn total_reclaimed_bytes(&self) -> u64 {
        self.space_reclaimed_bytes
            .saturating_add(self.build_cache_reclaimed_bytes)
    }
}
/// Pure decision function: partition `nemesis8` containers into stale
/// candidates (oldest first) and recently-active count.
pub fn select_stale_containers(
    candidates: &[ContainerCandidate],
    opts: &CleanupOptions,
    now_ts: i64,
) -> (Vec<(ContainerCandidate, u64, StaleReason)>, usize) {
    let stopped_cutoff = (opts.stopped_max_age_hours as i64).saturating_mul(3600);
    let idle_cutoff = (opts.idle_max_age_hours as i64).saturating_mul(3600);

    let mut selected: Vec<(i64, ContainerCandidate, u64, StaleReason)> = Vec::new();
    let mut skipped_recent = 0usize;

    for c in candidates {
        if !c.running {
            let last_ts = c
                .finished_ts
                .or(c.started_ts)
                .unwrap_or(c.created_ts);
            let age_secs = now_ts.saturating_sub(last_ts).max(0);
            if age_secs >= stopped_cutoff {
                selected.push((
                    last_ts,
                    c.clone(),
                    (age_secs / 3600) as u64,
                    StaleReason::StoppedOlderThanThreshold,
                ));
            } else {
                skipped_recent += 1;
            }
        } else if opts.include_idle {
            // A running container is only considered idle when BOTH its start
            // time and its most recent stdout/stderr log line are older than
            // `idle_max_age_hours`.
            let last_ts = [c.started_ts, c.last_log_ts]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or(c.created_ts);
            let age_secs = now_ts.saturating_sub(last_ts).max(0);
            if age_secs >= idle_cutoff {
                selected.push((
                    last_ts,
                    c.clone(),
                    (age_secs / 3600) as u64,
                    StaleReason::IdleRunningOlderThanThreshold,
                ));
            } else {
                skipped_recent += 1;
            }
        } else {
            skipped_recent += 1;
        }
    }

    // Oldest activity first.
    selected.sort_by_key(|(last_ts, _, _, _)| *last_ts);
    let out = selected
        .into_iter()
        .map(|(_, c, age_h, reason)| (c, age_h, reason))
        .collect();
    (out, skipped_recent)
}

/// Fast automatic preflight called before `n8 build` / agent launch.
/// Returns `Ok(None)` immediately (with zero Docker calls) when `auto` is off
/// or free disk space is comfortably above `min_free_gb`.
pub async fn maybe_auto_cleanup(
    docker: &DockerOps,
    cfg: &CleanupConfig,
) -> Result<Option<CleanupReport>> {
    if !cfg.auto {
        return Ok(None);
    }
    let Some(probe) = lowest_free_disk_for_runtime(&docker.runtime_binary, None) else {
        return Ok(None);
    };
    let threshold_bytes = cfg.min_free_gb.saturating_mul(GIB);
    if probe.free_bytes >= threshold_bytes {
        return Ok(None);
    }

    eprintln!(
        "[nemesis8] low disk space on {} ({:.1} GB free < {} GB threshold) — \
         cleaning stale nemesis8 containers{} (sessions stay resumable via `n8 resume`)...",
        probe.label,
        probe.free_gb(),
        cfg.min_free_gb,
        if cfg.prune_images {
            " & unused/dangling images"
        } else {
            ""
        },
    );

    let opts = CleanupOptions {
        dry_run: false,
        if_low: true,
        min_free_gb: cfg.min_free_gb,
        stopped_max_age_hours: cfg.stopped_max_age_hours,
        include_idle: true,
        idle_max_age_hours: cfg.idle_max_age_hours,
        prune_images: cfg.prune_images,
        unused_image_max_age_hours: cfg.unused_image_max_age_hours,
        prune_build_cache: cfg.prune_build_cache,
    };
    let report = run_cleanup(docker, &opts).await?;
    let removed = report.removed_count();
    let total_reclaimed = report.total_reclaimed_bytes();
    if removed > 0 || report.images_deleted > 0 || total_reclaimed > 0 {
        eprintln!(
            "[nemesis8] cleanup complete: removed {removed} container(s), {} image(s), reclaimed {}",
            report.images_deleted,
            format_bytes(total_reclaimed),
        );
    } else {
        eprintln!(
            "[nemesis8] cleanup found no stale nemesis8 containers (run `n8 cleanup --include-idle --idle-hours 24` to clean more aggressively)."
        );
    }
    Ok(Some(report))
}

/// Run a cleanup pass against the local Docker/Podman daemon.
pub async fn run_cleanup(docker: &DockerOps, opts: &CleanupOptions) -> Result<CleanupReport> {
    let runtime_root = probe_daemon_storage_root(docker).await;
    let disk = lowest_free_disk_for_runtime(&docker.runtime_binary, runtime_root.as_deref());
    if opts.if_low {
        if let Some(ref d) = disk {
            let threshold_bytes = opts.min_free_gb.saturating_mul(GIB);
            if d.free_bytes >= threshold_bytes {
                return Ok(CleanupReport {
                    triggered: false,
                    dry_run: opts.dry_run,
                    min_free_gb: opts.min_free_gb,
                    disk,
                    disk_after: None,
                    containers: Vec::new(),
                    images_deleted: 0,
                    space_reclaimed_bytes: 0,
                    build_cache_reclaimed_bytes: 0,
                    skipped_recent: 0,
                });
            }
        }
    }
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let summaries = docker.list_containers("").await?;
    let mut candidates = Vec::with_capacity(summaries.len());
    for s in summaries {
        let Some(id) = s.id.clone() else { continue };
        let name = s
            .names
            .as_ref()
            .and_then(|n| n.first())
            .map(|n| n.trim_start_matches('/').to_string())
            .unwrap_or_else(|| id.chars().take(12).collect());
        let running = s
            .state
            .as_deref()
            .map(|st| st.eq_ignore_ascii_case("running"))
            .unwrap_or(false);
        let session_id = s
            .labels
            .as_ref()
            .and_then(|l| l.get(LABEL_SESSION_ID))
            .cloned();
        let created_ts = s.created.unwrap_or(now_ts);
        let image = s.image.clone().unwrap_or_default();

        let (started_ts, finished_ts) = inspect_timestamps(docker, &id).await;
        let last_log_ts = if running && opts.include_idle {
            last_log_timestamp(docker, &id).await
        } else {
            None
        };

        candidates.push(ContainerCandidate {
            id,
            name,
            running,
            created_ts,
            started_ts,
            finished_ts,
            last_log_ts,
            session_id,
            image,
        });
    }

    let (stale, skipped_recent) = select_stale_containers(&candidates, opts, now_ts);
    let mut cleaned = Vec::with_capacity(stale.len());

    for (c, age_hours, reason) in stale {
        if opts.dry_run {
            cleaned.push(CleanedContainer {
                name: c.name,
                id: c.id,
                was_running: c.running,
                age_hours,
                reason,
                session_id: c.session_id,
                removed: false,
                error: None,
            });
            continue;
        }

        let err = remove_stale_container(docker, &c.id, &c.name, c.running).await.err();
        cleaned.push(CleanedContainer {
            name: c.name,
            id: c.id,
            was_running: c.running,
            age_hours,
            reason,
            session_id: c.session_id,
            removed: err.is_none(),
            error: err.map(|e| e.to_string()),
        });
    }

    let (images_deleted, space_reclaimed_bytes) = if opts.prune_images && !opts.dry_run {
        let include_unused = opts.unused_image_max_age_hours > 0 && (opts.include_idle || opts.if_low);
        prune_images(docker, opts.unused_image_max_age_hours, include_unused).await
    } else {
        (0, 0)
    };

    let build_cache_reclaimed_bytes = if opts.prune_build_cache && !opts.dry_run {
        prune_build_cache(&docker.runtime_binary, opts.unused_image_max_age_hours).await
    } else {
        0
    };

    let disk_after = if opts.dry_run {
        None
    } else {
        lowest_free_disk_for_runtime(&docker.runtime_binary, runtime_root.as_deref())
    };

    Ok(CleanupReport {
        triggered: true,
        dry_run: opts.dry_run,
        min_free_gb: opts.min_free_gb,
        disk,
        disk_after,
        containers: cleaned,
        images_deleted,
        space_reclaimed_bytes,
        build_cache_reclaimed_bytes,
        skipped_recent,
    })
}

async fn inspect_timestamps(docker: &DockerOps, id: &str) -> (Option<i64>, Option<i64>) {
    let Ok(Ok(info)) = tokio::time::timeout(
        Duration::from_secs(5),
        docker.docker().inspect_container(id, None),
    )
    .await
    else {
        return (None, None);
    };
    let Some(state) = info.state else {
        return (None, None);
    };
    let started = state.started_at.as_deref().and_then(parse_docker_timestamp);
    let finished = state.finished_at.as_deref().and_then(parse_docker_timestamp);
    (started, finished)
}

async fn last_log_timestamp(docker: &DockerOps, id: &str) -> Option<i64> {
    use bollard::container::LogsOptions;

    let opts = LogsOptions::<String> {
        stdout: true,
        stderr: true,
        timestamps: true,
        tail: "1".to_string(),
        ..Default::default()
    };
    let fut = async {
        let mut stream = docker.docker().logs(id, Some(opts));
        let mut ts = None;
        while let Some(Ok(out)) = stream.next().await {
            let text = out.to_string();
            for line in text.lines() {
                if let Some(tok) = line.split_whitespace().next() {
                    if let Some(parsed) = parse_docker_timestamp(tok) {
                        ts = Some(parsed);
                    }
                }
            }
        }
        ts
    };
    tokio::time::timeout(Duration::from_secs(3), fut)
        .await
        .ok()
        .flatten()
}

/// Parse Docker RFC3339 timestamps, ignoring the Go zero timestamp
/// (`0001-01-01T00:00:00Z`) that Docker writes for `FinishedAt` on running
/// containers.
pub fn parse_docker_timestamp(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("0001-01-01") {
        return None;
    }
    let dt = chrono::DateTime::parse_from_rfc3339(trimmed).ok()?;
    let ts = dt.timestamp();
    (ts > 0).then_some(ts)
}

async fn remove_stale_container(
    docker: &DockerOps,
    id: &str,
    name: &str,
    running: bool,
) -> Result<()> {
    use bollard::container::{RemoveContainerOptions, StopContainerOptions};

    if running {
        let _ = tokio::time::timeout(
            DOCKER_OP_TIMEOUT,
            docker
                .docker()
                .stop_container(id, Some(StopContainerOptions { t: 5 })),
        )
        .await;
    }

    let rm_res = tokio::time::timeout(
        DOCKER_OP_TIMEOUT,
        docker.docker().remove_container(
            id,
            Some(RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        ),
    )
    .await;

    match rm_res {
        Ok(Ok(())) => {
            remove_empty_workspace_stub(name);
            Ok(())
        }
        Ok(Err(e)) => anyhow::bail!("{e}"),
        Err(_) => anyhow::bail!("timed out removing container {name} after {}s", DOCKER_OP_TIMEOUT.as_secs()),
    }
}

/// Remove the empty per-container mount-wrapper dir `~/.nemesis8/workspaces/<name>`
/// left behind after container removal. Uses `fs::remove_dir` (never recursive)
/// so real files or active mounts can never be deleted.
fn remove_empty_workspace_stub(name: &str) {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return;
    }
    let stub = crate::paths::nemesis_root().join("workspaces").join(name);
    if stub.is_dir() {
        let _ = std::fs::remove_dir(&stub);
    }
}

async fn prune_images(
    docker: &DockerOps,
    unused_max_age_hours: u64,
    include_unused: bool,
) -> (usize, u64) {
    use bollard::image::PruneImagesOptions;

    let mut total_deleted = 0usize;
    let mut total_reclaimed = 0u64;

    // 1. Always prune dangling (untagged) layers first.
    let mut dangling_filters = HashMap::new();
    dangling_filters.insert("dangling".to_string(), vec!["true".to_string()]);
    if let Ok(Ok(res)) = tokio::time::timeout(
        Duration::from_secs(60),
        docker
            .docker()
            .prune_images(Some(PruneImagesOptions { filters: dangling_filters })),
    )
    .await
    {
        total_deleted += res
            .images_deleted
            .as_ref()
            .map(|items| items.iter().filter(|i| i.deleted.is_some()).count())
            .unwrap_or(0);
        total_reclaimed = total_reclaimed.saturating_add(res.space_reclaimed.unwrap_or(0).max(0) as u64);
    }

    // 2. Under low-space / aggressive cleanup, also prune unused tagged images
    // older than `unused_max_age_hours` (e.g. >72h stale images).
    if include_unused && unused_max_age_hours > 0 {
        let mut unused_filters = HashMap::new();
        unused_filters.insert("dangling".to_string(), vec!["false".to_string()]);
        unused_filters.insert(
            "until".to_string(),
            vec![format!("{unused_max_age_hours}h")],
        );
        if let Ok(Ok(res)) = tokio::time::timeout(
            Duration::from_secs(60),
            docker
                .docker()
                .prune_images(Some(PruneImagesOptions { filters: unused_filters })),
        )
        .await
        {
            total_deleted += res
                .images_deleted
                .as_ref()
                .map(|items| items.iter().filter(|i| i.deleted.is_some()).count())
                .unwrap_or(0);
            total_reclaimed =
                total_reclaimed.saturating_add(res.space_reclaimed.unwrap_or(0).max(0) as u64);
        }
    }

    (total_deleted, total_reclaimed)
}

/// Prune unused container build cache via `<runtime> builder prune -f` (bounded
/// by a 60s timeout). Returns reclaimed bytes when reported by the CLI, or `0`
/// if unsupported/timed out.
async fn prune_build_cache(runtime_binary: &str, max_age_hours: u64) -> u64 {
    let mut cmd = tokio::process::Command::new(runtime_binary);
    cmd.args(["builder", "prune", "-f"]);
    if max_age_hours > 0 {
        cmd.args(["--filter", &format!("until={max_age_hours}h")]);
    }
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(60), cmd.output()).await else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_reclaimed_bytes_from_prune_output(&stdout).unwrap_or(0)
}

/// Parse `Total reclaimed space: 12.34GB` (Docker / Buildx `builder prune`
/// output) into bytes.
pub fn parse_reclaimed_bytes_from_prune_output(text: &str) -> Option<u64> {
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(idx) = lower.find("reclaimed space:") {
            let rest = line[idx + "reclaimed space:".len()..].trim();
            if let Some(bytes) = parse_human_size_bytes(rest) {
                return Some(bytes);
            }
        }
    }
    None
}

/// Parse human-readable sizes like `0B`, `512kB`, `12.5MB`, `3.42GB`, `1.2 GiB`.
pub fn parse_human_size_bytes(raw: &str) -> Option<u64> {
    let tok = raw.split_whitespace().next()?.trim();
    if tok.is_empty() {
        return None;
    }
    let split = tok
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(tok.len());
    let num: f64 = tok[..split].parse().ok()?;
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    let unit = tok[split..]
        .trim()
        .to_ascii_lowercase();
    let mult: f64 = match unit.as_str() {
        "" | "b" => 1.0,
        "kb" | "kib" | "k" => 1024.0,
        "mb" | "mib" | "m" => 1024.0 * 1024.0,
        "gb" | "gib" | "g" => 1024.0 * 1024.0 * 1024.0,
        "tb" | "tib" | "t" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((num * mult).round() as u64)
}

/// Summarize a Docker/Podman `/system/df` response into total + reclaimable bytes.
pub fn summarize_system_df(df: &bollard::models::SystemDataUsageResponse) -> RuntimeDiskUsage {
    let mut usage = RuntimeDiskUsage::default();
    if let Some(ref imgs) = df.images {
        usage.images_count = imgs.len();
        for img in imgs {
            let sz = img.size.max(0) as u64;
            let shared = img.shared_size.max(0) as u64;
            let unique = sz.saturating_sub(shared).max(if shared == 0 { sz } else { 0 });
            usage.images_total_bytes = usage.images_total_bytes.saturating_add(unique);
            if img.containers <= 0 {
                usage.unused_images_count += 1;
                usage.images_reclaimable_bytes =
                    usage.images_reclaimable_bytes.saturating_add(unique);
            }
        }
        if let Some(layers) = df.layers_size.filter(|&v| v > 0) {
            usage.images_total_bytes = layers as u64;
            usage.images_reclaimable_bytes = usage.images_reclaimable_bytes.min(layers as u64);
        }
    }
    if let Some(ref ctrs) = df.containers {
        for c in ctrs {
            let rw = c.size_rw.unwrap_or(0).max(0) as u64;
            usage.containers_total_bytes = usage.containers_total_bytes.saturating_add(rw);
        }
    }
    if let Some(ref cache) = df.build_cache {
        for entry in cache {
            let sz = entry.size.unwrap_or(0).max(0) as u64;
            usage.build_cache_total_bytes = usage.build_cache_total_bytes.saturating_add(sz);
            if !entry.in_use.unwrap_or(false) {
                usage.build_cache_reclaimable_bytes =
                    usage.build_cache_reclaimable_bytes.saturating_add(sz);
            }
        }
    }
    usage.total_reclaimable_bytes = usage
        .images_reclaimable_bytes
        .saturating_add(usage.build_cache_reclaimable_bytes);
    usage
}

/// Query `/system/df` on the active container daemon (bounded to 5s).
pub async fn probe_runtime_disk_usage(docker: &DockerOps) -> Option<RuntimeDiskUsage> {
    let res = tokio::time::timeout(Duration::from_secs(5), docker.docker().df())
        .await
        .ok()?
        .ok()?;
    Some(summarize_system_df(&res))
}

/// Ask the active daemon for its storage root (`DockerRootDir` on native Linux
/// Docker, or Podman `graphRoot` / `machine` disk image path on Windows/macOS).
async fn probe_daemon_storage_root(docker: &DockerOps) -> Option<PathBuf> {
    if docker.runtime_binary == "podman" {
        return probe_podman_storage_root().await;
    }
    #[cfg(not(windows))]
    {
        if let Ok(Ok(info)) =
            tokio::time::timeout(Duration::from_secs(3), docker.docker().info()).await
        {
            if let Some(dir) = info.docker_root_dir.filter(|s| !s.trim().is_empty()) {
                let p = PathBuf::from(dir.trim());
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }
    None
}

async fn probe_podman_storage_root() -> Option<PathBuf> {
    // On Windows/macOS, Podman runs inside a VM (`podman machine`) whose disk
    // image lives on a host drive — inspect the machine first so we monitor
    // the actual host drive holding the VM disk.
    #[cfg(any(windows, target_os = "macos"))]
    {
        if let Ok(Ok(out)) = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::process::Command::new("podman")
                .args(["machine", "inspect"])
                .output(),
        )
        .await
        {
            if out.status.success() {
                let raw = String::from_utf8_lossy(&out.stdout);
                if let Some(img_path) = parse_podman_machine_image_path(&raw) {
                    let probe_dir = img_path
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or(img_path);
                    if probe_dir.exists() {
                        return Some(probe_dir);
                    }
                }
            }
        }
    }

    if let Ok(Ok(out)) = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::process::Command::new("podman")
            .args(["info", "--format", "{{.Store.GraphRoot}}"])
            .output(),
    )
    .await
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                let p = PathBuf::from(s);
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Probe live host-drive free space and runtime `df` reclaimable space for the
/// Control Room TUI.
pub async fn probe_disk_telemetry(docker: &DockerOps) -> DiskTelemetry {
    let runtime_root = probe_daemon_storage_root(docker).await;
    let probes = probe_all_monitored_disks(&docker.runtime_binary, runtime_root.as_deref());
    let lowest = probes.first().cloned();
    let runtime_df = probe_runtime_disk_usage(docker).await;
    let backend_label = if docker.runtime_binary == "podman" {
        if cfg!(windows) || cfg!(target_os = "macos") {
            "Podman machine".to_string()
        } else {
            "Podman".to_string()
        }
    } else if cfg!(windows) {
        "Docker WSL2".to_string()
    } else {
        "Docker".to_string()
    };
    DiskTelemetry {
        runtime: docker.runtime_binary.clone(),
        backend_label,
        probes,
        lowest,
        runtime_df,
    }
}

/// Parse Docker Desktop's `settings-store.json` / `settings.json` to find the
/// custom WSL distro / disk data directory (so we probe `D:\` when Docker's
/// VHDX lives on `D:\Docker\...` rather than only probing `C:\`).
pub fn parse_docker_data_dir_from_settings(json: &str) -> Option<PathBuf> {
    let val: serde_json::Value = serde_json::from_str(json).ok()?;
    for key in ["CustomWslDistroDir", "dataFolder", "DataFolder"] {
        if let Some(s) = val.get(key).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    None
}

/// Parse Podman's `storage.conf` (`[storage] graphroot = "..."`) to locate a
/// custom Podman storage directory.
pub fn parse_podman_graphroot_from_storage_conf(toml_text: &str) -> Option<PathBuf> {
    let val: toml::Value = toml::from_str(toml_text).ok()?;
    let root = val
        .get("storage")
        .and_then(|s| s.get("graphroot"))
        .and_then(|v| v.as_str())?;
    let trimmed = root.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// Parse `podman machine inspect` JSON output for the machine VM disk image
/// (`ImagePath.Path` or string `ImagePath`).
pub fn parse_podman_machine_image_path(json: &str) -> Option<PathBuf> {
    let val: serde_json::Value = serde_json::from_str(json).ok()?;
    let first = val.as_array().and_then(|arr| arr.first()).unwrap_or(&val);
    let ip = first.get("ImagePath")?;
    if let Some(s) = ip.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(s));
    }
    if let Some(s) = ip
        .get("Path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(PathBuf::from(s));
    }
    None
}

/// Candidate paths whose underlying filesystems hold container runtime data
/// (Docker WSL2 VHDX, Podman machine/graphRoot, native Linux Docker) or
/// `nemesis8` state.
fn monitored_disk_paths_for_runtime(
    runtime_binary: &str,
    runtime_root_override: Option<&Path>,
) -> Vec<(String, PathBuf)> {
    let mut paths = Vec::new();
    let is_podman = runtime_binary == "podman";

    if let Some(root) = runtime_root_override {
        if root.exists() {
            let kind = if is_podman { "Podman storage" } else { "Docker data" };
            paths.push((kind.to_string(), root.to_path_buf()));
        }
    }

    if is_podman {
        // Check user & system storage.conf for custom graphroot.
        let mut conf_candidates = Vec::new();
        if let Some(home) = dirs::home_dir() {
            conf_candidates.push(home.join(".config").join("containers").join("storage.conf"));
        }
        #[cfg(not(windows))]
        conf_candidates.push(PathBuf::from("/etc/containers/storage.conf"));

        for conf in conf_candidates {
            if let Ok(raw) = std::fs::read_to_string(&conf) {
                if let Some(dir) = parse_podman_graphroot_from_storage_conf(&raw) {
                    if dir.exists() {
                        paths.push(("Podman storage".to_string(), dir));
                        break;
                    }
                }
            }
        }

        #[cfg(windows)]
        {
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                let p = PathBuf::from(local)
                    .join("containers")
                    .join("podman")
                    .join("machine");
                if p.exists() {
                    paths.push(("Podman machine".to_string(), p));
                }
            }
        }

        #[cfg(not(windows))]
        {
            if let Ok(xdg_data) = std::env::var("XDG_DATA_HOME") {
                let p = PathBuf::from(xdg_data).join("containers").join("storage");
                if p.exists() {
                    paths.push(("Podman storage".to_string(), p));
                }
            } else if let Some(home) = dirs::home_dir() {
                let p = home
                    .join(".local")
                    .join("share")
                    .join("containers")
                    .join("storage");
                if p.exists() {
                    paths.push(("Podman storage".to_string(), p));
                }
            }
            let sys_podman = PathBuf::from("/var/lib/containers/storage");
            if sys_podman.exists() {
                paths.push(("Podman storage".to_string(), sys_podman));
            }
        }
    } else {
        #[cfg(windows)]
        {
            if let Ok(appdata) = std::env::var("APPDATA") {
                for fname in ["settings-store.json", "settings.json"] {
                    let p = PathBuf::from(&appdata).join("Docker").join(fname);
                    if let Ok(raw) = std::fs::read_to_string(&p) {
                        if let Some(dir) = parse_docker_data_dir_from_settings(&raw) {
                            if dir.exists() {
                                paths.push(("Docker data".to_string(), dir));
                                break;
                            }
                        }
                    }
                }
            }
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                let p = PathBuf::from(local).join("Docker");
                if p.exists() {
                    paths.push(("Docker local".to_string(), p));
                }
            }
        }

        #[cfg(not(windows))]
        {
            let docker_var = PathBuf::from("/var/lib/docker");
            if docker_var.exists() {
                paths.push(("Docker data".to_string(), docker_var));
            }
        }
    }

    let n8_root = crate::paths::nemesis_root();
    if n8_root.exists() {
        paths.push(("nemesis8 home".to_string(), n8_root));
    } else if let Some(home) = dirs::home_dir() {
        paths.push(("home".to_string(), home));
    }

    paths
}

/// Probe all distinct monitored drives/storage roots for `runtime_binary`,
/// deduplicated by volume/total-size + drive key and sorted lowest free space
/// first.
pub fn probe_all_monitored_disks(
    runtime_binary: &str,
    runtime_root_override: Option<&Path>,
) -> Vec<DiskProbe> {
    let mut probes: Vec<DiskProbe> = Vec::new();
    let mut seen_keys: Vec<(String, u64)> = Vec::new();

    for (kind, path) in monitored_disk_paths_for_runtime(runtime_binary, runtime_root_override) {
        let Some((free, total)) = disk_free_and_total(&path) else {
            continue;
        };
        let drive = disk_label(&path);
        // Deduplicate entries on the same underlying filesystem (keep the
        // first/most specific runtime label, e.g. `D:\ (Docker data)` before
        // generic labels).
        let dedup_key = if cfg!(windows) {
            (drive.to_ascii_uppercase(), total)
        } else {
            // On Linux/macOS, two paths on the same mount share exact `total`
            // and nearly identical `free`; dedup by `(total, free / 64MiB)`.
            (format!("fs:{total}:{}", free / (64 * 1024 * 1024)), total)
        };
        if seen_keys.iter().any(|k| k == &dedup_key) {
            continue;
        }
        seen_keys.push(dedup_key);
        probes.push(DiskProbe {
            label: format!("{drive} ({kind})"),
            path: path.to_string_lossy().to_string(),
            free_bytes: free,
            total_bytes: total,
        });
    }

    probes.sort_by_key(|p| p.free_bytes);
    probes
}

/// Probe monitored drives for `runtime_binary` and return the one with the
/// lowest free space.
pub fn lowest_free_disk_for_runtime(
    runtime_binary: &str,
    runtime_root_override: Option<&Path>,
) -> Option<DiskProbe> {
    probe_all_monitored_disks(runtime_binary, runtime_root_override)
        .into_iter()
        .next()
}

/// Probe monitored drives (defaulting to the detected container runtime) and
/// return the one with the lowest free space.
pub fn lowest_free_disk() -> Option<DiskProbe> {
    lowest_free_disk_for_runtime(crate::docker::detect_runtime_binary(), None)
}

fn disk_label(path: &Path) -> String {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if s.len() >= 2 && s.as_bytes()[1] == b':' {
            return format!("{}\\", &s[..2]);
        }
        s.into_owned()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}

/// Query `(free_bytes_available_to_caller, total_bytes)` for the filesystem
/// containing `path`.
#[cfg(windows)]
pub fn disk_free_and_total(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_avail: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_avail,
            &mut total,
            &mut total_free,
        )
    };
    (ok != 0 && total > 0).then_some((free_avail, total))
}

#[cfg(not(windows))]
pub fn disk_free_and_total(path: &Path) -> Option<(u64, u64)> {
    let out = std::process::Command::new("df")
        .args(["-Pk", &path.to_string_lossy()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_df_pk_output(&text)
}

#[cfg(any(not(windows), test))]
fn parse_df_pk_output(text: &str) -> Option<(u64, u64)> {
    // POSIX `df -Pk`: Filesystem 1024-blocks Used Available Capacity Mounted on
    let line = text.lines().nth(1)?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 4 {
        return None;
    }
    let total_kb: u64 = cols[1].parse().ok()?;
    let avail_kb: u64 = cols[3].parse().ok()?;
    Some((avail_kb.saturating_mul(1024), total_kb.saturating_mul(1024)))
}

/// Human-readable byte size (e.g. `1.42 GB`, `312.5 MB`, `0 B`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_candidate(
        name: &str,
        running: bool,
        created_ts: i64,
        started_ts: Option<i64>,
        finished_ts: Option<i64>,
        last_log_ts: Option<i64>,
    ) -> ContainerCandidate {
        ContainerCandidate {
            id: format!("id-{name}"),
            name: name.to_string(),
            running,
            created_ts,
            started_ts,
            finished_ts,
            last_log_ts,
            session_id: Some(format!("sess-{name}")),
            image: "nemesis8:latest".to_string(),
        }
    }

    #[test]
    fn selects_only_stale_stopped_when_include_idle_is_false() {
        let now = 1_800_000_000;
        let hour = 3600;
        let opts = CleanupOptions {
            dry_run: true,
            if_low: false,
            min_free_gb: 50,
            stopped_max_age_hours: 24,
            include_idle: false,
            idle_max_age_hours: 72,
            prune_images: true,
            unused_image_max_age_hours: 72,
            prune_build_cache: true,
        };
        let list = vec![
            mk_candidate("old-stopped", false, now - 60 * hour, Some(now - 50 * hour), Some(now - 30 * hour), None),
            mk_candidate("fresh-stopped", false, now - 40 * hour, Some(now - 10 * hour), Some(now - 2 * hour), None),
            mk_candidate("old-running", true, now - 120 * hour, Some(now - 120 * hour), None, Some(now - 100 * hour)),
        ];

        let (selected, skipped) = select_stale_containers(&list, &opts, now);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].0.name, "old-stopped");
        assert_eq!(selected[0].1, 30);
        assert_eq!(selected[0].2, StaleReason::StoppedOlderThanThreshold);
        assert_eq!(skipped, 2);
    }

    #[test]
    fn include_idle_protects_running_containers_with_recent_output() {
        let now = 1_800_000_000;
        let hour = 3600;
        let opts = CleanupOptions {
            dry_run: true,
            if_low: false,
            min_free_gb: 50,
            stopped_max_age_hours: 24,
            include_idle: true,
            idle_max_age_hours: 72,
            prune_images: true,
            unused_image_max_age_hours: 72,
            prune_build_cache: true,
        };
        let list = vec![
            // Started 5 days ago, STILL active 1 hour ago -> MUST NOT be killed!
            mk_candidate("active-long-runner", true, now - 120 * hour, Some(now - 120 * hour), None, Some(now - hour)),
            // Started 4 days ago, no output for 80 hours -> stale!
            mk_candidate("idle-abandoned", true, now - 96 * hour, Some(now - 96 * hour), None, Some(now - 80 * hour)),
            // Stopped 2 days ago -> stale
            mk_candidate("old-stopped", false, now - 50 * hour, Some(now - 50 * hour), Some(now - 48 * hour), None),
        ];

        let (selected, skipped) = select_stale_containers(&list, &opts, now);
        assert_eq!(skipped, 1, "active-long-runner must be protected");
        let names: Vec<&str> = selected.iter().map(|(c, _, _)| c.name.as_str()).collect();
        assert_eq!(names, vec!["idle-abandoned", "old-stopped"]);
        assert_eq!(selected[0].2, StaleReason::IdleRunningOlderThanThreshold);
        assert_eq!(selected[1].2, StaleReason::StoppedOlderThanThreshold);
    }

    #[test]
    fn parses_docker_timestamps_and_ignores_zero_value() {
        assert_eq!(parse_docker_timestamp("0001-01-01T00:00:00Z"), None);
        assert_eq!(parse_docker_timestamp(""), None);
        assert!(parse_docker_timestamp("2026-12-23T14:00:22.123456Z").is_some());
    }

    #[test]
    fn parses_docker_desktop_custom_wsl_dir() {
        let raw = r#"{"CustomWslDistroDir": "D:\\Docker\\DockerDesktopWSL", "MemoryMiB": 4096}"#;
        assert_eq!(
            parse_docker_data_dir_from_settings(raw),
            Some(PathBuf::from(r"D:\Docker\DockerDesktopWSL"))
        );
    }

    #[test]
    fn parses_posix_df_output() {
        let sample = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                      /dev/sda1  104857600   52428800 52428800 50% /\n";
        let (free, total) = parse_df_pk_output(sample).unwrap();
        assert_eq!(free, 52_428_800 * 1024);
        assert_eq!(total, 104_857_600 * 1024);
    }

    #[test]
    fn disk_free_probe_returns_nonzero_for_tempdir() {
        let dir = tempfile::tempdir().unwrap();
        let (free, total) = disk_free_and_total(dir.path()).unwrap();
        assert!(total > 0);
        assert!(free <= total);
    }

    #[test]
    fn format_bytes_human_readable() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024 * 1024 * 50), "50.00 MB");
        assert_eq!(format_bytes(3 * GIB), "3.00 GB");
    }

    #[test]
    fn classifies_disk_severity_around_threshold() {
        // Threshold 50 GiB => critical < 50 GiB, warning < 75 GiB, ok >= 75 GiB.
        assert_eq!(classify_disk_severity(34 * GIB, 50), DiskSeverity::Critical);
        assert_eq!(classify_disk_severity(49 * GIB, 50), DiskSeverity::Critical);
        assert_eq!(classify_disk_severity(50 * GIB, 50), DiskSeverity::Warning);
        assert_eq!(classify_disk_severity(74 * GIB, 50), DiskSeverity::Warning);
        assert_eq!(classify_disk_severity(75 * GIB, 50), DiskSeverity::Ok);
        assert_eq!(classify_disk_severity(10 * GIB, 0), DiskSeverity::Ok);
    }

    #[test]
    fn parses_podman_storage_conf_and_machine_inspect() {
        let conf = r#"
[storage]
driver = "overlay"
graphroot = "/mnt/fast/podman-storage"
"#;
        assert_eq!(
            parse_podman_graphroot_from_storage_conf(conf),
            Some(PathBuf::from("/mnt/fast/podman-storage"))
        );

        let inspect = r#"[{
            "Name": "podman-machine-default",
            "ImagePath": { "Path": "D:\\Podman\\podman-machine-default.vhdx" }
        }]"#;
        assert_eq!(
            parse_podman_machine_image_path(inspect),
            Some(PathBuf::from(r"D:\Podman\podman-machine-default.vhdx"))
        );
    }

    #[test]
    fn parses_builder_prune_reclaimed_space() {
        let out = "Deleted build cache objects:\nabc123\n\nTotal reclaimed space: 18.5GB\n";
        let bytes = parse_reclaimed_bytes_from_prune_output(out).unwrap();
        assert_eq!(bytes, (18.5 * GIB as f64).round() as u64);
        assert_eq!(parse_human_size_bytes("0B"), Some(0));
        assert_eq!(parse_human_size_bytes("512kB"), Some(512 * 1024));
    }

    #[test]
    fn summarizes_system_df_reclaimable_bytes() {
        use bollard::models::{BuildCache, ContainerSummary, ImageSummary, SystemDataUsageResponse};

        let df = SystemDataUsageResponse {
            layers_size: Some(20 * GIB as i64),
            images: Some(vec![
                ImageSummary {
                    id: "in-use".into(),
                    parent_id: String::new(),
                    repo_tags: vec!["nemesis8:latest".into()],
                    repo_digests: vec![],
                    created: 0,
                    size: 12 * GIB as i64,
                    shared_size: 0,
                    virtual_size: None,
                    labels: HashMap::new(),
                    containers: 2,
                    manifests: None,
                },
                ImageSummary {
                    id: "unused".into(),
                    parent_id: String::new(),
                    repo_tags: vec!["<none>:<none>".into()],
                    repo_digests: vec![],
                    created: 0,
                    size: 8 * GIB as i64,
                    shared_size: 0,
                    virtual_size: None,
                    labels: HashMap::new(),
                    containers: 0,
                    manifests: None,
                },
            ]),
            containers: Some(vec![ContainerSummary {
                size_rw: Some(500 * 1024 * 1024),
                ..Default::default()
            }]),
            volumes: None,
            build_cache: Some(vec![
                BuildCache {
                    in_use: Some(true),
                    size: Some(2 * GIB as i64),
                    ..Default::default()
                },
                BuildCache {
                    in_use: Some(false),
                    size: Some(6 * GIB as i64),
                    ..Default::default()
                },
            ]),
        };

        let summary = summarize_system_df(&df);
        assert_eq!(summary.images_count, 2);
        assert_eq!(summary.unused_images_count, 1);
        assert_eq!(summary.images_total_bytes, 20 * GIB);
        assert_eq!(summary.images_reclaimable_bytes, 8 * GIB);
        assert_eq!(summary.containers_total_bytes, 500 * 1024 * 1024);
        assert_eq!(summary.build_cache_total_bytes, 8 * GIB);
        assert_eq!(summary.build_cache_reclaimable_bytes, 6 * GIB);
        assert_eq!(summary.total_reclaimable_bytes, 14 * GIB);
    }
}
