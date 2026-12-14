use super::attach::run as run_attached;
use super::{Phase, Request, Response, Row, Spec, View, call, label};
use crate::config::UserConfig;
use crate::paths::{Paths, find_workspace, home_dir};
use crate::team::Beat;
use crate::term::clean;
use crate::tui::render::TranscriptPreview;
use crate::tui::theme::Theme;
use crate::tui::{TICK, theme_selected};
use anyhow::{Context, Result, bail, ensure};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::fs::read_dir;
use std::io::{IsTerminal, stdin, stdout};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const CATALOG_REFRESH: Duration = Duration::from_millis(500);

struct ScreenGuard;

impl ScreenGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        execute!(stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
        Ok(guard)
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), DisableBracketedPaste, LeaveAlternateScreen, Show);
    }
}

pub(super) fn run(paths: &Paths, workspace: &Path) -> Result<()> {
    ensure!(
        stdin().is_terminal() && stdout().is_terminal(),
        "the session switcher needs a terminal on stdin and stdout"
    );
    let user = UserConfig::load(&paths.user_config())?;
    let mut switcher = Switcher {
        theme: theme_selected(&user).unwrap_or_default(),
        preview_options: (
            user.ui.show_reasoning.unwrap_or(true),
            user.ui.expand_tools.unwrap_or(false),
        ),
        ..Switcher::default()
    };
    loop {
        let Some((id, transcripts)) = switcher.run(paths, workspace)? else {
            return Ok(());
        };
        if let Err(error) = run_attached(paths, id, transcripts) {
            switcher.status = format!("could not attach: {error:#}");
        }
    }
}

#[derive(Default)]
struct Switcher {
    rows: Vec<Row>,
    selected: Option<String>,
    view: Option<View>,
    transcript: Option<TranscriptPreview>,
    theme: Theme,
    preview_options: (bool, bool),
    spinner: usize,
    inbox: bool,
    scroll: usize,
    page_height: usize,
    command: Option<CommandLine>,
    delete: Option<(String, String)>,
    browser: Option<WorkspaceBrowser>,
    status: String,
    connection_error: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Intent {
    Stay,
    Quit,
    Refresh,
    Preview,
    Open { transcripts: bool },
    BrowseWorkspaces,
    ChooseWorkspace,
    Submit,
    Delete(String),
}

enum SidebarEntry<'a> {
    Heading(Option<&'a str>),
    Session(&'a Row),
}

fn needs_attention(phase: &Phase) -> bool {
    matches!(
        phase,
        Phase::Waiting
            | Phase::Finished
            | Phase::TurnInterrupted
            | Phase::TurnFailed
            | Phase::Interrupted
            | Phase::Failed
    )
}

const STATUS_ICON: &str = "●";

fn style_text(theme: &Theme) -> Style {
    Style::new().fg(theme.text)
}

fn style_muted(theme: &Theme) -> Style {
    Style::new().fg(theme.muted)
}

fn style_title(theme: &Theme) -> Style {
    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
}

fn style_border(theme: &Theme) -> Style {
    Style::new().fg(theme.border)
}

fn style_selected(theme: &Theme) -> Style {
    Style::new().fg(theme.selection_fg).bg(theme.selected_bg)
}

fn status_color(theme: &Theme, phase: &Phase) -> Color {
    match phase {
        Phase::Running => theme.success,
        Phase::Finished => theme.accent,
        Phase::Starting
        | Phase::Waiting
        | Phase::TurnInterrupted
        | Phase::Stopping
        | Phase::Interrupted => theme.warning,
        Phase::TurnFailed | Phase::Failed => theme.error,
        Phase::Idle | Phase::Stopped => theme.muted,
    }
}

fn session_line(row: &Row, selected: bool, theme: &Theme) -> Line<'static> {
    let pointer = if selected { ">" } else { " " };
    let base = if selected {
        style_selected(theme)
    } else {
        style_text(theme)
    };
    Line::from(vec![
        Span::styled(format!("{pointer} "), base),
        Span::styled(STATUS_ICON, base.fg(status_color(theme, &row.phase))),
        Span::styled(format!(" {}", safe_inline(&row.spec.name)), base),
    ])
}

fn phase_label(phase: &Phase) -> &'static str {
    match phase {
        Phase::Starting => "starting",
        Phase::Idle => "idle",
        Phase::Running => "running",
        Phase::Waiting => "waiting",
        Phase::Finished => "finished",
        Phase::TurnInterrupted => "turn interrupted",
        Phase::TurnFailed => "turn failed",
        Phase::Stopping => "stopping",
        Phase::Stopped => "stopped",
        Phase::Interrupted => "interrupted",
        Phase::Failed => "failed",
    }
}

impl Switcher {
    fn run(&mut self, paths: &Paths, workspace: &Path) -> Result<Option<(String, bool)>> {
        self.refresh(paths);
        let _screen = ScreenGuard::enter().context("entering the session switcher")?;
        let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
        let mut catalog_at = Instant::now();
        let mut preview_at = catalog_at;
        let animation_started = catalog_at;
        loop {
            if catalog_at.elapsed() >= CATALOG_REFRESH {
                self.refresh(paths);
                catalog_at = Instant::now();
                preview_at = catalog_at;
            } else if self.watches_preview() && preview_at.elapsed() >= TICK {
                self.refresh_preview(paths);
                preview_at = Instant::now();
            }
            self.spinner = (animation_started.elapsed().as_millis() / TICK.as_millis()) as usize;
            terminal.draw(|frame| self.draw(frame))?;
            let mut wait = CATALOG_REFRESH.saturating_sub(catalog_at.elapsed());
            if self.watches_preview() {
                wait = wait.min(TICK.saturating_sub(preview_at.elapsed()));
            }
            if !event::poll(wait)? {
                continue;
            }
            match event::read()? {
                Event::Key(key) => match self.key(key) {
                    Intent::Stay => {}
                    Intent::Quit => return Ok(None),
                    Intent::Refresh => {
                        self.refresh(paths);
                        catalog_at = Instant::now();
                        preview_at = catalog_at;
                    }
                    Intent::Preview => {
                        self.refresh_preview(paths);
                        preview_at = Instant::now();
                    }
                    Intent::Open { transcripts } => match self.open(paths) {
                        Ok(id) => return Ok(Some((id, transcripts))),
                        Err(error) => self.status = format!("{error:#}"),
                    },
                    Intent::BrowseWorkspaces => {
                        self.status.clear();
                        match WorkspaceBrowser::open(workspace.to_path_buf()) {
                            Ok(browser) => self.browser = Some(browser),
                            Err(error) => self.status = format!("{error:#}"),
                        }
                    }
                    Intent::ChooseWorkspace => {
                        if let Err(error) = self.choose_workspace() {
                            self.status = format!("{error:#}");
                        }
                    }
                    Intent::Delete(id) => {
                        self.status = match call(paths, Request::Delete { id }) {
                            Ok(Response::Ok) => "session removed; saved transcripts kept".into(),
                            Ok(_) => "unexpected response to session delete request".into(),
                            Err(error) => format!("{error:#}"),
                        };
                        self.refresh(paths);
                        catalog_at = Instant::now();
                        preview_at = catalog_at;
                    }
                    Intent::Submit => match self.submit(paths, workspace) {
                        Ok(()) => {
                            self.command = None;
                            self.browser = None;
                            self.refresh(paths);
                            catalog_at = Instant::now();
                            preview_at = catalog_at;
                        }
                        Err(error) => self.status = format!("{error:#}"),
                    },
                },
                Event::Paste(text) => {
                    if let Some(command) = &mut self.command {
                        command.paste(&text);
                    }
                }
                _ => {}
            }
        }
    }

