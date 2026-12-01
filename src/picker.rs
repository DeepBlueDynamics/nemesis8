//! `n8 resume` picker — interactive session selector.
//!
//! When the user runs `n8 resume` without an id, this opens a ratatui list,
//! shows every session annotated with its provider, and returns the one they
//! select. The resume flow then uses that session's id; the existing
//! provider auto-detection (matching path against the registry's
//! session_dirs) handles the rest, so picking an antigravity session works
//! without `--provider antigravity`.

use anyhow::Result;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
        KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen,
        LeaveAlternateScreen,
    },
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph},
    Terminal,
};
use std::io;

use crate::session::SessionInfo;

/// Open a fullscreen list of sessions; return the selected one or None on
/// cancel. Sessions should already be sorted newest-first.
pub fn pick_session(sessions: Vec<SessionInfo>) -> Result<Option<SessionInfo>> {
    if sessions.is_empty() {
        return Ok(None);
    }

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut selected: usize = 0;
    // Live filter state. `/` enters filter mode; typing narrows the list by a
    // case-insensitive substring match on id/provider/workspace/modified. This
    // is an in-memory navigation aid — full transcript content search lives in
    // `n8 sessions <query>`, which doesn't have to stay responsive per-keystroke.
    let mut query = String::new();
    let mut filtering = false;

    let result: Result<Option<SessionInfo>> = (|| {
        loop {
            // Indices into `sessions` that match the current filter.
            let visible: Vec<usize> = if query.is_empty() {
                (0..sessions.len()).collect()
            } else {
                let q = query.to_lowercase();
                sessions
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| row_matches(s, &q))
                    .map(|(i, _)| i)
                    .collect()
            };
            let last = visible.len().saturating_sub(1);
            if selected > last {
                selected = last;
            }

            terminal.draw(|f| {
                let area = f.area();
                let chunks = Layout::vertical([
                    Constraint::Min(1),
                    Constraint::Length(1),
                ])
                .split(area);

                let items: Vec<ListItem> = visible
                    .iter()
                    .map(|&i| ListItem::new(format_row(&sessions[i])))
                    .collect();

                let title = if query.is_empty() {
                    format!("  resume: pick a session ({} total)  ", sessions.len())
                } else {
                    format!(
                        "  resume: /{}  ({}/{})  ",
                        query,
                        visible.len(),
                        sessions.len()
                    )
                };

                let list = List::new(items)
                    .block(Block::default().title(title).borders(Borders::ALL))
                    .highlight_style(
                        Style::default()
                            .bg(Color::Indexed(238))
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )
                    .highlight_symbol("▶ ");

                let mut state = ListState::default();
                if !visible.is_empty() {
                    state.select(Some(selected));
                }
                f.render_stateful_widget(list, chunks[0], &mut state);

                let help = if filtering {
                    Line::from(vec![
                        Span::styled("filter: ", Style::default().fg(Color::Yellow)),
                        Span::styled(
                            format!("{query}▏"),
                            Style::default().fg(Color::White),
                        ),
                        Span::raw("   "),
                        Span::styled("⏎", Style::default().fg(Color::Yellow)),
                        Span::raw(" resume   "),
                        Span::styled("esc", Style::default().fg(Color::Yellow)),
                        Span::raw(" clear filter"),
                    ])
                } else {
                    Line::from(vec![
                        Span::styled("↑↓/jk", Style::default().fg(Color::Yellow)),
                        Span::raw(" select   "),
                        Span::styled("/", Style::default().fg(Color::Yellow)),
                        Span::raw(" filter   "),
                        Span::styled("⏎", Style::default().fg(Color::Yellow)),
                        Span::raw(" resume   "),
                        Span::styled("g/G", Style::default().fg(Color::Yellow)),
                        Span::raw(" top/bottom   "),
                        Span::styled("q/esc", Style::default().fg(Color::Yellow)),
                        Span::raw(" cancel"),
                    ])
                };
                f.render_widget(
                    Paragraph::new(help).style(Style::default().fg(Color::Gray)),
                    chunks[1].inner(Margin::new(1, 0)),
                );
            })?;

            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }

                // Filter mode: printable keys edit the query; navigation +
                // selection still work via the non-character keys below.
                if filtering {
                    match key.code {
                        KeyCode::Esc => {
                            filtering = false;
                            query.clear();
                            selected = 0;
                            continue;
                        }
                        KeyCode::Enter => {
                            filtering = false;
                            continue;
                        }
                        KeyCode::Backspace => {
                            query.pop();
                            selected = 0;
                            continue;
                        }
                        KeyCode::Char(c) => {
                            query.push(c);
                            selected = 0;
                            continue;
                        }
                        _ => {}
                    }
                }

                match key.code {
                    KeyCode::Char('/') if !filtering => filtering = true,
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(None),
                    KeyCode::Up | KeyCode::Char('k') => {
                        selected = selected.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if selected < last {
                            selected += 1;
                        }
                    }
                    KeyCode::PageUp => selected = selected.saturating_sub(10),
                    KeyCode::PageDown => selected = (selected + 10).min(last),
                    KeyCode::Home | KeyCode::Char('g') => selected = 0,
                    KeyCode::End | KeyCode::Char('G') => selected = last,
                    KeyCode::Enter => {
                        if let Some(&i) = visible.get(selected) {
                            return Ok(Some(sessions[i].clone()));
                        }
                    }
                    _ => {}
                }
            }
        }
    })();

    // Always tear down the alt screen even on error.
    disable_raw_mode().ok();
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )
    .ok();
    terminal.show_cursor().ok();

    result
}

/// Outcome of the compact resume overlay (bare `n8 resume`).
pub enum QuickResume {
    /// Launch this — attach (running) or resume (saved), decided per row and
    /// dispatched through the SAME PickAction plumbing as the full picker.
    Pick(PickAction),
    /// Open the full resume/attach picker (filter, new session, the works).
    More,
}

/// One row of the overlay: a live container or a saved session, merged by
/// recency (running = most recent by definition, they're writing NOW).
enum QuickRow {
    Run(RunningAgent),
    Sess(SessionInfo),
}

