use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The agent-agnostic system-prompt guardrails injected into every agent.
/// Embedded (single source of truth, no per-workspace drift); the agent-specific
/// identity is prepended per-provider via SystemPromptSpec.persona.
pub const BASE_PROMPT: &str = include_str!("../prompts/BASE.md");

/// The antigravity/n8 cleanup script, embedded so the control room's
/// Troubleshooting menu can run it without the repo present. It does its own
/// y/N confirmation (defaults to no). NOTE: because this is include_str!'d into
/// the lib, scripts/antigravity_wipe.sh must be in the Docker build context too
/// (the Dockerfile copies it) or the in-image cargo build fails.
pub const ANTIGRAVITY_WIPE_SH: &str = include_str!("../scripts/antigravity_wipe.sh");

/// Compose the system prompt n8 injects into an agent: the provider's identity
/// line (`persona`) followed by the embedded, shared BASE guardrails. n8 owns
/// the text, so it can't drift or go stale in a workspace copy.
pub fn compose_system_prompt(sp: &crate::provider_def::SystemPromptSpec) -> String {
    match sp.persona.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(persona) => format!("{persona}\n\n{}", BASE_PROMPT.trim()),
        None => BASE_PROMPT.trim().to_string(),
    }
}

/// Which AI CLI provider to use inside the container.
/// Open newtype — any name registered in providers/*.toml is valid.
/// Validated against the registry at runtime, not at parse time.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Provider(pub String);

impl Default for Provider {
    fn default() -> Self {
        // The ONE deliberate product default (which provider a bare config
        // gets) — not provider logic. Everything else is TOML-driven.
        Provider("codex".to_string())
    }
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::str::FromStr for Provider {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let name = s.to_lowercase();
        if name.is_empty() {
            return Err("provider name cannot be empty".to_string());
        }
        // Resolve aliases through the provider registry (single source: the
        // TOMLs' `aliases` lists — openai→codex, google→gemini, agy→antigravity,
        // …). Unknown names pass through so custom providers keep working.
        let resolved = match crate::provider_registry::ProviderRegistry::load().get(&name) {
            Some(def) => def.provider.name.clone(),
            None => name,
        };
        Ok(Provider(resolved))
    }
}

/// Top-level config from .nemesis8.toml
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    /// AI CLI provider — any name/alias from the provider registry
    #[serde(default)]
    pub provider: Provider,

    /// DEPRECATED / NO-OP. Historically "root" vs "named"; nothing reads it today
    /// (the real mount layout is `workspace_root_base()` + the nested `/workspace`
    /// bind). Kept only so existing configs that set it still parse. Don't add new
    /// logic keyed on this — remove the field + its tests in a dedicated pass.
    #[serde(default = "default_mount_mode")]
    pub workspace_mount_mode: String,

    /// Base host dir for per-session dedicated `/workspace` roots. Each session
    /// mounts `<base>/<agent-name>` at `/workspace`, with the source nested at
    /// `/workspace/<dirname>` — so projects the agent builds by climbing out of
    /// the source dir land on the host (visible + persistent) instead of the
    /// ephemeral container fs. Empty/unset → `<.nemesis8>/workspaces`; `"off"`
    /// disables it (mount only the source, legacy behavior).
    #[serde(default)]
    pub workspace_root: Option<String>,

    /// Active MCP tool filenames
    #[serde(default)]
    pub mcp_tools: Vec<String>,

    /// Per-workspace opt-OUT of the always-on built-in binaries (the
    /// `enabled_by_default` registry servers: nuts-files, shivvr, ask, nemesis8).
    /// A name listed here is NOT wired into this workspace's agents. Empty = all
    /// built-ins on (the default).
    #[serde(default)]
    pub disabled_builtins: Vec<String>,

    /// AI provider CLIs to install when building the Docker image.
    /// Defaults to all built-ins. Remove any you don't need to speed up builds.
    #[serde(default = "default_providers")]
    pub providers: Vec<String>,

    /// Include the latest ffmpeg static build in the Docker image (default: false).
    #[serde(default)]
    pub ffmpeg: bool,

    /// Bake NVIDIA GPU support (CUDA runtime libs + capability env) into the
    /// image (default: false). Equivalent to `n8 build --gpu`.
    #[serde(default)]
    pub gpu: bool,

    /// Include a C/C++ build toolchain in the image so agents can compile native
    /// code (default: false). Equivalent to `n8 build --native`.
    #[serde(default)]
    pub native: bool,

    /// Bake the Rust toolchain (rustup/cargo/rustc) into the image, system-wide
    /// (default: false). Equivalent to `n8 build --rust`. Cargo's registry/git
    /// caches land in the persistent data home, so they survive containers.
    #[serde(default)]
    pub rust: bool,

    /// Install the `glint` terminal-dashboard app into the image (default:
    /// false). Equivalent to `n8 build --glint`. See `apps/glint.toml`.
    #[serde(default)]
    pub glint: bool,

    /// Bake LUME search (code search + TI telemetry) into the image (default:
    /// true). Turn off with `lume = false` or `n8 build --no-lume`.
    #[serde(default = "default_true")]
    pub lume: bool,

    /// Codex CLI version: pinned (e.g. "0.115.0") or "latest"
    #[serde(default)]
    pub codex_cli_version: Option<String>,

    /// Commands to run inside the container before launching the CLI
    #[serde(default)]
    pub setup_commands: Vec<String>,

    /// Environment section (contains both static vars and env_imports)
    #[serde(default)]
    pub env: EnvSection,

    /// Extra host-to-container bind mounts
    #[serde(default)]
    pub mounts: Vec<Mount>,

    /// Ports to publish host→container so servers an agent starts inside the
    /// container are reachable from the host (e.g. a dev server on :3000).
    /// Entries: "3000" (same port both sides) or "8080:80" (host:container).
    /// NOTE: the in-container server must bind 0.0.0.0, not 127.0.0.1.
    #[serde(default)]
    pub ports: Vec<String>,

    /// Session tracking (auto-updated)
    #[serde(default)]
    pub last_session: Option<LastSession>,

    /// Bare LAST_SESSION key at top level (legacy compat)
    #[serde(rename = "LAST_SESSION", default)]
    pub last_session_id_bare: Option<String>,

    /// Remote gateway URL (skip local Docker, delegate to remote nemesis8 serve)
    #[serde(default)]
    pub remote: Option<String>,

    /// Auth token for remote gateway
    #[serde(default)]
    pub remote_token: Option<String>,

    /// Other machines' gateways, shown alongside the local one in the control
    /// room (`[[remotes]]`, normally in the global config). Unlike `remote`,
    /// listing a host here changes no command's target: attach/resume/new on
    /// that host is an explicit pick. See [`RemoteGateway`].
    #[serde(default)]
    pub remotes: Vec<RemoteGateway>,

    /// Whether agent-launching commands should auto-start the local gateway
    /// daemon when it is not already listening. `None` means ask once and
    /// persist the answer in the home config.
    #[serde(default)]
    pub gateway_auto_start: Option<bool>,

    /// Export published model reasoning summaries into project-local transcripts
    /// (`.nemesis8/sessions/**`). `None` (default) treats summaries as enabled (`true`).
    #[serde(default)]
    pub export_reasoning_summaries: Option<bool>,

    /// Integrations — auto-connect to running services
    #[serde(default)]
    pub integrations: Integrations,

    /// Control-plane role + topology (hierarchical fleet). Absent = standalone.
    #[serde(default)]
    pub control_plane: Option<ControlPlane>,

    /// Charon consumer-proxy sidecar (opt-in). When `enabled`, headless agent
    /// runs come up on a per-session *internal* network alongside a `charon
    /// consumer` proxy and are scoped to reach only it (no other egress). The
    /// proxy reaches the always-on relay VM via CHARON_GATEWAY. See
    /// `../charon/spec/07-consumer-nemesis8.md`. Absent/disabled = no change.
    #[serde(default)]
    pub charon: Option<CharonConfig>,

    /// Automatic low-disk cleanup of stale `nemesis8` containers and dangling
    /// images (`[cleanup]`). Sessions in `~/.nemesis8/home` are preserved and
    /// remain resumable via `n8 resume`.
    #[serde(default)]
    pub cleanup: CleanupConfig,
}

/// `[cleanup]` block — controls automatic low-space cleanup and defaults for
/// `n8 cleanup` and the TUI Storage & Cleanup panel.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct CleanupConfig {
    /// Automatically clean stale `nemesis8` containers + dangling/unused images
    /// and build cache when free space on the Docker/Podman or data-home drive
    /// drops below `min_free_gb`. Default: true.
    #[serde(default = "default_cleanup_auto")]
    pub auto: bool,

    /// Free disk space threshold in GiB below which automatic cleanup triggers.
    /// Default: 50 GiB.
    #[serde(default = "default_cleanup_min_free_gb")]
    pub min_free_gb: u64,

    /// Remove stopped `nemesis8` containers older than this many hours.
    /// Default: 24 hours.
    #[serde(default = "default_cleanup_stopped_max_age_hours")]
    pub stopped_max_age_hours: u64,

    /// Remove running `nemesis8` containers whose start time AND last log
    /// output are older than this many hours when low-space cleanup (or
    /// `n8 cleanup --include-idle`) runs. Default: 72 hours (3 days).
    #[serde(default = "default_cleanup_idle_max_age_hours")]
    pub idle_max_age_hours: u64,

    /// Prune dangling untagged Docker/Podman images after removing stale
    /// containers. Default: true.
    #[serde(default = "default_cleanup_prune_images")]
    pub prune_images: bool,

    /// Also prune unused (non-dangling) images older than this many hours when
    /// low-space auto-cleanup or `--include-idle` runs (`0` = dangling only).
    /// Default: 72 hours (3 days).
    #[serde(default = "default_cleanup_unused_image_max_age_hours")]
    pub unused_image_max_age_hours: u64,

    /// Prune unused container build cache older than `unused_image_max_age_hours`
    /// (or all unused build cache if `0`) during cleanup. Default: true.
    #[serde(default = "default_cleanup_prune_build_cache")]
    pub prune_build_cache: bool,
}

fn default_cleanup_auto() -> bool {
    true
}

fn default_cleanup_min_free_gb() -> u64 {
    50
}

fn default_cleanup_stopped_max_age_hours() -> u64 {
    24
}

fn default_cleanup_idle_max_age_hours() -> u64 {
    72
}

fn default_cleanup_prune_images() -> bool {
    true
}

fn default_cleanup_unused_image_max_age_hours() -> u64 {
    72
}

fn default_cleanup_prune_build_cache() -> bool {
    true
}

impl Default for CleanupConfig {
    fn default() -> Self {
        Self {
            auto: default_cleanup_auto(),
            min_free_gb: default_cleanup_min_free_gb(),
            stopped_max_age_hours: default_cleanup_stopped_max_age_hours(),
            idle_max_age_hours: default_cleanup_idle_max_age_hours(),
            prune_images: default_cleanup_prune_images(),
            unused_image_max_age_hours: default_cleanup_unused_image_max_age_hours(),
            prune_build_cache: default_cleanup_prune_build_cache(),
        }
    }
}

/// `[charon]` block — the consumer-proxy sidecar. Spawned per session on a
/// dedicated internal bridge network; the agent reaches it at
/// `http://<alias>:<port>/v1` and nothing else. The sidecar (not the agent)
/// reaches the charon relay over `CHARON_GATEWAY`.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CharonConfig {
    /// Opt-in. Default false — a bare/absent block is a no-op.
    #[serde(default)]
    pub enabled: bool,

    /// Sidecar image — the published `charon` client image (referenced, never
    /// built; installer at charon.nuts.services/install.sh).
    #[serde(default = "charon_default_image")]
    pub image: String,

    /// Command run in the sidecar. Default `["charon", "consumer"]`.
    #[serde(default = "charon_default_command")]
    pub command: Vec<String>,

    /// Always-on charon relay the client connects to. Default
    /// `wss://gateway.nuts.services/ws` (the relay moved off Cloud Run to a VM
    /// that can hold the long-lived WS). Injected as `CHARON_GATEWAY`.
    #[serde(default = "charon_default_gateway")]
    pub gateway: String,

    /// Port the proxy listens on inside the session network. Default 8088.
    #[serde(default = "charon_default_port")]
    pub port: u16,

    /// Network alias the agent uses to address the proxy. Default
    /// `charon-proxy` → `http://charon-proxy:8088/v1`.
    #[serde(default = "charon_default_alias")]
    pub alias: String,

    /// Host→sidecar bind mounts for the consumer's secrets (NUTS token, wallet,
    /// pins). These never touch the agent container — only the sidecar.
    #[serde(default)]
    pub mounts: Vec<Mount>,

    /// Environment passed to the sidecar (secrets/config). Applied last, so it
    /// overrides the defaults (e.g. a custom CHARON_GATEWAY).
    #[serde(default)]
    pub env: HashMap<String, String>,
}

fn charon_default_image() -> String {
    "deepbluedynamics/charon".to_string()
}

fn charon_default_command() -> Vec<String> {
    vec!["charon".to_string(), "consumer".to_string()]
}

fn charon_default_gateway() -> String {
    "wss://gateway.nuts.services/ws".to_string()
}

fn charon_default_port() -> u16 {
    8088
}

fn charon_default_alias() -> String {
    "charon-proxy".to_string()
}

impl CharonConfig {
    /// `http://<alias>:<port>/v1` — the OpenAI base URL the agent should use.
    pub fn endpoint(&self) -> String {
        format!("http://{}:{}/v1", self.alias, self.port)
    }
}

/// Hierarchical control-plane configuration.
///
/// - `role = "controller"` (default if section present): this daemon holds the
///   fleet registry; workers register up to it.
/// - `role = "worker"`: this daemon manages local agents and pushes them up to
///   `controller_url`.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ControlPlane {
    /// "controller" or "worker".
    #[serde(default = "default_role")]
    pub role: String,

    /// For workers: the controller's base URL (e.g. http://workstation:9801).
    #[serde(default)]
    pub controller_url: Option<String>,

    /// Stable host id. Defaults to the machine hostname when omitted.
    #[serde(default)]
    pub host_id: Option<String>,
}

fn default_role() -> String {
    "controller".to_string()
}

/// Another machine's n8 gateway (`n8 serve` there, reachable over the LAN).
///
/// ```toml
/// [[remotes]]
/// name = "nemesis"
/// url = "http://nemesis.local:9801"
/// # token_env = "NEMESIS8_TOKEN_NEMESIS"   # default: derived from the name
/// ```
///
/// The bearer comes from `token` inline, else from the env var named by
/// `token_env` (keychain first, then the process environment), so the global
/// config can stay free of secrets: `n8 remotes add` stores the token in the
/// keychain under that name.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct RemoteGateway {
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
}

impl RemoteGateway {
    /// The env var / keychain name holding this host's token when none is
    /// given: `NEMESIS8_TOKEN_<NAME>` with the name upper-cased and anything
    /// outside `[A-Z0-9]` turned into `_`.
    pub fn default_token_env(name: &str) -> String {
        let tail: String = name
            .trim()
            .to_uppercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        format!("NEMESIS8_TOKEN_{tail}")
    }

    /// The env var / keychain name this host's token lives under.
    pub fn token_env_name(&self) -> String {
        self.token_env
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| Self::default_token_env(&self.name))
    }

    /// The bearer for this host: inline `token`, else the keychain, else the
    /// process environment, under [`Self::token_env_name`]. `None` means the
    /// gateway is reached without auth (fine for an open gateway, 401 otherwise).
    pub fn resolve_token(&self) -> Option<String> {
        if let Some(t) = self.token.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            return Some(t.to_string());
        }
        let name = self.token_env_name();
        crate::secrets::get(&name)
            .ok()
            .flatten()
            .or_else(|| std::env::var(&name).ok())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    }

    /// Base URL without a trailing slash.
    pub fn base_url(&self) -> String {
        self.url.trim().trim_end_matches('/').to_string()
    }
}

/// Auto-discovery integrations
#[derive(Debug, Default, Deserialize, Serialize, Clone)]
pub struct Integrations {
    /// Auto-connect to Hyperia if running (checks port 9800)
    #[serde(default)]
    pub hyperia: Option<bool>,

    /// Ferricula URL to auto-connect
    #[serde(default)]
    pub ferricula: Option<String>,

    /// Discover Ferricula identity containers (Docker label
    /// `ferricula.identity`) at launch and keep an MCP server definition for
    /// each. Default on; `false` turns it off. See `src/ferricula.rs`.
    #[serde(default)]
    pub ferricula_discovery: Option<bool>,

    /// Give every discovered identity to every agent. Default off: an
    /// identity is only given to a workspace that lists its name in
    /// `mcp_tools` (its bearer may carry real power over the identity).
    #[serde(default)]
    pub ferricula_auto_enable: Option<bool>,
}

/// The [env] section: static key=value vars plus env_imports list
#[derive(Debug, Default, Deserialize, Serialize, Clone)]
pub struct EnvSection {
    /// Host env var names to import into the container
    #[serde(default)]
    pub env_imports: Vec<String>,

