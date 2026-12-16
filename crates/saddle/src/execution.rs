use saddle_limits as budgets;
use std::env::{self, join_paths};
use std::io;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use saddle_cap::sandbox::{ExecRequest, NamedLaunch, PROXY_PORT, SandboxSpec, lower_exec};
use saddle_cap::{Location, Principal, RelPath, RootName, Scope};
use saddle_policy::{Kind, Request};
use saddle_sandbox::{Capture, Output, launch_availability, run_observed, spawn};
use saddle_wit::saddle::host::exec::Reply;
use saddle_wit::saddle::host::run_binary::{Launch, Reply as LaunchReply};
use serde_json::json;
use tempfile::{Builder, TempDir};

use crate::config::sandbox_overrides::resolve_missing;
use crate::net::bridge::{Bridge, NamedCeiling};
use crate::session::Session;
use crate::tools::timeout;
use crate::{cancel, tasks};

pub type LiveOutput<'a> = Option<&'a mut dyn FnMut(String)>;

pub const HELPER_ARG: &str = "__sandbox";

pub struct Prepared {
    pub spec: SandboxSpec,
    deadline: Option<Instant>,
    capture_bytes: usize,
    listeners: Vec<TcpListener>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifetime {
    Bounded(Duration),
    Unbounded,
}

pub struct Completed {
    output: io::Result<Output>,
}

pub fn prepare(
    session: &mut Session,
    who: &Principal,
    call: &str,
    argv: Vec<String>,
    lifetime: Lifetime,
    listen: Option<&str>,
) -> Result<Result<Prepared, String>> {
    if argv.is_empty()
        || argv.len() > budgets::exec_arguments()
        || argv.iter().map(String::len).sum::<usize>() > budgets::exec_argument_bytes()
        || argv.iter().any(|value| value.contains('\0'))
    {
        return Ok(Err("invalid command or exceeds argument bounds".into()));
    }
    let cwd = Location::new(RootName::workspace(), RelPath::default());
    let request = Request::Exec {
        argv: &argv,
        cwd: &cwd,
    };
    let decision = session.engine.decide(who, &request);
    session.audit.decision_for_call_details(
        who,
        &request,
        &decision,
        call,
        json!({"operation":"exec"}),
    )?;
    if !decision.allow {
        return Ok(Err(format!("denied: {}", decision.explanation)));
    }
    if let Err(reason) = &session.sandbox {
        return Ok(Err(format!("denied: exec is unavailable: {reason}")));
    }
    let grants = session
        .engine
        .policy()
        .grants(who)
        .context("execution principal has no grants")?;
    let lowered = lower_exec(
        grants,
        session.roots(),
        &session.setup.extras,
        ExecRequest {
            argv,
            cwd: &cwd,
            host_env: &session.host_env,
        },
    )?;
    let deadline = match lifetime {
        Lifetime::Unbounded => None,
        Lifetime::Bounded(requested_timeout) => {
            let timeout = requested_timeout
                .min(Duration::from_secs(budgets::exec_seconds() as u64))
                .max(Duration::from_secs(1))
                .min(lowered.timeout);
            let timeout = match timeout::remaining(timeout) {
                Ok(timeout) => timeout,
                Err(why) => return Ok(Err(why.to_string())),
            };
            Some(Instant::now() + timeout)
        }
    };
    let declared = match listen {
        None => None,
        Some(name) => {
            let declared = grants
                .exec
                .as_ref()
                .and_then(|exec| exec.listen.iter().find(|known| known.name == name))
                .cloned();
            let Some(declared) = declared else {
                session.audit.event(
                    Kind::Decision,
                    Some(who),
                    Some(Scope::Exec),
                    Some(false),
                    json!({"call_id":call,"operation":"exec-listen","name":name}),
                    "the listener is not declared by this principal's exec grant",
                )?;
                return Ok(Err(format!(
                    "denied: this principal's exec grant declares no listener named {name}"
                )));
            };
            Some(declared)
        }
    };
    let (listeners, listen_names) = match declared {
        None => (Vec::new(), Vec::new()),
        Some(declared) => match TcpListener::bind((declared.address, declared.port)) {
            Ok(socket) => {
                let name = declared.name.clone();
                session.audit.event(
                    Kind::Decision,
                    Some(who),
                    Some(Scope::Exec),
                    Some(true),
                    json!({
                        "call_id":call,
                        "operation":"exec-listen",
                        "name":name,
                        "address":declared.address.to_string(),
                        "port":declared.port,
                    }),
                    "inbound listener bound",
                )?;
                (vec![socket], vec![name])
            }
            Err(error) => {
                return Ok(Err(format!(
                    "denied: listener {} cannot bind {}:{}: {error}",
                    declared.name, declared.address, declared.port
                )));
            }
        },
    };
    let mut spec = lowered.spec;
    spec.open_files = Some(budgets::open_files() as u64);
    spec.listen = listen_names;
    Ok(Ok(Prepared {
        spec,
        deadline,
        capture_bytes: budgets::exec_capture_bytes(),
        listeners,
    }))
}

impl Prepared {
    pub fn run(
        self,
        cancel: &AtomicBool,
        service: &mut dyn FnMut(),
        capture: Option<Arc<Mutex<Capture>>>,
    ) -> Result<Completed> {
        let helper = env::current_exe().context("locating the saddle binary")?;
        let left = self
            .deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let output = if left.is_some_and(|left| left.is_zero()) {
            Ok(Output {
                code: None,
                signal: None,
                stdout: Vec::new(),
                stderr: Vec::new(),
                timed_out: true,
                cancelled: false,
                truncated: false,
            })
        } else {
            run_observed(
                &helper,
                &[HELPER_ARG],
                &self.spec,
                left,
                self.capture_bytes,
                cancel,
                service,
                capture,
                &self.listeners,
            )
        };
        Ok(Completed { output })
    }
}

pub fn finish(
    session: &mut Session,
    who: &Principal,
    call: &str,
    completed: Completed,
    denials: Vec<String>,
) -> Result<Reply> {
    finish_with_scope(
        session,
        who,
        call,
        Scope::Exec,
        "exec-completed",
        completed,
        denials,
    )
}

pub fn finish_with_scope(
    session: &mut Session,
    who: &Principal,
    call: &str,
    scope: Scope,
    operation: &str,
    completed: Completed,
    denials: Vec<String>,
) -> Result<Reply> {
    let output = completed.output.context("running the sandbox helper")?;
    session.audit.event(
        Kind::Decision,
        Some(who),
        Some(scope),
        Some(true),
        json!({
            "call_id":call,
            "operation":operation,
            "code":output.code,
            "signal":output.signal,
            "timed_out":output.timed_out,
            "cancelled":output.cancelled,
            "stdout_bytes":output.stdout.len(),
            "stderr_bytes":output.stderr.len(),
        }),
        "execution completed",
    )?;
    Ok(reply(output, denials))
}

fn reply(output: Output, denials: Vec<String>) -> Reply {
    Reply {
        code: output.code,
        signal: output.signal,
        stdout: output.stdout,
        stderr: output.stderr,
        timed_out: output.timed_out,
        cancelled: output.cancelled,
        truncated: output.truncated,
        denials,
    }
}

pub fn execute(
    session: &mut Session,
    who: &Principal,
    call: &str,
    argv: Vec<String>,
    requested_timeout: Duration,
    effects: &mut bool,
) -> Result<Result<Reply, String>> {
    tasks::service(session)?;
    let mut prepared = match prepare(
        session,
        who,
        call,
        argv,
        Lifetime::Bounded(requested_timeout),
        None,
    )? {
        Ok(prepared) => prepared,
        Err(why) => return Ok(Err(why)),
    };
    let tmp = session
        .roots()
        .get(&RootName::tmp())
        .context("no temporary root")?
        .to_path_buf();
    let mut bridge = Bridge::start(&tmp, session.net_in_flight.clone()).ok();
    if let Some(bridge) = &bridge {
        prepared.spec.net = Some(bridge.spec());
    }
    let stop = AtomicBool::new(cancel::FLAG.load(Ordering::Relaxed));
    let session_cancel = session.cancel.clone();
    let mut denials = Vec::new();
    let mut failure = None;
    *effects = true;
    let completed = prepared.run(
        &stop,
        &mut || {
            if cancel::FLAG.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
                stop.store(true, Ordering::Relaxed);
            }
            if failure.is_some() {
                return;
            }
            if let Err(error) = tasks::service(session) {
                failure = Some(error);
                stop.store(true, Ordering::Relaxed);
                return;
            }
            if let Some(bridge) = bridge.as_mut() {
                match bridge.service_as(session, who, Some(call)) {
                    Ok(notes) => denials.extend(
                        notes
                            .into_iter()
                            .take(budgets::exec_report_denials().saturating_sub(denials.len())),
                    ),
                    Err(error) => {
                        failure = Some(error);
                        stop.store(true, Ordering::Relaxed);
                    }
                }
            }
        },
        None,
    );
    if let Some(bridge) = bridge {
        bridge.finish();
    }
    let reply = finish(session, who, call, completed?, denials)?;
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(Ok(reply))
}

