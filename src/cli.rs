use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "nemesis8",
    version,
    about = "Run AI agents in Docker. Oodles of providers, tons of agentic tools, one binary. Also available as `n8`.",
    long_about = "Run AI agents in Docker — one binary, many providers \
(codex, claude, antigravity, grok, … and any you install).\n\n\
START          run (one-shot) · interactive (TTY) · shell (bare container)\n\
GET BACK IN    resume / attach — unified picker of running containers + past sessions; resume lands in the session's original workspace (Ctrl+Enter or . = current dir)\n\
SEARCH         sessions <query> — full-text BM25 search across transcript content, not just ids/paths\n\
CONTROL PLANE  serve (resident gateway + scheduler; daemon via --background/--status/--stop) + agents (cross-host fleet: list / kill / spawn)\n\
EXTEND         mcp — add / list / remove agent tools (local .py or remote MCP URLs)\n\
INTEGRATE      auto-detects Hyperia (terminal) and Ferricula (storage) when running\n\n\
Global flags (--provider/--model/--danger/--workspace/…) apply to run, interactive, and resume."
)]
pub struct Cli {
    /// Subcommand. Omit (bare `n8` / `n8 --danger`) to open the home screen.
    #[command(subcommand)]
    pub command: Option<Command>,

    /// AI provider: codex, claude, antigravity, grok — or any installed provider
    #[arg(long, global = true)]
    pub provider: Option<String>,

    /// Skip all approvals and sandboxing
    #[arg(long, global = true)]
    pub danger: bool,

    /// Docker privileged mode
    #[arg(long, global = true)]
    pub privileged: bool,

    /// GPU. On `build`: bake NVIDIA support (CUDA runtime + capabilities) into the
    /// image (~1.2 GB). On `run`/`interactive`: expose host GPUs (docker --gpus all)
    /// — needs an image built with `--gpu`, else n8 warns and runs CPU-only.
    #[arg(long, global = true)]
    pub gpu: bool,

    /// Model override
    #[arg(long, global = true)]
    pub model: Option<String>,

    /// Custom workspace mount path
    #[arg(long, global = true)]
    pub workspace: Option<String>,

    /// Start with no workspace mount (scratch container)
    #[arg(long, global = true)]
    pub no_mount: bool,

    /// Gateway port
    #[arg(long, global = true, default_value_t = crate::gateway::DEFAULT_PORT)]
    pub port: u16,

    /// Publish a container port to the host (repeatable): "3000", "8080:80",
    /// or "0.0.0.0:8080:80". Binds 127.0.0.1 unless an ip is given. Lets you
    /// reach servers the agent starts inside its container. Also configurable
    /// via `ports = [...]` in .nemesis8.toml.
    #[arg(long, global = true)]
    pub publish: Vec<String>,

    /// Custom Docker image tag
    #[arg(long, global = true)]
    pub tag: Option<String>,

    /// Remote gateway URL (skip local Docker, delegate to remote nemesis8 serve)
    #[arg(long, global = true, env = "NEMESIS8_REMOTE")]
    pub remote: Option<String>,

