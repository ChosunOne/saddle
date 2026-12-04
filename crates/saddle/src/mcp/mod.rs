use serde::de::Error;
pub mod host;
pub mod http;
pub mod lower;
pub mod oauth;
pub mod protocol;
pub mod registry;
pub mod server;
pub mod stdio;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use saddle_cap::policy::valid_launch_profile_name;
use serde::Deserialize;

use crate::provider::CLAUDE_CODE;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

const MAX_DESCRIPTION: usize = 200;

const LOOPBACK_HTTP: [&str; 3] = ["http://127.0.0.1", "http://localhost", "http://[::1]"];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct McpEntry {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub launch: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub timeout: Option<u64>,
    #[serde(default, deserialize_with = "exposure")]
    pub exposure: Exposure,
    #[serde(default, rename = "tool-exposure", deserialize_with = "tool_exposures")]
    pub tool_exposure: BTreeMap<String, Exposure>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Exposure {
    #[default]
    Deferred,
    Direct,
    Hidden,
}

impl Exposure {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "deferred" => Ok(Self::Deferred),
            "direct" => Ok(Self::Direct),
            "hidden" => Ok(Self::Hidden),
            "codemode" | "codemode-deferred" => Err(
                "saddle has no codemode: tools are called directly, so use `\"deferred\"` to \
                 declare them through tool_search or `\"direct\"` to declare them up front"
                    .to_owned(),
            ),
            other => Err(format!(
                "`{other}` is not an exposure: use `\"deferred\"`, `\"direct\"` or `\"hidden\"`"
            )),
        }
    }
}

fn exposure<'de, D>(deserializer: D) -> Result<Exposure, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let text = String::deserialize(deserializer)?;
    Exposure::parse(&text).map_err(Error::custom)
}

fn tool_exposures<'de, D>(deserializer: D) -> Result<BTreeMap<String, Exposure>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = BTreeMap::<String, String>::deserialize(deserializer)?;
    parse_tool_exposures(&raw).map_err(Error::custom)
}

fn parse_tool_exposures(raw: &BTreeMap<String, String>) -> Result<BTreeMap<String, Exposure>> {
    let mut out = BTreeMap::new();
    for (name, text) in raw {
        if name.contains('*') {
            bail!(
                "`{name}` is a pattern: tool-exposure names tools exactly, the way the grant does"
            );
        }
        out.insert(
            name.clone(),
            Exposure::parse(text).map_err(|why| anyhow!("{why}"))?,
        );
    }
    Ok(out)
}

pub fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() > 100 {
        let cut: String = line.chars().take(99).collect();
        format!("{cut}\u{2026}")
    } else {
        line.to_owned()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Transport<'a> {
    Stdio {
        command: &'a str,
        args: &'a [String],
    },
    Launch {
        profile: &'a str,
        args: &'a [String],
    },
    Http {
        url: &'a str,
    },
}

impl McpEntry {
    pub fn exposure(&self) -> Exposure {
        self.exposure
    }

    pub fn exposure_of(&self, tool: &str) -> Exposure {
        self.tool_exposure
            .get(tool)
            .copied()
            .unwrap_or(self.exposure)
    }

    pub fn timeout(&self) -> Duration {
        self.timeout.map_or(DEFAULT_TIMEOUT, Duration::from_secs)
    }

