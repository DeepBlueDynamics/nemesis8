use anyhow::{Context, Result};
use clap::Parser;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use nemesis8::cli::{
    CapsuleAction, Cli, Command, McpAction, MountAction, RemotesAction, SecretsCmd, ServicesAction,
};
use nemesis8::config::Config;
use nemesis8::docker::{DockerOps, DOCKER_CONNECTIVITY_ADVICE, is_docker_connectivity_error};
use nemesis8::gateway::{self, GatewayConfig};
use nemesis8::runtime;
use nemesis8::session;

/// Resolve the nemesis8 project directory (Dockerfile, MCP/, etc.)
fn project_dir() -> PathBuf {
    nemesis8::project_dir_fn()
}

/// Does this release publish a prebuilt container-binary bundle for `arch`?
/// A HEAD against the release asset URL (follows GitHub's redirect to the CDN).
/// Any error — offline, timeout, 404 — returns false so `n8 build` cleanly falls
/// back to compiling from source. `arch` is Docker's (amd64 / arm64).
async fn prebuilt_bins_available(version: &str, arch: &str) -> bool {
    let url = format!(
        "https://github.com/DeepBlueDynamics/nemesis8/releases/download/v{version}/nemesis8-container-{arch}.tar.gz"
    );
    let _progress = nemesis8::setup_progress::SetupProgress::new(
        format!("Checking prebuilt container binaries for v{version} ({arch})"),
    );
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(6))
        .build()
    else {
        return false;
    };
    matches!(client.head(&url).send().await, Ok(r) if r.status().is_success())
}

/// Set `BINS_MODE` (+ `NEMESIS8_VERSION`) on the docker build args: prefer this
/// release's prebuilt container binaries when the asset exists, else compile from
/// source. `force_source` skips the download (e.g. `--from-source`, or `--glint`
/// since glint isn't in the bundle). Shared by `n8 build` and the auto-build in
/// `ensure_image`.
async fn apply_bins_mode(
    build_args: &mut std::collections::HashMap<String, String>,
    force_source: bool,
) {
    let version = env!("CARGO_PKG_VERSION");
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    if !force_source && prebuilt_bins_available(version, arch).await {
        build_args.insert("BINS_MODE".to_string(), "prebuilt".to_string());
        build_args.insert("NEMESIS8_VERSION".to_string(), version.to_string());
        println!("Container binaries: downloading prebuilt v{version} ({arch}) — no in-container compile.");
    } else {
        build_args.insert("BINS_MODE".to_string(), "source".to_string());
        let why = if force_source {
            "forced (--from-source / --glint)".to_string()
        } else {
            format!("no prebuilt bundle for v{version} ({arch})")
        };
        println!("Container binaries: compiling from source ({why}).");
    }
}

/// Resolve the user's workspace directory (mounted as /workspace in container).
/// Priority: --workspace flag > CWD
fn workspace_dir(flag: Option<&str>) -> PathBuf {
    if let Some(ws) = flag {
        return PathBuf::from(ws);
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Resolve the EFFECTIVE config = home base (`~/.nemesis8.toml`) ⊕ the workspace's
/// local config (local wins; see `Config::load_layered`). If neither layer exists,
/// auto-init a fresh local one (a cwd-only write) and use that.
fn load_config(workspace: &Path) -> Config {
    let home = dirs::home_dir()
        .map(|h| h.join(".nemesis8.toml"))
        .filter(|p| p.is_file());
    let local = workspace.join(".nemesis8.toml");
    if home.is_some() || local.is_file() {
        tracing::info!(
            home = home.is_some(),
            local = local.is_file(),
            "loaded layered config (home ⊕ local)"
        );
        return Config::load_layered(workspace);
    }

    // Neither layer exists — auto-init a fresh one in the workspace (cwd only).
    eprintln!("[nemesis8] No .nemesis8.toml found — initializing one in {}", workspace.display());
    let _ = init_config(workspace);
    Config::load_layered(workspace)
}

/// Re-read the Tools-picker-owned fields (`mcp_tools`, `disabled_builtins`) from
/// the workspace config into `cfg`. The control room's picker writes these to
/// disk, but the `config` captured at n8 startup is stale — refresh them right
/// before launching a session so a first-time tool save takes effect without an
/// exit/re-enter. The rest of `cfg` (CLI provider/port overrides) is kept.
fn refresh_tool_selection(cfg: &mut Config, workspace: &Path) {
    let fresh = Config::load_layered(workspace);
    cfg.mcp_tools = fresh.mcp_tools;
    cfg.disabled_builtins = fresh.disabled_builtins;
}

/// Windows consoles default to a legacy OEM codepage (CP437/CP850), so the
/// UTF-8 bytes n8 prints — em dashes in `--help`, the `⊕` in the config-load
/// log, box-drawing in the TUI — get decoded as mojibake like `ΓÇö`. Switch the
/// console's OUTPUT codepage to UTF-8 so our own text renders as itself. Input
/// codepage is left alone. No-op off Windows, where stdout is already UTF-8.
#[cfg(windows)]
fn set_utf8_console() {
    const CP_UTF8: u32 = 65001;
    // kernel32!SetConsoleOutputCP — a plain codepage switch. kernel32 is a
    // default-linked system lib on windows-msvc; name it so linkage is explicit.
    // If the call fails (e.g. stdout is a pipe, not a console) output is simply
    // unchanged, so the BOOL result is ignored.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleOutputCP(code_page_id: u32) -> i32;
    }
    unsafe {
        let _ = SetConsoleOutputCP(CP_UTF8);
    }
}

#[cfg(not(windows))]
fn set_utf8_console() {}

#[tokio::main]
async fn main() -> Result<()> {
    // Before any output, so `--help`/`--version` (printed by `Cli::parse`) and
    // the log lines below render non-ASCII correctly on Windows.
    set_utf8_console();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "nemesis8=info".into()),
        )
        // Logs go to STDERR — stdout is for command OUTPUT. Agents and scripts
        // pipe `n8 sessions --json` etc.; interleaved INFO lines on stdout
        // made every machine consumer strip noise first.
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();

    // Load env files before anything else
    load_env_files();

    // Non-blocking version check — fires and forgets. ONLY for quick
    // print-and-exit commands: for anything that opens a TUI (home screen,
    // pickers) or hands the terminal to a container (interactive/resume/run/
    // shell), this async eprintln would land on top of the alt-screen / the
    // agent's session. Those paths get the notice via the UI / `n8 update`.
    if update_notice_allowed(&cli.command) {
    tokio::spawn(async {
        if let Some(latest) = fetch_latest_version().await {
            let current = env!("CARGO_PKG_VERSION");
            if latest != current {
                // Bare pipe, assuming the target shell — mirrors the Unix curl|sh
                // form. A `powershell -c "…"` wrapper re-parses and breaks the pipe
                // when pasted INTO PowerShell (where n8 runs), so never wrap it.
                let install_hint = upgrade_install_command();
                eprintln!("\r[nemesis8] update available: v{latest} (you have v{current})");
                eprintln!("\r[nemesis8] upgrade: {install_hint}");
            }
        }
    });
    }

    // Make sure the data home exists, porting a legacy ~/.codex-service
    // forward (copy) the first time — logins + session history come along.
    nemesis8::paths::ensure_data_home();

    write_hyperia_env();

    let workspace = workspace_dir(cli.workspace.as_deref());
    let ws_arg = if cli.no_mount { None } else { Some(workspace.to_string_lossy().to_string()) };
    let mut config = load_config(&workspace);

    // `n8 secrets` is a purely local OS-keychain operation — it must NOT run the
    // Docker/Hyperia discovery preamble below. check_integrations mints a Hyperia
    // identity token via a blocking HTTP call, which panics inside this async
    // runtime; secrets has no business touching Hyperia anyway. Handle it here
    // and return before any integration/Docker work.
    if let Some(Command::Secrets { cmd }) = &cli.command {
        return handle_secrets(cmd);
    }
    // `n8 schedules` is a read-only gateway query — no Docker/Hyperia discovery
    // needed, and running it before check_integrations avoids the token-mint
    // blocking-HTTP panic there.
    if let Some(Command::Schedules { cmd }) = &cli.command {
        let gateway_url = cli
            .remote
            .as_deref()
            .or(config.remote.as_deref())
            .map(str::to_string)
            .unwrap_or_else(|| format!("http://localhost:{}", cli.port));
        handle_schedules(
            &gateway_url,
            gateway_token(cli.token.as_deref()),
            cmd,
            ws_arg.as_deref(),
            cli.provider.as_deref(),
            cli.model.as_deref(),
            cli.danger,
        )
        .await;
        return Ok(());
    }

    // Auto-discover integrations
    check_integrations(&config);

    // CLI --provider flag overrides config file
    if let Some(ref p) = cli.provider {
        match p.parse::<nemesis8::config::Provider>() {
            Ok(provider) => config.provider = provider,
            Err(e) => anyhow::bail!(e),
        }
    }

    // CLI --publish entries add to the config's published ports
    config.ports.extend(cli.publish.iter().cloned());

    // Resolve remote URL: CLI flag > config file
    let remote_url = cli.remote.as_deref().or(config.remote.as_deref());

    // Fleet control is a pure gateway client — it talks HTTP to a gateway
    // (remote if set, else the local one on --port) and never needs Docker.
    // Remote gateways: pure config + keychain, no Docker, no gateway needed.
    if let Some(Command::Remotes { action }) = &cli.command {
        handle_remotes(action.as_ref(), &config).await?;
        return Ok(());
    }

    if let Some(Command::Agents { action }) = &cli.command {
        let gw = remote_url
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("http://localhost:{}", cli.port));
        // --token / NEMESIS8_TOKEN, then the config's remote_token, then the
        // keychain's NEMESIS8_AUTH_TOKEN — what the local gateway itself reads.
        let token = cli
            .token
            .clone()
            .or_else(|| config.remote_token.clone())
            .or_else(|| gateway_token(None));
        let client = nemesis8::remote::RemoteClient::new(&gw, token.as_deref());
        return handle_agents(action.as_ref(), &client).await;
    }

    // `n8 connect` is likewise a pure gateway client: bridge a local loopback
    // port to a container's tunnelled port over the gateway's WebSocket.
    if let Some(Command::Connect { provider_name, local_port }) = &cli.command {
        let remote = remote_url
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("http://127.0.0.1:{}", cli.port));
        let token = cli
            .token
            .clone()
            .or_else(|| config.remote_token.clone())
            .or_else(|| gateway_token(None));
        let code = nemesis8::connect::run(nemesis8::connect::ConnectOpts {
            provider: provider_name.clone(),
            remote,
            token,
            local_port: *local_port,
        })
        .await?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    // `n8 attach nemesis/n8-merry-lemur` / `n8 shell nemesis/…`: a host prefix
    // names a [[remotes]] entry (the ids `n8 agents list` prints against a
    // remote carry that host's id), so the PTY goes to that gateway. Our own
    // host id is just stripped; anything else with a slash is a clear error
    // instead of Docker's "No such container: nemesis/…".
    if let Some(cmd) = cli.command.as_ref() {
        let target = match cmd {
            Command::Shell { agent: Some(a) } => Some((a.clone(), nemesis8::pty_client::PtyMode::Shell)),
            Command::Attach { container: Some(a) } => Some((a.clone(), nemesis8::pty_client::PtyMode::Attach)),
            _ => None,
        };
        if let Some((spec, mode)) = target {
            if let Some((host, agent)) = spec.split_once('/') {
                let hosts = config.remote_hosts();
                if let Some(r) = hosts.iter().find(|r| r.name.eq_ignore_ascii_case(host)) {
                    let token = r.resolve_token();
                    let code = nemesis8::pty_client::run(&r.base_url(), token.as_deref(), agent, mode).await?;
                    std::process::exit(code);
                }
                if !host.eq_ignore_ascii_case(&nemesis8::docker::host_id()) {
                    let known: Vec<&str> = hosts.iter().map(|r| r.name.as_str()).collect();
                    anyhow::bail!(
                        "no remote named '{host}' (configured: {}); add it with `n8 remotes add {host} http://{host}:9801`",
                        if known.is_empty() { "none".to_string() } else { known.join(", ") }
                    );
                }
            }
        }
    }

    // Remote `n8 shell <agent>` / `n8 attach <agent>`: a terminal over the
    // gateway's PTY WebSocket — a pure gateway client like `connect` (no
    // Docker here). The local paths below are untouched when no remote is set.
    if let (Some(url), Some(cmd)) = (remote_url, cli.command.as_ref()) {
        let pty = match cmd {
            Command::Shell { agent: Some(a) } => Some((a.clone(), nemesis8::pty_client::PtyMode::Shell)),
            Command::Attach { container: Some(a) } => {
                Some((a.clone(), nemesis8::pty_client::PtyMode::Attach))
            }
            Command::Shell { agent: None } | Command::Attach { container: None } => {
                let verb = if matches!(cmd, Command::Shell { .. }) { "shell" } else { "attach" };
                eprintln!(
                    "an agent name is required with --remote (see `n8 agents list`), \
                     e.g. n8 {verb} n8-velvet-tern"
                );
                std::process::exit(2);
            }
            _ => None,
        };
        if let Some((agent, mode)) = pty {
            let token = cli
                .token
                .clone()
                .or_else(|| config.remote_token.clone())
                .or_else(|| gateway_token(None));
            let code = nemesis8::pty_client::run(url, token.as_deref(), &agent, mode).await?;
            if code != 0 {
                std::process::exit(code);
            }
            return Ok(());
        }
    }

    if let Some(url) = remote_url {
        let token = cli.token.as_deref().or(config.remote_token.as_deref());
        let client = nemesis8::remote::RemoteClient::new(url, token);
        return run_remote(client, cli, &config).await;
    }

    // Bare `n8` (no subcommand) → home screen. Resolve to a concrete Command so
    // both the no-docker match and the docker match below handle one type.
    let command = cli.command.unwrap_or(Command::Home);

    // Commands that don't need Docker
    match &command {
        Command::Providers { json } => {
            // Which providers this image can run + the exact launch line for each.
            // Installed-ness is read from the image (label, then manifest); a
            // missing runtime only downgrades `installed` to unknown.
            let (runtime, image) = match DockerOps::new(cli.tag.as_deref()) {
                Ok(d) => (d.runtime_binary.clone(), d.image_name().to_string()),
                Err(_) => (
                    "docker".to_string(),
                    cli.tag.clone().unwrap_or_else(|| "nemesis8:latest".to_string()),
                ),
            };
            let cat = tokio::task::spawn_blocking(move || {
                nemesis8::providers_catalog::catalog(&runtime, &image)
            })
            .await?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&cat)?);
            } else {
                print!("{}", nemesis8::providers_catalog::render_table(&cat));
            }
            return Ok(());
        }
        Command::Sessions { query, json } => {
            // 1. Local sessions from host filesystem
            let dirs = resolve_session_dirs(&config);
            let dir_refs: Vec<&str> = dirs.iter().map(|s| s.as_str()).collect();
            match session::list_sessions(&dir_refs) {
                Ok(mut sessions) if !sessions.is_empty() => {
                    let dir_to_provider = provider_dir_map();
                    session::annotate_providers(&mut sessions, &dir_to_provider);
                    match query.as_deref() {
                        // Content search: rank sessions by what's *inside* the
                        // transcript (lume BM25), then append any id/workspace
                        // substring matches not already surfaced — so this is a
                        // strict superset of the old substring-only behavior.
                        Some(q) if !q.trim().is_empty() => {
                            let ranked = nemesis8::search::rank_sessions(&sessions, q);
                            let mut seen = std::collections::HashSet::new();
                            let mut ordered: Vec<session::SessionInfo> = Vec::new();
                            for (idx, _score) in &ranked {
                                if seen.insert(*idx) {
                                    ordered.push(sessions[*idx].clone());
                                }
                            }
                            let ql = q.to_lowercase();
                            for (idx, s) in sessions.iter().enumerate() {
                                let hit = s.id.to_lowercase().contains(&ql)
                                    || s.workspace.as_deref().unwrap_or("")
                                        .to_lowercase()
                                        .contains(&ql);
                                if hit && seen.insert(idx) {
                                    ordered.push(s.clone());
                                }
                            }
                            if *json {
                                println!("{}", serde_json::to_string_pretty(&ordered)?);
                                return Ok(());
                            }
                            println!("Local sessions matching \"{q}\" ({} hits):", ordered.len());
                            session::print_sessions(&ordered, None);
                        }
                        _ => {
                            if *json {
                                println!("{}", serde_json::to_string_pretty(&sessions)?);
                                return Ok(());
                            }
                            println!("Local sessions:");
                            session::print_sessions(&sessions, None);
                        }
                    }
                }
                Ok(_) if *json => println!("[]"),
                Ok(_) => println!("No local sessions."),
                Err(e) => eprintln!("Failed to list local sessions: {e}"),
            }

            // 2. Gateway sessions (try common ports)
            let gateway_url = cli.remote.as_deref()
                .or(config.remote.as_deref())
                .map(str::to_string)
                .unwrap_or_else(|| format!("http://localhost:{}", nemesis8::gateway::DEFAULT_PORT));
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(2))
                .build()
                .unwrap_or_default();
            if let Ok(resp) = client.get(format!("{gateway_url}/sessions")).send().await {
                if let Ok(body) = resp.json::<serde_json::Value>().await {
                    if let Some(arr) = body.as_array() {
                        if !arr.is_empty() {
                            println!("\nGateway sessions ({gateway_url}):");
                            println!("{:<40} {:<25} {}", "ID", "MODIFIED", "SIZE");
                            println!("{}", "-".repeat(75));
                            for s in arr {
                                let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("?");
                                let modified = s.get("modified").and_then(|v| v.as_str()).unwrap_or("?");
                                let size = s.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                                let size_str = if size > 1_048_576 {
                                    format!("{:.1} MB", size as f64 / 1_048_576.0)
                                } else if size > 1024 {
                                    format!("{:.1} KB", size as f64 / 1024.0)
                                } else {
                                    format!("{} B", size)
                                };
                                println!("{:<40} {:<25} {}", id, modified, size_str);
                            }
                        }
                    }
                }
            }

            return Ok(());
        }
        Command::Init => {
            init_config(&workspace)?;
            return Ok(());
        }
        Command::Doctor => {
            runtime::doctor();
            return Ok(());
        }
        Command::Mount { action } => {
            handle_mount(action, &workspace)?;
            return Ok(());
        }
        Command::Mcp { action } => {
            // `n8 mcp list` also shows the Ferricula identities discovery would
            // register; that needs the Docker API, which the handler itself
            // (synchronous, Docker-free) does not touch.
            let identities = if matches!(action, McpAction::List) {
                match DockerOps::new(cli.tag.as_deref()) {
                    Ok(d) => nemesis8::ferricula::discover(d.client()).await,
                    Err(_) => Vec::new(),
                }
            } else {
                Vec::new()
            };
            handle_mcp(action, &workspace, cli.tag.as_deref(), identities)?;
            return Ok(());
        }
        Command::Update => {
            self_update().await?;
            return Ok(());
        }
        Command::Ps => {
            // Handled after Docker connect below
        }
        _ => {}
    }

    // Preflight: confirm a runtime actually responds (bollard's connect is lazy
    // and never pings, so a missing/stopped daemon would otherwise surface as a
    // cryptic error deep inside build/run). Exits with install/start guidance.
    preflight_runtime_or_exit();

    // Connect to Docker — give a friendly error if it's not available
    let mut docker = match DockerOps::new(cli.tag.as_deref()) {
        Ok(d) => d,
        Err(_) if std::env::var("NEMESIS8_STUB_RUNTIME").is_ok() => DockerOps::stub(),
        Err(e) => {
            eprintln!("Error: Could not connect to Docker.");
            eprintln!();
            if is_docker_connectivity_error(&e.to_string()) {
                eprintln!("{}", DOCKER_CONNECTIVITY_ADVICE);
            } else {
                eprintln!("No container runtime found. Install one:");
                eprintln!();
                eprintln!("  Docker Desktop (Docker Inc.)");
                eprintln!("    Windows:  https://docs.docker.com/desktop/install/windows/");
                eprintln!("    macOS:    https://docs.docker.com/desktop/install/mac/");
                eprintln!();
                eprintln!("  Podman (free, open source)");
                eprintln!("    macOS:    brew install podman && podman machine start");
                eprintln!("    Linux:    sudo apt install podman   (Ubuntu/Debian)");
                eprintln!("              sudo dnf install podman   (Fedora)");
                eprintln!("    Windows:  https://podman-desktop.io");
                eprintln!();
                eprintln!("Run 'nemesis8 init' to auto-detect or install a runtime.");
            }
            eprintln!();
            eprintln!("Run 'nemesis8 doctor' for a full diagnostic.");
            std::process::exit(1);
        }
    };
    docker.set_gateway_port(cli.port);

    // Resolve GPU passthrough once for container-running commands: confirm the
    // image was built with GPU support, else warn + run CPU-only. Skipped for
    // Build (there --gpu controls what we bake in, not runtime passthrough).
    if cli.gpu && !matches!(&command, Command::Build { .. }) {
        let want = resolve_gpu(&docker, true).await;
        docker.set_gpu(want);
    }

    if command_wants_gateway(&command) {
        ensure_gateway_for_agent_run(&config, cli.port)?;
        // Interactive agent run: if an enabled tool needs a secret that isn't
        // stored yet, ask for it now (hidden) and store it — so the tool works on
        // this launch without a separate `n8 secrets set`.
        prompt_for_missing_tool_secrets(&config);
    }

    match command {
        Command::Build { json_progress, lume: _, no_lume, gpu: build_gpu, providers: providers_flag, from_source, no_cache, update_providers, pull, ffmpeg, native, rust, glint } => {
            use std::io::IsTerminal;
            if let Err(e) = nemesis8::cleanup::maybe_auto_cleanup(&docker, &config.cleanup).await {
                eprintln!("[nemesis8] low-space cleanup warning: {e}");
            }
            // Build defaults are REMEMBERED prefs (Config::load_build_prefs:
            // global ~/.nemesis8/config.toml first, workspace as the first-run
            // seed). The interactive path edits them in the CLI picker and
            // persists on confirm; the flag path overrides ONLY the flags that
            // were actually passed and never writes back (ephemeral, like the
            // Control Room's build modal). --lume is clap-default-true and so
            // undetectable: only --no-lume overrides prefs.lume.
            let (mut prefs, info) = nemesis8::config::Config::load_build_prefs(Some(workspace.as_path()));
            // Show the picker only when NO build knob was passed at all — any
            // flag (incl. --no-cache/--update-providers/--pull/--from-source)
            // means non-interactive intent on the remembered settings.
            let interactive = !json_progress && !no_cache && !update_providers && !pull
                && !from_source && !(cli.gpu || build_gpu) && !ffmpeg && !native
                && !rust && !glint && !no_lume && providers_flag.is_none()
                && std::io::stdin().is_terminal();
            let req = if interactive {
                let note = if info.sanitized_opencode_conflict {
                    Some("opencode + opencode2 conflict sanitized: kept opencode")
                } else if info.seeded_from_workspace {
                    Some("seeded from workspace config — save or build to store globally")
                } else {
                    None
                };
                // Ubuntu-installer-style checkbox screen; the picker now starts
                // from the remembered prefs, so it shows what the LAST build
                // actually chose instead of hardcoded values.
                match nemesis8::picker::pick_build_options_with_prefs(
                    &prefs,
                    &nemesis8::provider_registry::ProviderRegistry::installable_builtins(),
                    note,
                )? {
                    Some(req) => {
                        // Persist BEFORE building so a cancelled/failed docker
                        // run still remembers what was asked for.
                        if let Err(e) = nemesis8::config::Config::save_build_prefs(&req.prefs) {
                            eprintln!("[nemesis8] could not save build defaults: {e}");
                        }
                        req
                    }
                    None => {
                        println!("Build cancelled.");
                        return Ok(());
                    }
                }
            } else {
                merge_build_flags(
                    &mut prefs,
                    cli.gpu || build_gpu,
                    ffmpeg,
                    native,
                    rust,
                    glint,
                    no_lume,
                    providers_flag.as_deref(),
                );
                if providers_flag.is_some() && prefs.providers.is_empty() {
                    anyhow::bail!("--providers must list at least one provider");
                }
                nemesis8::config::BuildRunRequest { prefs, update_providers, no_cache }
            };
            execute_image_build(&docker, &config, &req, pull, from_source, json_progress).await?;
        }

        Command::Run { prompt } => {
            validate_host_launch_model(&config, cli.model.as_deref())?;
            if let Err(e) = nemesis8::cleanup::maybe_auto_cleanup(&docker, &config.cleanup).await {
                eprintln!("[nemesis8] low-space cleanup warning: {e}");
            }
            ensure_image(&docker, &config).await?;
            let ws = workspace.to_string_lossy();
            docker
                .run(
                    &config,
                    &prompt,
                    cli.danger,
                    cli.privileged,
                    cli.model.as_deref(),
                    Some(&ws),
                    None,
                )
                .await?;
        }

        Command::Interactive => {
            validate_host_launch_model(&config, cli.model.as_deref())?;
            if let Err(e) = nemesis8::cleanup::maybe_auto_cleanup(&docker, &config.cleanup).await {
                eprintln!("[nemesis8] low-space cleanup warning: {e}");
            }
            ensure_image(&docker, &config).await?;
            // Pre-flight: provider-declared host auth check (TOML
            // [provider.login.preflight]) — fail with the provider's hint here
            // instead of cryptically inside the container.
            run_login_preflight(&config)?;

            let mut env = docker.build_env(&config, cli.danger, cli.model.as_deref(), None, ws_arg.as_deref());
            let session_name = nemesis8::docker::pick_agent_name(&mut env, &docker.runtime_binary);
            let host_config = docker.build_host_config(&config, cli.privileged, ws_arg.as_deref(), &session_name);
            let image = docker.image_name().to_string();
            let privileged = cli.privileged;
            let danger = cli.danger;
            let host_ws = workspace.to_string_lossy().to_string();
            let runtime = docker.runtime_binary.clone();
            drop(docker);

            let mut cmd: Vec<&str> = vec!["nemesis8-entry", "--interactive"];
            if danger { cmd.push("--danger"); }
            let args = nemesis8::docker::build_run_it_args(&image, &env, &host_config, privileged, &cmd, &session_name, true);
            // Records the new session's workspace live (survives a pane-kill /
            // sleep-stop before exit), then a final catch-all. Shows the resume
            // hint (works for any provider).
            let (status, new_ids) = run_interactive_recording(&config, &host_ws, &args, &runtime, &session_name)?;
            print_resume_hint(None, &new_ids, danger);
            if status != 0 {
                anyhow::bail!("interactive session exited with code {status}");
            }
        }

        Command::ServeBackend { serve_port, no_tunnel } => {
            // Launch a provider's backend server (e.g. `hermes serve`) detached,
            // reusing the provider's config + workspace mount (the same env /
            // host-config path Interactive uses).
            //
            // Two exposure modes:
            //  • tunnel (default): the server binds container-loopback
            //    (NEMESIS8_SERVE_HOST=127.0.0.1 ⇒ no auth), and we route it to the
            //    host over the existing reverse tunnel — the gateway's reconcile
            //    loop binds the container into the registry (by its agent_id label),
            //    then POST /expose starts a tunnel client that forwards a host port
            //    to the container's loopback. Needs `n8 serve` running.
            //  • --no-tunnel: the server binds 0.0.0.0 and we publish the port
            //    with `-p` on loopback. Simpler, but a non-loopback bind makes
            //    Hermes require an auth provider. Also the automatic fallback when
            //    the gateway isn't running.
            let registry = nemesis8::provider_registry::ProviderRegistry::load();
            let def = registry.get(&config.provider.0);
            let Some(serve) = def.and_then(|d| d.provider.serve.clone()) else {
                anyhow::bail!(
                    "provider '{}' has no backend server — serve-backend needs a provider \
                     with a [provider.serve] block (e.g. --provider hermes)",
                    config.provider.0
                );
            };
            let serve_port = serve_port.unwrap_or(serve.default_port);
            let provider = config.provider.0.clone();
            // The LLM keys this provider can use — its [provider.api_keys] chain
            // (+ target). build_env forwards whichever are set; we report on them.
            let key_chain: Vec<String> = def
                .map(|d| {
                    d.provider
                        .api_keys
                        .chain
                        .iter()
                        .chain(d.provider.api_keys.target.iter())
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();

            ensure_image(&docker, &config).await?;

            // Decide exposure mode. Tunnel is default but needs the gateway; if it's
            // down (and the user didn't force --publish) fall back to a direct -p.
            let gw_base = format!("http://127.0.0.1:{}", cli.port);
            // Gateway auth: --token / NEMESIS8_TOKEN, else the keychain's
            // NEMESIS8_AUTH_TOKEN (the same value the gateway itself reads).
            // None = an open gateway; every call below still works.
            let gw_tok = gateway_token(cli.token.as_deref());
            let http = reqwest::Client::new();
            let auth = |req: reqwest::RequestBuilder| match &gw_tok {
                Some(t) => req.bearer_auth(t),
                None => req,
            };
            let gateway_up = matches!(
                auth(http.get(format!("{gw_base}/health"))).send().await,
                Ok(resp) if resp.status().is_success()
            );
            let use_tunnel = !no_tunnel && gateway_up;
            if !no_tunnel && !gateway_up {
                eprintln!(
                    "warning: no gateway on port {} — publishing the port directly (0.0.0.0 bind, \
                     so {provider} will require an auth provider).",
                    cli.port
                );
                eprintln!(
                    "         start `n8 serve --background` first for the auth-free reverse-tunnel path."
                );
            }

            // Pre-flight (tunnel mode): is this host port already exposed? If its
            // container is still running, that IS the backend — don't launch a
            // duplicate the gateway would refuse ("port already in use") and leave
            // unreachable. If the container is gone (killed/removed), the mapping is
            // stale and would block this port forever; release it and carry on.
            if use_tunnel {
                #[derive(serde::Deserialize)]
                struct Mapping { id: String, agent_id: String, host_port: u16 }
                let existing = match auth(http.get(format!("{gw_base}/exposed"))).send().await {
                    Ok(resp) => resp.json::<Vec<Mapping>>().await.unwrap_or_default(),
                    Err(_) => Vec::new(),
                };
                if let Some(m) = existing.into_iter().find(|m| m.host_port == serve_port) {
                    let running = std::process::Command::new(&docker.runtime_binary)
                        .args(["inspect", "-f", "{{.State.Running}}", &m.agent_id])
                        .output()
                        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
                        .unwrap_or(false);
                    if running {
                        println!(
                            "A backend is already running on http://127.0.0.1:{serve_port} (container {}).",
                            m.agent_id
                        );
                        println!("  use that URL in your desktop — or stop it first: n8 agents kill {}", m.agent_id);
                        println!("  or pick another port: --serve-port <other>");
                        return Ok(());
                    }
                    let _ = auth(http.post(format!("{gw_base}/unexpose")))
                        .json(&serde_json::json!({ "id": m.id }))
                        .send()
                        .await;
                    println!(
                        "Released host port {serve_port} from a stale mapping (container {} is gone).",
                        m.agent_id
                    );
                }
            }

            // Pick a container name no existing container (running OR exited) holds:
            // `docker run --name` refuses a name still attached to a dead container.
            let session_name = {
                let mut name = nemesis8::names::fun_name();
                for _ in 0..8 {
                    let taken = std::process::Command::new(&docker.runtime_binary)
                        .args(["inspect", "-f", "{{.Id}}", &name])
                        .output()
                        .map(|o| o.status.success())
                        .unwrap_or(false);
                    if !taken {
                        break;
                    }
                    name = nemesis8::names::fun_name();
                }
                name
            };
            let mut env = docker.build_env(&config, cli.danger, cli.model.as_deref(), None, ws_arg.as_deref());
            env.push(format!("NEMESIS8_SERVE_PORT={serve_port}"));
            // Say which LLM keys the backend will have (forwarded from `n8 secrets`
            // / the host env), which it could have, and how to add one — BEFORE
            // launching, so it's visible even if the launch itself fails.
            print_llm_key_summary(&provider, &key_chain, &env);
            // Client session token: servers like `hermes serve` gate their API
            // with a token read from an env var — if unset they mint a random one
            // nobody can know, and the desktop then asks the user for it. Inject
            // one n8 generates once and persists per provider, so restarts keep
            // the desktop's saved connection working. On the loopback/tunnel path
            // it's the only auth; the 0.0.0.0 path uses the server's own gate, so
            // only announce it when it matters.
            if let Some(var) = serve.session_token_env.as_deref() {
                let (token, path) = load_or_create_serve_token(&provider)?;
                env.push(format!("{var}={token}"));
                if use_tunnel {
                    println!("Desktop token for {provider} — paste it when the desktop asks for the server's token:");
                    println!("  {token}");
                    println!("  saved at {} — same token on every restart; delete the file to rotate it", path.display());
                }
            }
            if use_tunnel {
                // Loopback bind ⇒ no auth. The tunnel client dials out from inside
                // the container, so 127.0.0.1 is reachable through the tunnel.
                env.push("NEMESIS8_SERVE_HOST=127.0.0.1".to_string());
            } else {
                // Direct publish: entry binds 0.0.0.0 (its default) so the -p
                // forward (which targets the container's bridge IP, not loopback)
                // can reach the server.
                config.ports.push(format!("127.0.0.1:{serve_port}:{serve_port}"));
            }
            // The name was fixed above (re-rolled against exited containers), so
            // claim its identity in place and warn if that is impossible.
            nemesis8::docker::ensure_hyperia_identity(&mut env, &session_name);
            let host_config = docker.build_host_config(&config, cli.privileged, ws_arg.as_deref(), &session_name);
            let image = docker.image_name().to_string();
            let privileged = cli.privileged;
            let runtime = docker.runtime_binary.clone();
            drop(docker);

            // entry's serve-branch fires on NEMESIS8_SERVE_PORT (set above) and
            // returns before any interactive logic, so --interactive just gets it
            // to run_provider; install_mcp_servers + write_provider_config still
            // run first, so the server starts fully configured.
            let cmd: Vec<&str> = vec!["nemesis8-entry", "--interactive"];
            let mut args = nemesis8::docker::build_run_it_args(
                &image, &env, &host_config, privileged, &cmd, &session_name, true,
            );
            // Keep the backend alive across Docker/host restarts.
            args.insert(1, "--restart".to_string());
            args.insert(2, "unless-stopped".to_string());

            nemesis8::docker::spawn_detached(&args, &runtime)?;

            if use_tunnel {
                // Wait for the reconcile loop (10s tick) to bind the container into
                // the registry, then expose its loopback serve port over the tunnel.
                use std::io::Write;
                print!("Backend container {session_name} launched; exposing via tunnel");
                let _ = std::io::stdout().flush();
                let expose_body = serde_json::json!({
                    "agent_id": session_name,
                    "port": serve_port,
                    "host_port": serve_port,
                    "name": format!("{provider}-serve"),
                });
                let mut public_url: Option<String> = None;
                let mut last_err = "no attempt made".to_string();
                for _ in 0..20 {
                    // ~40s budget: covers the ≤10s reconcile tick + container startup.
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    print!(".");
                    let _ = std::io::stdout().flush();
                    match auth(http.post(format!("{gw_base}/expose"))).json(&expose_body).send().await {
                        Ok(resp) if resp.status().is_success() => {
                            #[derive(serde::Deserialize)]
                            struct Exp { public_url: String }
                            match resp.json::<Exp>().await {
                                Ok(e) => { public_url = Some(e.public_url); break; }
                                Err(e) => last_err = format!("bad /expose response: {e}"),
                            }
                        }
                        // 404 = container not reconciled into the registry yet; keep waiting.
                        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                            last_err = "container not yet registered".to_string();
                            continue;
                        }
                        // 502 = the gateway resolved the container but its `docker exec` of
                        // the tunnel client failed. Right after launch this is TRANSIENT (the
                        // exec creation hiccups; a retry succeeds), and the gateway rolls the
                        // mapping back on failure, so retrying /expose is clean. Keep going.
                        Ok(resp) if resp.status() == reqwest::StatusCode::BAD_GATEWAY => {
                            let body = resp.text().await.unwrap_or_default();
                            last_err = format!("HTTP 502 — {}", body.trim());
                            continue;
                        }
                        // Anything else (503 tunnel-disabled, etc.) won't fix itself.
                        Ok(resp) => {
                            let status = resp.status();
                            let body = resp.text().await.unwrap_or_default();
                            last_err = format!("HTTP {status} — {}", body.trim());
                            break;
                        }
                        Err(e) => { last_err = e.to_string(); continue; }
                    }
                }
                println!();
                match public_url {
                    Some(url) => {
                        // The tunnel is up as soon as the gateway binds the host port —
                        // often before the server inside has finished starting. Wait until
                        // it actually answers, so "Backend up" means up.
                        let probe = reqwest::Client::builder()
                            .timeout(std::time::Duration::from_secs(4))
                            .build()
                            .unwrap_or_else(|_| reqwest::Client::new());
                        print!("  tunnel ready; waiting for {provider} to answer");
                        let _ = std::io::stdout().flush();
                        let mut answered = false;
                        for _ in 0..30 {
                            if probe.get(&url).send().await.is_ok() {
                                answered = true;
                                break;
                            }
                            print!(".");
                            let _ = std::io::stdout().flush();
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        }
                        println!();
                        if answered {
                            println!("Backend up: {provider} serve → {url}");
                            // "auth-free" = no password/OAuth gate (loopback bind). A
                            // server with a client session token still needs it.
                            let auth_note = if serve.session_token_env.is_some() {
                                "no password/OAuth — the desktop just needs the token printed above"
                            } else {
                                "loopback bind, auth-free via tunnel"
                            };
                            println!("  point your desktop's Server URL at {url}  ({auth_note})");
                        } else {
                            println!("Tunnel is up at {url}, but {provider} hasn't answered yet (still starting?).");
                            println!("  give it a moment, then check: docker logs {session_name}");
                        }
                    }
                    None => {
                        eprintln!(
                            "Backend container {session_name} is running, but exposing its port over \
                             the tunnel did not succeed: {last_err}"
                        );
                        if last_err.contains("already in use") {
                            eprintln!(
                                "  host port {serve_port} is held by another exposed container. Stop that \
                                 backend (`n8 agents kill <name>`) or relaunch with a different --serve-port. \
                                 This duplicate is unreachable — remove it: n8 agents kill {session_name}"
                            );
                        } else {
                            eprintln!(
                                "  it binds 127.0.0.1:{serve_port} internally. Try `n8 --provider {provider} \
                                 serve-backend --serve-port {serve_port} --no-tunnel` for a direct -p, or check \
                                 `n8 serve --status` and `docker logs {session_name}`."
                            );
                        }
                    }
                }
            } else {
                println!(
                    "Backend up: {provider} on http://127.0.0.1:{serve_port}  \
                     (published directly; point your desktop's Server URL here)"
                );
                println!(
                    "  NOTE: 0.0.0.0 bind ⇒ {provider} requires an auth provider. Run `n8 serve` and \
                     drop --no-tunnel for the auth-free tunnel path."
                );
            }
            println!("  container: {session_name}   ·   stop: n8 agents kill {session_name}");
        }

        Command::Connect { .. } => {
            // Handled before Docker is touched (see the pure-gateway-client
            // short-circuit above, next to `Agents`).
            unreachable!("`connect` returns before the Docker-backed dispatch")
        }

        Command::Trainer => {
            nemesis8::trainer_api::serve(nemesis8::trainer_api::TRAINER_PORT).await?;
        }

        Command::Serve { background, status, stop } => {
            // Daemon control paths short-circuit before touching Docker.
            if stop {
                use nemesis8::daemon::StopOutcome;
                match nemesis8::daemon::stop(cli.port)? {
                    StopOutcome::Stopped { pid, recorded: true } => {
                        println!("stopped nemesis8 gateway (pid {pid})")
                    }
                    StopOutcome::Stopped { pid, recorded: false } => println!(
                        "stopped nemesis8 gateway (pid {pid}; it was running in the foreground on :{})",
                        cli.port
                    ),
                    StopOutcome::NotRunning => {
                        println!("no gateway on :{}; nothing to stop", cli.port)
                    }
                    StopOutcome::ForeignListener { pid, name } => println!(
                        "something else is listening on :{} (pid {pid}{}); not touching it",
                        cli.port,
                        if name.is_empty() { String::new() } else { format!(", {name}") }
                    ),
                    StopOutcome::RecordedElsewhere { pid, ports } => {
                        let list = ports.iter().map(|p| format!(":{p}")).collect::<Vec<_>>().join(" ");
                        println!("nothing on :{}; the recorded gateway (pid {pid}) is serving {list}", cli.port);
                        if let Some(p) = ports.first() {
                            println!("  to stop it: n8 serve --stop --port {p}");
                        }
                    }
                }
                return Ok(());
            }
            if status {
                nemesis8::daemon::status(cli.port).await?;
                return Ok(());
            }
            if background {
                let pid = nemesis8::daemon::spawn_background(cli.port)?;
                println!("nemesis8 gateway started in background (pid {pid}, port {})", cli.port);
                println!("  logs:   {}", nemesis8::daemon::log_path().display());
                println!("  status: n8 serve --status");
                println!("  stop:   n8 serve --stop");
                return Ok(());
            }

            // Check if gateway is already running on this port
            let check_url = format!("http://127.0.0.1:{}/health", cli.port);
            if let Ok(resp) = reqwest::get(&check_url).await {
                if resp.status().is_success() {
                    eprintln!("Gateway is already running on port {}.", cli.port);
                    eprintln!("Access it at: http://localhost:{}", cli.port);
                    eprintln!("To restart, stop the existing gateway first.");
                    std::process::exit(1);
                }
            }
            ensure_image(&docker, &config).await?;
            drop(docker); // Gateway creates its own Docker connection
            let (role, controller_url, host_id) = match &config.control_plane {
                Some(cp) => (
                    cp.role.clone(),
                    cp.controller_url.clone(),
                    cp.host_id.clone(),
                ),
                None => ("controller".to_string(), None, None),
            };
            let gw_config = GatewayConfig {
                port: cli.port,
                config,
                workspace_root: workspace.to_string_lossy().to_string(),
                danger: cli.danger,
                model: cli.model.clone(),
                image: cli.tag.clone().unwrap_or_else(|| "nemesis8:latest".to_string()),
                role,
                controller_url,
                host_id,
                ..Default::default()
            };
            gateway::serve(gw_config).await?;
        }

        Command::Shell { agent: Some(name) } => {
            // Shell INTO a running agent's container (local docker exec). The
            // remote (--remote) form of this is handled before Docker is
            // touched, via the gateway's PTY WebSocket.
            let runtime = docker.runtime_binary.clone();
            drop(docker);
            let args: Vec<String> = [
                "exec", "-it", name.as_str(), "sh", "-lc",
                "exec bash -l 2>/dev/null || exec sh -l",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            let status = nemesis8::docker::run_it(&args, &runtime)?;
            if status != 0 {
                anyhow::bail!("shell exited with code {status}");
            }
        }

        Command::Shell { agent: None } => {
            ensure_image(&docker, &config).await?;
            let ws = workspace.to_string_lossy();
            let mut env = docker.build_env(&config, false, None, None, Some(&ws));
            let session_name = nemesis8::docker::pick_agent_name(&mut env, &docker.runtime_binary);
            let host_config = docker.build_host_config(&config, cli.privileged, Some(&ws), &session_name);
            let image = docker.image_name().to_string();
            let privileged = cli.privileged;
            let runtime = docker.runtime_binary.clone();
            drop(docker);

            let args = nemesis8::docker::build_run_it_args(&image, &env, &host_config, privileged, &["/bin/bash"], &session_name, false);
            let status = nemesis8::docker::run_it(&args, &runtime)?;
            if status != 0 {
                anyhow::bail!("shell exited with code {status}");
            }
        }

        Command::Attach { container } => match container {
            // Direct attach by name (back-compat). A `<our-host>/` prefix from
            // `n8 agents list` is dropped (a remote prefix was routed above).
            Some(name) => {
                let runtime = docker.runtime_binary.clone();
                drop(docker);
                let name = name.rsplit('/').next().unwrap_or(&name).to_string();
                attach_container_by_name(&runtime, &name)?;
            }
            // No arg → unified resume/attach picker.
            None => {
                let sessions = list_sessions_annotated(&config)?;
                let running = gather_running_agents(&docker, &sessions).await;
                let action = nemesis8::picker::pick_agent(running, sessions, false)?;
                dispatch_pick(
                    action, docker, config,
                    cli.danger, cli.privileged, cli.model.as_deref(), &workspace,
                )
                .await?;
            }
        },

        Command::Stop { container } => {
            if container == "all" {
                let image = docker.image_name().to_string();
                let containers = docker.list_containers(&image).await?;
                if containers.is_empty() {
                    println!("No running nemesis8 containers.");
                } else {
                    for c in &containers {
                        let id = c.id.as_deref().unwrap_or("");
                        let name = c.names.as_ref()
                            .and_then(|n| n.first())
                            .map(|n| n.trim_start_matches('/'))
                            .unwrap_or(id);
                        docker.stop_container(id).await?;
                        println!("Stopped: {name}");
                    }
                    println!("{} container(s) stopped.", containers.len());
                }
            } else {
                docker.stop_container(&container).await?;
                println!("Stopped: {container}");
            }
        }

        Command::Login => {
            ensure_image(&docker, &config).await?;
            let runtime = docker.runtime_binary.clone();
            let args = docker.into_login_args(&config)?;
            // docker is consumed/dropped — bollard connection closed
            let status = nemesis8::docker::run_it(&args, &runtime)?;
            if status != 0 {
                anyhow::bail!("login exited with code {}", status);
            }
        }

        // Bare `n8` / `n8 --danger` → home screen: + New session over the
        // resume/attach control room.
        Command::Home => {
            run_home(
                docker, config,
                cli.danger, cli.privileged, cli.model.as_deref(), &workspace,
                cli.port,
            )
            .await?;
        }

        // Handled above before Docker connect — all return early, never reach here
        Command::Sessions { .. } | Command::Providers { .. } | Command::Init | Command::Doctor | Command::Mount { .. } | Command::Mcp { .. } | Command::Update | Command::Agents { .. } | Command::Remotes { .. } | Command::Secrets { .. } | Command::Schedules { .. } => unreachable!(),

        Command::Ps => {
            let image = docker.image_name();
            let containers = docker.list_containers(image).await?;
            if containers.is_empty() {
                println!("No running nemesis8 containers.");
            } else {
                println!("{:<30} {:<20} {}", "NAME", "STATUS", "CREATED");
                println!("{}", "-".repeat(70));
                for c in &containers {
                    let name = c.names.as_ref()
                        .and_then(|n| n.first())
                        .map(|n| n.trim_start_matches('/'))
                        .unwrap_or("unknown");
                    let status = c.status.as_deref().unwrap_or("unknown");
                    let created = c.created.unwrap_or(0);
                    let created_dt = chrono::DateTime::from_timestamp(created, 0)
                        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    println!("{:<30} {:<20} {}", name, status, created_dt);
                }
                println!("\n{} container(s)", containers.len());
            }
        }

        Command::Cleanup {
            dry_run,
            if_low,
            min_free_gb,
            older_than,
            include_idle,
            idle_hours,
            no_images,
            unused_image_hours,
            no_build_cache,
            json,
        } => {
            let mut opts = nemesis8::cleanup::CleanupOptions::from_config(&config.cleanup);
            opts.dry_run = dry_run;
            opts.if_low = if_low;
            if let Some(gb) = min_free_gb {
                opts.min_free_gb = gb;
            }
            if let Some(h) = older_than {
                opts.stopped_max_age_hours = h;
            }
            opts.include_idle = include_idle || if_low;
            if let Some(h) = idle_hours {
                opts.idle_max_age_hours = h;
            }
            if no_images {
                opts.prune_images = false;
            }
            if let Some(h) = unused_image_hours {
                opts.unused_image_max_age_hours = h;
            }
            if no_build_cache {
                opts.prune_build_cache = false;
            }

            let report = nemesis8::cleanup::run_cleanup(&docker, &opts).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_cleanup_report(&report, &opts);
            }
        }

        Command::Services { action } => {
            handle_services(action, &docker).await?;
        }

        Command::Capsule { action } => {
            handle_capsule(action, &docker).await?;
        }

        Command::Resume { id } => {
            if let Err(e) = nemesis8::cleanup::maybe_auto_cleanup(&docker, &config.cleanup).await {
                eprintln!("[nemesis8] low-space cleanup warning: {e}");
            }
            match id {
            // `n8 resume last` — straight into the newest session, no UI.
            // (Provider comes back via session auto-detect; the model comes
            // back from the provider's own session state.)
            Some(kw) if kw == "last" || kw == "latest" => {
                let sessions = list_sessions_annotated(&config)?;
                let Some(newest) = sessions.first().map(|s| s.id.clone()) else {
                    anyhow::bail!("no sessions to resume yet");
                };
                run_resume(
                    docker, config,
                    cli.danger, cli.privileged, cli.model.as_deref(), &workspace,
                    &newest, false,
                )
                .await?;
            }
            // Direct resume by id (full UUID or first/last 5 chars).
            Some(session_id) => {
                run_resume(
                    docker, config,
                    cli.danger, cli.privileged, cli.model.as_deref(), &workspace,
                    &session_id, false,
                )
                .await?;
            }
            // No id → the tight centered last-10 overlay: running, suspended,
            // and saved merged by recency; ⏎/a launches (attach vs resume
            // decided per row, dispatched through the SAME plumbing as the
            // full picker). `more…` or an empty list falls through to it.
            None => {
                let sessions = list_sessions_annotated(&config)?;
                let running = gather_running_agents(&docker, &sessions).await;
                match nemesis8::picker::pick_resume_quick(&running, &sessions)? {
                    None => return Ok(()),
                    Some(nemesis8::picker::QuickResume::Pick(action)) => {
                        return dispatch_pick(
                            Some(action), docker, config,
                            cli.danger, cli.privileged, cli.model.as_deref(), &workspace,
                        )
                        .await;
                    }
                    Some(nemesis8::picker::QuickResume::More) => {}
                }
                let action = nemesis8::picker::pick_agent(running, sessions, false)?;
                dispatch_pick(
                    action, docker, config,
                    cli.danger, cli.privileged, cli.model.as_deref(), &workspace,
                )
                .await?;
            }
            }
        },

    }

    Ok(())
}

