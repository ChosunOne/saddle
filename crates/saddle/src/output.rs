use crate::cancel;
use crate::plugins::services::ModelUsage;
use crate::plugins::services::panel::PanelView;
use crate::provider::Image;
use crate::provider::{Contribution, visible_tool_text};
use crate::questions::{Asked, Outcome, Question, Questioner, Reply as Answer, Selection};
use crate::term;
use std::io;
use std::io::IsTerminal;
use std::io::Write;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};

use crate::agent::{End, Ui, call_detail};
use crate::compact;
use crate::provider::{Quota, Reply, Sink, ToolCall, Usage};
use crate::term::Terminal;
use crate::tools::ToolOutput;

pub enum Output {
    Human(Terminal),
    Json(Json),
}

impl Output {
    pub fn info(&mut self, s: &str) {
        match self {
            Output::Human(t) => t.info(s),
            Output::Json(j) => j.emit(json!({ "type": "note", "text": s })),
        }
    }

    pub fn usage(&mut self, u: Usage) {
        match self {
            Output::Human(t) => t.info(&format!(
                "tokens: {} in ({} cache read, {} cache write), {} out",
                u.input, u.cache_read, u.cache_write, u.output
            )),
            Output::Json(j) => j.emit(json!({
                "type": "usage",
                "input": u.input,
                "output": u.output,
                "cache_read": u.cache_read,
                "cache_write": u.cache_write,
            })),
        }
    }

    pub fn turn_end(&mut self, end: &End) {
        match self {
            Output::Human(t) => {
                if *end == End::Cancelled {
                    t.info("cancelled");
                }
            }
            Output::Json(j) => j.emit(json!({ "type": "turn_end", "end": end_name(end) })),
        }
    }

    pub fn opening(&mut self, provider: &str, model: &str, workspace: &str, audit: &str) {
        match self {
            Output::Human(t) => t.info(&format!("{provider} · {model} · audit {audit}")),
            Output::Json(j) => j.emit(json!({
                "type": "session",
                "provider": provider,
                "model": model,
                "workspace": workspace,
                "audit": audit,
            })),
        }
    }
}

fn end_name(end: &End) -> &'static str {
    match end {
        End::Answered => "answered",
        End::Declined => "declined",
        End::Cut => "cut",
        End::StepLimit => "step_limit",
        End::Repeating => "repeating",
        End::Failed => "failed",
        End::Cancelled => "cancelled",
    }
}

pub struct Json {
    out: Box<dyn Write>,
}

impl Json {
    pub fn stdout() -> Self {
        Self {
            out: Box::new(io::stdout()),
        }
    }

    fn emit(&mut self, event: Value) {
        let _ = writeln!(self.out, "{event}");
        let _ = self.out.flush();
    }
}

impl Sink for Output {
    fn text(&mut self, s: &str) {
        match self {
            Output::Human(t) => Sink::text(t, s),
            Output::Json(j) => j.emit(json!({ "type": "text", "text": s })),
        }
    }

    fn note(&mut self, s: &str) {
        match self {
            Output::Human(t) => t.info(s),
            Output::Json(_) => self.info(&term::clean_text(s)),
        }
    }

    fn reasoning(&mut self, s: &str) {
        match self {
            Output::Human(t) => Sink::reasoning(t, s),
            Output::Json(j) => j.emit(json!({ "type": "reasoning", "text": s })),
        }
    }

    fn quota(&mut self, quota: &Quota) {
        match self {
            Output::Human(t) => Sink::quota(t, quota),
            Output::Json(j) => j.emit(json!({
                "type": "quota",
                "tokens": quota.tokens,
                "tokens_limit": quota.tokens_limit,
                "requests": quota.requests,
                "requests_limit": quota.requests_limit,
                "credits": quota.credits,
                "percent": quota.percent,
                "reset": quota.reset,
                "windows": quota.windows,
            })),
        }
    }

    fn cancelled(&self) -> bool {
        match self {
            Output::Human(t) => Sink::cancelled(t),
            Output::Json(_) => cancel::requested(),
        }
    }
}