pub const CLAUDE_PROFILE: &str = "claude-code";

fn check_launch_target(
    alias: &Path,
    target: &Path,
    protected: &[PathBuf],
    agent_write: &[PathBuf],
) -> Result<(), String> {
    let alias_parent = alias
        .parent()
        .ok_or_else(|| {
            format!(
                "launch executable has no parent directory: {}",
                alias.display()
            )
        })
        .and_then(|parent| resolve_missing(parent).map_err(|error| format!("{error:#}")))?;
    let file_name = alias
        .file_name()
        .ok_or_else(|| format!("launch executable has no file name: {}", alias.display()))?;
    let resolved_alias = alias_parent.join(file_name);
    for candidate in [alias, resolved_alias.as_path(), target] {
        if protected
            .iter()
            .chain(agent_write)
            .any(|claim| candidate.starts_with(claim) || claim.starts_with(candidate))
        {
            return Err(format!(
                "launch executable path overlaps protected or agent-writable paths: {}",
                candidate.display()
            ));
        }
    }
    Ok(())
}

pub fn claude_launch(session: &mut Session, argv: &[String], cwd: &Path) -> Result<Child> {
    let request = Request::RunBinary {
        profile: CLAUDE_PROFILE,
    };
    let who = Principal::Agent;
    let decision = session.engine.decide(&who, &request);
    session.audit.decision_for_call_details(
        &who,
        &request,
        &decision,
        "claude-code-provider",
        json!({"operation":"claude-code-provider","execution":"host","argv":argv,"cwd":cwd}),
    )?;
    if !decision.allow {
        bail!(
            "claude code requires the exact `run-binary claude-code` grant: {}",
            decision.explanation
        );
    }
    let Some(profile) = session.setup.launch_profiles.get(CLAUDE_PROFILE) else {
        bail!("claude code launch profile is not configured");
    };
    if !profile.host_execution || profile.read_workspace || profile.write_workspace {
        bail!("claude code requires a host launch profile with no workspace claims");
    }
    let paths = |paths: Vec<PathBuf>| -> Result<Vec<PathBuf>> {
        paths.iter().map(|path| resolve_missing(path)).collect()
    };
    let target = session
        .launch_baselines
        .target(&profile.executable)
        .map_err(|why| anyhow!(why))?;
    let executable_sha256 = session
        .launch_baselines
        .expected(profile, target)
        .map_err(|why| anyhow!(why))?;
    let program = target
        .to_str()
        .context("claude code executable path is not utf-8")?;
    if program
        .len()
        .saturating_add(argv.iter().map(String::len).sum::<usize>())
        > budgets::exec_argument_bytes()
    {
        bail!("claude code launch exceeds argument bounds");
    }
    let protected = paths(session.setup.paths.protected())?;
    let agent_write = paths(
        session
            .setup
            .extras
            .write
            .iter()
            .cloned()
            .chain(session.roots().iter().map(|(_, p)| p.to_path_buf()))
            .chain(
                session
                    .setup
                    .launch_profiles
                    .values()
                    .flat_map(|profile| profile.write.iter().cloned()),
            )
            .collect(),
    )?;
    check_launch_target(&profile.executable, target, &protected, &agent_write)
        .map_err(|why| anyhow!(why))?;
    let mut environment = vec![("PATH".into(), "/usr/bin:/bin".into())];
    if let Some(home) = session.host_env.iter().find(|(key, _)| key == "HOME") {
        environment.push(home.clone());
    }
    spawn(
        &env::current_exe()?,
        &[HELPER_ARG],
        &SandboxSpec {
            argv: [program.to_owned()]
                .into_iter()
                .chain(argv.iter().cloned())
                .collect(),
            cwd: cwd.to_owned(),
            env: environment,
            read: Vec::new(),
            write: Vec::new(),
            net: None,
            listen: Vec::new(),
            open_files: None,
            named_launch: Some(NamedLaunch {
                protected,
                agent_write,
                executable_sha256,
                helpers: Vec::new(),
                unix_listen: Vec::new(),
                preserve_primary_gid: false,
                host_execution: true,
            }),
        },
    )
    .context("starting the authorized claude code launch")
}

