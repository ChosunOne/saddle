use std::collections::{BTreeMap, VecDeque};
#[cfg(not(target_os = "linux"))]
use std::env;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::Subcommand;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::AgentArgs;
use crate::agent::Agent;
use crate::paths::{Paths, find_workspace};
use crate::provider::Item;
use crate::session::{Session, session_id};
use crate::term::clean;
use crate::{OneRun, allow, config, defaults, run_agent};

mod client;
mod runner;

const FRAME: usize = 512 * 1024;
const LINE_BYTES: usize = 4096;
const TAIL: usize = 64;
const LIVE_LIMIT: usize = 64;
const TICK: Duration = Duration::from_millis(40);
const IO_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Subcommand)]
pub enum Cmd {
    List,
    Start {
        name: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        conversation: Option<String>,
    },
    Show {
        id: String,
    },
    Resume {
        id: String,
    },
    Stop {
        id: String,
    },
    Shutdown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Spec {
    name: String,
    project: Option<String>,
    workspace: PathBuf,
    profile: Option<String>,
    conversation: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Starting,
    Idle,
    Running,
    Waiting,
    Finished,
    TurnInterrupted,
    TurnFailed,
    Stopping,
    Stopped,
    Interrupted,
    Failed,
}

impl Phase {
    fn live(self) -> bool {
        !matches!(self, Self::Stopped | Self::Interrupted | Self::Failed)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Row {
    id: String,
    spec: Spec,
    phase: Phase,
}

#[derive(Debug, Serialize, Deserialize)]
struct View {
    row: Row,
    lines: Vec<String>,
    grants: Option<String>,
    question: Option<Question>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Question {
    id: u64,
    text: String,
    choices: Vec<Choice>,
    allow_other: bool,
    allow_note: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Choice {
    label: String,
    description: String,
    preview: String,
    recommended: bool,
}

#[derive(Debug, Serialize, Deserialize)]
enum Action {
    Prompt(String),
    Steer(String),
    Answer { id: u64, answer: Answer },
    Interrupt,
    Stop,
    Profile(Option<String>),
    Reload,
}

#[derive(Debug, Serialize, Deserialize)]
enum Answer {
    Choice { index: usize, note: String },
    Typed(String),
    Dismiss,
}

#[derive(Debug, Serialize, Deserialize)]
enum Request {
    Ping,
    List,
    View { id: String },
    Start { spec: Spec },
    Resume { id: String },
    Act { id: String, action: Action },
    Shutdown,
}

#[derive(Debug, Serialize, Deserialize)]
enum Response {
    List(Vec<Row>),
    View(Box<View>),
    Started(String),
    Ok,
    Error(String),
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    token: String,
    request: Request,
}

#[derive(Debug, Serialize, Deserialize)]
enum RunnerEvent {
    Ready { conversation: String },
    Phase(Phase),
    Output(String),
    Question(Option<Question>),
    Profile(Option<String>),
    Grants(String),
    Fatal(String),
}

pub struct Launch {
    stream: UnixStream,
    pub workspace: PathBuf,
    pub conversation: Option<String>,
}

impl Launch {
    pub fn run(
        self,
        agent: Agent,
        session: Session,
        conversation: String,
        notes: Vec<String>,
        items: Vec<Item>,
    ) -> Result<ExitCode> {
        runner::run(self.stream, agent, session, conversation, notes, items)?;
        Ok(ExitCode::SUCCESS)
    }
}

fn read_frame<T: DeserializeOwned>(input: &mut impl BufRead) -> Result<Option<T>> {
    let mut frame = Vec::new();
    if input
        .take((FRAME + 1) as u64)
        .read_until(b'\n', &mut frame)?
        == 0
    {
        return Ok(None);
    }
    ensure!(
        frame.len() <= FRAME && frame.last() == Some(&b'\n'),
        "invalid manager frame length"
    );
    Ok(Some(serde_json::from_slice(&frame)?))
}

fn write_frame<T: Serialize>(output: &mut impl Write, message: &T) -> Result<()> {
    let mut bytes = serde_json::to_vec(message)?;
    ensure!(bytes.len() < FRAME, "manager message is too large");
    bytes.push(b'\n');
    output.write_all(&bytes)?;
    Ok(())
}

fn directory(paths: &Paths) -> PathBuf {
    paths.state.join("manager")
}

fn private_directory(paths: &Paths) -> Result<PathBuf> {
    let dir = directory(paths);
    fs::create_dir_all(&paths.state)?;
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&dir)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    let info = fs::symlink_metadata(&dir)?;
    ensure!(
        info.is_dir() && info.uid() == unsafe { libc::geteuid() } && info.mode() & 0o077 == 0,
        "manager directory must be private and owned by the current user: {}",
        dir.display()
    );
    Ok(dir)
}

fn save<T: Serialize>(dir: &Path, name: &str, value: &T) -> Result<()> {
    let mut file = NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, value)?;
    file.as_file().sync_all()?;
    file.persist(dir.join(name))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn call(paths: &Paths, request: Request) -> Result<Response> {
    let dir = directory(paths);
    let token = serde_json::from_reader(File::open(dir.join("token"))?)?;
    let mut stream = UnixStream::connect(dir.join("control.sock"))
        .context("connecting to the session manager")?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    write_frame(&mut stream, &Envelope { token, request })?;
    match read_frame(&mut BufReader::new(stream))?.context("manager closed without replying")? {
        Response::Error(error) => bail!("{error}"),
        response => Ok(response),
    }
}

fn log_file(dir: &Path, name: &str) -> Result<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(name))?)
}

fn executable() -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        Ok(PathBuf::from("/proc/self/exe"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(env::current_exe()?)
    }
}

fn start_daemon(paths: &Paths) -> Result<()> {
    if call(paths, Request::Ping).is_ok() {
        return Ok(());
    }
    let dir = private_directory(paths)?;
    let mut child = Command::new(executable()?);
    child
        .arg("__manager")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log_file(&dir, "manager.log")?);
    unsafe {
        child.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = child.spawn().context("starting the session manager")?;
    let deadline = Instant::now() + IO_TIMEOUT;
    loop {
        if call(paths, Request::Ping).is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline || child.try_wait()?.is_some() {
            if call(paths, Request::Ping).is_ok() {
                return Ok(());
            }
            bail!(
                "session manager did not start; see {}",
                dir.join("manager.log").display()
            );
        }
        thread::sleep(TICK);
    }
}

pub fn cli(
    paths: &Paths,
    workspace: &Path,
    profile: Option<String>,
    command: Option<Cmd>,
) -> Result<ExitCode> {
    ensure!(
        profile.is_none() || matches!(command, Some(Cmd::Start { .. })),
        "pass `--profile` with `manage start`, or switch the selected runner from the dashboard"
    );
    if !matches!(command, Some(Cmd::Shutdown | Cmd::Stop { .. })) {
        start_daemon(paths)?;
    }
    let request = match command {
        None => {
            client::run(paths, &workspace.canonicalize()?)?;
            return Ok(ExitCode::SUCCESS);
        }
        Some(Cmd::List) => Request::List,
        Some(Cmd::Start {
            name,
            project,
            conversation,
        }) => Request::Start {
            spec: Spec {
                workspace: workspace.canonicalize()?,
                name,
                project,
                profile,
                conversation,
            },
        },
        Some(Cmd::Show { id }) => Request::View { id },
        Some(Cmd::Resume { id }) => Request::Resume { id },
        Some(Cmd::Stop { id }) => Request::Act {
            id,
            action: Action::Stop,
        },
        Some(Cmd::Shutdown) => Request::Shutdown,
    };
    match call(paths, request)? {
        Response::List(rows) => {
            for row in rows {
                print_row(&row);
            }
        }
        Response::View(view) => {
            print_row(&view.row);
            if let Some(conversation) = view.row.spec.conversation.as_deref() {
                println!("conversation: {}", clean(conversation));
            }
            for line in view.lines {
                println!("{}", clean(&line));
            }
            if let Some(question) = view.question {
                println!("question: {}", clean(&question.text));
            }
        }
        Response::Started(id) => println!("{id}"),
        Response::Ok => (),
        Response::Error(error) => bail!("{error}"),
    }
    Ok(ExitCode::SUCCESS)
}

fn print_row(row: &Row) {
    println!(
        "{}  {:?}  {}  {}  {}",
        row.id,
        row.phase,
        clean(row.spec.project.as_deref().unwrap_or("-")),
        clean(&row.spec.name),
        clean(&row.spec.workspace.display().to_string())
    );
}

struct Live {
    child: Child,
    socket: UnixStream,
    stop_at: Option<Instant>,
    eof: bool,
}

struct Entry {
    row: Row,
    live: Option<Live>,
    lines: VecDeque<String>,
    grants: Option<String>,
    question: Option<Question>,
}

impl Entry {
    fn new(row: Row) -> Self {
        Self {
            row,
            live: None,
            lines: VecDeque::new(),
            question: None,
            grants: None,
        }
    }