    pub fn transport(&self) -> Result<Transport<'_>> {
        match (&self.command, &self.url, &self.launch) {
            (Some(command), None, None) => Ok(Transport::Stdio {
                command,
                args: &self.args,
            }),
            (None, None, Some(profile)) => Ok(Transport::Launch {
                profile,
                args: &self.args,
            }),
            (None, Some(url), None) => Ok(Transport::Http { url }),
            (Some(_), Some(_), _) => bail!("names both a `command` and a `url`"),
            (Some(_), None, Some(_)) => bail!(
                "names both a `command` and a `launch`: a launch profile supplies the executable"
            ),
            (None, Some(_), Some(_)) => bail!("names both a `url` and a `launch`"),
            (None, None, None) => bail!("names none of a `command`, a `url` and a `launch`"),
        }
    }

    fn validate(&self) -> Result<()> {
        match self.transport()? {
            Transport::Stdio { command, .. } => {
                if command.trim().is_empty() {
                    bail!("`command` is empty");
                }
            }
            Transport::Launch { profile, .. } => {
                let name = profile.trim();
                if name.is_empty() {
                    bail!("`launch` is empty");
                }
                if !valid_launch_profile_name(name) {
                    bail!(
                        "`launch` names {name:?}, which is not a profile name: use 1-64 letters, \
                         digits, `-` or `_`"
                    );
                }
                if name == CLAUDE_CODE {
                    bail!("`launch = \"{name}\"` is reserved for provider turns");
                }
                if self.cwd.is_some() {
                    bail!(
                        "`cwd` comes from the launch profile: a profile that claims the workspace \
                         starts there, and a host launch starts in a private directory"
                    );
                }
            }
            Transport::Http { url } => {
                check_url(url)?;
                if !self.args.is_empty() {
                    bail!("`args` belongs to a `command`, not a `url`");
                }
                if !self.env.is_empty() {
                    bail!("`env` belongs to a `command`, not a `url`");
                }
                if self.cwd.is_some() {
                    bail!("`cwd` belongs to a `command`, not a `url`");
                }
            }
        }
        if let Some(description) = &self.description
            && description.chars().count() > MAX_DESCRIPTION
        {
            bail!("`description` is longer than {MAX_DESCRIPTION} characters");
        }
        if self.timeout == Some(0) {
            bail!("`timeout` must be positive");
        }
        Ok(())
    }
}

fn check_url(url: &str) -> Result<()> {
    if let Some(rest) = url.strip_prefix("https://") {
        return check_host(rest);
    }
    let loopback = LOOPBACK_HTTP.iter().find(|prefix| {
        url.strip_prefix(*prefix)
            .is_some_and(|rest| rest.starts_with(':') || rest.starts_with('/'))
    });
    if loopback.is_none() {
        bail!("`url` must be https:// (plain http only for this machine)");
    }
    Ok(())
}

fn check_host(rest: &str) -> Result<()> {
    let host = rest.split(['/', ':']).next().unwrap_or_default();
    if host.is_empty() {
        bail!("`url` names no host");
    }
    Ok(())
}

pub type McpTable = BTreeMap<String, McpEntry>;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct Overlay {
    description: Option<String>,
    command: Option<String>,
    args: Option<Vec<String>>,
    env: Option<BTreeMap<String, String>>,
    cwd: Option<String>,
    launch: Option<String>,
    url: Option<String>,
    timeout: Option<u64>,
    exposure: Option<String>,
    tool_exposure: Option<BTreeMap<String, String>>,
}

impl Overlay {
    fn onto(self, name: &str, entry: &mut McpEntry) -> Result<()> {
        if self.command.is_some() || self.url.is_some() || self.launch.is_some() {
            bail!(
                "`mcp.{name}` inherits what it runs from config.toml: define a new name to run                  something else"
            );
        }
        if let Some(description) = self.description {
            entry.description = Some(description);
        }
        if let Some(args) = self.args {
            entry.args = args;
        }
        if let Some(env) = self.env {
            entry.env = env;
        }
        if let Some(cwd) = self.cwd {
            entry.cwd = Some(cwd);
        }
        if let Some(timeout) = self.timeout {
            entry.timeout = Some(timeout);
        }
        if let Some(exposure) = self.exposure {
            entry.exposure = Exposure::parse(&exposure).map_err(|why| anyhow!("{why}"))?;
        }
        if let Some(tool_exposure) = self.tool_exposure {
            entry.tool_exposure = parse_tool_exposures(&tool_exposure)?;
        }
        Ok(())
    }

    fn into_entry(self, name: &str) -> Result<McpEntry> {
        let exposure = match self.exposure {
            Some(text) => Exposure::parse(&text).map_err(|why| anyhow!("{why}"))?,
            None => Exposure::default(),
        };
        let tool_exposure = match self.tool_exposure {
            Some(raw) => parse_tool_exposures(&raw)?,
            None => BTreeMap::new(),
        };
        if self.command.is_none() && self.url.is_none() && self.launch.is_none() {
            bail!("`mcp.{name}` needs one of a `command`, a `launch` and a `url`");
        }
        Ok(McpEntry {
            description: self.description,
            command: self.command,
            args: self.args.unwrap_or_default(),
            env: self.env.unwrap_or_default(),
            cwd: self.cwd,
            launch: self.launch,
            url: self.url,
            timeout: self.timeout,
            exposure,
            tool_exposure,
        })
    }
}

