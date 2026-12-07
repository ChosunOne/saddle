use super::{Action, Answer, Choice, Phase, Question, RunnerEvent, read_frame, write_frame};
use crate::agent::{ATTACHED, Agent, End, Steer, shared_shell};
use crate::cancel;
use crate::diagnostics;
use crate::provider::{Item, Part};
use crate::questions::{Asked, Outcome, Reply, Selection};
use crate::session::Session;
use crate::term::clean_text;
use crate::tui::{self, AgentEvent, Command};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::VecDeque;
use std::io::BufReader;
use std::mem::take;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(10);
const SHUTDOWN: Duration = Duration::from_secs(3);
const WRITE_TIMEOUT: Duration = Duration::from_millis(250);
const INPUT_QUEUE: usize = 16;
const OUTPUT_QUEUE: usize = 32;
const COMMAND_QUEUE: usize = 8;
const STEER_QUEUE: usize = 8;
const INPUT_BYTES: usize = 64 * 1024;
const OUTPUT_CHUNK: usize = 4096;
const HISTORY_BYTES: usize = 32 * 1024;
const NOTE_BYTES: usize = 8 * 1024;
const GRANTS_BYTES: usize = 16 * 1024;
const CONFIG_ERROR_BYTES: usize = 1024;
const QUESTION_BYTES: usize = 24 * 1024;
const QUESTION_CHOICES: usize = 16;

pub(super) fn run(
    stream: UnixStream,
    agent: Agent,
    session: Session,
    conversation: String,
    notes: Vec<String>,
    items: Vec<Item>,
) -> Result<()> {
    let mut seed = [0; 8];
    getrandom::fill(&mut seed).map_err(|error| anyhow!("runner question ID seed: {error}"))?;
    let question_id = u64::from_ne_bytes(seed) & (u64::MAX >> 1);
    let profile = session.setup.profile.clone();
    let steering = agent.steering();
    let input = stream.try_clone()?;
    let mut output = stream.try_clone()?;
    output.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let (action_tx, actions) = mpsc::sync_channel(INPUT_QUEUE);
    let mut reader = Some(
        thread::Builder::new()
            .name("runner-input".into())
            .spawn(move || {
                let mut input = BufReader::new(input);
                loop {
                    match read_frame::<Action>(&mut input) {
                        Ok(None) => return Ok(false),
                        Ok(Some(Action::Stop)) => return Ok(true),
                        Ok(Some(action)) => action_tx
                            .try_send(action)
                            .map_err(|_| anyhow!("runner input queue is full or closed"))?,
                        Err(_) => bail!("invalid runner action frame"),
                    }
                }
            })?,
    );
    let (event_tx, event_rx) = mpsc::sync_channel(OUTPUT_QUEUE);
    let writer = thread::Builder::new()
        .name("runner-output".into())
        .spawn(move || {
            for event in event_rx {
                write_frame(&mut output, &event)?;
            }
            Ok(())
        });
    let writer = match writer {
        Ok(writer) => writer,
        Err(error) => {
            let _ = stream.shutdown(Shutdown::Read);
            return Err(error).context("starting runner output");
        }
    };

    let mut wire = Wire {
        tx: event_tx,
        text: String::new(),
    };
    let result = (|| {
        wire.event(RunnerEvent::Ready { conversation })?;
        wire.event(RunnerEvent::Profile(profile.clone()))?;
        wire.grants(&diagnostics::report(&session))?;
        let mut left = NOTE_BYTES;
        for note in notes {
            if left == 0 {
                break;
            }
            let note = prefix(&note, left.saturating_sub(1));
            left = left.saturating_sub(note.len() + 1);
            wire.text(note)?;
            wire.text("\n")?;
        }
        for line in history(items) {
            wire.text(&line)?;
        }
        wire.event(RunnerEvent::Phase(Phase::Idle))?;
        cancel::reset();
        let (commands, cmd_rx) = mpsc::channel();
        let (ev_tx, events) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("runner-agent".into())
            .spawn(move || tui::work(agent, session, cmd_rx, ev_tx, true))?;
        let mut bridge = Bridge::new(commands, steering, profile, question_id, &mut wire);
        let result = bridge.drive(&actions, &events, &mut reader, &writer);
        bridge.stop(&worker, result.as_ref().is_ok_and(|stop| *stop));
        let closed =
            join_before(worker, SHUTDOWN, "agent")?.map_err(|_| anyhow!("the runner agent failed"));
        if result.as_ref().is_ok_and(|stop| *stop) && closed.is_ok() {
            bridge.wire.event(RunnerEvent::Phase(Phase::Stopped))?;
        }
        result.and_then(|stop| closed.map(|()| stop))
    })();
    let _ = stream.shutdown(Shutdown::Read);
    drop(wire);
    let flushed = join_before(writer, WRITE_TIMEOUT + WRITE_TIMEOUT, "output");
    if flushed.is_err() {
        let _ = stream.shutdown(Shutdown::Write);
    }
    match result {
        Ok(false) => Ok(()),
        Ok(true) => flushed?,
        Err(error) => Err(error),
    }
}