/// A tight, centered "last 10" overlay — one keystroke back into whatever you
/// were doing, regardless of state: running, suspended, or saved. ↑↓/jk move,
/// 1–9/0 jump, ⏎ or `a` launches (attach vs resume decided for you), m (or ⏎
/// on more…) opens the full picker, q/esc cancels. Deliberately minimal: no
/// filter, no mouse — that's what more… is for.
pub fn pick_resume_quick(
    running: &[RunningAgent],
    sessions: &[SessionInfo],
) -> Result<Option<QuickResume>> {
    if running.is_empty() && sessions.is_empty() {
        return Ok(Some(QuickResume::More)); // nothing to show tightly — go full
    }
    // Running first; then saved sessions minus the ones a running container is
    // actively writing (they'd be duplicates — attach beats resume for those).
    let live_ids: Vec<&str> = running.iter().filter_map(|r| r.session_id.as_deref()).collect();
    let mut rows: Vec<QuickRow> = running.iter().cloned().map(QuickRow::Run).collect();
    rows.extend(
        sessions
            .iter()
            .filter(|s| !live_ids.contains(&s.id.as_str()))
            .take(10usize.saturating_sub(rows.len().min(10)))
            .cloned()
            .map(QuickRow::Sess),
    );
    rows.truncate(10);
    let n = rows.len();

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let _guard = ScreenGuard;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut selected: usize = 0; // 0..n = sessions, n = the more… row
    let result: Result<Option<QuickResume>> = (|| {
        loop {
            terminal.draw(|f| {
                let area = f.area();
                let w = area.width.saturating_sub(4).min(72).max(40);
                let h = ((n as u16) + 4).min(area.height); // rows + more… + borders/title
                let rect = Rect {
                    x: area.x + (area.width.saturating_sub(w)) / 2,
                    y: area.y + (area.height.saturating_sub(h)) / 2,
                    width: w,
                    height: h,
                };
                f.render_widget(Clear, rect);

                let mut items: Vec<ListItem> = rows
                    .iter()
                    .enumerate()
                    .map(|(i, r)| ListItem::new(format_quick_row(i, r, w)))
                    .collect();
                items.push(ListItem::new(Line::from(vec![
                    Span::styled("m ", Style::default().fg(Color::Yellow)),
                    Span::styled(
                        "more…  full picker: filter, new session",
                        Style::default().fg(Color::DarkGray),
                    ),
                ])));

                let list = List::new(items)
                    .block(
                        Block::default()
                            .title("  get back in — ⏎/a or 1–9,0   q close  ")
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(Color::DarkGray)),
                    )
                    .highlight_style(
                        Style::default()
                            .bg(Color::Indexed(238))
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )
                    .highlight_symbol("▶ ");
                let mut state = ListState::default();
                state.select(Some(selected));
                f.render_stateful_widget(list, rect, &mut state);
            })?;

            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => return Ok(None),
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Ok(None)
                    }
                    KeyCode::Up | KeyCode::Char('k') => selected = selected.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => selected = (selected + 1).min(n),
                    KeyCode::Char('m') => return Ok(Some(QuickResume::More)),
                    KeyCode::Char(c @ '0'..='9') => {
                        let idx = if c == '0' { 9 } else { (c as u8 - b'1') as usize };
                        if idx < n {
                            return Ok(Some(QuickResume::Pick(quick_action(&rows[idx]))));
                        }
                    }
                    KeyCode::Enter | KeyCode::Char('a') => {
                        return Ok(if selected == n {
                            Some(QuickResume::More)
                        } else {
                            Some(QuickResume::Pick(quick_action(&rows[selected])))
                        });
                    }
                    _ => {}
                }
            }
        }
    })();
    result
}

/// Map a row to its launch action — attach for live containers, resume (into
/// the original workspace, same as the full picker's plain ⏎) for saved ones.
fn quick_action(row: &QuickRow) -> PickAction {
    match row {
        QuickRow::Run(r) => PickAction::Attach(r.name.clone()),
        QuickRow::Sess(s) => PickAction::Resume { session: s.clone(), current_dir: false },
    }
}

/// One compact row: jump digit, then live (● name state) or saved
/// (short id, provider, age, workspace tail).
fn format_quick_row(i: usize, row: &QuickRow, width: u16) -> Line<'static> {
    let digit = if i == 9 { '0' } else { (b'1' + i as u8) as char };
    match row {
        QuickRow::Run(r) => {
            let uptime = r.uptime.trim_start_matches("Up ").to_string();
            let ws = r
                .workspace
                .as_deref()
                .map(|w| {
                    std::path::Path::new(w)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| w.to_string())
                })
                .unwrap_or_default();
            Line::from(vec![
                Span::styled(format!("{digit} "), Style::default().fg(Color::Yellow)),
                Span::styled("● ", Style::default().fg(Color::Green)),
                Span::styled(format!("{:<18}", r.name), Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
                Span::styled(format!("{:<12}", r.provider), Style::default().fg(Color::Green)),
                Span::raw(format!("{ws}  ")),
                Span::styled(format!("up {uptime}"), Style::default().fg(Color::DarkGray)),
            ])
        }
        QuickRow::Sess(s) => {
            let short: String = s.id.chars().take(8).collect();
            let prov = s.provider.clone().unwrap_or_default();
            let age = humanize_age(s.modified.as_deref());
            // Whatever's left after the fixed columns goes to the workspace tail.
            let fixed = 2 + 2 + 9 + 12 + 9; // digit, dot-slot, short, prov, age
            let ws_room = (width as usize).saturating_sub(fixed + 3);
            let ws_full = s.workspace.clone().unwrap_or_default();
            let ws = std::path::Path::new(&ws_full)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or(ws_full);
            let ws: String = ws.chars().take(ws_room).collect();
            Line::from(vec![
                Span::styled(format!("{digit} "), Style::default().fg(Color::Yellow)),
                Span::raw("  "),
                Span::styled(format!("{short:<9}"), Style::default().fg(Color::Cyan)),
                Span::styled(format!("{prov:<12}"), Style::default().fg(Color::Green)),
                Span::styled(format!("{age:>7}  "), Style::default().fg(Color::DarkGray)),
                Span::raw(ws),
            ])
        }
    }
}

/// "3m" / "2h" / "5d" ago-style age from an RFC3339 timestamp.
fn humanize_age(modified: Option<&str>) -> String {
    let Some(ts) = modified else { return String::new() };
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(ts) else { return String::new() };
    let secs = (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds().max(0);
    match secs {
        0..=59 => "now".to_string(),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// The optional image layers + agent CLIs chosen on the `n8 build` checkbox screen.
pub struct BuildOptions {
    /// LUME search (code search + TI telemetry) baked into the image.
    pub lume: bool,
    pub native: bool,
    /// Rust toolchain (rustup/cargo/rustc) baked system-wide (INCLUDE_RUST).
    pub rust: bool,
    pub gpu: bool,
    pub ffmpeg: bool,
    /// Install the glint terminal-dashboard app (feeds INCLUDE_GLINT).
    pub glint: bool,
    /// Provider names to install (the checked agent CLIs). Feeds INSTALL_PROVIDERS.
    pub providers: Vec<String>,
}

/// Restores the terminal on drop (cooked mode + main screen + cursor), so a
/// panic or early error inside a fullscreen picker can't leave the shell "half
/// in, half out". Create it right after `enable_raw_mode()`; restoring twice on
/// the clean path is harmless.
struct ScreenGuard;

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        disable_raw_mode().ok();
        execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture).ok();
        execute!(io::stdout(), crossterm::cursor::Show).ok();
    }
}

