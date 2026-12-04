use crate::mcp::Exposure;
use crate::mcp::Transport;
use crate::mcp::host;
use crate::mcp::http::Client as HttpClient;
use crate::mcp::http::Outcome;
use crate::mcp::lower;
use saddle_cap::Principal;
use saddle_policy::audit;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::path::PathBuf;
use tempfile::TempDir;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::mcp::protocol::Tool;
use crate::mcp::stdio::Client;
use crate::mcp::{McpEntry, first_line};
use crate::net::bridge::{Bridge, NamedCeiling};
use crate::provider::ToolDef;
use crate::session::Session;
use crate::tools::{ToolOutput, timeout};

pub fn arguments_record(input: &Value) -> Value {
    let text = input.to_string();
    json!({
        "bytes": text.len(),
        "sha256": audit::sha256_hex(text.as_bytes()),
    })
}

pub fn record_call(
    session: &mut Session,
    server: &str,
    tool: &str,
    arguments: &Value,
    allow: Option<bool>,
    explanation: &str,
) -> Result<()> {
    let args = json!({
        "via": "mcp",
        "server": server,
        "tool": tool,
        "arguments": arguments,
    });
    session
        .audit
        .event(
            saddle_policy::Kind::Decision,
            Some(&saddle_cap::Principal::Agent),
            Some(saddle_cap::Scope::Mcp),
            allow,
            args,
            explanation,
        )
        .context("writing the audit log")?;
    Ok(())
}

pub const PREFIX: &str = "mcp__";

const MATCHES: usize = 8;

fn parse(key: &str) -> Option<(&str, &str)> {
    let (server, tool) = key.strip_prefix(PREFIX)?.split_once("__")?;
    (!server.is_empty() && !tool.is_empty()).then_some((server, tool))
}

fn describe_transport(entry: Option<&McpEntry>) -> String {
    match entry.map(McpEntry::transport) {
        Some(Ok(Transport::Stdio { command, .. })) => format!("stdio {command}"),
        Some(Ok(Transport::Launch { profile, .. })) => format!("profile {}", profile.trim()),
        Some(Ok(Transport::Http { url })) => format!("http {url}"),
        Some(Err(_)) | None => "no transport".to_owned(),
    }
}

pub enum Connection {
    Stdio(Client),
    Http(HttpClient),
}

pub struct Running {
    conn: Connection,
    bridge: Option<Bridge>,
    ceiling: Option<NamedCeiling>,
    _dir: Option<TempDir>,
}

#[derive(Default)]
pub struct Registry {
    grants: Vec<saddle_cap::McpGrant>,
    entries: BTreeMap<String, McpEntry>,
    catalogue: BTreeMap<String, (String, Tool)>,
    loaded: BTreeSet<String>,
    servers: BTreeMap<String, Running>,
    suspended: BTreeSet<String>,
    failures: BTreeMap<String, String>,
    helper: Option<PathBuf>,
}

impl Registry {
    pub fn new(grants: Vec<saddle_cap::McpGrant>, entries: BTreeMap<String, McpEntry>) -> Self {
        Self {
            grants,
            entries,
            helper: env::current_exe().ok(),
            ..Self::default()
        }
    }

    pub fn name(server: &str, tool: &str) -> String {
        format!("{PREFIX}{server}__{tool}")
    }

    pub fn discover(&mut self, session: &mut Session) -> Vec<String> {
        let mut notes = Vec::new();
        let pending: Vec<String> = self
            .grants
            .iter()
            .map(|g| g.server.clone())
            .filter(|name| !self.servers.contains_key(name) && !self.failures.contains_key(name))
            .filter(|name| !self.is_off(name))
            .collect();
        for name in pending.into_iter() {
            if timeout::expired() {
                break;
            }
            if let Err(e) = self.connect(&name, session) {
                let why = format!("{e:#}");
                notes.push(format!("{name}: {why}"));
                self.failures.insert(name, why);
            }
        }
        let running: Vec<String> = self.servers.keys().cloned().collect();
        for name in running {
            if timeout::expired() {
                break;
            }
            if let Err(e) = self.refresh(&name, session) {
                notes.push(format!("{name}: {e:#}"));
            }
        }
        notes
    }

