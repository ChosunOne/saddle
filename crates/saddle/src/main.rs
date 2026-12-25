use crate::mcp::Exposure;
use crate::provider::decisions::{
    self, Backend as DecisionBackend, TYPESAFE_AUTH_ID, TYPESAFE_KEY_ENV,
};
use crate::provider::litellm;
use saddle_policy::audit;
use serde_json::{to_value as json_value, to_writer as write_json};
use std::env;
use std::fs;
use std::io;
use std::mem;
use std::time::SystemTime;
mod agent;
mod allow;
mod auth;
mod cache;
mod cancel;
mod claude_code;
mod compact;
mod config;
mod context;
mod defaults;
mod diagnostics;
mod execution;
mod file_read;
mod fs_access;
mod goal;
mod ignore;
mod manager;
mod mcp;
mod net;
mod network;
mod output;
mod paths;
mod plugins;
mod provider;
mod questions;
mod resources;
mod search_transport;
mod session;
mod skills;
mod standard;
mod store;
mod tasks;
mod team;
mod term;
mod tools;
mod transcript;
mod tui;
mod turn_status;

use std::io::{BufRead, IsTerminal, Read, Write, stdin};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use saddle_cap::Principal;
use saddle_cap::policy::McpGrant;

use crate::agent::{Agent, End};
use crate::config::UserConfig;
use crate::mcp::stdio::Client;
use crate::mcp::{McpEntry, Transport};
use crate::net::bridge::{Bridge, NamedCeiling};
use crate::plugins::HostFailure;
use crate::provider::{MissingModel, Provider, ProviderConfig};
use crate::session::{PrivateTmp, Session, Setup, session_id};
use crate::term::Terminal;
use crate::tools::{ToolOutput, timeout};
use tempfile::TempDir;

#[derive(Parser)]
#[command(
    name = "saddle",
    version,
    about = "Coding-agent harness whose plugins run under declared scopes"
)]
struct Cli {
    #[arg(long, short = 'C', global = true, default_value = ".")]
    dir: PathBuf,
    #[arg(long, global = true)]
    grant: Vec<String>,
    #[arg(long, global = true)]
    revoke: Vec<String>,
    #[arg(long, global = true, value_name = "NAME")]
    profile: Option<String>,
    #[arg(long, global = true, value_name = "NAME")]
    use_theme: Option<String>,
    #[arg(long, global = true)]
    session: Option<String>,
    #[command(flatten)]
    agent: AgentArgs,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Args)]
struct AgentArgs {
    #[arg(long, conflicts_with = "resume_latest")]
    name: Option<String>,
    #[arg(long, short)]
    provider: Option<String>,
    #[arg(long, short)]
    model: Option<String>,
    #[arg(long)]
    max_steps: Option<usize>,
    #[arg(long, value_name = "LEVEL", visible_alias = "thinking")]
    effort: Option<String>,
    #[arg(long = "continue", short = 'c')]
    resume_latest: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum Cmd {
    Tools {
        #[arg(long)]
        config: bool,
    },
    Plugin {
        #[command(subcommand)]
        cmd: PluginCmd,
    },
    Run {
        prompt: Option<String>,
        #[command(flatten)]
        agent: AgentArgs,
    },
    #[command(about = "Query OpenAI Decisions or TypeSafe System One (JSON on stdin)")]
    Decide {
        #[arg(long = "provider", value_enum)]
        decision_provider: Option<DecisionBackend>,
        #[arg(
            long,
            help = "List available TypeSafe models instead of reading a request"
        )]
        list_models: bool,
    },
    Check,
    Tool {
        name: String,
        input: String,
    },
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },
    Login {
        provider: String,
    },
    Logout {
        provider: String,
    },
    Session {
        #[command(subcommand)]
        cmd: SessionCmd,
    },
    #[command(about = "Run and steer sessions across workspaces in one terminal")]
    Manage {
        #[command(subcommand)]
        cmd: Option<manager::Cmd>,
    },
    Audit {
        #[command(subcommand)]
        cmd: AuditCmd,
    },
}

#[derive(Subcommand)]
enum PluginCmd {
    Install { manifest: PathBuf },
    List,
    Call { id: String, input: String },
}

#[derive(Subcommand)]
enum McpCmd {
    List,
    #[command(about = "Serve explicitly selected Saddle tools over local MCP stdio")]
    Serve {
        #[arg(long = "tool", required = true)]
        tools: Vec<String>,
    },
    Auth {
        server: String,
    },
    Logout {
        server: String,
    },
    Call {
        server: String,
        tool: String,
        #[arg(default_value = "{}")]
        input: String,
    },
}

