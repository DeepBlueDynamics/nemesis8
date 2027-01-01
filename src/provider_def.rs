use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Complete definition of an AI CLI provider, loaded from TOML.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProviderDef {
    pub provider: ProviderSpec,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProviderSpec {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Glyph shown next to the provider in the entry banner / UI lists.
    #[serde(default)]
    pub emoji: Option<String>,
    pub binary: String,
    #[serde(default)]
    pub script: Option<String>,
    #[serde(default)]
    pub install_package: Option<String>,
    /// Install-time behavior knobs. `default = false` keeps the provider OUT
    /// of the default image build (still installable by listing it in
    /// config `providers`). Used when an upstream installer is broken against
    /// our base image (hermes: requires Node >=26, whose binary cannot run
    /// on the bookworm base — 2026-08-19).
    #[serde(default)]
    pub install: InstallSpec,
    /// Flag that tells the CLI which directory is the workspace, passed as
    /// `<flag> <workspace_root>` at launch. Needed for agents that otherwise
    /// sandbox file writes to their own session dir instead of the mounted
    /// project (e.g. antigravity's `--add-dir`). Omit when the CLI already uses
    /// its cwd as the workspace.
    #[serde(default)]
    pub workspace_flag: Option<String>,

    /// One-line hint shown under the model picker in the new-session modal —
    /// data-driven UI text fed from the provider's config. e.g. opencode's
    /// "listed models are local Ollama; pick any other inside opencode". Omit
    /// for no hint.
    #[serde(default)]
    pub picker_hint: Option<String>,

    pub config_dir: ConfigDirSpec,
    #[serde(default)]
    pub prompt: PromptSpec,
    #[serde(default)]
    pub system_prompt: SystemPromptSpec,
    #[serde(default)]
    pub danger: DangerSpec,
    #[serde(default)]
    pub model: ModelSpec,
    #[serde(default)]
    pub api_keys: ApiKeySpec,
    #[serde(default)]
    pub validation: ValidationSpec,
    #[serde(default)]
    pub env_overrides: HashMap<String, String>,
    #[serde(default)]
    pub hooks: HooksSpec,
    #[serde(default)]
    pub login: LoginSpec,
    /// Settings merged into the provider's generated config EVERY session (not
    /// just danger mode). Used to pin provider-level defaults — e.g. pi's
    /// `defaultProvider` so a multi-backend agent doesn't fall back to a
    /// backend whose API is unavailable (pi was defaulting to Anthropic). JSON
    /// object, shallow-merged over the generated config.
    #[serde(default)]
    pub config_defaults: Option<serde_json::Value>,
    /// Generic local-daemon model enumeration into the agent's config (see
    /// LocalModelsSpec). Pairs with model.local_daemon_env (the daemon URL).
    #[serde(default)]
    pub local_models: Option<LocalModelsSpec>,
    /// Backend-server capability: how to run this provider as a long-lived
    /// server a desktop / remote client connects to (Hermes: `hermes serve`),
    /// launched via `n8 --provider <p> serve-backend`. Omit for providers that
    /// have no backend server. See ServeSpec.
    #[serde(default)]
    pub serve: Option<ServeSpec>,
    /// Credential-gated hosted model backends surfaced independently of local
    /// daemons and emitted via `{env:KEY}` references (never raw secrets).
    #[serde(default)]
    pub credentialed_models: Vec<CredentialedModelProviderSpec>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ConfigDirSpec {
    pub path: String,
    pub format: String,
    pub filename: String,
    /// Refuse launch if config generation fails (e.g. required bundled plugins).
    #[serde(default)]
    pub required: bool,
    #[serde(default = "default_mcp_key")]
    pub mcp_key: String,
    /// Remote (socket) MCP server shape for JSON-config agents, since they
    /// disagree: `gemini` (default) emits `httpUrl`+`headers` (gemini-cli,
    /// qwen, antigravity); `claude` emits `type`+`url`+`headers` (claude-code).
    /// The TOML path uses `type`+`url` plus the headers table named by
    /// `mcp_headers_key` below.
    #[serde(default = "default_mcp_http_style")]
    pub mcp_http_style: String,
    /// TOML-config agents disagree on the socket-server headers table name:
    /// codex reads `http_headers`; grok reads ONLY `headers` (its MCP client
    /// silently ignores `http_headers`, so auth never attaches — reads work,
    /// writes 401). This was hardcoded to codex's key in the shared TOML
    /// writer until 2026-08; per-provider now. Default: codex's `http_headers`.
    #[serde(default = "default_mcp_headers_key")]
    pub mcp_headers_key: String,
    /// Emit header env values as `${VAR}` references instead of resolving the
    /// value at config-gen. Only for providers whose MCP client expands env
    /// refs in header values (grok does; codex does NOT — it sends the literal
    /// string). Reference form survives token rotation across restarts and
    /// keeps secrets out of the written config. Default false (literal).
    #[serde(default)]
    pub mcp_header_env_reference: bool,
    /// Codex-family (TOML) only: emit `bearer_token_env_var = "<VAR>"` on the
    /// socket MCP entry and DROP the literal Authorization header, so Codex
    /// reads the bearer from this env var at runtime. Every container shares one
    /// HOME (`/opt/nemesis8`) and thus one `~/.codex/config.toml`; writing the
    /// literal per-pane token there means the last container to start clobbers
    /// the others' Hyperia identity. A reference to a per-container env var
    /// keeps the shared file identity-free. (codex sends `${VAR}` in headers
    /// literally, so this dedicated key — not `mcp_header_env_reference` — is
    /// its mechanism.)
    #[serde(default)]
    pub mcp_bearer_env_var: Option<String>,
    /// Codex-family (TOML) only: emit `default_tools_approval_mode = "<mode>"`
    /// (e.g. "approve") on the socket MCP entry. A danger-mode run sets Codex's
    /// approval policy to "never"; without annotations Codex then REJECTS the
    /// server's tools instead of asking, so Hyperia's whoami etc. fail with
    /// "requires approval, but approval policy is never". The server enforces
    /// its own consent, so approving pass-through is safe.
    #[serde(default)]
    pub mcp_approval_mode: Option<String>,
    /// Merge the MCP servers table into an existing config file instead of
    /// overwriting it. Needed when the CLI keeps its OWN state in the same file
    /// (grok: [cli]/[marketplace]). Default false — codex regenerates a
    /// clean config each session, which keeps them immune to the CLI persisting
    /// a value its next version can't parse (the codex `model_availability_nux`
    /// schema-drift breakage). Only opt in when the file is co-owned.
    #[serde(default)]
    pub merge: bool,
    /// The agent's MCP client can't handle HTTP/socket servers (no `httpUrl`
    /// support). When true, native HTTP registry servers (e.g. the `hyperia`
    /// registry server) and raw URL servers are dropped from this agent's
    /// generated config — they'd emit as `httpUrl` and the agent rejects them
    /// ("no connector can handle spec"). Stdio servers (incl. the hyperia-mcp
    /// shim) and `.py`/binary tools are kept. Set for antigravity, whose Gemini-
    /// inherited config schema includes `httpUrl` but whose connector doesn't
    /// implement it. Flip back to false if the agent gains HTTP support.
    #[serde(default)]
    pub http_mcp_unsupported: bool,
    /// Per-server schema-cache subdir under this config dir (e.g. antigravity's
    /// `<path>/mcp/<server>/`). When a tool is deleted, n8 purges
    /// `<path>/<cache_subdir>/<server>` so stale cached tool-schemas don't
    /// linger as ghosts. Empty (default) = the provider has no such cache.
    #[serde(default)]
    pub cache_subdir: String,
    /// Config locations this provider WROTE in a past version but no longer
    /// uses, relative to the container HOME. config-gen deletes them each
    /// session so a path migration doesn't strand an orphan the agent still
    /// reads/merges (e.g. antigravity's old `.gemini/config/mcp_config.json`
    /// after its config moved to `.gemini/antigravity-cli/`). Covers the common
    /// "provider moved its files" case declaratively — no per-provider Rust.
    #[serde(default)]
    pub legacy_paths: Vec<String>,
    /// Additional locations (relative to the container HOME) the SAME generated
    /// config is mirrored to after it's written. Unlike `legacy_paths` (deleted),
    /// these are kept in sync with the live config. Needed for antigravity, which
    /// still MERGES `~/.gemini/config/mcp_config.json` (the gemini-global path) in
    /// addition to its own `.gemini/antigravity-cli/` dir — and on Windows its
    /// execution sandbox reads ONLY that mirrored copy, so deleting it leaves tools
    /// registered in the UI but invisible to the sandbox. Mirroring the CURRENT
    /// config (rather than sweeping) keeps the sandbox in sync and can't strand
    /// stale servers (the write truncates). Empty (default) = no mirroring.
    #[serde(default)]
    pub mirror_paths: Vec<String>,
    /// File (in the config dir) where this agent reads a per-tool MCP permission
    /// **allowlist** at startup. When set, config-gen pre-fills it with one entry
    /// per MCP server so tools are callable from the first token. Needed for agy,
    /// which loads `permissions.allow` once at launch — without pre-population,
    /// connected MCP tools error "not enabled for server" and mid-session grants
    /// don't reload. Empty (default) = the agent doesn't gate MCP this way.
    #[serde(default)]
    pub mcp_allowlist_file: String,
    /// JSON pointer to the allowlist array inside `mcp_allowlist_file`.
    #[serde(default = "default_mcp_allowlist_pointer")]
    pub mcp_allowlist_pointer: String,
    /// Template for each allowlist entry; `{server}` is replaced with the MCP
    /// server name (e.g. agy's `mcp({server}/*)` = allow all tools on a server).
    #[serde(default = "default_mcp_allowlist_entry")]
    pub mcp_allowlist_entry: String,
    /// Some agents (claude-code) read project-scoped MCP servers from a file in
    /// the WORKSPACE root — `<workspace>/.mcp.json` — NOT from the config-dir
    /// settings file's `mcp_key`. When set, config-gen writes the generated
    /// `{"mcpServers": {...}}` to `<workspace>/<mcp_project_file>` and sets
    /// `enableAllProjectMcpServers: true` in the settings file so the agent
    /// auto-trusts them (no interactive approval). The user's original file is
    /// backed up and restored on exit by the session .mcp.json guard. Empty
    /// (default) = servers go in the settings file under `mcp_key` (normal case).
    #[serde(default)]
    pub mcp_project_file: String,
    /// Optional env var holding an in-memory JSON overlay applied by the CLI
    /// after reading its config file (e.g. `OPENCODE_CONFIG_CONTENT`). Keeps
    /// per-session credentialed providers and model picks isolated off shared volumes.
    #[serde(default)]
    pub overlay_env: Option<String>,
    /// Optional env var pointing the CLI at a container-local config directory
    /// instead of the shared `/opt/nemesis8/<path>` volume (e.g. OpenCode's
    /// `OPENCODE_CONFIG_DIR`). When set, `nemesis8-entry` creates a container-local
    /// config directory (`/var/lib/nemesis8/config/<path>` unless the env var is
    /// already set), seeds user-authored files and non-generated settings from
    /// `/opt/nemesis8/<path>` read-only, exports this env var, and writes all
    /// generated session config (`mcp`, `permission`, local models, managed
    /// system prompt) into the isolated directory so concurrent containers never
    /// clobber each other's MCP servers, agent identity/tokens, or prompts.
    #[serde(default)]
    pub isolated_config_env: Option<String>,
    /// Optional env var pointing the CLI's runtime daemon/lock state at a
    /// container-local state root instead of shared `/opt/nemesis8/.local/state`
    /// (e.g. `XDG_STATE_HOME` -> `/var/lib/nemesis8/state` for OpenCode 2.x's
    /// managed `opencode/service.json` and `tui/tabs.json`), while leaving
    /// `HOME=/opt/nemesis8` (`~/.local/share/...`) shared for persistent auth and
    /// session databases. Set by both `docker.rs` (`build_env`) and `entry.rs`
    /// (set-if-unset) so host-only and image-only updates both isolate state.
    #[serde(default)]
    pub isolated_state_env: Option<String>,
    /// Relative file paths under the shared state home (`/opt/nemesis8/.local/state`)
    /// seeded into `isolated_state_env` at container boot and synced back on exit
    /// (e.g. `["opencode/model.json"]` so user recent/favorite model choices persist
    /// across containers without sharing daemon lockfiles like `service.json`).
    #[serde(default)]
    pub isolated_state_seed_files: Vec<String>,
}

/// Container-local root under which `isolated_config_env` directories live
/// (`/var/lib/nemesis8/config/<path>`). Sits on the container overlay rootfs
/// (persisting across `docker stop`/`start` and `n8 attach`, deleted on
/// `docker rm`, and never shared across containers).
pub const CONTAINER_ISOLATED_CONFIG_ROOT: &str = "/var/lib/nemesis8/config";

/// Container-local state home injected via `isolated_state_env`
/// (`/var/lib/nemesis8/state`, e.g. `XDG_STATE_HOME` so OpenCode's
/// `opencode/service.json` matches this container's network & PID namespaces).
pub const CONTAINER_ISOLATED_STATE_HOME: &str = "/var/lib/nemesis8/state";

impl ConfigDirSpec {
    /// Non-empty `isolated_config_env` name, if declared by the provider TOML.
    pub fn resolved_isolated_config_env(&self) -> Option<&str> {
        self.isolated_config_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Non-empty `isolated_state_env` name, if declared by the provider TOML.
    pub fn resolved_isolated_state_env(&self) -> Option<&str> {
        self.isolated_state_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Default container-local config directory under `isolated_config_root`
    /// (uses relative `path` when safe, falling back to `fallback_name`).
    pub fn default_isolated_config_dir(
        &self,
        isolated_config_root: &std::path::Path,
        fallback_name: &str,
    ) -> std::path::PathBuf {
        let rel = std::path::Path::new(self.path.trim());
        let safe_rel = !rel.as_os_str().is_empty()
            && rel.is_relative()
            && rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        if safe_rel {
            isolated_config_root.join(rel)
        } else {
            isolated_config_root.join(fallback_name)
        }
    }
}

fn default_mcp_allowlist_pointer() -> String {
    "/permissions/allow".to_string()
}

fn default_mcp_allowlist_entry() -> String {
    "mcp({server}/*)".to_string()
}

fn default_mcp_key() -> String {
    "mcpServers".to_string()
}

fn default_mcp_http_style() -> String {
    "gemini".to_string()
}

fn default_mcp_headers_key() -> String {
    "http_headers".to_string()
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PromptSpec {
    #[serde(default)]
    pub flag: Option<String>,
    #[serde(default)]
    pub exec_subcommand: Option<String>,
    #[serde(default)]
    pub exec_prompt_flag: Option<String>,
    #[serde(default)]
    pub interactive_subcommand: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SystemPromptSpec {
    #[serde(default)]
    pub env_var: Option<String>,
    #[serde(default = "default_source_file")]
    pub source_file: String,
    #[serde(default)]
    pub write_to_file: Option<String>,
    /// The agent-specific identity line, prepended to the embedded agent-agnostic
    /// BASE prompt at injection (e.g. "You are Codex, OpenAI's coding agent…").
    /// Lives here so the base stays shared and the per-agent bit is data-driven —
    /// no "You are Codex" baked into a prompt every agent receives.
    #[serde(default)]
    pub persona: Option<String>,
}

impl Default for SystemPromptSpec {
    fn default() -> Self {
        Self {
            env_var: None,
            source_file: default_source_file(),
            write_to_file: None,
            persona: None,
        }
    }
}

fn default_source_file() -> String {
    "PROMPT.md".to_string()
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct DangerSpec {
    #[serde(default)]
    pub flag: Option<String>,
    #[serde(default)]
    pub env_vars: Vec<String>,
    #[serde(default)]
    pub config_merge: Option<serde_json::Value>,
}

/// How to launch this provider as a backend server (Hermes: `hermes serve`).
/// entry.rs runs `<binary> <subcommand> [host_flag 127.0.0.1] [port_flag <port>]`
/// bound to container-loopback when NEMESIS8_SERVE_PORT is set; the port is then
/// reached from the host via published/tunnelled forwarding.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServeSpec {
    /// Subcommand that starts the backend server (e.g. "serve").
    pub subcommand: String,
    /// Flag to set the bind host, if the server supports it (e.g. "--host").
    #[serde(default)]
    pub host_flag: Option<String>,
    /// Flag to set the listen port, if the server supports it (e.g. "--port").
    #[serde(default)]
    pub port_flag: Option<String>,
    /// Port used when `serve-backend --port` isn't given (Hermes serve: 9119).
    pub default_port: u16,
    /// Env var the server reads its client session token from, if it has one
    /// (Hermes: `HERMES_DASHBOARD_SESSION_TOKEN` — the desktop must present the
    /// same value). When set, `serve-backend` injects a token it generates once
    /// and persists per provider, so restarts keep the desktop's saved
    /// connection working, and prints it at launch.
    #[serde(default)]
    pub session_token_env: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ModelSpec {
    #[serde(default)]
    pub flag: Option<String>,
    /// Entry also consults <PROVIDER>_DEFAULT_MODEL (e.g. OPENCODE_DEFAULT_MODEL)
    /// as a per-provider ambient default BELOW an explicit env_source pick —
    /// set it in config [env] to default one provider without leaking into the rest.
    #[serde(default = "default_model_env")]
    pub env_source: String,
    /// Default model id for this provider — used by entry.rs as the fallback
    /// when no model is picked (env_source unset). Must NOT be duplicated into
    /// env_overrides, which would clobber an explicit pick (issue #65).
    #[serde(default)]
    pub default: Option<String>,
    /// Env var holding a local model daemon's base URL (e.g. OLLAMA_HOST for
    /// Ollama). When set, n8 lists the daemon's downloaded models in the
    /// new-session modal — local models first — and entry.rs enumerates them
    /// into the provider's generated config (see local_daemon_models_key).
    /// General mechanism: any provider that fronts a local OpenAI-compatible
    /// daemon (e.g. opencode → ollama) can opt in via data, no code changes.
    #[serde(default)]
    pub local_daemon_env: Option<String>,
    /// Fallback base URL when local_daemon_env is unset (e.g. http://localhost:11434).
    #[serde(default)]
    pub local_daemon_default_url: Option<String>,
    /// Prefix applied to local model ids in the modal dropdown / the value
    /// passed as --model (e.g. "ollama/" so opencode gets `ollama/<model>`).
    #[serde(default)]
    pub local_daemon_model_prefix: Option<String>,
    /// Pass `flag` only for non-interactive (`exec_subcommand`) launches, not
    /// interactive TUI runs. Needed for CLIs like opencode 2.x whose default
    /// TUI command rejects `--model` (`opencode2 run` still accepts it).
    #[serde(default)]
    pub exec_only_flag: bool,
    /// Dotted key in the provider's generated config file (e.g. `"model"` in
    /// `opencode.json`) where `entry.rs` writes the resolved launch model — and
    /// clears it when no model is resolved so `"default (provider chooses)"`
    /// never inherits a prior explicit `-m` pick.
    #[serde(default)]
    pub config_key: Option<String>,
}

impl Default for ModelSpec {
    fn default() -> Self {
        Self {
            flag: None,
            env_source: default_model_env(),
            default: None,
            local_daemon_env: None,
            local_daemon_default_url: None,
            local_daemon_model_prefix: None,
            exec_only_flag: false,
            config_key: None,
        }
    }
}

fn default_model_env() -> String {
    "CODEX_DEFAULT_MODEL".to_string()
}

/// How entry.rs writes the local daemon's models into the in-container agent's
/// config. Fully data-driven: the file, JSON path, list shape, and the static
/// provider wrapper all come from the provider TOML — entry.rs names no
/// provider. opencode (map shape, main config file) and pi (array shape, a
/// separate models.json, compat flags) differ ONLY in these fields.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LocalModelsSpec {
    /// File (relative to config_dir.path) to write into. Empty = the provider's
    /// main config file (config_dir.filename).
    #[serde(default)]
    pub file: Option<String>,
    /// Dotted JSON path within `file` where the enumerated model list is placed
    /// (e.g. "provider.ollama.models" for opencode, "ollama.models" for pi).
    pub models_key: String,
    /// List shape: "map" → `{<id>: {name, tools:true}}` (opencode) or "array" →
    /// `[{id}]` (pi). Defaults to "map".
    #[serde(default = "default_models_shape")]
    pub shape: String,
    /// Static JSON merged into `file` before the models are injected — e.g. pi's
    /// ollama provider block (baseUrl/api/apiKey/compat). Omit when the wrapper
    /// is already supplied via config_defaults (opencode's main-file case).
    #[serde(default)]
    pub wrapper: Option<serde_json::Value>,
    /// omp only: also emit `<models_key parent>.modelOverrides.<id>.supportsTools`
    /// set from each model's REAL capability (the daemon's `/api/show` reports
    /// `capabilities` incl. "tools"). Forces omp to use the native tools API for
    /// tool-capable models instead of its name-derived in-band dialect, which
    /// silently breaks tool-calling for ids omp doesn't recognize (upstream
    /// oh-my-pi #7954/#8810). No-op for providers that leave it false.
    #[serde(default)]
    pub tool_support_from_capabilities: bool,
    /// Optional cloud model catalog (Ollama: https://ollama.com/api/tags). Cloud
    /// models run through the local daemon without being pulled, so /api/tags
    /// never lists them; entry.rs adds each catalog entry as `<name>:cloud`
    /// (`<name>:<tag>-cloud` for tagged ones). Unset = pulled models only.
    /// NEMESIS8_OLLAMA_CLOUD=0 turns it off at runtime.
    #[serde(default)]
    pub cloud_catalog_url: Option<String>,
    /// Relative path under host `$HOME` to an unencrypted OpenSSH Ed25519 key
    /// for signing requests to `cloud_catalog_url` (defaults to `.ollama/id_ed25519`
    /// when `cloud_catalog_url` targets `ollama.com`). Empty string disables.
    #[serde(default)]
    pub cloud_auth_key_path: Option<String>,
    /// Env / secret var name carrying a cloud Bearer API key (defaults to
    /// `OLLAMA_API_KEY` when `cloud_catalog_url` targets `ollama.com`).
    #[serde(default)]
    pub cloud_api_key_env: Option<String>,
    /// Local-daemon path returning signed cloud recommendations (defaults to
    /// `/api/experimental/model-recommendations` for `ollama.com`).
    #[serde(default)]
    pub cloud_recommendations_path: Option<String>,
    /// Required capability when filtering catalog/show entries that report a
    /// non-empty `capabilities` array (defaults to `completion` for `ollama.com`).
    #[serde(default)]
    pub cloud_required_capability: Option<String>,
    /// For tagged raw catalog entries `<base>:<tag>`, probe `<base>:cloud`
    /// against `<daemon>/api/show` and include when `200 OK` + capability-valid.
    #[serde(default = "default_true")]
    pub cloud_include_base_aliases: bool,
    /// Env var used to hand resolved cloud model ids from host to container
    /// without exposing the host private key (defaults to
    /// `NEMESIS8_OLLAMA_CLOUD_MODELS` when `cloud_catalog_url` is set).
    #[serde(default)]
    pub cloud_models_env: Option<String>,
}

impl Default for LocalModelsSpec {
    fn default() -> Self {
        Self {
            file: None,
            models_key: String::new(),
            shape: default_models_shape(),
            wrapper: None,
            tool_support_from_capabilities: false,
            cloud_catalog_url: None,
            cloud_auth_key_path: None,
            cloud_api_key_env: None,
            cloud_recommendations_path: None,
            cloud_required_capability: None,
            cloud_include_base_aliases: true,
            cloud_models_env: None,
        }
    }
}

fn opt_or_default<'a>(field: &'a Option<String>, use_default: bool, default: &'static str) -> Option<&'a str> {
    match field.as_deref().map(str::trim) {
        Some("") => None,
        Some(v) => Some(v),
        None => use_default.then_some(default),
    }
}

impl LocalModelsSpec {
    pub fn resolved_cloud_catalog_url(&self) -> Option<&str> {
        self.cloud_catalog_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
    }

    fn is_ollama_cloud(&self) -> bool {
        self.resolved_cloud_catalog_url()
            .is_some_and(|u| u.to_ascii_lowercase().contains("ollama.com"))
    }

    pub fn resolved_cloud_auth_key_path(&self) -> Option<&str> {
        opt_or_default(&self.cloud_auth_key_path, self.is_ollama_cloud(), ".ollama/id_ed25519")
    }

    pub fn resolved_cloud_api_key_env(&self) -> Option<&str> {
        opt_or_default(&self.cloud_api_key_env, self.is_ollama_cloud(), "OLLAMA_API_KEY")
    }

    pub fn resolved_cloud_recommendations_path(&self) -> Option<&str> {
        opt_or_default(
            &self.cloud_recommendations_path,
            self.is_ollama_cloud(),
            "/api/experimental/model-recommendations",
        )
    }

    pub fn resolved_cloud_required_capability(&self) -> Option<&str> {
        opt_or_default(&self.cloud_required_capability, self.is_ollama_cloud(), "completion")
    }

    pub fn resolved_cloud_models_env(&self) -> Option<&str> {
        opt_or_default(
            &self.cloud_models_env,
            self.resolved_cloud_catalog_url().is_some(),
            "NEMESIS8_OLLAMA_CLOUD_MODELS",
        )
    }
}

fn default_models_shape() -> String {
    "map".to_string()
}

fn has_explicit_tag(name: &str) -> bool {
    let last_slash = name.rfind('/');
    let last_colon = name.rfind(':');
    match (last_colon, last_slash) {
        (Some(c), None) => c > 0,
        (Some(c), Some(s)) => c > s,
        _ => false,
    }
}

fn is_explicit_cloud_id(name: &str) -> bool {
    name.ends_with(":cloud") || (has_explicit_tag(name) && name.ends_with("-cloud"))
}

/// The local daemon id of an Ollama cloud catalog entry. The public catalog
/// lists `glm-5.2` and `deepseek-v4-pro:0813`; the local daemon serves them as
/// `glm-5.2:cloud` and `deepseek-v4-pro:0813-cloud`.
pub fn cloud_model_id(catalog_name: &str) -> String {
    let trimmed = catalog_name.trim();
    if is_explicit_cloud_id(trimmed) {
        trimmed.to_string()
    } else if has_explicit_tag(trimmed) {
        format!("{trimmed}-cloud")
    } else {
        format!("{trimmed}:cloud")
    }
}

/// For a tagged raw catalog entry (`gemma4:31b`), return its bare `:cloud`
/// alias (`gemma4:cloud`). Untagged or already-`:cloud`/`-cloud` entries return `None`.
pub fn bare_cloud_alias(catalog_name: &str) -> Option<String> {
    let trimmed = catalog_name.trim();
    if trimmed.is_empty() || is_explicit_cloud_id(trimmed) || !has_explicit_tag(trimmed) {
        return None;
    }
    let idx = trimmed.rfind(':')?;
    let base = trimmed[..idx].trim();
    (!base.is_empty()).then(|| format!("{base}:cloud"))
}

fn entry_matches_capability(entry: &serde_json::Value, required_capability: Option<&str>) -> bool {
    let Some(req) = required_capability.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Some(caps) = entry.get("capabilities").and_then(|c| c.as_array()) else {
        return true;
    };
    if caps.is_empty() {
        return true;
    }
    caps.iter()
        .any(|c| c.as_str().is_some_and(|s| s.eq_ignore_ascii_case(req)))
}

fn push_unique_str(out: &mut Vec<String>, val: String) {
    if !val.is_empty() && !out.contains(&val) {
        out.push(val);
    }
}

/// Parsed cloud catalog with mapped local daemon ids and candidate bare
/// `<base>:cloud` aliases to verify against `/api/show`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedCloudCatalog {
    pub models: Vec<String>,
    pub bare_alias_candidates: Vec<String>,
}

/// Parse an Ollama cloud catalog (`{"models":[{"name":..}]}` or `"model"`) with
/// optional capability filtering and bare-alias extraction.
pub fn parse_cloud_catalog_with_options(
    body: &str,
    required_capability: Option<&str>,
    include_base_aliases: bool,
) -> Option<ParsedCloudCatalog> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let arr = v.get("models")?.as_array()?;
    let mut models = Vec::new();
    let mut raw_candidates = Vec::new();
    for m in arr {
        let Some(raw) = m
            .get("name")
            .or_else(|| m.get("model"))
            .and_then(|n| n.as_str())
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        if !entry_matches_capability(m, required_capability) {
            continue;
        }
        push_unique_str(&mut models, cloud_model_id(raw));
        if include_base_aliases {
            if let Some(alias) = bare_cloud_alias(raw) {
                push_unique_str(&mut raw_candidates, alias);
            }
        }
    }
    let bare_alias_candidates = raw_candidates
        .into_iter()
        .filter(|a| !models.contains(a))
        .collect();
    Some(ParsedCloudCatalog {
        models,
        bare_alias_candidates,
    })
}

/// Parse an Ollama cloud catalog (`{"models":[{"name":..}]}`) into local
/// `:cloud` / `-cloud` daemon ids.
pub fn parse_cloud_catalog(body: &str) -> Option<Vec<String>> {
    parse_cloud_catalog_with_options(body, None, false).map(|p| p.models)
}

/// Parse cloud model ids from `/api/experimental/model-recommendations`.
pub fn parse_cloud_recommendations(body: &str, required_capability: Option<&str>) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let Some(arr) = v.get("recommendations").and_then(|r| r.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if !entry_matches_capability(item, required_capability) {
            continue;
        }
        if let Some(model) = item
            .get("model")
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|m| !m.is_empty() && is_explicit_cloud_id(m))
        {
            push_unique_str(&mut out, model.to_string());
        }
    }
    out
}

/// Check whether a `200 OK` `/api/show` JSON response satisfies `required_capability`
/// when it includes a non-empty `capabilities` array.
pub fn show_response_allows_cloud_model(body: &str, required_capability: Option<&str>) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    entry_matches_capability(&v, required_capability)
}

/// Parse comma-separated `NEMESIS8_OLLAMA_CLOUD_MODELS` ids, preserving order and deduping.
pub fn parse_cloud_models_env(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            push_unique_str(&mut out, trimmed.to_string());
        }
    }
    out
}