/// Handle commands in remote mode, delegating to a remote gateway.
async fn run_remote(
    client: nemesis8::remote::RemoteClient,
    cli: Cli,
    _config: &Config,
) -> Result<()> {
    // Bare `n8` is a local-only home screen; in remote mode it falls to the
    // catch-all below ("not yet supported in remote mode").
    let command = cli.command.unwrap_or(Command::Home);
    match command {
        Command::Run { prompt } => {
            let output = client
                .run_prompt(&prompt, cli.model.as_deref(), cli.danger, None)
                .await?;
            println!("{output}");
        }

        Command::Sessions { query, json } => {
            let mut sessions = client.list_sessions().await?;
            if let Some(q) = &query {
                let q = q.to_lowercase();
                sessions.retain(|s| {
                    s["id"].as_str().unwrap_or("").to_lowercase().contains(&q)
                        || s["last_prompt"].as_str().unwrap_or("").to_lowercase().contains(&q)
                });
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&sessions)?);
                return Ok(());
            }
            if sessions.is_empty() {
                println!("No sessions found.");
            } else {
                for s in &sessions {
                    let id = s["id"].as_str().unwrap_or("?");
                    let updated = s["updated"].as_str().unwrap_or("");
                    let prompt = s["last_prompt"].as_str().unwrap_or("");
                    let short = if prompt.len() > 60 {
                        format!("{}...", &prompt[..57])
                    } else {
                        prompt.to_string()
                    };
                    println!("{id}  {updated}  {short}");
                }
                println!("  ({} sessions)", sessions.len());
            }
        }

        Command::Resume { id } => {
            let id = id.ok_or_else(|| anyhow::anyhow!(
                "remote mode: pass a session id (the interactive picker only runs locally)"
            ))?;
            let session = client.get_session(&id).await?;
            let session_id = session["id"]
                .as_str()
                .unwrap_or(&id);
            eprintln!("Resuming session: {session_id}");
            let output = client
                .run_prompt("", cli.model.as_deref(), cli.danger, Some(session_id))
                .await?;
            println!("{output}");
        }

        Command::Doctor => {
            let health = client.health().await?;
            let status = client.status().await?;
            println!("Remote gateway health:");
            println!(
                "  status:  {}",
                health["status"].as_str().unwrap_or("unknown")
            );
            println!(
                "  version: {}",
                health["version"].as_str().unwrap_or("unknown")
            );
            println!();
            println!("Remote gateway status:");
            println!(
                "  active:         {}",
                status["active"].as_u64().unwrap_or(0)
            );
            println!(
                "  max_concurrent: {}",
                status["max_concurrent"].as_u64().unwrap_or(0)
            );
            println!(
                "  uptime_secs:    {}",
                status["uptime_secs"].as_u64().unwrap_or(0)
            );
            if let Some(sched) = status.get("scheduler") {
                println!(
                    "  triggers:       {}",
                    sched["trigger_count"].as_u64().unwrap_or(0)
                );
                println!(
                    "  enabled:        {}",
                    sched["enabled_count"].as_u64().unwrap_or(0)
                );
                if let Some(next) = sched["next_fire"].as_str() {
                    println!("  next_fire:      {next}");
                }
            }
        }

        Command::Init => {
            // Init doesn't need Docker or remote — handle locally
            let workspace = workspace_dir(cli.workspace.as_deref());
            init_config(&workspace)?;
        }

        Command::Interactive => {
            // An interactive agent ON the remote machine, its TTY streamed here:
            // the gateway starts it detached, we attach over the PTY WebSocket.
            let host = nemesis8::controlroom::RemoteHost {
                name: client.base_url().to_string(),
                url: client.base_url().to_string(),
                token: client.token().map(str::to_string),
            };
            new_remote_interactive(
                &host,
                cli.provider.as_deref(),
                cli.model.as_deref(),
                cli.danger,
                cli.workspace.as_deref(),
                None,
            )
            .await?;
        }

        Command::Build { .. } | Command::Shell { .. } | Command::Login => {
            eprintln!(
                "Error: '{}' requires local Docker and cannot run in remote mode.",
                match command {
                    Command::Build { .. } => "build",
                    Command::Shell { .. } => "shell",
                    Command::Login => "login",
                    _ => unreachable!(),
                }
            );
            eprintln!("Remove --remote / NEMESIS8_REMOTE to use local Docker.");
            std::process::exit(1);
        }

        Command::Serve { .. } => {
            eprintln!("Error: 'serve' IS the gateway server. It cannot delegate to a remote.");
            eprintln!("Remove --remote / NEMESIS8_REMOTE to start the server locally.");
            std::process::exit(1);
        }

        _ => {
            eprintln!("This command is not yet supported in remote mode.");
            std::process::exit(1);
        }
    }

    Ok(())
}

/// Load environment variables from env files.
/// Priority (later wins): ~/.nemesis8/env -> workspace .env -> workspace .*.env files
///
/// True only for quick stdout commands where an async "update available"
/// notice won't race a TUI (home screen / pickers) or an interactive container
/// session. Everything that owns the terminal is excluded; it gets the notice
/// via the UI or an explicit `n8 update`.
fn update_notice_allowed(cmd: &Option<Command>) -> bool {
    matches!(
        cmd,
        Some(Command::Sessions { .. })
            | Some(Command::Ps)
            | Some(Command::Doctor)
            | Some(Command::Agents { .. })
            | Some(Command::Mcp { .. })
            | Some(Command::Mount { .. })
            | Some(Command::Init)
    )
}

const DEFAULT_VERSION_URL: &str = "https://deepbluedynamics.com/api/nemesis8/version";
const GITHUB_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/DeepBlueDynamics/nemesis8/releases/latest";
const DEFAULT_MODELS_URL: &str = "https://deepbluedynamics.com/api/nemesis8/models";

/// Platform-native one-liner printed by update notices and `n8 update`.
fn upgrade_install_command() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "irm https://deepbluedynamics.com/nemesis8/install.ps1 | iex"
    }
    #[cfg(not(target_os = "windows"))]
    {
        "curl -fsSL https://deepbluedynamics.com/nemesis8/install.sh | sh"
    }
}

