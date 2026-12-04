use std::borrow::Cow;
use std::fmt::{Result as FmtResult, Write};
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::config::CompactionConfig;
use crate::provider::{Item, Part};

pub use crate::provider::DEFAULT_CONTEXT_WINDOW;

pub const DEFAULT_RESERVE: u64 = 16_384;
pub const DEFAULT_KEEP_RECENT: u64 = 20_000;
pub const DEFAULT_IDLE_FRACTION: f64 = 0.5;
pub const DEFAULT_IDLE_SECONDS: u64 = 120;
pub const DEFAULT_BACKGROUND_FRACTION: f64 = 0.75;
const TOOL_RESULT_CHARS: usize = 2000;
const TOOL_INPUT_CHARS: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub auto: bool,
    pub reserve: u64,
    pub keep_recent: u64,
    pub idle: bool,
    pub idle_fraction: f64,
    pub idle_after: Duration,
    pub background: bool,
    pub background_fraction: f64,
}

fn fraction(value: Option<f64>, default: f64) -> f64 {
    match value {
        Some(f) if f > 0.0 && f < 1.0 => f,
        _ => default,
    }
}

impl Settings {
    pub fn from_config(c: &CompactionConfig) -> Self {
        Self {
            auto: c.auto.unwrap_or(true),
            reserve: c.reserve_tokens.unwrap_or(DEFAULT_RESERVE),
            keep_recent: c.keep_recent_tokens.unwrap_or(DEFAULT_KEEP_RECENT),
            idle: c.idle.unwrap_or(true),
            idle_fraction: fraction(c.idle_fraction, DEFAULT_IDLE_FRACTION),
            idle_after: Duration::from_secs(c.idle_seconds.unwrap_or(DEFAULT_IDLE_SECONDS)),
            background: c.background.unwrap_or(true),
            background_fraction: fraction(c.background_fraction, DEFAULT_BACKGROUND_FRACTION),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self::from_config(&CompactionConfig::default())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Manual,
    Threshold,
    Overflow,
    Idle,
    Background,
}

impl Reason {
    pub fn describe(self) -> &'static str {
        match self {
            Reason::Manual => "asked for",
            Reason::Threshold => "the context is nearly full",
            Reason::Overflow => "the provider said the context is too long",
            Reason::Idle => "the session was idle",
            Reason::Background => "the context passed three quarters while the turn went on",
        }
    }

    pub fn blocks(self) -> bool {
        !matches!(self, Reason::Background)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Started {
        reason: Reason,
        tokens: u64,
        window: u64,
        messages: usize,
    },
    Reasoning(String),
    Text(String),
    Done {
        summarized: usize,
        kept: usize,
        before: u64,
        after: u64,
    },
    Failed(String),
}

pub(crate) fn json_bytes(value: &Value) -> usize {
    #[derive(Default)]
    struct Count(usize);

    impl Write for Count {
        fn write_str(&mut self, text: &str) -> FmtResult {
            self.0 += text.len();
            Ok(())
        }
    }

    let mut count = Count::default();
    let _ = write!(count, "{value}");
    count.0
}

pub fn chars(item: &Item) -> usize {
    match item {
        Item::Contribution(value) => value.content.len(),
        Item::User(t) | Item::Summary(t) => t.len(),
        Item::Attached { text, images } => text.len() + images.len() * 64,
        Item::Assistant(parts) => parts
            .iter()
            .map(|p| match p {
                Part::Text(t) => t.len(),
                Part::Call(c) => {
                    c.name.len() + c.input.as_ref().map_or_else(String::len, json_bytes)
                }
                Part::Image(_) => 64,
                Part::Native { block, .. } => json_bytes(block),
            })
            .sum(),
        Item::ToolResults(rs) => rs.iter().map(|r| r.content.len() + r.id.len()).sum(),
    }
}

pub fn tokens(chars: usize) -> u64 {
    (chars / 4) as u64
}

pub fn cut_point(items: &[Item], keep: u64) -> usize {
    let mut used = 0;
    let mut at_prompt = None;
    let mut at_reply = None;
    for (i, item) in items.iter().enumerate().rev() {
        used += tokens(chars(item));
        if used > keep {
            break;
        }
        match item {
            Item::User(_) | Item::Attached { .. } => at_prompt = Some(i),
            Item::Assistant(_) => at_reply = Some(i),
            _ => {}
        }
    }
    let last = |want: fn(&Item) -> bool| items.iter().rposition(want);
    let cut = at_prompt
        .or(at_reply)
        .or_else(|| last(|i| matches!(i, Item::User(_) | Item::Attached { .. })))
        .or_else(|| last(|i| matches!(i, Item::Assistant(_))))
        .unwrap_or(0);
    if cut == 0 || (cut == 1 && matches!(items[0], Item::Summary(_))) {
        0
    } else {
        cut
    }
}

fn clip(s: &str, max: usize) -> Cow<'_, str> {
    if s.len() <= max {
        return Cow::Borrowed(s);
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    Cow::Owned(format!(
        "{}[… {} more characters]",
        &s[..cut],
        s.len() - cut
    ))
}

fn serialize_item(item: &Item) -> String {
    let mut s = String::new();
    match item {
        Item::Contribution(value) => {
            let _ = write!(s, "[Plugin fact]: {}", value.content);
        }
        Item::User(t) => {
            let _ = write!(s, "[User]: {t}");
        }
        Item::Attached { text, images } => {
            let _ = write!(s, "[User]: {text}");
            for image in images {
                let _ = write!(
                    s,
                    "\n[attached image {} ({}x{})]",
                    image.name, image.width, image.height
                );
            }
        }
        Item::Summary(t) => {
            let _ = write!(s, "[Summary of the conversation before this point]: {t}");
        }
        Item::Assistant(ps) => {
            for p in ps {
                match p {
                    Part::Text(t) if !t.trim().is_empty() => {
                        let _ = writeln!(s, "[Assistant]: {t}");
                    }
                    Part::Call(c) => {
                        let input = c.input.as_ref().map_or_else(
                            |s| Cow::Borrowed(s.as_str()),
                            |v| Cow::Owned(v.to_string()),
                        );
                        let _ = writeln!(
                            s,
                            "[Assistant tool call]: {}({})",
                            c.name,
                            clip(&input, TOOL_INPUT_CHARS)
                        );
                    }
                    _ => {}
                }
            }
        }
        Item::ToolResults(rs) => {
            for r in rs {
                let label = if r.is_error {
                    "Tool error"
                } else {
                    "Tool result"
                };
                let _ = writeln!(s, "[{label}]: {}", clip(&r.content, TOOL_RESULT_CHARS));
            }
        }
    }
    s.truncate(s.trim_end().len());
    s
}

pub fn serialize(items: &[Item], max_chars: usize) -> String {
    const OMITTED: &str = "[The oldest messages were left out to fit.]\n\n";
    let mut parts = Vec::new();
    let mut remaining = max_chars;
    for item in items.iter().rev() {
        let part = serialize_item(item);
        let cost = part.len() + 2;
        if !parts.is_empty() && cost > remaining {
            break;
        }
        remaining = remaining.saturating_sub(cost);
        parts.push(part);
        if remaining < 2 {
            break;
        }
    }
    let notice = if parts.len() < items.len() {
        OMITTED
    } else {
        ""
    };
    let size = parts.iter().map(|part| part.len() + 2).sum::<usize>();
    let mut out = String::with_capacity(notice.len() + size.saturating_sub(2));
    out.push_str(notice);
    let mut parts = parts.into_iter().rev();
    if let Some(first) = parts.next() {
        out.push_str(&first);
        for part in parts {
            out.push_str("\n\n");
            out.push_str(&part);
        }
    }
    out
}

pub const SYSTEM: &str = "You write handover summaries of coding sessions. Another assistant will \
continue the work from your summary alone, without the earlier messages. Reply with the summary \
only.";

pub fn request(transcript: &str, workspace: &Path, focus: Option<&str>) -> String {
    let focus = match focus {
        Some(f) => format!("\nThe user asked the summary to focus on: {f}\n"),
        None => String::new(),
    };
    format!(
        "Below is a coding session between a user and an assistant working in {}. Summarize it \
so the assistant can continue without the earlier messages. Use these sections, and leave a \
section out only if it has nothing in it:

## Goal
## Constraints and preferences
## Progress
### Done
### In progress
### Blocked
## Key decisions
## Next steps
## Critical context
Exact file paths, function and type names, commands, error messages and values the work depends \
on.

Be specific and complete; this replaces the conversation.{focus}
<conversation>
{transcript}
</conversation>",
        workspace.display()
    )
}

pub fn branch_request(transcript: &str, workspace: &Path) -> String {
    format!(
        "Below is a coding session between a user and an assistant working in {}. The user is \
about to take a different approach, so this branch is being abandoned. Summarize what it \
established, so the work is not wasted: what was tried, what was found, what is known about the \
problem now, and anything the next attempt should know. Keep it short — this is a note attached \
to the new branch, not a handover. If nothing in it is worth keeping, reply with exactly the \
word NONE and nothing else.

<abandoned branch>
{transcript}
</abandoned>",
        workspace.display()
    )
}

pub const BRANCH_NOTHING: &str = "NONE";

pub fn is_overflow(message: &str) -> bool {
    let m = message.to_lowercase();
    [
        "context length",
        "context_length",
        "maximum context",
        "context window",
        "too many tokens",
        "prompt is too long",
        "input is too long",
        "reduce the length",
        "token limit",
        "exceeds the context",
    ]
    .iter()
    .any(|p| m.contains(p))
}

#[cfg(test)]
pub mod tests_support {
    use super::{Item, Part};

    pub fn conversation(tokens: usize) -> Vec<Item> {
        let mut items = Vec::new();
        let mut left = tokens * 4;
        let mut prompt = true;
        while left > 0 {
            let take = left.min(4_000);
            left -= take;
            let text = "x".repeat(take);
            items.push(if prompt {
                Item::User(text)
            } else {
                Item::Assistant(vec![Part::Text(text)])
            });
            prompt = !prompt;
        }
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ToolCall, ToolResult};
    use serde_json::json;

    fn user(n: usize) -> Item {
        Item::User("u".repeat(n))
    }

    fn reply(n: usize) -> Item {
        Item::Assistant(vec![Part::Text("a".repeat(n))])
    }

    fn call() -> Item {
        Item::Assistant(vec![Part::Call(ToolCall {
            id: "c".into(),
            name: "bash".into(),
            input: Ok(json!({"command": "ls"})),
        })])
    }

    fn result(n: usize) -> Item {
        Item::ToolResults(vec![ToolResult {
            provenance: None,
            id: "c".into(),
            content: "r".repeat(n),
            images: Vec::new(),
            is_error: false,
            diff: None,
        }])
    }

    #[test]
    fn byte_count_matches_compact_json_display() {
        for value in [
            json!(null),
            json!("α\n\t\"\\\u{1f}"),
            json!({"key": [true, -20, 0.25, "🦀"]}),
        ] {
            assert_eq!(json_bytes(&value), value.to_string().len());
        }
    }

    #[test]
    fn the_cut_keeps_recent_turns_and_never_splits_a_call() {
        let items = vec![
            user(400),
            reply(400),
            user(400),
            call(),
            result(400),
            reply(400),
        ];
        assert_eq!(
            cut_point(&items, 250),
            3,
            "keeps the call, its result and the reply"
        );
        assert_eq!(cut_point(&items, 350), 2, "prefers starting at a prompt");
        assert_eq!(
            cut_point(&items, 10_000),
            0,
            "everything fits: nothing to do"
        );
        let big = vec![user(400), reply(400), user(400), reply(100_000)];
        assert_eq!(cut_point(&big, 250), 2);
        let done = vec![Item::Summary("s".into()), user(400), reply(100_000)];
        assert_eq!(cut_point(&done, 10), 0);
    }

    #[test]
    fn serialization_cuts_tool_output_and_drops_the_oldest_when_too_long() {
        let items = vec![
            Item::Summary("before".into()),
            user(10),
            call(),
            result(5000),
        ];
        let text = serialize(&items, 100_000);
        assert!(text.starts_with("[Summary of the conversation before this point]: before"));
        assert!(text.contains("[Assistant tool call]: bash({\"command\":\"ls\"})"));
        assert!(text.contains("[… 3000 more characters]"));
        let short = serialize(&items, 1000);
        assert!(short.starts_with("[The oldest messages were left out to fit.]"));
        assert!(!short.contains("before"));
    }

    #[test]
    fn serialization_keeps_the_longest_suffix_that_fits() {
        let choices = [
            (Item::User("α  ".into()), "[User]: α"),
            (Item::Assistant(vec![Part::Text(" ".into())]), ""),
            (
                Item::Assistant(vec![Part::Text("reply\n".into())]),
                "[Assistant]: reply",
            ),
        ];
        for mut sequence in 0..3_usize.pow(5) {
            let (items, rendered): (Vec<_>, Vec<_>) = (0..5)
                .map(|_| {
                    let (item, text) = &choices[sequence % choices.len()];
                    sequence /= choices.len();
                    (item.clone(), *text)
                })
                .unzip();
            for len in 0..=items.len() {
                let rendered = &rendered[..len];
                for budget in 0..=100 {
                    let start = (0..len)
                        .find(|&i| {
                            i + 1 == len
                                || rendered[i..].iter().map(|p| p.len() + 2).sum::<usize>()
                                    <= budget
                        })
                        .unwrap_or(0);
                    let notice = if start == 0 {
                        ""
                    } else {
                        "[The oldest messages were left out to fit.]\n\n"
                    };
                    assert_eq!(
                        serialize(&items[..len], budget),
                        format!("{notice}{}", rendered[start..].join("\n\n"))
                    );
                }
            }
        }
    }

    #[test]
    fn overflow_messages() {
        assert!(is_overflow(
            "mock returned 400: This model's maximum context length is 131072 tokens"
        ));
        assert!(is_overflow(
            "prompt is too long: 210000 tokens > 200000 maximum"
        ));
        assert!(!is_overflow("mock returned 401: invalid api key"));
    }
}
