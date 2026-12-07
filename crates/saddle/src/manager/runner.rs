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
use crate::provider::{Item, Part, reasoning_text};
use crate::term::clean_text;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stream {
    Text,
    Reasoning,
}

fn stream_prefix(previous: Option<Stream>, next: Stream) -> &'static str {
    match (previous, next) {
        (Some(old), new) if old == new => "",
        (Some(Stream::Reasoning), Stream::Text) => "\n",
        (Some(Stream::Text), Stream::Reasoning) => "\n[thinking]\n",
        (None, Stream::Reasoning) => "[thinking]\n",
        _ => "",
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
    pending: String,
    kind: Option<Stream>,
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
            kind: None,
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
        self.stream_text(Stream::Text, text)
    }

    pub(crate) fn reasoning(&mut self, text: &str) -> Result<()> {
        self.stream_text(Stream::Reasoning, text)
    }

    pub(crate) fn boundary(&mut self) -> Result<()> {
        if self.kind.take().is_some() {
            self.write("\n")?;
        }
        Ok(())
    }

    pub(crate) fn prompt(&mut self, text: &str) -> Result<()> {
        self.boundary()?;
        self.write("> ")?;
        self.write(text)?;
        self.write("\n")
    }

    fn stream_text(&mut self, kind: Stream, text: &str) -> Result<()> {
        if !text.is_empty() {
            self.write(stream_prefix(self.kind, kind))?;
            self.kind = Some(kind);
            self.write(text)?;
        }
        Ok(())
    }

    fn write(&mut self, text: &str) -> Result<()> {
        let text = clean_text(text);
        let mut remaining = text.as_ref();
        while !remaining.is_empty() {
            let left = LINE_BYTES - self.pending.len();
            let split = remaining.floor_char_boundary(left.min(remaining.len()));
            let (chunk, rest) = remaining.split_at(split);
            self.pending.push_str(chunk);
            if !rest.is_empty() || self.pending.len() >= LINE_BYTES - 3 {
                self.flush()?;
            }
            remaining = rest;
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
        self.boundary()?;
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
                    self.boundary()?;
                }
                _ => (),
            }
        }
        self.flush()
    }

    pub(crate) fn conversation(&mut self, id: Option<String>) -> Result<()> {
        self.boundary()?;
        self.flush()?;
        self.event(RunnerEvent::Conversation(id))
    }
}

#[cfg(test)]
mod tests {
    use super::{Stream, stream_prefix};

    #[test]
    fn reasoning_is_labelled_once_per_block_and_separated_from_the_answer() {
        assert_eq!(stream_prefix(None, Stream::Reasoning), "[thinking]\n");
        assert_eq!(
            stream_prefix(Some(Stream::Reasoning), Stream::Reasoning),
            ""
        );
        assert_eq!(stream_prefix(Some(Stream::Reasoning), Stream::Text), "\n");
        assert_eq!(
            stream_prefix(Some(Stream::Text), Stream::Reasoning),
            "\n[thinking]\n"
        );
    }
}