/// Fetch `tag_name` from a release/version JSON endpoint and strip any leading `'v'`.
async fn fetch_version_from_url(client: &reqwest::Client, url: &str) -> Option<String> {
    let resp = client.get(url).send().await.ok()?.error_for_status().ok()?;
    let json: serde_json::Value = resp.json().await.ok()?;
    let tag = json["tag_name"].as_str()?;
    let version = tag.trim().trim_start_matches('v');
    (!version.is_empty()).then(|| version.to_string())
}

/// Fetch the latest version using `primary_override` alone when set, otherwise
/// try `primary_default` first and fall back to `fallback` on error.
async fn fetch_latest_version_with(
    primary_override: Option<&str>,
    primary_default: &str,
    fallback: &str,
) -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .user_agent(concat!("nemesis8/", env!("CARGO_PKG_VERSION")))
        .build()
        .ok()?;
    if let Some(override_url) = primary_override.map(str::trim).filter(|u| !u.is_empty()) {
        return fetch_version_from_url(&client, override_url).await;
    }
    if let Some(v) = fetch_version_from_url(&client, primary_default).await {
        return Some(v);
    }
    fetch_version_from_url(&client, fallback).await
}

/// Fetch the latest release tag from deepbluedynamics.com (or `NEMESIS8_VERSION_URL`),
/// falling back to GitHub Releases when unoverridden. Returns the version string
/// (without `'v'` prefix) or `None` if the check fails or times out.
async fn fetch_latest_version() -> Option<String> {
    let override_url = std::env::var("NEMESIS8_VERSION_URL").ok();
    fetch_latest_version_with(
        override_url.as_deref(),
        DEFAULT_VERSION_URL,
        GITHUB_LATEST_RELEASE_URL,
    )
    .await
}

async fn self_update() -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");

    eprint!("Checking for updates... ");
    let latest = match fetch_latest_version().await {
        Some(v) => v,
        None => anyhow::bail!(
            "Could not check latest version (deepbluedynamics.com / GitHub unreachable). Check your network connection."
        ),
    };

    if latest == current {
        println!("already up to date (v{current})");
        return Ok(());
    }

    // Bare pipe — assume PowerShell (mirrors the Unix curl|sh form). A
    // `powershell -c "…"` wrapper breaks when pasted into PowerShell.
    let cmd = upgrade_install_command();

    println!("update available: v{current} → v{latest}");
    println!("to upgrade, run:");
    println!("  {cmd}");

    Ok(())
}

fn load_env_files() {
    let mut files: Vec<std::path::PathBuf> = Vec::new();

    // 1. Global: ~/.nemesis8/env
    if let Some(home) = dirs::home_dir() {
        let global = home.join(".nemesis8").join("env");
        if global.is_file() {
            files.push(global);
        }
    }

    // 2. Workspace .env
    let cwd = std::env::current_dir().unwrap_or_default();
    let dot_env = cwd.join(".env");
    if dot_env.is_file() {
        files.push(dot_env);
    }

    // 3. Workspace .*.env files (e.g. .serpapi.env, .openai.env)
    if let Ok(entries) = std::fs::read_dir(&cwd) {
        let mut env_files: Vec<std::path::PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with('.') && n.ends_with(".env") && n != ".env")
            })
            .collect();
        env_files.sort();
        files.extend(env_files);
    }

    for path in &files {
        if let Ok(content) = std::fs::read_to_string(path) {
            let mut count = 0;
            for line in content.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((key, value)) = line.split_once('=') {
                    let key = key.trim();
                    let value = value.trim().trim_matches('"').trim_matches('\'');
                    unsafe { std::env::set_var(key, value); }
                    count += 1;
                }
            }
            if count > 0 {
                tracing::info!("loaded {} env var(s) from {}", count, path.display());
            }
        }
    }
}

/// Resolve the build context off the async worker: installed binaries may need
/// a blocking HTTPS download and archive extraction before the Dockerfile exists.
async fn ensure_dockerfile() -> Result<PathBuf> {
    prepare_build_context(project_dir).await
}

async fn prepare_build_context(
    resolve: impl FnOnce() -> PathBuf + Send + 'static,
) -> Result<PathBuf> {
    let context_dir = tokio::task::spawn_blocking(resolve)
        .await
        .context("build context preparation task failed")?;
    if !context_dir.join("Dockerfile").is_file() {
        anyhow::bail!(
            "Dockerfile not found in {}. Set NEMESIS8_PROJECT_DIR or run from the project directory.",
            context_dir.display()
        );
    }
    Ok(context_dir)
}

/// Check if the Docker image exists; if not, auto-build it
async fn ensure_image(docker: &DockerOps, config: &Config) -> Result<()> {
    if std::env::var("NEMESIS8_STUB_RUNTIME").is_ok() {
        return Ok(());
    }
    // Make sure the shared Docker network exists before any container runs.
    // Cheap idempotent check; safe to call every time.
    docker.ensure_network().await?;

    if docker.image_exists().await {
        return Ok(());
    }

    let image = docker.image_name();
    eprintln!("Image '{image}' not found locally — building now...");
    eprintln!("First-time setup builds the container and installs tools; this can take several minutes.");

    let context_dir = ensure_dockerfile().await?;
    let mut build_args = config.docker_build_args();
    apply_bins_mode(&mut build_args, false).await;
    docker.build(&context_dir, build_args).await?;

    eprintln!("Image built successfully.");
    Ok(())
}

/// Handle `n8 agents` — fleet control via the gateway HTTP API.
async fn handle_agents(
    action: Option<&nemesis8::cli::AgentsAction>,
    client: &nemesis8::remote::RemoteClient,
) -> Result<()> {
    use nemesis8::cli::AgentsAction;
    match action {
        None | Some(AgentsAction::List) => {
            let agents = client.list_agents().await?;
            if agents.is_empty() {
                println!("No agents.");
                return Ok(());
            }
            println!(
                "{:<30}  {:<11}  {:<10}  {:<11}  {}",
                "ID", "PROVIDER", "STATE", "SOURCE", "WORKSPACE"
            );
            println!("{}", "-".repeat(90));
            for a in &agents {
                println!(
                    "{:<30}  {:<11}  {:<10}  {:<11}  {}",
                    a.id,
                    a.provider.as_deref().unwrap_or("-"),
                    format!("{:?}", a.state).to_lowercase(),
                    format!("{:?}", a.source).to_lowercase(),
                    a.workspace.as_deref().unwrap_or("")
                );
            }
            println!("  ({} agents)", agents.len());
        }
        Some(AgentsAction::Kill { id }) => {
            let rec = client.kill_agent(id).await?;
            println!("killed {} (state now {:?})", rec.id, rec.state);
        }
        Some(AgentsAction::Spawn { prompt }) => {
            let resp = client.spawn_agent(prompt, None).await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
    }
    Ok(())
}

/// Handle `n8 services` subcommands: bring dependency-service containers up from
/// declarative services/*.toml templates, show status, take them down, or tail logs.
async fn handle_capsule(action: CapsuleAction, docker: &DockerOps) -> Result<()> {
    use nemesis8::capsule::{EmitOptions, emit};
    use nemesis8::capsule_registry::CapsuleRegistry;
    let reg = CapsuleRegistry::load();

    match action {
        CapsuleAction::List => {
            let mut defs: Vec<_> = reg.all().collect();
            defs.sort_by(|a, b| a.capsule.name.cmp(&b.capsule.name));
            if defs.is_empty() {
                println!("No capsule recipes found (add capsules/*.toml).");
            } else {
                println!("Capsule recipes:");
                for def in defs {
                    let c = &def.capsule;
                    println!("  {} — binary {}, base {}", c.name, c.binary, c.base_image);
                }
            }
        }
        CapsuleAction::Build {
            name,
            out,
            source,
            base,
            builder,
            no_build,
        } => {
            let def = reg.resolve(&name).map_err(|e| anyhow::anyhow!(e))?;
            let built = !no_build;
            let opts = EmitOptions {
                out,
                source,
                base_image: base,
                builder_image: builder,
                build: built,
                runtime: docker.runtime_binary.clone(),
            };
            let bundle = emit(&def.capsule, &opts)?;
            println!("\n✅ capsule bundle emitted → {}", bundle.display());
            println!(
                "   contains: Dockerfile, hardening_manifest.yaml, vendored source{}",
                if built { ", image.tar" } else { "" }
            );
            if !built {
                println!(
                    "   (skipped the offline build/export — drop --no-build to produce image.tar)"
                );
            }
        }
        CapsuleAction::Run {
            name,
            task,
            tool,
            env,
            model,
        } => {
            let def = reg.resolve(&name).map_err(|e| anyhow::anyhow!(e))?;
            let tag = format!("{}-capsule:latest", def.capsule.name);
            if !image_present(&docker.runtime_binary, &tag) {
                anyhow::bail!(
                    "capsule image `{tag}` not found — freeze it first:\n  n8 capsule build {name}"
                );
            }
            let mut args: Vec<String> = vec!["run".into(), "--rm".into(), "-i".into()];
            for h in nemesis8::docker::host_alias_entries(&docker.runtime_binary) {
                args.push("--add-host".into());
                args.push(h);
            }
            let mut envs = def.capsule.env.clone();
            if let Some(m) = &model {
                envs.push(format!("SIGIL_LM_MODEL={m}"));
            }
            envs.extend(env);
            for e in &envs {
                args.push("-e".into());
                args.push(e.clone());
            }
            args.push(tag.clone());

            use nemesis8::mcp_client::{McpClient, tool_result_text};
            println!("→ launching {tag} …");
            let mut client = McpClient::spawn(&docker.runtime_binary, &args)?;
            if let Err(e) = client.initialize() {
                anyhow::bail!("capsule `{name}` didn't answer as an MCP server: {e}");
            }
            match task {
                None => {
                    let tools = client.list_tools()?;
                    println!("\n✅ {name} capsule serves {} tool(s):", tools.len());
                    for t in &tools {
                        let d = t.description.lines().next().unwrap_or("");
                        if d.is_empty() {
                            println!("  {}", t.name);
                        } else {
                            println!("  {} — {}", t.name, d);
                        }
                    }
                }
                Some(task) => {
                    let tool = tool.unwrap_or_else(|| "sigil_ask".into());
                    println!("\n▶ {tool} …");
                    let result = client.call_tool(&tool, serde_json::json!({ "prompt": task }))?;
                    println!("{}", tool_result_text(&result));
                }
            }
        }
        CapsuleAction::Dev {
            name,
            source,
            model,
        } => {
            let def = reg.resolve(&name).map_err(|e| anyhow::anyhow!(e))?;
            let dev = def.capsule.dev.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "capsule `{name}` has no [capsule.dev] block — add a dev image to iterate on it"
                )
            })?;
            let src = source
                .map(|p| p.to_string_lossy().to_string())
                .or_else(|| def.capsule.source.path.clone())
                .ok_or_else(|| {
                    anyhow::anyhow!("no dev source — pass --source <dir> or set [capsule.source].path")
                })?;
            if !std::path::Path::new(&src).is_dir() {
                anyhow::bail!("dev source is not a directory: {src}");
            }
            if !image_present(&docker.runtime_binary, &dev.image) {
                anyhow::bail!("dev image `{}` not present — build or pull it first", dev.image);
            }
            let mut args: Vec<String> = vec!["run".into(), "--rm".into(), "-it".into()];
            for h in nemesis8::docker::host_alias_entries(&docker.runtime_binary) {
                args.push("--add-host".into());
                args.push(h);
            }
            args.push("-v".into());
            args.push(format!("{src}:/workspace"));
            let mut envs = dev.env.clone();
            envs.push("SIGIL_WORKSPACE=/workspace".into());
            if let Some(m) = model.or_else(|| dev.model.clone()) {
                envs.push(format!("SIGIL_LM_MODEL={m}"));
            }
            for e in &envs {
                args.push("-e".into());
                args.push(e.clone());
            }
            if let Some(ep) = &dev.entrypoint {
                args.push("--entrypoint".into());
                args.push(ep.clone());
            }
            args.push(dev.image.clone());
            args.extend(dev.command.clone());
            println!(
                "→ dev session: {} on {src}\n  iterate, then freeze with `n8 capsule build {name}`\n",
                dev.image
            );
            let status = std::process::Command::new(&docker.runtime_binary)
                .args(&args)
                .status()
                .map_err(|e| anyhow::anyhow!("launching dev session: {e}"))?;
            if !status.success() {
                anyhow::bail!("dev session exited with {status}");
            }
        }
    }
    Ok(())
}

/// True if `runtime image inspect <tag>` succeeds (image is present locally).
fn image_present(runtime: &str, tag: &str) -> bool {
    std::process::Command::new(runtime)
        .args(["image", "inspect", tag])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

async fn handle_services(action: ServicesAction, docker: &DockerOps) -> Result<()> {
    use nemesis8::service_registry::ServiceRegistry;
    let reg = ServiceRegistry::load();

    match action {
        ServicesAction::Up { name } => {
            // One named service, or every template marked enabled = true.
            let specs: Vec<_> = match name {
                Some(n) => vec![reg
                    .resolve(&n)
                    .map_err(|e| anyhow::anyhow!(e))?
                    .service
                    .clone()],
                None => {
                    let mut v: Vec<_> = reg
                        .all()
                        .filter(|d| d.service.enabled)
                        .map(|d| d.service.clone())
                        .collect();
                    v.sort_by(|a, b| a.name.cmp(&b.name));
                    v
                }
            };
            if specs.is_empty() {
                println!("No services to start (none named, none marked `enabled = true`).");
                println!("Available templates: {}", reg.names().join(", "));
                return Ok(());
            }
            for spec in &specs {
                print!("→ {} … ", spec.name);
                use std::io::Write;
                std::io::stdout().flush().ok();
                match docker.ensure_service(spec).await {
                    Ok(st) => println!("up ({}, health: {})", st.state, st.health),
                    Err(e) => println!("FAILED: {e:#}"),
                }
            }
        }
        ServicesAction::Status => {
            let services = docker.list_services().await?;
            if services.is_empty() {
                println!("No managed services running.");
                println!("Start one with: n8 services up <name>");
                println!("Available templates: {}", reg.names().join(", "));
                return Ok(());
            }
            println!("{:<20} {:<12} {:<12} {}", "NAME", "STATE", "HEALTH", "ID");
            println!("{}", "-".repeat(64));
            for s in &services {
                let short = s.id.chars().take(12).collect::<String>();
                println!("{:<20} {:<12} {:<12} {}", s.name, s.state, s.health, short);
            }
            println!("\n{} service(s)", services.len());
        }
        ServicesAction::Down { name } => match name {
            Some(n) => {
                if docker.stop_service(&n).await? {
                    println!("stopped {n}");
                } else {
                    println!("no managed service named '{n}'");
                }
            }
            None => {
                let services = docker.list_services().await?;
                if services.is_empty() {
                    println!("No managed services to stop.");
                    return Ok(());
                }
                for s in &services {
                    docker.stop_service(&s.name).await?;
                    println!("stopped {}", s.name);
                }
            }
        },
        ServicesAction::Logs { name } => {
            // Confirm it's a managed service, then hand off to the runtime CLI
            // for a live `logs -f` (mirrors how the control room tails agents).
            let status = std::process::Command::new(&docker.runtime_binary)
                .args(["logs", "--tail", "200", "-f", &name])
                .status()
                .with_context(|| format!("tailing logs for '{name}'"))?;
            if !status.success() {
                anyhow::bail!("no such service container '{name}' (try: n8 services status)");
            }
        }
    }
    Ok(())
}

/// True if a CLI responds to `--version` (installed + on PATH).
fn cli_present(bin: &str) -> bool {
    std::process::Command::new(bin)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Prompt a yes/no question; defaults to yes on bare Enter. Returns false when
/// stdin isn't a TTY (non-interactive: never auto-install).
fn prompt_yes(question: &str) -> bool {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("{question} [Y/n] ");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ok();
    let a = line.trim().to_lowercase();
    a.is_empty() || a == "y" || a == "yes"
}

/// Gate every command that needs a container runtime. bollard's connect is lazy
/// — it never touches the daemon until the first API call — so without this the
/// user gets a cryptic failure deep inside `build`/`run` instead of being told
/// what to install. Uses the CLI probe (which makes a real daemon round-trip),
/// so it works for ANY runtime on ANY platform: Docker Desktop, a bare dockerd
/// (no Desktop), podman + podman machine, or Docker inside WSL2. Exits the
/// process with guidance if nothing usable is found.
fn preflight_runtime_or_exit() {
    if std::env::var("NEMESIS8_STUB_RUNTIME").is_ok() {
        return;
    }
    // Offers to start an installed-but-down runtime (and polls), or to install
    // one; only exits if a usable runtime still isn't up. Quiet on success.
    if !ensure_runtime_interactive(false) {
        std::process::exit(1);
    }
}

/// Accurate, platform-aware guidance when no runtime responds. Distinguishes
/// "installed but not running" (just start it) from "not installed" (offer to
/// install Podman, the free/OSS default).
fn runtime_missing_help(probe: &runtime::RuntimeProbe) {
    let have_docker = cli_present("docker");
    let have_podman = cli_present("podman");

    eprintln!("No working container runtime found.");
    eprintln!();

    if have_docker || have_podman {
        // Installed but the daemon/machine isn't up.
        if have_docker {
            eprintln!("  Docker is installed but its daemon isn't responding.");
            #[cfg(target_os = "windows")]
            eprintln!("    Start Docker Desktop and wait until it reports 'running'.");
            #[cfg(target_os = "macos")]
            eprintln!("    Start Docker Desktop (or Colima) and wait until it's ready.");
            #[cfg(target_os = "linux")]
            eprintln!("    Start it:  sudo systemctl start docker");
        }
        if have_podman {
            eprintln!("  Podman is installed but no machine/socket is running.");
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            eprintln!("    Start its VM:  podman machine start   (first run: podman machine init && podman machine start)");
            #[cfg(target_os = "linux")]
            eprintln!("    Start its socket:  systemctl --user start podman.socket");
        }
        eprintln!();
        eprintln!("Then re-run. 'nemesis8 doctor' shows full diagnostics.");
        for e in &probe.errors {
            eprintln!("    ({e})");
        }
        return;
    }

    // Nothing installed → offer Podman.
    offer_install_podman();
    eprintln!();
    eprintln!("After installing, run 'nemesis8 doctor' to verify.");
}

/// Offer to install Podman (free/OSS). Prompts before acting; falls back to
/// printed instructions when non-interactive or the package manager is absent.
fn offer_install_podman() {
    #[cfg(target_os = "macos")]
    {
        if cli_present("brew") {
            if prompt_yes("Install Podman via Homebrew now?") {
                install_podman_brew();
                return;
            }
            eprintln!("  Install later:  brew install podman && podman machine start");
        } else {
            eprintln!("  Install Homebrew, then:  brew install podman && podman machine start");
            eprintln!("  Or Docker Desktop:  https://docs.docker.com/desktop/install/mac/");
        }
    }

    #[cfg(target_os = "windows")]
    {
        if cli_present("winget") {
            if prompt_yes("Install Podman now via winget?") {
                install_podman_winget();
                return;
            }
            eprintln!("  Install later:  winget install -e --id RedHat.Podman");
            eprintln!("  then (new terminal):  podman machine init && podman machine start");
        } else {
            eprintln!("  Podman Desktop:  https://podman-desktop.io");
            eprintln!("  Or Docker Desktop:  https://docs.docker.com/desktop/install/windows/");
        }
    }

    #[cfg(target_os = "linux")]
    {
        let os = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
        let id = os
            .lines()
            .find(|l| l.starts_with("ID="))
            .map(|l| l.trim_start_matches("ID=").trim_matches('"').to_lowercase())
            .unwrap_or_default();
        let cmd = match id.as_str() {
            "fedora" | "rhel" | "centos" | "rocky" | "almalinux" => "sudo dnf install -y podman",
            "arch" | "manjaro" | "endeavouros" => "sudo pacman -S --noconfirm podman",
            _ => "sudo apt-get install -y podman",
        };
        eprintln!("  Install Podman:  {cmd}");
    }
}

/// Install Podman on Windows via winget. PATH won't refresh inside this process,
/// so we hand the machine-init/start back to the user in a fresh terminal.
#[cfg(target_os = "windows")]
fn install_podman_winget() {
    println!("Installing Podman via winget...");
    let ok = std::process::Command::new("winget")
        .args([
            "install",
            "-e",
            "--id",
            "RedHat.Podman",
            "--accept-source-agreements",
            "--accept-package-agreements",
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        eprintln!("winget install failed. Try manually:  winget install -e --id RedHat.Podman");
        return;
    }
    println!("[OK] Podman installed.");
    println!("Open a NEW terminal, then run:");
    println!("    podman machine init && podman machine start");
    println!("...and re-run your nemesis8 command.");
}

/// Detect the container runtime and offer to install Podman if nothing is found.
/// Used by `nemesis8 init`.
/// Ensure a usable container runtime is up, interactively. Returns true when one
/// is ready. If a runtime is installed but its daemon/VM is down, OFFERS to start
/// it (and polls until ready); if nothing usable is installed, offers to install
/// Podman. Non-interactive callers (no tty) fall back to printed guidance — the
/// prompts default to no, so scripts/CI never hang. `verbose` prints an [OK] line
/// on success (for `n8 init`/`doctor`); the build/run preflight stays quiet.
fn ensure_runtime_interactive(verbose: bool) -> bool {
    let probe = runtime::detect_runtime();

    if !probe.available.is_empty() {
        // On Windows, a dockerd that lives only inside WSL has no Windows pipe,
        // so this binary can't use it — guide instead of pretending it works.
        #[cfg(target_os = "windows")]
        {
            use runtime::ContainerRuntime;
            let only_wsl = probe
                .available
                .iter()
                .all(|r| matches!(r, ContainerRuntime::Wsl2Docker { .. }));
            if only_wsl {
                if let Some(ContainerRuntime::Wsl2Docker { distro, .. }) = probe.available.first() {
                    eprintln!("Docker is only reachable inside WSL (distro '{distro}').");
                    eprintln!("The Windows nemesis8 binary can't talk to it directly. Pick one:");
                    eprintln!("  - Docker Desktop with WSL integration (exposes a Windows pipe):");
                    eprintln!("      https://docs.docker.com/desktop/install/windows/");
                    eprintln!("  - Or run nemesis8 from inside that distro:  wsl -d {distro}");
                }
                return false;
            }
        }
        if verbose {
            println!(
                "[OK] container runtime available ({})",
                probe.recommended.as_deref().unwrap_or("detected")
            );
        }
        return true;
    }

    // Installed but down → offer to start it, then poll until ready.
    if let Some(down) = probe.installed_down.first() {
        eprintln!("{} is installed but not running.", down.label);
        if down.can_autostart && prompt_yes(&format!("Start {} now?", down.label)) {
            match runtime::start_runtime(&down.name) {
                Ok(()) => {
                    println!("[OK] {} is up.", down.label);
                    return true;
                }
                Err(e) => {
                    eprintln!("Couldn't start it automatically: {e}");
                    eprintln!("  Start it manually:  {}", down.start_hint);
                }
            }
        } else {
            eprintln!("  Start it manually:  {}", down.start_hint);
        }
        // If another runtime is also installed-but-down, surface the switch.
        if probe.installed_down.len() > 1 {
            let others: Vec<&str> = probe.installed_down[1..]
                .iter()
                .map(|d| d.label.as_str())
                .collect();
            eprintln!("  Or start instead:  {}", others.join(", "));
        }
        return false;
    }

    // Nothing installed → offer to install Podman (existing flow).
    runtime_missing_help(&probe);
    false
}

/// Install Podman via Homebrew and start the Podman machine (macOS).
#[cfg(target_os = "macos")]
fn install_podman_brew() {
    println!("Installing Podman...");
    let brew_ok = std::process::Command::new("brew")
        .args(["install", "podman"])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if !brew_ok {
        eprintln!("brew install podman failed. Try running it manually.");
        return;
    }

    // Check if a machine already exists
    let machine_exists = std::process::Command::new("podman")
        .args(["machine", "list", "--format", "{{.Name}}"])
        .output()
        .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false);

    if !machine_exists {
        println!("Initializing Podman machine (this takes ~1-2 minutes)...");
        let init_ok = std::process::Command::new("podman")
            .args(["machine", "init"])
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !init_ok {
            eprintln!("podman machine init failed. Try running it manually.");
            return;
        }
    }

    println!("Starting Podman machine...");
    let start_ok = std::process::Command::new("podman")
        .args(["machine", "start"])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if start_ok {
        println!("[OK] Podman is running.");
    } else {
        eprintln!("podman machine start failed. Try running it manually.");
    }
}

/// Scaffold a .nemesis8.toml config in the target directory
fn init_config(workspace: &Path) -> Result<()> {
    ensure_runtime_interactive(true);
    println!();

    let config_path = workspace.join(".nemesis8.toml");
    if config_path.exists() {
        eprintln!("Config already exists: {}", config_path.display());
        eprintln!("Edit it directly or delete it to re-initialize.");
        return Ok(());
    }

    let dir_name = workspace
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "project".to_string());

    // Seed mcp_tools from the current effective selection (home base ⊕ anything
    // local) — so `init` in a fresh dir starts with the tools you're already
    // using, not a hardcoded list. cwd has no config yet, so this is home's set.
    let seed = nemesis8::config::Config::load_layered(workspace).mcp_tools;
    let template = nemesis8::config::Config::scaffold_template(&dir_name, &seed);

    std::fs::write(&config_path, &template)?;
    println!("Created {}", config_path.display());
    println!("Edit this file to configure MCP tools, mounts, and environment variables.");
    Ok(())
}

/// Render the gateway's scheduled triggers as a table (or raw JSON).
fn print_schedules(triggers: &[nemesis8::scheduler::TriggerRecord], json: bool) {
    if json {
        println!("{}", serde_json::to_string_pretty(triggers).unwrap_or_default());
        return;
    }
    if triggers.is_empty() {
        println!("No schedules.");
        return;
    }
    println!(
        "{:<16} {:<26} {:<22} {:<16} {}",
        "ID", "TITLE", "SCHEDULE", "NEXT (UTC)", "LAST"
    );
    println!("{}", "-".repeat(96));
    for t in triggers {
        let next = if !t.enabled {
            "(disabled)".to_string()
        } else {
            t.next_fire()
                .map(|d| d.format("%m-%d %H:%M").to_string())
                .unwrap_or_else(|| "—".to_string())
        };
        let last = match (t.last_status.as_deref(), t.last_error.as_deref()) {
            (Some("error"), Some(e)) => format!("error: {}", clip_str(e, 30)),
            (Some(s), _) => match t.last_agent_id.as_deref() {
                Some(agent) => format!("{s} · {agent}"),
                None => s.to_string(),
            },
            _ => "—".to_string(),
        };
        println!(
            "{:<16} {:<26} {:<22} {:<16} {}",
            t.id,
            clip_str(&t.title, 25),
            describe_schedule(&t.schedule),
            next,
            last
        );
    }
}

/// One-line description of a schedule mode.
fn describe_schedule(s: &nemesis8::scheduler::Schedule) -> String {
    use nemesis8::scheduler::Schedule;
    match s {
        Schedule::Once { at } => format!("once {}", at.format("%m-%d %H:%M")),
        Schedule::Daily { time, timezone } => format!("daily {time} {timezone}"),
        Schedule::Interval { minutes } => format!("every {minutes}m"),
    }
}

/// Truncate to `max` chars with a trailing ellipsis.
fn clip_str(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

/// Dispatch `n8 schedules` subcommands against the gateway's `/triggers` API.
/// `cwd_workspace`/`provider`/`model`/`danger` are the launch context stamped
/// onto a trigger at create time, so a scheduled fire runs in that workspace
/// (with its tools) under that provider.
async fn handle_schedules(
    gateway_url: &str,
    token: Option<String>,
    cmd: &Option<nemesis8::cli::ScheduleCmd>,
    cwd_workspace: Option<&str>,
    provider: Option<&str>,
    model: Option<&str>,
    danger: bool,
) {
    use nemesis8::cli::ScheduleCmd;
    // The gateway's routes are bearer-gated once a token is set; send the same
    // token the gateway itself reads (--token / NEMESIS8_TOKEN / keychain).
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(t) = token.as_deref() {
        if let Ok(v) = reqwest::header::HeaderValue::from_str(&format!("Bearer {t}")) {
            headers.insert(reqwest::header::AUTHORIZATION, v);
        }
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .default_headers(headers)
        .build()
        .unwrap_or_default();
    match cmd {
        None => list_schedules(&client, gateway_url, false).await,
        Some(ScheduleCmd::List { json }) => list_schedules(&client, gateway_url, *json).await,
        Some(ScheduleCmd::Create {
            title,
            prompt,
            every,
            daily,
            once,
            timezone,
            tag,
            env,
            identity,
            timeout,
        }) => {
            // Exactly one of the three schedule modes; build the tagged Schedule.
            let schedule = match (every, daily, once) {
                (Some(m), None, None) => serde_json::json!({"type": "interval", "minutes": m}),
                (None, Some(t), None) => {
                    serde_json::json!({"type": "daily", "time": t, "timezone": timezone})
                }
                (None, None, Some(at)) => serde_json::json!({"type": "once", "at": at}),
                _ => {
                    eprintln!("Specify exactly one of --every / --daily / --once.");
                    return;
                }
            };
            let mut env_map = serde_json::Map::new();
            for kv in env {
                match kv.split_once('=') {
                    Some((k, v)) if !k.is_empty() => {
                        env_map.insert(k.to_string(), serde_json::Value::String(v.to_string()));
                    }
                    _ => {
                        eprintln!("--env expects KEY=VALUE, got '{kv}'.");
                        return;
                    }
                }
            }
            let body = serde_json::json!({
                "title": title, "prompt_text": prompt, "schedule": schedule, "tags": tag,
                // Stamp the launch context so the scheduler runs the fire in this
                // workspace (loading its mcp_tools) under this provider.
                "workspace": cwd_workspace,
                "provider": provider,
                "model": model,
                "danger": if danger { Some(true) } else { None::<bool> },
                "env": env_map,
                "identity": identity,
                "timeout_secs": timeout,
            });
            match client
                .post(format!("{gateway_url}/triggers"))
                .json(&body)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    match resp.json::<nemesis8::scheduler::TriggerRecord>().await {
                        Ok(t) => {
                            let next = t
                                .next_fire()
                                .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
                                .unwrap_or_else(|| "—".to_string());
                            println!(
                                "Created {} — {} · next fire {}",
                                t.id,
                                describe_schedule(&t.schedule),
                                next
                            );
                        }
                        Err(_) => println!("Created."),
                    }
                }
                Ok(resp) => {
                    let code = resp.status();
                    eprintln!(
                        "Create failed: HTTP {code} {}",
                        resp.text().await.unwrap_or_default()
                    );
                }
                Err(e) => eprintln!("Create failed (is the gateway running?): {e}"),
            }
        }
        Some(ScheduleCmd::Rm { id }) => {
            match client
                .delete(format!("{gateway_url}/triggers/{id}"))
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => println!("Removed {id}"),
                Ok(resp) => eprintln!("Remove failed: HTTP {}", resp.status()),
                Err(e) => eprintln!("Remove failed (is the gateway running?): {e}"),
            }
        }
        Some(ScheduleCmd::Enable { id }) => {
            set_schedule_enabled(&client, gateway_url, id, true).await
        }
        Some(ScheduleCmd::Disable { id }) => {
            set_schedule_enabled(&client, gateway_url, id, false).await
        }
    }
}