/// Ubuntu-installer-style checkbox screen for a bare `n8 build` on a terminal:
/// toggle the optional heavyweight layers + which agent CLIs to install with
/// space, then ⏎ to start the build. Returns the chosen options, or `None` if
/// the user cancels (esc/q → abort).
pub fn pick_build_options(
    lume: bool,
    native: bool,
    rust: bool,
    gpu: bool,
    ffmpeg: bool,
    glint: bool,
    available_providers: &[String],
) -> Result<Option<BuildOptions>> {
    let initial = crate::config::BuildPrefs {
        lume,
        native,
        rust,
        gpu,
        ffmpeg,
        glint,
        providers: available_providers.to_vec(),
    };
    let mut installable = crate::provider_registry::ProviderRegistry::installable_builtins();
    for p in available_providers {
        if !installable.iter().any(|(n, _)| n == p) {
            installable.push((p.clone(), true));
        }
    }
    installable.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(
        pick_build_options_with_prefs(&initial, &installable, None)?.map(|req| BuildOptions {
            lume: req.prefs.lume,
            native: req.prefs.native,
            rust: req.prefs.rust,
            gpu: req.prefs.gpu,
            ffmpeg: req.prefs.ffmpeg,
            glint: req.prefs.glint,
            providers: req.prefs.providers,
        }),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BuildPickerOutcome {
    Continue,
    Cancel,
    Submit(crate::config::BuildRunRequest),
}

struct BuildPickerState {
    checks: [(&'static str, &'static str, bool); 6],
    rebuilds: [(&'static str, bool); 2],
    provs: Vec<(String, bool)>,
    sel: usize,
    scroll: usize,
    status: Option<String>,
    last_list_rect: Rect,
    last_top_arrow_y: Option<u16>,
    last_bot_arrow_y: Option<u16>,
    last_page_step: usize,
}

impl BuildPickerState {
    fn new(
        initial: &crate::config::BuildPrefs,
        installable_providers: &[(String, bool)],
        initial_note: Option<&str>,
    ) -> Self {
        let checks = [
            ("LUME search", "+35 MB", initial.lume),
            (
                "C/C++ build toolchain — gcc/make + headers (build C / node-gyp, link Rust)",
                "+300 MB",
                initial.native,
            ),
            (
                "Rust toolchain — rustup/cargo/rustc, system-wide (agents can cargo build; pairs with the C toolchain for linking)",
                "+900 MB",
                initial.rust,
            ),
            (
                "NVIDIA GPU support — CUDA runtime + cuDNN (then run with `n8 --gpu`)",
                "+3.6 GB",
                initial.gpu,
            ),
            ("ffmpeg — static build", "+80 MB", initial.ffmpeg),
            (
                "glint — terminal dashboard app (run from New → Type: App)",
                "+15 MB",
                initial.glint,
            ),
        ];
        let rebuilds = [
            ("Update provider CLIs (--pull + bust cache)", false),
            ("Full rebuild (--no-cache --pull)", false),
        ];
        let mut provs: Vec<(String, bool)> = installable_providers
            .iter()
            .map(|(name, _default_build)| {
                let checked = initial.providers.iter().any(|p| p == name);
                (name.clone(), checked)
            })
            .collect();
        let mut status = initial_note
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let has_oc1 = provs.iter().any(|(n, c)| n == "opencode" && *c);
        let has_oc2 = provs.iter().any(|(n, c)| n == "opencode2" && *c);
        if has_oc1 && has_oc2 {
            if let Some(oc2) = provs.iter_mut().find(|(n, _)| n == "opencode2") {
                oc2.1 = false;
            }
            if status.is_none() {
                status = Some("unchecked opencode2 (conflicts with opencode)".to_string());
            }
        }
        Self {
            checks,
            rebuilds,
            provs,
            sel: 0,
            scroll: 0,
            status,
            last_list_rect: Rect::default(),
            last_top_arrow_y: None,
            last_bot_arrow_y: None,
            last_page_step: 8,
        }
    }

    fn start_row(&self) -> usize {
        self.checks.len() + self.rebuilds.len() + self.provs.len()
    }

    fn build_request(&self) -> crate::config::BuildRunRequest {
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
        crate::config::BuildRunRequest {
            prefs,
            update_providers: self.rebuilds[0].1,
            no_cache: self.rebuilds[1].1,
        }
    }

    fn try_submit(&mut self) -> BuildPickerOutcome {
        if !self.provs.iter().any(|(_, c)| *c) {
            self.status = Some("pick at least one agent CLI to install".to_string());
            BuildPickerOutcome::Continue
        } else {
            BuildPickerOutcome::Submit(self.build_request())
        }
    }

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
            let new_val = !self.provs[j].1;
            self.provs[j].1 = new_val;
            if new_val {
                let name = self.provs[j].0.clone();
                if name == "opencode" {
                    if let Some(oc2) = self.provs.iter_mut().find(|(n, _)| n == "opencode2") {
                        if oc2.1 {
                            oc2.1 = false;
                            self.status =
                                Some("unchecked opencode2 (conflicts with opencode)".to_string());
                        }
                    }
                } else if name == "opencode2" {
                    if let Some(oc1) = self.provs.iter_mut().find(|(n, _)| n == "opencode") {
                        if oc1.1 {
                            oc1.1 = false;
                            self.status =
                                Some("unchecked opencode (conflicts with opencode2)".to_string());
                        }
                    }
                }
            }
        }
    }

    /// Build full document lines alongside:
    /// - `line_to_sel`: `Some(sel_idx)` for each selectable row, `None` for spacers/headers
    /// - `sel_to_line`: exact document line index for every `sel` in `0..=start_row()`
    fn build_doc_lines(&self) -> (Vec<Line<'static>>, Vec<Option<usize>>, Vec<usize>) {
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
            Style::default()
                .bg(Color::Green)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD)
        };
        sel_to_line.push(lines.len());
        line_to_sel.push(Some(start_row));
        lines.push(Line::from(Span::styled("  [ Start build ]  ", start_style)));

        (lines, line_to_sel, sel_to_line)
    }

    fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> BuildPickerOutcome {
        if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
            return BuildPickerOutcome::Cancel;
        }
        let last = self.start_row();
        match code {
            KeyCode::Char('q') | KeyCode::Esc => BuildPickerOutcome::Cancel,
            KeyCode::Up | KeyCode::Char('k') => {
                self.sel = self.sel.saturating_sub(1);
                BuildPickerOutcome::Continue
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.sel = (self.sel + 1).min(last);
                BuildPickerOutcome::Continue
            }
            KeyCode::PageUp => {
                let step = self.last_page_step.max(1);
                self.sel = self.sel.saturating_sub(step);
                BuildPickerOutcome::Continue
            }
            KeyCode::PageDown => {
                let step = self.last_page_step.max(1);
                self.sel = (self.sel + step).min(last);
                BuildPickerOutcome::Continue
            }
            KeyCode::Home => {
                self.sel = 0;
                BuildPickerOutcome::Continue
            }
            KeyCode::End => {
                self.sel = last;
                BuildPickerOutcome::Continue
            }
            KeyCode::Char(' ') => {
                if self.sel == last {
                    self.try_submit()
                } else {
                    self.toggle_at(self.sel);
                    BuildPickerOutcome::Continue
                }
            }
            KeyCode::Enter => self.try_submit(),
            _ => BuildPickerOutcome::Continue,
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) -> BuildPickerOutcome {
        let last = self.start_row();
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.sel = self.sel.saturating_sub(1);
                BuildPickerOutcome::Continue
            }
            MouseEventKind::ScrollDown => {
                self.sel = (self.sel + 1).min(last);
                BuildPickerOutcome::Continue
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let rect = self.last_list_rect;
                let within_x = mouse.column >= rect.x
                    && mouse.column < rect.x.saturating_add(rect.width);
                if within_x && self.last_top_arrow_y == Some(mouse.row) {
                    self.sel = self.sel.saturating_sub(1);
                    return BuildPickerOutcome::Continue;
                }
                if within_x && self.last_bot_arrow_y == Some(mouse.row) {
                    self.sel = (self.sel + 1).min(last);
                    return BuildPickerOutcome::Continue;
                }
                if within_x
                    && mouse.row >= rect.y
                    && mouse.row < rect.y.saturating_add(rect.height)
                {
                    let (_, line_to_sel, _) = self.build_doc_lines();
                    let doc_idx = self.scroll + (mouse.row - rect.y) as usize;
                    if let Some(Some(sel_idx)) = line_to_sel.get(doc_idx).copied() {
                        self.sel = sel_idx;
                        if sel_idx == last {
                            return self.try_submit();
                        }
                        self.toggle_at(sel_idx);
                    }
                }
                BuildPickerOutcome::Continue
            }
            _ => BuildPickerOutcome::Continue,
        }
    }

    fn render(&mut self, f: &mut ratatui::Frame) {
        let area = f.area();
        if area.width == 0 || area.height == 0 {
            self.last_list_rect = Rect::default();
            self.last_top_arrow_y = None;
            self.last_bot_arrow_y = None;
            return;
        }

        let last = self.start_row();
        if self.sel > last {
            self.sel = last;
        }

        let h_margin = if area.width > 6 { 2 } else { 0 };
        let v_margin = if area.height >= 10 { 1 } else { 0 };
        let inner = area.inner(Margin::new(h_margin, v_margin));
        if inner.width == 0 || inner.height == 0 {
            self.last_list_rect = Rect::default();
            self.last_top_arrow_y = None;
            self.last_bot_arrow_y = None;
            return;
        }

        let (header_area, body_area, footer_area) = if inner.height >= 7 {
            let chunks = Layout::vertical([
                Constraint::Length(2),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .split(inner);
            (Some(chunks[0]), chunks[1], Some(chunks[2]))
        } else if inner.height >= 4 {
            let chunks = Layout::vertical([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .split(inner);
            (Some(chunks[0]), chunks[1], Some(chunks[2]))
        } else {
            (None, inner, None)
        };

        if let Some(hdr) = header_area {
            if hdr.height >= 2 {
                let sub = match self.status.as_deref().filter(|s| !s.is_empty()) {
                    Some(note) => Line::from(Span::styled(
                        note.to_string(),
                        Style::default().fg(Color::Yellow),
                    )),
                    None => Line::from(Span::styled(
                        "On top of the pulled base image. Toggle what to bake in.",
                        Style::default().fg(Color::Indexed(244)),
                    )),
                };
                f.render_widget(
                    Paragraph::new(vec![
                        Line::from(Span::styled(
                            "n8 build — select image layers",
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                        )),
                        sub,
                    ]),
                    hdr,
                );
            } else {
                let single = match self.status.as_deref().filter(|s| !s.is_empty()) {
                    Some(note) => Line::from(Span::styled(
                        note.to_string(),
                        Style::default().fg(Color::Yellow),
                    )),
                    None => Line::from(Span::styled(
                        "n8 build — select image layers",
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )),
                };
                f.render_widget(Paragraph::new(single), hdr);
            }
        }

        let (lines, _line_to_sel, sel_to_line) = self.build_doc_lines();
        let total_lines = lines.len();
        let target_line = sel_to_line.get(self.sel).copied().unwrap_or(0);
        let avail = body_area.height as usize;

        let (scroll, top_bar, bot_bar, list_h, more_above, more_below) =
            compute_build_viewport(self.scroll, target_line, total_lines, avail);
        self.scroll = scroll;
        self.last_page_step = list_h.max(1);

        let top_offset = u16::from(top_bar);
        self.last_top_arrow_y = top_bar.then_some(body_area.y);
        self.last_bot_arrow_y =
            bot_bar.then_some(body_area.y.saturating_add(top_offset).saturating_add(list_h as u16));

        let list_rect = Rect {
            x: body_area.x,
            y: body_area.y.saturating_add(top_offset),
            width: body_area.width,
            height: list_h as u16,
        };
        self.last_list_rect = list_rect;

        if top_bar {
            let r = Rect {
                x: body_area.x,
                y: body_area.y,
                width: body_area.width,
                height: 1,
            };
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "  ▲ more above",
                    Style::default().fg(Color::Yellow),
                ))),
                r,
            );
        }

        if list_h > 0 && scroll < total_lines {
            let end = (scroll + list_h).min(total_lines);
            let visible_lines: Vec<Line<'static>> = lines[scroll..end].to_vec();
            f.render_widget(Paragraph::new(visible_lines), list_rect);
        }

        if bot_bar {
            if let Some(by) = self.last_bot_arrow_y {
                let r = Rect {
                    x: body_area.x,
                    y: by,
                    width: body_area.width,
                    height: 1,
                };
                f.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        "  ▼ more below",
                        Style::default().fg(Color::Yellow),
                    ))),
                    r,
                );
            }
        } else if avail < 3 && (more_above || more_below) && body_area.width >= 4 {
            // Ultra-tiny 1–2 row terminal: keep full height for the selected item
            // and pin a compact arrow badge on the right edge.
            let badge = match (more_above, more_below) {
                (true, true) => "▲▼",
                (true, false) => " ▲",
                (false, true) => " ▼",
                (false, false) => "",
            };
            let bw = badge.chars().count() as u16;
            let br = Rect {
                x: body_area.x + body_area.width.saturating_sub(bw),
                y: body_area.y,
                width: bw.min(body_area.width),
                height: 1,
            };
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    badge,
                    Style::default().fg(Color::Yellow),
                ))),
                br,
            );
        }

        if let Some(ftr) = footer_area {
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("↑↓", Style::default().fg(Color::Yellow)),
                    Span::raw(" move   "),
                    Span::styled("space", Style::default().fg(Color::Yellow)),
                    Span::raw(" toggle   "),
                    Span::styled("pgup/pgdn", Style::default().fg(Color::Yellow)),
                    Span::raw(" page   "),
                    Span::styled("⏎", Style::default().fg(Color::Yellow)),
                    Span::raw(" start build   "),
                    Span::styled("esc", Style::default().fg(Color::Yellow)),
                    Span::raw(" cancel"),
                ]))
                .style(Style::default().fg(Color::Gray)),
                ftr,
            );
        }
    }
}