    /// Auth token for remote gateway
    #[arg(long, global = true, env = "NEMESIS8_TOKEN")]
    pub token: Option<String>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Build the agent image (nemesis8:latest) on top of the published base.
    ///
    /// Bare `n8 build` makes the lean CPU image (~6.9 GB) and, on a terminal,
    /// asks about the optional heavyweight layers below. Pass the flags to skip
    /// the prompt (scripts/CI):
    ///   --gpu      NVIDIA GPU support — CUDA runtime + cuDNN, ~+3.6 GB. Then run
    ///              agents with `n8 --gpu`. (--gpu is a GLOBAL flag.)
    ///   --ffmpeg   latest ffmpeg static build, ~+80 MB.
    ///   --native   C/C++ build toolchain so agents can COMPILE native code
    ///              (cargo build, C, node-gyp, Python C extensions), ~+300 MB.
    ///
    /// The base image (nemesis8-base) is PULLED, never built here — it changes
    /// only via CI when Dockerfile.base / requirements.txt change.
    Build {
        /// Output JSON progress lines instead of TUI (for Hyperia integration)
        #[arg(long)]
        json_progress: bool,

        /// Include the latest ffmpeg static build in the image (adds ~80 MB)
        #[arg(long)]
        ffmpeg: bool,

        /// Include a C/C++ build toolchain (gcc, make, headers, pkg-config,
        /// libssl-dev) so agents can COMPILE native code — C, node-gyp,
        /// Python C extensions, and the linker Rust needs (adds ~300 MB).
        /// NOTE: this does NOT include cargo/rustc — pair with --rust for
        /// Rust work.
        #[arg(long)]
        native: bool,

        /// Bake the Rust toolchain (rustup, cargo, rustc — stable) into the
        /// image, system-wide, so agents can cargo build/test out of the box
        /// (adds ~900 MB). Implies the C linker install if --native is off.
        /// Cargo caches persist in the shared data home across containers.
        #[arg(long)]
        rust: bool,

        /// Install the `glint` terminal-dashboard app into the image, runnable
        /// from the home screen's New → Type: App (adds ~15 MB).
        #[arg(long)]
        glint: bool,

        /// Bake Lume v0.15.2 (code/doc search + TI telemetry) into the image (default: on).
        #[arg(long, default_value_t = true, action = clap::ArgAction::SetTrue)]
        lume: bool,

        /// Skip baking Lume into the image
        #[arg(long = "no-lume", action = clap::ArgAction::SetTrue)]
        no_lume: bool,

        /// Bake NVIDIA GPU support (CUDA runtime + cuDNN, ~+3.6 GB) into the
        /// image. The interactive picker offers this as a checkbox; this flag
        /// is its non-interactive equal. (The global `n8 --gpu` also implies
        /// it, for symmetry with run/interactive, but this is the build knob.)
        #[arg(long)]
        gpu: bool,

        /// Agent CLIs to install, comma-separated (e.g. codex,claude,grok).
        /// The picker offers these as checkboxes; this flag is its
        /// non-interactive equal. Omit to install the config default set.
        #[arg(long)]
        providers: Option<String>,

        /// Compile the in-container binaries (nemesis8-entry, -monitor, mcp-bins)
        /// from source instead of downloading this release's prebuilt bundle.
        /// The default downloads them when a matching release asset exists (much
        /// faster); use this after editing the Rust that goes INTO those binaries,
        /// or to rebuild the embedded defaults. --glint implies this.
        #[arg(long)]
        from_source: bool,

        /// Force a fully fresh build: pass --no-cache AND re-pull the base image,
        /// so every layer rebuilds and nemesis8-base is re-fetched. Slow (many
        /// minutes, multi-GB), but the guaranteed way to pick up ANY update when
        /// a cached rebuild won't. Implies --pull.
        #[arg(long)]
        no_cache: bool,

        /// Re-resolve the agent CLIs (omp, agy, hax, …) to their LATEST versions
        /// by busting only the provider-install layer (fast — base/venv stay
        /// cached), and re-pull the base. Use when a provider reports "update
        /// available" but a plain `n8 build` keeps the cached version. Implies --pull.
        #[arg(long)]
        update_providers: bool,

        /// Re-pull nemesis8-base (the FROM image) so base changes — e.g. Python
        /// deps in requirements.txt — actually reach you. Docker/Podman otherwise
        /// reuse a base tag already present locally. Implied by --no-cache and
        /// --update-providers.
        #[arg(long)]
        pull: bool,
    },

    /// One-shot exec: run a prompt and exit (non-interactive)
    Run {
        /// Prompt to execute
        prompt: String,
    },

    /// Start an interactive agent session (TTY)
    Interactive,

    /// Run a provider's backend server (e.g. Hermes `serve`) in a container so a
    /// desktop / remote client can connect. Uses the global --provider. By default
    /// the server binds container-loopback and is reached through n8's reverse
    /// tunnel (auth-free) — this needs `n8 serve` running. Point the client's
    /// Server URL at the printed http://127.0.0.1:<host-port>.
    ServeBackend {
        /// Listen port inside the container (and the preferred host port for the
        /// tunnel / direct publish). Defaults to the provider's serve default_port
        /// (Hermes: 9119). Named --serve-port to avoid the global gateway --port.
        #[arg(long = "serve-port")]
        serve_port: Option<u16>,

        /// Skip the reverse tunnel and publish the port directly with `-p`
        /// (0.0.0.0 bind). A non-loopback bind makes Hermes require an auth
        /// provider (its June-2026 hardening); the default tunnel path binds
        /// loopback and is auth-free. Use this only when the gateway isn't
        /// running or you specifically want a raw `-p` mapping. (This is also the
        /// automatic fallback when no gateway is reachable.)
        #[arg(long = "no-tunnel")]
        no_tunnel: bool,
    },