fn read_ssh_u32(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let end = pos.checked_add(4)?;
    let bytes: [u8; 4] = buf.get(*pos..end)?.try_into().ok()?;
    *pos = end;
    Some(u32::from_be_bytes(bytes))
}

fn read_ssh_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len = read_ssh_u32(buf, pos)? as usize;
    let end = pos.checked_add(len)?;
    let slice = buf.get(*pos..end)?;
    *pos = end;
    Some(slice)
}

/// Parse an unencrypted OpenSSH Ed25519 private key (`-----BEGIN OPENSSH PRIVATE KEY-----`)
/// into `(SigningKey, [u8; 32] public_key)`. Returns `None` for encrypted/non-Ed25519/malformed keys.
pub fn parse_openssh_ed25519_private_key(pem: &str) -> Option<(ed25519_dalek::SigningKey, [u8; 32])> {
    use base64::Engine as _;
    const BEGIN: &str = "-----BEGIN OPENSSH PRIVATE KEY-----";
    const END: &str = "-----END OPENSSH PRIVATE KEY-----";
    const MAGIC: &[u8] = b"openssh-key-v1\0";

    let start = pem.find(BEGIN)? + BEGIN.len();
    let rest = &pem[start..];
    let end = rest.find(END)?;
    let b64: String = rest[..end].chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let raw = base64::engine::general_purpose::STANDARD.decode(&b64).ok()?;
    if !raw.starts_with(MAGIC) {
        return None;
    }

    let mut pos = MAGIC.len();
    let cipher = read_ssh_bytes(&raw, &mut pos)?;
    let kdf = read_ssh_bytes(&raw, &mut pos)?;
    let _kdf_opts = read_ssh_bytes(&raw, &mut pos)?;
    if cipher != b"none" || kdf != b"none" {
        return None;
    }
    let nkeys = read_ssh_u32(&raw, &mut pos)?;
    if nkeys == 0 {
        return None;
    }
    for _ in 0..nkeys {
        let _ = read_ssh_bytes(&raw, &mut pos)?;
    }
    let priv_blob = read_ssh_bytes(&raw, &mut pos)?;

    let mut p = 0usize;
    let check1 = read_ssh_u32(priv_blob, &mut p)?;
    let check2 = read_ssh_u32(priv_blob, &mut p)?;
    if check1 != check2 {
        return None;
    }
    let keytype = read_ssh_bytes(priv_blob, &mut p)?;
    if keytype != b"ssh-ed25519" {
        return None;
    }
    let pub_bytes = read_ssh_bytes(priv_blob, &mut p)?;
    let priv_bytes = read_ssh_bytes(priv_blob, &mut p)?;
    let pubkey: [u8; 32] = pub_bytes.try_into().ok()?;
    if priv_bytes.len() != 64 {
        return None;
    }
    let seed: [u8; 32] = priv_bytes[..32].try_into().ok()?;
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);
    if signing_key.verifying_key().as_bytes() != &pubkey {
        return None;
    }
    Some((signing_key, pubkey))
}