    fn output(&mut self, mut text: String) {
        if text.len() > LINE_BYTES {
            text.truncate(text.floor_char_boundary(LINE_BYTES));
            text.push('…');
        }
        if self.lines.len() == TAIL {
            self.lines.pop_front();
        }
        self.lines.push_back(text);
    }

    fn snapshot(&self) -> View {
        View {
            row: self.row.clone(),
            lines: self.lines.iter().cloned().collect(),
            question: self.question.clone(),
            grants: self.grants.clone(),
        }
    }
}

struct Manager {
    dir: PathBuf,
    entries: BTreeMap<String, Entry>,
    events: SyncSender<(String, Option<RunnerEvent>)>,
    shutting_down: bool,
}

impl Manager {
    fn load(dir: PathBuf, events: SyncSender<(String, Option<RunnerEvent>)>) -> Result<Self> {
        let rows: Vec<Row> = match File::open(dir.join("catalog.json")) {
            Ok(file) => serde_json::from_reader(file).context("reading the manager catalog")?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let entries = rows
            .into_iter()
            .map(|mut row| {
                if row.phase.live() {
                    row.phase = Phase::Interrupted;
                }
                (row.id.clone(), Entry::new(row))
            })
            .collect();
        Ok(Self {
            dir,
            entries,
            events,
            shutting_down: false,
        })
    }

    fn persist(&self) -> Result<()> {
        save(
            &self.dir,
            "catalog.json",
            &self.entries.values().map(|e| &e.row).collect::<Vec<_>>(),
        )
    }

    fn id(&self, prefix: &str) -> Result<String> {
        ensure!(!prefix.is_empty(), "a session id is required");
        if self.entries.contains_key(prefix) {
            return Ok(prefix.to_owned());
        }
        let mut matches = self.entries.keys().filter(|id| id.starts_with(prefix));
        let found = matches
            .next()
            .context("no managed session matches that id")?;
        ensure!(matches.next().is_none(), "that session id is ambiguous");
        Ok(found.clone())
    }

    fn launch(&mut self, id: &str) -> Result<()> {
        ensure!(!self.shutting_down, "the manager is shutting down");
        ensure!(
            self.entries.values().filter(|e| e.live.is_some()).count() < LIVE_LIMIT,
            "stop a session before starting another ({LIVE_LIMIT} live sessions)"
        );
        let entry = self
            .entries
            .get_mut(id)
            .context("unknown managed session")?;
        ensure!(entry.live.is_none(), "this session already has a runner");
        entry.row.phase = Phase::Starting;
        entry.lines.clear();
        entry.grants = None;
        self.persist()?;
        if let Err(error) = self.spawn(id) {
            let entry = self
                .entries
                .get_mut(id)
                .context("unknown managed session")?;
            entry.row.phase = Phase::Failed;
            entry.output(format!("could not launch runner: {error:#}"));
            self.persist()?;
            return Err(error);
        }
        Ok(())
    }

    fn spawn(&mut self, id: &str) -> Result<()> {
        let entry = self
            .entries
            .get_mut(id)
            .context("unknown managed session")?;
        let (mut socket, runner) = UnixStream::pair()?;
        socket.set_write_timeout(Some(IO_TIMEOUT))?;
        let reader = socket.try_clone()?;
        write_frame(&mut socket, &entry.row)?;
        let log = log_file(&self.dir, &format!("{id}.log"))?;
        let child = Command::new(executable()?)
            .arg("__managed_runner")
            .stdin(Stdio::from(OwnedFd::from(runner)))
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()?;
        entry.live = Some(Live {
            child,
            socket,
            stop_at: None,
            eof: false,
        });
        let events = self.events.clone();
        let id = id.to_owned();
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            loop {
                match read_frame(&mut reader) {
                    Ok(Some(event)) => {
                        if events.send((id.clone(), Some(event))).is_err() {
                            return;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = events.send((
                            id.clone(),
                            Some(RunnerEvent::Fatal(format!("runner connection: {error:#}"))),
                        ));
                        break;
                    }
                }
            }
            let _ = events.send((id, None));
        });
        Ok(())
    }

