use crate::cancel;
use crate::provider::Image;
use std::borrow::Cow;
use std::io;
use std::io::{IsTerminal, Write};

use crate::agent::{Ui, call_detail};
use crate::compact;
use crate::provider::{Reply, Sink, ToolCall};
use crate::tools::ToolOutput;
use crate::tools::timeout;

pub struct Terminal {
    mid_line: bool,
    reasoning: bool,
    dim: &'static str,
    reset: &'static str,
}

impl Terminal {
    pub fn new() -> Self {
        let color = io::stderr().is_terminal();
        Self {
            mid_line: false,
            reasoning: false,
            dim: if color { "\x1b[2m" } else { "" },
            reset: if color { "\x1b[0m" } else { "" },
        }
    }

    fn end_line(&mut self) {
        if self.reasoning {
            eprintln!("{}", self.reset);
            self.reasoning = false;
        }
        if self.mid_line {
            println!();
            self.mid_line = false;
        }
    }

    pub fn info(&mut self, s: &str) {
        self.end_line();
        eprintln!("{}{}{}", self.dim, clean_text(s), self.reset);
    }
}

pub fn clean(s: &str) -> String {
    clean_text(s).into_owned()
}

pub(crate) fn clean_text(s: &str) -> Cow<'_, str> {
    let keep = |c: char| !c.is_control() || c == '\n' || c == '\t';
    let Some((first, _)) = s.char_indices().find(|(_, c)| !keep(*c)) else {
        return Cow::Borrowed(s);
    };
    let mut out = String::with_capacity(s.len());
    out.push_str(&s[..first]);
    out.extend(s[first..].chars().filter(|&c| keep(c)));
    Cow::Owned(out)
}

fn one_line(s: &str, max: usize) -> Cow<'_, str> {
    let mut lines = s.lines();
    let first = lines.next().unwrap_or_default();
    let cut = first.char_indices().nth(max).map(|(i, _)| i);
    if cut.is_some() || lines.next().is_some() {
        let mut out = first[..cut.unwrap_or(first.len())].to_owned();
        out.push('…');
        Cow::Owned(out)
    } else {
        Cow::Borrowed(first)
    }
}

impl Sink for Terminal {
    fn text(&mut self, s: &str) {
        let s = clean_text(s);
        if s.is_empty() {
            return;
        }
        if self.reasoning {
            eprintln!("{}", self.reset);
            self.reasoning = false;
        }
        print!("{s}");
        let _ = io::stdout().flush();
        self.mid_line = !s.ends_with('\n');
    }

    fn note(&mut self, s: &str) {
        self.info(s);
    }

    fn reasoning(&mut self, s: &str) {
        let s = clean_text(s);
        if s.is_empty() {
            return;
        }
        if !self.reasoning {
            if self.mid_line {
                println!();
                self.mid_line = false;
            }
            eprint!("{}", self.dim);
            self.reasoning = true;
        }
        eprint!("{s}");
    }

    fn cancelled(&self) -> bool {
        cancel::requested()
    }
}

impl Ui for Terminal {
    fn call(&mut self, call: &ToolCall) {
        self.end_line();
        let limit = match timeout::requested(call) {
            Some(seconds) => format!(" · {seconds}s limit"),
            None => String::new(),
        };
        eprintln!(
            "{}● {} {}{limit}{}",
            self.dim,
            clean_text(&call.name),
            one_line(&clean_text(&call_detail(call)), 120),
            self.reset
        );
    }

    fn attached(&mut self, images: &[Image]) {
        for image in images {
            self.info(&format!(
                "attached {} ({}×{}, {})",
                image.name, image.width, image.height, image.media_type
            ));
        }
    }

    fn result(&mut self, out: &ToolOutput) {
        let mark = if out.ok { "⎿" } else { "✗" };
        eprintln!(
            "{}  {mark} {}{}",
            self.dim,
            one_line(&clean_text(out.visible_content()), 160),
            self.reset
        );
    }

    fn compaction(&mut self, event: compact::Event) {
        match event {
            compact::Event::Started {
                reason,
                tokens,
                window,
                messages,
            } => self.info(&format!(
                "compacting {messages} messages ({}; ~{tokens} of {window} tokens)",
                reason.describe()
            )),
            compact::Event::Reasoning(s) | compact::Event::Text(s) => {
                Sink::reasoning(self, &s);
            }
            compact::Event::Done {
                summarized,
                kept,
                before,
                after,
            } => self.info(&format!(
                "compacted: {summarized} messages summarized, {kept} kept; ~{before} -> ~{after} tokens"
            )),
            compact::Event::Failed(why) => self.info(&format!("compaction failed: {why}")),
        }
    }

    fn reply(&mut self, _reply: &Reply, _cost: f64) {
        self.end_line();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_are_removed() {
        assert_eq!(
            clean("a\x1b]52;c;aGk=\x07b\x1b[2Jc\r\n\td\u{9b}e"),
            "a]52;c;aGk=b[2Jc\n\tde"
        );
        assert_eq!(one_line("first\nsecond", 10), "first…");
        assert_eq!(one_line("abcdef", 3), "abc…");
    }

    #[test]
    fn clean_chunks_and_therefore_short_previews_can_borrow() {
        assert!(matches!(clean_text("a\tb\n界"), Cow::Borrowed(_)));
        assert!(matches!(clean_text("界\u{9b}é"), Cow::Owned(s) if s == "界é"));
        assert!(matches!(one_line("é\n", 1), Cow::Borrowed("é")));
        assert_eq!(one_line("界é", 1), "界…");
        assert_eq!(one_line("\n\n", 0), "…");
    }
}
