use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::Result;

use super::{LINE_BYTES, Phase, RunnerCommand, RunnerEvent, push_preview, read_frame, write_frame};
use crate::agent::{ATTACHED, End, shared_shell};
use crate::provider::{Item, Part, reasoning_text};
use crate::team::{Beat, Render};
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

const ATTACHED_BIT: u64 = 1;
const TRANSCRIPTS_BIT: u64 = 2;
const ATTACHMENT_BITS: u64 = ATTACHED_BIT | TRANSCRIPTS_BIT;

#[derive(Default)]
struct Control {
    terminal: AtomicU64,
    stop: AtomicBool,
    resized: AtomicBool,
}

pub(crate) struct Observer {
    stream: UnixStream,
    supports_replace_preview: bool,
    control: Arc<Control>,
    seen: AtomicU64,
    transcripts: AtomicBool,
    phase: Phase,
}

impl Observer {
    pub(super) fn new(stream: UnixStream, supports_replace_preview: bool) -> Result<Self> {
        let control = Arc::new(Control::default());
        let reader_control = control.clone();
        let mut reader = BufReader::new(stream.try_clone()?);
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        thread::Builder::new()
            .name("manager-runner-control".into())
            .spawn(move || {
                while let Ok(Some(command)) = read_frame(&mut reader) {
                    match command {
                        RunnerCommand::Attach | RunnerCommand::AttachWithTranscripts => {
                            let old = reader_control.terminal.load(Ordering::Relaxed);
                            let generation = (old & !ATTACHMENT_BITS).wrapping_add(4);
                            let mut attachment = generation | ATTACHED_BIT;
                            if matches!(command, RunnerCommand::AttachWithTranscripts) {
                                attachment |= TRANSCRIPTS_BIT;
                            }
                            reader_control.terminal.store(attachment, Ordering::Release);
                        }
                        RunnerCommand::Detach => {
                            let old = reader_control.terminal.load(Ordering::Relaxed);
                            reader_control
                                .terminal
                                .store(old & !ATTACHMENT_BITS, Ordering::Release);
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
            supports_replace_preview,
            control,
            seen: AtomicU64::new(0),
            transcripts: AtomicBool::new(false),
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
        if self.seen.swap(now, Ordering::Relaxed) == now {
            return None;
        }
        self.transcripts
            .store(now & TRANSCRIPTS_BIT != 0, Ordering::Relaxed);
        Some(now & ATTACHED_BIT != 0)
    }

    pub(crate) fn transcripts_requested(&self) -> bool {
        self.transcripts.swap(false, Ordering::Relaxed)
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
        self.beat(Beat::call(
            preview_text(name),
            preview_text(detail),
            timeout,
        ))
    }

    pub(crate) fn result(&mut self, ok: bool, content: &str, diff: Option<&str>) -> Result<()> {
        self.beat(Beat::result(
            ok,
            preview_text(content),
            diff.map(preview_text),
            Vec::new(),
        ))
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
        for beat in history_beats(items) {
            self.beat(beat)?;
        }
        Ok(())
    }

    pub(crate) fn replace_history(&mut self, items: &[Item]) -> Result<()> {
        if self.supports_replace_preview {
            self.event(RunnerEvent::ReplacePreview(history_beats(items)))?;
        }
        Ok(())
    }

    pub(crate) fn conversation(&mut self, id: Option<String>) -> Result<()> {
        self.event(RunnerEvent::Conversation(id))
    }
}

fn history_beats(items: &[Item]) -> Vec<Beat> {
    let mut preview = Render::default();
    let start = items.len().saturating_sub(16);
    for item in &items[start..] {
        match item {
            Item::User(text) | Item::Attached { text, .. } if shared_shell(text).is_none() => {
                let text = text
                    .split_once(ATTACHED)
                    .map_or(text.as_str(), |(prompt, _)| prompt);
                push_preview(&mut preview, Beat::Prompt(preview_text(text)));
            }
            Item::Assistant(parts) => {
                for part in parts {
                    if let Part::Text(text) = part {
                        push_preview(&mut preview, Beat::Text(preview_text(text)));
                    } else if let Some(text) = reasoning_text(part) {
                        push_preview(&mut preview, Beat::Thinking(preview_text(&text)));
                    }
                }
            }
            _ => (),
        }
    }
    preview.beats
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn replacement_and_clear_are_each_sent_in_one_frame() -> Result<()> {
        let (manager, runner) = UnixStream::pair()?;
        manager.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut frames = BufReader::new(manager);
        let mut observer = Observer::new(runner, true)?;
        observer.replace_history(&[
            Item::User("prompt".into()),
            Item::Assistant(vec![
                Part::Text("first".into()),
                Part::Text(" second".into()),
            ]),
        ])?;
        observer.replace_history(&[])?;
        let Some(RunnerEvent::ReplacePreview(beats)) = read_frame(&mut frames)? else {
            panic!("expected a preview replacement");
        };
        assert_eq!(
            beats,
            [
                Beat::Prompt("prompt".into()),
                Beat::Text("first second".into())
            ]
        );
        assert!(
            matches!(read_frame(&mut frames)?, Some(RunnerEvent::ReplacePreview(beats)) if beats.is_empty())
        );
        Ok(())
    }

    #[test]
    fn transcript_requests_are_consumed_only_for_the_observed_attachment() -> Result<()> {
        let (mut manager, runner) = UnixStream::pair()?;
        let observer = Observer::new(runner, true)?;
        let mut notify = |command| -> Result<bool> {
            write_frame(&mut manager, &command)?;
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(attached) = observer.terminal() {
                    return Ok(attached);
                }
                assert!(Instant::now() < deadline, "missing attachment notification");
                thread::sleep(Duration::from_millis(1));
            }
        };

        assert!(!observer.transcripts_requested());
        assert!(notify(RunnerCommand::AttachWithTranscripts)?);
        assert!(observer.transcripts_requested());
        assert_eq!(observer.terminal(), None);
        assert!(!observer.transcripts_requested());

        assert!(notify(RunnerCommand::AttachWithTranscripts)?);
        assert!(!notify(RunnerCommand::Detach)?);
        assert!(!observer.transcripts_requested());
        assert!(notify(RunnerCommand::Attach)?);
        assert!(!observer.transcripts_requested());
        Ok(())
    }
}