    /// Static environment variables (all other keys in [env])
    #[serde(flatten)]
    pub vars: HashMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Mount {
    pub host: String,
    pub container: String,
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct LastSession {
    pub last_session_id: Option<String>,
    pub last_session_file: Option<String>,
    pub last_session_updated: Option<String>,
    pub last_session_when: Option<String>,
}

fn default_mount_mode() -> String {
    "root".to_string()
}

fn default_true() -> bool {
    true
}

fn default_providers() -> Vec<String> {
    // Every builtin provider TOML — adding a provider file adds it to the
    // default image build with no code change.
    crate::provider_registry::ProviderRegistry::builtin_names()
}

/// Persisted image-build layer & provider preferences stored globally in
/// `~/.nemesis8/config.toml`. Rebuild cache flags stay ephemeral on
/// [`BuildRunRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildPrefs {
    pub lume: bool,
    pub native: bool,
    pub rust: bool,
    pub gpu: bool,
    pub ffmpeg: bool,
    pub glint: bool,
    pub providers: Vec<String>,
}

impl BuildPrefs {
    /// First-run defaults before any global build preferences have been saved.
    pub fn default_first_run() -> Self {
        Self {
            lume: true,
            native: true,
            rust: false,
            gpu: false,
            ffmpeg: false,
            glint: false,
            providers: crate::provider_registry::ProviderRegistry::builtin_names(),
        }
    }

    /// Sort + deduplicate `providers`, and resolve mutual exclusion between
    /// `opencode` (1.x) and `opencode2` (2.x) by keeping `opencode`. Returns
    /// `true` if `opencode2` was removed due to conflict.
    pub fn sanitize(&mut self) -> bool {
        self.providers.sort();
        self.providers.dedup();
        let has_oc1 = self.providers.iter().any(|p| p == "opencode");
        let has_oc2 = self.providers.iter().any(|p| p == "opencode2");
        if has_oc1 && has_oc2 {
            self.providers.retain(|p| p != "opencode2");
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildPrefsLoadInfo {
    pub from_global: bool,
    pub seeded_from_workspace: bool,
    pub sanitized_opencode_conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildRunRequest {
    pub prefs: BuildPrefs,
    pub update_providers: bool,
    pub no_cache: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: Provider::default(),
            workspace_mount_mode: "root".to_string(),
            workspace_root: None,
            mcp_tools: Vec::new(),
            disabled_builtins: Vec::new(),
            providers: default_providers(),
            ffmpeg: false,
            gpu: false,
            native: false,
            rust: false,
            codex_cli_version: None,
            setup_commands: Vec::new(),
            env: EnvSection::default(),
            mounts: Vec::new(),
            ports: Vec::new(),
            last_session: None,
            last_session_id_bare: None,
            remote: None,
            remote_token: None,
            remotes: Vec::new(),
            gateway_auto_start: None,
            export_reasoning_summaries: None,
            integrations: Integrations::default(),
            control_plane: None,
            charon: None,
            cleanup: CleanupConfig::default(),
            glint: false,
            lume: true,
        }
    }
}

impl Config {
    /// Load config from a .nemesis8.toml file
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("reading config from {}", path.display()))?;
        let config: Config =
            toml::from_str(&content).with_context(|| "parsing .nemesis8.toml")?;
        Ok(config)
    }

    /// Load config or return defaults if file doesn't exist
    pub fn load_or_default(path: &Path) -> Self {
        match Self::load(path) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("config load failed (using defaults): {e}");
                Self::default()
            }
        }
    }

    /// (session_dir, provider_name) pairs expanded from every provider's
    /// declared session_dirs — lets callers (gateway fleet/session views)
    /// annotate which provider owns a given session file.
    pub fn dir_to_provider_map(&self) -> Vec<(String, String)> {
        let data_home = crate::paths::data_home();
        let registry = crate::provider_registry::ProviderRegistry::load();
        let mut out = Vec::new();
        for def in registry.all() {
            let dirs = crate::session::expand_session_dirs(
                &data_home,
                &def.provider.hooks.session_dirs,
            );
            for d in dirs {
                out.push((d, def.provider.name.clone()));
            }
        }
        out
    }

    /// Load the EFFECTIVE config: the home base (`~/.nemesis8.toml`) overlaid with
    /// the workspace's local config (`<workspace>/.nemesis8.toml`). Local wins —
    /// its `mcp_tools` (and any scalar/array) REPLACE home's; nested tables
    /// ([env], [integrations]) deep-merge with local keys winning. Either layer
    /// may be absent → that layer is just skipped; neither → defaults. This is the
    /// READ path (what a session runs with); writes always target the local file.
    pub fn load_layered(workspace: &Path) -> Self {
        use toml::value::{Table, Value};

        fn read_table(p: &Path) -> Option<Table> {
            std::fs::read_to_string(p)
                .ok()
                .and_then(|s| toml::from_str::<Value>(&s).ok())
                .and_then(|v| match v {
                    Value::Table(t) => Some(t),
                    _ => None,
                })
        }
        // Deep-merge `over` onto `base`: tables recurse, everything else (incl.
        // arrays like mcp_tools) is replaced by the local value.
        fn merge(base: &mut Table, over: Table) {
            for (k, v) in over {
                match (base.get_mut(&k), v) {
                    (Some(Value::Table(bt)), Value::Table(ot)) => merge(bt, ot.clone()),
                    (_, v) => {
                        base.insert(k, v);
                    }
                }
            }
        }

        // Global layer: ~/.nemesis8/config.toml (preferred), falling back to the
        // legacy ~/.nemesis8.toml. One-time, NON-destructive copy migrates the
        // legacy file into the new location so global config leaves the bare home
        // dir (the legacy file is left in place — nothing is lost).
        let global = crate::paths::global_config_path();
        let legacy = crate::paths::legacy_global_config_path();
        if !global.is_file() && legacy.is_file() {
            if let Some(parent) = global.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::copy(&legacy, &global).is_ok() {
                eprintln!(
                    "[nemesis8] migrated global config -> {} (you can delete {})",
                    global.display(),
                    legacy.display()
                );
            }
        }
        let local = workspace.join(".nemesis8.toml");
        let mut merged = read_table(&global)
            .or_else(|| read_table(&legacy))
            .unwrap_or_default();
        // The global config (config.toml) and a local (.nemesis8.toml) are always
        // distinct files, so the local layer always merges on top (local wins).
        if let Some(lt) = read_table(&local) {
            merge(&mut merged, lt);
        }
        Self::hoist_misplaced_env_imports(&mut merged);
        Value::Table(merged).try_into().unwrap_or_default()
    }

    /// `env_imports` belongs under `[env]` (it parses as `env.env_imports`). A
    /// top-level `env_imports = [...]` — a common mistake — is an unknown field
    /// that serde silently drops, so the host-var import vanishes with no error
    /// (the exact footgun that made a wired secret never reach the container).
    /// Hoist a misplaced top-level key into `[env]` and warn, so the file still
    /// works while the user learns where it goes. A correctly-placed
    /// `[env].env_imports` always wins.
    fn hoist_misplaced_env_imports(merged: &mut toml::value::Table) {
        use toml::value::{Table, Value};
        let Some(top) = merged.remove("env_imports") else {
            return;
        };
        eprintln!(
            "[nemesis8] warning: `env_imports` at the top level of .nemesis8.toml belongs \
             under [env]; hoisting it for this run. Move it beneath an [env] table to silence this."
        );
        let env_tbl = merged
            .entry("env")
            .or_insert_with(|| Value::Table(Table::new()));
        if let Value::Table(et) = env_tbl {
            // Don't clobber a correctly-placed [env].env_imports.
            et.entry("env_imports").or_insert(top);
        }
    }

    /// Find the config file, searching upward from the given directory
    pub fn find(start: &Path) -> Option<PathBuf> {
        let home = dirs::home_dir();
        let mut dir = start.to_path_buf();
        loop {
            let candidate = dir.join(".nemesis8.toml");
            // Skip a `.nemesis8.toml` sitting directly in $HOME UNLESS we started
            // there. Otherwise any dir under home (e.g. ~/Code/foo) walks up and
            // grabs the personal stray in $HOME — the "home-root leak" that made
            // archive/reset and tool edits target the wrong file. A real project
            // config (in a non-home ancestor) is still found.
            let is_home_stray = home.as_deref() == Some(dir.as_path()) && dir != start;
            if candidate.is_file() && !is_home_stray {
                return Some(candidate);
            }
            // Don't walk above $HOME.
            if home.as_deref() == Some(dir.as_path()) {
                break;
            }
            if !dir.pop() {
                break;
            }
        }
        None
    }

    /// Resolve the effective last session ID
    pub fn last_session_id(&self) -> Option<&str> {
        self.last_session
            .as_ref()
            .and_then(|s| s.last_session_id.as_deref())
            .or(self.last_session_id_bare.as_deref())
    }

    /// Build the full environment map for a container run.
    /// Merges static env, imported host vars, and overrides.
    pub fn container_env(&self) -> Vec<String> {
        let mut env_vec: Vec<String> = Vec::new();

        // Static env from [env] table
        for (k, v) in &self.env.vars {
            env_vec.push(format!("{k}={v}"));
        }

        // Import host env vars. Resolve each name keychain-first (encrypted at
        // rest via `n8 secrets set <NAME>`), then an ambient host env var — so a
        // secret stored in the OS keychain is forwarded with no plaintext on disk
        // and no `setx`. A name in neither can't be forwarded — warn instead of
        // silently dropping it, so a missing DISCORD_BOT_TOKEN (etc.) is visible
        // at launch rather than a mystery failure inside the agent. Host-side
        // only: container_env is built by the launcher/gateway, never in-container.
        for key in &self.env.env_imports {
            let val = crate::secrets::get(key)
                .ok()
                .flatten()
                .or_else(|| std::env::var(key).ok());
            match val {
                Some(v) => env_vec.push(format!("{key}={v}")),
                None => eprintln!(
                    "[nemesis8] warning: env_imports lists `{key}` but it is set neither in the \
                     keychain nor this environment — not forwarded to the container. Store it with \
                     `n8 secrets set {key}` (or set it in the environment) and relaunch."
                ),
            }
        }

        env_vec
    }

    /// Build Docker build args for the provider install script.
    pub fn docker_build_args(&self) -> std::collections::HashMap<String, String> {
        let mut args = std::collections::HashMap::new();
        args.insert("INSTALL_PROVIDERS".to_string(), self.providers.join(","));
        args.insert(
            "INCLUDE_FFMPEG".to_string(),
            if self.ffmpeg { "true" } else { "false" }.to_string(),
        );
        args.insert(
            "INCLUDE_GPU".to_string(),
            if self.gpu { "true" } else { "false" }.to_string(),
        );
        args.insert(
            "INCLUDE_NATIVE".to_string(),
            if self.native { "true" } else { "false" }.to_string(),
        );
        args.insert(
            "INCLUDE_GLINT".to_string(),
            if self.glint { "true" } else { "false" }.to_string(),
        );
        args.insert(
            "INCLUDE_LUME".to_string(),
            if self.lume { "true" } else { "false" }.to_string(),
        );
        args
    }

    pub fn docker_build_args_with_flags(
        &self,
        ffmpeg: bool,
        gpu: bool,
        native: bool,
        rust: bool,
        glint: bool,
        lume: bool,
    ) -> std::collections::HashMap<String, String> {
        let mut args = self.docker_build_args();
        // The build-time flags (CLI flag or the interactive picker checkbox) are
        // AUTHORITATIVE — they replace the config defaults rather than OR-ing with
        // them. An earlier version only forced `true`, so an unchecked box couldn't
        // turn OFF a `.nemesis8.toml` value (e.g. ffmpeg = true): the config leaked
        // through and ffmpeg installed despite the box being clear. Set each layer
        // explicitly so unchecked = false, no matter what the config says.
        args.insert(
            "INCLUDE_FFMPEG".to_string(),
            if ffmpeg { "true" } else { "false" }.to_string(),
        );
        args.insert(
            "INCLUDE_GPU".to_string(),
            if gpu { "true" } else { "false" }.to_string(),
        );
        args.insert(
            "INCLUDE_NATIVE".to_string(),
            if native { "true" } else { "false" }.to_string(),
        );
        args.insert(
            "INCLUDE_RUST".to_string(),
            if rust { "true" } else { "false" }.to_string(),
        );
        args.insert(
            "INCLUDE_GLINT".to_string(),
            if glint { "true" } else { "false" }.to_string(),
        );
        args.insert(
            "INCLUDE_LUME".to_string(),
            if lume { "true" } else { "false" }.to_string(),
        );
        args
    }

    /// The default `.nemesis8.toml` scaffold — used by `n8 init` and the control
    /// room's Config → Init/Reset. Curated `mcp_tools` (only tools the current
    /// image ships); deliberately NOT the retired gnosis-*/ask.py set.
    pub fn scaffold_template(dir_name: &str, mcp_tools: &[String]) -> String {
        // Render the tool list from the SEED (the current/effective selection) —
        // never a hardcoded set. Empty seed → `mcp_tools = []` (binaries only).
        let tools_block = if mcp_tools.is_empty() {
            "mcp_tools = []".to_string()
        } else {
            let mut s = String::from("mcp_tools = [\n");
            for t in mcp_tools {
                s.push_str(&format!("    {t:?},\n"));
            }
            s.push(']');
            s
        };
        format!(
            r#"# nemesis8 config for: {dir_name}

# MCP tools (Python tools + registry servers like blender) to enable for this
# workspace. Built-in binary servers are ALWAYS on, no entry needed: nuts-files
# (files), shivvr (embeddings), ask (second opinion), nemesis8 (gateway). They're
# data-driven now (mcp-servers/*.toml). An empty list means ONLY those binaries —
# it does NOT load everything. Seeded from your selection; adjust with the tools
# picker (press `t`).
{tools_block}

# Turn an always-on built-in OFF for this workspace:
# disabled_builtins = ["ask"]

# Global defaults shared across workspaces live in ~/.nemesis8/config.toml
# (this file's keys override them). Per-workspace gateway auto-start prompt;
# remember the choice (set true/false to skip):
# gateway_auto_start = true

[env]
# env_imports = ["SERPAPI_API_KEY"]
HYPERIA_URL = "http://host.docker.internal:9800"

[integrations]
hyperia = true
# ferricula = "http://nemesis:8764"
# Ferricula identity containers (label ferricula.identity) are discovered at
# launch and offered as MCP servers; a workspace opts in by listing the
# identity's name in mcp_tools (e.g. "steve"). Set false to turn discovery
# off, or ferricula_auto_enable = true to give every identity to every agent.
# ferricula_discovery = true
# ferricula_auto_enable = false

# Other machines running `n8 serve` show up in the control room next to this
# one (attach, resume, new session there). Add with
# `n8 remotes add <name> <url>`; the token goes to the keychain, not here.
# [[remotes]]
# name = "nemesis"
# url = "http://nemesis.local:9801"

# [[mounts]]
# host = "C:/Users/you/data"
# container = "/workspace/data"
"#
        )
    }

    /// Resolve the per-session workspace-root base dir, or None when disabled.
    /// `"off"`/empty → None; an explicit path → that path; unset → the n8 config
    /// root's `workspaces/` (sibling of the HOME volume, so it isn't double-
    /// mounted through `/opt/nemesis8`).
    pub fn workspace_root_base(&self) -> Option<PathBuf> {
        match self.workspace_root.as_deref() {
            Some("off") | Some("") => None,
            Some(p) => Some(PathBuf::from(p)),
            None => crate::paths::data_home()
                .parent()
                .map(|p| p.join("workspaces"))
                .or_else(|| dirs::home_dir().map(|h| h.join(".nemesis8").join("workspaces"))),
        }
    }

    /// Build Docker bind mounts from the mounts config.
    /// Skips entries whose host path does not exist on this machine so that
    /// Windows paths in a shared config don't crash Linux runs (and vice versa).
    pub fn docker_binds(&self) -> Vec<String> {
        self.mounts
            .iter()
            .filter(|m| {
                let exists = std::path::Path::new(&m.host).exists();
                if !exists {
                    eprintln!(
                        "[nemesis8] skipping mount '{}' — host path not found on this machine",
                        m.host
                    );
                }
                exists
            })
            .map(|m| {
                let mode = m.mode.as_deref().unwrap_or("rw");
                format!("{}:{}:{}", m.host, m.container, mode)
            })
            .collect()
    }

    /// Update the last_session tracking in the TOML file
    pub fn update_last_session(path: &Path, session_id: &str) -> Result<()> {
        let content = std::fs::read_to_string(path).unwrap_or_default();
        let mut doc = content
            .parse::<toml_edit::DocumentMut>()
            .with_context(|| "parsing TOML for update")?;

        doc["LAST_SESSION"] = toml_edit::value(session_id);

        let table = doc["last_session"]
            .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
            .as_table_mut()
            .context("last_session must be a table")?;

        table["last_session_id"] = toml_edit::value(session_id);
        table["last_session_updated"] =
            toml_edit::value(chrono::Utc::now().to_rfc3339());
        table["last_session_when"] = toml_edit::value("exit");

        std::fs::write(path, doc.to_string())
            .with_context(|| "writing updated config")?;

        Ok(())
    }

    /// Every other-machine gateway this config knows: the `[[remotes]]` list,
    /// plus the single `remote` (when set) as a host named after its URL's
    /// host part, unless the list already has that URL. Names are unique
    /// (first wins).
    pub fn remote_hosts(&self) -> Vec<RemoteGateway> {
        let mut out: Vec<RemoteGateway> = Vec::new();
        for r in &self.remotes {
            let name = r.name.trim();
            let url = r.url.trim();
            if name.is_empty() || url.is_empty() {
                continue;
            }
            if out.iter().any(|o| o.name == name) {
                continue;
            }
            out.push(RemoteGateway {
                name: name.to_string(),
                url: url.trim_end_matches('/').to_string(),
                token: r.token.clone(),
                token_env: r.token_env.clone(),
            });
        }
        if let Some(url) = self.remote.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
            let url = url.trim_end_matches('/');
            if !out.iter().any(|o| o.url == url) {
                let host = url
                    .split("://")
                    .nth(1)
                    .unwrap_or(url)
                    .split('/')
                    .next()
                    .unwrap_or(url)
                    .split(':')
                    .next()
                    .unwrap_or(url)
                    .to_string();
                let mut name = if host.is_empty() { "remote".to_string() } else { host };
                while out.iter().any(|o| o.name == name) {
                    name.push('\'');
                }
                out.push(RemoteGateway {
                    name,
                    url: url.to_string(),
                    token: self.remote_token.clone(),
                    token_env: None,
                });
            }
        }
        out
    }

    /// Add or replace a `[[remotes]]` entry in the global config. The token is
    /// never written here; it goes to the keychain under `token_env`.
    pub fn write_remote_home(remote: &RemoteGateway) -> Result<()> {
        let path = crate::paths::global_config_path();
        Self::write_remote_at(&path, remote)
    }

    /// [`Self::write_remote_home`] against an explicit file (tests).
    pub fn write_remote_at(path: &Path, remote: &RemoteGateway) -> Result<()> {
        use toml_edit::{ArrayOfTables, Item, Table};
        let content = std::fs::read_to_string(path).unwrap_or_default();
        let mut doc = content
            .parse::<toml_edit::DocumentMut>()
            .with_context(|| format!("parsing {}", path.display()))?;
        let mut entry = Table::new();
        entry["name"] = toml_edit::value(remote.name.trim());
        entry["url"] = toml_edit::value(remote.url.trim().trim_end_matches('/'));
        if let Some(env) = remote.token_env.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            entry["token_env"] = toml_edit::value(env);
        }
        if let Some(tok) = remote.token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            entry["token"] = toml_edit::value(tok);
        }
        let existing = doc
            .get("remotes")
            .and_then(Item::as_array_of_tables)
            .cloned()
            .unwrap_or_default();
        let mut arr = ArrayOfTables::new();
        let mut replaced = false;
        for t in existing.iter() {
            if t.get("name").and_then(Item::as_str) == Some(remote.name.trim()) {
                arr.push(entry.clone());
                replaced = true;
            } else {
                arr.push(t.clone());
            }
        }
        if !replaced {
            arr.push(entry);
        }
        doc["remotes"] = Item::ArrayOfTables(arr);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(path, doc.to_string())
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    /// Remove a `[[remotes]]` entry by name from the global config. `Ok(false)`
    /// when no such entry existed.
    pub fn remove_remote_home(name: &str) -> Result<bool> {
        let path = crate::paths::global_config_path();
        Self::remove_remote_at(&path, name)
    }

    /// [`Self::remove_remote_home`] against an explicit file (tests).
    pub fn remove_remote_at(path: &Path, name: &str) -> Result<bool> {
        use toml_edit::{ArrayOfTables, Item};
        let content = std::fs::read_to_string(path).unwrap_or_default();
        let mut doc = content
            .parse::<toml_edit::DocumentMut>()
            .with_context(|| format!("parsing {}", path.display()))?;
        let Some(existing) = doc.get("remotes").and_then(Item::as_array_of_tables).cloned() else {
            return Ok(false);
        };
        let mut arr = ArrayOfTables::new();
        let mut removed = false;
        for t in existing.iter() {
            if t.get("name").and_then(Item::as_str) == Some(name.trim()) {
                removed = true;
            } else {
                arr.push(t.clone());
            }
        }
        if !removed {
            return Ok(false);
        }
        if arr.is_empty() {
            doc.remove("remotes");
        } else {
            doc["remotes"] = Item::ArrayOfTables(arr);
        }
        std::fs::write(path, doc.to_string())
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(true)
    }

    /// Persist the remembered gateway auto-start preference in the home config.
    /// This is intentionally global: it controls host daemon behavior, not a
    /// project-specific agent setting.
    pub fn write_gateway_auto_start_home(value: bool) -> Result<()> {
        let path = crate::paths::global_config_path();
        let content = std::fs::read_to_string(&path).unwrap_or_default();
        let mut doc = content
            .parse::<toml_edit::DocumentMut>()
            .with_context(|| format!("parsing {}", path.display()))?;
        doc["gateway_auto_start"] = toml_edit::value(value);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(&path, doc.to_string())
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    /// Load global image-build preferences (`~/.nemesis8/config.toml`, falling
    /// back to `~/.nemesis8.toml` when the new file doesn't exist yet), with a
    /// one-time migration seed from `<workspace>/.nemesis8.toml` if the global
    /// file has no build keys yet.
    pub fn load_build_prefs(workspace: Option<&Path>) -> (BuildPrefs, BuildPrefsLoadInfo) {
        let global = crate::paths::global_config_path();
        let legacy = crate::paths::legacy_global_config_path();
        let effective_global = if global.is_file() {
            global
        } else if legacy.is_file() {
            legacy
        } else {
            global
        };
        let local = workspace
            .map(|w| w.join(".nemesis8.toml"))
            .filter(|lp| lp != &effective_global);
        Self::load_build_prefs_from(&effective_global, local.as_deref())
    }

    /// Testable core of [`Self::load_build_prefs`] against explicit paths.
    pub fn load_build_prefs_from(
        global_path: &Path,
        local_path: Option<&Path>,
    ) -> (BuildPrefs, BuildPrefsLoadInfo) {
        use toml::value::{Table, Value};

        const BUILD_KEYS: &[&str] = &[
            "lume",
            "native",
            "rust",
            "gpu",
            "ffmpeg",
            "glint",
            "providers",
        ];

        fn read_table(p: &Path) -> Option<Table> {
            std::fs::read_to_string(p)
                .ok()
                .and_then(|s| toml::from_str::<Value>(&s).ok())
                .and_then(|v| match v {
                    Value::Table(t) => Some(t),
                    _ => None,
                })
        }

        fn has_any_build_key(t: &Table) -> bool {
            BUILD_KEYS.iter().any(|k| t.contains_key(*k))
        }

        fn overlay_build_keys(prefs: &mut BuildPrefs, t: &Table) {
            if let Some(v) = t.get("lume").and_then(Value::as_bool) {
                prefs.lume = v;
            }
            if let Some(v) = t.get("native").and_then(Value::as_bool) {
                prefs.native = v;
            }
            if let Some(v) = t.get("rust").and_then(Value::as_bool) {
                prefs.rust = v;
            }
            if let Some(v) = t.get("gpu").and_then(Value::as_bool) {
                prefs.gpu = v;
            }
            if let Some(v) = t.get("ffmpeg").and_then(Value::as_bool) {
                prefs.ffmpeg = v;
            }
            if let Some(v) = t.get("glint").and_then(Value::as_bool) {
                prefs.glint = v;
            }
            if let Some(arr) = t.get("providers").and_then(Value::as_array) {
                prefs.providers = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect();
            }
        }

        let global_tbl = read_table(global_path);
        if let Some(gt) = global_tbl.as_ref().filter(|t| has_any_build_key(t)) {
            let mut prefs = BuildPrefs::default_first_run();
            overlay_build_keys(&mut prefs, gt);
            let sanitized_opencode_conflict = prefs.sanitize();
            return (
                prefs,
                BuildPrefsLoadInfo {
                    from_global: true,
                    seeded_from_workspace: false,
                    sanitized_opencode_conflict,
                },
            );
        }

        let baseline = BuildPrefs::default_first_run();
        let mut prefs = baseline.clone();
        let mut seeded_from_workspace = false;

        if let Some(lt) = local_path.and_then(read_table).filter(|t| has_any_build_key(t)) {
            overlay_build_keys(&mut prefs, &lt);
            let raw_differs = prefs != baseline;
            let sanitized_opencode_conflict = prefs.sanitize();
            if raw_differs || prefs != baseline {
                seeded_from_workspace = true;
            }
            return (
                prefs,
                BuildPrefsLoadInfo {
                    from_global: false,
                    seeded_from_workspace,
                    sanitized_opencode_conflict,
                },
            );
        }

        let sanitized_opencode_conflict = prefs.sanitize();
        (
            prefs,
            BuildPrefsLoadInfo {
                from_global: false,
                seeded_from_workspace,
                sanitized_opencode_conflict,
            },
        )
    }

    /// Persist image-build preferences into `~/.nemesis8/config.toml` (copying
    /// `~/.nemesis8.toml` forward first if the new file doesn't exist yet).
    pub fn save_build_prefs(prefs: &BuildPrefs) -> Result<()> {
        let global = crate::paths::global_config_path();
        let legacy = crate::paths::legacy_global_config_path();
        if !global.is_file() && legacy.is_file() {
            if let Some(parent) = global.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::copy(&legacy, &global);
        }
        Self::save_build_prefs_to(&global, prefs)
    }

    /// Persist [`BuildPrefs`] into `global_path` via `toml_edit`, preserving all
    /// comments, `[env]`, `[[mounts]]`, `[[remotes]]`, and unrelated keys.
    pub fn save_build_prefs_to(global_path: &Path, prefs: &BuildPrefs) -> Result<()> {
        let mut clean = prefs.clone();
        clean.sanitize();

        let mut doc = if global_path.is_file() {
            let content = std::fs::read_to_string(global_path)
                .with_context(|| format!("reading {}", global_path.display()))?;
            content
                .parse::<toml_edit::DocumentMut>()
                .with_context(|| format!("parsing {}", global_path.display()))?
        } else {
            toml_edit::DocumentMut::new()
        };

        let mut arr = toml_edit::Array::new();
        for p in &clean.providers {
            arr.push(p.as_str());
        }

        doc["lume"] = toml_edit::value(clean.lume);
        doc["native"] = toml_edit::value(clean.native);
        doc["rust"] = toml_edit::value(clean.rust);
        doc["gpu"] = toml_edit::value(clean.gpu);
        doc["ffmpeg"] = toml_edit::value(clean.ffmpeg);
        doc["glint"] = toml_edit::value(clean.glint);
        doc["providers"] = toml_edit::value(arr);

        if let Some(parent) = global_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
        }
        std::fs::write(global_path, doc.to_string())

            .with_context(|| format!("writing {}", global_path.display()))?;
        Ok(())
    }
    /// Load `[cleanup]` settings from `~/.nemesis8/config.toml` (falling back
    /// to `~/.nemesis8.toml` and defaults), optionally overlaid with a
    /// workspace's `.nemesis8.toml`.
    pub fn load_cleanup_config(workspace: Option<&Path>) -> CleanupConfig {
        let global = crate::paths::global_config_path();
        let legacy = crate::paths::legacy_global_config_path();
        let primary = if global.is_file() { global } else { legacy };
        let local = workspace.map(|w| w.join(".nemesis8.toml"));
        Self::load_cleanup_config_from(&primary, local.as_deref())
    }

    /// Testable core of [`Self::load_cleanup_config`].
    pub fn load_cleanup_config_from(
        global_path: &Path,
        local_path: Option<&Path>,
    ) -> CleanupConfig {
        use toml::value::{Table, Value};

        fn read_cleanup_table(p: &Path) -> Option<Table> {
            let text = std::fs::read_to_string(p).ok()?;
            let val: Value = toml::from_str(&text).ok()?;
            val.get("cleanup")?.as_table().cloned()
        }

        let mut merged = read_cleanup_table(global_path).unwrap_or_default();
        if let Some(lt) = local_path.and_then(read_cleanup_table) {
            for (k, v) in lt {
                merged.insert(k, v);
            }
        }
        Value::Table(merged).try_into().unwrap_or_default()
    }

    /// Persist `[cleanup]` settings into `~/.nemesis8/config.toml` (copying
    /// `~/.nemesis8.toml` forward first if the new file doesn't exist yet).
    pub fn save_cleanup_config(cfg: &CleanupConfig) -> Result<()> {
        let global = crate::paths::global_config_path();
        let legacy = crate::paths::legacy_global_config_path();
        if !global.is_file() && legacy.is_file() {
            if let Some(parent) = global.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::copy(&legacy, &global);
        }
        Self::save_cleanup_config_to(&global, cfg)
    }

    /// Persist [`CleanupConfig`] into `global_path`'s `[cleanup]` table via
    /// `toml_edit`, preserving comments, `[env]`, `[[mounts]]`, `[[remotes]]`,
    /// build prefs, and unrelated keys.
    pub fn save_cleanup_config_to(global_path: &Path, cfg: &CleanupConfig) -> Result<()> {
        let mut doc = if global_path.is_file() {
            let content = std::fs::read_to_string(global_path)
                .with_context(|| format!("reading {}", global_path.display()))?;
            content
                .parse::<toml_edit::DocumentMut>()
                .with_context(|| format!("parsing {}", global_path.display()))?
        } else {
            toml_edit::DocumentMut::new()
        };

        if !doc.as_table().get("cleanup").is_some_and(|item| item.is_table()) {
            let mut tbl = toml_edit::Table::new();
            tbl.set_implicit(false);
            doc["cleanup"] = toml_edit::Item::Table(tbl);
        }
        let tbl = doc["cleanup"].as_table_mut().expect("cleanup table");
        tbl["auto"] = toml_edit::value(cfg.auto);
        tbl["min_free_gb"] = toml_edit::value(cfg.min_free_gb as i64);
        tbl["stopped_max_age_hours"] = toml_edit::value(cfg.stopped_max_age_hours as i64);
        tbl["idle_max_age_hours"] = toml_edit::value(cfg.idle_max_age_hours as i64);
        tbl["prune_images"] = toml_edit::value(cfg.prune_images);
        tbl["unused_image_max_age_hours"] =
            toml_edit::value(cfg.unused_image_max_age_hours as i64);
        tbl["prune_build_cache"] = toml_edit::value(cfg.prune_build_cache);

        if let Some(parent) = global_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", global_path.display()))?;
            }
        }
        std::fs::write(global_path, doc.to_string())
            .with_context(|| format!("writing {}", global_path.display()))?;
        Ok(())
    }
}

