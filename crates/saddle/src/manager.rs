use std::collections::BTreeMap;
#[cfg(not(target_os = "linux"))]
use std::env;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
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
use crate::agent::{Agent, Resumed};
use crate::paths::{Paths, find_workspace};
use crate::session::{Session, session_id};
use crate::store::Store;
use crate::team::{Beat, Render};
use crate::term::clean;
use crate::tui::{self, Header, Start, Startup};
use crate::{OneRun, allow, config, defaults, run_agent};
use runner::preview_text;

mod attach;
mod client;
mod pty;
pub(crate) mod runner;

use runner::Observer;

const FRAME: usize = 512 * 1024;
const LINE_BYTES: usize = 4096;
const TAIL: usize = 24;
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
    #[command(about = "Rename a session in the switcher")]
    Rename {
        id: String,
        name: String,
    },
    #[command(about = "Move a session to a named group, or ungroup it with --clear")]
    Group {
        id: String,
        #[arg(required_unless_present = "clear", conflicts_with = "clear")]
        project: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    Attach {
        id: String,
    },
    Resume {
        id: String,
    },
    Stop {
        id: String,
    },
    #[command(about = "Remove a stopped session from the switcher without deleting transcripts")]
    Delete {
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

#[derive(Serialize, Deserialize)]
struct RunnerSetup {
    #[serde(flatten)]
    row: Row,
    #[serde(default)]
    allow_missing_conversation: bool,
    #[serde(default)]
    supports_replace_preview: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct View {
    row: Row,
    lines: Vec<String>,
    #[serde(default)]
    beats: Vec<Beat>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Size {
    rows: u16,
    cols: u16,
    xpixel: u16,
    ypixel: u16,
}

#[derive(Debug, Serialize, Deserialize)]
enum AttachInput {
    Resize(Size),
    Input(Vec<u8>),
}

#[derive(Debug, Serialize, Deserialize)]
enum RunnerCommand {
    Attach,
    AttachWithTranscripts,
    Resize,
    Detach,
    Stop,
}

#[derive(Debug, Serialize, Deserialize)]
enum Request {
    Ping,
    List,
    View {
        id: String,
    },
    Rename {
        id: String,
        name: String,
    },
    Group {
        id: String,
        project: Option<String>,
    },
    Start {
        spec: Spec,
    },
    Resume {
        id: String,
    },
    Stop {
        id: String,
    },
    Delete {
        id: String,
    },
    Attach {
        id: String,
        size: Size,
        #[serde(default, skip_serializing_if = "is_false")]
        transcripts: bool,
    },
    Shutdown,
}

fn is_false(value: &bool) -> bool {
    !*value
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
    Conversation(Option<String>),
    Closed,
    Phase(Phase),
    Preview(Beat),
    ReplacePreview(Vec<Beat>),
    Fatal(String),
}

pub struct Launch {
    stream: UnixStream,
    supports_replace_preview: bool,
    pub workspace: PathBuf,
    pub conversation: Option<String>,
}

impl Launch {
    pub fn run(
        self,
        agent: Agent,
        session: Session,
        header: Header,
        paths: Paths,
        start: Start,
        saved: Option<Resumed>,
    ) -> Result<ExitCode> {
        let mut observer = Observer::new(self.stream, self.supports_replace_preview)?;
        observer.conversation(agent.saved_id().map(str::to_owned))?;
        if let Some(saved) = &saved {
            observer.history(&saved.items)?;
            if saved.usage.input != 0 || saved.usage.output != 0 || saved.cost != 0.0 {
                observer.spend(saved.usage.input, saved.usage.output, saved.cost)?;
            }
        }
        tui::run(
            agent,
            session,
            header,
            paths,
            start,
            Startup::Managed {
                resumed: saved.map(Box::new),
                observer,
            },
        )?;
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

fn connect(paths: &Paths, request: Request) -> Result<(UnixStream, Response)> {
    let dir = directory(paths);
    let token = serde_json::from_reader(File::open(dir.join("token"))?)?;
    let mut stream = UnixStream::connect(dir.join("control.sock"))
        .context("connecting to the session manager")?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    let attach = matches!(request, Request::Attach { .. });
    write_frame(&mut stream, &Envelope { token, request })?;
    let response = if attach {
        read_frame(&mut BufReader::with_capacity(1, &stream))?
    } else {
        read_frame(&mut BufReader::new(&stream))?
    };
    match response.context("manager closed without replying")? {
        Response::Error(error) => bail!("{error}"),
        response => Ok((stream, response)),
    }
}

fn call(paths: &Paths, request: Request) -> Result<Response> {
    connect(paths, request).map(|(_, response)| response)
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
        "pass `--profile` with `manage start`, or use `/profile` inside an open session"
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
        Some(Cmd::Rename { id, name }) => Request::Rename { id, name },
        Some(Cmd::Group { id, project, .. }) => Request::Group { id, project },
        Some(Cmd::Resume { id }) => Request::Resume { id },
        Some(Cmd::Stop { id }) => Request::Stop { id },
        Some(Cmd::Delete { id }) => Request::Delete { id },
        Some(Cmd::Attach { id }) => {
            attach::run(paths, id, false)?;
            return Ok(ExitCode::SUCCESS);
        }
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
            if view.beats.is_empty() {
                for line in view.lines {
                    println!("{}", clean(&line));
                }
            } else {
                let preview = Render {
                    beats: view.beats,
                    ..Render::default()
                };
                for line in preview.recent_lines(TAIL * 3) {
                    println!("{}", clean(&line));
                }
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
    hub: pty::Hub,
    stop_at: Option<Instant>,
    eof: bool,
}

struct Entry {
    row: Row,
    live: Option<Live>,
    preview: Render,
}

impl Entry {
    fn new(row: Row) -> Self {
        Self {
            row,
            live: None,
            preview: Render::default(),
        }
    }

    fn beat(&mut self, beat: Beat) {
        push_preview(&mut self.preview, beat);
    }

    fn clear_preview(&mut self) {
        self.replace_preview(Vec::new());
    }

    fn replace_preview(&mut self, beats: Vec<Beat>) {
        self.preview = Render {
            beats,
            ..Render::default()
        };
    }

    fn output(&mut self, text: String) {
        self.beat(Beat::Note(preview_text(&text)));
    }

    fn snapshot(&self) -> View {
        View {
            row: self.row.clone(),
            lines: Vec::new(),
            beats: self.preview.beats.clone(),
        }
    }
}

fn push_preview(preview: &mut Render, beat: Beat) {
    match beat {
        Beat::Text(text) => preview.stream(&text, false),
        Beat::Thinking(text) => preview.stream(&text, true),
        beat => preview.push(beat),
    }
    match preview.beats.last_mut() {
        Some(Beat::Text(text) | Beat::Thinking(text)) if text.len() > LINE_BYTES => {
            let cut = text.ceil_char_boundary(text.len() - LINE_BYTES + '…'.len_utf8());
            text.replace_range(..cut, "…");
        }
        _ => {}
    }
    let excess = preview.beats.len().saturating_sub(TAIL);
    preview.beats.drain(..excess);
}

fn label(text: &str, field: &str) -> Result<String> {
    let trimmed = text.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 120 && !text.chars().any(char::is_control),
        "use a single-line {field} of 1–120 bytes"
    );
    Ok(trimmed.to_owned())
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

    fn edit_labels(&mut self, id: &str, edit: impl FnOnce(&mut Spec)) -> Result<Response> {
        let id = self.id(id)?;
        let entry = self
            .entries
            .get_mut(&id)
            .context("unknown managed session")?;
        let before = entry.row.spec.clone();
        edit(&mut entry.row.spec);
        if let Err(error) = self.persist() {
            if let Some(entry) = self.entries.get_mut(&id) {
                entry.row.spec = before;
            }
            return Err(error);
        }
        Ok(Response::Ok)
    }

    fn delete_entry(&mut self, id: &str) -> Result<Response> {
        let id = self.id(id)?;
        let entry = self.entries.get(&id).context("unknown managed session")?;
        ensure!(
            entry.live.is_none() && !entry.row.phase.live(),
            "stop this session and wait for it to exit before deleting it"
        );
        let entry = self
            .entries
            .remove(&id)
            .context("unknown managed session")?;
        if let Err(error) = self.persist() {
            self.entries.insert(id, entry);
            return Err(error);
        }
        Ok(Response::Ok)
    }

    fn launch(&mut self, id: &str, allow_missing_conversation: bool) -> Result<()> {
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
        entry.clear_preview();
        self.persist()?;
        if let Err(error) = self.spawn(id, allow_missing_conversation) {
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

    fn spawn(&mut self, id: &str, allow_missing_conversation: bool) -> Result<()> {
        let entry = self
            .entries
            .get_mut(id)
            .context("unknown managed session")?;
        let (mut socket, runner) = UnixStream::pair()?;
        socket.set_write_timeout(Some(IO_TIMEOUT))?;
        let reader = socket.try_clone()?;
        write_frame(
            &mut socket,
            &RunnerSetup {
                row: entry.row.clone(),
                allow_missing_conversation,
                supports_replace_preview: true,
            },
        )?;
        let log = log_file(&self.dir, &format!("{id}.log"))?;
        let (hub, terminal) = pty::open()?;
        let control_fd = unsafe { libc::fcntl(runner.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
        if control_fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let control_fd = unsafe { OwnedFd::from_raw_fd(control_fd) };
        let mut command = Command::new(executable()?);
        command
            .arg("__managed_runner")
            .stdin(Stdio::from(terminal.try_clone()?))
            .stdout(Stdio::from(terminal))
            .stderr(log);
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(control_fd.as_raw_fd(), 3) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        entry.live = Some(Live {
            child,
            socket,
            hub,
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
            Request::Rename { id, name } => {
                let name = label(&name, "session name")?;
                self.edit_labels(&id, |spec| spec.name = name)
            }
            Request::Group { id, project } => {
                let project = project
                    .as_deref()
                    .map(|name| label(name, "group name"))
                    .transpose()?;
                self.edit_labels(&id, |spec| spec.project = project)
            }
            Request::Start { mut spec } => {
                ensure!(!self.shutting_down, "the manager is shutting down");
                ensure!(
                    self.entries.values().filter(|e| e.live.is_some()).count() < LIVE_LIMIT,
                    "stop a session before starting another ({LIVE_LIMIT} live sessions)"
                );
                spec.name = label(&spec.name, "session name")?;
                spec.project = spec
                    .project
                    .as_deref()
                    .map(|name| label(name, "group name"))
                    .transpose()?;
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
                self.launch(&id, false)?;
                Ok(Response::Started(id))
            }
            Request::Resume { id } => {
                let id = self.id(&id)?;
                self.launch(&id, true)?;
                Ok(Response::Started(id))
            }
            Request::Stop { id } => {
                let id = self.id(&id)?;
                let entry = self
                    .entries
                    .get_mut(&id)
                    .context("unknown managed session")?;
                ensure!(entry.live.is_some(), "this session has no live runner");
                stop(entry);
                Ok(Response::Ok)
            }
            Request::Delete { id } => self.delete_entry(&id),
            Request::Attach { .. } => bail!("missing terminal connection"),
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
            Some(RunnerEvent::Conversation(id)) => {
                if entry.row.spec.conversation != id {
                    entry.row.spec.conversation = id;
                    self.persist()?;
                }
            }
            Some(RunnerEvent::Phase(phase)) if entry.row.phase != Phase::Stopping => {
                entry.row.phase = phase
            }
            Some(RunnerEvent::Phase(Phase::Stopped)) => entry.row.phase = Phase::Stopped,
            Some(RunnerEvent::Phase(_)) => (),
            Some(RunnerEvent::Preview(beat)) => entry.beat(beat),
            Some(RunnerEvent::ReplacePreview(beats)) => entry.replace_preview(beats),
            Some(RunnerEvent::Closed) => entry.row.phase = Phase::Stopped,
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
        let _ = write_frame(&mut live.socket, &RunnerCommand::Stop);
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
                stream.set_nonblocking(false)?;
                let answer = match handle(&mut stream, manager, token) {
                    Ok(Some(answer)) => answer,
                    Ok(None) => continue,
                    Err(error) => Response::Error(format!("{error:#}")),
                };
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

fn handle(stream: &mut UnixStream, manager: &mut Manager, token: &str) -> Result<Option<Response>> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let envelope: Envelope =
        read_frame(&mut BufReader::new(&*stream))?.context("missing manager request")?;
    ensure!(envelope.token == token, "manager authentication failed");
    if let Request::Attach {
        id,
        size,
        transcripts,
    } = envelope.request
    {
        let id = manager.id(&id)?;
        let entry = &manager.entries[&id];
        ensure!(
            entry.row.phase != Phase::Stopping,
            "this session is stopping"
        );
        let live = entry
            .live
            .as_ref()
            .context("this session has no live runner; resume it first")?;
        live.hub.attach(
            stream.try_clone()?,
            size,
            live.socket.try_clone()?,
            transcripts,
        )?;
        return Ok(None);
    }
    manager.request(envelope.request).map(Some)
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
    if unsafe { libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(3) });
    let setup: RunnerSetup =
        read_frame(&mut BufReader::with_capacity(1, &stream))?.context("missing runner setup")?;
    let mut reply = stream.try_clone()?;
    let result = open_runner(setup, stream);
    let event = match &result {
        Ok(_) => RunnerEvent::Closed,
        Err(error) => RunnerEvent::Fatal(format!("{error:#}")),
    };
    let _ = write_frame(&mut reply, &event);
    result
}

impl RunnerSetup {
    fn conversation_for_launch(&self, db: &Path) -> Result<Option<String>> {
        if let Some(id) = &self.row.spec.conversation
            && self.allow_missing_conversation
            && !Store::open(db, self.row.spec.workspace.clone())?.has_conversation(id)?
        {
            return Ok(None);
        }
        Ok(self.row.spec.conversation.clone())
    }
}

fn open_runner(setup: RunnerSetup, stream: UnixStream) -> Result<ExitCode> {
    let paths = Paths::from_env()?;
    let row = &setup.row;
    ensure!(
        row.spec.workspace.canonicalize()? == row.spec.workspace
            && find_workspace(&row.spec.workspace) == row.spec.workspace,
        "this workspace moved or its root changed; start a new managed session for the new location"
    );
    let overrides = config::Overrides {
        profile: row.spec.profile.clone(),
        ..Default::default()
    };
    let args = AgentArgs {
        name: Some(row.spec.name.clone()),
        provider: None,
        model: None,
        max_steps: None,
        effort: None,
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
        supports_replace_preview: setup.supports_replace_preview,
        workspace: row.spec.workspace.clone(),
        conversation: setup.conversation_for_launch(&paths.session_db())?,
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
    use anyhow::Result;
    use std::io::Cursor;
    use std::sync::mpsc;

    use tempfile::tempdir;

    use crate::provider::Item;
    use crate::team::Beat;

    use super::{
        Entry, FRAME, Manager, Phase, Request, Response, Row, RunnerSetup, Spec, Store, TAIL,
        read_frame, write_frame,
    };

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
    fn attach_defaults_to_the_legacy_wire_format() {
        let legacy = serde_json::json!({
            "Attach": {
                "id": "session",
                "size": { "rows": 24, "cols": 80, "xpixel": 0, "ypixel": 0 }
            }
        });
        let request: Request = serde_json::from_value(legacy.clone()).unwrap();
        assert!(matches!(
            request,
            Request::Attach {
                transcripts: false,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(request).unwrap(), legacy);

        let mut requested = legacy;
        requested["Attach"]["transcripts"] = serde_json::json!(true);
        let request: Request = serde_json::from_value(requested.clone()).unwrap();
        assert!(matches!(
            request,
            Request::Attach {
                transcripts: true,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(request).unwrap(), requested);
    }

    #[test]
    fn reopening_a_deleted_conversation_falls_back_only_for_resume() -> Result<()> {
        let dir = tempdir()?;
        let workspace = dir.path().join("workspace");
        let db = dir.path().join("sessions.db");
        let store = Store::open(&db, workspace.clone())?;
        let id = store.begin("openai", "model")?;
        let row = Row {
            id: "managed-id".into(),
            spec: Spec {
                workspace,
                name: "kept label".into(),
                project: None,
                profile: None,
                conversation: Some(id.clone()),
            },
            phase: Phase::Stopped,
        };
        let mut resume: RunnerSetup = serde_json::from_value(serde_json::to_value(&row)?)?;
        assert!(!resume.supports_replace_preview);
        assert!(!resume.allow_missing_conversation);
        resume.allow_missing_conversation = true;
        resume.supports_replace_preview = true;
        let old_runner: Row = serde_json::from_value(serde_json::to_value(&resume)?)?;
        assert_eq!(old_runner.id, row.id);
        assert_eq!(
            resume.conversation_for_launch(&db)?.as_deref(),
            Some(id.as_str())
        );
        store.delete(&id)?;

        assert!(resume.conversation_for_launch(&db)?.is_none());
        assert_eq!(resume.row.spec.conversation.as_deref(), Some(id.as_str()));
        assert_eq!(resume.row.spec.name, "kept label");
        resume.allow_missing_conversation = false;
        assert_eq!(
            resume.conversation_for_launch(&db)?.as_deref(),
            Some(id.as_str())
        );
        Ok(())
    }

    #[test]
    fn preview_replacement_drops_old_text_and_spend_even_without_a_new_id() {
        let mut entry = Entry::new(Row {
            id: "managed-id".into(),
            spec: Spec {
                workspace: "/workspace".into(),
                name: "test".into(),
                project: None,
                profile: None,
                conversation: Some("same-id".into()),
            },
            phase: Phase::Idle,
        });
        entry.beat(Beat::Text("abandoned answer".into()));
        entry.beat(Beat::Spend {
            input: 4,
            output: 9,
            cost: 2.0,
        });
        entry.replace_preview(vec![Beat::Prompt("retained prompt".into())]);
        let view = entry.snapshot();
        assert_eq!(view.row.spec.conversation.as_deref(), Some("same-id"));
        assert_eq!(view.beats, [Beat::Prompt("retained prompt".into())]);
        assert!(view.lines.is_empty());
        entry.replace_preview(Vec::new());
        assert!(entry.snapshot().beats.is_empty());
    }

    #[test]
    fn the_preview_updates_an_unfinished_reasoning_line_before_an_answer_arrives() {
        let mut entry = Entry::new(Row {
            id: "session".into(),
            spec: Spec {
                workspace: "/workspace".into(),
                name: "test".into(),
                project: None,
                profile: None,
                conversation: None,
            },
            phase: Phase::Running,
        });
        entry.beat(Beat::Thinking("consider".into()));
        assert_eq!(entry.snapshot().beats, [Beat::Thinking("consider".into())]);
        entry.beat(Beat::Thinking("ing options".into()));
        entry.beat(Beat::Text("Here is the answer.".into()));
        assert_eq!(
            entry.snapshot().beats,
            [
                Beat::Thinking("considering options".into()),
                Beat::Text("Here is the answer.".into()),
            ]
        );
        for _ in 0..=TAIL {
            entry.beat(Beat::Note("x".into()));
        }
        assert_eq!(entry.snapshot().beats.len(), TAIL);
    }

    #[test]
    fn editing_labels_preserves_session_identity_and_persists() {
        let dir = tempdir().unwrap();
        let (events, _input) = mpsc::sync_channel(1);
        let mut manager = Manager::load(dir.path().to_path_buf(), events.clone()).unwrap();
        let workspace = dir.path().join("worktree");
        let mut entry = Entry::new(Row {
            id: "ab123".into(),
            spec: Spec {
                name: "old".into(),
                project: None,
                workspace: workspace.clone(),
                profile: Some("review".into()),
                conversation: Some("conv123".into()),
            },
            phase: Phase::Running,
        });
        entry.output("live preview".into());
        manager.entries.insert("ab123".into(), entry);
        manager
            .request(Request::Rename {
                id: "ab".into(),
                name: "  Release review  ".into(),
            })
            .unwrap();
        manager
            .request(Request::Group {
                id: "ab".into(),
                project: Some("Platform launch".into()),
            })
            .unwrap();
        assert!(
            manager
                .request(Request::Rename {
                    id: "ab".into(),
                    name: "bad\nname".into()
                })
                .is_err()
        );
        assert!(
            manager
                .request(Request::Group {
                    id: "ab".into(),
                    project: Some(" ".into())
                })
                .is_err()
        );
        let entry = &manager.entries["ab123"];
        assert_eq!(entry.row.phase, Phase::Running);
        assert_eq!(entry.preview.beats, [Beat::Note("live preview".into())]);

        let mut manager = Manager::load(dir.path().to_path_buf(), events.clone()).unwrap();
        let spec = &manager.entries["ab123"].row.spec;
        assert_eq!(spec.name, "Release review");
        assert_eq!(spec.project.as_deref(), Some("Platform launch"));
        assert_eq!(spec.workspace, workspace);
        assert_eq!(spec.profile.as_deref(), Some("review"));
        assert_eq!(spec.conversation.as_deref(), Some("conv123"));
        manager
            .request(Request::Group {
                id: "ab123".into(),
                project: None,
            })
            .unwrap();
        let manager = Manager::load(dir.path().to_path_buf(), events).unwrap();
        assert_eq!(manager.entries["ab123"].row.spec.project, None);
    }

    #[test]
    fn deleting_a_stopped_entry_persists_without_touching_its_transcript() {
        let dir = tempdir().unwrap();
        let (events, _input) = mpsc::sync_channel(1);
        let mut manager = Manager::load(dir.path().to_path_buf(), events.clone()).unwrap();
        let workspace = dir.path().join("worktree");
        let store = Store::open(&dir.path().join("sessions.db"), workspace.clone()).unwrap();
        let conversation = store.begin("test", "model").unwrap();
        let prompt = Item::User("keep this transcript".into());
        store.append(&conversation, &prompt).unwrap();
        for (id, phase) in [("remove-me", Phase::Stopping), ("keep-me", Phase::Stopped)] {
            manager.entries.insert(
                id.into(),
                Entry::new(Row {
                    id: id.into(),
                    spec: Spec {
                        workspace: workspace.clone(),
                        name: id.into(),
                        project: None,
                        profile: None,
                        conversation: Some(conversation.clone()),
                    },
                    phase,
                }),
            );
        }
        manager.persist().unwrap();
        assert!(
            manager
                .request(Request::Delete {
                    id: "remove".into()
                })
                .is_err()
        );
        manager.entries.get_mut("remove-me").unwrap().row.phase = Phase::Stopped;
        assert!(matches!(
            manager
                .request(Request::Delete {
                    id: "remove".into()
                })
                .unwrap(),
            Response::Ok
        ));
        let reopened = Manager::load(dir.path().to_path_buf(), events).unwrap();
        assert!(reopened.id("remove").is_err());
        assert!(reopened.id("keep").is_ok());
        assert_eq!(store.load(&conversation).unwrap().items, [prompt]);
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
        assert!(running.live.is_none() && running.preview.beats.is_empty());
        assert_eq!(reopened.entries["b0"].row.phase, Phase::Stopped);
    }
}