async fn list_schedules(client: &reqwest::Client, gateway_url: &str, json: bool) {
    match client.get(format!("{gateway_url}/triggers")).send().await {
        Ok(resp) => match resp.json::<Vec<nemesis8::scheduler::TriggerRecord>>().await {
            Ok(triggers) => print_schedules(&triggers, json),
            Err(e) => eprintln!("Failed to read schedules: {e}"),
        },
        Err(_) => eprintln!(
            "No gateway reachable at {gateway_url} — the scheduler runs inside the gateway; \
             start it with `n8 serve`."
        ),
    }
}

async fn set_schedule_enabled(client: &reqwest::Client, gateway_url: &str, id: &str, enabled: bool) {
    let body = serde_json::json!({ "enabled": enabled });
    match client
        .put(format!("{gateway_url}/triggers/{id}"))
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            println!("{} {id}", if enabled { "Enabled" } else { "Disabled" })
        }
        Ok(resp) => eprintln!("Update failed: HTTP {}", resp.status()),
        Err(e) => eprintln!("Update failed (is the gateway running?): {e}"),
    }
}

/// Before an interactive agent run, prompt for any REQUIRED secret an enabled
/// tool declares (its `# n8:secrets` header) that isn't in the keychain or host
/// env, and store it. Silent no-op off a TTY (piped / unattended) or when the
/// keychain is unavailable — build_env still warns on those paths.
fn prompt_for_missing_tool_secrets(config: &Config) {
    use nemesis8::{mcp_secrets, secrets};
    if !io::stdin().is_terminal() || !secrets::available() {
        return;
    }
    let missing: Vec<String> = mcp_secrets::required_for_enabled(&config.mcp_tools)
        .into_iter()
        .filter(|n| secrets::get(n).ok().flatten().is_none() && std::env::var(n).is_err())
        .collect();
    if missing.is_empty() {
        return;
    }
    eprintln!(
        "[nemesis8] {} enabled-tool secret(s) not set — enter now (blank/Esc to skip):",
        missing.len()
    );
    for name in missing {
        match read_secret_value(&format!("  {name}: ")) {
            Ok(v) if !v.is_empty() => match secrets::set(&name, &v) {
                Ok(()) => eprintln!("  stored {name} = {}", secrets::mask(&v)),
                Err(e) => eprintln!("  failed to store {name}: {e}"),
            },
            _ => eprintln!("  skipped {name}"),
        }
    }
}

/// Handle `n8 secrets` subcommands: set / status / remove secrets in the OS
/// keychain (Windows Credential Manager / macOS Keychain / Linux Secret
/// Service). Raw values are never printed — only masked previews.
fn handle_secrets(cmd: &SecretsCmd) -> Result<()> {
    use nemesis8::secrets;
    match cmd {
        SecretsCmd::Set { name } => {
            let value = read_secret_value(&format!("Value for {name}: "))?;
            if value.is_empty() {
                anyhow::bail!("no value entered — {name} left unchanged");
            }
            secrets::set(name, &value)?;
            println!("Stored {name} = {}", secrets::mask(&value));
        }
        SecretsCmd::Status { name } => match name {
            // By-name query — you must know the name; the store is never
            // enumerated. Shows the value masked, never in the clear.
            Some(name) => match secrets::get(name)? {
                Some(v) => println!("{name}: set ({})", secrets::mask(&v)),
                None => println!("{name}: not set"),
            },
            // No name → store health only, never contents.
            None => {
                if secrets::available() {
                    println!("secret store: available ({})", secrets::backend());
                    println!("check one: `n8 secrets status <NAME>`  ·  set/remove: `set`/`rm`");
                } else {
                    println!("secret store: UNAVAILABLE — no OS keychain backend on this host");
                    println!("set values via [env]/env_imports instead, or run on a keyring-enabled host");
                }
            }
        },
        SecretsCmd::Rm { name } => {
            secrets::delete(name)?;
            println!("Removed {name}");
        }
    }
    Ok(())
}

/// Read a secret value from the terminal WITHOUT echoing it. On a TTY this uses
/// crossterm raw mode (chars accumulate silently until Enter); off a TTY (piped
/// input) it falls back to reading one plain line from stdin. Ctrl+C / Esc abort.
fn read_secret_value(prompt: &str) -> Result<String> {
    // Non-interactive stdin (pipe/redirect): read a single line as the value.
    if !io::stdin().is_terminal() {
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        return Ok(line
            .trim_end_matches(|c: char| c == '\n' || c == '\r')
            .to_string());
    }

    use crossterm::event::{read, Event, KeyCode, KeyEventKind, KeyModifiers};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

    print!("{prompt}");
    io::stdout().flush().ok();

    enable_raw_mode()?;
    let mut value = String::new();
    let outcome = loop {
        match read() {
            Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => {
                let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                match k.code {
                    KeyCode::Enter => break Ok(()),
                    KeyCode::Esc => break Err(anyhow::anyhow!("cancelled")),
                    KeyCode::Char('c') if ctrl => break Err(anyhow::anyhow!("cancelled")),
                    KeyCode::Char(c) => {
                        value.push(c);
                        // Echo a mask char so a typed/pasted value is visibly
                        // registered (shows **** without revealing the secret).
                        print!("*");
                        io::stdout().flush().ok();
                    }
                    KeyCode::Backspace => {
                        if value.pop().is_some() {
                            // Erase one mask char: back, overwrite, back.
                            print!("\u{8} \u{8}");
                            io::stdout().flush().ok();
                        }
                    }
                    _ => {}
                }
            }
            Ok(_) => {}
            Err(e) => break Err(anyhow::anyhow!(e)),
        }
    };
    disable_raw_mode().ok();
    println!(); // move off the (never echoed) prompt line
    outcome?;
    Ok(value)
}

/// Handle mount subcommands: add, remove, list
fn handle_mount(action: &MountAction, workspace: &Path) -> Result<()> {
    let config_path = workspace.join(".nemesis8.toml");
    if !config_path.is_file() {
        // Check parent directories
        let mut dir = workspace.parent();
        let mut found = None;
        while let Some(d) = dir {
            let p = d.join(".nemesis8.toml");
            if p.is_file() {
                found = Some(p);
                break;
            }
            dir = d.parent();
        }
        if found.is_none() {
            anyhow::bail!("No .nemesis8.toml found. Run 'nemesis8 init' first.");
        }
    }

    let search_path = {
        let mut dir = Some(workspace.to_path_buf());
        let mut result = config_path.clone();
        while let Some(d) = dir {
            let p = d.join(".nemesis8.toml");
            if p.is_file() {
                result = p;
                break;
            }
            dir = d.parent().map(|p| p.to_path_buf());
        }
        result
    };

    match action {
        MountAction::Add { host, container } => {
            let host_path = std::fs::canonicalize(host)
                .unwrap_or_else(|_| PathBuf::from(host));
            let dirname = host_path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("mount");
            let container_path = container.clone()
                .unwrap_or_else(|| format!("/workspace/{dirname}"));

            let mut content = std::fs::read_to_string(&search_path)?;
            content.push_str(&format!(
                "\n[[mounts]]\nhost = \"{}\"\ncontainer = \"{}\"\n",
                host_path.display().to_string().replace('\\', "/"),
                container_path
            ));
            std::fs::write(&search_path, content)?;
            println!("Added mount: {} -> {}", host_path.display(), container_path);
        }
        MountAction::Remove { host } => {
            let content = std::fs::read_to_string(&search_path)?;
            let mut lines: Vec<&str> = content.lines().collect();
            let mut i = 0;
            let mut removed = false;
            while i < lines.len() {
                if lines[i].trim() == "[[mounts]]" {
                    // Check if next line has the host we want to remove
                    let block_start = i;
                    let mut block_end = i + 1;
                    let mut matches = false;
                    while block_end < lines.len() && !lines[block_end].trim().starts_with("[[") && !lines[block_end].trim().starts_with("[") {
                        if lines[block_end].contains(host) {
                            matches = true;
                        }
                        block_end += 1;
                    }
                    if matches {
                        for _ in block_start..block_end {
                            lines.remove(block_start);
                        }
                        removed = true;
                        continue;
                    }
                }
                i += 1;
            }
            if removed {
                std::fs::write(&search_path, lines.join("\n"))?;
                println!("Removed mount for: {host}");
            } else {
                println!("No mount found matching: {host}");
            }
        }
        MountAction::List => {
            let config = Config::load_or_default(&search_path);
            if config.mounts.is_empty() {
                println!("No mounts configured.");
            } else {
                println!("{:<50} {}", "HOST", "CONTAINER");
                println!("{}", "-".repeat(70));
                for m in &config.mounts {
                    println!("{:<50} {}", m.host, m.container);
                }
            }
        }
    }
    Ok(())
}

/// Parse `# requires: pkg1, pkg2` lines from a Python file header.
fn parse_requires(content: &str) -> Vec<String> {
    content
        .lines()
        .take(30) // only scan the header
        .filter_map(|line| {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("# requires:") {
                Some(rest.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>())
            } else {
                None
            }
        })
        .flatten()
        .collect()
}

fn handle_mcp(
    action: &McpAction,
    workspace: &Path,
    image_tag: Option<&str>,
    discovered_identities: Vec<nemesis8::ferricula::Identity>,
) -> Result<()> {
    let codex_home = nemesis8::paths::data_home();
    let mcp_dir = codex_home.join("mcp");
    let packages_dir = codex_home.join("mcp-packages");
    std::fs::create_dir_all(&mcp_dir)?;

    // Find .nemesis8.toml
    let config_path = {
        let mut dir = Some(workspace.to_path_buf());
        let mut found = workspace.join(".nemesis8.toml");
        while let Some(d) = dir {
            let p = d.join(".nemesis8.toml");
            if p.is_file() { found = p; break; }
            dir = d.parent().map(|p| p.to_path_buf());
        }
        found
    };

    match action {
        McpAction::Add { file, requires } => {
            if !file.is_file() {
                anyhow::bail!("File not found: {}", file.display());
            }
            let filename = file.file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| anyhow::anyhow!("invalid filename"))?
                .to_string();
            if !filename.ends_with(".py") {
                anyhow::bail!("MCP tools must be .py files");
            }

            let content = std::fs::read_to_string(&file)?;

            // Collect deps from file header + --requires flag
            let mut deps: Vec<String> = parse_requires(&content);
            for r in requires.iter() {
                for pkg in r.split(',') {
                    let pkg = pkg.trim().to_string();
                    if !pkg.is_empty() && !deps.contains(&pkg) {
                        deps.push(pkg);
                    }
                }
            }

            // Copy file to ~/.nemesis8/home/mcp/
            let dest = mcp_dir.join(&filename);
            std::fs::copy(&file, &dest)?;
            println!("Copied {} -> {}", file.display(), dest.display());

            // Install deps into ~/.nemesis8/home/mcp-packages/ via one-off container
            if !deps.is_empty() {
                std::fs::create_dir_all(&packages_dir)?;
                let image = image_tag.unwrap_or("nemesis8:latest");
                let codex_home_docker = nemesis8::docker::to_docker_path(&codex_home.display().to_string());
                println!("Installing deps: {}", deps.join(", "));
                let mut args = vec![
                    "run".to_string(), "--rm".to_string(),
                    format!("-v={codex_home_docker}:/opt/nemesis8:rw"),
                    image.to_string(),
                    "/opt/mcp-venv/bin/pip".to_string(),
                    "install".to_string(),
                    "--target=/opt/nemesis8/mcp-packages".to_string(),
                    "--quiet".to_string(),
                ];
                args.extend(deps.iter().cloned());
                let runtime = nemesis8::docker::detect_runtime_binary();
                let status = std::process::Command::new(runtime)
                    .args(&args)
                    .status()
                    .context("running container runtime for pip install")?;
                if !status.success() {
                    anyhow::bail!("pip install failed");
                }
                println!("Deps installed to {}", packages_dir.display());
            }

            // Update mcp_tools in .nemesis8.toml
            if config_path.is_file() {
                let toml_content = std::fs::read_to_string(&config_path)?;
                let mut doc = toml_content.parse::<toml_edit::DocumentMut>()
                    .context("parsing .nemesis8.toml")?;
                let tools = doc["mcp_tools"]
                    .or_insert(toml_edit::Item::Value(toml_edit::Value::Array(toml_edit::Array::new())))
                    .as_array_mut()
                    .context("mcp_tools must be an array")?;
                let already = tools.iter().any(|v: &toml_edit::Value| v.as_str() == Some(filename.as_str()));
                if !already {
                    tools.push(filename.as_str());
                    std::fs::write(&config_path, doc.to_string())?;
                    println!("Registered '{}' in mcp_tools", filename);
                } else {
                    println!("'{}' already in mcp_tools", filename);
                }
            } else {
                println!("No .nemesis8.toml found — add '{}' to mcp_tools manually", filename);
            }
        }

        McpAction::List => {
            let installed: Vec<_> = std::fs::read_dir(&mcp_dir)
                .map(|rd| rd.filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().map_or(false, |x| x == "py"))
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect())
                .unwrap_or_default();
            if installed.is_empty() {
                println!("No MCP tools installed in {}", mcp_dir.display());
            } else {
                let config = Config::load_or_default(&config_path);
                println!("{:<40} {}", "TOOL", "REGISTERED");
                println!("{}", "-".repeat(50));
                for name in &installed {
                    let registered = config.mcp_tools.contains(name);
                    println!("{:<40} {}", name, if registered { "yes" } else { "no" });
                }
            }
            // Ferricula identities: discovered from Docker labels at every
            // launch and offered as MCP servers; a workspace opts in by name
            // (see src/ferricula.rs).
            let config = Config::load_or_default(&config_path);
            if nemesis8::ferricula::enabled(&config) {
                let mut identities = discovered_identities;
                for id in identities.iter_mut().filter(|i| i.is_running()) {
                    nemesis8::ferricula::probe(id);
                }
                let give_all = nemesis8::ferricula::auto_enable(&config);
                println!();
                if identities.is_empty() {
                    println!(
                        "Ferricula identities: none found (containers labelled `ferricula.identity` are offered as MCP servers at launch)"
                    );
                } else {
                    println!(
                        "{:<12} {:<9} {:<9} {:<22} {:<10} {}",
                        "IDENTITY", "STATE", "MODE", "CONTAINER", "HERE", "MCP (as the agent sees it)"
                    );
                    println!("{}", "-".repeat(100));
                    for id in &identities {
                        let how = if !id.is_running() {
                            "(not running — not offered)".to_string()
                        } else {
                            match id.transport() {
                                nemesis8::ferricula::Transport::Http => format!("http {}", id.container_url()),
                                nemesis8::ferricula::Transport::Bridge => {
                                    format!("stdio bridge {} (container /mcp is 404)", id.bridge_file_name())
                                }
                            }
                        };
                        let here = if !id.is_running() {
                            "-"
                        } else if give_all || id.opted_in(&config.mcp_tools) {
                            "enabled"
                        } else {
                            "opt-in"
                        };
                        println!(
                            "{:<12} {:<9} {:<9} {:<22} {:<10} {}",
                            id.server_name(),
                            id.state,
                            id.mode.as_deref().unwrap_or("?"),
                            id.container,
                            here,
                            how
                        );
                    }
                    if !give_all && identities.iter().any(|i| i.is_running() && !i.opted_in(&config.mcp_tools)) {
                        println!(
                            "opt-in: add the identity's name to mcp_tools in {} (or toggle it in the tools picker); \
                             [integrations] ferricula_auto_enable = true gives every identity to every agent",
                            config_path.display()
                        );
                    }
                    let envs: std::collections::BTreeSet<&str> =
                        identities.iter().filter(|i| i.is_running()).map(|i| i.token_env.as_str()).collect();
                    for e in envs {
                        let set = nemesis8::secrets::get(e).ok().flatten().is_some() || std::env::var(e).is_ok();
                        println!(
                            "token env {e}: {}",
                            if set { "set" } else { "NOT SET — store it with `n8 secrets set` so agents can authenticate" }
                        );
                    }
                }
            }
        }

        McpAction::Remove { name } => {
            let dest = mcp_dir.join(&name);
            if dest.is_file() {
                std::fs::remove_file(&dest)?;
                println!("Removed {}", dest.display());
            } else {
                println!("Not found: {}", dest.display());
            }
            // Remove from mcp_tools
            if config_path.is_file() {
                let toml_content = std::fs::read_to_string(&config_path)?;
                let mut doc = toml_content.parse::<toml_edit::DocumentMut>()
                    .context("parsing .nemesis8.toml")?;
                if let Some(tools) = doc["mcp_tools"].as_array_mut() {
                    let idx = tools.iter().position(|v: &toml_edit::Value| v.as_str() == Some(name.as_str()));
                    if let Some(i) = idx {
                        tools.remove(i);
                        std::fs::write(&config_path, doc.to_string())?;
                        println!("Removed '{}' from mcp_tools", name);
                    }
                }
            }
        }
        McpAction::Test { provider } => {
            run_mcp_config_test(workspace, provider.as_deref())?;
        }
    }
    Ok(())
}

/// `n8 mcp test` — run every provider's config pipeline (tools → capability
/// adaptation → generation → hyperia injection) with THIS workspace's tools,
/// then validate the output against the provider's schema expectations. This
/// is the same lib code the container's nemesis8-entry executes, so a PASS
/// here means the provider will load the config it gets at launch.
fn adapt_mcp_tools_for_provider(
    http_mcp_unsupported: bool,
    tools: &[String],
    disabled_builtins: &[String],
    registry: &nemesis8::mcp_registry::McpRegistry,
    shim_exists: &dyn Fn(&str) -> bool,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut disabled_p = disabled_builtins.to_vec();
    if !http_mcp_unsupported {
        return (tools.to_vec(), disabled_p, Vec::new());
    }
    let (mut adapted, mut notes) =
        nemesis8::config::adapt_tools_http_unsupported(tools, registry, shim_exists);
    let (def_shims, def_disable, def_notes) =
        nemesis8::config::default_http_servers_for_stdio_only(registry, &disabled_p, shim_exists);
    notes.extend(def_notes);
    for s in def_shims {
        if !adapted.contains(&s) {
            adapted.push(s);
        }
    }
    for d in def_disable {
        if !disabled_p.contains(&d) {
            disabled_p.push(d);
        }
    }
    (adapted, disabled_p, notes)
}

