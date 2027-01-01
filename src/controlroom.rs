//! n8 control room — what bare `n8` opens.
//!
//! A Microsoft-`edit`-style TUI: a top **menu bar** (Session / Fleet /
//! Container / Tools / Config / Help) over two **tabs** — Running (attach) and
//! Sessions (resume) — each a scrollable table showing session id + workspace.
//! Full keyboard *and* mouse (click menus/tabs/rows, wheel-scroll).
//!
//! Returns a [`PickAction`] (Attach / Resume / New) or None on quit. The menu's
//! Session items drive in-TUI actions; the other menus are the discoverability
//! outline of n8's functions (they surface the `n8 <cmd>` to run).

use anyhow::Result;
use crossterm::{
    event::{
        self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture,
        Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, Borders, Cell, Clear, Paragraph, Row, Scrollbar, ScrollbarOrientation,
        ScrollbarState, Table, TableState, Tabs,
    },
    Terminal,
};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use crate::picker::RunningAgent;
use crate::session::SessionInfo;

/// What the control room resolved to. Decoupled from picker::PickAction so the
/// New-session modal can carry its provider/model/danger choice straight out.
pub enum Outcome {
    Attach(String),
    Resume {
        session: SessionInfo,
        current_dir: bool,
    },
    NewSession {
        provider: String,
        model: Option<String>,
        danger: bool,
    },
    /// Launch an app (a foreground non-AI tool like glint) by name. Runs in a
    /// container TTY; no model/danger. main.rs dispatches to `run_new_app`.
    NewApp {
        app: String,
    },
    /// Open the LOGPANE observability panel (Splunk-style search over the
    /// monitor's event stream at `data_home/.monitor/events.jsonl`). A detour
    /// like Build — the TUI exits, the panel owns the terminal, then main.rs
    /// re-launches the home screen.
    LogPane,
    /// Rebuild the Docker image (Config ▸ Build image, or the `b`-key Build
    /// modal's [ Start build ]). The control room exits and main.rs builds
    /// in-process on the now-free terminal, then re-launches the home screen.
    Build(crate::config::BuildRunRequest),
    /// Run a Troubleshooting fix script (antigravity_wipe.sh) with the given
    /// subcommand (the menu sends "image"). The control room exits so the script's
    /// own y/N confirmation (default no) can prompt on the free terminal; main.rs
    /// Run storage cleanup (stale containers + dangling/unused images + build
    /// cache) in-process on the free terminal, then return to the home screen.
    Cleanup(crate::cleanup::CleanupOptions),
    /// runs it then re-launches the home screen (a detour, like Build).
    Troubleshoot(String),
    /// Attach to an agent running on another machine's gateway: its TTY
    /// streams here over the gateway's PTY WebSocket (`n8 attach --remote`).
    AttachRemote { host: RemoteHost, agent: String },
    /// Start an interactive agent on another machine's gateway, then attach to
    /// it — the "New session on <host>" menu entry.
    NewRemote {
        host: RemoteHost,
        provider: String,
        model: Option<String>,
        danger: bool,
    },
    /// Resume a session that lives on another machine: an interactive agent
    /// starts there on that session, and this terminal attaches to it.
    ResumeRemote { host: RemoteHost, session: SessionInfo },
}

/// Another machine's gateway as the control room sees it: name, URL and the
/// bearer already resolved (keychain / env), so the TUI never touches secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteHost {
    pub name: String,
    pub url: String,
    pub token: Option<String>,
}

/// One poll of a remote gateway, pushed to the control room by main.rs's
/// background poller: what runs there, what sessions it has, and whether it
/// answered at all.
#[derive(Clone)]
pub struct RemoteSnapshot {
    pub host: String,
    /// `Some(version)` when `/health` answered; `None` when unreachable.
    pub version: Option<String>,
    /// Live agents there, `host` already set on each row.
    pub agents: Vec<RunningAgent>,
    /// Sessions there, `host` already set on each row.
    pub sessions: Vec<SessionInfo>,
    /// Why the poll failed, when it did.
    pub error: Option<String>,
}

/// Fold a remote snapshot into the control room's rows: that host's previous
/// rows are replaced, every other row (local or another host) is kept.
fn apply_remote_snapshot(
    st: &mut State,
    running: &mut Vec<RunningAgent>,
    sessions: &mut Vec<SessionInfo>,
    snap: RemoteSnapshot,
) {
    running.retain(|r| r.host.as_deref() != Some(snap.host.as_str()));
    sessions.retain(|s| s.host.as_deref() != Some(snap.host.as_str()));
    st.agent_hosts.retain(|_, h| h != &snap.host);
    for a in &snap.agents {
        st.agent_hosts.insert(a.name.clone(), snap.host.clone());
    }
    running.extend(snap.agents);
    sessions.extend(snap.sessions);
    let status = match (&snap.version, &snap.error) {
        (Some(v), _) => format!("v{v}"),
        (None, Some(e)) => {
            let e = e.lines().next().unwrap_or("").trim();
            if e.is_empty() { "unreachable".to_string() } else { format!("unreachable: {}", e.chars().take(40).collect::<String>()) }
        }
        (None, None) => "unreachable".to_string(),
    };
    match st.remote_status.iter_mut().find(|(n, _)| n == &snap.host) {
        Some(slot) => slot.1 = status,
        None => st.remote_status.push((snap.host.clone(), status)),
    }
}

/// Menu titles and their items. Session items (menu 0) are wired to in-TUI
/// actions by index; every other item is a discoverability hint (the text in
/// parens is the shell command to run).
// Per Law 1 (every menu item DOES something in the pane), only menus whose
// items are functional in-TUI are listed. Fleet / Container / Tools / Config
// return as real in-pane views in the next pass — they are NOT stubbed here.
const MENUS: &[(&str, &[&str])] = &[
    // Only distinct in-pane actions. Resume/Attach/List were just tab
    // navigation (the tabs already do that) — dropped. "Search sessions"
    // (all-saved content search) returns when its in-pane view ships.
    ("Session", &["New session", "Find"]),
    (
        "Config",
        &[
            "Edit tools",
            "Build image",
            "Start gateway", // label flips to "Stop gateway" at draw time when up
            "Init config",
            "Storage & cleanup",
        ],
    ),
    // Troubleshooting: "Doctor" validates the effective config; "wipe image" runs
    // the embedded antigravity_wipe.sh (confirms y/N, default no) to force a full
    // rebuild; "refresh gateway status" re-probes.
    (
        "Troubleshoot",
        &[
            "Doctor (validate config)",
            "Wipe image (full rebuild)",
            "Refresh gateway status",
        ],
    ),
    ("Help", &["Keys", "About"]),
];

/// Where a key hint shows: the TOP action bar or the BOTTOM nav bar. Each key
/// lives in exactly one (no top/bottom duplication).
#[derive(Clone, Copy, PartialEq)]
enum Bar {
    /// Retained for the type; no key uses it now (all hints are on the bottom bar).
    #[allow(dead_code)]
    Top,
    Bot,
}

/// Single source of truth for key hints — drives the top action bar, the bottom
/// nav bar, AND Help ▸ Keys. Edit here and all three update. (key, what, where)
const KEYS: &[(&str, &str, Bar)] = &[
    // All hints live on the BOTTOM nav bar so they don't crowd the top menu bar.
    // The Top variant is retained for the type but no key uses it now.
    ("n", "new", Bar::Bot),
    ("t", "tools", Bar::Bot),
    ("b", "build", Bar::Bot),
    ("s", "storage", Bar::Bot),
    ("⏎", "open", Bar::Bot),
    ("a", "attach/resume", Bar::Bot),
    (".", "resume here", Bar::Bot),
    ("k", "kill", Bar::Bot),
    ("d", "delete", Bar::Bot),
    ("l", "logs", Bar::Bot),
    ("r", "refresh", Bar::Bot),
    ("e", "events", Bar::Bot),
    ("/", "find", Bar::Bot),
    ("Tab", "tabs", Bar::Bot),
    ("q", "quit", Bar::Bot),
    ("↑↓", "move", Bar::Bot),
    ("PgUp/PgDn", "page", Bar::Bot),
    ("Home/End", "ends", Bar::Bot),
    ("m/F10", "menus", Bar::Bot),
];

/// Alt+letter opens the menu whose title starts with that letter (S, C, T, H).
/// The letter is underlined in the menu bar so the shortcut is discoverable.
fn menu_for_hotkey(c: char) -> Option<usize> {
    let c = c.to_ascii_lowercase();
    MENUS
        .iter()
        .position(|(t, _)| t.chars().next().map(|f| f.to_ascii_lowercase()) == Some(c))
}

fn bar_line(which: Bar) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    let mut first = true;
    for (k, what, w) in KEYS.iter() {
        if *w != which {
            continue;
        }
        if !first {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        }
        first = false;
        spans.push(Span::styled(*k, Style::default().fg(Color::Yellow)));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(*what, Style::default().fg(Color::Gray)));
    }
    Line::from(spans)
}

/// Rows a hint bar needs at `width` so hints WRAP on narrow terminals instead
/// of clipping. Clamped: never more than 3 rows of chrome per bar.
fn bar_height(which: Bar, width: u16) -> u16 {
    let len: usize = bar_line(which)
        .spans
        .iter()
        .map(|s| s.content.chars().count())
        .sum();
    let w = width.max(1) as usize;
    (((len + w - 1) / w) as u16).clamp(1, 3)
}

/// Whether the New-session modal launches an AI agent (provider) or an app
/// (a foreground non-AI tool like glint). Selected by the Type field.
#[derive(Clone, Copy, PartialEq)]
enum AgentType {
    Agent,
    App,
}

/// A field in the New-session modal. The set of *active* fields depends on the
/// Type: Agent → Type/Provider/Model/Danger; App → Type/App (no model/danger).
#[derive(Clone, Copy, PartialEq, Debug)]
enum MField {
    Type,
    Host,
    Provider,
    App,
    Model,
    Danger,
    Launch,
    Cancel,
}

/// New-session modal state.
struct NewModal {
    atype: AgentType,
    provider_idx: usize,
    app_idx: usize,
    model: String,
    danger: bool,
    focus: MField,
    dd_open: bool,    // provider pulldown open
    dd_sel: usize,    // highlighted provider in the pulldown
    mdd_open: bool,   // model pulldown open
    mdd_sel: usize,   // highlighted row in the model pulldown (0 = default)
    add_open: bool,   // app pulldown open
    add_sel: usize,   // highlighted app in the pulldown
    hdd_open: bool,   // host pulldown open
    hdd_sel: usize,   // highlighted row in the host pulldown
    /// Which machine to start the agent on: 0 = this machine (local), 1.. index
    /// into `st.remotes`. Chosen from the Host pulldown; only shown when at
    /// least one remote gateway is configured and Type is Agent.
    host_idx: usize,
}

/// Detail overlay state (v3 §3.4): sectioned, with scrollable logs.
struct Detail {
    /// 0 = Meta, 1 = Tools, 2 = Logs.
    section: u8,
    /// Last `docker logs --tail` capture for the selected agent.
    logs: Vec<String>,
    /// Lines scrolled UP from the tail. 0 = following the tail.
    scroll: usize,
}

/// Origin of a row in the tools picker — drives its tag and color.
#[derive(Clone, Copy, PartialEq)]
enum ToolKind {
    /// A `.py` present in the image's `/opt/mcp-source` (what actually loads).
    Builtin,
    /// A socket (HTTP/SSE) MCP server from the registry (`mcp-servers/*.toml` +
    /// user TOMLs) — toggling adds/removes its name in `mcp_tools`.
    Registry,
    /// An `http(s)` MCP endpoint already configured in `mcp_tools`.
    Url,
    /// Configured but not a built-in (host-only / stale) — shown so it can be removed.
    Extra,
    /// Always-on binary server (nuts-files) — informational, not toggleable.
    Binary,
    /// A `.py` sitting in the volume's `mcp/` junk drawer that the current image
    /// no longer ships (`/opt/mcp-source` lacks it). These are the orphans that
    /// surface as ghost servers — shown so they can be deleted from disk.
    Stale,
    /// A bridge tool Ferricula discovery generated (`src/ferricula.rs`): on for
    /// every agent while its identity container runs, rewritten at every
    /// launch, removed by n8 when the identity goes away. Informational.
    Discovered,
}

/// Tools picker: add/remove MCP tools for the workspace the next New / Resume
/// will use. Edits that workspace's `.nemesis8.toml` directly, persisted on
/// every toggle. Not reachable for Attach — a live container's tools are fixed
/// at boot, so changing them there would be a lie.
struct ToolsModal {
    /// `.nemesis8.toml` being edited (cwd for New, the session's workspace for Resume).
    target: PathBuf,
    /// Short workspace label for the title.
    target_label: String,
    /// Displayed rows: image built-ins ∪ configured extras, plus the binary header.
    rows: Vec<(String, ToolKind)>,
    /// Currently-enabled tool ids (the staged in-memory `mcp_tools` set).
    enabled: HashSet<String>,
    /// The on-disk set when the picker opened — `enabled != original` means
    /// there are unsaved changes. Toggling stages into `enabled`; writing only
    /// happens on Save (`s`) or the save-on-close confirm. (§3a: never blind-write.)
    original: HashSet<String>,
    /// Staged opt-OUT of always-on built-in servers (config `disabled_builtins`).
    /// A `ToolKind::Binary` row is "on" unless its name is in here; toggling it
    /// flips membership. `disabled != disabled_original` also marks unsaved.
    disabled: HashSet<String>,
    disabled_original: HashSet<String>,
    /// True while the "save changes before closing?" prompt is up.
    confirm_close: bool,
    /// Cursor into the *filtered* row list.
    sel: usize,
    /// Top visible row of the list — scroll offset into the *filtered* rows.
    /// Persisted so navigating/toggling never reshuffles a row already on screen;
    /// clamped each frame (`clamp_tools_scroll`) to keep `sel` visible without ever
    /// scrolling past the end, so the last page is always full (the final tool sits
    /// at the bottom of a full list, never stranded alone at the top).
    scroll: usize,
    /// Substring filter (the picker can hold 40+ tools).
    filter: String,
    filtering: bool,
    /// Transient feedback ("saved → …" / error).
    status: String,
    /// Tool name awaiting a delete confirmation (set by `d`, cleared by `y`/`n`).
    /// Deleting removes the `.py` from the volume's `mcp/` drawer (all
    /// workspaces) plus its antigravity schema-cache dir.
    confirm_delete: Option<String>,
    /// Add-a-socket-server overlay (opened with `a`). When Some, the picker's
    /// keys feed this form instead of the row list.
    adding: Option<AddServerInput>,
    /// Secret-prompt sub-mode. After a Save that newly enables `.py` tools, any
    /// REQUIRED secrets those tools need that aren't already provided (keychain
    /// or host env) are queued here and asked one at a time with hidden input.
    /// `pending_secrets` is the FIFO of env-var names still to ask, the current
    /// one at the front; `secret_input` is the buffer for that one — `Some` means
    /// we're prompting, and the typed value is NEVER rendered (only a `•` mask).
    pending_secrets: Vec<String>,
    secret_input: Option<String>,
}

/// Add-server form state: name / url / optional bearer-token env var. On submit
/// it writes a registry TOML into the container-mapped user dir and enables the
/// server in the target workspace (issue #73).
struct AddServerInput {
    /// 0 = name, 1 = url, 2 = bearer-token env (optional).
    field: usize,
    name: String,
    url: String,
    token_env: String,
    /// Validation message shown under the form.
    error: String,
}

#[derive(Clone, Copy)]
enum GatewayConfirm {
    Start,
    Stop,
}

impl AddServerInput {
    fn new() -> Self {
        AddServerInput {
            field: 0,
            name: String::new(),
            url: String::new(),
            token_env: String::new(),
            error: String::new(),
        }
    }

    fn current_mut(&mut self) -> &mut String {
        match self.field {
            0 => &mut self.name,
            1 => &mut self.url,
            _ => &mut self.token_env,
        }
    }
}

/// Config-management overlay (the Config menu): inspect the active config, or
/// archive-and-reinit it. `mode` selects behavior; confirm modes act on Enter/`y`.
struct ConfigModal {
    mode: ConfigMode,
    /// The workspace `.nemesis8.toml` the actions target (cwd's).
    target: PathBuf,
    target_label: String,
    /// (tool name, resolves-to-something-real) for the Validate report.
    tools: Vec<(String, bool)>,
    /// Other `.nemesis8.toml` files that can shadow sessions (the home-root leak…).
    strays: Vec<PathBuf>,
    status: String,
    /// Set once a confirm action has run (so the modal shows the result).
    done: bool,
}

#[derive(PartialEq, Clone, Copy)]
enum ConfigMode {
    Validate,
    Init,
    Reset,
}

/// One model option from the /models endpoint.
#[derive(Clone, Default, serde::Deserialize)]
pub struct ModelEntry {
    pub id: String,
    #[serde(default)]
    pub label: String,
    /// True when synthesized from host-local credentials (never cached in
    /// `models-cache.json` and omitted when targeting a remote host unless
    /// the remote catalog itself advertises this model ID).
    #[serde(default, skip_deserializing)]
    pub local_only: bool,
}
/// A provider's model list from the /models endpoint.
#[derive(Clone, Default, serde::Deserialize)]
pub struct ProviderModels {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub models: Vec<ModelEntry>,
}

/// The whole /models response — drives the new-session model pulldown.
/// Degrades silently: absent/empty → the model field stays free-text.
#[derive(Clone, Default, serde::Deserialize)]
pub struct ModelCatalog {
    #[serde(default)]
    pub ttl_seconds: u64,
    #[serde(default)]
    pub providers: std::collections::HashMap<String, ProviderModels>,
}

/// Host-side context the control room needs to act (kill, logs, refresh)
/// without exiting the TUI.
pub struct Ctx {
    /// Container runtime binary ("docker"/"podman") for kill + logs.
    pub runtime: String,
    /// Active MCP tools (from config) for the detail Tools section.
    pub tools: Vec<String>,
    /// Ask the background refresher for fresh data right now.
    pub refresh_request: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    /// Fresh running-agent lists pushed by the background refresher (~2s).
    pub updates: Option<std::sync::mpsc::Receiver<Vec<RunningAgent>>>,
    /// Model catalog, fetched once in the background (cached on disk).
    pub models: Option<std::sync::mpsc::Receiver<ModelCatalog>>,
    /// The cwd workspace's `.nemesis8.toml` path (target for New-session tool edits).
    pub config_path: PathBuf,
    /// Image built-in tool filenames (`/opt/mcp-source`), gathered in the
    /// background so the tools picker shows what will actually load.
    pub avail_tools: Option<std::sync::mpsc::Receiver<Vec<String>>>,
    /// Gateway daemon port (the `--port` flag, default 9801 (gateway::DEFAULT_PORT)) — drives the
    /// Gateway menu's start/stop/status and the top-bar status badge.
    pub gateway_port: u16,
    /// Other machines' gateways (`[[remotes]]`), tokens already resolved.
    /// Empty → the control room is exactly the single-machine one.
    pub remotes: Vec<RemoteHost>,
    /// Snapshots of each remote, pushed by main.rs's pollers (~4 s).
    pub remote_updates: Option<std::sync::mpsc::Receiver<RemoteSnapshot>>,
    /// Live container-runtime disk usage & free-space telemetry (~15s).
    pub disk_updates: Option<std::sync::mpsc::Receiver<crate::cleanup::DiskTelemetry>>,
    /// Active `[cleanup]` configuration (threshold, ages, auto-purge toggle).
    pub cleanup_config: crate::config::CleanupConfig,
}
impl Default for Ctx {
    fn default() -> Self {
        Ctx {
            runtime: "docker".to_string(),
            tools: Vec::new(),
            refresh_request: None,
            updates: None,
            models: None,
            config_path: PathBuf::from(".nemesis8.toml"),
            avail_tools: None,
            gateway_port: crate::gateway::DEFAULT_PORT,
            remotes: Vec::new(),
            remote_updates: None,
            disk_updates: None,
            cleanup_config: crate::config::CleanupConfig::default(),
        }
    }
}

/// Two-step permanent session deletion confirmation (GitHub-style):
/// - `step == 1`: confirm intent (`Continue ⏎` / `y`, or `Esc`/`n` to cancel).
/// - `step == 2`: type `"delete"` then press `Enter` (or click `[ DELETE ⏎ ]`).
#[derive(Clone, Debug)]
struct SessionDeleteConfirm {
    session: SessionInfo,
    step: u8,
    typed: String,
    hint: Option<String>,
}

struct State {
    sel: [usize; 2],            // selected row per tab
    tab: usize,                 // 0 = Running, 1 = Sessions
    tstate: [TableState; 2],    // persistent so ratatui keeps scroll offset
    query: String,
    filtering: bool,
    menu_open: Option<usize>,   // which menu is dropped down
    menu_sel: usize,            // highlighted item in the open menu
    status: String,             // status-bar message (menu hints land here)
    menu_x: Vec<u16>,           // start column of each menu title (for clicks)
    detail: Option<Detail>,     // detail overlay for the selected row
    confirm_kill: Option<String>, // kill-confirm modal (agent name)
    confirm_delete: Option<String>, // delete-confirm modal (agent name)
    confirm_delete_session: Option<SessionDeleteConfirm>, // double-confirm session delete modal
    deleted_session_ids: HashSet<String>, // pruned from `sessions` on next loop tick
    confirm_gateway: Option<GatewayConfirm>, // start/stop gateway confirmation
    needs_config_prompt: bool,  // startup: cwd has no .nemesis8.toml → offer to create one
    pane_focused: bool,         // terminal focus state (CSI ? 1004 h FocusGained/FocusLost)
    just_focused_at: Option<std::time::Instant>, // swallows the click that acquired pane focus
    pin_sel: Option<String>,    // re-pin selection to this agent after refresh
    help: Option<u8>,           // Help overlay: 1 = Keys, 2 = About
    modal: Option<NewModal>,    // New-session modal
    providers: Vec<String>,     // installed providers (for the pulldown)
    app_names: Vec<String>,     // installed apps (for the New → App pulldown)
    models: Option<ModelCatalog>, // per-provider model lists (when fetched)
    dflt_provider: usize,       // default provider index when opening the modal
    dflt_model: String,
    dflt_danger: bool,
    tools: Option<ToolsModal>,  // tools picker overlay (add/remove MCP tools)
    config: Option<ConfigModal>, // Config menu overlay (validate / init / reset)
    build: Option<BuildModal>,  // build modal (b / Config ▸ Build image)
    avail_tools: Vec<String>,   // image built-in tool filenames (from bg fetch)
    cwd_config: PathBuf,        // cwd workspace .nemesis8.toml (New-session target)
    provider_hints: HashMap<String, String>, // provider name (lc) → model-picker hint
    gateway_port: u16,          // gateway daemon port (cli --port) for start/stop/status
    gateway_status: String,     // cached gateway status string for the top-bar badge
    remotes: Vec<RemoteHost>,   // other machines' gateways ([[remotes]] in the global config)
    remote_status: Vec<(String, String)>, // (host name, "v0.27.0" | "unreachable: …" | "…") for the badges
    agent_hosts: HashMap<String, String>, // agent name → remote host name (absent = local)
    // Sessions tab is grouped by workspace, so its visual rows include
    // non-selectable workspace headers. This maps each VISUAL row to the
    // session position it selects (None = a header row). Set by draw_sessions'
    // layout each frame, read by on_mouse to translate a click. Empty on other
    // tabs.
    sess_click_map: Vec<Option<usize>>,
    storage: Option<StorageModal>, // Storage & auto-purge settings modal (s / Config ▸ Storage & cleanup)
    disk_telemetry: Option<crate::cleanup::DiskTelemetry>, // latest live drive + runtime df snapshot
    cleanup_config: crate::config::CleanupConfig,          // active threshold + auto-purge settings
    last_disk_badge: std::cell::Cell<Rect>,                // click hit-box for bottom disk badge
}
    /// Open the New modal. The machine to launch on is the Host pulldown inside

impl State {
    /// it (local by default), so there is one "New session" entry however many
    /// remotes are configured.
    fn open_modal(&mut self) {
        self.modal = Some(NewModal {
            atype: AgentType::Agent,
            provider_idx: self.dflt_provider,
            app_idx: 0,
            model: self.dflt_model.clone(),
            danger: self.dflt_danger,
            focus: MField::Provider,
            dd_open: false,
            dd_sel: self.dflt_provider,
            mdd_open: false,
            mdd_sel: 0,
            add_open: false,
            add_sel: 0,
            hdd_open: false,
            hdd_sel: 0,
            host_idx: 0,
        });
    }

    /// Names for the Host pulldown: this machine first, then each remote.
    fn host_names(&self) -> Vec<String> {
        let mut v = vec!["local".to_string()];
        v.extend(self.remotes.iter().map(|r| r.name.clone()));
        v
    }

    /// The remote host an agent row lives on (None = this machine).
    fn host_of(&self, agent: &str) -> Option<&RemoteHost> {
        let host = self.agent_hosts.get(agent)?;
        self.remotes.iter().find(|r| &r.name == host)
    }