    /// Serve the trainer API standalone (tool-run training data for Sailfish,
    /// localhost-only on :9802; Sailfish sets SAILFISH_N8_URL to match). Also
    /// starts automatically with `serve`.
    Trainer,

    /// Reach a backend n8 is running on ANOTHER machine: listen on
    /// 127.0.0.1:<port> here and bridge each connection through that machine's
    /// gateway (--remote / NEMESIS8_REMOTE, --token / NEMESIS8_TOKEN) to the
    /// container's tunnelled port. Point Hermes Desktop at the printed URL +
    /// token. Pure gateway client — needs no Docker on this machine.
    Connect {
        /// Provider whose backend to reach (e.g. hermes), matched against the
        /// gateway's exposed mappings.
        #[arg(value_name = "PROVIDER")]
        provider_name: String,

        /// Local loopback port to listen on. Defaults to the mapping's host
        /// port (the same port the desktop uses on the gateway host).
        #[arg(long = "local-port")]
        local_port: Option<u16>,
    },

    /// Start the control-plane gateway + scheduler (daemon: --background / --status / --stop)
    Serve {
        /// Detach and run in the background (writes a PID + log file)
        #[arg(long)]
        background: bool,

        /// Show whether the gateway is running, then exit
        #[arg(long)]
        status: bool,

        /// Stop the gateway — the --background daemon, or a foreground `n8 serve` found by its port — then exit
        #[arg(long)]
        stop: bool,
    },

    /// Drop into a container bash shell. Bare `n8 shell` starts a fresh scratch
    /// container. With an agent name (from `n8 agents list` / `n8 ps`) it opens
    /// a shell INSIDE that running agent's container — locally via docker exec,
    /// or, with --remote / NEMESIS8_REMOTE set, over the gateway's PTY
    /// WebSocket on the other machine (no Docker needed here; Ctrl-] then q
    /// to detach).
    Shell {
        /// Running agent to shell into. Omit for a fresh scratch container.
        agent: Option<String>,
    },

    /// Attach to a running nemesis8 container. With no arg, opens the unified
    /// resume/attach picker (running containers + past sessions in one list).
    /// With --remote / NEMESIS8_REMOTE set, attaches to the agent's terminal
    /// over the gateway's PTY WebSocket on the other machine (Ctrl-] then q
    /// to detach; the agent keeps running).
    Attach {
        /// Container name or ID (from nemesis8 ps / n8 agents list). Omit to
        /// open the picker (local only).
        container: Option<String>,
    },

    /// Stop a running container (name, ID, or "all")
    Stop {
        /// Container name, ID, or "all" to stop all
        container: String,
    },

    /// Store API credentials for the current provider
    Login,

    /// List recent sessions, search transcripts, or delete a saved session
    #[command(args_conflicts_with_subcommands = true)]
    Sessions {
        /// Optional subcommand (e.g. `delete <id>`)
        #[command(subcommand)]
        action: Option<SessionsAction>,
        /// Query: BM25 full-text search across transcript content, plus
        /// id/workspace substring match. Omit to list recent sessions.
        query: Option<String>,
        /// Machine-readable output: a JSON array of sessions (id, provider,
        /// workspace, modified, size, path), ranked when a query is given.
        /// Logs go to stderr, so stdout is pure JSON — built for agents.
        #[arg(long)]
        json: bool,
    },

    /// List the providers this image can run, with the exact `n8 … interactive`
    /// line for each. Installed-ness comes from the image (build label or the
    /// installer's manifest). `--json` for UIs such as Hyperia's new-agent menu.
    Providers {
        /// Machine-readable output: {image, source, providers:[{name, binary,
        /// default_model, installed, default, launch:{interactive,
        /// interactive_danger, run, argv, argv_danger}}]}. Stdout is pure JSON.
        #[arg(long)]
        json: bool,
    },