    fn refresh(&mut self, server: &str, session: &mut Session) -> Result<()> {
        let Some(Running {
            conn,
            bridge,
            ceiling,
            ..
        }) = self.servers.get_mut(server)
        else {
            return Ok(());
        };
        let tools = match conn {
            Connection::Stdio(client) => {
                if !client.stale() {
                    return Ok(());
                }
                let call = format!("mcp-{server}");
                let mut service = || {
                    if let Some(bridge) = bridge.as_mut() {
                        let _ = bridge.service_bounded(
                            session,
                            &Principal::Agent,
                            Some(&call),
                            ceiling.as_ref().map(NamedCeiling::as_ref),
                        );
                    }
                };
                let tools = client.tools(&mut service)?;
                client.refreshed();
                tools
            }
            Connection::Http(_) => return Ok(()),
        };
        self.catalogue.retain(|_, (owner, _)| owner != server);
        self.record(server, tools);
        Ok(())
    }

    fn connect(&mut self, server: &str, session: &mut Session) -> Result<()> {
        let grant = self
            .grants
            .iter()
            .find(|g| g.server == server)
            .cloned()
            .ok_or_else(|| anyhow!("`{server}` is not granted"))?;
        let entry = self.entries.get(server).cloned().ok_or_else(|| {
            anyhow!(
                "`{server}` has no [mcp.{server}] table in config.toml or this workspace's file"
            )
        })?;
        match entry.transport()? {
            Transport::Stdio { .. } | Transport::Launch { .. } => {
                let helper = self.helper.clone().context("locating the saddle binary")?;
                let prepared = lower::prepare(session, &grant, &entry)?;
                let mut bridge = prepared.bridge;
                let ceiling = prepared.ceiling;
                let roots = host::roots(session);
                let call = format!("mcp-{server}");
                let mut client =
                    Client::start(server, &helper, &prepared.spec, entry.timeout(), roots)?;
                let tools = {
                    let mut service = || {
                        if let Some(bridge) = bridge.as_mut() {
                            let _ = bridge.service_bounded(
                                session,
                                &Principal::Agent,
                                Some(&call),
                                ceiling.as_ref().map(NamedCeiling::as_ref),
                            );
                        }
                    };
                    client.initialize(&mut service)?;
                    client.tools(&mut service)?
                };
                self.record(server, tools);
                self.servers.insert(
                    server.to_owned(),
                    Running {
                        conn: Connection::Stdio(client),
                        bridge,
                        ceiling,
                        _dir: prepared.dir,
                    },
                );
            }
            Transport::Http { url } => {
                let reach = lower::net_reach(session, &grant)?;
                let mut client = HttpClient::start(server, url, reach, entry.timeout())?;
                client.initialize(session)?;
                let tools = client.tools(session)?;
                self.record(server, tools);
                self.servers.insert(
                    server.to_owned(),
                    Running {
                        conn: Connection::Http(client),
                        bridge: None,
                        ceiling: None,
                        _dir: None,
                    },
                );
            }
        }
        Ok(())
    }

    fn record(&mut self, server: &str, tools: Vec<Tool>) {
        for tool in tools {
            let key = Self::name(server, &tool.name);
            self.catalogue.insert(key, (server.to_owned(), tool));
        }
    }

    fn exposure(&self, server: &str, tool: &str) -> Exposure {
        self.entries
            .get(server)
            .map_or(Exposure::Deferred, |entry| entry.exposure_of(tool))
    }

    fn is_off(&self, server: &str) -> bool {
        self.is_hidden(server) || self.suspended.contains(server)
    }

    pub fn suspend(&mut self, server: &str) -> Result<String> {
        if !self.entries.contains_key(server) {
            bail!("`{server}` has no [mcp.{server}] table in config.toml or this workspace's file");
        }
        self.suspended.insert(server.to_owned());
        self.servers.remove(server);
        let note = format!("{server} is off for this session");
        Ok(note)
    }

