use std::time::{Duration, SystemTime};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::editor::Editor;
use crate::store::Summary;

pub const ROWS: usize = 12;

pub struct SessionPicker {
    sessions: Vec<Summary>,
    matches: Vec<usize>,
    pub selected: usize,
    filter: String,
    pub confirming: Option<String>,
    pub rename: Option<(String, Editor)>,
    pub status: Option<String>,
    pub pending: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PickOutcome {
    Stay,
    Close,
    Resume(String),
    Rename(String, String),
    Delete(String),
}

impl SessionPicker {
    pub fn new(sessions: Vec<Summary>) -> Self {
        Self {
            matches: (0..sessions.len()).collect(),
            sessions,
            selected: 0,
            filter: String::new(),
            confirming: None,
            rename: None,
            status: None,
            pending: false,
        }
    }

    pub fn sessions(&self) -> &[Summary] {
        &self.sessions
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn visible(&self) -> impl ExactSizeIterator<Item = &Summary> + '_ {
        self.matches.iter().map(|&index| &self.sessions[index])
    }

    fn current(&self) -> Option<&Summary> {
        self.matches.get(self.selected).map(|&i| &self.sessions[i])
    }

    pub fn refresh(&mut self, sessions: Vec<Summary>) {
        let selected = self.current().map(|s| s.id.clone());
        let index = self.selected;
        self.sessions = sessions;
        self.refilter();
        let found = self
            .visible()
            .position(|s| Some(&s.id) == selected.as_ref());
        self.selected = found.unwrap_or_else(|| index.min(self.matches.len().saturating_sub(1)));
    }

    pub fn remove(&mut self, id: &str) {
        let Some(removed) = self.sessions.iter().position(|s| s.id == id) else {
            return;
        };
        if self.matches[..self.selected].contains(&removed) {
            self.selected = self.selected.saturating_sub(1);
        }
        self.sessions.remove(removed);
        self.matches.retain(|&i| i != removed);
        for i in &mut self.matches {
            if *i > removed {
                *i -= 1;
            }
        }
        self.selected = self.selected.min(self.matches.len().saturating_sub(1));
    }

    fn refilter(&mut self) {
        let needle = self.filter.trim().to_lowercase();
        self.matches.clear();
        self.matches
            .extend(self.sessions.iter().enumerate().filter_map(|(i, s)| {
                (needle.is_empty() || s.title.to_lowercase().contains(&needle)).then_some(i)
            }));
        self.selected = 0;
    }

    pub fn key(&mut self, key: KeyEvent) -> PickOutcome {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return PickOutcome::Stay;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.pending {
            return if key.code == KeyCode::Esc {
                PickOutcome::Close
            } else {
                PickOutcome::Stay
            };
        }
        if let Some((id, editor)) = &mut self.rename {
            match key.code {
                KeyCode::Esc => self.rename = None,
                KeyCode::Char('c') if ctrl => self.rename = None,
                KeyCode::Enter if key.kind == KeyEventKind::Press => {
                    let result = PickOutcome::Rename(id.clone(), editor.text().trim().to_owned());
                    self.rename = None;
                    return result;
                }
                KeyCode::Left => editor.left(),
                KeyCode::Right => editor.right(),
                KeyCode::Home => editor.home(),
                KeyCode::End => editor.end(),
                KeyCode::Backspace => editor.backspace(),
                KeyCode::Delete => editor.delete(),
                KeyCode::Char('u') if ctrl => editor.clear(),
                KeyCode::Char(c) if !ctrl && !c.is_control() => editor.insert(c),
                _ => {}
            }
            return PickOutcome::Stay;
        }
        let shown = self.matches.len();
        if let Some(id) = self.confirming.take() {
            if key.code == KeyCode::Char('y')
                && key.modifiers.is_empty()
                && key.kind == KeyEventKind::Press
            {
                return PickOutcome::Delete(id);
            }
            return PickOutcome::Stay;
        }
        match key.code {
            KeyCode::Esc => return PickOutcome::Close,
            KeyCode::Char('c') if ctrl => return PickOutcome::Close,
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(shown.saturating_sub(1)),
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(ROWS),
            KeyCode::PageDown => {
                self.selected = (self.selected + ROWS).min(shown.saturating_sub(1));
            }
            KeyCode::Enter => {
                if let Some(s) = self.current() {
                    return PickOutcome::Resume(s.id.clone());
                }
            }
            KeyCode::Char('d') if ctrl && key.kind == KeyEventKind::Press => {
                self.confirming = self.current().map(|s| s.id.clone());
            }
            KeyCode::Char('r') if ctrl => {
                if let Some(s) = self.current() {
                    let mut editor = Editor::default();
                    editor.set(
                        s.name
                            .as_deref()
                            .unwrap_or_default()
                            .chars()
                            .filter(|c| !c.is_control())
                            .collect(),
                    );
                    self.rename = Some((s.id.clone(), editor));
                    self.status = None;
                }
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.refilter();
            }
            KeyCode::Char('u') if ctrl => {
                self.filter.clear();
                self.refilter();
            }
            KeyCode::Char(c) if !ctrl => {
                self.filter.push(c);
                self.refilter();
            }
            _ => {}
        }
        PickOutcome::Stay
    }

