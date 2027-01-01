use anyhow::{Context, Result};
use bollard::Docker;
use bollard::container::{
    AttachContainerOptions, Config as ContainerConfig, CreateContainerOptions, LogOutput,
    RemoveContainerOptions, StartContainerOptions, WaitContainerOptions,
};
use bollard::models::HostConfig;
use futures_util::StreamExt;
use std::path::Path;
use tokio::io::AsyncWriteExt;

use crate::config::Config;
use crate::ui::{self, BuildEvent};

const DEFAULT_IMAGE: &str = "nemesis8:latest";
const DEFAULT_NETWORK: &str = "gnosis-network";

/// Docker label keys applied to every nemesis8 agent container so the control
/// plane can discover and address agents regardless of container name. The
/// interactive path historically produced random Docker names (tender_agnesi,
/// etc.) that name-substring matching couldn't track — labels fix that.
pub const LABEL_AGENT: &str = "nemesis8.agent";
pub const LABEL_AGENT_ID: &str = "nemesis8.agent_id";
pub const LABEL_HOST_ID: &str = "nemesis8.host_id";
pub const LABEL_PROVIDER: &str = "nemesis8.provider";
pub const LABEL_MODEL: &str = "nemesis8.model";
pub const LABEL_SESSION_ID: &str = "nemesis8.session_id";
/// Native host path of the project workspace mounted at `/workspace/<dirname>`.
/// Stamped at launch so the control room shows the SAME workspace string the
/// Sessions tab records — deriving it from the mounts array was ambiguous (the
/// per-session scratch root also lives under `/workspace`).
pub const LABEL_WORKSPACE: &str = "nemesis8.workspace";

/// Image label stamped by `n8 build --gpu` (`nemesis8.gpu=true`). Run-time GPU
/// passthrough is gated on it so `--gpu` on a CPU image warns instead of failing.
pub const LABEL_GPU: &str = "nemesis8.gpu";

/// Labels applied to dependency-service containers (Ferricula, sidecar, …) so
/// the same reconcile-against-`docker ps` machinery used for agents can find,
/// list, and stop them by name regardless of who started them.
pub const LABEL_SERVICE: &str = "nemesis8.service";
pub const LABEL_SERVICE_NAME: &str = "nemesis8.service_name";

/// Status of a managed service container (for `n8 services` + the reconcile loop).
#[derive(Debug, Clone)]
pub struct ServiceStatus {
    pub name: String,
    pub id: String,
    /// Container run state: running / created / exited / …
    pub state: String,
    /// Health: healthy / unhealthy / starting / none (no healthcheck) / unknown.
    pub health: String,
}

/// Label set stamped on a service container.
fn service_labels(name: &str) -> std::collections::HashMap<String, String> {
    let mut m = std::collections::HashMap::new();
    m.insert(LABEL_SERVICE.to_string(), "true".to_string());
    m.insert(LABEL_SERVICE_NAME.to_string(), name.to_string());
    m.insert(LABEL_HOST_ID.to_string(), host_id());
    m
}

/// Parse `["host:cont", "ip:host:cont", "port"]` into a bollard port-binding map
/// (host binding defaults to 127.0.0.1 — this machine only — when no ip given).
fn port_binding_map(
    specs: &[String],
) -> Option<std::collections::HashMap<String, Option<Vec<bollard::models::PortBinding>>>> {
    if specs.is_empty() {
        return None;
    }
    let mut map = std::collections::HashMap::new();
    for spec in specs {
        let parts: Vec<&str> = spec.split(':').map(str::trim).collect();
        let (ip, host, cont) = match parts.as_slice() {
            [p] => ("127.0.0.1", *p, *p),
            [h, c] => ("127.0.0.1", *h, *c),
            [i, h, c] => (*i, *h, *c),
            _ => {
                tracing::warn!(spec = %spec, "ignoring malformed service ports entry");
                continue;
            }
        };
        if host.is_empty() || cont.is_empty() {
            continue;
        }
        map.insert(
            format!("{cont}/tcp"),
            Some(vec![bollard::models::PortBinding {
                host_ip: Some(ip.to_string()),
                host_port: Some(host.to_string()),
            }]),
        );
    }
    if map.is_empty() { None } else { Some(map) }
}

/// Map a template restart string to a bollard policy. Unknown → unless-stopped.
fn restart_policy(s: &str) -> Option<bollard::models::RestartPolicy> {
    use bollard::models::{RestartPolicy, RestartPolicyNameEnum};
    let name = match s {
        "no" | "" => RestartPolicyNameEnum::NO,
        "always" => RestartPolicyNameEnum::ALWAYS,
        "on-failure" => RestartPolicyNameEnum::ON_FAILURE,
        _ => RestartPolicyNameEnum::UNLESS_STOPPED,
    };
    Some(RestartPolicy {
        name: Some(name),
        maximum_retry_count: None,
    })
}

/// Build a Docker healthcheck from a service's HealthSpec. An `http(s)://` test
/// becomes a curl-or-wget probe; anything else runs as a shell command.
fn healthcheck_from(h: &crate::service_def::HealthSpec) -> bollard::models::HealthConfig {
    let test_cmd = if h.test.starts_with("http://") || h.test.starts_with("https://") {
        format!(
            "curl -fsS {0} >/dev/null 2>&1 || wget -qO- {0} >/dev/null 2>&1",
            h.test
        )
    } else {
        h.test.clone()
    };
    let ns = 1_000_000_000i64;
    bollard::models::HealthConfig {
        test: Some(vec!["CMD-SHELL".to_string(), test_cmd]),
        interval: Some((h.interval_secs.max(1) as i64) * ns),
        timeout: Some(5 * ns),
        retries: Some(h.retries as i64),
        start_period: Some(ns),
        ..Default::default()
    }
}

/// Stable-ish host identifier (hostname). Used in agent labels and, later, the
/// fleet registry's `{host_id}/{local_id}` agent IDs.
pub fn host_id() -> String {
    whoami::fallible::hostname().unwrap_or_else(|_| "unknown".to_string())
}

/// Build the standard agent label set for a container.
fn agent_labels(
    provider: &str,
    agent_id: &str,
    session_id: Option<&str>,
    workspace: Option<&str>,
    model: Option<&str>,
) -> std::collections::HashMap<String, String> {
    let mut m = std::collections::HashMap::new();
    m.insert(LABEL_AGENT.to_string(), "true".to_string());
    m.insert(LABEL_AGENT_ID.to_string(), agent_id.to_string());
    m.insert(LABEL_HOST_ID.to_string(), host_id());
    m.insert(LABEL_PROVIDER.to_string(), provider.to_string());
    // Only explicit model overrides are stamped. Agents launched without
    // --model run their provider default; surfacing that default requires
    // reading the agent's own session transcript and is follow-up work.
    if let Some(model) = model.map(sanitize_model).filter(|m| !m.is_empty()) {
        m.insert(LABEL_MODEL.to_string(), model);
    }
    if let Some(sid) = session_id {
        m.insert(LABEL_SESSION_ID.to_string(), sid.to_string());
    }
    // First entry of the (possibly comma-separated) workspace list = the
    // primary project dir, as a native host path.
    if let Some(ws) = workspace.and_then(|w| w.split(',').next()).map(str::trim) {
        if !ws.is_empty() {
            m.insert(LABEL_WORKSPACE.to_string(), ws.to_string());
        }
    }
    m
}

/// Strip ANSI escape sequences and control chars from a model name. A model
/// string never legitimately contains them; a picker that captured a terminal
/// bold code (`claude-fable-5\x1b[1m`) would otherwise stamp the corrupted value
/// into the container label AND pass it to `--model`, breaking model selection
/// and showing `claude-fable-5[1m]` in the fleet view.
pub(crate) fn sanitize_model(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            while let Some(&n) = chars.peek() {
                chars.next();
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out.trim().to_string()
}

fn model_label_from_env(env: &[String]) -> Option<&str> {
    env.iter()
        .rev()
        .find_map(|e| e.strip_prefix("NEMESIS8_MODEL="))
        .or_else(|| {
            env.iter()
                .rev()
                .find_map(|e| e.strip_prefix("CODEX_DEFAULT_MODEL="))
        })
        .map(str::trim)
        .filter(|m| !m.is_empty())
}

/// Convert a Windows path to Docker-compatible format.
/// `C:\Users\foo\bar` → `/c/Users/foo/bar`
/// Non-Windows paths pass through unchanged.
pub fn to_docker_path(path: &str) -> String {
    // Match "X:\" or "X:/" style Windows paths
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = &path[3..];
        format!("/{drive}/{}", rest.replace('\\', "/"))
    } else {
        path.replace('\\', "/")
    }
}

/// Inverse of `to_docker_path`: turn a container/Docker bind-mount source back
/// into the **native host** path for display (e.g. `/c/Users/x` → `C:\Users\x`
/// on Windows). Strips Docker Desktop host-mount prefixes. On non-Windows hosts
/// the path is already native, so it's returned as-is. Host-OS aware so the
/// control room shows paths the way the host shell would.
pub fn from_docker_path(path: &str) -> String {
    let p = path
        .strip_prefix("/run/desktop/mnt/host")
        .or_else(|| path.strip_prefix("/host_mnt"))
        .unwrap_or(path);
    #[cfg(windows)]
    {
        let b = p.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/' {
            let drive = (b[1] as char).to_ascii_uppercase();
            return format!("{drive}:\\{}", p[3..].replace('/', "\\"));
        }
    }
    p.to_string()
}

/// Returns true if the error string looks like a Docker daemon connectivity problem
/// (not running, wrong pipe/socket, hung, etc.) rather than a build/runtime error.
pub fn is_docker_connectivity_error(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("client error (connect)")
        || m.contains("hyper legacy client")
        || m.contains("broken pipe")
        || m.contains("connection reset")
        || m.contains("os error 2")   // file not found (pipe/socket missing)
        || m.contains("os error 32")  // broken pipe
        || m.contains("os error 111") // connection refused (Linux)
        || m.contains("no such file or directory")
            && (m.contains("pipe") || m.contains("docker.sock"))
}

/// Advice to show the user when Docker connectivity fails.
pub const DOCKER_CONNECTIVITY_ADVICE: &str = "\
This looks like a Docker issue, not a nemesis8 issue. Try:
  1. Restart Docker Desktop
  2. Restart your computer
  3. Update Docker Desktop to the latest version (docker.com/products/docker-desktop)";

/// True if the build output shows apt rejecting the Debian package index because
/// the container VM's clock is behind real time — the "Release is not valid yet"
/// failure that hits Podman/Docker machines after the host (esp. a Mac) sleeps.
pub fn is_clock_skew_error(text: &str) -> bool {
    let t = text.to_lowercase();
    t.contains("not valid yet") || (t.contains("invalid for another") && t.contains("release"))
}

/// Advice when a build fails on VM clock skew.
pub const CLOCK_SKEW_ADVICE: &str = "\
The container runtime's VM clock is behind real time, so apt rejected the Debian
package index as \"not valid yet\". This usually happens after the host (esp. a
Mac) sleeps and the lightweight VM doesn't resync. Fix the clock and re-run build:

  Podman:          podman machine stop && podman machine start
                   (if it persists: podman machine ssh \"sudo date -s '$(date -u '+%Y-%m-%d %H:%M:%S')'\")
  Docker Desktop:  quit and reopen Docker Desktop (Settings -> Troubleshoot -> Restart)";

/// Explicit runtime pin from `NEMESIS8_RUNTIME` ("docker" | "podman").
///
/// This exists because `CONTAINER_HOST` cannot serve as our override: bollard
/// needs an `npipe://` URI, but the podman CLI rejects that schema outright
/// ("npipe is not a supported schema") and expects `ssh://` or `unix://`. Any
/// value that satisfies one breaks the other, so n8 keeps its own knobs.
fn runtime_override() -> Option<&'static str> {
    let raw = std::env::var("NEMESIS8_RUNTIME").ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "podman" => Some("podman"),
        "docker" => Some("docker"),
        _ => None,
    }
}

/// True if a Windows named pipe is actually being served right now.
///
/// The `\\.\pipe\` namespace is enumerable as a directory, so this is a real
/// liveness check — not a guess from which binaries happen to be installed.
#[cfg(windows)]
fn win_pipe_exists(pipe: &str) -> bool {
    let name = pipe.rsplit(['/', '\\']).next().unwrap_or(pipe);
    if name.is_empty() {
        return false;
    }
    match std::fs::read_dir(r"\\.\pipe\") {
        Ok(entries) => entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(name)),
        Err(_) => false,
    }
}

/// Which CLI binary drives a given pipe.
///
/// The pipe name alone is not proof: `podman machine start` publishes
/// `//./pipe/docker_engine` for Docker-API compatibility, so a "docker"-looking
/// pipe is routinely served by podman. Only `podman-machine-default` is
/// unambiguous; otherwise defer to whichever CLI is actually installed.
#[cfg(windows)]
fn runtime_for_pipe(pipe: &str) -> &'static str {
    if let Some(rt) = runtime_override() {
        return rt;
    }
    if pipe.contains("podman") {
        return "podman";
    }
    if win_cli_present("docker") {
        "docker"
    } else if win_cli_present("podman") {
        "podman"
    } else {
        "docker"
    }
}

/// gvproxy's address for "the machine hosting the podman VM".
///
/// `podman machine` runs containers inside a Linux VM (WSL2 on Windows, applehv
/// /qemu on macOS), and sets `host.containers.internal` to the VM's *bridge*
/// gateway — which is the VM itself, not the real host. Its usermode network
/// (gvproxy) exposes the actual host at this fixed address and proxies TCP to
/// the host's loopback, so it reaches host services bound to 127.0.0.1.
const PODMAN_GVPROXY_HOST: &str = "192.168.127.254";

/// `--add-host` entries mapping the host aliases to something that resolves to
/// the REAL host for this runtime.
///
/// `host-gateway` is correct for Docker, and for podman on native Linux. It is
/// wrong for `podman machine` (Windows/macOS): there it resolves to the VM's
/// bridge gateway, so every container call to a host service — the Hyperia MCP
/// endpoint on :9800, the n8 gateway, blender's bridge — connects to the VM and
/// fails, while DNS still resolves and makes it look like a service problem.
///
/// Override with `NEMESIS8_HOST_GATEWAY_IP` for unusual network setups.
pub fn host_alias_entries(runtime_binary: &str) -> Vec<String> {
    let target = std::env::var("NEMESIS8_HOST_GATEWAY_IP")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            // `podman machine` only exists on Windows/macOS; on Linux podman
            // runs containers natively and host-gateway is right.
            if runtime_binary == "podman" && !cfg!(target_os = "linux") {
                PODMAN_GVPROXY_HOST.to_string()
            } else {
                "host-gateway".to_string()
            }
        });
    vec![
        format!("host.docker.internal:{target}"),
        format!("host.containers.internal:{target}"),
    ]
}

#[cfg(windows)]
const WIN_PODMAN_PIPE: &str = "//./pipe/podman-machine-default";
#[cfg(windows)]
const WIN_DOCKER_DESKTOP_PIPE: &str = "//./pipe/dockerDesktopLinuxEngine";
#[cfg(windows)]
const WIN_DOCKER_ENGINE_PIPE: &str = "//./pipe/docker_engine";

/// On Windows, pick the container API named pipe *and* the CLI that owns it.
///
/// Selection is driven by which pipe is actually listening, not by which
/// binaries are on PATH. The previous logic only considered podman when the
/// docker CLI was absent, so merely having Docker Desktop installed — stopped,
/// broken, or uninstalled-but-for-a-leftover-exe — silently hijacked the choice
/// away from a running podman machine.
#[cfg(windows)]
pub fn detect_windows_runtime() -> (String, &'static str) {
    // 1. n8's own override, safe to set alongside a working podman CLI.
    if let Ok(host) = std::env::var("NEMESIS8_CONTAINER_HOST") {
        let pipe = host.strip_prefix("npipe://").unwrap_or(&host).to_string();
        let rt = runtime_for_pipe(&pipe);
        return (pipe, rt);
    }

    // 2. DOCKER_HOST / CONTAINER_HOST, honoured only when they carry an
    //    npipe:// URI. Podman's CONTAINER_HOST is normally ssh://, which is not
    //    a pipe — but its presence still signals podman is the intended
    //    runtime, so remember that for the probes below.
    if let Ok(host) = std::env::var("DOCKER_HOST") {
        if let Some(pipe) = host.strip_prefix("npipe://") {
            return (pipe.to_string(), runtime_override().unwrap_or("docker"));
        }
    }
    let container_host = std::env::var("CONTAINER_HOST").ok();
    if let Some(pipe) = container_host
        .as_deref()
        .and_then(|h| h.strip_prefix("npipe://"))
    {
        return (pipe.to_string(), runtime_override().unwrap_or("podman"));
    }
    let podman_hinted = container_host.is_some();

    // 3. A podman machine that is up wins over any Docker leftovers when the
    //    user has pointed us at podman.
    if podman_hinted && win_pipe_exists(WIN_PODMAN_PIPE) {
        return (
            WIN_PODMAN_PIPE.to_string(),
            runtime_override().unwrap_or("podman"),
        );
    }

    // 4. Active Docker context — but only if its pipe is genuinely listening.
    //    A stale context left behind by a stopped or removed Docker Desktop
    //    must not win over a live runtime.
    if let Some(pipe) = read_docker_context_pipe() {
        if win_pipe_exists(&pipe) {
            let rt = runtime_for_pipe(&pipe);
            return (pipe, rt);
        }
    }

    // 5. Probe the well-known pipes in order of specificity.
    for pipe in [
        WIN_PODMAN_PIPE,
        WIN_DOCKER_DESKTOP_PIPE,
        WIN_DOCKER_ENGINE_PIPE,
    ] {
        if win_pipe_exists(pipe) {
            let rt = runtime_for_pipe(pipe);
            return (pipe.to_string(), rt);
        }
    }

    // 6. Nothing is listening. Name the runtime the user most likely wants so
    //    the resulting error message points at the right daemon.
    if !win_cli_present("docker") && win_cli_present("podman") {
        return (
            WIN_PODMAN_PIPE.to_string(),
            runtime_override().unwrap_or("podman"),
        );
    }
    (
        WIN_DOCKER_DESKTOP_PIPE.to_string(),
        runtime_override().unwrap_or("docker"),
    )
}