    /// Model options for the modal's current provider: (id, display label).
    /// Empty when the catalog hasn't arrived or the provider has no list —
    /// the model field then stays free-text (graceful degradation).
    fn model_options(&self) -> Vec<(String, String)> {
        let Some(m) = self.modal.as_ref() else { return Vec::new() };
        let is_remote = m.host_idx > 0;
        let prov = self.providers.get(m.provider_idx).map(String::as_str).unwrap_or("");
        self.models
            .as_ref()
            .and_then(|c| c.providers.get(prov))
            .map(|p| {
                p.models
                    .iter()
                    .filter(|e| !(is_remote && e.local_only))
                    .map(|e| {
                        let label = if e.label.is_empty() { e.id.clone() } else { e.label.clone() };
                        (e.id.clone(), label)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    /// The provider's endpoint-suggested default model id, if known.
    fn model_default(&self) -> Option<String> {
        let m = self.modal.as_ref()?;
        let prov = self.providers.get(m.provider_idx)?;
        self.models.as_ref()?.providers.get(prov)?.default.clone()
    }
}

/// Last ~200 log lines for a container, via the runtime CLI (fast, sync).
fn fetch_logs(runtime: &str, name: &str) -> Vec<String> {
    std::process::Command::new(runtime)
        .args(["logs", "--tail", "200", name])
        .output()
        .map(|o| {
            let mut s = String::from_utf8_lossy(&o.stdout).to_string();
            s.push_str(&String::from_utf8_lossy(&o.stderr));
            // Agent CLIs are themselves TUIs, so their container logs are full of
            // ANSI / cursor / alt-screen escapes. Strip them (sanitize_line also
            // collapses \r overwrites) so the log preview renders as clean text
            // instead of a garbled layout.
            s.lines()
                .map(|l| crate::ui::sanitize_line(l.trim_end()))
                .collect()
        })
        .unwrap_or_default()
}

/// Open the control room. Returns the chosen action, or None on quit.
pub fn run(
    running: Vec<RunningAgent>,
    sessions: Vec<SessionInfo>,
    providers: Vec<String>,
    init_provider: &str,
    init_model: Option<&str>,
    init_danger: bool,
    ctx: Ctx,
) -> Result<Option<Outcome>> {
    let providers = if providers.is_empty() {
        // Fallback: the registry's installed providers (data-driven, never a
        // hardcoded list).
        crate::provider_registry::ProviderRegistry::load()
            .names()
            .iter()
            .map(|s| s.to_string())
            .collect()
    } else {
        providers
    };
    let dflt_provider = providers
        .iter()
        .position(|p| p == init_provider)
        .unwrap_or(0);

    // Installed apps (foreground non-AI tools) for the New → Type: App pulldown,
    // data-driven from the registry (apps/*.toml + ~/.nemesis8/apps).
    let app_names: Vec<String> = crate::app_registry::AppRegistry::load().names();

    // Per-provider model-picker hints, data-driven from the provider TOMLs
    // (keyed lowercase). Shown under the model field in the new-session modal.
    let provider_hints: HashMap<String, String> = crate::provider_registry::ProviderRegistry::load()
        .all()
        .filter_map(|d| {
            d.provider
                .picker_hint
                .clone()
                .map(|h| (d.provider.name.to_lowercase(), h))
        })
        .collect();

    enable_raw_mode()?;
    // Restore the terminal on ANY exit — clean return, error, or a render panic
    // (e.g. the resize overflow in #61). Without this a panic leaves the shell in
    // raw mode + alt screen ("half in / half out"). Mirrors docker::TermGuard.
    let _guard = ControlRoomGuard;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableFocusChange
    )?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut st = State {
        tab: 0,
        sel: [0, 0],
        tstate: [TableState::default(), TableState::default()],
        query: String::new(),
        filtering: false,
        menu_open: None,
        menu_sel: 0,
        status: default_status(),
        menu_x: Vec::new(),
        detail: None,
        confirm_kill: None,
        confirm_delete: None,
        confirm_delete_session: None,
        deleted_session_ids: HashSet::new(),
        confirm_gateway: None,
        // Offer to create a config on startup when the cwd has none (a bare `n8`
        // in a fresh dir). Answered once; `y` opens the Tools picker (its Save
        // writes the file), `n` dismisses.
        needs_config_prompt: !ctx.config_path.exists(),
        pane_focused: true,
        just_focused_at: None,
        pin_sel: None,
        help: None,
        modal: None,
        providers,
        app_names,
        models: None,
        dflt_provider,
        dflt_model: init_model.unwrap_or("").to_string(),
        dflt_danger: init_danger,
        tools: None,
        config: None,
        build: None,
        avail_tools: Vec::new(),
        cwd_config: ctx.config_path.clone(),
        provider_hints,
        gateway_port: ctx.gateway_port,
        gateway_status: crate::daemon::status_line(ctx.gateway_port),
        remotes: ctx.remotes.clone(),
        remote_status: ctx.remotes.iter().map(|r| (r.name.clone(), "…".to_string())).collect(),
        agent_hosts: HashMap::new(),
        sess_click_map: Vec::new(),
        storage: None,
        disk_telemetry: None,
        cleanup_config: ctx.cleanup_config.clone(),
        last_disk_badge: std::cell::Cell::new(Rect::default()),
    };
    let mut running = running;
    let mut sessions = sessions;
    let danger = init_danger;

    let result = (|| -> Result<Option<Outcome>> {
        loop {
            // Drain background refresher data (stale-while-revalidate, v3
            // §4.5): take the newest list, keep the selection pinned to the
            // selected agent's NAME, not its row index.
            if let Some(rx) = ctx.updates.as_ref() {
                let mut newest: Option<Vec<RunningAgent>> = None;
                while let Ok(v) = rx.try_recv() {
                    newest = Some(v);
                }
                if let Some(v) = newest {
                    if st.pin_sel.is_none() {
                        let cur = filter_running(&running, &st.query);
                        st.pin_sel = cur.get(st.sel[0]).map(|&i| running[i].name.clone());
                    }
                    // The local refresher knows only this machine's containers;
                    // rows from other hosts ride along untouched.
                    let remote_rows: Vec<RunningAgent> =
                        running.iter().filter(|r| r.host.is_some()).cloned().collect();
                    running = v;
                    running.extend(remote_rows);
                    // Live logs: keep the open detail overlay's log tail fresh.
                    if st.tab == 0 {
                        if let Some(d) = st.detail.as_mut() {
                            let cur = filter_running(&running, &st.query);
                            if let Some(&i) = cur.get(st.sel[0]) {
                                d.logs = fetch_logs(&ctx.runtime, &running[i].name);
                            }
                        }
                    }
                }
            }

            // Snapshots of other machines' gateways (main.rs polls each one).
            if let Some(rx) = ctx.remote_updates.as_ref() {
                while let Ok(snap) = rx.try_recv() {
                    apply_remote_snapshot(&mut st, &mut running, &mut sessions, snap);
                }
            // Live disk usage & runtime df telemetry (main.rs polls ~15s).
            if let Some(rx) = ctx.disk_updates.as_ref() {
                while let Ok(snap) = rx.try_recv() {
                    st.disk_telemetry = Some(snap);
                }
            }
            }
            // Model catalog arriving from the background fetch.
            if let Some(rx) = ctx.models.as_ref() {
                while let Ok(cat) = rx.try_recv() {
                    st.models = Some(cat);
                }
            }

            // Image built-in tool list arriving from the background fetch. If
            // the picker is already open (opened before the list landed), refresh
            // its rows so newly-available built-ins appear without a reopen.
            if let Some(rx) = ctx.avail_tools.as_ref() {
                let mut got = false;
                while let Ok(list) = rx.try_recv() {
                    st.avail_tools = list;
                    got = true;
                }
                if got {
                    let avail = st.avail_tools.clone();
                    let installed = installed_volume_tools();
                    if let Some(t) = st.tools.as_mut() {
                        t.rows = build_tool_rows(&avail, &installed, &t.enabled);
                        t.sel = t.sel.min(t.rows.len().saturating_sub(1));
                    }
                }
            }

            if !st.deleted_session_ids.is_empty() {
                sessions.retain(|s| !st.deleted_session_ids.contains(&s.id));
                st.deleted_session_ids.clear();
            }

            // Filtered index lists for the active tab.
            let run_idx = filter_running(&running, &st.query);
            // Sessions are grouped by workspace: sort the filtered indices and
            // build the header+session layout. sess_idx stays the thing sel[1]
            // indexes; sess_vis is the visual layout; sess_click_map lets
            // on_mouse translate a click past the header rows.
            let (sess_idx, sess_vis) = group_sessions(&sessions, filter_sessions(&sessions, &st.query));
            st.sess_click_map = sess_vis
                .iter()
                .map(|v| match v {
                    SessVis::Session(k) => Some(*k),
                    SessVis::Header(_) => None,
                })
                .collect();
            // A HOST column only once another machine is in the picture.
            let show_hosts = !st.remotes.is_empty();
            // Re-pin selection by agent name after a refresh reordered rows.
            if let Some(name) = st.pin_sel.take() {
                if let Some(pos) = run_idx.iter().position(|&i| running[i].name == name) {
                    st.sel[0] = pos;
                }
            }
            let len = if st.tab == 0 { run_idx.len() } else { sess_idx.len() };
            let last = len.saturating_sub(1);
            if st.sel[st.tab] > last {
                st.sel[st.tab] = last;
            }

            // Layout (also used for mouse hit-testing). Danger mode draws a
            // heavy red frame around everything (v3 §3.7), so content insets.
            // Use the LIVE terminal size, not get_frame().area(): the latter is
            // the current buffer, which is only resized inside terminal.draw().
            // On a shrink, the stale (larger) buffer area would lay everything
            // out too wide, then draw() resizes smaller and the render writes
            // past the edge → "index outside of buffer" panic (#61).
            let root = terminal
                .size()
                .map(|s| Rect::new(0, 0, s.width, s.height))
                .unwrap_or_else(|_| terminal.get_frame().area());
            let area = if danger {
                Rect::new(
                    root.x + 1,
                    root.y + 1,
                    root.width.saturating_sub(2),
                    root.height.saturating_sub(2),
                )
            } else {
                root
            };
            // All key hints live on the BOTTOM nav bar now (kept off the top so
            // they don't crowd the menu). It wraps on narrow terminals; a status
            // message takes the row instead when present.
            let status_h = if st.filtering || !st.status.is_empty() {
                1
            } else {
                bar_height(Bar::Bot, area.width)
            };
            let chunks = Layout::vertical([
                Constraint::Length(1),        // menu bar
                Constraint::Length(1),        // tab strip
                Constraint::Min(1),           // table
                Constraint::Length(status_h), // bottom nav/hint bar (wraps)
                Constraint::Length(1),        // gateway status bar
            ])
            .split(area);
            let (bar_r, tabs_r, table_r, status_r, gw_r) =
                (chunks[0], chunks[1], chunks[2], chunks[3], chunks[4]);

            // Precompute menu title x-offsets for click hit-testing.
            st.menu_x.clear();
            let mut x = bar_r.x + 1;
            for (title, _) in MENUS {
                st.menu_x.push(x);
                x += title.len() as u16 + 3; // title + padding
            }

            st.tstate[st.tab].select(Some(st.sel[st.tab]));

            // Keep the tools-picker scroll in sync with its selection before drawing
            // (draw takes &st, so it can't adjust scroll itself).
            if let Some(t) = st.tools.as_mut() {
                let list_h = tools_modal_geom(area).1.height as usize;
                let n = filter_tool_rows(t).len();
                clamp_tools_scroll(t, n, list_h);
            }

            terminal.draw(|f| {
                if danger {
                    f.render_widget(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_style(crate::theme::danger_border()),
                        root,
                    );
                }
                draw_bar(f, bar_r, &st, danger);
                draw_tabs(f, tabs_r, &st, run_idx.len(), sess_idx.len());
                if st.tab == 0 {
                    draw_running(f, table_r, &running, &run_idx, &mut st.tstate[0], show_hosts);
                } else {
                    draw_sessions(f, table_r, &sessions, &sess_idx, &sess_vis, &mut st.tstate[1], show_hosts);
                }
                draw_status(f, status_r, &st);
                draw_gateways(f, gw_r, &st);
                if st.detail.is_some() {
                    draw_detail(f, area, &st, &ctx, &running, &run_idx, &sessions, &sess_idx);
                }
                if let Some(h) = st.help {
                    draw_help(f, area, h);
                }
                if st.modal.is_some() {
                    draw_modal(f, area, &st);
                }
                if st.build.is_some() {
                    draw_build(f, area, &st);
                }
                if st.storage.is_some() {
                    draw_storage(f, area, &st);
                }
                if st.tools.is_some() {
                    draw_tools(f, area, &st);
                }
                if st.config.is_some() {
                    draw_config(f, area, &st);
                }
                if st.confirm_kill.is_some() || st.confirm_delete.is_some() || st.confirm_gateway.is_some() {
                    draw_confirm(f, area, &st);
                }
                if st.confirm_delete_session.is_some() {
                    draw_session_delete_confirm(f, area, &st);
                }
                if st.needs_config_prompt {
                    draw_config_prompt(f, area);
                }
                if let Some(mi) = st.menu_open {
                    draw_dropdown(f, bar_r, &st, mi);
                }
            })?;

            // Poll with a timeout so refresher data shows without a keypress.
            if !event::poll(std::time::Duration::from_millis(250))? {
                continue;
            }
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    if let Some(action) = on_key(&mut st, k.code, k.modifiers, &ctx, &running, &run_idx, &sessions, &sess_idx, last) {
                        match action {
                            Flow::Return(a) => return Ok(a),
                            Flow::Continue => {}
                        }
                    }
                }
                Event::FocusLost => {
                    on_focus_lost(&mut st);
                }
                Event::FocusGained => {
                    on_focus_gained(&mut st, std::time::Instant::now());
                }
                Event::Mouse(m) => {
                    if should_swallow_focus_mouse(&mut st, &m, std::time::Instant::now()) {
                        continue;
                    }
                    if let Some(action) = on_mouse(&mut st, m, area, bar_r, tabs_r, table_r, &ctx, &running, &run_idx, last) {
                        match action {
                            Flow::Return(a) => return Ok(a),
                            Flow::Continue => {}
                        }
                    }
                }
                _ => {}
            }
        }
    })();

    disable_raw_mode().ok();
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableFocusChange
    )
    .ok();
    terminal.show_cursor().ok();
    result
}

/// Restores the terminal (cooked mode, main screen, mouse off, cursor shown) on
/// drop, so a panic in the control-room render can't strand the shell "half in /
/// half out". Created right after `enable_raw_mode()`; the explicit teardown on
/// the clean path runs first and double-restoring is harmless.
struct ControlRoomGuard;

impl Drop for ControlRoomGuard {
    fn drop(&mut self) {
        disable_raw_mode().ok();
        execute!(
            io::stdout(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableFocusChange,
            crossterm::cursor::Show
        )
        .ok();
    }
}

/// Window after `Event::FocusGained` during which the focus-acquiring mouse
/// click arriving on the same gesture is consumed without firing UI hit-tests.
const FOCUS_CLICK_GUARD: std::time::Duration = std::time::Duration::from_millis(150);

fn on_focus_lost(st: &mut State) {
    st.pane_focused = false;
    st.just_focused_at = None;
}

fn on_focus_gained(st: &mut State, now: std::time::Instant) {
    if !st.pane_focused {
        st.just_focused_at = Some(now);
    }
    st.pane_focused = true;
}

/// Swallow a mouse click whose sole purpose was focusing an unfocused terminal
/// pane so focusing the pane never dismisses an open modal or triggers a button.
fn should_swallow_focus_mouse(
    st: &mut State,
    m: &event::MouseEvent,
    now: std::time::Instant,
) -> bool {
    if !st.pane_focused {
        if matches!(m.kind, MouseEventKind::Down(_)) {
            st.pane_focused = true;
            st.just_focused_at = None;
        }
        return true;
    }
    if let Some(t) = st.just_focused_at {
        if now.saturating_duration_since(t) <= FOCUS_CLICK_GUARD {
            match m.kind {
                MouseEventKind::Down(_) => {
                    st.just_focused_at = None;
                    return true;
                }
                MouseEventKind::Up(_) | MouseEventKind::Drag(_) => {
                    return true;
                }
                _ => {}
            }
        } else {
            st.just_focused_at = None;
        }
    }
    false
}

enum Flow {
    Return(Option<Outcome>),
    Continue,
}

fn default_status() -> String {
    String::new()
}

// ── filtering ───────────────────────────────────────────────────────────────

fn filter_running(running: &[RunningAgent], q: &str) -> Vec<usize> {
    let ql = q.to_lowercase();
    let mut idx: Vec<usize> = running
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            // Match EVERY column the table displays — a filter that can't see
            // what the user can see reads as "search is broken" (typing a
            // workspace with 6 containers live returned zero rows because
            // workspace/session weren't matched).
            q.is_empty()
                || r.name.to_lowercase().contains(&ql)
                || r.provider.to_lowercase().contains(&ql)
                || r.last_log.to_lowercase().contains(&ql)
                || r.session_id.as_deref().unwrap_or("").to_lowercase().contains(&ql)
                || r.workspace.as_deref().unwrap_or("").to_lowercase().contains(&ql)
                || r.host.as_deref().unwrap_or("local").to_lowercase().contains(&ql)
        })
        .map(|(i, _)| i)
        .collect();
    // This machine first, then each remote host in name order; inside a host,
    // blocked agents first (needs-input → working → …), stable within rank so
    // docker's ordering is preserved inside each group (v3 §1.3).
    idx.sort_by_key(|&i| (running[i].host.clone().unwrap_or_default(), running[i].state.rank()));
    idx
}

fn filter_sessions(sessions: &[SessionInfo], q: &str) -> Vec<usize> {
    let ql = q.to_lowercase();
    let idx = sessions
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            q.is_empty()
                || s.id.to_lowercase().contains(&ql)
                || s.provider.as_deref().unwrap_or("").to_lowercase().contains(&ql)
                || s.workspace.as_deref().unwrap_or("").to_lowercase().contains(&ql)
                || s.host.as_deref().unwrap_or("local").to_lowercase().contains(&ql)
        })
        .map(|(i, _)| i)
        .collect::<Vec<usize>>();
    // This machine's sessions first (in their listed order), then each remote
    // host's, grouped by host name.
    let mut idx = idx;
    idx.sort_by_key(|&i| sessions[i].host.clone().unwrap_or_default());
    idx
}

fn gateway_running(st: &State) -> bool {
    crate::daemon::is_listening(st.gateway_port)
}

fn menu_items(st: &State, mi: usize) -> Vec<String> {
    let items: Vec<String> = MENUS
        .get(mi)
        .map(|(_, items)| {
            items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    // Config item 2 is the gateway toggle — flip the label by state.
                    if mi == 1 && i == 2 {
                        if gateway_running(st) {
                            "Stop gateway".to_string()
                        } else {
                            "Start gateway".to_string()
                        }
                    } else {
                        (*item).to_string()
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    // The machine to launch on is the Host pulldown inside the New modal, so the
    // Session menu stays a fixed two items however many remotes are configured.
    items
}

// ── rendering ─────────────────────────────────────────────────────────────

/// The menu titles on the top bar, with each Alt+letter hotkey (the first
/// letter) underlined. Widths match the click offsets computed into st.menu_x:
/// a leading " ", then " Title " + " " per menu.
fn menu_bar_spans(menu_open: Option<usize>) -> Vec<Span<'static>> {
    let mut spans = vec![Span::raw(" ")];
    for (i, (title, _)) in MENUS.iter().enumerate() {
        let style = if menu_open == Some(i) {
            Style::default().bg(Color::Indexed(238)).fg(Color::White).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Cyan)
        };
        let split = title.chars().next().map_or(0, char::len_utf8);
        let (hot, rest) = title.split_at(split);
        spans.push(Span::styled(" ", style));
        spans.push(Span::styled(hot, style.add_modifier(Modifier::UNDERLINED)));
        spans.push(Span::styled(format!("{rest} "), style));
        spans.push(Span::raw(" "));
    }
    spans
}

fn draw_bar(f: &mut ratatui::Frame, r: Rect, st: &State, danger: bool) {
    let mut spans = menu_bar_spans(st.menu_open);
    spans.push(Span::styled(
        format!(" v{} ", env!("CARGO_PKG_VERSION")),
        Style::default().fg(Color::DarkGray),
    ));
    // The gateway status badges (local + per-remote) live on their own bar at
    // the very bottom now — see draw_gateways() — so the top row stays just
    // navigation and doesn't crowd.
    f.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::Indexed(236))),
        r,
    );
    // Right side: the DANGER badge when armed (v3 §3.7), else the app label.
    let label = if danger { " ⚠ DANGER " } else { " n8 control room " };
    let style = if danger {
        crate::theme::danger_badge()
    } else {
        Style::default().fg(Color::DarkGray)
    };
    if r.width as usize > label.chars().count() {
        let lx = r.x + r.width - label.chars().count() as u16 - 1;
        f.render_widget(
            Paragraph::new(Span::styled(label, style)),
            Rect::new(lx, r.y, label.chars().count() as u16, 1),
        );
    }
}

/// Format the compact live disk telemetry badge shown on the right side of the
/// bottom status bar, styled by severity (`Ok` / `Warning` / `Critical`) against
/// the user's configured `min_free_gb` threshold.
fn disk_badge_spans(
    tele: Option<&crate::cleanup::DiskTelemetry>,
    cfg: &crate::config::CleanupConfig,
) -> (Vec<Span<'static>>, usize) {
    use crate::cleanup::{DiskSeverity, format_bytes};

    let Some(tele) = tele else {
        let s = " disk ◌ probing… ".to_string();
        let len = s.chars().count();
        return (
            vec![Span::styled(s, Style::default().fg(Color::DarkGray))],
            len,
        );
    };
    let Some(ref low) = tele.lowest else {
        let s = format!(" {} disk n/a ", tele.backend_label);
        let len = s.chars().count();
        return (
            vec![Span::styled(s, Style::default().fg(Color::DarkGray))],
            len,
        );
    };

    let sev = tele.severity(cfg.min_free_gb);
    let drive = low.short_drive();
    let short_drive: String = if drive.chars().count() > 16 {
        let tail: String = drive.chars().rev().take(15).collect::<Vec<_>>().into_iter().rev().collect();
        format!("…{tail}")
    } else {
        drive.to_string()
    };
    let reclaim_part = tele
        .runtime_df
        .as_ref()
        .filter(|df| df.total_reclaimable_bytes > 0)
        .map(|df| format!(" · {} df", format_bytes(df.total_reclaimable_bytes)))
        .unwrap_or_default();

    let (spans, text_len) = match sev {
        DiskSeverity::Critical => {
            let txt = format!(
                " ✖ {} {} {:.1}G free (<{}G!){} ",
                tele.backend_label,
                short_drive,
                low.free_gb(),
                cfg.min_free_gb,
                reclaim_part,
            );
            let len = txt.chars().count();
            (
                vec![Span::styled(
                    txt,
                    Style::default()
                        .bg(Color::Red)
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )],
                len,
            )
        }
        DiskSeverity::Warning => {
            let txt = format!(
                " ▲ {} {} {:.1}G free (min {}G){} ",
                tele.backend_label,
                short_drive,
                low.free_gb(),
                cfg.min_free_gb,
                reclaim_part,
            );
            let len = txt.chars().count();
            (
                vec![Span::styled(
                    txt,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )],
                len,
            )
        }
        DiskSeverity::Ok => {
            let glyph = " ● ".to_string();
            let rest = format!(
                "{} {} {:.1}G free{} ",
                tele.backend_label,
                short_drive,
                low.free_gb(),
                reclaim_part,
            );
            let len = glyph.chars().count() + rest.chars().count();
            (
                vec![
                    Span::styled(glyph, Style::default().fg(Color::Green)),
                    Span::styled(rest, Style::default().fg(Color::Gray)),
                ],
                len,
            )
        }
    };
    (spans, text_len)
}

/// The bottom-most status row: the local gateway badge ("gw ●/○ …") + per-remote
/// gateway badges on the left, and live container-runtime disk telemetry on the
/// right (clicking the disk badge opens the Storage & Cleanup modal).
fn draw_gateways(f: &mut ratatui::Frame, r: Rect, st: &State) {
    let up = st.gateway_status.starts_with("running") || st.gateway_status.starts_with("starting");
    let (glyph, gstyle) = if up {
        ("●", Style::default().fg(Color::Green))
    } else {
        ("○", Style::default().fg(Color::DarkGray))
    };
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(format!("gw {glyph} "), gstyle),
        Span::styled(st.gateway_status.clone(), Style::default().fg(Color::Gray)),
    ];
    // One badge per remote gateway: ● when it answered (with its version),
    // ○ when not. Same shape as the local gateway badge so the eye reads
    // "these are the machines online".
    for (name, status) in &st.remote_status {
        let up = status.starts_with('v');
        let (glyph, gstyle) = if up {
            ("●", Style::default().fg(Color::Green))
        } else if status == "…" {
            ("◌", Style::default().fg(Color::DarkGray))
        } else {
            ("○", Style::default().fg(Color::Red))
        };
        spans.push(Span::raw("  "));
        spans.push(Span::styled(format!("{name} {glyph} "), gstyle));
        spans.push(Span::styled(status.clone(), Style::default().fg(Color::Gray)));
    }
    f.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::Indexed(236))),
        r,
    );

    // Right-aligned live disk telemetry badge (click to open Storage & cleanup).
    let (disk_spans, disk_w) = disk_badge_spans(st.disk_telemetry.as_ref(), &st.cleanup_config);
    let badge_w = (disk_w as u16).min(r.width);
    if badge_w > 0 && r.width >= badge_w {
        let bx = r.x + r.width.saturating_sub(badge_w);
        let badge_r = Rect::new(bx, r.y, badge_w, 1);
        st.last_disk_badge.set(badge_r);
        f.render_widget(
            Paragraph::new(Line::from(disk_spans)).style(Style::default().bg(Color::Indexed(236))),
            badge_r,
        );
    } else {
        st.last_disk_badge.set(Rect::default());
    }
}
fn draw_tabs(f: &mut ratatui::Frame, r: Rect, st: &State, n_run: usize, n_sess: usize) {
    let titles = vec![
        Line::from(format!(" Containers ({n_run}) ")),
        Line::from(format!(" Sessions ({n_sess}) ")),
    ];
    let tabs = Tabs::new(titles)
        .select(st.tab)
        .highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD))
        .divider("");
    f.render_widget(tabs, r);
}

/// The HOST cell for a row: "local" in grey, a remote's name in magenta.
fn host_cell(host: Option<&str>) -> Cell<'static> {
    match host {
        Some(h) => Cell::from(h.chars().take(10).collect::<String>())
            .style(Style::default().fg(Color::Magenta)),
        None => Cell::from("local").style(Style::default().fg(Color::DarkGray)),
    }
}

fn draw_running(
    f: &mut ratatui::Frame,
    r: Rect,
    running: &[RunningAgent],
    idx: &[usize],
    state: &mut TableState,
    show_host: bool,
) {
    let mut head = vec!["ST", "NAME", "PROV", "SESSION ID", "UPTIME", "WORKSPACE"];
    if show_host {
        head.insert(2, "HOST");
    }
    let header = Row::new(head)
        .style(Style::default().fg(Color::Indexed(244)).add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = idx
        .iter()
        .map(|&i| {
            let a = &running[i];
            let sid: String = a
                .session_id
                .as_deref()
                .map(|s| s.chars().take(13).collect())
                .unwrap_or_else(|| "—".into());
            let mut cells = vec![
                Cell::from(a.state.glyph()).style(a.state.style()),
                Cell::from(a.name.clone()).style(Style::default().fg(Color::Cyan)),
                Cell::from(a.provider.chars().take(12).collect::<String>())
                    .style(Style::default().fg(Color::Green)),
                Cell::from(sid),
                Cell::from(a.uptime.clone()).style(Style::default().fg(Color::Gray)),
                Cell::from(crate::session::display_workspace(a.workspace.as_deref()))
                    .style(Style::default().fg(Color::DarkGray)),
            ];
            if show_host {
                cells.insert(2, host_cell(a.host.as_deref()));
            }
            Row::new(cells)
        })
        .collect();
    let mut widths = vec![
        Constraint::Length(2),
        Constraint::Length(16),
        Constraint::Length(12),
        Constraint::Length(14),
        Constraint::Length(12),
        Constraint::Min(10),
    ];
    if show_host {
        widths.insert(2, Constraint::Length(10));
    }
    render_table(f, r, header, rows, idx.len(), widths, state, "Containers — ⏎ detail · a attach · k kill · d delete · l logs");
}

/// A visual row in the grouped Sessions table: a workspace header (not
/// selectable) or a session at position `k` in the workspace-sorted sess_idx.
enum SessVis {
    Header(String),
    Session(usize),
}

/// Workspace-sort the filtered session indices and lay them out as header +
/// session rows. Returns the sorted sess_idx (so `sel[1]` still indexes it) and
/// the visual layout. The unknown-workspace bucket ("—") sinks to the end;
/// within a workspace the incoming order (recent-first) is preserved (stable
/// sort).
fn group_sessions(sessions: &[SessionInfo], sess_idx: Vec<usize>) -> (Vec<usize>, Vec<SessVis>) {
    let key = |i: usize| crate::session::display_workspace(sessions[i].workspace.as_deref());
    let mut sorted = sess_idx;
    sorted.sort_by(|&a, &b| {
        let (ka, kb) = (key(a), key(b));
        match (ka.as_str(), kb.as_str()) {
            ("—", "—") => std::cmp::Ordering::Equal,
            ("—", _) => std::cmp::Ordering::Greater,
            (_, "—") => std::cmp::Ordering::Less,
            _ => ka.cmp(&kb),
        }
    });
    let mut vis = Vec::with_capacity(sorted.len() + 8);
    let mut cur: Option<String> = None;
    for (k, &i) in sorted.iter().enumerate() {
        let ws = key(i);
        if cur.as_deref() != Some(ws.as_str()) {
            vis.push(SessVis::Header(ws.clone()));
            cur = Some(ws);
        }
        vis.push(SessVis::Session(k));
    }
    (sorted, vis)
}

fn draw_sessions(
    f: &mut ratatui::Frame,
    r: Rect,
    sessions: &[SessionInfo],
    idx: &[usize],
    vis: &[SessVis],
    state: &mut TableState,
    show_host: bool,
) {
    // Workspace lives in the group headers now, not in a per-row column; the id
    // is shortened to its first 8 chars (the header carries the context).
    let mut head = vec!["SESSION ID", "PROV", "STARTED", "STOPPED", "RAN", "SIZE"];
    if show_host {
        head.insert(1, "HOST");
    }
    let header = Row::new(head)
        .style(Style::default().fg(Color::Indexed(244)).add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = vis
        .iter()
        .map(|v| match v {
            SessVis::Header(ws) => Row::new(vec![Cell::from(ws.clone())
                .style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD))]),
            SessVis::Session(k) => {
                let s = &sessions[idx[*k]];
                let short_id: String = s.id.chars().take(8).collect();
                let mut cells = vec![
                    // Two-space indent so sessions sit under their workspace header.
                    Cell::from(format!("  {short_id}")).style(Style::default().fg(Color::Cyan)),
                    Cell::from(s.provider.clone().unwrap_or_else(|| "-".into()))
                        .style(Style::default().fg(Color::Green)),
                    Cell::from(crate::session::compact_time(s.created.as_deref()))
                        .style(Style::default().fg(Color::Gray)),
                    Cell::from(crate::session::compact_time(s.modified.as_deref()))
                        .style(Style::default().fg(Color::Gray)),
                    Cell::from(crate::session::duration_str(s.created.as_deref(), s.modified.as_deref()))
                        .style(Style::default().fg(Color::Indexed(244))),
                    Cell::from(crate::session::format_size(s.size_bytes))
                        .style(Style::default().fg(Color::Indexed(244))),
                ];
                if show_host {
                    cells.insert(1, host_cell(s.host.as_deref()));
                }
                Row::new(cells)
            }
        })
        .collect();
    let mut widths = vec![
        Constraint::Length(24), // workspace header / "  " + 8-char id
        Constraint::Length(11),
        Constraint::Length(12), // MM-DD HH:MM
        Constraint::Length(12),
        Constraint::Length(7),
        Constraint::Length(9),
    ];
    if show_host {
        widths.insert(1, Constraint::Length(10));
    }
    // The run loop set `state` to the selected session position (sel[1]); remap
    // it to that session's VISUAL row, since the headers shift everything down.
    if let Some(k) = state.selected() {
        state.select(vis.iter().position(|v| matches!(v, SessVis::Session(kk) if *kk == k)));
    }
    let title = if show_host {
        "Sessions — ⏎ resume (Ctrl+⏎/. = here; a remote session resumes on its host)"
    } else {
        "Sessions — ⏎ resume (Ctrl+⏎/. = here)"
    };
    render_table(f, r, header, rows, vis.len(), widths, state, title);
}

#[allow(clippy::too_many_arguments)]
fn render_table(
    f: &mut ratatui::Frame,
    r: Rect,
    header: Row,
    rows: Vec<Row>,
    total: usize,
    widths: impl IntoIterator<Item = Constraint>,
    state: &mut TableState,
    title: &str,
) {
    let table = Table::new(rows, widths)
        .header(header)
        .block(Block::default().borders(Borders::ALL).title(format!("  {title}  ")))
        .row_highlight_style(
            Style::default().bg(Color::Indexed(238)).fg(Color::White).add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    f.render_stateful_widget(table, r, state);

    // Scrollbar reflecting offset/total.
    if total > r.height.saturating_sub(3) as usize {
        let mut sb = ScrollbarState::new(total).position(state.offset());
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight).begin_symbol(None).end_symbol(None),
            r,
            &mut sb,
        );
    }
}

fn draw_status(f: &mut ratatui::Frame, r: Rect, st: &State) {
    // Bottom bar = navigation only, colorized. While filtering, show the input;
    // a transient `status` message (if any) takes priority.
    let line = if st.filtering {
        Line::from(vec![
            Span::styled(" find: ", Style::default().fg(Color::Yellow)),
            Span::styled(format!("{}▏", st.query), Style::default().fg(Color::White)),
            Span::styled("   esc clears", Style::default().fg(Color::DarkGray)),
        ])
    } else if !st.status.is_empty() {
        Line::from(Span::styled(format!(" {}", st.status), Style::default().fg(Color::Gray)))
    } else {
        bar_line(Bar::Bot)
    };
    f.render_widget(
        Paragraph::new(line)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .style(Style::default().bg(Color::Indexed(236))),
        r,
    );
}

fn draw_dropdown(f: &mut ratatui::Frame, bar: Rect, st: &State, mi: usize) {
    let items = menu_items(st, mi);
    let x = *st.menu_x.get(mi).unwrap_or(&bar.x);
    let w = items.iter().map(|s| s.len()).max().unwrap_or(8) as u16 + 4;
    let h = items.len() as u16 + 2;
    let dr = Rect::new(x, bar.y + 1, w.min(bar.width.saturating_sub(x - bar.x)), h);
    let lines: Vec<Line> = items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let sel = i == st.menu_sel;
            let style = if sel {
                Style::default().bg(Color::Indexed(238)).fg(Color::White).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            Line::from(Span::styled(format!(" {it} "), style))
        })
        .collect();
    f.render_widget(Clear, dr);
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL)),
        dr,
    );
}

fn kv(key: &str, val: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{key:>11}: "), Style::default().fg(Color::Indexed(244))),
        Span::styled(val.to_string(), Style::default().fg(Color::White)),
    ])
}

/// Copy `text` to the OS clipboard via the platform tool. Best-effort — returns
/// false if the tool is missing or fails. Windows: `clip`; macOS: `pbcopy`;
/// Linux: `wl-copy` (Wayland) falling back to `xclip`.
fn copy_to_clipboard(text: &str) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};
    #[cfg(target_os = "windows")]
    let mut cmd = Command::new("clip");
    #[cfg(target_os = "macos")]
    let mut cmd = Command::new("pbcopy");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.arg("-c")
            .arg("command -v wl-copy >/dev/null 2>&1 && wl-copy || xclip -selection clipboard");
        c
    };
    let Ok(mut child) = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

fn centered(parent: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(parent.width);
    let h = h.min(parent.height);
    Rect::new(
        parent.x + parent.width.saturating_sub(w) / 2,
        parent.y + parent.height.saturating_sub(h) / 2,
        w,
        h,
    )
}

/// Rect for the v2 detail overlay: ~85% of the frame (v3 §3.4 — not the old
/// cramped box). Also used by mouse hit-testing.
fn detail_rect(area: Rect) -> Rect {
    centered(
        area,
        (area.width as u32 * 85 / 100) as u16,
        (area.height as u32 * 85 / 100) as u16,
    )
}

/// Detail overlay (v3 §3.4). Running agents get the sectioned Meta/Tools/Logs
/// view with a scrollable, tail-following log pane; sessions keep the compact
/// metadata card.
#[allow(clippy::too_many_arguments)]
fn draw_detail(
    f: &mut ratatui::Frame,
    area: Rect,
    st: &State,
    ctx: &Ctx,
    running: &[RunningAgent],
    run_idx: &[usize],
    sessions: &[SessionInfo],
    sess_idx: &[usize],
) {
    let Some(d) = st.detail.as_ref() else { return };
    let yellow = Style::default().fg(Color::Yellow);

    if st.tab == 1 {
        // Sessions: compact card, unchanged semantics.
        let lines: Vec<Line> = match sess_idx.get(st.sel[1]).map(|&i| &sessions[i]) {
            Some(s) => vec![
                kv("session id", &s.id),
                kv("provider", s.provider.as_deref().unwrap_or("-")),
                kv("modified", s.modified.as_deref().unwrap_or("")),
                kv("workspace", s.workspace.as_deref().unwrap_or("—")),
                kv("path", &s.path),
                Line::from(""),
                Line::from(Span::styled("⏎/a resume · . resume here · c copy id · esc back", yellow)),
            ],
            None => vec![Line::from("no selection")],
        };
        // Wrap long values (workspace/path) instead of clipping; grow the box to
        // fit the wrapped rows so the whole path shows, left-justified.
        let width = 84u16.min(area.width.saturating_sub(2));
        let inner_w = (width.saturating_sub(2)).max(1) as usize; // minus block borders
        let rows: u16 = lines
            .iter()
            .map(|l| ((l.width().max(1) + inner_w - 1) / inner_w) as u16)
            .sum();
        let h = (rows + 2).min(area.height);
        let dr = centered(area, width, h);
        f.render_widget(Clear, dr);
        f.render_widget(
            Paragraph::new(lines)
                .block(Block::default().borders(Borders::ALL).title("  detail  "))
                .wrap(ratatui::widgets::Wrap { trim: false }),
            dr,
        );
        return;
    }

    let Some(a) = run_idx.get(st.sel[0]).map(|&i| &running[i]) else {
        return;
    };
    let dr = detail_rect(area);
    f.render_widget(Clear, dr);

    // Section tabs in the title: [Meta Tools Logs], current highlighted.
    let mut title_spans = vec![Span::raw(format!("  {} · {} ", a.name, a.provider))];
    for (i, name) in ["Meta", "Tools", "Logs"].iter().enumerate() {
        title_spans.push(Span::raw(" "));
        title_spans.push(Span::styled(
            format!(" {name} "),
            if d.section == i as u8 {
                Style::default().bg(Color::Cyan).fg(Color::Black).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            },
        ));
    }
    title_spans.push(Span::raw(" "));
    f.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title(Line::from(title_spans)),
        dr,
    );

    let inner = Rect::new(
        dr.x + 2,
        dr.y + 1,
        dr.width.saturating_sub(4),
        dr.height.saturating_sub(2),
    );
    // Header: state + attach hint + uptime, always visible above the section.
    let header = Line::from(vec![
        Span::styled(a.state.glyph(), a.state.style()),
        Span::styled(format!(" {} ", a.state.label()), a.state.style()),
        Span::styled(format!("· uptime {} ", a.uptime), Style::default().fg(Color::Gray)),
        Span::styled(
            format!("· {}", a.workspace.as_deref().unwrap_or("—")),
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    f.render_widget(Paragraph::new(header), Rect::new(inner.x, inner.y, inner.width, 1));

    let body = Rect::new(
        inner.x,
        inner.y + 2,
        inner.width,
        inner.height.saturating_sub(3),
    );
    match d.section {
        0 => {
            let lines = vec![
                kv("name", &a.name),
                kv("provider", &a.provider),
                kv("state", a.state.label()),
                kv("session id", a.session_id.as_deref().unwrap_or("—")),
                kv("uptime", &a.uptime),
                kv("workspace", a.workspace.as_deref().unwrap_or("—")),
            ];
            f.render_widget(
                Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false }),
                body,
            );
        }
        1 => {
            let mut lines: Vec<Line> = vec![Line::from(Span::styled(
                "active MCP tools (config):",
                Style::default().add_modifier(Modifier::BOLD),
            ))];
            if ctx.tools.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  (none configured)",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                for t in &ctx.tools {
                    lines.push(Line::from(format!("  · {t}")));
                }
            }
            f.render_widget(Paragraph::new(lines), body);
        }
        _ => {
            // Logs: window of the tail, scrolled `d.scroll` lines up from the
            // end. scroll == 0 → following the tail.
            let h = body.height as usize;
            let total = d.logs.len();
            let end = total.saturating_sub(d.scroll.min(total));
            let start = end.saturating_sub(h);
            let lines: Vec<Line> = d.logs[start..end]
                .iter()
                .map(|l| Line::from(l.clone()))
                .collect();
            f.render_widget(Paragraph::new(lines), body);
            if total > h {
                let mut sb = ScrollbarState::new(total.saturating_sub(h)).position(start);
                f.render_stateful_widget(
                    Scrollbar::new(ScrollbarOrientation::VerticalRight)
                        .begin_symbol(None)
                        .end_symbol(None),
                    body,
                    &mut sb,
                );
            }
            if d.scroll > 0 {
                let hint = " ↓ End re-follows tail ";
                f.render_widget(
                    Paragraph::new(Span::styled(hint, Style::default().fg(Color::Yellow))),
                    Rect::new(
                        body.x + body.width.saturating_sub(hint.len() as u16 + 1),
                        body.y + body.height.saturating_sub(1),
                        hint.len() as u16,
                        1,
                    ),
                );
            }
        }
    }

    // Footer: the overlay's own keymap (sanctioned exception — focus layer).
    let footer = Line::from(Span::styled(
        " m meta · t tools · l logs · ↑↓ scroll · a attach · k kill · esc close ",
        yellow,
    ));
    f.render_widget(
        Paragraph::new(footer),
        Rect::new(inner.x, dr.y + dr.height.saturating_sub(2), inner.width, 1),
    );
}