/// Find `.nemesis8.toml` files that can shadow sessions besides the active
/// workspace one — the classic leak being a stray config in the home root, which
/// every session launched from a home subdir walks up and inherits. Scans cwd's
/// ancestors + the home root + the downloaded project clone, returns existing
/// files (deduped, excluding `active`). Drives Config → Validate / Reset.
pub fn scan_stray_configs(cwd: &Path, active: Option<&Path>) -> Vec<PathBuf> {
    let active_canon = active.and_then(|p| std::fs::canonicalize(p).ok());
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        candidates.push(d.join(".nemesis8.toml"));
        dir = d.parent();
    }
    if let Some(home) = dirs::home_dir() {
        // The legacy bare-home global config is still a real shadow until removed.
        candidates.push(home.join(".nemesis8.toml"));
    }
    // NOTE: ~/.nemesis8/project/.nemesis8.toml is the build-context git clone's own
    // example file — it is never merged into effective config, so it is NOT a stray
    // (it used to be flagged here, which made it look like a 3rd config source).
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for p in candidates {
        if !p.is_file() {
            continue;
        }
        let canon = std::fs::canonicalize(&p).ok();
        if canon.is_some() && canon == active_canon {
            continue;
        }
        let key = canon.unwrap_or_else(|| p.clone());
        if seen.insert(key) {
            out.push(p);
        }
    }
    out
}

/// Read the `mcp_tools` array from a `.nemesis8.toml` without requiring the rest
/// of the config to be valid. Returns an empty vec when the file or key is
/// absent. Used by the control-room tools picker to seed the enabled set for an
/// arbitrary workspace (e.g. the session being resumed), which may not parse
/// into a full `Config`.
pub fn read_mcp_tools(path: &Path) -> Vec<String> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(doc) = content.parse::<toml_edit::DocumentMut>() else {
        return Vec::new();
    };
    doc.get("mcp_tools")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Write the `mcp_tools` array into a `.nemesis8.toml`, preserving the rest of