    fn visible(&self) -> impl Iterator<Item = &Row> {
        self.rows
            .iter()
            .filter(|row| !self.inbox || needs_attention(&row.phase))
    }

    fn sidebar_entries(&self) -> Vec<SidebarEntry<'_>> {
        let mut entries = Vec::new();
        let mut previous_group = None;
        for row in self.visible() {
            let group = row.spec.project.as_deref();
            if previous_group != Some(group) {
                entries.push(SidebarEntry::Heading(group));
                previous_group = Some(group);
            }
            entries.push(SidebarEntry::Session(row));
        }
        entries
    }

    fn selected_row(&self) -> Option<&Row> {
        self.visible()
            .find(|row| Some(&row.id) == self.selected.as_ref())
    }

    fn select(&mut self, id: Option<String>) {
        if id != self.selected {
            self.selected = id;
            self.view = None;
            self.transcript = None;
            self.scroll = 0;
        }
    }

    fn refresh(&mut self, paths: &Paths) {
        self.connection_error = self.fetch(paths).err().map(|e| format!("{e:#}"));
    }

    fn watches_preview(&self) -> bool {
        self.browser.is_none()
            && self.connection_error.is_none()
            && self
                .view
                .as_ref()
                .map(|view| &view.row)
                .or_else(|| self.selected_row())
                .is_some_and(|row| row.phase.live())
    }

    fn refresh_preview(&mut self, paths: &Paths) {
        self.connection_error = self.fetch_view(paths).err().map(|e| format!("{e:#}"));
    }

    fn fetch(&mut self, paths: &Paths) -> Result<()> {
        let Response::List(rows) = call(paths, Request::List)? else {
            bail!("unexpected response to session list request");
        };
        self.update_rows(rows);
        self.fetch_view(paths)
    }

    fn update_rows(&mut self, mut rows: Vec<Row>) {
        rows.sort_by(|a, b| {
            (&a.spec.project, &a.spec.workspace, &a.spec.name).cmp(&(
                &b.spec.project,
                &b.spec.workspace,
                &b.spec.name,
            ))
        });
        self.rows = rows;
        self.keep_selection();
    }

    fn keep_selection(&mut self) {
        if self.selected_row().is_none() {
            let first = self.visible().next().map(|row| row.id.clone());
            self.select(first);
        }
    }

    fn fetch_view(&mut self, paths: &Paths) -> Result<()> {
        let previous = self.view.take();
        let Some(id) = &self.selected else {
            return Ok(());
        };
        let Response::View(view) = call(paths, Request::View { id: id.clone() })? else {
            bail!("unexpected response to session view request");
        };
        ensure!(
            view.row.id == *id,
            "received a view for a different session"
        );
        if !previous
            .is_some_and(|previous| previous.beats == view.beats && previous.lines == view.lines)
        {
            let beats = if view.beats.is_empty() {
                if view.lines.is_empty() {
                    Vec::new()
                } else {
                    vec![Beat::Text(clean(&view.lines.join("\n")))]
                }
            } else {
                view.beats.clone()
            };
            if beats.is_empty() {
                self.transcript = None;
            } else if let Some(transcript) = &mut self.transcript {
                transcript.update(beats);
            } else {
                self.transcript = Some(TranscriptPreview::new(beats));
            }
        }
        self.view = Some(*view);
        Ok(())
    }

    fn cycle(&mut self, forward: bool) {
        let rows: Vec<&Row> = self.visible().collect();
        if rows.is_empty() {
            return;
        }
        let at = rows
            .iter()
            .position(|row| Some(&row.id) == self.selected.as_ref());
        let next = match (at, forward) {
            (Some(at), true) => (at + 1) % rows.len(),
            (Some(at), false) => at.checked_sub(1).unwrap_or(rows.len() - 1),
            (None, true) => 0,
            (None, false) => rows.len() - 1,
        };
        self.select(Some(rows[next].id.clone()));
    }

    fn key(&mut self, key: KeyEvent) -> Intent {
        if key.kind == KeyEventKind::Release {
            return Intent::Stay;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Intent::Quit;
        }
        if key.modifiers == KeyModifiers::CONTROL
            && key.code == KeyCode::Char('u')
            && let Some(command) = &mut self.command
        {
            command.text.clear();
            command.cursor = 0;
            return Intent::Stay;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Intent::Stay;
        }
        if let Some((id, _)) = self.delete.take() {
            return if key.kind == KeyEventKind::Press
                && key.modifiers.is_empty()
                && key.code == KeyCode::Char('y')
            {
                Intent::Delete(id)
            } else {
                Intent::Stay
            };
        }
        if let Some(command) = &mut self.command {
            match key.code {
                KeyCode::Esc => {
                    self.command = None;
                    self.status.clear();
                }
                KeyCode::Enter if key.kind == KeyEventKind::Press => {
                    return if matches!(command.editor, Editor::Workspace) {
                        Intent::ChooseWorkspace
                    } else {
                        Intent::Submit
                    };
                }
                _ => command.key(key.code),
            }
            return Intent::Stay;
        }
        if self.browser.is_some() {
            return self.browser_key(key);
        }
        match key.code {
            KeyCode::Char('q') => return Intent::Quit,
            KeyCode::Enter | KeyCode::Char('t')
                if key.kind == KeyEventKind::Press && self.selected.is_some() =>
            {
                self.status.clear();
                return Intent::Open {
                    transcripts: key.code == KeyCode::Char('t'),
                };
            }
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(self.page_height.max(1)),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(self.page_height.max(1)),
            KeyCode::Home => self.scroll = usize::MAX,
            KeyCode::End => self.scroll = 0,
            KeyCode::Down | KeyCode::Tab => {
                self.cycle(true);
                return Intent::Preview;
            }
            KeyCode::Up | KeyCode::BackTab => {
                self.cycle(false);
                return Intent::Preview;
            }
            KeyCode::Char('i') if key.kind == KeyEventKind::Press => {
                self.inbox = !self.inbox;
                self.keep_selection();
                return Intent::Refresh;
            }
            KeyCode::Char('n') if key.kind == KeyEventKind::Press => {
                return Intent::BrowseWorkspaces;
            }
            KeyCode::Char('/') if key.kind == KeyEventKind::Press => self.edit(Editor::Command),
            KeyCode::Char('r') if key.kind == KeyEventKind::Press => {
                self.edit_session(SessionEdit::Rename);
            }
            KeyCode::Char('d') if key.kind == KeyEventKind::Press => {
                if let Some(row) = self.selected_row() {
                    if row.phase.live() {
                        self.status = "stop the session first: press / and enter stop".into();
                    } else {
                        self.delete = Some((row.id.clone(), safe_inline(&row.spec.name)));
                        self.status.clear();
                    }
                }
            }
            KeyCode::Char('g') if key.kind == KeyEventKind::Press => {
                self.edit_session(SessionEdit::Group);
            }
            _ => {}
        }
        Intent::Stay
    }

    fn edit(&mut self, editor: Editor) {
        self.command = Some(CommandLine::new("", self.selected.clone(), editor));
        self.status.clear();
    }

    fn browser_key(&mut self, key: KeyEvent) -> Intent {
        let Some(browser) = &mut self.browser else {
            return Intent::Stay;
        };
        match key.code {
            KeyCode::Esc => {
                self.browser = None;
                self.status.clear();
                return Intent::Stay;
            }
            KeyCode::Char('p') if key.kind == KeyEventKind::Press => {
                self.edit(Editor::Workspace);
                return Intent::Stay;
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                if !browser.parent_selected() {
                    return Intent::ChooseWorkspace;
                }
                self.status = browser
                    .parent()
                    .err()
                    .map_or_else(String::new, |e| format!("{e:#}"));
            }
            KeyCode::Up => browser.selected = browser.selected.saturating_sub(1),
            KeyCode::Down => browser.selected = (browser.selected + 1).min(browser.last_row()),
            KeyCode::Home => browser.selected = 0,
            KeyCode::End => browser.selected = browser.last_row(),
            KeyCode::Left | KeyCode::Backspace => {
                self.status = browser
                    .parent()
                    .err()
                    .map_or_else(String::new, |e| format!("{e:#}"));
            }
            KeyCode::Right => {
                self.status = browser
                    .descend()
                    .err()
                    .map_or_else(String::new, |e| format!("{e:#}"));
            }
            _ => return Intent::Stay,
        }
        Intent::Stay
    }

    fn choose_workspace(&mut self) -> Result<()> {
        let browser = self
            .browser
            .as_ref()
            .context("open the workspace browser first")?;
        let workspace = if let Some(command) = &self.command {
            resolve_workspace(&browser.directory, command.value().trim())?
        } else {
            resolve_workspace(browser.selected_path(), "")?
        };
        self.edit(Editor::Start(workspace));
        Ok(())
    }

    fn edit_session(&mut self, edit: SessionEdit) {
        let Some(row) = self.selected_row() else {
            self.status = "select a session first".into();
            return;
        };
        let initial = match edit {
            SessionEdit::Rename => &row.spec.name,
            SessionEdit::Group => row.spec.project.as_deref().unwrap_or_default(),
        };
        self.command = Some(CommandLine::new(
            &safe_inline(initial),
            Some(row.id.clone()),
            Editor::Label(edit),
        ));
        self.status.clear();
    }

    fn open(&mut self, paths: &Paths) -> Result<String> {
        self.fetch_view(paths)?;
        let row = &self.view.as_ref().context("select a session first")?.row;
        if row.phase.live() {
            Ok(row.id.clone())
        } else {
            resume(paths, row.id.clone())
        }
    }

    fn submit(&mut self, paths: &Paths, workspace: &Path) -> Result<()> {
        let command = self.command.as_ref().context("enter a command first")?;
        if let Editor::Label(edit) = command.editor {
            let request = edit.request(command)?;
            ensure!(
                matches!(call(paths, request)?, Response::Ok),
                "unexpected response to session edit request"
            );
            self.status = match edit {
                SessionEdit::Rename => "session renamed",
                SessionEdit::Group => "session group updated",
            }
            .into();
            return Ok(());
        }
        let text = command.value();
        if let Editor::Start(workspace) = &command.editor {
            return self.start(paths, workspace.clone(), &text, None);
        }
        let (verb, arg) = split_word(text.trim());
        match verb {
            "start" | "start-with" => {
                let (profile, name) = if verb == "start-with" {
                    let (profile, name) = split_word(arg);
                    ensure!(!profile.is_empty(), "usage: start-with PROFILE NAME");
                    (Some(profile.to_owned()), name)
                } else {
                    (None, arg)
                };
                self.start(paths, workspace.to_path_buf(), name, profile)?;
            }
            "resume" if arg.is_empty() => {
                let id = resume(paths, command.target()?)?;
                self.inbox = false;
                self.select(Some(id));
                self.status = "resume requested".into();
            }
            "stop" if arg.is_empty() => {
                let id = command.target()?;
                ensure!(
                    matches!(call(paths, Request::Stop { id })?, Response::Ok),
                    "unexpected response to stop request"
                );
                self.status = "stop requested".into();
            }
            _ => bail!("use start NAME, start-with PROFILE NAME, resume, or stop"),
        }
        Ok(())
    }

    fn start(
        &mut self,
        paths: &Paths,
        workspace: PathBuf,
        name: &str,
        profile: Option<String>,
    ) -> Result<()> {
        let spec = Spec {
            name: label(name, "session name")?,
            workspace,
            profile,
            project: None,
            conversation: None,
        };
        let Response::Started(id) = call(paths, Request::Start { spec })? else {
            bail!("unexpected response to start request");
        };
        self.inbox = false;
        self.select(Some(id));
        self.status = "start requested".into();
        Ok(())
    }

    fn draw(&mut self, frame: &mut Frame<'_>) {
        let [header, main, input, status] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(2),
            Constraint::Length(2),
        ])
        .areas(frame.area());
        let count = self
            .rows
            .iter()
            .filter(|row| needs_attention(&row.phase))
            .count();
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Saddle sessions", style_title(&self.theme)),
                Span::styled(
                    format!(
                        "   •   {} session(s)   •   {count} need attention",
                        self.rows.len()
                    ),
                    style_muted(&self.theme),
                ),
            ])),
            header,
        );

        let sidebar = main.width.saturating_div(3).min(38);
        let [sessions, body] =
            Layout::horizontal([Constraint::Length(sidebar), Constraint::Min(1)]).areas(main);
        if let Some(browser) = &self.browser {
            browser.draw(frame, main, &self.theme);
        } else {
            self.draw_sessions(frame, sessions);
            self.draw_body(frame, body);
        }

        if let Some(command) = &self.command {
            let hint = match &command.editor {
                Editor::Label(SessionEdit::Rename) => {
                    "Rename · Enter saves · Ctrl+U clears · Esc cancels".into()
                }
                Editor::Label(SessionEdit::Group) => {
                    "Group · Enter saves · Ctrl+U clears · Empty ungroups · Esc cancels".into()
                }
                Editor::Command => {
                    "start NAME · start-with PROFILE NAME · resume · stop · Esc cancels".into()
                }
                Editor::Workspace => {
                    "Workspace path · relative to browsed directory · Enter selects · Esc back"
                        .into()
                }
                Editor::Start(workspace) => format!(
                    "Session name · Enter starts · Esc back · {}",
                    safe_inline(&workspace.to_string_lossy())
                ),
            };
            let widget = Paragraph::new(vec![
                Line::styled(hint, style_muted(&self.theme)),
                command.line(input.width, &self.theme),
            ]);
            frame.render_widget(widget, input);
        } else if let Some((_, name)) = &self.delete {
            frame.render_widget(
                Paragraph::new(vec![
                    Line::styled(
                        format!("Remove managed session {name}?"),
                        style_text(&self.theme),
                    ),
                    Line::styled(
                        "y confirms · Esc cancels · saved transcripts are kept",
                        style_muted(&self.theme),
                    ),
                ]),
                input,
            );
        } else if self.browser.is_some() {
            frame.render_widget(
                Paragraph::new("↑↓ select · → descend · ← or Backspace parent · Enter use selected directory\nEnter on .. goes to parent · Home select current · p type path · Esc cancel")
                    .style(style_muted(&self.theme)),
                input,
            );
        } else {
            let hints = "↑↓ switch · Enter open · t transcripts · r rename · g group · d delete · i inbox\nn start · / cmd · q quit · PgUp/PgDn scroll · Home/End jump · Ctrl+] detach";
            frame.render_widget(Paragraph::new(hints).style(style_muted(&self.theme)), input);
        }
        let text = match (&self.connection_error, self.status.is_empty()) {
            (Some(error), true) => format!("Daemon: {error}"),
            (Some(error), false) => format!("{}\nDaemon: {error}", self.status),
            (None, _) => self.status.clone(),
        };
        let status_style = if self.connection_error.is_some() {
            Style::new().fg(self.theme.error)
        } else {
            style_muted(&self.theme)
        };
        frame.render_widget(
            Paragraph::new(safe_text(&text))
                .wrap(Wrap { trim: false })
                .style(status_style),
            status,
        );
    }

    fn draw_sessions(&self, frame: &mut Frame<'_>, area: Rect) {
        let title = if self.inbox {
            "Attention inbox"
        } else {
            "Sessions"
        };
        let block = Block::bordered()
            .title(Span::styled(title, style_title(&self.theme)))
            .border_style(Style::new().fg(self.theme.border_accent));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let entries = self.sidebar_entries();
        if entries.is_empty() {
            let empty = if self.inbox {
                "Nothing needs attention"
            } else {
                "No sessions; press n to start"
            };
            frame.render_widget(
                Paragraph::new(empty)
                    .wrap(Wrap { trim: false })
                    .style(style_muted(&self.theme)),
                inner,
            );
            return;
        }
        let height = usize::from(inner.height);
        let selected = entries.iter().position(|entry| {
            matches!(entry, SidebarEntry::Session(row) if Some(&row.id) == self.selected.as_ref())
        });
        let start = selected
            .unwrap_or(0)
            .saturating_sub(height / 2)
            .min(entries.len().saturating_sub(height));
        let lines: Vec<Line<'_>> = entries
            .iter()
            .enumerate()
            .skip(start)
            .take(height)
            .map(|(index, entry)| match entry {
                SidebarEntry::Heading(group) => Line::styled(
                    safe_inline(group.unwrap_or("Ungrouped")),
                    Style::new()
                        .fg(self.theme.md_heading)
                        .add_modifier(Modifier::BOLD),
                ),
                SidebarEntry::Session(row) => {
                    session_line(row, selected == Some(index), &self.theme)
                }
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_body(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let row = self
            .view
            .as_ref()
            .map(|view| &view.row)
            .or_else(|| self.selected_row());
        let title = row.map_or_else(
            || "Preview".into(),
            |row| {
                format!(
                    "{} [{}]",
                    safe_inline(&row.spec.name),
                    phase_label(&row.phase)
                )
            },
        );
        let block = Block::bordered()
            .title(Span::styled(title, style_title(&self.theme)))
            .border_style(style_border(&self.theme));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [metadata, body] = Layout::vertical([
            Constraint::Length(if row.is_some() { 2 } else { 0 }),
            Constraint::Min(0),
        ])
        .areas(inner);
        if let Some(row) = row {
            let project = row
                .spec
                .project
                .as_deref()
                .map(|p| format!(" • {}", safe_inline(p)))
                .unwrap_or_default();
            let meta = format!(
                "ID: {}{project}\n{}",
                safe_inline(&row.id),
                safe_inline(&row.spec.workspace.to_string_lossy())
            );
            frame.render_widget(
                Paragraph::new(meta).style(style_muted(&self.theme)),
                metadata,
            );
        }
        let height = usize::from(body.height);
        let width = usize::from(body.width);
        self.page_height = height;
        if height == 0 || width == 0 {
            return;
        }
        if let Some(transcript) = self.transcript.as_mut().filter(|_| self.view.is_some()) {
            transcript.draw(
                frame,
                body,
                &self.theme,
                &mut self.scroll,
                (self.preview_options.0, self.preview_options.1, self.spinner),
            );
        } else {
            let empty = if self.view.is_some() {
                "No preview yet. Enter opens the session; t opens its transcript picker."
            } else if self.selected.is_some() {
                "Waiting for the selected session's preview…"
            } else {
                "Select a session, or press n to start one."
            };
            frame.render_widget(Paragraph::new(empty).style(style_muted(&self.theme)), body);
        }
    }
}

fn resume(paths: &Paths, id: String) -> Result<String> {
    let Response::Started(id) = call(paths, Request::Resume { id })? else {
        bail!("unexpected response to resume request");
    };
    Ok(id)
}

fn split_word(text: &str) -> (&str, &str) {
    text.split_once(char::is_whitespace)
        .map_or((text, ""), |(word, rest)| (word, rest.trim_start()))
}

struct WorkspaceBrowser {
    directory: PathBuf,
    children: Vec<PathBuf>,
    selected: usize,
}

impl WorkspaceBrowser {
    fn open(directory: PathBuf) -> Result<Self> {
        let mut children = Vec::new();
        for entry in read_dir(&directory)
            .with_context(|| format!("cannot list directory {}", directory.display()))?
        {
            let Ok(entry) = entry else { continue };
            if entry
                .file_type()
                .is_ok_and(|kind| kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()))
            {
                children.push(entry.path());
            }
        }
        children.sort_unstable();
        Ok(Self {
            directory,
            children,
            selected: 0,
        })
    }

    fn first_child_row(&self) -> usize {
        1 + usize::from(self.directory.parent().is_some())
    }

    fn last_row(&self) -> usize {
        self.children.len() + self.first_child_row() - 1
    }

    fn parent_selected(&self) -> bool {
        self.selected == 1 && self.directory.parent().is_some()
    }

    fn selected_path(&self) -> &Path {
        self.selected
            .checked_sub(self.first_child_row())
            .and_then(|at| self.children.get(at))
            .map_or(self.directory.as_path(), PathBuf::as_path)
    }

    fn descend(&mut self) -> Result<()> {
        if self.parent_selected() {
            return self.parent();
        }
        if self.selected != 0 {
            *self = Self::open(self.selected_path().to_path_buf())?;
        }
        Ok(())
    }

    fn parent(&mut self) -> Result<()> {
        if let Some(parent) = self.directory.parent() {
            let mut browser = Self::open(parent.to_path_buf())?;
            if let Ok(at) = browser.children.binary_search(&self.directory) {
                browser.selected = at + browser.first_child_row();
            }
            *self = browser;
        }
        Ok(())
    }

    fn draw(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        let title = format!(
            "Workspace · {}",
            safe_inline(&self.directory.to_string_lossy())
        );
        let block = Block::bordered()
            .title(Span::styled(title, style_title(theme)))
            .border_style(style_border(theme));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let height = usize::from(inner.height);
        let start = self
            .selected
            .saturating_sub(height / 2)
            .min((self.last_row() + 1).saturating_sub(height));
        let lines: Vec<_> = (start..)
            .take(height)
            .take_while(|at| *at <= self.last_row())
            .map(|at| {
                let label = if at == 0 {
                    ".  (current directory)".into()
                } else if at < self.first_child_row() {
                    ".. (parent directory)".into()
                } else {
                    format!(
                        "{}/",
                        safe_inline(
                            &self.children[at - self.first_child_row()]
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                        )
                    )
                };
                if at == self.selected {
                    Line::styled(format!("> {label}"), style_selected(theme))
                } else {
                    Line::styled(format!("  {label}"), style_text(theme))
                }
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

fn resolve_workspace(base: &Path, input: &str) -> Result<PathBuf> {
    let path = if input == "~" || input.starts_with("~/") {
        home_dir()
            .context("home directory is not set")?
            .join(input.get(2..).unwrap_or_default().trim_start_matches('/'))
    } else {
        base.join(input)
    };
    let directory = path
        .canonicalize()
        .with_context(|| format!("cannot open workspace directory {}", path.display()))?;
    ensure!(directory.is_dir(), "workspace must be a directory");
    Ok(find_workspace(&directory))
}

enum Editor {
    Command,
    Label(SessionEdit),
    Workspace,
    Start(PathBuf),
}

#[derive(Clone, Copy)]
enum SessionEdit {
    Rename,
    Group,
}

impl SessionEdit {
    fn request(self, command: &CommandLine) -> Result<Request> {
        let id = command.target()?;
        let text = command.value();
        let value = text.trim();
        match self {
            Self::Rename => {
                ensure!(
                    !value.is_empty() && !value.chars().any(char::is_control),
                    "enter a session name on one line"
                );
                Ok(Request::Rename {
                    id,
                    name: value.to_owned(),
                })
            }
            Self::Group => {
                ensure!(
                    !value.chars().any(char::is_control),
                    "enter a group label on one line"
                );
                let project = (!value.is_empty()).then(|| value.to_owned());
                Ok(Request::Group { id, project })
            }
        }
    }
}

struct CommandLine {
    text: Vec<char>,
    cursor: usize,
    target: Option<String>,
    editor: Editor,
}

impl CommandLine {
    fn new(initial: &str, target: Option<String>, editor: Editor) -> Self {
        let text: Vec<char> = initial.chars().collect();
        Self {
            cursor: text.len(),
            text,
            target,
            editor,
        }
    }

    fn value(&self) -> String {
        self.text.iter().collect()
    }

    fn target(&self) -> Result<String> {
        self.target.clone().context("select a session first")
    }

    fn paste(&mut self, text: &str) {
        let chars: Vec<char> = text
            .chars()
            .filter_map(|ch| match ch {
                '\n' | '\r' | '\t' => Some(' '),
                ch if ch.is_control() => None,
                ch => Some(ch),
            })
            .collect();
        let count = chars.len();
        self.text.splice(self.cursor..self.cursor, chars);
        self.cursor += count;
    }

    fn key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char(ch) if !ch.is_control() => {
                self.text.insert(self.cursor, ch);
                self.cursor += 1;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.text.remove(self.cursor);
            }
            KeyCode::Delete if self.cursor < self.text.len() => {
                self.text.remove(self.cursor);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.text.len()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            _ => {}
        }
    }

    fn line(&self, width: u16, theme: &Theme) -> Line<'static> {
        let width = usize::from(width.saturating_sub(2));
        let mut before: String = self.text[..self.cursor].iter().copied().collect();
        let mut before_width = before.width();
        if before_width >= width {
            let cut = before.char_indices().find_map(|(byte, ch)| {
                if before_width < width {
                    return Some(byte);
                }
                before_width = before_width.saturating_sub(ch.width().unwrap_or(0));
                None
            });
            before = cut.map(|cut| before[cut..].to_owned()).unwrap_or_default();
        }
        let cursor = self.text.get(self.cursor).copied().unwrap_or(' ');
        let after: String = self
            .text
            .iter()
            .skip(self.cursor.saturating_add(1))
            .take(width)
            .copied()
            .collect();
        Line::from(vec![
            Span::styled("› ", style_title(theme)),
            Span::styled(before, style_text(theme)),
            Span::styled(cursor.to_string(), style_selected(theme)),
            Span::styled(after, style_text(theme)),
        ])
    }
}

fn safe_inline(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { '�' } else { ch })
        .collect()
}

fn safe_text(text: &str) -> String {
    text.split('\n')
        .map(safe_inline)
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::{
        CommandLine, Editor, Intent, Phase, Request, Row, SidebarEntry, Spec, Switcher,
        WorkspaceBrowser, resolve_workspace, session_line, status_color,
    };
    use crate::tui::theme::Theme;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use ratatui::style::Color;
    use std::fs::{create_dir, write};
    use tempfile::tempdir;

    fn row(id: &str, project: Option<&str>, workspace: &str, name: &str, phase: Phase) -> Row {
        Row {
            id: id.into(),
            spec: Spec {
                name: name.into(),
                project: project.map(str::to_owned),
                workspace: workspace.into(),
                profile: None,
                conversation: None,
            },
            phase,
        }
    }

    fn press(switcher: &mut Switcher, code: KeyCode) -> Intent {
        switcher.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn session_rows_use_a_colored_status_circle_instead_of_the_phase_word() {
        let theme = Theme {
            text: Color::Rgb(1, 2, 3),
            success: Color::Rgb(4, 5, 6),
            selection_fg: Color::Rgb(7, 8, 9),
            selected_bg: Color::Rgb(10, 11, 12),
            ..Theme::default()
        };
        let running = row("a", None, "/a", "api", Phase::Running);

        let line = session_line(&running, false, &theme);
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, "  ● api");
        assert!(!text.contains("running"));
        assert_eq!(line.spans[0].style.fg, Some(theme.text));
        assert_eq!(line.spans[1].style.fg, Some(theme.success));

        let selected = session_line(&running, true, &theme);
        let text: String = selected
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, "> ● api");
        assert!(
            selected
                .spans
                .iter()
                .all(|span| span.style.bg == Some(theme.selected_bg))
        );
        assert_eq!(selected.spans[1].style.fg, Some(theme.success));
        assert_eq!(selected.spans[2].style.fg, Some(theme.selection_fg));
    }

    #[test]
    fn status_circle_colors_follow_the_phase() {
        let theme = Theme::default();
        assert_eq!(status_color(&theme, &Phase::Running), theme.success);
        assert_eq!(status_color(&theme, &Phase::Finished), theme.accent);
        assert_eq!(status_color(&theme, &Phase::Waiting), theme.warning);
        assert_eq!(status_color(&theme, &Phase::Starting), theme.warning);
        assert_eq!(status_color(&theme, &Phase::TurnFailed), theme.error);
        assert_eq!(status_color(&theme, &Phase::Failed), theme.error);
        assert_eq!(status_color(&theme, &Phase::Idle), theme.muted);
        assert_eq!(status_color(&theme, &Phase::Stopped), theme.muted);
    }

    #[test]
    fn sessions_sort_by_project_then_workspace_then_name() {
        let mut switcher = Switcher::default();
        switcher.update_rows(vec![
            row("4", Some("demo"), "/z", "aaa", Phase::Idle),
            row("2", Some("demo"), "/a", "aaa", Phase::Idle),
            row("1", None, "/z", "zzz", Phase::Idle),
            row("3", Some("demo"), "/a", "zzz", Phase::Idle),
        ]);
        assert_eq!(
            switcher
                .visible()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["1", "2", "3", "4"]
        );
        assert_eq!(switcher.selected.as_deref(), Some("1"));
    }

    #[test]
    fn sidebar_headings_follow_visible_groups_but_are_not_selectable() {
        let mut switcher = Switcher::default();
        switcher.update_rows(vec![
            row("plain", None, "/a", "plain", Phase::Waiting),
            row("one", Some("demo"), "/a", "one", Phase::Idle),
            row("two", Some("demo"), "/b", "two", Phase::Failed),
            row("last", Some("release"), "/a", "last", Phase::Idle),
        ]);
        assert!(matches!(
            switcher.sidebar_entries().as_slice(),
            [
                SidebarEntry::Heading(None),
                SidebarEntry::Session(plain),
                SidebarEntry::Heading(Some("demo")),
                SidebarEntry::Session(one),
                SidebarEntry::Session(two),
                SidebarEntry::Heading(Some("release")),
                SidebarEntry::Session(last),
            ] if plain.id == "plain" && one.id == "one" && two.id == "two" && last.id == "last"
        ));
        assert_eq!(switcher.selected.as_deref(), Some("plain"));
        assert_eq!(press(&mut switcher, KeyCode::Down), Intent::Preview);
        assert_eq!(switcher.selected.as_deref(), Some("one"));
        assert_eq!(press(&mut switcher, KeyCode::Up), Intent::Preview);
        assert_eq!(switcher.selected.as_deref(), Some("plain"));
        assert_eq!(press(&mut switcher, KeyCode::Up), Intent::Preview);
        assert_eq!(switcher.selected.as_deref(), Some("last"));
        assert_eq!(press(&mut switcher, KeyCode::Char('i')), Intent::Refresh);
        assert!(matches!(
            switcher.sidebar_entries().as_slice(),
            [
                SidebarEntry::Heading(None),
                SidebarEntry::Session(plain),
                SidebarEntry::Heading(Some("demo")),
                SidebarEntry::Session(two),
            ] if plain.id == "plain" && two.id == "two"
        ));
        assert_eq!(press(&mut switcher, KeyCode::Tab), Intent::Preview);
        assert_eq!(switcher.selected.as_deref(), Some("two"));
    }

    #[test]
    fn attention_only_cycles_through_attention_previews() {
        let mut switcher = Switcher::default();
        switcher.update_rows(vec![
            row("idle", None, "/a", "a", Phase::Idle),
            row("waiting", None, "/a", "b", Phase::Waiting),
            row("failed", None, "/a", "c", Phase::Failed),
            row("stopped", None, "/a", "d", Phase::Stopped),
        ]);
        assert_eq!(press(&mut switcher, KeyCode::Char('i')), Intent::Refresh);
        assert_eq!(switcher.selected.as_deref(), Some("waiting"));
        assert_eq!(press(&mut switcher, KeyCode::Down), Intent::Preview);
        assert_eq!(switcher.selected.as_deref(), Some("failed"));
        assert_eq!(press(&mut switcher, KeyCode::Down), Intent::Preview);
        assert_eq!(switcher.selected.as_deref(), Some("waiting"));
        assert_eq!(press(&mut switcher, KeyCode::Char('i')), Intent::Refresh);
        assert_eq!(switcher.selected.as_deref(), Some("waiting"));
    }

    #[test]
    fn enter_and_t_open_a_selection_unless_editing_a_command() {
        let mut switcher = Switcher::default();
        assert_eq!(press(&mut switcher, KeyCode::Enter), Intent::Stay);
        assert_eq!(press(&mut switcher, KeyCode::Char('t')), Intent::Stay);
        switcher.update_rows(vec![row("stopped", None, "/a", "example", Phase::Stopped)]);
        assert_eq!(
            press(&mut switcher, KeyCode::Enter),
            Intent::Open { transcripts: false }
        );
        assert_eq!(
            press(&mut switcher, KeyCode::Char('t')),
            Intent::Open { transcripts: true }
        );
        for code in [KeyCode::Enter, KeyCode::Char('t')] {
            let repeat = KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat);
            assert_eq!(switcher.key(repeat), Intent::Stay);
        }
        press(&mut switcher, KeyCode::Char('/'));
        assert_eq!(press(&mut switcher, KeyCode::Char('t')), Intent::Stay);
        assert_eq!(switcher.command.as_ref().unwrap().value(), "t");
        assert_eq!(press(&mut switcher, KeyCode::Enter), Intent::Submit);
        press(&mut switcher, KeyCode::Esc);
        assert_eq!(
            press(&mut switcher, KeyCode::Enter),
            Intent::Open { transcripts: false }
        );
    }

    #[test]
    fn workspace_browser_defaults_to_here_and_navigates_to_a_sibling() {
        let parent = tempdir().unwrap();
        let parent = parent.path().canonicalize().unwrap();
        let current = parent.join("a-current");
        let sibling = parent.join("b-sibling");
        let child = sibling.join("child");
        create_dir(&current).unwrap();
        create_dir(&sibling).unwrap();
        create_dir(&child).unwrap();
        write(parent.join("not a directory"), "").unwrap();

        let mut switcher = Switcher {
            browser: Some(WorkspaceBrowser::open(current.clone()).unwrap()),
            ..Switcher::default()
        };
        assert_eq!(
            press(&mut switcher, KeyCode::Enter),
            Intent::ChooseWorkspace
        );
        switcher.choose_workspace().unwrap();
        assert!(matches!(
            &switcher.command.as_ref().unwrap().editor,
            Editor::Start(path) if *path == current
        ));

        press(&mut switcher, KeyCode::Esc);
        press(&mut switcher, KeyCode::Down);
        assert!(switcher.browser.as_ref().unwrap().parent_selected());
        assert_eq!(press(&mut switcher, KeyCode::Enter), Intent::Stay);
        let browser = switcher.browser.as_ref().unwrap();
        assert_eq!(browser.directory, parent);
        assert_eq!(browser.selected_path(), current);
        assert_eq!(browser.children.len(), 2);
        press(&mut switcher, KeyCode::Down);
        press(&mut switcher, KeyCode::Right);
        assert_eq!(switcher.browser.as_ref().unwrap().selected_path(), sibling);
        press(&mut switcher, KeyCode::Down);
        press(&mut switcher, KeyCode::Down);
        assert_eq!(
            press(&mut switcher, KeyCode::Enter),
            Intent::ChooseWorkspace
        );
        switcher.choose_workspace().unwrap();
        assert!(matches!(
            &switcher.command.as_ref().unwrap().editor,
            Editor::Start(path) if *path == child
        ));
        press(&mut switcher, KeyCode::Esc);
        press(&mut switcher, KeyCode::Esc);
        assert!(switcher.browser.is_none());
    }

    #[test]
    fn new_session_accepts_a_different_workspace_before_asking_for_its_name() {
        let dir = tempdir().unwrap();
        let base = dir.path().join("launch");
        let project = dir.path().join("other repo");
        create_dir(&base).unwrap();
        create_dir(&project).unwrap();
        assert_eq!(
            resolve_workspace(&base, "").unwrap(),
            base.canonicalize().unwrap()
        );
        assert_eq!(
            resolve_workspace(&base, project.to_str().unwrap()).unwrap(),
            project.canonicalize().unwrap()
        );
        let mut switcher = Switcher::default();
        assert_eq!(
            press(&mut switcher, KeyCode::Char('n')),
            Intent::BrowseWorkspaces
        );
        switcher.browser = Some(WorkspaceBrowser::open(base.clone()).unwrap());
        press(&mut switcher, KeyCode::Char('p'));
        switcher.command.as_mut().unwrap().paste("missing");
        assert_eq!(
            press(&mut switcher, KeyCode::Enter),
            Intent::ChooseWorkspace
        );
        assert!(switcher.choose_workspace().is_err());
        assert_eq!(switcher.command.as_ref().unwrap().value(), "missing");
        switcher.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        switcher.command.as_mut().unwrap().paste("../other repo");
        switcher.choose_workspace().unwrap();
        assert!(matches!(
            &switcher.command.as_ref().unwrap().editor,
            Editor::Start(path) if *path == project.canonicalize().unwrap()
        ));
        assert_eq!(press(&mut switcher, KeyCode::Enter), Intent::Submit);
        press(&mut switcher, KeyCode::Esc);
        assert!(switcher.command.is_none());
    }

    #[test]
    fn a_management_command_keeps_its_target_when_attention_changes() {
        let mut switcher = Switcher::default();
        switcher.update_rows(vec![
            row("first", None, "/a", "a", Phase::Waiting),
            row("second", None, "/a", "b", Phase::Failed),
        ]);
        press(&mut switcher, KeyCode::Char('i'));
        press(&mut switcher, KeyCode::Char('/'));
        switcher.update_rows(vec![
            row("first", None, "/a", "a", Phase::Running),
            row("second", None, "/a", "b", Phase::Failed),
        ]);
        assert_eq!(switcher.selected.as_deref(), Some("second"));
        assert_eq!(
            switcher.command.as_ref().unwrap().target().unwrap(),
            "first"
        );
    }

    #[test]
    fn rename_edits_the_original_selection_and_rejects_empty_names() {
        let mut switcher = Switcher::default();
        assert_eq!(press(&mut switcher, KeyCode::Char('r')), Intent::Stay);
        assert!(switcher.command.is_none());
        switcher.update_rows(vec![
            row("first", None, "/a", "original name", Phase::Waiting),
            row("second", None, "/b", "other name", Phase::Failed),
        ]);
        press(&mut switcher, KeyCode::Char('i'));
        let repeat =
            KeyEvent::new_with_kind(KeyCode::Char('r'), KeyModifiers::NONE, KeyEventKind::Repeat);
        assert_eq!(switcher.key(repeat), Intent::Stay);
        assert!(switcher.command.is_none());
        assert_eq!(press(&mut switcher, KeyCode::Char('r')), Intent::Stay);
        let command = switcher.command.as_ref().unwrap();
        assert_eq!(command.text.iter().collect::<String>(), "original name");
        switcher.update_rows(vec![
            row("first", None, "/a", "original name", Phase::Running),
            row("second", None, "/b", "other name", Phase::Failed),
        ]);
        assert_eq!(switcher.selected.as_deref(), Some("second"));
        switcher.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        let command = switcher.command.as_mut().unwrap();
        let Editor::Label(edit) = command.editor else {
            panic!("expected a label editor");
        };
        assert!(edit.request(command).is_err());
        command.paste(" new name ");
        assert_eq!(press(&mut switcher, KeyCode::Enter), Intent::Submit);
        assert!(matches!(
            edit.request(switcher.command.as_ref().unwrap()).unwrap(),
            Request::Rename { id, name } if id == "first" && name == "new name"
        ));
        press(&mut switcher, KeyCode::Esc);
        assert!(switcher.command.is_none());
    }

    #[test]
    fn group_editor_prefills_and_can_ungroup_or_rename_the_label_for_one_session() {
        let mut switcher = Switcher::default();
        assert_eq!(press(&mut switcher, KeyCode::Char('g')), Intent::Stay);
        assert!(switcher.command.is_none());
        switcher.update_rows(vec![row("one", Some("demo"), "/a", "one", Phase::Idle)]);
        assert_eq!(press(&mut switcher, KeyCode::Char('g')), Intent::Stay);
        let command = switcher.command.as_ref().unwrap();
        let Editor::Label(edit) = command.editor else {
            panic!("expected a label editor");
        };
        assert_eq!(command.text.iter().collect::<String>(), "demo");
        switcher.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(press(&mut switcher, KeyCode::Enter), Intent::Submit);
        let command = switcher.command.as_mut().unwrap();
        assert!(matches!(
            edit.request(command).unwrap(),
            Request::Group { id, project: None } if id == "one"
        ));
        command.paste(" new group ");
        assert!(matches!(
            edit.request(command).unwrap(),
            Request::Group { id, project: Some(project) } if id == "one" && project == "new group"
        ));
        switcher.update_rows(vec![
            row("one", Some("new group"), "/a", "one", Phase::Idle),
            row("other", Some("demo"), "/b", "other", Phase::Idle),
        ]);
        assert_eq!(switcher.visible().next().unwrap().id, "other");
        assert_eq!(switcher.selected.as_deref(), Some("one"));
    }

    #[test]
    fn delete_requires_confirmation_and_targets_the_original_selection() {
        let mut switcher = Switcher::default();
        switcher.update_rows(vec![row("a", None, "/a", "A", Phase::Idle)]);
        assert_eq!(press(&mut switcher, KeyCode::Char('d')), Intent::Stay);
        assert!(switcher.delete.is_none());
        switcher.update_rows(vec![
            row("a", None, "/a", "A", Phase::Stopped),
            row("b", None, "/a", "B", Phase::Stopped),
        ]);
        press(&mut switcher, KeyCode::Char('d'));
        press(&mut switcher, KeyCode::Esc);
        assert_eq!(press(&mut switcher, KeyCode::Char('y')), Intent::Stay);
        press(&mut switcher, KeyCode::Char('d'));
        switcher.update_rows(vec![row("b", None, "/a", "B", Phase::Stopped)]);
        assert_eq!(
            press(&mut switcher, KeyCode::Char('y')),
            Intent::Delete("a".into())
        );
    }

    #[test]
    fn pasted_command_stays_on_one_line_and_is_editable() {
        let mut command = CommandLine::new("az", None, Editor::Command);
        command.key(KeyCode::Left);
        command.paste("é\n界\x1b");
        command.key(KeyCode::Backspace);
        assert_eq!(command.cursor, 3);
        assert_eq!(command.text.iter().collect::<String>(), "aé z");
    }
}