fn run_mcp_config_test(workspace: &Path, only: Option<&str>) -> Result<()> {
    use nemesis8::config as cfg;
    let config = nemesis8::config::Config::load_layered(workspace);
    let registry = nemesis8::mcp_registry::McpRegistry::load();
    let providers = nemesis8::provider_registry::ProviderRegistry::load();

    // Where stdio shims / .py tools can live host-side: the project MCP/ dir
    // (what the image bakes) and the data-home mcp drawer (the volume).
    let mcp_src = nemesis8::project_dir_fn().join("MCP");
    let drawer = nemesis8::paths::data_home().join("mcp");
    let shim_exists = |name: &str| mcp_src.join(name).is_file() || drawer.join(name).is_file();

    // Stage 1, same as entry: keep URLs, present .py files, registry names.
    let tools: Vec<String> = config
        .mcp_tools
        .iter()
        .filter(|t| {
            t.starts_with("http://")
                || t.starts_with("https://")
                || shim_exists(t)
                || registry.get(t.trim_end_matches(".py")).is_some()
        })
        .cloned()
        .collect();
    let dropped: Vec<&String> = config.mcp_tools.iter().filter(|t| !tools.contains(t)).collect();

    println!("workspace tools ({}): {:?}", config.mcp_tools.len(), config.mcp_tools);
    if !dropped.is_empty() {
        println!("unresolvable (not a URL / file / registry name): {dropped:?}");
    }
    println!();
    println!("{:<14} {:<6} {:<10} {:>5}  RESULT", "PROVIDER", "FMT", "STYLE", "TOOLS");

    let hyperia_url = "http://host.docker.internal:9800/mcp"; // shape test — no probe needed
    let tmp = std::env::temp_dir().join(format!("n8-mcp-test-{}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    let mut failed = 0usize;

    for def in providers.all() {
        let spec = &def.provider;
        if only.is_some_and(|o| o != spec.name) {
            continue;
        }
        let cd = &spec.config_dir;
        let style = if cd.mcp_http_style.is_empty() { "gemini" } else { cd.mcp_http_style.as_str() };
        if cd.filename.is_empty() || cd.mcp_key.is_empty() {
            println!("{:<14} {:<6} {:<10} {:>5}  SKIP (no MCP config)", spec.name, cd.format, style, "-");
            continue;
        }

        // Capability adaptation (the antigravity path) — shared lib fn, plus
        // enabled-by-default HTTP server stdio substitution (mirroring entry.rs).
        let (tools_p, disabled_p, notes) = adapt_mcp_tools_for_provider(
            cd.http_mcp_unsupported,
            &tools,
            &config.disabled_builtins,
            &registry,
            &shim_exists,
        );

        // Generation — the exact generators entry uses.
        let content = match cd.format.as_str() {
            "toml" => cfg::generate_toml_config_provider(&tools_p, "/opt/mcp-venv/bin/python3", &disabled_p, &cd.mcp_headers_key, cd.mcp_header_env_reference),
            _ => cfg::generate_json_config_styled_disabled(&tools_p, "/opt/mcp-venv/bin/python3", style, &disabled_p),
        };

        // Hyperia injection under the entry's exact rule: never for
        // http_mcp_unsupported providers, never when already wired.
        let path = tmp.join(format!("{}-{}", spec.name, cd.filename));
        std::fs::write(&path, &content)?;
        let hyperia_already = tools_p.iter().any(|t| {
            let s = t.trim_end_matches(".py");
            s == "hyperia" || s == "hyperia-mcp"
        });
        if !hyperia_already && !cd.http_mcp_unsupported {
            let _ = cfg::inject_hyperia_server_provider(&path, &cd.format, &cd.mcp_key, style, hyperia_url, &cd.mcp_headers_key, cd.mcp_header_env_reference, cd.mcp_bearer_env_var.as_deref(), cd.mcp_approval_mode.as_deref());
        }
        let final_content = std::fs::read_to_string(&path).unwrap_or(content);

        let problems = cfg::validate_provider_config(&cd.format, style, &cd.mcp_key, cd.http_mcp_unsupported, &final_content);
        let verdict = if problems.is_empty() { "PASS" } else { failed += 1; "FAIL" };
        println!("{:<14} {:<6} {:<10} {:>5}  {}", spec.name, cd.format, style, tools_p.len(), verdict);
        for n in &notes {
            println!("{:14}   note: {n}", "");
        }
        for p in &problems {
            println!("{:14}   FAIL: {p}", "");
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
    if failed > 0 {
        anyhow::bail!("{failed} provider config(s) failed validation");
    }
    println!("\nall provider configs validate");
    Ok(())
}

/// Resolve session directories — always includes host default, plus any config dirs that exist
/// Build (session_dir, provider_name) pairs by expanding each provider's
/// session_dirs against the data home (~/.nemesis8/home). Used to annotate listings and
/// to detect which provider owns a given session at resume time.
/// List + provider-annotate all local sessions (the picker's resume targets).
fn list_sessions_annotated(config: &Config) -> Result<Vec<session::SessionInfo>> {
    let dirs = resolve_session_dirs(config);
    let dir_refs: Vec<&str> = dirs.iter().map(|s| s.as_str()).collect();
    let mut sessions = session::list_sessions(&dir_refs)?;
    let dir_to_provider = provider_dir_map();
    session::annotate_providers(&mut sessions, &dir_to_provider);
    Ok(sessions)
}

/// Build the running-agent list (the picker's attach targets) from labeled
/// containers, each with its last log line so the picker shows what it was doing.
async fn fetch_local_gateway_agents(gw_port: u16) -> Vec<nemesis8::registry::AgentRecord> {
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(300))
        .build()
    else {
        return Vec::new();
    };
    let mut req = client.get(format!("http://127.0.0.1:{gw_port}/agents"));
    if let Some(tok) = gateway_token(None) {
        req = req.bearer_auth(tok);
    }
    let Ok(resp) = req.send().await else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    resp.json::<Vec<nemesis8::registry::AgentRecord>>()
        .await
        .unwrap_or_default()
}

fn resolve_running_agent_session_id(
    gw_agents: &[nemesis8::registry::AgentRecord],
    container_name: &str,
    labeled_session_id: Option<&str>,
    provider: &str,
    workspace: Option<&str>,
    sessions: &[session::SessionInfo],
) -> Option<String> {
    let gw_sid = gw_agents
        .iter()
        .find(|a| {
            a.local_id == container_name
                || a.container_name.as_deref() == Some(container_name)
        })
        .and_then(|a| a.session_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if gw_sid.is_some() {
        return gw_sid;
    }
    if let Some(sid) = labeled_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(sid.to_string());
    }
    workspace.and_then(|ws| {
        sessions
            .iter()
            .filter(|s| {
                s.provider.as_deref() == Some(provider)
                    && s.workspace.as_deref() == Some(ws)
            })
            .max_by(|a, b| a.modified.cmp(&b.modified))
            .map(|s| s.id.clone())
    })
}

async fn gather_running_agents(
    docker: &DockerOps,
    sessions: &[session::SessionInfo],
) -> Vec<nemesis8::picker::RunningAgent> {
    let image = docker.image_name().to_string();
    let containers = docker.list_containers(&image).await.unwrap_or_default();
    let gw_agents = if containers.is_empty() {
        Vec::new()
    } else {
        fetch_local_gateway_agents(docker.gateway_port()).await
    };
    let mut out = Vec::with_capacity(containers.len());
    for c in &containers {
        let name = c
            .names
            .as_ref()
            .and_then(|n| n.first())
            .map(|n| n.trim_start_matches('/').to_string())
            .unwrap_or_else(|| "?".to_string());
        let provider = c
            .labels
            .as_ref()
            .and_then(|l| l.get("nemesis8.provider"))
            .cloned()
            .unwrap_or_else(|| "?".to_string());
        let uptime = c.status.clone().unwrap_or_default();
        let last_log = match c.id.as_deref() {
            Some(id) => docker.last_log_line(id).await,
            None => String::new(),
        };
        // Workspace: prefer the label stamped at launch — it's the SAME native
        // host path the Sessions tab records, by construction. Fall back to
        // inferring from the mounts for containers started by older binaries.
        let labeled_workspace = c
            .labels
            .as_ref()
            .and_then(|l| l.get(nemesis8::docker::LABEL_WORKSPACE))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        // Fallback: the host source of the container's PROJECT bind mount,
        // which is nested at `/workspace/<dirname>`. The bare `/workspace` is the
        // per-session scratch ROOT (host `…/workspaces/<agent-name>`); matching it
        // surfaced the agent's *named* workspace and — because the mounts array
        // order isn't stable — made the column flip between the named root and the
        // real project every refresh. Match ONLY the nested source.
        let workspace = c.mounts.as_ref().and_then(|mounts| {
            mounts
                .iter()
                .find(|m| {
                    m.destination
                        .as_deref()
                        .map(|d| d.starts_with("/workspace/"))
                        .unwrap_or(false)
                })
                .and_then(|m| m.source.clone())
                .filter(|s| !s.is_empty())
                // Translate the Docker mount source back to the native host
                // path (e.g. /c/Users/x → C:\Users\x), so it displays like the
                // Sessions tab AND matches the session workspace for correlation.
                .map(|s| nemesis8::docker::from_docker_path(&s))
        });
        let workspace = labeled_workspace.or(workspace);
        let labeled_session_id = c
            .labels
            .as_ref()
            .and_then(|l| l.get(nemesis8::docker::LABEL_SESSION_ID))
            .map(|s| s.as_str());
        // Best-effort session id: live gateway AgentRecord first, then container
        // label, then newest session in the same provider + workspace.
        let session_id = resolve_running_agent_session_id(
            &gw_agents,
            &name,
            labeled_session_id,
            &provider,
            workspace.as_deref(),
            sessions,
        );
        out.push(nemesis8::picker::RunningAgent {
            name,
            provider,
            state: nemesis8::theme::AgentUiState::from_docker_status(&uptime),
            uptime,
            last_log,
            session_id,
            workspace,
            host: None,
        });
    }
    out
}

/// Rows for the control room from a remote gateway's `GET /agents`: only live
/// agents (an exited record is a Sessions-tab matter there), `host` set, state
/// mapped from the registry's coarse states.
fn remote_running_rows(host: &str, agents: Vec<nemesis8::registry::AgentRecord>) -> Vec<nemesis8::picker::RunningAgent> {
    use nemesis8::registry::AgentState;
    use nemesis8::theme::AgentUiState;
    let now = chrono::Utc::now();
    agents
        .into_iter()
        .filter(|a| matches!(a.state, AgentState::Running | AgentState::Starting | AgentState::Idle))
        // Containers the gateway merely noticed on its Docker (a memory agent, a
        // database) are not n8 agents; the local tab does not list those either.
        // An n8 container carries a provider label even when only discovered.
        .filter(|a| a.provider.is_some() || a.local_id.starts_with("n8-"))
        .map(|a| {
            let state = match a.state {
                AgentState::Starting => AgentUiState::Starting,
                AgentState::Idle => AgentUiState::Idle,
                _ => AgentUiState::Working,
            };
            let uptime = match a.started_at {
                Some(t) => {
                    let secs = (now - t).num_seconds().max(0);
                    if secs < 60 {
                        format!("Up {secs}s")
                    } else if secs < 3600 {
                        format!("Up {} min", secs / 60)
                    } else if secs < 86_400 {
                        format!("Up {} h", secs / 3600)
                    } else {
                        format!("Up {} d", secs / 86_400)
                    }
                }
                None => "Up".to_string(),
            };
            nemesis8::picker::RunningAgent {
                name: a.local_id,
                provider: a.provider.unwrap_or_else(|| "?".to_string()),
                state,
                uptime,
                last_log: a.last_prompt.unwrap_or_default(),
                session_id: a.session_id,
                workspace: a.workspace,
                host: Some(host.to_string()),
            }
        })
        .collect()
}

/// One poll of a remote gateway for the control room.
async fn poll_remote(host: &nemesis8::controlroom::RemoteHost) -> nemesis8::controlroom::RemoteSnapshot {
    use nemesis8::controlroom::RemoteSnapshot;
    let client = nemesis8::remote::RemoteClient::new(&host.url, host.token.as_deref());
    let version = match client.version().await {
        Ok(v) => v,
        Err(e) => {
            return RemoteSnapshot {
                host: host.name.clone(),
                version: None,
                agents: Vec::new(),
                sessions: Vec::new(),
                error: Some(e.to_string()),
            };
        }
    };
    let (agents, sessions) = tokio::join!(client.list_agents(), client.sessions());
    let mut error = None;
    let agents = match agents {
        Ok(a) => remote_running_rows(&host.name, a),
        Err(e) => {
            error = Some(e.to_string());
            Vec::new()
        }
    };
    let sessions = match sessions {
        Ok(mut s) => {
            for x in s.iter_mut() {
                x.host = Some(host.name.clone());
            }
            s
        }
        Err(e) => {
            if error.is_none() {
                error = Some(e.to_string());
            }
            Vec::new()
        }
    };
    RemoteSnapshot {
        host: host.name.clone(),
        version: Some(version),
        agents,
        sessions,
        error,
    }
}

/// The configured remote gateways with their tokens resolved, ready for the
/// control room (which never touches the keychain itself).
fn remote_hosts(config: &Config) -> Vec<nemesis8::controlroom::RemoteHost> {
    config
        .remote_hosts()
        .into_iter()
        .map(|r| nemesis8::controlroom::RemoteHost {
            token: r.resolve_token(),
            url: r.base_url(),
            name: r.name,
        })
        .collect()
}

/// Attach this terminal to an agent on a remote gateway (its TTY streams here).
async fn attach_remote(host: &nemesis8::controlroom::RemoteHost, agent: &str) -> Result<()> {
    let code = nemesis8::pty_client::run(
        &host.url,
        host.token.as_deref(),
        agent,
        nemesis8::pty_client::PtyMode::Attach,
    )
    .await?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

/// Start an interactive agent on a remote gateway and attach to it: the remote
/// "new session" / "resume". `workspace` is a path on THAT machine.
async fn new_remote_interactive(
    host: &nemesis8::controlroom::RemoteHost,
    provider: Option<&str>,
    model: Option<&str>,
    danger: bool,
    workspace: Option<&str>,
    session_id: Option<&str>,
) -> Result<()> {
    let client = nemesis8::remote::RemoteClient::new(&host.url, host.token.as_deref());
    let what = match session_id {
        Some(_) => "resuming the session".to_string(),
        None => format!("new {} session", provider.unwrap_or("default-provider")),
    };
    eprintln!("[nemesis8] {what} on {} ({})…", host.name, host.url);
    let agent = client
        .spawn_interactive(provider, model, Some(danger), workspace, session_id)
        .await?;
    eprintln!("[nemesis8] agent {agent} is up on {}; attaching (Ctrl-] then q detaches, the agent keeps running)", host.name);
    attach_remote(host, &agent).await
}

/// `n8 remotes` — list / add / rm other machines' gateways in the global config.
async fn handle_remotes(action: Option<&RemotesAction>, config: &Config) -> Result<()> {
    use nemesis8::config::RemoteGateway;
    match action {
        None | Some(RemotesAction::List) => {
            let hosts = config.remote_hosts();
            if hosts.is_empty() {
                println!("No remote gateways configured.");
                println!("  add one:  n8 remotes add <name> <url>      e.g. n8 remotes add nemesis http://nemesis.local:9801");
                return Ok(());
            }
            println!("{:<12} {:<34} {:<10} {:<20} {}", "NAME", "URL", "STATUS", "TOKEN", "AGENTS");
            println!("{}", "-".repeat(96));
            for h in hosts {
                let token = h.resolve_token();
                let client = nemesis8::remote::RemoteClient::new(&h.base_url(), token.as_deref());
                let (status, agents) = match client.version().await {
                    Ok(v) => {
                        let n = client
                            .list_agents()
                            .await
                            .map(|a| {
                                a.iter()
                                    .filter(|r| matches!(r.state, nemesis8::registry::AgentState::Running | nemesis8::registry::AgentState::Starting | nemesis8::registry::AgentState::Idle))
                                    .filter(|r| r.provider.is_some() || r.local_id.starts_with("n8-"))
                                    .count()
                                    .to_string()
                            })
                            .unwrap_or_else(|e| if e.to_string().contains("Authentication") { "401 (token?)".into() } else { "?".into() });
                        (format!("up v{v}"), n)
                    }
                    Err(e) => (
                        if e.to_string().contains("Cannot reach") { "unreachable".to_string() } else { "error".to_string() },
                        "-".to_string(),
                    ),
                };
                let token_col = match (&h.token, &token) {
                    (Some(_), _) => "inline (config)".to_string(),
                    (None, Some(_)) => format!("{} (set)", h.token_env_name()),
                    (None, None) => format!("{} (NOT SET)", h.token_env_name()),
                };
                println!("{:<12} {:<34} {:<10} {:<20} {}", h.name, h.base_url(), status, token_col, agents);
            }
            println!();
            println!("The control room (bare `n8`) shows these hosts' containers and sessions, and Session ▸ New session on <name>.");
        }
        Some(RemotesAction::Add { name, url, token_env, token_stdin, no_token }) => {
            let name = name.trim();
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
                anyhow::bail!("name must be letters, digits, '-', '_' or '.' (it is shown in the control room)");
            }
            let url = url.trim().trim_end_matches('/');
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                anyhow::bail!("url must start with http:// or https:// (e.g. http://nemesis.local:9801)");
            }
            let env_name = token_env
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| RemoteGateway::default_token_env(name));
            let mut entry = RemoteGateway {
                name: name.to_string(),
                url: url.to_string(),
                token: None,
                token_env: Some(env_name.clone()),
            };
            if !no_token {
                let value = if *token_stdin {
                    let mut line = String::new();
                    io::stdin().read_line(&mut line)?;
                    line.trim().to_string()
                } else {
                    read_secret_value(&format!("Token for {name} (the gateway's NEMESIS8_AUTH_TOKEN; hidden): "))?
                };
                if value.is_empty() {
                    anyhow::bail!("empty token — pass --no-token for a gateway that runs without auth");
                }
                if nemesis8::secrets::available() {
                    nemesis8::secrets::set(&env_name, &value)?;
                    println!("Stored the token in the {} as {env_name}.", nemesis8::secrets::backend());
                } else {
                    // No OS keychain here (headless Linux): the config file is the
                    // only place left. Say so plainly.
                    entry.token = Some(value);
                    entry.token_env = None;
                    println!("No OS keychain available; the token is written inline to the global config.");
                }
            }
            Config::write_remote_home(&entry)?;
            let probe = nemesis8::remote::RemoteClient::new(url, entry.resolve_token().as_deref());
            match probe.version().await {
                Ok(v) => println!("Added {name} → {url} (gateway v{v} answered)."),
                Err(e) => println!("Added {name} → {url}. It did not answer just now: {e}"),
            }
            println!("Bare `n8` now lists {name}'s containers and sessions; Session ▸ New session on {name} starts an agent there.");
        }
        Some(RemotesAction::Rm { name }) => {
            if Config::remove_remote_home(name)? {
                println!("Removed {name} from the global config (its keychain token, if any, is kept).");
            } else {
                println!("No remote named {name}.");
            }
        }
    }
    Ok(())
}

/// Blocks on `fut`, reusing the current Tokio runtime when we're already inside
/// one (the whole CLI runs under `#[tokio::main]`), else a throwaway one. Used
/// by the sync attach paths to drive the async gateway PTY pump.
fn block_on_current<F: std::future::Future>(fut: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => tokio::task::block_in_place(|| h.block_on(fut)),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build a fallback Tokio runtime")
            .block_on(fut),
    }
}

/// True when the LOCAL gateway knows this agent and it's in an attachable state.
/// Decides whether a local attach can ride the gateway PTY pump (reliable
/// Docker-API resize + the ConPTY render fixes from #138) instead of
/// `docker attach`. Short timeout so an absent/slow gateway falls back fast; any
/// error (unreachable, 401, not-registered) means "no, use docker attach".
async fn gateway_agent_attachable(base: &str, token: Option<&str>, name: &str) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    let mut req = client.get(format!("{base}/agents/{name}"));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let Ok(resp) = req.send().await else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    let Ok(v) = resp.json::<serde_json::Value>().await else {
        return false;
    };
    let state = v
        .get("state")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(state.as_str(), "running" | "starting" | "idle")
}

/// `docker attach` onto a running container — the fallback when the gateway pump
/// isn't available. Flags match the historical inline attach; its own
/// `TermGuard` restores the console if the attach dies abnormally.
fn docker_attach(runtime: &str, name: &str) -> Result<i32> {
    let _term = nemesis8::docker::TermGuard::new();
    let status = std::process::Command::new(runtime)
        .args(["attach", "--detach-keys=ctrl-^", "--sig-proxy=false", name])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status()?;
    Ok(status.code().unwrap_or(1))
}

/// Attach THIS terminal to a running LOCAL container. Prefers the gateway PTY
/// pump — the same path remote attach uses (Docker-API resize, VT output,
/// cols-slack, clear-after-altscreen, decoupled writer; see #138) — which plain
/// `docker attach` lacks on Windows/ConPTY. Falls back to `docker attach` when
/// the local gateway or this agent isn't reachable there (e.g. a just-launched
/// container the gateway hasn't registered yet, or no gateway running).
fn attach_local(runtime: &str, name: &str) -> Result<i32> {
    let base = format!("http://localhost:{}", nemesis8::gateway::DEFAULT_PORT);
    let token = gateway_token(None);
    let pump = block_on_current(async {
        if gateway_agent_attachable(&base, token.as_deref(), name).await {
            Some(
                nemesis8::pty_client::run(
                    &base,
                    token.as_deref(),
                    name,
                    nemesis8::pty_client::PtyMode::Attach,
                )
                .await,
            )
        } else {
            None
        }
    });
    match pump {
        Some(Ok(code)) => Ok(code),
        Some(Err(e)) => {
            eprintln!("[nemesis8] gateway attach failed ({e}); falling back to docker attach");
            docker_attach(runtime, name)
        }
        None => docker_attach(runtime, name),
    }
}

/// Parse `docker inspect` output (`<labels json>\n<mounts json>`) into `(session_id, workspace)`.
fn parse_docker_inspect_session_ws(raw: &str) -> (Option<String>, Option<String>) {
    let mut lines = raw.lines();
    let labels: Option<std::collections::HashMap<String, String>> = lines
        .next()
        .and_then(|l| serde_json::from_str(l.trim()).ok());
    let sid = labels
        .as_ref()
        .and_then(|l| l.get(nemesis8::docker::LABEL_SESSION_ID))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let ws_label = labels
        .as_ref()
        .and_then(|l| l.get(nemesis8::docker::LABEL_WORKSPACE))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let ws = ws_label.or_else(|| {
        let mounts: Vec<serde_json::Value> = lines
            .next()
            .and_then(|l| serde_json::from_str(l.trim()).ok())?;
        mounts
            .iter()
            .find(|m| {
                m.get("Destination")
                    .and_then(|d| d.as_str())
                    .is_some_and(|d| d.starts_with("/workspace/"))
            })
            .and_then(|m| m.get("Source").and_then(|s| s.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(nemesis8::docker::from_docker_path)
    });
    (sid, ws)
}

async fn fetch_gateway_agent_session_ws(
    base: &str,
    token: Option<&str>,
    name: &str,
) -> (Option<String>, Option<String>) {
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(300))
        .build()
    else {
        return (None, None);
    };
    let mut req = client.get(format!("{base}/agents/{name}"));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let Ok(resp) = req.send().await else {
        return (None, None);
    };
    if !resp.status().is_success() {
        return (None, None);
    }
    let Ok(rec) = resp.json::<nemesis8::registry::AgentRecord>().await else {
        return (None, None);
    };
    let sid = rec
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let ws = rec
        .workspace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (sid, ws)
}

fn lookup_attach_session_and_workspace(
    runtime: &str,
    name: &str,
    gw_port: u16,
) -> (Option<String>, Option<String>) {
    let base = format!("http://127.0.0.1:{gw_port}");
    let token = gateway_token(None);
    let (mut sid, mut ws) = block_on_current(fetch_gateway_agent_session_ws(
        &base,
        token.as_deref(),
        name,
    ));
    if sid.is_none() || ws.is_none() {
        if let Ok(out) = std::process::Command::new(runtime)
            .args(["inspect", "-f", "{{json .Config.Labels}}\n{{json .Mounts}}", name])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                let (insp_sid, insp_ws) = parse_docker_inspect_session_ws(&text);
                if sid.is_none() {
                    sid = insp_sid;
                }
                if ws.is_none() {
                    ws = insp_ws;
                }
            }
        }
    }
    (sid, ws)
}

fn emit_attach_session_osc(session_id: &str, workspace: &str) {
    let seq = nemesis8::docker::format_session_osc(Some(session_id), workspace, "attach");
    let mut out = io::stdout().lock();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

/// Attach the terminal to a running container by name (gateway pump, else `docker attach`).
fn attach_container_by_name(runtime: &str, name: &str) -> Result<()> {
    // The attach step below owns the TTY — the gateway pump restores it via its
    // own guard, `docker attach` (the fallback) via docker::TermGuard — so there
    // is no outer TermGuard here: one wrapped around the pump would re-apply a
    // console mode after the pump already restored it.
    //
    // Ensure the container is started first (safe on an already-running one).
    let _ = std::process::Command::new(runtime)
        .args(["start", name])
        .status();

    // THIS pane is the container's display now — rebind before streaming, so
    // the agent's reply-address file names the pane it's actually visible in
    // (attach-to-running from a fresh pane is a first-class supported flow).
    nemesis8::docker::record_hyperia_host_pane(name);

    // Announce the session on this pane via OSC 777 (`event=attach`) so a host
    // terminal (Hyperia) binds pane -> session on re-attach too.
    let (attach_sid, attach_ws) =
        lookup_attach_session_and_workspace(runtime, name, nemesis8::gateway::DEFAULT_PORT);
    if let Some(sid) = attach_sid {
        emit_attach_session_osc(&sid, attach_ws.as_deref().unwrap_or(""));
    }

    // Prefer the gateway PTY pump (fixes the inline-renderer blank-on-re-attach
    // and ConPTY resize that `docker attach` leaves broken on Windows); fall
    // back to `docker attach`. --sig-proxy=false / --detach-keys=ctrl-^ on the
    // fallback keep a closed tab a pure DETACH, not a kill.
    let code = attach_local(runtime, name)?;

    // If the agent exited during this attach, the entry asked "(R)emove,
    // (S)top, or (D)etach?" and recorded the answer; act on it like a fresh
    // launch would (docker::spawn_detached_and_attach). A plain detach leaves
    // no file, and the container keeps running.
    {
        use nemesis8::exit_choice::{resume_hint, take_choice, ExitChoice};
        std::thread::sleep(std::time::Duration::from_millis(300));
        match take_choice(&nemesis8::paths::data_home(), name) {
            Some((ExitChoice::Stop, sid)) => eprintln!(
                "[nemesis8] Container '{name}' stopped and kept in Docker.\n\
                 [nemesis8]   start it again:      n8 attach {name}\n\
                 [nemesis8]   resume the session:  {}",
                resume_hint(sid.as_deref())
            ),
            Some((ExitChoice::Remove, sid)) | Some((ExitChoice::Detach, sid)) => {
                let _ = std::process::Command::new(runtime).args(["rm", "-f", name]).output();
                eprintln!(
                    "[nemesis8] Container removed from Docker. To resume this session: {}",
                    resume_hint(sid.as_deref())
                );
            }
            None => {}
        }
    }
    if code != 0 {
        anyhow::bail!("attach exited with code {code}");
    }
    Ok(())
}

/// Execute a unified-picker result: attach to the chosen container, resume the
/// chosen session, or do nothing on cancel. Consumes `docker`/`config` since
/// both downstream paths take ownership.
async fn dispatch_pick(
    action: Option<nemesis8::picker::PickAction>,
    docker: DockerOps,
    config: Config,
    danger: bool,
    privileged: bool,
    model: Option<&str>,
    workspace: &std::path::Path,
) -> Result<()> {
    use nemesis8::picker::PickAction;
    match action {
        None => {
            println!("Cancelled.");
            Ok(())
        }
        Some(PickAction::Attach(name)) => {
            let runtime = docker.runtime_binary.clone();
            drop(docker);
            attach_container_by_name(&runtime, &name)
        }
        Some(PickAction::Resume { session, current_dir }) => {
            run_resume(
                docker, config, danger, privileged, model, workspace, &session.id, current_dir,
            )
            .await
        }
        // "+ New session" only originates from the home screen, which handles
        // it before delegating here (resume/attach pickers pass show_new=false).
        Some(PickAction::New) => unreachable!("PickAction::New is handled by run_home"),
    }
}

/// Resolve the effective GPU passthrough decision. When --gpu is requested but
/// the image wasn't built with GPU support, print a clear warning + how to fix it
/// and fall back to CPU (so the session still runs) rather than failing the run.
async fn resolve_gpu(docker: &DockerOps, requested: bool) -> bool {
    if !requested {
        return false;
    }
    if docker.image_has_gpu().await {
        return true;
    }
    eprintln!();
    eprintln!(
        "⚠  --gpu requested, but image '{}' was built without GPU support.",
        docker.image_name()
    );
    eprintln!("   Running CPU-only. To enable NVIDIA GPUs, rebuild the image with:");
    eprintln!();
    eprintln!("       n8 build --gpu      # bakes in the CUDA runtime (~1.2 GB)");
    eprintln!();
    eprintln!("   The host also needs the NVIDIA driver + nvidia-container-toolkit");
    eprintln!("   (https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/).");
    eprintln!();
    false
}

/// Enumerate MCP tools available to enable, for the control-room tools picker.
/// Authoritative source is the image's `/opt/mcp-source` (exactly what a session
/// loads); falls back to the host tools dir when the image isn't built yet or
/// the runtime is unreachable. Returns sorted, de-duplicated `*.py` filenames.
///
/// CACHED per image ID: probing the image needs a momentary `docker run --rm`
/// (the flicker container visible at every launch). The image digest comes
/// from `image inspect` — no container — so the probe runs ONCE per built
/// image and every later launch reads the cache.
fn gather_available_tools(runtime: &str, image: &str, fallback_dir: &std::path::Path) -> Vec<String> {
    let cache_path = nemesis8::paths::nemesis_root().join("tools-cache.json");
    let image_id = std::process::Command::new(runtime)
        .args(["image", "inspect", "-f", "{{.Id}}", image])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if !image_id.is_empty() {
        if let Ok(raw) = std::fs::read_to_string(&cache_path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                if v.get("image_id").and_then(|i| i.as_str()) == Some(image_id.as_str()) {
                    if let Some(tools) = v.get("tools").and_then(|t| t.as_array()) {
                        return tools
                            .iter()
                            .filter_map(|t| t.as_str().map(String::from))
                            .collect();
                    }
                }
            }
        }
    }
    let tools = gather_available_tools_probe(runtime, image, fallback_dir);
    if !image_id.is_empty() && !tools.is_empty() {
        let _ = std::fs::write(
            &cache_path,
            serde_json::json!({ "image_id": image_id, "tools": tools }).to_string(),
        );
    }
    tools
}

fn gather_available_tools_probe(
    runtime: &str,
    image: &str,
    fallback_dir: &std::path::Path,
) -> Vec<String> {
    let out = std::process::Command::new(runtime)
        .args([
            "run",
            "--rm",
            "--entrypoint",
            "sh",
            image,
            "-c",
            "ls /opt/mcp-source/*.py 2>/dev/null",
        ])
        .output();
    if let Ok(o) = out {
        if o.status.success() {
            let mut tools: Vec<String> = String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| {
                    std::path::Path::new(l.trim())
                        .file_name()
                        .map(|f| f.to_string_lossy().into_owned())
                })
                .filter(|f| f.ends_with(".py"))
                .collect();
            if !tools.is_empty() {
                tools.sort();
                tools.dedup();
                return tools;
            }
        }
    }
    // Fallback: host-installed tools dir (no docker / image not built yet).
    let mut tools: Vec<String> = std::fs::read_dir(fallback_dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|f| f.ends_with(".py"))
                .collect()
        })
        .unwrap_or_default();
    tools.sort();
    tools.dedup();
    tools
}

/// Which registered providers are actually installed in the image (their CLI
/// binary is on PATH). Mirrors gather_available_tools: queries the image once
/// via a throwaway container; on any failure (no docker / image not built /
/// nothing found) falls back to the full registry list so the modal still works.
/// Lets `n8 build`'s agent-CLI checkboxes actually hide unchecked providers.
fn gather_installed_providers(runtime: &str, image: &str, all: &[String]) -> Vec<String> {
    let registry = nemesis8::provider_registry::ProviderRegistry::load();
    // Preferred source: the build-time manifest the installer wrote
    // (/opt/defaults/providers.selected) — the EXACT set the user checked in
    // `n8 build`. This is the only way to honor host-kind providers that reuse
    // another CLI's binary (sakana -> codex): a `command -v` probe can't tell an
    // unchecked sakana from an installed codex, so it always leaked sakana back
    // into the modal. Missing manifest (older image) → fall through to the probe.
    if let Ok(o) = std::process::Command::new(runtime)
        .args(["run", "--rm", "--entrypoint", "sh", image, "-c",
               "cat /opt/defaults/providers.selected 2>/dev/null"])
        .output()
    {
        let selected: std::collections::HashSet<String> = String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        // Keep registry order, drop names the registry no longer knows (a TOML
        // removed since the image was built).
        let manifested: Vec<String> =
            all.iter().filter(|n| selected.contains(*n)).cloned().collect();
        if !manifested.is_empty() {
            return manifested;
        }
    }
    // (provider name, CLI binary) for each registered provider.
    let pairs: Vec<(String, String)> = all
        .iter()
        .filter_map(|name| registry.get(name).map(|d| (name.clone(), d.provider.binary.clone())))
        .collect();
    if pairs.is_empty() {
        return all.to_vec();
    }
    let bins: Vec<String> = pairs.iter().map(|(_, b)| b.clone()).collect();
    // No double-quotes in this script: on Windows, std::process::Command mangles
    // embedded `"` when handing the arg to docker.exe, which would break the
    // probe (→ empty output → fallback to all). Binary names have no spaces, so
    // bare $b is safe. (The tools probe works precisely because it has no quotes.)
    let script = format!(
        "export PATH=/usr/local/share/npm-global/bin:/usr/local/bin:$HOME/.local/bin:$PATH; \
         for b in {}; do command -v $b >/dev/null 2>&1 && echo $b; done",
        bins.join(" ")
    );
    let out = std::process::Command::new(runtime)
        .args(["run", "--rm", "--entrypoint", "sh", image, "-c", &script])
        .output();
    // Parse stdout REGARDLESS of exit code: the loop exits non-zero (127) when the
    // last `command -v` is for an uninstalled provider, but the lines it already
    // printed are the real installed set. Empty stdout (docker failed / image not
    // built) → fall back to the full registry list.
    if let Ok(o) = out {
        let found: std::collections::HashSet<String> = String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !found.is_empty() {
            let installed: Vec<String> = pairs
                .iter()
                .filter(|(_, b)| found.contains(b))
                .map(|(n, _)| n.clone())
                .collect();
            if !installed.is_empty() {
                return installed;
            }
        }
    }
    all.to_vec()
}