/// Kill-confirm modal rects: (frame, kill button, cancel button).
fn confirm_rects(area: Rect) -> (Rect, Rect, Rect) {
    // Modest fixed size; the message WRAPS (draw_confirm renders it with Wrap)
    // instead of clipping, so the box needn't grow with text length. Height 8 =
    // borders + gap + name line + up to two wrapped message lines + gap +
    // buttons. Buttons sit one row above the bottom border (so this stays in
    // sync with the mouse-hit rects, which reuse confirm_rects).
    let fr = centered(area, 48.min(area.width.saturating_sub(2)), 8);
    let bx = fr.x + 3;
    let by = fr.y + fr.height.saturating_sub(2);
    (fr, Rect::new(bx, by, 10, 1), Rect::new(bx + 14, by, 14, 1))
}

/// Confirmation dialog for actions that should not fire from one accidental key.
fn draw_confirm(f: &mut ratatui::Frame, area: Rect, st: &State) {
    let (title, primary, line1, line2, primary_style) = if let Some(name) = st.confirm_delete.as_ref() {
        (
            "  Delete agent?  ",
            " Delete ⏎ ",
            format!(" {name} "),
            " The container will be deleted. Session is preserved. ".to_string(),
            Style::default().bg(Color::Red).fg(Color::White).add_modifier(Modifier::BOLD),
        )
    } else if let Some(name) = st.confirm_kill.as_ref() {
        (
            "  Kill agent?  ",
            " Kill ⏎ ",
            format!(" {name} "),
            " The session is preserved and resumable. ".to_string(),
            Style::default().bg(Color::Red).fg(Color::White).add_modifier(Modifier::BOLD),
        )
    } else if let Some(action) = st.confirm_gateway {
        match action {
            GatewayConfirm::Start => (
                "  Start gateway?  ",
                " Start ⏎ ",
                format!(" Start the local gateway daemon on :{}? ", st.gateway_port),
                " This enables gateway/control-plane MCP tools. ".to_string(),
                Style::default().bg(Color::Green).fg(Color::Black).add_modifier(Modifier::BOLD),
            ),
            GatewayConfirm::Stop => (
                "  Stop gateway?  ",
                " Stop ⏎ ",
                format!(" Stop the local gateway daemon on :{}? ", st.gateway_port),
                " Running agents continue; gateway MCP tools go offline. ".to_string(),
                Style::default().bg(Color::Red).fg(Color::White).add_modifier(Modifier::BOLD),
            ),
        }
    } else {
        return;
    };
    let (fr, kb, cb) = confirm_rects(area);
    f.render_widget(Clear, fr);
    f.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Red))
            .title(title),
        fr,
    );
    let lines = vec![
        Line::from(Span::styled(
            line1,
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            line2,
            Style::default().fg(Color::Gray),
        )),
    ];
    f.render_widget(
        Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: true }),
        Rect::new(fr.x + 2, fr.y + 2, fr.width.saturating_sub(4), 3),
    );
    f.render_widget(
        Paragraph::new(Span::styled(
            primary,
            primary_style,
        )),
        kb,
    );
    f.render_widget(
        Paragraph::new(Span::styled(" Cancel Esc ", Style::default().fg(Color::Yellow))),
        cb,
    );
}

/// Geometry for the two-step permanent session deletion dialog:
/// `(frame, primary_button, cancel_button)`.
fn session_delete_rects(area: Rect) -> (Rect, Rect, Rect) {
    let fr = centered(area, 58.min(area.width.saturating_sub(2)), 11);
    let bx = fr.x + 3;
    let by = fr.y + fr.height.saturating_sub(2);
    (fr, Rect::new(bx, by, 14, 1), Rect::new(bx + 17, by, 14, 1))
}

fn short_session_id(id: &str) -> String {
    id.chars().take(12).collect()
}

/// Two-step permanent session deletion dialog (GitHub-style):
/// - Step 1/2: shows session metadata & warns that deletion cannot be undone.
/// - Step 2/2: requires typing `"delete"` before enabling `[ DELETE ⏎ ]`.
fn draw_session_delete_confirm(f: &mut ratatui::Frame, area: Rect, st: &State) {
    let Some(dlg) = st.confirm_delete_session.as_ref() else {
        return;
    };
    let (fr, pb, cb) = session_delete_rects(area);
    let short_id = short_session_id(&dlg.session.id);
    let prov = dlg.session.provider.as_deref().unwrap_or("unknown");
    let ws = crate::session::display_workspace(dlg.session.workspace.as_deref());
    let size = crate::session::format_size(dlg.session.size_bytes);

    f.render_widget(Clear, fr);

    if dlg.step <= 1 {
        f.render_widget(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title("  Delete session data? (1/2)  "),
            fr,
        );
        let lines = vec![
            Line::from(Span::styled(
                format!(" {short_id} · {prov} · {ws} ({size}) "),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                " Permanently delete this session's saved data from disk? ",
                Style::default().fg(Color::White),
            )),
            Line::from(Span::styled(
                " This CANNOT be undone — transcript & history will be erased. ",
                Style::default().fg(Color::Red),
            )),
        ];
        f.render_widget(
            Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: true }),
            Rect::new(
                fr.x + 2,
                fr.y + 2,
                fr.width.saturating_sub(4),
                fr.height.saturating_sub(5),
            ),
        );
        f.render_widget(
            Paragraph::new(Span::styled(
                " Continue ⏎ ",
                Style::default()
                    .bg(Color::Yellow)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD),
            )),
            pb,
        );
    } else {
        let ready = dlg.typed.trim().eq_ignore_ascii_case("delete");
        f.render_widget(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Red).add_modifier(Modifier::BOLD))
                .title("  CONFIRM PERMANENT DELETE (2/2)  "),
            fr,
        );
        let input_style = if ready {
            Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
        };
        let mut lines = vec![
            Line::from(Span::styled(
                format!(" {short_id} · {prov} · {ws} "),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                " Type 'delete' then press Enter to erase forever: ",
                Style::default().fg(Color::White),
            )),
            Line::from(vec![
                Span::styled(" > ", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
                Span::styled(format!("{}█", dlg.typed), input_style),
            ]),
        ];
        if let Some(hint) = dlg.hint.as_deref() {
            lines.push(Line::from(Span::styled(
                format!(" {hint} "),
                Style::default().fg(Color::Yellow),
            )));
        }
        f.render_widget(
            Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: true }),
            Rect::new(
                fr.x + 2,
                fr.y + 2,
                fr.width.saturating_sub(4),
                fr.height.saturating_sub(5),
            ),
        );
        let del_style = if ready {
            Style::default()
                .bg(Color::Red)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().bg(Color::Indexed(238)).fg(Color::DarkGray)
        };
        f.render_widget(Paragraph::new(Span::styled("  DELETE ⏎  ", del_style)), pb);
    }

    f.render_widget(
        Paragraph::new(Span::styled(" Cancel Esc ", Style::default().fg(Color::Yellow))),
        cb,
    );
}

fn open_session_delete_confirm(st: &mut State, sessions: &[SessionInfo], sess_idx: &[usize]) {
    let Some(&i) = sess_idx.get(st.sel[1]) else {
        return;
    };
    let s = &sessions[i];
    if let Some(host) = s.host.as_deref() {
        st.status = format!("cannot delete remote session on {host} from here");
        return;
    }
    st.confirm_delete_session = Some(SessionDeleteConfirm {
        session: s.clone(),
        step: 1,
        typed: String::new(),
        hint: None,
    });
}

fn execute_session_delete_with(
    st: &mut State,
    session: &SessionInfo,
    delete_fn: impl FnOnce(&SessionInfo) -> Result<crate::session::DeleteSessionReport>,
) {
    let short_id = short_session_id(&session.id);
    match delete_fn(session) {
        Ok(rep) => {
            st.deleted_session_ids.insert(session.id.clone());
            st.detail = None;
            st.status = if rep.removed_db_rows > 0 {
                format!(
                    "deleted session {short_id} ({} db row(s))",
                    rep.removed_db_rows
                )
            } else {
                format!(
                    "deleted session {short_id} ({})",
                    crate::session::format_size(rep.freed_bytes)
                )
            };
        }
        Err(e) => {
            st.status = format!("delete session {short_id} failed: {e}");
        }
    }
}

fn handle_session_delete_key(st: &mut State, code: KeyCode, mods: KeyModifiers) -> Option<Flow> {
    handle_session_delete_key_with(st, code, mods, crate::session::delete_session)
}

fn handle_session_delete_key_with(
    st: &mut State,
    code: KeyCode,
    mods: KeyModifiers,
    delete_fn: impl FnOnce(&SessionInfo) -> Result<crate::session::DeleteSessionReport>,
) -> Option<Flow> {
    let step = st.confirm_delete_session.as_ref()?.step;
    if step <= 1 {
        match code {
            KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                if let Some(d) = st.confirm_delete_session.as_mut() {
                    d.step = 2;
                    d.typed.clear();
                    d.hint = None;
                }
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') | KeyCode::Char('N') => {
                st.confirm_delete_session = None;
            }
            _ => {}
        }
        return Some(Flow::Continue);
    }

    // Step 2: GitHub-style confirmation — user must type "delete" + Enter.
    match code {
        KeyCode::Esc => {
            st.confirm_delete_session = None;
        }
        KeyCode::Backspace => {
            if let Some(d) = st.confirm_delete_session.as_mut() {
                d.typed.pop();
                d.hint = None;
            }
        }
        KeyCode::Char(c) if !mods.contains(KeyModifiers::CONTROL) && !mods.contains(KeyModifiers::ALT) => {
            if let Some(d) = st.confirm_delete_session.as_mut() {
                if d.typed.len() < 24 {
                    d.typed.push(c);
                    d.hint = None;
                }
            }
        }
        KeyCode::Enter => {
            let ready = st
                .confirm_delete_session
                .as_ref()
                .is_some_and(|d| d.typed.trim().eq_ignore_ascii_case("delete"));
            if ready {
                let session = st.confirm_delete_session.take().unwrap().session;
                execute_session_delete_with(st, &session, delete_fn);
            } else if let Some(d) = st.confirm_delete_session.as_mut() {
                d.hint = Some("Type 'delete' to confirm permanent deletion.".to_string());
            }
        }
        _ => {}
    }
    Some(Flow::Continue)
}

fn handle_session_delete_mouse(
    st: &mut State,
    m: event::MouseEvent,
    area: Rect,
) -> Option<Flow> {
    handle_session_delete_mouse_with(st, m, area, crate::session::delete_session)
}

fn handle_session_delete_mouse_with(
    st: &mut State,
    m: event::MouseEvent,
    area: Rect,
    delete_fn: impl FnOnce(&SessionInfo) -> Result<crate::session::DeleteSessionReport>,
) -> Option<Flow> {
    let step = st.confirm_delete_session.as_ref()?.step;
    if let MouseEventKind::Down(MouseButton::Left) = m.kind {
        let (fr, pb, cb) = session_delete_rects(area);
        let (col, row) = (m.column, m.row);
        if hit(pb, col, row) {
            if step <= 1 {
                if let Some(d) = st.confirm_delete_session.as_mut() {
                    d.step = 2;
                    d.typed.clear();
                    d.hint = None;
                }
            } else {
                let ready = st
                    .confirm_delete_session
                    .as_ref()
                    .is_some_and(|d| d.typed.trim().eq_ignore_ascii_case("delete"));
                if ready {
                    let session = st.confirm_delete_session.take().unwrap().session;
                    execute_session_delete_with(st, &session, delete_fn);
                } else if let Some(d) = st.confirm_delete_session.as_mut() {
                    d.hint = Some("Type 'delete' first, then click DELETE.".to_string());
                }
            }
        } else if hit(cb, col, row) || !hit(fr, col, row) {
            st.confirm_delete_session = None;
        }
    }
    Some(Flow::Continue)
}

/// Startup prompt shown when the cwd has no `.nemesis8.toml`. `y` opens the Tools
/// picker (its Save writes the new config); `n`/Esc dismisses. Reuses
/// `confirm_rects` so the Yes/No button hit-boxes match the mouse handler.
fn draw_config_prompt(f: &mut ratatui::Frame, area: Rect) {
    let (fr, yb, nb) = confirm_rects(area);
    f.render_widget(Clear, fr);
    f.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title("  No nemesis8 config found  "),
        fr,
    );
    let lines = vec![
        Line::from(Span::styled(
            " Create a .nemesis8.toml in this directory? ",
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            " Yes opens the tools picker to choose what to enable. ",
            Style::default().fg(Color::Gray),
        )),
    ];
    f.render_widget(
        Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: true }),
        Rect::new(fr.x + 2, fr.y + 2, fr.width.saturating_sub(4), 3),
    );
    f.render_widget(
        Paragraph::new(Span::styled(
            " Yes (y) ",
            Style::default().bg(Color::Green).fg(Color::Black).add_modifier(Modifier::BOLD),
        )),
        yb,
    );
    f.render_widget(
        Paragraph::new(Span::styled(" No (n/esc) ", Style::default().fg(Color::Yellow))),
        nb,
    );
}

/// Help overlay — Keys (rendered from the KEYS registry) or About.
fn draw_help(f: &mut ratatui::Frame, area: Rect, kind: u8) {
    let lines: Vec<Line> = if kind == 1 {
        let mut v = vec![Line::from(Span::styled(
            "Keys",
            Style::default().add_modifier(Modifier::BOLD),
        ))];
        for (k, what, _) in KEYS {
            v.push(Line::from(vec![
                Span::styled(format!("{k:>10}  "), Style::default().fg(Color::Yellow)),
                Span::raw(*what),
            ]));
        }
        v.push(Line::from(vec![
            Span::styled(format!("{:>10}  ", "Alt+letter"), Style::default().fg(Color::Yellow)),
            Span::raw("open a menu (underlined letter)"),
        ]));
        v.push(Line::from(vec![
            Span::styled(format!("{:>10}  ", "in a menu"), Style::default().fg(Color::Yellow)),
            Span::raw("←→ menu · ↑↓ item · ⏎ pick · esc"),
        ]));
        v.push(Line::from(""));
        v.push(Line::from(Span::styled("esc/q close", Style::default().fg(Color::Gray))));
        v
    } else {
        vec![
            Line::from(Span::styled(
                "nemesis8 control room",
                Style::default().add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from("Run AI agents in Docker. Bare `n8` opens this."),
            Line::from(format!("version {}", env!("CARGO_PKG_VERSION"))),
            Line::from(""),
            Line::from(Span::styled("esc/q close", Style::default().fg(Color::Gray))),
        ]
    };
    let w = 52.min(area.width.saturating_sub(2));
    let h = (lines.len() as u16 + 2).min(area.height.saturating_sub(1));
    let dr = centered(area, w, h);
    f.render_widget(Clear, dr);
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title("  Help  ")),
        dr,
    );
}

// ── new-session modal ────────────────────────────────────────────────────────

// Field order depends on the Type: Agent threads Type→Provider→Model→Danger→
// buttons; App skips Model/Danger (Type→App→buttons).
// `has_hosts` = at least one remote is configured, so the Host row sits between
// Type and Provider in Agent mode. Apps are local-only, so Host is never in the
// App cycle.
fn next_field(atype: AgentType, f: MField, has_hosts: bool) -> MField {
    match atype {
        AgentType::Agent => match f {
            MField::Type => if has_hosts { MField::Host } else { MField::Provider },
            MField::Host => MField::Provider,
            MField::Provider => MField::Model,
            MField::Model => MField::Danger,
            MField::Danger => MField::Launch,
            MField::Launch => MField::Cancel,
            MField::Cancel => MField::Type,
            MField::App => MField::Provider,
        },
        AgentType::App => match f {
            MField::Type => MField::App,
            MField::App => MField::Launch,
            MField::Launch => MField::Cancel,
            MField::Cancel => MField::Type,
            _ => MField::Type,
        },
    }
}
fn prev_field(atype: AgentType, f: MField, has_hosts: bool) -> MField {
    match atype {
        AgentType::Agent => match f {
            MField::Type => MField::Cancel,
            MField::Host => MField::Type,
            MField::Provider => if has_hosts { MField::Host } else { MField::Type },
            MField::Model => MField::Provider,
            MField::Danger => MField::Model,
            MField::Launch => MField::Danger,
            MField::Cancel => MField::Launch,
            MField::App => MField::Type,
        },
        AgentType::App => match f {
            MField::Type => MField::Cancel,
            MField::App => MField::Type,
            MField::Launch => MField::App,
            MField::Cancel => MField::Launch,
            _ => MField::Type,
        },
    }
}

/// Take the modal's choices and return the launch outcome.
fn confirm_modal(st: &mut State) -> Flow {
    if let Some(m) = st.modal.take() {
        if m.atype == AgentType::App {
            // Apps have no model/danger and are local-only — just the app name.
            let Some(app) = st.app_names.get(m.app_idx).cloned() else {
                // No apps available → nothing to launch; just close.
                return Flow::Continue;
            };
            return Flow::Return(Some(Outcome::NewApp { app }));
        }
        let provider = st
            .providers
            .get(m.provider_idx)
            .or(st.providers.first())
            .cloned()
            .unwrap_or_default();
        let t = m.model.trim();
        let model = if t.is_empty() { None } else { Some(t.to_string()) };
        // host_idx 0 = this machine; 1.. selects a remote (index host_idx-1).
        if m.host_idx >= 1 {
            let Some(host) = st.remotes.get(m.host_idx - 1).cloned() else {
                st.status = "that remote is no longer configured".into();
                return Flow::Continue;
            };
            return Flow::Return(Some(Outcome::NewRemote {
                host,
                provider,
                model,
                danger: m.danger,
            }));
        }
        return Flow::Return(Some(Outcome::NewSession {
            provider,
            model,
            danger: m.danger,
        }));
    }
    Flow::Continue
}

fn hit(r: Rect, col: u16, row: u16) -> bool {
    col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
}
fn hit_col(r: Rect, col: u16) -> bool {
    col >= r.x && col < r.x + r.width
}

/// Modal layout rects: (modal, type, host, provider/app, model, danger, launch,
/// cancel). Type is at y+2. In Agent mode with a remote configured, Host is at
/// y+3 and the rest shift down one; otherwise Host is zero-area. Model/danger
/// are zero-area in App mode.
fn modal_rects(
    area: Rect,
    atype: AgentType,
    has_hosts: bool,
) -> (Rect, Rect, Rect, Rect, Rect, Rect, Rect, Rect) {
    let agent_host = atype == AgentType::Agent && has_hosts;
    // Agent: Type/[Host]/Provider/Model/Danger + buttons + hint. App: Type/App + buttons.
    let height = match atype {
        AgentType::Agent => if agent_host { 13 } else { 12 },
        AgentType::App => 8,
    };
    let modal = centered(
        area,
        58.min(area.width.saturating_sub(2)),
        height.min(area.height.saturating_sub(2)),
    );
    let ix = modal.x + 2;
    let iw = modal.width.saturating_sub(4);
    let tr = Rect::new(ix, modal.y + 2, iw, 1);
    let zero = Rect::new(ix, modal.y + 2, 0, 0);
    match atype {
        AgentType::Agent => {
            // Base y for the Provider row: pushed down one when Host is present.
            let base = if agent_host { modal.y + 4 } else { modal.y + 3 };
            let hostr = if agent_host { Rect::new(ix, modal.y + 3, iw, 1) } else { zero };
            (
                modal,
                tr,
                hostr,
                Rect::new(ix, base, iw, 1),          // provider
                Rect::new(ix, base + 1, iw, 1),      // model
                Rect::new(ix, base + 2, iw, 1),      // danger
                Rect::new(ix, base + 4, 10, 1),      // launch
                Rect::new(ix + 12, base + 4, 10, 1), // cancel
            )
        }
        AgentType::App => (
            modal,
            tr,
            zero,                                    // host (unused)
            Rect::new(ix, modal.y + 3, iw, 1),       // app
            Rect::new(ix, modal.y + 4, 0, 0),        // model (unused)
            Rect::new(ix, modal.y + 4, 0, 0),        // danger (unused)
            Rect::new(ix, modal.y + 5, 10, 1),       // launch
            Rect::new(ix + 12, modal.y + 5, 10, 1),  // cancel
        ),
    }
}

/// Where an open pulldown draws and which slice of its items shows.
struct Pulldown {
    rect: Rect,     // the bordered box
    visible: usize, // item rows inside the borders
    offset: usize,  // index of the first item shown
}

fn pulldown(anchor: Rect, frame: Rect, n: usize, sel: usize, w_min: u16, w_max: u16) -> Pulldown {
    let top = anchor.y + 1; // box starts under its row
    let room = (frame.y + frame.height).saturating_sub(top); // rows left to the frame bottom
    let h = (n as u16 + 2).min(room); // never past the frame
    let visible = h.saturating_sub(2) as usize;
    let offset = (sel + 1).saturating_sub(visible.max(1)); // keep sel on screen
    Pulldown {
        rect: Rect::new(anchor.x, top, anchor.width.clamp(w_min, w_max), h),
        visible,
        offset,
    }
}

impl Pulldown {
    /// The item under a click at `row`, or None outside the item rows.
    fn item_at(&self, row: u16, n: usize) -> Option<usize> {
        let first = self.rect.y + 1;
        if row < first || row >= first + self.visible as u16 {
            return None;
        }
        let i = self.offset + (row - first) as usize;
        (i < n).then_some(i)
    }

    fn more_above(&self) -> bool {
        self.offset > 0
    }

    fn more_below(&self, n: usize) -> bool {
        self.offset + self.visible < n
    }
}

fn draw_modal(f: &mut ratatui::Frame, area: Rect, st: &State) {
    let Some(m) = st.modal.as_ref() else { return };
    let has_hosts = !st.remotes.is_empty();
    let (modal, tr, hostr, pr, mr, dr, lb, cb) = modal_rects(area, m.atype, has_hosts);
    f.render_widget(Clear, modal);
    f.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title("  New session  "),
        modal,
    );
    let fld = |label: &str, value: String, focused: bool| -> Line<'static> {
        Line::from(vec![
            Span::styled(format!("{label:<9} "), Style::default().fg(Color::Indexed(244))),
            Span::styled(
                value,
                if focused {
                    Style::default().fg(Color::White).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Gray)
                },
            ),
        ])
    };
    let btn = |label: &str, focused: bool| -> Paragraph<'static> {
        Paragraph::new(Span::styled(
            format!(" {label} "),
            if focused {
                Style::default().bg(Color::Cyan).fg(Color::Black).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Yellow)
            },
        ))
    };

    // Type row (always): Agent (AI providers) vs App (foreground non-AI tools).
    let typeval = match m.atype {
        AgentType::Agent => "[ Agent ]",
        AgentType::App => "[ App ]",
    };
    f.render_widget(
        Paragraph::new(fld("Type", typeval.to_string(), m.focus == MField::Type)),
        tr,
    );

    // Host row: only with Agent + at least one remote configured. 0 = this
    // machine, then one entry per remote.
    if m.atype == AgentType::Agent && has_hosts {
        let host = st.host_names().get(m.host_idx).cloned().unwrap_or_else(|| "local".to_string());
        f.render_widget(
            Paragraph::new(fld("Host", format!("[ {host} ]"), m.focus == MField::Host)),
            hostr,
        );
    }

    match m.atype {
        AgentType::Agent => {
            let prov = st.providers.get(m.provider_idx).cloned().unwrap_or_default();
            f.render_widget(
                Paragraph::new(fld("Provider", format!("[ {prov} ]"), m.focus == MField::Provider)),
                pr,
            );
            let has_models = !st.model_options().is_empty();
            let modelval = match (m.model.is_empty(), has_models) {
                (true, true) => match st.model_default() {
                    Some(d) => format!("[ default ({d}) ]"),
                    None => "[ default ]".to_string(),
                },
                (true, false) => "[ default ]".to_string(),
                (false, true) => format!("[ {} ]", m.model),
                (false, false) => format!("[ {}▏ ]", m.model),
            };
            f.render_widget(Paragraph::new(fld("Model", modelval, m.focus == MField::Model)), mr);
            f.render_widget(
                Paragraph::new(fld(
                    "Danger",
                    format!("[{}] skip approvals + sandbox", if m.danger { "x" } else { " " }),
                    m.focus == MField::Danger,
                )),
                dr,
            );
            // Per-provider model-picker hint, fed from the provider TOML's picker_hint.
            if let Some(hint) = st.provider_hints.get(&prov.to_lowercase()) {
                let hr = Rect::new(modal.x + 2, modal.y + 9, modal.width.saturating_sub(4), 2);
                f.render_widget(
                    Paragraph::new(hint.as_str())
                        .style(
                            Style::default()
                                .fg(Color::Indexed(244))
                                .add_modifier(Modifier::ITALIC),
                        )
                        .wrap(ratatui::widgets::Wrap { trim: true }),
                    hr,
                );
            }
        }
        AgentType::App => {
            let appval = if st.app_names.is_empty() {
                "[ none installed — build with --glint ]".to_string()
            } else {
                let name = st.app_names.get(m.app_idx).cloned().unwrap_or_default();
                format!("[ {name} ]")
            };
            f.render_widget(
                Paragraph::new(fld("App", appval, m.focus == MField::App)),
                pr,
            );
        }
    }

    f.render_widget(btn("Launch", m.focus == MField::Launch), lb);
    f.render_widget(btn("Cancel", m.focus == MField::Cancel), cb);

    // App pulldown (rendered above the App row).
    if m.add_open && !st.app_names.is_empty() {
        let n = st.app_names.len();
        let pd = pulldown(pr, area, n, m.add_sel, 12, 30);
        f.render_widget(Clear, pd.rect);
        let lines: Vec<Line> = st
            .app_names
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let sel = i == m.add_sel;
                Line::from(Span::styled(
                    format!(" {p} "),
                    if sel {
                        Style::default().bg(Color::Indexed(238)).fg(Color::White)
                    } else {
                        Style::default().fg(Color::Gray)
                    },
                ))
            })
            .collect();
        let mut block = Block::default().borders(Borders::ALL);
        if pd.more_above() {
            block = block.title(Line::from(" ▲ ").right_aligned());
        }
        if pd.more_below(n) {
            block = block.title_bottom(Line::from(" ▼ ").right_aligned());
        }
        f.render_widget(
            Paragraph::new(lines)
                .scroll((pd.offset as u16, 0))
                .block(block),
            pd.rect,
        );
    }

    // Host pulldown (local + each remote), rendered above the Host row.
    if m.hdd_open {
        let names = st.host_names();
        let n = names.len();
        let pd = pulldown(hostr, area, n, m.hdd_sel, 12, 30);
        f.render_widget(Clear, pd.rect);
        let lines: Vec<Line> = names
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let sel = i == m.hdd_sel;
                Line::from(Span::styled(
                    format!(" {p} "),
                    if sel {
                        Style::default().bg(Color::Indexed(238)).fg(Color::White)
                    } else {
                        Style::default().fg(Color::Gray)
                    },
                ))
            })
            .collect();
        let mut block = Block::default().borders(Borders::ALL);
        if pd.more_above() {
            block = block.title(Line::from(" ▲ ").right_aligned());
        }
        if pd.more_below(n) {
            block = block.title_bottom(Line::from(" ▼ ").right_aligned());
        }
        f.render_widget(
            Paragraph::new(lines)
                .scroll((pd.offset as u16, 0))
                .block(block),
            pd.rect,
        );
    }

    // Provider pulldown (rendered last so it sits above the model row).
    if m.dd_open {
        let n = st.providers.len();
        let pd = pulldown(pr, area, n, m.dd_sel, 12, 30);
        f.render_widget(Clear, pd.rect);
        let lines: Vec<Line> = st
            .providers
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let sel = i == m.dd_sel;
                Line::from(Span::styled(
                    format!(" {p} "),
                    if sel {
                        Style::default().bg(Color::Indexed(238)).fg(Color::White)
                    } else {
                        Style::default().fg(Color::Gray)
                    },
                ))
            })
            .collect();
        let mut block = Block::default().borders(Borders::ALL);
        if pd.more_above() {
            block = block.title(Line::from(" ▲ ").right_aligned());
        }
        if pd.more_below(n) {
            block = block.title_bottom(Line::from(" ▼ ").right_aligned());
        }
        f.render_widget(
            Paragraph::new(lines)
                .scroll((pd.offset as u16, 0))
                .block(block),
            pd.rect,
        );
    }

    // Model pulldown: row 0 = "default" (no --model), then the catalog list.
    if m.mdd_open {
        let opts = st.model_options();
        let n = opts.len() + 1; // row 0 is "default"
        let pd = pulldown(mr, area, n, m.mdd_sel, 20, 44);
        f.render_widget(Clear, pd.rect);
        let default_label = match st.model_default() {
            Some(d) => format!(" default ({d}) "),
            None => " default ".to_string(),
        };
        let mut lines: Vec<Line> = vec![Line::from(Span::styled(
            default_label,
            if m.mdd_sel == 0 {
                Style::default().bg(Color::Indexed(238)).fg(Color::White)
            } else {
                Style::default().fg(Color::Gray)
            },
        ))];
        for (i, (_, label)) in opts.iter().enumerate() {
            let sel = m.mdd_sel == i + 1;
            lines.push(Line::from(Span::styled(
                format!(" {label} "),
                if sel {
                    Style::default().bg(Color::Indexed(238)).fg(Color::White)
                } else {
                    Style::default().fg(Color::Gray)
                },
            )));
        }
        let mut block = Block::default().borders(Borders::ALL);
        if pd.more_above() {
            block = block.title(Line::from(" ▲ ").right_aligned());
        }
        if pd.more_below(n) {
            block = block.title_bottom(Line::from(" ▼ ").right_aligned());
        }
        f.render_widget(
            Paragraph::new(lines)
                .scroll((pd.offset as u16, 0))
                .block(block),
            pd.rect,
        );
    }
}

// ── build modal ──────────────────────────────────────────────────────────────

/// Layer checkboxes for the build modal — (label, size hint), the exact strings
/// and order the CLI picker (`BuildPickerState` in picker.rs) renders. Index i
/// maps to prefs fields [lume, native, rust, gpu, ffmpeg, glint].
const BUILD_LAYER_LABELS: [(&str, &str); 6] = [
    ("LUME search", "+35 MB"),
    (
        "C/C++ build toolchain — gcc/make + headers (build C / node-gyp, link Rust)",
        "+300 MB",
    ),
    (
        "Rust toolchain — rustup/cargo/rustc, system-wide (agents can cargo build; pairs with the C toolchain for linking)",
        "+900 MB",
    ),
    (
        "NVIDIA GPU support — CUDA runtime + cuDNN (then run with `n8 --gpu`)",
        "+3.6 GB",
    ),
    ("ffmpeg — static build", "+80 MB"),
    (
        "glint — terminal dashboard app (run from New → Type: App)",
        "+15 MB",
    ),
];

/// The two rebuild toggles — EPHEMERAL (this build only), never persisted.
const BUILD_REBUILD_LABELS: [&str; 2] = [
    "Update provider CLIs (--pull + bust cache)",
    "Full rebuild (--no-cache --pull)",
];