impl Ui for Output {
    fn contribution(&mut self, value: &Contribution) {
        match self {
            Output::Human(terminal) => terminal.info(&format!(
                "[{} contribution]\n{}",
                value.provenance.principal,
                visible_tool_text(&value.content, Some(&value.provenance))
            )),
            Output::Json(output) => {
                output.emit(json!({"type":"plugin-contribution","contribution":value}))
            }
        }
    }
    fn panels(&mut self, panels: &[PanelView]) {
        match self {
            Output::Human(terminal) => {
                for panel in panels {
                    terminal.info(&panel.text());
                }
            }
            Output::Json(output) => output.emit(json!({"type":"plugin-panels","panels":panels})),
        }
    }
    fn plugin_usage(&mut self, used: &ModelUsage) {
        match self { Output::Human(terminal) => terminal.info(&format!("[{} model request] {} input, {} output tokens",used.principal,used.usage.input,used.usage.output)), Output::Json(output) => output.emit(json!({"type":"plugin-usage","principal":used.principal,"call_id":used.call_id,"provider":used.provider,"model":used.model,"usage":used.usage,"cost":used.cost})) }
    }

    fn call(&mut self, call: &ToolCall) {
        match self {
            Output::Human(t) => t.call(call),
            Output::Json(j) => {
                let name = term::clean_text(&call.name);
                j.emit(json!({
                    "type": "call",
                    "name": name,
                    "id": call.id,
                    "input": match &call.input {
                        Ok(v) => v.clone(),
                        Err(e) => json!({ "invalid": e }),
                    },
                    "detail": call_detail(call),
                }));
            }
        }
    }

    fn attached(&mut self, images: &[Image]) {
        match self {
            Output::Human(t) => t.attached(images),
            Output::Json(j) => {
                for image in images {
                    j.emit(json!({
                        "type": "attached",
                        "name": image.name,
                        "media_type": image.media_type,
                        "width": image.width,
                        "height": image.height,
                    }));
                }
            }
        }
    }

    fn result(&mut self, out: &ToolOutput) {
        match self {
            Output::Human(t) => t.result(out),
            Output::Json(j) => j.emit(json!({
                "type": "result",
                "ok": out.ok,
                "content": out.content,
                "diff": out.diff,
                "provenance": out.provenance,
            })),
        }
    }

    fn reply(&mut self, reply: &Reply, cost: f64) {
        match self {
            Output::Human(t) => t.reply(reply, cost),
            Output::Json(j) => j.emit(json!({
                "type": "reply",
                "model": reply.model,
                "stop": reply.stop_raw,
                "usage": {
                    "input": reply.usage.input,
                    "output": reply.usage.output,
                    "cache_read": reply.usage.cache_read,
                    "cache_write": reply.usage.cache_write,
                },
                "cost": cost,
            })),
        }
    }

    fn compaction(&mut self, event: compact::Event) {
        match self {
            Output::Human(t) => t.compaction(event),
            Output::Json(j) => match event {
                compact::Event::Started {
                    reason,
                    tokens,
                    window,
                    messages,
                } => j.emit(json!({
                    "type": "compaction",
                    "phase": "started",
                    "reason": reason.describe(),
                    "tokens": tokens,
                    "window": window,
                    "messages": messages,
                })),
                compact::Event::Done {
                    summarized,
                    kept,
                    before,
                    after,
                } => j.emit(json!({
                    "type": "compaction",
                    "phase": "done",
                    "summarized": summarized,
                    "kept": kept,
                    "before": before,
                    "after": after,
                })),
                compact::Event::Failed(why) => {
                    j.emit(json!({ "type": "compaction", "phase": "failed", "why": why }))
                }
                compact::Event::Reasoning(_) | compact::Event::Text(_) => {}
            },
        }
    }
}

pub struct LineQuestions;

impl Questioner for LineQuestions {
    fn ask(&mut self, asked: Arc<Asked>, until: Option<Instant>) {
        asked.answer(at_terminal(&asked.question, until));
    }
}