/// Encode a 32-byte Ed25519 public key into OpenSSH wire format (`51` bytes).
pub fn ssh_ed25519_wire_pubkey(pubkey: &[u8; 32]) -> Vec<u8> {
    const ALGO: &[u8] = b"ssh-ed25519";
    let mut out = Vec::with_capacity(4 + ALGO.len() + 4 + 32);
    out.extend_from_slice(&(ALGO.len() as u32).to_be_bytes());
    out.extend_from_slice(ALGO);
    out.extend_from_slice(&(32u32).to_be_bytes());
    out.extend_from_slice(pubkey);
    out
}

/// Sign an Ollama cloud `GET` request matching `auth/auth.go` + `server/cloud_proxy.go`:
/// appends/sets `ts=<unix_secs>` on `url`, signs `"GET,<path_and_query>"`, and returns
/// `(signed_url, "<pub_b64>:<sig_b64>")` (no `Bearer ` prefix).
pub fn sign_ollama_cloud_get(url: &str, pem: &str, unix_secs: u64) -> Option<(String, String)> {
    use base64::Engine as _;
    use ed25519_dalek::Signer as _;

    let (signing_key, pubkey) = parse_openssh_ed25519_private_key(pem)?;
    let mut parsed = reqwest::Url::parse(url).ok()?;
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| k != "ts")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in kept {
            qp.append_pair(&k, &v);
        }
        qp.append_pair("ts", &unix_secs.to_string());
    }
    let path_and_query = match parsed.query() {
        Some(q) => format!("{}?{}", parsed.path(), q),
        None => parsed.path().to_string(),
    };
    let challenge = format!("GET,{path_and_query}");
    let sig = signing_key.sign(challenge.as_bytes());
    let pub_b64 = base64::engine::general_purpose::STANDARD.encode(ssh_ed25519_wire_pubkey(&pubkey));
    let sig_b64 = base64::engine::general_purpose::STANDARD.encode(sig.to_bytes());
    Some((parsed.to_string(), format!("{pub_b64}:{sig_b64}")))
}

/// Resolve a provider's local daemon base URL (no trailing slash).
/// `prefer_env_override` should be `true` inside `entry.rs` (where container
/// `env_overrides` like `host.docker.internal` haven't been applied to the env yet)
/// and `false` on the host (where `OLLAMA_HOST` / `localhost:11434` applies).
pub fn daemon_base_url_for_spec(spec: &ProviderSpec, prefer_env_override: bool) -> String {
    let default_url = spec
        .model
        .local_daemon_default_url
        .as_deref()
        .unwrap_or("http://localhost:11434");
    let mut base = spec
        .model
        .local_daemon_env
        .as_deref()
        .and_then(|e| {
            if prefer_env_override {
                spec.env_overrides
                    .get(e)
                    .cloned()
                    .or_else(|| std::env::var(e).ok())
            } else {
                std::env::var(e).ok()
            }
        })
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default_url.to_string());
    if !base.starts_with("http://") && !base.starts_with("https://") {
        base = format!("http://{base}");
    }
    base.trim_end_matches('/').to_string()
}

enum CloudCatalogAuth {
    Bearer(String),
    SshKeyPem(String),
    None,
}

fn resolve_cloud_catalog_auth(lm: &LocalModelsSpec, allow_host_key: bool) -> CloudCatalogAuth {
    if let Some(env_name) = lm.resolved_cloud_api_key_env() {
        let secret = if allow_host_key {
            crate::secrets::get(env_name).ok().flatten()
        } else {
            None
        };
        if let Some(key) = secret
            .or_else(|| std::env::var(env_name).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            return CloudCatalogAuth::Bearer(key);
        }
    }
    if allow_host_key {
        if let Some(rel) = lm.resolved_cloud_auth_key_path() {
            let candidate = if std::path::Path::new(rel).is_absolute() {
                Some(std::path::PathBuf::from(rel))
            } else {
                dirs::home_dir().map(|h| h.join(rel))
            };
            if let Some(path) = candidate {
                if let Ok(pem) = std::fs::read_to_string(path) {
                    if parse_openssh_ed25519_private_key(&pem).is_some() {
                        return CloudCatalogAuth::SshKeyPem(pem);
                    }
                }
            }
        }
    }
    CloudCatalogAuth::None
}

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn join_daemon_path(base: &str, path: &str) -> String {
    format!("{}/{}", base.trim_end_matches('/'), path.trim_start_matches('/'))
}

