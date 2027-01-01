//! nemesis8-entry: container entry-point binary
//!
//! This binary runs INSIDE the Docker container. It handles:
//! - MCP server installation from /opt/mcp-source to /opt/nemesis8/mcp
//! - Data-driven provider config generation (reads providers/*.toml)
//! - API key resolution chain
//! - Danger mode flag injection
//! - Launching the configured AI CLI

use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use nemesis8::config::{self, Config, Provider};
use nemesis8::provider_def::{ProviderDef, ProviderSpec};
use nemesis8::provider_registry::ProviderRegistry;

use std::sync::atomic::{AtomicBool, Ordering};

/// While an interactive provider's TUI owns the terminal, entry diagnostics must
/// not reach the shared PTY — a stray line corrupts the TUI and can even land in
/// its input box (the "reported to control plane" line in a codex prompt). While
/// this is set, `elog!` writes ONLY to the entry log file; otherwise it also
/// prints to stderr, so boot output and `docker logs` of a headless run are
/// unchanged. Set for the duration of `cmd.status()` in an interactive launch.
static ENTRY_LOG_ONLY: AtomicBool = AtomicBool::new(false);

/// Set true the instant the agent process exits, so the OTLP telemetry tailer
/// stops its 3s push loop. Without this the tailer keeps retrying a (possibly
/// dead) `:5863` and, because `ENTRY_LOG_ONLY` flips back to false at agent
/// exit, pours push-failure lines onto stderr right where the exit menu prints
/// its `(R)/(S)/(D)` prompt — burying it so the session can't be exited cleanly.
static OTLP_TAILER_STOP: AtomicBool = AtomicBool::new(false);

/// Set by the OTLP tailer whenever the in-container telemetry receiver
/// (`lume serve` on :5863) is unreachable, cleared on a successful push. Read by
/// the exit path to surface ONE warning + a fix instead of the per-failure flood.
static TELEMETRY_SINK_DOWN: AtomicBool = AtomicBool::new(false);

/// Next poll interval for the OTLP tailer: steady 3s while healthy, doubling up
/// to 30s while the receiver is down, so a dead `:5863` isn't hammered every 3s.
/// Pure so the decision table is unit-testable.
fn otlp_next_backoff_secs(current_secs: u64, failed: bool) -> u64 {
    const MIN: u64 = 3;
    const MAX: u64 = 30;
    if failed {
        (current_secs.max(MIN) * 2).min(MAX)
    } else {
        MIN
    }
}

/// Append one already-formatted entry line to the entry log, and echo it to
/// stderr unless a provider TUI currently owns the terminal.
fn entry_log_line(line: String) {
    use std::io::Write as _;
    let path = std::env::var("NEMESIS8_ENTRY_LOG").unwrap_or_else(|_| "/opt/nemesis8/entry.log".to_string());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
    if !ENTRY_LOG_ONLY.load(Ordering::Relaxed) {
        eprintln!("{line}");
    }
}

/// Drop-in for `eprintln!` on `[nemesis8-entry]` diagnostics: same format args,
/// but routed through [`entry_log_line`] so a running TUI never sees them.
macro_rules! elog {
    ($($arg:tt)*) => {
        entry_log_line(format!($($arg)*))
    };
}

const MCP_SOURCE: &str = "/opt/mcp-source";
const MCP_INSTALL: &str = "/opt/nemesis8/mcp";
const MCP_VENV_PYTHON: &str = "/opt/mcp-venv/bin/python3";
const CODEX_HOME: &str = "/opt/nemesis8";
const CODEX_CONFIG_DIR: &str = "/opt/nemesis8/.codex";
const DEFAULT_WORKSPACE: &str = "/workspace";

/// Resolve workspace root: NEMESIS8_WORKSPACE env > /workspace
fn workspace_root() -> String {
    std::env::var("NEMESIS8_WORKSPACE").unwrap_or_else(|_| DEFAULT_WORKSPACE.to_string())
}

/// Every session id this provider currently has: file-based ids under its
/// session dirs plus, for db-backed stores, the rows recorded for this
/// container's workspace. Snapshotted before launch and diffed while the agent
/// runs, so the id announced is the one THIS run created.
fn snapshot_session_ids(
    dirs: &[PathBuf],
    db: Option<&(PathBuf, String)>,
    container_ws: &str,
) -> std::collections::HashSet<String> {
    let mut ids = std::collections::HashSet::new();
    for d in dirs {
        ids.extend(nemesis8::session::scan_session_ids(d));
    }
    if let Some((path, reader)) = db {
        ids.extend(nemesis8::session::scan_db_session_ids(path, reader, Some(container_ws)));
    }
    ids
}

/// Announce this session on the controlling TTY (nemesis8#106 R1):
/// `ESC ] 777 ; n8 ; session=<id> ; workspace=<host-path> ; event=<start|resume|attach> BEL`.
/// A host terminal (Hyperia) captures it to bind pane -> session with no polling;
/// terminals that don't understand OSC 777 ignore it. Written as ONE atomic call
/// (< PIPE_BUF) so it can't interleave mid-sequence with the agent's output, and
/// `;` / control chars are stripped from values since `;` delimits the fields.
fn emit_session_osc(session_id: Option<&str>, workspace: &str, event: &str) {
    use std::io::Write as _;
    let seq = nemesis8::docker::format_session_osc(session_id, workspace, event);
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

fn load_hyperia_env() {
    let path = PathBuf::from("/opt/nemesis8/hyperia_env.json");
    if path.is_file() {
        if let Ok(file) = std::fs::File::open(&path) {
            if let Ok(map) = serde_json::from_reader::<_, std::collections::HashMap<String, String>>(file) {
                for (k, v) in map {
                    // SET-IF-UNSET: this file is shared across all containers, so
                    // it must never override a value this container was launched
                    // with (`-e`). The per-agent HYPERIA_AGENT_TOKEN passed at
                    // launch is authoritative; clobbering it here is the #104
                    // shared-identity bug. Only fill in vars the container lacks.
                    let already = std::env::var(&k).map(|e| !e.is_empty()).unwrap_or(false);
                    if !already {
                        unsafe { std::env::set_var(&k, &v); }
                    }
                }
                elog!("[nemesis8-entry] loaded Hyperia environment from host (set-if-unset)");
            }
        }
    }
}

fn parse_tunnel_client(args: &[String]) -> Option<(String, u16, u16)> {
    let i = args.iter().position(|a| a == "--tunnel-client")?;
    let addr = args.get(i + 1)?.clone();
    let host_port = args.get(i + 2)?.parse().ok()?;
    let internal_port = args.get(i + 3)?.parse().ok()?;
    Some((addr, host_port, internal_port))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some((addr, host_port, internal_port)) = parse_tunnel_client(&args) {
        if let Err(e) =
            nemesis8::tunnel::run_tunnel_client_blocking(&addr, host_port, internal_port)
        {
            elog!("[nemesis8-entry] tunnel client: {e}");
            std::process::exit(1);
        }
        return;
    }

    load_hyperia_env();
    // Parse entry args
    let mut prompt: Option<String> = None;
    let mut interactive = false;
    let mut danger = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--prompt" => {
                i += 1;
                if i < args.len() {
                    prompt = Some(args[i].clone());
                }
            }
            "--interactive" => interactive = true,
            "--danger" => danger = true,
            _ => {
                if prompt.is_none() {
                    prompt = Some(args[i].clone());
                }
            }
        }
        i += 1;
    }

    // Load config: env JSON (from host) > workspace file > defaults
    let config = if let Ok(json) = std::env::var("NEMESIS8_CONFIG_JSON") {
        serde_json::from_str::<Config>(&json).unwrap_or_else(|_| {
            let config_path = PathBuf::from(workspace_root()).join(".nemesis8.toml");
            Config::load_or_default(&config_path)
        })
    } else {
        let config_path = PathBuf::from(workspace_root()).join(".nemesis8.toml");
        Config::load_or_default(&config_path)
    };

    // Determine provider: env var override > config file
    let provider = std::env::var("NEMESIS8_PROVIDER")
        .ok()
        .and_then(|s| s.parse::<Provider>().ok())
        .unwrap_or_else(|| config.provider.clone());

    // Load session env if CODEX_SESSION_ID is set
    if let Ok(session_id) = std::env::var("CODEX_SESSION_ID") {
        load_session_env(&session_id);
    }

    // Bring up a D-Bus session + gnome-keyring before any provider runs.
    // Providers that use libsecret (e.g. Antigravity for OAuth token storage)
    // need a Secret Service. The container has no system keyring, so we run
    // one ourselves; keyring file lives under HOME so it persists across
    // container restarts via the /opt/nemesis8 bind mount.
    init_keyring();

    // Spawn the Nemesis internal monitor — runs in the background for the
    // entire container lifetime, emits filesystem/network/process telemetry
    // to /opt/nemesis8/.monitor/events.jsonl. Best-effort: a failed spawn
    // doesn't block the provider from running.
    spawn_monitor();
    let lume = spawn_lume();

    // If the host forwarded a GitHub token (GH_TOKEN/GITHUB_TOKEN, set by
    // build_env from the locally-logged-in gh), make `git` use it too so plain
    // `git push`/`clone` over HTTPS works — gh itself is already authed via the
    // env token. Best-effort.
    setup_github_git();

    // Install MCP servers (shared between providers)
    if let Err(e) = install_mcp_servers(&config) {
        eprintln!("warning: MCP server install failed: {e}");
    }

    // Load provider definition from registry
    let registry = ProviderRegistry::load();
    let provider_name = format!("{provider}");
    let def = match registry.resolve(&provider_name) {
        Ok(d) => d.clone(),
        Err(e) => {
            elog!("[nemesis8-entry] {e}");
            std::process::exit(1);
        }
    };

    // Apply declarative per-container state & config directory isolation
    // (`isolated_state_env` / `isolated_config_env`) BEFORE generating provider
    // config or launching the CLI. Set-if-unset so both host-passed values
    // (`docker.rs` / `[env]`) and image-only rebuilds (`n8 build --from-source`)
    // resolve consistently.
    if let Err(e) = prepare_isolated_provider_env(&def.provider) {
        elog!(
            "[nemesis8-entry] warning: could not prepare isolated dirs for {}: {e}",
            def.provider.name
        );
    }

    // Generate provider config (generic)
    if let Err(e) = write_provider_config(&def, &config, danger) {
        eprintln!("warning: {} config generation failed: {e}", def.provider.name);
        if def.provider.config_dir.required {
            std::process::exit(1);
        }
    }

    // Update CLI (generic) — skip for non-interactive runs to avoid per-invocation latency
    if interactive {
        update_cli_generic(&def);
    }

    // Refuse fast if the provider's binary isn't installed in this image.
    // Without this check the user gets "No such file or directory" from
    // run_provider, which doesn't tell them what's wrong or how to fix it.
    if !provider_binary_installed(&def) {
        let bin = &def.provider.binary;
        let pname = &def.provider.name;
        elog!("[nemesis8-entry] ERROR: provider '{pname}' is not installed in this image.");
        elog!("[nemesis8-entry] Expected '{bin}' on PATH but it's missing.");
        elog!("[nemesis8-entry]");
        elog!("[nemesis8-entry] Fix: add '{pname}' to the `providers` list in your");
        elog!("[nemesis8-entry] .nemesis8.toml and rebuild the image:");
        elog!("[nemesis8-entry]");
        elog!("[nemesis8-entry]   docker rmi nemesis8:latest && nemesis8 build");
        std::process::exit(1);
    }

    // Validate CLI flags (generic)
    validate_cli_flags_generic(&def, danger);

    // Run setup commands
    run_setup_commands(&config);

    // Resolve API key (generic)
    resolve_api_key_generic(&def);

    // Register with the control plane if this container was spawned by a
    // gateway (GATEWAY_URL + NEMESIS8_AGENT_ID present). Best-effort.
    register_with_gateway(&def);
    expose_oauth_callbacks(&def);

    // Ensure in-container `lume serve` has finished opening its TI store and
    // bound 127.0.0.1:5863 BEFORE the agent CLI boots and probes HTTP MCP
    // (`http://127.0.0.1:5863/mcp`). Placed here — not inside `spawn_lume` — so
    // WAL replay overlaps with MCP install, config generation, CLI update, and
    // gateway registration above; only starts `lume index` once `:5863` is up
    // so indexing I/O doesn't contend with `lume serve` opening its store.
    if let Some(lume) = lume {
        finish_lume_startup(lume);
    }

    // Blank the workspace's project-scoped .mcp.json for the session and
    // restore it on exit (see neutralize_workspace_mcp). Placed AFTER the
    // early "provider not installed" exits above so a misconfigured run never
    // touches the user's file.
    let mcp_guard = neutralize_workspace_mcp(&def);

    // Launch the configured CLI (generic)
    let status = run_provider(&def, prompt.as_deref(), interactive, danger);

    // Tell the control plane we're exiting (best-effort).
    deregister_from_gateway();

    // Restore the user's .mcp.json BEFORE exiting — std::process::exit does not
    // run destructors, so the guard's Drop must be triggered explicitly. (Drop
    // still covers the panic/unwind path.)
    drop(mcp_guard);

    if interactive {
        use nemesis8::exit_choice::{write_choice, ExitChoice};
        elog!("[nemesis8-entry] agent exited (code {status}).");
        // If the in-container telemetry receiver was down this session, say so
        // ONCE here — with the fix — instead of the tailer's per-failure flood.
        // The tailer is stopped above, so this line stands alone before the menu.
        if TELEMETRY_SINK_DOWN.load(Ordering::Relaxed) {
            elog!(
                "[nemesis8-entry] note: the in-container telemetry receiver (lume serve on :5863) \
                 was unreachable or refusing data this session, so some metrics/tool events weren't \
                 recorded. The agent was unaffected. To turn it off, relaunch with \
                 NEMESIS8_LUME_TI=0; details are in /opt/nemesis8/lume/lume.log."
            );
        }
        let agent_id = std::env::var("NEMESIS8_AGENT_ID").unwrap_or_default();
        let session_id = announced_session_id();
        match exit_menu() {
            ExitChoice::Detach => {
                elog!(
                    "[nemesis8-entry] Container stays running. Press Ctrl+^ to detach your terminal \
                     (Ctrl+6 on Hyperia older than 0.20.17). Come back with: n8 attach {agent_id}"
                );
                // Park as PID 1's child so the container outlives this terminal.
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(3600));
                }
            }
            choice => {
                // The host owns `docker rm`; hand it the answer (and the session
                // id, so it can print an exact `n8 resume <id>`).
                if !agent_id.is_empty() {
                    write_choice(Path::new(CODEX_HOME), &agent_id, choice, session_id.as_deref());
                }
                elog!(
                    "[nemesis8-entry] {} the container…",
                    if choice == ExitChoice::Remove { "removing" } else { "stopping" }
                );
                std::process::exit(status);
            }
        }
    } else {
        std::process::exit(status);
    }
}

/// The session id this run announced (the resume id, or the poller's find),
/// so the exit menu can hand the host an exact `n8 resume <id>`.
static ANNOUNCED_SESSION_ID: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn remember_session_id(id: &str) {
    if let Ok(mut g) = ANNOUNCED_SESSION_ID.lock() {
        *g = Some(id.to_string());
    }
}

fn announced_session_id() -> Option<String> {
    ANNOUNCED_SESSION_ID.lock().ok().and_then(|g| g.clone())
}

/// One answer from the TTY, ending at Enter. Read byte-wise so it works
/// whether the agent left the terminal in cooked mode (Enter arrives as `\n`
/// with the whole line) or raw mode (`\r`, one key at a time). `None` = EOF.
fn read_answer() -> Option<String> {
    use std::io::Read;
    let mut stdin = std::io::stdin().lock();
    let mut buf = [0u8; 1];
    let mut line = Vec::new();
    loop {
        match stdin.read(&mut buf) {
            Ok(0) | Err(_) => return if line.is_empty() { None } else { Some(String::from_utf8_lossy(&line).into_owned()) },
            Ok(_) => match buf[0] {
                b'\n' | b'\r' => return Some(String::from_utf8_lossy(&line).into_owned()),
                b => line.push(b),
            },
        }
    }
}

/// After the agent exits in an interactive session: ask what to do with the
/// container. An EMPTY answer that arrives within 300 ms of the prompt is the
/// Enter that submitted the agent's quit command, still in the TTY buffer (it
/// used to "press any key" the old prompt away before anyone could read it),
/// so the first such one is skipped. Enter alone = Stop; three unrecognised
/// answers or EOF = Stop.
fn exit_menu() -> nemesis8::exit_choice::ExitChoice {
    use nemesis8::exit_choice::{parse_choice, ExitChoice};
    eprintln!();
    eprintln!("What should I do with the current container?");
    eprintln!("  (R)emove — delete it from Docker; the session stays on disk");
    eprintln!("  (S)top   — keep it in Docker, stopped, to attach or resume later");
    eprintln!("  (D)etach — keep it running in the background");
    let mut invalid = 0;
    let mut skipped_stale_enter = false;
    loop {
        eprint!("(R)emove, (S)top, or (D)etach container? [S] ");
        let shown = std::time::Instant::now();
        let Some(answer) = read_answer() else { return ExitChoice::Stop };
        if answer.trim().is_empty()
            && !skipped_stale_enter
            && shown.elapsed() < std::time::Duration::from_millis(300)
        {
            skipped_stale_enter = true;
            eprintln!();
            continue;
        }
        match parse_choice(&answer) {
            Some(c) => return c,
            None => {
                invalid += 1;
                if invalid >= 3 {
                    return ExitChoice::Stop;
                }
                eprintln!("  please answer R, S or D");
            }
        }
    }
}

/// Session guard for the workspace's project-scoped `.mcp.json`. On drop it
/// restores the user's original content — or, when the user had no file and
/// n8 created one for the session (`original == None`), removes it.
struct McpGuard {
    path: PathBuf,
    original: Option<Vec<u8>>,
}

impl Drop for McpGuard {
    fn drop(&mut self) {
        match &self.original {
            Some(bytes) => {
                if std::fs::write(&self.path, bytes).is_ok() {
                    elog!("[nemesis8-entry] restored workspace .mcp.json");
                }
            }
            None => {
                if std::fs::remove_file(&self.path).is_ok() {
                    elog!("[nemesis8-entry] removed session-created workspace .mcp.json");
                }
            }
        }
    }
}

/// A project-scoped `/workspace/.mcp.json` (read by Claude / Grok / etc.) often
/// carries host (Windows) command+arg paths that don't exist in this Linux
/// container, which breaks or hangs the provider's MCP startup. Blank it for the
/// session; the returned guard restores the user's original on exit.
///
/// This replaces the old behavior that overwrote the host file on EVERY start
/// and copied the (already-blanked) file over the single `.bak` — destroying the
/// real config after two runs. Now: we never capture a blank as the "original",
/// the `.bak` only ever holds real content, and the file round-trips untouched
/// on clean/panic exit.
fn neutralize_workspace_mcp(def: &ProviderDef) -> Option<McpGuard> {
    let path = PathBuf::from(workspace_root()).join(".mcp.json");

    // Providers that read project-scoped MCP from <workspace>/.mcp.json (claude):
    // write_provider_config already wrote n8's servers there and stashed the
    // user's original in `.mcp.json.bak` (empty .bak = the user had no file).
    // Don't blank — set up a guard that puts the user's file back on exit, or
    // removes the one n8 created. A MISSING .bak means config-gen never reached
    // the write step (e.g. it errored), so leave whatever's there untouched.
    if !def.provider.config_dir.mcp_project_file.is_empty() {
        let bak = path.with_extension("json.bak");
        return match std::fs::read(&bak) {
            Ok(bytes) => {
                let _ = std::fs::remove_file(&bak);
                let original = if bytes.is_empty() { None } else { Some(bytes) };
                Some(McpGuard { path, original })
            }
            Err(_) => None,
        };
    }

    const NEUTRAL: &str = r#"{"mcpServers":{}}"#;
    if !path.is_file() {
        return None;
    }
    let original = std::fs::read(&path).ok()?;
    // Already blanked (a prior hard-kill, or a nested run) — do NOT overwrite,
    // and crucially do NOT capture the blank as the original to restore.
    if original == NEUTRAL.as_bytes() {
        return None;
    }
    // Recovery aid for the hard-kill case (no graceful Drop): the .bak only
    // ever holds REAL content because we bailed above when the file was blank.
    let _ = std::fs::write(path.with_extension("json.bak"), &original);
    if std::fs::write(&path, NEUTRAL).is_err() {
        return None;
    }
    elog!("[nemesis8-entry] neutralized workspace .mcp.json for the session (restored on exit)");
    Some(McpGuard { path, original: Some(original) })
}

/// POST /agents/{id}/register to the gateway, if this container knows its
/// gateway + agent id. Best-effort — failures are logged and ignored.
fn register_with_gateway(def: &ProviderDef) {
    let (gw, agent_id) = match (std::env::var("GATEWAY_URL"), std::env::var("NEMESIS8_AGENT_ID")) {
        (Ok(g), Ok(a)) if !g.is_empty() && !a.is_empty() => (g, a),
        _ => return,
    };
    let url = format!("{}/agents/{}/register", gw.trim_end_matches('/'), agent_id);
    let token = std::env::var("NEMESIS8_AUTH_TOKEN").ok();
    // container_name: n8 names the container after the agent id, and the
    // gateway's tunnel plane resolves `docker exec` targets from the record.
    // Sending it here means the record is usable immediately; before, it was
    // filled only by the 10 s reconcile tick, so the /expose right below
    // raced it and lost ("agent has no live container").
    let body = serde_json::json!({
        "provider": def.provider.name,
        "workspace": workspace_root(),
        "pid": std::process::id(),
        "container_name": agent_id,
    })
    .to_string();
    // Wait for 2xx before returning so the subsequent /expose cannot race
    // resolve_tunnel_container against an in-flight register handler.
    match nemesis8::monitor::http_post_json_ok(&url, &body, token.as_deref()) {
        Ok(()) => elog!("[nemesis8-entry] registered with control plane ({agent_id})"),
        Err(e) => elog!("[nemesis8-entry] register failed (non-fatal): {e}"),
    }
}

/// Ask the existing reverse-tunnel plane to expose the provider's fixed OAuth
/// callback ports. Fully provider-driven and best-effort: sessions still start
/// normally when serve/tunneling is unavailable.
fn expose_oauth_callbacks(def: &ProviderDef) {
    if def.provider.login.callback_ports.is_empty() {
        return;
    }
    let (gw, agent_id) = match (std::env::var("GATEWAY_URL"), std::env::var("NEMESIS8_AGENT_ID")) {
        (Ok(g), Ok(a)) if !g.is_empty() && !a.is_empty() => (g, a),
        _ => return,
    };
    let url = format!("{}/expose", gw.trim_end_matches('/'));
    let token = std::env::var("NEMESIS8_AUTH_TOKEN").ok();
    for port in &def.provider.login.callback_ports {
        let body = serde_json::json!({
            "agent_id": agent_id,
            "port": port,
            "host_port": port,
            "name": format!("{}-oauth", def.provider.name),
        })
        .to_string();
        // Only print ready after a 2xx; 401/404/503/conflict stay "unavailable".
        // A few short retries ride out the gateway's post-launch hiccups (the
        // registry catching up, or a transient `docker exec` failure).
        const ATTEMPTS: u32 = 3;
        let mut last_err = String::new();
        let mut ok = false;
        for attempt in 1..=ATTEMPTS {
            match nemesis8::monitor::http_post_json_ok(&url, &body, token.as_deref()) {
                Ok(()) => {
                    ok = true;
                    break;
                }
                Err(e) => {
                    last_err = e.to_string();
                    if attempt < ATTEMPTS {
                        std::thread::sleep(std::time::Duration::from_secs(attempt as u64));
                    }
                }
            }
        }
        if ok {
            elog!("[nemesis8-entry] OAuth callback ready on host localhost:{port}");
        } else {
            elog!(
                "[nemesis8-entry] OAuth callback localhost:{port} unavailable after {ATTEMPTS} attempts (non-fatal): {last_err}"
            );
        }
    }
}

/// POST /agents/{id}/deregister on exit. Best-effort.
/// Tell the gateway which provider session this container runs, once it is
/// known (resume knows up front; a fresh start learns it when the poller sees
/// the provider write it). Re-registers with only `session_id`, so the
/// record keeps everything else and gains the id — the scheduler copies it
/// onto the trigger as `last_session_id`. Best-effort, never fatal.
fn report_session_to_gateway(session_id: &str) {
    let (gw, agent_id) = match (std::env::var("GATEWAY_URL"), std::env::var("NEMESIS8_AGENT_ID")) {
        (Ok(g), Ok(a)) if !g.is_empty() && !a.is_empty() => (g, a),
        _ => return,
    };
    let url = format!("{}/agents/{}/register", gw.trim_end_matches('/'), agent_id);
    let token = std::env::var("NEMESIS8_AUTH_TOKEN").ok();
    let body = serde_json::json!({
        "session_id": session_id,
        "container_name": agent_id,
    })
    .to_string();
    // Silent either way: this runs from the session poller WHILE the provider's
    // TUI owns the terminal, and a stray line on the TTY corrupts an inline
    // renderer (antigravity drew over its own prompt). The gateway logs the
    // registration on its side; a failure only costs the trigger its
    // `last_session_id`, which is best-effort by design.
    let _ = nemesis8::monitor::http_post_json_ok(&url, &body, token.as_deref());
}