pub struct PreparedLaunch {
    pub spec: SandboxSpec,
    pub bridge: Option<Bridge>,
    pub ceiling: Option<NamedCeiling>,
    pub dir: TempDir,
}

pub fn named_spec(
    session: &Session,
    who: &Principal,
    name: &str,
    argv: Vec<String>,
    allow_children: bool,
) -> Result<Result<PreparedLaunch, String>> {
    let Some(profile) = session.setup.launch_profiles.get(name) else {
        return Ok(Err("denied: launch profile is undefined".into()));
    };
    if !profile.host_execution
        && let Err(why) = launch_availability()
    {
        return Ok(Err(format!("denied: {why}")));
    }
    let target = match session.launch_baselines.target(&profile.executable) {
        Ok(target) => target,
        Err(why) => return Ok(Err(why)),
    };
    let Some(program) = target.to_str() else {
        return Ok(Err("launch executable path is not UTF-8".into()));
    };
    if program
        .len()
        .saturating_add(argv.iter().map(String::len).sum::<usize>())
        > budgets::exec_argument_bytes()
    {
        return Ok(Err("named launch exceeds argument bounds".into()));
    }
    let claim_paths = |paths: Vec<PathBuf>| {
        paths
            .into_iter()
            .map(|path| resolve_missing(&path))
            .collect::<Result<Vec<_>>>()
    };
    let protected = claim_paths(session.setup.paths.protected())?;
    let write = session
        .setup
        .extras
        .write
        .iter()
        .cloned()
        .chain(session.roots().iter().map(|(_, path)| path.to_path_buf()))
        .collect();
    let mut agent_write = claim_paths(write)?;
    if profile.host_execution {
        agent_write.extend(claim_paths(
            session
                .setup
                .launch_profiles
                .values()
                .flat_map(|profile| profile.write.iter().cloned())
                .collect(),
        )?);
    }
    if let Err(why) = check_launch_target(&profile.executable, target, &protected, &agent_write) {
        return Ok(Err(why));
    }
    let dir = Builder::new()
        .prefix("launch-")
        .tempdir_in(&session.setup.paths.state)
        .context("creating private named-launch directory")?;
    let expected = |path: &Path| session.launch_baselines.expected(profile, path);
    let executable_sha256 = match expected(target) {
        Ok(digest) => digest,
        Err(why) => return Ok(Err(why)),
    };
    let helpers = if allow_children {
        match profile
            .helpers
            .iter()
            .map(|path| {
                let resolved = session.launch_baselines.target(path)?;
                check_launch_target(path, resolved, &protected, &agent_write)?;
                Ok((resolved.to_path_buf(), expected(resolved)?))
            })
            .collect::<Result<Vec<_>, String>>()
        {
            Ok(helpers) => helpers,
            Err(why) => return Ok(Err(why)),
        }
    } else {
        Vec::new()
    };
    let path = if profile.host_execution {
        "/usr/bin:/bin".into()
    } else if helpers.is_empty() {
        String::new()
    } else {
        join_paths(
            [target]
                .into_iter()
                .chain(helpers.iter().map(|(path, _)| path.as_path()))
                .filter_map(Path::parent),
        )
        .context("building helper lookup path")?
        .into_string()
        .map_err(|_| anyhow!("helper lookup path is not UTF-8"))?
    };
    let mut environment = vec![("PATH".into(), path)];
    if let Some((key, value)) = session.host_env.iter().find(|(key, _)| key == "HOME") {
        environment.push((key.clone(), value.clone()));
    }
    let mut ceiling = NamedCeiling {
        https_hosts: profile.net.clone(),
        ssh_hosts: profile.ssh_hosts.clone(),
        unix_paths: profile.unix_sockets.iter().map(PathBuf::from).collect(),
        ..NamedCeiling::default()
    };
    let grants = session.engine.policy().grants(who);
    let unix_granted = grants.is_some_and(|g| {
        profile
            .unix_sockets
            .iter()
            .any(|path| g.unix_socket_grant(path).is_some())
    });
    if unix_granted {
        ceiling.forbidden_unix_paths = protected.iter().chain(&agent_write).cloned().collect();
        ceiling.forbidden_unix_paths.extend(claim_paths(
            session
                .setup
                .launch_profiles
                .values()
                .flat_map(|profile| profile.write.iter().cloned())
                .collect(),
        )?);
    }
    let net_granted = grants.is_some_and(|g| {
        ceiling
            .https_hosts
            .iter()
            .any(|host| g.net.iter().any(|grant| grant.allows("https", host, 443)))
            || ceiling
                .ssh_hosts
                .iter()
                .any(|host| g.net.iter().any(|grant| grant.allows("ssh", host, 22)))
    });
    let bridge = if net_granted || unix_granted {
        let bridge = Bridge::start_named(dir.path(), session.net_in_flight.clone())
            .context("starting named-launch network proxy")?;
        let proxy = format!("http://127.0.0.1:{PROXY_PORT}");
        for key in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"] {
            environment.push((key.into(), proxy.clone()));
        }
        Some(bridge)
    } else {
        None
    };
    let cwd = if profile.read_workspace || profile.write_workspace {
        session.setup.workspace.clone()
    } else {
        dir.path().to_path_buf()
    };
    let spec = SandboxSpec {
        argv: [program.to_owned()].into_iter().chain(argv).collect(),
        cwd,
        env: environment,
        read: profile
            .read
            .iter()
            .chain(profile.read_workspace.then_some(&session.setup.workspace))
            .cloned()
            .collect(),
        write: profile
            .write
            .iter()
            .chain(profile.write_workspace.then_some(&session.setup.workspace))
            .cloned()
            .collect(),
        net: bridge.as_ref().map(Bridge::spec),
        listen: Vec::new(),
        open_files: (!profile.host_execution).then(|| budgets::open_files() as u64),
        named_launch: Some(NamedLaunch {
            protected,
            agent_write,
            executable_sha256,
            helpers,
            unix_listen: profile.unix_listen.clone(),
            preserve_primary_gid: profile.preserve_primary_gid,
            host_execution: profile.host_execution,
        }),
    };
    Ok(Ok(PreparedLaunch {
        spec,
        bridge,
        ceiling: Some(ceiling),
        dir,
    }))
}