/// Compute `(scroll, top_bar, bot_bar, list_h, more_above, more_below)` so that
/// `target` is ALWAYS inside `[scroll, scroll + list_h)` with zero u16/usize
/// underflow at any viewport height (`0..usize::MAX`).
fn compute_build_viewport(
    mut scroll: usize,
    target: usize,
    total_lines: usize,
    avail: usize,
) -> (usize, bool, bool, usize, bool, bool) {
    if avail == 0 || total_lines == 0 {
        return (0, false, false, 0, false, false);
    }
    let target = target.min(total_lines - 1);
    if total_lines <= avail {
        return (0, false, false, total_lines, false, false);
    }
    if avail < 3 {
        let list_h = avail;
        if target < scroll {
            scroll = target;
        } else if target >= scroll + list_h {
            scroll = target + 1 - list_h;
        }
        scroll = scroll.min(total_lines - list_h);
        return (
            scroll,
            false,
            false,
            list_h,
            scroll > 0,
            scroll + list_h < total_lines,
        );
    }

    // avail >= 3 and total_lines > avail: dedicate 1 row to `▲ more above` when
    // scroll > 0 and 1 row to `▼ more below` when items remain below.
    let resolve_bars = |mut s: usize| -> (usize, bool, bool, usize) {
        if s == 0 {
            (0, false, true, avail - 1)
        } else if s + (avail - 1) >= total_lines {
            s = total_lines - (avail - 1);
            (s, true, false, avail - 1)
        } else {
            (s, true, true, avail - 2)
        }
    };

    if target < scroll {
        scroll = target;
    }
    let (mut s, mut top, mut bot, mut h) = resolve_bars(scroll);
    if target >= s + h {
        let h_mid = avail - 2; // >= 1 since avail >= 3
        let needed = (target + 1).saturating_sub(h_mid);
        (s, top, bot, h) = resolve_bars(needed);
    }
    debug_assert!(target >= s && target < s + h);
    (s, top, bot, h, top, bot)
}