/// the file (toml_edit). Creates the file (and parent dirs) with the array when
/// absent, so a fresh workspace can enable tools straight from the picker.
pub fn write_mcp_tools(path: &Path, tools: &[String]) -> Result<()> {
    let content = std::fs::read_to_string(path).unwrap_or_default();
    let mut doc = content
        .parse::<toml_edit::DocumentMut>()
        .with_context(|| format!("parsing {} for tool update", path.display()))?;
    let mut arr = toml_edit::Array::new();
    for t in tools {
        arr.push(t.as_str());
    }
    doc["mcp_tools"] = toml_edit::value(arr);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, doc.to_string())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Read the `disabled_builtins` array from a `.nemesis8.toml` (the per-workspace
/// opt-out of always-on built-in servers). Empty when absent/unparseable.
pub fn read_disabled_builtins(path: &Path) -> Vec<String> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(doc) = content.parse::<toml_edit::DocumentMut>() else {
        return Vec::new();
    };
    doc.get("disabled_builtins")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

/// Write the `disabled_builtins` array, preserving the rest of the file. An empty
/// list REMOVES the key (a clean file = nothing disabled).
pub fn write_disabled_builtins(path: &Path, names: &[String]) -> Result<()> {
    let content = std::fs::read_to_string(path).unwrap_or_default();
    let mut doc = content
        .parse::<toml_edit::DocumentMut>()
        .with_context(|| format!("parsing {} for builtins update", path.display()))?;
    if names.is_empty() {
        doc.as_table_mut().remove("disabled_builtins");
    } else {
        let mut arr = toml_edit::Array::new();
        for n in names {
            arr.push(n.as_str());
        }
        doc["disabled_builtins"] = toml_edit::value(arr);
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, doc.to_string())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Generate Gemini settings.json content with MCP tool registrations
fn is_mcp_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

fn url_to_server_name(url: &str) -> String {
    // Use full path so http://x:1/a and http://x:1/b get distinct names.
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .replace('.', "-")
        .replace(':', "-")
        .replace('/', "-")
}

/// Guess the MCP transport from the URL path.
/// Paths ending in `/sse` are SSE; everything else is Streamable HTTP.
fn detect_url_transport(url: &str) -> &'static str {
    let path = url.trim_end_matches('/');
    if path.ends_with("/sse") || path.contains("/sse?") {
        "sse"
    } else {
        "http"
    }
}

/// Env vars forwarded into every spawned MCP server's `env`. Agents (Codex,
/// Gemini, …) sanitize the subprocess environment to ONLY what's declared in the
/// server's config `env`, so a tool like hyperia-mcp otherwise can't see
/// HYPERIA_AGENT_TOKEN/HYPERIA_URL (→ "No identity on this request"). Mirrors the
/// set build_env forwards into the container. We write each var's ACTUAL VALUE
/// (not `${VAR}`): Codex does NOT interpolate `${VAR}` in mcp_servers.env — it
/// passes the literal string, which broke auth. entry.rs runs in-container where
/// these are set, so the value is available; it lands in the per-session config
/// in the HOME volume (container-only, regenerated each launch).
pub const MCP_FORWARD_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "HYPERIA_URL",
    "HYPERIA_AGENT_TOKEN",
    "HYPERIA_PANE",
    "SERPAPI_API_KEY",
    "ELEVENLABS_API_KEY",
    "TRANSCRIPTION_SERVICE_URL",
    "FERRICULA_URL",
    // Bearer for discovered Ferricula identities (src/ferricula.rs); the
    // bridge tool reads it from its own env block.
    "FERRICULA_OPERATOR_TOKEN",
    "MERIDIAN_URL",
    "MERIDIAN_AGENT_TOKEN",
    // The n8gw gateway-control binary (mcp-servers/nemesis8.toml) needs its own
    // container identity to self-resolve + attribute calls, and the gateway
    // endpoint to target the right port. Without AGENT_ID, expose_port can't
    // name itself; without GATEWAY_URL it falls back to a hardcoded :9801. (The
    // gateway AUTH token is forwarded per-server via bearer_token_env, so it
    // stays scoped to that one server's env block rather than every tool's.)
    "NEMESIS8_AGENT_ID",
    "GATEWAY_URL",
];

// ---------------------------------------------------------------------------
// Provider-capability adaptation + config validation. These live in the lib
// (not entry.rs) so `n8 mcp test` exercises the EXACT code the container runs.
// ---------------------------------------------------------------------------

/// Keep exactly ONE Hyperia MCP client in a tool list. Hyperia allows one live
/// MCP session per token, and both the HTTP registry server (`hyperia`) and the
/// stdio shim (`hyperia-mcp.py`) present the container's token — so a config
/// naming both (the hyperia repo's did) makes the second client 409 and die.
/// The shim wins: it re-reads the per-container token file after a rotation
/// and is the only form some providers can use. Returns the list and a note
/// for the entry log when something was dropped.
pub fn dedupe_hyperia_clients(tools: Vec<String>) -> (Vec<String>, Option<String>) {
    let has_shim = tools.iter().any(|t| t == "hyperia-mcp.py" || t == "hyperia-mcp");
    let has_http = tools.iter().any(|t| t == "hyperia");
    if !(has_shim && has_http) {
        return (tools, None);
    }
    let kept: Vec<String> = tools.into_iter().filter(|t| t != "hyperia").collect();
    (
        kept,
        Some(
            "both `hyperia` (HTTP) and `hyperia-mcp.py` (stdio shim) requested; keeping the shim — \
             Hyperia allows one live session per token"
                .to_string(),
        ),
    )
}

/// Adapt a tool list for a provider whose MCP client can't parse HTTP specs
/// (`http_mcp_unsupported`, e.g. antigravity): drop raw `http(s)://` URLs and
/// native-HTTP registry servers — but when a matching stdio shim
/// (`<name>-mcp.py`) exists, SUBSTITUTE it so the capability survives instead
/// of silently vanishing (hyperia → hyperia-mcp.py, meridian → meridian-mcp.py).
/// `shim_exists` abstracts where shims live (container: /opt/mcp-source;
/// host harness: the project MCP/ dir). Returns (adapted tools, human notes).
pub fn adapt_tools_http_unsupported(
    tools: &[String],
    reg: &crate::mcp_registry::McpRegistry,
    shim_exists: &dyn Fn(&str) -> bool,
) -> (Vec<String>, Vec<String>) {
    let mut out: Vec<String> = Vec::new();
    let mut notes = Vec::new();
    let push_unique = |v: &mut Vec<String>, t: String| {
        if !v.contains(&t) {
            v.push(t);
        }
    };
    for t in tools {
        if t.starts_with("http://") || t.starts_with("https://") {
            notes.push(format!("dropped raw HTTP server {t} (no HTTP MCP support here)"));
            continue;
        }
        let base = t.trim_end_matches(".py");
        match reg.get(base) {
            Some(def) if !def.server.is_stdio() => {
                let shim = format!("{base}-mcp.py");
                if shim_exists(&shim) {
                    notes.push(format!(
                        "{t}: HTTP MCP unsupported here — substituting stdio shim {shim}"
                    ));
                    push_unique(&mut out, shim);
                } else {
                    notes.push(format!(
                        "{t}: dropped (HTTP MCP unsupported; no stdio shim {shim} available)"
                    ));
                }
            }
            _ => push_unique(&mut out, t.clone()),
        }
    }
    (out, notes)
}

/// Enabled-by-default registry servers that speak HTTP (e.g. lume) are injected
/// by `effective_server_list` straight into the generated config as native HTTP
/// entries — which a provider whose MCP client can't parse HTTP
/// (`http_mcp_unsupported`, antigravity) then rejects ("no connector can handle
/// spec"). [`adapt_tools_http_unsupported`] only covers the EXPLICIT `mcp_tools`,
/// so the always-on defaults slip past it. This is the default-server
/// counterpart: for such a provider, return the stdio shims to ADD
/// (`<name>-mcp.py` when it exists) and the registry names to DISABLE (so the
/// generator's `effective_server_list` skips the native HTTP entry). The caller
/// merges `shims` into its tool list and `disable` into `disabled_builtins`.
/// A name already in `already_disabled` is skipped (opted out / binary absent).
pub fn default_http_servers_for_stdio_only(
    reg: &crate::mcp_registry::McpRegistry,
    already_disabled: &[String],
    shim_exists: &dyn Fn(&str) -> bool,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut shims = Vec::new();
    let mut disable = Vec::new();
    let mut notes = Vec::new();
    for name in reg.enabled_by_default_names() {
        if already_disabled.iter().any(|d| d == &name) {
            continue; // already opted out (e.g. the binary isn't installed)
        }
        let Some(def) = reg.get(&name) else { continue };
        if def.server.is_stdio() {
            continue; // a stdio default is fine on a stdio-only provider
        }
        // HTTP default on a no-HTTP provider: disable the native entry and
        // substitute its stdio shim when one exists, else it's simply absent.
        disable.push(name.clone());
        let shim = format!("{name}-mcp.py");
        if shim_exists(&shim) {
            notes.push(format!(
                "{name}: HTTP MCP unsupported here — substituting stdio shim {shim}"
            ));
            shims.push(shim);
        } else {
            notes.push(format!(
                "{name}: dropped (HTTP MCP unsupported; no stdio shim {shim} available)"
            ));
        }
    }
    (shims, disable, notes)
}

/// Preserve YAML-owned settings while refreshing n8's MCP table and seeding defaults.
/// Arrays in defaults are additive (e.g. bundled plugin enablement); explicit
/// scalar settings remain user-owned. Invalid input is an error, never an empty reset.
pub fn merge_yaml_provider_config(
    existing: &str,
    generated: &serde_json::Value,
    mcp_key: &str,
    defaults: Option<&serde_json::Value>,
) -> anyhow::Result<String> {
    use serde_json::{Value, json};
    fn seed(dst: &mut Value, defaults: &Value) {
        match (dst, defaults) {
            (Value::Object(dst), Value::Object(src)) => {
                for (key, value) in src {
                    match dst.get_mut(key) {
                        Some(existing) => seed(existing, value),
                        None => { dst.insert(key.clone(), value.clone()); }
                    }
                }
            }
            (Value::Array(dst), Value::Array(src)) => {
                for item in src {
                    if !dst.contains(item) { dst.push(item.clone()); }
                }
            }
            _ => {}
        }
    }
    let mut doc: Value = if existing.trim().is_empty() { json!({}) } else {
        serde_yaml::from_str(existing)?
    };
    if !doc.is_object() {
        anyhow::bail!("provider YAML config must be a mapping");
    }
    if let Some(defaults) = defaults { seed(&mut doc, defaults); }
    if !mcp_key.is_empty() {
        let servers = generated.get(mcp_key)
            .ok_or_else(|| anyhow::anyhow!("generated config is missing {mcp_key}"))?;
        if !servers.is_object() { anyhow::bail!("{mcp_key} must be a mapping"); }
        doc[mcp_key] = servers.clone();
    }
    Ok(serde_yaml::to_string(&doc)?)
}

/// Inject the Hyperia HTTP MCP server into an already-written provider config,
/// in the PROVIDER'S OWN schema (`mcp_http_style`): codex TOML http_headers /
/// claude `type:http,url` / opencode `type:remote,url,enabled` / gemini
/// `httpUrl`. Auth headers come from the `hyperia` registry entry's
/// bearer_token_env when set in the env.
pub fn inject_hyperia_server(
    path: &std::path::Path,
    format: &str,
    mcp_key: &str,
    mcp_http_style: &str,
    url: &str,
) -> anyhow::Result<()> {
    inject_hyperia_server_provider(path, format, mcp_key, mcp_http_style, url, "http_headers", false, None, None)
}

/// As [`inject_hyperia_server`], with the provider's TOML headers-table key and
/// auth emission mode (ConfigDirSpec::mcp_headers_key / mcp_header_env_reference).
/// The key was hardcoded to codex's `http_headers` here from d1d93a9 until
/// 2026-08 — grok reads ONLY `headers`, so its hyperia auth silently never
/// attached (reads worked, writes 401'd with "no Authorization header").
#[allow(clippy::too_many_arguments)]
pub fn inject_hyperia_server_provider(
    path: &std::path::Path,
    format: &str,
    mcp_key: &str,
    mcp_http_style: &str,
    url: &str,
    headers_key: &str,
    header_env_reference: bool,
    // Codex-family (TOML) extras; None for everyone else.
    bearer_env_var: Option<&str>,
    approval_mode: Option<&str>,
) -> anyhow::Result<()> {
    let registry = crate::mcp_registry::McpRegistry::load();
    let headers = registry
        .get("hyperia")
        .map(|def| socket_headers_mode(&def.server, header_env_reference))
        .unwrap_or_default();

    match format {
        "toml" => {
            let raw = std::fs::read_to_string(path)?;
            let mut doc = raw.parse::<toml_edit::DocumentMut>()?;
            let servers = doc[mcp_key]
                .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
                .as_table_mut()
                .ok_or_else(|| anyhow::anyhow!("mcp_servers is not a table"))?;
            let mut entry = toml_edit::Table::new();
            entry["type"] = toml_edit::value("http");
            entry["url"] = toml_edit::value(url);
            let mut hdrs = headers.clone();
            if let Some(env) = bearer_env_var {
                // Codex attaches the bearer from this env var itself; drop the
                // literal Authorization header so the shared config holds no
                // per-pane token (identity-bleed fix).
                entry["bearer_token_env_var"] = toml_edit::value(env);
                hdrs.remove("Authorization");
            }
            if !hdrs.is_empty() {
                let mut h = toml_edit::Table::new();
                h.set_implicit(false);
                for (k, v) in &hdrs {
                    h[k] = toml_edit::value(v.as_str());
                }
                entry[headers_key] = toml_edit::Item::Table(h);
            }
            if let Some(mode) = approval_mode {
                // Danger-mode (approval policy "never") otherwise rejects a
                // server whose tools carry no annotations; approve pass-through.
                entry["default_tools_approval_mode"] = toml_edit::value(mode);
            }
            servers.insert("hyperia", toml_edit::Item::Table(entry));
            std::fs::write(path, doc.to_string())?;
        }
        _ => {
            let raw = std::fs::read_to_string(path).unwrap_or_else(|_| "{}".to_string());
            let mut doc: serde_json::Value = if format == "yaml" {
                serde_yaml::from_str(&raw)?
            } else {
                serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({}))
            };
            let mut entry = match mcp_http_style {
                "claude" => serde_json::json!({ "type": "http", "url": url }),
                "hermes" => serde_json::json!({ "url": url }),
                // opencode validates strictly: every mcp entry must be
                // {type: local|remote, ...} WITH an `enabled` key — anything
                // else fails its whole config load (issue seen live: gemini
                // httpUrl written here bricked opencode startup).
                "opencode" => serde_json::json!({ "type": "remote", "url": url, "enabled": true }),
                _ => serde_json::json!({ "httpUrl": url }),
            };
            if !headers.is_empty() {
                entry["headers"] = serde_json::json!(headers);
            }
            doc[mcp_key]["hyperia"] = entry;
            let content = if format == "yaml" { serde_yaml::to_string(&doc)? } else { serde_json::to_string_pretty(&doc)? };
            std::fs::write(path, content)?;
        }
    }
    Ok(())
}

/// Validate a generated provider config against that provider's schema
/// expectations. Returns a list of problems (empty = pass). This encodes the
/// failure modes we've actually shipped: opencode entries missing
/// `type`/`enabled`, gemini `httpUrl` leaking into providers whose connector
/// can't parse it, unparseable TOML/JSON.
pub fn validate_provider_config(
    format: &str,
    mcp_http_style: &str,
    mcp_key: &str,
    http_mcp_unsupported: bool,
    content: &str,
) -> Vec<String> {
    let mut problems = Vec::new();
    if mcp_key.is_empty() {
        return problems;
    }
    match format {
        "toml" => {
            match content.parse::<toml_edit::DocumentMut>() {
                Ok(doc) => {
                    if let Some(servers) = doc.get(mcp_key).and_then(|i| i.as_table()) {
                        for (name, item) in servers.iter() {
                            if item.as_table().is_none() && item.as_inline_table().is_none() {
                                problems.push(format!("{mcp_key}.{name}: not a table"));
                            }
                        }
                    }
                }
                Err(e) => problems.push(format!("TOML parse error: {e}")),
            }
        }
        _ => match if format == "yaml" {
            serde_yaml::from_str::<serde_json::Value>(content).map_err(|e| e.to_string())
        } else {
            serde_json::from_str::<serde_json::Value>(content).map_err(|e| e.to_string())
        } {
            Ok(doc) => {
                let Some(servers) = doc.get(mcp_key).and_then(|v| v.as_object()) else {
                    return problems; // no MCP block at all is fine (empty config)
                };
                for (name, entry) in servers {
                    let Some(obj) = entry.as_object() else {
                        problems.push(format!("{mcp_key}.{name}: not an object"));
                        continue;
                    };
                    if mcp_http_style == "opencode" {
                        match obj.get("type").and_then(|t| t.as_str()) {
                            Some("local") | Some("remote") => {}
                            other => problems.push(format!(
                                "{mcp_key}.{name}: opencode requires type local|remote (got {other:?})"
                            )),
                        }
                        if !obj.contains_key("enabled") {
                            problems.push(format!(
                                "{mcp_key}.{name}: opencode requires an `enabled` key"
                            ));
                        }
                    }
                    if http_mcp_unsupported {
                        if obj.contains_key("httpUrl") {
                            problems.push(format!(
                                "{mcp_key}.{name}: httpUrl entry in a provider with no HTTP MCP support (connector will error)"
                            ));
                        }
                        if !obj.contains_key("command") && !obj.contains_key("httpUrl") && !obj.contains_key("url") {
                            problems.push(format!(
                                "{mcp_key}.{name}: no command in a stdio-only provider"
                            ));
                        }
                    }
                }
            }
            Err(e) => problems.push(format!("JSON parse error: {e}")),
        },
    }
    problems
}

/// A resolved socket (HTTP/SSE) MCP server ready to emit into an agent config.
struct SocketServer {
    name: String,
    url: String,
    transport: &'static str, // "http" | "sse"
    headers: std::collections::BTreeMap<String, String>,
}

/// A resolved stdio (command) MCP server, e.g. `uvx blender-mcp`.
struct StdioServer {
    name: String,
    command: String,
    args: Vec<String>,
    env: std::collections::BTreeMap<String, String>,
}

/// A `mcp_tools` entry resolved against the registry: either a remote socket
/// server or a stdio subprocess. `None` (from [`resolve_server`]) means it's a
/// `.py` tool / binary, which keep their existing stdio path.
enum ResolvedServer {
    Socket(SocketServer),
    Stdio(StdioServer),
}