/// Home screen (bare `n8`): the unified picker with a "+ New session" entry on
/// top of the resume/attach control room. New → launcher → fresh interactive
/// session; everything else routes through dispatch_pick.
/// Build the nemesis8 image in-process. Shared by the `n8 build` CLI path and
/// the Control Room's [ Start build ] detour so the two can't drift: one place
/// for the Hyperia CLI copy-in, the build-args assembly (layers from
/// [`nemesis8::config::BuildPrefs`], INSTALL_PROVIDERS, provider-cache busting,
/// and the pull/no-cache markers passed separately from the build args) and the
/// docker invocation. `pull`/`from_source`/`json_progress` are CLI-only
/// concerns; the TUI's `Outcome::Build` passes (false, false, false).
async fn execute_image_build(
    docker: &DockerOps,
    config: &Config,
    req: &nemesis8::config::BuildRunRequest,
    pull: bool,
    from_source: bool,
    json_progress: bool,
) -> Result<()> {
    let context_dir = ensure_dockerfile().await?;

    let hyperia_src = context_dir.parent().map(|p| p.join("hyperia").join("bin").join("cli.js"));
    let mcp_bins_dir = context_dir.join("mcp-bins");
    let target_dest = mcp_bins_dir.join("hyperia-cli.js");

    // Ensure destination folder exists
    std::fs::create_dir_all(&mcp_bins_dir).ok();

    let mut copied = false;
    if let Some(src) = hyperia_src {
        if src.is_file() {
            println!("Copying Hyperia CLI from: {}", src.display());
            if std::fs::copy(&src, &target_dest).is_ok() {
                copied = true;
            }
        }
    }
    if !copied && !target_dest.is_file() {
        std::fs::write(&target_dest, b"").ok();
    }

    let prefs = &req.prefs;
    let mut build_args =
        config.docker_build_args_with_flags(prefs.ffmpeg, prefs.gpu, prefs.native, prefs.rust, prefs.glint, prefs.lume);
    if !prefs.providers.is_empty() {
        build_args.insert("INSTALL_PROVIDERS".to_string(), prefs.providers.join(","));
    }
    // Cache-refresh controls. Docker freezes the provider-install layer, so
    // "latest" CLIs (omp/agy/hax) only ever resolve once — a plain rebuild
    // never updates them, and a base fix (requirements.txt) won't reach a
    // locally-present nemesis8-base tag. PROVIDERS_REV busts just the provider
    // layer; __PULL__/__NO_CACHE__ are stripped by the build runner (not passed
    // as build-args) into --pull / --no-cache.
    if req.update_providers || req.no_cache {
        build_args.insert(
            "PROVIDERS_REV".to_string(),
            chrono::Utc::now().timestamp().to_string(),
        );
    }
    if req.no_cache {
        build_args.insert("__NO_CACHE__".to_string(), "1".to_string());
    }
    if pull || req.update_providers || req.no_cache {
        build_args.insert("__PULL__".to_string(), "1".to_string());
    }
    // In-container binaries (nemesis8-entry, -monitor, mcp-bins): download
    // this release's prebuilt bundle when one exists (skips a multi-minute
    // cargo compile), else build from source. --from-source / --glint force a
    // source build. See docs/RELEASING.md (Channel A / C).
    apply_bins_mode(&mut build_args, from_source || prefs.glint).await;
    if json_progress {
        docker.build_json_progress(&context_dir, build_args).await?;
    } else {
        docker.build(&context_dir, build_args).await?;
        println!("Image built successfully.");
    }
    Ok(())
}

/// Overlay explicitly-passed `n8 build` CLI flags onto remembered
/// [`nemesis8::config::BuildPrefs`]. Flags are EPHEMERAL — callers must NOT save
/// the result back. Clap defaults make an explicit `--lume` undetectable, so
/// only `--no-lume` overrides lume; the five false-default layer flags flip
/// their pref ON when passed; `--providers` replaces the list. Returns the
/// sanitize result (true = an opencode/opencode2 conflict was resolved).
fn merge_build_flags(
    prefs: &mut nemesis8::config::BuildPrefs,
    gpu: bool,
    ffmpeg: bool,
    native: bool,
    rust: bool,
    glint: bool,
    no_lume: bool,
    providers_flag: Option<&str>,
) -> bool {
    if gpu {
        prefs.gpu = true;
    }
    if ffmpeg {
        prefs.ffmpeg = true;
    }
    if native {
        prefs.native = true;
    }
    if rust {
        prefs.rust = true;
    }
    if glint {
        prefs.glint = true;
    }
    if no_lume {
        prefs.lume = false;
    }
    if let Some(list) = providers_flag {
        prefs.providers = list
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
    }
    prefs.sanitize()
}

async fn run_home(
    docker: DockerOps,
    config: Config,
    danger: bool,
    privileged: bool,
    model: Option<&str>,
    workspace: &std::path::Path,
    gateway_port: u16,
) -> Result<()> {
    use nemesis8::controlroom::Outcome;
    let sessions = list_sessions_annotated(&config)?;
    let running = gather_running_agents(&docker, &sessions).await;
    let all_providers: Vec<String> = nemesis8::provider_registry::ProviderRegistry::load()
        .names()
        .iter()
        .map(|s| s.to_string())
        .collect();
    // Show only providers actually installed in the image (honors the n8 build
    // agent-CLI checkboxes). Probed off-thread so the home screen doesn't block.
    let providers = {
        let runtime = docker.runtime_binary.clone();
        let image = docker.image_name().to_string();
        let all = all_providers.clone();
        tokio::task::spawn_blocking(move || gather_installed_providers(&runtime, &image, &all))
            .await
            .unwrap_or(all_providers)
    };

    // Background refresher: re-gathers the running list every ~2s (or on
    // demand via the request channel) so the control room stays live without
    // blocking its draw loop (v3 design §4.5, stale-while-revalidate).
    let (req_tx, mut req_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (upd_tx, upd_rx) = std::sync::mpsc::channel();
    {
        let docker_bg = docker.clone();
        let sessions_bg = sessions.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    r = req_rx.recv() => { if r.is_none() { break; } }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                }
                let fresh = gather_running_agents(&docker_bg, &sessions_bg).await;
                if upd_tx.send(fresh).is_err() {
                    break; // control room exited
                }
            }
        });
    }
    // Model catalog for the new-session pulldown: background fetch with a
    // disk cache (~/.nemesis8/models-cache.json) honoring the endpoint's TTL,
    // so opening the modal never blocks and repeat opens don't re-hit the
    // endpoint. Degrades silently — no catalog → model field stays free-text.
    let (models_tx, models_rx) = std::sync::mpsc::channel();
    let ws_env = config.env.vars.clone();
    tokio::spawn(async move {
        if let Some(cat) = fetch_model_catalog(&ws_env).await {
            let _ = models_tx.send(cat);
        }
    });
    // Available-tools list for the tools picker: the image's /opt/mcp-source is
    // authoritative (what a session will actually load). Gathered in the
    // background so the home screen never blocks; falls back to the host tools
    // dir when the image isn't built or docker isn't reachable.
    let (avail_tx, avail_rx) = std::sync::mpsc::channel();
    {
        let runtime = docker.runtime_binary.clone();
        let image = docker.image_name().to_string();
        let fallback = nemesis8::paths::data_home().join("mcp");
        tokio::spawn(async move {
            let list = tokio::task::spawn_blocking(move || {
                gather_available_tools(&runtime, &image, &fallback)
            })
            .await
            .unwrap_or_default();
            let _ = avail_tx.send(list);
        });
    }
    // WRITE target for tool edits / init / archive-reset: the cwd's own
    // .nemesis8.toml, ALWAYS — never walk up to a parent or the home stray.
    // Other machines' gateways (`[[remotes]]`): one poller each, ~4 s, feeding
    // the control room's HOST column and top-bar badges. Tokens are resolved
    // here (keychain / env) so the TUI itself never touches secrets.
    let remotes = remote_hosts(&config);
    let (remote_tx, remote_rx) = std::sync::mpsc::channel::<nemesis8::controlroom::RemoteSnapshot>();
    for host in remotes.clone() {
        let tx = remote_tx.clone();
        tokio::spawn(async move {
            loop {
                let snap = poll_remote(&host).await;
                if tx.send(snap).is_err() {
                    break; // control room exited
                }
                tokio::time::sleep(std::time::Duration::from_secs(4)).await;
            }
        });
    }
    // Live container-runtime disk telemetry (Docker WSL2 / Podman / native Linux
    // Docker + ~/.nemesis8 + runtime `df` reclaimable space): probed off-thread
    // immediately and refreshed every 15s so the TUI stays non-blocking.
    let (disk_tx, disk_rx) = std::sync::mpsc::channel::<nemesis8::cleanup::DiskTelemetry>();
    {
        let docker_bg = docker.clone();
        tokio::spawn(async move {
            loop {
                let snap = nemesis8::cleanup::probe_disk_telemetry(&docker_bg).await;
                if disk_tx.send(snap).is_err() {
                    break; // control room exited
                }
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            }
        });
    }
    // Writes stay in the directory you're in (plan §2).
    let config_path = workspace.join(".nemesis8.toml");
    let cleanup_config = nemesis8::config::Config::load_cleanup_config(Some(workspace));
    let ctx = nemesis8::controlroom::Ctx {
        runtime: docker.runtime_binary.clone(),
        tools: config.mcp_tools.clone(),
        refresh_request: Some(req_tx),
        updates: Some(upd_rx),
        models: Some(models_rx),
        config_path,
        avail_tools: Some(avail_rx),
        gateway_port,
        remotes,
        remote_updates: Some(remote_rx),
        disk_updates: Some(disk_rx),
        cleanup_config,
    };
    match nemesis8::controlroom::run(running, sessions, providers, &config.provider.0, model, danger, ctx)? {
        None => {
            println!("Cancelled.");
            Ok(())
        }
        Some(Outcome::Attach(name)) => {
            let runtime = docker.runtime_binary.clone();
            drop(docker);
            attach_container_by_name(&runtime, &name)
        }
        Some(Outcome::Resume { session, current_dir }) => {
            run_resume(docker, config, danger, privileged, model, workspace, &session.id, current_dir)
                .await
        }
        Some(Outcome::NewSession { provider, model: sel_model, danger: sel_danger }) => {
            let mut cfg = config;
            // The Tools picker may have just written a new selection to the cwd
            // .nemesis8.toml; `config` was loaded at n8 startup and is stale, so a
            // first-time save wouldn't take effect until you exit and re-enter.
            // Refresh the picker-owned fields from disk (CLI overrides in cfg —
            // ports etc. — stay intact).
            refresh_tool_selection(&mut cfg, &workspace);
            cfg.provider = nemesis8::config::Provider(provider);
            run_new_interactive(docker, cfg, sel_danger, privileged, sel_model.as_deref(), workspace)
                .await
        }
        Some(Outcome::NewApp { app }) => {
            let mut cfg = config;
            refresh_tool_selection(&mut cfg, &workspace);
            run_new_app(docker, cfg, privileged, workspace, &app).await
        }
        Some(Outcome::AttachRemote { host, agent }) => {
            drop(docker);
            attach_remote(&host, &agent).await
        }
        Some(Outcome::NewRemote { host, provider, model: sel_model, danger: sel_danger }) => {
            drop(docker);
            // No workspace is sent: the remote gateway's own default applies
            // (the directory `n8 serve` runs in there). Paths here mean
            // nothing on that machine.
            new_remote_interactive(&host, Some(&provider), sel_model.as_deref(), sel_danger, None, None).await
        }
        Some(Outcome::ResumeRemote { host, session }) => {
            drop(docker);
            new_remote_interactive(
                &host,
                session.provider.as_deref(),
                model,
                danger,
                session.workspace.as_deref(),
                Some(&session.id),
            )
            .await
        }
        Some(Outcome::LogPane) => {
            // Detour like Build: the TUI has exited, so the LOGPANE panel owns
            // the terminal. Open it over the host event stream (data_home is
            // bind-mounted at /opt/nemesis8, so the monitor's
            // .monitor/events.jsonl lands here), then re-launch the home screen.
            drop(docker);
            let events = nemesis8::paths::data_home()
                .join(".monitor")
                .join("events.jsonl");
            if let Err(e) = nemesis8::logpane::run(events, 50_000) {
                eprintln!("[nemesis8] logpane error: {e}");
            }
            let exe = std::env::current_exe().context("locating n8 binary")?;
            let mut home = std::process::Command::new(&exe);
            if danger {
                home.arg("--danger");
            }
            if privileged {
                home.arg("--privileged");
            }
            home.status().context("returning to the home screen")?;
            Ok(())
        }
        Some(Outcome::Build(req)) => {
            // The TUI has exited, so the terminal is free for the build. Run it
            // IN-PROCESS from the build modal's confirmed prefs (no second
            // picker, no `n8 build` child), then re-launch home (a detour,
            // like LogPane/Troubleshoot).
            if let Err(e) = execute_image_build(&docker, &config, &req, false, false, false).await {
                eprintln!("[nemesis8] build failed: {e}; returning to home.");
            }
            drop(docker);
            let exe = std::env::current_exe().context("locating n8 binary")?;
            let mut home = std::process::Command::new(&exe);
            if danger {
                home.arg("--danger");
            }
            if privileged {
                home.arg("--privileged");
            }
            home.status().context("returning to the home screen")?;
            Ok(())
        }
        Some(Outcome::Cleanup(opts)) => {
            println!("[nemesis8] running storage cleanup (sessions in ~/.nemesis8/home are preserved)...");
            match nemesis8::cleanup::run_cleanup(&docker, &opts).await {
                Ok(report) => print_cleanup_report(&report, &opts),
                Err(e) => eprintln!("[nemesis8] cleanup failed: {e}"),
            }
            drop(docker);
            let exe = std::env::current_exe().context("locating n8 binary")?;
            let mut home = std::process::Command::new(&exe);
            if danger {
                home.arg("--danger");
            }
            if privileged {
                home.arg("--privileged");
            }
            home.status().context("returning to the home screen")?;
            Ok(())
        }
        Some(Outcome::Troubleshoot(mode)) => {
            // TUI has exited, so the terminal is free for the script's own y/N
            // confirmation (which defaults to no). Write the embedded script to
            // a temp file and run it; then return to home (a detour, like Build).
            drop(docker);
            let script_path = std::env::temp_dir().join("antigravity_wipe.sh");
            std::fs::write(&script_path, nemesis8::config::ANTIGRAVITY_WIPE_SH)
                .context("writing antigravity_wipe.sh")?;
            match std::process::Command::new("bash")
                .arg(&script_path)
                .arg(&mode)
                .status()
            {
                Ok(s) if !s.success() => eprintln!("[nemesis8] wipe exited {s}; returning to home."),
                Err(e) => eprintln!("[nemesis8] could not run wipe (need bash on PATH): {e}; returning to home."),
                _ => {}
            }
            let exe = std::env::current_exe().context("locating n8 binary")?;
            let mut home = std::process::Command::new(&exe);
            if danger {
                home.arg("--danger");
            }
            if privileged {
                home.arg("--privileged");
            }
            home.status().context("returning to the home screen")?;
            Ok(())
        }
    }
}

fn command_wants_gateway(command: &Command) -> bool {
    matches!(
        command,
        Command::Run { .. }
            | Command::Interactive
            | Command::Resume { .. }
            | Command::Home
    )
}

fn print_cleanup_report(
    report: &nemesis8::cleanup::CleanupReport,
    opts: &nemesis8::cleanup::CleanupOptions,
) {
    if !report.triggered {
        if let Some(ref d) = report.disk {
            println!(
                "Disk space OK: {} has {:.1} GB free (>= {} GB threshold). Nothing to clean.",
                d.label,
                d.free_gb(),
                report.min_free_gb
            );
        } else {
            println!("Cleanup not triggered.");
        }
        return;
    }

    if let Some(ref d) = report.disk {
        println!(
            "Monitored drive: {} — {:.1} GB free (threshold {} GB)",
            d.label,
            d.free_gb(),
            report.min_free_gb
        );
    }
    if report.containers.is_empty() {
        println!(
            "No stale nemesis8 containers matched ({} recent/active container(s) kept).",
            report.skipped_recent
        );
    } else {
        let verb = if report.dry_run { "Would remove" } else { "Removed" };
        println!("{:<28} {:<10} {:<8} {}", "CONTAINER", "STATE", "AGE", "RESULT");
        println!("{}", "-".repeat(72));
        for c in &report.containers {
            let state = if c.was_running { "idle-up" } else { "stopped" };
            let age = format!("{}h", c.age_hours);
            let result = if report.dry_run {
                "dry-run (session kept for n8 resume)".to_string()
            } else if c.removed {
                "removed (resumable via n8 resume)".to_string()
            } else {
                format!("failed: {}", c.error.as_deref().unwrap_or("unknown"))
            };
            println!("{:<28} {:<10} {:<8} {}", c.name, state, age, result);
        }
        println!(
            "\n{verb} {}/{} stale container(s); {} recent/active kept.",
            if report.dry_run {
                report.containers.len()
            } else {
                report.removed_count()
            },
            report.containers.len(),
            report.skipped_recent,
        );
    }
    if !report.dry_run && opts.prune_images {
        println!(
            "Images pruned: {} ({} reclaimed).",
            report.images_deleted,
            nemesis8::cleanup::format_bytes(report.space_reclaimed_bytes),
        );
    }
    if !report.dry_run && opts.prune_build_cache {
        println!(
            "Build cache reclaimed: {}.",
            nemesis8::cleanup::format_bytes(report.build_cache_reclaimed_bytes),
        );
    }
    if let Some(ref after) = report.disk_after {
        println!("Free space now on {}: {:.1} GB", after.label, after.free_gb());
    }
}

fn ensure_gateway_for_agent_run(config: &Config, port: u16) -> Result<()> {
    if nemesis8::daemon::is_listening(port) {
        return Ok(());
    }

    let should_start = match config.gateway_auto_start {
        Some(value) => value,
        None => prompt_and_remember_gateway_auto_start(port)?,
    };

    if !should_start {
        eprintln!(
            "[nemesis8] gateway is not running on :{port}; continuing without gateway MCP tools"
        );
        if let Some(msg) = oauth_unavailable_message(config, port) {
            eprintln!("{msg}");
        }
        return Ok(());
    }

    let pid = nemesis8::daemon::spawn_background(port)?;
    eprintln!("[nemesis8] starting gateway in background (pid {pid}, :{port})");

    for _ in 0..25 {
        if nemesis8::daemon::is_listening(port) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    anyhow::bail!(
        "gateway did not become ready on port {port}; see {}",
        nemesis8::daemon::log_path().display()
    );
}

/// When the gateway is not running and auto-start is off, tell the user that
/// browser OAuth for this provider cannot complete until `n8 serve` is up.
/// `callback_ports` never override `gateway_auto_start = false`.
fn oauth_unavailable_message(config: &Config, port: u16) -> Option<String> {
    let registry = nemesis8::provider_registry::ProviderRegistry::load();
    let name = config.provider.to_string();
    let def = registry.resolve(&name).ok()?;
    if def.provider.login.callback_ports.is_empty() {
        return None;
    }
    let ports = def
        .provider
        .login
        .callback_ports
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",");
    Some(format!(
        "[nemesis8] browser OAuth for '{name}' (localhost:{ports}) is unavailable until the gateway is running; start it with `n8 serve --port {port}`"
    ))
}

fn prompt_and_remember_gateway_auto_start(port: u16) -> Result<bool> {
    if !io::stdin().is_terminal() {
        eprintln!(
            "[nemesis8] gateway is not running on :{port}; set gateway_auto_start = true to start it automatically"
        );
        return Ok(false);
    }

    eprintln!();
    eprintln!("[nemesis8] gateway is not running on :{port}.");
    eprintln!("Start it automatically for agent runs from now on? [Y/n] ");
    eprint!("> ");
    io::stderr().flush().ok();

    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .context("reading gateway auto-start prompt")?;
    let yes = !matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "n" | "no" | "false" | "0"
    );

    Config::write_gateway_auto_start_home(yes)?;
    eprintln!(
        "[nemesis8] remembered gateway_auto_start = {yes} in ~/.nemesis8.toml"
    );
    Ok(yes)
}

/// Launch a fresh interactive session with the chosen provider/model/danger,
/// mounting the current workspace. Mirrors `Command::Interactive`.
async fn run_new_interactive(
    docker: DockerOps,
    config: Config,
    danger: bool,
    privileged: bool,
    model: Option<&str>,
    workspace: &std::path::Path,
) -> Result<()> {
    validate_host_launch_model(&config, model)?;
    ensure_image(&docker, &config).await?;
    let ws = workspace.to_string_lossy();
    let mut env = docker.build_env(&config, danger, model, None, Some(&ws));
    let session_name = nemesis8::docker::pick_agent_name(&mut env, &docker.runtime_binary);
    let host_config = docker.build_host_config(&config, privileged, Some(&ws), &session_name);
    let image = docker.image_name().to_string();
    let runtime = docker.runtime_binary.clone();
    let host_ws = ws.to_string();
    drop(docker);

    let mut cmd: Vec<&str> = vec!["nemesis8-entry", "--interactive"];
    if danger {
        cmd.push("--danger");
    }
    let args = nemesis8::docker::build_run_it_args(&image, &env, &host_config, privileged, &cmd, &session_name, true);
    // Live workspace recording (survives a pane-kill / sleep-stop before exit).
    let (status, new_ids) = run_interactive_recording(&config, &host_ws, &args, &runtime, &session_name)?;
    // Print the resume command LAST (before any error bail) so it's always the
    // final line, even when the session exited nonzero — you still want back in.
    print_resume_hint(None, &new_ids, danger);
    if status != 0 {
        anyhow::bail!("session exited with code {status}");
    }
    Ok(())
}

/// Container HOME for apps (the persistent data-home volume mount point).
const APP_CONTAINER_HOME: &str = "/opt/nemesis8";

/// Launch an **app** (a foreground non-AI tool like glint) in a container TTY.
/// No model/danger/session-recording — just mount the app's config dir(s) and
/// exec its binary. Mirrors `run_new_interactive`'s container setup but with a
/// minimal, predictable env and the app's own command.
async fn run_new_app(
    docker: DockerOps,
    config: Config,
    privileged: bool,
    workspace: &std::path::Path,
    app: &str,
) -> Result<()> {
    let reg = nemesis8::app_registry::AppRegistry::load();
    let def = reg
        .resolve(app)
        .map_err(|e| anyhow::anyhow!(e))?
        .clone();
    let spec = &def.app;

    ensure_image(&docker, &config).await?;
    // Refuse early with a clear hint if the app binary isn't in the image.
    if !cli_present_in_image(&docker, &spec.binary) {
        anyhow::bail!(
            "app '{}' needs `{}` in the image — rebuild with `n8 build --{}`",
            spec.name,
            spec.binary,
            spec.name
        );
    }

    let ws = workspace.to_string_lossy();
    let name_suffix = nemesis8::names::fun_name();
    let animal = name_suffix.split('-').last().unwrap_or("app");
    let session_name = format!("n8-{}-{}", spec.name, animal);
    let mut host_config =
        docker.build_host_config(&config, privileged, Some(&ws), &session_name);

    // Mount each config dir (host → container), creating the host side if absent
    // so the app's config/credentials persist on the host.
    if let Some(binds) = host_config.binds.as_mut() {
        for m in &spec.config_mounts {
            let host = expand_host_tilde(&m.host);
            std::fs::create_dir_all(&host).ok();
            let host_docker = nemesis8::docker::to_docker_path(&host.display().to_string());
            // Relative container paths resolve under the container HOME.
            let cont = if m.container.starts_with('/') {
                m.container.clone()
            } else {
                format!("{APP_CONTAINER_HOME}/{}", m.container)
            };
            let mode = m.mode.as_deref().unwrap_or("rw");
            binds.push(format!("{host_docker}:{cont}:{mode}"));
        }
    }

    // Minimal, predictable env: HOME + XDG so the app resolves its config dir to
    // the mounted location, plus any declared host env imports (API keys, etc.).
    let mut env = vec![
        format!("HOME={APP_CONTAINER_HOME}"),
        format!("XDG_CONFIG_HOME={APP_CONTAINER_HOME}/.config"),
        "TERM=xterm-256color".to_string(),
        format!("NEMESIS8_PROVIDER=app:{}", spec.name),
    ];
    for var in &spec.env_imports {
        if let Ok(val) = std::env::var(var) {
            env.push(format!("{var}={val}"));
        }
    }

    let image = docker.image_name().to_string();
    let runtime = docker.runtime_binary.clone();
    drop(docker);

    let mut cmd: Vec<&str> = vec![spec.binary.as_str()];
    for a in &spec.args {
        cmd.push(a.as_str());
    }
    // Apps run FOREGROUND (detached:false → `-it --rm`), attached to the
    // terminal — they're not resumable agent sessions. Passing `true` here would
    // emit `-d` (detached): docker prints the container id and returns, leaving
    // the app's TUI running headless (e.g. glint stuck in its setup wizard).
    let args = nemesis8::docker::build_run_it_args(
        &image, &env, &host_config, privileged, &cmd, &session_name, false,
    );
    let status = nemesis8::docker::run_it(&args, &runtime)?;
    if status != 0 {
        anyhow::bail!("app '{}' exited with code {status}", spec.name);
    }
    Ok(())
}

/// Expand a leading `~` in a host path to the host home directory.
fn expand_host_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(p)
}

/// Best-effort check that a binary exists in the image (responds to running it
/// with `command -v`). Used to give a clear rebuild hint before launching an app.
fn cli_present_in_image(docker: &DockerOps, binary: &str) -> bool {
    std::process::Command::new(&docker.runtime_binary)
        .args([
            "run",
            "--rm",
            "--entrypoint",
            "sh",
            docker.image_name(),
            "-c",
            &format!("command -v {binary}"),
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(true) // on probe failure, don't block the launch
}

/// Resume a session interactively: ensure the image exists, auto-detect the
/// session's provider (so resuming a gemini/antigravity session doesn't launch
/// Single-key `[Y/n]` confirm (default = yes). Returns true for y/Y/Enter,
/// false for n/N/Esc. Reads ONE keypress in crossterm raw mode instead of
/// `stdin().read_line()`, because this is called right after the resume TUI
/// exits: on a PTY (Hyperia / Windows ConPTY) the shell may not be back in
/// canonical line mode, so Enter is `\r` (not `\n`) and read_line would hang.
/// Falls back to the default (yes) if raw mode can't be entered or stdin isn't
/// a TTY, and exits on Ctrl+C. Raw mode doesn't echo, so we print the choice.
fn read_yes_no_default_yes() -> bool {
    use crossterm::event::{read, Event, KeyCode, KeyEventKind, KeyModifiers};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
    if enable_raw_mode().is_err() {
        println!();
        return true;
    }
    let answer = loop {
        match read() {
            Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => {
                if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
                    let _ = disable_raw_mode();
                    println!("^C");
                    std::process::exit(130);
                }
                match k.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => break true,
                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => break false,
                    _ => continue,
                }
            }
            Ok(_) => continue,
            Err(_) => break true,
        }
    };
    let _ = disable_raw_mode();
    println!("{}", if answer { "y" } else { "n" });
    answer
}

#[derive(Debug, PartialEq, Eq)]
enum GitignoreConsentKey {
    Accept,
    Decline,
    Interrupt,
    Ignore,
}

fn classify_gitignore_consent_key(
    code: crossterm::event::KeyCode,
    modifiers: crossterm::event::KeyModifiers,
) -> GitignoreConsentKey {
    use crossterm::event::{KeyCode, KeyModifiers};
    if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
        return GitignoreConsentKey::Interrupt;
    }
    match code {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => GitignoreConsentKey::Accept,
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => GitignoreConsentKey::Decline,
        _ => GitignoreConsentKey::Ignore,
    }
}