    /// Resume a previous session. With no id, opens a tight centered
    /// last-10 overlay (⏎ or 1–9,0 to jump back in; `m` for the full
    /// picker with running containers + filter). `n8 resume last` skips
    /// all UI and resumes the newest session. Provider is auto-detected
    /// from the session path so you never need --provider; the model
    /// comes back from the provider's own session state.
    Resume {
        /// Optional session ID — full UUID, or its first 5 or last 5 chars.
        /// `last` (or `latest`) resumes the newest session directly.
        /// Omit for the last-10 overlay.
        id: Option<String>,
    },

    /// Fleet control: list / kill / spawn agents across the control plane
    Agents {
        #[command(subcommand)]
        action: Option<AgentsAction>,
    },

    /// Other machines running `n8 serve`: list / add / rm. A listed host shows up in the control room (bare `n8`) next to this machine — its containers and sessions get a HOST column, and the Session menu gains "New session on <host>", which starts an interactive agent there and streams its terminal here
    Remotes {
        #[command(subcommand)]
        action: Option<RemotesAction>,
    },

    /// Manage mount points
    Mount {
        #[command(subcommand)]
        action: MountAction,
    },

    /// List running nemesis8 containers
    Ps,

    /// Clean up old/stale nemesis8 containers (and dangling images) to reclaim
    /// disk space. Session history in ~/.nemesis8/home is preserved, so any
    /// removed container's session can be resumed via `n8 resume`.
    Cleanup {
        /// Preview what would be removed without deleting anything
        #[arg(long)]
        dry_run: bool,

        /// Only clean up if free disk space is below --min-free-gb
        #[arg(long)]
        if_low: bool,

        /// Low-disk threshold in GiB (used with --if-low; default from config, 50 GiB)
        #[arg(long, value_name = "GB")]
        min_free_gb: Option<u64>,

        /// Remove stopped nemesis8 containers older than this many hours (default: 24)
        #[arg(long, value_name = "HOURS")]
        older_than: Option<u64>,

        /// Also stop and remove running containers idle for --idle-hours
        /// (no output & started older than threshold; always enabled with --if-low)
        #[arg(long)]
        include_idle: bool,

        /// Idle threshold in hours for running containers (default: 72)
        #[arg(long, value_name = "HOURS")]
        idle_hours: Option<u64>,
        /// Skip pruning dangling/unused container images
        #[arg(long)]
        no_images: bool,

        /// Prune unused tagged images older than this many hours during low-disk
        /// or --include-idle cleanup (0 = dangling only; default: 72)
        #[arg(long, value_name = "HOURS")]
        unused_image_hours: Option<u64>,

        /// Skip pruning unused container build cache
        #[arg(long)]
        no_build_cache: bool,

        /// Machine-readable JSON report
        #[arg(long)]
        json: bool,
    },

    /// View and manage the gateway's scheduler (cron for agents). Bare
    /// `n8 schedules` lists; subcommands create / rm / enable / disable.
    /// Runs against the local gateway, or a `--remote` one.
    Schedules {
        #[command(subcommand)]
        cmd: Option<ScheduleCmd>,
    },

    /// Create a .nemesis8.toml config in the current directory
    Init,

    /// Check system prerequisites and container runtimes
    Doctor,

    /// Update nemesis8 to the latest release
    Update,

    /// Manage MCP tools (add / list / remove — local .py files or remote MCP URLs)
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },

    /// Dependency services: bring up / status / down / logs the containers agents
    /// depend on (Ferricula, …) from declarative services/*.toml templates.
    Services {
        #[command(subcommand)]
        action: ServicesAction,
    },

    /// Capsules: EMIT a hardened, Iron Bank–submittable artifact bundle from a
    /// capsules/*.toml recipe (e.g. the Sigil capsule for air-gapped targets).
    Capsule {
        #[command(subcommand)]
        action: CapsuleAction,
    },

    /// Manage secrets in the OS keychain (set / status / rm — injected as env vars at launch)
    Secrets {
        #[command(subcommand)]
        cmd: SecretsCmd,
    },

    /// Interactive home screen (bare `n8`): new session + resume/attach control room.
    #[command(hide = true)]
    Home,
}