/// Authorization + static headers for a socket server, reading the bearer-token
/// VALUE from the (in-container) env. Empty when there's no auth/headers. We
/// emit the literal value (codex doesn't interpolate `${VAR}`, and a literal
/// header works uniformly across codex/gemini/claude); the token must be present
/// in the container env (forwarded by build_env from the registry's token vars).
pub fn socket_headers(spec: &crate::mcp_def::McpServerSpec) -> std::collections::BTreeMap<String, String> {
    socket_headers_mode(spec, false)
}

/// As [`socket_headers`], with the provider-dependent auth emission mode.
/// `env_reference = true` writes `Bearer ${VAR}` for the provider's MCP client
/// to expand at request time (grok does this; survives token rotation, keeps
/// the secret out of the written config). `false` resolves the literal value
/// at config-gen (codex — its client sends header values verbatim).
pub fn socket_headers_mode(
    spec: &crate::mcp_def::McpServerSpec,
    env_reference: bool,
) -> std::collections::BTreeMap<String, String> {
    let mut h = spec.headers.clone();
    if let Some(env_name) = &spec.bearer_token_env {
        if env_reference {
            h.insert("Authorization".to_string(), format!("Bearer ${{{env_name}}}"));
        } else if let Ok(v) = std::env::var(env_name) {
            let v = v.trim();
            if !v.is_empty() {
                h.insert("Authorization".to_string(), format!("Bearer {v}"));
            }
        }
    }
    h
}

/// Classify a `mcp_tools` entry against the registry: a raw `http(s)://` URL
/// (socket, no auth), or a registry NAME — which may be a socket server (with
/// auth/headers) or a stdio command server (`uvx blender-mcp`). Returns None for
/// `.py`/binary tools, which keep their existing stdio path.
fn resolve_server(tool: &str, reg: &crate::mcp_registry::McpRegistry) -> Option<ResolvedServer> {
    resolve_server_mode(tool, reg, false)
}

/// As [`resolve_server`], with the provider's auth emission mode (see
/// [`socket_headers_mode`]) — TOML providers whose MCP client expands
/// `${VAR}` in header values (grok) get references instead of literals.
fn resolve_server_mode(
    tool: &str,
    reg: &crate::mcp_registry::McpRegistry,
    header_env_reference: bool,
) -> Option<ResolvedServer> {
    if is_mcp_url(tool) {
        return Some(ResolvedServer::Socket(SocketServer {
            name: url_to_server_name(tool),
            url: tool.to_string(),
            transport: detect_url_transport(tool),
            headers: std::collections::BTreeMap::new(),
        }));
    }
    let def = reg.get(tool)?;
    if def.server.is_stdio() {
        // A registry stdio server (a native binary like n8gw, or `uvx …`) is
        // launched by the provider CLI with a SCRUBBED environment — the same
        // sanitisation that forces the `.py` branch below to re-declare its env.
        // Until now the only env it got was the TOML's literal `[server.env]`, so
        // n8gw saw neither NEMESIS8_AGENT_ID nor NEMESIS8_AUTH_TOKEN (→ "agent id
        // not set" and a gateway 401 the moment the gateway requires a token).
        // Forward the global allowlist plus this server's own bearer token,
        // exactly like a `.py` tool does; a literal `[server.env]` value wins
        // (committed config beats the forwarded runtime value).
        let mut env = def.server.env.clone();
        for k in MCP_FORWARD_ENV {
            if let Ok(v) = std::env::var(k) {
                env.entry((*k).to_string()).or_insert(v);
            }
        }
        if let Some(tok) = def.server.bearer_token_env.as_deref() {
            if let Ok(v) = std::env::var(tok) {
                let v = v.trim();
                if !v.is_empty() {
                    env.entry(tok.to_string()).or_insert_with(|| v.to_string());
                }
            }
        }
        Some(ResolvedServer::Stdio(StdioServer {
            name: def.server.name.clone(),
            command: def.server.command.clone().unwrap_or_default(),
            args: def.server.args.clone(),
            env,
        }))
    } else {
        Some(ResolvedServer::Socket(SocketServer {
            name: def.server.name.clone(),
            url: def.server.url.clone().unwrap_or_default(),
            transport: def.server.resolved_transport(),
            headers: socket_headers_mode(&def.server, header_env_reference),
        }))
    }
}

/// The full set of servers to emit into an agent config: the explicit `mcp_tools`
/// PLUS every `enabled_by_default` registry server (the always-on built-ins —
/// nuts-files, shivvr, ask, nemesis8 — now data-driven in `mcp-servers/*.toml`
/// rather than a hardcoded const). Deduped so an explicit entry doesn't double up
/// with its default. Each name still flows through `resolve_server`, so the
/// per-flavor rendering below is unchanged.
fn effective_server_list(
    tools: &[String],
    reg: &crate::mcp_registry::McpRegistry,
    disabled: &[String],
) -> Vec<String> {
    let mut all: Vec<String> = tools.to_vec();
    for n in reg.enabled_by_default_names() {
        if disabled.iter().any(|d| d == &n) {
            continue; // per-workspace opt-out (config.disabled_builtins)
        }
        let present = all.iter().any(|t| t == &n || t.trim_end_matches(".py") == n);
        if !present {
            all.push(n);
        }
    }
    all
}

/// JSON-config dialects. Codex uses TOML (separate fn); these two are the
/// JSON-`mcpServers` agents, which disagree on the remote-server shape:
/// Gemini wants `httpUrl` (+ `url` for SSE); Claude wants `type` + `url`.
#[derive(Clone, Copy)]
enum JsonFlavor {
    Gemini,
    Claude,
    Hermes,
}

fn generate_json_config(tools: &[String], python_cmd: &str, flavor: JsonFlavor, disabled: &[String]) -> String {
    use serde_json::{json, Map, Value};
    use std::collections::BTreeMap;

    let registry = crate::mcp_registry::McpRegistry::load();
    let mut servers: Map<String, Value> = Map::new();

    let all = effective_server_list(tools, &registry, disabled);
    for tool in &all {
        match resolve_server(tool, &registry) {
            Some(ResolvedServer::Socket(s)) => {
                let mut entry = Map::new();
                match flavor {
                    JsonFlavor::Gemini => {
                        // httpUrl => StreamableHTTP transport; url => SSE.
                        let key = if s.transport == "sse" { "url" } else { "httpUrl" };
                        entry.insert(key.to_string(), json!(s.url));
                    }
                    JsonFlavor::Hermes => {
                        entry.insert("url".to_string(), json!(s.url));
                    }
                    JsonFlavor::Claude => {
                        entry.insert("type".to_string(), json!(s.transport));
                        entry.insert("url".to_string(), json!(s.url));
                    }
                }
                if !s.headers.is_empty() {
                    entry.insert("headers".to_string(), json!(s.headers));
                }
                servers.insert(s.name, Value::Object(entry));
                continue;
            }
            Some(ResolvedServer::Stdio(s)) => {
                let mut entry = Map::new();
                entry.insert("command".to_string(), json!(s.command));
                entry.insert("args".to_string(), json!(s.args));
                if !s.env.is_empty() {
                    entry.insert("env".to_string(), json!(s.env));
                }
                servers.insert(s.name, Value::Object(entry));
                continue;
            }
            None => {}
        }

        // stdio python tool
        let name = tool.trim_end_matches(".py").to_string();
        let mut m = BTreeMap::new();
        for k in MCP_FORWARD_ENV {
            if let Ok(v) = std::env::var(k) {
                m.insert((*k).to_string(), v);
            }
        }
        // Also forward THIS tool's OWN declared secrets (`# n8:secrets`
        // required/optional). MCP_FORWARD_ENV is a fixed global allowlist; a
        // tool-specific secret like DISCORD_BOT_TOKEN isn't in it, so a client
        // that reads ONLY this per-tool env block (codex >= 0.153 no longer
        // inherits the container env) never saw it. Forward the values that are
        // present in the (in-container) env.
        for k in crate::mcp_secrets::required_for(tool)
            .iter()
            .chain(crate::mcp_secrets::optional_for(tool).iter())
        {
            if let Ok(v) = std::env::var(k) {
                m.insert((*k).to_string(), v);
            }
        }
        let mut entry = Map::new();
        entry.insert("command".to_string(), json!(python_cmd));
        entry.insert("args".to_string(), json!(["-u", format!("/opt/nemesis8/mcp/{tool}")]));
        if !m.is_empty() {
            entry.insert("env".to_string(), json!(m));
        }
        servers.insert(name, Value::Object(entry));
    }

    let key = if matches!(flavor, JsonFlavor::Hermes) { "mcp_servers" } else { "mcpServers" };
    serde_json::to_string_pretty(&json!({ key: Value::Object(servers) }))
        .unwrap_or_else(|_| "{}".to_string())
}

pub fn generate_gemini_config(tools: &[String], python_cmd: &str) -> String {
    generate_json_config(tools, python_cmd, JsonFlavor::Gemini, &[])
}

/// JSON-config generator selected by the provider's `mcp_http_style`:
/// `opencode` → OpenCode's distinct `mcp` schema; `claude` → type+url; anything
/// else → gemini's httpUrl. Used by entry.rs, which dispatches by config format
/// and can't otherwise tell the dialects apart.
pub fn generate_json_config_styled(tools: &[String], python_cmd: &str, style: &str) -> String {
    generate_json_config_styled_disabled(tools, python_cmd, style, &[])
}

/// As `generate_json_config_styled`, with a per-workspace `disabled_builtins` list.
pub fn generate_json_config_styled_disabled(
    tools: &[String],
    python_cmd: &str,
    style: &str,
    disabled: &[String],
) -> String {
    match style {
        "opencode" => generate_opencode_mcp(tools, python_cmd, disabled),
        "claude" => generate_json_config(tools, python_cmd, JsonFlavor::Claude, disabled),
        "hermes" => generate_json_config(tools, python_cmd, JsonFlavor::Hermes, disabled),
        _ => generate_json_config(tools, python_cmd, JsonFlavor::Gemini, disabled),
    }
}

/// OpenCode's MCP schema differs from `mcpServers`: the top key is `mcp`, and
/// each server is `{type:"local", command:[cmd, …args], environment, enabled}`
/// (stdio: `.py` tools, binary servers, registry stdio servers) or
/// `{type:"remote", url, headers, enabled}` (registry/URL socket servers).
fn generate_opencode_mcp(tools: &[String], python_cmd: &str, disabled: &[String]) -> String {
    use serde_json::{json, Map, Value};
    use std::collections::BTreeMap;

    let registry = crate::mcp_registry::McpRegistry::load();
    let mut mcp: Map<String, Value> = Map::new();

    let all = effective_server_list(tools, &registry, disabled);
    for tool in &all {
        match resolve_server(tool, &registry) {
            Some(ResolvedServer::Socket(s)) => {
                let mut e = Map::new();
                e.insert("type".to_string(), json!("remote"));
                e.insert("url".to_string(), json!(s.url));
                e.insert("enabled".to_string(), json!(true));
                if !s.headers.is_empty() {
                    e.insert("headers".to_string(), json!(s.headers));
                }
                mcp.insert(s.name, Value::Object(e));
            }
            Some(ResolvedServer::Stdio(s)) => {
                let mut command = vec![s.command];
                command.extend(s.args);
                let mut e = Map::new();
                e.insert("type".to_string(), json!("local"));
                e.insert("command".to_string(), json!(command));
                e.insert("enabled".to_string(), json!(true));
                if !s.env.is_empty() {
                    e.insert("environment".to_string(), json!(s.env));
                }
                mcp.insert(s.name, Value::Object(e));
            }
            None => {
                let name = tool.trim_end_matches(".py").to_string();
                let mut env = BTreeMap::new();
                for k in MCP_FORWARD_ENV {
                    if let Ok(v) = std::env::var(k) {
                        env.insert((*k).to_string(), v);
                    }
                }
                // Plus this tool's own declared secrets (see the .py-stdio branch).
                for k in crate::mcp_secrets::required_for(tool)
                    .iter()
                    .chain(crate::mcp_secrets::optional_for(tool).iter())
                {
                    if let Ok(v) = std::env::var(k) {
                        env.insert((*k).to_string(), v);
                    }
                }
                let command = vec![
                    python_cmd.to_string(),
                    "-u".to_string(),
                    format!("/opt/nemesis8/mcp/{tool}"),
                ];
                let mut e = Map::new();
                e.insert("type".to_string(), json!("local"));
                e.insert("command".to_string(), json!(command));
                e.insert("enabled".to_string(), json!(true));
                if !env.is_empty() {
                    e.insert("environment".to_string(), json!(env));
                }
                mcp.insert(name, Value::Object(e));
            }
        }
    }

    serde_json::to_string_pretty(&json!({ "mcp": Value::Object(mcp) }))
        .unwrap_or_else(|_| "{}".to_string())
}

/// True if `name` (a server name, `.py` stripped) is a built-in binary MCP
/// server — i.e. an `enabled_by_default` stdio server in the registry. The
/// always-on binaries (nuts-files, shivvr, ask, nemesis8) are now data-driven in
/// `mcp-servers/*.toml` (each `command = /usr/local/bin/...`, `enabled_by_default
/// = true`) instead of a hardcoded const. Validation predicate only — the control
/// room uses it to confirm a configured name resolves to a real built-in.
pub fn is_binary_server(name: &str) -> bool {
    let stem = name.strip_suffix(".py").unwrap_or(name);
    crate::mcp_registry::McpRegistry::load()
        .get(stem)
        .map(|d| d.server.enabled_by_default && d.server.is_stdio())
        .unwrap_or(false)
}

/// Generate Claude Code config (JSON with mcpServers). Remote servers use
/// `type` + `url` + `headers` (differs from Gemini's `httpUrl`).
pub fn generate_claude_config(tools: &[String], python_cmd: &str) -> String {
    generate_json_config(tools, python_cmd, JsonFlavor::Claude, &[])
}

/// Generate Qwen Code config (Gemini-family fork — same `httpUrl` shape).
pub fn generate_qwen_config(tools: &[String], python_cmd: &str) -> String {
    generate_json_config(tools, python_cmd, JsonFlavor::Gemini, &[])
}

/// Generate Codex config.toml content with MCP tool registrations.
pub fn generate_codex_config(tools: &[String], python_cmd: &str) -> String {
    generate_codex_config_disabled(tools, python_cmd, &[])
}

/// As `generate_codex_config`, but with a per-workspace `disabled_builtins` list
/// (names of always-on registry servers to leave OUT of this config).
pub fn generate_codex_config_disabled(tools: &[String], python_cmd: &str, disabled: &[String]) -> String {
    generate_toml_config_provider(tools, python_cmd, disabled, "http_headers", false)
}