/// Async Ollama cloud discovery used by the host (`main.rs`):
/// 1. Authenticated `GET cloud_catalog_url` (`Bearer` or OpenSSH Ed25519 signature),
///    falling back to unauthenticated `GET cloud_catalog_url`.
/// 2. Union `:cloud` / `-cloud` models from `<daemon_base><cloud_recommendations_path>`.
/// 3. Concurrently verify `<base>:cloud` aliases for tagged entries via `POST <daemon_base>/api/show`.
pub async fn discover_cloud_models_async(
    spec: &ProviderSpec,
    daemon_base_url: Option<&str>,
    allow_host_key: bool,
) -> Option<Vec<String>> {
    let lm = spec.local_models.as_ref()?;
    let catalog_url = lm.resolved_cloud_catalog_url()?;
    let req_cap = lm.resolved_cloud_required_capability();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(4))
        .build()
        .ok()?;

    let auth = resolve_cloud_catalog_auth(lm, allow_host_key);
    let mut parsed: Option<ParsedCloudCatalog> = match &auth {
        CloudCatalogAuth::Bearer(key) => {
            if let Ok(resp) = client.get(catalog_url).bearer_auth(key).send().await {
                if resp.status().is_success() {
                    resp.text()
                        .await
                        .ok()
                        .and_then(|b| parse_cloud_catalog_with_options(&b, req_cap, lm.cloud_include_base_aliases))
                } else {
                    None
                }
            } else {
                None
            }
        }
        CloudCatalogAuth::SshKeyPem(pem) => {
            if let Some((signed_url, auth_hdr)) =
                sign_ollama_cloud_get(catalog_url, pem, current_unix_secs())
            {
                if let Ok(resp) = client
                    .get(&signed_url)
                    .header(reqwest::header::AUTHORIZATION, auth_hdr)
                    .send()
                    .await
                {
                    if resp.status().is_success() {
                        resp.text().await.ok().and_then(|b| {
                            parse_cloud_catalog_with_options(&b, req_cap, lm.cloud_include_base_aliases)
                        })
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        }
        CloudCatalogAuth::None => None,
    };

    if parsed.is_none() {
        if let Ok(resp) = client.get(catalog_url).send().await {
            if resp.status().is_success() {
                if let Ok(body) = resp.text().await {
                    parsed = parse_cloud_catalog_with_options(
                        &body,
                        req_cap,
                        lm.cloud_include_base_aliases,
                    );
                }
            }
        }
    }

    let catalog_ok = parsed.is_some();
    let mut models = Vec::new();
    let mut candidates = Vec::new();
    if let Some(p) = parsed {
        models = p.models;
        candidates = p.bare_alias_candidates;
    }

    if let (Some(base), Some(rec_path)) = (daemon_base_url, lm.resolved_cloud_recommendations_path()) {
        let rec_url = join_daemon_path(base, rec_path);
        if let Ok(resp) = client.get(&rec_url).send().await {
            if resp.status().is_success() {
                if let Ok(body) = resp.text().await {
                    for id in parse_cloud_recommendations(&body, req_cap) {
                        push_unique_str(&mut models, id);
                    }
                }
            }
        }
    }

    candidates.retain(|c| !models.contains(c));
    if lm.cloud_include_base_aliases && !candidates.is_empty() {
        if let Some(base) = daemon_base_url {
            let show_url = join_daemon_path(base, "/api/show");
            let probe_client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(2))
                .build()
                .unwrap_or_else(|_| client.clone());
            let checks = candidates.into_iter().map(|cand| {
                let c = probe_client.clone();
                let u = show_url.clone();
                async move {
                    let resp = c
                        .post(&u)
                        .json(&serde_json::json!({ "model": cand }))
                        .send()
                        .await
                        .ok()?;
                    if !resp.status().is_success() {
                        return None;
                    }
                    let body = resp.text().await.ok()?;
                    show_response_allows_cloud_model(&body, req_cap).then_some(cand)
                }
            });
            for found in futures_util::future::join_all(checks).await.into_iter().flatten() {
                push_unique_str(&mut models, found);
            }
        }
    }

    if catalog_ok || !models.is_empty() {
        Some(models)
    } else {
        None
    }
}

/// Blocking Ollama cloud discovery used by `entry.rs` (and host launch fallback thread).
pub fn discover_cloud_models_blocking(
    spec: &ProviderSpec,
    daemon_base_url: Option<&str>,
    allow_host_key: bool,
) -> Option<Vec<String>> {
    let lm = spec.local_models.as_ref()?;
    let catalog_url = lm.resolved_cloud_catalog_url()?;
    let req_cap = lm.resolved_cloud_required_capability();
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(4))
        .build()
        .ok()?;

    let auth = resolve_cloud_catalog_auth(lm, allow_host_key);
    let mut parsed: Option<ParsedCloudCatalog> = match &auth {
        CloudCatalogAuth::Bearer(key) => client
            .get(catalog_url)
            .bearer_auth(key)
            .send()
            .ok()
            .filter(|r| r.status().is_success())
            .and_then(|r| r.text().ok())
            .and_then(|b| parse_cloud_catalog_with_options(&b, req_cap, lm.cloud_include_base_aliases)),
        CloudCatalogAuth::SshKeyPem(pem) => {
            sign_ollama_cloud_get(catalog_url, pem, current_unix_secs()).and_then(|(url, hdr)| {
                client
                    .get(&url)
                    .header(reqwest::header::AUTHORIZATION, hdr)
                    .send()
                    .ok()
                    .filter(|r| r.status().is_success())
                    .and_then(|r| r.text().ok())
                    .and_then(|b| {
                        parse_cloud_catalog_with_options(&b, req_cap, lm.cloud_include_base_aliases)
                    })
            })
        }
        CloudCatalogAuth::None => None,
    };

    if parsed.is_none() {
        parsed = client
            .get(catalog_url)
            .send()
            .ok()
            .filter(|r| r.status().is_success())
            .and_then(|r| r.text().ok())
            .and_then(|b| parse_cloud_catalog_with_options(&b, req_cap, lm.cloud_include_base_aliases));
    }

    let catalog_ok = parsed.is_some();
    let mut models = Vec::new();
    let mut candidates = Vec::new();
    if let Some(p) = parsed {
        models = p.models;
        candidates = p.bare_alias_candidates;
    }

    if let (Some(base), Some(rec_path)) = (daemon_base_url, lm.resolved_cloud_recommendations_path()) {
        let rec_url = join_daemon_path(base, rec_path);
        if let Some(body) = client
            .get(&rec_url)
            .send()
            .ok()
            .filter(|r| r.status().is_success())
            .and_then(|r| r.text().ok())
        {
            for id in parse_cloud_recommendations(&body, req_cap) {
                push_unique_str(&mut models, id);
            }
        }
    }

    candidates.retain(|c| !models.contains(c));
    if lm.cloud_include_base_aliases && !candidates.is_empty() {
        if let Some(base) = daemon_base_url {
            let show_url = join_daemon_path(base, "/api/show");
            let probe_client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(2))
                .build()
                .unwrap_or_else(|_| client.clone());
            let verified: Vec<Option<String>> = std::thread::scope(|s| {
                let handles: Vec<_> = candidates
                    .iter()
                    .map(|cand| {
                        let c = &probe_client;
                        let u = &show_url;
                        s.spawn(move || {
                            let resp = c
                                .post(u)
                                .json(&serde_json::json!({ "model": cand }))
                                .send()
                                .ok()?;
                            if !resp.status().is_success() {
                                return None;
                            }
                            let body = resp.text().ok()?;
                            show_response_allows_cloud_model(&body, req_cap).then(|| cand.clone())
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().ok().flatten()).collect()
            });
            for found in verified.into_iter().flatten() {
                push_unique_str(&mut models, found);
            }
        }
    }

    if catalog_ok || !models.is_empty() {
        Some(models)
    } else {
        None
    }
}

type HostCloudCacheKey = (String, String, String, bool);

#[derive(Clone)]
struct HostCloudCacheEntry {
    fetched_at: std::time::Instant,
    models: Vec<String>,
}

static HOST_CLOUD_CACHE: std::sync::OnceLock<
    std::sync::Mutex<HashMap<HostCloudCacheKey, HostCloudCacheEntry>>,
> = std::sync::OnceLock::new();

fn host_cloud_cache(
) -> &'static std::sync::Mutex<HashMap<HostCloudCacheKey, HostCloudCacheEntry>> {
    HOST_CLOUD_CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn host_cloud_cache_key(spec: &ProviderSpec, daemon_base: &str) -> Option<HostCloudCacheKey> {
    let lm = spec.local_models.as_ref()?;
    let url = lm.resolved_cloud_catalog_url()?.to_string();
    let cap = lm.resolved_cloud_required_capability().unwrap_or("").to_string();
    Some((
        url,
        daemon_base.trim_end_matches('/').to_string(),
        cap,
        lm.cloud_include_base_aliases,
    ))
}

/// Record host-discovered cloud models in the short-lived process cache so a
/// subsequent container launch avoids a redundant fetch.
pub fn cache_host_cloud_models(spec: &ProviderSpec, daemon_base: &str, models: &[String]) {
    let Some(key) = host_cloud_cache_key(spec, daemon_base) else {
        return;
    };
    if let Ok(mut guard) = host_cloud_cache().lock() {
        guard.insert(
            key,
            HostCloudCacheEntry {
                fetched_at: std::time::Instant::now(),
                models: models.to_vec(),
            },
        );
    }
}

/// Resolve host cloud models for container launch (`docker.rs::build_env`),
/// reusing a fresh (<60s) cached fetch or running blocking discovery off any
/// Tokio runtime thread so `reqwest::blocking` never panics.
pub fn resolve_host_cloud_models_for_launch(
    spec: &ProviderSpec,
    daemon_base: &str,
) -> Option<Vec<String>> {
    let key = host_cloud_cache_key(spec, daemon_base)?;
    if let Ok(guard) = host_cloud_cache().lock() {
        if let Some(entry) = guard.get(&key) {
            if entry.fetched_at.elapsed() < std::time::Duration::from_secs(60) {
                return Some(entry.models.clone());
            }
        }
    }

    let norm_base = daemon_base.trim_end_matches('/').to_string();
    let spec_owned = spec.clone();
    let discovered = if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(move || {
            discover_cloud_models_blocking(&spec_owned, Some(&norm_base), true)
        })
        .join()
        .ok()
        .flatten()
    } else {
        discover_cloud_models_blocking(&spec_owned, Some(&norm_base), true)
    }?;
    cache_host_cloud_models(spec, daemon_base, &discovered);
    Some(discovered)
}
/// Whether runtime env `NEMESIS8_OLLAMA_CLOUD=0` disables cloud catalog fetches.
pub fn ollama_cloud_disabled() -> bool {
    std::env::var("NEMESIS8_OLLAMA_CLOUD").is_ok_and(|v| v.trim() == "0")
}

fn default_openai_compat_npm() -> String {
    "@ai-sdk/openai-compatible".to_string()
}

/// One credential-gated hosted backend (e.g. Bedrock OpenAI endpoint or Boundless)
/// declared under `[[provider.credentialed_models]]`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct CredentialedModelProviderSpec {
    pub provider_id: String,
    pub name: String,
    #[serde(default = "default_openai_compat_npm")]
    pub npm: String,
    pub credential_env: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub base_url_template: Option<String>,
    #[serde(default)]
    pub region_env_chain: Vec<String>,
    #[serde(default)]
    pub default_region: Option<String>,
    #[serde(default)]
    pub allowed_regions: Vec<String>,
    #[serde(default)]
    pub models: Vec<CredentialedModelSpec>,
}

/// One model inside a [`CredentialedModelProviderSpec`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct CredentialedModelSpec {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub picker_label: Option<String>,
    #[serde(default)]
    pub allowed_regions: Vec<String>,
    pub context_limit: u64,
    pub output_limit: u64,
    #[serde(default)]
    pub output_limit_env: Option<String>,
    #[serde(default)]
    pub output_limit_min: Option<u64>,
    #[serde(default)]
    pub output_limit_max: Option<u64>,
    #[serde(default = "default_true")]
    pub tool_call: bool,
    #[serde(default)]
    pub reasoning: Option<bool>,
    #[serde(default)]
    pub input_modalities: Vec<String>,
    #[serde(default)]
    pub output_modalities: Vec<String>,
    #[serde(default)]
    pub options: Option<serde_json::Value>,
}