fn deregister_from_gateway() {
    let (gw, agent_id) = match (std::env::var("GATEWAY_URL"), std::env::var("NEMESIS8_AGENT_ID")) {
        (Ok(g), Ok(a)) if !g.is_empty() && !a.is_empty() => (g, a),
        _ => return,
    };
    let url = format!("{}/agents/{}/deregister", gw.trim_end_matches('/'), agent_id);
    let token = std::env::var("NEMESIS8_AUTH_TOKEN").ok();
    let _ = nemesis8::monitor::http_post_json(&url, "{}", token.as_deref());
}

// ── Shared utility functions ────────────────────────────────────────────

fn load_session_env(session_id: &str) {
    let candidates = [
        format!("{CODEX_HOME}/sessions/{session_id}/.env"),
        format!("{CODEX_HOME}/.codex/sessions/{session_id}/.env"),
    ];
    for path in &candidates {
        if std::path::Path::new(path).is_file() {
            if let Ok(content) = std::fs::read_to_string(path) {
                for line in content.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    if let Some((key, value)) = line.split_once('=') {
                        unsafe { std::env::set_var(key.trim(), value.trim().trim_matches('"')); }
                    }
                }
                // Don't log `path` — it embeds the session id, and elog! now
                // also writes to a file (rust/cleartext-logging flags that).
                elog!("[nemesis8-entry] loaded session env for this run");
                return;
            }
        }
    }
}

fn install_mcp_servers(config: &Config) -> anyhow::Result<()> {
    let source = Path::new(MCP_SOURCE);
    let dest = Path::new(MCP_INSTALL);

    if !source.is_dir() {
        anyhow::bail!("MCP source directory not found: {MCP_SOURCE}");
    }

    std::fs::create_dir_all(dest)?;

    // Copy ONLY the file-based (.py) tools the config names. URL/registry servers
    // (e.g. "blender") aren't files — config-gen handles those, not this copy.
    // NEVER discover-all: an empty list, or a list with no matching .py, must not
    // silently install every tool (that's the junk-drawer + ghost-server source).
    // Built-in binaries are always on regardless of this list.
    let lume_installed = Path::new("/usr/local/bin/lume").is_file();
    let tools: Vec<String> = config
        .mcp_tools
        .iter()
        .filter(|t| if t.as_str() == "lume" { lume_installed } else { true })
        .filter(|t| !t.starts_with("http://") && !t.starts_with("https://"))
        .filter(|t| source.join(t).is_file())
        .cloned()
        .collect();

    elog!(
        "[nemesis8-entry] installing {} MCP tools to {MCP_INSTALL}",
        tools.len()
    );

    for tool in &tools {
        let src = source.join(tool);
        let dst = dest.join(tool);
        if src.is_file() {
            copy_file_atomic_if_changed(&src, &dst)?;
        } else {
            elog!("[nemesis8-entry] warning: MCP tool not found: {tool}");
        }
    }

    let data_dirs = ["product_search_data"];
    for dir_name in &data_dirs {
        let src_dir = source.join(dir_name);
        let dst_dir = dest.join(dir_name);
        if src_dir.is_dir() {
            copy_dir_recursive(&src_dir, &dst_dir)?;
        }
    }

    // Sync, don't just accumulate (#58). The volume mcp/ dir persists across
    // image rebuilds, and copy-only meant every tool any past image ever shipped
    // (or any `n8 mcp add`) lingered forever — the "junk drawer" that resurrects
    // retired tools as ghost MCP servers. Purge any volume `.py` that is neither
    // shipped by the current image (`/opt/mcp-source`) nor listed in this
    // workspace's `mcp_tools` (so user-added tools survive). Removing the file is
    // the real fix; no shadow-filtering hack needed downstream.
    let source_py: std::collections::HashSet<String> = std::fs::read_dir(source)?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "py"))
        .filter_map(|e| e.file_name().to_str().map(String::from))
        .collect();
    for entry in std::fs::read_dir(dest)?.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|x| x == "py") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let keep = source_py.contains(name) || config.mcp_tools.iter().any(|t| t == name);
        if !keep && std::fs::remove_file(&path).is_ok() {
            elog!("[nemesis8-entry] purged orphan MCP tool from volume: {name}");
        }
    }

    Ok(())
}

// (discover_mcp_tools removed — empty/unmatched config no longer "discovers all"
// the image's tools; you enable exactly what you list. #32/#58.)

fn run_setup_commands(config: &Config) {
    if config.setup_commands.is_empty() {
        return;
    }
    elog!(
        "[nemesis8-entry] running {} setup command(s)",
        config.setup_commands.len()
    );
    for cmd_str in &config.setup_commands {
        elog!("[nemesis8-entry] setup: {cmd_str}");
        let status = Command::new("sh")
            .args(["-c", cmd_str])
            .current_dir(&workspace_root())
            .status();
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => elog!(
                "[nemesis8-entry] warning: setup command exited with code {}",
                s.code().unwrap_or(1)
            ),
            Err(e) => elog!("[nemesis8-entry] warning: setup command failed: {e}"),
        }
    }
}

/// Write the API key into Codex CLI's config file
fn write_codex_api_key(key: &str) {
    let config_dir = Path::new(CODEX_CONFIG_DIR);
    let _ = std::fs::create_dir_all(config_dir);
    let config_path = config_dir.join("config.toml");

    let mut content = std::fs::read_to_string(&config_path).unwrap_or_default();

    if content.contains("api_key") {
        let lines: Vec<&str> = content.lines().collect();
        let new_lines: Vec<String> = lines
            .iter()
            .map(|line| {
                if line.trim_start().starts_with("api_key") {
                    format!("api_key = \"{key}\"")
                } else {
                    line.to_string()
                }
            })
            .collect();
        content = new_lines.join("\n");
    } else {
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(&format!("api_key = \"{key}\"\n"));
    }

    if let Err(e) = std::fs::write(&config_path, content) {
        elog!("[nemesis8-entry] warning: could not write Codex API key to config: {e}");
    }
}

fn copy_file_atomic_if_changed(src: &Path, dst: &Path) -> std::io::Result<()> {
    let src_bytes = std::fs::read(src)?;
    if std::fs::read(dst).is_ok_and(|existing| existing == src_bytes) {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        ".{}.tmp.{}",
        dst.file_name().and_then(|n| n.to_str()).unwrap_or("mcp"),
        std::process::id()
    );
    let tmp_path = dst.with_file_name(tmp_name);
    std::fs::write(&tmp_path, &src_bytes)?;
    if let Err(e) = std::fs::rename(&tmp_path, dst) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

// ── Generic provider functions (data-driven from providers/*.toml) ──────

/// Generic provider runner — one function for all providers
fn run_provider(def: &ProviderDef, prompt: Option<&str>, interactive: bool, danger: bool) -> i32 {
    let spec = &def.provider;

    // PATH setup
    if let Ok(path) = std::env::var("PATH") {
        if !path.contains("/usr/local/share/npm-global/bin") {
            unsafe { std::env::set_var("PATH", format!("/usr/local/share/npm-global/bin:{path}")); }
        }
    }

    // Env overrides (e.g., HOME=/opt/nemesis8 for gemini)
    for (key, val) in &spec.env_overrides {
        unsafe { std::env::set_var(key, val); }
    }

    // Backend serve-mode: run the provider's server (e.g. `hermes serve`) instead
    // of an interactive/exec agent. Triggered by NEMESIS8_SERVE_PORT, set by the
    // host `serve-backend` launch. The config was already written by
    // write_provider_config earlier, so the server starts fully configured
    // (ollama via host.docker.internal, MCP, plugin). Skips all
    // session/OSC/model/prompt machinery below; a server needs none of it.
    //
    // Bind host: default 0.0.0.0 so a published (-p) port can reach it — a Docker
    // publish forwards to the container's bridge IP, NOT its loopback, so a
    // 127.0.0.1 bind would be unreachable. NB: a non-loopback bind makes Hermes
    // require an auth provider (June-2026 hardening). P2 (the reverse tunnel) sets
    // NEMESIS8_SERVE_HOST=127.0.0.1 for an auth-free loopback bind — there the
    // tunnel-client connects from inside the container, so loopback is reachable.
    if let (Ok(port), Some(serve)) = (std::env::var("NEMESIS8_SERVE_PORT"), spec.serve.as_ref()) {
        if !port.trim().is_empty() {
            let serve_host = std::env::var("NEMESIS8_SERVE_HOST")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "0.0.0.0".to_string());
            let mut cmd = Command::new(&spec.binary);
            cmd.arg(&serve.subcommand);
            if let Some(ref host_flag) = serve.host_flag {
                cmd.arg(host_flag).arg(&serve_host);
            }
            if let Some(ref port_flag) = serve.port_flag {
                cmd.arg(port_flag).arg(&port);
            }
            cmd.current_dir(workspace_root());
            cmd.envs(std::env::vars());
            elog!("[nemesis8-entry] serving {} backend on {serve_host}:{port}", spec.name);
            return match cmd.status() {
                Ok(s) => s.code().unwrap_or(0),
                Err(e) => {
                    elog!("[nemesis8-entry] failed to start {} serve: {e}", spec.name);
                    1
                }
            };
        }
    }

    // Git init hook
    if spec.hooks.requires_git_init {
        let ws_path = workspace_root();
        let ws = Path::new(&ws_path);
        if !ws.join(".git").exists() {
            let _ = Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(ws)
                .status();
        }
        nemesis8::lume_project::ensure_git_info_exclude_quiet(ws);
    }

    let mut cmd = Command::new(&spec.binary);

    // Prepend script path (for interpreters like python3)
    if let Some(ref script) = spec.script {
        cmd.arg(script);
    }

    // Session resume
    let session_id = if spec.hooks.supports_sessions {
        std::env::var("CODEX_SESSION_ID").ok().filter(|s| !s.is_empty())
    } else {
        None
    };

    if let Some(ref sid) = session_id {
        match &spec.hooks.resume_flag {
            Some(flag) => { cmd.arg(flag).arg(sid); }
            None => { cmd.arg("resume").arg(sid); }
        }
    } else if prompt.is_some() && !interactive {
        if let Some(ref sub) = spec.prompt.exec_subcommand {
            cmd.arg(sub);
        }
    } else if interactive {
        if let Some(ref sub) = spec.prompt.interactive_subcommand {
            cmd.arg(sub);
        }
    }

    // System prompt injection — n8-owned BASE guardrails + the provider's
    // persona (composed in the lib). Replaces the per-workspace PROMPT.md, which
    // drifted and went stale (wrong identity, retired tool names).
    if let Some(ref env_var) = spec.system_prompt.env_var {
        cmd.env(env_var, nemesis8::config::compose_system_prompt(&spec.system_prompt));
    }

    // Danger mode
    if danger {
        if let Some(ref flag) = spec.danger.flag {
            for part in flag.split_whitespace() {
                cmd.arg(part);
            }
        }
        for env_val in &spec.danger.env_vars {
            if let Some((k, v)) = env_val.split_once('=') {
                cmd.env(k, v);
            }
        }
    }

    // Model resolution:
    //   1. env_source (shared CODEX_DEFAULT_MODEL) — an EXPLICIT pick, set
    //      per-launch by the host new-session modal. A pick always wins.
    //   2. <PROVIDER>_DEFAULT_MODEL (e.g. OPENCODE_DEFAULT_MODEL) — a
    //      per-provider ambient default from config [env]. Exists because
    //      env_source is shared by every provider, so a global "opencode
    //      should default to ollama/glm-5.2" set there would leak into
    //      codex/claude/… as a model they don't have.
    //   3. the provider TOML's declared default.
    // NOTE: env_source must NOT also live in [provider.env_overrides] — those
    // are applied via set_var above and would clobber the host-passed
    // selection before we read it here (issue #65).
    let launch_model = resolve_launch_model(spec);
    if let Some(ref model) = launch_model {
        if let Err(reason) = nemesis8::provider_def::validate_explicit_credentialed_model_pick(
            spec,
            model,
            |k| std::env::var(k).ok(),
        ) {
            elog!("[nemesis8-entry] ERROR: {reason}");
            return 1;
        }
        if should_pass_model_flag(spec, interactive) {
            if let Some(ref flag) = spec.model.flag {
                cmd.arg(flag).arg(model);
            }
        }
    }

    let prepared_overlay = {
        let existing = spec
            .config_dir
            .overlay_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|k| std::env::var(k).ok());
        match prepare_provider_overlay(spec, launch_model.as_deref(), existing.as_deref(), |k| {
            std::env::var(k).ok()
        }) {
            Ok(ov) => ov,
            Err(e) => {
                elog!("[nemesis8-entry] ERROR: {e}");
                return 1;
            }
        }
    };
    if let Some(ref ov) = prepared_overlay {
        for warn in &ov.warnings {
            elog!("[nemesis8-entry] warning: {warn}");
        }
    }
    if session_id.is_none() {
        if let Some(p) = prompt {
            if !p.is_empty() {
                if let Some(ref flag) = spec.prompt.exec_prompt_flag {
                    cmd.arg(flag).arg(p);
                } else if let Some(ref flag) = spec.prompt.flag {
                    cmd.arg(flag).arg(p);
                } else {
                    cmd.arg(p);
                }
            }
        }
    }

    // Tell agents that sandbox writes to their own session dir where the real
    // workspace is (e.g. agy --add-dir), so generated files land in the mounted
    // project, not an internal folder.
    if let Some(ref flag) = spec.workspace_flag {
        cmd.arg(flag).arg(workspace_root());
    }

    cmd.current_dir(&workspace_root());
    cmd.envs(std::env::vars());
    if let Some(ref ov) = prepared_overlay {
        cmd.env(&ov.env_name, &ov.json);
    }
    let home_for_session_db = std::env::var("HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(CODEX_HOME));
    let agent_slot_id = std::env::var("NEMESIS8_AGENT_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "agent".to_string());
    let preset_session_db = spec
        .hooks
        .resolved_session_db_env()
        .and_then(|k| std::env::var(k).ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let prepared_session_db = match prepare_isolated_session_db(
        spec,
        &home_for_session_db,
        &agent_slot_id,
        session_id.as_deref(),
        preset_session_db.as_deref(),
    ) {
        Ok(sdb) => sdb,
        Err(e) => {
            elog!("[nemesis8-entry] warning: could not prepare isolated session DB: {e}");
            None
        }
    };
    if let Some(ref sdb) = prepared_session_db {
        cmd.env(&sdb.env_name, &sdb.db_path);
        if preset_session_db.is_none() {
            elog!(
                "[nemesis8-entry] isolated {}={} ({})",
                sdb.env_name,
                sdb.db_path.display(),
                spec.name
            );
        }
    }
    // Add user-installed MCP packages to PYTHONPATH so pip-installed deps are visible
    let mcp_packages = format!("{}/mcp-packages", CODEX_HOME);
    let pythonpath = std::env::var("PYTHONPATH").unwrap_or_default();
    let new_pythonpath = if pythonpath.is_empty() {
        mcp_packages
    } else {
        format!("{mcp_packages}:{pythonpath}")
    };
    cmd.env("PYTHONPATH", new_pythonpath);

    elog!("[nemesis8-entry] launching {}", spec.binary);

    // Set the host terminal title so the tab/window shows what's running.
    // OSC 0 = set window + icon title. Only emit when interactive — non-tty
    // exec mode would corrupt the captured output stream with control bytes.
    // Some providers (agy, codex) set their own title after launch, which
    // overrides this; either way the user sees something meaningful.
    if interactive {
        let emoji = spec.emoji.as_deref().unwrap_or("🐙");
        print!("\x1b]0;{} {}\x07", spec.name, emoji);
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
    }

    // Session announcement (nemesis8#106 R1) + workspace recording both need the
    // session id, which the provider mints INSIDE the container — so snapshot the
    // provider's session dir here and diff it. Done container-side because this
    // entry outlives the host attach a pane-kill destroys.
    // See session::{scan_session_ids,write_workspace_marker,reconcile_workspace_markers}.
    let host_ws = std::env::var("NEMESIS8_HOST_WORKSPACE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(workspace_root);
    // Cheap in-container hints; the OSC is the contract a host terminal consumes.
    unsafe { std::env::set_var("N8_SESSION_WORKSPACE", &host_ws); }

    let ws_marker_base = std::env::var("HOME").ok().map(PathBuf::from);
    // Where this provider mints sessions: its declared session dirs (the same
    // ones `n8 sessions` lists), not its whole config dir. grok keeps memtrace
    // and other state under .grok/, and a state file's stem (`1790270046-43`)
    // used to be announced as the session id — Hyperia's Save Tab then ran
    // `n8 resume 1790270046-43`. Db-backed stores (opencode, hermes) mint
    // sessions as ROWS, not files, so they are polled through the db.
    let session_scan_dirs: Vec<PathBuf> = ws_marker_base
        .as_ref()
        .map(|home| {
            let mut dirs: Vec<PathBuf> = spec
                .hooks
                .session_dirs
                .iter()
                .map(|d| d.trim())
                .filter(|d| !d.is_empty())
                .map(|d| home.join(d))
                .collect();
            if dirs.is_empty() {
                let cfg = spec.config_dir.path.trim();
                if !cfg.is_empty() {
                    dirs.push(home.join(cfg));
                }
            }
            dirs
        })
        .unwrap_or_default();
    let session_db: Option<(PathBuf, String)> = if let Some(ref sdb) = prepared_session_db {
        Some((sdb.db_path.clone(), spec.hooks.session_db_reader.clone()))
    } else {
        ws_marker_base.as_ref().and_then(|home| {
            if spec.hooks.session_db_file.is_empty() {
                return None;
            }
            nemesis8::session::provider_session_db(
                home,
                &spec.hooks.session_dirs,
                &spec.hooks.session_db_file,
                &spec.hooks.session_db_parent,
            )
            .map(|p| (p, spec.hooks.session_db_reader.clone()))
        })
    };
    let container_ws = workspace_root();
    let sessions_before = snapshot_session_ids(&session_scan_dirs, session_db.as_ref(), &container_ws);

    // R1: announce on the controlling TTY so a host terminal binds pane->session.
    // Resume knows the id up front; a fresh start announces it the instant the
    // provider's real session appears (a poller alongside the blocking run).
    let osc_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let osc_poller = if let Some(rid) = session_id.as_deref() {
        emit_session_osc(Some(rid), &host_ws, "resume");
        report_session_to_gateway(rid);
        unsafe { std::env::set_var("N8_SESSION_ID", rid); }
        remember_session_id(rid);
        None
    } else if !session_scan_dirs.is_empty() || session_db.is_some() {
        let before = sessions_before.clone();
        let ws = host_ws.clone();
        let stop = osc_stop.clone();
        let dirs = session_scan_dirs.clone();
        let db = session_db.clone();
        let cws = container_ws.clone();
        Some(std::thread::spawn(move || {
            use std::sync::atomic::Ordering;
            // Run until the agent exits (osc_stop). antigravity writes its
            // conversations/<uuid>.db LAZILY on first interaction, so a fixed
            // timeout would miss it — poll for the life of the session and
            // announce the instant the real session appears. Only ids that
            // look like a session id are ever announced; never a placeholder.
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let now = snapshot_session_ids(&dirs, db.as_ref(), &cws);
                if let Some(id) = now
                    .difference(&before)
                    .find(|id| nemesis8::session::looks_like_session_id(id))
                {
                    emit_session_osc(Some(id), &ws, "start");
                    remember_session_id(id);
                    report_session_to_gateway(id);
                    return;
                }
            }
        }))
    } else {
        None
    };

    // Index this agent's OWN tool calls into its local lume store: tail the
    // container's active transcript and append a `tool_call` event per
    // invocation to the monitor events file, which the OTLP tailer forwards to
    // lume TI's `docs` table — so the agent can ti_query / lume_search what it
    // has done (BASE rules 11–12). Stops with the run, like osc_poller above.
    let lume_index_ctx: Option<(&'static str, nemesis8::lume_project::WorkspaceLumePaths)> =
        Path::new("/usr/local/bin/lume").is_file().then(|| {
            (
                "/usr/local/bin/lume",
                nemesis8::lume_project::prepare_workspace_lume(&container_ws),
            )
        });
    let tool_tailer = spawn_tool_tailer(
        spec.name.clone(),
        std::env::var("NEMESIS8_AGENT_ID").unwrap_or_else(|_| "nemesis8-agent".to_string()),
        session_scan_dirs.clone(),
        session_db.clone(),
        sessions_before.clone(),
        container_ws.clone(),
        session_id.clone(),
        spec.hooks.clone(),
        lume_index_ctx,
        osc_stop.clone(),
    );

    // The provider's TUI now owns the terminal. Silence entry diagnostics on
    // the shared PTY for the duration — any still printing (the session poller,
    // a tunnel-client thread) goes to the entry log instead of into the TUI.
    // Boot output above already printed; the exit menu below prints after this.
    if interactive {
        ENTRY_LOG_ONLY.store(true, Ordering::Relaxed);
    }
    let result = cmd.status();
    ENTRY_LOG_ONLY.store(false, Ordering::Relaxed);
    // Agent is gone: halt the OTLP telemetry tailer so its push loop can't print
    // over the exit menu that follows. (A detached container stops forwarding
    // telemetry once its agent has exited — there are no new tool events to tail.)
    OTLP_TAILER_STOP.store(true, Ordering::Relaxed);

    osc_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(h) = osc_poller {
        let _ = h.join();
    }
    if let Some(h) = tool_tailer {
        let _ = h.join();
    }

    // Mark the workspace (container path, matching the session index) for any
    // Mark the workspace (native host path when known, else container path)
    // for any session that appeared during this run — the marker the host folds in.
    if let Some(base) = ws_marker_base.as_ref() {
        let mark_ws = if host_ws.is_empty() { workspace_root() } else { host_ws.clone() };
        let after = snapshot_session_ids(&session_scan_dirs, session_db.as_ref(), &container_ws);
        for id in after.difference(&sessions_before) {
            nemesis8::session::write_workspace_marker(base, id, &mark_ws);
        }
    }

    if let Some(state_dir) = spec
        .config_dir
        .resolved_isolated_state_env()
        .and_then(|env_name| std::env::var(env_name).ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        let shared_state_home = ws_marker_base
            .as_deref()
            .unwrap_or_else(|| Path::new(CODEX_HOME))
            .join(".local")
            .join("state");
        if let Err(e) = sync_back_isolated_state_files(spec, &state_dir, &shared_state_home) {
            elog!("[nemesis8-entry] warning: could not sync isolated state files back: {e}");
        }
    }

    cleanup_empty_isolated_session_db(
        prepared_session_db.as_ref(),
        &spec.hooks.session_db_reader,
    );

    // Reset the title to a sensible default when the provider exits so the
    // user's shell isn't left wearing a stale agent name.
    if interactive {
        print!("\x1b]0;nemesis8 🐙\x07");
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
    }

    match result {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            elog!("[nemesis8-entry] failed to launch {}: {e}", spec.binary);
            1
        }
    }
}

/// Generic config writer — one function for all providers
/// Which name means "the host machine" from inside THIS container. Docker
/// Desktop and daemons we launch (--add-host=host.docker.internal:host-gateway)
/// resolve host.docker.internal; host-network containers and alias-less
/// runtimes don't — there the host is plain localhost. DNS-probe once and let
/// the config writer swap every occurrence, so tools that talk to host
/// services (blender's addon socket, Hyperia, …) work in both worlds without
/// per-tool special cases.
fn host_gateway_alias() -> &'static str {
    // Candidates in preference order: docker's alias (also added by podman and
    // by our own --add-host), podman's canonical alias, then plain localhost
    // (host networking — podman 6 formalizes host.containers.internal as
    // 127.0.0.1 under --net=host, which is exactly this fallback).
    for alias in ["host.docker.internal", "host.containers.internal"] {
        let resolves = (alias, 0u16)
            .to_socket_addrs()
            .map(|mut addrs| addrs.next().is_some())
            .unwrap_or(false);
        if resolves {
            return alias;
        }
    }
    "127.0.0.1"
}

/// Try to reach Hyperia's MCP HTTP endpoint. Returns the working URL or None.
fn probe_hyperia() -> Option<String> {
    let timeout = Duration::from_millis(300);
    for host in &[
        "host.docker.internal",
        "host.containers.internal",
        "172.17.0.1",
        "127.0.0.1",
    ] {
        // to_socket_addrs (NOT SocketAddr::parse) so the hostname candidate
        // actually resolves — parse() is IP-only and silently skipped it,
        // which meant the primary alias was never probed at all.
        let Ok(addrs) = (*host, 9800u16).to_socket_addrs() else {
            continue;
        };
        for sa in addrs {
            if TcpStream::connect_timeout(&sa, timeout).is_ok() {
                return Some(format!("http://{host}:9800/mcp"));
            }
        }
    }
    None
}

/// Inject the Hyperia HTTP MCP server into an already-written provider config
/// file, WITH auth — in the provider's own schema. Shared lib implementation
/// (config::inject_hyperia_server) so `n8 mcp test` exercises the same code.
fn inject_hyperia_mcp(path: &Path, spec: &ProviderSpec, url: &str) -> anyhow::Result<()> {
    config::inject_hyperia_server_provider(
        path,
        &spec.config_dir.format,
        &spec.config_dir.mcp_key,
        &spec.config_dir.mcp_http_style,
        url,
        &spec.config_dir.mcp_headers_key,
        spec.config_dir.mcp_header_env_reference,
        spec.config_dir.mcp_bearer_env_var.as_deref(),
        spec.config_dir.mcp_approval_mode.as_deref(),
    )
}

fn merge_json(target: &mut serde_json::Value, source: &serde_json::Value) {
    if let (Some(t), Some(s)) = (target.as_object_mut(), source.as_object()) {
        for (k, v) in s {
            if v.is_object() && t.contains_key(k) && t[k].is_object() {
                merge_json(&mut t[k], v);
            } else {
                t.insert(k.clone(), v.clone());
            }
        }
    }
}

/// Recursively fill keys from `defaults` into `target` only where `target`
/// doesn't already define them (objects recurse; user-owned values stay intact).
fn merge_json_missing(target: &mut serde_json::Value, defaults: &serde_json::Value) {
    if let (Some(t), Some(s)) = (target.as_object_mut(), defaults.as_object()) {
        for (k, v) in s {
            match t.get_mut(k) {
                Some(existing) if existing.is_object() && v.is_object() => {
                    merge_json_missing(existing, v);
                }
                Some(_) => {}
                None => {
                    t.insert(k.clone(), v.clone());
                }
            }
        }
    }
}
/// Set `value` at a JSON-pointer path (e.g. "/permissions/allow") in `doc`,
/// creating intermediate objects as needed (serde_json's `pointer_mut` won't).
fn set_json_pointer(doc: &mut serde_json::Value, pointer: &str, value: serde_json::Value) {
    let parts: Vec<&str> = pointer.trim_matches('/').split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        *doc = value;
        return;
    }
    let mut cur = doc;
    for part in &parts[..parts.len() - 1] {
        if !cur.is_object() {
            *cur = serde_json::json!({});
        }
        cur = cur
            .as_object_mut()
            .unwrap()
            .entry((*part).to_string())
            .or_insert_with(|| serde_json::json!({}));
    }
    if !cur.is_object() {
        *cur = serde_json::json!({});
    }
    cur[parts[parts.len() - 1]] = value;
}