/// The TOML-config generator with the provider's socket-header dialect
/// (ConfigDirSpec::mcp_headers_key / mcp_header_env_reference). "codex TOML"
/// is not one dialect: codex reads `http_headers` + literal values; grok reads
/// ONLY `headers` and expands `${VAR}` refs. Hardcoding codex's shape here is
/// what silently broke grok's hyperia auth.
pub fn generate_toml_config_provider(
    tools: &[String],
    python_cmd: &str,
    disabled: &[String],
    headers_key: &str,
    header_env_reference: bool,
) -> String {
    let mut doc = toml_edit::DocumentMut::new();

    let registry = crate::mcp_registry::McpRegistry::load();

    let servers = doc["mcp_servers"]
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .expect("mcp_servers must be a table");

    let all = effective_server_list(tools, &registry, disabled);
    for tool in &all {
        match resolve_server_mode(tool, &registry, header_env_reference) {
            Some(ResolvedServer::Socket(s)) => {
                let mut entry = toml_edit::Table::new();
                entry["type"] = toml_edit::value(s.transport);
                entry["url"] = toml_edit::value(s.url.as_str());
                if !s.headers.is_empty() {
                    let mut h = toml_edit::Table::new();
                    h.set_implicit(false);
                    for (k, v) in &s.headers {
                        h[k] = toml_edit::value(v.as_str());
                    }
                    entry[headers_key] = toml_edit::Item::Table(h);
                }
                servers[&s.name] = toml_edit::Item::Table(entry);
                continue;
            }
            Some(ResolvedServer::Stdio(s)) => {
                let mut entry = toml_edit::Table::new();
                entry["command"] = toml_edit::value(s.command.as_str());
                let mut args = toml_edit::Array::new();
                for a in &s.args {
                    args.push(a.as_str());
                }
                entry["args"] = toml_edit::value(args);
                if !s.env.is_empty() {
                    let mut e = toml_edit::Table::new();
                    e.set_implicit(false);
                    for (k, v) in &s.env {
                        e[k] = toml_edit::value(v.as_str());
                    }
                    entry["env"] = toml_edit::Item::Table(e);
                }
                servers[&s.name] = toml_edit::Item::Table(entry);
                continue;
            }
            None => {}
        }

        let name = tool.trim_end_matches(".py");
        let mut entry = toml_edit::Table::new();
        entry["command"] = toml_edit::value(python_cmd);

        let mut args = toml_edit::Array::new();
        args.push("-u");
        args.push(format!("/opt/nemesis8/mcp/{tool}"));
        entry["args"] = toml_edit::value(args);

        let mut env_table = toml_edit::Table::new();
        for k in MCP_FORWARD_ENV {
            if let Ok(v) = std::env::var(k) {
                env_table[*k] = toml_edit::value(v);
            }
        }
        // Plus this tool's own declared secrets (see the .py-stdio branch). This
        // is codex's config.toml path — the exact block codex reads and, since
        // codex >= 0.153, the ONLY env it gives the tool.
        for k in crate::mcp_secrets::required_for(tool)
            .iter()
            .chain(crate::mcp_secrets::optional_for(tool).iter())
        {
            if let Ok(v) = std::env::var(k) {
                env_table[*k] = toml_edit::value(v);
            }
        }
        if !env_table.is_empty() {
            entry["env"] = toml_edit::Item::Table(env_table);
        }

        servers[name] = toml_edit::Item::Table(entry);
    }

    doc.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hermes_yaml_preserves_settings_and_enables_bundled_plugin() {
        let generated = serde_json::json!({"mcp_servers": {"nuts": {"command": "nuts-files"}}});
        let defaults = serde_json::json!({
            "plugins": {"enabled": ["nemesis8"]},
            "model": {"provider": "ollama", "base_url": "http://host.docker.internal:11434/v1"}
        });
        let original = "model:\n  provider: custom\nplugins:\n  enabled: [existing]\n  disabled: [nemesis8]\ncustom_setting: keep\n";
        let result = merge_yaml_provider_config(original, &generated, "mcp_servers", Some(&defaults)).unwrap();
        let doc: serde_json::Value = serde_yaml::from_str(&result).unwrap();
        assert_eq!(doc["model"]["provider"], "custom");
        assert_eq!(doc["custom_setting"], "keep");
        assert_eq!(doc["plugins"]["enabled"], serde_json::json!(["existing", "nemesis8"]));
        assert_eq!(doc["plugins"]["disabled"], serde_json::json!(["nemesis8"]));
        assert_eq!(doc["mcp_servers"]["nuts"]["command"], "nuts-files");
        assert_eq!(merge_yaml_provider_config(&result, &generated, "mcp_servers", Some(&defaults)).unwrap(), result);
        let fresh = merge_yaml_provider_config("", &generated, "mcp_servers", Some(&defaults)).unwrap();
        let fresh: serde_json::Value = serde_yaml::from_str(&fresh).unwrap();
        assert_eq!(fresh["model"]["provider"], "ollama");
    }

    #[test]
    fn test_hermes_yaml_rejects_invalid_input() {
        let generated = serde_json::json!({"mcp_servers": {}});
        for raw in ["plugins: [", "- list", "null", "true"] {
            assert!(merge_yaml_provider_config(raw, &generated, "mcp_servers", None).is_err());
        }
        assert!(merge_yaml_provider_config("", &serde_json::json!({}), "mcp_servers", None).is_err());
    }

    #[test]
    fn test_hermes_mcp_generation_and_yaml_injection() {
        let content = generate_json_config_styled_disabled(
            &["https://example.invalid/mcp".to_string()], "python3", "hermes", &[],
        );
        let generated: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert!(generated.get("mcpServers").is_none());
        let servers = generated["mcp_servers"].as_object().unwrap();
        assert!(servers.values().any(|s| s["url"] == "https://example.invalid/mcp"));
        assert!(servers.values().all(|s| s.get("httpUrl").is_none()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "model:\n  provider: custom\nmcp_servers: {}\n").unwrap();
        inject_hyperia_server(&path, "yaml", "mcp_servers", "hermes", "http://example.invalid/mcp").unwrap();
        let raw = std::fs::read_to_string(path).unwrap();
        let result: serde_json::Value = serde_yaml::from_str(&raw).unwrap();
        assert_eq!(result["model"]["provider"], "custom");
        assert_eq!(result["mcp_servers"]["hyperia"]["url"], "http://example.invalid/mcp");
        assert!(result["mcp_servers"]["hyperia"].get("type").is_none());
        assert!(validate_provider_config("yaml", "hermes", "mcp_servers", false, &raw).is_empty());
    }


    #[test]
    fn test_embedded_wipe_script() {
        // The Troubleshooting menu runs this embedded script; guard that it's
        // present, has both actions, and the confirms default to NO.
        assert!(ANTIGRAVITY_WIPE_SH.contains("wipe_config"));
        assert!(ANTIGRAVITY_WIPE_SH.contains("wipe_image"));
        assert!(ANTIGRAVITY_WIPE_SH.contains("[y/N]"), "confirms must default to no");
        assert!(ANTIGRAVITY_WIPE_SH.contains("wipe image"), "image action double-confirm");
    }

    #[test]
    fn test_compose_system_prompt() {
        use crate::provider_def::SystemPromptSpec;
        let with = SystemPromptSpec {
            persona: Some("You are Codex, OpenAI's coding agent.".into()),
            ..Default::default()
        };
        let out = compose_system_prompt(&with);
        assert!(out.starts_with("You are Codex"), "persona leads: {out}");
        assert!(out.contains("/workspace"), "includes the BASE guardrails");
        // The embedded base must stay agent-agnostic — the identity lives in the
        // provider TOML, not the shared prompt every agent receives.
        assert!(!BASE_PROMPT.contains("You are Codex"), "BASE must be agnostic");

        let without = SystemPromptSpec { persona: None, ..Default::default() };
        assert_eq!(compose_system_prompt(&without), BASE_PROMPT.trim());
    }

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.workspace_mount_mode, "root");
        assert!(config.mcp_tools.is_empty());
        assert_eq!(config.gateway_auto_start, None);
    }

    #[test]
    fn test_is_binary_server_blocks_shadow() {
        // A leftover ask.py / the binary name both resolve to the binary server,
        // so they get filtered (the binary wins). Real .py tools do not.
        assert!(is_binary_server("ask"));
        assert!(is_binary_server("ask.py"));
        assert!(is_binary_server("nuts-files"));
        assert!(is_binary_server("shivvr.py"));
        assert!(!is_binary_server("grub-crawler.py"));
        assert!(!is_binary_server("open-meteo.py"));
    }

    #[test]
    fn test_mcp_tools_round_trip_preserves_other_keys() {
        let dir = std::env::temp_dir().join(format!("n8-tools-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".nemesis8.toml");

        // Seed a config with an unrelated key + an [env] table.
        std::fs::write(
            &path,
            "workspace_mount_mode = \"named\"\nmcp_tools = [\"a.py\"]\n\n[env]\nFOO = \"bar\"\n",
        )
        .unwrap();

        // Absent file → empty; seeded file → its list.
        assert!(read_mcp_tools(&dir.join("nope.toml")).is_empty());
        assert_eq!(read_mcp_tools(&path), vec!["a.py".to_string()]);

        // Rewrite the list; the other key + table must survive.
        write_mcp_tools(&path, &["b.py".to_string(), "https://x/mcp".to_string()]).unwrap();
        let back = read_mcp_tools(&path);
        assert_eq!(back, vec!["b.py".to_string(), "https://x/mcp".to_string()]);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("workspace_mount_mode = \"named\""));
        assert!(raw.contains("FOO = \"bar\""));

        // Writing to a fresh path creates the file with just the array.
        let fresh = dir.join("fresh/.nemesis8.toml");
        write_mcp_tools(&fresh, &["c.py".to_string()]).unwrap();
        assert_eq!(read_mcp_tools(&fresh), vec!["c.py".to_string()]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_parse_config() {
        let toml_str = r#"
workspace_mount_mode = "named"
mcp_tools = ["agent-chat.py", "gnosis-crawl.py"]
gateway_auto_start = true

[env]
FOO = "bar"

env_imports = ["MY_KEY"]

[[mounts]]
host = "C:/Users/kord/Code/gnosis/myoo"
container = "/workspace/myoo"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.workspace_mount_mode, "named");
        assert_eq!(config.mcp_tools.len(), 2);
        assert_eq!(config.gateway_auto_start, Some(true));
        assert_eq!(config.env.vars.get("FOO").unwrap(), "bar");
        assert_eq!(config.env.env_imports, vec!["MY_KEY"]);
        assert_eq!(config.mounts.len(), 1);
        assert_eq!(config.mounts[0].container, "/workspace/myoo");
    }

    #[test]
    fn test_hoist_misplaced_env_imports() {
        use toml::value::Value;

        fn load(src: &str) -> Config {
            let mut t = match toml::from_str::<Value>(src).unwrap() {
                Value::Table(t) => t,
                _ => panic!("not a table"),
            };
            Config::hoist_misplaced_env_imports(&mut t);
            Value::Table(t).try_into().unwrap()
        }

        // Misplaced at the document root (no [env] header) → hoisted and applied.
        // Without the hoist serde drops it and env_imports is empty (the bug).
        let c = load("mcp_tools = [\"discord.py\"]\nenv_imports = [\"DISCORD_BOT_TOKEN\"]\n");
        assert_eq!(c.env.env_imports, vec!["DISCORD_BOT_TOKEN"]);
        assert_eq!(c.mcp_tools, vec!["discord.py"]);

        // Correctly placed under [env] → untouched.
        let c = load("[env]\nenv_imports = [\"A\", \"B\"]\n");
        assert_eq!(c.env.env_imports, vec!["A", "B"]);

        // Both present → the correctly-placed [env] value wins, misplaced dropped.
        let c = load("env_imports = [\"WRONG\"]\n[env]\nenv_imports = [\"RIGHT\"]\n");
        assert_eq!(c.env.env_imports, vec!["RIGHT"]);
    }

    #[test]
    fn test_generate_codex_config() {
        let tools = vec!["agent-chat.py".to_string(), "gnosis-crawl.py".to_string()];
        let output = generate_codex_config(&tools, "/opt/mcp-venv/bin/python3");
        assert!(output.contains("[mcp_servers.agent-chat]"));
        assert!(output.contains("[mcp_servers.gnosis-crawl]"));
        assert!(output.contains("/opt/nemesis8/mcp/agent-chat.py"));
    }

    #[test]
    fn test_codex_config_forwards_tool_declared_secret() {
        // Regression: codex >= 0.153 gives an MCP server ONLY its per-tool env
        // block (no container-env inheritance), so a tool's declared secret must
        // land IN that block. discord.py declares required=DISCORD_BOT_TOKEN; when
        // it's set in the env, the generated codex config must carry it.
        unsafe { std::env::set_var("DISCORD_BOT_TOKEN", "test-token-xyz789"); }
        let output = generate_codex_config(&["discord.py".to_string()], "/opt/mcp-venv/bin/python3");
        unsafe { std::env::remove_var("DISCORD_BOT_TOKEN"); }
        assert!(
            output.contains("[mcp_servers.discord.env]"),
            "expected a discord env block:\n{output}"
        );
        assert!(
            output.contains("DISCORD_BOT_TOKEN") && output.contains("test-token-xyz789"),
            "codex config must forward discord's declared secret into its env block:\n{output}"
        );
    }

    #[test]
    fn test_scaffold_template_seeds_from_selection() {
        // Seeded from the given selection — renders exactly those, and parses.
        let seed = vec!["calculate.py".to_string(), "hyperia-mcp.py".to_string()];
        let t = Config::scaffold_template("myproj", &seed);
        assert!(t.contains("nemesis8 config for: myproj"));
        let cfg: Config = toml::from_str(&t).expect("scaffold parses");
        assert_eq!(cfg.mcp_tools, seed, "scaffold must list exactly the seed");

        // Empty seed → an explicit empty list (binaries only), not a hardcoded set.
        let empty = Config::scaffold_template("p", &[]);
        let cfg2: Config = toml::from_str(&empty).expect("empty scaffold parses");
        assert!(cfg2.mcp_tools.is_empty(), "empty seed → []: {:?}", cfg2.mcp_tools);
    }

    #[test]
    fn test_scan_stray_configs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // root/.nemesis8.toml (a stray ancestor) and root/ws/.nemesis8.toml (active)
        std::fs::write(root.join(".nemesis8.toml"), "mcp_tools = []\n").unwrap();
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let active = ws.join(".nemesis8.toml");
        std::fs::write(&active, "mcp_tools = []\n").unwrap();

        let strays = scan_stray_configs(&ws, Some(&active));
        // The active one is excluded; the ancestor stray is found.
        assert!(strays.iter().any(|p| p.ends_with("ws/../.nemesis8.toml")
            || p == &root.join(".nemesis8.toml")));
        assert!(!strays.iter().any(|p| std::fs::canonicalize(p).ok()
            == std::fs::canonicalize(&active).ok()));
    }

    #[test]
    fn test_workspace_root_base() {
        let mut c = Config::default();
        // unset → defaults to a .../workspaces dir
        let base = c.workspace_root_base().expect("default base");
        assert!(base.ends_with("workspaces"), "default: {}", base.display());
        // "off"/empty → disabled
        c.workspace_root = Some("off".to_string());
        assert!(c.workspace_root_base().is_none());
        c.workspace_root = Some(String::new());
        assert!(c.workspace_root_base().is_none());
        // explicit path → used verbatim
        c.workspace_root = Some("/srv/ws".to_string());
        assert_eq!(c.workspace_root_base(), Some(PathBuf::from("/srv/ws")));
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn init_test_env() -> std::sync::MutexGuard<'static, ()> {
        let guard = ENV_LOCK.lock().unwrap();
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        unsafe {
            std::env::set_var("NEMESIS8_MCP_DIR", manifest.join("mcp-servers"));
            std::env::set_var("NEMESIS8_PROVIDERS_DIR", manifest.join("providers"));
            std::env::set_var("NEMESIS8_USER_MCP_DIR", manifest.join("target").join("no_user_mcp"));
        }
        guard
    }

    #[test]
    fn test_grok_toml_dialect_headers_key_and_env_reference() {
        let _env = init_test_env();
        // grok's dialect: headers table named `headers` (NOT codex's
        // http_headers — grok ignores that key and auth never attaches), and
        // `${VAR}` references its client expands at request time (no literal
        // token in the written config, survives rotation). No env setup: in
        // reference mode the emission is env-independent by design.
        let tools = vec!["hyperia".to_string()];
        let out = generate_toml_config_provider(&tools, "/py", &[], "headers", true);
        assert!(out.contains("[mcp_servers.hyperia.headers]"), "grok headers table: {out}");
        assert!(!out.contains("http_headers"), "codex key must not leak into grok: {out}");
        assert!(out.contains("Bearer ${HYPERIA_AGENT_TOKEN}"), "env reference: {out}");

        // codex default unchanged: same call through the legacy wrapper.
        unsafe {
            std::env::set_var("HYPERIA_AGENT_TOKEN", "hyp_test_tok_123");
        }
        let codex = generate_codex_config_disabled(&tools, "/py", &[]);
        assert!(codex.contains("[mcp_servers.hyperia.http_headers]"), "codex dialect: {codex}");
    }

    #[test]
    fn test_grok_inject_hyperia_uses_provider_dialect() {
        // The exact live failure: hyperia injected into grok's co-owned
        // config.toml under http_headers → grok never attached the Bearer.
        let dir = std::env::temp_dir().join("n8-grok-inject-dialect");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("config.toml");
        std::fs::write(&p, "[cli]\ntheme = \"dark\"\n").unwrap();
        inject_hyperia_server_provider(&p, "toml", "mcp_servers", "gemini", "http://h:9800/mcp", "headers", true, None, None)
            .unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert!(out.contains("[mcp_servers.hyperia.headers]"), "{out}");
        assert!(!out.contains("http_headers"), "{out}");
        assert!(out.contains("Bearer ${HYPERIA_AGENT_TOKEN}"), "{out}");
        assert!(out.contains("[cli]"), "co-owned keys preserved: {out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_hyperia_entry_uses_bearer_env_var_and_approval_mode() {
        // BUG 1 + BUG 2: codex gets `bearer_token_env_var` (so the shared
        // ~/.codex/config.toml holds no literal per-pane token) and
        // `default_tools_approval_mode` (so a danger-mode run doesn't reject
        // Hyperia's tools). The literal Authorization header must be gone.
        let _env = init_test_env();
        unsafe {
            std::env::set_var("HYPERIA_AGENT_TOKEN", "hyp_should_not_be_written");
        }
        let dir = std::env::temp_dir().join("n8-codex-bearer-env");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("config.toml");
        std::fs::write(&p, "").unwrap();
        // codex's real dialect: http_headers table, literal mode, now with the
        // two new Codex keys supplied.
        inject_hyperia_server_provider(
            &p, "toml", "mcp_servers", "codex", "http://h:9800/mcp",
            "http_headers", false,
            Some("HYPERIA_AGENT_TOKEN"), Some("approve"),
        )
        .unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert!(out.contains("bearer_token_env_var = \"HYPERIA_AGENT_TOKEN\""), "{out}");
        assert!(out.contains("default_tools_approval_mode = \"approve\""), "{out}");
        // No literal token, and no Authorization header left behind.
        assert!(!out.contains("hyp_should_not_be_written"), "no literal token: {out}");
        assert!(!out.contains("Authorization"), "no literal Authorization header: {out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_system_prompt_delivery_wired_for_all_mcp_providers() {
        // The CODEX_INSTRUCTIONS / ANTIGRAVITY_INSTRUCTIONS env vars were
        // verified absent from those CLIs (2026-08-14): env-var delivery is
        // dead. Every provider must therefore declare write_to_file — the
        // instructions file its CLI actually reads — or its persona + BASE
        // guardrails are composed and delivered to nobody.
        let reg = crate::provider_registry::ProviderRegistry::load();
        for (name, expect) in [
            ("codex", "AGENTS.md"),
            ("claude", "CLAUDE.md"),
            ("antigravity", "../GEMINI.md"),
            ("grok", "AGENTS.md"),
            ("opencode", "AGENTS.md"),
        ] {
            let spec = &reg.get(name).unwrap_or_else(|| panic!("{name} def")).provider;
            assert_eq!(
                spec.system_prompt.write_to_file.as_deref(),
                Some(expect),
                "{name} lost its system-prompt delivery"
            );
        }
    }

    #[test]
    fn test_grok_provider_def_declares_dialect() {
        // Guard the providers/grok.toml knobs — if someone drops them, grok's
        // hyperia auth silently dies again (reads work, writes 401).
        let spec = crate::provider_registry::ProviderRegistry::load()
            .get("grok")
            .expect("grok provider def")
            .provider
            .clone();
        assert_eq!(spec.config_dir.mcp_headers_key, "headers");
        assert!(spec.config_dir.mcp_header_env_reference);
        // codex keeps its own dialect via the defaults.
        let codex = crate::provider_registry::ProviderRegistry::load()
            .get("codex")
            .expect("codex provider def")
            .provider
            .clone();
        assert_eq!(codex.config_dir.mcp_headers_key, "http_headers");
        assert!(!codex.config_dir.mcp_header_env_reference);
    }

    #[test]
    fn test_raw_url_socket_server_no_auth() {
        // A bare http(s) URL in mcp_tools registers as a remote server with no
        // headers (the simple, no-auth quick-add path).
        let tools = vec!["https://example.test/mcp".to_string()];
        let codex = generate_codex_config(&tools, "/opt/mcp-venv/bin/python3");
        assert!(codex.contains("https://example.test/mcp"), "codex: {codex}");
        assert!(codex.contains("type = \"http\""));
        assert!(!codex.contains("http_headers"), "no auth expected: {codex}");

        let gemini = generate_gemini_config(&tools, "/opt/mcp-venv/bin/python3");
        assert!(gemini.contains("\"httpUrl\""), "gemini uses httpUrl: {gemini}");

        let claude = generate_claude_config(&tools, "/opt/mcp-venv/bin/python3");
        assert!(claude.contains("\"type\""), "claude uses type+url: {claude}");
        assert!(claude.contains("\"url\""));
    }

    #[test]
    fn test_registry_name_resolves_with_auth() {
        let _env = init_test_env();
        // A bare NAME resolves against the MCP registry (embedded hyperia) and,
        // with the bearer-token env present, emits an Authorization header.
        unsafe {
            std::env::set_var("HYPERIA_AGENT_TOKEN", "hyp_test_tok_123");
        }
        let tools = vec!["hyperia".to_string()];

        let codex = generate_codex_config(&tools, "/opt/mcp-venv/bin/python3");
        assert!(codex.contains("[mcp_servers.hyperia]"), "codex: {codex}");
        assert!(codex.contains(":9800/mcp"));
        assert!(codex.contains("[mcp_servers.hyperia.http_headers]"), "headers table: {codex}");
        assert!(codex.contains("Bearer hyp_test_tok_123"), "auth value: {codex}");

        let gemini = generate_gemini_config(&tools, "/opt/mcp-venv/bin/python3");
        assert!(gemini.contains("\"httpUrl\""));
        assert!(gemini.contains("Bearer hyp_test_tok_123"), "gemini headers: {gemini}");

        let claude = generate_claude_config(&tools, "/opt/mcp-venv/bin/python3");
        assert!(claude.contains("\"headers\""));
        assert!(claude.contains("Bearer hyp_test_tok_123"));

        unsafe {
            std::env::remove_var("HYPERIA_AGENT_TOKEN");
        }
    }

    #[test]
    fn test_registry_stdio_server_blender() {
        let _env = init_test_env();
        // A registry NAME pointing at a stdio command server (blender → the
        // venv-baked blender-mcp) emits command+args+env, not a url.
        let tools = vec!["blender".to_string()];

        let codex = generate_codex_config(&tools, "/opt/mcp-venv/bin/python3");
        assert!(codex.contains("[mcp_servers.blender]"), "codex: {codex}");
        assert!(codex.contains("command = \"/opt/mcp-venv/bin/blender-mcp\""));
        assert!(codex.contains("BLENDER_HOST"));
        let doc: toml_edit::DocumentMut = codex.parse().expect("valid toml");
        let blender = doc["mcp_servers"]["blender"].as_table().expect("blender table");
        assert!(!blender.contains_key("url"), "stdio server must not emit a url: {codex}");

        let gemini = generate_gemini_config(&tools, "/opt/mcp-venv/bin/python3");
        assert!(gemini.contains("\"command\""));
        assert!(gemini.contains("blender-mcp"));
        assert!(gemini.contains("BLENDER_HOST"));
    }

    #[test]
    fn test_opencode_mcp_schema() {
        let _env = init_test_env();
        // OpenCode's distinct schema: top `mcp` key; local = type+command-array,
        // remote = type+url. Covers a .py tool, a registry stdio server (blender),
        // and a registry socket server (hyperia).
        let tools = vec![
            "calculate.py".to_string(),
            "blender".to_string(),
            "hyperia".to_string(),
        ];
        let out = generate_json_config_styled(&tools, "/opt/mcp-venv/bin/python3", "opencode");
        let v: serde_json::Value = serde_json::from_str(&out).expect("valid json");
        let mcp = v.get("mcp").expect("top-level mcp key");

        assert_eq!(mcp["calculate"]["type"], "local");
        assert_eq!(mcp["calculate"]["command"][0], "/opt/mcp-venv/bin/python3");
        assert!(mcp["calculate"]["command"][2].as_str().unwrap().contains("calculate.py"));
        assert_eq!(mcp["calculate"]["enabled"], true);

        assert_eq!(mcp["blender"]["type"], "local");
        assert_eq!(mcp["blender"]["command"][0], "/opt/mcp-venv/bin/blender-mcp");
        assert!(mcp["blender"]["environment"]["BLENDER_HOST"].is_string());

        assert_eq!(mcp["hyperia"]["type"], "remote");
        assert!(mcp["hyperia"]["url"].as_str().unwrap().contains("/mcp"));

        assert_eq!(mcp["nuts-files"]["type"], "local");
    }

    #[test]
    fn test_nuts_files_binary_server_registered() {
        // The built-in nuts-files binary server must appear in BOTH config
        // shapes (codex toml + gemini json), with no empty tool list needed.
        let codex = generate_codex_config(&[], "/opt/mcp-venv/bin/python3");
        assert!(codex.contains("[mcp_servers.nuts-files]"), "codex: {codex}");
        assert!(codex.contains("/usr/local/bin/nuts-files"));
        let gemini = generate_gemini_config(&[], "/opt/mcp-venv/bin/python3");
        assert!(gemini.contains("nuts-files"));
        assert!(gemini.contains("/usr/local/bin/nuts-files"));
    }

    #[test]
    fn nemesis8_stdio_server_gets_forwarded_gateway_env() {
        let _env = init_test_env();
        // Regression (bug_1a132da09d2): n8gw is a registry STDIO server. Providers
        // scrub the MCP subprocess env to ONLY the server's declared `env` block,
        // so without forwarding, n8gw saw no NEMESIS8_AGENT_ID (expose_port can't
        // self-resolve) and no NEMESIS8_AUTH_TOKEN (every gateway call 401s once
        // the gateway requires a token). The stdio path used to emit no env block
        // at all. It must now carry the forwarded identity + endpoint + bearer.
        unsafe {
            std::env::set_var("NEMESIS8_AGENT_ID", "n8-test-otter");
            std::env::set_var("GATEWAY_URL", "http://host.docker.internal:9801");
            std::env::set_var("NEMESIS8_AUTH_TOKEN", "tok_test_123");
        }

        // nemesis8 is enabled_by_default → present with no explicit tools.
        let codex = generate_codex_config(&[], "/opt/mcp-venv/bin/python3");
        let doc: toml_edit::DocumentMut = codex.parse().expect("valid toml");
        let env = doc["mcp_servers"]["nemesis8"]["env"]
            .as_table()
            .expect("nemesis8 env block");
        assert_eq!(env["NEMESIS8_AGENT_ID"].as_str(), Some("n8-test-otter"), "{codex}");
        assert_eq!(
            env["GATEWAY_URL"].as_str(),
            Some("http://host.docker.internal:9801"),
            "{codex}"
        );
        assert_eq!(env["NEMESIS8_AUTH_TOKEN"].as_str(), Some("tok_test_123"), "{codex}");

        // Same for the gemini/claude JSON shape.
        let gemini = generate_gemini_config(&[], "/opt/mcp-venv/bin/python3");
        let v: serde_json::Value = serde_json::from_str(&gemini).expect("valid json");
        let env = &v["mcpServers"]["nemesis8"]["env"];
        assert_eq!(env["NEMESIS8_AGENT_ID"], "n8-test-otter", "{gemini}");
        assert_eq!(env["NEMESIS8_AUTH_TOKEN"], "tok_test_123", "{gemini}");

        unsafe {
            std::env::remove_var("NEMESIS8_AGENT_ID");
            std::env::remove_var("GATEWAY_URL");
            std::env::remove_var("NEMESIS8_AUTH_TOKEN");
        }
    }

    #[test]
    fn default_http_servers_substitute_lume_shim_for_stdio_only() {
        let reg = crate::mcp_registry::McpRegistry::load();
        // lume is an enabled_by_default HTTP registry server. For a stdio-only
        // provider: disable its native entry, substitute the shim when present.
        let (shims, disable, _n) =
            default_http_servers_for_stdio_only(&reg, &[], &|n| n == "lume-mcp.py");
        assert!(disable.iter().any(|d| d == "lume"), "lume native disabled: {disable:?}");
        assert!(shims.iter().any(|s| s == "lume-mcp.py"), "shim substituted: {shims:?}");
        // No shim available → disabled (dropped), nothing substituted.
        let (shims2, disable2, _) = default_http_servers_for_stdio_only(&reg, &[], &|_| false);
        assert!(disable2.iter().any(|d| d == "lume"));
        assert!(!shims2.iter().any(|s| s == "lume-mcp.py"));
        // Already opted out (binary absent) → skipped entirely.
        let (shims3, disable3, _) =
            default_http_servers_for_stdio_only(&reg, &["lume".to_string()], &|_| true);
        assert!(!disable3.iter().any(|d| d == "lume"));
        assert!(!shims3.iter().any(|s| s == "lume-mcp.py"));
    }

    #[test]
    fn stdio_only_provider_wires_lume_via_shim_not_httpurl() {
        // The entry.rs outcome for antigravity: lume disabled (native off) + the
        // lume-mcp.py stdio shim in the tool list. The Gemini config must carry
        // a lume-mcp command entry and emit NO httpUrl (what broke #161).
        let gemini = generate_json_config_styled_disabled(
            &["lume-mcp.py".to_string()],
            "/opt/mcp-venv/bin/python3",
            "",
            &["lume".to_string()],
        );
        assert!(!gemini.contains("httpUrl"), "no httpUrl for a stdio-only provider: {gemini}");
        assert!(gemini.contains("lume-mcp"), "lume shim wired: {gemini}");
    }

    #[test]
    fn test_docker_binds() {
        use tempfile::tempdir;
        let dir = tempdir().unwrap();
        let host_path = dir.path().to_str().unwrap().to_string();
        let config = Config {
            mounts: vec![
                Mount {
                    host: "C:/nonexistent/path/that/does/not/exist".to_string(),
                    container: "/workspace/foo".to_string(),
                    mode: None,
                },
                Mount {
                    host: host_path.clone(),
                    container: "/container/bar".to_string(),
                    mode: Some("ro".to_string()),
                },
            ],
            ..Config::default()
        };
        let binds = config.docker_binds();
        // Non-existent host path is silently skipped
        assert_eq!(binds.len(), 1);
        assert_eq!(binds[0], format!("{}:/container/bar:ro", host_path));
    }

    #[test]
    fn test_container_env_static_vars() {
        let mut vars = HashMap::new();
        vars.insert("FOO".to_string(), "bar".to_string());
        vars.insert("BAZ".to_string(), "qux".to_string());
        let config = Config {
            env: EnvSection {
                vars,
                env_imports: vec![],
            },
            ..Config::default()
        };
        let env = config.container_env();
        assert!(env.contains(&"FOO=bar".to_string()));
        assert!(env.contains(&"BAZ=qux".to_string()));
    }

    #[test]
    fn test_last_session_id_from_table() {
        let config = Config {
            last_session: Some(LastSession {
                last_session_id: Some("abc-123".to_string()),
                last_session_file: None,
                last_session_updated: None,
                last_session_when: None,
            }),
            ..Config::default()
        };
        assert_eq!(config.last_session_id(), Some("abc-123"));
    }

    #[test]
    fn test_last_session_id_from_bare() {
        let config = Config {
            last_session_id_bare: Some("bare-456".to_string()),
            ..Config::default()
        };
        assert_eq!(config.last_session_id(), Some("bare-456"));
    }

    #[test]
    fn test_last_session_id_table_takes_precedence() {
        let config = Config {
            last_session: Some(LastSession {
                last_session_id: Some("table-id".to_string()),
                last_session_file: None,
                last_session_updated: None,
                last_session_when: None,
            }),
            last_session_id_bare: Some("bare-id".to_string()),
            ..Config::default()
        };
        assert_eq!(config.last_session_id(), Some("table-id"));
    }

    #[test]
    fn test_empty_toml_defaults() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.workspace_mount_mode, "root");
        assert!(config.mcp_tools.is_empty());
        assert!(config.mounts.is_empty());
        assert_eq!(config.gateway_auto_start, None);
    }

    #[test]
    fn test_load_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".nemesis8.toml");
        std::fs::write(
            &path,
            r#"
workspace_mount_mode = "named"
mcp_tools = ["calculate.py"]
"#,
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.workspace_mount_mode, "named");
        assert_eq!(config.mcp_tools, vec!["calculate.py"]);
    }

    #[test]
    fn test_load_or_default_missing_file() {
        let config = Config::load_or_default(Path::new("/nonexistent/.nemesis8.toml"));
        assert_eq!(config.workspace_mount_mode, "root");
    }

    #[test]
    fn test_find_config() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("sub/deep");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(dir.path().join(".nemesis8.toml"), "").unwrap();

        let found = Config::find(&child);
        assert!(found.is_some());
        assert_eq!(found.unwrap(), dir.path().join(".nemesis8.toml"));
    }

    #[test]
    fn test_update_last_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "workspace_mount_mode = \"root\"\n").unwrap();

        Config::update_last_session(&path, "test-session-id").unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("test-session-id"));
        assert!(content.contains("[last_session]"));
    }

    #[test]
    fn test_parse_full_real_config() {
        let toml_str = r#"
workspace_mount_mode = "named"
mcp_tools = ["agent-chat.py", "gnosis-crawl.py", "calculate.py"]

[env]
BLENDER_BRIDGE_URL = "http://host.docker.internal:8787"
CODEX_GATEWAY_SESSION_DIRS = "/opt/nemesis8/.codex/sessions"
env_imports = ["SERVICE_ENGINE_URL", "SECOND_SERVICE_KEY"]

[[mounts]]
host = "C:/Users/kord/Code/gnosis/myoo"
container = "/workspace/myoo"

[[mounts]]
host = "C:/Users/kord/Code/gnosis/meditation"
container = "/workspace/meditation"

LAST_SESSION = "019c7d80-f629-7452-b38c-ac4ab228d44d"

[last_session]
last_session_id = "019c7d80-f629-7452-b38c-ac4ab228d44d"
last_session_updated = "2026-02-26T06:39:20Z"
last_session_when = "exit"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.mcp_tools.len(), 3);
        assert_eq!(
            config.env.vars.get("BLENDER_BRIDGE_URL").unwrap(),
            "http://host.docker.internal:8787"
        );
        assert_eq!(config.env.env_imports.len(), 2);
        assert_eq!(config.mounts.len(), 2);
        assert_eq!(
            config.last_session_id(),
            Some("019c7d80-f629-7452-b38c-ac4ab228d44d")
        );
    }

    #[test]
    fn test_generate_codex_config_empty_tools() {
        let output = generate_codex_config(&[], "/opt/mcp-venv/bin/python3");
        assert!(output.contains("mcp_servers"));
        // Should still be valid TOML, just with no sub-entries
    }

    // --- provider capability adaptation + validation (n8 mcp test core) ---

    #[test]
    fn opencode_inject_is_schema_valid() {
        // Regression: injecting hyperia into opencode used to write the gemini
        // httpUrl shape, which fails opencode's strict config validation and
        // bricks its startup ("Missing key mcp.hyperia.enabled").
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("opencode.json");
        std::fs::write(&p, "{}").unwrap();
        inject_hyperia_server(&p, "json", "mcp", "opencode", "http://h:9800/mcp").unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(doc["mcp"]["hyperia"]["type"], "remote");
        assert_eq!(doc["mcp"]["hyperia"]["enabled"], true);
        assert_eq!(doc["mcp"]["hyperia"]["url"], "http://h:9800/mcp");
        let problems = validate_provider_config(
            "json",
            "opencode",
            "mcp",
            false,
            &std::fs::read_to_string(&p).unwrap(),
        );
        assert!(problems.is_empty(), "unexpected problems: {problems:?}");
    }

    #[test]
    fn gemini_httpurl_shape_fails_opencode_validation() {
        // The exact broken shape seen live in /opt/nemesis8/opencode/opencode.json.
        let content = r#"{"mcp":{"hyperia":{"headers":{"Authorization":"Bearer x"},"httpUrl":"http://h:9800/mcp"}}}"#;
        let problems = validate_provider_config("json", "opencode", "mcp", false, content);
        assert!(
            problems.iter().any(|p| p.contains("type local|remote")),
            "should flag missing/invalid type: {problems:?}"
        );
        assert!(
            problems.iter().any(|p| p.contains("enabled")),
            "should flag missing enabled: {problems:?}"
        );
    }

    #[test]
    fn adapt_substitutes_stdio_shims_for_http_servers() {
        let reg = crate::mcp_registry::McpRegistry::load();
        assert!(reg.get("hyperia").is_some(), "embedded registry has hyperia");
        assert!(reg.get("meridian").is_some(), "embedded registry has meridian");
        let tools = vec![
            "hyperia".to_string(),
            "meridian".to_string(),
            "calculate.py".to_string(),
            "http://example.com/mcp".to_string(),
        ];
        let shim_exists =
            |n: &str| n == "hyperia-mcp.py" || n == "meridian-mcp.py";
        let (adapted, notes) = adapt_tools_http_unsupported(&tools, &reg, &shim_exists);
        assert_eq!(
            adapted,
            vec!["hyperia-mcp.py", "meridian-mcp.py", "calculate.py"],
            "notes: {notes:?}"
        );
        // raw URL dropped with a note, both substitutions noted
        assert!(notes.iter().any(|n| n.contains("example.com")));
        assert!(notes.iter().filter(|n| n.contains("substituting")).count() >= 2);
    }

    #[test]
    fn one_hyperia_client_per_agent() {
        let both = vec!["hyperia".to_string(), "hyperia-mcp.py".to_string(), "ask".to_string()];
        let (kept, note) = dedupe_hyperia_clients(both);
        assert_eq!(kept, vec!["hyperia-mcp.py", "ask"]);
        assert!(note.is_some());
        // Either one alone is left alone, silently.
        let (kept, note) = dedupe_hyperia_clients(vec!["hyperia".to_string()]);
        assert_eq!(kept, vec!["hyperia"]);
        assert!(note.is_none());
        let (kept, note) = dedupe_hyperia_clients(vec!["hyperia-mcp.py".to_string()]);
        assert_eq!(kept, vec!["hyperia-mcp.py"]);
        assert!(note.is_none());
    }

    #[test]
    fn adapt_dedups_when_shim_already_selected() {
        // User picked BOTH the native server and its shim (the old workaround):
        // substitution must not produce a duplicate entry.
        let reg = crate::mcp_registry::McpRegistry::load();
        let tools = vec!["hyperia".to_string(), "hyperia-mcp.py".to_string()];
        let shim_exists = |n: &str| n == "hyperia-mcp.py";
        let (adapted, _) = adapt_tools_http_unsupported(&tools, &reg, &shim_exists);
        assert_eq!(adapted, vec!["hyperia-mcp.py"]);
    }

    #[test]
    fn validate_flags_httpurl_for_http_unsupported_provider() {
        // antigravity's failure signature: an httpUrl entry it can't parse.
        let content =
            r#"{"mcpServers":{"hyperia":{"httpUrl":"http://h:9800/mcp","headers":{}}}}"#;
        let problems =
            validate_provider_config("json", "gemini", "mcpServers", true, content);
        assert!(
            problems.iter().any(|p| p.contains("httpUrl")),
            "should flag httpUrl: {problems:?}"
        );
    }
}