/// Eligible hosted picker option produced by [`resolve_credentialed_models`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCredentialedModelEntry {
    pub id: String,
    pub label: String,
}

/// Resolved credential-gated hosted models + OpenCode v1 provider config blocks.
/// Contains only `{env:KEY}` references in `options.apiKey` — never raw secrets.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedCredentialedModels {
    pub picker_entries: Vec<ResolvedCredentialedModelEntry>,
    pub provider_blocks: serde_json::Map<String, serde_json::Value>,
    pub warnings: Vec<String>,
}

fn non_empty_lookup<F>(lookup: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    let k = key.trim();
    if k.is_empty() {
        return None;
    }
    lookup(k).and_then(|v| {
        let t = v.trim();
        (!t.is_empty()).then(|| t.to_string())
    })
}

fn is_valid_region_syntax(region: &str) -> bool {
    !region.is_empty()
        && !region.starts_with('-')
        && !region.ends_with('-')
        && region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn resolve_backend_endpoint<F>(
    backend: &CredentialedModelProviderSpec,
    lookup: &F,
) -> Result<(Option<String>, String), String>
where
    F: Fn(&str) -> Option<String>,
{
    let needs_region = backend
        .base_url_template
        .as_deref()
        .is_some_and(|t| t.contains("{region}"))
        || !backend.region_env_chain.is_empty()
        || backend.default_region.is_some();

    if !needs_region {
        let url = backend
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!(
                    "credentialed backend '{}' is missing base_url / base_url_template",
                    backend.provider_id
                )
            })?;
        return Ok((None, url.to_string()));
    }

    let mut chosen: Option<(String, String)> = None;
    for env_key in &backend.region_env_chain {
        if let Some(val) = non_empty_lookup(lookup, env_key) {
            chosen = Some((val, env_key.clone()));
            break;
        }
    }
    if chosen.is_none() {
        if let Some(def_r) = backend
            .default_region
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            chosen = Some((def_r.to_string(), "default_region".to_string()));
        }
    }

    let (region, source) = chosen.ok_or_else(|| {
        format!(
            "no region configured for credentialed backend '{}' (checked: {})",
            backend.provider_id,
            backend.region_env_chain.join(", ")
        )
    })?;

    if !is_valid_region_syntax(&region) {
        return Err(format!(
            "invalid region '{region}' (from {source}) for '{}'; expected lowercase ASCII letters, digits, and hyphens only",
            backend.provider_id
        ));
    }

    if !backend.allowed_regions.is_empty()
        && !backend.allowed_regions.iter().any(|allowed| allowed == &region)
    {
        return Err(format!(
            "region '{region}' (from {source}) is not supported for '{}'; allowed regions: {}",
            backend.provider_id,
            backend.allowed_regions.join(", ")
        ));
    }

    let base_url = match backend
        .base_url_template
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(tmpl) => tmpl.replace("{region}", &region),
        None => backend
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!(
                    "credentialed backend '{}' is missing base_url / base_url_template",
                    backend.provider_id
                )
            })?
            .to_string(),
    };

    Ok((Some(region), base_url))
}

fn model_allowed_in_region(model: &CredentialedModelSpec, region: Option<&str>) -> bool {
    if model.allowed_regions.is_empty() {
        return true;
    }
    region.is_some_and(|r| model.allowed_regions.iter().any(|allowed| allowed == r))
}

fn format_bounds(min: Option<u64>, max: Option<u64>) -> String {
    match (min, max) {
        (Some(lo), Some(hi)) => format!("{lo}..={hi}"),
        (Some(lo), None) => format!(">= {lo}"),
        (None, Some(hi)) => format!("<= {hi}"),
        (None, None) => "any positive integer".to_string(),
    }
}

fn resolve_model_output_limit<F>(model: &CredentialedModelSpec, lookup: &F) -> Result<u64, String>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(env_name) = model
        .output_limit_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(model.output_limit);
    };

    let Some(raw) = non_empty_lookup(lookup, env_name) else {
        return Ok(model.output_limit);
    };

    let parsed = raw.parse::<u64>().map_err(|_| {
        format!(
            "invalid {env_name}='{raw}'; expected an integer in {}",
            format_bounds(model.output_limit_min, model.output_limit_max)
        )
    })?;

    if model.output_limit_min.is_some_and(|lo| parsed < lo)
        || model.output_limit_max.is_some_and(|hi| parsed > hi)
    {
        return Err(format!(
            "{env_name}={parsed} is out of bounds; expected {}",
            format_bounds(model.output_limit_min, model.output_limit_max)
        ));
    }

    Ok(parsed)
}

fn build_credentialed_model_json(model: &CredentialedModelSpec, output_limit: u64) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("name".to_string(), serde_json::Value::String(model.name.clone()));
    obj.insert("tool_call".to_string(), serde_json::Value::Bool(model.tool_call));
    if let Some(reasoning) = model.reasoning {
        obj.insert("reasoning".to_string(), serde_json::Value::Bool(reasoning));
    }
    if !model.input_modalities.is_empty() || !model.output_modalities.is_empty() {
        let mut mods = serde_json::Map::new();
        if !model.input_modalities.is_empty() {
            mods.insert(
                "input".to_string(),
                serde_json::Value::Array(
                    model
                        .input_modalities
                        .iter()
                        .cloned()
                        .map(serde_json::Value::String)
                        .collect(),
                ),
            );
        }
        if !model.output_modalities.is_empty() {
            mods.insert(
                "output".to_string(),
                serde_json::Value::Array(
                    model
                        .output_modalities
                        .iter()
                        .cloned()
                        .map(serde_json::Value::String)
                        .collect(),
                ),
            );
        }
        obj.insert("modalities".to_string(), serde_json::Value::Object(mods));
    }
    obj.insert(
        "limit".to_string(),
        serde_json::json!({
            "context": model.context_limit,
            "output": output_limit,
        }),
    );
    if let Some(options) = &model.options {
        obj.insert("options".to_string(), options.clone());
    }
    serde_json::Value::Object(obj)
}

/// Resolve credential-gated hosted models for both host pickers and container
/// overlays. Uses `lookup` to check credential presence and non-secret backend
/// settings, emits `{env:KEY}` references (never raw credential values), and
/// enforces region & output-limit validation.
pub fn resolve_credentialed_models<F>(
    spec: &ProviderSpec,
    lookup: F,
) -> ResolvedCredentialedModels
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = ResolvedCredentialedModels::default();

    for backend in &spec.credentialed_models {
        if non_empty_lookup(&lookup, &backend.credential_env).is_none() {
            continue;
        }

        let (region, base_url) = match resolve_backend_endpoint(backend, &lookup) {
            Ok(v) => v,
            Err(msg) => {
                out.warnings.push(msg);
                continue;
            }
        };

        let mut models_map = serde_json::Map::new();
        for model in &backend.models {
            if !model_allowed_in_region(model, region.as_deref()) {
                continue;
            }
            let output_limit = match resolve_model_output_limit(model, &lookup) {
                Ok(n) => n,
                Err(msg) => {
                    out.warnings.push(msg);
                    continue;
                }
            };

            let full_id = format!("{}/{}", backend.provider_id, model.id);
            let label = model
                .picker_label
                .clone()
                .filter(|l| !l.trim().is_empty())
                .unwrap_or_else(|| full_id.clone());
            out.picker_entries
                .push(ResolvedCredentialedModelEntry { id: full_id, label });
            models_map.insert(
                model.id.clone(),
                build_credentialed_model_json(model, output_limit),
            );
        }

        if models_map.is_empty() {
            continue;
        }

        let api_key_ref = format!("{{env:{}}}", backend.credential_env.trim());
        out.provider_blocks.insert(
            backend.provider_id.clone(),
            serde_json::json!({
                "npm": backend.npm,
                "name": backend.name,
                "options": {
                    "baseURL": base_url,
                    "apiKey": api_key_ref,
                },
                "models": serde_json::Value::Object(models_map),
            }),
        );
    }

    out
}

/// Validate an explicitly chosen launch model against `spec.credentialed_models`.
/// Models not belonging to `spec.credentialed_models` pass unchanged (`Ok(())`).
pub fn validate_explicit_credentialed_model_pick<F>(
    spec: &ProviderSpec,
    model_id: &str,
    lookup: F,
) -> Result<(), String>
where
    F: Fn(&str) -> Option<String>,
{
    let chosen = model_id.trim();
    if chosen.is_empty() {
        return Ok(());
    }

    let matched = spec.credentialed_models.iter().find_map(|backend| {
        backend.models.iter().find_map(|model| {
            let full = format!("{}/{}", backend.provider_id, model.id);
            (chosen == full).then_some((backend, model))
        })
    });

    let Some((backend, model)) = matched else {
        return Ok(());
    };

    if non_empty_lookup(&lookup, &backend.credential_env).is_none() {
        let env_name = backend.credential_env.trim();
        return Err(format!(
            "model '{chosen}' requires `{env_name}`, which is not set. Store it with \
             `n8 secrets set {env_name}` or set `{env_name}` in your environment / `.nemesis8.toml` `[env]`."
        ));
    }

    let (region, _) =
        resolve_backend_endpoint(backend, &lookup).map_err(|e| format!("model '{chosen}': {e}"))?;

    if !model_allowed_in_region(model, region.as_deref()) {
        let r = region.as_deref().unwrap_or("<none>");
        let alt = backend
            .models
            .iter()
            .find(|other| other.id != model.id && model_allowed_in_region(other, region.as_deref()))
            .map(|other| format!(" Or switch to `{}/{}`.", backend.provider_id, other.id))
            .unwrap_or_default();
        let region_envs = if backend.region_env_chain.is_empty() {
            "the region".to_string()
        } else {
            backend.region_env_chain.join(" or ")
        };
        return Err(format!(
            "model '{chosen}' is only allowed in region(s) [{}], but resolved region is '{r}'. \
             Set {region_envs} to an allowed region.{alt}",
            model.allowed_regions.join(", ")
        ));
    }

    resolve_model_output_limit(model, &lookup).map_err(|e| format!("model '{chosen}': {e}"))?;

    Ok(())
}

impl ProviderSpec {
    /// Collect deduplicated `(credential_envs, setting_envs)` declared by
    /// `credentialed_models` so `build_env` forwards secrets and non-secret
    /// region/limit settings only for the active provider.
    pub fn credentialed_env_keys(&self) -> (Vec<String>, Vec<String>) {
        let mut creds = Vec::new();
        let mut settings = Vec::new();
        for backend in &self.credentialed_models {
            push_unique_str(&mut creds, backend.credential_env.trim().to_string());
            for rk in &backend.region_env_chain {
                push_unique_str(&mut settings, rk.trim().to_string());
            }
            for m in &backend.models {
                if let Some(ok) = &m.output_limit_env {
                    push_unique_str(&mut settings, ok.trim().to_string());
                }
            }
        }
        (creds, settings)
    }
}

