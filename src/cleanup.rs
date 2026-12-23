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
        }
    }
}

/// Free-space probe for a monitored filesystem path.
#[derive(Debug, Clone, Serialize)]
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
}

/// Metadata collected for a single `nemesis8` container to decide staleness.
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
    pub skipped_recent: usize,
}

impl CleanupReport {
    pub fn removed_count(&self) -> usize {
        self.containers.iter().filter(|c| c.removed).count()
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
    let Some(probe) = lowest_free_disk() else {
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
        if cfg.prune_images { " & dangling images" } else { "" },
    );

    let opts = CleanupOptions {
        dry_run: false,
        if_low: true,
        min_free_gb: cfg.min_free_gb,
        stopped_max_age_hours: cfg.stopped_max_age_hours,
        include_idle: true,
        idle_max_age_hours: cfg.idle_max_age_hours,
        prune_images: cfg.prune_images,
    };
    let report = run_cleanup(docker, &opts).await?;
    let removed = report.removed_count();
    if removed > 0 || report.images_deleted > 0 || report.space_reclaimed_bytes > 0 {
        eprintln!(
            "[nemesis8] cleanup complete: removed {removed} container(s), {} dangling image(s), reclaimed {}",
            report.images_deleted,
            format_bytes(report.space_reclaimed_bytes),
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
    let disk = lowest_free_disk();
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
        prune_dangling_images(docker).await
    } else {
        (0, 0)
    };

    let disk_after = if opts.dry_run { None } else { lowest_free_disk() };

    Ok(CleanupReport {
        triggered: true,
        dry_run: opts.dry_run,
        min_free_gb: opts.min_free_gb,
        disk,
        disk_after,
        containers: cleaned,
        images_deleted,
        space_reclaimed_bytes,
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

async fn prune_dangling_images(docker: &DockerOps) -> (usize, u64) {
    use bollard::image::PruneImagesOptions;

    let mut filters = HashMap::new();
    filters.insert("dangling".to_string(), vec!["true".to_string()]);
    let opts = PruneImagesOptions { filters };

    let Ok(Ok(res)) = tokio::time::timeout(
        Duration::from_secs(60),
        docker.docker().prune_images(Some(opts)),
    )
    .await
    else {
        return (0, 0);
    };

    let deleted = res
        .images_deleted
        .as_ref()
        .map(|items| items.iter().filter(|i| i.deleted.is_some()).count())
        .unwrap_or(0);
    let reclaimed = res.space_reclaimed.unwrap_or(0).max(0) as u64;
    (deleted, reclaimed)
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

/// Candidate paths whose underlying filesystems hold Docker data or nemesis8
/// state. Probing all of them and taking the lowest free space catches the case
/// where Docker's VHDX lives on a secondary drive (e.g. `D:\`).
fn monitored_disk_paths() -> Vec<(String, PathBuf)> {
    let mut paths = Vec::new();
    let n8_root = crate::paths::nemesis_root();
    if n8_root.exists() {
        paths.push(("nemesis8 home".to_string(), n8_root));
    } else if let Some(home) = dirs::home_dir() {
        paths.push(("home".to_string(), home));
    }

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

    paths
}

/// Probe monitored drives and return the one with the lowest free space.
pub fn lowest_free_disk() -> Option<DiskProbe> {
    monitored_disk_paths()
        .into_iter()
        .filter_map(|(kind, path)| {
            let (free, total) = disk_free_and_total(&path)?;
            let label = format!("{} ({})", disk_label(&path), kind);
            Some(DiskProbe {
                label,
                path: path.to_string_lossy().to_string(),
                free_bytes: free,
                total_bytes: total,
            })
        })
        .min_by_key(|p| p.free_bytes)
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
        };
        let list = vec![
            // Started 5 days ago, STILL active 1 hour ago -> MUST NOT be killed!
            mk_candidate("active-long-runner", true, now - 120 * hour, Some(now - 120 * hour), None, Some(now - hour)),
            // Started 4 days ago, no output for 80 hours -> stale!
            mk_candidate("idle-abandoned", true, now - 96 * hour, Some(now - 96 * hour), None, Some(now - 80 * hour)),
            // Stopped 2 days ago -> stale, sorted after older abandoned container? No, 80h > 48h!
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
}