fn merge_json_into_toml(target: &mut toml_edit::Table, source: &serde_json::Map<String, serde_json::Value>) {
    for (k, v) in source {
        match v {
            serde_json::Value::Object(obj) => {
                let entry = target.entry(k).or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
                if let Some(t_table) = entry.as_table_mut() {
                    merge_json_into_toml(t_table, obj);
                }
            }
            serde_json::Value::Array(arr) => {
                let mut t_arr = toml_edit::Array::new();
                for val in arr {
                    if let Some(s) = val.as_str() {
                        t_arr.push(s);
                    } else if let Some(b) = val.as_bool() {
                        t_arr.push(b);
                    } else if let Some(i) = val.as_i64() {
                        t_arr.push(i);
                    } else if let Some(f) = val.as_f64() {
                        t_arr.push(f);
                    }
                }
                target.insert(k, toml_edit::Item::Value(toml_edit::Value::Array(t_arr)));
            }
            serde_json::Value::String(s) => {
                target.insert(k, toml_edit::value(s.clone()));
            }
            serde_json::Value::Bool(b) => {
                target.insert(k, toml_edit::value(*b));
            }
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    target.insert(k, toml_edit::value(i));
                } else if let Some(f) = n.as_f64() {
                    target.insert(k, toml_edit::value(f));
                }
            }
            serde_json::Value::Null => {
                target.remove(k);
            }
        }
    }
}

/// Resolve the local daemon's base URL (no trailing slash). write_provider_config
/// runs BEFORE run_provider applies env_overrides, so the live OLLAMA_HOST isn't
/// set yet here — read the provider's DECLARED override (the container-intended
/// host.docker.internal) first, then the live env, then local_daemon_default_url
/// (which stays localhost for the host-side modal fetch).
fn daemon_base_url(spec: &ProviderSpec) -> String {
    nemesis8::provider_def::daemon_base_url_for_spec(spec, true)
}

/// Whether the daemon reports `model` as tool-capable — Ollama's `/api/show`
/// returns a `capabilities` array that includes "tools" for models with a
/// tool-calling template. None if unreachable/unknown. Used to set omp's
/// per-model `supportsTools` from REALITY instead of omp's name-derived guess.
fn model_supports_tools(base: &str, model: &str) -> Option<bool> {
    let resp = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .ok()?
        .post(format!("{base}/api/show"))
        .json(&serde_json::json!({ "model": model }))
        .send()
        .ok()?;
    let v: serde_json::Value = serde_json::from_str(&resp.text().ok()?).ok()?;
    let caps = v.get("capabilities")?.as_array()?;
    Some(caps.iter().any(|c| c.as_str() == Some("tools")))
}

/// The model this launch passes as --model. Resolution order (see run_provider):
///   1. env_source (shared CODEX_DEFAULT_MODEL), an explicit per-launch pick
///   2. <PROVIDER>_DEFAULT_MODEL (e.g. OPENCODE_DEFAULT_MODEL) from config [env]
///   3. the provider TOML's declared default
/// write_local_models uses it too, so the model we launch with is in the list
/// the agent validates against.
fn resolve_launch_model(spec: &ProviderSpec) -> Option<String> {
    let provider_scoped = format!(
        "{}_DEFAULT_MODEL",
        spec.name.to_uppercase().replace(|c: char| !c.is_ascii_alphanumeric(), "_")
    );
    std::env::var(&spec.model.env_source)
        .ok()
        .filter(|m| !m.trim().is_empty())
        .or_else(|| std::env::var(&provider_scoped).ok().filter(|m| !m.trim().is_empty()))
        .or_else(|| spec.model.default.clone())
}

/// The launch model as a daemon model id: `ollama/glm-5.2:cloud` with prefix
/// `ollama/` → `glm-5.2:cloud`. None when there's no prefix or the model isn't
/// a daemon model (e.g. an opencode Zen id like `opencode/deepseek-v4.1-flash`).
fn launch_daemon_model_id(launch_model: Option<&str>, prefix: Option<&str>) -> Option<String> {
    let prefix = prefix.filter(|p| !p.is_empty())?;
    let id = launch_model?.trim().strip_prefix(prefix)?.trim();
    (!id.is_empty()).then(|| id.to_string())
}

use nemesis8::provider_def::{
    discover_cloud_models_blocking, ollama_cloud_disabled, parse_cloud_models_env,
};
#[cfg(test)]
use nemesis8::provider_def::{cloud_model_id, parse_cloud_catalog};
/// Whether this launch should pass `spec.model.flag` on the command line.
/// Providers with `exec_only_flag = true` (opencode 2.x) reject `--model` on
/// their interactive TUI command and receive the pick via `model.config_key`.
fn should_pass_model_flag(spec: &ProviderSpec, interactive: bool) -> bool {
    spec.model.flag.is_some() && !(interactive && spec.model.exec_only_flag)
}

/// Set or clear a dotted key (e.g. `"model"`) in a JSON/TOML provider config
/// file without disturbing sibling keys. Clearing when `model` is `None` keeps
/// `"default (provider chooses)"` from inheriting a prior `-m` run's pick.
fn apply_model_config_key(
    path: &Path,
    format: &str,
    key: &str,
    model: Option<&str>,
) -> anyhow::Result<()> {
    let parts: Vec<&str> = key.trim().split('.').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return Ok(());
    }
    let chosen = model.map(str::trim).filter(|m| !m.is_empty());

    if format == "toml" {
        if chosen.is_none() && !path.is_file() {
            return Ok(());
        }
        let existing = if path.is_file() {
            std::fs::read_to_string(path)?
        } else {
            String::new()
        };
        let mut doc = existing
            .parse::<toml_edit::DocumentMut>()
            .unwrap_or_else(|_| toml_edit::DocumentMut::new());
        if let Some(m) = chosen {
            let mut cur = doc.as_table_mut();
            for part in &parts[..parts.len() - 1] {
                let entry = cur
                    .entry(part)
                    .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
                let Some(next) = entry.as_table_mut() else {
                    return Ok(());
                };
                cur = next;
            }
            cur[parts[parts.len() - 1]] = toml_edit::value(m);
            std::fs::write(path, doc.to_string())?;
        } else {
            let mut cur = doc.as_table_mut();
            for part in &parts[..parts.len() - 1] {
                let Some(next) = cur.get_mut(part).and_then(|i| i.as_table_mut()) else {
                    return Ok(());
                };
                cur = next;
            }
            if cur.remove(parts[parts.len() - 1]).is_some() {
                std::fs::write(path, doc.to_string())?;
            }
        }
    } else if format == "json" {
        if chosen.is_none() && !path.is_file() {
            return Ok(());
        }
        let mut doc = if path.is_file() {
            serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(path)?)
                .unwrap_or_else(|_| serde_json::json!({}))
        } else {
            serde_json::json!({})
        };
        if let Some(m) = chosen {
            let pointer = format!("/{}", parts.join("/"));
            set_json_pointer(&mut doc, &pointer, serde_json::Value::String(m.to_string()));
            std::fs::write(path, serde_json::to_string_pretty(&doc)?)?;
        } else {
            let mut cur = &mut doc;
            for part in &parts[..parts.len() - 1] {
                let Some(next) = cur.as_object_mut().and_then(|o| o.get_mut(*part)) else {
                    return Ok(());
                };
                cur = next;
            }
            let removed = cur
                .as_object_mut()
                .and_then(|o| o.remove(parts[parts.len() - 1]))
                .is_some();
            if removed {
                std::fs::write(path, serde_json::to_string_pretty(&doc)?)?;
            }
        }
    }
    Ok(())
}

/// Write (or clear) the launch model in the provider's config file when the
/// provider TOML declares `[provider.model].config_key` (e.g. opencode2).
fn write_launch_model_to_config(
    spec: &ProviderSpec,
    provider_dir: &Path,
    is_isolated: bool,
) -> anyhow::Result<()> {
    let Some(key) = spec.model.config_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) else {
        return Ok(());
    };
    let path = provider_dir.join(&spec.config_dir.filename);
    // When overlay_env delivers per-session config AND the config dir is shared
    // across containers, keep the shared file free of `model` so concurrent
    // containers never stomp each other's selection. When writing into an
    // isolated container-local config dir, write the explicit launch model
    // directly into `opencode.json` as well (clearing it when none is resolved
    // so OpenCode falls through cleanly to `$XDG_STATE_HOME/opencode/model.json`).
    let uses_overlay = spec
        .config_dir
        .overlay_env
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let model = if uses_overlay && !is_isolated {
        None
    } else {
        resolve_launch_model(spec)
    };
    apply_model_config_key(&path, &spec.config_dir.format, key, model.as_deref())
}

struct PreparedOverlay {
    env_name: String,
    json: String,
    warnings: Vec<String>,
}

/// Build the per-process JSON overlay for `spec.config_dir.overlay_env`
/// (OpenCode's `OPENCODE_CONFIG_CONTENT`), merging resolved credentialed
/// provider blocks (with `{env:KEY}` refs only) and `model` selection onto any
/// user-provided overlay JSON without clobbering user keys.
fn prepare_provider_overlay<F>(
    spec: &ProviderSpec,
    launch_model: Option<&str>,
    existing_raw: Option<&str>,
    lookup: F,
) -> anyhow::Result<Option<PreparedOverlay>>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(env_name) = spec
        .config_dir
        .overlay_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };

    let mut doc = match existing_raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let v: serde_json::Value = serde_json::from_str(raw)
                .map_err(|e| anyhow::anyhow!("{env_name} contains invalid JSON: {e}"))?;
            if !v.is_object() {
                anyhow::bail!("{env_name} must be a JSON object");
            }
            v
        }
        None => serde_json::json!({}),
    };

    let resolved = nemesis8::provider_def::resolve_credentialed_models(spec, lookup);
    if !resolved.provider_blocks.is_empty() {
        let generated = serde_json::json!({
            "provider": serde_json::Value::Object(resolved.provider_blocks),
        });
        merge_json_missing(&mut doc, &generated);
    }

    if let Some(key) = spec
        .model
        .config_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        if let Some(m) = launch_model.map(str::trim).filter(|m| !m.is_empty()) {
            let parts: Vec<&str> = key.split('.').filter(|p| !p.is_empty()).collect();
            if !parts.is_empty() {
                let pointer = format!("/{}", parts.join("/"));
                set_json_pointer(&mut doc, &pointer, serde_json::Value::String(m.to_string()));
            }
        }
    }

    if doc.as_object().is_some_and(|o| o.is_empty()) {
        return Ok(None);
    }

    Ok(Some(PreparedOverlay {
        env_name: env_name.to_string(),
        json: serde_json::to_string(&doc)?,
        warnings: resolved.warnings,
    }))
}
/// Whether the daemon can serve `model` — Ollama's `/api/show` answers 200 for
/// both pulled models and cloud models (`<name>:cloud`) that `/api/tags` never
/// lists, and 404 for unknown ones.
fn daemon_has_model(base: &str, model: &str) -> bool {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .ok()
        .and_then(|c| {
            c.post(format!("{base}/api/show"))
                .json(&serde_json::json!({ "model": model }))
                .send()
                .ok()
        })
        .is_some_and(|r| r.status().is_success())
}

/// Query a provider's local daemon (`/api/tags`) for its downloaded model ids.
/// Blocking HTTP (entry.rs has no async runtime). None if not configured or
/// unreachable; an empty list if the daemon is up but has nothing pulled.
fn fetch_daemon_model_names(spec: &ProviderSpec) -> Option<Vec<String>> {
    let url = format!("{}/api/tags", daemon_base_url(spec));
    let resp = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .ok()?
        .get(&url)
        .send()
        .ok()?;
    let tags: serde_json::Value = serde_json::from_str(&resp.text().ok()?).ok()?;
    let names: Vec<String> = tags
        .get("models")?
        .as_array()?
        .iter()
        .filter_map(|m| m.get("name").and_then(|v| v.as_str()).map(String::from))
        .collect();
    Some(names)
}

/// Generic local-daemon model enumeration (see ProviderSpec.local_models). Writes
/// the daemon's downloaded models into the agent's config — in the declared file,
/// JSON path, and shape, under an optional static wrapper. Names NO provider:
/// opencode (map shape, main file) and pi (array shape, separate models.json +
/// compat wrapper) are distinguished entirely by their TOML. No-op if unconfigured
/// or the daemon is unreachable (the agent simply won't list local models).
fn write_local_models(spec: &ProviderSpec, provider_dir: &Path) -> anyhow::Result<()> {
    let Some(lm) = &spec.local_models else { return Ok(()) };
    let Some(mut names) = fetch_daemon_model_names(spec) else { return Ok(()) };

    // /api/tags lists only pulled models. Ollama also runs cloud models
    // (`glm-5.2:cloud`, `deepseek-v4-pro:cloud`) that are never pulled, and the
    // agent rejects any --model missing from this list ("Model ... is not
    // valid"), falling back to its own free default. So add the cloud catalog
    // (providers that declare cloud_catalog_url; NEMESIS8_OLLAMA_CLOUD=0 skips
    // it) and make sure the launch model itself is listed.
    let pulled = names.len();
    let cloud_off = ollama_cloud_disabled();
    if !cloud_off {
        let host_cloud = lm
            .resolved_cloud_models_env()
            .and_then(|k| std::env::var(k).ok())
            .map(|raw| parse_cloud_models_env(&raw))
            .filter(|list| !list.is_empty());
        if let Some(cloud) = host_cloud {
            for id in cloud {
                if !names.contains(&id) {
                    names.push(id);
                }
            }
        } else if let Some(url) = lm.resolved_cloud_catalog_url() {
            let base = daemon_base_url(spec);
            match discover_cloud_models_blocking(spec, Some(&base), false) {
                Some(cloud) => {
                    for id in cloud {
                        if !names.contains(&id) {
                            names.push(id);
                        }
                    }
                }
                None => elog!(
                    "[nemesis8-entry] warning: couldn't fetch the cloud model list from {url}; \
                     {} will only list pulled models this session.",
                    spec.name
                ),
            }
        }
    }
    let cloud_count = names.len() - pulled;
    let launch_id = launch_daemon_model_id(
        resolve_launch_model(spec).as_deref(),
        spec.model.local_daemon_model_prefix.as_deref(),
    );
    if let Some(id) = launch_id.filter(|id| !names.contains(id)) {
        let base = daemon_base_url(spec);
        if daemon_has_model(&base, &id) {
            names.push(id);
        } else {
            elog!(
                "[nemesis8-entry] warning: the configured model {id} isn't available from {base}, \
                 so {} will fall back to its own default. Check the model name in your n8 config \
                 or pick another model.",
                spec.name
            );
        }
    }
    if names.is_empty() {
        return Ok(());
    }

    // Build the model list in the declared shape.
    let models_value = if lm.shape == "array" {
        serde_json::Value::Array(
            names.iter().map(|n| serde_json::json!({ "id": n })).collect(),
        )
    } else {
        let mut map = serde_json::Map::new();
        for n in &names {
            map.insert(n.clone(), serde_json::json!({ "name": n, "tools": true }));
        }
        serde_json::Value::Object(map)
    };

    // Nest the list under the dotted models_key (e.g. provider.ollama.models).
    let mut node = models_value;
    for part in lm.models_key.split('.').rev() {
        let mut obj = serde_json::Map::new();
        obj.insert(part.to_string(), node);
        node = serde_json::Value::Object(obj);
    }

    // Target file: lm.file (relative to provider_dir) or the main config file.
    let fname = lm
        .file
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| spec.config_dir.filename.clone());
    let path = provider_dir.join(&fname);
    let mut doc = if path.is_file() {
        serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&path)?)
            .unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };
    if let Some(wrapper) = &lm.wrapper {
        merge_json(&mut doc, wrapper);
    }
    // REPLACE the models subtree rather than union-merging into it: merge_json
    // is key-wise, so models deleted from the daemon would linger forever —
    // exactly how a weeks-old fossil list survived every subsequent launch.
    {
        let parts: Vec<&str> = lm.models_key.split('.').collect();
        let mut cur = &mut doc;
        for (i, part) in parts.iter().enumerate() {
            let Some(obj) = cur.as_object_mut() else { break };
            if i + 1 == parts.len() {
                obj.remove(*part);
                break;
            }
            match obj.get_mut(*part) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
    merge_json(&mut doc, &node);

    // Per-model tool-capability overrides (omp): set `<parent>.modelOverrides
    // .<id>.supportsTools` from the daemon's REAL capability report, so omp uses
    // the native tools API for tool-capable models instead of its name-derived
    // in-band dialect — which silently breaks tool-calling for ids omp doesn't
    // recognize (oh-my-pi #7954/#8810). Only providers that opt in via TOML.
    if lm.tool_support_from_capabilities {
        let base = daemon_base_url(spec);
        let mut overrides = serde_json::Map::new();
        for n in &names {
            if let Some(tools) = model_supports_tools(&base, n) {
                overrides.insert(n.clone(), serde_json::json!({ "supportsTools": tools }));
            }
        }
        if !overrides.is_empty() {
            // modelOverrides sits beside the models list (the models_key parent).
            let parent = lm.models_key.rsplit_once('.').map(|(p, _)| p).unwrap_or("");
            let ov_key = if parent.is_empty() {
                "modelOverrides".to_string()
            } else {
                format!("{parent}.modelOverrides")
            };
            let mut onode = serde_json::Value::Object(overrides);
            for part in ov_key.split('.').rev() {
                let mut obj = serde_json::Map::new();
                obj.insert(part.to_string(), onode);
                onode = serde_json::Value::Object(obj);
            }
            // Replace the overrides subtree (mirror the models replace) then merge,
            // so a model dropped from the daemon doesn't leave a stale override.
            {
                let parts: Vec<&str> = ov_key.split('.').collect();
                let mut cur = &mut doc;
                for (i, part) in parts.iter().enumerate() {
                    let Some(obj) = cur.as_object_mut() else { break };
                    if i + 1 == parts.len() {
                        obj.remove(*part);
                        break;
                    }
                    match obj.get_mut(*part) {
                        Some(next) => cur = next,
                        None => break,
                    }
                }
            }
            merge_json(&mut doc, &onode);
        }
    }

    std::fs::write(&path, serde_json::to_string_pretty(&doc)?)?;
    elog!(
        "[nemesis8-entry] wrote {} model(s) into {fname} at {} ({pulled} pulled, {cloud_count} cloud)",
        names.len(),
        lm.models_key
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IsolatedEnvBinding {
    env_name: String,
    dir: PathBuf,
    was_preset: bool,
}

/// Resolve container-local state and config directory env bindings declared by
/// `spec.config_dir.{isolated_state_env, isolated_config_env}` without touching
/// global process state (pure for unit testing).
fn resolve_isolated_provider_env<F>(
    spec: &ProviderSpec,
    isolated_config_root: &Path,
    isolated_state_home: &Path,
    lookup: F,
) -> Vec<IsolatedEnvBinding>
where
    F: Fn(&str) -> Option<String>,
{
    let mut bindings = Vec::new();
    if let Some(state_env) = spec.config_dir.resolved_isolated_state_env() {
        match lookup(state_env)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            Some(existing) => bindings.push(IsolatedEnvBinding {
                env_name: state_env.to_string(),
                dir: PathBuf::from(existing),
                was_preset: true,
            }),
            None => bindings.push(IsolatedEnvBinding {
                env_name: state_env.to_string(),
                dir: isolated_state_home.to_path_buf(),
                was_preset: false,
            }),
        }
    }
    if let Some(cfg_env) = spec.config_dir.resolved_isolated_config_env() {
        match lookup(cfg_env)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            Some(existing) => bindings.push(IsolatedEnvBinding {
                env_name: cfg_env.to_string(),
                dir: PathBuf::from(existing),
                was_preset: true,
            }),
            None => bindings.push(IsolatedEnvBinding {
                env_name: cfg_env.to_string(),
                dir: spec
                    .config_dir
                    .default_isolated_config_dir(isolated_config_root, &spec.name),
                was_preset: false,
            }),
        }
    }
    bindings
}

fn safe_relative_seed_path(rel: &str) -> Option<&Path> {
    let p = Path::new(rel.trim());
    (!p.as_os_str().is_empty()
        && p.is_relative()
        && p.components()
            .all(|c| matches!(c, std::path::Component::Normal(_))))
    .then_some(p)
}

/// Seed specific relative user-preference files (declared in
/// `spec.config_dir.isolated_state_seed_files`, e.g. `opencode/model.json`)
/// from the shared state home (`/opt/nemesis8/.local/state`) into the
/// container-local state home (`/var/lib/nemesis8/state`) when absent.
fn seed_isolated_state_files(
    spec: &ProviderSpec,
    shared_state_home: &Path,
    isolated_state_home: &Path,
) -> anyhow::Result<()> {
    if spec.config_dir.isolated_state_seed_files.is_empty()
        || shared_state_home == isolated_state_home
        || !shared_state_home.is_dir()
    {
        return Ok(());
    }
    for rel in &spec.config_dir.isolated_state_seed_files {
        let Some(rel_path) = safe_relative_seed_path(rel) else {
            continue;
        };
        let src = shared_state_home.join(rel_path);
        let dst = isolated_state_home.join(rel_path);
        if !src.is_file() || dst.exists() {
            continue;
        }
        if src.extension().is_some_and(|e| e == "json") {
            let bytes = std::fs::read(&src)?;
            if serde_json::from_slice::<serde_json::Value>(&bytes).is_err() {
                elog!(
                    "[nemesis8-entry] warning: skipping corrupt JSON state seed {}",
                    src.display()
                );
                continue;
            }
        }
        copy_file_atomic_if_changed(&src, &dst)?;
    }
    Ok(())
}

/// Sync updated user-preference files from the container-local state home back
/// into the shared state home on clean agent exit, validating `.json` files
/// before overwriting so a truncated file can never corrupt shared state.
fn sync_back_isolated_state_files(
    spec: &ProviderSpec,
    isolated_state_home: &Path,
    shared_state_home: &Path,
) -> anyhow::Result<()> {
    if spec.config_dir.isolated_state_seed_files.is_empty()
        || isolated_state_home == shared_state_home
        || !isolated_state_home.is_dir()
    {
        return Ok(());
    }
    for rel in &spec.config_dir.isolated_state_seed_files {
        let Some(rel_path) = safe_relative_seed_path(rel) else {
            continue;
        };
        let src = isolated_state_home.join(rel_path);
        if !src.is_file() {
            continue;
        }
        if src.extension().is_some_and(|e| e == "json") {
            let bytes = std::fs::read(&src)?;
            if serde_json::from_slice::<serde_json::Value>(&bytes).is_err() {
                elog!(
                    "[nemesis8-entry] warning: skipping corrupt JSON state sync {}",
                    src.display()
                );
                continue;
            }
        }
        let dst = shared_state_home.join(rel_path);
        copy_file_atomic_if_changed(&src, &dst)?;
    }
    Ok(())
}

/// Maximum SQLite session DB size (`64 MiB`) cloned into a fresh container slot
/// on `n8 resume`. Per-container OpenCode DBs are ~350 KB – a few MB; oversized
/// legacy pre-isolation shared DBs fall back directly to their original path.
const MAX_CLONEABLE_SESSION_DB_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreparedSessionDb {
    env_name: String,
    db_path: PathBuf,
    prune_slot_if_empty: Option<PathBuf>,
}

fn clone_sqlite_session_db_for_resume(src_db: &Path, dst_db: &Path) -> anyhow::Result<()> {
    if let Some(parent) = dst_db.parent() {
        std::fs::create_dir_all(parent)?;
    }
    for suffix in ["", "-wal", "-shm"] {
        let mut p = dst_db.as_os_str().to_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(Path::new(&p));
    }
    let src_conn = rusqlite::Connection::open_with_flags(
        src_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = src_conn.busy_timeout(Duration::from_secs(2));
    let dst_str = dst_db
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 session DB path: {}", dst_db.display()))?;
    src_conn.execute("VACUUM INTO ?1", [dst_str])?;
    drop(src_conn);

    let dst_conn = rusqlite::Connection::open(dst_db)?;
    // Clear any dangling `time_busy` or `wake_on_restart` inbox entries copied
    // from a prior crashed/concurrent run so OpenCode's `@opencode/SessionRestart`
    // never fires unsolicited auto-drain prompts on resume.
    let _ = dst_conn.execute(
        "UPDATE session_v2 SET time_busy = NULL, resume_attempts = 0 WHERE time_busy IS NOT NULL",
        [],
    );
    let _ = dst_conn.execute("DELETE FROM session_inbox WHERE wake_on_restart != 0", []);
    Ok(())
}

/// Prepare a container-isolated SQLite session database path when the provider
/// declares `[provider.hooks].session_db_env` (e.g. `OPENCODE_DB`), cloning the
/// source DB on `n8 resume <id>` when compact (`<= 64 MiB`).
fn prepare_isolated_session_db(
    spec: &ProviderSpec,
    home: &Path,
    agent_id: &str,
    resume_session_id: Option<&str>,
    preset_db_env: Option<&str>,
) -> anyhow::Result<Option<PreparedSessionDb>> {
    let Some(env_name) = spec.hooks.resolved_session_db_env() else {
        return Ok(None);
    };
    let db_file = spec.hooks.session_db_file.trim();
    let Some(first_session_dir) = spec
        .hooks
        .session_dirs
        .first()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    if db_file.is_empty() {
        return Ok(None);
    }

    if let Some(preset) = preset_db_env.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(Some(PreparedSessionDb {
            env_name: env_name.to_string(),
            db_path: PathBuf::from(preset),
            prune_slot_if_empty: None,
        }));
    }

    let mut safe_agent: String = agent_id
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if safe_agent.is_empty() {
        safe_agent = "agent".to_string();
    }

    let slot_dir = home
        .join(first_session_dir)
        .join("containers")
        .join(&safe_agent);
    let db_parent = spec.hooks.session_db_parent.trim();
    let target_parent = if db_parent.is_empty() {
        slot_dir.clone()
    } else {
        slot_dir.join(db_parent)
    };
    let target_db = target_parent.join(db_file);

    if let Some(rid) = resume_session_id.map(str::trim).filter(|s| !s.is_empty()) {
        if !target_db.is_file() {
            let dbs = nemesis8::session::provider_session_dbs(
                home,
                &spec.hooks.session_dirs,
                db_file,
                db_parent,
            );
            if let Some(src_db) = nemesis8::session::find_session_db_containing_id(
                &dbs,
                &spec.hooks.session_db_reader,
                rid,
            ) {
                if src_db != target_db {
                    let size = std::fs::metadata(&src_db).map(|m| m.len()).unwrap_or(u64::MAX);
                    if size <= MAX_CLONEABLE_SESSION_DB_BYTES
                        && clone_sqlite_session_db_for_resume(&src_db, &target_db).is_ok()
                    {
                        return Ok(Some(PreparedSessionDb {
                            env_name: env_name.to_string(),
                            db_path: target_db,
                            prune_slot_if_empty: Some(slot_dir),
                        }));
                    }
                    // Oversized pre-isolation legacy DB (or unreadable source):
                    // point directly at `src_db` so legacy resumes stay instant.
                    return Ok(Some(PreparedSessionDb {
                        env_name: env_name.to_string(),
                        db_path: src_db,
                        prune_slot_if_empty: None,
                    }));
                }
            }
        }
    }

    std::fs::create_dir_all(&target_parent)?;
    Ok(Some(PreparedSessionDb {
        env_name: env_name.to_string(),
        db_path: target_db,
        prune_slot_if_empty: Some(slot_dir),
    }))
}

/// Remove a container-scoped SQLite slot directory on exit if the CLI exited
/// without creating any sessions (keeps `.local/share/opencode/containers/`
/// clutter-free after quick open-and-quit runs).
fn cleanup_empty_isolated_session_db(prepared: Option<&PreparedSessionDb>, reader: &str) {
    let Some(sdb) = prepared else {
        return;
    };
    let Some(ref slot_dir) = sdb.prune_slot_if_empty else {
        return;
    };
    let is_empty = !sdb.db_path.is_file()
        || nemesis8::session::scan_db_session_ids(&sdb.db_path, reader, None).is_empty();
    if is_empty {
        let _ = std::fs::remove_dir_all(slot_dir);
    }
}

/// Ensure container-local state & config directories exist and export their env
/// vars (set-if-unset) before `write_provider_config` and `run_provider`.
fn prepare_isolated_provider_env(spec: &ProviderSpec) -> anyhow::Result<()> {
    let bindings = resolve_isolated_provider_env(
        spec,
        Path::new(nemesis8::provider_def::CONTAINER_ISOLATED_CONFIG_ROOT),
        Path::new(nemesis8::provider_def::CONTAINER_ISOLATED_STATE_HOME),
        |k| std::env::var(k).ok(),
    );
    let state_env_name = spec.config_dir.resolved_isolated_state_env();
    for binding in bindings {
        std::fs::create_dir_all(&binding.dir)?;
        if !binding.was_preset {
            unsafe {
                std::env::set_var(&binding.env_name, &binding.dir);
            }
            elog!(
                "[nemesis8-entry] isolated {}={} ({})",
                binding.env_name,
                binding.dir.display(),
                spec.name
            );
        }
        if state_env_name == Some(binding.env_name.as_str()) {
            let shared_state_home = Path::new(CODEX_HOME).join(".local").join("state");
            if let Err(e) = seed_isolated_state_files(spec, &shared_state_home, &binding.dir) {
                elog!(
                    "[nemesis8-entry] warning: could not seed isolated state files for {}: {e}",
                    spec.name
                );
            }
        }
    }
    Ok(())
}

fn remove_dotted_json_key(doc: &mut serde_json::Value, dotted_key: &str) {
    let parts: Vec<&str> = dotted_key
        .trim()
        .split('.')
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return;
    }
    let mut cur = doc;
    for part in &parts[..parts.len() - 1] {
        let Some(next) = cur.as_object_mut().and_then(|o| o.get_mut(*part)) else {
            return;
        };
        cur = next;
    }
    if let Some(obj) = cur.as_object_mut() {
        obj.remove(parts[parts.len() - 1]);
    }
}