/// Host-side lookup matching `DockerOps::build_env` precedence:
/// - Credentials (`credential_env`): non-empty keychain > host env > `[env]` vars.
/// - Non-secret settings (`region_env_chain`, `output_limit_env`): host env > `[env]` vars.
pub fn host_credentialed_env_lookup(
    spec: &ProviderSpec,
    key: &str,
    workspace_env: &HashMap<String, String>,
) -> Option<String> {
    let non_empty = |s: String| (!s.trim().is_empty()).then_some(s);
    let is_cred = spec
        .credentialed_models
        .iter()
        .any(|cm| cm.credential_env.trim() == key.trim());
    if is_cred {
        crate::secrets::get(key)
            .ok()
            .flatten()
            .and_then(non_empty)
            .or_else(|| std::env::var(key).ok().and_then(non_empty))
            .or_else(|| workspace_env.get(key).cloned().and_then(non_empty))
    } else {
        std::env::var(key)
            .ok()
            .and_then(non_empty)
            .or_else(|| workspace_env.get(key).cloned().and_then(non_empty))
    }
}
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ApiKeySpec {
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub chain: Vec<String>,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub write_to_config: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ValidationSpec {
    #[serde(default)]
    pub flags: Vec<String>,
    #[serde(default)]
    pub danger_flags: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct HooksSpec {
    #[serde(default)]
    pub requires_git_init: bool,
    #[serde(default)]
    pub supports_sessions: bool,
    /// Where this provider RECORDS each session's workspace itself — path
    /// templates relative to the session file's directory, `{id}` replaced by
    /// the session id. The first existing file is scanned (16 KB cap) for a
    /// `/workspace/<dir>` mention, which resolves to the host path. This is
    /// per-session ground truth and beats n8's workspace index, which racing
    /// host-side recorders can poison (a pane in navy claimed sessions born
    /// in Nova3D). Empty = the provider has no such record; the index and
    /// path/metadata fallbacks apply. e.g. antigravity:
    /// `["../brain/{id}/.system_generated/logs/transcript.jsonl"]`.
    #[serde(default)]
    pub workspace_probes: Vec<String>,
    /// Where the tool-call TAILER should read instead of the session file,
    /// when the session file itself isn't tailable JSONL. Path template
    /// relative to the session file's dir, `{id}` → session id. antigravity
    /// stores its conversation as a protobuf `.db`, but writes a parallel
    /// JSONL brain transcript with every tool action — point the tailer there:
    /// `../brain/{id}/.system_generated/logs/transcript.jsonl`. Empty = tail
    /// the session file directly.
    #[serde(default)]
    pub tool_transcript: String,
    /// Which JSONL tool-call PARSER engine handles this provider's transcript,
    /// selected by FORMAT (not provider): `anthropic` (assistant + tool_use
    /// content blocks — claude, qwen, gemini), `openai` (assistant + tool_calls
    /// array — grok), `codex` (response_item function_call/custom_tool_call —
    /// codex, sakana), `antigravity` (brain-transcript action types). The
    /// engines live in tool_events.rs; this string picks one, exactly like
    /// `mcp_http_style` / `session_db_reader`. Empty = no JSONL tool parsing
    /// (a sqlite provider, or one not yet mapped). Providers sharing a format
    /// declare the same value — no new Rust for them.
    #[serde(default)]
    pub tool_dialect: String,
    /// Canonical per-session file inside a uuid-named session DIR (grok:
    /// `chat_history.jsonl` — the session id is the PARENT dir name; sibling
    /// files are internal state). Empty = not this layout.
    #[serde(default)]
    pub session_canonical_file: String,
    /// Provider-owned sqlite session store, matched by file name during the
    /// session-dir walk (opencode: `opencode.db`; hermes: `state.db`).
    #[serde(default)]
    pub session_db_file: String,
    /// Required parent-dir name for `session_db_file` (guards against a
    /// same-named db elsewhere in the shared walk; hermes: `.hermes`).
    /// Empty = no parent constraint.
    #[serde(default)]
    pub session_db_parent: String,
    /// Which built-in reader parses `session_db_file`: "opencode" | "hermes".
    /// The SQL/schema engines stay in code; WHICH files they apply to is
    /// declared per provider here.
    #[serde(default)]
    pub session_db_reader: String,
    /// Optional env var pointing the CLI at a per-container SQLite session DB path
    /// under `session_dirs[0]/containers/<agent_id>/<session_db_parent>/<session_db_file>`
    /// (e.g. `OPENCODE_DB`), preventing cross-container `@opencode/SessionRestart`
    /// hijacking and SQLite WAL lock contention while keeping all sessions discoverable.
    #[serde(default)]
    pub session_db_env: Option<String>,
    /// How to pass a session ID to the provider binary.
    /// "--resume" → `<bin> --resume <id>` (flag)
    /// None → `<bin> resume <id>` (subcommand, Codex style)
    #[serde(default)]
    pub resume_flag: Option<String>,
    /// Session storage dirs relative to the data home (~/.nemesis8/home).
    /// Supports a single `*` wildcard for one path component.
    /// e.g. [".codex/sessions"] or [".gemini/tmp/*/chats"]
    #[serde(default)]
    pub session_dirs: Vec<String>,
    #[serde(default)]
    pub auth_files_sync: Vec<String>,
    #[serde(default)]
    pub extra_config_files: Vec<String>,
    /// Image-owned directories copied into the provider config home at startup.
    /// Keys are relative destinations; values are absolute image source paths.
    #[serde(default)]
    pub bundled_config_dirs: HashMap<String, String>,
}

impl HooksSpec {
    /// Non-empty `session_db_env` name, if declared by the provider TOML.
    pub fn resolved_session_db_env(&self) -> Option<&str> {
        self.session_db_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct LoginSpec {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub env_vars: Vec<String>,
    #[serde(default)]
    pub ports: Vec<String>,
    /// Fixed localhost callback ports used by browser-based OAuth flows.
    /// Normal sessions expose these through the gateway's reverse-tunnel plane;
    /// dedicated `n8 login` containers continue to use `ports` above.
    #[serde(default)]
    pub callback_ports: Vec<u16>,
    /// Host-side auth check run before interactive sessions: if `env_fallback`
    /// isn't set and `file` (relative to the host home dir) is missing, bail
    /// with `hint` instead of failing inside the container.
    #[serde(default)]
    pub preflight: Option<PreflightSpec>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PreflightSpec {
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub env_fallback: Option<String>,
    #[serde(default)]
    pub hint: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn providers_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("providers")
    }

    fn load_provider(name: &str) -> ProviderDef {
        let path = providers_dir().join(format!("{name}.toml"));
        let toml_str = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("could not read {}: {e}", path.display()));
        toml::from_str(&toml_str)
            .unwrap_or_else(|e| panic!("failed to parse {name}.toml: {e}"))
    }

    #[test]
    fn test_parse_codex_provider() {
        let def = load_provider("codex");
        assert_eq!(def.provider.name, "codex");
        assert_eq!(def.provider.binary, "codex");
        assert_eq!(def.provider.config_dir.format, "toml");
        assert_eq!(def.provider.config_dir.mcp_key, "mcp_servers");
        assert!(def.provider.hooks.requires_git_init);
        assert!(def.provider.hooks.supports_sessions);
        assert_eq!(def.provider.login.callback_ports, vec![1455]);
    }

    #[test]
    fn test_parse_claude_provider() {
        let def = load_provider("claude");
        assert_eq!(def.provider.name, "claude");
        assert_eq!(def.provider.danger.flag.as_deref(), Some("--permission-mode bypassPermissions"));
        assert_eq!(def.provider.prompt.flag.as_deref(), Some("-p"));
    }

    #[test]
    fn test_all_providers_parse() {
        let dir = providers_dir();
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("could not read providers dir: {e}"))
            .flatten()
            .filter(|e| e.path().extension().map_or(false, |x| x == "toml"))
            .collect();
        assert!(!entries.is_empty(), "no provider TOMLs found");
        for entry in entries {
            let path = entry.path();
            let name = path.file_stem().unwrap().to_string_lossy();
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("could not read {}: {e}", path.display()));
            let def: ProviderDef = toml::from_str(&content)
                .unwrap_or_else(|e| panic!("failed to parse {name}.toml: {e}"));
            assert_eq!(def.provider.name, name.as_ref());
        }
    }

    #[test]
    fn test_parse_pi_provider() {
        let def = load_provider("pi");
        assert_eq!(def.provider.name, "pi");
        assert_eq!(def.provider.danger.flag.as_deref(), Some("--approve"));
        assert_eq!(def.provider.config_dir.mcp_key, "");
        assert_eq!(def.provider.config_dir.format, "json");
        assert!(def.provider.danger.config_merge.is_some());
    }
}


/// `[provider.install]` — the Rust-side view (the Python image installer reads
/// the same table for kind/url/etc.; Rust only needs the default-build gate).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct InstallSpec {
    /// Include in the DEFAULT image build (config `providers` unset).
    /// false = opt-in only.
    #[serde(default = "default_true", alias = "default")]
    pub default_build: bool,
}
impl Default for InstallSpec {
    fn default() -> Self {
        Self { default_build: true }
    }
}
fn default_true() -> bool {
    true
}

#[cfg(test)]
mod cloud_discovery_tests {
    use super::*;
    use base64::Engine as _;
    use ed25519_dalek::{Signature, VerifyingKey};
    use std::collections::HashMap;
    use std::io::{Read as _, Write as _};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    fn push_ssh_bytes(buf: &mut Vec<u8>, data: &[u8]) {
        buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
        buf.extend_from_slice(data);
    }

    fn build_openssh_ed25519_pem(seed: [u8; 32], comment: &str) -> String {
        let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);
        let pubkey = signing_key.verifying_key().to_bytes();
        let pub_blob = ssh_ed25519_wire_pubkey(&pubkey);

        let mut priv_section = Vec::new();
        priv_section.extend_from_slice(&0x11223344u32.to_be_bytes());
        priv_section.extend_from_slice(&0x11223344u32.to_be_bytes());
        push_ssh_bytes(&mut priv_section, b"ssh-ed25519");
        push_ssh_bytes(&mut priv_section, &pubkey);
        let mut priv64 = Vec::with_capacity(64);
        priv64.extend_from_slice(&seed);
        priv64.extend_from_slice(&pubkey);
        push_ssh_bytes(&mut priv_section, &priv64);
        push_ssh_bytes(&mut priv_section, comment.as_bytes());
        let mut pad = 1u8;
        while priv_section.len() % 8 != 0 {
            priv_section.push(pad);
            pad = pad.wrapping_add(1);
        }