fn join_before<T>(thread: JoinHandle<T>, timeout: Duration, label: &str) -> Result<T> {
    let until = Instant::now() + timeout;
    while !thread.is_finished() {
        if Instant::now() >= until {
            bail!("runner {label} did not stop in time");
        }
        thread::sleep(TICK);
    }
    thread
        .join()
        .map_err(|_| anyhow!("runner {label} panicked"))
}

struct Wire {
    tx: SyncSender<RunnerEvent>,
    text: String,
}

impl Wire {
    fn send(&self, event: RunnerEvent) -> Result<()> {
        self.tx
            .try_send(event)
            .map_err(|_| anyhow!("runner output queue is full or closed"))
    }

    fn flush(&mut self) -> Result<()> {
        if !self.text.is_empty() {
            let text = take(&mut self.text);
            self.send(RunnerEvent::Output(text))?;
        }
        Ok(())
    }

    fn event(&mut self, event: RunnerEvent) -> Result<()> {
        self.flush()?;
        self.send(event)
    }

    fn grants(&mut self, report: &str) -> Result<()> {
        let report = if report.len() > GRANTS_BYTES {
            let marker = "\n[grants report truncated]\n";
            format!(
                "{}{}",
                clean_text(prefix(report, GRANTS_BYTES - marker.len())),
                marker
            )
        } else {
            clean_text(report).into_owned()
        };
        self.event(RunnerEvent::Grants(report))
    }