#[cfg(test)]
mod remote_gateway_tests {
    use super::*;

    #[test]
    fn default_token_env_is_upper_snake_of_the_name() {
        assert_eq!(RemoteGateway::default_token_env("nemesis"), "NEMESIS8_TOKEN_NEMESIS");
        assert_eq!(RemoteGateway::default_token_env(" lab-box.2 "), "NEMESIS8_TOKEN_LAB_BOX_2");
        let r = RemoteGateway {
            name: "nemesis".into(),
            url: "http://nemesis.local:9801/".into(),
            token: None,
            token_env: Some("MY_TOKEN".into()),
        };
        assert_eq!(r.token_env_name(), "MY_TOKEN");
        assert_eq!(r.base_url(), "http://nemesis.local:9801");
    }

    #[test]
    fn remote_hosts_dedups_and_names_the_single_remote_by_its_host() {
        let mut c = Config::default();
        c.remotes = vec![
            RemoteGateway { name: "nemesis".into(), url: "http://nemesis.local:9801/".into(), token: None, token_env: None },
            RemoteGateway { name: "nemesis".into(), url: "http://dup:1".into(), token: None, token_env: None },
            RemoteGateway { name: " ".into(), url: "http://blank:1".into(), token: None, token_env: None },
        ];
        c.remote = Some("https://lab.example.com:9801/".into());
        c.remote_token = Some("abc".into());
        let hosts = c.remote_hosts();
        let names: Vec<&str> = hosts.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, vec!["nemesis", "lab.example.com"]);
        assert_eq!(hosts[0].url, "http://nemesis.local:9801");
        assert_eq!(hosts[1].url, "https://lab.example.com:9801");
        assert_eq!(hosts[1].token.as_deref(), Some("abc"));

