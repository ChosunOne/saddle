use crate::agent::{self, Agent, End, Steer, Ui};
use crate::cancel;
use crate::compact;
use crate::config::CompactionConfig;
use crate::provider::{Contribution, Image, Quota, Reply, Sink, ToolCall};
use crate::session::{Session, provider_for, session_id};
use crate::store::Store;
use crate::tools::ToolOutput;
use crate::tools::timeout;
use crate::{provider, tools};
use anyhow::{Context, Result};
use saddle_cap::Principal;
use saddle_limits as budgets;
use saddle_policy::audit::sha256_hex;
use saddle_policy::{Kind, Request};
use saddle_wit::saddle::host::workers::Operation;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const RENDER_BEATS: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusMessage {
    pub from: String,
    pub to: String,
    pub text: String,
}

struct Delivered {
    message: BusMessage,
    unannounced: bool,
    unshown: bool,
}

#[derive(Default)]
struct Bus {
    messages: VecDeque<Delivered>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueState {
    Pending,
    Claimed { by: String },
    Done { ok: bool },
    Lost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueItem {
    pub id: u64,
    pub command: String,
    pub why: String,
    pub owner: String,
    pub state: QueueState,
}

impl Queue {
    fn forget_worker(&mut self, name: &str) {
        self.items.retain_mut(|item| {
            if let QueueState::Claimed { by } = &item.state {
                if by != name {
                    return true;
                }
                item.state = QueueState::Lost;
                item.claimed_at = None;
            }
            item.owner != name
        });
        self.trim();
    }

    fn view(&self) -> Vec<QueueItem> {
        self.items
            .iter()
            .map(|item| QueueItem {
                id: item.id,
                command: item.command.clone(),
                why: item.why.clone(),
                owner: item.owner.clone(),
                state: item.state.clone(),
            })
            .collect()
    }

    fn waiting(&self) -> usize {
        self.items
            .iter()
            .filter(|item| matches!(item.state, QueueState::Pending | QueueState::Claimed { .. }))
            .count()
    }

    fn trim(&mut self) {
        let done = self
            .items
            .iter()
            .filter(|item| matches!(item.state, QueueState::Done { .. } | QueueState::Lost))
            .count();
        let mut over = done.saturating_sub(QUEUE_DONE);
        if over == 0 {
            return;
        }
        self.items.retain(|item| {
            let finished = matches!(item.state, QueueState::Done { .. } | QueueState::Lost);
            if finished && over > 0 {
                over -= 1;
                false
            } else {
                true
            }
        });
    }
}

struct Queued {
    id: u64,
    command: String,
    why: String,
    owner: String,
    state: QueueState,
    claimed_at: Option<Instant>,
}

#[derive(Default)]
struct Queue {
    items: Vec<Queued>,
    next: u64,
}

const BUS_MESSAGES: usize = 200;
const BUS_CHARS: usize = 8000;

const BUS_TEXT_MESSAGES: usize = 20;
const BUS_TEXT_CHARS: usize = 16_000;
const QUEUE_ITEMS: usize = 64;
const QUEUE_DONE: usize = 16;
const QUEUE_LEASE: Duration = Duration::from_secs(600);

#[derive(Clone)]
pub struct Handle {
    steer: Steer,
    interrupt: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Default)]
pub struct Steering {
    shared: Arc<Mutex<BTreeMap<String, Peer>>>,
    bus: Arc<Mutex<Bus>>,
    queue: Arc<Mutex<Queue>>,
    completions: Arc<Mutex<Completions>>,
}

impl Steering {
    pub fn say(&self, name: &str, text: String) {
        if let Ok(map) = self.shared.lock()
            && let Some(peer) = map.get(name)
        {
            peer.deliver(text);
        }
    }

    pub fn interrupt(&self, name: &str) {
        if let Ok(map) = self.shared.lock()
            && let Some(peer) = map.get(name)
            && peer.running()
        {
            peer.handle.interrupt.store(true, Ordering::SeqCst);
            peer.handle.cancel.store(true, Ordering::SeqCst);
        }
    }

    pub fn stop(&self, name: &str) {
        if let Ok(map) = self.shared.lock()
            && let Some(peer) = map.get(name)
            && peer.live()
        {
            peer.handle.stop.store(true, Ordering::SeqCst);
            peer.handle.interrupt.store(true, Ordering::SeqCst);
            peer.handle.cancel.store(true, Ordering::SeqCst);
            let _ = peer.jobs.send(Job::Wake);
        }
    }

    pub fn remove(&self, name: &str, conversation: &str) -> bool {
        let Ok(mut map) = self.shared.lock() else {
            return false;
        };
        if !map
            .get(name)
            .is_some_and(|peer| peer.conversation == conversation && peer.finished())
        {
            return false;
        }
        self.forget_worker(name);
        map.remove(name);
        true
    }

    fn register(&self, name: &str, peer: Peer) {
        if let Ok(mut map) = self.shared.lock() {
            if map.contains_key(name) {
                self.forget_worker(name);
            }
            map.insert(name.to_owned(), peer);
        }
    }

    fn forget_worker(&self, name: &str) {
        if let Ok(mut done) = self.completions.lock() {
            done.entries.retain(|entry| entry.name != name);
            done.dropped.remove(name);
        }
        if let Ok(mut bus) = self.bus.lock() {
            bus.messages.retain(|entry| {
                let message = &entry.message;
                message.from != name && message.to != name
            });
        }
        if let Ok(mut queue) = self.queue.lock() {
            queue.forget_worker(name);
        }
    }

    pub fn views(&self) -> Vec<Render> {
        views(&self.shared)
    }