        let mut raw = Vec::new();
        raw.extend_from_slice(b"openssh-key-v1\0");
        push_ssh_bytes(&mut raw, b"none");
        push_ssh_bytes(&mut raw, b"none");
        push_ssh_bytes(&mut raw, b"");
        raw.extend_from_slice(&1u32.to_be_bytes());
        push_ssh_bytes(&mut raw, &pub_blob);
        push_ssh_bytes(&mut raw, &priv_section);

        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
        let mut pem = String::from("-----BEGIN OPENSSH PRIVATE KEY-----\n");
        for chunk in b64.as_bytes().chunks(70) {
            pem.push_str(std::str::from_utf8(chunk).unwrap());
            pem.push('\n');
        }
        pem.push_str("-----END OPENSSH PRIVATE KEY-----\n");
        pem
    }

    fn verify_ollama_auth_header(
        auth_hdr: &str,
        method: &str,
        path_and_query: &str,
        expected_pubkey: &[u8; 32],
    ) -> bool {
        if auth_hdr.starts_with("Bearer ") {
            return false;
        }
        let Some((pub_b64, sig_b64)) = auth_hdr.split_once(':') else {
            return false;
        };
        let Ok(pub_wire) = base64::engine::general_purpose::STANDARD.decode(pub_b64) else {
            return false;
        };
        if pub_wire != ssh_ed25519_wire_pubkey(expected_pubkey) {
            return false;
        }
        let Ok(sig_bytes) = base64::engine::general_purpose::STANDARD.decode(sig_b64) else {
            return false;
        };
        let Ok(sig_arr): Result<[u8; 64], _> = sig_bytes.try_into() else {
            return false;
        };
        let sig = Signature::from_bytes(&sig_arr);
        let Ok(vk) = VerifyingKey::from_bytes(expected_pubkey) else {
            return false;
        };
        let challenge = format!("{method},{path_and_query}");
        vk.verify_strict(challenge.as_bytes(), &sig).is_ok()
    }

    struct MockServer {
        base_url: String,
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.addr);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn read_http_request(
        stream: &mut TcpStream,
    ) -> Option<(String, String, HashMap<String, String>, String)> {
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        let header_end = loop {
            let n = stream.read(&mut tmp).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]);
        let mut lines = head.split("\r\n");
        let req_line = lines.next()?;
        let mut parts = req_line.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        let mut headers = HashMap::new();
        let mut content_len = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                let vt = v.trim().to_string();
                if kl == "content-length" {
                    content_len = vt.parse::<usize>().unwrap_or(0);
                }
                headers.insert(kl, vt);
            }
        }
        let body_start = header_end + 4;
        while buf.len() < body_start + content_len {
            let n = stream.read(&mut tmp).ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = String::from_utf8_lossy(
            &buf[body_start..buf.len().min(body_start + content_len)],
        )
        .to_string();
        Some((method, path, headers, body))
    }

    fn spawn_mock_http<F>(handler: F) -> MockServer
    where
        F: Fn(&str, &str, &HashMap<String, String>, &str) -> (u16, String) + Send + Sync + 'static,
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
                if let Some((method, path, headers, body)) = read_http_request(&mut s) {
                    let (status, resp_body) = handler(&method, &path, &headers, &body);
                    let reason = match status {
                        200 => "OK",
                        401 => "Unauthorized",
                        _ => "Not Found",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.flush();
                }
            }
        });
        MockServer {
            base_url: format!("http://{addr}"),
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn spec_with_local_models(lm: LocalModelsSpec) -> ProviderSpec {
        let mut def: ProviderDef =
            toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();
        def.provider.local_models = Some(lm);
        def.provider
    }

    #[test]
    fn openssh_ed25519_key_and_cloud_signature_roundtrip() {
        let seed = [7u8; 32];
        let pem = build_openssh_ed25519_pem(seed, "test@n8");
        let (sk, pubkey) = parse_openssh_ed25519_private_key(&pem).expect("valid OpenSSH Ed25519");
        assert_eq!(sk.verifying_key().to_bytes(), pubkey);
        assert!(parse_openssh_ed25519_private_key("not a key").is_none());

        let (signed_url, auth_hdr) =
            sign_ollama_cloud_get("https://ollama.com/api/tags?ts=123", &pem, 1_700_000_000)
                .expect("signed");
        assert_eq!(signed_url, "https://ollama.com/api/tags?ts=1700000000");
        assert!(verify_ollama_auth_header(
            &auth_hdr,
            "GET",
            "/api/tags?ts=1700000000",
            &pubkey
        ));
    }

    #[test]
    fn cloud_catalog_filters_capabilities_supports_model_key_and_bare_aliases() {
        let body = r#"{
            "models": [
                {"name": "glm-5", "capabilities": ["completion", "tools"]},
                {"model": "gemma4:31b", "capabilities": ["completion"]},
                {"name": "gpt-oss:120b"},
                {"name": "clef:27b", "capabilities": ["insert"]},
                {"name": "glm-5:cloud", "capabilities": []},
                {"name": "   "}
            ]
        }"#;
        let parsed = parse_cloud_catalog_with_options(body, Some("completion"), true).unwrap();
        assert_eq!(
            parsed.models,
            vec!["glm-5:cloud", "gemma4:31b-cloud", "gpt-oss:120b-cloud"]
        );
        assert_eq!(
            parsed.bare_alias_candidates,
            vec!["gemma4:cloud", "gpt-oss:cloud"]
        );
        assert_eq!(bare_cloud_alias("gemma4:31b").as_deref(), Some("gemma4:cloud"));
        assert_eq!(bare_cloud_alias("glm-5"), None);
        assert_eq!(bare_cloud_alias("glm-5:cloud"), None);
    }

    #[test]
    fn cloud_recommendations_show_response_and_env_parsing() {
        let rec_body = r#"{"recommendations":[
            {"model":"kimi-k2.5:cloud","capabilities":["completion"]},
            {"model":"clef:27b-cloud","capabilities":["insert"]},
            {"model":"qwen3:8b","capabilities":["completion"]}
        ]}"#;
        assert_eq!(
            parse_cloud_recommendations(rec_body, Some("completion")),
            vec!["kimi-k2.5:cloud"]
        );
        assert!(show_response_allows_cloud_model(
            r#"{"capabilities":["completion","tools"]}"#,
            Some("completion")
        ));
        assert!(show_response_allows_cloud_model(r#"{}"#, Some("completion")));
        assert!(!show_response_allows_cloud_model(
            r#"{"capabilities":["insert"]}"#,
            Some("completion")
        ));
        assert_eq!(
            parse_cloud_models_env(" glm-5:cloud , , gemma4:cloud , glm-5:cloud "),
            vec!["glm-5:cloud", "gemma4:cloud"]
        );
    }

    #[test]
    fn local_models_spec_ollama_defaults_and_opt_outs() {
        let lm = LocalModelsSpec {
            cloud_catalog_url: Some("https://ollama.com/api/tags".into()),
            ..Default::default()
        };
        assert_eq!(lm.resolved_cloud_auth_key_path(), Some(".ollama/id_ed25519"));
        assert_eq!(lm.resolved_cloud_api_key_env(), Some("OLLAMA_API_KEY"));
        assert_eq!(
            lm.resolved_cloud_recommendations_path(),
            Some("/api/experimental/model-recommendations")
        );
        assert_eq!(lm.resolved_cloud_required_capability(), Some("completion"));
        assert_eq!(
            lm.resolved_cloud_models_env(),
            Some("NEMESIS8_OLLAMA_CLOUD_MODELS")
        );

        let opted_out = LocalModelsSpec {
            cloud_catalog_url: Some("https://ollama.com/api/tags".into()),
            cloud_auth_key_path: Some(String::new()),
            cloud_recommendations_path: Some(String::new()),
            cloud_required_capability: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(opted_out.resolved_cloud_auth_key_path(), None);
        assert_eq!(opted_out.resolved_cloud_recommendations_path(), None);
        assert_eq!(opted_out.resolved_cloud_required_capability(), None);
    }

    #[tokio::test]
    async fn discover_cloud_models_async_signed_recs_and_show_aliases() {
        let seed = [11u8; 32];
        let pem = build_openssh_ed25519_pem(seed, "async@n8");
        let pubkey = ed25519_dalek::SigningKey::from_bytes(&seed)
            .verifying_key()
            .to_bytes();
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("id_ed25519");
        std::fs::write(&key_path, &pem).unwrap();

        let srv = spawn_mock_http(move |method, path, headers, body| {
            if method == "GET" && path.starts_with("/api/tags") {
                let Some(auth) = headers.get("authorization") else {
                    return (401, r#"{"error":"missing auth"}"#.to_string());
                };
                if !verify_ollama_auth_header(auth, method, path, &pubkey) {
                    return (401, r#"{"error":"bad sig"}"#.to_string());
                }
                return (
                    200,
                    r#"{"models":[
                        {"name":"glm-5.1","capabilities":["completion"]},
                        {"model":"gemma4:31b","capabilities":["completion"]},
                        {"name":"gpt-oss:120b","capabilities":["completion"]},
                        {"name":"clef:27b","capabilities":["insert"]}
                    ]}"#
                    .to_string(),
                );
            }
            if method == "GET" && path == "/api/experimental/model-recommendations" {
                return (
                    200,
                    r#"{"recommendations":[
                        {"model":"kimi-k2.5:cloud","capabilities":["completion"]},
                        {"model":"qwen3:8b","capabilities":["completion"]}
                    ]}"#
                    .to_string(),
                );
            }
            if method == "POST" && path == "/api/show" {
                let req: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                let model = req.get("model").and_then(|v| v.as_str()).unwrap_or("");
                if model == "gemma4:cloud" {
                    return (200, r#"{"capabilities":["completion","tools"]}"#.to_string());
                }
                return (404, r#"{"error":"not found"}"#.to_string());
            }
            (404, "{}".to_string())
        });

        let spec = spec_with_local_models(LocalModelsSpec {
            models_key: "provider.ollama.models".into(),
            cloud_catalog_url: Some(format!("{}/api/tags", srv.base_url)),
            cloud_auth_key_path: Some(key_path.to_string_lossy().into_owned()),
            cloud_api_key_env: Some(String::new()),
            cloud_recommendations_path: Some("/api/experimental/model-recommendations".into()),
            cloud_required_capability: Some("completion".into()),
            cloud_include_base_aliases: true,
            ..Default::default()
        });

        let got = discover_cloud_models_async(&spec, Some(&srv.base_url), true)
            .await
            .expect("discovered");
        assert_eq!(
            got,
            vec![
                "glm-5.1:cloud",
                "gemma4:31b-cloud",
                "gpt-oss:120b-cloud",
                "kimi-k2.5:cloud",
                "gemma4:cloud",
            ]
        );
    }

    #[test]
    fn discover_cloud_models_blocking_bearer_fallback_and_no_host_key() {
        let seed = [22u8; 32];
        let pem = build_openssh_ed25519_pem(seed, "blocking@n8");
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("id_ed25519");
        std::fs::write(&key_path, &pem).unwrap();

        let srv = spawn_mock_http(move |method, path, headers, _body| {
            if method == "GET" && path == "/bearer-only/tags" {
                if headers.get("authorization").map(String::as_str) == Some("Bearer tok-secret") {
                    return (200, r#"{"models":[{"name":"glm-5"}]}"#.to_string());
                }
                return (401, r#"{"error":"unauthorized"}"#.to_string());
            }
            if method == "GET" && path == "/fallback/tags" {
                if headers.contains_key("authorization") {
                    return (401, r#"{"error":"reject auth to trigger fallback"}"#.to_string());
                }
                return (200, r#"{"models":[{"name":"qwen3-coder:480b"}]}"#.to_string());
            }
            (404, "{}".to_string())
        });

        let env_var = "N8_TEST_PROVIDER_DEF_BEARER_KEY";
        unsafe { std::env::set_var(env_var, "tok-secret") };
        let bearer_spec = spec_with_local_models(LocalModelsSpec {
            models_key: "provider.ollama.models".into(),
            cloud_catalog_url: Some(format!("{}/bearer-only/tags", srv.base_url)),
            cloud_api_key_env: Some(env_var.into()),
            cloud_include_base_aliases: false,
            ..Default::default()
        });
        let bearer_got =
            discover_cloud_models_blocking(&bearer_spec, Some(&srv.base_url), true).unwrap();
        assert_eq!(bearer_got, vec!["glm-5:cloud"]);

        // With allow_host_key=true + Bearer 401 -> fallback unauthenticated succeeds.
        // With allow_host_key=false -> SSH key is never sent.
        let fallback_spec = spec_with_local_models(LocalModelsSpec {
            models_key: "provider.ollama.models".into(),
            cloud_catalog_url: Some(format!("{}/fallback/tags", srv.base_url)),
            cloud_auth_key_path: Some(key_path.to_string_lossy().into_owned()),
            cloud_api_key_env: Some(env_var.into()),
            cloud_include_base_aliases: false,
            ..Default::default()
        });
        let fallback_got =
            discover_cloud_models_blocking(&fallback_spec, Some(&srv.base_url), true).unwrap();
        assert_eq!(fallback_got, vec!["qwen3-coder:480b-cloud"]);
        unsafe { std::env::remove_var(env_var) };

        let container_spec = spec_with_local_models(LocalModelsSpec {
            models_key: "provider.ollama.models".into(),
            cloud_catalog_url: Some(format!("{}/fallback/tags", srv.base_url)),
            cloud_auth_key_path: Some(key_path.to_string_lossy().into_owned()),
            cloud_api_key_env: Some(String::new()),
            cloud_include_base_aliases: false,
            ..Default::default()
        });
        let container_got =
            discover_cloud_models_blocking(&container_spec, Some(&srv.base_url), false).unwrap();
        assert_eq!(container_got, vec!["qwen3-coder:480b-cloud"]);
    }
}

#[cfg(test)]
mod credentialed_models_tests {
    use super::*;

    fn opencode_specs() -> (ProviderSpec, ProviderSpec) {
        let oc1: ProviderDef = toml::from_str(include_str!("../providers/opencode.toml")).unwrap();
        let oc2: ProviderDef = toml::from_str(include_str!("../providers/opencode2.toml")).unwrap();
        (oc1.provider, oc2.provider)
    }

    fn lookup_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn opencode_and_opencode2_credentialed_models_and_overlay_env_match() {
        let (oc1, oc2) = opencode_specs();
        assert_eq!(
            oc1.config_dir.overlay_env.as_deref(),
            Some("OPENCODE_CONFIG_CONTENT")
        );
        assert_eq!(oc1.config_dir.overlay_env, oc2.config_dir.overlay_env);
        assert_eq!(
            oc1.config_dir.resolved_isolated_config_env(),
            Some("OPENCODE_CONFIG_DIR")
        );
        assert_eq!(
            oc2.config_dir.resolved_isolated_config_env(),
            Some("OPENCODE_CONFIG_DIR")
        );
        assert_eq!(
            oc1.config_dir.resolved_isolated_state_env(),
            Some("XDG_STATE_HOME")
        );
        assert_eq!(
            oc2.config_dir.resolved_isolated_state_env(),
            Some("XDG_STATE_HOME")
        );
        assert_eq!(
            oc2.config_dir.default_isolated_config_dir(
                std::path::Path::new(CONTAINER_ISOLATED_CONFIG_ROOT),
                &oc2.name
            ),
            std::path::PathBuf::from("/var/lib/nemesis8/config/opencode")
        );
        assert_eq!(
            oc1.config_dir.isolated_state_seed_files,
            vec!["opencode/model.json"]
        );
        assert_eq!(
            oc2.config_dir.isolated_state_seed_files,
            vec!["opencode/model.json"]
        );
        // Shared persistent SQLite + auth home remains .local/share/opencode,
        // with per-container OPENCODE_DB isolation under containers/<agent_id>/opencode/opencode.db.
        assert_eq!(oc1.hooks.session_dirs, vec![".local/share/opencode"]);
        assert_eq!(oc2.hooks.session_dirs, vec![".local/share/opencode"]);
        assert_eq!(oc2.hooks.session_db_file, "opencode.db");
        assert_eq!(oc1.hooks.resolved_session_db_env(), Some("OPENCODE_DB"));
        assert_eq!(oc2.hooks.resolved_session_db_env(), Some("OPENCODE_DB"));
        assert_eq!(
            oc1.config_defaults.as_ref().unwrap()["snapshot"],
            serde_json::json!(false)
        );
        assert_eq!(
            oc1.config_defaults.as_ref().unwrap()["autoupdate"],
            serde_json::json!(false)
        );
        assert_eq!(
            oc2.config_defaults.as_ref().unwrap()["snapshot"],
            serde_json::json!(false)
        );
        assert_eq!(
            oc2.config_defaults.as_ref().unwrap()["autoupdate"],
            serde_json::json!(false)
        );
        assert_eq!(oc1.credentialed_models.len(), 2);
        assert_eq!(oc1.credentialed_models, oc2.credentialed_models);

        let hint1 = oc1.picker_hint.as_deref().unwrap();
        let hint2 = oc2.picker_hint.as_deref().unwrap();
        assert!(hint1.contains("Ollama and configured hosted models"));
        assert!(hint2.contains("Ollama and configured hosted models"));
    }

    #[test]
    fn missing_or_whitespace_credentials_emit_nothing() {
        let (oc1, _) = opencode_specs();
        let empty = resolve_credentialed_models(&oc1, |_| None);
        assert!(empty.picker_entries.is_empty());
        assert!(empty.provider_blocks.is_empty());
        assert!(empty.warnings.is_empty());

        let ws = resolve_credentialed_models(
            &oc1,
            lookup_from(&[
                ("AWS_BEARER_TOKEN_BEDROCK", "   \t "),
                ("BOUNDLESS_API_KEY", ""),
            ]),
        );
        assert!(ws.picker_entries.is_empty());
        assert!(ws.provider_blocks.is_empty());
        assert!(ws.warnings.is_empty());
    }

    #[test]
    fn bedrock_and_boundless_emit_independent_env_refs_without_leaking_secrets() {
        let (oc2, _) = opencode_specs();
        let bedrock_secret = "bedrock-super-secret-xyz";
        let boundless_secret = "boundless-super-secret-abc";

        let res = resolve_credentialed_models(
            &oc2,
            lookup_from(&[
                ("AWS_BEARER_TOKEN_BEDROCK", bedrock_secret),
                ("BOUNDLESS_API_KEY", boundless_secret),
            ]),
        );
        assert!(res.warnings.is_empty());
        let ids: Vec<&str> = res.picker_entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "bedrock-runtime/global.amazon.ergo-1.0",
                "bedrock-runtime/us.amazon.ergo-1.0",
                "boundless/amazon/ergo",
            ]
        );

        let serialized = serde_json::to_string(&res.provider_blocks).unwrap();
        assert!(!serialized.contains(bedrock_secret));
        assert!(!serialized.contains(boundless_secret));

        let br = &res.provider_blocks["bedrock-runtime"];
        assert_eq!(
            br["options"]["baseURL"],
            "https://bedrock-runtime.us-west-2.amazonaws.com/openai/v1"
        );
        assert_eq!(br["options"]["apiKey"], "{env:AWS_BEARER_TOKEN_BEDROCK}");
        let global = &br["models"]["global.amazon.ergo-1.0"];
        assert_eq!(global["tool_call"], true);
        assert_eq!(global["modalities"]["input"], serde_json::json!(["text"]));
        assert_eq!(global["modalities"]["output"], serde_json::json!(["text"]));
        assert_eq!(global["limit"]["context"], 1048568);
        assert_eq!(global["limit"]["output"], 32768);
        assert_eq!(global["options"]["reasoningEffort"], "medium");

        let bdl = &res.provider_blocks["boundless"];
        assert_eq!(
            bdl["options"]["baseURL"],
            "https://api.inference.boundless.network/v1"
        );
        assert_eq!(bdl["options"]["apiKey"], "{env:BOUNDLESS_API_KEY}");
        let ergo = &bdl["models"]["amazon/ergo"];
        assert_eq!(ergo["tool_call"], true);
        assert_eq!(ergo["reasoning"], true);
        assert_eq!(ergo["limit"]["context"], 1048576);
        assert_eq!(ergo["limit"]["output"], 131072);
    }

    #[test]
    fn bedrock_region_precedence_filtering_and_injection_guards() {
        let (oc1, _) = opencode_specs();

        // AWS_BEDROCK_REGION overrides AWS_REGION; eu-west-1 drops US-only profile.
        let eu = resolve_credentialed_models(
            &oc1,
            lookup_from(&[
                ("AWS_BEARER_TOKEN_BEDROCK", "tok"),
                ("AWS_BEDROCK_REGION", "eu-west-1"),
                ("AWS_REGION", "us-east-1"),
            ]),
        );
        assert!(eu.warnings.is_empty());
        assert_eq!(
            eu.picker_entries
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            vec!["bedrock-runtime/global.amazon.ergo-1.0"]
        );
        assert_eq!(
            eu.provider_blocks["bedrock-runtime"]["options"]["baseURL"],
            "https://bedrock-runtime.eu-west-1.amazonaws.com/openai/v1"
        );
        assert!(eu.provider_blocks["bedrock-runtime"]["models"]
            .get("us.amazon.ergo-1.0")
            .is_none());

        // Whitespace AWS_BEDROCK_REGION falls through to AWS_REGION.
        let fallback = resolve_credentialed_models(
            &oc1,
            lookup_from(&[
                ("AWS_BEARER_TOKEN_BEDROCK", "tok"),
                ("AWS_BEDROCK_REGION", "  "),
                ("AWS_REGION", "us-east-2"),
            ]),
        );
        assert_eq!(
            fallback.provider_blocks["bedrock-runtime"]["options"]["baseURL"],
            "https://bedrock-runtime.us-east-2.amazonaws.com/openai/v1"
        );
        assert_eq!(fallback.picker_entries.len(), 2);

        // Unsupported model-card regions and URL injection payloads are rejected.
        for bad in [
            "ap-east-1",
            "me-central-1",
            "me-south-1",
            "cn-north-1",
            "us-west-2.attacker.example",
            "us-west-2/foo",
            "US-WEST-2",
        ] {
            let res = resolve_credentialed_models(
                &oc1,
                lookup_from(&[
                    ("AWS_BEARER_TOKEN_BEDROCK", "tok"),
                    ("AWS_REGION", bad),
                ]),
            );
            assert!(
                res.provider_blocks.is_empty(),
                "bad region `{bad}` must not resolve"
            );
            assert!(!res.warnings.is_empty(), "bad region `{bad}` should warn");
        }
    }

    #[test]
    fn bedrock_output_limit_override_and_explicit_pick_validation() {
        let (oc2, _) = opencode_specs();

        // Valid override within 8192..=131072 applies only to Bedrock (Boundless stays 131072).
        let ok = resolve_credentialed_models(
            &oc2,
            lookup_from(&[
                ("AWS_BEARER_TOKEN_BEDROCK", "tok"),
                ("BOUNDLESS_API_KEY", "bdl"),
                ("NEMESIS8_BEDROCK_ERGO_MAX_OUTPUT_TOKENS", "65536"),
            ]),
        );
        assert!(ok.warnings.is_empty());
        assert_eq!(
            ok.provider_blocks["bedrock-runtime"]["models"]["global.amazon.ergo-1.0"]["limit"]["output"],
            65536
        );

        // Out-of-bounds or non-numeric overrides warn + skip Bedrock models.
        for bad_max in ["4096", "131073", "abc"] {
            let bad = resolve_credentialed_models(
                &oc2,
                lookup_from(&[
                    ("AWS_BEARER_TOKEN_BEDROCK", "tok"),
                    ("NEMESIS8_BEDROCK_ERGO_MAX_OUTPUT_TOKENS", bad_max),
                ]),
            );
            assert!(bad.provider_blocks.is_empty(), "bad max {bad_max}");
            assert!(!bad.warnings.is_empty(), "bad max {bad_max} warns");
        }

        // Unrelated models bypass credentialed validation.
        assert!(validate_explicit_credentialed_model_pick(
            &oc2,
            "ollama/glm-5.3:cloud",
            |_| None
        )
        .is_ok());

        // Missing cred gives actionable error.
        let err_missing = validate_explicit_credentialed_model_pick(
            &oc2,
            "bedrock-runtime/global.amazon.ergo-1.0",
            |_| None,
        )
        .unwrap_err();
        assert!(err_missing.contains("AWS_BEARER_TOKEN_BEDROCK"));

        // US model in EU region fails with guidance to global profile.
        let err_region = validate_explicit_credentialed_model_pick(
            &oc2,
            "bedrock-runtime/us.amazon.ergo-1.0",
            lookup_from(&[
                ("AWS_BEARER_TOKEN_BEDROCK", "tok"),
                ("AWS_REGION", "eu-west-1"),
            ]),
        )
        .unwrap_err();
        assert!(err_region.contains("global.amazon.ergo-1.0"));

        // Out-of-bounds max tokens fails explicitly.
        let err_max = validate_explicit_credentialed_model_pick(
            &oc2,
            "bedrock-runtime/global.amazon.ergo-1.0",
            lookup_from(&[
                ("AWS_BEARER_TOKEN_BEDROCK", "tok"),
                ("NEMESIS8_BEDROCK_ERGO_MAX_OUTPUT_TOKENS", "4096"),
            ]),
        )
        .unwrap_err();
        assert!(err_max.contains("8192..=131072"));
    }
}

#[cfg(test)]
mod hax_and_grok_provider_tests {
    use super::*;

    fn load_provider(name: &str) -> ProviderDef {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("providers")
            .join(format!("{name}.toml"));
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        toml::from_str(&raw)
            .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()))
    }

    #[test]
    fn test_parse_hax_provider_ollama_config() {
        let def = load_provider("hax");
        assert_eq!(def.provider.name, "hax");
        assert_eq!(def.provider.binary, "hax");
        assert_eq!(def.provider.config_dir.path, "hax");
        assert_eq!(def.provider.config_dir.format, "json");
        assert_eq!(def.provider.config_dir.filename, "config.json");
        assert!(def.provider.config_dir.mcp_key.is_empty());
        assert_eq!(def.provider.model.flag.as_deref(), Some("--model"));
        assert_eq!(def.provider.model.local_daemon_env.as_deref(), Some("OLLAMA_HOST"));
        assert_eq!(
            def.provider.model.local_daemon_default_url.as_deref(),
            Some("http://localhost:11434")
        );
        let defaults = def
            .provider
            .config_defaults
            .as_ref()
            .expect("hax config_defaults");
        assert_eq!(defaults["provider"], "ollama");
        assert_eq!(
            defaults["providers"]["ollama"]["base_url"],
            "http://host.docker.internal:11434/v1"
        );
        assert_eq!(
            def.provider.env_overrides.get("HAX_PROVIDER").map(String::as_str),
            Some("ollama")
        );
    }
    #[test]
    fn test_parse_grok_provider() {
        let def = load_provider("grok");
        assert_eq!(def.provider.name, "grok");
        assert_eq!(def.provider.binary, "grok");
        assert_eq!(def.provider.model.flag.as_deref(), Some("--model"));
        assert_eq!(def.provider.model.default.as_deref(), Some("grok-build"));
        assert_eq!(
            def.provider.danger.flag.as_deref(),
            Some("--always-approve")
        );
        assert_eq!(def.provider.prompt.flag.as_deref(), Some("-p"));
        let login = def
            .provider
            .login
            .command
            .as_deref()
            .expect("grok login command");
        assert!(
            login.contains("grok login --device-auth"),
            "login must use device-auth, got {login}"
        );
        assert!(def.provider.login.callback_ports.is_empty());
        assert_eq!(
            def.provider.env_overrides.get("GROK_SANDBOX").map(String::as_str),
            Some("off")
        );
        assert_eq!(
            def.provider
                .env_overrides
                .get("GROK_DISABLE_AUTOUPDATER")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            def.provider.env_overrides.get("GROK_HOME").map(String::as_str),
            Some("/opt/nemesis8/.grok")
        );
        assert_eq!(
            def.provider
                .env_overrides
                .get("GROK_TELEMETRY_ENABLED")
                .map(String::as_str),
            Some("0")
        );
        let flags = &def.provider.validation.flags;
        assert!(flags.iter().any(|f| f == "--model"), "flags={flags:?}");
        assert!(flags.iter().any(|f| f == "--resume"), "flags={flags:?}");
    }
}
