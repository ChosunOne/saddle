use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::Result;

use super::{LINE_BYTES, Phase, RunnerCommand, RunnerEvent, read_frame, write_frame};
use crate::agent::{ATTACHED, End, shared_shell};
use crate::provider::{Item, Part, reasoning_text};
use crate::team::Beat;
use crate::term::clean_text;

pub(super) fn preview_text(text: &str) -> String {
    let text = clean_text(text);
    let end = text.floor_char_boundary(text.len().min(LINE_BYTES));
    if end == text.len() {
        text.into_owned()
    } else {
        format!("{}…", &text[..end])
    }
}

#[derive(Default)]
struct Control {
    terminal: AtomicU64,
    stop: AtomicBool,
    resized: AtomicBool,
}

pub(crate) struct Observer {
    stream: UnixStream,
    control: Arc<Control>,
    seen: AtomicU64,
    phase: Phase,
}

impl Observer {
    pub(super) fn new(stream: UnixStream) -> Result<Self> {
        let control = Arc::new(Control::default());
        let reader_control = control.clone();
        let mut reader = BufReader::new(stream.try_clone()?);
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        thread::Builder::new()
            .name("manager-runner-control".into())
            .spawn(move || {
                while let Ok(Some(command)) = read_frame(&mut reader) {
                    match command {
                        RunnerCommand::Attach => {
                            let old = reader_control.terminal.load(Ordering::Relaxed);
                            reader_control
                                .terminal
                                .store((old | 1).wrapping_add(2), Ordering::Release);
                        }
                        RunnerCommand::Detach => {
                            let old = reader_control.terminal.load(Ordering::Relaxed);
                            reader_control.terminal.store(old & !1, Ordering::Release);
                        }
                        RunnerCommand::Resize => {
                            reader_control.resized.store(true, Ordering::Release)
                        }
                        RunnerCommand::Stop => break,
                    }
                }
                reader_control.stop.store(true, Ordering::Release);
            })?;
        Ok(Self {
            stream,
            control,
            seen: AtomicU64::new(0),
            phase: Phase::Starting,
        })
    }

    fn event(&mut self, event: RunnerEvent) -> Result<()> {
        if self.stopping() {
            return Ok(());
        }
        write_frame(&mut self.stream, &event)
    }

    fn phase(&mut self, phase: Phase) -> Result<()> {
        if phase != self.phase {
            self.phase = phase;
            self.event(RunnerEvent::Phase(phase))?;
        }
        Ok(())
    }

    pub(crate) fn stopping(&self) -> bool {
        self.control.stop.load(Ordering::Acquire)
    }

    pub(crate) fn resized(&self) -> bool {
        self.control.resized.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn terminal(&self) -> Option<bool> {
        let now = self.control.terminal.load(Ordering::Acquire);
        (self.seen.swap(now, Ordering::Relaxed) != now).then_some(now & 1 != 0)
    }

    pub(crate) fn state(&mut self, busy: bool, waiting: bool) -> Result<()> {
        if waiting {
            self.phase(Phase::Waiting)
        } else if busy {
            self.phase(Phase::Running)
        } else if matches!(
            self.phase,
            Phase::Starting | Phase::Waiting | Phase::Running
        ) {
            self.phase(Phase::Idle)
        } else {
            Ok(())
        }
    }

    fn beat(&mut self, beat: Beat) -> Result<()> {
        self.event(RunnerEvent::Preview(beat))
    }

    pub(crate) fn text(&mut self, text: &str) -> Result<()> {
        self.beat(Beat::Text(preview_text(text)))
    }

    pub(crate) fn reasoning(&mut self, text: &str) -> Result<()> {
        self.beat(Beat::Thinking(preview_text(text)))
    }

    pub(crate) fn prompt(&mut self, text: &str) -> Result<()> {
        self.beat(Beat::Prompt(preview_text(text)))
    }

    pub(crate) fn note(&mut self, text: &str) -> Result<()> {
        self.beat(Beat::Note(preview_text(text)))
    }

    pub(crate) fn call(&mut self, name: &str, detail: &str, timeout: Option<u64>) -> Result<()> {
        self.beat(Beat::Call {
            name: preview_text(name),
            detail: preview_text(detail),
            timeout,
        })
    }

    pub(crate) fn result(&mut self, ok: bool, content: &str, diff: Option<&str>) -> Result<()> {
        self.beat(Beat::Result {
            ok,
            content: preview_text(content),
            diff: diff.map(preview_text),
            images: Vec::new(),
        })
    }

    pub(crate) fn spend(&mut self, input: u64, output: u64, cost: f64) -> Result<()> {
        self.beat(Beat::Spend {
            input,
            output,
            cost,
        })
    }

    pub(crate) fn finished(&mut self, end: &End) -> Result<()> {
        self.phase(match end {
            End::Cancelled => Phase::TurnInterrupted,
            End::Failed => Phase::TurnFailed,
            _ => Phase::Finished,
        })
    }

    pub(super) fn history(&mut self, items: &[Item]) -> Result<()> {
        let start = items.len().saturating_sub(16);
        for item in &items[start..] {
            match item {
                Item::User(text) | Item::Attached { text, .. } if shared_shell(text).is_none() => {
                    let text = text
                        .split_once(ATTACHED)
                        .map_or(text.as_str(), |(prompt, _)| prompt);
                    self.prompt(text)?;
                }
                Item::Assistant(parts) => {
                    for part in parts {
                        if let Part::Text(text) = part {
                            self.text(text)?;
                        } else if let Some(text) = reasoning_text(part) {
                            self.reasoning(&text)?;
                        }
                    }
                }
                _ => (),
            }
        }
        Ok(())
    }

    pub(crate) fn conversation(&mut self, id: Option<String>) -> Result<()> {
        self.event(RunnerEvent::Conversation(id))
    }
}