    fn request(&mut self, request: Request) -> Result<Response> {
        match request {
            Request::Ping => Ok(Response::Ok),
            Request::List => Ok(Response::List(
                self.entries.values().map(|e| e.row.clone()).collect(),
            )),
            Request::View { id } => Ok(Response::View(Box::new(
                self.entries[&self.id(&id)?].snapshot(),
            ))),
            Request::Start { mut spec } => {
                ensure!(!self.shutting_down, "the manager is shutting down");
                ensure!(
                    self.entries.values().filter(|e| e.live.is_some()).count() < LIVE_LIMIT,
                    "stop a session before starting another ({LIVE_LIMIT} live sessions)"
                );
                ensure!(
                    !spec.name.trim().is_empty() && spec.name.len() <= 120,
                    "use a session name of 1–120 bytes"
                );
                ensure!(
                    spec.project.as_ref().is_none_or(|p| p.len() <= 120),
                    "project name is too long"
                );
                ensure!(
                    spec.workspace.is_absolute() && spec.workspace.is_dir(),
                    "workspace must be an existing absolute directory"
                );
                spec.workspace = find_workspace(&spec.workspace.canonicalize()?);
                if let Some(ref conversation) = spec.conversation {
                    allow::check_id(conversation)?;
                }
                let id = session_id();
                let entry = Entry::new(Row {
                    id: id.clone(),
                    spec,
                    phase: Phase::Starting,
                });
                self.entries.insert(id.clone(), entry);
                self.launch(&id)?;
                Ok(Response::Started(id))
            }
            Request::Resume { id } => {
                let id = self.id(&id)?;
                self.launch(&id)?;
                Ok(Response::Started(id))
            }
            Request::Act { id, action } => {
                let id = self.id(&id)?;
                let entry = self
                    .entries
                    .get_mut(&id)
                    .context("unknown managed session")?;
                ensure!(
                    entry.row.phase != Phase::Stopping,
                    "this session is stopping"
                );
                ensure!(
                    entry.row.phase != Phase::Starting || matches!(action, Action::Stop),
                    "this session is still starting"
                );
                let live = entry
                    .live
                    .as_mut()
                    .context("this session has no live runner; resume it first")?;
                if matches!(action, Action::Stop) {
                    stop(entry);
                } else {
                    write_frame(&mut live.socket, &action)?;
                }
                Ok(Response::Ok)
            }
            Request::Shutdown => {
                self.shutting_down = true;
                for entry in self.entries.values_mut() {
                    stop(entry);
                }
                Ok(Response::Ok)
            }
        }
    }