pub fn run_launch_spec(
    spec: SandboxSpec,
    deadline: Option<Instant>,
    capture_bytes: usize,
    cancel: &AtomicBool,
    capture: Option<Arc<Mutex<Capture>>>,
) -> Result<Completed> {
    let helper = env::current_exe().context("locating the saddle binary")?;
    let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
    let output = if left.is_some_and(|left| left.is_zero()) {
        Ok(Output {
            code: None,
            signal: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            timed_out: true,
            cancelled: false,
            truncated: false,
        })
    } else {
        run_observed(
            &helper,
            &[HELPER_ARG],
            &spec,
            left,
            capture_bytes,
            cancel,
            &mut || {},
            capture,
            &[],
        )
    };
    Ok(Completed { output })
}

pub fn authorize_launch(
    session: &mut Session,
    who: &Principal,
    call: &str,
    name: &str,
    allow_children: bool,
) -> Result<Result<Duration, String>> {
    if name == CLAUDE_PROFILE {
        session.audit.event(
            Kind::Decision,
            Some(who),
            Some(Scope::RunBinary),
            Some(false),
            json!({"call_id":call,"operation":"run-binary","profile":name}),
            "the claude-code launch profile is reserved for provider turns",
        )?;
        return Ok(Err(
            "denied: the claude-code launch profile is reserved for provider turns".into(),
        ));
    }
    let request = Request::RunBinary { profile: name };
    let decision = session.engine.decide(who, &request);
    let profile = session.setup.launch_profiles.get(name);
    let mut details = json!({"operation":"run-binary","allow_children":allow_children});
    if let Some(profile) = profile {
        details["execution"] = json!(if profile.host_execution {
            "host"
        } else {
            "sandbox"
        });
    }
    if decision.allow
        && let Some(profile) = profile
        && !profile.unix_listen.is_empty()
    {
        details["unix_listen"] = json!(profile.unix_listen);
        details["preserve_primary_gid"] = json!(profile.preserve_primary_gid);
    }
    session
        .audit
        .decision_for_call_details(who, &request, &decision, call, details)?;
    if !decision.allow {
        return Ok(Err(format!("denied: {}", decision.explanation)));
    }
    let Some(profile) = profile else {
        return Ok(Err("denied: launch profile is undefined".into()));
    };
    if profile.host_execution && !allow_children {
        return Ok(Err(
            "host execution cannot enforce allow_children = false".into()
        ));
    }
    let limit = Duration::from_secs(
        profile
            .timeout_secs
            .map_or(budgets::exec_seconds() as u64, |s| u64::from(s.get())),
    );
    Ok(Ok(limit))
}

