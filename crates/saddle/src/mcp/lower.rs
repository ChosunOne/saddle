use anyhow::{Context, Result, anyhow, bail};
use saddle_cap::narrow::narrow;
use saddle_cap::policy::{Grants, McpGrant, NetGrant};
use saddle_cap::sandbox::{ExecRequest, SandboxSpec, lower_exec};
use saddle_cap::{Location, Principal, RelPath, RootName, Scope};
use saddle_limits::open_files as command_open_files;
use saddle_policy::{Kind, Request};
use serde_json::json;
use tempfile::TempDir;

use crate::execution::named_spec;
use crate::mcp::{McpEntry, Transport};
use crate::net::bridge::{Bridge, NamedCeiling};
use crate::provider::CLAUDE_CODE;
use crate::session::Session;

pub struct Prepared {
    pub spec: SandboxSpec,
    pub bridge: Option<Bridge>,
    pub ceiling: Option<NamedCeiling>,
    pub dir: Option<TempDir>,
}

pub fn prepare(session: &mut Session, grant: &McpGrant, entry: &McpEntry) -> Result<Prepared> {
    match entry.transport()? {
        Transport::Stdio { command, args } => {
            let mut spec = spec(session, grant, entry, command, args, &session.host_env)?;
            let bridge = session
                .roots()
                .get(&RootName::tmp())
                .and_then(|dir| Bridge::start(dir, session.net_in_flight.clone()).ok());
            if let Some(bridge) = &bridge {
                spec.net = Some(bridge.spec());
            }
            Ok(Prepared {
                spec,
                bridge,
                ceiling: None,
                dir: None,
            })
        }
        Transport::Launch { profile, args } => launched(session, grant, entry, profile, args),
        Transport::Http { .. } => bail!(
            "`{}` is reached over HTTP, so it has no child process to start",
            grant.server
        ),
    }
}

fn launched(
    session: &mut Session,
    grant: &McpGrant,
    entry: &McpEntry,
    profile: &str,
    args: &[String],
) -> Result<Prepared> {
    let profile = profile.trim();
    if profile == CLAUDE_CODE {
        bail!("the `{CLAUDE_CODE}` launch profile is reserved for provider turns");
    }
    let who = Principal::Agent;
    let call = format!("mcp-{}", grant.server);
    if grant.launch.as_deref() != Some(profile) {
        let why = format!(
            "`{}` is declared to run under launch profile {profile:?}, which its mcp grant does \
             not name",
            grant.server
        );
        session.audit.event(
            Kind::Decision,
            Some(&who),
            Some(Scope::Mcp),
            Some(false),
            json!({
                "call_id": call,
                "operation": "mcp-launch",
                "profile": profile,
                "server": grant.server,
                "via": "mcp",
            }),
            &why,
        )?;
        bail!("denied: {why}");
    }
    let request = Request::RunBinary { profile };
    let decision = session.engine.decide(&who, &request);
    let execution = match session.setup.launch_profiles.get(profile) {
        Some(profile) if profile.host_execution => "host",
        Some(_) => "sandbox",
        None => "undefined",
    };
    session.audit.decision_for_call_details(
        &who,
        &request,
        &decision,
        &call,
        json!({
            "call_id": call,
            "operation": "run-binary",
            "profile": profile,
            "execution": execution,
            "via": "mcp",
            "server": grant.server,
        }),
    )?;
    if !decision.allow {
        bail!("denied: {}", decision.explanation);
    }
    let argv: Vec<String> = args.to_vec();
    let prepared = named_spec(session, &who, profile, argv, true)?
        .map_err(|why| anyhow!("{why}"))
        .with_context(|| {
            format!(
                "starting the `{}` server under profile `{profile}`",
                grant.server
            )
        })?;
    let mut spec = prepared.spec;
    for (name, value) in &entry.env {
        spec.env.push((name.clone(), value.clone()));
    }
    spec.env.sort();
    Ok(Prepared {
        spec,
        bridge: prepared.bridge,
        ceiling: prepared.ceiling,
        dir: Some(prepared.dir),
    })
}

fn spec(
    session: &Session,
    grant: &McpGrant,
    entry: &McpEntry,
    command: &str,
    args: &[String],
    host_env: &[(String, String)],
) -> Result<SandboxSpec> {
    let narrowed = narrowed(session, grant)?;
    let mut argv = vec![command.to_owned()];
    argv.extend(args.iter().cloned());
    let cwd = Location::new(RootName::workspace(), RelPath::new("")?);
    let mut lowered = lower_exec(
        &narrowed,
        session.roots(),
        &session.setup.extras,
        ExecRequest {
            argv,
            cwd: &cwd,
            host_env,
        },
    )
    .map_err(|e| anyhow!("{e}"))?;
    lowered.spec.open_files = Some(command_open_files() as u64);
    if let Transport::Stdio { .. } = entry.transport()? {
        for (name, value) in &entry.env {
            lowered.spec.env.push((name.clone(), value.clone()));
        }
        lowered.spec.env.sort();
    }
    Ok(lowered.spec)
}

pub fn narrowed(session: &Session, grant: &McpGrant) -> Result<Grants> {
    let agent = session
        .engine
        .policy()
        .grants(&Principal::Agent)
        .context("the policy gives the agent no grants")?;
    narrow(agent, &grant.reach, grant.rule.as_str()).map_err(|e| anyhow!("{e}"))
}

pub fn net_reach(session: &Session, grant: &McpGrant) -> Result<Vec<NetGrant>> {
    Ok(narrowed(session, grant)?.net)
}