    pub fn resume(&mut self, server: &str) -> Result<String> {
        if !self.suspended.remove(server) {
            bail!("`{server}` is not off in this session");
        }
        self.failures.remove(server);
        Ok(format!(
            "{server} is available again; it starts when it is next needed"
        ))
    }

    fn is_hidden(&self, server: &str) -> bool {
        self.entries
            .get(server)
            .is_some_and(|entry| entry.exposure() == Exposure::Hidden)
    }

    pub fn direct(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(name, entry)| {
                entry.exposure() == Exposure::Direct
                    && self.grants.iter().any(|g| &g.server == *name)
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub fn start_direct(&mut self, session: &mut Session) -> Vec<String> {
        let mut notes = Vec::new();
        for name in self.direct() {
            if self.failures.contains_key(&name) {
                continue;
            }
            if let Err(e) = self.connect(&name, session) {
                let why = format!("{e:#}");
                notes.push(format!("{name}: {why}"));
                self.failures.insert(name, why);
            }
        }
        notes
    }

    pub fn prompt_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for grant in &self.grants {
            let Some(entry) = self.entries.get(&grant.server) else {
                out.push(format!(
                    "  {} — granted, but no [mcp.{}] table in config.toml or this workspace's file, so it cannot start",
                    grant.server, grant.server
                ));
                continue;
            };
            if entry.exposure() == Exposure::Hidden {
                continue;
            }
            let how = match entry.exposure() {
                Exposure::Direct => "direct: its tools are in your list already",
                Exposure::Deferred | Exposure::Hidden => "deferred: search for one to declare it",
            };
            let description = entry
                .description
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map(|d| format!(" — {}", first_line(d)))
                .unwrap_or_default();
            out.push(format!(
                "  {} — {how} — tools: {}{description}",
                grant.server,
                grant.tools.join(", ")
            ));
        }
        out
    }

    pub fn report(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut names: BTreeSet<String> = self.entries.keys().cloned().collect();
        names.extend(self.grants.iter().map(|grant| grant.server.clone()));
        let mut ungranted = false;
        for name in names {
            let server = name.as_str();
            let grant = self.grants.iter().find(|grant| grant.server == server);
            let entry = self.entries.get(server);
            let exposure = match entry.map(McpEntry::exposure) {
                Some(Exposure::Direct) => "direct",
                Some(Exposure::Hidden) => "hidden",
                Some(Exposure::Deferred) | None => "deferred",
            };
            let state = if self.servers.contains_key(server) {
                "running".to_owned()
            } else if let Some(why) = self.failures.get(server) {
                format!("failed: {}", first_line(why))
            } else if entry.is_none() {
                format!("no [mcp.{server}] table")
            } else if self.suspended.contains(server) {
                "off (this session)".to_owned()
            } else if self.is_hidden(server) {
                "off".to_owned()
            } else if grant.is_none() {
                "not granted".to_owned()
            } else {
                "not started".to_owned()
            };
            let detail = match grant {
                Some(grant) => {
                    let offered = self
                        .catalogue
                        .keys()
                        .filter(|key| key.starts_with(&format!("{PREFIX}{server}__")))
                        .count();
                    let granted = self
                        .catalogue
                        .iter()
                        .filter(|(_, (owner, tool))| owner == &name && grant.allows(&tool.name))
                        .count();
                    let declared = self
                        .loaded
                        .iter()
                        .filter(|key| key.starts_with(&format!("{PREFIX}{server}__")))
                        .count();
                    let launched = entry
                        .and_then(|entry| entry.launch.as_deref())
                        .map(|profile| format!(" · profile {profile}"))
                        .unwrap_or_default();
                    format!(
                        "{granted} of {offered} offered tool(s) granted, {declared} declared{launched}"
                    )
                }
                None => {
                    ungranted = true;
                    format!(
                        "{} · not in the agent's `mcp` grant",
                        describe_transport(entry)
                    )
                }
            };
            out.push(format!("{server:<16} {exposure:<9} {state:<24} {detail}"));
        }
        if out.is_empty() {
            out.push(
                "no mcp server is granted: add a [mcp.<name>] table and `mcp = [...]` to the \
                 agent's grants"
                    .to_owned(),
            );
        }
        if ungranted {
            out.push(
                "a table above is configured but not granted: `mcp = [{ server = \"<name>\", \
                 tools = [\"<tool>\"] }]` in the agent's grants is what lets it start"
                    .to_owned(),
            );
        }
        out
    }

    pub fn restart(&mut self, server: &str, session: &mut Session) -> Result<String> {
        if !self.grants.iter().any(|g| g.server == server) {
            bail!("`{server}` is not granted");
        }
        if self.is_off(server) {
            bail!("`{server}` is off: `/mcp enable {server}` first");
        }
        self.servers.remove(server);
        self.failures.remove(server);
        self.catalogue
            .retain(|_, (owner, _)| owner.as_str() != server);
        self.connect(server, session)?;
        let tools = self
            .catalogue
            .iter()
            .filter(|(_, (owner, _))| owner == server)
            .count();
        Ok(format!("{server} restarted, offering {tools} tool(s)"))
    }

    pub fn start(&mut self, server: &str, session: &mut Session) -> Result<()> {
        self.connect(server, session)
    }

    pub fn declare_server(&mut self, server: &str) {
        for (key, (owner, tool)) in &self.catalogue {
            if owner == server && self.granted(server, &tool.name) {
                self.loaded.insert(key.clone());
            }
        }
    }

    pub fn search(&mut self, query: &str) -> Vec<String> {
        let wanted = query.trim().to_lowercase();
        let words: Vec<&str> = wanted.split_whitespace().collect();
        let mut scored: Vec<(usize, String)> = Vec::new();
        for (key, (server, tool)) in &self.catalogue {
            if self.is_off(server)
                || self.exposure(server, &tool.name) == Exposure::Hidden
                || !self.granted(server, &tool.name)
            {
                continue;
            }
            let haystack = format!("{key} {}", tool.description).to_lowercase();
            let score = if words.is_empty() {
                1
            } else if haystack.contains(&wanted) {
                10 + words.iter().filter(|w| haystack.contains(**w)).count()
            } else {
                let hits = words.iter().filter(|w| haystack.contains(**w)).count();
                if hits == words.len() { hits } else { 0 }
            };
            if score > 0 {
                scored.push((score, key.clone()));
            }
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let mut declared = Vec::new();
        for (_, key) in scored.into_iter().take(MATCHES) {
            self.loaded.insert(key.clone());
            if let Some((_, tool)) = self.catalogue.get(&key) {
                let first = tool.description.lines().next().unwrap_or_default().trim();
                declared.push(format!("{key}: {first}"));
            }
        }
        declared
    }

    fn granted(&self, server: &str, tool: &str) -> bool {
        self.grants
            .iter()
            .find(|g| g.server == server)
            .is_some_and(|g| g.allows(tool))
    }

    fn visible(&self, server: &str, tool: &str) -> bool {
        let key = Self::name(server, tool);
        !self.is_off(server)
            && (self.loaded.contains(&key)
                || (self.exposure(server, tool) == Exposure::Direct && self.granted(server, tool)))
    }

    fn unknown(&self, key: &str) -> String {
        match parse(key) {
            Some((server, tool)) if self.granted(server, tool) => format!(
                "`{key}` is granted but not declared in this session, so it was not called: \
                 `tool_search` declares it and starts `{server}`, and then it is in your list"
            ),
            _ => format!(
                "`{key}` is not a tool of this session: `tool_search` declares the tools of a \
                 server the grant names, and `/mcp` reports every configured server"
            ),
        }
    }

    pub fn declared(&self) -> Vec<ToolDef> {
        let mut keys: BTreeSet<String> = self.loaded.clone();
        for (key, (server, tool)) in &self.catalogue {
            if self.is_off(server) {
                continue;
            }
            let direct = self.exposure(server, &tool.name) == Exposure::Direct;
            if direct && self.granted(server, &tool.name) {
                keys.insert(key.clone());
            }
        }
        keys.iter()
            .filter_map(|key| {
                let (server, tool) = self.catalogue.get(key)?;
                if !self.granted(server, &tool.name) {
                    return None;
                }
                Some(timeout::definition(ToolDef {
                    name: key.clone().into(),
                    description: format!(
                        "{}\n\n(the tool `{}` of the `{}` server)",
                        tool.description, tool.name, server
                    )
                    .into(),
                    schema: tool.schema.clone(),
                }))
            })
            .collect()
    }

    pub fn loaded(&self) -> Vec<String> {
        self.loaded.iter().cloned().collect()
    }

    pub fn restore(&mut self, names: &[String]) {
        let kept: BTreeSet<String> = names
            .iter()
            .filter(|name| match parse(name) {
                Some((server, tool)) => self.granted(server, tool),
                None => false,
            })
            .cloned()
            .collect();
        self.loaded = kept;
    }

    pub fn call(&mut self, key: &str, input: &Value, session: &mut Session) -> Result<ToolOutput> {
        let Some((server, tool)) = self.catalogue.get(key).cloned() else {
            return Ok(ToolOutput::err(self.unknown(key)));
        };
        let arguments = arguments_record(input);
        let refusal = if self.suspended.contains(&server) {
            Some(format!(
                "`{server}` is off for this session: `/mcp enable {server}`"
            ))
        } else if self.exposure(&server, &tool.name) == Exposure::Hidden {
            Some(format!(
                "`{server}` is turned off in config.toml (`exposure = \"hidden\"`)"
            ))
        } else if !self.grants.iter().any(|g| g.server == server) {
            Some(format!("`{server}` is not granted"))
        } else if !self.granted(&server, &tool.name) {
            Some(format!(
                "`{}` is not one of the tools granted for `{server}`",
                tool.name
            ))
        } else {
            None
        };
        let grant = self.grants.iter().find(|g| g.server == server);
        match &refusal {
            Some(why) => {
                record_call(session, &server, &tool.name, &arguments, None, why)?;
                return Ok(ToolOutput::denied(why));
            }
            None => {
                let (rule, why) = grant
                    .map(|g| (g.rule.to_string(), g.why.clone()))
                    .unwrap_or_default();
                let explanation = if why.is_empty() {
                    format!("granted by {rule}")
                } else {
                    format!("granted by {rule}: {why}")
                };
                record_call(
                    session,
                    &server,
                    &tool.name,
                    &arguments,
                    Some(true),
                    &explanation,
                )?;
            }
        }
        if !self.visible(&server, &tool.name) {
            return Ok(ToolOutput::err(format!(
                "`{key}` is not declared in this session, so it was not called: `tool_search` \
                 declares it, and then it is in your list"
            )));
        }
        let input = timeout::arguments(input, &tool.schema);
        let mut denials = Vec::new();
        let Some(Running {
            conn,
            bridge,
            ceiling,
            ..
        }) = self.servers.get_mut(&server)
        else {
            return Ok(ToolOutput::err(format!(
                "`{server}` is not running, so `{key}` was not called: `/mcp restart {server}` \
                 starts it again"
            )));
        };
        let call = format!("mcp-{server}");
        let outcome = (|| -> Result<ToolOutput> {
            Ok(match conn {
                Connection::Stdio(client) => {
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
                    let (ok, text) = client.call(&tool.name, &input, &mut service)?;
                    if ok {
                        ToolOutput::ok(text)
                    } else {
                        ToolOutput::err(text)
                    }
                }
                Connection::Http(client) => match client.call(session, &tool.name, &input)? {
                    Outcome::Answered(text) => ToolOutput::ok(text),
                    Outcome::Failed(text) => ToolOutput::err(text),
                    Outcome::Denied(why) => ToolOutput::denied(&why),
                },
            })
        })();
        let mut out = match outcome {
            Ok(out) => out,
            Err(why) if why.is::<timeout::TimedOut>() => {
                if matches!(conn, Connection::Stdio(_)) {
                    self.servers.remove(&server);
                    self.failures.insert(
                        server.clone(),
                        "tool timed out; restart the server with /mcp restart".into(),
                    );
                }
                ToolOutput::err(format!("{why:#}; effects may already have occurred"))
            }
            Err(why) => return Err(why),
        };
        for denial in denials {
            out.content.push_str(&format!("\n{denial}"));
        }
        Ok(out)
    }

    pub fn close(&mut self) {
        self.servers.clear();
    }

    pub fn ungranted(&self) -> Vec<String> {
        self.catalogue
            .iter()
            .filter(|(_, (server, tool))| !self.granted(server, &tool.name))
            .map(|(key, _)| key.clone())
            .collect()
    }

    #[cfg(test)]
    fn tool(name: &str) -> Tool {
        Tool {
            name: name.to_owned(),
            description: format!("{name} does things"),
            schema: json!({ "type": "object" }),
        }
    }

    #[cfg(test)]
    fn attach(&mut self, server: &str, tool: Tool) {
        let key = Self::name(server, &tool.name);
        self.catalogue.insert(key, (server.to_owned(), tool));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_server_can_be_turned_off_for_this_session_without_editing_the_config() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "scout".to_owned(),
            McpEntry {
                exposure: Exposure::Direct,
                ..McpEntry::default()
            },
        );
        let mut registry = Registry::new(vec![granted("scout", &["search"])], entries);
        registry.attach("scout", Registry::tool("search"));
        assert_eq!(registry.declared().len(), 1, "declared while it is on");

        registry.suspend("scout").unwrap();
        assert!(
            registry.declared().is_empty(),
            "a suspension must undeclare"
        );
        assert!(
            registry.search("").is_empty(),
            "and a search must not reach it"
        );
        assert!(
            registry.report().join("\n").contains("off (this session)"),
            "the report does not say why it is off: {:?}",
            registry.report()
        );

        registry.resume("scout").unwrap();
        assert_eq!(registry.declared().len(), 1, "and it comes back");
    }

    #[test]
    fn one_tool_can_be_declared_or_hidden_beside_its_server() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "scout".to_owned(),
            McpEntry {
                exposure: Exposure::Deferred,
                tool_exposure: BTreeMap::from([
                    ("search".to_owned(), Exposure::Direct),
                    ("rm_rf".to_owned(), Exposure::Hidden),
                ]),
                ..McpEntry::default()
            },
        );
        let mut registry = Registry::new(vec![granted("scout", &["search", "rm_rf"])], entries);
        registry.attach("scout", Registry::tool("search"));
        registry.attach("scout", Registry::tool("rm_rf"));