        // The single `remote` already listed under [[remotes]] is not doubled.
        c.remote = Some("http://nemesis.local:9801".into());
        assert_eq!(c.remote_hosts().len(), 1);
    }

    #[test]
    fn write_and_remove_remote_round_trip_without_touching_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "provider = \"codex\"\n\n[integrations]\nhyperia = true\n").unwrap();
        let a = RemoteGateway { name: "a".into(), url: "http://a:9801/".into(), token: None, token_env: Some("NEMESIS8_TOKEN_A".into()) };
        let b = RemoteGateway { name: "b".into(), url: "http://b:9801".into(), token: Some("inline".into()), token_env: None };
        Config::write_remote_at(&path, &a).unwrap();
        Config::write_remote_at(&path, &b).unwrap();
        // Replacing by name keeps the order and the other entry.
        let a2 = RemoteGateway { url: "http://a2:9801".into(), ..a.clone() };
        Config::write_remote_at(&path, &a2).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("provider = \"codex\""), "{text}");
        assert!(text.contains("hyperia = true"), "{text}");
        let parsed: Config = toml::from_str(&text).unwrap();
        let hosts = parsed.remote_hosts();
        assert_eq!(hosts.len(), 2, "{text}");
        assert_eq!(hosts[0].name, "a");
        assert_eq!(hosts[0].url, "http://a2:9801");
        assert_eq!(hosts[0].token_env.as_deref(), Some("NEMESIS8_TOKEN_A"));
        assert!(hosts[0].token.is_none(), "no token is written for a keychain-backed entry");
        assert_eq!(hosts[1].token.as_deref(), Some("inline"));

        assert!(Config::remove_remote_at(&path, "a").unwrap());
        assert!(!Config::remove_remote_at(&path, "a").unwrap());
        let parsed: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.remote_hosts().iter().map(|h| h.name.clone()).collect::<Vec<_>>(), vec!["b"]);
    }
}

#[cfg(test)]
mod build_prefs_tests {
    use super::*;

    #[test]
    fn empty_and_missing_files_return_default_first_run_and_lume_default_true() {
        let dir = tempfile::tempdir().unwrap();
        let missing_global = dir.path().join("missing_global.toml");
        let missing_local = dir.path().join("missing_local.toml");

        let (prefs, info) =
            Config::load_build_prefs_from(&missing_global, Some(&missing_local));
        assert_eq!(prefs, BuildPrefs::default_first_run());
        assert!(prefs.lume);
        assert!(prefs.native);
        assert!(!prefs.rust && !prefs.gpu && !prefs.ffmpeg && !prefs.glint);
        assert_eq!(
            prefs.providers,
            crate::provider_registry::ProviderRegistry::builtin_names()
        );
        assert!(!info.from_global);
        assert!(!info.seeded_from_workspace);
        assert!(!info.sanitized_opencode_conflict);

        // Empty existing files also yield default_first_run without claiming global/workspace seed.
        let empty_global = dir.path().join("empty_global.toml");
        let empty_local = dir.path().join("empty_local.toml");
        std::fs::write(&empty_global, "# just a comment\n").unwrap();
        std::fs::write(&empty_local, "provider = \"claude\"\n").unwrap();
        let (prefs2, info2) =
            Config::load_build_prefs_from(&empty_global, Some(&empty_local));
        assert_eq!(prefs2, BuildPrefs::default_first_run());
        assert!(!info2.from_global);
        assert!(!info2.seeded_from_workspace);

        // Config::default() and serde default lume = true + INCLUDE_LUME build arg.
        let cfg_default = Config::default();
        assert!(cfg_default.lume);
        assert_eq!(
            cfg_default.docker_build_args().get("INCLUDE_LUME").map(String::as_str),
            Some("true")
        );
        let parsed_empty: Config = toml::from_str("").unwrap();
        assert!(parsed_empty.lume);
    }

    #[test]
    fn legacy_workspace_seeds_when_global_has_no_build_keys() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("config.toml");
        let local = dir.path().join(".nemesis8.toml");

        // Global exists with unrelated settings only.
        std::fs::write(&global, "provider = \"codex\"\n\n[integrations]\nhyperia = true\n").unwrap();
        // Workspace has legacy build settings.
        std::fs::write(
            &local,
            "rust = true\nffmpeg = true\nproviders = [\"codex\", \"claude\"]\n",
        )
        .unwrap();

        let (prefs, info) = Config::load_build_prefs_from(&global, Some(&local));
        assert!(!info.from_global);
        assert!(info.seeded_from_workspace);
        assert!(!info.sanitized_opencode_conflict);
        assert!(prefs.lume, "unset keys inherit default_first_run");
        assert!(prefs.native, "unset native stays true from default_first_run");
        assert!(prefs.rust);
        assert!(prefs.ffmpeg);
        assert_eq!(prefs.providers, vec!["claude".to_string(), "codex".to_string()]);

        // If workspace specifies build keys matching default_first_run, seeded_from_workspace is false.
        let local_same = dir.path().join("same.toml");
        std::fs::write(&local_same, "lume = true\nnative = true\n").unwrap();
        let (prefs_same, info_same) = Config::load_build_prefs_from(&global, Some(&local_same));
        assert_eq!(prefs_same, BuildPrefs::default_first_run());
        assert!(!info_same.seeded_from_workspace);
    }

    #[test]
    fn global_overrides_workspace_once_saved() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("config.toml");
        let local = dir.path().join(".nemesis8.toml");

        std::fs::write(
            &local,
            "rust = true\ngpu = true\nproviders = [\"grok\"]\n",
        )
        .unwrap();

        // Save global prefs with rust=false, glint=true.
        let saved = BuildPrefs {
            lume: false,
            native: true,
            rust: false,
            gpu: false,
            ffmpeg: false,
            glint: true,
            providers: vec!["claude".to_string(), "codex".to_string()],
        };
        Config::save_build_prefs_to(&global, &saved).unwrap();

        let (loaded, info) = Config::load_build_prefs_from(&global, Some(&local));
        assert!(info.from_global);
        assert!(!info.seeded_from_workspace, "workspace ignored once global has build keys");
        assert_eq!(loaded, saved);
    }

    #[test]
    fn sanitizes_opencode_and_opencode2_conflict_on_load_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("config.toml");
        std::fs::write(
            &global,
            "providers = [\"opencode2\", \"claude\", \"opencode\", \"claude\"]\n",
        )
        .unwrap();

        let (loaded, info) = Config::load_build_prefs_from(&global, None);
        assert!(info.from_global);
        assert!(info.sanitized_opencode_conflict);
        assert_eq!(loaded.providers, vec!["claude".to_string(), "opencode".to_string()]);

        // Saving an unsanitized BuildPrefs writes only the sanitized list.
        let out_path = dir.path().join("saved.toml");
        let dirty = BuildPrefs {
            providers: vec![
                "opencode2".to_string(),
                "opencode".to_string(),
                "antigravity".to_string(),
            ],
            ..BuildPrefs::default_first_run()
        };
        Config::save_build_prefs_to(&out_path, &dirty).unwrap();
        let raw = std::fs::read_to_string(&out_path).unwrap();
        assert!(!raw.contains("opencode2"), "opencode2 must be stripped on save: {raw}");
        let (reloaded, info2) = Config::load_build_prefs_from(&out_path, None);
        assert!(!info2.sanitized_opencode_conflict);
        assert_eq!(
            reloaded.providers,
            vec!["antigravity".to_string(), "opencode".to_string()]
        );
    }

    #[test]
    fn save_build_prefs_preserves_comments_env_mounts_and_remotes() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("nested").join("config.toml");
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();

        let seed = r#"# User's global nemesis8 configuration — keep this header!
provider = "claude" # inline comment preserved
gateway_auto_start = true

[env]
# Custom env comment
HYPERIA_URL = "http://host.docker.internal:9800"
env_imports = ["OPENAI_API_KEY"]

[[mounts]]
host = "/opt/data"
container = "/workspace/data"
mode = "ro"

[[remotes]]
name = "lab"
url = "http://lab.local:9801"
"#;
        std::fs::write(&global, seed).unwrap();

        let prefs = BuildPrefs {
            lume: true,
            native: false,
            rust: true,
            gpu: false,
            ffmpeg: true,
            glint: true,
            providers: vec!["claude".to_string(), "opencode2".to_string()],
        };
        Config::save_build_prefs_to(&global, &prefs).unwrap();

        let text = std::fs::read_to_string(&global).unwrap();
        assert!(text.contains("# User's global nemesis8 configuration — keep this header!"), "{text}");
        assert!(text.contains("# inline comment preserved"), "{text}");
        assert!(text.contains("# Custom env comment"), "{text}");
        assert!(text.contains("HYPERIA_URL = \"http://host.docker.internal:9800\""), "{text}");

        // Full Config round-trips cleanly with [env], [[mounts]], and [[remotes]] intact.
        let cfg: Config = toml::from_str(&text).expect("valid Config TOML after save");
        assert_eq!(cfg.provider.0, "claude");
        assert_eq!(cfg.gateway_auto_start, Some(true));
        assert_eq!(cfg.env.env_imports, vec!["OPENAI_API_KEY".to_string()]);
        assert_eq!(cfg.mounts.len(), 1);
        assert_eq!(cfg.mounts[0].container, "/workspace/data");
        assert_eq!(cfg.remotes.len(), 1);
        assert_eq!(cfg.remotes[0].name, "lab");
        assert!(cfg.lume && !cfg.native && cfg.rust && !cfg.gpu && cfg.ffmpeg && cfg.glint);

        let (reloaded, info) = Config::load_build_prefs_from(&global, None);
        assert!(info.from_global);
        assert_eq!(reloaded, prefs);
    }

    #[test]
    fn export_reasoning_summaries_defaults_none_and_merges_workspace_over_home() {
        let dir = tempfile::tempdir().unwrap();
        let home_cfg = dir.path().join("home.toml");
        let local_cfg = dir.path().join("local.toml");

        let bare: Config = toml::from_str("").unwrap();
        assert_eq!(bare.export_reasoning_summaries, None);

        let home_false: Config = toml::from_str("export_reasoning_summaries = false\n").unwrap();
        assert_eq!(home_false.export_reasoning_summaries, Some(false));

        std::fs::write(&home_cfg, "export_reasoning_summaries = false\n").unwrap();
        std::fs::write(&local_cfg, "export_reasoning_summaries = true\n").unwrap();

        let home_val: toml::Value =
            toml::from_str(&std::fs::read_to_string(&home_cfg).unwrap()).unwrap();
        let local_val: toml::Value =
            toml::from_str(&std::fs::read_to_string(&local_cfg).unwrap()).unwrap();
        let mut merged = home_val.as_table().unwrap().clone();
        for (k, v) in local_val.as_table().unwrap() {
            merged.insert(k.clone(), v.clone());
        }
        let cfg: Config = toml::Value::Table(merged).try_into().unwrap();
        assert_eq!(cfg.export_reasoning_summaries, Some(true));
    }
}

#[cfg(test)]
mod cleanup_config_tests {
    use super::*;

    #[test]
    fn save_cleanup_config_preserves_comments_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("config.toml");
        let seed = r#"# Global nemesis8 config — keep me!
provider = "claude"

[env]
HYPERIA_URL = "http://host.docker.internal:9800"
"#;
        std::fs::write(&global, seed).unwrap();

        let saved = CleanupConfig {
            auto: false,
            min_free_gb: 80,
            stopped_max_age_hours: 12,
            idle_max_age_hours: 48,
            prune_images: true,
            unused_image_max_age_hours: 96,
            prune_build_cache: false,
        };
        Config::save_cleanup_config_to(&global, &saved).unwrap();

        let text = std::fs::read_to_string(&global).unwrap();
        assert!(text.contains("# Global nemesis8 config — keep me!"), "{text}");
        assert!(text.contains("HYPERIA_URL = \"http://host.docker.internal:9800\""), "{text}");
        assert!(text.contains("[cleanup]"), "{text}");

        let reloaded = Config::load_cleanup_config_from(&global, None);
        assert_eq!(reloaded, saved);
    }

    #[test]
    fn load_cleanup_config_overlays_workspace_over_global() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global.toml");
        let local = dir.path().join("local.toml");
        std::fs::write(&global, "[cleanup]\nmin_free_gb = 60\nauto = false\n").unwrap();
        std::fs::write(&local, "[cleanup]\nmin_free_gb = 100\n").unwrap();

        let loaded = Config::load_cleanup_config_from(&global, Some(&local));
        assert!(!loaded.auto);
        assert_eq!(loaded.min_free_gb, 100);
        assert_eq!(loaded.unused_image_max_age_hours, 72);
        assert!(loaded.prune_build_cache);
    }
}