/// True if a CLI responds to `--version` (installed + on PATH). Used to bias the
/// Windows pipe choice toward whichever runtime is actually present.
#[cfg(windows)]
fn win_cli_present(bin: &str) -> bool {
    std::process::Command::new(bin)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Read the Docker context host from ~/.docker/contexts/meta/*/meta.json
#[cfg(windows)]
fn read_docker_context_pipe() -> Option<String> {
    let home = dirs::home_dir()?;

    // Find the active context name
    let config_path = home.join(".docker").join("config.json");
    let config_data = std::fs::read_to_string(config_path).ok()?;
    let config: serde_json::Value = serde_json::from_str(&config_data).ok()?;
    let context_name = config.get("currentContext")?.as_str()?.to_string();

    // Scan context meta directories for a matching Name
    let meta_dir = home.join(".docker").join("contexts").join("meta");
    for entry in std::fs::read_dir(meta_dir).ok()?.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let meta_path = entry.path().join("meta.json");
        let meta_data = std::fs::read_to_string(&meta_path).ok()?;
        let meta: serde_json::Value = serde_json::from_str(&meta_data).ok()?;
        if meta.get("Name").and_then(|n| n.as_str()) != Some(&context_name) {
            continue;
        }
        // Extract the Docker host ("npipe:////./pipe/dockerDesktopLinuxEngine")
        let host = meta
            .get("Endpoints")?
            .get("docker")?
            .get("Host")?
            .as_str()?;
        // Strip "npipe://" prefix for bollard ("//./pipe/...")
        if let Some(pipe) = host.strip_prefix("npipe://") {
            return Some(pipe.to_string());
        }
    }
    None
}

/// Ask the podman CLI for the running machine's host-side socket path. Works
/// across providers (qemu / applehv) and podman versions — no path guessing.
/// Returns None if podman isn't installed, no machine is running, or the
/// reported socket doesn't exist yet.
#[cfg(not(windows))]
fn podman_machine_socket() -> Option<String> {
    let out = std::process::Command::new("podman")
        .args([
            "machine",
            "inspect",
            "--format",
            "{{.ConnectionInfo.PodmanSocket.Path}}",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    // With multiple machines, inspect prints one path per line; take the first
    // that actually exists on disk (the running machine's socket).
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|p| !p.is_empty() && std::path::Path::new(p).exists())
        .map(|p| p.to_string())
}

/// Detect which container socket to use and which runtime it belongs to.
/// Returns (socket_uri, runtime_binary) e.g. ("unix:///...", "docker") or ("unix:///...", "podman").
#[cfg(not(windows))]
pub fn detect_container_socket() -> (String, &'static str) {
    // n8's own override wins — see runtime_override() for why CONTAINER_HOST
    // cannot play this role.
    if let Ok(host) = std::env::var("NEMESIS8_CONTAINER_HOST") {
        return (host, runtime_override().unwrap_or("podman"));
    }
    // $CONTAINER_HOST is podman's, but it is commonly an ssh:// URI pointing at
    // a machine VM — bollard speaks unix sockets, not ssh, so only honour it
    // when it names a socket. Otherwise fall through to socket probing and just
    // remember that podman is the intended runtime.
    let container_host = std::env::var("CONTAINER_HOST").ok();
    if let Some(host) = container_host
        .as_deref()
        .filter(|h| h.starts_with("unix://") || h.starts_with('/'))
    {
        return (host.to_string(), runtime_override().unwrap_or("podman"));
    }
    let podman_hinted = container_host.is_some();
    // $DOCKER_HOST takes priority for Docker
    if let Ok(host) = std::env::var("DOCKER_HOST") {
        return (host, runtime_override().unwrap_or("docker"));
    }
    // A podman machine the user has pointed us at outranks a stale Docker socket.
    if podman_hinted {
        if let Some(sock) = podman_machine_socket() {
            return (
                format!("unix://{sock}"),
                runtime_override().unwrap_or("podman"),
            );
        }
    }

    // Docker Desktop macOS socket
    if let Some(sock) = dirs::home_dir()
        .map(|h| h.join(".docker/run/docker.sock"))
        .filter(|p| p.exists())
    {
        return (format!("unix://{}", sock.display()), "docker");
    }

    // Standard Docker socket (Linux + fallback)
    if std::path::Path::new("/var/run/docker.sock").exists() {
        return ("unix:///var/run/docker.sock".to_string(), "docker");
    }

    // Podman rootless socket via $XDG_RUNTIME_DIR (Linux systemd)
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        let sock = format!("{xdg}/podman/podman.sock");
        if std::path::Path::new(&sock).exists() {
            return (format!("unix://{sock}"), "podman");
        }
    }

    // Podman machine — ask podman for the real socket path. This is the robust
    // way on macOS: it handles BOTH providers (qemu and applehv on Apple
    // Silicon) and any podman version, instead of guessing hardcoded paths
    // (the old guesses missed applehv, so a running machine looked absent).
    if let Some(sock) = podman_machine_socket() {
        return (format!("unix://{sock}"), "podman");
    }

    // Podman machine socket (macOS) — hardcoded fallbacks if the podman CLI
    // isn't on PATH but a socket exists.
    if let Some(home) = dirs::home_dir() {
        for candidate in [
            home.join(".local/share/containers/podman/machine/applehv/podman.sock"),
            home.join(".local/share/containers/podman/machine/qemu/podman.sock"),
            home.join(".local/share/containers/podman/machine/podman-machine-default/podman.sock"),
        ] {
            if candidate.exists() {
                return (format!("unix://{}", candidate.display()), "podman");
            }
        }
    }

    // Podman rootful socket
    if std::path::Path::new("/run/podman/podman.sock").exists() {
        return ("unix:///run/podman/podman.sock".to_string(), "podman");
    }

    // Final fallback — will fail at first API call if nothing is listening
    ("unix:///var/run/docker.sock".to_string(), "docker")
}

/// Return the name of the container runtime binary ("docker" or "podman").
/// Useful in contexts where DockerOps is not available (e.g., MCP pip install).
pub fn detect_runtime_binary() -> &'static str {
    if let Some(rt) = runtime_override() {
        return rt;
    }
    #[cfg(not(windows))]
    {
        let (_, runtime) = detect_container_socket();
        // detect_container_socket returns a &'static str already
        runtime
    }
    #[cfg(windows)]
    {
        detect_windows_runtime().1
    }
}

/// ExposedPorts map mirroring a HostConfig's port bindings — the Docker API
/// wants bound container ports also declared exposed on the container config.
fn exposed_ports_from(
    host_config: &HostConfig,
) -> Option<std::collections::HashMap<String, std::collections::HashMap<(), ()>>> {
    host_config
        .port_bindings
        .as_ref()
        .filter(|pb| !pb.is_empty())
        .map(|pb| pb.keys().map(|k| (k.clone(), Default::default())).collect())
}

/// Resolve a GitHub token from the host so the container's gh/git can act as the
/// locally-logged-in user. Prefers an explicit env token; otherwise asks the gh
/// CLI (`gh auth token`), which covers the common "I ran gh auth login" case.
/// Returns None when nothing is logged in (GitHub access simply stays off).
fn resolve_github_token() -> Option<String> {
    for key in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    let out = std::process::Command::new("gh")
        .args(["auth", "token"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if tok.is_empty() { None } else { Some(tok) }
}

/// `GATEWAY_URL=...` env entry derived from a resolved gateway listen port.
pub(crate) fn gateway_url_env(port: u16) -> String {
    format!("GATEWAY_URL={}", crate::gateway::container_url(port))
}

/// Docker/Podman operations for nemesis8
#[derive(Clone)]
pub struct DockerOps {
    docker: Docker,
    image: String,
    /// The container runtime binary name ("docker" or "podman").
    pub runtime_binary: String,
    /// Pass host GPUs through to containers (docker --gpus all). Resolved once
    /// after connect (only when --gpu is requested AND the image supports it).
    gpu: bool,
    /// Gateway listen port (`n8 --port`, default [`crate::gateway::DEFAULT_PORT`]).
    /// Drives the container's `GATEWAY_URL`; never a hardcoded literal.
    gateway_port: u16,
}

impl DockerOps {
    /// Connect to the container daemon (Docker or Podman).
    pub fn new(image_tag: Option<&str>) -> Result<Self> {
        // Use a long timeout (30 min) because image builds have long gaps
        // between output lines (apt-get, pip install, cargo build, etc.).
        #[cfg(windows)]
        let (docker, runtime_binary) = {
            let (pipe, detected) = detect_windows_runtime();
            tracing::debug!(pipe = %pipe, runtime = detected, "connecting to container daemon");
            // Try the detected pipe first; fall back to Podman's machine pipe.
            let (docker, runtime) =
                Docker::connect_with_named_pipe(&pipe, 1800, &bollard::API_DEFAULT_VERSION)
                    .map(|d| (d, detected))
                    .or_else(|_| {
                        // Try Podman for Windows named pipe
                        Docker::connect_with_named_pipe(
                            WIN_PODMAN_PIPE,
                            1800,
                            &bollard::API_DEFAULT_VERSION,
                        )
                        .map(|d| (d, runtime_override().unwrap_or("podman")))
                    })
                    .context("connecting to container daemon")?;
            (docker, runtime.to_string())
        };

        #[cfg(not(windows))]
        let (docker, runtime_binary) = {
            let (socket_uri, runtime) = detect_container_socket();
            tracing::debug!(socket = %socket_uri, runtime = %runtime, "connecting to container daemon");
            let docker =
                Docker::connect_with_local(&socket_uri, 1800, &bollard::API_DEFAULT_VERSION)
                    .or_else(|_| Docker::connect_with_local_defaults())
                    .context("connecting to container daemon")?;
            (docker, runtime.to_string())
        };

        Ok(Self {
            docker,
            image: image_tag.unwrap_or(DEFAULT_IMAGE).to_string(),
            runtime_binary,
            gpu: false,
            gateway_port: crate::gateway::DEFAULT_PORT,
        })
    }

    /// HTTP client that never talks to a daemon. Used by unit tests and smoke tests
    /// that only need `build_env` / the gateway control plane, not a live runtime.
    pub fn stub() -> Self {
        let docker =
            Docker::connect_with_http("http://127.0.0.1:9", 1, &bollard::API_DEFAULT_VERSION)
                .expect("bollard HTTP stub client");
        Self {
            docker,
            image: DEFAULT_IMAGE.to_string(),
            runtime_binary: "docker".to_string(),
            gpu: false,
            gateway_port: crate::gateway::DEFAULT_PORT,
        }
    }

    /// Enable GPU passthrough for containers this instance creates. Set true only
    /// after confirming the image supports it (see [`Self::image_has_gpu`]).
    pub fn set_gpu(&mut self, gpu: bool) {
        self.gpu = gpu;
    }

    /// Set the gateway port used for the container `GATEWAY_URL`.
    /// Pass the resolved CLI `--port` (or the gateway's own listen port).
    pub fn set_gateway_port(&mut self, port: u16) {
        self.gateway_port = port;
    }

    /// Gateway listen port (`n8 --port`, default [`crate::gateway::DEFAULT_PORT`]).
    pub fn gateway_port(&self) -> u16 {
        self.gateway_port
    }
    /// Get a reference to the underlying bollard Docker client
    pub fn docker(&self) -> &Docker {
        &self.docker
    }

    /// Check if the configured image exists locally
    pub async fn image_exists(&self) -> bool {
        self.docker.inspect_image(&self.image).await.is_ok()
    }

    /// Return the image tag name
    pub fn image_name(&self) -> &str {
        &self.image
    }

    /// Ensure the shared Docker network used by nemesis8 agent containers and
    /// the Gnosis sidecar services (opensearch, transcription, etc.) exists.
    /// Creates it on first run so users don't have to remember to.
    pub async fn ensure_network(&self) -> Result<()> {
        use bollard::network::{CreateNetworkOptions, ListNetworksOptions};
        use std::collections::HashMap;

        let mut filters: HashMap<&str, Vec<&str>> = HashMap::new();
        filters.insert("name", vec![DEFAULT_NETWORK]);
        let existing = self
            .docker
            .list_networks(Some(ListNetworksOptions { filters }))
            .await
            .context("listing docker networks")?;

        // Filter is a substring match — confirm an exact name hit.
        if existing
            .iter()
            .any(|n| n.name.as_deref() == Some(DEFAULT_NETWORK))
        {
            return Ok(());
        }

        tracing::info!(network = DEFAULT_NETWORK, "creating shared docker network");
        self.docker
            .create_network(CreateNetworkOptions {
                name: DEFAULT_NETWORK,
                driver: "bridge",
                ..Default::default()
            })
            .await
            .context("creating docker network")?;

        Ok(())
    }

    /// List running containers created by nemesis8
    pub async fn list_containers(
        &self,
        _image: &str,
    ) -> Result<Vec<bollard::models::ContainerSummary>> {
        use bollard::container::ListContainersOptions;

        // List all containers, then filter by legacy/current image names or labels.
        let all = self
            .docker
            .list_containers(Some(ListContainersOptions::<String> {
                all: true,
                ..Default::default()
            }))
            .await
            .context("listing containers")?;

        let containers: Vec<_> = all
            .into_iter()
            .filter(|c| {
                // Preferred: the agent label (reliable, name-independent).
                let has_label = c
                    .labels
                    .as_ref()
                    .and_then(|l| l.get(LABEL_AGENT))
                    .map(|v| v == "true")
                    .unwrap_or(false);
                if has_label {
                    return true;
                }
                // Fallback: legacy image/name/command matching so containers
                // started by older (unlabeled) binaries are still discovered.
                let img = c.image.as_deref().unwrap_or("");
                img.contains("nemesis8")
                    || img.contains("nemesis8")
                    || c.names.as_ref().is_some_and(|names| {
                        names
                            .iter()
                            .any(|n| n.contains("nemesis8") || n.contains("nemesis8"))
                    })
                    || c.command
                        .as_deref()
                        .unwrap_or("")
                        .contains("nemesis8-entry")
            })
            .collect();

        Ok(containers)
    }

    /// Find an existing container (running or stopped) by its nemesis8.session_id label
    pub async fn find_container_by_session(
        &self,
        session_id: &str,
    ) -> Result<Option<bollard::models::ContainerSummary>> {
        use bollard::container::ListContainersOptions;
        use std::collections::HashMap;

        let all = self
            .docker
            .list_containers(Some(ListContainersOptions::<String> {
                all: true,
                filters: {
                    let mut f = HashMap::new();
                    f.insert(
                        "label".to_string(),
                        vec![format!("{LABEL_SESSION_ID}={session_id}")],
                    );
                    f
                },
                ..Default::default()
            }))
            .await
            .context("finding container by session id")?;

        Ok(all.first().cloned())
    }

    /// Best-effort last non-empty, ANSI-stripped log line for a container
    /// (stdout+stderr). Empty string on any error. Used by the unified
    /// attach/resume picker to show what each running agent was last doing.
    pub async fn last_log_line(&self, id: &str) -> String {
        use bollard::container::LogsOptions;
        let opts = LogsOptions::<String> {
            stdout: true,
            stderr: true,
            tail: "5".to_string(),
            ..Default::default()
        };
        let mut stream = self.docker.logs(id, Some(opts));
        let mut last = String::new();
        while let Some(Ok(out)) = stream.next().await {
            let chunk = out.to_string();
            for line in chunk.lines() {
                let cleaned = Self::strip_ansi(line);
                let t = cleaned.trim();
                if !t.is_empty() {
                    last = t.to_string();
                }
            }
        }
        last
    }

    /// Strip ANSI escape sequences and control chars from a line.
    fn strip_ansi(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                // Consume the escape sequence up to its terminating letter.
                while let Some(&n) = chars.peek() {
                    chars.next();
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else if !c.is_control() {
                out.push(c);
            }
        }
        out
    }

    /// Stop and remove a container by name or ID
    pub async fn stop_container(&self, name_or_id: &str) -> Result<()> {
        self.docker.stop_container(name_or_id, None).await.ok();
        self.docker.remove_container(name_or_id, None).await.ok();
        Ok(())
    }

    // ── service orchestration (M1) ──────────────────────────────────────────

    /// Ensure a dependency service is running on the shared network, idempotently.
    /// If a healthy container with the service's label already exists, returns it
    /// untouched; otherwise pulls/builds the image, (re)creates the container with
    /// the template's ports/env/volumes/labels/restart/healthcheck, starts it, and
    /// — when a health probe is declared — waits for it to report healthy.
    pub async fn ensure_service(
        &self,
        spec: &crate::service_def::ServiceSpec,
    ) -> Result<ServiceStatus> {
        spec.validate().map_err(|e| anyhow::anyhow!(e))?;
        self.ensure_network().await?;

        // Already present (our label or the same name)? Reuse if running; clean
        // up if not. A running container started outside n8 is adopted, not stomped.
        if let Some(existing) = self.find_service_container(&spec.name).await? {
            let state = existing.state.clone().unwrap_or_default();
            let id = existing.id.clone().unwrap_or_default();
            if state == "running" {
                if !Self::is_managed_service(&existing) {
                    tracing::info!(service = %spec.name, "adopting externally-managed service (already running)");
                }
                let health = self.container_health(&id).await;
                return Ok(ServiceStatus {
                    name: spec.name.clone(),
                    id,
                    state,
                    health,
                });
            }
            // Created/exited/dead — remove so we can recreate cleanly.
            self.docker
                .remove_container(
                    &id,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await
                .ok();
        }

        // Acquire the image: pull a registry ref or build from context.
        let image = match (&spec.image, &spec.build) {
            (Some(img), _) => {
                self.pull_image(img).await?;
                img.clone()
            }
            (_, Some(b)) => self.build_service_image(&spec.name, b)?,
            _ => unreachable!("validate() guarantees image xor build"),
        };

        let host_config = HostConfig {
            binds: if spec.volumes.is_empty() {
                None
            } else {
                Some(spec.volumes.clone())
            },
            network_mode: Some(spec.network.clone()),
            port_bindings: port_binding_map(&spec.ports),
            restart_policy: restart_policy(&spec.restart),
            extra_hosts: Some(host_alias_entries(&self.runtime_binary)),
            ..Default::default()
        };

        let container_config = ContainerConfig {
            image: Some(image.clone()),
            cmd: if spec.command.is_empty() {
                None
            } else {
                Some(spec.command.clone())
            },
            env: if spec.env.is_empty() {
                None
            } else {
                Some(spec.env.clone())
            },
            exposed_ports: exposed_ports_from(&host_config),
            host_config: Some(host_config),
            labels: Some(service_labels(&spec.name)),
            healthcheck: spec.health.as_ref().map(healthcheck_from),
            ..Default::default()
        };

        let create_opts = CreateContainerOptions {
            name: spec.name.as_str(),
            platform: None,
        };
        let container = self
            .docker
            .create_container(Some(create_opts), container_config)
            .await
            .with_context(|| format!("creating service '{}'", spec.name))?;
        self.docker
            .start_container(&container.id, None::<StartContainerOptions<String>>)
            .await
            .with_context(|| format!("starting service '{}'", spec.name))?;

        let health = match spec.health.as_ref() {
            Some(h) => self.wait_healthy(&container.id, h).await,
            None => "none".to_string(),
        };

        Ok(ServiceStatus {
            name: spec.name.clone(),
            id: container.id,
            state: "running".to_string(),
            health,
        })
    }

    /// List every managed service container (any state), label-filtered.
    pub async fn list_services(&self) -> Result<Vec<ServiceStatus>> {
        use bollard::container::ListContainersOptions;
        let mut filters = std::collections::HashMap::new();
        filters.insert("label".to_string(), vec![format!("{LABEL_SERVICE}=true")]);
        let list = self
            .docker
            .list_containers(Some(ListContainersOptions::<String> {
                all: true,
                filters,
                ..Default::default()
            }))
            .await
            .context("listing services")?;

        let mut out = Vec::new();
        for c in list {
            let id = c.id.clone().unwrap_or_default();
            let name = c
                .labels
                .as_ref()
                .and_then(|l| l.get(LABEL_SERVICE_NAME))
                .cloned()
                .or_else(|| {
                    c.names
                        .as_ref()
                        .and_then(|n| n.first())
                        .map(|n| n.trim_start_matches('/').to_string())
                })
                .unwrap_or_default();
            let state = c.state.clone().unwrap_or_default();
            let health = self.container_health(&id).await;
            out.push(ServiceStatus {
                name,
                id,
                state,
                health,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Stop + remove a managed service by name. Returns false if not found.
    pub async fn stop_service(&self, name: &str) -> Result<bool> {
        match self.find_service_container(name).await? {
            Some(c) => {
                if let Some(id) = c.id.as_deref() {
                    self.docker
                        .stop_container(
                            id,
                            Some(bollard::container::StopContainerOptions { t: 10 }),
                        )
                        .await
                        .ok();
                    self.docker
                        .remove_container(
                            id,
                            Some(RemoveContainerOptions {
                                force: true,
                                ..Default::default()
                            }),
                        )
                        .await
                        .ok();
                }
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Find a service container (any state) by our `nemesis8.service_name` label
    /// OR an exact container-name match — so a service started outside n8 (compose,
    /// by hand) is reconciled/adopted instead of colliding on the name.
    async fn find_service_container(
        &self,
        name: &str,
    ) -> Result<Option<bollard::models::ContainerSummary>> {
        use bollard::container::ListContainersOptions;
        let list = self
            .docker
            .list_containers(Some(ListContainersOptions::<String> {
                all: true,
                ..Default::default()
            }))
            .await
            .context("finding service container")?;
        Ok(list.into_iter().find(|c| {
            let by_label = c
                .labels
                .as_ref()
                .and_then(|l| l.get(LABEL_SERVICE_NAME))
                .map(|v| v == name)
                .unwrap_or(false);
            let by_name = c
                .names
                .as_ref()
                .map(|ns| ns.iter().any(|n| n.trim_start_matches('/') == name))
                .unwrap_or(false);
            by_label || by_name
        }))
    }

    /// True if the container carries our service label (vs. an externally-managed
    /// one we only adopted by name).
    fn is_managed_service(c: &bollard::models::ContainerSummary) -> bool {
        c.labels
            .as_ref()
            .and_then(|l| l.get(LABEL_SERVICE))
            .map(|v| v == "true")
            .unwrap_or(false)
    }

    /// Current health (or run state when no healthcheck) of a container.
    async fn container_health(&self, id: &str) -> String {
        use bollard::models::HealthStatusEnum;
        match self.docker.inspect_container(id, None).await {
            Ok(info) => {
                if let Some(status) = info
                    .state
                    .as_ref()
                    .and_then(|s| s.health.as_ref())
                    .and_then(|h| h.status)
                {
                    return match status {
                        HealthStatusEnum::HEALTHY => "healthy",
                        HealthStatusEnum::UNHEALTHY => "unhealthy",
                        HealthStatusEnum::STARTING => "starting",
                        HealthStatusEnum::NONE => "none",
                        _ => "unknown",
                    }
                    .to_string();
                }
                // No healthcheck → report the run state.
                info.state
                    .as_ref()
                    .and_then(|s| s.status)
                    .map(|st| format!("{st:?}").to_lowercase())
                    .unwrap_or_else(|| "unknown".to_string())
            }
            Err(_) => "unknown".to_string(),
        }
    }

    /// Poll the container's Docker healthcheck until healthy/unhealthy or the
    /// template's retry budget is spent. Returns the final health string.
    async fn wait_healthy(&self, id: &str, h: &crate::service_def::HealthSpec) -> String {
        let iters = h.retries + 2;
        for _ in 0..iters {
            match self.container_health(id).await.as_str() {
                "healthy" => return "healthy".to_string(),
                "unhealthy" => return "unhealthy".to_string(),
                _ => {}
            }
            tokio::time::sleep(std::time::Duration::from_secs(h.interval_secs.max(1))).await;
        }
        self.container_health(id).await
    }

    /// Pull a registry image if it isn't present locally (streams to completion).
    async fn pull_image(&self, image: &str) -> Result<()> {
        use bollard::image::CreateImageOptions;
        if self.docker.inspect_image(image).await.is_ok() {
            return Ok(());
        }
        tracing::info!(image, "pulling service image");
        let opts = CreateImageOptions {
            from_image: image,
            ..Default::default()
        };
        let mut stream = self.docker.create_image(Some(opts), None, None);
        while let Some(item) = stream.next().await {
            item.with_context(|| format!("pulling image '{image}'"))?;
        }
        Ok(())
    }

    /// Build a service image from its context via the runtime CLI; returns the tag.
    fn build_service_image(&self, name: &str, b: &crate::service_def::BuildSpec) -> Result<String> {
        let tag = format!("nemesis8-svc-{name}:latest");
        let context = std::path::PathBuf::from(&b.context);
        let mut args = vec!["build".to_string(), "-t".to_string(), tag.clone()];
        if let Some(df) = &b.dockerfile {
            args.push("-f".to_string());
            args.push(context.join(df).display().to_string());
        }
        args.push(context.display().to_string());
        tracing::info!(service = name, context = %context.display(), "building service image");
        let status = std::process::Command::new(&self.runtime_binary)
            .args(&args)
            .status()
            .with_context(|| format!("building service '{name}'"))?;
        if !status.success() {
            anyhow::bail!("docker build failed for service '{name}'");
        }
        Ok(tag)
    }

    /// Build the Docker image from the project directory.
    /// Uses a ratatui TUI progress bar when stdout is a terminal,
    /// falls back to raw output when piped.
    pub async fn build(
        &self,
        context_dir: &Path,
        extra_args: std::collections::HashMap<String, String>,
    ) -> Result<()> {
        tracing::info!(
            version = env!("CARGO_PKG_VERSION"),
            dir = %context_dir.display(),
            image = %self.image,
            "building Docker image"
        );

        if ui::is_interactive() {
            self.build_tui(context_dir, extra_args).await
        } else {
            self.build_raw(context_dir, extra_args).await
        }
    }

    /// Build with JSON progress lines on stdout (for Hyperia integration)
    pub async fn build_json_progress(
        &self,
        context_dir: &Path,
        extra_args: std::collections::HashMap<String, String>,
    ) -> Result<()> {
        tracing::info!(
            version = env!("CARGO_PKG_VERSION"),
            dir = %context_dir.display(),
            image = %self.image,
            "building Docker image (json-progress)"
        );

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = self.runtime_binary.clone();
        let image = self.image.clone();
        let context_dir = context_dir.to_path_buf();

        let build_handle = tokio::spawn(async move {
            let (err, _lines) =
                run_build_cli(runtime, image, context_dir, extra_args, tx.clone()).await;
            if err.is_none() {
                let _ = tx.send(BuildEvent::Done);
            }
        });

        // Consume events and print JSON lines
        let start = std::time::Instant::now();
        let mut rx = rx;
        loop {
            match rx.recv().await {
                Some(BuildEvent::Step {
                    current,
                    total: t,
                    message,
                }) => {
                    let percent = if t > 0 { (current * 100) / t } else { 0 };
                    println!(
                        "{}",
                        serde_json::json!({
                            "event": "step",
                            "step": current,
                            "total": t,
                            "message": message,
                            "percent": percent,
                        })
                    );
                }
                Some(BuildEvent::Log(line)) => {
                    println!(
                        "{}",
                        serde_json::json!({
                            "event": "log",
                            "line": line,
                        })
                    );
                }
                Some(BuildEvent::Finalizing) => {
                    println!("{}", serde_json::json!({ "event": "finalizing" }));
                }
                Some(BuildEvent::Done) => {
                    println!(
                        "{}",
                        serde_json::json!({
                            "event": "done",
                            "elapsed_secs": start.elapsed().as_secs(),
                            "success": true,
                        })
                    );
                    break;
                }
                Some(BuildEvent::Error(msg)) => {
                    println!(
                        "{}",
                        serde_json::json!({
                            "event": "error",
                            "message": msg,
                        })
                    );
                    break;
                }
                None => break,
            }
        }

        let _ = build_handle.await;
        Ok(())
    }

    /// Build with ratatui progress display
    async fn build_tui(
        &self,
        context_dir: &Path,
        extra_args: std::collections::HashMap<String, String>,
    ) -> Result<()> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = self.runtime_binary.clone();
        let image = self.image.clone();
        let context_dir = context_dir.to_path_buf();

        // Build by shelling out to the runtime CLI; stream its output into the
        // TUI via the event channel.
        let build_handle = tokio::spawn(async move {
            let (build_error, log_lines) =
                run_build_cli(runtime, image, context_dir, extra_args, tx.clone()).await;
            if build_error.is_none() {
                let _ = tx.send(BuildEvent::Done);
            }
            (build_error, log_lines)
        });

        // Run TUI on the current task (owns the terminal)
        ui::run_build_progress(rx).await?;
        eprintln!("[nemesis8] Full build log: {}", ui::build_log_path().display());

        // Check build result
        let (build_error, log_lines) = build_handle.await.context("build task panicked")?;
        if let Some(err) = build_error {
            // Save full log to ~/.nemesis8/build.log for post-mortem debugging
            let log_path = dirs::home_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join(".nemesis8")
                .join("build.log");
            if let Ok(mut f) = std::fs::File::create(&log_path) {
                use std::io::Write;
                for line in &log_lines {
                    let _ = writeln!(f, "{line}");
                }
            }
            let msg = err.to_string();
            if is_docker_connectivity_error(&msg) {
                anyhow::bail!(
                    "Lost connection to Docker during build: {err}\n\n{}",
                    DOCKER_CONNECTIVITY_ADVICE
                );
            }
            // Clock skew shows up in the apt step's log lines, not the top error.
            let haystack = format!("{msg}\n{}", log_lines.join("\n"));
            if is_clock_skew_error(&haystack) {
                eprintln!("\nFull build log saved to: {}", log_path.display());
                anyhow::bail!("Build failed: container VM clock is behind.\n\n{CLOCK_SKEW_ADVICE}");
            }
            eprintln!("\nFull build log saved to: {}", log_path.display());
            anyhow::bail!("Docker build error: {err}");
        }

        tracing::info!(image = %self.image, "image built successfully");
        Ok(())
    }

    /// Build with output inherited to the terminal (piped / non-TTY contexts),
    /// by shelling out to the runtime CLI (`docker` / `podman` build).
    async fn build_raw(
        &self,
        context_dir: &Path,
        extra_args: std::collections::HashMap<String, String>,
    ) -> Result<()> {
        eprintln!("[nemesis8] Live build output follows. Installing tools can take several minutes; output may pause.");
        let ts = chrono::Utc::now().timestamp().to_string();
        let mut args = extra_args;
        args.insert("CACHE_BUST".to_string(), ts);
        // Runner markers (set by the Build handler), consumed here — NOT passed
        // as build-args: --no-cache forces a fully fresh rebuild, --pull re-fetches
        // the base image so a rebuilt nemesis8-base actually reaches the user.
        let no_cache = args.remove("__NO_CACHE__").is_some();
        let pull = args.remove("__PULL__").is_some();

        let mut cmd = tokio::process::Command::new(&self.runtime_binary);
        cmd.arg("build");
        if no_cache {
            cmd.arg("--no-cache");
        }
        if pull {
            cmd.arg("--pull");
        }
        cmd.arg("-t")
            .arg(&self.image)
            .arg("-f")
            .arg(context_dir.join("Dockerfile"));
        for (k, v) in &args {
            cmd.arg("--build-arg").arg(format!("{k}={v}"));
        }
        cmd.arg(context_dir);

        let status = cmd
            .status()
            .await
            .with_context(|| format!("running `{} build`", self.runtime_binary))?;
        if !status.success() {
            anyhow::bail!(
                "{} build exited with code {}",
                self.runtime_binary,
                status.code().unwrap_or(-1)
            );
        }
        tracing::info!(image = %self.image, "image built successfully");
        Ok(())
    }

    /// Run a one-shot prompt in a container
    pub async fn run(
        &self,
        config: &Config,
        prompt: &str,
        danger: bool,
        privileged: bool,
        model: Option<&str>,
        workspace: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<()> {
        let config = &self.with_ferricula_identities(config).await;
        let mut env = self.build_env(config, danger, model, session_id, workspace);
        // Name and Hyperia identity are chosen together (see pick_agent_name).
        let container_name = pick_agent_name(&mut env, &self.runtime_binary);
        // Agent id == container name == the agent_id label, matching run_capture
        // and giving in-container tools a stable way to address this agent.
        env.push(format!("NEMESIS8_AGENT_ID={container_name}"));
        // Each container writes its OWN telemetry file so concurrent appends
        // across containers can't interleave into corrupt lines on the shared
        // bind mount. Honoured by both the in-container monitor and nuts-files;
        // the gateway tails every `events.*.jsonl` in the dir.
        env.push(format!(
            "NEMESIS8_EVENTS_FILE=/opt/nemesis8/.monitor/events.{container_name}.jsonl"
        ));
        record_hyperia_token(&container_name, &env);

        let mut cmd = vec!["nemesis8-entry".to_string()];
        cmd.push("--prompt".to_string());
        cmd.push(prompt.to_string());
        if danger {
            cmd.push("--danger".to_string());
        }

        // Charon consumer-proxy sidecar (opt-in). When enabled, this brings up a
        // per-session internal network + `charon consumer` proxy; we then pin the
        // agent onto that network so it can reach only the proxy. No-op (None)
        // otherwise. Held to session end; torn down below (Drop backstops errors).
        let mut charon = crate::charon::CharonSidecar::maybe_start(
            &self.docker,
            &self.runtime_binary,
            &container_name,
            config,
        )
        .await?;

        let mut host_config =
            self.build_host_config(config, privileged, workspace, &container_name);
        if let Some(c) = &charon {
            host_config.network_mode = Some(c.network.clone());
            env.push(format!("NEMESIS8_CHARON_PROXY={}", c.endpoint()));
        }
        let model_label = model_label_from_env(&env).map(str::to_string);

        let container_config = ContainerConfig {
            image: Some(self.image.clone()),
            cmd: Some(cmd),
            env: Some(env),
            exposed_ports: exposed_ports_from(&host_config),
            host_config: Some(host_config),
            labels: Some(agent_labels(
                &config.provider.to_string(),
                &container_name,
                session_id,
                workspace,
                model_label.as_deref(),
            )),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            ..Default::default()
        };

        let create_opts = CreateContainerOptions {
            name: container_name.as_str(),
            platform: None,
        };

        let container = self
            .docker
            .create_container(Some(create_opts), container_config)
            .await
            .context("creating container")?;

        tracing::info!(id = %container.id, name = %container_name, "container created");

        // Spawn Ctrl-C watcher
        let docker_clone = self.docker.clone();
        let cid = container.id.clone();
        tokio::spawn(async move {
            tokio::signal::ctrl_c().await.ok();
            eprintln!("\nInterrupted — stopping container {}...", &cid[..12]);
            let stop_opts = bollard::container::StopContainerOptions { t: 5 };
            docker_clone
                .stop_container(&cid, Some(stop_opts))
                .await
                .ok();
        });

        // Attach BEFORE starting so we don't miss early output
        let attach_opts = AttachContainerOptions::<String> {
            stdout: Some(true),
            stderr: Some(true),
            stream: Some(true),
            ..Default::default()
        };
        let mut output = self
            .docker
            .attach_container(&container.id, Some(attach_opts))
            .await
            .context("attaching to container")?;

        // Now start the container
        self.docker
            .start_container(&container.id, None::<StartContainerOptions<String>>)
            .await
            .context("starting container")?;

        // Stream output
        let mut stdout = tokio::io::stdout();
        while let Some(Ok(log)) = output.output.next().await {
            match log {
                LogOutput::StdOut { message } | LogOutput::Console { message } => {
                    stdout.write_all(&message).await.ok();
                    stdout.flush().await.ok();
                }
                LogOutput::StdErr { message } => {
                    // Suppress known Codex internal session noise that isn't actionable
                    let s = String::from_utf8_lossy(&message);
                    if s.contains("failed to record rollout items") {
                        continue;
                    }
                    stdout.write_all(&message).await.ok();
                    stdout.flush().await.ok();
                }
                _ => {}
            }
        }

        // Wait for exit
        let mut wait_stream = self
            .docker
            .wait_container(&container.id, None::<WaitContainerOptions<String>>);

        let mut exit_code = 0i64;
        while let Some(result) = wait_stream.next().await {
            match result {
                Ok(response) => {
                    exit_code = response.status_code;
                }
                Err(e) => {
                    tracing::warn!("wait error: {e}");
                }
            }
        }

        // Clean up
        self.docker
            .remove_container(
                &container.id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
            .ok();

        // Tear down the charon sidecar + its network now that the agent is gone
        // (the network can only be removed once nothing is attached).
        if let Some(c) = &mut charon {
            c.teardown(&self.docker).await;
        }

        if exit_code != 0 {
            anyhow::bail!("container exited with code {exit_code}");
        }

        Ok(())
    }

    /// The Docker API client, for callers that discover containers without
    /// shelling out (Ferricula identity discovery).
    pub fn client(&self) -> &Docker {
        &self.docker
    }

    /// Ferricula identities (Docker label `ferricula.identity`) become MCP
    /// servers for this launch: their files land in the user MCP dirs the
    /// container reads, their names on `mcp_tools`, their token env on
    /// `env_imports`. Returns the config to launch with; unchanged when
    /// discovery is off or finds nothing.
    async fn with_ferricula_identities(&self, config: &Config) -> Config {
        let mut c = config.clone();
        if crate::ferricula::enabled(&c) {
            crate::ferricula::discover_and_apply(&self.docker, &crate::paths::data_home(), &mut c).await;
        }
        c
    }

    /// Run a one-shot prompt in a container and capture output as a String.
    /// Used by the gateway and scheduler for non-interactive execution.
    ///
    /// `extras` carries what a caller may add beyond the config: environment
    /// and labels for the container, a requested agent name, and a channel
    /// that learns the chosen name (or why none could be chosen) before the
    /// container exists — so an HTTP caller can answer with the agent id while
    /// the run continues in the background.
    pub async fn run_capture(
        &self,
        config: &Config,
        prompt: &str,
        danger: bool,
        model: Option<&str>,
        workspace: Option<&str>,
        session_id: Option<&str>,
        timeout_secs: u64,
        gateway_url: Option<&str>,
        auth_token: Option<&str>,
        extras: RunExtras,
    ) -> Result<String> {
        let mut extras = extras;
        let config = &self.with_ferricula_identities(config).await;
        let mut env = self.build_env(config, danger, model, session_id, workspace);
        // Name and Hyperia identity are chosen together (see pick_agent_name);
        // a requested identity is used as-is or the run fails, never redrawn.
        let container_name =
            match resolve_run_name(&mut env, &self.runtime_binary, extras.identity.as_deref()) {
                Ok(name) => name,
                Err(e) => {
                    if let Some(tx) = extras.named.take() {
                        let _ = tx.send(Err(e.clone()));
                    }
                    anyhow::bail!("{e}");
                }
            };
        if let Some(tx) = extras.named.take() {
            let _ = tx.send(Ok(container_name.clone()));
        }
        if let Some(url) = gateway_url {
            env.retain(|e| !e.starts_with("GATEWAY_URL="));
            env.push(format!("GATEWAY_URL={url}"));
        }
        if let Some(token) = auth_token {
            env.push(format!("NEMESIS8_AUTH_TOKEN={token}"));
        }
        // Agent id == container name == the agent_id label, so the entry
        // binary self-registers under the same id the registry discovers.
        env.push(format!("NEMESIS8_AGENT_ID={container_name}"));
        // Each container writes its OWN telemetry file so concurrent appends
        // across containers can't interleave into corrupt lines on the shared
        // bind mount. Honoured by both the in-container monitor and nuts-files;
        // the gateway tails every `events.*.jsonl` in the dir.
        env.push(format!(
            "NEMESIS8_EVENTS_FILE=/opt/nemesis8/.monitor/events.{container_name}.jsonl"
        ));
        record_hyperia_token(&container_name, &env);

        let mut cmd = vec!["nemesis8-entry".to_string()];
        cmd.push("--prompt".to_string());
        cmd.push(prompt.to_string());
        if danger {
            cmd.push("--danger".to_string());
        }

        // Charon consumer-proxy sidecar (opt-in) — see run() above. No-op when
        // disabled. Torn down after the run completes / times out.
        let mut charon = crate::charon::CharonSidecar::maybe_start(
            &self.docker,
            &self.runtime_binary,
            &container_name,
            config,
        )
        .await?;

        let mut host_config = self.build_host_config(config, false, workspace, &container_name);
        if let Some(c) = &charon {
            host_config.network_mode = Some(c.network.clone());
            env.push(format!("NEMESIS8_CHARON_PROXY={}", c.endpoint()));
        }
        let model_label = model_label_from_env(&env).map(str::to_string);

        // Caller-supplied env and labels go in last and never displace n8's
        // own (NEMESIS8_*, GATEWAY_URL, HYPERIA_*, the nemesis8.* labels).
        let skipped = merge_user_env(&mut env, &extras.env);
        if !skipped.is_empty() {
            eprintln!(
                "[nemesis8] run env: ignoring {} (set by n8 itself)",
                skipped.join(", ")
            );
        }
        let mut labels = agent_labels(
            &config.provider.to_string(),
            &container_name,
            session_id,
            workspace,
            model_label.as_deref(),
        );
        merge_user_labels(&mut labels, &extras.labels);

        let container_config = ContainerConfig {
            image: Some(self.image.clone()),
            cmd: Some(cmd),
            env: Some(env),
            exposed_ports: exposed_ports_from(&host_config),
            host_config: Some(host_config),
            labels: Some(labels),
            tty: Some(true),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            ..Default::default()
        };

        let create_opts = CreateContainerOptions {
            name: container_name.as_str(),
            platform: None,
        };

        let container = self
            .docker
            .create_container(Some(create_opts), container_config)
            .await
            .context("creating container")?;

        // Attach before starting
        let attach_opts = AttachContainerOptions::<String> {
            stdout: Some(true),
            stderr: Some(true),
            stream: Some(true),
            ..Default::default()
        };
        let mut output = self
            .docker
            .attach_container(&container.id, Some(attach_opts))
            .await
            .context("attaching to container")?;

        self.docker
            .start_container(&container.id, None::<StartContainerOptions<String>>)
            .await
            .context("starting container")?;

        // Capture output with timeout
        let mut captured = Vec::new();
        let collect = async {
            while let Some(Ok(log)) = output.output.next().await {
                match log {
                    LogOutput::StdOut { message } | LogOutput::Console { message } => {
                        captured.extend_from_slice(&message);
                    }
                    LogOutput::StdErr { message } => {
                        let s = String::from_utf8_lossy(&message);
                        if !s.contains("failed to record rollout items") {
                            captured.extend_from_slice(&message);
                        }
                    }
                    _ => {}
                }
            }
        };

        let timed_out = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), collect)
            .await
            .is_err();

        if timed_out {
            // Kill container on timeout
            let stop_opts = bollard::container::StopContainerOptions { t: 3 };
            self.docker
                .stop_container(&container.id, Some(stop_opts))
                .await
                .ok();
        }

        // Wait for exit
        let mut wait_stream = self
            .docker
            .wait_container(&container.id, None::<WaitContainerOptions<String>>);
        let mut exit_code = 0i64;
        while let Some(result) = wait_stream.next().await {
            if let Ok(response) = result {
                exit_code = response.status_code;
            }
        }

        // Clean up
        self.docker
            .remove_container(
                &container.id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
            .ok();

        // Tear down the charon sidecar + its network (agent is gone).
        if let Some(c) = &mut charon {
            c.teardown(&self.docker).await;
        }

        if timed_out {
            anyhow::bail!("container timed out after {timeout_secs}s");
        }

        let text = String::from_utf8_lossy(&captured).to_string();
        if exit_code != 0 {
            anyhow::bail!("container exited with code {exit_code}: {text}");
        }

        Ok(text)
    }

    /// Start an INTERACTIVE agent container detached — a TTY on PID 1 running
    /// `nemesis8-entry --interactive`, stdin open, nothing attached — and return
    /// its name. This is what a remote `n8 interactive` or the control room's
    /// "New session on <host>" asks a gateway for: the caller then attaches to
    /// the TTY over `GET /agents/{id}/pty?mode=attach`, exactly like a local
    /// `n8 attach`, so the agent's own terminal streams to wherever the user
    /// is. Closing that attach only detaches; the agent keeps running. When
    /// the agent exits, the entry's exit menu runs on this TTY and its answer
    /// lands in the exit-choices file for the gateway's PTY session to act on.
    ///
    /// Same identity, env, mounts and labels as a local interactive launch
    /// (`build_env` → `pick_agent_name` → `build_host_config`), through the
    /// engine API rather than the `docker` CLI. `session_id` resumes that
    /// provider session (what a remote "resume" is).
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_interactive(
        &self,
        config: &Config,
        danger: bool,
        model: Option<&str>,
        workspace: Option<&str>,
        session_id: Option<&str>,
        gateway_url: Option<&str>,
        auth_token: Option<&str>,
        extras: RunExtras,
    ) -> Result<String> {
        let mut extras = extras;
        if config.charon.as_ref().is_some_and(|c| c.enabled) {
            anyhow::bail!("charon sidecars are not supported for gateway-started interactive agents yet");
        }
        let config = &self.with_ferricula_identities(config).await;
        let mut env = self.build_env(config, danger, model, session_id, workspace);
        let container_name =
            match resolve_run_name(&mut env, &self.runtime_binary, extras.identity.as_deref()) {
                Ok(name) => name,
                Err(e) => {
                    if let Some(tx) = extras.named.take() {
                        let _ = tx.send(Err(e.clone()));
                    }
                    anyhow::bail!("{e}");
                }
            };
        if let Some(url) = gateway_url {
            env.retain(|e| !e.starts_with("GATEWAY_URL="));
            env.push(format!("GATEWAY_URL={url}"));
        }
        if let Some(token) = auth_token {
            env.push(format!("NEMESIS8_AUTH_TOKEN={token}"));
        }
        env.push(format!("NEMESIS8_AGENT_ID={container_name}"));
        // Each container writes its OWN telemetry file so concurrent appends
        // across containers can't interleave into corrupt lines on the shared
        // bind mount. Honoured by both the in-container monitor and nuts-files;
        // the gateway tails every `events.*.jsonl` in the dir.
        env.push(format!(
            "NEMESIS8_EVENTS_FILE=/opt/nemesis8/.monitor/events.{container_name}.jsonl"
        ));
        record_hyperia_token(&container_name, &env);
        let skipped = merge_user_env(&mut env, &extras.env);
        if !skipped.is_empty() {
            eprintln!("[nemesis8] run env: ignoring {} (set by n8 itself)", skipped.join(", "));
        }

        let mut cmd = vec!["nemesis8-entry".to_string(), "--interactive".to_string()];
        if danger {
            cmd.push("--danger".to_string());
        }
        let host_config = self.build_host_config(config, false, workspace, &container_name);
        let model_label = model_label_from_env(&env).map(str::to_string);
        let mut labels = agent_labels(
            &config.provider.to_string(),
            &container_name,
            session_id,
            workspace,
            model_label.as_deref(),
        );
        merge_user_labels(&mut labels, &extras.labels);
        // Same hostname as the gateway host, like the CLI launch: Gemini's
        // FileKeychain derives its key from hostname + username.
        let hostname = whoami::fallible::hostname().ok().filter(|h| !h.is_empty());
        let container_config = ContainerConfig {
            image: Some(self.image.clone()),
            cmd: Some(cmd),
            env: Some(env),
            hostname,
            exposed_ports: exposed_ports_from(&host_config),
            host_config: Some(host_config),
            labels: Some(labels),
            tty: Some(true),
            open_stdin: Some(true),
            stdin_once: Some(false),
            attach_stdin: Some(false),
            attach_stdout: Some(false),
            attach_stderr: Some(false),
            ..Default::default()
        };
        let create_opts = CreateContainerOptions {
            name: container_name.as_str(),
            platform: None,
        };
        let container = self
            .docker
            .create_container(Some(create_opts), container_config)
            .await
            .context("creating container")?;
        if let Err(e) = self
            .docker
            .start_container(&container.id, None::<StartContainerOptions<String>>)
            .await
        {
            let _ = self
                .docker
                .remove_container(
                    &container.id,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await;
            return Err(anyhow::anyhow!(e).context("starting container"));
        }
        if let Some(tx) = extras.named.take() {
            let _ = tx.send(Ok(container_name.clone()));
        }
        tracing::info!(id = %container.id, name = %container_name, "interactive container started (detached)");
        Ok(container_name)
    }

    /// Consume self, closing the bollard connection, and return login args
    /// for running `docker run -it` for the login flow.
    pub fn into_login_args(self, config: &Config) -> Result<Vec<String>> {
        let mut env = self.build_env(config, false, None, None, None);

        let codex_home = crate::paths::data_home();
        let codex_home_docker = to_docker_path(&codex_home.display().to_string());

        // Ensure the directory exists on host
        std::fs::create_dir_all(&codex_home).ok();

        // Everything provider-specific below comes from the provider's TOML —
        // no hardcoded per-provider login logic here.
        let registry = crate::provider_registry::ProviderRegistry::load();
        let def = registry.get(&config.provider.0).cloned();

        // Sync the provider's auth files from the host config dir into the
        // data-home volume (TOML hooks.auth_files_sync, e.g. gemini's OAuth
        // creds — its FileKeychain doesn't persist in containers, so the
        // host's copies are injected every launch). Always overwrite.
        if let Some(ref d) = def {
            let files = &d.provider.hooks.auth_files_sync;
            if !files.is_empty() {
                if let Some(home) = dirs::home_dir() {
                    let host_dir = home.join(&d.provider.config_dir.path);
                    let svc_dir = codex_home.join(&d.provider.config_dir.path);
                    std::fs::create_dir_all(&svc_dir).ok();
                    for file in files {
                        let src = host_dir.join(file);
                        let dst = svc_dir.join(file);
                        if src.is_file() && std::fs::copy(&src, &dst).is_ok() {
                            tracing::info!("synced {file} to container volume");
                        }
                    }
                }
            }
        }

        // Login command + env + callback ports from TOML [provider.login].
        let login = def
            .as_ref()
            .map(|d| d.provider.login.clone())
            .unwrap_or_default();
        for ev in &login.env_vars {
            env.push(ev.clone());
        }
        let login_cmd = login.command.clone().unwrap_or_else(|| {
            format!(
                r#"echo "[nemesis8] No login required for provider '{}'.""#,
                config.provider.0
            )
        });

        let mut args = vec![
            "run".to_string(),
            "-it".to_string(),
            "--rm".to_string(),
            format!("--network={DEFAULT_NETWORK}"),
        ];
        for entry in host_alias_entries(&self.runtime_binary) {
            args.push(format!("--add-host={entry}"));
        }
        args.push(format!("-v={codex_home_docker}:/opt/nemesis8:rw"));
        for p in &login.ports {
            args.push(format!("-p={p}"));
        }

        for e in &env {
            args.push(format!("-e={e}"));
        }

        args.push(self.image.clone());
        args.push("/bin/bash".to_string());
        args.push("-lc".to_string());
        args.push(login_cmd);

        // self is dropped here — bollard connection closed
        Ok(args)
    }

    // ── helpers ──

    pub fn build_env(
        &self,
        config: &Config,
        danger: bool,
        model: Option<&str>,
        session_id: Option<&str>,
        // The workspace(s) actually being MOUNTED (same value passed to
        // build_host_config; comma-joined when >1). NEMESIS8_WORKSPACE is
        // derived from THIS, not the host process cwd — see below. None on the
        // no-mount / gateway paths, which fall back to cwd.
        workspace: Option<&str>,
    ) -> Vec<String> {
        let mut env = config.container_env();

        // Tell the entry binary which provider to use
        env.push(format!("NEMESIS8_PROVIDER={}", config.provider));
        // Every session can reach the local control plane through Docker's host
        // alias. URL is derived from the resolved CLI `--port` (never a literal).
        // Registration and optional OAuth tunnels remain best-effort when the
        // gateway is not running.
        env.push(gateway_url_env(self.gateway_port));

        // Pass the resolved config as JSON so entry always has it
        if let Ok(json) = serde_json::to_string(config) {
            env.push(format!("NEMESIS8_CONFIG_JSON={json}"));
        }

        // Workspace subdir + host path the entry binary cd's into. Derive from
        // the MOUNTED workspace — NOT the host process cwd. build_host_config
        // mounts <workspace>:/workspace/<basename>; if NEMESIS8_WORKSPACE instead
        // used the cwd basename, a resume-with-switch (or --workspace) would
        // mount one dir but tell entry to cd into /workspace/<cwd-name>, which
        // was never mounted → the agent fails to spawn (ENOENT on a missing cwd).
        let primary_ws = workspace
            .and_then(|w| w.split(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|c| c.display().to_string())
            });
        if let Some(ws) = primary_ws {
            if let Some(name) = std::path::Path::new(&ws)
                .file_name()
                .and_then(|n| n.to_str())
            {
                env.push(format!("NEMESIS8_WORKSPACE=/workspace/{name}"));
            }
            env.push(format!("NEMESIS8_HOST_WORKSPACE={ws}"));
        }

        // Ensure container has proper terminal color support
        env.push("TERM=xterm-256color".to_string());

        // Forward API keys from host: the union of every registered provider's
        // [provider.api_keys] chain/target (so a new provider TOML automatically
        // gets its keys forwarded), plus generic integration vars.
        let mut keys: Vec<String> = [
            "SERPAPI_API_KEY",
            "ELEVENLABS_API_KEY",
            "TRANSCRIPTION_SERVICE_URL",
            // The `ask` binary MCP server reaches all three providers regardless
            // of which provider the session runs, so forward all of its keys.
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "HYPERIA_URL",
            // Hyperia per-pane auth token (skeleton key for the pane n8 was
            // launched from). Without it the in-container MCP shim hits the
            // sidecar unauthenticated → "No identity" 401 on privileged tools.
            "HYPERIA_AGENT_TOKEN",
            "HYPERIA_PANE",
            "FERRICULA_URL",
            // Gateway bearer token: entry's register/deregister and the bundled
            // provider plugins' REST calls need it once the gateway enforces auth
            // (NEMESIS8_AUTH_TOKEN set on the gateway process — or in the keychain,
            // which the gateway also reads). Gateway-spawned containers get it
            // explicitly (run_capture); CLI launches get it here.
            "NEMESIS8_AUTH_TOKEN",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let registry = crate::provider_registry::ProviderRegistry::load();
        for def in registry.all() {
            for k in def
                .provider
                .api_keys
                .chain
                .iter()
                .chain(def.provider.api_keys.target.iter())
            {
                if !k.is_empty() && !keys.contains(k) {
                    keys.push(k.clone());
                }
            }
            if let Some(env_name) = def
                .provider
                .local_models
                .as_ref()
                .and_then(|lm| lm.resolved_cloud_api_key_env())
            {
                let name = env_name.to_string();
                if !keys.contains(&name) {
                    keys.push(name);
                }
            }
        }
        // Socket-MCP registry: forward each server's bearer-token env so the
        // in-container config-gen can read the value for its Authorization
        // header (#72). Union across all servers (like the provider keys above);
        // only vars actually set on the host are forwarded by the loop below.
        let mcp_registry = crate::mcp_registry::McpRegistry::load();
        for def in mcp_registry.all() {
            if let Some(tok) = &def.server.bearer_token_env {
                if !tok.is_empty() && !keys.contains(tok) {
                    keys.push(tok.clone());
                }
            }
        }
        // Per-tool secret manifest: every secret an ENABLED tool declares (the
        // `# n8:secrets` header in `MCP/*.py`) joins the forward set, so enabling
        // a tool + `n8 secrets set <NAME>` is the whole setup — no manual
        // env_imports. Resolved keychain-first by the loop below, like the keys
        // above.
        for name in crate::mcp_secrets::all_for_enabled(&config.mcp_tools) {
            if !keys.contains(&name) {
                keys.push(name);
            }
        }
        for key in &keys {
            // Keychain-stored secret wins over an ambient host env var; fall through to
            // host env when the keychain has no entry (or no backend). Pushed AFTER
            // config.container_env() (the [env] table), and Docker's last `-e` wins, so
            // the effective precedence is keychain > host env > [env] table. (#52)
            let val = crate::secrets::get(key)
                .ok()
                .flatten()
                .or_else(|| std::env::var(key).ok());
            if let Some(val) = val {
                env.push(format!("{key}={val}"));
            }
        }

        // Warn on a REQUIRED enabled-tool secret that resolved to nothing, so a
        // missing token is visible at launch rather than a mystery failure inside
        // the agent. Optional secrets stay silent.
        for name in crate::mcp_secrets::required_for_enabled(&config.mcp_tools) {
            let have = env
                .iter()
                .any(|e| e.split_once('=').map(|(k, _)| k == name).unwrap_or(false));
            if !have {
                eprintln!(
                    "[nemesis8] warning: an enabled tool needs `{name}`, but it is set neither in \
                     the keychain nor this environment — not forwarded. Store it with \
                     `n8 secrets set {name}`."
                );
            }
        }

        // GitHub: forward the locally-logged-in token so the container's gh/git
        // can act as the host user (push, open PRs). Prefers an explicit
        // GH_TOKEN/GITHUB_TOKEN env, else pulls it from the host gh CLI — the
        // usual "I ran gh auth login locally" case. entry.rs runs
        // `gh auth setup-git` when this is present so plain `git push` works too.
        if let Some(tok) = resolve_github_token() {
            env.push(format!("GH_TOKEN={tok}"));
            env.push(format!("GITHUB_TOKEN={tok}"));
        }

        if danger {
            env.push("CODEX_UNSAFE_ALLOW_NO_SANDBOX=1".to_string());
            env.push("CODEX_DANGER_MODE=1".to_string());
        }

        if let Some(m) = model.map(sanitize_model).filter(|m| !m.is_empty()) {
            env.push(format!("NEMESIS8_MODEL={m}"));
            env.push(format!("CODEX_DEFAULT_MODEL={m}"));
        }

        if let Some(sid) = session_id {
            env.push(format!("CODEX_SESSION_ID={sid}"));
        }

        env.push("CODEX_UNSAFE_ALLOW_NO_SANDBOX=1".to_string());

        // Forward credentialed-model credentials (keychain > host env > [env])
        // and non-secret backend settings (host env > [env]) ONLY for the
        // selected provider, never globally across unrelated providers.
        if let Some(def) = registry.get(&config.provider.0) {
            let (cred_keys, setting_keys) = def.provider.credentialed_env_keys();
            for key in cred_keys {
                let val = crate::secrets::get(&key)
                    .ok()
                    .flatten()
                    .filter(|v| !v.trim().is_empty())
                    .or_else(|| std::env::var(&key).ok().filter(|v| !v.trim().is_empty()));
                if let Some(val) = val {
                    env.push(format!("{key}={val}"));
                }
            }
            for key in setting_keys {
                if let Some(val) = std::env::var(&key).ok().filter(|v| !v.trim().is_empty()) {
                    env.push(format!("{key}={val}"));
                }
            }
        }

        let host_reasoning_summaries = std::env::var("NEMESIS8_SESSION_REASONING_SUMMARIES").ok();
        Self::apply_reasoning_summary_env(&mut env, config, host_reasoning_summaries.as_deref());
        // when the provider declares a cloud catalog and cloud is enabled.
        if !crate::provider_def::ollama_cloud_disabled() {
            if let Some(def) = registry.get(&config.provider.0) {
                if let Some(lm) = &def.provider.local_models {
                    if lm.resolved_cloud_catalog_url().is_some() {
                        if let Some(env_name) = lm.resolved_cloud_models_env() {
                            let prefix = format!("{env_name}=");
                            if !env.iter().any(|e| e.starts_with(&prefix)) {
                                if let Ok(raw) = std::env::var(env_name) {
                                    let parsed = crate::provider_def::parse_cloud_models_env(&raw);
                                    if !parsed.is_empty() {
                                        env.push(format!("{env_name}={}", parsed.join(",")));
                                    }
                                } else {
                                    let base = crate::provider_def::daemon_base_url_for_spec(
                                        &def.provider,
                                        false,
                                    );
                                    if let Some(models) =
                                        crate::provider_def::resolve_host_cloud_models_for_launch(
                                            &def.provider,
                                            &base,
                                        )
                                    {
                                        if !models.is_empty() {
                                            env.push(format!("{env_name}={}", models.join(",")));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Set HOME so Codex finds auth.json in the persistent volume
        env.push("HOME=/opt/nemesis8".to_string());
        env.push("XDG_CONFIG_HOME=/opt/nemesis8".to_string());

        if let Some(def) = registry.get(&config.provider.0) {
            Self::apply_provider_state_isolation_env(&mut env, &def.provider);
        }

        env
    }

    /// Inject `config_dir.isolated_state_env` (e.g. `XDG_STATE_HOME=/var/lib/nemesis8/state`)
    /// unless the caller/workspace `[env]` already provided a non-empty value.
    ///
    /// Shipping note (`docs/RELEASING.md` Channel A host CLI vs Channel C image):
    /// setting `isolated_state_env` here isolates OpenCode's managed `service.json`
    /// per container even before `n8 build` refreshes the image (and exposes it to
    /// `docker exec`), while `isolated_config_env` (`OPENCODE_CONFIG_DIR`) is set by
    /// `nemesis8-entry` only after seeding `/var/lib/nemesis8/config/<path>` so a
    /// host-only update never points an older image's CLI at an empty directory.
    pub(crate) fn apply_provider_state_isolation_env(
        env: &mut Vec<String>,
        spec: &crate::provider_def::ProviderSpec,
    ) {
        let Some(state_env) = spec.config_dir.resolved_isolated_state_env() else {
            return;
        };
        let already_set = env.iter().any(|entry| {
            entry
                .split_once('=')
                .is_some_and(|(k, v)| k == state_env && !v.trim().is_empty())
        });
        if !already_set {
            env.push(format!(
                "{state_env}={}",
                crate::provider_def::CONTAINER_ISOLATED_STATE_HOME
            ));
        }
    }

    /// Forward host reasoning-summary opt-out (`export_reasoning_summaries = false`)
    /// unless an explicit `NEMESIS8_SESSION_REASONING_SUMMARIES` value already exists
    /// on the host environment or in `[env]`.
    pub(crate) fn apply_reasoning_summary_env(
        env: &mut Vec<String>,
        config: &Config,
        host_explicit: Option<&str>,
    ) {
        if let Some(explicit) = host_explicit.filter(|v| !v.trim().is_empty()) {
            env.push(format!("NEMESIS8_SESSION_REASONING_SUMMARIES={explicit}"));
        } else if config.export_reasoning_summaries == Some(false)
            && !env
                .iter()
                .any(|e| e.starts_with("NEMESIS8_SESSION_REASONING_SUMMARIES="))
        {
            env.push("NEMESIS8_SESSION_REASONING_SUMMARIES=0".to_string());
        }
    }

    pub fn build_host_config(
        &self,
        config: &Config,
        privileged: bool,
        workspace: Option<&str>,
        session_name: &str,
    ) -> HostConfig {
        let mut binds = config.docker_binds();

        // Per-session dedicated `/workspace` root. Without this, `/workspace`
        // (the parent of the named source mount) is ephemeral container fs, so
        // an agent that `cd ..`s out of the source dir and builds there leaves
        // artifacts we can't see and that vanish on exit. Mount a fresh host dir
        // named after the agent at `/workspace`; the source nests below at
        // `/workspace/<dirname>`. Docker mounts the shallower path first, so
        // bind order here doesn't matter.
        if let Some(base) = config.workspace_root_base() {
            let session_dir = base.join(session_name);
            // GC stale EMPTY `n8-*` mount-target dirs. They're created empty (so an
            // agent can `cd ..` into a sandbox) and otherwise pile up — dozens on a
            // busy box. Only remove ones that are EMPTY, NOT the dir we're about to
            // use, and untouched for >24h, so a live/recent session's mount is never
            // disturbed (empties are harmless clutter; this just keeps it tidy).
            if let Ok(entries) = std::fs::read_dir(&base) {
                let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
                for e in entries.flatten() {
                    let p = e.path();
                    if p == session_dir || !p.is_dir() {
                        continue;
                    }
                    if !e.file_name().to_string_lossy().starts_with("n8-") {
                        continue;
                    }
                    let empty = std::fs::read_dir(&p)
                        .map(|mut it| it.next().is_none())
                        .unwrap_or(false);
                    let stale = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .map(|t| t < cutoff)
                        .unwrap_or(false);
                    if empty && stale {
                        let _ = std::fs::remove_dir(&p);
                    }
                }
            }
            match std::fs::create_dir_all(&session_dir) {
                Ok(()) => binds.push(format!(
                    "{}:/workspace:rw",
                    to_docker_path(&session_dir.display().to_string())
                )),
                Err(e) => eprintln!(
                    "[nemesis8] warning: could not create workspace root {}: {e}",
                    session_dir.display()
                ),
            }
        }

        // Convert all config bind mounts to Docker-compatible paths
        binds = binds
            .into_iter()
            .map(|b| {
                // Split "host:container:mode" and convert host path
                let parts: Vec<&str> = b.splitn(3, ':').collect();
                if parts.len() >= 2 {
                    let host = to_docker_path(parts[0]);
                    let rest: Vec<&str> = parts[1..].to_vec();
                    format!("{host}:{}", rest.join(":"))
                } else {
                    b
                }
            })
            .collect();

        // Workspace mount — mount at /workspace/<dirname>
        if let Some(ws_list) = workspace {
            for ws in ws_list.split(',') {
                let ws = ws.trim();
                if ws.is_empty() {
                    continue;
                }
                let docker_ws = to_docker_path(ws);
                let dirname = std::path::Path::new(ws)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("workspace");
                binds.push(format!("{docker_ws}:/workspace/{dirname}:rw"));
            }
        }

        // Data-home volume (persistent across runs) — container HOME
        let data_home = crate::paths::data_home();

        binds.push(format!(
            "{}:/opt/nemesis8:rw",
            to_docker_path(&data_home.display().to_string())
        ));

        // Hyperia drops paste-screenshots into ~/.hyperia/assets on the host.
        // Mount them read-only at /host/paste so the agent can read them via
        // `llm -a /host/paste/<id>.png` — the renderer's pathTranslate
        // rewrites the host path into this namespace on paste. Skip silently
        // if Hyperia isn't installed (no such dir).
        if let Some(home) = dirs::home_dir() {
            let assets = home.join(".hyperia").join("assets");
            if assets.is_dir() {
                binds.push(format!(
                    "{}:/host/paste:ro",
                    to_docker_path(&assets.display().to_string())
                ));
            }
        }

        #[allow(unused_mut)]
        let mut extra_hosts = host_alias_entries(&self.runtime_binary);

        // Windows Docker Desktop usually handles this automatically,
        // but we add it explicitly for Linux Docker. DOCKER ONLY: 172.17.0.1
        // is docker0's bridge IP — podman's default bridge is 10.88.0.1, so on
        // podman this line would inject a wrong /etc/hosts entry that can
        // shadow the correct host-gateway mapping above.
        #[cfg(target_os = "linux")]
        if self.runtime_binary == "docker" {
            extra_hosts.push("host.docker.internal:172.17.0.1".to_string());
        }

        // Publish configured ports so servers an agent starts inside the
        // container (dev server on :3000, etc.) are reachable from the host.
        // Specs: "3000" | "8080:80" | "0.0.0.0:8080:80". Host binding defaults
        // to 127.0.0.1 — reachable from this machine but not the LAN — unless
        // an explicit ip is given.
        let port_bindings = if config.ports.is_empty() {
            None
        } else {
            let mut map = std::collections::HashMap::new();
            for spec in &config.ports {
                let parts: Vec<&str> = spec.split(':').map(str::trim).collect();
                let (ip, host, cont) = match parts.as_slice() {
                    [p] => ("127.0.0.1", *p, *p),
                    [h, c] => ("127.0.0.1", *h, *c),
                    [i, h, c] => (*i, *h, *c),
                    _ => {
                        tracing::warn!(spec = %spec, "ignoring malformed ports entry");
                        continue;
                    }
                };
                if host.is_empty() || cont.is_empty() {
                    tracing::warn!(spec = %spec, "ignoring malformed ports entry");
                    continue;
                }
                map.insert(
                    format!("{cont}/tcp"),
                    Some(vec![bollard::models::PortBinding {
                        host_ip: Some(ip.to_string()),
                        host_port: Some(host.to_string()),
                    }]),
                );
            }
            if map.is_empty() { None } else { Some(map) }
        };

        // GPU passthrough (docker --gpus all): request all NVIDIA GPUs with the
        // "gpu" capability. self.gpu is set true only after confirming the image
        // was built with GPU support, so this never lands on a CPU image.
        let device_requests = if self.gpu {
            Some(vec![bollard::models::DeviceRequest {
                driver: Some("nvidia".to_string()),
                count: Some(-1),
                capabilities: Some(vec![vec!["gpu".to_string()]]),
                ..Default::default()
            }])
        } else {
            None
        };

        HostConfig {
            binds: Some(binds),
            network_mode: Some(DEFAULT_NETWORK.to_string()),
            privileged: Some(privileged),
            extra_hosts: Some(extra_hosts),
            port_bindings,
            device_requests,
            ..Default::default()
        }
    }

    /// Whether the configured image was built with GPU support (carries the
    /// `nemesis8.gpu=true` label from `n8 build --gpu`). Used to decide between
    /// real `--gpus` passthrough and a warn-and-run-CPU fallback.
    pub async fn image_has_gpu(&self) -> bool {
        self.docker
            .inspect_image(&self.image)
            .await
            .ok()
            .and_then(|img| img.config)
            .and_then(|c| c.labels)
            .and_then(|l| l.get(LABEL_GPU).cloned())
            .map(|v| v == "true")
            .unwrap_or(false)
    }
}

/// Run `docker/podman run -it` with the given args.
/// This is a free function (no bollard connection) so the socket is not
/// held open during the subprocess — which caused hangs on Windows.
pub fn run_it(args: &[String], runtime: &str) -> Result<i32> {
    let _term = TermGuard::new();
    let status = std::process::Command::new(runtime)
        .args(args)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status()
        .context("failed to run container runtime")?;

    Ok(status.code().unwrap_or(1))
}

/// Start a DETACHED, persistent agent container (`run_args` must include `-d` and
/// a `--name=<name>`), then attach this terminal to it. The container outlives the
/// terminal, so if Hyperia / the terminal crashes mid-session, the agent keeps
/// running with its conversation intact — re-attach with `n8 attach <name>` or
/// resume it. On a CLEAN exit (the agent quit → container stopped) the husk is
/// removed (the `--rm` we deliberately dropped); if it's still running when attach
/// returns (terminal detached or died), it's LEFT for re-attach. Returns the
/// attach exit code.
/// Record which Hyperia pane is CURRENTLY hosting `container_name`, on the
/// shared data home where the container reads it back at
/// `/opt/nemesis8/.n8/panes/$NEMESIS8_AGENT_ID`.
///
/// Containers outlive panes by design (detached spawn; an attach is a view),
/// so any pane identity captured at container birth goes stale the moment the
/// pane dies and the container is re-attached elsewhere — observed live: an
/// agent kept advertising its dead birth-pane ("Silky Raven") as its reply
/// address while actually being displayed in a new one. Env vars can't be
/// updated in a running container, which is exactly how that staleness
/// happens — hence a FILE, rewritten on every spawn AND every attach, paired
/// with the BASE guardrail telling agents to re-read it before advertising.
/// Empty file = "you have no pane" (n8 launched outside Hyperia).
pub fn record_hyperia_host_pane(container_name: &str) {
    record_hyperia_host_pane_at(&crate::paths::data_home(), container_name, None);
}

/// Token-only record for the gateway's bollard spawns (no pane to bind): the
/// CONTAINER's own Hyperia token, i.e. the post-individualization value in
/// its env, so the in-container shim — which reads
/// `/opt/nemesis8/.n8/tokens/$NEMESIS8_AGENT_ID` before every call —
/// presents this agent's identity.
pub fn record_hyperia_token(container_name: &str, env: &[String]) {
    if let Some(tok) = hyperia_token_from_env(env) {
        record_hyperia_token_at(&crate::paths::data_home(), container_name, &tok);
    }
}

/// `HYPERIA_AGENT_TOKEN=…` from a container env list (`K=V` entries).
fn hyperia_token_from_env(env: &[String]) -> Option<String> {
    env.iter()
        .find_map(|e| e.strip_prefix("HYPERIA_AGENT_TOKEN="))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// Same, from `docker run` args (`-e=K=V`, `--env=K=V`, or `-e K=V`).
fn hyperia_token_from_run_args(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let kv = if let Some(kv) = a.strip_prefix("-e=").or_else(|| a.strip_prefix("--env=")) {
            Some(kv)
        } else if a == "-e" || a == "--env" {
            i += 1;
            args.get(i).map(String::as_str)
        } else {
            None
        };
        if let Some(t) = kv.and_then(|kv| kv.strip_prefix("HYPERIA_AGENT_TOKEN=")) {
            let t = t.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
        i += 1;
    }
    None
}

fn record_hyperia_host_pane_at(
    data_home: &std::path::Path,
    container_name: &str,
    token: Option<&str>,
) {
    let dir = data_home.join(".n8").join("panes");
    if std::fs::create_dir_all(&dir).is_err() {
        return; // best-effort: never block a launch/attach over display metadata
    }
    let pane = std::env::var("HYPERIA_PANE").unwrap_or_default();
    let _ = std::fs::write(dir.join(container_name), pane.trim());

    // Token file (Hyperia-side ask, 2026-08-19): env is frozen at container
    // creation, so an identity minted/rotated AFTER launch can only reach a
    // running container through a file; the in-container shim reads
    // /opt/nemesis8/.n8/tokens/$NEMESIS8_AGENT_ID before every call.
    //
    // It must hold the CONTAINER's token. This host process's own
    // HYPERIA_AGENT_TOKEN is the launching PANE's identity (Hyperia exports
    // the pane token under that name), and writing it here made every
    // container launched from a pane wear that pane's identity once the shim
    // preferred the file (found 2026-09-23). Launch passes the container's
    // env value; attach/rebind passes None and leaves the file alone.
    if let Some(tok) = token {
        record_hyperia_token_at(data_home, container_name, tok);
    }
}

fn record_hyperia_token_at(data_home: &std::path::Path, container_name: &str, token: &str) {
    let tdir = data_home.join(".n8").join("tokens");
    if std::fs::create_dir_all(&tdir).is_ok() {
        let _ = std::fs::write(tdir.join(container_name), token.trim());
    }
}

pub fn spawn_detached_and_attach(run_args: &[String], name: &str, runtime: &str) -> Result<i32> {
    use std::process::{Command, Stdio};

    // 1. Spawn detached. Capture stdout so the container id doesn't print over the
    //    TUI; surface stderr on failure.
    let out = Command::new(runtime)
        .args(run_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("spawning detached agent container")?;
    if !out.status.success() {
        anyhow::bail!(
            "failed to start agent container: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    // Pane binding for THIS pane, token file from the container's OWN launch
    // env (post-individualization) — never this shell's pane token. Written
    // only now that the container exists: when two panes drew the same name
    // 13 s apart (2026-09-25), the second launch wrote ITS pane and token over
    // the first container's files and then failed on the name conflict,
    // leaving that container's shim presenting a foreign pane token.
    record_hyperia_host_pane_at(
        &crate::paths::data_home(),
        name,
        hyperia_token_from_run_args(run_args).as_deref(),
    );

    // 2. Attach our terminal. --sig-proxy=false so a dying terminal (SIGHUP) can't
    //    signal the container; --detach-keys for explicit detach. TermGuard restores
    //    cooked mode if the attach dies abnormally.
    let code = {
        let _term = TermGuard::new();
        Command::new(runtime)
            .args(["attach", "--sig-proxy=false", "--detach-keys=ctrl-^", name])
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .context("attaching to agent container")?
            .code()
            .unwrap_or(1)
    };

    // 3. Let a clean exit settle, then decide: container gone → remove the husk;
    //    still running → the terminal detached/crashed, LEAVE it for re-attach.
    std::thread::sleep(std::time::Duration::from_millis(800));
    let running = Command::new(runtime)
        .args(["inspect", "-f", "{{.State.Running}}", name])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
        .unwrap_or(false);
    if running {
        eprintln!(
            "[nemesis8] terminal detached — agent '{name}' is still running (session safe). \
             Re-attach: n8 attach {name}   ·   stop it: n8 agents kill {name}"
        );
        return Ok(code);
    }
    // The entry asked "(R)emove, (S)top, or (D)etach?" on the agent's TTY and
    // recorded the answer for us; it owns the menu, we own `docker rm`. No file
    // (an older image, or a crash) → the legacy behaviour: remove the husk.
    use crate::exit_choice::{resume_hint, take_choice, ExitChoice};
    match take_choice(&crate::paths::data_home(), name) {
        Some((ExitChoice::Stop, sid)) => {
            eprintln!(
                "[nemesis8] Container '{name}' stopped and kept in Docker.\n\
                 [nemesis8]   start it again:      n8 attach {name}\n\
                 [nemesis8]   resume the session:  {}",
                resume_hint(sid.as_deref())
            );
        }
        Some((ExitChoice::Remove, sid)) | Some((ExitChoice::Detach, sid)) => {
            // Detach can't reach here (the container would still be running);
            // treat a stray one like Remove rather than leave a husk behind.
            let _ = Command::new(runtime).args(["rm", "-f", name]).output();
            eprintln!(
                "[nemesis8] Container removed from Docker. To resume this session: {}",
                resume_hint(sid.as_deref())
            );
        }
        None => {
            let _ = Command::new(runtime).args(["rm", "-f", name]).output();
        }
    }
    Ok(code)
}

/// Spawn a DETACHED container and return immediately — no terminal attach. For
/// backend servers (`n8 --provider <p> serve-backend`) that run headless in the
/// background, unlike `spawn_detached_and_attach` which then attaches the
/// caller's terminal. `run_args` must include `-d`. Runtime-agnostic (docker or
/// podman via `runtime`).
pub fn spawn_detached(run_args: &[String], runtime: &str) -> Result<()> {
    use std::process::{Command, Stdio};
    let out = Command::new(runtime)
        .args(run_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("spawning detached backend container")?;
    if !out.status.success() {
        anyhow::bail!(
            "failed to start backend container: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Restores the console to its pre-`docker` cooked mode when dropped.
///
/// `docker run -it` / `docker attach` put the host TTY into raw mode and are
/// supposed to restore it on exit — but on an ABNORMAL exit (broken daemon
/// connection when the host sleeps / Docker Desktop's VM restarts) that restore
/// is skipped, leaving the parent shell in raw mode: no echo, no line editing,
/// keystrokes split between the dead attach and the shell ("half-attached").
/// n8 never managed the TTY itself, so nothing reset it. This guard does:
/// it seeds crossterm's saved original mode with the current cooked state before
/// the child runs, then reapplies it on drop regardless of how docker exited.
pub struct TermGuard {
    active: bool,
}

impl TermGuard {
    pub fn new() -> Self {
        use std::io::IsTerminal;
        // Only meddle with the console when stdin is an actual terminal — piped
        // / non-interactive callers (gateway, CI) must be left alone.
        if !std::io::stdin().is_terminal() {
            return TermGuard { active: false };
        }
        // enable→disable captures the current (cooked) mode into crossterm's
        // process-global "original", leaving the terminal cooked, so the Drop
        // restore has the correct state to reapply even though docker — not us —
        // is what flips it to raw.
        let _ = crossterm::terminal::enable_raw_mode();
        let _ = crossterm::terminal::disable_raw_mode();
        TermGuard { active: true }
    }
}

impl Default for TermGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        if self.active {
            // Force the console back to the captured cooked mode. Idempotent on
            // a clean exit (docker already restored it); the real win is the
            // abnormal-exit path where docker left it raw.
            let _ = crossterm::terminal::disable_raw_mode();
            let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
        }
    }
}

/// Outcome of claiming a container's Hyperia identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityClaim {
    /// A fresh `hyp_agent_…` token was minted for `nemesis8/<agent_id>`.
    Minted,
    /// The name was already registered and its credential was in this host's
    /// per-container token file: same name, same identity, as intended.
    Reused,
    /// No HYPERIA_AGENT_TOKEN in the env at all (Hyperia not integrated).
    HyperiaOff,
    /// The sidecar didn't answer (Hyperia not running). `env` keeps its token.
    Unreachable,
    /// The name is registered in Hyperia and this host holds no credential for
    /// it. `env` is unchanged; the caller should choose another name.
    NameTaken,
    /// The sidecar answered with neither a token nor a known error.
    Failed(String),
}

/// Give this container its OWN persistent Hyperia identity, `nemesis8/<agent_id>`,
/// replacing the pane-level token that `build_env` forwarded in `env`.
///
/// Why per-agent: a shared token collapses every agent onto one identity —
/// their sends are indistinguishable and a grant to one lands on all (#104).
///
/// Hyperia keeps identity names forever and, since a7ff1005, re-issues an
/// existing identity's token only to a caller presenting its credential. So a
/// registered name is either an earlier container of the same name — its
/// credential is in `.n8/tokens/<agent_id>` on this host and is reused — or a
/// name this host cannot claim, which the caller must not launch under. The old
/// code kept the pane token silently in that case: 26 of 262 token files on one
/// host held pane tokens from it, and containers spoke to Hyperia as the pane
/// that launched them.
pub fn claim_hyperia_identity(env: &mut Vec<String>, agent_id: &str) -> IdentityClaim {
    claim_hyperia_identity_with(
        env,
        agent_id,
        &crate::paths::data_home(),
        crate::hyperia::mint_agent_token,
        crate::hyperia::verify_agent_token,
    )
}

fn claim_hyperia_identity_with(
    env: &mut Vec<String>,
    agent_id: &str,
    data_home: &std::path::Path,
    mint: impl FnOnce(&str, Option<&str>) -> Result<String, crate::hyperia::MintError>,
    verify: impl FnOnce(&str, &str) -> crate::hyperia::TokenVerify,
) -> IdentityClaim {
    let Some(current) = hyperia_token_from_env(env) else {
        return IdentityClaim::HyperiaOff;
    };
    let identity = crate::hyperia::agent_identity_name(None, agent_id);
    match mint(&identity, Some(&current)) {
        Ok(tok) => {
            set_hyperia_token(env, &tok);
            IdentityClaim::Minted
        }
        Err(crate::hyperia::MintError::NameTaken) => {
            match stored_agent_token_at(data_home, agent_id) {
                Some(tok) => match verify(&tok, &identity) {
                    crate::hyperia::TokenVerify::Matches => {
                        set_hyperia_token(env, &tok);
                        IdentityClaim::Reused
                    }
                    crate::hyperia::TokenVerify::Mismatch(actual) => {
                        let actual_desc = actual.as_deref().unwrap_or("revoked/unknown");
                        eprintln!(
                            "[nemesis8] removing stale Hyperia token for {agent_id} \
                             (belongs to {actual_desc}, expected {identity})"
                        );
                        let _ = std::fs::remove_file(
                            data_home.join(".n8").join("tokens").join(agent_id),
                        );
                        IdentityClaim::NameTaken
                    }
                    crate::hyperia::TokenVerify::Unreachable => {
                        // Do not blindly reuse an unverified token (and do not
                        // delete the file on a transient verification error).
                        IdentityClaim::NameTaken
                    }
                },
                None => IdentityClaim::NameTaken,
            }
        }
        Err(crate::hyperia::MintError::Unreachable) => IdentityClaim::Unreachable,
        Err(crate::hyperia::MintError::Other(e)) => IdentityClaim::Failed(e),
    }
}

fn set_hyperia_token(env: &mut Vec<String>, tok: &str) {
    env.retain(|e| !e.starts_with("HYPERIA_AGENT_TOKEN="));
    env.push(format!("HYPERIA_AGENT_TOKEN={tok}"));
}

/// This host's stored credential for `nemesis8/<agent_id>`: the per-container
/// token file, but only when it holds an agent token. A pane token there is
/// the old silent fallback, not a credential for that identity.
fn stored_agent_token_at(data_home: &std::path::Path, agent_id: &str) -> Option<String> {
    let path = data_home.join(".n8").join("tokens").join(agent_id);
    let tok = std::fs::read_to_string(path).ok()?;
    let tok = tok.trim();
    tok.starts_with("hyp_agent_").then(|| tok.to_string())
}

/// Extra inputs for a headless run (`run_capture`) beyond the config.
#[derive(Default)]
pub struct RunExtras {
    /// Environment added to the container. n8's own variables win on a clash.
    pub env: std::collections::BTreeMap<String, String>,
    /// Docker labels added to the container. `nemesis8.*` keys are n8's.
    pub labels: std::collections::BTreeMap<String, String>,
    /// Requested agent name: container name, agent id and Hyperia identity
    /// `nemesis8/<name>` in one. `None` draws a fun name.
    pub identity: Option<String>,
    /// Receives the chosen name (or why none could be chosen) before the
    /// container is created.
    pub named: Option<tokio::sync::oneshot::Sender<Result<String, NameError>>>,
}

/// Why a requested agent name could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameError {
    /// A container or a Hyperia identity already holds the name.
    Taken(String),
    /// The Hyperia identity mint answered with an error.
    Claim(String),
}

impl std::fmt::Display for NameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NameError::Taken(m) | NameError::Claim(m) => f.write_str(m),
        }
    }
}

/// The run's container name: a requested identity, checked and claimed as-is
/// (the caller asked for THAT name — a collision is an error, not a redraw),
/// or a drawn name via `pick_agent_name`.
fn resolve_run_name(env: &mut Vec<String>, runtime: &str, identity: Option<&str>) -> Result<String, NameError> {
    match identity {
        None => Ok(pick_agent_name(env, runtime)),
        Some(name) => {
            requested_name_outcome(name, container_name_taken(runtime, name), || {
                claim_hyperia_identity(env, name)
            })?;
            Ok(name.to_string())
        }
    }
}

/// The decision behind `resolve_run_name` for a requested name, with the
/// runtime and sidecar lookups injected.
fn requested_name_outcome(
    name: &str,
    taken_by_container: bool,
    claim: impl FnOnce() -> IdentityClaim,
) -> Result<(), NameError> {
    if taken_by_container {
        return Err(NameError::Taken(format!(
            "agent name '{name}' is already held by an existing container (running or exited)"
        )));
    }
    match claim() {
        IdentityClaim::Minted
        | IdentityClaim::Reused
        | IdentityClaim::HyperiaOff
        | IdentityClaim::Unreachable => Ok(()),
        IdentityClaim::NameTaken => Err(NameError::Taken(format!(
            "Hyperia identity nemesis8/{name} is already registered and its credential is not on this host"
        ))),
        IdentityClaim::Failed(e) => Err(NameError::Claim(format!(
            "the Hyperia identity mint for nemesis8/{name} failed: {e}"
        ))),
    }
}

/// Append caller env to a `K=V` list without displacing keys already present.
/// Returns the keys that were skipped.
pub fn merge_user_env(env: &mut Vec<String>, user: &std::collections::BTreeMap<String, String>) -> Vec<String> {
    let mut skipped = Vec::new();
    for (k, v) in user {
        let present = env
            .iter()
            .any(|e| e.split_once('=').map(|(key, _)| key == k).unwrap_or(e == k));
        if present {
            skipped.push(k.clone());
        } else {
            env.push(format!("{k}={v}"));
        }
    }
    skipped
}

/// Add caller labels without displacing n8's own.
pub fn merge_user_labels(
    labels: &mut std::collections::HashMap<String, String>,
    user: &std::collections::BTreeMap<String, String>,
) {
    for (k, v) in user {
        labels.entry(k.clone()).or_insert_with(|| v.clone());
    }
}

/// How many names `pick_agent_name` draws before giving up.
const NAME_TRIES: usize = 12;

/// Choose the container name for a new agent and claim its Hyperia identity in
/// one step, so the two never disagree. `fun_name()` draws from 2,304 names:
///
/// - A name some existing container (running OR exited) already holds is
///   skipped — `docker run --name` refuses it outright, and four panes
///   launched in one burst drew the same name twice 13 s apart (2026-09-25:
///   `Conflict. The container name "/n8-minty-urchin" is already in use`).
/// - Hyperia keeps every identity name ever registered, so a fresh draw also
///   collides with an old identity more and more often (about 12 % per launch
///   with 280 registered). One whose credential this host still holds is
///   reused; one it cannot claim is skipped and another name drawn.
///
/// When Hyperia is off or unreachable the first free name stands and `env`
/// keeps the token it had.
pub fn pick_agent_name(env: &mut Vec<String>, runtime: &str) -> String {
    choose_agent_name(
        crate::names::fun_name,
        |name| container_name_taken(runtime, name),
        |name| claim_hyperia_identity(env, name),
    )
}

/// Does any container (running or exited) already hold `name`? Asked of the
/// runtime directly so the answer is what `docker run --name` will see.
fn container_name_taken(runtime: &str, name: &str) -> bool {
    std::process::Command::new(runtime)
        .args(["inspect", "-f", "{{.Id}}", name])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The naming loop behind `pick_agent_name`, with its side effects injected so
/// it can be tested without a runtime or a sidecar.
fn choose_agent_name(
    mut draw: impl FnMut() -> String,
    mut taken: impl FnMut(&str) -> bool,
    mut claim: impl FnMut(&str) -> IdentityClaim,
) -> String {
    let mut name = draw();
    for attempt in 1..=NAME_TRIES {
        if taken(&name) {
            if attempt < NAME_TRIES {
                name = draw();
                continue;
            }
            eprintln!("[nemesis8] warning: {NAME_TRIES} names in a row are held by existing containers; launching as {name} anyway");
            return name;
        }
        match claim(&name) {
            IdentityClaim::Minted
            | IdentityClaim::Reused
            | IdentityClaim::HyperiaOff
            | IdentityClaim::Unreachable => return name,
            IdentityClaim::Failed(e) => {
                warn_pane_fallback(&name, &format!("the Hyperia identity mint failed ({e})"));
                return name;
            }
            IdentityClaim::NameTaken if attempt < NAME_TRIES => {
                eprintln!(
                    "[nemesis8] Hyperia identity nemesis8/{name} is already registered and its \
                     credential isn't on this host; drawing another name"
                );
                name = draw();
            }
            IdentityClaim::NameTaken => {
                warn_pane_fallback(&name, &format!("{NAME_TRIES} names in a row were already registered"));
                return name;
            }
        }
    }
    name
}

/// Fixed-name variant for launch paths that chose their name for other reasons
/// (`serve-backend` re-rolls against exited containers): claim the identity
/// and, when that is impossible, say so plainly instead of silently launching
/// under the pane's identity.
pub fn ensure_hyperia_identity(env: &mut Vec<String>, agent_id: &str) {
    match claim_hyperia_identity(env, agent_id) {
        IdentityClaim::NameTaken => warn_pane_fallback(
            agent_id,
            "its Hyperia identity is already registered and the credential isn't on this host",
        ),
        IdentityClaim::Failed(e) => {
            warn_pane_fallback(agent_id, &format!("the Hyperia identity mint failed ({e})"))
        }
        _ => {}
    }
}

fn warn_pane_fallback(agent_id: &str, why: &str) {
    eprintln!(
        "[nemesis8] warning: {agent_id} will speak to Hyperia as this shell's PANE, not as its own \
         agent: {why}. Its messages will look like they came from this pane."
    );
}

#[cfg(test)]
mod identity_claim_tests {
    use super::{choose_agent_name, stored_agent_token_at, IdentityClaim, NAME_TRIES};

    fn drawer(names: &'static [&'static str]) -> impl FnMut() -> String {
        let mut i = 0;
        move || {
            let n = names[i.min(names.len() - 1)].to_string();
            i += 1;
            n
        }
    }

    fn free(_: &str) -> bool {
        false
    }

    #[test]
    fn taken_names_are_skipped_until_one_can_be_claimed() {
        let mut asked = Vec::new();
        let name = choose_agent_name(drawer(&["n8-a", "n8-b", "n8-c", "n8-d"]), free, |n| {
            asked.push(n.to_string());
            match n {
                "n8-a" | "n8-b" => IdentityClaim::NameTaken,
                "n8-c" => IdentityClaim::Reused,
                _ => IdentityClaim::Minted,
            }
        });
        assert_eq!(name, "n8-c");
        assert_eq!(asked, vec!["n8-a", "n8-b", "n8-c"]);
    }

    #[test]
    fn names_held_by_existing_containers_are_never_used() {
        // The 2026-09-25 burst: a sibling pane's container already holds the
        // first draw. It must be skipped BEFORE any identity is claimed for it.
        let mut claimed = Vec::new();
        let name = choose_agent_name(
            drawer(&["n8-minty-urchin", "n8-bold-lemur"]),
            |n| n == "n8-minty-urchin",
            |n| {
                claimed.push(n.to_string());
                IdentityClaim::Minted
            },
        );
        assert_eq!(name, "n8-bold-lemur");
        assert_eq!(claimed, vec!["n8-bold-lemur"]);
    }

    #[test]
    fn first_name_stands_when_hyperia_is_off_or_unreachable() {
        assert_eq!(choose_agent_name(drawer(&["n8-x", "n8-y"]), free, |_| IdentityClaim::HyperiaOff), "n8-x");
        assert_eq!(choose_agent_name(drawer(&["n8-x", "n8-y"]), free, |_| IdentityClaim::Unreachable), "n8-x");
        assert_eq!(choose_agent_name(drawer(&["n8-x", "n8-y"]), free, |_| IdentityClaim::Minted), "n8-x");
        assert_eq!(
            choose_agent_name(drawer(&["n8-x", "n8-y"]), free, |_| IdentityClaim::Failed("boom".into())),
            "n8-x"
        );
    }

    #[test]
    fn gives_up_after_the_bounded_number_of_taken_names() {
        let mut n = 0;
        let name = choose_agent_name(
            || {
                n += 1;
                format!("n8-{n}")
            },
            free,
            |_| IdentityClaim::NameTaken,
        );
        assert_eq!(name, format!("n8-{NAME_TRIES}"));
    }

    #[test]
    fn stored_credential_counts_only_when_it_is_an_agent_token() {
        let dir = std::env::temp_dir().join("n8-stored-token-test");
        let _ = std::fs::remove_dir_all(&dir);
        let tokens = dir.join(".n8").join("tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        std::fs::write(tokens.join("n8-agent"), "hyp_agent_abc\n").unwrap();
        std::fs::write(tokens.join("n8-pane"), "hyp_pane_xyz").unwrap();
        std::fs::write(tokens.join("n8-empty"), "").unwrap();
        assert_eq!(stored_agent_token_at(&dir, "n8-agent"), Some("hyp_agent_abc".to_string()));
        assert_eq!(stored_agent_token_at(&dir, "n8-pane"), None);
        assert_eq!(stored_agent_token_at(&dir, "n8-empty"), None);
        assert_eq!(stored_agent_token_at(&dir, "n8-missing"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poisoned_token_belonging_to_foreign_identity_is_deleted_and_redrawn() {
        use super::claim_hyperia_identity_with;
        use crate::hyperia::{MintError, TokenVerify};

        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join(".n8").join("tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        let poisoned = tokens.join("n8-perky-hare");
        std::fs::write(&poisoned, "hyp_agent_3dterminal_poisoned").unwrap();

        let mut env = vec!["HYPERIA_AGENT_TOKEN=hyp_pane_launch".to_string()];
        let chosen = choose_agent_name(
            drawer(&["n8-perky-hare", "n8-fresh-otter"]),
            free,
            |name| {
                claim_hyperia_identity_with(
                    &mut env,
                    name,
                    dir.path(),
                    |id, _| {
                        if id == "nemesis8/n8-perky-hare" {
                            Err(MintError::NameTaken)
                        } else {
                            Ok("hyp_agent_fresh_otter".to_string())
                        }
                    },
                    |tok, expected| {
                        assert_eq!(tok, "hyp_agent_3dterminal_poisoned");
                        assert_eq!(expected, "nemesis8/n8-perky-hare");
                        TokenVerify::Mismatch(Some("nemesis8/3dterminal".to_string()))
                    },
                )
            },
        );

        assert_eq!(chosen, "n8-fresh-otter");
        assert!(
            !poisoned.exists(),
            "poisoned token file must be deleted on identity mismatch"
        );
        assert!(
            env.contains(&"HYPERIA_AGENT_TOKEN=hyp_agent_fresh_otter".to_string()),
            "env={env:?}"
        );
    }

    #[test]
    fn verified_stored_token_is_reused_and_unreachable_verify_refuses_reuse() {
        use super::claim_hyperia_identity_with;
        use crate::hyperia::{MintError, TokenVerify};

        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join(".n8").join("tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        let own_file = tokens.join("n8-own");
        std::fs::write(&own_file, "hyp_agent_own_valid").unwrap();

        // When whoami confirms ownership, reuse succeeds and keeps the file.
        let mut env = vec!["HYPERIA_AGENT_TOKEN=hyp_pane_launch".to_string()];
        let claim = claim_hyperia_identity_with(
            &mut env,
            "n8-own",
            dir.path(),
            |_, _| Err(MintError::NameTaken),
            |tok, expected| {
                assert_eq!(tok, "hyp_agent_own_valid");
                assert_eq!(expected, "nemesis8/n8-own");
                TokenVerify::Matches
            },
        );
        assert_eq!(claim, IdentityClaim::Reused);
        assert!(env.contains(&"HYPERIA_AGENT_TOKEN=hyp_agent_own_valid".to_string()));
        assert!(own_file.exists());

        // When whoami is unreachable, refuse reuse (NameTaken) without deleting the file.
        let mut env2 = vec!["HYPERIA_AGENT_TOKEN=hyp_pane_launch".to_string()];
        let claim2 = claim_hyperia_identity_with(
            &mut env2,
            "n8-own",
            dir.path(),
            |_, _| Err(MintError::NameTaken),
            |_, _| TokenVerify::Unreachable,
        );
        assert_eq!(claim2, IdentityClaim::NameTaken);
        assert!(env2.contains(&"HYPERIA_AGENT_TOKEN=hyp_pane_launch".to_string()));
        assert!(own_file.exists(), "transient verify failure must not delete token file");
    }
}

/// Build `docker run -it` args from env, host_config, and container command.
/// `agent_id` is the container --name / agent label — generate it once in the
/// caller and pass the SAME value to `build_host_config` so the per-session
/// `/workspace` root dir is named after the agent.
pub fn build_run_it_args(
    image: &str,
    env: &[String],
    host_config: &HostConfig,
    privileged: bool,
    container_cmd: &[&str],
    agent_id: &str,
    detached: bool,
) -> Vec<String> {
    let mut args = vec!["run".to_string()];
    if detached {
        // Persistent agent: detached (-d) with a TTY (-it), and NO --rm. A separate
        // `docker attach` becomes the terminal; the container OUTLIVES it, so a
        // crashed or closed terminal (e.g. Hyperia) can't kill the agent mid-session
        // and lose its conversation. spawn_detached_and_attach removes the husk only
        // on a clean exit; a dropped terminal leaves it running for re-attach.
        args.push("-d".to_string());
        args.push("-it".to_string());
    } else {
        // Foreground: this client IS the terminal (shell, one-off). --rm cleans up.
        args.push("-it".to_string());
        args.push("--rm".to_string());
        // Re-map docker's detach sequence away from the default Ctrl+P /
        // Ctrl+Q. TUIs (agy, claude, codex) use Ctrl+P for their own
        // commands; the default intercepts that first chord and silently
        // swallows it, then sends a delayed burst when the second chord
        // doesn't match — which looks exactly like the terminal "going
        // half-detached". ctrl-^ (Ctrl+6) is documented as valid and is
        // virtually never produced by accident.
        args.push("--detach-keys=ctrl-^".to_string());
    }

    // Give the interactive container a memorable name + agent labels. The
    // control plane discovers it by the nemesis8.agent label (not the name),
    // so the name can be human-friendly: n8-fun-swan rather than a uuid. This
    // also becomes the agent_id, so `n8 attach` / `n8 agents kill <name>` take
    // something you can actually read off the screen and type.
    let provider = env
        .iter()
        .find_map(|e| e.strip_prefix("NEMESIS8_PROVIDER="))
        .unwrap_or("unknown");
    args.push(format!("--name={agent_id}"));
    args.push(format!("--label={LABEL_AGENT}=true"));
    args.push(format!("--label={LABEL_AGENT_ID}={agent_id}"));
    args.push(format!("--label={LABEL_HOST_ID}={}", host_id()));
    args.push(format!("--label={LABEL_PROVIDER}={provider}"));
    if let Some(model) = model_label_from_env(env) {
        args.push(format!("--label={LABEL_MODEL}={model}"));
    }
    if let Some(session_id) = env.iter().find_map(|e| e.strip_prefix("CODEX_SESSION_ID=")) {
        args.push(format!("--label={LABEL_SESSION_ID}={session_id}"));
    }
    // Stamp the project workspace (native host path) so the control room shows
    // the SAME string the Sessions tab records instead of guessing from the
    // container's mounts array. The project bind was built as
    // `<docker-host-path>:/workspace/<dirname>:rw`; the per-session scratch
    // root binds to bare `:/workspace:` and thus can't match here.
    if let Some(ws) = host_config.binds.as_ref().and_then(|binds| {
        binds.iter().find_map(|b| {
            b.split_once(":/workspace/")
                .map(|(host, _)| from_docker_path(host))
        })
    }) {
        args.push(format!("--label={LABEL_WORKSPACE}={ws}"));
    }

    // Match host's hostname and username so Gemini's FileKeychain
    // can decrypt OAuth tokens (encryption key = scrypt(hostname + username))
    let host_hostname = whoami::fallible::hostname().unwrap_or_default();
    let host_username = whoami::username();
    if !host_hostname.is_empty() {
        args.push(format!("--hostname={host_hostname}"));
    }

    if let Some(ref net) = host_config.network_mode {
        args.push(format!("--network={net}"));
    }

    if let Some(ref binds) = host_config.binds {
        for b in binds {
            args.push(format!("-v={b}"));
        }
    }

    // Publish ports (host_config carries them as "port/tcp" → bindings)
    if let Some(ref pb) = host_config.port_bindings {
        for (cont_port, bindings) in pb {
            let cont = cont_port.trim_end_matches("/tcp");
            for b in bindings.iter().flatten() {
                let ip = b.host_ip.as_deref().unwrap_or("127.0.0.1");
                let host = b.host_port.as_deref().unwrap_or(cont);
                args.push(format!("-p={ip}:{host}:{cont}"));
            }
        }
    }

    if let Some(ref hosts) = host_config.extra_hosts {
        for h in hosts {
            args.push(format!("--add-host={h}"));
        }
    }

    if privileged {
        args.push("--privileged".to_string());
    }

    // GPU passthrough: when the host_config carries a device request, mirror it
    // as `--gpus all` for the CLI run path (interactive). build_host_config only
    // sets this after confirming the image has GPU support.
    if host_config
        .device_requests
        .as_ref()
        .is_some_and(|d| !d.is_empty())
    {
        args.push("--gpus=all".to_string());
    }

    for e in env {
        args.push(format!("-e={e}"));
    }

    // Agent identity for the in-container monitor: JsonlSink tags every event
    // with NEMESIS8_AGENT_ID, which is how the gateway attributes them. The
    // bollard one-shot paths set it in build_env's caller; this CLI path is
    // how interactive sessions launch, and without it every interactive
    // agent's telemetry lands untagged (regression found 2026-07-06).
    if !env.iter().any(|e| e.starts_with("NEMESIS8_AGENT_ID=")) {
        args.push(format!("-e=NEMESIS8_AGENT_ID={agent_id}"));
    }
    // Same per-container telemetry file on the interactive CLI path (build_env
    // already sets it for the bollard launches; this is the only other one).
    if !env.iter().any(|e| e.starts_with("NEMESIS8_EVENTS_FILE=")) {
        args.push(format!(
            "-e=NEMESIS8_EVENTS_FILE=/opt/nemesis8/.monitor/events.{agent_id}.jsonl"
        ));
    }

    // Set USER to match host so Gemini FileKeychain derives the same encryption key
    if !host_username.is_empty() {
        args.push(format!("-e=USER={host_username}"));
    }

    args.push(image.to_string());

    for c in container_cmd {
        args.push(c.to_string());
    }

    args
}

/// Create a tar archive of the build context directory (in memory).
/// Respects .dockerignore if present, and sends progress to the TUI channel.
/// Stream one of a child build's pipes (stdout or stderr) line-by-line into the
/// BuildEvent channel, also collecting lines for the post-mortem build log.
/// Count build instructions in a Dockerfile (one BuildKit node ≈ one
/// instruction). Multi-line instructions (trailing `\`) count once. Used as the
/// denominator for a WHOLE-BUILD progress bar, since BuildKit's `[stage i/j]`
/// fractions are per-stage and don't compose across a multi-stage build.
fn count_dockerfile_steps(path: &Path) -> u32 {
    const KW: &[&str] = &[
        "FROM",
        "RUN",
        "COPY",
        "ADD",
        "ARG",
        "ENV",
        "WORKDIR",
        "CMD",
        "ENTRYPOINT",
        "LABEL",
        "USER",
        "EXPOSE",
        "VOLUME",
        "HEALTHCHECK",
        "SHELL",
        "STOPSIGNAL",
        "ONBUILD",
    ];
    let Ok(content) = std::fs::read_to_string(path) else {
        return 1;
    };
    let mut count = 0u32;
    let mut continuation = false;
    for raw in content.lines() {
        let line = raw.trim_end();
        if continuation {
            continuation = line.ends_with('\\');
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if KW.contains(&trimmed.split_whitespace().next().unwrap_or("")) {
            count += 1;
        }
        continuation = line.ends_with('\\');
    }
    count.max(1)
}

async fn pipe_build_lines<R>(
    reader: R,
    tx: tokio::sync::mpsc::UnboundedSender<BuildEvent>,
    logs: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    total: u32,
    seen: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<u32>>>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim_end().to_string();
        if line.is_empty() {
            continue;
        }
        if ui::is_build_finalizing(&line) {
            let _ = tx.send(BuildEvent::Finalizing);
        }
        if let Some((c, t, d)) = ui::parse_docker_step(&line) {
            // BuildKit's `[stage i/j]` is PER-STAGE; using it as global progress
            // makes the bar hit 100% at each stage's end and regress at the next.
            // Instead count distinct BuildKit node ids (`#N`) over the Dockerfile
            // instruction total — a monotonic whole-build fraction. Legacy
            // single-stage "Step i/j" is already global, so pass it through.
            let node = line
                .trim_start()
                .strip_prefix('#')
                .and_then(|r| r.split(' ').next())
                .and_then(|n| n.parse::<u32>().ok());
            let (current, denom) = match node {
                Some(n) => {
                    let count = {
                        let mut g = seen.lock().unwrap();
                        g.insert(n);
                        g.len() as u32
                    };
                    (count, total)
                }
                None => {
                    // Podman/buildah "STEP i/j" numbering RESETS per build stage,
                    // so c/t would regress at each stage. Count distinct step lines
                    // seen (monotonic) over the whole-Dockerfile total instead —
                    // the same whole-build fraction BuildKit gets above. `_` keeps
                    // the parsed c/t unused but documents the shape.
                    let _ = (c, t);
                    let count = {
                        let mut g = seen.lock().unwrap();
                        let k = 10_000_000 + g.len() as u32;
                        g.insert(k);
                        g.len() as u32
                    };
                    (count, total)
                }
            };
            let _ = tx.send(BuildEvent::Step {
                current,
                total: denom,
                message: d,
            });
        }
        let _ = tx.send(BuildEvent::Log(line.clone()));
        if let Ok(mut g) = logs.lock() {
            g.push(line);
        }
    }
}

/// Build the image by shelling out to the runtime CLI (`docker` / `podman`
/// build), streaming its output into the BuildEvent channel. Using the CLI
/// instead of bollard's build_image avoids the `X-Registry-Config` header that
/// podman's docker-compat /build endpoint can't parse. Returns
/// (error_message, all_log_lines). Does NOT send BuildEvent::Done (the caller
/// owns the Done/teardown).
async fn run_build_cli(
    runtime: String,
    image: String,
    context_dir: std::path::PathBuf,
    extra_args: std::collections::HashMap<String, String>,
    tx: tokio::sync::mpsc::UnboundedSender<BuildEvent>,
) -> (Option<String>, Vec<String>) {
    let ts = chrono::Utc::now().timestamp().to_string();
    let mut args = extra_args;
    args.insert("CACHE_BUST".to_string(), ts);
    // Runner markers consumed here, not passed as build-args (see Build handler):
    // --no-cache = fully fresh rebuild; --pull = re-fetch the base image.
    let no_cache = args.remove("__NO_CACHE__").is_some();
    let pull = args.remove("__PULL__").is_some();

    let mut cmd = tokio::process::Command::new(&runtime);
    cmd.arg("build");
    if no_cache {
        cmd.arg("--no-cache");
    }
    if pull {
        cmd.arg("--pull");
    }
    cmd.arg("-t")
        .arg(&image)
        .arg("-f")
        .arg(context_dir.join("Dockerfile"));
    // BuildKit's default output is ANSI/TTY-oriented and unparseable when
    // piped — force plain so the TUI gets clean "#N [i/j] ..." step lines.
    // (podman doesn't take --progress; it already emits plain "STEP i/j:".)
    if runtime == "docker" {
        cmd.arg("--progress=plain");
    }
    for (k, v) in &args {
        cmd.arg("--build-arg").arg(format!("{k}={v}"));
    }
    cmd.arg(&context_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let m = format!("failed to start `{runtime} build`: {e}");
            let _ = tx.send(BuildEvent::Error(m.clone()));
            return (Some(m.clone()), vec![m]);
        }
    };

    // Whole-build progress: denominator = Dockerfile instruction count; numerator
    // = distinct BuildKit nodes seen (shared across the stdout/stderr pipes).
    let total_steps = count_dockerfile_steps(&context_dir.join("Dockerfile"));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(
        std::collections::HashSet::<u32>::new(),
    ));

    let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let mut handles = Vec::new();
    if let Some(out) = child.stdout.take() {
        handles.push(tokio::spawn(pipe_build_lines(
            out,
            tx.clone(),
            logs.clone(),
            total_steps,
            seen.clone(),
        )));
    }
    if let Some(err) = child.stderr.take() {
        handles.push(tokio::spawn(pipe_build_lines(
            err,
            tx.clone(),
            logs.clone(),
            total_steps,
            seen.clone(),
        )));
    }

    let status = child.wait().await;
    for h in handles {
        let _ = h.await;
    }
    let lines = logs.lock().map(|g| g.clone()).unwrap_or_default();

    match status {
        Ok(s) if s.success() => (None, lines),
        Ok(s) => {
            let m = format!(
                "`{runtime} build` exited with code {}",
                s.code().unwrap_or(-1)
            );
            let _ = tx.send(BuildEvent::Error(m.clone()));
            (Some(m), lines)
        }
        Err(e) => {
            let m = format!("`{runtime} build` failed to run: {e}");
            let _ = tx.send(BuildEvent::Error(m.clone()));
            (Some(m), lines)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_constants() {
        assert_eq!(DEFAULT_IMAGE, "nemesis8:latest");
        assert_eq!(DEFAULT_NETWORK, "gnosis-network");
    }

    #[test]
    fn test_run_it_args_publish_ports() {
        // "3000" → 127.0.0.1:3000:3000, "0.0.0.0:8080:80" → as given
        let mut pb = std::collections::HashMap::new();
        pb.insert(
            "3000/tcp".to_string(),
            Some(vec![bollard::models::PortBinding {
                host_ip: Some("127.0.0.1".to_string()),
                host_port: Some("3000".to_string()),
            }]),
        );
        pb.insert(
            "80/tcp".to_string(),
            Some(vec![bollard::models::PortBinding {
                host_ip: Some("0.0.0.0".to_string()),
                host_port: Some("8080".to_string()),
            }]),
        );
        let hc = HostConfig {
            port_bindings: Some(pb),
            ..Default::default()
        };
        let args = build_run_it_args("img", &[], &hc, false, &["cmd"], "test-agent", false);
        assert!(args.contains(&"-p=127.0.0.1:3000:3000".to_string()));
        assert!(args.contains(&"-p=0.0.0.0:8080:80".to_string()));
        // exposed_ports helper mirrors the bindings
        let exposed = exposed_ports_from(&hc).unwrap();
        assert!(exposed.contains_key("3000/tcp") && exposed.contains_key("80/tcp"));
    }

    #[test]
    fn test_run_it_args_stamps_explicit_model_label() {
        let hc = HostConfig::default();
        let env = vec![
            "NEMESIS8_PROVIDER=codex".to_string(),
            "NEMESIS8_MODEL=gpt-5.5".to_string(),
        ];
        let args = build_run_it_args("img", &env, &hc, false, &["cmd"], "test-agent", false);
        assert!(args.contains(&format!("--label={LABEL_MODEL}=gpt-5.5")));

        let args = build_run_it_args("img", &[], &hc, false, &["cmd"], "test-agent", false);
        assert!(
            !args
                .iter()
                .any(|arg| arg.starts_with(&format!("--label={LABEL_MODEL}=")))
        );
    }

    #[test]
    fn test_sanitize_model_strips_ansi_and_control() {
        // A picker that captured a terminal bold code must not corrupt the model.
        assert_eq!(sanitize_model("claude-fable-5\x1b[1m"), "claude-fable-5");
        assert_eq!(sanitize_model("\x1b[1mgpt-5.5\x1b[0m"), "gpt-5.5");
        assert_eq!(sanitize_model("  glm-5.2  "), "glm-5.2");
        assert_eq!(sanitize_model("plain-model"), "plain-model");
        // A fully-corrupted/empty value collapses to empty (dropped by callers).
        assert_eq!(sanitize_model("\x1b[1m\x1b[0m"), "");
    }

    #[test]
    fn test_model_label_ignores_ansi_from_env() {
        let hc = HostConfig::default();
        // Even if the env somehow carried an ANSI-corrupted model, the label must
        // be clean (defense in depth: labels also sanitize on the API path).
        let env = vec!["NEMESIS8_MODEL=claude-fable-5".to_string()];
        let args = build_run_it_args("img", &env, &hc, false, &["cmd"], "test-agent", false);
        assert!(args.contains(&format!("--label={LABEL_MODEL}=claude-fable-5")));
        assert!(!args.iter().any(|a| a.contains("[1m")));
    }

    #[test]
    fn test_gateway_url_env_uses_resolved_port_not_4000() {
        assert_eq!(
            gateway_url_env(12345),
            "GATEWAY_URL=http://host.docker.internal:12345"
        );
        assert_eq!(
            gateway_url_env(crate::gateway::DEFAULT_PORT),
            format!(
                "GATEWAY_URL=http://host.docker.internal:{}",
                crate::gateway::DEFAULT_PORT
            )
        );
        assert!(!gateway_url_env(crate::gateway::DEFAULT_PORT).contains(":4000"));
    }

    #[test]
    fn test_build_env_gateway_url_follows_cli_port() {
        let mut docker = DockerOps::stub();
        docker.set_gateway_port(43210);
        let env = docker.build_env(&Config::default(), false, None, None, None);
        let urls: Vec<_> = env
            .iter()
            .filter(|e| e.starts_with("GATEWAY_URL="))
            .cloned()
            .collect();
        assert_eq!(
            urls,
            vec!["GATEWAY_URL=http://host.docker.internal:43210".to_string()]
        );
    }
}

#[cfg(test)]
mod credentialed_env_tests {
    use super::*;

    fn last_env_val<'a>(env: &'a [String], key: &str) -> Option<&'a str> {
        let prefix = format!("{key}=");
        env.iter()
            .rev()
            .find_map(|entry| entry.strip_prefix(&prefix))
    }

    #[test]
    fn build_env_forwards_credentialed_vars_only_for_selected_provider() {
        let providers_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("providers");
        let prev_prov = std::env::var_os("NEMESIS8_PROVIDERS_DIR");
        let prev_bedrock = std::env::var_os("AWS_BEARER_TOKEN_BEDROCK");
        let prev_boundless = std::env::var_os("BOUNDLESS_API_KEY");
        let prev_br_reg = std::env::var_os("AWS_BEDROCK_REGION");
        let prev_reg = std::env::var_os("AWS_REGION");
        let prev_max = std::env::var_os("NEMESIS8_BEDROCK_ERGO_MAX_OUTPUT_TOKENS");

        unsafe {
            std::env::set_var("NEMESIS8_PROVIDERS_DIR", &providers_dir);
            std::env::set_var("AWS_BEARER_TOKEN_BEDROCK", "host-bedrock-tok");
            std::env::set_var("BOUNDLESS_API_KEY", "host-boundless-tok");
            std::env::set_var("AWS_BEDROCK_REGION", "eu-west-1");
            std::env::set_var("AWS_REGION", "us-east-1");
            std::env::set_var("NEMESIS8_BEDROCK_ERGO_MAX_OUTPUT_TOKENS", "65536");
        }

        let docker = DockerOps::stub();

        // Unrelated provider (`codex`) must not receive opencode/Ergo credentials or settings.
        let mut codex_cfg = Config::default();
        codex_cfg.provider = crate::config::Provider("codex".into());
        let codex_env = docker.build_env(&codex_cfg, false, None, None, None);
        for key in [
            "AWS_BEARER_TOKEN_BEDROCK",
            "BOUNDLESS_API_KEY",
            "AWS_BEDROCK_REGION",
            "AWS_REGION",
            "NEMESIS8_BEDROCK_ERGO_MAX_OUTPUT_TOKENS",
        ] {
            assert_eq!(last_env_val(&codex_env, key), None, "codex must not receive {key}");
        }

        // Selected `opencode` and `opencode2` receive credentials + non-secret settings,
        // with host env winning over workspace [env].
        for prov in ["opencode", "opencode2"] {
            let mut cfg = Config::default();
            cfg.provider = crate::config::Provider(prov.into());
            cfg.env
                .vars
                .insert("AWS_BEARER_TOKEN_BEDROCK".into(), "ws-bedrock-tok".into());
            cfg.env
                .vars
                .insert("AWS_BEDROCK_REGION".into(), "us-west-1".into());
            let env = docker.build_env(&cfg, false, None, None, None);
            assert_eq!(last_env_val(&env, "AWS_BEARER_TOKEN_BEDROCK"), Some("host-bedrock-tok"));
            assert_eq!(last_env_val(&env, "BOUNDLESS_API_KEY"), Some("host-boundless-tok"));
            assert_eq!(last_env_val(&env, "AWS_BEDROCK_REGION"), Some("eu-west-1"));
            assert_eq!(last_env_val(&env, "AWS_REGION"), Some("us-east-1"));
            assert_eq!(last_env_val(&env, "NEMESIS8_BEDROCK_ERGO_MAX_OUTPUT_TOKENS"), Some("65536"));
        }

        // Empty/whitespace host env does not clobber workspace [env].
        unsafe {
            std::env::set_var("AWS_BEARER_TOKEN_BEDROCK", "   ");
            std::env::set_var("AWS_BEDROCK_REGION", "");
        }
        let mut ws_cfg = Config::default();
        ws_cfg.provider = crate::config::Provider("opencode2".into());
        ws_cfg
            .env
            .vars
            .insert("AWS_BEARER_TOKEN_BEDROCK".into(), "ws-only-bedrock".into());
        ws_cfg
            .env
            .vars
            .insert("AWS_BEDROCK_REGION".into(), "us-east-2".into());
        let ws_env = docker.build_env(&ws_cfg, false, None, None, None);
        assert_eq!(last_env_val(&ws_env, "AWS_BEARER_TOKEN_BEDROCK"), Some("ws-only-bedrock"));
        assert_eq!(last_env_val(&ws_env, "AWS_BEDROCK_REGION"), Some("us-east-2"));

        let restore = |k: &str, v: Option<std::ffi::OsString>| unsafe {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        };
        restore("NEMESIS8_PROVIDERS_DIR", prev_prov);
        restore("AWS_BEARER_TOKEN_BEDROCK", prev_bedrock);
        restore("BOUNDLESS_API_KEY", prev_boundless);
        restore("AWS_BEDROCK_REGION", prev_br_reg);
        restore("AWS_REGION", prev_reg);
        restore("NEMESIS8_BEDROCK_ERGO_MAX_OUTPUT_TOKENS", prev_max);
    }

    #[test]
    fn build_env_forwards_reasoning_summary_opt_out_unless_explicitly_set() {
        // Default (`None`) and explicit `Some(true)` omit the env var (entry defaults enabled).
        let default_cfg = Config::default();
        let mut default_env = default_cfg.container_env();
        DockerOps::apply_reasoning_summary_env(&mut default_env, &default_cfg, None);
        assert_eq!(last_env_val(&default_env, "NEMESIS8_SESSION_REASONING_SUMMARIES"), None);

        let mut on_cfg = Config::default();
        on_cfg.export_reasoning_summaries = Some(true);
        let mut on_env = on_cfg.container_env();
        DockerOps::apply_reasoning_summary_env(&mut on_env, &on_cfg, None);
        assert_eq!(last_env_val(&on_env, "NEMESIS8_SESSION_REASONING_SUMMARIES"), None);

        // `Some(false)` forwards `=0` when not explicitly overridden (including blank host env).
        let mut off_cfg = Config::default();
        off_cfg.export_reasoning_summaries = Some(false);
        let mut off_env = off_cfg.container_env();
        DockerOps::apply_reasoning_summary_env(&mut off_env, &off_cfg, Some("   "));
        assert_eq!(
            last_env_val(&off_env, "NEMESIS8_SESSION_REASONING_SUMMARIES"),
            Some("0")
        );

        // Workspace `[env]` explicit override wins (we don't clobber with `=0`).
        let mut ws_override = Config::default();
        ws_override.export_reasoning_summaries = Some(false);
        ws_override
            .env
            .vars
            .insert("NEMESIS8_SESSION_REASONING_SUMMARIES".into(), "1".into());
        let mut ws_env = ws_override.container_env();
        DockerOps::apply_reasoning_summary_env(&mut ws_env, &ws_override, None);
        assert_eq!(
            last_env_val(&ws_env, "NEMESIS8_SESSION_REASONING_SUMMARIES"),
            Some("1")
        );

        // Host env explicit override also wins over `Some(false)`.
        let mut host_env = off_cfg.container_env();
        DockerOps::apply_reasoning_summary_env(&mut host_env, &off_cfg, Some("1"));
        assert_eq!(
            last_env_val(&host_env, "NEMESIS8_SESSION_REASONING_SUMMARIES"),
            Some("1")
        );
    }
}
/// Format an OSC 777 session announcement (`ESC ] 777 ; n8 ; session=... ; workspace=... ; event=... BEL`),
/// stripping `;` and control characters from values so `;` stays an unambiguous field delimiter.
pub fn format_session_osc(session_id: Option<&str>, workspace: &str, event: &str) -> String {
    let clean = |s: &str| -> String { s.chars().filter(|c| *c != ';' && !c.is_control()).collect() };
    let id = session_id.map(clean).unwrap_or_default();
    let ws = clean(workspace);
    let ev = clean(event);
    format!("\x1b]777;n8;session={id};workspace={ws};event={ev}\x07")
}
#[cfg(test)]
mod pane_binding_tests {
    use super::{hyperia_token_from_env, hyperia_token_from_run_args, record_hyperia_host_pane_at};

    #[test]
    fn test_pane_binding_written_and_rebindable() {
        let dir = std::env::temp_dir().join("n8-pane-binding-test");
        let _ = std::fs::remove_dir_all(&dir);
        unsafe { std::env::set_var("HYPERIA_PANE", "pane-alpha-123") };
        record_hyperia_host_pane_at(&dir, "n8-test-otter", None);
        let f = dir.join(".n8").join("panes").join("n8-test-otter");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "pane-alpha-123");
        // re-attach from a different pane REBINDS — the whole point
        unsafe { std::env::set_var("HYPERIA_PANE", "pane-beta-456") };
        record_hyperia_host_pane_at(&dir, "n8-test-otter", None);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "pane-beta-456");
        // no pane in env → empty file = "you have no pane"
        unsafe { std::env::remove_var("HYPERIA_PANE") };
        record_hyperia_host_pane_at(&dir, "n8-test-otter", None);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "");
        // token file is written at launch from the container's token
        record_hyperia_host_pane_at(&dir, "n8-test-otter", Some("hyp_agent_testtoken1"));
        let t = dir.join(".n8").join("tokens").join("n8-test-otter");
        assert_eq!(std::fs::read_to_string(&t).unwrap(), "hyp_agent_testtoken1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (2026-09-23): the token file used to be written from the
    /// HOST process's HYPERIA_AGENT_TOKEN — the launching pane's identity —
    /// so every container launched from a pane wore that pane's token once
    /// the shim preferred the file. It must be the container's own token,
    /// and an attach/rebind from another pane must not clobber it.
    #[test]
    fn test_token_file_is_the_containers_not_the_launching_panes() {
        let dir = std::env::temp_dir().join("n8-token-file-test");
        let _ = std::fs::remove_dir_all(&dir);
        // (The host's HYPERIA_AGENT_TOKEN is deliberately NOT consulted, so
        // this test doesn't set it — config::tests share that variable.)
        let env = vec![
            "NEMESIS8_AGENT_ID=n8-test-otter".to_string(),
            "HYPERIA_AGENT_TOKEN=hyp_agent_container".to_string(),
        ];
        record_hyperia_host_pane_at(&dir, "n8-test-otter", hyperia_token_from_env(&env).as_deref());
        let t = dir.join(".n8").join("tokens").join("n8-test-otter");
        assert_eq!(std::fs::read_to_string(&t).unwrap(), "hyp_agent_container");
        // attach / rebind: pane file only, token untouched
        record_hyperia_host_pane_at(&dir, "n8-test-otter", None);
        assert_eq!(std::fs::read_to_string(&t).unwrap(), "hyp_agent_container");

        // docker-run arg forms the CLI launch path produces
        let args: Vec<String> = ["run", "-e=NEMESIS8_AGENT_ID=n8-x", "-e=HYPERIA_AGENT_TOKEN=hyp_agent_fromargs"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(hyperia_token_from_run_args(&args).as_deref(), Some("hyp_agent_fromargs"));
        let args: Vec<String> = ["-e", "HYPERIA_AGENT_TOKEN=hyp_agent_split"].iter().map(|s| s.to_string()).collect();
        assert_eq!(hyperia_token_from_run_args(&args).as_deref(), Some("hyp_agent_split"));
        assert_eq!(hyperia_token_from_run_args(&["-e=OTHER=1".to_string()]), None);
        assert_eq!(hyperia_token_from_env(&["HYPERIA_AGENT_TOKEN=".to_string()]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod run_extras_tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn merge_user_env_never_displaces_a_key_n8_set() {
        let mut env = vec!["NEMESIS8_AGENT_ID=n8-fun-lark".to_string(), "TERM=xterm".to_string()];
        let user = BTreeMap::from([
            ("HYPERIA_STICKY_ID".to_string(), "42".to_string()),
            ("NEMESIS8_AGENT_ID".to_string(), "spoofed".to_string()),
        ]);
        let skipped = merge_user_env(&mut env, &user);
        assert_eq!(skipped, vec!["NEMESIS8_AGENT_ID"]);
        assert!(env.contains(&"HYPERIA_STICKY_ID=42".to_string()));
        assert!(env.contains(&"NEMESIS8_AGENT_ID=n8-fun-lark".to_string()));
        assert!(!env.iter().any(|e| e.ends_with("=spoofed")));
    }

    #[test]
    fn merge_user_labels_keeps_n8_labels() {
        let mut labels =
            std::collections::HashMap::from([(LABEL_AGENT_ID.to_string(), "n8-fun-lark".to_string())]);
        let user = BTreeMap::from([
            (LABEL_AGENT_ID.to_string(), "spoofed".to_string()),
            ("hyperia.sticky".to_string(), "42".to_string()),
        ]);
        merge_user_labels(&mut labels, &user);
        assert_eq!(labels[LABEL_AGENT_ID], "n8-fun-lark");
        assert_eq!(labels["hyperia.sticky"], "42");
    }

    #[test]
    fn a_requested_name_is_used_as_is_or_refused_never_redrawn() {
        // Held by a container: refused before the sidecar is even asked.
        let err = requested_name_outcome("sticky-42", true, || panic!("must not claim")).unwrap_err();
        assert!(matches!(err, NameError::Taken(ref m) if m.contains("sticky-42")));

        for claim in [
            IdentityClaim::Minted,
            IdentityClaim::Reused,
            IdentityClaim::HyperiaOff,
            IdentityClaim::Unreachable,
        ] {
            assert!(requested_name_outcome("sticky-42", false, || claim.clone()).is_ok(), "{claim:?}");
        }
        let err = requested_name_outcome("sticky-42", false, || IdentityClaim::NameTaken).unwrap_err();
        assert!(matches!(err, NameError::Taken(ref m) if m.contains("nemesis8/sticky-42")));
        let err = requested_name_outcome("sticky-42", false, || IdentityClaim::Failed("boom".into()))
            .unwrap_err();
        assert!(matches!(err, NameError::Claim(ref m) if m.contains("boom")));
    }

    #[test]
    fn provider_state_isolation_env_sets_xdg_state_home_for_opencode_without_clobbering_caller() {
        let oc2: crate::provider_def::ProviderDef =
            toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();
        let oc1: crate::provider_def::ProviderDef =
            toml::from_str(include_str!("../providers/opencode.toml")).unwrap();
        let codex: crate::provider_def::ProviderDef =
            toml::from_str(include_str!("../providers/codex.toml")).unwrap();

        let mut env = vec![
            "HOME=/opt/nemesis8".to_string(),
            "XDG_CONFIG_HOME=/opt/nemesis8".to_string(),
        ];
        DockerOps::apply_provider_state_isolation_env(&mut env, &oc2.provider);
        assert!(env.contains(&"XDG_STATE_HOME=/var/lib/nemesis8/state".to_string()));
        assert!(env.contains(&"HOME=/opt/nemesis8".to_string()));
        assert!(env.contains(&"XDG_CONFIG_HOME=/opt/nemesis8".to_string()));

        // Explicit caller/workspace override wins without adding a second entry.
        let mut custom = vec!["XDG_STATE_HOME=/workspace/custom-state".to_string()];
        DockerOps::apply_provider_state_isolation_env(&mut custom, &oc1.provider);
        assert_eq!(custom, vec!["XDG_STATE_HOME=/workspace/custom-state"]);

        // Providers without isolated_state_env remain untouched.
        let mut codex_env = vec!["HOME=/opt/nemesis8".to_string()];
        DockerOps::apply_provider_state_isolation_env(&mut codex_env, &codex.provider);
        assert_eq!(codex_env, vec!["HOME=/opt/nemesis8"]);
    }

    /// Real Docker, the local `nemesis8:latest` image and the host's codex
    /// login: a headless run with caller env, labels and a requested identity.
    /// The agent is asked to copy `HYPERIA_STICKY_ID` into a file, which is
    /// the only way to see the container's environment from outside once the
    /// container is gone. The name is checked from the channel, the labels by
    /// inspecting the container while it runs.
    ///
    ///   cargo test --lib run_capture_live -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn run_capture_live_passes_env_labels_and_identity_into_the_container() {
        let docker = DockerOps::new(None).expect("docker");
        let ws = std::env::temp_dir().join(format!("n8-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&ws).unwrap();
        let mut config = Config::default();
        config.provider = "codex".parse().unwrap();
        let identity = format!("sticky-live-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let extras = RunExtras {
            env: BTreeMap::from([("HYPERIA_STICKY_ID".to_string(), "42".to_string())]),
            labels: BTreeMap::from([("hyperia.sticky".to_string(), "42".to_string())]),
            identity: Some(identity.clone()),
            named: Some(tx),
        };
        let runtime = docker.runtime_binary.clone();
        let want = identity.clone();
        // While the run is up, read the labels off the live container.
        let inspector = tokio::spawn(async move {
            let named = rx.await.expect("named").expect("name accepted");
            assert_eq!(named, want);
            for _ in 0..120 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let out = std::process::Command::new(&runtime)
                    .args(["inspect", "-f", "{{index .Config.Labels \"hyperia.sticky\"}}|{{index .Config.Labels \"nemesis8.agent_id\"}}", &named])
                    .output();
                if let Ok(o) = out {
                    if o.status.success() {
                        return String::from_utf8_lossy(&o.stdout).trim().to_string();
                    }
                }
            }
            String::from("<container never appeared>")
        });
        let prompt = "Write exactly the value of the environment variable HYPERIA_STICKY_ID \
                      (nothing else) to a file named sticky.txt in the current working directory, then stop.";
        let out = docker
            .run_capture(&config, prompt, true, None, Some(ws.to_str().unwrap()), None, 300, None, None, extras)
            .await
            .expect("run");
        let labels = inspector.await.unwrap();
        assert_eq!(labels, format!("42|{identity}"), "labels on the live container");
        let got = std::fs::read_to_string(ws.join("sticky.txt")).expect("sticky.txt written by the agent");
        assert_eq!(got.trim(), "42", "agent output was: {out}");
        // The one-shot container is removed when the run ends.
        let gone = !container_name_taken(&docker.runtime_binary, &identity);
        assert!(gone, "container {identity} should have been removed");
        let _ = std::fs::remove_dir_all(&ws);
    }
}