#[allow(
    clippy::too_many_arguments,
    reason = "launch carries the audited invocation and an optional display sink"
)]
pub fn launch(
    session: &mut Session,
    who: &Principal,
    call: &str,
    request: Launch,
    allow_children: bool,
    deadline: Instant,
    effects: &mut bool,
    mut live: LiveOutput<'_>,
) -> Result<Result<LaunchReply, String>> {
    let Launch {
        profile: name,
        argv,
        ..
    } = request;
    let limit = match authorize_launch(session, who, call, &name, allow_children)? {
        Ok(limit) => limit,
        Err(why) => return Ok(Err(why)),
    };
    let timeout =
        match timeout::remaining(limit.min(deadline.saturating_duration_since(Instant::now()))) {
            Ok(timeout) if !timeout.is_zero() => timeout,
            _ => return Ok(Err("named launch timed out before starting".into())),
        };
    let end = Instant::now() + timeout;
    let prepared = match named_spec(session, who, &name, argv, allow_children)? {
        Ok(prepared) => prepared,
        Err(why) => return Ok(Err(why)),
    };
    let PreparedLaunch {
        spec,
        mut bridge,
        ceiling,
        dir: _dir,
    } = prepared;
    let helper = env::current_exe().context("locating the saddle binary")?;
    let stop = AtomicBool::new(cancel::FLAG.load(Ordering::Relaxed));
    let session_cancel = session.cancel.clone();
    let mut denials = Vec::new();
    let mut failure = None;
    let left = end.saturating_duration_since(Instant::now());
    if left.is_zero() || stop.load(Ordering::Relaxed) {
        if let Some(bridge) = bridge {
            bridge.finish();
        }
        return Ok(Err(
            "named launch cancelled or timed out before starting".into()
        ));
    }
    *effects = true;
    let capture = live
        .is_some()
        .then(|| Arc::new(Mutex::new(Capture::default())));
    let limit = budgets::exec_capture_bytes();
    let preview_limit = limit.min(budgets::exec_present_bytes());
    let mut previous = (0, 0, false);
    let mut next_update = Instant::now();
    let result = run_observed(
        &helper,
        &[HELPER_ARG],
        &spec,
        Some(left),
        limit,
        &stop,
        &mut || {
            let now = Instant::now();
            if now >= next_update
                && let Some(emit) = &mut live
                && let Some(capture) = &capture
            {
                let preview = capture.lock().ok().and_then(|capture| {
                    let stdout = &capture.stdout[..capture.stdout.len().min(preview_limit / 2)];
                    let stderr =
                        &capture.stderr[..capture.stderr.len().min(preview_limit.div_ceil(2))];
                    let clipped = capture.truncated
                        || stdout.len() < capture.stdout.len()
                        || stderr.len() < capture.stderr.len();
                    let lengths = (stdout.len(), stderr.len(), clipped);
                    if lengths == previous {
                        return None;
                    }
                    previous = lengths;
                    let mut text = String::new();
                    for (label, bytes) in [("stdout", stdout), ("stderr", stderr)] {
                        if !bytes.is_empty() {
                            text.push_str(label);
                            text.push_str(":\n");
                            text.push_str(&String::from_utf8_lossy(bytes));
                            if !text.ends_with('\n') {
                                text.push('\n');
                            }
                        }
                    }
                    if clipped {
                        text.push_str("… live output truncated\n");
                    }
                    Some(text)
                });
                if let Some(preview) = preview {
                    emit(preview);
                }
                next_update = now + Duration::from_millis(100);
            }
            if cancel::FLAG.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
                stop.store(true, Ordering::Relaxed);
            }
            if let Some(bridge) = bridge.as_mut() {
                match bridge.service_bounded(
                    session,
                    who,
                    Some(call),
                    ceiling.as_ref().map(NamedCeiling::as_ref),
                ) {
                    Ok(notes) => denials.extend(
                        notes
                            .into_iter()
                            .take(budgets::exec_report_denials().saturating_sub(denials.len())),
                    ),
                    Err(error) => {
                        failure = Some(error);
                        stop.store(true, Ordering::Relaxed);
                    }
                }
            }
        },
        capture.clone(),
        &[],
    );
    if let Some(bridge) = bridge {
        bridge.finish();
    }
    if let Some(error) = failure {
        return Err(error);
    }
    let output = match result {
        Ok(output) => output,
        Err(error) => {
            session.audit.event(
                Kind::Decision,
                Some(who),
                Some(Scope::RunBinary),
                Some(false),
                json!({"call_id":call,"operation":"run-binary-failed","profile":name}),
                "named launch helper failed",
            )?;
            return Ok(Err(format!("running the named launch helper: {error}")));
        }
    };
    session.audit.event(Kind::Decision, Some(who), Some(Scope::RunBinary), Some(true), json!({"call_id":call,"operation":"run-binary-completed","profile":name,"code":output.code,"signal":output.signal,"timed_out":output.timed_out,"cancelled":output.cancelled,"stdout_bytes":output.stdout.len(),"stderr_bytes":output.stderr.len()}), "named launch completed")?;
    Ok(Ok(LaunchReply {
        code: output.code,
        signal: output.signal,
        stdout: output.stdout,
        stderr: output.stderr,
        timed_out: output.timed_out,
        cancelled: output.cancelled,
        truncated: output.truncated,
        denials,
    }))
}