/// Interactive `n8 build` layer + provider checkbox picker backed by persisted
/// [`crate::config::BuildPrefs`], ephemeral rebuild cache toggles, viewport
/// scrolling (`▲`/`▼`), and mouse wheel + click support.
pub fn pick_build_options_with_prefs(
    initial: &crate::config::BuildPrefs,
    installable_providers: &[(String, bool)],
    initial_note: Option<&str>,
) -> Result<Option<crate::config::BuildRunRequest>> {
    let mut state = BuildPickerState::new(initial, installable_providers, initial_note);

    enable_raw_mode()?;
    let _guard = ScreenGuard;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let result: Result<Option<crate::config::BuildRunRequest>> = (|| {
        loop {
            terminal.draw(|f| state.render(f))?;

            match event::read()? {
                Event::Key(key) => {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    match state.handle_key(key.code, key.modifiers) {
                        BuildPickerOutcome::Continue => {}
                        BuildPickerOutcome::Cancel => return Ok(None),
                        BuildPickerOutcome::Submit(req) => return Ok(Some(req)),
                    }
                }
                Event::Mouse(mouse) => match state.handle_mouse(mouse) {
                    BuildPickerOutcome::Continue => {}
                    BuildPickerOutcome::Cancel => return Ok(None),
                    BuildPickerOutcome::Submit(req) => return Ok(Some(req)),
                },
                _ => {}
            }
        }
    })();

    disable_raw_mode().ok();
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )
    .ok();
    terminal.show_cursor().ok();
    result
}

/// A running agent container — an attach target in the unified picker.
#[derive(Clone)]
pub struct RunningAgent {
    pub name: String,
    pub provider: String,
    /// Displayable status (theme taxonomy: working / needs-input / …).
    pub state: crate::theme::AgentUiState,
    /// Human-friendly status, e.g. "Up 12 minutes".
    pub uptime: String,
    /// Last line of the container's log (best-effort, may be empty).
    pub last_log: String,
    /// The session id the container is writing, if resolvable (None → "—").
    pub session_id: Option<String>,
    /// Host workspace path, read from the container's /workspace bind mount.
    pub workspace: Option<String>,
    /// The remote gateway this agent lives on (`[[remotes]]` name); `None` for
    /// a container on this machine.
    pub host: Option<String>,
}

/// What the unified resume/attach picker resolved to.
pub enum PickAction {
    /// Attach to a running container by name. (A live process keeps its own
    /// working directory, so there's no dir choice here.)
    Attach(String),
    /// Resume a past session. `current_dir` is true when the user chose to
    /// resume in the directory n8 was launched from (Ctrl+Enter / `.`) rather
    /// than the session's original workspace (plain Enter).
    Resume { session: SessionInfo, current_dir: bool },
    /// Start a brand-new session (home screen's "+ New session" entry).
    New,
}

// One rendered row: a section header (not selectable) or an item indexing
// into the running/sessions slices.
enum Row {
    Header(String),
    New,
    Running(usize),
    Session(usize),
}