    fn event(&mut self, id: &str, event: Option<RunnerEvent>) -> Result<()> {
        let Some(entry) = self.entries.get_mut(id) else {
            return Ok(());
        };
        let Some(live) = entry.live.as_mut() else {
            return Ok(());
        };
        match event {
            Some(RunnerEvent::Ready { conversation }) => {
                entry.row.spec.conversation = Some(conversation);
                self.persist()?;
            }
            Some(RunnerEvent::Phase(phase)) if entry.row.phase != Phase::Stopping => {
                entry.row.phase = phase
            }
            Some(RunnerEvent::Phase(Phase::Stopped)) => entry.row.phase = Phase::Stopped,
            Some(RunnerEvent::Phase(_)) => (),
            Some(RunnerEvent::Output(text)) => entry.output(text),
            Some(RunnerEvent::Question(question)) => entry.question = question,
            Some(RunnerEvent::Grants(report)) => entry.grants = Some(report),
            Some(RunnerEvent::Profile(profile)) => entry.output(format!(
                "effective profile: {}",
                profile.as_deref().unwrap_or("none")
            )),
            Some(RunnerEvent::Fatal(error)) => {
                entry.row.phase = Phase::Failed;
                entry.output(error);
            }
            None => {
                live.eof = true;
                live.stop_at = Some(Instant::now() + Duration::from_secs(2));
                let _ = live.socket.shutdown(Shutdown::Both);
            }
        }
        Ok(())
    }