/// `b` / `Config ▸ Build image` modal: image layers, rebuild toggles, agent
/// CLIs, [ Start build ]. Mirrors the CLI picker's checkbox model
/// (`BuildPickerState::toggle_at`/`build_doc_lines` in picker.rs — copied, not
/// shared, to keep the two files' ownership disjoint). `s` persists build
/// defaults; `Esc`/`q`/click-outside close in place; ONLY `[ Start build ]`
/// leaves the TUI (Flow::Return(Outcome::Build)).
struct BuildModal {
    /// 6 persisted layers as (label, size hint, checked).
    checks: [(&'static str, &'static str, bool); 6],
    /// 2 ephemeral rebuild toggles as (label, checked).
    rebuilds: [(&'static str, bool); 2],
    /// All installable agent CLIs (name, checked) from
    /// `ProviderRegistry::installable_builtins()`.
    provs: Vec<(String, bool)>,
    /// Cursor over INTERACTIVE rows only (0..=start_row); blanks and headers
    /// are never selectable (no dead keypresses).
    sel: usize,
    /// Top visible document line — clamped every frame by the same math the
    /// click decode uses, so a click always lands on the row the user sees.
    /// Cell because draw() gets &State (the dispatch site borrows immutably).
    scroll: std::cell::Cell<usize>,
    /// Transient feedback footer line (load note at open, then key feedback).
    status: Option<String>,
    /// Test seam: None → `Config::save_build_prefs` (the real global config);
    /// Some(p) → `Config::save_build_prefs_to(p)`. Never set outside tests.
    save_path_override: Option<std::path::PathBuf>,
    // Cached draw geometry — the mouse handler maps clicks with exactly the
    // rects the last painted frame used (the tools picker caches the same).
    // Cells for the same borrow reason as `scroll`.
    last_modal: std::cell::Cell<Rect>,
    last_list: std::cell::Cell<Rect>,
    last_page_step: std::cell::Cell<usize>,
}

impl BuildModal {
    /// Seed from loaded build prefs + their load notes (+ all installable
    /// agent CLIs, checked per `initial.providers`).
    fn new(
        initial: &crate::config::BuildPrefs,
        info: &crate::config::BuildPrefsLoadInfo,
    ) -> Self {
        let checks = [
            (BUILD_LAYER_LABELS[0].0, BUILD_LAYER_LABELS[0].1, initial.lume),
            (BUILD_LAYER_LABELS[1].0, BUILD_LAYER_LABELS[1].1, initial.native),
            (BUILD_LAYER_LABELS[2].0, BUILD_LAYER_LABELS[2].1, initial.rust),
            (BUILD_LAYER_LABELS[3].0, BUILD_LAYER_LABELS[3].1, initial.gpu),
            (BUILD_LAYER_LABELS[4].0, BUILD_LAYER_LABELS[4].1, initial.ffmpeg),
            (BUILD_LAYER_LABELS[5].0, BUILD_LAYER_LABELS[5].1, initial.glint),
        ];
        let rebuilds = [
            (BUILD_REBUILD_LABELS[0], false),
            (BUILD_REBUILD_LABELS[1], false),
        ];
        // Load notes (info wins over nothing): a workspace-seed and a sanitize
        // conflict don't normally co-occur; the conflict note is the louder one.
        let status = if info.sanitized_opencode_conflict {
            Some("opencode + opencode2 conflict sanitized: kept opencode".to_string())
        } else if info.seeded_from_workspace {
            Some("seeded from workspace config — save or build to store globally".to_string())
        } else {
            None
        };
        Self {
            checks,
            rebuilds,
            provs: crate::provider_registry::ProviderRegistry::installable_builtins()
                .into_iter()
                .map(|(name, _)| {
                    let checked = initial.providers.iter().any(|p| p == &name);
                    (name, checked)
                })
                .collect(),
            sel: 0,
            scroll: std::cell::Cell::new(0),
            status,
            save_path_override: None,
            last_modal: std::cell::Cell::new(Rect::default()),
            last_list: std::cell::Cell::new(Rect::default()),
            last_page_step: std::cell::Cell::new(8),
        }
    }

    fn start_row(&self) -> usize {
        self.checks.len() + self.rebuilds.len() + self.provs.len()
    }

    fn has_any_provider(&self) -> bool {
        self.provs.iter().any(|(_, c)| *c)
    }

    /// The persisted prefs the modal currently shows (sanitize keeps the
    /// opencode↔opencode2 invariant even if the lists drift).
    fn prefs_snapshot(&self) -> crate::config::BuildPrefs {
        let mut prefs = crate::config::BuildPrefs {
            lume: self.checks[0].2,
            native: self.checks[1].2,
            rust: self.checks[2].2,
            gpu: self.checks[3].2,
            ffmpeg: self.checks[4].2,
            glint: self.checks[5].2,
            providers: self
                .provs
                .iter()
                .filter(|(_, c)| *c)
                .map(|(n, _)| n.clone())
                .collect(),
        };
        prefs.sanitize();
        prefs
    }

    /// The [ Start build ] payload: current prefs + the two ephemeral toggles.
    fn request(&self) -> crate::config::BuildRunRequest {
        crate::config::BuildRunRequest {
            prefs: self.prefs_snapshot(),
            update_providers: self.rebuilds[0].1,
            no_cache: self.rebuilds[1].1,
        }
    }

    /// Toggle interactive row `idx` (never the Start row). Same split as
    /// `BuildPickerState::toggle_at`; checking `opencode` unchecks `opencode2`
    /// and vice versa, with a note (they collide on `/usr/local/bin/opencode`).
    fn toggle_at(&mut self, idx: usize) {
        let n_layers = self.checks.len();
        let n_rebuilds = self.rebuilds.len();
        if idx < n_layers {
            self.checks[idx].2 = !self.checks[idx].2;
        } else if idx < n_layers + n_rebuilds {
            let r = idx - n_layers;
            self.rebuilds[r].1 = !self.rebuilds[r].1;
        } else if idx < self.start_row() {
            let j = idx - n_layers - n_rebuilds;
            let on = !self.provs[j].1;
            self.provs[j].1 = on;
            if on {
                let name = self.provs[j].0.clone();
                let other = match name.as_str() {
                    "opencode" => Some("opencode2"),
                    "opencode2" => Some("opencode"),
                    _ => None,
                };
                if let Some(other) = other {
                    if let Some(o) = self.provs.iter_mut().find(|(n, _)| *n == other) {
                        if o.1 {
                            o.1 = false;
                            self.status = Some(format!(
                                "opencode and opencode2 are mutually exclusive — kept {name}"
                            ));
                        }
                    }
                }
            }
        }
    }

    /// The modal body — one line per document row — plus the maps that make
    /// selection and click decoding a single source:
    /// - `line_to_sel`: the interactive row under each visual line
    ///   (None = spacer/header — navigation and clicks skip these);
    /// - `sel_to_line`: the visual line each interactive row renders on.
    /// Draw, scroll clamping and mouse hit-testing all read from here.
    fn doc(&self) -> (Vec<Line<'static>>, Vec<Option<usize>>, Vec<usize>) {
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut line_to_sel: Vec<Option<usize>> = Vec::new();
        let mut sel_to_line: Vec<usize> = Vec::with_capacity(self.start_row() + 1);

        for (i, (label, size, checked)) in self.checks.iter().enumerate() {
            let selected = self.sel == i;
            let boxs = if *checked { "[x]" } else { "[ ]" };
            let base = if selected {
                Style::default().bg(Color::Indexed(238)).fg(Color::White)
            } else if *checked {
                Style::default().fg(Color::White)
            } else {
                Style::default().fg(Color::Gray)
            };
            sel_to_line.push(lines.len());
            line_to_sel.push(Some(i));
            lines.push(Line::from(vec![
                Span::styled(format!(" {boxs}  "), base),
                Span::styled((*label).to_string(), base),
                Span::raw("  "),
                Span::styled((*size).to_string(), Style::default().fg(Color::Indexed(244))),
            ]));
        }

        lines.push(Line::from(""));
        line_to_sel.push(None);
        lines.push(Line::from(Span::styled(
            "  Rebuild options (this build only):",
            Style::default().fg(Color::Indexed(244)),
        )));
        line_to_sel.push(None);

        let rebuild_base = self.checks.len();
        for (r, (label, checked)) in self.rebuilds.iter().enumerate() {
            let idx = rebuild_base + r;
            let selected = self.sel == idx;
            let boxs = if *checked { "[x]" } else { "[ ]" };
            let base = if selected {
                Style::default().bg(Color::Indexed(238)).fg(Color::White)
            } else if *checked {
                Style::default().fg(Color::White)
            } else {
                Style::default().fg(Color::Gray)
            };
            sel_to_line.push(lines.len());
            line_to_sel.push(Some(idx));
            lines.push(Line::from(vec![
                Span::styled(format!(" {boxs}  "), base),
                Span::styled((*label).to_string(), base),
            ]));
        }

        lines.push(Line::from(""));
        line_to_sel.push(None);
        lines.push(Line::from(Span::styled(
            "  Agent CLIs to install (uncheck to skip):",
            Style::default().fg(Color::Indexed(244)),
        )));
        line_to_sel.push(None);

        let prov_base = self.checks.len() + self.rebuilds.len();
        for (j, (name, checked)) in self.provs.iter().enumerate() {
            let idx = prov_base + j;
            let selected = self.sel == idx;
            let boxs = if *checked { "[x]" } else { "[ ]" };
            let base = if selected {
                Style::default().bg(Color::Indexed(238)).fg(Color::White)
            } else if *checked {
                Style::default().fg(Color::White)
            } else {
                Style::default().fg(Color::Gray)
            };
            sel_to_line.push(lines.len());
            line_to_sel.push(Some(idx));
            let mut spans = vec![
                Span::styled(format!(" {boxs}  "), base),
                Span::styled(name.clone(), base),
            ];
            if name == "opencode2" {
                spans.push(Span::styled(
                    "  (opt-in 2.x; conflicts with opencode)",
                    Style::default().fg(Color::Indexed(244)),
                ));
            }
            lines.push(Line::from(spans));
        }

        lines.push(Line::from(""));
        line_to_sel.push(None);

        let start_row = self.start_row();
        let start_sel = self.sel == start_row;
        let start_style = if start_sel {
            Style::default().bg(Color::Green).fg(Color::Black).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)
        };
        sel_to_line.push(lines.len());
        line_to_sel.push(Some(start_row));
        lines.push(Line::from(Span::styled("  [ Start build ]  ", start_style)));

        (lines, line_to_sel, sel_to_line)
    }
}

/// What a key/mouse event asks the modal to do. `Start` means "persist prefs
/// and leave the TUI" — the only action here that exits the control room.
enum BuildAction {
    Continue,
    Close,
    Start,
}

/// Keep `scroll` so the document line `target` is inside
/// `[scroll, scroll + avail)` at any size, clamped to the end (bottom-full,
/// like clamp_tools_scroll); 0 when there's nothing to scroll or no room.
fn build_clamp_scroll(scroll: usize, target: usize, total: usize, avail: usize) -> usize {
    if avail == 0 || total == 0 {
        return 0;
    }
    let target = target.min(total - 1);
    if total <= avail {
        return 0;
    }
    if target < scroll {
        target
    } else if target >= scroll + avail {
        (target + 1 - avail).min(total - avail)
    } else {
        scroll
    }
}

/// In-modal keys. `Esc`/`q`/Ctrl+C CLOSE — the TUI keeps running; only
/// [ Start build ] (Enter on the Start row, or Ctrl+Enter anywhere) returns
/// BuildAction::Start. `b` in here is a plain swallow (the overlay branch sits
/// before the global key match, so it can never re-open itself).
fn build_on_key(b: &mut BuildModal, code: KeyCode, mods: KeyModifiers) -> BuildAction {
    if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
        return BuildAction::Close;
    }
    let last = b.start_row();
    match code {
        KeyCode::Esc | KeyCode::Char('q') => BuildAction::Close,
        KeyCode::Up | KeyCode::Char('k') => {
            b.sel = b.sel.saturating_sub(1);
            BuildAction::Continue
        }
        KeyCode::Down | KeyCode::Char('j') => {
            b.sel = (b.sel + 1).min(last);
            BuildAction::Continue
        }
        KeyCode::PageUp => {
            let step = b.last_page_step.get().max(1);
            b.sel = b.sel.saturating_sub(step);
            BuildAction::Continue
        }
        KeyCode::PageDown => {
            let step = b.last_page_step.get().max(1);
            b.sel = (b.sel + step).min(last);
            BuildAction::Continue
        }
        KeyCode::Home => {
            b.sel = 0;
            BuildAction::Continue
        }
        KeyCode::End => {
            b.sel = last;
            BuildAction::Continue
        }
        KeyCode::Char(' ') => {
            // Space toggles; on the [ Start build ] row it does nothing (that
            // row submits with Enter, per the brief) — never toggles nothing.
            if b.sel < last {
                b.toggle_at(b.sel);
            }
            BuildAction::Continue
        }
        KeyCode::Enter if mods.contains(KeyModifiers::CONTROL) => {
            if !b.has_any_provider() {
                b.status = Some("pick at least one agent CLI to install".to_string());
                BuildAction::Continue
            } else {
                BuildAction::Start
            }
        }
        KeyCode::Enter => {
            if b.sel == last {
                if !b.has_any_provider() {
                    b.status = Some("pick at least one agent CLI to install".to_string());
                    BuildAction::Continue
                } else {
                    BuildAction::Start
                }
            } else {
                BuildAction::Continue
            }
        }
        KeyCode::Char('s') => {
            if !b.has_any_provider() {
                b.status = Some("pick at least one agent CLI to install".to_string());
                return BuildAction::Continue;
            }
            let prefs = b.prefs_snapshot();
            let res = match &b.save_path_override {
                None => crate::config::Config::save_build_prefs(&prefs),
                Some(p) => crate::config::Config::save_build_prefs_to(p, &prefs),
            };
            b.status = Some(match res {
                Ok(()) => "saved build defaults".to_string(),
                Err(e) => format!("save failed: {e}"),
            });
            BuildAction::Continue
        }
        _ => BuildAction::Continue,
    }
}

/// In-modal mouse: wheel moves the interactive selection one notch clamped (no
/// wrap — same discipline as the New-session pulldowns); clicks decode through
/// `doc()` + the cached draw rects, so a scrolled click lands on the row the
/// user sees; a click outside the box closes the modal in place.
fn build_on_mouse(b: &mut BuildModal, m: event::MouseEvent) -> BuildAction {
    let last = b.start_row();
    let (col, row) = (m.column, m.row);
    match m.kind {
        MouseEventKind::ScrollUp => {
            b.sel = b.sel.saturating_sub(1);
            BuildAction::Continue
        }
        MouseEventKind::ScrollDown => {
            b.sel = (b.sel + 1).min(last);
            BuildAction::Continue
        }
        MouseEventKind::Down(MouseButton::Left) => {
            if !hit(b.last_modal.get(), col, row) {
                return BuildAction::Close;
            }
            let list = b.last_list.get();
            if list.height > 0
                && row >= list.y
                && row < list.y.saturating_add(list.height)
                && hit_col(list, col)
            {
                let (_, line_to_sel, _) = b.doc();
                let doc_idx = b.scroll.get() + (row - list.y) as usize;
                if let Some(Some(sel_idx)) = line_to_sel.get(doc_idx).copied() {
                    b.sel = sel_idx;
                    if sel_idx == last {
                        if !b.has_any_provider() {
                            b.status = Some("pick at least one agent CLI to install".to_string());
                            return BuildAction::Continue;
                        }
                        return BuildAction::Start;
                    }
                    b.toggle_at(sel_idx);
                }
            }
            BuildAction::Continue
        }
        _ => BuildAction::Continue,
    }
}

/// Open the build modal from the Control Room: seeds prefs from the workspace
/// (global-first, workspace as first-run seed — `load_build_prefs` semantics)
/// surface their load notes in the footer.
fn open_build_modal(st: &mut State) {
    // cwd_config is the workspace's .nemesis8.toml path; load_build_prefs takes
    // the workspace directory and joins the file name itself (Commit 1).
    let dir = st.cwd_config.parent().map(|p| p.to_path_buf());
    let (prefs, info) = crate::config::Config::load_build_prefs(dir.as_deref());
    st.build = Some(BuildModal::new(&prefs, &info));
}

/// Wire the key event into the open build modal, mapping BuildAction to state
/// changes + Flow. Start persists the prefs FIRST (via the test seam when one
/// is set) and only then leaves the TUI; a failed save keeps the modal open.
fn handle_build_key_input(st: &mut State, code: KeyCode, mods: KeyModifiers) -> Option<Flow> {
    let action = build_on_key(st.build.as_mut().unwrap(), code, mods);
    match action {
        BuildAction::Continue => Some(Flow::Continue),
        BuildAction::Close => {
            st.build = None;
            Some(Flow::Continue)
        }
        BuildAction::Start => {
            let b = st.build.as_mut().unwrap();
            let req = b.request();
            let save = match &b.save_path_override {
                None => crate::config::Config::save_build_prefs(&req.prefs),
                Some(p) => crate::config::Config::save_build_prefs_to(p, &req.prefs),
            };
            if let Err(e) = save {
                b.status = Some(format!("save failed: {e}"));
                return Some(Flow::Continue);
            }
            st.build = None;
            Some(Flow::Return(Some(Outcome::Build(req))))
        }
    }
}

/// Wire a mouse event into the open build modal (Start does the same
/// save-then-return dance as keys).
fn handle_build_mouse_input(st: &mut State, m: event::MouseEvent) -> Option<Flow> {
    let action = build_on_mouse(st.build.as_mut().unwrap(), m);
    match action {
        BuildAction::Continue => Some(Flow::Continue),
        BuildAction::Close => {
            st.build = None;
            Some(Flow::Continue)
        }
        BuildAction::Start => handle_build_key_input(st, KeyCode::Enter, KeyModifiers::CONTROL),
    }
}

/// Draw the build modal: bordered box (like ToolsModal) over a scrollable
/// document; ▲/▼ right-aligned border titles when clipped; footer shows the
/// transient status or the keys hint. Caches the painted rects for the mouse.
fn draw_build(f: &mut ratatui::Frame, area: Rect, st: &State) {
    let Some(b) = st.build.as_ref() else { return };
    let w = 84u16.min(area.width.saturating_sub(2));
    let h = 24u16.min(area.height.saturating_sub(2));
    let modal = centered(area, w, h);
    b.last_modal.set(modal);
    let inner = Rect::new(
        modal.x + 1,
        modal.y + 1,
        modal.width.saturating_sub(2),
        modal.height.saturating_sub(2),
    );
    let rows = Layout::vertical([
        Constraint::Length(1), // hint
        Constraint::Min(1),    // list
        Constraint::Length(1), // status
    ])
    .split(inner);

    let (lines, _line_to_sel, sel_to_line) = b.doc();
    let target = sel_to_line.get(b.sel).copied().unwrap_or(0);
    let avail = rows[1].height as usize;
    let scroll = build_clamp_scroll(b.scroll.get(), target, lines.len(), avail);
    b.scroll.set(scroll);
    b.last_page_step.set(avail.max(1));
    b.last_list.set(rows[1]);
    let more_above = scroll > 0;
    let more_below = scroll + avail < lines.len();

    f.render_widget(Clear, modal);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title("  Build — image layers & agent CLIs  ");
    if more_above {
        block = block.title(Line::from(" ▲ ").right_aligned());
    }
    if more_below {
        block = block.title_bottom(Line::from(" ▼ ").right_aligned());
    }
    f.render_widget(block, modal);

    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "space toggle · s save defaults · ⏎ start build · esc close",
            Style::default().fg(Color::Indexed(244)),
        ))),
        rows[0],
    );

    if avail > 0 && scroll < lines.len() {
        let end = (scroll + avail).min(lines.len());
        // No .wrap(): one document line must stay exactly one screen row or the
        // scroll/click mapping would drift apart.
        f.render_widget(
            Paragraph::new(lines[scroll..end].to_vec()).scroll((0, 0)),
            rows[1],
        );
    }

    let status = match b.status.as_deref() {
        Some(s) if !s.is_empty() => Line::from(Span::styled(s, Style::default().fg(Color::Yellow))),
        _ => Line::from(Span::styled(
            "rebuild options are per-build only (not saved) · ⏎ on [ Start build ] begins",
            Style::default().fg(Color::Indexed(244)),
        )),
    };
    f.render_widget(Paragraph::new(status), rows[2]);
}


// ── storage & auto-purge modal ───────────────────────────────────────────────

/// In-TUI Storage & Auto-Purge modal (`s` / Config ▸ Storage & cleanup / click
/// bottom disk badge). Shows live host-drive free space and container runtime
/// `df` reclaimable breakdown, lets the user configure `[cleanup]` thresholds
/// and persist them to `~/.nemesis8/config.toml`, and can trigger a cleanup pass
/// on demand (preserving `~/.nemesis8/home` so sessions remain resumable).
struct StorageModal {
    cfg: crate::config::CleanupConfig,
    saved: crate::config::CleanupConfig,
    /// Interactive row cursor:
    /// 0 = auto toggle
    /// 1 = min_free_gb threshold
    /// 2 = stopped_max_age_hours
    /// 3 = idle_max_age_hours
    /// 4 = prune_images toggle
    /// 5 = unused_image_max_age_hours
    /// 6 = prune_build_cache toggle
    /// 7 = [ Save settings ]
    /// 8 = [ Run cleanup now ]
    sel: usize,
    scroll: std::cell::Cell<usize>,
    status: Option<String>,
    /// Test seam: None → `Config::save_cleanup_config`; Some(p) →
    /// `Config::save_cleanup_config_to(p)`. Never set outside tests.
    save_path_override: Option<std::path::PathBuf>,
    last_modal: std::cell::Cell<Rect>,
    last_list: std::cell::Cell<Rect>,
    last_page_step: std::cell::Cell<usize>,
}

const STORAGE_ROW_SAVE: usize = 7;
const STORAGE_ROW_RUN: usize = 8;

impl StorageModal {
    fn new(initial: &crate::config::CleanupConfig) -> Self {
        Self {
            cfg: initial.clone(),
            saved: initial.clone(),
            sel: 0,
            scroll: std::cell::Cell::new(0),
            status: None,
            save_path_override: None,
            last_modal: std::cell::Cell::new(Rect::default()),
            last_list: std::cell::Cell::new(Rect::default()),
            last_page_step: std::cell::Cell::new(8),
        }
    }

    fn dirty(&self) -> bool {
        self.cfg != self.saved
    }

    fn adjust(&mut self, row: usize, delta: i64, big: bool) {
        let step_gb: i64 = if big { 25 } else { 5 };
        let step_h: i64 = if big { 24 } else { 6 };
        let step_long_h: i64 = if big { 24 } else { 12 };
        match row {
            0 => self.cfg.auto = !self.cfg.auto,
            1 => {
                let next = (self.cfg.min_free_gb as i64 + delta * step_gb).clamp(0, 2000) as u64;
                self.cfg.min_free_gb = next;
            }
            2 => {
                let next = (self.cfg.stopped_max_age_hours as i64 + delta * step_h).clamp(1, 720) as u64;
                self.cfg.stopped_max_age_hours = next;
            }
            3 => {
                let next = (self.cfg.idle_max_age_hours as i64 + delta * step_long_h).clamp(1, 720) as u64;
                self.cfg.idle_max_age_hours = next;
            }
            4 => self.cfg.prune_images = !self.cfg.prune_images,
            5 => {
                let next = (self.cfg.unused_image_max_age_hours as i64 + delta * step_long_h).clamp(0, 720) as u64;
                self.cfg.unused_image_max_age_hours = next;
            }
            6 => self.cfg.prune_build_cache = !self.cfg.prune_build_cache,
            _ => {}
        }
    }

    fn cleanup_options_now(&self) -> crate::cleanup::CleanupOptions {
        let mut opts = crate::cleanup::CleanupOptions::from_config(&self.cfg);
        opts.include_idle = true;
        opts
    }

    /// Build the rendered document lines plus interactive row maps (matching
    /// `BuildModal::doc` so scroll clamping and mouse clicks stay in exact sync).
    fn doc(
        &self,
        tele: Option<&crate::cleanup::DiskTelemetry>,
    ) -> (Vec<Line<'static>>, Vec<Option<usize>>, Vec<usize>) {
        use crate::cleanup::{DiskSeverity, format_bytes};

        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut line_to_sel: Vec<Option<usize>> = Vec::new();
        let mut sel_to_line: Vec<usize> = Vec::with_capacity(STORAGE_ROW_RUN + 1);

        let muted = Style::default().fg(Color::Indexed(244));
        let heading = Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD);

        // Live disk telemetry header + monitored drives.
        let backend = tele
            .map(|t| t.backend_label.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Container runtime");
        lines.push(Line::from(Span::styled(
            format!("  Live storage ({backend}):"),
            heading,
        )));
        line_to_sel.push(None);

        match tele {
            None => {
                lines.push(Line::from(Span::styled("    probing host drives & runtime df…", muted)));
                line_to_sel.push(None);
            }
            Some(t) => {
                if t.probes.is_empty() {
                    lines.push(Line::from(Span::styled("    no monitored drives reported", muted)));
                    line_to_sel.push(None);
                } else {
                    for p in &t.probes {
                        let sev = crate::cleanup::classify_disk_severity(
                            p.free_bytes,
                            self.cfg.min_free_gb,
                        );
                        let (badge, bstyle) = match sev {
                            DiskSeverity::Critical => (
                                format!(" [CRITICAL < {} GiB]", self.cfg.min_free_gb),
                                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                            ),
                            DiskSeverity::Warning => (
                                format!(" [LOW, min {} GiB]", self.cfg.min_free_gb),
                                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                            ),
                            DiskSeverity::Ok => (
                                " [OK]".to_string(),
                                Style::default().fg(Color::Green),
                            ),
                        };
                        lines.push(Line::from(vec![
                            Span::styled(format!("    {:<24} ", p.label), Style::default().fg(Color::White)),
                            Span::styled(
                                format!("{:.1} / {:.1} GiB free ({}% used)", p.free_gb(), p.total_gb(), p.used_pct()),
                                Style::default().fg(Color::Gray),
                            ),
                            Span::styled(badge, bstyle),
                        ]));
                        line_to_sel.push(None);
                    }
                }
                if let Some(ref df) = t.runtime_df {
                    lines.push(Line::from(vec![
                        Span::styled("    Runtime df: ", muted),
                        Span::styled(
                            format!(
                                "images {} ({} unused: {}), build cache {} ({} reclaimable), containers {}",
                                format_bytes(df.images_total_bytes),
                                df.unused_images_count,
                                format_bytes(df.images_reclaimable_bytes),
                                format_bytes(df.build_cache_total_bytes),
                                format_bytes(df.build_cache_reclaimable_bytes),
                                format_bytes(df.containers_total_bytes),
                            ),
                            Style::default().fg(Color::Gray),
                        ),
                    ]));
                    line_to_sel.push(None);
                }
            }
        }

        lines.push(Line::from(""));
        line_to_sel.push(None);
        lines.push(Line::from(Span::styled(
            "  Auto-purge & cleanup settings (~/.nemesis8/config.toml [cleanup]):",
            heading,
        )));
        line_to_sel.push(None);

        let row_style = |idx: usize, active: bool| {
            if self.sel == idx {
                Style::default().bg(Color::Indexed(238)).fg(Color::White)
            } else if active {
                Style::default().fg(Color::White)
            } else {
                Style::default().fg(Color::Gray)
            }
        };

        // Row 0: auto toggle
        let box0 = if self.cfg.auto { "[x]" } else { "[ ]" };
        sel_to_line.push(lines.len());
        line_to_sel.push(Some(0));
        lines.push(Line::from(vec![
            Span::styled(format!("  {box0}  "), row_style(0, self.cfg.auto)),
            Span::styled("Auto-purge when free space drops below threshold", row_style(0, self.cfg.auto)),
        ]));

        // Row 1: min_free_gb
        let thresh_val = if self.cfg.min_free_gb == 0 {
            "disabled (0 GiB)".to_string()
        } else {
            format!("{} GiB", self.cfg.min_free_gb)
        };
        sel_to_line.push(lines.len());
        line_to_sel.push(Some(1));
        lines.push(Line::from(vec![
            Span::styled("       Min free-space threshold:   ", row_style(1, true)),
            Span::styled(
                format!("< {thresh_val} >"),
                if self.sel == 1 {
                    Style::default().bg(Color::Indexed(238)).fg(Color::Yellow).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Yellow)
                },
            ),
        ]));

        // Row 2: stopped_max_age_hours
        sel_to_line.push(lines.len());
        line_to_sel.push(Some(2));
        lines.push(Line::from(vec![
            Span::styled("       Stopped container max age:  ", row_style(2, true)),
            Span::styled(
                format!("< {} h >", self.cfg.stopped_max_age_hours),
                if self.sel == 2 {
                    Style::default().bg(Color::Indexed(238)).fg(Color::Cyan).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Cyan)
                },
            ),
        ]));

        // Row 3: idle_max_age_hours
        sel_to_line.push(lines.len());
        line_to_sel.push(Some(3));
        lines.push(Line::from(vec![
            Span::styled("       Idle running max age:       ", row_style(3, true)),
            Span::styled(
                format!("< {} h >", self.cfg.idle_max_age_hours),
                if self.sel == 3 {
                    Style::default().bg(Color::Indexed(238)).fg(Color::Cyan).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Cyan)
                },
            ),
        ]));

        // Row 4: prune_images toggle
        let box4 = if self.cfg.prune_images { "[x]" } else { "[ ]" };
        sel_to_line.push(lines.len());
        line_to_sel.push(Some(4));
        lines.push(Line::from(vec![
            Span::styled(format!("  {box4}  "), row_style(4, self.cfg.prune_images)),
            Span::styled("Prune dangling & old unused images", row_style(4, self.cfg.prune_images)),
        ]));

        // Row 5: unused_image_max_age_hours
        let unused_val = if self.cfg.unused_image_max_age_hours == 0 {
            "dangling only (0 h)".to_string()
        } else {
            format!("{} h", self.cfg.unused_image_max_age_hours)
        };
        sel_to_line.push(lines.len());
        line_to_sel.push(Some(5));
        lines.push(Line::from(vec![
            Span::styled("       Unused image max age:       ", row_style(5, self.cfg.prune_images)),
            Span::styled(
                format!("< {unused_val} >"),
                if self.sel == 5 {
                    Style::default().bg(Color::Indexed(238)).fg(Color::Cyan).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Cyan)
                },
            ),
        ]));

        // Row 6: prune_build_cache toggle
        let box6 = if self.cfg.prune_build_cache { "[x]" } else { "[ ]" };
        sel_to_line.push(lines.len());
        line_to_sel.push(Some(6));
        lines.push(Line::from(vec![
            Span::styled(format!("  {box6}  "), row_style(6, self.cfg.prune_build_cache)),
            Span::styled("Prune unused build cache", row_style(6, self.cfg.prune_build_cache)),
        ]));

        lines.push(Line::from(""));
        line_to_sel.push(None);

        // Row 7: [ Save settings ]
        let save_label = if self.dirty() {
            "  [ Save settings * ]  "
        } else {
            "  [ Save settings ]  "
        };
        let save_style = if self.sel == STORAGE_ROW_SAVE {
            Style::default().bg(Color::Cyan).fg(Color::Black).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        };
        sel_to_line.push(lines.len());
        line_to_sel.push(Some(STORAGE_ROW_SAVE));
        lines.push(Line::from(Span::styled(save_label, save_style)));

        // Row 8: [ Run cleanup now ]
        let run_style = if self.sel == STORAGE_ROW_RUN {
            Style::default().bg(Color::Green).fg(Color::Black).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)
        };
        sel_to_line.push(lines.len());
        line_to_sel.push(Some(STORAGE_ROW_RUN));
        lines.push(Line::from(Span::styled("  [ Run cleanup now ]  ", run_style)));

        (lines, line_to_sel, sel_to_line)
    }
}

enum StorageAction {
    Continue,
    Close,
    Save,
    RunNow,
}

fn open_storage_modal(st: &mut State) {
    let ws = st.cwd_config.parent();
    let cfg = crate::config::Config::load_cleanup_config(ws);
    st.cleanup_config = cfg.clone();
    st.storage = Some(StorageModal::new(&cfg));
}

fn persist_storage_modal(st: &mut State) -> bool {
    let Some(m) = st.storage.as_mut() else {
        return false;
    };
    let cfg = m.cfg.clone();
    let res = match m.save_path_override.as_deref() {
        None => crate::config::Config::save_cleanup_config(&cfg),
        Some(p) => crate::config::Config::save_cleanup_config_to(p, &cfg),
    };
    match res {
        Ok(()) => {
            m.saved = cfg.clone();
            m.status = Some(format!(
                "saved [cleanup] to ~/.nemesis8/config.toml (auto={}, min={} GiB)",
                cfg.auto, cfg.min_free_gb
            ));
            st.cleanup_config = cfg;
            true
        }
        Err(e) => {
            m.status = Some(format!("could not save [cleanup]: {e}"));
            false
        }
    }
}

fn storage_on_key(m: &mut StorageModal, code: KeyCode, mods: KeyModifiers) -> StorageAction {
    if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
        return StorageAction::Close;
    }
    let big = mods.contains(KeyModifiers::SHIFT);
    match code {
        KeyCode::Esc | KeyCode::Char('q') => StorageAction::Close,
        KeyCode::Up => {
            m.sel = m.sel.saturating_sub(1);
            StorageAction::Continue
        }
        KeyCode::Down => {
            if m.sel < STORAGE_ROW_RUN {
                m.sel += 1;
            }
            StorageAction::Continue
        }
        KeyCode::Home => {
            m.sel = 0;
            StorageAction::Continue
        }
        KeyCode::End => {
            m.sel = STORAGE_ROW_RUN;
            StorageAction::Continue
        }
        KeyCode::Left | KeyCode::Char('-') => {
            m.adjust(m.sel, -1, big);
            StorageAction::Continue
        }
        KeyCode::Right | KeyCode::Char('+') | KeyCode::Char('=') => {
            m.adjust(m.sel, 1, big);
            StorageAction::Continue
        }
        KeyCode::PageUp => {
            m.adjust(m.sel, 1, true);
            StorageAction::Continue
        }
        KeyCode::PageDown => {
            m.adjust(m.sel, -1, true);
            StorageAction::Continue
        }
        KeyCode::Char('s') => StorageAction::Save,
        KeyCode::Char(' ') => {
            if m.sel == STORAGE_ROW_SAVE {
                StorageAction::Save
            } else if m.sel == STORAGE_ROW_RUN {
                StorageAction::RunNow
            } else {
                m.adjust(m.sel, 1, false);
                StorageAction::Continue
            }
        }
        KeyCode::Enter => {
            if m.sel == STORAGE_ROW_SAVE {
                StorageAction::Save
            } else if m.sel == STORAGE_ROW_RUN {
                StorageAction::RunNow
            } else {
                m.adjust(m.sel, 1, false);
                StorageAction::Continue
            }
        }
        _ => StorageAction::Continue,
    }
}