/// Interactive single-key `[Y/n]` prompt asking before editing `<workspace>/.gitignore`.
/// Returns `None` when stdin is not a terminal or raw mode cannot be enabled, so
/// non-interactive launches never alter `.gitignore`.
fn prompt_gitignore_consent(workspace: &Path) -> Option<bool> {
    use crossterm::event::{read, Event, KeyEventKind};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

    if !std::io::stdin().is_terminal() {
        return None;
    }
    if enable_raw_mode().is_err() {
        return None;
    }

    print!(
        "[nemesis8] Add .nemesis8/ (local Lume index & session logs) to {}/.gitignore? [Y/n] ",
        workspace.display()
    );
    let _ = std::io::stdout().flush();

    let answer = loop {
        match read() {
            Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => {
                match classify_gitignore_consent_key(k.code, k.modifiers) {
                    GitignoreConsentKey::Accept => break Some(true),
                    GitignoreConsentKey::Decline => break Some(false),
                    GitignoreConsentKey::Interrupt => {
                        let _ = disable_raw_mode();
                        println!("^C");
                        std::process::exit(130);
                    }
                    GitignoreConsentKey::Ignore => continue,
                }
            }
            Ok(_) => continue,
            Err(_) => break None,
        }
    };
    let _ = disable_raw_mode();
    match answer {
        Some(true) => println!("y"),
        Some(false) => println!("n"),
        None => println!(),
    }
    answer
}

/// codex), then launch `nemesis8-entry --interactive` with the session id.
/// Consumes `docker` (dropped before the blocking run) and `config`.
async fn run_resume(
    docker: DockerOps,
    mut config: Config,
    danger: bool,
    privileged: bool,
    model: Option<&str>,
    workspace: &std::path::Path,
    session_id: &str,
    current_dir: bool,
) -> Result<()> {
    ensure_image(&docker, &config).await?;
    let dirs = resolve_session_dirs(&config);
    let dir_refs: Vec<&str> = dirs.iter().map(|s| s.as_str()).collect();

    let info = match session::find_session(session_id, &dir_refs)? {
        Some(info) => info,
        None => anyhow::bail!("No session found matching '{session_id}'"),
    };

    let mut resolved_provider = info.provider.clone();
    if resolved_provider.is_none() {
        for (dir, name) in provider_dir_map() {
            if std::path::Path::new(&info.path).starts_with(std::path::Path::new(&dir)) {
                resolved_provider = Some(name);
                break;
            }
        }
    }

    if let Some(name) = resolved_provider.clone() {
        if config.provider.0 != name {
            println!(
                "Detected session provider: {} (overriding config provider {})",
                name, config.provider.0
            );
            config.provider = nemesis8::config::Provider(name);
        }
    }

    // Resume in the session's ORIGINAL workspace by default ("cd to where it
    // was"); Ctrl+Enter / `.` (current_dir), or a missing/invalid original,
    // falls back to where n8 was launched from. SessionInfo.workspace is a host
    // path when recorded in the workspace index; guard with is_dir() so we
    // never try to mount a container-only cwd (e.g. /workspace).
    let mut ws_path: std::path::PathBuf = if current_dir {
        workspace.to_path_buf()
    } else {
        match info.workspace.as_deref() {
            Some(w) if std::path::Path::new(w).is_dir() => std::path::PathBuf::from(w),
            _ => workspace.to_path_buf(),
        }
    };
    let same_dir = |a: &std::path::Path, b: &std::path::Path| {
        if cfg!(windows) {
            a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
        } else {
            a == b
        }
    };
    // Launched from somewhere other than the session's workspace: ASK which one
    // to use instead of silently mounting both. One session = ONE workspace —
    // the old double mount left it ambiguous which dir's .nemesis8.toml applied.
    // Enter/`y` (default) = the session's own workspace; `n` = stay here.
    // (current_dir == true skips this: the user already chose the cwd.)
    if !same_dir(&ws_path, workspace) && workspace.is_dir() {
        println!("[nemesis8] Session workspace: {}", ws_path.display());
        println!("[nemesis8] You are in:        {}", workspace.display());
        print!("[nemesis8] Switch to the session's workspace? [Y/n] ");
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
        // Read a SINGLE keypress rather than a cooked-mode read_line. This
        // prompt is reached straight out of the resume TUI (picker / control
        // room); on a PTY (Hyperia / Windows ConPTY) the shell is not reliably
        // back in canonical line mode, so Enter arrives as `\r` and
        // stdin().read_line() blocks forever waiting for a `\n` — the user
        // "can't type". A raw single-key read works regardless of line mode.
        if !read_yes_no_default_yes() {
            ws_path = workspace.to_path_buf();
        }
    }
    let ws = ws_path.to_string_lossy().to_string();

    // The config in hand was loaded from the launch cwd. When resuming in a
    // DIFFERENT workspace, that workspace's layered config (its .nemesis8.toml —
    // mcp_tools, mounts, env) must drive the container, exactly as if n8 had
    // been started there. Re-apply the detected provider afterwards (the reload
    // resets it to the file's value).
    if !same_dir(&ws_path, workspace) {
        config = load_config(&ws_path);
        if let Some(name) = resolved_provider {
            config.provider = nemesis8::config::Provider(name);
        }
    }

    validate_host_launch_model(&config, model)?;

    println!("Resuming session: {} (workspace: {})", info.id, ws_path.to_string_lossy());
    let runtime = docker.runtime_binary.clone();
    if let Ok(Some(container)) = docker.find_container_by_session(&info.id).await {
        if let Some(ref names) = container.names {
            if let Some(name) = names.first() {
                let name = name.trim_start_matches('/');
                println!("Reusing existing container for session: {name}");
                drop(docker);
                return attach_container_by_name(&runtime, name);
            }
        }
    }

    let mut env = docker.build_env(&config, danger, model, Some(&info.id), Some(&ws));
    let session_name = nemesis8::docker::pick_agent_name(&mut env, &docker.runtime_binary);
    let host_config = docker.build_host_config(&config, privileged, Some(&ws), &session_name);
    let image = docker.image_name().to_string();
    let runtime = docker.runtime_binary.clone();
    drop(docker);

    let mut cmd: Vec<&str> = vec!["nemesis8-entry", "--interactive"];
    if danger {
        cmd.push("--danger");
    }
    let args = nemesis8::docker::build_run_it_args(&image, &env, &host_config, privileged, &cmd, &session_name, true);
    if ws_path.is_dir() {
        nemesis8::lume_project::ensure_project_gitignore_consent_interactive(
            &ws_path,
            prompt_gitignore_consent,
        );
    }
    // Detached + attach so a terminal/Hyperia crash leaves the resumed agent
    // running (re-attachable) instead of killing it mid-session.
    let status = nemesis8::docker::spawn_detached_and_attach(&args, &session_name, &runtime)?;
    // Same session id resumes again — print it LAST so it's the final line.
    print_resume_hint(Some(&info.id), &[], danger);
    if status != 0 {
        anyhow::bail!("resumed session exited with code {status}");
    }
    Ok(())
}

fn provider_dir_map() -> Vec<(String, String)> {
    let codex_service = nemesis8::paths::data_home();
    let registry = nemesis8::provider_registry::ProviderRegistry::load();
    let mut out = Vec::new();
    for def in registry.all() {
        let dirs = nemesis8::session::expand_session_dirs(
            &codex_service,
            &def.provider.hooks.session_dirs,
        );
        for d in dirs {
            out.push((d, def.provider.name.clone()));
        }
    }
    out
}

fn resolve_session_dirs(config: &Config) -> Vec<String> {
    let codex_service = nemesis8::paths::data_home();

    let registry = nemesis8::provider_registry::ProviderRegistry::load();
    let mut dirs: Vec<String> = registry
        .all()
        .flat_map(|def| nemesis8::session::expand_session_dirs(&codex_service, &def.provider.hooks.session_dirs))
        .collect();
    dirs.sort();
    dirs.dedup();

    if let Some(from_config) = config.env.vars.get("CODEX_GATEWAY_SESSION_DIRS") {
        for dir in from_config.split(',') {
            let dir = dir.trim();
            if !dir.is_empty() {
                dirs.push(dir.to_string());
            }
        }
    }

    dirs
}

/// Process-level Hyperia token upgrade: mint `nemesis8/<workspace-basename>`
/// for this shell while its token is still an ephemeral `hyp_pane_*` one.
/// Hyperia keeps names and, since a7ff1005, re-issues an existing identity's
/// token only to its credential holder, so this succeeds once per workspace
/// name and returns None afterwards — which is fine: the AUTHORITATIVE
/// per-agent identity is claimed at container launch in docker.rs
/// (`pick_agent_name` / `claim_hyperia_identity`, keyed by the container
/// name), so co-workspace agents never collapse onto one identity. Returns None
/// when the env token is already persistent or on any failure; never blocks
/// or breaks a launch over telemetry-grade auth.
fn mint_hyperia_container_token() -> Option<String> {
    let current = std::env::var("HYPERIA_AGENT_TOKEN").unwrap_or_default();
    if current.starts_with("hyp_agent_") {
        return None; // already persistent (user-provided or a prior upgrade)
    }
    nemesis8::hyperia::mint_agent_token(&hyperia_identity_name(), Some(current.trim())).ok()
}

/// Per-workspace Hyperia identity base (`nemesis8/<workspace-basename>`). Used
/// only for the process-level fallback token; per-agent identities append the
/// container id (nemesis8::hyperia::agent_identity_name).
fn hyperia_identity_name() -> String {
    std::env::current_dir()
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .map(|b| nemesis8::hyperia::sanitize_identity_segment(&b))
        .filter(|s| !s.is_empty())
        .map(|s| format!("nemesis8/{s}"))
        .unwrap_or_else(|| "nemesis8".to_string())
}

/// After a container exits, scan for any new sessions and record their host workspace
/// Check integrations and set env vars for auto-discovery
fn check_integrations(config: &Config) {
    let integrations = &config.integrations;

    // Hyperia: check if sidecar is running on port 9800
    if integrations.hyperia == Some(true) {
        match std::net::TcpStream::connect_timeout(
            &"127.0.0.1:9800".parse().unwrap(),
            std::time::Duration::from_millis(200),
        ) {
            Ok(_) => {
                // Probe on loopback (the sidecar runs on THIS host), but the
                // value we publish is forwarded into containers via build_env —
                // and inside a container 127.0.0.1 is the container itself, not
                // the host. So hand consumers the container-reachable address.
                unsafe { std::env::set_var("HYPERIA_URL", "http://host.docker.internal:9800"); }
                tracing::info!("integration: Hyperia connected (port 9800)");
                // Upgrade the token containers will inherit. The pane's
                // hyp_pane_* token dies on pane close AND on every sidecar
                // restart, but containers are built to OUTLIVE both (detached
                // spawn) — so forwarding the pane token silently strands every
                // container's Hyperia auth at the first restart (grok's stale
                // Bearer; the Manatee claude container). Hyperia's own
                // request_token doc: containerized agents can't self-rescue —
                // "fix the host orchestrator's config instead". This is that.
                if let Some(tok) = mint_hyperia_container_token() {
                    unsafe { std::env::set_var("HYPERIA_AGENT_TOKEN", &tok); }
                    tracing::info!("integration: Hyperia container token upgraded to persistent agent identity");
                }
            }
            Err(_) => {
                tracing::debug!("integration: Hyperia not running (port 9800)");
            }
        }
    }

    // Ferricula: set URL if configured, verify reachable
    if let Some(ref url) = integrations.ferricula {
        unsafe { std::env::set_var("FERRICULA_URL", url); }
        // Quick health check
        match std::net::TcpStream::connect_timeout(
            &url.trim_start_matches("http://")
                .trim_start_matches("https://")
                .parse()
                .unwrap_or_else(|_| "127.0.0.1:8765".parse().unwrap()),
            std::time::Duration::from_millis(500),
        ) {
            Ok(_) => {
                tracing::info!("integration: ferricula connected ({url})");
            }
            Err(_) => {
                tracing::debug!("integration: ferricula not reachable ({url})");
            }
        }
    }
}

#[derive(serde::Deserialize)]
struct LocalDaemonModel {
    name: String,
}

#[derive(serde::Deserialize)]
struct LocalDaemonTags {
    models: Vec<LocalDaemonModel>,
}

/// Query an Ollama-style local daemon's `/api/tags` for its downloaded models.
async fn fetch_local_daemon_models(base_url: &str) -> Option<Vec<String>> {
    let url = format!("{}/api/tags", base_url.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .ok()?;
    let text = client.get(&url).send().await.ok()?.text().await.ok()?;
    let res = serde_json::from_str::<LocalDaemonTags>(&text).ok()?;
    Some(res.models.into_iter().map(|m| m.name).collect())
}

/// Discover a provider's accessible Ollama cloud passthrough models
/// (authenticated `cloud_catalog_url` + `/api/experimental/model-recommendations`
/// + `/api/show`-verified bare `:cloud` aliases, or `NEMESIS8_OLLAMA_CLOUD_MODELS` override).
async fn fetch_cloud_daemon_models_for_provider(
    spec: &nemesis8::provider_def::ProviderSpec,
    daemon_base: &str,
) -> Option<Vec<String>> {
    let lm = spec.local_models.as_ref()?;
    if let Some(env_name) = lm.resolved_cloud_models_env() {
        if let Ok(raw) = std::env::var(env_name) {
            let parsed = nemesis8::provider_def::parse_cloud_models_env(&raw);
            if !parsed.is_empty() {
                return Some(parsed);
            }
        }
    }
    let models =
        nemesis8::provider_def::discover_cloud_models_async(spec, Some(daemon_base), true).await?;
    nemesis8::provider_def::cache_host_cloud_models(spec, daemon_base, &models);
    Some(models)
}

/// Merge pulled local daemon models (`(local)` first) with optional cloud
/// passthrough models (`(cloud)` second, deduplicated against pulled ids).
fn build_daemon_model_entries(
    prefix: &str,
    mut pulled: Vec<String>,
    cloud: Option<&[String]>,
) -> Vec<nemesis8::controlroom::ModelEntry> {
    use nemesis8::controlroom::ModelEntry;
    pulled.sort();
    pulled.dedup();
    let mut out: Vec<ModelEntry> = pulled
        .iter()
        .map(|n| ModelEntry {
            label: format!("{prefix}{n} (local)"),
            id: format!("{prefix}{n}"),
            local_only: false,
        })
        .collect();
    if let Some(cloud_ids) = cloud {
        let mut extra: Vec<&String> = cloud_ids.iter().filter(|id| !pulled.contains(id)).collect();
        extra.sort();
        extra.dedup();
        out.extend(extra.into_iter().map(|c| ModelEntry {
            label: format!("{prefix}{c} (cloud)"),
            id: format!("{prefix}{c}"),
            local_only: false,
        }));
    }
    out
}

/// Merge local daemon models and resolved credentialed hosted models into a
/// provider's catalog entry, preserving remote entries, deduplicating by ID,
/// and marking credentialed models `local_only` unless the remote catalog
/// already advertises the same ID. Returns true if anything was added.
fn merge_provider_model_entries<F>(
    cat: &mut nemesis8::controlroom::ModelCatalog,
    provider_name: &str,
    spec: &nemesis8::provider_def::ProviderSpec,
    daemon_entries: Vec<nemesis8::controlroom::ModelEntry>,
    lookup: F,
) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    use nemesis8::controlroom::ModelEntry;
    use std::collections::HashSet;

    let resolved_cred = nemesis8::provider_def::resolve_credentialed_models(spec, lookup);
    if daemon_entries.is_empty() && resolved_cred.picker_entries.is_empty() {
        return false;
    }

    let existing_remote = cat
        .providers
        .get(provider_name)
        .map(|p| p.models.clone())
        .unwrap_or_default();
    let remote_ids: HashSet<String> = existing_remote.iter().map(|m| m.id.clone()).collect();

    let mut merged: Vec<ModelEntry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for e in daemon_entries {
        if seen.insert(e.id.clone()) {
            merged.push(e);
        }
    }

    for cred in resolved_cred.picker_entries {
        if seen.insert(cred.id.clone()) {
            merged.push(ModelEntry {
                local_only: !remote_ids.contains(&cred.id),
                id: cred.id,
                label: cred.label,
            });
        }
    }

    for remote in existing_remote {
        if seen.insert(remote.id.clone()) {
            merged.push(remote);
        }
    }

    let entry = cat.providers.entry(provider_name.to_string()).or_default();
    entry.models = merged;
    entry.ok = true;
    true
}

fn resolve_host_launch_model(
    spec: &nemesis8::provider_def::ProviderSpec,
    cli_model: Option<&str>,
    workspace_env: &std::collections::HashMap<String, String>,
) -> Option<String> {
    let non_empty = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    if let Some(m) = cli_model.and_then(non_empty) {
        return Some(m);
    }
    if let Some(m) = std::env::var(&spec.model.env_source)
        .ok()
        .and_then(|s| non_empty(&s))
        .or_else(|| workspace_env.get(&spec.model.env_source).and_then(|s| non_empty(s)))
    {
        return Some(m);
    }
    let provider_scoped = format!(
        "{}_DEFAULT_MODEL",
        spec.name
            .to_uppercase()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "_")
    );
    if let Some(m) = std::env::var(&provider_scoped)
        .ok()
        .and_then(|s| non_empty(&s))
        .or_else(|| workspace_env.get(&provider_scoped).and_then(|s| non_empty(s)))
    {
        return Some(m);
    }
    spec.model.default.as_deref().and_then(non_empty)
}

fn validate_host_launch_model(config: &Config, cli_model: Option<&str>) -> Result<()> {
    let registry = nemesis8::provider_registry::ProviderRegistry::load();
    let Some(def) = registry.get(&config.provider.0) else {
        return Ok(());
    };
    let Some(chosen) = resolve_host_launch_model(&def.provider, cli_model, &config.env.vars) else {
        return Ok(());
    };
    nemesis8::provider_def::validate_explicit_credentialed_model_pick(
        &def.provider,
        &chosen,
        |k| nemesis8::provider_def::host_credentialed_env_lookup(&def.provider, k, &config.env.vars),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Fetch the model catalog for the new-session pulldown, then augment any
/// provider declaring `local_daemon_env` (Ollama `(local)` + `(cloud)`) and/or
/// `credentialed_models` (independent of whether Ollama or the remote catalog
/// is available). Credential-derived entries stay out of `models-cache.json`.
async fn fetch_model_catalog(
    workspace_env: &std::collections::HashMap<String, String>,
) -> Option<nemesis8::controlroom::ModelCatalog> {
    let mut cat = fetch_model_catalog_raw().await.unwrap_or_default();
    let mut has_any = !cat.providers.is_empty();
    let cloud_off = nemesis8::provider_def::ollama_cloud_disabled();
    let mut cloud_cache: std::collections::HashMap<(String, String, String, bool), Option<Vec<String>>> =
        std::collections::HashMap::new();

    let registry = nemesis8::provider_registry::ProviderRegistry::load();
    for name in registry.names() {
        let Some(def) = registry.get(name) else { continue };
        let daemon_entries = if def.provider.model.local_daemon_env.is_some() {
            let base = nemesis8::provider_def::daemon_base_url_for_spec(&def.provider, false);
            let prefix = def
                .provider
                .model
                .local_daemon_model_prefix
                .clone()
                .unwrap_or_default();

            if let Some(names) = fetch_local_daemon_models(&base).await {
                let cloud_key = (!cloud_off)
                    .then(|| {
                        def.provider.local_models.as_ref().and_then(|lm| {
                            let url = lm.resolved_cloud_catalog_url()?.to_string();
                            let cap = lm
                                .resolved_cloud_required_capability()
                                .unwrap_or("")
                                .to_string();
                            Some((url, base.clone(), cap, lm.cloud_include_base_aliases))
                        })
                    })
                    .flatten();
                let cloud_models = if let Some(key) = cloud_key {
                    if !cloud_cache.contains_key(&key) {
                        let fetched =
                            fetch_cloud_daemon_models_for_provider(&def.provider, &base).await;
                        cloud_cache.insert(key.clone(), fetched);
                    }
                    cloud_cache.get(&key).and_then(|v| v.as_deref())
                } else {
                    None
                };

                build_daemon_model_entries(&prefix, names, cloud_models)
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        if merge_provider_model_entries(&mut cat, name, &def.provider, daemon_entries, |k| {
            nemesis8::provider_def::host_credentialed_env_lookup(&def.provider, k, workspace_env)
        }) {
            has_any = true;
        }
    }

    if has_any { Some(cat) } else { None }
}
/// Fetch just the server model catalog. Resolution order:
/// fresh disk cache (within the endpoint's ttl_seconds) → network (5s
/// timeout, result written to the cache) → stale disk cache → None.
/// Endpoint override: NEMESIS8_MODELS_URL.
async fn fetch_model_catalog_raw() -> Option<nemesis8::controlroom::ModelCatalog> {
    let url = std::env::var("NEMESIS8_MODELS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_MODELS_URL.to_string());
    let cache_path = nemesis8::paths::nemesis_root().join("models-cache.json");
    fetch_model_catalog_raw_from(&url, &cache_path).await
}

async fn fetch_model_catalog_raw_from(
    url: &str,
    cache_path: &Path,
) -> Option<nemesis8::controlroom::ModelCatalog> {
    use nemesis8::controlroom::ModelCatalog;

    // Fresh cache?
    if let (Ok(meta), Ok(text)) = (
        std::fs::metadata(cache_path),
        std::fs::read_to_string(cache_path),
    ) {
        if let Ok(cat) = serde_json::from_str::<ModelCatalog>(&text) {
            let ttl = if cat.ttl_seconds == 0 { 3600 } else { cat.ttl_seconds };
            let fresh = meta
                .modified()
                .ok()
                .and_then(|t| t.elapsed().ok())
                .map(|e| e.as_secs() < ttl)
                .unwrap_or(false);
            if fresh {
                return Some(cat);
            }
        }
    }

    // Network.
    let fetched: Option<ModelCatalog> = async {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .user_agent(concat!("nemesis8/", env!("CARGO_PKG_VERSION")))
            .build()
            .ok()?;
        let resp = client.get(url).send().await.ok()?.error_for_status().ok()?;
        let text = resp.text().await.ok()?;
        let cat = serde_json::from_str::<ModelCatalog>(&text).ok()?;
        let _ = std::fs::write(cache_path, &text);
        Some(cat)
    }
    .await;
    if fetched.is_some() {
        return fetched;
    }

    // Stale cache beats nothing.
    std::fs::read_to_string(cache_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
}

/// Provider-declared host auth preflight (TOML [provider.login.preflight]):
/// if the provider's env fallback isn't set and its auth file is missing on
/// the host, bail with the provider's hint. Providers without a preflight
/// block pass through untouched.
fn run_login_preflight(config: &Config) -> Result<()> {
    let registry = nemesis8::provider_registry::ProviderRegistry::load();
    let Some(def) = registry.get(&config.provider.0) else {
        return Ok(());
    };
    let Some(pf) = &def.provider.login.preflight else {
        return Ok(());
    };
    let env_ok = pf
        .env_fallback
        .as_deref()
        .map(|k| std::env::var(k).is_ok())
        .unwrap_or(false);
    if env_ok {
        return Ok(());
    }
    if let Some(rel) = &pf.file {
        let path = dirs::home_dir().unwrap_or_default().join(rel);
        if !path.is_file() {
            let hint = pf.hint.clone().unwrap_or_default();
            eprintln!(
                "[nemesis8] {} auth missing: {} not found on the host.",
                config.provider.0,
                path.display()
            );
            if !hint.is_empty() {
                eprintln!("[nemesis8] {hint}");
            }
            anyhow::bail!("{} auth required. {}", config.provider.0, hint);
        }
    }
    Ok(())
}

/// Snapshot the session ids that exist right now — call before launching a
/// container so `record_new_sessions` can tell which sessions the run created.
fn snapshot_session_ids(config: &Config) -> std::collections::HashSet<String> {
    let dirs = resolve_session_dirs(config);
    let dir_refs: Vec<&str> = dirs.iter().map(|s| s.as_str()).collect();
    session::session_id_set(&dir_refs)
}

/// Run an interactive container while a background thread records the host
/// workspace of any session it creates **as soon as the session file appears**
/// — not only after a clean exit. A session killed/sleep-stopped before exit
/// kills the host n8 process too, so the post-run `record_new_sessions` never
/// runs; antigravity's workspace lives ONLY in the index, so without this its
/// path goes blank (the exact symptom). The poller stamps it within ~1.5s of
/// the session appearing, and the final `record_new_sessions` stays the
/// catch-all for a clean exit. Returns (exit_code, new_session_ids).
fn run_interactive_recording(
    config: &Config,
    host_ws: &str,
    args: &[String],
    runtime: &str,
    name: &str,
) -> Result<(i32, Vec<String>)> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let before = snapshot_session_ids(config);
    let dirs = resolve_session_dirs(config);

    let stop = Arc::new(AtomicBool::new(false));
    let recorder = {
        let stop = Arc::clone(&stop);
        let before = before.clone();
        let host_ws = host_ws.to_string();
        std::thread::spawn(move || {
            let dir_refs: Vec<&str> = dirs.iter().map(|s| s.as_str()).collect();
            let mut recorded: std::collections::HashSet<String> = std::collections::HashSet::new();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(1500));
                // Claim ONLY sessions with no self-recorded workspace. The
                // session dirs are SHARED: every live n8 instance's recorder
                // sees every new session from every pane, so unconditional
                // claiming meant ONE long-lived instance stamped ITS workspace
                // onto everyone's sessions across all providers (the "navy"
                // epidemic). Providers now self-record (path encoding, rollout
                // cwd, db directory, workspace_probes), so a resolvable
                // workspace needs no claim — and a claim would be a guess.
                let Ok(sessions) = session::list_sessions(&dir_refs) else { continue };
                for s in &sessions {
                    if before.contains(&s.id) {
                        continue;
                    }
                    let needs = s.workspace.as_deref().map_or(true, |w| w == "/workspace");
                    if needs && recorded.insert(s.id.clone()) {
                        session::record_session_workspace(&s.id, &host_ws);
                    }
                }
            }
        })
    };

    let launch_ws = Path::new(host_ws);
    if launch_ws.is_dir() {
        nemesis8::lume_project::ensure_project_gitignore_consent_interactive(
            launch_ws,
            prompt_gitignore_consent,
        );
    }
    // Detached spawn + attach: the agent container outlives this terminal, so a
    // Hyperia/terminal crash can't kill the session mid-flight (it's re-attachable).
    let status = nemesis8::docker::spawn_detached_and_attach(args, name, runtime);
    stop.store(true, Ordering::Relaxed);
    let _ = recorder.join();
    // Catch-all for a clean exit (and anything that appeared in the last tick).
    let new_ids = record_new_sessions(config, host_ws, &before);
    Ok((status?, new_ids))
}

/// After a container exits, record the host workspace for the session(s) this
/// run *created* (ids not present in `before`). Recording only the new ids —
/// rather than every session missing a workspace — keeps binary providers
/// (antigravity `.pb`/`.db`, whose workspace lives only in the index) from
/// getting an unrelated run's workspace stamped onto old sessions.
/// Records the host workspace for sessions created this run, and returns the
/// id(s) that are new since `before` (newest-modified first) so the caller can
/// surface an `n8 resume` hint.
fn record_new_sessions(
    config: &Config,
    host_workspace: &str,
    before: &std::collections::HashSet<String>,
) -> Vec<String> {
    let dirs = resolve_session_dirs(config);
    let dir_refs: Vec<&str> = dirs.iter().map(|s| s.as_str()).collect();
    let mut new_ids = Vec::new();
    if let Ok(sessions) = session::list_sessions(&dir_refs) {
        // list_sessions is newest-first.
        for s in &sessions {
            if before.contains(&s.id) {
                continue;
            }
            new_ids.push(s.id.clone());
            let needs_workspace =
                s.workspace.as_deref() == Some("/workspace") || s.workspace.is_none();
            if needs_workspace {
                session::record_session_workspace(&s.id, host_workspace);
            }
        }
    }
    new_ids
}

/// Print a provider-agnostic resume hint for the session a run just created.
/// `n8 resume <id>` works for every session-supporting provider (the picker
/// resolves it via each provider's resume_flag/subcommand).
/// Print a copy-paste `n8 resume` command as the final line on exit so the user
/// can jump straight back into the (state-saved) session. `resume_id` is the
/// known id when resuming an existing session; otherwise the first newly-created
/// session id is used. No-op if neither is available.
/// The bearer token for talking to a gateway that enforces auth: the explicit
/// `--token` / `NEMESIS8_TOKEN` first, else the keychain's `NEMESIS8_AUTH_TOKEN`
/// (the value the local gateway itself reads), else that name in the host env.
/// None means "send nothing" — right for an open gateway.
fn gateway_token(cli_token: Option<&str>) -> Option<String> {
    if let Some(t) = cli_token.filter(|t| !t.is_empty()) {
        return Some(t.to_string());
    }
    if let Ok(Some(t)) = nemesis8::secrets::get("NEMESIS8_AUTH_TOKEN") {
        if !t.is_empty() {
            return Some(t);
        }
    }
    std::env::var("NEMESIS8_AUTH_TOKEN").ok().filter(|t| !t.is_empty())
}

/// Load this provider's persisted client session token, or generate + persist
/// one (`~/.nemesis8/home/serve-tokens/<provider>.token`, owner-only on unix).
/// Stable across backend restarts so a desktop's saved connection keeps working;
/// delete the file to rotate it.
fn load_or_create_serve_token(provider: &str) -> anyhow::Result<(String, std::path::PathBuf)> {
    let dir = nemesis8::paths::data_home().join("serve-tokens");
    let path = dir.join(format!("{provider}.token"));
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let t = existing.trim().to_string();
        if !t.is_empty() {
            return Ok((t, path));
        }
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| anyhow::anyhow!("creating {}: {e}", dir.display()))?;
    // Two v4 UUIDs = 256 random bits as hex; no extra crate needed.
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    std::fs::write(&path, format!("{token}\n"))
        .map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok((token, path))
}

/// Report which of a provider's LLM keys will be inside the container — n8
/// forwards the provider's `[provider.api_keys]` chain from `n8 secrets` / the
/// host env at launch — which it could have, and one concrete way to add one.
/// Names only, never values. Silent for providers that declare no keys.
/// Used by `serve-backend`; the interactive launch could call it too.
fn print_llm_key_summary(provider: &str, key_chain: &[String], env: &[String]) {
    // chain ∪ target may repeat a name (codex: target is also in the chain).
    let mut keys: Vec<&str> = Vec::new();
    for k in key_chain {
        if !keys.contains(&k.as_str()) {
            keys.push(k);
        }
    }
    if keys.is_empty() {
        return;
    }
    let is_set = |k: &str| {
        env.iter()
            .any(|e| e.strip_prefix(k).is_some_and(|rest| rest.starts_with('=')))
    };
    let (set, unset): (Vec<&str>, Vec<&str>) = keys.iter().partition(|k| is_set(k));
    println!(
        "LLM keys for {provider} — forwarded into the container from `n8 secrets` (or your env):"
    );
    if set.is_empty() {
        println!("  set:      (none — {provider} will only have local models, e.g. Ollama)");
    } else {
        println!("  set:      {}", set.join(", "));
    }
    if unset.is_empty() {
        println!("  not set:  (none — every key {provider} knows is set)");
    } else {
        println!("  not set:  {}", unset.join(", "));
        println!(
            "  add one:  n8 secrets set {}    (keys are injected at launch — restart this backend after)",
            unset[0]
        );
    }
}

fn print_resume_hint(resume_id: Option<&str>, new_ids: &[String], danger: bool) {
    let id = resume_id.or_else(|| new_ids.first().map(String::as_str));
    if let Some(id) = id {
        let danger_flag = if danger { " --danger" } else { "" };
        eprintln!("[nemesis8] resume this session:  n8{danger_flag} resume {id}");
    }
}

fn write_hyperia_env() {
    // Only genuinely-SHARED, non-identity values go in this file — it is mounted
    // into EVERY container, so a per-identity value here is read (and clobbered
    // onto) all of them. The agent TOKEN and PANE are per-container and are
    // delivered via each container's own `-e` at launch (docker.rs, keyed by the
    // container id); putting them here is exactly the #104 shared-identity bug —
    // concurrent spawns race on this one file and all inherit the last writer's
    // token. So HYPERIA_MCP_URL only.
    let mut map = std::collections::HashMap::new();
    for var in &["HYPERIA_MCP_URL"] {
        if let Ok(val) = std::env::var(var) {
            map.insert(var.to_string(), val);
        }
    }
    if !map.is_empty() {
        let path = nemesis8::paths::data_home().join("hyperia_env.json");
        std::fs::create_dir_all(path.parent().unwrap()).ok();
        if let Ok(file) = std::fs::File::create(&path) {
            let _ = serde_json::to_writer_pretty(file, &map);
        }
    } else {
        let path = nemesis8::paths::data_home().join("hyperia_env.json");
        if path.is_file() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod build_context_tests {
    use super::prepare_build_context;
    use std::io::{Read, Write};
    use std::time::Duration;

    #[tokio::test(flavor = "current_thread")]
    async fn cold_context_can_download_with_a_blocking_client() {
        // Loopback only: a 0.0.0.0 bind, even for a one-shot test server on an
        // ephemeral port, trips the Windows/macOS firewall prompt on every
        // `cargo test`, and the client below dials 127.0.0.1 anyway.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/context", listener.local_addr().unwrap().port());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut request = [0; 1024];
            stream.read(&mut request).unwrap();
            stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\nConnection: close\r\n\r\nFROM scratch\n# n8",
            ).unwrap();
        });
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("downloaded-context");
        let expected = dest.clone();
        let resolved = prepare_build_context(move || {
            let client = reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap();
            let body = client.get(url).send().unwrap().text().unwrap();
            std::fs::create_dir_all(&dest).unwrap();
            std::fs::write(dest.join("Dockerfile"), body).unwrap();
            dest
        }).await.unwrap();
        server.join().unwrap();
        assert_eq!(resolved, expected);
        assert!(resolved.join("Dockerfile").is_file());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn missing_dockerfile_is_reported_after_preparation() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().to_path_buf();
        let error = prepare_build_context(move || dest).await.unwrap_err();
        assert!(error.to_string().contains("Dockerfile not found"));
    }
}

#[cfg(test)]
mod oauth_gateway_warning_tests {
    use super::oauth_unavailable_message;
    use nemesis8::config::{Config, Provider};
    use nemesis8::gateway::DEFAULT_PORT;

    fn use_workspace_providers() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("providers");
        unsafe { std::env::set_var("NEMESIS8_PROVIDERS_DIR", &dir) };
    }

    #[test]
    fn warns_when_provider_declares_callback_ports() {
        use_workspace_providers();
        let mut config = Config::default();
        config.provider = Provider("codex".into());
        let msg = oauth_unavailable_message(&config, 4321).expect("codex has callback_ports");
        assert!(msg.contains("browser OAuth for 'codex'"));
        assert!(msg.contains("localhost:1455"));
        assert!(msg.contains("n8 serve --port 4321"));
    }

    #[test]
    fn silent_when_provider_has_no_callback_ports() {
        use_workspace_providers();
        let mut config = Config::default();
        config.provider = Provider("claude".into());
        assert!(oauth_unavailable_message(&config, DEFAULT_PORT).is_none());
    }
}