fn at_terminal(question: &Question, until: Option<Instant>) -> Outcome {
    if !io::stdin().is_terminal() {
        return Outcome::Unavailable("stdin is not a terminal".into());
    }
    let mut err = io::stderr();
    let _ = writeln!(err, "\n{}", term::clean_text(&question.question));
    for (index, choice) in question.choices.iter().enumerate() {
        let description = if choice.description.is_empty() {
            String::new()
        } else {
            format!("  ({})", term::clean_text(&choice.description))
        };
        let recommended = if choice.recommended {
            "  (recommended)"
        } else {
            ""
        };
        let _ = writeln!(
            err,
            "  {}. {}{description}{recommended}",
            index + 1,
            term::clean_text(&choice.label)
        );
        for line in choice.preview.lines().take(20) {
            let _ = writeln!(err, "     {}", term::clean_text(line));
        }
    }
    if question.allow_other {
        let _ = writeln!(
            err,
            "  {}. type something",
            question.choices.len().saturating_add(1)
        );
    }
    loop {
        let _ = write!(
            err,
            "choose 1-{} (empty dismisses): ",
            question.choices.len()
        );
        let _ = err.flush();
        let Some(line) = read_line() else {
            return Outcome::Unavailable("the input ended".into());
        };
        if cancel::requested() {
            return Outcome::Dismissed;
        }
        if until.is_some_and(|until| Instant::now() >= until) {
            return Outcome::Unavailable("the person did not answer in time".into());
        }
        let typed = line.trim();
        if typed.is_empty() {
            return Outcome::Dismissed;
        }
        let other = question.choices.len().saturating_add(1);
        if question.allow_other && (typed == "t" || typed == other.to_string()) {
            let _ = write!(err, "answer: ");
            let _ = err.flush();
            let Some(text) = read_line() else {
                return Outcome::Unavailable("the input ended".into());
            };
            if text.trim().is_empty() {
                continue;
            }
            return Outcome::Answered(Answer {
                selection: Selection::Typed(text.trim().to_owned()),
                note: String::new(),
            });
        }
        let Ok(choice) = typed.parse::<usize>() else {
            let _ = writeln!(err, "not one of the choices");
            continue;
        };
        if choice == 0 || choice > question.choices.len() {
            let _ = writeln!(err, "not one of the choices");
            continue;
        }
        let mut note = String::new();
        if question.allow_note {
            let _ = write!(err, "note (empty for none): ");
            let _ = err.flush();
            note = read_line()
                .map(|line| line.trim().to_owned())
                .unwrap_or_default();
        }
        return Outcome::Answered(Answer {
            selection: Selection::Chosen(choice as u32 - 1),
            note,
        });
    }
}

fn read_line() -> Option<String> {
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) => None,
        Ok(_) => Some(line),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Result;
    use std::sync::Arc;
    use std::sync::Mutex;

    fn captured() -> (Json, Arc<Mutex<Vec<u8>>>) {
        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, b: &[u8]) -> Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> Result<()> {
                Ok(())
            }
        }
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = Json {
            out: Box::new(Shared(buf.clone())),
        };
        (sink, buf)
    }

    fn events(buf: &Arc<Mutex<Vec<u8>>>) -> Vec<Value> {
        let raw = buf.lock().unwrap().clone();
        String::from_utf8(raw)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l:?}")))
            .collect()
    }

    #[test]
    fn every_event_is_one_line_and_parses() {
        let (json, buf) = captured();
        let mut out = Output::Json(json);
        out.opening("mock", "mock-model", "/ws", "/state/audit/a.jsonl");
        Sink::text(&mut out, "hello\nworld");
        out.info("a note");
        out.usage(Usage {
            input: 10,
            output: 2,
            cache_read: 5,
            cache_write: 0,
        });
        out.turn_end(&End::Answered);
        let events = events(&buf);
        assert_eq!(events.len(), 5, "{events:?}");
        assert_eq!(events[0]["type"], "session");
        assert_eq!(events[0]["workspace"], "/ws");
        assert_eq!(events[1]["text"], "hello\nworld");
        assert_eq!(events[2]["type"], "note");
        assert_eq!(events[3]["type"], "usage");
        assert_eq!(events[3]["cache_read"], 5);
        assert_eq!(events[4]["end"], "answered");
    }

    #[test]
    fn json_notes_are_cleaned_but_info_and_stream_text_are_not() {
        let (json, buf) = captured();
        let mut out = Output::Json(json);
        let text = "界\x1b\né\tb";
        out.info(text);
        Sink::note(&mut out, text);
        Sink::text(&mut out, text);
        let events = events(&buf);
        assert_eq!(events[0]["text"], text);
        assert_eq!(events[1]["text"], "界\né\tb");
        assert_eq!(events[2]["text"], text);
    }

    #[test]
    fn a_tool_call_carries_its_arguments_and_a_broken_one_says_so() {
        let (json, buf) = captured();
        let mut out = Output::Json(json);
        out.call(&ToolCall {
            id: "t1".into(),
            name: "ls".into(),
            input: Ok(json!({"path": "src"})),
        });
        out.call(&ToolCall {
            id: "t2".into(),
            name: "read".into(),
            input: Err("not json".into()),
        });
        let events = events(&buf);
        assert_eq!(events[0]["input"], json!({"path": "src"}));
        assert_eq!(events[1]["input"]["invalid"], "not json");
        assert_eq!(events[1]["name"], "read");
    }

    #[test]
    fn a_turn_end_is_spelled_for_a_program() {
        assert_eq!(end_name(&End::Answered), "answered");
        assert_eq!(end_name(&End::Cancelled), "cancelled");
        assert_eq!(end_name(&End::Repeating), "repeating");
        assert_eq!(end_name(&End::StepLimit), "step_limit");
    }
}