/// Strip n8-generated session keys from a JSON settings document seeded out of
/// the shared `/opt/nemesis8/<path>` directory so user-authored settings
/// (`theme`, `keybinds`, custom `provider.<id>`, etc.) carry into the isolated
/// container config while stale `mcp`, `permission`, `model`, `local_models`,
/// and `credentialed_models` never bleed across workspaces or containers.
fn sanitize_seeded_settings_json(doc: &mut serde_json::Value, spec: &ProviderSpec) {
    let Some(obj) = doc.as_object_mut() else {
        *doc = serde_json::json!({});
        return;
    };

    if !spec.config_dir.mcp_key.is_empty() {
        obj.remove(&spec.config_dir.mcp_key);
    }

    if let Some(serde_json::Value::Object(ref danger_map)) = spec.danger.config_merge {
        for k in danger_map.keys() {
            obj.remove(k);
        }
    }

    if let Some(serde_json::Value::Object(ref defaults_map)) = spec.config_defaults {
        for (k, v) in defaults_map {
            match v.as_object() {
                Some(sub_defaults) if k == "provider" => {
                    if let Some(providers_obj) = obj.get_mut(k).and_then(|p| p.as_object_mut()) {
                        for sub_k in sub_defaults.keys() {
                            providers_obj.remove(sub_k);
                        }
                    }
                }
                _ => {
                    // Strip `$schema` and values matching our own defaults so stale
                    // generated defaults refresh cleanly, while preserving explicit
                    // user overrides (e.g. `"snapshot": true` or `"autoupdate": true`)
                    // in `/opt/nemesis8/opencode/opencode.json` so `merge_json_missing`
                    // honors them.
                    if k == "$schema" || obj.get(k) == Some(v) {
                        obj.remove(k);
                    }
                }
            }
        }
    }

    for cred in &spec.credentialed_models {
        if let Some(providers_obj) = obj.get_mut("provider").and_then(|p| p.as_object_mut()) {
            providers_obj.remove(&cred.provider_id);
        }
    }

    if obj
        .get("provider")
        .and_then(|p| p.as_object())
        .is_some_and(|m| m.is_empty())
    {
        obj.remove("provider");
    }

    if let Some(ref model_key) = spec.model.config_key {
        remove_dotted_json_key(doc, model_key);
    }
    if let Some(lm) = spec.local_models.as_ref().filter(|lm| lm.file.is_none()) {
        remove_dotted_json_key(doc, &lm.models_key);
    }
}

/// Seed an isolated container-local config directory (`isolated_dir`) from the
/// shared persistent config directory (`shared_dir`) without modifying
/// `shared_dir`. Copies user-authored files/subdirs, symlinks `node_modules`,
/// preserves user-authored system prompt files (those without `n8-managed`),
/// skips shared daemon lock/password `service.json`, and sanitizes n8-generated
/// keys out of any legacy shared settings JSON.
fn seed_isolated_provider_dir(
    spec: &ProviderSpec,
    shared_dir: &Path,
    isolated_dir: &Path,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(isolated_dir)?;
    if shared_dir == isolated_dir || !shared_dir.is_dir() {
        return Ok(());
    }

    for entry in std::fs::read_dir(shared_dir)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name == "service.json"
            || name.starts_with(".tmp")
            || name.ends_with(".lock")
            || name.ends_with(".bak")
        {
            continue;
        }

        let src_path = entry.path();
        let dst_path = isolated_dir.join(&file_name);

        if name == spec.config_dir.filename {
            let seeded_doc = (!dst_path.exists()
                && src_path.is_file()
                && spec.config_dir.format == "json")
                .then(|| std::fs::read_to_string(&src_path).ok())
                .flatten()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .filter(|doc| doc.is_object());
            if let Some(mut doc) = seeded_doc {
                sanitize_seeded_settings_json(&mut doc, spec);
                std::fs::write(&dst_path, serde_json::to_string_pretty(&doc)?)?;
            }
            continue;
        }

        if spec.system_prompt.write_to_file.as_deref() == Some(name) {
            let user_prompt = (!dst_path.exists() && src_path.is_file())
                .then(|| std::fs::read_to_string(&src_path).ok())
                .flatten()
                .filter(|existing| !existing.contains("n8-managed"));
            if let Some(existing) = user_prompt {
                std::fs::write(&dst_path, existing)?;
            }
            continue;
        }

        if dst_path.exists() {
            continue;
        }

        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if name == "node_modules" && ft.is_dir() {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&src_path, &dst_path)?;
            }
            #[cfg(not(unix))]
            {
                copy_dir_recursive(&src_path, &dst_path)?;
            }
            continue;
        }

        if ft.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if ft.is_file() {
            std::fs::copy(&src_path, &dst_path)?;
        } else if ft.is_symlink() {
            #[cfg(unix)]
            if let Ok(target) = std::fs::read_link(&src_path) {
                let _ = std::os::unix::fs::symlink(target, &dst_path);
            }
        }
    }

    Ok(())
}

fn write_provider_config(def: &ProviderDef, ws_config: &Config, danger: bool) -> anyhow::Result<()> {
    let spec = &def.provider;
    let shared_provider_dir = PathBuf::from(CODEX_HOME).join(&spec.config_dir.path);
    let effective_provider_dir = spec
        .config_dir
        .resolved_isolated_config_env()
        .and_then(|env_name| std::env::var(env_name).ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| shared_provider_dir.clone());
    write_provider_config_with_dirs(
        def,
        ws_config,
        danger,
        &shared_provider_dir,
        &effective_provider_dir,
    )
}