pub fn overlay(table: &mut McpTable, value: &toml::Value, path: &Path) -> Result<BTreeSet<String>> {
    let overlays: BTreeMap<String, Overlay> = value
        .clone()
        .try_into()
        .with_context(|| format!("invalid [mcp] in {}", path.display()))?;
    let mut touched = BTreeSet::new();
    for (name, fields) in overlays {
        let updated = match table.get(&name) {
            Some(entry) => {
                let mut entry = entry.clone();
                fields
                    .onto(&name, &mut entry)
                    .with_context(|| format!("`mcp.{name}` in {}", path.display()))?;
                entry
            }
            None => fields
                .into_entry(&name)
                .with_context(|| format!("`mcp.{name}` in {}", path.display()))?,
        };
        updated
            .validate()
            .with_context(|| format!("`mcp.{name}` in {}", path.display()))?;
        table.insert(name.clone(), updated);
        touched.insert(name);
    }
    Ok(touched)
}

pub fn validate(table: &McpTable) -> Result<()> {
    for (name, entry) in table {
        entry.validate().with_context(|| format!("`mcp.{name}`"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_table(text: &str) -> Result<McpTable> {
        let table: McpTable = toml::from_str(text)?;
        validate(&table)?;
        Ok(table)
    }

    #[test]
    fn a_stdio_server_is_a_command_with_its_arguments() {
        let table = valid_table(
            r#"
[scout]
description = "scrapes boards"
command = "npx"
args = ["-y", "job-scout"]
env = { BOARD = "jobs" }
cwd = "."
"#,
        )
        .unwrap();
        let entry = &table["scout"];
        assert_eq!(entry.timeout(), DEFAULT_TIMEOUT);
        assert_eq!(
            entry.transport().unwrap(),
            Transport::Stdio {
                command: "npx",
                args: &["-y".to_owned(), "job-scout".to_owned()],
            }
        );
        assert_eq!(entry.env["BOARD"], "jobs");
    }

    #[test]
    fn a_workspace_file_defines_servers_and_tunes_the_ones_config_toml_declared() {
        let path = Path::new("policies/--srv-app--.toml");
        let mut table: McpTable =
            toml::from_str("[scout]\ncommand = \"npx\"\ntimeout = 5\n").unwrap();
        let value: toml::Value = toml::from_str(
            "[scout]\ntimeout = 30\nexposure = \"direct\"\n[scout.tool-exposure]\nsearch = \"hidden\"\n\
             [dev]\nlaunch = \"dev-server\"\nargs = [\"--port\", \"8787\"]\n",
        )
        .unwrap();
        let touched = overlay(&mut table, &value, path).unwrap();
        assert_eq!(touched.into_iter().collect::<Vec<_>>(), ["dev", "scout"]);
        assert_eq!(table["scout"].command.as_deref(), Some("npx"));
        assert_eq!(table["scout"].timeout(), Duration::from_secs(30));
        assert_eq!(table["scout"].exposure(), Exposure::Direct);
        assert_eq!(
            table["scout"].exposure_of("search"),
            Exposure::Hidden,
            "a workspace may put one tool away"
        );
        assert_eq!(table["dev"].launch.as_deref(), Some("dev-server"));
        assert_eq!(table["dev"].args, ["--port", "8787"]);
    }

    #[test]
    fn a_workspace_file_may_not_change_what_a_declared_server_runs() {
        let path = Path::new("policies/--srv-app--.toml");
        let table: McpTable = toml::from_str("[scout]\ncommand = \"npx\"\n").unwrap();
        for body in [
            "command = \"/bin/other\"",
            "url = \"https://x.example/mcp\"",
            "launch = \"dev-server\"",
        ] {
            let value: toml::Value = toml::from_str(&format!("[scout]\n{body}\n")).unwrap();
            let mut table = table.clone();
            let err = format!("{:#}", overlay(&mut table, &value, path).unwrap_err());
            assert!(err.contains("inherits what it runs"), "{body}: {err}");
        }
    }

    #[test]
    fn a_workspace_file_defines_a_complete_server_or_nothing() {
        let path = Path::new("policies/--srv-app--.toml");
        for body in [
            "args = [\"a\"]",
            "launch = \"dev-server\"\ncwd = \".\"",
            "command = \"\"",
            "timeout = 0",
            "exposure = \"codemode\"",
            "tool-exposure = { \"*\" = \"direct\" }",
        ] {
            let value: toml::Value = toml::from_str(&format!("[dev]\n{body}\n")).unwrap();
            let mut table = McpTable::new();
            let err = format!("{:#}", overlay(&mut table, &value, path).unwrap_err());
            assert!(err.contains("mcp.dev"), "{body}: {err}");
            assert!(table.is_empty(), "{body} was applied anyway");
        }
        let value: toml::Value = toml::from_str("[dev]\nnonsense = 1\n").unwrap();
        let mut table = McpTable::new();
        let err = format!("{:#}", overlay(&mut table, &value, path).unwrap_err());
        assert!(err.contains("unknown field `nonsense`"), "{err}");
    }

    #[test]
    fn a_stdio_server_may_be_a_protected_launch_profile_instead_of_a_command() {
        let table = valid_table(
            r#"
[dev]
launch = "dev-server"
args = ["--port", "8787"]
env = { PORT = "8787" }
"#,
        )
        .unwrap();
        assert_eq!(
            table["dev"].transport().unwrap(),
            Transport::Launch {
                profile: "dev-server",
                args: &["--port".to_owned(), "8787".to_owned()],
            }
        );
        for body in [
            "launch = \"dev\"\ncommand = \"npx\"".to_owned(),
            "launch = \"dev\"\nurl = \"https://x.example/mcp\"".to_owned(),
            "url = \"https://x.example/mcp\"\nlaunch = \"dev\"".to_owned(),
            "launch = \"  \"".to_owned(),
            "launch = \"dev server\"".to_owned(),
            "launch = \"claude-code\"".to_owned(),
            "launch = \"dev\"\ncwd = \".\"".to_owned(),
        ] {
            let text = format!("[dev]\n{body}\n");
            let err = format!("{:#}", valid_table(&text).unwrap_err());
            assert!(err.contains("mcp.dev"), "{body}: {err}");
        }
    }

    #[test]
    fn a_remote_server_is_a_url_and_carries_nothing_else() {
        let table = valid_table(
            r#"[remote]
url = "https://mcp.example.com/mcp"
timeout = 10
"#,
        )
        .unwrap();
        assert_eq!(table["remote"].timeout(), Duration::from_secs(10));
        assert_eq!(
            table["remote"].transport().unwrap(),
            Transport::Http {
                url: "https://mcp.example.com/mcp"
            }
        );
        for body in [
            "url = \"https://x.example/mcp\"\nargs = [\"a\"]",
            "url = \"https://x.example/mcp\"\nenv = { A = \"b\" }",
            "url = \"https://x.example/mcp\"\ncwd = \".\"",
        ] {
            let text = format!("[remote]\n{body}\n");
            let err = format!("{:#}", valid_table(&text).unwrap_err());
            assert!(err.contains("mcp.remote"), "{err}");
        }
    }

    #[test]
    fn a_table_describes_exactly_one_transport_and_never_plain_http_off_this_machine() {
        for body in [
            "command = \"a\"\nurl = \"https://x.example/mcp\"",
            "description = \"neither\"",
            "command = \"  \"",
            "url = \"http://x.example/mcp\"",
            "url = \"ftp://x.example/mcp\"",
            "url = \"https://\"",
        ] {
            let text = format!("[s]\n{body}\n");
            assert!(valid_table(&text).is_err(), "{body} was accepted");
        }
        for url in ["http://127.0.0.1:8080/mcp", "http://localhost/mcp"] {
            let text = format!("[s]\nurl = \"{url}\"\n");
            assert!(valid_table(&text).is_ok(), "{url} was refused");
        }
    }

    #[test]
    fn a_description_is_one_line_worth_of_text() {
        let long = "x".repeat(MAX_DESCRIPTION + 1);
        let text = format!("[s]\ncommand = \"a\"\ndescription = \"{long}\"\n");
        let err = format!("{:#}", valid_table(&text).unwrap_err());
        assert!(err.contains("description"), "{err}");
        let ok = "x".repeat(MAX_DESCRIPTION);
        valid_table(&format!("[s]\ncommand = \"a\"\ndescription = \"{ok}\"\n")).unwrap();
    }
}