#[derive(Subcommand, Debug)]
pub enum McpAction {
    /// Copy a .py file into the MCP tool directory, install any deps, and register it
    Add {
        /// Path to the MCP tool .py file
        file: std::path::PathBuf,
        /// Extra pip packages to install (in addition to any # requires: header in the file)
        #[arg(long, value_delimiter = ',')]
        requires: Vec<String>,
    },
    /// List installed MCP tools
    List,
    /// Remove an MCP tool and deregister it
    Remove {
        /// Tool filename (e.g. gads.py)
        name: String,
    },
    /// Generate + validate every provider's MCP config from this workspace's
    /// tools — the same code path the container runs — and report PASS/FAIL
    /// with the exact schema problems. Run after changing tools or providers.
    Test {
        /// Only test one provider (e.g. antigravity, opencode)
        #[arg(long)]
        provider: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ServicesAction {
    /// Bring a service up (pull/build → start → wait healthy). Omit NAME for all
    /// templates marked `enabled = true`.
    Up {
        /// Service name (from a services/*.toml template). Omit for all enabled.
        name: Option<String>,
    },
    /// Show managed services and their state/health.
    Status,
    /// Stop + remove a service. Omit NAME to take down every managed service.
    Down {
        name: Option<String>,
    },
    /// Tail a service container's logs.
    Logs {
        name: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum CapsuleAction {
    /// Emit a capsule bundle: pinned source + vendored deps + hardened Dockerfile
    /// + hardening_manifest.yaml, and (unless --no-build) an offline-built image.
    Build {
        /// Capsule name (from a capsules/*.toml recipe, e.g. sigil).
        name: String,
        /// Output dir for the bundle (created if missing).
        #[arg(long, short)]
        out: std::path::PathBuf,
        /// Build from a local source checkout instead of cloning the pinned rev.
        #[arg(long)]
        source: Option<std::path::PathBuf>,
        /// Override the runtime base image (stand-in vs real Iron Bank ref).
        #[arg(long)]
        base: Option<String>,
        /// Override the builder base image.
        #[arg(long)]
        builder: Option<String>,
        /// Skip the offline docker build + image export (paperwork-only run).
        #[arg(long)]
        no_build: bool,
    },
    /// List available capsule recipes.
    List,
    /// Verify a FROZEN capsule image: n8 spawns it and drives it as an MCP
    /// client — lists its tools (deploy check), or runs one with --task.
    Run {
        /// Capsule name (its built image is `<name>-capsule:latest`).
        name: String,
        /// Give the capsule a task (default tool: sigil_ask). Omit to just list
        /// the tools the capsule exposes.
        #[arg(long)]
        task: Option<String>,
        /// Tool to call for --task (default: sigil_ask).
        #[arg(long)]
        tool: Option<String>,
        /// Extra `KEY=value` env to pass into the container (repeatable).
        #[arg(long = "env", short = 'e')]
        env: Vec<String>,
        /// Override the model (sets SIGIL_LM_MODEL) for this run.
        #[arg(long)]
        model: Option<String>,
    },
    /// Start a DEV session: launch the capsule's agent (Sigil) connected and
    /// interactive, mounted on the recipe's source, so you iterate before you
    /// freeze it with `n8 capsule build`.
    Dev {
        /// Capsule name (from a capsules/*.toml recipe).
        name: String,
        /// Source workspace to mount (default: the recipe's source.path).
        #[arg(long)]
        source: Option<std::path::PathBuf>,
        /// Override the dev model for this session.
        #[arg(long)]
        model: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum SecretsCmd {
    /// Store (or overwrite) a secret, read silently from the terminal
    Set {
        /// Env var name the secret is injected as (e.g. ANTHROPIC_API_KEY)
        name: String,
    },
    /// Report the secret store's health, or — with a NAME — whether that one
    /// secret is set (shown masked). Never enumerates: a name must be given to
    /// query a secret; there is no listing.
    Status {
        /// Optional secret name to check (e.g. DISCORD_BOT_TOKEN)
        name: Option<String>,
    },
    /// Remove a secret from the keychain
    Rm {
        /// Env var name to remove
        name: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ScheduleCmd {
    /// List scheduled triggers (the default when no subcommand is given)
    List {
        /// Output raw JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Create a trigger — exactly one of --every / --daily / --once, plus --prompt
    Create {
        /// Short title for the schedule
        #[arg(long)]
        title: String,
        /// Prompt the agent runs when the trigger fires
        #[arg(long)]
        prompt: String,
        /// Fire every N minutes (e.g. --every 30)
        #[arg(long)]
        every: Option<u64>,
        /// Fire daily at HH:MM, 24h (e.g. --daily 09:00)
        #[arg(long)]
        daily: Option<String>,
        /// Fire once at an ISO-8601 timestamp (e.g. --once 2026-09-01T14:00:00Z)
        #[arg(long)]
        once: Option<String>,
        /// Timezone for --daily: an IANA name such as America/Los_Angeles (default UTC)
        #[arg(long, default_value = "UTC")]
        timezone: String,
        /// Optional tag (repeatable)
        #[arg(long)]
        tag: Vec<String>,
        /// Extra KEY=VALUE environment for the run's container (repeatable). n8's own variables win on a clash
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// Requested agent name: the run's container name, agent id and Hyperia identity (nemesis8/<name>) in one
        #[arg(long, value_name = "NAME")]
        identity: Option<String>,
        /// Stop the run after this many seconds (default 900; 10–86400)
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
    },
    /// Remove a trigger by id (from `n8 schedules`)
    Rm {
        /// Trigger id
        id: String,
    },
    /// Enable a disabled trigger by id
    Enable {
        /// Trigger id
        id: String,
    },
    /// Disable a trigger by id (stops it firing; stays listed)
    Disable {
        /// Trigger id
        id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum SessionsAction {
    /// Permanently delete a local session's saved data (requires double confirmation)
    #[command(visible_alias = "rm")]
    Delete {
        /// Session ID — full UUID, or an unambiguous prefix/suffix
        id: String,
    },
}

#[derive(Subcommand)]
pub enum MountAction {
    /// Add a mount point to the config
    Add {
        /// Host path to mount
        host: String,
        /// Container path (optional, defaults to /workspace/<dirname>)
        container: Option<String>,
    },
    /// Remove a mount point from the config
    Remove {
        /// Host path to remove
        host: String,
    },
    /// List current mount points
    List,
}

#[derive(Subcommand)]
pub enum RemotesAction {
    /// List the configured remote gateways and whether each answers (default)
    List,
    /// Add (or replace) a remote gateway. The token is read from a hidden prompt,
    /// or from stdin with --token-stdin (e.g. `ssh host cat ~/.nemesis8/gateway-token | n8 remotes add …`),
    /// and stored in the OS keychain under --token-env (default NEMESIS8_TOKEN_<NAME>); the config file never holds it
    Add {
        /// Short name shown in the control room (e.g. nemesis)
        name: String,
        /// Gateway URL, e.g. http://nemesis.local:9801
        url: String,
        /// Env var / keychain name for this host's token (default: NEMESIS8_TOKEN_<NAME>)
        #[arg(long, value_name = "NAME")]
        token_env: Option<String>,
        /// Read the token from stdin instead of prompting
        #[arg(long)]
        token_stdin: bool,
        /// Register without storing a token (the gateway runs open)
        #[arg(long)]
        no_token: bool,
    },
    /// Remove a remote gateway by name (its keychain token is left in place)
    Rm {
        name: String,
    },
}

#[derive(Subcommand)]
pub enum AgentsAction {
    /// List all agents the control plane knows about (default)
    List,
    /// Kill an agent by id (local_id, global host/local, or prefix)
    Kill {
        id: String,
    },
    /// Spawn a new agent with a one-shot prompt
    Spawn {
        prompt: String,
    },
}


#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    #[test]
    fn test_build_command() {
        let cli = parse(&["nemesis8", "build"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Build { .. })));
    }

    #[test]
    fn test_run_command_with_prompt() {
        let cli = parse(&["nemesis8", "run", "list files"]).unwrap();
        match cli.command {
            Some(Command::Run { prompt }) => assert_eq!(prompt, "list files"),
            _ => panic!("expected Run command"),
        }
    }

    #[test]
    fn test_run_requires_prompt() {
        let result = parse(&["nemesis8", "run"]);
        assert!(result.is_err());
    }

    #[test]
    fn test_resume_with_short_id() {
        let cli = parse(&["nemesis8", "resume", "8d44d"]).unwrap();
        match cli.command {
            Some(Command::Resume { id }) => assert_eq!(id.as_deref(), Some("8d44d")),
            _ => panic!("expected Resume command"),
        }
    }

    #[test]
    fn test_resume_without_id_opens_picker() {
        let cli = parse(&["nemesis8", "resume"]).unwrap();
        match cli.command {
            Some(Command::Resume { id }) => assert!(id.is_none()),
            _ => panic!("expected Resume command"),
        }
    }

    #[test]
    fn test_bare_n8_has_no_command() {
        // Bare `n8` (and `n8 --danger`) parse with no subcommand → home screen.
        assert!(parse(&["nemesis8"]).unwrap().command.is_none());
        assert!(parse(&["nemesis8", "--danger"]).unwrap().command.is_none());
    }

    #[test]
    fn test_global_flags() {
        let cli = parse(&[
            "nemesis8",
            "--danger",
            "--privileged",
            "--model",
            "gpt-4",
            "--tag",
            "custom:v1",
            "build",
        ])
        .unwrap();
        assert!(cli.danger);
        assert!(cli.privileged);
        assert_eq!(cli.model.as_deref(), Some("gpt-4"));
        assert_eq!(cli.tag.as_deref(), Some("custom:v1"));
    }

    #[test]
    fn test_default_port() {
        let cli = parse(&["nemesis8", "serve"]).unwrap();
        assert_eq!(cli.port, crate::gateway::DEFAULT_PORT);
    }

    #[test]
    fn test_custom_port() {
        let cli = parse(&["nemesis8", "--port", "8080", "serve"]).unwrap();
        assert_eq!(cli.port, 8080);
    }

    #[test]
    fn test_all_subcommands_parse() {
        for cmd in &[
            vec!["nemesis8", "build"],
            vec!["nemesis8", "run", "hello"],
            vec!["nemesis8", "interactive"],
            vec!["nemesis8", "serve"],
            vec!["nemesis8", "shell"],
            vec!["nemesis8", "login"],
            vec!["nemesis8", "sessions"],
            vec!["nemesis8", "resume", "abc12"],
            vec!["nemesis8", "doctor"],
            vec!["nemesis8", "update"],
        ] {
            assert!(parse(cmd).is_ok(), "failed to parse: {cmd:?}");
        }
    }

    #[test]
    fn test_unknown_subcommand_fails() {
        assert!(parse(&["nemesis8", "deploy"]).is_err());
    }

    #[test]
    fn test_mcp_subcommands() {
        assert!(parse(&["nemesis8", "mcp", "list"]).is_ok());
        assert!(parse(&["nemesis8", "mcp", "add", "/tmp/tool.py"]).is_ok());
        assert!(parse(&["nemesis8", "mcp", "remove", "tool.py"]).is_ok());
    }

    #[test]
    fn test_sessions_search_and_delete_parse() {
        let list = parse(&["nemesis8", "sessions"]).unwrap();
        assert!(matches!(list.command, Some(Command::Sessions { action: None, query: None, json: false })));

        let search = parse(&["nemesis8", "sessions", "myquery", "--json"]).unwrap();
        assert!(matches!(
            search.command,
            Some(Command::Sessions { action: None, query: Some(ref q), json: true }) if q == "myquery"
        ));

        let del = parse(&["nemesis8", "sessions", "delete", "abc12345"]).unwrap();
        assert!(matches!(
            del.command,
            Some(Command::Sessions { action: Some(SessionsAction::Delete { ref id }), .. }) if id == "abc12345"
        ));

        let rm = parse(&["nemesis8", "sessions", "rm", "abc12345"]).unwrap();
        assert!(matches!(
            rm.command,
            Some(Command::Sessions { action: Some(SessionsAction::Delete { ref id }), .. }) if id == "abc12345"
        ));
    }
}