fn handle_storage_key_input(st: &mut State, code: KeyCode, mods: KeyModifiers) -> Option<Flow> {
    let action = {
        let Some(m) = st.storage.as_mut() else {
            return None;
        };
        storage_on_key(m, code, mods)
    };
    match action {
        StorageAction::Continue => Some(Flow::Continue),
        StorageAction::Close => {
            st.storage = None;
            Some(Flow::Continue)
        }
        StorageAction::Save => {
            persist_storage_modal(st);
            Some(Flow::Continue)
        }
        StorageAction::RunNow => {
            if st.storage.as_ref().is_some_and(StorageModal::dirty) {
                let _ = persist_storage_modal(st);
            }
            let opts = st
                .storage
                .as_ref()
                .map(StorageModal::cleanup_options_now)
                .unwrap_or_else(|| crate::cleanup::CleanupOptions::from_config(&st.cleanup_config));
            st.storage = None;
            Some(Flow::Return(Some(Outcome::Cleanup(opts))))
        }
    }
}

fn handle_storage_mouse_input(st: &mut State, m: event::MouseEvent) -> Option<Flow> {
    let (col, row) = (m.column, m.row);
    let action = {
        let Some(s) = st.storage.as_mut() else {
            return None;
        };
        let modal = s.last_modal.get();
        let list = s.last_list.get();
        match m.kind {
            MouseEventKind::ScrollDown => {
                if s.sel < STORAGE_ROW_RUN {
                    s.sel += 1;
                }
                StorageAction::Continue
            }
            MouseEventKind::ScrollUp => {
                s.sel = s.sel.saturating_sub(1);
                StorageAction::Continue
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if !hit(modal, col, row) {
                    StorageAction::Close
                } else if hit(list, col, row) {
                    let (_, line_to_sel, _) = s.doc(st.disk_telemetry.as_ref());
                    let doc_line = s.scroll.get() + (row - list.y) as usize;
                    match line_to_sel.get(doc_line).copied().flatten() {
                        Some(idx) if idx == STORAGE_ROW_SAVE => {
                            s.sel = idx;
                            StorageAction::Save
                        }
                        Some(idx) if idx == STORAGE_ROW_RUN => {
                            s.sel = idx;
                            StorageAction::RunNow
                        }
                        Some(idx) => {
                            s.sel = idx;
                            s.adjust(idx, 1, false);
                            StorageAction::Continue
                        }
                        None => StorageAction::Continue,
                    }
                } else {
                    StorageAction::Continue
                }
            }
            _ => StorageAction::Continue,
        }
    };
    match action {
        StorageAction::Continue => Some(Flow::Continue),
        StorageAction::Close => {
            st.storage = None;
            Some(Flow::Continue)
        }
        StorageAction::Save => {
            persist_storage_modal(st);
            Some(Flow::Continue)
        }
        StorageAction::RunNow => {
            if st.storage.as_ref().is_some_and(StorageModal::dirty) {
                let _ = persist_storage_modal(st);
            }
            let opts = st
                .storage
                .as_ref()
                .map(StorageModal::cleanup_options_now)
                .unwrap_or_else(|| crate::cleanup::CleanupOptions::from_config(&st.cleanup_config));
            st.storage = None;
            Some(Flow::Return(Some(Outcome::Cleanup(opts))))
        }
    }
}

fn draw_storage(f: &mut ratatui::Frame, area: Rect, st: &State) {
    let Some(s) = st.storage.as_ref() else {
        return;
    };
    let (lines, _, sel_to_line) = s.doc(st.disk_telemetry.as_ref());
    let total = lines.len();
    let modal_w = 78u16.min(area.width.saturating_sub(2)).max(24);
    let ideal_h = (total as u16) + 6;
    let modal_h = ideal_h.min(area.height.saturating_sub(2)).max(12);
    let modal = centered(area, modal_w, modal_h);
    s.last_modal.set(modal);

    f.render_widget(Clear, modal);
    let border_color = match st
        .disk_telemetry
        .as_ref()
        .map(|t| t.severity(s.cfg.min_free_gb))
    {
        Some(crate::cleanup::DiskSeverity::Critical) => Color::Red,
        Some(crate::cleanup::DiskSeverity::Warning) => Color::Yellow,
        _ => Color::Cyan,
    };
    f.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_color))
            .title("  Storage & Auto-Purge  "),
        modal,
    );

    let inner = Rect::new(
        modal.x + 2,
        modal.y + 1,
        modal.width.saturating_sub(4),
        modal.height.saturating_sub(2),
    );
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .split(inner);

    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "↑↓ select · ←→ / -+ adjust · Space toggle · s save · Esc close",
            Style::default().fg(Color::Indexed(244)),
        ))),
        rows[0],
    );

    let list_r = rows[1];
    s.last_list.set(list_r);
    let avail = list_r.height as usize;
    s.last_page_step.set(avail.saturating_sub(1).max(1));

    let target_line = sel_to_line.get(s.sel).copied().unwrap_or(0);
    let scroll = build_clamp_scroll(s.scroll.get(), target_line, total, avail);
    s.scroll.set(scroll);

    let end = (scroll + avail).min(total);
    let slice: Vec<Line<'static>> = lines[scroll..end].to_vec();
    f.render_widget(Paragraph::new(slice), list_r);

    let footer = match s.status.as_deref() {
        Some(msg) if !msg.is_empty() => {
            Line::from(Span::styled(msg, Style::default().fg(Color::Yellow)))
        }
        _ => Line::from(Span::styled(
            "Sessions in ~/.nemesis8/home are preserved (always resumable via `n8 resume`).",
            Style::default().fg(Color::Indexed(244)),
        )),
    };
    f.render_widget(Paragraph::new(footer), rows[2]);
}
// ── tools picker ─────────────────────────────────────────────────────────────

/// Short label for a `.nemesis8.toml` path: its workspace directory name.
fn workspace_label(config_path: &Path) -> String {
    let dir = config_path.parent().unwrap_or(config_path);
    dir.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| dir.to_string_lossy().into_owned())
}

/// Build the picker's row list: an always-on binary header, the image built-ins
/// (sorted), then any configured entries that aren't built-ins (URLs / host-only),
/// and finally any `.py` sitting in the volume's `mcp/` drawer that the image no
/// longer ships (`Stale` orphans — the ghost source), so all of it is visible
/// and removable. `installed` is the volume's `mcp/*.py` filenames.
fn build_tool_rows(
    avail: &[String],
    installed: &[String],
    enabled: &HashSet<String>,
) -> Vec<(String, ToolKind)> {
    let mut rows: Vec<(String, ToolKind)> = Vec::new();
    let registry = crate::mcp_registry::McpRegistry::load_host(&crate::paths::data_home());
    let mut reg_names: Vec<String> = registry.names().iter().map(|s| s.to_string()).collect();
    reg_names.sort();
    let reg_set: HashSet<&str> = reg_names.iter().map(String::as_str).collect();
    let is_always_on =
        |n: &str| registry.get(n).map_or(false, |d| d.server.enabled_by_default);
    // Always-on built-in binaries (enabled_by_default in mcp-servers/*.toml —
    // nuts-files, shivvr, ask, nemesis8) at the TOP, shown as [●]. Data-driven now,
    // so ALL of them appear here (not just nuts-files).
    for n in reg_names.iter().filter(|n| is_always_on(n)) {
        rows.push((n.clone(), ToolKind::Binary));
    }
    // Ferricula discovery's generated bridge tools: offered by identity NAME
    // (toggling adds/removes that name in mcp_tools; the launcher maps it to
    // the wrapper), rewritten at every launch — not orphans.
    let (generated, installed): (Vec<&String>, Vec<&String>) =
        installed.iter().partition(|f| volume_tool_is_generated(f));
    let mut discovered: Vec<String> = generated
        .iter()
        .map(|f| volume_tool_identity(f).unwrap_or_else(|| f.trim_end_matches(".py").to_string()))
        .collect();
    discovered.sort();
    discovered.dedup();
    for d in discovered {
        if !reg_set.contains(d.as_str()) {
            rows.push((d, ToolKind::Discovered));
        }
    }
    // Then the toggleable registry servers (blender, hyperia, launcher-added …)
    // — toggling adds/removes the NAME in mcp_tools.
    for n in reg_names.iter().filter(|n| !is_always_on(n)) {
        rows.push((n.clone(), ToolKind::Registry));
    }
    // Then the image .py built-ins (sorted).
    let mut builtins: Vec<String> = avail.to_vec();
    builtins.sort();
    builtins.dedup();
    let builtin_set: HashSet<&str> = builtins.iter().map(String::as_str).collect();
    for b in &builtins {
        rows.push((b.clone(), ToolKind::Builtin));
    }
    let mut extras: Vec<&String> = enabled
        .iter()
        .filter(|t| {
            t.as_str() != "nuts-files"
                && !builtin_set.contains(t.as_str())
                && !reg_set.contains(t.as_str())
        })
        .collect();
    extras.sort();
    let extra_set: HashSet<&str> = extras.iter().map(|s| s.as_str()).collect();
    for e in &extras {
        let kind = if e.starts_with("http://") || e.starts_with("https://") {
            ToolKind::Url
        } else {
            ToolKind::Extra
        };
        rows.push(((*e).clone(), kind));
    }
    // Volume orphans: present on disk, not shipped by the image, not already a
    // row. These are the junk-drawer stragglers that become ghost servers.
    let mut stale: Vec<&String> = installed
        .into_iter()
        .filter(|f| !builtin_set.contains(f.as_str()) && !extra_set.contains(f.as_str()))
        .collect();
    stale.sort();
    stale.dedup();
    for s in stale {
        rows.push((s.clone(), ToolKind::Stale));
    }
    rows
}

/// Was this volume tool written by Ferricula discovery (its first lines carry
/// the generated mark)?
fn volume_tool_is_generated(name: &str) -> bool {
    crate::ferricula::is_generated_file(&crate::paths::data_home().join("mcp").join(name))
}

/// The identity a generated volume tool belongs to (`steve` for
/// `ferricula-steve.py`), read from its header.
fn volume_tool_identity(name: &str) -> Option<String> {
    crate::ferricula::identity_of_generated(&crate::paths::data_home().join("mcp").join(name))
}

/// The volume's installed MCP tools — `~/.nemesis8/home/mcp/*.py` filenames.
/// Read straight off the host (the drawer is a bind-mounted host dir), so the
/// picker can show and delete orphans without spinning a container.
fn installed_volume_tools() -> Vec<String> {
    let dir = crate::paths::data_home().join("mcp");
    std::fs::read_dir(&dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|x| x == "py"))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Indices into `rows` matching the current substring filter (all when empty).
fn filter_tool_rows(t: &ToolsModal) -> Vec<usize> {
    if t.filter.is_empty() {
        return (0..t.rows.len()).collect();
    }
    let q = t.filter.to_lowercase();
    t.rows
        .iter()
        .enumerate()
        .filter(|(_, (n, _))| n.to_lowercase().contains(&q))
        .map(|(i, _)| i)
        .collect()
}

/// Open the tools picker editing `target`'s `.nemesis8.toml`.
fn open_tools_for(st: &mut State, target: PathBuf) {
    let target_label = workspace_label(&target);
    let enabled: HashSet<String> = crate::config::read_mcp_tools(&target).into_iter().collect();
    let disabled: HashSet<String> = crate::config::read_disabled_builtins(&target).into_iter().collect();
    let installed = installed_volume_tools();
    let rows = build_tool_rows(&st.avail_tools, &installed, &enabled);
    st.tools = Some(ToolsModal {
        target,
        target_label,
        original: enabled.clone(),
        disabled_original: disabled.clone(),
        disabled,
        rows,
        enabled,
        sel: 0,
        scroll: 0,
        filter: String::new(),
        filtering: false,
        status: String::new(),
        confirm_delete: None,
        confirm_close: false,
        adding: None,
        pending_secrets: Vec::new(),
        secret_input: None,
    });
}

/// Which `.nemesis8.toml` the picker edits: the highlighted session's workspace
/// when resuming (Sessions tab), otherwise the cwd (what a New session uses).
fn tools_target(st: &State, sessions: &[SessionInfo], sess_idx: &[usize]) -> PathBuf {
    if st.tab == 1 {
        if let Some(ws) = sess_idx
            .get(st.sel[1])
            .and_then(|&i| sessions.get(i))
            .and_then(|s| s.workspace.as_deref())
        {
            return Path::new(ws).join(".nemesis8.toml");
        }
    }
    st.cwd_config.clone()
}

/// Toggle the highlighted tool and persist the new set to the target config.
fn toggle_tool(st: &mut State) {
    let Some(t) = st.tools.as_mut() else { return };
    let filtered = filter_tool_rows(t);
    let Some(&ri) = filtered.get(t.sel) else { return };
    let (name, kind) = t.rows[ri].clone();
    // Stage only — do NOT write. Writing happens on Save (`s`) or the save-on-close
    // confirm, so navigating the picker never silently rewrites the config. (§3a)
    let on = if kind == ToolKind::Binary {
        // Always-on built-in: toggle its opt-OUT (config `disabled_builtins`).
        // "on" = NOT disabled, so flipping membership toggles it.
        if !t.disabled.remove(&name) {
            t.disabled.insert(name.clone());
        }
        !t.disabled.contains(&name)
    } else {
        if !t.enabled.remove(&name) {
            t.enabled.insert(name.clone());
        }
        t.enabled.contains(&name)
    };
    let verb = if on { "enabled" } else { "disabled" };
    // Built-in changes are baked into the agent IMAGE, so they need a rebuild to
    // reach running/new agents — surface that right where you toggle one.
    let build_hint = if kind == ToolKind::Binary { "  ·  n8 build to apply" } else { "" };
    let dirty = if t.enabled != t.original || t.disabled != t.disabled_original {
        "  •  unsaved (s to save)"
    } else {
        ""
    };
    t.status = format!("{verb} {name}{build_hint}{dirty}");
}

/// Write the staged selection to the target config. The ONLY place the picker
/// persists. Clears the dirty state by re-baselining `original`.
fn save_tools(st: &mut State) {
    let Some(t) = st.tools.as_mut() else { return };
    let mut list: Vec<String> = t.enabled.iter().cloned().collect();
    list.sort();
    let mut dis: Vec<String> = t.disabled.iter().cloned().collect();
    dis.sort();
    let res = crate::config::write_mcp_tools(&t.target, &list)
        .and_then(|()| crate::config::write_disabled_builtins(&t.target, &dis));
    match res {
        Ok(()) => {
            // Tools enabled by THIS save: staged into `enabled` but not yet in the
            // on-disk baseline. Capture the delta BEFORE re-baselining `original`
            // below, then prompt for any required secrets they need.
            let newly: Vec<String> = t
                .enabled
                .iter()
                .filter(|n| !t.original.contains(*n))
                .cloned()
                .collect();
            t.original = t.enabled.clone();
            t.disabled_original = t.disabled.clone();
            t.status = format!("saved → {}", t.target_label);
            queue_secret_prompts(t, &newly);
        }
        Err(e) => t.status = format!("save failed: {e}"),
    }
}

/// After a successful save, gather the REQUIRED secrets the newly-enabled tools
/// declare that aren't already provided (n8 keychain OR host env), dedup them,
/// and either open the hidden-input prompt (keychain usable) or leave a status
/// telling the user to set them another way (keychain unavailable). Only `.py`
/// tools carry a secret manifest; everything else yields an empty list.
fn queue_secret_prompts(t: &mut ToolsModal, newly: &[String]) {
    let mut names: Vec<String> = Vec::new();
    for tool in newly {
        for &s in crate::mcp_secrets::required_for(tool) {
            // Skip anything already queued, already in the keychain, or already
            // exported in the host env (the launcher forwards those verbatim).
            if names.iter().any(|x| x.as_str() == s) {
                continue;
            }
            let have =
                matches!(crate::secrets::get(s), Ok(Some(_))) || std::env::var(s).is_ok();
            if !have {
                names.push(s.to_string());
            }
        }
    }
    if names.is_empty() {
        return;
    }
    if !crate::secrets::available() {
        // No OS keychain here — don't prompt (nowhere to store it); tell the user
        // to supply the values via host env or the workspace `[env]` table.
        t.status = format!(
            "needs {}: {} — keychain unavailable, set via host env or [env]",
            names.len(),
            names.join(", ")
        );
        return;
    }
    t.pending_secrets = names;
    t.secret_input = Some(String::new());
    t.status = format!(
        "{} secret(s) to set · enter save · esc skip",
        t.pending_secrets.len()
    );
}

/// Drop the just-handled secret (front of the queue) and set up the next prompt,
/// leaving the sub-mode when the queue empties. `secret_input` is reset to an
/// empty buffer while a name remains, or `None` once done.
fn advance_secret_prompt(t: &mut ToolsModal) {
    if !t.pending_secrets.is_empty() {
        t.pending_secrets.remove(0);
    }
    t.secret_input = if t.pending_secrets.is_empty() {
        None
    } else {
        Some(String::new())
    };
}

/// Validate the add-server form, write the registry TOML to the container-mapped
/// user dir (`<data_home>/.nemesis8/mcp/<name>.toml`), enable it in the target
/// workspace, refresh the rows, and close the form. Errors stay in the form.
fn submit_add_server(st: &mut State) {
    let (name, url, token_env) = {
        let a = st.tools.as_ref().unwrap().adding.as_ref().unwrap();
        (
            a.name.trim().to_string(),
            a.url.trim().to_string(),
            a.token_env.trim().to_string(),
        )
    };
    let set_err = |st: &mut State, msg: String| {
        st.tools.as_mut().unwrap().adding.as_mut().unwrap().error = msg;
    };

    let name_ok = !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !name_ok {
        set_err(st, "name: non-empty, letters/digits/-/_ only".to_string());
        return;
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        set_err(st, "url must start with http:// or https://".to_string());
        return;
    }

    let mut toml = String::from("# Added via the n8 launcher (tools picker → a).\n[server]\n");
    toml.push_str(&format!("name = \"{name}\"\n"));
    toml.push_str(&format!("url = \"{url}\"\n"));
    toml.push_str("transport = \"auto\"\n");
    if !token_env.is_empty() {
        toml.push_str(&format!("bearer_token_env = \"{token_env}\"\n"));
    }

    let dir = crate::mcp_registry::host_user_mcp_dir(&crate::paths::data_home());
    if let Err(e) = std::fs::create_dir_all(&dir) {
        set_err(st, format!("mkdir failed: {e}"));
        return;
    }
    if let Err(e) = std::fs::write(dir.join(format!("{name}.toml")), toml) {
        set_err(st, format!("write failed: {e}"));
        return;
    }

    // Stage it as enabled (the server DEFINITION .toml was written above — that's a
    // global registry add, persisted now; enabling it in this workspace is staged
    // like every toggle and persists on Save). (§3a)
    let avail = st.avail_tools.clone();
    let installed = installed_volume_tools();
    let t = st.tools.as_mut().unwrap();
    t.enabled.insert(name.clone());
    t.rows = build_tool_rows(&avail, &installed, &t.enabled);
    t.adding = None;
    t.status = format!("added server {name}  •  unsaved (s to save)");
}

/// The currently-highlighted (name, kind), respecting the filter. None if empty.
fn current_tool(t: &ToolsModal) -> Option<(String, ToolKind)> {
    let filtered = filter_tool_rows(t);
    filtered.get(t.sel).map(|&ri| t.rows[ri].clone())
}

/// `d`: arm a delete confirmation for the highlighted tool (or, if already armed
/// for the same tool, perform the delete). Binary/URL rows have no file to
/// delete — toggling off (space) is how you drop those.
fn request_delete(st: &mut State) {
    // Decide under a short immutable borrow so we can re-borrow mutably below.
    enum Act {
        Reject(String),
        Arm(String, String),
        Delete,
    }
    let act = {
        let Some(t) = st.tools.as_ref() else { return };
        let Some((name, kind)) = current_tool(t) else { return };
        match kind {
            ToolKind::Binary => Act::Reject("nuts-files is built in — can't delete".to_string()),
            ToolKind::Url => {
                Act::Reject(format!("{name} is a URL — press space to unregister it"))
            }
            ToolKind::Registry => Act::Reject(format!(
                "{name} is a registry server — space to enable/disable (delete its TOML to remove)"
            )),
            ToolKind::Discovered => Act::Reject(format!(
                "{name} is a Ferricula identity n8 discovers at every launch — space to enable/disable it for this workspace; stop its container to remove it"
            )),
            _ if t.confirm_delete.as_deref() == Some(name.as_str()) => Act::Delete,
            _ => {
                let extra = if kind == ToolKind::Builtin {
                    " (image-shipped — reinstalls next launch)"
                } else {
                    ""
                };
                Act::Arm(
                    name.clone(),
                    format!("delete {name} from disk?{extra}  d again / esc to cancel"),
                )
            }
        }
    };
    match act {
        Act::Delete => delete_tool(st),
        Act::Reject(msg) => {
            if let Some(t) = st.tools.as_mut() {
                t.status = msg;
            }
        }
        Act::Arm(name, msg) => {
            if let Some(t) = st.tools.as_mut() {
                t.confirm_delete = Some(name);
                t.status = msg;
            }
        }
    }
}

/// Delete the highlighted tool's `.py` from the volume drawer, drop its
/// antigravity schema-cache dir, and unregister it from the target config.
/// This is the junk-drawer purge — the file is gone for all workspaces.
fn delete_tool(st: &mut State) {
    let avail = st.avail_tools.clone();
    let Some(t) = st.tools.as_mut() else { return };
    let Some((name, _)) = current_tool(t) else { return };
    let home = crate::paths::data_home();
    let mut removed = false;

    let file = home.join("mcp").join(&name);
    if file.is_file() {
        match std::fs::remove_file(&file) {
            Ok(()) => removed = true,
            Err(e) => {
                t.status = format!("delete failed: {e}");
                t.confirm_delete = None;
                return;
            }
        }
    }
    // Drop any provider's stale per-server schema-cache dir (the ghost surface),
    // keyed by server name = filename minus `.py`. Data-driven: each provider
    // declares its cache subdir via config_dir.cache_subdir (e.g. antigravity's
    // `.gemini/antigravity-cli/mcp/<server>/`) — no per-provider hard-coding.
    let stem = name.strip_suffix(".py").unwrap_or(&name);
    for def in crate::provider_registry::ProviderRegistry::load().all() {
        let cd = &def.provider.config_dir;
        if cd.cache_subdir.is_empty() {
            continue;
        }
        let cache = home.join(&cd.path).join(&cd.cache_subdir).join(stem);
        if cache.is_dir() {
            let _ = std::fs::remove_dir_all(&cache);
        }
    }
    // Unregister from the staged selection (the .py is already gone from disk —
    // that part is the confirmed destructive action). The config write is staged:
    // it persists on Save, like every other change. (§3a)
    t.enabled.remove(&name);

    t.status = if removed {
        format!("deleted {name} from disk")
    } else {
        format!("{name} had no file on disk — cleaned up")
    };
    t.confirm_delete = None;

    // Rebuild rows from the now-current volume + keep the cursor in range.
    let installed = installed_volume_tools();
    t.rows = build_tool_rows(&avail, &installed, &t.enabled);
    let n = filter_tool_rows(t).len();
    if t.sel >= n {
        t.sel = n.saturating_sub(1);
    }
}

/// Open the Config overlay in `mode`, resolving the active config's tools (which
/// ones still exist) and any stray configs that could shadow sessions.
fn open_config(st: &mut State, mode: ConfigMode) {
    let target = st.cwd_config.clone();
    let target_label = workspace_label(&target);
    let enabled = crate::config::read_mcp_tools(&target);
    let avail: HashSet<&str> = st.avail_tools.iter().map(String::as_str).collect();
    let registry = crate::mcp_registry::McpRegistry::load_host(&crate::paths::data_home());
    let reg: HashSet<String> = registry.names().iter().map(|s| s.to_string()).collect();
    let tools: Vec<(String, bool)> = enabled
        .iter()
        .map(|t| {
            let ok = t.starts_with("http://")
                || t.starts_with("https://")
                || crate::config::is_binary_server(t)
                || avail.contains(t.as_str())
                || reg.contains(t.as_str());
            (t.clone(), ok)
        })
        .collect();
    let cwd = target
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let strays = crate::config::scan_stray_configs(&cwd, Some(&target));
    st.config = Some(ConfigModal {
        mode,
        target,
        target_label,
        tools,
        strays,
        status: String::new(),
        done: false,
    });
}

/// Back a config up to `<path>.bak-<unixsecs>`. `move_it=true` RENAMES (used for
/// stray configs we want emptied so they stop leaking); `move_it=false` COPIES
/// (used for the reset target, so it's never momentarily missing — the original
/// stays in place until it's overwritten).
fn archive_config(path: &Path, move_it: bool) -> std::io::Result<PathBuf> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let bak = PathBuf::from(format!("{}.bak-{}", path.display(), ts));
    if move_it {
        std::fs::rename(path, &bak)?;
    } else {
        std::fs::copy(path, &bak)?;
    }
    Ok(bak)
}

/// Archive the target config (if present) and write a fresh scaffold. When
/// `reset_strays`, also archive every stray config found (the home-root leak…).
fn do_config_init(st: &mut State, reset_strays: bool) {
    let Some(m) = st.config.as_mut() else { return };
    let target = m.target.clone();
    let dir_name = target
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "project".to_string());
    let mut msgs: Vec<String> = Vec::new();

    // COPY the current config aside first (it stays in place), THEN overwrite it
    // — so a failure never leaves the workspace without a config (the bug that
    // wiped research/blender, leaving only .bak files).
    if target.is_file() {
        match archive_config(&target, false) {
            Ok(bak) => msgs.push(format!(
                "archived → {}",
                bak.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
            )),
            Err(e) => {
                m.status = format!("archive failed: {e}");
                return;
            }
        }
    }
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Seed the fresh template from the current effective selection (home ⊕ the
    // existing local, read before we overwrite) — init/reset starts from the
    // tools you're using, then you trim in the picker. Not a hardcoded list.
    let seed = target
        .parent()
        .map(|p| crate::config::Config::load_layered(p).mcp_tools)
        .unwrap_or_default();
    if let Err(e) = std::fs::write(&target, crate::config::Config::scaffold_template(&dir_name, &seed)) {
        m.status = format!("write failed: {e} (original preserved in .bak)");
        return;
    }
    msgs.push("wrote fresh template".to_string());

    if reset_strays {
        let strays = m.strays.clone();
        let mut n = 0;
        for stray in &strays {
            // MOVE strays aside so their path stops resolving (they're leaks).
            if archive_config(stray, true).is_ok() {
                n += 1;
            }
        }
        if n > 0 {
            msgs.push(format!("archived {n} stray config(s)"));
        }
    }

    m.status = msgs.join(" · ");
    m.done = true;
}

