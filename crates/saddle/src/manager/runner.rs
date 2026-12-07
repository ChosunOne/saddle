use std::io::BufReader;
use std::mem::take;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::Result;

use super::{LINE_BYTES, Phase, RunnerCommand, RunnerEvent, read_frame, write_frame};
use crate::agent::{ATTACHED, End, shared_shell};
use crate::provider::{Item, Part};
use crate::term::clean_text;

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
    pending: String,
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
            pending: String::new(),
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
        self.flush()?;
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

    pub(crate) fn text(&mut self, text: &str) -> Result<()> {
        let text = clean_text(text);
        for chunk in text.split_inclusive('\n') {
            let left = LINE_BYTES.saturating_sub(self.pending.len());
            self.pending
                .push_str(&chunk[..chunk.floor_char_boundary(left.min(chunk.len()))]);
            if chunk.ends_with('\n') || self.pending.len() >= LINE_BYTES.saturating_sub(4) {
                self.flush()?;
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if !self.pending.is_empty() {
            let text = take(&mut self.pending);
            self.event(RunnerEvent::Output(text))?;
        }
        Ok(())
    }

    pub(crate) fn finished(&mut self, end: &End) -> Result<()> {
        self.flush()?;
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
                    self.text("> ")?;
                    self.text(text)?;
                    self.text("\n")?;
                }
                Item::Assistant(parts) => {
                    for part in parts {
                        if let Part::Text(text) = part {
                            self.text(text)?;
                        }
                    }
                    self.flush()?;
                }
                _ => (),
            }
        }
        self.flush()
    }

    pub(crate) fn conversation(&mut self, id: Option<String>) -> Result<()> {
        self.event(RunnerEvent::Conversation(id))
    }
}