    fn reap(&mut self) -> Result<()> {
        let mut dirty = false;
        for entry in self.entries.values_mut() {
            let Some(live) = entry.live.as_mut() else {
                continue;
            };
            let Some(deadline) = live.stop_at else {
                continue;
            };
            if live.child.try_wait()?.is_none() {
                if Instant::now() >= deadline {
                    let _ = live.child.kill();
                }
                continue;
            }
            if !live.eof {
                continue;
            }
            entry.live = None;
            entry.question = None;
            if entry.row.phase.live() {
                entry.row.phase = Phase::Interrupted;
                entry.output(
                    "runner exited without a clean stop; no in-flight work was replayed".to_owned(),
                );
            }
            dirty = true;
        }
        if dirty {
            self.persist()?;
        }
        Ok(())
    }
}

fn stop(entry: &mut Entry) {
    if let Some(live) = entry.live.as_mut()
        && entry.row.phase != Phase::Stopping
    {
        let _ = write_frame(&mut live.socket, &Action::Stop);
        let _ = live.socket.shutdown(Shutdown::Write);
        live.stop_at = Some(Instant::now() + Duration::from_secs(8));
        entry.row.phase = Phase::Stopping;
    }
}

fn serve(
    listener: UnixListener,
    manager: &mut Manager,
    events: Receiver<(String, Option<RunnerEvent>)>,
    token: &str,
) -> Result<()> {
    listener.set_nonblocking(true)?;
    loop {
        for (id, event) in events.try_iter().take(256) {
            manager.event(&id, event)?;
        }
        manager.reap()?;
        if manager.shutting_down && manager.entries.values().all(|entry| entry.live.is_none()) {
            return Ok(());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let answer = handle(&mut stream, manager, token)
                    .unwrap_or_else(|error| Response::Error(format!("{error:#}")));
                if write_frame(&mut stream, &answer).is_err() {
                    let _ = write_frame(
                        &mut stream,
                        &Response::Error("could not send manager response".into()),
                    );
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if let Ok((id, event)) = events.recv_timeout(TICK) {
                    manager.event(&id, event)?;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => return Err(error.into()),
        }
    }
}

fn handle(stream: &mut UnixStream, manager: &mut Manager, token: &str) -> Result<Response> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let envelope: Envelope =
        read_frame(&mut BufReader::new(stream))?.context("missing manager request")?;
    ensure!(envelope.token == token, "manager authentication failed");
    manager.request(envelope.request)
}

pub fn daemon() -> Result<ExitCode> {
    let paths = Paths::from_env()?;
    let dir = private_directory(&paths)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("lock"))?;
    match lock.try_lock() {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => return Ok(ExitCode::SUCCESS),
        Err(error) => return Err(error.into()),
    }
    let socket = dir.join("control.sock");
    match fs::remove_file(&socket) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let (send, events) = mpsc::sync_channel(256);
    let _ = config::migrate(&paths.user_config(), &paths.policies_dir());
    defaults::ensure(&paths)?;
    let mut manager = Manager::load(dir.clone(), send)?;
    let mut random = [0u8; 32];
    getrandom::fill(&mut random).map_err(|error| anyhow!("manager authentication key: {error}"))?;
    let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    save(&dir, "token", &token)?;
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    let result = serve(listener, &mut manager, events, &token);
    let _ = fs::remove_file(&socket);
    result?;
    Ok(ExitCode::SUCCESS)
}

pub fn child() -> Result<ExitCode> {
    let stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let null = File::open("/dev/null")?;
    if unsafe { libc::dup2(null.as_fd().as_raw_fd(), libc::STDIN_FILENO) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let row: Row = read_frame(&mut BufReader::new(&stream))?.context("missing runner setup")?;
    let mut reply = stream.try_clone()?;
    let result = open_runner(row, stream);
    if let Err(error) = &result {
        let _ = write_frame(&mut reply, &RunnerEvent::Fatal(format!("{error:#}")));
    }
    result
}

fn open_runner(row: Row, stream: UnixStream) -> Result<ExitCode> {
    let paths = Paths::from_env()?;
    ensure!(
        row.spec.workspace.canonicalize()? == row.spec.workspace
            && find_workspace(&row.spec.workspace) == row.spec.workspace,
        "this workspace moved or its root changed; start a new managed session for the new location"
    );
    let overrides = config::Overrides {
        profile: row.spec.profile,
        ..Default::default()
    };
    let args = AgentArgs {
        name: Some(row.spec.name),
        provider: None,
        model: None,
        max_steps: None,
        resume_latest: false,
        json: false,
    };
    let one = OneRun {
        session: &row.id,
        overrides: &overrides,
        theme: None,
    };
    let launch = Launch {
        stream,
        workspace: row.spec.workspace.clone(),
        conversation: row.spec.conversation,
    };
    run_agent(
        &row.spec.workspace,
        None,
        args,
        paths,
        Vec::new(),
        one,
        Some(launch),
    )
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::mpsc;

    use tempfile::tempdir;

    use super::{Entry, FRAME, Manager, Phase, Request, Row, Spec, read_frame, write_frame};

    #[test]
    fn frames_keep_request_boundaries_and_reject_oversized_or_partial_messages() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &Request::List).unwrap();
        write_frame(&mut bytes, &Request::Shutdown).unwrap();
        let mut input = Cursor::new(bytes);
        assert!(matches!(
            read_frame(&mut input).unwrap(),
            Some(Request::List)
        ));
        assert!(matches!(
            read_frame(&mut input).unwrap(),
            Some(Request::Shutdown)
        ));
        assert!(read_frame::<Request>(&mut input).unwrap().is_none());
        assert!(read_frame::<Request>(&mut Cursor::new(b"\"List\"")).is_err());
        assert!(read_frame::<Request>(&mut Cursor::new(vec![b'a'; FRAME + 1])).is_err());
    }

    #[test]
    fn reopening_the_catalog_keeps_identity_without_replaying_live_work() {
        let dir = tempdir().unwrap();
        let (events, _input) = mpsc::sync_channel(1);
        let mut manager = Manager::load(dir.path().to_path_buf(), events.clone()).unwrap();
        for (id, phase) in [("a0", Phase::Waiting), ("b0", Phase::Stopped)] {
            let mut entry = Entry::new(Row {
                id: id.into(),
                spec: Spec {
                    name: id.into(),
                    project: Some("release".into()),
                    workspace: dir.path().join(id),
                    conversation: Some(format!("saved-{id}")),
                    profile: None,
                },
                phase,
            });
            entry.output("live-only text".into());
            manager.entries.insert(id.into(), entry);
        }
        manager.persist().unwrap();
        let reopened = Manager::load(dir.path().to_path_buf(), events).unwrap();
        let running = &reopened.entries["a0"];
        assert_eq!(running.row.phase, Phase::Interrupted);
        assert_eq!(running.row.spec.conversation.as_deref(), Some("saved-a0"));
        assert!(running.live.is_none() && running.question.is_none() && running.lines.is_empty());
        assert_eq!(reopened.entries["b0"].row.phase, Phase::Stopped);
    }
}