fn write_provider_config_with_dirs(
    def: &ProviderDef,
    ws_config: &Config,
    danger: bool,
    shared_provider_dir: &Path,
    effective_provider_dir: &Path,
) -> anyhow::Result<()> {
    let spec = &def.provider;

    // Providers with format = "none" manage their own config (or need none)
    if spec.config_dir.format == "none" || spec.config_dir.filename.is_empty() {
        return Ok(());
    }

    let is_isolated = effective_provider_dir != shared_provider_dir;
    let provider_dir = effective_provider_dir.to_path_buf();
    std::fs::create_dir_all(&provider_dir)?;
    if is_isolated {
        seed_isolated_provider_dir(spec, shared_provider_dir, &provider_dir)?;
    }

    for (relative, source) in &spec.hooks.bundled_config_dirs {
        let relative = Path::new(relative);
        if relative.as_os_str().is_empty() || relative.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
            anyhow::bail!("bundled config destination must be a relative path: {}", relative.display());
        }
        copy_dir_recursive(Path::new(source), &provider_dir.join(relative))?;
    }

    // Sweep config locations this provider abandoned in a past version (declared
    // in config_dir.legacy_paths, relative to HOME). A path migration otherwise
    // strands an orphan the agent still reads/merges — e.g. antigravity moved
    // from ~/.gemini/config/mcp_config.json to ~/.gemini/antigravity-cli/, and
    // kept merging the stale one. Data-driven, so it covers any provider that
    // moves its files without per-provider code.
    for legacy in &spec.config_dir.legacy_paths {
        if is_isolated {
            break;
        }
        let p = PathBuf::from(CODEX_HOME).join(legacy);
        if p.is_file() {
            match std::fs::remove_file(&p) {
                Ok(()) => elog!("[nemesis8-entry] swept legacy {} config: {legacy}", spec.name),
                Err(e) => elog!("[nemesis8-entry] warning: could not sweep legacy config {}: {e}", p.display()),
            }
        } else if p.is_dir() {
            if std::fs::remove_dir_all(&p).is_ok() {
                elog!("[nemesis8-entry] swept legacy {} config dir: {legacy}", spec.name);
            }
        }
    }

    // Write the composed system prompt (persona + BASE guardrails) to the
    // provider's own instructions file — the file its CLI actually reads at
    // startup (codex: .codex/AGENTS.md, claude: .claude/CLAUDE.md, agy:
    // .gemini/GEMINI.md, …). This is the ONLY delivery path that provably
    // works: the CODEX_INSTRUCTIONS / ANTIGRAVITY_INSTRUCTIONS env vars were
    // verified absent from those CLIs' code (2026-08-14) — set for years,
    // read by nobody.
    //
    // Ownership guard: these paths live on the SHARED data home, where a user
    // may keep their own global memory file. Only (over)write when the file is
    // absent or carries our marker — never clobber user-authored content.
    if let Some(ref target_filename) = spec.system_prompt.write_to_file {
        const MARKER: &str = "<!-- n8-managed: composed from the provider TOML persona + prompts/BASE.md; edits here are overwritten each session -->";
        let dest_path = provider_dir.join(target_filename);
        let ours = match std::fs::read_to_string(&dest_path) {
            Ok(existing) => existing.contains("n8-managed"),
            Err(_) => true, // absent → ours to create
        };
        if !ours {
            elog!(
                "[nemesis8-entry] leaving {} alone (user-authored, no n8-managed marker)",
                dest_path.display()
            );
        } else {
            let content = format!(
                "{MARKER}\n\n{}",
                nemesis8::config::compose_system_prompt(&spec.system_prompt)
            );
            if let Some(parent) = dest_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = std::fs::write(&dest_path, content) {
                elog!("[nemesis8-entry] warning: failed to write system prompt to {}: {e}", dest_path.display());
            } else {
                elog!("[nemesis8-entry] wrote system prompt to {}", dest_path.display());
            }
        }
    }

    let settings_path = provider_dir.join(&spec.config_dir.filename);

    if spec.config_dir.mcp_key.is_empty() {
        // MCP-less provider config generation
        if spec.config_dir.format == "json" {
            let mut doc = if settings_path.is_file() {
                let existing = std::fs::read_to_string(&settings_path)?;
                serde_json::from_str::<serde_json::Value>(&existing).unwrap_or_else(|_| serde_json::json!({}))
            } else {
                serde_json::json!({})
            };

            // Always-applied provider defaults (e.g. pi's defaultProvider), then
            // danger-only overrides on top.
            if let Some(ref defaults) = spec.config_defaults {
                merge_json(&mut doc, defaults);
            }
            if danger {
                if let Some(ref config_merge) = spec.danger.config_merge {
                    merge_json(&mut doc, config_merge);
                }
            }

            let mut content = serde_json::to_string_pretty(&doc)?;
            let alias = host_gateway_alias();
            if alias != "host.docker.internal" && content.contains("host.docker.internal") {
                content = content.replace("host.docker.internal", alias);
            }
            std::fs::write(&settings_path, content)?;
        } else {
            // TOML
            let mut doc = if settings_path.is_file() {
                let existing = std::fs::read_to_string(&settings_path)?;
                existing.parse::<toml_edit::DocumentMut>().unwrap_or_else(|_| toml_edit::DocumentMut::new())
            } else {
                toml_edit::DocumentMut::new()
            };

            if let Some(ref defaults) = spec.config_defaults {
                if let Some(obj) = defaults.as_object() {
                    merge_json_into_toml(doc.as_table_mut(), obj);
                }
            }
            if danger {
                if let Some(ref config_merge) = spec.danger.config_merge {
                    if let Some(obj) = config_merge.as_object() {
                        merge_json_into_toml(doc.as_table_mut(), obj);
                    }
                }
            }

            let mut content = doc.to_string();
            let alias = host_gateway_alias();
            if alias != "host.docker.internal" && content.contains("host.docker.internal") {
                content = content.replace("host.docker.internal", alias);
            }
            std::fs::write(&settings_path, content)?;
        }

        for extra in &spec.hooks.extra_config_files {
            write_extra_config_file(&provider_dir, extra)?;
        }

        // Enumerate the local daemon's models into the agent's config (generic;
        // opencode → main config, pi → models.json) so it can select them.
        write_local_models(spec, &provider_dir)?;
        write_launch_model_to_config(spec, &provider_dir, is_isolated)?;

        elog!(
            "[nemesis8-entry] wrote {} config (no MCP servers)",
            spec.name
        );
        return Ok(());
    }

    // Socket/stdio MCP servers are referenced by registry NAME (e.g. blender,
    // hyperia) — they're neither URLs nor installed .py files, so they must be
    // kept explicitly or the filter below drops them before config-gen.
    let mcp_registry = nemesis8::mcp_registry::McpRegistry::load();
    let lume_installed = Path::new("/usr/local/bin/lume").is_file();
    // Enable EXACTLY what the config names (URLs, installed .py, or registry server
    // names) — plus the always-on binaries added by generate_*_config. An empty
    // list means just those binaries; it does NOT discover-all (#32/#58).
    let tools: Vec<String> = ws_config
        .mcp_tools
        .iter()
        .filter(|t| if t.as_str() == "lume" { lume_installed } else { true })
        .filter(|t| {
            t.starts_with("http://")
                || t.starts_with("https://")
                || Path::new(MCP_INSTALL).join(t).is_file()
                || mcp_registry.get(t.as_str()).is_some()
        })
        .cloned()
        .collect();
    // One Hyperia client per agent: Hyperia allows one live MCP session per
    // token, so listing both the HTTP registry server and the stdio shim makes
    // the second one 409 and die. Keep the shim (it re-reads the token file).
    let tools: Vec<String> = {
        let (tools, note) = config::dedupe_hyperia_clients(tools);
        if let Some(note) = note {
            elog!("[nemesis8-entry] {note}");
        }
        tools
    };

    // (No shadow-filter here anymore: install_mcp_servers now syncs the volume so
    // a stale same-named `.py` can't exist, and generate_*_config registers the
    // built-in binaries last — so the binary always wins the key regardless. The
    // old is_binary_server() drop was a band-aid for the un-synced drawer. #58)

    // Agents whose MCP client can't parse the HTTP/socket spec (antigravity:
    // inherits Gemini's `httpUrl` schema but its connector only handles
    // command/url) get native HTTP registry servers AND raw URL servers dropped
    // — but with a matching stdio shim (`<name>-mcp.py` in the image) the
    // capability is SUBSTITUTED, not lost: hyperia → hyperia-mcp.py, meridian →
    // meridian-mcp.py. Data-driven via the provider TOML flag; the shared lib
    // fn is also exercised host-side by `n8 mcp test`.
    // Built BEFORE the adaptation so the http-unsupported branch can extend it
    // (disabling an enabled_by_default HTTP server a stdio-only provider can't
    // parse). lume's binary-gating also lands here: no binary → disabled.
    let mut disabled = ws_config.disabled_builtins.clone();
    if !lume_installed && !disabled.contains(&"lume".to_string()) {
        disabled.push("lume".to_string());
    }

    let tools: Vec<String> = if spec.config_dir.http_mcp_unsupported {
        let shim_exists = |name: &str| Path::new(MCP_SOURCE).join(name).is_file();
        let (mut adapted, notes) =
            config::adapt_tools_http_unsupported(&tools, &mcp_registry, &shim_exists);
        for n in &notes {
            elog!("[nemesis8-entry] {} ({})", n, spec.name);
        }
        // Hyperia integration parity with the HTTP auto-inject below: when the
        // sidecar is live and nothing wires hyperia yet, add the stdio shim —
        // the HTTP form this provider would otherwise get is exactly what its
        // connector rejects.
        let hyperia_wired = adapted
            .iter()
            .any(|t| t.trim_end_matches(".py").trim_end_matches("-mcp") == "hyperia");
        if !hyperia_wired && shim_exists("hyperia-mcp.py") && probe_hyperia().is_some() {
            elog!("[nemesis8-entry] auto-adding hyperia-mcp.py (Hyperia live; HTTP MCP unsupported for {})", spec.name);
            adapted.push("hyperia-mcp.py".to_string());
        }
        // Enabled-by-default HTTP registry servers (e.g. lume) bypass the
        // adaptation above — effective_server_list injects them straight into
        // the generated config later, so a stdio-only provider gets a broken
        // httpUrl entry. Disable their native entry here and substitute the
        // stdio shim so this provider gets the capability via stdio instead.
        let (def_shims, def_disable, def_notes) =
            config::default_http_servers_for_stdio_only(&mcp_registry, &disabled, &shim_exists);
        for n in &def_notes {
            elog!("[nemesis8-entry] {} ({})", n, spec.name);
        }
        for s in def_shims {
            if !adapted.contains(&s) {
                adapted.push(s);
            }
        }
        for d in def_disable {
            if !disabled.contains(&d) {
                disabled.push(d);
            }
        }
        // Substituted/auto-added shims weren't in the config's mcp_tools, so
        // install_mcp_servers didn't copy them — make them real now.
        for t in &adapted {
            if t.ends_with(".py") {
                let dst = Path::new(MCP_INSTALL).join(t);
                if !dst.is_file() {
                    let _ = std::fs::copy(Path::new(MCP_SOURCE).join(t), &dst);
                }
            }
        }
        adapted
    } else {
        tools
    };

    let mut content = match spec.config_dir.format.as_str() {
        "toml" => config::generate_toml_config_provider(
            &tools,
            MCP_VENV_PYTHON,
            &disabled,
            &spec.config_dir.mcp_headers_key,
            spec.config_dir.mcp_header_env_reference,
        ),
        _ => config::generate_json_config_styled_disabled(
            &tools,
            MCP_VENV_PYTHON,
            &spec.config_dir.mcp_http_style,
            &disabled,
        ),
    };

    // Merge provider config_defaults into the generated config (model provider,
    // base_url, etc.) for MCP-bearing providers too — the MCP-less branch above
    // already does this. No-op unless the provider TOML sets [config_defaults]
    // (only sakana does today; codex/grok/antigravity don't). Lets a codex-based
    // provider point at a custom OpenAI-compatible endpoint (Sakana Fugu) while
    // keeping native MCP wiring.
    if let Some(ref defaults) = spec.config_defaults {
        if let Some(obj) = defaults.as_object() {
            if spec.config_dir.format == "toml" {
                let mut doc = content
                    .parse::<toml_edit::DocumentMut>()
                    .unwrap_or_else(|_| toml_edit::DocumentMut::new());
                merge_json_into_toml(doc.as_table_mut(), obj);
                content = doc.to_string();
            } else if let Ok(mut doc) = serde_json::from_str::<serde_json::Value>(&content) {
                merge_json(&mut doc, defaults);
                content = serde_json::to_string_pretty(&doc).unwrap_or(content);
            }
        }
    }

    // Toggle host.docker.internal ↔ localhost for THIS runtime. Registry defs
    // ship host.docker.internal (the normal containerized case: blender's
    // BLENDER_HOST, the hyperia shim's HYPERIA_URL, raw urls); when that alias
    // doesn't resolve here (host networking, alias-less runtime) the host IS
    // localhost, so swap every occurrence — service- and provider-agnostic,
    // applied to the final content string all format branches consume.
    let alias = host_gateway_alias();
    if alias != "host.docker.internal" && content.contains("host.docker.internal") {
        elog!(
            "[nemesis8-entry] host.docker.internal does not resolve here; using {alias} for host services"
        );
        content = content.replace("host.docker.internal", alias);
    }

    if spec.config_dir.format == "yaml" {
        let generated: serde_json::Value = serde_json::from_str(&content)?;
        let existing = if settings_path.is_file() {
            std::fs::read_to_string(&settings_path)?
        } else { String::new() };
        // Use the generated defaults after runtime host-alias resolution.
        let yaml = config::merge_yaml_provider_config(&existing, &generated, &spec.config_dir.mcp_key, Some(&generated))?;
        std::fs::write(&settings_path, yaml)?;
    } else if spec.config_dir.format == "json" {
        let mut doc = if settings_path.is_file() {
            let existing = std::fs::read_to_string(&settings_path)?;
            serde_json::from_str::<serde_json::Value>(&existing).unwrap_or_else(|_| serde_json::json!({}))
        } else {
            serde_json::json!({})
        };
        if !doc.is_object() {
            doc = serde_json::json!({});
        }
        if is_isolated {
            sanitize_seeded_settings_json(&mut doc, spec);
        }

        let mut new_doc: serde_json::Value = serde_json::from_str(&content)?;
        let servers = new_doc
            .as_object_mut()
            .and_then(|o| o.remove(&spec.config_dir.mcp_key))
            .unwrap_or_else(|| serde_json::json!({}));

        // Preserve generated config_defaults (after host_gateway_alias()
        // resolution) without overwriting user-owned keys.
        if spec.config_defaults.is_some() {
            merge_json_missing(&mut doc, &new_doc);
        }

        if !spec.config_dir.mcp_project_file.is_empty() {
            // Claude-style: the agent reads project MCP from <workspace>/<file>
            // (.mcp.json), NOT from the settings file's mcp_key. Write the servers
            // there, back up the user's original (empty .bak marks "user had none"
            // so the session guard removes ours on exit), and auto-trust project
            // servers via enableAllProjectMcpServers so the agent loads them
            // without an interactive approval prompt.
            let mcp_path = PathBuf::from(workspace_root()).join(&spec.config_dir.mcp_project_file);
            let bak = mcp_path.with_extension("json.bak");
            match std::fs::read(&mcp_path) {
                Ok(orig) => { let _ = std::fs::write(&bak, &orig); }
                Err(_) => { let _ = std::fs::write(&bak, b""); }
            }
            let mut project_doc = serde_json::Map::new();
            project_doc.insert(spec.config_dir.mcp_key.clone(), servers);
            std::fs::write(
                &mcp_path,
                serde_json::to_string_pretty(&serde_json::Value::Object(project_doc))?,
            )?;
            doc["enableAllProjectMcpServers"] = serde_json::json!(true);
            elog!(
                "[nemesis8-entry] wrote {} MCP servers to {} (project scope) + enableAllProjectMcpServers",
                spec.name,
                mcp_path.display()
            );
        } else {
            doc[&spec.config_dir.mcp_key] = servers;
        }

        if danger {
            if let Some(ref config_merge) = spec.danger.config_merge {
                merge_json(&mut doc, config_merge);
            }
        }

        std::fs::write(&settings_path, serde_json::to_string_pretty(&doc)?)?;
    } else if spec.config_dir.merge && spec.config_dir.format == "toml" && settings_path.is_file() {
        // Merge the MCP servers table into the existing config.toml, preserving
        // the provider's own keys — only for providers that co-own the file
        // (grok: [cli]/[marketplace]/OAuth). Codex keeps merge=false and
        // falls through to a clean overwrite below, so it never persists a
        // CLI-written value a future CLI version can't parse.
        let existing = std::fs::read_to_string(&settings_path)?;
        let mut doc = existing.parse::<toml_edit::DocumentMut>().unwrap_or_else(|_| toml_edit::DocumentMut::new());
        let new_doc = content.parse::<toml_edit::DocumentMut>().unwrap_or_else(|_| toml_edit::DocumentMut::new());

        if let Some(item) = new_doc.get(&spec.config_dir.mcp_key) {
            doc[spec.config_dir.mcp_key.as_str()] = item.clone();
        }

        // config_defaults must reach co-owned files too (grok: [telemetry]
        // trace_upload=false, [harness] disable_codebase_upload=true — the
        // privacy hard-off). Before this, the merge branch copied ONLY the
        // mcp_key table and silently dropped every other defaults section.
        if let Some(ref defaults) = spec.config_defaults {
            if let Some(obj) = defaults.as_object() {
                merge_json_into_toml(doc.as_table_mut(), obj);
            }
        }

        if danger {
            if let Some(ref config_merge) = spec.danger.config_merge {
                if let Some(obj) = config_merge.as_object() {
                    merge_json_into_toml(doc.as_table_mut(), obj);
                }
            }
        }

        std::fs::write(&settings_path, doc.to_string())?;
    } else {
        if danger && spec.danger.config_merge.is_some() {
            if spec.config_dir.format == "toml" {
                let mut doc = content.parse::<toml_edit::DocumentMut>().unwrap_or_else(|_| toml_edit::DocumentMut::new());
                if let Some(ref config_merge) = spec.danger.config_merge {
                    if let Some(obj) = config_merge.as_object() {
                        merge_json_into_toml(doc.as_table_mut(), obj);
                    }
                }
                std::fs::write(&settings_path, doc.to_string())?;
            } else {
                let mut doc: serde_json::Value = serde_json::from_str(&content)?;
                if let Some(ref config_merge) = spec.danger.config_merge {
                    merge_json(&mut doc, config_merge);
                }
                std::fs::write(&settings_path, serde_json::to_string_pretty(&doc)?)?;
            }
        } else {
            std::fs::write(&settings_path, &content)?;
        }
    }

    // Pre-populate the agent's MCP permission allowlist so its tools are callable
    // from the FIRST token. agy reads `permissions.allow` once at startup — with
    // no entries every connected MCP tool errors "not enabled for server", and
    // mid-session grants never reload. Data-driven: the provider declares the
    // file + JSON pointer + entry template; we fill one entry per MCP server. n8
    // owns this list (fresh each session) so it can't drift.
    if !spec.config_dir.mcp_allowlist_file.is_empty() {
        if let Ok(cfg) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(servers) = cfg.get(&spec.config_dir.mcp_key).and_then(|v| v.as_object()) {
                let entries: Vec<serde_json::Value> = servers
                    .keys()
                    .map(|s| serde_json::Value::String(spec.config_dir.mcp_allowlist_entry.replace("{server}", s)))
                    .collect();
                let n = entries.len();
                let allow_path = provider_dir.join(&spec.config_dir.mcp_allowlist_file);
                let mut doc = std::fs::read_to_string(&allow_path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .unwrap_or_else(|| serde_json::json!({}));
                set_json_pointer(&mut doc, &spec.config_dir.mcp_allowlist_pointer, serde_json::Value::Array(entries));
                match std::fs::write(&allow_path, serde_json::to_string_pretty(&doc)?) {
                    Ok(()) => elog!("[nemesis8-entry] pre-allowed {n} MCP servers in {}", allow_path.display()),
                    Err(e) => elog!("[nemesis8-entry] warning: could not write MCP allowlist {}: {e}", allow_path.display()),
                }
            }
        }
    }


    // Disable Codex built-in web search when we have our own search/crawl MCP tools
    // and a SerpAPI key. No point in two crawlers competing.
    if spec.config_dir.format == "toml" {
        let serpapi_in_env = std::env::var("SERPAPI_API_KEY").map_or(false, |v| !v.is_empty());
        let serpapi_env_file = PathBuf::from(workspace_root()).join(".serpapi.env").is_file();
        let has_serpapi = tools.iter().any(|t| t.contains("serpapi"))
            && (serpapi_in_env || serpapi_env_file);
        let has_crawler = tools.iter().any(|t| t.contains("grub") || t.contains("crawl"));
        if has_serpapi && has_crawler {
            // Re-read, inject web_search = "disabled", re-write
            let raw = std::fs::read_to_string(&settings_path).unwrap_or_default();
            if let Ok(mut doc) = raw.parse::<toml_edit::DocumentMut>() {
                doc["web_search"] = toml_edit::value("disabled");
                std::fs::write(&settings_path, doc.to_string())?;
                elog!("[nemesis8-entry] disabled Codex built-in web search (serpapi + grub-crawler available)");
            }
        }
    }

    for extra in &spec.hooks.extra_config_files {
        write_extra_config_file(&provider_dir, extra)?;
    }

    // Auto-inject the Hyperia HTTP server ONLY when the workspace doesn't already
    // wire hyperia itself (the hyperia-mcp.py stdio shim or the `hyperia` registry
    // server) — and NEVER for http_mcp_unsupported providers: their connector
    // rejects any HTTP form, and the adapt step above already auto-added the
    // stdio shim for them. Injection uses the provider's own schema
    // (config::inject_hyperia_server: codex TOML / claude / opencode / gemini).
    let hyperia_already = tools.iter().any(|t| {
        let s = t.trim_end_matches(".py");
        s == "hyperia" || s == "hyperia-mcp"
    });
    if !spec.config_dir.mcp_key.is_empty()
        && !hyperia_already
        && !spec.config_dir.http_mcp_unsupported
    {
        if let Some(hyperia_url) = probe_hyperia() {
            if let Err(e) = inject_hyperia_mcp(&settings_path, spec, &hyperia_url) {
                elog!("[nemesis8-entry] warning: could not inject Hyperia MCP: {e}");
            } else {
                elog!("[nemesis8-entry] Hyperia MCP connected at {hyperia_url}");
            }
        }
    }

    // Reconcile the provider's per-tool schema cache to the config we just wrote.
    // antigravity-cli keeps `<provider_dir>/mcp/<server>/` schema dirs and does NOT
    // drop them when a server leaves the config, so removed tools (e.g. the old
    // gnosis-* family) keep showing in its plugin list. No-op for providers without
    // that cache dir.
    if spec.config_dir.format == "json" && !spec.config_dir.mcp_key.is_empty() {
        if let Err(e) = prune_mcp_schema_cache(&provider_dir, &settings_path, &spec.config_dir.mcp_key) {
            elog!("[nemesis8-entry] warning: could not prune MCP schema cache: {e}");
        }
    }

    // Mirror the finished config to any additional paths this provider also
    // reads/merges (config_dir.mirror_paths, relative to HOME). antigravity MERGES
    // ~/.gemini/config/mcp_config.json on top of its own dir, and on Windows its
    // execution sandbox reads ONLY that copy — so it must hold the CURRENT config,
    // not a swept/empty file (else tools register in the UI but the sandbox is
    // blind). Done LAST so the mirror captures the fully-written settings_path
    // (after danger-merge, allowlist, hyperia inject). The write truncates, so a
    // stale prior copy can't strand servers.
    if !is_isolated && !spec.config_dir.mirror_paths.is_empty() && settings_path.is_file() {
        let final_content = std::fs::read(&settings_path)?;
        for mirror in &spec.config_dir.mirror_paths {
            let dest = PathBuf::from(CODEX_HOME).join(mirror);
            if let Some(parent) = dest.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::write(&dest, &final_content) {
                Ok(()) => elog!("[nemesis8-entry] mirrored {} config -> {mirror}", spec.name),
                Err(e) => elog!("[nemesis8-entry] warning: could not mirror config to {}: {e}", dest.display()),
            }
        }
    }

    // Enumerate the local daemon's models on THIS path too. This call only
    // existed in the MCP-less branch above — but opencode always carries MCP
    // servers (the built-ins), so its launches never re-enumerated: the model
    // list in its config was a fossil from a weeks-old launch, silently carried
    // forward by the merge. A freshly pulled model (glm-5.2) never appeared,
    // and opencode rejects un-enumerated models — so the launch flag
    // `--model ollama/glm-5.2:cloud` was discarded and it fell back to its own
    // default. Enumeration must run wherever the config is written.
    write_local_models(spec, &provider_dir)?;
    write_launch_model_to_config(spec, &provider_dir, is_isolated)?;

    elog!(
        "[nemesis8-entry] wrote {} config with {} MCP tools",
        spec.name,
        tools.len()
    );

    Ok(())
}

/// Drop stale per-tool schema-cache dirs (`<provider_dir>/mcp/<server>/`) that are
/// no longer in the written config. antigravity-cli builds its plugin list from these
/// dirs and never removes them on its own, so a tool removed from `.nemesis8.toml`
/// (or from the image) otherwise keeps appearing. Safe no-op when the cache dir is
/// absent; never prunes when the active set is empty (guards against a parse hiccup
/// wiping the whole cache).
fn prune_mcp_schema_cache(
    provider_dir: &Path,
    settings_path: &Path,
    mcp_key: &str,
) -> anyhow::Result<()> {
    let cache_dir = provider_dir.join("mcp");
    if !cache_dir.is_dir() {
        return Ok(());
    }
    let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(settings_path)?)?;
    let active: std::collections::HashSet<String> = doc
        .get(mcp_key)
        .and_then(|v| v.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    if active.is_empty() {
        return Ok(());
    }
    for entry in std::fs::read_dir(&cache_dir)? {
        let entry = entry?;
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !active.contains(&name) {
            let _ = std::fs::remove_dir_all(entry.path());
            elog!("[nemesis8-entry] pruned stale MCP schema cache: {name}");
        }
    }
    Ok(())
}

fn write_extra_config_file(provider_dir: &Path, kind: &str) -> anyhow::Result<()> {
    let ws = workspace_root();
    let ws_name = std::path::Path::new(&ws)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");

    match kind {
        "projects" => {
            let path = provider_dir.join("projects.json");
            let mut map = serde_json::Map::new();
            map.insert("/workspace".to_string(), serde_json::json!("workspace"));
            if ws != "/workspace" {
                map.insert(ws.clone(), serde_json::json!(ws_name));
            }
            let json = serde_json::json!({"projects": serde_json::Value::Object(map)});
            std::fs::write(&path, serde_json::to_string_pretty(&json)?)?;
        }
        "trustedFolders" => {
            let path = provider_dir.join("trustedFolders.json");
            let mut trust = serde_json::Map::new();
            trust.insert("/workspace".to_string(), serde_json::json!("TRUST_FOLDER"));
            trust.insert("/".to_string(), serde_json::json!("TRUST_PARENT"));
            if ws != "/workspace" {
                trust.insert(ws, serde_json::json!("TRUST_FOLDER"));
            }
            std::fs::write(
                &path,
                serde_json::to_string(&serde_json::Value::Object(trust))?,
            )?;
        }
        other => {
            elog!("[nemesis8-entry] unknown extra config type: {other}");
        }
    }
    Ok(())
}

/// Generic API key resolver
fn resolve_api_key_generic(def: &ProviderDef) {
    let spec = &def.provider;
    let key_spec = &spec.api_keys;

    for var in &key_spec.chain {
        if let Ok(val) = std::env::var(var) {
            if !val.is_empty() {
                if let Some(ref target) = key_spec.target {
                    if var != target {
                        unsafe { std::env::set_var(target, &val); }
                    }
                }
                if key_spec.write_to_config {
                    write_codex_api_key(&val);
                }
                return;
            }
        }
    }

    if key_spec.optional {
        elog!(
            "[nemesis8-entry] info: no API key set for {} (OAuth or login may be used)",
            spec.name
        );
    } else if !key_spec.chain.is_empty() {
        elog!(
            "[nemesis8-entry] info: no API key set for {} (checked: {})",
            spec.name,
            key_spec.chain.join(", ")
        );
    }
}

/// Generic CLI updater — only called for interactive sessions.
/// Skips the npm update if it ran successfully within the last hour
/// (stamp stored in CODEX_HOME so it persists across container restarts).
fn update_cli_generic(def: &ProviderDef) {
    let spec = &def.provider;
    // Skip when install_package is None OR an empty string. Empty-string
    // means "this provider doesn't install via npm" (e.g. antigravity, which
    // uses a curl installer). Without this check, format!() builds the
    // invalid package name "@latest" and npm fails with EINVALIDTAGNAME.
    let package = match &spec.install_package {
        Some(pkg) if !pkg.is_empty() => format!("{pkg}@latest"),
        _ => return,
    };

    let stamp = PathBuf::from(CODEX_HOME).join(format!(".update-{}", spec.name));
    if let Ok(meta) = std::fs::metadata(&stamp) {
        if let Ok(age) = meta.modified().and_then(|m| m.elapsed().map_err(|e| std::io::Error::other(e))) {
            if age < Duration::from_secs(3600) {
                return;
            }
        }
    }

    elog!("[nemesis8-entry] updating {} CLI to latest", spec.name);
    let status = Command::new("npm")
        .args(["install", "-g", &package])
        .stdout(std::process::Stdio::null())
        .status();

    match status {
        Ok(s) if s.success() => {
            elog!("[nemesis8-entry] {} CLI updated", spec.name);
            let _ = std::fs::write(&stamp, b"");
        }
        Ok(s) => elog!(
            "[nemesis8-entry] warning: npm install exited with code {}",
            s.code().unwrap_or(1)
        ),
        Err(e) => elog!(
            "[nemesis8-entry] warning: failed to update {} CLI: {e}",
            spec.name
        ),
    }
}

/// Generic CLI flag validator
fn validate_cli_flags_generic(def: &ProviderDef, danger: bool) {
    let spec = &def.provider;
    let mut flags_to_check = spec.validation.flags.clone();
    if danger {
        flags_to_check.extend(spec.validation.danger_flags.iter().cloned());
    }

    if flags_to_check.is_empty() {
        return;
    }

    let output = Command::new(&spec.binary).arg("--help").output();

    match output {
        Ok(out) => {
            let help_text = String::from_utf8_lossy(&out.stdout).to_string()
                + &String::from_utf8_lossy(&out.stderr);
            let version = Command::new(&spec.binary)
                .arg("--version")
                .output()
                .ok()
                .map(|v| String::from_utf8_lossy(&v.stdout).trim().to_string())
                .unwrap_or_default();

            if !version.is_empty() {
                elog!("[nemesis8-entry] {} version: {version}", spec.name);
            }

            let mut missing = Vec::new();
            for flag in &flags_to_check {
                if !help_text.contains(flag.as_str()) {
                    missing.push(flag.as_str());
                }
            }

            if missing.is_empty() {
                elog!(
                    "[nemesis8-entry] {} flag check: all {} flags valid",
                    spec.name,
                    flags_to_check.len()
                );
            } else {
                elog!(
                    "[nemesis8-entry] WARNING: {} missing flags: {}",
                    spec.name,
                    missing.join(", ")
                );
                elog!("[nemesis8-entry] these flags may have been renamed or removed");
                elog!("[nemesis8-entry] full --help output:");
                for line in help_text.lines() {
                    elog!("[nemesis8-entry]   {line}");
                }
            }
        }
        Err(e) => {
            elog!(
                "[nemesis8-entry] WARNING: could not run {} --help: {e}",
                spec.binary
            );
        }
    }
}

/// Check whether the provider's binary is actually installed in this image.
/// Returns true if either `which <binary>` succeeds or the binary path is
/// executable when given as an absolute path.
fn provider_binary_installed(def: &ProviderDef) -> bool {
    let bin = &def.provider.binary;

    // Absolute path? Just check executability.
    if bin.starts_with('/') {
        return std::path::Path::new(bin).is_file();
    }

    // Otherwise scan PATH.
    let path = match std::env::var_os("PATH") {
        Some(p) => p,
        None => return false,
    };
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return true;
        }
    }
    false
}

/// When a GitHub token was forwarded from the host (GH_TOKEN/GITHUB_TOKEN),
/// configure git to use it for HTTPS so `git push`/`clone` works — `gh` itself
/// already reads the token directly. Best-effort: no token, or no gh on PATH,
/// is a silent no-op.
fn setup_github_git() {
    let has_token = ["GH_TOKEN", "GITHUB_TOKEN"]
        .iter()
        .any(|k| std::env::var(k).map(|v| !v.trim().is_empty()).unwrap_or(false));
    if !has_token {
        return;
    }
    match Command::new("gh").args(["auth", "setup-git"]).status() {
        Ok(s) if s.success() => {
            elog!("[nemesis8-entry] github: authed via host token; git credential helper configured");
        }
        Ok(_) => elog!(
            "[nemesis8-entry] github: 'gh auth setup-git' failed; gh works but git push over HTTPS may not"
        ),
        Err(e) => elog!("[nemesis8-entry] github: gh not available ({e})"),
    }
}

/// Start a session D-Bus and unlock a gnome-keyring with an empty password.
/// This gives libsecret-using clients a working Secret Service so OAuth
/// tokens (e.g. Antigravity's) can persist to disk under HOME — instead of
/// dying with the container because keyring write failed.
///
/// Best-effort: if dbus-launch or gnome-keyring-daemon aren't on PATH (older
/// images), we log and continue. Providers that don't need keyring won't
/// notice; ones that do will just be back to the previous broken behavior.
fn init_keyring() {
    use std::io::Write;
    use std::process::Stdio;

    let dbus_ok = Command::new("which")
        .arg("dbus-launch")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let kr_ok = Command::new("which")
        .arg("gnome-keyring-daemon")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !dbus_ok || !kr_ok {
        elog!("[nemesis8-entry] keyring not started (dbus-launch or gnome-keyring-daemon missing)");
        return;
    }

    // 1. Start a session D-Bus. dbus-launch prints `NAME=value;` lines.
    let dbus_out = match Command::new("dbus-launch").arg("--sh-syntax").output() {
        Ok(o) if o.status.success() => o,
        _ => {
            elog!("[nemesis8-entry] keyring: dbus-launch failed; continuing without Secret Service");
            return;
        }
    };
    for line in String::from_utf8_lossy(&dbus_out.stdout).lines() {
        if let Some(eq) = line.find('=') {
            let key = line[..eq].trim();
            // dbus-launch emits "export NAME;" lines mixed with assignments — skip them.
            if key.is_empty() || key.contains(' ') {
                continue;
            }
            let val = line[eq + 1..].trim_end_matches(';').trim_matches('\'');
            unsafe { std::env::set_var(key, val); }
        }
    }

    // 2. Start gnome-keyring-daemon with --components=secrets and feed an
    // empty password on stdin so it unlocks (or creates) the keyring file.
    let mut child = match Command::new("gnome-keyring-daemon")
        .args(["--unlock", "--components=secrets"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            elog!("[nemesis8-entry] keyring: gnome-keyring-daemon spawn failed: {e}");
            return;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"\n");
    }
    let out = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => {
            elog!("[nemesis8-entry] keyring: gnome-keyring-daemon wait failed: {e}");
            return;
        }
    };
    // Any extra env vars it prints (e.g. GNOME_KEYRING_CONTROL) — propagate them.
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(eq) = line.find('=') {
            let key = line[..eq].trim();
            if !key.is_empty() && !key.contains(' ') {
                unsafe { std::env::set_var(key, line[eq + 1..].trim()); }
            }
        }
    }

    elog!("[nemesis8-entry] keyring: Secret Service ready (DBUS_SESSION_BUS_ADDRESS set)");
}

/// Spawn nemesis8-monitor as a background subprocess. Tini will reap it
/// when this process tree exits. Best-effort: any failure (binary missing,
/// permission denied) is logged and ignored — the provider must still run.
fn spawn_monitor() {
    use std::process::Stdio;
    let monitor_bin = "/usr/local/bin/nemesis8-monitor";
    if !std::path::Path::new(monitor_bin).is_file() {
        // Older images won't have it; that's fine, just skip.
        elog!("[nemesis8-entry] monitor not installed; skipping telemetry");
        return;
    }
    match Command::new(monitor_bin)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => {
            elog!("[nemesis8-entry] monitor started (pid={})", child.id());
        }
        Err(e) => {
            elog!("[nemesis8-entry] could not start monitor: {e}");
        }
    }
}

/// Tail THIS container's own agent transcript and append a `tool_call` event per
/// tool invocation to the monitor events file (`NEMESIS8_EVENTS_FILE`). The lume
/// OTLP tailer already forwards non-metric events to this agent's lume TI `docs`
/// table, so the agent can then `ti_query` / `lume_search` its own tool history
/// (BASE rules 11–12) — a per-agent, in-container view that needs no gateway.
///
/// Reuses the fleet tool-call engines in `tool_events` (same dialects, same
/// per-file cursor). JSONL dialects only for now (claude/codex/grok/antigravity);
/// db-backed providers (opencode/hermes) are a follow-up. Returns `None` (does
/// not spawn) when the provider has no JSONL tool dialect or no session dirs.
/// Runs until `stop` is set — the caller trips it when the agent exits.
fn sleep_or_stop(stop: &std::sync::atomic::AtomicBool, total: Duration) {
    let step = Duration::from_millis(200);
    let mut waited = Duration::ZERO;
    while waited < total && !stop.load(std::sync::atomic::Ordering::Relaxed) {
        let chunk = step.min(total - waited);
        std::thread::sleep(chunk);
        waited += chunk;
    }
}

