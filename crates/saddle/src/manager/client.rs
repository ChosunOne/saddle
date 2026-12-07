use super::{Action, Answer, Phase, Question, Request, Response, Row, Spec, View, call};
use crate::config::{NONE_PROFILE, UserConfig};
use crate::paths::Paths;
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
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::io::{IsTerminal, stdin, stdout};
use std::mem::take;
use std::path::Path;
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const REFRESH: Duration = Duration::from_millis(500);
const HELP: &str = "Dashboard\n\
    ↑/↓ or Tab: switch sessions · i: toggle attention inbox\n\
    PgUp/PgDn: scroll · Home/End: top/bottom · t: toggle question/transcript\n\
    p: queue prompt · s: steer the current turn · n: start · a: answer\n\
    /: enter a command · q or Ctrl-C: detach (workers keep running)\n\
    \n\
    Commands (type / to open the command editor)\n\
    start NAME                 Start in the dashboard's workspace\n\
    start-with PROFILE NAME    Start with an explicit profile\n\
    resume                     Resume the selected worker\n\
    interrupt                  Interrupt its current turn\n\
    stop                       Stop the selected worker\n\
    profiles                   List configured profiles and default\n\
    profile NAME               Select a profile (empty: configured default)\n\
    permissions                Show the selected worker’s effective grants\n\
    reload                     Reload the selected worker\n\
    answer NUMBER [NOTE]       Choose a numbered answer, optionally with a note\n\
    other TEXT                 Submit a typed answer, if allowed\n\
    dismiss                    Dismiss the question, without answering it\n\
    detach                     Leave the dashboard\n\
    help                       Show this page\n\
    \n\
    In the editor: Enter submits, Esc cancels, Shift+Enter inserts a newline.\n\
    Esc closes this page.";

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
        "the manager dashboard needs a terminal on stdin and stdout"
    );
    let mut dashboard = Dashboard::default();
    dashboard.refresh(paths);
    let _screen = ScreenGuard::enter().context("entering the manager dashboard")?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let mut refreshed = Instant::now();
    loop {
        if refreshed.elapsed() >= REFRESH {
            dashboard.refresh(paths);
            refreshed = Instant::now();
        }
        terminal.draw(|frame| dashboard.draw(frame))?;
        if event::poll(REFRESH.saturating_sub(refreshed.elapsed()))? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if dashboard.key(paths, workspace, key) {
                        return Ok(());
                    }
                }
                Event::Paste(text) => {
                    if let Some(editor) = &mut dashboard.editor {
                        let text = text.replace("\r\n", "\n").replace('\r', "\n");
                        editor.insert(
                            text.chars()
                                .filter(|c| !c.is_control() || *c == '\n' || *c == '\t'),
                        );
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(Default)]
struct Dashboard {
    rows: Vec<Row>,
    selected: Option<String>,
    view: Option<View>,
    inbox: bool,
    transcript: bool,
    scroll: usize,
    page_height: usize,
    overlay: Option<String>,
    editor: Option<Editor>,
    status: String,
    connection_error: Option<String>,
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

impl Dashboard {
    fn visible(&self) -> impl Iterator<Item = &Row> {
        self.rows
            .iter()
            .filter(|row| !self.inbox || needs_attention(&row.phase))
    }

    fn select(&mut self, id: Option<String>) {
        if id != self.selected {
            self.selected = id;
            self.view = None;
            self.transcript = false;
            self.scroll = 0;
        }
    }

    fn refresh(&mut self, paths: &Paths) {
        self.connection_error = self.fetch(paths).err().map(|e| format!("{e:#}"));
    }

    fn fetch(&mut self, paths: &Paths) -> Result<()> {
        let Response::List(mut rows) = call(paths, Request::List)? else {
            bail!("unexpected response to session list request");
        };
        rows.sort_by(|a, b| {
            (&a.spec.project, &a.spec.workspace, &a.spec.name).cmp(&(
                &b.spec.project,
                &b.spec.workspace,
                &b.spec.name,
            ))
        });
        self.rows = rows;
        if self.editor.is_none()
            && !self
                .visible()
                .any(|row| Some(&row.id) == self.selected.as_ref())
        {
            let first = self.visible().next().map(|row| row.id.clone());
            self.select(first);
        }
        self.fetch_view(paths)
    }

    fn fetch_view(&mut self, paths: &Paths) -> Result<()> {
        let question_before = self.question().map(|q| q.id);
        let result = (|| {
            let Some(id) = &self.selected else {
                return Ok(None);
            };
            let Response::View(view) = call(paths, Request::View { id: id.clone() })? else {
                bail!("unexpected response to session view request");
            };
            ensure!(
                view.row.id == *id,
                "received a view for a different session"
            );
            Ok(Some(*view))
        })();
        match result {
            Ok(view) => self.view = view,
            Err(error) => {
                self.view = None;
                return Err(error);
            }
        }
        if question_before != self.question().map(|q| q.id) {
            self.transcript = false;
            if self.overlay.is_none() {
                self.scroll = if self.question().is_some() {
                    usize::MAX
                } else {
                    0
                };
            }
        }
        Ok(())
    }

    fn cycle(&mut self, paths: &Paths, forward: bool) {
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
        self.connection_error = self.fetch_view(paths).err().map(|e| format!("{e:#}"));
    }

    fn question(&self) -> Option<&Question> {
        self.view.as_ref()?.question.as_ref()
    }

    fn edit(&mut self, mode: Mode, initial: &str) {
        self.editor = Some(Editor {
            mode,
            text: initial.chars().collect(),
            cursor: initial.chars().count(),
            target: self.selected.clone(),
            question: self.question().map(|q| q.id),
        });
        self.status.clear();
    }

    fn key(&mut self, paths: &Paths, workspace: &Path, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return true;
        }
        if let Some(mut editor) = self.editor.take() {
            if key.code == KeyCode::Esc {
                self.status = "Draft discarded".into();
                self.refresh(paths);
                return false;
            }
            if key.code == KeyCode::PageUp {
                self.scroll = self.scroll.saturating_add(self.page_height.max(1));
            } else if key.code == KeyCode::PageDown {
                self.scroll = self.scroll.saturating_sub(self.page_height.max(1));
            } else if key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::SHIFT) {
                if key.kind == KeyEventKind::Press {
                    match self.submit(paths, workspace, &editor) {
                        Ok(true) => return true,
                        Ok(false) => {
                            self.refresh(paths);
                            return false;
                        }
                        Err(error) => self.status = format!("{error:#}"),
                    }
                }
            } else {
                editor.key(key);
            }
            self.editor = Some(editor);
            return false;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        match key.code {
            KeyCode::Char('q') => return true,
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(self.page_height.max(1)),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(self.page_height.max(1)),
            KeyCode::Home => self.scroll = usize::MAX,
            KeyCode::End => self.scroll = 0,
            KeyCode::Esc if self.overlay.take().is_some() => {
                self.scroll = if self.question().is_some() && !self.transcript {
                    usize::MAX
                } else {
                    0
                };
            }
            KeyCode::Char('?') => self.show(HELP.into()),
            _ if self.overlay.is_some() => {}
            KeyCode::Down | KeyCode::Tab => self.cycle(paths, true),
            KeyCode::Up | KeyCode::BackTab => self.cycle(paths, false),
            KeyCode::Char('i') => {
                self.inbox = !self.inbox;
                self.refresh(paths);
            }
            KeyCode::Char('t') if self.question().is_some() => {
                self.transcript = !self.transcript;
                self.scroll = if self.transcript { 0 } else { usize::MAX };
            }
            KeyCode::Char('p') if self.selected.is_some() => self.edit(Mode::Prompt, ""),
            KeyCode::Char('s') if self.selected.is_some() => self.edit(Mode::Steer, ""),
            KeyCode::Char('a') if self.question().is_some() => self.edit(Mode::Command, "answer "),
            KeyCode::Char('n') => self.edit(Mode::Command, "start "),
            KeyCode::Char('/') => self.edit(Mode::Command, ""),
            _ => {}
        }
        false
    }

    fn show(&mut self, text: String) {
        self.overlay = Some(text);
        self.scroll = usize::MAX;
    }

    fn submit(&mut self, paths: &Paths, workspace: &Path, editor: &Editor) -> Result<bool> {
        let text: String = editor.text.iter().collect();
        let request = match editor.mode {
            Mode::Prompt | Mode::Steer => {
                ensure!(!text.trim().is_empty(), "enter a message first");
                let (action, status) = match editor.mode {
                    Mode::Prompt => (Action::Prompt(text), "Prompt sent to worker queue"),
                    _ => (Action::Steer(text), "Steer sent"),
                };
                expect_ok(
                    paths,
                    Request::Act {
                        id: editor.target()?,
                        action,
                    },
                )?;
                self.status = status.into();
                return Ok(false);
            }
            Mode::Command => {
                let (command, arg) = split_word(text.trim());
                match command {
                    "detach" if arg.is_empty() => return Ok(true),
                    "help" if arg.is_empty() => {
                        self.show(HELP.into());
                        return Ok(false);
                    }
                    "profiles" if arg.is_empty() => {
                        let config = UserConfig::load(&paths.user_config())?;
                        let default = config.profile.as_deref().unwrap_or(NONE_PROFILE);
                        let profiles: Vec<&str> =
                            config.profiles.keys().map(String::as_str).collect();
                        let mut text = format!("Configured default: {default}\n\nProfiles:\n");
                        if profiles.is_empty() {
                            text.push_str("(none configured)\n");
                        } else {
                            text.push_str(&profiles.join("\n"));
                        }
                        text.push_str("\n\nUse /profile NAME to select one, or /profile without a name to restore the configured default.\nEsc closes this page.");
                        self.show(text);
                        return Ok(false);
                    }
                    "permissions" if arg.is_empty() => {
                        let view = self
                            .view
                            .as_ref()
                            .context("select a session with a loaded view first")?;
                        ensure!(
                            self.connection_error.is_none(),
                            "wait for the session view to reconnect"
                        );
                        let grants = view
                            .grants
                            .as_deref()
                            .unwrap_or("No grants summary is available.");
                        self.show(format!(
                            "Effective grants • {}\n\n{}\n\nEsc closes this page.",
                            safe_inline(&view.row.spec.name),
                            grants
                        ));
                        return Ok(false);
                    }
                    "start" | "start-with" => {
                        let (profile, name) = if command == "start-with" {
                            let (profile, name) = split_word(arg);
                            ensure!(!profile.is_empty(), "usage: start-with PROFILE NAME");
                            (Some(profile.to_owned()), name)
                        } else {
                            (None, arg)
                        };
                        ensure!(
                            !name.is_empty() && !name.chars().any(char::is_control),
                            "enter a session name on one line"
                        );
                        let spec = Spec {
                            name: name.to_owned(),
                            workspace: workspace.canonicalize()?,
                            profile,
                            project: None,
                            conversation: None,
                        };
                        let Response::Started(id) = call(paths, Request::Start { spec })? else {
                            bail!("unexpected response to start request");
                        };
                        self.inbox = false;
                        self.select(Some(id));
                        self.status = "Start requested".into();
                        return Ok(false);
                    }
                    "resume" if arg.is_empty() => Request::Resume {
                        id: editor.target()?,
                    },
                    command => {
                        let action = match command {
                            "interrupt" if arg.is_empty() => Action::Interrupt,
                            "stop" if arg.is_empty() => Action::Stop,
                            "reload" if arg.is_empty() => Action::Reload,
                            "profile" => {
                                let name = if arg.is_empty() || arg == NONE_PROFILE {
                                    None
                                } else {
                                    UserConfig::load(&paths.user_config())?
                                        .profile_in_force(Some(arg))?
                                };
                                Action::Profile(name)
                            }
                            "answer" | "other" | "dismiss" => {
                                ensure!(
                                    self.connection_error.is_none(),
                                    "wait for the session view to reconnect before answering"
                                );
                                let question = self.question().filter(|q| Some(q.id) == editor.question)
                                    .context("the question changed or closed; reopen the editor to answer")?;
                                Action::Answer {
                                    id: question.id,
                                    answer: parse_answer(question, command, arg)?,
                                }
                            }
                            _ => bail!("unrecognized command or arguments; type help for commands"),
                        };
                        Request::Act {
                            id: editor.target()?,
                            action,
                        }
                    }
                }
            }
        };
        if matches!(request, Request::Resume { .. }) {
            match call(paths, request)? {
                Response::Started(id) => {
                    self.inbox = false;
                    self.select(Some(id));
                }
                Response::Ok => {}
                _ => bail!("unexpected response to resume request"),
            }
        } else {
            expect_ok(paths, request)?;
        }
        self.status = "Request sent".into();
        Ok(false)
    }
}

fn expect_ok(paths: &Paths, request: Request) -> Result<()> {
    ensure!(
        matches!(call(paths, request)?, Response::Ok),
        "unexpected response to worker action"
    );
    Ok(())
}

fn split_word(text: &str) -> (&str, &str) {
    text.split_once(char::is_whitespace)
        .map_or((text, ""), |(word, rest)| (word, rest.trim_start()))
}

fn parse_answer(question: &Question, command: &str, arg: &str) -> Result<Answer> {
    match command {
        "answer" => {
            let (index, note) = split_word(arg);
            let index = index
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .filter(|&i| i < question.choices.len())
                .with_context(|| {
                    format!("enter a choice number from 1 to {}", question.choices.len())
                })?;
            ensure!(
                note.is_empty() || question.allow_note,
                "this question does not allow notes"
            );
            Ok(Answer::Choice {
                index,
                note: note.to_owned(),
            })
        }
        "other" => {
            ensure!(
                question.allow_other,
                "this question does not allow a typed answer"
            );
            ensure!(!arg.is_empty(), "enter your answer after other");
            Ok(Answer::Typed(arg.to_owned()))
        }
        "dismiss" if arg.is_empty() => Ok(Answer::Dismiss),
        _ => bail!("usage: dismiss"),
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Prompt,
    Steer,
    Command,
}

struct Editor {
    mode: Mode,
    text: Vec<char>,
    cursor: usize,
    target: Option<String>,
    question: Option<u64>,
}

impl Editor {
    fn target(&self) -> Result<String> {
        self.target.clone().context("select a session first")
    }

    fn insert(&mut self, chars: impl Iterator<Item = char>) {
        let chars: Vec<char> = chars.collect();
        let count = chars.len();
        self.text.splice(self.cursor..self.cursor, chars);
        self.cursor += count;
    }

    fn key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.text.insert(self.cursor, ch);
                self.cursor += 1;
            }
            KeyCode::Enter => {
                self.text.insert(self.cursor, '\n');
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
}

impl Dashboard {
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
            Paragraph::new(format!(
                "Saddle manager   •   {} session(s)   •   {count} need attention",
                self.rows.len()
            ))
            .style(Style::default().add_modifier(Modifier::BOLD)),
            header,
        );

        let sidebar = main.width.saturating_div(3).min(38);
        let [sessions, body] =
            Layout::horizontal([Constraint::Length(sidebar), Constraint::Min(1)]).areas(main);
        self.draw_sessions(frame, sessions);
        self.draw_body(frame, body);

        if let Some(editor) = &self.editor {
            let prompt = match editor.mode {
                Mode::Prompt => "Prompt • Enter queues · Esc cancels",
                Mode::Steer => "Steer • Enter sends · Esc cancels",
                Mode::Command => "Command • Enter executes · Esc cancels",
            };
            let widget = Paragraph::new(vec![Line::from(prompt), editor.line(input.width)]);
            frame.render_widget(widget, input);
        } else {
            let hints = if self.overlay.is_some() {
                "PgUp/PgDn scroll · Esc close · q detach"
            } else {
                "↑↓ switch · i inbox · p prompt · s steer · n start · a answer · / command · ? help · q detach"
            };
            frame.render_widget(Paragraph::new(hints).wrap(Wrap { trim: false }), input);
        }
        let text = match (&self.connection_error, self.status.is_empty()) {
            (Some(error), true) => format!("Daemon: {error}"),
            (Some(error), false) => format!("{}\nDaemon: {error}", self.status),
            (None, _) => self.status.clone(),
        };
        frame.render_widget(
            Paragraph::new(safe_text(&text)).wrap(Wrap { trim: false }),
            status,
        );
    }

    fn draw_sessions(&self, frame: &mut Frame<'_>, area: Rect) {
        let title = if self.inbox {
            "Attention inbox"
        } else {
            "Sessions"
        };
        let block = Block::bordered().title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let rows: Vec<&Row> = self.visible().collect();
        if rows.is_empty() {
            let empty = if self.inbox {
                "Nothing needs attention"
            } else {
                "No sessions; press n to start"
            };
            frame.render_widget(Paragraph::new(empty).wrap(Wrap { trim: false }), inner);
            return;
        }
        let height = usize::from(inner.height);
        let selected = rows
            .iter()
            .position(|row| Some(&row.id) == self.selected.as_ref());
        let start = selected
            .unwrap_or(0)
            .saturating_sub(height / 2)
            .min(rows.len().saturating_sub(height));
        let lines: Vec<Line<'_>> = rows
            .iter()
            .enumerate()
            .skip(start)
            .take(height)
            .map(|(index, row)| {
                let selected = selected == Some(index);
                let pointer = if selected {
                    ">"
                } else if needs_attention(&row.phase) {
                    "!"
                } else {
                    " "
                };
                let group = row
                    .spec
                    .project
                    .as_deref()
                    .map(|label| format!("{}/", safe_inline(label)))
                    .unwrap_or_default();
                let row = format!(
                    "{pointer} {group}{} · {}",
                    safe_inline(&row.spec.name),
                    phase_label(&row.phase),
                );
                let style = if selected {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                };
                Line::styled(row, style)
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_body(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let row = self.view.as_ref().map(|view| &view.row).or_else(|| {
            self.rows
                .iter()
                .find(|row| Some(&row.id) == self.selected.as_ref())
        });
        let title = row.map_or_else(
            || "Details".into(),
            |row| {
                format!(
                    "{} [{}]",
                    safe_inline(&row.spec.name),
                    phase_label(&row.phase)
                )
            },
        );
        let block = Block::bordered().title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [metadata, body] = Layout::vertical([
            Constraint::Length(u16::from(self.overlay.is_none() && row.is_some()) * 2),
            Constraint::Min(0),
        ])
        .areas(inner);
        if let Some(row) = row {
            let profile = row
                .spec
                .profile
                .as_deref()
                .unwrap_or("(configured default)");
            let project = row
                .spec
                .project
                .as_deref()
                .map(|p| format!(" • {p}"))
                .unwrap_or_default();
            let meta = format!(
                "Launch profile: {profile}{project}  •  ID: {}\n{}",
                row.id,
                row.spec.workspace.display()
            );
            frame.render_widget(Paragraph::new(safe_text(&meta)), metadata);
        }
        let height = usize::from(body.height);
        let width = usize::from(body.width);
        self.page_height = height;
        if height == 0 || width == 0 {
            return;
        }
        let lines = if let Some(text) = &self.overlay {
            wrap_lines([text.as_str()], width)
        } else if let Some(question) = self.question().filter(|_| !self.transcript) {
            let text = question_text(question);
            wrap_lines([text.as_str()], width)
        } else if let Some(view) = &self.view {
            if view.lines.is_empty() {
                vec!["No transcript yet. Press p to queue a prompt.".into()]
            } else {
                wrap_lines(view.lines.iter().map(String::as_str), width)
            }
        } else if self.selected.is_some() {
            vec!["Waiting for the selected session's view…".into()]
        } else {
            vec!["Select a session, or press n to start one.".into()]
        };
        let max_scroll = lines.len().saturating_sub(height);
        self.scroll = self.scroll.min(max_scroll);
        let start = max_scroll - self.scroll;
        frame.render_widget(
            Paragraph::new(
                lines
                    .into_iter()
                    .skip(start)
                    .take(height)
                    .map(Line::from)
                    .collect::<Vec<_>>(),
            ),
            body,
        );
    }
}

impl Editor {
    fn line(&self, width: u16) -> Line<'static> {
        let width = usize::from(width.saturating_sub(2));
        let mut before: String = self.text[..self.cursor]
            .iter()
            .map(|&c| editor_char(c))
            .collect();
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
        let cursor = self
            .text
            .get(self.cursor)
            .copied()
            .map(editor_char)
            .unwrap_or(' ');
        let after: String = self
            .text
            .iter()
            .skip(self.cursor.saturating_add(1))
            .take(width)
            .map(|&c| editor_char(c))
            .collect();
        Line::from(vec![
            Span::styled("› ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(before),
            Span::styled(
                cursor.to_string(),
                Style::default().add_modifier(Modifier::REVERSED),
            ),
            Span::raw(after),
        ])
    }
}

fn editor_char(ch: char) -> char {
    match ch {
        '\n' => '↵',
        '\t' => '⇥',
        ch if ch.is_control() => '�',
        ch => ch,
    }
}

fn question_text(question: &Question) -> String {
    let mut lines = vec![
        "ATTENTION • Question pending".into(),
        question.text.clone(),
        String::new(),
    ];
    for (index, choice) in question.choices.iter().enumerate() {
        let marker = if choice.recommended {
            " (recommended)"
        } else {
            ""
        };
        lines.push(format!("{}. {}{marker}", index + 1, choice.label));
        if !choice.description.is_empty() {
            lines.push(format!("   {}", choice.description));
        }
        if !choice.preview.is_empty() {
            lines.push(format!("   {}", choice.preview));
        }
    }
    lines.push(String::new());
    if !question.choices.is_empty() {
        let note = if question.allow_note { " [note]" } else { "" };
        lines.push(format!("a: /answer NUMBER{note}"));
    }
    if question.allow_other {
        lines.push("/other TEXT: submit a typed answer".into());
    }
    lines.push("/dismiss: dismiss • t: transcript • PgUp/PgDn: scroll".into());
    lines.join("\n")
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

fn wrap_lines<'a>(lines: impl IntoIterator<Item = &'a str>, width: usize) -> Vec<String> {
    let mut wrapped = Vec::new();
    for line in lines.into_iter().flat_map(|text| text.split('\n')) {
        let mut cols = 0;
        let mut buf = String::new();
        for ch in line.trim_end_matches('\r').chars() {
            let mut ch = if ch == '\t' {
                ' '
            } else if ch.is_control() {
                '�'
            } else {
                ch
            };
            let mut cells = ch.width().unwrap_or(0);
            if cells > width {
                ch = '�';
                cells = 1;
            }
            if cols + cells > width {
                wrapped.push(take(&mut buf));
                cols = 0;
            }
            cols += cells;
            buf.push(ch);
        }
        wrapped.push(buf);
    }
    wrapped
}

#[cfg(test)]
mod tests {
    use super::{Editor, Mode, parse_answer, wrap_lines};
    use crate::manager::{Answer, Choice, Question};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn pasted_text_advances_cursor_and_is_editable() {
        let mut editor = Editor {
            mode: Mode::Prompt,
            text: vec!['a', 'z'],
            cursor: 1,
            target: None,
            question: None,
        };
        editor.insert("é\n界".chars());
        editor.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(editor.cursor, 3);
        assert_eq!(editor.text.iter().collect::<String>(), "aé\nz");
    }

    #[test]
    fn answer_numbers_are_one_based_and_respect_question_permissions() {
        let question = Question {
            id: 5,
            text: "Pick".into(),
            choices: vec![Choice {
                label: "One".into(),
                description: String::new(),
                preview: String::new(),
                recommended: false,
            }],
            allow_note: false,
            allow_other: false,
        };
        assert!(
            matches!(parse_answer(&question, "answer", "1").unwrap(), Answer::Choice { index: 0, note } if note.is_empty())
        );
        for (command, arg) in [
            ("answer", "0"),
            ("answer", "2"),
            ("answer", "1 a note"),
            ("other", "yes"),
            ("dismiss", "yes"),
        ] {
            assert!(parse_answer(&question, command, arg).is_err());
        }
        assert!(matches!(
            parse_answer(&question, "dismiss", "").unwrap(),
            Answer::Dismiss
        ));
    }

    #[test]
    fn wraps_wide_text_and_removes_control_bytes() {
        assert_eq!(wrap_lines(["a界!\r\n\x1b42"], 3), ["a界", "!", "�42"]);
    }
}