/// Unified "resume or attach" picker. Running containers (attach targets) and
/// past sessions (resume targets) appear as two sections in one list; Enter
/// does the right thing for the highlighted row — attach if it's live, resume
/// if it's a past session. `/` filters both sections. Both `n8 resume` and
/// `n8 attach` (no arg) open this.
pub fn pick_agent(
    running: Vec<RunningAgent>,
    sessions: Vec<SessionInfo>,
    show_new: bool,
) -> Result<Option<PickAction>> {
    // The home screen (show_new) always has at least the "+ New session" row,
    // so only bail-empty when this is a pure resume/attach picker.
    if !show_new && running.is_empty() && sessions.is_empty() {
        return Ok(None);
    }

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    // Enable the kitty keyboard protocol if the terminal supports it, so we can
    // tell Ctrl+Enter apart from Enter (legacy terminals send the same byte for
    // both). Where unsupported, `.` is the fallback for "resume in current dir".
    let kitty = matches!(supports_keyboard_enhancement(), Ok(true));
    if kitty {
        let _ = execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut selected: usize = 0; // index into the selectable (non-header) rows
    let mut query = String::new();
    let mut filtering = false;

    let result: Result<Option<PickAction>> = (|| {
        loop {
            let q = query.to_lowercase();
            let run_idx: Vec<usize> = running
                .iter()
                .enumerate()
                .filter(|(_, r)| query.is_empty() || run_matches(r, &q))
                .map(|(i, _)| i)
                .collect();
            let sess_idx: Vec<usize> = sessions
                .iter()
                .enumerate()
                .filter(|(_, s)| query.is_empty() || row_matches(s, &q))
                .map(|(i, _)| i)
                .collect();

            // Build rows grouped by workspace. Each workspace is a header; its
            // running agents (⏎ attach) come first, then its past sessions
            // (⏎ resume). The per-row workspace column is gone — the header
            // carries it now. `/` still filters both, workspace included.
            let mut rows: Vec<Row> = Vec::new();
            // "+ New session" only on the home screen, and only when not
            // filtering (the filter narrows existing agents, not this action).
            if show_new && query.is_empty() {
                rows.push(Row::Header("NEW".to_string()));
                rows.push(Row::New);
            }
            let ws_key = |w: Option<&str>| crate::session::display_workspace(w);
            // Workspace headers, in first-seen order over running-then-sessions,
            // then sorted alphabetically with the unknown bucket ("—") sunk last.
            let mut keys: Vec<String> = Vec::new();
            for &i in &run_idx {
                let k = ws_key(running[i].workspace.as_deref());
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
            for &j in &sess_idx {
                let k = ws_key(sessions[j].workspace.as_deref());
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
            keys.sort_by(|a, b| match (a.as_str(), b.as_str()) {
                ("—", "—") => std::cmp::Ordering::Equal,
                ("—", _) => std::cmp::Ordering::Greater,
                (_, "—") => std::cmp::Ordering::Less,
                _ => a.cmp(b),
            });
            for key in &keys {
                rows.push(Row::Header(key.clone()));
                for &i in &run_idx {
                    if ws_key(running[i].workspace.as_deref()) == *key {
                        rows.push(Row::Running(i));
                    }
                }
                for &j in &sess_idx {
                    if ws_key(sessions[j].workspace.as_deref()) == *key {
                        rows.push(Row::Session(j));
                    }
                }
            }
            let selectable: Vec<usize> = rows
                .iter()
                .enumerate()
                .filter(|(_, r)| !matches!(r, Row::Header(_)))
                .map(|(i, _)| i)
                .collect();
            let last = selectable.len().saturating_sub(1);
            if selected > last {
                selected = last;
            }

            terminal.draw(|f| {
                let area = f.area();
                let chunks =
                    Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(area);

                let items: Vec<ListItem> = rows
                    .iter()
                    .map(|r| match r {
                        Row::Header(h) => ListItem::new(Line::from(Span::styled(
                            h.clone(),
                            Style::default()
                                .fg(Color::Indexed(244))
                                .add_modifier(Modifier::BOLD),
                        ))),
                        Row::New => ListItem::new(Line::from(Span::styled(
                            "+ New session",
                            Style::default()
                                .fg(Color::Green)
                                .add_modifier(Modifier::BOLD),
                        ))),
                        Row::Running(i) => {
                            let mut l = format_running(&running[*i]);
                            l.spans.insert(0, Span::raw("  "));
                            ListItem::new(l)
                        }
                        Row::Session(j) => {
                            let mut l = format_row(&sessions[*j]);
                            l.spans.insert(0, Span::raw("  "));
                            ListItem::new(l)
                        }
                    })
                    .collect();

                let total = running.len() + sessions.len();
                let title = if query.is_empty() {
                    format!("  n8 — resume or attach ({total} agents)  ")
                } else {
                    format!("  n8 — /{}  ({} shown)  ", query, selectable.len())
                };

                let list = List::new(items)
                    .block(Block::default().title(title).borders(Borders::ALL))
                    .highlight_style(
                        Style::default()
                            .bg(Color::Indexed(238))
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )
                    .highlight_symbol("▶ ");

                let mut state = ListState::default();
                if let Some(&rowpos) = selectable.get(selected) {
                    state.select(Some(rowpos));
                }
                f.render_stateful_widget(list, chunks[0], &mut state);

                let help = if filtering {
                    Line::from(vec![
                        Span::styled("filter: ", Style::default().fg(Color::Yellow)),
                        Span::styled(format!("{query}▏"), Style::default().fg(Color::White)),
                        Span::raw("   "),
                        Span::styled("⏎", Style::default().fg(Color::Yellow)),
                        Span::raw(" go   "),
                        Span::styled("esc", Style::default().fg(Color::Yellow)),
                        Span::raw(" clear"),
                    ])
                } else {
                    Line::from(vec![
                        Span::styled("↑↓/jk", Style::default().fg(Color::Yellow)),
                        Span::raw(" move   "),
                        Span::styled("/", Style::default().fg(Color::Yellow)),
                        Span::raw(" filter   "),
                        Span::styled("⏎", Style::default().fg(Color::Yellow)),
                        Span::raw(" attach / resume in its dir   "),
                        Span::styled("^⏎ / .", Style::default().fg(Color::Yellow)),
                        Span::raw(" resume here   "),
                        Span::styled("q", Style::default().fg(Color::Yellow)),
                        Span::raw(" cancel"),
                    ])
                };
                f.render_widget(
                    Paragraph::new(help).style(Style::default().fg(Color::Gray)),
                    chunks[1].inner(Margin::new(1, 0)),
                );
            })?;

            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if filtering {
                    match key.code {
                        KeyCode::Esc => {
                            filtering = false;
                            query.clear();
                            selected = 0;
                            continue;
                        }
                        KeyCode::Enter => {
                            filtering = false;
                            continue;
                        }
                        KeyCode::Backspace => {
                            query.pop();
                            selected = 0;
                            continue;
                        }
                        KeyCode::Char(c) => {
                            query.push(c);
                            selected = 0;
                            continue;
                        }
                        _ => {}
                    }
                }
                match key.code {
                    KeyCode::Char('/') if !filtering => filtering = true,
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(None),
                    KeyCode::Up | KeyCode::Char('k') => selected = selected.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => {
                        if selected < last {
                            selected += 1;
                        }
                    }
                    KeyCode::PageUp => selected = selected.saturating_sub(10),
                    KeyCode::PageDown => selected = (selected + 10).min(last),
                    KeyCode::Home | KeyCode::Char('g') => selected = 0,
                    KeyCode::End | KeyCode::Char('G') => selected = last,
                    // `.` (universal) or Ctrl+Enter (kitty-capable terminals):
                    // resume in the dir n8 was launched from, not the session's.
                    KeyCode::Char('.') if !filtering => {
                        if let Some(act) = resolve(&rows, &selectable, selected, &running, &sessions, true) {
                            return Ok(Some(act));
                        }
                    }
                    KeyCode::Enter => {
                        let current_dir = key.modifiers.contains(KeyModifiers::CONTROL);
                        if let Some(act) = resolve(&rows, &selectable, selected, &running, &sessions, current_dir) {
                            return Ok(Some(act));
                        }
                    }
                    _ => {}
                }
            }
        }
    })();

    if kitty {
        let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
    }
    disable_raw_mode().ok();
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )
    .ok();
    terminal.show_cursor().ok();
    result
}

/// Resolve the highlighted row into a PickAction. `current_dir` only affects
/// session (resume) rows; attach rows ignore it (a live process keeps its dir).
fn resolve(
    rows: &[Row],
    selectable: &[usize],
    selected: usize,
    running: &[RunningAgent],
    sessions: &[SessionInfo],
    current_dir: bool,
) -> Option<PickAction> {
    let rowpos = *selectable.get(selected)?;
    match rows.get(rowpos)? {
        Row::New => Some(PickAction::New),
        Row::Running(i) => Some(PickAction::Attach(running[*i].name.clone())),
        Row::Session(j) => Some(PickAction::Resume {
            session: sessions[*j].clone(),
            current_dir,
        }),
        Row::Header(_) => None,
    }
}

fn run_matches(r: &RunningAgent, q: &str) -> bool {
    r.name.to_lowercase().contains(q)
        || r.provider.to_lowercase().contains(q)
        || r.last_log.to_lowercase().contains(q)
        || r.workspace.as_deref().unwrap_or("").to_lowercase().contains(q)
}

fn format_running(r: &RunningAgent) -> Line<'static> {
    let log: String = r.last_log.chars().take(60).collect();
    Line::from(vec![
        Span::styled(format!("{:<16}  ", r.name), Style::default().fg(Color::Cyan)),
        Span::styled(
            format!("{:<10}  ", r.provider),
            Style::default().fg(Color::Green),
        ),
        Span::styled(
            format!("{:<14}  ", r.uptime),
            Style::default().fg(Color::Gray),
        ),
        Span::styled(
            if log.is_empty() {
                String::new()
            } else {
                format!("› {log}")
            },
            Style::default().fg(Color::DarkGray),
        ),
    ])
}