struct LiveIndexDebouncer {
    ctx: Option<(&'static str, nemesis8::lume_project::WorkspaceLumePaths)>,
    dirty: bool,
    last_index: std::time::Instant,
}

impl LiveIndexDebouncer {
    fn new(ctx: Option<(&'static str, nemesis8::lume_project::WorkspaceLumePaths)>) -> Self {
        Self {
            ctx,
            dirty: false,
            last_index: std::time::Instant::now(),
        }
    }

    fn note_synced(&mut self, changed: bool) {
        if changed {
            self.dirty = true;
        }
    }

    fn maybe_reindex(&mut self, force_flush: bool) {
        let Some((lume_bin, ref paths)) = self.ctx else {
            return;
        };
        if !self.dirty {
            return;
        }
        if !force_flush && self.last_index.elapsed() < Duration::from_secs(10) {
            return;
        }
        match nemesis8::lume_project::run_locked_lume_index(lume_bin, paths, lume_log_stderr()) {
            Ok(_) => {
                self.dirty = false;
                self.last_index = std::time::Instant::now();
            }
            Err(e) => {
                elog!("[nemesis8-entry] background lume index failed: {e}");
                self.last_index = std::time::Instant::now();
            }
        }
    }
}

fn looks_like_uuid_str(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, &c)| matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
}

/// Extract a canonical session id from a provider session file path (handling
/// grok `<uuid>/chat_history.jsonl`, codex `rollout-...-<uuid>.jsonl`, omp/pi
/// `<ts>_<uuid>.jsonl`, claude/agy `<uuid>.jsonl`/`.pb`, and short 8-hex ids).
fn extract_file_session_id(path: &Path, canonical_file: Option<&str>) -> Option<String> {
    let fname = path.file_name()?.to_str()?;
    if let Some(canon) = canonical_file.filter(|c| !c.is_empty()) {
        if fname == canon {
            return path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty())
                .map(str::to_string);
        }
        return None;
    }
    if !(fname.ends_with(".jsonl") || fname.ends_with(".pb") || fname.ends_with(".db")) {
        return None;
    }
    let stripped = fname
        .trim_end_matches(".jsonl")
        .trim_end_matches(".pb")
        .trim_end_matches(".db");
    if stripped.len() >= 36 {
        let candidate = &stripped[stripped.len() - 36..];
        if looks_like_uuid_str(candidate) {
            return Some(candidate.to_string());
        }
    }
    if let Some((_, short_id)) = stripped.rsplit_once('-') {
        if short_id.len() == 8 && short_id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(short_id.to_string());
        }
    }
    if let Some((_, tail)) = stripped.rsplit_once('_') {
        if nemesis8::session::looks_like_session_id(tail) {
            return Some(tail.to_string());
        }
    }
    (!stripped.is_empty()).then(|| stripped.to_string())
}

fn collect_session_files_sorted(dirs: &[PathBuf], max_depth: usize) -> Vec<(std::time::SystemTime, PathBuf)> {
    let mut out = Vec::new();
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
            let path = entry.path();
            if ft.is_dir() {
                // Skip nested subagent logs so we lock onto the top-level session transcript.
                if path.file_name().and_then(|n| n.to_str()) == Some("subagents") {
                    continue;
                }
                if depth < max_depth {
                    stack.push((path, depth + 1));
                }
            } else if ft.is_file() {
                if let Ok(m) = entry.metadata().and_then(|md| md.modified()) {
                    out.push((m, path));
                }
            }
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out
}

fn resolve_active_file_session(
    dirs: &[PathBuf],
    before: &std::collections::HashSet<String>,
    resumed_session_id: Option<&str>,
    canonical_file: Option<&str>,
    legacy_fallback: bool,
) -> Option<(String, PathBuf)> {
    let files = collect_session_files_sorted(dirs, 8);
    if let Some(rid) = resumed_session_id {
        let mut partial: Option<(String, PathBuf)> = None;
        let rid_lc = rid.to_lowercase();
        for (_, path) in &files {
            let Some(sid) = extract_file_session_id(path, canonical_file) else {
                continue;
            };
            if sid == rid {
                return Some((sid, path.clone()));
            }
            if partial.is_none() && rid.len() >= 4 {
                let sid_lc = sid.to_lowercase();
                if sid_lc.starts_with(&rid_lc) || sid_lc.ends_with(&rid_lc) {
                    partial = Some((sid, path.clone()));
                }
            }
        }
        if partial.is_some() {
            return partial;
        }
        return nemesis8::tool_events::newest_file(dirs, 8).map(|p| {
            let sid = extract_file_session_id(&p, canonical_file).unwrap_or_else(|| rid.to_string());
            (sid, p)
        });
    }

    for (_, path) in &files {
        let Some(sid) = extract_file_session_id(path, canonical_file) else {
            continue;
        };
        if before.contains(&sid) {
            continue;
        }
        let valid_id = canonical_file.is_some() || nemesis8::session::looks_like_session_id(&sid);
        if valid_id {
            return Some((sid, path.clone()));
        }
    }

    if legacy_fallback && before.is_empty() {
        return nemesis8::tool_events::newest_file(dirs, 8).map(|p| {
            let sid = extract_file_session_id(&p, canonical_file).unwrap_or_else(|| {
                p.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string()
            });
            (sid, p)
        });
    }
    None
}

fn find_sqlite_db_in_dirs(
    dirs: &[PathBuf],
    db_file: &str,
    db_parent: &str,
    db_reader: &str,
) -> Option<(PathBuf, String)> {
    if db_file.trim().is_empty() {
        return None;
    }
    dirs.iter()
        .map(|d| d.join(db_file))
        .find(|p| {
            p.is_file()
                && (db_parent.is_empty()
                    || p.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str())
                        == Some(db_parent))
        })
        .map(|p| (p, db_reader.to_string()))
}