    pub fn paste(&mut self, text: &str) {
        self.confirming = None;
        if self.pending {
            return;
        }
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        if let Some((_, editor)) = &mut self.rename {
            editor.insert_str(&text);
            return;
        }
        self.filter.push_str(&text);
        self.refilter();
    }
}

pub fn age(when: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(when).unwrap_or(Duration::ZERO).as_secs();
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86_400 => format!("{}h ago", secs / 3600),
        86_400..2_592_000 => format!("{}d ago", secs / 86_400),
        _ => humantime::format_rfc3339_seconds(when).to_string()[..10].to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(title: &str) -> Summary {
        Summary {
            id: format!("id-{title}"),
            title: title.into(),
            name: None,
            prompts: 1,
            messages: 3,
            model: "mock-model".into(),
            forked_from: None,
            worker: false,
            updated: SystemTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn filter_select_and_resume() {
        let mut p = SessionPicker::new(vec![
            summary("fix the build"),
            summary("add login"),
            summary("fix tests"),
        ]);
        for c in "FIX".chars() {
            p.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert_eq!(p.visible().len(), 2);
        p.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        p.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            p.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            PickOutcome::Resume("id-fix tests".into())
        );
        assert_eq!(
            p.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            PickOutcome::Close
        );
    }

    #[test]
    fn filter_edits_keep_navigation_and_action_on_the_same_match() {
        let mut p = SessionPicker::new(vec![summary("build"), summary("CAFÉ"), summary("tea")]);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        p.key(key(KeyCode::Down));
        p.paste("  café\u{07}");
        assert_eq!(p.filter(), "  café");
        assert_eq!(p.selected, 0);
        assert_eq!(
            p.visible().map(|s| s.title.as_str()).collect::<Vec<_>>(),
            ["CAFÉ"]
        );
        let delete = || KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(p.key(delete()), PickOutcome::Stay);
        p.key(key(KeyCode::Backspace));
        assert_eq!(p.confirming, None);
        assert_eq!(p.key(delete()), PickOutcome::Stay);
        assert_eq!(
            p.key(key(KeyCode::Char('y'))),
            PickOutcome::Delete("id-CAFÉ".into())
        );
        p.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(p.visible().len(), 3);
        assert_eq!(
            p.key(key(KeyCode::Enter)),
            PickOutcome::Resume("id-build".into())
        );
    }

    #[test]
    fn ages() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000_000);
        let ago = |s| now - Duration::from_secs(s);
        assert_eq!(age(ago(5), now), "just now");
        assert_eq!(age(ago(300), now), "5m ago");
        assert_eq!(age(ago(7200), now), "2h ago");
        assert_eq!(age(ago(3 * 86_400), now), "3d ago");
        assert_eq!(age(SystemTime::UNIX_EPOCH, now), "1970-01-01");
    }

    #[test]
    fn removing_one_transcript_preserves_the_filter_and_selects_a_neighbor() {
        let mut picker = SessionPicker::new(vec![
            summary("not shown"),
            summary("match a"),
            summary("match b"),
            summary("match c"),
        ]);
        picker.paste("match");
        picker.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        picker.remove("id-not shown");
        assert_eq!(picker.current().unwrap().id, "id-match b");
        picker.remove("id-match b");
        assert_eq!(picker.current().unwrap().id, "id-match c");
        picker.remove("id-match c");
        assert_eq!(picker.current().unwrap().id, "id-match a");
        assert_eq!(picker.filter(), "match");
    }

    #[test]
    fn rename_edits_the_selected_id_and_keeps_the_filter() {
        let mut old = summary("old title");
        old.name = Some(old.title.clone());
        let mut picker = SessionPicker::new(vec![summary("other"), old]);
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        picker.paste("title");
        assert_eq!(picker.key(ctrl('r')), PickOutcome::Stay);
        assert_eq!(picker.rename.as_ref().unwrap().1.text(), "old title");
        picker.key(ctrl('u'));
        picker.paste("new title");
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            PickOutcome::Rename("id-old title".into(), "new title".into())
        );
        assert_eq!(picker.filter(), "title");
    }

    #[test]
    fn repeating_delete_key_cannot_confirm() {
        let mut picker = SessionPicker::new(vec![summary("keep me")]);
        let press = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        let repeat = KeyEvent {
            kind: KeyEventKind::Repeat,
            ..press
        };
        assert_eq!(picker.key(press), PickOutcome::Stay);
        assert_eq!(picker.key(repeat), PickOutcome::Stay);
        assert_eq!(picker.key(press), PickOutcome::Stay);
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
            PickOutcome::Delete("id-keep me".into())
        );
    }
}