/// Does this session match the (already-lowercased) filter query? Matches the
/// same fields the row displays: id, provider, workspace, modified timestamp.
fn row_matches(s: &SessionInfo, q: &str) -> bool {
    s.id.to_lowercase().contains(q)
        || s.provider.as_deref().unwrap_or("").to_lowercase().contains(q)
        || s.workspace.as_deref().unwrap_or("").to_lowercase().contains(q)
        || s.modified.as_deref().unwrap_or("").to_lowercase().contains(q)
}

fn format_row(s: &SessionInfo) -> Line<'static> {
    let provider = s.provider.clone().unwrap_or_else(|| "-".into());
    let started = crate::session::compact_time(s.created.as_deref());
    let ran = crate::session::duration_str(s.created.as_deref(), s.modified.as_deref());
    let size = format_size(s.size_bytes);
    // First 8 of the session id — the workspace lives in the group header now,
    // and a saved session carries no container name to show in its place.
    let short_id: String = s.id.chars().take(8).collect();

    Line::from(vec![
        Span::styled(format!("{short_id:<10}  "), Style::default().fg(Color::Cyan)),
        Span::styled(format!("{provider:<12}  "), Style::default().fg(Color::Green)),
        Span::raw(format!("{started:<12}  ")),
        Span::styled(format!("{ran:>6}  "), Style::default().fg(Color::Indexed(244))),
        Span::styled(format!("{size:>9}  "), Style::default().fg(Color::Gray)),
    ])
}

fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod build_picker_tests {
    use super::*;
    use crate::config::BuildPrefs;
    use crate::provider_registry::ProviderRegistry;
    use ratatui::backend::TestBackend;

    fn render_buffer(state: &mut BuildPickerState, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(w, h);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| state.render(f)).unwrap();
        term.backend().buffer().clone()
    }

    fn buffer_text(buf: &ratatui::buffer::Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area.height {
            let mut row = String::new();
            for x in 0..buf.area.width {
                row.push_str(buf[(x, y)].symbol());
            }
            out.push_str(row.trim_end());
            out.push('\n');
        }
        out
    }

    fn find_row_containing(buf: &ratatui::buffer::Buffer, needle: &str) -> Option<u16> {
        for y in 0..buf.area.height {
            let mut row = String::new();
            for x in 0..buf.area.width {
                row.push_str(buf[(x, y)].symbol());
            }
            if row.contains(needle) {
                return Some(y);
            }
        }
        None
    }

    #[test]
    fn short_18_row_terminal_scrolls_through_all_providers_to_start_build() {
        let initial = BuildPrefs::default_first_run();
        let installable = ProviderRegistry::installable_builtins();
        let mut state = BuildPickerState::new(&initial, &installable, Some("seeded from workspace"));

        // Initial render at 80x18 (Wittering Mosquito repro): shows initial note + ▼ indicator.
        let buf0 = render_buffer(&mut state, 80, 18);
        let txt0 = buffer_text(&buf0);
        assert!(txt0.contains("seeded from workspace"), "initial note shown:\n{txt0}");
        assert!(txt0.contains("▼ more below"), "overflow below shown:\n{txt0}");
        assert!(
            !txt0.contains("[ Start build ]"),
            "Start build starts below fold on 18-row terminal:\n{txt0}"
        );

        // Walk Down step-by-step all the way to [ Start build ], verifying that every
        // target item scrolls into the visible viewport when selected.
        let mut saw_hax = false;
        let mut saw_opencode = false;
        let mut saw_opencode2_hint = false;
        let mut saw_sakana = false;

        let last = state.start_row();
        for expected_sel in 0..=last {
            assert_eq!(state.sel, expected_sel);
            let buf = render_buffer(&mut state, 80, 18);
            let txt = buffer_text(&buf);

            if expected_sel >= 8 && expected_sel < last {
                let prov_name = &state.provs[expected_sel - 8].0;
                assert!(
                    txt.contains(prov_name),
                    "selected provider `{prov_name}` (sel={expected_sel}) must be visible:\n{txt}"
                );
                if prov_name == "hax" {
                    saw_hax = true;
                }
                if prov_name == "opencode" {
                    saw_opencode = true;
                }
                if prov_name == "opencode2" {
                    assert!(
                        txt.contains("(opt-in 2.x; conflicts with opencode)"),
                        "opencode2 hint visible:\n{txt}"
                    );
                    saw_opencode2_hint = true;
                }
                if prov_name == "sakana" {
                    saw_sakana = true;
                }
            } else if expected_sel == last {
                assert!(
                    txt.contains("[ Start build ]"),
                    "Start build button visible when selected:\n{txt}"
                );
                assert!(
                    txt.contains("▲ more above"),
                    "more-above arrow shown at bottom of list:\n{txt}"
                );
                assert!(
                    !txt.contains("▼ more below"),
                    "more-below arrow hidden at bottom of list:\n{txt}"
                );
            }

            if expected_sel < last {
                assert_eq!(
                    state.handle_key(KeyCode::Down, KeyModifiers::NONE),
                    BuildPickerOutcome::Continue
                );
            }
        }

        assert!(saw_hax && saw_opencode && saw_opencode2_hint && saw_sakana);

        // Space or Enter on [ Start build ] submits.
        match state.handle_key(KeyCode::Char(' '), KeyModifiers::NONE) {
            BuildPickerOutcome::Submit(req) => {
                assert_eq!(req.prefs, BuildPrefs::default_first_run());
                assert!(!req.update_providers);
                assert!(!req.no_cache);
            }
            other => panic!("expected Submit, got {other:?}"),
        }
    }

    #[test]
    fn ultra_short_8_row_and_tiny_terminals_never_panic_and_keep_selection_visible() {
        let initial = BuildPrefs::default_first_run();
        let installable = ProviderRegistry::installable_builtins();

        // Test 80x8 across every selectable index.
        let mut state = BuildPickerState::new(&initial, &installable, None);
        let last = state.start_row();
        for i in 0..=last {
            state.sel = i;
            let buf = render_buffer(&mut state, 80, 8);
            let txt = buffer_text(&buf);
            if i == last {
                assert!(txt.contains("[ Start build ]"), "80x8 start visible:\n{txt}");
            } else if i >= 8 {
                let prov = &state.provs[i - 8].0;
                assert!(txt.contains(prov), "80x8 provider `{prov}` visible:\n{txt}");
            }
        }

        // Degenerate heights down to 80x5, 80x4, 80x2, 80x1, and 0x0 must never underflow or panic.
        for &(w, h) in &[(80, 5), (80, 4), (80, 2), (80, 1), (10, 3), (0, 0)] {
            let mut tiny = BuildPickerState::new(&initial, &installable, Some("note"));
            for i in [0, 5, 7, 12, last] {
                tiny.sel = i;
                let _ = render_buffer(&mut tiny, w, h);
            }
        }
    }

    #[test]
    fn mouse_click_on_scrolled_list_toggles_exact_visible_row_and_submits_start() {
        let initial = BuildPrefs::default_first_run();
        let installable = ProviderRegistry::installable_builtins();
        let mut state = BuildPickerState::new(&initial, &installable, None);

        let _ = render_buffer(&mut state, 80, 18);

        // Scroll down with mouse wheel until `opencode2` is visible on screen (scroll > 0).
        let oc2_sel = 8 + state
            .provs
            .iter()
            .position(|(n, _)| n == "opencode2")
            .expect("opencode2 present");
        while state.sel < oc2_sel {
            let ev = MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 10,
                row: 8,
                modifiers: KeyModifiers::NONE,
            };
            assert_eq!(state.handle_mouse(ev), BuildPickerOutcome::Continue);
        }
        let buf = render_buffer(&mut state, 80, 18);
        assert!(state.scroll > 0, "list must be scrolled");
        let oc2_row = find_row_containing(&buf, "opencode2").expect("opencode2 row visible");

        // Click on a section header / blank row if visible, and outside list_rect (row 0): must not misfire.
        let before_provs = state.provs.clone();
        let outside_click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(state.handle_mouse(outside_click), BuildPickerOutcome::Continue);
        assert_eq!(state.provs, before_provs);

        if let Some(hdr_row) = find_row_containing(&buf, "Agent CLIs to install") {
            let hdr_click = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 10,
                row: hdr_row,
                modifiers: KeyModifiers::NONE,
            };
            assert_eq!(state.handle_mouse(hdr_click), BuildPickerOutcome::Continue);
            assert_eq!(state.provs, before_provs, "clicking header must not toggle anything");
        }

        // Click directly on the rendered `opencode2` screen row — must toggle `opencode2` ON
        // (and auto-uncheck `opencode`), never off-by-scroll.
        let click_oc2 = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: oc2_row,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(state.handle_mouse(click_oc2), BuildPickerOutcome::Continue);
        assert!(
            state.provs.iter().find(|(n, _)| n == "opencode2").unwrap().1,
            "clicked opencode2 must now be checked"
        );
        assert!(
            !state.provs.iter().find(|(n, _)| n == "opencode").unwrap().1,
            "opencode must auto-uncheck when opencode2 is checked"
        );

        // Jump to End, render, and click `[ Start build ]` to submit.
        state.handle_key(KeyCode::End, KeyModifiers::NONE);
        let buf_end = render_buffer(&mut state, 80, 18);
        let start_y = find_row_containing(&buf_end, "[ Start build ]").expect("Start build visible");
        let click_start = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: start_y,
            modifiers: KeyModifiers::NONE,
        };
        match state.handle_mouse(click_start) {
            BuildPickerOutcome::Submit(req) => {
                assert!(req.prefs.providers.contains(&"opencode2".to_string()));
                assert!(!req.prefs.providers.contains(&"opencode".to_string()));
            }
            other => panic!("expected Submit from clicking Start build, got {other:?}"),
        }
    }

    #[test]
    fn opencode_and_opencode2_mutual_exclusion_and_ephemeral_rebuild_flags() {
        let initial = BuildPrefs::default_first_run();
        let installable = ProviderRegistry::installable_builtins();
        let mut state = BuildPickerState::new(&initial, &installable, None);

        let oc1_idx = 8 + state.provs.iter().position(|(n, _)| n == "opencode").unwrap();
        let oc2_idx = 8 + state.provs.iter().position(|(n, _)| n == "opencode2").unwrap();

        // Initially opencode is checked, opencode2 is unchecked.
        assert!(state.provs[oc1_idx - 8].1);
        assert!(!state.provs[oc2_idx - 8].1);

        // Toggle opencode2 ON -> opencode auto-unchecks + status note set.
        state.sel = oc2_idx;
        state.handle_key(KeyCode::Char(' '), KeyModifiers::NONE);
        assert!(state.provs[oc2_idx - 8].1);
        assert!(!state.provs[oc1_idx - 8].1);
        assert_eq!(
            state.status.as_deref(),
            Some("unchecked opencode (conflicts with opencode2)")
        );

        // Toggle opencode ON -> opencode2 auto-unchecks + status note flips.
        state.sel = oc1_idx;
        state.handle_key(KeyCode::Char(' '), KeyModifiers::NONE);
        assert!(state.provs[oc1_idx - 8].1);
        assert!(!state.provs[oc2_idx - 8].1);
        assert_eq!(
            state.status.as_deref(),
            Some("unchecked opencode2 (conflicts with opencode)")
        );

        // Toggle both ephemeral rebuild flags ON (indices 6 and 7).
        state.sel = 6;
        state.handle_key(KeyCode::Char(' '), KeyModifiers::NONE);
        state.sel = 7;
        state.handle_key(KeyCode::Char(' '), KeyModifiers::NONE);

        match state.handle_key(KeyCode::Enter, KeyModifiers::NONE) {
            BuildPickerOutcome::Submit(req) => {
                assert!(req.update_providers);
                assert!(req.no_cache);
                assert!(req.prefs.providers.contains(&"opencode".to_string()));
                assert!(!req.prefs.providers.contains(&"opencode2".to_string()));
            }
            other => panic!("expected Submit, got {other:?}"),
        }
    }

    #[test]
    fn empty_provider_selection_blocks_submit_with_clear_note() {
        let initial = BuildPrefs::default_first_run();
        let installable = ProviderRegistry::installable_builtins();
        let mut state = BuildPickerState::new(&initial, &installable, None);
        for (_, checked) in &mut state.provs {
            *checked = false;
        }

        // Enter, Space on Start build, and left-click on Start build all stay open with note.
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            BuildPickerOutcome::Continue
        );
        assert_eq!(
            state.status.as_deref(),
            Some("pick at least one agent CLI to install")
        );

        state.status = None;
        state.sel = state.start_row();
        assert_eq!(
            state.handle_key(KeyCode::Char(' '), KeyModifiers::NONE),
            BuildPickerOutcome::Continue
        );
        assert_eq!(
            state.status.as_deref(),
            Some("pick at least one agent CLI to install")
        );

        let buf = render_buffer(&mut state, 80, 18);
        assert!(buffer_text(&buf).contains("pick at least one agent CLI to install"));
        let start_y = find_row_containing(&buf, "[ Start build ]").unwrap();
        state.status = None;
        let click_start = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: start_y,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(state.handle_mouse(click_start), BuildPickerOutcome::Continue);
        assert_eq!(
            state.status.as_deref(),
            Some("pick at least one agent CLI to install")
        );

        // Re-checking one provider allows submission.
        state.provs[0].1 = true;
        assert!(matches!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            BuildPickerOutcome::Submit(_)
        ));
    }
}