#[cfg(test)]
mod hyperia_token_tests {
    use nemesis8::hyperia::extract_hyp_agent_token;
    use nemesis8::hyperia::sanitize_identity_segment;

    #[test]
    fn test_sanitize_identity_segment() {
        assert_eq!(sanitize_identity_segment("dspy"), "dspy");
        assert_eq!(sanitize_identity_segment("My Project (v2)"), "my-project--v2");
        assert_eq!(sanitize_identity_segment("---"), "");
        assert_eq!(sanitize_identity_segment("研究"), "");
    }

    #[test]
    fn test_extract_from_sse_framed_response() {
        // The shape hyperia actually returns (verified live 2026-08-14):
        // SSE-framed streamable-HTTP with the token embedded in prose.
        let body = "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"Minted a persistent Hyperia agent token for \\\"nemesis8\\\":\n\n  hyp_agent_79821fbc10f8e387d0311d4947cc0134\n\nWire it into your MCP client\"}]}}";
        assert_eq!(
            extract_hyp_agent_token(body).as_deref(),
            Some("hyp_agent_79821fbc10f8e387d0311d4947cc0134")
        );
    }

    #[test]
    fn test_extract_from_plain_json_and_absent() {
        let plain = r#"{"result":{"token":"hyp_agent_abc123"}}"#;
        assert_eq!(extract_hyp_agent_token(plain).as_deref(), Some("hyp_agent_abc123"));
        assert_eq!(extract_hyp_agent_token("no token here"), None);
        // bare prefix with nothing after it must not count
        assert_eq!(extract_hyp_agent_token("hyp_agent_"), None);
    }
}

#[cfg(test)]
mod build_flag_merge_tests {
    use super::merge_build_flags;
    use nemesis8::config::BuildPrefs;

    fn prefs() -> BuildPrefs {
        BuildPrefs { lume: false, native: false, rust: true, gpu: false, ffmpeg: false, glint: false, providers: vec!["claude".into()] }
    }

    #[test]
    fn merge_overrides_only_passed_flags() {
        let mut p = prefs();
        merge_build_flags(&mut p, false, false, false, false, false, false, None);
        assert_eq!(p, prefs(), "no flags → remembered prefs untouched");
        merge_build_flags(&mut p, true, false, false, false, true, false, None);
        assert!(p.gpu && p.glint, "passed layer flags flip their pref ON");
        assert!(p.rust && !p.lume && !p.ffmpeg && !p.native, "the rest keep their remembered value");
    }

    #[test]
    fn merge_bare_lume_is_undetectable_and_no_lume_overrides() {
        // `--lume` is clap-default-true: false + no_lume=false → no override.
        let mut p = prefs();
        merge_build_flags(&mut p, false, false, false, false, false, false, None);
        assert!(!p.lume, "bare (default-true) --lume must NOT force lume on");
        merge_build_flags(&mut p, false, false, false, false, false, true, None);
        assert!(!p.lume, "--no-lume overrides the remembered lume off");
    }

    #[test]
    fn merge_providers_replaces_and_sanitizes() {
        let mut p = prefs();
        merge_build_flags(&mut p, false, false, false, false, false, false, Some("claude, opencode2, opencode"));
        assert_eq!(p.providers, vec!["claude".to_string(), "opencode".to_string()], "the list is replaced, then sanitize keeps opencode over opencode2 and sorts");
    }
}

#[cfg(test)]
mod daemon_catalog_entry_tests {
    use super::build_daemon_model_entries;

    #[test]
    fn pulled_come_first_then_sorted_deduped_cloud_models() {
        let pulled = vec!["qwen3.5:4b".to_string(), "gemma4:12b".to_string()];
        let cloud = vec![
            "nemotron-3-super:cloud".to_string(),
            "gemma4:12b".to_string(),
            "glm-5.3-flash:cloud".to_string(),
        ];
        let got = build_daemon_model_entries("ollama/", pulled, Some(&cloud));
        let labels: Vec<&str> = got.iter().map(|e| e.label.as_str()).collect();
        let ids: Vec<&str> = got.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "ollama/gemma4:12b (local)",
                "ollama/qwen3.5:4b (local)",
                "ollama/glm-5.3-flash:cloud (cloud)",
                "ollama/nemotron-3-super:cloud (cloud)",
            ]
        );
        assert_eq!(
            ids,
            vec![
                "ollama/gemma4:12b",
                "ollama/qwen3.5:4b",
                "ollama/glm-5.3-flash:cloud",
                "ollama/nemotron-3-super:cloud",
            ]
        );
    }

    #[test]
    fn zero_pulled_models_still_lists_cloud_passthrough_models() {
        let cloud = vec!["glm-5.3-flash:cloud".to_string()];
        let got = build_daemon_model_entries("ollama/", Vec::new(), Some(&cloud));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "ollama/glm-5.3-flash:cloud");
        assert_eq!(got[0].label, "ollama/glm-5.3-flash:cloud (cloud)");
    }
}

#[cfg(test)]
mod v029_10_slice_tests {
    use super::{
        adapt_mcp_tools_for_provider, parse_docker_inspect_session_ws,
        resolve_running_agent_session_id,
    };
    use nemesis8::docker::{LABEL_SESSION_ID, LABEL_WORKSPACE, format_session_osc, from_docker_path};
    use nemesis8::registry::{AgentRecord, AgentSource, AgentState};

    fn mock_agent(local_id: &str, container_name: Option<&str>, session_id: Option<&str>) -> AgentRecord {
        AgentRecord {
            id: format!("local/{local_id}"),
            host_id: "local".into(),
            local_id: local_id.into(),
            provider: Some("claude".into()),
            workspace: Some("/ws/proj".into()),
            container_id: None,
            container_name: container_name.map(str::to_string),
            state: AgentState::Running,
            source: AgentSource::Registered,
            started_at: None,
            last_seen: None,
            last_prompt: None,
            session_id: session_id.map(str::to_string),
        }
    }

    fn mock_session(id: &str, provider: &str, workspace: &str, modified: &str) -> super::session::SessionInfo {
        super::session::SessionInfo {
            id: id.into(),
            path: format!("/tmp/{id}.jsonl"),
            created: None,
            modified: Some(modified.into()),
            size_bytes: 0,
            line_count: 0,
            workspace: Some(workspace.into()),
            provider: Some(provider.into()),
            host: None,
        }
    }

    #[test]
    fn adapt_mcp_tools_for_antigravity_disables_default_http_servers_and_validates() {
        let def: nemesis8::provider_def::ProviderDef =
            toml::from_str(include_str!("../providers/antigravity.toml")).unwrap();
        let cd = &def.provider.config_dir;
        assert!(cd.http_mcp_unsupported);

        let reg = nemesis8::mcp_registry::McpRegistry::load();
        let (tools_p, disabled_p, notes) = adapt_mcp_tools_for_provider(
            cd.http_mcp_unsupported,
            &[],
            &[],
            &reg,
            &|name| name == "lume-mcp.py",
        );
        assert!(disabled_p.iter().any(|d| d == "lume"), "disabled: {disabled_p:?}");
        assert!(tools_p.iter().any(|t| t == "lume-mcp.py"), "tools: {tools_p:?}");
        assert!(!notes.is_empty());

        let style = if cd.mcp_http_style.is_empty() {
            "gemini"
        } else {
            cd.mcp_http_style.as_str()
        };
        let content = nemesis8::config::generate_json_config_styled_disabled(
            &tools_p,
            "/opt/mcp-venv/bin/python3",
            style,
            &disabled_p,
        );
        let problems = nemesis8::config::validate_provider_config(
            &cd.format,
            style,
            &cd.mcp_key,
            cd.http_mcp_unsupported,
            &content,
        );
        assert!(problems.is_empty(), "validation problems: {problems:?}");
    }

    #[test]
    fn resolve_running_agent_session_id_precedence_and_none_workspace() {
        let sessions = vec![
            mock_session("sess-old", "claude", "/ws/proj", "2026-01-01T00:00:00Z"),
            mock_session("sess-new", "claude", "/ws/proj", "2026-02-01T00:00:00Z"),
        ];

        // 1. Live gateway AgentRecord wins over container label and disk sessions.
        let gw = vec![mock_agent("n8-otter", Some("n8-otter"), Some("gw-sid"))];
        assert_eq!(
            resolve_running_agent_session_id(&gw, "n8-otter", Some("lbl-sid"), "claude", Some("/ws/proj"), &sessions),
            Some("gw-sid".into())
        );

        // 2. Empty/whitespace gateway session_id falls back to LABEL_SESSION_ID even when workspace is None.
        let gw_blank = vec![mock_agent("other", Some("n8-otter"), Some("   "))];
        assert_eq!(
            resolve_running_agent_session_id(&gw_blank, "n8-otter", Some("lbl-sid"), "claude", None, &sessions),
            Some("lbl-sid".into())
        );

        // 3. No gateway/label session_id falls back to newest matching provider+workspace session.
        assert_eq!(
            resolve_running_agent_session_id(&gw_blank, "n8-otter", Some(""), "claude", Some("/ws/proj"), &sessions),
            Some("sess-new".into())
        );

        // 4. Missing workspace + no gateway/label yields None.
        assert_eq!(
            resolve_running_agent_session_id(&gw_blank, "n8-otter", None, "claude", None, &sessions),
            None
        );
    }

    #[test]
    fn parse_docker_inspect_session_ws_and_attach_osc() {
        let raw_labels = format!(
            "{{\"{LABEL_SESSION_ID}\":\"sid-123\",\"{LABEL_WORKSPACE}\":\"/home/kord/Code/nemesis8\"}}\n[]"
        );
        assert_eq!(
            parse_docker_inspect_session_ws(&raw_labels),
            (
                Some("sid-123".into()),
                Some("/home/kord/Code/nemesis8".into())
            )
        );

        let raw_mounts = format!(
            "{{\"{LABEL_SESSION_ID}\":\"  \"}}\n[{{\"Destination\":\"/workspace\",\"Source\":\"/host/scratch\"}},{{\"Destination\":\"/workspace/nemesis8\",\"Source\":\"/home/kord/Code/nemesis8\"}}]"
        );
        assert_eq!(
            parse_docker_inspect_session_ws(&raw_mounts),
            (None, Some(from_docker_path("/home/kord/Code/nemesis8")))
        );

        assert_eq!(
            format_session_osc(Some("sid;1\x1b"), "/ws/a;b\x07\n", "attach"),
            "\x1b]777;n8;session=sid1;workspace=/ws/ab;event=attach\x07"
        );
    }
}

#[cfg(test)]
mod lume_gitignore_prompt_tests {
    use super::{classify_gitignore_consent_key, prompt_gitignore_consent, GitignoreConsentKey};
    use crossterm::event::{KeyCode, KeyModifiers};
    use std::io::IsTerminal;

    #[test]
    fn consent_key_classification_matches_y_n_esc_enter_and_ctrl_c() {
        assert_eq!(
            classify_gitignore_consent_key(KeyCode::Char('y'), KeyModifiers::NONE),
            GitignoreConsentKey::Accept
        );
        assert_eq!(
            classify_gitignore_consent_key(KeyCode::Char('Y'), KeyModifiers::SHIFT),
            GitignoreConsentKey::Accept
        );
        assert_eq!(
            classify_gitignore_consent_key(KeyCode::Enter, KeyModifiers::NONE),
            GitignoreConsentKey::Accept
        );
        assert_eq!(
            classify_gitignore_consent_key(KeyCode::Char('n'), KeyModifiers::NONE),
            GitignoreConsentKey::Decline
        );
        assert_eq!(
            classify_gitignore_consent_key(KeyCode::Char('N'), KeyModifiers::SHIFT),
            GitignoreConsentKey::Decline
        );
        assert_eq!(
            classify_gitignore_consent_key(KeyCode::Esc, KeyModifiers::NONE),
            GitignoreConsentKey::Decline
        );
        assert_eq!(
            classify_gitignore_consent_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            GitignoreConsentKey::Interrupt
        );
        assert_eq!(
            classify_gitignore_consent_key(KeyCode::Char('x'), KeyModifiers::NONE),
            GitignoreConsentKey::Ignore
        );
    }

    #[test]
    fn prompt_returns_none_without_terminal_and_keeps_gitignore_untouched() {
        if !std::io::stdin().is_terminal() {
            let dir = tempfile::tempdir().unwrap();
            assert_eq!(prompt_gitignore_consent(dir.path()), None);
        }
    }
}

#[cfg(test)]
mod ergo_host_catalog_tests {
    use super::*;
    use nemesis8::controlroom::{ModelCatalog, ModelEntry, ProviderModels};
    use nemesis8::provider_def::ProviderDef;

    fn lookup_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn credentialed_models_surface_without_ollama_or_remote_and_dedup_against_remote() {
        let def: ProviderDef = toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();

        // 1. Both Ollama and remote catalog down -> hosted Ergo entries still surface.
        let mut offline = ModelCatalog::default();
        assert!(merge_provider_model_entries(
            &mut offline,
            "opencode2",
            &def.provider,
            Vec::new(),
            lookup_from(&[
                ("AWS_BEARER_TOKEN_BEDROCK", "tok"),
                ("BOUNDLESS_API_KEY", "bdl"),
            ]),
        ));
        let p = &offline.providers["opencode2"];
        assert!(p.ok);
        let ids: Vec<&str> = p.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "bedrock-runtime/global.amazon.ergo-1.0",
                "bedrock-runtime/us.amazon.ergo-1.0",
                "boundless/amazon/ergo",
            ]
        );
        assert!(p.models.iter().all(|m| m.local_only));

        // 2. When remote catalog already advertises `bedrock-runtime/global.amazon.ergo-1.0`,
        // it is deduplicated by ID and NOT marked local_only, while local-only IDs stay local_only.
        let mut with_remote = ModelCatalog::default();
        with_remote.providers.insert(
            "opencode2".into(),
            ProviderModels {
                ok: true,
                default: None,
                models: vec![
                    ModelEntry {
                        id: "bedrock-runtime/global.amazon.ergo-1.0".into(),
                        label: "Remote Ergo".into(),
                        local_only: false,
                    },
                    ModelEntry {
                        id: "anthropic/claude-sonnet-4".into(),
                        label: "Claude Sonnet 4".into(),
                        local_only: false,
                    },
                ],
            },
        );
        assert!(merge_provider_model_entries(
            &mut with_remote,
            "opencode2",
            &def.provider,
            vec![ModelEntry {
                id: "ollama/glm-5:cloud".into(),
                label: "ollama/glm-5:cloud (cloud)".into(),
                local_only: false,
            }],
            lookup_from(&[
                ("AWS_BEARER_TOKEN_BEDROCK", "tok"),
                ("BOUNDLESS_API_KEY", "bdl"),
            ]),
        ));
        let merged = &with_remote.providers["opencode2"].models;
        let global_matches: Vec<_> = merged
            .iter()
            .filter(|m| m.id == "bedrock-runtime/global.amazon.ergo-1.0")
            .collect();
        assert_eq!(global_matches.len(), 1);
        assert!(!global_matches[0].local_only);
        assert!(
            merged
                .iter()
                .find(|m| m.id == "boundless/amazon/ergo")
                .unwrap()
                .local_only
        );
        assert!(merged.iter().any(|m| m.id == "anthropic/claude-sonnet-4"));
    }

    #[test]
    fn host_launch_validation_fails_fast_on_missing_cred_or_wrong_region() {
        let providers_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("providers");
        let prev_prov = std::env::var_os("NEMESIS8_PROVIDERS_DIR");
        let prev_tok = std::env::var_os("AWS_BEARER_TOKEN_BEDROCK");
        let prev_reg = std::env::var_os("AWS_REGION");
        let prev_br_reg = std::env::var_os("AWS_BEDROCK_REGION");
        unsafe {
            std::env::set_var("NEMESIS8_PROVIDERS_DIR", &providers_dir);
            std::env::remove_var("AWS_BEARER_TOKEN_BEDROCK");
            std::env::remove_var("AWS_BEDROCK_REGION");
            std::env::remove_var("AWS_REGION");
        }

        let mut cfg = Config::default();
        cfg.provider = nemesis8::config::Provider("opencode2".into());

        // Missing cred -> explicit pick errors immediately.
        let err = validate_host_launch_model(&cfg, Some("bedrock-runtime/global.amazon.ergo-1.0"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("AWS_BEARER_TOKEN_BEDROCK"));

        // Workspace [env] cred + EU region + US pick -> errors with region hint.
        cfg.env
            .vars
            .insert("AWS_BEARER_TOKEN_BEDROCK".into(), "tok".into());
        cfg.env.vars.insert("AWS_REGION".into(), "eu-west-1".into());
        let err_us = validate_host_launch_model(&cfg, Some("bedrock-runtime/us.amazon.ergo-1.0"))
            .unwrap_err()
            .to_string();
        assert!(err_us.contains("global.amazon.ergo-1.0"));

        // Switching to global succeeds.
        assert!(
            validate_host_launch_model(&cfg, Some("bedrock-runtime/global.amazon.ergo-1.0"))
                .is_ok()
        );

        let restore = |k: &str, v: Option<std::ffi::OsString>| unsafe {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        };
        restore("NEMESIS8_PROVIDERS_DIR", prev_prov);
        restore("AWS_BEARER_TOKEN_BEDROCK", prev_tok);
        restore("AWS_REGION", prev_reg);
        restore("AWS_BEDROCK_REGION", prev_br_reg);
    }
}

#[cfg(test)]
mod remote_endpoints_tests {
    use super::*;
    use axum::{Router, http::StatusCode, routing::get};

    async fn spawn_test_server(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[test]
    fn default_urls_and_install_hint_use_deepbluedynamics() {
        assert_eq!(
            DEFAULT_VERSION_URL,
            "https://deepbluedynamics.com/api/nemesis8/version"
        );
        assert_eq!(
            DEFAULT_MODELS_URL,
            "https://deepbluedynamics.com/api/nemesis8/models"
        );
        let cmd = upgrade_install_command();
        assert!(cmd.contains("https://deepbluedynamics.com/nemesis8/install."));
        assert!(!cmd.contains("nuts.services"));
    }

    #[tokio::test]
    async fn fetch_latest_version_handles_primary_fallback_and_override() {
        let app = Router::new()
            .route(
                "/api/nemesis8/version",
                get(|| async {
                    r#"{"ok":true,"tag_name":"v0.29.11","version":"0.29.11","install_sh":"https://deepbluedynamics.com/nemesis8/install.sh"}"#
                }),
            )
            .route(
                "/err",
                get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, r#"{"tag_name":"v9.9.9"}"#) }),
            )
            .route("/github", get(|| async { r#"{"tag_name":"v0.29.12"}"# }));
        let base = spawn_test_server(app).await;

        let primary_ok = fetch_latest_version_with(
            None,
            &format!("{base}/api/nemesis8/version"),
            &format!("{base}/github"),
        )
        .await;
        assert_eq!(primary_ok.as_deref(), Some("0.29.11"));

        // Non-2xx primary falls back to GitHub when unoverridden.
        let fallback_ok = fetch_latest_version_with(
            None,
            &format!("{base}/err"),
            &format!("{base}/github"),
        )
        .await;
        assert_eq!(fallback_ok.as_deref(), Some("0.29.12"));

        // Explicit NEMESIS8_VERSION_URL override must not fall back on error.
        let override_err = fetch_latest_version_with(
            Some(&format!("{base}/err")),
            &format!("{base}/api/nemesis8/version"),
            &format!("{base}/github"),
        )
        .await;
        assert_eq!(override_err, None);
    }

    #[tokio::test]
    async fn fetch_model_catalog_raw_rejects_non_2xx_and_preserves_stale_cache() {
        let app = Router::new()
            .route(
                "/err-json",
                get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "{}") }),
            )
            .route(
                "/ok",
                get(|| async {
                    r#"{"ttl_seconds":3600,"providers":{"claude":{"ok":true,"default":"claude-opus-4-6","models":[{"id":"claude-opus-4-6","label":"Claude Opus 4.6"}]}}}"#
                }),
            );
        let base = spawn_test_server(app).await;

        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("models-cache.json");
        let cached_json = r#"{"ttl_seconds":3600,"providers":{"claude":{"ok":true,"default":"claude-sonnet-4-6","models":[{"id":"claude-sonnet-4-6","label":"Claude Sonnet 4.6"}]}}}"#;
        std::fs::write(&cache_path, cached_json).unwrap();
        let stale_time = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&cache_path)
            .unwrap()
            .set_modified(stale_time)
            .unwrap();

        // HTTP 500 with `{}` body must NOT overwrite cache; returns stale cache instead.
        let cat = fetch_model_catalog_raw_from(&format!("{base}/err-json"), &cache_path)
            .await
            .unwrap();
        assert_eq!(
            cat.providers["claude"].default.as_deref(),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(std::fs::read_to_string(&cache_path).unwrap(), cached_json);

        // HTTP 200 updates cache and returns fresh catalog.
        let fresh = fetch_model_catalog_raw_from(&format!("{base}/ok"), &cache_path)
            .await
            .unwrap();
        assert_eq!(
            fresh.providers["claude"].default.as_deref(),
            Some("claude-opus-4-6")
        );
        assert!(
            std::fs::read_to_string(&cache_path)
                .unwrap()
                .contains("claude-opus-4-6")
        );
    }
}