/// Tail THIS container's own agent transcript to synthesize `tool_call` events
/// into the monitor events file AND continuously export turns into
/// `<workspace>/.nemesis8/sessions/` with debounced project `lume index` runs.
/// Runs until `stop` is set, then performs one final flush before returning.
fn spawn_tool_tailer(
    provider: String,
    agent_id: String,
    session_dirs: Vec<PathBuf>,
    session_db: Option<(PathBuf, String)>,
    sessions_before: std::collections::HashSet<String>,
    container_ws: String,
    resumed_session_id: Option<String>,
    hooks: nemesis8::provider_def::HooksSpec,
    lume_index_ctx: Option<(&'static str, nemesis8::lume_project::WorkspaceLumePaths)>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    let events_file = std::env::var("NEMESIS8_EVENTS_FILE")
        .unwrap_or_else(|_| format!("/opt/nemesis8/.monitor/events.{agent_id}.jsonl"));
    let sync_ws = lume_index_ctx
        .as_ref()
        .map(|(_, p)| p.workspace.clone())
        .unwrap_or_else(|| PathBuf::from(&container_ws));

    // ── SQLite-backed providers (opencode/opencode2/hermes): isolate THIS agent's
    //    own session by resumed id or session-id diff against launch snapshot. ──
    if session_db.is_some() || !hooks.session_db_file.trim().is_empty() {
        let dirs = session_dirs;
        let before = sessions_before;
        let cws = container_ws;
        let db = session_db;
        let db_file = hooks.session_db_file;
        let db_parent = hooks.session_db_parent;
        let db_reader = hooks.session_db_reader;
        return Some(std::thread::spawn(move || {
            use std::sync::atomic::Ordering;
            let mut tailer = nemesis8::tool_events::SqliteToolTailer::new();
            let mut debouncer = LiveIndexDebouncer::new(lume_index_ctx);
            let mut session_id = resumed_session_id.clone();
            let mut resolved_db = db;

            let mut tick = |tailer: &mut nemesis8::tool_events::SqliteToolTailer,
                            debouncer: &mut LiveIndexDebouncer| {
                if resolved_db.is_none() {
                    resolved_db = find_sqlite_db_in_dirs(&dirs, &db_file, &db_parent, &db_reader);
                }
                let Some((ref db_path, ref reader)) = resolved_db else {
                    return;
                };
                if !db_path.is_file() {
                    return;
                }
                if session_id.is_none() {
                    let now = snapshot_session_ids(&dirs, resolved_db.as_ref(), &cws);
                    session_id = now
                        .difference(&before)
                        .find(|id| nemesis8::session::looks_like_session_id(id))
                        .cloned();
                }
                let Some(sid) = session_id.as_deref() else {
                    return;
                };
                let events = tailer.poll(db_path, reader, sid, &agent_id);
                append_tool_events(&events_file, &events);
                match nemesis8::session_export::sync_active_session(
                    &sync_ws,
                    &provider,
                    sid,
                    None,
                    Some((db_path.as_path(), reader.as_str())),
                ) {
                    Ok(changed) => debouncer.note_synced(changed),
                    Err(e) => elog!("[nemesis8-entry] session export error ({provider}/{sid}): {e}"),
                }
            };

            while !stop.load(Ordering::Relaxed) {
                sleep_or_stop(&stop, Duration::from_secs(3));
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                tick(&mut tailer, &mut debouncer);
                debouncer.maybe_reindex(false);
            }
            tick(&mut tailer, &mut debouncer);
            debouncer.maybe_reindex(true);
        }));
    }

    // ── File / JSONL transcript providers (claude/codex/grok/antigravity/omp/pi/sakana
    //    and any session-capable JSONL provider even without a tool_dialect). ──
    let dialect = nemesis8::tool_events::tool_dialect(&provider);
    if (dialect.is_some() || hooks.supports_sessions) && !session_dirs.is_empty() {
        let dirs = session_dirs;
        let before = sessions_before;
        let canonical_file = (!hooks.session_canonical_file.is_empty())
            .then_some(hooks.session_canonical_file);
        return Some(std::thread::spawn(move || {
            use std::sync::atomic::Ordering;
            let mut tailer = nemesis8::tool_events::ToolCallTailer::new();
            let mut debouncer = LiveIndexDebouncer::new(lume_index_ctx);
            let mut active: Option<(String, PathBuf)> = None;

            let mut tick = |tailer: &mut nemesis8::tool_events::ToolCallTailer,
                            debouncer: &mut LiveIndexDebouncer| {
                if active.is_none() {
                    active = resolve_active_file_session(
                        &dirs,
                        &before,
                        resumed_session_id.as_deref(),
                        canonical_file.as_deref(),
                        dialect.is_some(),
                    );
                }
                let Some((ref sid, ref session_file)) = active else {
                    return;
                };
                let transcript = nemesis8::tool_events::tool_transcript_path(
                    &provider,
                    session_file,
                    sid,
                );
                if let Some(d) = dialect {
                    let events = tailer.poll(&transcript, d, &agent_id);
                    append_tool_events(&events_file, &events);
                }
                if !before.contains(sid) || resumed_session_id.is_some() {
                    match nemesis8::session_export::sync_active_session(
                        &sync_ws,
                        &provider,
                        sid,
                        Some(&transcript),
                        None,
                    ) {
                        Ok(changed) => debouncer.note_synced(changed),
                        Err(e) => elog!("[nemesis8-entry] session export error ({provider}/{sid}): {e}"),
                    }
                }
            };

            while !stop.load(Ordering::Relaxed) {
                sleep_or_stop(&stop, Duration::from_secs(3));
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                tick(&mut tailer, &mut debouncer);
                debouncer.maybe_reindex(false);
            }
            tick(&mut tailer, &mut debouncer);
            debouncer.maybe_reindex(true);
        }));
    }

    None
}

/// Append synthesized `tool_call` events to the monitor events file; the OTLP
/// tailer forwards them into the agent's own lume `docs` table. Best-effort:
/// a closed/unwritable file just drops the batch, never crashing the tailer.
fn append_tool_events(events_file: &str, events: &[serde_json::Value]) {
    use std::io::Write;
    if events.is_empty() {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(events_file)
    {
        for ev in events {
            if let Ok(line) = serde_json::to_string(ev) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
}

/// Lume's own chatter — `lume serve` logs, and especially the per-page PDF
/// extraction warnings from `lume index` (image-only pages, encrypted PDFs:
/// thousands of lines on a big library) — is noise in an agent's TUI. Route it
/// to a log file under the lume dir instead of inheriting the container's
/// terminal, so the agent keeps a clean screen and the detail is still on disk.
fn lume_log_stderr() -> std::process::Stdio {
    let log_path = "/opt/nemesis8/lume/lume.log";
    // Bound shared log growth across long-lived containers (POSIX rename keeps
    // existing open fds valid while new runs write to a fresh file).
    if let Ok(meta) = std::fs::metadata(log_path) {
        if meta.len() > 16 * 1024 * 1024 {
            let _ = std::fs::rename(log_path, "/opt/nemesis8/lume/lume.log.1");
        }
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map(std::process::Stdio::from)
        .unwrap_or_else(|_| std::process::Stdio::null())
}

struct PendingLume {
    child: std::process::Child,
    lume_bin: &'static str,
    ti_enabled: bool,
    paths: nemesis8::lume_project::WorkspaceLumePaths,
}

#[derive(Debug, PartialEq, Eq)]
enum LumeReadyOutcome {
    Ready,
    Exited(Option<i32>),
    TimedOut,
}

/// Poll `probe_health` until `lume serve` answers HTTP 200 on `:5863/health`,
/// `check_exited` reports the child process died, or `timeout` elapses. Using
/// `/health` (rather than a bare TCP connect-and-drop) verifies the HTTP router
/// is serving after TI WAL replay without logging `Broken pipe` on `:5863`.
fn wait_for_lume_health<P, E>(
    timeout: Duration,
    poll_interval: Duration,
    mut probe_health: P,
    mut check_exited: E,
) -> LumeReadyOutcome
where
    P: FnMut() -> bool,
    E: FnMut() -> Option<Option<i32>>,
{
    let start = std::time::Instant::now();
    loop {
        if probe_health() {
            return LumeReadyOutcome::Ready;
        }
        if let Some(code) = check_exited() {
            return LumeReadyOutcome::Exited(code);
        }
        let elapsed = start.elapsed();
        if elapsed >= timeout {
            return LumeReadyOutcome::TimedOut;
        }
        std::thread::sleep(poll_interval.min(timeout - elapsed));
    }
}

/// Spawn `lume serve` early in boot so its TI store open / WAL replay runs in
/// parallel with config + MCP setup. Call [`finish_lume_startup`] before
/// launching the agent CLI to await `:5863/health`, backfill workspace sessions,
/// kick off `lume index`, and start the OTLP tailer. Gated on `/usr/local/bin/lume`.
fn spawn_lume() -> Option<PendingLume> {
    let lume_bin = "/usr/local/bin/lume";
    if !std::path::Path::new(lume_bin).is_file() {
        return None;
    }

    if let Err(e) = std::fs::create_dir_all("/opt/nemesis8/lume") {
        elog!("[nemesis8-entry] could not create lume dir: {e}");
    }

    let paths = nemesis8::lume_project::prepare_workspace_lume(&workspace_root());
    if let Err(e) = std::fs::create_dir_all(&paths.serve_cwd) {
        elog!(
            "[nemesis8-entry] could not create project lume cwd {}: {e}",
            paths.serve_cwd.display()
        );
    }

    use std::process::Stdio;
    let ti_enabled = std::env::var("NEMESIS8_LUME_TI")
        .map(|v| !(v == "0" || v.eq_ignore_ascii_case("false")))
        .unwrap_or(true);
    let agent_id = std::env::var("NEMESIS8_AGENT_ID").unwrap_or_else(|_| "nemesis8-agent".to_string());
    let ti_store = format!("/opt/nemesis8/lume/telemetry/{agent_id}");
    let mut serve_args: Vec<&str> = vec!["serve"];
    if ti_enabled {
        if let Err(e) = std::fs::create_dir_all(&ti_store) {
            elog!("[nemesis8-entry] could not create lume ti-store {ti_store}: {e}");
        }
        serve_args.extend(["--ti-store", ti_store.as_str(), "--otlp"]);
    }
    match Command::new(lume_bin)
        .args(&serve_args)
        .current_dir(&paths.serve_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(lume_log_stderr())
        .spawn()
    {
        Ok(child) => {
            elog!(
                "[nemesis8-entry] lume serve started (pid={}, {}, cwd={})",
                child.id(),
                if ti_enabled { "TI telemetry on" } else { "search-only" },
                paths.serve_cwd.display()
            );
            Some(PendingLume {
                child,
                lume_bin,
                ti_enabled,
                paths,
            })
        }
        Err(e) => {
            elog!("[nemesis8-entry] could not start lume serve: {e}");
            None
        }
    }
}

/// Wait for `lume serve` to accept HTTP requests on `127.0.0.1:5863/health`
/// before the agent starts its MCP handshake, then backfill prior workspace
/// sessions, run locked project indexing, and start the OTLP tailer.
fn finish_lume_startup(mut pending: PendingLume) {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(250))
        .build()
        .ok();
    let outcome = wait_for_lume_health(
        Duration::from_secs(30),
        Duration::from_millis(100),
        || {
            client
                .as_ref()
                .and_then(|c| c.get("http://127.0.0.1:5863/health").send().ok())
                .is_some_and(|r| r.status().is_success())
        },
        || pending.child.try_wait().ok().flatten().map(|s| s.code()),
    );

    match outcome {
        LumeReadyOutcome::Ready => {
            Box::leak(Box::new(pending.child));
        }
        LumeReadyOutcome::Exited(code) => {
            elog!(
                "[nemesis8-entry] warning: lume serve exited before :5863 became ready (code {:?}); see /opt/nemesis8/lume/lume.log",
                code
            );
            return;
        }
        LumeReadyOutcome::TimedOut => {
            elog!(
                "[nemesis8-entry] warning: lume serve still warming up after 30s; continuing launch"
            );
            Box::leak(Box::new(pending.child));
        }
    }

    let lume_bin = pending.lume_bin;
    let paths = pending.paths;
    std::thread::spawn(move || {
        let ws = workspace_root();
        let host_ws = std::env::var("NEMESIS8_HOST_WORKSPACE")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let backfilled = nemesis8::session_export::backfill_workspace_sessions(
            Path::new(CODEX_HOME),
            &paths.workspace,
            host_ws.as_deref(),
            &ws,
            25,
        );
        if backfilled > 0 {
            elog!(
                "[nemesis8-entry] backfilled {backfilled} workspace session(s) into {}",
                paths.workspace.display()
            );
        }
        elog!(
            "[nemesis8-entry] indexing workspace {} (db={}) with lume in background",
            paths.workspace.display(),
            paths.index_db.display()
        );
        match nemesis8::lume_project::run_locked_lume_index(lume_bin, &paths, lume_log_stderr()) {
            Ok(status) => {
                elog!("[nemesis8-entry] lume index completed: {status}");
            }
            Err(e) => {
                elog!("[nemesis8-entry] lume index failed: {e}");
            }
        }
    });

    // Only tail → OTLP when TI is on; otherwise there's no receiver and it would
    // just spam a dead :5863 every 3s.
    if pending.ti_enabled {
        spawn_lume_otlp_tailer();
    }
}

fn spawn_lume_otlp_tailer() {
    std::thread::spawn(|| {
        let agent_id = std::env::var("NEMESIS8_AGENT_ID").unwrap_or_else(|_| "nemesis8-agent".to_string());
        let events_path = std::env::var("NEMESIS8_EVENTS_FILE").map(std::path::PathBuf::from).unwrap_or_else(|_| {
            let per_agent = format!("/opt/nemesis8/.monitor/events.{agent_id}.jsonl");
            std::path::PathBuf::from(per_agent)
        });

        let metrics_url = "http://127.0.0.1:5863/v1/metrics";
        let logs_url = "http://127.0.0.1:5863/v1/logs";

        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap_or_default();

        let mut cursor: u64 = 0;
        // `sink_down` = we've already warned for the current outage (so the
        // warning is one-shot, not once-per-3s). `backoff_secs` grows while the
        // receiver is down so a dead :5863 isn't hammered every 3s.
        let mut sink_down = false;
        let mut backoff_secs: u64 = 3;
        // Start at the file's TAIL, not byte 0. The events file lives on the
        // shared /opt/nemesis8 mount and container names recur, so a new
        // container often inherits hours/days of a previous one's history;
        // replaying it as one batch spans far past lume TI's repair window and
        // lume refuses it (503 "OTLP persistence failed"). Only push what this
        // run produces.
        let mut initialized = false;

        loop {
            std::thread::sleep(std::time::Duration::from_secs(backoff_secs));
            // Agent exited → stop quietly so the push loop never prints over the
            // exit menu.
            if OTLP_TAILER_STOP.load(Ordering::Relaxed) {
                return;
            }

            let target_path = if events_path.is_file() {
                events_path.clone()
            } else {
                let shared = std::path::PathBuf::from("/opt/nemesis8/.monitor/events.jsonl");
                if shared.is_file() {
                    shared
                } else {
                    continue;
                }
            };

            let mut f = match std::fs::File::open(&target_path) {
                Ok(file) => file,
                Err(_) => continue,
            };

            let meta = match f.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };

            let len = meta.len();
            if !initialized {
                cursor = len;
                initialized = true;
                continue;
            }
            if len < cursor {
                cursor = 0;
            }
            if len == cursor {
                continue;
            }

            use std::io::{Read, Seek, SeekFrom};
            if f.seek(SeekFrom::Start(cursor)).is_err() {
                continue;
            }

            let to_read = (len - cursor).min(8 * 1024 * 1024) as usize;
            let mut buf = vec![0u8; to_read];
            let n = match f.read(&mut buf) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            buf.truncate(n);

            let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
                continue;
            };

            let valid_slice = &buf[..=last_nl];
            let text = String::from_utf8_lossy(valid_slice);

            let mut metric_points_cpu = Vec::new();
            let mut metric_points_mem = Vec::new();
            let mut metric_points_net_rx = Vec::new();
            let mut metric_points_net_tx = Vec::new();
            let mut token_points: Vec<(u64, serde_json::Value)> = Vec::new();
            let mut log_records = Vec::new();

            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                for de_res in serde_json::Deserializer::from_str(trimmed).into_iter::<serde_json::Value>() {
                    let Ok(event) = de_res else { continue };
                    let Some(obj) = event.as_object() else { continue };

                    let kind = obj.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                    let ts = obj.get("ts").and_then(|v| v.as_u64()).unwrap_or(0);
                    let time_unix_nano = format!("{}000000000", ts);

                    if kind == "metric" {
                        if let Some(cpu) = obj.get("cpu_pct").and_then(|v| v.as_f64()).filter(|n| n.is_finite()) {
                            metric_points_cpu.push(serde_json::json!({
                                "timeUnixNano": time_unix_nano,
                                "asDouble": cpu
                            }));
                        }
                        if let Some(mem) = obj.get("mem_used_kb").and_then(|v| v.as_f64()).or_else(|| obj.get("mem_used_kb").and_then(|v| v.as_u64()).map(|n| n as f64)).filter(|n| n.is_finite()) {
                            metric_points_mem.push(serde_json::json!({
                                "timeUnixNano": time_unix_nano,
                                "asDouble": mem
                            }));
                        }
                        if let Some(rx) = obj.get("net_rx_bps").and_then(|v| v.as_f64()).or_else(|| obj.get("net_rx_bps").and_then(|v| v.as_u64()).map(|n| n as f64)).filter(|n| n.is_finite()) {
                            metric_points_net_rx.push(serde_json::json!({
                                "timeUnixNano": time_unix_nano,
                                "asDouble": rx
                            }));
                        }
                        if let Some(tx) = obj.get("net_tx_bps").and_then(|v| v.as_f64()).or_else(|| obj.get("net_tx_bps").and_then(|v| v.as_u64()).map(|n| n as f64)).filter(|n| n.is_finite()) {
                            metric_points_net_tx.push(serde_json::json!({
                                "timeUnixNano": time_unix_nano,
                                "asDouble": tx
                            }));
                        }
                    } else if kind == "tokens" {
                        let mut attrs = Vec::new();
                        if let Some(m) = obj.get("model").and_then(|v| v.as_str()) {
                            attrs.push(serde_json::json!({ "key": "model", "value": { "stringValue": m } }));
                        }
                        if let Some(inp) = obj.get("input").and_then(|v| v.as_u64()).filter(|&n| n > 0) {
                            let mut inp_attrs = attrs.clone();
                            inp_attrs.push(serde_json::json!({ "key": "type", "value": { "stringValue": "input" } }));
                            token_points.push((ts, serde_json::json!({
                                "timeUnixNano": time_unix_nano,
                                "asInt": inp.to_string(),
                                "attributes": inp_attrs
                            })));
                        }
                        if let Some(out) = obj.get("output").and_then(|v| v.as_u64()).filter(|&n| n > 0) {
                            let mut out_attrs = attrs.clone();
                            out_attrs.push(serde_json::json!({ "key": "type", "value": { "stringValue": "output" } }));
                            token_points.push((ts, serde_json::json!({
                                "timeUnixNano": time_unix_nano,
                                "asInt": out.to_string(),
                                "attributes": out_attrs
                            })));
                        }
                        if let Some(cnt) = obj.get("tokens").and_then(|v| v.as_u64()).filter(|&n| n > 0) {
                            token_points.push((ts, serde_json::json!({
                                "timeUnixNano": time_unix_nano,
                                "asInt": cnt.to_string(),
                                "attributes": attrs
                            })));
                        }
                    } else {
                        let mut attrs = Vec::new();
                        for (k, v) in obj {
                            if k == "kind" || k == "ts" || k == "agent_id" {
                                continue;
                            }
                            let val_obj = match v {
                                serde_json::Value::String(s) => serde_json::json!({ "stringValue": s }),
                                serde_json::Value::Number(n) => {
                                    if let Some(i) = n.as_i64() {
                                        serde_json::json!({ "intValue": i.to_string() })
                                    } else if let Some(f) = n.as_f64() {
                                        serde_json::json!({ "doubleValue": f })
                                    } else {
                                        serde_json::json!({ "stringValue": n.to_string() })
                                    }
                                }
                                serde_json::Value::Bool(b) => serde_json::json!({ "boolValue": b }),
                                other => serde_json::json!({ "stringValue": other.to_string() }),
                            };
                            attrs.push(serde_json::json!({ "key": k, "value": val_obj }));
                        }

                        let mut record = serde_json::json!({
                            "timeUnixNano": time_unix_nano,
                            "eventName": kind,
                            "attributes": attrs,
                        });

                        // `summary` is the searchable body for synthesized events
                        // (tool_call: "<tool> <args preview>"), so lume's docs
                        // `match(body, …)` finds them — not just msg/line events.
                        let body = obj
                            .get("msg")
                            .or_else(|| obj.get("line"))
                            .or_else(|| obj.get("summary"))
                            .and_then(|v| v.as_str());
                        if let Some(b) = body {
                            record["body"] = serde_json::json!({ "stringValue": b });
                        }
                        log_records.push(record);
                    }
                }
            }

            token_points.sort_by_key(|(ts, _)| *ts);
            let token_data_points: Vec<_> = token_points.into_iter().map(|(_, p)| p).collect();

            let mut metrics = Vec::new();
            if !metric_points_cpu.is_empty() {
                metrics.push(serde_json::json!({
                    "name": "cpu_pct",
                    "gauge": { "dataPoints": metric_points_cpu }
                }));
            }
            if !metric_points_mem.is_empty() {
                metrics.push(serde_json::json!({
                    "name": "mem_used_kb",
                    "gauge": { "dataPoints": metric_points_mem }
                }));
            }
            if !metric_points_net_rx.is_empty() {
                metrics.push(serde_json::json!({
                    "name": "net_rx_bps",
                    "gauge": { "dataPoints": metric_points_net_rx }
                }));
            }
            if !metric_points_net_tx.is_empty() {
                metrics.push(serde_json::json!({
                    "name": "net_tx_bps",
                    "gauge": { "dataPoints": metric_points_net_tx }
                }));
            }
            if !token_data_points.is_empty() {
                metrics.push(serde_json::json!({
                    "name": "token.usage",
                    "unit": "{token}",
                    "sum": {
                        "isMonotonic": true,
                        "aggregationTemporality": 1,
                        "dataPoints": token_data_points
                    }
                }));
            }

            let attempted = !metrics.is_empty() || !log_records.is_empty();
            // Split outcomes: lume answered (2xx or a refusal) vs no answer at all.
            let mut http_ok = false;
            let mut http_reject = false;
            let mut transport_err = false;
            let mut fail_detail: Option<String> = None;

            if !metrics.is_empty() {
                let payload = serde_json::json!({
                    "resourceMetrics": [
                        {
                            "resource": {
                                "attributes": [
                                    { "key": "service.name", "value": { "stringValue": "nemesis8" } },
                                    { "key": "service.instance.id", "value": { "stringValue": agent_id } }
                                ]
                            },
                            "scopeMetrics": [
                                {
                                    "scope": { "name": "nemesis8" },
                                    "metrics": metrics
                                }
                            ]
                        }
                    ]
                });

                match client.post(metrics_url).json(&payload).send() {
                    Ok(resp) if resp.status().is_success() => http_ok = true,
                    Ok(resp) => {
                        http_reject = true;
                        fail_detail.get_or_insert_with(|| format!("metrics HTTP {}", resp.status()));
                    }
                    Err(e) => {
                        transport_err = true;
                        fail_detail.get_or_insert_with(|| format!("metrics: {e}"));
                    }
                }
            }

            if !log_records.is_empty() {
                let payload = serde_json::json!({
                    "resourceLogs": [
                        {
                            "resource": {
                                "attributes": [
                                    { "key": "service.name", "value": { "stringValue": "nemesis8" } },
                                    { "key": "service.instance.id", "value": { "stringValue": agent_id } }
                                ]
                            },
                            "scopeLogs": [
                                {
                                    "scope": { "name": "nemesis8" },
                                    "logRecords": log_records
                                }
                            ]
                        }
                    ]
                });

                match client.post(logs_url).json(&payload).send() {
                    Ok(resp) if resp.status().is_success() => http_ok = true,
                    Ok(resp) => {
                        http_reject = true;
                        fail_detail.get_or_insert_with(|| format!("logs HTTP {}", resp.status()));
                    }
                    Err(e) => {
                        transport_err = true;
                        fail_detail.get_or_insert_with(|| format!("logs: {e}"));
                    }
                }
            }

            let reachable = http_ok || http_reject;
            if attempted && transport_err && !reachable {
                // No answer at all: the receiver is down. Keep the cursor so the
                // batch is retried when it returns, warn ONCE per outage, back off.
                TELEMETRY_SINK_DOWN.store(true, Ordering::Relaxed);
                if !sink_down {
                    sink_down = true;
                    elog!(
                        "[nemesis8-entry] telemetry receiver (lume serve on :5863) is unreachable \
                         ({}); backing off. Set NEMESIS8_LUME_TI=0 to disable in-container \
                         telemetry — the agent is unaffected.",
                        fail_detail.as_deref().unwrap_or("no response")
                    );
                }
                backoff_secs = otlp_next_backoff_secs(backoff_secs, true);
            } else {
                // lume answered (or there was nothing to send): this batch is
                // handled, so ALWAYS advance. A refusal is permanent for that
                // batch — retrying it forever is what wedged the old tailer.
                if attempted && http_reject && !http_ok {
                    TELEMETRY_SINK_DOWN.store(true, Ordering::Relaxed);
                    if !sink_down {
                        sink_down = true;
                        elog!(
                            "[nemesis8-entry] lume refused a telemetry batch ({}); dropping it and \
                             continuing. Set NEMESIS8_LUME_TI=0 to disable in-container telemetry.",
                            fail_detail.as_deref().unwrap_or("refused")
                        );
                    }
                } else if attempted && http_ok && sink_down {
                    sink_down = false;
                    TELEMETRY_SINK_DOWN.store(false, Ordering::Relaxed);
                    elog!("[nemesis8-entry] telemetry receiver recovered; resuming push.");
                }
                backoff_secs = otlp_next_backoff_secs(backoff_secs, false);
                cursor += (last_nl + 1) as u64;
            }
        }
    });
}


#[cfg(test)]
mod hermes_startup_tests {
    use super::*;

    #[test]
    fn copies_bundled_plugin_and_preserves_yaml_on_relaunch() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let plugin = temp.path().join("bundled");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(plugin.join("plugin.yaml"), "name: nemesis8\n").unwrap();
        std::fs::write(home.join("config.yaml"),
            "custom_setting: keep\nplugins:\n  enabled: [existing]\n").unwrap();
        let mut def: ProviderDef = toml::from_str(include_str!("../providers/hermes.toml")).unwrap();
        def.provider.config_dir.path = home.to_string_lossy().into_owned();
        def.provider.hooks.bundled_config_dirs.insert(
            "plugins/nemesis8".into(), plugin.to_string_lossy().into_owned());
        let mut config = Config::default();
        // Suppress the live auto-probe; explicit registry entry is rendered normally.
        config.mcp_tools = vec!["hyperia".into()];
        write_provider_config(&def, &config, false).unwrap();
        let path = home.join("config.yaml");
        let doc: serde_json::Value = serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["custom_setting"], "keep");
        assert_eq!(doc["plugins"]["enabled"], serde_json::json!(["existing", "nemesis8"]));
        assert_eq!(doc["model"]["provider"], "ollama");
        assert!(doc["mcp_servers"].is_object());
        assert!(home.join("plugins/nemesis8/plugin.yaml").is_file());
        assert!(std::fs::read_to_string(home.join("SOUL.md")).unwrap().contains("n8-managed"));
        std::fs::write(plugin.join("plugin.yaml"), "name: nemesis8\nversion: 2\n").unwrap();
        write_provider_config(&def, &config, false).unwrap();
        assert!(std::fs::read_to_string(home.join("plugins/nemesis8/plugin.yaml")).unwrap().contains("version: 2"));
        let before = "plugins: [invalid yaml";
        std::fs::write(&path, before).unwrap();
        assert!(write_provider_config(&def, &config, false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }
}

#[cfg(test)]
mod otlp_tailer_tests {
    use super::otlp_next_backoff_secs;

    #[test]
    fn backoff_doubles_while_down_and_caps_at_30() {
        // Healthy: always the steady 3s floor.
        assert_eq!(otlp_next_backoff_secs(3, false), 3);
        assert_eq!(otlp_next_backoff_secs(30, false), 3);
        // Down: double, clamped to [3, 30]; a failure from the 3s steady state
        // must grow, never stay put (else it would keep hammering every 3s).
        assert_eq!(otlp_next_backoff_secs(3, true), 6);
        assert_eq!(otlp_next_backoff_secs(6, true), 12);
        assert_eq!(otlp_next_backoff_secs(12, true), 24);
        assert_eq!(otlp_next_backoff_secs(24, true), 30);
        assert_eq!(otlp_next_backoff_secs(30, true), 30);
        // A sub-floor current value still starts from the 3s floor on failure.
        assert_eq!(otlp_next_backoff_secs(0, true), 6);
    }
}

#[cfg(test)]
mod daemon_model_list_tests {
    use super::{
        apply_model_config_key, cloud_model_id, launch_daemon_model_id, parse_cloud_catalog,
        should_pass_model_flag,
    };

    #[test]
    fn launch_model_with_prefix_maps_to_daemon_id() {
        assert_eq!(
            launch_daemon_model_id(Some("ollama/glm-5.2:cloud"), Some("ollama/")),
            Some("glm-5.2:cloud".to_string())
        );
    }

    #[test]
    fn non_daemon_or_unprefixed_launch_model_is_ignored() {
        // An opencode Zen id is not an Ollama model.
        assert_eq!(launch_daemon_model_id(Some("opencode/deepseek-v4.1-flash"), Some("ollama/")), None);
        assert_eq!(launch_daemon_model_id(Some("ollama/glm-5.2:cloud"), None), None);
        assert_eq!(launch_daemon_model_id(Some("ollama/"), Some("ollama/")), None);
        assert_eq!(launch_daemon_model_id(None, Some("ollama/")), None);
    }

    #[test]
    fn catalog_names_map_to_local_cloud_ids() {
        assert_eq!(cloud_model_id("glm-5.2"), "glm-5.2:cloud");
        assert_eq!(cloud_model_id("deepseek-v4-pro:0813"), "deepseek-v4-pro:0813-cloud");
        assert_eq!(cloud_model_id("gpt-oss:120b"), "gpt-oss:120b-cloud");
    }

    #[test]
    fn catalog_parses_and_skips_junk() {
        let body = r#"{"models":[{"name":"glm-5.2"},{"name":"deepseek-v4-pro:0813"},{"name":"  "},{"size":1}]}"#;
        assert_eq!(
            parse_cloud_catalog(body).unwrap(),
            vec!["glm-5.2:cloud", "deepseek-v4-pro:0813-cloud"]
        );
        assert!(parse_cloud_catalog("not json").is_none());
        assert!(parse_cloud_catalog(r#"{"error":"nope"}"#).is_none());
    }

    #[test]
    fn opencode_toml_declares_the_cloud_catalog() {
        let def: crate::ProviderDef = toml::from_str(include_str!("../providers/opencode.toml")).unwrap();
        let lm = def.provider.local_models.as_ref().expect("opencode has local_models");
        assert_eq!(lm.cloud_catalog_url.as_deref(), Some("https://ollama.com/api/tags"));
        assert!(should_pass_model_flag(&def.provider, true));
        assert!(should_pass_model_flag(&def.provider, false));
    }

    #[test]
    fn opencode2_toml_declares_cloud_catalog_and_config_model_delivery() {
        let def: crate::ProviderDef = toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();
        let lm = def.provider.local_models.as_ref().expect("opencode2 has local_models");
        assert_eq!(lm.cloud_catalog_url.as_deref(), Some("https://ollama.com/api/tags"));
        assert_eq!(def.provider.model.config_key.as_deref(), Some("model"));
        assert!(def.provider.model.exec_only_flag);
        assert!(
            !should_pass_model_flag(&def.provider, true),
            "opencode2 TUI rejects --model; interactive must skip the CLI flag"
        );
        assert!(
            should_pass_model_flag(&def.provider, false),
            "opencode2 run accepts --model in non-interactive mode"
        );
    }

    #[test]
    fn model_config_key_sets_and_clears_without_touching_siblings() {
        let dir = std::env::temp_dir().join(format!("n8-oc2-model-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("opencode.json");
        std::fs::write(
            &path,
            r#"{"permission":"allow","provider":{"ollama":{"name":"Ollama (local)"}}}"#,
        )
        .unwrap();

        apply_model_config_key(&path, "json", "model", Some("ollama/glm-5.3-flash:cloud")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["model"], "ollama/glm-5.3-flash:cloud");
        assert_eq!(v["permission"], "allow");
        assert_eq!(v["provider"]["ollama"]["name"], "Ollama (local)");

        apply_model_config_key(&path, "json", "model", None).unwrap();
        let v2: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(v2.get("model").is_none(), "default launch must clear prior model pick");
        assert_eq!(v2["permission"], "allow");
        assert_eq!(v2["provider"]["ollama"]["name"], "Ollama (local)");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod ergo_overlay_tests {
    use super::*;

    fn lookup_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn json_write_provider_config_preserves_config_defaults_without_clobbering_user_keys() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();

        let mut def: ProviderDef = toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();
        def.provider.config_dir.path = home.to_string_lossy().into_owned();
        // Force OLLAMA_HOST to unreachable port so write_local_models exits fast cleanly.
        def.provider
            .env_overrides
            .insert("OLLAMA_HOST".into(), "http://127.0.0.1:9".into());

        // Seed stale model + user-owned keys (`theme`, custom `provider.anthropic`).
        let cfg_path = home.join("opencode.json");
        std::fs::write(
            &cfg_path,
            serde_json::json!({
                "theme": "gruvbox",
                "model": "stale/previous-model",
                "provider": {
                    "anthropic": { "name": "Custom Anthropic" }
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut config = Config::default();
        config.mcp_tools = vec!["hyperia".into()];
        write_provider_config(&def, &config, true).unwrap();

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(written["$schema"], "https://opencode.ai/config.json");
        assert_eq!(written["theme"], "gruvbox");
        assert_eq!(written["permission"], "allow");
        assert_eq!(written["provider"]["anthropic"]["name"], "Custom Anthropic");
        assert_eq!(written["provider"]["ollama"]["name"], "Ollama (local)");
        assert!(written["mcp"].is_object());
        assert!(
            written.get("model").is_none(),
            "overlay_env provider must clear stale `model` from shared opencode.json"
        );
        assert!(written["provider"].get("bedrock-runtime").is_none());
        assert!(written["provider"].get("boundless").is_none());
    }

    #[test]
    fn overlay_isolates_regions_credentials_and_opencode2_model_pick() {
        let oc1: ProviderDef = toml::from_str(include_str!("../providers/opencode.toml")).unwrap();
        let oc2: ProviderDef = toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();

        // No creds & no launch model -> no overlay env needed on 1.x or 2.x.
        assert!(prepare_provider_overlay(&oc1.provider, None, None, |_| None)
            .unwrap()
            .is_none());
        assert!(prepare_provider_overlay(&oc2.provider, None, None, |_| None)
            .unwrap()
            .is_none());

        // Two concurrent sessions: EU vs US, different models + existing user overlay key.
        let eu = prepare_provider_overlay(
            &oc2.provider,
            Some("bedrock-runtime/global.amazon.ergo-1.0"),
            Some(r#"{"theme":"solarized"}"#),
            lookup_from(&[
                ("AWS_BEARER_TOKEN_BEDROCK", "secret-eu"),
                ("AWS_REGION", "eu-west-1"),
            ]),
        )
        .unwrap()
        .expect("eu overlay");
        assert_eq!(eu.env_name, "OPENCODE_CONFIG_CONTENT");
        assert!(!eu.json.contains("secret-eu"));
        let eu_val: serde_json::Value = serde_json::from_str(&eu.json).unwrap();
        assert_eq!(eu_val["theme"], "solarized");
        assert_eq!(eu_val["model"], "bedrock-runtime/global.amazon.ergo-1.0");
        assert_eq!(
            eu_val["provider"]["bedrock-runtime"]["options"]["baseURL"],
            "https://bedrock-runtime.eu-west-1.amazonaws.com/openai/v1"
        );
        assert_eq!(
            eu_val["provider"]["bedrock-runtime"]["options"]["apiKey"],
            "{env:AWS_BEARER_TOKEN_BEDROCK}"
        );
        assert!(eu_val["provider"]["bedrock-runtime"]["models"]
            .get("us.amazon.ergo-1.0")
            .is_none());

        let us = prepare_provider_overlay(
            &oc1.provider,
            Some("bedrock-runtime/us.amazon.ergo-1.0"),
            None,
            lookup_from(&[
                ("AWS_BEARER_TOKEN_BEDROCK", "secret-us"),
                ("AWS_REGION", "us-east-1"),
            ]),
        )
        .unwrap()
        .expect("us overlay");
        let us_val: serde_json::Value = serde_json::from_str(&us.json).unwrap();
        assert!(
            us_val.get("model").is_none(),
            "opencode 1.x uses --model flag and has no config_key"
        );
        assert_eq!(
            us_val["provider"]["bedrock-runtime"]["options"]["baseURL"],
            "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1"
        );
        assert!(us_val["provider"]["bedrock-runtime"]["models"]
            .get("us.amazon.ergo-1.0")
            .is_some());
    }
}
#[cfg(test)]
mod lume_readiness_tests {
    use super::{wait_for_lume_health, LumeReadyOutcome};
    use std::time::Duration;

    #[test]
    fn immediate_ready_does_not_sleep() {
        let mut polls = 0usize;
        let got = wait_for_lume_health(
            Duration::from_secs(5),
            Duration::from_millis(50),
            || {
                polls += 1;
                true
            },
            || None,
        );
        assert_eq!(got, LumeReadyOutcome::Ready);
        assert_eq!(polls, 1);
    }

    #[test]
    fn waits_for_slow_ti_store_open_then_succeeds() {
        let mut polls = 0usize;
        let got = wait_for_lume_health(
            Duration::from_secs(1),
            Duration::from_millis(5),
            || {
                polls += 1;
                polls >= 4
            },
            || None,
        );
        assert_eq!(got, LumeReadyOutcome::Ready);
        assert_eq!(polls, 4);
    }

    #[test]
    fn child_exit_aborts_wait_immediately() {
        let start = std::time::Instant::now();
        let got = wait_for_lume_health(
            Duration::from_secs(15),
            Duration::from_millis(100),
            || false,
            || Some(Some(1)),
        );
        assert_eq!(got, LumeReadyOutcome::Exited(Some(1)));
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn deadline_elapsing_returns_timed_out() {
        let got = wait_for_lume_health(
            Duration::from_millis(20),
            Duration::from_millis(5),
            || false,
            || None,
        );
        assert_eq!(got, LumeReadyOutcome::TimedOut);
    }
}

#[cfg(test)]
mod cloud_handoff_tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct MockDaemon {
        base_url: String,
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for MockDaemon {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.addr);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn spawn_mock_daemon<F>(handler: F) -> MockDaemon
    where
        F: Fn(&str, &std::collections::HashMap<String, String>) -> (u16, String)
            + Send
            + Sync
            + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut s) = stream else { break };
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                let header_end = loop {
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break None,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos);
                            }
                        }
                    }
                };
                let Some(end) = header_end else { continue };
                let head = String::from_utf8_lossy(&buf[..end]);
                let mut lines = head.split("\r\n");
                let Some(req_line) = lines.next() else { continue };
                let path = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                let mut headers = std::collections::HashMap::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let (status, body) = handler(&path, &headers);
                let reason = if status == 200 { "OK" } else { "Error" };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        MockDaemon {
            base_url: format!("http://{addr}"),
            addr,
            stop,
            handle: Some(handle),
        }
    }

    #[test]
    fn write_local_models_prefers_host_env_over_catalog_and_omits_auth_in_fallback() {
        let cloud_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let saw_auth_on_fallback = Arc::new(AtomicBool::new(false));
        let hits_bg = Arc::clone(&cloud_hits);
        let auth_bg = Arc::clone(&saw_auth_on_fallback);

        let srv = spawn_mock_daemon(move |path, headers| {
            if path == "/api/tags" {
                return (200, r#"{"models":[{"name":"qwen3.5:4b"}]}"#.to_string());
            }
            if path.starts_with("/cloud/tags") {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                if headers.contains_key("authorization") {
                    auth_bg.store(true, Ordering::SeqCst);
                }
                return (200, r#"{"models":[{"name":"kimi-k2.5"}]}"#.to_string());
            }
            (404, "{}".to_string())
        });

        let dir = tempfile::tempdir().unwrap();
        let mut def: ProviderDef =
            toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();
        def.provider
            .env_overrides
            .insert("OLLAMA_HOST".into(), srv.base_url.clone());
        def.provider.model.env_source = "N8_TEST_UNUSED_MODEL_SRC".into();
        def.provider.model.default = None;

        // Case 1: NEMESIS8_OLLAMA_CLOUD_MODELS override (custom test env name) skips /cloud/tags.
        let env_name = "N8_TEST_ENTRY_CLOUD_HANDOFF_MODELS";
        unsafe { std::env::set_var(env_name, "glm-5.2:cloud, gpt-oss:120b-cloud, qwen3.5:4b") };
        def.provider.local_models = Some(nemesis8::provider_def::LocalModelsSpec {
            file: None,
            models_key: "provider.ollama.models".into(),
            shape: "map".into(),
            cloud_catalog_url: Some(format!("{}/cloud/tags", srv.base_url)),
            cloud_models_env: Some(env_name.into()),
            cloud_include_base_aliases: false,
            ..Default::default()
        });
        write_local_models(&def.provider, dir.path()).unwrap();
        unsafe { std::env::remove_var(env_name) };

        assert_eq!(cloud_hits.load(Ordering::SeqCst), 0);
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(&def.provider.config_dir.filename)).unwrap(),
        )
        .unwrap();
        let models = written["provider"]["ollama"]["models"].as_object().unwrap();
        assert!(models.contains_key("qwen3.5:4b"));
        assert!(models.contains_key("glm-5.2:cloud"));
        assert!(models.contains_key("gpt-oss:120b-cloud"));

        // Case 2: Fallback discovery inside container never touches any SSH host key (allow_host_key=false).
        let fake_key = dir.path().join("id_ed25519");
        std::fs::write(&fake_key, "not-read").unwrap();
        def.provider.local_models = Some(nemesis8::provider_def::LocalModelsSpec {
            file: None,
            models_key: "provider.ollama.models".into(),
            shape: "map".into(),
            cloud_catalog_url: Some(format!("{}/cloud/tags", srv.base_url)),
            cloud_auth_key_path: Some(fake_key.to_string_lossy().into_owned()),
            cloud_api_key_env: Some(String::new()),
            cloud_models_env: Some(String::new()),
            cloud_include_base_aliases: false,
            ..Default::default()
        });
        write_local_models(&def.provider, dir.path()).unwrap();
        assert_eq!(cloud_hits.load(Ordering::SeqCst), 1);
        assert!(!saw_auth_on_fallback.load(Ordering::SeqCst));
        let written2: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(&def.provider.config_dir.filename)).unwrap(),
        )
        .unwrap();
        let models2 = written2["provider"]["ollama"]["models"].as_object().unwrap();
        assert!(models2.contains_key("qwen3.5:4b"));
        assert!(models2.contains_key("kimi-k2.5:cloud"));
    }
}

#[cfg(test)]
mod workspace_lume_export_tests {
    use super::{
        extract_file_session_id, resolve_active_file_session, LiveIndexDebouncer,
    };
    use std::collections::HashSet;
    use std::path::Path;

    #[test]
    fn extract_file_session_id_covers_codex_omp_claude_agy_and_grok() {
        assert_eq!(
            extract_file_session_id(
                Path::new("/h/.codex/sessions/2026/rollout-2026-03-10T21-48-42-019cd9b9-3ed0-7860-80f9-ba500208bdde.jsonl"),
                None,
            )
            .as_deref(),
            Some("019cd9b9-3ed0-7860-80f9-ba500208bdde")
        );
        assert_eq!(
            extract_file_session_id(
                Path::new("/h/.omp/agent/sessions/--ws--/2026-08-25T10-00-00_019cd9b9-3ed0-7860-80f9-ba500208bdde.jsonl"),
                None,
            )
            .as_deref(),
            Some("019cd9b9-3ed0-7860-80f9-ba500208bdde")
        );
        assert_eq!(
            extract_file_session_id(
                Path::new("/h/.gemini/antigravity-cli/conversations/29f0caa1-dda9-41e5-91c3-f2176bd9bd6e.pb"),
                None,
            )
            .as_deref(),
            Some("29f0caa1-dda9-41e5-91c3-f2176bd9bd6e")
        );
        assert_eq!(
            extract_file_session_id(
                Path::new("/h/.grok/sessions/29f0caa1-dda9-41e5-91c3-f2176bd9bd6e/chat_history.jsonl"),
                Some("chat_history.jsonl"),
            )
            .as_deref(),
            Some("29f0caa1-dda9-41e5-91c3-f2176bd9bd6e")
        );
        assert_eq!(
            extract_file_session_id(
                Path::new("/h/.grok/sessions/prompt_history.jsonl"),
                Some("chat_history.jsonl"),
            ),
            None
        );
    }

    #[test]
    fn resolve_active_file_session_skips_before_sessions_and_honors_resumed_id() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        let subagents = proj.join("11111111-1111-1111-1111-111111111111/subagents");
        std::fs::create_dir_all(&subagents).unwrap();

        let old_id = "11111111-1111-1111-1111-111111111111";
        let old_file = proj.join(format!("{old_id}.jsonl"));
        std::fs::write(&old_file, "{}\n").unwrap();
        std::fs::write(subagents.join("agent-deadbeef.jsonl"), "{}\n").unwrap();

        let mut before = HashSet::new();
        before.insert(old_id.to_string());

        // Fresh launch must NOT hijack the pre-existing session from `before`.
        assert!(resolve_active_file_session(&[dir.path().to_path_buf()], &before, None, None, true).is_none());

        // Resumed launch finds `old_id` even when it is in `before`.
        let (sid_res, path_res) =
            resolve_active_file_session(&[dir.path().to_path_buf()], &before, Some(old_id), None, true)
                .expect("resumed session found");
        assert_eq!(sid_res, old_id);
        assert_eq!(path_res, old_file);

        // Fresh session appears later -> resolves the new session, ignoring subagents/.
        let new_id = "22222222-2222-2222-2222-222222222222";
        let new_file = proj.join(format!("{new_id}.jsonl"));
        std::fs::write(&new_file, "{}\n").unwrap();
        let (sid_new, path_new) =
            resolve_active_file_session(&[dir.path().to_path_buf()], &before, None, None, true)
                .expect("new session found");
        assert_eq!(sid_new, new_id);
        assert_eq!(path_new, new_file);
    }

    #[test]
    fn live_index_debouncer_defers_until_interval_and_flushes_on_exit() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let tmp = tempfile::tempdir().unwrap();
            let ws = tmp.path().join("ws");
            std::fs::create_dir_all(ws.join(".nemesis8/state")).unwrap();
            let log = tmp.path().join("invocations.log");
            let script = tmp.path().join("mock-lume.sh");
            std::fs::write(
                &script,
                format!("#!/bin/sh\necho \"$*\" >> {}\n", log.display()),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

            let paths = nemesis8::lume_project::WorkspaceLumePaths {
                workspace: ws.clone(),
                serve_cwd: ws.join(".nemesis8"),
                index_db: ws.join(".nemesis8/.lume-index"),
                lock_file: ws.join(".nemesis8/state/lume-index.lock"),
            };
            let script_static: &'static str = Box::leak(script.to_string_lossy().into_owned().into_boxed_str());
            let mut deb = LiveIndexDebouncer::new(Some((script_static, paths)));

            deb.maybe_reindex(true);
            assert!(!log.exists(), "clean debouncer must not index");

            deb.note_synced(true);
            deb.maybe_reindex(false);
            assert!(!log.exists(), "must debounce within 10s window");

            deb.maybe_reindex(true);
            let logged = std::fs::read_to_string(&log).unwrap();
            assert!(logged.contains("index --db"));
            assert!(!ws.join(".nemesis8/state/lume-index.lock").exists());
        }
    }
}

#[cfg(test)]
mod opencode_isolation_tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct ScopedEnv {
        saved: Vec<(String, Option<String>)>,
    }

    impl ScopedEnv {
        fn set(pairs: &[(&str, &str)]) -> Self {
            let mut saved = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                saved.push(((*k).to_string(), std::env::var(k).ok()));
                unsafe {
                    std::env::set_var(k, v);
                }
            }
            Self { saved }
        }
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            for (k, prev) in self.saved.drain(..) {
                match prev {
                    Some(v) => unsafe { std::env::set_var(&k, v) },
                    None => unsafe { std::env::remove_var(&k) },
                }
            }
        }
    }

    #[test]
    fn resolve_isolated_provider_env_binds_state_and_config_dirs_and_honors_overrides() {
        let oc2: ProviderDef = toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();
        let codex: ProviderDef = toml::from_str(include_str!("../providers/codex.toml")).unwrap();

        let defaults = resolve_isolated_provider_env(
            &oc2.provider,
            Path::new("/var/lib/nemesis8/config"),
            Path::new("/var/lib/nemesis8/state"),
            |_| None,
        );
        assert_eq!(
            defaults,
            vec![
                IsolatedEnvBinding {
                    env_name: "XDG_STATE_HOME".into(),
                    dir: PathBuf::from("/var/lib/nemesis8/state"),
                    was_preset: false,
                },
                IsolatedEnvBinding {
                    env_name: "OPENCODE_CONFIG_DIR".into(),
                    dir: PathBuf::from("/var/lib/nemesis8/config/opencode"),
                    was_preset: false,
                },
            ]
        );

        let overridden = resolve_isolated_provider_env(
            &oc2.provider,
            Path::new("/var/lib/nemesis8/config"),
            Path::new("/var/lib/nemesis8/state"),
            |k| match k {
                "XDG_STATE_HOME" => Some("/custom/state".into()),
                "OPENCODE_CONFIG_DIR" => Some("  /custom/oc-cfg  ".into()),
                _ => None,
            },
        );
        assert_eq!(
            overridden,
            vec![
                IsolatedEnvBinding {
                    env_name: "XDG_STATE_HOME".into(),
                    dir: PathBuf::from("/custom/state"),
                    was_preset: true,
                },
                IsolatedEnvBinding {
                    env_name: "OPENCODE_CONFIG_DIR".into(),
                    dir: PathBuf::from("/custom/oc-cfg"),
                    was_preset: true,
                },
            ]
        );

        assert!(resolve_isolated_provider_env(
            &codex.provider,
            Path::new("/var/lib/nemesis8/config"),
            Path::new("/var/lib/nemesis8/state"),
            |_| None,
        )
        .is_empty());
    }

    #[test]
    fn two_concurrent_opencode2_sessions_isolate_mcp_identity_danger_and_preserve_user_files() {
        let _guard = ENV_LOCK.lock().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let shared_dir = temp.path().join("shared-home/opencode");
        let isolated_a = temp.path().join("container-a/config/opencode");
        let isolated_b = temp.path().join("container-b/config/opencode");
        std::fs::create_dir_all(shared_dir.join("commands")).unwrap();
        std::fs::create_dir_all(shared_dir.join("node_modules/my-plugin")).unwrap();

        // Populate shared /opt/nemesis8/opencode with user customizations PLUS
        // toxic stale generated keys from a pre-isolation session.
        let shared_cfg_raw = serde_json::to_string_pretty(&serde_json::json!({
            "$schema": "https://opencode.ai/config.json",
            "theme": "gruvbox",
            "keybinds": { "leader": "ctrl+x" },
            "permission": "allow",
            "model": "ollama/stale-model",
            "mcp": {
                "stale-ghost": {
                    "type": "remote",
                    "url": "http://127.0.0.1:9999/mcp",
                    "enabled": true
                }
            },
            "provider": {
                "anthropic": {
                    "name": "Custom Anthropic",
                    "options": { "baseURL": "https://proxy.example/v1" }
                },
                "ollama": {
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "Ollama (local)",
                    "options": { "baseURL": "http://127.0.0.1:11434/v1" },
                    "models": { "fossil-model": { "name": "fossil" } }
                },
                "bedrock-runtime": {
                    "name": "Stale Bedrock"
                }
            }
        }))
        .unwrap();
        std::fs::write(shared_dir.join("opencode.json"), &shared_cfg_raw).unwrap();
        std::fs::write(shared_dir.join("cli.json"), r#"{"tui":{"scroll_speed":3}}"#).unwrap();
        std::fs::write(
            shared_dir.join("opencode.jsonc"),
            "// user comment\n{\"autoupdate\": false}\n",
        )
        .unwrap();
        std::fs::write(shared_dir.join("commands/review.md"), "# Review\n").unwrap();
        std::fs::write(
            shared_dir.join("node_modules/my-plugin/index.js"),
            "export default {};\n",
        )
        .unwrap();
        std::fs::write(
            shared_dir.join("service.json"),
            r#"{"password":"shared-stale-daemon-pw"}"#,
        )
        .unwrap();
        std::fs::write(
            shared_dir.join("AGENTS.md"),
            "<!-- n8-managed: old -->\nOLD MANAGED PROMPT\n",
        )
        .unwrap();

        let mut def: ProviderDef =
            toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();
        def.provider
            .env_overrides
            .insert("OLLAMA_HOST".into(), "http://127.0.0.1:9".into());

        // Session A: /workspace/nemesis8, danger=true, agent alpha, blender + custom URL 7001.
        {
            let _env_a = ScopedEnv::set(&[
                ("NEMESIS8_AGENT_ID", "n8-agent-alpha"),
                ("HYPERIA_AGENT_TOKEN", "hyp_agent_alpha"),
                ("HYPERIA_PANE", "%11"),
                ("NEMESIS8_AUTH_TOKEN", "gw_tok_alpha"),
            ]);
            let cfg_a = Config {
                mcp_tools: vec![
                    "hyperia".into(),
                    "blender".into(),
                    "http://127.0.0.1:7001/mcp".into(),
                ],
                disabled_builtins: vec!["shivvr".into()],
                ..Default::default()
            };
            write_provider_config_with_dirs(&def, &cfg_a, true, &shared_dir, &isolated_a).unwrap();
        }

        // Session B starts AFTER Session A in /workspace/hn, danger=false, agent bravo, URL 7002.
        {
            let _env_b = ScopedEnv::set(&[
                ("NEMESIS8_AGENT_ID", "n8-agent-bravo"),
                ("HYPERIA_AGENT_TOKEN", "hyp_agent_bravo"),
                ("HYPERIA_PANE", "%22"),
                ("NEMESIS8_AUTH_TOKEN", "gw_tok_bravo"),
            ]);
            let cfg_b = Config {
                mcp_tools: vec!["hyperia".into(), "http://127.0.0.1:7002/mcp".into()],
                disabled_builtins: vec!["ask".into()],
                ..Default::default()
            };
            write_provider_config_with_dirs(&def, &cfg_b, false, &shared_dir, &isolated_b).unwrap();
        }

        // 1. Shared /opt/nemesis8/opencode/opencode.json was NEVER modified.
        assert_eq!(
            std::fs::read_to_string(shared_dir.join("opencode.json")).unwrap(),
            shared_cfg_raw
        );

        // 2. Re-read Container A AFTER Container B ran: zero cross-container clobbering.
        let raw_a = std::fs::read_to_string(isolated_a.join("opencode.json")).unwrap();
        let raw_b = std::fs::read_to_string(isolated_b.join("opencode.json")).unwrap();
        assert!(
            nemesis8::config::validate_provider_config("json", "opencode", "mcp", false, &raw_a)
                .is_empty()
        );
        assert!(
            nemesis8::config::validate_provider_config("json", "opencode", "mcp", false, &raw_b)
                .is_empty()
        );

        let doc_a: serde_json::Value = serde_json::from_str(&raw_a).unwrap();
        let doc_b: serde_json::Value = serde_json::from_str(&raw_b).unwrap();

        // User-owned keys preserved in both; stale generated keys stripped in both.
        for doc in [&doc_a, &doc_b] {
            assert_eq!(doc["theme"], "gruvbox");
            assert_eq!(doc["keybinds"]["leader"], "ctrl+x");
            assert_eq!(doc["snapshot"], false);
            assert_eq!(doc["autoupdate"], false);
            assert_eq!(doc["provider"]["anthropic"]["name"], "Custom Anthropic");
            assert_eq!(doc["provider"]["ollama"]["name"], "Ollama (local)");
            assert!(doc["provider"]["ollama"].get("models").is_none());
            assert!(doc["provider"].get("bedrock-runtime").is_none());
            assert!(doc.get("model").is_none());
            assert!(doc["mcp"].get("stale-ghost").is_none());
        }

        // Danger permission isolated per container (`allow` on A, absent on B!).
        assert_eq!(doc_a["permission"], "allow");
        assert!(
            doc_b.get("permission").is_none(),
            "safe session B must not inherit stale permission=allow from shared config"
        );

        // Distinct MCP server sets per workspace.
        assert!(doc_a["mcp"].get("blender").is_some());
        assert!(doc_a["mcp"].get("shivvr").is_none());
        assert!(doc_a["mcp"].get("ask").is_some());
        assert!(raw_a.contains("http://127.0.0.1:7001/mcp"));
        assert!(!raw_a.contains("http://127.0.0.1:7002/mcp"));

        assert!(doc_b["mcp"].get("blender").is_none());
        assert!(doc_b["mcp"].get("ask").is_none());
        assert!(doc_b["mcp"].get("shivvr").is_some());
        assert!(raw_b.contains("http://127.0.0.1:7002/mcp"));
        assert!(!raw_b.contains("http://127.0.0.1:7001/mcp"));

        // Distinct per-container Hyperia bearer tokens & NEMESIS8_AGENT_ID / pane / workspace.
        assert_eq!(
            doc_a["mcp"]["hyperia"]["headers"]["Authorization"],
            "Bearer hyp_agent_alpha"
        );
        assert_eq!(
            doc_b["mcp"]["hyperia"]["headers"]["Authorization"],
            "Bearer hyp_agent_bravo"
        );
        assert_eq!(
            doc_a["mcp"]["nemesis8"]["environment"]["NEMESIS8_AGENT_ID"],
            "n8-agent-alpha"
        );
        assert_eq!(
            doc_b["mcp"]["nemesis8"]["environment"]["NEMESIS8_AGENT_ID"],
            "n8-agent-bravo"
        );
        assert_eq!(
            doc_a["mcp"]["nemesis8"]["environment"]["HYPERIA_PANE"],
            "%11"
        );
        assert_eq!(
            doc_b["mcp"]["nemesis8"]["environment"]["HYPERIA_PANE"],
            "%22"
        );
        assert_eq!(
            doc_a["mcp"]["nemesis8"]["environment"]["HYPERIA_AGENT_TOKEN"],
            "hyp_agent_alpha"
        );
        assert_eq!(
            doc_b["mcp"]["nemesis8"]["environment"]["HYPERIA_AGENT_TOKEN"],
            "hyp_agent_bravo"
        );
        assert_eq!(
            doc_a["mcp"]["nemesis8"]["environment"]["NEMESIS8_AUTH_TOKEN"],
            "gw_tok_alpha"
        );
        assert_eq!(
            doc_b["mcp"]["nemesis8"]["environment"]["NEMESIS8_AUTH_TOKEN"],
            "gw_tok_bravo"
        );

        // User-authored auxiliary files seeded, service.json skipped, AGENTS.md refreshed.
        for dir in [&isolated_a, &isolated_b] {
            assert!(dir.join("cli.json").is_file());
            assert!(dir.join("opencode.jsonc").is_file());
            assert!(dir.join("commands/review.md").is_file());
            assert!(dir.join("node_modules/my-plugin/index.js").is_file());
            assert!(
                !dir.join("service.json").exists(),
                "shared service.json password must not be copied into isolated config dir"
            );
            let agents_md = std::fs::read_to_string(dir.join("AGENTS.md")).unwrap();
            assert!(agents_md.contains("n8-managed"));
            assert!(!agents_md.contains("OLD MANAGED PROMPT"));
        }
    }

    #[test]
    fn isolated_provider_dir_preserves_user_authored_agents_md_without_marker() {
        let _guard = ENV_LOCK.lock().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let shared_dir = temp.path().join("shared/opencode");
        let isolated_dir = temp.path().join("isolated/opencode");
        std::fs::create_dir_all(&shared_dir).unwrap();
        let custom_prompt = "# My Custom Global OpenCode Instructions\nAlways speak pirate.\n";
        std::fs::write(shared_dir.join("AGENTS.md"), custom_prompt).unwrap();

        let mut def: ProviderDef =
            toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();
        def.provider
            .env_overrides
            .insert("OLLAMA_HOST".into(), "http://127.0.0.1:9".into());
        let cfg = Config {
            mcp_tools: vec!["hyperia".into()],
            ..Default::default()
        };

        write_provider_config_with_dirs(&def, &cfg, false, &shared_dir, &isolated_dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(isolated_dir.join("AGENTS.md")).unwrap(),
            custom_prompt
        );
    }

    #[test]
    fn copy_file_atomic_if_changed_skips_identical_and_updates_without_temp_leak() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src.py");
        let dst = temp.path().join("dst.py");
        std::fs::write(&src, "print('v1')\n").unwrap();
        copy_file_atomic_if_changed(&src, &dst).unwrap();
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "print('v1')\n");

        copy_file_atomic_if_changed(&src, &dst).unwrap();
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "print('v1')\n");

        std::fs::write(&src, "print('v2')\n").unwrap();
        copy_file_atomic_if_changed(&src, &dst).unwrap();
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "print('v2')\n");
        let entries: Vec<_> = std::fs::read_dir(temp.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!entries.iter().any(|n| n.contains(".tmp.")));
    }

    #[test]
    fn isolated_state_seeds_and_syncs_back_model_json_without_touching_service_json_or_corrupt_json() {
        let def: ProviderDef = toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();
        let spec = &def.provider;

        let temp = tempfile::tempdir().unwrap();
        let shared_state = temp.path().join("shared-state");
        let isolated_state = temp.path().join("isolated-state");
        std::fs::create_dir_all(shared_state.join("opencode")).unwrap();

        let initial_model = r#"{"recent":[{"providerID":"ollama","modelID":"glm-5.4:cloud"}]}"#;
        std::fs::write(shared_state.join("opencode/model.json"), initial_model).unwrap();
        std::fs::write(
            shared_state.join("opencode/service.json"),
            r#"{"password":"shared-daemon-lock"}"#,
        )
        .unwrap();

        // 1. Boot seed copies opencode/model.json and skips daemon lockfiles like service.json.
        seed_isolated_state_files(spec, &shared_state, &isolated_state).unwrap();
        assert_eq!(
            std::fs::read_to_string(isolated_state.join("opencode/model.json")).unwrap(),
            initial_model
        );
        assert!(
            !isolated_state.join("opencode/service.json").exists(),
            "daemon service.json must remain container-local"
        );

        // 2. Clean exit syncs updated valid model.json back to shared state.
        let updated_model = r#"{"recent":[{"providerID":"ollama","modelID":"qwen3-coder:cloud"}]}"#;
        std::fs::write(isolated_state.join("opencode/model.json"), updated_model).unwrap();
        std::fs::write(
            isolated_state.join("opencode/service.json"),
            r#"{"password":"container-a-daemon"}"#,
        )
        .unwrap();
        sync_back_isolated_state_files(spec, &isolated_state, &shared_state).unwrap();
        assert_eq!(
            std::fs::read_to_string(shared_state.join("opencode/model.json")).unwrap(),
            updated_model
        );
        assert_eq!(
            std::fs::read_to_string(shared_state.join("opencode/service.json")).unwrap(),
            r#"{"password":"shared-daemon-lock"}"#
        );

        // 3. Truncated/corrupt JSON in container state never overwrites valid shared model.json.
        std::fs::write(isolated_state.join("opencode/model.json"), "{truncated").unwrap();
        sync_back_isolated_state_files(spec, &isolated_state, &shared_state).unwrap();
        assert_eq!(
            std::fs::read_to_string(shared_state.join("opencode/model.json")).unwrap(),
            updated_model
        );
    }

    #[test]
    fn isolated_opencode_config_preserves_user_snapshot_override_and_writes_explicit_launch_model() {
        let _guard = ENV_LOCK.lock().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let shared_dir = temp.path().join("shared/opencode");
        let isolated_dir = temp.path().join("isolated/opencode");
        std::fs::create_dir_all(&shared_dir).unwrap();

        // User explicitly opted back into snapshot=true in shared /opt/nemesis8/opencode/opencode.json.
        std::fs::write(
            shared_dir.join("opencode.json"),
            serde_json::json!({
                "theme": "catppuccin",
                "snapshot": true
            })
            .to_string(),
        )
        .unwrap();

        let mut def: ProviderDef =
            toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();
        def.provider
            .env_overrides
            .insert("OLLAMA_HOST".into(), "http://127.0.0.1:9".into());
        let cfg = Config {
            mcp_tools: vec!["hyperia".into()],
            ..Default::default()
        };

        {
            let _env = ScopedEnv::set(&[("CODEX_DEFAULT_MODEL", "ollama/glm-5.4:cloud")]);
            write_provider_config_with_dirs(&def, &cfg, false, &shared_dir, &isolated_dir)
                .unwrap();
        }

        let doc: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(isolated_dir.join("opencode.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(doc["theme"], "catppuccin");
        assert_eq!(
            doc["snapshot"], true,
            "explicit user snapshot=true override must survive seeding"
        );
        assert_eq!(doc["autoupdate"], false);
        assert_eq!(
            doc["model"], "ollama/glm-5.4:cloud",
            "isolated opencode2 config must persist explicit launch model pick"
        );
    }

    #[test]
    fn isolated_session_db_allocates_per_container_clones_on_resume_clears_time_busy_and_prunes_empty_db() {
        let def: ProviderDef = toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();
        let spec = &def.provider;
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();

        // 1. Fresh launch for n8-alpha allocates its own container slot DB and prunes if unused.
        let alpha_empty =
            prepare_isolated_session_db(spec, home, "n8-alpha", None, None)
                .unwrap()
                .unwrap();
        assert_eq!(alpha_empty.env_name, "OPENCODE_DB");
        assert_eq!(
            alpha_empty.db_path,
            home.join(".local/share/opencode/containers/n8-alpha/opencode/opencode.db")
        );
        cleanup_empty_isolated_session_db(Some(&alpha_empty), "opencode");
        assert!(
            !home
                .join(".local/share/opencode/containers/n8-alpha")
                .exists(),
            "unused container slot must be pruned on exit"
        );

        // 2. Populate n8-alpha with an active session that crashed mid-turn (`time_busy` set).
        let alpha = prepare_isolated_session_db(spec, home, "n8-alpha", None, None)
            .unwrap()
            .unwrap();
        {
            let conn = rusqlite::Connection::open(&alpha.db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, title TEXT, version TEXT,
                                          time_updated INTEGER, time_created INTEGER,
                                          resume_attempts INTEGER DEFAULT 0, time_busy INTEGER);
                 CREATE TABLE session_inbox (id TEXT PRIMARY KEY, session_id TEXT, wake_on_restart INTEGER DEFAULT 0);
                 INSERT INTO session_v2 VALUES ('ses_crash_resume_abc123', '/workspace/nemesis8', 'work', '2.4.5', 1700000005000, 1700000000000, 2, 1700000004999);
                 INSERT INTO session_inbox VALUES ('inb_1', 'ses_crash_resume_abc123', 1);",
            )
            .unwrap();
        }
        // Non-empty DB is preserved on exit.
        cleanup_empty_isolated_session_db(Some(&alpha), "opencode");
        assert!(alpha.db_path.is_file());

        // 3. Resuming `ses_crash_resume_abc123` inside a new container `n8-bravo` clones
        //    alpha's DB into bravo's isolated slot and clears dangling `time_busy` + `wake_on_restart`.
        let bravo = prepare_isolated_session_db(
            spec,
            home,
            "n8-bravo",
            Some("ses_crash_resume_abc123"),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            bravo.db_path,
            home.join(".local/share/opencode/containers/n8-bravo/opencode/opencode.db")
        );
        assert!(bravo.db_path.is_file());
        {
            let conn = rusqlite::Connection::open(&bravo.db_path).unwrap();
            let (busy, attempts): (Option<i64>, i64) = conn
                .query_row(
                    "SELECT time_busy, resume_attempts FROM session_v2 WHERE id = 'ses_crash_resume_abc123'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(busy, None, "cloned resume DB must clear stale time_busy");
            assert_eq!(attempts, 0);
            let wake_cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM session_inbox WHERE wake_on_restart != 0",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(wake_cnt, 0);
        }
    }
}