        let declared: Vec<String> = registry
            .declared()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(
            declared,
            [Registry::name("scout", "search")],
            "only the tool the table said was direct is declared"
        );
        let searched = registry.search("");
        assert!(
            !searched.iter().any(|key| key.contains("rm_rf")),
            "a hidden tool was declared by a search: {searched:?}"
        );
    }

    #[test]
    fn a_configured_server_that_is_not_granted_is_listed_with_why_it_cannot_start() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "local".to_owned(),
            McpEntry {
                command: Some("mcp-local".to_owned()),
                ..McpEntry::default()
            },
        );
        let registry = Registry::new(Vec::new(), entries);
        let report = registry.report().join("\n");
        assert!(report.contains("local"), "{report}");
        assert!(
            report.contains("not granted"),
            "a configured server with no grant is not called out: {report}"
        );
        assert!(
            report.contains("stdio mcp-local"),
            "the transport it would use is not shown: {report}"
        );
        assert!(
            report.contains("agent's `mcp` grant"),
            "the report does not say what would let it start: {report}"
        );
    }

    #[test]
    fn the_report_says_what_each_server_is_doing() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "front".to_owned(),
            McpEntry {
                exposure: Exposure::Direct,
                ..McpEntry::default()
            },
        );
        entries.insert(
            "off".to_owned(),
            McpEntry {
                exposure: Exposure::Hidden,
                ..McpEntry::default()
            },
        );
        let mut registry = Registry::new(
            vec![
                granted("front", &["search"]),
                granted("off", &["search"]),
                granted("ghost", &["search"]),
            ],
            entries,
        );
        registry.attach("front", Registry::tool("search"));
        registry.attach("front", Registry::tool("rm_rf"));
        registry
            .failures
            .insert("off".to_owned(), "boom".to_owned());

        let report = registry.report().join("\n");
        assert!(report.contains("front"), "{report}");
        assert!(
            report.contains("direct"),
            "the exposure is not shown: {report}"
        );
        assert!(
            report.contains("1 of 2 offered tool(s) granted"),
            "the granted count is wrong or missing: {report}"
        );
        assert!(report.contains("hidden"), "{report}");
        assert!(
            report.contains("no [mcp.ghost] table"),
            "a granted server with no table is not called out: {report}"
        );
        assert!(
            report.contains("failed: boom"),
            "the last error is not shown: {report}"
        );
    }

    #[test]
    fn a_direct_server_is_declared_without_a_search_and_a_hidden_one_never_is() {
        let tool = |name: &str| Tool {
            name: name.to_owned(),
            description: format!("{name} does things"),
            schema: json!({ "type": "object" }),
        };
        let mut entries = BTreeMap::new();
        entries.insert(
            "front".to_owned(),
            McpEntry {
                exposure: Exposure::Direct,
                ..McpEntry::default()
            },
        );
        entries.insert(
            "off".to_owned(),
            McpEntry {
                exposure: Exposure::Hidden,
                ..McpEntry::default()
            },
        );
        let mut registry = Registry::new(
            vec![
                granted("front", &["search", "fetch"]),
                granted("off", &["search"]),
            ],
            entries,
        );
        registry.attach("front", tool("search"));
        registry.attach("front", tool("fetch"));
        registry.attach("front", tool("rm_rf"));
        registry.attach("off", tool("search"));

        let names: Vec<String> = registry
            .declared()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(
            names,
            [
                Registry::name("front", "fetch"),
                Registry::name("front", "search")
            ],
            "a direct server declares what is granted, and only that, in name order"
        );
        assert!(registry.loaded().is_empty(), "and nothing was searched for");

        let declared = registry.search("");
        assert!(
            !declared.iter().any(|key| key.starts_with("mcp__off")),
            "a hidden server was declared: {declared:?}"
        );
    }

    #[test]
    fn a_tool_is_visible_only_if_it_is_declared_or_its_server_is_direct() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "front".to_owned(),
            McpEntry {
                exposure: Exposure::Direct,
                ..McpEntry::default()
            },
        );
        entries.insert(
            "back".to_owned(),
            McpEntry {
                exposure: Exposure::Deferred,
                ..McpEntry::default()
            },
        );
        let mut registry = Registry::new(
            vec![
                granted("front", &["search"]),
                granted("back", &["search", "fetch"]),
            ],
            entries,
        );
        registry.attach("front", Registry::tool("search"));
        registry.attach("back", Registry::tool("search"));
        registry.attach("back", Registry::tool("fetch"));
        registry.attach("back", Registry::tool("rm_rf"));

        assert!(
            registry.visible("front", "search"),
            "a direct server's tool is in the model's list without a search"
        );
        assert!(
            !registry.visible("back", "search"),
            "a deferred tool is not callable before a search declares it"
        );
        registry.search("fetch");
        assert!(registry.visible("back", "fetch"), "the search declared it");

        registry.search("");
        assert!(
            !registry.visible("back", "rm_rf"),
            "a tool the grant does not name is never visible"
        );
        registry.suspend("front").unwrap();
        assert!(
            !registry.visible("front", "search"),
            "a suspended server's tools are not visible"
        );
    }

    #[test]
    fn a_name_this_session_cannot_see_says_how_to_declare_it() {
        let registry = registry();
        let undeclared = registry.unknown("mcp__scout__search");
        assert!(undeclared.contains("tool_search"), "{undeclared}");
        assert!(undeclared.contains("not declared"), "{undeclared}");

        let stranger = registry.unknown("mcp__nobody__search");
        assert!(
            stranger.contains("not a tool of this session"),
            "{stranger}"
        );
        assert!(stranger.contains("/mcp"), "{stranger}");

        let withheld = registry.unknown("mcp__scout__rm_rf");
        assert!(
            withheld.contains("not a tool of this session"),
            "a tool the grant does not name is not offered as declarable: {withheld}"
        );
    }

    #[test]
    fn a_restored_declaration_is_checked_against_the_grant_again() {
        let mut registry = Registry::new(vec![granted("fake", &["search"])], BTreeMap::new());
        registry.restore(&[
            Registry::name("fake", "search"),
            Registry::name("fake", "rm_rf"),
            Registry::name("other", "search"),
            "not a tool".to_owned(),
        ]);
        assert_eq!(registry.loaded(), [Registry::name("fake", "search")]);
    }

    fn granted(server: &str, tools: &[&str]) -> saddle_cap::McpGrant {
        let list: String = tools.iter().map(|t| format!("\"{t}\",")).collect();
        let text = format!(
            "version = 1\n\n[agent]\nmcp = [{{ server = \"{server}\", tools = [{list}] }}]\n"
        );
        let empty: [(saddle_cap::RootName, PathBuf); 0] = [];
        let roots = saddle_cap::Roots::resolve(empty, &[]).unwrap();
        saddle_cap::Policy::parse(&text, &roots)
            .unwrap()
            .grants(&saddle_cap::Principal::Agent)
            .unwrap()
            .mcp[0]
            .clone()
    }

    fn registry() -> Registry {
        Registry::new(
            vec![granted("scout", &["search"]), granted("db", &["query"])],
            BTreeMap::new(),
        )
    }

    fn tool(name: &str, description: &str) -> Tool {
        Tool {
            name: name.to_owned(),
            description: description.to_owned(),
            schema: json!({"type": "object"}),
        }
    }

    #[test]
    fn a_search_declares_what_it_matches_and_never_what_the_grant_does_not_name() {
        let mut registry = registry();
        registry.attach("scout", tool("search", "finds job postings"));
        registry.attach("scout", tool("delete_everything", "removes every posting"));
        registry.attach("db", tool("query", "runs one sql query"));
        let declared = registry.search("job");
        assert_eq!(declared.len(), 1, "{declared:?}");
        assert!(
            declared[0].starts_with("mcp__scout__search"),
            "{declared:?}"
        );
        assert_eq!(
            registry
                .declared()
                .iter()
                .map(|d| d.name.clone())
                .collect::<Vec<_>>(),
            ["mcp__scout__search"]
        );
        assert_eq!(
            registry.ungranted(),
            ["mcp__scout__delete_everything"],
            "a tool the grant does not name is seen and not callable"
        );
    }

    #[test]
    fn an_empty_search_declares_every_granted_tool_and_says_where_each_came_from() {
        let mut registry = registry();
        registry.attach("scout", tool("search", "finds job postings"));
        registry.attach("db", tool("query", "runs one sql query"));
        assert_eq!(registry.search("").len(), 2);
        let definitions = registry.declared();
        assert_eq!(definitions.len(), 2);
        let db = definitions
            .iter()
            .find(|d| d.name == "mcp__db__query")
            .unwrap();
        assert!(
            db.description.contains("`query` of the `db` server"),
            "{}",
            db.description
        );
    }

    #[test]
    fn a_search_that_matches_nothing_declares_nothing() {
        let mut registry = registry();
        registry.attach("scout", tool("search", "finds job postings"));
        assert!(registry.search("kubernetes").is_empty());
        assert!(registry.declared().is_empty());
    }
}