    fn text(&mut self, mut text: &str) -> Result<()> {
        while !text.is_empty() {
            let n = prefix(text, OUTPUT_CHUNK - self.text.len()).len();
            self.text.push_str(&clean_text(&text[..n]));
            text = &text[n..];
            if !text.is_empty() || self.text.len() == OUTPUT_CHUNK {
                self.flush()?;
            }
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
enum InFlight {
    Turn,
    Config,
}

struct Bridge<'a> {
    commands: Sender<Command>,
    steering: Steer,
    outstanding_steers: usize,
    queued: VecDeque<Command>,
    busy: Option<InFlight>,
    background: bool,
    interrupted: bool,
    profile: Option<String>,
    question: Option<(u64, Arc<Asked>)>,
    question_id: u64,
    wire: &'a mut Wire,
}

impl<'a> Bridge<'a> {
    fn new(
        commands: Sender<Command>,
        steering: Steer,
        profile: Option<String>,
        question_id: u64,
        wire: &'a mut Wire,
    ) -> Self {
        Self {
            commands,
            steering,
            profile,
            wire,
            outstanding_steers: 0,
            queued: VecDeque::new(),
            busy: None,
            background: false,
            interrupted: false,
            question: None,
            question_id,
        }
    }

    fn drive(
        &mut self,
        actions: &Receiver<Action>,
        events: &Receiver<AgentEvent>,
        reader: &mut Option<JoinHandle<Result<bool>>>,
        writer: &JoinHandle<Result<()>>,
    ) -> Result<bool> {
        loop {
            if reader.as_ref().is_some_and(JoinHandle::is_finished) {
                return reader
                    .take()
                    .context("runner reader missing")?
                    .join()
                    .map_err(|_| anyhow!("runner input panicked"))?;
            }
            if writer.is_finished() {
                bail!("runner output disconnected");
            }
            for _ in 0..64 {
                match events.try_recv() {
                    Ok(event) => self.agent(event)?,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => bail!("the runner agent disconnected"),
                }
            }
            if self
                .question
                .as_ref()
                .is_some_and(|(_, asked)| !asked.open())
            {
                self.clear_question(None, true)?;
            }
            for _ in 0..INPUT_QUEUE {
                match actions.try_recv() {
                    Ok(action) => self.action(action)?,
                    Err(_) => break,
                }
            }
            if !reader.as_ref().is_some_and(JoinHandle::is_finished) {
                self.dispatch()?;
            }
            self.wire.flush()?;
            match events.recv_timeout(TICK) {
                Ok(event) => self.agent(event)?,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("the runner agent disconnected"),
            }
        }
    }

    fn phase(&mut self, phase: Phase) -> Result<()> {
        self.wire.event(RunnerEvent::Phase(phase))
    }

    fn reject(&mut self, text: &str) -> Result<()> {
        self.wire.text("\n[runner: ")?;
        self.wire.text(text)?;
        self.wire.text("]\n")
    }

    fn enqueue(&mut self, command: Command) -> Result<()> {
        if self.queued.len() == COMMAND_QUEUE {
            return self.reject("command queue is full");
        }
        self.queued.push_back(command);
        Ok(())
    }

    fn action(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Prompt(text) if valid_input(&text) => {
                self.enqueue(Command::Prompt { text, skill: None })
            }
            Action::Steer(text) if valid_input(&text) => {
                if self.busy != Some(InFlight::Turn) || self.interrupted {
                    return self.reject("no active turn to steer");
                }
                if self.outstanding_steers == STEER_QUEUE {
                    return self.reject("steering queue is full");
                }
                self.outstanding_steers += 1;
                self.steering.push(text);
                Ok(())
            }
            Action::Prompt(_) | Action::Steer(_) => self.reject("invalid prompt or steering text"),
            Action::Answer { id, answer } => {
                let Some((_, asked)) = self
                    .question
                    .as_ref()
                    .filter(|(current, asked)| *current == id && asked.open())
                else {
                    return self.reject("question is no longer current");
                };
                let Some(outcome) = answer_question(asked, answer) else {
                    return self.reject("invalid answer for this question");
                };
                self.clear_question(Some(outcome), true)
            }
            Action::Interrupt => {
                if self.busy == Some(InFlight::Turn) || self.question.is_some() {
                    self.interrupted = true;
                    cancel::request();
                    self.steering.take();
                    self.clear_question(Some(Outcome::Dismissed), true)?;
                }
                self.queued
                    .retain(|command| !matches!(command, Command::Prompt { .. }));
                self.background = false;
                Ok(())
            }
            Action::Profile(name) => {
                if name.as_deref().is_some_and(|name| {
                    name.is_empty()
                        || name.len() > 64
                        || !name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                }) {
                    return self.reject("invalid profile name");
                }
                self.enqueue(Command::ManagedProfile(name))
            }
            Action::Reload => self.enqueue(Command::Reload),
            Action::Stop => unreachable!("the reader handles stop out of band"),
        }
    }

    fn dispatch(&mut self) -> Result<()> {
        if self.busy.is_some() || self.question.is_some() {
            return Ok(());
        }
        let command = self
            .queued
            .pop_front()
            .or_else(|| self.background.then_some(Command::BackgroundTurn));
        let Some(command) = command else {
            return Ok(());
        };
        if let Command::Prompt { text, .. } = &command {
            self.show_user(text)?;
        }
        cancel::reset();
        if matches!(command, Command::Prompt { .. } | Command::BackgroundTurn) {
            self.background = false;
            self.interrupted = false;
            self.busy = Some(InFlight::Turn);
            self.phase(Phase::Running)?;
        } else {
            self.busy = Some(InFlight::Config);
        }
        self.commands
            .send(command)
            .map_err(|_| anyhow!("the runner agent disconnected"))
    }

    fn agent(&mut self, event: AgentEvent) -> Result<()> {
        match event {
            AgentEvent::Text(text) => {
                self.wire.text(prefix(&text, INPUT_BYTES))?;
                if text.len() > INPUT_BYTES {
                    self.wire.text("\n[output truncated]\n")?;
                }
                Ok(())
            }
            AgentEvent::Steered(text) => {
                self.outstanding_steers = self.outstanding_steers.saturating_sub(1);
                self.show_user(&text)
            }
            AgentEvent::BackgroundReady => {
                self.background = true;
                Ok(())
            }
            AgentEvent::TurnEnd(end) => {
                self.clear_question(None, false)?;
                self.busy = None;
                self.steering.take();
                self.outstanding_steers = 0;
                self.wire.text("\n")?;
                self.phase(match end {
                    End::Cancelled => Phase::TurnInterrupted,
                    End::Failed => Phase::TurnFailed,
                    _ => Phase::Finished,
                })
            }
            AgentEvent::Configured(profile) => {
                self.busy = None;
                if self.profile != profile {
                    self.profile = profile.clone();
                    self.wire.event(RunnerEvent::Profile(profile))?;
                }
                Ok(())
            }
            AgentEvent::Grants(report) => self.wire.grants(&report),
            AgentEvent::ConfigurationError(error) => {
                self.reject(prefix(&error, CONFIG_ERROR_BYTES))
            }
            AgentEvent::Ask(asked) => self.ask(asked),
            AgentEvent::Fatal(_) => bail!("the runner agent failed"),
            AgentEvent::Closed => bail!("the runner agent closed unexpectedly"),
            _ => Ok(()),
        }
    }

    fn show_user(&mut self, text: &str) -> Result<()> {
        self.wire.text("\n> ")?;
        self.wire.text(prefix(text, OUTPUT_CHUNK))?;
        if text.len() > OUTPUT_CHUNK {
            self.wire.text("…")?;
        }
        self.wire.text("\n")
    }

    fn ask(&mut self, asked: Arc<Asked>) -> Result<()> {
        if !asked.open() {
            return Ok(());
        }
        if self.interrupted || cancel::requested() {
            asked.answer(Outcome::Dismissed);
            return Ok(());
        }
        let id = self
            .question_id
            .checked_add(1)
            .context("runner question IDs exhausted")?;
        let Some(question) = displayed_question(id, &asked) else {
            asked.answer(Outcome::Unavailable(
                "the question exceeds the runner's display limits".into(),
            ));
            return Ok(());
        };
        self.clear_question(Some(Outcome::Dismissed), false)?;
        self.question_id = id;
        self.question = Some((id, asked));
        self.wire.event(RunnerEvent::Question(Some(question)))?;
        self.phase(Phase::Waiting)
    }

    fn clear_question(&mut self, answer: Option<Outcome>, running: bool) -> Result<()> {
        if let Some((_, asked)) = self.question.take() {
            if let Some(answer) = answer {
                asked.answer(answer);
            }
            self.wire.event(RunnerEvent::Question(None))?;
            if running {
                self.phase(Phase::Running)?;
            }
        }
        Ok(())
    }

    fn stop(&mut self, worker: &JoinHandle<Result<()>>, report: bool) {
        cancel::request();
        self.steering.take();
        if let Some((_, asked)) = self.question.take() {
            asked.answer(Outcome::Dismissed);
            if report {
                let _ = self.wire.event(RunnerEvent::Question(None));
            }
        }
        if !worker.is_finished() {
            let _ = self.commands.send(Command::Quit);
        }
        if report {
            let _ = self.phase(Phase::Stopping);
        }
    }
}

fn valid_input(text: &str) -> bool {
    text.len() <= INPUT_BYTES && !text.contains('\0') && !text.trim().is_empty()
}

fn answer_question(asked: &Asked, answer: Answer) -> Option<Outcome> {
    let q = &asked.question;
    let (selection, note) = match answer {
        Answer::Dismiss => return Some(Outcome::Dismissed),
        Answer::Choice { index, note }
            if index < q.choices.len()
                && (q.allow_note || note.is_empty())
                && note.len() <= INPUT_BYTES
                && !note.contains('\0') =>
        {
            (Selection::Chosen(u32::try_from(index).ok()?), note)
        }
        Answer::Typed(text) if q.allow_other && valid_input(&text) => {
            (Selection::Typed(text), String::new())
        }
        _ => return None,
    };
    Some(Outcome::Answered(Reply { selection, note }))
}

fn displayed_question(id: u64, asked: &Asked) -> Option<Question> {
    let q = &asked.question;
    if q.question.trim().is_empty()
        || q.choices.len() > QUESTION_CHOICES
        || (q.choices.is_empty() && !q.allow_other)
    {
        return None;
    }
    let mut left = QUESTION_BYTES.checked_sub(q.question.len())?;
    let mut choices = Vec::with_capacity(q.choices.len());
    for choice in &q.choices {
        left = left
            .checked_sub(choice.label.len())?
            .checked_sub(choice.description.len())?
            .checked_sub(choice.preview.len())?;
        choices.push(Choice {
            label: clean_text(&choice.label).into_owned(),
            description: clean_text(&choice.description).into_owned(),
            preview: clean_text(&choice.preview).into_owned(),
            recommended: choice.recommended,
        });
    }
    Some(Question {
        id,
        choices,
        text: clean_text(&q.question).into_owned(),
        allow_other: q.allow_other,
        allow_note: q.allow_note,
    })
}

fn prefix(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn history(items: Vec<Item>) -> VecDeque<String> {
    let mut lines = VecDeque::new();
    let mut left = HISTORY_BYTES;
    let mut append = |prefix_text: &str, text: &str| {
        if left <= prefix_text.len() + 2 || text.is_empty() {
            return;
        }
        let text = clean_text(prefix(
            text,
            (left - prefix_text.len() - 1).min(OUTPUT_CHUNK),
        ));
        let line = format!("{prefix_text}{text}\n");
        left -= line.len();
        lines.push_front(line);
    };
    for item in items.into_iter().rev() {
        match item {
            Item::User(text) | Item::Attached { text, .. } => {
                if shared_shell(&text).is_none() {
                    append(
                        "> ",
                        text.split_once(ATTACHED)
                            .map_or(&text, |(prompt, _)| prompt),
                    );
                }
            }
            Item::Assistant(parts) => {
                for part in parts.into_iter().rev() {
                    if let Part::Text(text) = part {
                        append("", &text);
                    }
                }
            }
            _ => (),
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::{Answer, Phase, RunnerEvent};
    use super::{OUTPUT_CHUNK, Wire, answer_question, displayed_question, history};
    use crate::agent::ATTACHED;
    use crate::provider::{Api, Item, Part};
    use crate::questions::{Asked, Outcome, Reply, Selection};
    use anyhow::Result;
    use saddle_wit::saddle::host::ask::{Choice as AskChoice, Question as AskQuestion};
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::mpsc;

    #[test]
    fn wire_chunks_at_utf8_boundaries_and_preserves_order() -> Result<()> {
        let (tx, events) = mpsc::sync_channel(4);
        let mut wire = Wire {
            tx,
            text: String::new(),
        };
        let first = "a".repeat(OUTPUT_CHUNK - 1);
        wire.text(&first)?;
        wire.text("猫\0tail")?;
        wire.event(RunnerEvent::Phase(Phase::Finished))?;
        assert!(matches!(events.try_recv()?, RunnerEvent::Output(text) if text == first));
        assert!(matches!(events.try_recv()?, RunnerEvent::Output(text) if text == "猫tail"));
        assert!(matches!(
            events.try_recv()?,
            RunnerEvent::Phase(Phase::Finished)
        ));
        Ok(())
    }

    #[test]
    fn replay_excludes_attached_file_bodies_and_native_blocks() {
        let saved = vec![
            Item::User(format!("open it{ATTACHED}sample\">\nsecret\n</file>")),
            Item::Assistant(vec![
                Part::Text("opened".into()),
                Part::Native {
                    api: Api::Anthropic,
                    block: json!("private reasoning"),
                },
            ]),
            Item::Summary("private summary".into()),
        ];
        assert_eq!(
            history(saved),
            VecDeque::from(["> open it\n".to_owned(), "opened\n".to_owned()])
        );
    }

    #[test]
    fn answers_must_use_a_currently_available_choice_or_allowed_input() {
        let (asked, _) = Asked::pair(AskQuestion {
            question: "Continue?".into(),
            choices: vec![AskChoice {
                label: "Yes".into(),
                description: String::new(),
                preview: String::new(),
                recommended: true,
            }],
            allow_other: false,
            allow_note: false,
        });
        let question = displayed_question(3, &asked).unwrap();
        assert_eq!(question.id, 3);
        assert!(question.choices[0].recommended);
        assert!(answer_question(&asked, Answer::Typed("yes".into())).is_none());
        assert!(
            answer_question(
                &asked,
                Answer::Choice {
                    index: 1,
                    note: String::new()
                }
            )
            .is_none()
        );
        assert!(
            answer_question(
                &asked,
                Answer::Choice {
                    index: 0,
                    note: "note".into()
                }
            )
            .is_none()
        );
        assert!(matches!(
            answer_question(
                &asked,
                Answer::Choice {
                    index: 0,
                    note: String::new()
                }
            ),
            Some(Outcome::Answered(Reply {
                selection: Selection::Chosen(0),
                ..
            }))
        ));
        assert!(matches!(
            answer_question(&asked, Answer::Dismiss),
            Some(Outcome::Dismissed)
        ));
    }
}