/// Render the Config overlay: a validation report, or an archive/reset confirm.
fn draw_config(f: &mut ratatui::Frame, area: Rect, st: &State) {
    let Some(m) = st.config.as_ref() else { return };
    let w = 72u16.min(area.width.saturating_sub(2));
    let h = 24u16.min(area.height.saturating_sub(2));
    let modal = centered(area, w, h);
    f.render_widget(Clear, modal);
    let title = match m.mode {
        ConfigMode::Validate => "Config · Validate",
        ConfigMode::Init => "Config · Init",
        ConfigMode::Reset => "Config · Archive & Reset",
    };
    f.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title(format!("  {title} · {}  ", m.target_label)),
        modal,
    );
    let inner = Rect::new(
        modal.x + 2,
        modal.y + 1,
        modal.width.saturating_sub(4),
        modal.height.saturating_sub(2),
    );
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled("config  ", Style::default().fg(Color::DarkGray)),
        Span::styled(m.target.display().to_string(), Style::default().fg(Color::White)),
    ]));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        format!("mcp_tools ({})", m.tools.len()),
        Style::default().fg(Color::Indexed(244)),
    )));
    for (name, ok) in &m.tools {
        let (mark, c) = if *ok { ("✓", Color::Green) } else { ("✗ missing", Color::Red) };
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {name:<28} "),
                Style::default().fg(if *ok { Color::Gray } else { Color::Red }),
            ),
            Span::styled(mark.to_string(), Style::default().fg(c)),
        ]));
    }
    lines.push(Line::from(""));
    if m.strays.is_empty() {
        lines.push(Line::from(Span::styled(
            "no stray configs found",
            Style::default().fg(Color::Green),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            format!("stray configs that can shadow sessions ({}):", m.strays.len()),
            Style::default().fg(Color::Yellow),
        )));
        for s in &m.strays {
            lines.push(Line::from(Span::styled(
                format!("  {}", s.display()),
                Style::default().fg(Color::Yellow),
            )));
        }
    }
    lines.push(Line::from(""));
    let footer = if m.done {
        Span::styled(m.status.clone(), Style::default().fg(Color::Green))
    } else {
        match m.mode {
            ConfigMode::Validate => Span::styled(
                "Doctor — effective config check. Tip: changed tools or disabled a built-in? run `n8 build` so agents pick it up.   esc/q close",
                Style::default().fg(Color::DarkGray),
            ),
            ConfigMode::Init => Span::styled(
                "archive this config + write a fresh template?   y / n",
                Style::default().fg(Color::White),
            ),
            ConfigMode::Reset => Span::styled(
                format!(
                    "archive this config + {} stray(s) and reset?   y / n",
                    m.strays.len()
                ),
                Style::default().fg(Color::White),
            ),
        }
    };
    lines.push(Line::from(footer));
    let max = inner.height as usize;
    if lines.len() > max {
        lines.truncate(max);
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// Render the tools-picker overlay: a scrollable checkbox list of MCP tools.
/// Tools picker geometry — (modal box, scrollable list area). Shared by the
/// renderer and the mouse handler so a click lands on the right row. Mirrors the
/// Layout::vertical([head=1, list=Min, status=1]) split inside the modal.
fn tools_modal_geom(area: Rect) -> (Rect, Rect) {
    let w = 66u16.min(area.width.saturating_sub(2));
    let h = 22u16.min(area.height.saturating_sub(2));
    let modal = centered(area, w, h);
    let list = Rect::new(
        modal.x + 2,
        modal.y + 2, // border(1) + head row(1)
        modal.width.saturating_sub(4),
        modal.height.saturating_sub(4), // minus border×2 + head + status
    );
    (modal, list)
}

/// Slide `t.scroll` the minimum needed to keep the selected row visible, then
/// clamp to `[0, n-list_h]` so the view never scrolls past the end. Called once
/// per frame before draw; both `draw_tools` and the mouse hit-test read `scroll`,
/// so a click lands on the row under the cursor and a toggle never reshuffles a
/// row that's already on screen. Clamping is what fixes the last tool jumping to
/// the top after a secret prompt: near the end the window fills up from the
/// bottom instead of parking the final row alone at the top.
fn clamp_tools_scroll(t: &mut ToolsModal, n: usize, list_h: usize) {
    if list_h == 0 {
        t.scroll = 0;
        return;
    }
    if t.sel < t.scroll {
        t.scroll = t.sel;
    } else if t.sel >= t.scroll + list_h {
        t.scroll = t.sel + 1 - list_h;
    }
    t.scroll = t.scroll.min(n.saturating_sub(list_h));
}

fn draw_tools(f: &mut ratatui::Frame, area: Rect, st: &State) {
    let Some(t) = st.tools.as_ref() else { return };
    let w = 66u16.min(area.width.saturating_sub(2));
    let h = 22u16.min(area.height.saturating_sub(2));
    let modal = centered(area, w, h);
    f.render_widget(Clear, modal);
    f.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title(format!("  Tools · {}  ", t.target_label)),
        modal,
    );
    let inner = Rect::new(
        modal.x + 2,
        modal.y + 1,
        modal.width.saturating_sub(4),
        modal.height.saturating_sub(2),
    );
    let rows = Layout::vertical([
        Constraint::Length(1), // filter / hint
        Constraint::Min(1),    // list
        Constraint::Length(1), // status
    ])
    .split(inner);

    // Add-server form takes over the body while open.
    if let Some(a) = t.adding.as_ref() {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "add socket MCP server · tab/↑↓ field · enter save · esc cancel",
                Style::default().fg(Color::DarkGray),
            ))),
            rows[0],
        );
        let fields = [
            ("name", &a.name),
            ("url", &a.url),
            ("token env (optional)", &a.token_env),
        ];
        let mut flines: Vec<Line> = Vec::new();
        for (i, (label, val)) in fields.iter().enumerate() {
            let active = a.field == i;
            let style = if active {
                Style::default().fg(Color::White)
            } else {
                Style::default().fg(Color::Gray)
            };
            let caret = if active { ">" } else { " " };
            let cursor = if active { "▏" } else { "" };
            flines.push(Line::from(vec![
                Span::styled(format!("{caret} {label:<20} "), style),
                Span::styled(format!("{val}{cursor}"), style),
            ]));
        }
        flines.push(Line::from(""));
        flines.push(Line::from(Span::styled(
            "token env: host var holding a Bearer token (e.g. HYPERIA_AGENT_TOKEN)",
            Style::default().fg(Color::DarkGray),
        )));
        if !a.error.is_empty() {
            flines.push(Line::from(Span::styled(
                a.error.clone(),
                Style::default().fg(Color::Red),
            )));
        }
        f.render_widget(Paragraph::new(flines), rows[1]);
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("new server → {}", t.target_label),
                Style::default().fg(Color::Indexed(244)),
            ))),
            rows[2],
        );
        return;
    }

    // Secret prompt takes over the body while collecting hidden input. The typed
    // value is NEVER shown — one `•` per char, plus a caret.
    if let Some(buf) = t.secret_input.as_ref() {
        let name = t.pending_secrets.first().map(String::as_str).unwrap_or("");
        let remaining = t.pending_secrets.len();
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "set required secret · value hidden · enter save · esc skip",
                Style::default().fg(Color::DarkGray),
            ))),
            rows[0],
        );
        let masked = "•".repeat(buf.chars().count());
        let plines = vec![
            Line::from(vec![
                Span::styled("secret  ", Style::default().fg(Color::Gray)),
                Span::styled(
                    name.to_string(),
                    Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("> ", Style::default().fg(Color::White)),
                Span::styled(format!("{masked}▏"), Style::default().fg(Color::White)),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                format!("{remaining} to set · Enter save · Esc skip"),
                Style::default().fg(Color::DarkGray),
            )),
        ];
        f.render_widget(Paragraph::new(plines), rows[1]);
        let status = if t.status.is_empty() {
            format!("storing secrets → {}", t.target_label)
        } else {
            t.status.clone()
        };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                status,
                Style::default().fg(Color::Indexed(244)),
            ))),
            rows[2],
        );
        return;
    }

    let head = if t.confirm_close {
        Span::styled(
            "Save changes before closing?   y save · n discard · esc keep editing",
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )
    } else if t.filtering || !t.filter.is_empty() {
        Span::styled(
            format!("filter: {}▏", t.filter),
            Style::default().fg(Color::White),
        )
    } else {
        Span::styled(
            "space toggle · s save · a add · d delete · / filter · esc close",
            Style::default().fg(Color::DarkGray),
        )
    };
    f.render_widget(Paragraph::new(Line::from(head)), rows[0]);

    let filtered = filter_tool_rows(t);
    let list_h = rows[1].height as usize;
    // Persistent scroll (maintained by clamp_tools_scroll before draw): keeps the
    // selection visible, never reshuffles a visible row on click/toggle, and fills
    // the last page from the bottom. Defensive clamp in case a frame renders before
    // the pre-draw sync. Must match the on_mouse() offset.
    let offset = t.scroll.min(filtered.len().saturating_sub(list_h));
    let mut lines: Vec<Line> = Vec::new();
    for (vis, &ri) in filtered.iter().enumerate().skip(offset).take(list_h) {
        let (name, kind) = &t.rows[ri];
        let checked = t.enabled.contains(name);
        let boxs = match kind {
            // Always-on built-in: filled ● when on, empty when opted out (disabled).
            ToolKind::Binary => if t.disabled.contains(name) { "[ ]" } else { "[●]" },
            ToolKind::Stale => "[!]",
            _ if checked => "[x]",
            _ => "[ ]",
        };
        let (tag, tagc) = match kind {
            ToolKind::Builtin => ("", Color::Gray),
            ToolKind::Registry => ("mcp", Color::Magenta),
            ToolKind::Url => ("url", Color::Cyan),
            ToolKind::Extra => ("host", Color::Yellow),
            ToolKind::Binary => ("built-in", Color::Green),
            ToolKind::Stale => ("stale", Color::Red),
            ToolKind::Discovered => ("ferricula", Color::Cyan),
        };
        let selected = vis == t.sel;
        let base = if selected {
            Style::default().bg(Color::Indexed(238)).fg(Color::White)
        } else if *kind == ToolKind::Stale {
            Style::default().fg(Color::Red)
        } else if checked || *kind == ToolKind::Binary {
            Style::default().fg(Color::White)
        } else {
            Style::default().fg(Color::Gray)
        };
        let mut spans = vec![
            Span::styled(format!(" {boxs} "), base),
            Span::styled(name.clone(), base),
        ];
        if !tag.is_empty() {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(format!("[{tag}]"), Style::default().fg(tagc)));
        }
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(lines), rows[1]);

    let stale = t.rows.iter().filter(|(_, k)| *k == ToolKind::Stale).count();
    let mut status_spans: Vec<Span> = Vec::new();
    if t.enabled != t.original || t.disabled != t.disabled_original {
        status_spans.push(Span::styled(
            "● unsaved  ",
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
    }
    status_spans.push(if !t.status.is_empty() {
        Span::styled(t.status.clone(), Style::default().fg(Color::Green))
    } else if stale > 0 {
        Span::styled(
            format!("{} enabled · {stale} stale (d to delete)", t.enabled.len()),
            Style::default().fg(Color::Red),
        )
    } else {
        Span::styled(
            format!(
                "{} enabled · {}/{} shown · space toggle · s save · a add · r reset",
                t.enabled.len(),
                filtered.len(),
                t.rows.len()
            ),
            Style::default().fg(Color::Indexed(244)),
        )
    });
    f.render_widget(Paragraph::new(Line::from(status_spans)), rows[2]);
}

// ── input ───────────────────────────────────────────────────────────────────

/// Kill or delete the named container via the runtime CLI, then ask for a refresh.
fn do_kill(st: &mut State, ctx: &Ctx, name: &str, delete: bool) {
    // An agent on another machine: ask its gateway (POST /agents/{id}/kill),
    // off-thread so the TUI never blocks on the network. Delete (container
    // removal) stays a local-only action — the gateway has no such route.
    if let Some(host) = st.host_of(name).cloned() {
        if delete {
            st.status = format!("{name} is on {} — delete is local-only; kill it there and let the exit menu remove it", host.name);
            return;
        }
        let url = format!("{}/agents/{}/kill", host.url.trim_end_matches('/'), name);
        let token = host.token.clone();
        std::thread::spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(8))
                .build();
            if let Ok(client) = client {
                let mut req = client.post(&url);
                if let Some(t) = token.as_deref() {
                    req = req.bearer_auth(t);
                }
                let _ = req.send();
            }
        });
        st.status = format!("kill {name} requested on {}", host.name);
        return;
    }
    let args = if delete {
        vec!["rm", "-f", name]
    } else {
        vec!["kill", name]
    };
    let ok = std::process::Command::new(&ctx.runtime)
        .args(&args)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    st.status = if ok {
        if delete {
            format!("deleted {name} — container removed")
        } else {
            format!("killed {name} — session preserved")
        }
    } else {
        if delete {
            format!("delete {name} failed")
        } else {
            format!("kill {name} failed")
        }
    };
    if let Some(tx) = ctx.refresh_request.as_ref() {
        let _ = tx.send(());
    }
}