    pub fn bus(&self) -> Vec<BusMessage> {
        self.bus
            .lock()
            .map(|bus| {
                bus.messages
                    .iter()
                    .map(|entry| entry.message.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn queue(&self) -> Vec<QueueItem> {
        self.queue
            .lock()
            .map(|queue| queue.view())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Beat {
    Prompt(String),
    Text(String),
    Thinking(String),
    Call {
        name: String,
        detail: String,
        timeout: Option<u64>,
        #[serde(default)]
        started: Option<SystemTime>,
    },
    Result {
        ok: bool,
        content: String,
        diff: Option<String>,
        images: Vec<Image>,
        #[serde(default)]
        ended: Option<SystemTime>,
    },
    Note(String),
    Spend {
        input: u64,
        output: u64,
        cost: f64,
    },
}

impl Beat {
    pub(crate) fn call(name: String, detail: String, timeout: Option<u64>) -> Self {
        let started = matches!(name.as_str(), "bash" | "run_binary").then(SystemTime::now);
        Self::Call {
            name,
            detail,
            timeout,
            started,
        }
    }

    pub(crate) fn result(
        ok: bool,
        content: String,
        diff: Option<String>,
        images: Vec<Image>,
    ) -> Self {
        Self::Result {
            ok,
            content,
            diff,
            images,
            ended: Some(SystemTime::now()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Render {
    pub name: String,
    pub conversation: String,
    pub brief: String,
    pub model: String,
    pub state: String,
    pub turns: usize,
    pub beats: Vec<Beat>,
    pub error: Option<String>,
    pub finished: bool,
}

impl Render {
    pub(crate) fn push(&mut self, beat: Beat) {
        self.beats.push(beat);
        let over = self.beats.len().saturating_sub(RENDER_BEATS);
        if over > 0 {
            self.beats.drain(..over);
        }
    }

    pub(crate) fn stream(&mut self, text: &str, thinking: bool) {
        match (self.beats.last_mut(), thinking) {
            (Some(Beat::Thinking(held)), true) | (Some(Beat::Text(held)), false) => {
                held.push_str(text);
            }
            (_, true) => self.push(Beat::Thinking(text.to_owned())),
            (_, false) => self.push(Beat::Text(text.to_owned())),
        }
    }

    pub(crate) fn recent_lines(&self, limit: usize) -> Vec<Cow<'_, str>> {
        let mut out = Vec::with_capacity(limit);
        for beat in self.beats.iter().rev() {
            let room = limit - out.len();
            if room == 0 {
                break;
            }
            let line = match beat {
                Beat::Prompt(text) => {
                    out.push(Cow::Owned(format!("▸ {text}")));
                    if room > 1 {
                        out.push(Cow::Borrowed(""));
                    }
                    continue;
                }
                Beat::Text(text) | Beat::Thinking(text) => {
                    out.extend(text.lines().rev().take(room).map(Cow::Borrowed));
                    if matches!(beat, Beat::Thinking(_)) && out.len() < limit {
                        out.push(Cow::Borrowed("thinking:"));
                    }
                    continue;
                }
                Beat::Call { name, detail, .. } => format!("⚙ {name} {detail}"),
                Beat::Result { ok, content, .. } => {
                    let mark = if *ok { "✓" } else { "✗" };
                    format!("{mark} {}", first_line(content))
                }
                Beat::Note(text) => format!("· {text}"),
                Beat::Spend { input, output, .. } => format!("· {input} in · {output} out"),
            };
            out.push(Cow::Owned(line));
        }
        out.reverse();
        out
    }
}

fn views(shared: &Mutex<BTreeMap<String, Peer>>) -> Vec<Render> {
    shared
        .lock()
        .map(|map| map.values().map(Peer::render).collect())
        .unwrap_or_default()
}

fn live_count(map: &BTreeMap<String, Peer>) -> usize {
    map.values().filter(|peer| peer.live()).count()
}

enum Job {
    Start(String),
    Wake,
}

#[derive(Clone)]
struct Peer {
    conversation: String,
    handle: Handle,
    render: Arc<Mutex<Render>>,
    jobs: Sender<Job>,
}

impl Peer {
    fn render(&self) -> Render {
        let mut render = self.render.lock().map(|r| r.clone()).unwrap_or_default();
        render.conversation = self.conversation.clone();
        render
    }

    fn finished(&self) -> bool {
        self.render.lock().map(|r| r.finished).unwrap_or(false)
    }

    fn live(&self) -> bool {
        self.render.lock().map(|r| !r.finished).unwrap_or(false)
    }

    fn running(&self) -> bool {
        self.render
            .lock()
            .map(|r| r.state == "running")
            .unwrap_or(false)
    }

    fn working(&self) -> bool {
        self.render
            .lock()
            .map(|r| matches!(r.state.as_str(), "starting" | "running"))
            .unwrap_or(false)
    }

    fn deliver(&self, text: String) -> bool {
        if !self.live() {
            return false;
        }
        self.handle
            .deliver(text, || self.jobs.send(Job::Wake).is_ok())
    }
}

impl Handle {
    fn deliver(&self, text: String, wake: impl FnOnce() -> bool) -> bool {
        self.steer.push(text);
        wake()
    }
}

pub struct Manager {
    shared: Arc<Mutex<BTreeMap<String, Peer>>>,
    bus: Arc<Mutex<Bus>>,
    queue: Arc<Mutex<Queue>>,
    completions: Arc<Mutex<Completions>>,
    owns: bool,
}

#[derive(Default)]
struct Completions {
    entries: VecDeque<Completion>,
    dropped: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Completion {
    name: String,
    state: String,
    announced: bool,
    shown: bool,
}

const COMPLETIONS: usize = 32;

impl Default for Manager {
    fn default() -> Self {
        Self {
            shared: Default::default(),
            bus: Default::default(),
            queue: Default::default(),
            completions: Default::default(),
            owns: true,
        }
    }
}

impl Manager {
    pub(crate) fn child(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            bus: self.bus.clone(),
            queue: self.queue.clone(),
            completions: self.completions.clone(),
            owns: false,
        }
    }
    pub fn steering(&self) -> Steering {
        Steering {
            shared: self.shared.clone(),
            bus: self.bus.clone(),
            queue: self.queue.clone(),
            completions: self.completions.clone(),
        }
    }

    pub fn views(&self) -> Vec<Render> {
        views(&self.shared)
    }

    pub fn conversation(&self, name: &str) -> Option<String> {
        self.shared
            .lock()
            .ok()?
            .get(name)
            .map(|peer| peer.conversation.clone())
    }

    fn lookup(&self, name: &str) -> Option<Peer> {
        self.shared.lock().ok()?.get(name).cloned()
    }

    fn publish_rest(&self, render: &mut Render, state: String, failure: Option<&str>, stop: bool) {
        if !stop {
            self.completed(&render.name, &state);
        }
        render.state = state;
        if let Some(text) = failure {
            render.error = Some(text.to_owned());
            render.push(Beat::Note(format!("error: {text}")));
        }
    }

    fn completed(&self, name: &str, state: &str) {
        let Ok(mut done) = self.completions.lock() else {
            return;
        };
        let unread = |completion: &&Completion| !completion.announced;
        if done.entries.iter().any(|completion| {
            unread(&completion) && completion.name == name && completion.state == state
        }) {
            return;
        }
        done.entries.push_back(Completion {
            name: name.to_owned(),
            state: state.to_owned(),
            announced: false,
            shown: false,
        });
        if done.entries.len() > COMPLETIONS {
            if let Some(index) = done.entries.iter().position(|entry| entry.announced) {
                done.entries.remove(index);
            } else if let Some(entry) = done.entries.pop_front() {
                *done.dropped.entry(entry.name).or_default() += 1;
            }
        }
    }

    pub fn pending(&self) -> bool {
        if !self.owns {
            return false;
        }
        self.completions
            .lock()
            .map(|done| {
                !done.dropped.is_empty() || done.entries.iter().any(|entry| !entry.announced)
            })
            .unwrap_or(false)
    }

    pub fn working(&self) -> bool {
        match self.shared.lock() {
            Ok(map) => map.values().any(Peer::working),
            Err(_) => false,
        }
    }

    pub fn notices(&self, model: bool) -> Vec<String> {
        if !self.owns {
            return Vec::new();
        }
        let Ok(mut done) = self.completions.lock() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for completion in &mut done.entries {
            let unseen = if model {
                !completion.announced
            } else {
                !completion.shown
            };
            if !unseen {
                continue;
            }
            if model {
                completion.announced = true;
            } else {
                completion.shown = true;
            }
            out.push(notice_line(&completion.name, &completion.state));
        }
        if model && !done.dropped.is_empty() {
            let dropped: usize = mem::take(&mut done.dropped).into_values().sum();
            out.push(format!(
                "{dropped} earlier worker completions did not fit the notice list; read the team \
                 with agent status or roster"
            ));
        }
        out
    }

    pub fn bus_notice(&self, model: bool) -> Option<String> {
        if !self.owns {
            return None;
        }
        let mut bus = self.bus.lock().ok()?;
        let count = bus.messages.iter_mut().fold(0, |count, entry| {
            count
                + usize::from(mem::take(if model {
                    &mut entry.unannounced
                } else {
                    &mut entry.unshown
                }))
        });
        let messages = match count {
            0 => return None,
            1 => "one new worker message".into(),
            _ => format!("{count} new worker messages"),
        };
        Some(format!(
            "{messages} on the team bus; use agent with action bus if relevant"
        ))
    }

    pub fn stop_all(&mut self) -> usize {
        if !self.owns {
            return 0;
        }
        let Ok(map) = self.shared.lock() else {
            return 0;
        };
        let count = map.len();
        for peer in map.values() {
            peer.handle.stop.store(true, Ordering::SeqCst);
            peer.handle.interrupt.store(true, Ordering::SeqCst);
            peer.handle.cancel.store(true, Ordering::SeqCst);
            let _ = peer.jobs.send(Job::Wake);
        }
        cancel::request();
        count
    }

    pub fn interrupt(&self, name: &str) -> Result<String, String> {
        self.owner()?;
        let peer = self
            .lookup(name)
            .ok_or_else(|| format!("no worker {name:?} in this team"))?;
        if !peer.live() {
            return Ok(format!("{name} has finished"));
        }
        if !peer.running() {
            return Ok(format!("{name} is idle; nothing to interrupt"));
        }
        peer.handle.interrupt.store(true, Ordering::SeqCst);
        peer.handle.cancel.store(true, Ordering::SeqCst);
        Ok(format!("interrupting {name}"))
    }

    pub fn stop(&self, name: &str) -> Result<String, String> {
        self.owner()?;
        let peer = self
            .lookup(name)
            .ok_or_else(|| format!("no worker {name:?} in this team"))?;
        if !peer.live() {
            return Ok(format!("{name} has finished"));
        }
        peer.handle.stop.store(true, Ordering::SeqCst);
        peer.handle.interrupt.store(true, Ordering::SeqCst);
        peer.handle.cancel.store(true, Ordering::SeqCst);
        let _ = peer.jobs.send(Job::Wake);
        Ok(format!(
            "stopping {name}; its conversation and findings are kept"
        ))
    }

    pub fn say(&self, from: &str, to: &str, text: &str) -> Result<String, String> {
        let map = self.shared.lock().map_err(|_| "the team is unavailable")?;
        let peer = map.get(to).ok_or_else(|| {
            if to == "lead" {
                "a worker cannot message the lead: the lead is told when a worker comes to rest \
                 and reads it with status (action: status), so put findings and questions in your \
                 reply"
                    .to_owned()
            } else {
                format!(
                    "no worker {to:?}; workers exchange messages directly, without a lead relay"
                )
            }
        })?;
        if text.trim().is_empty() {
            return Err("empty message".into());
        }
        if !peer.deliver(format!("[message from {from}]\n{text}")) {
            return Err(format!("{to} has finished; start a new worker"));
        }
        if let Ok(mut bus) = self.bus.lock() {
            bus.messages.push_back(Delivered {
                message: BusMessage {
                    from: from.to_owned(),
                    to: to.to_owned(),
                    text: text.chars().take(BUS_CHARS).collect(),
                },
                unannounced: !self.owns,
                unshown: !self.owns,
            });
            while bus.messages.len() > BUS_MESSAGES {
                bus.messages.pop_front();
            }
        }
        Ok(format!("delivered to {to}"))
    }

    pub fn inspect(&self, name: &str) -> Result<String, String> {
        let peer = self
            .lookup(name)
            .ok_or_else(|| format!("no worker {name:?} in this team"))?;
        let empty = Render::default();
        let render = peer.render.lock();
        let render = render.as_deref().unwrap_or(&empty);
        let mut out = format!(
            "{} · {}\nmodel: {}\nbrief: {}\nturns: {}\n",
            render.name, render.state, render.model, render.brief, render.turns
        );
        if let Some(error) = &render.error {
            out.push_str(&format!("error: {error}\n"));
        }
        if render.state.starts_with("idle") {
            out.push_str(&format!(
                "waiting for you: reply with agent send to {name}\n"
            ));
        } else if render.state == "failed" {
            out.push_str(
                "a failed worker cannot be sent to; start another if the work continues\n",
            );
        }
        for line in render.recent_lines(12) {
            let _ = writeln!(out, "{line}");
        }
        Ok(out)
    }

    pub fn roster(&self) -> String {
        let Ok(map) = self.shared.lock() else {
            return "the team is unavailable".into();
        };
        if map.is_empty() {
            return "no live workers in this session".into();
        }
        let mut out = String::new();
        for (name, peer) in map.iter() {
            let render = peer.render.lock();
            let (state, model, turns) = render
                .as_deref()
                .map(|r| (r.state.as_str(), r.model.as_str(), r.turns))
                .unwrap_or_default();
            let _ = writeln!(out, "{name} · {state} · {model} · {turns} turns");
        }
        out
    }

    pub fn enqueue(&self, from: &str, command: &str, why: &str) -> Result<String, String> {
        self.member(from)?;
        let command = command.trim();
        if command.is_empty() {
            return Err("a queued command needs a command".into());
        }
        if command.len() > 4096 {
            return Err("a queued command is at most 4096 bytes".into());
        }
        let mut queue = self
            .queue
            .lock()
            .map_err(|_| "the command queue is unavailable".to_string())?;
        if queue.waiting() >= QUEUE_ITEMS {
            return Err(format!(
                "the command queue is full ({QUEUE_ITEMS} commands waiting)"
            ));
        }
        queue.next += 1;
        let id = queue.next;
        queue.items.push(Queued {
            id,
            command: command.to_owned(),
            why: why.trim().to_owned(),
            owner: from.to_owned(),
            state: QueueState::Pending,
            claimed_at: None,
        });
        queue.trim();
        Ok(format!("queued #{id} for the team: {command}"))
    }

    pub fn claim(&self, from: &str) -> Result<String, String> {
        self.member(from)?;
        let mut queue = self
            .queue
            .lock()
            .map_err(|_| "the command queue is unavailable".to_string())?;
        let now = Instant::now();
        if let Some(held) = queue
            .items
            .iter_mut()
            .find(|item| matches!(item.state, QueueState::Claimed { .. }))
        {
            let expired = held
                .claimed_at
                .is_some_and(|at| now.saturating_duration_since(at) >= QUEUE_LEASE);
            if !expired {
                let QueueState::Claimed { by } = &held.state else {
                    return Err("the command queue is unavailable".into());
                };
                return Err(format!(
                    "the queue runs one command at a time: #{} is claimed by {by}",
                    held.id
                ));
            }
            held.state = QueueState::Lost;
            held.claimed_at = None;
        }
        let Some(item) = queue
            .items
            .iter_mut()
            .find(|item| item.state == QueueState::Pending)
        else {
            return Ok("nothing queued".into());
        };
        item.state = QueueState::Claimed {
            by: from.to_owned(),
        };
        item.claimed_at = Some(now);
        let why = if item.why.is_empty() {
            String::new()
        } else {
            format!("\nwhy: {}", item.why)
        };
        Ok(format!(
            "claimed #{}: {}{why}\nrun it with your own bash, then finish it with {{\"action\":\"finish\",\"id\":{},\"ok\":true}}",
            item.id, item.command, item.id
        ))
    }

    pub fn finish(&self, from: &str, id: u64, ok: bool) -> Result<String, String> {
        self.member(from)?;
        let mut queue = self
            .queue
            .lock()
            .map_err(|_| "the command queue is unavailable".to_string())?;
        let Some(item) = queue.items.iter_mut().find(|item| item.id == id) else {
            return Err(format!("no queued command #{id}"));
        };
        match &item.state {
            QueueState::Claimed { by } if by == from => {}
            QueueState::Claimed { by } => {
                return Err(format!("#{id} is claimed by {by}, not {from}"));
            }
            _ => return Err(format!("#{id} is not claimed")),
        }
        item.state = QueueState::Done { ok };
        item.claimed_at = None;
        queue.trim();
        Ok(format!("#{id} {}", if ok { "done" } else { "failed" }))
    }

    pub fn queue_text(&self) -> String {
        let Ok(queue) = self.queue.lock() else {
            return "the command queue is unavailable".into();
        };
        if queue.items.is_empty() {
            return "the command queue is empty".into();
        }
        let mut out = String::new();
        for item in &queue.items {
            let state = match &item.state {
                QueueState::Pending => "pending".to_owned(),
                QueueState::Claimed { by } => format!("running ({by})"),
                QueueState::Done { ok: true } => "done".to_owned(),
                QueueState::Done { ok: false } => "failed".to_owned(),
                QueueState::Lost => "lost (its claim expired)".to_owned(),
            };
            out.push_str(&format!(
                "#{:<3} {:<18} {}  · enqueued by {}",
                item.id, state, item.command, item.owner
            ));
            if !item.why.is_empty() {
                out.push_str(&format!(" · {}", item.why));
            }
            out.push('\n');
        }
        out
    }

    pub fn bus_text(&self) -> String {
        let Ok(bus) = self.bus.lock() else {
            return "the message bus is unavailable".into();
        };
        let bus = &bus.messages;
        if bus.is_empty() {
            return "no messages on the team bus yet".into();
        }
        let mut chosen = Vec::new();
        let mut used = 0;
        for entry in bus.iter().rev() {
            let message = &entry.message;
            let size = message.from.len() + message.to.len() + message.text.len() + 4;
            if !chosen.is_empty() && used + size > BUS_TEXT_CHARS {
                break;
            }
            used += size;
            chosen.push(message);
            if chosen.len() == BUS_TEXT_MESSAGES {
                break;
            }
        }
        let mut out = String::new();
        if chosen.len() < bus.len() {
            out.push_str(&format!(
                "(the last {} of {} messages)\n",
                chosen.len(),
                bus.len()
            ));
        }
        for message in chosen.into_iter().rev() {
            out.push_str(&format!(
                "{} → {}: {}\n",
                message.from, message.to, message.text
            ));
        }
        out
    }

    fn member(&self, name: &str) -> Result<(), String> {
        if name == "lead" {
            return Ok(());
        }
        match self.lookup(name) {
            Some(peer) if peer.live() => Ok(()),
            _ => Err(format!("{name:?} is not a live worker of this team")),
        }
    }

    fn owner(&self) -> Result<(), String> {
        if self.owns {
            Ok(())
        } else {
            Err(
                "a worker cannot start or stop the team; only the conversation that started it can"
                    .into(),
            )
        }
    }

    pub fn start(
        &mut self,
        session: &mut Session,
        who: &Principal,
        origin_principal: &str,
        name: &str,
        brief: &str,
        choice: Choice<'_>,
    ) -> Result<Result<String, String>> {
        let Choice {
            provider,
            model,
            temperature,
        } = choice;
        if origin_principal != "plugin.standard-agent"
            && origin_principal != "plugin.standard-swarm"
        {
            return Ok(Err(format!(
                "workers are requested by the shipped agent and swarm tools, not {origin_principal}"
            )));
        }
        if let Err(why) = self.owner() {
            return Ok(Err(why));
        }
        match valid_name(name) {
            Ok(()) => {}
            Err(why) => return Ok(Err(why)),
        }
        if brief.trim().is_empty() {
            return Ok(Err("a worker needs a brief".into()));
        }
        let team_workers = session.setup.tool_limits.team_workers;
        let team_steps = match session.setup.tool_limits.team_steps {
            0 => None,
            steps => Some(steps),
        };
        let live = self.shared.lock().map(|map| live_count(&map)).unwrap_or(0);
        if live >= team_workers {
            return Ok(Err(format!(
                "this session already has {live} live workers (tool-limits.team-workers)"
            )));
        }
        if self.lookup(name).is_some_and(|peer| peer.live()) {
            return Ok(Err(format!("a worker named {name:?} is already live")));
        }
        if session.engine.policy().grants(&Principal::Agent).is_none() {
            return Ok(Err("the agent has no grants to derive a worker from".into()));
        }
        let grant = Request::ModelInvoke { tokens: 0 };
        let decision = session.engine.decide(&Principal::Agent, &grant);
        session
            .audit
            .decision(&Principal::Agent, &grant, &decision)?;
        if !decision.allow {
            return Ok(Err(format!(
                "a worker is a model conversation of its own, which needs model-invoke: {}",
                decision.explanation
            )));
        }
        let mut provider = if provider.trim().is_empty() && model.trim().is_empty() {
            match session.provider_twin() {
                Some(provider) => provider,
                None => {
                    return Ok(Err(
                        "no provider is active in this session to give a worker".into(),
                    ));
                }
            }
        } else {
            match worker_provider(session, provider.trim(), model.trim()) {
                Ok(provider) => provider,
                Err(why) => return Ok(Err(why)),
            }
        };
        if let Some(temperature) = temperature
            && let Err(error) = provider.config.set_temperature(temperature)
        {
            return Ok(Err(format!(
                "could not set the worker's temperature: {error:#}"
            )));
        }
        if provider.missing_key().is_some() {
            return Ok(Err(
                "the provider needs a credential a worker cannot hold".into()
            ));
        }
        let dir = session.tmp_dir().join("team").join(name);
        if let Err(error) = fs::create_dir_all(&dir) {
            return Ok(Err(format!(
                "could not make the worker's directory: {error}"
            )));
        }
        let brief_path = dir.join("brief.md");
        if let Err(error) = fs::write(&brief_path, brief) {
            return Ok(Err(format!("could not record the worker's brief: {error}")));
        }
        let text = match fs::read(&brief_path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) => return Ok(Err(format!("could not read the worker's brief: {error}"))),
        };
        let brief_label = brief_path.display().to_string();
        let provider_name = provider.name.clone();
        let model_label = format!("{}/{}", provider.name, provider.config.model);
        session.audit.event(
            Kind::Decision,
            Some(who),
            Some(saddle_cap::Scope::Tool),
            Some(true),
            json!({
                "operation": "worker-start",
                "name": name,
                "brief": brief_label,
                "brief_sha256": sha256_hex(text.as_bytes()),
                "brief_bytes": text.len(),
                "provider": provider.name,
                "model": provider.config.model,
                "temperature": provider.config.temperature,
                "workers": live + 1,
            }),
            "live worker started from a delegated brief",
        )?;
        let id = session_id();
        let mut child = session.derive(&id)?;
        child.team = self.child();
        child.team_label = name.to_owned();
        let store = Store::open(
            &child.setup.paths.session_db(),
            child.setup.workspace.clone(),
        )
        .context("opening the worker's conversation store")?;
        let conversation = store.begin_worker(&provider_name, "")?;
        store.name(&conversation, name)?;
        let system = agent::system_prompt(&child, &[]);
        let mut declared = tools::definitions();
        declared.extend(child.declared_tools());
        let settings = compact::Settings::from_config(&CompactionConfig::default());
        let mut agent = Agent::new(
            Some(provider),
            system.clone(),
            agent::base_prompt(&child, &[]),
            declared,
            team_steps,
            Some(store),
            settings,
        );
        agent.set_context(Vec::new());
        agent.set_conversation(&conversation);
        let steer = agent.steering();
        let handle = Handle {
            steer: steer.clone(),
            interrupt: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let render = Arc::new(Mutex::new(Render {
            name: name.to_owned(),
            brief: first_line(&text).into_owned(),
            model: model_label.clone(),
            state: "starting".into(),
            ..Render::default()
        }));
        let (jobs, receive) = mpsc::channel();
        let view = render.clone();
        let watch = handle.clone();
        if let Err(error) = thread::Builder::new()
            .name(format!("saddle-worker-{name}"))
            .spawn(move || run(agent, child, receive, view, watch))
        {
            return Ok(Err(format!("could not start {name}: {error}")));
        }
        self.steering().register(
            name,
            Peer {
                conversation: conversation.clone(),
                handle,
                render,
                jobs: jobs.clone(),
            },
        );
        let _ = jobs.send(Job::Start(text));
        Ok(Ok(format!(
            "started {name} on {model_label} (conversation {conversation}) · inspect, interrupt or stop it from the team view (ctrl+b); peers reach it with agent send"
        )))
    }
}

fn next_prompt(
    jobs: &Receiver<Job>,
    steer: &Steer,
    stop: &AtomicBool,
    first: bool,
) -> Option<String> {
    while !stop.load(Ordering::SeqCst) {
        if !first {
            let pending = steer.take();
            if !pending.is_empty() {
                return Some(pending.join("\n\n"));
            }
        }
        let job = jobs.recv().ok()?;
        if stop.load(Ordering::SeqCst) {
            return None;
        }
        if let Job::Start(brief) = job {
            return Some(brief);
        }
    }
    None
}

fn run(
    mut agent: Agent,
    mut session: Session,
    jobs: Receiver<Job>,
    view: Arc<Mutex<Render>>,
    handle: Handle,
) {
    let Handle {
        steer,
        interrupt,
        stop,
        cancel,
    } = handle;
    session.cancel = cancel.clone();
    let mut ui = WorkerUi {
        view: view.clone(),
        interrupt: interrupt.clone(),
        stop: stop.clone(),
    };
    let mut first = true;
    while let Some(prompt) = next_prompt(&jobs, &steer, &stop, first) {
        first = false;
        set(&view, |render| {
            render.state = "running".into();
            render.turns += 1;
            render.push(Beat::Prompt(prompt.clone()));
        });
        let end = agent.turn(&mut session, &prompt, &mut ui);
        let (state, failure) = match end {
            Ok(End::Cancelled) => ("idle (interrupted)".to_owned(), None),
            Ok(End::Answered) => ("idle".to_owned(), None),
            Ok(end) => (format!("stopped ({end:?})").to_lowercase(), None),
            Err(error) => {
                let text = format!("{error:#}");
                ("failed".to_owned(), Some(text))
            }
        };
        set(&view, |render| {
            session.team.publish_rest(
                render,
                state,
                failure.as_deref(),
                stop.load(Ordering::SeqCst),
            );
        });
        if failure.is_some() {
            break;
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        interrupt.store(false, Ordering::SeqCst);
        cancel.store(false, Ordering::SeqCst);
    }
    finish(agent, session, &view);
}

fn finish(mut agent: Agent, session: Session, view: &Arc<Mutex<Render>>) {
    agent.release_provider();
    let closed = session.close();
    drop(agent);
    set(view, |render| {
        render.state = "finished".into();
        render.finished = true;
        match &closed {
            Ok(head) => render.push(Beat::Note(format!("audit closed at {head}"))),
            Err(error) => render.push(Beat::Note(format!(
                "closing the worker's audit failed: {error:#}"
            ))),
        }
    });
}

fn set(view: &Arc<Mutex<Render>>, change: impl FnOnce(&mut Render)) {
    if let Ok(mut render) = view.lock() {
        change(&mut render);
    }
}

fn notice_line(name: &str, state: &str) -> String {
    let what = match state {
        "idle" => "finished its turn and is waiting",
        "idle (interrupted)" => "was interrupted and is waiting",
        "failed" => "failed",
        other if other.starts_with("stopped") => "stopped its turn",
        other => other,
    };
    if state == "failed" {
        format!(
            "worker {name} {what}; read it with the agent tool (action: status), then start \
             another if the work continues"
        )
    } else {
        format!(
            "worker {name} {what}; read it with the agent tool (action: status) and answer with \
             action send"
        )
    }
}

fn worker_provider(
    session: &Session,
    provider: &str,
    model: &str,
) -> Result<provider::Provider, String> {
    let paths = &session.setup.paths;
    let name = if provider.is_empty() {
        match session.provider_twin() {
            Some(current) => current.name,
            None => return Err("no provider is active in this session to give a worker".into()),
        }
    } else {
        provider.to_owned()
    };
    let model = Some(model).filter(|model| !model.is_empty());
    let asked = match model {
        Some(model) => format!("{name}/{model}"),
        None => name.clone(),
    };
    provider_for(paths, &name, model)
        .map_err(|error| format!("could not give a worker {asked:?}: {error:#}"))
}

fn valid_name(name: &str) -> Result<(), String> {
    if name == "lead" {
        return Err(
            "`lead` names the conversation that started the team; pick another name".into(),
        );
    }
    if name.is_empty() || name.len() > budgets::directory_name_bytes() {
        return Err("a worker name needs 1 to a directory-name's bytes".into());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err("a worker name is lowercase letters, digits, dash or underscore".into());
    }
    Ok(())
}

fn first_line(text: &str) -> Cow<'_, str> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    match line.char_indices().nth(160) {
        Some((end, _)) => Cow::Owned(format!("{}…", &line[..end])),
        None => Cow::Borrowed(line),
    }
}

pub struct Choice<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub temperature: Option<f64>,
}

pub fn manage(
    session: &mut Session,
    who: &Principal,
    op: Operation,
    origin: &provider::Provenance,
    temperature: Option<f64>,
) -> Result<Result<String, String>> {
    let caller = origin.principal.clone();
    let record = arguments(&op, temperature);
    let result = match op {
        Operation::Start(brief) => {
            let mut team = mem::take(&mut session.team);
            let result = team.start(
                session,
                who,
                &caller,
                &brief.name,
                &brief.brief,
                Choice {
                    provider: &brief.provider,
                    model: &brief.model,
                    temperature,
                },
            );
            session.team = team;
            result?
        }
        Operation::Send(message) => {
            let from = session.team_label.clone();
            session.team.say(&from, &message.target, &message.text)
        }
        Operation::Inspect(name) => session.team.inspect(&name),
        Operation::Interrupt(name) => session.team.interrupt(&name),
        Operation::Stop(name) => session.team.stop(&name),
        Operation::Roster => Ok(session.team.roster()),
        Operation::Enqueue(job) => {
            session
                .team
                .enqueue(&session.team_label, &job.command, &job.why)
        }
        Operation::Claim => session.team.claim(&session.team_label),
        Operation::Finish(done) => session.team.finish(&session.team_label, done.id, done.ok),
        Operation::Queue => Ok(session.team.queue_text()),
        Operation::Bus => Ok(session.team.bus_text()),
    };
    let allowed = result.is_ok();
    session.audit.event(
        Kind::Decision,
        Some(who),
        Some(saddle_cap::Scope::Tool),
        Some(allowed),
        record,
        result
            .as_ref()
            .err()
            .map(String::as_str)
            .unwrap_or("live team operation"),
    )?;
    Ok(result)
}

pub fn arguments(op: &Operation, temperature: Option<f64>) -> serde_json::Value {
    match op {
        Operation::Start(brief) => json!({
            "target": brief.name,
            "provider": brief.provider,
            "model": brief.model,
            "temperature": temperature,
            "text_bytes": brief.brief.len(),
            "text_sha256": sha256_hex(brief.brief.as_bytes()),
        }),
        Operation::Send(message) => json!({
            "target": message.target,
            "text_bytes": message.text.len(),
            "text_sha256": sha256_hex(message.text.as_bytes()),
        }),
        Operation::Inspect(name) | Operation::Interrupt(name) | Operation::Stop(name) => {
            json!({ "name": name })
        }
        Operation::Roster | Operation::Claim | Operation::Queue | Operation::Bus => json!({}),
        Operation::Enqueue(job) => json!({
            "command_bytes": job.command.len(),
            "command_sha256": sha256_hex(job.command.as_bytes()),
            "why_bytes": job.why.len(),
        }),
        Operation::Finish(done) => json!({ "id": done.id, "ok": done.ok }),
    }
}

struct WorkerUi {
    view: Arc<Mutex<Render>>,
    interrupt: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Sink for WorkerUi {
    fn text(&mut self, text: &str) {
        set(&self.view, |render| render.stream(text, false));
    }

    fn note(&mut self, text: &str) {
        set(&self.view, |render| {
            render.push(Beat::Note(text.to_owned()))
        });
    }

    fn reasoning(&mut self, text: &str) {
        set(&self.view, |render| render.stream(text, true));
    }

    fn quota(&mut self, _: &Quota) {}

    fn cancelled(&self) -> bool {
        self.stop.load(Ordering::SeqCst) || self.interrupt.load(Ordering::SeqCst)
    }
}

impl Ui for WorkerUi {
    fn call(&mut self, call: &ToolCall) {
        let detail = agent::call_detail(call);
        set(&self.view, |render| {
            render.push(Beat::call(
                call.name.clone(),
                detail,
                timeout::requested(call),
            ))
        });
    }

    fn result(&mut self, out: &ToolOutput) {
        let visible = out.visible_content().to_owned();
        set(&self.view, |render| {
            render.push(Beat::result(
                out.ok,
                visible,
                out.diff.clone(),
                out.images.clone(),
            ))
        });
    }

    fn reply(&mut self, reply: &Reply, cost: f64) {
        set(&self.view, |render| {
            render.push(Beat::Spend {
                input: reply.usage.input,
                output: reply.usage.output,
                cost,
            })
        });
    }

    fn compaction(&mut self, _: compact::Event) {}
    fn contribution(&mut self, _: &Contribution) {}
}

impl Session {
    pub(crate) fn provider_twin(&self) -> Option<provider::Provider> {
        self.extensions
            .provider
            .as_ref()
            .map(provider::Provider::twin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saddle_wit::saddle::host::workers::{Job as QueueJob, Message};
    use std::sync::Mutex;

    #[test]
    fn worker_status_takes_only_the_last_lines_without_moving_their_boundaries() {
        let mut render = Render::default();
        render.push(Beat::Prompt("prompt".into()));
        render.stream("α\r\n", false);
        render.stream("β\n", false);
        render.stream("first\nsecond\n", true);
        render.push(Beat::Note("done".into()));
        let expected = [
            "",
            "▸ prompt",
            "α",
            "β",
            "thinking:",
            "first",
            "second",
            "· done",
        ];
        for limit in 0..=expected.len() + 2 {
            assert_eq!(
                render.recent_lines(limit),
                expected[expected.len().saturating_sub(limit)..]
            );
        }
    }

    #[test]
    fn names_are_narrow_and_briefs_keep_their_first_line() {
        for name in ["a", "runtime", "tests-2", "a_b"] {
            assert!(valid_name(name).is_ok(), "{name}");
        }
        for name in ["", "lead", "Runtime", "a/b", "../x", "a.b"] {
            assert!(valid_name(name).is_err(), "{name}");
        }
        assert_eq!(
            first_line("\n  think from the test\nmore"),
            "think from the test"
        );
    }

    fn peer(state: &str, finished: bool) -> Peer {
        let (jobs, receive) = mpsc::channel();
        mem::forget(receive);
        let flag = || Arc::new(AtomicBool::new(false));
        Peer {
            conversation: "conversation".into(),
            handle: Handle {
                steer: Steer::default(),
                interrupt: flag(),
                stop: flag(),
                cancel: flag(),
            },
            render: Arc::new(Mutex::new(Render {
                state: state.into(),
                finished,
                ..Render::default()
            })),
            jobs,
        }
    }

    fn with_peers(peers: Vec<(&str, &str, bool)>) -> Manager {
        let mut map = BTreeMap::new();
        for (name, state, finished) in peers {
            map.insert(name.to_owned(), peer(state, finished));
        }
        Manager {
            shared: Arc::new(Mutex::new(map)),
            bus: Default::default(),
            queue: Default::default(),
            completions: Default::default(),
            owns: true,
        }
    }

    #[test]
    fn a_long_bus_is_bounded_and_says_what_it_left_out() {
        let team = with_peers(vec![("b", "idle", false)]);
        for index in 0..25 {
            team.say("a", "b", &format!("m{index}")).unwrap();
        }
        let text = team.bus_text();
        assert!(text.contains("m24"), "{text}");
        assert!(!text.contains("m0\n"), "{text}");
        assert!(text.contains("(the last 20 of 25 messages)"), "{text}");

        let team = with_peers(vec![("b", "idle", false)]);
        for index in 0..20 {
            team.say("a", "b", &format!("{index} {}", "y".repeat(1000)))
                .unwrap();
        }
        let text = team.bus_text();
        assert!(text.len() <= BUS_TEXT_CHARS + 200, "{}", text.len());
        assert!(
            text.contains("(the last "),
            "{}",
            &text[..40.min(text.len())]
        );
        assert!(text.contains(" of 20 messages)"), "{text}");
    }

    #[test]
    fn worker_sends_coalesce_into_independent_one_time_lead_bus_notices() {
        let lead = with_peers(vec![("b", "idle", false)]);
        let worker = lead.child();
        assert!(lead.bus_notice(true).is_none());
        lead.say("lead", "b", "lead already knows this").unwrap();
        assert!(worker.say("a", "missing", "undelivered").is_err());
        assert!(lead.bus_notice(true).is_none());
        worker.say("a", "b", "first private payload").unwrap();
        worker.say("a", "b", "second private payload").unwrap();
        assert!(
            !lead.pending(),
            "bus traffic alone must not start a model turn"
        );
        assert!(worker.bus_notice(true).is_none());
        let note = lead.bus_notice(false).unwrap();
        assert!(note.contains("2 new worker messages"), "{note}");
        assert!(note.contains("action bus"), "{note}");
        assert!(!note.contains("payload"), "{note}");
        assert!(lead.bus_notice(false).is_none());
        assert_eq!(lead.bus_notice(true).as_deref(), Some(note.as_str()));
        assert!(lead.bus_notice(true).is_none());
        assert!(lead.bus_text().contains("a → b: second private payload"));
        worker.say("a", "b", "third payload").unwrap();
        assert!(
            lead.bus_notice(true)
                .unwrap()
                .contains("one new worker message")
        );
    }

    #[test]
    fn a_worker_at_rest_is_one_notice_each_reader_sees_once() {
        let team = Manager::default();
        assert!(!team.pending());
        team.completed("runtime", "idle");
        team.completed("runtime", "idle");
        assert!(team.pending());
        let model = team.notices(true);
        assert_eq!(model.len(), 1);
        assert!(model[0].contains("runtime"), "{model:?}");
        assert!(model[0].contains("is waiting"), "{model:?}");
        assert!(model[0].contains("action: status"), "{model:?}");
        assert!(model[0].contains("action send"), "{model:?}");
        assert!(!team.pending());
        assert!(team.notices(true).is_empty(), "one turn carries it");
        assert_eq!(team.notices(false).len(), 1);
        assert!(team.notices(false).is_empty());
    }

    #[test]
    fn a_rest_that_does_not_fit_is_counted_rather_than_lost_silently() {
        let team = Manager::default();
        for index in 0..COMPLETIONS {
            team.completed(&format!("w{index}"), "idle");
        }
        team.completed("overflow", "idle");
        assert!(team.pending());
        let notes = team.notices(true);
        assert!(
            notes
                .last()
                .is_some_and(|note| note.contains("1 earlier worker completions")),
            "{notes:?}"
        );
        assert!(!team.pending());
        assert!(team.notices(true).is_empty());
    }

    #[test]
    fn only_the_lead_reads_a_worker_completion() {
        let lead = Manager::default();
        let worker = lead.child();
        worker.completed("runtime", "idle");
        assert!(lead.pending());
        assert!(!worker.pending());
        assert!(worker.notices(true).is_empty());
        assert_eq!(lead.notices(true).len(), 1);
    }

    #[test]
    fn one_unread_rest_is_one_wakeup_whatever_the_transcript_showed() {
        let team = Manager::default();
        team.completed("a", "idle");
        assert_eq!(team.notices(false).len(), 1, "the transcript shows it once");
        team.completed("a", "idle");
        assert!(team.pending());
        let model = team.notices(true);
        assert_eq!(model.len(), 1, "one wakeup, not two: {model:?}");
        assert!(!team.pending());
        team.completed("a", "idle");
        team.completed("b", "idle");
        team.completed("a", "idle");
        team.completed("a", "failed");
        assert_eq!(team.notices(true).len(), 3);
    }

    #[test]
    fn a_failed_worker_says_so_and_is_not_answered() {
        let team = Manager::default();
        team.completed("runtime", "failed");
        let notice = team.notices(true).remove(0);
        assert!(notice.contains("runtime failed"), "{notice}");
        assert!(notice.contains("start another"), "{notice}");
    }

    #[test]
    fn only_a_worker_mid_turn_keeps_a_one_shot_run_waiting() {
        assert!(with_peers(vec![("a", "running", false)]).working());
        assert!(with_peers(vec![("a", "starting", false)]).working());
        assert!(!with_peers(vec![("a", "idle", false)]).working());
        assert!(!with_peers(vec![("a", "finished", true)]).working());
    }

    #[test]
    fn a_worker_rest_is_queued_before_releasing_the_worker_state() {
        let team = with_peers(vec![("runtime", "running", false)]);
        let peer = team.lookup("runtime").unwrap();
        assert!(team.working());
        assert!(!team.pending());

        let mut render = peer.render.lock().unwrap();
        render.name = "runtime".into();
        team.child()
            .publish_rest(&mut render, "idle".into(), None, false);
        assert!(team.pending());
        drop(render);

        assert!(!team.working());
        let notices = team.notices(true);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("worker runtime"));
        assert!(!team.pending());
        assert!(team.notices(true).is_empty());
    }

    #[test]
    fn the_receiver_can_take_the_message_at_the_instant_it_is_woken() {
        let peer = peer("idle", false);
        assert!(peer.handle.deliver("one message".into(), || {
            assert_eq!(peer.handle.steer.take(), ["one message"]);
            true
        }));
        assert!(peer.handle.steer.take().is_empty());
    }

    #[test]
    fn a_wake_before_start_does_not_displace_the_brief_or_lose_the_message() {
        let team = with_peers(vec![("runtime", "starting", false)]);
        let (jobs, receive) = mpsc::channel();
        let peer = {
            let mut peers = team.shared.lock().unwrap();
            let peer = peers.get_mut("runtime").unwrap();
            peer.jobs = jobs;
            peer.clone()
        };
        team.say("lead", "runtime", "early message").unwrap();
        peer.jobs.send(Job::Start("the brief".into())).unwrap();
        let Peer { handle, jobs, .. } = peer;
        drop(jobs);
        drop(team);
        let next = |first| next_prompt(&receive, &handle.steer, &handle.stop, first);
        assert_eq!(next(true).as_deref(), Some("the brief"));
        assert_eq!(
            next(false).as_deref(),
            Some("[message from lead]\nearly message")
        );
        assert!(next(false).is_none());
    }

    #[test]
    fn a_worker_cannot_address_the_lead_and_is_told_where_its_answer_goes() {
        let team = with_peers(vec![("a", "idle", false)]);
        let refused = team.say("a", "lead", "a finding").unwrap_err();
        assert!(refused.contains("cannot message the lead"), "{refused}");
        assert!(refused.contains("action: status"), "{refused}");
        assert!(refused.contains("reply"), "{refused}");
    }

    #[test]
    fn an_interrupt_only_ends_a_turn_that_is_running() {
        let idle = with_peers(vec![("idle", "idle", false)]);
        assert_eq!(
            idle.interrupt("idle").unwrap(),
            "idle is idle; nothing to interrupt"
        );
        let running = with_peers(vec![("busy", "running", false)]);
        assert_eq!(running.interrupt("busy").unwrap(), "interrupting busy");
        let finished = with_peers(vec![("done", "finished", true)]);
        assert_eq!(finished.interrupt("done").unwrap(), "done has finished");
    }

    #[test]
    fn a_finished_worker_keeps_its_conversation_but_not_a_slot_or_its_name() {
        let team = with_peers(vec![
            ("done", "finished", true),
            ("idle", "idle", false),
            ("busy", "running", false),
        ]);
        assert_eq!(live_count(&team.shared.lock().unwrap()), 2);
        let refused = team.say("lead", "done", "hello").unwrap_err();
        assert_eq!(refused, "done has finished; start a new worker");
    }

    #[test]
    fn removing_a_stopped_worker_requires_its_conversation_and_frees_its_name() {
        let team = with_peers(vec![("done", "finished", true), ("live", "running", false)]);
        let steering = team.steering();
        assert!(!steering.remove("done", "other conversation"));
        assert!(!steering.remove("live", "conversation"));
        assert!(steering.remove("done", "conversation"));
        assert_eq!(team.conversation("done"), None);
        assert!(team.conversation("live").is_some());
        assert!(!steering.remove("done", "conversation"));
    }

    #[test]
    fn a_reused_worker_name_does_not_inherit_the_old_worker_s_state() {
        let team = with_peers(vec![("runtime", "idle", false)]);
        team.say("lead", "runtime", "old message").unwrap();
        team.enqueue("runtime", "echo old", "").unwrap();
        team.completed("runtime", "idle");
        team.shared
            .lock()
            .unwrap()
            .get("runtime")
            .unwrap()
            .render
            .lock()
            .unwrap()
            .finished = true;
        let steering = team.steering();
        assert_eq!(steering.bus().len(), 1);
        assert_eq!(steering.queue().len(), 1);
        assert!(
            team.notices(true)
                .iter()
                .any(|notice| notice.contains("runtime"))
        );
        let replacement = Peer {
            conversation: "replacement".into(),
            ..peer("starting", false)
        };
        if let Ok(mut render) = replacement.render.lock() {
            render.name = "runtime".into();
        }
        steering.register("runtime", replacement);
        assert!(steering.bus().is_empty());
        assert!(steering.queue().is_empty());
        assert!(team.notices(true).is_empty());
        let views = team.views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].name, "runtime");
        assert_eq!(views[0].conversation, "replacement");
        assert_eq!(views[0].state, "starting");
        assert!(team.say("lead", "runtime", "new message").is_ok());
    }

    #[test]
    fn a_worker_session_cannot_start_or_stop_the_team() {
        let mut team = with_peers(vec![("peer", "idle", false)]);
        team.owns = false;
        let refused = team.owner().unwrap_err();
        assert!(
            refused.contains("only the conversation that started it"),
            "{refused}"
        );
        assert!(team.stop("peer").is_err());
        assert!(team.interrupt("peer").is_err());
        team.owns = true;
        assert!(team.owner().is_ok());
    }

    #[test]
    fn a_message_at_rest_clears_an_older_interrupt() {
        let team = with_peers(vec![("idle", "idle", false)]);
        team.interrupt("idle").unwrap();
        team.say("lead", "idle", "next task").unwrap();
        let peer = team.lookup("idle").unwrap();
        assert!(!peer.handle.interrupt.load(Ordering::SeqCst));
        assert!(!peer.handle.cancel.load(Ordering::SeqCst));
    }

    #[test]
    fn the_shared_queue_runs_one_claim_at_a_time() {
        let team = with_peers(vec![("runtime", "idle", false), ("tests", "idle", false)]);
        assert_eq!(
            team.enqueue("lead", "cargo test -p saddle-cap", "not two at once")
                .unwrap(),
            "queued #1 for the team: cargo test -p saddle-cap"
        );
        team.enqueue("lead", "cargo test -p saddle-policy", "")
            .unwrap();
        let claimed = team.claim("runtime").unwrap();
        assert!(claimed.contains("cargo test -p saddle-cap"), "{claimed}");
        let busy = team.claim("tests").unwrap_err();
        assert!(busy.contains("one command at a time"), "{busy}");
        let wrong = team.finish("tests", 1, true).unwrap_err();
        assert!(wrong.contains("claimed by runtime"), "{wrong}");
        assert_eq!(team.finish("runtime", 1, true).unwrap(), "#1 done");
        let next = team.claim("tests").unwrap();
        assert!(next.contains("cargo test -p saddle-policy"), "{next}");
        let view = team.steering().queue();
        assert_eq!(view.len(), 2);
        assert_eq!(view[1].state, QueueState::Claimed { by: "tests".into() });
        assert_eq!(team.finish("tests", 2, false).unwrap(), "#2 failed");
        assert_eq!(
            team.steering().queue()[1].state,
            QueueState::Done { ok: false }
        );
        let gone = with_peers(vec![("done", "finished", true)]);
        assert!(gone.enqueue("done", "true", "").is_err());
        assert!(gone.claim("done").is_err());
    }

    #[test]
    fn a_claim_whose_lease_ran_out_frees_the_queue() {
        let team = with_peers(vec![("runtime", "idle", false), ("tests", "idle", false)]);
        team.enqueue("lead", "cargo test -p saddle-cap", "")
            .unwrap();
        team.enqueue("lead", "cargo test -p saddle-policy", "")
            .unwrap();
        team.claim("runtime").unwrap();
        {
            let mut queue = team.queue.lock().unwrap();
            queue.items[0].claimed_at = Some(Instant::now() - QUEUE_LEASE);
        }
        let next = team.claim("tests").unwrap();
        assert!(next.contains("saddle-policy"), "{next}");
        let view = team.steering().queue();
        assert_eq!(view[0].state, QueueState::Lost);
        assert_eq!(view[1].state, QueueState::Claimed { by: "tests".into() });
    }

    #[test]
    fn the_bus_keeps_who_spoke_to_whom() {
        let team = with_peers(vec![("runtime", "idle", false)]);
        team.say("lead", "runtime", "check the loader\nsecond line")
            .unwrap();
        let bus = team.steering().bus();
        assert_eq!(bus.len(), 1);
        assert_eq!(bus[0].from, "lead");
        assert_eq!(bus[0].to, "runtime");
        assert!(bus[0].text.starts_with("check the loader"));
        assert!(team.bus_text().contains("lead → runtime"));
        let op = Operation::Enqueue(QueueJob {
            command: "rm -rf secret".into(),
            why: "test".into(),
        });
        assert!(!arguments(&op, None).to_string().contains("secret"));
    }

    #[test]
    fn an_audit_record_names_the_target_and_never_the_words() {
        let op = Operation::Send(Message {
            target: "runtime".into(),
            text: "secret finding".into(),
        });
        let value = arguments(&op, None);
        assert_eq!(value["target"], "runtime");
        assert!(!value.to_string().contains("secret"));
    }
}