#[derive(Subcommand)]
enum SessionCmd {
    Allow {
        id: String,
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    Pending,
    List {
        #[arg(default_value = "")]
        filter: String,
    },
    Revoke {
        id: String,
    },
}

#[derive(Subcommand)]
enum AuditCmd {
    Verify { log: PathBuf },
}

fn main() -> ExitCode {
    let hidden = {
        let mut args = env::args_os().skip(1);
        match args.next().as_deref() {
            Some(arg) if arg == "__sandbox" => saddle_sandbox::helper_main(),
            Some(arg) if arg == "__claude_mcp" => {
                return match args.next().map(PathBuf::from) {
                    Some(socket) if mcp::server::relay(&socket).is_ok() => ExitCode::SUCCESS,
                    _ => ExitCode::FAILURE,
                };
            }
            Some(arg) if arg == "__manager" => Some(manager::daemon()),
            Some(arg) if arg == "__managed_runner" => Some(manager::child()),
            _ => None,
        }
    };
    match hidden.unwrap_or_else(|| run(Cli::parse())) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("saddle: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    if let Some(Cmd::Audit {
        cmd: AuditCmd::Verify { log },
    }) = &cli.cmd
    {
        return verify(log);
    }
    let paths = paths::Paths::from_env()?;
    if let Some(Cmd::Decide {
        decision_provider,
        list_models,
    }) = &cli.cmd
    {
        return decide(&paths, *decision_provider, *list_models);
    }
    if let Some(Cmd::Manage { cmd }) = cli.cmd {
        ensure!(
            cli.grant.is_empty() && cli.revoke.is_empty() && cli.session.is_none(),
            "managed sessions use workspace policy and named profiles; use `manage start --conversation` for a saved conversation"
        );
        return manager::cli(&paths, &cli.dir, cli.profile, cmd);
    }
    let migrated: Vec<PathBuf> =
        config::migrate(&paths.user_config(), &paths.policies_dir()).unwrap_or_default();
    let mut created: Vec<String> = defaults::ensure(&paths)?
        .iter()
        .map(|p| format!("created {} with defaults; edit it freely", p.display()))
        .collect();
    if !migrated.is_empty() {
        created.push(format!(
            "moved {} grants file(s) into {}; the originals are kept as .imported",
            migrated.len(),
            paths.user_config().display()
        ));
    }
    if !matches!(cli.cmd, None | Some(Cmd::Run { .. })) {
        for line in &created {
            eprintln!("saddle: {line}");
        }
    }
    let overrides = config::Overrides {
        grant: cli.grant,
        revoke: cli.revoke,
        profile: cli.profile,
    };
    let session = match cli.session {
        Some(id) => {
            allow::check_id(&id)?;
            let allowance = allow::Allowance::new(&paths.state);
            match allow::Allowance::resolve(&id, &allowance.allowed())? {
                Some(full) => full,
                None => id,
            }
        }
        None => session_id(),
    };
    let one = OneRun {
        session: &session,
        overrides: &overrides,
        theme: cli.use_theme,
    };
    match cli.cmd {
        None => run_agent(&cli.dir, None, cli.agent, paths, created, one, None),
        Some(Cmd::Run { prompt, agent }) => {
            run_agent(&cli.dir, prompt, agent, paths, created, one, None)
        }
        Some(Cmd::Tools { config }) => {
            if config {
                print!("{}", standard::DEFAULT_PROFILES);
            } else {
                for artifact in saddle_standard::ARTIFACTS {
                    println!(
                        "{} · {} · sha256 {}",
                        artifact.name, artifact.id, artifact.sha256
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Check) => check(&cli.dir, &overrides),
        Some(Cmd::Tool { name, input }) => {
            tool(&cli.dir, &name, &input, &session, &paths, &overrides)
        }
        Some(Cmd::Mcp { cmd }) => mcp_cmd(cmd, &cli.dir, &session, &paths, &overrides),
        Some(Cmd::Plugin { cmd }) => plugin_cmd(cmd, &cli.dir, &session, &paths, &overrides),
        Some(Cmd::Login { provider }) => login(&provider, &paths),
        Some(Cmd::Logout { provider }) => logout(&provider, &paths),
        Some(Cmd::Session { cmd }) => session_cmd(cmd, &paths),
        Some(Cmd::Decide { .. }) => unreachable!("handled above"),
        Some(Cmd::Audit { .. } | Cmd::Manage { .. }) => unreachable!("handled above"),
    }
}

struct OneRun<'a> {
    session: &'a str,
    overrides: &'a config::Overrides,
    theme: Option<String>,
}

fn startup_provider(
    name: &str,
    user: &UserConfig,
    model: Option<&str>,
    interactive: bool,
    notes: &mut Vec<String>,
) -> Result<Option<ProviderConfig>> {
    match provider::resolve(name, &user.providers, model) {
        Ok(config) => Ok(Some(config)),
        Err(e) if interactive => {
            if !e.is::<MissingModel>() {
                notes.push(format!("{e:#}"));
            }
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn effort_override(value: Option<&str>) -> Result<Option<Option<String>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let level = value.trim().to_ascii_lowercase();
    if level == "default" {
        return Ok(Some(None));
    }
    if !provider::EFFORTS.contains(&level.as_str())
        && !provider::CLAUDE_CODE_EFFORTS.contains(&level.as_str())
    {
        bail!(
            "`{level}` is not a reasoning level; the levels are default, low, medium, high, \
             xhigh, max or ultracode"
        );
    }
    Ok(Some(Some(level)))
}

fn run_agent(
    dir: &Path,
    prompt: Option<String>,
    args: AgentArgs,
    paths: paths::Paths,
    created: Vec<String>,
    one: OneRun<'_>,
    managed: Option<manager::Launch>,
) -> Result<ExitCode> {
    let effort = effort_override(args.effort.as_deref())?;
    let user = UserConfig::load(&paths.user_config())?;
    let picked = {
        let workspace = dir
            .canonicalize()
            .map(|abs| paths::find_workspace(&abs))
            .unwrap_or_else(|_| dir.to_path_buf());
        gate_workspace_with_picker(&paths, &workspace, one.session, managed.is_none())?
    };
    let session = picked.as_deref().unwrap_or(one.session);
    let managed_store = if let Some(launch) = &managed {
        Some(store::Store::open(
            &paths.session_db(),
            launch.workspace.clone(),
        )?)
    } else {
        None
    };
    let saved_model = if let (Some(store), Some(id)) = (
        &managed_store,
        managed
            .as_ref()
            .and_then(|launch| launch.conversation.as_deref()),
    ) {
        ensure!(
            store.has_conversation(id)?,
            "no saved conversation {id} in this workspace"
        );
        store.model_of(id)?
    } else {
        None
    };
    let auth = auth::AuthStore::load(&paths.auth_store())?;
    let mut reported = provider::Reported::stored(&paths.reported_windows());
    let interactive = managed.is_some()
        || (prompt.is_none()
            && !args.json
            && io::stdin().is_terminal()
            && io::stdout().is_terminal());
    let mut notes = created;
    let provider_name = args
        .provider
        .or_else(|| saved_model.as_ref().map(|m| m.provider.clone()))
        .or_else(|| user.provider.clone());
    let model = args
        .model
        .as_deref()
        .or_else(|| saved_model.as_ref().map(|m| m.model.as_str()));
    let (mut provider, start) = match provider_name {
        None if interactive => (None, tui::Start::ChooseProvider),
        None => bail!(
            "no provider chosen: run `saddle` to pick one, or pass -p (built in: {})",
            provider::builtin_names().join(", ")
        ),
        Some(name) => match startup_provider(&name, &user, model, interactive, &mut notes)? {
            Some(config) => {
                let mut p = Provider::new(&name, config, auth.key(&name), &reported)
                    .with_stored_oauth(&paths.auth_store());
                if !interactive {
                    p.refresh_tokens()?;
                    provider::ask_endpoint(&p, &paths.reported_windows());
                    reported = provider::Reported::stored(&paths.reported_windows());
                    p = Provider::new(&name, p.config.clone(), auth.key(&name), &reported)
                        .with_stored_oauth(&paths.auth_store());
                }
                match p.missing_key() {
                    Some(_) if interactive => (Some(p), tui::Start::LogIn(name)),
                    Some(why) => bail!("{why}"),
                    None => (Some(p), tui::Start::Ready),
                }
            }
            None => (None, tui::Start::LogIn(name)),
        },
    };
    if let Some(effort) = effort
        && let Some(p) = provider.as_mut()
    {
        if let Some(level) = &effort {
            let levels = if p.config.api == provider::Api::ClaudeCode {
                provider::CLAUDE_CODE_EFFORTS
            } else {
                provider::EFFORTS
            };
            if !levels.contains(&level.as_str()) {
                bail!(
                    "`{level}` is not a reasoning level for {}; the levels are {}",
                    p.name,
                    levels.join(", ")
                );
            }
        }
        p.set_effort(effort);
    }

    let mut session = Session::open_at(
        dir,
        Some(session),
        one.overrides,
        managed.as_ref().map(|launch| launch.workspace.as_path()),
    )?;
    session.search = provider
        .as_ref()
        .and_then(provider::Provider::search_target);
    let (context, refused) = context::load(&mut session, &user.context, &paths)?;
    if !context.is_empty() {
        let names: Vec<&str> = context.iter().map(|f| f.label.as_str()).collect();
        notes.push(format!("instructions from {}", names.join(", ")));
    }
    notes.extend(refused);
    if !session.skills.is_empty() {
        let names: Vec<&str> = session.skills.iter().map(|s| s.name.as_str()).collect();
        notes.push(format!("skills: {}", names.join(", ")));
    }
    notes.extend(session.skill_notes.clone());
    notes.extend(session.plugins.report());

    let status = match user.ui.status.as_deref() {
        None => tui::status::Template::default(),
        Some(text) => match tui::status::Template::parse(text) {
            Ok(template) => template,
            Err(e) => {
                notes.push(format!("[ui] status: {e}"));
                tui::status::Template::default()
            }
        },
    };
    if managed.is_none()
        && let Err(e) = tui::theme_selected(&user)
    {
        notes.push(format!("{e:#}"));
    }
    let header = tui::Header {
        provider: provider
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_default(),
        model: provider
            .as_ref()
            .map(|p| p.config.model.clone())
            .unwrap_or_default(),
        workspace: session.setup.workspace.clone(),
        audit: session.audit.path().to_path_buf(),
        notes,
        context_window: provider
            .as_ref()
            .map_or(compact::DEFAULT_CONTEXT_WINDOW, Provider::window),
        priced: provider.as_ref().is_some_and(|p| p.price().is_some()),
        mouse: user.ui.mouse.unwrap_or(true),
        status,
        show_reasoning: user.ui.show_reasoning.unwrap_or(true),
        expand_tools: user.ui.expand_tools.unwrap_or(false),
        max_steps: args.max_steps.or(user.max_steps),
        images: user.ui.images.clone(),
        notify: user.ui.notify.unwrap_or_default(),
        math_scale: user.ui.math_scale.unwrap_or(1.0),
        theme: one.theme.clone().or_else(|| user.ui.theme.clone()),
        keys: user.keys.clone(),
    };
    let store = match managed_store {
        Some(store) => store,
        None => store::Store::open(&paths.session_db(), session.setup.workspace.clone())?,
    };
    let latest = if args.resume_latest {
        let found = store.latest()?;
        if found.is_none() {
            eprintln!("saddle: no saved session in this workspace; starting a new one");
        }
        found.map(|s| s.id)
    } else {
        None
    };
    let max_steps = header.max_steps;
    let mcp_notes = if managed.is_none() {
        start_direct_mcp(&mut session)
    } else {
        Vec::new()
    };
    let base = agent::base_prompt(&session, &context);
    let system = agent::system_prompt(&session, &context);
    let mut agent = Agent::new(
        provider,
        system,
        base,
        {
            let mut declared = tools::definitions();
            declared.extend(session.declared_tools());
            declared
        },
        max_steps,
        Some(store),
        compact::Settings::from_config(&user.compaction),
    );
    agent.set_context(context.clone());
    agent.set_goal_settings(goal::Settings::from_config(&user.goal));
    agent.set_initial_name(args.name);

    if let Some(launch) = managed {
        let saved = launch
            .conversation
            .as_deref()
            .map(|id| agent.resume(id))
            .transpose()?;
        let conversation = agent.ensure_saved()?;
        let mcp_notes = start_direct_mcp(&mut session);
        if let Some(saved) = &saved {
            saved.restore(&mut session);
            session.mcp.restore(&saved.declared);
        }
        agent.refresh_tools(session.declared_tools());
        session.conversation = Some(conversation);
        let mut header = header;
        header.notes.extend(mcp_notes);
        header
            .notes
            .push("ctrl+] returns to the session switcher without stopping work".into());
        return launch.run(agent, session, header, paths, start, saved);
    }
    if interactive {
        tui::run(
            agent,
            session,
            header,
            paths,
            start,
            tui::Startup::Standalone { resume: latest },
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    for note in &mcp_notes {
        eprintln!("saddle: an mcp server did not start — {note}");
    }
    if !args.json && io::stdin().is_terminal() {
        session.questions = Some(Box::new(output::LineQuestions));
    }
    let mut out = if args.json {
        output::Output::Json(output::Json::stdout())
    } else {
        output::Output::Human(Terminal::new())
    };
    if let Some(path) = &latest {
        let saved = agent.resume(path)?;
        saved.restore(&mut session);
        session.mcp.restore(&saved.declared);
        agent.refresh_tools(session.declared_tools());
        out.info(&format!(
            "continuing a session of {} messages, {} tokens in and {} out so far",
            saved.items.len(),
            saved.usage.input + saved.usage.cache_read + saved.usage.cache_write,
            saved.usage.output
        ));
    }
    out.opening(
        &header.provider,
        &header.model,
        &header.workspace.display().to_string(),
        &header.audit.display().to_string(),
    );
    for note in &header.notes {
        out.info(note);
    }
    let result = converse(
        &mut agent,
        &mut session,
        &mut out,
        prompt,
        header.theme.as_deref(),
    );
    let closed = session.close();
    let code = result?;
    closed?;
    Ok(code)
}

fn start_direct_mcp(session: &mut Session) -> Vec<String> {
    let mut registry = mem::take(&mut session.mcp);
    let notes = registry.start_direct(session);
    session.mcp = registry;
    notes
}

fn converse(
    agent: &mut Agent,
    session: &mut Session,
    out: &mut output::Output,
    prompt: Option<String>,
    theme: Option<&str>,
) -> Result<ExitCode> {
    if let Some(prompt) = prompt {
        let mut end = line_turn(agent, session, out, &prompt, theme)?;
        if let Some(last) = wake_turns(agent, session, out)? {
            end = last;
        }
        return Ok(match end {
            End::Answered => ExitCode::SUCCESS,
            _ => ExitCode::from(1),
        });
    }
    let (lines, input) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let stdin = io::stdin();
        loop {
            let mut line = String::new();
            match stdin.lock().read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if lines.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = lines.send(Err(error));
                    break;
                }
            }
        }
    });
    loop {
        for note in tasks::notices(session, false)? {
            out.info(&note);
        }
        for note in session.team.notices(false) {
            out.info(&note);
        }
        if let Some(note) = session.team.bus_notice(false) {
            out.info(&note);
        }
        let line = match input.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => line?,
            Err(RecvTimeoutError::Timeout) => {
                if agent.background_ready(session) {
                    cancel::reset();
                    let _sigint = cancel::SigintGuard::install();
                    if let Some(end) = agent.background_turn(session, out)? {
                        out.usage(agent.turn_usage);
                        out.turn_end(&end);
                    }
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        if matches!(text, "/exit" | "/quit") {
            break;
        }
        line_turn(agent, session, out, text, theme)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn wake_turns(
    agent: &mut Agent,
    session: &mut Session,
    out: &mut output::Output,
) -> Result<Option<End>> {
    let mut last = None;
    let _sigint = cancel::SigintGuard::install();
    loop {
        if cancel::requested() {
            return Ok(last);
        }
        while tasks::waiting(session)? || session.team.working() {
            if cancel::requested() {
                return Ok(last);
            }
            thread::sleep(Duration::from_millis(50));
        }
        if !agent.background_ready(session) {
            return Ok(last);
        }
        cancel::reset();
        let Some(end) = agent.background_turn(session, out)? else {
            return Ok(last);
        };
        out.usage(agent.turn_usage);
        out.turn_end(&end);
        last = Some(end);
    }
}

fn line_turn(
    agent: &mut Agent,
    session: &mut Session,
    out: &mut output::Output,
    text: &str,
    theme: Option<&str>,
) -> Result<End> {
    cancel::reset();
    let end = {
        let _sigint = cancel::SigintGuard::install();
        if let Some(rest) = text.strip_prefix('!') {
            let (command, share) = match rest.strip_prefix('!') {
                Some(command) => (command, false),
                None => (rest, true),
            };
            agent.shell(session, command.trim(), share, out)?
        } else if let Some(focus) = text.strip_prefix("/compact") {
            let focus = Some(focus.trim()).filter(|f| !f.is_empty());
            match agent.compact(session, compact::Reason::Manual, focus, out)? {
                agent::Compacted::Done | agent::Compacted::Nothing => End::Answered,
                agent::Compacted::Cancelled => End::Cancelled,
                agent::Compacted::Failed => End::Failed,
            }
        } else if text == "/tasks" || text.starts_with("/tasks ") {
            match tasks::human(session, text.trim_start_matches("/tasks").trim()) {
                Ok(note) => out.info(&note),
                Err(error) if error.is::<HostFailure>() => return Err(error),
                Err(error) => out.info(&format!("{error:#}")),
            }
            End::Answered
        } else if text == "/goal" || text.starts_with("/goal ") {
            let arg = text["/goal".len()..].trim();
            match agent.goal_command(session, arg) {
                Ok(note) => out.info(&note),
                Err(error) => out.info(&format!("the goal was not changed: {error:#}")),
            }
            End::Answered
        } else if text == "/profile" || text.starts_with("/profile ") {
            let arg = text.trim_start_matches("/profile").trim();
            if arg.is_empty() {
                out.info(&session::profile_report(&session.setup));
                End::Answered
            } else {
                let chosen = (arg != config::NONE_PROFILE).then_some(arg);
                match session.switch_profile(chosen) {
                    Ok(()) => {
                        agent.refresh_extensions(session, out);
                        out.info(&format!(
                            "profile: {}; the model is told on its next request",
                            session.setup.profile.as_deref().unwrap_or("none")
                        ));
                        End::Answered
                    }
                    Err(error) if error.is::<HostFailure>() => return Err(error),
                    Err(error) => {
                        out.info(&format!(
                            "the profile was not switched, so this session keeps its grants: {error:#}"
                        ));
                        End::Failed
                    }
                }
            }
        } else if text == "/reload" {
            match session.reload_policy() {
                Err(error) if !error.is::<HostFailure>() => {
                    out.info(&format!(
                        "could not reload policy/plugins; previous setup retained: {error:#}"
                    ));
                    out.turn_end(&End::Failed);
                    return Ok(End::Failed);
                }
                result => result?,
            }
            agent.refresh_extensions(session, out);
            let cfg = session.setup.context.clone();
            let paths = session.setup.paths.clone();
            let (files, refused) = context::load(session, &cfg, &paths)?;
            let added = agent.rebuild_prompt(session, files);
            agent.note_context(&cfg, &added);
            for file in &added {
                out.info(&format!("instructions reloaded: {}", file.label));
            }
            for note in refused {
                out.info(&note);
            }
            session.reload_skills()?;
            out.info(&format!(
                "skills reloaded: {}",
                skills::names(&session.skills)
            ));
            for note in &session.skill_notes {
                out.info(note);
            }
            out.info(
                "a skill or instruction file already read into this conversation is unchanged",
            );
            End::Answered
        } else if text == "/theme" || text.starts_with("/theme ") {
            theme_command(
                session,
                out,
                theme,
                text.trim_start_matches("/theme").trim(),
            )?;
            End::Answered
        } else if let Some(rest) = text.strip_prefix("/skill:") {
            let name = rest.split_whitespace().next().unwrap_or_default();
            let args = rest[name.len()..].trim();
            match session.skills.iter().find(|s| s.name == name) {
                Some(skill) => {
                    let prompt = skills::invocation(skill, args);
                    let name = skill.name.clone();
                    session.record_skill_load(&name)?;
                    let end = agent.turn(session, &prompt, out)?;
                    out.usage(agent.turn_usage);
                    end
                }
                None => {
                    out.info(&format!(
                        "no skill `{name}`; this session has {}",
                        skills::names(&session.skills)
                    ));
                    End::Answered
                }
            }
        } else {
            let end = agent.turn(session, text, out)?;
            out.usage(agent.turn_usage);
            end
        }
    };
    out.turn_end(&end);
    Ok(end)
}

fn theme_command(
    session: &Session,
    out: &mut output::Output,
    in_force: Option<&str>,
    asked: &str,
) -> Result<()> {
    let config = session.setup.paths.user_config();
    let user = UserConfig::load(&config)?;
    if asked.is_empty() {
        out.info(&format!(
            "theme: {}",
            in_force.unwrap_or_else(|| user.ui.theme.as_deref().unwrap_or("default"))
        ));
        out.info(&format!(
            "built in: {}",
            tui::theme::builtin_names().join(", ")
        ));
        if !user.themes.is_empty() {
            let defined: Vec<&str> = user.themes.keys().map(String::as_str).collect();
            out.info(&format!("defined in config.toml: {}", defined.join(", ")));
        }
        out.info(
            "`/theme <name>` switches and saves it; in the full-screen interface /theme lists them",
        );
        return Ok(());
    }
    match tui::theme::build(asked, &user.themes) {
        Ok(theme) => {
            config::edit(&config, |doc| {
                if doc.get("ui").is_none() {
                    doc.insert("ui", toml_edit::Item::Table(toml_edit::Table::new()));
                }
                doc["ui"]["theme"] = toml_edit::value(asked);
                Ok(())
            })?;
            out.info(&format!("theme: {}; saved in config.toml", theme.name));
        }
        Err(e) => out.info(&format!("{e:#}")),
    }
    Ok(())
}

fn gate_workspace(paths: &paths::Paths, workspace: &Path, id: &str) -> Result<Option<String>> {
    gate_workspace_with_picker(paths, workspace, id, true)
}

fn gate_workspace_with_picker(
    paths: &paths::Paths,
    workspace: &Path,
    id: &str,
    picker: bool,
) -> Result<Option<String>> {
    let user = UserConfig::load(&paths.user_config())?;
    if user.allow_sensitive {
        return Ok(None);
    }
    let exposed = paths::exposed(workspace, &paths::sensitive_dirs());
    if exposed.is_empty() {
        return Ok(None);
    }
    let allowance = allow::Allowance::new(&paths.state);
    if allowance.allows(id, workspace) {
        return Ok(None);
    }
    let reusable = allowance.for_workspace(workspace);
    allowance.request(id, workspace)?;
    let chosen = env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "saddle".into());
    let mut message = format!(
        "this session ({id}) would be rooted at {}\n",
        workspace.display()
    );
    for what in exposed {
        message.push_str(&format!("  in reach: {what}\n"));
    }
    message.push_str(
        "  a root cannot be narrowed from the inside, so everything beneath it is readable and\n  \
         writable by the agent and by any command it runs\n",
    );
    message.push_str("  nothing was opened.\n");
    if !reusable.is_empty() {
        let plural = if reusable.len() == 1 { "" } else { "s" };
        message.push_str(&format!(
            "  {} session id{plural} may already use this workspace; pass one with --session\n  \
             (a prefix is enough), or see `session list`:\n",
            reusable.len()
        ));
        for (n, (old, entry)) in reusable.iter().enumerate() {
            message.push_str(&format!(
                "      {}  {old}  {}\n",
                n + 1,
                allow::ago(entry.when)
            ));
        }
        message.push_str("  or allow this new session id, in your own terminal outside saddle:\n");
    } else {
        message.push_str(
            "  To allow this session id to use that workspace, run in your own terminal, outside\n  \
             saddle:\n",
        );
    }
    message.push_str(&format!(
        "      {chosen} session allow {id} --workspace {}\n",
        workspace.display()
    ));
    message.push_str(&format!(
        "  then start it again with:  {chosen} --session {id} ...\n"
    ));
    message.push_str(
        "  or set `allow-sensitive = true` in config.toml if this machine's home holds no secrets",
    );
    if picker && !reusable.is_empty() && io::stdin().is_terminal() {
        return pick_allowed(&reusable, workspace);
    }
    bail!("{message}")
}

fn pick_allowed(candidates: &[(String, allow::Entry)], workspace: &Path) -> Result<Option<String>> {
    eprintln!("saddle: pick one of these, or press enter to stop:");
    for (n, (id, entry)) in candidates.iter().enumerate() {
        eprintln!(
            "  {}  {id}  {}  {}",
            n + 1,
            allow::ago(entry.when),
            entry.workspace.display()
        );
    }
    eprint!("  number or id: ");
    let _ = io::stderr().flush();
    let mut typed = String::new();
    if io::stdin().read_line(&mut typed)? == 0 {
        bail!("not approved: no session was opened");
    }
    match allow::Allowance::resolve(&typed, candidates)? {
        Some(id) => {
            eprintln!("  using session {id}");
            let _ = workspace;
            Ok(Some(id))
        }
        None if typed.trim().is_empty() => bail!("not approved: no session was opened"),
        None => bail!("not approved: nothing matched `{}`", typed.trim()),
    }
}

fn session_cmd(cmd: SessionCmd, paths: &paths::Paths) -> Result<ExitCode> {
    let allowance = allow::Allowance::new(&paths.state);
    match cmd {
        SessionCmd::Allow { id, workspace } => {
            allow::check_id(&id)?;
            let workspace = match workspace {
                Some(p) => p,
                None => {
                    let waiting = allowance.waiting();
                    match waiting.iter().find(|(waiting, _)| *waiting == id) {
                        Some((_, entry)) => entry.workspace.clone(),
                        None => bail!(
                            "session {id} is not waiting; pass --workspace to name the workspace to \
                             allow it for"
                        ),
                    }
                }
            };
            let workspace = workspace
                .canonicalize()
                .with_context(|| format!("{}", workspace.display()))?;
            allowance.allow(&id, &workspace)?;
            println!(
                "session {id} may use {} until it ends; the allowance is removed when it does",
                workspace.display()
            );
        }
        SessionCmd::List { filter } => {
            let needle = filter.trim().to_lowercase();
            let rows: Vec<(String, allow::Entry)> = allowance
                .allowed()
                .into_iter()
                .filter(|(id, entry)| {
                    needle.is_empty()
                        || id.to_lowercase().contains(&needle)
                        || entry
                            .workspace
                            .to_string_lossy()
                            .to_lowercase()
                            .contains(&needle)
                })
                .collect();
            if rows.is_empty() {
                let hint = if needle.is_empty() {
                    "no session is allowed to use a sensitive workspace"
                } else {
                    "no allowance matches that"
                };
                println!("{hint}");
                return Ok(ExitCode::SUCCESS);
            }
            for (n, (id, entry)) in rows.iter().enumerate() {
                println!(
                    "  {}  {id}  {}  {}",
                    n + 1,
                    allow::ago(entry.when),
                    entry.workspace.display()
                );
            }
            println!(
                "  withdraw one with: saddle session revoke <number>   (or a prefix of the id)"
            );
        }
        SessionCmd::Pending => {
            let waiting = allowance.waiting();
            if waiting.is_empty() {
                println!("no session is waiting for an allowance");
            }
            for (id, entry) in waiting {
                let allowed = if allowance.allows(&id, &entry.workspace) {
                    "  (allowed)"
                } else {
                    ""
                };
                println!(
                    "{id}  {}{allowed}  {}",
                    allow::ago(entry.when),
                    entry.workspace.display()
                );
            }
        }
        SessionCmd::Revoke { id } => {
            let allowed = allowance.allowed();
            let id = match allow::Allowance::resolve(&id, &allowed)? {
                Some(id) => id,
                None => {
                    if allow::check_id(&id).is_ok() && !allowed.iter().any(|(a, _)| *a == id) {
                        bail!("no allowance for {id}; `saddle session list` shows them");
                    }
                    bail!("nothing matches `{id}`; `saddle session list` shows the allowances");
                }
            };
            let entry = allowance
                .granted(&id)
                .map(|e| e.workspace.display().to_string())
                .unwrap_or_default();
            allowance.revoke(&id);
            if entry.is_empty() {
                println!("session {id} withdrawn");
            } else {
                println!("session {id} may no longer use {entry}");
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn check(dir: &Path, overrides: &config::Overrides) -> Result<ExitCode> {
    let tmp = PrivateTmp::create(&session_id())?;
    let setup = Setup::load(dir, tmp.path(), overrides)?;
    println!("workspace  {}", setup.workspace.display());
    for what in &setup.exposed {
        println!("           in reach: {what}");
    }
    println!("roots      what read, ls, find, grep, write and edit decide over");
    for (name, path) in setup.roots.iter() {
        let note = if name.as_str() == "tmp" {
            "  (per session)"
        } else {
            ""
        };
        println!("  {:<12} {}{note}", name.as_str(), path.display());
    }
    println!(
        "grants     {} (sha256 {})",
        setup.policy_path.display(),
        &setup.global_sha256[..16]
    );
    println!(
        "profile    {}{}",
        setup
            .profile
            .as_deref()
            .unwrap_or("none ([agent] as written)"),
        match setup.profiles.is_empty() {
            true => String::new(),
            false => format!(
                "  (layered on [agent], then this workspace's file; defined: {})",
                setup.profiles.join(", ")
            ),
        }
    );
    if setup.policy_text.is_empty() {
        println!(
            "           {} has no grants for this directory: it inherits the base",
            setup.workspace_policy_path.display()
        );
    } else {
        println!(
            "           then {} (sha256 {})",
            setup.workspace_policy_path.display(),
            &setup.policy_sha256[..16]
        );
    }
    println!("standard tools explicit protected delegation; absent entries are disabled");
    for (name, scopes) in &setup.standard_tools {
        println!("  {name}: {}", diagnostics::names(scopes, "no scopes"));
    }
    if setup.standard_tools.is_empty() {
        println!("  none; see docs/plugins.md [standard-tools] migration (no native fallback)");
    }
    println!("effective");
    for line in &setup.merged {
        if line.starts_with("plugin.") {
            println!("  {line} (requested; bounded on plugin load)");
        } else {
            println!("  {line}");
        }
    }
    for (id, entry) in &setup.plugins {
        let state = if entry.enabled { "enabled" } else { "disabled" };
        println!(
            "plugin     {id} · {state} · manifest {:?} · load/status: saddle plugin list",
            entry.manifest
        );
    }
    println!("tool limits resource budgets, not grants ([tool-limits] in config.toml)");
    if let Some(limits) = json_value(&setup.tool_limits)?.as_object() {
        for (name, value) in limits {
            println!("  {name} = {value}");
        }
    }
    for line in &setup.mcp_notes {
        println!("mcp        {line}");
    }
    if !setup.tool_paths.is_empty() {
        println!(
            "tool paths  reachable by these tools, outside every root, not part of the session"
        );
        for path in &setup.tool_paths {
            println!("  {:<28} {}", path.written, path.tools.join(", "));
        }
    }
    if !setup.extras.include.is_empty() || !setup.extras.read.is_empty() {
        println!("exec reads");
        for path in setup.extras.include.iter().chain(&setup.extras.read) {
            println!("  {}", path.display());
        }
    }
    if !setup.extras.write.is_empty() {
        println!("exec writes explicit [sandbox] paths, in addition to granted roots");
        for path in &setup.extras.write {
            println!("  {}", path.display());
        }
    }
    if !setup.launch_profiles.is_empty() {
        match saddle_sandbox::launch_availability() {
            Ok(()) => println!("launch profiles (sandboxed by default)"),
            Err(why) => println!("launch profiles (sandboxed launches unavailable: {why})"),
        }
        for (name, profile) in &setup.launch_profiles {
            let access = if setup.granted_launch_profiles.contains(name) {
                "granted"
            } else {
                "not granted"
            };
            println!("  {name}: {:?} ({access})", profile.executable);
            if let Some(description) = &profile.description {
                println!("    description = {description:?}");
            }
            if profile.host_execution {
                println!("    execution = host (not sandboxed)");
            } else {
                println!("    read = {:?}", profile.read);
                println!("    write = {:?}", profile.write);
                for (label, enabled) in [
                    ("read-workspace", profile.read_workspace),
                    ("write-workspace", profile.write_workspace),
                ] {
                    if enabled {
                        println!("    {label} = true ({:?})", setup.workspace);
                    } else {
                        println!("    {label} = false");
                    }
                }
                println!("    helpers = {:?}", profile.helpers);
                println!("    net (HTTPS/443 ceiling) = {:?}", profile.net);
                println!("    ssh-hosts (SSH/22 ceiling) = {:?}", profile.ssh_hosts);
                println!(
                    "    unix-sockets (outbound stream ceiling) = {:?}",
                    profile.unix_sockets
                );
                println!(
                    "    unix-listen (socket creation directories) = {:?}",
                    profile.unix_listen
                );
                println!(
                    "    preserve-primary-gid = {}",
                    profile.preserve_primary_gid
                );
            }
            println!("    verify-sha256 = {}", profile.verify_sha256);
            if let Some(seconds) = profile.timeout_secs {
                println!("    timeout-secs = {seconds}");
            }
            if !profile.workspace_fields.is_empty() {
                println!(
                    "    workspace fields: {} ({})",
                    profile.workspace_fields.join(", "),
                    setup.workspace_policy_path.display()
                );
            }
        }
    }
    for note in &setup.notes {
        println!("note       {note}");
    }
    match saddle_sandbox::availability() {
        Ok(sandbox) => println!("exec       available ({sandbox})"),
        Err(reason) => println!("exec       unavailable: {reason}"),
    }
    let raised = resources::raise_open_files();
    match resources::open_files() {
        Ok(now) => {
            let inherited = raised.as_ref().map_or(now.soft, |(before, _)| before.soft);
            let capped = setup
                .tool_limits
                .open_files
                .min(usize::try_from(now.hard).unwrap_or(usize::MAX));
            println!(
                "open files {} of {} hard for saddle (inherited {inherited}), a command is capped at {capped} ([tool-limits] open-files)",
                now.soft, now.hard
            );
        }
        Err(reason) => println!("open files unreadable: {reason}"),
    }
    match saddle_sandbox::network_availability() {
        Ok(what) => println!("net        a command gets {what}"),
        Err(reason) => println!("net        a command has no network: {reason}"),
    }
    let user = UserConfig::load(&setup.paths.user_config())?;
    {
        let get = |k: &str| env::var(k).ok();
        let setting = &user.ui.images;
        let protocol = tui::image::detect(setting.as_deref(), &get);
        let why = match setting {
            Some(s) => format!("[ui] images = {s}"),
            None => tui::image::reason(protocol, &get),
        };
        println!("images     {protocol:?}, {why}");
    }
    {
        let (cell, answered) = tui::terminal::cell_report();
        let source = if answered {
            "the terminal's answer"
        } else {
            "assumed, the terminal did not answer"
        };
        println!("cell       {}x{} px, {source}", cell.0, cell.1);
    }
    println!(
        "math       {}x the size its fonts and the terminal's cell give",
        user.ui.math_scale.unwrap_or(1.0)
    );
    println!(
        "keys       {}",
        user.keys
            .ends()
            .unwrap_or_else(|| "tree branch ends: none bound".to_owned())
    );
    let auth = auth::AuthStore::load(&setup.paths.auth_store())?;
    let reported = provider::Reported::stored(&setup.paths.reported_windows());
    match &user.provider {
        None => println!("provider   none chosen yet; run saddle to pick one"),
        Some(name) => match provider::resolve(name, &user.providers, None) {
            Ok(config) => {
                let model = config.model.clone();
                let p = Provider::new(name, config, auth.key(name), &reported)
                    .with_stored_oauth(&setup.paths.auth_store());
                let key = match p.missing_key() {
                    Some(_) if p.config.auth == provider::Auth::Oauth => {
                        "not logged in; run `saddle login <provider>`"
                    }
                    Some(_) => "no key yet; log in with /login in the TUI",
                    None if p.config.auth == provider::Auth::Oauth => "OAuth token available",
                    None => "key available",
                };
                println!("provider   {name} · {model} · {key}");
                println!(
                    "context    {} tokens for this model, {}",
                    p.window(),
                    p.window_source()
                );
                println!("price      {}", price_line(p.price()));
                println!("cache      {}", cache_line(&p));
                if let Some(url) = &p.config.usage_url {
                    match p.usage(url) {
                        Ok(page) => {
                            let (quota, spent) = provider::quota_from_page(&page);
                            println!(
                                "usage      {}",
                                usage_line(&quota, spent, SystemTime::now())
                            );
                            if quota.is_empty() && spent.is_none() {
                                let paths = provider::page_paths(&page);
                                if !paths.is_empty() {
                                    println!("           numbers at: {}", paths.join(", "));
                                }
                            }
                        }
                        Err(e) => println!("usage      {url}: {}", models_error(&e)),
                    }
                }
            }
            Err(e) => println!("provider   {name}: {e:#}"),
        },
    }
    Ok(ExitCode::SUCCESS)
}

fn cache_line(p: &Provider) -> String {
    let config = &p.config;
    if let Some(summary) = litellm::cache_summary(config, p.underlying()) {
        return summary;
    }
    let responses = format!("{}/responses", config.base_url.trim_end_matches('/'));
    let mut said = vec![if provider::routes_cache(config) {
        "key and session headers".to_owned()
    } else {
        "nothing: this server is not OpenAI's".to_owned()
    }];
    if let Some(ttl) = provider::prompt_cache_retention(config) {
        said.push(format!("{ttl} retention"));
    }
    if provider::websocket_url(config, &responses).is_some() {
        said.push("websocket with deltas".to_owned());
    }
    if let Some(originator) = provider::codex_originator(config) {
        said.push(format!("originator {originator}"));
    }
    said.join("; ")
}

fn price_line(price: Option<provider::Price>) -> String {
    let Some(price) = price else {
        return "not stated; set [providers.<name>.pricing] to show a cost".into();
    };
    let per_million = |p: f64| format!("${:.2}", p * 1_000_000.0);
    let mut parts = vec![
        format!("{} in", per_million(price.input)),
        format!("{} out", per_million(price.output)),
    ];
    if let Some(read) = price.cache_read {
        parts.push(format!("{} cache read", per_million(read)));
    }
    if let Some(write) = price.cache_write {
        parts.push(format!("{} cache write", per_million(write)));
    }
    format!("{} per million tokens", parts.join(", "))
}

fn models_error(e: &provider::ModelsError) -> String {
    match e {
        provider::ModelsError::Rejected(why) => format!("the key was refused: {why}"),
        provider::ModelsError::Failed(why) => why.clone(),
    }
}

fn usage_line(quota: &provider::Quota, spent: Option<f64>, now: SystemTime) -> String {
    let mut parts = Vec::new();
    for window in &quota.windows {
        let mut text = format!("{} {:.0}% left", window.label, window.percent);
        if let Some(reset) = &window.reset {
            text.push_str(&format!(
                "; resets {} (in {})",
                reset,
                provider::reset_left(reset, now)
            ));
        }
        parts.push(text);
    }
    if let Some(tokens) = quota.tokens {
        parts.push(match quota.tokens_limit {
            Some(limit) => format!("{tokens} of {limit} tokens left"),
            None => format!("{tokens} tokens left"),
        });
    }
    if let Some(requests) = quota.requests {
        parts.push(match quota.requests_limit {
            Some(limit) => format!("{requests} of {limit} requests left"),
            None => format!("{requests} requests left"),
        });
    }
    if let Some(percent) = quota.percent {
        parts.push(format!("{percent:.0}% of the plan left"));
    }
    if let Some(credits) = quota.credits {
        parts.push(format!("{credits:.2} credits left"));
    }
    if let Some(spent) = spent {
        parts.push(format!("{spent:.4} spent"));
    }
    if let Some(reset) = &quota.reset {
        let left = provider::reset_left(reset, now);
        parts.push(if left == "now" {
            "resets now".to_owned()
        } else {
            format!("resets in {left}")
        });
    }
    if parts.is_empty() {
        "the response states no figure saddle recognises".into()
    } else {
        parts.join(", ")
    }
}

fn decide(
    paths: &paths::Paths,
    backend: Option<DecisionBackend>,
    list_models: bool,
) -> Result<ExitCode> {
    let user = UserConfig::load(&paths.user_config())?;
    let backend = backend.unwrap_or(user.decisions.provider);
    if list_models && backend != DecisionBackend::Typesafe {
        bail!("decision model listing is available with --provider typesafe");
    }
    let auth = auth::AuthStore::load(&paths.auth_store())?;
    let target = decisions::resolve(
        &user.decisions,
        backend,
        &user.providers,
        auth.key(backend.auth_id()),
    )?;
    let result = if list_models {
        decisions::list_models(&target)?
    } else {
        let bytes = read_decision_input()?;
        let request = decisions::request(&bytes, &target)?;
        decisions::create(&target, &request)?
    };
    let mut out = io::stdout().lock();
    write_json(&mut out, &result)?;
    writeln!(out)?;
    Ok(ExitCode::SUCCESS)
}

fn read_decision_input() -> Result<Vec<u8>> {
    const MAX_REQUEST: u64 = 64 * 1024 * 1024;
    if stdin().is_terminal() {
        bail!(
            "pass a Decisions API request as JSON on stdin, e.g. `saddle decide < decision.json`"
        );
    }
    let mut bytes = Vec::new();
    stdin()
        .lock()
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut bytes)
        .context("reading the decision request from stdin")?;
    if bytes.len() as u64 > MAX_REQUEST {
        bail!("decision request exceeds 64 MiB");
    }
    Ok(bytes)
}

fn login(provider_name: &str, paths: &paths::Paths) -> Result<ExitCode> {
    if provider_name == provider::CLAUDE_CODE {
        println!("{}", provider::CLAUDE_CODE_AUTH);
        return Ok(ExitCode::SUCCESS);
    }
    if provider_name == DecisionBackend::Typesafe.name() {
        let path = paths.auth_store();
        let mut store = auth::AuthStore::load(&path)?;
        save_api_key(
            provider_name,
            TYPESAFE_AUTH_ID,
            Some(TYPESAFE_KEY_ENV),
            &path,
            &mut store,
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    let user = config::UserConfig::load(&paths.user_config())?;
    let config = provider::endpoint(provider_name, &user.providers)?;
    let store_path = paths.auth_store();
    let mut store = auth::AuthStore::load(&store_path)?;
    match config.auth {
        provider::Auth::Oauth => {
            let flow = config.oauth.clone().with_context(|| {
                format!("`{provider_name}` says it authenticates with OAuth but names no endpoints")
            })?;
            let mut tell = |line: &str| eprintln!("saddle: {line}");
            let mut pause = |seconds: u64| thread::sleep(Duration::from_secs(seconds));
            let mut ask = |prompt: &str| -> Result<String> {
                eprint!("saddle: {prompt}");
                let _ = io::stderr().flush();
                let mut line = String::new();
                stdin().read_line(&mut line).context("reading from stdin")?;
                Ok(line.trim().to_owned())
            };
            let tokens = provider::oauth::login(&flow, "saddle", &mut tell, &mut ask, &mut pause)?;
            store.set_oauth(provider_name, tokens);
            store.save(&store_path)?;
            println!("{provider_name}: logged in (OAuth)");
        }
        provider::Auth::ApiKey => {
            save_api_key(
                provider_name,
                provider_name,
                config.api_key_env.as_deref(),
                &store_path,
                &mut store,
            )?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn save_api_key(
    provider_name: &str,
    auth_id: &str,
    var: Option<&str>,
    path: &Path,
    store: &mut auth::AuthStore,
) -> Result<()> {
    match var {
        Some(var) => {
            eprintln!("saddle: paste the API key for {provider_name} ({var}), or set {var}")
        }
        None => eprintln!("saddle: paste the API key for {provider_name}"),
    }
    let mut key = String::new();
    stdin()
        .read_line(&mut key)
        .context("reading the key from stdin")?;
    let key = key.trim().to_owned();
    if key.is_empty() {
        bail!("no key entered");
    }
    store.set(auth_id, key);
    store.save(path)?;
    println!("{provider_name}: key saved");
    Ok(())
}

fn logout(provider_name: &str, paths: &paths::Paths) -> Result<ExitCode> {
    let store_path = paths.auth_store();
    let mut store = auth::AuthStore::load(&store_path)?;
    let auth_id = if provider_name == DecisionBackend::Typesafe.name() {
        TYPESAFE_AUTH_ID
    } else {
        provider_name
    };
    if !store.remove(auth_id) {
        bail!("{provider_name} has no stored credential");
    }
    store.save(&store_path)?;
    println!("{provider_name}: logged out");
    Ok(ExitCode::SUCCESS)
}

fn mcp_cmd(
    cmd: McpCmd,
    dir: &Path,
    session: &str,
    paths: &paths::Paths,
    overrides: &config::Overrides,
) -> Result<ExitCode> {
    match cmd {
        McpCmd::List => mcp_list(dir, session, paths, overrides),
        McpCmd::Serve { tools } => {
            let workspace = paths::find_workspace(&dir.canonicalize()?);
            let picked = gate_workspace(paths, &workspace, session)?;
            let mut session =
                Session::open_with(dir, Some(picked.as_deref().unwrap_or(session)), overrides)?;
            let result =
                mcp::server::serve(&mut session, &tools, stdin().lock(), io::stdout().lock());
            session.close()?;
            result?;
            Ok(ExitCode::SUCCESS)
        }
        McpCmd::Auth { server } => mcp_auth(dir, session, paths, overrides, &server),
        McpCmd::Logout { server } => mcp_logout(paths, &server),
        McpCmd::Call {
            server,
            tool,
            input,
        } => mcp_call(dir, session, paths, overrides, &server, &tool, &input),
    }
}

fn mcp_logout(paths: &paths::Paths, server: &str) -> Result<ExitCode> {
    let store_path = paths.auth_store();
    let mut store = auth::AuthStore::load(&store_path)?;
    let key = format!("mcp:{server}");
    if !store.remove(&key) {
        println!("{server}: no stored token, so there is nothing to forget");
        return Ok(ExitCode::SUCCESS);
    }
    store.save(&store_path)?;
    println!("{server}: signed out");
    Ok(ExitCode::SUCCESS)
}

fn mcp_auth(
    dir: &Path,
    session: &str,
    paths: &paths::Paths,
    overrides: &config::Overrides,
    server: &str,
) -> Result<ExitCode> {
    let workspace = dir
        .canonicalize()
        .map(|abs| paths::find_workspace(&abs))
        .unwrap_or_else(|_| dir.to_path_buf());
    let picked = gate_workspace(paths, &workspace, session)?;
    let id = picked.as_deref().unwrap_or(session);
    let mut session = Session::open_with(dir, Some(id), overrides)?;
    let entry = match session.setup.mcp_servers.get(server) {
        Some(entry) => entry.clone(),
        None => {
            session.close()?;
            bail!("`{server}` has no [mcp.{server}] table in config.toml or this workspace's file");
        }
    };
    let url = match entry.transport()? {
        Transport::Http { url } => url.to_owned(),
        Transport::Stdio { .. } | Transport::Launch { .. } => {
            session.close()?;
            bail!("`{server}` is a stdio server: it needs no sign-in");
        }
    };
    let reach = session
        .engine
        .policy()
        .grants(&Principal::Agent)
        .map(|g| g.net.clone())
        .unwrap_or_default();
    let store_path = session.setup.paths.auth_store();
    let timeout = entry.timeout();
    let mut flow = mcp::oauth::Flow {
        session: &mut session,
        reach,
        label: format!("oauth:{server}"),
        timeout,
    };
    let out = mcp::oauth::sign_in(&mut flow, server, &url, &store_path);
    let code = match out {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            println!("{server}  failed: {e:#}");
            ExitCode::FAILURE
        }
    };
    session.close()?;
    Ok(code)
}

fn mcp_call(
    dir: &Path,
    session: &str,
    paths: &paths::Paths,
    overrides: &config::Overrides,
    server: &str,
    tool: &str,
    input: &str,
) -> Result<ExitCode> {
    let arguments: serde_json::Value =
        serde_json::from_str(input).with_context(|| format!("`{input}` is not a JSON object"))?;
    if !arguments.is_object() {
        bail!("the arguments must be one JSON object, as the model would send them");
    }
    let workspace = dir
        .canonicalize()
        .map(|abs| paths::find_workspace(&abs))
        .unwrap_or_else(|_| dir.to_path_buf());
    let picked = gate_workspace(paths, &workspace, session)?;
    let id = picked.as_deref().unwrap_or(session);
    let mut session = Session::open_with(dir, Some(id), overrides)?;
    let agent = session
        .engine
        .policy()
        .grants(&Principal::Agent)
        .cloned()
        .context("the policy gives the agent no grants")?;
    if !agent.mcp.iter().any(|m| m.server == server) {
        session.close()?;
        bail!(
            "`{server}` is not granted: add `mcp = [{{ server = \"{server}\", … }}]` to the policy"
        );
    }
    if !session.setup.mcp_servers.contains_key(server) {
        session.close()?;
        bail!("`{server}` has no [mcp.{server}] table in config.toml or this workspace's file");
    }
    let mut registry =
        mcp::registry::Registry::new(agent.mcp.clone(), session.setup.mcp_servers.clone());
    let key = format!("mcp__{server}__{tool}");
    let out = match timeout::parse(&arguments) {
        Err(why) => {
            mcp::registry::record_call(
                &mut session,
                server,
                tool,
                &mcp::registry::arguments_record(&arguments),
                None,
                &why,
            )?;
            Ok(ToolOutput::err(why))
        }
        Ok(deadline) => timeout::using(deadline, || {
            registry.start(server, &mut session).and_then(|()| {
                registry.declare_server(server);
                registry.call(&key, &arguments, &mut session)
            })
        }),
    };
    let code = match &out {
        Ok(out) if out.ok => {
            println!("{}", out.content);
            ExitCode::SUCCESS
        }
        Ok(out) => {
            println!("{}", out.content);
            ExitCode::FAILURE
        }
        Err(e) => {
            println!("{server}  failed: {e:#}");
            ExitCode::FAILURE
        }
    };
    session.close()?;
    Ok(code)
}

fn mcp_list(
    dir: &Path,
    session: &str,
    paths: &paths::Paths,
    overrides: &config::Overrides,
) -> Result<ExitCode> {
    let workspace = dir
        .canonicalize()
        .map(|abs| paths::find_workspace(&abs))
        .unwrap_or_else(|_| dir.to_path_buf());
    let picked = gate_workspace(paths, &workspace, session)?;
    let id = picked.as_deref().unwrap_or(session);
    let mut session = Session::open_with(dir, Some(id), overrides)?;
    let Some(agent) = session.engine.policy().grants(&Principal::Agent).cloned() else {
        session.close()?;
        bail!("the policy gives the agent no grants");
    };
    if agent.mcp.is_empty() {
        println!("no mcp server is granted: add `mcp = [...]` to the agent's grants");
        session.close()?;
        return Ok(ExitCode::SUCCESS);
    }
    let helper = env::current_exe().context("locating the saddle binary")?;
    let mut failed = false;
    for grant in &agent.mcp {
        let Some(entry) = session.setup.mcp_servers.get(&grant.server).cloned() else {
            println!(
                "{}  granted, but no [mcp.{}] table in config.toml or this workspace's file",
                grant.server, grant.server
            );
            failed = true;
            continue;
        };
        if let Err(e) = entry.transport() {
            println!("{}  {e:#}", grant.server);
            failed = true;
            continue;
        }
        let one = OneServer { helper: &helper };
        match one.list(&mut session, grant, &entry) {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
            }
            Err(e) => {
                println!("{}  failed: {e:#}", grant.server);
                failed = true;
            }
        }
    }
    session.close()?;
    Ok(if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

struct OneServer<'a> {
    helper: &'a Path,
}

struct Stdio {
    client: Box<Client>,
    bridge: Option<Bridge>,
    ceiling: Option<NamedCeiling>,
    dir: Option<TempDir>,
}

enum Opened {
    Stdio(Box<Stdio>),
    Http(Box<mcp::http::Client>),
}

impl OneServer<'_> {
    fn open(&self, session: &mut Session, grant: &McpGrant, entry: &McpEntry) -> Result<Opened> {
        match entry.transport()? {
            Transport::Stdio { .. } | Transport::Launch { .. } => {
                let prepared = mcp::lower::prepare(session, grant, entry)?;
                Ok(Opened::Stdio(Box::new(Stdio {
                    client: Box::new(Client::start(
                        &grant.server,
                        self.helper,
                        &prepared.spec,
                        entry.timeout(),
                        mcp::host::roots(session),
                    )?),
                    bridge: prepared.bridge,
                    ceiling: prepared.ceiling,
                    dir: prepared.dir,
                })))
            }
            Transport::Http { url } => {
                let reach = mcp::lower::net_reach(session, grant)?;
                Ok(Opened::Http(Box::new(mcp::http::Client::start(
                    &grant.server,
                    url,
                    reach,
                    entry.timeout(),
                )?)))
            }
        }
    }

    fn list(
        &self,
        session: &mut Session,
        grant: &McpGrant,
        entry: &McpEntry,
    ) -> Result<Vec<String>> {
        let mut denials: Vec<String> = Vec::new();
        let tools = match self.open(session, grant, entry)? {
            Opened::Stdio(stdio) => {
                let Stdio {
                    mut client,
                    mut bridge,
                    ceiling,
                    dir: _dir,
                } = *stdio;
                let call = format!("mcp-{}", grant.server);
                let mut service = || {
                    if let Some(bridge) = bridge.as_mut()
                        && let Ok(more) = bridge.service_bounded(
                            session,
                            &Principal::Agent,
                            Some(&call),
                            ceiling.as_ref().map(NamedCeiling::as_ref),
                        )
                    {
                        denials.extend(more);
                    }
                };
                client.initialize(&mut service)?;
                let tools = client.tools(&mut service)?;
                drop(client);
                tools
            }
            Opened::Http(mut client) => {
                client.initialize(session)?;
                client.tools(session)?
            }
        };
        let launched = match (entry.transport(), &entry.launch) {
            (Ok(Transport::Launch { profile, .. }), Some(_)) => {
                let profile = profile.trim();
                match session.setup.launch_profiles.get(profile) {
                    Some(resolved) if resolved.host_execution => {
                        format!("  profile {profile} (host)")
                    }
                    Some(_) => format!("  profile {profile} (sandbox)"),
                    None => format!("  profile {profile} (undefined)"),
                }
            }
            _ => String::new(),
        };
        let mut out = vec![format!(
            "{}  {} tool(s)  {}{launched}",
            grant.server,
            tools.len(),
            exposure(entry)
        )];
        for tool in tools {
            let access = if grant.allows(&tool.name) {
                "granted"
            } else {
                "not granted"
            };
            out.push(format!(
                "  {:<28} {access:<12} {}",
                tool.name,
                mcp::first_line(&tool.description)
            ));
        }
        for denial in denials {
            out.push(format!("  denied  {denial}"));
        }
        Ok(out)
    }
}

fn exposure(entry: &McpEntry) -> &'static str {
    match entry.exposure() {
        Exposure::Deferred => "deferred",
        Exposure::Direct => "direct",
        Exposure::Hidden => "hidden",
    }
}

fn plugin_cmd(
    cmd: PluginCmd,
    dir: &Path,
    id: &str,
    paths: &paths::Paths,
    overrides: &config::Overrides,
) -> Result<ExitCode> {
    if let PluginCmd::Install { manifest } = cmd {
        println!("{}", plugins::install(&manifest, paths)?);
        return Ok(ExitCode::SUCCESS);
    }
    let workspace = dir
        .canonicalize()
        .map(|abs| paths::find_workspace(&abs))
        .unwrap_or_else(|_| dir.to_path_buf());
    let picked = gate_workspace(paths, &workspace, id)?;
    let mut session = Session::open_with(dir, Some(picked.as_deref().unwrap_or(id)), overrides)?;
    let result = match cmd {
        PluginCmd::List => {
            let rows = session.plugins.report();
            if rows.is_empty() {
                println!("no plugins configured or granted");
            }
            for row in rows {
                println!("{row}");
            }
            Ok(ExitCode::SUCCESS)
        }
        PluginCmd::Call { id, input } => {
            let input = serde_json::from_str(&input).context("plugin input is not JSON")?;
            let name = session
                .plugins
                .tool(&id)
                .unwrap_or_else(|| format!("plugin__{id}__unavailable"));
            let output = tools::call(&mut session, &name, &input)?;
            if output.ok {
                println!("{}", output.content);
            } else {
                eprintln!("{}", output.content);
            }
            Ok(if output.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        PluginCmd::Install { .. } => unreachable!("handled above"),
    };
    session.close()?;
    result
}

fn tool(
    dir: &Path,
    name: &str,
    input: &str,
    session: &str,
    paths: &paths::Paths,
    overrides: &config::Overrides,
) -> Result<ExitCode> {
    if !tools::NAMES.contains(&name) && !name.starts_with(plugins::PREFIX) {
        bail!("unknown tool `{name}` (known: {})", tools::NAMES.join(", "));
    }
    let input: serde_json::Value = serde_json::from_str(input).context("tool input is not JSON")?;
    let workspace = dir
        .canonicalize()
        .map(|abs| paths::find_workspace(&abs))
        .unwrap_or_else(|_| dir.to_path_buf());
    let picked = gate_workspace(paths, &workspace, session)?;
    let session = picked.as_deref().unwrap_or(session);
    let mut session = Session::open_with(dir, Some(session), overrides)?;
    for note in &session.skill_notes {
        eprintln!("saddle: {note}");
    }
    let log = session.audit.path().to_path_buf();
    let result = tools::call(&mut session, name, &input);
    session.close()?;
    let out = result?;
    if out.ok {
        println!(
            "{}",
            if tools::NAMES.contains(&name) {
                out.visible_content()
            } else {
                &out.content
            }
        );
    } else {
        eprintln!(
            "{}",
            if tools::NAMES.contains(&name) {
                out.visible_content()
            } else {
                &out.content
            }
        );
    }
    eprintln!("audit: {}", log.display());
    Ok(if out.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn verify(log: &Path) -> Result<ExitCode> {
    let v = audit::verify(log).with_context(|| format!("{}", log.display()))?;
    println!("{} records, chain intact, head {}", v.records, v.head);
    let paths = paths::Paths::from_env()?;
    let index = fs::read_to_string(paths.sessions_index()).unwrap_or_default();
    let canonical = log.canonicalize()?;
    let recorded = index
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|e| {
            e["log"]
                .as_str()
                .map(PathBuf::from)
                .and_then(|p| p.canonicalize().ok())
                .as_ref()
                == Some(&canonical)
        });
    match recorded {
        Some(e) if e["head"] == v.head.as_str() => println!("head matches sessions.jsonl"),
        Some(e) => {
            println!(
                "head differs from sessions.jsonl ({}); the log was truncated or rewritten",
                e["head"]
            );
            return Ok(ExitCode::from(1));
        }
        None => println!("chain intact, but no entry in sessions.jsonl names this log"),
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn per_run_effort_parses_known_levels_and_default() {
        assert_eq!(effort_override(None).unwrap(), None);
        assert_eq!(effort_override(Some("default")).unwrap(), Some(None));
        assert_eq!(
            effort_override(Some(" HIGH ")).unwrap(),
            Some(Some("high".to_owned()))
        );
        assert_eq!(
            effort_override(Some("xhigh")).unwrap(),
            Some(Some("xhigh".to_owned()))
        );
        assert_eq!(
            effort_override(Some("ultracode")).unwrap(),
            Some(Some("ultracode".to_owned()))
        );
        let error = effort_override(Some("bogus")).unwrap_err().to_string();
        assert!(error.contains("not a reasoning level"), "{error}");
    }

    #[test]
    fn interactive_start_opens_model_selection_without_an_error_note() {
        let user = UserConfig::default();
        let mut notes = vec![];
        let name = "openai-chatgpt";

        assert!(
            startup_provider(name, &user, None, true, &mut notes)
                .unwrap()
                .is_none()
        );
        assert!(notes.is_empty());
        assert!(
            startup_provider(name, &user, None, false, &mut notes)
                .unwrap_err()
                .is::<MissingModel>()
        );
        assert_eq!(
            startup_provider(name, &user, Some("saved-model"), true, &mut notes)
                .unwrap()
                .unwrap()
                .model,
            "saved-model"
        );

        assert!(
            startup_provider("unknown-provider", &user, None, true, &mut notes)
                .unwrap()
                .is_none()
        );
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("unknown-provider"));
    }

    #[test]
    fn the_usage_line_says_what_is_left_and_when_it_refills() {
        let page: serde_json::Value = serde_json::from_str(
            r#"{"subscription":{"limit":500,"requests":0,
                    "renewsAt":"2026-11-12T13:18:26.671Z"},
                "search":{"hourly":{"limit":250,"requests":0}},
                "planWeeklyLimit":{"nextRegenAt":"2026-11-12T08:26:09.000Z",
                    "percentRemaining":94.43746622040817,"nextRegenPercent":2}}"#,
        )
        .unwrap();
        let (quota, spent) = provider::quota_from_page(&page);
        let regen = humantime::parse_rfc3339("2026-11-12T08:26:09.000Z").unwrap();
        let now = regen - Duration::from_secs(3600);
        assert_eq!(
            usage_line(&quota, spent, now),
            "94% of the plan left, resets in 1h"
        );
        assert_eq!(
            usage_line(&provider::Quota::default(), None, now),
            "the response states no figure saddle recognises"
        );
    }
}