/// Open the detail overlay for the current selection. `section` 0=Meta 2=Logs.
fn open_detail(
    st: &mut State,
    ctx: &Ctx,
    running: &[RunningAgent],
    run_idx: &[usize],
    section: u8,
) {
    let logs = if st.tab == 0 {
        run_idx
            .get(st.sel[0])
            .map(|&i| match running[i].host.as_deref() {
                Some(h) => vec![format!("(logs live on {h}; attach with ⏎/a to see the agent's terminal)")],
                None => fetch_logs(&ctx.runtime, &running[i].name),
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    st.detail = Some(Detail { section, logs, scroll: 0 });
}

#[allow(clippy::too_many_arguments)]
fn on_key(
    st: &mut State,
    code: KeyCode,
    mods: KeyModifiers,
    ctx: &Ctx,
    running: &[RunningAgent],
    run_idx: &[usize],
    sessions: &[SessionInfo],
    sess_idx: &[usize],
    last: usize,
) -> Option<Flow> {
    // No-config startup prompt swallows everything until answered.
    if st.needs_config_prompt {
        match code {
            KeyCode::Enter | KeyCode::Char('y') => {
                st.needs_config_prompt = false;
                open_tools_for(st, st.cwd_config.clone());
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') => {
                st.needs_config_prompt = false;
            }
            _ => {}
        }
        return Some(Flow::Continue);
    }
    // Double-confirm permanent session deletion modal swallows everything.
    if st.confirm_delete_session.is_some() {
        return handle_session_delete_key(st, code, mods);
    }
    // Delete-confirm modal swallows everything until answered
    if let Some(name) = st.confirm_delete.clone() {
        match code {
            KeyCode::Enter | KeyCode::Char('d') | KeyCode::Char('y') => {
                st.confirm_delete = None;
                do_kill(st, ctx, &name, true);
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') => st.confirm_delete = None,
            _ => {}
        }
        return Some(Flow::Continue);
    }
    // Kill-confirm modal swallows everything until answered (v3 §3.8).
    if let Some(name) = st.confirm_kill.clone() {
        match code {
            KeyCode::Enter | KeyCode::Char('k') => {
                st.confirm_kill = None;
                do_kill(st, ctx, &name, false);
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') => st.confirm_kill = None,
            _ => {}
        }
        return Some(Flow::Continue);
    }
    if let Some(action) = st.confirm_gateway {
        match code {
            KeyCode::Enter | KeyCode::Char('y') => {
                st.confirm_gateway = None;
                do_gateway_action(st, action);
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') => st.confirm_gateway = None,
            _ => {}
        }
        return Some(Flow::Continue);
    }

    // Build modal (b / Config ▸ Build image) swallows keys; Esc closes it in
    // place — the ONLY exit is [ Start build ]. Sits with the other overlays,
    // BEFORE the global match, so pressing 'b' in here can't re-open itself
    // (the same guard-order lesson the menu keys taught).
    if st.build.is_some() {
        return handle_build_key_input(st, code, mods);
    }
    if st.storage.is_some() {
        return handle_storage_key_input(st, code, mods);
    }
    // New-session modal swallows all keys until closed/launched.
    if st.modal.is_some() {
        let np = st.providers.len().max(1);
        let na = st.app_names.len().max(1);
        let nh = st.host_names().len().max(1); // local + remotes
        let has_hosts = !st.remotes.is_empty();
        let apps_empty = st.app_names.is_empty();
        let model_opts = st.model_options();
        let mut confirm = false;
        let mut close = false;
        {
            let m = st.modal.as_mut().unwrap();
            if m.add_open {
                match code {
                    KeyCode::Esc => m.add_open = false,
                    KeyCode::Up => m.add_sel = (m.add_sel + na - 1) % na,
                    KeyCode::Down => m.add_sel = (m.add_sel + 1) % na,
                    KeyCode::Enter => {
                        m.app_idx = m.add_sel;
                        m.add_open = false;
                    }
                    _ => {}
                }
                return Some(Flow::Continue);
            }
            if m.hdd_open {
                match code {
                    KeyCode::Esc => m.hdd_open = false,
                    KeyCode::Up => m.hdd_sel = (m.hdd_sel + nh - 1) % nh,
                    KeyCode::Down => m.hdd_sel = (m.hdd_sel + 1) % nh,
                    KeyCode::Enter => {
                        m.host_idx = m.hdd_sel;
                        m.hdd_open = false;
                        m.mdd_sel = 0;
                    }
                    _ => {}
                }
                return Some(Flow::Continue);
            }
            if m.dd_open {
                match code {
                    KeyCode::Esc => m.dd_open = false,
                    KeyCode::Up => m.dd_sel = (m.dd_sel + np - 1) % np,
                    KeyCode::Down => m.dd_sel = (m.dd_sel + 1) % np,
                    KeyCode::Enter => {
                        m.provider_idx = m.dd_sel;
                        m.dd_open = false;
                        m.mdd_sel = 0;
                    }
                    _ => {}
                }
                return Some(Flow::Continue);
            }
            if m.mdd_open {
                let rows = model_opts.len() + 1; // row 0 = "default"
                match code {
                    KeyCode::Esc => m.mdd_open = false,
                    KeyCode::Up => m.mdd_sel = (m.mdd_sel + rows - 1) % rows,
                    KeyCode::Down => m.mdd_sel = (m.mdd_sel + 1) % rows,
                    KeyCode::Enter => {
                        m.model = if m.mdd_sel == 0 {
                            String::new()
                        } else {
                            model_opts[m.mdd_sel - 1].0.clone()
                        };
                        m.mdd_open = false;
                    }
                    // Typing overrides: close the pulldown, go free-text.
                    KeyCode::Char(c) => {
                        m.mdd_open = false;
                        m.model.push(c);
                    }
                    KeyCode::Backspace => {
                        m.mdd_open = false;
                        m.model.pop();
                    }
                    _ => {}
                }
                return Some(Flow::Continue);
            }
            // Toggle Agent ⇄ App, keeping focus on the (always-valid) Type row.
            let toggle_type = |a: AgentType| match a {
                AgentType::Agent => AgentType::App,
                AgentType::App => AgentType::Agent,
            };
            match code {
                KeyCode::Esc => close = true,
                KeyCode::Tab | KeyCode::Down => m.focus = next_field(m.atype, m.focus, has_hosts),
                KeyCode::BackTab | KeyCode::Up => m.focus = prev_field(m.atype, m.focus, has_hosts),
                KeyCode::Left | KeyCode::Right => match m.focus {
                    MField::Type => m.atype = toggle_type(m.atype),
                    MField::Host => {
                        m.host_idx = if matches!(code, KeyCode::Left) {
                            (m.host_idx + nh - 1) % nh
                        } else {
                            (m.host_idx + 1) % nh
                        };
                        m.mdd_sel = 0;
                    }
                    MField::Provider => {
                        m.provider_idx = if matches!(code, KeyCode::Left) {
                            (m.provider_idx + np - 1) % np
                        } else {
                            (m.provider_idx + 1) % np
                        };
                        m.mdd_sel = 0;
                    }
                    MField::App => {
                        m.app_idx = if matches!(code, KeyCode::Left) {
                            (m.app_idx + na - 1) % na
                        } else {
                            (m.app_idx + 1) % na
                        };
                    }
                    MField::Danger => m.danger = !m.danger,
                    MField::Launch => m.focus = MField::Cancel,
                    MField::Cancel => m.focus = MField::Launch,
                    MField::Model => {}
                },
                KeyCode::Char(' ') if m.focus == MField::Type => m.atype = toggle_type(m.atype),
                KeyCode::Char(' ') if m.focus == MField::Danger => m.danger = !m.danger,
                KeyCode::Char(c) if m.focus == MField::Model => m.model.push(c),
                KeyCode::Backspace if m.focus == MField::Model => {
                    m.model.pop();
                }
                KeyCode::Enter => match m.focus {
                    MField::Type => m.atype = toggle_type(m.atype),
                    MField::Host => {
                        m.hdd_open = true;
                        m.hdd_sel = m.host_idx;
                    }
                    MField::Provider => {
                        m.dd_open = true;
                        m.dd_sel = m.provider_idx;
                    }
                    // App field: open the app pulldown (unless none are installed).
                    MField::App if !apps_empty => {
                        m.add_open = true;
                        m.add_sel = m.app_idx;
                    }
                    // Model field: a populated catalog opens the pulldown;
                    // no catalog → Enter launches like every other field.
                    MField::Model if !model_opts.is_empty() => {
                        m.mdd_open = true;
                        m.mdd_sel = model_opts
                            .iter()
                            .position(|(id, _)| *id == m.model)
                            .map(|p| p + 1)
                            .unwrap_or(0);
                    }
                    MField::Cancel => close = true,
                    _ => confirm = true,
                },
                _ => {}
            }
        }
        if confirm {
            return Some(confirm_modal(st));
        }
        if close {
            st.modal = None;
        }
        return Some(Flow::Continue);
    }

    // Config overlay swallows keys until closed. Confirm modes (Init/Reset) act
    // on y/Enter; everything closes on esc/q/n (or any key once the action ran).
    if st.config.is_some() {
        let awaiting = {
            let m = st.config.as_ref().unwrap();
            !m.done && m.mode != ConfigMode::Validate
        };
        match code {
            KeyCode::Char('y') | KeyCode::Enter if awaiting => {
                let reset = st.config.as_ref().unwrap().mode == ConfigMode::Reset;
                do_config_init(st, reset);
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') | KeyCode::Enter => {
                st.config = None;
            }
            _ => {}
        }
        return Some(Flow::Continue);
    }

    // Tools picker swallows keys until closed. Each toggle persists to the
    // target workspace's .nemesis8.toml immediately, so the change is in effect
    // the next time that workspace launches — New or Resume alike (Attach can't
    // change a live container, so the picker is never offered for it).
    if st.tools.is_some() {
        // Secret prompt swallows keys until the queue drains. Hidden input: a
        // printable char extends the buffer, Backspace trims it, Enter stores the
        // current secret and advances, Esc skips (leaves it unset) and advances.
        // The buffer is never rendered — only masked. (Runs after a Save that
        // newly enabled tools needing required secrets.)
        if st.tools.as_ref().unwrap().secret_input.is_some() {
            let t = st.tools.as_mut().unwrap();
            match code {
                KeyCode::Enter => {
                    let name = t.pending_secrets.first().cloned().unwrap_or_default();
                    let val = t.secret_input.take().unwrap_or_default();
                    match crate::secrets::set(&name, &val) {
                        Ok(()) => {
                            t.status = format!("stored {name} = {}", crate::secrets::mask(&val))
                        }
                        Err(e) => t.status = format!("store {name} failed: {e}"),
                    }
                    advance_secret_prompt(t);
                }
                KeyCode::Esc => {
                    let name = t.pending_secrets.first().cloned().unwrap_or_default();
                    t.secret_input = None;
                    t.status = format!("skipped {name}");
                    advance_secret_prompt(t);
                }
                KeyCode::Backspace => {
                    if let Some(buf) = t.secret_input.as_mut() {
                        buf.pop();
                    }
                }
                KeyCode::Char(c) => {
                    if let Some(buf) = t.secret_input.as_mut() {
                        buf.push(c);
                    }
                }
                _ => {}
            }
            return Some(Flow::Continue);
        }
        // Add-server form swallows keys until submitted/cancelled.
        if st.tools.as_ref().unwrap().adding.is_some() {
            match code {
                KeyCode::Esc => st.tools.as_mut().unwrap().adding = None,
                KeyCode::Tab | KeyCode::Down => {
                    let a = st.tools.as_mut().unwrap().adding.as_mut().unwrap();
                    a.field = (a.field + 1) % 3;
                }
                KeyCode::BackTab | KeyCode::Up => {
                    let a = st.tools.as_mut().unwrap().adding.as_mut().unwrap();
                    a.field = (a.field + 2) % 3;
                }
                KeyCode::Backspace => {
                    st.tools.as_mut().unwrap().adding.as_mut().unwrap().current_mut().pop();
                }
                KeyCode::Char(c) => {
                    st.tools.as_mut().unwrap().adding.as_mut().unwrap().current_mut().push(c);
                }
                KeyCode::Enter => submit_add_server(st),
                _ => {}
            }
            return Some(Flow::Continue);
        }
        if st.tools.as_ref().unwrap().filtering {
            let t = st.tools.as_mut().unwrap();
            match code {
                KeyCode::Esc => { t.filter.clear(); t.filtering = false; t.sel = 0; }
                KeyCode::Enter => t.filtering = false,
                KeyCode::Backspace => { t.filter.pop(); t.sel = 0; }
                KeyCode::Char(c) => { t.filter.push(c); t.sel = 0; }
                _ => {}
            }
            return Some(Flow::Continue);
        }
        // Save-on-close confirm takes priority over every other key.
        if st.tools.as_ref().unwrap().confirm_close {
            match code {
                KeyCode::Char('y') => {
                    save_tools(st);
                    // A save that newly enabled secret-needing tools opens the
                    // hidden-input prompt — stay open to collect them; otherwise
                    // close as usual.
                    let t = st.tools.as_mut().unwrap();
                    t.confirm_close = false;
                    if t.secret_input.is_none() {
                        st.tools = None;
                    }
                }
                KeyCode::Char('n') => st.tools = None, // discard unsaved changes
                KeyCode::Esc => st.tools.as_mut().unwrap().confirm_close = false, // keep editing
                _ => {}
            }
            return Some(Flow::Continue);
        }
        let n = filter_tool_rows(st.tools.as_ref().unwrap()).len();
        let last_row = n.saturating_sub(1);
        match code {
            // Esc: cancel an armed delete; else prompt-to-save if unsaved; else close.
            KeyCode::Esc => {
                let t = st.tools.as_mut().unwrap();
                if t.confirm_delete.take().is_some() {
                    t.status = "delete cancelled".to_string();
                } else if t.enabled != t.original || t.disabled != t.disabled_original {
                    t.confirm_close = true;
                } else {
                    st.tools = None;
                }
            }
            KeyCode::Char('q') => {
                let t = st.tools.as_mut().unwrap();
                if t.enabled != t.original || t.disabled != t.disabled_original {
                    t.confirm_close = true;
                } else {
                    st.tools = None;
                }
            }
            // s: write the staged selection to the config.
            KeyCode::Char('s') => save_tools(st),
            KeyCode::Char('/') => {
                let t = st.tools.as_mut().unwrap();
                t.confirm_delete = None;
                t.filtering = true;
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                st.tools.as_mut().unwrap().confirm_delete = None;
                toggle_tool(st);
            }
            // a: add a socket (HTTP/SSE) MCP server to the registry + enable it.
            KeyCode::Char('a') => {
                let t = st.tools.as_mut().unwrap();
                t.confirm_delete = None;
                t.adding = Some(AddServerInput::new());
            }
            // r: archive & reset this workspace's config — folded in from the old
            // Config menu. Closes the picker and opens the Archive & Reset flow.
            KeyCode::Char('r') => {
                st.tools = None;
                open_config(st, ConfigMode::Reset);
            }
            // d: delete the highlighted .py from the volume drawer (arms, then
            // confirms on a second d or y). The whole point of this picker.
            KeyCode::Char('d') => request_delete(st),
            KeyCode::Char('y') => {
                if st.tools.as_ref().unwrap().confirm_delete.is_some() {
                    delete_tool(st);
                }
            }
            KeyCode::Char('n') => {
                let t = st.tools.as_mut().unwrap();
                if t.confirm_delete.take().is_some() {
                    t.status = "delete cancelled".to_string();
                }
            }
            // Navigation clears any armed delete so y/d can't hit a moved row.
            KeyCode::Up => { let t = st.tools.as_mut().unwrap(); t.confirm_delete = None; t.sel = t.sel.saturating_sub(1); }
            KeyCode::Down => { let t = st.tools.as_mut().unwrap(); t.confirm_delete = None; if t.sel < last_row { t.sel += 1; } }
            KeyCode::PageUp => { let t = st.tools.as_mut().unwrap(); t.confirm_delete = None; t.sel = t.sel.saturating_sub(10); }
            KeyCode::PageDown => { let t = st.tools.as_mut().unwrap(); t.confirm_delete = None; t.sel = (t.sel + 10).min(last_row); }
            KeyCode::Home => { let t = st.tools.as_mut().unwrap(); t.confirm_delete = None; t.sel = 0; }
            KeyCode::End => { let t = st.tools.as_mut().unwrap(); t.confirm_delete = None; t.sel = last_row; }
            _ => {}
        }
        return Some(Flow::Continue);
    }

    // Help overlay swallows keys until closed.
    if st.help.is_some() {
        if matches!(code, KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter) {
            st.help = None;
        }
        return Some(Flow::Continue);
    }
    // Detail overlay: sections, log scrolling, and row actions (v3 §3.4).
    if st.detail.is_some() {
        match code {
            KeyCode::Esc => st.detail = None,
            KeyCode::Char('m') => {
                if let Some(d) = st.detail.as_mut() {
                    d.section = 0;
                }
            }
            KeyCode::Char('t') => {
                if let Some(d) = st.detail.as_mut() {
                    d.section = 1;
                }
            }
            KeyCode::Char('l') => {
                if let Some(d) = st.detail.as_mut() {
                    d.section = 2;
                }
            }
            KeyCode::Char('c') => {
                // Copy the selected session id to the system clipboard.
                let id = if st.tab == 1 {
                    sess_idx.get(st.sel[1]).and_then(|&i| sessions.get(i)).map(|s| s.id.clone())
                } else {
                    run_idx.get(st.sel[0]).and_then(|&i| running.get(i)).and_then(|r| r.session_id.clone())
                };
                st.status = match id {
                    Some(id) if copy_to_clipboard(&id) => format!("copied session id {id}"),
                    Some(_) => "clipboard unavailable".to_string(),
                    None => "no session id to copy".to_string(),
                };
            }
            KeyCode::Up => {
                if let Some(d) = st.detail.as_mut() {
                    d.scroll = (d.scroll + 1).min(d.logs.len());
                }
            }
            KeyCode::Down => {
                if let Some(d) = st.detail.as_mut() {
                    d.scroll = d.scroll.saturating_sub(1);
                }
            }
            KeyCode::PageUp => {
                if let Some(d) = st.detail.as_mut() {
                    d.scroll = (d.scroll + 10).min(d.logs.len());
                }
            }
            KeyCode::PageDown => {
                if let Some(d) = st.detail.as_mut() {
                    d.scroll = d.scroll.saturating_sub(10);
                }
            }
            KeyCode::End => {
                if let Some(d) = st.detail.as_mut() {
                    d.scroll = 0; // re-follow the tail
                }
            }
            KeyCode::Char('k') if st.tab == 0 => {
                if let Some(&i) = run_idx.get(st.sel[0]) {
                    if matches!(running[i].state, crate::theme::AgentUiState::ExitedOk | crate::theme::AgentUiState::ExitedErr) {
                        st.confirm_delete = Some(running[i].name.clone());
                    } else {
                        st.confirm_kill = Some(running[i].name.clone());
                    }
                }
            }
            KeyCode::Char('d') if st.tab == 0 => {
                if let Some(&i) = run_idx.get(st.sel[0]) {
                    st.confirm_delete = Some(running[i].name.clone());
                }
            }
            KeyCode::Char('d') if st.tab == 1 => {
                open_session_delete_confirm(st, sessions, sess_idx);
            }
            KeyCode::Char('a') | KeyCode::Enter => {
                return Some(activate(st, running, run_idx, sessions, sess_idx, false))
            }
            KeyCode::Char('.') => {
                return Some(activate(st, running, run_idx, sessions, sess_idx, true))
            }
            _ => {}
        }
        return Some(Flow::Continue);
    }

    // Menu navigation takes priority when a dropdown is open.
    if let Some(mi) = st.menu_open {
        let n = menu_items(st, mi).len();
        match code {
            // The key that opened the bar also closes it.
            KeyCode::Esc | KeyCode::F(10) | KeyCode::Char('m') => st.menu_open = None,
            KeyCode::Left => { st.menu_open = Some((mi + MENUS.len() - 1) % MENUS.len()); st.menu_sel = 0; }
            KeyCode::Right => { st.menu_open = Some((mi + 1) % MENUS.len()); st.menu_sel = 0; }
            KeyCode::Up => st.menu_sel = (st.menu_sel + n - 1) % n,
            KeyCode::Down => st.menu_sel = (st.menu_sel + 1) % n,
            KeyCode::Enter => return Some(menu_select(st, mi, st.menu_sel)),
            _ => {}
        }
        return Some(Flow::Continue);
    }

    // Filter editing.
    if st.filtering {
        match code {
            KeyCode::Esc => { st.filtering = false; st.query.clear(); st.sel[st.tab] = 0; }
            KeyCode::Enter => st.filtering = false,
            KeyCode::Backspace => { st.query.pop(); st.sel[st.tab] = 0; }
            KeyCode::Char(c) => { st.query.push(c); st.sel[st.tab] = 0; }
            KeyCode::Up | KeyCode::Down => {} // fallthrough below
            _ => return Some(Flow::Continue),
        }
        if !matches!(code, KeyCode::Up | KeyCode::Down) {
            return Some(Flow::Continue);
        }
    }

    // Alt+letter opens a menu.
    if mods.contains(KeyModifiers::ALT) {
        if let KeyCode::Char(c) = code {
            if let Some(i) = menu_for_hotkey(c) {
                st.menu_open = Some(i);
                st.menu_sel = 0;
                return Some(Flow::Continue);
            }
        }
    }

    match code {
        KeyCode::Char('q') | KeyCode::Esc => return Some(Flow::Return(None)),
        // m / F10 open the menu bar on Session; ←→ then walk the menus. Alt+S/C/T/H
        // (above) jump straight to one, but some terminals swallow Alt.
        KeyCode::Char('m') | KeyCode::F(10) => {
            st.menu_open = Some(0);
            st.menu_sel = 0;
        }
        KeyCode::Char('n') => st.open_modal(),
        KeyCode::Char('t') => {
            let tgt = tools_target(st, sessions, sess_idx);
            open_tools_for(st, tgt);
        }
        KeyCode::Char('b') => open_build_modal(st),
        KeyCode::Char('s') => open_storage_modal(st),
        KeyCode::Char('e') => return Some(Flow::Return(Some(Outcome::LogPane))),
        KeyCode::Char('/') => st.filtering = true,
        KeyCode::Tab | KeyCode::BackTab => st.tab = 1 - st.tab,
        KeyCode::Char('1') => st.tab = 0,
        KeyCode::Char('2') => st.tab = 1,
        // NOTE: vim j/k movement gave way to the lifecycle verbs (k = kill was
        // an explicit owner ask). Arrows / PgUp / Home remain for movement.
        KeyCode::Up => st.sel[st.tab] = st.sel[st.tab].saturating_sub(1),
        KeyCode::Down => { if st.sel[st.tab] < last { st.sel[st.tab] += 1; } }
        KeyCode::PageUp => st.sel[st.tab] = st.sel[st.tab].saturating_sub(10),
        KeyCode::PageDown => st.sel[st.tab] = (st.sel[st.tab] + 10).min(last),
        KeyCode::Home | KeyCode::Char('g') => st.sel[st.tab] = 0,
        KeyCode::End | KeyCode::Char('G') => st.sel[st.tab] = last,
        KeyCode::Char('k') if st.tab == 0 => {
            if let Some(&i) = run_idx.get(st.sel[0]) {
                if matches!(running[i].state, crate::theme::AgentUiState::ExitedOk | crate::theme::AgentUiState::ExitedErr) {
                    st.confirm_delete = Some(running[i].name.clone());
                } else {
                    st.confirm_kill = Some(running[i].name.clone());
                }
            }
        }
        KeyCode::Char('d') if st.tab == 0 => {
            if let Some(&i) = run_idx.get(st.sel[0]) {
                st.confirm_delete = Some(running[i].name.clone());
            }
        }
        KeyCode::Char('d') if st.tab == 1 => {
            open_session_delete_confirm(st, sessions, sess_idx);
        }
        KeyCode::Char('l') if st.tab == 0 => open_detail(st, ctx, running, run_idx, 2),
        KeyCode::Char('r') => {
            if let Some(tx) = ctx.refresh_request.as_ref() {
                let _ = tx.send(());
                st.status = "refreshing…".to_string();
            }
        }
        KeyCode::Char('a') => return Some(activate(st, running, run_idx, sessions, sess_idx, false)),
        KeyCode::Char('.') => return Some(activate(st, running, run_idx, sessions, sess_idx, true)),
        KeyCode::Enter => open_detail(st, ctx, running, run_idx, if st.tab == 0 { 2 } else { 0 }),
        _ => {}
    }
    Some(Flow::Continue)
}

/// Turn the highlighted row into an action. `current_dir` only affects resume.
fn activate(
    st: &State,
    running: &[RunningAgent],
    run_idx: &[usize],
    sessions: &[SessionInfo],
    sess_idx: &[usize],
    current_dir: bool,
) -> Flow {
    if st.tab == 0 {
        if let Some(&i) = run_idx.get(st.sel[0]) {
            let agent = running[i].name.clone();
            if let Some(host_name) = running[i].host.as_deref() {
                if let Some(host) = st.remotes.iter().find(|r| r.name == host_name).cloned() {
                    return Flow::Return(Some(Outcome::AttachRemote { host, agent }));
                }
            }
            return Flow::Return(Some(Outcome::Attach(agent)));
        }
    } else if let Some(&j) = sess_idx.get(st.sel[1]) {
        let session = sessions[j].clone();
        if let Some(host_name) = session.host.as_deref() {
            // A remote session resumes where it lives; `current_dir` (this
            // machine's cwd) has no meaning there.
            if let Some(host) = st.remotes.iter().find(|r| r.name == host_name).cloned() {
                return Flow::Return(Some(Outcome::ResumeRemote { host, session }));
            }
        }
        return Flow::Return(Some(Outcome::Resume {
            session,
            current_dir,
        }));
    }
    Flow::Continue
}

/// Handle a menu item selection.
fn menu_select(st: &mut State, menu: usize, item: usize) -> Flow {
    st.menu_open = None;
    match menu {
        0 => match item {
            // Session: New opens the modal (host is a pulldown inside it); Find.
            0 => st.open_modal(),
            1 => st.filtering = true,
            _ => {}
        },
        1 => match item {
            // Config: Edit tools / Build image / Start-Stop gateway / Init config
            0 => open_tools_for(st, st.cwd_config.clone()), // Edit tools (cwd)
            1 => {
                // Build image → the in-TUI build modal (no TUI exit).
                open_build_modal(st);
            }
            2 => {
                st.confirm_gateway = Some(if gateway_running(st) {
                    GatewayConfirm::Stop
                } else {
                    GatewayConfirm::Start
                })
            }
            4 => open_storage_modal(st),
            3 => open_config(st, ConfigMode::Init),
            _ => {}
        },
        2 => match item {
            // Troubleshoot: Doctor (validate) / wipe image / refresh gateway.
            // The wipe runs the embedded fix script (confirms, default no).
            0 => open_config(st, ConfigMode::Validate), // Doctor
            1 => return Flow::Return(Some(Outcome::Troubleshoot("image".into()))),
            2 => refresh_gateway_status(st),
            _ => {}
        },
        3 => st.help = Some(if item == 0 { 1 } else { 2 }), // Help: Keys / About
        _ => {}
    }
    Flow::Continue
}

/// Re-check the gateway daemon and cache the status string for the top-bar badge.
fn refresh_gateway_status(st: &mut State) {
    st.gateway_status = crate::daemon::status_line(st.gateway_port);
}

fn do_gateway_action(st: &mut State, action: GatewayConfirm) {
    match action {
        GatewayConfirm::Start => match crate::daemon::spawn_background(st.gateway_port) {
            Ok(pid) => {
                st.status = format!(
                    "gateway starting (pid {pid}, :{}) — Troubleshoot ▸ Refresh gateway status to confirm",
                    st.gateway_port
                );
                st.gateway_status = format!("starting (pid {pid}, :{})", st.gateway_port);
            }
            Err(e) => st.status = format!("gateway start failed: {e}"),
        },
        GatewayConfirm::Stop => {
            use crate::daemon::StopOutcome;
            match crate::daemon::stop(st.gateway_port) {
                Ok(StopOutcome::Stopped { pid, recorded: true }) => {
                    st.status = format!("gateway stopped (pid {pid})")
                }
                Ok(StopOutcome::Stopped { pid, recorded: false }) => {
                    st.status = format!("gateway stopped (pid {pid}, was a foreground `n8 serve`)")
                }
                Ok(StopOutcome::NotRunning) => st.status = "gateway not running".to_string(),
                Ok(StopOutcome::ForeignListener { pid, name }) => {
                    st.status = format!(
                        ":{} is held by pid {pid} ({name}), not an n8 gateway — left alone",
                        st.gateway_port
                    )
                }
                Ok(StopOutcome::RecordedElsewhere { pid, ports }) => {
                    st.status = format!(
                        "nothing on :{}; the recorded gateway (pid {pid}) serves {} — left alone",
                        st.gateway_port,
                        ports.iter().map(|p| format!(":{p}")).collect::<Vec<_>>().join(" ")
                    )
                }
                Err(e) => st.status = format!("gateway stop failed: {e}"),
            }
            refresh_gateway_status(st);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn on_mouse(
    st: &mut State,
    m: event::MouseEvent,
    area: Rect,
    bar_r: Rect,
    tabs_r: Rect,
    table_r: Rect,
    ctx: &Ctx,
    running: &[RunningAgent],
    run_idx: &[usize],
    last: usize,
) -> Option<Flow> {
    let (col, row) = (m.column, m.row);
    // Build modal grabs the mouse like the other overlays: wheel moves the
    // selection, clicks decode through the same geometry draw painted, and a
    // click outside the box closes it in place (the TUI keeps running).
    if st.build.is_some() {
        return handle_build_mouse_input(st, m);
    }
    if st.storage.is_some() {
        return handle_storage_mouse_input(st, m);
    }
    // Tools picker: click a row to toggle it, wheel to scroll, click-outside to
    // close. The add-server form is keyboard-only, so swallow clicks there.
    if st.tools.is_some() {
        // The add-server form and the secret prompt are keyboard-only — swallow
        // clicks so a click-outside can't close the modal mid-entry.
        if st.tools.as_ref().unwrap().adding.is_some()
            || st.tools.as_ref().unwrap().secret_input.is_some()
        {
            return Some(Flow::Continue);
        }
        let (modal, list) = tools_modal_geom(area);
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if !hit(modal, col, row) {
                    // Click outside closes — but prompt first if there are unsaved changes.
                    let t = st.tools.as_mut().unwrap();
                    if t.enabled != t.original || t.disabled != t.disabled_original {
                        t.confirm_close = true;
                    } else {
                        st.tools = None;
                    }
                    return Some(Flow::Continue);
                }
                // Map a click in the list area to the row that was rendered there
                // (same scroll offset draw_tools uses), then toggle it.
                let target = {
                    let t = st.tools.as_ref().unwrap();
                    if row >= list.y
                        && row < list.y.saturating_add(list.height)
                        && hit_col(list, col)
                    {
                        let list_h = list.height as usize;
                        // Same persistent offset draw_tools uses, so a click lands on
                        // the row actually under the cursor (and doesn't reshuffle).
                        let filtered = filter_tool_rows(t);
                        let offset = t.scroll.min(filtered.len().saturating_sub(list_h));
                        let vis = (row - list.y) as usize;
                        filtered.get(offset + vis).map(|_| offset + vis)
                    } else {
                        None
                    }
                };
                if let Some(sel) = target {
                    let t = st.tools.as_mut().unwrap();
                    t.sel = sel;
                    t.confirm_delete = None;
                    toggle_tool(st);
                }
            }
            MouseEventKind::ScrollDown => {
                let t = st.tools.as_mut().unwrap();
                let n = filter_tool_rows(t).len();
                if t.sel + 1 < n {
                    t.sel += 1;
                }
            }
            MouseEventKind::ScrollUp => {
                let t = st.tools.as_mut().unwrap();
                t.sel = t.sel.saturating_sub(1);
            }
            _ => {}
        }
        return Some(Flow::Continue);
    }
    // No-config startup prompt grabs the mouse first. Only explicit Yes/No
    // button clicks dismiss it — never click-outside (`!hit(fr, ..)`), because
    // this prompt opens unsolicited at startup and clicking anywhere in the
    // pane (including to focus the pane in terminals without CSI ? 1004 h focus
    // reporting) would otherwise silently answer "No" and make it vanish.
    if st.needs_config_prompt {
        if let MouseEventKind::Down(MouseButton::Left) = m.kind {
            let (_fr, yb, nb) = confirm_rects(area);
            if hit(yb, col, row) {
                st.needs_config_prompt = false;
                open_tools_for(st, st.cwd_config.clone());
            } else if hit(nb, col, row) {
                st.needs_config_prompt = false;
            }
        }
        return Some(Flow::Continue);
    }
    // Double-confirm permanent session deletion modal grabs the mouse first.
    if st.confirm_delete_session.is_some() {
        return handle_session_delete_mouse(st, m, area);
    }
    // Delete-confirm modal grabs the mouse first.
    if let Some(name) = st.confirm_delete.clone() {
        if let MouseEventKind::Down(MouseButton::Left) = m.kind {
            let (fr, kb, cb) = confirm_rects(area);
            if hit(kb, col, row) {
                st.confirm_delete = None;
                do_kill(st, ctx, &name, true);
            } else if hit(cb, col, row) || !hit(fr, col, row) {
                st.confirm_delete = None;
            }
        }
        return Some(Flow::Continue);
    }
    // Kill-confirm modal grabs the mouse first.
    if let Some(name) = st.confirm_kill.clone() {
        if let MouseEventKind::Down(MouseButton::Left) = m.kind {
            let (fr, kb, cb) = confirm_rects(area);
            if hit(kb, col, row) {
                st.confirm_kill = None;
                do_kill(st, ctx, &name, false);
            } else if hit(cb, col, row) || !hit(fr, col, row) {
                st.confirm_kill = None;
            }
        }
        return Some(Flow::Continue);
    }
    if let Some(action) = st.confirm_gateway {
        if let MouseEventKind::Down(MouseButton::Left) = m.kind {
            let (fr, kb, cb) = confirm_rects(area);
            if hit(kb, col, row) {
                st.confirm_gateway = None;
                do_gateway_action(st, action);
            } else if hit(cb, col, row) || !hit(fr, col, row) {
                st.confirm_gateway = None;
            }
        }
        return Some(Flow::Continue);
    }
    // Modal grabs the mouse first.
    if st.modal.is_some() {
        // Wheel inside the modal: one item per notch over the open list,
        // clamped, no wrap. No list open -> swallowed. Never falls through to
        // the table's wheel-scroll at the bottom of on_mouse.
        if matches!(m.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) {
            let down = matches!(m.kind, MouseEventKind::ScrollDown);
            // Lengths before st.modal.as_mut(): host_names() and model_options()
            // are &self methods and would fight the &mut borrow (E0502).
            let n_add = st.app_names.len();
            let n_host = st.host_names().len();
            let n_prov = st.providers.len();
            let n_model = st.model_options().len() + 1;
            let mv = |sel: usize, n: usize| {
                let n = n.max(1);
                if down {
                    (sel + 1).min(n - 1)
                } else {
                    sel.saturating_sub(1)
                }
            };
            if let Some(mm) = st.modal.as_mut() {
                if mm.add_open {
                    mm.add_sel = mv(mm.add_sel, n_add);
                } else if mm.hdd_open {
                    mm.hdd_sel = mv(mm.hdd_sel, n_host);
                } else if mm.dd_open {
                    mm.dd_sel = mv(mm.dd_sel, n_prov);
                } else if mm.mdd_open {
                    mm.mdd_sel = mv(mm.mdd_sel, n_model);
                }
            }
            return Some(Flow::Continue);
        }

        if let MouseEventKind::Down(MouseButton::Left) = m.kind {
            let atype = st.modal.as_ref().map(|x| x.atype).unwrap_or(AgentType::Agent);
            let has_hosts = !st.remotes.is_empty();
            let (modal, tr, hostr, pr, mr, dr, lb, cb) = modal_rects(area, atype, has_hosts);
            let dd_open = st.modal.as_ref().map(|x| x.dd_open).unwrap_or(false);
            let mdd_open = st.modal.as_ref().map(|x| x.mdd_open).unwrap_or(false);
            let add_open = st.modal.as_ref().map(|x| x.add_open).unwrap_or(false);
            let hdd_open = st.modal.as_ref().map(|x| x.hdd_open).unwrap_or(false);
            let model_opts = st.model_options();
            if hdd_open {
                // Host pulldown — same Pulldown geometry draw_modal used, so a
                // click always maps to the row on screen.
                let names = st.host_names();
                let n = names.len();
                let hdd_sel = st.modal.as_ref().map(|x| x.hdd_sel).unwrap_or(0);
                let pd = pulldown(hostr, area, n, hdd_sel, 12, 30);
                match pd.item_at(row, n).filter(|_| hit(pd.rect, col, row)) {
                    Some(i) => {
                        if let Some(mm) = st.modal.as_mut() {
                            mm.host_idx = i;
                            mm.hdd_open = false;
                            mm.mdd_sel = 0;
                        }
                    }
                    None => {
                        if let Some(mm) = st.modal.as_mut() {
                            mm.hdd_open = false;
                        }
                    }
                }
            } else if add_open {
                // App pulldown — same bordered-block geometry as the provider one.
                let n = st.app_names.len();
                let add_sel = st.modal.as_ref().map(|x| x.add_sel).unwrap_or(0);
                let pd = pulldown(pr, area, n, add_sel, 12, 30);
                match pd.item_at(row, n).filter(|_| hit(pd.rect, col, row)) {
                    Some(i) => {
                        if let Some(mm) = st.modal.as_mut() {
                            mm.app_idx = i;
                            mm.add_open = false;
                        }
                    }
                    None => {
                        if let Some(mm) = st.modal.as_mut() {
                            mm.add_open = false;
                        }
                    }
                }
            } else if dd_open {
                // Dropdown is a bordered block below the Provider row; pick by
                // the same geometry draw_modal used, off-list clicks close.
                let n = st.providers.len();
                let dd_sel = st.modal.as_ref().map(|x| x.dd_sel).unwrap_or(0);
                let pd = pulldown(pr, area, n, dd_sel, 12, 30);
                match pd.item_at(row, n).filter(|_| hit(pd.rect, col, row)) {
                    Some(i) => {
                        if let Some(mm) = st.modal.as_mut() {
                            mm.provider_idx = i;
                            mm.dd_open = false;
                            mm.mdd_sel = 0;
                        }
                    }
                    None => {
                        if let Some(mm) = st.modal.as_mut() {
                            mm.dd_open = false;
                        }
                    }
                }
            } else if mdd_open {
                // Same bordered-block geometry as the provider pulldown, at the
                // Model row's clamp; row 0 is "default".
                let rows = model_opts.len() + 1;
                let mdd_sel = st.modal.as_ref().map(|x| x.mdd_sel).unwrap_or(0);
                let pd = pulldown(mr, area, rows, mdd_sel, 20, 44);
                match pd.item_at(row, rows).filter(|_| hit(pd.rect, col, row)) {
                    Some(i) => {
                        if let Some(mm) = st.modal.as_mut() {
                            mm.model = if i == 0 {
                                String::new()
                            } else {
                                model_opts[i - 1].0.clone()
                            };
                            mm.mdd_open = false;
                        }
                    }
                    None => {
                        if let Some(mm) = st.modal.as_mut() {
                            mm.mdd_open = false;
                        }
                    }
                }
            } else if hit(tr, col, row) {
                // Type row → toggle Agent ⇄ App.
                if let Some(mm) = st.modal.as_mut() {
                    mm.focus = MField::Type;
                    mm.atype = match mm.atype {
                        AgentType::Agent => AgentType::App,
                        AgentType::App => AgentType::Agent,
                    };
                }
            } else if atype == AgentType::Agent && has_hosts && hit(hostr, col, row) {
                // Host row → open the host pulldown.
                if let Some(mm) = st.modal.as_mut() {
                    mm.focus = MField::Host;
                    mm.hdd_open = true;
                    mm.hdd_sel = mm.host_idx;
                }
            } else if atype == AgentType::App && hit(pr, col, row) {
                // App row → open the app pulldown.
                let has = !st.app_names.is_empty();
                if let Some(mm) = st.modal.as_mut() {
                    mm.focus = MField::App;
                    if has {
                        mm.add_open = true;
                        mm.add_sel = mm.app_idx;
                    }
                }
            } else if atype == AgentType::Agent && hit(pr, col, row) {
                if let Some(mm) = st.modal.as_mut() {
                    mm.focus = MField::Provider;
                    mm.dd_open = true;
                    mm.dd_sel = mm.provider_idx;
                }
            } else if atype == AgentType::Agent && hit(mr, col, row) {
                let has = !model_opts.is_empty();
                if let Some(mm) = st.modal.as_mut() {
                    mm.focus = MField::Model;
                    if has {
                        mm.mdd_open = true;
                        mm.mdd_sel = model_opts
                            .iter()
                            .position(|(id, _)| *id == mm.model)
                            .map(|p| p + 1)
                            .unwrap_or(0);
                    }
                }
            } else if atype == AgentType::Agent && hit(dr, col, row) {
                if let Some(mm) = st.modal.as_mut() {
                    mm.danger = !mm.danger;
                    mm.focus = MField::Danger;
                }
            } else if hit(lb, col, row) {
                return Some(confirm_modal(st));
            } else if hit(cb, col, row) || !hit(modal, col, row) {
                st.modal = None;
            }
        }
        return Some(Flow::Continue);
    }
    // Overlays grab the mouse: a click dismisses them.
    if st.help.is_some() {
        if matches!(m.kind, MouseEventKind::Down(_)) {
            st.help = None;
        }
        return Some(Flow::Continue);
    }
    if st.detail.is_some() {
        match m.kind {
            // Wheel scrolls the log tail (running-agent detail).
            MouseEventKind::ScrollUp => {
                if let Some(d) = st.detail.as_mut() {
                    d.scroll = (d.scroll + 3).min(d.logs.len());
                }
            }
            MouseEventKind::ScrollDown => {
                if let Some(d) = st.detail.as_mut() {
                    d.scroll = d.scroll.saturating_sub(3);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // Click on the section tabs in the title row switches section;
                // any other click closes the overlay.
                let dr = detail_rect(area);
                if st.tab == 0 && row == dr.y && hit(dr, col, row) {
                    // Title layout: "  name · prov  Meta  Tools  Logs " — pick
                    // the section by thirds of the right half of the title.
                    let third = dr.width / 6;
                    let zone = col.saturating_sub(dr.x + dr.width / 2) / third.max(1);
                    if col >= dr.x + dr.width / 2 {
                        if let Some(d) = st.detail.as_mut() {
                            d.section = (zone as u8).min(2);
                        }
                        return Some(Flow::Continue);
                    }
                }
                st.detail = None;
            }
            _ => {}
        }
        return Some(Flow::Continue);
    }
    match m.kind {
        MouseEventKind::ScrollDown => {
            st.sel[st.tab] = (st.sel[st.tab] + 3).min(last);
        }
        MouseEventKind::ScrollUp => {
            st.sel[st.tab] = st.sel[st.tab].saturating_sub(3);
        }
        MouseEventKind::Down(MouseButton::Left) => {
            // Menu bar?
            if row == bar_r.y {
                if let Some(i) = menu_at(st, col) {
                    st.menu_open = if st.menu_open == Some(i) { None } else { Some(i) };
                    st.menu_sel = 0;
                    return Some(Flow::Continue);
                }
                st.menu_open = None;
            // Bottom disk telemetry badge? Click opens Storage & cleanup modal.
            if hit(st.last_disk_badge.get(), col, row) {
                st.menu_open = None;
                open_storage_modal(st);
                return Some(Flow::Continue);
            }
                return Some(Flow::Continue);
            }
            // Open dropdown item?
            if let Some(mi) = st.menu_open {
                let items = menu_items(st, mi);
                let x = *st.menu_x.get(mi).unwrap_or(&bar_r.x);
                let top = bar_r.y + 2; // first item row (inside the border)
                if row >= top && (row as usize) < top as usize + items.len() && col >= x {
                    return Some(menu_select(st, mi, (row - top) as usize));
                }
                st.menu_open = None;
                return Some(Flow::Continue);
            }
            // Tab strip? Running (left) vs Sessions.
            if row == tabs_r.y {
                st.tab = if (col as usize) < (tabs_r.x as usize + 12) { 0 } else { 1 };
                return Some(Flow::Continue);
            }
            // Table row? rows start at table_r.y + 2 (border + header).
            let first = table_r.y + 2;
            if row >= first && row < table_r.y + table_r.height.saturating_sub(1) {
                let visible_idx = (row - first) as usize;
                let offset = st.tstate[st.tab].offset();
                let vis = offset + visible_idx;
                // Sessions tab has non-selectable workspace headers interleaved,
                // so a clicked visual row maps to a session position through
                // sess_click_map (None = a header row). Other tabs are 1:1.
                let sel = if st.tab == 1 {
                    st.sess_click_map.get(vis).copied().flatten()
                } else {
                    (vis <= last).then_some(vis)
                };
                if let Some(sel) = sel {
                    st.sel[st.tab] = sel;
                    // Click a row → open its detail (logs for running agents).
                    open_detail(st, ctx, running, run_idx, if st.tab == 0 { 2 } else { 0 });
                }
            }
        }
        _ => {}
    }
    Some(Flow::Continue)
}

fn menu_at(st: &State, col: u16) -> Option<usize> {
    for (i, (title, _)) in MENUS.iter().enumerate() {
        let start = *st.menu_x.get(i)?;
        let end = start + title.len() as u16 + 2;
        if col >= start && col < end {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_menu_has_its_own_alt_letter() {
        // Alt+S/C/T/H: each menu's first letter must open that menu and no other.
        for (i, (title, _)) in MENUS.iter().enumerate() {
            let c = title.chars().next().unwrap();
            assert_eq!(menu_for_hotkey(c), Some(i), "Alt+{c} → {title}");
            assert_eq!(menu_for_hotkey(c.to_ascii_uppercase()), Some(i));
        }
        assert_eq!(menu_for_hotkey('z'), None);
    }

    #[test]
    fn troubleshoot_menu_has_no_antigravity_wipe() {
        let (_, items) = MENUS.iter().find(|(t, _)| *t == "Troubleshoot").unwrap();
        assert_eq!(
            *items,
            &["Doctor (validate config)", "Wipe image (full rebuild)", "Refresh gateway status"]
        );
    }

    #[test]
    fn menu_bar_underlines_the_hotkey_without_moving_the_titles() {
        let backend = ratatui::backend::TestBackend::new(80, 1);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| f.render_widget(Paragraph::new(Line::from(menu_bar_spans(Some(2)))), f.area()))
            .unwrap();
        let buf = term.backend().buffer().clone();
        // Same offsets as the click hit-test that fills st.menu_x.
        let mut x = 1u16;
        for (title, _) in MENUS {
            let first = title.chars().next().unwrap().to_string();
            assert_eq!(buf[(x + 1, 0)].symbol(), first, "{title} starts at x={}", x + 1);
            assert!(buf[(x + 1, 0)].modifier.contains(Modifier::UNDERLINED), "{title} hotkey underlined");
            assert!(!buf[(x + 2, 0)].modifier.contains(Modifier::UNDERLINED), "only the first letter");
            x += title.len() as u16 + 3;
        }
    }

    #[test]
    fn host_field_is_in_the_agent_cycle_only_when_a_remote_exists() {
        // With a remote: Type → Host → Provider, and back.
        assert_eq!(next_field(AgentType::Agent, MField::Type, true), MField::Host);
        assert_eq!(next_field(AgentType::Agent, MField::Host, true), MField::Provider);
        assert_eq!(prev_field(AgentType::Agent, MField::Provider, true), MField::Host);
        // Without a remote: Host is skipped entirely.
        assert_eq!(next_field(AgentType::Agent, MField::Type, false), MField::Provider);
        assert_eq!(prev_field(AgentType::Agent, MField::Provider, false), MField::Type);
        // Apps never see Host (local-only).
        assert_eq!(next_field(AgentType::App, MField::Type, true), MField::App);
    }

    #[test]
    fn modal_has_a_host_row_only_for_a_remote_agent() {
        let area = Rect::new(0, 0, 80, 40);
        // Agent + remote: a real Host rect, and the modal is one row taller.
        let (m_hosts, _tr, hostr, _pr, _mr, _dr, _lb, _cb) =
            modal_rects(area, AgentType::Agent, true);
        assert!(hostr.height > 0, "host row present with a remote");
        // Agent + no remote: Host rect is zero-area.
        let (m_none, _t, hostr0, _p, _m, _d, _l, _c) = modal_rects(area, AgentType::Agent, false);
        assert_eq!(hostr0.height, 0, "no host row without a remote");
        assert!(m_hosts.height > m_none.height, "host row adds a row");
        // App mode: never a host row, even with a remote.
        let (_m, _t, hostr_app, _p, _mm, _dd, _ll, _cc) =
            modal_rects(area, AgentType::App, true);
        assert_eq!(hostr_app.height, 0, "apps are local-only, no host row");
    }

    #[test]
    fn test_model_catalog_parses_endpoint_shape() {
        // Mirrors the live nemesis8.nuts.services/models envelope.
        let json = r#"{
            "generated_at": "2026-06-12T20:47:13Z",
            "ttl_seconds": 3600,
            "providers": {
                "claude": {
                    "ok": true,
                    "default": "claude-sonnet-4-6",
                    "models": [
                        {"id": "claude-opus-4-8", "label": "Claude Opus 4.8"},
                        {"id": "claude-sonnet-4-6", "label": "Claude Sonnet 4.6"}
                    ]
                },
                "grok": {"ok": false, "error": "XAI_API_KEY not configured", "models": []}
            }
        }"#;
        let cat: ModelCatalog = serde_json::from_str(json).unwrap();
        assert_eq!(cat.ttl_seconds, 3600);
        let claude = &cat.providers["claude"];
        assert!(claude.ok);
        assert_eq!(claude.default.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(claude.models.len(), 2);
        assert_eq!(claude.models[0].id, "claude-opus-4-8");
        assert!(!cat.providers["grok"].ok);
    }

    #[test]
    fn test_bar_height_wraps_on_narrow_terminals() {
        // All key hints live on the bottom bar now (Top is unused). Wide
        // terminal: one row. Narrow: wraps, but never more than 3.
        assert_eq!(bar_height(Bar::Bot, 400), 1);
        assert!(bar_height(Bar::Bot, 40) >= 2);
        assert!(bar_height(Bar::Bot, 10) <= 3);
        assert_eq!(bar_height(Bar::Top, 40), 1); // empty bar → single blank row
    }

    // ── New-session pulldowns: geometry helper shared by render and mouse ──

    #[test]
    fn pulldown_layout_clamps_to_free_rows_and_scrolls_by_selection() {
        let frame = Rect::new(0, 0, 100, 10);
        let anchor = Rect::new(10, 3, 20, 1); // 6 free rows below
        let pd0 = pulldown(anchor, frame, 9, 0, 12, 30);
        assert_eq!(pd0.rect.height, 6); // 9 items + 2 borders clamped to the free rows
        assert_eq!(pd0.visible, 4);
        assert_eq!(pd0.offset, 0); // sel 0
        assert_eq!(pulldown(anchor, frame, 9, 5, 12, 30).offset, 2);
        assert_eq!(pulldown(anchor, frame, 9, 8, 12, 30).offset, 5); // sel 8 stays visible
    }

    #[test]
    fn pulldown_box_never_passes_the_frame_bottom() {
        let frame = Rect::new(0, 0, 100, 10);
        for anchor_y in 0..10u16 {
            for sel in 0..9usize {
                let pd = pulldown(Rect::new(10, anchor_y, 20, 1), frame, 9, sel, 12, 30);
                assert!(
                    pd.rect.y + pd.rect.height <= frame.height,
                    "anchor_y={anchor_y} sel={sel}"
                );
            }
        }
    }

    #[test]
    fn pulldown_item_at_maps_clicks_through_the_scroll() {
        let frame = Rect::new(0, 0, 100, 10);
        let anchor = Rect::new(10, 3, 20, 1);
        let pd = pulldown(anchor, frame, 9, 8, 12, 30); // offset 5
        assert_eq!(pd.item_at(pd.rect.y + 1, 9), Some(5)); // first visible item row
        assert_eq!(pd.item_at(pd.rect.y, 9), None); // top border
        assert_eq!(pd.item_at(pd.rect.y + pd.rect.height - 1, 9), None); // bottom border
        assert_eq!(pd.item_at(pd.rect.y + pd.rect.height, 9), None); // below the box
    }

    #[test]
    fn pulldown_more_indicators_track_the_scroll() {
        let frame = Rect::new(0, 0, 100, 10);
        let anchor = Rect::new(10, 3, 20, 1);
        let top = pulldown(anchor, frame, 9, 0, 12, 30);
        assert!(!top.more_above());
        assert!(top.more_below(9));
        let bottom = pulldown(anchor, frame, 9, 8, 12, 30);
        assert!(bottom.more_above());
        assert!(!bottom.more_below(9));
    }

    #[test]
    fn pulldown_in_tiny_room_holds_no_items_and_maps_no_clicks() {
        let frame = Rect::new(0, 0, 100, 10);
        let pd = pulldown(Rect::new(10, 8, 20, 1), frame, 9, 0, 12, 30); // 1 row left
        assert_eq!(pd.rect.height, 1);
        assert_eq!(pd.visible, 0);
        assert_eq!(pd.item_at(0, 9), None);
        let pd2 = pulldown(Rect::new(10, 9, 20, 1), frame, 9, 0, 12, 30); // no rows left
        assert_eq!(pd2.rect.height, 0);
        assert_eq!(pd2.visible, 0);
        assert_eq!(pd2.item_at(0, 9), None);
    }

    #[test]
    fn pulldown_widget_renders_the_selected_scrolled_row_inside_the_frame() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let frame = Rect::new(0, 0, 100, 10);
        let anchor = Rect::new(10, 3, 20, 1);
        let names: Vec<String> = (0..9).map(|i| format!("provider{i}")).collect();
        let sel = 8;
        let pd = pulldown(anchor, frame, names.len(), sel, 12, 30);
        let lines: Vec<Line> = names
            .iter()
            .enumerate()
            .map(|(i, p)| {
                Line::from(Span::styled(
                    format!(" {p} "),
                    if i == sel {
                        Style::default().bg(Color::Indexed(238)).fg(Color::White)
                    } else {
                        Style::default().fg(Color::Gray)
                    },
                ))
            })
            .collect();
        let mut block = Block::default().borders(Borders::ALL);
        if pd.more_above() {
            block = block.title(Line::from(" ▲ ").right_aligned());
        }
        if pd.more_below(names.len()) {
            block = block.title_bottom(Line::from(" ▼ ").right_aligned());
        }
        let widget = Paragraph::new(lines).scroll((pd.offset as u16, 0)).block(block);
        let mut terminal = Terminal::new(TestBackend::new(100, 10)).unwrap();
        terminal.draw(|f| f.render_widget(widget, pd.rect)).unwrap();
        let content = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(content.contains("provider8"), "selected row is on screen");
        assert!(content.contains(" ▲ "), "scrolled list shows the more-above arrow");
        assert!(!content.contains("provider0"), "scrolled-out rows stay off screen");
    }

    // ── Build modal (b / Config ▸ Build image) ──────────────────────────────

    /// Minimal State for the build-modal wiring tests (menu door + key/mouse
    /// handlers). Render tests only need `st.build` to be populated.
    fn build_test_state() -> State {
        State {
            tab: 0,
            sel: [0, 0],
            tstate: [TableState::default(), TableState::default()],
            query: String::new(),
            filtering: false,
            menu_open: None,
            menu_sel: 0,
            status: String::new(),
            menu_x: Vec::new(),
            detail: None,
            confirm_kill: None,
            confirm_delete: None,
            confirm_delete_session: None,
            deleted_session_ids: HashSet::new(),
            confirm_gateway: None,
            needs_config_prompt: false,
            pane_focused: true,
            just_focused_at: None,
            pin_sel: None,
            help: None,
            modal: None,
            providers: Vec::new(),
            app_names: Vec::new(),
            models: None,
            dflt_provider: 0,
            dflt_model: String::new(),
            dflt_danger: false,
            tools: None,
            config: None,
            build: None,
            avail_tools: Vec::new(),
            cwd_config: std::path::PathBuf::from("/tmp/n8-build-modal-test/.nemesis8.toml"),
            provider_hints: HashMap::new(),
            gateway_port: 9801,
            gateway_status: String::new(),
            remotes: Vec::new(),
            remote_status: Vec::new(),
            agent_hosts: HashMap::new(),
            sess_click_map: Vec::new(),
            storage: None,
            disk_telemetry: None,
            cleanup_config: crate::config::CleanupConfig::default(),
            last_disk_badge: std::cell::Cell::new(Rect::default()),
        }
    }

    fn test_build_modal() -> BuildModal {
        let prefs = crate::config::BuildPrefs::default_first_run();
        BuildModal::new(&prefs, &crate::config::BuildPrefsLoadInfo::default())
    }

    fn temp_prefs_path(tag: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("n8-build-modal-test-{}-{tag}.toml", std::process::id()));
        p
    }

    fn build_mouse_event(kind: event::MouseEventKind, col: u16, row: u16) -> event::MouseEvent {
        event::MouseEvent { kind, column: col, row, modifiers: KeyModifiers::NONE }
    }

    #[test]
    fn build_modal_doc_maps_and_row_math() {
        let b = test_build_modal();
        assert_eq!(b.start_row(), 20, "6 layers + 2 rebuilds + 12 providers = the Start row's index");
        let (lines, line_to_sel, sel_to_line) = b.doc();
        assert_eq!(lines.len(), 26, "visual lines: 6 layers, blank, header, 2, blank, header, 12, blank, start");
        assert_eq!(sel_to_line.len(), 21, "21 interactive rows, sel 0..=20");
        assert_eq!(line_to_sel.len(), 26);
        // Known dead lines: 6 (blank), 7 (header), 10 (blank), 11 (header), 24 (blank).
        for i in [6usize, 7, 10, 11, 24] {
            assert_eq!(line_to_sel[i], None, "visual line {i} must not be interactive");
        }
        // The two maps are exact inverses over the interactive rows.
        for (sel, &line) in sel_to_line.iter().enumerate() {
            assert_eq!(line_to_sel[line], Some(sel));
        }
        // Navigation clamps at both ends — no dead keypresses anywhere.
        let mut b2 = test_build_modal();
        build_on_key(&mut b2, KeyCode::End, KeyModifiers::NONE);
        assert_eq!(b2.sel, 20);
        build_on_key(&mut b2, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(b2.sel, 20, "Down clamps at the last interactive row");
        build_on_key(&mut b2, KeyCode::Home, KeyModifiers::NONE);
        assert_eq!(b2.sel, 0);
        build_on_key(&mut b2, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(b2.sel, 0, "Up clamps at the first row");
    }

    #[test]
    fn build_modal_esc_q_and_ctrl_c_close_in_place() {
        for (code, mods) in [
            (KeyCode::Esc, KeyModifiers::NONE),
            (KeyCode::Char('q'), KeyModifiers::NONE),
            (KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let mut st = build_test_state();
            st.build = Some(test_build_modal());
            let flow = handle_build_key_input(&mut st, code, mods);
            assert!(matches!(flow, Some(Flow::Continue)), "{code:?} must NOT leave the TUI");
            assert!(st.build.is_none(), "{code:?} must close the modal");
        }
    }

    #[test]
    fn build_modal_b_key_is_swallowed_inside_the_modal() {
        let mut st = build_test_state();
        st.build = Some(test_build_modal());
        let flow = handle_build_key_input(&mut st, KeyCode::Char('b'), KeyModifiers::NONE);
        assert!(matches!(flow, Some(Flow::Continue)));
        assert!(st.build.is_some(), "'b' inside the modal is a no-op, not a re-open");
    }

    #[test]
    fn build_modal_menu_door_opens_the_modal_without_leaving_the_tui() {
        let mut st = build_test_state();
        let flow = menu_select(&mut st, 1, 1); // Config ▸ Build image
        assert!(matches!(flow, Flow::Continue));
        assert!(st.build.is_some(), "the menu arm opens the in-TUI modal");
        assert!(KEYS.iter().any(|(k, w, bar)| *k == "b" && *w == "build" && *bar == Bar::Bot));
    }

    #[test]
    fn build_modal_opencode_opencode2_are_mutually_exclusive() {
        let mut b = test_build_modal();
        let oc1 = b.provs.iter().position(|(n, _)| n == "opencode").unwrap();
        let oc2 = b.provs.iter().position(|(n, _)| n == "opencode2").unwrap();
        let toggle = |b: &mut BuildModal, sel: usize| {
            b.sel = sel;
            build_on_key(b, KeyCode::Char(' '), KeyModifiers::NONE);
        };
        // Ensure both start OFF so the first toggle actually turns one ON.
        if b.provs[oc1].1 { toggle(&mut b, 8 + oc1); }
        if b.provs[oc2].1 { toggle(&mut b, 8 + oc2); }
        assert!(!b.provs[oc1].1 && !b.provs[oc2].1);
        // opencode2 ON, then opencode ON → opencode2 flips off with the note.
        toggle(&mut b, 8 + oc2);
        assert!(b.provs[oc2].1);
        toggle(&mut b, 8 + oc1);
        assert!(b.provs[oc1].1, "checking opencode keeps opencode");
        assert!(!b.provs[oc2].1, "checking opencode unchecks opencode2");
        assert!(b.status.as_deref().unwrap().contains("mutually exclusive"));
        // And the other direction.
        toggle(&mut b, 8 + oc2);
        assert!(b.provs[oc2].1, "checking opencode2 keeps opencode2");
        assert!(!b.provs[oc1].1, "checking opencode2 unchecks opencode");
    }

    #[test]
    fn build_modal_rebuild_toggles_flow_into_the_request_but_never_into_prefs() {
        let mut b = test_build_modal();
        b.sel = 6; // first rebuild row
        build_on_key(&mut b, KeyCode::Char(' '), KeyModifiers::NONE);
        b.sel = 7; // second rebuild row
        build_on_key(&mut b, KeyCode::Char(' '), KeyModifiers::NONE);
        let req = b.request();
        assert!(req.update_providers);
        assert!(req.no_cache);
        // BuildPrefs structurally has no rebuild fields — assert the layers
        // snapshot round-trips unchanged through the same code path saves use.
        let path = temp_prefs_path("rebuilds");
        crate::config::Config::save_build_prefs_to(&path, &b.prefs_snapshot()).unwrap();
        let (loaded, _) = crate::config::Config::load_build_prefs_from(&path, None);
        assert_eq!(loaded, b.prefs_snapshot());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn build_modal_s_saves_defaults_via_the_seam_and_stays_open() {
        let mut st = build_test_state();
        st.build = Some(test_build_modal());
        let path = temp_prefs_path("save");
        st.build.as_mut().unwrap().save_path_override = Some(path.clone());
        let flow = handle_build_key_input(&mut st, KeyCode::Char('s'), KeyModifiers::NONE);
        assert!(matches!(flow, Some(Flow::Continue)), "s must not leave the TUI");
        assert!(st.build.is_some(), "s keeps the modal open");
        assert_eq!(st.build.as_ref().unwrap().status.as_deref(), Some("saved build defaults"));
        let (loaded, _) = crate::config::Config::load_build_prefs_from(&path, None);
        assert_eq!(loaded, st.build.as_ref().unwrap().prefs_snapshot());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn build_modal_start_persists_first_then_returns_the_request() {
        let mut st = build_test_state();
        let mut b = test_build_modal();
        let path = temp_prefs_path("start");
        b.save_path_override = Some(path.clone());
        b.sel = 2; // the Rust toolchain row
        build_on_key(&mut b, KeyCode::Char(' '), KeyModifiers::NONE);
        assert!(b.checks[2].2);
        build_on_key(&mut b, KeyCode::End, KeyModifiers::NONE); // sel → [ Start build ]
        st.build = Some(b);
        let flow = handle_build_key_input(&mut st, KeyCode::Enter, KeyModifiers::NONE);
        let Some(Flow::Return(Some(Outcome::Build(req)))) = flow else {
            panic!("Start build must Flow::Return(Some(Outcome::Build))");
        };
        assert!(req.prefs.rust, "the toggle survived into the request");
        assert!(!req.update_providers && !req.no_cache, "ephemerals default off");
        let (loaded, _) = crate::config::Config::load_build_prefs_from(&path, None);
        assert!(loaded.rust, "prefs were persisted BEFORE returning");
        assert!(st.build.is_none(), "Start closes the modal");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn build_modal_wheel_clamps_without_wrapping() {
        let mut b = test_build_modal();
        for _ in 0..30 {
            build_on_mouse(&mut b, build_mouse_event(event::MouseEventKind::ScrollDown, 3, 3));
        }
        assert_eq!(b.sel, 20, "wheel clamps at the last interactive row (no wrap)");
        for _ in 0..30 {
            build_on_mouse(&mut b, build_mouse_event(event::MouseEventKind::ScrollUp, 3, 3));
        }
        assert_eq!(b.sel, 0, "wheel clamps at the first interactive row");
    }

    #[test]
    fn build_modal_click_outside_closes_the_modal_in_place() {
        let mut st = build_test_state();
        let b = test_build_modal();
        b.last_modal.set(Rect::new(0, 0, 80, 20));
        st.build = Some(b);
        let flow = handle_build_mouse_input(
            &mut st,
            build_mouse_event(event::MouseEventKind::Down(event::MouseButton::Left), 99, 4),
        );
        assert!(matches!(flow, Some(Flow::Continue)), "click-outside must NOT leave the TUI");
        assert!(st.build.is_none(), "click outside the box closes the modal");
    }

    #[test]
    fn build_modal_rejects_empty_provider_set_on_save_and_start() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut st = build_test_state();
        let mut b = test_build_modal();
        let path = temp_prefs_path("empty-provs");
        std::fs::remove_file(&path).ok();
        b.save_path_override = Some(path.clone());
        for (_, checked) in &mut b.provs {
            *checked = false;
        }
        st.build = Some(b);

        // 's' refuses to save empty providers and stays open.
        let flow_s = handle_build_key_input(&mut st, KeyCode::Char('s'), KeyModifiers::NONE);
        assert!(matches!(flow_s, Some(Flow::Continue)));
        assert!(st.build.is_some());
        assert_eq!(
            st.build.as_ref().unwrap().status.as_deref(),
            Some("pick at least one agent CLI to install")
        );
        assert!(!path.exists(), "must not persist an empty provider set");

        // Ctrl+Enter refuses to start.
        st.build.as_mut().unwrap().status = None;
        let flow_ctrl = handle_build_key_input(&mut st, KeyCode::Enter, KeyModifiers::CONTROL);
        assert!(matches!(flow_ctrl, Some(Flow::Continue)));
        assert!(st.build.is_some());
        assert_eq!(
            st.build.as_ref().unwrap().status.as_deref(),
            Some("pick at least one agent CLI to install")
        );
        assert!(!path.exists());

        // Enter on [ Start build ] and left-clicking [ Start build ] also refuse.
        st.build.as_mut().unwrap().status = None;
        build_on_key(st.build.as_mut().unwrap(), KeyCode::End, KeyModifiers::NONE);
        let flow_enter = handle_build_key_input(&mut st, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(flow_enter, Some(Flow::Continue)));
        assert!(st.build.is_some());
        assert_eq!(
            st.build.as_ref().unwrap().status.as_deref(),
            Some("pick at least one agent CLI to install")
        );

        let mut terminal = Terminal::new(TestBackend::new(100, 18)).unwrap();
        terminal.draw(|f| draw_build(f, f.area(), &st)).unwrap();
        let list = st.build.as_ref().unwrap().last_list.get();
        let scroll = st.build.as_ref().unwrap().scroll.get();
        st.build.as_mut().unwrap().status = None;
        let flow_click = handle_build_mouse_input(
            &mut st,
            build_mouse_event(
                event::MouseEventKind::Down(event::MouseButton::Left),
                list.x + 4,
                list.y + (25 - scroll) as u16,
            ),
        );
        assert!(matches!(flow_click, Some(Flow::Continue)));
        assert!(st.build.is_some());
        assert_eq!(
            st.build.as_ref().unwrap().status.as_deref(),
            Some("pick at least one agent CLI to install")
        );
        assert!(!path.exists());
    }

    #[test]
    fn build_modal_testbackend_scrolls_and_keeps_the_selected_row_visible() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut st = build_test_state();
        st.build = Some(test_build_modal());
        let first_prov = st.build.as_ref().unwrap().provs[0].0.clone();
        let mut terminal = Terminal::new(TestBackend::new(100, 18)).unwrap();
        terminal.draw(|f| draw_build(f, f.area(), &st)).unwrap();
        let content = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect::<String>();
        assert!(content.contains("LUME search"), "first row on screen at sel 0");
        assert!(content.contains("▼"), "26 doc lines in a 12-row list → more-below");
        assert!(!content.contains(&first_prov), "{first_prov} is below the fold at sel 0");
        // End → the Start row is on screen, the top scrolled away, ▲ shows.
        build_on_key(st.build.as_mut().unwrap(), KeyCode::End, KeyModifiers::NONE);
        assert_eq!(st.build.as_ref().unwrap().sel, 20);
        terminal.draw(|f| draw_build(f, f.area(), &st)).unwrap();
        let content = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect::<String>();
        assert!(content.contains("Start build"), "the selected last row is on screen");
        assert!(content.contains("▲"), "scrolled to the end → more-above");
        assert!(!content.contains("LUME search"), "the top scrolled out");
        // 12-row terminal: modal caps at 10 (24 cap / area-2), list 8 — no panic.
        let mut st2 = build_test_state();
        st2.build = Some(test_build_modal());
        let mut terminal2 = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal2.draw(|f| draw_build(f, f.area(), &st2)).unwrap();
    }

    #[test]
    fn build_modal_click_decodes_through_the_scrolled_geometry() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut st = build_test_state();
        let mut b = test_build_modal();
        let path = temp_prefs_path("click");
        b.save_path_override = Some(path.clone());
        st.build = Some(b);
        let mut terminal = Terminal::new(TestBackend::new(100, 18)).unwrap();
        // Two draws so the cached rects match the scrolled state exactly.
        terminal.draw(|f| draw_build(f, f.area(), &st)).unwrap();
        build_on_key(st.build.as_mut().unwrap(), KeyCode::End, KeyModifiers::NONE);
        terminal.draw(|f| draw_build(f, f.area(), &st)).unwrap();
        let list = st.build.as_ref().unwrap().last_list.get();
        let scroll = st.build.as_ref().unwrap().scroll.get();
        // At the end view (scroll 14 of 26 lines, 12 visible) the [ Start build ]
        // row is doc line 25 → screen row list.y + (25 - 14).
        let (_, line_to_sel, _) = test_build_modal().doc();
        assert_eq!(line_to_sel[25], Some(20));
        assert!(scroll <= 25 && 25 - scroll < 12, "start row must be on screen");
        let expected = st.build.as_ref().unwrap().prefs_snapshot();
        let flow = handle_build_mouse_input(
            &mut st,
            build_mouse_event(
                event::MouseEventKind::Down(event::MouseButton::Left),
                list.x + 4,
                list.y + (25 - scroll) as u16,
            ),
        );
        assert!(matches!(flow, Some(Flow::Return(Some(Outcome::Build(_))))), "a click on the visible [ Start build ] submits — never a mis-mapped row");
        assert!(st.build.is_none());
        let (loaded, _) = crate::config::Config::load_build_prefs_from(&path, None);
        assert_eq!(loaded, expected, "the click's save wrote exactly the modal's prefs");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn model_options_hides_local_only_entries_for_remote_hosts() {
        let mut st = build_test_state();
        st.providers = vec!["opencode2".into()];
        st.remotes = vec![RemoteHost {
            name: "remote-mac".into(),
            url: "https://remote.example:9801".into(),
            token: None,
        }];
        let mut providers_map = std::collections::HashMap::new();
        providers_map.insert(
            "opencode2".into(),
            ProviderModels {
                ok: true,
                default: None,
                models: vec![
                    ModelEntry {
                        id: "ollama/glm-5:cloud".into(),
                        label: "ollama/glm-5:cloud (cloud)".into(),
                        local_only: false,
                    },
                    ModelEntry {
                        id: "bedrock-runtime/global.amazon.ergo-1.0".into(),
                        label: "bedrock-runtime/global.amazon.ergo-1.0 (Bedrock)".into(),
                        local_only: false,
                    },
                    ModelEntry {
                        id: "boundless/amazon/ergo".into(),
                        label: "boundless/amazon/ergo (Boundless)".into(),
                        local_only: true,
                    },
                ],
            },
        );
        st.models = Some(ModelCatalog {
            ttl_seconds: 3600,
            providers: providers_map,
        });
        st.open_modal();

        // Local host (`host_idx == 0`) sees both local-only and shared models.
        let local_ids: Vec<String> = st.model_options().into_iter().map(|(id, _)| id).collect();
        assert_eq!(
            local_ids,
            vec![
                "ollama/glm-5:cloud",
                "bedrock-runtime/global.amazon.ergo-1.0",
                "boundless/amazon/ergo",
            ]
        );

        // Remote host (`host_idx > 0`) keeps remote-advertised entries (`local_only: false`)
        // and drops host-local credentialed entries (`local_only: true`).
        st.modal.as_mut().unwrap().host_idx = 1;
        let remote_ids: Vec<String> = st.model_options().into_iter().map(|(id, _)| id).collect();
        assert_eq!(
            remote_ids,
            vec![
                "ollama/glm-5:cloud",
                "bedrock-runtime/global.amazon.ergo-1.0",
            ]
        );
    }

    #[test]
    fn startup_config_prompt_ignores_outside_clicks_and_accepts_explicit_buttons() {
        let area = Rect::new(0, 0, 154, 68);
        let bar_r = Rect::new(0, 0, 154, 1);
        let tabs_r = Rect::new(0, 1, 154, 1);
        let table_r = Rect::new(0, 2, 154, 64);
        let ctx = Ctx::default();
        let (fr, yb, nb) = confirm_rects(area);

        // 1. Clicking outside the 48x8 box (e.g. clicking into the pane background)
        //    must NOT dismiss the startup `.nemesis8.toml` prompt.
        let mut st = build_test_state();
        st.needs_config_prompt = true;
        on_mouse(
            &mut st,
            build_mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 5),
            area,
            bar_r,
            tabs_r,
            table_r,
            &ctx,
            &[],
            &[],
            0,
        );
        assert!(
            st.needs_config_prompt,
            "click outside confirm frame must keep startup .nemesis8.toml prompt visible"
        );
        assert!(st.tools.is_none());

        // Clicking inside the frame border/body away from buttons also keeps it open.
        on_mouse(
            &mut st,
            build_mouse_event(MouseEventKind::Down(MouseButton::Left), fr.x + 1, fr.y + 1),
            area,
            bar_r,
            tabs_r,
            table_r,
            &ctx,
            &[],
            &[],
            0,
        );
        assert!(st.needs_config_prompt);

        // 2. Clicking explicit "No (n/esc)" dismisses without opening Tools.
        on_mouse(
            &mut st,
            build_mouse_event(MouseEventKind::Down(MouseButton::Left), nb.x + 1, nb.y),
            area,
            bar_r,
            tabs_r,
            table_r,
            &ctx,
            &[],
            &[],
            0,
        );
        assert!(!st.needs_config_prompt);
        assert!(st.tools.is_none());

        // 3. Clicking explicit "Yes (y)" dismisses and opens Tools picker.
        st.needs_config_prompt = true;
        on_mouse(
            &mut st,
            build_mouse_event(MouseEventKind::Down(MouseButton::Left), yb.x + 1, yb.y),
            area,
            bar_r,
            tabs_r,
            table_r,
            &ctx,
            &[],
            &[],
            0,
        );
        assert!(!st.needs_config_prompt);
        assert!(st.tools.is_some());
    }

    #[test]
    fn focus_acquiring_mouse_click_is_swallowed_without_dismissing_modals_or_blocking_next_click() {
        let mut st = build_test_state();
        let t0 = std::time::Instant::now();
        let down = build_mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 10);
        let up = build_mouse_event(MouseEventKind::Up(MouseButton::Left), 10, 10);

        // Normal click while focused is NOT swallowed.
        assert!(!should_swallow_focus_mouse(&mut st, &down, t0));

        // Terminal sends FocusLost, then FocusGained + MouseDown on the same click.
        on_focus_lost(&mut st);
        assert!(!st.pane_focused);
        on_focus_gained(&mut st, t0);
        assert!(
            should_swallow_focus_mouse(&mut st, &down, t0 + std::time::Duration::from_millis(5)),
            "the mouse-down that focused the pane must be swallowed"
        );
        // The Very Next intentional click (even 30ms later) goes straight through!
        assert!(
            !should_swallow_focus_mouse(&mut st, &down, t0 + std::time::Duration::from_millis(35)),
            "subsequent click after focus click was consumed must not be swallowed"
        );

        // Terminal sends MouseDown slightly BEFORE FocusGained while unfocused.
        on_focus_lost(&mut st);
        assert!(should_swallow_focus_mouse(&mut st, &down, t0));
        assert!(st.pane_focused, "mouse-down while unfocused restores focus state");
        on_focus_gained(&mut st, t0 + std::time::Duration::from_millis(2));
        assert!(
            !should_swallow_focus_mouse(&mut st, &down, t0 + std::time::Duration::from_millis(25)),
            "already-focused pane does not re-arm the guard on redundant FocusGained"
        );

        // Keyboard focus switch (FocusGained without a click) expires after FOCUS_CLICK_GUARD.
        on_focus_lost(&mut st);
        on_focus_gained(&mut st, t0);
        assert!(should_swallow_focus_mouse(&mut st, &up, t0 + std::time::Duration::from_millis(10)));
        assert!(
            !should_swallow_focus_mouse(&mut st, &down, t0 + std::time::Duration::from_millis(200)),
            "click after guard window following keyboard pane focus must work normally"
        );
    }
}

#[cfg(test)]
mod filter_running_tests {
    use super::*;

    fn agent(name: &str, ws: Option<&str>, sid: Option<&str>) -> RunningAgent {
        RunningAgent {
            name: name.into(),
            provider: "codex".into(),
            state: crate::theme::AgentUiState::from_docker_status("Up 5 minutes"),
            uptime: "Up 5 minutes".into(),
            last_log: String::new(),
            session_id: sid.map(Into::into),
            workspace: ws.map(Into::into),
            host: None,
        }
    }

    #[test]
    fn remote_rows_group_after_local_and_match_the_host_filter() {
        let mut nemesis = agent("n8-remote-wren", Some("/home/kord/x"), None);
        nemesis.host = Some("nemesis".into());
        let local = agent("n8-local-lark", Some("C:\\x"), None);
        let running = vec![nemesis.clone(), local.clone()];
        let idx = filter_running(&running, "");
        assert_eq!(idx, vec![1, 0], "local first, then the remote host");
        let idx = filter_running(&running, "nemesis");
        assert_eq!(idx, vec![0], "the HOST column is searchable");
        let idx = filter_running(&running, "local");
        assert_eq!(idx, vec![1], "and so is the implicit 'local'");
    }

    #[test]
    fn test_filter_matches_every_displayed_column() {
        let running = vec![
            agent("n8-witty-crow", Some(r"C:\Users\k\Code\research\Nova3D"), Some("ses_abc123")),
            agent("n8-glossy-tapir", Some(r"C:\Users\k\Code\research\3dterminal"), None),
        ];
        // workspace substring — the query that visibly failed in the field
        assert_eq!(filter_running(&running, "nova3d"), vec![0]);
        // session id
        assert_eq!(filter_running(&running, "ses_abc"), vec![0]);
        // name + empty query still work
        assert_eq!(filter_running(&running, "tapir"), vec![1]);
        assert_eq!(filter_running(&running, "").len(), 2);
    }
}

#[cfg(test)]
mod storage_modal_tests {
    use super::*;
    use crate::cleanup::{DiskProbe, DiskTelemetry, RuntimeDiskUsage};

    const GIB: u64 = 1024 * 1024 * 1024;

    fn test_state_with_disk(free_gb: u64) -> State {
        let mut st = State {
            tab: 0,
            sel: [0, 0],
            tstate: [TableState::default(), TableState::default()],
            query: String::new(),
            filtering: false,
            menu_open: None,
            menu_sel: 0,
            status: String::new(),
            menu_x: Vec::new(),
            detail: None,
            confirm_kill: None,
            confirm_delete: None,
            confirm_delete_session: None,
            deleted_session_ids: HashSet::new(),
            confirm_gateway: None,
            needs_config_prompt: false,
            pin_sel: None,
            help: None,
            modal: None,
            providers: Vec::new(),
            app_names: Vec::new(),
            models: None,
            dflt_provider: 0,
            dflt_model: String::new(),
            dflt_danger: false,
            tools: None,
            config: None,
            build: None,
            avail_tools: Vec::new(),
            cwd_config: PathBuf::from("/tmp/n8-storage-test/.nemesis8.toml"),
            provider_hints: HashMap::new(),
            gateway_port: 9801,
            gateway_status: String::new(),
            remotes: Vec::new(),
            remote_status: Vec::new(),
            agent_hosts: HashMap::new(),
            sess_click_map: Vec::new(),
            pane_focused: true,
            just_focused_at: None,
            storage: None,
            disk_telemetry: Some(DiskTelemetry {
                runtime: "docker".to_string(),
                backend_label: "Docker WSL2".to_string(),
                probes: vec![DiskProbe {
                    label: "D:\\ (Docker data)".to_string(),
                    path: "D:\\Docker".to_string(),
                    free_bytes: free_gb * GIB,
                    total_bytes: 731 * GIB,
                }],
                lowest: Some(DiskProbe {
                    label: "D:\\ (Docker data)".to_string(),
                    path: "D:\\Docker".to_string(),
                    free_bytes: free_gb * GIB,
                    total_bytes: 731 * GIB,
                }),
                runtime_df: Some(RuntimeDiskUsage {
                    images_count: 10,
                    unused_images_count: 6,
                    images_total_bytes: 120 * GIB,
                    images_reclaimable_bytes: 80 * GIB,
                    containers_total_bytes: 2 * GIB,
                    build_cache_total_bytes: 30 * GIB,
                    build_cache_reclaimable_bytes: 25 * GIB,
                    total_reclaimable_bytes: 105 * GIB,
                }),
            }),
            cleanup_config: crate::config::CleanupConfig::default(),
            last_disk_badge: std::cell::Cell::new(Rect::default()),
        };
        st.cleanup_config.min_free_gb = 50;
        st
    }

    #[test]
    fn disk_badge_shows_critical_warning_and_ok_styling() {
        let cfg = crate::config::CleanupConfig::default(); // min_free_gb = 50

        let crit = test_state_with_disk(34);
        let (spans, _) = disk_badge_spans(crit.disk_telemetry.as_ref(), &cfg);
        assert_eq!(spans[0].style.bg, Some(Color::Red));
        assert!(spans[0].content.contains("D:\\"));
        assert!(spans[0].content.contains("<50G!"));

        let warn = test_state_with_disk(60);
        let (spans, _) = disk_badge_spans(warn.disk_telemetry.as_ref(), &cfg);
        assert_eq!(spans[0].style.fg, Some(Color::Yellow));
        assert!(spans[0].content.contains("min 50G"));

        let ok = test_state_with_disk(150);
        let (spans, _) = disk_badge_spans(ok.disk_telemetry.as_ref(), &cfg);
        assert_eq!(spans[0].style.fg, Some(Color::Green));
        assert!(spans[1].content.contains("150.0G free"));
    }

    #[test]
    fn storage_modal_menu_and_threshold_persistence_work() {
        let mut st = test_state_with_disk(34);
        let flow = menu_select(&mut st, 1, 4); // Config ▸ Storage & cleanup
        assert!(matches!(flow, Flow::Continue));
        assert!(st.storage.is_some());
        assert!(KEYS.iter().any(|(k, w, bar)| *k == "s" && *w == "storage" && *bar == Bar::Bot));

        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        st.storage.as_mut().unwrap().save_path_override = Some(cfg_path.clone());

        // Row 0: toggle auto off, Row 1: raise min_free_gb by 25 GiB (Shift+Right)
        let _ = handle_storage_key_input(&mut st, KeyCode::Char(' '), KeyModifiers::NONE);
        let _ = handle_storage_key_input(&mut st, KeyCode::Down, KeyModifiers::NONE);
        let _ = handle_storage_key_input(&mut st, KeyCode::Right, KeyModifiers::SHIFT);
        assert!(!st.storage.as_ref().unwrap().cfg.auto);
        assert_eq!(st.storage.as_ref().unwrap().cfg.min_free_gb, 75);

        // Save via 's'
        let _ = handle_storage_key_input(&mut st, KeyCode::Char('s'), KeyModifiers::NONE);
        assert!(!st.storage.as_ref().unwrap().dirty());
        assert_eq!(st.cleanup_config.min_free_gb, 75);
        assert!(!st.cleanup_config.auto);

        let reloaded = crate::config::Config::load_cleanup_config_from(&cfg_path, None);
        assert_eq!(reloaded.min_free_gb, 75);
        assert!(!reloaded.auto);

        // Navigate to [ Run cleanup now ] and press Enter → Outcome::Cleanup
        let _ = handle_storage_key_input(&mut st, KeyCode::End, KeyModifiers::NONE);
        let flow = handle_storage_key_input(&mut st, KeyCode::Enter, KeyModifiers::NONE);
        assert!(st.storage.is_none());
        match flow {
            Some(Flow::Return(Some(Outcome::Cleanup(opts)))) => {
                assert_eq!(opts.min_free_gb, 75);
                assert!(opts.include_idle);
                assert!(opts.prune_images);
                assert!(opts.prune_build_cache);
            }
            _ => panic!("expected Outcome::Cleanup"),
        }
    }
}

#[cfg(test)]
mod session_delete_tui_tests {
    use super::*;

    fn mk_state() -> State {
        let mut st = State {
            tab: 1,
            sel: [0, 0],
            tstate: [TableState::default(), TableState::default()],
            query: String::new(),
            filtering: false,
            menu_open: None,
            menu_sel: 0,
            status: String::new(),
            menu_x: Vec::new(),
            detail: None,
            confirm_kill: None,
            confirm_delete: None,
            confirm_delete_session: None,
            deleted_session_ids: HashSet::new(),
            confirm_gateway: None,
            needs_config_prompt: false,
            pane_focused: true,
            just_focused_at: None,
            pin_sel: None,
            help: None,
            modal: None,
            providers: Vec::new(),
            app_names: Vec::new(),
            models: None,
            dflt_provider: 0,
            dflt_model: String::new(),
            dflt_danger: false,
            tools: None,
            config: None,
            build: None,
            avail_tools: Vec::new(),
            cwd_config: PathBuf::from("/tmp/n8-del-test/.nemesis8.toml"),
            provider_hints: HashMap::new(),
            gateway_port: 9801,
            gateway_status: String::new(),
            remotes: Vec::new(),
            remote_status: Vec::new(),
            agent_hosts: HashMap::new(),
            sess_click_map: Vec::new(),
            storage: None,
            disk_telemetry: None,
            cleanup_config: crate::config::CleanupConfig::default(),
            last_disk_badge: std::cell::Cell::new(Rect::default()),
        };
        st.tab = 1;
        st
    }

    fn mk_session(id: &str, host: Option<&str>) -> SessionInfo {
        SessionInfo {
            id: id.to_string(),
            path: format!("/tmp/{id}.jsonl"),
            created: Some("2026-12-30T10:00:00Z".into()),
            modified: Some("2026-12-30T11:00:00Z".into()),
            size_bytes: 2048,
            line_count: 10,
            workspace: Some("/workspace/skiff".into()),
            provider: Some("codex".into()),
            host: host.map(Into::into),
        }
    }

    #[test]
    fn tui_double_confirm_requires_step1_and_typing_delete_on_step2() {
        let mut st = mk_state();
        let sessions = vec![mk_session("019c7d80-f629-7452-b38c-ac4ab228d44d", None)];
        open_session_delete_confirm(&mut st, &sessions, &[0]);
        assert_eq!(st.confirm_delete_session.as_ref().unwrap().step, 1);

        let mut deleted_calls = 0usize;
        let noop_del = |s: &SessionInfo| {
            Ok(crate::session::DeleteSessionReport {
                id: s.id.clone(),
                provider: s.provider.clone(),
                removed_paths: vec![s.path.clone()],
                removed_db_rows: 0,
                freed_bytes: 2048,
            })
        };

        // Step 1: Enter advances to Step 2 without deleting.
        handle_session_delete_key_with(&mut st, KeyCode::Enter, KeyModifiers::NONE, |s| {
            deleted_calls += 1;
            noop_del(s)
        });
        assert_eq!(deleted_calls, 0);
        assert_eq!(st.confirm_delete_session.as_ref().unwrap().step, 2);

        // Step 2: Enter with empty or partial text ("del") MUST NOT delete.
        handle_session_delete_key_with(&mut st, KeyCode::Enter, KeyModifiers::NONE, |s| {
            deleted_calls += 1;
            noop_del(s)
        });
        assert_eq!(deleted_calls, 0);
        assert!(st.confirm_delete_session.as_ref().unwrap().hint.is_some());

        for c in "delx".chars() {
            handle_session_delete_key_with(&mut st, KeyCode::Char(c), KeyModifiers::NONE, noop_del);
        }
        handle_session_delete_key_with(&mut st, KeyCode::Backspace, KeyModifiers::NONE, noop_del);
        handle_session_delete_key_with(&mut st, KeyCode::Enter, KeyModifiers::NONE, |s| {
            deleted_calls += 1;
            noop_del(s)
        });
        assert_eq!(deleted_calls, 0, "partial 'del' must not delete");

        // Finish typing "ete" → "delete", then press Enter → executes deletion!
        for c in "ete".chars() {
            handle_session_delete_key_with(&mut st, KeyCode::Char(c), KeyModifiers::NONE, noop_del);
        }
        assert_eq!(st.confirm_delete_session.as_ref().unwrap().typed, "delete");
        handle_session_delete_key_with(&mut st, KeyCode::Enter, KeyModifiers::NONE, |s| {
            deleted_calls += 1;
            noop_del(s)
        });
        assert_eq!(deleted_calls, 1);
        assert!(st.confirm_delete_session.is_none());
        assert!(st.deleted_session_ids.contains("019c7d80-f629-7452-b38c-ac4ab228d44d"));
        assert!(st.status.contains("deleted session"));
    }

    #[test]
    fn tui_session_delete_refuses_remote_and_cancels_cleanly_on_esc_and_mouse() {
        let mut st = mk_state();
        let remote = vec![mk_session("rem-1", Some("nemesis"))];
        open_session_delete_confirm(&mut st, &remote, &[0]);
        assert!(st.confirm_delete_session.is_none());
        assert!(st.status.contains("remote"));

        let local = vec![mk_session("loc-1", None)];
        open_session_delete_confirm(&mut st, &local, &[0]);
        // Step 1 mouse click on Continue advances to Step 2
        let area = Rect::new(0, 0, 100, 30);
        let (_fr, pb, cb) = session_delete_rects(area);
        let click = |r: Rect| event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x + 1,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        };
        let mut calls = 0usize;
        handle_session_delete_mouse_with(&mut st, click(pb), area, |s| {
            calls += 1;
            Ok(crate::session::DeleteSessionReport {
                id: s.id.clone(),
                provider: None,
                removed_paths: vec![],
                removed_db_rows: 0,
                freed_bytes: 0,
            })
        });
        assert_eq!(calls, 0);
        assert_eq!(st.confirm_delete_session.as_ref().unwrap().step, 2);

        // Clicking DELETE on Step 2 before typing "delete" does NOT delete.
        handle_session_delete_mouse_with(&mut st, click(pb), area, |s| {
            calls += 1;
            Ok(crate::session::DeleteSessionReport {
                id: s.id.clone(),
                provider: None,
                removed_paths: vec![],
                removed_db_rows: 0,
                freed_bytes: 0,
            })
        });
        assert_eq!(calls, 0);
        assert!(st.confirm_delete_session.is_some());

        // Clicking Cancel dismisses cleanly.
        handle_session_delete_mouse_with(&mut st, click(cb), area, |_| unreachable!());
        assert!(st.confirm_delete_session.is_none());

        // Esc also cancels on Step 2.
        open_session_delete_confirm(&mut st, &local, &[0]);
        handle_session_delete_key_with(&mut st, KeyCode::Char('y'), KeyModifiers::NONE, |_| unreachable!());
        assert_eq!(st.confirm_delete_session.as_ref().unwrap().step, 2);
        handle_session_delete_key_with(&mut st, KeyCode::Esc, KeyModifiers::NONE, |_| unreachable!());
        assert!(st.confirm_delete_session.is_none());
    }
}
